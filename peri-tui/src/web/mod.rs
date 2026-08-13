//! Web 客户端服务端：axum 承载 ACP JSON-RPC over WebSocket 桥 + PTY + 静态 SPA。
//!
//! 架构（设计文档 `docs/design/web-client-design.md` 模式 A in-process）：
//! 实现 [`AcpTransport`] over WebSocket，复用 `peri-acp` 的 transport 无关
//! ACP server（[`crate::acp_server::run_acp_server`]），与 TUI(mpsc)/stdio
//! 完全同构——所有 handler、session 状态、通知下发零成本复用。
//!
//! MVP 约束：单 ACP 连接（`WebServerState.acp_config` 每次仅被一个连接消费，
//! 连接关闭后归还槽位，前端 3s 自动重连可恢复——否则首次连接一旦结束
//! （刷新/断线）后续连接永远命中 busy）。
//!
//! 会话状态生命周期：`SessionRegistry`（`crate::acp_server`，进程级）跨连接存活。
//! WS 断开只销毁本连接的 server task 与传输层；会话运行态（history / agent_pool /
//! workflow_middleware）保留，前端 3s 自动重连后 `session/load` 复用同一份状态。
//! 断线/接管时在途 prompt 被协作式取消（见 `run_acp_server` 收尾清理与 takeover
//! 分支），避免孤儿 LLM 任务。
//!
//! 多客户端占用与强制接管：第二个连接命中 busy 时，服务端发送 JSON 通知
//! `session/busy` 后关闭连接；前端弹确认框，用户确认后以 `?takeover=1`
//! 重连。takeover 连接先协作式取消在途 prompt（宽限 `TAKEOVER_GRACE`），
//! 超时后 abort 当前活跃连接的任务（`WebServerState.active_conn`）并等待槽位
//! 释放后接管；`WsAcpTransport` 的 `Drop` 实现会终止 reader 循环，
//! 保证被踢出的旧客户端 socket 立即关闭（而非半开连接）。

use std::sync::Arc;

use axum::{
    Router,
    extract::{
        State,
        ws::{Message as WsMessage, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderValue, header},
    response::IntoResponse,
    routing::get,
};
use futures_util::{SinkExt, StreamExt};
use peri_acp::transport::AcpTransport;
use peri_acp::transport::router::RequestRouter;
use peri_acp::transport::types::{AcpError, IncomingMessage, RequestId};

use crate::acp_server::{AcpServerConfig, SessionRegistry, run_acp_server};

/// Server-initiated keepalive：对抗代理/NAT 空闲连接回收。axum 底层 tungstenite
/// 无条件自动回 pong，本 ping 只需让连接在代理侧保持活跃。载荷 < 125B。
const WS_PING_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// takeover 宽限：取消在途 prompt 后等待旧 server 自然退出的窗口，
/// 超时后 abort 兜底。无在途工作时宽限为 0（立即 abort）。
const TAKEOVER_GRACE: std::time::Duration = std::time::Duration::from_secs(1);

// ─── WsAcpTransport ──────────────────────────────────────────────────────────

/// WebSocket 上的 ACP JSON-RPC 传输。
///
/// 读取侧：spawn 的 reader task 把 WS 文本帧解析为 [`IncomingMessage`]，
/// Response 先经 [`RequestRouter`] 匹配 pending 请求（`send_request` 的响应），
/// 未匹配的再推入 unbounded channel，`recv()` 从 channel 取。
///
/// 发送侧：`send_*` 只把帧入队到无界 outbound channel，由独立 sender task 统一
/// 写入 WS sink——**客户端消费慢（如大输出流式渲染）时的 WS 反压不再阻塞 ACP
/// 服务端管线**（event pump / `push_done`）。此前 `sink.send().await` 直接反压，
/// 慢客户端会让 event pump 卡住 → `Event pump timed out (10s)`。
pub struct WsAcpTransport {
    /// 出站消息 channel（无界）。发送侧永不阻塞；socket 关闭后 send 失败。
    outbound_tx: tokio::sync::mpsc::UnboundedSender<WsMessage>,
    rx: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<IncomingMessage>>,
    /// 服务端发起请求的 pending map（与 mpsc/stdio 传输共用同一套匹配逻辑）。
    router: RequestRouter,
    /// reader 循环任务句柄：`Drop` 时 abort，使 SplitStream 随任务终止。
    reader_task: tokio::task::JoinHandle<()>,
    /// 出站 sender 任务句柄：`Drop` 时 abort，使 SplitSink 随任务终止（写半关闭）。
    sender_task: tokio::task::JoinHandle<()>,
}

impl Drop for WsAcpTransport {
    fn drop(&mut self) {
        self.reader_task.abort();
        self.sender_task.abort();
    }
}

impl WsAcpTransport {
    pub fn new(socket: WebSocket, ping_interval: std::time::Duration) -> Self {
        let (sink, stream) = socket.split();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<IncomingMessage>();
        let (outbound_tx, outbound_rx) = tokio::sync::mpsc::unbounded_channel::<WsMessage>();
        let router = RequestRouter::new();
        let reader_task = tokio::spawn(reader_loop(stream, tx, router.clone()));
        let sender_task = tokio::spawn(sender_loop(sink, outbound_rx, ping_interval));
        Self {
            outbound_tx,
            rx: tokio::sync::Mutex::new(rx),
            router,
            reader_task,
            sender_task,
        }
    }

    async fn send_frame(&self, frame: &serde_json::Value) -> Result<(), AcpError> {
        self.outbound_tx
            .send(WsMessage::Text(frame.to_string()))
            .map_err(|e| AcpError::new(-32000, format!("websocket send failed: {e}")))
    }
}

/// 出站 sender：把 outbound channel 的消息按序写入 WS sink，并周期性发送
/// keepalive ping（对抗代理/NAT 空闲回收）。客户端消费慢时消息在 channel 排队，
/// 服务端管线不被阻塞。
async fn sender_loop(
    mut sink: futures_util::stream::SplitSink<WebSocket, WsMessage>,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<WsMessage>,
    ping_interval: std::time::Duration,
) {
    let mut ping = tokio::time::interval(ping_interval);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            msg = rx.recv() => {
                let Some(msg) = msg else { break }; // outbound channel 关闭
                if sink.send(msg).await.is_err() {
                    break; // socket 已关闭
                }
            }
            _ = ping.tick() => {
                if sink.send(WsMessage::Ping(vec![])).await.is_err() {
                    break; // socket 已关闭
                }
            }
        }
    }
    // sink drop → 写半关闭；后续 send_frame 因 channel 关闭失败
}

async fn reader_loop(
    mut stream: futures_util::stream::SplitStream<WebSocket>,
    tx: tokio::sync::mpsc::UnboundedSender<IncomingMessage>,
    router: RequestRouter,
) {
    while let Some(msg) = stream.next().await {
        match msg {
            Ok(WsMessage::Text(text)) => match serde_json::from_str::<IncomingMessage>(&text) {
                Ok(im) => {
                    // Response 先匹配 pending request（send_request 的应答）；
                    // 匹配成功即消费，不再转发给 run_acp_server。
                    if router.dispatch(&im).await {
                        continue;
                    }
                    if tx.send(im).is_err() {
                        break;
                    }
                }
                Err(e) => tracing::debug!(error = %e, "malformed ACP frame dropped"),
            },
            Ok(WsMessage::Close(_)) | Err(_) => break,
            Ok(WsMessage::Ping(_)) | Ok(WsMessage::Pong(_)) | Ok(WsMessage::Binary(_)) => {}
        }
    }
    // tx 在此 drop → recv() 返回 None → run_acp_server 退出
}

#[async_trait::async_trait]
impl AcpTransport for WsAcpTransport {
    async fn send_request(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, AcpError> {
        // 与 mpsc/stdio 传输一致：注册 pending id → 发 `{id,method,params}` 帧 →
        // 等待对应 `{id,result}` / `{id,error}` 响应。浏览器侧暂未注册任何请求
        // 应答（request_permission/elicitation 属阶段 2），用超时兜底避免挂死。
        let (id_num, response_rx) = self.router.register().await;
        let id = RequestId::Number(id_num);
        let frame = serde_json::json!({ "id": id, "method": method, "params": params });
        if let Err(e) = self.send_frame(&frame).await {
            self.router.cancel(id_num).await;
            return Err(e);
        }
        let result = tokio::time::timeout(std::time::Duration::from_secs(30), response_rx).await;
        // 超时/连接关闭路径同样 cancel pending 条目：否则 oneshot 一直留在
        // router.pending 直到浏览器迟到响应或连接结束，长连接下单调增长（review）。
        match result {
            Ok(Ok(v)) => v, // 响应已到达（含错误应答），router 条目已被消费
            Ok(Err(_)) => {
                self.router.cancel(id_num).await;
                Err(AcpError::new(
                    -32000,
                    "ACP connection closed before response",
                ))
            }
            Err(_) => {
                self.router.cancel(id_num).await;
                Err(AcpError::new(
                    -32000,
                    "ACP request timed out waiting for browser response",
                ))
            }
        }
    }

    async fn send_notification(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<(), AcpError> {
        let frame = serde_json::json!({ "method": method, "params": params });
        self.send_frame(&frame).await
    }

    async fn recv(&self) -> Option<IncomingMessage> {
        self.rx.lock().await.recv().await
    }

    async fn send_response(
        &self,
        id: RequestId,
        result: Result<serde_json::Value, AcpError>,
    ) -> Result<(), AcpError> {
        let frame = match result {
            Ok(v) => serde_json::json!({ "id": id, "result": v }),
            Err(e) => serde_json::json!({ "id": id, "error": e }),
        };
        self.send_frame(&frame).await
    }
}

// ─── HTTP Server ─────────────────────────────────────────────────────────────

/// Web 服务端共享状态。
#[derive(Clone)]
pub struct WebServerState {
    /// ACP server 配置（单连接：首次 `/ws/acp` 消费，断开归还；`?takeover=1` 强占）。
    pub acp_config: Arc<tokio::sync::Mutex<Option<AcpServerConfig>>>,
    /// 当前活跃 ACP 连接的 server task 句柄：`?takeover=1` 连接 abort 它以踢出旧客户端。
    pub active_conn: Arc<tokio::sync::Mutex<Option<tokio::task::AbortHandle>>>,
    /// 当前活跃连接的收尾取消开关（对应 `run_acp_server` 的 `cancel_on_close`）。
    /// 新连接登记/接管时先把旧连接的开关置 false，阻止旧连接 teardown 的全局
    /// 取消误杀新连接（重连/接管）刚启动的在途 prompt。
    pub active_cancel: Arc<tokio::sync::Mutex<Option<Arc<std::sync::atomic::AtomicBool>>>>,
    /// 进程级会话注册表：跨连接存活（断线/重连/接管共享）。
    pub registry: SessionRegistry,
    /// WS keepalive ping 间隔（生产默认 `WS_PING_INTERVAL`；测试注入短间隔）。
    pub ws_ping_interval: std::time::Duration,
    /// PTY 状态（复用 peri-web-pty 的 /ws/pty）。
    pub pty: peri_web_pty::session_state::SessionState,
    /// 工作区切换代数：每次 workspace/open 切换 +1。
    /// 连接断开归还 config 时若代数已变 → 说明发生过切换 → 不归还（防 clobber）。
    pub workspace_gen: Arc<std::sync::atomic::AtomicU64>,
}

impl WebServerState {
    /// 停用上一个活跃连接的收尾取消开关（本连接登记/接管时调用）。
    /// 停用后旧连接 teardown 不再全局取消在途 prompt——新连接已（或即将）
    /// 启动自己的 prompt，旧连接不得误杀（见 [`crate::acp_server::run_acp_server`]
    /// 的 `cancel_on_close`）。旧连接的 prompt 由本连接（接管）或
    /// workspace switcher 在登记前显式取消，不会成为孤儿。
    async fn disarm_prev_connection(&self) {
        if let Some(prev) = self.active_cancel.lock().await.take() {
            prev.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

/// Web 层工作区切换实现：校验 → 取消在途 → 重建 config → 写回槽位。
struct WebWorkspaceSwitcher {
    state: WebServerState,
}

#[async_trait::async_trait]
impl crate::acp_server::WorkspaceSwitch for WebWorkspaceSwitcher {
    async fn switch(&self, cwd: &str) -> Result<serde_json::Value, AcpError> {
        // 1) 校验：目录必须存在且为目录
        let path = std::path::Path::new(cwd);
        let canonical = path
            .canonicalize()
            .map_err(|_| AcpError::new(-32602, format!("directory not found: {cwd}")))?;
        if !canonical.is_dir() {
            return Err(AcpError::new(-32602, format!("not a directory: {cwd}")));
        }
        let canonical_str = canonical.to_string_lossy().to_string();

        // 2) 协作式取消在途 prompt（复用 takeover 逻辑）
        let cancelled = self.state.registry.cancel_all_inflight().await;
        tracing::info!(cwd = %canonical_str, cancelled, "workspace/open: cancelling in-flight prompts");

        // 3) 重建运行时
        let mut new_config = crate::acp_stdio::build_web_acp_config(canonical_str.clone())
            .await
            .map_err(|e| AcpError::new(-32603, format!("workspace init failed: {e}")))?;

        // 4) 新 config 也要带上切换能力与活跃目录（web 专属）
        new_config.workspace_switch = Some(Arc::new(WebWorkspaceSwitcher {
            state: self.state.clone(),
        }));
        new_config.active_cwd = canonical_str.clone();

        // 5) 修剪共享 registry 中不属于新工作区的会话：切换后它们的
        // state.cwd / 持久化 thread_store 都指向旧目录——保留会成为"新 config 下
        // 不可见但可被 session/prompt 复用的孤儿"（prompt 会用旧 cwd 在错误目录
        // 执行，review A6）。切换语义 = 废弃旧工作区会话（前端已清空 currentId）。
        {
            let mut sessions = self.state.registry.sessions.lock().await;
            let before = sessions.len();
            sessions.retain(|_, s| s.cwd == canonical_str);
            let dropped = before - sessions.len();
            if dropped > 0 {
                tracing::info!(dropped, "workspace/open: pruned stale-cwd sessions");
            }
        }

        // 6) 写回槽位；代数 +1 使旧连接断开时不再归还旧 config
        *self.state.acp_config.lock().await = Some(new_config);
        self.state
            .workspace_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);

        Ok(serde_json::json!({ "ok": true, "cwd": canonical_str, "reconnect": true }))
    }
}

/// GET / —— 嵌入的 SPA 入口（Phase 1 骨架，全量前端后续步骤落地）。
///
/// `pub(crate)`：daemon 模式在 `/sessions/{id}` 复用同一 SPA（前端按
/// `location.pathname` 推导 WS 端点，见 web-static/index.html）。
pub(crate) async fn index() -> impl IntoResponse {
    index_with_session_name(None).await
}

/// 服务 SPA，可选注入 daemon 会话名（`<meta name="peri-session-name">`）。
/// 浏览器 title 优先取该名字（daemon 会话名默认 = 目录名）；`None` 时前端回退
/// 到聊天会话标题。
pub(crate) async fn index_with_session_name(name: Option<&str>) -> impl IntoResponse {
    let html = include_str!("../../web-static/index.html");
    let html = match name {
        Some(n) if !n.is_empty() => html.replacen(
            "<title>",
            &format!(
                "<meta name=\"peri-session-name\" content=\"{}\">\n        <title>",
                escape_html_attr(n)
            ),
            1,
        ),
        _ => html.to_string(),
    };
    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            ),
            // 阻止浏览器按内容嗅探（review C8：此前仅设 Content-Type）
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
        ],
        html,
    )
}

/// 最小 HTML 属性转义（注入 meta content 用）。
fn escape_html_attr(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// GET /xterm/xterm.js —— vendored xterm.js（与 `peri-web-pty` 同版本 5.3.0）。
pub(crate) async fn xterm_js() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("application/javascript; charset=utf-8")),
            (header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
        ],
        include_str!("../../web-static/xterm/xterm.js"),
    )
}

/// GET /xterm/xterm.css —— vendored xterm.css。
pub(crate) async fn xterm_css() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("text/css; charset=utf-8")),
            (header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
        ],
        include_str!("../../web-static/xterm/xterm.css"),
    )
}

/// GET /xterm/addon-fit.js —— vendored @xterm/addon-fit（自适应尺寸）。
pub(crate) async fn xterm_addon_fit() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("application/javascript; charset=utf-8")),
            (header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
        ],
        include_str!("../../web-static/xterm/addon-fit.js"),
    )
}

/// GET /ws/acp —— ACP JSON-RPC over WebSocket。
async fn handle_ws_acp(
    State(state): State<WebServerState>,
    uri: axum::http::Uri,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    handle_ws_acp_impl(state, uri, ws).await
}

/// WS 升级实现（与 extractor 解耦，daemon 模式按 session 查表后复用）。
pub(crate) async fn handle_ws_acp_impl(
    state: WebServerState,
    uri: axum::http::Uri,
    ws: WebSocketUpgrade,
) -> axum::response::Response {
    // 前端确认接管后以 `?takeover=1` 重连：槽位被占用时强制踢出旧连接
    let takeover = uri
        .query()
        .map(|q| q.split('&').any(|kv| kv == "takeover=1"))
        .unwrap_or(false);
    ws.on_upgrade(move |socket| run_acp_ws(socket, state, takeover))
        .into_response()
}

async fn run_acp_ws(mut socket: WebSocket, state: WebServerState, takeover: bool) {
    let gen_at_connect = state
        .workspace_gen
        .load(std::sync::atomic::Ordering::SeqCst);
    // 注意：不能把 `state.acp_config.lock().await.take()` 直接作为 match 待决项——
    // 其临时 MutexGuard 会存活到整个 match 表达式结束，导致 takeover 分支的
    // 轮询循环死锁（重入同一把锁）。先绑定到局部变量，guard 在 let 语句结束即释放。
    let slot = state.acp_config.lock().await.take();
    let config = match slot {
        Some(config) => config,
        None if takeover => {
            // 强制接管。先停用旧连接的收尾取消（防其 teardown 双取消/误杀本连接
            // 之后启动的 prompt），再显式取消其旧 prompt：任务收尾后释放 transport
            // Arc → 旧 socket 关闭 → 旧 server 的 recv() 返回 None → 自然退出（保留
            // 写回），而非硬杀丢收尾。abort 仅作宽限超时后的兜底。
            state.disarm_prev_connection().await;
            tracing::info!("ACP WebSocket takeover requested: cancelling in-flight prompts");
            let inflight = state.registry.cancel_all_inflight().await;
            tracing::info!(count = inflight, "takeover: cancelled in-flight prompts");

            // 宽限窗口等待旧 server 自然退出；无在途工作时宽限为 0 → 首个循环即
            // abort（行为与现状一致，无额外延迟）。abort 放在循环内执行：覆盖
            // "槽位已消费但 active_conn 尚未登记"的微小竞态窗口（run_acp_ws 中
            // spawn 与 active_conn 赋值之间），否则该窗口内接管的连接会永久轮询
            // 空转（对已 abort 的句柄重复 abort 是安全的 no-op）。
            let deadline = std::time::Instant::now()
                + if inflight == 0 {
                    std::time::Duration::ZERO
                } else {
                    TAKEOVER_GRACE
                };
            // 配置槽位等待的兜底 deadline：并发接管竞争时槽位可能被别的接管连接
            // 消费且迟迟不归还（归还发生在旧连接断开时），若无此 deadline 败者会
            // 无限轮询空转（见 review A5）。超时即发 busy 通知并放弃接管。
            let config_deadline =
                std::time::Instant::now() + TAKEOVER_GRACE + std::time::Duration::from_secs(5);
            loop {
                {
                    let mut guard = state.active_conn.lock().await;
                    if let Some(handle) = guard.take() {
                        if !handle.is_finished() && std::time::Instant::now() < deadline {
                            *guard = Some(handle); // 还在宽限内：放回继续等
                        } else {
                            if !handle.is_finished() {
                                handle.abort();
                                tracing::warn!("takeover: grace expired, aborted old connection");
                            }
                            // handle 已结束或已 abort → 清空
                        }
                    }
                }
                if let Some(config) = state.acp_config.lock().await.take() {
                    break config;
                }
                if std::time::Instant::now() > config_deadline {
                    tracing::warn!("takeover: config slot not returned within deadline; giving up");
                    let frame = serde_json::json!({
                        "method": "session/busy",
                        "params": { "message": "接管竞争超时，请重试" }
                    });
                    let _ = socket.send(WsMessage::Text(frame.to_string())).await;
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        }
        None => {
            // 被其他客户端占用：发送 JSON 通知 `session/busy`（前端弹接管确认框）后关闭。
            // 此前是纯文本 "busy: ..." 帧，前端 JSON.parse 失败被静默丢弃 → 用户无感知。
            let mut socket = socket;
            let frame = serde_json::json!({
                "method": "session/busy",
                "params": { "message": "当前 Web 会话已被其他客户端占用" }
            });
            let _ = socket.send(WsMessage::Text(frame.to_string())).await;
            tracing::info!("ACP WebSocket connection rejected: busy (occupied by another client)");
            return;
        }
    };

    tracing::info!("ACP WebSocket connection established");
    let transport = WsAcpTransport::new(socket, state.ws_ping_interval);
    let cancel_on_close = Arc::new(std::sync::atomic::AtomicBool::new(true));
    // 登记本连接前先停用旧连接（若有）的收尾取消：旧连接 teardown 若再全局
    // cancel_all_inflight，会误杀本连接（重连/接管）刚启动的在途 prompt。
    state.disarm_prev_connection().await;
    let task = tokio::spawn(run_acp_server(
        Arc::new(transport),
        config.clone(),
        state.registry.clone(),
        cancel_on_close.clone(),
    ));
    let task_id = task.id();
    *state.active_conn.lock().await = Some(task.abort_handle());
    *state.active_cancel.lock().await = Some(cancel_on_close);
    // 等待连接关闭或被 takeover abort（aborted 时 task.await 返回 Err，仍走下方 cleanup）
    let _ = task.await;
    tracing::info!("ACP WebSocket connection closed");
    // 仅当自己仍是当前活跃连接时才清空句柄：避免误清接管者刚设置的句柄
    {
        let mut guard = state.active_conn.lock().await;
        if guard.as_ref().map(|h| h.id() == task_id).unwrap_or(false) {
            *guard = None;
        }
    }
    // 归还单连接槽位：连接断开（刷新/断线/被接管）后归还配置，前端 3s 自动重连可恢复。
    // 仅当 ①槽位为空 且 ②本连接生命周期内未发生 workspace/open 切换（代数未变）
    // 时才归还——否则会覆盖 workspace/open 刚写入的新 config（clobber）。
    {
        let mut slot = state.acp_config.lock().await;
        if slot.is_none()
            && state
                .workspace_gen
                .load(std::sync::atomic::Ordering::SeqCst)
                == gen_at_connect
        {
            *slot = Some(config);
        }
    }
}

/// 为单个工作目录构建完整的 web 会话服务器状态。
///
/// 独立 web 模式（`peri web --client`）与 daemon 模式（每个 `/sessions/{id}`
/// 一份）共用：校验并规范化 cwd → 装配 [`AcpServerConfig`] → 建 [`WebServerState`]
/// → 注入 workspace 切换能力 → 写入配置槽位。
pub async fn build_workspace_server(cwd: String) -> anyhow::Result<WebServerState> {
    // canonicalize 启动 cwd：workspace/list_dirs.current / workspace/open 返回
    // canonical 路径，前端按精确字符串过滤——symlink cwd（macOS /Users 等）下
    // 未规范化会导致「启动时创建的会话」在列表里消失（review C3）。
    let cwd = std::fs::canonicalize(&cwd)
        .unwrap_or_else(|_| std::path::PathBuf::from(&cwd))
        .to_string_lossy()
        .into_owned();
    let mut acp_config = crate::acp_stdio::build_web_acp_config(cwd.clone()).await?;

    let state = WebServerState {
        acp_config: Arc::new(tokio::sync::Mutex::new(None)),
        active_conn: Arc::new(tokio::sync::Mutex::new(None)),
        active_cancel: Arc::new(tokio::sync::Mutex::new(None)),
        registry: SessionRegistry::default(),
        ws_ping_interval: WS_PING_INTERVAL,
        pty: peri_web_pty::session_state::SessionState::new(Some(cwd.clone()), None),
        workspace_gen: Arc::new(std::sync::atomic::AtomicU64::new(0)),
    };

    // 装配 web 层切换能力（switcher 持有 state 克隆；重建的新 config 同样带 switcher）
    acp_config.workspace_switch = Some(Arc::new(WebWorkspaceSwitcher {
        state: state.clone(),
    }));
    *state.acp_config.lock().await = Some(acp_config);

    Ok(state)
}

/// 独立 web 模式的 SPA 路由（`/` + `/ws/acp` + `/ws/pty`）。
///
/// daemon 模式不调用本函数（其 `/sessions/{id}/*` 路由在 daemon 模块内按 id 查表）。
fn build_workspace_router(state: WebServerState) -> Router {
    // /ws/pty 复用 peri-web-pty 的既有 handler（多分屏/UTF-8 残字节缓冲已解决）
    let pty_router = Router::new()
        .route("/ws/pty", get(peri_web_pty::ws_handler::ws_handler))
        .with_state(state.pty.clone());

    Router::new()
        .route("/", get(index))
        .route("/xterm/xterm.js", get(xterm_js))
        .route("/xterm/xterm.css", get(xterm_css))
        .route("/xterm/addon-fit.js", get(xterm_addon_fit))
        .route("/ws/acp", get(handle_ws_acp))
        .with_state(state)
        .merge(pty_router)
}

/// 启动 Web 客户端服务（`peri web --client`）。
///
/// 复用 stdio 初始化装配 [`AcpServerConfig`]，失败即快速退出（无 provider 时
/// 与 `peri acp` 行为一致）。
pub async fn run_web_server(cwd: String, host: String, port: u16) -> anyhow::Result<()> {
    let state = build_workspace_server(cwd).await?;
    let app = build_workspace_router(state);

    let addr = format!("{host}:{port}");
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|e| anyhow::anyhow!("failed to bind {addr}: {e}"))?;
    let actual_port = listener.local_addr()?.port();
    let url = format!("http://localhost:{actual_port}");
    tracing::info!("Web client server: {url}");
    println!("Peri Web client listening: {url}");
    // `peri web --client`：自动打开系统默认浏览器（与纯 PTY 模式的 open_browser 一致）。
    peri_web_pty::open_browser(&url);

    // 优雅关闭：Ctrl-C 时先停止接受连接，让已建立的 WS 连接走 run_acp_server 收尾
    // （取消在途 prompt），而非硬杀丢清理。
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::acp_server::SessionQueueStore;
    use peri_agent::agent::AgentCancellationToken;

    /// 通过内存双 channel 模拟 WS，验证 WsAcpTransport 帧模型与
    /// `IncomingMessage` serde 解析（请求/响应/通知）。
    #[test]
    fn test_incoming_message_serde_roundtrip() {
        // Request
        let req = IncomingMessage::Request {
            id: RequestId::Number(1),
            method: "session/new".to_string(),
            params: serde_json::json!({ "cwd": "/tmp" }),
        };
        let json = serde_json::to_string(&req).unwrap();
        let parsed: IncomingMessage = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            parsed,
            IncomingMessage::Request { method, .. } if method == "session/new"
        ));

        // Notification
        let notif = IncomingMessage::Notification {
            method: "session/cancel".to_string(),
            params: serde_json::json!({}),
        };
        let json = serde_json::to_string(&notif).unwrap();
        let parsed: IncomingMessage = serde_json::from_str(&json).unwrap();
        assert!(matches!(parsed, IncomingMessage::Notification { .. }));

        // Response 成功帧：必须是 `{id,result}`，不是 serde 的 `{"Ok":..}`
        let ok = IncomingMessage::Response {
            id: RequestId::Number(2),
            result: Ok(serde_json::json!({ "ok": true })),
        };
        let json = serde_json::to_string(&ok).unwrap();
        assert_eq!(json, r#"{"id":2,"result":{"ok":true}}"#);
        assert!(matches!(
            serde_json::from_str::<IncomingMessage>(&json).unwrap(),
            IncomingMessage::Response { result: Ok(_), .. }
        ));

        // Response 失败帧：必须是 `{id,error}`
        let err = IncomingMessage::Response {
            id: RequestId::Number(3),
            result: Err(AcpError::new(-32603, "boom")),
        };
        let json = serde_json::to_string(&err).unwrap();
        assert_eq!(json, r#"{"id":3,"error":{"code":-32603,"message":"boom"}}"#);
        assert!(matches!(
            serde_json::from_str::<IncomingMessage>(&json).unwrap(),
            IncomingMessage::Response { result: Err(_), .. }
        ));
    }

    // ═══════════ 多客户端占用 + 强制接管 集成测试 ═══════════
    // 复现用户报障：B 连接命中 busy → 以 ?takeover=1 强占后 session/list 返回空列表。
    // 根因：match 待决项临时 MutexGuard 存活至整个 match 结束，takeover 分支的
    // 轮询循环重入同一把锁死锁 → 新连接从未启动 ACP server，session/list 无应答。
    // 断言：接管连接必须返回完整持久化会话列表（session/list 读 thread_store）。

    use tokio_tungstenite::tungstenite::Message as TWsMessage;

    async fn ws_send_rpc<S>(
        ws: &mut S,
        method: &str,
        params: serde_json::Value,
    ) -> serde_json::Value
    where
        S: futures_util::Stream<Item = Result<TWsMessage, tokio_tungstenite::tungstenite::Error>>
            + futures_util::Sink<TWsMessage, Error = tokio_tungstenite::tungstenite::Error>
            + Unpin,
    {
        use futures_util::SinkExt as _;
        static NEXT_ID: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(100);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        ws.send(TWsMessage::Text(
            serde_json::json!({ "id": id, "method": method, "params": params })
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        loop {
            match ws.next().await {
                Some(Ok(TWsMessage::Text(t))) => {
                    let v: serde_json::Value = serde_json::from_str(&t).unwrap();
                    if v.get("id").and_then(|x| x.as_i64()) == Some(id) {
                        return v;
                    }
                }
                Some(Ok(_)) => continue,
                _ => panic!("ws closed before response to {method}"),
            }
        }
    }

    async fn ws_read_text<S>(ws: &mut S) -> Option<serde_json::Value>
    where
        S: futures_util::Stream<Item = Result<TWsMessage, tokio_tungstenite::tungstenite::Error>>
            + Unpin,
    {
        loop {
            match ws.next().await {
                Some(Ok(TWsMessage::Text(t))) => return serde_json::from_str(&t).ok(),
                Some(Ok(_)) => continue,
                _ => return None,
            }
        }
    }

    fn ws_sessions_count(resp: &serde_json::Value) -> usize {
        // JSON-RPC 响应 = {id, result:{sessions:[...]}}；rpc result 即 result 字段
        resp["result"]["sessions"]
            .as_array()
            .map(|v| v.len())
            .unwrap_or(0)
    }

    #[tokio::test]
    async fn test_busy_then_takeover_returns_full_session_list() {
        use std::collections::BTreeMap;
        use std::sync::Arc;

        use peri_acp::provider::{PeriConfig, ProviderConfig, ProviderModels};
        use peri_agent::thread::{FilesystemThreadStore, ThreadMeta, ThreadStore};
        use peri_middlewares::hitl::shared_mode::{PermissionMode, SharedPermissionMode};

        // ── 装配：config + thread_store 预置 1 个持久化会话 ──
        let tmp = tempfile::TempDir::new().unwrap();
        let store: Arc<dyn ThreadStore> =
            Arc::new(FilesystemThreadStore::new(tmp.path().join("threads")));
        let mut meta = ThreadMeta::new("/tmp");
        meta.title = Some("seed-会话".to_string());
        meta.message_count = 1;
        store.create_thread(meta).await.unwrap();

        let provider_cfg = ProviderConfig {
            id: "p1".into(),
            provider_type: "openai".into(),
            api_key: "sk-test".into(),
            models: ProviderModels {
                sonnet: "gpt-4o".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut peri_config = PeriConfig::default();
        peri_config.config.active_alias = "sonnet".to_string();
        peri_config.config.providers = vec![provider_cfg];
        let provider = crate::app::agent::LlmProvider::from_config(&peri_config).unwrap();
        let session_manager = peri_acp::session::SessionManager::new(
            store.clone(),
            provider.clone(),
            Arc::new(peri_config.clone()),
            SharedPermissionMode::new(PermissionMode::Bypass),
            None,
            None,
        );
        let acp_config = AcpServerConfig {
            provider: Arc::new(parking_lot::RwLock::new(provider)),
            peri_config: Arc::new(parking_lot::RwLock::new(peri_config)),
            permission_mode: SharedPermissionMode::new(PermissionMode::Bypass),
            cron_scheduler: None,
            mcp_pool: None,
            channel_state: None,
            plugin_skill_roots: Vec::new(),
            plugin_agent_dirs: Vec::new(),
            plugin_hooks: Vec::new(),
            plugin_loaded: Vec::new(),
            hook_groups: Vec::new(),
            plugin_lsp_servers: Vec::new(),
            tool_search_index: Arc::new(peri_middlewares::tool_search::ToolSearchIndex::new()),
            shared_tools: Arc::new(parking_lot::RwLock::new(BTreeMap::new())),
            thread_store: store,
            queue_store: Arc::new(SessionQueueStore::new(
                std::env::temp_dir().join("peri-queue-test"),
            )),
            langfuse_session: None,
            config_path: tmp.path().join("test_config.json"),
            session_manager,
            active_cwd: "/tmp".to_string(),
            workspace_switch: None,
        };

        // ── 启动 axum 服务 ──
        let state = WebServerState {
            acp_config: Arc::new(tokio::sync::Mutex::new(Some(acp_config))),
            active_conn: Arc::new(tokio::sync::Mutex::new(None)),
            active_cancel: Arc::new(tokio::sync::Mutex::new(None)),
            registry: SessionRegistry::default(),
            ws_ping_interval: WS_PING_INTERVAL,
            pty: peri_web_pty::session_state::SessionState::new(None, None),
            workspace_gen: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };
        let app = Router::new()
            .route("/ws/acp", get(handle_ws_acp))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // axum 0.7.9 的 Serve 实现 IntoFuture 而非 Future，需包一层 async block
        tokio::spawn(async move { axum::serve(listener, app).await });

        let base = format!("ws://{addr}/ws/acp");

        // ── 客户端 A：正常连接，session/list 应返回 1 个会话 ──
        let (mut ws_a, _) = tokio_tungstenite::connect_async(&base).await.unwrap();
        let list_a = ws_send_rpc(
            &mut ws_a,
            "session/list",
            serde_json::json!({ "includeHidden": true }),
        )
        .await;
        assert_eq!(ws_sessions_count(&list_a), 1, "客户端 A 应看到预置会话");

        // ── 客户端 B：普通连接 → 命中 busy，收到 session/busy 通知 ──
        let (mut ws_b, _) = tokio_tungstenite::connect_async(&base).await.unwrap();
        let busy = ws_read_text(&mut ws_b)
            .await
            .expect("B 应收到 session/busy 通知");
        assert_eq!(busy["method"].as_str(), Some("session/busy"));

        // ── 客户端 B：?takeover=1 强制接管 → session/list 必须返回完整列表 ──
        let url_t = format!("{base}?takeover=1");
        let (mut ws_t, _) = tokio_tungstenite::connect_async(&url_t).await.unwrap();
        let list_t = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            ws_send_rpc(
                &mut ws_t,
                "session/list",
                serde_json::json!({ "includeHidden": true }),
            ),
        )
        .await
        .expect("接管后 session/list 应得到响应（10s 内）");
        assert_eq!(
            ws_sessions_count(&list_t),
            1,
            "强行接管后 session/list 必须返回完整会话列表（回归：接管后列表为空）"
        );
    }

    /// 启动测试 axum 服务器（装配对齐 `test_busy_then_takeover`，并装配
    /// 可切换的工作区：`build_test_acp_config` 基础上替换 config_path 标记切换）。
    async fn spawn_test_server(
        tmp: &tempfile::TempDir,
        ping_interval: std::time::Duration,
        registry: SessionRegistry,
    ) -> (String, WebServerState) {
        let mut acp_config = build_test_acp_config(tmp).await;
        acp_config.active_cwd = "/tmp".to_string();
        // 先构造 state 占位（switcher 需要 state），再回填 workspace_switch
        let state = WebServerState {
            acp_config: Arc::new(tokio::sync::Mutex::new(Some(acp_config))),
            active_conn: Arc::new(tokio::sync::Mutex::new(None)),
            active_cancel: Arc::new(tokio::sync::Mutex::new(None)),
            registry,
            ws_ping_interval: ping_interval,
            pty: peri_web_pty::session_state::SessionState::new(None, None),
            workspace_gen: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };
        // 装配可切换的测试配置：workspace/open 切换时重建为轻量 config 并标记 config_path
        {
            let mut slot = state.acp_config.lock().await;
            if let Some(cfg) = slot.as_mut() {
                let state_for_switch = state.clone();
                let tmp_path = tmp.path().to_path_buf();
                cfg.workspace_switch = Some(Arc::new(TestWorkspaceSwitcher {
                    state: state_for_switch,
                    tmp_path,
                }));
            }
        }
        let app = Router::new()
            .route("/ws/acp", get(handle_ws_acp))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // axum 0.7.9 的 Serve 实现 IntoFuture 而非 Future，需包一层 async block
        tokio::spawn(async move { axum::serve(listener, app).await });

        let base = format!("ws://{addr}/ws/acp");
        (base, state)
    }

    /// 测试用工作区切换器：与 `WebWorkspaceSwitcher` 逻辑一致，但重建用轻量
    /// `build_test_acp_config_at`（不依赖真实 provider/MCP），并以 config_path
    /// 标记切换后的新 config（供测试断言）。
    struct TestWorkspaceSwitcher {
        state: WebServerState,
        tmp_path: std::path::PathBuf,
    }

    #[async_trait::async_trait]
    impl crate::acp_server::WorkspaceSwitch for TestWorkspaceSwitcher {
        async fn switch(&self, cwd: &str) -> Result<serde_json::Value, AcpError> {
            let path = std::path::Path::new(cwd);
            let canonical = path
                .canonicalize()
                .map_err(|_| AcpError::new(-32602, format!("directory not found: {cwd}")))?;
            if !canonical.is_dir() {
                return Err(AcpError::new(-32602, format!("not a directory: {cwd}")));
            }
            let canonical_str = canonical.to_string_lossy().to_string();

            self.state.registry.cancel_all_inflight().await;

            // 切换后的线程库目录：固定复用 tmp_path/switched_threads（持久存活，
            // 避免 TempDir 被 Drop 导致 FilesystemThreadStore 失效）
            let switched_base = self.tmp_path.join("switched");
            std::fs::create_dir_all(&switched_base).unwrap();
            let mut new_config = build_test_acp_config_at(&switched_base).await;
            new_config.config_path = self.tmp_path.join("switched_test_config.json");
            new_config.active_cwd = canonical_str.clone();
            new_config.workspace_switch = Some(Arc::new(TestWorkspaceSwitcher {
                state: self.state.clone(),
                tmp_path: self.tmp_path.clone(),
            }));

            *self.state.acp_config.lock().await = Some(new_config);
            self.state
                .workspace_gen
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);

            Ok(serde_json::json!({ "ok": true, "cwd": canonical_str, "reconnect": true }))
        }
    }

    /// workspace/open 切换目录：响应 ok+reconnect，重连后新 config 生效；
    /// 旧连接断开不得用旧 config 覆盖槽位（clobber 防护）。
    #[tokio::test]
    async fn test_workspace_open_切换目录并防clobber() {
        let tmp = tempfile::TempDir::new().unwrap();
        let sub = tmp.path().join("switched");
        std::fs::create_dir_all(&sub).unwrap();

        let (base, state) =
            spawn_test_server(&tmp, WS_PING_INTERVAL, SessionRegistry::default()).await;

        // 1) 客户端 A 连接
        let (mut ws_a, _) = tokio_tungstenite::connect_async(&base).await.unwrap();

        // 2) workspace/open → 切换
        let open_resp = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            ws_send_rpc(
                &mut ws_a,
                "workspace/open",
                serde_json::json!({ "cwd": sub.to_string_lossy().to_string() }),
            ),
        )
        .await
        .expect("workspace/open 应得到响应（10s 内）");
        assert_eq!(open_resp["result"]["ok"], true);
        assert_eq!(open_resp["result"]["reconnect"], true);

        // 3) 槽位已写入新 config（config_path 指向切换后路径，见 Step 3 的测试重建 fn）
        let slot = state.acp_config.lock().await.clone();
        assert!(
            slot.as_ref()
                .map(|c| c.config_path.ends_with("switched_test_config.json"))
                .unwrap_or(false),
            "切换后槽位应持有新 config"
        );

        // 4) 断开 A → 归还逻辑不得用旧 config 覆盖槽位。
        //    先等 A 的 teardown（active_conn 清空）真正跑完，再断言槽位未被 clobber：
        //    否则若切换后 config 已在槽位，轮询第一次就 break，测试观察不到归还路径。
        drop(ws_a);
        let teardown_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if state.active_conn.lock().await.is_none() {
                break;
            }
            assert!(
                std::time::Instant::now() < teardown_deadline,
                "A 的 teardown 应在 5s 内完成（active_conn 清空）"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        let slot_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let still_new = state
                .acp_config
                .lock()
                .await
                .as_ref()
                .map(|c| c.config_path.ends_with("switched_test_config.json"))
                .unwrap_or(false);
            if still_new {
                break;
            }
            assert!(
                std::time::Instant::now() < slot_deadline,
                "A 断开后槽位应仍持有新 config（未被旧 config clobber）"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        // 5) 客户端 B 重连：新 config 下 session/list 正常
        let (mut ws_b, _) = tokio_tungstenite::connect_async(&base).await.unwrap();
        let list = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            ws_send_rpc(
                &mut ws_b,
                "session/list",
                serde_json::json!({ "includeHidden": true }),
            ),
        )
        .await
        .expect("重连后 session/list 应得到响应");
        assert!(list["result"].is_object());
    }

    /// workspace/open 目录不存在 → 错误，槽位不变，连接不关闭。
    #[tokio::test]
    async fn test_workspace_open_目录不存在报错() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (base, state) =
            spawn_test_server(&tmp, WS_PING_INTERVAL, SessionRegistry::default()).await;

        let (mut ws, _) = tokio_tungstenite::connect_async(&base).await.unwrap();
        let resp = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            ws_send_rpc(
                &mut ws,
                "workspace/open",
                serde_json::json!({ "cwd": "/definitely/not/a/real/dir-xyz" }),
            ),
        )
        .await
        .expect("应得到错误响应（10s 内）");
        assert!(resp["error"].is_object(), "目录不存在应返回错误: {resp}");

        // 切换失败：槽位仍为空（config 在连接建立时被 take 出槽位，web/mod.rs:259；
        // 若切换成功则会被写回 Some(new config)）——此处应仍为 None。
        let slot = state.acp_config.lock().await.clone();
        assert!(
            slot.is_none(),
            "切换失败后槽位不应写入新 config（应为 None）"
        );

        // 连接未关闭：仍可在同一连接上继续 session/list（失败不得断开/重连）
        let list = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            ws_send_rpc(
                &mut ws,
                "session/list",
                serde_json::json!({ "includeHidden": true }),
            ),
        )
        .await
        .expect("失败后连接应仍可用（session/list 应得到响应）");
        assert!(list["result"].is_object());

        // workspace_gen 代数未变（未发生切换）
        assert_eq!(
            state
                .workspace_gen
                .load(std::sync::atomic::Ordering::SeqCst),
            0,
            "切换失败后代数应为 0"
        );
    }

    /// 构建测试用 `AcpServerConfig`（thread_store 预置 1 个持久化会话）。
    /// 供 HTTP 集成测试与白盒 `run_acp_server` 测试复用。
    async fn build_test_acp_config(tmp: &tempfile::TempDir) -> AcpServerConfig {
        build_test_acp_config_at(&tmp.path().join("threads")).await
    }

    /// 底层实现：以指定线程库目录构建测试配置（不预置会话）。
    /// 供测试 switcher 为切换后的目录重建轻量 config。
    async fn build_test_acp_config_at(threads_dir: &std::path::Path) -> AcpServerConfig {
        use std::collections::BTreeMap;
        use std::sync::Arc;

        use peri_acp::provider::{PeriConfig, ProviderConfig, ProviderModels};
        use peri_agent::thread::{FilesystemThreadStore, ThreadMeta, ThreadStore};
        use peri_middlewares::hitl::shared_mode::{PermissionMode, SharedPermissionMode};

        let store: Arc<dyn ThreadStore> =
            Arc::new(FilesystemThreadStore::new(threads_dir.to_path_buf()));
        let mut meta = ThreadMeta::new("/tmp");
        meta.title = Some("seed-会话".to_string());
        meta.message_count = 1;
        store.create_thread(meta).await.unwrap();

        let provider_cfg = ProviderConfig {
            id: "p1".into(),
            provider_type: "openai".into(),
            api_key: "sk-test".into(),
            models: ProviderModels {
                sonnet: "gpt-4o".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut peri_config = PeriConfig::default();
        peri_config.config.active_alias = "sonnet".to_string();
        peri_config.config.providers = vec![provider_cfg];
        let provider = crate::app::agent::LlmProvider::from_config(&peri_config).unwrap();
        let session_manager = peri_acp::session::SessionManager::new(
            store.clone(),
            provider.clone(),
            Arc::new(peri_config.clone()),
            SharedPermissionMode::new(PermissionMode::Bypass),
            None,
            None,
        );
        AcpServerConfig {
            provider: Arc::new(parking_lot::RwLock::new(provider)),
            peri_config: Arc::new(parking_lot::RwLock::new(peri_config)),
            permission_mode: SharedPermissionMode::new(PermissionMode::Bypass),
            cron_scheduler: None,
            mcp_pool: None,
            channel_state: None,
            plugin_skill_roots: Vec::new(),
            plugin_agent_dirs: Vec::new(),
            plugin_hooks: Vec::new(),
            plugin_loaded: Vec::new(),
            hook_groups: Vec::new(),
            plugin_lsp_servers: Vec::new(),
            tool_search_index: Arc::new(peri_middlewares::tool_search::ToolSearchIndex::new()),
            shared_tools: Arc::new(parking_lot::RwLock::new(BTreeMap::new())),
            thread_store: store,
            queue_store: Arc::new(SessionQueueStore::new(
                std::env::temp_dir().join("peri-queue-test"),
            )),
            langfuse_session: None,
            config_path: threads_dir.join("test_config.json"),
            session_manager,
            active_cwd: "/tmp".to_string(),
            workspace_switch: None,
        }
    }

    #[tokio::test]
    async fn test_keepalive_ping_sent() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (base, _state) = spawn_test_server(
            &tmp,
            std::time::Duration::from_millis(100),
            SessionRegistry::default(),
        )
        .await;

        let (mut ws, _) = tokio_tungstenite::connect_async(&base).await.unwrap();
        // 2s 内应收到至少一个服务端 keepalive Ping 帧（tungstenite 客户端会
        // 收到 Message::Ping 并自动回 pong）。
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut saw_ping = false;
        while std::time::Instant::now() < deadline {
            match tokio::time::timeout(std::time::Duration::from_millis(500), ws.next()).await {
                Ok(Some(Ok(TWsMessage::Ping(_)))) => {
                    saw_ping = true;
                    break;
                }
                Ok(Some(Ok(_))) => continue,
                Ok(Some(Err(_))) | Ok(None) => panic!("ws closed before keepalive ping"),
                Err(_) => continue,
            }
        }
        assert!(saw_ping, "应在短窗口内收到服务端 keepalive Ping");
    }

    #[tokio::test]
    async fn test_takeover_cancels_inflight_prompt() {
        use crate::acp_server::make_session_state_with_cancel;

        let tmp = tempfile::TempDir::new().unwrap();
        let token = AgentCancellationToken::new();
        let registry = SessionRegistry::default();
        registry.sessions.lock().await.insert(
            "seed-sid".to_string(),
            make_session_state_with_cancel("seed-sid", token.clone()),
        );
        let (base, _state) = spawn_test_server(&tmp, WS_PING_INTERVAL, registry).await;

        // 客户端 A：正常连接（占用槽位，spawn 服务端）
        let (mut ws_a, _) = tokio_tungstenite::connect_async(&base).await.unwrap();
        let _ = ws_send_rpc(
            &mut ws_a,
            "session/list",
            serde_json::json!({ "includeHidden": true }),
        )
        .await;

        // 客户端 B：?takeover=1 强制接管（预置 token 使宽限生效）
        let url_t = format!("{base}?takeover=1");
        let (mut ws_t, _) = tokio_tungstenite::connect_async(&url_t).await.unwrap();
        let list_t = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            ws_send_rpc(
                &mut ws_t,
                "session/list",
                serde_json::json!({ "includeHidden": true }),
            ),
        )
        .await
        .expect("接管后 session/list 应得到响应（10s 内）");
        assert_eq!(ws_sessions_count(&list_t), 1, "接管后应看到预置会话");

        // 断言：在途 prompt 被协作式取消，而非孤儿化
        assert!(
            token.is_cancelled(),
            "takeover 应取消在途 prompt 而非孤儿化"
        );
    }

    /// 最小传输 stub：`recv()` 立即返回 None（模拟已断开的连接）。
    struct ClosedTransport;

    #[async_trait::async_trait]
    impl peri_acp::transport::AcpTransport for ClosedTransport {
        async fn send_request(
            &self,
            _method: &str,
            _params: serde_json::Value,
        ) -> Result<serde_json::Value, peri_acp::transport::types::AcpError> {
            Err(peri_acp::transport::types::AcpError::new(-32000, "closed"))
        }
        async fn send_notification(
            &self,
            _method: &str,
            _params: serde_json::Value,
        ) -> Result<(), peri_acp::transport::types::AcpError> {
            Ok(())
        }
        async fn recv(&self) -> Option<peri_acp::transport::types::IncomingMessage> {
            None // 立即断开 → run_acp_server 循环退出
        }
        async fn send_response(
            &self,
            _id: peri_acp::transport::types::RequestId,
            _result: Result<serde_json::Value, peri_acp::transport::types::AcpError>,
        ) -> Result<(), peri_acp::transport::types::AcpError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_disconnect_cancels_inflight_prompts() {
        use crate::acp_server::make_session_state_with_cancel;

        let tmp = tempfile::TempDir::new().unwrap();
        let acp_config = build_test_acp_config(&tmp).await;
        let token = AgentCancellationToken::new();
        let registry = SessionRegistry::default();
        registry.sessions.lock().await.insert(
            "seed-sid".to_string(),
            make_session_state_with_cancel("seed-sid", token.clone()),
        );

        // 直接驱动 run_acp_server（不经 HTTP）：连接即刻断开 → 循环退出 → 清理。
        // 单连接测试：cancel_on_close 恒为 true，断线即取消（语义与修复前一致）。
        run_acp_server(
            Arc::new(ClosedTransport),
            acp_config,
            registry.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
        )
        .await;

        assert!(
            token.is_cancelled(),
            "断线清理应取消在途 prompt（防孤儿化）"
        );
        assert!(
            registry.sessions.lock().await.contains_key("seed-sid"),
            "会话状态应保留供重连复用"
        );
    }

    #[tokio::test]
    async fn test_disarm_prev_connection_skips_global_cancel() {
        use crate::acp_server::make_session_state_with_cancel;

        let tmp = tempfile::TempDir::new().unwrap();
        let acp_config = build_test_acp_config(&tmp).await;
        let token = AgentCancellationToken::new();
        let registry = SessionRegistry::default();
        registry.sessions.lock().await.insert(
            "seed-sid".to_string(),
            make_session_state_with_cancel("seed-sid", token.clone()),
        );

        // 模拟"已被新连接接管/替换"：新连接登记时把旧连接的 cancel_on_close
        // 置 false。旧连接断开收尾不得再全局取消——registry 里共享的在途
        // prompt 可能属于新连接（回归：旧连接 teardown 误杀新连接 prompt）。
        run_acp_server(
            Arc::new(ClosedTransport),
            acp_config,
            registry.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await;

        assert!(
            !token.is_cancelled(),
            "被接管后旧连接收尾不得全局取消在途 prompt"
        );
        assert!(
            registry.sessions.lock().await.contains_key("seed-sid"),
            "会话状态应保留供重连复用"
        );
    }

    #[tokio::test]
    async fn test_reconnect_reuses_session_state() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (base, state) =
            spawn_test_server(&tmp, WS_PING_INTERVAL, SessionRegistry::default()).await;

        // 1) 客户端 A：session/new → sid
        let (mut ws_a, _) = tokio_tungstenite::connect_async(&base).await.unwrap();
        let new_resp = ws_send_rpc(
            &mut ws_a,
            "session/new",
            serde_json::json!({ "cwd": "/tmp" }),
        )
        .await;
        let sid = new_resp["result"]["sessionId"]
            .as_str()
            .expect("session/new 应返回 sessionId")
            .to_string();

        // 2) 断开 A（模拟刷新/断线），并等待旧 server 退出、归还单连接槽位
        drop(ws_a);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while state.acp_config.lock().await.is_none() && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        // 3) 白盒断言：断线未销毁会话状态（进程级 SessionRegistry 存活）
        assert!(
            state.registry.sessions.lock().await.contains_key(&sid),
            "断线后会话状态应保留在进程级注册表中"
        );

        // 4) 客户端 A2 重连：session/load 复用同一份会话（而非 session/new 重建）
        let (mut ws_a2, _) = tokio_tungstenite::connect_async(&base).await.unwrap();
        let load_resp = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            ws_send_rpc(
                &mut ws_a2,
                "session/load",
                serde_json::json!({ "sessionId": sid }),
            ),
        )
        .await
        .expect("session/load 应得到响应（10s 内）");
        assert!(
            load_resp["result"].is_object(),
            "重连后 session/load 应成功恢复会话"
        );
        // 5) load 后会话仍唯一（未因重连新建重复会话）
        assert_eq!(
            state.registry.sessions.lock().await.len(),
            1,
            "重连后注册表不应出现重复会话"
        );
    }
}
