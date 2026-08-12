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
use peri_acp::transport::types::{AcpError, IncomingMessage, RequestId};
use peri_agent::{agent::AgentCancellationToken, interaction::ChannelState, messages::BaseMessage};
use peri_middlewares::prelude::*;

use crate::{app::agent::LlmProvider, config::PeriConfig};
use peri_acp_types::event_data::PredictionAction;

mod notify;
mod prompt;
mod queue;
mod requests;

pub(crate) use notify::{extract_session_id, handle_notification, send_session_info_update};
pub(crate) use queue::{
    QueueItem, SessionQueue, SessionQueueStore, decide_advance, queue_dir, send_queue_update,
    snapshot_json,
};
pub(crate) use prompt::run_prompt;
pub(crate) use requests::handle_request;

// ── Session state ────────────────────────────────────────────────────────────

pub(crate) struct SessionState {
    #[allow(dead_code)] // session 标识字段，保留供调试
    session_id: String,
    thread_id: String,
    /// 会话工作目录：workspace 切换时用于裁剪属于旧工作区的会话（web/mod.rs）。
    pub(crate) cwd: String,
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
    /// 会话任务队列存储（进程级共享；Web 模式跨连接存活）。
    pub queue_store: Arc<SessionQueueStore>,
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

/// 为某会话 spawn 一条 prompt 执行任务：提取 AgentPool → 取 per-session 串行锁 →
/// `tokio::spawn(run_prompt → 恢复 pool → prediction → 队列 drain)`。
/// 供 `session/prompt` 分发、`queue/run` 与自动排空复用。`id` 为 `Some` 时任务完成
/// 后经 `transport.send_response(id, result)` 回包（`session/prompt`/`queue/run`）；
/// 自动排空无客户端请求，传 `None`。随后推送 `session/update`。
async fn spawn_prompt_task(
    cfg: &AcpServerConfig,
    registry: &SessionRegistry,
    transport: Arc<dyn peri_acp::transport::AcpTransport>,
    params: serde_json::Value,
    id: Option<RequestId>,
) {
    let sessions = registry.sessions.clone();
    let prompt_locks = registry.prompt_locks.clone();
    let prompt_session_id = extract_session_id(&params, "").to_string();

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

    let cfg = cfg.clone();
    // 自动排空需在任务内再次 spawn 下一条 prompt（maybe_advance → spawn_prompt_task），
    // 因此把 registry 以所有权克隆进 async 块（&registry 非 'static，无法直接捕获）。
    let registry = registry.clone();
    let pred_caps_registry = cfg.session_manager.caps_registry();
    tokio::spawn(async move {
        // Serialize prompts per session: wait for any in-flight prompt to finish
        // so that state.history is up-to-date when this prompt reads it.
        let _guard = prompt_lock.lock().await;
        let result = run_prompt(
            params,
            &sessions,
            &cfg.provider,
            &cfg.peri_config,
            &cfg.permission_mode,
            cfg.cron_scheduler.clone(),
            &cfg.plugin_skill_roots,
            &cfg.plugin_agent_dirs,
            &cfg.plugin_loaded,
            &cfg.hook_groups,
            cfg.mcp_pool.clone(),
            cfg.channel_state.clone(),
            cfg.tool_search_index.clone(),
            cfg.shared_tools.clone(),
            &cfg.plugin_lsp_servers,
            &transport,
            &cfg.thread_store,
            cfg.langfuse_session.clone(),
            pool_arc.clone(),
            cfg.session_manager.clone(),
        )
        .await;

        // Restore AgentPool back into session
        if let Ok(mutex) = Arc::try_unwrap(pool_arc) {
            let mut sessions = sessions.lock().await;
            if let Some(state) = sessions.get_mut(&prompt_session_id) {
                state.agent_pool = mutex.into_inner();
            }
        }

        // ── 队列自动排空：EndTurn 成功 → 取 active 下一个；取消/出错 → 保留不排空 ──
        crate::acp_server::queue::maybe_advance(
            &cfg, &registry, &transport, &prompt_session_id, &result,
        )
        .await;

        // Prediction: agent 成功完成后发起预测输入请求
        if result.is_ok() {
            let pred_transport = Arc::clone(&transport);
            let pred_session_id = prompt_session_id.clone();
            let pred_provider = cfg.provider.clone();
            let pred_sessions = sessions.clone();
            let pred_thread_store = cfg.thread_store.clone();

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

        if let Some(id) = id {
            let _ = transport.send_response(id, result).await;
        }
        if !prompt_session_id.is_empty() {
            send_session_info_update(transport.as_ref(), &prompt_session_id).await;
        }
    });
}

/// Main ACP server loop. Accepts any `AcpTransport` (mpsc for TUI, stdio for IDE).
///
/// `session/prompt` is spawned into a background task so the loop stays
/// responsive to `session/cancel` and other incoming messages.
///
/// `cancel_on_close`：连接断开收尾时是否执行全局 `cancel_all_inflight()`。
/// 会话生命周期解耦后 registry 是进程级共享的，若被新连接（重连/接管）替换的
/// 旧连接在收尾时无条件全局取消，会误杀新连接刚启动的在途 prompt。web 层在
/// 新连接登记时把旧连接的开关置 false；TUI/stdio 等单连接调用方恒传 `true`
/// （断开即取消，语义不变）。
pub async fn run_acp_server(
    transport: Arc<dyn peri_acp::transport::AcpTransport>,
    cfg: AcpServerConfig,
    registry: SessionRegistry,
    cancel_on_close: Arc<std::sync::atomic::AtomicBool>,
) {
    // sessions / prompt_locks 由调用方以进程级持有（SessionRegistry），本函数只借用：
    // 连接断开销毁的只是本 task，不销毁会话状态（Web 重连后复用同一份）。
    // 用 Arc clone 保留 registry 完整所有权，供收尾时 `cancel_all_inflight` 使用。
    let sessions = registry.sessions.clone();
    // Per-session prompt serialization lock: ensures that when a prompt completes
    // (state.history updated) the next prompt for the same session sees the updated history.
    let prompt_locks = registry.prompt_locks.clone();
    // 连接级取消令牌：断线/接管时取消本连接的 `peri/shell` 等 detached 子任务
    // （此前仅 prompt 有 cancel token，shell 任务断线后仍跑满 60s）。
    let connection_cancel = tokio_util::sync::CancellationToken::new();

    while let Some(msg) = transport.recv().await {
        match msg {
            IncomingMessage::Request { id, method, params } => {
                if method == "session/prompt" {
                    // Spawn long-running prompt execution so the server loop
                    // continues processing session/cancel notifications.
                    spawn_prompt_task(&cfg, &registry, Arc::clone(&transport), params.clone(), Some(id))
                        .await;
                } else if method == "queue/run" {
                    // 手动触发排空：空闲（无在途）且 active 非空 → 标记第一个 active 为
                    // running（条目保留在 active，turn 完成后由 decide_advance 移除/续跑）。
                    let sid = extract_session_id(&params, "").to_string();
                    tracing::info!(session_id = %sid, "queue/run: manual drain trigger");
                    if sid.is_empty() {
                        let _ = transport
                            .send_response(
                                id,
                                Err(AcpError::new(-32602, "missing sessionId")),
                            )
                            .await;
                        continue;
                    }
                    let store = cfg.queue_store.clone();
                    // `_running_id`/`_q2` 未使用：任务文本由下方 `store.get(&sid)` 重取。
                    let (started, _running_id) = {
                        let q = store.get(&sid).await;
                        tracing::info!(
                            session_id = %sid,
                            active = q.active.len(),
                            running = ?q.running,
                            "queue/run: state before start"
                        );
                        if q.running.is_some() {
                            (false, None) // 已有在途任务（prompt 正在跑），不重复启动
                        } else if let Some(first) = q.active.first() {
                            let first_id = first.id.clone();
                            let _q2 =
                                store.update(&sid, |cur| cur.running = Some(first_id.clone()))
                                    .await;
                            (true, Some(first_id))
                        } else {
                            (false, None) // active 空
                        }
                    };
                    tracing::info!(session_id = %sid, started, running = ?_running_id, "queue/run: start decision");
                    if started {
                        // running 条目此刻仍在 active 中（一致性：仅 turn 结束时移除）
                        let q = store.get(&sid).await;
                        let text = q
                            .active
                            .iter()
                            .find(|i| Some(&i.id) == q.running.as_ref())
                            .map(|i| i.text.clone())
                            .unwrap_or_default();
                        if !text.is_empty() {
                            let params = serde_json::json!({
                                "sessionId": sid,
                                "message": { "content": text },
                            });
                            spawn_prompt_task(
                                &cfg,
                                &registry,
                                Arc::clone(&transport),
                                params,
                                Some(id.clone()),
                            )
                            .await;
                        }
                    }
                    let q = store.get(&sid).await;
                    let _ = transport
                        .send_response(
                            id,
                            Ok(serde_json::json!({
                                "started": started,
                                "active": q.active,
                                "suspend": q.suspend,
                                "running": q.running,
                            })),
                        )
                        .await;
                    send_queue_update(transport.as_ref(), &sid, &q).await;
                } else if method == "peri/shell" {
                    // Web 客户端 `!cmd` 本地 shell 执行。spawn 执行（最长 60s），
                    // 不阻塞 ACP 循环（session/cancel 等仍可处理）、不持有 sessions 锁、
                    // 不创建会话、不经 agent/LLM。结果以同步响应返回。
                    let transport = Arc::clone(&transport);
                    let shell_cancel = connection_cancel.clone();
                    tokio::spawn(async move {
                        // 连接断开即取消：避免断线后 shell 仍跑满 60s（孤儿任务）。
                        // 并发的 `bash -c` 由信号量限制（防止 N 个 60s 命令拖垮服务器）。
                        let result = tokio::select! {
                            r = requests::handle_shell_request(&params) => r,
                            _ = shell_cancel.cancelled() => {
                                Err(AcpError::new(-32800, "peri/shell: connection closed"))
                            }
                        };
                        let _ = transport.send_response(id, result).await;
                    });
                } else if method == "peri/git_info" {
                    // Web 客户端顶部信息栏查询当前工作区 git 分支。轻量探测（2s
                    // 超时），spawn 执行不阻塞 ACP 循环、不持 sessions 锁、不创建
                    // 会话、不经 agent/LLM。结果以同步响应返回。
                    let transport = Arc::clone(&transport);
                    let git_cancel = connection_cancel.clone();
                    tokio::spawn(async move {
                        let result = tokio::select! {
                            r = requests::handle_git_info_request(&params) => r,
                            _ = git_cancel.cancelled() => {
                                Err(AcpError::new(-32800, "peri/git_info: connection closed"))
                            }
                        };
                        let _ = transport.send_response(id, result).await;
                    });
                } else if method == "peri/git_status" {
                    // Web 客户端"变更"面板查询当前工作区 git 修改清单。只读轻量
                    // 探测（5s 超时），spawn 执行不阻塞 ACP 循环、不持 sessions 锁、
                    // 不创建会话、不经 agent/LLM。结果以同步响应返回。
                    let transport = Arc::clone(&transport);
                    let git_cancel = connection_cancel.clone();
                    tokio::spawn(async move {
                        let result = tokio::select! {
                            r = requests::handle_git_status_request(&params) => r,
                            _ = git_cancel.cancelled() => {
                                Err(AcpError::new(-32800, "peri/git_status: connection closed"))
                            }
                        };
                        let _ = transport.send_response(id, result).await;
                    });
                } else if method == "peri/git_diff" {
                    // Web 客户端"变更"面板查看单文件 diff 内容。只读（仅 git diff /
                    // 读文件，不改写工作区），5s 超时，spawn 执行不阻塞 ACP 循环、
                    // 不持 sessions 锁、不创建会话、不经 agent/LLM。同步响应返回。
                    let transport = Arc::clone(&transport);
                    let git_cancel = connection_cancel.clone();
                    tokio::spawn(async move {
                        let result = tokio::select! {
                            r = requests::handle_git_diff_request(&params) => r,
                            _ = git_cancel.cancelled() => {
                                Err(AcpError::new(-32800, "peri/git_diff: connection closed"))
                            }
                        };
                        let _ = transport.send_response(id, result).await;
                    });
                } else if method == "peri/git_stage" {
                    // Web 客户端"变更"面板把文件加入暂存区/取消暂存（git add /
                    // git reset --）。单文件写操作（改写 index），5s 超时，
                    // spawn 执行不阻塞 ACP 循环、不持 sessions 锁、不创建会话、
                    // 不经 agent/LLM。失败以 Err 返回，由客户端 toast 展示。
                    let transport = Arc::clone(&transport);
                    let git_cancel = connection_cancel.clone();
                    tokio::spawn(async move {
                        let result = tokio::select! {
                            r = requests::handle_git_stage_request(&params) => r,
                            _ = git_cancel.cancelled() => {
                                Err(AcpError::new(-32800, "peri/git_stage: connection closed"))
                            }
                        };
                        let _ = transport.send_response(id, result).await;
                    });
                } else if method == "peri/git_patch" {
                    // Web 客户端"变更"面板 hunk 级暂存/取消暂存/丢弃（git apply
                    // --cached [--reverse]，patch 经 stdin 管道）。单文件写操作，
                    // 5s 超时，spawn 执行不阻塞 ACP 循环、不持 sessions 锁、不创建
                    // 会话、不经 agent/LLM。失败以 Err 返回，由客户端 toast 展示。
                    let transport = Arc::clone(&transport);
                    let git_cancel = connection_cancel.clone();
                    tokio::spawn(async move {
                        let result = tokio::select! {
                            r = requests::handle_git_patch_request(&params) => r,
                            _ = git_cancel.cancelled() => {
                                Err(AcpError::new(-32800, "peri/git_patch: connection closed"))
                            }
                        };
                        let _ = transport.send_response(id, result).await;
                    });
                } else if method == "peri/git_commit" {
                    // Web 客户端"变更"面板提交已暂存更改（git commit -m）。单仓库
                    // 写操作，15s 超时（pre-commit 钩子可能耗时），spawn 执行不阻塞
                    // ACP 循环、不持 sessions 锁、不创建会话、不经 agent/LLM。
                    // 失败以 Err 返回，由客户端 toast 展示。
                    let transport = Arc::clone(&transport);
                    let git_cancel = connection_cancel.clone();
                    tokio::spawn(async move {
                        let result = tokio::select! {
                            r = requests::handle_git_commit_request(&params) => r,
                            _ = git_cancel.cancelled() => {
                                Err(AcpError::new(-32800, "peri/git_commit: connection closed"))
                            }
                        };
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
                    // prompt_locks 条目随会话生命周期清理：close/delete 后移除，
                    // 避免进程生命周期内按 session id 无限累积（review A16）。
                    // 会话删除后不会再有新 prompt 指向该 id，移除安全。
                    if matches!(method.as_str(), "session/close" | "session/delete") {
                        let sid = notify::extract_session_id(&params, "");
                        if !sid.is_empty() {
                            prompt_locks.lock().await.remove(sid);
                        }
                    }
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
    //
    // 仅当本连接仍是活跃连接时执行全局取消：会话生命周期解耦后 registry 是
    // 进程级共享的，被新连接（重连/接管）替换后，新连接可能已启动自己的在途
    // prompt，旧连接收尾再全局取消会误杀它们。web 层在新连接登记时把旧连接
    // 的开关置 false；单连接调用方（TUI/stdio/测试）恒为 true，语义不变。
    if cancel_on_close.load(std::sync::atomic::Ordering::SeqCst) {
        let count = registry.cancel_all_inflight().await;
        if count > 0 {
            tracing::info!(count, "ACP connection closed: cancelled in-flight prompts");
        }
    }
    // 连接级取消：终止本连接 spawn 的 `peri/shell` 等 detached 子任务。
    connection_cancel.cancel();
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
