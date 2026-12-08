//! 账号选路 —— 严格优先级排队（对照 Node 版 src/workbuddy-routing.mjs 全量移植）。
//!
//! 优先级是「主备序号」：优先级必须唯一（Agent2API 改造后作用域收窄为
//! **同 provider 内**，由 account-store 在写入侧保证，见其模块头），
//! 不允许多个账号并列 —— 并列会让「同级」语义失效。本模块只做**纯判定**，
//! 数据来源是账号存储的公开形态（`store.list_accounts()` 的 `accounts` 数组），
//! 字段就是 UI 上看到的那几个：`id` / `name` / `priority` / `addedAt` /
//! `enabled` / `rateLimits`。
//!
//! ── 为什么用 `serde_json::Value` 而不是强类型结构 ──────────────
//! Node 版的判据全部作用在「公开形态对象」上，而公开形态是容错的
//! （字段缺失/类型不对都不报错，按 JS 语义回落）。这里保持同一数据源与同一
//! 语义，避免为了「类型好看」把手工编辑出的脏数据在解析期整条丢掉 ——
//! 那会让选路结果与 Node 版分叉（例如某个账号因为 `priority: "abc"` 而消失）。
//!
//! ── 规则（照抄 Node 版头部注释）──────────────────────────────
//!   1. 候选 = 启用中（`enabled !== false`）且未对「该模型」处于限额冷却期的账号；
//!   2. 取候选里优先级数值最小的那个（数值小的先用）；
//!   3. 本次已尝试过的账号（429 降级）从候选中排除，避免回环；
//!   4. 全部候选都不可用时，由调用方决定是降级重试还是透传错误。
//!
//! ── 规则 1 里的「该模型」指**上游真名**，不是请求名 ─────────────
//! `rateLimits` 的键是上游实际收到并据此记额度的那个名字。映射
//! （`modelRules.mappings`）会在发送前把请求名改写成上游真名，所以判定与写入
//! 都必须用真名 —— 键怎么来见 [`cooldown_key`]，用请求名会有什么后果见那里。
//! 传进本模块各函数的 `model` 参数因此一律是**请求名**，由函数自己按账号所属
//! 的家解析成真名（[`CooldownKeys`] 负责让这次解析每家只做一次）。
//!
//! 「当前账号」不是独立的手动选择，而是本模块选路结果在「不限模型」下的那个账号
//! （account-store 的 `get_current_entry` 按同样的判据派生）。因此界面上的「当前」
//! 与转发默认使用谁始终一致；仅当账号对某具体模型限额时，该模型的请求才会临时
//! 降级到下一个候选 —— 那是按模型的一次性决策，不改写「当前账号」。

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use serde_json::{json, Value};

use crate::server::core::account_store::priority::{by_priority_order, normalize_priority};
use crate::server::core::account_store::store_crud::{
    MAX_ACCOUNTS_LIMIT, MAX_QUEUE_LIMIT, MAX_RPM_LIMIT,
};
use crate::server::core::account_store::store_util::js_truthy;

pub mod registry;
pub mod seat;
pub mod strategy;

// 选路策略层的公开出口：枚举 / 运行时状态 / 带策略的挑选。
// 与 `pick_account_by_priority` 并存 —— 后者是策略 `priority` 的扁平实现，
// 也是「全 priority 时逐字一致」这条兼容性承诺的落点。
pub use strategy::{pick_account, RoutingState, RoutingStrategy};

/// 「请求名 → 各家上游真名」的解析缓存：限额冷却键的解析器。
///
/// ── 为什么冷却键必须是真名而不是请求名（本模块最要紧的一条）─────
/// `rateLimits` 的键是**上游按它记额度的那个名字**。映射（`modelRules.mappings`）
/// 会在发送前把请求名改写成上游真名（`providers::catalog::wire_target_for_provider`），
/// 上游因此只认识真名：它对 `deepseek-v4.1-flash` 记额度，而 `gpt-5.6-luna`
/// 这种纯对外名上游根本没见过。拿请求名当冷却键会同时坏掉三件事：
///
///   1. **写入分裂**：同一份额度被记成 `deepseek-v4.1-flash` 与 `gpt-5.6-luna`
///      两条互不相干的冷却。2026-09 实测：同一账号上 `deepseek-v4.1-flash` /
///      `gpt-5.6-luna` / `gpt-6-astra` 三个键的 `resetAt` 完全相同（它们本就
///      是同一份额度，因为后两个都是映射到第一个的对外名），账号页却显示成
///      「3 个模型限流中」。
///   2. **判定漏命中**（最实质的伤害）：用别名请求撞限额后，冷却写在别名键上；
///      接着用真名请求时读的是真名键 —— 读不到那条冷却，于是照样选中这个已经
///      限额的账号，白撞一次 429。换号链因此反复挑到「名字不同但同一个额度」
///      的账号，看起来像「映射没生效、请求还是打到原模型」。
///   3. **清除失效**：成功时按请求名清（`provider_loop::cap_cleared`），真名键下
///      那条旧记录一直留到重置时间，账号页常驻一条点不掉的限流记录。
///
/// ── 为什么按 provider 缓存（而不是每次现算）──────────────────
/// 真名是**按家**解析的：同一个 `gpt-6-astra` 在 workbuddy 家映射到
/// `deepseek-v4.1-flash`，在 catpaw 家可能映射到别的 target。而选路要对
/// **账号列表**逐个判定，同一家往往有多个账号 —— 不缓存的话，一家有几个账号
/// 就把 `wire_target_for_provider`（内含一次 `model_rules::current()` 克隆与
/// 一轮清单扫描）跑几遍。缓存键是 provider id，规模恒等于候选家数（≤6）。
///
/// 用 `Mutex` 而不是 `RefCell`：本结构会被**异步**的选路路径持有（`select_target_account`
/// 是 async），而 `RefCell` 不是 `Sync` —— 它会让整个 handler 的 future 失去
/// `Send`，编译期直接失败（这正好也说明它跨 await 存在）。锁的临界区只有
/// 几次哈希查找，且与 `wire_target_for_provider` 的解析不重叠（解析在锁外做，
/// 结果才写回），不存在锁竞争问题。
pub struct CooldownKeys<'a> {
    /// 客户端请求名（原始形态，未解析）
    requested: &'a str,
    /// provider id → 该家收到的上游真名
    resolved: Mutex<HashMap<String, String>>,
}

impl<'a> CooldownKeys<'a> {
    pub fn new(requested: &'a str) -> Self {
        Self {
            requested,
            resolved: Mutex::new(HashMap::new()),
        }
    }

    /// 本次请求的**客户端模型名**（未解析成真名的那一个）。
    ///
    /// 只给选路策略层用：轮询游标的键是 `(provider, 请求名)` —— 与冷却键
    /// 同源（同一个请求名），保证「同一模型的请求」在游标上连续。这里刻意
    /// 不返回真名：真名是**按家**解析的，而游标要跨该家的全部账号保持一致。
    pub fn requested(&self) -> &str {
        self.requested
    }

    /// 该家实际收到的上游模型名 —— 也就是它的冷却键。
    ///
    /// 解析不出（请求名为空 / 该家既不原生承载、也没有映射指向它）时原样返回
    /// 请求名：与转发侧 `wire_target_for_provider` 的 ④ 兜底同一口径 ——
    /// 那时发出去的就是请求名，键也该是它。
    ///
    /// 锁中毒（别的线程 panic 过）时**不做缓存**、直接现算 —— 缓存只是加速，
    /// 选路结果不该因为一个内部加速器而失败。
    pub fn for_provider(&self, provider_id: &str) -> String {
        if self.requested.is_empty() || provider_id.is_empty() {
            return self.requested.to_string();
        }
        if let Ok(cache) = self.resolved.lock() {
            if let Some(cached) = cache.get(provider_id) {
                return cached.clone();
            }
        }
        // 传 `None` 账号：`wire_target_for_provider` 当前不读它（同家多条映射
        // 由 target 的通道前缀判定，见那里的说明），而选路时账号还没被选中 ——
        // 「按账号解析」在判定阶段根本无从谈起。
        //
        // ── 自定义提供商走自己的解析（第二阶段）───────────────────
        // modelRules 的映射表不认识 custom id（添加侧按注册表校验），
        // `wire_target_for_provider` 对它只会原样返回请求名 —— 而自定义家的
        // 真名解析有自己的数据源（提供商记录上的 `mappings`，见
        // `custom_providers::wire_model_for`）。跳过这一步会让 alias 请求的
        // 冷却写在请求名上：正是本模块头描述的那类「判定漏命中、已限额账号
        // 被反复选中」的事故形态，所以这里必须按家分派。
        let wire = if crate::server::core::custom_providers::is_custom_provider_id(provider_id) {
            crate::server::core::providers::custom::forward::cooldown_model(
                provider_id,
                self.requested,
            )
        } else {
            crate::server::core::providers::catalog::wire_target_for_provider(
                self.requested,
                provider_id,
                None,
            )
            .model
        };
        if let Ok(mut cache) = self.resolved.lock() {
            cache.insert(provider_id.to_string(), wire.clone());
        }
        wire
    }

    /// 某条账号记录的冷却键：按它所属的家解析（每条账号记录只属于一家）。
    pub fn for_account(&self, account: &Value) -> String {
        self.for_provider(provider_of(account))
    }
}

/// 账号对某模型是否处于限额冷却期。
///
/// 对应 Node 版 `isRateLimited(account, model, now)`：只认 `rateLimits[model].resetAt`
/// 是**未来**时间戳的情况；记录存在但已过期 = 未限额（冷却自然结束，不必清理）。
///
/// 这里的 `keys` 把请求名解析成**上游真名**再查（理由见 [`CooldownKeys`]）。
pub fn is_rate_limited(account: &Value, keys: &CooldownKeys<'_>, now: i64) -> bool {
    rate_limit_reset_at(account, keys, now) > 0
}

/// 限额恢复时间（未限额返回 0）。
///
/// Node 版口径：`Number(limit.resetAt) || 0`，只有大于 now 才返回，
/// 否则返回 0 —— 这个 0 在选路里表示「当前可用」，不是「立刻恢复」。
///
/// 冷却键按 [`CooldownKeys`] 解析（真名，不是请求名）。
pub fn rate_limit_reset_at(account: &Value, keys: &CooldownKeys<'_>, now: i64) -> i64 {
    let key = keys.for_account(account);
    // 三个来源：账号级冷却、提供商级冷却、该模型自己的限流；取最晚的一个。
    let candidates = [
        account.pointer("/routingCooldowns/@account/resetAt"),
        account.pointer("/providerCooldown/resetAt"),
        account
            .get("rateLimits")
            .and_then(|limits| limits.get(key.as_str()))
            .and_then(|limit| limit.get("resetAt")),
    ];
    candidates
        .into_iter()
        .flatten()
        .filter_map(js_number)
        .filter(|reset| *reset > now as f64)
        .map(|reset| reset as i64)
        .max()
        .unwrap_or(0)
}

/// 冷却来自哪一级：账号级 / 提供商级 / 该账号的当前模型（与 \`rate_limit_reset_at\` 的三来源同序）。
fn cooldown_scope(account: &Value, reset_at: i64) -> &'static str {
    if account
        .pointer("/providerCooldown/resetAt")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        == reset_at
    {
        "提供商"
    } else if account
        .pointer("/routingCooldowns/@account/resetAt")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        == reset_at
    {
        "账号"
    } else {
        "该账号的当前模型"
    }
}

/// 账号是否可用于转发：启用 + 未被该模型限额。
/// `reason` ∈ `Some("disabled")` | `Some("rate-limited")` | `None`（可用）。
pub fn account_usability(account: &Value, keys: &CooldownKeys<'_>, now: i64) -> AccountUsability {
    // Node: `account?.enabled === false` —— 只有显式 false 才算禁用，
    // 缺失/字符串 "false"/0 都视为启用（与 account-store 的 enabled() 同口径）
    if matches!(account.get("enabled"), Some(Value::Bool(false))) {
        return AccountUsability {
            usable: false,
            reason: Some("disabled"),
        };
    }
    if is_rate_limited(account, keys, now) {
        return AccountUsability {
            usable: false,
            reason: Some("rate-limited"),
        };
    }
    if super::plugin_host::wasm::catalog::route_allowed(account, &keys.for_account(account))
        == Some(false)
    {
        return AccountUsability {
            usable: false,
            reason: Some("account-model-unavailable"),
        };
    }
    AccountUsability {
        usable: true,
        reason: None,
    }
}

/// `account_usability` 的结果
#[derive(Clone, Copy, Debug)]
pub struct AccountUsability {
    pub usable: bool,
    pub reason: Option<&'static str>,
}

/// 账号记录上的并发上限（单账号**同时在途**的下游请求数）。
///
/// 「一次下游请求 = 一条连接」的计数在 `upstream::connections`（账号页「连接数」
/// 列的数据源），口径正是并发上限要限制的东西，所以这里直接读账号记录上的
/// `maxConcurrent` 与那份计数比对。记录里没有该键、或值不是数字 = 0 = **不限**
/// —— 与写入侧（`store_crud::apply_patch` 的 0）和公开形态
/// （`store_util::max_concurrent_public` 的缺省 0）三条口径一致。
pub fn max_concurrent_of(account: &Value) -> u64 {
    account
        .get("maxConcurrent")
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

/// 滚动 60 秒的请求上限（`maxRpm`）：0 = **不限**。
///
/// 与 [`max_concurrent_of`] 同一口径（缺键 / 非数字 = 0），另外在读侧再封顶
/// 一次 [`MAX_RPM_LIMIT`] —— 写入侧已经挡过一遍（`store_crud` 的归一化），
/// 但手改记录、旧数据、导入文件都能绕过写入侧；选路是最后一个能拦住
/// 「一个账号一秒打一万次」的地方。
pub fn max_rpm_of(account: &Value) -> u64 {
    account
        .get("maxRpm")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(MAX_RPM_LIMIT)
}

/// 单账号超出 RPM 后的最长排队等待时间（秒，默认 60；0 = 不等待）。
pub fn rpm_wait_seconds_of(account: &Value) -> u64 {
    account
        .get("rpmWaitSeconds")
        .and_then(Value::as_u64)
        .unwrap_or(crate::server::core::account_store::store_crud::DEFAULT_RPM_WAIT_SECONDS)
}

/// 该账号最近 1 分钟滑动窗口内的请求数是否已达 RPM 上限（`maxRpm == 0` 恒 false）。
pub fn at_rpm_limit(account: &Value, id: &str, rpm_used: &HashMap<String, usize>) -> bool {
    let limit = max_rpm_of(account);
    limit > 0 && rpm_used.get(id).copied().unwrap_or(0) >= limit as usize
}

/// 同一 provider **同时使用**的账号数上限（`maxAccounts`）：0 = **不限**。
///
/// 「同时使用」按选路顺序的前 N 个账号计（其余是储备账号），见 Phase 2 的
/// `reserve_flags`。读侧封顶 [`MAX_ACCOUNTS_LIMIT`]，理由同 [`max_rpm_of`]。
pub fn max_accounts_of(account: &Value) -> u64 {
    account
        .get("maxAccounts")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(MAX_ACCOUNTS_LIMIT)
}

/// 把账号记录上的 `maxAccounts` 汇总成**逐家**上限：同一 provider 取该家所有
/// 账号里**最小的非零值**（0 = 不限，不参与取最小）。全为 0 的家不出现在表里
/// （= 不限）。
///
/// 为什么取最小非零：`maxAccounts` 存在每条账号记录上，同一家不同账号可能填了
/// 不同的值（手改 / 旧数据 / 批量编辑）。选路只能执行一个数，取最小的那个是
/// 唯一不会**超出**任何一条账号声明的口径；全 0 说明这家没设上限。
///
/// ── 只统计「会参与转发」的账号 ──────────────────────────────
/// 禁用 / 无凭证的账号永远进不了 `plan_route` 的可用位次，却带着一个
/// `maxAccounts` 值 —— 把它们算进汇总会让一个从未上场的账号把整家上限压小
/// （例如 3 个启用账号 + 1 个已禁用但填了 `maxAccounts=1` 的旧记录 ⇒ 只放行
/// 1 个，另外两个被无端标成储备）。公开形态里这两个事实是显式布尔：
/// `enabled === false` / `hasCredentials === false`；缺键按「是」处理（与
/// `account_usability` 的「只有显式 false 才算禁用」同一口径）。
pub fn max_accounts_by_provider(accounts: &[Value]) -> HashMap<String, u64> {
    let mut caps: HashMap<String, u64> = HashMap::new();
    for account in accounts {
        if !counts_toward_max_accounts(account) {
            continue;
        }
        let cap = max_accounts_of(account);
        if cap == 0 {
            continue;
        }
        caps.entry(provider_of(account).to_string())
            .and_modify(|current| *current = (*current).min(cap))
            .or_insert(cap);
    }
    caps
}

/// 这条账号记录是否算进 `maxAccounts` 的汇总（启用且看起来有凭证）。
fn counts_toward_max_accounts(account: &Value) -> bool {
    !matches!(account.get("enabled"), Some(Value::Bool(false)))
        && !matches!(account.get("hasCredentials"), Some(Value::Bool(false)))
}

/// 逐家的「储备位次」标记：前 `max_accounts` 个可用账号保持可用，其余为储备。
/// `max_accounts == 0` = **不限**，全 false。
///
/// 储备是**本次调用**的标记，不是账号的永久属性：应用后 [`plan_route`] 会把
/// 所有 `reserve` 稳定后置到 `ordered` 末尾，因此线性转发一定先走完本家 / 跨家
/// 的全部 `usable` 位次，才会轮到储备。重试时前面的 kept 已进 `tried` / `blocked`，
/// 重新计算后原来的储备会被提升为 `usable` —— 这正是「前面的都不可用才使用」
/// 的实现方式，不跨调用保存原始 kept 集合。
fn reserve_flags(len: usize, max_accounts: u64) -> Vec<bool> {
    if max_accounts == 0 {
        return vec![false; len];
    }
    (0..len).map(|index| index as u64 >= max_accounts).collect()
}

/// 账号在途已满时的排队上限（`queueLimit`）：0 = **不排队**（直接换号 / 429）。
///
/// 读侧封顶 [`MAX_QUEUE_LIMIT`]，理由同 [`max_rpm_of`]。
pub fn queue_limit_of(account: &Value) -> u64 {
    account
        .get("queueLimit")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(MAX_QUEUE_LIMIT)
}

/// 按优先级挑选本次请求使用的账号。
///
/// `accounts` 为 store.listAccounts().accounts 的公开形态；
/// `exclude_ids` 是本次请求已尝试过的账号 id（429 降级用）。
/// 返回账号对象，或 None（没有可用账号）。
///
/// `keys` 是请求名到各家真名的解析器（冷却键，见 [`CooldownKeys`]）。
///
/// `counts` 是各账号**当前在途请求数**（账号 id → 数，`upstream::connections`
/// 的快照）：`maxConcurrent > 0` 且在途数已达上限的账号被跳过，请求转给
/// 其他账号。没有运行时计数可拿的调用方传**空表** = 不做并发过滤（见
/// `pick_for_model` / `describe_route_decision` 的说明）。
///
/// ── 并发上限是**软上限**（选路与 rebind 之间的微小窗口）────────
/// 两个并发请求可能在同一瞬间选中同一个账号、然后各自 +1 —— 期间谁都还
/// 读不到对方的计数。为此引入额外加锁不值得：超出的那 1-2 个请求只意味着
/// 短暂超载（请求结束计数立刻回落），而选路必须是「读一次快照、立刻决策」
/// 的廉价操作。把这个口径写明：**允许短暂超 1-2 个，不做强一致**。
///
/// 排序取首位即为唯一答案（优先级唯一由写入侧保证）；并列属手工编辑出来的
/// 异常数据，按加入时间兜底，结果依旧稳定。
pub fn pick_account_by_priority(
    accounts: &[Value],
    keys: &CooldownKeys<'_>,
    counts: &HashMap<String, usize>,
    exclude_ids: &[String],
    now: i64,
) -> Option<Value> {
    let mut candidates = usable_candidates(accounts, keys, counts, exclude_ids, now);
    if candidates.is_empty() {
        return None;
    }
    candidates.sort_by(compare_by_priority);
    candidates.into_iter().next()
}

/// 选路的**可用候选**：`pick_account_by_priority` 与策略层（[`strategy`]）共用
/// 的唯一一份过滤。
///
/// ── 为什么要抽出来 ─────────────────────────────────────────
/// 策略层要在同一份候选集合上做「分组 → 组内挑一个」，若它自己再写一遍过滤，
/// 「按策略选」与「按优先级选」迟早会在边界数据（手工编辑的脏记录、并发上限的
/// 软窗口）上分叉。抽成一处后，两条路径看到的是同一批账号 ——
/// 「全 `priority` 时结果逐字一致」这条兼容性承诺因此是**结构性**的，而不是
/// 靠两份代码碰巧写得一样。
///
/// 过滤判据（与改造前逐字相同）：有非空 id、不在 `exclude_ids` 里、可用
/// （启用 + 该模型未限流）、未达并发上限。
///
/// ⚠️ **不处理模型级 rest**：本函数拿不到 `RouteState`（没有 model /
/// [`PlanMeta`] 入参），只做静态过滤。模型级 rest（[`PlanMeta::model_resting`]）
/// 由 [`plan_route`] 在调用策略层之前统一过滤；生产转发与队列端点必须走
/// [`plan_route`]，本函数只服务于旧的扁平优先级路径
/// （[`pick_account_by_priority`]）与策略层内部的二次过滤，**不要**把它当作
/// 新的选路入口。
fn usable_candidates(
    accounts: &[Value],
    keys: &CooldownKeys<'_>,
    counts: &HashMap<String, usize>,
    exclude_ids: &[String],
    now: i64,
) -> Vec<Value> {
    accounts
        .iter()
        .filter(|account| {
            let Some(id) = account_id(account) else {
                return false;
            };
            if exclude_ids.iter().any(|excluded| excluded == id) {
                return false;
            }
            account_usability(account, keys, now).usable
                // 并发过滤放在 usability 之后：先答「这个账号让不让你用」，
                // 再答「它忙不忙」—— 禁用 / 限流的原因不变，这里只追加一条。
                && !at_concurrency_limit(account, id, counts)
        })
        .cloned()
        .collect()
}

/// 该账号的在途请求数是否已达并发上限（`maxConcurrent == 0` = 不限，恒 false）。
///
/// 计数缺失按 0（空闲）算：快照里只留非零项（见 `Connections::snapshot`），
/// 「缺键」与「0 个在途」是同一件事。
fn at_concurrency_limit(account: &Value, id: &str, counts: &HashMap<String, usize>) -> bool {
    let limit = max_concurrent_of(account);
    limit > 0 && counts.get(id).copied().unwrap_or(0) >= limit as usize
}

/// 按**指定模型**派生队首：候选先收窄到「清单里有这个模型的家」，再走
/// [`pick_account_by_priority`] 的常规判据（启用 + 该模型未限流 + 优先级序）。
///
/// ── 为什么要单独有这个函数（`pick_current` 不够用）──────────────
/// 账号库里的「当前账号」是**不限模型**的队首（只判启用 + 凭证），转发层却还要
/// 剔除「对该模型限流中」的账号。两者在「队首正被限流」时给出不同答案：界面标着
/// ★ 的那个账号，请求根本不会走它。账号页要回答的是「下一个请求会先用谁」，
/// 所以必须按模型派生，见 `/api/session` 的 `routedAccountId`。
///
/// ── 为什么要传 `providers` 而不是只给 model ──────────────────
/// 全局队列里四家混排，但一家只能承接**它自己清单里有的**模型（见
/// `providers::router::route_for_forward`）。少了这道收窄，一个「优先级更小、
/// 也对该模型未限流、但根本不提供该模型」的账号会被误判成队首。
/// `providers` 为空（未知模型）时不过滤 —— 宁可退回全局队首，也不给空答案。
///
/// `hasCredentials` 也算进判据：转发挑出候选后还要取到会话才用，无凭证的账号
/// 必然被跳过，前端按同一口径推算时才不会把这种账号标成 ★。
///
/// 冷却键按各家真名解析（[`CooldownKeys`]）—— 界面标的 ★ 因此与转发实际会先试
/// 的那个账号同判据：别名请求撞限额后，★ 不会再指向那个额度已耗尽的账号。
///
/// `counts` 的口径同样要对齐真实选路（并发过滤，见
/// [`pick_account_by_priority`]）：★ 推算拿得到运行时计数就传（`/api/session`
/// 从 `UpstreamService::connections()` 取），拿不到就传空表 = 并发不过滤 ——
/// 宁可 ★ 少剔一个忙账号，也不要让整条推算在缺数据时静默失效。
pub fn pick_for_model(
    accounts: &[Value],
    model: &str,
    providers: &[&str],
    counts: &HashMap<String, usize>,
    now: i64,
) -> Option<Value> {
    let candidates: Vec<Value> = accounts
        .iter()
        .filter(|account| {
            if !providers.is_empty()
                && !providers.iter().any(|known| *known == provider_of(account))
            {
                return false;
            }
            !matches!(account.get("hasCredentials"), Some(Value::Bool(false)))
        })
        .cloned()
        .collect();
    let keys = CooldownKeys::new(model);
    pick_account_by_priority(&candidates, &keys, counts, &[], now)
}

/// 账号记录上的 provider id（缺失按默认 provider 兜底，与 store 的
/// `StoredAccount::provider` 同口径）。
pub fn provider_of(account: &Value) -> &str {
    account
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or(crate::server::core::providers::DEFAULT_PROVIDER_ID)
}

/// 选路决策的完整快照（供日志展示与排障）：
///   `{ picked, priority, candidateCount, blocked: [{ id, name, reason }], total }`
///
/// Node 版 workbuddy-routing.mjs 同名导出 `describeRouteDecision` 的对等物：
/// 生产路径用不到（Node 同样只导出未使用，仅 smoke test 覆盖），
/// 但排障时能直接拿来比对「为什么选了 B 而不是 A」，故保留 —— 字段与 Node 逐一对齐。
#[allow(dead_code)]
pub fn describe_route_decision(
    accounts: &[Value],
    model: &str,
    exclude_ids: &[String],
    now: i64,
) -> Value {
    let keys = CooldownKeys::new(model);
    let mut blocked: Vec<Value> = Vec::new();
    let mut candidate_count = 0usize;
    for account in accounts {
        let Some(id) = account_id(account) else {
            continue;
        };
        if exclude_ids.iter().any(|excluded| excluded == id) {
            blocked.push(json!({
                "id": id,
                "name": account_name(account, id),
                "reason": "tried",
            }));
            continue;
        }
        let usability = account_usability(account, &keys, now);
        if usability.usable {
            candidate_count += 1;
        } else {
            blocked.push(json!({
                "id": id,
                "name": account_name(account, id),
                "reason": usability.reason.unwrap_or(""),
            }));
        }
    }
    // 排障快照，拿不到运行时的在途计数（它住在 UpstreamService 里），
    // 传空表 = 并发过滤不生效 —— 这里只回答「按启用/限流该选谁」。
    let picked = pick_account_by_priority(accounts, &keys, &HashMap::new(), exclude_ids, now);
    let priority = picked
        .as_ref()
        .map(|account| normalize_priority_value_of(account))
        .unwrap_or(Value::Null);
    json!({
        "picked": picked.unwrap_or(Value::Null),
        "priority": priority,
        "candidateCount": candidate_count,
        "blocked": blocked,
        "total": accounts.len(),
    })
}

/// 账号 id（非空字符串才算；对应 Node 的 `account?.id` 真值判定）
pub fn account_id(account: &Value) -> Option<&str> {
    account
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
}

/// 账号展示名：`displayName`（统一展示名，见 `store_view::display_name_of`）
/// → `name` → id（快照缺 `displayName` 时按旧口径回落）
pub fn account_name(account: &Value, id: &str) -> String {
    account
        .get("displayName")
        .filter(|value| js_truthy(value))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            account
                .get("name")
                .filter(|value| js_truthy(value))
                .and_then(|value| match value {
                    Value::String(text) => Some(text.to_string()),
                    other => Some(other.to_string()),
                })
        })
        .unwrap_or_else(|| id.to_string())
}

/// 从 store 快照 `{ currentAccountId, accounts: [...] }` 取账号数组。
/// 形状不对（手工编辑坏数据）时返回空列表 —— 与 Node 的
/// `Array.isArray(accounts) ? accounts : []` 同义。
pub fn accounts_of(snapshot: &Value) -> Vec<Value> {
    snapshot
        .get("accounts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// 选路排序键：`(归一后的优先级, 加入时间)`。策略层也要按同一把尺子给
/// 账号排序 / 求「组内最优先」的那个，所以键的构造必须只有一处。
///
/// `routingPriority` 是 `routing_scope` 给候选快照打的**投影位次**（路由
/// 覆盖生效时才有）；它优先于账号库里的 `priority`，其余情况仍按 `priority`
/// —— 无投影时与本地原实现逐字一致。
fn priority_key(account: &Value) -> (i64, i64) {
    (
        normalize_priority(
            account
                .get("routingPriority")
                .or_else(|| account.get("priority")),
            crate::server::core::account_store::priority::DEFAULT_PRIORITY,
        ),
        js_number(account.get("addedAt").unwrap_or(&Value::Null)).unwrap_or(0.0) as i64,
    )
}

/// 选路排序：优先级升序，同优先级按加入时间（复用 account-store 的规则实现，
/// 保证「界面排序」与「转发顺序」永远同一套判据）。
fn compare_by_priority(a: &Value, b: &Value) -> std::cmp::Ordering {
    by_priority_order(priority_key(a), priority_key(b))
}

/// 公开形态里的 priority（归一后的数值）——对应 Node 在日志里打印的 `priority`。
/// 这里沿用 store 归一后的值（Rust 的公开形态一定带这个字段）。
fn normalize_priority_value_of(account: &Value) -> Value {
    Value::from(normalize_priority(
        account.get("priority"),
        crate::server::core::account_store::priority::DEFAULT_PRIORITY,
    ))
}

/// JS `Number(x)`：解析不出（NaN）时返回 None，由调用方按 `|| 0` 兜底。
fn js_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                // JS: Number('') === 0（与 Number('abc') 的 NaN 不同）
                Some(0.0)
            } else {
                trimmed
                    .parse::<f64>()
                    .ok()
                    .filter(|value| value.is_finite())
            }
        }
        // Boolean / null / 对象 / 数组：Number(true)=1、Number(null)=0、
        // 其余 NaN。这些取值在真实数据里不会出现，但按 JS 语义实现不费事
        Value::Bool(flag) => Some(if *flag { 1.0 } else { 0.0 }),
        Value::Null => Some(0.0),
        _ => None,
    }
}

// ─── 策略路由（plan_route）────────────────────────────────────
//
// 两种策略（顺序优先 / 负载均衡）与三种排序修饰
// （垫底 / 休息 / 熔断）都落在这里：输入一张**快照**，输出一份**带原因的
// 排序清单**。转发选路（rotate.rs）按清单从头往后找人；队列端点
// （api::routing）把整张清单原样画给用户。两条路调的是同一个函数，
// 「界面标的顺序」与「转发实际走的顺序」因此不可能分叉。

use crate::server::config::{RoutingStrategySettings, StickyMode};

/// 一条候选在计划里的样子（转发用 `account`，界面用其余字段）。
#[derive(Clone, Debug)]
pub struct PlanEntry {
    pub account: Value,
    pub id: String,
    pub name: String,
    pub provider: String,
    /// 状态码：`usable` / `tried` / `disabled` / `cooldown` / `concurrency` /
    /// `limiter` / `no-credentials` / `rpm`（RPM 超限）/ `reserve`（储备账号）
    pub state: &'static str,
    /// 一句「为什么排这 / 为什么跳过」（队列面板与请求详情直接展示）
    pub reason: String,
    /// 限额恢复时刻（毫秒；0 = 未限流）
    pub reset_at: i64,
}

/// 一份选路计划：可用候选（排好序）+ 被跳过的候选（各带原因）。
pub struct RoutePlan {
    pub ordered: Vec<PlanEntry>,
    pub blocked: Vec<PlanEntry>,
    /// 粘性命中的账号是否真的参与了排序（它可用且未被排除）
    pub sticky_hit: bool,
}

/// 策略排序要读的**全部外部事实**（一次快照，纯函数不写任何状态）。
///
/// `strategies` / `state` / `balances` / `model` / `advance` 是**选路策略维度**
/// （本实现的 6 档、逐家）；`sunk` / `resting` / `open` / `limiter_blocked` /
/// `sticky_account` 是**上游引入的四个维度**（粘性 / 退避 / 垫底 / 熔断）。
/// 两者在 [`base_order`] 与后续稳定修饰里合流。
pub struct PlanMeta<'a> {
    /// 逐家策略（全局默认 + 逐家覆盖）
    pub strategies: &'a RoutingStrategySettings,
    /// 选路策略的运行时状态（轮询游标 / LRU 时刻 / SWRR 权重）
    pub state: &'a RoutingState,
    /// 账号 id → 已知剩余余额（余额加权的权重来源；未知的账号不在表里）
    pub balances: &'a HashMap<String, f64>,
    /// 本请求的模型名（轮询游标按 `(provider, 模型)` 分键）
    pub model: &'a str,
    /// 是否推进有状态的策略（轮询游标 / LRU / SWRR）；预演（队列面板 / 429 顺延）传 `false`
    pub advance: bool,
    /// 沉底账号 → 沉底时刻（限流垫底）
    pub sunk: &'a HashMap<String, i64>,
    /// 休息中的账号 → 休息截止时刻（失败退避）
    pub resting: &'a HashMap<String, i64>,
    /// 账号级**硬**休息：账号 id → 恢复截止时刻。
    ///
    /// 与 `resting` 分工：`resting` 是网络失败的指数退避（软垫底，仍可能被
    /// 选中试一次），本表是「余额耗尽 / 需要人机验证」这类**换模型也没用**
    /// 的失败 —— 直接跳过，且不分模型（额度按账号算）。
    pub account_resting: &'a HashMap<String, i64>,
    /// 模型级 rest：(账号 id, 模型) → 休息截止时刻。
    ///
    /// 与 `resting` 分工：`resting` 是**账号级**退避（对所有模型生效，只垫底），
    /// `model_resting` 是**模型级**冷却（只跳过该模型的候选，硬过滤）。
    pub model_resting: &'a HashMap<(String, String), i64>,
    /// 熔断打开的账号
    pub open: &'a std::collections::HashSet<String>,
    /// 被限制器软跳过的账号（余额不足 / Token 限额，调用方判好传入）
    pub limiter_blocked: &'a std::collections::HashSet<String>,
    /// 已达滚动 RPM 上限的账号 id（`maxRpm`）：直接跳过，等窗口滚动。
    ///
    /// 由调用方（`UpstreamService` 持有 `RpmWindow`）算好传入 —— 选路本身
    /// 不维护计数器，保持「读一次快照、立刻决策」的纯函数语义。
    pub rpm_blocked: &'a HashSet<String>,
    /// provider id → 该家**同时使用**的账号数上限（`maxAccounts`；0 / 缺键 = 不限）。
    ///
    /// 用**逐家**表而非单个数字：跨家队列里一家的上限不能把另一家也算成储备。
    /// 由 [`max_accounts_by_provider`] 从账号记录汇总：同家取**最小的非零**
    /// `maxAccounts`，全 0 的家不进表。
    ///
    /// 超出上限的位次标成 `reserve`，并被稳定后置到整条 `ordered` 的末尾
    /// （不是只在本家组内后置）—— 线性转发会先用完所有 `usable`，再回头试储备。
    pub max_accounts: &'a HashMap<String, u64>,
    /// 粘性命中的账号 id（`None` = 无命中）
    pub sticky_account: Option<&'a str>,
    /// 粘性命中是否高于消耗顺序（上游 `routingPriority` 档位）
    pub sticky_beats_order: bool,
    /// 各账号最近 60 秒滑窗内已发出的请求数（`None` = 不做本地 RPM 过滤）
    pub rpm_used: Option<&'a HashMap<String, usize>>,
}

/// 时间戳 → 「HH:MM」短文案（原因句里用，按**操作者本机时区** —— 与请求
/// 统计的切日同一口径：用户看的是「我这里几点恢复」）。跨天时补「明天」前缀。
fn clock_text(reset_at: i64, now: i64) -> String {
    use chrono::{TimeZone, Timelike};
    let Some(secs) = reset_at.checked_div(1000) else {
        return String::new();
    };
    let Some(time) = chrono::Local.timestamp_opt(secs, 0).single() else {
        return String::new();
    };
    let days_ahead = (reset_at - now).max(0) / (24 * 3600 * 1000);
    let prefix = match days_ahead {
        0 => String::new(),
        1 => "明天 ".to_string(),
        _ => format!("{days_ahead} 天后 "),
    };
    format!("{prefix}{:02}:{:02}", time.hour(), time.minute())
}

/// 把可用候选按策略排出先后（不处理垫底 / 休息 / 熔断那三层修饰）。
///
/// 排序实现委托给 [`strategy::order_candidates`]：跨家分组序（全局优先级）+
/// 组内策略序（逐家策略）。「界面画的顺序」与「转发实际走的顺序」因此共用
/// 同一份实现。
fn base_order(
    candidates: &[Value],
    counts: &HashMap<String, usize>,
    now: i64,
    meta: &PlanMeta<'_>,
) -> Vec<Value> {
    strategy::order_candidates(
        candidates,
        meta.model,
        counts,
        now,
        meta.strategies,
        meta.state,
        meta.balances,
        meta.advance,
    )
}

/// 生成一份完整的选路计划（转发选路与队列端点共用的**唯一**排序实现）。
///
/// `excluded` 是本轮已试过的账号（429 降级 / 失败顺延），它们进 `blocked`
/// （state = `tried`）——「这条请求不会再碰它」本来就是排障时要看的答案。
pub fn plan_route(
    accounts: &[Value],
    keys: &CooldownKeys<'_>,
    counts: &HashMap<String, usize>,
    excluded: &[String],
    now: i64,
    meta: &PlanMeta<'_>,
) -> RoutePlan {
    let mut ordered: Vec<Value> = Vec::new();
    let mut queued: Vec<(Value, &'static str)> = Vec::new();
    let mut blocked: Vec<PlanEntry> = Vec::new();
    for account in accounts {
        let Some(id) = account_id(account) else {
            continue;
        };
        let id = id.to_string();
        let name = account_name(account, &id);
        let provider = provider_of(account).to_string();
        let entry = |state: &'static str, reason: String| PlanEntry {
            account: account.clone(),
            id: id.clone(),
            name: name.clone(),
            provider: provider.clone(),
            state,
            reason,
            reset_at: rate_limit_reset_at(account, keys, now),
        };
        if excluded.iter().any(|tried| tried == &id) {
            blocked.push(entry("tried", "本轮已试过，不再回试".to_string()));
            continue;
        }
        if matches!(account.get("enabled"), Some(Value::Bool(false))) {
            blocked.push(entry("disabled", "已禁用，不参与转发".to_string()));
            continue;
        }
        if super::plugin_host::wasm::catalog::route_allowed(account, &keys.for_account(account))
            == Some(false)
        {
            blocked.push(entry(
                "model-permission",
                "当前账号没有该模型的使用权限".to_string(),
            ));
            continue;
        }
        if meta.limiter_blocked.contains(&id) {
            blocked.push(entry(
                "limiter",
                "被限制器拦下（余额不足或 Token 周期用量到顶），自动恢复后回来".to_string(),
            ));
            continue;
        }
        // 滚动 RPM 超限（`maxRpm`）：本窗口内已打满，等窗口滚动再回来。
        // 与 `limiter` 分工：那边是余额 / Token 周期用量，这边是**每分钟**的
        // 请求速率；计数由调用方的 `RpmWindow` 维护，选路只消费结果。
        if meta.open.contains(&id) {
            blocked.push(entry(
                "breaker",
                "连续失败保护中，到保护结束后才允许重新尝试".to_string(),
            ));
            continue;
        }
        if meta.rpm_blocked.contains(&id) {
            blocked.push(entry("rpm", "RPM 超限，等待窗口滚动后自动回来".to_string()));
            continue;
        }
        let reset_at = rate_limit_reset_at(account, keys, now);
        if reset_at > 0 {
            blocked.push(entry(
                "cooldown",
                format!(
                    "{}冷却中，{} 恢复（恢复后自动回来）",
                    cooldown_scope(account, reset_at),
                    clock_text(reset_at, now)
                ),
            ));
            continue;
        }
        // 账号级**硬**休息（余额耗尽 / 需要人机验证）：换模型也没用，直接跳过。
        // 与下面的 `model_resting` 分工：那边只停一格，这边停整个账号；
        // 与函数末尾的 `resting`（软垫底）分工：那边只是排到队尾。
        if meta.account_resting.contains_key(&id) {
            blocked.push(entry(
                "cooldown",
                "额度耗尽/需要验证，恢复后自动回来".to_string(),
            ));
            continue;
        }
        // 模型级 rest：只跳过「这个账号 × 这个模型」这一格，同账号其他模型照常
        // 参与。键必须是**上游真名**（与 `rateLimits` / 模型级冷却同一口径）：
        // Task 1.3 在转发收尾时按真名 `rest_mark`，而本函数的 `meta.model` 是
        // 请求名 —— 用请求名查会在有映射时静默漏命中。
        // 账号级 `resting` 不在这里 —— 它是退避，对所有模型统一垫底
        // （见函数末尾的稳定修饰），不是硬跳过。
        if let Some(until) = meta
            .model_resting
            .get(&(id.clone(), keys.for_provider(&provider)))
        {
            blocked.push(entry(
                "cooldown",
                format!("模型限流至 {}（恢复后自动回来）", clock_text(*until, now)),
            ));
            continue;
        }
        // 并发已满或速率已满 ≠ 不可用：先确认账号本身可用（有凭证/权限/未熔断/未冷却），
        // 再把当前满员的账号收入队尾排队等槽位或配额，不再直接当作不可用丢弃。
        if at_concurrency_limit(account, &id, counts) {
            queued.push((account.clone(), "concurrency"));
            continue;
        }
        if meta
            .rpm_used
            .is_some_and(|used| at_rpm_limit(account, &id, used))
        {
            queued.push((account.clone(), "rate-limit"));
            continue;
        }
        if matches!(account.get("hasCredentials"), Some(Value::Bool(false))) {
            blocked.push(entry(
                "no-credentials",
                "没有可用凭证，登录后才能接请求".to_string(),
            ));
            continue;
        }
        ordered.push(account.clone());
    }

    // 基础序（策略）→ 稳定修饰：没沉底的在前 → 没休息的在前 → 没熔断的在前
    //
    // 三个修饰**跨策略**生效：垫底（Sink）解决的是「每次回到第 1 位再撞一次
    // 429」，退避解决的是「反复失败反复撞」—— 它们在优先级策略下同样成立；
    // 若只对轮询生效，默认策略下这两个开关就是摆设。稳定排序保证
    // 同档内的先后仍由策略的基础序决定（优先级下 = 位次）。
    //
    // 粘性放在**基础序之后**：策略排序会重排整张表，先插队会被它冲掉。
    // 粘性命中的可用账号提到最前（它可用，请求就会走它 —— 排序必须如实反映）。
    let mut arranged = base_order(&ordered, counts, now, meta);
    let mut sticky_hit = false;
    if meta.sticky_beats_order {
        if let Some(hit) = meta.sticky_account {
            if let Some(index) = arranged
                .iter()
                .position(|account| account_id(account) == Some(hit))
            {
                let hit_account = arranged.remove(index);
                arranged.insert(0, hit_account);
                sticky_hit = true;
            }
        }
    }
    let rank_of = |account: &Value, table: &HashMap<String, i64>| -> bool {
        account_id(account)
            .and_then(|id| table.get(id))
            .map(|until| *until > 0)
            .unwrap_or(false)
    };
    arranged.sort_by_key(|account| rank_of(account, meta.sunk));
    arranged.sort_by_key(|account| rank_of(account, meta.resting));
    // 熔断的账号放在队尾（所有策略一致）：只有全场都打不开时才轮到它试一次
    arranged.sort_by_key(|account| {
        account_id(account)
            .map(|id| meta.open.contains(id))
            .unwrap_or(false)
    });

    // 每个位次「前面出现过的家是不是全是它自己家」—— 家内轮询（`RoundRobin`）
    // 的原因句要用：排在第 2 位的若是**同一家的下一个账号**（家 A = a1/a2、
    // 家 B = b1），前面并没有「优先级更高的家」，它是家内轮流的正常位次。
    // 此前那句一律写「等前面的轮完或失败才到它」，与排序事实不符。
    let prefix_is_same_family: Vec<bool> = {
        let mut seen: Vec<String> = Vec::new();
        let mut flags = Vec::with_capacity(arranged.len());
        for account in &arranged {
            let provider = provider_of(account).to_string();
            flags.push(seen.iter().all(|name| *name == provider));
            if !seen.iter().any(|name| *name == provider) {
                seen.push(provider);
            }
        }
        flags
    };

    let mut ordered_entries: Vec<PlanEntry> = arranged
        .into_iter()
        .enumerate()
        .map(|(index, account)| {
            let id = account_id(&account).unwrap_or("").to_string();
            let position = index + 1;
            let mut reason = if sticky_hit && Some(id.as_str()) == meta.sticky_account {
                // 「继续用它」只在它**真的**排在队首时才说（置顶之后还有三层
                // 稳定修饰，粘住的账号若正在垫底 / 休息 / 熔断，会被推回队尾）。
                if position == 1 {
                    "会话粘住：这个会话上一轮是它答的，本轮继续用它".to_string()
                } else {
                    format!("会话粘住，但它当前排在第 {position} 位（正在让位于下面的状态）")
                }
            } else {
                match meta.strategies.resolve(provider_of(&account)) {
                    RoutingStrategy::Priority => {
                        if position == 1 {
                            "队列第 1 位：优先级优先下它接走所有请求，直到不能答".to_string()
                        } else {
                            format!("队列第 {position} 位：前面的都可用时轮不到它")
                        }
                    }
                    RoutingStrategy::RoundRobin => {
                        if position == 1 {
                            "本轮轮到它：轮询下每条请求换下一位".to_string()
                        } else if prefix_is_same_family[index] {
                            format!("排在第 {position} 位：同一家内轮流，轮到它才上")
                        } else {
                            format!("排在第 {position} 位：等前面的轮完或失败才到它")
                        }
                    }
                    RoutingStrategy::GlobalRoundRobin => {
                        if position == 1 {
                            "本轮轮到它：全局轮询下整条队列依次轮流（跨提供商）".to_string()
                        } else {
                            format!("排在第 {position} 位：全局轮询每轮整体前移一位")
                        }
                    }
                    other => format!("按「{}」策略排在第 {position} 位", other.label()),
                }
            };
            if meta.sunk.contains_key(&id) {
                // 垫底现在有 30 分钟寿命（`route_state::SINK_TTL_MS`），
                // 不再是「轮一圈才回来」（那是上游原实现，垫底永不失效时的说法）。
                reason.push_str("；曾还有额度时被 429（垫底中，30 分钟后自动回到队列）");
            }
            if let Some(until) = meta.resting.get(&id) {
                reason.push_str(&format!("；转发失败休息至 {}", clock_text(*until, now)));
            }
            if meta.open.contains(id.as_str()) {
                reason.push_str("；熔断打开中（连续失败到阈值），到点放行试一次");
            }
            PlanEntry {
                name: account_name(&account, &id),
                provider: provider_of(&account).to_string(),
                account,
                id,
                state: "usable",
                reason,
                reset_at: 0,
            }
        })
        .collect();

    // 储备账号（`maxAccounts`，**逐家**）：排序完成后按 provider 分组，每家的
    // 前 N 个可用账号保持可用，其余标成 `reserve`。标记完成后**稳定分区**：
    // 所有 `usable` 在前、所有 `reserve` 在后，各自保持原有相对顺序 ——
    // 储备只在本家组内后置是不够的（`[p1 usable, p2 reserve, q1 usable]` 会让
    // 线性转发在 q1 之前用掉 p2），必须全局后置才能兑现「kept 全部失败后才用
    // 储备」。分区不改变策略序，只把 `reserve` 这一类整体挪到队尾。
    // 已进 `blocked` 的候选不在这张表里，因此不会被误标。
    {
        let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
        for (index, entry) in ordered_entries.iter().enumerate() {
            groups
                .entry(entry.provider.clone())
                .or_default()
                .push(index);
        }
        for (provider, indices) in groups {
            let Some(limit) = meta.max_accounts.get(&provider).copied() else {
                continue;
            };
            let flags = reserve_flags(indices.len(), limit);
            for (index, reserve) in indices.into_iter().zip(flags) {
                let entry = &mut ordered_entries[index];
                if reserve && entry.state == "usable" {
                    entry.state = "reserve";
                    entry.reason = "储备账号：前面的账号都不可用才使用".to_string();
                }
            }
        }
        // 稳定分区（`sort_by_key` 是稳定排序）：`false`（usable）在前，
        // `true`（reserve）在后，同类内部保持策略序。
        ordered_entries.sort_by_key(|entry| entry.state == "reserve");
    }

    // 并发 / 速率已满的账号收在队尾：前面的候选都发不出去时它接着上。
    queued.sort_by(|left, right| compare_by_priority(&left.0, &right.0));
    queued.sort_by_key(|(account, _)| rank_of(account, meta.sunk));
    queued.sort_by_key(|(account, _)| rank_of(account, meta.resting));
    for (account, state) in queued {
        let id = account_id(&account).unwrap_or("").to_string();
        let reason = if state == "rate-limit" {
            let used = meta
                .rpm_used
                .and_then(|map| map.get(&id).copied())
                .unwrap_or(0);
            let limit = max_rpm_of(&account);
            format!(
                "请求速率已满（近 1 分钟 {used}/{limit} 次），排队等待配额释放 —— 前面的候选都发不出去时它接着上"
            )
        } else {
            let busy = counts.get(&id).copied().unwrap_or(0);
            format!(
                "并发已满（{busy} 个在途已达上限），排队等一个槽位空出来 —— 前面的候选都发不出去时它接着上"
            )
        };
        ordered_entries.push(PlanEntry {
            name: account_name(&account, &id),
            provider: provider_of(&account).to_string(),
            account,
            id,
            state,
            reason,
            reset_at: 0,
        });
    }

    RoutePlan {
        ordered: ordered_entries,
        blocked,
        sticky_hit,
    }
}

/// 粘性 TTL（毫秒）：转发选路与队列端点共用的换算（StickyMode → 时长）。
pub fn sticky_ttl_ms(mode: StickyMode) -> i64 {
    mode.ttl_ms().unwrap_or(0)
}

#[cfg(test)]
mod plan_tests {
    //! `plan_route` 的统一选路用例：既证明**我的策略维度**（逐家 6 档）生效，
    //! 也证明**上游的四个维度**（粘性 / 退避 / 垫底 / 熔断）生效，且 `priority`
    //! 单一策略时与改造前的扁平优先级序逐字一致。

    use super::*;
    use crate::server::config::RoutingStrategySettings;
    use crate::server::core::routing::RoutingStrategy;
    use serde_json::json;
    use std::collections::{BTreeMap, HashSet};

    fn account(id: &str, provider: &str, priority: i64) -> Value {
        json!({
            "id": id,
            "provider": provider,
            "priority": priority,
            "addedAt": priority,
            "enabled": true,
            "hasCredentials": true,
        })
    }

    fn settings(
        default: RoutingStrategy,
        providers: &[(&str, RoutingStrategy)],
    ) -> RoutingStrategySettings {
        let mut table = BTreeMap::new();
        for (id, strategy) in providers {
            table.insert((*id).to_string(), *strategy);
        }
        RoutingStrategySettings {
            default,
            providers: table,
        }
    }

    fn ids(plan: &RoutePlan) -> Vec<String> {
        plan.ordered.iter().map(|entry| entry.id.clone()).collect()
    }

    #[allow(clippy::too_many_arguments)]
    fn plan(
        accounts: &[Value],
        settings: &RoutingStrategySettings,
        state: &RoutingState,
        advance: bool,
        sunk: &HashMap<String, i64>,
        resting: &HashMap<String, i64>,
        open: &HashSet<String>,
        sticky: Option<&str>,
    ) -> RoutePlan {
        let empty = HashMap::new();
        plan_for_model(
            accounts, settings, state, advance, sunk, resting, open, sticky, "m", &empty,
        )
    }

    /// 同上，但点名模型并带上模型级 rest 表（`model_resting` 的用例需要）。
    #[allow(clippy::too_many_arguments)]
    fn plan_for_model(
        accounts: &[Value],
        settings: &RoutingStrategySettings,
        state: &RoutingState,
        advance: bool,
        sunk: &HashMap<String, i64>,
        resting: &HashMap<String, i64>,
        open: &HashSet<String>,
        sticky: Option<&str>,
        model: &str,
        model_resting: &HashMap<(String, String), i64>,
    ) -> RoutePlan {
        let keys = CooldownKeys::new(model);
        let counts = HashMap::new();
        let balances = HashMap::new();
        let limiter = HashSet::new();
        // 账号级硬休息表在本 helper 里恒为空（要注入的用例自己建 `PlanMeta`，
        // 见 `account_rest_hard_blocks_every_model`）
        let account_resting = HashMap::new();
        let rpm_blocked = HashSet::new();
        let max_accounts = HashMap::new();
        let meta = PlanMeta {
            strategies: settings,
            state,
            balances: &balances,
            model,
            advance,
            sunk,
            resting,
            account_resting: &account_resting,
            model_resting,
            open,
            limiter_blocked: &limiter,
            sticky_account: sticky,
            sticky_beats_order: true,
            rpm_blocked: &rpm_blocked,
            max_accounts: &max_accounts,
            rpm_used: None,
        };
        plan_route(accounts, &keys, &counts, &[], 1_000, &meta)
    }

    #[test]
    fn priority_only_matches_flat_priority_order() {
        let accounts = vec![
            account("b", "p", 200),
            account("a", "p", 100),
            account("c", "q", 150),
        ];
        let settings = RoutingStrategySettings::default();
        let state = RoutingState::new();
        let empty_i = HashMap::new();
        let empty_s = HashSet::new();
        let result = plan(
            &accounts, &settings, &state, true, &empty_i, &empty_i, &empty_s, None,
        );
        // 与「全 priority 的扁平优先级序」逐字一致：100 < 150 < 200
        assert_eq!(ids(&result), vec!["a", "c", "b"]);
    }

    #[test]
    fn round_robin_rotates_within_top_group_only() {
        // 队首组是 p（优先级更小）；q 优先级更高，不会抢到请求
        let accounts = vec![
            account("p1", "p", 100),
            account("p2", "p", 101),
            account("q1", "q", 200),
        ];
        let settings = settings(RoutingStrategy::RoundRobin, &[]);
        let state = RoutingState::new();
        let empty_i = HashMap::new();
        let empty_s = HashSet::new();
        let first = plan(
            &accounts, &settings, &state, true, &empty_i, &empty_i, &empty_s, None,
        );
        let second = plan(
            &accounts, &settings, &state, true, &empty_i, &empty_i, &empty_s, None,
        );
        // 队首组 p 内轮询：p1 → p2；q1 始终垫底（跨家优先级序）
        assert_eq!(ids(&first), vec!["p1", "p2", "q1"]);
        assert_eq!(ids(&second), vec!["p2", "p1", "q1"]);
    }

    #[test]
    fn advance_false_does_not_rotate() {
        let accounts = vec![account("p1", "p", 100), account("p2", "p", 101)];
        let settings = settings(RoutingStrategy::RoundRobin, &[]);
        let state = RoutingState::new();
        let empty_i = HashMap::new();
        let empty_s = HashSet::new();
        // 预演（advance=false）不推进游标：两次都给优先级序
        let a = plan(
            &accounts, &settings, &state, false, &empty_i, &empty_i, &empty_s, None,
        );
        let b = plan(
            &accounts, &settings, &state, false, &empty_i, &empty_i, &empty_s, None,
        );
        assert_eq!(ids(&a), vec!["p1", "p2"]);
        assert_eq!(ids(&b), vec!["p1", "p2"]);
    }

    #[test]
    fn sink_demotes_sunk_account() {
        let accounts = vec![
            account("a", "p", 100),
            account("b", "p", 101),
            account("c", "p", 102),
        ];
        let settings = RoutingStrategySettings::default();
        let state = RoutingState::new();
        let empty_i = HashMap::new();
        let empty_s = HashSet::new();
        let mut sunk = HashMap::new();
        sunk.insert("a".to_string(), 1_i64);
        let result = plan(
            &accounts, &settings, &state, true, &sunk, &empty_i, &empty_s, None,
        );
        assert_eq!(ids(&result), vec!["b", "c", "a"]);
    }

    #[test]
    fn resting_demotes_resting_account() {
        let accounts = vec![
            account("a", "p", 100),
            account("b", "p", 101),
            account("c", "p", 102),
        ];
        let settings = RoutingStrategySettings::default();
        let state = RoutingState::new();
        let empty_i = HashMap::new();
        let empty_s = HashSet::new();
        let mut resting = HashMap::new();
        resting.insert("b".to_string(), 10_000_i64);
        let result = plan(
            &accounts, &settings, &state, true, &empty_i, &resting, &empty_s, None,
        );
        assert_eq!(ids(&result), vec!["a", "c", "b"]);
    }

    /// 模型级 rest：被 rest 的账号**只在该模型上**被跳过（`state = cooldown`），
    /// 换一个模型照常排在队首 —— 这就是「不误伤同账号其他模型」。
    #[test]
    fn model_rest_blocks_only_the_rested_model() {
        let accounts = vec![account("a", "p", 100), account("b", "p", 101)];
        let settings = RoutingStrategySettings::default();
        let state = RoutingState::new();
        let empty_i = HashMap::new();
        let empty_s = HashSet::new();
        let mut model_resting = HashMap::new();
        model_resting.insert(("a".to_string(), "model-1".to_string()), 10_000_i64);

        let rested = plan_for_model(
            &accounts,
            &settings,
            &state,
            true,
            &empty_i,
            &empty_i,
            &empty_s,
            None,
            "model-1",
            &model_resting,
        );
        // 被 rest 的模型：a 进 blocked（cooldown），只剩 b
        assert_eq!(ids(&rested), vec!["b"]);
        let blocked = rested
            .blocked
            .iter()
            .find(|entry| entry.id == "a")
            .expect("a 应被模型级 rest 跳过");
        assert_eq!(blocked.state, "cooldown");
        assert!(
            blocked.reason.contains("模型限流至"),
            "原因句应写明模型限流：{}",
            blocked.reason
        );

        // 同账号的另一个模型：a 仍是队首
        let sibling = plan_for_model(
            &accounts,
            &settings,
            &state,
            true,
            &empty_i,
            &empty_i,
            &empty_s,
            None,
            "model-2",
            &model_resting,
        );
        assert_eq!(ids(&sibling), vec!["a", "b"]);
    }

    /// 模型级 rest 的键是**上游真名**，不是客户端请求名。
    ///
    /// Task 1.3 在 `provider_loop` 收尾时按真名 `rest_mark`（那里的注释明确
    /// 冷却键是上游真名）；选路这边若用 `meta.model`（请求名）查，有模型映射时
    /// 就会「写在一个键、查另一个键」—— 静默漏命中、已限流的账号被反复选中。
    /// 这里直接注入 `CooldownKeys` 的解析缓存来模拟 `modelRules` 映射：
    /// 请求 `alias` 在 `p` 家实际发出 `target`。
    #[test]
    fn model_rest_uses_the_wire_model_key() {
        let accounts = vec![account("a", "p", 100), account("b", "p", 101)];
        let settings = RoutingStrategySettings::default();
        let state = RoutingState::new();
        let empty_i = HashMap::new();
        let empty_s = HashSet::new();
        let mut model_resting = HashMap::new();
        // 写入侧（Task 1.3）按真名记：("a", "target")
        model_resting.insert(("a".to_string(), "target".to_string()), 10_000_i64);
        // 请求名 alias 在 p 家解析为真名 target（缓存注入 = 映射已生效）
        let keys = CooldownKeys {
            requested: "alias",
            resolved: Mutex::new(HashMap::from([("p".to_string(), "target".to_string())])),
        };
        let counts = HashMap::new();
        let balances = HashMap::new();
        let limiter = HashSet::new();
        let rpm_blocked = HashSet::new();
        let max_accounts = HashMap::new();
        let meta = PlanMeta {
            strategies: &settings,
            state: &state,
            balances: &balances,
            model: "alias",
            advance: true,
            sunk: &empty_i,
            resting: &empty_i,
            account_resting: &empty_i,
            model_resting: &model_resting,
            open: &empty_s,
            limiter_blocked: &limiter,
            sticky_account: None,
            sticky_beats_order: true,
            rpm_blocked: &rpm_blocked,
            max_accounts: &max_accounts,
            rpm_used: None,
        };
        let result = plan_route(&accounts, &keys, &counts, &[], 1_000, &meta);
        // a 被真名键挡住；若按请求名查（旧实现）它会留在队首
        assert_eq!(ids(&result), vec!["b"]);
        let blocked = result
            .blocked
            .iter()
            .find(|entry| entry.id == "a")
            .expect("a 应被真名键的模型级 rest 跳过");
        assert_eq!(blocked.state, "cooldown");
        assert!(blocked.reason.contains("模型限流至"));
    }

    /// 账号级 rest（退避）仍然**跨模型**生效：同一条账号级事实不能因为模型
    /// 不同就放行 —— 那正是模型级 rest 要区分的另一半。
    #[test]
    fn account_level_rest_still_applies_to_every_model() {
        let accounts = vec![account("a", "p", 100), account("b", "p", 101)];
        let settings = RoutingStrategySettings::default();
        let state = RoutingState::new();
        let empty_i = HashMap::new();
        let empty_s = HashSet::new();
        let empty_m: HashMap<(String, String), i64> = HashMap::new();
        let mut resting = HashMap::new();
        resting.insert("a".to_string(), 10_000_i64);
        for model in ["model-1", "model-2"] {
            let result = plan_for_model(
                &accounts, &settings, &state, true, &empty_i, &resting, &empty_s, None, model,
                &empty_m,
            );
            assert_eq!(
                ids(&result),
                vec!["b", "a"],
                "账号级 rest 应对 {model} 同样生效"
            );
        }
    }

    /// 账号级**硬**休息（余额耗尽 / 需要验证）对**每个**模型都直接跳过 ——
    /// 不是「排到队尾」，而是根本不进可用清单。
    ///
    /// 与上面 `account_level_rest_still_applies_to_every_model`（软退避只垫底）
    /// 是两张表、两种处置：余额耗尽时换个模型再打仍然被拒，硬跳过才不白撞。
    #[test]
    fn account_rest_hard_blocks_every_model() {
        let accounts = vec![account("a", "p", 100), account("b", "p", 101)];
        let settings = RoutingStrategySettings::default();
        let state = RoutingState::new();
        let empty_i = HashMap::new();
        let empty_s = HashSet::new();
        let empty_m: HashMap<(String, String), i64> = HashMap::new();
        let mut account_resting = HashMap::new();
        account_resting.insert("a".to_string(), 10_000_i64);
        for model in ["model-1", "model-2"] {
            let keys = CooldownKeys::new(model);
            let counts = HashMap::new();
            let balances = HashMap::new();
            let limiter = HashSet::new();
            let rpm_blocked = HashSet::new();
            let max_accounts = HashMap::new();
            let meta = PlanMeta {
                strategies: &settings,
                state: &state,
                balances: &balances,
                model,
                advance: true,
                sunk: &empty_i,
                resting: &empty_i,
                account_resting: &account_resting,
                model_resting: &empty_m,
                open: &empty_s,
                limiter_blocked: &limiter,
                sticky_account: None,
                sticky_beats_order: true,
                rpm_blocked: &rpm_blocked,
                max_accounts: &max_accounts,
            rpm_used: None,
            };
            let result = plan_route(&accounts, &keys, &counts, &[], 1_000, &meta);
            assert_eq!(
                ids(&result),
                vec!["b"],
                "账号级硬休息应对 {model} 同样跳过 a"
            );
            let blocked = result
                .blocked
                .iter()
                .find(|entry| entry.id == "a")
                .expect("a 应被账号级硬休息跳过");
            assert_eq!(blocked.state, "cooldown");
            assert!(
                blocked.reason.contains("额度耗尽/需要验证"),
                "原因句应说明是额度/验证类硬休息：{}",
                blocked.reason
            );
        }
    }

    #[test]
    fn breaker_demotes_open_account() {
        let accounts = vec![
            account("a", "p", 100),
            account("b", "p", 101),
            account("c", "p", 102),
        ];
        let settings = RoutingStrategySettings::default();
        let state = RoutingState::new();
        let empty_i = HashMap::new();
        let mut open = HashSet::new();
        open.insert("a".to_string());
        let result = plan(
            &accounts, &settings, &state, true, &empty_i, &empty_i, &open, None,
        );
        assert_eq!(ids(&result), vec!["b", "c"]);
    }

    #[test]
    fn sticky_hit_is_promoted_over_priority_order() {
        let accounts = vec![account("a", "p", 100), account("b", "p", 101)];
        let settings = RoutingStrategySettings::default();
        let state = RoutingState::new();
        let empty_i = HashMap::new();
        let empty_s = HashSet::new();
        let result = plan(
            &accounts,
            &settings,
            &state,
            false,
            &empty_i,
            &empty_i,
            &empty_s,
            Some("b"),
        );
        assert_eq!(ids(&result), vec!["b", "a"]);
        assert!(result.sticky_hit);
    }

    #[test]
    fn per_provider_strategy_overrides_global_default() {
        // 全局 priority，但 p 家单独配 round-robin：p 组内轮询
        let accounts = vec![account("p1", "p", 100), account("p2", "p", 101)];
        let settings = settings(
            RoutingStrategy::Priority,
            &[("p", RoutingStrategy::RoundRobin)],
        );
        let state = RoutingState::new();
        let empty_i = HashMap::new();
        let empty_s = HashSet::new();
        let first = plan(
            &accounts, &settings, &state, true, &empty_i, &empty_i, &empty_s, None,
        );
        let second = plan(
            &accounts, &settings, &state, true, &empty_i, &empty_i, &empty_s, None,
        );
        assert_eq!(ids(&first), vec!["p1", "p2"]);
        assert_eq!(ids(&second), vec!["p2", "p1"]);
    }

    /// 只带 RPM / MaxAccounts 两张表的最小 helper（其余维度留空）。
    fn plan_with_limits(
        accounts: &[Value],
        settings: &RoutingStrategySettings,
        state: &RoutingState,
        rpm_blocked: &HashSet<String>,
        max_accounts: &HashMap<String, u64>,
    ) -> RoutePlan {
        let keys = CooldownKeys::new("m");
        let counts = HashMap::new();
        let balances = HashMap::new();
        let limiter = HashSet::new();
        let empty_i = HashMap::new();
        let empty_s = HashSet::new();
        let empty_m: HashMap<(String, String), i64> = HashMap::new();
        let meta = PlanMeta {
            strategies: settings,
            state,
            balances: &balances,
            model: "m",
            advance: false,
            sunk: &empty_i,
            resting: &empty_i,
            account_resting: &empty_i,
            model_resting: &empty_m,
            open: &empty_s,
            limiter_blocked: &limiter,
            sticky_account: None,
            sticky_beats_order: true,
            rpm_blocked,
            max_accounts,
            rpm_used: None,
        };
        plan_route(accounts, &keys, &counts, &[], 1_000, &meta)
    }

    /// `reserve_flags` 是「前 N 个可用、其余储备」的纯函数；0 = 不限。
    #[test]
    fn reserve_only_after_kept_fail() {
        assert_eq!(reserve_flags(3, 2), vec![false, false, true]);
        assert_eq!(reserve_flags(3, 0), vec![false, false, false]);
    }

    /// 达到 RPM 上限的账号直接进 `blocked`（state = `rpm`），不再参与排序。
    #[test]
    fn rpm_blocked_accounts_are_skipped() {
        let accounts = vec![account("a", "p", 100), account("b", "p", 101)];
        let settings = RoutingStrategySettings::default();
        let state = RoutingState::new();
        let mut rpm_blocked = HashSet::new();
        rpm_blocked.insert("a".to_string());
        let result = plan_with_limits(&accounts, &settings, &state, &rpm_blocked, &HashMap::new());
        assert_eq!(ids(&result), vec!["b"], "RPM 超限的账号不应留在队列里");
        let blocked = result
            .blocked
            .iter()
            .find(|entry| entry.id == "a")
            .expect("a 应因 RPM 超限被跳过");
        assert_eq!(blocked.state, "rpm");
        assert!(
            blocked.reason.contains("RPM"),
            "原因句应写明 RPM 超限：{}",
            blocked.reason
        );
    }

    /// `maxAccounts` 是**逐家**口径：p 家封顶 1、q 家封顶 2 时，两家的储备
    /// 标记互不影响（跨家队列里不能因为 p 的上限把 q 也算成储备）。
    #[test]
    fn max_accounts_is_per_provider() {
        let accounts = vec![
            account("p1", "p", 100),
            account("p2", "p", 101),
            account("p3", "p", 102),
            account("q1", "q", 200),
            account("q2", "q", 201),
        ];
        let settings = RoutingStrategySettings::default();
        let state = RoutingState::new();
        let mut max_accounts = HashMap::new();
        max_accounts.insert("p".to_string(), 1_u64);
        max_accounts.insert("q".to_string(), 2_u64);
        let result = plan_with_limits(&accounts, &settings, &state, &HashSet::new(), &max_accounts);
        // 储备全局后置：usable 保持策略序（p1、q1、q2），reserve 跟在末尾（p2、p3）
        assert_eq!(ids(&result), vec!["p1", "q1", "q2", "p2", "p3"]);
        assert_ne!(
            result.ordered.first().map(|entry| entry.state),
            Some("reserve"),
            "只要还有 usable，队首就不能是储备"
        );
        let state_of = |id: &str| {
            result
                .ordered
                .iter()
                .find(|entry| entry.id == id)
                .map(|entry| entry.state)
                .expect("账号应在队列里")
        };
        assert_eq!(state_of("p1"), "usable");
        assert_eq!(state_of("p2"), "reserve");
        assert_eq!(state_of("p3"), "reserve");
        assert_eq!(state_of("q1"), "usable");
        assert_eq!(state_of("q2"), "usable", "q 家上限 2，不应被 p 家影响");
        let reserve_reason = result
            .ordered
            .iter()
            .find(|entry| entry.id == "p2")
            .map(|entry| entry.reason.as_str())
            .unwrap_or_default();
        assert!(
            reserve_reason.contains("储备账号"),
            "储备位次的原因句应说明储备：{reserve_reason}"
        );
    }
}

#[cfg(test)]
mod limit_tests {
    use serde_json::json;

    use super::{max_accounts_by_provider, max_accounts_of, max_rpm_of, queue_limit_of};

    /// 新增的三个账号上限字段：缺键 = 0（不限 / 不排队），与 `maxConcurrent`
    /// 的向后兼容口径一致 —— 存量记录没有这些键，读侧不能报错也不能当成非零。
    #[test]
    fn new_limits_default_to_zero_and_are_clamped() {
        let account = json!({"id":"a","maxRpm": 20, "maxAccounts": 2});
        assert_eq!(max_rpm_of(&account), 20);
        assert_eq!(max_accounts_of(&account), 2);
        assert_eq!(queue_limit_of(&json!({"id":"a"})), 0);
        assert_eq!(queue_limit_of(&json!({"id":"a","queueLimit": 8})), 8);
    }

    /// 读侧也要封顶：手改记录 / 旧数据可以塞进任意数字，选路不能因此
    /// 无限排队或把 RPM 窗口撑爆。
    #[test]
    fn new_limits_are_capped_and_ignore_non_numbers() {
        let oversized = json!({"maxRpm": 100_001, "maxAccounts": 5_000, "queueLimit": 9_999});
        assert_eq!(max_rpm_of(&oversized), 100_000);
        assert_eq!(max_accounts_of(&oversized), 999);
        assert_eq!(queue_limit_of(&oversized), 1_000);

        let dirty = json!({"maxRpm": "20", "maxAccounts": -1, "queueLimit": 1.5});
        assert_eq!(max_rpm_of(&dirty), 0);
        assert_eq!(max_accounts_of(&dirty), 0);
        assert_eq!(queue_limit_of(&dirty), 0);
    }

    /// `maxAccounts` 是账号级字段，选路要的是逐家上限：同家取**最小非零**，
    /// 全 0 的家不进表（不限）。
    #[test]
    fn max_accounts_aggregates_per_provider_by_min_non_zero() {
        let accounts = vec![
            json!({"id": "p1", "provider": "p", "maxAccounts": 1}),
            json!({"id": "p2", "provider": "p", "maxAccounts": 3}),
            json!({"id": "p3", "provider": "p", "maxAccounts": 0}),
            json!({"id": "q1", "provider": "q"}),
            json!({"id": "q2", "provider": "q", "maxAccounts": 0}),
            json!({"id": "r1", "provider": "r", "maxAccounts": 0}),
            json!({"id": "r2", "provider": "r", "maxAccounts": 2}),
        ];
        let caps = max_accounts_by_provider(&accounts);
        assert_eq!(caps.get("p"), Some(&1), "p 家取最小非零 1");
        assert_eq!(caps.get("q"), None, "q 家全 0 = 不限，不进表");
        assert_eq!(caps.get("r"), Some(&2), "r 家忽略 0 后取 2");
    }

    /// 禁用 / 无凭证的账号不参与 `maxAccounts` 汇总。
    ///
    /// 它们永远进不了可用位次，却带着一个上限值：算进去会让一条从未上场的
    /// 旧记录把整家上限压小（3 个启用账号 + 1 条禁用记录填 1 ⇒ 只放行 1 个）。
    #[test]
    fn max_accounts_ignores_disabled_and_credential_less_accounts() {
        let accounts = vec![
            // 启用的三条：真正的上限来源
            json!({"id": "a1", "provider": "p", "enabled": true, "hasCredentials": true, "maxAccounts": 3}),
            json!({"id": "a2", "provider": "p", "enabled": true, "hasCredentials": true, "maxAccounts": 0}),
            json!({"id": "a3", "provider": "p", "maxAccounts": 0}),
            // 禁用：不该把上限压成 1
            json!({"id": "off", "provider": "p", "enabled": false, "hasCredentials": true, "maxAccounts": 1}),
            // 无凭证：同样不该参与
            json!({"id": "empty", "provider": "p", "enabled": true, "hasCredentials": false, "maxAccounts": 1}),
            // 另一家只剩禁用账号 ⇒ 不出现在表里（= 不限）
            json!({"id": "q1", "provider": "q", "enabled": false, "maxAccounts": 1}),
        ];
        let caps = max_accounts_by_provider(&accounts);
        assert_eq!(caps.get("p"), Some(&3), "禁用 / 无凭证记录不能压低上限");
        assert_eq!(caps.get("q"), None, "只剩禁用账号的家不该有上限");
    }
}
