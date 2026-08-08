//! ACP protocol state builders.
//!
//! Converts internal agent state into ACP protocol types
//! (modes, models, config options) for `session/new` and `session/set_*` responses.

// [TRAP] build_config_options 必须按优先级顺序返回（mode → model → thinking_effort）
// Session Config Options 覆盖旧的 Session Modes API，顺序错乱会导致 UI 显示异常。

pub use agent_client_protocol_schema::v1::{
    SessionConfigId, SessionConfigOption, SessionConfigOptionCategory, SessionConfigSelectOption,
    SessionConfigSelectOptions, SessionConfigValueId, SessionMode, SessionModeId, SessionModeState,
};
use parking_lot::RwLock;
use peri_middlewares::prelude::{PermissionMode, SharedPermissionMode};

use crate::provider::{LlmProvider, PeriConfig, Profiles};

/// Parse a mode ID string into a `PermissionMode`.
pub fn parse_permission_mode(mode_id: &str) -> PermissionMode {
    match mode_id {
        "accept_edit" => PermissionMode::AcceptEdit,
        "auto" => PermissionMode::AutoMode,
        "bypass" => PermissionMode::Bypass,
        _ => PermissionMode::Default,
    }
}

/// Apply a thinking effort level to the active profile (Profile 唯一事实源)。
pub fn apply_profile_effort(peri_config: &RwLock<PeriConfig>, effort: &str) {
    let mut cfg = peri_config.write();
    let alias = cfg.config.active_alias.clone();
    if let Some(profile) = cfg.config.profiles.get_mut(&alias) {
        profile.effort = effort.to_string();
    }
}

/// 兼容 ACP 旧协议消息的薄包装（新代码请用 `apply_profile_effort`）
pub fn apply_thinking_effort(peri_config: &RwLock<PeriConfig>, effort: &str) {
    apply_profile_effort(peri_config, effort);
}

/// Build ACP `SessionModeState` from the current permission mode.
pub fn build_mode_state(pm: &SharedPermissionMode) -> SessionModeState {
    let current = pm.load();
    let current_id = match current {
        PermissionMode::Default => "default",
        PermissionMode::AcceptEdit => "accept_edit",
        PermissionMode::AutoMode => "auto",
        PermissionMode::Bypass => "bypass",
    };
    let all_modes = vec![
        SessionMode::new(SessionModeId::new("default"), "Default")
            .description("All sensitive tools require approval"),
        SessionMode::new(SessionModeId::new("accept_edit"), "Accept Edit")
            .description("Allow filesystem edits"),
        SessionMode::new(SessionModeId::new("auto"), "Auto Mode")
            .description("LLM decides approval"),
        SessionMode::new(SessionModeId::new("bypass"), "Bypass").description("Allow everything"),
    ];
    SessionModeState::new(SessionModeId::new(current_id), all_modes)
}

/// Build ACP `SessionConfigOption` list from config.
///
/// Per ACP spec, config options supersede the older Session Modes API.
/// Returns mode, model, and thinking_effort in priority order (higher priority first).
pub fn build_config_options(
    peri_config: &PeriConfig,
    provider: &LlmProvider,
    current_mode: PermissionMode,
) -> Vec<SessionConfigOption> {
    let mut options = Vec::with_capacity(4);

    // ── Mode (category: mode) ──
    let current_mode_id = match current_mode {
        PermissionMode::Default => "default",
        PermissionMode::AcceptEdit => "accept_edit",
        PermissionMode::AutoMode => "auto",
        PermissionMode::Bypass => "bypass",
    };
    let mode_options = vec![
        SessionConfigSelectOption::new(SessionConfigValueId::new("default"), "Default"),
        SessionConfigSelectOption::new(SessionConfigValueId::new("accept_edit"), "Accept Edit"),
        SessionConfigSelectOption::new(SessionConfigValueId::new("auto"), "Auto Mode"),
        SessionConfigSelectOption::new(SessionConfigValueId::new("bypass"), "Bypass"),
    ];
    options.push(
        SessionConfigOption::select(
            SessionConfigId::new("mode"),
            "Session Mode",
            SessionConfigValueId::new(current_mode_id),
            SessionConfigSelectOptions::Ungrouped(mode_options),
        )
        .category(SessionConfigOptionCategory::Mode),
    );

    // ── Model (category: model) ──
    let active_alias = peri_config.config.active_alias.clone();
    let mut model_options = Vec::new();
    for alias in Profiles::ALL {
        let profile = peri_config.config.profiles.get(alias);
        let model_name = profile
            .and_then(|p| p.model.clone())
            .filter(|m| !m.is_empty())
            .or_else(|| {
                let provider = peri_config.config.providers.iter().find(|prov| {
                    let want = profile.map(|pf| pf.provider.as_str()).unwrap_or("");
                    want.is_empty() || prov.id == want
                });
                provider
                    .and_then(|p| p.models.get_model(alias))
                    .map(str::to_string)
                    .filter(|m| !m.is_empty())
            })
            .unwrap_or_else(|| alias.to_string());
        model_options.push(SessionConfigSelectOption::new(
            SessionConfigValueId::new(alias.to_string()),
            format!("{alias} ({model_name})"),
        ));
    }
    options.push(
        SessionConfigOption::select(
            SessionConfigId::new("model"),
            "Model",
            SessionConfigValueId::new(active_alias),
            SessionConfigSelectOptions::Ungrouped(model_options),
        )
        .category(SessionConfigOptionCategory::Model),
    );

    // ── Thinking effort (category: thought_level) ──
    let effort = peri_config
        .config
        .profiles
        .get(&peri_config.config.active_alias)
        .map(|p| p.effort.as_str())
        .unwrap_or("xhigh");
    let thinking_options = vec![
        SessionConfigSelectOption::new(SessionConfigValueId::new("low"), "Low".to_string()),
        SessionConfigSelectOption::new(SessionConfigValueId::new("medium"), "Medium".to_string()),
        SessionConfigSelectOption::new(SessionConfigValueId::new("high"), "High".to_string()),
        SessionConfigSelectOption::new(SessionConfigValueId::new("xhigh"), "XHigh".to_string()),
        SessionConfigSelectOption::new(SessionConfigValueId::new("max"), "Max".to_string()),
    ];
    options.push(
        SessionConfigOption::select(
            SessionConfigId::new("thinking_effort"),
            "Thinking Effort",
            SessionConfigValueId::new(effort),
            SessionConfigSelectOptions::Ungrouped(thinking_options),
        )
        .category(SessionConfigOptionCategory::ThoughtLevel),
    );

    // ── Context window (category: model_config) ──
    // 只读展示：上下文窗口上限。1M 由 context_1m 覆盖，否则为硬编码 200k 常量
    // （与 `peri-acp/src/agent/builder.rs` effective_context_window 口径一致）。
    // 追加在 thinking_effort 之后，不破坏 mode → model → thinking_effort 顺序。
    let context_window = if provider.context_1m() {
        1_000_000u32
    } else {
        provider.context_window()
    };
    let window_value = context_window.to_string();
    let window_options = vec![SessionConfigSelectOption::new(
        SessionConfigValueId::new(window_value.clone()),
        format!("{context_window} tokens"),
    )];
    options.push(
        SessionConfigOption::select(
            SessionConfigId::new("context_window"),
            "Context Window",
            SessionConfigValueId::new(window_value),
            SessionConfigSelectOptions::Ungrouped(window_options),
        )
        .category(SessionConfigOptionCategory::ModelConfig),
    );

    options
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ProviderConfig;

    fn make_config(context_1m: bool) -> (PeriConfig, LlmProvider) {
        let mut cfg = PeriConfig::default();
        cfg.config.active_alias = "sonnet".to_string();
        cfg.config.providers = vec![ProviderConfig {
            id: "test".to_string(),
            provider_type: "anthropic".to_string(),
            api_key: "sk-test".to_string(),
            ..Default::default()
        }];
        cfg.config.profiles.sonnet.context_1m = Some(context_1m);
        let provider = LlmProvider::from_config(&cfg).unwrap();
        (cfg, provider)
    }

    /// 从 config option 中取出 select 当前值。
    fn select_value(option: &SessionConfigOption) -> &str {
        match &option.kind {
            agent_client_protocol_schema::v1::SessionConfigKind::Select(sel) => {
                sel.current_value.0.as_ref()
            }
            other => panic!("expected Select kind, got {other:?}"),
        }
    }

    #[test]
    fn test_build_config_options_包含context_window_200k() {
        let (cfg, provider) = make_config(false);
        let opts = build_config_options(&cfg, &provider, PermissionMode::Default);

        let window = opts
            .iter()
            .find(|o| o.id.0.as_ref() == "context_window")
            .expect("config_options 应含 context_window");
        assert_eq!(select_value(window), "200000");
    }

    #[test]
    fn test_build_config_options_包含context_window_1m() {
        let (cfg, provider) = make_config(true);
        let opts = build_config_options(&cfg, &provider, PermissionMode::Default);

        let window = opts
            .iter()
            .find(|o| o.id.0.as_ref() == "context_window")
            .expect("config_options 应含 context_window");
        assert_eq!(select_value(window), "1000000");
    }

    /// [TRAP] 顺序不变量：mode → model → thinking_effort → context_window（前缀保持）。
    #[test]
    fn test_build_config_options_顺序保持_mode_model_thinking() {
        let (cfg, provider) = make_config(false);
        let opts = build_config_options(&cfg, &provider, PermissionMode::Default);

        let ids: Vec<&str> = opts.iter().map(|o| o.id.0.as_ref()).collect();
        assert_eq!(
            &ids[..3],
            &["mode", "model", "thinking_effort"],
            "前三个选项顺序必须保持，实际: {ids:?}"
        );
        assert_eq!(ids[3], "context_window");
    }

    /// [legacy] 顶层 `config.context_1m`（旧配置位置）作为全局默认生效：
    /// profile 未设置（None）+ 顶层 true → context_window 选项应为 1M。
    #[test]
    fn test_context_window_顶层legacy_context_1m生效() {
        let (cfg, _provider) = make_config(false);
        // 用户旧配置把 context_1m 写在 config 顶层（现在被 AppConfig.context_1m 吸收）；
        // profile 未显式设置（None）时回退顶层 legacy。
        let mut cfg = cfg;
        cfg.config.profiles.sonnet.context_1m = None;
        cfg.config.context_1m = Some(true);
        let provider = LlmProvider::from_config(&cfg).unwrap();
        let opts = build_config_options(&cfg, &provider, PermissionMode::Default);

        let window = opts
            .iter()
            .find(|o| o.id.0.as_ref() == "context_window")
            .expect("config_options 应含 context_window");
        assert_eq!(
            select_value(window),
            "1000000",
            "顶层 legacy context_1m=true 应使 context_window 显示 1M（否则状态栏误显示 200K）"
        );
    }

    /// [regression] profile 显式 `Some(false)` 可关闭顶层 legacy 的 1M：
    /// 旧实现中顶层 true 会吞掉 profile 的关闭操作，开关无效。
    #[test]
    fn test_context_window_profile显式关闭覆盖顶层legacy() {
        let (cfg, _provider) = make_config(false); // profiles.sonnet.context_1m = Some(false)
        let mut cfg = cfg;
        cfg.config.context_1m = Some(true);
        let provider = LlmProvider::from_config(&cfg).unwrap();
        let opts = build_config_options(&cfg, &provider, PermissionMode::Default);

        let window = opts
            .iter()
            .find(|o| o.id.0.as_ref() == "context_window")
            .expect("config_options 应含 context_window");
        assert_eq!(
            select_value(window),
            "200000",
            "profile 显式关闭应覆盖顶层 legacy=true（旧实现被吞导致开关无效）"
        );
    }

    /// [legacy] 顶层 legacy 字段未设置时保持原有行为（profile 决定）。
    #[test]
    fn test_context_window_无顶层legacy时沿用profile() {
        let (cfg, provider) = make_config(false);
        let opts = build_config_options(&cfg, &provider, PermissionMode::Default);
        let window = opts
            .iter()
            .find(|o| o.id.0.as_ref() == "context_window")
            .expect("config_options 应含 context_window");
        assert_eq!(select_value(window), "200000");
    }
}
