//! webui 启动配置。

/// webui 服务配置。
#[derive(Debug, Clone)]
pub struct WebUiConfig {
    /// 监听端口（0 = 随机分配）
    pub port: u16,
    /// 固定 token（测试用）；None = 启动时生成
    pub token: Option<String>,
}

impl WebUiConfig {
    /// 从 CLI 参数 + 环境变量构造（env `WEBUI_PORT`，避免与 PTY 的 `PORT` 冲突）。
    pub fn from_cli(port: Option<u16>) -> Self {
        let port = port
            .or_else(|| {
                std::env::var("WEBUI_PORT")
                    .ok()
                    .and_then(|p| p.parse().ok())
            })
            .unwrap_or(0);
        Self { port, token: None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_from_cli_无port时默认随机() {
        // env 敏感：先移除 WEBUI_PORT 再恢复原值，避免测试间/与用户环境互相污染
        let prev = std::env::var_os("WEBUI_PORT");
        std::env::remove_var("WEBUI_PORT");
        let cfg = WebUiConfig::from_cli(None);
        assert_eq!(cfg.port, 0);
        assert!(cfg.token.is_none());
        match prev {
            Some(v) => std::env::set_var("WEBUI_PORT", v),
            None => std::env::remove_var("WEBUI_PORT"),
        }
    }

    #[test]
    fn test_from_cli_指定port() {
        let cfg = WebUiConfig::from_cli(Some(8080));
        assert_eq!(cfg.port, 8080);
    }
}
