use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::server::core::{
    account_store::{AccountStore, RoutingSnapshot},
    custom_providers,
    key_scope::KeyScope,
    models::model_id,
    providers::{self, catalog, images::{self, ImageOperation}},
    routing,
};
use crate::server::errors::GatewayError;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ImageTarget {
    pub provider: String,
    pub model: String,
    pub account_id: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ImageConfig {
    pub generation: ImageTarget,
    pub editing: Option<ImageTarget>,
    pub max_images: u32,
    pub max_concurrency: u32,
    pub retention_hours: u32,
    pub storage_mb: u32,
}

impl Default for ImageConfig {
    fn default() -> Self {
        Self { generation: ImageTarget::default(), editing: None, max_images: 1,
            max_concurrency: 2, retention_hours: 24, storage_mb: 512 }
    }
}

pub(super) fn deserialize_stored<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<ImageConfig>, D::Error> {
    let value = Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
}

pub fn load() -> Option<ImageConfig> {
    loaded_from(&super::load())
}

pub(super) fn loaded_from(config_value: &super::ToolConfig) -> Option<ImageConfig> {
    let config = config_value.image_generation.clone()?;
    if !(1..=10).contains(&config.max_images) || !(1..=8).contains(&config.max_concurrency)
        || !(1..=168).contains(&config.retention_hours) || !(64..=4096).contains(&config.storage_mb) {
        return None;
    }
    Some(config)
}

fn unavailable(message: impl Into<String>) -> GatewayError {
    GatewayError::with_status(400, message).with_code("image_configuration")
}

pub fn target(config: &ImageConfig, operation: ImageOperation) -> Result<&ImageTarget, GatewayError> {
    match operation {
        ImageOperation::Generate => Ok(&config.generation),
        ImageOperation::Edit => config.editing.as_ref().ok_or_else(|| unavailable("尚未启用参考图编辑")),
    }
}

fn available_image_models(store: &AccountStore) -> Vec<Value> {
    let view = catalog::manage_view(store);
    let mut models: Vec<Value> = view
        .get("models")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|model| {
            model["enabled"].as_bool() == Some(true)
                && (model["supports_image_generation"].as_bool() == Some(true)
                    || model["supports_image_editing"].as_bool() == Some(true))
        })
        .map(|model| {
            json!({
                "id": model["id"],
                "provider": model["provider"],
                "provider_label": model["providerLabel"],
                "generation": model["supports_image_generation"].as_bool() == Some(true),
                "editing": model["supports_image_editing"].as_bool() == Some(true),
            })
        })
        .collect();
    for (provider, items) in providers::custom::catalog_providers(store) {
        let provider_label = custom_providers::label_of(&provider).unwrap_or_else(|| provider.clone());
        for item in items {
            let generation = images::provider_model_supports_generation(&provider, &item);
            let editing = images::provider_model_supports_editing(&provider, &item);
            if !generation && !editing {
                continue;
            }
            let id = model_id(&item);
            if id.is_empty() {
                continue;
            }
            models.push(json!({
                "id": id,
                "provider": provider,
                "provider_label": provider_label,
                "generation": generation,
                "editing": editing,
            }));
        }
    }
    models
}

pub fn validate_target(store: &AccountStore, target: &ImageTarget, operation: ImageOperation) -> Result<(), GatewayError> {
    let snapshot = store.routing_snapshot();
    let models = available_image_models(store);
    validate_target_with(&models, &snapshot, target, operation)
}

fn validate_target_with(
    models: &[Value],
    snapshot: &RoutingSnapshot,
    target: &ImageTarget,
    operation: ImageOperation,
) -> Result<(), GatewayError> {
    if target.provider.is_empty() || target.model.is_empty() {
        return Err(unavailable("请选择生图提供商与模型"));
    }
    let capability = match operation {
        ImageOperation::Generate => "generation",
        ImageOperation::Edit => "editing",
    };
    let available = models.iter().any(|model| {
        model["provider"].as_str() == Some(&target.provider)
            && model["id"].as_str() == Some(&target.model)
            && model[capability].as_bool() == Some(true)
    });
    if !available {
        return Err(unavailable("所选图片模型已停用或不支持该能力，请检查账号、插件与模型目录"));
    }
    let accounts: Vec<Value> = snapshot.accounts.iter().map(|account| account.as_ref().clone()).collect();
    let candidates = crate::server::core::routing_scope::apply_accounts(&accounts, &target.model);
    if !candidates.iter().any(|account| {
        routing::provider_of(account) == target.provider && account["enabled"].as_bool() != Some(false)
            && routing::account_id(account).is_some_and(|id| {
                (target.account_id.is_empty() || id == target.account_id)
                    && snapshot.by_id.get(id).is_some_and(|row| {
                        row.get("provider").and_then(Value::as_str) == Some(target.provider.as_str())
                            && row.get("enabled").and_then(Value::as_bool) != Some(false)
                            && row.get("hasCredentials").and_then(Value::as_bool) == Some(true)
                    })
            })
    }) {
        return Err(unavailable("没有符合当前路由的已启用生图账号，固定账号失效时不会自动换号"));
    }
    Ok(())
}

pub fn restrict_scope(scope: Option<&KeyScope>, target: &ImageTarget) -> Result<KeyScope, GatewayError> {
    let scope = scope.cloned().unwrap_or_default();
    if !scope.allows_model(&target.model) {
        return Err(GatewayError::with_status(403, "当前网关 Key 无权使用所选图片模型").with_code("permission_denied"));
    }
    scope.restrict_image_target(&target.provider, &target.account_id).ok_or_else(|| {
        GatewayError::with_status(403, "当前网关 Key 无权使用所选生图提供商").with_code("permission_denied")
    })
}

pub fn save(store: &AccountStore, mut config: ImageConfig) -> Result<Value, GatewayError> {
    for item in std::iter::once(&mut config.generation).chain(config.editing.iter_mut()) {
        item.provider = item.provider.trim().to_string();
        item.model = item.model.trim().to_string();
        item.account_id = item.account_id.trim().to_string();
    }
    if !(1..=10).contains(&config.max_images) || !(1..=8).contains(&config.max_concurrency)
        || !(1..=168).contains(&config.retention_hours) || !(64..=4096).contains(&config.storage_mb) {
        return Err(unavailable("数量须为 1–10，并发须为 1–8，保留时间须为 1–168 小时，存储须为 64–4096 MiB"));
    }
    let snapshot = store.routing_snapshot();
    let models = available_image_models(store);
    validate_target_with(&models, &snapshot, &config.generation, ImageOperation::Generate)?;
    if let Some(editing) = &config.editing {
        validate_target_with(&models, &snapshot, editing, ImageOperation::Edit)?;
    }
    super::update(|value| value.image_generation = Some(config)).map_err(unavailable)?;
    Ok(management_view_with(
        load(),
        &models,
        &snapshot,
        super::timeout_seconds(super::IMAGE_GENERATION_SERVICE_ID),
    ))
}

pub fn clear() -> Result<(), GatewayError> {
    super::update(|value| value.image_generation = None).map(|_| ()).map_err(unavailable)
}

pub fn management_view(store: &AccountStore) -> Value {
    let snapshot = store.routing_snapshot();
    let models = available_image_models(store);
    management_view_with(
        load(),
        &models,
        &snapshot,
        super::timeout_seconds(super::IMAGE_GENERATION_SERVICE_ID),
    )
}

fn management_view_with(
    config: Option<ImageConfig>,
    models: &[Value],
    snapshot: &RoutingSnapshot,
    timeout_seconds: u64,
) -> Value {
    let accounts: Vec<Value> = snapshot.accounts.iter()
        .filter(|account| models.iter().any(|model| model["provider"].as_str() == Some(routing::provider_of(account))))
        .filter_map(|account| {
            let id = routing::account_id(account)?;
            Some(json!({ "id": id, "name": routing::account_name(account, id), "provider": routing::provider_of(account),
                "enabled": account["enabled"].as_bool() != Some(false) }))
        }).collect();
    let generation_error = config.as_ref().and_then(|value| validate_target_with(models, snapshot, &value.generation, ImageOperation::Generate).err()).map(|error| error.message);
    let editing_error = config.as_ref().and_then(|value| value.editing.as_ref())
        .and_then(|value| validate_target_with(models, snapshot, value, ImageOperation::Edit).err()).map(|error| error.message);
    json!({ "config": config, "defaults": ImageConfig::default(), "models": models, "accounts": accounts,
        "generation_error": generation_error, "editing_error": editing_error,
        "timeout_seconds": timeout_seconds })
}

pub fn editing_available(store: &AccountStore, scope: Option<&KeyScope>) -> bool {
    load().and_then(|config| config.editing).is_some_and(|target| {
        restrict_scope(scope, &target).is_ok() && validate_target(store, &target, ImageOperation::Edit).is_ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};

    fn snapshot_with(accounts: Vec<Value>) -> RoutingSnapshot {
        let arcs: Vec<Arc<Value>> = accounts.into_iter().map(Arc::new).collect();
        let mut by_id = HashMap::new();
        let mut by_provider: HashMap<String, Vec<Arc<Value>>> = HashMap::new();
        let mut available_providers = HashSet::new();
        let mut forwarding_providers = HashSet::new();
        for account in &arcs {
            let id = account.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            by_id.insert(id, account.clone());
            let provider = routing::provider_of(account).to_string();
            by_provider.entry(provider.clone()).or_default().push(account.clone());
            if account.get("enabled").and_then(Value::as_bool) != Some(false)
                && account.get("hasCredentials").and_then(Value::as_bool) == Some(true)
            {
                available_providers.insert(provider.clone());
            }
            forwarding_providers.insert(provider);
        }
        let public_accounts = arcs.clone();
        let public_by_id = by_id.clone();
        RoutingSnapshot {
            stored_names: vec![String::new(); arcs.len()],
            accounts: arcs,
            by_id,
            by_provider,
            public_accounts,
            public_by_id,
            onboarding_settled: HashMap::new(),
            available_providers,
            forwarding_providers,
        }
    }

    fn image_models() -> Vec<Value> {
        vec![json!({
            "id": "img-1",
            "provider": "custom-demo",
            "provider_label": "Demo",
            "generation": true,
            "editing": false,
        })]
    }

    #[test]
    fn image_config_management_view_builds_catalog_once() {
        let models = image_models();
        let snapshot = snapshot_with(vec![json!({
            "id": "acc-1",
            "provider": "custom-demo",
            "name": "图片账号",
            "enabled": true,
            "hasCredentials": true,
        })]);
        let config = ImageConfig {
            generation: ImageTarget {
                provider: "custom-demo".into(),
                model: "img-1".into(),
                account_id: "acc-1".into(),
            },
            ..Default::default()
        };
        let view = management_view_with(Some(config), &models, &snapshot, 300);
        assert_eq!(view["models"].as_array().map(Vec::len), Some(1));
        assert_eq!(view["accounts"].as_array().map(Vec::len), Some(1));
        assert_eq!(view["accounts"][0]["id"], json!("acc-1"));
        assert_eq!(view["generation_error"], Value::Null);
        assert_eq!(view["editing_error"], Value::Null);
        assert_eq!(view["timeout_seconds"], json!(300));
    }

    #[test]
    fn validate_target_uses_snapshot_index_for_account_lookup() {
        let models = image_models();
        let snapshot = snapshot_with(vec![
            json!({"id": "acc-enabled", "provider": "custom-demo", "enabled": true, "hasCredentials": true}),
            json!({"id": "acc-no-cred", "provider": "custom-demo", "enabled": true, "hasCredentials": false}),
            json!({"id": "acc-disabled", "provider": "custom-demo", "enabled": false, "hasCredentials": true}),
            json!({"id": "acc-other", "provider": "custom-other", "enabled": true, "hasCredentials": true}),
        ]);
        let target = |account_id: &str| ImageTarget {
            provider: "custom-demo".into(),
            model: "img-1".into(),
            account_id: account_id.into(),
        };
        assert!(validate_target_with(&models, &snapshot, &target("acc-enabled"), ImageOperation::Generate).is_ok());
        for account_id in ["acc-missing", "acc-no-cred", "acc-disabled", "acc-other"] {
            let error = validate_target_with(&models, &snapshot, &target(account_id), ImageOperation::Generate)
                .expect_err("不应通过校验");
            assert_eq!(error.message, "没有符合当前路由的已启用生图账号，固定账号失效时不会自动换号");
        }
        let bad_model = ImageTarget { model: "img-unknown".into(), ..target("acc-enabled") };
        let error = validate_target_with(&models, &snapshot, &bad_model, ImageOperation::Generate)
            .expect_err("不存在的模型不应通过校验");
        assert_eq!(error.message, "所选图片模型已停用或不支持该能力，请检查账号、插件与模型目录");
    }
}
