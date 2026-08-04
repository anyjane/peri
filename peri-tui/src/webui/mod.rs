//! Agent Web UI：移动端友好的浏览器对话界面。
//!
//! 浏览器作为 ACP client（JSON-RPC over WebSocket），复用 `run_acp_server`。
//! 前端单 HTML + vanilla JS，`include_str!` 嵌入二进制。

pub mod config;
pub mod login;
pub mod server;
pub mod token;
pub mod ws_transport;

pub use config::WebUiConfig;
pub use server::{serve, start_server, ServeInfo};

#[cfg(test)]
mod login_test;
#[cfg(test)]
mod token_test;
#[cfg(test)]
mod ws_transport_test;
