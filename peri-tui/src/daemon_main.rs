//! `peri-daemon` 二进制入口：多会话 Web 服务端（管理页 + 每会话子 URL）。
//!
//! ```bash
//! peri-daemon --port 8000
//! ```
//! 启动后在 `http://localhost:8000` 打开管理页创建会话；每个会话分配子 URL
//! `http://localhost:8000/sessions/{id}`（无需为每会话绑定独立端口）。

use std::path::PathBuf;

use anyhow::Result;
use clap::Parser;

// jemalloc 无法在 musl 上编译，musl 静态构建使用系统分配器（见 alloc_config.rs）。
#[cfg(all(not(target_os = "windows"), not(target_env = "musl")))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[derive(Parser)]
#[command(name = "peri-daemon", version, about = "Peri Daemon — 多会话 Web 服务端")]
struct Cli {
    /// 监听地址（默认 127.0.0.1，仅本机访问；如需局域网请显式 --host 0.0.0.0）
    #[arg(long, default_value = "127.0.0.1", env = "HOST")]
    host: String,
    /// 监听端口（默认 8000）
    #[arg(long, default_value_t = 8000, env = "PORT")]
    port: u16,
    /// 历史记录存储目录（默认 ~/.peri/daemon）
    #[arg(long)]
    data_dir: Option<PathBuf>,
}

/// 统一创建 tokio runtime（4 workers，4MB stack）——与 `peri` 主入口一致。
fn build_runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .thread_stack_size(4 * 1024 * 1024)
        .enable_all()
        .build()
        .map_err(Into::into)
}

fn main() -> Result<()> {
    // Set jemalloc MALLOC_CONF env vars BEFORE any allocation.
    // Must be the very first line — jemalloc reads these during init.
    peri_tui::alloc_config::init_alloc_conf();

    let cli = Cli::parse();

    // 服务类命令：tracing 输出到控制台 stderr（+ 日志文件）。
    // 幂等初始化，与内部 stdio 上下文/PTY 的 tracing 初始化互不冲突。
    let _telemetry = peri_agent::telemetry::init_tracing_console("peri-daemon");

    let rt = build_runtime()?;
    rt.block_on(peri_tui::daemon::run_daemon(
        &cli.host,
        cli.port,
        cli.data_dir,
    ))
    .map_err(|e| {
        eprintln!("Daemon server error: {e:#}");
        std::process::exit(1);
    })
}
