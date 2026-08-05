//! session/list_workspaces dispatch — 列出所有历史会话的工作区文件夹。
//!
//! 从 `ThreadStore` 取全部会话，按 `cwd` 去重统计会话数（按 updated_at 降序，
//! `list_threads` 已排序），供 WebUI 工作区切换/分类使用。

use std::collections::BTreeMap;

use peri_agent::thread::ThreadStore;

/// `session/list_workspaces`：返回 `{workspaces: [{cwd, session_count}]}`。
pub async fn list_workspaces(thread_store: &dyn ThreadStore) -> Result<serde_json::Value, String> {
    let threads = thread_store
        .list_threads()
        .await
        .map_err(|e| format!("Failed to list threads: {e}"))?;

    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for t in threads {
        *counts.entry(t.cwd).or_default() += 1;
    }

    let workspaces: Vec<serde_json::Value> = counts
        .into_iter()
        .map(|(cwd, session_count)| {
            serde_json::json!({ "cwd": cwd, "session_count": session_count })
        })
        .collect();

    Ok(serde_json::json!({ "workspaces": workspaces }))
}

#[cfg(test)]
mod tests {
    use peri_agent::thread::{FilesystemThreadStore, ThreadMeta};

    use super::*;

    #[tokio::test]
    async fn test_list_workspaces_按cwd去重统计() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = FilesystemThreadStore::new(dir.path().join("threads"));

        // 两个 cwd，共 3 个会话
        store
            .create_thread(ThreadMeta::new("/proj-a"))
            .await
            .unwrap();
        store
            .create_thread(ThreadMeta::new("/proj-a"))
            .await
            .unwrap();
        store
            .create_thread(ThreadMeta::new("/proj-b"))
            .await
            .unwrap();

        let value = list_workspaces(&store).await.unwrap();
        let workspaces = value["workspaces"].as_array().unwrap();
        assert_eq!(workspaces.len(), 2);

        let a = workspaces
            .iter()
            .find(|w| w["cwd"] == "/proj-a")
            .unwrap();
        assert_eq!(a["session_count"], 2);
        let b = workspaces
            .iter()
            .find(|w| w["cwd"] == "/proj-b")
            .unwrap();
        assert_eq!(b["session_count"], 1);
    }

    #[tokio::test]
    async fn test_list_workspaces_空仓库返回空() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = FilesystemThreadStore::new(dir.path().join("threads"));
        let value = list_workspaces(&store).await.unwrap();
        assert_eq!(value["workspaces"].as_array().unwrap().len(), 0);
    }
}
