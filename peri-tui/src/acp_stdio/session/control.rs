//! 会话控制：list / cancel / close / delete / rename。

use agent_client_protocol::{
    Client, ConnectionTo, Error, Handled, JsonRpcNotification, Responder, UntypedMessage,
    schema::v1::{
        ListSessionsRequest, ListSessionsResponse, SessionId, SessionInfoUpdate,
        SessionNotification, SessionUpdate,
    },
};

use crate::acp_server::{QueueItem, SessionQueue, snapshot_json};
use super::super::context::StdioContext;

/// session/list 核心逻辑
pub(crate) async fn handle_list(
    ctx: &StdioContext,
    req: ListSessionsRequest,
) -> Result<ListSessionsResponse, Error> {
    let cwd_filter = req.cwd.as_ref().map(|p| p.to_string_lossy().to_string());
    // 注意：stdio 端当前硬编码 include_hidden=false（与 server 端读
    // includeHidden 不同）。隐藏会话过滤是 WebUI（server 传输）专属能力，
    // IDE/stdio 客户端不可见——属已知特性边界（review C4）。
    let entries = peri_acp::dispatch::list_sessions_as_info(
        ctx.thread_store.as_ref(),
        cwd_filter.as_deref(),
        false,
    )
    .await
    .map_err(|e| {
        tracing::warn!(error = %e, "session/list: failed to list threads");
        Error::internal_error().data(format!("Failed to list sessions: {e}"))
    })?;
    Ok(ListSessionsResponse::new(entries))
}

/// session/cancel 核心逻辑
pub(crate) fn handle_cancel(ctx: &StdioContext, session_id: &str) {
    let sessions = ctx.sessions.read();
    if let Some(s) = sessions.get(session_id)
        && let Some(ref token) = s.cancel_token
    {
        token.cancel();
        tracing::info!(session_id = %session_id, "Cancel requested");
    }
}

/// session/close 核心逻辑
pub(crate) async fn handle_close(ctx: &StdioContext, session_id: &str) {
    {
        let mut sessions = ctx.sessions.write();
        if let Some(s) = sessions.remove(session_id) {
            if let Some(ref token) = s.cancel_token {
                token.cancel();
            }
            tracing::info!(session_id = %session_id, "Session closed");
        }
    }
    // 同步从 SessionManager 移除 AcpSession 记录（取消所有 cascade 子 agent）
    let _ = ctx.session_manager.close_session(session_id).await;
}

/// session/delete 核心逻辑：close（cancel + cascade）+ 持久化删除。
///
/// 经 `UntypedMessage` 注册，仅处理 `session/delete`，其余方法透传。
pub(crate) async fn handle_delete(
    ctx: &StdioContext,
    req: UntypedMessage,
    responder: Responder<serde_json::Value>,
) -> Result<Handled<(UntypedMessage, Responder<serde_json::Value>)>, Error> {
    if req.method() != "session/delete" {
        return Ok(Handled::No {
            message: (req, responder),
            retry: false,
        });
    }

    let session_id = req
        .params()
        .get("sessionId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if session_id.is_empty() {
        return Err(Error::invalid_request().data("missing sessionId"));
    }

    // 活跃会话：cancel + cascade 关闭（复用 close 语义）
    handle_close(ctx, &session_id).await;

    ctx.thread_store
        .delete_thread(&session_id)
        .await
        .map_err(|e| Error::internal_error().data(format!("Failed to delete session: {e}")))?;
    tracing::info!(session_id = %session_id, "Session deleted from store");

    // 同步删除会话队列（内存 + 磁盘），与 web 端 session/delete 清理一致。
    ctx.queues.delete(&session_id).await;

    let _ = responder.respond(serde_json::json!({ "deleted": true, "sessionId": session_id }));
    Ok(Handled::Yes)
}

/// session/set_hidden 核心逻辑：隐藏/显示会话（持久化 hidden 标记）。
///
/// 经 `UntypedMessage` 注册，仅处理 `session/set_hidden`，其余方法透传。
pub(crate) async fn handle_set_hidden(
    ctx: &StdioContext,
    req: UntypedMessage,
    responder: Responder<serde_json::Value>,
) -> Result<Handled<(UntypedMessage, Responder<serde_json::Value>)>, Error> {
    if req.method() != "session/set_hidden" {
        return Ok(Handled::No {
            message: (req, responder),
            retry: false,
        });
    }

    let session_id = req
        .params()
        .get("sessionId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let hidden = req.params().get("hidden").and_then(|v| v.as_bool());
    if session_id.is_empty() {
        return Err(Error::invalid_request().data("missing sessionId"));
    }
    let hidden = hidden.ok_or_else(|| Error::invalid_request().data("missing hidden (bool)"))?;

    let thread_id = peri_agent::thread::ThreadId::from(session_id.clone());
    ctx.thread_store
        .set_thread_hidden(&thread_id, hidden)
        .await
        .map_err(|e| Error::internal_error().data(format!("Failed to set hidden: {e}")))?;
    tracing::info!(session_id = %session_id, hidden = %hidden, "session/set_hidden");

    let _ = responder.respond(serde_json::json!({
        "sessionId": session_id,
        "hidden": hidden,
        "ok": true,
    }));
    Ok(Handled::Yes)
}

/// session/list_workspaces 核心逻辑：从 ThreadStore 按 cwd 去重统计。
///
/// 经 `UntypedMessage` 注册，仅处理 `session/list_workspaces`，其余方法透传。
pub(crate) async fn handle_list_workspaces(
    ctx: &StdioContext,
    req: UntypedMessage,
    responder: Responder<serde_json::Value>,
) -> Result<Handled<(UntypedMessage, Responder<serde_json::Value>)>, Error> {
    if req.method() != "session/list_workspaces" {
        return Ok(Handled::No {
            message: (req, responder),
            retry: false,
        });
    }

    let resp = peri_acp::dispatch::list_workspaces(ctx.thread_store.as_ref())
        .await
        .map_err(|e| Error::internal_error().data(e))?;
    let _ = responder.respond(resp);
    Ok(Handled::Yes)
}

/// session/list_files 核心逻辑：结构化目录树列举。
///
/// 经 `UntypedMessage` 注册，仅处理 `session/list_files`，其余方法透传。
pub(crate) async fn handle_list_files(
    _ctx: &StdioContext,
    req: UntypedMessage,
    responder: Responder<serde_json::Value>,
) -> Result<Handled<(UntypedMessage, Responder<serde_json::Value>)>, Error> {
    if req.method() != "session/list_files" {
        return Ok(Handled::No {
            message: (req, responder),
            retry: false,
        });
    }

    let params = req.params();
    let cwd = peri_acp::dispatch::param_str(params, "cwd", ".");
    let path = params.get("path").and_then(|v| v.as_str());
    let max_depth = peri_acp::dispatch::param_u64(params, "max_depth").map(|d| d as usize);
    let name_filter = params.get("name_filter").and_then(|v| v.as_str());

    let resp = peri_acp::dispatch::list_files(cwd, path, max_depth, name_filter)
        .map_err(|e| Error::internal_error().data(e))?;
    let _ = responder.respond(resp);
    Ok(Handled::Yes)
}

/// workspace/list_dirs 核心逻辑：列出目录的直接子目录（目录导航用）。
///
/// 经 `UntypedMessage` 注册，仅处理 `workspace/list_dirs`，其余方法透传。
pub(crate) async fn handle_list_dirs(
    _ctx: &StdioContext,
    req: UntypedMessage,
    responder: Responder<serde_json::Value>,
) -> Result<Handled<(UntypedMessage, Responder<serde_json::Value>)>, Error> {
    if req.method() != "workspace/list_dirs" {
        return Ok(Handled::No {
            message: (req, responder),
            retry: false,
        });
    }

    let params = req.params();
    let cwd = params.get("cwd").and_then(|v| v.as_str()).unwrap_or(".");
    let path = params.get("path").and_then(|v| v.as_str());

    let resp = peri_acp::dispatch::list_dirs(cwd, path)
        // 与 server 端一致：参数错误用 -32602（此前误用 -32600 invalid_request）
        .map_err(|e| Error::invalid_params().data(e))?;
    let _ = responder.respond(resp);
    Ok(Handled::Yes)
}

/// workspace/open 核心逻辑：stdio 模式不支持目录切换，返回真正的 JSON-RPC 错误。
///
/// 经 `UntypedMessage` 注册，仅处理 `workspace/open`，其余方法透传。
/// 此前把 `{"error": {...}}` 塞进**成功 result**，客户端按 result.error 解析时
/// 造成双信封歧义（server 端返回真 JSON-RPC error，同一方法两种线形）。
pub(crate) async fn handle_open_workspace(
    _ctx: &StdioContext,
    req: UntypedMessage,
    _responder: Responder<serde_json::Value>,
) -> Result<Handled<(UntypedMessage, Responder<serde_json::Value>)>, Error> {
    if req.method() != "workspace/open" {
        return Ok(Handled::No {
            message: (req, _responder),
            retry: false,
        });
    }

    Err(Error::method_not_found().data("workspace/open not supported in stdio mode"))
}

/// session/read_file 核心逻辑：读取文件内容（支持行范围）。
///
/// 经 `UntypedMessage` 注册，仅处理 `session/read_file`，其余方法透传。
pub(crate) async fn handle_read_file(
    _ctx: &StdioContext,
    req: UntypedMessage,
    responder: Responder<serde_json::Value>,
) -> Result<Handled<(UntypedMessage, Responder<serde_json::Value>)>, Error> {
    if req.method() != "session/read_file" {
        return Ok(Handled::No {
            message: (req, responder),
            retry: false,
        });
    }

    let params = req.params();
    let cwd = peri_acp::dispatch::param_str(params, "cwd", ".");
    let path = params
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or_else(|| Error::invalid_request().data("missing path"))?;
    let offset = peri_acp::dispatch::param_u64(params, "offset").map(|n| n as usize);
    let limit = peri_acp::dispatch::param_u64(params, "limit").map(|n| n as usize);

    let resp = peri_acp::dispatch::read_file(cwd, path, offset, limit)
        .map_err(|e| Error::internal_error().data(e))?;
    let _ = responder.respond(resp);
    Ok(Handled::Yes)
}

/// session/rename 核心逻辑：更新标题 + 推送 `session/update` 通知。
///
/// 经 `UntypedMessage` 注册，仅处理 `session/rename`，其余方法透传。
pub(crate) async fn handle_rename(
    ctx: &StdioContext,
    req: UntypedMessage,
    responder: Responder<serde_json::Value>,
    cx: ConnectionTo<Client>,
) -> Result<Handled<(UntypedMessage, Responder<serde_json::Value>)>, Error> {
    if req.method() != "session/rename" {
        return Ok(Handled::No {
            message: (req, responder),
            retry: false,
        });
    }

    let session_id = req
        .params()
        .get("sessionId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let title = req
        .params()
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if session_id.is_empty() || title.is_empty() {
        return Err(Error::invalid_request().data("missing sessionId or title"));
    }

    ctx.thread_store
        .update_title(&session_id, &title)
        .await
        .map_err(|e| Error::internal_error().data(format!("Failed to rename session: {e}")))?;

    // 通过 session/update 通知推送新的标题给外部客户端
    let info = SessionInfoUpdate::new()
        .updated_at(chrono::Utc::now().to_rfc3339())
        .title(title.clone());
    let notif = SessionNotification::new(
        SessionId::new(&*session_id),
        SessionUpdate::SessionInfoUpdate(info),
    );
    let _ = cx.send_notification(notif);

    tracing::info!(session_id = %session_id, title = %title, "Session renamed");
    let _ = responder.respond(serde_json::json!({ "sessionId": session_id, "title": title }));
    Ok(Handled::Yes)
}

/// 自定义 `queue/update` 通知（derive 宏实现 JsonRpcNotification）。
///
/// 字段序列化名须与前端契约一致（camelCase `sessionId`）——用 `#[serde(rename)]`
/// 而非驼峰字段名，避免 `non_snake_case` 告警。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, JsonRpcNotification)]
#[notification(method = "queue/update")]
pub(super) struct QueueUpdateNotification {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    pub active: Vec<QueueItem>,
    pub suspend: Vec<QueueItem>,
    pub running: Option<String>,
}

/// 发送 queue/update 通知（stdio 侧经 ConnectionTo 广播）。
pub(super) fn send_queue_update(
    cx: &ConnectionTo<Client>,
    session_id: &str,
    q: &SessionQueue,
) {
    let notif = QueueUpdateNotification {
        session_id: session_id.to_string(),
        active: q.active.clone(),
        suspend: q.suspend.clone(),
        running: q.running.clone(),
    };
    let _ = cx.send_notification(notif);
}

/// queue/get：返回完整队列快照。
pub(crate) async fn handle_queue_get(
    ctx: &StdioContext,
    req: UntypedMessage,
    responder: Responder<serde_json::Value>,
) -> Result<Handled<(UntypedMessage, Responder<serde_json::Value>)>, Error> {
    if req.method() != "queue/get" {
        return Ok(Handled::No { message: (req, responder), retry: false });
    }
    let session_id = req.params().get("sessionId").and_then(|v| v.as_str())
        .ok_or_else(|| Error::invalid_request().data("missing sessionId"))?;
    let q = ctx.queues.get(session_id).await;
    let _ = responder.respond(snapshot_json(&q));
    Ok(Handled::Yes)
}

/// queue/add：入队到 active/suspend。
pub(crate) async fn handle_queue_add(
    ctx: &StdioContext,
    req: UntypedMessage,
    responder: Responder<serde_json::Value>,
    cx: ConnectionTo<Client>,
) -> Result<Handled<(UntypedMessage, Responder<serde_json::Value>)>, Error> {
    if req.method() != "queue/add" {
        return Ok(Handled::No { message: (req, responder), retry: false });
    }
    let p = req.params();
    let session_id = p.get("sessionId").and_then(|v| v.as_str())
        .ok_or_else(|| Error::invalid_request().data("missing sessionId"))?;
    let text = p.get("text").and_then(|v| v.as_str())
        .ok_or_else(|| Error::invalid_request().data("missing text"))?;
    let to = p.get("to").and_then(|v| v.as_str()).unwrap_or("suspend");
    if to != "active" && to != "suspend" {
        return Err(Error::invalid_request().data("invalid `to` (expected active|suspend)"));
    }
    let q = ctx.queues.update(session_id, |q| {
        let item = QueueItem::new(text);
        if to == "active" { q.active.push(item); } else { q.suspend.push(item); }
    }).await;
    send_queue_update(&cx, session_id, &q);
    let _ = responder.respond(snapshot_json(&q));
    Ok(Handled::Yes)
}

/// queue/move：跨列表移动 / 列表内重排。
pub(crate) async fn handle_queue_move(
    ctx: &StdioContext,
    req: UntypedMessage,
    responder: Responder<serde_json::Value>,
    cx: ConnectionTo<Client>,
) -> Result<Handled<(UntypedMessage, Responder<serde_json::Value>)>, Error> {
    if req.method() != "queue/move" {
        return Ok(Handled::No { message: (req, responder), retry: false });
    }
    let p = req.params();
    let session_id = p.get("sessionId").and_then(|v| v.as_str())
        .ok_or_else(|| Error::invalid_request().data("missing sessionId"))?;
    let item_id = p.get("itemId").and_then(|v| v.as_str())
        .ok_or_else(|| Error::invalid_request().data("missing itemId"))?;
    let to = p.get("to").and_then(|v| v.as_str())
        .ok_or_else(|| Error::invalid_request().data("missing to"))?;
    if to != "active" && to != "suspend" {
        return Err(Error::invalid_request().data("invalid `to` (expected active|suspend)"));
    }
    let index = p.get("index").and_then(|v| v.as_u64()).map(|i| i as usize);
    let q = ctx.queues.update(session_id, |q| {
        let mut item = None;
        for list in [&mut q.active, &mut q.suspend] {
            if let Some(pos) = list.iter().position(|i| i.id == item_id) {
                item = Some(list.remove(pos));
                break;
            }
        }
        if let Some(item) = item {
            let target = if to == "active" { &mut q.active } else { &mut q.suspend };
            let idx = index.unwrap_or(target.len()).min(target.len());
            target.insert(idx, item);
        }
    }).await;
    let exists = {
        let cur = ctx.queues.get(session_id).await;
        cur.active.iter().chain(&cur.suspend).any(|i| i.id == item_id)
    };
    if !exists {
        return Err(Error::invalid_request().data("queue item not found"));
    }
    send_queue_update(&cx, session_id, &q);
    let _ = responder.respond(snapshot_json(&q));
    Ok(Handled::Yes)
}

/// queue/remove：删除条目。
pub(crate) async fn handle_queue_remove(
    ctx: &StdioContext,
    req: UntypedMessage,
    responder: Responder<serde_json::Value>,
    cx: ConnectionTo<Client>,
) -> Result<Handled<(UntypedMessage, Responder<serde_json::Value>)>, Error> {
    if req.method() != "queue/remove" {
        return Ok(Handled::No { message: (req, responder), retry: false });
    }
    let p = req.params();
    let session_id = p.get("sessionId").and_then(|v| v.as_str())
        .ok_or_else(|| Error::invalid_request().data("missing sessionId"))?;
    let item_id = p.get("itemId").and_then(|v| v.as_str())
        .ok_or_else(|| Error::invalid_request().data("missing itemId"))?;
    let q = ctx.queues.update(session_id, |q| {
        q.active.retain(|i| i.id != item_id);
        q.suspend.retain(|i| i.id != item_id);
    }).await;
    send_queue_update(&cx, session_id, &q);
    let _ = responder.respond(snapshot_json(&q));
    Ok(Handled::Yes)
}

/// queue/clear：清空指定列表。
pub(crate) async fn handle_queue_clear(
    ctx: &StdioContext,
    req: UntypedMessage,
    responder: Responder<serde_json::Value>,
    cx: ConnectionTo<Client>,
) -> Result<Handled<(UntypedMessage, Responder<serde_json::Value>)>, Error> {
    if req.method() != "queue/clear" {
        return Ok(Handled::No { message: (req, responder), retry: false });
    }
    let p = req.params();
    let session_id = p.get("sessionId").and_then(|v| v.as_str())
        .ok_or_else(|| Error::invalid_request().data("missing sessionId"))?;
    let list = p.get("list").and_then(|v| v.as_str()).unwrap_or("suspend");
    if list != "active" && list != "suspend" {
        return Err(Error::invalid_request().data("invalid `list` (expected active|suspend)"));
    }
    let q = ctx.queues.update(session_id, |q| {
        if list == "active" { q.active.clear(); } else { q.suspend.clear(); }
    }).await;
    send_queue_update(&cx, session_id, &q);
    let _ = responder.respond(snapshot_json(&q));
    Ok(Handled::Yes)
}

/// queue/run：启动 ACTIVE 队列首条（与进程内语义统一）。
///
/// stdio 侧不支持服务端自发 prompt，因此只做"标记首条 running"并随响应返回其
/// 文本，由客户端经 `session/prompt` 提交执行；首条完成后由 prompt_exec 的
/// drain（decide_advance）自动续跑剩余条目。
pub(crate) async fn handle_queue_run(
    ctx: &StdioContext,
    req: UntypedMessage,
    responder: Responder<serde_json::Value>,
    cx: ConnectionTo<Client>,
) -> Result<Handled<(UntypedMessage, Responder<serde_json::Value>)>, Error> {
    if req.method() != "queue/run" {
        return Ok(Handled::No { message: (req, responder), retry: false });
    }
    let p = req.params();
    let session_id = p.get("sessionId").and_then(|v| v.as_str())
        .ok_or_else(|| Error::invalid_request().data("missing sessionId"))?;
    let q = ctx.queues.update(session_id, |q| {
        // 已有在途任务（prompt 正在跑）不重复标记；active 空不动
        if q.running.is_none()
            && let Some(first) = q.active.first()
        {
            q.running = Some(first.id.clone());
        }
    }).await;
    let text = q.active.iter()
        .find(|i| Some(&i.id) == q.running.as_ref())
        .map(|i| i.text.clone())
        .unwrap_or_default();
    let started = !text.is_empty();
    send_queue_update(&cx, session_id, &q);
    let _ = responder.respond(serde_json::json!({
        "started": started,
        "text": text,
        "active": q.active,
        "suspend": q.suspend,
        "running": q.running,
    }));
    Ok(Handled::Yes)
}
