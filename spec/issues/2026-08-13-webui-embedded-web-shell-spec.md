# WebUI 内嵌 Web Shell（可隐藏终端面板）+ 浏览器 Title 会话名 Spec

**状态**：已实现（2026-08-13，方案逐项确认后落地；未提交）
**关联设计**：`docs/design/web-client-design.md`（模式 A in-process）
**创建日期**：2026-08-13
**需求确认**（逐项提问已确认）：
1. 终端嵌入主聊天 SPA（`web-static/index.html`），与队列面板并列在右栏底部
2. 单终端（每会话一个），可隐藏/可显示；隐藏仅收起 UI，PTY/WS 保持运行
3. shell 启动目录 = 当前会话 cwd
4. xterm.js 本地 vendored（不引 CDN），保持 SPA 自包含
5. 浏览器 title 只显示会话名（无前缀；无会话时回退 `Peri`）

## 0. 结论速览

现状：`peri-web-pty` 已有完整 PTY 能力（`/ws/pty` handler、xterm.js 多分屏 UI、UTF-8 残字节缓冲、resize 命令、Windows ConPTY 退出轮询），且已同时挂载到 `peri web --client`（`build_workspace_router`）与 daemon（`/sessions/{id}/ws/pty`）。主 SPA（`web-static/index.html`）是零外部依赖的单文件（`include_str!` 嵌入），没有终端 UI，只有 `!cmd` 一次性 shell。

本需求 = 把已有 PTY 能力接入主 SPA，改动最小化：

1. **`/ws/pty` 支持按会话 cwd 启动**：`WsQuery` 增加可选 `cwd` 参数，优先于服务端 `state.cwd`。其余 PTY 逻辑零改动。
2. **xterm 本地 vendored**：xterm 5.3.0（与 `peri-web-pty` 同版本）的 `xterm.min.js` + `xterm.css` 放入 `peri-tui/web-static/xterm/`，经 `include_str!` 嵌入，web client 与 daemon 各挂 `/xterm/xterm.js`、`/xterm/xterm.css`（root 绝对路径）。
3. **主 SPA 终端面板**：右栏 `#right-top` 内 `#queue-pane` 正下方新增 `#term-pane`（默认折叠 34px 标题条），主工具栏加「▸ 终端」切换按钮，可见性 localStorage 持久化。首次显示才初始化 xterm + 连接 `basePath + "/ws/pty?cwd=..."`；隐藏仅收起 UI，WS 保持打开。
4. **浏览器 title 会话名**：`MutationObserver` 监听 `#main-title`，同步 `document.title = 会话名`；「未选择会话」时回退 `Peri`。

**架构原则**：零 agent 运行时改动；不触碰 ACP 协议面（无新 RPC 方法）；不改 PTY 传输层；`peri-web-pty` 仅加一个可选查询参数。

## 1. 后端改动

### 1.1 `peri-web-pty/src/ws_handler.rs`：WsQuery 增加 cwd

- `WsQuery` 增加 `#[serde(default)] pub cwd: Option<String>`。
- `handle_socket` 中 `let cwd = q.cwd.as_deref().or(state.cwd.as_deref());` 传给 `PtySession::spawn`。
- 安全性：cwd 是查询参数（用户可控），但终端本就执行任意命令，无新增权限面；spawn 失败走既有错误路径（写 `[failed to spawn ...]` 后关连接）。
- 补充 `WsQuery` 解析测试（`ws_handler_test.rs`）：带/不带 `cwd` 参数的解析。

### 1.2 xterm 静态资源路由

- 新增 `peri-tui/web-static/xterm/`：`xterm.min.js`（`@xterm/xterm@5.3.0`）、`xterm.css`、`addon-fit.min.js`（`@xterm/addon-fit@0.11.0`），版本与 `peri-web-pty/index.html` 引用一致。
- `peri-tui/src/web/mod.rs`（web client）：
  ```rust
  Router::new()
      .route("/", get(index))
      .route("/xterm/xterm.js", get(xterm_js))
      .route("/xterm/xterm.css", get(xterm_css))
      .route("/xterm/addon-fit.js", get(xterm_addon_fit))
      .route("/ws/acp", get(handle_ws_acp))
      .with_state(state)
      .merge(pty_router)
  ```
  各 handler 返回对应 `Content-Type`（`application/javascript` / `text/css`）+ `include_str!`。
- `peri-tui/src/daemon/mod.rs`（daemon）：`build_router` 同样挂两条 root 路由（daemon 的 `/sessions/{id}` 页面用绝对路径 `/xterm/...` 引用）。
- 响应头补 `nosniff`（与现有 index 响应一致）。

## 2. 前端改动（`web-static/index.html`）

### 2.1 终端面板结构（右栏底部）

```html
<div id="term-pane" class="collapsed">
  <div id="term-head">
    <span>终端</span>
    <span class="spacer"></span>
    <button id="btn-term-clear" title="清屏">⌫</button>
    <button id="btn-term-collapse" title="折叠/展开">▾</button>
  </div>
  <div id="term-body"></div>   <!-- xterm 挂载点 -->
</div>
```

- 位置：`#right-top` 内 `#queue-pane` 之后；CSS 仿照 `#queue-pane`（`flex: 0 0 auto; height: 260px;`，`.collapsed` 时 `height: 34px`）。
- 默认折叠；可见性经 localStorage 键持久化（与右栏宽度等既有偏好一致）。

### 2.2 切换按钮

- `#main-head` 工具栏（`btn-toggle-scroll` 旁）加「▸ 终端」按钮；与 `#term-pane` 折叠状态双向联动（点按钮展开/收起，面板头 `▾` 收起时按钮文字同步为「终端」）。
- 折叠时 `#term-body` 隐藏；**WS 不关闭**（PTY 继续跑，xterm scrollback 继续累积）。

### 2.3 xterm 初始化与连接

- `<head>` 引入 vendored 资源：`<link rel="stylesheet" href="/xterm/xterm.css">` + `<script src="/xterm/xterm.js">` + `<script src="/xterm/addon-fit.js">`（绝对路径，web client 与 daemon 通用）。
- 惰性初始化：首次显示（或折叠后再次展开）时，若 `Term` 未创建则 `new Terminal({...})` + `FitAddon` + `open(term-body)` + 连接 WS；若已创建则只重新 `fit()` 与 `focus()`。
- WS URL（与 ACP 同款路径推导，index.html:532）：`const ptyUrl = proto + location.host + basePath + "/ws/pty?cwd=" + encodeURIComponent(State.currentCwd || "")`。
- 尺寸：连接前按 `#term-body` 客户区宽高估算 `cols/rows`；`term.onResize` 发送 `{"type":"resize","cols":N,"rows":N}`；面板展开/窗口 resize 时重新 `fit()`。
- 会话/工作区切换（`confirmSwitchSession` / 打开目录 / 新建会话）：若终端已连接，关闭旧 WS 并按新 `State.currentCwd` 重连（新 shell）。
- WS 断线：在终端内打印 `[connection lost — click 重连]` 提示；再次展开/点终端时自动重连。
- 清屏按钮：`term.clear()`（仅清显示，不影响 PTY 输出）。

### 2.4 浏览器 title 会话名

- 启动时挂 `MutationObserver` 监听 `#main-title`（`characterData + childList + subtree`），变化时同步：
  ```js
  document.title = text.trim() && text !== "未选择会话"
      ? text.trim()
      : "Peri";
  ```
- 覆盖全部标题更新路径（新建/加载/删除/切换，index.html:1119/1230/1249/1287），无需逐个改调用点。
- daemon 管理页（`daemon.html`）不动（本次只针对主 SPA 会话页）。

## 3. 测试与验证

- `peri-web-pty`：WsQuery `cwd` 解析单测。
- 手工验证（`peri web --client` 与 `peri daemon` 双路径）：
  1. 点「▸ 终端」→ 面板展开，shell 出现在会话 cwd（`pwd` 验证）
  2. 隐藏 → 显示，历史输出保留、进程未死（`echo 123; sleep 30` 后隐藏 5s 再显示）
  3. 切换会话/目录 → 新 shell 在新 cwd 启动
  4. 终端内运行命令正常回显、resize 生效、中文/emoji 不乱码
  5. 浏览器 tab title 显示会话名；无会话时 `Peri`
  6. 断网（停 daemon）→ 终端提示连接丢失；恢复后重连
- `cargo clippy -p peri-tui --all-targets -- -D warnings`、`cargo clippy -p peri-web-pty --all-targets -- -D warnings`。
- SPA 无构建步骤，直接 `node --check`（抽取 `<script>` 校验语法）。

## 4. 改动文件清单

| 文件 | 改动 |
| --- | --- |
| `peri-web-pty/src/ws_handler.rs` | `WsQuery.cwd` + spawn 参数优先 |
| `peri-web-pty/src/ws_handler_test.rs` | cwd 解析测试 |
| `peri-tui/src/web/mod.rs` | `/xterm/*` 静态路由（web client） |
| `peri-tui/src/daemon/mod.rs` | `/xterm/*` 静态路由（daemon） |
| `peri-tui/web-static/xterm/` | 新增 vendored xterm 5.3.0 |
| `peri-tui/web-static/index.html` | 终端面板 + 切换 + xterm 接入 + title 同步 |

## 5. 不做的事（范围外）

- 不新增 ACP 方法、不改 `AcpTransport` trait 与协议面
- 不改 `peri-web-pty` 的多分屏/独立页面能力
- 终端会话不持久化（刷新页面 = 新 shell）
- 不做面板高度拖拽（固定 260px）
- daemon 管理页不做终端
