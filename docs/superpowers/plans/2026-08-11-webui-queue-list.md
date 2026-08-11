# Web 客户端任务队列管理（Queue-List）Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 为 Web 客户端（`peri web --client`）实现服务端持久化的每会话任务队列（active/suspend 两状态、条目拖拽、自动排空、断线保活），替换现有内存 `inputQueue`。

**Architecture:** 队列数据与服务端运行同在 `peri-tui` crate：新增 `SessionQueueStore`（内存缓存 + `~/.peri/queues/{session_id}.json` 磁盘持久化）挂到 `AcpServerConfig`；新增 6 个 ACP 方法（`queue/get|add|move|remove|clear|run`）双端注册；turn 正常完成（`EndTurn`）后由服务端在 prompt 任务末尾自动取 active 下一个执行（drain），取消/出错保留队列且不排空；前端右栏下部新增队列面板（运行中/ACTIVE/SUSPEND），提交时 `prompting` 分流到 suspend，Ctrl+C 只停当前任务。

**Tech Stack:** Rust（tokio / serde_json / uuid v7）、原生 JS SPA（HTML5 Drag & Drop）、`~/.peri/queues/` JSON 持久化。

## Global Constraints

- 不改 `peri-agent` / `peri-acp` / `peri-middlewares` 运行时；只动 `peri-tui` crate。
- 前端不引新依赖（拖拽用 HTML5 原生 DnD）。
- 方法双端注册纪律：进程内 `acp_server/requests.rs` 与 stdio `acp_stdio/` 都要有。
- 断线取消在途 prompt 语义沿用 decouple spec（`cancel_all_inflight`），不改。
- 每任务末必须 `cargo test -p peri-tui --lib` 全绿；最终 `cargo clippy --workspace --all-targets -- -D warnings` 通过。
- 队列 key = session_id（与 `sessions` map 同生命周期）；`session/delete` 同步清理队列文件。

---

### Task 1: `SessionQueueStore` 数据模型与磁盘持久化

**Files:**
- Create: `peri-tui/src/acp_server/queue.rs`
- Test: `peri-tui/src/acp_server/queue_test.rs`
- Modify: `peri-tui/src/acp_server/mod.rs`（`mod queue;` 声明 + `pub(crate) use`）

**Interfaces:**
- Produces: `SessionQueue`, `QueueItem`, `SessionQueueStore`（`new(dir)` / `get(session_id)` / `update(session_id, f)` / `delete(session_id)` / `snapshot_json(&SessionQueue) -> serde_json::Value` / `queue_dir() -> PathBuf`）—— 后续所有任务消费这些签名。

- [ ] **Step 1: 写失败测试** `queue_test.rs`

```rust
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

#[test]
fn queue_dir_is_under_home_dot_peri() {
    let d = queue_dir();
    assert!(d.ends_with(".peri/queues"));
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p peri-tui --lib queue_test`
Expected: FAIL（模块不存在编译错误）

- [ ] **Step 3: 实现 `queue.rs`**

```rust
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
        let mut q = cache.remove(session_id).unwrap_or_default();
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
mod tests;
```

- [ ] **Step 4: 在 `mod.rs` 声明模块**

`peri-tui/src/acp_server/mod.rs` 顶部（`mod notify;` 旁）加：

```rust
mod queue;
pub(crate) use queue::{QueueItem, SessionQueue, SessionQueueStore, snapshot_json};
```

- [ ] **Step 5: 运行确认通过**

Run: `cargo test -p peri-tui --lib queue_test`
Expected: PASS（5 个测试全绿）

- [ ] **Step 6: Commit**

```bash
git add peri-tui/src/acp_server/queue.rs peri-tui/src/acp_server/queue_test.rs peri-tui/src/acp_server/mod.rs
git commit -m "feat(acp): SessionQueueStore 数据模型与磁盘持久化"
```

---

### Task 2: `queue_store` 挂入 `AcpServerConfig` 与装配

**Files:**
- Modify: `peri-tui/src/acp_server/mod.rs:69-98`（`AcpServerConfig` 加字段）
- Modify: `peri-tui/src/acp_stdio/mod.rs:27-48`（`build_web_acp_config` 构造）
- Modify: `peri-tui/src/launch.rs`（TUI 装配，`AcpServerConfig` 构造处）
- Modify: `peri-tui/src/web/mod.rs`、`peri-tui/src/acp_server/requests_test.rs`（测试装配，编译修复）

**Interfaces:**
- Consumes: `SessionQueueStore::new(dir)`（Task 1）
- Produces: `AcpServerConfig.queue_store: Arc<SessionQueueStore>` —— Task 3/5 的 handler 经 `cfg.queue_store` 访问。

- [ ] **Step 1: 加字段**

`peri-tui/src/acp_server/mod.rs` 的 `AcpServerConfig` 加（`thread_store` 字段旁）：

```rust
    /// 会话任务队列存储（进程级共享；Web 模式跨连接存活）。
    pub queue_store: Arc<SessionQueueStore>,
```

- [ ] **Step 2: 三个真实装配点补构造**

`acp_stdio/mod.rs` `build_web_acp_config`（`thread_store:` 行后加）:

```rust
        queue_store: Arc::new(SessionQueueStore::new(crate::acp_server::queue_dir())),
```

`launch.rs` 的 `AcpServerConfig` 构造处同样加（同表达式）。import 补 `use std::sync::Arc;`（若无）与 `use crate::acp_server::{queue_dir, SessionQueueStore};`。

- [ ] **Step 3: 测试装配点补构造（编译修复）**

`web/mod.rs`、`requests_test.rs` 中直接构造 `AcpServerConfig` 处（约 3-4 处），加：

```rust
        queue_store: Arc::new(SessionQueueStore::new(std::env::temp_dir().join("peri-queue-test"))),
```

- [ ] **Step 4: 编译 + 全量测试**

Run: `cargo test -p peri-tui --lib`
Expected: 全部通过（本任务纯装配，无行为变化）

- [ ] **Step 5: Commit**

```bash
git add peri-tui/src/acp_server/mod.rs peri-tui/src/acp_stdio/mod.rs peri-tui/src/launch.rs peri-tui/src/web/mod.rs peri-tui/src/acp_server/requests_test.rs
git commit -m "feat(acp): AcpServerConfig 装配 queue_store"
```

---

### Task 3: 进程内 ACP 队列方法（get/add/move/remove/clear）+ `queue/update` 通知

**Files:**
- Modify: `peri-tui/src/acp_server/requests.rs`（`handle_request` match 加 5 个分支）
- Modify: `peri-tui/src/acp_server/requests_test.rs`（新增测试）
- Modify: `peri-tui/src/acp_server/requests.rs` `session/delete` 分支（队列清理）

**Interfaces:**
- Consumes: `cfg.queue_store`、`SessionQueueStore` 方法、`snapshot_json`（Task 1）
- Produces: 方法契约（响应 = 完整队列快照 + `queue/update` 通知）——Task 6-8 前端按此调用。

**契约（写入方法 doc）：**
- `queue/get {sessionId}` → `snapshot_json(q)`
- `queue/add {sessionId, text, to:"active"|"suspend"}` → 追加条目（`QueueItem::new(text)`）→ 快照
- `queue/move {sessionId, itemId, to, index}` → 从当前列表移除 item → 插入目标列表 index 位置（`to` 同列表 = 重排；`index` 越界 clamp 到末尾）→ 快照
- `queue/remove {sessionId, itemId}` → 移除（active/suspend 均查）→ 快照
- `queue/clear {sessionId, list}` → 清空指定列表 → 快照
- 校验失败 `AcpError::new(-32602, ...)`；item 不存在：`-32602 "queue item not found"`
- 每次成功变更后发 `queue/update` 通知（payload = `{sessionId, active, suspend, running}`）

- [ ] **Step 1: 写失败测试**（`requests_test.rs` 追加，沿用该文件既有 `make_server_config` + `MockTransport` 模式；队列 handler 只读 `cfg.queue_store`，无需在 `sessions` 里建会话）

```rust
fn make_queue_config(tmp: &tempfile::TempDir) -> AcpServerConfig {
    let provider = make_provider_config("a", "openai", "sk-test", "gpt-4o");
    make_server_config(make_peri_config_with_provider(provider.clone()),
        LlmProvider::from_config(&make_peri_config_with_provider(provider)).unwrap(), tmp)
}

#[tokio::test]
async fn queue_add_get_move_remove_clear_flow() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = make_queue_config(&tmp);
    let mut sessions = HashMap::new();
    let transport: Arc<dyn peri_acp::transport::AcpTransport> = Arc::new(MockTransport);
    let sid = "sess-queue-1";
    // add 到 suspend
    let r = handle_request("queue/add", &json!({"sessionId": sid, "text": "t1", "to": "suspend"}), &cfg, &mut sessions, &transport).await.unwrap();
    let q = &r["suspend"];
    assert_eq!(q.as_array().unwrap().len(), 1);
    let item_id = q[0]["id"].as_str().unwrap().to_string();
    // get
    let r = handle_request("queue/get", &json!({"sessionId": sid}), &cfg, &mut sessions, &transport).await.unwrap();
    assert_eq!(r["suspend"].as_array().unwrap().len(), 1);
    // move suspend -> active 首位
    let r = handle_request("queue/move", &json!({"sessionId": sid, "itemId": item_id, "to": "active", "index": 0}), &cfg, &mut sessions, &transport).await.unwrap();
    assert_eq!(r["suspend"].as_array().unwrap().len(), 0);
    assert_eq!(r["active"].as_array().unwrap().len(), 1);
    // remove
    let r = handle_request("queue/remove", &json!({"sessionId": sid, "itemId": item_id}), &cfg, &mut sessions, &transport).await.unwrap();
    assert_eq!(r["active"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn queue_add_missing_params_rejected() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = make_queue_config(&tmp);
    let mut sessions = HashMap::new();
    let transport: Arc<dyn peri_acp::transport::AcpTransport> = Arc::new(MockTransport);
    let e = handle_request("queue/add", &json!({"sessionId": "s"}), &cfg, &mut sessions, &transport).await.unwrap_err();
    assert_eq!(e.code, -32602);
}

#[tokio::test]
async fn queue_missing_item_returns_not_found() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = make_queue_config(&tmp);
    let mut sessions = HashMap::new();
    let transport: Arc<dyn peri_acp::transport::AcpTransport> = Arc::new(MockTransport);
    let e = handle_request("queue/move", &json!({"sessionId": "s", "itemId": "nope", "to": "active", "index": 0}), &cfg, &mut sessions, &transport).await.unwrap_err();
    assert_eq!(e.code, -32602);
}
```

> 注：Task 2 Step 3 需在 `make_server_config` 里补 `queue_store` 字段（`SessionQueueStore::new(tmp.path().join("queues"))`），此测试才可编译。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p peri-tui --lib queue_ -- --nocapture`
Expected: FAIL（方法未注册，`Method not found`）

- [ ] **Step 3: 实现 handler**（`requests.rs`，`session/delete` 分支前的合适位置插入）

```rust
// ── 会话任务队列（服务端持久化，详见 queue.rs）──

fn queue_snapshot(q: &super::queue::SessionQueue) -> Value {
    super::queue::snapshot_json(q)
}

async fn notify_queue_update(
    transport: &dyn peri_acp::transport::AcpTransport,
    session_id: &str,
    q: &super::queue::SessionQueue,
) {
    let payload = serde_json::json!({
        "sessionId": session_id,
        "active": q.active,
        "suspend": q.suspend,
        "running": q.running,
    });
    let _ = transport.send_notification("queue/update", payload).await;
}

"queue/get" => {
    let sid = params.get("sessionId").and_then(|v| v.as_str())
        .ok_or_else(|| AcpError::new(-32602, "missing sessionId"))?;
    let q = cfg.queue_store.get(sid).await;
    Ok(queue_snapshot(&q))
}
"queue/add" => {
    let sid = params.get("sessionId").and_then(|v| v.as_str())
        .ok_or_else(|| AcpError::new(-32602, "missing sessionId"))?;
    let text = params.get("text").and_then(|v| v.as_str())
        .ok_or_else(|| AcpError::new(-32602, "missing text"))?;
    let to = params.get("to").and_then(|v| v.as_str()).unwrap_or("suspend");
    if to != "active" && to != "suspend" {
        return Err(AcpError::new(-32602, "invalid `to` (expected active|suspend)"));
    }
    let q = cfg.queue_store.update(sid, |q| {
        let item = super::queue::QueueItem::new(text);
        if to == "active" { q.active.push(item); } else { q.suspend.push(item); }
    }).await;
    notify_queue_update(transport.as_ref(), sid, &q).await;
    Ok(queue_snapshot(&q))
}
"queue/move" => {
    let sid = params.get("sessionId").and_then(|v| v.as_str())
        .ok_or_else(|| AcpError::new(-32602, "missing sessionId"))?;
    let item_id = params.get("itemId").and_then(|v| v.as_str())
        .ok_or_else(|| AcpError::new(-32602, "missing itemId"))?;
    let to = params.get("to").and_then(|v| v.as_str())
        .ok_or_else(|| AcpError::new(-32602, "missing to"))?;
    if to != "active" && to != "suspend" {
        return Err(AcpError::new(-32602, "invalid `to` (expected active|suspend)"));
    }
    let index = params.get("index").and_then(|v| v.as_u64()).map(|i| i as usize);
    let q = cfg.queue_store.update(sid, |q| {
        // 从两列表任一处移除
        let mut item = None;
        for list in [&mut q.active, &mut q.suspend] {
            if let Some(pos) = list.iter().position(|i| i.id == item_id) {
                item = Some(list.remove(pos));
                break;
            }
        }
        if let Some(item) = item {
            let target = if to == "active" { &mut q.active } else { &mut q.suspend };
            let idx = index.unwrap_or(target.len()).min(target.len());
            target.insert(idx, item);
        }
    }).await;
    // item 不存在时上面的 update 无副作用；单独检测
    let exists = { let cur = cfg.queue_store.get(sid).await;
        cur.active.iter().chain(&cur.suspend).any(|i| i.id == item_id) };
    if !exists {
        return Err(AcpError::new(-32602, "queue item not found"));
    }
    notify_queue_update(transport.as_ref(), sid, &q).await;
    Ok(queue_snapshot(&q))
}
"queue/remove" => {
    let sid = params.get("sessionId").and_then(|v| v.as_str())
        .ok_or_else(|| AcpError::new(-32602, "missing sessionId"))?;
    let item_id = params.get("itemId").and_then(|v| v.as_str())
        .ok_or_else(|| AcpError::new(-32602, "missing itemId"))?;
    let q = cfg.queue_store.update(sid, |q| {
        q.active.retain(|i| i.id != item_id);
        q.suspend.retain(|i| i.id != item_id);
    }).await;
    notify_queue_update(transport.as_ref(), sid, &q).await;
    Ok(queue_snapshot(&q))
}
"queue/clear" => {
    let sid = params.get("sessionId").and_then(|v| v.as_str())
        .ok_or_else(|| AcpError::new(-32602, "missing sessionId"))?;
    let list = params.get("list").and_then(|v| v.as_str()).unwrap_or("suspend");
    if list != "active" && list != "suspend" {
        return Err(AcpError::new(-32602, "invalid `list` (expected active|suspend)"));
    }
    let q = cfg.queue_store.update(sid, |q| {
        if list == "active" { q.active.clear(); } else { q.suspend.clear(); }
    }).await;
    notify_queue_update(transport.as_ref(), sid, &q).await;
    Ok(queue_snapshot(&q))
}
```

- [ ] **Step 4: `session/delete` 清理队列**

`requests.rs` `session/delete` 分支（`cfg.thread_store.delete_thread` 之后）加：

```rust
            cfg.queue_store.delete(session_id).await;
```

- [ ] **Step 5: 运行确认通过**

Run: `cargo test -p peri-tui --lib queue_`
Expected: PASS（3 个新测试全绿；既有测试不受影响）

- [ ] **Step 6: Commit**

```bash
git add peri-tui/src/acp_server/requests.rs peri-tui/src/acp_server/requests_test.rs
git commit -m "feat(acp): 进程内 queue/get|add|move|remove|clear + queue/update 通知"
```

---

### Task 4: 抽取 `spawn_prompt_task` helper（行为保持重构）

**Files:**
- Modify: `peri-tui/src/acp_server/mod.rs:178-424`（prompt spawn 块 → helper）

**Interfaces:**
- Consumes: 现有 spawn 块逻辑
- Produces: `async fn spawn_prompt_task(cfg: &AcpServerConfig, registry: &SessionRegistry, transport: Arc<dyn AcpTransport>, params: Value)` —— Task 5（drain + queue/run）复用。

- [ ] **Step 1: 写回归测试前置**——本任务纯重构，无新测试；依赖现有 prompt 相关测试全绿作为行为护栏。

Run: `cargo test -p peri-tui --lib` （先确认基线绿）

- [ ] **Step 2: 抽取 helper**

`mod.rs` 新增（`run_acp_server` 之前）：

```rust
/// 为某会话 spawn 一条 prompt 执行任务：提取 AgentPool → 取 per-session 串行锁 →
/// `tokio::spawn(run_prompt → 恢复 pool → prediction → 队列 drain)`。
/// 供 `session/prompt` 分发、`queue/run` 与自动排空复用。
async fn spawn_prompt_task(
    cfg: &AcpServerConfig,
    registry: &SessionRegistry,
    transport: Arc<dyn peri_acp::transport::AcpTransport>,
    params: Value,
) {
    let sessions = registry.sessions.clone();
    let prompt_locks = registry.prompt_locks.clone();
    let prompt_session_id = extract_session_id(&params, "").to_string();
    if prompt_session_id.is_empty() { return; }

    let pool_arc = {
        let mut sessions = sessions.lock().await;
        let pool = sessions
            .get_mut(&prompt_session_id)
            .map(|s| std::mem::replace(&mut s.agent_pool, peri_acp::session::agent_pool::AgentPool::new()))
            .unwrap_or_default();
        Arc::new(parking_lot::Mutex::new(pool))
    };
    let prompt_lock = {
        let mut locks = prompt_locks.lock().await;
        locks.entry(prompt_session_id.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    };
    let cfg = cfg.clone();
    let registry = registry.clone();
    tokio::spawn(async move {
        let _guard = prompt_lock.lock().await;
        let result = run_prompt(
            params,
            &sessions,
            &cfg.provider,
            &cfg.peri_config,
            &cfg.permission_mode,
            cfg.cron_scheduler.clone(),
            &cfg.plugin_skill_roots,
            &cfg.plugin_agent_dirs,
            &cfg.plugin_loaded,
            &cfg.hook_groups,
            cfg.mcp_pool.clone(),
            cfg.channel_state.clone(),
            cfg.tool_search_index.clone(),
            cfg.shared_tools.clone(),
            &cfg.plugin_lsp_servers,
            &transport,
            &cfg.thread_store,
            cfg.langfuse_session.clone(),
            pool_arc.clone(),
            cfg.session_manager.clone(),
        )
        .await;

        // 恢复 AgentPool（供下一条 prompt 复用）
        if let Ok(mutex) = Arc::try_unwrap(pool_arc) {
            let mut sessions = sessions.lock().await;
            if let Some(state) = sessions.get_mut(&prompt_session_id) {
                state.agent_pool = mutex.into_inner();
            }
        }

        // 队列自动排空挂接点：Task 5 在此插入 `maybe_advance` 调用。

        // Prediction（原 254-423 行逻辑整体搬入此处，逐字保留）
        if result.is_ok() {
            // …原 prediction 块原样移入…
        }
        if !prompt_session_id.is_empty() {
            send_session_info_update(transport.as_ref(), &prompt_session_id).await;
        }
    });
}
```

- [ ] **Step 3: `run_acp_server` 的 `session/prompt` 分支改为调用 helper**

`mod.rs:178-252` 的大段 spawn 块替换为：

```rust
                if method == "session/prompt" {
                    // Spawn long-running prompt execution so the server loop
                    // continues processing session/cancel notifications.
                    spawn_prompt_task(&cfg, &registry, Arc::clone(&transport), params.clone()).await;
                } else if method == "queue/run" {
                    // （Task 5 实现，本任务先留占位）
                    let _ = transport.send_response(
                        id,
                        Err(AcpError::new(-32601, "queue/run: not implemented yet")),
                    ).await;
                } else if method == "peri/shell" {
```

> 注意：`cfg` 与 `registry` 在循环里是可用的（`run_acp_server` 参数）。`params.clone()` 因为原代码把 `params` move 进 spawn；helper 内部消费后本分支不再使用 `params`（原分支在 spawn 后没有再用 params 的地方）。若编译报 params moved，把 `params.clone()` 改为传 `params` 并在循环里用 `params = params.clone()` 或直接不 clone（分支内只有一处使用）。

- [ ] **Step 4: 编译 + 全量测试**

Run: `cargo test -p peri-tui --lib`
Expected: 全部通过（重构无行为变化；若 prediction 块搬移有编译问题，按原样逐行搬移即可）

- [ ] **Step 5: Commit**

```bash
git add peri-tui/src/acp_server/mod.rs
git commit -m "refactor(acp): 抽取 spawn_prompt_task helper（行为保持）"
```

---

### Task 5: 自动排空 drain + `queue/run`

**Files:**
- Modify: `peri-tui/src/acp_server/queue.rs`（新增 `maybe_advance` + `decide_advance`）
- Modify: `peri-tui/src/acp_server/queue_test.rs`（drain 规则测试）
- Modify: `peri-tui/src/acp_server/mod.rs`（`queue/run` 分支实现）

**Interfaces:**
- Consumes: `spawn_prompt_task`（Task 4）、`SessionQueueStore`
- Produces: `maybe_advance(cfg, registry, transport, session_id, result: &Result<Value, AcpError>)`、`decide_advance(stop_reason, result_ok, queue) -> Option<String>`（可测纯函数）

**drain 规则（写入函数 doc）：**
- `result` 为 `Ok` 且 `stopReason == "EndTurn"`：移除 running item（执行成功）→ 若 active 非空 → 取第一个标记 running → 返回其 text（spawn 下一个）。
- `Cancelled` / 出错：running 去标记留 active，返回 None（不排空，agent 空闲）。
- active 空：返回 None。

- [ ] **Step 1: 写失败测试**（`queue_test.rs` 追加）

```rust
use super::decide_advance;

fn q_with_running() -> SessionQueue {
    let mut q = SessionQueue::default();
    q.active = vec![
        QueueItem { id: "r1".into(), text: "running".into(), created_at: 1 },
        QueueItem { id: "a1".into(), text: "next".into(), created_at: 2 },
    ];
    q.running = Some("r1".into());
    q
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
    let mut q = SessionQueue::default();
    q.running = Some("r1".into());
    let next = decide_advance("EndTurn", true, &mut q);
    assert_eq!(next, None);
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p peri-tui --lib decide_advance`
Expected: FAIL（`decide_advance` 未定义）

- [ ] **Step 3: 实现 `decide_advance` + `maybe_advance`**

`queue.rs` 追加：

```rust
/// 纯函数 drain 决策：返回需要执行的下一条任务 text（None = 不排空）。
///
/// - `EndTurn` + ok：running 项执行成功 → 移除；active 非空 → 取第一个标记 running 并返回。
/// - `Cancelled` / 出错：running 项去标记留在 active，不排空（agent 空闲）。
pub fn decide_advance(stop_reason: &str, result_ok: bool, q: &mut SessionQueue) -> Option<String> {
    let completed = result_ok && stop_reason == "EndTurn";
    // 移除/去标记 running 项
    if let Some(running_id) = q.running.take() {
        if completed {
            q.active.retain(|i| i.id != running_id);
        }
    }
    if !completed {
        return None;
    }
    if q.active.is_empty() {
        return None;
    }
    let next = q.active.remove(0);
    q.running = Some(next.id.clone());
    Some(next.text)
}

/// 进程内 drain：prompt 任务结束后调用。按 `decide_advance` 更新队列并广播
/// `queue/update`；若需要排空则经 `spawn_prompt_task` 启动下一条。
pub async fn maybe_advance(
    cfg: &AcpServerConfig,
    registry: &SessionRegistry,
    transport: &Arc<dyn peri_acp::transport::AcpTransport>,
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
        let next = decide_advance(&stop_reason, ok, &mut q);
        // 变更（移除/去标记）仅在有 running 时发生；始终以 update 回写保证一致
        let q2 = store.update(session_id, |cur| { *cur = q.clone(); }).await;
        send_queue_update(transport, session_id, &q2).await;
        next
    };
    if let Some(text) = next {
        let params = serde_json::json!({
            "sessionId": session_id,
            "message": { "content": text },
        });
        spawn_prompt_task(cfg, registry, Arc::clone(transport), params).await;
    }
}

/// 广播 `queue/update` 通知（供 requests.rs 复用）。
pub async fn send_queue_update(
    transport: &dyn peri_acp::transport::AcpTransport,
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
```

`queue.rs` 顶部补 import：`use super::{AcpServerConfig, SessionRegistry, spawn_prompt_task};` 与 `use peri_acp::transport::{AcpError, AcpTransport};`（`queue` 是 `acp_server` 的子模块，父级项走 `super::`；`spawn_prompt_task` 由 Task 4 在 `mod.rs` 定义）。

> 注意：Task 3 的 `notify_queue_update` 与这里的 `send_queue_update` 重复 —— 以 `queue.rs` 的 `send_queue_update` 为准，Task 3 的 requests.rs 内 `notify_queue_update` 改为调用它（或删除自实现）。

- [ ] **Step 4: `mod.rs` 实现 `queue/run` 分支**

替换 Task 4 留下的占位分支：
```rust
                } else if method == "queue/run" {
                    // 手动触发排空：空闲（无在途）且 active 非空 → 标记第一个 active 为
                    // running（条目保留在 active，turn 完成后由 decide_advance 移除/续跑）。
                    let sid = extract_session_id(&params, "").to_string();
                    if sid.is_empty() {
                        let _ = transport.send_response(id, Err(AcpError::new(-32602, "missing sessionId"))).await;
                        continue;
                    }
                    let store = cfg.queue_store.clone();
                    let (started, running_id) = {
                        let q = store.get(&sid).await;
                        if q.running.is_some() {
                            (false, None) // 已有在途任务（prompt 正在跑），不重复启动
                        } else if let Some(first) = q.active.first() {
                            let first_id = first.id.clone();
                            let q2 = store.update(&sid, |cur| cur.running = Some(first_id.clone())).await;
                            (true, Some(first_id))
                        } else {
                            (false, None) // active 空
                        }
                    };
                    if started {
                        // running 条目此刻仍在 active 中（一致性：仅 turn 结束时移除）
                        let q = store.get(&sid).await;
                        let text = q.active.iter().find(|i| Some(&i.id) == q.running.as_ref())
                            .map(|i| i.text.clone()).unwrap_or_default();
                        if !text.is_empty() {
                            let params = serde_json::json!({
                                "sessionId": sid,
                                "message": { "content": text },
                            });
                            spawn_prompt_task(&cfg, &registry, Arc::clone(&transport), params).await;
                        }
                    }
                    let q = store.get(&sid).await;
                    let _ = transport.send_response(id, Ok(serde_json::json!({
                        "started": started,
                        "active": q.active,
                        "suspend": q.suspend,
                        "running": q.running,
                    }))).await;
                    send_queue_update(transport.as_ref(), &sid, &q).await;
                } else if method == "peri/shell" {
```

> 简化：`queue/run` 中标记 running 后直接从 store 里 `get` 回读取文本（`running` id 对应条目此刻仍在 active 中，因为 `decide_advance` 只在 turn 结束时移除）。实现时确保这个读取逻辑与 Task 6 前端"运行中"展示一致（运行中任务在 turn 结束前始终可见于 active + running 字段）。

- [ ] **Step 4b: 在 `spawn_prompt_task` 内挂接 drain**

Task 4 的 `spawn_prompt_task` 里"队列自动排空挂接点"注释处（pool 恢复之后、prediction 之前）插入：

```rust
        // ── 队列自动排空：EndTurn 成功 → 取 active 下一个；取消/出错 → 保留不排空 ──
        crate::acp_server::queue::maybe_advance(
            &cfg, &registry, &transport, &prompt_session_id, &result,
        ).await;
```

（`cfg`/`registry`/`transport`/`prompt_session_id`/`result` 在该作用域均已可用。）

- [ ] **Step 5: 运行确认通过**

Run: `cargo test -p peri-tui --lib decide_advance`
Expected: PASS（4 个 drain 测试）

Run: `cargo test -p peri-tui --lib`
Expected: 全绿

- [ ] **Step 6: Commit**

```bash
git add peri-tui/src/acp_server/queue.rs peri-tui/src/acp_server/queue_test.rs peri-tui/src/acp_server/mod.rs peri-tui/src/acp_server/requests.rs
git commit -m "feat(acp): 自动排空 drain + queue/run 手动触发"
```

---

### Task 6: 前端 — 右栏上下分区 + 队列面板渲染

**Files:**
- Modify: `peri-tui/web-static/index.html`

**Interfaces:**
- Consumes: `queue/get`、`queue/update`（Task 3/5 契约）；`queue/add|move|remove|clear|run`（Task 6-8 调用）
- Produces: `State.queue`、`renderQueuePanel()`、`refreshQueue()`、队列面板 DOM（Task 7/8 复用）

- [ ] **Step 1: CSS — 右栏纵向分区 + 队列面板样式**

`<style>` 内（`#right-body` 相关规则旁）加：

```css
/* ── 任务队列面板（右栏下区）── */
#right-body { flex: 1; overflow: hidden; display: flex; flex-direction: column; }
#right-top { flex: 1; min-height: 0; display: flex; flex-direction: column; }
#queue-pane { flex: 0 0 auto; height: 220px; display: flex; flex-direction: column;
              border-top: 1px solid var(--border); min-height: 0; }
#queue-pane.collapsed { height: 34px; }
#queue-head { display: flex; align-items: center; gap: 6px; padding: 6px 10px;
              border-bottom: 1px solid var(--border); font-size: 12px; color: var(--dim); }
#queue-head .spacer { flex: 1; }
#queue-head .btn { font-size: 11px; padding: 1px 6px; }
#queue-running { padding: 4px 10px; font-size: 12px; color: var(--accent);
                 border-bottom: 1px solid var(--border); white-space: nowrap;
                 overflow: hidden; text-overflow: ellipsis; }
#queue-running .lbl { color: var(--dim); }
#queue-lists { flex: 1; min-height: 0; overflow-y: auto; padding: 4px 6px; }
.queue-list-title { font-size: 11px; color: var(--dim); margin: 6px 2px 2px; }
.queue-item { display: flex; align-items: center; gap: 6px; padding: 3px 6px; margin: 2px 0;
              background: var(--panel2); border: 1px solid var(--border); border-radius: 4px;
              font-size: 12px; cursor: grab; }
.queue-item.dragging { opacity: 0.5; }
.queue-item .qi-text { flex: 1; min-width: 0; white-space: nowrap; overflow: hidden;
                       text-overflow: ellipsis; }
.queue-item .qi-ops { display: flex; gap: 4px; flex-shrink: 0; }
.queue-item .qi-ops button { font-size: 11px; padding: 0 5px; }
#queue-pane .empty { color: var(--dim); font-size: 11px; padding: 2px 6px; }
```

- [ ] **Step 2: HTML — 右栏分区结构**

`#right-body`（index.html:381）改为：

```html
                <div id="right-body">
                    <div id="right-top">
                        <div id="files-pane">
                            …原有内容原样…（`#changes-pane` / `#diff-pane` 也包进 `#right-top`）
                        </div>
                    </div>
                    <div id="queue-pane">
                        <div id="queue-head">
                            <span>任务队列</span>
                            <span id="queue-session" style="max-width:120px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap"></span>
                            <span class="spacer"></span>
                            <button class="btn" id="btn-queue-run" title="开始执行 ACTIVE 队列">▶ 开始</button>
                            <button class="btn" id="btn-queue-collapse" title="折叠/展开">▾</button>
                        </div>
                        <div id="queue-running" style="display:none"><span class="lbl">运行中</span> <span id="queue-running-text"></span></div>
                        <div id="queue-lists"></div>
                    </div>
                </div>
```

> 注意：`#files-pane` / `#changes-pane` / `#diff-pane` 的原有 `flex: 1` 相对 `#right-body` 生效；包进 `#right-top` 后它们仍是 `#right-top` 的直接子元素，布局不变（`#right-top` 提供 flex 容器）。

- [ ] **Step 3: JS — State + 渲染 + 订阅**

`State`（index.html:864 `};` 前）加：

```js
            // 任务队列（服务端持久化事实源；右栏下区面板）
            queue: { active: [], suspend: [], running: null },
            queueCollapsed: false,
```

`loadSession` 内（`toast("已加载会话")` 之后）加 `await refreshQueue();`。

新增函数（放在 `renderInputQueue` 附近，后者 Task 7 删除）：

```js
        // ── 任务队列面板（服务端持久化）──
        async function refreshQueue() {
            if (!State.currentId) { State.queue = { active: [], suspend: [], running: null }; renderQueuePanel(); return; }
            try {
                const r = await Acp.rpc("queue/get", { sessionId: State.currentId }, "queue/get");
                State.queue = { active: r.active || [], suspend: r.suspend || [], running: r.running || null };
            } catch (e) { State.queue = { active: [], suspend: [], running: null }; }
            renderQueuePanel();
        }

        function renderQueuePanel() {
            const q = $("queue-pane");
            const running = State.queue.running;
            // 运行中行
            const runEl = $("queue-running");
            const runText = $("queue-running-text");
            if (running) {
                const item = State.queue.active.find((i) => i.id === running);
                runEl.style.display = "";
                runText.textContent = item ? item.text : "…";
            } else {
                runEl.style.display = "none";
                runText.textContent = "";
            }
            // 列表
            const lists = $("queue-lists");
            const activeItems = State.queue.active.map((i) => queueItemHtml(i, "active")).join("");
            const suspendItems = State.queue.suspend.map((i) => queueItemHtml(i, "suspend")).join("");
            lists.innerHTML =
                `<div class="queue-list-title">ACTIVE（${State.queue.active.length}）</div>` +
                `<div id="queue-list-active">${activeItems || `<div class="empty">（空）</div>`}</div>` +
                `<div class="queue-list-title">SUSPEND（${State.queue.suspend.length}）</div>` +
                `<div id="queue-list-suspend">${suspendItems || `<div class="empty">（空）</div>`}</div>`;
            bindQueueListEvents();
            // 开始按钮可用性
            const btnRun = $("btn-queue-run");
            btnRun.disabled = !!running || !State.queue.active.length;
            // 会话指示
            $("queue-session").textContent = State.currentId ? String(State.currentId).slice(0, 8) : "—";
        }

        function queueItemHtml(item, list) {
            const t = String(item.text).replace(/\s+/g, " ").trim();
            const label = t.length > 60 ? t.slice(0, 60) + "…" : t;
            const other = list === "active" ? "suspend" : "active";
            return `<div class="queue-item" draggable="true" data-id="${esc(item.id)}" data-list="${list}" title="${esc(item.text)}">
                <span class="qi-text">${esc(label)}</span>
                <span class="qi-ops"><button class="btn qi-move" title="移到${other === "active" ? "ACTIVE" : "SUSPEND"}">${other === "active" ? "▶" : "⏸"}</button>
                <button class="btn qi-del" title="删除">×</button></span>
            </div>`;
        }
```

- [ ] **Step 4: JS — 事件绑定（移动/删除按钮 + 拖拽）**

```js
        function bindQueueListEvents() {
            document.querySelectorAll(".queue-item").forEach((el) => {
                const id = el.dataset.id, from = el.dataset.list;
                const moveBtn = el.querySelector(".qi-move");
                if (moveBtn) moveBtn.onclick = () => queueMove(id, from === "active" ? "suspend" : "active", -1);
                const delBtn = el.querySelector(".qi-del");
                if (delBtn) delBtn.onclick = () => queueRemove(id);
                // 拖拽（HTML5 DnD）
                el.addEventListener("dragstart", (e) => {
                    el.classList.add("dragging");
                    e.dataTransfer.setData("text/plain", JSON.stringify({ id, from }));
                    e.dataTransfer.effectAllowed = "move";
                });
                el.addEventListener("dragend", () => el.classList.remove("dragging"));
            });
            // 两个列表容器作 drop 目标
            ["queue-list-active", "queue-list-suspend"].forEach((listId) => {
                const box = $(listId);
                if (!box) return;
                box.addEventListener("dragover", (e) => { e.preventDefault(); e.dataTransfer.dropEffect = "move"; });
                box.addEventListener("drop", (e) => {
                    e.preventDefault();
                    let data; try { data = JSON.parse(e.dataTransfer.getData("text/plain")); } catch { return; }
                    const to = listId === "queue-list-active" ? "active" : "suspend";
                    const index = dropIndex(box, e.clientY);
                    queueMove(data.id, to, index);
                });
            });
            // 拖拽把手样式：draggable 条目 hover 时显示
        }

        // drop 落点 index：按元素垂直中点与鼠标位置比较
        function dropIndex(box, clientY) {
            const els = box.querySelectorAll(".queue-item");
            for (let i = 0; i < els.length; i++) {
                const r = els[i].getBoundingClientRect();
                if (clientY < r.top + r.height / 2) return i;
            }
            return els.length;
        }

        async function queueMove(itemId, to, index) {
            if (!State.currentId) return;
            try {
                const r = await Acp.rpc("queue/move",
                    { sessionId: State.currentId, itemId, to, index: index < 0 ? undefined : index },
                    "queue/move");
                State.queue = { active: r.active || [], suspend: r.suspend || [], running: r.running || null };
            } catch (e) { toast("移动失败: " + (e && e.message)); }
            renderQueuePanel();
        }

        async function queueRemove(itemId) {
            if (!State.currentId) return;
            try {
                const r = await Acp.rpc("queue/remove", { sessionId: State.currentId, itemId }, "queue/remove");
                State.queue = { active: r.active || [], suspend: r.suspend || [], running: r.running || null };
            } catch (e) { toast("删除失败: " + (e && e.message)); }
            renderQueuePanel();
        }
```

- [ ] **Step 5: JS — 开始/折叠按钮 + `queue/update` 订阅**

`boot()` 内事件绑定区加：

```js
            $("btn-queue-run").onclick = () => queueRun();
            $("btn-queue-collapse").onclick = () => {
                State.queueCollapsed = !State.queueCollapsed;
                localStorage.setItem("peri.queueCollapsed", State.queueCollapsed ? "1" : "0");
                $("queue-pane").classList.toggle("collapsed", State.queueCollapsed);
                $("btn-queue-collapse").textContent = State.queueCollapsed ? "▸" : "▾";
            };
            // 初始折叠态
            State.queueCollapsed = localStorage.getItem("peri.queueCollapsed") === "1";
            $("queue-pane").classList.toggle("collapsed", State.queueCollapsed);
            $("btn-queue-collapse").textContent = State.queueCollapsed ? "▸" : "▾";

            async function queueRun() {
                if (!State.currentId) return;
                try {
                    const r = await Acp.rpc("queue/run", { sessionId: State.currentId }, "queue/run");
                    if (r.started) toast("开始执行队列");
                    else toast(r.active && r.active.length ? "队列已在运行" : "ACTIVE 列表为空");
                } catch (e) { toast("启动失败: " + (e && e.message)); }
            }
```

`Acp.on("session/update", ...)` 附近（index.html:2830）加订阅：

```js
            // 队列状态（服务端变更 / 自动排空进度）实时刷新
            Acp.on("queue/update", (params) => {
                if (!params || params.sessionId !== State.currentId) return;
                State.queue = { active: params.active || [], suspend: params.suspend || [], running: params.running || null };
                renderQueuePanel();
            });
```

- [ ] **Step 6: `onOpen` 重连恢复队列**（index.html:2839-2850）

`if (State.currentId) { await loadSession(...); }` 块内 `loadSession` 之后加 `await refreshQueue();`（loadSession 内部已调 refreshQueue，可只保留 loadSession 调用；若 loadSession 失败则这里兜底再调一次）。

- [ ] **Step 7: 手动验证**

Run: `cargo run -p peri-tui -- -a` → 打开浏览器 → `http://localhost:<port>`：
- 右栏出现上下两区，下区为任务队列面板（默认 220px）。
- 切换会话 → 队列面板显示该会话队列（空）。
- 手动 `Acp.rpc` 不易；先继续 Task 7 后一并验证。

- [ ] **Step 8: Commit**

```bash
git add peri-tui/web-static/index.html
git commit -m "feat(web): 右栏队列面板布局与渲染 + queue/get 拉取 + queue/update 订阅"
```

---

### Task 7: 前端 — 提交分流 + Ctrl+C 语义 + 移除旧 inputQueue

**Files:**
- Modify: `peri-tui/web-static/index.html`

**Interfaces:**
- Consumes: `queue/add`（Task 3）
- Produces: `sendPrompt()` 新分流逻辑；删除 `renderInputQueue` 及其调用点。

- [ ] **Step 1: `sendPrompt()` 分流**（index.html:2611-2625）

替换为：

```js
        function sendPrompt() {
            const input = $("prompt-input");
            const text = input.value.trim();
            if (!text) return;
            closeCompletion();
            pushInputHistory(text);
            input.value = "";
            if (State.prompting) {
                // Agent 忙：新请求入 SUSPEND 队列（服务端持久化），空闲后由用户
                // 在队列面板手动移入 ACTIVE 或点击"开始"执行（需求 7）
                if (!State.currentId) { toast("无会话，无法入队"); return; }
                Acp.rpc("queue/add", { sessionId: State.currentId, text, to: "suspend" }, "queue/add")
                    .then((r) => {
                        State.queue = { active: r.active || [], suspend: r.suspend || [], running: r.running || null };
                        renderQueuePanel();
                        toast("已加入挂起队列");
                    })
                    .catch((e) => toast("入队失败: " + (e && e.message)));
                return;
            }
            submitPrompt(text);
        }
```

- [ ] **Step 2: 删除旧 `inputQueue` 全部引用**

逐处删除/替换（`grep -n "inputQueue\|renderInputQueue\|input-queue"`）：
- `State.inputQueue: []`（index.html:833）—— 删除字段。
- `#input-queue` CSS 块（:143-151）与 HTML（:352）—— 删除。
- `onclose` 的 `renderInputQueue()`（:492）—— 删除。
- `loadSession` 的 `State.inputQueue = []; renderInputQueue();`（:1113, :1117）—— 删除。
- `restoreLastPrompt` 的 `State.inputQueue = []; renderInputQueue();`（:2604-2605）—— **删除（Ctrl+C 不影响队列，需求 3）**。
- `submitPrompt` 的 `renderInputQueue()` 调用（:2715, :2754, :2775）与 `State.inputQueue = []`（:2762）、`const next = State.inputQueue.shift(); if (next !== undefined) { submitPrompt(next); return; }`（:2770-2771）—— 删除（自动续发改由服务端 drain 驱动）。
- `sendPrompt` 内排队分支与 `renderInputQueue` 定义（:2684-2702）—— 删除（已被 Step 1 替换）。

> 删除后全文件不应再出现 `inputQueue` / `renderInputQueue` / `input-queue`。

- [ ] **Step 3: Ctrl+C 语义保持**（`sendCancel` / `submitPrompt` cancelled 分支）

`sendCancel`（:2580-2591）与 `submitPrompt` 的 cancelled 分支（:2758-2763）改为**只发 `session/cancel` + toast，不再触碰队列**；`submitPrompt` 内取消后照常走 `State.prompting = false`。`restoreLastPrompt` 保留零产出回滚（恢复输入框），但不再清队列。

- [ ] **Step 4: 服务端驱动任务的 prompting 状态**

`queue/update` 订阅（Task 6 Step 5）中，`running` 变化时同步 `State.prompting`：

```js
            Acp.on("queue/update", (params) => {
                if (!params || params.sessionId !== State.currentId) return;
                const running = params.running || null;
                const wasRunning = State.queue.running;
                State.queue = { active: params.active || [], suspend: params.suspend || [], running };
                if (running && !wasRunning) {
                    // 服务端自动排空启动：进入 prompting（停止按钮/提交分流生效）
                    State.prompting = true;
                    State.cancelRequested = false;
                    renderPromptState();
                } else if (!running && wasRunning) {
                    // 本任务结束（完成/取消）：空闲
                    State.prompting = false;
                    renderPromptState();
                }
                renderQueuePanel();
            });
```

- [ ] **Step 5: 手动验证**

- agent 运行中提交新请求 → 入 SUSPEND，面板可见，输入框清空。
- Ctrl+C → 当前任务停止、面板 running 消失、条目保留在 ACTIVE。
- 点击 ▶ 开始 → 任务执行；完成后自动执行 ACTIVE 下一条。
- 消息流：服务端驱动任务渲染用户气泡（chunk echo）+ 正文。

- [ ] **Step 6: Commit**

```bash
git add peri-tui/web-static/index.html
git commit -m "feat(web): 提交分流到 suspend + Ctrl+C 不影响队列 + 移除旧 inputQueue"
```

---

### Task 8: 前端 — 拖拽排序与移动按钮收尾 + 队列清理确认

**Files:**
- Modify: `peri-tui/web-static/index.html`

**Interfaces:**
- Consumes: `queue/move`、`queue/clear`、`queue/remove`（Task 3）
- Produces: 完整队列交互（需求 2/5）。

- [ ] **Step 1: 清空按钮**

`#queue-head`（Task 6 Step 2）在折叠按钮前加：

```html
                            <button class="btn" id="btn-queue-clear" title="清空 SUSPEND 队列">清空</button>
```

`boot()` 内：

```js
            $("btn-queue-clear").onclick = async () => {
                if (!State.currentId || !State.queue.suspend.length) return;
                const ok = await confirmBox("清空 SUSPEND 队列？");
                if (!ok) return;
                try {
                    const r = await Acp.rpc("queue/clear", { sessionId: State.currentId, list: "suspend" }, "queue/clear");
                    State.queue = { active: r.active || [], suspend: r.suspend || [], running: r.running || null };
                } catch (e) { toast("清空失败: " + (e && e.message)); }
                renderQueuePanel();
            };
```

- [ ] **Step 2: 拖拽跨列表 + 排序验证**

确认 Task 6 的 `dropIndex` + drop 事件在**同列表重排**（`from === to`）时也走 `queue/move`（to 相同、index 新位置）——服务端 `queue/move` 支持同列表重排（Task 3 契约）。无代码改动则验证即可。

- [ ] **Step 3: 手动验证全流程（需求 1-7 覆盖）**

1. 右栏上下两区（需求 1）✓ 2. 条目拖拽排序 + 互移（需求 2/5）✓
3. Ctrl+C 仅停当前、队列保留（需求 3）✓ 4. 完成后自动取下一个（需求 4）✓
5. 刷新页面/断线重连 → 队列还在（需求 6）✓ 6. 运行中提交入 SUSPEND（需求 7）✓
7. 多会话：各会话队列独立。

- [ ] **Step 4: Commit**

```bash
git add peri-tui/web-static/index.html
git commit -m "feat(web): 队列清空按钮 + 拖拽交互收尾"
```

---

### Task 9: stdio 侧双端注册 + drain

**Files:**
- Modify: `peri-tui/src/acp_stdio/context.rs`（`StdioContext` 加 `queues`）
- Modify: `peri-tui/src/acp_stdio/init.rs`（构造 `queues`）
- Modify: `peri-tui/src/acp_stdio/session/control.rs`（6 个 handler + `QueueUpdateNotification` + `send_queue_update` + `handle_delete` 清理）
- Modify: `peri-tui/src/acp_stdio/mod.rs`（注册 6 个 `UntypedMessage` 分发）
- Modify: `peri-tui/src/acp_stdio/session/prompt_exec.rs`（drain 挂接 + `responder` 改 Option）
- Modify: `peri-tui/src/acp_stdio/session/prompt.rs`（`handle_prompt` 抽 `spawn_prompt` helper）

**Interfaces:**
- Consumes: `SessionQueueStore`（Task 1）、`decide_advance`（Task 5）、`QueueItem`/`SessionQueue`/`snapshot_json`（Task 1 re-export）
- Produces: stdio 侧队列方法（get/add/move/remove/clear/run）+ `queue/update` 通知 + 自动排空（drain 续跑）；`queue/run` 在 stdio 明确报错（无法自发起 prompt）。

- [ ] **Step 1: `StdioContext` 加队列存储**

`context.rs` 加字段：`pub(super) queues: Arc<SessionQueueStore>,`（import `crate::acp_server::{queue_dir, SessionQueueStore}`）。`init.rs` 的 `init_stdio_context` 构造处加：`queues: Arc::new(SessionQueueStore::new(queue_dir())),`。

- [ ] **Step 2: `control.rs` 加 6 个 handler**

模式对齐 `handle_set_hidden`（`req.method() != "queue/xxx"` 透传；参数校验；操作 `ctx.queues`；响应 = 完整队列快照；变更后发 `queue/update` 通知）。先加本地通知类型（`control.rs` 顶部或 `notification.rs`）：

```rust
use agent_client_protocol::JsonRpcNotification;

/// 自定义 `queue/update` 通知（derive 宏实现 JsonRpcNotification）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, JsonRpcNotification)]
#[notification(method = "queue/update")]
pub(super) struct QueueUpdateNotification {
    pub sessionId: String,
    pub active: Vec<crate::acp_server::QueueItem>,
    pub suspend: Vec<crate::acp_server::QueueItem>,
    pub running: Option<String>,
}
```

5 个 CRUD handler（`handle_queue_get` / `handle_queue_add` / `handle_queue_move` / `handle_queue_remove` / `handle_queue_clear`）：

```rust
/// 发送 queue/update 通知（stdio 侧经 ConnectionTo 广播）。
pub(super) fn send_queue_update(
    cx: &ConnectionTo<Client>,
    session_id: &str,
    q: &crate::acp_server::SessionQueue,
) {
    let notif = QueueUpdateNotification {
        sessionId: session_id.to_string(),
        active: q.active.clone(),
        suspend: q.suspend.clone(),
        running: q.running.clone(),
    };
    let _ = cx.send_notification(notif);
}

/// queue/get：返回完整队列快照。
pub(crate) async fn handle_queue_get(
    ctx: &StdioContext,
    req: UntypedMessage,
    responder: Responder<serde_json::Value>,
) -> Result<Handled<(UntypedMessage, Responder<serde_json::Value>)>, Error> {
    if req.method() != "queue/get" {
        return Ok(Handled::No { message: (req, responder), retry: false });
    }
    let session_id = req.params().get("sessionId").and_then(|v| v.as_str())
        .ok_or_else(|| Error::invalid_request().data("missing sessionId"))?;
    let q = ctx.queues.get(session_id).await;
    let _ = responder.respond(crate::acp_server::snapshot_json(&q));
    Ok(Handled::Yes)
}

/// queue/add：入队到 active/suspend。
pub(crate) async fn handle_queue_add(
    ctx: &StdioContext,
    req: UntypedMessage,
    responder: Responder<serde_json::Value>,
    cx: ConnectionTo<Client>,
) -> Result<Handled<(UntypedMessage, Responder<serde_json::Value>)>, Error> {
    if req.method() != "queue/add" {
        return Ok(Handled::No { message: (req, responder), retry: false });
    }
    let p = req.params();
    let session_id = p.get("sessionId").and_then(|v| v.as_str())
        .ok_or_else(|| Error::invalid_request().data("missing sessionId"))?;
    let text = p.get("text").and_then(|v| v.as_str())
        .ok_or_else(|| Error::invalid_request().data("missing text"))?;
    let to = p.get("to").and_then(|v| v.as_str()).unwrap_or("suspend");
    if to != "active" && to != "suspend" {
        return Err(Error::invalid_request().data("invalid `to` (expected active|suspend)"));
    }
    let q = ctx.queues.update(session_id, |q| {
        let item = crate::acp_server::QueueItem::new(text);
        if to == "active" { q.active.push(item); } else { q.suspend.push(item); }
    }).await;
    send_queue_update(&cx, session_id, &q);
    let _ = responder.respond(crate::acp_server::snapshot_json(&q));
    Ok(Handled::Yes)
}

/// queue/move：跨列表移动 / 列表内重排。
pub(crate) async fn handle_queue_move(
    ctx: &StdioContext,
    req: UntypedMessage,
    responder: Responder<serde_json::Value>,
    cx: ConnectionTo<Client>,
) -> Result<Handled<(UntypedMessage, Responder<serde_json::Value>)>, Error> {
    if req.method() != "queue/move" {
        return Ok(Handled::No { message: (req, responder), retry: false });
    }
    let p = req.params();
    let session_id = p.get("sessionId").and_then(|v| v.as_str())
        .ok_or_else(|| Error::invalid_request().data("missing sessionId"))?;
    let item_id = p.get("itemId").and_then(|v| v.as_str())
        .ok_or_else(|| Error::invalid_request().data("missing itemId"))?;
    let to = p.get("to").and_then(|v| v.as_str())
        .ok_or_else(|| Error::invalid_request().data("missing to"))?;
    if to != "active" && to != "suspend" {
        return Err(Error::invalid_request().data("invalid `to` (expected active|suspend)"));
    }
    let index = p.get("index").and_then(|v| v.as_u64()).map(|i| i as usize);
    let q = ctx.queues.update(session_id, |q| {
        let mut item = None;
        for list in [&mut q.active, &mut q.suspend] {
            if let Some(pos) = list.iter().position(|i| i.id == item_id) {
                item = Some(list.remove(pos));
                break;
            }
        }
        if let Some(item) = item {
            let target = if to == "active" { &mut q.active } else { &mut q.suspend };
            let idx = index.unwrap_or(target.len()).min(target.len());
            target.insert(idx, item);
        }
    }).await;
    let exists = { let cur = ctx.queues.get(session_id).await;
        cur.active.iter().chain(&cur.suspend).any(|i| i.id == item_id) };
    if !exists {
        return Err(Error::invalid_request().data("queue item not found"));
    }
    send_queue_update(&cx, session_id, &q);
    let _ = responder.respond(crate::acp_server::snapshot_json(&q));
    Ok(Handled::Yes)
}

/// queue/remove：删除条目。
pub(crate) async fn handle_queue_remove(
    ctx: &StdioContext,
    req: UntypedMessage,
    responder: Responder<serde_json::Value>,
    cx: ConnectionTo<Client>,
) -> Result<Handled<(UntypedMessage, Responder<serde_json::Value>)>, Error> {
    if req.method() != "queue/remove" {
        return Ok(Handled::No { message: (req, responder), retry: false });
    }
    let p = req.params();
    let session_id = p.get("sessionId").and_then(|v| v.as_str())
        .ok_or_else(|| Error::invalid_request().data("missing sessionId"))?;
    let item_id = p.get("itemId").and_then(|v| v.as_str())
        .ok_or_else(|| Error::invalid_request().data("missing itemId"))?;
    let q = ctx.queues.update(session_id, |q| {
        q.active.retain(|i| i.id != item_id);
        q.suspend.retain(|i| i.id != item_id);
    }).await;
    send_queue_update(&cx, session_id, &q);
    let _ = responder.respond(crate::acp_server::snapshot_json(&q));
    Ok(Handled::Yes)
}

/// queue/clear：清空指定列表。
pub(crate) async fn handle_queue_clear(
    ctx: &StdioContext,
    req: UntypedMessage,
    responder: Responder<serde_json::Value>,
    cx: ConnectionTo<Client>,
) -> Result<Handled<(UntypedMessage, Responder<serde_json::Value>)>, Error> {
    if req.method() != "queue/clear" {
        return Ok(Handled::No { message: (req, responder), retry: false });
    }
    let p = req.params();
    let session_id = p.get("sessionId").and_then(|v| v.as_str())
        .ok_or_else(|| Error::invalid_request().data("missing sessionId"))?;
    let list = p.get("list").and_then(|v| v.as_str()).unwrap_or("suspend");
    if list != "active" && list != "suspend" {
        return Err(Error::invalid_request().data("invalid `list` (expected active|suspend)"));
    }
    let q = ctx.queues.update(session_id, |q| {
        if list == "active" { q.active.clear(); } else { q.suspend.clear(); }
    }).await;
    send_queue_update(&cx, session_id, &q);
    let _ = responder.respond(crate::acp_server::snapshot_json(&q));
    Ok(Handled::Yes)
}
```

`queue/run` 在 stdio 侧返回明确错误（stdio 传输无法由服务端自发 prompt——`Responder` 为框架私有，无法伪造请求上下文）：

```rust
/// queue/run：stdio 侧不支持服务端自发 prompt。客户端应自行
/// `queue/get` 取 active 首条 + `session/prompt` 手动执行（首条后由 drain 续跑）。
pub(crate) async fn handle_queue_run(
    _ctx: &StdioContext,
    req: UntypedMessage,
    responder: Responder<serde_json::Value>,
) -> Result<Handled<(UntypedMessage, Responder<serde_json::Value>)>, Error> {
    if req.method() != "queue/run" {
        return Ok(Handled::No { message: (req, responder), retry: false });
    }
    Err(Error::invalid_request()
        .data("queue/run requires an in-process ACP connection (peri web --client)"))
}
```

`session/delete`（stdio `handle_delete`）里 `thread_store.delete_thread` 之后补 `ctx.queues.delete(&session_id).await;`。

- [ ] **Step 3: `mod.rs` 注册 6 个分发**（对齐 `session/delete` 的 `UntypedMessage` 注册模式，逐个注册）

```rust
        // ── queue/* (custom extension：任务队列，双端注册纪律) ──
        .on_receive_request(
            { let ctx = ctx_clone.clone();
              async move |req: agent_client_protocol::UntypedMessage, responder, _cx: ConnectionTo<Client>| {
                session::control::handle_queue_get(&ctx, req, responder).await
            } },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            { let ctx = ctx_clone.clone();
              async move |req: agent_client_protocol::UntypedMessage, responder, cx: ConnectionTo<Client>| {
                session::control::handle_queue_add(&ctx, req, responder, cx).await
            } },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            { let ctx = ctx_clone.clone();
              async move |req: agent_client_protocol::UntypedMessage, responder, cx: ConnectionTo<Client>| {
                session::control::handle_queue_move(&ctx, req, responder, cx).await
            } },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            { let ctx = ctx_clone.clone();
              async move |req: agent_client_protocol::UntypedMessage, responder, cx: ConnectionTo<Client>| {
                session::control::handle_queue_remove(&ctx, req, responder, cx).await
            } },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            { let ctx = ctx_clone.clone();
              async move |req: agent_client_protocol::UntypedMessage, responder, cx: ConnectionTo<Client>| {
                session::control::handle_queue_clear(&ctx, req, responder, cx).await
            } },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            { let ctx = ctx_clone.clone();
              async move |req: agent_client_protocol::UntypedMessage, responder, _cx: ConnectionTo<Client>| {
                session::control::handle_queue_run(&ctx, req, responder).await
            } },
            agent_client_protocol::on_receive_request!(),
        )
```

- [ ] **Step 4: `prompt.rs`（stdio）抽 `spawn_prompt` helper**

把 `handle_prompt` 内"捕获会话数据 + 建 PromptExecParams + tokio::spawn"抽为：

```rust
/// 为 stdio session 发起 prompt（可由 client 请求触发，或 queue drain 自触发）。
/// `responder: None` 表示服务端自发任务（响应无处可发，drain 使用）。
pub(crate) async fn spawn_prompt(
    ctx: &Arc<StdioContext>,
    cx: ConnectionTo<Client>,
    sid: String,
    content: MessageContent,
    responder: Option<Responder<PromptResponse>>,
) {
    // 以下为 handle_prompt 现 body 的"捕获 + spawn"部分（prompt.rs:55-128 原样搬入），
    // 仅两处改动：responder 参数改为 Option；tokio::spawn 闭包内不 move responder（移入 PromptExecParams）。
    // content 直接使用参数（替代原 PromptRequest 转换）；peri_caps 从 ctx.session_manager 读取。
    let (agent_cwd, history, session_start_source, thread_id, frozen) = { /* 原样 */ };
    let history_len = history.len();
    let cancel = AgentCancellationToken::new();
    { /* 原样：写 cancel_token */ }
    let pool_arc = { /* 原样：提取 AgentPool */ };
    tokio::spawn(async move {
        let params = PromptExecParams {
            ctx: Arc::clone(ctx), cx, session_id: SessionId::new(&*sid), sid,
            agent_cwd, content, frozen, history, session_start_source, history_len,
            cancel, pool: pool_arc, thread_id, responder, peri_caps,
        };
        prompt_exec::run(params).await;
    });
}
```

`handle_prompt` 改为：转换 `ContentBlock` → `content` 后，调 `spawn_prompt(ctx, cx, sid, content, Some(responder)).await`。`PromptExecParams.responder` 字段类型改 `Option<Responder<PromptResponse>>`。

- [ ] **Step 5: stdio drain — `prompt_exec.rs`**

`run()` 内两处改动：

1. 末尾响应（prompt_exec.rs:192）`let _ = responder.respond(...)` 改为 `if let Some(responder) = responder { let _ = responder.respond(PromptResponse::new(acp_stop_reason)); }`（`acp_stop_reason` 的计算保持）。

2. `SessionInfoUpdate`（prompt_exec.rs:196）之后加 drain：

```rust
    // ── 队列自动排空（双端一致语义）：EndTurn 成功 → 移除 running 并取下一个；
    //    取消/出错 → running 去标记留 active，不排空。──
    let (stop_reason, ok) = match result.stop_reason {
        executor::PromptStopReason::Cancelled => ("Cancelled".to_string(), false),
        executor::PromptStopReason::MaxTurnRequests => ("MaxTurnRequests".to_string(), false),
        executor::PromptStopReason::EndTurn => ("EndTurn".to_string(), result.ok),
    };
    let next_text = {
        let mut q = ctx.queues.get(&sid).await;
        let next = crate::acp_server::queue::decide_advance(&stop_reason, ok, &mut q);
        let q2 = ctx.queues.update(&sid, |cur| { *cur = q.clone(); }).await;
        send_queue_update(&cx, &sid, &q2);
        next
    };
    if let Some(text) = next_text {
        super::prompt::spawn_prompt(ctx, cx, sid, MessageContent::text(&text), None).await;
    }
```

> 注意：`spawn_prompt` 是 `async` 且内部 `tokio::spawn` 后即返回；drain 在 `run()` 末尾 await 它不阻塞排空。`ctx.queues` 需 `pub(super)` 可见（Step 1 已加）。`send_queue_update` 从 control.rs `pub(super)` 复用（需 import）。

- [ ] **Step 6: 编译 + 全量回归**

- stdio handler 的队列逻辑与进程内 handler 共享 `SessionQueueStore`（Task 1/3 测试已全覆盖 CRUD 与校验路径）；stdio 侧新增代码仅为参数提取 + 错误映射 + 透传，不重复测试。
- 编译验证 `queue/update` 通知 derive（`#[notification(method = "queue/update")]` 宏路径）。

Run: `cargo build -p peri-tui`（编译通过）
Run: `cargo test -p peri-tui --lib`
Expected: 全绿（含 Task 1-5 全部既有测试）

- [ ] **Step 7: Commit**

```bash
git add peri-tui/src/acp_stdio/ peri-tui/src/acp_server/queue.rs
git commit -m "feat(acp): stdio 侧队列方法双端注册 + drain"
```

---

### Task 10: 收尾验证 + 文档

**Files:**
- Modify: `peri-tui/web-static/index.html`（注释），必要时 `docs/`
- Verify: 全量 clippy + 手动 E2E

- [ ] **Step 1: 全量质量门**

Run: `cargo clippy --workspace --all-targets -- -D warnings`
Expected: 通过（零警告）

Run: `cargo test --workspace --doc`
Expected: 通过

Run: `cargo test -p peri-tui --lib`
Expected: 全绿

- [ ] **Step 2: 文档核查（DOC-UPDATE-001）**

- `peri-tui/web-static/index.html` 中队列相关注释已随实现更新。
- 检查 `docs/design/web-client-design.md` / `docs/superpowers/specs/2026-08-11-webui-queue-list-design.md` 与实现一致；不一致处更新 spec 状态（不写回根文件）。

- [ ] **Step 3: 手动 E2E 全流程复验**

按 Task 8 Step 3 的 7 项清单完整走一遍（含刷新/断线重连、多会话隔离、拖拽排序、Ctrl+C、自动排空、运行中入队）。

- [ ] **Step 4: Commit**

```bash
git add -A
git commit -m "docs(web): 队列功能收尾验证与文档核查"
```

---

## Self-Review 记录

**Spec 覆盖核查：**

| Spec 章节 | 对应任务 |
|---|---|
| §3.1 SessionQueue 模型 + 磁盘持久化 | Task 1 |
| §3.2 6 个 ACP 方法（双端） | Task 3（进程内）/ Task 9（stdio） |
| §3.3 `queue/update` 通知 | Task 3（进程内）/ Task 9（stdio） |
| §3.4 自动排空 drain | Task 5（进程内）/ Task 9（stdio） |
| §4.1 右栏上下分区 | Task 6 |
| §4.2 State 与提交分流 | Task 6-7 |
| §4.3 Ctrl+C 语义 | Task 7 |
| §4.4 拖拽排序 + 互移 | Task 6（DnD）/ Task 8（收尾） |
| §4.5 会话切换 / 重连恢复 | Task 6（refreshQueue / onOpen） |
| §5 测试 | 各任务内 |
| §6 `session/delete` 清理 | Task 3 Step 4 / Task 9 |
| 双端注册纪律 | Task 3 + Task 9 |
| 不改 agent 运行时 / 无新前端依赖 | 全程约束 |

**已知取舍（Spec 一致）：** stdio 侧 `queue/run`（服务端自发 prompt）因 `Responder` 框架私有返回明确错误并文档化；stdio 客户端执行首条任务（`queue/get` + `session/prompt`）后，后续任务由 drain 自动续跑。进程内（web 客户端实际路径）为完整实现。
