# peri webui: Agent Web UI 设计

**日期**: 2026-08-03
**状态**: 已批准（brainstorming 完成）
**范围**: `peri webui` 新子命令，在 `peri-tui` 内新增 `webui/` 模块

## 目标

将 Web 端从"浏览器里的 TUI"（`peri web` PTY 方案）升级为真正的 Web 项目：移动端友好的 Agent 对话 UI，复用现有 ACP 架构，前端代码嵌入 Rust 二进制。

## 动机

- 现状 `peri web` 本质是 xterm.js 渲染 TUI 的 ANSI 帧，非 Web 项目：无 DOM、无结构化事件、无 JSON-RPC，UI 天花板被钉死在 TUI 上
- 项目已有 ACP 分离架构（`peri-acp` + `run_acp_server` transport-agnostic），架构评审明确指出"扩展 WebSocket 传输只需新增一个 trait 实现"（`docs/review/2026-06-14-architecture-review.md:65`）
- 历史 relay-server（真 Web 前端）在架构清理时被删除，Web 端退化——本设计用 ACP 原生路径重建，不重蹈"事件语义分叉"覆辙

## 非目标

- 不改变 `peri web`（PTY 终端）行为，保留 `peri-web-pty` crate
- 不做多客户端、不做真实鉴权体系（token 仅防 LAN 随意访问）
- 不恢复历史会话（断线重建会话，v1 不做历史恢复）
- 不在 TUI 内新增终端/浏览器面板
- 不引入前端构建工具链（vanilla JS + 单 HTML）
- 前端 JS 不做自动化测试（协议层由 Rust e2e 覆盖）

## 用户需求约束

- Rust 实现，前端代码嵌入 Rust（`include_str!`）
- 前端简化：单 HTML + vanilla JS，无运行时外部依赖（离线可用）
- 不需要鉴权体系、不需要多客户端（单活跃连接）
- 每次启动随机生成 token，浏览器输入 token 登录
- 支持移动端

## 架构

### 总体结构

```
peri webui ──▶  peri-tui/src/webui/  (新模块，与 acp_server/ 平级)
                   │
                   ├─ App::new().await ──▶ app.services  (复用现有 bootstrap)
                   ├─ build_acp_server_config(&app.services)   ← 从 run_tui(main.rs:771-798) 抽取的共享函数
                   ├─ axum Router:
                   │     GET  /              → index.html（未登录 → 登录页）
                   │     POST /api/login     → token 校验 → 单活跃 session cookie
                   │     GET  /ws            → cookie 校验 → WebSocket upgrade
                   └─ 首个 WS 连接 → WsTransport::new(socket)
                                  → run_acp_server(Arc::new(ws_transport), cfg)
```

### 新增文件（`peri-tui/src/webui/`）

| 文件 | 职责 |
|------|------|
| `mod.rs` | `pub async fn start_server(config)` 入口 |
| `config.rs` | `WebUiConfig { port }`，env `WEBUI_PORT`（避免与 PTY 的 `PORT` 冲突） |
| `token.rs` | 启动时生成 32-hex 随机 token + 恒定时间比较 |
| `login.rs` | 登录 session 管理：单活跃会话，随机 session id → cookie |
| `ws_transport.rs` | 核心：`WsTransport: AcpTransport`（与 mpsc/stdio 并列的第三个实现） |
| `server.rs` | axum Router + login/ws handlers |
| `index.html` | 整个前端，`include_str!` 嵌入 |

### `WsTransport` 设计

- 角色：ACP **server 侧** transport（等价 `MpscServerTransport`）
  - `recv()` → 浏览器发来的 JSON-RPC request/notification（`session/new` 等），由 WS reader task 解析填充 mpsc channel
  - `send_request`/`send_notification` → 推送 `session_update`/`peri/agent_event`/`peri/*` 给浏览器；`send_request` 需要 pending map 做 id 关联（`RequestPermission`/`Elicitation` 是 server 发起、浏览器应答，reader task 把 Response 路由回 oneshot）
  - `send_response` → 把 server 对浏览器请求的应答发回（浏览器自己的 request→response 关联在 JS 侧）
- 结构：`(ws_sender, pending_map, next_id, mpsc::Receiver<IncomingMessage>)`，与 `MpscServerTransport` 对称（含 reader task + pending map）

### `build_acp_server_config` 抽取

把 run_tui 中 `AcpServerConfig` 组装（provider/peri_config/permission_mode/cron/mcp_pool/channel_state/plugin_*/hooks/tool_search/shared_tools/thread_store/langfuse/session_manager）抽为共享函数，`run_tui` 与 `webui` 共用——单点修改，两条路径同步。

### 依赖变更

- `peri-tui/Cargo.toml` 增加 `axum = { workspace = true, features = ["ws"] }`（workspace 已有声明，仅补 feature）
- token 比较不引新 crate（手写恒定时间比较）；UUID 复用现有依赖

### CLI

`Commands::WebUi { #[arg(long)] port: Option<u16> }`，默认 0（随机端口）。启动打印 `http://<LAN-IP>:<port>` + token，自动开浏览器（复用 `open_browser` 思路）。绑定 `0.0.0.0` 使移动端可通过 LAN IP 访问。

**LAN IP 探测**：用 UDP connect 技巧（`UdpSocket::bind("0.0.0.0:0")` → `connect("8.8.8.8:80")` → `local_addr()`），获取出口网卡 IP，无需新增 crate。探测失败时 fallback 打印 `0.0.0.0`。

## 前后端协议与事件流

- 传输：单条 WebSocket，JSON-RPC 2.0。前端是 ACP client（等价 TUI 的 `AcpTuiClient`），后端就是 `run_acp_server`——协议完全复用现有 ACP，不发明新协议

### 前端 → 后端（request，等待 response）

| 方法 | 用途 |
|------|------|
| `session/new` | 创建会话（携带 cwd），拿到 session_id |
| `session/prompt` | 提交用户消息，流式执行 |
| `session/cancel` | 停止按钮 |
| `session/set_config_option` | 可选：模式/模型切换（v1 不提供 UI，仅保留协议能力） |

### 后端 → 前端（notification，无响应）

| 通知 | 前端动作 |
|------|----------|
| `session_update` | 标准 ACP 事件（usage、session_info 等），v1 渲染次要信息 |
| `peri/agent_event` | 主事件流：完整 `ExecutorEvent`，JS 端映射 |
| `peri/*` | SubAgent/Compact 等自定义通知 |
| 合成 `AgentDone` | prompt 结束收尾 |

### 后端 → 前端（request，必须应答）

| 方法 | 前端动作 |
|------|----------|
| `RequestPermission` | HITL 审批弹窗（allow/deny），用户点选后 `send_response` |
| `Elicitation` | AskUser 提问弹窗（单选/多选/文本），作答后 `send_response` |

### JS 端事件映射（对应 TUI `map_executor_event` 的简化版）

| ExecutorEvent | 渲染 |
|---------------|------|
| `TextChunk` | 追加到当前 assistant 气泡（流式） |
| `AiReasoning` | 追加到可折叠"思考"区块 |
| `ToolStart` | 插入工具卡片（名称+参数摘要），标记进行中 |
| `ToolEnd` | 卡片填充结果/错误，变为可折叠 |
| `StateSnapshot` | 整树重建（断线重连/兜底对账） |
| `SubAgentStarted/Stopped` | 子代理分区（折叠块） |
| `CompactStarted/Completed` | 顶部压缩指示条 |
| `LlmCallEnd(usage)` | 底部 token 计数（可折叠） |

### 会话状态机（JS）

`idle → session/new → waiting(prompt) → streaming → done → waiting`；`AgentDone` 或 prompt response 到达后回 `waiting`。断线 → 显示重连提示 + 用 `session/new` 重建（v1 不要求历史恢复）。

### 一致性保证

事件语义以 ACP 层为单一来源（TUI/IDE/Web 三端共享 `map_event_to_updates`），JS 只做渲染映射，不发明语义。

## Token 登录流程

```
启动：生成 32-hex token（内存态，不落盘）
      打印  http://<LAN-IP>:<port>
            token: a3f9...
      自动开浏览器（可选）
  │
浏览器 GET /      → 无 cookie → 返回登录页（含 token 输入框）
POST /api/login  → 恒定时间比较 token
      │ 成功 → Set-Cookie: peri_web_sid=<随机session id>（HttpOnly，仅内存态）
      │ 失败 → 401，登录页提示错误
GET /ws           → cookie 校验通过 → upgrade；失败 → 401 关闭
  │
首个 WS 连接成功 → 标记"已占用"，后续连接 409 拒绝（单客户端约束）
```

**单客户端占用的语义**：占位标记与连接生命周期绑定——连接关闭（含浏览器刷新导致的旧连接断开）即释放占位，新连接可再占。拒绝条件是有**存活的**活动连接，而非曾经连过。

- token 与 session id 都不落盘、不写日志，进程结束即失效
- 登录成功后 JS 直接建 WS；cookie 带 HttpOnly 防 XSS 读取
- LAN 暴露面 = 只有知道 token 的人能连；无 token 时登录页可访问但不泄漏任何会话数据
- **权限模式**：webui 复用现有 `app.services.permission_mode` 逻辑（默认随 `YOLO_MODE`，`--approve`/`--permission-mode default` 时启用 HITL 审批）。HITL 弹窗仅在需要审批的工具触发时出现，AskUser 弹窗始终可用

## 移动端前端 UI

**布局**（`index.html` 全部内联，无外部依赖、离线可用）：

```
┌─────────────────────────┐
│ 状态栏: 会话状态/停止按钮  │  ← 固定顶部
├─────────────────────────┤
│  用户消息气泡             │
│  assistant 消息(Markdown)│  ← 滚动区，自适应高度
│  工具卡片(折叠)           │
│  子代理分区(折叠)         │
│  思考区块(折叠)           │
│  …                      │
├─────────────────────────┤
│  [输入框]        [发送]   │  ← 固定底部，safe-area-inset
└─────────────────────────┘
```

**移动端适配**：
- `<meta name="viewport">` + 响应式宽度；软键盘弹出时输入框上移（`visualViewport` 监听）
- 发送 = 输入框"发送"按钮（避免移动端 Enter 换行歧义）；桌面端 Enter 发送、Shift+Enter 换行
- 触控友好：按钮 ≥44px 命中区、折叠卡片大点击区、`user-select` 允许复制代码
- 深色主题（`prefers-color-scheme`）

**Mini Markdown 渲染器**（~100 行 JS）：代码围栏（` ``` ` → `<pre>` + 复制按钮）、行内代码、标题、粗体/斜体、有序/无序列表、链接。不做表格/图片/HTML。

**弹窗**：
- HITL 审批：工具名 + 参数摘要 + 允许/拒绝按钮（对应 `RequestPermission`）
- AskUser：options 单选/多选 + 文本输入（对应 `Elicitation`）

**渲染安全**：所有 LLM/工具输出先 `textContent` escape，再走 mini markdown（白名单标签），杜绝 XSS——这是 web 前端区别于 TUI 的新增安全边界。

## 错误处理

| 场景 | 行为 |
|------|------|
| token 错误 | 401 + 登录页提示（不泄漏信息） |
| 无 cookie 访问 `/ws` | 关闭连接，前端回到登录态 |
| 第二个客户端连接 | 409 拒绝（单客户端约束，日志 warn） |
| WS 中途断开 | Rust 侧 `run_acp_server` 的 `recv()` 返回 `None` → server 循环自然退出；JS 侧显示"连接断开"，可刷新重连（v1 不恢复历史） |
| `session/prompt` 失败 | prompt response 带 error，JS 显示错误气泡，状态回 `idle` |
| LLM 工具错误 | 走正常 `ToolEnd` 事件流（错误建议层照常注入），前端只渲染 |
| 服务器启动失败 | 启动时 `anyhow` 上抛，打印错误并 exit 非零（对齐 `peri web` PTY 行为） |

## 测试

**Rust 侧**（对齐项目风格：同目录 `_test.rs`，中文注释/断言，测试隔离禁止写全局配置）：

| 测试 | 位置 | 内容 |
|------|------|------|
| `token_test.rs` | `token.rs` 同目录 | 生成格式/长度、恒定时间比较正确性（含长度不同分支） |
| `login_test.rs` | `login.rs` 同目录 | 登录成功/失败、session 占用后第二个登录行为 |
| `ws_transport_test.rs` | `ws_transport.rs` 同目录 | JSON-RPC 往返：request/notification/response 三方向，非法 JSON、二进制帧 |
| `ws_e2e_test.rs` | `peri-tui/tests/` | 端到端：tokio-tungstenite 连真实 axum server（token 登录 → `session/new` → `session/prompt` 收到 `AgentDone`），复用 peri-web-pty `ws_e2e_test.rs` 模式 |

**前端 JS**：v1 不做自动化测试（无构建工具链），协议层由 Rust e2e 覆盖，DOM 层人工验证。

## 实施顺序

1. 抽取 `build_acp_server_config`（run_tui 与 webui 共用，行为不变）
2. `webui/` 骨架：config/token/login + axum server + index.html 占位
3. `WsTransport` + `run_acp_server` 接线（先验证 `session/new` 往返）
4. 前端 JS：登录页 → 建会话 → 流式渲染 → 工具卡片 → HITL/AskUser 弹窗 → 子代理/compact 渲染
5. e2e 测试 + 手动移动端验证（Chrome DevTools 设备模拟）

## 验证

- `cargo build -p peri-tui` 编译通过
- `cargo test -p peri-tui` 全部通过（含新增 webui 测试）
- `cargo test -p peri-web-pty` 仍通过（PTY 路径不受影响）
- 手动：`cargo run -p peri-tui -- webui` 启动，手机浏览器访问 `<LAN-IP>:<port>`，输入 token 后完成一轮对话（含一次工具调用 + 一次 HITL 审批 + 一次 AskUser）
