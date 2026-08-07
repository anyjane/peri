# Web 工作目录切换 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 让 Web 客户端服务（`peri web --client`）支持在运行中打开/切换指定目录：前端以当前目录为 base 导航 `..` 与子目录，确认后服务端为该目录重建完整 ACP 运行时（MCP/插件/hooks/skills），连接自动重连到新运行时。

**Architecture:** Model A 单活跃目录。`workspace/open` 处理时通过 `AcpServerConfig` 上的 `workspace_switch: Option<Arc<dyn WorkspaceSwitch>>` 回调直接触发切换（校验 → 取消在途 prompt → `build_web_acp_config(new_cwd)` 重建 → 写回 `WebServerState.acp_config` 槽位 → 返回 `{ok,reconnect:true}`）。连接断开清理仅在**槽位为空且本连接生命周期内未发生切换**（`workspace_gen` 代数计数器）时归还旧 config，防止 clobber。前端收到响应后 `ws.close()` + `connect()`，`onOpen` 自动刷新会话/文件树。

**Tech Stack:** Rust (tokio/axum/async-trait)、现有 `peri-acp/src/dispatch/` 纯函数模式、`peri-tui/web-static/index.html` 原生 JS（无框架）。

## Global Constraints

- 不新增第三方依赖（复用 `list_files_structured`、`SessionRegistry::cancel_all_inflight`）。
- 所有新增方法遵循既有 ACP 注册纪律：`handle_request`（requests.rs）为主路径；stdio 双端注册见 Task 5。
- `AcpServerConfig` 有 5 处构造点（launch.rs、acp_stdio/mod.rs、web/mod.rs×2、requests_test.rs），新增字段必须全部补上。
- `WebServerState` 有 2 处构造点（run_web_server、spawn_test_server）+ 1 处测试内联构造，新增字段全部补上。
- 前端不引入框架；modal 样式复用 `#confirm-box` 模式。
- 完成后跑 `cargo test -p peri-tui --lib`、`cargo clippy --workspace --all-targets -- -D warnings`。

---

### Task 1: `workspace/list_dirs` dispatch 纯函数

**Files:**
- Create: `peri-acp/src/dispatch/list_dirs.rs`
- Modify: `peri-acp/src/dispatch/mod.rs`

**Interfaces:**
- Consumes: `peri_middlewares::tools::filesystem::list_files_structured`（签名：`fn list_files_structured(base: &Path, max_depth: Option<usize>, name_filter: Option<&str>) -> Vec<FileEntry>`；`FileEntry { path, name, is_dir, size, modified }`，`path` 为相对 base 的 `/` 分隔字符串）
- Produces: `pub fn list_dirs(cwd: &str, path: Option<&str>) -> Result<serde_json::Value, String>`，响应形状 `{ current, parent, dirs: [{name, path}] }`，`dirs[].path` 为绝对路径。

- [x] **Step 1: 写失败测试**

创建 `peri-acp/src/dispatch/list_dirs.rs`，先写测试：

```rust
//! workspace/list_dirs dispatch — 列出目录的直接子目录（目录导航用）。
//!
//! `path` 省略 = 返回 `cwd` 自身的子目录；`path` 为相对/绝对路径，
//! 相对路径相对 `cwd` 解析。返回 `{current, parent, dirs:[{name, path}]}`，
//! 供前端以当前目录为 base 向上(`..`)/向下逐级导航。
//!
//! 复用 `list_files_structured` 的 ignore/隐藏目录过滤（should_skip_dir），
//! 只保留 `is_dir` 条目。

use std::path::{Path, PathBuf};

use peri_middlewares::tools::filesystem::list_files_structured;

/// `workspace/list_dirs`：返回指定目录的直接子目录列表。
pub fn list_dirs(cwd: &str, path: Option<&str>) -> Result<serde_json::Value, String> {
    let base = match path {
        Some(p) => Path::new(cwd).join(p),
        None => PathBuf::from(cwd),
    };
    let canonical = base
        .canonicalize()
        .map_err(|e| format!("cannot access {}: {e}", path.unwrap_or(".")))?;
    if !canonical.is_dir() {
        return Err(format!("not a directory: {}", canonical.display()));
    }

    let parent = canonical
        .parent()
        .filter(|p| *p != canonical)
        .map(|p| p.to_string_lossy().to_string());

    let dirs: Vec<serde_json::Value> = list_files_structured(&canonical, Some(1), None)
        .into_iter()
        .filter(|e| e.is_dir)
        .map(|e| {
            serde_json::json!({
                "name": e.name,
                "path": canonical.join(&e.path).to_string_lossy().to_string(),
            })
        })
        .collect();

    Ok(serde_json::json!({
        "current": canonical.to_string_lossy().to_string(),
        "parent": parent,
        "dirs": dirs,
    }))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn make_tree(base: &Path) {
        fs::create_dir_all(base.join("src/sub")).unwrap();
        fs::create_dir_all(base.join("docs")).unwrap();
        fs::write(base.join("Cargo.toml"), "[package]\n").unwrap();
        // 应被忽略的目录
        fs::create_dir_all(base.join("target")).unwrap();
        fs::create_dir_all(base.join("node_modules/pkg")).unwrap();
    }

    #[test]
    fn test_list_dirs_只返回子目录并跳过忽略目录() {
        let dir = tempfile::TempDir::new().unwrap();
        make_tree(dir.path());

        let value = list_dirs(dir.path().to_str().unwrap(), None).unwrap();
        assert_eq!(value["current"], dir.path().to_string_lossy().to_string());
        // 根 tmp 目录的 parent 存在（tempfile 在 /tmp 下）
        assert!(value["parent"].is_string());

        let dirs = value["dirs"].as_array().unwrap();
        let names: Vec<&str> = dirs.iter().filter_map(|d| d["name"].as_str()).collect();
        assert!(names.contains(&"src"), "src 子目录应被列出");
        assert!(names.contains(&"docs"), "docs 子目录应被列出");
        assert!(!names.contains(&"target"), "target 应被 should_skip_dir 过滤");
        assert!(!names.contains(&"node_modules"), "node_modules 应被过滤");
        assert!(
            !names.contains(&"Cargo.toml"),
            "文件不应被列为目录"
        );

        // dirs[].path 为绝对路径，可再次传入 list_dirs
        let src = dirs.iter().find(|d| d["name"] == "src").unwrap();
        let src_path = src["path"].as_str().unwrap();
        let sub = list_dirs(dir.path().to_str().unwrap(), Some(src_path)).unwrap();
        let sub_names: Vec<&str> = sub["dirs"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|d| d["name"].as_str())
            .collect();
        assert_eq!(sub_names, vec!["sub"]);
    }

    #[test]
    fn test_list_dirs_相对路径相对cwd解析() {
        let dir = tempfile::TempDir::new().unwrap();
        make_tree(dir.path());
        let value = list_dirs(dir.path().to_str().unwrap(), Some("src")).unwrap();
        let names: Vec<&str> = value["dirs"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|d| d["name"].as_str())
            .collect();
        assert_eq!(names, vec!["sub"]);
    }

    #[test]
    fn test_list_dirs_根目录parent为null() {
        // / 目录的 parent 为 None
        let value = list_dirs("/", None).unwrap();
        assert_eq!(value["parent"], serde_json::Value::Null);
    }

    #[test]
    fn test_list_dirs_路径不存在报错() {
        let dir = tempfile::TempDir::new().unwrap();
        let err = list_dirs(dir.path().to_str().unwrap(), Some("nope")).unwrap_err();
        assert!(err.contains("cannot access"), "错误应包含底层原因: {err}");
        assert!(err.contains("nope"), "错误应指明传入路径: {err}");
    }

    #[test]
    fn test_list_dirs_不是目录报错() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("file.txt");
        fs::write(&file, "hello").unwrap();
        let file_str = file.to_str().unwrap();
        let err = list_dirs(dir.path().to_str().unwrap(), Some(file_str)).unwrap_err();
        assert!(err.contains("not a directory"), "文件路径应报 not a directory: {err}");
        assert!(err.contains(file_str), "错误应指明传入的文件路径: {err}");
    }
}
```

- [x] **Step 2: 运行测试确认失败**

Run: `cargo test -p peri-acp --lib list_dirs`
Expected: FAIL —— `list_dirs` 未定义。

- [x] **Step 3: 写入 dispatch 实现（上一步文件中的函数体已含）**

将 Step 1 文件完整写入（含函数实现 + 测试）。

- [x] **Step 4: 在 `peri-acp/src/dispatch/mod.rs` 注册**

在 `peri-acp/src/dispatch/mod.rs` 中：

```rust
pub mod list_files;
pub mod list_dirs;          // ← 新增（按字母序放在 list_files 后）
pub mod list_sessions;
```

```rust
pub use list_files::list_files;
pub use list_dirs::list_dirs;   // ← 新增
pub use list_sessions::list_sessions_as_info;
```

- [x] **Step 5: 运行测试确认通过**

Run: `cargo test -p peri-acp --lib list_dirs`
Expected: PASS（5 个测试全绿）。

- [x] **Step 6: Commit**

```bash
git add peri-acp/src/dispatch/list_dirs.rs peri-acp/src/dispatch/mod.rs
git commit -m "feat(web): workspace/list_dirs dispatch 纯函数"
```

---

### Task 2: `AcpServerConfig` 新增字段 + `WorkspaceSwitch` trait + 全部构造点补齐

**Files:**
- Modify: `peri-tui/src/acp_server/mod.rs:68-93`
- Modify: `peri-tui/src/launch.rs:223-251`
- Modify: `peri-tui/src/acp_stdio/mod.rs:27-46`
- Modify: `peri-tui/src/web/mod.rs:538-557`（测试内联构造）
- Modify: `peri-tui/src/web/mod.rs:681-700`（`build_test_acp_config`）
- Modify: `peri-tui/src/acp_server/requests_test.rs:85-104`

**Interfaces:**
- Consumes: 无（纯新增）
- Produces:
  - `AcpServerConfig` 新增字段：
    - `pub active_cwd: String` —— 当前活跃工作目录（`workspace/list_dirs` 默认基准；切换后新 config 携带新 cwd）
    - `pub workspace_switch: Option<Arc<dyn WorkspaceSwitch>>` —— web 模式下的切换回调；TUI/stdio/测试为 `None`
  - `pub trait WorkspaceSwitch: Send + Sync { async fn switch(&self, cwd: &str) -> Result<serde_json::Value, AcpError>; }`

- [x] **Step 1: 在 `peri-tui/src/acp_server/mod.rs` 定义 trait 并加字段**

在 `AcpServerConfig` 结构体（第 68-93 行）末尾、`session_manager` 字段后追加：

```rust
    pub session_manager: peri_acp::session::SessionManager,
    /// 当前活跃工作目录（`workspace/list_dirs` 默认基准；TUI/stdio 为启动目录）。
    pub active_cwd: String,
    /// Web 模式工作区切换回调（None = TUI/stdio，`workspace/open` 返回不支持）。
    pub workspace_switch: Option<Arc<dyn WorkspaceSwitch>>,
}
```

在 `AcpServerConfig` 定义之后（结构体闭合 `}` 后）追加 trait 定义：

```rust
/// 工作区切换回调：`workspace/open` 请求经 `handle_request` 转发到这里。
///
/// Web 层实现：校验目录 → 取消在途 prompt → `build_web_acp_config(new_cwd)`
/// 重建运行时 → 写入 `WebServerState.acp_config` 槽位 → 返回 `{ok, reconnect}`。
/// TUI/stdio 不设置（None），`workspace/open` 返回「不支持」错误。
#[async_trait::async_trait]
pub trait WorkspaceSwitch: Send + Sync {
    async fn switch(&self, cwd: &str) -> Result<serde_json::Value, AcpError>;
}
```

`peri-tui/src/acp_server/mod.rs` 顶部需要补齐导入（当前第 11 行只有 `use peri_acp::transport::types::IncomingMessage;`）：

```rust
use async_trait::async_trait;
use peri_acp::transport::types::{AcpError, IncomingMessage};
```

（`async-trait` 已在 `peri-tui/Cargo.toml:36` 作为 workspace 依赖；`AcpError` 位于 `peri-acp/src/transport/types.rs:141`。）

- [x] **Step 2: 运行编译确认当前 5 处构造点报错**

Run: `cargo build -p peri-tui 2>&1 | grep -E "missing field|expected" | head -20`
Expected: 报 5 处 `missing field: active_cwd` / `missing field: workspace_switch`。

- [x] **Step 3: `launch.rs` TUI 构造点补齐（第 223-251 行）**

在 `session_manager` 字段后追加：

```rust
                config_path: config_path(),
                session_manager,
                active_cwd: ".".to_string(),
                workspace_switch: None,
            };
```

（TUI 的 cwd 概念由前端会话驱动，`active_cwd` 仅作 list_dirs 兜底基准。）

- [x] **Step 4: `acp_stdio/mod.rs` `build_web_acp_config` 补齐（第 27-46 行）**

```rust
        config_path: crate::config::config_path(),
        session_manager: ctx.session_manager.clone(),
        active_cwd: cwd,
        workspace_switch: None, // web 层装配后设置（run_web_server / WorkspaceSwitch 实现内）
    })
}
```

（原 `cwd: String` 参数在此被 move 进 `active_cwd`，签名不变。）

- [x] **Step 5: `web/mod.rs` 两处测试构造点补齐**

第 538-557 行（`test_busy_then_takeover` 内联构造）在 `session_manager` 后追加：

```rust
            config_path: tmp.path().join("test_config.json"),
            session_manager,
            active_cwd: "/tmp".to_string(),
            workspace_switch: None,
        };
```

`build_test_acp_config`（第 681-700 行）同样追加：

```rust
            config_path: tmp.path().join("test_config.json"),
            session_manager,
            active_cwd: "/tmp".to_string(),
            workspace_switch: None,
        }
```

- [x] **Step 6: `requests_test.rs` 构造点补齐（第 85-104 行）**

```rust
        config_path: tmp.path().join("test_config.json"),
        session_manager,
        active_cwd: "/tmp".to_string(),
        workspace_switch: None,
    }
```

- [x] **Step 7: 编译通过**

Run: `cargo build -p peri-tui`
Expected: 无错误。

- [x] **Step 8: Commit**

```bash
git add peri-tui/src/acp_server/mod.rs peri-tui/src/launch.rs peri-tui/src/acp_stdio/mod.rs peri-tui/src/web/mod.rs peri-tui/src/acp_server/requests_test.rs
git commit -m "feat(web): AcpServerConfig 新增 active_cwd/workspace_switch 字段与 trait"
```

---

### Task 3: `handle_request` 新增 `workspace/list_dirs`、`workspace/open` 分支 + `session/new` cwd 强制

**Files:**
- Modify: `peri-tui/src/acp_server/requests.rs:90`（match 入口）、`:114-119`（session/new cwd）
- Test: `peri-tui/src/acp_server/requests_test.rs`

**Interfaces:**
- Consumes: `dispatch::list_dirs`（Task 1）、`cfg.workspace_switch`（Task 2）、`cfg.active_cwd`（Task 2）
- Produces: 两个新 ACP 方法行为 + `session/new` 在 web 模式下忽略前端 cwd。

- [x] **Step 1: 写失败测试**

在 `peri-tui/src/acp_server/requests_test.rs` 追加测试。该文件已有的辅助函数与类型（第 1-105 行）：
- `make_provider_config(id, provider_type, api_key, model) -> ProviderConfig`
- `make_peri_config_with_provider(provider) -> PeriConfig`（active_alias=sonnet）
- `make_server_config(peri_config: PeriConfig, provider: LlmProvider, tmp: &TempDir) -> AcpServerConfig`
- `MockTransport`（`impl AcpTransport`，丢弃所有发送）
- 直调模式（第 152-158 行）：`handle_request(method, &params, &cfg, &mut sessions, &transport)`，其中 `sessions` 为 `HashMap::new()`、`transport` 为 `Arc<dyn AcpTransport>`。

追加：

```rust
#[tokio::test]
async fn test_workspace_list_dirs_经handle_request分发() {
    let tmp = tempfile::TempDir::new().unwrap();
    std::fs::create_dir_all(tmp.path().join("sub")).unwrap();

    let provider_cfg = make_provider_config("a", "openai", "sk-openai-test", "gpt-4o");
    let peri_config = make_peri_config_with_provider(provider_cfg);
    let provider = LlmProvider::from_config(&peri_config).unwrap();
    let cfg = make_server_config(peri_config, provider, &tmp);
    let transport: Arc<dyn peri_acp::transport::AcpTransport> = Arc::new(MockTransport);

    let resp = handle_request(
        "workspace/list_dirs",
        &json!({ "path": tmp.path().to_string_lossy().to_string() }),
        &cfg,
        &mut HashMap::new(),
        &transport,
    )
    .await
    .expect("workspace/list_dirs 应成功");

    let dirs = resp["dirs"].as_array().unwrap();
    let names: Vec<&str> = dirs.iter().filter_map(|d| d["name"].as_str()).collect();
    assert!(names.contains(&"sub"));
}

#[tokio::test]
async fn test_workspace_open_无switcher返回不支持() {
    let tmp = tempfile::TempDir::new().unwrap();

    let provider_cfg = make_provider_config("a", "openai", "sk-openai-test", "gpt-4o");
    let peri_config = make_peri_config_with_provider(provider_cfg);
    let provider = LlmProvider::from_config(&peri_config).unwrap();
    let cfg = make_server_config(peri_config, provider, &tmp); // workspace_switch = None
    let transport: Arc<dyn peri_acp::transport::AcpTransport> = Arc::new(MockTransport);

    let err = handle_request(
        "workspace/open",
        &json!({ "cwd": "/tmp" }),
        &cfg,
        &mut HashMap::new(),
        &transport,
    )
    .await
    .expect_err("无 switcher 时应返回错误");
    assert!(err.message.contains("not supported"), "错误信息: {}", err.message);
}

#[tokio::test]
async fn test_session_new_web模式强制活跃目录() {
    let tmp = tempfile::TempDir::new().unwrap();

    let provider_cfg = make_provider_config("a", "openai", "sk-openai-test", "gpt-4o");
    let peri_config = make_peri_config_with_provider(provider_cfg);
    let provider = LlmProvider::from_config(&peri_config).unwrap();
    let mut cfg = make_server_config(peri_config, provider, &tmp);
    // 模拟 web 模式：设置 active_cwd + 注入假 switcher
    cfg.active_cwd = "/fake/active/dir".to_string();
    struct NoopSwitch;
    #[async_trait]
    impl crate::acp_server::WorkspaceSwitch for NoopSwitch {
        async fn switch(
            &self,
            _cwd: &str,
        ) -> Result<serde_json::Value, peri_acp::transport::types::AcpError> {
            unreachable!("本测试不调用 workspace/open")
        }
    }
    cfg.workspace_switch = Some(Arc::new(NoopSwitch));
    let transport: Arc<dyn peri_acp::transport::AcpTransport> = Arc::new(MockTransport);

    let resp = handle_request(
        "session/new",
        &json!({ "cwd": "/client/sent/dir", "permission_mode": "default" }),
        &cfg,
        &mut HashMap::new(),
        &transport,
    )
    .await
    .expect("session/new 应成功");

    // ThreadStore 是 Filesystem 实现，thread 元数据含 cwd；从响应拿 sessionId 后查 store
    let sid = resp["sessionId"].as_str().unwrap();
    let threads = cfg.thread_store.list_threads().await.unwrap();
    let t = threads.iter().find(|t| t.id == sid).unwrap();
    assert_eq!(t.cwd, "/fake/active/dir", "web 模式应忽略前端 cwd 参数");
}
```

说明：`ThreadId = String`（`peri-agent/src/thread/types.rs:8`），故 `t.id == sid` 可直接比较；`AcpError` 字段为 `code`/`message`/`data`（`peri-acp/src/transport/types.rs:141-146`）；`handle_request` 已在此文件通过 `use super::*` 可见。

- [x] **Step 2: 运行测试确认失败**

Run: `cargo test -p peri-tui --lib test_workspace_list_dirs test_workspace_open test_session_new_web`
Expected: FAIL —— `handle_request` 对 `workspace/list_dirs`、`workspace/open` 落到 `_ =>` 分支返回错误，或 `active_cwd`/`workspace_switch` 字段不可赋值。

- [x] **Step 3: 实现 `workspace/list_dirs` 与 `workspace/open` 分支**

在 `peri-tui/src/acp_server/requests.rs` 的 `match method {` 中、`"session/new"` 分支之前插入：

```rust
        "workspace/list_dirs" => {
            let path = params.get("path").and_then(|v| v.as_str());
            dispatch::list_dirs(&cfg.active_cwd, path)
                .map_err(|e| AcpError::new(-32602, e))
        }

        "workspace/open" => {
            let cwd = params
                .get("cwd")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            match &cfg.workspace_switch {
                Some(switcher) => switcher.switch(&cwd).await,
                None => Err(AcpError::new(
                    -32601,
                    "workspace/open not supported in this mode",
                )),
            }
        }

```

- [x] **Step 4: 实现 `session/new` cwd 强制**

将 requests.rs 第 114-119 行：

```rust
        "session/new" => {
            let cwd = params
                .get("cwd")
                .and_then(|v| v.as_str())
                .unwrap_or(".")
                .to_string();
```

改为：

```rust
        "session/new" => {
            // Model A：web 模式（有 workspace_switch）强制会话目录为当前活跃目录，
            // 忽略前端传值，保证 MCP/插件/hooks 与 session cwd 一致。
            // TUI/stdio 无 switcher，保持原行为（用前端 cwd 参数）。
            let cwd = if cfg.workspace_switch.is_some() {
                cfg.active_cwd.clone()
            } else {
                params
                    .get("cwd")
                    .and_then(|v| v.as_str())
                    .unwrap_or(".")
                    .to_string()
            };
```

- [x] **Step 5: 运行测试确认通过**

Run: `cargo test -p peri-tui --lib test_workspace_list_dirs test_workspace_open test_session_new_web`
Expected: PASS。

- [x] **Step 6: Commit**

```bash
git add peri-tui/src/acp_server/requests.rs peri-tui/src/acp_server/requests_test.rs
git commit -m "feat(web): workspace/list_dirs、workspace/open 分发与 session/new cwd 强制"
```

---

### Task 4: Web 层切换实现 + 归还防 clobber + WS 集成测试

**Files:**
- Modify: `peri-tui/src/web/mod.rs`（`WebServerState` 第 216-228 行、`run_web_server` 第 342-360 行、`run_acp_ws` 第 255-336 行、测试区第 616-701 行）

**Interfaces:**
- Consumes: `WorkspaceSwitch` trait（Task 2）、`build_web_acp_config`（acp_stdio）、`AcpServerConfig.workspace_switch`/`active_cwd`、`SessionRegistry::cancel_all_inflight`（已存在，mod.rs:119）
- Produces: `WebWorkspaceSwitcher` 结构体（实现 `WorkspaceSwitch`）；`WebServerState` 新增 `workspace_gen: Arc<std::sync::atomic::AtomicU64>`；`run_acp_ws` 归还逻辑改为代数守卫。

- [x] **Step 1: 写失败集成测试（先测试，后实现）**

在 `peri-tui/src/web/mod.rs` 测试区（`spawn_test_server` 之后）追加：

```rust
    /// workspace/open 切换目录：响应 ok+reconnect，重连后新 config 生效；
    /// 旧连接断开不得用旧 config 覆盖槽位（clobber 防护）。
    #[tokio::test]
    async fn test_workspace_open_切换目录并防clobber() {
        let tmp = tempfile::TempDir::new().unwrap();
        let sub = tmp.path().join("switched");
        std::fs::create_dir_all(&sub).unwrap();

        let (base, state) = spawn_test_server(
            &tmp,
            WS_PING_INTERVAL,
            SessionRegistry::default(),
        )
        .await;

        // 1) 客户端 A 连接
        let (mut ws_a, _) = tokio_tungstenite::connect_async(&base).await.unwrap();

        // 2) workspace/open → 切换
        let open_resp = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            ws_send_rpc(
                &mut ws_a,
                "workspace/open",
                serde_json::json!({ "cwd": sub.to_string_lossy().to_string() }),
            ),
        )
        .await
        .expect("workspace/open 应得到响应（10s 内）");
        assert_eq!(open_resp["result"]["ok"], true);
        assert_eq!(open_resp["result"]["reconnect"], true);

        // 3) 槽位已写入新 config（config_path 指向切换后路径，见 Step 3 的测试重建 fn）
        let slot = state.acp_config.lock().await.clone();
        assert!(
            slot.as_ref()
                .map(|c| c.config_path.ends_with("switched_test_config.json"))
                .unwrap_or(false),
            "切换后槽位应持有新 config"
        );

        // 4) 断开 A → 归还逻辑不得用旧 config 覆盖槽位。
        //    先等 A 的 teardown（active_conn 清空）真正跑完，再断言槽位未被 clobber：
        //    否则若切换后 config 已在槽位，轮询第一次就 break，测试观察不到归还路径。
        drop(ws_a);
        let teardown_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if state.active_conn.lock().await.is_none() {
                break;
            }
            assert!(
                std::time::Instant::now() < teardown_deadline,
                "A 的 teardown 应在 5s 内完成（active_conn 清空）"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        let slot_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let still_new = state
                .acp_config
                .lock()
                .await
                .as_ref()
                .map(|c| c.config_path.ends_with("switched_test_config.json"))
                .unwrap_or(false);
            if still_new {
                break;
            }
            assert!(
                std::time::Instant::now() < slot_deadline,
                "A 断开后槽位应仍持有新 config（未被旧 config clobber）"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        // 5) 客户端 B 重连：新 config 下 session/list 正常
        let (mut ws_b, _) = tokio_tungstenite::connect_async(&base).await.unwrap();
        let list = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            ws_send_rpc(&mut ws_b, "session/list", serde_json::json!({ "includeHidden": true })),
        )
        .await
        .expect("重连后 session/list 应得到响应");
        assert!(list["result"].is_object());
    }

    /// workspace/open 目录不存在 → 错误，槽位不变，连接不关闭。
    #[tokio::test]
    async fn test_workspace_open_目录不存在报错() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (base, state) = spawn_test_server(
            &tmp,
            WS_PING_INTERVAL,
            SessionRegistry::default(),
        )
        .await;

        let (mut ws, _) = tokio_tungstenite::connect_async(&base).await.unwrap();
        let resp = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            ws_send_rpc(
                &mut ws,
                "workspace/open",
                serde_json::json!({ "cwd": "/definitely/not/a/real/dir-xyz" }),
            ),
        )
        .await
        .expect("应得到错误响应（10s 内）");
        assert!(resp["error"].is_object(), "目录不存在应返回错误: {resp}");

        // 切换失败：槽位仍为空（config 在连接建立时被 take 出槽位，web/mod.rs:259；
        // 若切换成功则会被写回 Some(new config)）——此处应仍为 None。
        let slot = state.acp_config.lock().await.clone();
        assert!(
            slot.is_none(),
            "切换失败后槽位不应写入新 config（应为 None）"
        );

        // 连接未关闭：仍可在同一连接上继续 session/list（失败不得断开/重连）
        let list = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            ws_send_rpc(&mut ws, "session/list", serde_json::json!({ "includeHidden": true })),
        )
        .await
        .expect("失败后连接应仍可用（session/list 应得到响应）");
        assert!(list["result"].is_object());

        // workspace_gen 代数未变（未发生切换）
        assert_eq!(
            state.workspace_gen.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "切换失败后代数应为 0"
        );
    }
```

注意：这两个测试依赖 `spawn_test_server` 在 Task 4 Step 3 中改为装配可切换的配置（带测试重建 fn，重建后 `config_path` 为 `switched_test_config.json`）。若测试顺序先写后实现导致编译失败，属预期（TDD）。

- [x] **Step 2: 运行测试确认失败**

Run: `cargo test -p peri-tui --lib test_workspace_open_ -- --nocapture`
Expected: FAIL/编译失败 —— `spawn_test_server` 未装配 switcher、`WebServerState` 无 `workspace_gen` 字段、`run_web_server` 未设置 switcher。

- [x] **Step 3: 实现 `WebWorkspaceSwitcher` 与 `spawn_test_server` 装配**

在 `peri-tui/src/web/mod.rs` 中、`WebServerState` 定义之后新增：

```rust
/// Web 层工作区切换实现：校验 → 取消在途 → 重建 config → 写回槽位。
struct WebWorkspaceSwitcher {
    state: WebServerState,
}

#[async_trait::async_trait]
impl crate::acp_server::WorkspaceSwitch for WebWorkspaceSwitcher {
    async fn switch(&self, cwd: &str) -> Result<serde_json::Value, AcpError> {
        // 1) 校验：目录必须存在且为目录
        let path = std::path::Path::new(cwd);
        let canonical = path
            .canonicalize()
            .map_err(|_| AcpError::new(-32602, format!("directory not found: {cwd}")))?;
        if !canonical.is_dir() {
            return Err(AcpError::new(
                -32602,
                format!("not a directory: {cwd}"),
            ));
        }
        let canonical_str = canonical.to_string_lossy().to_string();

        // 2) 协作式取消在途 prompt（复用 takeover 逻辑）
        let cancelled = self.state.registry.cancel_all_inflight().await;
        tracing::info!(cwd = %canonical_str, cancelled, "workspace/open: cancelling in-flight prompts");

        // 3) 重建运行时
        let mut new_config = crate::acp_stdio::build_web_acp_config(canonical_str.clone())
            .await
            .map_err(|e| AcpError::new(-32603, format!("workspace init failed: {e}")))?;

        // 4) 新 config 也要带上切换能力与活跃目录（web 专属）
        new_config.workspace_switch = Some(Arc::new(WebWorkspaceSwitcher {
            state: self.state.clone(),
        }));
        new_config.active_cwd = canonical_str.clone();

        // 5) 写回槽位；代数 +1 使旧连接断开时不再归还旧 config
        *self.state.acp_config.lock().await = Some(new_config);
        self.state.workspace_gen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);

        Ok(serde_json::json!({ "ok": true, "cwd": canonical_str, "reconnect": true }))
    }
}
```

在 `WebServerState` 结构体（第 216-228 行）新增字段：

```rust
    /// PTY 状态（复用 peri-web-pty 的 /ws/pty）。
    pub pty: peri_web_pty::session_state::SessionState,
    /// 工作区切换代数：每次 workspace/open 切换 +1。
    /// 连接断开归还 config 时若代数已变 → 说明发生过切换 → 不归还（防 clobber）。
    pub workspace_gen: Arc<std::sync::atomic::AtomicU64>,
}
```

修改 `spawn_test_server`（第 616-640 行），改为装配带切换能力的测试配置。将现有 `let acp_config = build_test_acp_config(tmp).await;` 段替换为：

```rust
    /// 启动测试 axum 服务器（装配对齐 `test_busy_then_takeover`，并装配
    /// 可切换的工作区：`build_test_acp_config` 基础上替换 config_path 标记切换）。
    async fn spawn_test_server(
        tmp: &tempfile::TempDir,
        ping_interval: std::time::Duration,
        registry: SessionRegistry,
    ) -> (String, WebServerState) {
        let mut acp_config = build_test_acp_config(tmp).await;
        acp_config.active_cwd = "/tmp".to_string();
        // 先构造 state 占位（switcher 需要 state），再回填 workspace_switch
        let state = WebServerState {
            acp_config: Arc::new(tokio::sync::Mutex::new(Some(acp_config))),
            active_conn: Arc::new(tokio::sync::Mutex::new(None)),
            registry,
            ws_ping_interval: ping_interval,
            pty: peri_web_pty::session_state::SessionState::new(None, None),
            workspace_gen: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };
        // 装配可切换的测试配置：workspace/open 切换时重建为轻量 config 并标记 config_path
        {
            let mut slot = state.acp_config.lock().await;
            if let Some(cfg) = slot.as_mut() {
                let state_for_switch = state.clone();
                let tmp_path = tmp.path().to_path_buf();
                cfg.workspace_switch = Some(Arc::new(TestWorkspaceSwitcher {
                    state: state_for_switch,
                    tmp_path,
                }));
            }
        }
        let app = Router::new()
            .route("/ws/acp", get(handle_ws_acp))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });

        let base = format!("ws://{addr}/ws/acp");
        (base, state)
    }
```

并新增测试用 switcher（放在 `spawn_test_server` 之后）：

```rust
    /// 测试用工作区切换器：与 `WebWorkspaceSwitcher` 逻辑一致，但重建用轻量
    /// `build_test_acp_config_at`（不依赖真实 provider/MCP），并以 config_path
    /// 标记切换后的新 config（供测试断言）。
    struct TestWorkspaceSwitcher {
        state: WebServerState,
        tmp_path: std::path::PathBuf,
    }

    #[async_trait::async_trait]
    impl crate::acp_server::WorkspaceSwitch for TestWorkspaceSwitcher {
        async fn switch(&self, cwd: &str) -> Result<serde_json::Value, AcpError> {
            let path = std::path::Path::new(cwd);
            let canonical = path
                .canonicalize()
                .map_err(|_| AcpError::new(-32602, format!("directory not found: {cwd}")))?;
            if !canonical.is_dir() {
                return Err(AcpError::new(-32602, format!("not a directory: {cwd}")));
            }
            let canonical_str = canonical.to_string_lossy().to_string();

            self.state.registry.cancel_all_inflight().await;

            // 切换后的线程库目录：固定复用 tmp_path/switched_threads（持久存活，
            // 避免 TempDir 被 Drop 导致 FilesystemThreadStore 失效）
            let switched_base = self.tmp_path.join("switched");
            std::fs::create_dir_all(&switched_base).unwrap();
            let mut new_config = build_test_acp_config_at(&switched_base).await;
            new_config.config_path = self.tmp_path.join("switched_test_config.json");
            new_config.active_cwd = canonical_str.clone();
            new_config.workspace_switch = Some(Arc::new(TestWorkspaceSwitcher {
                state: self.state.clone(),
                tmp_path: self.tmp_path.clone(),
            }));

            *self.state.acp_config.lock().await = Some(new_config);
            self.state
                .workspace_gen
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);

            Ok(serde_json::json!({ "ok": true, "cwd": canonical_str, "reconnect": true }))
        }
    }
```

配套重构 `build_test_acp_config`：拆出底层函数，让测试 switcher 可复用。将现有 `async fn build_test_acp_config(tmp: &tempfile::TempDir) -> AcpServerConfig`（第 642-701 行）改为：

```rust
    /// 构建测试用 `AcpServerConfig`（thread_store 预置 1 个持久化会话）。
    /// 供 HTTP 集成测试与白盒 `run_acp_server` 测试复用。
    async fn build_test_acp_config(tmp: &tempfile::TempDir) -> AcpServerConfig {
        build_test_acp_config_at(&tmp.path().join("threads")).await
    }

    /// 底层实现：以指定线程库目录构建测试配置（不预置会话）。
    /// 供测试 switcher 为切换后的目录重建轻量 config。
    async fn build_test_acp_config_at(threads_dir: &std::path::Path) -> AcpServerConfig {
        use std::collections::BTreeMap;
        use std::sync::Arc;

        use peri_acp::provider::{PeriConfig, ProviderConfig, ProviderModels};
        use peri_agent::thread::{FilesystemThreadStore, ThreadMeta, ThreadStore};
        use peri_middlewares::hitl::shared_mode::{PermissionMode, SharedPermissionMode};

        let store: Arc<dyn ThreadStore> =
            Arc::new(FilesystemThreadStore::new(threads_dir.to_path_buf()));
        let mut meta = ThreadMeta::new("/tmp");
        meta.title = Some("seed-会话".to_string());
        meta.message_count = 1;
        store.create_thread(meta).await.unwrap();

        let provider_cfg = ProviderConfig {
            id: "p1".into(),
            provider_type: "openai".into(),
            api_key: "sk-test".into(),
            models: ProviderModels {
                sonnet: "gpt-4o".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut peri_config = PeriConfig::default();
        peri_config.config.active_alias = "sonnet".to_string();
        peri_config.config.providers = vec![provider_cfg];
        let provider = crate::app::agent::LlmProvider::from_config(&peri_config).unwrap();
        let session_manager = peri_acp::session::SessionManager::new(
            store.clone(),
            provider.clone(),
            Arc::new(peri_config.clone()),
            SharedPermissionMode::new(PermissionMode::Bypass),
            None,
            None,
        );
        AcpServerConfig {
            provider: Arc::new(parking_lot::RwLock::new(provider)),
            peri_config: Arc::new(parking_lot::RwLock::new(peri_config)),
            permission_mode: SharedPermissionMode::new(PermissionMode::Bypass),
            cron_scheduler: None,
            mcp_pool: None,
            channel_state: None,
            plugin_skill_roots: Vec::new(),
            plugin_agent_dirs: Vec::new(),
            plugin_hooks: Vec::new(),
            plugin_loaded: Vec::new(),
            hook_groups: Vec::new(),
            plugin_lsp_servers: Vec::new(),
            tool_search_index: Arc::new(peri_middlewares::tool_search::ToolSearchIndex::new()),
            shared_tools: Arc::new(parking_lot::RwLock::new(BTreeMap::new())),
            thread_store: store,
            langfuse_session: None,
            config_path: threads_dir.join("test_config.json"),
            session_manager,
            active_cwd: "/tmp".to_string(),
            workspace_switch: None,
        }
    }
```

注意：原 `build_test_acp_config` 的 `config_path: tmp.path().join("test_config.json")` 被替换为 `threads_dir.join("test_config.json")`（`build_test_acp_config(tmp)` 传 `tmp.path().join("threads")`，config_path 变为 `tmp/threads/test_config.json`）。若既有测试断言 `config_path == tmp/test_config.json`，会受影响——全仓库搜索 `test_config.json` 确认无此断言（`grep -rn "test_config.json" peri-tui/src/` 只应命中构造点）。若确有依赖，可在 `build_test_acp_config` 中构造后覆盖回 `tmp.path().join("test_config.json")`。

- [x] **Step 4: 修改 `run_web_server` 装配生产 switcher（第 342-360 行）**

当前：

```rust
pub async fn run_web_server(cwd: String, host: String, port: u16) -> anyhow::Result<()> {
    let acp_config = crate::acp_stdio::build_web_acp_config(cwd.clone()).await?;

    let state = WebServerState {
        acp_config: Arc::new(tokio::sync::Mutex::new(Some(acp_config))),
        active_conn: Arc::new(tokio::sync::Mutex::new(None)),
        registry: SessionRegistry::default(),
        ws_ping_interval: WS_PING_INTERVAL,
        pty: peri_web_pty::session_state::SessionState::new(Some(cwd.clone()), None),
    };
```

改为：

```rust
pub async fn run_web_server(cwd: String, host: String, port: u16) -> anyhow::Result<()> {
    let mut acp_config = crate::acp_stdio::build_web_acp_config(cwd.clone()).await?;

    let state = WebServerState {
        acp_config: Arc::new(tokio::sync::Mutex::new(None)),
        active_conn: Arc::new(tokio::sync::Mutex::new(None)),
        registry: SessionRegistry::default(),
        ws_ping_interval: WS_PING_INTERVAL,
        pty: peri_web_pty::session_state::SessionState::new(Some(cwd.clone()), None),
        workspace_gen: Arc::new(std::sync::atomic::AtomicU64::new(0)),
    };

    // 装配 web 层切换能力（switcher 持有 state 克隆；重建的新 config 同样带 switcher）
    acp_config.workspace_switch = Some(Arc::new(WebWorkspaceSwitcher {
        state: state.clone(),
    }));
    *state.acp_config.lock().await = Some(acp_config);
```

（注意 `state.acp_config` 初始为 `None`，先建 state 再写回，避免 switcher 持有 state 时与 `AcpServerConfig` 内字段循环引用问题——Arc 链在切换时旧 config 会被新 config 替换，无泄漏。）

- [x] **Step 5: 修改 `run_acp_ws` 归还逻辑（第 333-335 行）**

当前：

```rust
    // 归还单连接槽位：连接断开（刷新/断线/被接管）后归还配置，前端 3s 自动重连可恢复。
    // 若不归还，首次连接一旦结束，后续连接永远命中 busy，页面永久"已断开"。
    *state.acp_config.lock().await = Some(config);
```

改为：

```rust
    // 归还单连接槽位：连接断开（刷新/断线/被接管）后归还配置，前端 3s 自动重连可恢复。
    // 仅当 ①槽位为空 且 ②本连接生命周期内未发生 workspace/open 切换（代数未变）
    // 时才归还——否则会覆盖 workspace/open 刚写入的新 config（clobber）。
    {
        let mut slot = state.acp_config.lock().await;
        if slot.is_none()
            && state
                .workspace_gen
                .load(std::sync::atomic::Ordering::SeqCst)
                == gen_at_connect
        {
            *slot = Some(config);
        }
    }
```

并在 `run_acp_ws` 开头（第 255-259 行 `let slot = ...take();` 附近）捕获代数：

```rust
async fn run_acp_ws(socket: WebSocket, state: WebServerState, takeover: bool) {
    let gen_at_connect = state.workspace_gen.load(std::sync::atomic::Ordering::SeqCst);
    let slot = state.acp_config.lock().await.take();
```

- [x] **Step 6: 补齐其余 `WebServerState` 构造点**

`test_busy_then_takeover` 内联构造（第 560-566 行附近）与 `spawn_test_server`（Step 3 已含）都要有 `workspace_gen` 字段。检查第 560 行内联构造，追加：

```rust
            pty: peri_web_pty::session_state::SessionState::new(None, None),
            workspace_gen: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };
```

若该内联构造同时构造了 `AcpServerConfig`（第 538 行），确认其已含 Task 2 Step 5 的 `active_cwd`/`workspace_switch` 字段。

- [x] **Step 7: 编译并运行新测试**

Run: `cargo test -p peri-tui --lib test_workspace_open_ -- --nocapture`
Expected: PASS（2 个测试：切换并防 clobber、目录不存在报错）。

Run: `cargo test -p peri-tui --lib` —— 确认既有 web 测试（`test_reconnect_reuses_session_state`、`test_busy_then_takeover`、`test_keepalive_ping_sent`）不回归。若 `test_reconnect_reuses_session_state` 的"等待槽位归还"逻辑依赖旧行为，检查其等待条件（第 853 行 `while state.acp_config.lock().await.is_none()`）——正常断连未切换时代数不变，仍会归还，测试应通过。

- [x] **Step 8: Commit**

```bash
git add peri-tui/src/web/mod.rs
git commit -m "feat(web): workspace/open 切换实现 + 归还防 clobber + 集成测试"
```

---

### Task 5: stdio 双端注册 `workspace/list_dirs`、`workspace/open`

**Files:**
- Modify: `peri-tui/src/acp_stdio/session/control.rs`
- Modify: `peri-tui/src/acp_stdio/mod.rs`（注册链第 220-255 行）

**Interfaces:**
- Consumes: `dispatch::list_dirs`（Task 1）、`StdioContext.cwd`（context.rs:33）
- Produces: stdio 模式下 `workspace/list_dirs` 可用；`workspace/open` 返回「不支持」错误。

- [x] **Step 1: 在 `session/control.rs` 新增 handler**

在 `peri-tui/src/acp_stdio/session/control.rs` 中 `handle_list_files`（第 163 行附近）之后追加：

```rust
/// workspace/list_dirs 核心逻辑：列出目录的直接子目录（目录导航用）。
///
/// 经 `UntypedMessage` 注册，仅处理 `workspace/list_dirs`，其余方法透传。
pub(crate) async fn handle_list_dirs(
    _ctx: &StdioContext,
    req: UntypedMessage,
    responder: Responder<serde_json::Value>,
) -> Result<Handled<(UntypedMessage, Responder<serde_json::Value>)>, Error> {
    if req.method() != "workspace/list_dirs" {
        return Ok(Handled::No {
            message: (req, responder),
            retry: false,
        });
    }

    let params = req.params();
    let cwd = params.get("cwd").and_then(|v| v.as_str()).unwrap_or(".");
    let path = params.get("path").and_then(|v| v.as_str());

    let resp = peri_acp::dispatch::list_dirs(cwd, path)
        .map_err(|e| Error::invalid_request().data(e))?;
    let _ = responder.respond(resp);
    Ok(Handled::Yes)
}

/// workspace/open 核心逻辑：stdio 模式不支持目录切换，返回明确错误。
///
/// 经 `UntypedMessage` 注册，仅处理 `workspace/open`，其余方法透传。
pub(crate) async fn handle_open_workspace(
    _ctx: &StdioContext,
    req: UntypedMessage,
    responder: Responder<serde_json::Value>,
) -> Result<Handled<(UntypedMessage, Responder<serde_json::Value>)>, Error> {
    if req.method() != "workspace/open" {
        return Ok(Handled::No {
            message: (req, responder),
            retry: false,
        });
    }

    let _ = responder.respond(serde_json::json!({
        "error": { "code": -32601, "message": "workspace/open not supported in stdio mode" }
    }));
    Ok(Handled::Yes)
}
```

- [x] **Step 2: 在 `acp_stdio/mod.rs` 注册**

在 `peri-tui/src/acp_stdio/mod.rs` 的注册链中、`session/list_files` 注册块（第 244-255 行）之后追加：

```rust
        // ── workspace/list_dirs (custom extension：目录导航) ──
        .on_receive_request(
            {
                let ctx = ctx_clone.clone();
                async move |req: agent_client_protocol::UntypedMessage,
                            responder,
                            _cx: ConnectionTo<Client>| {
                    session::control::handle_list_dirs(&ctx, req, responder).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ── workspace/open (custom extension：stdio 不支持，返回明确错误) ──
        .on_receive_request(
            {
                let ctx = ctx_clone.clone();
                async move |req: agent_client_protocol::UntypedMessage,
                            responder,
                            _cx: ConnectionTo<Client>| {
                    session::control::handle_open_workspace(&ctx, req, responder).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
```

- [x] **Step 3: 编译**

Run: `cargo build -p peri-tui`
Expected: 无错误。

- [x] **Step 4: Commit**

```bash
git add peri-tui/src/acp_stdio/session/control.rs peri-tui/src/acp_stdio/mod.rs
git commit -m "feat(web): stdio 双端注册 workspace/list_dirs 与 workspace/open"
```

---

### Task 6: 前端目录导航面板

**Files:**
- Modify: `peri-tui/web-static/index.html`

**Interfaces:**
- Consumes: ACP 方法 `workspace/list_dirs`、`workspace/open`（返回 `{ok, cwd, reconnect}`）；前端既有 `Acp.rpc`、`Acp.connect`、`State.currentCwd`、`refreshSessions`。
- Produces: workspace 下拉旁「打开目录…」按钮 + 导航 modal（当前路径 / `..` / 子目录列表 / 路径输入 + 打开）。

- [x] **Step 1: 加 CSS（`#confirm-box` 样式区第 201-206 行之后）**

```css
            #dir-box { position: fixed; inset: 0; background: rgba(0,0,0,0.5); display: none;
                       align-items: center; justify-content: center; z-index: 105; }
            #dir-box .box { background: var(--panel); border: 1px solid var(--border); border-radius: 8px;
                            padding: 16px; width: 480px; max-width: 90vw; }
            #dir-box .dir-row { display: flex; gap: 8px; margin-bottom: 8px; }
            #dir-box #dir-path { flex: 1; background: var(--panel2); color: var(--fg);
                                 border: 1px solid var(--border); border-radius: 4px; padding: 6px 8px; }
            #dir-box #dir-list { max-height: 300px; overflow: auto; border: 1px solid var(--border);
                                 border-radius: 4px; padding: 4px; margin-bottom: 12px; }
            #dir-box .dnode { padding: 5px 8px; border-radius: 4px; cursor: pointer;
                              display: flex; align-items: center; gap: 6px; }
            #dir-box .dnode:hover { background: var(--panel2); }
            #dir-box .dnode .ic { width: 16px; text-align: center; opacity: .7; }
```

- [x] **Step 2: 加 HTML（`#confirm-box` 之后、第 322 行附近）**

```html
        <div id="dir-box"><div class="box">
            <div style="font-weight:600;margin-bottom:10px">打开目录</div>
            <div class="dir-row">
                <input type="text" id="dir-path" placeholder="/绝对/路径或相对当前目录" />
                <button class="btn" id="dir-parent" title="上级目录">..</button>
                <button class="btn primary" id="dir-open">打开</button>
            </div>
            <div id="dir-list"></div>
            <div class="acts"><button class="btn" id="dir-cancel">取消</button></div>
        </div></div>
```

- [x] **Step 3: workspace-bar 加按钮（第 237-239 行）**

```html
                <div id="workspace-bar">
                    <select id="workspace-select" title="工作区"></select>
                    <button class="btn" id="btn-open-dir" title="打开其他目录并在其中运行 peri">打开目录</button>
                </div>
```

- [x] **Step 4: 加 JS 逻辑（`renderWorkspaceSelect` 之后，`newSession` 之前）**

```js
        // ═══════════════ 目录导航 / 工作区切换 ═══════════════
        const DirNav = { current: null, parent: null, dirs: [] };

        async function openDirPanel() {
            $("dir-box").style.display = "flex";
            // 初始以当前活跃目录为 base；"./" 时省略 path（服务端返回活跃目录）
            const path = State.currentCwd && State.currentCwd !== "." ? State.currentCwd : null;
            await navDir(path);
        }

        async function navDir(path) {
            try {
                const res = await Acp.rpc(
                    "workspace/list_dirs",
                    path ? { path } : {},
                    "workspace/list_dirs");
                DirNav.current = res.current;
                DirNav.parent = res.parent || null;
                DirNav.dirs = res.dirs || [];
                renderDirList();
            } catch (e) {
                toast("目录列举失败: " + (e.message || JSON.stringify(e)));
            }
        }

        function renderDirList() {
            $("dir-path").value = DirNav.current || "";
            const list = $("dir-list");
            list.innerHTML = "";
            const add = (label, ic, fn) => {
                const d = document.createElement("div");
                d.className = "dnode";
                d.innerHTML = `<span class="ic">${ic}</span><span>${esc(label)}</span>`;
                d.onclick = fn;
                list.appendChild(d);
            };
            if (DirNav.parent) add(".. / " + DirNav.parent, "↰", () => navDir(DirNav.parent));
            DirNav.dirs.forEach((d) => add(d.name, "▸", () => navDir(d.path)));
            if (!DirNav.parent && DirNav.dirs.length === 0) add("（空目录）", "·", () => {});
        }

        async function confirmOpenDir() {
            const cwd = $("dir-path").value.trim();
            if (!cwd) { toast("请输入目录路径"); return; }
            try {
                const res = await Acp.rpc("workspace/open", { cwd }, "workspace/open");
                if (res && res.ok) {
                    $("dir-box").style.display = "none";
                    State.currentCwd = res.cwd || State.currentCwd;
                    // 切换目录后旧会话不再有效：清空当前会话，重连后 onOpen 拉新列表
                    State.currentId = null;
                    clearMessages();
                    $("main-title").textContent = "未选择会话";
                    // 触发重连：服务端已换新 config，onclose 的 3s 自动重连为兜底，
                    // 这里立即重连（connect 内会清掉自动重连定时器）
                    Acp.ws.close();
                    Acp.connect();
                } else {
                    toast("切换失败: " + JSON.stringify(res));
                }
            } catch (e) {
                toast("切换失败: " + (e.message || JSON.stringify(e)));
            }
        }
```

- [x] **Step 5: 绑定事件（`wireEvents` 内，workspace-select onchange 之后第 1633 行附近）**

```js
            $("btn-open-dir").onclick = openDirPanel;
            $("dir-cancel").onclick = () => { $("dir-box").style.display = "none"; };
            $("dir-open").onclick = confirmOpenDir;
            $("dir-parent").onclick = () => { if (DirNav.parent) navDir(DirNav.parent); };
            $("dir-path").addEventListener("keydown", (e) => {
                if (e.key === "Enter") { e.preventDefault(); confirmOpenDir(); }
            });
```

- [x] **Step 6: 手工验证**

```bash
cargo run -p peri-tui -- web --client --host 127.0.0.1 --port 8787
```
（在某个目录下启动后浏览器打开 http://127.0.0.1:8787）
1. 点「打开目录」→ 面板显示当前目录子目录（跳过 target/node_modules）。
2. 点 `..` 进入父目录；点子目录逐级下钻。
3. 路径输入框输入其他绝对路径回车 → 打开成功 → 连接重连，会话列表刷新为新目录的会话。
4. 输入不存在路径 → toast 报错，连接不掉。
5. 新目录下点「+ 新建」→ 会话在该目录创建（MCP/插件按新目录装配）。

- [x] **Step 7: Commit**

```bash
git add peri-tui/web-static/index.html
git commit -m "feat(web): 前端目录导航面板与工作区切换"
```

---

### Task 7: 收尾验证

**Files:** 无新改动（仅验证）。

- [x] **Step 1: 全量测试**

Run: `cargo test --workspace`（或至少 `cargo test -p peri-tui --lib && cargo test -p peri-acp --lib`）
Expected: 全部通过。

- [x] **Step 2: Clippy**

Run: `cargo clippy --workspace --all-targets -- -D warnings`
Expected: 无警告（含新增代码）。若 `WebWorkspaceSwitcher`/`TestWorkspaceSwitcher` 触发 `arc_with_non_send_sync` 或未使用字段警告，按 clippy 建议修正（如 `#[allow(dead_code)]` 不用于测试代码；结构体字段确实使用则忽略）。

- [x] **Step 3: 检查本计划是否覆盖 spec 全部需求**

对照 `docs/superpowers/specs/2026-08-07-web-workspace-switch-design.md`：
- §3.1 `workspace/list_dirs`（current/parent/dirs）→ Task 1、3、5
- §3.2 `workspace/open`（校验/cancel/重建/槽位/重连）→ Task 3、4
- §3.3 `session/new` cwd 强制 → Task 3
- §2.3 归还防 clobber → Task 4 Step 5
- §4 组件改动表全部覆盖 → Task 1-6
- §7 测试（单元 + WS 集成 + 前端手工）→ Task 1/3/4/6
