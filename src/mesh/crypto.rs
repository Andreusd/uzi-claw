use hmac::{Hmac, Mac};
use ipnet::IpNet;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

type HmacSha256 = Hmac<Sha256>;
pub const DISCOVERY_VERSION: u32 = 1;

pub fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn parse_allowed_subnets(subnets: &[String]) -> Vec<IpNet> {
    subnets
        .iter()
        .filter_map(|s| {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            trimmed.parse::<IpNet>().ok().or_else(|| {
                trimmed
                    .parse::<IpAddr>()
                    .ok()
                    .map(|ip| match ip {
                        IpAddr::V4(v4) => IpNet::V4(ipnet::Ipv4Net::new(v4, 32).unwrap()),
                        IpAddr::V6(v6) => IpNet::V6(ipnet::Ipv6Net::new(v6, 128).unwrap()),
                    })
            })
        })
        .collect()
}

pub fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    }
}

pub fn normalize_ip_str(raw: &str) -> Option<String> {
    let cleaned = raw.trim().split('%').next()?.trim();
    let addr: IpAddr = cleaned.parse().ok()?;
    Some(normalize_ip(addr).to_string())
}

pub fn is_ip_allowed(remote_ip: IpAddr, allowed: &[IpNet]) -> bool {
    if allowed.is_empty() {
        return false;
    }
    let norm = normalize_ip(remote_ip);
    allowed.iter().any(|net| net.contains(&norm))
}

fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    hex::encode(h.finalize())
}

fn hmac_sha256_hex(token: &str, data: &[u8]) -> String {
    let mut mac =
        HmacSha256::new_from_slice(token.as_bytes()).expect("HMAC accepts any key length");
    mac.update(data);
    hex::encode(mac.finalize().into_bytes())
}

fn ct_eq_hex(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.bytes().zip(b.bytes()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn random_nonce_hex() -> String {
    let mut bytes = [0u8; 8];
    let _ = getrandom::getrandom(&mut bytes);
    hex::encode(bytes)
}

pub fn build_hmac_headers(
    method: &str,
    path_qs: &str,
    body: &[u8],
    token: &str,
    timestamp: Option<i64>,
    nonce: Option<&str>,
) -> Vec<(String, String)> {
    let ts = timestamp
        .unwrap_or_else(|| now_secs() as i64)
        .to_string();
    let nc = nonce
        .map(|s| s.to_string())
        .unwrap_or_else(random_nonce_hex);
    let body_hash = sha256_hex(body);
    let canonical = format!(
        "{}\n{}\n{}\n{}\n{}",
        method.to_uppercase(),
        path_qs,
        ts,
        nc,
        body_hash
    );
    let sig = hmac_sha256_hex(token, canonical.as_bytes());
    vec![
        ("X-Mesh-Timestamp".to_string(), ts),
        ("X-Mesh-Nonce".to_string(), nc),
        ("X-Mesh-Signature".to_string(), sig),
    ]
}

#[allow(clippy::too_many_arguments)]
pub fn verify_hmac_headers(
    method: &str,
    path_qs: &str,
    body: &[u8],
    ts_raw: Option<&str>,
    nonce: Option<&str>,
    supplied_sig: Option<&str>,
    expected_token: &str,
    max_clock_skew: f64,
    seen_nonces: Option<&mut HashMap<String, f64>>,
) -> bool {
    if expected_token.is_empty() {
        return false;
    }
    let (Some(ts_raw), Some(nonce), Some(supplied_sig)) = (ts_raw, nonce, supplied_sig) else {
        return false;
    };
    if !(8..=64).contains(&nonce.len()) {
        return false;
    }
    let Ok(ts_val) = ts_raw.parse::<f64>() else {
        return false;
    };
    let now = now_secs();
    if (now - ts_val).abs() > max_clock_skew {
        return false;
    }
    let body_hash = sha256_hex(body);
    let canonical = format!(
        "{}\n{}\n{}\n{}\n{}",
        method.to_uppercase(),
        path_qs,
        ts_raw,
        nonce,
        body_hash
    );
    let expected_sig = hmac_sha256_hex(expected_token, canonical.as_bytes());
    if !ct_eq_hex(supplied_sig, &expected_sig) {
        return false;
    }

    if let Some(nonces) = seen_nonces {
        nonces.retain(|_, seen_at| now - *seen_at <= max_clock_skew * 2.0);
        if nonces.contains_key(nonce) {
            return false;
        }
        nonces.insert(nonce.to_string(), now);
    }
    true
}

pub fn build_response_hmac_signature(
    method: &str,
    path_qs: &str,
    req_nonce: &str,
    status_code: u16,
    body: &[u8],
    token: &str,
) -> String {
    let body_hash = sha256_hex(body);
    let canonical = format!(
        "RESP\n{}\n{}\n{}\n{}\n{}",
        method.to_uppercase(),
        path_qs,
        req_nonce,
        status_code,
        body_hash
    );
    hmac_sha256_hex(token, canonical.as_bytes())
}

pub fn verify_response_hmac(
    method: &str,
    path_qs: &str,
    req_nonce: &str,
    status_code: u16,
    body: &[u8],
    supplied_sig: Option<&str>,
    expected_token: &str,
) -> bool {
    if expected_token.is_empty() || req_nonce.is_empty() {
        return false;
    }
    let Some(sig) = supplied_sig else {
        return false;
    };
    let expected =
        build_response_hmac_signature(method, path_qs, req_nonce, status_code, body, expected_token);
    ct_eq_hex(sig, &expected)
}

/// Canonical JSON serialization matching Python `json.dumps(body, sort_keys=True, separators=(",", ":"), ensure_ascii=False)`.
pub fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut sorted: BTreeMap<&String, &Value> = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k, v);
            }
            let parts: Vec<String> = sorted
                .into_iter()
                .map(|(k, v)| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(k).unwrap_or_default(),
                        canonical_json(v)
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        Value::Array(arr) => {
            let parts: Vec<String> = arr.iter().map(canonical_json).collect();
            format!("[{}]", parts.join(","))
        }
        other => serde_json::to_string(other).unwrap_or_else(|_| "null".to_string()),
    }
}

pub fn sign_discovery_payload(mut payload: Map<String, Value>, token: &str) -> Vec<u8> {
    payload
        .entry("v".to_string())
        .or_insert_with(|| Value::from(DISCOVERY_VERSION));
    payload
        .entry("ts".to_string())
        .or_insert_with(|| Value::from(now_secs() as i64));
    let body_val = Value::Object(payload);
    let canonical = canonical_json(&body_val);
    let sig = hmac_sha256_hex(token, canonical.as_bytes());
    let mut envelope = Map::new();
    envelope.insert("payload".to_string(), body_val);
    envelope.insert("sig".to_string(), Value::String(sig));
    serde_json::to_vec(&Value::Object(envelope)).unwrap_or_default()
}

pub fn verify_discovery_payload(
    raw: &[u8],
    token: &str,
    max_clock_skew: f64,
    sender_ip: Option<IpAddr>,
) -> Option<Map<String, Value>> {
    if token.is_empty() || raw.is_empty() || raw.len() > 4096 {
        return None;
    }
    let envelope: Value = serde_json::from_slice(raw).ok()?;
    let payload_val = envelope.get("payload")?;
    let payload_obj = payload_val.as_object()?;
    let sig = envelope.get("sig")?.as_str()?;

    let canonical = canonical_json(payload_val);
    let expected = hmac_sha256_hex(token, canonical.as_bytes());
    if !ct_eq_hex(sig, &expected) {
        return None;
    }

    let ts = payload_obj.get("ts")?.as_f64()?;
    if (now_secs() - ts).abs() > max_clock_skew {
        return None;
    }

    if let Some(sip) = sender_ip {
        if payload_obj.get("type").and_then(|v| v.as_str()) == Some("announce") {
            let norm_sender = normalize_ip(sip).to_string();
            let raw_ips = payload_obj.get("ips")?.as_array()?;
            if raw_ips.is_empty() {
                return None;
            }
            let declared: HashSet<String> = raw_ips
                .iter()
                .filter_map(|v| v.as_str().and_then(normalize_ip_str))
                .collect();
            if !declared.contains(&norm_sender) {
                return None;
            }
        }
    }

    Some(payload_obj.clone())
}

pub fn get_primary_lan_ip() -> Option<String> {
    crate::tls::detect_lan_ip()
}

pub fn get_local_lan_ips(allowed: &[IpNet]) -> Vec<String> {
    let mut set = HashSet::new();
    if let Some(ip) = get_primary_lan_ip() {
        set.insert(ip);
    }
    // Check /proc/net/fib_trie or simple primary IP fallback
    let mut res: Vec<String> = set
        .into_iter()
        .filter(|s| {
            s.parse::<IpAddr>()
                .map(|a| {
                    !a.is_loopback()
                        && !a.is_unspecified()
                        && (allowed.is_empty() || is_ip_allowed(a, allowed))
                })
                .unwrap_or(false)
        })
        .collect();
    res.sort();
    res
}

pub fn get_lan_broadcast_targets(primary_ip: Option<&str>) -> Vec<String> {
    let mut targets = vec!["255.255.255.255".to_string()];
    let owned = primary_ip
        .map(|s| s.to_string())
        .or_else(get_primary_lan_ip);
    if let Some(ip_str) = owned {
        if let Ok(v4) = ip_str.parse::<Ipv4Addr>() {
            let oct = v4.octets();
            let bcast = Ipv4Addr::new(oct[0], oct[1], oct[2], 255).to_string();
            if !targets.contains(&bcast) {
                targets.push(bcast);
            }
        }
    }
    targets
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerInfo {
    pub name: String,
    pub url: String,
    pub os: String,
    pub desc: String,
    pub source: String,
    pub last_seen: f64,
    pub ip: Option<String>,
    pub port: u16,
}

impl PeerInfo {
    pub fn to_json(&self) -> Value {
        let age = if self.last_seen > 0.0 {
            Some(((now_secs() - self.last_seen).max(0.0) * 10.0).round() / 10.0)
        } else {
            None
        };
        serde_json::json!({
            "name": self.name,
            "url": self.url,
            "os": self.os,
            "desc": self.desc,
            "source": self.source,
            "last_seen": self.last_seen,
            "online_age_seconds": age,
            "ip": self.ip,
            "port": self.port,
        })
    }
}

pub fn load_static_peers(path: &Path) -> HashMap<String, PeerInfo> {
    let mut out = HashMap::new();
    let Ok(raw) = std::fs::read_to_string(path) else {
        return out;
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) else {
        return out;
    };
    for (name, val) in map {
        let Some(obj) = val.as_object() else {
            continue;
        };
        let url = obj
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .trim_end_matches('/')
            .to_string();
        if url.is_empty() {
            continue;
        }
        let norm = name.trim().to_lowercase();
        if norm.is_empty() {
            continue;
        }
        out.insert(
            norm.clone(),
            PeerInfo {
                name: norm,
                url,
                os: obj
                    .get("os")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string(),
                desc: obj
                    .get("desc")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string(),
                source: "static".to_string(),
                last_seen: 0.0,
                ip: None,
                port: 8765,
            },
        );
    }
    out
}

pub fn bind_broadcast_udp(port: u16) -> std::io::Result<UdpSocket> {
    let sock = UdpSocket::bind(("0.0.0.0", port))?;
    sock.set_broadcast(true)?;
    Ok(sock)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_request_and_response_roundtrip() {
        let token = "super-secret-mesh-token";
        let body = br#"{"prompt":"hi"}"#;
        let headers = build_hmac_headers("POST", "/v1/tasks", body, token, None, None);
        let ts = headers[0].1.as_str();
        let nonce = headers[1].1.as_str();
        let sig = headers[2].1.as_str();
        let mut seen = HashMap::new();

        assert!(verify_hmac_headers(
            "POST",
            "/v1/tasks",
            body,
            Some(ts),
            Some(nonce),
            Some(sig),
            token,
            60.0,
            Some(&mut seen)
        ));
        // Replay rejected
        assert!(!verify_hmac_headers(
            "POST",
            "/v1/tasks",
            body,
            Some(ts),
            Some(nonce),
            Some(sig),
            token,
            60.0,
            Some(&mut seen)
        ));

        let resp_body = br#"{"status":"ok"}"#;
        let rsig = build_response_hmac_signature("POST", "/v1/tasks", nonce, 200, resp_body, token);
        assert!(verify_response_hmac(
            "POST",
            "/v1/tasks",
            nonce,
            200,
            resp_body,
            Some(&rsig),
            token
        ));
    }

    #[test]
    fn discovery_packet_sign_and_verify() {
        let token = "mesh-tok";
        let mut p = Map::new();
        p.insert("type".into(), Value::String("announce".into()));
        p.insert("node".into(), Value::String("andreusd-fedora".into()));
        p.insert("port".into(), Value::from(8765));
        p.insert(
            "ips".into(),
            Value::Array(vec![Value::String("192.168.0.30".into())]),
        );
        let pkt = sign_discovery_payload(p, token);
        let ok = verify_discovery_payload(
            &pkt,
            token,
            60.0,
            Some("192.168.0.30".parse().unwrap()),
        );
        assert!(ok.is_some());
        let bad_ip = verify_discovery_payload(
            &pkt,
            token,
            60.0,
            Some("192.168.0.99".parse().unwrap()),
        );
        assert!(bad_ip.is_none());
    }
}
