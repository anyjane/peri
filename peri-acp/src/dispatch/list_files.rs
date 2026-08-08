//! session/list_files dispatch — 结构化目录树列举。
//!
//! `path` 相对 `cwd`（默认 "."），路径解析统一走 `super::resolve_base`
//! （base 由客户端自选，与 `list_dirs`/`workspace/open` 的本地可浏览语义一致）。

use peri_middlewares::tools::filesystem::list_files_structured;

use super::resolve_base;

/// `session/list_files`：返回 `{entries: [...], truncated}`。
pub fn list_files(
    cwd: &str,
    path: Option<&str>,
    max_depth: Option<usize>,
    name_filter: Option<&str>,
) -> Result<serde_json::Value, String> {
    let base = resolve_base(cwd, path)?;
    if !base.is_dir() {
        // 与 list_dirs 一致：对文件路径显式报错，而非静默返回空列表
        return Err(format!("not a directory: {}", base.display()));
    }
    let out = list_files_structured(&base, max_depth, name_filter);
    Ok(serde_json::json!({
        "entries": out.entries,
        "truncated": out.truncated,
    }))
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
        assert!(
            !paths.iter().any(|p| p.starts_with("target")),
            "应跳过 target"
        );
        assert!(entries
            .iter()
            .any(|e| e["name"] == "src" && e["is_dir"] == true));
    }

    #[test]
    fn test_list_files_浏览任意路径_不存在报错() {
        let dir = tempfile::TempDir::new().unwrap();
        make_tree(dir.path());

        // 本地全盘可浏览：`..` 相对路径解析到上层目录（不再有 escapes 拦截）
        let value = list_files(dir.path().to_str().unwrap(), Some("../"), None, None).unwrap();
        assert!(value["entries"].is_array());

        // 文件路径 → 显式报错（而非静默空列表）
        let err = list_files(
            dir.path().to_str().unwrap(),
            Some("src/main.rs"),
            None,
            None,
        )
        .unwrap_err();
        assert!(err.contains("not a directory"), "实际: {err}");

        // 不存在的路径 → not found
        let err = list_files(dir.path().to_str().unwrap(), Some("nope"), None, None).unwrap_err();
        assert!(err.contains("cannot access"), "实际: {err}");
    }
}
