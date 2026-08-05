# Web 客户端设计 v1

> 版本：v1.0（设计草案）| 日期：2026-08-04
> 关联需求：`webui_requirement.md`（用户可操作能力手册）
> 关联 Spec：`spec/issues/2026-08-04-webui-client-acp-gap-spec.md`（缺口与分阶段）
> 关联调研：`.peri/plans/`（5 份代码路径报告）+ `/tmp/coding-agent-desktop-research.md`（23 个桌面客户端竞品调研）

## 1. 背景与目标

### 1.1 定位

WebUI 不是现有 `peri-web-pty`（纯 PTY 终端，`peri-web-pty/src/pty_session.rs` + xterm.js）的延续，而是一个**完整的 web 客户端**：与 `peri-tui` 对等的前端，通过 **ACP 协议**（Agent Client Protocol，JSON-RPC 2.0）与 agent 后端通信协同。

- **对等**：TUI 具备的会话管理、流式消息、工具卡片、HITL 审批、面板系统，WebUI 全部要有。
- **超越**：WebUI 叠加 web 原生能力——内置文件编辑器、结构化目录树、diff 视图、会话分享。
- **协同**：经 ACP 与 `peri-tui`/stdio client 共享同一套 agent 会话。

### 1.2 需求来源

`webui_requirement.md` 五簇用户可操作能力：

| # | 能力簇 | 要点 |
|---|---|---|
| §1 | 模型查看与配置 | 模型列表 / 当前会话模型 / 上下文窗口上限；会话级独立模型；reasoning 开关与级别 |
| §2 | 上下文监控 | 已用 token / 上限 / 占用百分比；已加载文件清单 + 单文件 token；新增内容增量预估 |
| §3 | 缓存观测 | 最近 30 分钟 ≤100 次请求的平均缓存命中率 |
| §4 | 工作区文件操作 | 目录树（新建/切换/关闭工作区）；文件名模糊搜索；内置编辑器 + 复制"相对路径+行号" |
| §6 | 会话与导出 | 会话 CRUD + 按项目分类；导出会话/日志/任务报告；Prompt+文件组合模板一键复用 |

### 1.3 关键结论（研究先行）

- **后端数据大多已存在，ACP 协议面有系统性缺口**。新增约 8 个 ACP 方法 + 4 处事件/字段扩展即可支撑全部需求（详见 §4）。
- **双端注册纪律**：ACP server 有进程内（`peri-tui/src/acp_server/requests.rs`）与 stdio（`peri-tui/src/acp_stdio/`）两套分发，新增方法必须双端注册，否则重蹈 `session/rename` 仅进程内可用的现状（`spec/issues/2026-07-25-stdio-missing-features.md`）。
- **几处推翻既有假设的发现**（详见 spec）：`session/query`/`session/suggest-files` 是纸面功能（代码未实现）；`budget-warning` 事件是死代码且生产阈值实为 0.75/0.95；上下文窗口硬编码 200k；会话级模型不存在；per-file token 无记账；`RequestRecord` 无时间戳。

## 2. 设计原则

1. **ACP 单通道**：WebUI 用户交互主路径全部经 ACP transport，遵守 `ARC-BOUNDARY-001`——不直接从 Web 前端驱动 `peri-agent`/`peri-middlewares` 运行时。文件操作、模型查询等能力以**新增 ACP 方法**形式提供，而非前端直连后端内部函数。
2. **对等复刻优先**：TUI 已验证的交互（消息流渲染模型、工具卡片、HITL、slash 命令、@提及）先在 Web 端 1:1 复刻，再谈创新。TUI 的 `TuiRenderUnit` 八变体（`peri-tui/src/kit/tui_render_unit.rs`）是消息流数据模型蓝本。
3. **事件驱动 + 流式渲染**：与 TUI 一致，`session/update` 增量事件驱动 UI；流式 markdown 渲染、自动滚底、用户上滚脱离跟随。浏览器端无需 60fps 节流（DOM 天然增量），但要防高频 chunk 造成 reflow。
4. **复用后端内部函数，不重复实现**：文件读取/目录遍历/token 估算全部复用 `peri-middlewares` 工具内部函数（`read_file_content`、`collect_files`、`should_skip_dir`、`ignore::WalkBuilder`），Web 端只做传输与渲染。
5. **双端注册纪律**（见 §1.3）：新增 ACP 方法在进程内 + stdio 双端注册，acp-hub 对带 session_id 请求自动透传。
6. **前端轻依赖**：前端使用成熟组件（xterm.js、monaco/vs 编辑器、Skim 同源 fuzzy），不引入重型框架；SPA 由后端静态服务。

## 3. 总体架构

### 3.1 部署拓扑

```mermaid
graph TB
    subgraph BROWSER["浏览器 SPA"]
        CHAT["消息流 + 工具卡片"]
        INPUT["输入区 @ / 命令 / 附件"]
        HITL["HITL / AskUser 弹层"]
        FILES["文件树 + 内置编辑器"]
        TERM["xterm.js 终端"]
        DIFF["Diff 视图"]
    end

    subgraph WEBSRV["Rust Web Server（axum，扩展 peri-web-pty）"]
        WS_ACP["/ws/acp — ACP JSON-RPC 桥<br/>请求 + session/update 通知"]
        WS_PTY["/ws/pty — 终端（复用现有）"]
        STATIC["/ — SPA 静态资源"]
    end

    subgraph TRANSPORT["ACP Transport"]
        MPSC["MpscTransport（in-process）"]
        STDIO["StdioTransport（`peri acp` 子进程）"]
    end

    subgraph ACP_SRV["ACP 服务层（共享 handler）"]
        HANDLERS["session/* workflow/* plugin/* + 新增文件/模型方法"]
        EVMAP["Event Mapper → session/update + peri/unstable-event"]
    end

    subgraph AGENT["Agent 层"]
        REACT["ReAct Loop"]
        TOOLS["工具系统（Read/Glob/Grep/Folder…）"]
    end

    CHAT --> WS_ACP
    INPUT --> WS_ACP
    HITL --> WS_ACP
    FILES --> WS_ACP
    TERM --> WS_PTY
    DIFF --> WS_ACP

    WS_ACP -->|模式 A| MPSC
    WS_ACP -->|模式 B| STDIO
    MPSC --> HANDLERS
    STDIO --> HANDLERS
    HANDLERS --> EVMAP
    EVMAP --> REACT
    REACT --> TOOLS
    TOOLS -->|ExecutorEvent| EVMAP
    EVMAP -->|通知| WS_ACP
```

### 3.2 传输层选择

Web 前端（浏览器）经 WebSocket 承载 JSON-RPC 2.0 帧。**WebSocket 帧内容直接对应现有 `IncomingMessage` 模型**（`peri-acp/src/transport/types.rs`：Request/Notification/Response），因此 `/ws/acp` 桥本质上是一个新 Transport。

| 模式 | 后端 | 优点 | 缺点 | 适用 |
|---|---|---|---|---|
| **A（推荐 MVP）** | In-process `MpscTransport`——`peri web` 单进程内同时跑 Web Server 与 ACP 服务层 | 单一二进制；全量 handler（含 rename）可用；配置/ThreadStore 共享；低延迟 | 与 agent 强耦合；多进程连同一后端不可行 | 本地单机 Web 客户端 |
| **B（远期）** | Out-of-process——`/ws/acp` 桥 spawn `peri acp --cwd` stdio 子进程（acp-hub 模式，`acp-hub/src/hub.rs`） | 解耦；Web 端与 agent 进程分离，可独立部署 | stdio 侧缺口（rename 等）需补齐；进程管理 | 独立部署 / 进程隔离场景 |

两种模式的 `/ws/acp` 帧协议完全一致，切换只换桥接后端。MVP 用模式 A。

### 3.3 与现有代码的关系

- **服务端**：扩展 `peri-web-pty` 或新建 `peri-web` crate（axum 骨架、PTY handler、静态服务全部可复用）。
- **ACP 服务层**：新增 `acp_ws` 前端（第三前端，对齐 `acp_server`/`acp_stdio`）；handler 复用现有分发表。
- **终端**：直接复用 `peri-web-pty/src/pty_session.rs` + `ws_handler.rs`（多分屏、UTF-8 残字节缓冲等已解决）。
- **前端**：当前单 HTML（`peri-web-pty/index.html`）升级为 SPA 目录（可继续 `include_str!` 或改为 assets embed）。

## 4. ACP 协议面：现状、缺口与新增面

完整缺口分析见 spec §1-§6。此处是设计定稿：**新增方法清单**（全部双端注册）与**事件扩展清单**。

### 4.1 新增方法

| 方法 | 阶段 | 参数 → 返回 | 复用实现 | 支撑需求 |
|---|---|---|---|---|
| `session/delete` | 1 | `{session_id}` → `{}` | `ThreadStore::delete_thread`（store.rs:42，已有测试） | §6.1 |
| `session/rename`（stdio 补齐） | 1 | `{session_id, title}` → `{}` | `thread_store.update_title` | §6.1 |
| `session/list_files` | 1 | `{cwd?, path?, max_depth?, name_filter?}` → `[{path, name, is_dir, size, modified}]` | `collect_files`（glob.rs:49）/ `ignore::WalkBuilder` | §4.1 / §4.2 |
| `session/read_file` | 1 | `{path, offset?, limit?}` → `{content, total_lines}` | `read_file_content`（at_mention/file_reader.rs:28） | §4.3 |
| `session/list_workspaces` | 1 | `{}` → `[{cwd, session_count}]` | `list_threads` 取 distinct cwd | §4.1 |
| `session/estimate_tokens`（可选） | 1 | `{text}` → `{tokens}` | `chars()/4` 纯函数 | §2.3 |
| `session/set_model`（注册 handler） | 2 | `{session_id, model}` → `{}` | client 已有（client.rs:432），服务端补分发 | §1.2 |
| `session/switch-provider` | 2 | `{session_id, provider}` → `{}` | 落地为 config 分发 | §1.2 |
| `session/execute-command`（注册 handler） | 2 | `{session_id, command, args}` → `{}` | 现有 Immediate 命令注册表 | §6.3 |

### 4.2 事件/字段扩展

| 扩展 | 阶段 | 载体 | 支撑需求 |
|---|---|---|---|
| `config_options` 增加 `context_window` | 1 | `session/new`/`load` 响应 + `ConfigOptionUpdate` | §1.1 |
| `UsageUpdate._meta.cacheHitRate30m` | 2 | 现有 `session/update`（受 `caps.token_stats` 门控） | §3.2 |
| `budget-warning` 生产发射端 | 2 | 现有 `peri/unstable-event`（类型已有，接线 `token.rs:161-173`） | §2.1 |
| 会话上下文文件清单 + per-file token | 2 | 新 `session/query` resource 或 `session/update` 事件 | §2.2 |

### 4.3 结构性改造（阶段 2，需独立设计）

- **会话级模型**（§1.2 核心）：provider/active_alias 目前是 `StdioContext` 全局单例（`acp_stdio/context.rs:46`），需下沉到 `SessionInfo` per-session 字段；`session/new` 接受 model、`prompt_exec` 按会话解析 provider。**最侵入项**。
- **reasoning 开关**（§1.2）：`ProfileConfig.effort` 改 `Option<String>`，`into_model()` 适配器增加"无思考"分支（Anthropic 无 extended thinking 时的 max_tokens 分配、OpenAI 不注入 `reasoning_effort`）。
- **per-file token 记账**（§2.2）：在 4 个注入点（AGENTS.md / skills 摘要 / @mention / Read 工具结果）登记 `context_files: Vec<{path, tokens}>`，估算复用 `chars()/4`（无 tiktoken，标注为"预估"而非精确值）。
- **缓存窗口聚合**（§3）：`RequestRecord` 加时间戳；`TokenTracker::cache_hit_rate_window(now, 1800, 100)` 加权平均（口径沿用 `Σcache_read/Σinput_tokens`）。
- **budget-warning 生产发射**（§2.1）：`act.rs` 的 `StateSnapshot` 发射处接线 `should_warn`（生产阈值 0.75），激活现有死事件链路。
- **Prompt 模板配置**（§6.3）：`PeriConfig.commands` 配置 + `AvailableCommands` 并入；`session/execute-command` 注册。

## 5. 客户端能力面（UI 蓝图）

### 5.1 布局

```
┌─────────┬──────────────────────────┬───────────────────────┐
│ 会话侧栏 │        消息流             │  右栏（可切换）        │
│ 按项目   │  用户气泡/助手气泡/        │  Diff / 文件预览 /     │
│ 分组     │  工具卡片/系统条/子代理组   │  终端 / 任务板        │
│ 搜索     │  流式 markdown + reasoning│                      │
├─────────┴──────────────────────────┴───────────────────────┤
│ 输入区：多行 + @ 文件 + / 命令 + 附件 + token 用量           │
│ 状态栏：权限模式 / cwd / provider/model / CPU / 缓存命中率    │
└────────────────────────────────────────────────────────────┘
```

- **消息流**：对等 TUI 的八种 `TuiRenderUnit` 变体——用户气泡（含 `<system-reminder>` 识别）、助手气泡（markdown + 折叠 reasoning）、工具卡片（状态点 + 可展开 args/输出 + 错误态 + 内嵌 diff）、系统条、子代理组（可折叠）、分隔线、AskUser 块。
- **右栏**是 Web 对 TUI 的碾压点：diff 视图（逐 hunk Keep/Undo，参照 Zed）、内置文件编辑器（monaco 或轻量）、终端（xterm.js）、任务看板（后台并行 agent，参照 Replit board）。
- **输入区**：多行、`@path#L{start}-{end}` 引用语法（复用 `at_mention/parser.rs:98-119`）、`/` 命令菜单、图片粘贴、token 用量（靠近输入框，参照 Zed/Qwen）、**发送三态**（Queue/Steer/Stop，参照 Copilot——需 ACP 新增排队语义，单列远期项）。

### 5.2 与 TUI 面板对等映射

TUI 面板（`peri-tui/src/kit/panels/`）→ Web 端页面/抽屉：

| TUI 面板 | Web 端形态 | ACP 数据源 |
|---|---|---|
| thread_browser | 会话侧栏（按 cwd 分组 + 搜索） | `session/list`（扩展 created_at/message_count） |
| model | 模型选择器（每会话） | `config_options` + 阶段 2 会话级模型 |
| config | 设置页 | `session/update_config` |
| mcp / plugins / skills / cron / hooks / tasks / workflow / memory / login / betas / theme | 设置抽屉 + 任务板 | `session/query`（阶段 2 落地）+ `AvailableCommands` |
| agent / status | 状态栏 + 后台 Agent 栏 | `StateSnapshotMeta` + `subagent-started/stopped` |

### 5.3 HITL 设计（关键差异点）

- `request_permission` 渲染为**非阻塞横幅/面板**（可排队多个待审），不打断流；三按钮 allow-once / allow-forever / deny；edit 类先展示 diff 预览再批准（竞品 Windsurf staged diff 模式）。
- 权限模式切换 UI（default / plan / acceptEdits / bypass，Claude Code 模式），对应 `session/set_mode`。
- `elicitation/create` → 结构化表单弹层（现有 `AskUserBlock` 模式）。

## 6. 需求 → 能力映射（设计定稿）

| 需求 | 主要实现位置 | ACP 依赖 | 阶段 |
|---|---|---|---|
| §1.1 模型列表/当前/上下文窗口 | 前端模型选择器 + `config_options` | `context_window` 进 config_options | 1 |
| §1.2 会话级模型 / reasoning | 后端会话级 model 重构 + effort 改 Option | `set_model`/`switch-provider` 落地 | 2 |
| §2.1 token/百分比/预警 | 前端状态栏 + 事件消费 | `budget-warning` 接线 | 1（展示）+ 2（预警） |
| §2.2 文件清单 + 单文件 token | 新会话上下文面板 | per-file 记账 + 下发通道 | 2 |
| §2.3 增量预估 | 前端本地 `chars()/4`（或 `estimate_tokens`） | 可选方法 | 1 |
| §3.2 缓存命中率 | 状态栏/指标卡 | `cacheHitRate30m` | 2 |
| §4.1 目录树/工作区 | 左栏文件树 | `list_files` + `list_workspaces` | 1 |
| §4.2 文件名搜索 | 前端 fuzzy（Skim 照搬） | `list_files.name_filter`（可选） | 1 |
| §4.3 内置编辑器 + 复制引用 | 右栏编辑器 | `read_file` | 1 |
| §6.1 会话 CRUD + 分类 | 会话侧栏 | `delete` + `SessionInfo` 扩展 | 1 |
| §6.2 导出 | 前端（session/load → JSON/Markdown） | 无新方法 | 1 |
| §6.3 Prompt 模板 | 模板管理器 | `execute-command` 注册 + `commands` 配置 | 2 |

## 7. 竞品交互借鉴（来自 23 客户端调研）

落地优先级排序（P0 进 MVP、P1 二期、P2 远期）：

| 借鉴 | 来源 | 落地 | 优先级 |
|---|---|---|---|
| 非阻塞 HITL 横幅 + 审批队列 | Cline/Claude Code | request_permission 渲染 | P0 |
| 工具卡片状态点 + 可展开 args/输出 | 全行业基线 | tool_call/tool_call_update | P0 |
| 逐 hunk Keep/Undo + 文件树 diff dot | Zed/Cursor | diff 视图 + list_files 标注 | P0 |
| 发送三态（Queue/Steer/Stop） | Copilot | 输入区（需 ACP 排队语义） | P1 |
| 任务看板（Drafts/Active/Ready/Done） | Replit | 后台并行 agent | P1 |
| checkpoint 时间线 + Restore | Cursor | 基于现有 rewind-preview 扩展 | P1 |
| 会话分享 + 多级可见性 | Amp | 分享链接 | P2 |
| OS 通知三档 + 声音 | VS Code/OpenCode | Notification API | P2 |
| @提及历史线程/技能 | Zed | 输入区 | P2 |

## 8. 分阶段实施路径

**两阶段划分**：阶段 1 = 纯协议面/前端表面工作（不触碰 agent 运行时与配置语义）；阶段 2 = 6 项核心机制改造（会话级模型、reasoning 开关、per-file token 记账、缓存窗口聚合、budget-warning 接线、Prompt 模板配置）。详见 spec §7。

| 阶段 | 后端 | Web 前端 | 验收 |
|---|---|---|---|
| 1（表面） | `session/delete`、stdio `rename`、`SessionInfo` 扩展、`list_files`/`read_file`/`list_workspaces`、`context_window` 进 config_options | 会话侧栏（列表/分组/CRUD/JSON 导出）+ 文件树 + 内置编辑器 + fuzzy + 复制引用 + 模型选择器（全局）+ 上下文占用指示 | 双端 delete/rename/list_files/read_file 单测；前端 CRUD/文件全流程 |
| 2（核心机制） | 会话级模型（`SessionInfo.model` + `set_model`/`switch-provider`）、effort 改 Option、per-file token 记账、cache 窗口聚合 + `cacheHitRate30m`、`budget-warning` 接线、`commands` 配置 + `execute-command` 注册 | 会话级模型选择器 + reasoning 开关、上下文文件面板、缓存命中率指标、模板管理器 | 多会话模型隔离契约测试；reasoning 矩阵；窗口聚合边界测试；记账测试；模板展开全链路 |

MVP 定义：**阶段 1 全部**（会话管理 + 工作区文件操作 + 模型查看 + 上下文基础展示），这是 `webui_requirement.md` 标称的"核心桌面端能力"，且后端改动最小（零核心机制改动）、前端价值最大。阶段 2 的 6 项核心机制改造按需独立推进。

## 9. 风险与约束

1. **会话级模型改造（阶段 2）**：全局 provider 单例是多年设计假设，触及 `prompt_exec`/`agent_pool`/`config_options`；须先出独立设计文档，遵守 `ARC-FROZEN-001`（会话级覆盖不得破坏 frozen prompt 契约）。
2. **per-file token 是近似值**：`chars()/4` 无 tiktoken，只能作"预估/参考"，UI 必须区分"API 精确用量"与"本地预估占用"。
3. **阈值口径**：需求文档写 0.70/0.85，生产实际 0.75/0.95（`CompactConfig`）——WebUI 展示从事件读真实值，不硬编码。
4. **双端注册纪律**：新增方法漏注册任一 transport 即产生"进程内可用、外部不可用"（当前 rename 的现状）；验收必须双端过。
5. **`session/query` 与 `suggest-files` 落地**：面板数据源目前 TUI 直接读本地 `PERI_CONFIG_HANDLE`/`SERVICE_SNAPSHOT`（不走 ACP）；WebUI 不能复用 TUI 内部逻辑，面板数据必须经 `session/query` 或事件通道提供——这是阶段 2 的隐性工作量。
6. **前端规模**：对等 TUI 八变体消息流 + 文件编辑器 + 终端 + diff，属完整 SPA；建议 MVP 先做消息流 + 会话 + 文件三块，终端二期。
