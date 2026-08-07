# WebUI 会话生命周期解耦（断线保活）Spec

**状态**：Spec ready（研究结论 + 方案决策，待评审后开工）
**关联设计**：`docs/design/web-client-design.md`（模式 A in-process）
**关联 Plan**：`spec/issues/2026-08-07-webui-session-lifetime-decouple-plan.md`
**调研报告**：`.peri/plans/acp-server-sessions-inventory.md`、`.peri/plans/webui-session-reconnect-research.md`、`.peri/plans/ws-keepalive-cancel-investigation.md`
**创建日期**：2026-08-07
**原则**：零 agent 运行时改动；不改 `AcpTransport` trait 与 mpsc/stdio 传输实现；stdio 路径（`acp_stdio/` 已是进程级）不动；Web 连接只作为传输层，断线不销毁会话状态。

## 0. 结论速览

WebUI（`peri web --client`）会话易中断的根因：**ACP server（`run_acp_server`）以函数局部变量持有会话状态，且 Web 模式下每个 `/ws/acp` 连接都 spawn 一个该 server**。WS 一断 → `transport.recv()` 返回 None → server task 退出 → 局部 `sessions: HashMap<String, SessionState>` 随任务 drop → 会话运行态（history / frozen / agent_pool / workflow_middleware / cancel_token）全部销毁。TUI 用 mpsc 传输、server 在进程启动时 spawn 一次，因此会话等效进程级，无此问题。

方案（4 项，按依赖顺序）：

1. **状态上提（根治）**：`sessions` + `prompt_locks` 从 `run_acp_server` 局部提升为进程级 `SessionRegistry`。TUI 在 launch 创建一次，Web 在 `run_web_server` 创建一次并存入 `WebServerState`。断线只断传输层，重连后 `session/load` 复用同一份会话运行态。
2. **断线取消在途 prompt（防孤儿）**：server loop 因连接断开退出时，取消所有在途 prompt（协作式 `cancel_token.cancel()`），避免 LLM 任务继续空转。
3. **WS keepalive（防代理回收）**：`sender_loop` 周期性发送 server-initiated ping（默认 30s），对抗代理/NAT 空闲连接回收。
4. **优雅 takeover（替代硬 abort）**：接管时先取消在途 prompt，宽限等待旧 server 自然退出，超时才 abort 兜底。

**行为变化**：断线时在途 prompt 会被取消；其 partial 历史仍按现有 `run_prompt` 写回逻辑持久化，重连 `session/load` 后可见。这与当前"断线即丢 + 孤儿任务"相比是明确改进。

## 1. 问题陈述

用户报障：WebUI 会话很容易中断，TUI 会话可长时间运行。根因差异定位如下。

| 维度 | TUI | Web |
|---|---|---|
| 传输 | 进程内 mpsc channel | WS over HTTP |
| `run_acp_server` 实例 | 1（进程启动时，launch.rs:255） | 每 `/ws/acp` 连接 1 个（web/mod.rs:263） |
| 会话状态级别 | 进程级（等效） | **连接级** |
| 断线/网络抖动 | 不存在 | 每次断线销毁全部会话态 |

会话状态现状分三层：

- **① 运行时核心态 `SessionState`**（`history` / `frozen` / `agent_pool` / `workflow_middleware` / `recall_items` / `cancel_token` / `title` / `tags`）——`run_acp_server` 局部 `HashMap`（acp_server/mod.rs:107）。TUI = 进程级；**Web = 连接级**。这是驱动 prompt 的重状态。
- **② 注册/共享态 `AcpSession`**（`v2_session` / `active_agents` / `goal_state` / `cron_bridge` / `background_registry`）——`SessionManager` 的 `DashMap`（peri-acp/src/session/mod.rs:108），挂 `AcpServerConfig.session_manager`（acp_server/mod.rs:92），进程级，Web 断线不丢。仅承担 subagent 注册 / goal_state / cascade cancel 等旁路职责。
- **③ 持久态**（thread transcript）——`ThreadStore` 落盘（`~/.peri/threads/threads.db`，message_id 幂等追加），可 `session/load` 恢复。

关键错配：**最重、驱动运行的 ① 恰好绑定在连接生命周期上**；跨连接存活的 ② 却只承载旁路职责。本方案把 ① 提升到 ② 同级（进程级）。

## 2. 现状分析（研究结论）

### 2.1 状态持有与传递链

`run_acp_server`（acp_server/mod.rs:103）持有两处函数局部状态：`sessions`（:107）与 `prompt_locks`（:110-111，per-session prompt 串行锁）。传递链：

- `session/prompt` 分支：`sessions.clone()` 进 spawn 闭包（:119）→ `run_prompt(params, &sessions, ...)`（:168）→ 内部 lock 读字段、`mem::take(recall_items)`（prompt.rs:81-94）、执行后 lock 写回 history / recall_items / 清 cancel_token（prompt.rs:203-296）→ 主循环外恢复 `agent_pool`（mod.rs:351-356）。prompt task 为 detached spawn（:164），`JoinHandle` 丢弃。
- 非 prompt 请求：lock 后 `handle_request(..., &mut sessions, &transport)`（mod.rs:363-367）。
- 通知：lock 后 `handle_notification(..., &sessions, &cfg)`（mod.rs:370-373）。

`run_acp_server` 退出时**零清理**——在途 prompt task 带着 `sessions`/`transport` 的 Arc clone 继续跑，成为孤儿（见 §2.3）。

### 2.2 断线触发链路

Web 路径 `run_acp_ws`（web/mod.rs:222）每个连接 spawn `run_acp_server`。WS 断开 → `reader_loop` 的 `stream.next()` 返回 Err/Close → break → `tx` drop（web/mod.rs:130 注释"tx 在此 drop → recv() 返回 None → run_acp_server 退出"）→ server task 退出 → 局部 `sessions` 销毁。任何能弄断 WS 的因素都会"中断会话"：代理/NAT 空闲回收（无 keepalive，`reader_loop` 对 Ping/Pong 直接忽略，web/mod.rs:127）、浏览器 tab 节流/休眠、刷新页面、takeover 的 `handle.abort()` 硬杀（web/mod.rs:236-245）。

注：axum 0.7.9 底层 tungstenite 0.24 **无条件自动回 pong**，浏览器 ping 不会因服务端不处理而超时；缺的是 server-initiated ping 保持代理侧连接活跃。

### 2.3 前端重连现状（已具备复用基础）

前端 `onclose`（web-static/index.html:350-366）reject 所有在途 RPC、重置流式状态、3s 自动重连；`onopen`（:1925-1932）**re-load 而非 re-create**：`refreshSessions` → `if (State.currentId) loadSession(State.currentId, State.currentCwd)`，即走 `session/load`。`session/load`（requests.rs:290-387）完全从 `thread_store` 重建 SessionState，且"仅填充空字段"（requests.rs:314-323）——若会话仍存在于进程级注册表，则保留内存态（agent_pool / workflow_middleware），只从盘上补历史。**因此前端无需功能性改动，只需把服务端"断线即清空"的事实源改掉。**

### 2.4 cancel 架构（协作式，可安全用于优雅收尾）

`AgentCancellationToken` = `tokio_util::sync::CancellationToken`（peri-agent/src/agent/mod.rs:34）。`cancel()` 同步、非阻塞、协作式。`session/cancel` 通知（notify.rs:25-33）仅调 `token.cancel()` 不删会话。`run_react_loop` 每轮检查 `turn.is_cancelled()`（stages/mod.rs:586-590）、空闲 select 等 cancel（:639-656）、LLM 流 select 等 cancel（peri-model/src/protocol/model.rs:188-192）→ `Interrupted` → 级联取消子 agent → `PromptStopReason::Cancelled`。`run_prompt` 结束写回时会清 `cancel_token`（prompt.rs:294）。

## 3. 目标与非目标

**目标**

- G1：Web 断线（刷新/网络抖动/代理回收/休眠唤醒）后，3s 自动重连复用同一份会话运行态，无需 `session/new`。
- G2：断线/接管时在途 prompt 不再孤儿化——被协作式 cancel，partial 历史持久化可见。
- G3：WS 空闲连接不被代理/NAT 静默回收（keepalive）。
- G4：接管时优雅收尾，不硬杀在途工作；无在途工作时接管无额外延迟。
- G5：TUI 与 stdio 行为完全不变。

**非目标**

- 不做 Option B（server 常驻 + transport rebind：断线宽限窗口内不 cancel、重连后继续同一轮 prompt）——见 §4.3。
- 不统一 `SessionState`（acp_server 路径）与 `SessionInfo`（acp_stdio 路径）两套会话实现。
- 不做会话内存态换出/GC（会话仍由 `session/close` 显式回收，与 TUI 一致）。
- 不改变 busy/takeover 的单连接模型。

## 4. 方案决策

### 4.1 备选方案

- **Option A（选定）：进程级 `SessionRegistry` + 断线取消在途 prompt。**
  `sessions` / `prompt_locks` 上提到进程级容器；`run_acp_server` 改收 registry 参数；loop 退出清理在途 prompt；keepalive 与优雅 takeover 作为加固项。
- **Option B：server 常驻 + transport rebind。**
  Web 模式下 server task 进程级常驻，传输层换成可换绑的 WS transport：断线不退出 loop，重连时把新 socket 绑进同一 transport，在途 prompt 继续交付。理论上 UX 最佳（短暂抖动不 cancel），但需新增"可换绑传输"类型、处理新旧 socket 交接竞态、改动 `recv()` 语义，侵入面大。

### 4.2 选定理由

- Option A 直接命中根因（状态生命周期绑定），改动面收敛：`handle_request` / `handle_notification` / `run_prompt` 签名**全部不变**（它们收 `&mut HashMap` / `&SharedSessions`，由 `run_acp_server` 内部 lock 后传入）；`AcpTransport` trait 与 mpsc/stdio 传输不动；stdio 路径零接触。
- 与仓库"零核心机制改动、复用现有内部函数"的既有原则一致（同 webui-phase1-plan 原则）。
- 断线 cancel 在途 prompt 是明确的资源浪费止损，且与现有协作式 cancel 架构完全契合。

### 4.3 权衡与未来工作

- 短暂网络抖动会 cancel 在途 prompt（与"继续这一轮"相比）。partial 历史已持久化，重连后 `session/load` 可见，用户可重发。若后续需要"抖动不 cancel"，再演进为 Option B（transport rebind），本方案的 `SessionRegistry` 是其前置。
- `SessionRegistry` 与 `SessionManager`（②）各自独立：前者管 acp_server 路径的 `SessionState`，后者管 `AcpSession`。不合并（数据模型差异大、合并即触碰 agent 运行时）。

## 5. 详细设计

### 5.1 状态上提：`SessionRegistry`（根治项）

**新增**（`peri-tui/src/acp_server/mod.rs`）：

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

**`run_acp_server` 签名**（acp_server/mod.rs:103）：新增 `registry: SessionRegistry` 参数，删除 :107 与 :110-111 的局部创建，改为 `let sessions = registry.sessions; let prompt_locks = registry.prompt_locks;` 局部绑定。`handle_request` / `handle_notification` / `run_prompt` 的调用处与签名不变。

**装配点**：

- TUI `launch.rs:253-256`：`let registry = SessionRegistry::default();` 传入 `run_acp_server`。
- Web `run_web_server`（web/mod.rs:285-292）：`WebServerState` 增加 `pub registry: SessionRegistry` 字段，构造时 `SessionRegistry::default()`。
- `run_acp_ws`（web/mod.rs:262-263）：`run_acp_server(Arc::new(transport), config.clone(), state.registry.clone())`。
- 测试装配：web/mod.rs:499-503 的 `WebServerState { ... }` 补 `registry` 字段。

### 5.2 断线清理：取消在途 prompt（防孤儿）

`run_acp_server` 的 `while let Some(msg) = transport.recv().await` 循环退出后追加清理：

```rust
// 连接断开：取消所有在途 prompt（协作式）。会话状态保留供重连复用；
// 被取消的 prompt 任务会自行收尾（写回 partial history、释放 transport Arc）。
let inflight: Vec<AgentCancellationToken> = {
    let sessions = sessions.lock().await;
    sessions.values().filter_map(|s| s.cancel_token.clone()).collect()
};
if !inflight.is_empty() {
    for token in &inflight {
        token.cancel();
    }
    tracing::info!(count = inflight.len(), "ACP connection closed: cancelled in-flight prompts");
}
```

TUI 下该循环退出即进程退出（mpsc client 只在关闭时 drop），清理为无害 no-op。被取消的 prompt 任务随后走 `run_prompt` 写回（prompt.rs:203-296），清空 `cancel_token`（:294）——因为注册表存活，写回目标仍在。

### 5.3 WS keepalive（加固项）

`sender_loop`（web/mod.rs:94-104）改为"消息 + 周期 ping"双路 select。ping 间隔作为 `WebServerState` 字段注入（生产默认 30s，测试注入短间隔），经 `WsAcpTransport::new(socket, ping_interval)` 传入：

```rust
/// Server-initiated keepalive：对抗代理/NAT 空闲回收。axum 自动回 pong，
/// 本 ping 仅需保持连接在代理侧活跃。载荷 < 125B。
const WS_PING_INTERVAL: Duration = Duration::from_secs(30);

async fn sender_loop(
    mut sink: futures_util::stream::SplitSink<WebSocket, WsMessage>,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<WsMessage>,
    ping_interval: Duration,
) {
    let mut ping = tokio::time::interval(ping_interval);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            msg = rx.recv() => {
                let Some(msg) = msg else { break }; // channel 关闭
                if sink.send(msg).await.is_err() { break; } // socket 已关闭
            }
            _ = ping.tick() => {
                if sink.send(WsMessage::Ping(vec![])).await.is_err() { break; }
            }
        }
    }
    // sink drop → 写半关闭
}
```

`reader_loop` 的 `Ok(WsMessage::Ping(_)) | Ok(WsMessage::Pong(_)) => {}` 保持原样（tungstenite 自动回 pong，收到客户端 pong 无需处理）。

### 5.4 优雅 takeover（加固项）

`run_acp_ws` 的 `None if takeover` 分支（web/mod.rs:229-245）改为"cancel → 宽限等待 → abort 兜底"：

```rust
None if takeover => {
    // 1) 协作式取消在途 prompt：任务收尾后释放 transport Arc → 旧 socket 关闭
    //    → 旧 server 的 recv() 返回 None → 自然退出（避免硬杀丢写回）。
    let inflight: Vec<AgentCancellationToken> = {
        let sessions = state.registry.sessions.lock().await;
        sessions.values().filter_map(|s| s.cancel_token.clone()).collect()
    };
    for token in &inflight { token.cancel(); }
    tracing::info!(count = inflight.len(), "ACP takeover: cancelled in-flight prompts");

    // 2) 宽限窗口等待旧 server 自然退出；无在途工作时宽限为 0（立即 abort，无额外延迟）。
    let deadline = std::time::Instant::now()
        + if inflight.is_empty() { Duration::ZERO } else { TAKEOVER_GRACE };
    loop {
        {
            let mut guard = state.active_conn.lock().await;
            if let Some(handle) = guard.take() {
                if !handle.is_finished() && std::time::Instant::now() < deadline {
                    *guard = Some(handle); // 还在宽限内：放回继续等
                } else {
                    if !handle.is_finished() {
                        handle.abort();
                        tracing::warn!("takeover: grace expired, aborted old connection");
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

常量 `TAKEOVER_GRACE: Duration = Duration::from_secs(1)`。旧 server 自然退出后其 `run_acp_ws` 清理会归还配置槽位（:276-278）并清空 `active_conn`，与本分支的轮询衔接。

### 5.5 前端

无功能性改动。仅更新两处过时注释（见 §6 文档更新）：`onOpen` 中"服务端 session map 是 per-connection（断线即清空）"（web-static/index.html:1928-1929）与 `web/mod.rs` 模块头对单连接模型的描述。

## 6. 影响面

| 文件 | 改动 | 测试影响 |
|---|---|---|
| `peri-tui/src/acp_server/mod.rs` | `SessionRegistry` 类型、`run_acp_server` 签名 + 参数、post-loop 清理 | 无签名级测试破坏（`handle_request` 等不变） |
| `peri-tui/src/launch.rs:253-256` | 创建并传入 registry | 编译适配 |
| `peri-tui/src/web/mod.rs` | `WebServerState` 加 `registry` + `ws_ping_interval`；`run_web_server` 构造；`run_acp_ws` 传参 + takeover 分支；`WsAcpTransport::new` 加 ping 参数；`sender_loop` 改 select | :499-503 测试装配补字段；takeover 集成测试行为保持（无在途时 0 宽限） |
| `peri-tui/src/acp_server/prompt.rs` | 无（签名不变） | 无 |
| `peri-tui/src/acp_server/notify.rs` | 无 | 无 |
| `peri-acp/src/transport/mpsc.rs`、`stdio.rs` | 无 | 无 |
| `peri-tui/web-static/index.html` | 仅注释更新 | 无 |

## 7. 风险与权衡

- **断线 cancel 在途 prompt**：网络抖动导致 5 分钟任务被取消。partial 历史已持久化，用户可重发。若不可接受，演进 Option B（§4.3）。
- **takeover 宽限等待**：有在途工作时接管最长延迟 1s（之后 abort 兜底）；无在途时零延迟（行为与现状一致）。
- **会话内存不再随断线释放**：与 TUI 相同语义，由 `session/close` 回收；Web 会话积累不再自动清空，注意长跑服务的内存增长（与 TUI 一致的已知特性）。
- **keepalive 误判**：只发 ping 不设 pong 超时判死（避免移动端误杀），代理回收风险已大幅降低，残余风险可接受。

## 8. 验收标准

1. `cargo build -p peri-tui` 通过；`cargo clippy --workspace --all-targets -- -D warnings` 通过。
2. 现有测试全绿（含 `test_busy_then_takeover_returns_full_session_list`）。
3. 新增测试全绿：
   - `test_keepalive_ping_sent`：注入 100ms 间隔，客户端在短窗口内收到 Ping 帧。
   - `test_takeover_cancels_inflight_prompt`：预置带 cancel_token 的会话，takeover 后 token 已 cancel。
   - `test_disconnect_cancels_inflight_prompts`：`run_acp_server` 循环退出后，注册表中在途 token 已 cancel。
   - `test_reconnect_reuses_session_state`：断开后注册表仍含原会话（无需 `session/new`，`session/load` 复用）。
4. 手动验证：`peri web --client` 启动，浏览器建会话 → 发起长 prompt → 刷新页面 → 3s 重连后 `session/load` 恢复消息视图、在途 prompt 已停、`session/busy`/takeover 流程正常。
