//! dispatch/list_sessions 单元测试：cwd 过滤 + `_meta` 扩展（createdAt/messageCount）。

use peri_agent::messages::BaseMessage;
use peri_agent::thread::{FilesystemThreadStore, ThreadMeta, ThreadStore};

use super::list_sessions_as_info;

#[tokio::test]
async fn test_list_sessions_携带_meta_created_at与_message_count() {
    let dir = tempfile::TempDir::new().unwrap();
    let store = FilesystemThreadStore::new(dir.path().join("threads"));

    // 空列表：无会话
    let entries = list_sessions_as_info(&store, None).await.unwrap();
    assert!(entries.is_empty(), "无会话时应返回空列表");

    // 创建会话 + 追加 1 条消息（message_count 递增）
    let tid = store
        .create_thread(ThreadMeta::new("/proj-a"))
        .await
        .unwrap();
    store
        .append_messages(&tid, &[BaseMessage::human("hi")])
        .await
        .unwrap();

    let entries = list_sessions_as_info(&store, None).await.unwrap();
    assert_eq!(entries.len(), 1);

    let e = &entries[0];
    let meta = e.meta.as_ref().expect("SessionInfo 应携带 _meta");
    let peri = meta.get("peri").expect("_meta 应含 peri 命名空间");
    assert!(
        peri.get("createdAt").map(|v| v.is_string()).unwrap_or(false),
        "_meta.peri.createdAt 应为字符串，实际: {meta:?}"
    );
    assert_eq!(
        peri.get("messageCount"),
        Some(&serde_json::json!(1)),
        "_meta.peri.messageCount 应为 1（追加 1 条消息）"
    );
}

#[tokio::test]
async fn test_list_sessions_cwd过滤() {
    let dir = tempfile::TempDir::new().unwrap();
    let store = FilesystemThreadStore::new(dir.path().join("threads"));
    let a = store
        .create_thread(ThreadMeta::new("/proj-a"))
        .await
        .unwrap();
    let _b = store
        .create_thread(ThreadMeta::new("/proj-b"))
        .await
        .unwrap();

    // 无过滤：两个都在
    let all = list_sessions_as_info(&store, None).await.unwrap();
    assert_eq!(all.len(), 2);

    // 按 cwd 过滤
    let filtered = list_sessions_as_info(&store, Some("/proj-a"))
        .await
        .unwrap();
    assert_eq!(filtered.len(), 1, "cwd 过滤应只剩 /proj-a 的会话");
    assert_eq!(
        filtered[0].session_id.0.as_ref(),
        a.as_str(),
        "过滤结果应为 /proj-a 的会话"
    );
}
