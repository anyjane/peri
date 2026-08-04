//! ACP Server — transport-agnostic request handler.
//!
//! Accepts any [`AcpTransport`] implementation (mpsc for TUI, stdio for IDE),
//! builds and executes ReAct agents, and pushes [`SessionUpdate`] notifications
//! back through the transport.
//!
//! **Cancel architecture**: `session/prompt` execution is spawned into a
//! background tokio task so the main server loop remains responsive to
//! `session/cancel` notifications. Sessions are shared via
//! `Arc<tokio::sync::Mutex<HashMap>>`.

use std::{collections::HashMap, sync::Arc};

pub use peri_acp::session::state_builders::{
    apply_thinking_effort, build_config_options, build_mode_state, parse_permission_mode,
};
use peri_acp::transport::types::IncomingMessage;
use peri_agent::{agent::AgentCancellationToken, interaction::ChannelState, messages::BaseMessage};
use peri_middlewares::prelude::*;

use crate::{app::agent::LlmProvider, config::PeriConfig};

mod notify;
mod prompt;
mod requests;

pub(crate) use notify::{extract_session_id, handle_notification, send_session_info_update};
pub(crate) use prompt::execute_prompt;
pub(crate) use requests::handle_request;

// ── Session state ────────────────────────────────────────────────────────────

pub(crate) struct SessionState {
    #[allow(dead_code)] // session 标识字段，保留供调试
    session_id: String,
    thread_id: String,
    cwd: String,
    history: Vec<BaseMessage>,
    cancel_token: Option<AgentCancellationToken>,
    // ── Frozen session data (populated at creation, immutable thereafter) ──
    pub(crate) frozen: Option<peri_acp::session::executor::FrozenSessionData>,
    /// Recall items from previous turn (injected as <system-reminder> in next user message).
    pub(crate) recall_items: Vec<String>,
    /// Session-scoped agent component pool for reusing heavy objects across prompts.
    pub(crate) agent_pool: peri_acp::session::agent_pool::AgentPool,
}

// ── Server config ────────────────────────────────────────────────────────────

/// All cross-session configuration needed by the ACP server.
#[derive(Clone)]
pub struct AcpServerConfig {
    pub provider: Arc<parking_lot::RwLock<LlmProvider>>,
    pub peri_config: Arc<parking_lot::RwLock<PeriConfig>>,
    pub permission_mode: Arc<SharedPermissionMode>,
    pub cron_scheduler: Option<Arc<parking_lot::Mutex<CronScheduler>>>,
    pub mcp_pool: Option<Arc<peri_middlewares::mcp::McpClientPool>>,
    pub channel_state: Option<Arc<ChannelState>>,
    pub plugin_skill_roots: Vec<peri_middlewares::skills::SkillRoot>,
    pub plugin_agent_dirs: Vec<std::path::PathBuf>,
    pub plugin_hooks: Vec<peri_middlewares::hooks::RegisteredHook>,
    pub hook_groups: Vec<Vec<peri_middlewares::hooks::RegisteredHook>>,
    pub plugin_lsp_servers: Vec<peri_lsp::config::LspServerConfig>,
    pub tool_search_index: Arc<peri_middlewares::tool_search::ToolSearchIndex>,
    pub shared_tools:
        Arc<parking_lot::RwLock<HashMap<String, Arc<dyn peri_agent::tools::BaseTool>>>>,
    pub thread_store: Arc<dyn peri_agent::thread::ThreadStore>,
    pub langfuse_session: Option<Arc<peri_acp::langfuse::LangfuseSession>>,
    pub config_path: std::path::PathBuf,
    /// 共享 SessionManager：用于支撑 cascade cancel 子 agent 与 goal_state。
    ///
    /// TUI 本地仍维护 SessionState（history/frozen/agent_pool 等），但 SubAgent
    /// 注册/注销与 goal_state 通过 SessionManager 中的 AcpSession 记录管理，
    /// 保证 `execute_prompt` 接收 `Some(session_manager)` 时 cascade cancel 生效。
    pub session_manager: peri_acp::session::SessionManager,
}

/// ACP server 装配产物：webui 与 run_tui 共用（builder 见 build_acp_server_bundle）。
pub struct AcpServerBundle {
    pub config: AcpServerConfig,
}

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
    tracing::info!(
        groups = hook_groups.len(),
        total_hooks = flat_hooks.len(),
        "Hook groups assembled for ACP server"
    );

    // Create session-level tool_search_index and shared_tools
    let tool_search_index = Arc::new(peri_middlewares::tool_search::ToolSearchIndex::new());
    let shared_tools = Arc::new(parking_lot::RwLock::new(std::collections::HashMap::new()));

    // 构建 SessionManager：支撑 SubAgent cascade cancel 与 goal_state 跨 prompt 共享。
    // TUI 本地仍维护 SessionState（history/frozen/agent_pool 等），SessionManager
    // 只持有 AcpSession 元数据 + active_agents + goal_state。
    //
    // 关键：session_manager 与 server_config 共享同一 `Arc<RwLock<PeriConfig>>`，
    // 与 ServiceRegistry.peri_config 也是同一 Arc —— Single Source of Truth。
    let shared_peri_config = app.services.peri_config.clone();
    // SessionManager 接收 `Arc<PeriConfig>`（frozen 快照），与 AcpServerConfig
    // 的 `Arc<RwLock<PeriConfig>>` 不同：SessionManager 仅用于 cascade cancel
    // 与 goal_state，不参与热更新，故传一份快照。
    let session_manager_peri_config_snapshot = Arc::new(app.services.peri_config.read().clone());
    let session_manager = peri_acp::session::SessionManager::new(
        app.services.thread_store.clone(),
        provider.clone(),
        session_manager_peri_config_snapshot,
        app.services.permission_mode.clone(),
        None,
    );

    let langfuse_session = {
        if let Some(config) = peri_acp::langfuse::LangfuseConfig::from_env() {
            // 注意：日志文案与原 main.rs 保持一致（含 "(TUI mode)" 字样），
            // 避免破坏依赖该日志的测试/排查。webui 路径会打印相同文案，属预期。
            tracing::info!("Langfuse tracing enabled (TUI mode)");
            peri_acp::langfuse::LangfuseSession::new(config)
                .await
                .map(Arc::new)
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
        // 与 run_tui 原 `config_path: peri_tui::config::config_path()`（main.rs:825）保持一致
        config_path: crate::config::config_path(),
        session_manager,
    };

    Ok(Some(AcpServerBundle { config }))
}

// ── Main server loop ────────────────────────────────────────────────────────

type SharedSessions = Arc<tokio::sync::Mutex<HashMap<String, SessionState>>>;

/// Main ACP server loop. Accepts any `AcpTransport` (mpsc for TUI, stdio for IDE).
///
/// `session/prompt` is spawned into a background task so the loop stays
/// responsive to `session/cancel` and other incoming messages.
pub async fn run_acp_server(
    transport: Arc<dyn peri_acp::transport::AcpTransport>,
    cfg: AcpServerConfig,
) {
    let sessions: SharedSessions = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
    // Per-session prompt serialization lock: ensures that when a prompt completes
    // (state.history updated) the next prompt for the same session sees the updated history.
    let prompt_locks: Arc<tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
        Arc::new(tokio::sync::Mutex::new(HashMap::new()));

    while let Some(msg) = transport.recv().await {
        match msg {
            IncomingMessage::Request { id, method, params } => {
                if method == "session/prompt" {
                    // Spawn long-running prompt execution so the server loop
                    // continues processing session/cancel notifications.
                    let sessions = sessions.clone();
                    let transport = Arc::clone(&transport);
                    let provider = cfg.provider.clone();
                    let peri_config = cfg.peri_config.clone();
                    let permission_mode = cfg.permission_mode.clone();
                    let cron_scheduler = cfg.cron_scheduler.clone();
                    let plugin_skill_roots = cfg.plugin_skill_roots.clone();
                    let plugin_agent_dirs = cfg.plugin_agent_dirs.clone();
                    let hook_groups = cfg.hook_groups.clone();
                    let mcp_pool = cfg.mcp_pool.clone();
                    let channel_state = cfg.channel_state.clone();
                    let tool_search_index = cfg.tool_search_index.clone();
                    let shared_tools = cfg.shared_tools.clone();
                    let plugin_lsp_servers = cfg.plugin_lsp_servers.clone();
                    let thread_store = cfg.thread_store.clone();
                    let prompt_session_id = extract_session_id(&params, "").to_string();
                    let langfuse_session = cfg.langfuse_session.clone();
                    let session_manager = cfg.session_manager.clone();

                    // Extract AgentPool from session, wrap in Arc<Mutex> for
                    // in-place modification inside executor.
                    let pool_arc = {
                        let mut sessions = sessions.lock().await;
                        let pool = sessions
                            .get_mut(&prompt_session_id)
                            .map(|s| {
                                std::mem::replace(
                                    &mut s.agent_pool,
                                    peri_acp::session::agent_pool::AgentPool::new(),
                                )
                            })
                            .unwrap_or_default();
                        Arc::new(parking_lot::Mutex::new(pool))
                    };

                    let prompt_lock = {
                        let mut locks = prompt_locks.lock().await;
                        locks
                            .entry(prompt_session_id.clone())
                            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                            .clone()
                    };

                    tokio::spawn(async move {
                        // Serialize prompts per session: wait for any in-flight prompt to finish
                        // so that state.history is up-to-date when this prompt reads it.
                        let _guard = prompt_lock.lock().await;
                        let result = execute_prompt(
                            params,
                            &sessions,
                            &provider,
                            &peri_config,
                            &permission_mode,
                            cron_scheduler,
                            &plugin_skill_roots,
                            &plugin_agent_dirs,
                            &hook_groups,
                            mcp_pool,
                            channel_state,
                            tool_search_index,
                            shared_tools,
                            &plugin_lsp_servers,
                            &transport,
                            &thread_store,
                            langfuse_session,
                            pool_arc.clone(),
                            session_manager,
                        )
                        .await;

                        // Prediction: agent 成功完成后发起预测输入请求
                        if result.is_ok() {
                            let pred_transport = Arc::clone(&transport);
                            let pred_session_id = prompt_session_id.clone();
                            let pred_provider = provider.clone();
                            let pred_sessions = sessions.clone();

                            tokio::spawn(async move {
                                tracing::debug!("Prediction task started");
                                // 从 session 获取最新历史
                                let (history, cwd) = {
                                    let sessions = pred_sessions.lock().await;
                                    match sessions.get(&pred_session_id) {
                                        Some(s) => (s.history.clone(), s.cwd.clone()),
                                        None => {
                                            tracing::debug!("Prediction: session not found");
                                            return;
                                        }
                                    }
                                };

                                // 取最近 10 条消息作为上下文（排除 System 消息）
                                let recent: Vec<_> = history
                                    .iter()
                                    .rev()
                                    .filter(|m| !m.is_system())
                                    .take(10)
                                    .cloned()
                                    .collect();
                                let recent: Vec<_> = recent.into_iter().rev().collect();

                                if recent.is_empty() {
                                    tracing::debug!("Prediction: no recent messages");
                                    return;
                                }
                                tracing::debug!(count = recent.len(), "Prediction: got messages");

                                // 直接复用已构建的 LlmProvider（绕过 from_config）
                                let llm_provider = pred_provider.read().clone();
                                tracing::debug!("Prediction: LLM provider ready");

                                // Facade：agent 构建与执行统一由 peri-acp executor 承担，
                                // TUI 层不再直接构建 ReActAgent（遵守 CLAUDE.md [TRAP]）。
                                let result = peri_acp::session::executor::execute_prediction(
                                    llm_provider,
                                    recent,
                                    &cwd,
                                )
                                .await;

                                match result {
                                    Ok(text) => {
                                        if !text.is_empty() {
                                            tracing::debug!(%text, "Prediction ready, sending notification");
                                            let _ = pred_transport
                                                .send_notification(
                                                    "peri/prediction_ready",
                                                    serde_json::json!({
                                                        "sessionId": pred_session_id,
                                                        "text": text,
                                                    }),
                                                )
                                                .await;
                                        } else {
                                            tracing::debug!("Prediction: LLM returned empty text");
                                        }
                                    }
                                    Err(peri_acp::session::executor::PredictionError::Failed(
                                        e,
                                    )) => {
                                        tracing::debug!(error = %e, "Prediction fork failed");
                                    }
                                    Err(peri_acp::session::executor::PredictionError::Timeout) => {
                                        tracing::debug!("Prediction fork timed out (30s)");
                                    }
                                }
                            });
                        }

                        // Restore AgentPool back into session
                        if let Ok(mutex) = Arc::try_unwrap(pool_arc) {
                            let mut sessions = sessions.lock().await;
                            if let Some(state) = sessions.get_mut(&prompt_session_id) {
                                state.agent_pool = mutex.into_inner();
                            }
                        }

                        let _ = transport.send_response(id, result).await;
                        if !prompt_session_id.is_empty() {
                            send_session_info_update(transport.as_ref(), &prompt_session_id).await;
                        }
                    });
                } else {
                    let mut sessions = sessions.lock().await;
                    let result =
                        handle_request(&method, &params, &cfg, &mut sessions, transport.as_ref())
                            .await;
                    let _ = transport.send_response(id, result).await;
                }
            }
            IncomingMessage::Notification { method, params } => {
                let sessions = sessions.lock().await;
                handle_notification(&method, &params, &sessions, &cfg);
            }
            IncomingMessage::Response { .. } => {
                // Responses are routed internally by the transport's pending map.
            }
        }
    }
}
