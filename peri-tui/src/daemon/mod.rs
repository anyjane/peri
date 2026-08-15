//! Peri Daemon — 多会话 Web 服务端（`peri-daemon --port 8000`）。
//!
//! 与独立 `peri web --client`（每实例一个端口）不同，daemon 用**单个**监听端口
//! 承载 ①管理页（`/`，创建会话 / 历史记录）与 ②每会话子 URL（`/sessions/{id}`）：
//!
//! ```text
//! GET /                  → daemon 管理页（新建会话 / 历史记录）
//! GET /api/sessions      → 活跃会话列表
//! POST /api/sessions     → 在指定目录启动（或复用）会话，返回 /sessions/{id}
//! DELETE /api/sessions/:id → 删除活跃会话（同步清理历史记录）
//! GET /api/history       → 历史记录列表（最多 MAX_HISTORY 条）
//! GET /api/list_dirs     → 管理页目录浏览（复用 peri-acp dispatch::list_dirs）
//! GET /sessions/{id}     → 该目录下的 web SPA（与独立 web 模式同一前端）
//! GET /sessions/{id}/ws/acp → ACP JSON-RPC over WebSocket
//! GET /sessions/{id}/ws/pty → PTY WebSocket
//! ```
//!
//! 每个会话持有独立的 [`crate::web::WebServerState`]（含 AcpServerConfig、
//! SessionRegistry、PTY 状态），复用 [`crate::web::build_workspace_server`]
//! 装配——「不为每个会话绑定独立端口，但每个目录一套完整运行时」。
//!
//! 历史记录：`~/.peri/daemon/history.json`，最多 `MAX_HISTORY`(20) 条，按 cwd
//! 去重（同目录再次创建 = 更新原记录并置顶）。双击历史记录 → 前端
//! `POST /api/sessions` 在同目录启动（复用活跃会话或新建）peri agent 会话。
//! 会话名可自定义，未设置时默认取目录名。

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use axum::{
    Router,
    extract::{Query, State},
    extract::ws::WebSocketUpgrade,
    extract::Path as AxumPath,
    http::StatusCode,
    response::{Html, IntoResponse, Response},
    routing::{delete, get},
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::{info, warn};

use crate::web::{WebServerState, build_workspace_server, handle_ws_acp_impl};

/// 历史记录保留上限。
pub const MAX_HISTORY: usize = 20;

// ─── 历史记录 ───────────────────────────────────────────────────────────────

/// 历史记录（`~/.peri/daemon/history.json`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryRecord {
    pub id: String,
    pub name: String,
    pub cwd: String,
    pub created_at: String,
    pub last_used_at: String,
}

/// 活跃会话（进程内存；daemon 重启后为空，历史记录从磁盘恢复）。
#[derive(Clone)]
struct LiveSession {
    id: String,
    name: String,
    cwd: String,
    created_at: String,
    last_used_at: String,
    server: WebServerState,
}

/// Daemon 共享状态。
pub struct DaemonState {
    sessions: tokio::sync::RwLock<HashMap<String, LiveSession>>,
    history: tokio::sync::RwLock<Vec<HistoryRecord>>,
    history_file: PathBuf,
}

/// 历史文件目录：`~/.peri/daemon`（与 `config_path()` 同级派生，同 queue_dir 约定）。
fn default_data_dir() -> PathBuf {
    let settings = crate::config::config_path();
    settings
        .parent()
        .map(|p| p.join("daemon"))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 历史记录读盘：缺失 → 空；损坏 → 空并告警（与 queue.rs 兜底约定一致）。
fn load_history(path: &Path) -> Vec<HistoryRecord> {
    match std::fs::read_to_string(path) {
        Ok(s) => serde_json::from_str::<Vec<HistoryRecord>>(&s).unwrap_or_else(|e| {
            warn!(error = %e, path = %path.display(), "daemon: 历史记录损坏，重置为空");
            Vec::new()
        }),
        Err(_) => Vec::new(),
    }
}

/// 历史记录写盘：tmp + rename 原子替换（与 queue.rs 同约定）。
fn save_history(path: &Path, records: &[HistoryRecord]) -> std::io::Result<()> {
    let json = serde_json::to_string_pretty(records)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, path)
}

impl DaemonState {
    pub async fn new(data_dir: Option<PathBuf>) -> anyhow::Result<Arc<Self>> {
        let dir = data_dir.unwrap_or_else(default_data_dir);
        std::fs::create_dir_all(&dir)?;
        let history_file = dir.join("history.json");
        let history = load_history(&history_file);
        let state = Arc::new(Self {
            sessions: tokio::sync::RwLock::new(HashMap::new()),
            history: tokio::sync::RwLock::new(history),
            history_file,
        });
        Ok(state)
    }

    /// 取活跃会话克隆（不存在返回 None）。
    async fn get_session(&self, id: &str) -> Option<LiveSession> {
        self.sessions.read().await.get(id).cloned()
    }

    /// 按 cwd 查活跃会话（同目录复用，不重复装配运行时）。
    async fn find_session_by_cwd(&self, cwd: &str) -> Option<LiveSession> {
        self.sessions
            .read()
            .await
            .values()
            .find(|s| s.cwd == cwd)
            .cloned()
    }

    /// 活跃会话列表快照（管理页展示，不含 server 运行时）。
    async fn session_list(&self) -> Vec<serde_json::Value> {
        let sessions = self.sessions.read().await;
        sessions
            .values()
            .map(|s| {
                json!({
                    "id": s.id,
                    "name": s.name,
                    "cwd": s.cwd,
                    "url": format!("/sessions/{}", s.id),
                    "createdAt": s.created_at,
                    "lastUsedAt": s.last_used_at,
                })
            })
            .collect()
    }

    /// 移除活跃会话（释放其 ACP config / MCP 池等资源）。返回是否命中。
    async fn remove_session(&self, id: &str) -> bool {
        self.sessions.write().await.remove(id).is_some()
    }

    /// 历史记录 upsert（按 cwd 去重置顶，截断到 MAX_HISTORY，写盘）。
    async fn upsert_history(&self, record: HistoryRecord) {
        let mut history = self.history.write().await;
        history.retain(|r| r.cwd != record.cwd);
        history.insert(0, record);
        history.truncate(MAX_HISTORY);
        let snapshot = history.clone();
        drop(history);
        if let Err(e) = save_history(&self.history_file, &snapshot) {
            warn!(error = %e, "daemon: 历史记录写盘失败");
        }
    }

    /// 复用活跃会话时刷新其历史记录（置顶 + 更新时间/名称）。
    async fn touch_history(&self, id: &str, name: &str, cwd: &str, now: &str) {
        let mut history = self.history.write().await;
        if let Some(r) = history.iter_mut().find(|r| r.cwd == cwd) {
            r.id = id.to_string();
            r.name = name.to_string();
            r.last_used_at = now.to_string();
        } else {
            history.insert(
                0,
                HistoryRecord {
                    id: id.to_string(),
                    name: name.to_string(),
                    cwd: cwd.to_string(),
                    created_at: now.to_string(),
                    last_used_at: now.to_string(),
                },
            );
            history.truncate(MAX_HISTORY);
        }
        let snapshot = history.clone();
        drop(history);
        if let Err(e) = save_history(&self.history_file, &snapshot) {
            warn!(error = %e, "daemon: 历史记录写盘失败");
        }
    }

    /// 历史记录列表快照。
    async fn history_list(&self) -> Vec<HistoryRecord> {
        self.history.read().await.clone()
    }

    /// 从历史中移除记录（删除会话时同步清理）。返回是否变更。
    async fn remove_history(&self, id: &str) -> bool {
        let mut history = self.history.write().await;
        let before = history.len();
        history.retain(|r| r.id != id);
        let changed = history.len() != before;
        let snapshot = history.clone();
        drop(history);
        if changed
            && let Err(e) = save_history(&self.history_file, &snapshot)
        {
            warn!(error = %e, "daemon: 历史记录写盘失败");
        }
        changed
    }
}

// ─── HTTP handlers ──────────────────────────────────────────────────────────

/// 创建/复用会话请求体。
#[derive(Deserialize)]
struct CreateSessionRequest {
    cwd: String,
    name: Option<String>,
}

fn err_response(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

/// 默认会话名 = 目录名；根目录等无 file_name 的场景回退到完整路径。
fn dir_basename(cwd: &str) -> String {
    Path::new(cwd)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| cwd.to_string())
}

/// GET / —— daemon 管理页。
async fn daemon_index() -> Html<&'static str> {
    Html(include_str!("../../web-static/daemon.html"))
}

/// GET /api/sessions —— 活跃会话列表。
async fn list_sessions(State(state): State<Arc<DaemonState>>) -> Json<serde_json::Value> {
    Json(json!({ "sessions": state.session_list().await }))
}

/// POST /api/sessions —— 在指定目录启动（或复用）会话。
async fn create_session(
    State(state): State<Arc<DaemonState>>,
    Json(req): Json<CreateSessionRequest>,
) -> Response {
    let cwd = req.cwd.trim().to_string();
    if cwd.is_empty() {
        return err_response(StatusCode::BAD_REQUEST, "cwd 不能为空");
    }
    let canonical = match std::fs::canonicalize(&cwd) {
        Ok(p) => p,
        Err(_) => {
            return err_response(StatusCode::BAD_REQUEST, format!("目录不存在: {cwd}"));
        }
    };
    if !canonical.is_dir() {
        return err_response(StatusCode::BAD_REQUEST, format!("不是目录: {cwd}"));
    }
    let cwd = canonical.to_string_lossy().to_string();
    let name = req
        .name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| dir_basename(&cwd));

    // 同目录已有活跃会话 → 复用（不重建运行时），仅刷新历史记录
    if let Some(live) = state.find_session_by_cwd(&cwd).await {
        let now = chrono::Utc::now().to_rfc3339();
        state.touch_history(&live.id, &live.name, &live.cwd, &now).await;
        info!(session_id = %live.id, cwd = %cwd, "daemon: 复用活跃会话");
        return Json(json!({
            "id": live.id,
            "name": live.name,
            "cwd": live.cwd,
            "url": format!("/sessions/{}", live.id),
        }))
        .into_response();
    }

    // 新建：装配完整运行时（provider/MCP/插件/LSP，较重，阻塞本请求）。
    // 复用独立 web 模式的 `build_workspace_server`，保证会话能力与 `web --client` 一致。
    let server = match build_workspace_server(cwd.clone()).await {
        Ok(s) => s,
        Err(e) => {
            return err_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("会话初始化失败: {e:#}"),
            );
        }
    };
    let id = uuid::Uuid::new_v4().to_string();
    let now = chrono::Utc::now().to_rfc3339();
    let live = LiveSession {
        id: id.clone(),
        name: name.clone(),
        cwd: cwd.clone(),
        created_at: now.clone(),
        last_used_at: now.clone(),
        server,
    };
    state.sessions.write().await.insert(id.clone(), live);
    state
        .upsert_history(HistoryRecord {
            id: id.clone(),
            name: name.clone(),
            cwd: cwd.clone(),
            created_at: now.clone(),
            last_used_at: now,
        })
        .await;
    info!(session_id = %id, cwd = %cwd, name = %name, "daemon: 创建会话");
    Json(json!({
        "id": id,
        "name": name,
        "cwd": cwd,
        "url": format!("/sessions/{id}"),
    }))
    .into_response()
}

/// DELETE /api/sessions/:id —— 删除活跃会话并清理历史记录。
async fn delete_session(
    State(state): State<Arc<DaemonState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let removed = state.remove_session(&id).await;
    state.remove_history(&id).await;
    if removed {
        info!(session_id = %id, "daemon: 删除会话");
        Json(json!({ "ok": true })).into_response()
    } else {
        err_response(StatusCode::NOT_FOUND, format!("会话不存在: {id}"))
    }
}

/// GET /api/history —— 历史记录列表（最多 MAX_HISTORY 条）。
async fn list_history(State(state): State<Arc<DaemonState>>) -> Json<serde_json::Value> {
    Json(json!({ "records": state.history_list().await }))
}

/// GET /api/list_dirs —— 管理页目录浏览（复用 peri-acp dispatch::list_dirs 的全盘导航）。
async fn list_dirs_api(
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let path = q.get("path").map(|s| s.as_str());
    match peri_acp::dispatch::list_dirs("/", path) {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_response(StatusCode::BAD_REQUEST, e),
    }
}

/// GET /sessions/:id —— 该会话目录下的 web SPA（与独立 web 模式同一前端）。
async fn session_index(
    State(state): State<Arc<DaemonState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let meta = state.get_session(&id).await.map(|s| (s.name.clone(), s.cwd));
    if let Some((name, cwd)) = meta {
        // 注入 daemon 会话名（默认 = 目录名）与固定工作目录供浏览器使用
        crate::web::index_with_session_meta(Some(name), Some(cwd))
            .await
            .into_response()
    } else {
        err_response(StatusCode::NOT_FOUND, format!("会话不存在: {id}"))
    }
}

/// GET /sessions/:id/ws/acp —— 该会话的 ACP JSON-RPC over WebSocket。
async fn session_ws_acp(
    State(state): State<Arc<DaemonState>>,
    AxumPath(id): AxumPath<String>,
    uri: axum::http::Uri,
    ws: WebSocketUpgrade,
) -> Response {
    let Some(live) = state.get_session(&id).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    handle_ws_acp_impl(live.server, uri, ws).await
}

/// GET /sessions/:id/ws/pty —— 该会话的 PTY WebSocket。
async fn session_ws_pty(
    State(state): State<Arc<DaemonState>>,
    AxumPath(id): AxumPath<String>,
    ws: WebSocketUpgrade,
    Query(q): Query<peri_web_pty::ws_handler::WsQuery>,
) -> Response {
    let Some(live) = state.get_session(&id).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    peri_web_pty::ws_handler::ws_handler_with_state(live.server.pty.clone(), ws, q).into_response()
}

// ─── Router / entry ─────────────────────────────────────────────────────────

/// 构建 daemon 路由（管理页 + 每会话子 URL）。
pub fn build_router(state: Arc<DaemonState>) -> Router {
    Router::new()
        .route("/", get(daemon_index))
        .route("/api/sessions", get(list_sessions).post(create_session))
        .route("/api/sessions/:id", delete(delete_session))
        .route("/api/history", get(list_history))
        .route("/api/list_dirs", get(list_dirs_api))
        .route("/sessions/:id", get(session_index))
        .route("/sessions/:id/ws/acp", get(session_ws_acp))
        .route("/sessions/:id/ws/pty", get(session_ws_pty))
        // vendored xterm 静态资源（SPA 用绝对路径 /xterm/* 引用，web client 与 daemon 一致）
        .route("/xterm/xterm.js", get(crate::web::xterm_js))
        .route("/xterm/xterm.css", get(crate::web::xterm_css))
        .route("/xterm/addon-fit.js", get(crate::web::xterm_addon_fit))
        .with_state(state)
}

/// 启动 daemon 服务（`peri-daemon --port 8000`）。
pub async fn run_daemon(
    host: &str,
    port: u16,
    data_dir: Option<PathBuf>,
) -> anyhow::Result<()> {
    let state = DaemonState::new(data_dir).await?;
    let app = build_router(state);

    let addr = format!("{host}:{port}");
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|e| anyhow::anyhow!("failed to bind {addr}: {e}"))?;
    let actual_port = listener.local_addr()?.port();
    let url = format!("http://localhost:{actual_port}");
    tracing::info!(url, "Peri Daemon listening");
    println!("Peri Daemon listening: {url}  （管理页 + 会话子 URL /sessions/{{id}}）");
    // 服务端语义：不自动打开浏览器（daemon 长驻后台，浏览器由用户按需访问）。

    // 优雅关闭：Ctrl-C 时先停止接受连接，让已建立的 WS 连接走 run_acp_server 收尾
    // （取消在途 prompt），而非硬杀丢清理。
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

#[cfg(test)]
#[path = "mod_test.rs"]
mod tests;
