//! find_file 模块测试

use super::*;

fn make_tree() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("a.txt"), "x").unwrap();
    std::fs::write(root.join("b.rs"), "x").unwrap();
    std::fs::create_dir_all(root.join("src").join("kit")).unwrap();
    std::fs::write(root.join("src").join("kit").join("mod.rs"), "x").unwrap();
    std::fs::write(root.join("src").join("main.rs"), "x").unwrap();
    tmp
}

#[test]
fn test_scan_recursive_collects_files() {
    let tmp = make_tree();
    let root = tmp.path();
    // 多级子目录文件正确收集，路径 POSIX 化
    let files = scan_cwd_files_recursive(root.to_str().unwrap());
    assert!(files.contains(&"a.txt".to_string()));
    assert!(files.contains(&"b.rs".to_string()));
    assert!(files.contains(&"src/main.rs".to_string()));
    assert!(files.contains(&"src/kit/mod.rs".to_string()));
}

#[test]
fn test_scan_recursive_skips_ignored_dirs() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("keep.rs"), "x").unwrap();
    for ignored in [".git", "node_modules", "target", "dist", "build"] {
        std::fs::create_dir_all(root.join(ignored).join("pkg")).unwrap();
        std::fs::write(root.join(ignored).join("pkg").join("ignored.js"), "x").unwrap();
    }
    let files = scan_cwd_files_recursive(root.to_str().unwrap());
    assert!(files.contains(&"keep.rs".to_string()));
    assert!(
        files.iter().all(|f| !f.contains("node_modules")
            && !f.contains("target")
            && !f.contains("dist")
            && !f.contains("build")
            && !f.contains(".git")),
        "忽略目录不应出现，got: {:?}",
        files
    );
}

#[test]
fn test_scan_recursive_caps_at_max() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    // 创建超过 MAX_FIND_FILES 的文件
    for i in 0..(MAX_FIND_FILES + 100) {
        std::fs::write(root.join(format!("f{i}.txt")), "x").unwrap();
    }
    let files = scan_cwd_files_recursive(root.to_str().unwrap());
    assert!(files.len() <= MAX_FIND_FILES);
    assert_eq!(files.len(), MAX_FIND_FILES);
}

#[test]
fn test_scan_recursive_nonexistent_dir_empty() {
    // 不存在目录返回空 Vec，不 panic
    let files = scan_cwd_files_recursive("/this/path/does/not/exist");
    assert!(files.is_empty());
}

#[test]
fn test_filter_prefix_first_sort() {
    let files = vec![
        "src/kit/main.rs".to_string(),
        "tests/kit_utils.rs".to_string(),
        "src/kit/mod.rs".to_string(),
        "docs/kitchen.md".to_string(),
    ];
    let out = filter_files(&files, "kit");
    // 子串匹配：kitchen.md 命中；匹配位置靠前优先（src/kit、docs/kitchen 排前，tests/kit_utils 最后）
    assert!(out.contains(&"docs/kitchen.md".to_string()));
    assert_eq!(out[0], "src/kit/main.rs");
    assert_eq!(out[1], "src/kit/mod.rs");
}

#[test]
fn test_filter_truncates_at_cap() {
    let files: Vec<String> = (0..500).map(|i| format!("src/f{i}.rs")).collect();
    let out = filter_files(&files, "f");
    assert!(out.len() <= FILTER_CAP);
    assert_eq!(out.len(), FILTER_CAP);
}

/// [回归测试] 符号链接环不再导致无限递归（栈溢出会 abort 整个进程）。
#[test]
fn test_scan_recursive_symlink_cycle_no_overflow() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("a")).unwrap();
    std::fs::write(root.join("a").join("file.rs"), "x").unwrap();
    // a/loop → a：目录环
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("a"), root.join("a").join("loop")).unwrap();
    let files = scan_cwd_files_recursive(root.to_str().unwrap());
    assert!(files.contains(&"a/file.rs".to_string()));
    // 若未去重会无限递归（此处能返回即通过）
    assert_eq!(
        files.iter().filter(|f| f.as_str() == "a/file.rs").count(),
        1
    );
}
