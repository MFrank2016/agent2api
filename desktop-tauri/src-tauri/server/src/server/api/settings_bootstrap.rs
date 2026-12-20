//! `GET /api/settings/bootstrap` —— 设置页一次取齐所有只读配置，避免进入设置页时并发 25+ 条小请求阻塞低带宽通道。

use axum::extract::{Query, State};
use axum::response::Response;
use serde_json::{json, Value};
use std::collections::HashMap;

use super::{
    backup_api, captcha, client_identification, config_api, cors, debug_api, image_compress,
    model_meta, notifications, panel, panel_oauth, privacy, prompt_rules, queue_api,
    reasoning_collapse, role_compat, sanitize, stats_api, storage_api, stream_keepalive,
    timeouts_api, usage_schedule, web_tools,
};
use crate::server::http::ok_json;
use crate::server::ServerState;

async fn batch_core(_state: &ServerState) -> (Value, Value, Value, Value, Value, Value, Value, Value, Value) {
    tokio::join!(
        async { stats_api::retention_snapshot() },
        async { timeouts_api::snapshot() },
        async { stream_keepalive::snapshot() },
        async { queue_api::snapshot() },
        async { image_compress::snapshot() },
        debug_api::bootstrap_snapshot(),
        async { sanitize::snapshot() },
        async { privacy::snapshot() },
        async { role_compat::snapshot() },
    )
}

async fn batch_features(state: &ServerState) -> (Value, Value, Value, Value, Value, Value, Value, Value) {
    tokio::join!(
        async { reasoning_collapse::snapshot() },
        async { cors::snapshot() },
        storage_api::snapshot(state),
        async { panel::panel_account_snapshot().await },
        model_meta::snapshot(),
        async { crate::server::core::model_pricing::settings_view() },
        async { backup_api::restore_progress_snapshot() },
        async { config_api::snapshot() },
    )
}

async fn batch_panels(state: &ServerState) -> (Value, Value, Value, Value, Value, Value, Value, Value) {
    tokio::join!(
        web_tools::snapshot(),
        async { captcha::snapshot(state) },
        async { panel_oauth::snapshot() },
        async { notifications::snapshot() },
        async {
            tokio::task::spawn_blocking(crate::server::core::cloud_sync::settings_json)
                .await
                .unwrap_or(Value::Null)
        },
        async { client_identification::snapshot() },
        async { usage_schedule::snapshot() },
        prompt_rules::snapshot(state),
    )
}

/// GET /api/settings/bootstrap —— 分批并行汇总设置页首屏所需配置快照。
pub async fn get_bootstrap(
    State(state): State<ServerState>,
    Query(_query): Query<HashMap<String, String>>,
) -> Response {
    let (
        (retention, timeouts, stream_keepalive, queue, image_compress, debug, sanitize, privacy, developer_role_compat),
        (reasoning_collapse, cors, storage, panel_account, models_metadata, model_pricing, backup_progress, config),
        (web_tool_emulation, captcha, oauth_settings, notifications, cloud_sync, client_identification, usage_schedule, prompt_rules),
    ) = tokio::join!(
        batch_core(&state),
        batch_features(&state),
        batch_panels(&state),
    );

    ok_json(json!({
        "retention": retention,
        "timeouts": timeouts,
        "streamKeepalive": stream_keepalive,
        "queue": queue,
        "imageCompress": image_compress,
        "debug": debug,
        "sanitize": sanitize,
        "privacy": privacy,
        "developerRoleCompat": developer_role_compat,
        "reasoningCollapse": reasoning_collapse,
        "cors": cors,
        "storage": storage,
        "panelAccount": panel_account,
        "modelsMetadata": models_metadata,
        "modelPricing": model_pricing,
        "backupProgress": backup_progress,
        "config": config,
        "webToolEmulation": web_tool_emulation,
        "captcha": captcha,
        "oauthSettings": oauth_settings,
        "notifications": notifications,
        "cloudSync": cloud_sync,
        "clientIdentification": client_identification,
        "usageSchedule": usage_schedule,
        "promptRules": prompt_rules,
    }))
}
