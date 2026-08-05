//! session/list_files dispatch — 结构化目录树列举。
//!
//! `path` 相对 `cwd`（默认 "."），经 canonicalize + starts_with 防护限制在
//! 工作区内（与 `read_file_content` 的穿越防护口径一致）。

use std::path::{Path, PathBuf};

use peri_middlewares::tools::filesystem::list_files_structured;

/// 解析 `cwd`/`path` 为规范化路径，并校验在 cwd 内。
fn resolve_within(cwd: &str, sub: Option<&str>) -> Result<PathBuf, String> {
    let base = match sub {
        Some(p) => Path::new(cwd).join(p),
        None => Path::new(cwd).to_path_buf(),
    };
    let canonical = base
        .canonicalize()
        .map_err(|_| format!("path not found: {}", sub.unwrap_or(".")))?;
    let canonical_cwd = Path::new(cwd)
        .canonicalize()
        .map_err(|_| "workspace cwd not found".to_string())?;
    if !canonical.starts_with(&canonical_cwd) {
        return Err("path escapes workspace".to_string());
    }
    Ok(canonical)
}

/// `session/list_files`：返回结构化条目 `{entries: [{path, name, is_dir, size, modified}]}`。
pub fn list_files(
    cwd: &str,
    path: Option<&str>,
    max_depth: Option<usize>,
    name_filter: Option<&str>,
) -> Result<serde_json::Value, String> {
    let base = resolve_within(cwd, path)?;
    let entries = list_files_structured(&base, max_depth, name_filter);
    Ok(serde_json::json!({ "entries": entries }))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn make_tree(base: &std::path::Path) {
        fs::create_dir_all(base.join("src")).unwrap();
        fs::write(base.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::create_dir_all(base.join("target")).unwrap();
        fs::write(base.join("target/x"), "ignored\n").unwrap();
    }

    #[test]
    fn test_list_files_返回结构化条目并跳过忽略目录() {
        let dir = tempfile::TempDir::new().unwrap();
        make_tree(dir.path());

        let value = list_files(dir.path().to_str().unwrap(), None, None, None).unwrap();
        let entries = value["entries"].as_array().unwrap();
        let paths: Vec<&str> = entries
            .iter()
            .map(|e| e["path"].as_str().unwrap())
            .collect();
        assert!(paths.contains(&"src/main.rs"));
        assert!(!paths.iter().any(|p| p.starts_with("target")), "应跳过 target");
        assert!(entries.iter().any(|e| e["name"] == "src" && e["is_dir"] == true));
    }

    #[test]
    fn test_list_files_穿越防护() {
        let dir = tempfile::TempDir::new().unwrap();
        make_tree(dir.path());

        // 试图逃逸 cwd
        let err = list_files(dir.path().to_str().unwrap(), Some("../"), None, None).unwrap_err();
        assert!(err.contains("escapes") || err.contains("not found"));
    }
}
