# Web 变更面板 hunk 级 stage/unstage/rollback 实现计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 在 Web 客户端"变更"面板补齐 hunk 级暂存/取消暂存/丢弃与整文件丢弃，实现 `git add -p` / `git reset -p` / `git checkout -p` 的 Web UI 等价能力。

**Architecture:** 前端从 `peri/git_diff` 输出按 `@@` 拆分出文件头 + hunks（逐字原文），点击某块时组装单 hunk patch 经 `peri/git_patch` RPC 的 stdin 管道交给 `git apply --cached [--reverse] --recount --whitespace=nowarn`；整文件丢弃复用 `peri/git_stage` 新增 `action: "discard"`（`git checkout -- <path>`）。全部 git 命令 spawn 执行、5s 超时、不持 sessions 锁、不经 agent/LLM。

**Tech Stack:** Rust（tokio + serde_json，沿用 `peri-tui/src/acp_server/requests.rs` 既有 handler 模式）、单文件前端 `web-static/index.html`（原生 JS，零依赖）。

## Global Constraints

- 粒度仅 hunk 级，不做逐行选择（spec §1）。
- rollback = 丢弃修改（恢复 HEAD/暂存内容），**破坏性**：所有丢弃类操作前端必须经 `confirmBox()` 二次确认（spec §3.4）。
- 已暂存区不提供丢弃按钮，仅保留"取消"（spec §1 决策 3）。
- 未跟踪文件：无 hunk 按钮、无丢弃按钮，仅整文件暂存。
- 截断 diff（`truncated: true`，>200K 字符）：隐藏 hunk 按钮，保留文件级操作。
- 所有 `git apply` patch 经 child **stdin** 管道写入，禁止拼进 shell 参数（无注入面）。
- `--recount --whitespace=nowarn` 必须保留：容忍前端行数误差与尾随空白。
- 写操作 handler 模式：spawn + 5s 超时 + `kill_on_drop(true)` + unix `process_group(0)` + 不持锁（同 `peri/git_stage`）。
- 前端确认复用既有 `confirmBox()`（`#confirm-box` modal，行 418/566）与 `.btn.danger`，不引入新依赖。
- 提交信息遵循仓库惯例并附 `Co-Authored-By: deepseek-v4-flash <deepseek-ai@claude-code-best.win>`。

---

### Task 1: 后端 `peri/git_stage` 增加 `action: "discard"`（整文件丢弃）

**Files:**
- Modify: `peri-tui/src/acp_server/requests.rs:1501-1588`（handler + 文档注释）
- Test: `peri-tui/src/acp_server/requests_test.rs`（`git_stage` 测试段后追加）

**Interfaces:**
- Produces: `handle_git_stage_request(&Value) -> Result<Value, AcpError>` 接受 `action: "discard"`，执行 `git checkout -- <path>`，成功返回 `{"ok": true}`。

- [ ] **Step 1: 写失败测试**

在 `peri-tui/src/acp_server/requests_test.rs` 的 `test_git_stage_含空格路径去引号并可暂存()`（约行 1163）之后追加：

```rust
/// 丢弃工作区修改：工作区恢复 HEAD，清单清空。
#[tokio::test]
async fn test_git_stage_丢弃工作区修改() {
    let tmp = git_repo();
    std::fs::write(tmp.path().join("a.txt"), "one\n").unwrap();
    git_commit_all(&tmp, "init");
    std::fs::write(tmp.path().join("a.txt"), "TWO\n").unwrap();

    let value = handle_git_stage_request(&json!({
        "cwd": tmp.path(), "action": "discard", "path": "a.txt"
    }))
    .await
    .unwrap();
    assert_eq!(value["ok"], json!(true));

    let content = std::fs::read_to_string(tmp.path().join("a.txt")).unwrap();
    assert_eq!(content, "one\n", "工作区应恢复 HEAD 内容");
    let status = handle_git_status_request(&json!({ "cwd": tmp.path() })).await.unwrap();
    assert_eq!(status["changes"], json!([]), "丢弃后应无变更");
}

/// 丢弃双状态文件：仅清工作区部分，暂存内容保留（checkout -- 从 index 恢复）。
#[tokio::test]
async fn test_git_stage_丢弃双状态仅清工作区() {
    let tmp = git_repo();
    std::fs::write(tmp.path().join("a.txt"), "one\n").unwrap();
    git_commit_all(&tmp, "init");
    std::fs::write(tmp.path().join("a.txt"), "TWO\n").unwrap();
    git_run(&tmp, &["add", "a.txt"]);
    std::fs::write(tmp.path().join("a.txt"), "THREE\n").unwrap();

    handle_git_stage_request(&json!({
        "cwd": tmp.path(), "action": "discard", "path": "a.txt"
    }))
    .await
    .unwrap();

    let content = std::fs::read_to_string(tmp.path().join("a.txt")).unwrap();
    assert_eq!(content, "TWO\n", "工作区应恢复到 index（暂存）内容");
    let status = handle_git_status_request(&json!({ "cwd": tmp.path() })).await.unwrap();
    let changes = status["changes"].as_array().unwrap();
    assert_eq!(changes[0]["x"], json!("M"));
    assert_eq!(changes[0]["y"], json!(" "));
}

/// 未跟踪路径 discard：pathspec 不匹配 → Err 携带 git stderr。
#[tokio::test]
async fn test_git_stage_丢弃未跟踪路径报错() {
    let tmp = git_repo();
    std::fs::write(tmp.path().join("u.txt"), "x\n").unwrap();

    let err = handle_git_stage_request(&json!({
        "cwd": tmp.path(), "action": "discard", "path": "u.txt"
    }))
    .await
    .unwrap_err();
    assert!(err.message.contains("peri/git_stage"), "应带前缀: {:?}", err);
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test -p peri-tui --lib git_stage -- --nocapture`
Expected: 3 个新测试 FAIL —— `test_git_stage_丢弃工作区修改` 报 `action` 非法（-32602）。既有测试仍 PASS。

- [ ] **Step 3: 实现 discard 分支**

修改 `peri-tui/src/acp_server/requests.rs`。先更新 handler 文档注释（行 1501-1513）：

```rust
/// `peri/git_stage`：web 客户端"变更"面板对单个文件执行整文件级 git 写操作。
///
/// 参数 `{ "cwd"?: string, "action": "add" | "unstage" | "discard", "path": string }`
/// （cwd 默认 `"."`，path 相对 cwd 解析，语义与 `peri/git_diff` 一致）。
/// - `add`：`git add -- <path>`——工作区变更/未跟踪文件加入暂存区
/// - `unstage`：`git reset -- <path>`——暂存变更退回工作区（暂存的新文件退回
///   未跟踪）。不依赖 HEAD 存在：无提交的空仓库同样适用（`git restore
///   --staged` 在无 HEAD 时报 "could not resolve HEAD"，故用 reset）。
/// - `discard`：`git checkout -- <path>`——工作区恢复到 index 内容（` M` 恢复
///   HEAD、`M M` 仅清工作区部分、暂存内容保留）。破坏性操作，客户端须二次确认。
///
/// 这是写操作（改写 index/工作区），与 `peri/shell` 同类但仅限单文件 git 命令：
/// spawn 执行、5s 超时、不持 sessions 锁、不创建会话、不经 agent/LLM。
/// 失败返回 Err（携带 git stderr），由客户端 toast 展示——与只读 RPC 返回
/// 空结果的展示语义不同。
```

再改 action match（行 1534-1543）：

```rust
    let (program, args): (&str, &[&str]) = match action.as_str() {
        "add" => ("git add", &["--", path.as_str()]),
        "unstage" => ("git reset", &["--", path.as_str()]),
        "discard" => ("git checkout", &["--", path.as_str()]),
        _ => {
            return Err(AcpError::new(
                -32602,
                "peri/git_stage: `action` must be \"add\", \"unstage\" or \"discard\"",
            ));
        }
    };
```

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test -p peri-tui --lib git_stage`
Expected: 全部 PASS（新增 3 个 + 既有 git_stage 测试）。

- [ ] **Step 5: 提交**

```bash
git add peri-tui/src/acp_server/requests.rs peri-tui/src/acp_server/requests_test.rs
git commit -m "feat(web): peri/git_stage 支持整文件丢弃（git checkout --）

变更面板工作区行新增丢弃能力：M M 仅清工作区部分、暂存保留。
破坏性操作，客户端 confirmBox 二次确认。含 3 个单测。

Co-Authored-By: deepseek-v4-flash <deepseek-ai@claude-code-best.win>"
```

---

### Task 2: 后端新增 `peri/git_patch` handler（hunk 级 stage/unstage/discard）

**Files:**
- Modify: `peri-tui/src/acp_server/requests.rs`（`handle_git_stage_request` 结束、`handle_git_commit_request` 文档注释之前插入）
- Test: `peri-tui/src/acp_server/requests_test.rs`

**Interfaces:**
- Produces: `handle_git_patch_request(&Value) -> Result<Value, AcpError>`，参数 `{cwd?, action: "stage"|"unstage"|"discard", path, patch}`，patch 经 stdin 管道给 `git apply`，成功 `{"ok": true}`，失败 Err(-32603) 携带 git stderr。
- Test helper: `split_diff_hunks(&str) -> Vec<String>`（把 unified diff 拆成"文件头+单个 hunk"的 patch 列表）、`git_diff_text(&TempDir, &[&str]) -> String`。
- Consumes: `git_repo()`、`git_run()`、`git_commit_all()`（requests_test.rs 既有，行 867-898）。

- [ ] **Step 1: 写失败测试**

在 `requests_test.rs` 的 `test_git_stage_丢弃未跟踪路径报错`（Task 1 新增）之后、`// ── peri/git_commit` 注释之前追加：

```rust
// ── peri/git_patch：hunk 级 stage/unstage/discard ───────────────────────────

/// 运行 git 并返回 stdout 文本（用于测试内断言 diff 内容）。
fn git_diff_text(tmp: &tempfile::TempDir, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "git {:?} 失败: {:?}", args, out);
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// 把单文件 unified diff 文本拆成"文件头 + 单个 hunk"的 patch 列表。
/// hunk 以 `@@` 行界定；返回的每个 patch = 文件头行 + 一个 hunk 块。
/// 与前端 splitDiff 行为一致（前端组装 patch 后经同一 RPC 应用）。
fn split_diff_hunks(diff: &str) -> Vec<String> {
    let mut header: Vec<&str> = Vec::new();
    let mut hunks: Vec<Vec<&str>> = Vec::new();
    for line in diff.lines() {
        if line.starts_with("@@") {
            hunks.push(vec![line]);
        } else if hunks.is_empty() {
            header.push(line);
        } else {
            hunks.last_mut().unwrap().push(line);
        }
    }
    hunks
        .into_iter()
        .map(|h| {
            let mut p: Vec<String> = header.iter().map(|s| s.to_string()).collect();
            p.extend(h.iter().map(|s| s.to_string()));
            p.join("\n")
        })
        .collect()
}

/// 暂存单块：双 hunk 文件暂存块1 → porcelain MM、暂存区仅块1、工作区仅块2。
/// 注意：两处修改必须相距 >2×上下文行（默认 context=3），否则 git diff 会合并
/// 成单 hunk。20 行文件改第 3/17 行 → 两块（1-6 / 14-20）互不重叠。
#[tokio::test]
async fn test_git_patch_暂存单块() {
    let tmp = git_repo();
    std::fs::write(
        tmp.path().join("a.txt"),
        "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\n17\n18\n19\n20\n",
    )
    .unwrap();
    git_commit_all(&tmp, "init");
    std::fs::write(
        tmp.path().join("a.txt"),
        "1\n2\nTHREE\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\nSEVENTEEN\n18\n19\n20\n",
    )
    .unwrap();

    let diff = git_diff_text(&tmp, &["diff", "--", "a.txt"]);
    let patches = split_diff_hunks(&diff);
    assert_eq!(patches.len(), 2, "应有两块 hunk: {diff}");

    handle_git_patch_request(&json!({
        "cwd": tmp.path(), "action": "stage", "path": "a.txt", "patch": patches[0]
    }))
    .await
    .unwrap();

    let status = handle_git_status_request(&json!({ "cwd": tmp.path() })).await.unwrap();
    let changes = status["changes"].as_array().unwrap();
    assert_eq!(changes[0]["x"], json!("M"), "块1 已暂存");
    assert_eq!(changes[0]["y"], json!("M"), "块2 仍在工作区");

    let staged = git_diff_text(&tmp, &["diff", "--cached", "--", "a.txt"]);
    assert!(staged.contains("+THREE"), "暂存区应含块1: {staged}");
    assert!(!staged.contains("SEVENTEEN"), "暂存区不应含块2: {staged}");
    let work = git_diff_text(&tmp, &["diff", "--", "a.txt"]);
    assert!(work.contains("+SEVENTEEN"), "工作区应含块2: {work}");
    assert!(!work.contains("THREE"), "工作区不应含块1: {work}");
}

/// 取消暂存单块：全量 add 后取消暂存块1 → 块1 回工作区、块2 留暂存区。
#[tokio::test]
async fn test_git_patch_取消暂存单块() {
    let tmp = git_repo();
    std::fs::write(
        tmp.path().join("a.txt"),
        "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\n17\n18\n19\n20\n",
    )
    .unwrap();
    git_commit_all(&tmp, "init");
    std::fs::write(
        tmp.path().join("a.txt"),
        "1\n2\nTHREE\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\nSEVENTEEN\n18\n19\n20\n",
    )
    .unwrap();
    git_run(&tmp, &["add", "a.txt"]);

    let diff = git_diff_text(&tmp, &["diff", "--cached", "--", "a.txt"]);
    let patches = split_diff_hunks(&diff);
    assert_eq!(patches.len(), 2, "应有两块 hunk: {diff}");

    handle_git_patch_request(&json!({
        "cwd": tmp.path(), "action": "unstage", "path": "a.txt", "patch": patches[0]
    }))
    .await
    .unwrap();

    let status = handle_git_status_request(&json!({ "cwd": tmp.path() })).await.unwrap();
    let changes = status["changes"].as_array().unwrap();
    assert_eq!(changes[0]["x"], json!("M"), "块2 仍在暂存");
    assert_eq!(changes[0]["y"], json!("M"), "块1 已回工作区");

    let staged = git_diff_text(&tmp, &["diff", "--cached", "--", "a.txt"]);
    assert!(!staged.contains("THREE"), "块1 应已取消暂存: {staged}");
    assert!(staged.contains("+SEVENTEEN"), "块2 应仍在暂存区: {staged}");
    let work = git_diff_text(&tmp, &["diff", "--", "a.txt"]);
    assert!(work.contains("+THREE"), "块1 应已退回工作区: {work}");
    assert!(!work.contains("SEVENTEEN"), "工作区不应含块2: {work}");
}

/// 丢弃单块：块1 恢复 HEAD、块2 保留。
#[tokio::test]
async fn test_git_patch_丢弃单块() {
    let tmp = git_repo();
    std::fs::write(
        tmp.path().join("a.txt"),
        "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\n17\n18\n19\n20\n",
    )
    .unwrap();
    git_commit_all(&tmp, "init");
    std::fs::write(
        tmp.path().join("a.txt"),
        "1\n2\nTHREE\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\nSEVENTEEN\n18\n19\n20\n",
    )
    .unwrap();

    let diff = git_diff_text(&tmp, &["diff", "--", "a.txt"]);
    let patches = split_diff_hunks(&diff);
    assert_eq!(patches.len(), 2, "应有两块 hunk: {diff}");

    handle_git_patch_request(&json!({
        "cwd": tmp.path(), "action": "discard", "path": "a.txt", "patch": patches[0]
    }))
    .await
    .unwrap();

    let content = std::fs::read_to_string(tmp.path().join("a.txt")).unwrap();
    assert_eq!(
        content,
        "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\nSEVENTEEN\n18\n19\n20\n",
        "块1 应恢复 HEAD、块2 保留"
    );
    let work = git_diff_text(&tmp, &["diff", "--", "a.txt"]);
    assert!(work.contains("+SEVENTEEN"), "块2 应保留: {work}");
    assert!(!work.contains("THREE"), "块1 应已丢弃: {work}");
}

/// 参数校验：缺 patch / 非法 action → Err 带前缀。
#[tokio::test]
async fn test_git_patch_参数校验() {
    let tmp = git_repo();
    let err = handle_git_patch_request(&json!({
        "cwd": tmp.path(), "action": "stage", "path": "a.txt"
    }))
    .await
    .unwrap_err();
    assert!(err.message.contains("patch"), "应提示缺 patch: {:?}", err);

    let err = handle_git_patch_request(&json!({
        "cwd": tmp.path(), "action": "bogus", "path": "a.txt",
        "patch": "diff --git a/a.txt b/a.txt\n"
    }))
    .await
    .unwrap_err();
    assert!(err.message.contains("action"), "应提示 action 非法: {:?}", err);
}

/// patch 内容与文件不符：git apply 失败 → Err 携带 git stderr。
#[tokio::test]
async fn test_git_patch_不匹配patch返回错误() {
    let tmp = git_repo();
    std::fs::write(tmp.path().join("a.txt"), "one\n").unwrap();
    git_commit_all(&tmp, "init");

    let err = handle_git_patch_request(&json!({
        "cwd": tmp.path(), "action": "stage", "path": "a.txt",
        "patch": "diff --git a/a.txt b/a.txt\nindex 1111111..2222222 100644\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-one\n+GHOST\n"
    }))
    .await
    .unwrap_err();
    assert!(err.message.contains("peri/git_patch"), "应带前缀: {:?}", err);
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test -p peri-tui --lib git_patch`
Expected: 编译失败 —— `handle_git_patch_request` 未定义（error[E0425]）。

- [ ] **Step 3: 实现 handler**

在 `requests.rs` 的 `handle_git_stage_request` 结束（`Ok(serde_json::json!({ "ok": true }))` 后的 `}`，约行 1588）与 `/// `peri/git_commit`` 注释（行 1590）之间插入：

```rust
/// `peri/git_patch`：web 客户端"变更"面板对单文件执行 hunk 级操作。
///
/// 参数 `{ "cwd"?: string, "action": "stage" | "unstage" | "discard",
/// "path": string, "patch": string }`（cwd 默认 `"."`，path 仅用于错误消息，
/// 实际内容由 patch 驱动）。`patch` 为前端从 `peri/git_diff` 输出逐字截取的
/// 单 hunk patch（文件头 + 一个 `@@` 块）。
/// - `stage`：`git apply --cached --recount --whitespace=nowarn` —— 工作区 hunk 加入暂存区
/// - `unstage`：`git apply --cached --reverse --recount --whitespace=nowarn` ——
///   暂存 hunk 退回工作区（修改保留）
/// - `discard`：`git apply --reverse --recount --whitespace=nowarn` —— 丢弃工作区
///   hunk（恢复 HEAD，破坏性，客户端须二次确认）
///
/// patch 经 child stdin 写入（`-` 读标准输入，不落地临时文件；bash 包装下 stdin
/// 直通 git apply），文本不进 shell 参数，无注入面。`--recount` 容忍前端组装的
/// hunk 行数误差、`--whitespace=nowarn` 容忍往返尾随空白。
/// 写操作（改写 index/工作区），spawn 执行、5s 超时、不持 sessions 锁、不创建
/// 会话、不经 agent/LLM（同 `peri/git_stage`）。失败返回 Err 携带 git stderr，
/// 由客户端 toast 展示。
pub(crate) async fn handle_git_patch_request(params: &Value) -> Result<Value, AcpError> {
    let cwd = params
        .get("cwd")
        .and_then(|v| v.as_str())
        .unwrap_or(".")
        .to_string();
    let path = params
        .get("path")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if path.is_empty() {
        return Err(AcpError::new(-32602, "peri/git_patch: missing `path`"));
    }
    let patch = params
        .get("patch")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if patch.is_empty() {
        return Err(AcpError::new(-32602, "peri/git_patch: missing `patch`"));
    }
    let action = params
        .get("action")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let args: &[&str] = match action.as_str() {
        "stage" => &["--cached", "--recount", "--whitespace=nowarn", "-"],
        "unstage" => &["--cached", "--reverse", "--recount", "--whitespace=nowarn", "-"],
        "discard" => &["--reverse", "--recount", "--whitespace=nowarn", "-"],
        _ => {
            return Err(AcpError::new(
                -32602,
                "peri/git_patch: `action` must be \"stage\", \"unstage\" or \"discard\"",
            ));
        }
    };

    let mut command = peri_middlewares::process::shell_command("git apply", args);
    command
        .current_dir(&cwd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        // 使 bash 成为进程组组长——超时 kill 时连带子进程，避免孤儿进程存活
        command.process_group(0);
    }

    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(_) => return Err(AcpError::new(-32603, "peri/git_patch: 无法启动 git")),
    };
    let pid = child.id();
    // patch 写入 stdin 后显式 close（EOF），git apply 才结束读取
    if let Some(mut stdin) = child.stdin.take() {
        use tokio::io::AsyncWriteExt;
        if let Err(e) = stdin.write_all(patch.as_bytes()).await {
            tracing::debug!(error = %e, "peri/git_patch: 写入 stdin 失败");
        }
        drop(stdin);
    }
    let output = match tokio::time::timeout(
        std::time::Duration::from_secs(5),
        child.wait_with_output(),
    )
    .await
    {
        Ok(Ok(out)) => out,
        Ok(Err(_)) => return Err(AcpError::new(-32603, "peri/git_patch: 执行失败")),
        Err(_) => {
            // 超时：显式杀进程组兜底（kill_on_drop 只杀直接子进程）
            if let Some(pid) = pid {
                peri_middlewares::process::kill_process_group(pid, "KILL");
            }
            return Err(AcpError::new(-32603, "peri/git_patch: 执行超时"));
        }
    };
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let msg = if err.is_empty() {
            "git apply 执行失败".to_string()
        } else {
            err
        };
        return Err(AcpError::new(-32603, format!("peri/git_patch: {msg}")));
    }
    Ok(serde_json::json!({ "ok": true }))
}
```

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test -p peri-tui --lib git_patch`
Expected: 全部 PASS（5 个新测试）。

- [ ] **Step 5: 提交**

```bash
git add peri-tui/src/acp_server/requests.rs peri-tui/src/acp_server/requests_test.rs
git commit -m "feat(web): peri/git_patch hunk 级 stage/unstage/discard

git apply --cached [--reverse] --recount --whitespace=nowarn，patch 经
stdin 管道写入。含 5 个单测（暂存/取消暂存/丢弃单块、参数校验、不匹配报错）。

Co-Authored-By: deepseek-v4-flash <deepseek-ai@claude-code-best.win>"
```

---

### Task 3: 后端分发注册 `peri/git_patch`

**Files:**
- Modify: `peri-tui/src/acp_server/mod.rs:503`（`peri/git_commit` 分支前插入）

**Interfaces:**
- Consumes: `requests::handle_git_patch_request(&Value) -> Result<Value, AcpError>`（Task 2）。
- Produces: WebSocket JSON-RPC `peri/git_patch` 可被前端调用，`connection_cancel` 断线取消。

- [ ] **Step 1: 实现注册分支**

在 `mod.rs` 行 502（`peri/git_stage` 分支的 `});`）与行 503（`} else if method == "peri/git_commit" {`）之间插入：

```rust
                } else if method == "peri/git_patch" {
                    // Web 客户端"变更"面板 hunk 级暂存/取消暂存/丢弃（git apply
                    // --cached [--reverse]，patch 经 stdin 管道）。单文件写操作，
                    // 5s 超时，spawn 执行不阻塞 ACP 循环、不持 sessions 锁、不创建
                    // 会话、不经 agent/LLM。失败以 Err 返回，由客户端 toast 展示。
                    let transport = Arc::clone(&transport);
                    let git_cancel = connection_cancel.clone();
                    tokio::spawn(async move {
                        let result = tokio::select! {
                            r = requests::handle_git_patch_request(&params) => r,
                            _ = git_cancel.cancelled() => {
                                Err(AcpError::new(-32800, "peri/git_patch: connection closed"))
                            }
                        };
                        let _ = transport.send_response(id, result).await;
                    });
```

- [ ] **Step 2: 编译验证**

Run: `cargo build -p peri-tui`
Expected: 编译成功，无 warning。

- [ ] **Step 3: 提交**

```bash
git add peri-tui/src/acp_server/mod.rs
git commit -m "feat(web): 注册 peri/git_patch 分发（spawn + 断线取消）

Co-Authored-By: deepseek-v4-flash <deepseek-ai@claude-code-best.win>"
```

---

### Task 4: 前端 diff 结构化解析 + hunk 按钮渲染

**Files:**
- Modify: `peri-tui/web-static/index.html`
  - CSS：行 46 后（`.btn.danger`）、行 244 后（`.dl.hunkbar` / `#diff-acts`）
  - State：行 848-849 后（`diffHeader` / `diffHunks` / `diffTruncated`）
  - JS：`loadDiff`（行 1788-1809）、`renderDiff`（行 1814-1847）

**Interfaces:**
- Produces: `splitDiff(text) -> {header: string[], hunks: [{header, lines[]}]}`；`State.diffHeader` / `State.diffHunks` / `State.diffTruncated`；`renderDiff` 在 hunk 块头渲染 `button[data-hunk-act][data-i]`。
- Consumes: `peri/git_diff` 响应 `{diff, truncated}`（既有）。
- 前端无测试基建，手动验证（见 Step 3）。

- [ ] **Step 1: 实现**

**1a. CSS**：在行 46 `.btn.danger:hover` 后加基础样式：

```css
            .btn.danger { background: #5c2a2a; border-color: #8a4a4a; }
```

在行 244 `.dl.meta .tx { color: var(--dim); }` 后加 hunk 操作栏与 diff 头栏按钮容器：

```css
            .dl.hunkbar { padding: 4px 6px 2px; }
            .dl.hunkbar .tx { display: flex; gap: 6px; }
            .dl.hunkbar .btn { padding: 1px 8px; font-size: 11px; }
            #diff-acts { display: flex; gap: 4px; flex-shrink: 0; }
```

**1b. State**：在行 849 `diffHasWorktree: false,` 后加：

```js
            diffHeader: null,          // diff 元信息行（diff --git/index/---/+++ 等，逐字原文）
            diffHunks: [],             // [{header, lines[]}] —— 每个 @@ 块的原始行
            diffTruncated: false,      // diff 是否被截断（截断时禁用 hunk 操作）
```

**1c. 替换 `loadDiff`**（行 1788-1809 整体替换）：

```js
        async function loadDiff() {
            const cwd = (State.currentCwd && State.currentCwd !== ".") ? State.currentCwd : ".";
            const el = $("diff-content");
            el.innerHTML = '<div style="color:var(--dim);padding:6px">加载中…</div>';
            try {
                const res = await Acp.rpc("peri/git_diff", {
                    cwd,
                    path: State.diffPath,
                    staged: State.diffStaged,
                    untracked: State.diffUntracked,
                }, "git_diff");
                const text = (res && res.diff) || "";
                const split = splitDiff(text);
                State.diffHeader = split.header;
                State.diffHunks = split.hunks;
                State.diffTruncated = !!(res && res.truncated);
                el.innerHTML = renderDiff(text);
                if (State.diffTruncated) {
                    const note = document.createElement("div");
                    note.style.cssText = "color:var(--dim);padding:6px;font-size:11px";
                    note.textContent = "（diff 已截断，仅显示前 200K 字符，禁用逐块操作）";
                    el.appendChild(note);
                }
            } catch (e) {
                el.innerHTML = `<div style="color:var(--err);padding:6px">加载失败: ${esc(e && e.message)}</div>`;
            }
        }
```

**1d. 新增 `splitDiff`（放在 `renderDiff` 之前）**：

```js
        // 把 unified diff 文本拆成文件头 + hunks（保留逐字原文，供 hunk patch 组装）。
        // 与 renderDiff 的行分类互补：这里是结构化拆分，那里是渲染 + 行号推算。
        function splitDiff(text) {
            const lines = text.split("\n");
            while (lines.length && lines[lines.length - 1] === "") lines.pop();
            const header = [];
            const hunks = [];
            for (const raw of lines) {
                if (raw.startsWith("@@")) hunks.push({ header: raw, lines: [] });
                else if (hunks.length) hunks[hunks.length - 1].lines.push(raw);
                else header.push(raw);
            }
            return { header, hunks };
        }
```

**1e. 替换 `renderDiff`**（行 1814-1847 整体替换）——消费 `splitDiff` 结构、按块渲染、hunk 块头挂操作按钮：

```js
        // 解析 unified diff 为行式渲染：旧/新行号列 + 红绿行色（无外部依赖）。
        // 每个 @@ 块头渲染操作按钮行（hunkbar）：未跟踪/截断时整行省略。
        // 按钮仅带 data-hunk-act/data-i，点击由 #diff-content 事件委托处理。
        function renderDiff(text) {
            if (!text) return '<div style="color:var(--dim);padding:6px">无差异</div>';
            const { header, hunks } = splitDiff(text);
            let html = "";
            for (const raw of header) {
                html += `<div class="dl meta"><span class="no"></span><span class="nn"></span><span class="tx">${esc(raw)}</span></div>`;
            }
            if (!hunks.length) {
                return html || '<div style="color:var(--dim);padding:6px">无差异</div>';
            }
            const canHunk = !State.diffUntracked && !State.diffTruncated;
            hunks.forEach((h, i) => {
                if (canHunk) {
                    const acts = State.diffStaged
                        ? `<button class="btn" data-hunk-act="unstage" data-i="${i}" title="取消暂存此块（退回工作区）">取消此块</button>`
                        : `<button class="btn" data-hunk-act="stage" data-i="${i}" title="把此块加入暂存区">暂存此块</button>` +
                          `<button class="btn danger" data-hunk-act="discard" data-i="${i}" title="丢弃此块修改（不可恢复）">丢弃此块</button>`;
                    html += `<div class="dl hunkbar"><span class="no"></span><span class="nn"></span><span class="tx">${acts}</span></div>`;
                }
                html += `<div class="dl hunk"><span class="no"></span><span class="nn"></span><span class="tx">${esc(h.header)}</span></div>`;
                let oldNo = 0, newNo = 0;
                const m = h.header.match(/^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@/);
                if (m) { oldNo = +m[1]; newNo = +m[2]; }
                for (const raw of h.lines) {
                    if (raw.startsWith("\\")) {
                        // \ No newline at end of file：元信息行，不推进号
                        html += `<div class="dl meta"><span class="no"></span><span class="nn"></span><span class="tx">${esc(raw)}</span></div>`;
                    } else if (raw.startsWith("+")) {
                        html += `<div class="dl add"><span class="no"></span><span class="nn">${newNo || ""}</span><span class="tx">${esc(raw)}</span></div>`;
                        if (newNo) newNo++;
                    } else if (raw.startsWith("-")) {
                        html += `<div class="dl del"><span class="no">${oldNo || ""}</span><span class="nn"></span><span class="tx">${esc(raw)}</span></div>`;
                        if (oldNo) oldNo++;
                    } else {
                        html += `<div class="dl ctx"><span class="no">${oldNo || ""}</span><span class="nn">${newNo || ""}</span><span class="tx">${esc(raw)}</span></div>`;
                        if (oldNo) oldNo++;
                        if (newNo) newNo++;
                    }
                }
            });
            return html;
        }
```

- [ ] **Step 2: 构建验证**

Run: `cargo build -p peri-tui`
Expected: 编译成功（index.html 经 `include_str!` 打包，构建即语法校验了 HTML 文本嵌入，JS 语法在浏览器侧）。

- [ ] **Step 3: 手动验证**

启动 Web 客户端：`cargo run -p peri-tui -- web --client --host 127.0.0.1 --port 8080`，浏览器打开 `http://127.0.0.1:8080`，切到"变更"tab：

- 打开一个含 2 处以上修改的文件 diff：每个 `@@` 块头出现 `[暂存此块] [丢弃此块]`（工作区模式）；切"已暂存"模式出现 `[取消此块]`。
- 未跟踪文件 diff：无 hunk 按钮。
- 行号与红绿行色渲染与改造前一致。

- [ ] **Step 4: 提交**

```bash
git add peri-tui/web-static/index.html
git commit -m "feat(web): diff 结构化解析 + hunk 操作按钮渲染

splitDiff 按 @@ 拆分文件头/hunks 保留原文；renderDiff 消费结构并在
每块头挂 暂存此块/丢弃此块/取消此块 按钮；截断与未跟踪禁用 hunk 操作。

Co-Authored-By: deepseek-v4-flash <deepseek-ai@claude-code-best.win>"
```

---

### Task 5: 前端 hunk 操作执行（applyHunk + afterGitOp + 事件委托）

**Files:**
- Modify: `peri-tui/web-static/index.html`
  - JS：`stageFile` 之后（行 1714 后）新增 `applyHunk` / `afterGitOp`
  - 事件接线：行 2225（`btn-close-diff` 后）加 `#diff-content` 点击委托

**Interfaces:**
- Produces: `applyHunk(action, i)`——组装 patch 调 `peri/git_patch`，成功后 `refreshChanges()` + `afterGitOp()`；`afterGitOp()`——按 `State.changes` 重算模式/关闭 diff 视图。
- Consumes: `State.diffHeader` / `State.diffHunks` / `State.diffPath` / `State.diffStaged`（Task 4）、`confirmBox()`（既有，行 566）、`Acp.rpc`（既有）。
- 前端无测试基建，手动验证。

- [ ] **Step 1: 实现**

**1a. 在 `stageFile` 函数（行 1714 的 `}`）之后新增：**

```js
        // hunk 级操作：组装单 hunk patch（文件头 + 该块原文），调 peri/git_patch。
        // 成功后刷新清单并按 afterGitOp 决定重载 diff / 切模式 / 回清单。
        let patching = false;
        async function applyHunk(action, i) {
            if (patching) return;
            const h = State.diffHunks[i];
            if (!h) return;
            if (action === "discard") {
                const ok = await confirmBox("丢弃此块的修改？此操作不可恢复。");
                if (!ok) return;
            }
            patching = true;
            try {
                const cwd = (State.currentCwd && State.currentCwd !== ".") ? State.currentCwd : ".";
                const patch = (State.diffHeader || []).join("\n") + "\n" +
                    h.header + "\n" + h.lines.join("\n");
                await Acp.rpc("peri/git_patch", { cwd, action, path: State.diffPath, patch }, "git_patch");
                await refreshChanges();
                await afterGitOp();
            } catch (e) {
                const msg = ((e && e.message) || "操作失败").replace(/^peri\/git_patch:\s*/, "");
                toast(`操作失败: ${msg}`);
            } finally {
                patching = false;
            }
        }

        // git 写操作成功后：按最新清单决定 diff 视图去向。
        // 文件已无变更 → 回清单；当前模式已空 → 切另一模式；否则原模式重载。
        async function afterGitOp() {
            const c = State.changes.find((x) => x.path === State.diffPath);
            if (!c) { showChangesList(); return; }
            const hasStaged = c.x !== " " && c.x !== "?";
            const hasWorktree = c.y !== " " && c.y !== "?";
            if (State.diffStaged && !hasStaged && hasWorktree) {
                State.diffStaged = false;            // 暂存区已空 → 切工作区
            } else if (!State.diffStaged && !hasWorktree && hasStaged) {
                State.diffStaged = true;             // 工作区已空 → 切暂存区
            } else if (!hasStaged && !hasWorktree) {
                showChangesList();
                return;
            }
            State.diffUntracked = c.x === "?" || c.y === "?";
            State.diffHasStaged = hasStaged;
            State.diffHasWorktree = hasWorktree;
            renderDiffMode();
            renderDiffActs();
            loadDiff();
        }
```

> 注：`renderDiffActs()` 在 Task 6 定义；若按顺序执行，Task 6 合入前此处会引用未定义函数——请确保 Task 6 完成后再做浏览器验证（跨任务引用是设计意图）。

**1b. 事件接线**：在行 2225 `$("btn-close-diff").onclick = showChangesList;` 之后加：

```js
            // hunk 操作按钮：diff 内容区事件委托（按钮由 renderDiff 生成）
            $("diff-content").onclick = (ev) => {
                const btn = ev.target.closest("button[data-hunk-act]");
                if (!btn) return;
                applyHunk(btn.dataset.hunkAct, parseInt(btn.dataset.i, 10));
            };
```

- [ ] **Step 2: 构建验证**

Run: `cargo build -p peri-tui`
Expected: 编译成功。

- [ ] **Step 3: 手动验证**（需 Task 6 完成后整体验证，见 Task 6 Step 3）

- [ ] **Step 4: 提交**

```bash
git add peri-tui/web-static/index.html
git commit -m "feat(web): hunk 操作执行（applyHunk + 刷新/切模式/回清单）

组装单 hunk patch 调 peri/git_patch；丢弃经 confirmBox；afterGitOp 按
最新清单自动切工作区/暂存模式或回清单。事件委托挂在 #diff-content。

Co-Authored-By: deepseek-v4-flash <deepseek-ai@claude-code-best.win>"
```

---

### Task 6: 前端文件级丢弃（清单行 + diff 头栏 + confirmBox）

**Files:**
- Modify: `peri-tui/web-static/index.html`
  - HTML：行 401-403（`#diff-head` 加 `#diff-acts`）
  - JS：`appendChangesSection`（行 1689-1691 的 `act`）、`stageFile`（行 1705-1714 加 discard 确认与 diff 联动）、`openDiff`（行 1760-1761 调 `renderDiffActs`）、`renderDiffMode`（行 1781-1782 模式切换后调 `renderDiffActs`）、新增 `renderDiffActs`

**Interfaces:**
- Produces: `renderDiffActs()`——按 `State.diffStaged`/`diffUntracked` 渲染 diff 头栏文件级按钮并委托 `stageFile(State.diffPath, act)`；`stageFile` 支持 `action: "discard"`（confirmBox + diff 联动）。
- Consumes: `stageFile(path, action)`（既有，扩展）、`afterGitOp()`（Task 5）、`confirmBox()`。
- 前端无测试基建，手动验证。

- [ ] **Step 1: 实现**

**1a. HTML**：`#diff-head`（行 400-404）在 `#diff-file` 与 `#diff-mode` 之间插入 `<span id="diff-acts"></span>`：

```html
                        <div id="diff-head">
                            <span id="diff-file"></span>
                            <span id="diff-acts"></span>
                            <span id="diff-mode"></span>
                            <button class="btn" id="btn-close-diff" title="返回变更列表">← 返回</button>
                        </div>
```

**1b. `appendChangesSection`**：行 1689-1691 的 `act` 行替换为（未跟踪行不渲染丢弃按钮）：

```js
                const act = isStaged
                    ? `<button class="btn" data-act="unstage" title="取消暂存（退回变更）">− 取消</button>`
                    : `<button class="btn" data-act="add" title="加入暂存区">+ 暂存</button>` +
                      (st === "?" ? "" : `<button class="btn danger" data-act="discard" title="丢弃全部工作区修改（不可恢复）">丢弃</button>`);
```

**1c. `stageFile`**（行 1705-1714）整体替换为：

```js
        // 文件级操作：add/unstage/discard。discard 为破坏性操作，先 confirmBox；
        // 成功后刷新清单；若从 diff 头栏操作且文件无变更则回清单，否则重载 diff。
        async function stageFile(path, action) {
            if (action === "discard") {
                const ok = await confirmBox(`丢弃文件 ${path} 的全部工作区修改？此操作不可恢复。`);
                if (!ok) return;
            }
            const cwd = (State.currentCwd && State.currentCwd !== ".") ? State.currentCwd : ".";
            try {
                await Acp.rpc("peri/git_stage", { cwd, action, path }, "git_stage");
                await refreshChanges();
                if (State.diffOpen && State.diffPath === path) await afterGitOp();
            } catch (e) {
                const msg = ((e && e.message) || "请检查 git 状态").replace(/^peri\/git_stage:\s*/, "");
                toast(`操作失败: ${msg}`);
            }
        }
```

**1d. 新增 `renderDiffActs`**（放在 `renderDiffMode` 之后，行 1786 后）：

```js
        // diff 头栏文件级操作：工作区 [暂存文件][丢弃文件]；暂存 [取消暂存文件]；未跟踪只 [暂存文件]
        function renderDiffActs() {
            const el = $("diff-acts");
            let html = "";
            if (State.diffStaged) {
                html += `<button class="btn" data-act="unstage" title="取消暂存（退回变更）">取消暂存文件</button>`;
            } else if (State.diffUntracked) {
                html += `<button class="btn" data-act="add" title="加入暂存区">暂存文件</button>`;
            } else {
                html += `<button class="btn" data-act="add" title="加入暂存区">暂存文件</button>` +
                        `<button class="btn danger" data-act="discard" title="丢弃全部工作区修改（不可恢复）">丢弃文件</button>`;
            }
            el.innerHTML = html;
            el.onclick = (ev) => {
                const btn = ev.target.closest("button[data-act]");
                if (!btn) return;
                stageFile(State.diffPath, btn.dataset.act);
            };
        }
```

**1e. `openDiff`**：行 1760 `renderDiffMode();` 之后加 `renderDiffActs();`：

```js
            renderDiffMode();
            renderDiffActs();
            loadDiff();
```

**1f. `renderDiffMode`** 的模式切换按钮 handler（行 1781-1783）：`renderDiffMode();` 之后加 `renderDiffActs();`：

```js
                b.onclick = () => {
                    State.diffStaged = b.dataset.mode === "staged";
                    renderDiffMode();
                    renderDiffActs();
                    loadDiff();
                };
```

- [ ] **Step 2: 构建验证**

Run: `cargo build -p peri-tui`
Expected: 编译成功。

- [ ] **Step 3: 手动验证**（Task 4/5/6 合并清单）

启动：`cargo run -p peri-tui -- web --client --host 127.0.0.1 --port 8080`，打开 `http://127.0.0.1:8080`，切"变更"tab。准备一个含 2 处独立修改的已跟踪文件：

1. **逐块暂存**：工作区模式点 `[暂存此块]`（块1）→ 清单变 `MM`；工作区 diff 仅剩块2；切"已暂存"模式见块1；点 `[取消此块]` → 块1 回工作区。
2. **逐块丢弃**：工作区模式点 `[丢弃此块]` → 弹 `confirmBox`；确认 → 该块恢复、文件内容验证；取消 → 无变化。
3. **整文件丢弃**：清单行点 `[丢弃]`（非未跟踪行）→ confirmBox 确认 → 文件恢复 HEAD、行消失。`M M` 状态丢弃仅清工作区、暂存保留（切已暂存模式仍见块）。
4. **diff 头栏**：工作区模式见 `[暂存文件] [丢弃文件]`；已暂存模式见 `[取消暂存文件]`；未跟踪文件只 `[暂存文件]`。
5. **未跟踪**：无 hunk 按钮、无丢弃按钮；`[暂存]` 正常。
6. **截断**：大文件（>200K 字符 diff）无 hunk 按钮，文件级操作正常。
7. **提交**：commit 后清单清空、diff 视图自动回清单。
8. **hunk 按钮 loading**：连续快速点击同块不重复提交（patching 防重）。

- [ ] **Step 4: 提交**

```bash
git add peri-tui/web-static/index.html
git commit -m "feat(web): 文件级丢弃 + diff 头栏文件操作

清单工作区行加丢弃按钮、diff 头栏按模式渲染 暂存文件/丢弃文件/取消暂存
文件；discard 经 confirmBox；stageFile 成功后联动 afterGitOp 刷新 diff。

Co-Authored-By: deepseek-v4-flash <deepseek-ai@claude-code-best.win>"
```

---

### Task 7: 收尾验证（clippy + 全量测试）

**Files:**
- 无代码改动（验证性任务）

- [ ] **Step 1: 运行全部 git 相关单测**

Run: `cargo test -p peri-tui --lib git_`
Expected: 全部 PASS（git_info / git_status / git_diff / git_stage / git_patch / git_commit）。

- [ ] **Step 2: 运行 peri-tui 全量 lib 测试**

Run: `cargo test -p peri-tui --lib`
Expected: 全部 PASS（确认未破坏既有 handler 行为）。

- [ ] **Step 3: clippy 全 workspace**

Run: `cargo clippy --workspace --all-targets -- -D warnings`
Expected: 无任何 warning（CLAUDE.md 强制门槛）。

- [ ] **Step 4: doc 测试**

Run: `cargo test --workspace --doc`
Expected: PASS（确认文档注释未破坏 doc tests）。

- [ ] **Step 5: 确认设计文档与计划已提交**

Run: `git log --oneline -- docs/superpowers/specs/2026-08-10-webui-changes-hunk-design.md docs/superpowers/plans/2026-08-10-webui-changes-hunk.md`
Expected: spec 已有 commit（c169340a）；若本计划文件尚未提交，追加提交：
`git add docs/superpowers/plans/2026-08-10-webui-changes-hunk.md && git commit -m "docs(plan): web 变更面板逐块 stage/unstage/rollback 实现计划"`

- [ ] **Step 6: 确认全部已提交**

Run: `git status` 与 `git log --oneline -6`
Expected: 4 个 feature commit（Task 1-3, 4-6 合并为 3 个前端 commit，共 6 个）+ 工作区干净（除既有未跟踪文件：`docs/superpowers/specs/` 历史 spec、`review-agent-v3.2.0-to-head.md`——**不要**提交这些）。
