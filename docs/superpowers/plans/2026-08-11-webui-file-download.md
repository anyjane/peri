# Web 客户端文件管理：文件下载功能 实现计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Web 客户端右栏「文件」tab 文件树支持下载单个文件（含二进制），经新增 ACP RPC `session/download_file` 以 base64 返回原始字节。

**Architecture:** `peri-middlewares` 新增 `read_file_bytes`（复用 `resolve_path` 穿越防护，二进制安全）→ `peri-acp` 新增 `dispatch::download_file`（metadata 预检目录/50MB 上限 → base64 编码 → `{filename, mime, size, base64}`）→ `peri-tui` 在 `session/read_file` 分支旁注册 RPC → 前端文件树文件节点 hover 显示下载按钮，`atob` 解码为 Blob 触发浏览器下载。走既有 WS ACP 通道，零新增 HTTP 攻击面。

**Tech Stack:** Rust（tokio + serde_json + base64 0.22，workspace 已有该版本）、单文件前端 `web-static/index.html`（原生 JS，零依赖）。

## Global Constraints

- 范围仅单个文件，**不含目录**（目录节点无下载入口、服务端目录入参报错）。
- 支持二进制：原始字节读取（`fs::read`），**不**做 UTF-8 解码、不截断。
- 大小上限 `MAX_DOWNLOAD_BYTES = 50 * 1024 * 1024`（50MiB），超限报错。
- 路径校验与 `session/read_file` 同语义：复用 `peri_middlewares::at_mention::file_reader::resolve_path`（拒绝绝对路径、拒绝 `..` 逃逸、canonicalize + `starts_with` 包含校验）。
- 前端文件节点点击（打开文件）与下载按钮互不干扰：下载按钮 `stopPropagation`。
- 入口仅文件树，编辑器不加下载按钮。
- 提交信息遵循仓库惯例并附 `Co-Authored-By: deepseek-v4-flash <deepseek-ai@claude-code-best.win>`。

---

### Task 1: `peri-middlewares` 新增 `read_file_bytes`（二进制读取）

**Files:**
- Modify: `peri-middlewares/src/at_mention/file_reader.rs`（`read_file_content` 之后插入）
- Test: `peri-middlewares/src/at_mention/file_reader_test.rs`

**Interfaces:**
- Produces: `pub fn read_file_bytes(base_dir: &Path, path: &str) -> Option<Vec<u8>>` —— 读取原始字节；目录/不存在/路径穿越返回 `None`。Task 2 依赖此签名。

- [ ] **Step 1: 写失败测试**

在 `peri-middlewares/src/at_mention/file_reader_test.rs` 末尾追加：

```rust
#[test]
fn test_read_file_bytes_full_content() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("a.txt"), b"hello world\n").unwrap();
    let bytes = read_file_bytes(dir.path(), "a.txt").unwrap();
    assert_eq!(bytes, b"hello world\n");
}

#[test]
fn test_read_file_bytes_binary() {
    // 全字节序列（含非 UTF-8）：二进制文件往返一致
    let dir = tempdir().unwrap();
    let payload: Vec<u8> = (0u8..=255).collect();
    fs::write(dir.path().join("bin.dat"), &payload).unwrap();
    let bytes = read_file_bytes(dir.path(), "bin.dat").unwrap();
    assert_eq!(bytes, payload);
}

#[test]
fn test_read_file_bytes_traversal_and_missing_returns_none() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("a.txt"), "x").unwrap();
    assert!(read_file_bytes(dir.path(), "../../../etc/passwd").is_none(), "穿越应拒绝");
    assert!(read_file_bytes(dir.path(), "nope.txt").is_none(), "不存在应返回 None");
    assert!(read_file_bytes(dir.path(), "a.txt/..").is_none(), "逃逸路径应拒绝");
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test -p peri-middlewares --lib read_file_bytes -- --nocapture`
Expected: 编译失败 —— `cannot find function read_file_bytes`（未实现）。测试名用 ASCII snake_case（本文件既有测试命名惯例；CJK 名含大写 ASCII 会触发 `non_snake_case`，CI clippy `-D warnings` 会失败）。

- [ ] **Step 3: 实现 `read_file_bytes`**

在 `peri-middlewares/src/at_mention/file_reader.rs` 的 `read_file_content` 函数之后（`resolve_path` 定义之前）插入：

```rust
/// 读取文件原始字节（二进制安全）。路径校验/穿越防护与 `read_file_content` 共用
/// `resolve_path`；不做 UTF-8 解码、不截断。目录/不存在/穿越返回 `None`。
pub fn read_file_bytes(base_dir: &Path, path: &str) -> Option<Vec<u8>> {
    let resolved = resolve_path(base_dir, path)?;
    if !resolved.is_file() {
        return None;
    }
    fs::read(&resolved).ok()
}
```

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test -p peri-middlewares --lib read_file_bytes`
Expected: 3 个新测试 PASS，既有 file_reader 测试不受影响。

- [ ] **Step 5: 提交**

```bash
git add peri-middlewares/src/at_mention/file_reader.rs peri-middlewares/src/at_mention/file_reader_test.rs
git commit -m "feat(middlewares): file_reader 新增 read_file_bytes 二进制读取

复用 resolve_path 穿越防护，为 web 文件下载提供原始字节读取。
含二进制/穿越/不存在 3 个单测。

Co-Authored-By: deepseek-v4-flash <deepseek-ai@claude-code-best.win>"
```

---

### Task 2: `peri-acp` 新增 `session/download_file` dispatch（base64）

**Files:**
- Modify: `peri-acp/Cargo.toml`（[dependencies] 加 base64）
- Create: `peri-acp/src/dispatch/download_file.rs`
- Modify: `peri-acp/src/dispatch/mod.rs`（注册模块与 re-export）
- Test: 内嵌于 `download_file.rs` 的 `#[cfg(test)] mod tests`

**Interfaces:**
- Consumes: `peri_middlewares::at_mention::read_file_bytes`（Task 1）。
- Produces: `pub fn download_file(cwd: &str, path: &str) -> Result<serde_json::Value, String>`，响应 `{filename: String, mime: String, size: usize, base64: String}`；目录/不存在/穿越/超 50MiB 返回 Err。Task 3 在 `handle_request` 中调用它。

- [ ] **Step 1: 添加 base64 依赖**

修改 `peri-acp/Cargo.toml`，在 `[dependencies]` 段末尾（`url.workspace = true` 之后）追加：

```toml
base64 = { version = "0.22", features = ["alloc"] }
```

Run: `cargo check -p peri-acp`
Expected: 编译通过（base64 0.22 已在 workspace Cargo.lock）。

- [ ] **Step 2: 写失败测试**

创建 `peri-acp/src/dispatch/download_file.rs`，先只写入测试模块与模块文档注释（实现缺失 → 编译失败）：

```rust
//! session/download_file dispatch — 原始字节读取下载（支持二进制）。
//!
//! 复用 `read_file_bytes`（自带路径穿越防护），返回 base64 编码内容；
//! 目录/不存在/超大小上限返回 Err。参数口径与 `session/read_file` 一致。

use std::path::Path;

use base64::Engine;
use peri_middlewares::at_mention::read_file_bytes;

/// 下载大小上限：超过返回错误（防 base64 大帧撑爆 WS/内存）。
const MAX_DOWNLOAD_BYTES: u64 = 50 * 1024 * 1024;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_download_file_二进制往返() {
        let dir = tempfile::TempDir::new().unwrap();
        let payload: Vec<u8> = (0u8..=255).collect();
        std::fs::write(dir.path().join("bin.dat"), &payload).unwrap();

        let value = download_file(dir.path().to_str().unwrap(), "bin.dat").unwrap();
        assert_eq!(value["filename"], "bin.dat");
        assert_eq!(value["size"], 256);
        assert_eq!(value["mime"], "application/octet-stream");

        let base64 = value["base64"].as_str().unwrap();
        let decoded = base64::engine::general_purpose::STANDARD.decode(base64).unwrap();
        assert_eq!(decoded, payload, "base64 解码应还原原始字节");
    }

    #[test]
    fn test_download_file_文件名与mime推导() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap(); // fs::write 不创建父目录
        std::fs::write(dir.path().join("src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(dir.path().join("pic.png"), [0x89u8, 0x50, 0x4e, 0x47]).unwrap();

        let v = download_file(dir.path().to_str().unwrap(), "src/main.rs").unwrap();
        assert_eq!(v["filename"], "main.rs", "filename 取路径最后一段");
        assert_eq!(v["mime"], "text/plain");

        let v = download_file(dir.path().to_str().unwrap(), "pic.png").unwrap();
        assert_eq!(v["mime"], "image/png");
    }

    #[test]
    fn test_download_file_目录穿越与不存在() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("a.txt"), "x").unwrap();

        let err = download_file(dir.path().to_str().unwrap(), "sub").unwrap_err();
        assert!(err.contains("directory"), "目录应报错: {err}");

        let err = download_file(dir.path().to_str().unwrap(), "../etc/passwd").unwrap_err();
        assert!(err.contains("not found"), "穿越应报错: {err}");

        let err = download_file(dir.path().to_str().unwrap(), "nope.txt").unwrap_err();
        assert!(err.contains("not found"), "不存在应报错: {err}");
    }

    #[test]
    fn test_download_file_超大小上限() {
        let dir = tempfile::TempDir::new().unwrap();
        // 稀疏文件避免真实分配 50MiB+；metadata 预检即拒绝，不读入内存
        let f = std::fs::File::create(dir.path().join("big.bin")).unwrap();
        f.set_len(MAX_DOWNLOAD_BYTES + 1).unwrap();

        let err = download_file(dir.path().to_str().unwrap(), "big.bin").unwrap_err();
        assert!(err.contains("too large"), "超限应报错: {err}");
    }
}
```

- [ ] **Step 3: 运行测试确认失败**

Run: `cargo test -p peri-acp --lib download_file`
Expected: 编译失败 —— `cannot find function download_file`。

- [ ] **Step 4: 实现 `download_file` 与 mime 推导**

在 `download_file.rs` 的 `const MAX_DOWNLOAD_BYTES` 定义之后、**测试模块之前**插入两个函数（imports/const 已在 Step 2 写入，**不要重复粘贴**）：

```rust
/// 文件名 → MIME 小表（代码/文本统一 text/plain，兜底 octet-stream）。
fn mime_for_path(name: &str) -> &'static str {
    let ext = name
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "txt" | "md" | "markdown" | "log" | "toml" | "yaml" | "yml" | "json" | "xml" | "csv"
        | "rs" | "py" | "go" | "ts" | "tsx" | "jsx" | "js" | "mjs" | "c" | "h" | "cpp" | "hpp"
        | "java" | "rb" | "sh" | "html" | "htm" | "css" | "svg" => "text/plain",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "gz" | "tgz" => "application/gzip",
        "tar" => "application/x-tar",
        _ => "application/octet-stream",
    }
}

/// `session/download_file`：返回 `{filename, mime, size, base64}`。
pub fn download_file(cwd: &str, path: &str) -> Result<serde_json::Value, String> {
    let base = Path::new(cwd);
    let resolved = base.join(path);

    // metadata 预检（先于读取）：目录拒绝、大小上限。路径不存在统一交给
    // read_file_bytes 报 "file not found or outside workspace"（穿越路径在此
    // 不会误放行——真正的访问控制在 read_file_bytes 的 resolve_path）。
    let meta = match std::fs::metadata(&resolved) {
        Ok(m) => m,
        Err(_) => return Err(format!("file not found or outside workspace: {path}")),
    };
    if meta.is_dir() {
        return Err(format!("cannot download a directory: {path}"));
    }
    if meta.len() > MAX_DOWNLOAD_BYTES {
        return Err(format!(
            "file too large to download: {path} ({} bytes, limit {} MiB)",
            meta.len(),
            MAX_DOWNLOAD_BYTES / 1024 / 1024
        ));
    }

    let bytes = read_file_bytes(base, path)
        .ok_or_else(|| format!("file not found or outside workspace: {path}"))?;

    let filename = Path::new(path)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path.to_string());

    Ok(serde_json::json!({
        "filename": filename,
        "mime": mime_for_path(&filename),
        "size": bytes.len(),
        "base64": base64::engine::general_purpose::STANDARD.encode(&bytes),
    }))
}
```

- [ ] **Step 5: 注册 dispatch 模块**

修改 `peri-acp/src/dispatch/mod.rs`：

- 在 `pub mod commands;`（行 10）之后加 `pub mod download_file;`
- 在 `pub use read_file::read_file;`（行 59）之后加 `pub use download_file::download_file;`

- [ ] **Step 6: 运行测试确认通过**

Run: `cargo test -p peri-acp --lib download_file`
Expected: 4 个新测试 PASS。

- [ ] **Step 7: 提交**

```bash
git add peri-acp/Cargo.toml peri-acp/src/dispatch/download_file.rs peri-acp/src/dispatch/mod.rs
git commit -m "feat(acp): session/download_file dispatch — 原始字节 base64 下载

复用 read_file_bytes 穿越防护；metadata 预检目录/50MiB 上限；
filename/mime 由路径推导。含 4 个单测。

Co-Authored-By: deepseek-v4-flash <deepseek-ai@claude-code-best.win>"
```

---

### Task 3: `peri-tui` 注册 `session/download_file` RPC

**Files:**
- Modify: `peri-tui/src/acp_server/requests.rs`（`session/read_file` 分支后插入）
- Test: `peri-tui/src/acp_server/requests_test.rs`

**Interfaces:**
- Consumes: `dispatch::download_file`（Task 2），签名 `(cwd: &str, path: &str) -> Result<Value, String>`。
- Produces: `handle_request` 支持 `"session/download_file"`，参数 `{cwd?: string, path: string}`，成功 `{filename, mime, size, base64}`，失败 Err(-32603) 携带原因。

- [ ] **Step 1: 写失败测试**

在 `peri-tui/src/acp_server/requests_test.rs` 中，找到 `// ── peri/git_commit` 注释之前（约行 1100 前）追加：

```rust
// ── session/download_file：文件下载（base64） ───────────────────────────────

/// 原始字节（含非 UTF-8）经 handle_request 返回 base64，解码还原一致。
#[tokio::test]
async fn test_download_file_经handle_request返回base64() {
    use base64::Engine;
    let tmp = tempfile::TempDir::new().unwrap();
    let payload: Vec<u8> = (0u8..=255).collect();
    std::fs::write(tmp.path().join("bin.dat"), &payload).unwrap();

    let provider_cfg = make_provider_config("p1", "openai", "sk-test", "gpt-4o");
    let peri_config = make_peri_config_with_provider(provider_cfg.clone());
    let provider = LlmProvider::from_config(&peri_config).unwrap();
    let cfg = make_server_config(peri_config, provider, &tmp);
    let mut sessions = HashMap::new();
    let transport: Arc<dyn peri_acp::transport::AcpTransport> = Arc::new(MockTransport);

    let result = handle_request(
        "session/download_file",
        &json!({ "cwd": tmp.path(), "path": "bin.dat" }),
        &cfg,
        &mut sessions,
        &transport,
    )
    .await
    .unwrap();

    assert_eq!(result["filename"], "bin.dat");
    assert_eq!(result["size"], 256);
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(result["base64"].as_str().unwrap())
        .unwrap();
    assert_eq!(decoded, payload, "base64 解码应还原原始字节");
}

/// 缺 path 参数 → -32602 错误。
#[tokio::test]
async fn test_download_file_缺path参数报错() {
    let tmp = tempfile::TempDir::new().unwrap();
    let provider_cfg = make_provider_config("p1", "openai", "sk-test", "gpt-4o");
    let peri_config = make_peri_config_with_provider(provider_cfg.clone());
    let provider = LlmProvider::from_config(&peri_config).unwrap();
    let cfg = make_server_config(peri_config, provider, &tmp);
    let mut sessions = HashMap::new();
    let transport: Arc<dyn peri_acp::transport::AcpTransport> = Arc::new(MockTransport);

    let err = handle_request(
        "session/download_file",
        &json!({ "cwd": tmp.path() }),
        &cfg,
        &mut sessions,
        &transport,
    )
    .await
    .unwrap_err();
    assert!(err.message.contains("missing path"), "应提示缺 path: {:?}", err);
}
```

注意：`requests_test.rs` 顶部**未**引入 `base64::Engine`，两个测试函数内各自 `use base64::Engine;`（`STANDARD.decode` 需要 Engine trait 在作用域内）。

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test -p peri-tui --lib download_file`
Expected: 编译失败 —— `cannot find function download_file`（`dispatch::download_file` 未注册）。

- [ ] **Step 3: 实现 RPC 分支**

在 `peri-tui/src/acp_server/requests.rs` 的 `"session/read_file"` 分支（行 481-490）之后插入：

```rust
        "session/download_file" => {
            let cwd = dispatch::param_str(params, "cwd", ".");
            let path = params
                .get("path")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AcpError::new(-32602, "missing path"))?;
            dispatch::download_file(cwd, path).map_err(|e| AcpError::new(-32603, e))
        }
```

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test -p peri-tui --lib download_file`
Expected: 2 个新测试 PASS。

- [ ] **Step 5: 提交**

```bash
git add peri-tui/src/acp_server/requests.rs peri-tui/src/acp_server/requests_test.rs
git commit -m "feat(web): 注册 session/download_file RPC

与 session/read_file 同参数口径（cwd 默认 .，path 必填），
复用 dispatch::download_file。含 2 个 handle_request 级单测。

Co-Authored-By: deepseek-v4-flash <deepseek-ai@claude-code-best.win>"
```

---

### Task 4: 前端文件树下载按钮

**Files:**
- Modify: `peri-tui/web-static/index.html`

**Interfaces:**
- Consumes: `session/download_file` RPC（Task 3），响应 `{filename, mime, size, base64}`；既有 `Acp.rpc(method, params, label)`、`State.currentCwd`、`toast(msg)`、`esc(s)`、`renderDir(dirPath, entries, el)`、`openFile(path)`。

- [ ] **Step 1: 添加下载按钮 CSS**

在 `peri-tui/web-static/index.html` 的 `.fnode.dir .nm { color: var(--accent); }`（行 184）之后插入：

```css
            .fnode .dlbtn { visibility: hidden; margin-left: auto; border: none; background: none;
                            color: var(--dim); cursor: pointer; font-size: 12px; padding: 0 4px;
                            line-height: 1; border-radius: 3px; }
            .fnode:hover .dlbtn { visibility: visible; }
            .fnode .dlbtn:hover { color: var(--accent); background: var(--panel2); }
```

> 注意：类名用 `dlbtn` 而非 `dl` —— diff 面板已有无作用域的 `.dl` 规则（`min-height:18px`/`display:flex`），同名会继承导致文件行比目录行高 ~2px（final review 已按此修正）。

- [ ] **Step 2: 文件节点渲染加下载按钮**

修改 `renderDir()` 中文件节点模板（行 1581-1582）：

```js
                return `<div class="fnode file" data-path="${esc(full)}"><span class="ic">·</span>
                    <span class="nm">${esc(e.name)}</span><button class="dlbtn" title="下载">⤓</button></div>`;
```

- [ ] **Step 3: 绑定下载按钮事件**

修改 `renderDir()` 中文件节点 onclick 绑定（行 1600-1605）：

```js
            el.querySelectorAll(".fnode.file").forEach((node) => {
                node.onclick = (ev) => {
                    ev.stopPropagation();
                    openFile(node.dataset.path);
                };
                // 下载按钮：stopPropagation 防止触发 openFile
                node.querySelector(".dlbtn").onclick = (ev) => {
                    ev.stopPropagation();
                    downloadFile(node.dataset.path);
                };
            });
```

- [ ] **Step 4: 实现 `base64ToBytes` 与 `downloadFile`**

在 `openFile` 函数结束（行 1631 `}` 之后）插入：

```js
        // base64 → Uint8Array（逐字符解码，避免大字符串拆分递归爆栈）
        function base64ToBytes(b64) {
            const bin = atob(b64);
            const bytes = new Uint8Array(bin.length);
            for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
            return bytes;
        }

        async function downloadFile(path) {
            try {
                const res = await Acp.rpc("session/download_file",
                    { cwd: State.currentCwd, path }, "download_file");
                const blob = new Blob([base64ToBytes(res.base64)],
                    { type: res.mime || "application/octet-stream" });
                const a = document.createElement("a");
                a.href = URL.createObjectURL(blob);
                a.download = res.filename || path.split("/").pop() || "download";
                a.click();
                setTimeout(() => URL.revokeObjectURL(a.href), 5000);
                toast(`已下载 ${res.filename}`);
            } catch (e) { toast("下载失败: " + (e && e.message)); }
        }
```

- [ ] **Step 5: 构建验证（HTML 内嵌）**

Run: `cargo build -p peri-tui`
Expected: 编译通过（`include_str!` 内嵌更新后的 index.html）。

- [ ] **Step 6: 手动验证**

`cargo run -p peri-tui -- web --client`（或既有 dev 流程）打开浏览器：
1. 右栏「文件」tab，hover 文件节点出现 ⤓ 按钮。
2. 点击文本文件 → 浏览器下载，内容与文件一致。
3. 点击二进制文件（如 png）→ 下载的图片可正常打开。
4. 点击目录节点 → 无下载按钮，展开正常。
5. 下载按钮点击不触发打开编辑器。

- [ ] **Step 7: 提交**

```bash
git add peri-tui/web-static/index.html
git commit -m "feat(web): 文件树文件节点下载按钮

hover 显示 ⤓，RPC session/download_file 获取 base64 → Blob 触发浏览器下载。
stopPropagation 不与打开文件冲突。

Co-Authored-By: deepseek-v4-flash <deepseek-ai@claude-code-best.win>"
```

---

### Task 5: 全量回归

- [ ] **Step 1: 全量测试**

Run: `cargo test -p peri-middlewares --lib file_reader && cargo test -p peri-acp --lib download_file && cargo test -p peri-tui --lib download_file`
Expected: 全部 PASS。

- [ ] **Step 2: clippy 门禁**

Run: `cargo clippy --workspace --all-targets -- -D warnings`
Expected: 无警告。

- [ ] **Step 3: 提交（如有残留改动）**

```bash
git status
git add -A
git commit -m "chore: 文件下载功能全量回归通过
Co-Authored-By: deepseek-v4-flash <deepseek-ai@claude-code-best.win>"
```
