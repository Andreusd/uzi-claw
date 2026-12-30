use crate::config::Config;
use crate::formatters::format_tool_description;
use crate::harness::{AgentEvent, HarnessRegistry, RunControl, RunRequest};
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
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures_util::{SinkExt, StreamExt};
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder as AutoServerBuilder;
use hyper_util::service::TowerToHyperService;
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, mpsc};
use tokio::time::Duration;
use tokio_rustls::TlsAcceptor;
use tracing::{debug, info, warn};

const INDEX_HTML: &str = include_str!("../web/index.html");
const MANIFEST_JSON: &str = include_str!("../web/manifest.json");
const ICON_SVG: &str = include_str!("../web/icon.svg");

pub struct WebContext {
    pub cfg: Config,
    pub auth: Arc<WebAuthManager>,
    pub harnesses: Arc<HarnessRegistry>,
    pub sessions: Arc<SessionManager>,
    pub scheduler: Arc<SchedulerService>,
    pub mesh: Arc<MeshService>,
    pub terminal: TerminalRunner,
    pub web_controls: Mutex<HashMap<String, RunControl>>,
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
        let terminal = TerminalRunner::new(cfg.default_shell.clone(), sleep);
        Arc::new(Self {
            cfg,
            auth,
            harnesses,
            sessions,
            scheduler,
            mesh,
            terminal,
            web_controls: Mutex::new(HashMap::new()),
            web_cwd: Mutex::new(cwd),
        })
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
        "busy": ctx.sessions.any_busy().await,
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
    Chat {
        turn_id: String,
        prompt: String,
        harness: Option<String>,
        model: Option<String>,
        effort: Option<String>,
        mode: Option<String>,
        autopilot: Option<bool>,
        cwd: Option<String>,
        conversation_id: Option<String>,
    },
    Interrupt {
        turn_id: String,
    },
}

async fn handle_ws(ctx: Arc<WebContext>, socket: WebSocket) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();

    let writer = tokio::spawn(async move {
        while let Some(txt) = out_rx.recv().await {
            if ws_tx.send(Message::Text(txt.into())).await.is_err() {
                break;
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
            WsClientMsg::Interrupt { turn_id } => {
                if let Some(ctrl) = ctx.web_controls.lock().await.get(&turn_id).cloned() {
                    let _ = ctrl.interrupt().await;
                }
            }
            WsClientMsg::Chat {
                turn_id,
                prompt,
                harness,
                model,
                effort,
                mode,
                autopilot,
                cwd,
                conversation_id,
            } => {
                let ctx_c = Arc::clone(&ctx);
                let out_c = out_tx.clone();
                tokio::spawn(async move {
                    let hid = harness
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| ctx_c.harnesses.default_id());
                    let h = ctx_c.harnesses.get_or_default(hid);
                    let control = RunControl::new();
                    ctx_c
                        .web_controls
                        .lock()
                        .await
                        .insert(turn_id.clone(), control.clone());

                    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<AgentEvent>();
                    let tid_ev = turn_id.clone();
                    let out_ev = out_c.clone();
                    let ev_forward = tokio::spawn(async move {
                        while let Some(ev) = ev_rx.recv().await {
                            let payload = match ev {
                                AgentEvent::Init { conversation_id, model } => json!({
                                    "event": "init",
                                    "turn_id": tid_ev,
                                    "conversation_id": conversation_id,
                                    "model": model,
                                }),
                                AgentEvent::TextDelta { text } => json!({
                                    "event": "text_delta",
                                    "turn_id": tid_ev,
                                    "text": text,
                                }),
                                AgentEvent::Thought { text } => json!({
                                    "event": "thought",
                                    "turn_id": tid_ev,
                                    "text": text,
                                }),
                                AgentEvent::ToolStart { name, params } => json!({
                                    "event": "tool_start",
                                    "turn_id": tid_ev,
                                    "name": name,
                                    "desc": format_tool_description(&name, &params),
                                }),
                                AgentEvent::ToolDone { name, output } => json!({
                                    "event": "tool_done",
                                    "turn_id": tid_ev,
                                    "name": name,
                                    "output": crate::formatters::truncate_chars(&output, 240),
                                }),
                                AgentEvent::Result { .. } => continue,
                            };
                            let _ = out_ev.send(payload.to_string());
                        }
                    });

                    let work_dir = cwd
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| ctx_c.cfg.default_workspace.clone());
                    let res = h
                        .run(
                            RunRequest {
                                prompt,
                                conversation_id: conversation_id.filter(|s| !s.trim().is_empty()),
                                cwd: work_dir,
                                autopilot: autopilot.unwrap_or(ctx_c.cfg.autopilot_default),
                                mode: mode.filter(|s| !s.trim().is_empty()),
                                model: model.filter(|s| !s.trim().is_empty()),
                                effort: effort.filter(|s| !s.trim().is_empty()),
                            },
                            control,
                            Some(ev_tx),
                        )
                        .await;
                    let _ = ev_forward.await;
                    ctx_c.web_controls.lock().await.remove(&turn_id);

                    let done_msg = json!({
                        "event": "done",
                        "turn_id": turn_id,
                        "harness": h.id(),
                        "status": res.status,
                        "conversation_id": res.conversation_id,
                        "response": res.response,
                        "error": res.error,
                        "duration_secs": res.duration_secs,
                        "usage": res.usage,
                    });
                    let _ = out_c.send(done_msg.to_string());
                });
            }
        }
    }
    writer.abort();
}
