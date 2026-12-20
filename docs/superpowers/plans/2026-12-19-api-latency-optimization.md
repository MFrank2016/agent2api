# 接口响应时长全链路优化实施计划（P0 → P1 → 运维）

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 按采样报告定位出的根因，依次完成 P0 快赢、P1 结构性改造与运维项，把管理面与网关只读接口的长尾响应压到可接受范围，同时保持既有接口字段与业务语义。

**Architecture:** 先做不改变业务语义的传输层与计算层优化（压缩、目录缓存、去克隆/双序列化、阻塞隔离），再把同步外网检查与批量余额查询改为后台刷新 + 状态轮询，最后统一目录/账号快照服务、去掉读路径上的全局锁与全量 `store.load()`，并处理数据库与主机容量问题。

**Tech Stack:** Rust（axum / tokio / serde_json / flate2 / SHA-256）、SQLite、React + TypeScript（`desktop-tauri/ui-islands`）。

**Spec:** `reports/api-latency-2026-12-19.html`（两端 2061 条采样）与 `docs/superpowers/plans/2026-12-19-api-latency-optimization.md`（本文件）。原始合并统计见临时目录 `/private/var/folders/gd/d016__k5257c5krllj_cl2ph0000gn/T/opencode/apiprobe/report_data.json`（仅作核对，不提交）。

## 采样基线（服务器端 P50）

| 接口                                                                                                             | 现象                            | 主要根因                                                                                                         |
| ---------------------------------------------------------------------------------------------------------------- | ------------------------------- | ---------------------------------------------------------------------------------------------------------------- |
| `/api/agents/models`、`/claude-desktop/v1/models`、`/v1/models`、`/v1beta/models`、`/api/model-access/models`    | 7–18 s，所有样本都慢            | 带 Key scope 绕过目录缓存；目录每次重建；`collect_models_with_providers` 重复构建；响应 0.4–1.2 MB 且未压缩      |
| `/api/session`                                                                                                   | 8.2 s，5.9 MB                   | 目录+账号大快照整包 clone、`to_string()` 后 SHA-256、再序列化一次；未压缩                                        |
| `/api/routing/workspace`、`/api/routing/parallel`、`/api/routing/sticky`                                         | 超时或 0.29 s                   | 读路径持全局锁并 `store.load()` 全量读库解密；整包序列化算哈希后二次序列化；`ChatRoutingIndex::build()` 每次重建 |
| `/api/plugins/release`、`/api/plugins/update`、`/api/plugins/scripts/check`、`/api/update/check`                 | 11.6–16.2 s                     | 同步等待外网检查（最长 30–75 s），服务器上全部超过采样超时                                                       |
| `/api/tools/image-generation/config`、`/api/vision-compatibility`、`/api/maintenance/warmup/config`、`/api/tags` | 全部超时                        | 每次请求重复重建完整目录/克隆全量账号；目录无带 scope 缓存                                                       |
| `/api/settings/bootstrap`、`/api/system-info`、`/api/keys`、`/api/custom-providers`、`/api/routing/queue`        | 0.6–6.4 s 或超时                | 同步序列化/反序列化往返、同步 DB 统计、逐提供商逐模型无缓存补齐、重复快照构造                                    |
| `/api/accounts/export`、`/api/accounts/usage`、`/api/accounts/usage/snapshot`、`/api/accounts`                   | 超时 / 1.3–4.1 s，1.8–13.5 MB   | 持锁生成 13.5 MB JSON 超过 8 MB 压缩上限；批量余额同步等所有上游；快照构造与大列表克隆                           |
| `/api/accounts/{id}/growth`、`/api/accounts/{id}/onboarding`、`/api/stats/credits`、`/api/tools/servers`         | 超时或 0.2–3.6 s                | 上游状态查询直连等待；DB 聚合慢；读库/目录构建在请求线程里做                                                     |
| 网关面 `/v1/*`、`/claude-desktop/*`、`/v1beta/*`                                                                 | Mac 端固定开销 1.13 s，大响应慢 | gzip 只挂管理面；13.5 MB 导出超过 8 MB 上限；大 JSON 全量传输                                                    |

## Global Constraints

- 全部沟通与计划说明用简体中文；代码、命令、路径、标识符保持原样。
- 未经用户确认不得推任何分支/tag/Release、不得提交、不得部署服务器、不得改版本号、不得创建 PR。
- 最小改动：只改任务列出的文件与接口，不顺手加框架、兼容层、抽象或"以后可能有用"的代码。
- 不新增外部依赖；复用现有缓存/快照/阻塞池机制。
- 业务行为改动必须先经用户确认 §业务规则清单；确认后由 validator 逐条核对。
- 验证只做任务列明的检查：单测只跑针对本次改动的过滤器，不跑全量测试套件，不重跑全部 230 条采样路由（除非用户另行要求）。
- 本机冒烟必须隔离：`AGENT2API_PROXY_HOME` 指向临时空目录（用完删除）、`AGENT2API_PROXY_PORT` 用未占用端口（如 `13065`）、`AGENT2API_HOST=127.0.0.1`；不得使用 `~/.agent2api` 与 `3065`。
- 不新增注释，除非注释解释"为什么"且代码本身无法表达。
- 每个任务结束不执行 `git commit`；改动保留在工作区，等用户确认后统一处理。

## 业务规则清单（R1–R13 已确认；R12/R13 为不变量核对）

- [x] **R1 更新/插件检查异步化**：`GET /api/update/check`、`GET /api/plugins/update`、`GET /api/plugins/release`、`GET /api/plugins/scripts/check` 点击后立即返回当前已有结果（保留原字段，检查进行中额外返回 `checking: true`），后台触发一次单飞检查/刷新；前端每 2 秒轮询（最长 75 秒）直到 `checking` 为 false；失败保留上次成功结果并展示 `lastError`/`reason`；并发点击复用同一轮检查，不重复打外网。
- [x] **R2 目录缓存**：公共目录与带 Key scope 的目录共用同一份目录快照缓存，TTL 30 秒；账号、配置、插件清单变化通过 generation / 账号 revision / 配置 revision 立即失效；带 Key 过滤始终按当前请求的 Key 权限实时计算，绝不返回越权模型；无变更时目录最多延迟 30 秒刷新（`session_models` 与 `/api/session` 使用同一份真值）。
- [x] **R3 会话与路由快照的 rev 语义不变**：`/api/session` 的 `rev`（前 16 位哈希）、`/api/routing/workspace` 的 `snapshotRev`（完整 hex SHA-256）、`unchanged` 短路逻辑、返回字段与格式全部保持不变；只优化计算和读取方式。
- [x] **R4 导出与日志下载内容不变**：`/api/accounts/export` 解压后的 JSON 数据完整、可被现有导入流程重新导入，`/api/logs/download` 文件名与内容一致；只改锁持有范围、执行线程、压缩/流式传输。
- [x] **R5 批量余额查询异步化**：不带 `id` 的 `GET /api/accounts/usage` 改为立即返回最近一次快照（响应结构仍为 `{results, skipped}`）并后台刷新，不再同步等待全部上游；带 `id` 仍实时同步查询；`/api/accounts/usage/snapshot` 读取允许最多 5 秒响应缓存。
- [x] **R6 成长状态缓存**：`GET /api/accounts/{id}/growth` 成功结果缓存 60 秒（失败不缓存），支持 `?refresh=1` 强制实时查询；`GET /api/accounts/{id}/onboarding` 保持 `refresh` 语义不变（`refresh=1` 实时，其余走既有记忆），只移出运行时线程并保留原有错误返回。
- [x] **R7 Key 用量缓存**：`GET /api/keys` 的 7 天用量与额度快照允许最多 10 秒缓存，Key 增删改与配额相关写入立即失效；转发时的配额判定保持实时、不受影响。
- [x] **R8 配置类只读接口缓存**：`/api/custom-providers`、`/api/models/manage`、`/api/routing/queue`、`/api/models/compact-routes`、`/api/models/title-routes`、`/api/routing/groups`、`/api/plugins` 允许最多 30 秒缓存；对应配置/账号/插件写入立即失效。写接口仍保持实时校验与返回。
- [x] **R9 运维清理**：只清理超过保留期的历史记录（`maintenance_items`、`account_limiter_events` 等），执行前备份数据库并记录清理前后条数；不删除账号、Key、配置、有效任务、日志与当前请求记录；需另行确认执行时间与窗口。
- [x] **R10 模型请求记账移出响应关键路径（行为变化，已确认）**：所有经 `record_entry` 的模型调用请求（对话、Responses、Messages、Gemini、Embeddings、Rerank、Images、Decisions、助手/历史、模型测试）的「进行中行」写入与「终态记账」（请求日志、日报、Key 用量、额度事件与原始正文）改为由后台单线程按入队顺序串行落库，不再阻塞模型响应返回或流式 EOF；同一请求先入队 started 再入队终态，最终行内容与统计口径不变；队列有界（默认 1024），满载或后台不可用时回退原同步写入，不丢记录；入账在响应返回后完成（最终一致），下一请求的额度判断可能短暂看不到上一请求刚消耗的 token；服务异常退出可能丢失尚未落库的少量记账；「进行中」行可见时间可能有极短延迟（前端 1 秒轮询口径不变）；响应状态码、响应字节与流式帧不受影响。
- [x] **R11 telemetry 不再被二次构造覆盖（行为变化，已确认纳入）**：`/v1/chat/completions`、`/v1/responses`、`/v1/messages`（含 `/claude-desktop` 同源入口）只创建一个 telemetry 实例并保留 `model_key`、`downstream_request_id`、prompt 采集与生成的请求 id，不再被 `with_id()` 二次构造覆盖；请求日志、调试报文与取消登记使用同一 id；此前为空的相关归因字段现在按设计写入，日志字段结构与接口响应不变。
- [x] **R12 选路与排序结果不变（不变量核对）**：路由组投影与路由快照去深克隆/复用索引后，在相同账号快照、配置、Key scope 与请求体下，候选账号及其顺序、拦截原因列表、`routingPriority` 与视觉投影结果与优化前完全一致；任何缓存或索引按账号/配置 revision 失效，不返回过期选路。
- [x] **R13 模型响应与流式语义不变（不变量核对）**：`/v1/*`、`/claude-desktop/*`、`/v1beta/*` 的状态码、响应字节与 SSE 帧内容/合并粒度（reasoning 20 字、180ms 上限、think 剥离、`finish_reason` 修正、usage 补全）与优化前一致；出站请求体（内部字段清理、`service_tier`、脱敏）与去重键逐字节一致；首响/测速/内容跨度统计口径一致；配置修改仍在下一请求生效。

## Review Focus

1. **缓存越权与陈旧**：带 Key scope 的目录绝不能命中公共缓存或把 A Key 的过滤结果给 B Key；Key 权限/账号禁用/模型清单变化后，缓存失效必须覆盖。→ Task 2、Task 9 的测试与 validator 核对。
2. **流式响应被压缩破坏**：SSE（`/api/panel/events`、`/v1/*` 对话流）和未知长度流式正文不能被缓冲或改写；`Content-Encoding` 已存在的响应不能二次压缩。→ Task 1 的 skip 测试与网关面冒烟。
3. **读路径泄露/不一致**：去掉 `store.guard()` + `store.load()` 时不能误用只含公开字段的快照去读取凭证、代理等敏感字段；导出、工作台、图片配置需要解密字段的地方必须从正确快照/副本取。→ Task 4、Task 10 的字段核对。
4. **异步检查丢结果/重复触发**：检查进行中重复点击不能触发并发外网请求；后台失败后旧结果与错误都要保留；前端轮询超时后不能永久停留在"检查中"。→ Task 5 与前端检查流程冒烟。
5. **大响应传输回归**：导出/日志下载/`/api/session` 压缩后浏览器与桌面壳都能正常解码；`Content-Length` 与实际一致；超过原 8 MB 上限的响应不能回空正文或 500。→ Task 1、Task 8 的冒烟。
6. **权限与脱敏不变**：`/api/session`、`/api/keys`、`/api/accounts/export` 的鉴权层级与字段脱敏规则不变；缓存不得绕过 protected 路由。→ 各任务对照现有鉴权测试。
7. **模型记账异步不丢不乱序**：同一请求必须 started 先于终态入队/落库；队列满或 worker 不可用回退同步且不丢记录；延迟写库对「进行中」行可见性、额度判断与进程退出的影响必须在 R10 中明示并核对。→ Task M1 的队列测试与 validator。
8. **模型响应与流式语义不变**：SSE 合并粒度、逐字节透传、`finish_reason`/usage 修正与错误响应不能因减分配改变；`StreamTimingTracker` 的首响/测速/内容跨度摘要必须与优化前同口径。→ Task M4、M5 的测试与 validator。
9. **telemetry 统一身份**：修复遮蔽后同一请求只生成一个 id，且 `model_key`/`downstream_request_id`/prompt 采集在三个入口均保留；不得在其他入口重复采集或改变日志结构。→ Task M6 与 validator。

---

## 文件结构（主要职责）

| 文件                                                                                                                                                                                                                                                       | 职责 / 改动                                                                       |
| ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------- |
| `desktop-tauri/src-tauri/server/src/server/compression.rs`                                                                                                                                                                                                 | gzip 判定、跳过流式/SSE、大小上限与压缩实现                                       |
| `desktop-tauri/src-tauri/server/src/server/http.rs`                                                                                                                                                                                                        | 路由层组装：外层压缩覆盖网关只读 JSON 接口                                        |
| `desktop-tauri/src-tauri/server/src/server/core/providers/catalog/view.rs`                                                                                                                                                                                 | 目录缓存（含 scope）、`models_response`、`session_models`、`advertised_model_ids` |
| `desktop-tauri/src-tauri/server/src/server/core/providers/catalog.rs`、`catalog/snapshot.rs`                                                                                                                                                               | manifest/generation、目录缓存失效键                                               |
| `desktop-tauri/src-tauri/server/src/server/api/session.rs`                                                                                                                                                                                                 | 会话响应组装、去 clone/双序列化、复用目录                                         |
| `desktop-tauri/src-tauri/server/src/server/api/routing_workspace.rs`、`api/routing_parallel.rs`                                                                                                                                                            | 路由工作台/并发视图、快照读取与 rev 计算                                          |
| `desktop-tauri/src-tauri/server/src/server/api/plugins.rs`、`api/update.rs`、`core/update/check.rs`、`core/maintenance/tasks.rs`、`core/plugin_host/catalog.rs`、`core/plugin_host/third_party/catalog.rs`、`core/plugin_host/script/*`                    | 检查异步化、后台单飞、checking 状态                                               |
| `desktop-tauri/ui-islands/src/islands/plugins-page.tsx`、`update-panel.tsx`、`update-shared.ts` 及 `src-tauri/src/commands/desktop.rs`、`bridge.rs`                                                                                                        | 检查按钮轮询与 checking 展示                                                      |
| `desktop-tauri/src-tauri/server/src/server/core/tool_services/image_config.rs`、`api/vision_compat.rs`、`core/account_warmup/targets.rs`、`api/tools.rs`、`api/custom_providers.rs`                                                                        | 目录消费者与全量账号克隆的重复计算消除                                            |
| `desktop-tauri/src-tauri/server/src/server/api/system_info.rs`、`api/settings_bootstrap.rs`、`api/keys_api.rs`、`api/accounts_usage.rs`、`api/accounts_usage_snapshot.rs`、`core/usage_query.rs`、`api/growth.rs`、`api/onboarding.rs`、`api/stats_api.rs` | 阻塞隔离、缓存与外部状态查询                                                      |
| `desktop-tauri/src-tauri/server/src/server/core/account_transfer.rs`、`api/accounts.rs`、`api/accounts_export.rs`、`api/logs_api.rs`                                                                                                                       | 导出/下载的锁范围与传输                                                           |
| `desktop-tauri/src-tauri/server/src/server/core/account_store/store.rs`、`store_view.rs`、`snapshot.rs`、`db/revisions.rs`                                                                                                                                 | 快照索引、读路径去锁、字节缓存失效                                                |
| `desktop-tauri/src-tauri/server/src/server/core/blocking.rs`                                                                                                                                                                                               | 重任务阻塞池与有界并发                                                            |

---

## Phase P0：低风险快赢

### Task 1: 传输压缩覆盖网关面，并支持大响应

**Files:**

- Modify: `desktop-tauri/src-tauri/server/src/server/compression.rs`
- Modify: `desktop-tauri/src-tauri/server/src/server/http.rs:91`（`router`）、`http.rs:1200-1215`（`panel_router_inner` 的 gzip 层）

**Interfaces:**

- Consumes: 现有 `compression::gzip` 中间件与 `is_text_mime`。
- Produces: 单端口 `router()` 外层统一 gzip；`MAX_SIZE` 覆盖现有最大 JSON（至少 >13.5 MB，建议 32 MiB），流式/SSE 保持原样直通。

- [ ] **Step 1: 写失败测试**（`compression.rs` 内现有/新增测试模块）
  - `compressible_skips_streaming_body_and_event_stream`：未知长度 body 与 `text/event-stream` 返回未压缩。
  - `compressible_compresses_large_json_under_upper_bound`：14 MB 文本 JSON 在提高上限后可压缩，超过新上限跳过。
  - `compressible_respects_existing_encoding_and_no_transform`：已有 `Content-Encoding` 或 `Cache-Control: no-transform` 跳过。
- [ ] **Step 2: 运行过滤器确认失败**
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server compression:: -- --nocapture`
- [ ] **Step 3: 实现**
  - 把 gzip 层从 `panel_router_inner` 移到单端口 `router()` 的最外层（分端口形态保留在 `panel_router`），保证 `/v1/models`、`/claude-desktop/v1/models`、`/v1beta/models` 等 JSON 响应被压缩；`text/event-stream` 与 `size_hint().exact() == None` 直接跳过，避免影响对话 SSE。
  - 调高 `MAX_SIZE` 以覆盖导出与日志下载；保持 `HEAD`、非 200、已编码、`no-transform` 规则；压缩失败回退原响应。
- [ ] **Step 4: 验证**
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server compression:: -- --nocapture` 通过。
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server --no-run` 通过。
  - 隔离冒烟（本地临时端口）：`curl -sI -H 'Accept-Encoding: gzip' http://127.0.0.1:13065/v1/models` 含 `content-encoding: gzip`；SSE 请求（或单元测试）未被压缩。无业务规则变更，不派 validator。

### Task 2: 统一模型目录缓存（公共 + 带 Key scope），消除重复构建

**Files:**

- Modify: `desktop-tauri/src-tauri/server/src/server/core/providers/catalog/view.rs`
- Modify: `desktop-tauri/src-tauri/server/src/server/core/providers/catalog.rs`、`catalog/snapshot.rs`
- Modify: `desktop-tauri/src-tauri/server/src/server/core/providers/catalog/snapshot/validation.rs`（复用同一失效键）
- Read/Modify callers: `core/agents/catalog.rs`、`api/agents.rs`、`api/model_access.rs`、`api/ollama.rs`、`api/vision_compat.rs`

**Interfaces:**

- Consumes: `PUBLIC_CATALOG_CACHE`、`PUBLIC_CATALOG_BUILD`、`active_manifests`、`RoutingSnapshot`、`generation()`。
- Produces: 内部缓存层 `CatalogCacheKey { generation, accounts: Arc<RoutingSnapshot>, config_rev }`；公共目录与带 scope 目录都命中同一份全量构建结果（或按 scope 过滤后的短 TTL 结果）；构建单飞。

- [ ] **Step 1: 写失败测试**（纯缓存/过滤辅助函数测试）
  - `scoped_catalog_reuses_public_build_without_cross_scope_leak`：相同 generation/snapshot 下，带 Key scope 命中缓存；返回项仍按该 scope 过滤，不包含 scope 之外的模型/提供商。
  - `catalog_cache_invalidates_on_generation_or_snapshot_change`：generation 或账号快照 `Arc` 变化后不命中旧缓存。
  - `collect_models_with_providers_builds_each_provider_once`：同一提供商只走一次 `public_builtin_items`（或提供纯函数断言调用次数）。
- [ ] **Step 2: 运行过滤器确认失败**
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server catalog::view:: -- --nocapture`
- [ ] **Step 3: 实现**
  - `models_response` 去掉 `scope.is_some()` 直接重建的分支：先取/构建公共全量结果（30 秒 TTL + generation/snapshot/config 失效 + 单飞），再按 scope 过滤；带 scope 结果可做短 TTL 缓存（键含 scope 的稳定哈希），失效键与公共缓存一致。
  - `public_builtin_items` 只调用一次；`collect_models_with_providers` 去掉逐提供商重复构建；`advertised_model_ids` 复用同一目录缓存。
  - `session_models` 复用统一缓存，避免每次克隆 1.45 MB 的 `Vec<Value>`（可缓存 `Arc<Vec<Value>>` 或序列化后的 JSON）。
- [ ] **Step 4: 验证**
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server catalog::view:: -- --nocapture` 通过。
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server --no-run` 通过。
  - 业务规则 R2 由 validator 在实现后核对。

### Task 3: `/api/session` 去整包 clone、流式哈希与双序列化

**Files:**

- Modify: `desktop-tauri/src-tauri/server/src/server/api/session.rs`（`get_session`、`session_revision`）

**Interfaces:**

- Consumes: Task 2 的 `session_models` 缓存、现有 `accounts_list::summary_meta` / `list_visible_accounts` 缓存、`ok_json`。
- Produces: `session_revision` 保持完全相同的前 16 位 SHA-256 输出；`get_session` 响应字段与 `unchanged` 语义不变。

- [ ] **Step 1: 写失败测试**
  - `session_revision_ignores_dynamic_timestamps`：仅 `pluginStartup.now` 或 `accounts.sorting.updatedAt` 变化时 rev 相同。
  - `session_revision_matches_legacy_canonical_serialization`：同一 payload 的新旧算法输出相同（固定样例，防止格式变化）。
  - `session_revision_changes_when_provider_groups_change` 现有用例继续通过。
- [ ] **Step 2: 运行过滤器确认失败**
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server session:: -- --nocapture`
- [ ] **Step 3: 实现**
  - 构造 payload 时先不写入 `pluginStartup.now` 与 `accounts.sorting.updatedAt`，用流式 `serde_json::to_writer` 写入 `Sha256`（前缀 `m1`/`m0` 不变）计算 rev；命中 `unchanged` 时直接早退；否则再补回动态时间戳并写回 `rev`/icon 字段，避免整包 `clone()` 和 5.9 MB 字符串分配。
  - 模型目录使用 Task 2 的缓存，避免重复构建；响应仍走现有 JSON 序列化一次。
- [ ] **Step 4: 验证**
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server session:: -- --nocapture` 通过。
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server --no-run` 通过。
  - R3 由 validator 核对（字段、rev、unchanged 语义）。

### Task 4: 路由工作台、并发视图与 sticky 去掉全量 `store.load()` 与双重序列化

**Files:**

- Modify: `desktop-tauri/src-tauri/server/src/server/api/routing_workspace.rs`（`workspace_response`、`workspace_json`、`get_sticky`）
- Modify: `desktop-tauri/src-tauri/server/src/server/api/routing_parallel.rs`（`view`）
- Read: `core/account_store/snapshot.rs`、`core/account_store/store_view.rs`、`core/routing_workspace/global_accounts.rs`、`core/providers/catalog/view.rs`

**Interfaces:**

- Consumes: `store.routing_snapshot()`、`store.snapshot(&routing_snapshot(), UserFacing)`、`accounts_list` 缓存、Task 2 的 `advertised_model_ids` 缓存。
- Produces: `workspace_response` 用流式哈希计算 `snapshotRev` 并直接返回序列化后的响应体；`workspace_json`/`routing_parallel::view` 不再获取 `store.guard()` 与 `store.load()`。

- [ ] **Step 1: 核对字段需求**：确认 `legacy_snapshot` 与工作台/并行视图是否读取解密字段、代理或隐藏账号；若只需公开字段，使用 `routing_snapshot().public_accounts` / `UserFacing` 快照，若确需解密字段则改用已有 `list_visible_accounts()` 缓存并在锁外组装。
- [ ] **Step 2: 写失败测试**
  - `workspace_rev_is_stable_when_only_updated_at_changes`：仅动态时间戳变化时 `snapshotRev` 不变。
  - `workspace_rev_matches_legacy_hash`：固定样例上新旧算法哈希一致。
  - `parallel_view_does_not_need_store_guard`：纯函数/辅助层测试确认视图组装只依赖传入快照。
- [ ] **Step 3: 实现**
  - `workspace_response` 移除整包 `serde_json::to_vec(&value)` 后再返回 `Value` 的路径：用 `to_writer` 流式喂给 `Sha256`，命中 `requested_rev` 返回 `{unchanged, snapshotRev, updatedAt}`；未命中时在序列化输出中包含 `snapshotRev`，避免二次序列化。
  - `routing_parallel::view` 去掉 `guard + load`，复用 `account_snapshot`；`ChatRoutingIndex::build()` 结果按 generation 缓存（复用 Task 2 的目录缓存或目录内静态索引）。
  - `get_sticky`（307 KB）使用同一快照读取路径，不再阻塞/全量读库。
- [ ] **Step 4: 验证**
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server routing_workspace:: -- --nocapture` 与 `routing_parallel:: -- --nocapture` 通过。
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server --no-run` 通过。
  - R3 由 validator 核对。

### Task 5: 更新与插件检查改为后台刷新 + 前端轮询（R1）

**Files:**

- Modify: `desktop-tauri/src-tauri/server/src/server/api/plugins.rs`（`check_script_updates`、`check_update`、`release`）
- Modify: `desktop-tauri/src-tauri/server/src/server/api/update.rs`（`entry` 的 `/api/update/check`）
- Modify: `desktop-tauri/src-tauri/server/src/server/core/update/check.rs`（`checked_result`、`check`/`claim_check` 启动路径）
- Modify: `desktop-tauri/src-tauri/server/src/server/core/maintenance/tasks.rs`（`check_magpie_for_plugins_page` 改为触发并返回当前状态）
- Modify: `desktop-tauri/src-tauri/server/src/server/core/plugin_host/catalog.rs`、`core/plugin_host/third_party/catalog.rs`、`core/plugin_host/script/*`
- Modify: `desktop-tauri/ui-islands/src/islands/plugins-page.tsx`（`check`、`refreshStore`）、`desktop-tauri/ui-islands/src/islands/update-panel.tsx`、`update-shared.ts`、`desktop-tauri/src-tauri/src/commands/desktop.rs`（`check_update` 调用方路径保持响应解析兼容）

**Interfaces:**

- Consumes: 现有 `catalog_status()`、`plugin_host::catalog::snapshot()`、`plugin_host::updates()`、`checked_result/checking` 字段、`launch_magpie_for_refresh`。
- Produces:
  - `check_update()` 等返回当前快照并带 `checking: true/false`；后台任务使用现有单飞/claim，重复请求不重复启动。
  - 前端在 `checking` 期间每 2 秒轮询对应 GET 端点（最长 75 秒），完成后展示结果与错误。

- [ ] **Step 1: 写失败测试 / 行为用例**
  - `checked_result_reports_checking_without_blocking`（`core/update/check.rs`）：已有检查进行中时 `checked_result` 返回上次结果 + `checking: true`。
  - `plugin_check_endpoints_return_current_snapshot_while_refreshing`：用可注入的刷新触发器断言端点立即返回而不 await 外网（若无现成测试夹具，以最小 handler 辅助函数测试断言不调用阻塞等待）。
  - `plugin_check_concurrent_requests_reuse_single_flight`：两次触发只产生一次刷新。
- [ ] **Step 2: 运行过滤器确认失败**
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server update:: -- --nocapture`（如模块名不同以实际模块为准）
- [ ] **Step 3: 实现**
  - `/api/update/check`：不再 await 网络；调用后台触发（保留手动绕过冷却的 `ManualBackoff::Bypass` 语义）并立即返回 `checked_result`（`checking: true`）；`/api/update/status` 继续返回最新状态。
  - `/api/plugins/update`：触发 `catalog::refresh(true)` 与 `third_party::catalog::refresh_all(true)` 后台单飞，立即返回当前 `updates()` 合并结果 + `checking`；`release` 同样后台触发 script 目录刷新 + icons wake + 两个目录刷新，返回当前 `snapshot()` + `checking`；`scripts/check` 改为 `launch_magpie_for_refresh()` + 返回 `script::catalog_status()` + `checking`。
  - `catalog::refresh`/`refresh_all` 的 Deferred 等待仍保留给后台任务内部，但 HTTP 入口不再 await；检查中返回上次结果，失败写入 `error/reason` 或 `lastError`。
  - 前端 `plugins-page.tsx`：`check`/`refreshStore` 发起请求后若 `checking` 为 true，按 2 秒轮询直到 false/超时（75 秒），期间按钮保持忙碌；超时提示错误并恢复。`update-panel.tsx` 复用现有 `/api/update/status` 60 秒轮询逻辑，在点击检查返回 `checking` 时改为短间隔轮询直到结束。
  - 检查桌面壳 `checkUpdate` 与移动端/旧页面调用方对新增 `checking` 字段的兼容性（仅新增字段，不删原字段）。
- [ ] **Step 4: 验证**
  - 后端：`cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server <上述过滤器> -- --nocapture`、`--no-run` 通过。
  - 前端：`cd desktop-tauri/ui-islands && npm run typecheck` 通过；若改动了 `plugins-page.tsx`，`npm run build` 生成产物并按 `git status --short` 确认未混入无关产物改动（构建产物是否保留在工作区由用户确认，本轮不提交）。
  - R1 由 validator 核对。

### Task 6: 目录消费者与小接口去重复构建（R8 涉及项）

**Files:**

- Modify: `desktop-tauri/src-tauri/server/src/server/core/tool_services/image_config.rs`
- Modify: `desktop-tauri/src-tauri/server/src/server/api/vision_compat.rs`
- Modify: `desktop-tauri/src-tauri/server/src/server/core/account_warmup/targets.rs`（`config_payload` 等）
- Modify: `desktop-tauri/src-tauri/server/src/server/api/tools.rs`、`core/tool_services/mod.rs`
- Modify: `desktop-tauri/src-tauri/server/src/server/api/custom_providers.rs`
- Modify: `desktop-tauri/src-tauri/server/src/server/api/model_access.rs`（如未在 Task 2 完成）

**Interfaces:**

- Consumes: Task 2 的目录快照缓存、`routing_groups::choices/catalog_model`、`available_image_models`。
- Produces:
  - `image_config::management_view`/`validate_target` 接受预计算好的图片模型列表与账号快照索引，每次请求只构建一次。
  - `warmup::config_payload` 不再克隆全部账号，只投影所需字段。
  - `tools::get_servers` 落入阻塞池（若存在同步重活）或复用缓存；`vision_compat::view` 从目录缓存取模型能力。
  - `custom_providers::get_custom_providers` 的定价/能力补齐全量结果按配置版本/定价版本缓存 30 秒。

- [ ] **Step 1: 写失败测试**
  - `image_config_management_view_builds_catalog_once`：用计数/纯函数辅助断言 `available_image_models` 只调用一次（或校验新辅助函数只接收一次预计算结果）。
  - `validate_target_uses_snapshot_index_for_account_lookup`：不存在的账号与不满足路由的账号仍返回原错误信息；存在且启用账号通过（保持原行为）。
  - `custom_provider_enrichment_cache_invalidates_on_config_change`：配置/定价版本变化后重新补齐。
- [ ] **Step 2: 运行过滤器确认失败**
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server image_config:: -- --nocapture`
- [ ] **Step 3: 实现**
  - `image_config`：`management_view` 先算一次 `available_image_models` 与 `routing_snapshot`，把两者传给 `validate_target`；账号存在性判断改用快照索引（id/enabled/provider/hasCredentials）而非逐个 `store.get_session_by_id`。`save` 校验后返回的视图复用同一份模型列表，避免重复构建。
  - `vision_compat::view`：`routing_groups::choices` 与 `catalog_model` 改用目录缓存（Task 2）；确认 `spawn_blocking` 保留。
  - `warmup/targets`：把克隆全部账号改为从 `routing_snapshot`/轻量列表投影所需字段；保留原账号筛选与显示字段结果。
  - `tools::get_servers`：若 `list_services` 含阻塞读取，移入 `spawn_blocking`；`service_info` 中重复查找保持等价。
  - `custom_providers`：按 `config` revision + 定价 settings revision 缓存 enrich 结果 30 秒（R8），响应字段不变。
- [ ] **Step 4: 验证**
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server image_config:: -- --nocapture` 与 `--no-run` 通过。
  - R8 由 validator 核对。

### Task 7: 阻塞隔离与数据库读路径（keys、usage 快照、stats、settings bootstrap、system-info）

**Files:**

- Modify: `desktop-tauri/src-tauri/server/src/server/api/keys_api.rs`（`list_json` 用量/额度缓存）
- Modify: `desktop-tauri/src-tauri/server/src/server/api/system_info.rs`
- Modify: `desktop-tauri/src-tauri/server/src/server/api/settings_bootstrap.rs`
- Modify: `desktop-tauri/src-tauri/server/src/server/api/accounts_usage_snapshot.rs`、`core/usage_query.rs`、`core/usage_records.rs`
- Modify: `desktop-tauri/src-tauri/server/src/server/api/stats_api.rs`（`stats_credits` 查询路径）
- Modify: `desktop-tauri/src-tauri/server/src/server/api/accounts_list.rs`、`core/accounts_list.rs`（`/api/accounts` 与 `/api/accounts/sorting` 的重复构造/序列化）

**Interfaces:**

- Consumes: 现有 `blocking::run/in_place`、`routing_snapshot`、`key_quota::usage_summary`、`key_usage::snapshots_all`、`usage_query::snapshot_with_rev`。
- Produces:
  - `list_keys` 的 7 天用量/额度汇总最多 10 秒缓存（R7），Key 写入立即失效。
  - `system-info` 所有同步数据库/账号/清单读取移入 `spawn_blocking`，响应字段/降级 null 语义不变。
  - `settings-bootstrap` 去掉 `read_json` 的 JSON 序列化→反序列化往返（改为直接调用各视图构造函数，或至少把阻塞读移出运行时）；返回键与字段不变。
  - `accounts_usage_snapshot` 响应缓存最多 5 秒（R5），`usage_query::snapshot_with_rev` 不再重复克隆大数组。
  - `stats_credits` 慢查询：只做最小改动（保持 spawn_blocking；确认是否重复加载账号快照/多次查询，能合并则合并；索引调整归 Task 12）。

- [ ] **Step 1: 写失败测试**
  - `keys_usage_summary_cached_for_ten_seconds_and_invalidated_on_key_write`（纯缓存层测试，避免依赖真实网络）。
  - `system_info_runs_db_reads_off_async_thread`（结构/辅助函数断言，或保留原响应快照对比测试）。
  - `usage_snapshot_cache_respects_results_rev_boundary`：相同 rev 命中缓存、不同 rev 重新读取。
- [ ] **Step 2: 运行过滤器确认失败**
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server keys_api:: -- --nocapture`
- [ ] **Step 3: 实现**
  - `keys_api::list_json`：缓存 `usage_summary`/`snapshots_all` 汇总结果 10 秒；`api_keys` 写入与配额修改处调用失效钩子；其余组装保持原字段。
  - `system_info.rs`：async handler 内所有 `stored_schema_version`、`list_accounts`、`managed_manifests` 等同步读取放入 `tokio::task::spawn_blocking`，结果按原 `null` 降级逻辑组装。
  - `settings_bootstrap.rs`：逐个替换 `read_json` 往返，直接调用对应模块的构造/读取函数并保持外层字段名；保留并行 `tokio::join!`。
  - `accounts_usage_snapshot`: 在 `accounts_usage_snapshot` 与 `usage_query::snapshot_with_rev` 外层增加 5 秒响应缓存（键含 `resultsRev`/ids 范围）；`snapshot` 内避免对大 Vec 做多余 clone。
  - `stats_credits`：先读 `store.routing_snapshot().public_accounts`（已是 Arc 快照）避免克隆；若 SQL 每次扫描大表，记录查询交给 Task 12 的索引/归档项，不在本任务改口径。
- [ ] **Step 4: 验证**
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server keys_api:: -- --nocapture` 与 `--no-run` 通过。
  - R5/R7/R8 由 validator 核对。

### Task 8: 超大响应与外部上游状态查询（export、logs、批量 usage、growth/onboarding）

**Files:**

- Modify: `desktop-tauri/src-tauri/server/src/server/core/account_transfer.rs`（`export_accounts`）
- Modify: `desktop-tauri/src-tauri/server/src/server/api/accounts.rs`（`export_accounts` 入口）
- Read/Modify: 日志下载 handler（`desktop-tauri/src-tauri/server/src/server/api/logs_api.rs` 或 `logging` 模块中 `/api/logs/download` 对应函数）
- Modify: `desktop-tauri/src-tauri/server/src/server/api/accounts_usage.rs`、`core/usage_query.rs`
- Modify: `desktop-tauri/src-tauri/server/src/server/api/growth.rs`、`api/onboarding.rs`

**Interfaces:**

- Consumes: Task 1 的压缩上限、`blocking::run`、`usage_query::query_all`、`jobs` 任务系统、`adapter.admin_action` / `claim_status`。
- Produces:
  - 导出在锁内仅快速拷贝/解密所需记录，锁外生成 payload；入口运行在阻塞池；输出内容可重新导入（R4）。
  - 日志下载运行在阻塞池并可用 gzip，文件名与内容不变（R4）。
  - 批量 `GET /api/accounts/usage`（无 `id`）立即返回最近快照并后台刷新（R5），带 `id` 保持同步实时。
  - `GET /api/accounts/{id}/growth` 成功结果缓存 60 秒，`?refresh=1` 强制刷新（R6）；`onboarding` 的 `refresh` 记忆语义不变，只确保异步等待不占用运行时线程。

- [ ] **Step 1: 写失败测试**
  - `export_accounts_roundtrip_preserves_importable_records`：小样例导出→导入结果一致（字段完整；不依赖 13.5 MB 全量）。
  - `batch_usage_without_id_reads_snapshot_and_schedules_refresh`：不打开上游网络/任务完成等待即可返回；带 id 走单账号实时路径。
  - `growth_status_cache_invalidated_by_refresh_and_not_caching_errors`。
- [ ] **Step 2: 运行过滤器确认失败**
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server account_transfer:: -- --nocapture`
- [ ] **Step 3: 实现**
  - `export_accounts`：`with_lock` 内只复制账号记录（或快速构造导出原始条目），解密/字段清洗/`customProviders`/`scriptPluginIdentities` 移到锁外；`api::accounts::export_accounts` 改为 `blocking::run`；依靠 Task 1 压缩处理大响应。
  - 日志下载：定位返回 5.4 MB 正文的位置，移出 async worker、必要时流式输出并保持下载头不变。
  - `accounts_usage::accounts_usage`：`id` 为空时读 `usage_query` 最近快照（合并进行中任务的当前状态）并触发后台刷新（复用现有 `start`/sweep 机制，单飞）；有 `id` 保持 `query_all` 实时查询。
  - `growth::status`：按账号 ID 缓存成功结果 60 秒；请求带 `refresh=1` 时跳过缓存并刷新；失败不缓存、返回原错误。确认 `onboarding` 的 `claim_status(refresh=false)` 不额外打上游（如仍有直连等待，移入阻塞池/沿用现有记忆，不改变语义）。
- [ ] **Step 4: 验证**
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server account_transfer:: -- --nocapture`、`usage_query:: -- --nocapture` 与 `--no-run` 通过。
  - R4/R5/R6 由 validator 核对。

---

## Phase P0-模型：模型请求响应时间专项（`/v1/*`、`/claude-desktop/*`、`/v1beta/*`）

> 原则：只去掉每个模型请求重复做的 CPU、同步落库与等待，保留对外响应字节、状态码、重试策略、流式合并语义与统计口径。`keepalive` 8 秒宽限、同包去重最多 45 秒等待、模型解析的阻塞池调度、重试/冷却策略与 timing 口径本次不改（若需调整须另立规则）。M1 与 M6 改变行为，须先确认 R10/R11；M2–M5 不改变对外行为，按 R12/R13 不变量核对。

### Task M1: 模型请求记账移出响应关键路径（R10）

**Files:**

- Modify: `desktop-tauri/src-tauri/server/src/server/api/record_persist.rs`（有界 FIFO 记账队列、单写线程与 flush 钩子；`persist` 由 worker 调用）
- Modify: `desktop-tauri/src-tauri/server/src/server/api/request_prepare.rs`（`record_started` 改为投递队列，仍在 handler 内同步入队）
- Modify: `desktop-tauri/src-tauri/server/src/server/api/pipeline.rs`（`RecordContext` 可克隆/可发送；流式 `settle` 仍投递终态）
- Modify: 受影响测试调用点（如 `api/model_test.rs` 及依赖收尾记账立即可见的测试，用 flush 同步；不改变原断言口径）

**Interfaces:**

- Consumes: 现有 `RequestStats::record_started`、`record_with_limiter`、`persist`、`blocking::in_place`。
- Produces: `record_entry` 与 `request_prepare::record_started` 同步入队后立即返回；后台单线程按入队顺序串行写入（同请求 started 先于终态）；队列容量有界（默认 1024），`try_send` 满载或 worker 不可用时回退原同步路径不丢记录。

- [ ] **Step 1: 写失败测试**
  - `record_queue_preserves_enqueue_order`：先入 started 后入终态，worker 顺序一致且 flush 后全部完成。
  - `record_queue_falls_back_when_full_or_closed`：小容量队列满/已关闭时任务回到调用方同步执行（注入计数任务验证，不依赖真实网络）。
- [ ] **Step 2: 运行过滤器确认失败**
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server record_persist:: -- --nocapture`
- [ ] **Step 3: 实现**
  - 在 `record_persist.rs` 用 `OnceLock` + 有界通道（如 `std::sync::mpsc::sync_channel`）+ 独立线程（如 `record-writer`）建立单写队列；Job 包含 `Started{...}` 与 `Finished{context, fallback_error}`；`Finished` 入队前克隆 `RecordContext`（`telemetry` 仍共享，上下文在入队时定稿），worker 顺序执行原 `record_started` / `persist` 逻辑，不再 `blocking::in_place`。
  - `record_entry` 与 `request_prepare::record_started` 只做入队（不持锁、不在 runtime 线程做 SQLite）；`try_send` 失败（Full/Disconnected）时回退现有同步执行。入队发生在 `DisconnectGuard` 创建前且为同步非 await 步骤，不引入可取消窗口。
  - `RecordingStream::settle` 仍在 EOF/丢弃点完成 telemetry timing 收口并入队终态，再 `unregister`；`guard.complete()` 时机不变。提供 `flush_record_queue()` 供测试与验收等待队列排空。
  - 不改变 `RequestStats` 内部 SQL、字段、保留期与统计口径；其他同步读取接口不动。
- [ ] **Step 4: 验证**
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server record_persist:: -- --nocapture` 与 `--no-run` 通过。
  - 依赖同步落库的现有测试加 `flush_record_queue()` 后按原断言通过（只跑相关过滤器，不做全量对话回归）。
  - R10 由 validator 核对（队列满回退、FIFO、响应/EOF 不等待写库、既有字段最终一致）。

### Task M2: 配置快照共享，去每请求整包 `RuntimeConfig` 克隆（R13）

**Files:**

- Modify: `desktop-tauri/src-tauri/server/src/server/config/store.rs`（`CONFIG` 内部改存 `Option<Arc<RuntimeConfig>>`；新增 `current_arc()`；`current()` 仍返回克隆以兼容其他调用方）
- Modify: `desktop-tauri/src-tauri/server/src/server/config/plugin_task_grants.rs`、`config/model_key_source.rs`（发布点随 `CONFIG` 类型调整）
- Modify: `desktop-tauri/src-tauri/server/src/server/core/upstream/mod.rs:665`（`forward_request` 取 `current_arc()`，提示词借用随快照活到转发结束）
- Modify: `desktop-tauri/src-tauri/server/src/server/core/upstream/vision_compat/mod.rs:42`、`api/pipeline.rs:280`、`api/pipeline.rs:1122`（改用 `current_arc()` 或轻量访问器）

**Interfaces:**

- Consumes: 现有 `config::current()`、`with_raw` 与配置发布路径。
- Produces: `current_arc() -> Arc<RuntimeConfig>`；配置更新仍在写锁内原子替换快照，热路径零整包克隆、无过期快照。

- [ ] **Step 1: 写失败测试**
  - `current_arc_reflects_config_update`：更新配置后 `current_arc()` 指向新快照，旧 Arc 保持旧值。
  - `config_snapshot_stays_alive_during_request`（辅助/借用生命周期用例）：请求持有的快照在并发更新后仍可读。
- [ ] **Step 2: 运行过滤器确认失败**
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server config:: -- --nocapture`
- [ ] **Step 3: 实现**
  - `CONFIG` 值改为 `Option<Arc<RuntimeConfig>>`；所有发布/更新点构造新 Arc 或 `Arc::make_mut` 后替换；读辅助按 `.as_ref().map(Arc::clone)` 调整。
  - `current()` 保持原签名与行为（从 Arc 克隆，供非热路径）；新增 `pub(crate) fn current_arc() -> Arc<RuntimeConfig>`；仅改上述热路径调用点，其余 60+ 调用点不动。
  - 不改变配置解析、默认值与「更新后下一请求立即生效」语义。
- [ ] **Step 4: 验证**
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server config:: -- --nocapture` 与 `--no-run` 通过。
  - R13 中配置即时生效由 validator 核对。

### Task M3: 路由组投影与路由快照去全量账号深克隆（R12）

**Files:**

- Modify: `desktop-tauri/src-tauri/server/src/server/core/upstream/route_context.rs`（`capture_request_with_vision`、`for_vision_target`、`accounts()`）
- Modify: `desktop-tauri/src-tauri/server/src/server/core/routing_groups.rs`（新增 `&[&Value]` 投影入口并保留现有包装）
- Read: `core/upstream/account_admission.rs`（确认现有调用与测试不受影响）

**Interfaces:**

- Consumes: `store.routing_snapshot()` 的 `Vec<Arc<Value>>`、`routing_groups::project_with_vision`、`account_order::sorting_for_routing`。
- Produces: 投影直接借用快照账号引用，不再逐请求深克隆全部账号 `Value`；`GroupProjection` 与既有调用方结果不变。

- [ ] **Step 1: 写失败测试**
  - `group_projection_borrows_snapshot_accounts`：固定样例下引用切片投影与 `&[Value]` 版本输出（候选顺序、blocked 原因与字段）一致。
  - `routing_candidate_order_matches_legacy`：固定账号/配置下候选顺序、`routingPriority` 与优化前一致。
- [ ] **Step 2: 运行过滤器确认失败**
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server routing_groups:: -- --nocapture`
- [ ] **Step 3: 实现**
  - `routing_groups.rs` 增加 `project_with_vision_refs(group, accounts: &[&Value], ...)`（及 `project_refs`），现有 `project_with_vision(&[Value])` 转调；`capture_request_with_vision` / `for_vision_target` 从 `snapshot.accounts` 收集 `Vec<&Value>` 直接传入，去掉全量 `Value` 深克隆。
  - `route_context::accounts()` 按 `(provider, account_id)` 建一次索引，替代逐候选 `accounts.iter().find(...)` 的线性查找；只克隆最终入选账号。`capture_with` 的排序/positions 口径不改（如需缓存按账号 revision + 配置 revision 失效）。
- [ ] **Step 4: 验证**
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server routing_groups:: -- --nocapture`、`route_context::`（如存在测试）与 `--no-run` 通过。
  - R12 由 validator 核对。

### Task M4: 发送体与哈希热路径减分配（R13）

**Files:**

- Modify: `desktop-tauri/src-tauri/server/src/server/core/service_tier.rs`（`apply_to_route_body` 仅在需要修改时克隆请求体）
- Modify: `desktop-tauri/src-tauri/server/src/server/core/upstream/provider_loop.rs`（原生订阅路径仅在 `strip_internal_fields` 返回 `Owned` 时替换；去掉无内部字段时的 `.into_owned()` 整包克隆）
- Modify: `desktop-tauri/src-tauri/server/src/server/api/pipeline.rs`（`sha256_hex` 用十六进制查表替代逐字节 `format!`）
- Read: `core/protocol/mod.rs`（`strip_internal_fields` 维持现有借用/克隆语义）

**Interfaces:**

- Consumes: `service_tier::apply_to_route_body`、`strip_internal_fields`、`pipeline::sha256_hex`。
- Produces: 出站 body、`ServiceTierDecision`、去重键与现有实现逐字节/逐字段一致。

- [ ] **Step 1: 写失败测试**
  - `service_tier_preserves_output_for_supported_unsupported_and_absent`：支持/不支持家与客户端/账号/全局默认组合下输出与决策字段一致，无变更时走借用路径。
  - `sha256_hex_matches_known_vector`：固定输入输出标准 SHA-256 小写十六进制（如已有用例则复用）。
- [ ] **Step 2: 运行过滤器确认失败**
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server service_tier:: -- --nocapture`
- [ ] **Step 3: 实现**
  - `apply_to_route_body`：先判定提供商是否支持 `service_tier` 与 body 是否携带该字段；无需修改时直接返回原体（借用/Cow，不 clone）；需要修改时只 clone 一次并保持返回类型与决策字段不变。
  - `provider_loop.rs` 原生路径：`strip_internal_fields(&plan.body)` 为 `Cow::Borrowed` 时保留原 `plan.body`，仅 `Cow::Owned` 时赋值；`send.body` 的 `strip_internal_fields` 可按 `send_cache` 项复用结果（若类型允许），无变更时保持借用。
  - `sha256_hex`：查表写十六进制，保持 64 位小写输出。
- [ ] **Step 4: 验证**
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server service_tier:: -- --nocapture`、`pipeline::tests` 相关用例与 `--no-run` 通过。
  - R13 由 validator 核对。

### Task M5: SSE 解析与流式旁路采样减分配（R13）

**Files:**

- Modify: `desktop-tauri/src-tauri/server/src/server/core/upstream/sse.rs`
- Modify: `desktop-tauri/src-tauri/server/src/server/core/upstream/stream_timing.rs`
- Modify: `desktop-tauri/src-tauri/server/src/server/core/upstream/usage_normalize.rs`（仅慢路径合并减分配）
- Read: `api/pipeline.rs`（`RecordingStream`/`TerminalScan` 逐片处理，本任务不新增克隆）

**Interfaces:**

- Consumes: 现有 `ReasoningCoalescer` 帧策略、`StreamTimingTracker` 采样口径、`UsageStream` 补全规则。
- Produces: 输出帧字节、合并粒度与统计摘要不变；每分片/每行临时分配减少。

- [ ] **Step 1: 写/补充回归测试**
  - `coalescer_preserves_frame_bytes_for_mixed_utf8`：合法 UTF-8 与非法字节异常帧输出与现有行为一致。
  - `stream_timing_feed_splits_events_identically`：分片边界、半事件、末尾无空行下摘要与逐事件实现一致（用 `feed_at` 确定性时间）。
- [ ] **Step 2: 运行过滤器确认失败**
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server sse:: -- --nocapture`
- [ ] **Step 3: 实现**
  - `ReasoningCoalescer::push`：完整行先尝试 `std::str::from_utf8` 借用 `&str`，仅非法 UTF-8 才 `from_utf8_lossy` 生成 Cow，去掉每行 `to_string()` 分配；`tail` 仍一次 drain。
  - `handle_line` 保持 JSON 解析后原字节透传语义；`delta_frame` 去掉无谓的额外 `Value`/`String` 复制（输出逐字节不变）；`acc.chars().count()` 如改为维护计数须保证合并阈值不变。
  - `StreamTimingTracker::feed_at`：在 `pending` 上用游标遍历完整事件并直接借用切片传给 `consume_event`，循环结束一次 `drain(..cursor)`，去掉逐事件 `to_vec()` + `drain`；时间戳、截断与上限行为不变。
  - `UsageStream`：慢路径合并完整行时复用一次预分配缓冲/借用切片，保持「完整行一起下发」与 `usage` 改写字节不变；快路径条件不改。
- [ ] **Step 4: 验证**
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server sse:: -- --nocapture`、`stream_timing` 过滤器与 `--no-run` 通过。
  - R13 由 validator 核对（重点：字节一致、合并策略不变）。

### Task M6: 修复三处模型入口 telemetry 被二次构造遮蔽（R11）

**Files:**

- Modify: `desktop-tauri/src-tauri/server/src/server/api/chat.rs:170-175`（`chat_completions`）
- Modify: `desktop-tauri/src-tauri/server/src/server/api/protocol.rs:304-310`、`:651-657`（`responses`、`messages`）
- Read/Test: `core/upstream/usage/model_key.rs`、`core/upstream/usage.rs`

**Interfaces:**

- Consumes: `RequestTelemetry::with_model_key`（已 `ensure_id(&new_request_id())`）、`note_downstream_request_id`、`capture_prompt_request`、`set_key`、`set_live_sink`。
- Produces: 每个请求只存在一个 telemetry 实例；`telemetry_id` 一致用于进行中行、取消令牌、live sink、调试与终态记账。

- [ ] **Step 1: 写失败测试**
  - `model_entry_keeps_model_key_and_downstream_request_id`：三处入口创建 telemetry 后 `model_key_source()`、`downstream_request_id` 与 prompt 采集均保留，id 只生成一次。
- [ ] **Step 2: 运行过滤器确认失败**
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server usage:: -- --nocapture`（按实际测试模块过滤）
- [ ] **Step 3: 实现**
  - 删除三处 `let telemetry = Arc::new(RequestTelemetry::with_id());`；统一在 `with_model_key` 实例上调用 `note_downstream_request_id`、`set_key`、`capture_prompt_request`（`chat.rs` 的 prompt 采集位置保持在遮蔽原有顺序之后、使用同一实例）；`telemetry_id = telemetry.snapshot().id` 取该实例 id。
  - 不改 `with_model_key` 语义与其他入口（embeddings/gemini/assistant/images 等无遮蔽）。
- [ ] **Step 4: 验证**
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server usage:: -- --nocapture` 与 `--no-run` 通过。
  - R11 由 validator 核对（三处入口字段与日志归属）。

---

## Phase P1：结构性改造

### Task 9: 统一目录与账号快照服务（字节缓存 + 后台重建 + 单飞）

**Files:**

- Modify: `desktop-tauri/src-tauri/server/src/server/core/providers/catalog/view.rs`、`catalog.rs`、`catalog/snapshot.rs`
- Modify: `desktop-tauri/src-tauri/server/src/server/core/account_store/snapshot.rs`、`store_view.rs`
- Modify: `desktop-tauri/src-tauri/server/src/server/core/blocking.rs`
- Read: `core/providers/catalog/snapshot/validation.rs`、`core/routing_groups.rs`、`api/session.rs`、`api/accounts_list.rs`

**Interfaces:**

- Consumes: Task 2/3/4/6/7 的缓存与快照入口。
- Produces:
  - 统一的生效版本键：`generation()` + 账号 revision/metadata/data_version + 配置 revision；任一变化立即失效并由后台任务重建，请求方在 TTL 到期后命中旧值并触发后台刷新（stale-while-revalidate）。
  - 大响应字节缓存：`/api/session`、`/api/accounts`、`/v1/models`、`/api/routing/workspace`、`/api/routing/parallel` 按版本键缓存已序列化 JSON 字节；命中时直接返回 `Response`，避免重复 `Value` 组装。
  - 单飞构建：同一键的并发请求只触发一次重建，其他请求等结果或返回旧值。

- [ ] **Step 1: 写失败测试**
  - `snapshot_returns_stale_value_while_rebuild_runs_and_refreshes_next_time`：TTL 过期后第一次读取返回旧值且只触发一次后台重建，完成后下次返回新值。
  - `serialized_response_cache_invalidates_on_account_or_config_revision`：版本键变化后不命中旧字节。
  - `single_flight_does_not_duplicate_build`：并发多请求只调用一次构建函数。
- [ ] **Step 2: 运行过滤器确认失败**
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server `（按新增测试模块名过滤，如 `snapshot::tests`）
- [ ] **Step 3: 实现**
  - 把目录缓存与账号 `routing_snapshot`/`list_snapshot` 的失效键统一到同一组 revision 源（`db::revisions`、config revision、catalog generation、metadata revision），替换各接口自己的局部缓存/时间戳比较。
  - 为大响应增加字节缓存（键 = 端点 + 参数 + 版本键），构建在阻塞池执行；缓存命中直接返回 `Response`（含 Content-Length），配合 Task 1 压缩层。
  - 把 TTL 到期、版本变化时的重建改为后台 `spawn_task`（已有 `routing_snapshot` 的 stale-while-revalidate 模式），首轮无旧值时才同步等单飞结果。
- [ ] **Step 4: 验证**
  - 新增测试过滤器与 `--no-run` 通过。
  - R2/R3/R8 由 validator 核对。

### Task 10: 读路径去全局锁与解密隔离，补齐快照索引

**Files:**

- Modify: `desktop-tauri/src-tauri/server/src/server/core/account_store/store.rs`、`store_view.rs`、`snapshot.rs`
- Modify: `desktop-tauri/src-tauri/server/src/server/api/routing_workspace.rs`、`api/routing_parallel.rs`（清理 Task 4 遗留）
- Modify: `desktop-tauri/src-tauri/server/src/server/core/tool_services/image_config.rs`、`core/account_warmup/targets.rs`
- Modify: `desktop-tauri/src-tauri/server/src/server/core/account_transfer.rs`
- Audit: `grep -rn 'store\\.load\\|store\\.guard\\|with_lock' server/src/server/api server/src/server/core` 逐项确认读路径是否仍需全量加载

**Interfaces:**

- Consumes: Task 9 的统一快照服务与版本键。
- Produces:
  - 读接口不再获取粗粒度 `Mutex<()>` 做全量 `store.load()`；需要解密字段的路径（导出）在锁内快速拷贝原始记录、锁外解密/清洗；其余只读接口使用带索引的账号快照。
  - 快照内新增按需索引：`id -> enabled/provider/hasCredentials/visible/session_numeric` 等，替代逐账号查找与遍历。

- [ ] **Step 1: 写失败测试**
  - `routing_workspace_does_not_acquire_store_write_lock`：在持有无关读写锁的场景下读视图不阻塞（或通过辅助层断言不调用 `guard/load`）。
  - `export_snapshot_copies_records_under_lock_and_decrypts_outside`：小样例导出结果完整；锁外阶段可执行（测试通过回调/阶段标记）。
  - `snapshot_index_matches_public_accounts`：索引里的启用/提供商/可见性字段与 `public_accounts` 一致。
- [ ] **Step 2: 运行过滤器确认失败**
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server account_store:: -- --nocapture`
- [ ] **Step 3: 实现**
  - 清理 `workspace_json`、`routing_parallel::view`、`image_config::validate_target`、`warmup` 等剩余的 `guard + load`；统一改用快照/索引。
  - `account_transfer::export_accounts`：锁内只 `collect` 原始记录到 Vec（快速复制），锁外做 `to_export_record` 解密与 JSON 组装；`exportedAt` 与字段保持。
  - 快照构建时同步建立索引并随快照 `Arc` 共享，避免请求时重建。
- [ ] **Step 4: 验证**
  - `account_store::` 新测试与 `--no-run` 通过。
  - 不扩大为全面并发压力测试（除非用户要求）。

### Task 11: 重任务隔离与外部调用有界

**Files:**

- Modify: `desktop-tauri/src-tauri/server/src/server/core/blocking.rs`
- Modify: `desktop-tauri/src-tauri/server/src/server/core/maintenance/tasks.rs`
- Modify: `desktop-tauri/src-tauri/server/src/server/core/plugin_host/catalog.rs`、`third_party/catalog.rs`、`script/*`
- Modify: `desktop-tauri/src-tauri/server/src/server/core/update/check.rs`
- Modify: `desktop-tauri/src-tauri/server/src/server/core/runtime_capacity.rs`（仅接入已有容量判断）

**Interfaces:**

- Consumes: 现有 `blocking::run/in_place`、`runtime_capacity::limits()`、`spawn_task`、任务状态 claim 机制。
- Produces:
  - 目录构建、快照重建、导出、大 SQL 聚合、插件目录刷新、上游状态查询统一走阻塞池/后台任务；同一类重任务有界并发与单飞，不在 async worker 上同步等待网络或磁盘。
  - 后台任务遵守现有 `runtime_capacity` 低负载门控（不新增调度系统）。

- [ ] **Step 1: 写失败测试**
  - `blocking_tasks_are_bounded_and_single_flight`：并发提交同一重任务只执行一次/受并发上限约束。
  - `background_refresh_skips_when_runtime_capacity_zero`：高负载时后台任务不启动，保留旧结果。
- [ ] **Step 2: 运行过滤器确认失败**
  - `cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server blocking:: -- --nocapture`
- [ ] **Step 3: 实现**
  - 在 `blocking.rs` 增加有界重任务入口（复用 tokio blocking pool 或信号量），把 Task 8/9 中仍直接 `in_place` 或内联 await 的重路径接进来；目录/快照重建按版本键单飞。
  - 检查插件刷新、更新检查、magpie 任务、growth/onboarding 上游调用不再持有全局锁同步等待；保留已有超时与错误消息。
- [ ] **Step 4: 验证**
  - `blocking::` 新测试与 `--no-run` 通过。
  - 只做最小隔离冒烟（可选：高负载模拟跳过后台刷新），不做压测。

---

## Phase 运维：数据库与主机容量（需单独确认 R9）

### Task 12: 数据库历史清理、索引核对与主机容量复核

**Files / 执行对象:**

- 线上容器 `agent2api`（`ssh ezbookkeeping`，`127.0.0.1:3065`）的 SQLite 数据库与主机资源
- 代码侧仅当需要把清理变成定期任务时改动：`desktop-tauri/src-tauri/server/src/server/core/maintenance/*`、启动维护逻辑（另行确认）

**前置条件:** 用户确认 R9，并确认维护窗口；本任务不自动部署、不自动执行线上命令。

- [ ] **Step 1: 备份与统计**
  - 备份线上数据库文件并校验可读；记录 `maintenance_items`（当前约 1,652,012 行）、`account_limiter_events`（约 107,320 行）、`requests`、`api_key_usage_events`、`account_credit_snapshots` 等表的行数与数据库大小（约 1.65 GB）。
  - 核对现有保留期配置与哪些表属于"超过保留期可删"；列出拟删除条数与时间范围给用户确认。
- [ ] **Step 2: 执行清理与空间回收（仅在确认后）**
  - 按保留期分批删除过期历史记录（避免长事务锁库）；执行 `VACUUM` / `ANALYZE` 前确认磁盘余量与维护窗口。
  - 不动账号、Key、配置、当前任务、日志与有效请求记录。
- [ ] **Step 3: 索引与查询计划只读核对**
  - 对慢查询（`/api/keys` 7 天用量、`/api/stats/credits`、`/api/accounts/usage/snapshot`、`/api/stats/summary`）执行 `EXPLAIN QUERY PLAN`，确认使用现有索引（如 `idx_requests_api_key_ts`）；仅记录缺失索引建议，新增索引需单独确认。
- [ ] **Step 4: 主机容量复核**
  - 复核采样时的高负载证据：8 vCPU、load 5.39–6.65、CPU steal 28.5%–53.8%、内存 4.9/7.9 GiB、swap 2.1 GiB、容器 CPU 312.62%。
  - 给出容器 CPU/内存限制与 swap、宿主机 CPU steal 的处理建议，由用户决定是否调整；不改配置、不重启容器除非明确授权。
- [ ] **Step 5: 验证**
  - 记录清理前后行数/数据库大小与查询计划结果；不做全量接口复测，除非用户要求。

---

## 收尾验收（全部任务完成后一次执行）

- [ ] 编译与测试编译：`cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server --no-run`
- [ ] 本次涉及模块的针对性单测（只跑新增/修改模块过滤器，不跑全量套件）
- [ ] 前端若改动：`cd desktop-tauri/ui-islands && npm run typecheck`；改了 `plugins-page.tsx` 时执行 `npm run build` 并按 `git status --short` 核对产物范围
- [ ] 业务规则核对：把用户确认后的 R1–R9 清单原样交 validator 逐条核对（按 validator 轮流规则选择当次专家）；未确认的规则不派发并在汇报中写明
- [ ] 最小延迟对比：在隔离的本地实例上对关键接口（`/v1/models`、`/api/session`、`/api/agents/models`、`/api/routing/workspace`、`/api/keys`、`/api/accounts`、`/api/plugins/update`、`/api/update/check`）各测 3 次，记录耗时与压缩后字节数；不重跑 230 条全量路由
- [ ] 线上部署与全量复测：需用户另行确认后才按 `docs/beta-deploy.md` 部署并复测；本轮不自动推送、不自动部署
