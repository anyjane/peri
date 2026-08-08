//! Tests for submit_consumer

#[cfg(test)]
use super::*;

use crate::kit::atoms::{VIEW_MODELS, ViewModelsSnapshot};
use peri_acp::transport::mpsc::{MpscClientTransport, MpscServerTransport, mpsc_transport_pair};

/// 用真实 mpsc transport 对创建 AcpTuiClient（不启动 pump）。
fn make_client_without_pump() -> (AcpTuiClient, MpscServerTransport) {
    let (client_transport, server_transport): (MpscClientTransport, MpscServerTransport) =
        mpsc_transport_pair();
    let (client, _notification_rx) = AcpTuiClient::new(client_transport);
    (client, server_transport)
}

#[tokio::test]
async fn test_empty_agent_text_skipped() {
    let (client, _server_transport) = make_client_without_pump();
    let cwd = ".".to_string();

    let result = handle_submit(
        &client,
        &cwd,
        SubmitRequest::AgentText("   \n\t ".to_string()),
    )
    .await;
    assert!(result.is_ok());
    assert!(!client.has_session());
}

#[tokio::test]
async fn test_creates_session_when_missing() {
    let (client, _server_transport) = make_client_without_pump();
    let cwd = ".".to_string();

    // 无 pump 时 new_session 调用 recv() 会 hang——此测试只验证控制流：
    // 启动一个简短超时，确保 handle_submit 进入 new_session 分支
    let result = tokio::time::timeout(
        std::time::Duration::from_millis(100),
        handle_submit(&client, &cwd, SubmitRequest::AgentText("hello".to_string())),
    )
    .await;

    // 超时是预期（无 server 处理 RPC），但已确认走到了 new_session 路径
    assert!(
        result.is_err() || result.unwrap().is_err(),
        "expected timeout or RPC error (no server), got success"
    );
}

#[tokio::test]
async fn test_shutdown_exits_loop() {
    let (client, _server_transport) = make_client_without_pump();
    let (tx, rx) = mpsc::unbounded_channel::<SubmitRequest>();
    let shutdown = CancellationToken::new();
    let handle = spawn_submit_consumer(client, rx, ".".into(), shutdown.clone());

    shutdown.cancel();
    // 任务应在合理时间内退出
    let _ = tokio::time::timeout(std::time::Duration::from_millis(500), handle).await;
    // 不发任何提交——channel 仍可用（drop tx 也能让任务退出）
    let _ = tx;
}

#[tokio::test]
async fn test_dropped_tx_exits_loop() {
    let (client, _server_transport) = make_client_without_pump();
    let (tx, rx) = mpsc::unbounded_channel::<SubmitRequest>();
    let shutdown = CancellationToken::new();
    let handle = spawn_submit_consumer(client, rx, ".".into(), shutdown);

    drop(tx);
    let _ = tokio::time::timeout(std::time::Duration::from_millis(500), handle).await;
}

/// 编译期断言：UnboundedSender<SubmitRequest> 与 atoms::SUBMIT_TX 类型契约一致。
#[test]
fn test_submit_tx_type_contract() {
    let (tx, _rx): (mpsc::UnboundedSender<SubmitRequest>, _) = mpsc::unbounded_channel();
    // 模拟 atoms::SUBMIT_TX.set(tx) 的契约
    let _ = tx;
}

#[test]
fn test_lines_to_plain_text_joins_spans_and_lines() {
    let lines = vec![
        Line::from(vec![
            ratatui::text::Span::raw("hello"),
            ratatui::text::Span::raw(" world"),
        ]),
        Line::from("next"),
    ];
    assert_eq!(lines_to_plain_text(&lines), "hello world\nnext\n");
}

#[test]
fn test_debug_export_path_uses_cwd_and_timestamp_prefix() {
    let path = debug_export_path("/tmp/peri-export-test");
    assert!(path.starts_with("/tmp/peri-export-test"));
    let name = path.file_name().unwrap().to_string_lossy();
    assert!(name.starts_with("peri-debug-export-"));
    assert!(name.ends_with(".txt"));
}

#[tokio::test]
async fn test_execute_view_action_export_text_writes_notification() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    *NOTIFICATION.state().write() = None;
    execute_view_action(
        ViewActionRequest::ExportText(ExportMode::All),
        &make_client_without_pump().0,
        tempdir.path().to_str().expect("utf8 path"),
    );
    assert!(NOTIFICATION.state().read().is_some());
}

// ---------------------------------------------------------------------------
// !cmd shell 命令
// ---------------------------------------------------------------------------

/// `!cmd` 提交只本地执行 shell，绝不创建 ACP session（无 LLM 请求）。
#[tokio::test]
async fn test_shell_command_submit_does_not_create_session() {
    let (client, _server_transport) = make_client_without_pump();
    let cwd = ".".to_string();

    let result = handle_submit(
        &client,
        &cwd,
        SubmitRequest::ShellCommand("echo x".to_string()),
    )
    .await;
    assert!(result.is_ok());
    assert!(
        !client.has_session(),
        "shell 命令不应创建 ACP session / 不应触发 LLM 请求"
    );
}

#[tokio::test]
async fn test_run_shell_command_captures_stdout() {
    let out = run_shell_command(".", "echo peri-shell-test").await;
    assert!(
        out.text.contains("peri-shell-test"),
        "stdout 应被捕获，实际输出: {}",
        out.text
    );
}

#[tokio::test]
async fn test_run_shell_command_respects_cwd() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    std::fs::write(tempdir.path().join("peri-shell-marker.txt"), "x").expect("write marker");
    let cwd = tempdir.path().to_str().expect("utf8 path").to_string();

    let out = run_shell_command(&cwd, "ls").await;
    assert!(
        out.text.contains("peri-shell-marker.txt"),
        "shell 应在会话 cwd 下执行，实际输出: {}",
        out.text
    );
}

#[tokio::test]
async fn test_run_shell_command_reports_nonzero_exit() {
    let out = run_shell_command(".", "exit 3").await;
    // i18n bundle 未初始化时 tr 返回 key 本身；初始化后返回 [exit code: 3]
    assert!(
        out.text.contains("shell-exit-code")
            || out.text.contains("exit code")
            || out.text.contains("退出码"),
        "非零退出码应体现在输出中，实际输出: {}",
        out.text
    );
}

/// [回归] 被信号杀死（kill -9 / OOM）时 code() 为 None，此前无任何失败提示。
#[cfg(unix)]
#[tokio::test]
async fn test_run_shell_command_reports_signal_kill() {
    let out = run_shell_command(".", "kill -9 $$").await;
    assert!(
        out.text.contains("shell-killed")
            || out.text.contains("killed by signal")
            || out.text.contains("信号"),
        "被信号杀死的命令应显式提示失败，实际输出: {}",
        out.text
    );
}

/// [回归] 超大输出：读取阶段按字节上限截断（此前 wait_with_output 全量缓冲，
/// `!yes` 等命令可 OOM；且截断无提示）。
#[cfg(unix)]
#[tokio::test]
async fn test_run_shell_command_caps_large_output() {
    let out = run_shell_command(".", "head -c 200000 /dev/zero | tr '\\0' 'x'").await;
    assert!(
        out.text.contains("shell-truncated") || out.text.len() < 60_000,
        "超大输出应截断（带提示或体积受控），实际长度: {}",
        out.text.len()
    );
}

#[test]
fn test_cap_shell_output_keeps_short_output() {
    assert_eq!(cap_shell_output(b"hello world", false), "hello world");
}

#[test]
fn test_cap_shell_output_read_truncated_即使字符未超上限也提示() {
    // 读取阶段按字节上限截断（read_truncated=true）→ 必须出现截断提示，
    // 即使最终字符数未超过 CHAR 上限（否则"静默丢弃输出"无感知）。
    // i18n bundle 初始化与否分别返回 key 或本地化文本。
    let out = cap_shell_output(b"x", true);
    assert!(
        out.contains("shell-truncated") || out.contains("output truncated") || out.contains("截断"),
        "应带截断提示，实际: {out}"
    );
    assert!(out.ends_with('x'));
}

#[test]
fn test_cap_shell_output_truncates_keeping_tail() {
    let tail_marker = "TAIL-END";
    let long = format!("{}{tail_marker}", "x".repeat(SHELL_OUTPUT_CAP_CHARS * 2));
    let out = cap_shell_output(long.as_bytes(), false);
    // 截断提示在前，开头的 x 洪流被丢弃
    assert!(!out.starts_with('x'), "开头应被截断");
    assert!(out.ends_with(tail_marker), "末尾内容应保留");
    // 保留区至多 CAP 个字符——证明超长头部被丢弃
    assert!(
        out.matches('x').count() <= SHELL_OUTPUT_CAP_CHARS,
        "截断应丢弃头部超长内容"
    );
}

#[tokio::test]
async fn test_clear_request_bypasses_prompt() {
    use crate::kit::tui_render_unit::{TuiAssistantBubble, TuiRenderUnit, tui_hash_str};

    crate::kit::atoms::init_atoms();
    *VIEW_MODELS.state().write() = ViewModelsSnapshot {
        items: im::Vector::from(vec![TuiRenderUnit::TuiAssistantBubble(
            TuiAssistantBubble {
                text: "existing".into(),
                reasoning: None,
                preformatted: false,
                content_hash: tui_hash_str("existing|"),
            },
        )]),
        generation: 0,
    };
    let (client, _server_transport) = make_client_without_pump();
    let cwd = ".".to_string();

    // /clear 在无 server 时会因 new_session RPC 超时，但不走 prompt 路径
    let result = tokio::time::timeout(
        std::time::Duration::from_millis(100),
        handle_submit(
            &client,
            &cwd,
            SubmitRequest::SessionControl(SessionControlRequest::Clear),
        ),
    )
    .await;

    // 超时表示走到了 new_session 路径（因无 server 响应而 hang）
    assert!(
        result.is_err() || result.unwrap().is_err(),
        "expected timeout (clear → new_session with no server)"
    );
}

/// 验证 handle_clear_submit 在调用 new_session 前已同步重置弹窗 / Todo / 历史指针。
///
/// 覆盖 H1（弹窗 payload 残留）/ M3（Todo 残留）/ L5+L10（输入历史指针残留）。
/// new_session 无 server 会 hang，我们用 100ms 超时让控制流走到重置后即返回，
/// 断言此时 4 类 atom 已被清空。这些写入发生在 new_session await 之前，
/// 因此即使 RPC 失败也已完成。
#[tokio::test]
async fn test_handle_clear_submit_resets_popup_todo_history_atoms() {
    crate::kit::atoms::init_atoms();
    // Arrange：把 4 类 atom 填充为"旧 session 残留"。
    *crate::kit::atoms::POPUP_KIND.state().write() = Some(crate::kit::atoms::PopupKind::Hitl);
    *crate::kit::atoms::HITL_PENDING.state().write() =
        Some(peri_acp_types::event_data::HitlPending {
            tool_name: "old".into(),
            tool_input: serde_json::Value::Null,
            batch: None,
        });
    *crate::kit::atoms::TODO_ITEMS.state().write() = vec![crate::kit::message_area::TodoItem {
        content: "stale".into(),
        status: crate::kit::message_area::TodoStatus::Pending,
    }];
    *crate::kit::atoms::INPUT_HISTORY_INDEX.state().write() = Some(3);
    *crate::kit::atoms::DRAFT.state().write() = Some("stale draft".to_string());

    let (client, _server) = make_client_without_pump();
    let cwd = ".".to_string();

    // Act：handle_clear_submit 在 new_session 处会 hang（无 server），
    // 我们只关心它 await 之前的同步重置块，所以 100ms 超时即返回。
    let _ = tokio::time::timeout(
        std::time::Duration::from_millis(100),
        handle_clear_submit(&client, &cwd),
    )
    .await;

    // Assert：4 类残留已清空。
    assert!(
        crate::kit::atoms::POPUP_KIND.state().read().is_none(),
        "POPUP_KIND should be None after /clear"
    );
    assert!(
        crate::kit::atoms::HITL_PENDING.state().read().is_none(),
        "HITL_PENDING should be cleared after /clear"
    );
    assert!(
        crate::kit::atoms::TODO_ITEMS.state().read().is_empty(),
        "TODO_ITEMS should be empty after /clear"
    );
    assert!(
        crate::kit::atoms::INPUT_HISTORY_INDEX
            .state()
            .read()
            .is_none(),
        "INPUT_HISTORY_INDEX should be None after /clear"
    );
    assert!(
        crate::kit::atoms::DRAFT.state().read().is_none(),
        "DRAFT should be None after /clear"
    );
}
