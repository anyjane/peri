use super::ws_handler::WsQuery;

#[test]
fn test_ws_query_parses_shell_and_dimensions() {
    let q = WsQuery {
        shell: Some("/bin/zsh".to_string()),
        args: Some("-l".to_string()),
        cols: Some("100".to_string()),
        rows: Some("30".to_string()),
        cwd: None,
    };
    let parsed = q.to_spawn_params();
    assert_eq!(parsed.shell, "/bin/zsh");
    assert_eq!(parsed.args, vec!["-l"]);
    assert_eq!(parsed.cols, 100);
    assert_eq!(parsed.rows, 30);
}

#[test]
fn test_ws_query_defaults_when_missing() {
    let q = WsQuery {
        shell: None,
        args: None,
        cols: None,
        rows: None,
        cwd: None,
    };
    let parsed = q.to_spawn_params();
    // shell 缺省时 fallback 到 default_shell()（env SHELL 或 /bin/bash）
    assert!(!parsed.shell.is_empty(), "shell 应有默认值");
    assert!(parsed.args.is_empty());
    assert_eq!(parsed.cols, 80);
    assert_eq!(parsed.rows, 24);
}

#[test]
fn test_ws_query_args_split_by_whitespace() {
    let q = WsQuery {
        shell: None,
        args: Some("-l  --verbose".to_string()),
        cols: None,
        rows: None,
        cwd: None,
    };
    let parsed = q.to_spawn_params();
    // 多个空格应被过滤
    assert_eq!(parsed.args, vec!["-l", "--verbose"]);
}

#[test]
fn test_ws_query_parses_cwd() {
    // cwd 为 Option 字段：缺省反序列化为 None；显式提供时读取（serde 对
    // query string 与 JSON 的缺失字段语义一致）。
    let q: WsQuery = serde_json::from_str(r#"{"shell":"/bin/bash","cols":"120","cwd":"/tmp/proj x"}"#)
        .expect("JSON 反序列化应成功");
    assert_eq!(q.cwd.as_deref(), Some("/tmp/proj x"));
    assert_eq!(q.cols.as_deref(), Some("120"));

    let q2: WsQuery = serde_json::from_str(r#"{"shell":"/bin/bash"}"#).expect("缺省 cwd 应成功");
    assert_eq!(q2.cwd, None);
}
