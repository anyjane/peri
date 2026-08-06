//! Web 客户端服务端：axum 承载 ACP JSON-RPC over WebSocket 桥 + PTY + 静态 SPA。
//!
//! 架构（设计文档 `docs/design/web-client-design.md` 模式 A in-process）：
//! 实现 [`AcpTransport`] over WebSocket，复用 `peri-acp` 的 transport 无关
//! ACP server（[`crate::acp_server::run_acp_server`]），与 TUI(mpsc)/stdio
//! 完全同构——所有 handler、session 状态、通知下发零成本复用。
//!
//! MVP 约束：单 ACP 连接（`WebServerState.acp_config` 每次仅被一个连接消费，
//! 连接关闭后归还槽位，前端 3s 自动重连可恢复——否则首次连接一旦结束
//! （刷新/断线）后续连接永远命中 busy）；多标签页为远期扩展。

use std::sync::Arc;

use axum::{
    extract::{
        State,
        ws::{Message as WsMessage, WebSocket, WebSocketUpgrade},
    },
    http::{header, HeaderValue},
    response::IntoResponse,
    routing::get,
    Router,
};
use futures_util::{SinkExt, StreamExt};
use peri_acp::transport::router::RequestRouter;
use peri_acp::transport::types::{AcpError, IncomingMessage, RequestId};
use peri_acp::transport::AcpTransport;

use crate::acp_server::{AcpServerConfig, run_acp_server};

// ─── WsAcpTransport ──────────────────────────────────────────────────────────

/// WebSocket 上的 ACP JSON-RPC 传输。
///
/// 读取侧：spawn 的 reader task 把 WS 文本帧解析为 [`IncomingMessage`]，
/// Response 先经 [`RequestRouter`] 匹配 pending 请求（`send_request` 的响应），
/// 未匹配的再推入 unbounded channel，`recv()` 从 channel 取。发送侧：`send_*`
/// 序列化 JSON-RPC 帧写回 WS sink。
pub struct WsAcpTransport {
    sink: tokio::sync::Mutex<futures_util::stream::SplitSink<WebSocket, WsMessage>>,
    rx: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<IncomingMessage>>,
    /// 服务端发起请求的 pending map（与 mpsc/stdio 传输共用同一套匹配逻辑）。
    router: RequestRouter,
}

impl WsAcpTransport {
    pub fn new(socket: WebSocket) -> Self {
        let (sink, stream) = socket.split();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<IncomingMessage>();
        let router = RequestRouter::new();
        tokio::spawn(reader_loop(stream, tx, router.clone()));
        Self {
            sink: tokio::sync::Mutex::new(sink),
            rx: tokio::sync::Mutex::new(rx),
            router,
        }
    }

    async fn send_frame(&self, frame: &serde_json::Value) -> Result<(), AcpError> {
        let mut sink = self.sink.lock().await;
        sink.send(WsMessage::Text(frame.to_string()))
            .await
            .map_err(|e| AcpError::new(-32000, format!("websocket send failed: {e}")))
    }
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
    /// ACP server 配置（MVP 单连接：首次 `/ws/acp` 消费）。
    pub acp_config: Arc<tokio::sync::Mutex<Option<AcpServerConfig>>>,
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
    ws: WebSocketUpgrade,
    State(state): State<WebServerState>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| run_acp_ws(socket, state))
}

async fn run_acp_ws(socket: WebSocket, state: WebServerState) {
    let Some(config) = state.acp_config.lock().await.take() else {
        let mut socket = socket;
        let _ = socket
            .send(WsMessage::Text(
                "busy: only one ACP connection allowed (MVP)".into(),
            ))
            .await;
        return;
    };

    tracing::info!("ACP WebSocket connection established");
    let transport = WsAcpTransport::new(socket);
    run_acp_server(Arc::new(transport), config.clone()).await;
    tracing::info!("ACP WebSocket connection closed");
    // 归还单连接槽位：连接断开（刷新/断线）后归还配置，前端 3s 自动重连可恢复。
    // 若不归还，首次连接一旦结束，后续连接永远命中 busy，页面永久“已断开”。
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
}
