//! `/localpaste` 命令 — 切换 Mouse Capture 状态。
//!
//! Mouse Capture 启用时 peri 拦截所有鼠标事件（选中 / 点击按钮等），
//! 但 SSH 远程环境下 `arboard` 无法写入本地剪贴板。关闭 Mouse Capture
//! 后终端模拟器恢复原生选中复制能力（如 iTerm2/Ghostty），文字可正常
//! 复制到本地剪贴板。代价是鼠标无法与 TUI 面板交互（点击、拖拽等）。
//!
//! 用法：`/localpaste`          切换开关
//!       `/localpaste on`       强制开启 Mouse Capture
//!       `/localpaste off`      强制关闭 Mouse Capture

use ratatui::crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use ratatui::crossterm::execute;

use crate::{app::App, command::Command};

pub struct LocalPasteCommand;

impl Command for LocalPasteCommand {
    fn name(&self) -> &str {
        "localpaste"
    }

    fn aliases(&self) -> Vec<&str> {
        vec!["lp"]
    }

    fn description(&self, _lc: &crate::i18n::LcRegistry) -> String {
        "切换 Mouse Capture（关闭后可选中文字复制到本地剪贴板）".to_string()
    }

    fn execute(&self, app: &mut App, args: &str) {
        let args = args.trim();

        // 解析参数
        let enable = match args {
            "on" | "enable" | "1" => Some(true),
            "off" | "disable" | "0" => Some(false),
            "" => None, // toggle
            _ => {
                app.global_ui.notify(
                    format!("未知参数 '{args}'，用法：/localpaste [on|off]"),
                    3,
                );
                return;
            }
        };

        let new_state = enable.unwrap_or(!app.global_ui.mouse_capture_enabled);

        if new_state == app.global_ui.mouse_capture_enabled {
            app.global_ui
                .notify(format!("Mouse Capture 已{}", if new_state { "开启" } else { "关闭" }), 2);
            return;
        }

        // 写入终端转义序列
        let result = if new_state {
            execute!(std::io::stdout(), EnableMouseCapture)
                .map(|_| ())
                .inspect_err(|e| tracing::warn!("EnableMouseCapture failed: {e}"))
        } else {
            execute!(std::io::stdout(), DisableMouseCapture)
                .map(|_| ())
                .inspect_err(|e| tracing::warn!("DisableMouseCapture failed: {e}"))
        };

        if result.is_err() {
            app.global_ui.notify("Mouse Capture 切换失败（终端不支持）", 3);
            return;
        }

        app.global_ui.mouse_capture_enabled = new_state;

        let msg = if new_state {
            "Mouse Capture 已开启（鼠标交互可用，远程选中文字无法复制到本地剪贴板）"
        } else {
            "Mouse Capture 已关闭（终端原生选中复制已恢复 → 本地剪贴板可用，TUI 鼠标交互不可用）"
        };
        app.global_ui.notify(msg, 4);
    }
}
