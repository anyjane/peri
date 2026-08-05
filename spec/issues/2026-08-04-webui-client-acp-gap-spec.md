# WebUI 客户端需求 → ACP 能力映射与实现计算路径

**状态**：Spec draft（研究结论，未开工）
**需求来源**：`webui_requirement.md`（用户可操作能力全景手册 §1/§2/§3/§4/§6）
**调研报告**：`.peri/plans/model-view-config-acp-report.md`、`.peri/plans/cache-hit-rate-query-exploration.md`、`.peri/plans/token-context-budget-gap-analysis.md`、`.peri/plans/webui-workspace-file-ops-acp-gap.md`、`.peri/plans/webui-session-export-prompttpl.md`
**竞品参考**：`/tmp/coding-agent-desktop-research.md`（23 个桌面客户端功能调研）
**创建日期**：2026-08-04

## 0. 结论速览

WebUI 是完整 web 客户端（非 pty），经 ACP 与后端通信。调研结论：**会话管理与模型管理的数据大多已存在于后端，但 ACP 协议面存在系统性缺口**——文件操作零方法、`session/delete` 缺失、`session/query`/`suggest-files` 是纸面功能、per-file token 无记账、缓存命中率无窗口聚合。WebUI 落地必须新增约 8 个 ACP 方法 + 4 个事件字段扩展。

| 需求 | ACP 现状 | 关键缺口 | 建议 |
|---|---|---|---|
| §1 模型查看/切换/配置 | `config_options` 被动下发 + `set_config_option` 写 | 无会话级模型、`set_model` 死方法、`switch-provider` 未实现、无法关 reasoning、上下文窗口不可查 | 阶段 1（查看）+ 阶段 2（会话级模型/reasoning） |
| §2 上下文监控 | `UsageUpdate._meta` + `StateSnapshot.budget_pct` 实时暴露 | per-file token 无记账、`budget-warning` 事件死代码、工具结果 token 估算未接线 | 阶段 1（展示）+ 阶段 2（记账/预警） |
| §3 缓存命中率 | cache 字段全链路贯通，`cache_hit_rate` 公式已有 | `RequestRecord` 无时间戳、无窗口聚合、无暴露通道 | 阶段 2 |
| §4 工作区文件操作 | 后端工具函数全部可复用，ACP 零方法 | 需新增 `session/list_files`、`session/read_file`、`session/list_workspaces` | 阶段 1 |
| §6 会话管理/导出/模板 | CRUD 基本齐，`delete_thread` 存储层已具备 | `session/delete` 无方法、rename 仅进程内、无导出、execute-command 未注册、无模板存储 | 阶段 1（会话/导出）+ 阶段 2（模板） |

**分阶段原则**：**阶段 1 = 纯协议面/前端表面工作**（新增 ACP 方法、前端渲染与展示，不触碰 agent 运行时、配置数据模型与语义）；**阶段 2 = 核心机制改造 6 项**（会话级独立模型、reasoning 开关、per-file token 记账、缓存窗口聚合、budget-warning 生产发射、Prompt 模板配置）。阶段 1 不处理任何核心机制项。

**架构前提**：WebUI 可选两条接入路径——(a) 经 `acp-hub` stdio 代理，(b) `peri acp --cwd` 直接 stdio。两条路径共享 `peri-tui/src/acp_server/requests.rs`（进程内）与 `peri-tui/src/acp_stdio/`（stdio）两套分发，新增方法需**双端注册**；`acp-hub` 只透传带 session_id 的请求（`acp-hub/src/hub.rs:152-173`），文件类方法天然可透传。

---

## 1. §1 模型查看与配置

### 1.1 计算路径（现有）

- **模型列表 + 当前模型**：`build_config_options()`（`peri-acp/src/session/state_builders.rs`）构造 `config_options`，随 `session/new`/`session/load` 响应返回，变更时经 `session/update` → `ConfigOptionUpdate` 通知推送。`"model"` 选项含 4 档 alias（fable/opus/sonnet/haiku）+ 解析后模型名，当前值 = `active_alias`；`"thinking_effort"` 选项含 effort 当前值与 low/medium/high/xhigh/max 候选。
- **模型切换**：`session/set_config_option{configId:"model"}` → `model::switch_model()`（stdio `acp_stdio/session/config.rs` / 进程内 `requests.rs:221-239`）→ 写全局 `active_alias` + 重建全局 `LlmProvider` → invalidate 指定 session 的 `agent_pool`。
- **模型注册表**：`PeriConfig.config`（`peri-acp/src/provider/config.rs`）→ `providers: Vec<ProviderConfig>` + `profiles: Profiles`；`resolve_profile()`/`resolve_model_name()`（`provider/mod.rs`）做 alias→模型名解析。
- **reasoning/thinking**：`ProfileConfig.effort`（config.rs:72），`into_model()`（provider/mod.rs:224-281）消费——OpenAI 走 `with_reasoning_effort`+`with_thinking_enabled(true)`，Anthropic 走 `with_extended_thinking(max_tokens, effort)`（**budget = max_tokens**，无独立预算字段）。

### 1.2 缺口与建议计算路径

| 缺口 | 证据 | 建议 |
|---|---|---|
| **会话级独立模型不存在**（需求 1.2 核心） | `session/new` 不读 `req.model`（`acp_stdio/session/create.rs handle_new`）；provider/active_alias 是 `StdioContext` 全局单例（`acp_stdio/context.rs:46`），多会话共用 | 把 model 从全局挪到 `SessionInfo` per-session 字段：`session/new` 接受 model 并冻结进会话；prompt 执行时按会话解析 provider。改动面：`StdioContext`/`SessionState` 数据结构 + `prompt_exec.rs:65-66` 的 provider 快照逻辑 + `agent_pool` fingerprint。**这是 §1 最大改造** |
| `session/set_model` 是死方法 | client 有方法（`acp_client/client.rs:432`），两 server 端均未注册 handler | 注册 handler，语义 = 仅改当前 session 的模型 |
| `session/switch-provider` 完全未实现 | 全库无实现，仅文档宣称 | 落地为 `set_config_option{configId:"provider"}` 同构分发 |
| 无法"关闭 reasoning" | `ProfileConfig.effort` 非 Option，`from_config` 强制 `Some`（provider/mod.rs:128） | `effort` 改 `Option<String>`；None = 不注入 thinking/reasoning 参数。Anthropic 需处理"无 extended thinking 但 max_tokens 仍需大"的分支 |
| 上下文窗口不可查询 | `context_window()` 硬编码 200_000（provider/mod.rs:220-222），1M 由 `context_1m` 标志覆盖；`ModelCapabilities` 无 context_window 字段（peri-model/types.rs:482） | 短期：在 `config_options` 增加 `context_window` 选项（从 builder 已算出的 effective_context_window 取数，`builder.rs:479-486`）。长期：`ModelCapabilities` 加 context_window 字段 |
| 模型版本字段不存在 | 任何结构体无 version | 需求"模型版本"以配置里的模型名字符串为准（如 `claude-sonnet-4-...`），或扩展 `ProviderModels` 支持 `version` 可选字段，优先级低 |

---

## 2. §2 上下文监控与运维

### 2.1 计算路径（现有）

- **已用 token 总量**：LLM 返回后 `token_tracker.accumulate(usage)`（`peri-agent/src/agent/stages/reason.rs:364-367`）；ACP 侧 `UsageUpdate._meta` 携带 `inputTokens/outputTokens/cacheCreationTokens/cacheReadTokens`（`peri-acp/src/event/mapper.rs:152-189`，受 `caps.token_stats` 门控）。`TokenTracker.estimated_context_tokens()` = `last_usage.input_tokens`（精确值）+ 工具结果估算（恒 0，见缺口）。
- **上下文百分比**：`run_act` 每轮发 `StateSnapshot{budget_pct, context_total_tokens}`（`stages/act.rs:24-51`）→ `StateSnapshotMeta` → 状态栏。**这是唯一的预算使用率对外通道**。
- **上限**：`ContextBudget`（token.rs:136-184）由 builder 用 `CompactConfig` 覆盖阈值——**生产实际是 warning=0.75（micro_compact_threshold）、auto-compact=0.95**（`compact_v2/config.rs:114-119`），非需求文档/旧文档的 0.70/0.85。
- **token 预估**：全为 `chars()/4` 启发式纯函数（无 tiktoken 依赖）：`TokenTracker::add_estimated_tool_tokens`（token.rs:60-66）、`read_file_with_budget`/`truncate_to_budget`（compact_v2/full.rs:478-513）。`peri-tui/src/truncate.rs summarize_input` 是工具卡展示摘要，**不是** token 预估。

### 2.2 缺口与建议计算路径

| 缺口 | 证据 | 建议 |
|---|---|---|
| **per-file token 明细不存在**（需求 2.2 核心） | recall 只存 `Vec<String>` 提示文本（`state.rs:39`）；`FrozenData` 无 token 字段；上下文文件来源（AGENTS.md/skills 摘要/@mention/工具结果）均无 file→tokens 映射 | 新增记账点：在注入点估算并登记 `context_files: Vec<{path, tokens}>`——(a) `agents_md/mod.rs` frozen 读取处、(b) `builder.rs:516-519` skills 摘要处、(c) `at_mention/mod.rs:44-126` 文件注入处、(d) Read 工具结果写入处。估算复用 `chars()/4`。数据挂到会话状态，经新 `session/query` resource 或 `session/update` 事件下发 |
| 工具结果 token 估算未接线 | `add_estimated_tool_tokens` 无生产调用者（仅测试），`estimated_tool_tokens_since_last_llm` 恒 0 | 在 `tool_dispatch.rs` 结果落盘处接线（估算写入 tracker），使"已用 token"更贴近真实上下文占用 |
| **`budget-warning` 事件是死代码** | `peri-acp-types/event_data.rs:33 BudgetWarning` 类型存在，但 `RenderEvent::BudgetWarning` 仅测试构造（events_v2_test.rs:128），生产零发射；TUI handler 收不到事件 | 在 `act.rs` 的 `StateSnapshot` 发射处补 `should_warn` 判断（token.rs:161-173 已有现成方法），达到 0.75 阈值时发射 `budget-warning` 事件。**需求 2.1 的"占用百分比预警"由此激活** |
| 增量预估缺"预检"路径 | 只有文本→token 估算函数，无"文件进上下文"的增量接口 | WebUI 前端复用 `chars()/4` 估算即可（读文件内容后本地算），无需后端新方法；如要精确，可加 `session/estimate_tokens{text}` 纯函数方法（低优先） |

---

## 3. §3 缓存命中率查询

### 3.1 计算路径（现有）

- cache 字段全链路贯通：`TokenUsage`（peri-model/protocol/types.rs:453）→ Anthropic `decode_usage()`/`update_input_usage()`（input 已规范化为 raw+cache_creation+cache_read）→ `LlmCallEnd`（events.rs:287）→ `UsageUpdate._meta.cacheReadTokens/cacheCreationTokens`（event/mapper.rs:164-181）。
- 命中率公式已存在且口径正确：`cache_read / input_tokens`（token.rs:87-98、126-131）——input 已含 cache，即标准缓存效率口径。
- 历史数据：`TokenTracker.request_history: Vec<RequestRecord>`（token.rs:20、106-113，上限 1000）**内存保存，无时间戳**；metrics JSONL / Langfuse / sqlite 均无"时间戳 + cache tokens"请求级历史。

### 3.2 缺口与建议计算路径

| 缺口 | 证据 | 建议 |
|---|---|---|
| `RequestRecord` 无时间戳 | token.rs:106-113 无 `ts` 字段 | 加 `ts: chrono::DateTime<Utc>`（chrono 已是依赖），`accumulate` 时写入 |
| 无窗口平均聚合接口 | `cache_hit_rate()` 只算单次/累计 | `TokenTracker` 新增 `cache_hit_rate_window(now, window_secs=1800, max=100) -> Option<f64>`，按时间过滤 + 最近 100 条取**加权平均** `Σcache_read / Σinput_tokens`（与现有口径一致） |
| 聚合放哪层 | peri-acp 无法直接访问 `TokenTracker` | 推荐 agent 侧（数据源在 token.rs）：`LlmCallEnd` 发射时附带窗口聚合值；ACP 层只需透传。备选：在 `event/mapper.rs` 的 `LlmCallEnd` 映射处维护 per-session 环形缓冲 |
| 无暴露通道 | `UsageUpdate._meta` 是现成标准通道 | `UsageUpdate._meta` 追加 `cacheHitRate30m`（窗口聚合值），由 mapper 从事件 payload 透传；TUI 侧 `acp_notifier.rs:508-540` 已有解析先例。`peri/unstable-event` 可作未来 push 通道（`event_sink.rs` + `event_data.rs` 需新增 payload 结构体） |

---

## 4. §4 工作区文件全量操作

### 4.1 现状：ACP 零文件方法，后端函数全可复用

- ACP 方法全集（进程内 `requests.rs:90-1130` / stdio `acp_stdio/mod.rs`）**无任何读文件/列目录/glob/搜索方法**。
- `session/suggest-files`、`session/query` 是纸面功能（仅 docs 标 ✅，代码未实现）。
- 可复用内部函数：
  - `resolve_path`（`tools/filesystem/mod.rs:25-42`，相对路径基于 cwd + canonicalize）
  - `ReadFileTool`（`read.rs:71`，返回**带行号文本**，含二进制/超大/目录保护）
  - `collect_files`（`glob.rs:49`，递归路径列表 + `should_skip_dir` 硬编码忽略）
  - `deep_scan_folder`（`folder.rs:121`，唯一递归目录树生成器，**输出 unicode String 非结构化**）
  - `read_file_content`（`at_mention/file_reader.rs:28`，支持行范围/截断/路径穿越防护——最贴合 4.3）
  - Grep 的 `ignore::WalkBuilder`（`grep.rs:75-82`）是**唯一 gitignore 感知 walker**
- TUI @mention 补全是本地实现（不经过 ACP）：`scan_cwd_files_shallow`（service_snapshot.rs:301，深度 2/500 条）→ `FILE_LIST` atom → `SkimMatcherV2` fuzzy（fuzzy-matcher 已是 workspace 依赖）——**4.2 可直接照搬**。
- 引用语法已定义：`@相对路径#L{start}-{end}`（`at_mention/parser.rs:98-119`）。

### 4.2 建议新增 ACP 方法（最小计算路径）

| 方法 | 参数 | 返回 | 复用实现 | 对应需求 |
|---|---|---|---|---|
| `session/list_files` | `{cwd?, path?, max_depth?, name_filter?}` | 结构化 `[{path, name, is_dir, size, modified}]` | `collect_files` walkdir 框架 + `should_skip_dir`；如需 gitignore 改 `ignore::WalkBuilder` | 4.1 树、4.2 搜索 |
| `session/read_file` | `{path, offset?, limit?}` | `{content, total_lines}` | `read_file_content` 或 `ReadFileTool::invoke` 逻辑（含行号/保护） | 4.3 编辑器 |
| `session/list_workspaces` | `{}` | `[{cwd, session_count}]` | `ThreadStore::list_threads()` 取 distinct `ThreadMeta.cwd` | 4.1 工作区切换 |

- 切换工作区 = 现有 `session/close` + `session/new{cwd}`（或 `resume{cwd}`），无需新方法。
- 新建文件夹 = 复用 `folder_operations` create（或新增 `workspace/create`，低优先）。
- 4.2 搜索可**零 ACP 改动**：前端对 `list_files` 结果（或本地浅扫）跑 `SkimMatcherV2` fuzzy。长期再落地预留的 `session/suggest-files` / `file-suggestions` 事件（`event_data.rs:76`）。
- **复制"相对路径+行号"**：编辑器选区 → 相对 cwd 路径（`strip_prefix`，参照 edit.rs:156-160）+ 行号范围钳制 → `@path#L{s}-{e}` 格式插入输入框。行号可从 Read 输出的带行号文本还原。

---

## 5. §6 会话管理与数据导出

### 5.1 计算路径（现有）

- **CRUD**：`session/new`(requests.rs:114)、`load`(:290)、`list`(:389，支持 cwd 过滤)、`close`(:531，cancel 级联)、`resume`(:550)、`fork`(:612)、`rename`(:1014，进程内已实现，调 `thread_store.update_title`)。
- **存储层**：`ThreadStore::delete_thread`（store.rs:42 / sqlite_store.rs:456 / filesystem.rs:189，**已有测试**）、`update_title`（store.rs:45）。`ThreadMeta`（types.rs:126）含 `title/cwd/created_at/updated_at/message_count/parent_thread_id/hidden`。
- **导出原料**：`session/load` → `load_session_messages` 返回完整 `Vec<BaseMessage>`（含 tool 消息）；`MessageTranscript::visible_snapshot()`。
- **slash 命令**：`AvailableCommands`（`dispatch/commands.rs`，14 内置 + skills 各一条）随 new/load 下发；`session/execute-command` **未注册**（requests.rs 无分支，已知断链）。
- **任务报告**：`workflow/list_runs` 已暴露（requests.rs:422），workflow 持久化 `.claude/workflow-runs/<runId>/`（journal.jsonl + state.json）；goal 系统提供 `ThreadGoal`（objective/status/计费）。

### 5.2 缺口与建议计算路径

| 缺口 | 证据 | 建议 |
|---|---|---|
| **`session/delete` 无 ACP 方法** | `delete_thread` 存储层已具备，requests.rs match 无 delete 分支 | 新增：`delete_thread` → 移出 sessions map + cancel。双端注册（进程内 + stdio）。**一行 dispatch，最高性价比** |
| `session/rename` 仅进程内支持 | `spec/issues/2026-07-25-stdio-missing-features.md:33`：stdio=❌；acp-hub 不识别 | stdio `acp_stdio/mod.rs` 补 `session/rename` 分发（复用 `update_title`） |
| `session/list` 元数据不全 | `SessionInfo` 仅 sessionId/cwd/title/updated_at；ThreadMeta 有 created_at/message_count/tags 未透出 | `SessionInfo` 扩展 created_at/message_count（tags 可选），供"分类管理项目对话记录" |
| **无导出路径** | COMPATIBLE.csv:156 标记会话导出 ❌；无 /export 命令 | JSON 导出 ≈ 序列化 `session/load` 结果（零后端改动）；Markdown 导出需新写 renderer（遍历 BaseMessage 转 markdown，含 tool 块）。建议纯前端实现，复用 `session/load` |
| **`session/execute-command` 未注册** | 注册表只含 bg/compact/clear/rewind 四个 Immediate 命令（已知断链，见 rewind-v2 spec:15） | 补注册。slash 参数目前是纯字符串，不支持"prompt+文件选择"模板 |
| **无 prompt 模板存储** | `PeriConfig` 无 commands 字段；自定义命令仅来自插件 `.claude/commands/` | 需求 6.3 = 新增 `commands` 配置（PeriConfig 扩展 + `AvailableCommands` 并入），字段：`{name, description, prompt, file_globs}`。WebUI 写 `config/update` 或新 `session/update_config` 段；前端模板选择器把文件选择拼进 prompt 再 `session/prompt` |
| 无统一任务报告导出 | workflow/run 数据分散 | 低优先：WebUI 从 `workflow/list_runs` + journal 聚合渲染"任务执行报告"；导出格式待定 |

---

## 6. ACP 新增面统一汇总

### 6.1 新增方法（需双端注册：`requests.rs` + `acp_stdio/mod.rs`；acp-hub 对带 session_id 请求自动透传）

| 方法 | 阶段 | 复用实现 |
|---|---|---|
| `session/delete` | 1 | `ThreadStore::delete_thread` |
| `session/rename`（stdio 补齐） | 1 | `thread_store.update_title` |
| `session/list_files` | 1 | `collect_files` / `ignore::WalkBuilder` |
| `session/read_file` | 1 | `read_file_content` / `ReadFileTool` |
| `session/list_workspaces` | 1 | `list_threads` distinct cwd |
| `session/estimate_tokens`（可选） | 1 | `chars()/4` 纯函数 |
| `session/set_model`（注册 handler） | 2 | 现有 client 方法 + 会话级 model 解析 |
| `session/switch-provider` | 2 | 落地为 config 分发 |
| `session/execute-command`（注册 handler） | 2 | 现有 Immediate 命令注册表 |

### 6.2 事件/字段扩展

| 扩展 | 阶段 | 载体 |
|---|---|---|
| `config_options` 增加 `context_window` | 1 | 现有 `session/new`/`load` 响应 + `ConfigOptionUpdate` |
| `UsageUpdate._meta.cacheHitRate30m` | 2 | 现有 `session/update` 通道 |
| `budget-warning` 生产发射 | 2 | 现有 `peri/unstable-event` 通道（类型已有） |
| 会话上下文文件清单 + per-file token | 2 | 新 `session/query` resource 或 `session/update` 事件 |

### 6.3 事件门控注意

- `UsageUpdate._meta` 受 `caps.token_stats` 门控（`peri-acp-types/peri_caps.rs`）——缓存命中率与 token 明细统计应沿用同一门控。
- 新增方法遵循 `ARC-BOUNDARY-001`：WebUI 交互主路径经 ACP transport；新增方法不得在 WebUI 侧直接驱动 `peri-agent`/`peri-middlewares` 运行时。

---

## 7. 分阶段实施计划

**分阶段原则**：阶段 1 只做协议面/前端表面工作，**不触碰 agent 运行时、配置数据模型与语义**；6 项核心机制改造统一在阶段 2。

### 阶段 1：协议面 + 前端（无核心机制改动）
- 会话管理：`session/delete`、stdio `rename` 补齐、`SessionInfo` 扩展 created_at/message_count
- 文件操作：`session/list_files`、`session/read_file`、`session/list_workspaces`
- 模型查看（§1.1）：`config_options` 消费 + `context_window` 进 `config_options`
- 上下文展示（§2.1 基础）：token 总量/百分比消费（`StateSnapshotMeta`）、token 增量预估（前端 `chars()/4`）
- WebUI：会话侧栏（列表/分组/CRUD/JSON 导出）+ 目录树 + 内置编辑器 + 文件名 fuzzy + `@path#L{s}-{e}` 复制 + 模型选择器（全局模型）+ 上下文占用指示
- 验证：delete/rename/list_files/read_file 的 dispatch 单测（**双端**）；`cargo test -p peri-acp --lib dispatch`

### 阶段 2：核心机制改造（6 项，需独立设计）
1. **会话级独立模型**（§1.2）：`SessionInfo` 增加 model 字段，`session/new`/`set_model` 生效，`prompt_exec` 按会话解析 provider；`set_model`/`switch-provider` handler 落地
2. **per-file token 记账**（§2.2）：4 个注入点估算登记 `context_files` + 下发通道
3. **reasoning 开关**（§1.2）：`ProfileConfig.effort` 改 `Option<String>` + 适配器分支
4. **缓存窗口聚合**（§3.2）：`RequestRecord` + 时间戳；`cache_hit_rate_window(now, 1800, 100)`；`UsageUpdate._meta.cacheHitRate30m`
5. **budget-warning 生产发射**（§2.1）：`act.rs` 接线 `should_warn`（生产阈值 0.75）
6. **Prompt 模板配置**（§6.3）：`PeriConfig.commands` 配置 + `AvailableCommands` 并入；`session/execute-command` 注册
- WebUI：会话级模型选择器 + reasoning 开关、上下文文件面板、缓存命中率指标、模板管理器
- 验证：多会话模型隔离契约测试；reasoning 开关矩阵；窗口聚合边界测试（30min/100 次/空窗口）；per-file token 记账测试；`caps.token_stats` 门控；模板展开全链路

### 风险与约束

- **会话级模型改造（阶段 2）**是最侵入项：`StdioContext.provider` 全局单例设计是多年假设，改动触及 `prompt_exec`/`agent_pool`/`config_options`，须先出独立设计文档，遵守 `ARC-FROZEN-001`（模型不参与 frozen prompt，但会话级覆盖不得破坏 frozen 契约）。
- **per-file token 记账（阶段 2）**是近似值（`chars()/4` 无 tiktoken），只能做"预估/参考"，不能与 API 精确值混为一谈——UI 需区分"API 用量"与"预估占用"。
- **生产阈值修正**：需求文档与旧文档写 0.70/0.85，生产实际是 0.75/0.95（CompactConfig）——spec 以生产为准，WebUI 展示需从事件读真实值而非硬编码。
- **双端注册纪律**：新增方法漏注册 stdio 或 acp-hub 分支会导致"进程内可用、外部 client 不可用"（如当前 rename 的现状），验收必须双端过。
