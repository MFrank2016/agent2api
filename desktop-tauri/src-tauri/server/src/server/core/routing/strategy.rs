//! 账号选路策略 —— 「同一家内有多个可用账号时，按什么规则挑一个」。
//!
//! ── 与 [`super::pick_account_by_priority`] 的关系（本模块最要紧的一条）──
//! 改造前选路是**唯一确定**的：过滤出可用账号，按 `(优先级, 加入时间)` 排序取
//! 首位。本模块在这条规则之上加了一层**可配置的策略**，让一家内的请求能摊到
//! 多个账号上（轮询 / 最少连接 / 加权……）。但它**不改变默认行为**：
//!   - 全局默认策略是 [`RoutingStrategy::Priority`]；
//!   - 当候选里**每一家**解析出来的策略都是 `priority` 时，挑选走
//!     [`super::pick_account_by_priority`] 的**同一条扁平路径**（见
//!     [`pick_account`] 里的兼容性分支）—— 结果与改造前逐字相同。
//! 兼容性是**结构性**的：两条路径共用 [`super::usable_candidates`] 这一份过滤，
//! 不是靠两份代码碰巧写得一样。
//!
//! ── 跨家顺序为什么保持「全局优先级」─────────────────────────
//! 账号排在**全局一条队列**里（四家混排，见 `super` 模块头）。策略只作用于
//! **一家之内**：先按各家「最优先的那个账号」的全局优先级排出**组**的顺序
//! （与改造前「谁优先级小谁先用」完全一致），再在**队首那一组**里按该家的策略
//! 挑一个。于是「workbuddy 的请求不会借到 raccoon 的账号」这条仍然成立，
//! 而「先试哪一家」也没有因为引入策略而改变。
//!
//! **唯一例外**是 `global-round-robin`（全局轮询）：它是**池级**策略，轮转的
//! 边界是整条候选队列（跨家）—— 见 [`order_candidates`] 与枚举里那一档的说明。
//!
//! ── 运行时状态（[`RoutingState`]）───────────────────────────
//! 五种策略需要**跨请求记忆**（进程内、重启即清零）：
//!   - 轮询（家内）：`(provider, 请求名) → 游标`；
//!   - 全局轮询：`请求名 → 游标`（整条候选队列一条环，跨家）；
//!   - 最近最少使用：`账号 id → 上次被选中的时刻`；
//!   - 平滑加权轮询（SWRR）：`账号 id → 当前权重`；
//!   - drain（用完为止）：`pool → 游标`（家内一条环，**不按模型分** ——
//!     见 [`RoutingState::next_drain`]）。
//! 全挂在一个 `Arc<Mutex<..>>` 上（与 `upstream::connections` 同一形态），
//! 由 `UpstreamService` 持有、`service.routing()` 取用。挑选本身是**同步**的
//! （不跨 `.await` 持锁）：进入时拿锁、算完即放。
//!
//! ── 权重与「无读数」账号（不给它们断粮）──────────────────────
//! 余额加权读 `usage_records::balance_facts()` 的内存事实表（零 IO）。**没有
//! 已知余额**的账号（从未查过 / unlimited / 形状不认）拿一个**基线权重**
//! （已知余额的中位数，一个都没有时取 1.0）—— 否则它们会被永久饿死。
//! 权重恒为正；全为 0 时退化成等权（各 1.0）。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::Value;

use crate::server::config::RoutingStrategySettings;
use crate::server::core::account_store::priority::by_priority_order;

use super::{
    compare_by_priority, priority_key, provider_of, registry, seat::Seat, usable_candidates,
    CooldownKeys,
};
// `account_id` 只被 `#[cfg(test)]` 的对照实现（`order_group` / 两份 `Value` 形态
// 权重表）用到，生产路径读的是 `Seat.id` —— 非测试构建里导入它就是未使用导入。
#[cfg(test)]
use super::account_id;

/// 一家的账号挑选规则（配置值就是字符串，见 `config::KEY_ROUTING_STRATEGY`）。
///
/// `as_str()` 是配置与接口响应里的字符串形态，也是前端下拉的取值 ——
/// 三处只有一套名字（与 `core::prompt::PromptMode` 同一手法）。
///
/// ── 与上游 / Task 3.3 策略名的对照 ─────────────────────────
/// 上游 `RouteStrategy` 的三档在本仓按能力拆进下面七档：
///   - `Order`    → `Priority`（`priority`，默认，逐字一致）
///   - `Rotate`   → `GlobalRoundRobin`（`global-round-robin`；Task 别名 `round_robin`，整表轮转）
///   - `Provider` → `RoundRobin`（`round-robin`；Task 别名 `provider`，家内轮询）
///   - `Lru`      → `LeastRecentlyUsed`（`least-recently-used` / 别名 `lru`）
/// 其余 `LeastConnections` / `BalanceWeighted` / `PriorityWeighted` 为本仓扩展，
/// Task 别名分别是 `least_connections` / `balance_weighted` / `priority_weighted`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RoutingStrategy {
    /// 优先级优先（**默认**）：`(优先级, 加入时间)` 取首位 —— 与改造前逐字相同
    #[default]
    Priority,
    /// 最少连接：在途请求数最少者优先，并列按优先级
    LeastConnections,
    /// 轮询（家内轮询）：在同一家的可用账号之间依次轮流
    RoundRobin,
    /// 全局轮询：整条候选队列（跨提供商）依次轮流 —— 上游 `rotate` 的等价物
    GlobalRoundRobin,
    /// 最近最少使用：上次被选中最早者优先，并列按优先级
    LeastRecentlyUsed,
    /// 余额加权：平滑加权轮询，权重 = 账号剩余余额
    ///
    /// **fork extension（R19）**：上游已移除 `balance-weighted`，本仓保留为
    /// 本地扩展；删除它会改变已有配置的选路结果，故只标记不删。
    BalanceWeighted,
    /// 优先级加权：平滑加权轮询，权重 = 优先级数字的单调递减函数（同级等权）
    PriorityWeighted,
}

impl RoutingStrategy {
    /// 全部合法值（界面下拉与 400 文案共用一份，避免两处各写一遍）
    pub const ALL: [RoutingStrategy; 7] = [
        RoutingStrategy::Priority,
        RoutingStrategy::LeastConnections,
        RoutingStrategy::RoundRobin,
        RoutingStrategy::GlobalRoundRobin,
        RoutingStrategy::LeastRecentlyUsed,
        RoutingStrategy::BalanceWeighted,
        RoutingStrategy::PriorityWeighted,
    ];

    /// 配置值与接口响应里的字符串形态
    pub fn as_str(self) -> &'static str {
        match self {
            RoutingStrategy::Priority => "priority",
            RoutingStrategy::LeastConnections => "least-connections",
            RoutingStrategy::RoundRobin => "round-robin",
            RoutingStrategy::GlobalRoundRobin => "global-round-robin",
            RoutingStrategy::LeastRecentlyUsed => "least-recently-used",
            RoutingStrategy::BalanceWeighted => "balance-weighted",
            RoutingStrategy::PriorityWeighted => "priority-weighted",
        }
    }

    /// 解析配置值：大小写不敏感 + 去首尾空白（与 `PromptMode::parse` 同一口径）。
    /// 认不出（含空串）给 `None`，由调用方决定是回落 `priority` 还是报 400。
    pub fn parse(text: &str) -> Option<Self> {
        // 大小写不敏感 + 去首尾空白；Task 3.3 的 canonical id 用 `_`，
        // 旧 id 用 `-`，两套都要认。
        let trimmed = text.trim().to_ascii_lowercase();
        match trimmed.as_str() {
            // Task 3.3 canonical 别名（`round_robin` 是**整表**轮转）。
            "round_robin" => Some(Self::GlobalRoundRobin),
            "provider" => Some(Self::RoundRobin),
            "lru" => Some(Self::LeastRecentlyUsed),
            // 上游旧字符串（`order` / `rotate` / `usage`）继续可用。
            "order" => Some(Self::Priority),
            "rotate" => Some(Self::GlobalRoundRobin),
            "usage" => Some(Self::BalanceWeighted),
            _ => {
                // `least_connections` 等 snake_case 别名按 `-` 归一后走 ALL。
                let normalized = trimmed.replace('_', "-");
                Self::ALL
                    .into_iter()
                    .find(|strategy| strategy.as_str() == normalized)
            }
        }
    }

    /// 读侧口径的配置值 → 策略：在 [`Self::parse`] 之上兼容上游 v3.0.2 的旧字符串
    /// 形态（`order` / `rotate` / `provider` / `usage`），认不出（含空串）回落
    /// [`Self::Priority`]。
    ///
    /// ── 迁移表（上游 → 本仓，2026-10 统一）─────────────────────
    ///   - `order`    → `priority`（严格优先级）
    ///   - `rotate`   → `global-round-robin`（**整条队列**轮转，上游的「负载均衡」）
    ///   - `provider` → `round-robin`（**家内**轮询）
    ///   - `usage`    → `balance-weighted`（余额加权）
    ///   - 认不出     → `priority`
    /// `rotate` 与 `provider` 是**两个不同**的轮询边界（整表 vs 家内），必须分开
    /// 映射 —— 早先把两者都归到 `round-robin`，等于把上游的全局轮转降级成了家内轮转。
    ///
    /// 与 `parse` 分开：写侧（`api::routing_strategy` 的 400 校验）只认新名字；
    /// 读侧则要把旧配置无痛迁进来 —— 旧名字在这里有确定语义，不该报错也不该丢。
    pub fn from_config(text: &str) -> Self {
        match text.trim().to_ascii_lowercase().as_str() {
            "order" => Self::Priority,
            "rotate" => Self::GlobalRoundRobin,
            "provider" => Self::RoundRobin,
            "usage" => Self::BalanceWeighted,
            _ => Self::parse(text).unwrap_or_default(),
        }
    }

    /// 界面与日志用的中文短名
    pub fn label(self) -> &'static str {
        match self {
            RoutingStrategy::Priority => "优先级优先",
            RoutingStrategy::LeastConnections => "最少连接",
            RoutingStrategy::RoundRobin => "轮询",
            RoutingStrategy::GlobalRoundRobin => "全局轮询",
            RoutingStrategy::LeastRecentlyUsed => "最近最少使用",
            RoutingStrategy::BalanceWeighted => "余额加权",
            RoutingStrategy::PriorityWeighted => "优先级加权",
        }
    }

    /// 界面里显示在控件下方的说明（可空）
    pub fn hint(self) -> &'static str {
        match self {
            RoutingStrategy::Priority => "按账号页的全局优先级从小到大取第一个可用的（默认，行为与改造前完全一致）",
            RoutingStrategy::LeastConnections => "优先挑当前在途请求数最少的账号，把并发摊平",
            RoutingStrategy::RoundRobin => "在同一家的可用账号之间依次轮流（家内轮询），均衡且可预期",
            RoutingStrategy::GlobalRoundRobin => "整条候选队列（跨提供商）依次轮流：每条请求换下一位，适合把手里所有号都摊开用（上游「负载均衡 / rotate」的等价物）",
            RoutingStrategy::LeastRecentlyUsed => "优先挑最久没有被选中的账号",
            RoutingStrategy::BalanceWeighted => "按账号余额加权轮询：余额越多分到的请求越多（平滑加权轮询）",
            RoutingStrategy::PriorityWeighted => "按优先级加权轮询：优先级数字越小权重越高（同级等权）",
        }
    }
}

/// 选路策略的**运行时状态**（进程内、重启即清零）。
///
/// `Clone` 是浅拷贝（内部 `Arc`）：`ServerState` 的 handler 克隆后拿到的仍是
/// 同一份状态（与 `Connections` 同一形态）。四张表各自的键见模块头。
#[derive(Clone)]
pub struct RoutingState {
    inner: Arc<Mutex<RoutingInner>>,
}

#[derive(Default)]
struct RoutingInner {
    /// `(provider, 请求名) → 轮询游标`（下一次从哪个下标开始）
    rr_cursor: HashMap<(String, String), usize>,
    /// `请求名 → 全局轮询游标`（整条候选队列一条环，跨家；见 `next_global_round_robin`）
    global_rr_cursor: HashMap<String, usize>,
    /// `pool → drain 游标`（家内一条环，**不按模型分**；见 `next_drain`）
    drain_cursor: HashMap<String, usize>,
    /// `账号 id → 上次被选中的毫秒时刻`
    last_selected: HashMap<String, i64>,
    /// `账号 id → 平滑加权轮询的当前权重`
    current_weight: HashMap<String, f64>,
}

impl RoutingState {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(RoutingInner::default())),
        }
    }

    /// 取状态表锁；锁中毒不致命（与 `upstream::connections` 同一策略）
    fn lock(&self) -> MutexGuard<'_, RoutingInner> {
        match self.inner.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// 轮询游标前进一格：返回本次应取的**组内下标**（`0..len`）。
    ///
    /// 游标按 `(provider, 请求名)` 记忆 —— 同一家的同一模型请求依次轮流，
    /// 不同模型互不干扰。`len == 0` 是防御（调用点不会用空组），返回 0。
    pub fn next_round_robin(&self, provider: &str, model: &str, len: usize) -> usize {
        if len == 0 {
            return 0;
        }
        let mut inner = self.lock();
        let cursor = inner
            .rr_cursor
            .entry((provider.to_string(), model.to_string()))
            .or_insert(0);
        let index = *cursor % len;
        *cursor = cursor.wrapping_add(1);
        index
    }

    /// 全局轮询游标前进一格：返回本次应取的**整表下标**（`0..len`）。
    ///
    /// 游标按**请求名**记忆（键里没有 provider）—— 全局轮询跨家轮转，整条候选
    /// 队列共用一条环，与家内轮询的 `(provider, 请求名)` 二维键刻意分开。
    /// `len == 0` 是防御（调用点不会用空表），返回 0。
    pub fn next_global_round_robin(&self, model: &str, len: usize) -> usize {
        if len == 0 {
            return 0;
        }
        let mut inner = self.lock();
        let cursor = inner.global_rr_cursor.entry(model.to_string()).or_insert(0);
        let index = *cursor % len;
        *cursor = cursor.wrapping_add(1);
        index
    }

    /// `drain`（用完为止）游标前进一格：返回本次应取的**组内下标**（`0..len`）。
    ///
    /// 与 [`Self::next_round_robin`] 的区别只在键：轮询按 `(provider, 请求名)`
    /// 分，drain 按**池**（provider）一条环 —— 这一档的语义是「把一家的座位
    /// 按优先级逐个用完再回头」，不随请求的模型名分叉。`len == 0` 是防御
    /// （调用点不会用空组），返回 0。
    pub fn next_drain(&self, pool: &str, len: usize) -> usize {
        if len == 0 {
            return 0;
        }
        let mut inner = self.lock();
        let cursor = inner.drain_cursor.entry(pool.to_string()).or_insert(0);
        let index = *cursor % len;
        *cursor = cursor.wrapping_add(1);
        index
    }

    /// 该账号上次被选中的时刻（从未选中 = `None`）
    pub fn last_selected(&self, id: &str) -> Option<i64> {
        self.lock().last_selected.get(id).copied()
    }

    /// 记下「这个账号这次被选中了」（空 id 是「没有账号」，不记）
    pub fn mark_selected(&self, id: &str, now: i64) {
        if id.is_empty() {
            return;
        }
        self.lock().last_selected.insert(id.to_string(), now);
    }

    /// 平滑加权轮询（Nginx 同款 SWRR）：`ids` 与 `weights` 一一对应，返回本次
    /// 应取的**下标**。当前权重跨调用累积，于是选出的序列在长程上按权重成比例。
    ///
    /// 并列时取**先见者**（调用方已把组按优先级排好，于是并列回落到优先级序）。
    /// `ids` 为空返回 0（防御）。
    pub fn smooth_pick(&self, ids: &[String], weights: &[f64]) -> usize {
        if ids.is_empty() {
            return 0;
        }
        let mut inner = self.lock();
        let mut total = 0.0_f64;
        let mut best_index = 0usize;
        let mut best_weight = f64::NEG_INFINITY;
        for (index, (id, weight)) in ids.iter().zip(weights.iter()).enumerate() {
            let current = inner.current_weight.entry(id.clone()).or_insert(0.0);
            *current += *weight;
            total += *weight;
            if *current > best_weight {
                best_weight = *current;
                best_index = index;
            }
        }
        // 选中者减去总权重：这一步是 SWRR「长程成比例」的来源
        if let Some(id) = ids.get(best_index) {
            if let Some(current) = inner.current_weight.get_mut(id) {
                *current -= total;
            }
        }
        best_index
    }
}

impl Default for RoutingState {
    fn default() -> Self {
        Self::new()
    }
}

/// 按策略把一组**座位**排成先后，返回座位下标的排列。
///
/// 这是 [`order_group`] 的「座位形态」：两者语义逐条相同 ——
///   - 入参不必先排序：内部先按 `(优先级, 加入时间)` 排出**基础序**（与
///     [`super::compare_by_priority`] 同口径），所有策略都在这条基础序上施加；
///   - `priority` 原样返回基础序；
///   - `least-connections` 按在途数升序，并列回落到基础序；
///   - 家内轮询 / LRU / 加权轮询在 `ctx.advance == false`（预演）时不写状态：
///     轮询与加权轮询退化为基础序，LRU 仍按「上次选中时刻」排（只读）；
///   - 座位数 ≤ 1 时原样返回，且**不推进任何游标**（与 `order_group` 一致：
///     只有一个号的家不该被一条请求消耗掉一次轮询位）。
///
/// `global-round-robin` 的轮转**不在这一层**做：它是**池级**策略，轮转边界是
/// 整条候选队列（跨家），由 [`order_candidates`] 在拼完所有组之后统一
/// `rotate_left`（见那里的第 4 条）。组内因此退化为 `priority` 序 ——
/// 在这里再转一次会变成「整表转一次 + 组内又转一次」，与上游 `rotate` 不等价。
pub fn order_seats(
    strategy: RoutingStrategy,
    ctx: &super::registry::StrategyCtx<'_>,
    pool: &str,
    seats: &[super::seat::Seat],
) -> Vec<usize> {
    let len = seats.len();
    if len <= 1 {
        // 空表 / 单座位：不碰运行时状态（单账号的家不该消耗轮询游标）。
        return (0..len).collect();
    }
    // 基础序 = `(优先级, 加入时间)` 升序（稳定排序，并列保持入参序）。
    let mut order: Vec<usize> = (0..len).collect();
    order.sort_by_key(|index| (seats[*index].priority, seats[*index].added_at));
    match strategy {
        // 基础序即答案
        RoutingStrategy::Priority => order,
        // 整表轮转在 `order_candidates` 层做（见函数文档），组内退化为优先级序。
        RoutingStrategy::GlobalRoundRobin => order,
        RoutingStrategy::LeastConnections => {
            // 在途数升序；并列按 `(优先级, 加入时间)`（显式写出来，不依赖基础序）
            order.sort_by_key(|index| {
                let seat = &seats[*index];
                (seat.in_flight, seat.priority, seat.added_at)
            });
            order
        }
        RoutingStrategy::RoundRobin => {
            if !ctx.advance {
                return order;
            }
            let start = ctx.state.next_round_robin(pool, ctx.model, len);
            order.rotate_left(start % len);
            order
        }
        RoutingStrategy::LeastRecentlyUsed => {
            // 只读 `last_selected`：预演（`advance == false`）也按真实 LRU 排，
            // 只是不记「这次选中了它」—— 写侧才是状态。
            order.sort_by_key(|index| {
                let seat = &seats[*index];
                (
                    ctx.state.last_selected(&seat.id).unwrap_or(i64::MIN),
                    seat.priority,
                    seat.added_at,
                )
            });
            if ctx.advance {
                if let Some(first) = order.first() {
                    ctx.state.mark_selected(&seats[*first].id, ctx.now);
                }
            }
            order
        }
        RoutingStrategy::BalanceWeighted | RoutingStrategy::PriorityWeighted => {
            if !ctx.advance {
                return order;
            }
            let (ids, weights) = match strategy {
                RoutingStrategy::BalanceWeighted => balance_weights_of_seats(seats, &order),
                _ => priority_weights_of_seats(seats, &order),
            };
            let picked = ctx.state.smooth_pick(&ids, &weights);
            if picked == 0 {
                return order;
            }
            // 选中者提到队首，其余保持基础序（与 `order_group` 的 SWRR 分支同形）
            let chosen = order.remove(picked);
            order.insert(0, chosen);
            order
        }
    }
}

/// 带**策略**的账号挑选：过滤 → 分组 → 组内按该家策略挑一个。
///
/// 它是 [`order_candidates`] 的「只取首位」形态 —— 两条路共用同一份排序，
/// 「界面画的顺序」与「转发实际选的」因此不可能分叉。
///
/// `state` 是跨请求的运行时状态（轮询游标 / LRU 时刻 / SWRR 权重）；
/// `balances` 是「账号 id → 已知剩余余额」（未知的账号不在表里，用基线权重）。
///
/// `keys` 里的**请求名**是轮询游标的第二维（[`CooldownKeys::requested`]）。
pub fn pick_account(
    accounts: &[Value],
    keys: &CooldownKeys<'_>,
    counts: &HashMap<String, usize>,
    exclude_ids: &[String],
    now: i64,
    settings: &RoutingStrategySettings,
    state: &RoutingState,
    balances: &HashMap<String, f64>,
) -> Option<Value> {
    let candidates = usable_candidates(accounts, keys, counts, exclude_ids, now);
    if candidates.is_empty() {
        return None;
    }
    order_candidates(
        &candidates,
        keys.requested(),
        counts,
        now,
        settings,
        state,
        balances,
        true,
    )
    .into_iter()
    .next()
}

/// 按策略排出**完整的候选顺序**（跨家分组序 + 组内策略序）。
///
/// ── 算法（与任务约定逐条对应）───────────────────────────────
///   1. 候选按 provider 分组，组间按「组内最优先账号」的全局优先级排序
///      —— 保持改造前的跨家顺序；
///   2. 组内按优先级排好，再按该家策略（配置默认 + 逐家覆盖）排成组内顺序；
///   3. 组序拼接即为完整顺序；
///   4. **全局轮询**（`global-round-robin`）：只要有任一家的有效策略是它，
///      就把整条顺序当成一条环**跨家轮转**（`advance` 为真时消耗一次全局游标）
///      —— 上游 `rotate` 的等价物；组内退化为优先级序（轮转在整表层做）；
///   5. 兼容性守卫：候选里**每一家**的策略都是 `priority` 时，直接返回
///      「全局扁平优先级序」—— 与改造前 [`super::pick_account_by_priority`] 的
///      排序（以及上游 `order` 策略）逐字相同。
///
/// `advance` = 是否推进**有状态的策略**（轮询游标 / 全局游标 / LRU 时刻 / SWRR 权重）：
///   - 真：转发选路的「本请求第一次选路」（消耗一次轮询 / 记一次 LRU / 转一次
///     加权轮询）；
///   - 假：预演（队列面板只画不消耗、429 顺延沿用起点）—— 有状态策略退化成
///     组内优先级序，不写任何运行时状态。
///
/// 跨家顺序用全局优先级、策略默认只在**一家之内**生效：workbuddy 的请求不会借到
/// raccoon 的账号，而「先试哪一家」也没有因为引入策略而改变。**唯一例外**是
/// `global-round-robin` —— 它是**池级**策略，轮转的边界是整条队列（跨家），见上面第 4 条。
#[allow(clippy::too_many_arguments)]
pub fn order_candidates(
    candidates: &[Value],
    model: &str,
    counts: &HashMap<String, usize>,
    now: i64,
    settings: &RoutingStrategySettings,
    state: &RoutingState,
    balances: &HashMap<String, f64>,
    advance: bool,
) -> Vec<Value> {
    if candidates.is_empty() {
        return Vec::new();
    }
    // ── 兼容性守卫：全 priority → 与改造前逐字一致的扁平优先级序 ──────
    let all_priority = candidates
        .iter()
        .all(|account| settings.resolve(provider_of(account)) == RoutingStrategy::Priority);
    if all_priority {
        let mut sorted = candidates.to_vec();
        sorted.sort_by(compare_by_priority);
        return sorted;
    }

    let mut groups = group_by_provider(candidates.to_vec());
    // 组间按「组内最优先账号」的全局优先级排 —— 队首组就是改造前会先用的那一家
    groups.sort_by(|left, right| {
        by_priority_order(best_priority_key(&left.1), best_priority_key(&right.1))
    });
    // ── 全局轮询：整条候选队列（跨家）整体轮转 ──────────────────────
    // 只要有**任一家的有效策略**是 `global-round-robin`，就把整表当成一条环
    // 轮转（上游 `rotate` 的语义），而不是只在组内轮转。它是**池级**策略：
    //   · 作为全局 `default`：所有未覆盖的家都用它 —— 整条队列跨家轮流；
    //   · 作为逐家覆盖：那一家「要求整表轮转」，于是整表照样轮转（该家的账号也
    //     参与其中）—— 覆盖表达的是「这一家要参与全局轮转」，轮转的边界仍是整条
    //     队列（跨家），不会退回成「只在家内轮」。
    // 组内一律退化为优先级序（轮转在下面统一做），其余有状态策略仍只在队首组推进。
    let whole_rotate = advance
        && groups
            .iter()
            .any(|(provider, _)| settings.resolve(provider) == RoutingStrategy::GlobalRoundRobin);
    let mut ordered: Vec<Value> = Vec::with_capacity(candidates.len());
    for (index, (provider, group)) in groups.into_iter().enumerate() {
        // 组内座位：只装**排序**要读的事实（优先级 / 加入时间 / 在途 / 余额），
        // 其余判定事实由过滤阶段负责（见 [`Seat::for_ordering`] 的说明）。
        let seats: Vec<Seat> = group
            .iter()
            .map(|account| Seat::for_ordering(account, &provider, counts, balances))
            .collect();
        let strategy = settings.resolve(&provider);
        // `global-round-robin` 的轮转发生在**整表**层面（见上），组内退化成优先级序；
        // 其余有状态策略（游标 / LRU / SWRR）只在**队首组**推进：后面的组只是兜底顺序，
        // 不该消耗它们的运行时状态 —— 否则一条请求会把没用到的那家的轮询游标也推一格。
        let group_strategy = if strategy == RoutingStrategy::GlobalRoundRobin {
            RoutingStrategy::Priority
        } else {
            strategy
        };
        let ctx = super::registry::StrategyCtx {
            state,
            model,
            now,
            advance: advance && index == 0,
        };
        // 排序逻辑只有一份：按策略 id 从注册表取实现，它内部委托给
        // [`order_seats`]（与旧 `order_group` 逐字同语义，见 golden test）。
        let order = registry::lookup(group_strategy.as_str()).order(&ctx, &provider, &seats);
        ordered.extend(order.into_iter().map(|index| seats[index].account.clone()));
    }
    if whole_rotate && !ordered.is_empty() {
        let len = ordered.len();
        let start = state.next_global_round_robin(model, len);
        ordered.rotate_left(start % len);
    }
    ordered
}

/// 组内排序：按该家策略把一组（已按优先级排好）账号排成先后。
///
/// **只给测试用**：生产路径已经改走注册表（`registry::lookup(..).order(..)` →
/// [`order_seats`]）。保留这份 `Value` 形态是为了当 golden test 的**对照实现**
/// （Task 4.3 的等价性断言），两条路径一旦分叉就会在测试里报出来。
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn order_group(
    group: Vec<Value>,
    strategy: RoutingStrategy,
    provider: &str,
    model: &str,
    counts: &HashMap<String, usize>,
    state: &RoutingState,
    balances: &HashMap<String, f64>,
    now: i64,
    advance: bool,
) -> Vec<Value> {
    let len = group.len();
    if len <= 1 {
        return group;
    }
    match strategy {
        // 组已按优先级排好，原样即答案
        RoutingStrategy::Priority => group,
        // `global-round-robin` 的轮转在**整表**层做（见 `order_candidates`），组内
        // 走优先级序 —— 这个分支只在被直接调用时兜底，正常路径不会到这里。
        RoutingStrategy::GlobalRoundRobin => group,
        RoutingStrategy::LeastConnections => {
            let mut group = group;
            group.sort_by_key(|account| {
                account_id(account)
                    .and_then(|id| counts.get(id))
                    .copied()
                    .unwrap_or(0)
            });
            group
        }
        RoutingStrategy::RoundRobin => {
            if !advance {
                return group;
            }
            let start = state.next_round_robin(provider, model, len);
            let mut rotated = group;
            rotated.rotate_left(start % len);
            rotated
        }
        RoutingStrategy::LeastRecentlyUsed => {
            let mut group = group;
            group.sort_by_key(|account| {
                account_id(account)
                    .and_then(|id| state.last_selected(id))
                    .unwrap_or(i64::MIN)
            });
            if advance {
                if let Some(id) = group.first().and_then(|account| account_id(account)) {
                    state.mark_selected(id, now);
                }
            }
            group
        }
        RoutingStrategy::BalanceWeighted | RoutingStrategy::PriorityWeighted => {
            if !advance {
                return group;
            }
            let (ids, weights) = match strategy {
                RoutingStrategy::BalanceWeighted => balance_weights(&group, balances),
                _ => priority_weights(&group),
            };
            let index = state.smooth_pick(&ids, &weights);
            if index == 0 {
                return group;
            }
            let mut group = group;
            let picked = group.remove(index);
            let mut ordered = Vec::with_capacity(len);
            ordered.push(picked);
            ordered.extend(group);
            ordered
        }
    }
}

/// 按 provider 分组，**保持候选第一次出现的组序**（后续再按优先级排组）。
fn group_by_provider(candidates: Vec<Value>) -> Vec<(String, Vec<Value>)> {
    let mut groups: Vec<(String, Vec<Value>)> = Vec::new();
    for account in candidates {
        let provider = provider_of(&account).to_string();
        match groups.iter_mut().find(|(id, _)| *id == provider) {
            Some(existing) => existing.1.push(account),
            None => groups.push((provider, vec![account])),
        }
    }
    groups
}

/// 一组账号里「最优先」那个的排序键（组间排序用）
fn best_priority_key(accounts: &[Value]) -> (i64, i64) {
    accounts
        .iter()
        .map(priority_key)
        .min_by(|left, right| by_priority_order(*left, *right))
        .unwrap_or((
            crate::server::core::account_store::priority::DEFAULT_PRIORITY,
            0,
        ))
}

/// 余额加权的权重表：`ids` 与 `weights` 一一对应（顺序 = 组内优先级序）。
///
/// 未知余额的账号取**基线**（组内已知余额的中位数，一个都没有时 1.0）。
/// 权重收成非负；全为 0 时退化成等权（各 1.0），保证组内没有账号被饿死。
///
/// `Value` 形态只剩测试用（生产走座位形态，见 [`balance_weights_of_seats`]）。
#[cfg(test)]
fn balance_weights(group: &[Value], balances: &HashMap<String, f64>) -> (Vec<String>, Vec<f64>) {
    let entries: Vec<(String, Option<f64>)> = group
        .iter()
        .map(|account| {
            let id = account_id(account).unwrap_or_default().to_string();
            let balance = balances.get(&id).copied();
            (id, balance)
        })
        .collect();
    balance_weight_table(&entries)
}

/// 余额加权的权重内核：`entries` 是 `(账号 id, 已知余额)`，顺序即输入顺序。
///
/// `Value` 形态（[`balance_weights`]）与座位形态（[`balance_weights_of_seats`]）
/// 共用这一份计算 —— 两条路径的权重口径不可能分叉。
fn balance_weight_table(entries: &[(String, Option<f64>)]) -> (Vec<String>, Vec<f64>) {
    let ids: Vec<String> = entries.iter().map(|(id, _)| id.clone()).collect();
    let mut known: Vec<f64> = entries
        .iter()
        .filter_map(|(_, balance)| *balance)
        .filter(|value| value.is_finite() && *value > 0.0)
        .collect();
    let baseline = median(&mut known).unwrap_or(1.0);
    let mut weights: Vec<f64> = entries
        .iter()
        .map(|(_, balance)| {
            let raw = balance.unwrap_or(baseline);
            if raw.is_finite() && raw > 0.0 {
                raw
            } else {
                0.0
            }
        })
        .collect();
    if weights.iter().sum::<f64>() <= 0.0 {
        weights = vec![1.0; ids.len()];
    }
    (ids, weights)
}

/// 座位形态的余额加权表：按 `order`（座位下标的先后）取 id 与余额。
fn balance_weights_of_seats(
    seats: &[super::seat::Seat],
    order: &[usize],
) -> (Vec<String>, Vec<f64>) {
    let entries: Vec<(String, Option<f64>)> = order
        .iter()
        .map(|index| {
            let seat = &seats[*index];
            (seat.id.clone(), seat.balance)
        })
        .collect();
    balance_weight_table(&entries)
}

/// 优先级加权的权重表：把组内出现的优先级去重升序，第 `r` 名（0 起）权重 =
/// `(去重总数 - r)` —— 数字越小权重越高，同级共享同一权重。下限 1.0。
///
/// `Value` 形态只剩测试用（生产走座位形态，见 [`priority_weights_of_seats`]）。
#[cfg(test)]
fn priority_weights(group: &[Value]) -> (Vec<String>, Vec<f64>) {
    let entries: Vec<(String, i64)> = group
        .iter()
        .map(|account| {
            (
                account_id(account).unwrap_or_default().to_string(),
                priority_key(account).0,
            )
        })
        .collect();
    priority_weight_table(&entries)
}

/// 优先级加权的权重内核：`entries` 是 `(账号 id, 优先级)`，顺序即输入顺序。
///
/// 与 [`balance_weight_table`] 同一手法：`Value` 形态与座位形态共用这一份。
fn priority_weight_table(entries: &[(String, i64)]) -> (Vec<String>, Vec<f64>) {
    let ids: Vec<String> = entries.iter().map(|(id, _)| id.clone()).collect();
    let mut distinct: Vec<i64> = entries.iter().map(|(_, priority)| *priority).collect();
    distinct.sort_unstable();
    distinct.dedup();
    let total = distinct.len() as f64;
    let weights: Vec<f64> = entries
        .iter()
        .map(|(_, priority)| {
            let rank = distinct
                .iter()
                .position(|value| value == priority)
                .unwrap_or(0);
            (total - rank as f64).max(1.0)
        })
        .collect();
    (ids, weights)
}

/// 座位形态的优先级加权表：按 `order`（座位下标的先后）取 id 与优先级。
fn priority_weights_of_seats(
    seats: &[super::seat::Seat],
    order: &[usize],
) -> (Vec<String>, Vec<f64>) {
    let entries: Vec<(String, i64)> = order
        .iter()
        .map(|index| {
            let seat = &seats[*index];
            (seat.id.clone(), seat.priority)
        })
        .collect();
    priority_weight_table(&entries)
}

/// 一组数字的中位数（排序后取中；偶数取中间两个的平均）。空表给 `None`。
fn median(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(|left, right| left.partial_cmp(right).unwrap_or(std::cmp::Ordering::Equal));
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        Some(values[mid])
    } else {
        Some((values[mid - 1] + values[mid]) / 2.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn account(id: &str, provider: &str, priority: i64, added: i64) -> Value {
        json!({
            "id": id,
            "provider": provider,
            "priority": priority,
            "addedAt": added,
            "enabled": true,
        })
    }

    fn settings(
        default: RoutingStrategy,
        providers: &[(&str, RoutingStrategy)],
    ) -> RoutingStrategySettings {
        let mut table = std::collections::BTreeMap::new();
        for (id, strategy) in providers {
            table.insert((*id).to_string(), *strategy);
        }
        RoutingStrategySettings {
            default,
            providers: table,
        }
    }

    fn pick(
        accounts: &[Value],
        strategy: RoutingStrategy,
        state: &RoutingState,
        counts: &HashMap<String, usize>,
        balances: &HashMap<String, f64>,
    ) -> Option<String> {
        let keys = CooldownKeys::new("m");
        let config = settings(strategy, &[]);
        pick_account(
            accounts,
            &keys,
            counts,
            &[],
            1_000,
            &config,
            state,
            balances,
        )
        .and_then(|value| account_id(&value).map(str::to_string))
    }

    #[test]
    fn parse_round_trips_and_rejects_unknown() {
        for strategy in RoutingStrategy::ALL {
            assert_eq!(RoutingStrategy::parse(strategy.as_str()), Some(strategy));
        }
        assert_eq!(
            RoutingStrategy::parse("  ROUND-ROBIN "),
            Some(RoutingStrategy::RoundRobin)
        );
        assert_eq!(RoutingStrategy::parse("bogus"), None);
        assert_eq!(RoutingStrategy::parse(""), None);
    }

    #[test]
    fn resolve_prefers_provider_override_then_default() {
        let config = settings(
            RoutingStrategy::Priority,
            &[("workbuddy", RoutingStrategy::RoundRobin)],
        );
        assert_eq!(config.resolve("workbuddy"), RoutingStrategy::RoundRobin);
        assert_eq!(config.resolve("raccoon"), RoutingStrategy::Priority);
        assert_eq!(config.resolve("unknown"), RoutingStrategy::Priority);
    }

    #[test]
    fn priority_only_matches_pick_account_by_priority() {
        let accounts = vec![
            account("b", "p", 200, 2),
            account("a", "p", 100, 1),
            account("c", "q", 150, 3),
        ];
        let keys = CooldownKeys::new("m");
        let counts = HashMap::new();
        let config = RoutingStrategySettings::default();
        let state = RoutingState::new();
        let balances = HashMap::new();
        let with_strategy = pick_account(
            &accounts,
            &keys,
            &counts,
            &[],
            1_000,
            &config,
            &state,
            &balances,
        );
        let by_priority =
            super::super::pick_account_by_priority(&accounts, &keys, &counts, &[], 1_000);
        assert_eq!(with_strategy, by_priority);
        // 默认策略下取全局优先级最小者（跨家也成立）
        assert_eq!(account_id(&with_strategy.unwrap_or(Value::Null)), Some("a"));
    }

    #[test]
    fn least_connections_prefers_idle_account_then_priority() {
        let accounts = vec![
            account("a", "p", 100, 1),
            account("b", "p", 101, 2),
            account("c", "p", 102, 3),
        ];
        let state = RoutingState::new();
        let mut counts = HashMap::new();
        counts.insert("a".to_string(), 5);
        counts.insert("b".to_string(), 1);
        counts.insert("c".to_string(), 3);
        let picked = pick(
            &accounts,
            RoutingStrategy::LeastConnections,
            &state,
            &counts,
            &HashMap::new(),
        );
        assert_eq!(picked.as_deref(), Some("b"));

        // 全部空闲 → 回落到优先级序（a 最优先）
        let picked = pick(
            &accounts,
            RoutingStrategy::LeastConnections,
            &state,
            &HashMap::new(),
            &HashMap::new(),
        );
        assert_eq!(picked.as_deref(), Some("a"));
    }

    #[test]
    fn round_robin_rotates_over_priority_order() {
        let accounts = vec![
            account("a", "p", 100, 1),
            account("b", "p", 101, 2),
            account("c", "p", 102, 3),
        ];
        let state = RoutingState::new();
        let sequence: Vec<Option<String>> = (0..6)
            .map(|_| {
                pick(
                    &accounts,
                    RoutingStrategy::RoundRobin,
                    &state,
                    &HashMap::new(),
                    &HashMap::new(),
                )
            })
            .collect();
        let ids: Vec<&str> = sequence.iter().filter_map(|id| id.as_deref()).collect();
        assert_eq!(ids, vec!["a", "b", "c", "a", "b", "c"]);
    }

    #[test]
    fn round_robin_cursor_is_per_model() {
        let accounts = vec![account("a", "p", 100, 1), account("b", "p", 101, 2)];
        let state = RoutingState::new();
        let config = settings(RoutingStrategy::RoundRobin, &[]);
        let counts = HashMap::new();
        let balances = HashMap::new();
        let first = pick_account(
            &accounts,
            &CooldownKeys::new("m1"),
            &counts,
            &[],
            1_000,
            &config,
            &state,
            &balances,
        );
        // 换一个请求名：游标互不干扰，仍从 a 开始
        let other = pick_account(
            &accounts,
            &CooldownKeys::new("m2"),
            &counts,
            &[],
            1_000,
            &config,
            &state,
            &balances,
        );
        assert_eq!(account_id(&first.unwrap_or(Value::Null)), Some("a"));
        assert_eq!(account_id(&other.unwrap_or(Value::Null)), Some("a"));
    }

    #[test]
    fn least_recently_used_advances_after_pick() {
        let accounts = vec![
            account("a", "p", 100, 1),
            account("b", "p", 101, 2),
            account("c", "p", 102, 3),
        ];
        let state = RoutingState::new();
        let first = pick(
            &accounts,
            RoutingStrategy::LeastRecentlyUsed,
            &state,
            &HashMap::new(),
            &HashMap::new(),
        );
        let second = pick(
            &accounts,
            RoutingStrategy::LeastRecentlyUsed,
            &state,
            &HashMap::new(),
            &HashMap::new(),
        );
        let third = pick(
            &accounts,
            RoutingStrategy::LeastRecentlyUsed,
            &state,
            &HashMap::new(),
            &HashMap::new(),
        );
        assert_eq!(first.as_deref(), Some("a"));
        assert_eq!(second.as_deref(), Some("b"));
        assert_eq!(third.as_deref(), Some("c"));
    }

    #[test]
    fn balance_weighted_distributes_proportionally() {
        let accounts = vec![account("a", "p", 100, 1), account("b", "p", 101, 2)];
        let state = RoutingState::new();
        let mut balances = HashMap::new();
        balances.insert("a".to_string(), 3.0);
        balances.insert("b".to_string(), 1.0);
        let mut counts = HashMap::new();
        counts.insert("a".to_string(), 0);
        for _ in 0..4 {
            let _ = pick(
                &accounts,
                RoutingStrategy::BalanceWeighted,
                &state,
                &counts,
                &balances,
            );
        }
        // 权重 3:1 → 4 次里 a 应被选中 3 次（用当前权重反推选中次数）
        let inner = state.lock();
        let a = inner.current_weight.get("a").copied().unwrap_or(0.0);
        let b = inner.current_weight.get("b").copied().unwrap_or(0.0);
        drop(inner);
        // SWRR 的当前权重在 4 次后回到 0（整数权重、整除总权重时的稳态）
        assert!((a - b).abs() < 1e-9, "当前权重应收敛: a={a} b={b}");
    }

    #[test]
    fn balance_weighted_sequence_is_proportional() {
        let accounts = vec![account("a", "p", 100, 1), account("b", "p", 101, 2)];
        let state = RoutingState::new();
        let mut balances = HashMap::new();
        balances.insert("a".to_string(), 3.0);
        balances.insert("b".to_string(), 1.0);
        let sequence: Vec<String> = (0..4)
            .filter_map(|_| {
                pick(
                    &accounts,
                    RoutingStrategy::BalanceWeighted,
                    &state,
                    &HashMap::new(),
                    &balances,
                )
            })
            .collect();
        let a_count = sequence.iter().filter(|id| id.as_str() == "a").count();
        let b_count = sequence.iter().filter(|id| id.as_str() == "b").count();
        assert_eq!((a_count, b_count), (3, 1), "序列 = {sequence:?}");
    }

    #[test]
    fn balance_weighted_uses_baseline_for_unknown_balance() {
        let accounts = vec![account("a", "p", 100, 1), account("b", "p", 101, 2)];
        let state = RoutingState::new();
        // 只有 a 有已知余额；b 用基线（=a 的中位数），不应被饿死
        let mut balances = HashMap::new();
        balances.insert("a".to_string(), 2.0);
        let sequence: Vec<String> = (0..2)
            .filter_map(|_| {
                pick(
                    &accounts,
                    RoutingStrategy::BalanceWeighted,
                    &state,
                    &HashMap::new(),
                    &balances,
                )
            })
            .collect();
        assert!(sequence.contains(&"b".to_string()), "序列 = {sequence:?}");
    }

    #[test]
    fn priority_weighted_biases_toward_better_priority() {
        let accounts = vec![account("a", "p", 100, 1), account("b", "p", 200, 2)];
        let state = RoutingState::new();
        let sequence: Vec<String> = (0..3)
            .filter_map(|_| {
                pick(
                    &accounts,
                    RoutingStrategy::PriorityWeighted,
                    &state,
                    &HashMap::new(),
                    &HashMap::new(),
                )
            })
            .collect();
        let a_count = sequence.iter().filter(|id| id.as_str() == "a").count();
        assert_eq!(a_count, 2, "序列 = {sequence:?}");
    }

    #[test]
    fn strategy_applies_within_top_provider_group_only() {
        // 队首组（优先级更小）是 p；策略只作用于 p 内，不会把请求给到 q
        let accounts = vec![
            account("q1", "q", 90, 1),
            account("p1", "p", 100, 2),
            account("p2", "p", 101, 3),
        ];
        let state = RoutingState::new();
        let config = settings(
            RoutingStrategy::RoundRobin,
            &[
                ("p", RoutingStrategy::RoundRobin),
                ("q", RoutingStrategy::Priority),
            ],
        );
        let keys = CooldownKeys::new("m");
        let counts = HashMap::new();
        let balances = HashMap::new();
        // 第一次：队首组是 q（优先级 90）→ 取 q1
        let first = pick_account(
            &accounts,
            &keys,
            &counts,
            &[],
            1_000,
            &config,
            &state,
            &balances,
        );
        assert_eq!(account_id(&first.unwrap_or(Value::Null)), Some("q1"));
        // 移除 q 的账号后，队首组变成 p，轮询在 p 内展开
        let only_p = vec![account("p1", "p", 100, 2), account("p2", "p", 101, 3)];
        let p_first = pick_account(
            &only_p,
            &keys,
            &counts,
            &[],
            1_000,
            &config,
            &state,
            &balances,
        );
        let p_second = pick_account(
            &only_p,
            &keys,
            &counts,
            &[],
            1_000,
            &config,
            &state,
            &balances,
        );
        assert_eq!(account_id(&p_first.unwrap_or(Value::Null)), Some("p1"));
        assert_eq!(account_id(&p_second.unwrap_or(Value::Null)), Some("p2"));
    }

    #[test]
    fn global_round_robin_rotates_the_whole_candidate_list() {
        // 两家：p 优先、q 次之；全局轮询下**整条队列**跨家轮转（p1 → p2 → q1 → …）
        let accounts = vec![
            account("p1", "p", 100, 1),
            account("p2", "p", 101, 2),
            account("q1", "q", 200, 3),
        ];
        let state = RoutingState::new();
        let config = settings(RoutingStrategy::GlobalRoundRobin, &[]);
        let keys = CooldownKeys::new("m");
        let counts = HashMap::new();
        let balances = HashMap::new();
        let seq: Vec<Option<String>> = (0..3)
            .map(|_| {
                pick_account(
                    &accounts,
                    &keys,
                    &counts,
                    &[],
                    1_000,
                    &config,
                    &state,
                    &balances,
                )
                .and_then(|value| account_id(&value).map(str::to_string))
            })
            .collect();
        assert_eq!(
            seq,
            vec![Some("p1".into()), Some("p2".into()), Some("q1".into())]
        );
    }

    #[test]
    fn global_round_robin_as_provider_override_rotates_the_whole_list() {
        // 全局 priority，但 p 家覆盖成 global-round-robin → 仍是**整表**轮转
        let accounts = vec![
            account("p1", "p", 100, 1),
            account("p2", "p", 101, 2),
            account("q1", "q", 200, 3),
        ];
        let state = RoutingState::new();
        let config = settings(
            RoutingStrategy::Priority,
            &[("p", RoutingStrategy::GlobalRoundRobin)],
        );
        let keys = CooldownKeys::new("m");
        let counts = HashMap::new();
        let balances = HashMap::new();
        let seq: Vec<Option<String>> = (0..3)
            .map(|_| {
                pick_account(
                    &accounts,
                    &keys,
                    &counts,
                    &[],
                    1_000,
                    &config,
                    &state,
                    &balances,
                )
                .and_then(|value| account_id(&value).map(str::to_string))
            })
            .collect();
        assert_eq!(
            seq,
            vec![Some("p1".into()), Some("p2".into()), Some("q1".into())]
        );
    }

    // ─── Task 4.3：旧 `order_group` vs 新 `order_seats` 的等价性 ─────────
    //
    // 用**表驱动**用例（不是生成出来的 JSON）：fixture 写在代码里，评审时能直接
    // 看出「这一组数据在验什么」，也不会随实现悄悄漂移。
    //
    // 两条路径的入参形态不同，但语义必须逐条相同：
    //   - `order_group` 拿 `Vec<Value>`，调用方（`order_candidates`）**已按
    //     `(优先级, 加入时间)` 排好**；
    //   - `order_seats` 拿 `&[Seat]`，**自己**做基础序。
    // 所以这里给旧路径喂 `compare_by_priority` 排过的副本，给新路径喂同一批
    // 账号构造的座位 —— 两边看到的是同一组事实、同一份基础序。
    //
    // 每个 (fixture × 策略 × advance) 组合都跑**两轮**：有状态策略（轮询 /
    // LRU / SWRR）的游标 / 权重跨请求累积，只跑一轮看不出「状态推进是否分叉」。

    use super::super::registry::StrategyCtx;
    use super::super::seat::Seat;

    /// 一组「账号 + 外部事实」的 fixture：两条路径都从这同一份数据出发。
    struct Fixture {
        name: &'static str,
        accounts: Vec<Value>,
        counts: HashMap<String, usize>,
        balances: HashMap<String, f64>,
        /// LRU 的「上次被选中」预置：`(账号 id, 时刻)`
        prior: Vec<(&'static str, i64)>,
    }

    fn fixture(name: &'static str, accounts: Vec<Value>) -> Fixture {
        Fixture {
            name,
            accounts,
            counts: HashMap::new(),
            balances: HashMap::new(),
            prior: Vec::new(),
        }
    }

    /// 覆盖控制器点名的几类代表集：并列 / 余额 / 在途 / 三账号轮询 /
    /// LRU 历史 / 加权 / 单账号 / 综合。
    fn fixtures() -> Vec<Fixture> {
        let mut cases = Vec::new();

        // 1. 优先级并列：同优先级靠 `addedAt` 兜底（新路径必须自带这次级键）。
        cases.push(fixture(
            "priority-ties",
            vec![
                account("late", "p", 100, 2),
                account("early", "p", 100, 1),
                account("worst", "p", 200, 3),
            ],
        ));

        // 2. 余额不同 + 一个未知余额（走基线权重，不应被饿死）。
        let mut case = fixture(
            "different-balances",
            vec![
                account("rich", "p", 100, 1),
                account("poor", "p", 101, 2),
                account("unknown", "p", 102, 3),
            ],
        );
        case.balances.insert("rich".to_string(), 9.0);
        case.balances.insert("poor".to_string(), 1.0);
        cases.push(case);

        // 3. 在途数不同（`least-connections` 的分支：少者优先，并列回落优先级）。
        let mut case = fixture(
            "different-in-flight",
            vec![
                account("busy", "p", 100, 1),
                account("idle", "p", 101, 2),
                account("half", "p", 102, 3),
            ],
        );
        case.counts.insert("busy".to_string(), 5);
        case.counts.insert("idle".to_string(), 0);
        case.counts.insert("half".to_string(), 2);
        cases.push(case);

        // 4. 三个账号的家内轮询：第二轮必须整体前移一格。
        cases.push(fixture(
            "round-robin-three",
            vec![
                account("a", "p", 100, 1),
                account("b", "p", 101, 2),
                account("c", "p", 102, 3),
            ],
        ));

        // 5. LRU 带历史选中：a 最近、b 次之、c 从未 → c 先。
        let mut case = fixture(
            "lru-prior-selections",
            vec![
                account("a", "p", 100, 1),
                account("b", "p", 101, 2),
                account("c", "p", 102, 3),
            ],
        );
        case.prior = vec![("a", 2_000), ("b", 1_000)];
        cases.push(case);

        // 6. 优先级加权：不同优先级 → 权重 3/2/1，两轮 SWRR 必须同步。
        cases.push(fixture(
            "priority-weighted",
            vec![
                account("a", "p", 100, 1),
                account("b", "p", 200, 2),
                account("c", "p", 300, 3),
            ],
        ));

        // 7. 单账号：`len <= 1` 不该消耗任何游标 / 权重。
        cases.push(fixture("single", vec![account("only", "p", 100, 1)]));

        // 8. 综合：并列 + 余额 + 在途同时出现。
        let mut case = fixture(
            "mixed",
            vec![
                account("a", "p", 100, 1),
                account("b", "p", 100, 2),
                account("c", "p", 150, 3),
            ],
        );
        case.balances.insert("a".to_string(), 2.0);
        case.balances.insert("b".to_string(), 6.0);
        case.counts.insert("a".to_string(), 3);
        cases.push(case);

        cases
    }

    /// 按 `seat_from` 的口径（`priority_key` + 在途 / 余额表）直接拼座位。
    /// 不经过 `PlanMeta`：这些用例只关心策略读的那几个字段，其余给「无」。
    fn seat_of(
        account: &Value,
        counts: &HashMap<String, usize>,
        balances: &HashMap<String, f64>,
    ) -> Seat {
        let id = account_id(account).unwrap_or_default().to_string();
        let (priority, added_at) = priority_key(account);
        Seat {
            account: account.clone(),
            id: id.clone(),
            provider: provider_of(account).to_string(),
            priority,
            added_at,
            balance: balances.get(&id).copied(),
            in_flight: counts.get(&id).copied().unwrap_or(0),
            resting: None,
            sunk: None,
            limiter_blocked: false,
            sticky: false,
            model_resting: None,
            max_rpm_blocked: false,
            reserve: false,
        }
    }

    fn ids_of_values(order: &[Value]) -> Vec<String> {
        order
            .iter()
            .filter_map(|account| account_id(account).map(str::to_string))
            .collect()
    }

    fn ids_of_seats(order: &[usize], seats: &[Seat]) -> Vec<String> {
        order.iter().map(|index| seats[*index].id.clone()).collect()
    }

    /// 七档策略 × 8 组 fixture × 预演/推进 × 两轮：旧 `order_group` 与
    /// 新 `order_seats` 的**账号 id 顺序**必须逐位相同。
    ///
    /// `global-round-robin` 在组内两边都交优先级序（整表轮转在
    /// `order_candidates` 层，见 `order_seats` 文档），因此也在同一张表里比。
    #[test]
    fn order_golden_seats_match_group_for_every_strategy() {
        for case in fixtures() {
            // 旧路径的入参：`order_candidates` 传给 `order_group` 的那份基础序。
            let mut base = case.accounts.clone();
            base.sort_by(compare_by_priority);
            let seats: Vec<Seat> = case
                .accounts
                .iter()
                .map(|account| seat_of(account, &case.counts, &case.balances))
                .collect();

            for strategy in RoutingStrategy::ALL {
                for advance in [false, true] {
                    // 两条路径各自一份**全新**状态：只比排序，不比共享。
                    let old_state = RoutingState::new();
                    let new_state = RoutingState::new();
                    for (id, at) in &case.prior {
                        old_state.mark_selected(id, *at);
                        new_state.mark_selected(id, *at);
                    }

                    for round in 0..2 {
                        let old = order_group(
                            base.clone(),
                            strategy,
                            "p",
                            "m",
                            &case.counts,
                            &old_state,
                            &case.balances,
                            3_000,
                            advance,
                        );
                        let ctx = StrategyCtx {
                            state: &new_state,
                            model: "m",
                            now: 3_000,
                            advance,
                        };
                        let new = order_seats(strategy, &ctx, "p", &seats);

                        assert_eq!(
                            ids_of_values(&old),
                            ids_of_seats(&new, &seats),
                            "策略 {} 在 fixture「{}」（advance = {}，第 {} 轮）上分叉",
                            strategy.as_str(),
                            case.name,
                            advance,
                            round + 1,
                        );
                    }
                }
            }
        }
    }

    /// 预演（`advance = false`）在**两条路径**上都不写运行时状态 —— 这是
    /// 「队列面板只画不消耗」承诺的结构性证据。
    #[test]
    fn order_golden_preview_does_not_write_state() {
        let case = fixtures()
            .into_iter()
            .find(|case| case.name == "round-robin-three")
            .expect("fixture 必须存在");
        let seats: Vec<Seat> = case
            .accounts
            .iter()
            .map(|account| seat_of(account, &case.counts, &case.balances))
            .collect();
        let state = RoutingState::new();
        let ctx = StrategyCtx {
            state: &state,
            model: "m",
            now: 3_000,
            advance: false,
        };
        for strategy in [
            RoutingStrategy::RoundRobin,
            RoutingStrategy::LeastRecentlyUsed,
            RoutingStrategy::BalanceWeighted,
            RoutingStrategy::PriorityWeighted,
        ] {
            let _ = order_seats(strategy, &ctx, "p", &seats);
        }
        let inner = state.lock();
        assert!(inner.rr_cursor.is_empty(), "预演不该消耗轮询游标");
        assert!(inner.last_selected.is_empty(), "预演不该记 LRU 时刻");
        assert!(inner.current_weight.is_empty(), "预演不该推进 SWRR 权重");
    }
}
