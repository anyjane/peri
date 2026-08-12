//! 会话任务队列：内存缓存 + `~/.peri/queues/{session_id}.json` 磁盘持久化。
//!
//! 队列以 session_id 为 key（与 `SessionRegistry.sessions` 同生命周期）。
//! 变更即写盘（tmp + rename 原子替换）；损坏文件兜底为空队列。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use super::{AcpServerConfig, SessionRegistry, spawn_prompt_task};
use peri_acp::transport::AcpTransport;
use peri_acp::transport::types::AcpError;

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
            .map_err(std::io::Error::other)?;
        tokio::fs::write(&tmp, bytes).await?;
        tokio::fs::rename(tmp, path).await
    }
}

/// 纯函数 drain 决策：返回需要执行的下一条任务 text（None = 不排空）。
///
/// - `EndTurn` / `end_turn` + ok：running 项执行成功 → 移除；active 非空 → 取第一个标记 running 并返回。
/// - `Cancelled` / 出错：running 项去标记留在 active，不排空（agent 空闲）。
///
/// 不变式：running 项始终保留在 active 中，仅当它自身 turn 完成时移除（与
/// `queue/run` 的"running 条目仍在 active"一致）。前端按此不变式从 active 中
/// 查找 running 项展示"运行中"文本、并逐条展示剩余队列；若 advance 时把下一
/// 条移出 active，第一条完成后 ACTIVE 列表会整体清空（显示 bug）。
///
/// stop_reason 兼容两种约定：进程内 `maybe_advance` 从 PromptResponse JSON 取
/// 真实 wire 值（`#[serde(rename_all = "snake_case")]` → `"end_turn"`）；stdio
/// drain 从 `PromptStopReason` 映射为 `"EndTurn"`（PascalCase）。
pub fn decide_advance(stop_reason: &str, result_ok: bool, q: &mut SessionQueue) -> Option<String> {
    let completed = result_ok && matches!(stop_reason, "EndTurn" | "end_turn");
    // 移除/去标记 running 项
    if let Some(running_id) = q.running.take()
        && completed {
        q.active.retain(|i| i.id != running_id);
    }
    if !completed {
        return None;
    }
    if q.active.is_empty() {
        return None;
    }
    // 取第一个标记 running：条目保留在 active（完成时才移除），保证
    // 前端 ACTIVE 列表逐条递减而非整体清空。
    let next = q.active.first().expect("active checked non-empty");
    let (next_id, text) = (next.id.clone(), next.text.clone());
    q.running = Some(next_id);
    Some(text)
}

/// 进程内 drain：prompt 任务结束后调用。按 `decide_advance` 更新队列并广播
/// `queue/update`；若需要排空则经 `spawn_prompt_task` 启动下一条。
pub async fn maybe_advance(
    cfg: &AcpServerConfig,
    registry: &SessionRegistry,
    transport: &Arc<dyn AcpTransport>,
    session_id: &str,
    result: &Result<serde_json::Value, AcpError>,
) {
    let (stop_reason, ok) = match result {
        Ok(v) => (
            v.get("stopReason").and_then(|s| s.as_str()).unwrap_or("EndTurn").to_string(),
            true,
        ),
        Err(_) => ("error".to_string(), false),
    };
    let next = {
        let store = cfg.queue_store.clone();
        let mut q = store.get(session_id).await;
        let active_before: Vec<String> = q.active.iter().map(|i| i.id.clone()).collect();
        let running_before = q.running.clone();
        let next = decide_advance(&stop_reason, ok, &mut q);
        let active_after: Vec<String> = q.active.iter().map(|i| i.id.clone()).collect();
        tracing::info!(
            session_id,
            %stop_reason,
            ok,
            running_before = ?running_before,
            active_before = ?active_before,
            active_after = ?active_after,
            next = ?next,
            "queue drain: maybe_advance decision"
        );
        // 变更（移除/去标记）仅在有 running 时发生；始终以 update 回写保证一致
        let q2 = store.update(session_id, |cur| { *cur = q.clone(); }).await;
        send_queue_update(transport.as_ref(), session_id, &q2).await;
        next
    };
    if let Some(text) = next {
        let params = serde_json::json!({
            "sessionId": session_id,
            "message": { "content": text },
        });
        // spawn_prompt_task 的 future 类型与当前 drain 调用链形成递归（其内部
        // tokio::spawn 的 Send 检查依赖本函数，本函数又 await 它），直接 await 无法
        // 满足 Send。改用 spawn_blocking + block_on 断开 Send 依赖：block_on 不要求
        // future: Send，只要求闭包（cfg/registry/transport 均为 Send）Send。行为不变：
        // spawn_prompt_task 仅做池提取 + 锁获取后即 tokio::spawn 返回，blocking 线程
        // 立即释放，run_prompt 仍在运行时调度。
        let cfg = cfg.clone();
        let registry = registry.clone();
        let transport = Arc::clone(transport);
        tokio::task::spawn_blocking(move || {
            let handle = tokio::runtime::Handle::current();
            handle.block_on(spawn_prompt_task(&cfg, &registry, transport, params, None));
        });
    }
}

/// 广播 `queue/update` 通知（供 requests.rs 复用）。
pub async fn send_queue_update(
    transport: &dyn AcpTransport,
    session_id: &str,
    q: &SessionQueue,
) {
    let payload = serde_json::json!({
        "sessionId": session_id,
        "active": q.active,
        "suspend": q.suspend,
        "running": q.running,
    });
    let _ = transport.send_notification("queue/update", payload).await;
}

#[cfg(test)]
#[path = "queue_test.rs"]
mod queue_test;
