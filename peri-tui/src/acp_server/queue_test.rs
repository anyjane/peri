use super::{QueueItem, SessionQueue, SessionQueueStore, decide_advance, queue_dir};

fn q_with_running() -> SessionQueue {
    SessionQueue {
        active: vec![
            QueueItem { id: "r1".into(), text: "running".into(), created_at: 1 },
            QueueItem { id: "a1".into(), text: "next".into(), created_at: 2 },
        ],
        running: Some("r1".into()),
        ..SessionQueue::default()
    }
}

#[test]
fn decide_advance_normal_completion_takes_next() {
    let mut q = q_with_running();
    let next = decide_advance("EndTurn", true, &mut q);
    assert_eq!(next.as_deref(), Some("next"));
    // running 项被移除，下一个被标记 running
    assert!(!q.active.iter().any(|i| i.id == "r1"));
    assert_eq!(q.running.as_deref(), Some("a1"));
}

#[test]
fn decide_advance_cancelled_keeps_running_item_no_advance() {
    let mut q = q_with_running();
    let next = decide_advance("Cancelled", false, &mut q);
    assert_eq!(next, None);
    assert_eq!(q.running, None);                     // 去标记
    assert!(q.active.iter().any(|i| i.id == "r1"));  // 保留在 active
}

#[test]
fn decide_advance_error_keeps_running_item_no_advance() {
    let mut q = q_with_running();
    let next = decide_advance("EndTurn", false, &mut q);
    assert_eq!(next, None);
    assert_eq!(q.running, None);
    assert!(q.active.iter().any(|i| i.id == "r1"));
}

#[test]
fn decide_advance_empty_active_no_advance() {
    let mut q = SessionQueue {
        running: Some("r1".into()),
        ..SessionQueue::default()
    };
    let next = decide_advance("EndTurn", true, &mut q);
    assert_eq!(next, None);
}

#[test]
fn decide_advance_no_running_marker_starts_first_on_end_turn() {
    // 无 running 标记（普通聊天轮完成）→ EndTurn 成功时自动取第一个启动
    let mut q = SessionQueue {
        active: vec![
            QueueItem { id: "a1".into(), text: "first".into(), created_at: 1 },
            QueueItem { id: "a2".into(), text: "second".into(), created_at: 2 },
        ],
        ..SessionQueue::default()
    };
    let next = decide_advance("EndTurn", true, &mut q);
    assert_eq!(next.as_deref(), Some("first"));
    assert_eq!(q.running.as_deref(), Some("a1"));
    // 不变式：running 项保留在 active（完成时才移除），ACTIVE 列表逐条递减
    assert_eq!(q.active.len(), 2);
    assert!(q.active.iter().any(|i| i.id == "a1"), "running 项应保留在 active");
}

#[test]
fn decide_advance_keeps_next_item_in_active() {
    // 回归：第一条完成后，下一条标记 running 但必须保留在 active，
    // 否则前端 ACTIVE 列表在第一条完成时整体清空（"同时消失" bug）。
    let mut q = SessionQueue {
        active: vec![
            QueueItem { id: "a1".into(), text: "first".into(), created_at: 1 },
            QueueItem { id: "a2".into(), text: "second".into(), created_at: 2 },
            QueueItem { id: "a3".into(), text: "third".into(), created_at: 3 },
        ],
        running: Some("a1".into()),
        ..SessionQueue::default()
    };
    let next = decide_advance("EndTurn", true, &mut q);
    assert_eq!(next.as_deref(), Some("second"));
    assert_eq!(q.running.as_deref(), Some("a2"));
    assert!(!q.active.iter().any(|i| i.id == "a1"), "已完成的 a1 应移除");
    assert_eq!(q.active.len(), 2, "a2 标记 running 后应仍在 active，a3 紧随其后");
    assert!(q.active.iter().any(|i| i.id == "a2"));
    assert!(q.active.iter().any(|i| i.id == "a3"));

    // 第二条完成：仅移除 a2，a3 仍在 active
    let next = decide_advance("EndTurn", true, &mut q);
    assert_eq!(next.as_deref(), Some("third"));
    assert_eq!(q.running.as_deref(), Some("a3"));
    assert_eq!(q.active.len(), 1);
    assert!(q.active.iter().any(|i| i.id == "a3"));

    // 第三条完成：清空
    let next = decide_advance("EndTurn", true, &mut q);
    assert_eq!(next, None);
    assert!(q.running.is_none());
    assert!(q.active.is_empty());
}

#[test]
fn decide_advance_end_turn_lowercase_wire_value_removes() {
    // 真实 wire 值：schema StopReason 为 snake_case（"end_turn"），
    // 之前只认 "EndTurn" 导致所有正常完成的任务都不移除。
    let mut q = q_with_running();
    let next = decide_advance("end_turn", true, &mut q);
    assert_eq!(next.as_deref(), Some("next"), "end_turn 完成后应排空到下一个任务");
    assert_eq!(q.running.as_deref(), Some("a1"));
    assert!(q.active.iter().all(|i| i.id != "r1"), "end_turn 成功后应移除已完成项 r1");
}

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
