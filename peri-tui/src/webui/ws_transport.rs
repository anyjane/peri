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

/// 将 JSON `Value` id 转为 `RequestId`（数字优先，回退字符串）。
fn to_request_id(v: &Value) -> RequestId {
    if let Some(n) = v.as_i64() {
        RequestId::Number(n)
    } else if let Some(s) = v.as_str() {
        RequestId::String(s.to_string())
    } else {
        RequestId::String(v.to_string())
    }
}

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
                        if let Some(id_num) = id_num {
                            if let Some(tx) = pending_clone.lock().await.remove(&id_num) {
                                let _ = tx.send(result);
                                continue; // consumed internally，不再转发
                            }
                        }
                        let _ = incoming_tx.send(IncomingMessage::Response {
                            id: to_request_id(&id),
                            result,
                        });
                    }
                    // request（客户端发起，等待 server 响应）
                    (Some(id), Some(method)) => {
                        let _ = incoming_tx.send(IncomingMessage::Request {
                            id: to_request_id(&id),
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
            .map_err(|_| AcpError::new(-32603, "Request cancelled"))?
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
