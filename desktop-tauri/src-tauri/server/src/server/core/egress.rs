//! 出网统一入口：按出口缓存 wreq Client + 出口连通性测试。
//!
//! 对照 Node 版 src/workbuddy-proxy.mjs 的 `dispatchFor` / `createDispatcher` /
//! `proxyFetch` / `testProxyConnectivity` 四块。
//!
//! ── 为什么需要缓存 Client ───────────────────────────────────
//! Node 版用 undici 的 dispatcher 缓存：每个出口一个 dispatcher（内含连接池），
//! 否则每个请求都要**重新和代理建一条 TCP 连接**，SSE 长连接场景下开销很直观。
//! wreq 的等价物是 `Client`：`Client` 内部自带连接池，因此「一个出口一个
//! Client」就是「一个出口一个连接池」。
//!
//! ── 超时旋钮的映射（重要：Node 与 wreq 不是一一对应）──────
//! Node 版（undici）给的是三个**传输层**超时：
//!   connectTimeout: 30s     TCP 建连（含到代理的那一段）
//!   headersTimeout: 600s    建连完成 → 收到响应头
//!   bodyTimeout:    0       响应体读取**不限时**（SSE 长连接靠调用方的 signal 控制）
//!
//! wreq 只有两个旋钮，且语义不同：
//!   connect_timeout             ← 对应 undici 的 connectTimeout（同语义，直接映射），
//!                                 值来自设置页「请求超时 → 连接中超时」
//!   read_timeout                ← 每个读取操作之间的传输层后备：它作用于**每一次**
//!                                 read（收到头、以及之后每一段 body），每次成功读取后
//!                                 重新计时。值取「等待响应超时」与「流式空闲超时」
//!                                 两者的大者（`TimeoutSettings::read_timeout_backstop_ms`），
//!                                 保证它不会成为哪个旋钮的隐藏天花板。
//!   **不用 `.timeout()`（总超时）**：那会让 SSE 长连接在固定时刻被无条件掐断，
//!   而 Node 版明确是 `bodyTimeout: 0`（不限时）。
//!   → 与 Node 的差异：body 数据块的间隔被限制在「流空闲」设置内（Node 是完全不限时）。
//!     这个差异是**有意的**：SSE 心跳通常 15-30 秒一次，长时间没有任何数据
//!     说明连接已经僵死，此时断开比无限挂着更有用。
//!
//! 四个阶段真正的判定在转发层自己的计时器上（连接除外，它只能用建 Client
//! 时的旋钮）：等待响应头在 `upstream::request`、流空闲在 `upstream::ForwardStream`、
//! 非流式总预算在 `upstream::aggregate`。这里的两项只是传输层兜底。
//!
//! ── 缓存淘汰 ────────────────────────────────────────────────
//! Node 版：`MAX_DISPATCHERS = 24`，超出时关掉**最久未用**的那个（Map 保持
//! 插入序，命中时挪到末尾）。这里用同样的策略：`HashMap` + 最近使用序号，
//! 超限时淘汰序号最小的（即最久未用），并记录最后一轮的使用序号。
//! 与 Node 的差异：Node 的淘汰会显式 `destroyDispatcher` 关掉连接池，
//! wreq 的 `Client` 没有「强制关闭」接口（只能 drop，drop 时连接池随句柄
//! 引用计数归零而释放）。这里就是 drop —— 效果一致，但释放时点取决于
//! 是否还有在途请求持有该 Client 的 Arc 克隆（在途请求会正常跑完）。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::server::config::TimeoutSettings;
use crate::server::core::proxies::{AccountEgress, OnError, ResolvedProxy};
use crate::server::core::proxy_settings::DEFAULT_TEST_URL;
use crate::server::logging;

pub(crate) mod managed;
mod resolved_cache;

/// 默认 User-Agent，**必须设置**。
///
/// ── 为什么这条不是「顺手加的」而是必需 ────────────────────────
/// wreq 默认**不发** User-Agent 头；undici（Node 版用的 fetch）默认发
/// `undici`。实测（2026-09）计费接口在缺失 User-Agent 时直接返回
/// `HTTP 403 {"code":10085,"msg":"请求不合法，如有疑问请联系客服"}`，
/// 带上任意非空 UA 就正常返回 `code:0`。
///
/// 换句话说：不设这个头，Rust 版会在「Node 版跑得通」的同一账号上稳定复现 403。
/// 这里取 `undici` 与 Node 版完全一致 —— 上游看到的就是同一个 UA，
/// 不做「顺手改成 WorkBuddy 客户端 UA」这种会改变上游风控判定的改动
/// （计费链路 Node 版本来就不带客户端 UA，只有 banner 的白名单头带）。
///
/// 客户端级默认头**不会覆盖**请求级头（wreq 只在 HeaderMap 空缺时插入），
/// 所以 banner 的 `whitelistHeaders` 里那个真正的 WorkBuddy UA 依然生效。
pub(crate) const DEFAULT_USER_AGENT: &str = "undici";

/// Client 缓存上限（对照 Node 版 MAX_DISPATCHERS）
const MAX_CLIENTS: usize = 24;

/// 出口 IP 查询服务：拿不到只当作附加信息缺失，不影响连通性结论
const IP_ECHO_URL: &str = "https://api.ipify.org?format=json";
/// 连通性测试默认超时
const DEFAULT_TEST_TIMEOUT_MS: u64 = 15_000;
/// 出口 IP 查询的超时上限（即便测试超时给得更大，也不要在这里耗太久）
const IP_LOOKUP_MAX_MS: u64 = 6_000;

/// 缓存里的一个 Client：`(最近一次取用的序号, 客户端)`
struct CacheEntry {
    used_at: u64,
    client: Arc<wreq::Client>,
}

/// 出口 → Client 的缓存。
///
/// 同一代理地址可能通过不同认证信息选择不同出口；缓存必须区分认证指纹，不能串用连接。
#[derive(Default)]
struct ClientCache {
    entries: HashMap<String, CacheEntry>,
    /// 单调递增的取用序号（替代 Node 用 Map 插入序做的 LRU）
    clock: u64,
}

static CLIENTS: Mutex<Option<ClientCache>> = Mutex::new(None);

/// 缓存键不保存明文认证信息。
///
/// 直连（proxy 为 None）不在这里 —— 它走独立的 `DIRECT` 键，
/// 保证「某个出口被淘汰」不会把直连的客户端也一起丢掉。
const DIRECT_KEY: &str = "__direct__";

/// 出口的缓存键；端口非法（手工编辑出的脏数据）时返回 None，
/// 调用方据此回退直连（与 Node 的 `NaN:NaN` 键会产生一个连不上的 dispatcher
/// 不同 —— 这里更早地放弃，并把原因写进日志）。
///
/// `timeouts` 拼在键里：两项传输层超时（连接 / 读取后备）是**建 Client 时**
/// 固定的（wreq 没有逐请求改它们的入口），配置一改必须建新 Client ——
/// 把值放进键里，「改设置 → 下一次取用自动命中新键 → 新客户端」就是自然结果，
/// 旧值对应的条目由 LRU 淘汰（在途请求仍持着旧 Client 的 Arc 跑完）。
fn cache_key(proxy: Option<&ResolvedProxy>, timeouts: &TimeoutSettings) -> String {
    let egress = match proxy {
        None => DIRECT_KEY.to_string(),
        Some(proxy) => {
            let mut fingerprint = Sha256::new();
            fingerprint.update((proxy.username.len() as u64).to_be_bytes());
            fingerprint.update(proxy.username.as_bytes());
            fingerprint.update(proxy.password.as_bytes());
            let fingerprint: String = fingerprint.finalize().iter().map(|byte| format!("{byte:02x}")).collect();
            format!("{}://{}:{}|a{fingerprint}|n{}", proxy.protocol, proxy.host,
                proxy.port.map(|port| port.to_string()).unwrap_or_else(|| "?".to_string()), proxy.non_direct)
        }
    };
    // 两项传输层超时进键：见上面的说明
    format!(
        "{egress}|c{}|r{}|n{}",
        timeouts.connect_ms(),
        timeouts.read_timeout_backstop_ms(),
        if proxy.map(|p| p.no_reuse).unwrap_or(false) { 1 } else { 0 }
    )
}

/// 构造代理 URI：`协议://[用户名[:密码]@]主机:端口`。
///
/// 用户名/密码按 Node 版 `buildProxyUrl` 做百分号编码（对照 JS 的
/// `encodeURIComponent`）—— 代理密码里出现 `@` `:` `/` 时不编码会把 URI 拆坏。
/// IPv6 主机按 Node 的做法加方括号（`::1` → `[::1]`）。
///
/// **socks5 映射成 socks5h**（有意偏离 Node 的 URI 字面量，行为却更贴近）：
/// undici 的 Socks5ProxyAgent 把目标主机名按域名（ATYP=0x03）交给代理去解析，
/// 即「远端解析」；而 wreq 的 `socks5://` 是**本地**解析（socks5h 才是远端）。
/// 用户配 socks5 出口往往正是为了绕开本机 DNS 污染，用 `socks5://` 会让这个
/// 意图落空。因此这里在构造 wreq 代理 URI 时换成 socks5h ——
/// 账号里存的、UI 上显示的仍然是 socks5，只有内部实现换了个等价 scheme。
fn build_proxy_url(proxy: &ResolvedProxy) -> String {
    let auth = if proxy.username.is_empty() && proxy.password.is_empty() {
        String::new()
    } else {
        format!("{}:{}@", urlencoding(&proxy.username), urlencoding(&proxy.password))
    };
    let needs_brackets = proxy.host.contains(':') && !proxy.host.starts_with('[');
    let host = if needs_brackets {
        format!("[{}]", proxy.host)
    } else {
        proxy.host.clone()
    };
    let scheme = if proxy.protocol == "socks5" { "socks5h" } else { &proxy.protocol };
    format!("{}://{}{}:{}", scheme, auth, host, proxy.port.unwrap_or(0))
}

/// 百分号编码（对照 JS 的 `encodeURIComponent`）。
///
/// 与 core::auth::urlencoding 是同一套编码规则，但那个函数在 auth 模块里
/// 承载的是「查询串编码」的语义；这里为了不让 egress 依赖 auth（auth 已经
/// 依赖了出网），复制一份实现。规则本身只有 4 行，重复的代价小于引入依赖环。
fn urlencoding(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        let ch = *byte as char;
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '!' | '~' | '*' | '\'' | '(' | ')')
        {
            out.push(ch);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// 去掉代理 URI 里的凭证，供日志展示（密码不进日志）
fn describe_proxy(proxy: &ResolvedProxy) -> &str {
    if proxy.label.is_empty() {
        &proxy.host
    } else {
        &proxy.label
    }
}

/// 公共的 ClientBuilder 设置（两个出口构造共用的那一段）。
///
/// 抽出来是因为 `build_client`（显式出口）与 `build_system_proxy_client`
/// （跟随系统代理）只差「代理怎么装」一段，超时 / UA / 连接池必须逐字一致。
fn base_builder(timeouts: &TimeoutSettings) -> wreq::ClientBuilder {
    apply_emulation(wreq::Client::builder())
        .connect_timeout(Duration::from_millis(timeouts.connect_ms()))
        // 单次读取超时（等响应头 + 数据块间隔的传输层后备，取两项设置的大者）；
        // **没有**设总超时（.timeout()）—— 那会掰断 SSE 长连接。各阶段真正的
        // 判定在转发层自己的计时器上（见 egress 头部的旋钮映射与模块头）
        .read_timeout(Duration::from_millis(timeouts.read_timeout_backstop_ms()))
        // 默认 UA（理由见 DEFAULT_USER_AGENT）：不设会被计费接口判为「请求不合法」
        .user_agent(DEFAULT_USER_AGENT)
        .pool_idle_timeout(Some(Duration::from_secs(90)))
        .pool_max_idle_per_host(8)
}

/// TLS / HTTP2 指纹模拟档位（`AGENT2API_TLS_EMULATION`，默认 `chrome`）。
///
/// 为什么默认开：上游已按 JA3 / JA4 与 HTTP2 指纹做风控，rustls 默认栈是最
/// 好认的「非浏览器」指纹；换成 Chrome 后与真实浏览器同档。`off` 保留给排障
/// （怀疑指纹模拟本身触发风控时，可一键回到默认栈对比）。
///
/// ── 为什么不用 `builder.emulation(profile)` ─────────────────
/// `ClientBuilder::emulation()` 会**同时**装入该档位的 TLS / HTTP1 / HTTP2
/// 选项**和**整套浏览器默认头（`sec-ch-ua`、`sec-fetch-*`、浏览器的
/// `accept`）。本网关的出站是 API 调用，UA 固定为 `undici`（见
/// [`DEFAULT_USER_AGENT`]）；若把 Chrome 的头一并装上，上游会看到
/// 「`sec-ch-ua: Chrome/149` + `user-agent: undici` + `sec-fetch-dest:
/// document`」这种真实客户端不可能产生的组合 —— 反而比不模拟更像伪造。
/// 所以这里只取三组协议选项，默认头一概不取（实测证据见
/// `emulation_does_not_inject_browser_headers`）。
///
/// 选型理由与备选方案见 `docs/tls-fingerprint.md`。
fn apply_emulation(builder: wreq::ClientBuilder) -> wreq::ClientBuilder {
    let profile = match std::env::var("AGENT2API_TLS_EMULATION").ok().as_deref() {
        Some("off") => return builder,
        Some("safari") => wreq_util::Emulation::Safari26,
        Some("firefox") => wreq_util::Emulation::Firefox151,
        Some("edge") => wreq_util::Emulation::Edge148,
        _ => wreq_util::Emulation::Chrome149,
    };
    // 只搬协议选项，不搬 `headers` / `orig_headers`（理由见上）。
    let emulation = wreq::IntoEmulation::into_emulation(profile);
    builder
        .tls_options(emulation.tls_options)
        .http1_options(emulation.http1_options)
        .http2_options(emulation.http2_options)
}

/// 构造一个出口对应的 wreq Client。
///
/// 注意 `Builder::proxy()` 会**同时关掉系统代理自动探测**（wreq 的文档明说
/// "Adding a proxy will disable the automatic usage of the system proxy"）——
/// 这正是我们要的：出口由账号配置决定，不能被 `HTTPS_PROXY` 之类环境变量
/// 悄悄改写（否则「直连」可能实际上走了环境里的代理，与 UI 显示不符）。
/// 反过来，构造**直连** Client 时必须显式 `.no_proxy()`：wreq 默认会去读
/// 环境变量里的代理设置，不关掉的话用户机器上设了 `HTTPS_PROXY` 就会
/// 「配置为直连却走了代理」。
fn build_client(proxy: Option<&ResolvedProxy>, timeouts: &TimeoutSettings) -> Result<wreq::Client, String> {
    build_client_with(proxy, timeouts, false)
}

/// [`build_client`] 的本体：`no_redirect` 为真时**不自动跟随 3xx**。
///
/// 为什么需要这个开关：多步登录链路（商汤日日新的 OAuth2 + PKCE，见
/// `providers::custom::sensenova_auth`）要自己读每一步的 `Location` 与
/// `Set-Cookie`，自动跟转会把这些中间响应吞掉。wreq 0.12 的跳转策略只能
/// 在建 Client 时定（`RequestBuilder` 上没有逐请求的 `redirect()`），
/// 所以它做成一个构造开关而不是请求参数。
fn build_client_with(
    proxy: Option<&ResolvedProxy>,
    timeouts: &TimeoutSettings,
    no_redirect: bool,
) -> Result<wreq::Client, String> {
    // 每请求换出口 IP：不复用连接池 —— 每条请求新建到代理的隧道，从而拿到新出口 IP
    let no_reuse = proxy.map(|p| p.no_reuse).unwrap_or(false);
    let mut builder = base_builder(timeouts);
    if no_redirect {
        builder = builder.redirect(wreq::redirect::Policy::none());
    }
    if no_reuse {
        builder = builder
            .pool_idle_timeout(Some(Duration::from_secs(0)))
            .pool_max_idle_per_host(0);
    }

    match proxy {
        None => {
            // 显式关闭系统代理探测：配置为直连就必须真的直连
            builder = builder.no_proxy();
        }
        Some(proxy) => {
            let parsed = transport_proxy(proxy)?;
            builder = builder.proxy(parsed);
        }
    }

    builder
        .build()
        .map_err(|error| format!("创建 HTTP 客户端失败: {error}"))
}

fn transport_proxy(proxy: &ResolvedProxy) -> Result<wreq::Proxy, String> {
    let proxy = crate::server::core::proxies::chain::endpoint(proxy)?;
    if proxy.port.is_none_or(|port| port == 0) {
        return Err(format!("代理端口非法（{}）", describe_proxy(&proxy)));
    }
    wreq::Proxy::all(build_proxy_url(&proxy)).map_err(|_| "代理地址无效".to_string())
}

/// 构造一个**跟随系统代理**的 Client（Windows / macOS 的系统设置 + 环境变量）。
///
/// ── 为什么需要第三条出口 ────────────────────────────────────
/// 另外两条出口（直连 / 指定代理）都显式关掉了 wreq 的自动探测：
/// 转发链路的出口由账号配置决定，不能被机器环境悄悄改写 —— 这条口径对转发
/// 是对的，但对「没有账号可挂」的请求不成立：
///   - **登录链路**（Antigravity 的换码 / userinfo / 粘贴校验 / project 发现）：
///     此刻账号还不存在，谈不上「账号配了什么出口」；
///   - **Antigravity 的账号级请求**在账号未显式配代理时（刷新 / 目录）：
///     它的上游是 Google，多数网络里只有经代理才可达，而用户机器上「已经能
///     访问 Google 的那个代理」就写在系统设置里（浏览器能打开授权页正是靠它）。
/// 因此这条出口的语义是「与浏览器同口径」：系统配了代理就跟随它，没配就是
/// 直连 —— 不是「一定走代理」。显式配了代理的账号仍走 `client_for(Some(..))`。
fn build_system_proxy_client(timeouts: &TimeoutSettings) -> Result<wreq::Client, String> {
    // 既不调 `.no_proxy()` 也不调 `.proxy()`：wreq 的 `auto_sys_proxy`
    // 因此保持默认开启（`system-proxy` feature，见 server/Cargo.toml 的说明）
    base_builder(timeouts)
        .build()
        .map_err(|error| format!("创建 HTTP 客户端失败: {error}"))
}

/// **不自动跟随跳转**、也不进缓存的 Client（每次调用新建一个）。
///
/// 只服务需要自己管 Cookie、逐步读 `Location` / `Set-Cookie` 的多步登录链路
/// （商汤日日新，见 `providers::custom::sensenova_auth`）——那种链路一步一跳，
/// 自动跟转会吞掉中间响应，而 wreq 的跳转策略只能建 Client 时定。
/// 不进 LRU 缓存是刻意的：跳转策略与其它出口的 key 不同维，混进同一张表会
/// 让「同一个代理有时跟转、有时不跟」这种最难查的行为分叉成为可能；而登录
/// 是低频动作（每个账号一天几次），新建 Client 的代价可以忽略。
///
/// 构造失败退回 `client_for(proxy)`（自动跟转的那条出口）：那条链路会失败，
/// 但错误会如实回到用户面前 —— 硬约束是绝不 panic（release 是 panic=abort）。
pub fn client_without_redirects(proxy: Option<&ResolvedProxy>) -> Arc<wreq::Client> {
    client_without_redirects_with_policy(proxy, false)
}

pub fn client_without_redirects_with_policy(
    proxy: Option<&ResolvedProxy>,
    system_proxy_when_unset: bool,
) -> Arc<wreq::Client> {
    let timeouts = crate::server::config::timeout_settings();
    if proxy.is_none() && system_proxy_when_unset {
        return match base_builder(&timeouts)
            .redirect(wreq::redirect::Policy::none())
            .build()
        {
            Ok(client) => Arc::new(client),
            Err(error) => {
                logging::log(
                    "[Upstream]",
                    &format!("⚠️ 创建 HTTP 客户端失败: {error}（不跟跳转的系统代理出口回退自动跟转）"),
                );
                client_for_system_proxy()
            }
        };
    }
    match build_client_with(proxy, &timeouts, true) {
        Ok(client) => Arc::new(client),
        Err(error) => {
            logging::log(
                "[Upstream]",
                &format!("⚠️ {error}（不跟跳转的出口回退自动跟转）"),
            );
            client_for(proxy)
        }
    }
}

pub fn image_download_client(
    proxy: Option<&ResolvedProxy>,
    system_proxy_when_unset: bool,
    host: &str,
    addresses: &[std::net::SocketAddr],
) -> Result<wreq::Client, String> {
    resolved_transport_client(proxy, system_proxy_when_unset, host, addresses)
}

/// 用「已解析的候选地址」构造出站客户端（`network_fallback` 换备用入口时用）。
/// 与 `image_download_client` 同源，但保留上游的端口校验与空地址保护。
pub fn resolved_client(
    proxy: Option<&ResolvedProxy>,
    system_proxy_when_unset: bool,
    host: &str,
    addresses: &[std::net::SocketAddr],
) -> Result<reqwest::Client, String> {
    resolved_cache::client(proxy, system_proxy_when_unset, host, addresses, false)
}

pub fn websocket_client(proxy: Option<&ResolvedProxy>, system_proxy_when_unset: bool) -> Result<reqwest::Client, String> {
    resolved_cache::client(proxy, system_proxy_when_unset, "", &[], true)
}

/// 转发链路专用的「已解析地址」客户端（`wreq` 栈，带 TLS 指纹模拟）。
///
/// 与 [`resolved_client`] 的分工：那条服务非转发出站（插件 / 更新 / 订阅），
/// 用 `reqwest`；这条服务上游转发（换备用入口、图片下载），必须走 `wreq` ——
/// 上游按 JA3/JA4 风控，转发链路不能换成 rustls 栈。
pub fn resolved_transport_client(
    proxy: Option<&ResolvedProxy>,
    system_proxy_when_unset: bool,
    host: &str,
    addresses: &[std::net::SocketAddr],
) -> Result<wreq::Client, String> {
    resolved_builder(proxy, system_proxy_when_unset, host, addresses)?
        .build()
        .map_err(|_| "无法创建出站连接".to_string())
}

/// `reqwest` 版 builder（非转发出站）：与 [`resolved_builder`] 同一套出口 / 地址策略，
/// 但不带 wreq 的 TLS 指纹模拟。
pub(super) fn resolved_reqwest_builder(
    proxy: Option<&ResolvedProxy>,
    system_proxy_when_unset: bool,
    host: &str,
    addresses: &[std::net::SocketAddr],
) -> Result<reqwest::ClientBuilder, String> {
    let timeouts = crate::server::config::timeout_settings();
    let mut builder = base_reqwest_builder(&timeouts)
        .redirect(reqwest::redirect::Policy::none());
    if !addresses.is_empty() {
        builder = builder.resolve_to_addrs(host, addresses);
    }
    if let Some(proxy) = proxy {
        let url = build_proxy_url(proxy);
        let parsed = reqwest::Proxy::all(url).map_err(|_| "代理地址无效".to_string())?;
        builder = builder.no_proxy().proxy(parsed);
    } else if !system_proxy_when_unset {
        builder = builder.no_proxy();
    }
    Ok(builder)
}

/// 非转发出站的基座（`reqwest` + rustls，与 Cargo.toml 里 reqwest 的特性一致）。
pub(super) fn base_reqwest_builder(
    timeouts: &crate::server::config::TimeoutSettings,
) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_millis(timeouts.connect_ms()))
        .read_timeout(Duration::from_millis(timeouts.read_timeout_backstop_ms()))
        .user_agent(DEFAULT_USER_AGENT)
        .pool_idle_timeout(Some(Duration::from_secs(90)))
        .pool_max_idle_per_host(8)
}

fn resolved_builder(
    proxy: Option<&ResolvedProxy>,
    system_proxy_when_unset: bool,
    host: &str,
    addresses: &[std::net::SocketAddr],
) -> Result<wreq::ClientBuilder, String> {
    let timeouts = crate::server::config::timeout_settings();
    let mut builder = base_builder(&timeouts)
        .redirect(wreq::redirect::Policy::none());
    if !addresses.is_empty() {
        builder = builder.resolve_to_addrs(host.to_string(), addresses.iter().copied());
    }
    if let Some(proxy) = proxy {
        builder = builder.no_proxy().proxy(transport_proxy(proxy)?);
    } else if !system_proxy_when_unset {
        builder = builder.no_proxy();
    }
    Ok(builder)
}

/// 跟随系统代理的 Client（按「当前系统代理指纹 + 超时」缓存）。
///
/// 用户开关 Clash 等系统代理软件或调整端口后，最多 2 秒内指纹就会变化，下一次取用
/// 自动建立新连接池并生效，无需重启软件，也不会复用切换前残留在池里的旧隧道。
pub fn client_for_system_proxy() -> Arc<wreq::Client> {
    static SYSTEM_CLIENT: Mutex<Option<(String, Arc<wreq::Client>)>> = Mutex::new(None);
    let timeouts = crate::server::config::timeout_settings();
    let fingerprint = crate::server::core::proxies::system::fingerprint();
    let key = format!(
        "__system__|{fingerprint}|c{}|r{}",
        timeouts.connect_ms(),
        timeouts.read_timeout_backstop_ms()
    );
    {
        let guard = SYSTEM_CLIENT
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((cached_key, client)) = guard.as_ref() {
            if cached_key == &key {
                return client.clone();
            }
        }
    }
    let client = Arc::new(build_system_proxy_client(&timeouts).unwrap_or_else(|error| {
        // 这条与 client_for 的兜底同一取舍：构造失败只可能发生在
        // TLS 后端初始化（几乎不可能），记一次日志即可。这里的兜底
        // **保持「跟随系统代理」语义**（Client::new() 的 auto_sys_proxy
        // 同样默认开启），只是少了自定义超时。
        logging::log(
            "[Upstream]",
            &format!("⚠️ {error}，系统代理出口回退默认客户端"),
        );
        wreq::Client::new()
    }));
    let mut guard = SYSTEM_CLIENT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((cached_key, existing)) = guard.as_ref() {
        if cached_key == &key {
            return existing.clone();
        }
    }
    *guard = Some((key, client.clone()));
    client
}

/// 按统一出口策略取用客户端：显式代理 → 跟随系统代理 → 显式直连。
pub fn client_for_policy(
    proxy: Option<&ResolvedProxy>,
    system_proxy_when_unset: bool,
) -> Arc<wreq::Client> {
    match proxy {
        Some(proxy) => client_for(Some(proxy)),
        None if system_proxy_when_unset => client_for_system_proxy(),
        None => client_for(None),
    }
}

/// 取（或创建）某个出口对应的 Client；`proxy` 为 None 时是直连客户端。
///
/// 返回 `Arc<Client>`：调用方克隆这个 Arc 而不是 Client 本身
/// （wreq 的 Client 内部已经是 Arc，但显式包一层让缓存与丢弃的语义更清楚）。
///
/// ── 为什么构造在锁外 ──────────────────────────────────────
/// `wreq::Proxy::all(...)` 对 socks5 URI 会调 `url.socket_addrs()` 做一次
/// **阻塞式 DNS 解析**（http 代理不需要，但 socks 分支要走）。硬约束是
/// 「持锁不阻塞」—— 所以在锁外构造，锁内只做一次查表 + 插入。
/// 并发构造同一个出口时两次都建 Client（各自持自己的连接池），
/// 后者覆盖前者 —— 最坏结果是多建了一个池，不影响正确性。
pub fn client_for(proxy: Option<&ResolvedProxy>) -> Arc<wreq::Client> {
    let transport = match proxy.map(crate::server::core::proxies::chain::endpoint).transpose() {
        Ok(proxy) => proxy,
        Err(reason) => {
            logging::log("[Upstream]", &format!("账号出口不可用，未改走直连：{reason}"));
            return Arc::new(blocked_client());
        }
    };
    let proxy = transport.as_ref();
    // 超时设置逐次取用（配置一改，下一次就命中新键并建新 Client，见 cache_key）
    let timeouts = crate::server::config::timeout_settings();
    let key = cache_key(proxy, &timeouts);
    // ① 先查缓存（快速路径）
    {
        let mut guard = lock_clients();
        let cache = guard.get_or_insert_with(ClientCache::default);
        cache.clock += 1;
        let now = cache.clock;
        if let Some(entry) = cache.entries.get_mut(&key) {
            entry.used_at = now;
            return entry.client.clone();
        }
    }
    // ② 未命中才构造（锁外，可能阻塞）
    let client = Arc::new(build_client(proxy, &timeouts).unwrap_or_else(|_error| {
        // 这条**保留在运行日志**（不像同类的「账号代理不可用」那样进请求日志）：
        // 它每个出口缓存条目最多触发一次 —— 构造失败的兜底 Client 也会被缓存
        // （见下面 ③），后续请求直接命中缓存、不再走到这里，所以条数**不随
        // 请求量增长**。判据与其它日志一致：看它的条数会不会跟着请求一起涨。
        logging::log("[Upstream]", "账号出口连接无法创建，本次请求未改走直连");
        blocked_client()
    }));
    // ③ 回填缓存（锁内只做插入与淘汰）
    let mut guard = lock_clients();
    let cache = guard.get_or_insert_with(ClientCache::default);
    cache.clock += 1;
    let now = cache.clock;
    // 并发情况下可能已有别的线程放进去了 —— 用先到的那个，少丢一个连接池
    let client = match cache.entries.get(&key) {
        Some(entry) => entry.client.clone(),
        None => {
            // 超限淘汰最久未用的（Node 的 idleDispatcher 语义：Map 插入序 + 命中挪末尾）
            while cache.entries.len() >= MAX_CLIENTS {
                let Some(oldest) = cache
                    .entries
                    .iter()
                    .min_by_key(|(_, entry)| entry.used_at)
                    .map(|(key, _)| key.clone())
                else {
                    break;
                };
                cache.entries.remove(&oldest);
            }
            cache.entries.insert(key, CacheEntry { used_at: now, client: client.clone() });
            client
        }
    };
    client
}

fn blocked_client() -> wreq::Client {
    // 连不上的占位代理：出口配置坏了必须明确失败，不能悄悄改走直连。
    let blocked = wreq::Proxy::all("http://127.0.0.1:0")
        .unwrap_or_else(|_| wreq::Proxy::all("http://127.0.0.1:1").expect("占位代理"));
    wreq::Client::builder().no_proxy().proxy(blocked)
        .timeout(Duration::from_secs(1)).build().unwrap_or_default()
}

/// 取 Client 缓存的锁；锁中毒（某次持锁 panic）不致命，接管内部数据继续用
fn lock_clients() -> std::sync::MutexGuard<'static, Option<ClientCache>> {
    match CLIENTS.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// 按出口类型发一次请求：Direct/Single 直发；Rotate 按候选顺序发，连接失败换下一个。
///
/// 只在「一个响应字节都没收到」的连接/传输错误时换出口；一旦拿到响应
/// （含 4xx/5xx）立即返回，交回账号降级链处理。
/// 直连出口的 Client：账号未配代理但本家跟随系统代理时用系统代理，否则真直连。
fn direct_client(system_proxy_when_unset: bool) -> Arc<wreq::Client> {
    if system_proxy_when_unset {
        client_for_system_proxy()
    } else {
        client_for(None)
    }
}

pub async fn dispatch<F>(
    egress: &AccountEgress,
    system_proxy_when_unset: bool,
    build: F,
) -> Result<wreq::Response, wreq::Error>
where
    F: Fn(&wreq::Client) -> wreq::RequestBuilder,
{
    let candidates = crate::server::core::egress_rotation::candidates(egress);
    if candidates.is_empty() {
        return build(&direct_client(system_proxy_when_unset)).send().await;
    }
    let limit = match egress {
        AccountEgress::Rotate(plan) if plan.on_error == OnError::None => 1,
        _ => candidates.len(),
    };
    let penalty = crate::server::config::timeout_settings().connect_ms() as f64;
    let mut last_error: Option<wreq::Error> = None;
    for proxy in candidates.iter().take(limit) {
        let started = logging::now_ms();
        match build(&client_for(Some(proxy))).send().await {
            Ok(response) => {
                if let AccountEgress::Rotate(plan) = egress {
                    crate::server::core::egress_rotation::record_success(plan, proxy, (logging::now_ms() - started) as f64);
                }
                return Ok(response);
            }
            Err(error) => {
                if let AccountEgress::Rotate(plan) = egress {
                    crate::server::core::egress_rotation::record_failure(plan, proxy, penalty);
                }
                last_error = Some(error);
            }
        }
    }
    // 至少尝试了一个出口（candidates 非空、limit ≥ 1）
    match last_error {
        Some(error) => Err(error),
        None => build(&direct_client(system_proxy_when_unset)).send().await,
    }
}

// ─── 出口连通性测试 ─────────────────────────────────────────

/// 出口连通性测试结果（对应 Node 版 testProxyConnectivity 的返回对象）。
#[derive(Clone, Debug)]
pub struct ConnectivityResult {
    pub success: bool,
    pub status: Option<u16>,
    pub ip: String,
    pub duration_ms: i64,
    pub error: Option<String>,
}

impl ConnectivityResult {
    /// 转成响应 JSON：`{success, status?, ip?, durationMs, error?}`
    /// （字段只在有值时出现，与 Node 的对象字面量一致）
    pub fn to_json(&self) -> Value {
        let mut map = serde_json::Map::new();
        map.insert("success".to_string(), Value::Bool(self.success));
        if let Some(status) = self.status {
            map.insert("status".to_string(), Value::from(status));
        }
        if self.success {
            map.insert("ip".to_string(), Value::String(self.ip.clone()));
        }
        map.insert("durationMs".to_string(), Value::from(self.duration_ms));
        if let Some(error) = &self.error {
            map.insert("error".to_string(), Value::String(error.clone()));
        }
        Value::Object(map)
    }
}

/// 出口 IP 查询（附加信息，失败只返回空串）。
///
/// 单独打 ipify 而不是从上游响应里读 —— 上游不回显客户端 IP；
/// 查不到不代表出口不可用，所以这里的错误一律吞掉。
async fn read_exit_ip(client: &wreq::Client, proxy: Option<&ResolvedProxy>, timeout_ms: u64) -> String {
    let _ = proxy; // 出口已由 client 决定；保留参数是为了调用处可读
    let request = client
        .get(IP_ECHO_URL)
        .header("Accept", "application/json")
        .timeout(Duration::from_millis(timeout_ms));
    let Ok(response) = request.send().await else {
        return String::new();
    };
    if !response.status().is_success() {
        return String::new();
    }
    let Ok(text) = response.text().await else {
        return String::new();
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(value) => value
            .get("ip")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_default(),
        // 返回的不是 JSON（某些镜像返回纯文本 IP）时截断到 64 字符直接用
        Err(_) => text.trim().chars().take(64).collect(),
    }
}

/// 测试某个出口是否可用。
///
/// 测试目标必须返回成功状态（2xx）；收到 HTTP 响应不等于目标可用。
/// 重定向由客户端跟随，以最终响应状态为准。
///
/// `target_url` 为 None 时用 `DEFAULT_TEST_URL`。
pub async fn test_connectivity(
    proxy: Option<&ResolvedProxy>,
    timeout_ms: u64,
    target_url: Option<&str>,
) -> ConnectivityResult {
    test_connectivity_with_policy(proxy, false, timeout_ms, target_url).await
}

pub async fn test_connectivity_with_policy(
    proxy: Option<&ResolvedProxy>,
    system_proxy_when_unset: bool,
    timeout_ms: u64,
    target_url: Option<&str>,
) -> ConnectivityResult {
    let started = logging::now_ms();
    let url = target_url.unwrap_or(DEFAULT_TEST_URL);
    let transport = match proxy.map(crate::server::core::proxies::chain::endpoint).transpose() {
        Ok(proxy) => proxy,
        Err(reason) => return ConnectivityResult {
            success: false, status: None, ip: String::new(),
            duration_ms: logging::now_ms() - started, error: Some(reason),
        },
    };
    let client = client_for_policy(transport.as_ref(), system_proxy_when_unset);
    let request = client
        .get(url)
        .header("Accept", "application/json")
        // 单请求超时覆盖这里（测试用的是总超时，与 Node 的 AbortSignal.timeout 同语义；
        // 客户端上的 read_timeout 不会妨碍它 —— 总超时更短就先触发）
        .timeout(Duration::from_millis(timeout_ms));
    match request.send().await {
        Ok(response) => {
            let status = response.status();
            let duration_ms = logging::now_ms() - started;
            drop(response);
            let success = status.is_success();
            let ip = if success {
                read_exit_ip(&client, proxy, timeout_ms.min(IP_LOOKUP_MAX_MS)).await
            } else {
                String::new()
            };
            ConnectivityResult {
                success,
                status: Some(status.as_u16()),
                ip,
                duration_ms,
                error: (!success).then(|| format!("测试目标返回 HTTP {status}，出口不可用")),
            }
        }
        Err(error) => ConnectivityResult {
            success: false,
            status: None,
            ip: String::new(),
            duration_ms: logging::now_ms() - started,
            error: Some(if error.is_timeout() {
                // 照抄 Node 的文案（秒数四舍五入到整秒）
                format!("连接超时（{} 秒）", (timeout_ms as f64 / 1000.0).round() as i64)
            } else {
                describe_error_detail(&error)
            }),
        },
    }
}

/// 用默认超时与测试目标测试出口（路由层的入口）。
///
/// 测试目标：代理设置里自定义的网址优先（`core::proxy_settings::test_url`），
/// 未配置回落 `DEFAULT_TEST_URL` —— 「网络代理」页设置弹窗的写入方，
/// 语义见 `core::proxy_settings` 的模块头。
pub async fn test_proxy(proxy: Option<&ResolvedProxy>) -> ConnectivityResult {
    test_proxy_with_policy(proxy, false).await
}

pub async fn test_proxy_with_policy(
    proxy: Option<&ResolvedProxy>,
    system_proxy_when_unset: bool,
) -> ConnectivityResult {
    let url = crate::server::core::proxy_settings::test_url();
    test_connectivity_with_policy(
        proxy,
        system_proxy_when_unset,
        DEFAULT_TEST_TIMEOUT_MS,
        url.as_deref().or(Some(DEFAULT_TEST_URL)),
    )
    .await
}

/// 错误链的可读描述（对照 Node 版 `proxyErrorDetail`）。
///
/// Node 版从 `error.cause` 一路下钻拼出 `分段 → 分段`，因为 undici 的连接类
/// 错误（ECONNREFUSED / ETIMEDOUT）常挂在 cause 上。wreq 的错误链用
/// `source()` 表达（如 `error sending request` → `client error (Connect)` →
/// `tcp connect error` → `Connection refused`），所以这里用
/// `std::error::Error::source()` 做同样的下钻。
///
/// 去重是必要的：wreq 的若干层 source 文案会重复（如 `error sending request`）。
pub fn describe_error_detail(error: &wreq::Error) -> String {
    describe_error_chain(error)
}

/// `reqwest` 侧的同一份描述（非转发出站：插件 / 更新 / 订阅用 reqwest 栈）。
pub fn describe_reqwest_error(error: &reqwest::Error) -> String {
    describe_error_chain(error)
}

fn describe_error_chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut parts: Vec<String> = Vec::new();
    // 顶层错误自己的文案（含 URL 与超时语义）
    let head = error.to_string();
    if !head.is_empty() {
        parts.push(head);
    }
    let mut current: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(error);
    while let Some(source) = current {
        let text = source.to_string();
        if !text.is_empty() && !parts.iter().any(|part| part == &text) {
            parts.push(text);
        }
        current = source.source();
    }
    if parts.is_empty() {
        return "未知错误".to_string();
    }
    parts.join(" → ")
}

/// 出口的公开描述（`{label, host, port}`，不含用户名/密码）——
/// 路由层在测试响应里回显它，方便前端在结果旁标明测的是哪个出口。
pub fn describe_public(proxy: Option<&ResolvedProxy>) -> Value {
    match proxy {
        None => Value::Null,
        Some(proxy) => json!({
            "label": proxy.label,
            "host": proxy.host,
            "port": proxy.port_json(),
            "nonDirect": proxy.non_direct,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dispatch_direct_hits_an_unreachable_port_and_errors() {
        let egress = AccountEgress::Direct;
        let result = dispatch(&egress, false, |client| client.get("http://127.0.0.1:1/")).await;
        assert!(result.is_err());
    }

    /// 回归锁定：模拟档位只搬 TLS / HTTP1 / HTTP2 选项，**不搬**浏览器默认头。
    ///
    /// 反例（修复前）：`builder.emulation(profile)` 会把 `sec-ch-ua`、
    /// `sec-fetch-*`、浏览器的 `accept` 一起装上，而 UA 随后被
    /// [`DEFAULT_USER_AGENT`] 覆盖成 `undici` —— 上游看到「Chrome 的
    /// 客户端提示 + Node 的 UA + 文档导航语义」，真实客户端不可能这样发，
    /// 反而比不模拟更容易被判定为伪造。
    #[tokio::test]
    async fn emulation_does_not_inject_browser_headers() {
        use axum::extract::Request;
        use axum::routing::get;
        use axum::Router;

        // 本机回显服务：把收到的请求头原样交给测试断言
        let seen: Arc<Mutex<Option<Vec<(String, String)>>>> = Arc::new(Mutex::new(None));
        let sink = seen.clone();
        let app = Router::new().route(
            "/probe",
            get(move |req: Request| {
                let sink = sink.clone();
                async move {
                    let captured = req
                        .headers()
                        .iter()
                        .map(|(name, value)| {
                            (name.as_str().to_string(), value.to_str().unwrap_or("").to_string())
                        })
                        .collect::<Vec<_>>();
                    *sink.lock().unwrap() = Some(captured);
                    "ok"
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let client = base_builder(&TimeoutSettings::default()).build().unwrap();
        client
            .get(format!("http://{addr}/probe"))
            .send()
            .await
            .expect("本机回显服务应当可达");

        let headers = seen
            .lock()
            .unwrap()
            .clone()
            .expect("回显服务应当收到请求");
        server.abort();

        let find = |name: &str| {
            headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.clone())
        };

        // UA 仍是 undici（计费接口要求非空 UA，见 DEFAULT_USER_AGENT 的理由）
        assert_eq!(find("user-agent").as_deref(), Some(DEFAULT_USER_AGENT));
        // 浏览器的客户端提示 / 导航语义一个都不该出现
        for forbidden in [
            "sec-ch-ua",
            "sec-ch-ua-mobile",
            "sec-ch-ua-platform",
            "sec-fetch-dest",
            "sec-fetch-mode",
            "sec-fetch-site",
        ] {
            assert!(
                find(forbidden).is_none(),
                "不应注入浏览器头 `{forbidden}`，实收头：{headers:?}"
            );
        }
    }
}
