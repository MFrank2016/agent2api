//! GET/PUT `/api/routing` + GET `/api/routing/queue` —— 账号路由设置的**兼容别名**
//! 与**队列可见化**。
//!
//! ── /api/routing（统一端点 `/api/routing-strategy` 的别名）─────────
//! 读写的是同一份配置（`api::routing_strategy::apply_object`）。GET 返回统一的
//! JSON，额外附一个旧字符串字段 `routingStrategy`（`order` / `rotate` / `provider` / `usage`）
//! 供旧读取方；PUT 接受统一的 patch，也接受旧形态的 `routingStrategy` 字符串
//! （翻成统一的 `default`）。**新界面一律走 `/api/routing-strategy`**，这条别名
//! 只为兼容而保留。
//!
//! ── /api/routing/queue（队列可见化，账号页面板的数据源）────────
//! 回答「按当前策略，这个模型的候选账号会怎么排、谁被跳过、为什么」。
//! **排序实现与转发选路是同一个函数**（`routing::plan_route`）—— 转发那次
//! 怎么排，这里就怎么画；两处若各写一份，界面标的顺序迟早和实际转发分叉
//! （这正是「候选队列可见化」要消灭的那类问题）。
//!
//! 与 `/api/session` 的 `routedAccountId` 的关系：那个字段只回答「队首是谁」
//! （★ 的数据源，保持不变），本端点给的是**整张清单 + 原因句** —— 面板要
//! 展示每一位，顺带把被跳过者也摆出来（禁用 / 冷却 / 并发满 / 限制器 /
//! 无凭证各有各的原因，用户不用再猜）。
//!
//! `model` 查询参数可省：省略（或空）时按「不限模型」的全局队列展开
//! （不收窄到「提供该模型的家」）—— 面板在没有模型上下文时也有得画。

use std::collections::{HashMap, HashSet};

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::response::Response;
use serde_json::{json, Value};

use crate::server::config;
use crate::server::core::providers::router;
use crate::server::core::routing::{self, RoutingStrategy};
use crate::server::errors;
use crate::server::http::{ok_json, parse_body};
use crate::server::ServerState;

/// GET /api/routing —— 统一端点 `/api/routing-strategy` 的兼容别名。
pub async fn get_routing(State(_state): State<ServerState>) -> Response {
    ok_json(with_legacy_strategy(super::routing_strategy::routing_json()))
}

/// PUT /api/routing —— 统一 patch，另接受旧形态的 `routingStrategy` 字符串。
///
/// 粘性模式变化（`auto` / `session` / `turn` / `off` 之间切换）时清空全部会话
/// 绑定：旧的绑定是按**上一套**粘性语义建立的（例如 `session` 下按会话、`turn`
/// 下按单轮），沿用会让新模式下选到「本该轮换却还钉在原账号」的结果。只在真正
/// 变化时清，避免每次保存都打断正在进行的会话。
pub async fn put_routing(State(state): State<ServerState>, body: Bytes) -> Response {
    let payload = match parse_body(&body) {
        Ok(value) => value,
        Err(error) => return errors::management_error(400, error.message),
    };
    let Some(source) = payload.as_object() else {
        return errors::management_error(400, "请求体必须是 JSON 对象");
    };
    let mut object = source.clone();
    // 旧形态：`routingStrategy` 是字符串（`order` / `rotate` / `usage` 或新档位 id）
    // → 翻成统一的 `default`。未知值当场 400（与统一端点同一口径）。
    if let Some(value) = object.remove(config::KEY_ROUTING_STRATEGY) {
        if !value.is_null() {
            let Some(text) = value.as_str() else {
                return errors::management_error(
                    400,
                    format!("{} 必须是字符串", config::KEY_ROUTING_STRATEGY),
                );
            };
            let Some(mapped) = legacy_strategy(text) else {
                return errors::management_error(400, format!("未知的路由策略「{text}」"));
            };
            // 显式对象形态优先：只写 legacy 字符串时补上 `default`，
            // 请求体已带 `default` 时不得被字符串形态覆盖。
            object
                .entry(config::KEY_ROUTING_STRATEGY_DEFAULT.to_string())
                .or_insert_with(|| Value::String(mapped.as_str().to_string()));
        }
    }
    let previous_sticky = config::routing_settings().sticky;
    if let Err(message) = super::routing_strategy::apply_object(&object) {
        return errors::management_error(400, message);
    }
    if previous_sticky != config::routing_settings().sticky {
        state.upstream().clear_route_sticky(None, None);
    }
    ok_json(with_legacy_strategy(super::routing_strategy::routing_json()))
}

/// 旧字符串 → 策略（写侧口径：未知给 `None`，由调用方报 400）。
///
/// 迁移表与读侧（`RoutingStrategy::from_config`）**同一份**：`rotate` 是上游的
/// 「整表轮转」→ `global-round-robin`，`provider` 是「家内轮询」→ `round-robin`
/// —— 两个轮询边界必须分开，早先 `rotate`→`round-robin` 把全局轮转降级成了家内轮转。
fn legacy_strategy(text: &str) -> Option<RoutingStrategy> {
    match text.trim().to_ascii_lowercase().as_str() {
        "order" => Some(RoutingStrategy::Priority),
        "rotate" => Some(RoutingStrategy::GlobalRoundRobin),
        "provider" => Some(RoutingStrategy::RoundRobin),
        "usage" => Some(RoutingStrategy::BalanceWeighted),
        _ => RoutingStrategy::parse(text),
    }
}

/// 在统一 JSON 上补一个旧字符串字段 `routingStrategy`（旧界面 / 旧脚本读它）。
/// 只映射 `priority` → `order`、`round-robin` → `provider`、`global-round-robin`
/// → `rotate`，其余给新档位 id（与 `legacy_strategy` 对称）。
fn with_legacy_strategy(mut value: Value) -> Value {
    let default = config::routing_strategy_settings().default;
    let legacy = match default {
        RoutingStrategy::Priority => "order",
        RoutingStrategy::RoundRobin => "provider",
        RoutingStrategy::GlobalRoundRobin => "rotate",
        other => other.as_str(),
    };
    if let Some(object) = value.as_object_mut() {
        object.insert(
            config::KEY_ROUTING_STRATEGY.to_string(),
            Value::String(legacy.to_string()),
        );
    }
    value
}

/// 路由附加维度的 JSON（`/api/routing/workspace` 的 `settings` 字段）。
///
/// **这个面是上游 profile 契约**：`RoutingProfile::validate_shape` 只接受
/// `order` / `rotate` / `provider`，所以这里必须给映射后的展示档位，不能直接
/// 给本地 7 档 id（否则 `PUT /api/routing/profile` 一律 400）。权威策略仍由
/// `/api/routing-strategy`（对象形态）与 `/api/routing`（`with_legacy_strategy`）
/// 承载，二者互不影响。
pub(crate) fn routing_json(settings: config::RoutingSettings) -> Value {
    json!({
        config::KEY_ROUTING_STRATEGY: config::routing_strategy_display_id(
            config::routing_strategy_settings().default,
        ),
        config::KEY_ROUTING_STICKY: settings.sticky.as_str(),
        config::KEY_ROUTING_PRIORITY: settings.priority.as_str(),
        config::KEY_ROUTING_FAILOVER_BACKOFF: settings.failover_backoff,
        config::KEY_ROUTING_SINK: settings.sink,
        config::KEY_ROUTING_BREAKER_ENABLED: settings.breaker_enabled,
        config::KEY_ROUTING_BREAKER_THRESHOLD: settings.breaker_threshold,
        config::KEY_ROUTING_BREAKER_TIMEOUT: settings.breaker_timeout_seconds,
        config::KEY_ROUTING_BREAKER_SUCCESS: settings.breaker_success_threshold,
        config::KEY_ROUTING_SHADOW_QUOTA_KIND: settings.shadow_quota_kind,
        config::KEY_ROUTING_PROVIDER_PREFIXED_MODELS: settings.provider_prefixed_models,
    })
}

/// GET /api/routing/queue?model=
pub async fn get_routing_queue(
    State(state): State<ServerState>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let model = params
        .get("model")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    match tokio::task::spawn_blocking(move || queue_json(&state, model)).await {
        Ok(value) => ok_json(value),
        Err(error) => errors::management_error(500, format!("读取候选队列失败: {error}")),
    }
}

/// 候选队列的 JSON（`/api/routing/queue` 与工作台共用同一份实现）。
pub(crate) fn queue_json(state: &ServerState, model: Option<String>) -> Value {
    let accounts = routing::accounts_of(&state.store().list_visible_accounts());
    queue_for_accounts(state, model, &accounts)
}

pub(crate) fn queue_for_accounts(state: &ServerState, model: Option<String>, accounts: &[Value]) -> Value {
    if let Some(group) = model.as_deref().and_then(|model| config::routing_profiles().group_for_model(model).cloned()) {
        return super::routing_groups::group_queue(state, group);
    }
    let snapshot = config::current();
    // 候选收窄：点名了模型 → 只留「清单里有它的家」（与转发同一张家清单，
    // `route_for_forward`）；没点名 → 全部账号。与 session.rs 的 ★ 推算同一取材。
    let providers: Vec<String> = match &model {
        Some(model) => router::route_for_forward(model),
        None => Vec::new(),
    };
    let scoped: Vec<Value> = match model.as_deref() {
        Some(_) => accounts
            .iter()
            .filter(|account| providers.contains(&routing::provider_of(account).to_string()))
            .cloned().collect(),
        None => accounts.to_vec(),
    };
    let scoped = crate::server::core::routing_scope::apply_accounts(
        &scoped,
        model.as_deref().unwrap_or(""),
    );
    let routable: Vec<Value> = scoped
        .iter()
        .filter(|account| {
            !crate::server::core::providers::readiness::gated(routing::provider_of(account))
        })
        .cloned()
        .collect();
    let scoped = if routable.is_empty() { scoped } else { routable };
    let now = crate::server::logging::now_ms();
    let counts: HashMap<String, usize> = state
        .upstream()
        .connections()
        .snapshot()
        .into_iter()
        .collect();
    let keys = routing::CooldownKeys::new(model.as_deref().unwrap_or(""));
    // 限制器软跳过与转发的选路同一判据（被拦的账号在面板上也是「跳过」，
    // 原因写明是限制器而不是限流 —— 两回事）
    let facts = crate::server::core::limiter::sources::facts();
    let limiter_counts = crate::server::core::limiter::counter::facts();
    let mut free_cache = crate::server::core::limiter::evaluate::FreeModelCache::default();
    let mut limiter_blocked: HashSet<String> = HashSet::new();
    let mut limiter_reasons: HashMap<String, (String, i64)> = HashMap::new();
    let mut limiter_deprioritized: HashMap<String, (String, i64)> = HashMap::new();
    for account in &scoped {
        let Some(id) = routing::account_id(account) else { continue };
        let key = crate::server::core::routing_groups::attempt_key(account);
        let model_key = keys.for_account(account);
        if let Some(info) = crate::server::core::limiter::evaluate::block_info_cached(
            account, &model_key, &facts, &limiter_counts, now, &mut free_cache,
        ) {
            limiter_blocked.insert(id.to_string());
            if !info.0.is_empty() || info.1 > 0 {
                limiter_reasons.insert(key, info);
            }
        } else if let Some(info) = crate::server::core::limiter::evaluate::deprioritized_info_cached(
            account, &model_key, &facts, &limiter_counts, now, &mut free_cache,
        ) {
            limiter_deprioritized.insert(key, info);
        }
    }
    let settings = config::routing_settings_for_model(model.as_deref().unwrap_or(""));
    let strategies = config::routing_strategy_settings();
    // 余额事实表：余额加权的权重来源（未知余额的账号不在表里）
    let balances: HashMap<String, f64> = crate::server::core::usage_records::balance_facts()
        .into_iter()
        .filter_map(|(id, fact)| fact.remaining.map(|remaining| (id, remaining)))
        .collect();
    // 面板只**看**当前状态，不做粘性查找、不推进有状态策略（游标 / LRU / 加权轮询）
    // —— 预演不该刷新任何会话的计时，也不该消耗下一次轮询
    let routing_state = state.upstream().routing();
    let facts = state.upstream().route_queue_facts(now);
    // 队列面板是预演：RPM 只查不占（`rpm_blocked_accounts` 用 `wait_ms`），
    // 不会因为刷新一次面板就吃掉真实配额；逐家账号上限与转发同一份汇总口径。
    let rpm_blocked = state.upstream().rpm_blocked_accounts(&scoped, now);
    let max_accounts = routing::max_accounts_by_provider(&scoped);
    let rpm_used = state.upstream().rate_limiter().used_snapshot();
    let meta = routing::PlanMeta {
        strategies: &strategies,
        state: &routing_state,
        balances: &balances,
        model: model.as_deref().unwrap_or(""),
        advance: false,
        sunk: &facts.sunk,
        resting: &facts.resting,
        account_resting: &facts.account_resting,
        model_resting: &facts.model_resting,
        open: &facts.open,
        limiter_blocked: &limiter_blocked,
        sticky_account: None,
        rpm_blocked: &rpm_blocked,
        max_accounts: &max_accounts,
        sticky_beats_order: settings.priority.sticky_beats_order(),
        rpm_used: Some(&rpm_used),
    };
    let plan = routing::plan_route(&scoped, &keys, &counts, &[], now, &meta);
    let entry_json = |entry: &routing::PlanEntry| {
        json!({
            "id": entry.id,
            "name": entry.name,
            "provider": entry.provider,
            "providerLabel": crate::server::core::providers::label_of(&entry.provider),
            "state": entry.state,
            "reason": entry.reason,
            "resetAt": if entry.reset_at > 0 { Value::from(entry.reset_at) } else { Value::Null },
            "priority": entry.account.get("priority").cloned().unwrap_or(Value::Null),
        })
    };
    json!({
        "strategy": strategies.default.as_str(),
        "sticky": settings.sticky.as_str(),
        "priority": settings.priority.as_str(),
        "model": model.clone().map(Value::String).unwrap_or(Value::Null),
        "modelKnown": model.as_ref().map(|_| !providers.is_empty()),
        "lastRequestModel": snapshot.last_request_model(),
        "pickedId": plan.ordered.first().map(|entry| entry.id.clone()).unwrap_or_default(),
        "ordered": plan.ordered.iter().map(entry_json).collect::<Vec<_>>(),
        "blocked": plan.blocked.iter().map(entry_json).collect::<Vec<_>>(),
    })
}
