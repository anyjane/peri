//! WsTransport 端到端测试：真实 axum WS + tokio-tungstenite 客户端。

use std::sync::Arc;

use axum::{
    extract::ws::{WebSocket, WebSocketUpgrade},
    routing::get,
    Router,
};
use futures_util::{SinkExt, StreamExt};
use peri_acp::transport::{
    types::IncomingMessage,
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
            Some(IncomingMessage::Notification { method, .. }) if method == "ping" => {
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
