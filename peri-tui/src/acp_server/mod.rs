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

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

pub use peri_acp::session::state_builders::{
    apply_profile_effort, apply_thinking_effort, build_config_options, build_mode_state,
    parse_permission_mode,
};
use peri_acp::transport::types::{AcpError, IncomingMessage};
use peri_agent::{agent::AgentCancellationToken, interaction::ChannelState, messages::BaseMessage};
use peri_middlewares::prelude::*;

use crate::{app::agent::LlmProvider, config::PeriConfig};
use peri_acp_types::event_data::PredictionAction;

mod notify;
mod prompt;
mod requests;

pub(crate) use notify::{extract_session_id, handle_notification, send_session_info_update};
pub(crate) use prompt::run_prompt;
pub(crate) use requests::handle_request;

// ── Session state ────────────────────────────────────────────────────────────

pub(crate) struct SessionState {
    #[allow(dead_code)] // session 标识字段，保留供调试
    session_id: String,
    thread_id: String,
    cwd: String,
    pub(crate) history: Vec<BaseMessage>,
    cancel_token: Option<AgentCancellationToken>,
    // ── Frozen session data (populated at creation, immutable thereafter) ──
    pub(crate) frozen: Option<peri_acp::session::executor::FrozenSessionData>,
    /// Recall items from previous turn (injected as <system-reminder> in next user message).
    pub(crate) recall_items: Vec<String>,
    /// Session-scoped agent component pool for reusing heavy objects across prompts.
    pub(crate) agent_pool: peri_acp::session::agent_pool::AgentPool,
    /// Session 级 WorkflowMiddleware（session/new 时创建，跨 turn 复用）。
    pub(crate) workflow_middleware: Option<Arc<peri_middlewares::workflow::WorkflowMiddleware>>,
    // ── Prediction 写入的会话元数据（MVP：仅存储，不展示）──
    /// 预测生成的会话标题（未来 /rename 与标题栏显示使用）。
    pub(crate) title: Option<String>,
    /// 预测生成的会话标签（未来按标签检索使用）。
    pub(crate) tags: Vec<String>,
}

// ── Server config ────────────────────────────────────────────────────────────

/// All cross-session configuration needed by the ACP server.
///
/// `Clone` 用于 Web 单连接槽位复用（`run_acp_ws` 连接断开后归还配置，
/// 使浏览器自动重连可恢复）。全部字段为 Arc/Vec/PathBuf 等低成本 Clone，
/// 无所有权单例；共享状态（provider/mcp_pool/session_manager 等）本身即 Arc。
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
    pub plugin_loaded: Vec<peri_middlewares::plugin::LoadedPlugin>,
    pub hook_groups: Vec<Vec<peri_middlewares::hooks::RegisteredHook>>,
    pub plugin_lsp_servers: Vec<peri_lsp::config::LspServerConfig>,
    pub tool_search_index: Arc<peri_middlewares::tool_search::ToolSearchIndex>,
    pub shared_tools:
        Arc<parking_lot::RwLock<BTreeMap<String, Arc<dyn peri_agent::tools::BaseTool>>>>,
    pub thread_store: Arc<dyn peri_agent::thread::ThreadStore>,
    pub langfuse_session: Option<Arc<peri_acp::langfuse::LangfuseSession>>,
    pub config_path: std::path::PathBuf,
    /// 共享 SessionManager：用于支撑 cascade cancel 子 agent 与 goal_state。
    ///
    /// TUI 本地仍维护 SessionState（history/frozen/agent_pool 等），但 SubAgent
    /// 注册/注销与 goal_state 通过 SessionManager 中的 AcpSession 记录管理，
    /// 保证 `run_session_loop` 接收 `Some(session_manager)` 时 cascade cancel 生效。
    pub session_manager: peri_acp::session::SessionManager,
    /// 当前活跃工作目录（`workspace/list_dirs` 默认基准；TUI/stdio 为启动目录）。
    pub active_cwd: String,
    /// Web 模式工作区切换回调（None = TUI/stdio，`workspace/open` 返回不支持）。
    pub workspace_switch: Option<Arc<dyn WorkspaceSwitch>>,
}

/// 工作区切换回调：`workspace/open` 请求经 `handle_request` 转发到这里。
///
/// Web 层实现：校验目录 → 取消在途 prompt → `build_web_acp_config(new_cwd)`
/// 重建运行时 → 写入 `WebServerState.acp_config` 槽位 → 返回 `{ok, reconnect}`。
/// TUI/stdio 不设置（None），`workspace/open` 返回「不支持」错误。
#[async_trait::async_trait]
pub trait WorkspaceSwitch: Send + Sync {
    async fn switch(&self, cwd: &str) -> Result<serde_json::Value, AcpError>;
}

// ── Main server loop ────────────────────────────────────────────────────────

pub(crate) type SharedSessions = Arc<tokio::sync::Mutex<HashMap<String, SessionState>>>;
pub(crate) type SharedPromptLocks =
    Arc<tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>;

/// 进程级会话注册表：跨连接存活。
///
/// - TUI：`launch.rs` 创建一次（等效进程级）。
/// - Web：`run_web_server` 创建一次存入 `WebServerState`；每个 `/ws/acp` 连接的
///   `run_acp_server` 共享同一实例。WS 断开只销毁该连接的 server task，会话状态
///   （SessionState）与 per-session prompt 串行锁保留，重连 `session/load` 复用。
#[derive(Clone, Default)]
pub struct SessionRegistry {
    pub(crate) sessions: SharedSessions,
    pub(crate) prompt_locks: SharedPromptLocks,
}

impl SessionRegistry {
    /// 取消所有在途 prompt（协作式 `cancel()`），返回被取消的 prompt 数。
    ///
    /// 供连接断开清理与 takeover 复用。被取消的任务自行收尾：写回 partial history、
    /// 清 `cancel_token`、释放 transport Arc → 旧 socket 随之关闭。会话状态本身
    /// 保留（重连 `session/load` 复用）。
    pub(crate) async fn cancel_all_inflight(&self) -> usize {
        let sessions = self.sessions.lock().await;
        let tokens: Vec<AgentCancellationToken> = sessions
            .values()
            .filter_map(|s| s.cancel_token.clone())
            .collect();
        let count = tokens.len();
        for token in &tokens {
            token.cancel();
        }
        count
    }
}

/// Main ACP server loop. Accepts any `AcpTransport` (mpsc for TUI, stdio for IDE).
///
/// `session/prompt` is spawned into a background task so the loop stays
/// responsive to `session/cancel` and other incoming messages.
pub async fn run_acp_server(
    transport: Arc<dyn peri_acp::transport::AcpTransport>,
    cfg: AcpServerConfig,
    registry: SessionRegistry,
) {
    // sessions / prompt_locks 由调用方以进程级持有（SessionRegistry），本函数只借用：
    // 连接断开销毁的只是本 task，不销毁会话状态（Web 重连后复用同一份）。
    // 用 Arc clone 保留 registry 完整所有权，供收尾时 `cancel_all_inflight` 使用。
    let sessions = registry.sessions.clone();
    // Per-session prompt serialization lock: ensures that when a prompt completes
    // (state.history updated) the next prompt for the same session sees the updated history.
    let prompt_locks = registry.prompt_locks.clone();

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
                    let plugin_loaded = cfg.plugin_loaded.clone();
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
                    let pred_caps_registry = session_manager.caps_registry();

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
                        let result = run_prompt(
                            params,
                            &sessions,
                            &provider,
                            &peri_config,
                            &permission_mode,
                            cron_scheduler,
                            &plugin_skill_roots,
                            &plugin_agent_dirs,
                            &plugin_loaded,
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
                            let pred_thread_store = thread_store.clone();

                            tokio::spawn(async move {
                                tracing::debug!("Prediction task started");
                                // 从 session 获取最新历史与当前标题
                                let (history, cwd, current_title) = {
                                    let sessions = pred_sessions.lock().await;
                                    match sessions.get(&pred_session_id) {
                                        Some(s) => {
                                            (s.history.clone(), s.cwd.clone(), s.title.clone())
                                        }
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
                                // TUI 层不再直接构建 Agent（遵守 CLAUDE.md [TRAP]）。
                                let result = peri_acp::session::executor::execute_prediction(
                                    llm_provider,
                                    recent,
                                    &cwd,
                                    current_title.as_deref(),
                                )
                                .await;

                                match result {
                                    Ok(actions) => {
                                        if actions.is_empty() {
                                            tracing::debug!("Prediction: empty actions");
                                            return;
                                        }
                                        // 元数据动作写入 session 状态；标题变更待持久化并推送
                                        let mut applied_title: Option<String> = None;
                                        {
                                            let mut sessions = pred_sessions.lock().await;
                                            if let Some(state) = sessions.get_mut(&pred_session_id)
                                            {
                                                for action in &actions {
                                                    match action {
                                                        PredictionAction::SetTitle { title } => {
                                                            let title = title.trim();
                                                            if !title.is_empty() {
                                                                state.title =
                                                                    Some(title.to_string());
                                                                applied_title =
                                                                    Some(title.to_string());
                                                            }
                                                        }
                                                        PredictionAction::AddTag { tag }
                                                            if !state.tags.contains(tag) =>
                                                        {
                                                            state.tags.push(tag.clone());
                                                        }
                                                        _ => {}
                                                    }
                                                }
                                            }
                                        }
                                        // 标题变更：持久化到 thread store，并推送 session/update
                                        // 供标题栏与外部客户端刷新（与 session/rename 行为一致）
                                        if let Some(title) = applied_title {
                                            if let Err(e) = pred_thread_store
                                                .update_title(&pred_session_id, &title)
                                                .await
                                            {
                                                tracing::warn!(
                                                    session_id = %pred_session_id,
                                                    error = %e,
                                                    "Prediction: failed to persist title"
                                                );
                                            }
                                            notify::send_session_info_update_with_title(
                                                pred_transport.as_ref(),
                                                &pred_session_id,
                                                Some(&title),
                                            )
                                            .await;
                                        }
                                        let caps = pred_caps_registry
                                            .get(&pred_session_id)
                                            .map(|r| r.clone())
                                            .unwrap_or_default();
                                        if caps.prediction {
                                            // text 字段取首个 Placeholder（兼容旧消费方）
                                            let text = actions
                                                .iter()
                                                .find_map(|a| match a {
                                                    PredictionAction::Placeholder { text } => {
                                                        Some(text.clone())
                                                    }
                                                    _ => None,
                                                })
                                                .unwrap_or_default();
                                            let actions_json: Vec<serde_json::Value> = actions
                                                .iter()
                                                .filter_map(|a| serde_json::to_value(a).ok())
                                                .collect();
                                            tracing::debug!(
                                                count = actions.len(),
                                                "Prediction ready, sending notification"
                                            );
                                            let _ = pred_transport
                                                .send_notification(
                                                    "peri/prediction_ready",
                                                    serde_json::json!({
                                                        "sessionId": pred_session_id,
                                                        "text": text,
                                                        "actions": actions_json,
                                                    }),
                                                )
                                                .await;
                                        } else {
                                            tracing::debug!(
                                                "Prediction ready but cap not declared, suppressing notification"
                                            );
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
                } else if method == "peri/shell" {
                    // Web 客户端 `!cmd` 本地 shell 执行。spawn 执行（最长 60s），
                    // 不阻塞 ACP 循环（session/cancel 等仍可处理）、不持有 sessions 锁、
                    // 不创建会话、不经 agent/LLM。结果以同步响应返回。
                    let transport = Arc::clone(&transport);
                    tokio::spawn(async move {
                        let result = requests::handle_shell_request(&params).await;
                        let _ = transport.send_response(id, result).await;
                    });
                } else {
                    let result = if method == "workspace/open" {
                        // workspace/open 的 switcher 实现会调用 cancel_all_inflight()
                        // （需取 sessions 锁），而本 else 分支持有同一把锁 → 死锁。
                        // 该 handler 不使用 sessions，脱离锁分发（switcher 内部自持
                        // acp_config 槽位锁，与外层 registry 锁无交集）。
                        handle_request(
                            &method,
                            &params,
                            &cfg,
                            &mut std::collections::HashMap::new(),
                            &transport,
                        )
                        .await
                    } else {
                        let mut sessions = sessions.lock().await;
                        handle_request(&method, &params, &cfg, &mut sessions, &transport).await
                    };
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
    // ── 连接断开清理：取消所有在途 prompt（协作式）。──
    // 会话状态保留供重连复用；被取消的 prompt 任务自行收尾（写回 partial
    // history、清 cancel_token、释放 transport Arc → 旧 socket 随之关闭）。
    let count = registry.cancel_all_inflight().await;
    if count > 0 {
        tracing::info!(count, "ACP connection closed: cancelled in-flight prompts");
    }
}

/// 测试辅助：构造一个挂有 cancel_token 的 SessionState（web 接管/断线测试用）。
#[cfg(test)]
pub(crate) fn make_session_state_with_cancel(
    session_id: &str,
    token: AgentCancellationToken,
) -> SessionState {
    SessionState {
        session_id: session_id.to_string(),
        thread_id: session_id.to_string(),
        cwd: "/tmp".to_string(),
        history: Vec::new(),
        cancel_token: Some(token),
        frozen: None,
        recall_items: Vec::new(),
        agent_pool: peri_acp::session::agent_pool::AgentPool::new(),
        workflow_middleware: None,
        title: None,
        tags: Vec::new(),
    }
}
