//! Codex / OpenAI Responses 推理速度档位（Standard / Fast / Ultrafast）统一归一、
//! 按路由副本适配与计费倍率判定。

use std::borrow::Cow;

use axum::http::HeaderMap;
use serde_json::{json, Value};

use crate::server::config;

pub const CLIENT_MANAGED_HEADER: &str = "x-agent2api-service-tier";

/// 将各种速度档位别名统一归一化为标准值。
pub fn normalize(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "fast" | "priority" => Some("priority"),
        "ultrafast" | "ultra_fast" | "ultra-fast" => Some("ultrafast"),
        "standard" | "default" => Some("default"),
        "flex" => Some("flex"),
        _ => None,
    }
}

/// 判定某上游渠道是否支持 OpenAI/Codex `service_tier` 速度档位。
pub fn provider_supports_service_tier(provider_id: &str) -> bool {
    matches!(
        provider_id.trim().to_ascii_lowercase().as_str(),
        "codex-subscription" | "openai" | "openai-codex"
    )
}

/// 有效计价档位判定：
/// 优先采用上游回传的非通用档位（`priority` / `ultrafast` / `flex`）；
/// 当上游仅返回 `"default"` 或未返回时，回落使用 `requested`（防止 ChatGPT OAuth 上游
/// 在 Fast/Ultrafast 请求下返回 `"default"` 导致日志与计费被误降格为 Standard）。
pub fn effective_billing_tier<'a>(
    requested: Option<&'a str>,
    response: Option<&'a str>,
) -> &'static str {
    if let Some(resp) = response.and_then(normalize) {
        if matches!(resp, "priority" | "ultrafast" | "flex") {
            return resp;
        }
    }
    if let Some(req) = requested.and_then(normalize) {
        if matches!(req, "priority" | "ultrafast" | "flex") {
            return req;
        }
    }
    "default"
}

/// 档位对应的默认计价倍率（Fast = 2×，Ultrafast = 6×，促销期可按 3×）。
pub fn tier_multiplier(tier: &str, ultrafast_promo: bool) -> f64 {
    match normalize(tier) {
        Some("priority") => 2.0,
        Some("ultrafast") => {
            if ultrafast_promo {
                3.0
            } else {
                6.0
            }
        }
        _ => 1.0,
    }
}

#[derive(Clone, Debug, Default)]
pub struct ServiceTierDecision {
    pub client_requested: Option<&'static str>,
    pub outbound: Option<&'static str>,
    pub adaptation: Option<&'static str>,
}

impl ServiceTierDecision {
    pub fn is_empty(&self) -> bool {
        self.client_requested.is_none() && self.outbound.is_none() && self.adaptation.is_none()
    }

    pub fn to_json(&self) -> Value {
        json!({
            "requested": self.client_requested,
            "outbound": self.outbound,
            "adaptation": self.adaptation,
        })
    }
}

/// 按当前路由目标与账号策略构造发送副本上的 `service_tier`，绝不修改原始请求体。
/// 无需改动时借用原始请求体，避免每次转发都整包克隆。
pub fn apply_to_route_body<'a>(
    provider_id: &str,
    account: &Value,
    original_body: &'a Value,
    client_headers: &HeaderMap,
) -> (Cow<'a, Value>, ServiceTierDecision) {
    let client_requested = original_body
        .get("service_tier")
        .and_then(Value::as_str)
        .and_then(normalize);

    let client_managed = client_headers
        .get(CLIENT_MANAGED_HEADER)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("client"));

    let account_override = account
        .get("codexServiceTier")
        .or_else(|| account.get("serviceTier"))
        .and_then(Value::as_str)
        .and_then(normalize);

    let global_default = {
        let raw = config::codex_default_service_tier();
        normalize(&raw)
    };

    let supports = provider_supports_service_tier(provider_id);

    if !supports {
        if original_body.get("service_tier").is_none() {
            return (
                Cow::Borrowed(original_body),
                ServiceTierDecision {
                    client_requested,
                    outbound: None,
                    adaptation: None,
                },
            );
        }
        let mut body = original_body.clone();
        let mut adaptation = None;
        if let Some(obj) = body.as_object_mut() {
            if obj.remove("service_tier").is_some() {
                adaptation = Some("stripped_unsupported_provider");
            }
        }
        return (
            Cow::Owned(body),
            ServiceTierDecision {
                client_requested,
                outbound: None,
                adaptation,
            },
        );
    }

    // 优先级：账号/成员级显式覆盖 > 客户端请求意图 > 网关全局默认（若客户端带托管标记且省略字段则不叠加全局默认）
    let (chosen, adaptation) = if let Some(ov) = account_override {
        let reason = if Some(ov) != client_requested {
            Some("account_override")
        } else {
            None
        };
        (Some(ov), reason)
    } else if let Some(req) = client_requested {
        (Some(req), None)
    } else if !client_managed {
        match global_default {
            Some(tier @ ("priority" | "ultrafast")) => (Some(tier), Some("gateway_default")),
            _ => (None, None),
        }
    } else {
        (None, None)
    };

    let outbound = match chosen {
        Some(tier @ ("priority" | "ultrafast")) => Some(tier),
        _ => None,
    };

    let current = original_body.get("service_tier");
    let unchanged = match outbound {
        Some(tier) => current.and_then(Value::as_str) == Some(tier),
        None => current.is_none(),
    };
    if unchanged {
        return (
            Cow::Borrowed(original_body),
            ServiceTierDecision {
                client_requested,
                outbound,
                adaptation,
            },
        );
    }

    let mut body = original_body.clone();
    if let Some(obj) = body.as_object_mut() {
        match outbound {
            Some(tier) => {
                obj.insert("service_tier".into(), json!(tier));
            }
            None => {
                obj.remove("service_tier");
            }
        }
    }

    (
        Cow::Owned(body),
        ServiceTierDecision {
            client_requested,
            outbound,
            adaptation,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_aliases_and_rejects_unknown() {
        assert_eq!(normalize("fast"), Some("priority"));
        assert_eq!(normalize("PRIORITY"), Some("priority"));
        assert_eq!(normalize("ultrafast"), Some("ultrafast"));
        assert_eq!(normalize("ultra-fast"), Some("ultrafast"));
        assert_eq!(normalize("standard"), Some("default"));
        assert_eq!(normalize("default"), Some("default"));
        assert_eq!(normalize("bogus"), None);
    }

    #[test]
    fn effective_billing_tier_preserves_requested_when_upstream_returns_default() {
        assert_eq!(effective_billing_tier(Some("priority"), Some("default")), "priority");
        assert_eq!(effective_billing_tier(Some("ultrafast"), Some("default")), "ultrafast");
        assert_eq!(effective_billing_tier(None, Some("priority")), "priority");
        assert_eq!(effective_billing_tier(None, None), "default");
    }

    #[test]
    fn strips_service_tier_on_unsupported_provider_without_mutating_original() {
        let original = json!({ "model": "gpt-5.4", "service_tier": "fast" });
        let headers = HeaderMap::new();
        let (out, decision) = apply_to_route_body("chatgpt-subscription", &json!({}), &original, &headers);
        assert!(out.get("service_tier").is_none());
        assert_eq!(original["service_tier"], json!("fast"));
        assert_eq!(decision.client_requested, Some("priority"));
        assert_eq!(decision.outbound, None);
        assert_eq!(decision.adaptation, Some("stripped_unsupported_provider"));
    }

    #[test]
    fn service_tier_preserves_output_for_supported_unsupported_and_absent() {
        crate::test_support::isolated(
            concat!(module_path!(), "::service_tier_preserves_output_for_supported_unsupported_and_absent"),
            || {
                crate::test_support::ensure_config();
                let _ = config::set_codex_default_service_tier("default");
                let plain = HeaderMap::new();
                let managed = HeaderMap::from_iter([(
                    CLIENT_MANAGED_HEADER.parse().unwrap(),
                    "client".parse().unwrap(),
                )]);
                let empty_account = json!({});

                let unchanged = json!({ "model": "gpt-5.4" });
                let (out, decision) = apply_to_route_body("openai", &empty_account, &unchanged, &plain);
                assert!(matches!(out, Cow::Borrowed(_)), "无变更应走借用路径");
                assert_eq!(out.as_ref(), &unchanged);
                assert!(decision.is_empty());

                let already = json!({ "model": "gpt-5.4", "service_tier": "priority" });
                let (out, decision) = apply_to_route_body("openai", &empty_account, &already, &plain);
                assert!(matches!(out, Cow::Borrowed(_)), "已是目标档位应走借用路径");
                assert_eq!(out.as_ref(), &already);
                assert_eq!(decision.client_requested, Some("priority"));
                assert_eq!(decision.outbound, Some("priority"));
                assert_eq!(decision.adaptation, None);

                let client_fast = json!({ "model": "gpt-5.4", "service_tier": "fast" });
                let (out, decision) = apply_to_route_body("openai", &empty_account, &client_fast, &plain);
                assert!(matches!(out, Cow::Owned(_)));
                assert_eq!(out["service_tier"], json!("priority"));
                assert_eq!(client_fast["service_tier"], json!("fast"));
                assert_eq!(decision.client_requested, Some("priority"));
                assert_eq!(decision.outbound, Some("priority"));
                assert_eq!(decision.adaptation, None);

                let removable = json!({ "model": "gpt-5.4", "service_tier": "default" });
                let (out, decision) = apply_to_route_body("openai", &empty_account, &removable, &plain);
                assert!(matches!(out, Cow::Owned(_)));
                assert!(out.get("service_tier").is_none());
                assert_eq!(removable["service_tier"], json!("default"));
                assert_eq!(decision.client_requested, Some("default"));
                assert_eq!(decision.outbound, None);
                assert_eq!(decision.adaptation, None);

                let (out, decision) = apply_to_route_body("openai", &empty_account, &unchanged, &managed);
                assert!(matches!(out, Cow::Borrowed(_)), "客户端托管且省略字段应保持原体");
                assert_eq!(out.as_ref(), &unchanged);
                assert!(decision.is_empty());

                let overridden = json!({ "model": "gpt-5.4", "service_tier": "fast" });
                let account = json!({ "codexServiceTier": "ultrafast" });
                let (out, decision) = apply_to_route_body("openai", &account, &overridden, &plain);
                assert!(matches!(out, Cow::Owned(_)));
                assert_eq!(out["service_tier"], json!("ultrafast"));
                assert_eq!(overridden["service_tier"], json!("fast"));
                assert_eq!(decision.client_requested, Some("priority"));
                assert_eq!(decision.outbound, Some("ultrafast"));
                assert_eq!(decision.adaptation, Some("account_override"));

                let _ = config::set_codex_default_service_tier("priority");
                let (out, decision) = apply_to_route_body("openai", &empty_account, &unchanged, &plain);
                assert!(matches!(out, Cow::Owned(_)));
                assert_eq!(out["service_tier"], json!("priority"));
                assert!(unchanged.get("service_tier").is_none());
                assert_eq!(decision.client_requested, None);
                assert_eq!(decision.outbound, Some("priority"));
                assert_eq!(decision.adaptation, Some("gateway_default"));

                let (out, decision) = apply_to_route_body("openai", &empty_account, &unchanged, &managed);
                assert!(matches!(out, Cow::Borrowed(_)));
                assert_eq!(out.as_ref(), &unchanged);
                assert!(decision.is_empty());

                let unsupported_clean = json!({ "model": "gpt-5.4" });
                let (out, decision) = apply_to_route_body("chatgpt-subscription", &empty_account, &unsupported_clean, &plain);
                assert!(matches!(out, Cow::Borrowed(_)), "不支持家且无字段应走借用路径");
                assert_eq!(out.as_ref(), &unsupported_clean);
                assert!(decision.is_empty());

                let unsupported_tiered = json!({ "model": "gpt-5.4", "service_tier": "fast" });
                let (out, decision) = apply_to_route_body("chatgpt-subscription", &empty_account, &unsupported_tiered, &plain);
                assert!(matches!(out, Cow::Owned(_)));
                assert!(out.get("service_tier").is_none());
                assert_eq!(unsupported_tiered["service_tier"], json!("fast"));
                assert_eq!(decision.client_requested, Some("priority"));
                assert_eq!(decision.outbound, None);
                assert_eq!(decision.adaptation, Some("stripped_unsupported_provider"));
            },
        );
    }
}
