//! 结构化文件树列举（WebUI 目录树 / 文件名搜索用）。
//!
//! 与 `GlobFilesTool`（输出路径字符串）不同，本模块返回结构化条目，
//! 供 ACP `session/list_files` 直接序列化。忽略规则与 Glob 一致
//! （`should_skip_dir` 硬编码名单），不感知 gitignore（Grep 的
//! `ignore::WalkBuilder` 是唯一 gitignore 感知 walker，后续可按需升级）。

use std::path::Path;
use std::time::SystemTime;

use super::should_skip_dir;

/// 单次列举的最大条目数（对齐 Glob 的 1000 上限）。
pub const MAX_LIST_FILES: usize = 1000;

/// 结构化文件条目。
#[derive(Debug, Clone, serde::Serialize)]
pub struct FileEntry {
    /// 相对 base 的路径（`/` 分隔）
    pub path: String,
    /// 文件/目录名（最后一段）
    pub name: String,
    pub is_dir: bool,
    /// 文件字节数（目录恒为 0）
    pub size: u64,
    /// 修改时间 Unix 秒（无法读取时为 None）
    pub modified: Option<u64>,
}

/// 递归列举 `base` 下的文件与目录，返回结构化条目。
///
/// - `max_depth`：1 = 仅 base 直接子项；None = 不限深度
/// - `name_filter`：大小写不敏感子串过滤；None = 不过滤
/// - 跳过 `should_skip_dir` 命中的目录；不跟随 symlink（防循环）
/// - 结果按路径排序，条目数上限 `MAX_LIST_FILES`
pub fn list_files_structured(
    base: &Path,
    max_depth: Option<usize>,
    name_filter: Option<&str>,
) -> Vec<FileEntry> {
    let filter = name_filter.map(|s| s.to_lowercase());
    let mut results: Vec<FileEntry> = Vec::new();

    let walker = walkdir::WalkDir::new(base)
        .follow_links(false)
        .min_depth(1)
        .max_depth(max_depth.unwrap_or(usize::MAX))
        .into_iter()
        .filter_entry(|e| {
            if e.file_type().is_dir() {
                let name = e.file_name().to_string_lossy();
                !should_skip_dir(&name)
            } else {
                true
            }
        });

    for entry in walker {
        if results.len() >= MAX_LIST_FILES {
            break;
        }
        let Ok(e) = entry else {
            continue;
        };
        let rel = e.path().strip_prefix(base).unwrap_or(e.path());
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if rel_str.is_empty() {
            continue;
        }
        if let Some(f) = &filter {
            if !rel_str.to_lowercase().contains(f) {
                continue;
            }
        }

        let is_dir = e.file_type().is_dir();
        let name = rel
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let metadata = e.metadata().ok();
        let size = if is_dir {
            0
        } else {
            metadata.as_ref().map(|m| m.len()).unwrap_or(0)
        };
        let modified = metadata
            .as_ref()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|d| d.as_secs());

        results.push(FileEntry {
            path: rel_str,
            name,
            is_dir,
            size,
            modified,
        });
    }

    results.sort_by(|a, b| a.path.cmp(&b.path));
    results
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn make_tree(base: &Path) {
        fs::create_dir_all(base.join("src/sub")).unwrap();
        fs::write(base.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(base.join("src/sub/mod.rs"), "pub fn x() {}\n").unwrap();
        fs::write(base.join("Cargo.toml"), "[package]\n").unwrap();
        // 应被忽略的目录
        fs::create_dir_all(base.join("target")).unwrap();
        fs::write(base.join("target/debug"), "ignored\n").unwrap();
        fs::create_dir_all(base.join("node_modules/pkg")).unwrap();
        fs::write(base.join("node_modules/pkg/index.js"), "ignored\n").unwrap();
    }

    #[test]
    fn test_list_files_recursive_含子目录且跳过忽略目录() {
        let dir = tempfile::TempDir::new().unwrap();
        make_tree(dir.path());

        let entries = list_files_structured(dir.path(), None, None);
        let paths: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();

        assert!(paths.contains(&"Cargo.toml"));
        assert!(paths.contains(&"src/main.rs"));
        assert!(paths.contains(&"src/sub/mod.rs"));
        // target / node_modules 应被 should_skip_dir 过滤
        assert!(!paths.iter().any(|p| p.starts_with("target")));
        assert!(!paths.iter().any(|p| p.starts_with("node_modules")));

        // 目录条目 is_dir=true
        let src = entries.iter().find(|e| e.path == "src").unwrap();
        assert!(src.is_dir);
        assert_eq!(src.size, 0);
        // 文件条目带 size
        let main = entries.iter().find(|e| e.path == "src/main.rs").unwrap();
        assert!(!main.is_dir);
        assert!(main.size > 0);
        assert!(main.modified.is_some());
    }

    #[test]
    fn test_list_files_max_depth_限制深度() {
        let dir = tempfile::TempDir::new().unwrap();
        make_tree(dir.path());

        let shallow = list_files_structured(dir.path(), Some(1), None);
        assert!(
            !shallow.iter().any(|e| e.path.starts_with("src/")),
            "max_depth=1 不应包含 src 子目录内容"
        );
        assert!(shallow.iter().any(|e| e.path == "src"));
        assert!(shallow.iter().any(|e| e.path == "Cargo.toml"));
    }

    #[test]
    fn test_list_files_name_filter_大小写不敏感过滤() {
        let dir = tempfile::TempDir::new().unwrap();
        make_tree(dir.path());

        let entries = list_files_structured(dir.path(), None, Some("CARGO"));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "Cargo.toml");
    }
}
