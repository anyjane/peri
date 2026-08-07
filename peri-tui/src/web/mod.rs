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
//! 多客户端占用与强制接管：第二个连接命中 busy 时，服务端发送 JSON 通知
//! `session/busy` 后关闭连接；前端弹确认框，用户确认后以 `?takeover=1`
//! 重连。takeover 连接会 abort 当前活跃连接的任务（`WebServerState.active_conn`）
//! 并等待槽位释放后接管；`WsAcpTransport` 的 `Drop` 实现会终止 reader 循环，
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

use crate::acp_server::{AcpServerConfig, run_acp_server};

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
    pub fn new(socket: WebSocket) -> Self {
        let (sink, stream) = socket.split();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<IncomingMessage>();
        let (outbound_tx, outbound_rx) = tokio::sync::mpsc::unbounded_channel::<WsMessage>();
        let router = RequestRouter::new();
        let reader_task = tokio::spawn(reader_loop(stream, tx, router.clone()));
        let sender_task = tokio::spawn(sender_loop(sink, outbound_rx));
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

/// 出站 sender：把 outbound channel 的消息按序写入 WS sink。
/// 客户端消费慢时消息在 channel 排队，服务端管线不被阻塞。
async fn sender_loop(
    mut sink: futures_util::stream::SplitSink<WebSocket, WsMessage>,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<WsMessage>,
) {
    while let Some(msg) = rx.recv().await {
        if sink.send(msg).await.is_err() {
            break; // socket 已关闭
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
        tokio::time::timeout(std::time::Duration::from_secs(30), response_rx)
            .await
            .map_err(|_| {
                AcpError::new(-32000, "ACP request timed out waiting for browser response")
            })?
            .map_err(|_| AcpError::new(-32000, "ACP connection closed before response"))?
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
    /// PTY 状态（复用 peri-web-pty 的 /ws/pty）。
    pub pty: peri_web_pty::session_state::SessionState,
}

/// GET / —— 嵌入的 SPA 入口（Phase 1 骨架，全量前端后续步骤落地）。
async fn index() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        )],
        include_str!("../../web-static/index.html"),
    )
}

/// GET /ws/acp —— ACP JSON-RPC over WebSocket。
async fn handle_ws_acp(
    State(state): State<WebServerState>,
    uri: axum::http::Uri,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    // 前端确认接管后以 `?takeover=1` 重连：槽位被占用时强制踢出旧连接
    let takeover = uri
        .query()
        .map(|q| q.split('&').any(|kv| kv == "takeover=1"))
        .unwrap_or(false);
    ws.on_upgrade(move |socket| run_acp_ws(socket, state, takeover))
}

async fn run_acp_ws(socket: WebSocket, state: WebServerState, takeover: bool) {
    // 注意：不能把 `state.acp_config.lock().await.take()` 直接作为 match 待决项——
    // 其临时 MutexGuard 会存活到整个 match 表达式结束，导致 takeover 分支的
    // 轮询循环死锁（重入同一把锁）。先绑定到局部变量，guard 在 let 语句结束即释放。
    let slot = state.acp_config.lock().await.take();
    let config = match slot {
        Some(config) => config,
        None if takeover => {
            // 强行接管：abort 当前活跃连接（其 cleanup 会归还配置槽位），
            // 轮询等待槽位释放后接管。
            // abort 放在循环内执行：覆盖"槽位已消费但 active_conn 尚未登记"的
            // 微小竞态窗口（run_acp_ws 中 spawn 与 active_conn 赋值之间），
            // 否则该窗口内接管的连接会永久轮询空转（对已 abort 的句柄重复
            // abort 是安全的 no-op）。
            tracing::info!("ACP WebSocket takeover requested: aborting active connection");
            loop {
                if let Some(handle) = state.active_conn.lock().await.take() {
                    handle.abort();
                }
                if let Some(config) = state.acp_config.lock().await.take() {
                    break config;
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
    let transport = WsAcpTransport::new(socket);
    let task = tokio::spawn(run_acp_server(Arc::new(transport), config.clone()));
    let task_id = task.id();
    *state.active_conn.lock().await = Some(task.abort_handle());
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
    // 若不归还，首次连接一旦结束，后续连接永远命中 busy，页面永久"已断开"。
    *state.acp_config.lock().await = Some(config);
}

/// 启动 Web 客户端服务（`peri web --client`）。
///
/// 复用 stdio 初始化装配 [`AcpServerConfig`]，失败即快速退出（无 provider 时
/// 与 `peri acp` 行为一致）。
pub async fn run_web_server(cwd: String, host: String, port: u16) -> anyhow::Result<()> {
    let acp_config = crate::acp_stdio::build_web_acp_config(cwd.clone()).await?;

    let state = WebServerState {
        acp_config: Arc::new(tokio::sync::Mutex::new(Some(acp_config))),
        active_conn: Arc::new(tokio::sync::Mutex::new(None)),
        pty: peri_web_pty::session_state::SessionState::new(Some(cwd), None),
    };

    // /ws/pty 复用 peri-web-pty 的既有 handler（多分屏/UTF-8 残字节缓冲已解决）
    let pty_router = Router::new()
        .route("/ws/pty", get(peri_web_pty::ws_handler::ws_handler))
        .with_state(state.pty.clone());

    let app = Router::new()
        .route("/", get(index))
        .route("/ws/acp", get(handle_ws_acp))
        .with_state(state)
        .merge(pty_router);

    let addr = format!("{host}:{port}");
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|e| anyhow::anyhow!("failed to bind {addr}: {e}"))?;
    let actual_port = listener.local_addr()?.port();
    let url = format!("http://localhost:{actual_port}");
    tracing::info!("Web client server: {url}");
    println!("Peri Web client listening: {url}");

    axum::serve(listener, app).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
            langfuse_session: None,
            config_path: tmp.path().join("test_config.json"),
            session_manager,
        };

        // ── 启动 axum 服务 ──
        let state = WebServerState {
            acp_config: Arc::new(tokio::sync::Mutex::new(Some(acp_config))),
            active_conn: Arc::new(tokio::sync::Mutex::new(None)),
            pty: peri_web_pty::session_state::SessionState::new(None, None),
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
}
