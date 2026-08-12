//! Tests for file_reader

use std::fs;

use tempfile::tempdir;

use super::*;

#[test]
fn test_read_file_full_content() {
    // 读取完整文件内容
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("test.rs"), "fn main() {}\n").unwrap();
    let result = read_file_content(dir.path(), "test.rs", None, None).unwrap();
    assert_eq!(result.content, "fn main() {}");
    assert!(!result.truncated);
    assert!(!result.is_dir);
}

#[test]
fn test_read_file_line_range() {
    // 读取指定行范围
    let dir = tempdir().unwrap();
    let content = "line1\nline2\nline3\nline4\nline5\n";
    fs::write(dir.path().join("test.txt"), content).unwrap();
    let result = read_file_content(dir.path(), "test.txt", Some(2), Some(4)).unwrap();
    assert_eq!(result.content, "line2\nline3\nline4");
    assert_eq!(result.line_start, Some(2));
    assert_eq!(result.line_end, Some(4));
}

#[test]
fn test_read_directory() {
    // 读取目录列表
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("a.txt"), "").unwrap();
    fs::create_dir(dir.path().join("subdir")).unwrap();
    let result = read_file_content(dir.path(), ".", None, None).unwrap();
    assert!(result.is_dir);
    assert!(result.content.contains("a.txt"));
    assert!(result.content.contains("subdir/"));
}

#[test]
fn test_read_nonexistent_file() {
    // 不存在的文件返回 None
    let dir = tempdir().unwrap();
    let result = read_file_content(dir.path(), "nope.rs", None, None);
    assert!(result.is_none());
}

#[test]
fn test_absolute_path_rejected() {
    // 绝对路径仍被拒绝（相对路径解析是唯一入口）
    let dir = tempdir().unwrap();
    assert!(read_file_content(dir.path(), "/etc/hostname", None, None).is_none());
    assert!(read_file_content(dir.path(), "C:\\Windows\\win.ini", None, None).is_none());
}

#[test]
fn test_parent_dir_escape_reads_sibling() {
    // 允许 `..` 读取 cwd 之外的兄弟目录内容（用户显式引用 @../）
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("project");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(tmp.path().join("sibling")).unwrap();
    fs::write(tmp.path().join("sibling/notes.md"), "hello sibling").unwrap();
    let result = read_file_content(&cwd, "../sibling/notes.md", None, None).unwrap();
    assert!(result.content.contains("hello sibling"));
}

#[test]
fn test_truncation() {
    // 超过 MAX_LINES 截断
    let dir = tempdir().unwrap();
    let lines: Vec<String> = (0..2500).map(|i| format!("line{i}")).collect();
    fs::write(dir.path().join("big.txt"), lines.join("\n")).unwrap();
    let result = read_file_content(dir.path(), "big.txt", None, None).unwrap();
    assert!(result.truncated);
    assert!(result.content.ends_with("... (truncated)"));
}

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
fn test_read_file_bytes_absolute_and_missing_returns_none() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("project");
    fs::create_dir_all(&cwd).unwrap();
    fs::write(cwd.join("a.txt"), "x").unwrap();
    fs::write(tmp.path().join("sibling.bin"), b"\x00\x01").unwrap();
    // 绝对路径拒绝
    assert!(
        read_file_bytes(&cwd, "/etc/hostname").is_none(),
        "绝对路径应拒绝"
    );
    // 不存在应返回 None
    assert!(
        read_file_bytes(&cwd, "nope.txt").is_none(),
        "不存在应返回 None"
    );
    // 目录入参（a.txt/.. 解析为 cwd）应返回 None（read_file_bytes 只读文件）
    assert!(
        read_file_bytes(&cwd, "a.txt/..").is_none(),
        "目录应返回 None"
    );
    // 允许 `..` 逃逸读取兄弟文件
    assert_eq!(
        read_file_bytes(&cwd, "../sibling.bin").unwrap(),
        b"\x00\x01",
        ".. 逃逸应可读"
    );
}
