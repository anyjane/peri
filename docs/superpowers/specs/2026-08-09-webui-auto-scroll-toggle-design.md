# Web 客户端自动滚动开关 — 设计

> 日期：2026-08-09
> 状态：已批准（设计评审后直接进入开发）

## 1. 目标

Web 客户端（`peri-tui/web-static/index.html`）输出区数据持续刷新时会强制滚动到底部，用户无法回看历史日志。新增「自动滚动」开关按钮：开启时自动滚动到最新输出；关闭时完全手动滚动，便于详细查看 log。

## 2. 位置与交互

- 按钮放主区顶部工具栏 `#main-head`（与 重命名/导出/删除 并排），`id="btn-toggle-scroll"`。
- 按钮文案动态显示 `自动滚动:开` / `自动滚动:关`；开启态用 accent 高亮（复用 `.btn.primary` 风格配色）。
- 主开关持久化：localStorage `peri.autoScroll`（默认开启，遵循 `autoExpandThinking` 模式）。

## 3. 状态（前端本地，仅改 index.html）

- `State.autoScroll`：主开关，默认 `localStorage.getItem("peri.autoScroll") !== "0"`。
- `State.stickToBottom`：内部「吸附底部」标志，默认 true。

## 4. 行为

| 场景 | 行为 |
| --- | --- |
| 开启 + 吸附底部 | 每次 chunk / shell 输出照常 `scrollBottom()` 滚到最新输出 |
| 开启 + 用户向上滚动 | 离开底部（阈值 40px）→ `stickToBottom=false`，后续刷新不强制滚动，可静心回看 |
| 开启 + 用户滚回底部 | `stickToBottom=true`，自动恢复跟随 |
| 关闭 | `scrollBottom()` 直接返回，绝不自动滚动，完全手动 |
| 切换会话 / 删除会话 | `clearMessages()` 重置 `stickToBottom=true` |
| 点击按钮重新开启 | 置 `stickToBottom=true` 并立即滚动到最新输出 |
| 发送新消息 / shell 命令 | 视为明确意图：恢复跟随并滚动到底 |

## 5. 实现点（`peri-tui/web-static/index.html`）

1. **CSS**：`#btn-toggle-scroll.on`（accent 高亮）/ `.off`（dim）两种态。
2. **HTML**：`#main-head` 增加按钮。
3. **State**：新增 `autoScroll`、`stickToBottom` 两字段。
4. **`scrollBottom()`**：`if (!State.autoScroll || !State.stickToBottom) return;` 门控。
5. **scroll 监听**：`#messages` 的 `scroll` 事件按底部阈值更新 `stickToBottom`。
6. **`wireEvents`**：按钮 click 切换 + `renderScrollToggle()` 同步文案/样式。
7. **`clearMessages()`**：重置 `stickToBottom=true`。
8. **`submitPrompt` / `submitShellCommand`**：乐观渲染前置 `stickToBottom=true`。

## 6. 约束

- 仅改前端 `index.html`，无后端 / RPC 改动。
- 不新增依赖；遵循既有 `State` + localStorage 偏好模式。
