# Web 客户端输入体验增强：Ctrl+C 恢复 / 输入历史 / Alt+Enter — 设计

> 日期：2026-08-09
> 状态：已批准（设计评审后直接进入开发）

## 1. 目标

对齐 TUI 交互能力，仅改 `peri-tui/web-static/index.html`：

1. **Ctrl+C 恢复上次输入**：任务零 AI 产出中断时，回滚乐观用户气泡并恢复上次输入到输入框，便于在原输入基础上修改/补充（对齐 TUI `handle_turn_interrupted`）。
2. **输入历史**：↑/↓ 浏览最近输入，localStorage 持久化，供用户选择复用（对齐 TUI `input_history.rs`）。
3. **Alt+Enter 换行**：`Shift+Enter` 与 `Alt+Enter` 均为换行，`Enter` 发送。

## 2. Ctrl+C 恢复（Feature 1）

### 状态

- `State.lastPrompt`：最近一次已提交的 prompt 文本（`!cmd` shell 命令不入）。
- `State.turnBaseLen`：提交时 `State.messages.length` 快照（回滚移除范围）。
- `State.turnProducedOutput`：本轮是否已产出 AI 输出（assistant text/thought chunk 置 true）。
- `State.rollbackDone`：已回滚，忽略取消后迟到的 chunk。

### 行为

- `submitPrompt()` 非 bang 路径设置上述标记；快照在乐观消息入栈前记录（`newSession()` 的 `clearMessages()` 会清空消息流）。
- `sendCancel()`（Esc / Ctrl+C / 停止按钮共用）在 `!turnProducedOutput && lastPrompt` 时调用 `restoreLastPrompt()`。
- `restoreLastPrompt()`：移除 `turnBaseLen` 之后新增的消息（乐观气泡 + 服务端 echo）、重置消息指针、**无条件**恢复上次输入并聚焦、清空排队输入、重置请求标题。
- `onTextChunk` assistant / `onThoughtChunk` live 分支：`rollbackDone` 时忽略；正常时置 `turnProducedOutput=true`。

## 3. 输入历史（Feature 2）

### 状态

- `State.inputHistory`：localStorage `peri.inputHistory`（JSON 数组，解析失败兜底 `[]`）。
- `State.historyIndex`：浏览位置，`null` = 编辑新文本状态。
- `State.historyDraft`：首次 ↑ 保存的草稿，↓ 回到最新时恢复。

### 行为

- `pushInputHistory(text)`（`sendPrompt` 提交后调用）：trim、空白不入、与栈顶相同去重、上限 100 条、localStorage 持久化。
- keydown：补全弹窗激活时 ↑/↓ 归补全使用；否则光标在首行（`caretOnFirstLine`）时 ↑ 翻历史、末行（`caretOnLastLine`）时 ↓ 翻历史，其余情况保留默认光标移动（对齐 TUI `cursor_visual_up/down`）。
- 用户输入新字符（`input` 事件）退出历史浏览模式。

## 4. Alt+Enter（Feature 3）

- 补全弹窗 Enter 确认与主 Enter 发送均排除 `altKey`：`!shiftKey && !altKey`。
- placeholder 更新为「Shift+Enter / Alt+Enter 换行，Enter 发送」（HTML 初始值与 `renderPromptState` 两处）。

## 5. 约束

- 仅前端 `index.html`，无后端 / RPC 改动；不新增依赖。
- 语义对齐 TUI：零产出才回滚（产出内容后取消不回滚）；shell 命令不入 `lastPrompt`。
