# Web 工作目录切换设计

> 版本：v1.0 | 日期：2026-08-07
> 关联模块：`peri-tui/src/web/mod.rs`、`peri-tui/src/acp_server/requests.rs`、`peri-tui/src/acp_stdio/init.rs`、`peri-tui/web-static/index.html`
> 关联设计：`docs/design/web-client-design.md`

## 1. 背景与目标

### 1.1 现状

当前 Web 客户端（`peri web --client`）是**目录级（进程级绑定）**的：

- `main.rs:494` 以 `std::env::current_dir()` 为启动目录调用 `run_web_server(cwd, ...)`。
- 该 `cwd` 驱动 `init_stdio_context(cwd)` 构建整套 ACP 运行时：MCP 池、插件、项目 hooks、skill roots、frozen data（`acp_stdio/init.rs:22`）。
- 前端虽有 workspace 下拉（`session/list_workspaces` 按 cwd 去重）且 `session/new` 接受 cwd 参数，但**切换下拉只改文件读取目录，不重建 MCP/插件/hooks 等运行时**——运行时基础设施仍绑定启动目录。

### 1.2 目标

支持一个服务端程序（Web 客户端服务）：

1. 以当前目录为 base，可导航 `..`（父目录）或子目录选择指定目录。
2. 在指定目录下运行 peri（重建该目录的完整运行时）。
3. 支持切换目录运行。

### 1.3 非目标

- 多目录并存并发运行（Model B / 子进程隔离）。
- 白名单限制可打开目录。
- PTY 终端跟随目录切换（Phase 1 不做）。

## 2. 设计决策

### 2.1 运行模型：Model A —— 单活跃目录，切换即重建

- 任一时刻只服务一个活跃目录。
- 切换 = 用新 cwd 重建 `AcpServerConfig`（`build_web_acp_config`），旧目录内存运行时销毁。
- 会话持久化天然免费：thread store 是全局 sqlite（`~/.peri/threads/threads.db`，`peri-agent/src/thread/sqlite_store.rs:63`），session 记录带 `cwd` 列；重新打开旧目录时 `session/list` 自动恢复历史会话。

### 2.2 切换机制：重建 config + 重连

不改运行中连接的内部状态（避免状态撕裂），而是：

1. `workspace/open` 处理期间构建新 config。
2. 新 config 写入 `WebServerState.acp_config` 槽位。
3. 响应 `{ok:true, reconnect:true}`，前端收到后 `ws.close()`。
4. 前端 `onclose → 3s 自动重连`（或手动 `connect()`），新连接从槽位取新 config 运行。

复用现有能力：`SessionRegistry::cancel_all_inflight()`（takeover 已用）、前端 onclose 自动重连（`index.html:374`）、`session/load` 会话连续性（`index.html:921`）。

### 2.3 关键修复：归还 config 不再无条件覆盖槽位

`run_acp_ws` 断开清理（`web/mod.rs:381`）目前无条件 `*state.acp_config.lock().await = Some(config)`，会抹掉 `workspace/open` 刚写入的新 config。改为：**仅当槽位为空且本连接生命周期内未发生切换（`workspace_gen` 代数未变）时才归还**。

## 3. 接口设计

### 3.1 新增 ACP 方法：`workspace/list_dirs`

```
请求: { id, method: "workspace/list_dirs", params: { path?: string } }
响应: {
  "current": "/abs/current/dir",
  "parent": "/abs/parent/dir" | null,   // 根目录为 null
  "dirs": [{ "name": "src", "path": "/abs/current/dir/src" }]
}
```

- `path` 省略 = 当前活跃目录；相对路径相对活跃目录解析。
- 目录导航范围：从活跃目录向上到根、向下任意子目录。
- 目录列举复用 `list_files_structured` 的 ignore/隐藏目录过滤语义（只返回 `is_dir` 条目）。
- 注册纪律：进程内 `acp_server/requests.rs` + stdio `acp_stdio` 双端注册（`docs/design/web-client-design.md` §1.3）。

### 3.2 新增 ACP 方法：`workspace/open`

```
请求: { id, method: "workspace/open", params: { cwd: "/abs/path" } }
响应: { "ok": true, "cwd": "/abs/path", "reconnect": true }
错误: { code: -32602, message: "directory not found: ..." }   // 目录不存在/非目录
```

处理流程：

1. 校验 `cwd` 存在且是目录；规范化路径。失败返回错误，不切换。
2. `registry.cancel_all_inflight().await` 协作式取消在途 prompt。
3. `build_web_acp_config(new_cwd).await` 重建运行时（失败返回错误，不切换）。
4. 新 config 写入 `WebServerState.acp_config` 槽位；`workspace_gen` 代数 +1。
5. 响应 `{ok, cwd, reconnect:true}`（连接关闭由前端发起：前端收到响应后 `ws.close()`）。
6. 前端 `onclose → 自动重连`（`index.html:374`）恢复连接；重连成功后 `refreshState()` 拉取新工作区会话列表。

### 3.3 `session/new` 的 cwd 语义

Model A 下单活跃目录：`session/new` 的 cwd 参数由服务端**强制为当前活跃目录**（忽略前端传值），保证 MCP/插件/hooks 与 session cwd 一致。

## 4. 组件改动

| 组件 | 改动 |
|---|---|
| `peri-tui/src/acp_server/mod.rs` | `AcpServerConfig` 新增 `active_cwd`/`workspace_switch` 字段；定义 `WorkspaceSwitch` trait |
| `peri-tui/src/acp_server/requests.rs` | 新增 `workspace/list_dirs`、`workspace/open` 分支（进程内注册）；`session/new` cwd 强制活跃目录（web 模式） |
| `peri-tui/src/web/mod.rs` | `run_web_server` 装配 `WebWorkspaceSwitcher`；`WebServerState` 新增 `workspace_gen` 代数；归还 config 改为"空槽 + 代数未变"守卫；`workspace/open` 的 config 重建与槽位写入 |
| `peri-tui/src/acp_stdio/mod.rs` | stdio 双端注册 `workspace/list_dirs`、`workspace/open`（复用 dispatch / 返回不支持） |
| `peri-acp/src/dispatch/list_dirs.rs` | 新增 `list_dirs` dispatch 纯函数（可测试） |
| `peri-tui/web-static/index.html` | workspace 下拉旁"打开目录…"按钮 + 导航面板（子目录列表 / `..` / 路径输入） |

## 5. 数据流

```
用户点"打开目录…" → 前端导航面板 → workspace/list_dirs 逐层浏览
→ 确认目录 → workspace/open {cwd}
→ 服务端: 校验 → cancel_all_inflight → build_web_acp_config(new_cwd)
→ 写槽位 + workspace_gen+1 → 响应 {ok, reconnect:true} → 前端 ws.close()
→ 前端 onclose → 自动重连（复用现有逻辑）
→ 新连接消费槽位新 config → refreshState() 拉取新工作区会话列表
```

## 6. 错误处理

- 目录不存在/无权限/非目录 → `workspace/open` 返回 `-32602`，前端 toast，不切换、不重连。
- `build_web_acp_config` 失败（如无 provider）→ 返回内部错误，槽位保留旧 config，连接不关闭。
- `workspace/list_dirs` 路径越界/不存在 → 返回空 dirs + 错误码，前端忽略并保持当前视图。

## 7. 测试

- 单元：`list_dirs`（根目录 parent=null、相对路径解析、忽略目录过滤）；`open_workspace` 校验逻辑。
- WS 集成（仿 `requests_test.rs` 既有模式）：`workspace/open` 成功后 `session/list` 返回新目录会话；切换后旧 config 不被断开归还逻辑覆盖。
- 前端：导航面板交互手工验证。

## 8. 范围外（后续迭代）

- Model B：多目录并存、按目录隔离运行。
- 白名单限制可打开目录。
- PTY 终端跟随目录切换。
- 服务端持久化"最近打开的目录"。
