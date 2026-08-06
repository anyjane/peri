//! dispatch/list_sessions 单元测试：cwd 过滤 + `_meta` 扩展（createdAt/messageCount/hidden）+ include_hidden。

use peri_agent::messages::BaseMessage;
use peri_agent::thread::{FilesystemThreadStore, ThreadId, ThreadMeta, ThreadStore};

use super::list_sessions_as_info;

#[tokio::test]
async fn test_list_sessions_携带_meta_created_at与_message_count() {
    let dir = tempfile::TempDir::new().unwrap();
    let store = FilesystemThreadStore::new(dir.path().join("threads"));

    // 空列表：无会话
    let entries = list_sessions_as_info(&store, None, false).await.unwrap();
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

    let entries = list_sessions_as_info(&store, None, false).await.unwrap();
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
    assert_eq!(
        peri.get("hidden"),
        Some(&serde_json::json!(false)),
        "_meta.peri.hidden 默认为 false"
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
    let all = list_sessions_as_info(&store, None, false).await.unwrap();
    assert_eq!(all.len(), 2);

    // 按 cwd 过滤
    let filtered = list_sessions_as_info(&store, Some("/proj-a"), false)
        .await
        .unwrap();
    assert_eq!(filtered.len(), 1, "cwd 过滤应只剩 /proj-a 的会话");
    assert_eq!(
        filtered[0].session_id.0.as_ref(),
        a.as_str(),
        "过滤结果应为 /proj-a 的会话"
    );
}

#[tokio::test]
async fn test_list_sessions_include_hidden_排除子agent() {
    let dir = tempfile::TempDir::new().unwrap();
    let store = FilesystemThreadStore::new(dir.path().join("threads"));

    // 用户会话（无 parent）
    let user = store
        .create_thread(ThreadMeta::new("/proj-a"))
        .await
        .unwrap();
    // 用户主动隐藏的会话（无 parent，hidden=1）
    let hidden_user = {
        let mut meta = ThreadMeta::new("/proj-a");
        meta.hidden = true;
        store.create_thread(meta).await.unwrap()
    };
    // 子 agent 会话（有 parent，hidden=1）——始终不应出现在列表中
    let sub_agent = {
        let mut meta = ThreadMeta::new("/proj-a");
        meta.hidden = true;
        meta.parent_thread_id = Some(ThreadId::from(user.clone()));
        store.create_thread(meta).await.unwrap()
    };

    // 默认（include_hidden=false）：只含用户会话，隐藏/子 agent 都不在
    let normal = list_sessions_as_info(&store, None, false).await.unwrap();
    let normal_ids: Vec<_> = normal.iter().map(|e| e.session_id.0.as_ref()).collect();
    assert!(normal_ids.contains(&user.as_str()));
    assert!(!normal_ids.contains(&hidden_user.as_str()));
    assert!(!normal_ids.contains(&sub_agent.as_str()));

    // include_hidden=true：含用户隐藏的会话，但排除子 agent 会话
    let hidden = list_sessions_as_info(&store, None, true).await.unwrap();
    let hidden_ids: Vec<_> = hidden.iter().map(|e| e.session_id.0.as_ref()).collect();
    assert!(hidden_ids.contains(&user.as_str()), "非隐藏会话始终在列表中");
    assert!(
        hidden_ids.contains(&hidden_user.as_str()),
        "用户隐藏的会话应在 include_hidden 列表中"
    );
    assert!(
        !hidden_ids.contains(&sub_agent.as_str()),
        "子 agent 会话（带 parent_thread_id）永远不应出现在列表中"
    );
    // 隐藏会话带 hidden 标记
    let he = hidden
        .iter()
        .find(|e| e.session_id.0.as_ref() == hidden_user.as_str())
        .expect("隐藏会话存在");
    let peri = he.meta.as_ref().unwrap().get("peri").unwrap();
    assert_eq!(peri.get("hidden"), Some(&serde_json::json!(true)));
}

#[tokio::test]
async fn test_set_thread_hidden_持久化() {
    let dir = tempfile::TempDir::new().unwrap();
    let store = FilesystemThreadStore::new(dir.path().join("threads"));
    let tid = store
        .create_thread(ThreadMeta::new("/proj-a"))
        .await
        .unwrap();

    // 隐藏后：默认列表消失，include_hidden 可见
    store.set_thread_hidden(&tid, true).await.unwrap();
    let normal = list_sessions_as_info(&store, None, false).await.unwrap();
    assert!(normal.is_empty(), "隐藏后默认列表应为空");

    // 显示后：回到默认列表
    store.set_thread_hidden(&tid, false).await.unwrap();
    let normal = list_sessions_as_info(&store, None, false).await.unwrap();
    assert_eq!(normal.len(), 1, "显示后会话应回到默认列表");
}
