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

/// 控制台输出开关。任何路径调用 [`init_tracing_console`] 都会置 true；
/// 控制台层运行时按此开关决定是否写 stderr。subscriber 只安装一次，但层
/// 的过滤是动态的——即使先安装了仅文件输出的订阅者，后续再请求控制台也能
/// 生效，避免「先调 file-only init 再调 console init 时控制台被静默禁用」。
static CONSOLE_ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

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
    if console {
        CONSOLE_ENABLED.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    // 控制台开关在 install 之外更新：即便 subscriber 已安装（首次为 file-only），
    // 后续 console 请求也能即时开启 stderr 输出（层过滤器运行时读取开关）。
    let _ = INITIALIZED.get_or_init(|| install(service_name));
}

fn install(service_name: &str) {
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

    // 控制台层 writer：运行时按 `CONSOLE_ENABLED` 开关决定写 stderr 还是丢弃。
    // 层无条件安装（类型统一、避免条件分支），但 writer 是共享原子——首次安装
    // 之后到达的 console 请求也能即时开启 stderr 输出，避免「先 file-only 后
    // console 时控制台被静默禁用」。
    let stderr_writer = move || -> Box<dyn std::io::Write + Send + Sync> {
        if CONSOLE_ENABLED.load(std::sync::atomic::Ordering::SeqCst) {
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
