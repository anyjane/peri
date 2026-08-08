//! 提交消费者——SUBMIT_TX channel → acp_client.prompt()。
//!
//! 这是 S4 的核心：InputArea 写入 channel 的用户文本在此被取出，转成
//! `MessageContent::text(...)` 并调用 `AcpTuiClient::prompt()`。同时承担
//! **首次会话懒初始化**：用户第一次提交时如果还没有 session，先创建。
//!
//! 设计：
//! - 单消费者，从 `mpsc::UnboundedReceiver<SubmitRequest>` 顺序读取（保证提交顺序）
//! - 与 notifier / bridge 并行运行，三者通过独立 channel 解耦
//! - shutdown 信号触发时干净退出，不发残留请求

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::Local;
use fluent_bundle::FluentValue;
use peri_agent::messages::MessageContent;
use peri_middlewares::hitl::PermissionMode;
use ratatui::text::Line;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::acp_client::AcpTuiClient;
use crate::i18n;
use crate::kit::acp_events;
use crate::kit::acp_types::{AcpEventData, AcpEventWithEpoch};
use crate::kit::atoms::{
    ACP_STATE, ACTIVE_SESSION_ID, BRIDGE_RESET_COUNTER, EXIT_REQUESTED, LOADING_EPOCH,
    LOCAL_EVENT_TX, NOTIFICATION, PERI_CONFIG_HANDLE, PERMISSION_MODE_HANDLE, RENDER_HEARTBEAT,
    REWIND_ACTION_TX,
};
use crate::kit::submit_request::{
    ExportMode, SessionControlRequest, SubmitRequest, ViewActionRequest,
};

/// 启动提交消费者后台任务。
///
/// 参数：
/// - `acp_client`：克隆自 build_app_and_acp 返回的 AcpTuiClient（Clone + Arc 内部）
/// - `rx`：SUBMIT_TX 的接收端（由 entry::run_kit_fullscreen 创建 channel 时拿到）
/// - `cwd`：用于首次 new_session 时传给 ACP server
/// - `shutdown`：与 notifier / bridge 共享的同一 CancellationToken
pub fn spawn_submit_consumer(
    acp_client: AcpTuiClient,
    mut rx: mpsc::UnboundedReceiver<SubmitRequest>,
    cwd: String,
    shutdown: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        info!("kit submit_consumer: started");
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => {
                    info!("kit submit_consumer: shutdown signal received, exiting");
                    break;
                }
                msg = rx.recv() => {
                    match msg {
                        None => {
                            info!("kit submit_consumer: SUBMIT_TX dropped, exiting");
                            break;
                        }
                        Some(request) => {
                            if let Err(e) = handle_submit(&acp_client, &cwd, request).await {
                                error!(error = %e, "kit submit_consumer: prompt failed");
                                clear_loading_state();
                            }
                        }
                    }
                }
            }
        }
    })
}

/// 处理单条提交：确保 session 存在 → 发送 prompt。
/// `/clear`（及别名 `/cls` `/reset`）不经过 agent，直接创建新会话。
async fn handle_submit(
    acp_client: &AcpTuiClient,
    cwd: &str,
    request: SubmitRequest,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    match request {
        SubmitRequest::AgentText(text) => handle_agent_text_submit(acp_client, cwd, text).await,
        SubmitRequest::ShellCommand(cmd) => handle_shell_command(cwd, cmd).await,
        SubmitRequest::KeepGoing => handle_keepgoing_submit(acp_client, cwd).await,
        SubmitRequest::SessionControl(SessionControlRequest::Clear) => {
            handle_clear_submit(acp_client, cwd).await
        }
        SubmitRequest::SessionControl(SessionControlRequest::Rewind(args)) => {
            info!("kit submit_consumer: /rewind intercepted, forwarding to rewind_consumer");
            if let Some(tx) = REWIND_ACTION_TX.get() {
                let _ = tx.send(crate::kit::rewind_action::RewindAction::Confirm {
                    target_message_id: args.target_message_id,
                });
            }
            Ok(())
        }
        SubmitRequest::SessionControl(SessionControlRequest::ToggleSetup) => {
            warn!("kit submit_consumer: unexpected ToggleSetup request in consumer");
            Ok(())
        }
        SubmitRequest::ViewAction(action) => {
            info!(action = ?action, "kit submit_consumer: view-layer command intercepted");
            execute_view_action(action, acp_client, cwd);
            Ok(())
        }
        SubmitRequest::OpenPanel(kind) => {
            warn!(
                ?kind,
                "kit submit_consumer: unexpected OpenPanel request in consumer"
            );
            Ok(())
        }
    }
}

async fn handle_clear_submit(
    acp_client: &AcpTuiClient,
    cwd: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    info!("kit submit_consumer: /clear intercepted, creating new session");

    ACTIVE_SESSION_ID.set(String::new());
    BRIDGE_RESET_COUNTER.set(BRIDGE_RESET_COUNTER.get().wrapping_add(1));
    acp_events::push_view_models_for_reset();
    {
        let ref_guard = ACP_STATE.state();
        let mut acp = ref_guard.write();
        acp.is_loading = false;
    }
    // H1/M3/L5/L10：同步清空弹窗 payload、Todo 列表、输入历史指针，
    // 防止旧 session 残留阻塞新会话。close_popup 在无弹窗时是 no-op，安全；
    // TODO_ITEMS 会在新 session 的 SessionUpdate::Plan 事件到来时重新填充；
    // reset_history_cursor 仅清浏览指针与草稿，INPUT_HISTORY 栈保留。
    // REWIND_PREVIEW 跟随会话生命周期：clear 后旧消息 id 已失效，必须清空，
    // 否则双击 Esc 会看到已删除的候选（服务端 rewind 报 not found）。
    crate::kit::popup_overlay::close_popup();
    *crate::kit::atoms::REWIND_PREVIEW.state().write() = None;
    *crate::kit::atoms::REWIND_TARGET_TEXT.state().write() = None;
    *crate::kit::atoms::REWIND_BUDGET_STATE.state().write() =
        crate::kit::atoms::RewindBudgetState::Idle;
    *crate::kit::atoms::REWIND_QUERY_ERROR.state().write() = None;
    *crate::kit::atoms::TODO_ITEMS.state().write() = Vec::new();
    crate::kit::input_history::reset_history_cursor();

    let new_sid = acp_client.new_session(cwd, None).await?;
    ACTIVE_SESSION_ID.set(new_sid);
    BRIDGE_RESET_COUNTER.set(BRIDGE_RESET_COUNTER.get().wrapping_add(1));

    acp_events::push_view_models_for_reset();
    {
        let ref_guard = ACP_STATE.state();
        let mut acp = ref_guard.write();
        acp.is_loading = false;
    }
    Ok(())
}

async fn handle_agent_text_submit(
    acp_client: &AcpTuiClient,
    cwd: &str,
    text: String,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(());
    }

    if !acp_client.has_session() {
        info!(cwd = %cwd, "kit submit_consumer: creating initial session");
        let session_id = acp_client.new_session(cwd, None).await?;
        ACTIVE_SESSION_ID.set(session_id);
        BRIDGE_RESET_COUNTER.set(BRIDGE_RESET_COUNTER.get().wrapping_add(1));
    }

    // 通过 LOCAL_EVENT_TX 发送 PromptSubmitted 事件到 acp_bridge，
    // 由 bridge 统一管理 phase/variant/is_loading 状态。
    {
        if let Some(tx) = LOCAL_EVENT_TX.get() {
            let _ = tx.send(AcpEventWithEpoch {
                event: AcpEventData::PromptSubmitted,
                active_session_id: String::new(),
            });
        } else {
            warn!("LOCAL_EVENT_TX not initialized, PromptSubmitted event dropped");
        }
    }
    // 递增 loading epoch：message_area 据此检测新一轮 loading 会话，
    // 避免 rapid toggle（如 TurnDone → drain_input_buffer → 新 prompt）
    // 在同一渲染周期内完成时组件错过 is_loading 的 false 中间态。
    *LOADING_EPOCH.state().write() += 1;
    tracing::info!(
        target: "msg_scroll_diag",
        "submit_consumer: emitted PromptSubmitted event, LOADING_EPOCH incremented, about to call prompt()",
    );

    let content = MessageContent::text(trimmed.to_string());
    acp_client.prompt(&content).await.map_err(|e| {
        warn!(error = %e, "kit submit_consumer: prompt RPC failed");
        Box::new(e) as Box<dyn std::error::Error + Send + Sync>
    })?;
    Ok(())
}

/// `!cmd` 本地 shell 命令执行。
///
/// 语义：
/// - 整条命令作为 shell 脚本执行（支持管道、分号、重定向、变量等），复用
///   `peri_middlewares::process::shell_command` 的跨平台 wrapper（Unix `bash -c`）
/// - 在会话 cwd 下运行；stdout 与 stderr 合并输出
/// - **不调用 acp_client.prompt()**——不产生 LLM 请求，也不进入 LLM 上下文
/// - 结果经 `CommittedShellText`（preformatted）气泡直接追加到 committed 渲染
/// - 超时 / 启动失败 / 非零退出码均以气泡文本呈现并返回 Ok——返回 Err 会被
///   spawn_submit_consumer 当作 prompt 失败处理并清 loading 状态，语义不符
const SHELL_COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
const SHELL_OUTPUT_CAP_CHARS: usize = 50_000;

async fn handle_shell_command(
    cwd: &str,
    cmd: String,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let outcome = run_shell_command(cwd, &cmd).await;
    push_shell_result(outcome.text);
    Ok(())
}

/// 在 `cwd` 下执行 shell 脚本并组装展示文本（纯数据返回，便于测试）。
///
/// 超时 / 启动失败 / 非零退出码都在 `text` 内以气泡文本呈现，不返回 Err——
/// 上层 handle_submit 的 Err 会被 spawn_submit_consumer 当作 prompt 失败处理。
/// `pub(crate)`：web 客户端 `peri/shell` 请求（ACP 侧本地 `!cmd` 执行）复用。
pub(crate) async fn run_shell_command(cwd: &str, cmd: &str) -> ShellOutcome {
    let mut command = peri_middlewares::process::shell_command(cmd, &[]);
    command
        .current_dir(cwd)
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
        Err(e) => {
            return ShellOutcome {
                text: i18n::tr_args(
                    "shell-spawn-error",
                    &[("error".into(), FluentValue::from(e.to_string()))],
                ),
            };
        }
    };
    let pid = child.id();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let result = tokio::time::timeout(SHELL_COMMAND_TIMEOUT, async {
        // 并发读取 stdout/stderr 两个管道，边读边按字节上限截断——避免
        // wait_with_output 先全量缓冲（`!yes` 等超大输出可 OOM）。截断按字节
        // 近似，最终展示仍走 char-safe 的 cap_shell_output。输出顺序固定为
        // stdout 在前 stderr 在后（无法重建真实交错，属已知取舍）。
        let out_fut = read_pipe_capped(stdout, SHELL_OUTPUT_CAP_CHARS);
        let err_fut = read_pipe_capped(stderr, SHELL_OUTPUT_CAP_CHARS);
        let ((out, out_t), (err, err_t)) = tokio::join!(out_fut, err_fut);
        let truncated = out_t || err_t;
        // 读取到上限后停止排空管道：若不杀进程组，子进程会因写满管道阻塞，
        // child.wait() 将挂到超时
        if truncated {
            kill_shell_group(pid);
        }
        let status = child.wait().await?;
        Ok::<_, std::io::Error>((status, out, err, truncated))
    })
    .await;

    let (status, out, err, truncated) = match result {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            return ShellOutcome {
                text: i18n::tr_args(
                    "shell-spawn-error",
                    &[("error".into(), FluentValue::from(e.to_string()))],
                ),
            };
        }
        Err(_) => {
            // 超时：显式杀进程组兜底（kill_on_drop 只杀直接子进程，bash 的
            // 孙进程可能存活）
            kill_shell_group(pid);
            return ShellOutcome {
                text: i18n::tr("shell-timeout"),
            };
        }
    };

    let mut combined = out;
    combined.extend_from_slice(&err);
    let mut text = cap_shell_output(&combined, truncated);
    if !status.success() {
        text.push('\n');
        match status.code() {
            Some(code) => text.push_str(&i18n::tr_args(
                "shell-exit-code",
                &[("code".into(), FluentValue::from(code))],
            )),
            None => {
                // 被信号杀死（kill -9 / OOM）：code() 为 None，需显式提示失败
                text.push_str(&i18n::tr("shell-killed"));
            }
        }
    }
    ShellOutcome { text }
}

/// 杀进程组（pid 为 None 时 no-op）。
fn kill_shell_group(pid: Option<u32>) {
    if let Some(pid) = pid {
        peri_middlewares::process::kill_process_group(pid, "KILL");
    }
}

/// 读取管道到 EOF 或 `cap_bytes` 上限；返回（内容, 是否触顶截断）。
/// 触顶后不再读取（上层负责杀进程组，避免写满管道阻塞）。
async fn read_pipe_capped<R: tokio::io::AsyncRead + Unpin>(
    reader: Option<R>,
    cap_bytes: usize,
) -> (Vec<u8>, bool) {
    use tokio::io::AsyncReadExt;
    let mut reader = match reader {
        Some(r) => r,
        None => return (Vec::new(), false),
    };
    let mut buf: Vec<u8> = Vec::with_capacity(cap_bytes.min(65536));
    let mut tmp = [0u8; 4096];
    loop {
        match reader.read(&mut tmp).await {
            Ok(0) => break,
            Ok(n) => {
                if buf.len() + n > cap_bytes {
                    let room = cap_bytes.saturating_sub(buf.len());
                    buf.extend_from_slice(&tmp[..room]);
                    return (buf, true);
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            Err(_) => break,
        }
    }
    (buf, false)
}

/// shell 执行结果：`text` 为可直接渲染的气泡文本。
pub(crate) struct ShellOutcome {
    pub(crate) text: String,
}

/// 将 shell 输出转换为气泡文本：超长时保留末尾 `SHELL_OUTPUT_CAP_CHARS` 字符，
/// 并在开头标注截断提示（命令输出通常尾部信息更有价值，如构建错误）。
/// `read_truncated`：读取阶段已按字节上限截断——此时即使字符数未超上限也要提示。
fn cap_shell_output(bytes: &[u8], read_truncated: bool) -> String {
    let lossy = String::from_utf8_lossy(bytes);
    let total = lossy.chars().count();
    let over = total > SHELL_OUTPUT_CAP_CHARS;
    if !over && !read_truncated {
        return lossy.into_owned();
    }
    let keep: String = if over {
        lossy.chars().skip(total - SHELL_OUTPUT_CAP_CHARS).collect()
    } else {
        lossy.into_owned()
    };
    format!(
        "{}\n\n{}",
        i18n::tr_args(
            "shell-truncated",
            &[(
                "max".into(),
                FluentValue::from(SHELL_OUTPUT_CAP_CHARS as i64),
            )],
        ),
        keep
    )
}

/// 将 shell 命令结果作为气泡追加到 committed 渲染。
/// 复用 committed 事件通道（与 input_area 的 LocalUserBubble 同一路径）。
/// 使用 `CommittedShellText`（preformatted）——shell 输出的单换行不被
/// markdown soft-break 折叠，逐行原样渲染。
fn push_shell_result(text: String) {
    use crate::kit::acp_types::AcpEventData;
    if let Some(tx) = LOCAL_EVENT_TX.get() {
        let _ = tx.send(AcpEventWithEpoch {
            event: AcpEventData::CommittedShellText { text },
            active_session_id: String::new(),
        });
    } else {
        warn!("LOCAL_EVENT_TX not initialized, shell result dropped");
    }
}

/// keepgoing 提交：向 ACP 发送空白 user prompt。
///
/// 与 `handle_agent_text_submit` 的差异：
/// - 不 trim/丢弃空文本——空白 prompt 是 keepgoing 的协议语义（服务端不插入
///   user 消息但继续运行 agent loop，见 `run_session_loop` 的 keepgoing 分支）
/// - 不发送 LocalUserBubble——TUI 不应显示空气泡
/// - 不进输入历史
async fn handle_keepgoing_submit(
    acp_client: &AcpTuiClient,
    _cwd: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if !acp_client.has_session() {
        // 无会话（或无可继续的轮次）时 no-op——按钮仅在有 summary 时显示，此为防御分支
        info!("kit submit_consumer: keepgoing ignored (no active session)");
        return Ok(());
    }

    // 与 handle_agent_text_submit 相同的 loading 状态切换：PromptSubmitted 事件
    // 由 bridge 统一管理 phase/variant/is_loading 状态。
    if let Some(tx) = LOCAL_EVENT_TX.get() {
        let _ = tx.send(AcpEventWithEpoch {
            event: AcpEventData::PromptSubmitted,
            active_session_id: String::new(),
        });
    } else {
        warn!("LOCAL_EVENT_TX not initialized, PromptSubmitted event dropped");
    }
    // 递增 loading epoch：message_area 据此检测新一轮 loading 会话（同 handle_agent_text_submit）
    *LOADING_EPOCH.state().write() += 1;
    tracing::info!(
        target: "msg_scroll_diag",
        "submit_consumer: keepgoing prompt submitted, LOADING_EPOCH incremented",
    );

    acp_client
        .prompt(&MessageContent::text(""))
        .await
        .map_err(|e| {
            warn!(error = %e, "kit submit_consumer: keepgoing prompt RPC failed");
            Box::new(e) as Box<dyn std::error::Error + Send + Sync>
        })?;
    Ok(())
}

/// 执行视图层操作。
fn execute_view_action(action: ViewActionRequest, acp_client: &AcpTuiClient, cwd: &str) {
    match action {
        ViewActionRequest::CycleProvider => {
            // 语义改为循环 active_alias 四档（fable → opus → sonnet → haiku）
            if let Some(cfg_handle) = PERI_CONFIG_HANDLE.get() {
                let cfg = cfg_handle.read();
                let aliases = ["fable", "opus", "sonnet", "haiku"];
                let current = &cfg.config.active_alias;
                let idx = aliases.iter().position(|a| *a == current).unwrap_or(0);
                let next = aliases[(idx + 1) % aliases.len()].to_string();
                drop(cfg);
                let client = acp_client.clone();
                let cfg_handle = cfg_handle.clone();
                tokio::spawn(async move {
                    let mut new_cfg = cfg_handle.read().clone();
                    new_cfg.config.active_alias = next;
                    let _ = client.update_config(&new_cfg).await;
                });
            }
        }
        ViewActionRequest::CyclePermissionMode => {
            if let Some(mode_handle) = PERMISSION_MODE_HANDLE.get() {
                let current = mode_handle.load();
                let next = match current {
                    PermissionMode::Default => PermissionMode::AcceptEdit,
                    PermissionMode::AcceptEdit => PermissionMode::AutoMode,
                    PermissionMode::AutoMode => PermissionMode::Bypass,
                    PermissionMode::Bypass => PermissionMode::Default,
                };
                mode_handle.store(next);
            }
        }
        ViewActionRequest::ExportText(mode) => {
            let message = match export_debug_text(mode, cwd) {
                Ok(path) => i18n::tr_args(
                    "export-success",
                    &[("path".into(), FluentValue::from(path.display().to_string()))],
                ),
                Err(err) => i18n::tr_args(
                    "export-fail",
                    &[("error".into(), FluentValue::from(err.to_string()))],
                ),
            };
            *NOTIFICATION.state().write() = Some(crate::kit::atoms::Notification {
                message,
                until: Instant::now() + Duration::from_secs(5),
            });
            RENDER_HEARTBEAT.set(RENDER_HEARTBEAT.get().wrapping_add(1));
        }
        ViewActionRequest::Exit => {
            info!("kit submit_consumer: /exit command received, requesting app exit");
            EXIT_REQUESTED.set(true);
        }
    }
}

fn export_debug_text(
    mode: ExportMode,
    cwd: &str,
) -> Result<PathBuf, Box<dyn std::error::Error + Send + Sync>> {
    let lines = collect_debug_export_lines(mode);
    let text = lines_to_plain_text(&lines);
    let path = debug_export_path(cwd);
    std::fs::write(&path, text)?;
    Ok(path)
}

fn collect_debug_export_lines(_mode: ExportMode) -> Vec<Line<'static>> {
    let snapshot = crate::kit::atoms::VIEW_MODELS.state().read().clone();
    let mut all_lines: Vec<Line<'static>> = Vec::new();
    for item in snapshot.items.iter() {
        let text = extract_vm_text(item);
        if !text.is_empty() {
            all_lines.push(Line::from(text));
        }
    }
    all_lines
}

fn extract_vm_text(vm: &crate::kit::tui_render_unit::TuiRenderUnit) -> String {
    use crate::kit::tui_render_unit::TuiRenderUnit;
    match vm {
        TuiRenderUnit::TuiUserBubble(data) => data.text.clone(),
        TuiRenderUnit::TuiAssistantBubble(data) => data.text.clone(),
        TuiRenderUnit::TuiToolCard(data) => format!(
            "[{}] {} -> {}",
            data.tool_name, data.input_summary, data.output_summary
        ),
        TuiRenderUnit::TuiSystemNote(data) => data.text.clone(),
        TuiRenderUnit::TuiSubAgentGroup(data) => {
            let mut text = format!("[SubAgent: {}]", data.agent_name);
            for child in data.view_models.iter() {
                let child_text = extract_vm_text(child);
                if !child_text.is_empty() {
                    text.push_str("\n  ");
                    text.push_str(&child_text);
                }
            }
            text
        }
        TuiRenderUnit::TuiCollapsedGroup(data) => {
            format!("[Collapsed: {} ({} items)]", data.title, data.count)
        }
        TuiRenderUnit::TuiDivider(data) => data.label.as_deref().unwrap_or("---").to_string(),
        TuiRenderUnit::TuiAskUserBlock(data) => data
            .items
            .iter()
            .map(|i| format!("Q: {} A: {}", i.header, i.answer))
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

fn lines_to_plain_text(lines: &[Line<'static>]) -> String {
    let mut output = String::new();
    for line in lines {
        for span in &line.spans {
            output.push_str(span.content.as_ref());
        }
        output.push('\n');
    }
    output
}

fn debug_export_path(cwd: &str) -> PathBuf {
    Path::new(cwd).join(format!(
        "peri-debug-export-{}.txt",
        Local::now().format("%Y%m%d-%H%M%S")
    ))
}

/// 清空 loading 状态——prompt 失败时兜底，防止 loading 永久卡死。
fn clear_loading_state() {
    let ref_guard = ACP_STATE.state();
    let mut acp = ref_guard.write();
    acp.is_loading = false;
}

/// 启动取消消费者后台任务。
///
/// 监听 CANCEL_TX channel，收到信号时调用 `acp_client.cancel()` 中断当前 agent。
/// 与 submit_consumer / notifier / bridge 并行运行，通过独立 channel 解耦。
///
/// 参数：
/// - `acp_client`：克隆自 build_app_and_acp 返回的 AcpTuiClient
/// - `rx`：CANCEL_TX 的接收端（由 entry::run_kit_fullscreen 创建 channel 时拿到）
/// - `shutdown`：与 notifier / bridge 共享的同一 CancellationToken
pub fn spawn_cancel_consumer(
    acp_client: AcpTuiClient,
    mut rx: mpsc::UnboundedReceiver<()>,
    shutdown: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        info!("kit cancel_consumer: started");
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => {
                    info!("kit cancel_consumer: shutdown signal received, exiting");
                    break;
                }
                msg = rx.recv() => {
                    match msg {
                        None => {
                            info!("kit cancel_consumer: CANCEL_TX dropped, exiting");
                            break;
                        }
                        Some(()) => {
                            if let Err(e) = acp_client.cancel().await {
                                tracing::warn!(%e, "cancel_consumer: cancel 失败");
                            }
                        }
                    }
                }
            }
        }
    })
}

#[cfg(test)]
#[path = "submit_consumer_test.rs"]
mod tests;
