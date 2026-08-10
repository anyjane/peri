use crate::process::shell_command;

#[test]
fn test_shell_command_unix_bash_c() {
    let cmd = shell_command("echo", &["hello"]);
    let formatted = format!("{cmd:?}");
    #[cfg(unix)]
    {
        assert!(
            formatted.contains("bash"),
            "expected bash, got: {formatted}"
        );
        assert!(
            formatted.contains("-c"),
            "expected -c flag, got: {formatted}"
        );
    }
    #[cfg(windows)]
    {
        assert!(
            formatted.contains("powershell"),
            "expected powershell, got: {formatted}"
        );
        assert!(
            formatted.contains("-Command"),
            "expected -Command flag, got: {formatted}"
        );
        assert!(
            formatted.contains("-NoProfile"),
            "expected -NoProfile flag, got: {formatted}"
        );
    }
}

#[test]
fn test_shell_command_no_args() {
    let cmd = shell_command("ls", &[]);
    let formatted = format!("{cmd:?}");
    #[cfg(unix)]
    {
        assert!(
            formatted.contains("bash"),
            "expected bash, got: {formatted}"
        );
        assert!(
            formatted.contains("ls"),
            "expected 'ls' in command, got: {formatted}"
        );
    }
    #[cfg(windows)]
    {
        assert!(
            formatted.contains("powershell"),
            "expected powershell, got: {formatted}"
        );
        assert!(
            formatted.contains("ls"),
            "expected 'ls' in command, got: {formatted}"
        );
    }
}

#[test]
fn test_shell_command_multi_args() {
    let cmd = shell_command("npx", &["-y", "@anthropic/mcp-server"]);
    let formatted = format!("{cmd:?}");
    #[cfg(unix)]
    {
        assert!(
            formatted.contains("bash"),
            "expected bash, got: {formatted}"
        );
        assert!(
            formatted.contains("npx"),
            "expected 'npx', got: {formatted}"
        );
    }
    #[cfg(windows)]
    {
        assert!(
            formatted.contains("powershell"),
            "expected powershell, got: {formatted}"
        );
        assert!(
            formatted.contains("npx"),
            "expected 'npx', got: {formatted}"
        );
        // 多参数应被拼接到命令字符串中
        assert!(
            formatted.contains("@anthropic/mcp-server"),
            "expected @anthropic/mcp-server in command, got: {formatted}"
        );
    }
}

/// 回归测试：Windows 上 `command` 含空格时，不能被 PowerShell 单引号
/// 包围成字符串字面量。否则 `powershell -Command "'ping ...'"` 会把
/// `'ping ...'` 当作字符串 expression 直接 echo 出来，而不是执行命令。
///
/// 触发场景：Bash 工具调用 `shell_command("ping -n 60 127.0.0.1", &[])`，
/// 测试期望 1s 超时返回 Err，实际返回 Ok("ping -n 60 127.0.0.1\r\n")。
#[test]
fn test_shell_command_windows_command_not_string_literal() {
    let cmd = shell_command("ping -n 60 127.0.0.1", &[]);
    let formatted = format!("{cmd:?}");
    #[cfg(windows)]
    {
        // 错误形态：command 被单引号包围（PowerShell 字符串字面量）
        assert!(
            !formatted.contains("'ping -n 60 127.0.0.1'"),
            "command 被错误地用 PowerShell 单引号包围成字符串字面量，会导致 -Command echo 出字符串而非执行命令: {formatted}"
        );
    }
    #[cfg(not(windows))]
    {
        let _ = &formatted;
    }
}

/// 回归测试：Windows 上 args 仍应被 PowerShell 单引号 escape，
/// 防止 `$` `` ` `` `(` `)` `{` `}` `;` `|` `&` `@` `#` 等 metacharacter
/// 被 PowerShell 解析为代码（与 commit b689cc39 的安全意图一致）。
#[test]
fn test_shell_command_windows_args_still_escaped() {
    let cmd = shell_command("echo", &["$HOME", "a;b"]);
    let formatted = format!("{cmd:?}");
    #[cfg(windows)]
    {
        // 含 $ 或 ; 的 args 应被单引号包围成 PowerShell 字面量
        assert!(
            formatted.contains("'$HOME'"),
            "含 $ 的 arg 应被 PowerShell 单引号 escape: {formatted}"
        );
        assert!(
            formatted.contains("'a;b'"),
            "含 ; 的 arg 应被 PowerShell 单引号 escape: {formatted}"
        );
    }
    #[cfg(not(windows))]
    {
        let _ = &formatted;
    }
}

/// 回归测试：Unix 上 args 必须无条件单引号包裹（I1）。此前仅当 arg 含空格/
/// 引号/反斜杠才包裹——`$HOME`、`a;b`、`*` 等无空格元字符会以裸文本拼入
/// `bash -c` 被 shell 解释，例如文件名为 `*` 的 discard 会拼出
/// `git checkout -- *` 触发 glob 展开，误伤全部工作区改动。空字符串 arg
/// 也必须保留为 `''`（否则参数会从命令字符串中消失）。
#[test]
fn test_shell_command_unix_args_always_quoted() {
    let cmd = shell_command("echo", &["$HOME", "a;b", "*"]);
    let formatted = format!("{cmd:?}");
    #[cfg(unix)]
    {
        assert!(
            formatted.contains("'$HOME'"),
            "含 $ 的 arg 应被单引号包裹: {formatted}"
        );
        assert!(
            formatted.contains("'a;b'"),
            "含 ; 的 arg 应被单引号包裹: {formatted}"
        );
        assert!(
            formatted.contains("'*'"),
            "含 * 的 arg 应被单引号包裹（否则 glob 展开）: {formatted}"
        );
    }
    #[cfg(not(unix))]
    {
        let _ = &formatted;
    }
}

/// 回归测试：Unix 上含内部单引号的路径按 bash 转义 `'\''`（`a'b` → `'a'\''b'`），
/// 空字符串 arg 保留为 `''`。I1 保证所有 arg 无条件单引号包裹。
#[test]
fn test_shell_command_unix_internal_quote_and_empty_arg() {
    #[cfg(unix)]
    {
        let quoted = format!("{:?}", shell_command("echo", &["a'b"]));
        // Debug 输出会把反斜杠转义为 `\\`：`"echo 'a'\\''b'"` 即实际命令字符串
        // `echo 'a'\''b'`（bash 单引号转义序列 `'\''`）。
        assert!(
            quoted.contains("'a'\\\\''b'"),
            "内部单引号应转义为 '\\''，实际: {quoted}"
        );
        let empty = format!("{:?}", shell_command("echo", &[""]));
        assert!(
            empty.contains("''"),
            "空字符串 arg 应保留为 ''，实际: {empty}"
        );
    }
    #[cfg(not(unix))]
    {
        let _ = (format!("{:?}", shell_command("echo", &["a'b"])), format!("{:?}", shell_command("echo", &[""])));
    }
}
