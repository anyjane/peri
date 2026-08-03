//! 启动 token：随机生成 + 恒定时间比较。
//!
//! token 仅存内存，不落盘、不写日志，进程结束即失效。
//! 使用 UUID v4（内部 getrandom）保证 122 bit 密码学随机性。

/// token 字符数（32 hex = 128 bit 熵）。
pub const TOKEN_LEN: usize = 32;

/// 生成 32 位随机 hex token。
pub fn generate_token() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// 恒定时间比较两个字符串。
///
/// 长度不同也执行完整循环（用 0 填充补齐），不通过提前返回泄漏长度差。
/// 调用方应先对输入做长度上限校验（见 server.rs login_handler）。
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    let max = a.len().max(b.len());
    let mut diff = a.len() ^ b.len();
    for i in 0..max {
        diff |= (a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0)) as usize;
    }
    diff == 0
}
