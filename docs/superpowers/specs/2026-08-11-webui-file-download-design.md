# Web 客户端文件管理：文件下载功能 — 设计

> 日期：2026-08-11
> 状态：已批准（设计评审后直接进入开发）

## 1. 目标

Web 客户端（`peri web --client`）右栏「文件」tab 的文件树支持**下载单个文件**到本地浏览器下载目录。

- 范围：仅单个文件（**不含目录**打包）；目录节点无下载入口。
- **支持二进制文件**（图片、压缩包等）——按原始字节读取，非文本截断。
- 入口：仅文件树每个文件节点（hover 显示下载按钮）；编辑器不加。
- 大小上限：50MB，超过返回明确错误（防 base64 大帧撑爆 WS/内存）。

## 2. 传输方案：新增 ACP RPC `session/download_file`

采用 base64 over WS（方案 A，已评审确认）：

- 零新增攻击面：走既有 WS ACP 通道，与 `session/read_file` / `peri/shell` 同一信任层级，无 HTTP 端点 / CORS / Origin 问题（服务默认绑定 0.0.0.0，新增 HTTP 下载端点会扩大暴露面）。
- 复用既有 `resolve_path` 穿越防护与 JSON-RPC 帧模型，架构同构。

### 2.1 协议

- 请求：`{ "cwd"?: string, "path": string }`，`cwd` 默认 `"."`；`path` 相对 `cwd` 解析（与 `session/read_file` 参数口径一致）。
- 响应：`{ "filename": string, "mime": string, "size": number, "base64": string }`。
- 失败（Err）：目录入参、文件不存在、超过 50MB 上限、路径穿越/逃逸。

### 2.2 后端实现

**`peri-middlewares/src/at_mention/file_reader.rs`** 新增：

```rust
/// 读取文件原始字节（二进制安全）。路径校验/穿越防护与 read_file_content 共用 resolve_path。
pub fn read_file_bytes(base_dir: &Path, path: &str) -> Option<Vec<u8>>
```

- `fs::read` 读原始字节，不做 UTF-8 解码、不截断。

**新文件 `peri-acp/src/dispatch/download_file.rs`**：

- `pub struct FileDownload { filename: String, mime: String, size: usize, bytes: Vec<u8> }`
- `pub fn download_file(cwd: &str, path: &str) -> Result<FileDownload, String>`
  - `fs::metadata` 预检：目录拒绝、`len > MAX_DOWNLOAD_BYTES`（50MB）拒绝。
  - `read_file_bytes` 读取 → base64 → 组装响应。
  - `filename` = path 最后一段；`mime` 由扩展名小表推导，兜底 `application/octet-stream`。
- `pub use` 挂到 `dispatch/mod.rs`。
- `peri-acp/Cargo.toml` 新增依赖 `base64 = { version = "0.22", features = ["alloc"] }`（workspace 已有该版本，仅复用）。

**`peri-tui/src/acp_server/requests.rs`**：`session/read_file` 分支旁注册 `"session/download_file"`：

```rust
"session/download_file" => {
    let cwd = dispatch::param_str(params, "cwd", ".");
    let path = params.get("path").and_then(|v| v.as_str())
        .ok_or_else(|| AcpError::new(-32602, "missing path"))?;
    dispatch::download_file(cwd, path).map_err(|e| AcpError::new(-32603, e))
}
```

## 3. 前端：文件树下载按钮

### 3.1 渲染

`renderDir()` 文件节点追加下载按钮，`stopPropagation` 防止触发 `openFile`：

```html
<div class="fnode file" data-path="...">
  <span class="ic">·</span>
  <span class="nm">name</span>
  <button class="dl" title="下载">⤓</button>
</div>
```

目录节点（`is_dir`）不加按钮。

### 3.2 CSS

- `.fnode .dl` 默认 `visibility:hidden`，`.fnode:hover .dl` 显示；按钮小尺寸、无边框、hover 高亮 accent。

### 3.3 JS `downloadFile(path)`

1. `Acp.rpc("session/download_file", { cwd: State.currentCwd, path }, "download_file")`。
2. `atob` 解码 base64 → `Uint8Array` → `Blob([bytes], { type: res.mime })`。
3. `<a download>` + `URL.createObjectURL` 触发下载（与会话导出 `downloadBlob` 同模式），5s 后 `revokeObjectURL`。
4. 成功 `toast("已下载 <filename>")`；失败 `toast("下载失败: ...")`。

## 4. 测试

- `read_file_bytes`：普通文件、二进制文件（非 UTF-8 字节往返）、不存在 → `None`、穿越路径 → `None`。
- `download_file`：二进制往返（base64 解码还原一致）、`../` 穿越拒绝、目录拒绝、不存在报错、超 50MB 报错、mime/filename 推导。
- 前端：无 JS 测试基建，手动验证（文本 + 二进制各一）。

## 5. 改动范围

- `peri-middlewares/src/at_mention/file_reader.rs`（+`read_file_bytes` 及测试）
- `peri-acp/src/dispatch/download_file.rs`（新增 + 测试）
- `peri-acp/src/dispatch/mod.rs`
- `peri-tui/src/acp_server/requests.rs`（注册分发）
- `peri-tui/web-static/index.html`（下载按钮 + `downloadFile`）
