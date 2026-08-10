# Web 客户端变更面板：逐块 stage/unstage/rollback 与整文件 rollback — 设计

> 日期：2026-08-10
> 状态：已批准（设计评审后直接进入开发）

## 1. 目标

在 Web 客户端（`peri-tui/web-static/index.html` + `peri-tui/src/acp_server/`）"变更"面板现有能力
（git 修改清单、单文件 unified diff 视图、整文件 add/unstage、commit）之上，补齐变更管理粒度：

1. **hunk 级操作**（逐块）：工作区 diff 中逐块暂存（stage）/ 丢弃（rollback）；已暂存 diff 中逐块
   取消暂存（unstage 部分）。
2. **整文件 rollback**：工作区变更文件一键丢弃全部修改（恢复 HEAD/暂存内容），现有整文件
   add-to-stage 已具备。

粒度决策：**仅 hunk（`@@` 块）级**，不做逐行（line-level）选择。rollback = **彻底丢弃修改**
（破坏性，需两段式确认），非取消暂存。已暂存区不提供丢弃按钮（仅保留"取消"）。

## 2. 后端：`peri/git_stage` 扩展 discard + 新增 `peri/git_patch`

### 2.1 `peri/git_stage` 增加 `action: "discard"`（整文件丢弃）

- 执行 `git checkout -- <path>`：工作区恢复到 index 内容——` M` 恢复 HEAD、`M M` 只丢工作区部分、
  暂存内容保留。不依赖 HEAD 存在（无提交空仓库同样适用）。
- 完全复用现有 handler 的 action match 加一个分支：spawn 执行、5s 超时、`kill_on_drop(true)`、
  unix 下 `process_group(0)`、不持 sessions 锁、不创建会话、不经 agent/LLM。
- 失败（如未跟踪路径 pathspec 不匹配）返回 Err（-32603）携带 git stderr，客户端 toast 展示；
  已跟踪未修改文件为静默 no-op 成功。

### 2.2 新增 `peri/git_patch`（hunk 级 stage / unstage / discard）

请求：

```json
{ "cwd"?: string, "action": "stage" | "unstage" | "discard", "path": string, "patch": string }
```

- `cwd` 默认 `"."`；`patch` 为单 hunk patch 文本（文件头 + 一个 `@@` 块，前端由 git 输出原样组装），
  非空校验，空 → Err(-32602)。
- 执行（spawn + 5s 超时 + `kill_on_drop` + `process_group(0)`，模式与 `git_stage` 完全一致）：

| action | 命令 | 语义 |
| --- | --- | --- |
| `stage` | `git apply --cached --recount --whitespace=nowarn -` | 工作区 hunk 加入暂存区 |
| `unstage` | `git apply --cached --reverse --recount --whitespace=nowarn -` | 暂存 hunk 退回工作区（修改保留） |
| `discard` | `git apply --reverse --recount --whitespace=nowarn -` | 丢弃工作区 hunk（恢复 HEAD，破坏性） |

- patch 经 **child.stdin** 写入（`-` 读标准输入，不落地临时文件；`shell_command` bash 包装下 stdin
  直通 git apply）。patch 文本不进 shell 参数，无注入面。
- `--recount`：git 重算 hunk 行数，前端组装的 patch 行数有误时仍按内容匹配。
- `--whitespace=nowarn`：往返 apply 时容忍尾随空白，避免误报。
- 成功 `{ "ok": true }`；失败 Err(-32603) 携带 git stderr。

### 2.3 分发注册

`peri-tui/src/acp_server/mod.rs`：在 `peri/git_stage` 分支旁注册 `peri/git_patch`，
`connection_cancel` 竞争取消同款（spawn + tokio::select）。

### 2.4 已知边界（文档化）

- `M M` 文件：index 与工作区在 hunk 上下文区域不一致时，把工作区 hunk 暂存进 index 可能
  context 不匹配 → git apply 报错，前端 toast 展示错误并刷新（VS Code 同样受此语义限制，v1 接受）。
- 未跟踪文件无 hunk 操作（无版本基线），仅整文件暂存。
- 截断 diff（>200K 字符）无 hunk 操作（无法取整块），仅整文件操作。

## 3. 前端：`web-static/index.html`

### 3.1 diff 解析改造——单次解析、双用途

`loadDiff` 拉取 diff 后除渲染外，把原始行存为结构化数据：

- `State.diffHeader`：首个 `@@` 前的元信息行（`diff --git` / `index` / `---` / `+++` /
  `new file` / `deleted file` / `similarity` / `rename` 等，逐字原文）。
- `State.diffHunks: [{ header, lines[] }]`：`header` 为 `@@` 行，`lines` 为该块内全部原始行
  （含 `\ No newline at end of file`）。

`renderDiff` 改为消费该结构渲染（现有行号/红绿逻辑不变）。点击某块时
`patch = diffHeader + "\n" + header + "\n" + lines.join("\n")`——全部来自 git 自身输出的逐字原文。

### 3.2 hunk 级按钮（挂在每个 `@@` 块头）

- 工作区模式：`[暂存块]` `[丢弃块]`；已暂存模式：`[取消暂存块]`。
- 未跟踪文件 / `truncated` diff：不渲染 hunk 按钮。
- 点击 → `Acp.rpc("peri/git_patch", { cwd, action, path, patch })` → 成功 → `refreshChanges()` +
  重拉当前模式 diff；若该文件当前模式已无变更 → 自动切另一模式或回清单。按钮 loading 态防重复
  点击（同 `committing` 模式）。

### 3.3 文件清单行改造

- 变更/工作区 section 行：`[+暂存]` 旁加 `[丢弃]`（两段式确认）→ `stageFile(path, "discard")`。
  未跟踪行不渲染 `[丢弃]`（删除文件不在本次范围）。
- 已暂存 section 行：保持 `[−取消]` 不变。
- diff 头栏：工作区模式加 `[暂存文件]` `[丢弃文件]`；已暂存模式加 `[取消暂存文件]`；未跟踪只
  `[暂存文件]`。

### 3.4 破坏性操作确认

所有丢弃类按钮复用现有 `confirmBox()` 模态框二次确认（`#confirm-box` + `.btn.danger`，零依赖，
与 session 删除等既有确认模式一致）：确认后执行，取消则中止。

## 4. 测试

`peri-tui/src/acp_server/requests_test.rs`，沿用 tempfile git 仓库 + `git_commit_all` 模式：

1. `git_patch` stage：双 hunk 文件改两处 → 拆工作区 diff 取第一块 → stage → 断言 porcelain `MM`、
   `git diff --cached` 仅含块1、`git diff` 仅含块2。
2. `git_patch` unstage：`git add` 全量 → 拆暂存 diff → unstage 一块 → 断言剩块2 暂存。
3. `git_patch` discard：改两处 → 丢弃一块 → 断言文件内容该区域恢复 HEAD、`git diff` 仅剩块2。
4. 参数校验：空 patch / 非法 action → Err 带 `peri/git_patch` 前缀。
5. `git_stage` discard：修改→丢弃→工作区干净；未跟踪文件 discard → Err（pathspec 不匹配）。

前端无 JS 测试基建（沿用既有约定），手动验证清单：

- 双 hunk 文件：工作区逐块暂存 → 清单变 `MM`、暂存/工作区模式各剩对应块；逐块取消暂存还原。
- 丢弃块/丢弃文件：`confirmBox` 二次确认生效；`M M` 丢弃工作区保留暂存。
- 未跟踪文件：无 hunk 按钮、无丢弃按钮，整文件暂存正常。
- 截断 diff：无 hunk 按钮，整文件操作正常。
- 提交后清单与 diff 刷新正确。

## 5. 改动范围

- `peri-tui/src/acp_server/requests.rs`（`git_stage` 加 discard 分支 + `handle_git_patch_request`）
- `peri-tui/src/acp_server/mod.rs`（注册 `peri/git_patch` 分发）
- `peri-tui/src/acp_server/requests_test.rs`（新测试）
- `peri-tui/web-static/index.html`（diff 结构化解析 + hunk 按钮 + 清单丢弃按钮 + 两段式确认）
