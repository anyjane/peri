//! ACP method dispatch — shared business logic.
//!
//! Provides pure functions that implement ACP session lifecycle
//! operations. Both TUI (MpscTransport) and stdio transports call these
//! functions, keeping only JSON-RPC framing and session-state management
//! in their respective transport layers.

use std::path::{Path, PathBuf};

pub mod commands;
pub mod config_update;
pub mod download_file;
pub mod execute_command;
pub mod init;
pub mod list_dirs;
pub mod list_files;
pub mod list_sessions;
pub mod list_workspaces;
pub mod prompt;
pub mod read_file;
pub mod rewind;
pub mod rewind_candidates;
pub mod session_fork;
pub mod session_load;
pub mod session_replay;

pub use commands::build_available_commands;
pub use init::build_initialize_response;
pub use list_dirs::list_dirs;
pub use list_files::list_files;
pub use list_sessions::list_sessions_as_info;
pub use list_workspaces::list_workspaces;
pub use prompt::{extract_prompt_params, handle_prompt};

/// 解析浏览类方法的 `cwd`/`path` 为规范化路径（`list_dirs` / `list_files` 共用，
/// 消除此前两份语义各异的路径解析实现）。
///
/// `path` 省略 = `cwd` 自身；相对路径相对 `cwd` 解析；绝对路径直接使用。
/// 只保证路径存在，不做工作区包含限制——base 由客户端自选（本地全盘可浏览，
/// 与 `workspace/open` 的切换语义一致）。
pub(crate) fn resolve_base(cwd: &str, path: Option<&str>) -> Result<PathBuf, String> {
    let base = match path {
        Some(p) => Path::new(cwd).join(p),
        None => Path::new(cwd).to_path_buf(),
    };
    base.canonicalize()
        .map_err(|e| format!("cannot access {}: {e}", path.unwrap_or(".")))
}

/// 从 JSON params 取字符串参数（缺失/非字符串时用默认值）。
/// stdio 与 server 双端共用，避免同一方法两种参数解析口径漂移。
pub fn param_str<'a>(params: &'a serde_json::Value, key: &'a str, default: &'a str) -> &'a str {
    params.get(key).and_then(|v| v.as_str()).unwrap_or(default)
}

/// 从 JSON params 取可选 u64 参数。
pub fn param_u64(params: &serde_json::Value, key: &str) -> Option<u64> {
    params.get(key).and_then(|v| v.as_u64())
}
pub use read_file::read_file;
pub use download_file::download_file;
pub use rewind::{rewind_execute, rewind_preview};
pub use rewind_candidates::rewind_candidates;
pub use session_fork::fork_session;
pub use session_load::load_session_messages;
pub use session_replay::{replay_session_history, ReplayError, ReplaySender};

#[cfg(test)]
mod commands_test;
#[cfg(test)]
mod list_sessions_test;
