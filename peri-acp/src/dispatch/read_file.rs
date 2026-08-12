//! session/read_file dispatch — 读取文件内容（支持行范围）。
//!
//! 复用 `read_file_content`（自带路径穿越防护 / MAX_LINES 截断 / 目录列表），
//! `path` 相对 `cwd`（默认 "."），必须位于工作区内。

use std::path::Path;

use peri_middlewares::at_mention::read_file_content;

/// `session/read_file`：返回 `{content, total_lines, truncated, is_dir}`。
pub fn read_file(
    cwd: &str,
    path: &str,
    offset: Option<usize>,
    limit: Option<usize>,
) -> Result<serde_json::Value, String> {
    let fc = read_file_content(Path::new(cwd), path, offset, limit)
        .ok_or_else(|| format!("file not found or outside workspace: {path}"))?;
    Ok(serde_json::json!({
        "path": fc.path,
        "content": fc.content,
        "total_lines": fc.total_lines,
        "truncated": fc.truncated,
        "is_dir": fc.is_dir,
        // 行范围透传：前端按此渲染起始行号（range 请求时 line_start != 1）
        "line_start": fc.line_start,
        "line_end": fc.line_end,
    }))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn make_tree(base: &std::path::Path) {
        fs::create_dir_all(base.join("src")).unwrap();
        let content: String = (1..=50).map(|i| format!("line {i}\n")).collect();
        fs::write(base.join("src/main.rs"), content).unwrap();
    }

    #[test]
    fn test_read_file_返回内容与总行数() {
        let dir = tempfile::TempDir::new().unwrap();
        make_tree(dir.path());

        let value = read_file(dir.path().to_str().unwrap(), "src/main.rs", None, None).unwrap();
        assert_eq!(value["total_lines"], 50);
        assert_eq!(value["truncated"], false);
        assert!(value["content"].as_str().unwrap().contains("line 1"));
    }

    #[test]
    fn test_read_file_行范围() {
        let dir = tempfile::TempDir::new().unwrap();
        make_tree(dir.path());

        let value = read_file(
            dir.path().to_str().unwrap(),
            "src/main.rs",
            Some(1),
            Some(3),
        )
        .unwrap();
        let content = value["content"].as_str().unwrap();
        assert!(
            content.starts_with("line 1\nline 2\nline 3"),
            "实际: {content}"
        );
        assert_eq!(value["total_lines"], 50, "total_lines 应为文件全量行数");
    }

    #[test]
    fn test_read_file_路径解析与不存在() {
        let dir = tempfile::TempDir::new().unwrap();
        let cwd = dir.path().join("project");
        make_tree(&cwd);
        std::fs::write(dir.path().join("sibling.txt"), "sib").unwrap();

        // 绝对路径仍被拒绝（相对 cwd 解析是唯一入口）
        assert!(read_file(cwd.to_str().unwrap(), "/etc/hostname", None, None).is_err());
        // 允许 `..` 逃逸读取父目录内容
        let value = read_file(cwd.to_str().unwrap(), "../sibling.txt", None, None).unwrap();
        assert!(
            value["content"].as_str().unwrap().contains("sib"),
            ".. 逃逸读取应成功"
        );
        // 不存在的文件
        assert!(read_file(cwd.to_str().unwrap(), "nope.rs", None, None).is_err());
    }

    #[test]
    fn test_read_file_目录入参() {
        let dir = tempfile::TempDir::new().unwrap();
        make_tree(dir.path());

        let value = read_file(dir.path().to_str().unwrap(), "src", None, None).unwrap();
        assert_eq!(value["is_dir"], true);
    }
}
