# `$` 触发全路径文件搜索 — 设计

- **日期**: 2026-07-31
- **状态**: 已批准
- **范围**: peri-tui 输入区

## 背景与目标

用户在输入区需要一个**全路径模糊文件搜索**能力：输入 `$` 后继续打字，弹窗按输入实时过滤 workspace 文件，Enter 将选中路径插入输入框。

与现有 `@` mention 的分工：

| 触发 | 数据源 | 交互 |
|------|--------|------|
| `@`（现有） | 浅扫目录（`scan_cwd_files_shallow`，depth=2 / 500 条） | **逐层浏览**：`..` 返回上级、`dir/` 进入子目录 |
| `$`（新增） | **全量递归扫描** cwd（跳过忽略目录，上限 50k） | **全路径模糊匹配**：平铺过滤完整相对路径，无目录导航 |

已确认决策：只实现 `$` 方案（不做 `/find` 面板）；插入输入框的是相对路径（与 `@` 一致，裸路径不带引号）。

## 架构

复用 @mention 弹窗组件（过滤/导航/确认逻辑 100% 相同），仅参数化选中索引 atom。触发检测在 `update_popup_prefix` 中与 `@` 并行。

```
输入区字符输入 → update_popup_prefix()
                     ├─ @ 检测（现有，不变）
                     └─ $ 检测（新增）→ DOLLAR_ACTIVE / DOLLAR_PREFIX
                                            │ 首次激活 → 后台线程递归扫描 cwd
                                            │            → FIND_FILE_LIST atom（wake 订阅组件）
                                            ▼
                           渲染 MentionPopup($ 模式)
                                items = filter_find_file_list(DOLLAR_PREFIX)
                                Enter → replace_last_dollar → 插入路径 + 关闭
```

## 组件与数据流

### 新增 Atom（`kit/atoms.rs`）

```rust
pub static DOLLAR_ACTIVE: AtomStatic<bool> = AtomStatic::new(|| false);
pub static DOLLAR_PREFIX: AtomStatic<String> = AtomStatic::new(String::new);
pub static DOLLAR_SELECTED_INDEX: AtomStatic<usize> = AtomStatic::new(|| 0);
pub static FIND_FILE_LIST: AtomStatic<Vec<String>> = AtomStatic::new(Vec::new);
```

扫描守卫（非 atom，避免 render body 写 atom 自激回路）：

```rust
pub static FIND_SCAN_STATE: OnceLock<Mutex<Option<FindScanState>>> = OnceLock::new();
// FindScanState { cwd: String, started: bool }
```

### 新模块 `kit/find_file.rs`

- `scan_cwd_files_recursive(cwd: &str) -> Vec<String>` — 纯同步函数：
  - 递归遍历 cwd，跳过忽略目录（复用 `scan_cwd_files_shallow` 的 `IGNORED_DIRS` 表，含 `.git`/`node_modules`/`target`/`dist`/`build`/`.venv`/`__pycache__` 等）
  - 输出相对 cwd 的 POSIX 路径（`/` 分隔）
  - 上限 `MAX_FIND_FILES = 50_000`（防超大 workspace 撑爆内存）
  - 目录不存在 / 无权限 → 返回空 Vec（与 `scan_cwd_files_shallow` 一致）
- `filter_find_file_list(prefix: &str) -> Vec<String>` — 两级过滤的第一级：
  - 空 prefix → 返回全量（截断 200）
  - 否则大小写不敏感子串匹配 → prefix 开头优先排序 → 截断 200
  - 目的：把 50k 条降到 ≤200，为弹窗内 fuzzy 打分限界（避免每帧 50k 次 fuzzy）

### `kit/mention_popup.rs` — 参数化

- `MentionPopupProps` 新增 `selected_index: &'static AtomStatic<usize>`（`@` 传 `&MENTION_SELECTED_INDEX`，`$` 传 `&DOLLAR_SELECTED_INDEX`）
- 组件内 `hooks.use_atom(props.selected_index)` 替代硬编码的 `MENTION_SELECTED_INDEX`
- 其余（Tab/Enter/Esc/↑↓、fuzzy 过滤 top 20、`clamp_selection`）不动

### `kit/input_area.rs`

1. `update_popup_prefix(state)` 增加 `$` 检测分支（镜像 `@`）：
   - `before_cursor.rfind('$')` → 激活条件：`$` 后无空白 且 `after != "$"`
   - 激活时写 `DOLLAR_ACTIVE=true` + `DOLLAR_PREFIX=prefix`
   - 未激活时清空三个 `DOLLAR_*` atom
   - **首次激活 / cwd 变化时触发扫描**：
     - 读 `FIND_SCAN_STATE`，若 `started=false` 或 `cwd != 当前 cwd` → 置 `started=true`，`std::thread::spawn(move || scan → *FIND_FILE_LIST.state().write() = files)`（阻塞 I/O 规则：后台线程，不卡 UI）
     - 扫描未完成时弹窗显示空列表（后续渲染帧自然出现）
2. 渲染层：`dollar_active` 时渲染 `MentionPopup`（`selected_index: &DOLLAR_SELECTED_INDEX`，`items: filter_find_file_list(DOLLAR_PREFIX)`），`on_select` 闭包执行 `replace_last_dollar` + `reset_dollar_popup()`
3. `replace_last_dollar(state, path)` — 镜像 `replace_last_mention`：`rfind('$')` 定位 token 起点，drain 到 token 尾（空白或结尾），插入路径，光标移到末尾
4. `reset_dollar_popup()` — 镜像 `reset_mention_popup`
5. 现有 `reset_mention_popup` / `reset_slash_popup` 调用点：Enter 提交、Ctrl+U、Tab 接受预测等位置需同步调用 `reset_dollar_popup()`（保持状态一致）

### `kit/focus_router.rs`

`input_accepts_key` 的 popup 激活守卫（:110）加入 `DOLLAR_ACTIVE`，否则弹窗收不到方向键/Enter/Esc。

### `kit/acp_events/render.rs`

`AcpStateSnapshot` 增加 `dollar_active: bool`（状态一致性，与 `at_mention_active`/`slash_hint_active` 并列）。

## 边界情况

- **`@` / `$` 并存**：各自独立状态；同一 token 同时含两字符且都激活时两个弹窗叠加（罕见，非破坏，已知限制）
- **扫描未完成**：弹窗空列表，下一渲染帧（atom wake）自动填充；无 loading 动画（保持最小实现）
- **cwd 切换**（会话切换）：`FIND_SCAN_STATE.cwd` 变化触发重新扫描
- **超大 workspace**：50k 上限截断；子串预筛在渲染 body 执行（50k 条 contains 检查 ~ms 级，可接受）

## i18n

当前无新增用户可见文案（弹窗内容即路径）。如需空态/扫描中提示，后续补 `find-*` key（en + zh-CN）。

## 测试

P0（纯逻辑，`find_file_test.rs`）：

- `test_scan_recursive_collects_files` — 临时目录：顶层 + 多级子目录文件正确收集，路径 POSIX 化
- `test_scan_recursive_skips_ignored_dirs` — `node_modules`/`target`/`.git` 内文件不出现
- `test_scan_recursive_caps_at_max` — 超 50k 截断
- `test_scan_recursive_nonexistent_dir_empty` — 不存在目录返回空 Vec，不 panic
- `test_filter_prefix_first_sort` — 子串匹配 + prefix 开头优先排序
- `test_filter_truncates_at_cap` — 200 条截断
- `test_replace_last_dollar_replaces_token` — `$abc def` → `src/main.rs def`，光标位置正确
- `test_replace_last_dollar_no_dollar` — 无 `$` 时 no-op

不测：渲染 body、弹窗交互（复用 mention 侧已有覆盖）。

## 不做的事

- 不做 `/find` 面板（已确认放弃）
- 不做目录导航（`$` 是平铺全路径，`..`/`dir/` 语义归 `@`）
- 不做匹配分数显示、不做 `$` 历史记忆
