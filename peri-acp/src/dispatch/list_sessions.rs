//! List sessions via [`ThreadStore`], returning ACP [`SessionInfo`] entries.

use agent_client_protocol_schema::v1::{SessionId, SessionInfo};
use anyhow::{Context, Result};
use peri_agent::thread::ThreadStore;

/// Query all sessions from persistent storage, convert to ACP
/// [`SessionInfo`] entries, and optionally filter by `cwd`.
pub async fn list_sessions_as_info(
    thread_store: &dyn ThreadStore,
    cwd_filter: Option<&str>,
) -> Result<Vec<SessionInfo>> {
    let threads = thread_store
        .list_threads()
        .await
        .context("Failed to list sessions")?;
    Ok(threads
        .into_iter()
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
