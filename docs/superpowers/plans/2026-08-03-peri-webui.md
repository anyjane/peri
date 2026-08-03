# peri webui: Agent Web UI 实施计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 新增 `peri webui` 子命令，在浏览器中提供移动端友好的 Agent 对话 UI（复用 ACP 架构，WebSocket 作为第三个 AcpTransport 实现）。

**Architecture:** `peri-tui` 内新增 `webui/` 模块。浏览器是 ACP client（JSON-RPC over WebSocket），后端复用 `run_acp_server(transport, cfg)`——`WsTransport` 实现 `AcpTransport` trait（与 mpsc/stdio 并列）。启动生成随机 token，浏览器输入 token 登录（单活跃 session cookie）。单客户端约束通过 `Mutex<Option<AcpServerConfig>>` take/restore 实现。前端为单 HTML + vanilla JS（`include_str!` 嵌入，无外部依赖，离线可用）。

**Tech Stack:** Rust 2021 / axum 0.7（ws feature）/ tokio / vanilla JS / uuid v4（token）/ tokio-tungstenite（e2e 测试）

**设计 spec:** `docs/superpowers/specs/2026-08-03-peri-webui-design.md`

## Global Constraints

- 复用现有 ACP：协议方法 `session/new`、`session/prompt`、`session/cancel`、`session/request_permission`、`elicitation/create`，wire 格式必须与 spec/代码一致（见各 Task 的 Interfaces）
- 前端无构建工具、无运行时外部依赖（CDN 禁止）、离线可用
- 测试隔离：禁止写全局配置；用临时 SQLite + 临时 config 路径（对齐 `App::new_headless` 模式）
- 测试命名 `test_<被测对象>_<场景>`，注释/断言消息用中文，Arrange-Act-Assert 无空行
- 日志用 `tracing`，禁止 `println!`/`eprintln!`（CLI 错误处理 `eprintln!` 除外，对齐 `Commands::Web` 现有模式）
- token 与 session id 不落盘、不写日志
- 所有 LLM/工具输出在 JS 渲染前必须 `textContent` escape（防 XSS）
- 字符串截断用字符级操作；本计划不涉及 CJK 截断，但 JS 端 `<pre>` 代码块渲染不得用 `innerHTML` 拼接未转义内容

---

### Task 1: webui 骨架 + token/login + CLI `webui` 子命令（HTTP 层）

**Files:**
- Modify: `peri-tui/Cargo.toml`
- Modify: `peri-tui/src/lib.rs`
- Modify: `peri-tui/src/main.rs`（CLI `Commands::WebUi` + dispatch，模板：`main.rs:454-467` 的 `Commands::Web`）
- Create: `peri-tui/src/webui/mod.rs`
- Create: `peri-tui/src/webui/config.rs`
- Create: `peri-tui/src/webui/token.rs`
- Create: `peri-tui/src/webui/token_test.rs`
- Create: `peri-tui/src/webui/login.rs`
- Create: `peri-tui/src/webui/login_test.rs`
- Create: `peri-tui/src/webui/server.rs`
- Create: `peri-tui/src/webui/index.html`（占位：登录页可用，chat 区为占位 div）

**Interfaces:**
- Consumes: `uuid`（v7 已有，需加 v4 feature）、`axum`（workspace 已有 `axum = { version = "0.7", features = ["ws"] }`）
- Produces:
  - `pub struct WebUiConfig { pub port: u16, pub token: Option<String> }` + `impl WebUiConfig { pub fn from_cli(port: Option<u16>) -> Self }`（config.rs）
  - `pub fn token::generate_token() -> String`（32 hex）、`pub fn token::constant_time_eq(a: &str, b: &str) -> bool`
  - `pub struct login::LoginState` + `new()` / `create_session() -> String` / `validate(&str) -> bool` / `logout()`
  - `pub struct server::ServeInfo { pub port: u16, pub token: String }`
  - `pub async fn server::serve(config: WebUiConfig, bundle: Option<AcpServerBundle>) -> anyhow::Result<ServeInfo>`
  - `pub async fn server::start_server(config: WebUiConfig) -> anyhow::Result<()>`
  - `pub const server::COOKIE_NAME: &str = "peri_web_sid"`
  - `mod.rs` re-exports: `pub use config::WebUiConfig; pub use server::{serve, start_server, ServeInfo};`
  - CLI: `Commands::WebUi { #[arg(long, env = "WEBUI_PORT")] port: Option<u16> }`

**Steps:**

- [ ] **Step 1: 修改 `peri-tui/Cargo.toml` 依赖**

把 `uuid = { workspace = true, features = ["v7"] }`（第 29 行）改为：

```toml
uuid = { workspace = true, features = ["v7", "v4"] }
```

在 `peri-web-pty = { path = "../peri-web-pty" }`（第 41 行）后新增一行：

```toml
axum = { workspace = true }
```

- [ ] **Step 2: 修改 `peri-tui/src/lib.rs` 注册模块**

在 `pub mod update;`（第 25 行）后新增：

```rust
pub mod webui;
```

- [ ] **Step 3: 创建 `peri-tui/src/webui/mod.rs`**

```rust
//! Agent Web UI：移动端友好的浏览器对话界面。
//!
//! 浏览器作为 ACP client（JSON-RPC over WebSocket），复用 `run_acp_server`。
//! 前端单 HTML + vanilla JS，`include_str!` 嵌入二进制。

pub mod config;
pub mod login;
pub mod server;
pub mod token;
pub mod ws_transport;

pub use config::WebUiConfig;
pub use server::{serve, start_server, ServeInfo};

#[cfg(test)]
mod login_test;
#[cfg(test)]
mod token_test;
#[cfg(test)]
mod ws_transport_test;
```

- [ ] **Step 4: 创建 `peri-tui/src/webui/config.rs`**

```rust
//! webui 启动配置。

/// webui 服务配置。
#[derive(Debug, Clone)]
pub struct WebUiConfig {
    /// 监听端口（0 = 随机分配）
    pub port: u16,
    /// 固定 token（测试用）；None = 启动时生成
    pub token: Option<String>,
}

impl WebUiConfig {
    /// 从 CLI 参数 + 环境变量构造（env `WEBUI_PORT`，避免与 PTY 的 `PORT` 冲突）。
    pub fn from_cli(port: Option<u16>) -> Self {
        let port = port
            .or_else(|| {
                std::env::var("WEBUI_PORT")
                    .ok()
                    .and_then(|p| p.parse().ok())
            })
            .unwrap_or(0);
        Self { port, token: None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_from_cli_无port时默认随机() {
        let cfg = WebUiConfig::from_cli(None);
        assert_eq!(cfg.port, 0);
        assert!(cfg.token.is_none());
    }

    #[test]
    fn test_from_cli_指定port() {
        let cfg = WebUiConfig::from_cli(Some(8080));
        assert_eq!(cfg.port, 8080);
    }
}
```

- [ ] **Step 5: 创建 `peri-tui/src/webui/token.rs`**

```rust
//! 启动 token：随机生成 + 恒定时间比较。
//!
//! token 仅存内存，不落盘、不写日志，进程结束即失效。
//! 使用 UUID v4（内部 getrandom）保证 122 bit 密码学随机性。

/// token 字符数（32 hex = 128 bit 熵）。
pub const TOKEN_LEN: usize = 32;

/// 生成 32 位随机 hex token。
pub fn generate_token() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// 恒定时间比较两个字符串。
///
/// 长度不同也执行完整循环（用 0 填充补齐），不通过提前返回泄漏长度差。
/// 调用方应先对输入做长度上限校验（见 server.rs login_handler）。
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    let max = a.len().max(b.len());
    let mut diff = a.len() ^ b.len();
    for i in 0..max {
        diff |= a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0);
    }
    diff == 0
}
```

- [ ] **Step 6: 创建 `peri-tui/src/webui/token_test.rs`**

```rust
use super::token::{constant_time_eq, generate_token, TOKEN_LEN};

#[test]
fn test_generate_token_长度为32且全hex() {
    let token = generate_token();
    assert_eq!(token.len(), TOKEN_LEN);
    assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
}

#[test]
fn test_generate_token_两次生成不同() {
    assert_ne!(generate_token(), generate_token());
}

#[test]
fn test_constant_time_eq_相等() {
    assert!(constant_time_eq("abc123", "abc123"));
}

#[test]
fn test_constant_time_eq_不等() {
    assert!(!constant_time_eq("abc123", "abc124"));
}

#[test]
fn test_constant_time_eq_长度不同返回false() {
    assert!(!constant_time_eq("abc", "abcd"));
    assert!(!constant_time_eq("abcd", "abc"));
}

#[test]
fn test_constant_time_eq_空字符串() {
    assert!(constant_time_eq("", ""));
    assert!(!constant_time_eq("", "x"));
}
```

- [ ] **Step 7: 创建 `peri-tui/src/webui/login.rs`**

```rust
//! 登录 session 管理：单活跃会话。
//!
//! 登录成功后生成随机 session id，写入 HttpOnly cookie；
//! 再次登录使旧 session 失效。全部内存态，进程结束即失效。

use std::sync::Mutex;

pub struct LoginState {
    /// 当前有效的 session id（None = 未登录）
    session_id: Mutex<Option<String>>,
}

impl LoginState {
    pub fn new() -> Self {
        Self {
            session_id: Mutex::new(None),
        }
    }

    /// 登录成功：生成新 session id，旧 session 失效。
    pub fn create_session(&self) -> String {
        let sid = uuid::Uuid::new_v4().simple().to_string();
        *self.session_id.lock().unwrap() = Some(sid.clone());
        sid
    }

    /// 校验 cookie 值是否为当前有效 session id。
    pub fn validate(&self, sid: &str) -> bool {
        match self.session_id.lock().unwrap().as_deref() {
            Some(cur) => cur == sid,
            None => false,
        }
    }

    pub fn logout(&self) {
        *self.session_id.lock().unwrap() = None;
    }
}
```

- [ ] **Step 8: 创建 `peri-tui/src/webui/login_test.rs`**

```rust
use super::login::LoginState;

#[test]
fn test_login_创建后校验通过() {
    let state = LoginState::new();
    let sid = state.create_session();
    assert!(state.validate(&sid));
}

#[test]
fn test_login_未登录时校验失败() {
    let state = LoginState::new();
    assert!(!state.validate("any"));
}

#[test]
fn test_login_错误id校验失败() {
    let state = LoginState::new();
    let sid = state.create_session();
    assert!(!state.validate("wrong-id"));
}

#[test]
fn test_login_新登录使旧session失效() {
    let state = LoginState::new();
    let old = state.create_session();
    let new = state.create_session();
    assert!(!state.validate(&old));
    assert!(state.validate(&new));
}

#[test]
fn test_login_logout后校验失败() {
    let state = LoginState::new();
    let sid = state.create_session();
    state.logout();
    assert!(!state.validate(&sid));
}
```

- [ ] **Step 9: 定义 `AcpServerBundle` + 创建 `peri-tui/src/webui/server.rs`（HTTP 层 + start_server）**

`server.rs` 的 `AppState` 引用 `AcpServerBundle`，但 builder（`build_acp_server_bundle`）在 Task 2 才实现。先在 `peri-tui/src/acp_server/mod.rs` 中 `pub struct AcpServerConfig` 定义后新增类型：

```rust
/// ACP server 装配产物：webui 与 run_tui 共用（builder 见 build_acp_server_bundle）。
pub struct AcpServerBundle {
    pub config: AcpServerConfig,
}
```

然后创建 `peri-tui/src/webui/server.rs`：

```rust
//! webui HTTP/WS 服务器：token 登录 + 单客户端 ACP 接线。

use std::sync::Arc;

use axum::{
    extract::{ws::WebSocketUpgrade, State},
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Mutex;

use crate::acp_server::AcpServerBundle;
use crate::webui::{login::LoginState, token, WebUiConfig};

/// session cookie 名。
pub const COOKIE_NAME: &str = "peri_web_sid";

/// token 输入长度上限（防恒定时间比较被超长输入拖慢）。
const MAX_TOKEN_LEN: usize = 128;

/// serve 返回信息。
pub struct ServeInfo {
    pub port: u16,
    pub token: String,
}

/// 共享服务状态。
pub struct AppState {
    pub token: String,
    pub login: LoginState,
    /// ACP server 配置（单客户端占用：take 后 /ws 拒绝新连接，连接关闭后 restore）
    pub bundle: Mutex<Option<AcpServerBundle>>,
}

#[derive(Deserialize)]
pub struct LoginBody {
    pub token: String,
}

/// 启动 HTTP/WS 服务（后台运行），返回实际端口与 token。
pub async fn serve(
    config: WebUiConfig,
    bundle: Option<AcpServerBundle>,
) -> anyhow::Result<ServeInfo> {
    let token = config.token.unwrap_or_else(token::generate_token);
    let state = Arc::new(AppState {
        token: token.clone(),
        login: LoginState::new(),
        bundle: Mutex::new(bundle),
    });
    let app = Router::new()
        .route("/", get(index))
        .route("/api/login", post(login_handler))
        .route("/api/me", get(me_handler))
        .route("/ws", get(ws_handler))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind(format!("0.0.0.0:{}", config.port)).await?;
    let port = listener.local_addr()?.port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok(ServeInfo { port, token })
}

/// GET / → 嵌入的前端 HTML。
pub async fn index() -> impl IntoResponse {
    let html: &'static str = include_str!("../index.html");
    (
        [(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"))],
        html,
    )
}

/// GET /api/me → 200（已登录）/ 401。
pub async fn me_handler(
    headers: axum::http::HeaderMap,
    State(state): State<Arc<AppState>>,
) -> StatusCode {
    if cookie_valid(&headers, &state) {
        StatusCode::OK
    } else {
        StatusCode::UNAUTHORIZED
    }
}

/// POST /api/login → 校验 token，成功 Set-Cookie。
pub async fn login_handler(
    State(state): State<Arc<AppState>>,
    Json(body): Json<LoginBody>,
) -> Response {
    if body.token.len() > MAX_TOKEN_LEN || !token::constant_time_eq(&state.token, &body.token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "invalid token"})),
        )
            .into_response();
    }
    let sid = state.login.create_session();
    let cookie = format!("{COOKIE_NAME}={sid}; HttpOnly; Path=/");
    (StatusCode::OK, [(header::SET_COOKIE, cookie)]).into_response()
}

/// GET /ws → cookie 校验后升级（Task 4 接线 WsTransport + run_acp_server）。
pub async fn ws_handler(
    headers: axum::http::HeaderMap,
    _ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
) -> Response {
    if !cookie_valid(&headers, &state) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    StatusCode::NOT_IMPLEMENTED.into_response()
}

/// 从 Cookie header 解析并校验 session id。
fn cookie_valid(headers: &axum::http::HeaderMap, state: &AppState) -> bool {
    headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_cookie_sid)
        .map(|sid| state.login.validate(&sid))
        .unwrap_or(false)
}

/// 提取 `COOKIE_NAME=<sid>`。
fn parse_cookie_sid(cookie: &str) -> Option<String> {
    let prefix = format!("{COOKIE_NAME}=");
    cookie
        .split(';')
        .map(str::trim)
        .find_map(|part| part.strip_prefix(&prefix))
        .map(|v| v.to_string())
}

/// 启动入口：App bootstrap + bundle + serve + 打印 URL/token。
/// Task 1 暂不接 ACP bundle（serve 传 None），Task 2 补全。
pub async fn start_server(config: WebUiConfig) -> anyhow::Result<()> {
    let info = serve(config, None).await?;
    let lan = detect_lan_ip().unwrap_or_else(|| "0.0.0.0".to_string());
    tracing::info!("Web UI: http://{lan}:{}/", info.port);
    tracing::info!("token: {}", info.token);
    open_browser(&format!("http://{lan}:{}/", info.port));
    shutdown_signal().await;
    Ok(())
}

/// 探测出口网卡 IP（UDP connect 技巧，不产生真实流量）。
fn detect_lan_ip() -> Option<String> {
    use std::net::UdpSocket;
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    Some(socket.local_addr().ok()?.ip().to_string())
}

/// 尝试用系统默认浏览器打开 URL（失败静默）。
fn open_browser(url: &str) {
    let result = if cfg!(target_os = "macos") {
        std::process::Command::new("open").arg(url).spawn()
    } else if cfg!(target_os = "linux") {
        std::process::Command::new("xdg-open").arg(url).spawn()
    } else if cfg!(target_os = "windows") {
        std::process::Command::new("cmd")
            .args(["/C", "start", url])
            .spawn()
    } else {
        return;
    };
    match result {
        Ok(_) => tracing::info!("browser opened: {url}"),
        Err(e) => tracing::warn!("failed to open browser: {e}"),
    }
}

/// Ctrl+C / SIGTERM 优雅关闭。
async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c().await.expect("install Ctrl+C handler");
    };
    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler")
            .recv()
            .await;
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("shutdown signal received");
}
```

- [ ] **Step 10: 创建 `peri-tui/src/webui/index.html`（占位：登录页可用）**

```html
<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover">
<title>Peri Web UI</title>
<style>
  :root { color-scheme: light dark; }
  body { margin: 0; font-family: system-ui, -apple-system, sans-serif; background: #fafafa; }
  @media (prefers-color-scheme: dark) {
    body { background: #1a1a1a; color: #eee; }
  }
  .container { max-width: 640px; margin: 0 auto; padding: 16px; }
  .card { background: #fff; border-radius: 12px; padding: 24px; box-shadow: 0 1px 4px rgba(0,0,0,.1); }
  @media (prefers-color-scheme: dark) { .card { background: #242424; } }
  input, button { font-size: 16px; padding: 12px; width: 100%; box-sizing: border-box; border-radius: 8px; border: 1px solid #ccc; }
  @media (prefers-color-scheme: dark) { input, button { background: #333; color: #eee; border-color: #555; } }
  button { margin-top: 12px; background: #2563eb; color: #fff; border: none; min-height: 44px; }
  .error { color: #dc2626; margin-top: 8px; }
  .hidden { display: none; }
</style>
</head>
<body>
<div class="container">
  <div id="login-view">
    <div class="card">
      <h1>Peri Web UI</h1>
      <p>请输入终端中显示的启动 token。</p>
      <input id="token-input" type="text" inputmode="verbatim" autocomplete="off" placeholder="token">
      <button id="login-btn">登录</button>
      <div id="login-error" class="error hidden"></div>
    </div>
  </div>
  <div id="chat-view" class="hidden">
    <div class="card">
      <p>已登录。对话界面将在后续版本启用。</p>
    </div>
  </div>
</div>
<script>
// 登录流程：/api/me 判断登录态，未登录则提交 token 到 /api/login。
async function init() {
  const res = await fetch('/api/me');
  const authed = res.ok;
  document.getElementById('login-view').classList.toggle('hidden', authed);
  document.getElementById('chat-view').classList.toggle('hidden', !authed);
}
document.getElementById('login-btn').addEventListener('click', async () => {
  const token = document.getElementById('token-input').value.trim();
  const errBox = document.getElementById('login-error');
  errBox.classList.add('hidden');
  const res = await fetch('/api/login', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ token })
  });
  if (res.ok) {
    location.reload();
  } else {
    errBox.textContent = 'token 无效，请检查终端输出';
    errBox.classList.remove('hidden');
  }
});
document.getElementById('token-input').addEventListener('keydown', (e) => {
  if (e.key === 'Enter') document.getElementById('login-btn').click();
});
init();
</script>
</body>
</html>
```

- [ ] **Step 11: 修改 `peri-tui/src/main.rs` 增加 CLI 子命令**

在 `Commands` 枚举中 `Web` 变体（`main.rs:194-195`）后新增：

```rust
    /// 启动 Agent Web UI（移动端友好的对话界面）
    WebUi {
        /// 监听端口（默认 0 = 随机分配，env WEBUI_PORT）
        #[arg(long, env = "WEBUI_PORT")]
        port: Option<u16>,
        /// 启用 HITL 审批模式（等同 --permission-mode default）
        #[arg(long)]
        approve: bool,
    },
```

在 `Some(Commands::Web)` 分支（`main.rs:454-467`）后新增 dispatch（模板完全照抄 Web 分支的 runtime 构造与错误处理；`approve` 分支对齐 run_tui `main.rs:496-498` 的 `YOLO_MODE` 处理）：

```rust
        Some(Commands::WebUi { port, approve }) => {
            if approve {
                std::env::set_var("YOLO_MODE", "false");
            }
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(4)
                .thread_stack_size(4 * 1024 * 1024)
                .enable_all()
                .build()?;
            rt.block_on(async {
                peri_tui::webui::start_server(peri_tui::webui::WebUiConfig::from_cli(port)).await
            })
            .map_err(|e| {
                eprintln!("Web UI server error: {e:#}");
                std::process::exit(1);
            })
        }
```

- [ ] **Step 12: 运行测试与构建验证**

Run: `cargo test -p peri-tui webui --lib` 与 `cargo test -p peri-tui token --lib`
Expected: 新测试全部 PASS；`test_from_cli_*`、`test_token_*`、`test_login_*` 绿

Run: `cargo build -p peri-tui`
Expected: 编译通过，无警告（若有 unused import，删除）

- [ ] **Step 13: 手动验证 HTTP 层**

Run: `cargo run -p peri-tui -- webui`
Expected: 终端打印 `Web UI: http://<ip>:<port>/` 与 `token: <32hex>`，浏览器自动打开登录页。输入 token 登录成功；输入错误 token 显示"token 无效"。（`/ws` 仍返回 501，属预期，Task 4 完成。）

- [ ] **Step 14: Commit**

```bash
git add peri-tui/Cargo.toml peri-tui/src/lib.rs peri-tui/src/main.rs peri-tui/src/webui/
git commit -m "feat(webui): webui 骨架 + token 登录 + CLI 子命令（HTTP 层）"
```

---

### Task 2: 抽取 `build_acp_server_bundle`（run_tui 重构，行为不变）

**Files:**
- Modify: `peri-tui/src/acp_server/mod.rs`（新增 `AcpServerBundle` + `build_acp_server_bundle`）
- Modify: `peri-tui/src/main.rs:689-810`（Step 6-a 改用共享函数）
- Modify: `peri-tui/src/webui/server.rs`（`start_server` 接 bundle）

**Interfaces:**
- Consumes: `crate::app::App`（`App::new().await`）、`crate::app::agent::LlmProvider`、`app.services` 全部字段
- Produces:
  - `pub struct AcpServerBundle { pub config: AcpServerConfig }`（acp_server/mod.rs，Task 1 Step 9 已定义）
  - `pub async fn build_acp_server_bundle(app: &crate::app::App) -> anyhow::Result<Option<AcpServerBundle>>`（返回 `None` = 未配置 LLM provider，对齐 run_tui 的 `if let Some(provider)` 分支）

**Steps:**

- [ ] **Step 1: 阅读原始代码**

Read: `peri-tui/src/main.rs:689-810`（`// ── Step 6-a: Setup ACP Server + Client ──` 块）与 `peri-tui/src/acp_server/mod.rs:1-30`（现有 imports）。
该块完整逻辑：构造 provider（`LlmProvider::from_config(&cfg).or_else(from_env)`）→ 若 Some：收集 plugin_skill_roots/plugin_agent_dirs/plugin_lsp_servers/plugin_hooks → 组装 hook_groups → 建 tool_search_index/shared_tools → 建 SessionManager（含 `session_manager_peri_config_snapshot`）→ 组装 `AcpServerConfig`（含 langfuse_session）→ `mpsc_transport_pair` + spawn `run_acp_server` + `AcpTuiClient::new` + 其余 TUI 接线。

- [ ] **Step 2: 在 `peri-tui/src/acp_server/mod.rs` 新增构造函数**

`AcpServerBundle` 类型已在 Task 1 Step 9 定义，本步只新增 builder 函数：

```rust
/// 从 App 的 ServiceRegistry 装配 AcpServerConfig。
///
/// 从 run_tui 的 Step 6-a 抽取（main.rs:689-798），单点修改两条路径同步。
/// 返回 `None` = 未检测到可用的 LLM Provider（对齐原 `if let Some(provider)` 分支）。
pub async fn build_acp_server_bundle(app: &crate::app::App) -> anyhow::Result<Option<AcpServerBundle>> {
    let provider = {
        let cfg_guard = app.services.peri_config.read();
        crate::app::agent::LlmProvider::from_config(&cfg_guard)
    }
    .or_else(crate::app::agent::LlmProvider::from_env);

    let Some(provider) = provider else {
        return Ok(None);
    };

    // ── 以下逻辑原样迁移自 main.rs:698-798 ──
    let plugin_skill_roots = app
        .services
        .plugin_data
        .as_ref()
        .map(|pd| pd.all_skill_roots.clone())
        .unwrap_or_default();
    let plugin_agent_dirs = app
        .services
        .plugin_data
        .as_ref()
        .map(|pd| pd.all_agent_dirs.clone())
        .unwrap_or_default();
    let plugin_lsp_servers = app
        .services
        .plugin_data
        .as_ref()
        .map(|pd| pd.all_lsp_servers.clone())
        .unwrap_or_default();
    let plugin_hooks = app
        .services
        .plugin_data
        .as_ref()
        .map(|pd| pd.all_hooks.clone())
        .unwrap_or_default();

    let mut hook_groups: Vec<Vec<peri_middlewares::hooks::RegisteredHook>> = Vec::new();
    if !plugin_hooks.is_empty() {
        hook_groups.push(plugin_hooks);
    }
    let global_hooks = peri_middlewares::hooks::loader::load_global_settings_hooks();
    if !global_hooks.is_empty() {
        hook_groups.push(global_hooks);
    }
    let local_hooks =
        peri_middlewares::hooks::loader::load_settings_local_hooks(&app.services.cwd);
    if !local_hooks.is_empty() {
        hook_groups.push(local_hooks);
    }

    let flat_hooks: Vec<peri_middlewares::hooks::RegisteredHook> =
        hook_groups.iter().flatten().cloned().collect();

    let tool_search_index = Arc::new(peri_middlewares::tool_search::ToolSearchIndex::new());
    let shared_tools = Arc::new(parking_lot::RwLock::new(std::collections::HashMap::new()));

    let shared_peri_config = app.services.peri_config.clone();
    let session_manager_peri_config_snapshot =
        Arc::new(app.services.peri_config.read().clone());
    let session_manager = peri_acp::session::SessionManager::new(
        app.services.thread_store.clone(),
        provider.clone(),
        session_manager_peri_config_snapshot,
        app.services.permission_mode.clone(),
        None,
    );

    let langfuse_session = {
        if let Some(config) = peri_acp::langfuse::LangfuseConfig::from_env() {
            // 注意：日志文案与原 main.rs:788 保持一致（含 "(TUI mode)" 字样），
            // 避免破坏依赖该日志的测试/排查。webui 路径会打印相同文案，属预期。
            tracing::info!("Langfuse tracing enabled (TUI mode)");
            peri_acp::langfuse::LangfuseSession::new(config)
                .await
                .map(Arc::new)
                .unwrap_or_else(|e| {
                    tracing::warn!(error = %e, "Langfuse session init failed");
                    None
                })
        } else {
            None
        }
    };

    let config = AcpServerConfig {
        provider: Arc::new(parking_lot::RwLock::new(provider)),
        peri_config: shared_peri_config,
        permission_mode: app.services.permission_mode.clone(),
        cron_scheduler: Some(app.services.cron.scheduler.clone()),
        mcp_pool: app.services.mcp_pool.clone(),
        channel_state: app.services.channel_state.clone(),
        plugin_skill_roots,
        plugin_agent_dirs,
        plugin_hooks: flat_hooks,
        hook_groups,
        plugin_lsp_servers,
        tool_search_index: tool_search_index.clone(),
        shared_tools: shared_tools.clone(),
        thread_store: app.services.thread_store.clone(),
        langfuse_session,
        config_path: app
            .services
            .config_path_override
            .clone()
            .unwrap_or_else(|| {
                dirs_next::home_dir()
                    .unwrap_or_else(|| std::path::PathBuf::from("."))
                    .join(".peri")
                    .join("settings.json")
            }),
        session_manager,
    };

    Ok(Some(AcpServerBundle { config }))
}
```

注意：
- 原代码中 `langfuse_session` 的构造在 main.rs:786-791（含 `tracing::info!("Langfuse tracing enabled (TUI mode)")` 字样）——**逐字核对原文**，log 文案保持原样（TUI 模式字样保留，避免破坏依赖该日志的测试/排查）
- 原代码 `config_path: app.services.config_path_override` 在 run_tui 中的实际取值**必须逐字核对**（main.rs:792-796 区域），迁移到函数内时保持一致
- 若 run_tui 在原块之外仍使用局部变量 `session_manager` 或 `provider`，保留局部变量并从 `bundle.config.session_manager` / `bundle.config.provider` 读取

- [ ] **Step 3: 重构 `peri-tui/src/main.rs` Step 6-a**

把 `main.rs:689-810` 块中"构造 provider + 收集插件 + 组装 config + mpsc_pair + client"部分替换为：

```rust
    // ── Step 6-a: Setup ACP Server + Client ──────────────────────────────
    {
        let Some(bundle) = build_acp_server_bundle(&app)? else {
            // provider 未配置：acp_client 保持 None，TUI 继续渲染
            // （对齐原 `if let Some(provider)` 的跳过语义，main.rs:811）
        };
        let AcpServerBundle { config } = bundle;

        let (client_transport, server_transport) = mpsc_transport_pair();
        tokio::spawn(async move {
            run_acp_server(Arc::new(server_transport), config).await;
        });

        let (acp_client, notification_rx) = AcpTuiClient::new(client_transport);
        app.session_mgr.current_mut().agent.acp_notification_rx = Some(notification_rx);
        app.acp_client = Some(acp_client);
    }
```

注意：原代码中 `if let Some(provider)` 的 else 是**空跳过**（不 return、不中断），重构后 `else` 分支同样留空。

`build_acp_server_bundle` 需要 `use` 引入：`use peri_tui::acp_server::{build_acp_server_bundle, AcpServerBundle};`（main.rs 顶部已 `use peri_tui::acp_server::{run_acp_server, AcpServerConfig};`，替换/追加）

- [ ] **Step 4: 回归验证**

Run: `cargo build -p peri-tui` 与 `cargo test -p peri-tui --lib`
Expected: 编译通过；`acp_server` 相关测试（requests_test 等）全部 PASS——证明重构行为不变。

- [ ] **Step 5: 接 webui start_server**

修改 `peri-tui/src/webui/server.rs` 的 `start_server`：

```rust
pub async fn start_server(config: WebUiConfig) -> anyhow::Result<()> {
    let app = crate::app::App::new().await;
    // 权限模式：对齐 run_tui main.rs:570-603（--approve 已在 CLI 层设置 YOLO_MODE=false）
    {
        use peri_middlewares::prelude::PermissionMode;
        let initial_mode = if std::env::var("YOLO_MODE")
            .map(|v| !v.eq_ignore_ascii_case("false") && v != "0")
            .unwrap_or(true)
        {
            PermissionMode::Bypass
        } else {
            PermissionMode::Default
        };
        app.services.permission_mode.store(initial_mode);
    }
    // 加载插件数据（对齐 run_tui main.rs:647-655）
    let claude_dir = dirs_next::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join(".claude");
    app.services.plugin_data =
        Some(peri_middlewares::plugin::load_enabled_plugins_aggregated(&claude_dir));

    let Some(bundle) = crate::acp_server::build_acp_server_bundle(&app)? else {
        anyhow::bail!(
            "未检测到可用的 LLM Provider，请先配置 API Key（~/.peri/settings.json 或环境变量）"
        );
    };

    let info = serve(config, Some(bundle)).await?;
    let lan = detect_lan_ip().unwrap_or_else(|| "0.0.0.0".to_string());
    tracing::info!("Web UI: http://{lan}:{}/", info.port);
    tracing::info!("token: {}", info.token);
    open_browser(&format!("http://{lan}:{}/", info.port));
    shutdown_signal().await;
    Ok(())
}
```

注意 `app` 需要在 `serve` 之后保持存活（`App::new()` 持有的服务句柄在 bundle 中共享为 Arc，serve 后台任务持有 state；`app` 本身可在函数末尾 drop——但**若 `app` 的 Drop 会关闭共享资源**（如 thread_store/服务句柄），需 `std::mem::forget(app)` 或用 `Box::leak`。验证方式见 Step 6 手动测试）。

- [ ] **Step 6: 手动验证 webui 可启动**

Run: `cargo run -p peri-tui -- webui`
Expected: 正常打印 URL/token 且进程不崩溃、不 panic。`/ws` 仍 501（Task 4 完成）。

- [ ] **Step 7: Commit**

```bash
git add peri-tui/src/acp_server/mod.rs peri-tui/src/main.rs peri-tui/src/webui/server.rs
git commit -m "refactor(acp): 抽取 build_acp_server_bundle 供 run_tui/webui 共用"
```

---

### Task 3: `WsTransport`（AcpTransport 的 WebSocket 实现，TDD）

**Files:**
- Create: `peri-tui/src/webui/ws_transport.rs`
- Create: `peri-tui/src/webui/ws_transport_test.rs`

**Interfaces:**
- Consumes: `peri_acp::transport::AcpTransport`、`peri_acp::transport::types::{AcpError, IncomingMessage, RequestId}`、`axum::extract::ws::{Message, WebSocket}`（`WebSocket::split()` 返回 `SplitSink`/`SplitStream`）
- Produces: `pub fn WsTransport::new(sink: SplitSink<WebSocket, Message>, stream: SplitStream<WebSocket>) -> WsTransport`（内部 spawn reader task）
- 语义与 `MpscServerTransport`（`peri-acp/src/transport/mpsc.rs:165-247`）完全对称，wire 格式为 JSON-RPC 2.0

**Wire 格式（JSON-RPC 2.0，浏览器 ⇄ server）：**
- server → client request: `{"jsonrpc":"2.0","id":<num>,"method":<str>,"params":{...}}`
- server → client notification: `{"jsonrpc":"2.0","method":<str>,"params":{...}}`
- client → server request: 同上（id 可为 num 或 string）
- client → server response: `{"jsonrpc":"2.0","id":<num>,"result":{...}}` 或 `{"jsonrpc":"2.0","id":<num>,"error":{code,message}}`

**Steps:**

- [ ] **Step 1: 写失败测试 `peri-tui/src/webui/ws_transport_test.rs`**

```rust
//! WsTransport 端到端测试：真实 axum WS + tokio-tungstenite 客户端。

use std::sync::Arc;

use axum::{
    extract::ws::{Message, WebSocket, WebSocketUpgrade},
    routing::get,
    Router,
};
use futures_util::{SinkExt, StreamExt};
use peri_acp::transport::{
    types::{AcpError, IncomingMessage, RequestId},
    AcpTransport,
};
use serde_json::{json, Value};

use super::ws_transport::WsTransport;

/// 模拟 run_acp_server 对 transport 的用法：echo request / ping-pong。
async fn mini_server_loop(transport: &Arc<WsTransport>) {
    loop {
        match transport.recv().await {
            Some(IncomingMessage::Request { id, method, params }) if method == "echo" => {
                let _ = transport.send_response(id, Ok(params)).await;
            }
            Some(IncomingMessage::Notification { method: "ping", .. }) => {
                // send_request 需要客户端响应 → 验证 pending map
                let r = transport.send_request("pong", json!({})).await;
                if r.is_ok() {
                    let _ = transport.send_notification("pong_ok", json!({})).await;
                }
            }
            Some(IncomingMessage::Response { id, result }) => {
                // 未匹配的 response 也回显（验证转发路径）
                let _ = transport.send_response(id, result).await;
            }
            _ => break,
        }
    }
}

/// 起真实 axum server（/ws 构造 WsTransport 并跑 mini_server_loop），返回地址。
async fn make_server() -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/ws",
        get(|ws: WebSocketUpgrade| async move {
            ws.on_upgrade(|socket: WebSocket| async move {
                let (sink, stream) = socket.split();
                let transport = Arc::new(WsTransport::new(sink, stream));
                mini_server_loop(&transport).await;
            })
        }),
    );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

#[tokio::test]
async fn test_ws_transport_request_response_往返() {
    let addr = make_server().await;
    // 客户端：tokio-tungstenite
    let (mut ws, _) = tokio_tungstenite::connect_async(&format!("ws://{addr}/ws"))
        .await
        .unwrap();

    // 1) request/response
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        json!({"jsonrpc":"2.0","id":1,"method":"echo","params":{"a":1}}).to_string().into(),
    ))
    .await
    .unwrap();
    let msg = ws.next().await.unwrap().unwrap();
    let v: Value = serde_json::from_str(&text_of(msg).unwrap()).unwrap();
    assert_eq!(v["id"], 1);
    assert_eq!(v["result"], json!({"a":1}));

    // 2) notification → server send_request → client 收到 Request 并响应
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        json!({"jsonrpc":"2.0","method":"ping"}).to_string().into(),
    ))
    .await
    .unwrap();
    // 客户端应收到 server 发来的 pong Request
    let msg = ws.next().await.unwrap().unwrap();
    let v: Value = serde_json::from_str(&text_of(msg).unwrap()).unwrap();
    assert_eq!(v["method"], "pong");
    let req_id = v["id"].clone();
    // 响应它
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        json!({"jsonrpc":"2.0","id":req_id,"result":{}}).to_string().into(),
    ))
    .await
    .unwrap();
    // server send_request 成功后回发 pong_ok notification
    let msg = ws.next().await.unwrap().unwrap();
    let v: Value = serde_json::from_str(&text_of(msg).unwrap()).unwrap();
    assert_eq!(v["method"], "pong_ok");

    ws.close(None).await.unwrap();
}

#[tokio::test]
async fn test_ws_transport_非法json帧不panic() {
    let addr = make_server().await;
    let (mut ws, _) = tokio_tungstenite::connect_async(&format!("ws://{addr}/ws"))
        .await
        .unwrap();
    // 非法 JSON 帧 → server 丢弃并继续；随后正常 request 仍可往返
    ws.send(tokio_tungstenite::tungstenite::Message::Text("not-json".into()))
        .await
        .unwrap();
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        json!({"jsonrpc":"2.0","id":2,"method":"echo","params":{"ok":true}}).to_string().into(),
    ))
    .await
    .unwrap();
    let msg = ws.next().await.unwrap().unwrap();
    let v: Value = serde_json::from_str(&text_of(msg).unwrap()).unwrap();
    assert_eq!(v["id"], 2);
    assert_eq!(v["result"], json!({"ok":true}));
    ws.close(None).await.unwrap();
}

/// 提取文本帧内容（tungstenite Message 的 Display 行为随版本变化，显式 match 最稳）。
fn text_of(msg: tokio_tungstenite::tungstenite::Message) -> Option<String> {
    match msg {
        tokio_tungstenite::tungstenite::Message::Text(t) => Some(t.to_string()),
        _ => None,
    }
}
```

测试注意：
- `tokio_tungstenite` 已在 `peri-tui/Cargo.toml` [dependencies]（第 51 行，workspace feature 含 rustls）——直接可用
- `futures_util` 已在依赖（第 56 行）——`SinkExt`/`StreamExt` 可用（测试顶部需要 `use futures_util::{SinkExt, StreamExt};`）
- `make_server` 是测试文件内局部 helper（不跨文件共享）
- tungstenite `Message` 的 `Display` 行为随版本变化，统一用 `text_of()` 显式 match 提取文本

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test -p peri-tui test_ws_transport --lib`
Expected: FAIL——`WsTransport` 未定义（compile error），测试自然失败。

- [ ] **Step 3: 实现 `peri-tui/src/webui/ws_transport.rs`**

```rust
//! ACP WebSocket transport（server 侧）：浏览器是 ACP client。
//!
//! 与 `MpscServerTransport`（peri-acp/src/transport/mpsc.rs）结构对称：
//! - reader task 解析 JSON-RPC 帧 → request/notification 送入 recv() channel，
//!   客户端 response 路由回 pending map（server 发起请求的 oneshot）
//! - send_* 序列化 JSON-RPC 写入 WS sink

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicI64, Ordering},
        Arc,
    },
};

use async_trait::async_trait;
use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use peri_acp::transport::{
    types::{AcpError, IncomingMessage, RequestId},
    AcpTransport,
};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, Mutex};

type PendingMap = Arc<Mutex<HashMap<i64, oneshot::Sender<Result<Value, AcpError>>>>>;

/// ACP server 侧的 WebSocket transport。
pub struct WsTransport {
    sink: Mutex<futures_util::stream::SplitSink<WebSocket, Message>>,
    incoming_rx: Mutex<mpsc::UnboundedReceiver<IncomingMessage>>,
    pending: PendingMap,
    next_id: Arc<AtomicI64>,
}

impl WsTransport {
    /// 包装已 split 的 WebSocket。内部 spawn reader task。
    pub fn new(
        sink: futures_util::stream::SplitSink<WebSocket, Message>,
        mut stream: futures_util::stream::SplitStream<WebSocket>,
    ) -> Self {
        let (incoming_tx, incoming_rx) = mpsc::unbounded_channel();
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let pending_clone = pending.clone();

        tokio::spawn(async move {
            while let Some(Ok(frame)) = stream.next().await {
                let text = match frame {
                    Message::Text(t) => t.to_string(),
                    Message::Binary(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                    Message::Close(_) | Message::Ping(_) | Message::Pong(_) => continue,
                };
                let Ok(v) = serde_json::from_str::<Value>(&text) else {
                    tracing::warn!("WsTransport: 非法 JSON 帧，丢弃");
                    continue;
                };
                let id = v.get("id").cloned();
                let method = v.get("method").and_then(|m| m.as_str()).map(str::to_string);
                match (id, method) {
                    // response（客户端应答 server 发起的 request）
                    (Some(id), None) => {
                        let id_num = id.as_i64();
                        let result = if let Some(e) = v.get("error") {
                            Err(AcpError {
                                code: e.get("code").and_then(|c| c.as_i64()).unwrap_or(-32000),
                                message: e
                                    .get("message")
                                    .and_then(|m| m.as_str())
                                    .unwrap_or("unknown error")
                                    .to_string(),
                                data: e.get("data").cloned(),
                            })
                        } else {
                            Ok(v.get("result").cloned().unwrap_or(Value::Null))
                        };
                        let mut consumed = false;
                        if let Some(id_num) = id_num {
                            if let Some(tx) = pending_clone.lock().await.remove(&id_num) {
                                let _ = tx.send(result);
                                consumed = true;
                            }
                        }
                        if !consumed {
                            let _ = incoming_tx.send(IncomingMessage::Response { id, result });
                        }
                    }
                    // request（客户端发起，等待 server 响应）
                    (Some(id), Some(method)) => {
                        let _ = incoming_tx.send(IncomingMessage::Request {
                            id,
                            method,
                            params: v.get("params").cloned().unwrap_or(Value::Null),
                        });
                    }
                    // notification
                    (None, Some(method)) => {
                        let _ = incoming_tx.send(IncomingMessage::Notification {
                            method,
                            params: v.get("params").cloned().unwrap_or(Value::Null),
                        });
                    }
                    (None, None) => {
                        tracing::warn!("WsTransport: 无法分类的 JSON-RPC 帧");
                    }
                }
            }
        });

        Self {
            sink: Mutex::new(sink),
            incoming_rx: Mutex::new(incoming_rx),
            pending,
            next_id: Arc::new(AtomicI64::new(1)),
        }
    }

    async fn send_text(&self, v: Value) -> Result<(), AcpError> {
        let text = serde_json::to_string(&v).map_err(|e| AcpError::new(-32603, e.to_string()))?;
        self.sink
            .lock()
            .await
            .send(Message::Text(text.into()))
            .await
            .map_err(|_| AcpError::new(-32603, "Transport closed"))
    }
}

#[async_trait]
impl AcpTransport for WsTransport {
    async fn send_request(&self, method: &str, params: Value) -> Result<Value, AcpError> {
        let id_num = self.next_id.fetch_add(1, Ordering::Relaxed);
        let id = RequestId::Number(id_num);
        let (response_tx, response_rx) = oneshot::channel();
        self.pending.lock().await.insert(id_num, response_tx);
        self.send_text(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id_num,
            "method": method,
            "params": params,
        }))
        .await?;
        response_rx
            .await
            .map_err(|_| AcpError::new(-32603, "Request cancelled"))
    }

    async fn send_notification(&self, method: &str, params: Value) -> Result<(), AcpError> {
        self.send_text(serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
        .await
    }

    async fn recv(&self) -> Option<IncomingMessage> {
        self.incoming_rx.lock().await.recv().await
    }

    async fn send_response(
        &self,
        id: RequestId,
        result: Result<Value, AcpError>,
    ) -> Result<(), AcpError> {
        let payload = match result {
            Ok(result) => serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(e) => serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": e.code, "message": e.message, "data": e.data },
            }),
        };
        self.send_text(payload).await
    }
}
```

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test -p peri-tui test_ws_transport --lib`
Expected: 两个测试 PASS。

- [ ] **Step 5: Commit**

```bash
git add peri-tui/src/webui/ws_transport.rs peri-tui/src/webui/ws_transport_test.rs
git commit -m "feat(webui): WsTransport — ACP WebSocket 传输实现"
```

---

### Task 4: `/ws` 接线 run_acp_server + 单客户端 + e2e 基础测试

**Files:**
- Modify: `peri-tui/Cargo.toml`（dev-dependencies 加 reqwest）
- Modify: `peri-tui/src/webui/server.rs`（`ws_handler` + `handle_socket`）
- Create: `peri-tui/tests/webui_e2e_test.rs`

**Interfaces:**
- Consumes: `WsTransport::new`（Task 3）、`run_acp_server`（`peri_tui::acp_server::run_acp_server`）、`AcpServerBundle`、`LlmProvider::from_config`（`peri_tui::app::agent::LlmProvider`）、`PeriConfig`/`ProviderConfig`/`ProviderModels`（`peri_acp::provider::config`）
- Produces:
  - `server::ws_handler` 完整实现（cookie 校验 → take bundle → upgrade → `handle_socket`）
  - `async fn server::handle_socket(socket: WebSocket, state: Arc<AppState>, config: AcpServerConfig)`（连接关闭后 restore bundle）

**Steps:**

- [ ] **Step 0: 添加 dev-dependency**

在 `peri-tui/Cargo.toml` 的 `[dev-dependencies]` 中（`tempfile.workspace = true` 后）新增：

```toml
reqwest = { workspace = true }
```

（workspace 根 Cargo.toml:45 已有 `reqwest` 声明，直接引用。）

- [ ] **Step 1: 完成 `server.rs` 的 `/ws` 接线**

替换 `ws_handler` 占位实现（Task 1 Step 9 中的 501 版本）：

```rust
/// GET /ws → cookie 校验 → 单客户端 take bundle → 升级为 WsTransport + run_acp_server。
pub async fn ws_handler(
    headers: axum::http::HeaderMap,
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
) -> Response {
    if !cookie_valid(&headers, &state) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    // 单客户端：take 成功才允许连接；失败（已被占用或 bundle 为 None）→ 409
    let Some(bundle) = state.bundle.lock().await.take() else {
        return StatusCode::CONFLICT.into_response();
    };
    let config = bundle.config;
    ws.on_upgrade(move |socket| handle_socket(socket, state, config))
}

/// WS 连接生命周期：WsTransport + run_acp_server；连接关闭后 restore bundle。
async fn handle_socket(
    socket: axum::extract::ws::WebSocket,
    state: Arc<AppState>,
    config: AcpServerConfig,
) {
    let (sink, stream) = socket.split();
    let transport = WsTransport::new(sink, stream);
    run_acp_server(Arc::new(transport), config).await;
    // 释放单客户端占位，允许刷新后重连
    *state.bundle.lock().await = Some(config);
}
```

需要的 import 追加：`axum::extract::ws::WebSocket`、`crate::acp_server::AcpServerConfig`、`crate::webui::ws_transport::WsTransport`、`futures_util::StreamExt`（split 需要）。

- [ ] **Step 2: 写 e2e 测试 `peri-tui/tests/webui_e2e_test.rs`**

```rust
//! webui 端到端测试：真实 axum server + tokio-tungstenite 客户端。
//!
//! 覆盖：token 登录、cookie 门禁、单客户端、WsTransport ↔ run_acp_server 往返
//! （session/new / session/prompt 错误路径）。LLM provider 指向本地拒绝端口，
//! 完全离线确定性。

use std::{collections::HashMap, sync::Arc};

use futures_util::StreamExt;
use peri_acp::{
    provider::config::{PeriConfig, ProviderConfig, ProviderModels},
    session::SessionManager,
};
use peri_agent::thread::{FilesystemThreadStore, ThreadStore};
use peri_middlewares::hitl::shared_mode::{PermissionMode, SharedPermissionMode};
use peri_tui::{
    acp_server::{AcpServerBundle, AcpServerConfig},
    app::agent::LlmProvider,
    webui::{serve, WebUiConfig},
};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::{http, Message};

/// 构造测试用 provider（base_url 指向本地拒绝端口，避免联网）。
fn make_provider_config() -> ProviderConfig {
    ProviderConfig {
        id: "test".to_string(),
        provider_type: "openai".to_string(),
        api_key: "sk-test".to_string(),
        base_url: "http://127.0.0.1:1".to_string(),
        models: ProviderModels {
            sonnet: "gpt-4o".to_string(),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn make_test_bundle(tmp: &tempfile::TempDir) -> AcpServerBundle {
    let mut peri_config = PeriConfig::default();
    peri_config.config.active_provider_id = "test".to_string();
    peri_config.config.active_alias = "sonnet".to_string();
    peri_config.config.providers = vec![make_provider_config()];

    let provider = LlmProvider::from_config(&peri_config).expect("provider 应从配置构造");
    let thread_store: Arc<dyn ThreadStore> = Arc::new(
        FilesystemThreadStore::new(tmp.path().join("threads")),
    );
    let session_manager = SessionManager::new(
        thread_store.clone(),
        provider.clone(),
        Arc::new(peri_config.clone()),
        SharedPermissionMode::new(PermissionMode::Bypass),
        None,
    );
    let config = AcpServerConfig {
        provider: Arc::new(parking_lot::RwLock::new(provider)),
        peri_config: Arc::new(parking_lot::RwLock::new(peri_config)),
        permission_mode: SharedPermissionMode::new(PermissionMode::Bypass),
        cron_scheduler: None,
        mcp_pool: None,
        channel_state: None,
        plugin_skill_roots: Vec::new(),
        plugin_agent_dirs: Vec::new(),
        plugin_hooks: Vec::new(),
        hook_groups: Vec::new(),
        plugin_lsp_servers: Vec::new(),
        tool_search_index: Arc::new(peri_middlewares::tool_search::ToolSearchIndex::new()),
        shared_tools: Arc::new(parking_lot::RwLock::new(HashMap::new())),
        thread_store,
        langfuse_session: None,
        config_path: tmp.path().join("test_settings.json"),
        session_manager,
    };
    AcpServerBundle { config }
}

/// 起真实 server（固定 token），返回 (addr, token)。
async fn spawn_server(tmp: &tempfile::TempDir) -> (std::net::SocketAddr, String) {
    let bundle = make_test_bundle(tmp);
    let info = serve(
        WebUiConfig {
            port: 0,
            token: Some("test-token-0123456789abcdef".to_string()),
        },
        Some(bundle),
    )
    .await
    .unwrap();
    let addr = format!("127.0.0.1:{}", info.port).parse().unwrap();
    (addr, info.token)
}

#[tokio::test]
async fn test_login_错误token返回401() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (addr, _) = spawn_server(&tmp).await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{addr}/api/login"))
        .json(&json!({"token": "wrong-token"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

#[tokio::test]
async fn test_login_正确token返回cookie() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (addr, token) = spawn_server(&tmp).await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{addr}/api/login"))
        .json(&json!({"token": token}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let cookie = resp.headers().get("set-cookie").unwrap().to_str().unwrap();
    assert!(cookie.starts_with("peri_web_sid="), "应设置 session cookie");
}

#[tokio::test]
async fn test_ws_无cookie被拒绝() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (addr, _) = spawn_server(&tmp).await;
    // 无 cookie 连接应被拒绝（HTTP 401，WebSocket upgrade 失败）
    let err = tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await;
    assert!(err.is_err(), "无 cookie 的 WS 连接应失败");
}

#[tokio::test]
async fn test_ws_session_new_往返() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (addr, token) = spawn_server(&tmp).await;

    // 登录拿 cookie
    let login_resp = reqwest::Client::new()
        .post(format!("http://{addr}/api/login"))
        .json(&json!({"token": token}))
        .send()
        .await
        .unwrap();
    let cookie = login_resp
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();

    // 带 cookie 连 WS
    let url = format!("ws://{addr}/ws");
    let request = http::Request::builder()
        .uri(url)
        .header("cookie", &cookie)
        .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("sec-websocket-version", "13")
        .body(())
        .unwrap();
    let (mut ws, _) = tokio_tungstenite::connect_async(request).await.unwrap();

    // session/new
    ws.send(Message::Text(
        json!({"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":null,"model":null}})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let msg = ws.next().await.unwrap().unwrap();
    let v: Value = serde_json::from_str(&text_of(msg).unwrap()).unwrap();
    assert_eq!(v["id"], 1);
    assert!(
        v["result"]["sessionId"].as_str().is_some(),
        "session/new 应返回 sessionId，实际: {v}"
    );

    // session/prompt（无真实 LLM → 应返回 error response，证明全链路往返）
    ws.send(Message::Text(
        json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{
            "sessionId": v["result"]["sessionId"],
            "message": {"role":"user","content":"hi"}
        }})
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    // prompt 执行失败路径也会返回 JSON-RPC 响应（error 或 result），带超时防挂死
    let resp = tokio::time::timeout(std::time::Duration::from_secs(20), ws.next())
        .await
        .expect("session/prompt 应在超时前返回响应")
        .unwrap()
        .unwrap();
    let v2: Value = serde_json::from_str(&text_of(resp).unwrap()).unwrap();
    assert_eq!(v2["id"], 2, "prompt 响应应匹配请求 id");
    assert!(
        v2.get("result").is_some() || v2.get("error").is_some(),
        "prompt 应返回 result 或 error，实际: {v2}"
    );

    ws.close(None).await.unwrap();
}

#[tokio::test]
async fn test_ws_单客户端第二个连接被拒绝() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (addr, token) = spawn_server(&tmp).await;
    let cookie = login_and_get_cookie(addr, &token).await;

    // 第一个连接成功
    let (mut ws1, _) = connect_ws(addr, &cookie).await.unwrap();
    // 第二个连接被 409 拒绝
    let err = connect_ws(addr, &cookie).await;
    assert!(err.is_err(), "第二个 WS 连接应被拒绝");

    // 关闭第一个连接后，第三个连接应成功（占位释放）
    ws1.close(None).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let (mut ws3, _) = connect_ws(addr, &cookie).await.unwrap();
    ws3.close(None).await.unwrap();
}

// ── helpers ──

async fn login_and_get_cookie(addr: std::net::SocketAddr, token: &str) -> String {
    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/api/login"))
        .json(&json!({"token": token}))
        .send()
        .await
        .unwrap();
    resp.headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

async fn connect_ws(
    addr: std::net::SocketAddr,
    cookie: &str,
) -> Result<tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>, tokio_tungstenite::tungstenite::Error> {
    let url = format!("ws://{addr}/ws");
    let request = http::Request::builder()
        .uri(url)
        .header("cookie", cookie)
        .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("sec-websocket-version", "13")
        .body(())
        .unwrap();
    tokio_tungstenite::connect_async(request).await.map(|(ws, _)| ws)
}

/// 提取文本帧内容（tungstenite Message 的 Display 行为随版本变化，显式 match 最稳）。
fn text_of(msg: tokio_tungstenite::tungstenite::Message) -> Option<String> {
    match msg {
        Message::Text(t) => Some(t.to_string()),
        _ => None,
    }
}
```

注意：
- e2e 测试在 `peri-tui/tests/` 目录，只依赖 lib target 的 pub API（`peri_tui::webui`、`peri_tui::acp_server`、`peri_tui::app::agent`）
- `reqwest` 已在 Task 4 Step 0 加入 `[dev-dependencies]`（workspace 引用），测试内直接使用
- `http` 来自 `tokio_tungstenite::tungstenite::http`（tungstenite 自带 http crate）
- Cookie 管理：测试手写 `set-cookie` 头解析（如上），不依赖 reqwest cookie store

- [ ] **Step 3: 运行 e2e 测试**

Run: `cargo test -p peri-tui --test webui_e2e_test`
Expected: 5 个测试全部 PASS（登录 401/200、WS 无 cookie 拒绝、session/new+prompt 往返、单客户端）。若 `session/prompt` 因网络行为超时（20s 内无响应），检查 provider 是否真的指向 `127.0.0.1:1`（base_url 是否被 LlmProvider 正确消费；若被忽略改用 `OPENAI_API_BASE` env 注入——测试内 `std::env::set_var` + 测试后恢复，或用 serial_test 串行）。

- [ ] **Step 4: 手动验证完整链路**

Run: `cargo run -p peri-tui -- webui`（有真实 API key 时）
Expected: 浏览器登录后，发送一条消息，agent 正常流式回复（此时前端仍是占位页，看不到渲染——用浏览器 DevTools Network 面板确认 WS 有 `session/new`/`session/prompt` 请求与 `peri/agent_event` 通知到达即可）。

- [ ] **Step 5: Commit**

```bash
git add peri-tui/src/webui/server.rs peri-tui/tests/webui_e2e_test.rs
git commit -m "feat(webui): /ws 接线 run_acp_server + 单客户端占用 + e2e 测试"
```

---

### Task 5: 前端 JS 第一部分——登录交互 + WS RPC 客户端 + 会话生命周期 + 流式文本渲染

**Files:**
- Rewrite: `peri-tui/src/webui/index.html`（完整版：结构 + CSS + 全部 JS 骨架，本 Task 实现到"流式文本渲染"，工具卡片等留空位）

**Interfaces:**
- Consumes: Task 1 的 wire 格式（见下）
- Produces: 完整 `index.html`（Task 6/7 在其基础上追加 JS 函数与 DOM 结构）

**Wire 格式（本 Task 用到，全部与 Rust 侧实测一致）：**
- `POST /api/login` body `{"token": "..."}` → 200 + `Set-Cookie: peri_web_sid=<sid>`；401 = 失败
- `GET /api/me` → 200（已登录）/ 401
- WS 请求 `session/new`：params `{"cwd": null, "model": null}` → result `{"sessionId": "..."}`
- WS 请求 `session/prompt`：params `{"sessionId": sid, "message": {"role": "user", "content": "<纯文本>"}}` → result/error（prompt 完成时返回）
- WS 通知 `session/cancel`：params `{"sessionId": sid}`（fire-and-forget）
- 通知 `peri/agent_event`：params `{"sessionId": ..., "event_json": "<AgentEvent JSON 字符串>"}`（旧字段 `event` 为对象，向后兼容；JS 优先用 `event`，否则 `JSON.parse(event_json)`）
- AgentEvent 序列化：`{"type":"<snake_case>","value":<payload>}`（`#[serde(tag="type", content="value")]`）。本 Task 用到：`text_chunk`（value: `{message_id, chunk, source_agent_id}`）、`state_snapshot`（value: 消息数组）
- 通知 `peri/agent_event_done`：params `{"sessionId": ...}`（prompt 结束）
- 通知 `session/update`：params `{"sessionId": ..., ...}`（本 Task 忽略内容，仅占位 handler）

**Steps:**

- [ ] **Step 1: 重写 `peri-tui/src/webui/index.html`（完整结构 + JS 核心）**

先写 HTML/CSS 结构 + JS 骨架（下方完整代码）。

```html
<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover">
<title>Peri Web UI</title>
<style>
  /* ── 主题变量 ── */
  :root {
    color-scheme: light dark;
    --bg: #f6f7f9; --card: #ffffff; --text: #1a1a1a; --muted: #6b7280;
    --border: #e5e7eb; --accent: #2563eb; --error: #dc2626;
    --user-bubble: #2563eb; --user-text: #ffffff; --assistant-bubble: #ffffff;
  }
  @media (prefers-color-scheme: dark) {
    :root {
      --bg: #111827; --card: #1f2937; --text: #f3f4f6; --muted: #9ca3af;
      --border: #374151; --assistant-bubble: #1f2937;
    }
  }
  * { box-sizing: border-box; }
  body { margin: 0; font-family: system-ui, -apple-system, sans-serif; background: var(--bg); color: var(--text); height: 100dvh; display: flex; flex-direction: column; }
  .hidden { display: none !important; }

  /* ── 登录页 ── */
  #login-view { flex: 1; display: flex; align-items: center; justify-content: center; padding: 16px; }
  .login-card { width: 100%; max-width: 380px; background: var(--card); border: 1px solid var(--border); border-radius: 16px; padding: 24px; }
  .login-card h1 { margin: 0 0 8px; font-size: 22px; }
  .login-card p { margin: 0 0 16px; color: var(--muted); font-size: 14px; }
  .login-card input, .login-card button { width: 100%; font-size: 16px; padding: 12px; border-radius: 10px; border: 1px solid var(--border); background: var(--card); color: var(--text); min-height: 44px; }
  .login-card button { margin-top: 12px; background: var(--accent); color: #fff; border: none; }
  .login-card .error { color: var(--error); margin-top: 10px; font-size: 14px; min-height: 18px; }

  /* ── 聊天页 ── */
  #chat-view { flex: 1; display: flex; flex-direction: column; height: 100%; }
  header { display: flex; align-items: center; justify-content: space-between; padding: 8px 12px; border-bottom: 1px solid var(--border); background: var(--card); flex-shrink: 0; }
  header .title { font-weight: 600; font-size: 15px; }
  header .status { font-size: 12px; color: var(--muted); }
  #stop-btn { display: none; background: var(--error); color: #fff; border: none; border-radius: 8px; padding: 6px 12px; font-size: 13px; min-height: 32px; }
  #messages { flex: 1; overflow-y: auto; padding: 12px; display: flex; flex-direction: column; gap: 12px; }
  .msg { max-width: 92%; border-radius: 12px; padding: 10px 14px; font-size: 15px; line-height: 1.55; white-space: pre-wrap; word-break: break-word; }
  .msg.user { align-self: flex-end; background: var(--user-bubble); color: var(--user-text); }
  .msg.assistant { align-self: flex-start; background: var(--assistant-bubble); border: 1px solid var(--border); white-space: normal; }
  .msg.error { align-self: flex-start; background: rgba(220,38,38,.1); border: 1px solid var(--error); color: var(--error); }
  .msg .md p { margin: 0 0 8px; } .msg .md p:last-child { margin-bottom: 0; }
  .msg .md pre { background: rgba(0,0,0,.06); border: 1px solid var(--border); border-radius: 8px; padding: 10px; overflow-x: auto; font-size: 13px; }
  @media (prefers-color-scheme: dark) { .msg .md pre { background: rgba(0,0,0,.35); } }
  .msg .md code { font-family: ui-monospace, SFMono-Regular, Menlo, monospace; }
  .msg .md :not(pre) > code { background: rgba(0,0,0,.06); border-radius: 4px; padding: 1px 4px; font-size: 13px; }
  .msg .md h1, .msg .md h2, .msg .md h3 { font-size: 16px; margin: 10px 0 6px; }
  .msg .md ul, .msg .md ol { margin: 4px 0; padding-left: 20px; }
  .msg .md blockquote { margin: 6px 0; padding-left: 10px; border-left: 3px solid var(--border); color: var(--muted); }
  .msg .md a { color: var(--accent); }
  .tool-card { border: 1px solid var(--border); border-radius: 10px; overflow: hidden; background: var(--card); align-self: flex-start; max-width: 92%; }
  .tool-card summary { padding: 8px 12px; cursor: pointer; font-size: 13px; color: var(--muted); }
  .tool-card .tool-body { padding: 8px 12px; border-top: 1px solid var(--border); font-size: 13px; white-space: pre-wrap; word-break: break-word; color: var(--muted); max-height: 240px; overflow-y: auto; }
  .tool-card.running { border-color: var(--accent); }
  .tool-card.error { border-color: var(--error); }
  .thinking { align-self: flex-start; max-width: 92%; font-size: 13px; color: var(--muted); }
  .thinking summary { cursor: pointer; opacity: .8; }
  .thinking .thinking-body { border-left: 2px solid var(--border); padding-left: 10px; margin-top: 6px; white-space: pre-wrap; word-break: break-word; }
  .subagent { border: 1px dashed var(--border); border-radius: 10px; padding: 8px 12px; font-size: 13px; color: var(--muted); align-self: flex-start; max-width: 92%; }
  .compact-bar { background: rgba(37,99,235,.08); border: 1px solid var(--accent); color: var(--accent); border-radius: 8px; padding: 6px 10px; font-size: 12px; align-self: center; }
  footer { display: flex; gap: 8px; padding: 8px 12px calc(8px + env(safe-area-inset-bottom)); border-top: 1px solid var(--border); background: var(--card); flex-shrink: 0; align-items: flex-end; }
  #input { flex: 1; font-size: 16px; padding: 10px 12px; border-radius: 10px; border: 1px solid var(--border); background: var(--card); color: var(--text); resize: none; min-height: 44px; max-height: 140px; }
  #send-btn { background: var(--accent); color: #fff; border: none; border-radius: 10px; padding: 0 16px; font-size: 16px; min-height: 44px; }
  .modal-mask { position: fixed; inset: 0; background: rgba(0,0,0,.45); display: flex; align-items: center; justify-content: center; padding: 16px; z-index: 100; }
  .modal { background: var(--card); border-radius: 16px; padding: 20px; width: 100%; max-width: 420px; max-height: 80dvh; overflow-y: auto; border: 1px solid var(--border); }
  .modal h3 { margin: 0 0 12px; font-size: 17px; }
  .modal .modal-body { font-size: 14px; color: var(--muted); white-space: pre-wrap; word-break: break-word; margin-bottom: 16px; }
  .modal .options label { display: block; padding: 10px; border: 1px solid var(--border); border-radius: 10px; margin-bottom: 8px; font-size: 15px; }
  .modal .options input { margin-right: 8px; }
  .modal .actions { display: flex; gap: 8px; margin-top: 16px; }
  .modal button { flex: 1; padding: 12px; border-radius: 10px; border: none; font-size: 15px; min-height: 44px; }
  .modal .primary { background: var(--accent); color: #fff; }
  .modal .danger { background: var(--error); color: #fff; }
  .modal .secondary { background: transparent; border: 1px solid var(--border); color: var(--text); }
</style>
</head>
<body>
<!-- 登录页 -->
<div id="login-view">
  <div class="login-card">
    <h1>Peri Web UI</h1>
    <p>请输入终端中显示的启动 token。</p>
    <input id="token-input" type="text" inputmode="verbatim" autocomplete="off" placeholder="token">
    <button id="login-btn">登录</button>
    <div class="error" id="login-error"></div>
  </div>
</div>

<!-- 聊天页 -->
<div id="chat-view" class="hidden">
  <header>
    <span class="title">Peri</span>
    <span class="status" id="status">连接中…</span>
    <button id="stop-btn">停止</button>
  </header>
  <div id="messages"></div>
  <footer>
    <textarea id="input" rows="1" placeholder="输入消息…（Enter 发送，Shift+Enter 换行）"></textarea>
    <button id="send-btn">发送</button>
  </footer>
</div>

<script>
'use strict';
/* ═══════════════ 工具函数 ═══════════════ */
const $ = (id) => document.getElementById(id);

/** 转义 HTML，防 XSS。所有 LLM/工具输出渲染前必须先过此函数。 */
function escapeHtml(s) {
  return String(s).replace(/[&<>"']/g, (c) => ({
    '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;'
  }[c]));
}

/** 迷你 Markdown 渲染（白名单）：代码围栏/行内代码/标题/粗体/斜体/列表/链接/引用。
 *  所有文本先 escapeHtml，只生成白名单标签，杜绝 XSS。 */
function miniMarkdown(src) {
  const lines = String(src).split('\n');
  let html = '';
  let inCode = false, codeLang = '', codeBuf = [];
  let inList = false, listType = '';
  const inline = (t) => t
    .replace(/`([^`]+)`/g, (_, c) => '<code>' + escapeHtml(c) + '</code>')
    .replace(/\*\*([^*]+)\*\*/g, (_, c) => '<strong>' + escapeHtml(c) + '</strong>')
    .replace(/\*([^*]+)\*/g, (_, c) => '<em>' + escapeHtml(c) + '</em>')
    .replace(/\[([^\]]+)\]\((https?:\/\/[^)\s]+)\)/g, (_, t, u) => '<a href="' + escapeHtml(u) + '" target="_blank" rel="noopener">' + escapeHtml(t) + '</a>');
  const closeList = () => { if (inList) { html += '</' + listType + '>'; inList = false; } };
  for (const raw of lines) {
    if (/^```/.test(raw)) {
      if (!inCode) { closeList(); inCode = true; codeLang = raw.slice(3).trim(); codeBuf = []; }
      else {
        inCode = false;
        html += '<pre><code>' + escapeHtml(codeBuf.join('\n')) + '</code></pre>';
      }
      continue;
    }
    if (inCode) { codeBuf.push(raw); continue; }
    const t = raw.trim();
    if (!t) { closeList(); continue; }
    if (/^#{1,3}\s/.test(t)) {
      closeList();
      const level = t.match(/^#+/)[0].length;
      html += '<h' + level + '>' + inline(t.replace(/^#+\s*/, '')) + '</h' + level + '>';
    } else if (/^[-*]\s/.test(t)) {
      if (!inList) { html += '<ul>'; inList = true; listType = 'ul'; }
      html += '<li>' + inline(t.replace(/^[-*]\s*/, '')) + '</li>';
    } else if (/^\d+\.\s/.test(t)) {
      if (!inList) { html += '<ol>'; inList = true; listType = 'ol'; }
      html += '<li>' + inline(t.replace(/^\d+\.\s*/, '')) + '</li>';
    } else if (/^&gt;\s/.test(t) || /^>\s/.test(t)) {
      closeList();
      html += '<blockquote>' + inline(t.replace(/^&gt;\s*/, '').replace(/^>\s*/, '')) + '</blockquote>';
    } else {
      closeList();
      html += '<p>' + inline(t) + '</p>';
    }
  }
  closeList();
  if (inCode) html += '<pre><code>' + escapeHtml(codeBuf.join('\n')) + '</code></pre>';
  return html;
}

/* ═══════════════ JSON-RPC over WebSocket ═══════════════ */
class RpcClient {
  constructor(ws) {
    this.ws = ws;
    this.nextId = 1;
    this.pending = new Map();   // id → {resolve, reject}
    this.notifyHandlers = {};   // method → (params) => void
    this.requestHandlers = {};  // method → (id, params) => void
    ws.onmessage = (ev) => this._onMessage(ev);
  }
  request(method, params) {
    return new Promise((resolve, reject) => {
      const id = this.nextId++;
      this.pending.set(id, { resolve, reject });
      this.ws.send(JSON.stringify({ jsonrpc: '2.0', id, method, params }));
    });
  }
  notify(method, params) {
    this.ws.send(JSON.stringify({ jsonrpc: '2.0', method, params }));
  }
  respond(id, result) {
    this.ws.send(JSON.stringify({ jsonrpc: '2.0', id, result }));
  }
  _onMessage(ev) {
    let msg;
    try { msg = JSON.parse(ev.data); } catch { return; }
    if (msg.id !== undefined && msg.id !== null && (msg.result !== undefined || msg.error !== undefined)) {
      // 响应（匹配之前发出的 request）
      const p = this.pending.get(msg.id);
      if (p) {
        this.pending.delete(msg.id);
        msg.error ? p.reject(new Error((msg.error && msg.error.message) || 'RPC error')) : p.resolve(msg.result);
      }
    } else if (msg.method) {
      if (msg.id !== undefined) {
        // server 发来的 request（RequestPermission / Elicitation）
        const h = this.requestHandlers[msg.method];
        if (h) h(msg.id, msg.params); else this.respond(msg.id, {});
      } else {
        // server 发来的 notification
        const h = this.notifyHandlers[msg.method];
        if (h) h(msg.params);
      }
    }
  }
}

/* ═══════════════ 会话状态 ═══════════════ */
const state = {
  ws: null, rpc: null, sessionId: null,
  busy: false,             // prompt 执行中
  curAssistant: null,      // 当前流式 assistant 气泡 DOM
  curAssistantText: '',    // 当前流式文本
  curAssistantEl: null,    // 文本容器（.md）
};

function setStatus(text) { $('status').textContent = text; }
function setBusy(b) {
  state.busy = b;
  $('stop-btn').style.display = b ? 'block' : 'none';
  $('send-btn').disabled = b;
  $('input').disabled = b;
}

/* ═══════════════ 消息渲染 ═══════════════ */
const messagesEl = () => $('messages');
function scrollBottom() { messagesEl().scrollTop = messagesEl().scrollHeight; }

function addUserBubble(text) {
  const div = document.createElement('div');
  div.className = 'msg user';
  div.textContent = text;      // 用户输入纯文本，直接 textContent
  messagesEl().appendChild(div);
  scrollBottom();
}

function ensureAssistant() {
  if (state.curAssistant) return;
  const div = document.createElement('div');
  div.className = 'msg assistant';
  const textEl = document.createElement('div');
  textEl.className = 'md';
  div.appendChild(textEl);
  messagesEl().appendChild(div);
  state.curAssistant = div;
  state.curAssistantEl = textEl;
  state.curAssistantText = '';
  scrollBottom();
}

function appendAssistantText(chunk) {
  ensureAssistant();
  state.curAssistantText += chunk;
  // 流式渲染用 innerHTML（内容已通过 miniMarkdown 的 escapeHtml 白名单处理）
  state.curAssistantEl.innerHTML = miniMarkdown(state.curAssistantText);
  scrollBottom();
}

function finalizeAssistant() {
  if (!state.curAssistant) return;
  // 渲染收尾：无内容则移除空气泡
  if (!state.curAssistantText.trim()) {
    state.curAssistant.remove();
  }
  state.curAssistant = null;
  state.curAssistantEl = null;
  state.curAssistantText = '';
}

function addErrorBubble(text) {
  const div = document.createElement('div');
  div.className = 'msg error';
  div.textContent = text;
  messagesEl().appendChild(div);
  scrollBottom();
}

/* ═══════════════ 事件映射 ═══════════════ */
function handleAgentEvent(event) {
  switch (event.type) {
    case 'text_chunk':
      appendAssistantText(event.value.chunk || '');
      break;
    case 'state_snapshot':
      // 整树重建（断线重连兜底）：v1 仅清空并提示
      messagesEl().textContent = '';
      addErrorBubble('[会话已重置]');
      break;
    case 'tool_start':   // Task 6
    case 'tool_end':     // Task 6
    case 'ai_reasoning': // Task 6
    case 'subagent_started':
    case 'subagent_stopped':
    case 'compact_started':
    case 'compact_completed':
      break; // 占位，Task 6 实现
    default:
      break;
  }
}

/* ═══════════════ WS 生命周期 ═══════════════ */
function connect() {
  const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
  const ws = new WebSocket(`${proto}//${location.host}/ws`);
  state.ws = ws;
  setStatus('连接中…');
  ws.onopen = async () => {
    state.rpc = new RpcClient(ws);
    registerHandlers();
    try {
      const res = await state.rpc.request('session/new', { cwd: null, model: null });
      state.sessionId = res.sessionId;
      setStatus('已就绪');
    } catch (e) {
      setStatus('会话创建失败');
      addErrorBubble('session/new 失败: ' + e.message);
    }
  };
  ws.onclose = () => {
    setBusy(false);
    setStatus('连接断开，刷新重连');
  };
  ws.onerror = () => { /* onclose 会触发 */ };
}

function registerHandlers() {
  state.rpc.notifyHandlers['peri/agent_event'] = (params) => {
    const ev = params.event !== undefined ? params.event : JSON.parse(params.event_json);
    handleAgentEvent(ev);
  };
  state.rpc.notifyHandlers['peri/agent_event_done'] = () => {
    finalizeAssistant();
    setBusy(false);
    setStatus('已就绪');
  };
  state.rpc.notifyHandlers['session/update'] = () => { /* 次要信息，v1 忽略 */ };
}

/* ═══════════════ 输入与发送 ═══════════════ */
async function sendMessage() {
  const input = $('input');
  const text = input.value.trim();
  if (!text || state.busy || !state.sessionId) return;
  input.value = '';
  input.style.height = 'auto';
  addUserBubble(text);
  finalizeAssistant();
  setBusy(true);
  setStatus('思考中…');
  try {
    await state.rpc.request('session/prompt', {
      sessionId: state.sessionId,
      message: { role: 'user', content: text }
    });
    // 正常路径以 peri/agent_event_done 收尾；此处兜底
    finalizeAssistant();
    setBusy(false);
    setStatus('已就绪');
  } catch (e) {
    finalizeAssistant();
    setBusy(false);
    setStatus('出错');
    addErrorBubble('请求失败: ' + e.message);
  }
}

$('send-btn').addEventListener('click', sendMessage);
$('stop-btn').addEventListener('click', () => {
  if (state.rpc && state.sessionId) state.rpc.notify('session/cancel', { sessionId: state.sessionId });
});
$('input').addEventListener('keydown', (e) => {
  if (e.key === 'Enter' && !e.shiftKey) { e.preventDefault(); sendMessage(); }
});
$('input').addEventListener('input', () => {
  const el = $('input');
  el.style.height = 'auto';
  el.style.height = Math.min(el.scrollHeight, 140) + 'px';
});
// 移动端软键盘：visualViewport 变化时保持输入框可见
if (window.visualViewport) {
  window.visualViewport.addEventListener('resize', () => {
    document.body.style.height = window.visualViewport.height + 'px';
  });
}

/* ═══════════════ 登录与启动 ═══════════════ */
async function init() {
  const res = await fetch('/api/me');
  if (!res.ok) {
    // 登录页
    $('login-view').classList.remove('hidden');
    $('chat-view').classList.add('hidden');
    return;
  }
  $('login-view').classList.add('hidden');
  $('chat-view').classList.remove('hidden');
  connect();
}

$('login-btn').addEventListener('click', async () => {
  const token = $('token-input').value.trim();
  const res = await fetch('/api/login', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ token })
  });
  if (res.ok) {
    location.reload();
  } else {
    $('login-error').textContent = 'token 无效，请检查终端输出';
  }
});
$('token-input').addEventListener('keydown', (e) => {
  if (e.key === 'Enter') $('login-btn').click();
});

init();
</script>
</body>
</html>
```

- [ ] **Step 2: 编译确认（index.html 是 include_str!，语法错误只在运行时暴露）**

Run: `cargo build -p peri-tui`
Expected: 编译通过（HTML 不作为 Rust 校验）。

- [ ] **Step 3: 手动验证（有真实 API key）**

Run: `cargo run -p peri-tui -- webui`
Expected：
1. 浏览器登录页输入 token → 进入聊天页
2. 发送一条消息 → agent 流式回复逐字出现（观察 `text_chunk` 渲染）
3. 发送第二条消息，agent 开始回复时点"停止" → 状态回"已就绪"
4. 桌面端 Enter 发送、Shift+Enter 换行；Chrome DevTools 设备模拟（iPhone）下布局正常、软键盘弹出输入框上移
5. 刷新页面 → 自动重连（新 WS、新 session）且不要求重新登录（cookie 仍在）

- [ ] **Step 4: Commit**

```bash
git add peri-tui/src/webui/index.html
git commit -m "feat(webui): 前端登录 + WS RPC + 会话生命周期 + 流式文本渲染"
```

---

### Task 6: 前端 JS 第二部分——工具卡片/推理/子代理/compact + 状态对账

**Files:**
- Modify: `peri-tui/src/webui/index.html`（在 `handleAgentEvent` 中实现各事件分支 + 新增渲染函数）

**Interfaces:**
- Consumes: AgentEvent 序列化格式（`{"type":..., "value":...}`）。本 Task 用到的事件（字段名以 `peri-agent/src/agent/events.rs` 为准，全部 snake_case）：
  - `ai_reasoning`：value = string（推理文本）
  - `tool_start`：value = `{message_id, tool_call_id, name, input, source_agent_id}`
  - `tool_end`：value = `{message_id, tool_call_id, name, output, is_error, source_agent_id}`
  - `subagent_started`：value = `{agent_name, instance_id, is_background}`
  - `subagent_stopped`：value = `{agent_name, instance_id, ...}`
  - `compact_started` / `compact_completed`：value 为对象（内容不渲染，仅指示条）
  - `llm_call_end`：value = `{step, model, output, usage, stop_reason}`（渲染 model + token 计数，可折叠）
  - `context_warning`：value = `{used_tokens, total_tokens, percentage}`
  - `message_added`：value = BaseMessage（v1 忽略）
- Produces: `handleAgentEvent` 完整实现；新增 DOM 结构：`.tool-card`、`.thinking`、`.subagent`、`.compact-bar`、`.usage-line`（CSS 已在 Task 5 定义）

**Steps:**

- [ ] **Step 1: 在 `index.html` 的 `handleAgentEvent` 中实现工具/推理/子代理/compact 渲染**

把 `handleAgentEvent` 中 Task 5 留的占位分支替换为完整实现，并在文件内新增以下函数（插入 `handleAgentEvent` 之前）：

```js
/* ── 工具卡片 ── */
const toolCards = new Map(); // tool_call_id → {card, body, running}

function addToolCard(ev) {
  const v = ev.value;
  const card = document.createElement('details');
  card.className = 'tool-card running';
  card.open = true;
  const summary = document.createElement('summary');
  summary.textContent = `🛠 ${v.name}`;
  const body = document.createElement('div');
  body.className = 'tool-body';
  body.textContent = JSON.stringify(v.input, null, 2);
  card.appendChild(summary);
  card.appendChild(body);
  messagesEl().appendChild(card);
  toolCards.set(v.tool_call_id, { card, body, running: true });
  scrollBottom();
}

function finishToolCard(ev) {
  const v = ev.value;
  const entry = toolCards.get(v.tool_call_id);
  if (!entry) return; // 断线重连后可能缺失
  entry.running = false;
  entry.card.classList.remove('running');
  if (v.is_error) entry.card.classList.add('error');
  entry.body.textContent = v.is_error ? `[错误] ${v.output}` : v.output;
  const summary = entry.card.querySelector('summary');
  summary.textContent = `🛠 ${v.name} ${v.is_error ? '✗' : '✓'}`;
  scrollBottom();
}

/* ── 推理区块（可折叠）── */
function addThinking(text) {
  const details = document.createElement('details');
  details.className = 'thinking';
  details.open = false;
  const summary = document.createElement('summary');
  summary.textContent = '💭 思考';
  const body = document.createElement('div');
  body.className = 'thinking-body';
  body.textContent = text;
  details.appendChild(summary);
  details.appendChild(body);
  messagesEl().appendChild(details);
  scrollBottom();
}

/* ── 子代理分区（可折叠）── */
const subagents = new Map(); // instance_id → details 元素
function addSubagent(ev) {
  const v = ev.value;
  const details = document.createElement('details');
  details.className = 'subagent';
  details.open = false;
  const summary = document.createElement('summary');
  summary.textContent = `子代理 ${v.agent_name}${v.is_background ? ' (后台)' : ''}`;
  const body = document.createElement('div');
  body.className = 'subagent-body';
  details.appendChild(summary);
  details.appendChild(body);
  messagesEl().appendChild(details);
  subagents.set(v.instance_id, details);
  scrollBottom();
}
function finishSubagent(ev) {
  const v = ev.value;
  const details = subagents.get(v.instance_id);
  if (details) {
    const summary = details.querySelector('summary');
    summary.textContent = `子代理 ${v.agent_name} ✓`;
  }
}

/* ── compact 指示条 ── */
function addCompactBar(text) {
  const div = document.createElement('div');
  div.className = 'compact-bar';
  div.textContent = text;
  messagesEl().appendChild(div);
  scrollBottom();
}

/* ── token 统计（可折叠）── */
function addUsageLine(ev) {
  const v = ev.value;
  const usage = (v.usage && v.usage.total_tokens !== undefined)
    ? ` · ${v.usage.total_tokens} tokens` : '';
  const div = document.createElement('div');
  div.className = 'compact-bar';
  div.textContent = `📊 ${v.model || 'llm'}${usage}`;
  messagesEl().appendChild(div);
  scrollBottom();
}
```

替换 `handleAgentEvent`：

```js
function handleAgentEvent(event) {
  switch (event.type) {
    case 'text_chunk':
      appendAssistantText(event.value.chunk || '');
      break;
    case 'ai_reasoning':
      addThinking(event.value);
      break;
    case 'tool_start':
      addToolCard(event);
      break;
    case 'tool_end':
      finishToolCard(event);
      break;
    case 'subagent_started':
      addSubagent(event);
      break;
    case 'subagent_stopped':
      finishSubagent(event);
      break;
    case 'compact_started':
      addCompactBar('上下文压缩中…');
      break;
    case 'compact_completed':
      addCompactBar('上下文已压缩');
      break;
    case 'llm_call_end':
      addUsageLine(event);
      break;
    case 'context_warning':
      addCompactBar(`⚠ 上下文 ${Math.round(event.value.percentage * 100)}%（${event.value.used_tokens}/${event.value.total_tokens}）`);
      break;
    case 'state_snapshot':
      messagesEl().textContent = '';
      addErrorBubble('[会话已重置]');
      break;
    default:
      break; // message_added 等 v1 忽略
  }
}
```

- [ ] **Step 2: 手动验证**

Run: `cargo run -p peri-tui -- webui`
Expected（发送一条会触发工具调用的 prompt，如"读取当前目录文件列表"）：
1. agent 回复前出现"💭 思考"折叠块
2. 工具调用出现"🛠 工具名"卡片，展示 JSON 参数；完成后卡片标题变为"🛠 名 ✓/✗"，正文显示结果
3. 若触发子代理，出现"子代理 xxx"折叠块；完成后标题加 ✓
4. 上下文 >70% 时（或手动触发 compact）出现压缩指示条
5. 流式文本仍在 assistant 气泡中逐字渲染，与工具卡片交错顺序正确

- [ ] **Step 3: Commit**

```bash
git add peri-tui/src/webui/index.html
git commit -m "feat(webui): 工具卡片/推理/子代理/compact/用量渲染"
```

---

### Task 7: 前端 JS 第三部分——HITL 审批 + AskUser 弹窗

**Files:**
- Modify: `peri-tui/src/webui/index.html`（`registerHandlers` 注册 request handlers + 新增 modal 函数）

**Interfaces:**
- Consumes: server → client 的两个 request 方法（wire 格式与 Rust 侧实测一致）：
  - `session/request_permission`：params = `{sessionId, toolCallUpdate: {toolCallId, title, status:"pending", rawInput}, options: [{name:"allow_once",title:"Allow once",type:"allow_once"},{name:"reject_once",title:"Reject",type:"reject_once"}]}`。**响应**格式（`peri-acp/tests/integration_test.rs:53` 验证）：allow → `{"outcome": {"outcome": "selected", "optionId": "allow_once"}}`；reject → `{"outcome": {"outcome": "selected", "optionId": "reject_once"}}`；cancel → `{"outcome": {"outcome": "cancelled"}}`
  - `elicitation/create`：params 顶层含 `mode:"form"` + `requestedSchema: {type:"object", properties: {<propId>: ...}, required: [...]}` + `prompt`（`CreateElicitationRequest` 的 `mode` 字段被 `#[serde(flatten)]` 内联到顶层；`inject_option_descriptions` 读 `params["requestedSchema"]["properties"]`，见 `peri-acp/src/broker/transport_broker.rs:265-305`）。property 形状：单选 → `{type:"string", title, description, oneOf: [{const, title, description?}]}`；多选 → `{type:"array", title, description, items: {type:"string", anyOf: [{const, title, description?}]}}`；文本 → `{type:"string", title, description}`（无 oneOf）。
    **响应**格式（对齐 TUI `peri-tui/src/app/ask_user_ops.rs:165-205`）：accept → `{"action": "accept", "content": {"<propId>": "<label 字符串>"}}`（单选=选中项 label 字符串，label==const；多选=label 数组）；decline → `{"action": "decline"}`
- Produces: `registerHandlers` 中注册 `state.rpc.requestHandlers['session/request_permission']` 与 `state.rpc.requestHandlers['elicitation/create']`；新增 `.modal-mask`/`.modal` 弹窗构建函数

**Steps:**

- [ ] **Step 1: 在 `index.html` 实现弹窗基础设施 + 两个 request handler**

在 `registerHandlers` 内（`notifyHandlers` 注册之后）追加：

```js
  state.rpc.requestHandlers['session/request_permission'] = (id, params) => {
    showPermissionModal(id, params);
  };
  state.rpc.requestHandlers['elicitation/create'] = (id, params) => {
    showElicitationModal(id, params);
  };
```

在文件内新增（插入 `registerHandlers` 之前）：

```js
/* ── 弹窗基础设施 ── */
function openModal(title, bodyNode, actions) {
  const mask = document.createElement('div');
  mask.className = 'modal-mask';
  const modal = document.createElement('div');
  modal.className = 'modal';
  const h = document.createElement('h3');
  h.textContent = title;
  const body = document.createElement('div');
  body.className = 'modal-body';
  if (typeof bodyNode === 'string') body.textContent = bodyNode;
  else body.appendChild(bodyNode);
  modal.appendChild(h);
  modal.appendChild(body);
  const actionsEl = document.createElement('div');
  actionsEl.className = 'actions';
  for (const a of actions) {
    const btn = document.createElement('button');
    btn.className = a.kind || 'secondary';
    btn.textContent = a.label;
    btn.addEventListener('click', () => { mask.remove(); a.onClick(); });
    actionsEl.appendChild(btn);
  }
  modal.appendChild(actionsEl);
  mask.appendChild(modal);
  document.body.appendChild(mask);
  return mask;
}

/* ── HITL 审批弹窗 ── */
function showPermissionModal(id, params) {
  const tc = params.toolCallUpdate || {};
  const rawInput = tc.rawInput !== undefined ? JSON.stringify(tc.rawInput) : '';
  const info = document.createElement('div');
  info.textContent = `${tc.title || '工具'} 请求权限\n\n${rawInput}`;
  openModal('工具审批', info, [
    { label: '拒绝', kind: 'danger', onClick: () => state.rpc.respond(id, { outcome: { outcome: 'selected', optionId: 'reject_once' } }) },
    { label: '允许', kind: 'primary', onClick: () => state.rpc.respond(id, { outcome: { outcome: 'selected', optionId: 'allow_once' } }) },
  ]);
}

/* ── AskUser 弹窗 ── */
function showElicitationModal(id, params) {
  const schema = params.requestedSchema || {};
  const props = schema.properties || {};
  const propIds = Object.keys(props);
  const form = document.createElement('div');
  form.className = 'options';
  const controls = {}; // propId → 收集值函数
  const optionList = (p) => {
    // 单选：p.oneOf；多选：p.items.anyOf / p.items.oneOf（对齐 transport_broker.rs:283-296）
    const arr = (p.oneOf || (p.items && (p.items.anyOf || p.items.oneOf)) || []);
    return arr.map((o) => ({ value: o.const !== undefined ? o.const : o.title, label: o.title || o.const, desc: o.description }));
  };
  for (const pid of propIds) {
    const p = props[pid] || {};
    const title = document.createElement('div');
    title.style.fontWeight = '600';
    title.style.margin = '10px 0 4px';
    title.textContent = p.title || pid;
    form.appendChild(title);
    if (p.description) {
      const desc = document.createElement('div');
      desc.style.fontSize = '13px';
      desc.style.color = 'var(--muted)';
      desc.textContent = p.description;
      form.appendChild(desc);
    }
    const opts = optionList(p);
    if (p.type === 'array' && opts.length > 0) {
      // 多选（items.anyOf）
      const group = document.createElement('div');
      const boxes = [];
      for (const o of opts) {
        const l = document.createElement('label');
        const c = document.createElement('input');
        c.type = 'checkbox'; c.value = o.value;
        l.appendChild(c);
        l.appendChild(document.createTextNode(o.label));
        if (o.desc) {
          const d = document.createElement('div');
          d.style.fontSize = '12px'; d.style.color = 'var(--muted)';
          d.textContent = o.desc;
          l.appendChild(d);
        }
        group.appendChild(l);
        boxes.push(c);
      }
      form.appendChild(group);
      controls[pid] = () => boxes.filter((b) => b.checked).map((b) => b.value);
    } else if (opts.length > 0) {
      // 单选（oneOf）
      const group = document.createElement('div');
      const radios = opts.map((o, i) => {
        const l = document.createElement('label');
        const r = document.createElement('input');
        r.type = 'radio'; r.name = pid; r.value = o.value;
        if (i === 0) r.checked = true;
        l.appendChild(r);
        l.appendChild(document.createTextNode(o.label));
        if (o.desc) {
          const d = document.createElement('div');
          d.style.fontSize = '12px'; d.style.color = 'var(--muted)';
          d.textContent = o.desc;
          l.appendChild(d);
        }
        group.appendChild(l);
        return r;
      });
      form.appendChild(group);
      controls[pid] = () => { const c = group.querySelector('input:checked'); return c ? c.value : ''; };
    } else {
      // 文本输入
      const input = document.createElement('input');
      input.type = 'text';
      input.style.width = '100%';
      input.style.minHeight = '44px';
      input.style.marginTop = '6px';
      form.appendChild(input);
      controls[pid] = () => input.value;
    }
  }
  openModal('请回答', form, [
    { label: '跳过', kind: 'secondary', onClick: () => state.rpc.respond(id, { action: 'decline' }) },
    { label: '提交', kind: 'primary', onClick: () => {
        const content = {};
        for (const pid of propIds) {
          const v = controls[pid]();
          if (v !== null && v !== undefined && v !== '' && !(Array.isArray(v) && v.length === 0)) {
            content[pid] = v;
          }
        }
        state.rpc.respond(id, { action: 'accept', content });
      } },
  ]);
}
```

- [ ] **Step 2: 手动验证（需 `--approve` 或 `--permission-mode default` 模式）**

Run: `cargo run -p peri-tui -- webui --approve`
Expected：
1. 发送触发 HITL 的 prompt（如"执行 ls -la"）：弹出"工具审批"弹窗，显示工具名与参数；点"允许"后工具执行，点"拒绝"则工具被拒（agent 收到 Reject）
2. 发送触发 AskUserQuestion 的 prompt（如"问我喜欢什么颜色，然后记住"）：弹出"请回答"表单（单选选项/文本输入）；提交后 agent 收到答案并继续；"跳过"则 agent 收到空答案
3. 弹窗在移动端模拟下可滚动、按钮可点（≥44px）

- [ ] **Step 3: Commit**

```bash
git add peri-tui/src/webui/index.html
git commit -m "feat(webui): HITL 审批 + AskUser 弹窗"
```

---

### Task 8: e2e 补全 + 手动验证清单 + 文档

**Files:**
- Modify: `peri-tui/tests/webui_e2e_test.rs`（如有遗漏断言补充）
- Create: `README.md` 更新（`peri webui` 使用说明）——修改 `README.md`（仓库根）
- Create: 更新 `CLAUDE.md`（如需）——在 README/CLAUDE 中补充 webui 子命令说明

**Steps:**

- [ ] **Step 1: 复核 spec 覆盖**

对照 `docs/superpowers/specs/2026-08-03-peri-webui-design.md` 逐条核对：token 登录、单客户端、移动端、HITL/AskUser、子代理/compact、mini markdown、错误处理、测试。**任何缺口在此 Task 补实现或记录为已知限制（v1 不恢复历史会话等）。**

- [ ] **Step 2: 全量回归**

Run: `cargo build -p peri-tui`、`cargo test -p peri-tui`、`cargo test -p peri-web-pty`
Expected: 全部通过；`peri-web-pty`（PTY 路径）不受影响。

- [ ] **Step 3: 完整手动验证清单（对照 spec 验证章节）**

```bash
cargo run -p peri-tui -- webui
```
逐项验证：
1. 终端打印 LAN IP + token；浏览器自动打开登录页
2. 手机（同一 Wi-Fi）访问 `<LAN-IP>:<port>`，输入 token 登录
3. 一轮完整对话：含至少一次工具调用（卡片出现/折叠/结果）、一次 HITL 审批（--approve 模式）、一次 AskUser 提问
4. 断线（关掉手机 Wi-Fi 再开）→ 刷新可重连，不要求重新登录
5. 第二个浏览器同时访问 → 第二个 WS 被拒（刷新原页面恢复正常）
6. 错误 token → 401 提示；无 token 访问 /ws → 拒绝
7. Chrome DevTools 移动端模拟：布局、软键盘、按钮命中区

- [ ] **Step 4: 更新 README**

在 `README.md` 的 `peri web` 相关行（如第 43 行 `🌐 **Web Terminal (`peri web`)**`）后补充 `peri webui` 说明：一句话用途 + 启动方式 + token 登录 + 移动端访问提示。

- [ ] **Step 5: Commit**

```bash
git add README.md peri-tui/tests/webui_e2e_test.rs
git commit -m "docs: peri webui 使用说明 + e2e 补全"
```
