use super::{QueueItem, SessionQueue, SessionQueueStore, queue_dir};

fn tmp_dir() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("peri-queue-test-{}", std::process::id()))
}

#[tokio::test]
async fn get_missing_session_returns_empty() {
    let store = SessionQueueStore::new(tmp_dir().join("empty"));
    let q = store.get("sess-1").await;
    assert!(q.active.is_empty() && q.suspend.is_empty() && q.running.is_none());
}

#[tokio::test]
async fn update_persists_to_disk_round_trip() {
    let dir = tmp_dir().join("roundtrip");
    let store = SessionQueueStore::new(dir.clone());
    store.update("s1", |q| {
        q.active.push(QueueItem { id: "i1".into(), text: "task A".into(), created_at: 1 });
    }).await;
    // 新 store（同目录）重新加载 → 磁盘往返一致
    let store2 = SessionQueueStore::new(dir.clone());
    let q = store2.get("s1").await;
    assert_eq!(q.active.len(), 1);
    assert_eq!(q.active[0].text, "task A");
}

#[tokio::test]
async fn corrupt_file_falls_back_to_empty() {
    let dir = tmp_dir().join("corrupt");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("s2.json"), b"{not json").unwrap();
    let store = SessionQueueStore::new(dir);
    let q = store.get("s2").await;
    assert!(q.active.is_empty() && q.suspend.is_empty());
}

#[tokio::test]
async fn delete_removes_file_and_memory() {
    let dir = tmp_dir().join("delete");
    let store = SessionQueueStore::new(dir.clone());
    store.update("s3", |q| q.active.push(QueueItem::new("x"))).await;
    store.delete("s3").await;
    assert!(!dir.join("s3.json").exists());
    let q = store.get("s3").await;
    assert!(q.active.is_empty());
}

#[tokio::test]
async fn cold_update_preserves_existing_disk_data() {
    let dir = tmp_dir().join("cold-update");
    // 预热：写一条到磁盘（同目录旧 store 或直接写文件均可）
    let store1 = SessionQueueStore::new(dir.clone());
    store1.update("s9", |q| {
        q.active.push(QueueItem { id: "keep".into(), text: "existing".into(), created_at: 1 });
    }).await;
    // 全新 store（冷缓存）再 update → 已存在条目必须保留
    let store2 = SessionQueueStore::new(dir.clone());
    store2.update("s9", |q| {
        q.suspend.push(QueueItem::new("new"));
    }).await;
    let q = store2.get("s9").await;
    assert!(q.active.iter().any(|i| i.text == "existing"), "cold update must not drop persisted items");
    assert!(q.suspend.iter().any(|i| i.text == "new"));
}

#[test]
fn queue_dir_is_under_home_dot_peri() {
    let d = queue_dir();
    assert!(d.ends_with(".peri/queues"));
}
