//! daemon 模块测试：历史记录（去重/上限/持久化）+ HTTP 路由 + WS 会话接入。

use std::collections::BTreeMap;
use std::sync::Arc;

use super::*;
use crate::acp_server::{AcpServerConfig, SessionQueueStore};
use crate::web::WebServerState;
use futures_util::StreamExt as _;

// ═══════════════ 历史记录单元测试 ═══════════════

fn rec(id: &str, name: &str, cwd: &str) -> HistoryRecord {
    HistoryRecord {
        id: id.to_string(),
        name: name.to_string(),
        cwd: cwd.to_string(),
        created_at: "2026-01-01T00:00:00Z".to_string(),
        last_used_at: "2026-01-01T00:00:00Z".to_string(),
    }
}

#[tokio::test]
async fn test_history_按cwd去重置顶() {
    let tmp = tempfile::TempDir::new().unwrap();
    let state = DaemonState::new(Some(tmp.path().to_path_buf())).await.unwrap();

    state.upsert_history(rec("1", "a", "/a")).await;
    state.upsert_history(rec("2", "b", "/b")).await;
    // 再次创建 /a：不新增，更新原记录并置顶
    state.upsert_history(rec("3", "a2", "/a")).await;

    let history = state.history_list().await;
    assert_eq!(history.len(), 2, "同 cwd 应去重");
    assert_eq!(history[0].id, "3", "最近使用的记录应置顶");
    assert_eq!(history[0].name, "a2");
    assert_eq!(history[1].cwd, "/b");
}

#[tokio::test]
async fn test_history_上限20条() {
    let tmp = tempfile::TempDir::new().unwrap();
    let state = DaemonState::new(Some(tmp.path().to_path_buf())).await.unwrap();

    for i in 0..25 {
        state
            .upsert_history(rec(&i.to_string(), &format!("n{i}"), &format!("/dir{i}")))
            .await;
    }
    let history = state.history_list().await;
    assert_eq!(history.len(), MAX_HISTORY, "超过上限应截断到 20 条");
    assert_eq!(history[0].cwd, "/dir24", "最新记录在最前");
    // 最旧 5 条被丢弃
    assert!(
        !history.iter().any(|r| r.cwd == "/dir0"),
        "最旧记录应被淘汰"
    );
}

#[tokio::test]
async fn test_history_持久化重启恢复() {
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path().to_path_buf();
    {
        let state = DaemonState::new(Some(dir.clone())).await.unwrap();
        state.upsert_history(rec("1", "proj", "/tmp/proj")).await;
    } // drop（不写盘，但 upsert 已同步写盘）
    let state2 = DaemonState::new(Some(dir)).await.unwrap();
    let history = state2.history_list().await;
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].cwd, "/tmp/proj");
    assert_eq!(history[0].name, "proj");
}

#[tokio::test]
async fn test_history_损坏文件兜底为空() {
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path().join("history.json");
    std::fs::write(&dir, "not-json{{{").unwrap();
    let state = DaemonState::new(Some(tmp.path().to_path_buf())).await.unwrap();
    assert!(state.history_list().await.is_empty(), "损坏文件应重置为空");
}

#[tokio::test]
async fn test_history_remove_删除记录() {
    let tmp = tempfile::TempDir::new().unwrap();
    let state = DaemonState::new(Some(tmp.path().to_path_buf())).await.unwrap();
    state.upsert_history(rec("1", "a", "/a")).await;
    state.upsert_history(rec("2", "b", "/b")).await;
    assert!(state.remove_history("1").await);
    let history = state.history_list().await;
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].id, "2");
    // 幂等：再删不存在返回 false
    assert!(!state.remove_history("1").await);
}

// ═══════════════ HTTP 路由测试 ═══════════════

/// 启动 daemon 测试服务，返回 (base URL, 共享 DaemonState)。
/// 返回 state 供测试注入活跃会话（服务端与测试共享同一实例）。
async fn spawn_test_server(data_dir: &std::path::Path) -> (String, Arc<DaemonState>) {
    let state = DaemonState::new(Some(data_dir.to_path_buf())).await.unwrap();
    let app = build_router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    (format!("http://{addr}"), state)
}

#[tokio::test]
async fn test_管理页与api初始状态() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (base, _state) = spawn_test_server(tmp.path()).await;

    // GET / → 管理页 HTML
    let resp = reqwest::get(format!("{base}/")).await.unwrap();
    assert_eq!(resp.status(), 200);
    let html = resp.text().await.unwrap();
    assert!(html.contains("Peri Daemon"), "根路径应返回管理页");

    // GET /api/sessions → 空列表
    let resp = reqwest::get(format!("{base}/api/sessions")).await.unwrap();
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["sessions"].as_array().unwrap().len(), 0);

    // GET /api/history → 空列表
    let resp = reqwest::get(format!("{base}/api/history")).await.unwrap();
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["records"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn test_创建会话_参数校验() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (base, _state) = spawn_test_server(tmp.path()).await;
    let client = reqwest::Client::new();

    // 空 cwd → 400
    let resp = client
        .post(format!("{base}/api/sessions"))
        .json(&serde_json::json!({ "cwd": "  " }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400, "空 cwd 应 400");

    // 目录不存在 → 400
    let resp = client
        .post(format!("{base}/api/sessions"))
        .json(&serde_json::json!({ "cwd": "/definitely/not/a/dir-xyz" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400, "不存在目录应 400");
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(body["error"].as_str().unwrap_or("").contains("目录不存在"));

    // 文件路径（非目录）→ 400
    let file = tmp.path().join("a_file.txt");
    std::fs::write(&file, "x").unwrap();
    let resp = client
        .post(format!("{base}/api/sessions"))
        .json(&serde_json::json!({ "cwd": file.to_string_lossy() }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400, "文件路径应 400");

    // 删除不存在的会话 → 404
    let resp = client
        .delete(format!("{base}/api/sessions/no-such-id"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404, "删除不存在会话应 404");
}

#[tokio::test]
async fn test_复用活跃会话_同一目录() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (base, state) = spawn_test_server(tmp.path()).await;
    let client = reqwest::Client::new();

    // 直接注入一个活跃会话（绕过 build_workspace_server 的 provider 依赖）
    let live = LiveSession {
        id: "seed-1".to_string(),
        name: "seed".to_string(),
        cwd: tmp.path().to_string_lossy().to_string(),
        created_at: "2026-01-01T00:00:00Z".to_string(),
        last_used_at: "2026-01-01T00:00:00Z".to_string(),
        server: dummy_server_state(),
    };
    state.sessions.write().await.insert("seed-1".into(), live);

    // 同一目录创建 → 复用（返回既有 id，不重建）
    let resp = client
        .post(format!("{base}/api/sessions"))
        .json(&serde_json::json!({ "cwd": tmp.path().to_string_lossy() }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["id"], "seed-1", "同目录应复用活跃会话");
    assert_eq!(body["name"], "seed", "复用不覆盖既有名称");
    assert_eq!(body["url"], "/sessions/seed-1");
}

#[tokio::test]
async fn test_会话子路径_存在返回spa_不存在404() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (base, state) = spawn_test_server(tmp.path()).await;
    state
        .sessions
        .write()
        .await
        .insert(
            "seed-1".to_string(),
            LiveSession {
                id: "seed-1".to_string(),
                name: "seed".to_string(),
                cwd: tmp.path().to_string_lossy().to_string(),
                created_at: String::new(),
                last_used_at: String::new(),
                server: dummy_server_state(),
            },
        );

    // 存在的会话 → SPA
    let resp = reqwest::get(format!("{base}/sessions/seed-1")).await.unwrap();
    assert_eq!(resp.status(), 200);
    let html = resp.text().await.unwrap();
    assert!(html.contains("Peri Web Client"), "会话页应返回 web SPA");

    // 不存在的会话 → 404
    let resp = reqwest::get(format!("{base}/sessions/nope")).await.unwrap();
    assert_eq!(resp.status(), 404);
}

#[tokio::test]
async fn test_目录浏览api() {
    let tmp = tempfile::TempDir::new().unwrap();
    let sub = tmp.path().join("src");
    std::fs::create_dir_all(&sub).unwrap();
    let (base, _state) = spawn_test_server(tmp.path()).await;

    let resp = reqwest::get(format!(
        "{base}/api/list_dirs?path={}",
        tmp.path().to_string_lossy()
    ))
    .await
    .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["current"], tmp.path().to_string_lossy().to_string());
    let dirs = body["dirs"].as_array().unwrap();
    assert!(
        dirs.iter().any(|d| d["name"] == "src"),
        "src 子目录应被列出"
    );

    // 不存在路径 → 400
    let resp = reqwest::get(format!(
        "{base}/api/list_dirs?path={}",
        tmp.path().join("nope").to_string_lossy()
    ))
    .await
    .unwrap();
    assert_eq!(resp.status(), 400);
}

// ═══════════════ WS 会话接入测试 ═══════════════

/// 轻量 WebServerState（不装配真实 provider，供 WS 路由测试）。
fn dummy_server_state() -> WebServerState {
    WebServerState {
        acp_config: Arc::new(tokio::sync::Mutex::new(None)),
        active_conn: Arc::new(tokio::sync::Mutex::new(None)),
        active_cancel: Arc::new(tokio::sync::Mutex::new(None)),
        registry: crate::acp_server::SessionRegistry::default(),
        ws_ping_interval: std::time::Duration::from_secs(1),
        pty: peri_web_pty::session_state::SessionState::new(None, None),
        workspace_gen: Arc::new(std::sync::atomic::AtomicU64::new(0)),
    }
}

/// 构建测试用 AcpServerConfig（thread_store 预置 1 个持久化会话）。
async fn build_test_acp_config(tmp: &tempfile::TempDir) -> AcpServerConfig {
    use peri_acp::provider::{PeriConfig, ProviderConfig, ProviderModels};
    use peri_agent::thread::{FilesystemThreadStore, ThreadMeta, ThreadStore};
    use peri_middlewares::hitl::shared_mode::{PermissionMode, SharedPermissionMode};

    let store: Arc<dyn ThreadStore> =
        Arc::new(FilesystemThreadStore::new(tmp.path().join("threads")));
    let mut meta = ThreadMeta::new(tmp.path().to_string_lossy().to_string());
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
            std::env::temp_dir().join("peri-daemon-queue-test"),
        )),
        langfuse_session: None,
        config_path: tmp.path().join("test_config.json"),
        session_manager,
        active_cwd: tmp.path().to_string_lossy().to_string(),
        workspace_switch: None,
    }
}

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
    static NEXT_ID: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(1000);
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    ws.send(TWsMessage::Text(
        serde_json::json!({ "id": id, "method": method, "params": params })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    loop {
        let msg = ws.next().await.expect("应收到响应帧");
        let TWsMessage::Text(text) = msg.unwrap() else { continue };
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        if v["id"] == serde_json::json!(id) {
            return v;
        }
    }
}

fn ws_sessions_count(v: &serde_json::Value) -> usize {
    v["result"]["sessions"]
        .as_array()
        .map(|a| a.len())
        .unwrap_or(0)
}

/// 端到端：`/sessions/{id}/ws/acp` 连接后 session/list 应返回该会话 thread_store 的会话。
#[tokio::test]
async fn test_会话ws_acp_接入并响应() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (base, state) = spawn_test_server(tmp.path()).await;

    // 注入带真实 thread_store 的会话（预置 1 个会话）
    let acp_config = build_test_acp_config(&tmp).await;
    let server = WebServerState {
        acp_config: Arc::new(tokio::sync::Mutex::new(Some(acp_config))),
        ..dummy_server_state()
    };
    state
        .sessions
        .write()
        .await
        .insert(
            "seed-1".to_string(),
            LiveSession {
                id: "seed-1".to_string(),
                name: "seed".to_string(),
                cwd: tmp.path().to_string_lossy().to_string(),
                created_at: String::new(),
                last_used_at: String::new(),
                server,
            },
        );

    let base = base.replace("http://", "ws://");
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("{base}/sessions/seed-1/ws/acp"))
        .await
        .unwrap();
    let list = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        ws_send_rpc(
            &mut ws,
            "session/list",
            serde_json::json!({ "includeHidden": true }),
        ),
    )
    .await
    .expect("会话 WS 应在 10s 内响应 session/list");
    assert_eq!(
        ws_sessions_count(&list),
        1,
        "session/list 应返回预置会话: {list}"
    );

    // 不存在的会话 → 404（WS 升级失败）
    let err = tokio_tungstenite::connect_async(format!("{base}/sessions/nope/ws/acp")).await;
    assert!(err.is_err(), "不存在会话的 WS 应拒绝连接");
}
