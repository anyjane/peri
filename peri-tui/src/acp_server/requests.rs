//! ACP Request dispatch — handles all ACP protocol request methods.
//! Extracted from original acp_server.rs (2026-05-20 split).

use std::collections::HashMap;
use std::sync::Arc;

use agent_client_protocol::schema::v1::{
    CloseSessionResponse, ForkSessionResponse, ListSessionsResponse, LoadSessionResponse,
    NewSessionResponse, ResumeSessionResponse, SessionId, SessionNotification,
    SetSessionConfigOptionResponse, SetSessionModeResponse,
};
use peri_acp::dispatch::ReplaySender;
use peri_acp::dispatch::config_update::make_config_options;
use peri_acp::{dispatch, transport::types::AcpError};
use peri_acp_types::PeriCaps;
use peri_acp_types::event_data::{
    PluginActionResult, PluginSearchResult, PluginSnapshot, PluginSnapshotEntry,
};
use peri_agent::thread::ThreadMeta;
use serde_json::Value;
use tracing::{debug, info, warn};

use super::{
    AcpServerConfig, SessionState, apply_profile_effort, build_mode_state,
    notify::{extract_session_id, send_available_commands_update, send_config_option_update},
    parse_permission_mode,
};
use crate::{app::agent::LlmProvider, config::save_to};

fn persist_config(cfg: &AcpServerConfig) {
    let c = cfg.peri_config.read();
    if let Err(e) = save_to(&c, &cfg.config_path) {
        tracing::warn!(error = %e, "Failed to persist config");
    }
}

/// 创建 session 级 WorkflowMiddleware。
fn create_session_workflow_middleware(
    cfg: &AcpServerConfig,
    cwd: &str,
    session_id: &str,
    frozen_data: &peri_acp::session::executor::FrozenSessionData,
) -> Option<Arc<peri_middlewares::workflow::WorkflowMiddleware>> {
    let mut compact_config = peri_agent::agent::CompactConfig::default();
    compact_config.apply_env_overrides();
    let (progress_tx, progress_rx) =
        tokio::sync::mpsc::unbounded_channel::<peri_workflow::protocol::ProgressEvent>();
    let wf_executor = peri_acp::agent::workflow_agent::create_executor(
        peri_acp::agent::workflow_agent::WorkflowAgentContext {
            provider: Arc::clone(&cfg.provider),
            cwd: cwd.to_string(),
            frozen_claude_md: frozen_data.claude_md().map(|s| s.to_string()),
            frozen_claude_local_md: frozen_data.claude_local_md().map(|s| s.to_string()),
            frozen_skill_summary: frozen_data.skill_summary().map(|s| s.to_string()),
            session_id: Some(session_id.to_string()),
            compact_config: Some(compact_config),
            cancel: None,
            // 无 16_workflow 版本（P2-2026-08-02）：workflow agent 链不
            // 注册 WorkflowTool，不得复用带 workflow 声明的主 prompt。
            system_prompt: Some(frozen_data.subagent_system_prompt().to_string()),
            broker: None,
            permission_mode: None,
            frozen_date: Some(frozen_data.date().to_string()),
            frozen_language: frozen_data.language().map(|s| s.to_string()),
            agent_pool: None,
            langfuse_session: None,
            thread_store: None,
            peri_config: Some(Arc::new(cfg.peri_config.read().clone())),
            progress_tx: Some(progress_tx),
        },
    );
    let (notification_tx, _) = tokio::sync::broadcast::channel(32);
    Some(Arc::new(
        peri_middlewares::workflow::WorkflowMiddleware::new(
            wf_executor,
            cwd,
            notification_tx,
            Some(progress_rx),
        ),
    ))
}

// ── 会话任务队列（服务端持久化，详见 queue.rs）──

fn queue_snapshot(q: &super::queue::SessionQueue) -> Value {
    super::queue::snapshot_json(q)
}

async fn notify_queue_update(
    transport: &dyn peri_acp::transport::AcpTransport,
    session_id: &str,
    q: &super::queue::SessionQueue,
) {
    let payload = serde_json::json!({
        "sessionId": session_id,
        "active": q.active,
        "suspend": q.suspend,
        "running": q.running,
    });
    let _ = transport.send_notification("queue/update", payload).await;
}

pub(crate) async fn handle_request(
    method: &str,
    params: &Value,
    cfg: &AcpServerConfig,
    sessions: &mut HashMap<String, SessionState>,
    transport: &Arc<dyn peri_acp::transport::AcpTransport>,
) -> Result<Value, AcpError> {
    match method {
        "initialize" => {
            let version = params
                .get("protocolVersion")
                .and_then(|v| v.as_u64())
                .unwrap_or(1);
            info!(protocol_version = %version, "ACP initialize");

            // 解析 clientCapabilities._meta 中的 peri 自定义 flag
            let peri_caps = params
                .get("clientCapabilities")
                .and_then(|c| c.get("_meta"))
                .and_then(|m| m.as_object())
                .map(PeriCaps::from_client_meta)
                .unwrap_or_default();

            // 暂存 caps，session/new 时 consume
            cfg.session_manager.set_pending_caps(peri_caps.clone());

            let resp = dispatch::build_initialize_response(&peri_caps);
            serde_json::to_value(resp)
                .map_err(|e| AcpError::new(-32603, format!("Serialize failed: {e}")))
        }

        "workspace/list_dirs" => {
            let path = params.get("path").and_then(|v| v.as_str());
            dispatch::list_dirs(&cfg.active_cwd, path).map_err(|e| AcpError::new(-32602, e))
        }

        "workspace/open" => {
            let cwd = params
                .get("cwd")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            match &cfg.workspace_switch {
                Some(switcher) => switcher.switch(&cwd).await,
                None => Err(AcpError::new(
                    -32601,
                    "workspace/open not supported in this mode",
                )),
            }
        }

        "session/new" => {
            // Model A：web 模式（有 workspace_switch）强制会话目录为当前活跃目录，
            // 忽略前端传值，保证 MCP/插件/hooks 与 session cwd 一致。
            // TUI/stdio 无 switcher，保持原行为（用前端 cwd 参数）。
            let cwd = if cfg.workspace_switch.is_some() {
                cfg.active_cwd.clone()
            } else {
                params
                    .get("cwd")
                    .and_then(|v| v.as_str())
                    .unwrap_or(".")
                    .to_string()
            };
            let meta = ThreadMeta::new(&cwd);
            let thread_id = cfg
                .thread_store
                .create_thread(meta)
                .await
                .map_err(|e| AcpError::new(-32603, format!("Thread creation failed: {e}")))?;
            let session_id = thread_id.clone();

            // ── Freeze system prompt data at session creation ──
            // 通过 SessionManager 统一构造路径，并登记 AcpSession 记录以支撑
            // cascade cancel 子 agent 与 goal_state（见 SessionManager::ensure_session）。
            // GAP-05: frozen data 在 WorkflowMiddleware 创建前构建，注入到 executor。
            cfg.session_manager.ensure_session(&session_id, &cwd);
            let frozen_data = cfg.session_manager.build_frozen_data(
                &cwd,
                &cfg.plugin_skill_roots,
                &cfg.plugin_agent_dirs,
                true, // workflow_enabled：session 路径随后创建 WorkflowMiddleware
            );

            // Create session-scoped WorkflowMiddleware at session/new (GAP-05: inject frozen data)
            let workflow_middleware =
                create_session_workflow_middleware(cfg, &cwd, &session_id, &frozen_data);

            sessions.insert(
                session_id.clone(),
                SessionState {
                    session_id: session_id.clone(),
                    thread_id: thread_id.clone(),
                    cwd: cwd.clone(),
                    history: Vec::new(),
                    cancel_token: None,
                    frozen: Some(frozen_data),
                    recall_items: Vec::new(),
                    agent_pool: peri_acp::session::agent_pool::AgentPool::new(),
                    workflow_middleware,
                    title: None,
                    tags: Vec::new(),
                },
            );

            info!(session_id = %session_id, "ACP session created with ThreadStore");
            let modes = build_mode_state(&cfg.permission_mode);
            let config_options = {
                let c = cfg.peri_config.read();
                let p = cfg.provider.read();
                make_config_options(&c, &p, cfg.permission_mode.load())
            };
            let resp = NewSessionResponse::new(SessionId::new(&*session_id))
                .modes(modes)
                .config_options(config_options);
            // Scan skills for AvailableCommands
            let disable_bundled = peri_middlewares::skills::load_disable_bundled_skills();
            let skill_roots = peri_middlewares::SkillsMiddleware::resolve_roots_static(
                &cwd,
                cfg.plugin_skill_roots.clone(),
                disable_bundled, // TUI 侧仅用于显示
            );
            let skills = peri_middlewares::skills::scan_skill_roots(&skill_roots);

            // 将暂存的 peri caps 关联到新 session。
            // MpscTransport 路径：若未显式调用 initialize（TUI 内部连接），
            // 默认全部 cap=true（TUI 需要接收所有自定义事件）。
            let peri_caps = cfg.session_manager.ensure_session_caps(&session_id);

            send_available_commands_update(transport.as_ref(), &session_id, &skills, &peri_caps)
                .await;

            // BRIDGE_RESET_COUNTER handles stale committed cleanup; no explicit clear needed
            serde_json::to_value(resp)
                .map_err(|e| AcpError::new(-32603, format!("Serialize failed: {e}")))
        }

        "session/set_mode" => {
            let mode_id = params
                .get("modeId")
                .and_then(|v| v.as_str())
                .unwrap_or("default");
            let session_id = extract_session_id(params, "");
            let mode = parse_permission_mode(mode_id);
            cfg.permission_mode.store(mode);
            info!(mode_id = %mode_id, "Permission mode changed");
            let resp = SetSessionModeResponse::new();
            send_config_option_update(transport.as_ref(), session_id, cfg).await;
            serde_json::to_value(resp)
                .map_err(|e| AcpError::new(-32603, format!("Serialize failed: {e}")))
        }

        "session/set_config_option" => {
            let config_id = params
                .get("configId")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let session_id = extract_session_id(params, "");
            let value = params.get("value").and_then(|v| v.as_str()).unwrap_or("");
            match config_id {
                "mode" => {
                    let mode = parse_permission_mode(value);
                    cfg.permission_mode.store(mode);
                    info!(mode = %value, "Permission mode changed via configOption");
                }
                "model" => {
                    {
                        let mut c = cfg.peri_config.write();
                        c.config.active_alias = value.to_string();
                    }
                    let new_provider = {
                        let c = cfg.peri_config.read();
                        LlmProvider::from_config_for_alias(&c, value)
                    };
                    if let Some(new_provider) = new_provider {
                        info!(model_id = %value, model = %new_provider.model_name(), "Model changed via configOption");
                        *cfg.provider.write() = new_provider;
                    }
                    // Model switch → invalidate cached LLM instances
                    if let Some(s) = sessions.get_mut(session_id) {
                        s.agent_pool.invalidate();
                    }
                    persist_config(cfg);
                }
                "thinking_effort" => {
                    apply_profile_effort(&cfg.peri_config, value);
                    // 同步更新 LlmProvider（thinking 变更需要重建 provider）
                    let new_provider = {
                        let c = cfg.peri_config.read();
                        LlmProvider::from_config(&c)
                    };
                    if let Some(new_provider) = new_provider {
                        *cfg.provider.write() = new_provider;
                    }
                    // Thinking 变更 → invalidate cached LLM 实例
                    if let Some(s) = sessions.get_mut(session_id) {
                        s.agent_pool.invalidate();
                    }
                    persist_config(cfg);
                    info!(effort = %value, "Thinking effort changed via configOption");
                }
                "context_1m" => {
                    let enabled = value == "true" || value == "1";
                    let mut updated = false;
                    {
                        let mut c = cfg.peri_config.write();
                        let alias = c.config.active_alias.clone();
                        if let Some(profile) = c.config.profiles.get_mut(&alias) {
                            profile.context_1m = Some(enabled);
                            updated = true;
                        }
                    }
                    if updated {
                        persist_config(cfg);
                        info!(enabled = %enabled, "Context 1M changed via configOption (persisted)");
                    } else {
                        warn!(enabled = %enabled, "Context 1M configOption skipped: active profile not found");
                    }
                }
                _ => {
                    debug!(config_id = %config_id, "Unknown config option");
                }
            }
            let config_options = {
                let c = cfg.peri_config.read();
                let p = cfg.provider.read();
                make_config_options(&c, &p, cfg.permission_mode.load())
            };
            let resp = SetSessionConfigOptionResponse::new(config_options);
            send_config_option_update(transport.as_ref(), session_id, cfg).await;
            serde_json::to_value(resp)
                .map_err(|e| AcpError::new(-32603, format!("Serialize failed: {e}")))
        }

        "session/load" => {
            let req_session_id = params
                .get("sessionId")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing sessionId"))?;
            let cwd = params.get("cwd").and_then(|v| v.as_str()).unwrap_or(".");

            // Load history from ThreadStore
            let history =
                dispatch::load_session_messages(cfg.thread_store.as_ref(), req_session_id).await;

            // ── 先构建 frozen + workflow_middleware，再插入 session ──
            cfg.session_manager.ensure_session(req_session_id, cwd);
            let caps = cfg.session_manager.ensure_session_caps(req_session_id);
            let frozen_data = cfg.session_manager.build_frozen_data(
                cwd,
                &cfg.plugin_skill_roots,
                &cfg.plugin_agent_dirs,
                true, // workflow_enabled：session 路径随后创建 WorkflowMiddleware
            );
            let workflow_middleware =
                create_session_workflow_middleware(cfg, cwd, req_session_id, &frozen_data);

            // Insert into sessions if not already present
            if let Some(state) = sessions.get_mut(req_session_id) {
                if state.history.is_empty() {
                    state.history = history;
                }
                if state.frozen.is_none() {
                    state.frozen = Some(frozen_data);
                }
                if state.workflow_middleware.is_none() {
                    state.workflow_middleware = workflow_middleware;
                }
            } else {
                sessions.insert(
                    req_session_id.to_string(),
                    SessionState {
                        session_id: req_session_id.to_string(),
                        thread_id: req_session_id.to_string(),
                        cwd: cwd.to_string(),
                        history,
                        cancel_token: None,
                        frozen: Some(frozen_data),
                        recall_items: Vec::new(),
                        agent_pool: peri_acp::session::agent_pool::AgentPool::new(),
                        workflow_middleware,
                        title: None,
                        tags: Vec::new(),
                    },
                );
            }

            // ── ACP v1 spec: replay history via session/update BEFORE responding ──
            let history_for_replay: Vec<_> = sessions
                .get(req_session_id)
                .map(|s| s.history.clone())
                .unwrap_or_default();
            let replay_sender = TuiReplaySender {
                transport: transport.as_ref(),
            };
            if let Err(e) = dispatch::replay_session_history(
                req_session_id,
                &history_for_replay,
                &replay_sender,
                &caps,
            )
            .await
            {
                tracing::warn!(session_id = %req_session_id, error = %e, "session/load: history replay failed, continuing");
            }

            // modes/configOptions sent both via notification AND in response body
            // (notification for async update, response body for immediate availability)
            send_config_option_update(transport.as_ref(), req_session_id, cfg).await;

            let modes = build_mode_state(&cfg.permission_mode);
            let config_options = {
                let c = cfg.peri_config.read();
                let p = cfg.provider.read();
                make_config_options(&c, &p, cfg.permission_mode.load())
            };
            let resp = LoadSessionResponse::new()
                .modes(modes)
                .config_options(config_options);
            // Scan skills for AvailableCommands (same as session/new)
            let disable_bundled = peri_middlewares::skills::load_disable_bundled_skills();
            let skill_roots = peri_middlewares::SkillsMiddleware::resolve_roots_static(
                cwd,
                cfg.plugin_skill_roots.clone(),
                disable_bundled, // TUI 侧仅用于显示
            );
            let skills = peri_middlewares::skills::scan_skill_roots(&skill_roots);
            send_available_commands_update(transport.as_ref(), req_session_id, &skills, &caps)
                .await;
            serde_json::to_value(resp)
                .map_err(|e| AcpError::new(-32603, format!("Serialize failed: {e}")))
        }

        "session/list" => {
            let cwd_filter = params.get("cwd").and_then(|v| v.as_str());
            let include_hidden = params
                .get("includeHidden")
                .or_else(|| params.get("include_hidden"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            let entries = dispatch::list_sessions_as_info(
                cfg.thread_store.as_ref(),
                cwd_filter,
                include_hidden,
            )
            .await
            .map_err(|e| AcpError::new(-32603, format!("Failed to list sessions: {e}")))?;

            let resp = ListSessionsResponse::new(entries);
            serde_json::to_value(resp)
                .map_err(|e| AcpError::new(-32603, format!("Serialize failed: {e}")))
        }

        "session/set_hidden" => {
            let req_session_id = params
                .get("sessionId")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing sessionId"))?;
            let hidden = params
                .get("hidden")
                .and_then(|v| v.as_bool())
                .ok_or_else(|| AcpError::new(-32602, "missing hidden (bool)"))?;

            let thread_id = peri_agent::thread::ThreadId::from(req_session_id.to_string());
            cfg.thread_store
                .set_thread_hidden(&thread_id, hidden)
                .await
                .map_err(|e| AcpError::new(-32603, format!("Failed to set hidden: {e}")))?;
            tracing::info!(session_id = %req_session_id, hidden = %hidden, "session/set_hidden");
            // 广播 hidden 变更（review C4）：其他在线客户端即时感知，而非仅 WebUI。
            super::notify::send_session_info_update_with_hidden(
                transport.as_ref(),
                req_session_id,
                hidden,
            )
            .await;
            serde_json::to_value(serde_json::json!({
                "sessionId": req_session_id,
                "hidden": hidden,
                "ok": true,
            }))
            .map_err(|e| AcpError::new(-32603, format!("Serialize failed: {e}")))
        }

        "session/list_workspaces" => dispatch::list_workspaces(cfg.thread_store.as_ref())
            .await
            .map_err(|e| AcpError::new(-32603, e)),

        "session/list_files" => {
            let cwd = dispatch::param_str(params, "cwd", ".");
            let path = params.get("path").and_then(|v| v.as_str());
            let max_depth = dispatch::param_u64(params, "max_depth").map(|d| d as usize);
            let name_filter = params.get("name_filter").and_then(|v| v.as_str());
            dispatch::list_files(cwd, path, max_depth, name_filter)
                .map_err(|e| AcpError::new(-32603, e))
        }

        "session/read_file" => {
            let cwd = dispatch::param_str(params, "cwd", ".");
            let path = params
                .get("path")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing path"))?;
            let offset = dispatch::param_u64(params, "offset").map(|n| n as usize);
            let limit = dispatch::param_u64(params, "limit").map(|n| n as usize);
            dispatch::read_file(cwd, path, offset, limit).map_err(|e| AcpError::new(-32603, e))
        }

        "session/download_file" => {
            let cwd = dispatch::param_str(params, "cwd", ".");
            let path = params
                .get("path")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing path"))?;
            dispatch::download_file(cwd, path).map_err(|e| AcpError::new(-32603, e))
        }

        "workflow/list_runs" => {
            let req_session_id = params
                .get("sessionId")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing sessionId"))?;

            let runs = sessions
                .get(req_session_id)
                .and_then(|s| s.workflow_middleware.as_ref())
                .map(|mw| mw.progress_store().get_all_runs_snapshot())
                .unwrap_or_default();

            let resp = serde_json::json!({ "runs": runs });
            Ok(resp)
        }

        "workflow/kill_agent" => {
            let run_id = params
                .get("runId")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing runId"))?;
            let agent_id = params
                .get("agentId")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| AcpError::new(-32602, "missing agentId"))?;

            let killed = if let Some(mw) = sessions
                .values()
                .find_map(|s| s.workflow_middleware.as_ref())
            {
                mw.runner().kill_agent(run_id, agent_id).await
            } else {
                false
            };

            if killed {
                info!(run_id, agent_id, "Workflow agent killed via ACP");
            } else {
                warn!(run_id, agent_id, "Workflow agent kill failed (not found)");
            }
            Ok(serde_json::json!({ "killed": killed }))
        }

        "workflow/kill_run" => {
            let run_id = params
                .get("runId")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing runId"))?;

            let killed = if let Some(mw) = sessions
                .values()
                .find_map(|s| s.workflow_middleware.as_ref())
            {
                mw.registry().kill(run_id).is_ok()
            } else {
                false
            };

            if killed {
                info!(run_id, "Workflow run killed via ACP");
            } else {
                warn!(run_id, "Workflow run kill failed (not found)");
            }
            Ok(serde_json::json!({ "killed": killed }))
        }

        "workflow/resume" => {
            let run_id = params
                .get("runId")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing runId"))?;

            let mw = sessions
                .values()
                .find_map(|s| s.workflow_middleware.as_ref())
                .ok_or_else(|| AcpError::new(-32602, "no workflow middleware found"))?;

            let new_run_id = mw
                .resume_workflow(run_id)
                .await
                .map_err(|e| AcpError::new(-32603, e))?;

            info!(old_run = %run_id, new_run = %new_run_id, "Workflow resumed via ACP");
            Ok(serde_json::json!({
                "runId": new_run_id,
                "resumedFrom": run_id
            }))
        }

        "session/cancel-bg-task" => {
            let req_session_id = params
                .get("sessionId")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing sessionId"))?;
            let task_id = params
                .get("taskId")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing taskId"))?;

            if let Some(session) = cfg.session_manager.get_session(req_session_id) {
                session
                    .background_registry
                    .cancel(task_id)
                    .map_err(|e| AcpError::new(-32603, e.to_string()))?;
                info!(session_id = %req_session_id, task_id = %task_id, "Background task cancelled via ACP");
            }
            Ok(serde_json::json!({ "success": true }))
        }

        "session/close" => {
            let req_session_id = params
                .get("sessionId")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing sessionId"))?;

            if let Some(state) = sessions.remove(req_session_id) {
                if let Some(ref token) = state.cancel_token {
                    token.cancel();
                }
                info!(session_id = %req_session_id, "Session closed");
            }
            // 同步从 SessionManager 移除 AcpSession 记录（取消所有 cascade 子 agent）
            let _ = cfg.session_manager.close_session(req_session_id).await;
            let resp = CloseSessionResponse::new();
            serde_json::to_value(resp)
                .map_err(|e| AcpError::new(-32603, format!("Serialize failed: {e}")))
        }

        "queue/get" => {
            let sid = params.get("sessionId").and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing sessionId"))?;
            let q = cfg.queue_store.get(sid).await;
            Ok(queue_snapshot(&q))
        }
        "queue/add" => {
            let sid = params.get("sessionId").and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing sessionId"))?;
            let text = params.get("text").and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing text"))?;
            let to = params.get("to").and_then(|v| v.as_str()).unwrap_or("suspend");
            if to != "active" && to != "suspend" {
                return Err(AcpError::new(-32602, "invalid `to` (expected active|suspend)"));
            }
            let q = cfg.queue_store.update(sid, |q| {
                let item = super::queue::QueueItem::new(text);
                if to == "active" { q.active.push(item); } else { q.suspend.push(item); }
            }).await;
            notify_queue_update(transport.as_ref(), sid, &q).await;
            Ok(queue_snapshot(&q))
        }
        "queue/move" => {
            let sid = params.get("sessionId").and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing sessionId"))?;
            let item_id = params.get("itemId").and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing itemId"))?;
            let to = params.get("to").and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing to"))?;
            if to != "active" && to != "suspend" {
                return Err(AcpError::new(-32602, "invalid `to` (expected active|suspend)"));
            }
            let index = params.get("index").and_then(|v| v.as_u64()).map(|i| i as usize);
            let q = cfg.queue_store.update(sid, |q| {
                // 从两列表任一处移除
                let mut item = None;
                for list in [&mut q.active, &mut q.suspend] {
                    if let Some(pos) = list.iter().position(|i| i.id == item_id) {
                        item = Some(list.remove(pos));
                        break;
                    }
                }
                if let Some(item) = item {
                    let target = if to == "active" { &mut q.active } else { &mut q.suspend };
                    let idx = index.unwrap_or(target.len()).min(target.len());
                    target.insert(idx, item);
                }
            }).await;
            // item 不存在时上面的 update 无副作用；单独检测
            let exists = { let cur = cfg.queue_store.get(sid).await;
                cur.active.iter().chain(&cur.suspend).any(|i| i.id == item_id) };
            if !exists {
                return Err(AcpError::new(-32602, "queue item not found"));
            }
            notify_queue_update(transport.as_ref(), sid, &q).await;
            Ok(queue_snapshot(&q))
        }
        "queue/remove" => {
            let sid = params.get("sessionId").and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing sessionId"))?;
            let item_id = params.get("itemId").and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing itemId"))?;
            let q = cfg.queue_store.update(sid, |q| {
                q.active.retain(|i| i.id != item_id);
                q.suspend.retain(|i| i.id != item_id);
            }).await;
            notify_queue_update(transport.as_ref(), sid, &q).await;
            Ok(queue_snapshot(&q))
        }
        "queue/clear" => {
            let sid = params.get("sessionId").and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing sessionId"))?;
            let list = params.get("list").and_then(|v| v.as_str()).unwrap_or("suspend");
            if list != "active" && list != "suspend" {
                return Err(AcpError::new(-32602, "invalid `list` (expected active|suspend)"));
            }
            let q = cfg.queue_store.update(sid, |q| {
                if list == "active" { q.active.clear(); } else { q.suspend.clear(); }
            }).await;
            notify_queue_update(transport.as_ref(), sid, &q).await;
            Ok(queue_snapshot(&q))
        }

        "session/delete" => {
            let session_id = params
                .get("sessionId")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing sessionId"))?;

            // 活跃会话：先 cancel + 级联关闭（复用 close 语义），再删除持久化数据
            if let Some(state) = sessions.remove(session_id) {
                if let Some(ref token) = state.cancel_token {
                    token.cancel();
                }
                info!(session_id = %session_id, "Active session deleted");
            }
            let _ = cfg.session_manager.close_session(session_id).await;

            cfg.thread_store
                .delete_thread(&session_id.to_string())
                .await
                .map_err(|e| AcpError::new(-32603, format!("Failed to delete session: {e}")))?;

            cfg.queue_store.delete(session_id).await;

            info!(session_id = %session_id, "Session deleted from store");
            Ok(serde_json::json!({ "deleted": true, "sessionId": session_id }))
        }

        "session/resume" => {
            let req_session_id = params
                .get("sessionId")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing sessionId"))?;
            let cwd = params.get("cwd").and_then(|v| v.as_str()).unwrap_or(".");

            // Load history from ThreadStore (deferred load)
            let history =
                dispatch::load_session_messages(cfg.thread_store.as_ref(), req_session_id).await;

            // ── 先构建 frozen + workflow_middleware ──
            cfg.session_manager.ensure_session(req_session_id, cwd);
            cfg.session_manager.ensure_session_caps(req_session_id);
            let frozen_data = cfg.session_manager.build_frozen_data(
                cwd,
                &cfg.plugin_skill_roots,
                &cfg.plugin_agent_dirs,
                true, // workflow_enabled：session 路径随后创建 WorkflowMiddleware
            );
            let workflow_middleware =
                create_session_workflow_middleware(cfg, cwd, req_session_id, &frozen_data);

            if !sessions.contains_key(req_session_id) {
                sessions.insert(
                    req_session_id.to_string(),
                    SessionState {
                        session_id: req_session_id.to_string(),
                        thread_id: req_session_id.to_string(),
                        cwd: cwd.to_string(),
                        history,
                        cancel_token: None,
                        frozen: Some(frozen_data),
                        recall_items: Vec::new(),
                        agent_pool: peri_acp::session::agent_pool::AgentPool::new(),
                        workflow_middleware,
                        title: None,
                        tags: Vec::new(),
                    },
                );
                info!(session_id = %req_session_id, "Session resumed (new)");
            } else {
                // Existing session: populate missing fields
                if let Some(s) = sessions.get_mut(req_session_id) {
                    if s.history.is_empty() {
                        s.history = history;
                    }
                    if s.frozen.is_none() {
                        s.frozen = Some(frozen_data);
                    }
                    if s.workflow_middleware.is_none() {
                        s.workflow_middleware = workflow_middleware;
                    }
                }
                info!(session_id = %req_session_id, "Session resumed (existing)");
            }

            let resp = ResumeSessionResponse::new();
            serde_json::to_value(resp)
                .map_err(|e| AcpError::new(-32603, format!("Serialize failed: {e}")))
        }

        "session/fork" => {
            let source_id = params
                .get("sessionId")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing sessionId"))?;
            let cwd = params.get("cwd").and_then(|v| v.as_str()).unwrap_or(".");

            let source_history = sessions
                .get(source_id)
                .map(|s| s.history.clone())
                .ok_or_else(|| {
                    AcpError::new(-32602, format!("source session not found: {source_id}"))
                })?;

            let (new_thread_id, copied_history) =
                dispatch::fork_session(cfg.thread_store.as_ref(), source_id, &source_history, cwd)
                    .await
                    .map_err(|e| AcpError::new(-32603, format!("{e}")))?;

            let new_session_id = new_thread_id.clone();

            // ── 先构建 frozen + workflow_middleware ──
            cfg.session_manager.ensure_session(&new_session_id, cwd);
            cfg.session_manager.ensure_session_caps(&new_session_id);
            let frozen_data = cfg.session_manager.build_frozen_data(
                cwd,
                &cfg.plugin_skill_roots,
                &cfg.plugin_agent_dirs,
                true, // workflow_enabled：session 路径随后创建 WorkflowMiddleware
            );
            let workflow_middleware =
                create_session_workflow_middleware(cfg, cwd, &new_session_id, &frozen_data);

            sessions.insert(
                new_session_id.clone(),
                SessionState {
                    session_id: new_session_id.clone(),
                    thread_id: new_thread_id.clone(),
                    cwd: cwd.to_string(),
                    history: copied_history,
                    cancel_token: None,
                    frozen: Some(frozen_data),
                    recall_items: Vec::new(),
                    agent_pool: peri_acp::session::agent_pool::AgentPool::new(),
                    workflow_middleware,
                    title: None,
                    tags: Vec::new(),
                },
            );

            info!(source = %source_id, new = %new_session_id, "Session forked");
            let resp = ForkSessionResponse::new(SessionId::new(new_session_id));
            serde_json::to_value(resp)
                .map_err(|e| AcpError::new(-32603, format!("Serialize failed: {e}")))
        }

        "session/update_config" => {
            let session_id = extract_session_id(params, "");
            let new_cfg: crate::config::PeriConfig =
                serde_json::from_value(params.get("config").cloned().unwrap_or_default())
                    .map_err(|e| AcpError::new(-32602, format!("Invalid config: {e}")))?;

            if new_cfg.config.providers.is_empty() {
                return Err(AcpError::new(-32602, "providers cannot be empty"));
            }
            // Profile 是唯一事实源：各 profile 引用的 provider 必须存在于 providers
            for alias in crate::config::Profiles::ALL {
                let pid = new_cfg
                    .config
                    .profiles
                    .get(alias)
                    .map(|p| p.provider.as_str())
                    .unwrap_or("");
                if !pid.is_empty() && !new_cfg.config.providers.iter().any(|p| p.id == pid) {
                    return Err(AcpError::new(
                        -32602,
                        format!("profile {alias}: provider '{pid}' not found"),
                    ));
                }
            }

            *cfg.peri_config.write() = new_cfg.clone();

            if let Some(p) = LlmProvider::from_config(&new_cfg) {
                tracing::debug!(
                    provider = %p.display_name(),
                    model = %p.model_name(),
                    "update_config: provider updated"
                );
                *cfg.provider.write() = p;
            } else {
                let active_profile_provider = new_cfg
                    .config
                    .profiles
                    .get(&new_cfg.config.active_alias)
                    .map(|p| p.provider.as_str())
                    .unwrap_or("");
                tracing::warn!(
                    active_provider = %active_profile_provider,
                    active_alias = %new_cfg.config.active_alias,
                    providers = new_cfg.config.providers.len(),
                    "update_config: LlmProvider::from_config returned None, provider NOT updated"
                );
            }

            // Model switch → invalidate cached LLM instances (Main Agent + SubAgent)
            if let Some(s) = sessions.get_mut(session_id) {
                s.agent_pool.invalidate();
            }

            persist_config(cfg);

            let config_options = {
                let c = cfg.peri_config.read();
                let p = cfg.provider.read();
                make_config_options(&c, &p, cfg.permission_mode.load())
            };
            send_config_option_update(transport.as_ref(), session_id, cfg).await;
            serde_json::to_value(SetSessionConfigOptionResponse::new(config_options))
                .map_err(|e| AcpError::new(-32603, format!("Serialize failed: {e}")))
        }

        "plugin/install" => {
            let name = params
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing 'name'"))?;
            let marketplace = params
                .get("marketplace")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing 'marketplace'"))?;
            let scope_str = params
                .get("scope")
                .and_then(|v| v.as_str())
                .unwrap_or("user");
            let scope = match scope_str {
                "project" => peri_middlewares::plugin::InstallScope::Project,
                "local" => peri_middlewares::plugin::InstallScope::Local,
                _ => peri_middlewares::plugin::InstallScope::User,
            };
            let session_id = params
                .get("sessionId")
                .and_then(|v| v.as_str())
                .unwrap_or("");

            let claude_dir = dirs_next::home_dir()
                .unwrap_or_else(|| std::path::PathBuf::from("."))
                .join(".claude");
            let cache_dir = peri_middlewares::plugin::config::marketplaces_cache_dir();

            let caps = cfg.session_manager.get_caps(session_id);

            match peri_middlewares::plugin::install_plugin(
                name,
                marketplace,
                scope,
                &cache_dir,
                &claude_dir,
                None,
            )
            .await
            {
                Ok(installed) => {
                    let _ = push_plugin_action_result(
                        transport.as_ref(),
                        session_id,
                        "install",
                        name,
                        true,
                        None,
                        &caps,
                    )
                    .await;
                    let _ =
                        push_plugin_snapshot(transport.as_ref(), session_id, &claude_dir, &caps)
                            .await;
                    Ok(serde_json::json!({ "success": true, "plugin": installed.id }))
                }
                Err(e) => {
                    let _ = push_plugin_action_result(
                        transport.as_ref(),
                        session_id,
                        "install",
                        name,
                        false,
                        Some(&e.to_string()),
                        &caps,
                    )
                    .await;
                    Err(AcpError::new(-32603, e.to_string()))
                }
            }
        }

        "plugin/uninstall" => {
            let plugin_id = params
                .get("pluginId")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing 'pluginId'"))?;
            let session_id = params
                .get("sessionId")
                .and_then(|v| v.as_str())
                .unwrap_or("");

            let claude_dir = dirs_next::home_dir()
                .unwrap_or_else(|| std::path::PathBuf::from("."))
                .join(".claude");

            let caps = cfg.session_manager.get_caps(session_id);

            match peri_middlewares::plugin::uninstall_plugin(plugin_id, &claude_dir, None).await {
                Ok(()) => {
                    let _ = push_plugin_action_result(
                        transport.as_ref(),
                        session_id,
                        "uninstall",
                        plugin_id,
                        true,
                        None,
                        &caps,
                    )
                    .await;
                    let _ =
                        push_plugin_snapshot(transport.as_ref(), session_id, &claude_dir, &caps)
                            .await;
                    Ok(serde_json::json!({ "success": true }))
                }
                Err(e) => {
                    let _ = push_plugin_action_result(
                        transport.as_ref(),
                        session_id,
                        "uninstall",
                        plugin_id,
                        false,
                        Some(&e.to_string()),
                        &caps,
                    )
                    .await;
                    Err(AcpError::new(-32603, e.to_string()))
                }
            }
        }

        "plugin/toggle" => {
            let plugin_id = params
                .get("pluginId")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing 'pluginId'"))?;
            let enable = params
                .get("enable")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let scope_str = params
                .get("scope")
                .and_then(|v| v.as_str())
                .unwrap_or("user");
            let scope = match scope_str {
                "project" => peri_middlewares::plugin::InstallScope::Project,
                "local" => peri_middlewares::plugin::InstallScope::Local,
                _ => peri_middlewares::plugin::InstallScope::User,
            };
            let session_id = params
                .get("sessionId")
                .and_then(|v| v.as_str())
                .unwrap_or("");

            let claude_dir = dirs_next::home_dir()
                .unwrap_or_else(|| std::path::PathBuf::from("."))
                .join(".claude");

            let result = if enable {
                peri_middlewares::plugin::update_enabled_plugins(
                    plugin_id,
                    scope,
                    &claude_dir,
                    None,
                )
            } else {
                peri_middlewares::plugin::remove_from_enabled_plugins(
                    plugin_id,
                    &scope,
                    &claude_dir,
                    None,
                )
            };

            let caps = cfg.session_manager.get_caps(session_id);

            match result {
                Ok(()) => {
                    let action = if enable { "enable" } else { "disable" };
                    let _ = push_plugin_action_result(
                        transport.as_ref(),
                        session_id,
                        action,
                        plugin_id,
                        true,
                        None,
                        &caps,
                    )
                    .await;
                    let _ =
                        push_plugin_snapshot(transport.as_ref(), session_id, &claude_dir, &caps)
                            .await;
                    Ok(serde_json::json!({ "success": true }))
                }
                Err(e) => {
                    let action = if enable { "enable" } else { "disable" };
                    let _ = push_plugin_action_result(
                        transport.as_ref(),
                        session_id,
                        action,
                        plugin_id,
                        false,
                        Some(&e.to_string()),
                        &caps,
                    )
                    .await;
                    Err(AcpError::new(-32603, e.to_string()))
                }
            }
        }

        "plugin/search" => {
            let query = params
                .get("query")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing 'query'"))?;
            let session_id = params
                .get("sessionId")
                .and_then(|v| v.as_str())
                .unwrap_or("");

            let cache_dir = peri_middlewares::plugin::config::marketplaces_cache_dir();
            let results = search_marketplace_plugins(query, &cache_dir);

            let caps = cfg.session_manager.get_caps(session_id);
            let _ =
                push_plugin_search_result(transport.as_ref(), session_id, query, &results, &caps)
                    .await;
            Ok(serde_json::json!({ "results": results.iter().map(|r| {
                serde_json::json!({
                    "name": r.name,
                    "version": r.version,
                    "description": r.description,
                    "marketplace": r.marketplace,
                })
            }).collect::<Vec<_>>() }))
        }

        "plugin/update" => {
            let plugin_id = params
                .get("pluginId")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing 'pluginId'"))?;
            let session_id = params
                .get("sessionId")
                .and_then(|v| v.as_str())
                .unwrap_or("");

            let claude_dir = dirs_next::home_dir()
                .unwrap_or_else(|| std::path::PathBuf::from("."))
                .join(".claude");
            let cache_dir = peri_middlewares::plugin::config::marketplaces_cache_dir();

            let caps = cfg.session_manager.get_caps(session_id);

            match peri_middlewares::plugin::update_plugin(plugin_id, &cache_dir, &claude_dir, None)
                .await
            {
                Ok(updated) => {
                    let _ = push_plugin_action_result(
                        transport.as_ref(),
                        session_id,
                        "update",
                        plugin_id,
                        true,
                        None,
                        &caps,
                    )
                    .await;
                    let _ =
                        push_plugin_snapshot(transport.as_ref(), session_id, &claude_dir, &caps)
                            .await;
                    Ok(serde_json::json!({ "success": true, "plugin": updated.id }))
                }
                Err(e) => {
                    let _ = push_plugin_action_result(
                        transport.as_ref(),
                        session_id,
                        "update",
                        plugin_id,
                        false,
                        Some(&e.to_string()),
                        &caps,
                    )
                    .await;
                    Err(AcpError::new(-32603, e.to_string()))
                }
            }
        }

        "session/rename" => {
            let session_id = params
                .get("sessionId")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing sessionId"))?;
            let title = params
                .get("title")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing title"))?;

            cfg.thread_store
                .update_title(&session_id.to_string(), title)
                .await
                .map_err(|e| AcpError::new(-32603, format!("Failed to rename session: {e}")))?;

            // 通过 session/update 通知推送新的标题给外部客户端
            super::notify::send_session_info_update_with_title(
                transport.as_ref(),
                session_id,
                Some(title),
            )
            .await;

            info!(session_id = %session_id, title = %title, "Session renamed");

            Ok(serde_json::json!({
                "sessionId": session_id,
                "title": title,
            }))
        }

        "session/rewind-candidates" => {
            let session_id = params
                .get("sessionId")
                .or_else(|| params.get("session_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing sessionId"))?;
            let history = sessions
                .get(session_id)
                .map(|s| s.history.clone())
                .ok_or_else(|| AcpError::new(-32602, "session not found"))?;
            dispatch::rewind_candidates(&history)
        }

        "session/rewind-preview" => {
            let session_id = params
                .get("sessionId")
                .or_else(|| params.get("session_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing sessionId"))?
                .to_string();
            let history = sessions
                .get(&session_id)
                .map(|s| s.history.clone())
                .ok_or_else(|| AcpError::new(-32602, "session not found"))?;
            let event_sink: Arc<dyn peri_acp::session::event_sink::EventSink> =
                Arc::new(peri_acp::session::event_sink::TransportEventSink::new(
                    transport.clone(), // transport: &Arc<dyn AcpTransport>（签名改动见下方实现注记）
                    cfg.session_manager.caps_registry(),
                ));
            dispatch::rewind_preview(params, &history, &event_sink, &session_id).await
        }

        "session/rewind" => {
            let session_id = params
                .get("sessionId")
                .or_else(|| params.get("session_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing sessionId"))?
                .to_string();
            let (cwd, history) = {
                let s = sessions
                    .get_mut(&session_id)
                    .ok_or_else(|| AcpError::new(-32602, "session not found"))?;
                (s.cwd.clone(), s.history.clone())
            };
            let event_sink: Arc<dyn peri_acp::session::event_sink::EventSink> =
                Arc::new(peri_acp::session::event_sink::TransportEventSink::new(
                    transport.clone(), // transport: &Arc<dyn AcpTransport>（签名改动见下方实现注记）
                    cfg.session_manager.caps_registry(),
                ));
            let peri_config_snapshot = Arc::new(cfg.peri_config.read().clone());
            dispatch::rewind_execute(
                params,
                history,
                &cwd,
                &peri_config_snapshot,
                &event_sink,
                None, // auxiliary_model：RewindCommand 不使用
                &peri_agent::agent::AgentCancellationToken::new(),
                Some(cfg.thread_store.clone()),
                Some(session_id.clone()),
                None, // bg_event_tx
                None, // bg_registry
                None,
                None,
                None,
                None, // frozen_*：RewindCommand 不使用
            )
            .await
            .inspect(|resp| {
                // P1：回写截断后的 history——SessionState.history 是后续
                // session/rewind-candidates 与 session/rewind-preview 的数据源，
                // 必须与 RewindCompleted 事件中的结果一致。
                if let (Some(h), Some(s)) = (
                    resp.get("history").and_then(|v| v.as_array()),
                    sessions.get_mut(&session_id),
                ) {
                    let h = h.clone();
                    if let Ok(msgs) = serde_json::from_value::<
                        Vec<peri_agent::messages::BaseMessage>,
                    >(serde_json::Value::Array(h))
                    {
                        s.history = msgs;
                    }
                }
            })
        }

        "marketplace/refresh" => {
            let name = params
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing 'name'"))?;
            // 从 known_marketplaces.json 查找 source
            let kms = peri_middlewares::plugin::load_known_marketplaces(None)
                .map_err(|e| AcpError::new(-32603, format!("Failed to load marketplaces: {e}")))?;
            let km = kms
                .iter()
                .find(|km| {
                    peri_middlewares::plugin::MarketplaceManager::extract_name(&km.source) == name
                })
                .ok_or_else(|| AcpError::new(-32602, format!("marketplace not found: {name}")))?;

            match peri_middlewares::plugin::marketplace::refresh_marketplace(&km.source, name).await
            {
                Ok((manifest, _install_location)) => {
                    let plugin_count = manifest.plugins.len();
                    Ok(serde_json::json!({ "success": true, "pluginCount": plugin_count }))
                }
                Err(e) => Err(AcpError::new(-32603, e.to_string())),
            }
        }

        _ => Err(AcpError::new(-32601, format!("Method not found: {method}"))),
    }
}

/// `peri/shell`：web 客户端 `!cmd` 本地 shell 执行（与 TUI `!` 命令语义一致）。
///
/// 由 `run_acp_server` spawn 调用（可阻塞至 SHELL_COMMAND_TIMEOUT=60s），
/// 因此**不持有 sessions 锁、不创建会话、不经 agent/LLM**。返回 `{ "text": ... }`，
/// 由客户端渲染为 assistant 气泡。空 `cmd` 返回 `-32602`。
///
/// 并发受限：最多 4 个 `bash -c` 同时运行（防止 N 个 60s 命令拖垮服务器）。
/// 断线取消由调用方（run_acp_server 的 connection_cancel）负责。
pub(crate) async fn handle_shell_request(params: &Value) -> Result<Value, AcpError> {
    let cmd = params
        .get("cmd")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if cmd.is_empty() {
        return Err(AcpError::new(-32602, "peri/shell: missing `cmd`"));
    }
    let cwd = params
        .get("cwd")
        .and_then(|v| v.as_str())
        .unwrap_or(".")
        .to_string();

    // 进程级信号量：限制并发 shell 执行（review：无上限时 N 个 60s bash 可并发）。
    static SHELL_PERMIT: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    let semaphore = SHELL_PERMIT.get_or_init(|| tokio::sync::Semaphore::new(4));
    let _permit = semaphore
        .acquire()
        .await
        .map_err(|_| AcpError::new(-32603, "peri/shell: semaphore closed"))?;

    let outcome = crate::kit::submit_consumer::run_shell_command(&cwd, &cmd).await;
    Ok(serde_json::json!({ "text": outcome.text }))
}

/// `peri/git_info`：web 客户端顶部信息栏查询当前工作区 git 分支。
///
/// 参数 `{ "cwd"?: string }`（默认 `"."`，语义与 `peri/shell` 一致）。
/// 纯展示用途：非 git 仓库 / detached HEAD / git 缺失 / 超时 / 非零退出一律返回
/// `{ "branch": null }` 而非 Err——客户端据此隐藏分支标签。与 `peri/shell` 相同：
/// 不持有 sessions 锁、不创建会话、不经 agent/LLM。
pub(crate) async fn handle_git_info_request(params: &Value) -> Result<Value, AcpError> {
    let cwd = params
        .get("cwd")
        .and_then(|v| v.as_str())
        .unwrap_or(".")
        .to_string();
    let branch = query_git_branch(&cwd).await;
    Ok(serde_json::json!({ "branch": branch }))
}

/// 在 `cwd` 下执行 `git branch --show-current`，返回当前分支名（无则 None）。
///
/// 短超时（2s）轻量探测：git 缺失 / 非仓库 / detached HEAD（空输出）/ 超时 /
/// 非零退出均返回 `None`。经 `shell_command` 统一 wrapper spawn（遵守
/// peri-middlewares 进程 spawn TRAP），unix 下建进程组以便超时杀净。
async fn query_git_branch(cwd: &str) -> Option<String> {
    let mut command = peri_middlewares::process::shell_command("git branch --show-current", &[]);
    command
        .current_dir(cwd)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        // 使 shell 成为进程组组长——超时 kill 时连带子进程，避免孤儿进程存活
        command.process_group(0);
    }

    let child = command.spawn().ok()?;
    let pid = child.id();
    let output = match tokio::time::timeout(
        std::time::Duration::from_secs(2),
        child.wait_with_output(),
    )
    .await
    {
        Ok(Ok(out)) => out,
        Ok(Err(_)) => return None,
        Err(_) => {
            // 超时：显式杀进程组兜底（kill_on_drop 只杀直接子进程）
            if let Some(pid) = pid {
                peri_middlewares::process::kill_process_group(pid, "KILL");
            }
            return None;
        }
    };
    if !output.status.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

/// `peri/git_status`：web 客户端"变更"面板查询当前工作区 git 修改清单。
///
/// 参数 `{ "cwd"?: string }`（默认 `"."`，语义与 `peri/git_info` 一致）。
/// 纯展示用途：非 git 仓库 / git 缺失 / 超时 / 非零退出一律返回
/// `{ "changes": [] }` 而非 Err——客户端据此隐藏变更面板。与 `peri/git_info`
/// 相同：不持有 sessions 锁、不创建会话、不经 agent/LLM。
pub(crate) async fn handle_git_status_request(params: &Value) -> Result<Value, AcpError> {
    let cwd = params
        .get("cwd")
        .and_then(|v| v.as_str())
        .unwrap_or(".")
        .to_string();
    let changes = query_git_status(&cwd).await;
    Ok(serde_json::json!({ "changes": changes }))
}

/// 在 `cwd` 下执行 `git status --porcelain=v1`，解析修改清单。
///
/// 与 `query_git_branch` 相同的轻量探测语义：git 缺失 / 非仓库 / 超时 /
/// 非零退出均返回空清单。porcelain v1 每行 `XY PATH`（X=暂存区状态、
/// Y=工作区状态、`?`=未跟踪），重命名/复制为 `XY ORIG -> NEW`。含空格或
/// 特殊字符的路径会被 git C 风格引号包裹（`"..."`）——返回前经
/// `unquote_git_path` 还原为真实路径（展示与 `peri/git_stage` 写操作都需要）。
async fn query_git_status(cwd: &str) -> Vec<Value> {
    let mut command = peri_middlewares::process::shell_command("git status --porcelain=v1", &[]);
    command
        .current_dir(cwd)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        // 使 bash 成为进程组组长——超时 kill 时连带子进程，避免孤儿进程存活
        command.process_group(0);
    }

    let child = match command.spawn() {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };
    let pid = child.id();
    let output = match tokio::time::timeout(
        std::time::Duration::from_secs(5),
        child.wait_with_output(),
    )
    .await
    {
        Ok(Ok(out)) => out,
        Ok(Err(_)) => return Vec::new(),
        Err(_) => {
            // 超时：显式杀进程组兜底（kill_on_drop 只杀直接子进程）
            if let Some(pid) = pid {
                peri_middlewares::process::kill_process_group(pid, "KILL");
            }
            return Vec::new();
        }
    };
    if !output.status.success() {
        return Vec::new();
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let mut changes = Vec::new();
    for line in text.lines() {
        // 行格式 `XY PATH`：X/Y 各 1 字符（可为空格），索引 2 必为空格。
        let bytes = line.as_bytes();
        if bytes.len() < 3 || bytes[2] != b' ' {
            continue;
        }
        let x = &line[0..1];
        let y = &line[1..2];
        let mut path = &line[3..];
        let mut renamed_from = None;
        // 重命名/复制（R/C）：porcelain v1 无 -z 时以 ` -> ` 分隔 ORIG 与 NEW
        if (x == "R" || x == "C" || y == "R" || y == "C")
            && let Some(sep) = path.find(" -> ")
        {
            renamed_from = Some(unquote_git_path(&path[..sep]));
            path = &path[sep + 4..];
        }
        changes.push(serde_json::json!({
            "path": unquote_git_path(path),
            "x": x,
            "y": y,
            "renamed_from": renamed_from,
        }));
    }
    changes
}

/// 还原 git porcelain 输出的 C 风格引号路径（`"a b.txt"` → `a b.txt`）。
///
/// `git status --porcelain` 对含空格/控制字符/非 ASCII 的路径使用 C 风格引号
/// （同 `core.quotePath`）：`"` → `\"`、`\` → `\\`、控制字符命名转义
/// （`\t`/`\n`/`\r` 等）、其余字节八进制 `\NNN`。八进制按**字节**解释，多个
/// 相邻转义拼回 UTF-8 序列（如 `é` → `\303\251`）。未加引号的路径原样返回。
/// `pub(crate)` 便于纯函数单测（边缘转义无法经文件系统逐一构造）。
pub(crate) fn unquote_git_path(s: &str) -> String {
    if !(s.len() >= 2 && s.starts_with('"') && s.ends_with('"')) {
        return s.to_string();
    }
    let inner = &s[1..s.len() - 1];
    let mut out: Vec<u8> = Vec::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            push_utf8(&mut out, ch);
            continue;
        }
        match chars.next() {
            Some('a') => out.push(0x07),
            Some('b') => out.push(0x08),
            Some('t') => out.push(b'\t'),
            Some('n') => out.push(b'\n'),
            Some('v') => out.push(0x0b),
            Some('f') => out.push(0x0c),
            Some('r') => out.push(b'\r'),
            Some('"') => out.push(b'"'),
            Some('\\') => out.push(b'\\'),
            Some(oct @ '0'..='7') => {
                // 八进制字节：最多 3 位，超出截断为单字节（与 git quote.c 一致）
                let mut val = oct.to_digit(8).expect("octal digit");
                for _ in 0..2 {
                    match chars.clone().next() {
                        Some(c2) if c2.is_ascii_digit() && c2 <= '7' => {
                            val = val * 8 + c2.to_digit(8).expect("octal digit");
                            chars.next();
                        }
                        _ => break,
                    }
                }
                out.push(val as u8);
            }
            Some(other) => push_utf8(&mut out, other),
            None => out.push(b'\\'),
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 把字符的 UTF-8 字节序列追加到 `out`（非 ASCII 字符按多字节原样写入）。
fn push_utf8(out: &mut Vec<u8>, ch: char) {
    let mut buf = [0u8; 4];
    out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
}

/// `peri/git_stage`：web 客户端"变更"面板对单个文件执行整文件级 git 写操作。
///
/// 参数 `{ "cwd"?: string, "action": "add" | "unstage" | "discard", "path": string }`
/// （cwd 默认 `"."`，path 相对 cwd 解析，语义与 `peri/git_diff` 一致）。
/// - `add`：`git add -- <path>`——工作区变更/未跟踪文件加入暂存区
/// - `unstage`：`git reset -- <path>`——暂存变更退回工作区（暂存的新文件退回
///   未跟踪）。不依赖 HEAD 存在：无提交的空仓库同样适用（`git restore
///   --staged` 在无 HEAD 时报 "could not resolve HEAD"，故用 reset）。
/// - `discard`：`git checkout -- <path>`——工作区恢复到 index 内容（` M` 恢复
///   HEAD、`M M` 仅清工作区部分、暂存内容保留）。破坏性操作，客户端须二次确认。
///
/// 这是写操作（改写 index/工作区），与 `peri/shell` 同类但仅限单文件 git 命令：
/// spawn 执行、5s 超时、不持 sessions 锁、不创建会话、不经 agent/LLM。
/// 失败返回 Err（携带 git stderr），由客户端 toast 展示——与只读 RPC 返回
/// 空结果的展示语义不同。
pub(crate) async fn handle_git_stage_request(params: &Value) -> Result<Value, AcpError> {
    let cwd = params
        .get("cwd")
        .and_then(|v| v.as_str())
        .unwrap_or(".")
        .to_string();
    let path = params
        .get("path")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if path.is_empty() {
        return Err(AcpError::new(-32602, "peri/git_stage: missing `path`"));
    }
    let action = params
        .get("action")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let (program, args): (&str, &[&str]) = match action.as_str() {
        "add" => ("git add", &["--", path.as_str()]),
        "unstage" => ("git reset", &["--", path.as_str()]),
        "discard" => ("git checkout", &["--", path.as_str()]),
        _ => {
            return Err(AcpError::new(
                -32602,
                "peri/git_stage: `action` must be \"add\", \"unstage\" or \"discard\"",
            ));
        }
    };

    let mut command = peri_middlewares::process::shell_command(program, args);
    command
        .current_dir(&cwd)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        // 使 bash 成为进程组组长——超时 kill 时连带子进程，避免孤儿进程存活
        command.process_group(0);
    }

    let child = match command.spawn() {
        Ok(c) => c,
        Err(_) => return Err(AcpError::new(-32603, "peri/git_stage: 无法启动 git")),
    };
    let pid = child.id();
    let output = match tokio::time::timeout(
        std::time::Duration::from_secs(5),
        child.wait_with_output(),
    )
    .await
    {
        Ok(Ok(out)) => out,
        Ok(Err(_)) => return Err(AcpError::new(-32603, "peri/git_stage: 执行失败")),
        Err(_) => {
            // 超时：显式杀进程组兜底（kill_on_drop 只杀直接子进程）
            if let Some(pid) = pid {
                peri_middlewares::process::kill_process_group(pid, "KILL");
            }
            return Err(AcpError::new(-32603, "peri/git_stage: 执行超时"));
        }
    };
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let msg = if err.is_empty() {
            "git 命令执行失败".to_string()
        } else {
            err
        };
        return Err(AcpError::new(-32603, format!("peri/git_stage: {msg}")));
    }
    Ok(serde_json::json!({ "ok": true }))
}

/// `peri/git_patch`：web 客户端"变更"面板对单文件执行 hunk 级操作。
///
/// 参数 `{ "cwd"?: string, "action": "stage" | "unstage" | "discard",
/// "path": string, "patch": string }`（cwd 默认 `"."`）。`path` 用于参数校验
/// （非空）与调用方上下文标识（diff 视图定位等），实际应用内容由 `patch` 驱动。
/// `patch` 为前端从 `peri/git_diff` 输出逐字截取的单 hunk patch（文件头 + 一个
/// `@@` 块）。
/// - `stage`：`git apply --cached --recount --whitespace=nowarn` —— 工作区 hunk 加入暂存区
/// - `unstage`：`git apply --cached --reverse --recount --whitespace=nowarn` ——
///   暂存 hunk 退回工作区（修改保留）
/// - `discard`：`git apply --reverse --recount --whitespace=nowarn` —— 丢弃工作区
///   hunk（恢复 HEAD，破坏性，客户端须二次确认）
///
/// patch 经 child stdin 写入（`-` 读标准输入，不落地临时文件；bash 包装下 stdin
/// 直通 git apply），文本不进 shell 参数，无注入面。`--recount` 容忍前端组装的
/// hunk 行数误差、`--whitespace=nowarn` 容忍往返尾随空白。
/// 写操作（改写 index/工作区），spawn 执行、5s 超时、不持 sessions 锁、不创建
/// 会话、不经 agent/LLM（同 `peri/git_stage`）。失败返回 Err 携带 git stderr，
/// 由客户端 toast 展示。
pub(crate) async fn handle_git_patch_request(params: &Value) -> Result<Value, AcpError> {
    let cwd = params
        .get("cwd")
        .and_then(|v| v.as_str())
        .unwrap_or(".")
        .to_string();
    let path = params
        .get("path")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if path.is_empty() {
        return Err(AcpError::new(-32602, "peri/git_patch: missing `path`"));
    }
    let mut patch = params
        .get("patch")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if patch.is_empty() {
        return Err(AcpError::new(-32602, "peri/git_patch: missing `patch`"));
    }
    // git apply 对末行无换行的 patch 报 "corrupt patch"；前端 splitDiff 重组后
    // 可能丢失末尾换行，补一个保证 stdin 管道可应用
    if !patch.ends_with('\n') {
        patch.push('\n');
    }
    let action = params
        .get("action")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let args: &[&str] = match action.as_str() {
        "stage" => &["--cached", "--recount", "--whitespace=nowarn", "-"],
        "unstage" => &["--cached", "--reverse", "--recount", "--whitespace=nowarn", "-"],
        "discard" => &["--reverse", "--recount", "--whitespace=nowarn", "-"],
        _ => {
            return Err(AcpError::new(
                -32602,
                "peri/git_patch: `action` must be \"stage\", \"unstage\" or \"discard\"",
            ));
        }
    };

    let mut command = peri_middlewares::process::shell_command("git apply", args);
    command
        .current_dir(&cwd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        // 使 bash 成为进程组组长——超时 kill 时连带子进程，避免孤儿进程存活
        command.process_group(0);
    }

    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(_) => return Err(AcpError::new(-32603, "peri/git_patch: 无法启动 git")),
    };
    let pid = child.id();
    // patch 写入 stdin 后显式 close（EOF），git apply 才结束读取
    if let Some(mut stdin) = child.stdin.take() {
        use tokio::io::AsyncWriteExt;
        if let Err(e) = stdin.write_all(patch.as_bytes()).await {
            tracing::debug!(error = %e, "peri/git_patch: 写入 stdin 失败");
        }
        drop(stdin);
    }
    let output = match tokio::time::timeout(
        std::time::Duration::from_secs(5),
        child.wait_with_output(),
    )
    .await
    {
        Ok(Ok(out)) => out,
        Ok(Err(_)) => return Err(AcpError::new(-32603, "peri/git_patch: 执行失败")),
        Err(_) => {
            // 超时：显式杀进程组兜底（kill_on_drop 只杀直接子进程）
            if let Some(pid) = pid {
                peri_middlewares::process::kill_process_group(pid, "KILL");
            }
            return Err(AcpError::new(-32603, "peri/git_patch: 执行超时"));
        }
    };
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let msg = if err.is_empty() {
            "git apply 执行失败".to_string()
        } else {
            err
        };
        return Err(AcpError::new(-32603, format!("peri/git_patch: {msg}")));
    }
    Ok(serde_json::json!({ "ok": true }))
}

/// `peri/git_commit`：web 客户端"变更"面板提交已暂存更改。
///
/// 参数 `{ "cwd"?: string, "message": string }`（cwd 默认 `"."`）。
/// 执行 `git commit -m <message>`——message 作为**字面参数**经 shell 转义
/// （`shell_command` 单引号包裹），不做任何 shell 拼接；只提交已暂存内容
/// （与 `peri/git_stage` 的 add 组合使用）。成功返回
/// `{ "ok": true, "output": <git stdout 首行，形如 `[main abc1234] msg`> }`；
/// 失败（无暂存内容 / 未配置 user 身份 / 非仓库 / 超时）返回 Err 携带 git
/// stderr，由客户端 toast 展示。与 `peri/git_stage` 相同：写操作、spawn 执行、
/// 不持 sessions 锁、不创建会话、不经 agent/LLM。超时放宽到 15s——commit 可能
/// 触发 pre-commit 钩子，5s 不足以覆盖常见钩子耗时。
pub(crate) async fn handle_git_commit_request(params: &Value) -> Result<Value, AcpError> {
    let cwd = params
        .get("cwd")
        .and_then(|v| v.as_str())
        .unwrap_or(".")
        .to_string();
    let message = params
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if message.is_empty() {
        return Err(AcpError::new(-32602, "peri/git_commit: missing `message`"));
    }

    let mut command = peri_middlewares::process::shell_command("git commit", &["-m", message.as_str()]);
    command
        .current_dir(&cwd)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        // 使 bash 成为进程组组长——超时 kill 时连带子进程，避免孤儿进程存活
        command.process_group(0);
    }

    let child = match command.spawn() {
        Ok(c) => c,
        Err(_) => return Err(AcpError::new(-32603, "peri/git_commit: 无法启动 git")),
    };
    let pid = child.id();
    let output = match tokio::time::timeout(
        std::time::Duration::from_secs(15),
        child.wait_with_output(),
    )
    .await
    {
        Ok(Ok(out)) => out,
        Ok(Err(_)) => return Err(AcpError::new(-32603, "peri/git_commit: 执行失败")),
        Err(_) => {
            // 超时：显式杀进程组兜底（kill_on_drop 只杀直接子进程）
            if let Some(pid) = pid {
                peri_middlewares::process::kill_process_group(pid, "KILL");
            }
            return Err(AcpError::new(-32603, "peri/git_commit: 执行超时"));
        }
    };
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let msg = if err.is_empty() {
            "git 命令执行失败".to_string()
        } else {
            err
        };
        return Err(AcpError::new(-32603, format!("peri/git_commit: {msg}")));
    }
    let out = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Ok(serde_json::json!({ "ok": true, "output": out }))
}

/// `peri/git_diff`：web 客户端"变更"面板查看单文件 diff 内容。
///
/// 参数 `{ "cwd"?: string, "path": string, "staged"?: bool, "untracked"?: bool }`
/// （cwd 默认 `"."`，path 相对 cwd 解析，语义与 `session/read_file` 一致）。
/// - 已跟踪：`git diff -- <path>`（工作区）/ `git diff --cached -- <path>`（暂存）
/// - 未跟踪：无版本库基线，服务端读取文件内容合成全量新增 unified diff
///   （`--- /dev/null` + 每行 `+` 前缀），避免 `--no-index /dev/null` 的跨平台问题
/// - 输出按字符上限截断（`truncated: true`）；超时/失败返回 `{diff: "", truncated: false}`
///   而非 Err（纯展示用途）。与 `peri/git_info` 相同：不持 sessions 锁、不创建会话、
///   不经 agent/LLM，只读不改写工作区。
pub(crate) async fn handle_git_diff_request(params: &Value) -> Result<Value, AcpError> {
    let cwd = params
        .get("cwd")
        .and_then(|v| v.as_str())
        .unwrap_or(".")
        .to_string();
    let path = params
        .get("path")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if path.is_empty() {
        return Ok(serde_json::json!({ "diff": "", "truncated": false }));
    }
    let staged = params.get("staged").and_then(|v| v.as_bool()).unwrap_or(false);
    let untracked = params.get("untracked").and_then(|v| v.as_bool()).unwrap_or(false);

    if untracked {
        let (diff, truncated) = synth_untracked_diff(&cwd, &path).await;
        return Ok(serde_json::json!({ "diff": diff, "truncated": truncated }));
    }

    let path_ref = path.as_str();
    let diff_args: &[&str] = if staged {
        &["--cached", "--", path_ref]
    } else {
        &["--", path_ref]
    };
    let mut command = peri_middlewares::process::shell_command("git diff", diff_args);
    command
        .current_dir(cwd)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        command.process_group(0);
    }

    let child = match command.spawn() {
        Ok(c) => c,
        Err(_) => return Ok(serde_json::json!({ "diff": "", "truncated": false })),
    };
    let pid = child.id();
    let output = match tokio::time::timeout(
        std::time::Duration::from_secs(5),
        child.wait_with_output(),
    )
    .await
    {
        Ok(Ok(out)) => out,
        Ok(Err(_)) => return Ok(serde_json::json!({ "diff": "", "truncated": false })),
        Err(_) => {
            if let Some(pid) = pid {
                peri_middlewares::process::kill_process_group(pid, "KILL");
            }
            return Ok(serde_json::json!({ "diff": "", "truncated": false }));
        }
    };
    if !output.status.success() {
        // pathspec 不匹配（如 cwd 为仓库子目录时）或无差异：空 diff
        return Ok(serde_json::json!({ "diff": "", "truncated": false }));
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let truncated = text.chars().count() > GIT_DIFF_CAP_CHARS;
    let mut diff: String = text.chars().take(GIT_DIFF_CAP_CHARS).collect();
    if truncated {
        diff.push_str("\n... (diff 已截断)\n");
    }
    Ok(serde_json::json!({ "diff": diff, "truncated": truncated }))
}

/// 单文件 diff 输出字符上限（超出标记 truncated，避免大文件拖垮 WebSocket 帧/DOM）。
const GIT_DIFF_CAP_CHARS: usize = 200_000;

/// 读取未跟踪文件内容并合成"全量新增" unified diff（`git diff` 不展示未跟踪文件）。
///
/// 路径相对 cwd；读取失败（目录/不存在）返回空 diff 而非 Err。文件按
/// `GIT_DIFF_CAP_CHARS` 上限读取，超出标记 truncated。末行无换行符时省略
/// `\ No newline at end of file` 标注（展示型取舍）。
async fn synth_untracked_diff(cwd: &str, path: &str) -> (String, bool) {
    let full = std::path::Path::new(cwd).join(path);
    let Ok(meta) = tokio::fs::metadata(&full).await else {
        return (String::new(), false);
    };
    if !meta.is_file() {
        // 未跟踪目录（porcelain 显示 `?? dir/`）：无可展示内容
        return (String::new(), false);
    }

    let mut buf = Vec::new();
    let truncated = match tokio::fs::File::open(&full).await {
        Ok(f) => {
            use tokio::io::AsyncReadExt;
            let mut reader = f.take((GIT_DIFF_CAP_CHARS + 1) as u64);
            match reader.read_to_end(&mut buf).await {
                Ok(n) => n > GIT_DIFF_CAP_CHARS,
                Err(_) => return (String::new(), false),
            }
        }
        Err(_) => return (String::new(), false),
    };

    let text = String::from_utf8_lossy(&buf);
    let body: Vec<&str> = text.lines().collect();
    let mut diff = String::new();
    diff.push_str("--- /dev/null\n");
    diff.push_str(&format!("+++ b/{path}\n"));
    diff.push_str(&format!("@@ -0,0 +1,{} @@\n", body.len()));
    for ln in &body {
        diff.push('+');
        diff.push_str(ln);
        diff.push('\n');
    }
    (diff, truncated)
}

/// Adapts `&dyn AcpTransport` into a `ReplaySender` for the TUI path.
struct TuiReplaySender<'a> {
    transport: &'a dyn peri_acp::transport::AcpTransport,
}

#[async_trait::async_trait]
impl ReplaySender for TuiReplaySender<'_> {
    async fn send(
        &self,
        notif: SessionNotification,
    ) -> Result<(), peri_acp::dispatch::ReplayError> {
        let payload = serde_json::to_value(&notif)
            .map_err(|e| peri_acp::dispatch::ReplayError::SendFailed(e.to_string()))?;
        self.transport
            .send_notification("session/update", payload)
            .await
            .map_err(|e| peri_acp::dispatch::ReplayError::SendFailed(e.to_string()))
    }
}

// ── Plugin event pushers ──────────────────────────────────────────────────

async fn push_plugin_action_result(
    transport: &dyn peri_acp::transport::AcpTransport,
    session_id: &str,
    action: &str,
    plugin_name: &str,
    success: bool,
    error: Option<&str>,
    caps: &PeriCaps,
) {
    if !caps.unstable_event {
        return;
    }
    let payload = PluginActionResult {
        action: action.to_string(),
        plugin_name: plugin_name.to_string(),
        success,
        error: error.map(|s| s.to_string()),
    };
    let data = serde_json::to_value(&payload).unwrap_or_default();
    let envelope = serde_json::json!({
        "sessionId": session_id,
        "event": "plugin-action-result",
        "data": data,
    });
    if let Err(e) = transport
        .send_notification("peri/unstable-event", envelope)
        .await
    {
        tracing::warn!(error = %e, "Failed to push plugin-action-result");
    }
}

async fn push_plugin_snapshot(
    transport: &dyn peri_acp::transport::AcpTransport,
    session_id: &str,
    claude_dir: &std::path::Path,
    caps: &PeriCaps,
) {
    if !caps.unstable_event {
        return;
    }
    let plugins = collect_plugin_snapshot(claude_dir);
    let payload = PluginSnapshot { plugins };
    let data = serde_json::to_value(&payload).unwrap_or_default();
    let envelope = serde_json::json!({
        "sessionId": session_id,
        "event": "plugin-snapshot",
        "data": data,
    });
    if let Err(e) = transport
        .send_notification("peri/unstable-event", envelope)
        .await
    {
        tracing::warn!(error = %e, "Failed to push plugin-snapshot");
    }
}

async fn push_plugin_search_result(
    transport: &dyn peri_acp::transport::AcpTransport,
    session_id: &str,
    query: &str,
    results: &[PluginSnapshotEntry],
    caps: &PeriCaps,
) {
    if !caps.unstable_event {
        return;
    }
    let payload = PluginSearchResult {
        query: query.to_string(),
        results: results.to_vec(),
        from_cache: true,
    };
    let data = serde_json::to_value(&payload).unwrap_or_default();
    let envelope = serde_json::json!({
        "sessionId": session_id,
        "event": "plugin-search-result",
        "data": data,
    });
    if let Err(e) = transport
        .send_notification("peri/unstable-event", envelope)
        .await
    {
        tracing::warn!(error = %e, "Failed to push plugin-search-result");
    }
}

fn collect_plugin_snapshot(claude_dir: &std::path::Path) -> Vec<PluginSnapshotEntry> {
    let loaded = peri_middlewares::plugin::load_enabled_plugins_aggregated(claude_dir, None);

    let plugins_path = claude_dir.join("plugins").join("installed_plugins.json");
    let installed = peri_middlewares::plugin::load_installed_plugins(Some(&plugins_path))
        .ok()
        .unwrap_or_default();

    loaded
        .plugins
        .iter()
        .map(|p| PluginSnapshotEntry {
            name: p.manifest.name.clone(),
            version: p.manifest.version.clone(),
            enabled: installed.plugins.iter().any(|ip| ip.name == p.name),
            root: p.install_path.to_string_lossy().to_string(),
            description: p.manifest.description.clone(),
            marketplace: p.marketplace.clone(),
            author: p.manifest.author.as_ref().map(|a| a.name.clone()),
            skills_count: p.skills_roots.len(),
            commands_count: p.commands.len(),
            agents_count: p.agents_dirs.len(),
            mcp_count: p.mcp_servers.len(),
            install_scope: installed
                .plugins
                .iter()
                .find(|ip| ip.name == p.name)
                .map(|ip| format!("{:?}", ip.scope).to_lowercase())
                .unwrap_or_default(),
            load_error: None,
        })
        .collect()
}

fn search_marketplace_plugins(
    query: &str,
    cache_dir: &std::path::Path,
) -> Vec<PluginSnapshotEntry> {
    let query_lower = query.to_lowercase();
    let mut results = Vec::new();

    if let Ok(entries) = std::fs::read_dir(cache_dir) {
        for entry in entries.flatten() {
            let mp_dir = entry.path();
            let mp_name = mp_dir
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            let manifest_path = mp_dir.join("marketplace.json");
            if let Ok(content) = std::fs::read_to_string(&manifest_path)
                && let Ok(manifest) = serde_json::from_str::<serde_json::Value>(&content)
                && let Some(plugins) = manifest.get("plugins").and_then(|v| v.as_array())
            {
                for p in plugins {
                    let name = p.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    let desc = p.get("description").and_then(|v| v.as_str()).unwrap_or("");
                    if name.to_lowercase().contains(&query_lower)
                        || desc.to_lowercase().contains(&query_lower)
                    {
                        results.push(PluginSnapshotEntry {
                            name: name.to_string(),
                            version: p
                                .get("version")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                            enabled: false,
                            root: String::new(),
                            description: desc.to_string(),
                            marketplace: mp_name.clone(),
                            author: p
                                .get("author")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string()),
                            skills_count: 0,
                            commands_count: 0,
                            agents_count: 0,
                            mcp_count: 0,
                            install_scope: String::new(),
                            load_error: None,
                        });
                    }
                }
            }
        }
    }
    results
}

#[cfg(test)]
#[path = "requests_test.rs"]
mod tests;
