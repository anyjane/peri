//! 临时验证测试：模拟 webui 的 available_commands 构建链路，验证插件 skills 是否被扫描到。
use crate::plugin::load_enabled_plugins_aggregated;
use crate::skills::loader::{resolve_skill_roots, scan_skill_roots};

#[test]
#[ignore = "非封闭验证：依赖开发机 ~/.claude 真实插件环境（断言 using-superpowers 被扫描），CI/其他机器上必然失败。手动验证：cargo test -p peri-middlewares -- --ignored scratch_webui_verify_test"]
fn scratch_verify_plugin_skill_scan() {
    let home = dirs_next::home_dir().expect("home");
    let claude_dir = home.join(".claude");
    let cwd = std::env::current_dir().unwrap();

    // 1. 插件聚合（webui 通过 init_stdio_context → load_enabled_plugins_aggregated）
    let plugin_data = load_enabled_plugins_aggregated(&claude_dir, Some(&cwd));
    eprintln!(
        "[scratch] plugins={} skill_roots={}",
        plugin_data.plugins.len(),
        plugin_data.all_skill_roots.len()
    );
    for r in &plugin_data.all_skill_roots {
        eprintln!("  [scratch] plugin skill root: {:?}", r.path);
    }

    // 2. resolve_skill_roots（webui 通过 SkillsMiddleware::resolve_roots_static）
    let roots = resolve_skill_roots(
        cwd.to_string_lossy().as_ref(),
        plugin_data.all_skill_roots.clone(),
        false,
    );
    eprintln!("[scratch] total roots = {}", roots.len());

    // 3. scan（webui 通过 scan_skill_roots）
    let skills = scan_skill_roots(&roots);
    eprintln!("[scratch] scanned skills = {}", skills.len());
    for s in &skills {
        eprintln!(
            "  [scratch] skill: {} | {} | {:?}",
            s.name,
            s.description,
            s.source
        );
    }

    let names: Vec<&str> = skills.iter().map(|s| s.name.as_str()).collect();
    assert!(
        names.contains(&"using-superpowers"),
        "using-superpowers 必须被扫描到，实际: {:?}",
        names
    );

    // 4. 插件命令（CommandEntry）—— 这是第三方命令的另一来源
    let commands: Vec<String> = plugin_data
        .all_commands
        .iter()
        .map(|c| format!("{}: {}", c.name, c.description))
        .collect();
    eprintln!("[scratch] plugin commands = {:#?}", commands);
}
