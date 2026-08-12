use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use async_trait::async_trait;
use peri_acp::provider::{PeriConfig, ProviderConfig, ProviderModels};
use peri_acp::transport::types::{AcpError, IncomingMessage, RequestId};
use peri_agent::thread::FilesystemThreadStore;
use peri_middlewares::hitl::shared_mode::{PermissionMode, SharedPermissionMode};
use serde_json::{Value, json};

use super::*;
use crate::acp_server::SessionQueueStore;
use crate::app::agent::LlmProvider;

// ── Mock AcpTransport ─────────────────────────────────────────────────────────

/// 丢弃所有发送操作的 mock transport
struct MockTransport;

#[async_trait]
impl peri_acp::transport::AcpTransport for MockTransport {
    async fn send_request(&self, _method: &str, _params: Value) -> Result<Value, AcpError> {
        Ok(json!({}))
    }
    async fn send_notification(&self, _method: &str, _params: Value) -> Result<(), AcpError> {
        Ok(())
    }
    async fn recv(&self) -> Option<IncomingMessage> {
        None
    }
    async fn send_response(
        &self,
        _id: RequestId,
        _result: Result<Value, AcpError>,
    ) -> Result<(), AcpError> {
        Ok(())
    }
}

// ── 辅助函数 ──────────────────────────────────────────────────────────────────

fn make_provider_config(
    id: &str,
    provider_type: &str,
    api_key: &str,
    model: &str,
) -> ProviderConfig {
    ProviderConfig {
        id: id.to_string(),
        provider_type: provider_type.to_string(),
        api_key: api_key.to_string(),
        // 将模型名填入 sonnet 别名（默认 alias）
        models: ProviderModels {
            sonnet: model.to_string(),
            ..Default::default()
        },
        ..Default::default()
    }
}

/// 构造含单个 provider 的 PeriConfig（active_alias=sonnet），供 `LlmProvider::from_config` 使用。
fn make_peri_config_with_provider(provider: ProviderConfig) -> PeriConfig {
    let mut peri_config = PeriConfig::default();
    peri_config.config.active_alias = "sonnet".to_string();
    peri_config.config.providers = vec![provider];
    peri_config
}

fn make_server_config(
    peri_config: PeriConfig,
    provider: LlmProvider,
    tmp: &tempfile::TempDir,
) -> AcpServerConfig {
    let thread_store = FilesystemThreadStore::new(tmp.path().join("threads"));
    let arc_thread_store: Arc<dyn peri_agent::thread::ThreadStore> = Arc::new(thread_store);
    let session_manager = peri_acp::session::SessionManager::new(
        arc_thread_store.clone(),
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
        thread_store: arc_thread_store,
        queue_store: Arc::new(SessionQueueStore::new(tmp.path().join("queues"))),
        langfuse_session: None,
        config_path: tmp.path().join("test_config.json"),
        session_manager,
        active_cwd: "/tmp".to_string(),
        workspace_switch: None,
    }
}

// ── 测试 ──────────────────────────────────────────────────────────────────────

/// 验证 session/update_config 切换 active profile 的 provider 后 cfg.provider 正确更新
#[tokio::test]
async fn test_update_config_切换provider后cfg_provider更新() {
    // Arrange: 构造两个 provider（a=openai, b=anthropic），初始 sonnet profile 绑定 "a"
    let tmp = tempfile::TempDir::new().unwrap();
    let provider_a = make_provider_config("a", "openai", "sk-openai-test", "gpt-4o");
    let provider_b = make_provider_config("b", "anthropic", "sk-ant-test", "claude-sonnet-4-6");

    let mut peri_config = PeriConfig::default();
    peri_config
        .config
        .profiles
        .get_mut("sonnet")
        .unwrap()
        .provider = "a".to_string();
    peri_config.config.active_alias = "sonnet".to_string();
    peri_config.config.providers = vec![provider_a.clone(), provider_b.clone()];

    let initial_provider = LlmProvider::from_config(&peri_config).unwrap();
    assert!(
        matches!(initial_provider, LlmProvider::OpenAi { .. }),
        "初始 provider 应为 OpenAI"
    );

    let cfg = make_server_config(peri_config.clone(), initial_provider, &tmp);
    let mut sessions = HashMap::new();
    let transport: Arc<dyn peri_acp::transport::AcpTransport> = Arc::new(MockTransport);

    // 构造 update_config 参数：sonnet profile 的 provider 改为 "b"
    let mut updated_config = peri_config.clone();
    updated_config
        .config
        .profiles
        .get_mut("sonnet")
        .unwrap()
        .provider = "b".to_string();

    let params = json!({
        "sessionId": "test-session",
        "config": updated_config,
    });

    // Act: 调用 handle_request
    let result = handle_request(
        "session/update_config",
        &params,
        &cfg,
        &mut sessions,
        &transport,
    )
    .await
    .unwrap();

    // Assert: cfg.provider 应切换到 anthropic
    let provider = cfg.provider.read();
    assert!(
        matches!(&*provider, LlmProvider::Anthropic { model, .. } if model == "claude-sonnet-4-6"),
        "切换后 provider 应为 Anthropic claude-sonnet-4-6，实际: display={} model={}",
        provider.display_name(),
        provider.model_name(),
    );
    assert_eq!(
        provider.display_name(),
        "Anthropic",
        "display_name 应为 Anthropic"
    );

    // 验证返回值包含 configOptions
    assert!(
        result.get("configOptions").is_some(),
        "响应应包含 configOptions"
    );
}

/// 验证 session/update_config 空 providers 时返回错误
#[tokio::test]
async fn test_update_config_空providers返回错误() {
    let tmp = tempfile::TempDir::new().unwrap();
    let provider_a = make_provider_config("a", "openai", "sk-openai-test", "gpt-4o");

    let mut peri_config = PeriConfig::default();
    peri_config.config.active_alias = "sonnet".to_string();
    peri_config
        .config
        .profiles
        .get_mut("sonnet")
        .unwrap()
        .provider = "a".to_string();
    peri_config.config.providers = vec![provider_a];

    let initial_provider = LlmProvider::from_config(&peri_config).unwrap();
    let cfg = make_server_config(peri_config.clone(), initial_provider, &tmp);
    let mut sessions = HashMap::new();
    let transport: Arc<dyn peri_acp::transport::AcpTransport> = Arc::new(MockTransport);

    // 空 providers
    let mut bad_config = PeriConfig::default();
    bad_config.config.providers = vec![];

    let params = json!({
        "sessionId": "test-session",
        "config": bad_config,
    });

    let result = handle_request(
        "session/update_config",
        &params,
        &cfg,
        &mut sessions,
        &transport,
    )
    .await;

    assert!(result.is_err(), "空 providers 应返回错误");
    let err = result.unwrap_err();
    assert!(
        err.message.contains("providers cannot be empty"),
        "错误消息应提及 providers 为空，实际: {}",
        err.message,
    );
}

/// 验证 session/update_config 不存在的 active_provider_id 返回错误
#[tokio::test]
async fn test_update_config_不存在的provider_id返回错误() {
    let tmp = tempfile::TempDir::new().unwrap();
    let provider_a = make_provider_config("a", "openai", "sk-openai-test", "gpt-4o");

    let mut peri_config = PeriConfig::default();
    peri_config.config.active_alias = "sonnet".to_string();
    peri_config
        .config
        .profiles
        .get_mut("sonnet")
        .unwrap()
        .provider = "a".to_string();
    peri_config.config.providers = vec![provider_a];

    let initial_provider = LlmProvider::from_config(&peri_config).unwrap();
    let cfg = make_server_config(peri_config.clone(), initial_provider, &tmp);
    let mut sessions = HashMap::new();
    let transport: Arc<dyn peri_acp::transport::AcpTransport> = Arc::new(MockTransport);

    // sonnet profile 的 provider 指向不存在的 provider
    let mut bad_config = peri_config.clone();
    bad_config
        .config
        .profiles
        .get_mut("sonnet")
        .unwrap()
        .provider = "nonexistent".to_string();
    bad_config.config.providers = vec![make_provider_config(
        "a",
        "openai",
        "sk-openai-test",
        "gpt-4o",
    )];

    let params = json!({
        "sessionId": "test-session",
        "config": bad_config,
    });

    let result = handle_request(
        "session/update_config",
        &params,
        &cfg,
        &mut sessions,
        &transport,
    )
    .await;

    assert!(result.is_err(), "不存在的 provider_id 应返回错误");
    let err = result.unwrap_err();
    assert!(
        err.message.contains("not found"),
        "错误消息应提及 not found，实际: {}",
        err.message,
    );
}

// ── Rewind RPC 路由测试 ─────────────────────────────────────────────────────

/// 注册一个含 user/ai 消息的 SessionState（字段以 mod.rs 定义为准）。
fn register_session_with_history(
    sessions: &mut HashMap<String, SessionState>,
    cwd: &str,
) -> String {
    let history = vec![
        peri_agent::messages::BaseMessage::human("第一轮用户问题"),
        peri_agent::messages::BaseMessage::ai("第一轮回答"),
        peri_agent::messages::BaseMessage::human("第二轮用户问题"),
    ];
    let sid = "rewind-test-session".to_string();
    sessions.insert(
        sid.clone(),
        SessionState {
            session_id: sid.clone(),
            thread_id: "thread-1".to_string(),
            cwd: cwd.to_string(),
            history,
            cancel_token: None,
            frozen: None,
            recall_items: Vec::new(),
            agent_pool: peri_acp::session::agent_pool::AgentPool::new(),
            workflow_middleware: None,
            title: None,
            tags: Vec::new(),
        },
    );
    sid
}

/// session/rewind-candidates 路由到 dispatch：返回 user-only 候选。
#[tokio::test]
async fn test_rewind_candidates_routes_to_dispatch() {
    let tmp = tempfile::TempDir::new().unwrap();
    let peri_config = make_peri_config_with_provider(make_provider_config(
        "a",
        "openai",
        "sk-openai-test",
        "gpt-4o",
    ));
    let provider = LlmProvider::from_config(&peri_config).unwrap();
    let cfg = make_server_config(peri_config, provider, &tmp);
    let mut sessions = HashMap::new();
    let transport: Arc<dyn peri_acp::transport::AcpTransport> = Arc::new(MockTransport);
    let sid = register_session_with_history(&mut sessions, tmp.path().to_str().unwrap());

    let result = handle_request(
        "session/rewind-candidates",
        &json!({ "sessionId": sid }),
        &cfg,
        &mut sessions,
        &transport,
    )
    .await;

    let value = result.unwrap();
    let messages = value["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2, "只返回 user 消息");
}

/// session/rewind-preview 路由到 dispatch：返回 file_changes 数组（无工具调用 → 空）。
/// 目标取 history[2]（Human 消息）——与生产口径一致：rewind-candidates 只返回
/// user 消息，AI 消息永远不可能成为回滚目标。
#[tokio::test]
async fn test_rewind_preview_routes_to_dispatch() {
    let tmp = tempfile::TempDir::new().unwrap();
    let peri_config = make_peri_config_with_provider(make_provider_config(
        "a",
        "openai",
        "sk-openai-test",
        "gpt-4o",
    ));
    let provider = LlmProvider::from_config(&peri_config).unwrap();
    let cfg = make_server_config(peri_config, provider, &tmp);
    let mut sessions = HashMap::new();
    let transport: Arc<dyn peri_acp::transport::AcpTransport> = Arc::new(MockTransport);
    let sid = register_session_with_history(&mut sessions, tmp.path().to_str().unwrap());
    let target_id = sessions.get(&sid).unwrap().history[2]
        .id()
        .as_uuid()
        .to_string();

    let result = handle_request(
        "session/rewind-preview",
        &json!({ "sessionId": sid, "target_message_id": target_id }),
        &cfg,
        &mut sessions,
        &transport,
    )
    .await;

    let value = result.unwrap();
    let changes = value["file_changes"].as_array().unwrap();
    assert_eq!(changes.len(), 0, "历史无工具调用 → 空预算");
}

/// session/rewind-preview：目标消息不存在时返回 not found 错误（生产 rewind_preview
/// 按 id 定位，history 之外的 id 一律拒绝）。「仅 AI 消息」场景由候选层保证不可达
/// （rewind-candidates 只返回 user 消息），UI 不可能选中 AI 消息作为目标。
#[tokio::test]
async fn test_rewind_preview_missing_target_returns_not_found() {
    let tmp = tempfile::TempDir::new().unwrap();
    let peri_config = make_peri_config_with_provider(make_provider_config(
        "a",
        "openai",
        "sk-openai-test",
        "gpt-4o",
    ));
    let provider = LlmProvider::from_config(&peri_config).unwrap();
    let cfg = make_server_config(peri_config, provider, &tmp);
    let mut sessions = HashMap::new();
    let transport: Arc<dyn peri_acp::transport::AcpTransport> = Arc::new(MockTransport);
    let sid = register_session_with_history(&mut sessions, tmp.path().to_str().unwrap());

    let result = handle_request(
        "session/rewind-preview",
        &json!({ "sessionId": sid, "target_message_id": "00000000-0000-0000-0000-000000000000" }),
        &cfg,
        &mut sessions,
        &transport,
    )
    .await;

    assert!(result.is_err(), "目标不存在应返回错误");
    let err = result.unwrap_err();
    assert!(
        err.message.contains("未找到目标消息"),
        "错误消息应提及未找到目标，实际: {}",
        err.message,
    );
}

/// session/rewind 路由到 dispatch：执行回退（无 Write/Edit 时仅截断）。
#[tokio::test]
async fn test_rewind_routes_to_dispatch() {
    let tmp = tempfile::TempDir::new().unwrap();
    let peri_config = make_peri_config_with_provider(make_provider_config(
        "a",
        "openai",
        "sk-openai-test",
        "gpt-4o",
    ));
    let provider = LlmProvider::from_config(&peri_config).unwrap();
    let cfg = make_server_config(peri_config, provider, &tmp);
    let mut sessions = HashMap::new();
    let transport: Arc<dyn peri_acp::transport::AcpTransport> = Arc::new(MockTransport);
    let sid = register_session_with_history(&mut sessions, tmp.path().to_str().unwrap());
    let target_id = sessions.get(&sid).unwrap().history[0]
        .id()
        .as_uuid()
        .to_string();

    let result = handle_request(
        "session/rewind",
        &json!({ "sessionId": sid, "target_message_id": target_id }),
        &cfg,
        &mut sessions,
        &transport,
    )
    .await;

    assert_eq!(result.unwrap()["status"], "executed");

    // P1：rewind 后 SessionState.history 必须截断——它是后续候选/预算查询的
    // 数据源，不写回会导致第二次回退 not found。
    let s = sessions.get(&sid).unwrap();
    assert_eq!(s.history.len(), 0, "回退到第一条后 history 应为空");
}

/// session/list 经 `_meta` 携带 createdAt 与 messageCount（WebUI 分组/展示用）。
#[tokio::test]
async fn test_session_list_携带_meta_created_at与_message_count() {
    let tmp = tempfile::TempDir::new().unwrap();
    let peri_config = make_peri_config_with_provider(make_provider_config(
        "a",
        "openai",
        "sk-openai-test",
        "gpt-4o",
    ));
    let provider = LlmProvider::from_config(&peri_config).unwrap();
    let cfg = make_server_config(peri_config, provider, &tmp);
    let mut sessions = HashMap::new();
    let transport: Arc<dyn peri_acp::transport::AcpTransport> = Arc::new(MockTransport);

    // 创建持久化 thread 并追加 1 条消息（message_count 递增）
    let meta = peri_agent::thread::ThreadMeta::new(tmp.path().to_str().unwrap());
    let tid = cfg.thread_store.create_thread(meta).await.unwrap();
    cfg.thread_store
        .append_messages(&tid, &[peri_agent::messages::BaseMessage::human("hello")])
        .await
        .unwrap();

    let result = handle_request("session/list", &json!({}), &cfg, &mut sessions, &transport)
        .await
        .unwrap();
    let entries = result["sessions"].as_array().expect("sessions 应为数组");
    let entry = entries
        .iter()
        .find(|e| e["sessionId"] == json!(tid))
        .expect("应包含刚创建的会话");

    let peri_meta = &entry["_meta"]["peri"];
    assert!(
        peri_meta["createdAt"].is_string(),
        "_meta.peri.createdAt 应为 RFC3339 字符串，实际: {peri_meta}"
    );
    assert_eq!(
        peri_meta["messageCount"], json!(1),
        "_meta.peri.messageCount 应为 1（追加 1 条消息）"
    );
}

/// session/delete 删除持久化会话（thread + messages），响应返回 deleted=true。
#[tokio::test]
async fn test_session_delete_删除持久化会话() {
    let tmp = tempfile::TempDir::new().unwrap();
    let peri_config = make_peri_config_with_provider(make_provider_config(
        "a",
        "openai",
        "sk-openai-test",
        "gpt-4o",
    ));
    let provider = LlmProvider::from_config(&peri_config).unwrap();
    let cfg = make_server_config(peri_config, provider, &tmp);
    let mut sessions = HashMap::new();
    let transport: Arc<dyn peri_acp::transport::AcpTransport> = Arc::new(MockTransport);

    // 创建持久化 thread
    let meta = peri_agent::thread::ThreadMeta::new(tmp.path().to_str().unwrap());
    let tid = cfg.thread_store.create_thread(meta).await.unwrap();

    // 删除前 list 应包含该会话
    let before = handle_request("session/list", &json!({}), &cfg, &mut sessions, &transport)
        .await
        .unwrap();
    assert!(
        before["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["sessionId"] == json!(tid)),
        "删除前会话应存在"
    );

    // Act: session/delete
    let result = handle_request(
        "session/delete",
        &json!({ "sessionId": tid }),
        &cfg,
        &mut sessions,
        &transport,
    )
    .await
    .unwrap();
    assert_eq!(result["deleted"], json!(true));
    assert_eq!(result["sessionId"], json!(tid));

    // 删除后 list 不应再包含
    let after = handle_request("session/list", &json!({}), &cfg, &mut sessions, &transport)
        .await
        .unwrap();
    assert!(
        !after["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["sessionId"] == json!(tid)),
        "删除后会话不应存在"
    );
}

/// session/delete 缺少 sessionId 时返回错误。
#[tokio::test]
async fn test_session_delete_缺少_session_id_返回错误() {
    let tmp = tempfile::TempDir::new().unwrap();
    let peri_config = make_peri_config_with_provider(make_provider_config(
        "a",
        "openai",
        "sk-openai-test",
        "gpt-4o",
    ));
    let provider = LlmProvider::from_config(&peri_config).unwrap();
    let cfg = make_server_config(peri_config, provider, &tmp);
    let mut sessions = HashMap::new();
    let transport: Arc<dyn peri_acp::transport::AcpTransport> = Arc::new(MockTransport);

    let result = handle_request("session/delete", &json!({}), &cfg, &mut sessions, &transport).await;
    assert!(result.is_err(), "缺少 sessionId 应返回错误");
}

/// session/list_files 返回结构化条目（含目录、跳过忽略目录）。
#[tokio::test]
async fn test_session_list_files_返回结构化条目() {
    let tmp = tempfile::TempDir::new().unwrap();
    let peri_config = make_peri_config_with_provider(make_provider_config(
        "a",
        "openai",
        "sk-openai-test",
        "gpt-4o",
    ));
    let provider = LlmProvider::from_config(&peri_config).unwrap();
    let cfg = make_server_config(peri_config, provider, &tmp);
    let mut sessions = HashMap::new();
    let transport: Arc<dyn peri_acp::transport::AcpTransport> = Arc::new(MockTransport);

    std::fs::create_dir_all(tmp.path().join("src")).unwrap();
    std::fs::write(tmp.path().join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::create_dir_all(tmp.path().join("target")).unwrap();
    std::fs::write(tmp.path().join("target/x"), "ignored\n").unwrap();

    let result = handle_request(
        "session/list_files",
        &json!({ "cwd": tmp.path() }),
        &cfg,
        &mut sessions,
        &transport,
    )
    .await
    .unwrap();
    let entries = result["entries"].as_array().expect("entries 应为数组");
    let paths: Vec<&str> = entries
        .iter()
        .map(|e| e["path"].as_str().unwrap())
        .collect();
    assert!(paths.contains(&"src/main.rs"), "应包含 src/main.rs: {paths:?}");
    assert!(
        !paths.iter().any(|p| p.starts_with("target")),
        "应跳过 target: {paths:?}"
    );
    assert!(entries.iter().any(|e| e["name"] == "src" && e["is_dir"] == true));
}

/// session/read_file 返回内容与总行数，缺 path 报错。
#[tokio::test]
async fn test_session_read_file_返回内容与行数() {
    let tmp = tempfile::TempDir::new().unwrap();
    let peri_config = make_peri_config_with_provider(make_provider_config(
        "a",
        "openai",
        "sk-openai-test",
        "gpt-4o",
    ));
    let provider = LlmProvider::from_config(&peri_config).unwrap();
    let cfg = make_server_config(peri_config, provider, &tmp);
    let mut sessions = HashMap::new();
    let transport: Arc<dyn peri_acp::transport::AcpTransport> = Arc::new(MockTransport);

    let content: String = (1..=10).map(|i| format!("line {i}\n")).collect();
    std::fs::write(tmp.path().join("a.txt"), &content).unwrap();

    let result = handle_request(
        "session/read_file",
        &json!({ "cwd": tmp.path(), "path": "a.txt" }),
        &cfg,
        &mut sessions,
        &transport,
    )
    .await
    .unwrap();
    assert_eq!(result["total_lines"], 10);
    assert!(result["content"].as_str().unwrap().starts_with("line 1"));

    // 缺 path
    let err = handle_request(
        "session/read_file",
        &json!({ "cwd": tmp.path() }),
        &cfg,
        &mut sessions,
        &transport,
    )
    .await;
    assert!(err.is_err(), "缺少 path 应返回错误");
}

/// session/list_workspaces 按 cwd 去重统计。
#[tokio::test]
async fn test_session_list_workspaces_去重统计() {
    let tmp = tempfile::TempDir::new().unwrap();
    let peri_config = make_peri_config_with_provider(make_provider_config(
        "a",
        "openai",
        "sk-openai-test",
        "gpt-4o",
    ));
    let provider = LlmProvider::from_config(&peri_config).unwrap();
    let cfg = make_server_config(peri_config, provider, &tmp);
    let mut sessions = HashMap::new();
    let transport: Arc<dyn peri_acp::transport::AcpTransport> = Arc::new(MockTransport);

    cfg.thread_store
        .create_thread(peri_agent::thread::ThreadMeta::new("/proj-a"))
        .await
        .unwrap();
    cfg.thread_store
        .create_thread(peri_agent::thread::ThreadMeta::new("/proj-a"))
        .await
        .unwrap();

    let result = handle_request(
        "session/list_workspaces",
        &json!({}),
        &cfg,
        &mut sessions,
        &transport,
    )
    .await
    .unwrap();
    let workspaces = result["workspaces"].as_array().unwrap();
    assert_eq!(workspaces.len(), 1);
    assert_eq!(workspaces[0]["cwd"], "/proj-a");
    assert_eq!(workspaces[0]["session_count"], 2);
}

// ── workspace/list_dirs、workspace/open 与 session/new cwd 强制 ───────────────

#[tokio::test]
async fn test_workspace_list_dirs_经handle_request分发() {
    let tmp = tempfile::TempDir::new().unwrap();
    std::fs::create_dir_all(tmp.path().join("sub")).unwrap();

    let provider_cfg = make_provider_config("a", "openai", "sk-openai-test", "gpt-4o");
    let peri_config = make_peri_config_with_provider(provider_cfg);
    let provider = LlmProvider::from_config(&peri_config).unwrap();
    let cfg = make_server_config(peri_config, provider, &tmp);
    let transport: Arc<dyn peri_acp::transport::AcpTransport> = Arc::new(MockTransport);

    let resp = handle_request(
        "workspace/list_dirs",
        &json!({ "path": tmp.path().to_string_lossy().to_string() }),
        &cfg,
        &mut HashMap::new(),
        &transport,
    )
    .await
    .expect("workspace/list_dirs 应成功");

    let dirs = resp["dirs"].as_array().unwrap();
    let names: Vec<&str> = dirs.iter().filter_map(|d| d["name"].as_str()).collect();
    assert!(names.contains(&"sub"));
}

#[tokio::test]
async fn test_workspace_open_无switcher返回不支持() {
    let tmp = tempfile::TempDir::new().unwrap();

    let provider_cfg = make_provider_config("a", "openai", "sk-openai-test", "gpt-4o");
    let peri_config = make_peri_config_with_provider(provider_cfg);
    let provider = LlmProvider::from_config(&peri_config).unwrap();
    let cfg = make_server_config(peri_config, provider, &tmp); // workspace_switch = None
    let transport: Arc<dyn peri_acp::transport::AcpTransport> = Arc::new(MockTransport);

    let err = handle_request(
        "workspace/open",
        &json!({ "cwd": "/tmp" }),
        &cfg,
        &mut HashMap::new(),
        &transport,
    )
    .await
    .expect_err("无 switcher 时应返回错误");
    assert!(err.message.contains("not supported"), "错误信息: {}", err.message);
}

#[tokio::test]
async fn test_session_new_web模式强制活跃目录() {
    let tmp = tempfile::TempDir::new().unwrap();

    let provider_cfg = make_provider_config("a", "openai", "sk-openai-test", "gpt-4o");
    let peri_config = make_peri_config_with_provider(provider_cfg);
    let provider = LlmProvider::from_config(&peri_config).unwrap();
    let mut cfg = make_server_config(peri_config, provider, &tmp);
    // 模拟 web 模式：设置 active_cwd + 注入假 switcher
    cfg.active_cwd = "/fake/active/dir".to_string();
    struct NoopSwitch;
    #[async_trait]
    impl crate::acp_server::WorkspaceSwitch for NoopSwitch {
        async fn switch(
            &self,
            _cwd: &str,
        ) -> Result<serde_json::Value, peri_acp::transport::types::AcpError> {
            unreachable!("本测试不调用 workspace/open")
        }
    }
    cfg.workspace_switch = Some(Arc::new(NoopSwitch));
    let transport: Arc<dyn peri_acp::transport::AcpTransport> = Arc::new(MockTransport);

    let resp = handle_request(
        "session/new",
        &json!({ "cwd": "/client/sent/dir", "permission_mode": "default" }),
        &cfg,
        &mut HashMap::new(),
        &transport,
    )
    .await
    .expect("session/new 应成功");

    // ThreadStore 是 Filesystem 实现，thread 元数据含 cwd；从响应拿 sessionId 后查 store
    let sid = resp["sessionId"].as_str().unwrap();
    let threads = cfg.thread_store.list_threads().await.unwrap();
    let t = threads.iter().find(|t| t.id == sid).unwrap();
    assert_eq!(t.cwd, "/fake/active/dir", "web 模式应忽略前端 cwd 参数");
}

/// peri/shell：`!cmd` 本地 shell 执行——stdout 经 `text` 返回，不涉及会话/LLM。
#[tokio::test]
async fn test_handle_shell_request_captures_stdout() {
    let result = handle_shell_request(&json!({ "cmd": "echo peri-web-shell" })).await;
    let value = result.expect("shell 执行应成功");
    assert_eq!(value["text"].as_str().unwrap(), "peri-web-shell\n");
}

/// peri/shell：空 `cmd` 应返回 -32602 错误。
#[tokio::test]
async fn test_handle_shell_request_rejects_empty_cmd() {
    let result = handle_shell_request(&json!({ "cmd": "   " })).await;
    assert!(result.is_err());
    assert_eq!(result.unwrap_err().code, -32602);
}

/// peri/shell：非零退出码在 `text` 内呈现（带退出码后缀），不返回 Err。
#[tokio::test]
async fn test_handle_shell_request_reports_nonzero_exit() {
    let result = handle_shell_request(&json!({ "cmd": "exit 3" })).await;
    let value = result.expect("非零退出码不应返回 Err");
    let text = value["text"].as_str().unwrap();
    assert!(text.contains("3"), "退出码 3 应呈现在气泡文本中: {text}");
}

// ── peri/git_info：顶部信息栏 git 分支查询 ────────────────────────────────────

/// 命名分支：返回分支名。
#[tokio::test]
async fn test_git_info_命名分支返回分支名() {
    let tmp = tempfile::TempDir::new().unwrap();
    let init = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(tmp.path())
        .output()
        .expect("git init 应可执行（测试环境需安装 git）");
    assert!(init.status.success(), "git init 失败: {:?}", init);
    // fresh repo 即可报告分支名（无需提交）；切到命名分支以断言具体值
    let co = std::process::Command::new("git")
        .args(["checkout", "-q", "-b", "feat/demo"])
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert!(co.status.success(), "git checkout -b 失败: {:?}", co);

    let result = handle_git_info_request(&json!({ "cwd": tmp.path() })).await;
    let value = result.expect("git_info 不应返回 Err");
    assert_eq!(value["branch"], json!("feat/demo"));
}

/// 非 git 仓库目录：branch 为 null（而非 Err）。
#[tokio::test]
async fn test_git_info_非仓库目录返回null() {
    let tmp = tempfile::TempDir::new().unwrap();
    let result = handle_git_info_request(&json!({ "cwd": tmp.path() })).await;
    let value = result.expect("非仓库目录不应返回 Err");
    assert_eq!(value["branch"], Value::Null);
}

/// 缺省 cwd（"."）：不报错，响应结构完整。
#[tokio::test]
async fn test_git_info_缺省cwd返回结构() {
    let result = handle_git_info_request(&json!({})).await;
    let value = result.expect("缺省 cwd 不应返回 Err");
    assert!(value.get("branch").is_some(), "响应应含 branch 字段");
}

// ── peri/git_status：变更面板修改清单 ────────────────────────────────────────

/// 在临时目录初始化 git 仓库并返回句柄。
fn git_repo() -> tempfile::TempDir {
    let tmp = tempfile::TempDir::new().unwrap();
    let init = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(tmp.path())
        .output()
        .expect("git init 应可执行（测试环境需安装 git）");
    assert!(init.status.success(), "git init 失败: {:?}", init);
    tmp
}

/// 在仓库内执行 git 命令并断言成功。
fn git_run(tmp: &tempfile::TempDir, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "git {:?} 失败: {:?}", args, out);
}

/// add -A 后提交（测试环境 git 无全局 user 配置，逐命令注入身份）。
fn git_commit_all(tmp: &tempfile::TempDir, msg: &str) {
    git_run(tmp, &["add", "-A"]);
    git_run(
        tmp,
        &[
            "-c", "user.email=test@test", "-c", "user.name=test",
            "commit", "-q", "-m", msg,
        ],
    );
}

/// 修改文件：工作区状态 M（x=空格，y=M），path 正确。
#[tokio::test]
async fn test_git_status_修改文件返回变更清单() {
    let tmp = git_repo();
    std::fs::write(tmp.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
    git_commit_all(&tmp, "init");
    std::fs::write(tmp.path().join("a.txt"), "one\nTWO\nthree\n").unwrap();

    let result = handle_git_status_request(&json!({ "cwd": tmp.path() })).await;
    let value = result.expect("git_status 不应返回 Err");
    let changes = value["changes"].as_array().expect("changes 应为数组");
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0]["path"], json!("a.txt"));
    assert_eq!(changes[0]["x"], json!(" "));
    assert_eq!(changes[0]["y"], json!("M"));
}

/// 未跟踪文件：?? 状态。
#[tokio::test]
async fn test_git_status_未跟踪文件返回问号() {
    let tmp = git_repo();
    std::fs::write(tmp.path().join("new.txt"), "hello\n").unwrap();

    let value = handle_git_status_request(&json!({ "cwd": tmp.path() })).await.unwrap();
    let changes = value["changes"].as_array().unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0]["path"], json!("new.txt"));
    assert_eq!(changes[0]["x"], json!("?"));
    assert_eq!(changes[0]["y"], json!("?"));
}

/// 暂存后又改工作区：双状态 MM。
#[tokio::test]
async fn test_git_status_暂存后再次修改为双状态() {
    let tmp = git_repo();
    std::fs::write(tmp.path().join("a.txt"), "one\n").unwrap();
    git_commit_all(&tmp, "init");
    std::fs::write(tmp.path().join("a.txt"), "TWO\n").unwrap();
    git_run(&tmp, &["add", "a.txt"]);
    std::fs::write(tmp.path().join("a.txt"), "THREE\n").unwrap();

    let value = handle_git_status_request(&json!({ "cwd": tmp.path() })).await.unwrap();
    let changes = value["changes"].as_array().unwrap();
    assert_eq!(changes[0]["x"], json!("M"));
    assert_eq!(changes[0]["y"], json!("M"));
}

/// 非 git 仓库目录：changes 为空数组（而非 Err）。
#[tokio::test]
async fn test_git_status_非仓库目录返回空() {
    let tmp = tempfile::TempDir::new().unwrap();
    let value = handle_git_status_request(&json!({ "cwd": tmp.path() })).await.unwrap();
    assert_eq!(value["changes"], json!([]));
}

// ── peri/git_diff：单文件 diff 内容 ──────────────────────────────────────────

/// 修改文件：返回含 hunk 头与 +/- 行的 unified diff。
#[tokio::test]
async fn test_git_diff_修改文件返回unified() {
    let tmp = git_repo();
    std::fs::write(tmp.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
    git_commit_all(&tmp, "init");
    std::fs::write(tmp.path().join("a.txt"), "one\nTWO\nthree\n").unwrap();

    let value =
        handle_git_diff_request(&json!({ "cwd": tmp.path(), "path": "a.txt" })).await.unwrap();
    let diff = value["diff"].as_str().unwrap();
    assert!(diff.contains("@@"), "应含 hunk 头: {diff}");
    assert!(diff.contains("-two"), "应含删除行: {diff}");
    assert!(diff.contains("+TWO"), "应含新增行: {diff}");
    assert_eq!(value["truncated"], json!(false));
}

/// 未跟踪文件：合成 `--- /dev/null` 全量新增 diff（不依赖 /dev/null 跨平台）。
#[tokio::test]
async fn test_git_diff_未跟踪文件合成全量新增() {
    let tmp = git_repo();
    std::fs::write(tmp.path().join("new.txt"), "hello\nworld\n").unwrap();

    let value = handle_git_diff_request(&json!({
        "cwd": tmp.path(), "path": "new.txt", "untracked": true
    }))
    .await
    .unwrap();
    let diff = value["diff"].as_str().unwrap();
    assert!(diff.starts_with("--- /dev/null"), "应以 /dev/null 开头: {diff}");
    assert!(diff.contains("+hello"), "应含新增行: {diff}");
    assert!(diff.contains("+world"), "应含新增行: {diff}");
}

/// 暂存区差异：staged=true 返回 `git diff --cached` 内容。
#[tokio::test]
async fn test_git_diff_暂存区返回已暂存差异() {
    let tmp = git_repo();
    std::fs::write(tmp.path().join("a.txt"), "one\n").unwrap();
    git_commit_all(&tmp, "init");
    std::fs::write(tmp.path().join("a.txt"), "two\n").unwrap();
    git_run(&tmp, &["add", "a.txt"]);

    let value = handle_git_diff_request(&json!({
        "cwd": tmp.path(), "path": "a.txt", "staged": true
    }))
    .await
    .unwrap();
    let diff = value["diff"].as_str().unwrap();
    assert!(diff.contains("+two"), "暂存 diff 应含新增行: {diff}");
    assert!(diff.contains("-one"), "暂存 diff 应含删除行: {diff}");
}

/// 缺省参数（无 path/cwd）：不报错，返回空 diff。
#[tokio::test]
async fn test_git_diff_缺省参数返回空diff() {
    let result = handle_git_diff_request(&json!({})).await;
    let value = result.expect("缺省参数不应返回 Err");
    assert_eq!(value["diff"], json!(""));
    assert_eq!(value["truncated"], json!(false));
}

// ── unquote_git_path：C 风格引号路径还原 ─────────────────────────────────────

/// 未引号路径原样返回；空格/引号/反斜杠/控制字符/UTF-8 八进制逐项还原。
#[test]
fn test_unquote_git_path_还原引号路径() {
    // 未加引号：原样返回
    assert_eq!(unquote_git_path("a.txt"), "a.txt");
    // 空格路径（porcelain 输出 `"a b.txt"`）
    assert_eq!(unquote_git_path("\"a b.txt\""), "a b.txt");
    // 引号与反斜杠转义
    assert_eq!(unquote_git_path("\"a\\\"b\\\\c\""), "a\"b\\c");
    // 控制字符命名转义
    assert_eq!(unquote_git_path("\"a\\tb\\nc\""), "a\tb\nc");
    assert_eq!(unquote_git_path("\"a\\r\\fb\""), "a\r\u{000c}b");
    // UTF-8 字节八进制（é = C3 A9，逐字节解释后拼回多字节字符）
    assert_eq!(unquote_git_path("\"\\303\\251.txt\""), "é.txt");
    // 八进制最多 3 位：\123 后接 \144 是独立转义（S + d）
    assert_eq!(unquote_git_path("\"\\123\\144\""), "Sd");
    // 空引号
    assert_eq!(unquote_git_path("\"\""), "");
}

// ── peri/git_stage：加入/移出暂存区 ─────────────────────────────────────────

/// 暂存工作区修改：x 变 M、y 复位为空格。
#[tokio::test]
async fn test_git_stage_暂存工作区修改() {
    let tmp = git_repo();
    std::fs::write(tmp.path().join("a.txt"), "one\n").unwrap();
    git_commit_all(&tmp, "init");
    std::fs::write(tmp.path().join("a.txt"), "TWO\n").unwrap();

    let value = handle_git_stage_request(&json!({
        "cwd": tmp.path(), "action": "add", "path": "a.txt"
    }))
    .await
    .unwrap();
    assert_eq!(value["ok"], json!(true));

    let status = handle_git_status_request(&json!({ "cwd": tmp.path() })).await.unwrap();
    let changes = status["changes"].as_array().unwrap();
    assert_eq!(changes[0]["x"], json!("M"));
    assert_eq!(changes[0]["y"], json!(" "));
}

/// 取消暂存：x 复位为空格、y 回 M。
#[tokio::test]
async fn test_git_stage_取消暂存回到工作区() {
    let tmp = git_repo();
    std::fs::write(tmp.path().join("a.txt"), "one\n").unwrap();
    git_commit_all(&tmp, "init");
    std::fs::write(tmp.path().join("a.txt"), "TWO\n").unwrap();
    git_run(&tmp, &["add", "a.txt"]);

    let value = handle_git_stage_request(&json!({
        "cwd": tmp.path(), "action": "unstage", "path": "a.txt"
    }))
    .await
    .unwrap();
    assert_eq!(value["ok"], json!(true));

    let status = handle_git_status_request(&json!({ "cwd": tmp.path() })).await.unwrap();
    let changes = status["changes"].as_array().unwrap();
    assert_eq!(changes[0]["x"], json!(" "));
    assert_eq!(changes[0]["y"], json!("M"));
}

/// 暂存未跟踪文件：?? → A。
#[tokio::test]
async fn test_git_stage_暂存未跟踪文件() {
    let tmp = git_repo();
    std::fs::write(tmp.path().join("new.txt"), "hello\n").unwrap();

    handle_git_stage_request(&json!({
        "cwd": tmp.path(), "action": "add", "path": "new.txt"
    }))
    .await
    .unwrap();

    let status = handle_git_status_request(&json!({ "cwd": tmp.path() })).await.unwrap();
    let changes = status["changes"].as_array().unwrap();
    assert_eq!(changes[0]["x"], json!("A"));
    assert_eq!(changes[0]["y"], json!(" "));
}

/// 取消暂存已暂存的新文件：退回未跟踪（git restore --staged，无需 HEAD 存在）。
#[tokio::test]
async fn test_git_stage_取消暂存暂存新文件() {
    let tmp = git_repo();
    std::fs::write(tmp.path().join("new.txt"), "hello\n").unwrap();
    git_run(&tmp, &["add", "new.txt"]);

    handle_git_stage_request(&json!({
        "cwd": tmp.path(), "action": "unstage", "path": "new.txt"
    }))
    .await
    .unwrap();

    let status = handle_git_status_request(&json!({ "cwd": tmp.path() })).await.unwrap();
    let changes = status["changes"].as_array().unwrap();
    assert_eq!(changes[0]["x"], json!("?"));
    assert_eq!(changes[0]["y"], json!("?"));
}

/// 缺 path 或 action 非法：返回 -32602（而非静默成功）。
#[tokio::test]
async fn test_git_stage_参数校验() {
    let tmp = git_repo();
    let err = handle_git_stage_request(&json!({ "cwd": tmp.path(), "action": "add" }))
        .await
        .unwrap_err();
    assert!(err.message.contains("path"), "应提示缺 path: {:?}", err);

    let err = handle_git_stage_request(&json!({
        "cwd": tmp.path(), "action": "stage", "path": "a.txt"
    }))
    .await
    .unwrap_err();
    assert!(err.message.contains("action"), "应提示 action 非法: {:?}", err);
}

/// 含空格路径：porcelain 输出带 C 引号，解析后须还原真实路径，且可直接用于 stage。
#[tokio::test]
async fn test_git_status_含空格路径去引号并可暂存() {
    let tmp = git_repo();
    std::fs::write(tmp.path().join("a b.txt"), "one\n").unwrap();
    git_commit_all(&tmp, "init");
    std::fs::write(tmp.path().join("a b.txt"), "TWO\n").unwrap();

    let status = handle_git_status_request(&json!({ "cwd": tmp.path() })).await.unwrap();
    let changes = status["changes"].as_array().unwrap();
    assert_eq!(changes[0]["path"], json!("a b.txt"), "应还原为真实路径");

    let ok = handle_git_stage_request(&json!({
        "cwd": tmp.path(), "action": "add", "path": "a b.txt"
    }))
    .await
    .unwrap();
    assert_eq!(ok["ok"], json!(true));

    let status = handle_git_status_request(&json!({ "cwd": tmp.path() })).await.unwrap();
    let changes = status["changes"].as_array().unwrap();
    assert_eq!(changes[0]["x"], json!("M"));
    assert_eq!(changes[0]["y"], json!(" "));
}

/// 丢弃工作区修改：工作区恢复 HEAD，清单清空。
#[tokio::test]
async fn test_git_stage_丢弃工作区修改() {
    let tmp = git_repo();
    std::fs::write(tmp.path().join("a.txt"), "one\n").unwrap();
    git_commit_all(&tmp, "init");
    std::fs::write(tmp.path().join("a.txt"), "TWO\n").unwrap();

    let value = handle_git_stage_request(&json!({
        "cwd": tmp.path(), "action": "discard", "path": "a.txt"
    }))
    .await
    .unwrap();
    assert_eq!(value["ok"], json!(true));

    let content = std::fs::read_to_string(tmp.path().join("a.txt")).unwrap();
    assert_eq!(content, "one\n", "工作区应恢复 HEAD 内容");
    let status = handle_git_status_request(&json!({ "cwd": tmp.path() })).await.unwrap();
    assert_eq!(status["changes"], json!([]), "丢弃后应无变更");
}

/// 丢弃双状态文件：仅清工作区部分，暂存内容保留（checkout -- 从 index 恢复）。
#[tokio::test]
async fn test_git_stage_丢弃双状态仅清工作区() {
    let tmp = git_repo();
    std::fs::write(tmp.path().join("a.txt"), "one\n").unwrap();
    git_commit_all(&tmp, "init");
    std::fs::write(tmp.path().join("a.txt"), "TWO\n").unwrap();
    git_run(&tmp, &["add", "a.txt"]);
    std::fs::write(tmp.path().join("a.txt"), "THREE\n").unwrap();

    handle_git_stage_request(&json!({
        "cwd": tmp.path(), "action": "discard", "path": "a.txt"
    }))
    .await
    .unwrap();

    let content = std::fs::read_to_string(tmp.path().join("a.txt")).unwrap();
    assert_eq!(content, "TWO\n", "工作区应恢复到 index（暂存）内容");
    let status = handle_git_status_request(&json!({ "cwd": tmp.path() })).await.unwrap();
    let changes = status["changes"].as_array().unwrap();
    assert_eq!(changes[0]["x"], json!("M"));
    assert_eq!(changes[0]["y"], json!(" "));
}

/// 未跟踪路径 discard：pathspec 不匹配 → Err 携带 git stderr。
#[tokio::test]
async fn test_git_stage_丢弃未跟踪路径报错() {
    let tmp = git_repo();
    std::fs::write(tmp.path().join("u.txt"), "x\n").unwrap();

    let err = handle_git_stage_request(&json!({
        "cwd": tmp.path(), "action": "discard", "path": "u.txt"
    }))
    .await
    .unwrap_err();
    assert!(err.message.contains("peri/git_stage"), "应带前缀: {:?}", err);
    // 必须携带 git stderr 本体：git checkout 对未跟踪路径报 pathspec 不匹配
    // （"error: pathspec 'u.txt' did not match any file(s) known to git"），
    // 仅断言前缀不足以区分"参数校验错误"与"真实的 git 失败"。
    assert!(
        err.message.contains("pathspec"),
        "应携带 git pathspec 报错: {:?}",
        err
    );
}

/// 已跟踪且无修改的文件 discard：git checkout -- 静默成功（no-op），
/// 返回 ok 且状态保持 clean（不误报错误、不改变清单）。
#[tokio::test]
async fn test_git_stage_无修改文件丢弃为静默noop() {
    let tmp = git_repo();
    std::fs::write(tmp.path().join("a.txt"), "one\n").unwrap();
    git_commit_all(&tmp, "init");

    let value = handle_git_stage_request(&json!({
        "cwd": tmp.path(), "action": "discard", "path": "a.txt"
    }))
    .await
    .unwrap();
    assert_eq!(value["ok"], json!(true));

    let content = std::fs::read_to_string(tmp.path().join("a.txt")).unwrap();
    assert_eq!(content, "one\n", "文件内容不应改变");
    let status = handle_git_status_request(&json!({ "cwd": tmp.path() })).await.unwrap();
    assert_eq!(status["changes"], json!([]), "清单应保持 clean");
}

// ── peri/git_patch：hunk 级 stage/unstage/discard ───────────────────────────

/// 运行 git 并返回 stdout 文本（用于测试内断言 diff 内容）。
fn git_diff_text(tmp: &tempfile::TempDir, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "git {:?} 失败: {:?}", args, out);
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// 把单文件 unified diff 文本拆成"文件头 + 单个 hunk"的 patch 列表。
/// hunk 以 `@@` 行界定；返回的每个 patch = 文件头行 + 一个 hunk 块。
/// 与前端 splitDiff 行为一致（前端组装 patch 后经同一 RPC 应用）。
fn split_diff_hunks(diff: &str) -> Vec<String> {
    let mut header: Vec<&str> = Vec::new();
    let mut hunks: Vec<Vec<&str>> = Vec::new();
    for line in diff.lines() {
        if line.starts_with("@@") {
            hunks.push(vec![line]);
        } else if hunks.is_empty() {
            header.push(line);
        } else {
            hunks.last_mut().unwrap().push(line);
        }
    }
    hunks
        .into_iter()
        .map(|h| {
            let mut p: Vec<String> = header.iter().map(|s| s.to_string()).collect();
            p.extend(h.iter().map(|s| s.to_string()));
            p.join("\n")
        })
        .collect()
}

/// 暂存单块：双 hunk 文件暂存块1 → porcelain MM、暂存区仅块1、工作区仅块2。
/// 注意：两处修改必须相距 >2×上下文行（默认 context=3），否则 git diff 会合并
/// 成单 hunk。20 行文件改第 3/17 行 → 两块（1-6 / 14-20）互不重叠。
#[tokio::test]
async fn test_git_patch_暂存单块() {
    let tmp = git_repo();
    std::fs::write(
        tmp.path().join("a.txt"),
        "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\n17\n18\n19\n20\n",
    )
    .unwrap();
    git_commit_all(&tmp, "init");
    std::fs::write(
        tmp.path().join("a.txt"),
        "1\n2\nTHREE\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\nSEVENTEEN\n18\n19\n20\n",
    )
    .unwrap();

    let diff = git_diff_text(&tmp, &["diff", "--", "a.txt"]);
    let patches = split_diff_hunks(&diff);
    assert_eq!(patches.len(), 2, "应有两块 hunk: {diff}");

    handle_git_patch_request(&json!({
        "cwd": tmp.path(), "action": "stage", "path": "a.txt", "patch": patches[0]
    }))
    .await
    .unwrap();

    let status = handle_git_status_request(&json!({ "cwd": tmp.path() })).await.unwrap();
    let changes = status["changes"].as_array().unwrap();
    assert_eq!(changes[0]["x"], json!("M"), "块1 已暂存");
    assert_eq!(changes[0]["y"], json!("M"), "块2 仍在工作区");

    let staged = git_diff_text(&tmp, &["diff", "--cached", "--", "a.txt"]);
    assert!(staged.contains("+THREE"), "暂存区应含块1: {staged}");
    assert!(!staged.contains("SEVENTEEN"), "暂存区不应含块2: {staged}");
    let work = git_diff_text(&tmp, &["diff", "--", "a.txt"]);
    assert!(work.contains("+SEVENTEEN"), "工作区应含块2: {work}");
    // 注意：git diff 的 hunk 头会把预映像中单词（此处为已暂存的 `THREE`）当作
    // trailing context 拼进 `@@` 行（`@@ -14,7 +14,7 @@ THREE`），故按 `+THREE`
    // 变更行断言，而非裸子串
    assert!(!work.contains("+THREE"), "工作区不应含块1: {work}");
}

/// 取消暂存单块：全量 add 后取消暂存块1 → 块1 回工作区、块2 留暂存区。
#[tokio::test]
async fn test_git_patch_取消暂存单块() {
    let tmp = git_repo();
    std::fs::write(
        tmp.path().join("a.txt"),
        "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\n17\n18\n19\n20\n",
    )
    .unwrap();
    git_commit_all(&tmp, "init");
    std::fs::write(
        tmp.path().join("a.txt"),
        "1\n2\nTHREE\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\nSEVENTEEN\n18\n19\n20\n",
    )
    .unwrap();
    git_run(&tmp, &["add", "a.txt"]);

    let diff = git_diff_text(&tmp, &["diff", "--cached", "--", "a.txt"]);
    let patches = split_diff_hunks(&diff);
    assert_eq!(patches.len(), 2, "应有两块 hunk: {diff}");

    handle_git_patch_request(&json!({
        "cwd": tmp.path(), "action": "unstage", "path": "a.txt", "patch": patches[0]
    }))
    .await
    .unwrap();

    let status = handle_git_status_request(&json!({ "cwd": tmp.path() })).await.unwrap();
    let changes = status["changes"].as_array().unwrap();
    assert_eq!(changes[0]["x"], json!("M"), "块2 仍在暂存");
    assert_eq!(changes[0]["y"], json!("M"), "块1 已回工作区");

    let staged = git_diff_text(&tmp, &["diff", "--cached", "--", "a.txt"]);
    assert!(!staged.contains("THREE"), "块1 应已取消暂存: {staged}");
    assert!(staged.contains("+SEVENTEEN"), "块2 应仍在暂存区: {staged}");
    let work = git_diff_text(&tmp, &["diff", "--", "a.txt"]);
    assert!(work.contains("+THREE"), "块1 应已退回工作区: {work}");
    assert!(!work.contains("SEVENTEEN"), "工作区不应含块2: {work}");
}

/// 丢弃单块：块1 恢复 HEAD、块2 保留。
#[tokio::test]
async fn test_git_patch_丢弃单块() {
    let tmp = git_repo();
    std::fs::write(
        tmp.path().join("a.txt"),
        "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\n17\n18\n19\n20\n",
    )
    .unwrap();
    git_commit_all(&tmp, "init");
    std::fs::write(
        tmp.path().join("a.txt"),
        "1\n2\nTHREE\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\nSEVENTEEN\n18\n19\n20\n",
    )
    .unwrap();

    let diff = git_diff_text(&tmp, &["diff", "--", "a.txt"]);
    let patches = split_diff_hunks(&diff);
    assert_eq!(patches.len(), 2, "应有两块 hunk: {diff}");

    handle_git_patch_request(&json!({
        "cwd": tmp.path(), "action": "discard", "path": "a.txt", "patch": patches[0]
    }))
    .await
    .unwrap();

    let content = std::fs::read_to_string(tmp.path().join("a.txt")).unwrap();
    assert_eq!(
        content,
        "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\nSEVENTEEN\n18\n19\n20\n",
        "块1 应恢复 HEAD、块2 保留"
    );
    let work = git_diff_text(&tmp, &["diff", "--", "a.txt"]);
    assert!(work.contains("+SEVENTEEN"), "块2 应保留: {work}");
    assert!(!work.contains("THREE"), "块1 应已丢弃: {work}");
}

/// 参数校验：缺 patch / 非法 action → Err 带前缀。
#[tokio::test]
async fn test_git_patch_参数校验() {
    let tmp = git_repo();
    let err = handle_git_patch_request(&json!({
        "cwd": tmp.path(), "action": "stage", "path": "a.txt"
    }))
    .await
    .unwrap_err();
    assert!(err.message.contains("patch"), "应提示缺 patch: {:?}", err);

    let err = handle_git_patch_request(&json!({
        "cwd": tmp.path(), "action": "bogus", "path": "a.txt",
        "patch": "diff --git a/a.txt b/a.txt\n"
    }))
    .await
    .unwrap_err();
    assert!(err.message.contains("action"), "应提示 action 非法: {:?}", err);
}

/// patch 内容与文件不符：git apply 失败 → Err 携带 git stderr。
#[tokio::test]
async fn test_git_patch_不匹配patch返回错误() {
    let tmp = git_repo();
    std::fs::write(tmp.path().join("a.txt"), "one\n").unwrap();
    git_commit_all(&tmp, "init");

    let err = handle_git_patch_request(&json!({
        "cwd": tmp.path(), "action": "stage", "path": "a.txt",
        // preimage `-two` 与文件内容 `one` 不符 → git apply 失败（`-one/+GHOST`
        // 会恰好匹配文件内容而成功，index 行的伪哈希 git apply 不会校验）
        "patch": "diff --git a/a.txt b/a.txt\nindex 1111111..2222222 100644\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-two\n+GHOST\n"
    }))
    .await
    .unwrap_err();
    assert!(err.message.contains("peri/git_patch"), "应带前缀: {:?}", err);
}

/// 末行无换行的 patch 往返（I3）：前端 splitDiff 重组会丢失末尾换行，后端
/// `patch.push('\n')` 归一化补回——这是后端唯一偏离字面 spec 的处理。验证：
/// 末行无换行的修改经 stage（git apply --cached）后 porcelain 为 MM（无换行
/// hunk 已暂存、另一 hunk 留工作区），`git diff --cached` 含 `\ No newline at
/// end of file` 标记行，反向 unstage round-trip 后工作区内容与写入内容字节一致
/// （标记行往返不损坏内容）。
#[tokio::test]
async fn test_git_patch_末行无换行往返字节一致() {
    let tmp = git_repo();
    let mut orig = String::new();
    for i in 1..=19 {
        orig.push_str(&format!("line{i}\n"));
    }
    orig.push_str("last-no-nl"); // 末行无换行（std::fs::write 原样写）
    std::fs::write(tmp.path().join("a.txt"), &orig).unwrap();
    git_commit_all(&tmp, "init");

    // 同时改第 10 行（带换行）与末行（无换行）→ git diff 两块 hunk
    let mut modified = String::new();
    for i in 1..=19 {
        if i == 10 {
            modified.push_str("TEN-CHANGED\n");
        } else {
            modified.push_str(&format!("line{i}\n"));
        }
    }
    modified.push_str("LAST-NO-NL"); // 末行也无换行
    std::fs::write(tmp.path().join("a.txt"), &modified).unwrap();

    let diff = git_diff_text(&tmp, &["diff", "--", "a.txt"]);
    assert!(
        diff.contains("\\ No newline at end of file"),
        "diff 应含无换行标记: {diff}"
    );
    let patches = split_diff_hunks(&diff);
    assert_eq!(patches.len(), 2, "应有两块 hunk: {diff}");
    // 文件顺序：第 10 行 hunk 在前、末行无换行 hunk 在后
    assert!(
        patches[1].contains("LAST-NO-NL"),
        "末行 hunk 应含无换行变更: {}",
        patches[1]
    );

    let value = handle_git_patch_request(&json!({
        "cwd": tmp.path(), "action": "stage", "path": "a.txt", "patch": patches[1]
    }))
    .await
    .unwrap();
    assert_eq!(value["ok"], json!(true));

    // porcelain MM：末行 hunk 已暂存、第 10 行 hunk 留工作区
    let status = handle_git_status_request(&json!({ "cwd": tmp.path() })).await.unwrap();
    let changes = status["changes"].as_array().unwrap();
    assert_eq!(changes[0]["x"], json!("M"), "末行 hunk 应已暂存");
    assert_eq!(changes[0]["y"], json!("M"), "第 10 行 hunk 应留工作区");

    // 暂存区含末行变更与无换行标记；工作区 diff 不再含末行变更
    let staged = git_diff_text(&tmp, &["diff", "--cached", "--", "a.txt"]);
    assert!(staged.contains("+LAST-NO-NL"), "暂存区应含末行变更: {staged}");
    assert!(staged.contains("-last-no-nl"), "暂存区应含末行删除: {staged}");
    assert!(
        staged.contains("\\ No newline at end of file"),
        "无换行标记应进入暂存区 diff: {staged}"
    );
    let work = git_diff_text(&tmp, &["diff", "--", "a.txt"]);
    assert!(work.contains("+TEN-CHANGED"), "工作区应含第 10 行变更: {work}");
    assert!(!work.contains("LAST-NO-NL"), "工作区 diff 不应再含末行变更: {work}");

    // 反向 round-trip：把 `git diff --cached`（末行 hunk，含标记行）unstage 回去
    let cached_diff = git_diff_text(&tmp, &["diff", "--cached", "--", "a.txt"]);
    let cached_patches = split_diff_hunks(&cached_diff);
    assert_eq!(cached_patches.len(), 1, "暂存区应只有末行一块: {cached_diff}");
    let value = handle_git_patch_request(&json!({
        "cwd": tmp.path(), "action": "unstage", "path": "a.txt", "patch": cached_patches[0]
    }))
    .await
    .unwrap();
    assert_eq!(value["ok"], json!(true));

    // 暂存区已空、工作区内容与写入内容字节一致（标记行往返无损）
    let staged = git_diff_text(&tmp, &["diff", "--cached", "--", "a.txt"]);
    assert_eq!(staged, "", "unstage 后暂存区应为空");
    let content = std::fs::read(tmp.path().join("a.txt")).unwrap();
    assert_eq!(
        content,
        modified.as_bytes(),
        "round-trip 后工作区内容应字节一致（含末行无换行）"
    );
    // 末行变更回工作区且标记行重新出现在 diff 中
    let work = git_diff_text(&tmp, &["diff", "--", "a.txt"]);
    assert!(work.contains("+LAST-NO-NL"), "末行变更应回工作区: {work}");
    assert!(
        work.contains("\\ No newline at end of file"),
        "无换行标记应重新出现在工作区 diff: {work}"
    );
}

// ── session/download_file：文件下载（base64） ───────────────────────────────

/// 原始字节（含非 UTF-8）经 handle_request 返回 base64，解码还原一致。
#[tokio::test]
async fn test_download_file_经handle_request返回base64() {
    use base64::Engine;
    let tmp = tempfile::TempDir::new().unwrap();
    let payload: Vec<u8> = (0u8..=255).collect();
    std::fs::write(tmp.path().join("bin.dat"), &payload).unwrap();

    let provider_cfg = make_provider_config("p1", "openai", "sk-test", "gpt-4o");
    let peri_config = make_peri_config_with_provider(provider_cfg.clone());
    let provider = LlmProvider::from_config(&peri_config).unwrap();
    let cfg = make_server_config(peri_config, provider, &tmp);
    let mut sessions = HashMap::new();
    let transport: Arc<dyn peri_acp::transport::AcpTransport> = Arc::new(MockTransport);

    let result = handle_request(
        "session/download_file",
        &json!({ "cwd": tmp.path(), "path": "bin.dat" }),
        &cfg,
        &mut sessions,
        &transport,
    )
    .await
    .unwrap();

    assert_eq!(result["filename"], "bin.dat");
    assert_eq!(result["size"], 256);
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(result["base64"].as_str().unwrap())
        .unwrap();
    assert_eq!(decoded, payload, "base64 解码应还原原始字节");
}

/// 缺 path 参数 → -32602 错误。
#[tokio::test]
async fn test_download_file_缺path参数报错() {
    let tmp = tempfile::TempDir::new().unwrap();
    let provider_cfg = make_provider_config("p1", "openai", "sk-test", "gpt-4o");
    let peri_config = make_peri_config_with_provider(provider_cfg.clone());
    let provider = LlmProvider::from_config(&peri_config).unwrap();
    let cfg = make_server_config(peri_config, provider, &tmp);
    let mut sessions = HashMap::new();
    let transport: Arc<dyn peri_acp::transport::AcpTransport> = Arc::new(MockTransport);

    let err = handle_request(
        "session/download_file",
        &json!({ "cwd": tmp.path() }),
        &cfg,
        &mut sessions,
        &transport,
    )
    .await
    .unwrap_err();
    assert!(err.message.contains("missing path"), "应提示缺 path: {:?}", err);
}

// ── peri/git_commit：提交已暂存更改 ─────────────────────────────────────────

/// 暂存后提交：返回 ok 与分支+哈希输出，变更清单随之清空。
#[tokio::test]
async fn test_git_commit_提交暂存更改() {
    let tmp = git_repo();
    std::fs::write(tmp.path().join("a.txt"), "one\n").unwrap();
    git_commit_all(&tmp, "init");
    std::fs::write(tmp.path().join("a.txt"), "TWO\n").unwrap();
    git_run(&tmp, &["add", "a.txt"]);
    // 提交需要身份：注入仓库本地配置（无全局身份时 `git commit` 会失败）
    git_run(&tmp, &["config", "user.email", "test@test"]);
    git_run(&tmp, &["config", "user.name", "test"]);

    let value = handle_git_commit_request(&json!({
        "cwd": tmp.path(), "message": "feat: 修改 a.txt"
    }))
    .await
    .unwrap();
    assert_eq!(value["ok"], json!(true));
    let output = value["output"].as_str().unwrap();
    assert!(output.contains("["), "输出应含分支与哈希: {output}");

    // 已提交 → 变更清单为空
    let status = handle_git_status_request(&json!({ "cwd": tmp.path() })).await.unwrap();
    assert_eq!(status["changes"], json!([]));
}

/// 无暂存内容：返回 Err 而非静默成功。
#[tokio::test]
async fn test_git_commit_无暂存内容返回错误() {
    let tmp = git_repo();
    std::fs::write(tmp.path().join("a.txt"), "one\n").unwrap();
    git_commit_all(&tmp, "init");
    std::fs::write(tmp.path().join("a.txt"), "TWO\n").unwrap();
    // 仅工作区修改，未 add

    let err = handle_git_commit_request(&json!({
        "cwd": tmp.path(), "message": "feat: x"
    }))
    .await
    .unwrap_err();
    assert!(err.message.contains("peri/git_commit"), "应携带前缀: {:?}", err);
    assert!(err.message.len() > "peri/git_commit: ".len(), "应携带 git stderr: {:?}", err);
}

/// 缺 message：返回 -32602。
#[tokio::test]
async fn test_git_commit_缺message返回错误() {
    let tmp = git_repo();
    let err = handle_git_commit_request(&json!({ "cwd": tmp.path() })).await.unwrap_err();
    assert!(err.message.contains("message"), "应提示缺 message: {:?}", err);
}

/// message 带空格/特殊字符：作为字面参数提交（shell 转义不破坏内容）。
#[tokio::test]
async fn test_git_commit_message含特殊字符() {
    let tmp = git_repo();
    std::fs::write(tmp.path().join("a.txt"), "one\n").unwrap();
    git_commit_all(&tmp, "init");
    std::fs::write(tmp.path().join("a.txt"), "TWO\n").unwrap();
    git_run(&tmp, &["add", "a.txt"]);
    git_run(&tmp, &["config", "user.email", "test@test"]);
    git_run(&tmp, &["config", "user.name", "test"]);

    let msg = "feat: add 'quoted' & \"double\" #tag; ok";
    let value = handle_git_commit_request(&json!({
        "cwd": tmp.path(), "message": msg
    }))
    .await
    .unwrap();
    assert_eq!(value["ok"], json!(true));

    // 提交信息原样保留（git log 首行即 message）
    let out = std::process::Command::new("git")
        .args(["log", "-1", "--format=%s"])
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), msg);
}

// ── 会话任务队列（queue/get|add|move|remove|clear）──

fn make_queue_config(tmp: &tempfile::TempDir) -> AcpServerConfig {
    let provider = make_provider_config("a", "openai", "sk-test", "gpt-4o");
    make_server_config(make_peri_config_with_provider(provider.clone()),
        LlmProvider::from_config(&make_peri_config_with_provider(provider)).unwrap(), tmp)
}

#[tokio::test]
async fn queue_add_get_move_remove_clear_flow() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = make_queue_config(&tmp);
    let mut sessions = HashMap::new();
    let transport: Arc<dyn peri_acp::transport::AcpTransport> = Arc::new(MockTransport);
    let sid = "sess-queue-1";
    // add 到 suspend
    let r = handle_request("queue/add", &json!({"sessionId": sid, "text": "t1", "to": "suspend"}), &cfg, &mut sessions, &transport).await.unwrap();
    let q = &r["suspend"];
    assert_eq!(q.as_array().unwrap().len(), 1);
    let item_id = q[0]["id"].as_str().unwrap().to_string();
    // get
    let r = handle_request("queue/get", &json!({"sessionId": sid}), &cfg, &mut sessions, &transport).await.unwrap();
    assert_eq!(r["suspend"].as_array().unwrap().len(), 1);
    // move suspend -> active 首位
    let r = handle_request("queue/move", &json!({"sessionId": sid, "itemId": item_id, "to": "active", "index": 0}), &cfg, &mut sessions, &transport).await.unwrap();
    assert_eq!(r["suspend"].as_array().unwrap().len(), 0);
    assert_eq!(r["active"].as_array().unwrap().len(), 1);
    // remove
    let r = handle_request("queue/remove", &json!({"sessionId": sid, "itemId": item_id}), &cfg, &mut sessions, &transport).await.unwrap();
    assert_eq!(r["active"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn queue_add_missing_params_rejected() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = make_queue_config(&tmp);
    let mut sessions = HashMap::new();
    let transport: Arc<dyn peri_acp::transport::AcpTransport> = Arc::new(MockTransport);
    let e = handle_request("queue/add", &json!({"sessionId": "s"}), &cfg, &mut sessions, &transport).await.unwrap_err();
    assert_eq!(e.code, -32602);
}

#[tokio::test]
async fn queue_missing_item_returns_not_found() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = make_queue_config(&tmp);
    let mut sessions = HashMap::new();
    let transport: Arc<dyn peri_acp::transport::AcpTransport> = Arc::new(MockTransport);
    let e = handle_request("queue/move", &json!({"sessionId": "s", "itemId": "nope", "to": "active", "index": 0}), &cfg, &mut sessions, &transport).await.unwrap_err();
    assert_eq!(e.code, -32602);
}


// ── drain（maybe_advance）诊断：turn 正常完成后移除条目并广播 queue/update ──

/// 记录型 transport：捕获 send_notification 帧（MockTransport 丢弃，无法观察广播）。
#[derive(Default)]
struct RecordingTransport {
    notifications: std::sync::Mutex<Vec<(String, Value)>>,
}

#[async_trait]
impl peri_acp::transport::AcpTransport for RecordingTransport {
    async fn send_request(&self, _method: &str, _params: Value) -> Result<Value, AcpError> {
        Ok(json!({}))
    }
    async fn send_notification(&self, method: &str, params: Value) -> Result<(), AcpError> {
        self.notifications.lock().unwrap().push((method.to_string(), params));
        Ok(())
    }
    async fn recv(&self) -> Option<IncomingMessage> {
        None
    }
    async fn send_response(
        &self,
        _id: RequestId,
        _result: Result<Value, AcpError>,
    ) -> Result<(), AcpError> {
        Ok(())
    }
}

#[tokio::test]
async fn maybe_advance_removes_completed_item_and_broadcasts() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = make_queue_config(&tmp);
    let store = cfg.queue_store.clone();
    // 模拟 queue/run：active 单条目 + 标记 running
    store
        .update("s1", |q| {
            let item = crate::acp_server::QueueItem::new("task A");
            q.running = Some(item.id.clone());
            q.active.push(item);
        })
        .await;
    let recorder = Arc::new(RecordingTransport::default());
    let transport: Arc<dyn peri_acp::transport::AcpTransport> = recorder.clone();
    let registry = crate::acp_server::SessionRegistry::default();
    // turn 正常完成（EndTurn）
    let result: Result<Value, AcpError> = Ok(json!({ "stopReason": "end_turn" }));
    crate::acp_server::queue::maybe_advance(&cfg, &registry, &transport, "s1", &result).await;
    // 服务端必须移除已完成条目
    let q = store.get("s1").await;
    assert!(q.active.is_empty(), "EndTurn 完成后应移除 active 条目，实际 {:?}", q.active);
    assert!(q.running.is_none());
    // 必须广播 queue/update（active 空、running null）
    let notes = recorder.notifications.lock().unwrap();
    let update = notes
        .iter()
        .find(|(m, _)| m == "queue/update")
        .map(|(_, p)| p)
        .expect("应广播 queue/update");
    assert!(update["active"].as_array().map(|a| a.is_empty()).unwrap_or(false));
    assert!(update["running"].is_null());
}

#[tokio::test]
async fn maybe_advance_cancelled_keeps_item_no_broadcast_removal() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = make_queue_config(&tmp);
    let store = cfg.queue_store.clone();
    store
        .update("s2", |q| {
            let item = crate::acp_server::QueueItem::new("task B");
            q.running = Some(item.id.clone());
            q.active.push(item);
        })
        .await;
    let recorder = Arc::new(RecordingTransport::default());
    let transport: Arc<dyn peri_acp::transport::AcpTransport> = recorder.clone();
    let registry = crate::acp_server::SessionRegistry::default();
    // 取消（Ctrl+C）→ 条目保留（可重跑），running 去标记
    let result: Result<Value, AcpError> = Ok(json!({ "stopReason": "Cancelled" }));
    crate::acp_server::queue::maybe_advance(&cfg, &registry, &transport, "s2", &result).await;
    let q = store.get("s2").await;
    assert_eq!(q.active.len(), 1, "取消后条目应保留在 active");
    assert!(q.running.is_none(), "取消后 running 应去标记");
}
