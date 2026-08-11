# 审查报告：HEAD (2a0918b0) vs tag agent-v3.2.0

> 审查日期：2026-08-08 ｜ 范围：`git diff agent-v3.2.0..HEAD`

## 一、改动说明

- **规模**：19 commits，87 个文件变更，+10,412 / −159 行。
- **主题**：整个 diff 围绕 **WebUI Phase 1** 展开（`peri web --client` Web 客户端），并叠加 workspace 切换、`!cmd` 本地 shell、`$` 全路径搜索、context_1m legacy 兼容等 5 条功能线：
  1. **WebUI Phase 1**（73d5431d → f54698eb）：新增 ACP 双端方法（stdio + TCP server 各实现一遍）、`peri-tui/src/web/mod.rs`（~1156 行 WS 服务器）、`web-static/index.html`（2139 行单文件 SPA）、Web 重连恢复、前端中断控制、tracing 控制台。
  2. **Workspace 切换**（55e19358 → b174a875）：`workspace/list_dirs` / `workspace/open` / `session/list_workspaces` dispatch 纯函数 + stdio/server 双端注册 + `AcpServerConfig` 新增 `active_cwd`/`workspace_switch` + session/new 强制 cwd + 归还防 clobber（workspace_gen 代数）。
  3. **会话生命周期解耦**（0e620e8d）：session 不再随连接销毁，进程级 `SessionRegistry` 共享。
  4. **消息关联**：message_id 全链路透传（events → mapper → messages）+ `session/set_hidden`/includeHidden + 多客户端占用/强制接管 + AskUser/权限审批模态框。
  5. **杂项**：`!cmd` 本地 shell（TUI + `peri/shell` WS 端点）、`$` 全路径搜索工具 `list_files`（middlewares + dispatch）、legacy `context_1m` + `effective_context_1m`、`scripts/release.sh`。

## 二、New Feature List

| # | Feature | 位置 |
|---|---------|------|
| 1 | Web 客户端 `peri web --client`（WS ACP + PTY + SPA） | peri-tui/src/web/, web-static/ |
| 2 | 新 ACP 方法双端注册：`workspace/list_dirs`、`workspace/open`、`session/list_workspaces`、`session/set_hidden`、`session/list_files`、`session/read_file` | dispatch/* + acp_server/requests.rs + acp_stdio/session/control.rs |
| 3 | message_id 全链路透传（live chunk 与持久化消息可关联） | peri-agent/events*.rs, model_bridge.rs; peri-acp/event/mapper.rs |
| 4 | 会话隐藏/显示 + includeHidden 过滤 | session/set_hidden, list_sessions.rs |
| 5 | Web tracing 控制台层 | telemetry/subscriber.rs |
| 6 | 多客户端占用 / 强制接管（?takeover=1）+ session/busy 通知 | web/mod.rs |
| 7 | Web 重连恢复 + 会话生命周期与连接解耦 | web/mod.rs, SessionRegistry |
| 8 | workspace 切换 + 归还防 clobber + active_cwd | web/mod.rs, state_builders.rs |
| 9 | legacy 顶层 `context_1m` 兼容 + `effective_context_1m` 统一判断 | provider/config.rs, panels/model.rs |
| 10 | `$` 全路径文件搜索（list_files 工具 + session/list_files dispatch） | middlewares/tools/filesystem/list_files.rs, dispatch/list_files.rs |
| 11 | `!cmd` 本地 shell（TUI 输入区 + web `peri/shell`） | kit/submit_consumer.rs, input_area.rs, acp_server/requests.rs |
| 12 | release.sh 版本发布脚本 | scripts/release.sh |

## 三、Issue-Fixed List

| Commit | 修复内容 |
|--------|---------|
| d2afc918 | list_dirs 测试 `iter().any()` → `contains()` |
| 0a3bf83c | stale pane reset；clobber 测试 teardown 等待；list_dirs 错误保真度；stdio 错误码；res.cwd 回退 |
| f54698eb | WebSocket 连接处理与 session 管理改进（重连/心跳） |
| 0a3bf83c 内 | stdio `workspace/open` 错误码修正（部分） |

## 四、审查发现

### A. 逻辑故障 / 安全（按严重度）

**🔴 CRITICAL**

1. **未认证 Web 服务默认绑定 `0.0.0.0`，可远程任意命令执行**（`peri-tui/src/main.rs:127`、`web/mod.rs:289-300`、`acp_server/requests.rs:1267-1284`）
   `handle_ws_acp` 无任何 Origin/Host/auth 校验，默认 host 为 `0.0.0.0`；局域网内任意对端可连 `/ws/acp` 调用 `peri/shell`（`bash -c`，cwd 客户端自选）、`session/delete`（删持久化数据）、`workspace/open`（重定向任意目录）、`session/prompt`（烧 LLM 配额）；`/ws/pty` 同样暴露真 shell PTY。建议：默认绑定 `127.0.0.1`，校验 Origin/Host，或生成一次性 token 注入 URL。

**🟠 MAJOR（逻辑故障）**

2. **`workspace/list_dirs` 无路径包含防护，可列出任意目录**（`peri-acp/src/dispatch/list_dirs.rs:16-25`）
   仅 `Path::new(cwd).join(path)` + `canonicalize()` + `is_dir()`，`join` 遇绝对路径直接替换 base、`..` 不拦截。同批功能 `session/list_files` 有 `resolve_within`/`starts_with` 防护（`dispatch/list_files.rs:11-24`），兄弟方法防护口径不一致。建议统一复用 `resolve_within`。

3. **`session/list_files` / `session/read_file` 的包含防护可被客户端绕过**（`dispatch/list_files.rs:11-24`、`requests.rs:469/481`、`control.rs:176`）
   base 取自**客户端提供的** `cwd`（默认 `"."`）：`cwd:"/"` + `path:"etc/passwd"` 直接穿透。防护只防 `..` 逃逸"自己选的 base"，不构成真正的 workspace 边界。web 模式下应统一对齐 `active_cwd`（如 session/new 所做）。

4. **旧连接 teardown 会取消新连接的在途 prompt**（`peri-tui/src/acp_server/mod.rs:456`）
   `run_acp_server` 在 `recv()==None` 时无条件 `cancel_all_inflight()`，而 session/prompt 已进程级共享。workspace 切换流程（A 断线 → 归还配置 → B 重连立即 prompt → A 的 teardown 稍后执行）存在真实竞态窗口：A 的清理取消 B 的 prompt。建议按连接归属取消，或接管时抑制旧连接 teardown 清理。

5. **takeover 轮询对 config 槽位等待无超时 → 并发接管连接永久空转**（`web/mod.rs:329-348`）
   循环对 `active_conn` 有 `TAKEOVER_GRACE` 宽限，但 `state.acp_config.take()` 为空时无限 `sleep(20ms)` 轮询。两个接管连接竞争时，败者永久空转（槽位只在新连接关闭归还时才补位）。建议给整体等待加 deadline，超时回退为 `session/busy` + 关闭。

6. **`workspace/open` 重建整个运行时，旧 sessions 变 stale / 孤儿**（`web/mod.rs:259-271`）
   `switch()` 调 `build_web_acp_config` → 新 `SessionManager`/`CronScheduler`/MCP pool/Langfuse session，但 `SessionRegistry.sessions` 进程级共享。后果：旧会话继续用旧 `cwd`（prompt 执行读 `state.cwd`），与 `session/new` 强制的新 `active_cwd` 不一致；`session/close/delete` 无法级联取消旧 manager 里的子代理；cron/MCP 每次切换静默重建。

7. **AskUser 模态框状态断线/接管时不清理**（`index.html:383-400, 513-583`）
   `onclose` 只 reject 在途 RPC，不清空 `askQueue`、不重置 `askActive`、不 resolve 当前模态框 promise。断线时 `askActive` 卡 true → `pumpAskQueue` 永久 early-return；重连后 stale 模态框仍弹出，用户回复发往已失效的 request id。建议 onclose 统一 resolve 全部队列并复位。

8. **web 模式 `session/new` 强制 `active_cwd`，前端工作区选择被静默忽略**（`acp_server/requests.rs:135-141`、`index.html:1769-1773`）
   前端 `#workspace-select` 只改过滤不改 cwd，新会话创建在服务器活跃目录，且不出现在按工作区过滤的列表里，无任何提示。建议选中非当前工作区时触发 `workspace/open` 或传 cwd 给服务器校验。

9. **`effective_context_1m` 优先级使 legacy 用户关不掉 1M**（`peri-acp/src/provider/config.rs:192-196`）
   `Some(p) if p.context_1m => true, _ => self.context_1m.unwrap_or(false)`：顶层 `context_1m: true` 时，profile 显式 `false` 永远被覆盖。而 `ProfileConfig.context_1m` 是普通 `bool`，无法区分"未设置"与"显式 false"。TUI 面板写的是 `profile.context_1m=false`（`panels/model.rs:592-599`），开关无效；且 toggle on 一个 alias 会连带把全局 legacy 设为 true，污染其他 alias。建议改为 `Option<bool>`。

10. **`!cmd` 在 loading 期间被拦截时产生 ghost user bubble**（`kit/input_area.rs:941-953`）
    先 `send_local_user_bubble(&full)` 再检查 `is_loading`：用户看到永久气泡但命令从未执行、无结果气泡。与 `AgentText` 路径（缓冲到 `INPUT_BUFFER` 等 TurnDone 重发）不一致。建议通过 loading 门后再发气泡，或同样缓冲。

11. **`last_submitted_text` 记录 shell bubble → 零输出回滚误删已完成 shell 结果**（`kit/acp_events/turn.rs:167-176, 58-81`）
    `handle_local_user_bubble` 记录**所有** LocalUserBubble（含 `!cmd`）。流程：`!echo hi`（bubble+结果，`last_submitted_text="!echo hi"`）→ keepgoing（空 prompt，不产生 bubble）→ 取消 → 回滚删除 `!echo hi` 气泡并把命令塞回输入框，shell 结果孤儿化。建议只记录真实 agent prompt，或回滚前校验 committed 尾部。

12. **`list_files` 1000 条静默截断且截断发生在排序前**（`middlewares/tools/filesystem/list_files.rs:58-60,102`）
    无 `truncated`/`total` 信号（glob/folder 兄弟工具都有）；截断按 readdir 顺序、非确定性。WebUI fuzzy 搜索数据用 `max_depth:8` 拉全仓（本仓约 1600+ 文件），会静默丢几百个且各机器不一致。建议返回 `{entries, total, truncated}` 或确定性截断。

13. **`list_files` 的 `filter_entry` 对 depth-0 root 应用 `should_skip_dir`**（`list_files.rs:49-56`）
    工作区目录本身名为 `target`/`build`/`dist`/`.cache` 等时整棵遍历返回空树（无报错）。`folder.rs:130` 用 `e.depth() > 0` 正确防护，这里缺失（glob.rs 有同样潜在 bug）。

14. **`release.sh` 版本 bump 提交 stale `Cargo.lock`**（`scripts/release.sh:127-160`）
    bump `[workspace.package] version` 后只跑 `cargo verify-project`，不更新 lock；root crates 在 lock 中 pin `version = "0.2.0"`，发布 commit/tag 携带错配 lock，checkout 后首次 build 即脏工作区。建议 `cargo check` 后 `git add Cargo.lock`。

15. **tracing 控制台依赖初始化调用顺序**（`telemetry/subscriber.rs:50-61`）
   `init_tracing` 与 `init_tracing_console` 共享单一 `OnceLock`，"先到先得"；任何 embedder/测试先调 `init_tracing` 则 web 整个 trace 面板被静默禁用，且只打 `debug!` 到日志文件。建议合并入口或至少 skip 时 `warn!`。

16. **`prompt_locks` 条目永不清理 → 内存泄漏**（`acp_server/requests.rs:207-213`）
   `entry(sid).or_insert_with(...)` 每会话永久占一个 `Arc<Mutex<()>>`；`session/close/delete` 删 SessionState 不删 lock。registry 本身也无淘汰机制。

17. **serde 契约：`AiReasoning` / `TextChunk` / `ThinkingChunk` 新增必填 `message_id`**（`events.rs:190`、`events_v2.rs:70-83`）
   struct-variant 新增字段反序列化旧记录会直接失败；模块注释宣称"wire format 零变化"已不准确。建议 `#[serde(default)]` + 补 serde round-trip 测试（事件无磁盘持久化，运行时风险低，外部消费者风险高）。

18. **`read_file` 响应丢弃 `line_start`/`line_end`**（`dispatch/read_file.rs:19-25`）
   底层 `FileContent` 携带、Web 客户端读 `res.line_start`（index.html:1441），范围请求时行号错乱（当前客户端不传 range，属 latent）。

**🟡 MINOR / NIT（摘要）**

- `transport/types.rs:122`：WS 解码拒绝 stdio 接受的非字符串 id（`null` → 报错 vs `RequestId::Number(0)`），双端行为分歧。
- stdio `workspace/open` 把错误对象**放进成功 result**（`control.rs:230-233`），server 端返回真 JSON-RPC error，同一方法两种线形。
- stdio `session/list` 硬编码 `include_hidden=false` 且吞错误返回空列表；隐藏会话功能实际仅 server 端可用。
- `workspace/open` 每次重建 MCP client pool（重复初始化任务）、CronScheduler、插件重载，仅 cwd 相关状态需要重建。
- `peri/shell` 无并发上限、无超时取消注册：N 个并发 `bash -c`，断线后仍跑满 60s。
- `send_request` 30s 超时路径不调 `router.cancel()` → pending map 单调增长。
- `!cmd` 输出 `wait_with_output` 先全量缓冲再截断（50k cap），`!yes` 可 OOM；stdout/stderr 拼接破坏交错；信号杀死无失败提示；串行阻塞后续提交（最多 60s）。
- `!ls /tmp` 触发斜杠补全弹窗需先 Esc 才能 Enter；`!` 行首被静默保留，聊天文本以 `!` 开头再无法发给 agent。
- `preformatted` 被排除出 `content_hash`，靠 `!|` 前缀 hack 补偿（`tui_render_unit.rs:210-214`、`turn.rs:215`），为未来 false cache-hit 埋雷。
- `render.rs:198` shell 输出不消毒控制字符（ANSI CSI 可注入终端）。
- `handle_ws_acp` 无优雅关闭；`--client` 不自动开浏览器。
- `index.html:416-423` 同步 throw 不被 catch，服务器空等 30s；`data-multi` selector 未转义；select 默认值 `||`/`&&` 优先级歧义。

### B. 重复代码

| 重复点 | 副本位置 | 说明 |
|--------|---------|------|
| 8 个新 ACP 方法的**传输胶水**（参数解析/错误映射/响应构造）在 stdio 与 server 各实现一遍，约 300 行，且已出现 3 处漂移 | stdio：`acp_stdio/session/control.rs:14-322`；server：`acp_server/requests.rs:114-496, 1114-1143` | 漂移：list_dirs 默认 cwd（server=active_cwd vs stdio="."）；session/list hidden（param vs 硬编码 false）；workspace/open 错误形状。dispatch 纯函数共享良好，缺的是一层"params → dispatch-args → error-code"的共享解码器 |
| 三个 `walkdir + should_skip_dir` 遍历器语义分歧 | `tools/filesystem/glob.rs:50-60`、`folder.rs:125-135`、`list_files.rs:44-56` | follow_links、root 深度防护、截断上报、错误日志各不相同；root 防护缺失正是 B12（A13）的根源 |
| "resolve path inside workspace" 三份实现 | `dispatch/list_files.rs:11-24`、`dispatch/list_dirs.rs:16-25`、`at_mention/file_reader.rs:62-96` | 三套不同的包含防护语义 |
| `list_threads` vs `list_threads_including_hidden` 复制粘贴 | `thread/sqlite_store.rs:424-489`、`thread/filesystem.rs:172-201` | 仅差一个 `WHERE hidden=0` 子句 / `retain` 行 |
| `TestWorkspaceSwitcher` ≈ `WebWorkspaceSwitcher`；多处重复 30 行 config 装配 | `web/mod.rs:728-766, 912-971, 574-625` | 测试内复制粘贴 |
| index.html 6+ 个 `esc()` 模板行构建器、`session/list_files` rpc 调用 ×4、chunk 连续性判断 ×2、replay 捕获 ×2 | index.html 各处 | 单文件 SPA 的典型膨胀 |

### C. 不合理的设计

1. **workspace 边界三种信任模型并存**：`session/new` 用服务器 `active_cwd`、`list_files/read_file` 用客户端 `cwd`、`list_dirs` 无防护。要么统一对齐 `active_cwd` 做成真边界，要么删掉误导性的"escapes workspace"守卫。
2. **workspace 切换 = 整机重启运行时**（新 manager/cron/MCP/langfuse），而 session 状态进程级共享——两套生命周期模型冲突，是 A5/A6 的根因。应只重建 cwd 相关部件。
3. **`active_cwd` 启动值未 canonicalize**（`web/mod.rs:402` 用 `env::current_dir()`），而 list_dirs/open 返回 canonical 路径——symlink cwd（如 macOS `/Users`）下精确字符串过滤失配。
4. **隐藏会话语义不传播**：set_hidden 后无 `session/update` 通知，TUI 不渲染 hidden 标志也无 unhide 入口；被 Web 隐藏的会话对所有客户端不可见。
5. **`!cmd` 设计决策**（不进 session 历史、无确认门槛、`!` 行首保留）属明确取舍，但建议至少：`!` + 空格约定、blocked 时专门提示文案。
6. **serde 契约变更无 `#[serde(default)]`**（见 A17）。
7. **`Default for RequestId`/`RequestRouter` 的 `Default` impl 是死代码**（`transport/router.rs`），无人使用。
8. **2139 行单文件 SPA 无 CSP / 无 `nosniff`**：Phase 1 可接受，但后续应拆分模块并至少加 `X-Content-Type-Options`。

### D. 不必要的改动

- 整体 churn 控制良好；仅少量边际项：
  - `transport/router.rs` 的 `Default` impl（死代码）。
  - `console=false` 时仍无条件挂 `fmt::layer` 写 `io::sink()`（`subscriber.rs:96-102`）——所有既有消费者每事件多格式化一次。
  - `executor_helpers.rs:325-331` 仅改一条注释/日志措辞（与 backpressure 相关的合理澄清，但属触碰面最小化反例）。
  - **`skills/scratch_webui_verify_test.rs`：遗留脚手架测试**——`#[ignore]`、硬断言开发者机器的 `using-superpowers` 插件路径、`eprintln!` 诊断，任何无该插件的机器都会失败且静默腐烂，**建议合入前移除或改成 hermetic 测试**。

## 五、结论与优先处理建议

代码质量整体良好：dispatch 纯函数 + 测试覆盖（list_dirs/list_files/list_workspaces/read_file 均有单元测试 + web 集成测试）、`!cmd` shell 逻辑干净、前端 XSS 卫生纪律性强（全部经 `esc()`，无 eval/innerHTML 未转义）。建议按以下顺序处理：

1. **合入前必须处理**：🔴 C1（0.0.0.0 + 无认证 + peri/shell）；scratch_webui_verify_test 移除。
2. **功能稳定前应处理**：A2/A3（路径包含防护统一）、A5（takeover 空转）、A7（模态框状态清理）、A8（session/new 与前端工作区选择）、A12/A13（list_files 截断与 root 防护）。
3. **尽快修复**：A4（teardown 取消新连接 prompt）、A9（context_1m 优先级）、A10/A11（!cmd 气泡）、A14（release.sh stale lock）。
4. **技术债**：双端传输胶水共享化（B1 已出现 3 处漂移）、三个 walkdir 遍历器统一、`Option<bool>` 化 profile context_1m、`#[serde(default)]`。

---

注：本报告合并 6 个并行子系统审查结果，并对 Critical/Major 项逐一回读源码验证（C1、A2、A3、A8、A9、A5 已确认与代码一致）。审查过程未修改任何文件。
