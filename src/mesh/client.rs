use crate::config::Config;
use crate::mesh::crypto::{
    PeerInfo, build_hmac_headers, load_static_peers, verify_response_hmac,
};
use anyhow::{Context, Result, bail};
use reqwest::Client;
use serde_json::Value;
use std::collections::HashMap;
use std::time::{Duration, Instant};

pub fn load_known_peers(cfg: &Config) -> HashMap<String, PeerInfo> {
    let mut peers = HashMap::new();
    // 1. Read cache file written by daemon
    if let Ok(raw) = std::fs::read_to_string(&cfg.mesh_peers_cache_file) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            if let Some(obj) = v.get("peers").and_then(|p| p.as_object()) {
                for (name, pval) in obj {
                    if let Ok(p) = serde_json::from_value::<PeerInfo>(pval.clone()) {
                        peers.insert(name.to_lowercase(), p);
                    }
                }
            }
        }
    }
    // 2. Merge static peers
    for (name, sp) in load_static_peers(&cfg.mesh_peers_file) {
        peers.entry(name).or_insert(sp);
    }
    peers.remove(&cfg.mesh_node_name);
    peers
}

pub async fn signed_mesh_request(
    client: &Client,
    base_url: &str,
    method: &str,
    path_qs: &str,
    body: Option<&[u8]>,
    token: &str,
    timeout_secs: u64,
) -> Result<(u16, Value)> {
    let body_bytes = body.unwrap_or(&[]);
    let headers = build_hmac_headers(method, path_qs, body_bytes, token, None, None);
    let req_nonce = headers[1].1.clone();
    let url = format!("{}{}", base_url.trim_end_matches('/'), path_qs);

    let mut req = match method.to_uppercase().as_str() {
        "POST" => client.post(&url),
        "DELETE" => client.delete(&url),
        _ => client.get(&url),
    };
    req = req.timeout(Duration::from_secs(timeout_secs));
    for (k, v) in headers {
        req = req.header(k, v);
    }
    if body.is_some() {
        req = req
            .header("Content-Type", "application/json")
            .body(body_bytes.to_vec());
    }

    let resp = req
        .send()
        .await
        .with_context(|| format!("Mesh request to {url} failed"))?;
    let status = resp.status().as_u16();
    let resp_sig = resp
        .headers()
        .get("X-Mesh-Response-Signature")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let resp_bytes = resp.bytes().await?;

    if status < 400
        && !verify_response_hmac(
            method,
            path_qs,
            &req_nonce,
            status,
            &resp_bytes,
            resp_sig.as_deref(),
            token,
        )
    {
        bail!("Invalid HMAC response signature from peer {base_url}");
    }

    let parsed: Value = serde_json::from_slice(&resp_bytes).unwrap_or_else(|_| {
        serde_json::json!({ "raw": String::from_utf8_lossy(&resp_bytes).to_string() })
    });
    Ok((status, parsed))
}

pub async fn check_peer_health(cfg: &Config, peer: &PeerInfo) -> (bool, Value) {
    let client = Client::new();
    match signed_mesh_request(&client, &peer.url, "GET", "/v1/health", None, &cfg.mesh_token, 4)
        .await
    {
        Ok((200, val)) => (true, val),
        Ok((code, val)) => (false, serde_json::json!({"status_code": code, "body": val})),
        Err(e) => (false, serde_json::json!({"error": e.to_string()})),
    }
}

pub async fn ask_peer(
    cfg: &Config,
    peer_name: &str,
    prompt: &str,
    cwd: Option<&str>,
    conversation_id: Option<&str>,
    timeout_secs: u64,
) -> Result<Value> {
    let peers = load_known_peers(cfg);
    let key = peer_name.trim().to_lowercase();
    let Some(peer) = peers.get(&key) else {
        let avail: Vec<String> = peers.keys().cloned().collect();
        bail!(
            "Peer '{}' not found. Available peers: {}",
            peer_name,
            if avail.is_empty() {
                "(none)".to_string()
            } else {
                avail.join(", ")
            }
        );
    };

    let client = Client::new();
    let mut payload = serde_json::json!({
        "prompt": prompt,
        "from_node": cfg.mesh_node_name,
        "hop": 1,
        "max_hops": cfg.mesh_max_hops,
        "wait_seconds": 5,
    });
    if let Some(c) = cwd {
        payload["cwd"] = Value::String(c.to_string());
    }
    if let Some(cid) = conversation_id {
        payload["conversation_id"] = Value::String(cid.to_string());
    }

    let body = serde_json::to_vec(&payload)?;
    let (status, mut job_val) = signed_mesh_request(
        &client,
        &peer.url,
        "POST",
        "/v1/tasks",
        Some(&body),
        &cfg.mesh_token,
        35,
    )
    .await?;

    if status >= 400 {
        bail!("Peer returned HTTP {status}: {job_val}");
    }

    let job_id = job_val
        .get("job_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    poll_peer_job(
        &client,
        &peer.url,
        peer_name,
        &job_id,
        Some(job_val),
        &cfg.mesh_token,
        timeout_secs,
    )
    .await
}

pub async fn wait_peer_job(
    cfg: &Config,
    peer_name: &str,
    job_id: &str,
    timeout_secs: u64,
) -> Result<Value> {
    let peers = load_known_peers(cfg);
    let key = peer_name.trim().to_lowercase();
    let Some(peer) = peers.get(&key) else {
        bail!("Peer '{}' not found", peer_name);
    };
    let client = Client::new();
    poll_peer_job(
        &client,
        &peer.url,
        peer_name,
        job_id,
        None,
        &cfg.mesh_token,
        timeout_secs,
    )
    .await
}

async fn poll_peer_job(
    client: &Client,
    base_url: &str,
    peer_name: &str,
    job_id: &str,
    initial_val: Option<Value>,
    token: &str,
    timeout_secs: u64,
) -> Result<Value> {
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let path = format!("/v1/tasks/{job_id}");

    let mut job_val = match initial_val {
        Some(v) => v,
        None => {
            let (st, v) =
                signed_mesh_request(client, base_url, "GET", &path, None, token, 15).await?;
            if st >= 400 {
                bail!("Polling mesh job {job_id} failed with HTTP {st}: {v}");
            }
            v
        }
    };

    while matches!(
        job_val.get("status").and_then(|v| v.as_str()),
        Some("queued" | "running")
    ) {
        if Instant::now() >= deadline {
            bail!(
                "Timed out waiting for mesh job {job_id} on {peer_name} (resume with: uziclaw mesh wait --to {peer_name} --job-id {job_id})"
            );
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        let (st, v) =
            signed_mesh_request(client, base_url, "GET", &path, None, token, 15).await?;
        if st >= 400 {
            bail!("Polling mesh job {job_id} failed with HTTP {st}: {v}");
        }
        job_val = v;
    }

    Ok(job_val)
}

pub async fn cancel_peer_job(cfg: &Config, peer_name: &str, job_id: &str) -> Result<Value> {
    let peers = load_known_peers(cfg);
    let key = peer_name.trim().to_lowercase();
    let Some(peer) = peers.get(&key) else {
        bail!("Peer '{}' not found", peer_name);
    };
    let client = Client::new();
    let path = format!("/v1/tasks/{job_id}/cancel");
    let (_, val) =
        signed_mesh_request(&client, &peer.url, "POST", &path, None, &cfg.mesh_token, 10).await?;
    Ok(val)
}
