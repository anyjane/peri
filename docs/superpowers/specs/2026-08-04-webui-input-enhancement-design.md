# peri webui: 输入增强（命令自动完成 / @文件选择 / 状态侧栏）设计

**日期**: 2026-08-04
**状态**: 已批准（brainstorming 完成）
**范围**: `peri-tui/src/webui/` 前端 `index.html` + 后端 `server.rs` 新增两个只读端点 + 新模块 `file_tree.rs`
**前置**: `docs/superpowers/specs/2026-08-03-peri-webui-design.md`（webui 基础架构）

## 目标

为 webui 对话界面补齐三类输入/状态增强，对齐桌面 Agent 使用体验：

1. **命令自动完成**：输入 `/` 弹出可选命令列表（键盘/点击选择），选中插入命令名
2. **@文件选择**：输入 `@` 弹出文件候选列表（完整树 + 前缀匹配），选中在光标处插入 `@path`
3. **状态侧栏**：右侧窄栏实时显示 mode / model / 当前上下文与最大上下文（进度条），可折叠

## 关键事实（来自现状调研）

- 斜杠命令（`/compact` `/clear` `/rewind` `/bg`）已在 ACP executor 的 `intercept_immediate_command`（`peri-acp/src/session/executor.rs:540`）对所有客户端统一拦截——webui 直接把文本经 `session/prompt` 发送即生效，**无需后端新增命令执行能力**
- `@path` 提及已由 `AtMentionMiddleware`（`peri-middlewares/src/at_mention/mod.rs`）在 `before_agent` 解析并注入 Read 工具结果——前端只需把 `@path` 文本插入输入框，**无需后端新增文件读取能力**
- 上下文数据已在事件流中：`session/update` 的 `usage_update` 携带 `used`（当次 LLM 调用 input+output）、`size`（context_window）、`_meta.model` / `_meta.inputTokens`（`peri-acp/src/event/mapper.rs:197`）
- mode/model 当前值已在 `configOptions`（session/new 响应 + config_option_update 通知）中，header 下拉框已消费同一数据源

因此本特性 = 2 个只读 HTTP 端点 + 前端交互，**不触碰 ACP 协议、不新增任何 LLM/agent 能力**。

## 非目标

- 不新增/修改任何 ACP 方法、WS 消息类型
- 不做文件树增量监听/热更新（v1 懒加载缓存 + 手动刷新）
- 不做侧栏扩展（不含 token 明细、耗时、工具计数等）
- 不改动 TUI / Stdio 路径

## 架构

### 总体结构

```
GET /api/commands ──▶ default_command_registry().list() → [{name, description, aliases}]
GET /api/files[?refresh=1] ──▶ file_tree::scan(cwd) → [相对路径...]（懒加载缓存）
前端 index.html ──▶ popup 组件 + 命令/文件/侧栏三个消费方
```

### 新增后端端点（`server.rs`）

| 端点 | 行为 |
|------|------|
| `GET /api/commands` | 静态 JSON 数组，`default_command_registry().list()` 序列化为 `[{name, description, aliases: [..]}]`。单一事实来源——后端注册新命令后前端自动生效 |
| `GET /api/files[?refresh=1]` | 从**进程 cwd** 扫描文件树，返回相对路径数组（`/` 分隔，文件+目录）。懒加载并缓存于 `AppState`（`Arc<Mutex<Option<Arc<Vec<String>>>>>`）；`refresh=1` 强制重扫并更新缓存 |

### 新模块 `peri-tui/src/webui/file_tree.rs` + `file_tree_test.rs`

`pub fn scan(cwd: &Path, max_entries: usize) -> Vec<String>`

- 递归遍历 `cwd`，收集文件与目录的相对路径
- **跳过规则**：隐藏项（`.` 开头，如 `.git`）+ 标准构建/依赖目录（`node_modules`、`target`、`dist`、`build`）——对齐 Glob 工具排除规则，避免超大目录拖垮扫描与载荷
- 条目上限 `max_entries`（默认 5000）：防超大仓库内存/传输爆炸；截断后停止继续收集
- 排序：目录优先 + 字典序（稳定可预期）
- 纯读操作，不接受任何用户路径输入 → 无路径穿越面

### 前端（`index.html`，vanilla JS）

#### 通用弹窗组件

- `<div class="popup">` 绝对定位于 footer 输入框上方（`position: absolute` + 底部对齐）
- 项目列表 + 高亮索引；`max-height` + 溢出滚动（防长列表撑破视口）
- 键盘：ArrowUp/Down 移动高亮、Enter/Tab 选中、Esc 关闭；点击/触摸选中（移动端软键盘无方向键）
- 弹窗打开时 Enter 不触发发送（沿用现有 `.modal-mask` 检查模式；新增 `popup-open` 状态参与同一判断）
- IME 组合期（`isComposing` / `keyCode 229`）不触发任何弹窗逻辑
- busy 期间 input 已禁用，弹窗自然不出现

#### 命令自动完成

- **触发条件**：整段输入以 `/` 开头，且 `/` 到光标之间为一个连续词（光标前无空格）——即用户正在输入命令名的前缀
- 候选来自 `GET /api/commands` 结果（前端启动时拉取一次缓存）
- 选中 → 文本整体替换为 `/name `（光标置于末尾）
- 输入开头无 `/` 时弹窗关闭

#### @文件选择

- **触发条件**：`@` 位于词首（文本开头或空白之后），且光标在 `@` 之后、当前"词"内
- 候选来自 `GET /api/files`（首次 `@` 触发时懒加载，缓存于 JS；弹窗头部小"刷新"按钮重新拉取）
- **前缀匹配规则**：路径以 query 开头 **或** 任意路径段（`/` 分隔）以 query 开头（`@main` 命中 `src/main.rs`）；query 为空时显示全部（截断显示前 N 条）
- 选中 → **光标处插入** `@path `：按 `selectionStart` 拆分文本、插入、光标定位到插入内容之后（`selectionStart/End` 为 UTF-16 字符索引，天然规避 CJK 字节截断问题）
- 插入后关闭弹窗
- `/api/files` 请求失败 → 静默降级：不弹窗，`@` 仅作为普通文本输入

#### 状态侧栏

- `chat-view` 改为 flex 行布局：主区（messages + footer）+ 右侧 `aside`（约 200px，窄边框）
- 三项内容：
  - **mode**：`configOptions` 的 `mode` currentValue（与 header 下拉同源）
  - **model**：`configOptions` 的 `model` currentValue（同源）
  - **上下文**：进度条 + 文字（`当前 / 最大` 与百分比）
    - 当前 = 最近一次 `usage_update._meta.inputTokens`（估算当前窗口占用；output 会进入下一轮 input，避免双计——对齐 `TokenTracker.estimated_context_tokens` 语义）
    - 最大 = 最近一次 `usage_update.size`（context_window）
    - 收到 `compact_started`（agent_event）→ 归零
    - 未收到任何 usage_update 前显示 `--`
- **折叠**：侧栏头部的折叠按钮收起为窄竖条（仅留展开箭头），点击展开；窄屏（`max-width: 768px`）默认折叠，避免挤压移动端聊天区
- 折叠状态存 `localStorage`（跨刷新保持）

## 数据流

```
GET /api/commands ──▶ JS 缓存 ──▶ `/` 弹窗过滤 ──▶ 插入 `/name `
GET /api/files ─────▶ JS 缓存(懒) ──▶ `@` 弹窗过滤 ──▶ 光标处插入 `@path `
    └─▶ session/prompt ──▶ AtMentionMiddleware 后端解析（已有）
usage_update ────────▶ 侧栏上下文条（_meta.inputTokens / size）
compact_started ─────▶ 侧栏上下文归零
configOptions ───────▶ 侧栏 mode/model（复用现有渲染路径）
```

## 错误处理

| 场景 | 行为 |
|------|------|
| `/api/files` 失败（cwd 不可读等） | 前端静默降级：`@` 仅普通文本，不弹窗、不报错 |
| `/api/commands` 失败 | 命令弹窗不出现（命令本身仍可手打使用） |
| 文件树超过上限 | 截断至 `max_entries`，前端弹窗显示前 N 条可滚动 |
| 弹窗打开时用户提交/换行 | Enter 被弹窗消费；Esc/点击空白关闭 |
| 输入框被禁用（busy） | 弹窗随输入框禁用而不触发 |

## 测试

- `file_tree_test.rs`（单元，tempdir）：
  - 收集相对路径且 `max_entries` 截断生效
  - 隐藏项 / `node_modules` / `target` / `dist` / `build` 被跳过
  - 目录优先 + 字典序排序
  - 空目录 / 不存在路径 → 空数组
- `webui_e2e_test.rs` 追加：
  - `GET /api/commands` 返回 4 个命令（含描述与别名）
  - `GET /api/files` 返回 200 + JSON 数组，且所有条目均为相对路径字符串（不以 `/` 开头、不包含 `..`）——内容断言不做（e2e 进程 cwd 不保证），文件树内容由单元测试用 tempdir 覆盖
- 前端 JS 不做自动化测试（对齐现有 webui 非目标：协议层由 Rust e2e 覆盖）

## 风险与缓解

| 风险 | 缓解 |
|------|------|
| 大仓库文件树扫描慢/载荷大 | 上限 5000 + 排除规则 + 懒加载缓存 |
| 缓存失效（文件增删） | `?refresh=1` + 前端弹窗"刷新"按钮；v1 接受手动刷新 |
| 侧栏挤压移动端 | 窄屏默认折叠 |
| 上下文估算与实际偏差 | 对齐 TUI `TokenTracker.estimated_context_tokens` 语义（input_tokens，不含双计）；非精确值，UI 标注为估算 |
