# WebUI 会话生命周期解耦实现 Plan

**状态**：Plan ready（待评审后开工）
**关联 Spec**：`spec/issues/2026-08-07-webui-session-lifetime-decouple-spec.md`
**关联设计**：`docs/design/web-client-design.md`（模式 A in-process）
**创建日期**：2026-08-07
**原则**：零 agent 运行时改动；不改 `AcpTransport` trait 与 mpsc/stdio 传输；stdio 路径（`acp_stdio/`）零接触；`handle_request` / `handle_notification` / `run_prompt` 签名不变。任务边界按"可独立编译 + 可独立验证"划分，每任务末 `cargo test -p peri-tui --lib` 全绿。

## 0. 范围与验收

| 任务 | 交付 |
|---|---|
| T1 | `SessionRegistry`（进程级）+ `run_acp_server` 签名 + post-loop 清理 + TUI/Web 装配（原子） |
| T2 | WS keepalive（`sender_loop` 周期 ping，间隔经 `WebServerState` 注入）+ 集成测试 |
| T3 | 优雅 takeover（cancel → 宽限 → abort 兜底）+ 集成测试 |
| T4 | 断线取消与重连复用回归测试（`test_disconnect_cancels_inflight_prompts`、`test_reconnect_reuses_session_state`） |
| T5 | 文档更新（web/mod.rs 模块 doc、index.html 注释、DOC-UPDATE-001 核查） |

**验收**：`cargo build -p peri-tui` 通过；`cargo clippy --workspace --all-targets -- -D warnings` 通过；现有测试全绿（含 `test_busy_then_takeover_returns_full_session_list`）；T2/T3/T4 新增测试全绿；`peri web --client` 手动验证刷新重连复用会话、在途 prompt 断线即停、接管正常。

## 1. 实现接缝总览（研究结论）

| 接缝 | 位置 | 结论 |
|---|---|---|
| 会话注册表 | `peri-tui/src/acp_server/mod.rs:97` `SharedSessions`、`:107` 局部 `sessions`、`:110-111` 局部 `prompt_locks` | 上提为 `pub(crate) struct SessionRegistry`（Clone/Default），`run_acp_server` 改收 registry 参数 |
| 状态消费方 | `handle_request`（requests.rs:83，收 `&mut HashMap`）、`handle_notification`（notify.rs:18，收 `&HashMap`）、`run_prompt`（prompt.rs:25，收 `&SharedSessions`） | **签名全部不变**，仅由 `run_acp_server` 内部从 registry 取引用 |
| TUI 装配 | `peri-tui/src/launch.rs:253-256` | 创建 `SessionRegistry::default()` 传入 |
| Web 装配 | `peri-tui/src/web/mod.rs:186-195` `WebServerState`、`:285-292` `run_web_server`、`:222-279` `run_acp_ws`、`:262-263` spawn | state 增 `registry` + `ws_ping_interval` 字段；`run_acp_ws` 传 registry；takeover 分支改造 |
| keepalive | `web/mod.rs:94-104` `sender_loop`、`:69-83` `WsAcpTransport::new` | `sender_loop` 改双路 select + 周期 ping；`new` 加 interval 参数（唯一调用点 :262） |
| 测试装配 | `web/mod.rs:446-510`（test_busy_then_takeover 的 config/state 装配）、`:499-503` | 复用装配模式；state 构造补新字段 |
| cancel 语义 | `AgentCancellationToken` = tokio_util CancellationToken（peri-agent/src/agent/mod.rs:34），`session/cancel`（notify.rs:25-33）先例 | 协作式 `cancel()` 可直接复用 |
| 文档事实源 | `web/mod.rs:1-16` 模块 doc、`web-static/index.html:1928-1929` onOpen 注释 | 更新为进程级注册表语义 |

## 2. 任务拆解

---

### Task 1: 进程级 `SessionRegistry` + 装配（原子变更）

**Files:**
- Modify: `peri-tui/src/acp_server/mod.rs`（类型别名、`SessionRegistry`、`run_acp_server` 签名、post-loop 清理、`#[cfg(test)]` 测试辅助）
- Modify: `peri-tui/src/launch.rs`（:12 导入、:253-256 装配）
- Modify: `peri-tui/src/web/mod.rs`（:35 导入、`WebServerState`、`run_web_server`、`run_acp_ws`、tests 装配 :499-503）

**Interfaces:**
- Produces: `pub(crate) struct SessionRegistry { pub(crate) sessions: SharedSessions, pub(crate) prompt_locks: SharedPromptLocks }`（`Clone + Default`）；`pub(crate) type SharedSessions`；`pub(crate) type SharedPromptLocks`；`run_acp_server(transport: Arc<dyn AcpTransport>, cfg: AcpServerConfig, registry: SessionRegistry)`；`#[cfg(test)] pub(crate) fn make_session_state_with_cancel(session_id: &str, token: AgentCancellationToken) -> SessionState`。

- [ ] **Step 1: mod.rs 上提会话注册表**

在 `peri-tui/src/acp_server/mod.rs:97` 处把：

```rust
type SharedSessions = Arc<tokio::sync::Mutex<HashMap<String, SessionState>>>;
```

替换为：

```rust
pub(crate) type SharedSessions = Arc<tokio::sync::Mutex<HashMap<String, SessionState>>>;
pub(crate) type SharedPromptLocks =
    Arc<tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>;

/// 进程级会话注册表：跨连接存活。
///
/// - TUI：`launch.rs` 创建一次（等效进程级）。
/// - Web：`run_web_server` 创建一次存入 `WebServerState`；每个 `/ws/acp` 连接的
///   `run_acp_server` 共享同一实例。WS 断开只销毁该连接的 server task，会话状态
///   （SessionState）与 per-session prompt 串行锁保留，重连 `session/load` 复用。
#[derive(Clone, Default)]
pub(crate) struct SessionRegistry {
    pub(crate) sessions: SharedSessions,
    pub(crate) prompt_locks: SharedPromptLocks,
}
```

- [ ] **Step 2: `run_acp_server` 签名 + 局部绑定**

把 `run_acp_server`（mod.rs:103-107）改为：

```rust
pub async fn run_acp_server(
    transport: Arc<dyn peri_acp::transport::AcpTransport>,
    cfg: AcpServerConfig,
    registry: SessionRegistry,
) {
    // sessions / prompt_locks 由调用方以进程级持有（SessionRegistry），
    // 本函数只借用：连接断开销毁的只是本 task，不销毁会话状态。
    let sessions = registry.sessions;
    let prompt_locks = registry.prompt_locks;
```

删除原 `mod.rs:107` 的 `let sessions: SharedSessions = Arc::new(...)` 与 `:110-111` 的 `prompt_locks` 局部创建。

- [ ] **Step 3: loop 退出清理（防孤儿）**

在 `run_acp_server` 的 `while let Some(msg) = transport.recv().await { ... }` 循环结束后（mod.rs:378 之后、函数结尾 `}` 之前）追加：

```rust
    // ── 连接断开清理：取消所有在途 prompt（协作式）。──
    // 会话状态保留供重连复用；被取消的 prompt 任务自行收尾（写回 partial
    // history、清 cancel_token、释放 transport Arc → 旧 socket 随之关闭）。
    let inflight: Vec<AgentCancellationToken> = {
        let sessions = sessions.lock().await;
        sessions
            .values()
            .filter_map(|s| s.cancel_token.clone())
            .collect()
    };
    if !inflight.is_empty() {
        for token in &inflight {
            token.cancel();
        }
        tracing::info!(count = inflight.len(), "ACP connection closed: cancelled in-flight prompts");
    }
```

`AgentCancellationToken` 已在 mod.rs:22 导入，无需新增。TUI 下此循环退出即进程退出，清理为无害 no-op。

- [ ] **Step 4: `#[cfg(test)]` 会话构造辅助**

在 mod.rs 测试辅助区（可放在 `pub(crate) async fn run_acp_server` 之后）新增：

```rust
/// 测试辅助：构造一个挂有 cancel_token 的 SessionState（T3/T4 测试用）。
#[cfg(test)]
pub(crate) fn make_session_state_with_cancel(
    session_id: &str,
    token: AgentCancellationToken,
) -> SessionState {
    SessionState {
        session_id: session_id.to_string(),
        thread_id: session_id.to_string(),
        cwd: "/tmp".to_string(),
        history: Vec::new(),
        cancel_token: Some(token),
        frozen: None,
        recall_items: Vec::new(),
        agent_pool: peri_acp::session::agent_pool::AgentPool::new(),
        workflow_middleware: None,
        title: None,
        tags: Vec::new(),
    }
}
```

（SessionState 字段为模块私有，web/mod.rs 测试无法直接构造，故经此辅助暴露。）

- [ ] **Step 5: launch.rs 装配**

`peri-tui/src/launch.rs:12` 的导入：

```rust
use crate::acp_server::{AcpServerConfig, run_acp_server};
```

改为：

```rust
use crate::acp_server::{AcpServerConfig, SessionRegistry, run_acp_server};
```

`launch.rs:253-256`：

```rust
            let (client_transport, server_transport) = mpsc_transport_pair();
            tokio::spawn(async move {
                run_acp_server(Arc::new(server_transport), server_config).await;
            });
```

改为：

```rust
            let (client_transport, server_transport) = mpsc_transport_pair();
            let registry = SessionRegistry::default();
            tokio::spawn(async move {
                run_acp_server(Arc::new(server_transport), server_config, registry).await;
            });
```

- [ ] **Step 6: web/mod.rs 装配**

`web/mod.rs:35` 导入：

```rust
use crate::acp_server::{AcpServerConfig, run_acp_server};
```

改为：

```rust
use crate::acp_server::{AcpServerConfig, SessionRegistry, run_acp_server};
```

`WebServerState`（web/mod.rs:186-195）在 `active_conn` 字段后增加：

```rust
    /// 进程级会话注册表：跨连接存活（断线/重连/接管共享）。
    pub registry: SessionRegistry,
```

`run_web_server` 的 state 构造（web/mod.rs:288-292）增加 `registry: SessionRegistry::default(),`。

`run_acp_ws`（web/mod.rs:262-263）：

```rust
    let transport = WsAcpTransport::new(socket);
    let task = tokio::spawn(run_acp_server(Arc::new(transport), config.clone()));
```

改为：

```rust
    let transport = WsAcpTransport::new(socket);
    let task = tokio::spawn(
        run_acp_server(Arc::new(transport), config.clone(), state.registry.clone()),
    );
```

（`WsAcpTransport::new` 的 interval 参数在 T2 加入，本任务不改其签名。）

- [ ] **Step 7: 更新测试装配**

`web/mod.rs` tests 的 `WebServerState` 构造（:499-503）增加字段：

```rust
        let state = WebServerState {
            acp_config: Arc::new(tokio::sync::Mutex::new(Some(acp_config))),
            active_conn: Arc::new(tokio::sync::Mutex::new(None)),
            registry: SessionRegistry::default(),
            pty: peri_web_pty::session_state::SessionState::new(None, None),
        };
```

- [ ] **Step 8: 验证 + 提交**

```bash
cargo build -p peri-tui
cargo test -p peri-tui --lib
```

Expected：编译通过；`test_busy_then_takeover_returns_full_session_list` 等现有测试全绿（T2 会再改 state 字段，届时同步）。

```bash
git add peri-tui/src/acp_server/mod.rs peri-tui/src/launch.rs peri-tui/src/web/mod.rs
git commit -m "refactor(web): lift session state to process-level SessionRegistry"
```

---

### Task 2: WS keepalive（`sender_loop` 周期 ping）

**Files:**
- Modify: `peri-tui/src/web/mod.rs`（`WS_PING_INTERVAL` 常量、`WebServerState.ws_ping_interval`、`WsAcpTransport::new` 签名、`sender_loop`、`run_acp_ws`、`run_web_server`、tests 装配）

**Interfaces:**
- Consumes: Task 1 的 `WebServerState`（新增 `registry` 字段）。
- Produces: `const WS_PING_INTERVAL: std::time::Duration`（30s）；`WebServerState.ws_ping_interval: std::time::Duration`；`WsAcpTransport::new(socket: WebSocket, ping_interval: std::time::Duration)`。

- [ ] **Step 1: 常量与 state 字段**

在 web/mod.rs 模块 doc 之后、`WsAcpTransport` 定义之前新增：

```rust
/// Server-initiated keepalive：对抗代理/NAT 空闲回收。axum 底层 tungstenite
/// 无条件自动回 pong，本 ping 只需让连接在代理侧保持活跃。载荷 < 125B。
const WS_PING_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);
```

`WebServerState`（web/mod.rs:186-195）在 `registry` 字段后增加：

```rust
    /// WS keepalive ping 间隔（生产默认 `WS_PING_INTERVAL`；测试注入短间隔）。
    pub ws_ping_interval: std::time::Duration,
```

`run_web_server` state 构造（:288-292）增加 `ws_ping_interval: WS_PING_INTERVAL,`。

- [ ] **Step 2: `WsAcpTransport::new` 加 interval 参数**

`web/mod.rs:69-83`：

```rust
    pub fn new(socket: WebSocket) -> Self {
        let (sink, stream) = socket.split();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<IncomingMessage>();
        let (outbound_tx, outbound_rx) = tokio::sync::mpsc::unbounded_channel::<WsMessage>();
        let router = RequestRouter::new();
        let reader_task = tokio::spawn(reader_loop(stream, tx, router.clone()));
        let sender_task = tokio::spawn(sender_loop(sink, outbound_rx));
```

改为：

```rust
    pub fn new(socket: WebSocket, ping_interval: std::time::Duration) -> Self {
        let (sink, stream) = socket.split();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<IncomingMessage>();
        let (outbound_tx, outbound_rx) = tokio::sync::mpsc::unbounded_channel::<WsMessage>();
        let router = RequestRouter::new();
        let reader_task = tokio::spawn(reader_loop(stream, tx, router.clone()));
        let sender_task = tokio::spawn(sender_loop(sink, outbound_rx, ping_interval));
```

- [ ] **Step 3: `sender_loop` 双路 select**

`web/mod.rs:94-104`：

```rust
async fn sender_loop(
    mut sink: futures_util::stream::SplitSink<WebSocket, WsMessage>,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<WsMessage>,
) {
    while let Some(msg) = rx.recv().await {
        if sink.send(msg).await.is_err() {
            break; // socket 已关闭
        }
    }
    // sink drop → 写半关闭；后续 send_frame 因 channel 关闭失败
}
```

替换为：

```rust
async fn sender_loop(
    mut sink: futures_util::stream::SplitSink<WebSocket, WsMessage>,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<WsMessage>,
    ping_interval: std::time::Duration,
) {
    let mut ping = tokio::time::interval(ping_interval);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            msg = rx.recv() => {
                let Some(msg) = msg else { break }; // outbound channel 关闭
                if sink.send(msg).await.is_err() {
                    break; // socket 已关闭
                }
            }
            _ = ping.tick() => {
                if sink.send(WsMessage::Ping(vec![])).await.is_err() {
                    break; // socket 已关闭
                }
            }
        }
    }
    // sink drop → 写半关闭；后续 send_frame 因 channel 关闭失败
}
```

- [ ] **Step 4: 更新调用点**

`run_acp_ws`（web/mod.rs:262）改为：

```rust
    let transport = WsAcpTransport::new(socket, state.ws_ping_interval);
```

全仓库确认无其他 `WsAcpTransport::new(` 调用点（预期仅此处）。

- [ ] **Step 5: keepalive 集成测试**

在 web/mod.rs tests 模块新增（复用 `test_busy_then_takeover` 的装配模式，web/mod.rs:446-510；仅 state 构造处把 `ws_ping_interval` 设为 `std::time::Duration::from_millis(100)`，并复制其后的 axum 启动与 `tokio_tungstenite::connect_async` 客户端逻辑）：

```rust
    #[tokio::test]
    async fn test_keepalive_ping_sent() {
        // 装配同 test_busy_then_takeover（:446-510），差异：
        //   state.ws_ping_interval = Duration::from_millis(100)
        //   （生产默认 30s 无法在测试内观测，故注入短间隔）
        // 启动后连接客户端：
        //   let (mut ws, _) = tokio_tungstenite::connect_async(&base).await.unwrap();

        // 在 2s 内应收到至少一个服务端 Ping 帧（tungstenite 客户端会收到
        // Message::Ping 并自动回 pong）。
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut saw_ping = false;
        while std::time::Instant::now() < deadline {
            match tokio::time::timeout(
                std::time::Duration::from_millis(500),
                ws.next(),
            )
            .await
            {
                Ok(Some(Ok(TWsMessage::Ping(_)))) => {
                    saw_ping = true;
                    break;
                }
                Ok(Some(Ok(_))) => continue,
                Ok(Some(Err(_))) | Ok(None) => panic!("ws closed before ping"),
                Err(_) => continue,
            }
        }
        assert!(saw_ping, "应在短窗口内收到服务端 keepalive Ping");
    }
```

- [ ] **Step 6: 验证 + 提交**

```bash
cargo test -p peri-tui --lib web::tests::test_keepalive_ping_sent
cargo test -p peri-tui --lib
```

Expected：新测试 PASS（约 0.1-0.2s）；现有测试全绿。

```bash
git add peri-tui/src/web/mod.rs
git commit -m "feat(web): server-initiated WS keepalive ping (30s default, injectable)"
```

---

### Task 3: 优雅 takeover（cancel → 宽限 → abort 兜底）

**Files:**
- Modify: `peri-tui/src/web/mod.rs`（`TAKEOVER_GRACE` 常量、`run_acp_ws` 的 `None if takeover` 分支、tests 新增）

**Interfaces:**
- Consumes: Task 1 的 `SessionRegistry`（`registry.sessions` 读取）；`AgentCancellationToken`（`peri_agent::agent::AgentCancellationToken`，web/mod.rs 需新增导入）。
- Produces: `const TAKEOVER_GRACE: std::time::Duration`（1s）；takeover 分支在"有在途 prompt 时"最多等待宽限后 abort，"无在途时"立即 abort（行为与现状一致）。

- [ ] **Step 1: 常量与导入**

在 `WS_PING_INTERVAL` 常量旁新增：

```rust
/// takeover 宽限：取消在途 prompt 后等待旧 server 自然退出的窗口，
/// 超时后 abort 兜底。无在途工作时宽限为 0（立即 abort）。
const TAKEOVER_GRACE: std::time::Duration = std::time::Duration::from_secs(1);
```

`use` 区（web/mod.rs:22 附近）新增：

```rust
use peri_agent::agent::AgentCancellationToken;
```

- [ ] **Step 2: 改造 takeover 分支**

`run_acp_ws` 的 `None if takeover` 分支（web/mod.rs:229-245）：

```rust
        None if takeover => {
            // 强行接管：abort 当前活跃连接（其 cleanup 会归还配置槽位），
            // 轮询等待槽位释放后接管。
            // abort 放在循环内执行：覆盖...
```

替换为：

```rust
        None if takeover => {
            tracing::info!("ACP WebSocket takeover requested: cancelling in-flight prompts");
            // 1) 协作式取消在途 prompt：任务收尾后释放 transport Arc → 旧 socket
            //    关闭 → 旧 server 的 recv() 返回 None → 自然退出（保留写回）。
            let inflight: Vec<AgentCancellationToken> = {
                let sessions = state.registry.sessions.lock().await;
                sessions
                    .values()
                    .filter_map(|s| s.cancel_token.clone())
                    .collect()
            };
            for token in &inflight {
                token.cancel();
            }
            tracing::info!(count = inflight.len(), "takeover: cancelled in-flight prompts");

            // 2) 宽限窗口等待旧 server 自然退出；超时后 abort 兜底。
            //    无在途工作时宽限为 0 → 首个循环即 abort（行为与现状一致，无额外延迟）。
            let deadline = std::time::Instant::now()
                + if inflight.is_empty() {
                    std::time::Duration::ZERO
                } else {
                    TAKEOVER_GRACE
                };
            loop {
                {
                    let mut guard = state.active_conn.lock().await;
                    if let Some(handle) = guard.take() {
                        if !handle.is_finished() && std::time::Instant::now() < deadline {
                            *guard = Some(handle); // 还在宽限内：放回继续等
                        } else {
                            if !handle.is_finished() {
                                handle.abort();
                                tracing::warn!(
                                    "takeover: grace expired, aborted old connection"
                                );
                            }
                            // handle 已结束或已 abort → 清空
                        }
                    }
                }
                if let Some(config) = state.acp_config.lock().await.take() {
                    break config;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        }
```

保留原分支中关于 MutexGuard 死锁的注释要点（guard 先绑定到局部变量再 match）。

- [ ] **Step 3: takeover 取消断言测试**

在 web/mod.rs tests 新增（复用 :446-510 装配；state 构造处 `registry` 先用 `SessionRegistry::default()` 并预置带 token 的会话）：

```rust
    #[tokio::test]
    async fn test_takeover_cancels_inflight_prompt() {
        // 装配同 test_busy_then_takeover（:446-510），差异：
        //   - state.registry 预置一个挂有 cancel_token 的会话：
        //       use crate::acp_server::{make_session_state_with_cancel, SessionRegistry};
        //       let token = AgentCancellationToken::new();
        //       let registry = SessionRegistry::default();
        //       registry.sessions.lock().await.insert(
        //           "seed-sid".into(),
        //           make_session_state_with_cancel("seed-sid", token.clone()),
        //       );
        //       state.registry = registry;
        //   - ws_ping_interval 用默认 WS_PING_INTERVAL

        // 客户端 A 正常连接（占用槽位）；客户端 B 以 ?takeover=1 接管。
        // 断言：
        //   - 接管成功后 B 的 session/list 返回完整列表（同现有 takeover 断言）
        //   - token.is_cancelled() == true（在途 prompt 被协作式取消，而非孤儿化）
    }
```

注：该测试含 1s 宽限等待（预置 token 使 `inflight` 非空），运行约 1s，属预期。

- [ ] **Step 4: 验证 + 提交**

```bash
cargo test -p peri-tui --lib web::tests::test_takeover_cancels_inflight_prompt
cargo test -p peri-tui --lib web::tests::test_busy_then_takeover_returns_full_session_list
cargo test -p peri-tui --lib
```

Expected：两者均 PASS；现有测试全绿。

```bash
git add peri-tui/src/web/mod.rs
git commit -m "fix(web): graceful takeover — cancel in-flight prompts before abort"
```

---

### Task 4: 断线取消 + 重连复用回归测试

**Files:**
- Modify: `peri-tui/src/web/mod.rs`（tests 新增两个测试）

**Interfaces:**
- Consumes: Task 1 的 `SessionRegistry` / `make_session_state_with_cancel` / `run_acp_server`；`ClosedTransport` stub（本任务内定义）。

- [ ] **Step 1: `test_disconnect_cancels_inflight_prompts`（白盒）**

在 web/mod.rs tests 新增。测试内定义最小传输 stub（`recv()` 立即返回 None，模拟已断开的连接）：

```rust
    struct ClosedTransport;

    #[async_trait::async_trait]
    impl peri_acp::transport::AcpTransport for ClosedTransport {
        async fn send_request(
            &self,
            _method: &str,
            _params: serde_json::Value,
        ) -> Result<serde_json::Value, peri_acp::transport::types::AcpError> {
            Err(peri_acp::transport::types::AcpError::new(
                -32000,
                "closed",
            ))
        }
        async fn send_notification(
            &self,
            _method: &str,
            _params: serde_json::Value,
        ) -> Result<(), peri_acp::transport::types::AcpError> {
            Ok(())
        }
        async fn recv(&self) -> Option<peri_acp::transport::types::IncomingMessage> {
            None // 立即断开 → run_acp_server 循环退出
        }
        async fn send_response(
            &self,
            _id: peri_acp::transport::types::RequestId,
            _result: Result<serde_json::Value, peri_acp::transport::types::AcpError>,
        ) -> Result<(), peri_acp::transport::types::AcpError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_disconnect_cancels_inflight_prompts() {
        // 装配 AcpServerConfig 同 test_busy_then_takeover（:446-496）。
        // registry 预置挂 token 的会话（同 T3 Step 3 的 make_session_state_with_cancel）。
        // 关键构造：
        //   let token = AgentCancellationToken::new();
        //   registry.sessions.lock().await.insert(
        //       "seed-sid".into(),
        //       make_session_state_with_cancel("seed-sid", token.clone()),
        //   );

        // 直接驱动 run_acp_server（不经 HTTP）：
        //   run_acp_server(Arc::new(ClosedTransport), acp_config, registry.clone()).await;

        // 断言：
        //   - token.is_cancelled() == true（断线清理取消了在途 prompt）
        //   - registry.sessions 仍含 "seed-sid"（会话状态保留供重连复用）
        assert!(token.is_cancelled());
        assert!(registry.sessions.lock().await.contains_key("seed-sid"));
    }
```

- [ ] **Step 2: `test_reconnect_reuses_session_state`（集成）**

在 web/mod.rs tests 新增（复用 :446-510 装配 + axum 启动；`ws_ping_interval` 用默认）：

```rust
    #[tokio::test]
    async fn test_reconnect_reuses_session_state() {
        // 装配同 test_busy_then_takeover（:446-510）；额外把 state 绑成可观测句柄：
        //   let state = Arc::new(state);
        //   let app = Router::new().route("/ws/acp", get(handle_ws_acp)).with_state(state.clone());
        //   ... axum::serve(listener, app) ...

        // 1) 客户端 A：session/new {cwd:"/tmp"} → 取 sid
        // 2) 断开 A（drop ws_a）—— 模拟刷新/断线
        // 3) 白盒断言：state.registry.sessions 仍含 sid（会话态未被连接销毁）
        //    assert!(state.registry.sessions.lock().await.contains_key(&sid));
        // 4) 客户端 A2 重连：session/load {sessionId: sid} → 成功且不回退为新建
        //    （load 返回的 SessionInfo.sessionId == sid；消息视图经 replay 恢复）
        // 5) 断言 A2 连接期间 registry 仍只有这一个 sid（未因重连新建重复会话）
    }
```

注：`session/new` 需真实 provider 装配（`LlmProvider::from_config`，同 :468）；本测试不发起 `session/prompt`（无 LLM 调用）。

- [ ] **Step 3: 验证 + 提交**

```bash
cargo test -p peri-tui --lib web::tests::test_disconnect_cancels_inflight_prompts
cargo test -p peri-tui --lib web::tests::test_reconnect_reuses_session_state
cargo test -p peri-tui --lib
```

Expected：全部 PASS；现有测试全绿。

```bash
git add peri-tui/src/web/mod.rs
git commit -m "test(web): disconnect cancels in-flight prompts; reconnect reuses session state"
```

---

### Task 5: 文档更新

**Files:**
- Modify: `peri-tui/src/web/mod.rs`（模块 doc :1-16）
- Modify: `peri-tui/web-static/index.html`（:1928-1929 注释）

- [ ] **Step 1: 模块 doc**

`web/mod.rs:1-16` 模块 doc 中关于"单连接槽位 + 连接关闭后归还 + 前端 3s 自动重连"的描述，追加会话状态层级说明：

```rust
//! 会话状态生命周期：`SessionRegistry`（进程级，见 `acp_server`）跨连接存活。
//! WS 断开只销毁本连接的 server task 与传输层；会话运行态（history / agent_pool /
//! workflow_middleware）保留，前端 3s 自动重连后 `session/load` 复用同一份状态。
//! 断线/接管时在途 prompt 被协作式取消（见 `run_acp_server` 收尾清理与 takeover 分支）。
```

- [ ] **Step 2: index.html 注释**

`web-static/index.html:1928-1929`：

```js
      // 重连后的会话连续性：服务端 session map 是 per-connection（断线即清空），
      // 若此前有活跃会话则重新 session/load 以恢复消息视图。
```

改为：

```js
      // 重连后的会话连续性：服务端 SessionRegistry 为进程级（断线不清空），
      // 重连后 session/load 复用同一份会话状态并恢复消息视图。
```

- [ ] **Step 3: DOC-UPDATE-001 核查 + 提交**

```bash
grep -rn "per-connection\|断线即清空\|per connection" docs/ peri-tui/src/web/ peri-tui/web-static/ spec/global/ 2>/dev/null
```

核查结果预期：仅上述已更新的两处命中（`docs/design/web-client-design.md` 无 per-connection 会话主张，已核实）。根 CLAUDE.md 路由不变。

```bash
cargo clippy --workspace --all-targets -- -D warnings
git add peri-tui/src/web/mod.rs peri-tui/web-static/index.html
git commit -m "docs(web): session state is process-level; update stale per-connection comments"
```

## 3. 自检清单

- 签名一致性：`run_acp_server` 三参数（transport / cfg / registry）在 T1 一步到位；T2/T3 不触碰 `handle_request` / `run_prompt`。
- 测试装配漂移：`WebServerState` 字段在 T1（registry）、T2（ws_ping_interval）两次增加，两处构造点（run_web_server :288-292、tests :499-503）同步更新。
- 行为回归：`test_busy_then_takeover` 在 T3 后仍零宽限路径（该测试无在途 prompt），断言不变。
