//! ACP Stdio 模式：通过 stdin/stdout JSON-RPC 与 IDE client 通信

mod commands;
mod context;
mod freeze;
mod init;
mod model;
mod notification;
mod session;
mod transport;

use std::sync::Arc;

use crate::acp_server::{AcpServerConfig, SessionQueueStore, queue_dir};

// ─── run_acp_stdio ───────────────────────────────────────────────────────

/// 构建 Web 前端（`peri web --client`）的 ACP Server 配置。
///
/// 复用 stdio 的完整初始化（config/provider/cron/MCP/plugins/hooks/thread store/
/// langfuse/session_manager），转换为 transport 无关的 [`AcpServerConfig`]，
/// 供 `run_acp_server` 驱动（WebSocket 传输见 `crate::web`）。
pub async fn build_web_acp_config(cwd: String) -> anyhow::Result<AcpServerConfig> {
    let ctx = init::init_stdio_context(cwd.clone()).await?;

    // plugin_hooks = hook_groups 拍平（与 launch.rs 的 flat_hooks 口径一致）
    let plugin_hooks = ctx.hook_groups.iter().flatten().cloned().collect();

    Ok(AcpServerConfig {
        provider: ctx.provider.clone(),
        peri_config: ctx.peri_config.clone(),
        permission_mode: ctx.permission_mode.clone(),
        cron_scheduler: Some(ctx.cron_scheduler.clone()),
        mcp_pool: ctx.mcp_pool.clone(),
        channel_state: ctx.channel_state.clone(),
        plugin_skill_roots: ctx.plugin_skill_roots.clone(),
        plugin_agent_dirs: ctx.plugin_agent_dirs.clone(),
        plugin_hooks,
        plugin_loaded: ctx.plugin_loaded.clone(),
        hook_groups: ctx.hook_groups.clone(),
        plugin_lsp_servers: ctx.plugin_lsp_servers.clone(),
        tool_search_index: ctx.tool_search_index.clone(),
        shared_tools: ctx.shared_tools.clone(),
        thread_store: ctx.thread_store.clone(),
        queue_store: Arc::new(SessionQueueStore::new(queue_dir())),
        langfuse_session: ctx.langfuse_session.clone(),
        config_path: crate::config::config_path(),
        session_manager: ctx.session_manager.clone(),
        active_cwd: cwd,
        workspace_switch: None, // web 层装配后设置（run_web_server / WorkspaceSwitch 实现内）
    })
}

pub async fn run_acp_stdio(cwd: String) -> anyhow::Result<()> {
    let ctx = init::init_stdio_context(cwd).await?;

    use agent_client_protocol::{
        Agent, Client, ConnectionTo, Stdio,
        schema::v1::{
            CancelNotification, CloseSessionRequest, CloseSessionResponse, ForkSessionRequest,
            InitializeRequest, ListSessionsRequest, LoadSessionRequest, NewSessionRequest,
            PromptRequest, ResumeSessionRequest, SetSessionConfigOptionRequest,
            SetSessionModeRequest,
        },
    };

    let ctx_clone = ctx.clone();

    Agent
        .builder()
        .name("peri-acp")
        // ── initialize ──
        .on_receive_request(
            {
                let ctx = ctx_clone.clone();
                async move |req: InitializeRequest, responder, cx| {
                    transport::handle_initialize(&ctx, req, responder, cx).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ── session/new ──
        .on_receive_request(
            {
                let ctx = ctx_clone.clone();
                async move |req: NewSessionRequest, responder, cx: ConnectionTo<Client>| {
                    session::create::handle_new(&ctx, req, responder, cx).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ── session/list ──
        .on_receive_request(
            {
                let ctx = ctx_clone.clone();
                async move |req: ListSessionsRequest, responder, _cx: ConnectionTo<Client>| {
                    // handle_list 失败时传播 JSON-RPC 错误（此前吞错返回空列表，
                    // 客户端无法区分"无会话"与"列举失败"）。
                    match session::control::handle_list(&ctx, req).await {
                        Ok(resp) => {
                            let _ = responder.respond(resp);
                            Ok(())
                        }
                        Err(e) => Err(e),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ── session/prompt ──
        .on_receive_request(
            {
                let ctx = ctx_clone.clone();
                async move |req: PromptRequest, responder, cx: ConnectionTo<Client>| {
                    session::prompt::handle_prompt(&ctx, req, responder, cx).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ── session/set_mode ──
        .on_receive_request(
            {
                let ctx = ctx_clone.clone();
                async move |req: SetSessionModeRequest, responder, cx: ConnectionTo<Client>| {
                    session::config::handle_set_mode(&ctx, req, responder, cx).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ── session/set_config_option ──
        .on_receive_request(
            {
                let ctx = ctx_clone.clone();
                async move |req: SetSessionConfigOptionRequest,
                            responder,
                            cx: ConnectionTo<Client>| {
                    session::config::handle_set_config_option(&ctx, req, responder, cx).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ── session/cancel ──
        .on_receive_notification(
            {
                let ctx = ctx_clone.clone();
                async move |_notif: CancelNotification, _cx| {
                    session::control::handle_cancel(&ctx, &_notif.session_id.0);
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        // ── session/close ──
        .on_receive_request(
            {
                let ctx = ctx_clone.clone();
                async move |req: CloseSessionRequest, responder, _cx: ConnectionTo<Client>| {
                    session::control::handle_close(&ctx, &req.session_id.0).await;
                    let _ = responder.respond(CloseSessionResponse::new());
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ── session/resume ──
        .on_receive_request(
            {
                let ctx = ctx_clone.clone();
                async move |req: ResumeSessionRequest, responder, _cx: ConnectionTo<Client>| {
                    session::create::handle_resume(&ctx, req, responder, _cx).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ── session/load ──
        .on_receive_request(
            {
                let ctx = ctx_clone.clone();
                async move |req: LoadSessionRequest, responder, cx: ConnectionTo<Client>| {
                    session::create::handle_load(&ctx, req, responder, cx).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ── session/fork ──
        .on_receive_request(
            {
                let ctx = ctx_clone.clone();
                async move |req: ForkSessionRequest, responder, _cx: ConnectionTo<Client>| {
                    session::create::handle_fork(&ctx, req, responder, _cx).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ── session/update_config (custom extension) ──
        .on_receive_request(
            {
                let ctx = ctx_clone.clone();
                async move |req: agent_client_protocol::UntypedMessage,
                            responder,
                            cx: ConnectionTo<Client>| {
                    session::config::handle_update_config(&ctx, req, responder, cx).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ── session/delete (custom extension) ──
        .on_receive_request(
            {
                let ctx = ctx_clone.clone();
                async move |req: agent_client_protocol::UntypedMessage,
                            responder,
                            _cx: ConnectionTo<Client>| {
                    session::control::handle_delete(&ctx, req, responder).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ── session/rename (custom extension) ──
        .on_receive_request(
            {
                let ctx = ctx_clone.clone();
                async move |req: agent_client_protocol::UntypedMessage,
                            responder,
                            cx: ConnectionTo<Client>| {
                    session::control::handle_rename(&ctx, req, responder, cx).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ── session/list_workspaces (custom extension) ──
        .on_receive_request(
            {
                let ctx = ctx_clone.clone();
                async move |req: agent_client_protocol::UntypedMessage,
                            responder,
                            _cx: ConnectionTo<Client>| {
                    session::control::handle_list_workspaces(&ctx, req, responder).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ── session/set_hidden (custom extension：会话隐藏/显示) ──
        .on_receive_request(
            {
                let ctx = ctx_clone.clone();
                async move |req: agent_client_protocol::UntypedMessage,
                            responder,
                            _cx: ConnectionTo<Client>| {
                    session::control::handle_set_hidden(&ctx, req, responder).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ── session/list_files (custom extension) ──
        .on_receive_request(
            {
                let ctx = ctx_clone.clone();
                async move |req: agent_client_protocol::UntypedMessage,
                            responder,
                            _cx: ConnectionTo<Client>| {
                    session::control::handle_list_files(&ctx, req, responder).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ── workspace/list_dirs (custom extension：目录导航) ──
        .on_receive_request(
            {
                let ctx = ctx_clone.clone();
                async move |req: agent_client_protocol::UntypedMessage,
                            responder,
                            _cx: ConnectionTo<Client>| {
                    session::control::handle_list_dirs(&ctx, req, responder).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ── workspace/open (custom extension：stdio 不支持，返回明确错误) ──
        .on_receive_request(
            {
                let ctx = ctx_clone.clone();
                async move |req: agent_client_protocol::UntypedMessage,
                            responder,
                            _cx: ConnectionTo<Client>| {
                    session::control::handle_open_workspace(&ctx, req, responder).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ── session/read_file (custom extension) ──
        .on_receive_request(
            {
                let ctx = ctx_clone.clone();
                async move |req: agent_client_protocol::UntypedMessage,
                            responder,
                            _cx: ConnectionTo<Client>| {
                    session::control::handle_read_file(&ctx, req, responder).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ── queue/* (custom extension：任务队列，双端注册纪律) ──
        .on_receive_request(
            { let ctx = ctx_clone.clone();
              async move |req: agent_client_protocol::UntypedMessage, responder, _cx: ConnectionTo<Client>| {
                session::control::handle_queue_get(&ctx, req, responder).await
            } },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            { let ctx = ctx_clone.clone();
              async move |req: agent_client_protocol::UntypedMessage, responder, cx: ConnectionTo<Client>| {
                session::control::handle_queue_add(&ctx, req, responder, cx).await
            } },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            { let ctx = ctx_clone.clone();
              async move |req: agent_client_protocol::UntypedMessage, responder, cx: ConnectionTo<Client>| {
                session::control::handle_queue_move(&ctx, req, responder, cx).await
            } },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            { let ctx = ctx_clone.clone();
              async move |req: agent_client_protocol::UntypedMessage, responder, cx: ConnectionTo<Client>| {
                session::control::handle_queue_remove(&ctx, req, responder, cx).await
            } },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            { let ctx = ctx_clone.clone();
              async move |req: agent_client_protocol::UntypedMessage, responder, cx: ConnectionTo<Client>| {
                session::control::handle_queue_clear(&ctx, req, responder, cx).await
            } },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            { let ctx = ctx_clone.clone();
              async move |req: agent_client_protocol::UntypedMessage, responder, cx: ConnectionTo<Client>| {
                session::control::handle_queue_run(&ctx, req, responder, cx).await
            } },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_to(Stdio::new().with_debug(transport::cancel_debug_hook(ctx_clone.clone())))
        .await
        .map_err(|e| anyhow::anyhow!("ACP error: {e}"))
}
