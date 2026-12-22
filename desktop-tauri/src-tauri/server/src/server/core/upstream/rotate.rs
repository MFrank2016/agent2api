//! 账号选路与 429 轮换（从 mod.rs 拆出，单文件行数约定）。
//!
//! 对应 Node 版 workbuddy-upstream-client.mjs 的这几段：
//!   selectTargetAccount   三级选路（优先级挑 → 全限额/全忙时恢复最早或按余量挤占 → 全禁用报 503）
//!   withProxyNotice       代理解析失败时记日志并回退直连
//!   requireSession        无可用登录态时报 401
//!   markAccountLimited    限额标记落盘 + 恢复时间文案
//!   reportLimitEvent      429 结构化事件上报（桌面端日志页的「账号 A → B」链路）
//!
//! ── 为什么是自由函数而不是 `impl UpstreamService` 的方法 ──────
//! 这些函数无一例外都要「读账号存储 + 读/写限额 + 打日志」，本质是对
//! 账号存储的操作，而不是转发器自身的行为；拆成 `fn(&UpstreamService, ...)`
//! 后 mod.rs 只保留「一次转发的编排」，两类关注点不再互相淹没。
//! 作为 `mod.rs` 的子模块声明（`mod rotate;`），它可以直接看到
//! `UpstreamService` 的私有字段（Rust 的私有项对后代模块可见），
//! 所以不需要为它们开访问器。
//!
//! ── 全局一条队列：候选集合 = 「能提供该模型的那些 provider」的全部账号 ──
//! 选路入口收一个 `providers` 集合（`router::route_for_forward` 给出的、清单里
//! 有这个模型名的家），候选账号先按 `account.provider ∈ providers` 过滤，再按
//! **全局**优先级挑 —— 四家账号混在同一条队里，谁的号小谁先用。
//! 「workbuddy 的请求不会借到 raccoon 的账号」这条仍然成立：raccoon 若不提供
//! 这个模型名，它就不在 `providers` 里。限额冷却键仍是账号记录内的
//! `rateLimits[model]`，账号唯一确定 provider，无需改结构。
//!
//! ── 冷却键里的 `model` 是**上游真名**（本文件另一个要紧的口径）──────
//! 上面那个「账号唯一确定 provider」的结论正是真名解析的前提：同一个请求名
//! 在 workbuddy 与 catpaw 两家可能各自映射到**不同**的上游模型，而每条账号
//! 记录只属于一家，所以「按账号所属的家解析真名」永远只有一个答案。
//! 判定侧用 [`routing::CooldownKeys`]，写入侧（`mark_account_limited`）由调用方
//! 传入已经解析好的真名 —— 两处必须同源，否则冷却会写在一个键上、查在另一个
//! 键上（那正是 2026-09 那次「映射生效了、请求却仍然打到已限额账号」的成因，
//! 见 `routing::CooldownKeys` 的说明）。
//!
//! ── 11128 退避去哪了 ───────────────────────────────────────
//! 改造前 `request_with_waf_retry` 在本文件里（含「11128 → 10s/25s」的判定）。
//! 那个码是 workbuddy 的专属知识，已随转发改造搬进
//! `providers::workbuddy::retry_advice`；**重试循环**留在编排层
//! （`provider_loop::send_with_retry`），因为「重试几次、打什么日志」
//! 是编排职责（架构文档 §4.3）。

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

use crate::server::config;
use crate::server::core::providers::error_kind::{classify_quota_kind, QuotaKind};
use crate::server::core::providers::readiness;
use crate::server::core::routing;
use crate::server::errors::{self, GatewayError};
use crate::server::logging;

use super::{account_display, format_reset_text, has_access_token, priority_of, RouteTarget,
            UpstreamService};
use super::rpm::RpmWindow;

/// 取指定账号的会话；`account_id` 为 None 时回落到**该 provider 的**默认登录态。
///
/// 没有可用登录态时报 401（文案对齐 Node 的 requireSession，去掉
/// 「node server.mjs --login」那半句 —— 壳内 Rust 版没有那个命令行入口）。
///
/// `provider` 是本次转发要用的 provider id：默认登录态的派生必须收窄到它，
/// 否则「只有 raccoon 账号」的机器上 workbuddy 请求会借到 raccoon 的凭证。
pub(super) async fn session_for(
    service: &UpstreamService,
    provider: &str,
    account_id: Option<&str>,
) -> Result<Value, GatewayError> {
    if let Some(id) = account_id {
        let service = service.clone();
        let id = id.to_string();
        let provider = provider.to_string();
        return crate::server::core::blocking::run(move || {
            let unavailable = || GatewayError::with_status(
                401, "指定账号不存在、无可用凭证或不属于当前提供商；未回退到其他账号",
            );
            if service.store.account_provider_of(&id).as_deref() != Some(provider.as_str()) {
                return Err(unavailable());
            }
            if crate::server::core::providers::subscriptions::contains(&provider) {
                return service.store.plugin_account(&id)
                    .filter(|account| account.get("provider").and_then(Value::as_str) == Some(provider.as_str()))
                    .ok_or_else(unavailable);
            }
            let mut entry = service.store.get_session_by_id(&id)
                .filter(|_| service.store.account_provider_of(&id).as_deref() == Some(provider.as_str()))
                .ok_or_else(unavailable)?;
            if let Some(session) = entry.session.as_object_mut() {
                session.insert("id".to_string(), Value::String(entry.id));
            }
            Ok(entry.session)
        }).await?;
    }
    let session = service
        .auth
        .get_current_session_for(provider)
        .await
        .map_err(|error| error.to_gateway_error())?;
    match session {
        Some(session) if has_access_token(&session) => Ok(session),
        _ => Err(GatewayError::with_status(
            401,
            "当前没有可用登录态：请先在桌面端完成登录",
        )),
    }
}

/// 本次请求使用的账号（对照 Node 的 selectTargetAccount，三级顺序）。
///
///   1. 按设置页选定的**路由策略**排一份候选清单（`routing::plan_route`：
///      顺序优先 = 位次；负载均衡 = 每条请求轮换），
///      跳过禁用、余额不足、限额冷却中与已达并发上限的账号，逐个
///      向前找——跳过没有可用凭证的记录（避免选到空账号）；
///   2. 剩下的启用账号都在限额冷却期 / 已达并发上限 → 先在「未达并发上限」
///      的账号里挑恢复最早的一个试一次；一个都没有（全部达到并发上限）→
///      按**余量**挤占账号强塞（取舍见下方代码处的说明），
///      把上游真实的 429（含恢复时间）返回给客户端；
///   3. 全部禁用（或全部余额不足）→ 明确报 503，绝不回退到已禁用 / 欠费账号。
///
/// 会话粘性（`settings.sticky` ≠ off 且 `conv_key` 非空）在第一级之前生效：
/// 命中的账号可用时直接置顶（`plan_route` 已把它排到首位并写明原因）。
///
/// 候选集合 = `providers` 里各家的全部账号（见模块头）。`providers` 非空。
///
/// `keys` 是请求名到各家上游真名的解析器：限额冷却按**真名**判定（理由见
/// `routing::CooldownKeys`）—— 传请求名会让别名请求的冷却查不到、已限额的
/// 账号被反复选中。第三级「恢复最早的那个」同样按真名读 `resetAt`。
///
/// `pinned` 是「这一轮只准用这个账号」（模型测试专用，见
/// [`super::ForwardRequest::pinned_account`]）：候选池先被它收窄成一个账号，
/// 上面那三级顺序对**那一个账号**照常生效 —— 它在限额冷却期时仍会被选中发一次，
/// 这正是测试要的（把上游真实的 429 与恢复时间带回来，而不是换别人跑一遍）。
///
/// `conv_key` 是会话粘性键（`route_state::conversation_key` 的产物；空串 =
/// 不粘）。粘性命中会刷新该键的最近使用时刻 —— 「缓存还在值上」的计时就在
/// 这一步续。
///
/// 返回的 `RouteTarget::decision` 是本次选路的**决策快照**（排序 + 每位原因 +
/// 被跳过者），由调用方挂进 telemetry 落请求日志 ——「上一个请求为什么走它」
/// 的数据源。
pub(super) enum SelectOutcome {
    Target(RouteTarget),
    Busy {
        summary: super::account_admission::BusySummary,
        snapshot: Value,
    },
}

/// 读取某提供商对应模型在目录中声明的有效上下文上限（`maxInputTokens`；未知或无效返回 `None`）。
pub(super) fn declared_max_input_tokens(provider: &str, model: &str) -> Option<u64> {
    if provider.is_empty() || model.is_empty() {
        return None;
    }
    let item = crate::server::core::routing_groups::catalog_model(provider, model)?;
    crate::server::core::capability::effective(&item)
        .get("maxInputTokens")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0)
}

/// 读取本次尝试目标对应模型的有效上下文上限（先查上游真名，缺失时回落请求名）。
pub(super) fn declared_max_input_tokens_for_target(
    target: &RouteTarget,
    keys: &routing::CooldownKeys<'_>,
) -> Option<u64> {
    let wire = target
        .account
        .as_ref()
        .map(|account| keys.for_account(account))
        .unwrap_or_else(|| keys.for_provider(&target.provider));
    declared_max_input_tokens(&target.provider, &wire)
        .or_else(|| {
            let req = keys.requested();
            (!req.eq_ignore_ascii_case(&wire))
                .then(|| declared_max_input_tokens(&target.provider, req))
                .flatten()
        })
}

/// 上下文超限顺延重排：不硬过滤任何候选（反代元数据可能不准或缺失），仅按声明窗口分三档稳定排序：
///   0. 声明窗口严格大于 `floor`：按窗口从大到小排，同值保持原路由顺序；
///   1. 未声明窗口（`None`）：保持原路由顺序；
///   2. 声明窗口 `<= floor`：兜底放在最后（按窗口从大到小），防止目录标低导致误杀。
/// 并发/速率已满的队尾条目保持在队尾不变。
fn rerank_for_context_failover_with<F>(ordered: &mut [routing::PlanEntry], floor: u64, mut lookup: F)
where
    F: FnMut(&routing::PlanEntry) -> Option<u64>,
{
    let caps: Vec<Option<u64>> = ordered.iter().map(&mut lookup).collect();
    let mut indices: Vec<usize> = (0..ordered.len()).collect();
    indices.sort_by_key(|&idx| {
        let entry = &ordered[idx];
        let busy = entry.state == "concurrency" || entry.state == "rate-limit";
        let (tier, rev_cap) = match caps[idx] {
            Some(v) if v > floor => (0u8, std::cmp::Reverse(v)),
            None => (1u8, std::cmp::Reverse(0)),
            Some(v) => (2u8, std::cmp::Reverse(v)),
        };
        (busy, tier, rev_cap)
    });
    let reordered: Vec<routing::PlanEntry> = indices
        .iter()
        .map(|&idx| {
            let mut entry = ordered[idx].clone();
            if let Some(v) = caps[idx] {
                if v > floor && entry.state == "usable" {
                    entry.reason = format!("{}；上下文超限顺延，优先尝试更大窗口（{}）", entry.reason, v);
                }
            }
            entry
        })
        .collect();
    ordered.clone_from_slice(&reordered);
}

fn rerank_for_context_failover(
    ordered: &mut [routing::PlanEntry],
    keys: &routing::CooldownKeys<'_>,
    floor: u64,
) {
    let mut cache: HashMap<(String, String), Option<u64>> = HashMap::new();
    rerank_for_context_failover_with(ordered, floor, |entry| {
        let wire = keys.for_account(&entry.account);
        let cache_key = (entry.provider.clone(), wire.clone());
        *cache.entry(cache_key).or_insert_with(|| {
            declared_max_input_tokens(&entry.provider, &wire).or_else(|| {
                let req = keys.requested();
                (!req.eq_ignore_ascii_case(&wire))
                    .then(|| declared_max_input_tokens(&entry.provider, req))
                    .flatten()
            })
        })
    });
}

pub(super) async fn select_target_account(
    service: &UpstreamService,
    providers: &[&str],
    keys: &routing::CooldownKeys<'_>,
    tried_ids: &[String],
    pinned: Option<&str>,
    conv_key: &str,
    request_routing: &super::route_context::RequestRouting,
    context_failover_floor: Option<u64>,
) -> Result<SelectOutcome, GatewayError> {
    let service = service.clone();
    let providers: Vec<String> = providers.iter().map(|id| id.to_string()).collect();
    let model = keys.requested().to_string();
    let tried_ids = tried_ids.to_vec();
    let pinned = pinned.map(str::to_string);
    let conv_key = conv_key.to_string();
    let request_routing = request_routing.clone();
    crate::server::core::blocking::run(move || {
        let providers: Vec<&str> = providers.iter().map(String::as_str).collect();
        select_target_account_sync(&service, &providers, &routing::CooldownKeys::new(&model),
            &tried_ids, pinned.as_deref(), &conv_key, &request_routing, context_failover_floor)
    }).await?
}

fn select_target_account_sync(
    service: &UpstreamService,
    providers: &[&str],
    keys: &routing::CooldownKeys<'_>,
    tried_ids: &[String],
    pinned: Option<&str>,
    conv_key: &str,
    request_routing: &super::route_context::RequestRouting,
    context_failover_floor: Option<u64>,
) -> Result<SelectOutcome, GatewayError> {
    let accounts = scoped_accounts(service, providers, keys.requested(), pinned, Some(request_routing));
    if accounts.is_empty() && request_routing.strict_vision {
        return Err(GatewayError::with_status(503, "当前权限和路由范围内没有可用的图片处理账号；未回退默认登录态")
            .with_code("vision_target_unavailable"));
    }
    if accounts.is_empty() && request_routing.requires_account() {
        return Err(GatewayError::with_status(503,
            "指定生图账号不可用、处于冷却或已退出当前路由；未切换其他账号")
            .with_code("image_account_unavailable"));
    }
    if accounts.is_empty() && request_routing.group.is_some() {
        let reasons: Vec<_> = request_routing.group_projection.blocked.iter().take(3)
            .filter_map(|entry| entry.get("reason").and_then(Value::as_str)).collect();
        return Err(GatewayError::with_status(503, format!("此路由组没有可用成员，未回退全局或默认提供商{}", if reasons.is_empty() {
            String::new()
        } else { format!("：{}", reasons.join("；")) })).with_code("route_empty"));
    }
    if accounts.is_empty() && accounts_in_providers(service, providers, pinned).iter().any(|account| {
        account.get("upstreamCooldownUntil").and_then(Value::as_i64).is_some_and(|until| until > logging::now_ms())
    }) {
        return Err(GatewayError::with_status(429, "候选账号处于上游账号级冷却，请等待恢复后重试")
            .with_code("account_cooling_down"));
    }
    if pinned.is_some_and(|id| !accounts.iter().any(|account| routing::account_id(account) == Some(id))) {
        return Err(GatewayError::with_status(401,
            "指定账号不存在或不属于当前提供商；未回退到队首或默认登录态")
            .with_code("account_scope_mismatch"));
    }
    if accounts.is_empty() && pinned.is_none() && request_routing.restricts_accounts() {
        return Err(GatewayError::with_status(
            403,
            "当前提供商下没有在这把网关 Key 指定账号范围内的可用账号；未回退其他账号或默认登录态",
        )
        .with_code("account_scope_mismatch"));
    }
    if accounts.is_empty() && pinned.is_none()
        && config::routing_profiles().effective(keys.requested()).is_some()
    {
        return Err(GatewayError::with_status(
            503, "当前模型路由没有参与转发的账号，请在路由页检查提供商与账号范围",
        ));
    }
    // 这些家都没有账号记录 → 用第一家的默认登录态（环境变量旁路等）
    if accounts.is_empty() {
        return Ok(SelectOutcome::Target(RouteTarget {
            provider: providers.first().copied().unwrap_or_default().to_string(),
            account_id: None,
            account: None,
            egress: crate::server::core::proxies::AccountEgress::Direct,
            priority: None,
            proxy_notice: None,
            decision: None,
        }));
    }

    // 限制器软跳过的候选先剔除（余额不足 / Token 限额，见 `filter_limiter_blocked`），
    // 三级选择共用
    let LimiterRouteFilter { candidates, blocked_ids: balance_blocked_ids, blocked_reasons: limiter_reasons, deprioritized: limiter_deprioritized } = filter_limiter_blocked(&accounts, keys, pinned);

    // 在途计数快照取一次（锁是纳秒级的内存操作，见 connections.rs）：
    // 第一级与第二级共用同一份，两级看到的「谁在忙」是同一时刻的事实。
    let counts = request_connection_counts(service, tried_ids, in_group(&accounts));
    let rpm_snapshot = service.rate_limiter().snapshot_with_expiry();
    let rpm_used: HashMap<String, usize> = rpm_snapshot
        .iter()
        .map(|(id, (used, _))| (id.clone(), *used))
        .collect();
    let now = logging::now_ms();
    // ── 策略与运行期状态快照（route_state.rs 的那份内存，读不改写）────
    // 粘性查找在这里顺手续了最近使用时刻 —— 「auto 档 5 分钟没往来就放手」
    // 的计时由它维持。
    let settings = config::routing_settings();
    let strategies = config::routing_strategy_settings();
    let ttl = routing::sticky_ttl_ms(settings.sticky);
    let snap = service.route.snapshot(conv_key, now, ttl);
    // 有状态策略（轮询 / LRU / 加权轮询）只在「本请求的第一次选路」推进：
    // 429 顺延、钉住账号、粘性命中都不消耗轮询游标 —— 否则一条请求会连跳几位。
    let advance = tried_ids.is_empty() && pinned.is_none() && snap.sticky_hit.is_none();
    // 选路策略的运行时状态（轮询游标 / LRU 时刻 / SWRR 权重）与余额事实表：
    // 整轮选路取一次 —— 同一次请求的多次重挑用同一份规则与同一份状态。
    let state = service.routing();
    let balances = balance_snapshot();
    // RPM 窗口（只查不占）与逐家账号上限：选路、429 顺延、队列面板共用同一份判据。
    // 账号池用 `accounts`（含被限制器拦下的）：上限是**逐家配置**，不该因为
    // 某个账号暂时被拦就从汇总里消失。
    let rpm_blocked = rpm_blocked_accounts(&candidates, &service.rpm, now);
    let max_accounts = routing::max_accounts_by_provider(&accounts);
    let meta = routing::PlanMeta {
        strategies: &strategies,
        state: &state,
        balances: &balances,
        model: keys.requested(),
        advance,
        sunk: &snap.sunk,
        resting: &snap.resting,
        account_resting: &snap.account_resting,
        model_resting: &snap.model_resting,
        open: &snap.open,
        limiter_blocked: &balance_blocked_ids,
        sticky_account: snap.sticky_hit.as_deref(),
        rpm_blocked: &rpm_blocked,
        max_accounts: &max_accounts,
        sticky_beats_order: settings.priority.sticky_beats_order(),
        rpm_used: Some(&rpm_used),
    };
    let mut plan = routing::plan_route(&candidates, keys, &counts, tried_ids, now, &meta);
    // 粘性命中项没有排到第 1 位：这一次请求用不上它，照常消耗一格环位重排。
    let sticky_first = snap
        .sticky_hit
        .as_deref()
        .is_some_and(|hit| plan.ordered.first().is_some_and(|entry| crate::server::core::routing_groups::attempt_key(&entry.account) == hit));
    if meta.advance && snap.sticky_hit.is_some() && !sticky_first {
        let retry_meta = routing::PlanMeta { advance: true, sticky_account: None, ..meta };
        plan = routing::plan_route(&candidates, keys, &counts, tried_ids, now, &retry_meta);
    }
    if let Some(floor) = context_failover_floor {
        rerank_for_context_failover(&mut plan.ordered, keys, floor);
    }
    let mut decision = decision_json(&plan, &settings, &strategies, now);
    if let Some(floor) = context_failover_floor {
        decision["contextFailoverFloor"] = json!(floor);
    }
    decision["scope"] = Value::String(request_routing.scope.clone());
    decision["configSnapshot"] = request_routing.json();
    if let Some(blocked) = decision.get_mut("blocked").and_then(Value::as_array_mut) {
        blocked.extend(request_routing.group_projection.blocked.iter().take(12usize.saturating_sub(blocked.len())).cloned());
    }
    if let Some(map) = decision.get_mut("blockedByReason").and_then(Value::as_object_mut) {
        for entry in &request_routing.group_projection.blocked {
            let Some(state) = entry.get("state").and_then(Value::as_str) else { continue; };
            let count = map.get(state).and_then(Value::as_u64).unwrap_or(0) + 1;
            map.insert(state.to_string(), Value::from(count));
        }
    }
    decision["blockedTotal"] = (plan.blocked.len() + request_routing.group_projection.blocked.len()).into();
    if !conv_key.is_empty() {
        decision["sessionId"] = Value::String(super::route_sticky::entry_id(conv_key, keys.requested()));
        if ttl > 0 { decision["stickyId"] = decision["sessionId"].clone(); }
    }
    let mut excluded: Vec<String> = tried_ids.to_vec();
    for entry in &plan.ordered {
        // 队尾 state == "concurrency" / "rate-limit" 的账号当前并发或速率已满，直接跳过，避免返回后被准入层重排空转。
        if entry.state == "concurrency" || entry.state == "rate-limit" {
            continue;
        }
        if let Some(picked_session) = service.store.get_session_by_id(&entry.id) {
            return Ok(SelectOutcome::Target(with_proxy_notice(
                entry.account.clone(),
                picked_session.egress,
                picked_session.proxy_error,
                entry.id.clone(),
                Some(decision),
            )));
        }
        excluded.push(crate::server::core::routing_groups::attempt_key(&entry.account));
    }

    let enabled: Vec<Value> = candidates
        .iter()
        .filter(|account| !matches!(account.get("enabled"), Some(Value::Bool(false))))
        .cloned()
        .collect();
    if enabled.is_empty() {
        // 剔除后一个可试的都没有：先分辨是不是限制器拦截造成的 —— 那与「全禁用」
        // 是两件不同的事，用户要做的事也不一样（等余额回升 / 等窗口重置 / 去启用账号）。
        let enabled_total = accounts
            .iter()
            .filter(|account| !matches!(account.get("enabled"), Some(Value::Bool(false))))
            .count();
        if !balance_blocked_ids.is_empty() && enabled_total > 0 {
            return Err(GatewayError::with_status(
                503,
                format!(
                    "所有启用中的账号都被限制器拦下（已跳过 {} 个账号），无账号可转发：请检查余额读数与 Token 周期用量，或到账号设置的「限制器」里调整规则",
                    balance_blocked_ids.len()
                ),
            ).with_route_snapshot(decision.clone()));
        }
        return Err(GatewayError::with_status(
            503,
            "所有账号均已禁用，无账号可转发：请在账号页启用至少一个账号",
        ).with_route_snapshot(decision.clone()));
    }

    let busy = super::account_admission::inspect_busy(
        &candidates,
        &counts,
        &rpm_snapshot,
        &excluded,
        keys,
        now,
        &snap.open,
    );
    if busy.all_busy {
        return Ok(SelectOutcome::Busy {
            summary: busy,
            snapshot: decision,
        });
    }

    if request_routing.strict_vision {
        return Err(GatewayError::with_status(503, "图片处理候选账号受冷却、并发或额度限制；未强行发送或扩大路由范围")
            .with_code("vision_target_unavailable").with_route_snapshot(decision.clone()));
    }
    if request_routing.account_id().is_some() {
        return Err(GatewayError::with_status(429,
            "固定生图账号受冷却、并发或额度限制，或已无可用凭证；未自动换号")
            .with_code("image_account_unavailable").with_route_snapshot(decision.clone()));
    }
    // ── 第二级兜底（并发感知）──────────────────────────────────
    // 启用中的账号都在限额冷却期内 / 已达并发上限时，仍挑一个试一次：
    //   ① 先在「启用 + 未尝试 + 未达并发上限」的账号里挑**恢复最早**的
    //      —— 上游若已实际解除限额可直接成功，否则把真实 429 与恢复时间
    //      返回给客户端（与改造前同一条路，只多了并发这一道闸）；
    //   ② 一个都没有（未尝试的账号**全部**达到并发上限）→ 挑**余量最大**
    //      的账号强塞。
    //
    // ── 账号级硬休息不参与兜底（2026-11 修）────────────────────
    // 余额耗尽 / 需要人机验证写进 `RouteState::account_rest` 的账号是**硬跳过**
    // 的：换模型也救不回来。兜底的存在意义是「明知可能失败也再试一次」，但它
    // 只能对「软」状态（限额冷却 / 并发满 / 垫底）这么做 —— 把硬休息账号重新
    // 塞回发送队列等于让一次请求按兜底节拍反复撞一个已被上游明确拒绝的账号。
    // 因此下面两个兜底选择器都先按 `snap.account_resting` 过滤；钉住的账号
    // （模型测试）是唯一例外，与既有 pinned 语义一致。全部候选都在硬休息时
    // 选择器返回 None，请求按既有「无可用账号 / 限额」路径收尾。
    //
    // ── 为什么 ② 强塞而不是报 503（本级的取舍）──────────────────
    // 限流是「等得起」的：冷却有明确恢复时间，到点账号自然回来；并发挤占
    // 则是**即刻自愈**的 —— 在途请求一轮对话结束后计数立刻回落（见
    // connections.rs 的 Drop）。全部账号都忙时拒绝请求（503）只会把本可
    // 服务的请求直接挡在门外，而强塞只意味着短暂超载 1-2 个（软上限口径见
    // `routing::max_concurrent_of`）。所以：能等就等（①），等不了就挤（②），
    // 永不因并发上限直接 503。
    // ── 兜底次序（Task 2.3）────────────────────────────────────
    // `plan.ordered` 只含**可用**账号（储备在末尾），被冷却 / 并发挡下的候选在
    // `plan.blocked` 里 —— 而本级的用途正是「明知可能失败也再试一次」，所以
    // 候选取自 `fallback_pool`（已剔除硬休息），但用 plan 给它们定次序：
    //   · plan 里的 usable 位次最先（它们的恢复时刻最值得赌一次）；
    //   · 其余非储备账号其次（冷却中 / 并发满的 kept 仍优先于储备）；
    //   · 储备最后 —— 储备可能更空闲、恢复更早，但绝不能抢在 kept 前面。
    let fallback_pool: Vec<Value> = if pinned.is_some() {
        enabled.clone()
    } else {
        enabled
            .iter()
            .filter(|account| {
                routing::account_id(account)
                    .is_none_or(|id| !snap.account_resting.contains_key(id))
            })
            .cloned()
            .collect()
    };
    let mut no_session: Vec<String> = Vec::new();
    let mut best_effort: Option<Value> = None;
    let mut best_key: Option<(u8, usize, i64)> = None;
    for account in &fallback_pool {
        let Some(id) = routing::account_id(account) else {
            continue;
        };
        if tried_ids.iter().any(|tried| tried == &crate::server::core::routing_groups::attempt_key(account)) {
            continue;
        }
        // 已达并发上限或速率上限的账号不进「正常兜底」候选 —— 它们交由准入队列等待
        let limit = routing::max_concurrent_of(account);
        if limit > 0 && counts.get(id).copied().unwrap_or(0) >= limit as usize {
            continue;
        }
        if routing::at_rpm_limit(account, id, &rpm_used) {
            continue;
        }
        // 0 = 没有恢复时刻 → 最不值得等（同类里排最后）
        let reset = routing::rate_limit_reset_at(account, keys, now);
        let reset = if reset > 0 { reset } else { i64::MAX };
        let (class, rank) = fallback_class(&plan, id);
        let key = (class, rank, reset);
        if best_key.is_none_or(|current| key < current) {
            best_key = Some(key);
            best_effort = Some(account.clone());
        }
    }
    if best_effort.is_none() {
        // ① 无果：在「全部达到并发上限」（或没有未尝试账号）时按余量挤占。
        // 挑出的账号走与 ① 同一条收尾（取会话 → 组装选路结果）。
        if let Some(account) = squeeze_by_headroom(&fallback_pool, &counts, tried_ids, keys, now, &plan) {
            if let Some(id) = routing::account_id(&account).map(str::to_string) {
                if let Some(entry) = service.store.get_session_by_id(&id) {
                    return Ok(SelectOutcome::Target(with_proxy_notice(
                        account,
                        entry.egress,
                        entry.proxy_error,
                        id,
                        Some(decision),
                    )));
                }
                no_session.push(account_display(&account));
            }
        }
    }
    if let Some(account) = best_effort {
        if let Some(id) = routing::account_id(&account).map(str::to_string) {
            if let Some(entry) = service.store.get_session_by_id(&id) {
                return Ok(SelectOutcome::Target(with_proxy_notice(
                    account,
                    entry.egress,
                    entry.proxy_error,
                    id,
                    Some(decision),
                )));
            }
            no_session.push(account_display(&account));
        }
    }
    if request_routing.requires_account() {
        return Err(GatewayError::with_status(503,
            "当前生图账号均无可用凭证；未使用默认登录态或其他账号")
            .with_code("image_account_unavailable").with_route_snapshot(decision.clone()));
    }
    if pinned.is_some() {
        return Err(GatewayError::with_status(401,
            "指定账号没有可用凭证；未回退到队首或默认登录态")
            .with_code("account_scope_mismatch").with_route_snapshot(decision.clone()));
    }
    if request_routing.profile.is_some() {
        let reasons = summarize_blocked(&plan);
        let reason_text = if reasons.is_empty() {
            "候选账号已被本轮尝试排除、无可用凭证或并发占满".to_string()
        } else {
            reasons.join("；")
        };
        let session_note = if no_session.is_empty() {
            String::new()
        } else {
            format!("；{} 缺少可用登录凭证", no_session.join("、"))
        };
        return Err(GatewayError::with_status(
            503,
            format!("当前路由内没有可转发的账号：{reason_text}{session_note}，请在路由页检查账号状态"),
        ).with_code("route_empty").with_route_snapshot(decision.clone()));
    }
    decision["picked"] = Value::String(String::new());
    Ok(SelectOutcome::Target(RouteTarget {
        provider: providers.first().copied().unwrap_or_default().to_string(),
        account_id: None,
        account: None,
        egress: crate::server::core::proxies::AccountEgress::Direct,
        priority: None,
        proxy_notice: None,
        decision: Some(decision),
    }))
}

/// 并发请求的一轮实时选路快照。
pub(super) struct ParallelCandidatesPlan {
    /// 按当前路由排序（临期积分/余额/轮询/粘滞/冷却/熔断）排好的可用候选列表。
    pub candidates: Vec<RouteTarget>,
    /// 排在第 1 位的候选是否命中当前会话的健康粘滞绑定。
    pub sticky_first: bool,
    /// 完整路由决策快照（写入请求日志供回放查看）。
    pub decision: Value,
}

/// 为并发请求规划当前可用候选清单（只读、可反复在补位前实时刷新）。
/// `advance_rotation` 仅在本次请求的第一次规划时传 `true`，避免一次请求消耗多格轮换游标。
pub(super) async fn plan_parallel_candidates(
    service: &UpstreamService,
    providers: &[&str],
    keys: &routing::CooldownKeys<'_>,
    excluded_ids: &[String],
    conv_key: &str,
    request_routing: &super::route_context::RequestRouting,
    advance_rotation: bool,
) -> ParallelCandidatesPlan {
    let service = service.clone();
    let providers: Vec<String> = providers.iter().map(|id| id.to_string()).collect();
    let model = keys.requested().to_string();
    let excluded_ids = excluded_ids.to_vec();
    let conv_key = conv_key.to_string();
    let request_routing = request_routing.clone();
    crate::server::core::blocking::run(move || {
        let providers: Vec<&str> = providers.iter().map(String::as_str).collect();
        plan_parallel_candidates_sync(
            &service,
            &providers,
            &routing::CooldownKeys::new(&model),
            &excluded_ids,
            &conv_key,
            &request_routing,
            advance_rotation,
        )
    })
    .await
    .unwrap_or_else(|_| ParallelCandidatesPlan {
        candidates: Vec::new(),
        sticky_first: false,
        decision: json!({}),
    })
}

fn plan_parallel_candidates_sync(
    service: &UpstreamService,
    providers: &[&str],
    keys: &routing::CooldownKeys<'_>,
    excluded_ids: &[String],
    conv_key: &str,
    request_routing: &super::route_context::RequestRouting,
    advance_rotation: bool,
) -> ParallelCandidatesPlan {
    let accounts = scoped_accounts(service, providers, keys.requested(), None, Some(request_routing));
    if accounts.is_empty() {
        return ParallelCandidatesPlan {
            candidates: Vec::new(),
            sticky_first: false,
            decision: json!({}),
        };
    }
    let LimiterRouteFilter { candidates: candidates_pool, blocked_ids: balance_blocked_ids, blocked_reasons: limiter_reasons, deprioritized: limiter_deprioritized } = filter_limiter_blocked(&accounts, keys, None);
    let counts = request_connection_counts(service, excluded_ids, request_routing.group.is_some());
    let rpm_used = service.rate_limiter().used_snapshot();
    let now = logging::now_ms();
    let settings = request_routing.settings;
    let ttl = routing::sticky_ttl_ms(settings.sticky);
    let mut snap = service.route.snapshot_for_model(conv_key, keys.requested(), now, ttl);
    service.route.merge_scoped_sunk(&accounts, keys, now, &mut snap.sunk);

    let strategies = config::routing_strategy_settings();
    let state = service.routing();
    let balances = balance_snapshot();
    let rpm_blocked = rpm_blocked_accounts(&candidates_pool, &service.rpm, now);
    let max_accounts = routing::max_accounts_by_provider(&accounts);
    let meta = routing::PlanMeta {
        strategies: &strategies,
        state: &state,
        balances: &balances,
        model: keys.requested(),
        advance: advance_rotation,
        sunk: &snap.sunk,
        resting: &snap.resting,
        account_resting: &snap.account_resting,
        model_resting: &snap.model_resting,
        open: &snap.open,
        limiter_blocked: &balance_blocked_ids,
        sticky_account: snap.sticky_hit.as_deref(),
        rpm_blocked: &rpm_blocked,
        max_accounts: &max_accounts,
        sticky_beats_order: settings.priority.sticky_beats_order(),
        rpm_used: Some(&rpm_used),
    };
    let plan = routing::plan_route(&accounts, keys, &counts, excluded_ids, now, &meta);
    let sticky_first = snap.sticky_hit.as_deref().is_some_and(|hit| {
        plan.ordered
            .first()
            .is_some_and(|entry| crate::server::core::routing_groups::attempt_key(&entry.account) == hit)
    });
    let mut decision = decision_json(&plan, &settings, &strategies, now);
    decision["scope"] = Value::String(request_routing.scope.clone());
    decision["configSnapshot"] = request_routing.json();
    if let Some(blocked) = decision.get_mut("blocked").and_then(Value::as_array_mut) {
        blocked.extend(
            request_routing
                .group_projection
                .blocked
                .iter()
                .take(12usize.saturating_sub(blocked.len()))
                .cloned(),
        );
    }
    if let Some(map) = decision.get_mut("blockedByReason").and_then(Value::as_object_mut) {
        for entry in &request_routing.group_projection.blocked {
            let Some(state) = entry.get("state").and_then(Value::as_str) else { continue; };
            let count = map.get(state).and_then(Value::as_u64).unwrap_or(0) + 1;
            map.insert(state.to_string(), Value::from(count));
        }
    }
    decision["blockedTotal"] = (plan.blocked.len() + request_routing.group_projection.blocked.len()).into();
    if !conv_key.is_empty() {
        decision["sessionId"] = Value::String(super::route_sticky::entry_id(conv_key, keys.requested()));
        if ttl > 0 {
            decision["stickyId"] = decision["sessionId"].clone();
        }
    }

    let mut targets = Vec::new();
    for entry in &plan.ordered {
        if entry.state == "concurrency" || entry.state == "rate-limit" {
            continue;
        }
        if let Some(picked_session) = service.store.get_session_by_id(&entry.id) {
            let mut single_decision = decision.clone();
            single_decision["picked"] = Value::String(entry.id.clone());
            single_decision["pickedCandidate"] =
                Value::String(crate::server::core::routing_groups::attempt_key(&entry.account));
            targets.push(with_proxy_notice(
                entry.account.clone(),
                picked_session.egress,
                picked_session.proxy_error,
                entry.id.clone(),
                Some(single_decision),
            ));
        }
    }
    ParallelCandidatesPlan {
        candidates: targets,
        sticky_first,
        decision,
    }
}

/// 账号记录上的 provider id（缺失按默认 provider）。
/// 实现与出处都在 `routing` —— 那里也要按 provider 收窄候选（`pick_for_model`），
/// 一处实现两处用，免得「缺失回落默认家」这条规则被抄成两份、日后改歪一份。
pub(super) use crate::server::core::routing::provider_of;

/// 限额冷却键的解析器（请求名 → 各家上游真名）。
///
/// 与 `provider_of` 同一模式：定义与论证都在 `routing`，这里只做转出 ——
/// 编排层（`provider_loop`）要建它、本模块的选路函数要收它，两处都写全路径
/// 只会让签名更长；而它是**冷却键口径**的单一事实来源，不该在别处再写一遍。
pub(super) use crate::server::core::routing::CooldownKeys;

/// 候选账号池：`providers` 里各家的全部账号（公开形态，文件顺序）；
/// `pinned` 非空时再收窄成**那一个账号**（模型测试，见
/// [`select_target_account`] 对该参数的说明）。
///
/// 为什么在公开快照上过滤而不是用 `store.accounts_for_provider`：后者按
/// 「启用且有凭证」过滤掉了禁用账号，而本模块的第三级选路（全禁用 → 503）
/// 必须**看见**禁用账号才能给出准确文案。两者口径不同、各有用途。
///
/// 收窄只做「过滤」，不报错也不回退：钉住的账号不在这几家（账号被删了、
/// 或认错了家）时得到的是空池 —— 上游那条路径会照常给出「这些家都没有账号」
/// 的既有语义，不会静默换一个账号去跑。
///
/// ── 本地就绪闸门也在这里摘人 ────────────────────────────
/// 被 `readiness` 挡住的 provider 整个不进候选池（判据与理由见那个模块的模块头：
/// 那是一条**还没出本机就注定失败**的通道，比如 ZCode 活动套餐在 headless 上没有
/// 验证码令牌）。摘在这里而不是摘在 `pick_account_by_priority` 里，是因为三级选路
/// （正常挑 → 恢复最早 → 按余量挤占）读的都是这一份池子 —— 写在下游任一级的话，
/// 闸门挡不住另外两级，而第二、三级恰恰是「明知可能失败也要再试一次」的地方。
///
/// **全被挡住时照旧返回原池**：闸门是优化，不是准入。如果 `providers` 里每一家
/// 都被挡住（或这次只点名了被挡的那一家），宁可让请求照原路走一遍、把错误如实
/// 落在这条通道上，也不要在候选池层面伪装成「这家没有账号」—— 那会让第三级的
/// 文案说出不存在的事实，用户会去查一个本来有账号的账号页。
pub(super) fn accounts_in_providers(
    service: &UpstreamService,
    providers: &[&str],
    pinned: Option<&str>,
) -> Vec<Value> {
    let snapshot = service.store.routing_snapshot();
    if let Some(id) = pinned {
        return snapshot.by_id.get(id).filter(|account| providers.contains(&provider_of(account)))
            .filter(|account| crate::server::core::account_store::store_view::account_visible(provider_of(account)))
            .map(|account| vec![account.as_ref().clone()]).unwrap_or_default();
    }
    providers.iter().flat_map(|provider| snapshot.by_provider.get(*provider).into_iter().flatten())
        .filter(|account| crate::server::core::account_store::store_view::account_visible(provider_of(account)))
        .map(|account| account.as_ref().clone()).collect()
}

pub(super) fn scoped_accounts(
    service: &UpstreamService,
    providers: &[&str],
    model: &str,
    pinned: Option<&str>,
    request_routing: Option<&super::route_context::RequestRouting>,
) -> Vec<Value> {
    let accounts = accounts_in_providers(service, providers, pinned);
    let accounts = if pinned.is_some() && !request_routing.is_some_and(|routing| routing.strict_vision) { accounts } else if let Some(request_routing) = request_routing {
        request_routing.accounts(accounts)
    } else {
        crate::server::core::routing_scope::apply_accounts(&accounts, model)
    };
    let keys = routing::CooldownKeys::new(model);
    let mut accounts: Vec<Value> = accounts.into_iter().map(|mut account| {
        let provider = provider_of(&account).to_string();
        if let Some(entry) = service.store.policy_cooldown_for(&provider, &keys.for_account(&account)) {
            account["providerCooldown"] = entry;
        }
        account
    }).filter(|account| {
        pinned.is_some() || !account.get("upstreamCooldownUntil").and_then(Value::as_i64)
            .is_some_and(|until| until > logging::now_ms())
    }).collect();
    // 原地过滤 readiness 拦截的提供商，避免整份账号列表二次深拷贝。
    if accounts.iter().any(|account| !readiness::gated(provider_of(account))) {
        accounts.retain(|account| !readiness::gated(provider_of(account)));
    }
    accounts
}

/// 组装选路结果；代理解析失败时把提示**带进选路结果**（本次回退直连）。
///
/// ── 提示为什么是返回值的一部分而不是当场打日志 ────────────────
/// 改造前这里直接 `logging::log` 一行运行日志。那是**逐请求**的事实：代理配错
/// 的账号上每条请求都会刷一行，而请求日志那边看不到「这次其实是直连的」。
/// 现在把文案挂在 `RouteTarget::proxy_notice` 上，由转发层记进本轮尝试明细
/// （见那个字段的说明），运行日志不再写。
///
/// 提示文案来自账号存储里记的 `proxyError`（该账号代理解析失败的原因）：
/// 它说明的是「这次为什么直连」。
pub(super) fn with_proxy_notice(
    account: Value,
    egress: Value,
    proxy_error: Option<String>,
    account_id: String,
    decision: Option<Value>,
) -> RouteTarget {
    let notice = proxy_error.map(|error| {
        format!(
            "账号「{}」代理不可用，本次直连: {error}",
            account_display(&account)
        )
    });
    let egress = crate::server::core::proxies::AccountEgress::from_json(&egress);
    RouteTarget {
        provider: provider_of(&account).to_string(),
        account_id: Some(account_id),
        priority: priority_of(&account),
        account: Some(account),
        egress,
        proxy_notice: notice,
        decision,
    }
}

/// 记录限额并返回可读的恢复时间文本（对照 Node 的 markAccountLimited）。
///
/// `account_id` 已经唯一确定了 provider（id 在整份账号文件里唯一、且每条记录
/// 只属于一家），所以冷却键 = `provider×账号×模型` 天然成立。
///
/// `model` 必须是**上游实际收到的真名**（不是客户端请求名）—— 调用方从
/// `SendBody::wire_model` 取（见 `upstream::payload`）。传请求名会把冷却写在
/// 上游永远不会记额度的键上，判定侧也就查不到它（见 `routing::CooldownKeys`）。
///
/// `vendor` 是**厂商身份**（内置 provider id，或自定义提供商的余额方案 /
/// preset key —— 见 [`vendor_identity`]），只用于 [`classify_quota_kind`] 的
/// 厂商特例（如智谱 1113 不带词表关键词）；`retry_after_ms` 是上游
/// `Retry-After` 换算出的毫秒数，只有分钟级限流会用它决定模型 rest 的长度。
///
/// ── 落库 + 落内存，两件事一起做 ────────────────────────────
/// 落库的 `rateLimits`（`mark_rate_limited`）是**跨重启**的事实，账号页的
/// 「限流」列与选路判定都读它；落内存的 rest（[`apply_quota_rest`]）是**本进程**
/// 的选路状态，按分类决定「停账号还是停模型」。两者必须同源同一次调用，
/// 分开写就会漂移成「记录说停了、选路照打」。
// 参数就是落库条目 + 归类输入（status/code/resetAt/message/vendor/retryAfter）：
// 拆成结构体要在三个调用点各造一次，与 `mark_rate_limited` 同一取舍。
#[allow(clippy::too_many_arguments)]
pub(super) fn mark_account_limited(
    service: &UpstreamService,
    account_id: &str,
    model: &str,
    status: i32,
    upstream_code: Option<i64>,
    reset_at: Option<i64>,
    message: &str,
    vendor: &str,
    retry_after_ms: Option<i64>,
) -> String {
    // Node 从 `error.body` 里再解析一次 msg 取恢复时间；Rust 侧的错误文案
    // 已经带上上游原文，`reset_at` 由适配器的 classify_error 解析后传进来，
    // 这里再兜一次文本解析（两条路径结果一致：都来自同一份上游文案）
    let parsed = if let Some(reset_at) = reset_at.filter(|value| *value > 0) {
        reset_at
    } else {
        errors::parse_quota_reset_at(message)
    };
    // 归类交给 `classify_quota_kind`（词表 + 厂商特例），落进条目的 reason/scope。
    let kind = classify_quota_kind(status as u16, upstream_code, message, vendor);
    // rest 的**作用域与截止时刻**由分类决定（见 `apply_quota_rest`）：余额 /
    // 验证类停整个账号，额度 / 套餐 / 分钟限流只停这个模型。
    let until = apply_quota_rest(
        service,
        account_id,
        model,
        kind,
        if parsed > 0 { Some(parsed) } else { None },
        retry_after_ms,
    );
    let entry = service.store.mark_rate_limited(
        account_id,
        model,
        status as i64,
        upstream_code,
        // 落库的恢复时刻与内存里的 rest **用同一个值**：选路先查落库条目
        // （`plan_route` 的 `rate_limit_reset_at`），两边不一致时以它为准，
        // 内存那份就成了摆设（改前 Rate 落 10 分钟兜底、Credit 只软垫底）。
        // 影子模式下 `apply_quota_rest` 返回 `None` ⇒ 存储层沿用旧的 10 分钟
        // 兜底（见那里的说明）：影子模式不该改变选路行为。
        until.map(|value| value as f64),
        message,
        kind,
        retry_after_ms,
    );
    match entry {
        Some(entry) => {
            let reset = entry.get("resetAt").and_then(Value::as_f64).unwrap_or(0.0);
            format_reset_text(reset)
        }
        None => String::new(),
    }
}

/// 额度耗尽 / 需要人机验证时，账号级硬休息的默认时长（24 小时）。
///
/// 比模型级兜底（10 分钟）长得多：这两类失败「等一会儿」不会好，得有人去
/// 充值 / 过验证；短休息只会让同一个账号按分钟节拍被反复撞。
const ACCOUNT_REST_MS: i64 = 24 * 3600 * 1000;
/// 额度类（`Quota` / `Plan`）给不出恢复时刻时的模型级 rest（10 分钟）。
///
/// 与存储层兜底同一常量（`account_store::mark_rate_limited` 的 `10 * 60 * 1000`）：
/// 落库与内存必须是同一个截止时刻，否则选路按落库那条走、内存这份白写。
const QUOTA_REST_MS: i64 = 10 * 60 * 1000;
/// 分钟级限流没给 `Retry-After` 时的模型级 rest（60 秒）。
const RATE_REST_MS: i64 = 60_000;

/// 一次失败所属的**厂商身份**：内置 provider id，或自定义提供商的余额方案 /
/// preset key（`zhipu` / `zhipu_zai` / `glm` / `glm-cn` 这类）。
///
/// 自定义家的 provider id 是用户自取的（`custom-0c8cd27f7e10`），直接拿它当
/// 厂商身份会让 [`classify_quota_kind`] 的厂商特例（智谱 1113 不带关键词）
/// 永远不命中 —— 那条特例认的是**上游身份**，所以先问余额方案，问不到
/// （这一家没接余额查询）才回落 id 本身。
pub(super) fn vendor_identity(provider_id: &str) -> String {
    crate::server::core::custom_providers::balance_scheme_of(provider_id)
        .unwrap_or_else(|| provider_id.to_string())
}

/// 把一次配额类失败落到正确的 **rest 作用域**，返回统一的恢复时刻。
///
/// ── 三条映射（口径见 `error_kind` 的模块头）─────────────────
///   · `Credit` / `Verification`：账号级**硬休息**（[`RouteState::account_rest_mark`]）
///     —— 充值或人工处理之前，这个账号的**任何**模型都救不回来，只停一个模型
///     等于让同一轮请求换个模型再撞一次。上游没给恢复时刻时按 24 小时；
///   · `Quota` / `Plan`：模型级 —— 额度按模型计，停到上游给的重置时刻，
///     给不出时 10 分钟（与存储层兜底同一常量）；
///   · `Rate`：模型级短休息 —— `Retry-After` 换算值，没有就 60 秒。
///
/// 返回值是**落库用的 `resetAt`**（`None` = 交给存储层的 10 分钟兜底）：
/// 内存 rest 与 `rateLimits` 必须同一个截止时刻（理由见 [`mark_account_limited`]）。
///
/// ── 影子模式（`routingShadowQuotaKind`，默认开）──────────────
/// 开着时**只观察、不改变选路**：不写 rest 表，并且返回 `None` —— 落库的
/// `resetAt` 沿用改造前的 10 分钟兜底，而不是分类算出的 60 秒 / 24 小时。
/// 若把分类截止时刻落进 `rateLimits`，选路（读落库条目）就会按新时长冷却，
/// 影子模式等于已经生效了。关掉后三条映射才真正落到内存 + 落库。
///
/// [`RouteState::account_rest_mark`]: super::route_state::RouteState::account_rest_mark
fn apply_quota_rest(
    service: &UpstreamService,
    account_id: &str,
    model: &str,
    kind: QuotaKind,
    reset_at: Option<i64>,
    retry_after_ms: Option<i64>,
) -> Option<i64> {
    let now = logging::now_ms();
    let shadow = config::routing_settings().shadow_quota_kind;
    if shadow {
        return None;
    }
    let until = match kind {
        QuotaKind::Credit | QuotaKind::Verification => {
            let until = reset_at.unwrap_or_else(|| now.saturating_add(ACCOUNT_REST_MS));
            service.route.account_rest_mark(account_id, until);
            until
        }
        QuotaKind::Rate => {
            let until = now.saturating_add(retry_after_ms.unwrap_or(RATE_REST_MS));
            service.route.rest_mark(account_id, model, until);
            until
        }
        QuotaKind::Quota | QuotaKind::Plan => {
            let until = reset_at.unwrap_or_else(|| now.saturating_add(QUOTA_REST_MS));
            service.route.rest_mark(account_id, model, until);
            until
        }
    };
    Some(until)
}

/// 该账号对某模型当前的限额恢复时间戳（未限额 0）——上报事件时用，
/// 与 Node 的 `limitEntry?.resetAt` 同源（都从账号记录里现读）。
///
/// `model` 是上游真名（见 `mark_account_limited` 的说明），与写入侧同一个键。
pub(super) fn account_limit_reset_at(service: &UpstreamService, account_id: &str, model: &str) -> i64 {
    let snapshot = service.store.list_accounts();
    let accounts = routing::accounts_of(&snapshot);
    accounts
        .iter()
        .find(|account| routing::account_id(account) == Some(account_id))
        .map(|account| {
            account
                .get("rateLimits")
                .and_then(|limits| limits.get(model))
                .and_then(|limit| limit.get("resetAt"))
                .and_then(Value::as_f64)
                .map(|value| value as i64)
                .unwrap_or(0)
        })
        .unwrap_or(0)
}

/// 候选中**最早**的限额恢复时间戳（毫秒；一个都没有时 0）。
///
/// ── 用途：把「还要等多久」告诉客户端 ────────────────────────
/// 所有候选账号都被限流时，编排层给客户端的错误文案里带上这个时刻
/// （`provider_loop` 的「均已限额或禁用」分支）。不带的话客户端只能立刻
/// 重试、再撞一次同样的墙；带上之后（Claude Code / Codex 这类客户端会读
/// 文案里的时间）才能做**合法的退避等待**。
///
/// ── 为什么取**最早**的而不是最晚的 ─────────────────────────
/// 「最早」= 第一个可能恢复、值得再试的时刻。取最晚会让客户端多睡一段
/// 本不必睡的时间（账号是逐个恢复的，不是同时）。
///
/// ── 为什么读记录而不读内存 ──────────────────────────────────
/// 与 `account_limit_reset_at` 同源（都从账号记录现读）：限额是**落盘事实**
/// （重启后仍在），内存里那份不进这里 —— 两处口径一致才不会出现「日志说
/// 10 分钟后恢复、实际记录里是明天零点」的分歧。
///
/// `providers` 是本次请求的候选家；冷却键按 [`routing::CooldownKeys`] 解析
/// （与写入侧同一个键）。**启用中的账号全都算**，包括本轮已经撞过的那几个 ——
/// 它们刚被标记，恢复时刻正是客户端最该等的那个。
///
/// `accounts_in_providers` 只按 provider 过滤、**不过滤禁用账号**（那是选路
/// 层的事），所以这里自己剔一遍：一个被禁用的账号即便留着未过期的冷却记录也
/// 不算候选，报它的恢复时刻会把用户引向一个系统根本不会去的账号。
pub(super) fn earliest_limit_reset_at(
    service: &UpstreamService,
    providers: &[&str],
    keys: &routing::CooldownKeys<'_>,
) -> i64 {
    let now = logging::now_ms();
    let accounts: Vec<Value> = scoped_accounts(service, providers, keys.requested(), None, None)
        .into_iter()
        .filter(|account| !matches!(account.get("enabled"), Some(Value::Bool(false))))
        .collect();
    earliest_limit_reset_at_in(&accounts, keys, now)
}

/// [`earliest_limit_reset_at`] 的纯函数内核（账号清单与「现在」都由调用方给，
/// 便于单测直接覆盖排序语义）。
///
/// 过期的冷却不必再筛：`rate_limit_reset_at` 只回**未来**时刻或 0
/// （见那里的说明），所以这里直接对非零值取最小。
fn earliest_limit_reset_at_in(
    accounts: &[Value],
    keys: &routing::CooldownKeys<'_>,
    now: i64,
) -> i64 {
    accounts
        .iter()
        .map(|account| routing::rate_limit_reset_at(account, keys, now))
        .filter(|reset| *reset > 0)
        .min()
        .unwrap_or(0)
}

/// 选路用的「RPM 已打满」账号集合：`maxRpm > 0` 且窗口剩余等待 > 0 的账号。
///
/// ── 为什么只 `wait_ms`、不 `allow` ───────────────────────────
/// 选路是**预演**：一次请求会选路多次（429 顺延、粘性命中、失败重挑），
/// 队列面板还会额外预演一遍。若在这里 `allow`，一条请求会吃掉好几份配额，
/// 面板刷新也会偷偷消耗真实额度。占名额只发生在发送前那一道闸门
/// （`provider_loop::rpm_gate`），两处分工见 `rpm` 模块头。
///
/// `limit == 0`（不限速）的账号不进集合 —— `wait_ms` 对它恒为 0，这里提前
/// 跳过只是为了少一次查表。
pub(super) fn rpm_blocked_accounts(
    accounts: &[Value],
    rpm: &RpmWindow,
    now: i64,
) -> HashSet<String> {
    accounts
        .iter()
        .filter_map(|account| {
            let id = routing::account_id(account)?;
            let limit = routing::max_rpm_of(account);
            (limit > 0 && rpm.wait_ms(id, limit, now) > 0).then(|| id.to_string())
        })
        .collect()
}

/// 兜底候选的优先类：`(0, plan 位次)` = 本次 plan 的 `usable`；
/// `(1, usize::MAX)` = 其它非储备账号（被冷却 / 并发挡下的，兜底仍可试一次）；
/// `(2, plan 位次)` = 储备（`maxAccounts` 之外的位次）。
///
/// 类越小越优先，同类内按 plan 位次（其次由调用方按恢复时间 / 余量决定）。
/// 这条次序兑现「储备只在 kept 全部不可用后才用」：储备可能比某个 kept
/// 更空闲、恢复更早，但绝不能因此抢在 kept 前面被选中。
fn fallback_class(plan: &routing::RoutePlan, id: &str) -> (u8, usize) {
    plan.ordered
        .iter()
        .enumerate()
        .find(|(_, entry)| entry.id == id)
        .map(|(index, entry)| {
            if entry.state == "reserve" {
                (2, index)
            } else {
                (0, index)
            }
        })
        .unwrap_or((1, usize::MAX))
}

/// 全部账号达到并发上限时的**挤占**挑选：余量（`limit - count`）最大者优先。
///
/// `candidates` 是调用方已剔除「账号级硬休息」与已尝试账号后的兜底池
/// （见 `select_target_account` 的说明）；本函数只按并发余量 / 兜底次序挑。
///
/// ── 排序口径（任务约定，改动前先读）──────────────────────────
///   · **兜底优先类**（[`fallback_class`]）先于余量：usable 优先、储备最后 ——
///     储备账号即便更空闲，也不能抢在 kept 前面被挤占（`maxAccounts` 的口径是
///     「同时只用前 N 个」，挤占一个储备等于把在用的账号数抬过上限）；
///   · **不限（maxConcurrent == 0）= 无穷大余量**，永远排在有限上限之前 ——
///     用 `i64::MAX` 近似：任何真实的 `limit - count` 都比它小；
///   · 同余量挑**恢复最早**的（与 ① 的「恢复最早试一次」同一偏好：优先选
///     「最可能马上恢复额度」的账号多打一个）；
///   · `>` 严格比较保持候选顺序稳定（同余量同恢复时间时先见者优先）。
///
/// 挑中即打一行 verbose（verbose 级别不进运行日志页，只在终端/调试时可见
/// —— 这是逐请求的事件，info 级会刷屏，但排障时必须找得到「为什么明明
/// 设了上限还打到这个账号」的答案）。没有可挤的账号（全部已尝试过）时
/// 返回 None，由调用方落到尾部的「无账号」兜底。
fn squeeze_by_headroom(
    candidates: &[Value],
    counts: &HashMap<String, usize>,
    tried_ids: &[String],
    keys: &routing::CooldownKeys<'_>,
    now: i64,
    plan: &routing::RoutePlan,
) -> Option<Value> {
    let mut squeezed: Option<Value> = None;
    let mut best_class = u8::MAX;
    let mut best_headroom = i64::MIN;
    let mut best_reset = f64::INFINITY;
    for account in candidates {
        let Some(id) = routing::account_id(account) else {
            continue;
        };
        if tried_ids.iter().any(|tried| tried == &crate::server::core::routing_groups::attempt_key(account)) {
            continue;
        }
        let count = counts.get(id).copied().unwrap_or(0) as i64;
        let limit = routing::max_concurrent_of(account) as i64;
        let headroom = if limit > 0 { limit - count } else { i64::MAX };
        let reset = routing::rate_limit_reset_at(account, keys, now);
        let reset = if reset > 0 { reset as f64 } else { f64::INFINITY };
        let (class, _) = fallback_class(plan, id);
        let better = class < best_class
            || (class == best_class
                && (headroom > best_headroom || (headroom == best_headroom && reset < best_reset)));
        if better {
            best_class = class;
            best_headroom = headroom;
            best_reset = reset;
            squeezed = Some(account.clone());
        }
    }
    if let Some(account) = &squeezed {
        logging::verbose(
            "[Upstream]",
            &format!(
                "全部账号达到并发上限，按余量挤占账号「{}」",
                account_display(account)
            ),
        );
    }
    squeezed
}

/// 当前在途请求计数的快照（账号 id → 请求数），选路的并发过滤用。
///
/// 从 `Connections` 的表里一次读出（`snapshot` 锁内克隆，纳秒级）。
/// 拿不到运行时句柄的调用方传**空表** = 不做并发过滤（`pick_for_model`
/// 的调用点 `api::session` 有句柄，正常传真值；`describe_route_decision`
/// 属排障快照，传空表）。
pub(super) fn connection_counts(service: &UpstreamService) -> HashMap<String, usize> {
    service.connections().snapshot().into_iter().collect()
}

/// 选路策略层用的余额快照：`账号 id → 已知剩余余额`（未知的账号不在表里）。
///
/// 数据源与 `filter_balance_blocked` 同一份（`usage_records::balance_facts` 的
/// 内存事实表，零 IO）。只收**有已知数字**的账号 —— 未知余额的账号由策略层
/// 用基线权重兜底（见 `routing::strategy` 的模块头），不在这里替它编一个数。
fn balance_snapshot() -> HashMap<String, f64> {
    crate::server::core::usage_records::balance_facts()
        .into_iter()
        .filter_map(|(id, fact)| fact.remaining.map(|remaining| (id, remaining)))
        .collect()
}

fn in_group(accounts: &[Value]) -> bool {
    accounts.iter().any(|account| account.get("routingCandidateId").is_some())
}

fn request_connection_counts(service: &UpstreamService, tried: &[String], group: bool) -> HashMap<String, usize> {
    let mut counts = connection_counts(service);
    // 顺延时当前请求还持有前一轮连接；同账号的另一模型不能被这一个槽位挡住。
    if group {
        if let Some(id) = tried.last().map(|key| crate::server::core::routing_groups::account_key(key)) {
            if let Some(count) = counts.get_mut(id) { *count = count.saturating_sub(1); }
        }
    }
    counts
}

pub(super) fn allows_route_skip(service: &UpstreamService, account_id: &str) -> bool {
    !service.store.route_account(crate::server::core::routing_groups::account_key(account_id))
        .is_some_and(|account| account.get("allowRouteSkip") == Some(&Value::Bool(false)))
}

/// 下一个可用账号（全局队列，限定在 `providers` 各家的账号里，跳过已尝试的）。
///
/// `keys` 见 [`select_target_account`]：冷却按各家真名判定。
/// 排序走与第一级选路**同一个** `routing::plan_route`（同一策略、同一份运行期
/// 状态快照，只是不做粘性查找、不前进轮转游标）—— 429 降级 / 失败顺延接的
/// 「下一个」与队列面板画的顺序因此一致；并发上限的过滤由此自动获得，
/// 换号顺延不会把请求塞回一个已达上限的账号。
///
/// `pinned` 见 [`select_target_account`]：钉住账号时，候选池里只有那一个账号、
/// 它已经在 `tried_ids` 里 —— 本函数因此必然返回 None，也就是「不顺延」。
/// 这条是刻意的：模型测试问的是「这个账号行不行」，换个人跑通只会把结论搅浑。
pub(super) fn pick_next_account(
    service: &UpstreamService,
    providers: &[&str],
    keys: &routing::CooldownKeys<'_>,
    tried_ids: &[String],
    pinned: Option<&str>,
    request_routing: &super::route_context::RequestRouting,
) -> Option<Value> {
    pick_next_account_with_floor(service, providers, keys, tried_ids, pinned, request_routing, None)
}

pub(super) fn pick_next_account_with_floor(
    service: &UpstreamService,
    providers: &[&str],
    keys: &routing::CooldownKeys<'_>,
    tried_ids: &[String],
    pinned: Option<&str>,
    request_routing: &super::route_context::RequestRouting,
    context_failover_floor: Option<u64>,
) -> Option<Value> {
    if tried_ids.last().is_some_and(|last| !allows_route_skip(service, last)) {
        return None;
    }
    let accounts = scoped_accounts(service, providers, keys.requested(), pinned, Some(request_routing));
    // 换号顺延与第一级选路同一份候选剔除：被限制器拦下的账号不会在 429 之后
    // 被当作「下一个」重新塞进来
    let LimiterRouteFilter { candidates, blocked_ids: balance_blocked_ids, .. } = filter_limiter_blocked(&accounts, keys, pinned);
    let counts = request_connection_counts(service, tried_ids, in_group(&accounts));
    let rpm_used = service.rate_limiter().used_snapshot();
    let now = logging::now_ms();
    let strategies = config::routing_strategy_settings();
    // 顺延不走粘性（粘住的是「答对了的账号」，刚失败的那个不该被粘回来）；
    // 空会话键使 sticky_lookup 直接返回 None，其余快照（垫底 / 休息 / 熔断）
    // 照常参与排序
    let snap = service.route.snapshot("", now, 0);
    // 顺延**不推进**有状态策略（游标 / LRU / 加权轮询沿用第一级的起点）
    let state = service.routing();
    let balances = balance_snapshot();
    // 顺延同样跳过 RPM 打满的账号（只查不占）—— 否则刚被限流的账号会立刻
    // 被当成「下一个」再撞一次；储备账号的次序也由同一份 plan 决定。
    let rpm_blocked = rpm_blocked_accounts(&candidates, &service.rpm, now);
    let max_accounts = routing::max_accounts_by_provider(&accounts);
    let meta = routing::PlanMeta {
        strategies: &strategies,
        state: &state,
        balances: &balances,
        model: keys.requested(),
        advance: false,
        sunk: &snap.sunk,
        resting: &snap.resting,
        account_resting: &snap.account_resting,
        model_resting: &snap.model_resting,
        open: &snap.open,
        limiter_blocked: &balance_blocked_ids,
        sticky_account: None,
        rpm_blocked: &rpm_blocked,
        max_accounts: &max_accounts,
        sticky_beats_order: config::routing_settings().priority.sticky_beats_order(),
        rpm_used: Some(&rpm_used),
    };
    let mut plan = routing::plan_route(&candidates, keys, &counts, tried_ids, now, &meta);
    if let Some(floor) = context_failover_floor {
        rerank_for_context_failover(&mut plan.ordered, keys, floor);
    }
    plan.ordered.into_iter().next().map(|entry| entry.account)
}

/// 选路决策快照（请求日志「路由回放」的数据源）。
///
/// 有界：排序清单与被跳过者各最多带 12 条 —— 账号几十个时全部带上只会
/// 让每条请求日志膨胀，而前 12 位已足以回答「为什么是它、为什么不是那个」。
///
/// `strategy` 是全局默认那一档（逐家覆盖太多，回放里只给默认 + 逐家表）；
/// 界面按 `strategyLabel` 直接显示中文，不必再自己维护一张档位表。
fn decision_json(
    plan: &routing::RoutePlan,
    settings: &config::RoutingSettings,
    strategies: &config::RoutingStrategySettings,
    now: i64,
) -> Value {
    let _ = now;
    let entry_json = |entry: &routing::PlanEntry| {
        json!({
            "id": entry.id,
            "name": entry.name,
            "provider": entry.provider,
            "candidateId": crate::server::core::routing_groups::attempt_key(&entry.account),
            "memberId": entry.account.get("routingMemberId"),
            "model": entry.account.get("routingModel"),
            "state": entry.state,
            "reason": entry.reason,
        })
    };
    let providers: serde_json::Map<String, Value> = strategies
        .providers
        .iter()
        .map(|(id, strategy)| (id.clone(), Value::String(strategy.as_str().to_string())))
        .collect();
    let mut by_reason: std::collections::BTreeMap<&'static str, usize> = Default::default();
    for entry in &plan.blocked {
        *by_reason.entry(entry.state).or_insert(0) += 1;
    }
    json!({
        "strategy": strategies.default.as_str(),
        "strategyLabel": strategies.default.label(),
        "strategies": Value::Object(providers),
        "sticky": settings.sticky.as_str(),
        "priority": settings.priority.as_str(),
        "stickyHit": plan.sticky_hit,
        "picked": plan.ordered.iter().find(|entry| entry.state == "usable").map(|entry| entry.id.clone()).unwrap_or_default(),
        "ordered": plan.ordered.iter().take(12).map(entry_json).collect::<Vec<_>>(),
        "blocked": plan.blocked.iter().take(12).map(entry_json).collect::<Vec<_>>(),
        "blockedByReason": by_reason,
        "queuedTotal": plan.ordered.iter().filter(|entry| entry.state == "concurrency").count(),
        "orderedTotal": plan.ordered.len(),
        "blockedTotal": plan.blocked.len(),
    })
}

/// 把被拦截和并发排队的候选聚成可读摘要，供路由收尾文案明确指出真实原因。
fn summarize_blocked(plan: &routing::RoutePlan) -> Vec<String> {
    let mut counts: std::collections::BTreeMap<&'static str, (usize, String)> = Default::default();
    let queued = plan.ordered.iter().filter(|entry| entry.state != "usable");
    for entry in plan.blocked.iter().chain(queued) {
        let slot = counts.entry(entry.state).or_insert_with(|| (0, entry.reason.clone()));
        slot.0 += 1;
    }
    counts
        .into_iter()
        .map(|(_, (count, reason))| format!("{reason}（{count} 个）"))
        .collect()
}

/// 限制器软跳过的候选剔除：**余额不足**（限制器余额 skip 规则命中：最近读数
/// 低于阈值）或 **Token 限额**（Token skip 规则命中：当前重置窗口内消耗已达
/// 阈值）的账号在进选路**之前**整体拿掉 —— 三级选择（正常选路 / 兜底等恢复 /
/// 并发挤占）共用这一份候选。两类与限流不同，都是「等不起」或「等了也没用」的：
/// 限流有明确的恢复时间、到点自然回来，硬塞一次还能把真实 429 带回来；余额不足
/// 硬塞只会吃上游的 402 / 403，Token 限额硬塞是在跟自己的保护规则对着干。
///
/// 判定全读**内存事实表**（余额：`usage_records::balance_facts`；Token：
/// `core::limiter::token_facts`，心跳 10 秒全量刷新 + 请求收尾增量记账）——
/// 零 IO，纳秒级查表。余额回升后下一轮查询刷新事实、Token 窗口翻页后下一轮
/// 刷新归零，账号自动恢复参与，无需任何人手动清理。
///
/// `pinned`（模型测试）不剔除：测试要的是**那个账号**的真实反应 —— 被限制时
/// 把上游的拒绝原样带回来，与「限流中的账号仍会被钉住测试」同一取舍。
/// 返回 `(剔除后的候选, 被剔除的账号 id 集合)`：调用方在「一个可试的都没有」时
/// 用后者分辨 503 的原因（限制器拦截 vs 全禁用）。
struct LimiterRouteFilter {
    candidates: Vec<Value>,
    blocked_ids: std::collections::HashSet<String>,
    blocked_reasons: HashMap<String, (String, i64)>,
    deprioritized: HashMap<String, (String, i64)>,
}

fn filter_limiter_blocked(
    accounts: &[Value],
    keys: &routing::CooldownKeys<'_>,
    pinned: Option<&str>,
) -> LimiterRouteFilter {
    if pinned.is_some() {
        return LimiterRouteFilter {
            candidates: accounts.to_vec(),
            blocked_ids: Default::default(),
            blocked_reasons: Default::default(),
            deprioritized: Default::default(),
        };
    }
    let facts = crate::server::core::limiter::sources::facts();
    let counts = crate::server::core::limiter::counter::facts();
    let mut free_cache = crate::server::core::limiter::evaluate::FreeModelCache::default();
    let now = logging::now_ms();
    let mut blocked_ids = std::collections::HashSet::new();
    let mut blocked_reasons = HashMap::new();
    let mut deprioritized = HashMap::new();
    let mut candidates = Vec::with_capacity(accounts.len());
    for account in accounts {
        let key = crate::server::core::routing_groups::attempt_key(account);
        let model = keys.for_account(account);
        if let Some(info) = crate::server::core::limiter::evaluate::block_info_cached(
            account, &model, &facts, &counts, now, &mut free_cache,
        ) {
            blocked_ids.insert(key.clone());
            if !info.0.is_empty() || info.1 > 0 {
                blocked_reasons.insert(key, info);
            }
            continue;
        }
        if let Some(info) = crate::server::core::limiter::evaluate::deprioritized_info_cached(
            account, &model, &facts, &counts, now, &mut free_cache,
        ) {
            deprioritized.insert(key, info);
        }
        candidates.push(account.clone());
    }
    LimiterRouteFilter {
        candidates,
        blocked_ids,
        blocked_reasons,
        deprioritized,
    }
}

/// 该账号对该模型此前是否处于限额状态（用于「已恢复可用」日志的去噪）。
///
/// `model` 是上游真名（见 `mark_account_limited` 的说明）：读的键必须与写入
/// 侧同一个，否则「清掉一条不存在的记录」会被误判成「恢复可用」而多打一行日志
/// （或者反过来，真正的恢复不写日志）。
pub(super) fn account_had_limit(service: &UpstreamService, account_id: &str, model: &str) -> bool {
    let snapshot = service.store.list_accounts();
    routing::accounts_of(&snapshot)
        .iter()
        .find(|account| routing::account_id(account) == Some(account_id))
        .map(|account| {
            account
                .get("rateLimits")
                .and_then(|limits| limits.get(model))
                .is_some()
        })
        .unwrap_or(false)
}

/// 429 限额事件上报到运行日志（对照 Node 的 reportLimitEvent）。
///
/// 结构化 data 让前端能直接展示「账号 A → 账号 B」的切换链路与恢复时间
/// （logs-panel 读 `data.from` / `data.to` / `data.resetAtText`）。
/// `priority` 是**目标账号**的优先级（Node 在降级分支传 `next.priority`，
/// 其余分支是 `?? null`）。
///
/// `provider` 进 data（多提供商后同一条日志要能分辨是哪一家在切换）。
/// 前端只读自己认识的键，多一个键不影响既有展示。
#[allow(clippy::too_many_arguments)]
pub(super) fn report_limit_event(
    level: &str,
    message: &str,
    from: Option<&str>,
    to: Option<&str>,
    model: &str,
    upstream_code: Option<i64>,
    status_code: i32,
    reset_at: i64,
    priority: Option<i64>,
    provider: &str,
) {
    logging::log_event(
        level,
        "account",
        message,
        Some(json!({
            "model": model,
            "provider": provider,
            "from": from.unwrap_or(""),
            "to": to.unwrap_or(""),
            "priority": priority.map(Value::from).unwrap_or(Value::Null),
            "status": if status_code == 0 { 429 } else { status_code },
            "code": upstream_code.map(Value::from).unwrap_or(Value::Null),
            "resetAt": reset_at,
            "resetAtText": if reset_at > 0 { format_reset_text(reset_at as f64) } else { String::new() },
        })),
    );
}

#[cfg(test)]
mod tests {
    use super::{earliest_limit_reset_at_in, rerank_for_context_failover_with};
    use crate::server::core::routing::{self, CooldownKeys};
    use serde_json::json;

    /// 造一条带限额冷却的账号记录（形状与 `mark_rate_limited` 落盘的一致）
    fn limited(id: &str, provider: &str, model: &str, reset_at: i64) -> serde_json::Value {
        json!({
            "id": id,
            "provider": provider,
            "enabled": true,
            "rateLimits": { model: { "status": 429, "resetAt": reset_at } },
        })
    }

    fn unlimited(id: &str, provider: &str) -> serde_json::Value {
        json!({ "id": id, "provider": provider, "enabled": true })
    }

    /// 取**最早**的恢复时刻（不是最晚）：客户端该睡到第一个可能恢复的点
    #[test]
    fn the_earliest_reset_wins() {
        let keys = CooldownKeys::new("Qwen/Qwen3.8-Flash-Next");
        let now = 1_000_000i64;
        let accounts = vec![
            limited("a", "modelscope", "Qwen/Qwen3.8-Flash-Next", now + 600_000),
            limited("b", "modelscope", "Qwen/Qwen3.8-Flash-Next", now + 60_000),
            limited("c", "modelscope", "Qwen/Qwen3.8-Flash-Next", now + 300_000),
        ];
        assert_eq!(earliest_limit_reset_at_in(&accounts, &keys, now), now + 60_000);
    }

    /// 没有处在冷却期的账号 → 0（调用方据此退回原句，不拼「最早…恢复」）
    #[test]
    fn no_future_reset_reports_zero() {
        let keys = CooldownKeys::new("m");
        let now = 1_000_000i64;
        assert_eq!(earliest_limit_reset_at_in(&[], &keys, now), 0);
        assert_eq!(
            earliest_limit_reset_at_in(&[unlimited("a", "modelscope")], &keys, now),
            0
        );
    }

    /// **已过期**的冷却不算数（记录还在但时刻已过 = 未限额，与
    /// `rate_limit_reset_at` 的口径一致）——算进去会让文案报一个过去的时刻
    #[test]
    fn an_expired_cooldown_is_not_counted() {
        let keys = CooldownKeys::new("m");
        let now = 1_000_000i64;
        let accounts = vec![
            limited("a", "modelscope", "m", now - 1),
            limited("b", "modelscope", "m", now),
        ];
        assert_eq!(earliest_limit_reset_at_in(&accounts, &keys, now), 0);
    }

    /// 冷却**按模型**分键：别的模型的冷却不该影响本模型的「还要等多久」
    #[test]
    fn another_models_cooldown_is_ignored() {
        let keys = CooldownKeys::new("m");
        let now = 1_000_000i64;
        let accounts = vec![limited("a", "modelscope", "other-model", now + 600_000)];
        assert_eq!(earliest_limit_reset_at_in(&accounts, &keys, now), 0);
    }

    /// 兜底次序的类：plan 里的 usable 最先、其它非储备账号其次、储备最后。
    ///
    /// 反了会怎样：储备可能更空闲 / 恢复更早，若只按恢复时间挑，它会抢在
    /// 冷却中的 kept 前面被选中 —— 等于把 `maxAccounts` 的「只用前 N 个」作废。
    #[test]
    fn fallback_ranks_usable_before_kept_before_reserve() {
        use super::fallback_class;
        use crate::server::core::routing::{PlanEntry, RoutePlan};

        let entry = |id: &str, state: &'static str| PlanEntry {
            account: json!({"id": id, "provider": "p", "enabled": true}),
            id: id.to_string(),
            name: id.to_string(),
            provider: "p".to_string(),
            state,
            reason: String::new(),
            reset_at: 0,
        };
        let plan = RoutePlan {
            ordered: vec![entry("u1", "usable"), entry("r1", "reserve")],
            blocked: vec![],
            sticky_hit: false,
        };
        assert_eq!(fallback_class(&plan, "u1"), (0, 0), "usable 是第 0 类");
        assert_eq!(fallback_class(&plan, "r1"), (2, 1), "储备是第 2 类");
        assert_eq!(
            fallback_class(&plan, "cooling"),
            (1, usize::MAX),
            "冷却 / 并发挡下的非储备账号夹在中间（兜底仍可试一次）"
        );
    }

    /// 选路用的 RPM 阻塞集合：只收 `maxRpm > 0` 且窗口已满的账号，且**只查不占**
    /// —— 预演（选路 / 队列面板）不该吃掉一次真实配额。
    #[test]
    fn rpm_blocked_accounts_only_reports_full_windows_without_consuming() {
        use super::rpm_blocked_accounts;
        use crate::server::core::upstream::rpm::RpmWindow;
        use std::collections::HashSet;

        let rpm = RpmWindow::new();
        let accounts = vec![
            json!({"id": "a", "provider": "p", "enabled": true, "maxRpm": 1}),
            json!({"id": "b", "provider": "p", "enabled": true}),
            json!({"id": "c", "provider": "p", "enabled": true, "maxRpm": 2}),
        ];
        assert!(rpm.allow("a", 1, 1_000));
        assert!(rpm.allow("c", 2, 1_000));

        let blocked = rpm_blocked_accounts(&accounts, &rpm, 2_000);
        assert_eq!(
            blocked,
            HashSet::from(["a".to_string()]),
            "只有打满的 a 被挡；b 不限速、c 只用掉 1/2"
        );
        // 只查不占：重复预演结果不变，c 的名额也没被吃掉
        assert_eq!(rpm_blocked_accounts(&accounts, &rpm, 2_000), blocked);
        assert!(rpm.allow("c", 2, 2_000), "预演不该消耗 c 的第二个名额");
        // 不限速的账号一次都不记（`max_rpm_of == 0`）
        assert_eq!(rpm.wait_ms("b", 0, 2_000), 0);
    }

    /// 多账号时取全体最早（这条覆盖的是「取 min 而不是取第一个」）
    #[test]
    fn the_minimum_spans_all_accounts() {
        let keys = CooldownKeys::new("m");
        let now = 1_000_000i64;
        let accounts = vec![
            limited("a", "modelscope", "m", now + 900_000),
            unlimited("b", "modelscope"),
            limited("c", "modelscope", "m", now + 120_000),
            limited("d", "modelscope-intl", "m", now + 500_000),
        ];
        assert_eq!(earliest_limit_reset_at_in(&accounts, &keys, now), now + 120_000);
    }

    fn plan_entry(id: &str, provider: &str, state: &'static str) -> routing::PlanEntry {
        routing::PlanEntry {
            account: json!({ "id": id, "provider": provider }),
            id: id.into(),
            name: id.into(),
            provider: provider.into(),
            state,
            reason: "顺序优先".into(),
            reset_at: 0,
        }
    }

    #[test]
    fn context_failover_reranks_larger_window_first_then_unknown_then_smaller_and_keeps_busy_tail() {
        let mut ordered = vec![
            plan_entry("acc-small", "p-131k", "usable"),
            plan_entry("acc-unknown-1", "p-unknown-1", "usable"),
            plan_entry("acc-mid", "p-512k", "usable"),
            plan_entry("acc-big", "p-1m", "usable"),
            plan_entry("acc-unknown-2", "p-unknown-2", "usable"),
            plan_entry("acc-busy-big", "p-2m-busy", "concurrency"),
        ];
        rerank_for_context_failover_with(&mut ordered, 272_000, |entry| match entry.provider.as_str() {
            "p-131k" => Some(131_072),
            "p-512k" => Some(524_288),
            "p-1m" => Some(1_048_576),
            "p-2m-busy" => Some(2_097_152),
            _ => None,
        });
        let ids: Vec<&str> = ordered.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "acc-big",
                "acc-mid",
                "acc-unknown-1",
                "acc-unknown-2",
                "acc-small",
                "acc-busy-big",
            ]
        );
        assert!(ordered[0].reason.contains("上下文超限顺延"));
        assert!(!ordered[2].reason.contains("上下文超限顺延"));
    }

    #[test]
    fn context_failover_preserves_original_order_when_windows_tie() {
        let mut ordered = vec![
            plan_entry("acc-a", "p-a", "usable"),
            plan_entry("acc-b", "p-b", "usable"),
        ];
        rerank_for_context_failover_with(&mut ordered, 272_000, |_| Some(1_000_000));
        let ids: Vec<&str> = ordered.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, vec!["acc-a", "acc-b"]);
    }
}
