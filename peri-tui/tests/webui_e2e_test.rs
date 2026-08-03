//! webui 端到端测试：真实 axum server + tokio-tungstenite 客户端。
//!
//! 覆盖：token 登录、cookie 门禁、单客户端、WsTransport ↔ run_acp_server 往返
//! （session/new / session/prompt 错误路径）。LLM provider 指向本地拒绝端口，
//! 完全离线确定性。

use std::{collections::HashMap, sync::Arc};

use futures_util::{SinkExt, StreamExt};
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
        .header("host", addr.to_string())
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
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
    // 服务器在响应前会先推送 available_commands/update 等通知，跳过直至收到 id=1 的响应
    let v = loop {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(20), ws.next())
            .await
            .expect("session/new 应在超时前返回响应")
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(&text_of(msg).unwrap()).unwrap();
        if v.get("id").is_some() {
            break v;
        }
    };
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
    // prompt 执行期间可能有 agent_event/session_update 通知，跳过直至收到 id=2 的响应
    // （失败路径也会返回 JSON-RPC 响应，带超时防挂死）
    let v2 = loop {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(20), ws.next())
            .await
            .expect("session/prompt 应在超时前返回响应")
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(&text_of(msg).unwrap()).unwrap();
        if v.get("id").is_some() {
            break v;
        }
    };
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
    let mut ws1 = connect_ws(addr, &cookie).await.unwrap();
    // 第二个连接被 409 拒绝
    let err = connect_ws(addr, &cookie).await;
    assert!(err.is_err(), "第二个 WS 连接应被拒绝");

    // 关闭第一个连接后，第三个连接应成功（占位释放）
    ws1.close(None).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let mut ws3 = connect_ws(addr, &cookie).await.unwrap();
    ws3.close(None).await.unwrap();
}

/// 优雅关闭：触发 shutdown 后 axum 停止服务、serve 任务（JoinHandle）完成退出 ——
/// 验证 start_server await server_task 的退出路径（生产路径由 SIGINT/SIGTERM 触发同一逻辑；
/// 本测试用显式 trigger 验证机制，避免依赖 OS 信号）。
#[tokio::test]
async fn test_serve_触发优雅关闭后服务器退出() {
    let tmp = tempfile::TempDir::new().unwrap();
    let bundle = make_test_bundle(&tmp);
    let info = serve(
        WebUiConfig {
            port: 0,
            token: Some("test-token-0123456789abcdef".to_string()),
        },
        Some(bundle),
    )
    .await
    .unwrap();
    let addr: std::net::SocketAddr = format!("127.0.0.1:{}", info.port).parse().unwrap();

    // 服务器可服务
    let resp = reqwest::get(format!("http://{addr}/")).await.unwrap();
    assert_eq!(resp.status(), 200);

    // 触发优雅关闭 → serve 任务应排空存量连接并完成（start_server await 的就是这个 JoinHandle）
    let _ = info.shutdown.send(());
    tokio::time::timeout(std::time::Duration::from_secs(5), info.server_task)
        .await
        .expect("优雅关闭后 serve 任务应在超时前退出")
        .unwrap();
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
        .header("host", addr.to_string())
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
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
