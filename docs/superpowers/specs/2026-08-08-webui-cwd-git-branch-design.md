# Web 客户端顶部显示 workspace 路径与 git 分支 — 设计

> 日期：2026-08-08
> 状态：已批准（设计评审后直接进入开发）

## 1. 目标

Web 客户端（`peri web --client`）主区顶部新增独立信息栏，显示当前 workspace 路径与 git 分支名（如有）。

## 2. 后端：`peri/git_info` RPC

### 2.1 位置

- `peri-tui/src/acp_server/requests.rs`：新增 `handle_git_info_request` 与可单测的 `query_git_branch`。
- `peri-tui/src/acp_server/mod.rs`：在 `peri/shell` 分支旁注册分发（同为 web 专用方法）。

### 2.2 协议

- 请求：`{ "cwd"?: string }`，默认 `"."`。
- 响应：`{ "branch": string | null }`。
- 失败语义：非 git 仓库 / detached HEAD（输出为空）/ git 缺失 / 超时 / 非零退出 → `branch: null`，**不返回 Err**（纯展示用途，前端拿 null 隐藏分支）。

### 2.3 实现

- 经 `peri_middlewares::process::shell_command("git branch --show-current", &[])` 包装执行（遵守进程 spawn TRAP），`current_dir(cwd)`、stdout 管道、stderr 丢弃、`kill_on_drop(true)`、unix 下 `process_group(0)`。
- `tokio::time::timeout(2s)` 超时；超时杀进程组兜底（复用 `kill_process_group`）。
- stdout trim 后非空即分支名。

### 2.4 约束

- 不持有 sessions 锁、不创建会话、不经 agent/LLM（同 `peri/shell`）。
- spawn 脱离分发循环执行，并用 connection_cancel 竞争取消（同 `peri/shell`）。

## 3. 前端：独立信息栏 `#cwd-bar`

### 3.1 HTML/CSS

- 在 `#main-head` 与 `#request-title` 之间新增一行：

```html
<div id="cwd-bar" title="当前工作区">
    <span class="rt-label">工作区</span>
    <span id="cwd-path"></span>
    <span id="cwd-branch" class="branch"></span>
</div>
```

- 样式复用 `#request-title` 行样式；`#cwd-branch` 无分支时隐藏（`display:none`）。

### 3.2 JS

- 新增 `refreshCwdBar()`：路径直接取 `State.currentCwd` 渲染；异步调 `peri/git_info`（cwd 为解析后的实际路径）填分支。
- 调用点覆盖所有 `currentCwd` 变更处：`Acp.onOpen`（`resolveActiveCwd` 后）、`confirmOpenDir`、`newSession`、`loadSession`、workspace-select onchange。
- 容错：RPC 失败只隐藏分支，路径照常显示。

## 4. 测试

- 后端：`query_git_branch` 用临时目录单测——git init 后断言分支名；非仓库目录断言 `None`。
- 前端：无 JS 测试基建，手动验证。

## 5. 改动范围

- `peri-tui/src/acp_server/mod.rs`
- `peri-tui/src/acp_server/requests.rs`
- `peri-tui/src/acp_server/requests_test.rs`
- `peri-tui/web-static/index.html`
