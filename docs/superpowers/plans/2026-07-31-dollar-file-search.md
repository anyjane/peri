# `$` 全路径文件搜索 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 输入区输入 `$` 触发全路径模糊文件搜索弹窗，继续打字实时过滤，Enter 将选中路径插入输入框。

**Architecture:** 复用 @mention 弹窗（MentionPopup）与触发检测机制。`$` 与 `@` 并行：`@` 保持逐层目录浏览不变；`$` 使用 `std::thread::spawn` 后台递归扫描 cwd 得到全量文件列表（`FIND_FILE_LIST` atom），弹窗内 `SkimMatcherV2` 对全路径模糊匹配，`replace_last_dollar` 将 `$`+查询替换为路径。

**Tech Stack:** Rust (peri-tui, edition 2024)、ratatui-kit 0.10.2（atom/`use_atom`/`element!` 宏）、`fuzzy-matcher` 0.3（已在依赖中）。

**Spec:** `docs/superpowers/specs/2026-07-31-dollar-file-search-design.md`

## Global Constraints

- 仓库规则：禁 `println!`/`dbg!`（用 `tracing`）；注释/断言用中文；测试命名 `test_<对象>_<场景>`；Arrange-Act-Assert 三段无空行；单测放同目录 `_test.rs`（≥30 行）；全局状态测试加 `#[serial]`；组件内 `hooks.use_*` 必须在 `if`/`match`/`return` 之前；**render body 禁止写 atom**。
- 阻塞系统 I/O（目录遍历）用 `std::thread::spawn` 独立线程，禁止在渲染路径直接阻塞。
- `element!` 宏展开为 `XxxProps { ... ..Default::default() }`，props 结构体必须可 `Default`。
- `MentionPopup` 现有行为（Tab/Enter/↑↓/Esc、fuzzy top 20、`clamp_selection`）保持不变。
- 每次 Edit 前 Read 确认 old_string 匹配当前文件。

---

### Task 1: `kit/find_file.rs` — 递归扫描 + 子串过滤（TDD）

**Files:**
- Create: `peri-tui/src/kit/find_file.rs`
- Create: `peri-tui/src/kit/find_file_test.rs`
- Modify: `peri-tui/src/kit/mod.rs`（加 `pub mod find_file;`）

**Interfaces:**
- Consumes: 无（纯函数，不依赖 atom）
- Produces:
  - `pub fn scan_cwd_files_recursive(cwd: &str) -> Vec<String>` — 递归扫描，跳过忽略目录，上限 50_000，POSIX 相对路径
  - `pub fn filter_find_file_list(prefix: &str) -> Vec<String>` — 读 `FIND_FILE_LIST` atom 后委托 `filter_files`
  - `fn filter_files(files: &[String], prefix: &str) -> Vec<String>`（private，测试直接调用）— 子串过滤 + prefix 开头优先 + 截断 200

- [ ] **Step 1: 写失败测试**

`peri-tui/src/kit/find_file_test.rs`：

```rust
//! Tests for find_file

use super::*;
use std::path::Path;

fn make_tree() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("a.txt"), "x").unwrap();
    std::fs::write(root.join("b.rs"), "x").unwrap();
    std::fs::create_dir_all(root.join("src").join("kit")).unwrap();
    std::fs::write(root.join("src").join("kit").join("mod.rs"), "x").unwrap();
    std::fs::write(root.join("src").join("main.rs"), "x").unwrap();
    tmp
}

#[test]
fn test_scan_recursive_collects_files() {
    let tmp = make_tree();
    let root = tmp.path();
    // 多级子目录文件正确收集，路径 POSIX 化
    let files = scan_cwd_files_recursive(root.to_str().unwrap());
    assert!(files.contains(&"a.txt".to_string()));
    assert!(files.contains(&"b.rs".to_string()));
    assert!(files.contains(&"src/main.rs".to_string()));
    assert!(files.contains(&"src/kit/mod.rs".to_string()));
}

#[test]
fn test_scan_recursive_skips_ignored_dirs() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("keep.rs"), "x").unwrap();
    for ignored in [".git", "node_modules", "target", "dist", "build"] {
        std::fs::create_dir_all(root.join(ignored).join("pkg")).unwrap();
        std::fs::write(root.join(ignored).join("pkg").join("ignored.js"), "x").unwrap();
    }
    let files = scan_cwd_files_recursive(root.to_str().unwrap());
    assert!(files.contains(&"keep.rs".to_string()));
    assert!(
        files.iter().all(|f| !f.contains("node_modules")
            && !f.contains("target")
            && !f.contains("dist")
            && !f.contains("build")
            && !f.contains(".git")),
        "忽略目录不应出现，got: {:?}",
        files
    );
}

#[test]
fn test_scan_recursive_caps_at_max() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    // 创建超过 MAX_FIND_FILES 的文件
    for i in 0..(MAX_FIND_FILES + 100) {
        std::fs::write(root.join(format!("f{i}.txt")), "x").unwrap();
    }
    let files = scan_cwd_files_recursive(root.to_str().unwrap());
    assert!(files.len() <= MAX_FIND_FILES);
    assert_eq!(files.len(), MAX_FIND_FILES);
}

#[test]
fn test_scan_recursive_nonexistent_dir_empty() {
    // 不存在目录返回空 Vec，不 panic
    let files = scan_cwd_files_recursive("/this/path/does/not/exist");
    assert!(files.is_empty());
}

#[test]
fn test_filter_prefix_first_sort() {
    let files = vec![
        "src/kit/main.rs".to_string(),
        "tests/kit_utils.rs".to_string(),
        "src/kit/mod.rs".to_string(),
        "docs/kitchen.md".to_string(),
    ];
    let out = filter_files(&files, "kit");
    // 子串匹配：kitchen.md 命中；prefix 开头优先（src/kit、tests/kit_utils 排前）
    assert!(out.contains(&"docs/kitchen.md".to_string()));
    assert_eq!(out[0], "src/kit/main.rs");
    assert_eq!(out[1], "src/kit/mod.rs");
}

#[test]
fn test_filter_truncates_at_cap() {
    let files: Vec<String> = (0..500).map(|i| format!("src/f{i}.rs")).collect();
    let out = filter_files(&files, "f");
    assert!(out.len() <= FILTER_CAP);
    assert_eq!(out.len(), FILTER_CAP);
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test -p peri-tui --lib -- find_file`
Expected: FAIL（编译错误：`find_file` 模块不存在）

- [ ] **Step 3: 实现 + 注册模块**

`peri-tui/src/kit/find_file.rs`：

```rust
//! `$` 全路径文件搜索：递归扫描 cwd + 两级过滤的第一级（子串预筛）。
//!
//! 第一级把全量列表（上限 [`MAX_FIND_FILES`]）子串预筛到 [`FILTER_CAP`] 条，
//! 为弹窗内 SkimMatcherV2 fuzzy 打分限界（每帧 ≤200 次 fuzzy，避免 50k 次逐帧打分）。

/// 递归扫描结果上限——防止超大 workspace 撑爆内存。
pub const MAX_FIND_FILES: usize = 50_000;
/// 过滤结果截断上限——弹窗 fuzzy 打分限界。
pub const FILTER_CAP: usize = 200;

/// 常见忽略目录——出现于任何层级都跳过（与 service_snapshot 的 IGNORED_DIRS 对齐）。
const IGNORED_DIRS: &[&str] = &[
    ".git", ".hg", ".svn", "node_modules", "target", "dist", "build", "__pycache__",
    ".next", ".nuxt", ".venv", "venv", ".cache", ".idea", ".vscode", ".DS_Store",
    ".gradle", ".maven", ".cargo", ".rust-analyzer", ".ruff_cache", ".pytest_cache",
    "coverage", "out", "bin", "obj", ".terraform", ".serverless", ".aws", ".kube",
];

/// 递归扫描 cwd，返回相对 cwd 的 POSIX 路径（`/` 分隔）。
///
/// 跳过 [`IGNORED_DIRS`] 中的目录；超过 [`MAX_FIND_FILES`] 截断。
/// 目录不存在 / 读取失败返回空 Vec（不 panic）。
pub fn scan_cwd_files_recursive(cwd: &str) -> Vec<String> {
    use std::path::Path;

    let root = Path::new(cwd);
    if !root.exists() || !root.is_dir() {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    scan_dir(root, root, &mut out);
    out
}

/// 读取 FIND_FILE_LIST atom 后按 prefix 子串过滤。
pub fn filter_find_file_list(prefix: &str) -> Vec<String> {
    let files = crate::kit::atoms::FIND_FILE_LIST.state().read().clone();
    filter_files(&files, prefix)
}

/// 子串过滤：大小写不敏感，prefix 开头优先，截断 [`FILTER_CAP`]。
fn filter_files(files: &[String], prefix: &str) -> Vec<String> {
    if prefix.is_empty() {
        return files.iter().take(FILTER_CAP).cloned().collect();
    }
    let lower = prefix.to_lowercase();
    let mut matches: Vec<String> = files
        .iter()
        .filter(|f| f.to_lowercase().contains(&lower))
        .cloned()
        .collect();
    matches.sort_by_key(|f| !f.to_lowercase().starts_with(&lower));
    matches.truncate(FILTER_CAP);
    matches
}

fn scan_dir(root: &std::path::Path, dir: &std::path::Path, out: &mut Vec<String>) {
    if out.len() >= MAX_FIND_FILES {
        return;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(it) => it,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        if out.len() >= MAX_FIND_FILES {
            return;
        }
        let path = entry.path();
        let file_name = match entry.file_name().into_string() {
            Ok(s) => s,
            Err(_) => continue,
        };
        if IGNORED_DIRS.contains(&file_name.as_str()) {
            continue;
        }
        if path.is_dir() {
            scan_dir(root, &path, out);
        } else if path.is_file() {
            push_rel_path(out, &path, root);
        }
    }
}

/// 把 `path` 相对 `root` 的路径压入 `out`（POSIX 风格分隔符），跳过根路径本身。
fn push_rel_path(out: &mut Vec<String>, path: &std::path::Path, root: &std::path::Path) {
    if let Ok(rel) = path.strip_prefix(root) {
        let s = rel.to_string_lossy().replace('\\', "/");
        if !s.is_empty() {
            out.push(s);
        }
    }
}

#[cfg(test)]
#[path = "find_file_test.rs"]
mod tests;
```

`peri-tui/src/kit/mod.rs` — 在 `pub mod event_handlers;` 之后插入：

```rust
pub mod find_file;
```

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test -p peri-tui --lib -- find_file`
Expected: PASS（6 个测试全绿）

- [ ] **Step 5: Commit**

```bash
git add peri-tui/src/kit/find_file.rs peri-tui/src/kit/find_file_test.rs peri-tui/src/kit/mod.rs
git commit -m "feat(kit): add find_file recursive scan + prefix filter"
```

---

### Task 2: atoms + MentionPopup 参数化

**Files:**
- Modify: `peri-tui/src/kit/atoms.rs`（新增 4 个 atom + FindScanState + AcpStateSnapshot 字段）
- Modify: `peri-tui/src/kit/mention_popup.rs`（`selected_index` prop）
- Modify: `peri-tui/src/kit/input_area.rs`（唯一现有 MentionPopup 调用点传 `selected_index`）

**Interfaces:**
- Consumes: Task 1 的 `find_file` 模块（Task 3 用）
- Produces:
  - `pub static DOLLAR_ACTIVE: AtomStatic<bool>`
  - `pub static DOLLAR_PREFIX: AtomStatic<String>`
  - `pub static DOLLAR_SELECTED_INDEX: AtomStatic<usize>`
  - `pub static FIND_FILE_LIST: AtomStatic<Vec<String>>`
  - `pub struct FindScanState { pub cwd: String, pub started: bool }`
  - `pub static FIND_SCAN_STATE: OnceLock<parking_lot::Mutex<Option<FindScanState>>>`
  - `MentionPopupProps.selected_index: &'static Atom<usize>`（`@` 传 `&MENTION_SELECTED_INDEX`）

- [ ] **Step 1: atoms.rs 新增状态**

在 `atoms.rs` 的 `FILE_LIST`（第 250 行）附近追加：

```rust
/// `$` 全路径文件搜索激活状态（触发后由 update_popup_prefix 维护）。
pub static DOLLAR_ACTIVE: AtomStatic<bool> = AtomStatic::new(|| false);
/// `$` 后的查询前缀（不含 `$` 本身）。
pub static DOLLAR_PREFIX: AtomStatic<String> = AtomStatic::new(String::new);
/// `$` 弹窗选中索引。
pub static DOLLAR_SELECTED_INDEX: AtomStatic<usize> = AtomStatic::new(|| 0);
/// `$` 全量递归扫描结果（相对 cwd 的 POSIX 路径）。
pub static FIND_FILE_LIST: AtomStatic<Vec<String>> = AtomStatic::new(Vec::new);

/// `$` 后台扫描防重入状态：记录已启动扫描的 cwd。
pub struct FindScanState {
    pub cwd: String,
    pub started: bool,
}
/// 非 atom 存储（OnceLock + Mutex）——避免 render body 中写 atom 产生自激回路。
pub static FIND_SCAN_STATE: OnceLock<parking_lot::Mutex<Option<FindScanState>>> =
    OnceLock::new();
```

`AcpStateSnapshot`（atoms.rs 第 45-53 行）末尾字段追加：

```rust
    pub dollar_active: bool,
```

- [ ] **Step 2: MentionPopup 参数化**

`peri-tui/src/kit/mention_popup.rs`：

- 组件签名处 `let selection = hooks.use_atom(&MENTION_SELECTED_INDEX);` 改为：

```rust
    let selection = hooks.use_atom(props.selected_index);
```

- Props 结构体改为（第 30-36 行）：

```rust
#[derive(Props)]
pub struct MentionPopupProps {
    pub prefix: String,
    pub items: Vec<String>,
    pub on_select: Arc<Mutex<Handler<'static, String>>>,
    pub on_cancel: Arc<Mutex<Handler<'static, ()>>>,
    /// 选中索引所在 atom（`@` → `&MENTION_SELECTED_INDEX`，`$` → `&DOLLAR_SELECTED_INDEX`）。
    pub selected_index: &'static Atom<usize>,
}

impl Default for MentionPopupProps {
    fn default() -> Self {
        Self {
            prefix: String::new(),
            items: Vec::new(),
            on_select: Default::default(),
            on_cancel: Default::default(),
            selected_index: &MENTION_SELECTED_INDEX,
        }
    }
}
```

- 移除 `use crate::kit::atoms::MENTION_SELECTED_INDEX;` 的独立导入（并入 Default 仍需该名字——改为 `use crate::kit::atoms::{MENTION_SELECTED_INDEX, Atom as AtomStatic};` 或直接 `use crate::kit::atoms::MENTION_SELECTED_INDEX;` + `use ratatui_kit::prelude::Atom;`。字段类型写 `&'static Atom<usize>` 即可）。

- [ ] **Step 3: 更新唯一调用点（input_area.rs 第 711-757 行 mention 块）**

在 `element!(MentionPopup(` 内加一行：

```rust
                    selected_index: &MENTION_SELECTED_INDEX,
```

（放在 `prefix:` 行之前即可；`@` 调用点唯一。）

- [ ] **Step 4: 编译验证**

Run: `cargo check -p peri-tui`
Expected: PASS（无错误）

- [ ] **Step 5: Commit**

```bash
git add peri-tui/src/kit/atoms.rs peri-tui/src/kit/mention_popup.rs peri-tui/src/kit/input_area.rs
git commit -m "feat(kit): add dollar-search atoms and parameterize MentionPopup selection atom"
```

---

### Task 3: input_area `$` 检测 + 扫描触发 + 渲染 + 重置 + focus_router + snapshot

**Files:**
- Modify: `peri-tui/src/kit/input_area.rs`
- Modify: `peri-tui/src/kit/focus_router.rs`
- Modify: `peri-tui/src/kit/acp_events/render.rs`
- Test: `peri-tui/src/kit/input_area_test.rs`

**Interfaces:**
- Consumes: Task 1 `find_file::{scan_cwd_files_recursive, filter_find_file_list}`；Task 2 的 atoms 与 `MentionPopup.selected_index`
- Produces: `reset_dollar_popup()`、`replace_last_dollar()`、`maybe_start_find_scan()`（模块内 private）

- [ ] **Step 1: 写失败测试**

`peri-tui/src/kit/input_area_test.rs`：

`reset_popup_atoms()`（第 74-79 行）追加两行：

```rust
    *DOLLAR_ACTIVE.state().write() = false;
    DOLLAR_PREFIX.state().write().clear();
```

文件末尾追加：

```rust
#[test]
#[serial]
fn test_update_popup_prefix_dollar_trigger() {
    crate::kit::atoms::init_atoms();
    reset_popup_atoms();
    let mut s = TextAreaState::default();
    s.insert_str("look at $src/kit");
    update_popup_prefix(&s);
    // 触发了 $ 全路径搜索弹窗，prefix 为 $ 后的查询。
    assert!(*DOLLAR_ACTIVE.state().read());
    assert_eq!(DOLLAR_PREFIX.state().read().as_str(), "src/kit");
}

#[test]
#[serial]
fn test_update_popup_prefix_dollar_with_space_disables() {
    crate::kit::atoms::init_atoms();
    reset_popup_atoms();
    let mut s = TextAreaState::default();
    s.insert_str("price is $5 and more");
    update_popup_prefix(&s);
    // $ 后含空白 → 关闭弹窗（避免 shell 变量场景误触发）。
    assert!(!*DOLLAR_ACTIVE.state().read());
    assert!(DOLLAR_PREFIX.state().read().is_empty());
}

#[test]
fn test_replace_last_dollar_replaces_token() {
    let mut s = TextAreaState::default();
    s.insert_str("see $src/main.rs for details");
    replace_last_dollar(&mut s, "src/main.rs");
    // $token 被路径替换，光标移到末尾
    assert_eq!(s.text, "see src/main.rs for details");
    assert_eq!(s.cursor, s.text.chars().count());
}

#[test]
fn test_replace_last_dollar_no_dollar() {
    let mut s = TextAreaState::default();
    s.insert_str("no dollar here");
    replace_last_dollar(&mut s, "src/main.rs");
    // 无 $ 时 no-op
    assert_eq!(s.text, "no dollar here");
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test -p peri-tui --lib -- test_update_popup_prefix_dollar`
Expected: FAIL（`DOLLAR_ACTIVE` / `DOLLAR_PREFIX` / `replace_last_dollar` 未定义）

- [ ] **Step 3: 实现 input_area 逻辑**

`input_area.rs`：

a) 文件顶部 use 列表（第 35-41 行）追加 atom 导入：

```rust
    DOLLAR_ACTIVE, DOLLAR_PREFIX, DOLLAR_SELECTED_INDEX, FIND_FILE_LIST, FIND_SCAN_STATE,
    FindScanState,
```

b) `update_popup_prefix`（第 1085-1127 行）——`@` mention 分支结束后追加 `$` 分支：

```rust
    // ── $ 全路径文件搜索（镜像 @ 检测：光标前最近 $，$ 后无空白、非 $ 本身）──
    let dollar_active_now = if let Some(dollar_idx) = before_cursor.rfind('$') {
        let after = &before_cursor[dollar_idx + 1..];
        !after.contains(char::is_whitespace) && after != "$"
    } else {
        false
    };
    *DOLLAR_ACTIVE.state().write() = dollar_active_now;
    if dollar_active_now {
        if let Some(dollar_idx) = before_cursor.rfind('$') {
            let prefix = before_cursor[dollar_idx + 1..].to_string();
            *DOLLAR_PREFIX.state().write() = prefix;
            maybe_start_find_scan();
        }
    } else {
        DOLLAR_PREFIX.state().write().clear();
    }
```

c) `reset_mention_popup`（第 922-928 行）之后追加：

```rust
fn reset_dollar_popup() {
    *DOLLAR_ACTIVE.state().write() = false;
    DOLLAR_PREFIX.state().write().clear();
    *DOLLAR_SELECTED_INDEX.state().write() = 0;
}

/// 首次 `$` 激活 / cwd 变化时启动后台递归扫描，结果写入 FIND_FILE_LIST。
///
/// 阻塞 I/O（目录遍历）在 std::thread::spawn 独立线程执行，不卡 UI。
/// cwd 为空（测试环境）时 no-op，保证测试确定性。
fn maybe_start_find_scan() {
    let cwd = SERVICE_SNAPSHOT.state().read().cwd.clone();
    if cwd.is_empty() {
        return;
    }
    let state = FIND_SCAN_STATE.get_or_init(|| parking_lot::Mutex::new(None));
    {
        let mut guard = state.lock();
        let already_started = guard
            .as_ref()
            .map(|s| s.cwd == cwd && s.started)
            .unwrap_or(false);
        if already_started {
            return;
        }
        *guard = Some(FindScanState {
            cwd: cwd.clone(),
            started: true,
        });
    }
    std::thread::spawn(move || {
        let files = crate::kit::find_file::scan_cwd_files_recursive(&cwd);
        *FIND_FILE_LIST.state().write() = files;
    });
}

fn replace_last_dollar(state: &mut TextAreaState, replacement: &str) {
    if let Some(dollar_byte) = state.text.rfind('$') {
        let before = crate::components::textarea::History::snapshot(state);
        let after_dollar_byte = dollar_byte + 1;
        let keep_until_byte = state.text[after_dollar_byte..]
            .char_indices()
            .take_while(|(_, c)| !c.is_whitespace())
            .last()
            .map(|(i, c)| after_dollar_byte + i + c.len_utf8())
            .unwrap_or(after_dollar_byte);
        state.text.drain(after_dollar_byte..keep_until_byte);
        state.text.insert_str(after_dollar_byte, replacement);
        state.cursor = state.text.chars().count();
        state.record_edit(before);
    }
}
```

d) 现有的 reset 调用点同步（Enter 提交处 190-191、Ctrl+U 处 211-212、Tab 接受预测处 439-440 的 `reset_mention_popup(); reset_slash_popup();` 后各加 `reset_dollar_popup();`）。

e) 渲染计算区（第 581-582 行附近）追加：

```rust
    let dollar_active = *DOLLAR_ACTIVE.state().read();
    let dollar_filter = if dollar_active {
        DOLLAR_PREFIX.state().read().clone()
    } else {
        String::new()
    };
    let dollar_items = if dollar_active {
        crate::kit::find_file::filter_find_file_list(&dollar_filter)
    } else {
        Vec::new()
    };
    let dollar_popup_height = if dollar_active {
        popup_height(dollar_items.len())
    } else {
        0
    };
```

f) `ov_height`（第 651-652 行）改为三者取最大：

```rust
    let ov_height = slash_popup_height.max(mention_popup_height).max(dollar_popup_height);
    *overlay_height.lock() = slash_popup_height.max(mention_popup_height).max(dollar_popup_height);
```

g) `let dollar_select_state = state;`（与 `mention_select_state`/`slash_select_state` 并列，第 624-625 行附近）。

h) 组件 hook 区（第 551 行 `let _hb = hooks.use_atom(...RENDER_HEARTBEAT);` 之后）加订阅，扫描完成时触发重渲染：

```rust
        // 后台扫描完成写入 FIND_FILE_LIST → wake → 弹窗显示结果
        let _find_list = hooks.use_atom(&FIND_FILE_LIST);
```

i) 渲染区——mention 弹窗块（第 711-760 行）之后、composer 块之前追加 `$` 弹窗块：

```rust
            { if !hidden && dollar_active {
                element!(MentionPopup(
                    selected_index: &DOLLAR_SELECTED_INDEX,
                    prefix: dollar_filter.clone(),
                    items: dollar_items.clone(),
                    on_select: Arc::new(Mutex::new(Handler::from(move |replacement: String| {
                        let mut editor = dollar_select_state.write();
                        replace_last_dollar(&mut editor, &replacement);
                        reset_dollar_popup();
                    }))),
                    on_cancel: Arc::new(Mutex::new(Handler::from(|_: ()| {
                        reset_dollar_popup();
                    }))),
                )).into_any()
            } else {
                element!(View(height: Constraint::Length(0), width: Constraint::Length(0))).into_any()
            } }
```

- [ ] **Step 4: focus_router + snapshot**

`peri-tui/src/kit/focus_router.rs`：
- 导入（第 7 行）加 `DOLLAR_ACTIVE`。
- `active_layer()`（第 110 行）改为：

```rust
    } else if *AT_MENTION_ACTIVE.state().read()
        || *SLASH_HINT_ACTIVE.state().read()
        || *DOLLAR_ACTIVE.state().read()
    {
```

`peri-tui/src/kit/acp_events/render.rs`：
- 导入加 `DOLLAR_ACTIVE`（第 25 行附近的 atoms 导入）。
- `push_acp_state`（第 74-81 行）snapshot 加一行：

```rust
        dollar_active: *DOLLAR_ACTIVE.state().read(),
```

- [ ] **Step 5: 运行测试确认通过**

Run: `cargo test -p peri-tui --lib -- test_update_popup_prefix_dollar test_replace_last_dollar`
Expected: PASS（4 个新测试全绿）

Run: `cargo test -p peri-tui --lib -- input_area`（回归——既有 mention/slash/paste 测试不破坏）
Expected: PASS

- [ ] **Step 6: 全量构建 + fmt + clippy**

Run: `cargo build -p peri-tui`
Expected: PASS

Run: `cargo fmt -- -p peri-tui`
Expected: PASS（无改动或仅格式调整）

Run: `cargo clippy -p peri-tui -- -D warnings`
Expected: PASS（如遇既有无关警告允许 `--no-deps`）

- [ ] **Step 7: Commit**

```bash
git add peri-tui/src/kit/input_area.rs peri-tui/src/kit/input_area_test.rs peri-tui/src/kit/focus_router.rs peri-tui/src/kit/acp_events/render.rs
git commit -m "feat(kit): dollar-triggered full-path fuzzy file search in input area"
```

---

## Self-Review

**Spec coverage:**
- 全量递归扫描（跳过忽略目录、50k 上限、POSIX 路径、空目录不 panic）→ Task 1 `scan_cwd_files_recursive` + 4 测试 ✓
- 两级过滤（子串预筛 200 条 → 弹窗 fuzzy top 20）→ Task 1 `filter_files` + Task 3 渲染接线 ✓
- 4 个新 atom + FindScanState/FIND_SCAN_STATE → Task 2 Step 1 ✓
- MentionPopup 参数化（selected_index prop，@/$ 各传各的）→ Task 2 Step 2-3 ✓
- `$` 触发检测（镜像 @：光标前最近 `$`、无空白、非 `$` 本身）→ Task 3 Step 3b ✓
- 首次激活/cwd 变化后台扫描（thread::spawn + 防重入 + 空 cwd no-op）→ Task 3 Step 3c ✓
- Enter 插入路径（replace_last_dollar，rfind('$') token 替换）→ Task 3 Step 3c + 测试 ✓
- 重置调用点（Enter/Ctrl+U/Tab 同步 reset_dollar_popup）→ Task 3 Step 3d ✓
- focus_router InlineCompletion 守卫 → Task 3 Step 4 ✓
- AcpStateSnapshot.dollar_active → Task 2 Step 1 + Task 3 Step 4 ✓
- 测试策略（scan/filter/replace 纯逻辑 + input_area atom 状态串行测试）→ Task 1 / Task 3 Step 1 ✓

**Placeholder scan:** 无 TBD/TODO；每步含完整代码与命令。

**Type consistency:**
- `scan_cwd_files_recursive(cwd: &str) -> Vec<String>` 在 Task 1 定义，Task 3 `maybe_start_find_scan` 以 `&cwd`（String→&str）调用 ✓
- `filter_find_file_list(&str) -> Vec<String>` Task 1 定义，Task 3e 以 `&dollar_filter` 调用 ✓
- `MentionPopupProps.selected_index: &'static Atom<usize>` Task 2 定义，调用点 `&MENTION_SELECTED_INDEX` / `&DOLLAR_SELECTED_INDEX` 均 `&'static AtomStatic<usize>` ✓
- `FindScanState { cwd, started }` 定义与 `maybe_start_find_scan` 构造一致 ✓
