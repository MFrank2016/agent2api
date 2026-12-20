//! SSE reasoning 帧合并（对照 Node 版 workbuddy-upstream-client.mjs 的
//! createReasoningCoalescingStream，114-176 行）。
//!
//! ── 为什么需要它 ────────────────────────────────────────────
//! 上游把思考（reasoning_content）拆成 1-2 个词一帧的小分片，部分客户端按
//! SSE 帧渲染思考块，会把一句思考碎成几十个小块。透传时把相邻 reasoning 帧
//! 攒到 ≥ REASONING_COALESCE_CHARS，或由外层转发流在等待超过
//! REASONING_COALESCE_MAX_WAIT 后定时冲刷（或遇到非 reasoning 事件/流结束）
//! 再下发，**只影响分帧粒度，不改变任何内容**。
//!
//! ── 契约（逐条对照 Node 的 Transform）────────────────────────
//!   - 按 `\n` 切行，**跨 chunk 的半行留在 tail 里**（网络分片不会按行对齐，
//!     没有 tail 缓冲就会把一帧 JSON 截成两半，两边各自解析失败）
//!   - 空行跳过；非 `data:` 行**原样 + `\n\n`** 透传（Node 也是这样补的，
//!     虽然会改变原始帧边界，但这是既有行为，保持一致）
//!   - `data: [DONE]` → 先冲刷累积的 reasoning 帧，再原样发 `data: [DONE]\n\n`
//!   - `data:` 里不是合法 JSON → 原样透传（不吞掉上游的异常帧）
//!   - 合法 JSON：记录帧元数据（id/model/created，取**最近一帧**的有效值）
//!   - 纯 reasoning 增量（有 reasoning_content 且没有 content/tool_calls/function_call）
//!     → 只累积，攒够阈值才发一帧
//!   - 其余事件 → 先把累积的 reasoning 冲刷成一帧，再原样透传该事件
//!   - 流结束时（flush）冲刷剩余的 reasoning
//!
//! 实现方式是**手写状态机**而不是 `Stream` 适配器：转发链路需要
//! 「请求 → 响应头 → 字节流」三段的显式控制（见 forward.rs），
//! 状态机让「一个 chunk 进、零到多个 chunk 出」这件事直白可读。
//!
//! ── usage 旁路提取（请求统计）────────────────────────────────
//! 本状态机是 SSE 逐行解析的**唯一入口**，所以 usage 提取挂在这里
//! （`handle_line` 里那一段）：只读一眼 JSON 的 `usage` 成员、写进
//! `usage::RequestTelemetry`，完全不参与帧的构造 —— 帧内容与不接钩子时
//! 逐字节一致（详见该处的注释）。
//!
//! ── model 名回写（Agent2API W3-T4）────────────────────────────
//! 小浣熊上游会把响应 chunk 的 `model` 换成它自己的内部名，而客户端认的是自己
//! 请求时给的名字（源实现 `raccoon-sse-pipe.mjs` 的 `rewriteSseLine`）。
//! 「要不要改写」由**适配器**回答（`ProviderAdapter::sse_model_rewrite`），
//! 本状态机只是唯一的下发出口，因此改写动作落在这里。
//! **默认关闭**：`rewrite` 为 None 时，帧的字节与接入前完全一致
//! （workbuddy 的透传逐字节不变是硬要求）。
//!
//! ── 丢弃「整片只有换行」的 content 分片 ──────────────────────
//! WorkBuddy（copilot.tencent.com）与 AutoClaw 两条上游会在相邻两个正文分片之间
//! 插一帧 `delta.content` 只含换行的分片 —— 那是它们的保活节拍（同一个流里
//! `: heartbeat` 注释行也在发），不是模型写的正文。
//! 实测口径（生产库 `request_raw` 存的是**下发给客户端的字节**，两天 58 发
//! WorkBuddy 200 请求）：20 发带这类分片（34.5%），脏请求里它们占正文分片
//! **中位 13.4%**（区间 1.2%–30.8%），干净请求恒 0 —— 分布是**二值**的，
//! 一条请求要么一个都没有，要么几乎每片之间都插一个。形态共五种（同一批样本
//! 计数）：`'\n'` 249 / `'\n\n\n'` 47 / `' \n'` 7 / `'\n \n'` 5 / `'\n\n'` 1，
//! 其中带空格的两种按「宁可不丢」不丢。
//! ⚠️ 触发条件与耗时**无关**：脏请求中位 12.1 秒、干净的 14.3 秒，脏内部占比
//! >20% 的那 4 发中位只有 9.8 秒（≤20% 的是 13.3 秒）。早先这里写的
//! 「生成比保活节拍慢时才发得出来」方向相反，别拿耗时当预测量；节拍更可能绑
//! 上游的分片节奏与服务端 flush 策略。
//! 客户端按 markdown 渲染时一个换行就是一个 `<br>`，于是一段
//! 「Let me run the unit tests」被排成一行一个词 —— 读起来就是「错行」。
//!
//! 判定与丢弃都放在本状态机：这里是 SSE 逐行解析的唯一出口，透传路径别处再动
//! 就得给每家插一层转发器。**默认关闭**（`strip_newline_chunks = false`），
//! 关着时帧的字节与接入前逐字一致；开与不开由**适配器**回答
//! （`ProviderAdapter::sse_strip_newline_chunks`）。判据刻意做成「宁可不丢」，
//! 见 [`is_newline_keepalive`]。
//!
//! ── 剥离响应**开头**的 think 块 ────────────────────────────
//! 部分上游把整段思考塞在正文最前面（`<think>…</think>`），客户端不认这些
//! 标签。开关打开时，正文帧先过 `core::middleware::think_tags` 的跨帧过滤器：
//! 只剥**开头**那一块，正文中间的标签一律不动（那是用户内容）。默认关，关着
//! 时帧的字节与接入前逐字一致。判据、跨帧语义与「为什么不能缓冲正常响应」
//! 见那个模块的模块头。
//!
//! ── 插件已经剥过时不得二次剥离（R21）──────────────────────
//! 插件 provider 可以在自己的流里先剥掉开头的 think 块，并在握手时申报
//! `capabilities.think_strip = true`。此时核心通用路径必须**关掉**这一层，
//! 否则会对已经清理过的正文再跑一遍前缀状态机（正文若恰好以 `<think>` 开头
//! 就会被误吞）。装配入口是 [`FramePolicy::assembled_for_plugin`]；内置家与
//! 自定义家没有这个能力位，仍按 `stripLeadingThink` 开关执行。

use std::sync::Arc;

use bytes::Bytes;
use serde_json::Value;

use crate::server::core::protocol::MAX_LINE_BYTES;
use crate::server::logging;

use crate::server::core::middleware::think_tags::LeadingThinkFilter;

use super::usage::RequestTelemetry;

/// 思考（reasoning_content）帧合并的字符阈值：兼顾防客户端碎块渲染与流式顺滑度
pub const REASONING_COALESCE_CHARS: usize = 20;

/// 思考（reasoning_content）帧合并的最大等待时间：未攒满字符阈值时到期即冲刷，避免顿挫
pub const REASONING_COALESCE_MAX_WAIT: std::time::Duration = std::time::Duration::from_millis(180);

/// 一帧的输出：`Bytes` 已经是完整的 `data: ...\n\n` 字节串
pub type Frame = Bytes;

/// model 名回写的参数（见模块头；只有声明了 `sse_model_rewrite()` 的适配器才有）
#[derive(Clone, Debug)]
pub struct ModelRewrite {
    /// 客户端请求的模型名（回写值）
    pub requested: String,
}

/// 下发帧的改写开关：都由**适配器 + 配置**回答，通用层（本状态机与
/// `aggregate`）只执行，不在那里出现 provider 分支。
///
/// 把几项打包成一个结构而不是各加一个位置参数：它们在链路上**永远同源**
/// （都来自同一次 `adapter` 查询 + 同一个请求的模型名 + 同一份配置快照），
/// 拆成多个参数会让 `ForwardStream` / 聚合器的五六个签名各多一个裸 `bool`，
/// 调用点上根本读不出那个 `true` 是哪一项。
#[derive(Clone, Debug, Default)]
pub struct FramePolicy {
    /// model 名回写（None = 原样透传上游的 `model`）
    pub rewrite: Option<ModelRewrite>,
    /// 丢弃「整片只有换行」的 content 分片（见模块头与 [`is_newline_keepalive`]）
    pub strip_newline_chunks: bool,
    /// 剥离响应**开头**的 `<think>…</think>` 块（见
    /// `core::middleware::think_tags`）。默认关：关着时下发字节与接入前逐字一致。
    pub strip_leading_think: bool,
    /// 插件是否声明了 `capabilities.think_strip`。
    ///
    /// 为真表示插件已经在下发前剥过开头的 think 块，核心通用路径不能再剥
    /// （见模块头与 [`FramePolicy::assembled_for_plugin`]）。内置家与自定义家
    /// 恒为 false。
    pub think_strip: bool,
}

impl FramePolicy {
    /// 只带 model 回写、其余按默认（保守形态：那家的保活形态没有实测过，
    /// 不去动它的字节）
    pub fn with_rewrite(rewrite: Option<ModelRewrite>) -> Self {
        Self {
            rewrite,
            strip_newline_chunks: false,
            strip_leading_think: false,
            think_strip: false,
        }
    }

    /// 自定义家：model 回写 + **显式**的 per-provider think 剥离开关。
    ///
    /// ── 为什么单独一个构造器而不是改 `with_rewrite` ────────────────
    /// `with_rewrite` 的语义是「只带 model 回写，其余按默认」——它服务
    /// 「这家保活形态没实测过，不去动它的字节」那条既有取舍。改成带开关会
    /// 让所有调用点都要传参，而其中多数并不需要。
    ///
    /// ── 为什么自定义家要能开 ──────────────────────────────────
    /// `provider_options::is_known_provider` 认自定义家（`custom-` 前缀 +
    /// 存储里有这条记录），所以用户能 `set("custom-xxx", "stripLeadingThink",
    /// true)` 并拿到 `Ok(())`；转发时若不读它，就是「配了不生效且无提示」——
    /// 比「不支持」更糟（用户以为自己开了）。要么支持、要么在 `set()` 里拒绝
    /// 自定义家，支持更简单，也更符合「自定义上游什么都可能」的定位。
    ///
    /// 保活换行的丢弃仍然**恒关**：那一项的依据是 WorkBuddy / AutoClaw 两条
    /// 上游的实测，不能替用户自配的上游猜。
    pub fn with_rewrite_and_think(
        rewrite: Option<ModelRewrite>,
        strip_leading_think: bool,
    ) -> Self {
        Self {
            rewrite,
            strip_newline_chunks: false,
            strip_leading_think,
            think_strip: false,
        }
    }

    /// 由**能力位 × 开关**装配（转发链上唯一的生产入口，见
    /// `provider_loop::frame_policy_of`）。
    ///
    /// 前两项（`declared` / `switch_on`）的**顺序**是有意的：能力位在前、开关
    /// 在后 ⇒ 这个开关只能**收窄**（关掉它，一家本来就声明了能力位的提供商退回
    /// 逐字节透传），不能**扩张**（开了它，也不会替一家没实测过的上游凭空开始
    /// 丢帧）。反过来的话，「改一个部署参数」就能动到任意一家的下发字节 ——
    /// 那正是本仓拒绝的形态：丢帧的依据只覆盖实测过的 WorkBuddy / AutoClaw
    /// 两家（见模块头），而部署参数是谁都能设的。
    ///
    /// 两项都默认关（`config::KEY_STRIP_NEWLINE_KEEPALIVE`）：开着才会吃掉模型
    /// 真·单独成片的那个换行 —— 少一个换行的外观损失换掉整屏断句，值不值由
    /// 用户判，所以判权留在面板 / 环境变量上，而不是编译期替他决定。
    ///
    /// `strip_leading_think` 与前两项不同：它**没有内置家的能力位**。开头
    /// think 块的判定只依赖文本本身（与哪家上游无关），所以只有「开不开」
    /// 这一道闸，由 `providerOptions` 逐家覆盖全局键
    /// `config::KEY_STRIP_LEADING_THINK`（缺省 false，见 `frame_policy_of`）。
    /// 默认关时下发字节与接入前逐字一致。插件路径若申报了
    /// `capabilities.think_strip`，走 [`FramePolicy::assembled_for_plugin`]，
    /// 由那里把核心侧这一层关掉（R21：不二次剥离）。
    pub fn assembled(
        rewrite: Option<ModelRewrite>,
        declared: bool,
        switch_on: bool,
        strip_leading_think: bool,
    ) -> Self {
        Self {
            rewrite,
            strip_newline_chunks: declared && switch_on,
            strip_leading_think,
            think_strip: false,
        }
    }

    /// 插件路径的装配入口：`think_strip` 是握手带回的
    /// `capabilities.think_strip`。
    ///
    /// 插件声明了能力位就表示它已经在自己那条流里剥过开头的 think 块；核心
    /// 通用路径必须**关掉**，否则同一块内容会被剥两次（第二次剥的是插件
    /// 保留下来、恰好以标签开头的正文）。没申报的插件与内置家同口径：
    /// `strip_leading_think` 开关决定核心是否剥离。
    ///
    /// `declared` / `switch_on` 仍按 [`Self::assembled`] 的规则装配保活换行
    /// 丢弃；`think_strip` 只影响开头 think 块这一项，不扩张任何别的改写。
    pub fn assembled_for_plugin(
        rewrite: Option<ModelRewrite>,
        declared: bool,
        switch_on: bool,
        strip_leading_think: bool,
        think_strip: bool,
    ) -> Self {
        Self {
            rewrite,
            strip_newline_chunks: declared && switch_on,
            strip_leading_think: strip_leading_think && !think_strip,
            think_strip,
        }
    }
}

/// 这一帧是不是「整片只有换行」的保活分片（判据全部是**宁可不丢**的方向）。
///
/// 命中要同时满足下面每一条：
///   - `choices[0].delta.content` 是非空、且**只由换行符组成**的字符串；
///   - 同一个 delta 里没有别的有效载荷：`reasoning_content` 为空/缺失、
///     `tool_calls` 空数组、`function_call` 假值 —— 一帧里只要还有别的真东西，
///     它就不只是节拍，不能丢；
///   - 顶层没有收尾/统计/错误载体：`finish_reason` 非真值、`usage` 缺失或 null、
///     没有 `error` —— 这三样客户端只能从这一帧拿到，所以判据统一在
///     [`carries_terminal_signal`]（本函数第一句就调它，不再自己抄一份）。
///
/// `delta.role` 存在**不影响**判定：AutoClaw 的每一帧都带 `role:"assistant"`，
/// 把它算进「有别的东西」就等于一条都丢不掉。
pub fn is_newline_keepalive(chunk: &Value) -> bool {
    // 收尾 / 统计 / 错误的豁免**只有一处实现**（见 `carries_terminal_signal`），
    // 别在这里再抄一份：两份同源判据一改一漏，就是 2026-10 那次「收尾帧被整帧吞掉」
    // 的翻版（当时正是累积分支缺了这里的两条守卫）。
    if carries_terminal_signal(chunk) {
        return false;
    }
    let Some(choice) = chunk
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
    else {
        return false;
    };
    let Some(delta) = choice.get("delta").and_then(Value::as_object) else {
        return false;
    };
    let newline_only = delta
        .get("content")
        .and_then(Value::as_str)
        .map(|text| !text.is_empty() && text.chars().all(|ch| ch == '\n' || ch == '\r'))
        .unwrap_or(false);
    if !newline_only {
        return false;
    }
    // 除 content 之外还有别的载荷就不算纯噪声
    let carries_reasoning = delta
        .get("reasoning_content")
        .and_then(Value::as_str)
        .map(|text| !text.is_empty())
        .unwrap_or(false);
    let carries_tool_calls = delta
        .get("tool_calls")
        .and_then(Value::as_array)
        .map(|items| !items.is_empty())
        .unwrap_or(false);
    let carries_function_call = delta.get("function_call").is_some_and(has_function_call);
    !(carries_reasoning || carries_tool_calls || carries_function_call)
}

/// 这一帧是否**带着客户端只能从它拿到的信息**：顶层 `error`、顶层 `usage` 有内容、
/// 或 `choices[0].finish_reason` 为真值。
///
/// 用途是「按帧整体吞掉」的两条路径（保活丢弃、reasoning 累积）都必须先问它：
/// 一帧可以既有噪声载荷、又是唯一的收尾/统计/错误载体，按载荷形状丢帧就会把
/// 它们一起丢掉，而这三样客户端**只能**从这一帧拿到（`finish_reason` 缺了，
/// 以它作为「这一轮结束了」契约的客户端会判流不完整；`error` 缺了，故障被静默）。
///
/// **这是那三样豁免的唯一实现** —— 增删条款只改这里，不要在任何调用点旁边再抄一份：
/// 2026-10 那次事故（OfficeAce 的收尾帧带一个空 `reasoning_content`，被 reasoning
/// 累积分支整帧吞掉，客户端永远等不到 stop reason）的成因就是同一份判据散成了两处、
/// 只有一处补齐了守卫。
pub fn carries_terminal_signal(chunk: &Value) -> bool {
    if chunk.get("error").is_some() {
        return true;
    }
    if chunk.get("usage").is_some_and(|usage| !usage.is_null()) {
        return true;
    }
    chunk
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first().cloned())
        .filter(|choice| choice.get("finish_reason").is_some_and(is_truthy))
        .is_some()
}

/// 帧元数据（对应 Node 的 `meta = { id, model, created }`）
#[derive(Default, Clone, Debug)]
struct FrameMeta {
    id: Option<Value>,
    model: Option<Value>,
    created: Option<Value>,
}

/// reasoning 合并状态机
pub struct ReasoningCoalescer {
    acc: String,
    /// 每次 `acc` 从空变为非空时递增，供外层转发流识别「是否是同一批待冲刷的思考」
    reasoning_batch_id: u64,
    meta: FrameMeta,
    /// 跨 chunk 的半行缓冲（网络分片不会按行对齐）
    ///
    /// 缓冲的是**字节**而不是 String：思考内容里中文字符占大头，而 TCP 分片
    /// 完全可能把一个 3 字节的汉字切成两半。Node 版是 `tail += chunk.toString('utf8')`，
    /// 分片落在字符中间时那一半会被解码成 U+FFFD —— 属于上游分片碰巧导致的
    /// 内容损坏。这里按字节缓冲、只在完整行上解码，行为上更正确；
    /// 对「正常分片」的输出与 Node 完全一致。
    tail: Vec<u8>,
    /// 滞留的半行已超过单行上限（见 [`Self::overflowed`]）
    overflowed: bool,
    /// usage 旁路槽（可选）：见 `report_usage` 与 `usage.rs` 的模块说明。
    /// 放在这里是因为**本状态机就是 SSE 逐行解析的唯一入口** —— 上游每个
    /// `data:` 帧都会经过 `handle_line`，顺手读一眼 `usage` 不需要再插一层
    /// 转发器，也就不会给透传路径增加任何中间结构。
    telemetry: Option<Arc<RequestTelemetry>>,
    /// model 名回写参数（可选；见模块头）。None = 原样透传上游的 model 字段
    rewrite: Option<ModelRewrite>,
    /// 丢弃保活换行分片（见模块头与 [`is_newline_keepalive`]）。
    /// false = 帧的字节与接入前逐字一致。
    strip_newline_chunks: bool,
    /// 剥离开头 think 块（见 `core::middleware::think_tags`）。默认关。
    strip_leading_think: bool,
    /// 合并 `reasoning_content` 增量（默认开）。插件流式路径只借用本状态机的
    /// 开头 think 剥离，不想顺带改变插件的 reasoning 分帧，所以可关掉。
    coalesce_reasoning: bool,
    /// 开头 think 块的跨帧状态（只在 `strip_leading_think` 打开时被使用）
    think_filter: LeadingThinkFilter,
}

impl Default for ReasoningCoalescer {
    fn default() -> Self {
        Self::new()
    }
}

impl ReasoningCoalescer {
    pub fn new() -> Self {
        Self {
            acc: String::new(),
            reasoning_batch_id: 0,
            meta: FrameMeta::default(),
            tail: Vec::new(),
            overflowed: false,
            telemetry: None,
            rewrite: None,
            strip_newline_chunks: false,
            strip_leading_think: false,
            coalesce_reasoning: true,
            think_filter: LeadingThinkFilter::default(),
        }
    }

    /// 带 usage 旁路槽的合并器（流式转发用；`new()` 保留给无统计需求的调用点）
    pub fn with_telemetry(telemetry: Arc<RequestTelemetry>) -> Self {
        Self {
            telemetry: Some(telemetry),
            ..Self::new()
        }
    }

    /// 装上帧改写策略（model 名回写 + 保活换行的丢弃；见模块头）。
    /// 未被调用时行为与接入前逐字节一致。
    pub fn with_policy(mut self, policy: FramePolicy) -> Self {
        self.rewrite = policy.rewrite;
        self.strip_newline_chunks = policy.strip_newline_chunks;
        self.strip_leading_think = policy.strip_leading_think && !policy.think_strip;
        self
    }

    /// 关闭 reasoning 增量合并（只保留其它帧策略）。
    ///
    /// 插件流式路径（R41）只借用本状态机的开头 think 剥离；插件原本是逐帧
    /// 透传，不能被顺带改成 60 字合并粒度。
    pub fn without_reasoning_coalescing(mut self) -> Self {
        self.coalesce_reasoning = false;
        self
    }

    /// 吃一段上游字节，吐出要下发给客户端的帧（0..n 个）
    pub fn push(&mut self, chunk: &[u8]) -> Vec<Frame> {
        let mut out: Vec<Frame> = Vec::new();
        // 已超限的流不再缓冲任何字节（见下面超限处的说明）
        if self.overflowed {
            return out;
        }
        // 完整行从局部 tail 借用解码（合法 UTF-8 零分配），结束后一次 drain 写回
        let mut tail = std::mem::take(&mut self.tail);
        tail.extend_from_slice(chunk);
        // 逐行消费：只处理到最后一个 '\n' 为止，剩下的（半行）留在 tail 里
        let mut start = 0usize;
        while let Some(offset) = tail[start..].iter().position(|byte| *byte == b'\n') {
            let end = start + offset;
            let bytes = &tail[start..end];
            let line: std::borrow::Cow<'_, str> = match std::str::from_utf8(bytes) {
                Ok(text) => std::borrow::Cow::Borrowed(text),
                Err(_) => String::from_utf8_lossy(bytes),
            };
            self.handle_line(&line, &mut out);
            start = end + 1;
        }
        tail.drain(..start);
        self.tail = tail;
        // 滞留的半行超过上限：上游一直不发换行，再收下去内存就没有上界。丢弃这一截并
        // 判定这条流失败 —— 既不整行透传、也不截断后继续解析。判据放在消费完整行
        // **之后**：一个分片里可以有很多条完整的短行，只有剩下没见到换行的那一截才
        // 占着内存。与非流式聚合器同一口径（断流收尾由 `ForwardStream` 做）。
        if self.tail.len() > MAX_LINE_BYTES {
            self.tail = Vec::new();
            self.overflowed = true;
        }
        out
    }

    /// 滞留的半行是否已超过单行上限。
    ///
    /// 置位后 [`Self::push`] 不再产出任何帧（后续字节不再缓冲）。转发流据此断流收尾
    /// （错误帧 + `[DONE]`），不要按「流正常结束」收尾 —— 那会把一次已知的截断报成
    /// 成功的补全。
    pub fn overflowed(&self) -> bool {
        self.overflowed
    }

    /// 当前是否有滞留的思考文本待下发；若有，返回该批次号。
    /// 外层流式转发器据此武装/撤销定时冲刷，且同一批次追加字符时不重置倒计时。
    pub fn pending_reasoning_batch(&self) -> Option<u64> {
        (!self.acc.is_empty()).then_some(self.reasoning_batch_id)
    }

    /// 主动冲刷当前已累积的思考文本（定时冲刷到期时由外层转发流调用）。
    pub fn flush_reasoning(&mut self) -> Option<Frame> {
        if self.acc.is_empty() {
            return None;
        }
        let frame = self.coalesced_frame();
        self.acc.clear();
        Some(frame)
    }

    /// 流结束：冲刷累积的 reasoning。
    ///
    /// ── 为什么不冲刷 tail（与 Node 一致，且更安全）────────────────
    /// `tail` 里只剩「不以 `\n` 结尾的半行」。两种情形：
    ///   a. 上游把最后一个事件发完却没有收尾换行 → 那半行其实是一条完整帧；
    ///   b. 上游在帧中间被切断 → 那半行是残缺 JSON。
    /// Node 的 flush 只冲刷 acc、**不动 tail**，于是 (b) 被丢掉、(a) 也被丢掉。
    /// 这里保持同一行为：把残缺帧当普通行透传会送出一条非法 `data:` 行，
    /// 客户端解析器大概率直接报错；宁可少一帧（且上游正常都以 `\n\n` 收尾，
    /// 这条路径实际不会走到），也不要制造一次客户端侧解析失败。
    pub fn finish(&mut self) -> Vec<Frame> {
        let mut out: Vec<Frame> = Vec::new();
        self.flush_leading_think(&mut out);
        if !self.acc.is_empty() {
            out.push(self.coalesced_frame());
            self.acc.clear();
        }
        out
    }

    /// 冲刷还没判定完的开头标签缓冲（流结束 / `[DONE]`）。
    ///
    /// 标签没闭合就原样下发（判据见 `LeadingThinkFilter::finish`）：半截标签
    /// 多半是上游被切断，此时把攒下的正文整段丢掉是不可接受的。开关关着时
    /// 什么都不做 —— 这条路径不存在，字节与接入前一致。
    fn flush_leading_think(&mut self, out: &mut Vec<Frame>) {
        if !self.strip_leading_think {
            return;
        }
        let rest = self.think_filter.finish();
        if !rest.is_empty() {
            out.push(self.delta_frame("content", &rest));
        }
    }

    /// 处理一行（已去掉行尾的 `\r`）
    fn handle_line(&mut self, raw: &str, out: &mut Vec<Frame>) {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if line.trim().is_empty() {
            return;
        }
        if !line.starts_with("data:") {
            out.push(plain_frame(line));
            return;
        }
        let data = line[5..].trim();
        if data == "[DONE]" {
            self.flush_leading_think(out);
            if !self.acc.is_empty() {
                out.push(self.coalesced_frame());
                self.acc.clear();
            }
            out.push(Bytes::from_static(b"data: [DONE]\n\n"));
            return;
        }
        let Ok(chunk) = serde_json::from_str::<Value>(data) else {
            // 解析失败的行原样透传：上游的异常帧不能被我们吞掉
            out.push(plain_frame(line));
            return;
        };
        if chunk.is_object() {
            // ── usage 旁路提取（请求统计）──────────────────────────
            // 位置放在「已确定这是合法 JSON 对象」之后、「本行还没被改写」之前。
            // 为什么**不会影响透传**：这里只读 `chunk` 的一个成员并把它拷进
            // 另一个结构体，既不修改 `chunk` 也不参与下面 `out` 的构造 ——
            // 无论命中与否，本函数吐出的帧都与不接这个钩子时逐字节一致。
            // 提取失败（usage 缺失/非对象）静默跳过：统计少记一条可以接受，
            // 因此这里没有错误分支，也就没有「异常帧被吞掉」的可能。
            if let Some(telemetry) = &self.telemetry {
                if let Some(usage) = chunk.get("usage") {
                    telemetry.report_usage(usage);
                }
            }
            // 元数据取上游最近一帧的有效值（Node: `if (chunkObj.id) meta.id = ...`）
            if let Some(id) = chunk.get("id").filter(|value| is_truthy(value)) {
                self.meta.id = Some(id.clone());
            }
            if let Some(model) = chunk.get("model").filter(|value| is_truthy(value)) {
                self.meta.model = Some(model.clone());
            }
            if let Some(created) = chunk.get("created").filter(|value| is_truthy(value)) {
                self.meta.created = Some(created.clone());
            }
        }
        // ── 保活换行分片的丢弃（见模块头与 `is_newline_keepalive`）──────
        // 位置在 usage 旁路与元数据记录**之后**：这一帧带的 usage / id / model /
        // created 照常进统计与合并帧的元数据，丢的只是「把这一帧下发出去」这个动作。
        // 这里**不冲刷 acc** —— 一帧纯噪声不该把攒了一半的思考提前结掉，
        // 否则「开启丢弃」会顺带改变 reasoning 的分帧粒度（那是另一件事）。
        if self.strip_newline_chunks && is_newline_keepalive(&chunk) {
            return;
        }
        let delta = chunk
            .get("choices")
            .and_then(|choices| choices.get(0))
            .and_then(|choice| choice.get("delta"));
        let reasoning = delta
            .and_then(|delta| delta.get("reasoning_content"))
            .and_then(Value::as_str)
            .map(str::to_string);
        // Node: `typeof content === 'string' && content.length > 0 || tool_calls?.length || function_call`
        let other_delta = delta
            .map(|delta| {
                let content = delta
                    .get("content")
                    .and_then(Value::as_str)
                    .map(|text| !text.is_empty())
                    .unwrap_or(false);
                let tool_calls = delta
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .map(|items| !items.is_empty())
                    .unwrap_or(false);
                // `delta.function_call` 需排除 WorkBuddy 等上游返回的空对象 `{"name":"","arguments":""}`
                let function_call = delta.get("function_call").is_some_and(has_function_call);
                content || tool_calls || function_call
            })
            .unwrap_or(false);

        // ── reasoning 累积：只吞「纯思考增量」────────────────────────
        // 判据用 `reasoning.is_some()`（键在就算），所以 OfficeAce 那种
        // `delta:{content:"", reasoning_content:""} + finish_reason + usage`
        // 的**收尾帧**也会落进这里 —— 空串攒不出任何东西、`acc` 仍为空，
        // 于是这一帧被整帧吞掉、连 `[DONE]` 处的冲刷都补不回来。
        // 客户端因此永远等不到 stop reason（Qoder 直接判 incomplete_stream
        // 且因「已吐过 tool_call 参数」拒绝重试）：见 `carries_terminal_signal`。
        // `coalesce_reasoning` 关掉时（插件流式路径）reasoning 帧原样透传。
        if self.coalesce_reasoning
            && reasoning.is_some()
            && !other_delta
            && !carries_terminal_signal(&chunk)
        {
            if let Some(text) = reasoning {
                if !text.is_empty() {
                    if self.acc.is_empty() {
                        self.reasoning_batch_id = self.reasoning_batch_id.wrapping_add(1);
                    }
                    self.acc.push_str(&text);
                }
            }
            if self.acc.chars().count() >= REASONING_COALESCE_CHARS {
                out.push(self.coalesced_frame());
                self.acc.clear();
            }
            return;
        }
        // 非纯 reasoning 事件：先冲刷累积，再透传（可回写 model，见模块头）
        //
        // 开头 think 块的剥离在**这里**（而不是更早）：这一段是正文帧唯一的
        // 下发出口，放在这里就不可能出现「某条分支漏剥」。判定的结果是三态，
        // 见 `strip_content`。
        let frame = match self.strip_content(&chunk, delta) {
            Strip::Keep => self.rewritten_frame(line, &chunk, None),
            // 还在判定、且这一帧除了正文什么都没有 → 整帧压住（半截标签不能漏）
            Strip::Hold => return,
            Strip::Replace(text) => self.rewritten_frame(line, &chunk, Some(&text)),
        };
        if !self.acc.is_empty() {
            out.push(self.coalesced_frame());
            self.acc.clear();
        }
        out.push(frame);
    }

    /// 开头 think 块的剥离判定（只在 `strip_leading_think` 打开时生效）。
    ///
    /// 三态而不是 `Option`：`Hold` 与 `Replace("")` 的区别是**整帧还要不要**。
    /// 一个只剩正文的分片压住时整帧不发；带 `role` / `finish_reason` / `usage`
    /// 的分片必须留下骨架（那些字段客户端只能从这一帧拿到）。
    fn strip_content(&mut self, chunk: &Value, delta: Option<&Value>) -> Strip {
        if !self.strip_leading_think {
            return Strip::Keep;
        }
        let Some(text) = delta
            .and_then(|delta| delta.get("content"))
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
        else {
            // 非字符串正文（多模态分片等）不动：标签剥离只对文本有意义
            return Strip::Keep;
        };
        let released = self.think_filter.push(text);
        if !self.think_filter.is_done() {
            return if has_payload_beyond_content(chunk, delta) {
                Strip::Replace(String::new())
            } else {
                Strip::Hold
            };
        }
        // 判定完毕：正文没变（首帧不是标签）就原样透传，保住上游字节
        if released == text {
            Strip::Keep
        } else {
            Strip::Replace(released)
        }
    }

    /// 透传一帧，必要时改写 `model`（和/或 `delta.content`），并把非法的
    /// `choices[].finish_reason == ""` 归一为 OpenAI 规范要求的 `null`。
    ///
    /// ── 为什么只改这几处、不做别的 ─────────────────────────────
    /// 回写是**客户端可见语义**的修正（客户端按自己给的名字识别响应），
    /// 开头 think 块的剥离同理（客户端不认那些标签）；`finish_reason` 在 OpenAI
    /// 协议里是 nullable enum，`""` 是非法值，严格校验的客户端（如 Qoder）会直接
    /// 整轮报错中断，且网关自身读取时也把 `""` 等价于 `null`。帧里的其它字段一律
    /// 原样透传 —— 上游的异常/噪声字段（空 tool_calls 数组之类）即便看起来
    /// 像是 bug，也不该由网关擅自删除，那会让「代理看到的内容」与「上游发的」
    /// 出现无从解释的差异。都不需要改时返回**原行的字节**，透传逐字节不变。
    ///
    /// `content` 为 `Some` 时把 `choices[0].delta.content` 换成它；`None` 则不做
    /// 内容改写。所有改写走**同一次**克隆 + 序列化：分开做会对同一帧序列化
    /// 两遍，第二遍还会把第一遍的结果当成上游原文再解析一次。
    /// 序列化用 `serde_json::to_string`（紧凑、无空格），与源实现
    /// `JSON.stringify(parsed)` 同形；失败时退回原行（宁可少一次改写，
    /// 也不要下发一条拼坏的帧）。
    fn rewritten_frame(&self, line: &str, chunk: &Value, content: Option<&str>) -> Frame {
        let Some(object) = chunk.as_object() else {
            return plain_frame(line);
        };
        // 上游没带 model 时**不补**：源实现同样只在 `'model' in parsed` 时才改写
        // （补一个客户端自己会填的字段没有意义，反而给「上游到底回了什么」加噪音）
        let rewrite_to = self.rewrite.as_ref().filter(|rewrite| {
            object.contains_key("model")
                && object.get("model").and_then(Value::as_str) != Some(rewrite.requested.as_str())
        });
        let need_finish_reason_fix = object
            .get("choices")
            .and_then(Value::as_array)
            .is_some_and(|choices| {
                choices.iter().any(|choice| {
                    choice
                        .get("finish_reason")
                        .and_then(Value::as_str)
                        .is_some_and(str::is_empty)
                })
            });
        let need_delta_cleanup = object
            .get("choices")
            .and_then(Value::as_array)
            .is_some_and(|choices| {
                choices.iter().any(|choice| {
                    choice
                        .get("delta")
                        .and_then(Value::as_object)
                        .is_some_and(|delta| {
                            delta.iter().any(|(key, value)| is_empty_delta_noise(key, value))
                        })
                })
            });
        if rewrite_to.is_none() && content.is_none() && !need_finish_reason_fix && !need_delta_cleanup {
            return plain_frame(line);
        }
        let mut next = chunk.clone();
        if let Some(rewrite) = rewrite_to {
            if let Some(map) = next.as_object_mut() {
                map.insert(
                    "model".to_string(),
                    Value::String(rewrite.requested.clone()),
                );
            }
        }
        if let Some(text) = content {
            // 结构不是 `choices[0].delta` 时退回原行：宁可少剥一次，也不拼坏帧
            let Some(delta) = next
                .get_mut("choices")
                .and_then(Value::as_array_mut)
                .and_then(|choices| choices.first_mut())
                .and_then(|choice| choice.get_mut("delta"))
                .and_then(Value::as_object_mut)
            else {
                return plain_frame(line);
            };
            delta.insert("content".to_string(), Value::String(text.to_string()));
        }
        if need_finish_reason_fix || need_delta_cleanup {
            if let Some(choices) = next.get_mut("choices").and_then(Value::as_array_mut) {
                for choice in choices {
                    if let Some(choice_map) = choice.as_object_mut() {
                        if need_finish_reason_fix
                            && choice_map
                                .get("finish_reason")
                                .and_then(Value::as_str)
                                .is_some_and(str::is_empty)
                        {
                            choice_map.insert("finish_reason".to_string(), Value::Null);
                        }
                        if need_delta_cleanup {
                            if let Some(delta_map) =
                                choice_map.get_mut("delta").and_then(Value::as_object_mut)
                            {
                                delta_map.retain(|key, value| !is_empty_delta_noise(key, value));
                            }
                        }
                    }
                }
            }
        }
        match serde_json::to_string(&next) {
            Ok(text) => Bytes::from(format!("data: {text}\n\n")),
            Err(_) => plain_frame(line),
        }
    }

    /// 合并帧：`{id, object:'chat.completion.chunk', created, model, choices:[...]}`
    ///
    /// id/created 的兜底文案照抄 Node（`wb-coalesce-<毫秒>` / 当前秒）。
    ///
    /// ── 为什么手写 JSON 文本而不是 `json!` + 序列化 ──────────────
    /// 本项目的 serde_json 未开 `preserve_order`，`Value::Object` 是按键排序的
    /// BTreeMap，序列化出来的成员顺序是 `choices, created, id, model, object`；
    /// 而 Node 的 `JSON.stringify` 保持对象字面量的**书写顺序**。
    /// 两者都是合法 JSON、语义等价，但这是**我们自己拼出来的帧**（不同于
    /// 透传帧 —— 那些是上游原始字节，逐字节不变），完全可以做到与 Node
    /// 完全一致。既然做得到，就让「相同输入 → 相同字节输出」成立，
    /// 客户端/测试做字节比对时不会出现假阳性差异。
    /// 各值用 `serde_json::to_string` 逐个转义，拼出的仍是合法 JSON。
    fn coalesced_frame(&self) -> Frame {
        self.delta_frame("reasoning_content", &self.acc)
    }

    /// 只带一个 delta 成员的帧（`reasoning_content` 合并帧与 `content` 补发帧
    /// 共用同一套 id / created / model 兜底）。`member` 只传本模块的常量字面量。
    fn delta_frame(&self, member: &str, text: &str) -> Frame {
        let fallback_id;
        let id = match &self.meta.id {
            Some(value) if is_truthy(value) => value,
            _ => {
                fallback_id = Value::String(format!("wb-coalesce-{}", logging::now_ms()));
                &fallback_id
            }
        };
        let fallback_created;
        let created = match &self.meta.created {
            Some(value) if is_truthy(value) => value,
            _ => {
                fallback_created = Value::from(logging::now_ms() / 1000);
                &fallback_created
            }
        };
        let fallback_model;
        let model = match &self.meta.model {
            // 配置了回写时，合并帧也用客户端请求的名字（源实现 takeFrame 就是
            // 用 requestedModel 拼这一帧）；未配置回写时沿用上游最近一帧的值
            _ if self.rewrite.is_some() => {
                fallback_model = Value::String(
                    self.rewrite
                        .as_ref()
                        .map(|rewrite| rewrite.requested.clone())
                        .unwrap_or_default(),
                );
                &fallback_model
            }
            Some(value) if is_truthy(value) => value,
            _ => {
                fallback_model = Value::String(String::new());
                &fallback_model
            }
        };
        // 逐个值做 JSON 编码（字符串会带引号并转义，数字/布尔/null 原样）
        let encode =
            |value: &Value| serde_json::to_string(value).unwrap_or_else(|_| "null".to_string());
        let text = serde_json::to_string(text).unwrap_or_else(|_| "null".to_string());
        Bytes::from(format!(
            "data: {{\"id\":{},\"object\":\"chat.completion.chunk\",\"created\":{},\"model\":{},\"choices\":[{{\"index\":0,\"delta\":{{\"{}\":{}}},\"finish_reason\":null}}]}}\n\n",
            encode(id),
            encode(created),
            encode(model),
            member,
            text,
        ))
    }
}

/// 一帧 SSE：`data: <JSON>\n\n`（Node 的 sseFrame）
pub fn sse_frame(value: &Value) -> Frame {
    let text = serde_json::to_string(value).unwrap_or_else(|_| "{}".to_string());
    Bytes::from(format!("data: {text}\n\n"))
}

/// 非 `data:` 行的透传形态：原样 + `\n\n`（Node: `line + '\n\n'`）
fn plain_frame(line: &str) -> Frame {
    Bytes::from(format!("{line}\n\n"))
}

/// 开头 think 块剥离对**一帧**的判定结果（见 `ReasoningCoalescer::strip_content`）
enum Strip {
    /// 不动这一帧（开关关着 / 没有正文 / 判定结果是「不是标签」）
    Keep,
    /// 整帧压住（还在判定，且这一帧除了正文没有别的载荷）
    Hold,
    /// 用新正文重发这一帧
    Replace(String),
}

/// 这一帧除了 `delta.content` 之外还有没有别的载荷。
///
/// 用来决定「判定期间能不能整帧丢弃」：`role` / `tool_calls` /
/// `finish_reason` / `usage` 这些客户端只能从这一帧拿到，丢了就是协议破损。
/// 收尾/统计/错误的判定复用 [`carries_terminal_signal`]，不在这里抄第二份。
fn has_payload_beyond_content(chunk: &Value, delta: Option<&Value>) -> bool {
    if carries_terminal_signal(chunk) {
        return true;
    }
    let Some(delta) = delta.and_then(Value::as_object) else {
        return true;
    };
    delta.keys().any(|key| key != "content")
}

/// `delta.function_call` 是否携带有效调用信息。
///
/// WorkBuddy 等上游在无工具调用的流式帧里会下发空对象
/// `{"arguments":"","name":""}` 而非 `null`，下游严格客户端会把非空对象
/// 误判为工具调用；`is_truthy` 对任意 `Value::Object` 恒为真，也会导致
/// reasoning 攒批和保活换行丢弃全部失效。
fn has_function_call(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Object(map) => map.values().any(is_truthy),
        other => is_truthy(other),
    }
}

/// `delta` 中应省略的空噪音字段（避免污染严格遵循 OpenAI 流式语义的客户端）
fn is_empty_delta_noise(key: &str, value: &Value) -> bool {
    match key {
        "function_call" => !has_function_call(value),
        "tool_calls" => value.is_null() || value.as_array().is_some_and(Vec::is_empty),
        "refusal" => value.is_null() || value.as_str().is_some_and(str::is_empty),
        "extra_fields" => value.is_null(),
        _ => false,
    }
}

/// 真值判定（Node 里这一串 `if (chunkObj.id)` 都是真值判定）
fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().map(|item| item != 0.0).unwrap_or(false),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn raw(value: Value) -> String {
        format!(
            "data: {}\n\n",
            serde_json::to_string(&value).expect("测试里的帧必须是合法 JSON")
        )
    }

    /// 上游（WorkBuddy）形态的一帧：带 usage:null 与 finish_reason 两个尾巴字段，
    /// 与真实流里的样子对齐 —— 判据依赖这两处，测试不能给一个过于干净的形状。
    fn frame(delta: Value) -> String {
        raw(json!({
            "id": "cmb-1",
            "object": "chat.completion.chunk",
            "created": 1_700_000_000,
            "model": "deepseek-v4.1-flash",
            "choices": [{"index": 0, "delta": delta, "finish_reason": null}],
            "usage": Value::Null,
        }))
    }

    fn coalescer(strip: bool) -> ReasoningCoalescer {
        ReasoningCoalescer::new().with_policy(FramePolicy {
            rewrite: None,
            strip_newline_chunks: strip,
            ..Default::default()
        })
    }

    fn feed(coalescer: &mut ReasoningCoalescer, text: &str) -> String {
        coalescer
            .push(text.as_bytes())
            .iter()
            .map(|frame| String::from_utf8_lossy(frame).to_string())
            .collect()
    }

    #[test]
    fn a_newline_only_chunk_passes_through_when_the_policy_is_off() {
        let keepalive = frame(json!({"content": "\n"}));
        let mut off = coalescer(false);
        let out = feed(&mut off, &keepalive);
        // 关着时是逐字节透传：整帧原样出去
        assert_eq!(out, keepalive, "关着时帧的字节必须一模一样");
        assert!(
            out.contains("\"content\":\"\\n\""),
            "关着时不能动这一帧: {out}"
        );
    }

    #[test]
    fn a_newline_only_chunk_is_dropped_when_the_policy_is_on() {
        let mut on = coalescer(true);
        assert!(feed(&mut on, &frame(json!({"content": "\n"}))).is_empty());
        assert!(feed(&mut on, &frame(json!({"content": "\n\n\n"}))).is_empty());
        assert!(feed(&mut on, &frame(json!({"content": "\r\n"}))).is_empty());
    }

    #[test]
    fn autoclaw_shape_is_dropped_too_role_included() {
        // 本家每一帧都带 `role:"assistant"`，且没有 `finish_reason` 键 ——
        // role 若算「有别的有效载荷」，这一家一条都丢不掉（见判据的说明）。
        let dropped = raw(json!({
            "id": "20260927001447d076",
            "created": 1_790_439_287,
            "object": "chat.completion.chunk",
            "model": "glm-5.3-flash",
            "choices": [{"index": 0, "delta": {"role": "assistant", "content": "\n"}}],
        }));
        let mut on = coalescer(true);
        assert!(feed(&mut on, &dropped).is_empty());
        let mut off = coalescer(false);
        assert!(!feed(&mut off, &dropped).is_empty());
    }

    #[test]
    fn a_dropped_keepalive_does_not_flush_the_reasoning_accumulator() {
        let reasoning = frame(json!({"reasoning_content": "abc"}));
        let keepalive = frame(json!({"content": "\n"}));
        let mut on = coalescer(true);
        let mut out = feed(&mut on, &reasoning);
        out.push_str(&feed(&mut on, &keepalive));
        assert!(
            out.is_empty(),
            "纯噪声帧既不该下发，也不该把攒了一半的思考结掉: {out}"
        );
        // 关掉时它是普通的「非 reasoning 事件」，照旧会冲刷 —— 这条对照证明
        // 开启丢弃确实改变了这一帧的处理路径，而不是一直如此
        let mut off = coalescer(false);
        let mut out_off = feed(&mut off, &reasoning);
        out_off.push_str(&feed(&mut off, &keepalive));
        assert!(
            out_off.contains("reasoning_content"),
            "关着时应先冲刷思考帧: {out_off}"
        );
    }

    #[test]
    fn terminal_usage_and_error_frames_are_never_dropped() {
        let cases = vec![
            // 终端帧：丢了客户端就等不到收尾
            json!({"choices": [{"index": 0, "delta": {"content": "\n"}, "finish_reason": "stop"}]}),
            // usage 帧：丢了统计少一条
            json!({"choices": [{"index": 0, "delta": {"content": "\n"}}], "usage": {"total_tokens": 3}}),
            // 流内错误帧
            json!({"error": {"message": "\n"}, "choices": [{"index": 0, "delta": {"content": "\n"}}]}),
        ];
        for case in cases {
            let mut on = coalescer(true);
            let text = raw(case.clone());
            let out = feed(&mut on, &text);
            assert!(!out.is_empty(), "这类帧绝不能被当成保活噪声丢掉: {case}");
            assert_eq!(out, text, "保留时原样透传: {case}");
        }
    }

    #[test]
    fn text_bearing_frames_are_untouched_by_the_strip() {
        let mut on = coalescer(true);
        for delta in [
            json!({"content": " real"}),
            json!({"content": ".\n\n"}),
            json!({"content": "\n \n"}),
            json!({"content": "端"}),
        ] {
            let text = frame(delta.clone());
            assert_eq!(feed(&mut on, &text), text, "带正文的帧要逐字透传: {delta}");
        }
    }

    /// 生产抓包（NAS `request_raw` 的下发字节，WorkBuddy 的
    /// `deepseek-v4.1-flash`，请求 id `185d8dbf…`）里连续七帧的**原样字节**：
    /// 上游把保活换行夹在正文分片之间。最后一帧 `":\n"` 是「真文本 + 换行」，
    /// 一起丢掉就会把冒号也吞了 —— 这条测试锁住判据的边界。
    const CAPTURED: [&str; 7] = [
        r#"data: {"id":"cmb-22097200b9bf11f1a8cfb69a5c373198","model":"deepseek-v4.1-flash","object":"chat.completion.chunk","created":1790436599,"choices":[{"index":0,"delta":{"content":"A","reasoning_content":"","function_call":null,"refusal":"","tool_calls":[],"extra_fields":null},"logprobs":null,"finish_reason":""}],"usage":null}"#,
        r#"data: {"id":"cmb-22097200b9bf11f1a8cfb69a5c373198","model":"deepseek-v4.1-flash","object":"chat.completion.chunk","created":1790436599,"choices":[{"index":0,"delta":{"content":"\n","reasoning_content":"","function_call":null,"refusal":"","tool_calls":[],"extra_fields":null},"logprobs":null,"finish_reason":""}],"usage":null}"#,
        r#"data: {"id":"cmb-22097200b9bf11f1a8cfb69a5c373198","model":"deepseek-v4.1-flash","object":"chat.completion.chunk","created":1790436599,"choices":[{"index":0,"delta":{"content":" real","reasoning_content":"","function_call":null,"refusal":"","tool_calls":[],"extra_fields":null},"logprobs":null,"finish_reason":""}],"usage":null}"#,
        r#"data: {"id":"cmb-22097200b9bf11f1a8cfb69a5c373198","model":"deepseek-v4.1-flash","object":"chat.completion.chunk","created":1790436599,"choices":[{"index":0,"delta":{"content":"\n","reasoning_content":"","function_call":null,"refusal":"","tool_calls":[],"extra_fields":null},"logprobs":null,"finish_reason":""}],"usage":null}"#,
        r#"data: {"id":"cmb-22097200b9bf11f1a8cfb69a5c373198","model":"deepseek-v4.1-flash","object":"chat.completion.chunk","created":1790436599,"choices":[{"index":0,"delta":{"content":" finding","reasoning_content":"","function_call":null,"refusal":"","tool_calls":[],"extra_fields":null},"logprobs":null,"finish_reason":""}],"usage":null}"#,
        r#"data: {"id":"cmb-22097200b9bf11f1a8cfb69a5c373198","model":"deepseek-v4.1-flash","object":"chat.completion.chunk","created":1790436599,"choices":[{"index":0,"delta":{"content":"\n","reasoning_content":"","function_call":null,"refusal":"","tool_calls":[],"extra_fields":null},"logprobs":null,"finish_reason":""}],"usage":null}"#,
        r#"data: {"id":"cmb-22097200b9bf11f1a8cfb69a5c373198","model":"deepseek-v4.1-flash","object":"chat.completion.chunk","created":1790436599,"choices":[{"index":0,"delta":{"content":":\n","reasoning_content":"","function_call":null,"refusal":"","tool_calls":[],"extra_fields":null},"logprobs":null,"finish_reason":""}],"usage":null}"#,
    ];

    fn normalized_captured(line: &str) -> String {
        let json_part = line.strip_prefix("data: ").expect("CAPTURED 应为 data: 行");
        let mut value: Value = serde_json::from_str(json_part).expect("CAPTURED 应为合法 JSON");
        if let Some(choices) = value.get_mut("choices").and_then(Value::as_array_mut) {
            for choice in choices {
                if let Some(map) = choice.as_object_mut() {
                    if map
                        .get("finish_reason")
                        .and_then(Value::as_str)
                        .is_some_and(str::is_empty)
                    {
                        map.insert("finish_reason".to_string(), Value::Null);
                    }
                    if let Some(delta_map) = map.get_mut("delta").and_then(Value::as_object_mut) {
                        delta_map.retain(|key, value| !is_empty_delta_noise(key, value));
                    }
                }
            }
        }
        format!("data: {}\n\n", serde_json::to_string(&value).expect("重新序列化失败"))
    }

    #[test]
    fn a_replayed_production_stream_keeps_only_the_text_bearing_frames() {
        let stream: String = CAPTURED.iter().map(|line| format!("{line}\n\n")).collect();
        let normalized_all: String = CAPTURED.iter().map(|line| normalized_captured(line)).collect();
        let text_bearing: Vec<String> = vec![0, 2, 4, 6]
            .into_iter()
            .map(|index| normalized_captured(CAPTURED[index]))
            .collect();

        // 开启：只留带正文的四帧，并将非法的 finish_reason:"" 归一为 null
        let mut on = coalescer(true);
        let dropped = feed(&mut on, &stream);
        assert_eq!(dropped, text_bearing.concat(), "开启时应当只留下带正文的帧");

        // 关闭：七帧全部保留（仅将非法的 finish_reason:"" 归一为 null）
        let mut off = coalescer(false);
        assert_eq!(feed(&mut off, &stream), normalized_all, "关掉时应保留全部七帧并归一空 finish_reason");

        // 客户端拼出来的正文（两种开关对照）
        let content_of = |text: &str| -> String {
            text.split("\n")
                .filter_map(|line| line.strip_prefix("data: "))
                .filter_map(|data| serde_json::from_str::<Value>(data).ok())
                .filter_map(|chunk| {
                    chunk
                        .get("choices")?
                        .get(0)?
                        .get("delta")?
                        .get("content")?
                        .as_str()
                        .map(str::to_string)
                })
                .collect()
        };
        assert_eq!(content_of(&dropped), "A real finding:\n");
        assert_eq!(content_of(&stream), "A\n real\n finding\n:\n");
    }

    #[test]
    fn the_predicate_requires_every_signal_to_be_empty() {
        assert!(is_newline_keepalive(
            &json!({"choices": [{"delta": {"content": "\n"}}]})
        ));
        assert!(!is_newline_keepalive(
            &json!({"choices": [{"delta": {"content": "\n "}}]})
        ));
        assert!(!is_newline_keepalive(
            &json!({"choices": [{"delta": {"content": ""}}]})
        ));
        assert!(!is_newline_keepalive(
            &json!({"choices": [{"delta": {"content": 7}}]})
        ));
        assert!(!is_newline_keepalive(&json!({"choices": [{"delta": {}}]})));
        assert!(!is_newline_keepalive(&json!({"choices": []})));
        assert!(!is_newline_keepalive(
            &json!({"choices": [{"delta": {"content": "\n"}, "finish_reason": "length"}]})
        ));
        assert!(!is_newline_keepalive(
            &json!({"choices": [{"delta": {"content": "\n", "reasoning_content": "x"}}]})
        ));
        assert!(!is_newline_keepalive(
            &json!({"choices": [{"delta": {"content": "\n", "tool_calls": [{"index": 0}]}}]})
        ));
        assert!(!is_newline_keepalive(
            &json!({"choices": [{"delta": {"content": "\n", "function_call": {"name": "x"}}}]})
        ));
        assert!(!is_newline_keepalive(&Value::Null));
        assert!(!is_newline_keepalive(&json!("")));
    }

    /// 装配规则本身：**能力位 × 开关**，两位都真才丢。
    ///
    /// 三条断言各自对应一个会被搞反的方向 ——
    ///   - `declared=false, switch=true` ⇒ 不丢：开关只能收窄不能扩张，
    ///     否则"改一个部署参数"就会动到一家没实测过的上游的下发字节；
    ///   - `declared=true, switch=false` ⇒ 不丢：默认态（也是关掉时的态），
    ///     见下面那条端到端字节对照；
    ///   - 两位都真 ⇒ 丢。
    #[test]
    fn the_strip_needs_both_the_capability_bit_and_the_switch() {
        let rewrite = Some(ModelRewrite {
            requested: "m".to_string(),
        });
        assert!(
            !FramePolicy::assembled(rewrite.clone(), false, true, false).strip_newline_chunks,
            "开关不能替一家没声明能力位的提供商开始丢帧"
        );
        assert!(
            !FramePolicy::assembled(rewrite.clone(), true, false, false).strip_newline_chunks,
            "开关关着时，声明了能力位的那两家也不动字节"
        );
        assert!(FramePolicy::assembled(rewrite.clone(), true, true, false).strip_newline_chunks);
        // 开关只管丢弃那一项，model 回写不受它影响（两者是两回事）
        let policy = FramePolicy::assembled(rewrite, true, false, false);
        assert_eq!(
            policy.rewrite.map(|value| value.requested).as_deref(),
            Some("m")
        );
    }

    /// 端到端一条：**能力位开着、开关关着**时，那条生产脏流要逐字节原样出去。
    ///
    /// 这条是"默认零影响"的证据，不是上面那条纯函数的重复：它走的是真实状态机
    /// （`ReasoningCoalescer::push`），万一将来丢弃动作被挪到别处（比如挪到
    /// reasoning 累积之前），纯函数的断言还会绿，而这条会红。
    #[test]
    fn a_capable_provider_with_the_switch_off_still_streams_byte_identical_frames() {
        let stream: String = CAPTURED.iter().map(|line| format!("{line}\n\n")).collect();
        let expected: String = CAPTURED.iter().map(|line| normalized_captured(line)).collect();
        let declared_but_switched_off =
            FramePolicy::assembled(None, true, false, false).strip_newline_chunks;
        let mut coalescer = ReasoningCoalescer::new().with_policy(FramePolicy {
            rewrite: None,
            strip_newline_chunks: declared_but_switched_off,
            ..Default::default()
        });
        let out: String = coalescer
            .push(stream.as_bytes())
            .iter()
            .map(|frame| String::from_utf8_lossy(frame).to_string())
            .collect();
        assert_eq!(out, expected, "开关关着时七帧全部保留，仅将非法空 finish_reason 归一为 null");
    }

    #[test]
    fn empty_finish_reason_is_normalized_to_null_while_valid_frames_stay_byte_identical() {
        let mut coalescer = ReasoningCoalescer::new();

        // 非法空串 finish_reason:"" 归一为 null
        let bad = r#"data: {"id":"cmb-1","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":""}]}"#;
        let out = feed(&mut coalescer, &format!("{bad}\n\n"));
        assert!(out.contains(r#""finish_reason":null"#), "空 finish_reason 必须归一为 null: {out}");
        assert!(!out.contains(r#""finish_reason":"""#), "不能残留空串 finish_reason: {out}");

        // 合法的 null / stop 保持逐字节原样透传
        let good_null = frame(json!({"content": "ok"}));
        assert_eq!(feed(&mut coalescer, &good_null), good_null);
        let good_stop = raw(json!({
            "id": "cmb-1",
            "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        }));
        assert_eq!(feed(&mut coalescer, &good_stop), good_stop);
    }

    /// OfficeAce 工具调用流的**收尾帧原样字节**（NAS dev `debug_traffic`，
    /// 请求 `74eeb698…`，上游第 17 帧）：`delta` 里同时有 `content:""` 与
    /// `reasoning_content:""`，终止信息与统计只挂在**这一帧**上。
    fn officeace_terminal_frame() -> String {
        raw(json!({
            "id": "as-92kpqm9s7j",
            "object": "chat.completion.chunk",
            "created": 1_791_906_909_u64,
            "model": "deepseek-v4.1-flash",
            "choices": [{
                "index": 0,
                "delta": {"content": "", "role": "assistant", "reasoning_content": ""},
                "finish_reason": "tool_calls",
                "flag": 0,
            }],
            "usage": {
                "prompt_tokens": 293, "completion_tokens": 48, "total_tokens": 341,
                "completion_tokens_details": {"reasoning_tokens": 11},
            },
            "service_tier": "default",
        }))
    }

    /// 客户端拿不到 stop reason 就会判流不完整（Qoder 直接
    /// `incomplete_stream` 且因已吐过 tool_call 参数而**拒绝重试** ⇒ 整条会话终止）。
    /// 旧实现里这一帧被 reasoning 累积分支当成"纯思考增量"整帧吞掉：
    /// `reasoning_content` 只要**键在**就算思考帧，而空串又攒不出任何东西，
    /// 连 `[DONE]` 处的冲刷都补不回来 —— 这条按上游原字节回放，旧实现必红。
    #[test]
    fn a_terminal_frame_with_an_empty_reasoning_delta_still_reaches_the_client() {
        let terminal = officeace_terminal_frame();
        let mut coalescer = ReasoningCoalescer::new();
        let mut out = feed(&mut coalescer, &terminal);
        out.push_str(&feed(&mut coalescer, "data: [DONE]\n\n"));
        assert!(
            out.contains("\"finish_reason\":\"tool_calls\""),
            "收尾帧不许被累积分支吃掉: {out}"
        );
        assert!(
            out.contains("\"usage\":{"),
            "usage 与终止信息同帧，一起丢了就没处补: {out}"
        );
        assert!(out.contains("data: [DONE]"), "[DONE] 照常透传");

        // 对照：这一帧是**逐字节原样**出去的，没有被改写成"合成的一帧"
        assert!(out.contains(terminal.trim_end()), "保留时原样透传: {out}");
    }

    /// 反对照：真正纯粹的思考增量照旧被累积（改动只放开"带终止/统计信息"那一格，
    /// 没有把透传面扩大成"每帧都原样发"）。
    #[test]
    fn a_pure_reasoning_delta_is_still_absorbed() {
        let mut coalescer = ReasoningCoalescer::new();
        assert!(
            feed(&mut coalescer, &frame(json!({"reasoning_content": "边想"}))).is_empty(),
            "没有终止信息的思考帧仍应攒着"
        );
    }

    /// `carries_terminal_signal` 的三支判据各自单独成立。
    ///
    /// 它是那三样豁免的**唯一**实现（保活与累积两条路径都只调它），所以三支都得能
    /// 被单独钉住：上面那条端到端用例喂的帧**同时**带 `usage` 与 `finish_reason`，
    /// 只覆盖了 usage 那一支 —— `finish_reason` 单独一支与 `error` 一支此前无人钉。
    #[test]
    fn the_terminal_signal_predicate_answers_each_clause_on_its_own() {
        // finish_reason 单独一支（没有 usage）：真值算命中
        assert!(carries_terminal_signal(&json!({
            "choices": [{"delta": {"content": ""}, "finish_reason": "stop"}],
        })));
        // 假值形态一律不算：null / 空串（判据是 is_truthy，不是「键在不在」）
        assert!(!carries_terminal_signal(&json!({
            "choices": [{"delta": {"content": ""}, "finish_reason": Value::Null}],
        })));
        assert!(!carries_terminal_signal(&json!({
            "choices": [{"delta": {"content": ""}, "finish_reason": ""}],
        })));
        // usage 单独一支：非 null 算命中，null 与整键缺失都不算
        assert!(carries_terminal_signal(
            &json!({"usage": {"prompt_tokens": 1}})
        ));
        assert!(!carries_terminal_signal(&json!({"usage": Value::Null})));
        assert!(!carries_terminal_signal(&json!({})));
        // error 那一支：流内错误帧一律不许被按形状丢弃
        assert!(carries_terminal_signal(
            &json!({"error": {"message": "boom"}})
        ));
        // 非对象载荷不该被误判成命中
        assert!(!carries_terminal_signal(&json!([1, 2])));
        assert!(!carries_terminal_signal(&json!("data")));
    }

    /// 流内错误帧**带着一个空思考增量**时，不许被 reasoning 累积分支整帧吞掉。
    ///
    /// 这是把两份同源判据合并成一处之后收紧的那一格：保活路径一直护着 `error`，
    /// 而累积分支此前没有 —— 一个既带 `error`、`choices[0].delta` 里又有个空
    /// `reasoning_content` 的帧会被当成"纯思考增量"吞掉，故障从此静默。
    #[test]
    fn an_error_frame_with_an_empty_reasoning_delta_is_not_absorbed() {
        let mut coalescer = ReasoningCoalescer::new();
        let error_frame = raw(json!({
            "error": {"message": "upstream exploded", "type": "server_error"},
            "choices": [{
                "index": 0,
                "delta": {"content": "", "reasoning_content": ""},
                "finish_reason": Value::Null,
            }],
        }));
        let out = feed(&mut coalescer, &error_frame);
        assert!(out.contains("upstream exploded"), "错误帧必须下发: {out}");
    }

    /// 攒了一半的思考在前、终止帧在后：顺序不能颠倒（客户端会先把思考当正文），
    /// 且终止帧之后 `acc` 必须已清空、不再补一帧空的 reasoning。
    #[test]
    fn the_accumulated_reasoning_is_flushed_before_the_terminal_frame() {
        let terminal = officeace_terminal_frame();
        let mut coalescer = ReasoningCoalescer::new();
        let mut out = feed(
            &mut coalescer,
            &frame(json!({"reasoning_content": "先想一句"})),
        );
        assert!(out.is_empty(), "还没到阈值时不该下发");
        out.push_str(&feed(&mut coalescer, &terminal));
        let reasoning_at = out
            .find("先想一句")
            .expect("攒着的思考应在终止帧之前被冲刷出去");
        let terminal_at = out
            .find("\"finish_reason\":\"tool_calls\"")
            .expect("终止帧要下发");
        assert!(
            reasoning_at < terminal_at,
            "顺序：思考在前、终止帧在后: {out}"
        );
        assert!(
            feed(&mut coalescer, "data: [DONE]\n\n").trim() == "data: [DONE]",
            "acc 已清空，[DONE] 处不该再补一帧空的思考"
        );
    }

    /// 自定义家的策略构造：per-provider 的 think 开关必须真的进 `FramePolicy`。
    ///
    /// 回归锁定：反例（改造前）是自定义家 4 处调用点全走 `with_rewrite`，
    /// 那个构造器硬编码 `strip_leading_think: false` —— 用户配了
    /// `stripLeadingThink: true` 拿到 `Ok(())`，转发时却完全不生效。
    #[test]
    fn custom_provider_policy_honors_the_think_switch() {
        let on = FramePolicy::with_rewrite_and_think(None, true);
        assert!(on.strip_leading_think, "开了就必须进策略");
        let off = FramePolicy::with_rewrite_and_think(None, false);
        assert!(!off.strip_leading_think);
        // 既有保守语义不变：只带 model 回写时两项改写都关
        let conservative = FramePolicy::with_rewrite(None);
        assert!(!conservative.strip_leading_think);
        assert!(!conservative.strip_newline_chunks);
        // think 开关不顺手打开保活换行的丢弃（那是另一项实测过的取舍）
        assert!(!on.strip_newline_chunks);
    }

    /// 自定义家的开关必须真的**驱动剥离**，而不只是写进结构体字段：
    /// 只断言 `on.strip_leading_think == true` 的话，把状态机里的读取删掉
    /// 也照样绿。
    #[test]
    fn a_custom_provider_policy_actually_strips_when_the_switch_is_on() {
        let rewrite = Some(ModelRewrite {
            requested: "mine".to_string(),
        });
        let mut on = ReasoningCoalescer::new()
            .with_policy(FramePolicy::with_rewrite_and_think(rewrite.clone(), true));
        let out = feed(
            &mut on,
            &frame(json!({"content": "<think>x</think>answer"})),
        );
        assert!(
            out.contains(r#""content":"answer""#),
            "开关开着必须剥掉标签: {out}"
        );
        assert!(
            out.contains(r#""model":"mine""#),
            "model 回写必须同时生效: {out}"
        );
        let mut off = ReasoningCoalescer::new()
            .with_policy(FramePolicy::with_rewrite_and_think(rewrite, false));
        let out = feed(
            &mut off,
            &frame(json!({"content": "<think>x</think>answer"})),
        );
        assert!(out.contains("<think>"), "开关关着时标签必须原样保留: {out}");
        assert!(
            out.contains(r#""model":"mine""#),
            "关掉剥离不影响 model 回写: {out}"
        );
    }

    /// 开关关着（默认态）时，正文里的 think 标签**逐字节**原样下发。
    #[test]
    fn leading_think_strip_is_off_by_default_and_leaves_bytes_alone() {
        let stream = frame(json!({"content": "<think>x</think>answer"}));
        let mut coalescer = ReasoningCoalescer::new();
        assert_eq!(feed(&mut coalescer, &stream), stream, "默认态必须逐字透传");
    }

    /// R21：插件申报了 `capabilities.think_strip` 时，核心通用路径不得二次剥离。
    ///
    /// 反例（去掉 `assembled_for_plugin` 里的 `&& !think_strip`）：开关开着、
    /// 插件又已经剥过，正文里恰好以 `<think>` 开头的普通内容会被核心当成
    /// 标签块吞掉。
    #[test]
    fn a_plugin_that_declares_think_strip_is_not_stripped_again() {
        let policy = FramePolicy::assembled_for_plugin(None, false, false, true, true);
        assert!(policy.think_strip, "插件声明的能力位要留在策略里");
        assert!(
            !policy.strip_leading_think,
            "插件已剥过，核心必须关掉这一层"
        );
        let mut coalescer = ReasoningCoalescer::new().with_policy(policy);
        let input = frame(json!({"content": "<think>kept by plugin</think>answer"}));
        assert_eq!(
            feed(&mut coalescer, &input),
            input,
            "插件申报 think_strip 后，核心必须逐字透传: {input}"
        );
    }

    /// 没申报 `capabilities.think_strip` 的插件仍走核心通用剥离（开关打开时）。
    #[test]
    fn a_plugin_without_the_capability_still_uses_core_stripping() {
        let policy = FramePolicy::assembled_for_plugin(None, false, false, true, false);
        assert!(!policy.think_strip);
        assert!(policy.strip_leading_think, "没申报能力位就按开关执行");
        let mut coalescer = ReasoningCoalescer::new().with_policy(policy);
        let out = feed(
            &mut coalescer,
            &frame(json!({"content": "<think>x</think>answer"})),
        );
        assert!(
            out.contains(r#""content":"answer""#),
            "核心应剥掉开头块: {out}"
        );
        assert!(!out.contains("<think>"), "标签不能残留: {out}");
    }

    /// 流式路径的开头标签剥离，且跨帧（`<thi` + `nk>`）不残留半截标签。
    #[test]
    fn leading_think_strip_removes_the_tag_across_frames() {
        let mut coalescer = ReasoningCoalescer::new().with_policy(FramePolicy {
            strip_leading_think: true,
            ..Default::default()
        });
        let first = feed(&mut coalescer, &frame(json!({"content": "<thi"})));
        assert_eq!(first, "", "半截标签不能漏出去");
        let second = feed(
            &mut coalescer,
            &frame(json!({"content": "nk>x</think>answer"})),
        );
        assert!(
            second.contains(r#""content":"answer""#),
            "剥完标签后正文要完整下发: {second}"
        );
        assert!(!second.contains("<thi"), "不能有标签残留: {second}");
        // 判定完毕后后续正文原样透传
        let third = frame(json!({"content": "more"}));
        assert_eq!(feed(&mut coalescer, &third), third, "判定完毕后逐字透传");
    }

    /// 判定期间撞上收尾帧：正文可以被压住，但 `finish_reason` 必须留下 ——
    /// 客户端只从这一帧拿 stop reason，吞掉就是「流不完整」。
    #[test]
    fn a_terminal_signal_survives_while_the_tag_is_still_open() {
        let mut coalescer = ReasoningCoalescer::new().with_policy(FramePolicy {
            strip_leading_think: true,
            ..Default::default()
        });
        let out = feed(
            &mut coalescer,
            &raw(json!({
                "id": "c1",
                "model": "m",
                "created": 1,
                "choices": [{
                    "index": 0,
                    "delta": {"content": "<thi"},
                    "finish_reason": "stop",
                }],
            })),
        );
        assert!(
            out.contains(r#""finish_reason":"stop""#),
            "收尾信号不能被剥离逻辑吞掉: {out}"
        );
        assert!(!out.contains("<thi"), "半截标签仍不能漏出去: {out}");
    }

    /// 单行上限的边界（`protocol::MAX_LINE_BYTES`）：跨 chunk 滞留的半行**恰好**等于
    /// 上限时不算超限。分两片送、全程不带换行，补上换行后它是一条完整的非 `data:`
    /// 行（原样透传），紧随其后的正常帧照常下发 —— 上限只拦「超了」，不能把贴着
    /// 上限的合法流一并拦掉。
    #[test]
    fn coalescer_passes_a_half_line_at_exactly_the_line_buffer_limit() {
        use crate::server::core::protocol::MAX_LINE_BYTES;
        let mut coalescer = ReasoningCoalescer::new();
        let head = frame(json!({ "content": "甲" }));
        assert_eq!(
            feed(&mut coalescer, &head),
            head,
            "半行之前的那一帧照常透传"
        );
        let half = vec![b'a'; MAX_LINE_BYTES];
        assert!(coalescer.push(&half[..MAX_LINE_BYTES / 2]).is_empty());
        assert!(
            coalescer.push(&half[MAX_LINE_BYTES / 2..]).is_empty(),
            "不带换行的半行不产出帧"
        );
        let tail = frame(json!({ "content": "乙" }));
        let out = feed(&mut coalescer, &format!("\n\n{tail}"));
        assert!(
            out.ends_with(tail.as_str()),
            "半行恰好等于上限：补上换行后，后面的帧照常下发"
        );
    }

    /// 半行超过上限：这条流已被判定为失败，超限的那一行**不再下发** —— 既不整行
    /// 透传、也不截断后继续解析。上游后来补上的换行与 `[DONE]` 一并作废，什么都不产出。
    #[test]
    fn coalescer_drops_an_oversized_half_line_at_the_line_buffer_limit() {
        use crate::server::core::protocol::MAX_LINE_BYTES;
        let mut coalescer = ReasoningCoalescer::new();
        let oversized = vec![b'a'; MAX_LINE_BYTES + 1];
        assert!(coalescer.push(&oversized).is_empty());
        assert!(
            coalescer.push(b"data: [DONE]\n\n").is_empty(),
            "超限之后上游补上的换行与后续帧都不该再下发"
        );
    }

    #[test]
    fn coalescer_preserves_frame_bytes_for_mixed_utf8() {
        let mut coalescer = ReasoningCoalescer::new();
        // 汉字被 TCP 分片切成两半：按字节缓冲，完整后按合法 UTF-8 解析并合并
        let reasoning = r#"data: {"id":"c1","model":"m","created":1,"choices":[{"index":0,"delta":{"reasoning_content":"思考"}}]}"#;
        let split = reasoning.find('思').unwrap() + 1;
        let mut rest = reasoning.as_bytes()[split..].to_vec();
        rest.push(b'\n');
        assert!(coalescer.push(&reasoning.as_bytes()[..split]).is_empty());
        assert!(coalescer.push(&rest).is_empty());
        let frame = coalescer.flush_reasoning().expect("应冲刷合并后的思考帧");
        let text = String::from_utf8(frame.to_vec()).expect("合并帧必须是合法 UTF-8");
        assert_eq!(
            text,
            "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"思考\"},\"finish_reason\":null}]}\n\n"
        );

        // 非法 UTF-8 字节：按替换字符解码后原样透传，不丢异常帧
        let invalid = coalescer.push(b"data: {\"bad\":\"\xff\"}\n");
        assert_eq!(invalid.len(), 1);
        assert_eq!(
            invalid[0].as_ref(),
            b"data: {\"bad\":\"\xef\xbf\xbd\"}\n\n",
            "非法 UTF-8 行应按 U+FFFD 解码后原样透传"
        );

        // 同一次 push 混合非 data 行、空行与 data 行
        let out = coalescer.push(b": keepalive\n\ndata: [DONE]\n");
        let frames: Vec<&[u8]> = out.iter().map(|frame| frame.as_ref()).collect();
        assert_eq!(
            frames,
            vec![b": keepalive\n\n".as_slice(), b"data: [DONE]\n\n".as_slice()]
        );
    }
}
