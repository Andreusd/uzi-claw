use crate::config::Config;
use crate::formatters::{TELEGRAM_MAX_LENGTH, split_message};
use crate::harness::{HarnessRegistry, RunControl, RunRequest};
use crate::mesh::crypto::{
    PeerInfo, bind_broadcast_udp, build_response_hmac_signature, get_lan_broadcast_targets,
    get_local_lan_ips, is_ip_allowed, load_static_peers, normalize_ip, now_secs,
    parse_allowed_subnets, sign_discovery_payload, verify_discovery_payload, verify_hmac_headers,
};
use crate::sessions::SessionManager;
use crate::telegram::api::TelegramClient;
use crate::telegram::forum::{FORUM_TOPIC_ICON_AI, abbreviate_node_name};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use ipnet::IpNet;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::{Mutex, Notify, Semaphore};
use tokio::time::{Duration, timeout};
use tracing::{debug, error, info, warn};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshJobSummary {
    pub job_id: String,
    pub node: String,
    pub from_node: String,
    pub prompt: String,
    pub status: String,
    pub hop: u32,
    pub max_hops: u32,
    pub cwd: Option<String>,
    pub conversation_id: Option<String>,
    pub response: String,
    pub error: Option<String>,
    pub created_at: f64,
    pub finished_at: Option<f64>,
}

struct MeshJob {
    summary: MeshJobSummary,
    control: RunControl,
    done: Arc<Notify>,
    forum_topic_id: Option<i64>,
}

pub struct MeshService {
    cfg: Config,
    allowed_nets: Vec<IpNet>,
    harnesses: Arc<HarnessRegistry>,
    sessions: Arc<SessionManager>,
    tg: Option<Arc<TelegramClient>>,
    started_at: f64,
    discovered: Mutex<HashMap<String, PeerInfo>>,
    seen_nonces: Mutex<HashMap<String, f64>>,
    jobs: Mutex<HashMap<String, Arc<Mutex<MeshJob>>>>,
    semaphore: Arc<Semaphore>,
}

impl MeshService {
    pub fn new(
        cfg: Config,
        harnesses: Arc<HarnessRegistry>,
        sessions: Arc<SessionManager>,
        tg: Option<Arc<TelegramClient>>,
    ) -> Arc<Self> {
        let allowed_nets = parse_allowed_subnets(&cfg.mesh_allowed_subnets);
        let max_conc = cfg.mesh_max_concurrent_jobs.max(1);
        Arc::new(Self {
            cfg,
            allowed_nets,
            harnesses,
            sessions,
            tg,
            started_at: now_secs(),
            discovered: Mutex::new(HashMap::new()),
            seen_nonces: Mutex::new(HashMap::new()),
            jobs: Mutex::new(HashMap::new()),
            semaphore: Arc::new(Semaphore::new(max_conc)),
        })
    }

    pub fn is_enabled(&self) -> bool {
        self.cfg.mesh_enabled && !self.cfg.mesh_token.is_empty()
    }

    pub fn node_name(&self) -> &str {
        &self.cfg.mesh_node_name
    }

    pub async fn start(self: &Arc<Self>) {
        if !self.is_enabled() {
            info!("UziMesh disabled (MESH_ENABLED=false or empty MESH_TOKEN)");
            return;
        }

        // Start HTTP server
        let svc_http = Arc::clone(self);
        let bind_addr = format!("{}:{}", self.cfg.mesh_bind_host, self.cfg.mesh_port);
        tokio::spawn(async move {
            let app = Router::new()
                .route("/v1/health", get(handle_health))
                .route("/v1/peers", get(handle_peers))
                .route("/v1/tasks", get(handle_list_tasks).post(handle_create_task))
                .route("/v1/tasks/{job_id}", get(handle_get_task))
                .route("/v1/tasks/{job_id}/cancel", post(handle_cancel_task))
                .with_state(svc_http);

            match TcpListener::bind(&bind_addr).await {
                Ok(listener) => {
                    info!("UziMesh HTTP server listening on http://{bind_addr}");
                    if let Err(e) = axum::serve(
                        listener,
                        app.into_make_service_with_connect_info::<SocketAddr>(),
                    )
                    .await
                    {
                        error!("UziMesh HTTP server error: {e}");
                    }
                }
                Err(e) => {
                    error!("Failed to bind UziMesh HTTP on {bind_addr}: {e}");
                }
            }
        });

        // Start UDP discovery
        if self.cfg.mesh_discovery_enabled {
            let svc_udp = Arc::clone(self);
            tokio::spawn(async move {
                svc_udp.run_udp_discovery().await;
            });
        }
    }

    async fn run_udp_discovery(self: Arc<Self>) {
        let std_sock = match bind_broadcast_udp(self.cfg.mesh_discovery_port) {
            Ok(s) => s,
            Err(e) => {
                warn!(
                    "Failed to bind UziMesh UDP discovery on :{}: {e}",
                    self.cfg.mesh_discovery_port
                );
                return;
            }
        };
        let _ = std_sock.set_nonblocking(true);
        let Ok(sock) = UdpSocket::from_std(std_sock) else {
            return;
        };
        let sock = Arc::new(sock);
        info!(
            "UziMesh UDP discovery listening on :{}",
            self.cfg.mesh_discovery_port
        );

        // Beacon sender loop
        let svc_beacon = Arc::clone(&self);
        let sock_beacon = Arc::clone(&sock);
        tokio::spawn(async move {
            // Immediate probe + announce
            svc_beacon.broadcast_packet(&sock_beacon, svc_beacon.build_probe_packet()).await;
            svc_beacon.broadcast_packet(&sock_beacon, svc_beacon.build_announce_packet()).await;
            let interval = Duration::from_secs(svc_beacon.cfg.mesh_discovery_interval);
            loop {
                tokio::time::sleep(interval).await;
                svc_beacon.prune_stale_peers().await;
                svc_beacon
                    .broadcast_packet(&sock_beacon, svc_beacon.build_announce_packet())
                    .await;
            }
        });

        // Receiver loop
        let mut buf = [0u8; 4096];
        loop {
            match sock.recv_from(&mut buf).await {
                Ok((len, peer_addr)) => {
                    self.handle_datagram(&buf[..len], peer_addr, &sock).await;
                }
                Err(e) => {
                    debug!("UziMesh UDP recv error: {e}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
    }

    fn build_probe_packet(&self) -> Vec<u8> {
        let mut p = Map::new();
        p.insert("type".into(), Value::String("probe".into()));
        p.insert("node".into(), Value::String(self.cfg.mesh_node_name.clone()));
        sign_discovery_payload(p, &self.cfg.mesh_token)
    }

    fn build_announce_packet(&self) -> Vec<u8> {
        let ips = get_local_lan_ips(&self.allowed_nets);
        let mut p = Map::new();
        p.insert("type".into(), Value::String("announce".into()));
        p.insert("node".into(), Value::String(self.cfg.mesh_node_name.clone()));
        p.insert("port".into(), Value::from(self.cfg.mesh_port));
        p.insert("os".into(), Value::String(std::env::consts::OS.to_string()));
        p.insert("desc".into(), Value::String(self.cfg.mesh_node_desc.clone()));
        p.insert(
            "ips".into(),
            Value::Array(ips.into_iter().map(Value::String).collect()),
        );
        sign_discovery_payload(p, &self.cfg.mesh_token)
    }

    async fn broadcast_packet(&self, sock: &UdpSocket, packet: Vec<u8>) {
        let targets = get_lan_broadcast_targets(None);
        for t in targets {
            let dest = format!("{t}:{}", self.cfg.mesh_discovery_port);
            let _ = sock.send_to(&packet, &dest).await;
        }
    }

    async fn handle_datagram(&self, data: &[u8], sender: SocketAddr, sock: &UdpSocket) {
        if !is_ip_allowed(sender.ip(), &self.allowed_nets) {
            return;
        }
        let Some(payload) = verify_discovery_payload(data, &self.cfg.mesh_token, 60.0, Some(sender.ip())) else {
            return;
        };
        let peer_node = payload
            .get("node")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_lowercase();
        if peer_node.is_empty() || peer_node == self.cfg.mesh_node_name {
            return;
        }
        match payload.get("type").and_then(|v| v.as_str()) {
            Some("probe") => {
                let _ = sock.send_to(&self.build_announce_packet(), sender).await;
            }
            Some("announce") => {
                let port = payload
                    .get("port")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(8765) as u16;
                if port == 0 {
                    return;
                }
                let norm_ip = normalize_ip(sender.ip()).to_string();
                let url = format!("http://{norm_ip}:{port}");
                let info = PeerInfo {
                    name: peer_node.clone(),
                    url: url.clone(),
                    os: payload
                        .get("os")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    desc: payload
                        .get("desc")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    source: "discovered".to_string(),
                    last_seen: now_secs(),
                    ip: Some(norm_ip),
                    port,
                };
                let changed = {
                    let mut map = self.discovered.lock().await;
                    let prev = map.get(&peer_node);
                    let ch = prev.map(|p| p.url != url).unwrap_or(true);
                    map.insert(peer_node.clone(), info);
                    ch
                };
                if changed {
                    info!("UziMesh discovered peer '{}' at {}", peer_node, url);
                }
                self.write_peers_cache().await;
            }
            _ => {}
        }
    }

    async fn prune_stale_peers(&self) {
        let ttl = (self.cfg.mesh_discovery_interval as f64) * 4.5;
        let now = now_secs();
        let removed = {
            let mut map = self.discovered.lock().await;
            let before = map.len();
            map.retain(|_, p| now - p.last_seen <= ttl);
            map.len() != before
        };
        if removed {
            self.write_peers_cache().await;
        }
    }

    async fn get_peers_no_prune(&self) -> HashMap<String, PeerInfo> {
        let mut merged = self.discovered.lock().await.clone();
        merged.remove(&self.cfg.mesh_node_name);

        for (name, sp) in load_static_peers(&self.cfg.mesh_peers_file) {
            if name == self.cfg.mesh_node_name {
                continue;
            }
            if let Some(live) = merged.get_mut(&name) {
                if !sp.url.is_empty() {
                    live.url = sp.url;
                }
                if !sp.os.is_empty() {
                    live.os = sp.os;
                }
                if !sp.desc.is_empty() {
                    live.desc = sp.desc;
                }
                live.source = "static+discovered".to_string();
            } else {
                merged.insert(name, sp);
            }
        }
        merged
    }

    pub async fn get_peers(&self) -> HashMap<String, PeerInfo> {
        self.prune_stale_peers().await;
        self.get_peers_no_prune().await
    }

    async fn write_peers_cache(&self) {
        let peers = self.get_peers_no_prune().await;
        let mut peers_obj = Map::new();
        for (k, v) in peers {
            peers_obj.insert(k, v.to_json());
        }
        let doc = json!({
            "node": self.cfg.mesh_node_name,
            "updated_at": now_secs(),
            "peers": peers_obj,
        });
        if let Some(parent) = self.cfg.mesh_peers_cache_file.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let tmp = self.cfg.mesh_peers_cache_file.with_extension("tmp");
        if let Ok(bytes) = serde_json::to_vec_pretty(&doc) {
            if std::fs::write(&tmp, bytes).is_ok() {
                let _ = std::fs::rename(&tmp, &self.cfg.mesh_peers_cache_file);
            }
        }
    }

    pub async fn list_jobs(&self) -> Vec<MeshJobSummary> {
        let jobs = self.jobs.lock().await;
        let mut out = Vec::new();
        for j in jobs.values() {
            out.push(j.lock().await.summary.clone());
        }
        out.sort_by(|a, b| b.created_at.partial_cmp(&a.created_at).unwrap_or(std::cmp::Ordering::Equal));
        out.truncate(30);
        out
    }

    #[allow(dead_code)]
    pub async fn active_job_count(&self) -> usize {
        let jobs = self.jobs.lock().await;
        let mut count = 0usize;
        for j in jobs.values() {
            let st = j.lock().await;
            if !matches!(
                st.summary.status.as_str(),
                "completed" | "error" | "cancelled"
            ) {
                count += 1;
            }
        }
        count
    }

    #[allow(dead_code)]
    pub async fn cancel_all_active_jobs(&self) -> usize {
        let active_ids: Vec<String> = {
            let jobs = self.jobs.lock().await;
            let mut ids = Vec::new();
            for (id, j) in jobs.iter() {
                let st = j.lock().await;
                if !matches!(
                    st.summary.status.as_str(),
                    "completed" | "error" | "cancelled"
                ) {
                    ids.push(id.clone());
                }
            }
            ids
        };
        let mut cancelled = 0usize;
        for id in active_ids {
            if let Some((true, _)) = self.cancel_job(&id).await {
                cancelled += 1;
            }
        }
        cancelled
    }

    pub async fn cancel_job(&self, job_id: &str) -> Option<(bool, MeshJobSummary)> {
        let job_arc = self.jobs.lock().await.get(job_id).cloned()?;
        let ctrl = {
            let mut j = job_arc.lock().await;
            if matches!(j.summary.status.as_str(), "completed" | "error" | "cancelled") {
                return Some((false, j.summary.clone()));
            }
            j.summary.status = "cancelled".into();
            j.control.mark_cancelled();
            j.control.clone()
        };
        let _ = ctrl.cancel().await;
        let summary = job_arc.lock().await.summary.clone();
        Some((true, summary))
    }

    async fn verify_request(&self, remote: SocketAddr, method: &Method, uri: &Uri, headers: &HeaderMap, body: &[u8]) -> Result<String, (StatusCode, Value)> {
        if !is_ip_allowed(remote.ip(), &self.allowed_nets) {
            warn!("UziMesh rejected disallowed IP: {}", remote.ip());
            return Err((StatusCode::FORBIDDEN, json!({"error": "forbidden_ip"})));
        }
        let path_qs = uri.path_and_query().map(|pq| pq.as_str()).unwrap_or(uri.path());
        let ts = headers.get("X-Mesh-Timestamp").and_then(|v| v.to_str().ok());
        let nonce = headers.get("X-Mesh-Nonce").and_then(|v| v.to_str().ok());
        let sig = headers.get("X-Mesh-Signature").and_then(|v| v.to_str().ok());
        let mut seen = self.seen_nonces.lock().await;
        if !verify_hmac_headers(
            method.as_str(),
            path_qs,
            body,
            ts,
            nonce,
            sig,
            &self.cfg.mesh_token,
            60.0,
            Some(&mut seen),
        ) {
            warn!("UziMesh rejected invalid HMAC from {}", remote.ip());
            return Err((StatusCode::UNAUTHORIZED, json!({"error": "unauthorized"})));
        }
        Ok(nonce.unwrap_or_default().to_string())
    }

    fn signed_json(&self, method: &Method, uri: &Uri, req_nonce: &str, status: StatusCode, val: Value) -> Response {
        let body = serde_json::to_vec(&val).unwrap_or_else(|_| b"{}".to_vec());
        let path_qs = uri.path_and_query().map(|pq| pq.as_str()).unwrap_or(uri.path());
        let sig = build_response_hmac_signature(
            method.as_str(),
            path_qs,
            req_nonce,
            status.as_u16(),
            &body,
            &self.cfg.mesh_token,
        );
        let mut resp = (status, body).into_response();
        resp.headers_mut().insert(
            axum::http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        if let Ok(hv) = HeaderValue::from_str(&sig) {
            resp.headers_mut().insert("X-Mesh-Response-Signature", hv);
        }
        resp
    }

    async fn execute_job(self: Arc<Self>, job_arc: Arc<Mutex<MeshJob>>) {
        let _permit = self.semaphore.acquire().await.ok();
        let (job_id, from_node, prompt, cwd, conv_id, control, done) = {
            let mut j = job_arc.lock().await;
            if j.control.is_cancelled() {
                j.summary.status = "cancelled".into();
                j.summary.finished_at = Some(now_secs());
                j.done.notify_waiters();
                return;
            }
            j.summary.status = "running".into();
            (
                j.summary.job_id.clone(),
                j.summary.from_node.clone(),
                j.summary.prompt.clone(),
                j.summary.cwd.clone(),
                j.summary.conversation_id.clone(),
                j.control.clone(),
                Arc::clone(&j.done),
            )
        };

        // Optional Telegram forum topic notification
        let mut notify_chat = self.cfg.mesh_notify_chat_id.or(self.cfg.forum_group_id);
        let mut notify_tid: Option<i64> = None;
        let mut status_mid: Option<i64> = None;

        if self.cfg.mesh_notify_telegram {
            if let (Some(tg), Some(chat_id)) = (&self.tg, notify_chat) {
                if self.cfg.forum_group_id == Some(chat_id) {
                    if let Some(existing_cid) = conv_id.as_deref().filter(|s| !s.is_empty()) {
                        if let Some(existing_tid) =
                            self.sessions.find_topic_for_conversation(existing_cid).await
                        {
                            notify_tid = Some(existing_tid);
                            job_arc.lock().await.forum_topic_id = notify_tid;
                        }
                    }
                    if notify_tid.is_none() {
                        let from_abbr = abbreviate_node_name(&from_node, None);
                        let to_abbr = abbreviate_node_name(
                            &self.cfg.mesh_node_name,
                            Some(&self.cfg.topic_name_prefix),
                        );
                        let title = format!(
                            "[{from_abbr}->{to_abbr}] {}",
                            crate::formatters::truncate_chars(&prompt.replace('\n', " "), 60)
                        );
                        if let Ok(topic) = tg
                            .create_forum_topic(chat_id, &title, Some(FORUM_TOPIC_ICON_AI))
                            .await
                        {
                            notify_tid = Some(topic.message_thread_id);
                            job_arc.lock().await.forum_topic_id = notify_tid;
                            let _ = self.sessions.claim_topic(chat_id, topic.message_thread_id).await;
                        }
                    }
                }
                let prompt_msg = format!(
                    "🕸️ **UziMesh Job `{job_id}`** (de `{from_node}`)\n\n👤 **Prompt:**\n{}",
                    crate::formatters::truncate_chars(&prompt, 3200)
                );
                let _ = tg.safe_send(chat_id, &prompt_msg, notify_tid, None).await;

                let kb = json!({
                    "inline_keyboard": [[{
                        "text": "⏹️ Cancelar Job Mesh",
                        "callback_data": format!("mesh_cancel_job:{job_id}")
                    }]]
                });
                let status_text = format!("⏳ _Executando UziMesh Job `{job_id}`..._");
                if let Ok(sent) = tg
                    .safe_send_silent(chat_id, &status_text, notify_tid, Some(kb))
                    .await
                {
                    status_mid = Some(sent.message_id);
                }
            } else {
                notify_chat = None;
            }
        }

        let harness = self.harnesses.get_or_default(self.harnesses.default_id());
        let res = harness
            .run(
                RunRequest {
                    prompt,
                    conversation_id: conv_id,
                    cwd: cwd.unwrap_or_else(|| self.cfg.default_workspace.clone()),
                    autopilot: self.cfg.autopilot_default,
                    mode: self.cfg.default_mode.clone(),
                    model: self.cfg.default_model.clone(),
                    effort: self.cfg.default_effort.clone(),
                },
                control,
                None,
            )
            .await;

        let final_cid = res.conversation_id.clone();
        {
            let mut j = job_arc.lock().await;
            j.summary.conversation_id = final_cid.clone();
            j.summary.response = res.response.clone();
            j.summary.error = res.error.clone();
            j.summary.status = match res.status.as_str() {
                "SUCCESS" => "completed".into(),
                "CANCELLED" => "cancelled".into(),
                _ => "error".into(),
            };
            j.summary.finished_at = Some(now_secs());
        }

        // Bind session continuity if a forum topic was created
        if let (Some(chat_id), Some(tid), Some(cid)) = (notify_chat, notify_tid, final_cid) {
            let sess = self.sessions.get_session(chat_id, Some(tid)).await;
            {
                let mut st = sess.state.lock().await;
                st.conversation_id = Some(cid);
                st.forum_topic_id = Some(tid);
            }
            self.sessions.save_handle(&sess).await;
        }

        if let (Some(tg), Some(chat_id)) = (&self.tg, notify_chat) {
            let text = if res.status == "ERROR" {
                format!(
                    "❌ **UziMesh Job `{job_id}` falhou:** `{}`",
                    res.error.unwrap_or_else(|| "error".into())
                )
            } else if res.status == "CANCELLED" {
                format!("⏹️ **UziMesh Job `{job_id}` cancelado.**")
            } else if res.response.trim().is_empty() {
                format!("✅ **UziMesh Job `{job_id}` concluído.**")
            } else {
                res.response.clone()
            };
            let chunks = split_message(&text, TELEGRAM_MAX_LENGTH);
            if let Some(first) = chunks.first() {
                let mut edited = false;
                if let Some(mid) = status_mid {
                    match tg.safe_edit(chat_id, mid, first, None).await {
                        Ok(()) => edited = true,
                        Err(e) => warn!("Mesh job {job_id} safe_edit failed for msg {mid}: {e}"),
                    }
                }
                if !edited {
                    if let Err(e) = tg.safe_send(chat_id, first, notify_tid, None).await {
                        warn!("Mesh job {job_id} fallback safe_send failed: {e}");
                    }
                    if let Some(mid) = status_mid {
                        tg.clear_reply_markup(chat_id, mid).await;
                    }
                }
                for chunk in chunks.iter().skip(1) {
                    let _ = tg.safe_send(chat_id, chunk, notify_tid, None).await;
                }
            }
        }

        done.notify_waiters();
    }
}

async fn handle_health(
    State(svc): State<Arc<MeshService>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let nonce = match svc.verify_request(addr, &method, &uri, &headers, &[]).await {
        Ok(n) => n,
        Err((st, v)) => return (st, axum::Json(v)).into_response(),
    };
    let jobs = svc.list_jobs().await;
    let active = jobs.iter().filter(|j| j.status == "running").count();
    let payload = json!({
        "status": "ok",
        "node": svc.cfg.mesh_node_name,
        "os": std::env::consts::OS,
        "desc": svc.cfg.mesh_node_desc,
        "port": svc.cfg.mesh_port,
        "uptime_seconds": ((now_secs() - svc.started_at).max(0.0) * 10.0).round() / 10.0,
        "active_jobs": active,
        "max_hops": svc.cfg.mesh_max_hops,
    });
    svc.signed_json(&method, &uri, &nonce, StatusCode::OK, payload)
}

async fn handle_peers(
    State(svc): State<Arc<MeshService>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let nonce = match svc.verify_request(addr, &method, &uri, &headers, &[]).await {
        Ok(n) => n,
        Err((st, v)) => return (st, axum::Json(v)).into_response(),
    };
    let peers = svc.get_peers().await;
    let mut map = Map::new();
    for (k, v) in peers {
        map.insert(k, v.to_json());
    }
    svc.signed_json(
        &method,
        &uri,
        &nonce,
        StatusCode::OK,
        json!({"node": svc.cfg.mesh_node_name, "peers": map}),
    )
}

async fn handle_list_tasks(
    State(svc): State<Arc<MeshService>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let nonce = match svc.verify_request(addr, &method, &uri, &headers, &[]).await {
        Ok(n) => n,
        Err((st, v)) => return (st, axum::Json(v)).into_response(),
    };
    let tasks = svc.list_jobs().await;
    svc.signed_json(
        &method,
        &uri,
        &nonce,
        StatusCode::OK,
        json!({"node": svc.cfg.mesh_node_name, "tasks": tasks}),
    )
}

async fn handle_create_task(
    State(svc): State<Arc<MeshService>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let nonce = match svc.verify_request(addr, &method, &uri, &headers, &body).await {
        Ok(n) => n,
        Err((st, v)) => return (st, axum::Json(v)).into_response(),
    };
    let Ok(val) = serde_json::from_slice::<Value>(&body) else {
        return svc.signed_json(
            &method,
            &uri,
            &nonce,
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid_json"}),
        );
    };
    let prompt = val
        .get("prompt")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if prompt.is_empty() {
        return svc.signed_json(
            &method,
            &uri,
            &nonce,
            StatusCode::BAD_REQUEST,
            json!({"error": "prompt_required"}),
        );
    }
    let from_node = val
        .get("from_node")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .trim()
        .to_lowercase();
    let hop = val.get("hop").and_then(|v| v.as_u64()).unwrap_or(1).max(1) as u32;
    let req_max_hops = val
        .get("max_hops")
        .and_then(|v| v.as_u64())
        .unwrap_or(svc.cfg.mesh_max_hops as u64) as u32;
    let effective_max = req_max_hops.clamp(1, svc.cfg.mesh_max_hops);
    if hop > effective_max {
        return svc.signed_json(
            &method,
            &uri,
            &nonce,
            StatusCode::BAD_REQUEST,
            json!({
                "error": "hop_limit_exceeded",
                "message": format!("Loop protection: hop {hop} exceeds max_hops {effective_max}.")
            }),
        );
    }

    let wait_secs = val
        .get("wait_seconds")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0)
        .clamp(0.0, 30.0);

    let job_id = Uuid::new_v4().simple().to_string()[..8].to_string();
    let done = Arc::new(Notify::new());
    let job = Arc::new(Mutex::new(MeshJob {
        summary: MeshJobSummary {
            job_id: job_id.clone(),
            node: svc.cfg.mesh_node_name.clone(),
            from_node,
            prompt,
            status: "queued".into(),
            hop,
            max_hops: effective_max,
            cwd: val
                .get("cwd")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            conversation_id: val
                .get("conversation_id")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            response: String::new(),
            error: None,
            created_at: now_secs(),
            finished_at: None,
        },
        control: RunControl::new(),
        done: Arc::clone(&done),
        forum_topic_id: None,
    }));

    svc.jobs.lock().await.insert(job_id, Arc::clone(&job));

    let svc_exec = Arc::clone(&svc);
    let job_exec = Arc::clone(&job);
    tokio::spawn(async move {
        svc_exec.execute_job(job_exec).await;
    });

    if wait_secs > 0.0 {
        let _ = timeout(Duration::from_secs_f64(wait_secs), done.notified()).await;
    }

    let summary = job.lock().await.summary.clone();
    let code = if matches!(summary.status.as_str(), "completed" | "error" | "cancelled") {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    };
    svc.signed_json(
        &method,
        &uri,
        &nonce,
        code,
        serde_json::to_value(summary).unwrap_or_default(),
    )
}

async fn handle_get_task(
    State(svc): State<Arc<MeshService>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Path(job_id): Path<String>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let nonce = match svc.verify_request(addr, &method, &uri, &headers, &[]).await {
        Ok(n) => n,
        Err((st, v)) => return (st, axum::Json(v)).into_response(),
    };
    let Some(job_arc) = svc.jobs.lock().await.get(job_id.trim()).cloned() else {
        return svc.signed_json(
            &method,
            &uri,
            &nonce,
            StatusCode::NOT_FOUND,
            json!({"error": "not_found"}),
        );
    };
    let summary = job_arc.lock().await.summary.clone();
    svc.signed_json(
        &method,
        &uri,
        &nonce,
        StatusCode::OK,
        serde_json::to_value(summary).unwrap_or_default(),
    )
}

async fn handle_cancel_task(
    State(svc): State<Arc<MeshService>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Path(job_id): Path<String>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let nonce = match svc.verify_request(addr, &method, &uri, &headers, &[]).await {
        Ok(n) => n,
        Err((st, v)) => return (st, axum::Json(v)).into_response(),
    };
    let Some((cancelled, summary)) = svc.cancel_job(job_id.trim()).await else {
        return svc.signed_json(
            &method,
            &uri,
            &nonce,
            StatusCode::NOT_FOUND,
            json!({"error": "not_found"}),
        );
    };
    svc.signed_json(
        &method,
        &uri,
        &nonce,
        StatusCode::OK,
        json!({"cancelled": cancelled, "job": summary}),
    )
}
