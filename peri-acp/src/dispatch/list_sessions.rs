//! List sessions via [`ThreadStore`], returning ACP [`SessionInfo`] entries.

use agent_client_protocol_schema::v1::{SessionId, SessionInfo};
use anyhow::{Context, Result};
use peri_agent::thread::ThreadStore;

/// Query all sessions from persistent storage, convert to ACP
/// [`SessionInfo`] entries, and optionally filter by `cwd`.
///
/// `include_hidden`: 是否包含用户隐藏的会话（`hidden=1`）。子 agent 会话
/// （带 `parent_thread_id`）始终排除——它们不属于用户的会话列表。
pub async fn list_sessions_as_info(
    thread_store: &dyn ThreadStore,
    cwd_filter: Option<&str>,
    include_hidden: bool,
) -> Result<Vec<SessionInfo>> {
    let threads = if include_hidden {
        thread_store
            .list_threads_including_hidden()
            .await
            .context("Failed to list sessions (incl. hidden)")?
    } else {
        thread_store
            .list_threads()
            .await
            .context("Failed to list sessions")?
    };
    Ok(threads
        .into_iter()
        // 子 agent 会话不属于用户列表；include_hidden 仅展示“用户主动隐藏”的会话
        .filter(|t| t.parent_thread_id.is_none())
        .filter(|t| {
            if let Some(cwd) = cwd_filter {
                t.cwd == cwd
            } else {
                true
            }
        })
        .map(|t| {
            // 经 ACP 保留 `_meta` 扩展槽透出 peri 命名空间元数据（WebUI 按 cwd
            // 分组/展示需要）。字段仅作展示，非 ACP 标准字段。
            let mut peri_meta = serde_json::Map::new();
            peri_meta.insert(
                "createdAt".to_string(),
                serde_json::Value::String(t.created_at.to_rfc3339()),
            );
            peri_meta.insert(
                "messageCount".to_string(),
                serde_json::Value::Number((t.message_count as u64).into()),
            );
            peri_meta.insert(
                "hidden".to_string(),
                serde_json::Value::Bool(t.hidden),
            );
            let mut meta = serde_json::Map::new();
            meta.insert("peri".to_string(), serde_json::Value::Object(peri_meta));
            SessionInfo::new(
                SessionId::new(t.id.as_str()),
                std::path::PathBuf::from(&t.cwd),
            )
            .title(t.title)
            .updated_at(t.updated_at.to_rfc3339())
            .meta(meta)
        })
        .collect())
}
