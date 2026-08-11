# Web 客户端任务队列管理（Queue-List）— 设计

> 日期：2026-08-11
> 状态：已批准（设计评审后直接进入开发）
> 关联：`docs/design/web-client-design.md`、`spec/issues/2026-08-07-webui-session-lifetime-decouple-spec.md`

## 1. 目标

Web 客户端（`peri web --client`，`peri-tui/web-static/index.html`）补齐**完整的任务队列管理**，替换现有单薄的内存 `inputQueue`（输入框上方 chips，断线即丢、Ctrl+C 即清空）。

| # | 需求 | 结论 |
|---|---|---|
| 1 | 右栏分为上下两区：上 = 文件/变更，下 = 队列列表 | 固定比例分区，无分隔条 |
| 2 | 拖拽调整列表位置 | **队列条目拖拽排序**（active 内重排 + suspend↔active 互拖） |
| 3 | Ctrl+C 仅停止当前处理，不影响队列 | 取消后 agent 空闲、队列完整保留 |
| 4 | 队列两状态 active / suspend；任务完成后自动按序取下一个 | 服务端驱动 drain |
| 5 | suspend ↔ active 互相移动 | 拖拽 + 按钮 |
| 6 | 持久存储，断线重连列表还在 | 服务端进程级 + 磁盘 JSON |
| 7 | agent 运行中，新请求入 suspend | 提交时 `State.prompting` 分流 |

## 2. 总体架构

队列**挂在服务端**（`peri-tui` crate 内），前端只经 ACP 读写——遵循 ARC-BOUNDARY-001（不直接驱动 agent 运行时）。

- **作用域**：每会话一个队列（key = session_id，与 `sessions` map 同生命周期）。
- **排空**：服务端驱动。turn 正常完成（`EndTurn`）后自动取 active 下一个执行；取消/出错停止。
- **持久化**：进程级内存 + `~/.peri/queues/{session_id}.json`（懒加载、原子写），扛服务端重启；`session/delete` 同步清理。
- **断线语义**：沿用 decouple spec「断线取消在途 prompt」→ 在跑任务回 active（去 running 标记），重连后用户看到队列、手动 `queue/run` 续跑。

## 3. 服务端

### 3.1 数据模型（新模块 `peri-tui/src/acp_server/queue.rs`）

```rust
pub struct SessionQueue {
    pub active: Vec<QueueItem>,   // 运行队列（有序，按序执行）
    pub suspend: Vec<QueueItem>,  // 挂起队列（有序，不执行）
    pub running: Option<String>,  // 当前在跑 item id（取自 active，成功才移除）
}

pub struct QueueItem {
    pub id: String,        // uuid v4
    pub text: String,      // 任务描述（prompt 内容）
    pub created_at: u64,   // epoch millis
}
```

**存储**：

- `SessionRegistry` 增加 `queues: Arc<tokio::sync::Mutex<HashMap<String, SessionQueue>>>`（进程级，跨连接存活）。
- 磁盘：`~/.peri/queues/{session_id}.json`。`SessionQueueStore` 封装：`load(session_id) -> SessionQueue`（内存 miss 时读盘）、`save(session_id, &SessionQueue)`（tmp 写 + rename 原子替换）。
- 变更时即写盘（每个 RPC / drain 变更后）。

### 3.2 ACP 方法（6 个，进程内 + stdio 双端注册）

| 方法 | 参数 | 返回 | 语义 |
|---|---|---|---|
| `queue/get` | `{sessionId}` | `{active, suspend, running}` | 拉取当前会话队列 |
| `queue/add` | `{sessionId, text, to}` | 完整队列 | 入队（`to`: `"active"`/`"suspend"`；前端只发 suspend） |
| `queue/move` | `{sessionId, itemId, to, index}` | 完整队列 | 跨列表移动 / 列表内重排 |
| `queue/remove` | `{sessionId, itemId}` | 完整队列 | 删除条目 |
| `queue/clear` | `{sessionId, list}` | 完整队列 | 清空指定列表 |
| `queue/run` | `{sessionId}` | `{started: bool, active, suspend, running}` | 空闲时手动触发排空（取 active 第一个执行） |

- 参数校验：缺 `sessionId` → `-32602`；item 不存在 → `-32602`；`to` 非法 → `-32602`。
- 响应统一返回**完整队列快照**（`queue/run` 额外带 `started` 标志；简化前端无脑刷新）。
- 注册位置：进程内 `peri-tui/src/acp_server/requests.rs`（match 分支）；stdio `peri-tui/src/acp_stdio/session/control.rs`（或新增 `queue.rs`）+ `acp_stdio/mod.rs` 分发。

### 3.3 通知 `queue/update`

新增 server-initiated notification：`{sessionId, active, suspend, running}`。

- 触发点：任何队列变更（RPC 生效后、drain 推进/running 切换）。
- 进程内：`transport.send_notification("queue/update", payload)`（模式同 `session/update`，见 `requests.rs:1935`）；stdio：`StdioEventSink` 风格广播。
- 前端订阅 `Acp.on("queue/update", ...)`：当前会话则重渲染面板；非当前会话仅更新缓存。

### 3.4 自动排空（drain）

挂接点：`run_prompt`（`acp_server/prompt.rs`，`result` 就绪、history 持久化之后）+ stdio `prompt_exec::run` 末尾。共享逻辑放 `queue.rs`：

```
fn after_turn(queue, stop_reason, result_ok) -> Option<String>  // 返回下一个要执行的 item text
```

规则：

- **正常完成**（`result.ok && stop_reason == EndTurn`）：移除 running item → 若 active 非空 → 取第一个标记 running，spawn 新 `run_prompt`（递归续跑）。
- **取消**（`Cancelled`）：running item 去标记留在 active，**不排空**（agent 空闲）。
- **出错**（`!result.ok`）：同取消。
- 防重入：drain 仅在 turn 结束处触发一次；spawn 前检查 `state.cancel_token.is_none()`；`prompt_locks` 保证同 session prompt 串行。

**服务端发起 prompt 的渲染**：drain spawn 的 `run_prompt` 无客户端 RPC id → 前端感知来源为 `queue/update`（running 变化），渲染乐观用户气泡（text = item.text），chunk 流照常渲染。

## 4. 前端（`peri-tui/web-static/index.html`）

### 4.1 布局

`#right` 面板 `#right-body` 改为纵向两区：

```
#right-body (flex column)
├─ #right-top (flex:1, min-height:0)   ← 现有 files/changes/diff 面板原样包入
└─ #queue-pane (flex:0 0 auto; 默认高度 200px; 头部可折叠)
   ├─ 头部: 「任务队列」 + 会话指示 + [▶ 开始] [清空] [折叠]
   ├─ 运行中: 只读一行（running != null 时显示任务 text）
   ├─ ACTIVE 列表: 条目 = 文本截断 + [移到挂起] + 拖拽把手
   └─ SUSPEND 列表: 条目 = 文本截断 + [移到运行] + 拖拽把手
```

- CSS：`#queue-pane` 上边框分隔；列表 `overflow-y:auto`；条目 hover 显示操作按钮。
- 折叠态：`#queue-pane.collapsed { height: 头部高度 }`，仅头部可见（状态存 localStorage，与右栏宽度同模式）。

### 4.2 State 与提交分流（req 7）

```js
queue: { active: [], suspend: [], running: null },   // 当前会话队列（服务端事实源）
queuePanelCollapsed: false,
// 删除 inputQueue 及其全部引用（renderInputQueue / sendPrompt 排队 / sendCancel 清空 /
// restoreLastPrompt 清空 / loadSession 清空 / submitPrompt shift 续发）
```

- `sendPrompt()`：`State.prompting` → `Acp.rpc("queue/add", { sessionId, text, to: "suspend" })` + `toast("已加入挂起队列")`；空闲 → `submitPrompt(text)` 直接跑。
- `submitPrompt` 删除「取消则清空 inputQueue」与「shift 续发」逻辑。

### 4.3 Ctrl+C（req 3）

- `sendCancel()` 保持 `session/cancel`；删除 `restoreLastPrompt()` 与 `submitPrompt` cancelled 分支中对 `inputQueue` 的清空。
- 取消后：服务端 running 去标记回 active、发 `queue/update` → 前端 `prompting=false`、running 行消失、条目回到 ACTIVE。用户可点 [▶ 开始] 续跑。

### 4.4 拖拽（req 2/5）

HTML5 Drag & Drop（原生，不引依赖）：

- `draggable` 条目；`dragstart` 记录 `itemId`；列表容器 `dragover` 计算插入 index（`ev.clientY` 与兄弟元素中点比较）。
- `drop` → `Acp.rpc("queue/move", { sessionId, itemId, to, index })` → 用返回快照刷新。
- 两列表互拖（req 5）+ 按钮兜底（[移到运行]/[移到挂起] → `queue/move` 到目标列表末尾）。

### 4.5 会话切换 / 重连（req 6）

- `loadSession`：`queue/get {sessionId}` 渲染该会话队列（同 `refreshChanges` 模式）。
- 重连：队列在服务端不丢；`onopen` → `loadSession` → `queue/get` 恢复。订阅 `queue/update` 实时刷新。
- 运行中任务的乐观渲染：收到 `queue/update` 且 `running` 由 null → id 时置 `prompting=true`、渲染用户气泡；running → null 时 `prompting=false`（agent 空闲）。

### 4.6 状态栏 / 停止按钮联动

- 服务端驱动任务期间，停止按钮与请求标题栏照常生效（`sendCancel` 发 `session/cancel`）。

## 5. 测试

### 服务端（`peri-tui` lib tests）

- `SessionQueueStore`：CRUD、JSON 持久化往返（save→load 一致）、目录不存在自动创建、损坏文件兜底空队列。
- drain 规则：正常完成 → 移除 running + 取下一个；取消 → 保留 + 不排空；出错 → 保留 + 不排空；active 空 → 不排空。
- ACP handler：`queue/add`（suspend/active、缺参）、`queue/move`（跨列表、重排、item 不存在）、`queue/remove`、`queue/clear`、`queue/run`（active 空 → started:false；空闲且有 active → 触发）。
- 双端注册：stdio 侧 handler 单测（对齐既有 `acp_stdio/session/control.rs` 测试模式）。

### 前端

无 JS 测试基建（现状），手动验证清单：
1. 运行中提交新请求 → 入 SUSPEND，队列面板可见。
2. Ctrl+C → 当前停止、队列保留、条目回 ACTIVE。
3. 拖拽重排 ACTIVE；拖入/拖出 SUSPEND。
4. 任务完成自动跑下一个（多条目）。
5. 刷新页面 / 断线重连 → 队列还在。
6. 切换会话 → 显示各自队列。

## 6. 改动范围

- `peri-tui/src/acp_server/queue.rs`（新增：模型 + store + drain 共享逻辑 + 测试）
- `peri-tui/src/acp_server/mod.rs`（`SessionRegistry` 加 `queues` 字段）
- `peri-tui/src/acp_server/requests.rs`（6 个方法注册 + `queue/update` 通知）
- `peri-tui/src/acp_server/prompt.rs`（turn 结束后 drain 挂接）
- `peri-tui/src/acp_server/requests.rs` `session/delete` 分支（清理该会话队列文件）
- `peri-tui/src/acp_stdio/session/control.rs`（stdio 6 方法 + 通知）
- `peri-tui/src/acp_stdio/session/prompt_exec.rs`（stdio drain 挂接）
- `peri-tui/src/acp_stdio/context.rs`（`StdioContext` 加队列存储字段）
- `peri-tui/web-static/index.html`（布局 + 队列面板 + 提交/Ctrl+C/拖拽/重连改动）

**不改**：`peri-agent` / `peri-acp` / `peri-middlewares` 运行时；前端不引新依赖。
