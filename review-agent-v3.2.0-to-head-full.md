# 审查报告：HEAD (9b32e8c4) vs tag agent-v3.2.0

> 审查日期：2026-08-14 ｜ 范围：`git diff agent-v3.2.0..HEAD`（64 commits，135 文件，+21,471 / −612 行）
> 说明：仓库内已有 `review-agent-v3.2.0-to-head.md` 覆盖 2026-08-08 前 19 个 commit（至 2a0918b0）；本报告覆盖**全量 diff**，对旧报告已指出且被后续 commit 修复的项标注「已修复」，并新增 2a0918b0 之后的全部内容（变更面板 / 文件下载 / 队列管理 / daemon 模式 / hunk 操作 / xterm 等）。审查过程未修改任何文件。

---

## 一、改动总览（按功能线）

| 功能线 | 主要 commit 区间 | 核心位置 |
|--------|------------------|----------|
| WebUI Phase 1 + workspace 切换 + !cmd + $ 搜索（旧报告已覆盖） | 73d5431d → 2a0918b0 | web/mod.rs, index.html, dispatch/* |
| 变更面板：git 修改清单 + unified diff + hunk 级 stage/unstage/discard | 1200b2bb → d0b708d7 | web-static/index.html, requests.rs (peri/git_stage, peri/git_patch) |
| 文件下载：read_file_bytes + session/download_file（base64） | 8f8e9461 → 76737d89 | file_reader.rs, download_file.rs |
| 任务队列管理：SessionQueueStore 持久化 + queue/* RPC + 自动 drain | b4f09de7 → 1944942c | queue.rs, requests.rs, control.rs, prompt_exec.rs |
| Linux 发布切 musl 完全静态 + jemalloc 回退 | 630577bd | .cargo/config.toml, Cross.toml, workflows, Cargo.toml |
| daemon 模式（多会话 Web 服务器）+ 前端重连/takeover 完善 | bed43ac9, e17b9508, 9b32e8c4 | daemon/mod.rs, daemon_main.rs, daemon.html |
| 全部旧报告 review 修复波 | 011bee5f, 1c81131a, 5a65790c | 全仓 |

---

## 二、New Feature List（新增功能）

| # | Feature | 位置 |
|---|---------|------|
| 1 | 变更面板：git 修改清单、unified diff 结构化解析、hunk 级 stage/unstage/discard、整文件丢弃 | index.html（renderDiff/hunkbar）、requests.rs `peri/git_stage`/`peri/git_patch`（applyHunk 经 stdin `git apply`，spawn + 断线取消） |
| 2 | 文件下载：二进制安全 `read_file_bytes` + `session/download_file`（原始字节 base64、50 MiB 上限、MIME 表） | file_reader.rs:63, download_file.rs |
| 3 | 任务队列：`SessionQueueStore`（`~/.peri/queues/{sid}.json` 持久化）、进程内 `queue/get\|add\|move\|remove\|clear` + `queue/update` 广播、`queue/run` 手动触发、自动 drain（`decide_advance`/`maybe_advance`）、stdio 双端注册 + drain | queue.rs, requests.rs:635-716, control.rs:352-530, prompt_exec.rs:205-236 |
| 4 | 队列 UI：右栏队列面板、拖拽重排（含 off-by-one 修正 5a21654e）、清空按钮、Ctrl+C 不影响队列、prompting 从 running 派生 | index.html, acp_events/turn.rs |
| 5 | daemon 模式：`peri-daemon` 多会话服务器（按 session 隔离 `WebServerState`、历史 tmp+rename 持久化、cwd 去重复用）、daemon.html | daemon/mod.rs, daemon_main.rs |
| 6 | WS 重连：3 次自动重连 → inactive 模态框、stale-connection 守卫、pending RPC 断线 reject、手动重连重置尝试次数 | index.html:548-674 |
| 7 | xterm 内嵌终端 + 会话标题（`Term.connect` 传 cwd、`peri-session-name` meta + `syncDocTitle`） | index.html:3244-3343, web/mod.rs |
| 8 | 前次评审修复批量落地（见第三节） | 全仓 |

---

## 三、Issue-Fixed List（问题修复）

### 旧报告 Critical/Major 的修复情况（全部验证）

| 旧报告项 | 状态 | 验证 |
|----------|------|------|
| A4 teardown 取消新连接 prompt | ✅ 修复 | `cancel_on_close: Arc<AtomicBool>` + `disarm_prev_connection`（web/mod.rs:257-261, 441, 511；acp_server/mod.rs:419-423, 651-656） |
| A5 takeover 配置槽位无限空转 | ✅ 修复 | 槽位轮询加 ~6s deadline；无在途则 grace 0（web/mod.rs:451-461, 480-488） |
| A7 AskUser 模态框断线不清理 | ✅ 修复 | onclose 统一 resolve 全部队列并复位（index.html:586, 747-753） |
| A16 prompt_locks 内存泄漏 | ✅ 修复 | session/close/delete 清理 lock（mod.rs:626-631） |
| A17 message_id serde 契约 | ✅ 修复 | 4 个 ExecutorEvent 变体 + TextChunk/ThinkingChunk 均加 `#[serde(default)]`；`MessageId::default()` 改 nil UUID（events.rs:200-223, events_v2.rs; message.rs:25-27） |
| A10 !cmd loading 幽灵气泡 | ✅ 修复 | `is_loading` 检查前移到发气泡前 + 专属 blocked 提示（input_area.rs:944-948） |
| A11 last_submitted_text 误删 shell 结果 | ✅ 修复 | `handle_local_user_bubble` 跳过 `!` 文本；回滚前校验尾部气泡匹配（turn.rs:63-66, 174, 225） |
| A14 release.sh stale Cargo.lock | ✅ 修复 | 步骤 2 增加 `cargo update -w` + 提交 lock（release.sh:152-160） |
| A12/A13 list_files 截断与 root 防护 | ✅ 修复 | sort-then-truncate + `truncated` 标志；`walk_filter_entry` depth-0 守卫（list_files.rs:96-104; tools/filesystem/mod.rs:78-84） |
| A9 context_1m 关不掉 | ✅ 修复 | `context_1m: Option<bool>` + `effective_context_1m`（config.rs:193-197；toggles 均写 `Some(v)`） |
| A1 0.0.0.0 未认证 Web 服务 | ❌ **未修复**（见 B1） | main.rs:128 仍默认 `0.0.0.0`，无 Origin/Host/auth 校验，且 daemon 模式扩大暴露面 |
| A2/A3 路径包含防护口径 | ⚠️ 部分 | 明确为「相对路径允许 `..` 逃逸」的**设计决策**（resolve_path 注释与测试均如此），不再自称防护 |

---

## 四、审查发现

### A. 安全（按严重度）

**🔴 CRITICAL**

1. **未认证 Web 服务默认 `0.0.0.0`，且随 daemon 模式扩大暴露面**（`main.rs:128`、`daemon_main.rs:23`、`web/mod.rs:403-424`、`daemon/mod.rs:413-428`）
   `peri web` 与 `peri-daemon` 均默认绑定所有网卡；`/ws/acp` 无 Origin/Host/auth 校验。局域网任意对端可：经 `!cmd`/`peri/shell` 执行任意 `bash -c`（cwd 客户端自选）、`session/prompt` 烧 LLM 配额、`POST /api/sessions` 在任意目录拉起 agent、`GET /api/list_dirs` 全盘目录浏览（daemon/mod.rs:356-366）、git discard 破坏工作区。旧报告已标 CRITICAL，本次新增了 daemon 暴露面与 `list_dirs` 全盘浏览端点。

2. **`session/read_file` / `download_file` 可读取任意进程可读文件**（`requests.rs:499` cwd 默认 `"."`、`file_reader.rs:76-86` resolve_path 允许 `..`、`download_file.rs:41-49`）
   设计上允许 `..` 逃逸（`cwd:"/"` + `path:"etc/passwd"` 直读）；`download_file` 的 doc 注释"自带路径穿越防护"与实际行为（测试显式断言 `..` 可下载，download_file.rs:129）矛盾，注释误导。

**🟠 MAJOR**

3. **`extract_lines` 切片越界 panic，现经网络可达**（`file_reader.rs:100`；`requests.rs:493-494`）
   `session/read_file` 把客户端 `offset`/`limit` 直接作为 `line_start`/`line_end` 传入；`offset=20, limit=10` → `all_lines[19..10]` 直接 panic（无 `start > end` 守卫，仅 `start >= total` 检查）。原 `@file#L20-10` 解析器即可触发，现在一条畸形 RPC 就能打崩 stdio/服务器进程。**建议 `if start >= end` 提前返回**，并补测试。

4. **`read_file_content` 无大小上限全量读入内存**（`file_reader.rs:46,90`）
   `fs::read_to_string` + `raw.lines().collect()` 两遍，多 GB 日志经 `session/read_file` 即 OOM；仅 download_file 有 50 MiB 上限。现经 WS 网络暴露。

5. **`download_file` 50 MiB 校验为 TOCTOU 预检**（`download_file.rs:41-49` vs `read_file_bytes` 重新 canonicalize+read）
   检查用非 canonical `base.join(path)` 的 metadata，读取时重新解析——检查与读取之间 swap/replace 可绕过上限。真实场景概率低，但属可修复的时序缺口。

6. **daemon.html 无 nosniff/CSP 响应头**（`daemon/mod.rs:247-249`）
   SPA（web/mod.rs:352）已加 `X-Content-Type-Options: nosniff`，daemon.html 是回归缺口。

### B. 逻辑故障 / 并发

7. **队列 drain 的拆分读-改-写丢更新**（`queue.rs:181-198`，stdio 镜像 `prompt_exec.rs:212-217`）
   `get` → 克隆上 `decide_advance` → `update(|cur| *cur = q.clone())` 整体覆盖；`get` 与 `update` 之间的并发 `queue/add|move|remove` 被静默丢弃（缓存与磁盘同步丢）。决策应移入 `update` 闭包。

8. **running 标记会计漏洞：手动 prompt 与 drain 交错会"未执行即完成"**（`queue.rs:133-140`）
   `running` 在 spawn 时设置、在**任意**完成时移除；手动 prompt 排在队列项之后时，其完成会把 `running` 指向的（已标记但未执行的）a4 当"已完成"移除并启动 a5。`spawn_prompt_task` 从不设置 running（mod.rs:160-193），标记只是启发式。

9. **drain 自动启动与客户端 `queue/run` 双重启动竞态**（`queue.rs:180-190`）
   自由 prompt 完成且 `running==None` 时自动启动首个 active 项；若前端 `maybeAutoStartQueue` 同时发 `queue/run`，两条路径执行同一项（issue 7 的覆盖写掩盖了标记冲突）。

10. **`queue/clear`/`queue/remove` 留下 dangling `running`**（`requests.rs:692-716`）
    移除 running 项后 `running` 仍引用不存在的 id，`queue/update` 继续广播该幽灵 id。

11. **进程间 tmp 文件碰撞**（`queue.rs:114-120`）
    固定 `{sid}.json.tmp`，stdio + web 双进程写同一 session 竞争 tmp 文件，一方可能 rename 对方半写文件。

12. **daemon 会话删除不取消在途执行**（`daemon/mod.rs:337-349`）
    drop state 但不 abort WS/ACP 服务器、不 cancel 在途 prompt；僵尸会话继续运行，重连后 404。`build_workspace_server` 在 `create_session` 处理器内同步执行（daemon/mod.rs:297），多 POST 会阻塞 worker，无 timeout/spawn_blocking。

13. **teardown disarm 存在 TOCTOU 残留窗口**（`acp_server/mod.rs:651` vs `web/mod.rs:441,511`）
    `cancel_on_close` 先读后做；旧 teardown 已读 true 且被调度出去时，新连接注册 prompt 后 `cancel_all_inflight` 仍可能执行。窄但真实。

14. **`!cmd` 阻塞提交管线且不可取消**（`submit_consumer.rs:44-75,220-227,598-627`）
    shell 与 agent 提交共用同一串行 consumer；`!sleep 60` 阻塞后续提交最多 60s，Ctrl+C 的 cancel 不中止 shell（无超时取消注册路径）。旧报告已提，未彻底解决。

15. **takeover abort 跳过 teardown 清理**（`web/mod.rs:470`）
    abort 截断 `run_acp_server`，`connection_cancel.cancel()` 永不执行——旧连接 detach 的 `peri/shell`/git 任务存活至 60s 上限；abort 后旧清理路径仍可能重插配置槽（web/mod.rs:522-544）。

16. **回滚守卫不完整**（`turn.rs:72-74`）
    `tail_matches` 为 false 时仍把 stale `last_submitted_text` 恢复进输入框（守卫只防删除、不防恢复）：keepgoing→取消会把旧 prompt 复活到输入框。

17. **v2_bridge 丢 message_id**（`v2_bridge.rs:31-44`）
    direct-embed 路径把 chunk 映射为 `message_id: None`，绕开整条新分组链；"全链路透传"仅在 ACP-stdio 路径成立。tool 事件经 `Default::default()` 也发 nil message_id（events_v2_mapper.rs:42,55）。

### C. 性能

18. **drain 写放大**（`queue.rs:100-107`）
    `maybe_advance` 无条件 `update` → 无条件持久化；每 session 每 turn 一次全量 JSON 写盘，即使队列为空。应无变化时跳过。

19. **前端每 chunk 全量重渲染**（index.html:1607）
    `msg.bubbleEl.innerHTML = md(msg.text)` 流式长输出 O(n²)。

20. **50 MiB 整文件 base64 单帧 + 无界 outbound channel**（download_file.rs:73；web/mod.rs:66,87）
    单次下载峰值 ~150-200 MiB（原始 + base64 + JSON 拷贝）；无界 channel 由慢客户端消费不反压（这是刻意的反压解耦，但放大内存峰值）。

21. **`list_files_structured` 全量收集排序后再截断**（list_files.rs:63-104）
    无早期终止，大仓库 O(n log n) + 无界内存；glob 有 1000 条 early break，这里没有。

22. **重连风暴**：`onOpen` 顺序触发 5+ 个重 RPC（index.html:3375-3389）；`sanitize_shell_text` 每帧重跑绕过 md_cache（render.rs:241）。

### D. 过度设计 / 不必要的改动 / 死代码

| 类别 | 项 | 位置 |
|------|----|------|
| 死代码 | `State.replaying` 声明从不读取；`State.configOptions` 只写不读 | index.html:928, 2222 |
| 死代码 | `onToolCallUpdate(u) {}` 空函数 | index.html:1656 |
| 死参数 | `tool_dispatch.rs:294-298` `let _ = ai_msg_id;`（"API 契约"） | peri-agent |
| 轻微过度 | `snapshot_json` + `queue_snapshot` + `send_queue_update` 三件套包裹同一 payload | queue.rs:139, requests.rs:85-87 |
| 重复 | web 集成测试 fixture（`build_test_acp_config`/`spawn_test_server`/`TestWorkspaceSwitcher`）约 450 行与 daemon/mod_test.rs:289-348 复制粘贴 | 测试 |
| 冗余 | `console=false` 时 `fmt::layer` 仍无条件写 `io::sink()`，每事件多格式化一次 | subscriber.rs:96-105（旧报告已提，未改） |

### E. 其他小问题

- **release.sh agm 分支已坏**：`agm/Cargo.toml:4` 用 `version.workspace = true`，`grep '^version = '` 无匹配 → `set -euo pipefail` 直接中止；同时 agent 分支改 `[workspace.package] version` 实际连带 agm——scope 区分是假的（release.sh:98-104, 145）。
- **`list_workspaces` doc 与实现不符**：doc 称"按 updated_at 降序"，实现是 `BTreeMap<String,usize>` 按 cwd 字典序（list_workspaces.rs:22）。
- **`decide_advance` end_turn 兼容修复正确**（1944942c）：`StopReason` 是 `#[serde(rename_all="snake_case")]`，修复前正常完成从不删队列条目——确属真 bug 且已修好。
- **`resolve_path` 语义与 doc 对齐后**：`list_dirs.rs` 旧审查指出的"无防护"其实与 `list_files`/`read_file` 统一为同一种"允许 `..`"策略，只是口径明确化了；工作区边界实质上是客户端自选的，不是真边界。

### F. 测试质量

**好**：`decide_advance` 单测覆盖正常/取消/出错/空队列/end_turn wire 回归/keep-running 不变式；持久化 round-trip + 损坏文件 + 冷路径保留；`#[serde(default)]` round-trip；二进制 0..=255 roundtrip；`!cmd` cwd/非零退出/信号杀/截断；hunk 无换行往返测试。

**缺口**：
- 队列 drain 的 split-RMW 竞态、drain 双重启动、手动 prompt 交错、`queue/run` 分支（mod.rs:444-493 未测）、clear/remove 后 dangling running——均无测试
- `extract_lines` start>end panic、`read_file` offset>limit、`download_file` symlink 逃逸、50 MiB 精确边界——均无测试
- turn.rs 回滚守卫声称修复的回归无对应测试；`!cmd` loading 阻塞无测试
- daemon：无 `/sessions/{id}/ws/pty`、会话删除清理、标题注入转义、daemon 内 takeover 测试
- release.sh agm 分支无任何 CI/测试（一跑即挂）
- 无任何 Origin/auth/`0.0.0.0` 安全测试

---

## 五、结论与优先处理建议

代码质量整体处于中上水平：新功能（变更面板、队列、下载、daemon）均有配套测试，旧报告 Critical/Major 绝大多数已认真修复，安全卫生（前端全部 `esc()` 转义、git 参数无条件单引号、shell 注入关闭）纪律性强。但仍有以下问题：

1. **合入前必须处理**：🔴 A1（`0.0.0.0` + 无认证 + daemon 新端点）——两次审查均 CRITICAL，应立即默认绑 `127.0.0.1` + Origin 校验 + token。
2. **可被网络触发的 crash**：A3 `extract_lines` 越界 panic（一行 `start >= end` 守卫 + 测试）、A4 无上限文件读。
3. **队列正确性**：B7 split-RMW 丢更新、B8 running 会计漏洞、B10 dangling running——建议把 drain 决策移入 `update` 闭包并补竞态测试。
4. **尽快修复**：B12 daemon 会话删除不清理、release.sh agm 分支、B13 disarm TOCTOU、C18 写放大。
5. **技术债**：前端每 chunk 全量重渲染、`!cmd` 阻塞管线、测试 fixture 去重、`resolve_path` 注释/语义与安全边界文档统一。
