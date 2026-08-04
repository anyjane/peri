//! 登录 session 管理：单活跃会话。
//!
//! 登录成功后生成随机 session id，写入 HttpOnly cookie；
//! 再次登录使旧 session 失效。全部内存态，进程结束即失效。

use std::sync::Mutex;

pub struct LoginState {
    /// 当前有效的 session id（None = 未登录）
    session_id: Mutex<Option<String>>,
}

impl LoginState {
    pub fn new() -> Self {
        Self {
            session_id: Mutex::new(None),
        }
    }

    /// 登录成功：生成新 session id，旧 session 失效。
    pub fn create_session(&self) -> String {
        let sid = uuid::Uuid::new_v4().simple().to_string();
        *self.session_id.lock().unwrap() = Some(sid.clone());
        sid
    }

    /// 校验 cookie 值是否为当前有效 session id。
    pub fn validate(&self, sid: &str) -> bool {
        match self.session_id.lock().unwrap().as_deref() {
            Some(cur) => cur == sid,
            None => false,
        }
    }

    pub fn logout(&self) {
        *self.session_id.lock().unwrap() = None;
    }
}
