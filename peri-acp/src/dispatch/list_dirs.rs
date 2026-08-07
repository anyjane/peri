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
