use crate::config::Config;
use crate::db::{WebAttachment, WebChatDb, WebToolStep, WebTopicRecord};
use crate::formatters::format_tool_description;
use crate::harness::{AgentEvent, HarnessRegistry, RunControl, RunRequest};
use crate::media::{MediaKind, detect_media_kind, parse_media_tags};
use crate::mesh::client::{ask_peer, check_peer_health};
use crate::mesh::server::MeshService;
use crate::platform::autostart::{trigger_service_restart, trigger_service_stop};
use crate::platform::device_stats::collect_device_stats;
use crate::platform::sleep_inhibitor::SleepInhibitor;
use crate::scheduler::{SchedulerService, compute_next_run};
use crate::sessions::SessionManager;
use crate::terminal_runner::TerminalRunner;
use crate::tls::{detect_lan_ip, load_or_generate_tls_config, local_hostname};
use crate::web_auth::{PairResult, WebAuthManager};
use anyhow::{Context, Result};
use axum::Router;
use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use futures_util::{SinkExt, StreamExt};
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder as AutoServerBuilder;
use hyper_util::service::TowerToHyperService;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, broadcast, mpsc};
use tokio::time::Duration;
use tokio_rustls::TlsAcceptor;
use tracing::{debug, info, warn};

const INDEX_HTML: &str = include_str!("../web/index.html");
const MANIFEST_JSON: &str = include_str!("../web/manifest.json");
const ICON_SVG: &str = include_str!("../web/icon.svg");

struct QueuedWebTurn {
    assistant_msg_id: i64,
    prompt: String,
    attachments: Vec<WebAttachment>,
}

#[derive(Clone)]
struct LiveTurnState {
    msg_id: i64,
    thoughts: String,
    tools: Vec<WebToolStep>,
    content: String,
}

#[derive(Default)]
struct TopicRuntime {
    busy: Mutex<bool>,
    queue: Mutex<VecDeque<QueuedWebTurn>>,
    active_control: Mutex<Option<RunControl>>,
    live: Mutex<Option<LiveTurnState>>,
}

pub struct WebContext {
    pub cfg: Config,
    pub auth: Arc<WebAuthManager>,
    pub harnesses: Arc<HarnessRegistry>,
    pub sessions: Arc<SessionManager>,
    pub scheduler: Arc<SchedulerService>,
    pub mesh: Arc<MeshService>,
    pub terminal: TerminalRunner,
    pub sleep: Arc<SleepInhibitor>,
    pub web_db: WebChatDb,
    pub web_media_dir: PathBuf,
    pub web_bus: broadcast::Sender<String>,
    topic_runtimes: Mutex<HashMap<String, Arc<TopicRuntime>>>,
    pub web_cwd: Mutex<String>,
}

impl WebContext {
    pub fn new(
        cfg: Config,
        auth: Arc<WebAuthManager>,
        harnesses: Arc<HarnessRegistry>,
        sessions: Arc<SessionManager>,
        scheduler: Arc<SchedulerService>,
        mesh: Arc<MeshService>,
        sleep: Arc<SleepInhibitor>,
    ) -> Arc<Self> {
        let cwd = cfg.default_workspace.clone();
        let terminal = TerminalRunner::new(cfg.default_shell.clone(), Arc::clone(&sleep));
        let web_db_path = cfg
            .sessions_db_path
            .parent()
            .unwrap_or(&cfg.config_dir)
            .join("web_chat.db");
        let web_db = WebChatDb::open(&web_db_path)
            .unwrap_or_else(|e| panic!("Failed to open web_chat.db at {}: {e}", web_db_path.display()));
        let web_media_dir = cfg.config_dir.join("web_media");
        let _ = std::fs::create_dir_all(&web_media_dir);
        let (web_bus, _) = broadcast::channel(512);
        Arc::new(Self {
            cfg,
            auth,
            harnesses,
            sessions,
            scheduler,
            mesh,
            terminal,
            sleep,
            web_db,
            web_media_dir,
            web_bus,
            topic_runtimes: Mutex::new(HashMap::new()),
            web_cwd: Mutex::new(cwd),
        })
    }

    async fn get_topic_runtime(&self, topic_id: &str) -> Arc<TopicRuntime> {
        let mut map = self.topic_runtimes.lock().await;
        map.entry(topic_id.to_string())
            .or_insert_with(|| Arc::new(TopicRuntime::default()))
            .clone()
    }

    async fn any_web_busy(&self) -> bool {
        let runtimes: Vec<Arc<TopicRuntime>> = {
            let map = self.topic_runtimes.lock().await;
            map.values().cloned().collect()
        };
        for rt in runtimes {
            if *rt.busy.lock().await {
                return true;
            }
        }
        false
    }

    fn emit_ws(&self, payload: Value) {
        let _ = self.web_bus.send(payload.to_string());
    }

    pub fn url(&self) -> String {
        let scheme = if self.cfg.web_tls { "https" } else { "http" };
        let host = crate::tls::mdns_host()
            .or_else(detect_lan_ip)
            .unwrap_or_else(|| "127.0.0.1".to_string());
        format!("{scheme}://{host}:{}", self.cfg.web_port)
    }

    fn check_auth(&self, headers: &HeaderMap, query_token: Option<&str>) -> bool {
        if !self.cfg.web_require_pin {
            return true;
        }
        if let Some(tok) = query_token {
            if self.auth.verify_token(tok) {
                return true;
            }
        }
        if let Some(hv) = headers.get("x-uziclaw-token").and_then(|v| v.to_str().ok()) {
            if self.auth.verify_token(hv.trim()) {
                return true;
            }
        }
        if let Some(hv) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) {
            if let Some(tok) = hv.strip_prefix("Bearer ") {
                if self.auth.verify_token(tok.trim()) {
                    return true;
                }
            }
        }
        false
    }
}

pub struct WebServerHandle {
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl WebServerHandle {
    pub async fn stop(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), self.task).await;
        info!("UziClaw Web UI server stopped");
    }
}

pub async fn start_web_server(ctx: Arc<WebContext>) -> Result<WebServerHandle> {
    let tls = ctx.cfg.web_tls;
    let port = ctx.cfg.web_port;
    let addr = format!("{}:{port}", ctx.cfg.web_bind);

    let tls_cfg = if tls {
        Some(load_or_generate_tls_config()?)
    } else {
        None
    };

    let listener = TcpListener::bind(&addr)
        .await
        .with_context(|| format!("Failed to bind UziClaw Web UI on {addr}"))?;

    let scheme = if tls { "https" } else { "http" };
    let lan_ip = detect_lan_ip().unwrap_or_else(|| "127.0.0.1".to_string());
    info!(
        "UziClaw Web UI listening on {scheme}://{lan_ip}:{port} (TLS={tls}, PIN={})",
        ctx.cfg.web_require_pin
    );

    let router = create_router(ctx);
    let acceptor = tls_cfg.map(TlsAcceptor::from);
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

    let task = tokio::spawn(async move {
        run_accept_loop(listener, acceptor, router, port, shutdown_rx).await;
    });
    Ok(WebServerHandle { shutdown_tx, task })
}

fn create_router(ctx: Arc<WebContext>) -> Router {
    Router::new()
        .route("/", get(serve_index))
        .route("/manifest.json", get(serve_manifest))
        .route("/icon.svg", get(serve_icon))
        .route("/api/auth/status", get(api_auth_status))
        .route("/api/pair", post(api_pair))
        .route("/api/auth/rotate", post(api_auth_rotate))
        .route("/api/overview", get(api_overview))
        .route("/api/harnesses", get(api_harnesses))
        .route("/api/models", get(api_models))
        .route("/api/usage", get(api_usage))
        .route("/api/sessions", get(api_sessions))
        .route("/api/sessions/interrupt", post(api_interrupt_session))
        .route("/api/recent", get(api_recent))
        .route("/api/mesh", get(api_mesh_info))
        .route("/api/mesh/ask", post(api_mesh_ask))
        .route("/api/mesh/jobs/{job_id}/cancel", post(api_mesh_cancel))
        .route("/api/schedules", get(api_schedules_list).post(api_schedules_add))
        .route("/api/schedules/{id}/cancel", post(api_schedules_cancel))
        .route("/api/schedules/{id}/run", post(api_schedules_run))
        .route("/api/terminal/run", post(api_terminal_run))
        .route("/api/terminal/stop", post(api_terminal_stop))
        .route("/api/system/restart", post(api_system_restart))
        .route("/api/system/shutdown", post(api_system_shutdown))
        // Local Web Messenger (Topics, Persistent Messages, Media)
        .route("/api/topics", get(api_topics_list).post(api_topics_create))
        .route("/api/topics/{id}", patch(api_topics_update).delete(api_topics_delete))
        .route(
            "/api/topics/{id}/messages",
            get(api_topic_messages_list).post(api_topic_messages_send),
        )
        .route("/api/topics/{id}/interrupt", post(api_topic_interrupt))
        .route(
            "/api/media/upload",
            post(api_media_upload).layer(DefaultBodyLimit::max(50 * 1024 * 1024)),
        )
        .route("/api/media/{id}", get(api_media_serve))
        .route("/api/ws", get(api_ws))
        .with_state(ctx)
}

async fn run_accept_loop(
    listener: TcpListener,
    acceptor: Option<TlsAcceptor>,
    router: Router,
    port: u16,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) {
    loop {
        let (stream, peer) = tokio::select! {
            _ = shutdown_rx.changed() => {
                break;
            }
            res = listener.accept() => {
                match res {
                    Ok(pair) => pair,
                    Err(e) => {
                        warn!("Web accept error: {e}");
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        continue;
                    }
                }
            }
        };
        let _ = stream.set_nodelay(true);
        let router_c = router.clone();
        let acceptor_c = acceptor.clone();

        tokio::spawn(async move {
            let service = TowerToHyperService::new(router_c);
            let builder = AutoServerBuilder::new(TokioExecutor::new());
            let Some(acceptor) = acceptor_c else {
                let _ = builder
                    .serve_connection_with_upgrades(TokioIo::new(stream), service)
                    .await;
                return;
            };

            let mut first = [0u8; 1];
            match tokio::time::timeout(Duration::from_secs(5), stream.peek(&mut first)).await {
                Ok(Ok(1)) if first[0] != 0x16 => {
                    redirect_http_to_https(stream, port).await;
                    return;
                }
                Ok(Ok(1)) => {}
                _ => return,
            }

            let tls_stream =
                match tokio::time::timeout(Duration::from_secs(10), acceptor.accept(stream)).await {
                    Ok(Ok(s)) => s,
                    Ok(Err(e)) => {
                        debug!("Web TLS handshake error from {peer}: {e}");
                        return;
                    }
                    Err(_) => return,
                };
            let _ = builder
                .serve_connection_with_upgrades(TokioIo::new(tls_stream), service)
                .await;
        });
    }
}

async fn redirect_http_to_https(mut stream: TcpStream, port: u16) {
    let mut buf = [0u8; 2048];
    let n = match tokio::time::timeout(Duration::from_secs(2), stream.read(&mut buf)).await {
        Ok(Ok(n)) if n > 0 => n,
        _ => return,
    };
    let req_str = String::from_utf8_lossy(&buf[..n]);
    let mut path = "/";
    let mut host = String::new();
    for (i, line) in req_str.lines().enumerate() {
        if i == 0 {
            if let Some(p) = line.split_whitespace().nth(1) {
                if p.starts_with('/') {
                    path = p;
                }
            }
        } else if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("host") {
                host = v.trim().to_string();
            }
        }
    }
    if host.is_empty() {
        let ip = detect_lan_ip().unwrap_or_else(|| "127.0.0.1".into());
        host = format!("{ip}:{port}");
    }
    let resp = format!(
        "HTTP/1.1 308 Permanent Redirect\r\nLocation: https://{host}{path}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn serve_index() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        )],
        INDEX_HTML,
    )
}

async fn serve_manifest() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/manifest+json"),
        )],
        MANIFEST_JSON,
    )
}

async fn serve_icon() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("image/svg+xml"),
        )],
        ICON_SVG,
    )
}

#[derive(Deserialize, Default)]
struct TokenQuery {
    token: Option<String>,
    harness: Option<String>,
}

async fn api_auth_status(
    State(ctx): State<Arc<WebContext>>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> impl IntoResponse {
    let authed = ctx.check_auth(&headers, q.token.as_deref());
    axum::Json(json!({
        "require_pin": ctx.cfg.web_require_pin,
        "authenticated": authed,
        "node": ctx.cfg.mesh_node_name,
        "hostname": local_hostname(),
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

#[derive(Deserialize)]
struct PairPayload {
    pin: String,
}

async fn api_pair(
    State(ctx): State<Arc<WebContext>>,
    axum::Json(body): axum::Json<PairPayload>,
) -> Response {
    match ctx.auth.pair_with_pin(&body.pin) {
        PairResult::Ok(token) => (StatusCode::OK, axum::Json(json!({"ok": true, "token": token}))).into_response(),
        PairResult::InvalidPin => (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({"ok": false, "error": "Invalid PIN"})),
        )
            .into_response(),
        PairResult::LockedOut { retry_after_secs } => (
            StatusCode::TOO_MANY_REQUESTS,
            axum::Json(json!({
                "ok": false,
                "error": format!("Too many attempts. Try again in {retry_after_secs}s."),
                "retry_after_secs": retry_after_secs
            })),
        )
            .into_response(),
    }
}

async fn api_auth_rotate(
    State(ctx): State<Arc<WebContext>>,
    headers: HeaderMap,
) -> Response {
    if !ctx.check_auth(&headers, None) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "unauthorized"}))).into_response();
    }
    match ctx.auth.rotate() {
        Ok(new_pin) => (StatusCode::OK, axum::Json(json!({"ok": true, "pin": new_pin}))).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

async fn api_overview(State(ctx): State<Arc<WebContext>>, headers: HeaderMap) -> Response {
    if !ctx.check_auth(&headers, None) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "unauthorized"}))).into_response();
    }
    let stats = tokio::task::spawn_blocking(collect_device_stats)
        .await
        .ok();
    let sessions = ctx.sessions.list_snapshots(25).await;
    let harnesses = ctx.harnesses.list_infos();
    let peers = ctx.mesh.get_peers().await;
    let schedules = ctx.scheduler.db().list_schedules(None, true).unwrap_or_default();
    let cwd = ctx.web_cwd.lock().await.clone();

    axum::Json(json!({
        "node": ctx.cfg.mesh_node_name,
        "hostname": local_hostname(),
        "version": env!("CARGO_PKG_VERSION"),
        "default_harness": ctx.harnesses.default_id(),
        "default_workspace": ctx.cfg.default_workspace,
        "web_cwd": cwd,
        "telegram_enabled": !ctx.cfg.telegram_token.is_empty(),
        "mesh_enabled": ctx.mesh.is_enabled(),
        "mesh_peer_count": peers.len(),
        "active_schedule_count": schedules.len(),
        "busy": ctx.sessions.any_busy().await || ctx.any_web_busy().await,
        "harnesses": harnesses,
        "sessions": sessions,
        "device": stats,
    }))
    .into_response()
}

async fn api_harnesses(State(ctx): State<Arc<WebContext>>, headers: HeaderMap) -> Response {
    if !ctx.check_auth(&headers, None) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "unauthorized"}))).into_response();
    }
    axum::Json(json!({
        "default": ctx.harnesses.default_id(),
        "harnesses": ctx.harnesses.list_infos(),
    }))
    .into_response()
}

async fn api_models(
    State(ctx): State<Arc<WebContext>>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if !ctx.check_auth(&headers, q.token.as_deref()) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "unauthorized"}))).into_response();
    }
    let hid = q
        .harness
        .as_deref()
        .unwrap_or_else(|| ctx.harnesses.default_id());
    let h = ctx.harnesses.get_or_default(hid);
    let models = h.list_models().await;
    axum::Json(json!({
        "harness": h.id(),
        "models": models,
    }))
    .into_response()
}

async fn api_usage(
    State(ctx): State<Arc<WebContext>>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if !ctx.check_auth(&headers, q.token.as_deref()) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "unauthorized"}))).into_response();
    }
    let hid = q
        .harness
        .as_deref()
        .unwrap_or_else(|| ctx.harnesses.default_id());
    let h = ctx.harnesses.get_or_default(hid);
    let (data, raw) = h.get_usage().await;
    axum::Json(json!({
        "harness": h.id(),
        "data": data,
        "raw": raw,
    }))
    .into_response()
}

async fn api_sessions(State(ctx): State<Arc<WebContext>>, headers: HeaderMap) -> Response {
    if !ctx.check_auth(&headers, None) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "unauthorized"}))).into_response();
    }
    let sessions = ctx.sessions.list_snapshots(50).await;
    axum::Json(json!({"sessions": sessions})).into_response()
}

#[derive(Deserialize)]
struct InterruptReq {
    chat_id: i64,
    thread_id: Option<i64>,
}

async fn api_interrupt_session(
    State(ctx): State<Arc<WebContext>>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<InterruptReq>,
) -> Response {
    if !ctx.check_auth(&headers, None) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "unauthorized"}))).into_response();
    }
    let sess = ctx.sessions.get_session(body.chat_id, body.thread_id).await;
    let ctrl = sess.state.lock().await.runner_control.clone();
    let ok = ctrl.interrupt().await;
    axum::Json(json!({"ok": ok})).into_response()
}

async fn api_recent(
    State(ctx): State<Arc<WebContext>>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if !ctx.check_auth(&headers, q.token.as_deref()) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "unauthorized"}))).into_response();
    }
    let hid = q
        .harness
        .as_deref()
        .unwrap_or_else(|| ctx.harnesses.default_id());
    let h = ctx.harnesses.get_or_default(hid);
    let hc = Arc::clone(&h);
    let list = tokio::task::spawn_blocking(move || hc.list_recent_conversations(12))
        .await
        .unwrap_or_default();
    axum::Json(json!({"harness": h.id(), "conversations": list})).into_response()
}

async fn api_mesh_info(State(ctx): State<Arc<WebContext>>, headers: HeaderMap) -> Response {
    if !ctx.check_auth(&headers, None) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "unauthorized"}))).into_response();
    }
    let peers = ctx.mesh.get_peers().await;
    let mut peer_list = Vec::new();
    for (_, p) in peers {
        let (online, health) = check_peer_health(&ctx.cfg, &p).await;
        peer_list.push(json!({
            "name": p.name,
            "url": p.url,
            "os": p.os,
            "desc": p.desc,
            "source": p.source,
            "online": online,
            "health": health,
        }));
    }
    let jobs = ctx.mesh.list_jobs().await;
    axum::Json(json!({
        "enabled": ctx.mesh.is_enabled(),
        "node": ctx.mesh.node_name(),
        "port": ctx.cfg.mesh_port,
        "peers": peer_list,
        "jobs": jobs,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct MeshAskPayload {
    peer: String,
    prompt: String,
    cwd: Option<String>,
}

async fn api_mesh_ask(
    State(ctx): State<Arc<WebContext>>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<MeshAskPayload>,
) -> Response {
    if !ctx.check_auth(&headers, None) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "unauthorized"}))).into_response();
    }
    match ask_peer(&ctx.cfg, &body.peer, &body.prompt, body.cwd.as_deref(), None, 180).await {
        Ok(res) => axum::Json(json!({"ok": true, "result": res})).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({"ok": false, "error": e.to_string()})),
        )
            .into_response(),
    }
}

async fn api_mesh_cancel(
    State(ctx): State<Arc<WebContext>>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
) -> Response {
    if !ctx.check_auth(&headers, None) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "unauthorized"}))).into_response();
    }
    let cancelled = ctx.mesh.cancel_job(&job_id).await.map(|(c, _)| c).unwrap_or(false);
    axum::Json(json!({"ok": cancelled})).into_response()
}

#[derive(Deserialize, Default)]
struct ScheduleListQuery {
    all: Option<bool>,
}

async fn api_schedules_list(
    State(ctx): State<Arc<WebContext>>,
    headers: HeaderMap,
    Query(q): Query<ScheduleListQuery>,
) -> Response {
    if !ctx.check_auth(&headers, None) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "unauthorized"}))).into_response();
    }
    let active_only = !q.all.unwrap_or(false);
    let schedules = ctx.scheduler.db().list_schedules(None, active_only).unwrap_or_default();
    axum::Json(json!({"schedules": schedules})).into_response()
}

#[derive(Deserialize)]
struct ScheduleAddPayload {
    chat_id: Option<i64>,
    schedule_type: String,
    expression: String,
    human_desc: Option<String>,
    prompt: String,
    target_cwd: Option<String>,
}

async fn api_schedules_add(
    State(ctx): State<Arc<WebContext>>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<ScheduleAddPayload>,
) -> Response {
    if !ctx.check_auth(&headers, None) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "unauthorized"}))).into_response();
    }
    let Some(next_run) = compute_next_run(&body.schedule_type, &body.expression, None) else {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({"error": "Invalid schedule type or expression"})),
        )
            .into_response();
    };
    let chat_id = body
        .chat_id
        .or(ctx.cfg.forum_group_id)
        .unwrap_or(0);
    let desc = body
        .human_desc
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| crate::formatters::truncate_chars(&body.prompt, 80));
    match ctx.scheduler.db().add_schedule(
        chat_id,
        &body.prompt,
        &body.schedule_type,
        &body.expression,
        &desc,
        next_run,
        body.target_cwd.as_deref(),
        None,
    ) {
        Ok(s) => axum::Json(json!({"ok": true, "schedule": s})).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

async fn api_schedules_cancel(
    State(ctx): State<Arc<WebContext>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    if !ctx.check_auth(&headers, None) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "unauthorized"}))).into_response();
    }
    let ok = ctx.scheduler.db().cancel_schedule(id).unwrap_or(false);
    axum::Json(json!({"ok": ok})).into_response()
}

async fn api_schedules_run(
    State(ctx): State<Arc<WebContext>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    if !ctx.check_auth(&headers, None) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "unauthorized"}))).into_response();
    }
    let Ok(Some(job)) = ctx.scheduler.db().get_schedule(id) else {
        return (StatusCode::NOT_FOUND, axum::Json(json!({"error": "not_found"}))).into_response();
    };
    let sched = Arc::clone(&ctx.scheduler);
    tokio::spawn(async move {
        sched.execute_job(job, true).await;
    });
    axum::Json(json!({"ok": true})).into_response()
}

#[derive(Deserialize)]
struct TerminalRunPayload {
    command: String,
    cwd: Option<String>,
}

async fn api_terminal_run(
    State(ctx): State<Arc<WebContext>>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<TerminalRunPayload>,
) -> Response {
    if !ctx.check_auth(&headers, None) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "unauthorized"}))).into_response();
    }
    let cwd = match body.cwd.filter(|s| !s.trim().is_empty()) {
        Some(c) => c,
        None => ctx.web_cwd.lock().await.clone(),
    };
    let res = ctx.terminal.run(&body.command, &cwd, 120).await;
    if let Some(new_cwd) = &res.new_cwd {
        *ctx.web_cwd.lock().await = new_cwd.clone();
    }
    axum::Json(res).into_response()
}

async fn api_terminal_stop(State(ctx): State<Arc<WebContext>>, headers: HeaderMap) -> Response {
    if !ctx.check_auth(&headers, None) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "unauthorized"}))).into_response();
    }
    let ok = ctx.terminal.interrupt().await;
    axum::Json(json!({"ok": ok})).into_response()
}

async fn api_system_restart(State(ctx): State<Arc<WebContext>>, headers: HeaderMap) -> Response {
    if !ctx.check_auth(&headers, None) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "unauthorized"}))).into_response();
    }
    tokio::spawn(async {
        tokio::time::sleep(Duration::from_millis(600)).await;
        trigger_service_restart();
    });
    axum::Json(json!({"ok": true})).into_response()
}

async fn api_system_shutdown(State(ctx): State<Arc<WebContext>>, headers: HeaderMap) -> Response {
    if !ctx.check_auth(&headers, None) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "unauthorized"}))).into_response();
    }
    tokio::spawn(async {
        tokio::time::sleep(Duration::from_millis(600)).await;
        trigger_service_stop();
    });
    axum::Json(json!({"ok": true})).into_response()
}

// =========================================================================
// Local Web Messenger API (Topics, Persistent History, Queue, Media)
// =========================================================================

fn sanitize_filename(raw: &str) -> String {
    let base = std::path::Path::new(raw)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('.');
    if trimmed.is_empty() {
        "file.bin".to_string()
    } else if trimmed.len() > 100 {
        trimmed[..100].to_string()
    } else {
        trimmed.to_string()
    }
}

fn kind_str_for_path(path: &std::path::Path, mime: &str) -> String {
    if mime.starts_with("image/") {
        return "image".to_string();
    }
    if mime.starts_with("video/") {
        return "video".to_string();
    }
    if mime.starts_with("audio/") {
        return "audio".to_string();
    }
    match detect_media_kind(path, "") {
        MediaKind::Photo => "image".to_string(),
        MediaKind::Video => "video".to_string(),
        MediaKind::Audio => "audio".to_string(),
        MediaKind::Document => "file".to_string(),
    }
}

async fn topic_to_json(ctx: &Arc<WebContext>, topic: &WebTopicRecord) -> Value {
    let rt = ctx.get_topic_runtime(&topic.id).await;
    let busy = *rt.busy.lock().await;
    let queue_len = rt.queue.lock().await.len();
    json!({
        "id": topic.id,
        "title": topic.title,
        "pinned": topic.pinned,
        "harness": topic.harness,
        "model": topic.model,
        "effort": topic.effort,
        "mode": topic.mode,
        "autopilot": topic.autopilot,
        "cwd": topic.cwd,
        "conversation_id": topic.conversation_id,
        "created_at": topic.created_at,
        "updated_at": topic.updated_at,
        "message_count": topic.message_count,
        "last_message_preview": topic.last_message_preview,
        "busy": busy,
        "queue_len": queue_len,
    })
}

async fn api_topics_list(State(ctx): State<Arc<WebContext>>, headers: HeaderMap) -> Response {
    if !ctx.check_auth(&headers, None) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "unauthorized"}))).into_response();
    }
    let _ = ctx.web_db.ensure_default_topic(
        ctx.harnesses.default_id(),
        &ctx.cfg.default_workspace,
        ctx.cfg.autopilot_default,
    );
    let topics = ctx.web_db.list_topics().unwrap_or_default();
    let mut out = Vec::with_capacity(topics.len());
    for t in &topics {
        out.push(topic_to_json(&ctx, t).await);
    }
    axum::Json(json!({"topics": out})).into_response()
}

#[derive(Deserialize)]
struct TopicCreatePayload {
    title: Option<String>,
    harness: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    mode: Option<String>,
    autopilot: Option<bool>,
    cwd: Option<String>,
    conversation_id: Option<String>,
}

async fn api_topics_create(
    State(ctx): State<Arc<WebContext>>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<TopicCreatePayload>,
) -> Response {
    if !ctx.check_auth(&headers, None) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "unauthorized"}))).into_response();
    }
    let title = body.title.as_deref().unwrap_or("New Chat");
    let harness = body
        .harness
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| ctx.harnesses.default_id());
    let cwd = body
        .cwd
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&ctx.cfg.default_workspace);
    let autopilot = body.autopilot.unwrap_or(ctx.cfg.autopilot_default);
    let conv_id = body.conversation_id.as_deref().filter(|s| !s.trim().is_empty());

    match ctx.web_db.create_topic(
        title,
        harness,
        body.model.as_deref().filter(|s| !s.trim().is_empty()),
        body.effort.as_deref().filter(|s| !s.trim().is_empty()),
        body.mode.as_deref().filter(|s| !s.trim().is_empty()),
        autopilot,
        cwd,
        conv_id,
    ) {
        Ok(topic) => {
            let tjson = topic_to_json(&ctx, &topic).await;
            ctx.emit_ws(json!({"event": "topic_updated", "topic": tjson}));
            axum::Json(json!({"ok": true, "topic": tjson})).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct TopicUpdatePayload {
    title: Option<String>,
    pinned: Option<bool>,
    harness: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    mode: Option<String>,
    autopilot: Option<bool>,
    cwd: Option<String>,
    conversation_id: Option<String>,
}

async fn api_topics_update(
    State(ctx): State<Arc<WebContext>>,
    headers: HeaderMap,
    Path(topic_id): Path<String>,
    axum::Json(body): axum::Json<TopicUpdatePayload>,
) -> Response {
    if !ctx.check_auth(&headers, None) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "unauthorized"}))).into_response();
    }
    let Ok(Some(mut topic)) = ctx.web_db.get_topic(&topic_id) else {
        return (StatusCode::NOT_FOUND, axum::Json(json!({"error": "Topic not found"}))).into_response();
    };

    if let Some(title) = body.title {
        let trimmed = title.trim();
        if !trimmed.is_empty() {
            topic.title = trimmed.to_string();
        }
    }
    if let Some(pinned) = body.pinned {
        topic.pinned = pinned;
    }
    if let Some(harness) = body.harness {
        let trimmed = harness.trim();
        if !trimmed.is_empty() && trimmed != topic.harness {
            topic.harness = trimmed.to_string();
            topic.conversation_id = None;
        }
    }
    if let Some(model) = body.model {
        topic.model = if model.trim().is_empty() { None } else { Some(model.trim().to_string()) };
    }
    if let Some(effort) = body.effort {
        topic.effort = if effort.trim().is_empty() { None } else { Some(effort.trim().to_string()) };
    }
    if let Some(mode) = body.mode {
        topic.mode = if mode.trim().is_empty() { None } else { Some(mode.trim().to_string()) };
    }
    if let Some(autopilot) = body.autopilot {
        topic.autopilot = autopilot;
    }
    if let Some(cwd) = body.cwd {
        let trimmed = cwd.trim();
        if !trimmed.is_empty() {
            topic.cwd = trimmed.to_string();
        }
    }
    if let Some(cid) = body.conversation_id {
        topic.conversation_id = if cid.trim().is_empty() { None } else { Some(cid.trim().to_string()) };
    }

    if let Err(e) = ctx.web_db.update_topic(&topic) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({"error": e.to_string()})),
        )
            .into_response();
    }
    let fresh = ctx.web_db.get_topic(&topic_id).ok().flatten().unwrap_or(topic);
    let tjson = topic_to_json(&ctx, &fresh).await;
    ctx.emit_ws(json!({"event": "topic_updated", "topic": tjson}));
    axum::Json(json!({"ok": true, "topic": tjson})).into_response()
}

async fn api_topics_delete(
    State(ctx): State<Arc<WebContext>>,
    headers: HeaderMap,
    Path(topic_id): Path<String>,
) -> Response {
    if !ctx.check_auth(&headers, None) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "unauthorized"}))).into_response();
    }
    interrupt_topic_internal(&ctx, &topic_id).await;
    let ok = ctx.web_db.delete_topic(&topic_id).unwrap_or(false);
    ctx.topic_runtimes.lock().await.remove(&topic_id);
    if ok {
        ctx.emit_ws(json!({"event": "topic_deleted", "topic_id": topic_id}));
    }
    axum::Json(json!({"ok": ok})).into_response()
}

#[derive(Deserialize, Default)]
struct MessagesQuery {
    limit: Option<usize>,
}

async fn api_topic_messages_list(
    State(ctx): State<Arc<WebContext>>,
    headers: HeaderMap,
    Path(topic_id): Path<String>,
    Query(q): Query<MessagesQuery>,
) -> Response {
    if !ctx.check_auth(&headers, None) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "unauthorized"}))).into_response();
    }
    let Ok(Some(topic)) = ctx.web_db.get_topic(&topic_id) else {
        return (StatusCode::NOT_FOUND, axum::Json(json!({"error": "Topic not found"}))).into_response();
    };
    let limit = q.limit.unwrap_or(120).clamp(1, 500);
    let mut messages = ctx.web_db.list_messages(&topic_id, limit).unwrap_or_default();

    // Overlay in-flight live streaming state so reconnecting mobile clients see live progress immediately
    let rt = ctx.get_topic_runtime(&topic_id).await;
    if let Some(live) = rt.live.lock().await.clone() {
        if let Some(m) = messages.iter_mut().find(|m| m.id == live.msg_id) {
            m.content = live.content;
            if !live.thoughts.is_empty() {
                m.thoughts = Some(live.thoughts);
            }
            m.tools = live.tools;
        }
    }

    let tjson = topic_to_json(&ctx, &topic).await;
    axum::Json(json!({
        "topic": tjson,
        "messages": messages,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct SendMessagePayload {
    prompt: Option<String>,
    attachment_ids: Option<Vec<String>>,
    harness: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    mode: Option<String>,
    cwd: Option<String>,
}

async fn api_topic_messages_send(
    State(ctx): State<Arc<WebContext>>,
    headers: HeaderMap,
    Path(topic_id): Path<String>,
    axum::Json(body): axum::Json<SendMessagePayload>,
) -> Response {
    if !ctx.check_auth(&headers, None) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "unauthorized"}))).into_response();
    }
    let Ok(Some(mut topic)) = ctx.web_db.get_topic(&topic_id) else {
        return (StatusCode::NOT_FOUND, axum::Json(json!({"error": "Topic not found"}))).into_response();
    };

    let raw_prompt = body.prompt.unwrap_or_default().trim().to_string();
    let mut attachments = Vec::new();
    for att_id in body.attachment_ids.unwrap_or_default() {
        if let Ok(Some(att)) = ctx.web_db.get_media(&att_id) {
            attachments.push(att);
        }
    }
    if raw_prompt.is_empty() && attachments.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({"error": "Prompt or attachment is required"})),
        )
            .into_response();
    }

    // Apply any inline setting overrides from the composer bar
    let mut topic_dirty = false;
    if let Some(h) = body.harness.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if h != topic.harness {
            topic.harness = h.to_string();
            topic.conversation_id = None;
            topic_dirty = true;
        }
    }
    if let Some(m) = body.model {
        let next = if m.trim().is_empty() { None } else { Some(m.trim().to_string()) };
        if next != topic.model {
            topic.model = next;
            topic_dirty = true;
        }
    }
    if let Some(e) = body.effort {
        let next = if e.trim().is_empty() { None } else { Some(e.trim().to_string()) };
        if next != topic.effort {
            topic.effort = next;
            topic_dirty = true;
        }
    }
    if let Some(mo) = body.mode {
        let next = if mo.trim().is_empty() { None } else { Some(mo.trim().to_string()) };
        if next != topic.mode {
            topic.mode = next;
            topic_dirty = true;
        }
    }
    if let Some(c) = body.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if c != topic.cwd {
            topic.cwd = c.to_string();
            topic_dirty = true;
        }
    }

    // Auto-title fresh "New Chat" topics from the first user prompt or attachment
    if topic.title == "New Chat" && topic.message_count == 0 {
        let seed = if !raw_prompt.is_empty() {
            raw_prompt.replace('\n', " ")
        } else {
            attachments[0].name.clone()
        };
        let auto_title: String = seed.trim().chars().take(46).collect();
        if !auto_title.is_empty() {
            topic.title = auto_title;
            topic_dirty = true;
        }
    }
    if topic_dirty {
        let _ = ctx.web_db.update_topic(&topic);
    }

    let user_msg = match ctx.web_db.add_message(
        &topic_id,
        "user",
        &raw_prompt,
        &attachments,
        "done",
        Some(&topic.harness),
        topic.model.as_deref(),
    ) {
        Ok(m) => m,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(json!({"error": e.to_string()})),
            )
                .into_response();
        }
    };

    let rt = ctx.get_topic_runtime(&topic_id).await;
    let will_queue = *rt.busy.lock().await;
    let initial_status = if will_queue { "queued" } else { "running" };
    let asst_msg = match ctx.web_db.add_message(
        &topic_id,
        "assistant",
        "",
        &[],
        initial_status,
        Some(&topic.harness),
        topic.model.as_deref(),
    ) {
        Ok(m) => m,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(json!({"error": e.to_string()})),
            )
                .into_response();
        }
    };

    ctx.emit_ws(json!({
        "event": "message_created",
        "topic_id": topic_id,
        "message": user_msg,
    }));
    ctx.emit_ws(json!({
        "event": "message_created",
        "topic_id": topic_id,
        "message": asst_msg,
    }));

    let should_spawn = {
        let mut busy_guard = rt.busy.lock().await;
        rt.queue.lock().await.push_back(QueuedWebTurn {
            assistant_msg_id: asst_msg.id,
            prompt: raw_prompt,
            attachments,
        });
        if !*busy_guard {
            *busy_guard = true;
            true
        } else {
            false
        }
    };

    if let Ok(Some(fresh)) = ctx.web_db.get_topic(&topic_id) {
        let tjson = topic_to_json(&ctx, &fresh).await;
        ctx.emit_ws(json!({"event": "topic_updated", "topic": tjson}));
    }

    if should_spawn {
        let ctx_c = Arc::clone(&ctx);
        let tid_c = topic_id.clone();
        let rt_c = Arc::clone(&rt);
        tokio::spawn(async move {
            run_topic_worker(ctx_c, tid_c, rt_c).await;
        });
    }

    axum::Json(json!({
        "ok": true,
        "queued": will_queue,
        "user_message": user_msg,
        "assistant_message": asst_msg,
    }))
    .into_response()
}

async fn interrupt_topic_internal(ctx: &Arc<WebContext>, topic_id: &str) -> bool {
    let rt = ctx.get_topic_runtime(topic_id).await;
    // Cancel any queued turns first
    let drained: Vec<QueuedWebTurn> = {
        let mut q = rt.queue.lock().await;
        q.drain(..).collect()
    };
    for qturn in drained {
        let _ = ctx
            .web_db
            .set_message_status(qturn.assistant_msg_id, "cancelled", Some("Cancelled by user"));
        ctx.emit_ws(json!({
            "event": "turn_done",
            "topic_id": topic_id,
            "msg_id": qturn.assistant_msg_id,
            "status": "cancelled",
            "content": "",
            "error": "Cancelled by user",
            "attachments": [],
        }));
    }

    let ctrl = rt.active_control.lock().await.clone();
    let interrupted = if let Some(c) = ctrl {
        c.interrupt().await
    } else {
        false
    };

    if let Ok(Some(fresh)) = ctx.web_db.get_topic(topic_id) {
        let tjson = topic_to_json(ctx, &fresh).await;
        ctx.emit_ws(json!({"event": "topic_updated", "topic": tjson}));
    }
    interrupted
}

async fn api_topic_interrupt(
    State(ctx): State<Arc<WebContext>>,
    headers: HeaderMap,
    Path(topic_id): Path<String>,
) -> Response {
    if !ctx.check_auth(&headers, None) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "unauthorized"}))).into_response();
    }
    let ok = interrupt_topic_internal(&ctx, &topic_id).await;
    axum::Json(json!({"ok": ok})).into_response()
}

fn register_outgoing_media(ctx: &Arc<WebContext>, src_path: &std::path::Path) -> Option<WebAttachment> {
    if !src_path.is_file() {
        return None;
    }
    let meta = std::fs::metadata(src_path).ok()?;
    let orig_name = src_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("attachment")
        .to_string();
    let safe = sanitize_filename(&orig_name);
    let id = uuid::Uuid::new_v4().to_string();
    let stored_name = format!("{id}_{safe}");
    let dest = ctx.web_media_dir.join(&stored_name);
    std::fs::copy(src_path, &dest).ok()?;
    let mime = mime_guess::from_path(&dest)
        .first_or_octet_stream()
        .essence_str()
        .to_string();
    let kind = kind_str_for_path(&dest, &mime);
    let att = WebAttachment {
        id,
        stored_name,
        name: orig_name,
        path: dest.to_string_lossy().to_string(),
        mime,
        size: meta.len(),
        kind,
    };
    ctx.web_db.save_media(&att).ok()?;
    Some(att)
}

async fn run_topic_worker(ctx: Arc<WebContext>, topic_id: String, rt: Arc<TopicRuntime>) {
    loop {
        let next_turn = {
            let mut q = rt.queue.lock().await;
            q.pop_front()
        };
        let Some(turn) = next_turn else {
            *rt.busy.lock().await = false;
            *rt.live.lock().await = None;
            *rt.active_control.lock().await = None;
            if let Ok(Some(fresh)) = ctx.web_db.get_topic(&topic_id) {
                let tjson = topic_to_json(&ctx, &fresh).await;
                ctx.emit_ws(json!({"event": "topic_updated", "topic": tjson}));
            }
            break;
        };

        let Ok(Some(topic)) = ctx.web_db.get_topic(&topic_id) else {
            continue;
        };

        let msg_id = turn.assistant_msg_id;
        let _ = ctx.web_db.set_message_status(msg_id, "running", None);
        *rt.live.lock().await = Some(LiveTurnState {
            msg_id,
            thoughts: String::new(),
            tools: Vec::new(),
            content: String::new(),
        });
        ctx.emit_ws(json!({
            "event": "turn_start",
            "topic_id": topic_id,
            "msg_id": msg_id,
            "harness": topic.harness,
        }));

        let _sleep_guard = ctx.sleep.hold("UziClaw Local Web Chat");

        // Build full prompt with context + attachment paths
        let mut prompt_parts = Vec::new();
        if topic.conversation_id.is_none() {
            prompt_parts.push(format!(
                "[Context: You are UziClaw (harness '{}') in Local Web Chat on node '{}'. Full Markdown including tables and code blocks is supported. To send a file or image back to the user in this chat, include '[send_file: /absolute/path/to/file]' in your reply.]",
                topic.harness, ctx.cfg.mesh_node_name
            ));
        }
        for att in &turn.attachments {
            if att.kind == "image" {
                prompt_parts.push(format!(
                    "[Attached Image: {} (Use read_file to inspect)]",
                    att.path
                ));
            } else {
                prompt_parts.push(format!(
                    "[Attached File: {} ({})]",
                    att.path, att.name
                ));
            }
        }
        if !turn.prompt.is_empty() {
            prompt_parts.push(turn.prompt.clone());
        } else {
            prompt_parts.push("Please inspect the attached file(s).".to_string());
        }
        let full_prompt = prompt_parts.join("\n\n");

        let h = ctx.harnesses.get_or_default(&topic.harness);
        let control = RunControl::new();
        *rt.active_control.lock().await = Some(control.clone());

        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<AgentEvent>();
        let ctx_ev = Arc::clone(&ctx);
        let tid_ev = topic_id.clone();
        let rt_ev = Arc::clone(&rt);
        let ev_forward = tokio::spawn(async move {
            while let Some(ev) = ev_rx.recv().await {
                match ev {
                    AgentEvent::Init { conversation_id, model } => {
                        if let Some(ref cid) = conversation_id {
                            let _ = ctx_ev.web_db.touch_topic(&tid_ev, Some(cid));
                        }
                        ctx_ev.emit_ws(json!({
                            "event": "turn_init",
                            "topic_id": tid_ev,
                            "msg_id": msg_id,
                            "conversation_id": conversation_id,
                            "model": model,
                        }));
                    }
                    AgentEvent::Thought { text } => {
                        if let Some(ref mut live) = *rt_ev.live.lock().await {
                            live.thoughts.push_str(&text);
                        }
                        ctx_ev.emit_ws(json!({
                            "event": "thought",
                            "topic_id": tid_ev,
                            "msg_id": msg_id,
                            "text": text,
                        }));
                    }
                    AgentEvent::ToolStart { name, params } => {
                        let desc = format_tool_description(&name, &params);
                        if let Some(ref mut live) = *rt_ev.live.lock().await {
                            live.tools.push(WebToolStep {
                                name: name.clone(),
                                desc: desc.clone(),
                                done: false,
                            });
                        }
                        ctx_ev.emit_ws(json!({
                            "event": "tool_start",
                            "topic_id": tid_ev,
                            "msg_id": msg_id,
                            "name": name,
                            "desc": desc,
                        }));
                    }
                    AgentEvent::ToolDone { name, output } => {
                        if let Some(ref mut live) = *rt_ev.live.lock().await {
                            if let Some(t) = live.tools.iter_mut().find(|t| !t.done) {
                                t.done = true;
                            }
                        }
                        ctx_ev.emit_ws(json!({
                            "event": "tool_done",
                            "topic_id": tid_ev,
                            "msg_id": msg_id,
                            "name": name,
                            "output": crate::formatters::truncate_chars(&output, 240),
                        }));
                    }
                    AgentEvent::TextDelta { text } => {
                        if let Some(ref mut live) = *rt_ev.live.lock().await {
                            live.content.push_str(&text);
                        }
                        ctx_ev.emit_ws(json!({
                            "event": "text_delta",
                            "topic_id": tid_ev,
                            "msg_id": msg_id,
                            "text": text,
                        }));
                    }
                    AgentEvent::Result { .. } => {}
                }
            }
        });

        let res = h
            .run(
                RunRequest {
                    prompt: full_prompt,
                    conversation_id: topic.conversation_id.clone(),
                    cwd: topic.cwd.clone(),
                    autopilot: topic.autopilot,
                    mode: topic.mode.clone(),
                    model: topic.model.clone(),
                    effort: topic.effort.clone(),
                },
                control,
                Some(ev_tx),
            )
            .await;

        let _ = ev_forward.await;
        *rt.active_control.lock().await = None;
        let final_live = rt.live.lock().await.take();

        let thoughts = final_live
            .as_ref()
            .map(|l| l.thoughts.clone())
            .filter(|s| !s.is_empty());
        let mut tools = final_live.map(|l| l.tools).unwrap_or_default();
        for t in &mut tools {
            t.done = true;
        }

        let mut clean_content = if !res.response.is_empty() {
            res.response.clone()
        } else {
            String::new()
        };

        // Parse [send_file: ...] / [attach: ...] tags into inline WebAttachments
        let mut out_attachments = Vec::new();
        for tag in parse_media_tags(&clean_content) {
            let p = PathBuf::from(&tag.path);
            if let Some(att) = register_outgoing_media(&ctx, &p) {
                out_attachments.push(att);
                clean_content = clean_content.replace(&tag.raw_tag, "").trim().to_string();
            }
        }

        let db_status = match res.status.as_str() {
            "CANCELLED" => "cancelled",
            "ERROR" => "error",
            _ => "done",
        };
        let total_tokens = res.usage.as_ref().map(|u| u.total_tokens as i64);
        let _ = ctx.web_db.update_message(
            msg_id,
            &clean_content,
            thoughts.as_deref(),
            &tools,
            &out_attachments,
            db_status,
            res.error.as_deref(),
            topic.model.as_deref(),
            res.duration_secs,
            total_tokens,
        );
        let _ = ctx
            .web_db
            .touch_topic(&topic_id, res.conversation_id.as_deref());

        ctx.emit_ws(json!({
            "event": "turn_done",
            "topic_id": topic_id,
            "msg_id": msg_id,
            "harness": h.id(),
            "status": db_status,
            "conversation_id": res.conversation_id,
            "content": clean_content,
            "thoughts": thoughts,
            "tools": tools,
            "attachments": out_attachments,
            "error": res.error,
            "duration_secs": res.duration_secs,
            "total_tokens": total_tokens,
        }));

        if let Ok(Some(fresh)) = ctx.web_db.get_topic(&topic_id) {
            let tjson = topic_to_json(&ctx, &fresh).await;
            ctx.emit_ws(json!({"event": "topic_updated", "topic": tjson}));
        }
    }
}

async fn api_media_upload(
    State(ctx): State<Arc<WebContext>>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Response {
    if !ctx.check_auth(&headers, None) {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "unauthorized"}))).into_response();
    }

    let mut uploaded = Vec::new();
    while let Ok(Some(field)) = multipart.next_field().await {
        let orig_name = field
            .file_name()
            .map(str::to_string)
            .unwrap_or_else(|| "upload.bin".to_string());
        let content_type = field.content_type().map(str::to_string);
        let data = match field.bytes().await {
            Ok(b) => b,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    axum::Json(json!({"error": format!("Failed to read upload: {e}")})),
                )
                    .into_response();
            }
        };
        if data.is_empty() {
            continue;
        }

        let safe = sanitize_filename(&orig_name);
        let id = uuid::Uuid::new_v4().to_string();
        let stored_name = format!("{id}_{safe}");
        let dest = ctx.web_media_dir.join(&stored_name);
        if let Err(e) = tokio::fs::write(&dest, &data).await {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(json!({"error": format!("Failed to store file: {e}")})),
            )
                .into_response();
        }

        let mime = content_type
            .filter(|m| !m.is_empty() && m != "application/octet-stream")
            .unwrap_or_else(|| {
                mime_guess::from_path(&dest)
                    .first_or_octet_stream()
                    .essence_str()
                    .to_string()
            });
        let kind = kind_str_for_path(&dest, &mime);
        let att = WebAttachment {
            id,
            stored_name,
            name: orig_name,
            path: dest.to_string_lossy().to_string(),
            mime,
            size: data.len() as u64,
            kind,
        };
        if let Err(e) = ctx.web_db.save_media(&att) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(json!({"error": e.to_string()})),
            )
                .into_response();
        }
        uploaded.push(att);
    }

    if uploaded.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({"error": "No files uploaded"})),
        )
            .into_response();
    }

    axum::Json(json!({
        "ok": true,
        "attachments": uploaded,
    }))
    .into_response()
}

#[derive(Deserialize, Default)]
struct MediaServeQuery {
    token: Option<String>,
    download: Option<bool>,
}

async fn api_media_serve(
    State(ctx): State<Arc<WebContext>>,
    headers: HeaderMap,
    Path(media_id): Path<String>,
    Query(q): Query<MediaServeQuery>,
) -> Response {
    if !ctx.check_auth(&headers, q.token.as_deref()) {
        return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    }
    let Ok(Some(att)) = ctx.web_db.get_media(&media_id) else {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    };
    let path = ctx.web_media_dir.join(&att.stored_name);
    let Ok(canon_root) = std::fs::canonicalize(&ctx.web_media_dir) else {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    };
    let Ok(canon_file) = std::fs::canonicalize(&path) else {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    };
    if !canon_file.starts_with(&canon_root) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let Ok(bytes) = tokio::fs::read(&canon_file).await else {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    };

    let disp_kind = if q.download.unwrap_or(false) || att.kind == "file" {
        "attachment"
    } else {
        "inline"
    };
    let safe_disp_name = att.name.replace('"', "'");
    let mut resp = Response::new(Body::from(bytes));
    if let Ok(ct) = HeaderValue::from_str(&att.mime) {
        resp.headers_mut().insert(header::CONTENT_TYPE, ct);
    }
    if let Ok(cd) = HeaderValue::from_str(&format!("{disp_kind}; filename=\"{safe_disp_name}\"")) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, cd);
    }
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=3600"));
    resp
}

async fn api_ws(
    State(ctx): State<Arc<WebContext>>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    if !ctx.check_auth(&headers, q.token.as_deref()) {
        return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    }
    ws.on_upgrade(move |socket| handle_ws(ctx, socket))
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum WsClientMsg {
    Interrupt { topic_id: String },
    Ping,
}

async fn handle_ws(ctx: Arc<WebContext>, socket: WebSocket) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let mut bus_rx = ctx.web_bus.subscribe();

    let writer = tokio::spawn(async move {
        loop {
            match bus_rx.recv().await {
                Ok(txt) => {
                    if ws_tx.send(Message::Text(txt.into())).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    while let Some(Ok(msg)) = ws_rx.next().await {
        let Message::Text(raw) = msg else {
            continue;
        };
        let Ok(cmd) = serde_json::from_str::<WsClientMsg>(&raw) else {
            continue;
        };
        match cmd {
            WsClientMsg::Interrupt { topic_id } => {
                interrupt_topic_internal(&ctx, &topic_id).await;
            }
            WsClientMsg::Ping => {}
        }
    }
    writer.abort();
}
