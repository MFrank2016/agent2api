//! 账号批量管理端点；配置写入复用单账号 apply_patch。

use axum::body::Bytes;
use axum::response::Response;
use serde_json::{json, Map, Value};

use super::accounts::{parse_json_body, store_error};
use crate::server::core::account_store::store_util::token_tail_of;
use crate::server::errors::management_error;
use crate::server::http::ok_json;
use crate::server::ServerState;

const MAX_BATCH_IMPORT_KEYS: usize = 500;

pub async fn batch_accounts(state: &ServerState, body: &Bytes) -> Response {
    let payload = match parse_json_body(&body, "请求内容不是有效 JSON") {
        Ok(value) => value,
        Err(response) => return response,
    };
    // ids 去重 + 过滤空串，逐字照抄 Node 版
    let mut ids: Vec<String> = Vec::new();
    if let Some(items) = payload.get("ids").and_then(Value::as_array) {
        for item in items {
            if let Some(text) = item.as_str() {
                if !text.is_empty() && !ids.iter().any(|existing| existing == text) {
                    ids.push(text.to_string());
                }
            }
        }
    }
    if ids.is_empty() {
        return management_error(400, "缺少要操作的账号 id");
    }
    let action = payload
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();

    let result = match action.as_str() {
        "remove" => state.store().batch_remove(&ids),
        "enable" | "disable" => {
            let enabled = action == "enable";
            state.store().batch_update(&ids, &json!({ "enabled": enabled }))
        }
        "proxy" => {
            // 允许 proxy=null（批量改为直连）；缺字段是显式报错
            let Some(target) = payload.get("proxy") else {
                return management_error(400, "批量修改代理时缺少 proxy 字段");
            };
            state.store().batch_update(&ids, &json!({ "proxy": target }))
        }
        "concurrency" => {
            // 并发上限（0 = 不限）；缺字段是显式报错，值本身由 store 归一
            // （非负整数、封顶 999，与单账号设置面板同一份校验）
            let Some(target) = payload.get("maxConcurrent") else {
                return management_error(400, "批量设置并发上限时缺少 maxConcurrent 字段");
            };
            state
                .store()
                .batch_update(&ids, &json!({ "maxConcurrent": target }))
        }
        "rateLimit" => {
            let Some(target) = payload.get("maxRpm") else {
                return management_error(400, "批量设置请求速率时缺少 maxRpm 字段");
            };
            let mut patch = Map::new();
            patch.insert("maxRpm".to_string(), target.clone());
            if let Some(wait) = payload.get("rpmWaitSeconds") {
                patch.insert("rpmWaitSeconds".to_string(), wait.clone());
            }
            state.store().batch_update(&ids, &Value::Object(patch))
        }
        "usageQuery" => {
            let Some(target) = payload.get("usageQuery") else {
                return management_error(400, "批量查询设置缺少 usageQuery 字段");
            };
            state.store().batch_update(&ids, &json!({ "usageQuery": target }))
        }
        "limiters" => {
            let Some(mode) = payload.get("limiterMode") else {
                return management_error(400, "批量限制器操作缺少 limiterMode 字段");
            };
            let mut patch = Map::new();
            patch.insert("limiterMode".to_string(), mode.clone());
            if let Some(groups) = payload.get("limiterGroups") {
                patch.insert("limiterGroups".to_string(), groups.clone());
            }
            if let Some(rules) = payload.get("limiters") {
                patch.insert("limiters".to_string(), rules.clone());
            }
            state.store().batch_update(&ids, &Value::Object(patch))
        }
        other => {
            return management_error(
                400,
                format!(
                    "不支持的批量操作: {}",
                    if other.is_empty() { "(空)" } else { other }
                ),
            )
        }
    };

    match result {
        Ok(value) => {
            // 响应带上 action，与 Node 版 `{ action, ...result, list }` 一致
            let mut merged = Map::new();
            merged.insert("action".to_string(), Value::String(action));
            if let Some(object) = value.as_object() {
                for (key, item) in object {
                    merged.insert(key.clone(), item.clone());
                }
            }
            ok_json(Value::Object(merged))
        }
        Err(error) => store_error(error),
    }
}

struct BatchImportInput {
    provider_id: String,
    keys: Vec<String>,
    name_prefix: Option<String>,
    enabled: Option<bool>,
}

fn parse_batch_import(payload: &Value) -> Result<BatchImportInput, Response> {
    let provider_id = payload
        .get("providerId")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    if provider_id.is_empty() {
        return Err(management_error(400, "缺少 providerId"));
    }
    if !crate::server::core::custom_providers::is_custom_provider_id(&provider_id) {
        return Err(management_error(
            400,
            format!("不是已注册的自定义提供商 id: {provider_id}"),
        ));
    }
    let Some(raw_keys) = payload.get("keys").and_then(Value::as_array) else {
        return Err(management_error(400, "keys 必须是字符串数组"));
    };
    if raw_keys.is_empty() {
        return Err(management_error(400, "keys 不能为空"));
    }
    if raw_keys.len() > MAX_BATCH_IMPORT_KEYS {
        return Err(management_error(
            400,
            format!("keys 数量超过上限（最多 {MAX_BATCH_IMPORT_KEYS} 条）"),
        ));
    }
    let keys = raw_keys
        .iter()
        .map(|item| item.as_str().map(str::trim).unwrap_or("").to_string())
        .collect();
    let name_prefix = payload
        .get("namePrefix")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let enabled = payload.get("enabled").and_then(Value::as_bool);
    Ok(BatchImportInput {
        provider_id,
        keys,
        name_prefix,
        enabled,
    })
}

pub async fn batch_import(state: &ServerState, body: &Bytes) -> Response {
    let payload = match parse_json_body(body, "请求内容不是有效 JSON") {
        Ok(value) => value,
        Err(response) => return response,
    };
    let input = match parse_batch_import(&payload) {
        Ok(input) => input,
        Err(response) => return response,
    };

    let store = state.store();
    let mut added = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;
    let mut failures: Vec<Value> = Vec::new();
    for (index, key) in input.keys.iter().enumerate() {
        let tail = token_tail_of(key);
        let name = input
            .name_prefix
            .as_ref()
            .map(|prefix| format!("{prefix}-{:03}", index + 1));
        let result =
            store.add_custom_account(&input.provider_id, &json!({ "apiKey": key }), name.as_deref());
        let upsert = match result {
            Ok(upsert) => upsert,
            Err(error) => {
                failed += 1;
                failures.push(json!({
                    "index": index,
                    "tokenTail": tail,
                    "message": error.message,
                }));
                continue;
            }
        };
        if let Some(flag) = input.enabled {
            let account_id = upsert
                .account
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if let Err(error) =
                store.apply_initial_account_settings(&account_id, &json!({ "enabled": flag }), false)
            {
                failed += 1;
                failures.push(json!({
                    "index": index,
                    "tokenTail": tail,
                    "message": error.message,
                }));
                continue;
            }
        }
        if upsert.created {
            added += 1;
        } else {
            skipped += 1;
        }
    }
    ok_json(json!({
        "added": added,
        "skipped": skipped,
        "failed": failed,
        "failures": failures,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;

    #[test]
    fn batch_import_rejects_empty_keys() {
        let error = parse_batch_import(&json!({ "providerId": "custom-x", "keys": [] }))
            .err()
            .expect("空 keys 应被拒绝");
        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn batch_import_rejects_too_many_keys() {
        let keys: Vec<Value> = (0..=MAX_BATCH_IMPORT_KEYS)
            .map(|i| Value::String(format!("k{i}")))
            .collect();
        let error = parse_batch_import(&json!({ "providerId": "custom-x", "keys": keys }))
            .err()
            .expect("超限 keys 应被拒绝");
        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn batch_import_rejects_non_custom_provider() {
        let error = parse_batch_import(&json!({ "providerId": "workbuddy", "keys": ["k1"] }))
            .err()
            .expect("非自定义提供商应被拒绝");
        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    }
}
