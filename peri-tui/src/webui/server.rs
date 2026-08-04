//! webui HTTP/WS 服务器：token 登录 + 单客户端 ACP 接线。

use std::sync::Arc;

use axum::{
    extract::{
        ws::{WebSocket, WebSocketUpgrade},
        State,
    },
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Mutex;

use crate::acp_server::{run_acp_server, AcpServerBundle};
use crate::webui::{login::LoginState, token, ws_transport::WsTransport, WebUiConfig};

/// session cookie 名。
pub const COOKIE_NAME: &str = "peri_web_sid";

/// token 输入长度上限（防恒定时间比较被超长输入拖慢）。
const MAX_TOKEN_LEN: usize = 128;

/// serve 返回信息。
pub struct ServeInfo {
    pub port: u16,
    pub token: String,
    /// 显式触发优雅关闭（e2e 测试用；生产路径由 serve 任务内部监听 SIGINT/SIGTERM）。
    /// drop 该 Sender **不会**触发关闭，仅 `send(())` 会。
    pub shutdown: tokio::sync::oneshot::Sender<()>,
    /// serve 后台任务：内部监听 Ctrl+C/SIGTERM（或 `shutdown` 触发）执行 axum 优雅关闭。
    /// `start_server` await 它确保连接排空后进程干净退出；e2e 测试 drop 即 detach（不阻塞）。
    pub server_task: tokio::task::JoinHandle<()>,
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
    // 优雅关闭：serve 任务自身监听 Ctrl+C/SIGTERM（对齐 peri-web-pty/src/lib.rs:49-52 的
    // with_graceful_shutdown(shutdown_signal()) 模式），触发 axum 停止接受新连接并排空存量连接；
    // 同时支持显式 `shutdown` 触发（e2e 测试验证用，drop 不触发）。持有 JoinHandle 供
    // start_server await，e2e 测试 drop 即 detach，不阻塞。
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let server_task = tokio::spawn(async move {
        // 仅显式 send(()) 触发优雅关闭；Sender 被 drop（如 e2e 测试丢弃句柄）则永久等待，
        // 不会导致服务器意外关闭。
        let triggered = async move {
            if shutdown_rx.await.is_err() {
                std::future::pending::<()>().await;
            }
        };
        let signal = async {
            tokio::select! {
                _ = triggered => {},
                _ = shutdown_signal() => {},
            }
        };
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(signal)
            .await;
    });
    Ok(ServeInfo {
        port,
        token,
        shutdown: shutdown_tx,
        server_task,
    })
}

/// GET / → 嵌入的前端 HTML。
pub async fn index() -> impl IntoResponse {
    let html: &'static str = include_str!("index.html");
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
    let cookie = format!("{COOKIE_NAME}={sid}; HttpOnly; Path=/; SameSite=Strict");
    (StatusCode::OK, [(header::SET_COOKIE, cookie)]).into_response()
}

/// GET /ws → cookie 校验 → 单客户端 take bundle → 升级为 WsTransport + run_acp_server。
pub async fn ws_handler(
    headers: axum::http::HeaderMap,
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
) -> Response {
    if !cookie_valid(&headers, &state) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    // 单客户端：先 is_some() 检查（不 take）→ 409；take 移入 on_upgrade 闭包，
    // 避免握手阶段（101 之后、on_upgrade 执行之前）槽位被占后 upgrade 失败导致无法 restore。
    if state.bundle.lock().await.is_none() {
        return StatusCode::CONFLICT.into_response();
    }
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

/// WS 连接生命周期：take bundle → WsTransport + run_acp_server；连接关闭后 restore bundle。
async fn handle_socket(socket: WebSocket, state: Arc<AppState>) {
    // 握手期间被其他连接 take（或 bundle 为 None）→ 静默关闭
    let Some(bundle) = state.bundle.lock().await.take() else {
        return;
    };
    let config = bundle.config;
    let (sink, stream) = socket.split();
    let transport = WsTransport::new(sink, stream);
    // run_acp_server 按值消费 cfg，clone 一份供其使用，保留原 config 用于连接关闭后 restore。
    run_acp_server(Arc::new(transport), config.clone()).await;
    // 释放单客户端占位，允许刷新后重连
    *state.bundle.lock().await = Some(AcpServerBundle { config });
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

/// 启动入口：App bootstrap + build_acp_server_bundle + serve + 打印 URL/token。
pub async fn start_server(config: WebUiConfig) -> anyhow::Result<()> {
    let mut app = crate::app::App::new().await;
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

    // 后台初始化 MCP 连接池（不阻塞启动；对齐 TUI main.rs:674 的调用）
    app.spawn_mcp_init();

    let Some(bundle) = crate::acp_server::build_acp_server_bundle(&app).await? else {
        anyhow::bail!(
            "未检测到可用的 LLM Provider，请先配置 API Key（~/.peri/settings.json 或环境变量）"
        );
    };

    let info = serve(config, Some(bundle)).await?;
    let lan = detect_lan_ip().unwrap_or_else(|| "0.0.0.0".to_string());
    // URL/token 必须终端可见（用户需在手机浏览器输入 token 登录）；tracing 路由到日志文件，故用 eprintln 直出
    eprintln!("Web UI: http://{lan}:{}/", info.port);
    eprintln!("token: {}", info.token);
    tracing::info!("Web UI: http://{lan}:{}/", info.port);
    open_browser(&format!("http://{lan}:{}/", info.port));
    // 优雅关闭：serve 任务内部监听 Ctrl+C/SIGTERM 并触发 axum 优雅关闭（排空存量连接），
    // 这里 await 其 JoinHandle 直到服务器退出，保证进程干净退出（exit code 0）。
    let _ = info.server_task.await;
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
