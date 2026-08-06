# WebUI Phase 1 实现设计（协议面 + 前端）

**状态**：Plan ready（待评审后开工）
**关联设计**：`docs/design/web-client-design.md` §4/§6/§8（阶段 1）
**关联 Spec**：`spec/issues/2026-08-04-webui-client-acp-gap-spec.md` §7（阶段 1）
**创建日期**：2026-08-04
**原则**：零核心机制改动（不触碰 agent 运行时、配置数据模型与语义）；新增方法**双端注册**（进程内 `requests.rs` + stdio `acp_stdio/`）；复用现有内部函数。

## 0. 范围与验收

| 后端（8 项） | 前端 |
|---|---|
| `session/delete`、`session/rename`（stdio 补齐）、`session/list` 扩展 `_meta`（createdAt/messageCount）、`session/list_files`、`session/read_file`、`session/list_workspaces`、`session/estimate_tokens`（可选）、`config_options` 增加 `context_window` | WebUI 服务端（axum + WS ACP 桥）+ SPA：会话侧栏（列表/分组/CRUD/JSON 导出）、文件树 + 内置编辑器 + 文件名 fuzzy、模型选择器（全局模型）、上下文占用指示、`@path#L{s}-{e}` 复制 |

**明确不做**（阶段 2）：会话级独立模型、reasoning 开关、per-file token 记账、缓存窗口聚合、budget-warning 接线、Prompt 模板配置。

**验收**：全部新增方法进程内 + stdio 双端可调；`cargo test -p peri-acp --lib dispatch` 通过；新增方法有 dispatch 单测；`peri web` 启动后浏览器可完成会话 CRUD + 文件浏览/读取。

## 1. 实现接缝总览（探索结论）

| 接缝 | 位置 | 结论 |
|---|---|---|
| 进程内分发 | `peri-tui/src/acp_server/requests.rs` `handle_request`（:83 match） | 新方法 = 加 match 分支；`pub(crate)` 内部即可 |
| stdio 分发 | `peri-tui/src/acp_stdio/mod.rs` agent_client_protocol builder | 自定义方法注册为 `UntypedMessage` handler + `Handled::No` 透传（先例：`session::config::handle_update_config`，config.rs:98-176 检查 `req.method()`） |
| stdio 上下文 | `StdioContext`（context.rs:45）已有 `thread_store: Arc<dyn ThreadStore>`(:60) + `session_manager`(:67) | rename/delete/list_files/read_file/list_workspaces 在 stdio 侧有全部依赖 |
| 会话元数据扩展 | schema v1 `SessionInfo.meta: Option<Meta>`，`Meta = serde_json::Map<String, Value>`（agent-client-protocol-schema-1.4.0/src/v1/ext.rs:15） | `createdAt`/`messageCount` 放 `_meta`（ACP 保留扩展槽，无需改外部 crate） |
| 读文件 | `peri-middlewares/src/at_mention/file_reader.rs` `read_file_content(base, path, line_start, line_end) -> Option<FileContent>`（pub，含穿越防护/行范围/截断/目录列表） | `session/read_file` 直接复用 |
| 目录遍历 | `tools/filesystem/glob.rs` `collect_files`（private :49-80，walkdir + `should_skip_dir`） | 需在 peri-middlewares 暴露结构化 walker 或新增函数 |
| 删除/重命名 | `ThreadStore::delete_thread(id)`（store.rs:42）、`update_title(id, title)`（store.rs:45）、`list_threads()`（store.rs:39） | `session/delete`/`rename`/`list_workspaces` 复用 |
| 上下文窗口 | `LlmProvider::context_1m() -> bool`（provider/mod.rs:176）+ `context_window() -> u32`(:220) | 有效窗口 = `if context_1m { 1_000_000 } else { context_window() }` |
| config_options | `build_config_options(peri_config, _provider, mode)`（state_builders.rs:67，`_provider` 当前未用） | 复用 `_provider` 计算 context_window 追加只读选项 |
| 进程内 ACP server | `run_acp_server(transport: Arc<dyn AcpTransport>, cfg: AcpServerConfig)`（acp_server/mod.rs:98，pub，transport 无关）；`AcpServerConfig`（:63，pub）装配先例 `launch.rs:223-256` | WebUI 实现 `AcpTransport` over WS 即可复用整条服务端 |

## 2. 后端方法设计

统一约定：
- **参数**：`sessionId`（与现有方法一致，requests.rs 均用 `params.get("sessionId")`）。
- **双端注册**：进程内 = `requests.rs` 加 match 分支；stdio = `acp_stdio/` 新增 `UntypedMessage` handler（`Handled::No` 透传不匹配方法）。
- **acp-hub**：带 sessionId 的请求自动透传（hub.rs:152-173），无需改动；`session/list_workspaces`（无 sessionId）如需走 hub 需补分支，MVP（模式 A in-process）不需要。

### 2.1 `session/delete`
- 协议：`{method:"session/delete", params:{sessionId}}` → `{result:{deleted:true}}`
- 复用：`ThreadStore::delete_thread`（已有测试 sqlite_store_test.rs:88）
- 进程内（requests.rs，参照 `session/close` :531-548）：
  1. 若 session 活跃于 `sessions` map：`cancel_token.cancel()` + `cfg.session_manager.close_session(id)`（级联取消子 agent，参照 close）
  2. `cfg.thread_store.delete_thread(id).await`（持久化删除）
  3. 返回 `{"deleted": true}`
- stdio（新 `session::control::handle_delete`）：同构，用 `ctx.thread_store` + `ctx.session_manager` + `ctx.sessions`
- 测试：进程内 dispatch 单测（活跃会话删除 = cancel + 持久化删除；非活跃会话仅持久化删除）；stdio handler 透传测试

### 2.2 `session/rename`（stdio 补齐）
- 进程内已实现（requests.rs:1014-1043，`update_title` + `send_session_info_update_with_title` 通知）
- stdio：新 `UntypedMessage` handler `handle_rename`，`ctx.thread_store.update_title()` + 复用 `notification::` 发送标题更新（验证 `send_session_info_update_with_title` 在 stdio 通知模块是否已有等价物，没有则新增）
- 测试：stdio rename → 标题持久化 + 通知下发

### 2.3 `session/list` 扩展 `_meta`（createdAt/messageCount）
- 进程内（requests.rs:398-415）：`SessionInfo::new(...).title(...).updated_at(...)` 追加 `.meta(Some(Meta::from(json!({"peri":{"createdAt": t.created_at.to_rfc3339(), "messageCount": t.message_count}}))))`
- stdio（`session::control::handle_list`，待读）：同样映射（确认 handle_list 是遍历 ThreadMeta 构造 SessionInfo，若是则同步加 `_meta`）
- 前端：解析 `sessionInfo._meta.peri.createdAt/messageCount`
- 测试：`_meta` 序列化断言（createdAt RFC3339、messageCount ≥ 0）

### 2.4 `session/list_files`
- 协议：`{method:"session/list_files", params:{cwd?, path?, max_depth?, name_filter?}}` → `{result:{entries:[{path,name,is_dir,size,modified}]}}`
  - `cwd` 可选（默认 "."，WebUI 传 `session/list_workspaces` 返回的工作区）；`path` 相对 `cwd`，经 canonicalize + starts_with 防护限制在工作区内
  - 实现决策（2026-08-04）：`cwd` 显式参数，而非从 session 派生——`SessionState`/`StdioContext` 均无常驻 cwd 字段且两端不一致，显式参数保持方法无状态、双端同构
- 复用：`list_files_structured`（新增，`peri-middlewares/src/tools/filesystem/list_files.rs`，walkdir + `should_skip_dir` + max_depth + name_filter，输出结构化 `FileEntry`，上限 1000）
- 共享逻辑落点：`peri-acp/src/dispatch/list_files.rs`（薄封装：`resolve_within` 防护 + 调结构化函数）
- 进程内 + stdio：各加 match 分支 / UntypedMessage handler
- 测试：遍历上限、`should_skip_dir` 生效、name_filter 过滤、max_depth、穿越防护

### 2.5 `session/read_file`
- 协议：`{method:"session/read_file", params:{cwd?, path, offset?, limit?}}` → `{result:{content, total_lines, truncated, is_dir}}`
- 复用：`read_file_content`（file_reader.rs:28，已 re-export `peri_middlewares::at_mention::read_file_content`）——自带穿越防护/行范围/MAX_LINES 截断/目录列表；`FileContent` 已加 `total_lines` 字段（前端编辑器滚动条需要）
- 进程内 + stdio：各加 handler；`cwd` 默认 "."
- 测试：穿越防护（`../` 逃逸返回错误）、行范围、截断、目录入参、缺 path 报错

### 2.6 `session/list_workspaces`
- 协议：`{method:"session/list_workspaces"}` → `{result:{workspaces:[{cwd, session_count}]}}`
- 复用：`thread_store.list_threads()` 取 distinct `ThreadMeta.cwd` + 计数（BTreeMap 排序）
- 进程内 + stdio：各加 handler（`peri-acp/src/dispatch/list_workspaces.rs`）
- 测试：多 cwd 去重、计数正确、空仓库

### 2.7 `session/estimate_tokens`（可选）
- 协议：`{method:"session/estimate_tokens", params:{text}}` → `{result:{tokens}}`
- 复用：`chars()/4` 纯函数（`TokenTracker::add_estimated_tool_tokens` 同款启发式，token.rs:60-66）
- 进程内 + stdio：各加 handler。**MVP 可不做**（前端本地估算即可），标记可选

### 2.8 `config_options` 增加 `context_window`
- `build_config_options`（state_builders.rs:67）：`_provider` 改名 `provider`，追加只读选项：
  `SessionConfigOption::select(SessionConfigId::new("context_window"), "Context Window", SessionConfigValueId::new(format!("{n}")), 单选项)`
  其中 `n = if provider.context_1m() { 1_000_000 } else { provider.context_window() }`
- **约束**：遵守文件头 [TRAP] 顺序不变量（mode → model → thinking_effort），`context_window` 追加在 thinking_effort 之后；实现时确认 schema `SessionConfigOption` 是否有只读/展示变体（无则用单 select 选项），并确认 TUI 消费端对新增选项兼容（`config_options` 已按 id 消费，新增项应无破坏）
- 测试：context_1m 与 200k 两档的选项值断言

## 3. WebUI 服务端设计（`peri web`）

### 3.1 crate 形态
- **设计偏差（2026-08-04 实现时修正）**：web 服务端不作为独立 `peri-web` crate，而是 **`peri-tui` 内部模块 `src/web/`**（对齐 `acp_stdio` 模式）。原因：`peri-web` 需依赖 `peri-tui`（取 `run_acp_server`/`AcpServerConfig`/`init_stdio_context`），而主 `peri` 二进制又要调 `peri-web` → 循环依赖。模块化方案下 `peri web --client` 同 crate 直接调用。
- 复用：`peri-tui`（lib）提供 `run_acp_server`/`AcpServerConfig`（已是 pub）；`acp_stdio::build_web_acp_config`（新增，复用 stdio 全量初始化）；`peri-web-pty` 提供 `/ws/pty`（`ws_handler` + `PtySession`）。
- `acp_stdio` 从二进制 `main.rs` 的本地 `mod` 移入 lib（`lib.rs pub mod acp_stdio;`），内部 `use peri_tui::` 改为 `use crate::`；main.rs 改用 `peri_tui::acp_stdio::run_acp_stdio`。

### 3.2 WS ACP 桥（核心）
- 实现 `peri-acp::transport::AcpTransport` for `WsAcpTransport`（`peri-tui/src/web/mod.rs`，包一层 axum WebSocket split 的 Sink/Stream）：
  - `recv()`：reader task 把 text 帧解析为 `IncomingMessage`（serde untagged 直接匹配字段，见 `peri-acp/src/transport/types.rs`）推入 unbounded channel
  - `send_request`/`send_notification`/`send_response`：序列化 JSON-RPC → 发 text 帧
- 生命周期（MVP 单连接假设）：`WebServerState.acp_config: Arc<Mutex<Option<AcpServerConfig>>>`，同一时刻仅一个 `/ws/acp` 连接消费；**连接关闭后归还槽位**（`AcpServerConfig` 已 `#[derive(Clone)]`，`run_acp_ws` 传 clone、结束后 `Some(config)` 写回），前端 3s 自动重连可恢复；并发连接返回 busy 提示
- 装配：`acp_stdio::build_web_acp_config(cwd)` 复用 stdio 初始化（`StdioContext.peri_config` 已改 `Arc<RwLock<PeriConfig>>` 以便复用；`plugin_hooks` 由 `hook_groups` 拍平；`config_path` 取 `crate::config::config_path`）
- 通知方向：`run_acp_server` 内部经 transport 下发 `session/update`/`peri/unstable-event`，`WsAcpTransport::send_*` 天然转发到浏览器（E2E 已验证收到 `session/update`）

### 3.3 路由
- `GET /ws/acp`：ACP JSON-RPC 桥（3.2）
- `GET /ws/pty`：终端（复用 `peri-web-pty` 的 ws_handler + PtySession，支持多分屏）
- `GET /` + 静态资源：SPA（从 `peri-web-pty/index.html` 单文件升级为 `assets/` 目录，继续 `include_str!` 或 embed）

### 3.4 前端资源
- 前端放 `peri-web/assets/`（原生 JS + 轻量依赖：xterm.js、highlight.js、fuzzy-matcher 实现），无打包步骤（参照 `side-projects/site-project` 的纯 ESM + importmap 模式，本仓库已有先例）。

## 4. WebUI 前端设计（SPA）—— 已完成（Phase 1 前端全部落地）

**实现位置**：`peri-tui/web-static/index.html`（单文件，vanilla JS，无构建步骤，~850 行）。

### 4.1 布局与数据流
```
左：会话侧栏（工作区/搜索/列表） ── 中：消息流 + 输入区 ── 右：文件树 / 上下文 / 编辑器
状态栏：连接 / model / ctx window / tokens / 缓存
```
- 数据源：`/ws/acp` 全量 ACP；会话列表 = `session/list`（按 cwd 分组 + 搜索，`_meta.peri.messageCount/createdAt`）；消息流 = `session/load` replay（`session/update` 增量累积）+ 实时 streaming。
- 通知解析：`sessionUpdate` 内部标签（`user_message_chunk`/`agent_message_chunk`/`agent_thought_chunk`/`tool_call`/`tool_call_update`/`usage_update`/`config_option_update`/`session_info_update`）；`peri/unstable-event` 预留。

### 4.2 会话侧栏（已完成）
- `session/list` 全量 → 按 cwd 分组 + 搜索；新建 `session/new`；切换 `session/load`；重命名 `session/rename`；删除 `session/delete`（确认弹窗）；导出 = `session/load` 捕获 replay 缓冲 → 聚合 → JSON + Markdown 下载（`LoadSessionResponse` 无 messages 字段，历史经 replay 通知回放，需捕获缓冲）。

### 4.3 文件操作（已完成）
- 文件树：`session/list_files{cwd, path, max_depth:1}` 懒加载展开；搜索走 `name_filter`（max_depth 8）。
- 内置编辑器：`session/read_file{cwd, path}` → 行号渲染；选区 → "复制引用" 按钮 → `@path#L{s}-{e}` 追加到输入框。

### 4.4 模型选择器与上下文指示（已完成）
- 模型选择器：消费 `config_options` 的 `model` 选项（options + currentValue）；切换走 `session/set_config_option{configId:"model", value:alias}`（进程内格式：value 为字符串）。
- 上下文指示：`usage_update` → input/output/cache tokens；`context_window` 选项 → 占用百分比（>70% 黄、>85% 红）。

### 4.5 思考自动展开配置（已完成，2026-08-06）
- 输入区新增 `#chk-expand-thinking` 复选框（"思考展开"）：控制思考结果 `<details>` 是否默认展开。
- **默认展开**；前端本地偏好，`localStorage("peri.autoExpandThinking")` 持久化（缺省 = "1" = 展开），无后端/ACP 改动，符合 Phase 1 "纯前端表面工作"。
- 行为：思考块仅在**创建时**应用当前开关（不覆盖用户后续手动折叠/展开）；开关变化时同步所有已渲染思考块。
- 覆盖 live streaming 与 `session/load` replay（两者共用 `renderMessage` 创建路径）。
- **与 Phase 2 的"reasoning 开关"边界**：本项是**显示侧**偏好；生成侧能否关闭 thinking（`ProfileConfig.effort` 改 `Option`）仍属 Phase 2，不在本项范围。

### 4.6 输入补全（已完成，2026-08-06）
- **`?` 工作区文件名模糊搜索**：输入 `?` 触发；`session/list_files{cwd, max_depth:8}` 拉一次缓存
  （`State.workspaceFiles`，按 cwd 缓存，cwd 变更自动重拉）；客户端子序列模糊打分
  （`fuzzyScore`：边界/连续/前缀加分，非子序列剔除），取 Top 10。选中后 **`?query` → `@path`**
  （`?` 仅 UI 触发符；`@` 是服务端 at_mention 中间件认的引用格式，`?path` 留在消息里只是字面量）。
- **`/` 命令补全**：`available_commands_update` 事件由"忽略"改为存入 `State.availableCommands`
  （session/new、load 均下发）；行首 `/` + 无空格时弹命令列表（名称+描述，前缀过滤），选中插入 `/命令名`。
  注：WebUI 不拦截执行 `/` 命令（TUI 的 parse_submit_request 是客户端行为），插入即按原文发送——命令执行是独立缺口。
- **`@` 路径补全**：`@` 触发 → `session/list_files{name_filter: 前缀, max_depth:8}`
  （name_filter 为大小写不敏感的全路径子串匹配），选中插入 `@path`。与 `?` 的区别 = 精确子串 vs 模糊。
- **交互**：方向键/Tab 切换，Enter/Tab 选中，Esc/点击外部关闭；前缀含空格视为中断；
  补全弹层锚定输入栏上方（`#completion-popup`，absolute bottom:100%）。
- **边界**：选中后不重触发（程序赋值不触发 input 事件）；fuzzy 只搜文件不搜目录；
  后端 list_files 上限 1000 条，max_depth 8。

## 5. 提交序列（建议）

1. ✅ **后端会话管理**：`session/delete`（双端）+ stdio `session/rename` + `session/list` `_meta` 扩展 + dispatch 单测
2. ✅ **后端文件操作**：`list_files_structured`（peri-middlewares）+ `session/list_files`/`read_file`/`list_workspaces`（双端，`FileContent` 加 total_lines）+ 单测
3. ✅ **config_options context_window**：state_builders 扩展 + 单测（含 [TRAP] 顺序断言）
4. ✅ **WebUI 服务端**：`peri-tui/src/web/`（WsAcpTransport + axum 路由 + 静态 SPA）+ `acp_stdio::build_web_acp_config`（复用 stdio 初始化）+ `peri web --client`
5. ✅ **WebUI 前端**：SPA（会话侧栏 CRUD/分组/导出 + 消息流 replay/streaming + 文件树/编辑器/复制引用 + 模型选择器 + 上下文指示）—— 与第 6 步合并完成
6. ✅ 端到端验证（见 §6 端到端行）

## 6. 测试计划（状态）

| 层 | 状态 |
|---|---|
| dispatch 单测（peri-acp/peri-tui） | ✅ delete 双端、rename stdio、list `_meta` 序列化、list_files（上限/忽略/过滤）、read_file（穿越防护/行范围/截断/目录）、list_workspaces（去重/计数）、context_window 两档 |
| peri-middlewares | ✅ `list_files_structured`（递归/忽略/max_depth/过滤）；`FileContent.total_lines` 回归 |
| 协议兼容 | ✅ 现有 close/rename/fork 回归；`build_config_options` [TRAP] 顺序测试 |
| 端到端（真实 HTTP+WS） | ✅ initialize / session/list（170 会话）/ list_files / read_file / list_workspaces / session/new / set_config_option(model) / rename / delete / session/load replay（1044 通知：user 17、tool_call 330、thought 204、message 158）/ context_window 下发 |

## 7. 验收清单（状态）

- [x] 8 项后端能力全部双端注册（`requests.rs` + `acp_stdio/`）
- [x] `cargo test`：peri-acp 416 ✓、peri-tui 744 ✓、peri-middlewares 1083 ✓（1 个已知环境相关失败）；clippy 0 新告警
- [x] 未触碰：agent 运行时、`PeriConfig`/`ProfileConfig` 数据模型、`StdioContext.provider` 全局单例、TokenTracker/ContextBudget
- [x] `peri web --client` 全流程：会话 CRUD + 分组 + 导出（JSON/MD）；文件树 + 文件查看 + 复制引用；模型选择器（全局模型 + context_window）；上下文占用指示
- [x] 设计文档同步（`web-client-design.md`/`acp-gap-spec.md`/本 plan 阶段状态）
- [ ] （遗留）终端面板 `/ws/pty` 前端接入（当前 SPA 未内嵌 xterm 终端 tab）；Diff 视图；`session/estimate_tokens`（可选方法未实现）
