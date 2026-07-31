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
    ".git",
    ".hg",
    ".svn",
    "node_modules",
    "target",
    "dist",
    "build",
    "__pycache__",
    ".next",
    ".nuxt",
    ".venv",
    "venv",
    ".cache",
    ".idea",
    ".vscode",
    ".DS_Store",
    ".gradle",
    ".maven",
    ".cargo",
    ".rust-analyzer",
    ".ruff_cache",
    ".pytest_cache",
    "coverage",
    "out",
    "bin",
    "obj",
    ".terraform",
    ".serverless",
    ".aws",
    ".kube",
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
    let mut visited: std::collections::HashSet<std::path::PathBuf> =
        std::collections::HashSet::new();
    scan_dir(root, root, &mut out, &mut visited);
    out
}

/// 读取 FIND_FILE_LIST atom 后按 prefix 子串过滤。
pub fn filter_find_file_list(prefix: &str) -> Vec<String> {
    let files = crate::kit::atoms::FIND_FILE_LIST.state().read().clone();
    filter_files(&files, prefix)
}

/// 子串过滤：大小写不敏感，匹配位置越靠前越优先，截断 [`FILTER_CAP`]。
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
    // 按子串匹配位置升序：出现越早越优先，同位置保持原顺序（稳定排序）。
    matches.sort_by_key(|f| f.to_lowercase().find(&lower).unwrap_or(usize::MAX));
    matches.truncate(FILTER_CAP);
    matches
}

fn scan_dir(
    root: &std::path::Path,
    dir: &std::path::Path,
    out: &mut Vec<String>,
    visited: &mut std::collections::HashSet<std::path::PathBuf>,
) {
    if out.len() >= MAX_FIND_FILES {
        return;
    }
    // 符号链接循环防护：canonicalize 后去重，已访问目录不再递归
    let canon = match std::fs::canonicalize(dir) {
        Ok(c) => c,
        Err(_) => return,
    };
    if !visited.insert(canon) {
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
            scan_dir(root, &path, out, visited);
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
