//! session/download_file dispatch — 原始字节读取下载（支持二进制）。
//!
//! 复用 `read_file_bytes`（自带路径穿越防护），返回 base64 编码内容；
//! 目录/不存在/超大小上限返回 Err。参数口径与 `session/read_file` 一致。

use std::path::Path;

use base64::Engine;
use peri_middlewares::at_mention::read_file_bytes;

/// 下载大小上限：超过返回错误（防 base64 大帧撑爆 WS/内存）。
const MAX_DOWNLOAD_BYTES: u64 = 50 * 1024 * 1024;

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
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(dir.path().join("pic.png"), [0x89u8, 0x50, 0x4e, 0x47]).unwrap();

        let v = download_file(dir.path().to_str().unwrap(), "src/main.rs").unwrap();
        assert_eq!(v["filename"], "main.rs", "filename 取路径最后一段");
        assert_eq!(v["mime"], "text/plain");

        let v = download_file(dir.path().to_str().unwrap(), "pic.png").unwrap();
        assert_eq!(v["mime"], "image/png");
    }

    #[test]
    fn test_download_file_路径解析与不存在() {
        let dir = tempfile::TempDir::new().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(cwd.join("sub")).unwrap();
        std::fs::write(dir.path().join("a.txt"), "x").unwrap();
        std::fs::write(cwd.join("sibling.bin"), b"\x00\x01").unwrap();

        let err = download_file(cwd.to_str().unwrap(), "sub").unwrap_err();
        assert!(err.contains("directory"), "目录应报错: {err}");

        // 绝对路径仍被拒绝
        let err = download_file(cwd.to_str().unwrap(), "/etc/hostname").unwrap_err();
        assert!(err.contains("not found"), "绝对路径应报错: {err}");

        // 允许 `..` 逃逸下载父目录文件
        let v = download_file(cwd.to_str().unwrap(), "../a.txt").unwrap();
        assert_eq!(v["filename"], "a.txt");

        let err = download_file(cwd.to_str().unwrap(), "nope.txt").unwrap_err();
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
