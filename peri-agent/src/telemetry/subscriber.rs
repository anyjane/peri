//! Tracing subscriber 初始化（带日志轮转 + 可选控制台输出）

use std::io::IsTerminal;
use std::path::Path;
use std::sync::OnceLock;

use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::{fmt, prelude::*, EnvFilter, Registry};

/// TracingGuard 在 Drop 时保证日志被 flush。
///
/// 当前版本 `tracing` 0.1.x 的 `set_global_default` 不返回 guard，
/// 因此 TracingGuard 作为生命周期标记存在，真正的 flush 由
/// `RollingFileAppender` 的 Drop（程序退出时 OS 回收文件句柄）保证。
pub struct TracingGuard;

impl Drop for TracingGuard {
    fn drop(&mut self) {
        // tracing 0.1.x global subscriber 无法被替换/清理；
        // RollingFileAppender 在程序退出时由 OS 关闭文件句柄，
        // 阻塞式同步写入确保日志不丢失。
    }
}

/// global subscriber 只能安装一次（`set_global_default` 二次调用会 Err）。
///
/// TUI/stdio/web 多路径可能先后初始化（如 `peri web --client` 先装控制台
/// 订阅者，`init_stdio_context` 内部再调 `init_tracing`），用 `OnceLock`
/// 保证幂等：只有第一次调用真正安装，后续调用静默跳过。
static INITIALIZED: OnceLock<()> = OnceLock::new();

/// 初始化 tracing，输出到日志文件（TUI 模式下避免干扰界面）。
///
/// 日志使用 `tracing-appender` 按天轮转，保留最近 5 个轮转文件。
/// 幂等：重复调用（如 stdio 上下文在 web 启动内再次初始化）为 no-op。
pub fn init_tracing(service_name: &str) -> TracingGuard {
    init_guard(service_name, false);
    TracingGuard
}

/// 初始化 tracing，输出到日志文件 + 控制台 stderr（服务类命令：`peri web`）。
///
/// 控制台层仅在 stderr 是终端时启用 ANSI 颜色；日志文件行为与
/// [`init_tracing`] 一致。与 [`init_tracing`] 共享同一幂等保护。
pub fn init_tracing_console(service_name: &str) -> TracingGuard {
    init_guard(service_name, true);
    TracingGuard
}

fn init_guard(service_name: &str, console: bool) {
    // `get_or_init` 保证 install 至多执行一次；先查 `get()` 仅为记录跳过日志。
    if INITIALIZED.get().is_none() {
        let _ = INITIALIZED.get_or_init(|| install(service_name, console));
    } else {
        tracing::debug!(
            service_name,
            console,
            "tracing already initialized; skip (first call wins)"
        );
    }
}

fn install(service_name: &str, console: bool) {
    let is_json = std::env::var("RUST_LOG_FORMAT").as_deref() == Ok("json");
    let log_file = std::env::var("RUST_LOG_FILE").ok();

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new("info,peri_middlewares::mcp=warn,peri_middlewares::plugin=warn,rmcp=warn")
    });

    let (log_dir, file_prefix) = match &log_file {
        Some(path) => {
            let p = Path::new(path);
            let dir = p
                .parent()
                .map(|d| d.to_path_buf())
                .unwrap_or_else(|| Path::new(".").to_path_buf());
            let file_name = p
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "agent-tui".to_string());
            (dir, file_name)
        }
        None => (std::env::temp_dir(), service_name.to_string()),
    };

    let file_appender = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix(file_prefix)
        .max_log_files(5)
        .build(&log_dir)
        .expect("cannot create rolling file appender");

    // 控制台层 writer：`console=false` 时写 sink（丢弃），使层类型统一、避免
    // 条件分支产生不同类型 subscriber。终端时带颜色。
    let stderr_writer = move || -> Box<dyn std::io::Write + Send + Sync> {
        if console {
            Box::new(std::io::stderr())
        } else {
            Box::new(std::io::sink())
        }
    };

    if is_json {
        let subscriber = Registry::default()
            .with(filter)
            .with(fmt::layer().json().with_writer(file_appender))
            .with(
                fmt::layer()
                    .with_writer(stderr_writer)
                    .with_ansi(std::io::stderr().is_terminal()),
            );
        tracing::subscriber::set_global_default(subscriber)
            .expect("Unable to set global subscriber");
    } else {
        let subscriber = Registry::default()
            .with(filter)
            .with(fmt::layer().with_writer(file_appender).with_ansi(false))
            .with(
                fmt::layer()
                    .with_writer(stderr_writer)
                    .with_ansi(std::io::stderr().is_terminal()),
            );
        tracing::subscriber::set_global_default(subscriber)
            .expect("Unable to set global subscriber");
    }
}
