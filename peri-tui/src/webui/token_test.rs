use super::token::{constant_time_eq, generate_token, TOKEN_LEN};

#[test]
fn test_generate_token_长度为32且全hex() {
    let token = generate_token();
    assert_eq!(token.len(), TOKEN_LEN);
    assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
}

#[test]
fn test_generate_token_两次生成不同() {
    assert_ne!(generate_token(), generate_token());
}

#[test]
fn test_constant_time_eq_相等() {
    assert!(constant_time_eq("abc123", "abc123"));
}

#[test]
fn test_constant_time_eq_不等() {
    assert!(!constant_time_eq("abc123", "abc124"));
}

#[test]
fn test_constant_time_eq_长度不同返回false() {
    assert!(!constant_time_eq("abc", "abcd"));
    assert!(!constant_time_eq("abcd", "abc"));
}

#[test]
fn test_constant_time_eq_空字符串() {
    assert!(constant_time_eq("", ""));
    assert!(!constant_time_eq("", "x"));
}
