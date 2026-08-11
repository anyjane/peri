//! 会话任务队列：内存缓存 + `~/.peri/queues/{session_id}.json` 磁盘持久化。
//!
//! 队列以 session_id 为 key（与 `SessionRegistry.sessions` 同生命周期）。
//! 变更即写盘（tmp + rename 原子替换）；损坏文件兜底为空队列。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

/// 队列条目（任务描述）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QueueItem {
    pub id: String,
    pub text: String,
    pub created_at: u64,
}

impl QueueItem {
    /// 生成新条目（uuid v7 作 id）。
    pub fn new(text: &str) -> Self {
        Self {
            id: uuid::Uuid::now_v7().to_string(),
            text: text.to_string(),
            created_at: chrono::Utc::now().timestamp_millis() as u64,
        }
    }
}

/// 每会话队列：active 按序执行，suspend 挂起；running 为当前执行条目 id（取自 active，成功才移除）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionQueue {
    pub active: Vec<QueueItem>,
    pub suspend: Vec<QueueItem>,
    pub running: Option<String>,
}

/// 队列的 JSON 快照（ACP 响应/通知载荷）。
pub fn snapshot_json(q: &SessionQueue) -> serde_json::Value {
    serde_json::json!({ "active": q.active, "suspend": q.suspend, "running": q.running })
}

/// 队列持久化目录：`~/.peri/queues`（与 `config_path()` 同级目录派生，无新依赖）。
pub fn queue_dir() -> PathBuf {
    let settings = crate::config::config_path();
    settings
        .parent()
        .map(|p| p.join("queues"))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 每会话队列存储：内存缓存 + 磁盘 JSON（变更即写盘）。
#[derive(Clone)]
pub struct SessionQueueStore {
    dir: PathBuf,
    cache: Arc<Mutex<HashMap<String, SessionQueue>>>,
}

impl SessionQueueStore {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir, cache: Arc::new(Mutex::new(HashMap::new())) }
    }

    fn file_for(&self, session_id: &str) -> PathBuf {
        self.dir.join(format!("{session_id}.json"))
    }

    /// 取队列快照（内存 miss → 读盘，损坏/缺失 → 空队列）。不写回缓存（只读路径）。
    pub async fn get(&self, session_id: &str) -> SessionQueue {
        let cache = self.cache.lock().await;
        if let Some(q) = cache.get(session_id) {
            return q.clone();
        }
        drop(cache);
        match tokio::fs::read_to_string(self.file_for(session_id)).await {
            Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
            Err(_) => SessionQueue::default(),
        }
    }

    /// 变更队列：加锁 → 应用 `f` → 写盘 → 返回快照。
    pub async fn update(
        &self,
        session_id: &str,
        f: impl FnOnce(&mut SessionQueue),
    ) -> SessionQueue {
        let mut cache = self.cache.lock().await;
        // 冷路径（缓存 miss）从磁盘加载，避免以 default 覆盖已持久化数据；
        // 磁盘是会话队列的 source of truth，懒加载 + 变更即写盘。
        let mut q = if let Some(q) = cache.get(session_id) {
            q.clone()
        } else {
            match tokio::fs::read_to_string(self.file_for(session_id)).await {
                Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
                Err(_) => SessionQueue::default(),
            }
        };
        f(&mut q);
        if let Err(e) = self.persist(session_id, &q).await {
            tracing::warn!(error = %e, session_id, "Failed to persist queue");
        }
        let snapshot = q.clone();
        cache.insert(session_id.to_string(), q);
        snapshot
    }

    /// 删除会话队列（内存 + 磁盘）。
    pub async fn delete(&self, session_id: &str) {
        self.cache.lock().await.remove(session_id);
        let _ = tokio::fs::remove_file(self.file_for(session_id)).await;
    }

    async fn persist(&self, session_id: &str, q: &SessionQueue) -> std::io::Result<()> {
        tokio::fs::create_dir_all(&self.dir).await?;
        let path = self.file_for(session_id);
        let tmp = path.with_extension("json.tmp");
        let bytes = serde_json::to_vec_pretty(q)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        tokio::fs::write(&tmp, bytes).await?;
        tokio::fs::rename(tmp, path).await
    }
}

#[cfg(test)]
#[path = "queue_test.rs"]
mod queue_test;
