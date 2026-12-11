"""Lightweight stdlib-only HMAC signing, IP allowlisting, UDP discovery, and peer helpers for UziMesh."""

from __future__ import annotations

import hashlib
import hmac
import ipaddress
import json
import logging
import secrets
import socket
import struct
import sys
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Optional

logger = logging.getLogger(__name__)

NetworkType = ipaddress.IPv4Network | ipaddress.IPv6Network
DISCOVERY_VERSION = 1

# mtime cache for static mesh_peers.json: path -> (mtime, parsed_peers)
_STATIC_PEERS_CACHE: dict[Path, tuple[float, dict[str, "PeerInfo"]]] = {}


def parse_allowed_subnets(subnets: list[str]) -> list[NetworkType]:
    """Parse CIDR strings into ip_network objects, ignoring invalid entries."""
    parsed: list[NetworkType] = []
    for raw in subnets:
        entry = (raw or "").strip()
        if not entry:
            continue
        try:
            parsed.append(ipaddress.ip_network(entry, strict=False))
        except ValueError:
            logger.warning("Ignoring invalid MESH_ALLOWED_SUBNETS entry: %r", entry)
    return parsed


def normalize_ip_str(raw_ip: Optional[str]) -> Optional[str]:
    """Normalize an IP string (strip %zone, unwrap IPv4-mapped IPv6) or return None if invalid."""
    if not raw_ip or not isinstance(raw_ip, str):
        return None
    cleaned = raw_ip.strip().split("%", 1)[0]
    if not cleaned:
        return None
    try:
        addr = ipaddress.ip_address(cleaned)
        if isinstance(addr, ipaddress.IPv6Address) and addr.ipv4_mapped:
            addr = addr.ipv4_mapped
        return str(addr)
    except ValueError:
        return None


def is_ip_allowed(remote_ip: Optional[str], allowed_networks: list[NetworkType]) -> bool:
    """Return True if remote_ip falls inside at least one allowed subnet."""
    norm = normalize_ip_str(remote_ip)
    if not norm or not allowed_networks:
        return False
    addr = ipaddress.ip_address(norm)
    return any(addr in net for net in allowed_networks)


def build_hmac_headers(
    method: str,
    path_qs: str,
    body: bytes = b"",
    token: str = "",
    timestamp: Optional[int] = None,
    nonce: Optional[str] = None,
) -> dict[str, str]:
    """Build per-request HMAC-SHA256 auth headers so MESH_TOKEN never travels over the network."""
    ts = str(int(time.time()) if timestamp is None else int(timestamp))
    nc = nonce if nonce is not None else secrets.token_hex(8)
    body_hash = hashlib.sha256(body).hexdigest()
    canonical = f"{method.upper()}\n{path_qs}\n{ts}\n{nc}\n{body_hash}".encode("utf-8")
    sig = hmac.new(token.encode("utf-8"), canonical, hashlib.sha256).hexdigest()
    return {
        "X-Mesh-Timestamp": ts,
        "X-Mesh-Nonce": nc,
        "X-Mesh-Signature": sig,
    }


def verify_hmac_headers(
    method: str,
    path_qs: str,
    body: bytes,
    headers: Any,
    expected_token: str,
    max_clock_skew: float = 60.0,
    seen_nonces: Optional[dict[str, float]] = None,
) -> bool:
    """Verify per-request HMAC-SHA256 signature, timestamp window, and nonce replay protection."""
    if not expected_token or not headers:
        return False

    ts_raw = headers.get("X-Mesh-Timestamp")
    nonce = headers.get("X-Mesh-Nonce")
    supplied_sig = headers.get("X-Mesh-Signature")
    if not ts_raw or not nonce or not supplied_sig:
        return False
    if not (8 <= len(nonce) <= 64):
        return False

    try:
        ts_val = float(ts_raw)
    except (TypeError, ValueError):
        return False

    now = time.time()
    if abs(now - ts_val) > max_clock_skew:
        return False

    body_hash = hashlib.sha256(body).hexdigest()
    canonical = f"{method.upper()}\n{path_qs}\n{ts_raw}\n{nonce}\n{body_hash}".encode("utf-8")
    expected_sig = hmac.new(expected_token.encode("utf-8"), canonical, hashlib.sha256).hexdigest()
    if not hmac.compare_digest(supplied_sig, expected_sig):
        return False

    if seen_nonces is not None:
        expired = [k for k, seen_at in seen_nonces.items() if now - seen_at > max_clock_skew * 2]
        for k in expired:
            seen_nonces.pop(k, None)
        if nonce in seen_nonces:
            return False
        seen_nonces[nonce] = now

    return True


def build_response_hmac_signature(
    method: str,
    path_qs: str,
    req_nonce: str,
    status_code: int,
    body: bytes = b"",
    token: str = "",
) -> str:
    """Build HMAC-SHA256 signature for an HTTP response bound to the client's request nonce."""
    body_hash = hashlib.sha256(body).hexdigest()
    canonical = (
        f"RESP\n{method.upper()}\n{path_qs}\n{req_nonce}\n{int(status_code)}\n{body_hash}"
    ).encode("utf-8")
    return hmac.new(token.encode("utf-8"), canonical, hashlib.sha256).hexdigest()


def verify_response_hmac_headers(
    method: str,
    path_qs: str,
    req_nonce: str,
    status_code: int,
    body: bytes,
    headers: Any,
    expected_token: str,
) -> bool:
    """Verify server response HMAC-SHA256 signature bound to the request nonce."""
    if not expected_token or not req_nonce or not headers:
        return False
    supplied_sig = headers.get("X-Mesh-Response-Signature")
    if not supplied_sig or not isinstance(supplied_sig, str):
        return False
    expected_sig = build_response_hmac_signature(
        method=method,
        path_qs=path_qs,
        req_nonce=req_nonce,
        status_code=status_code,
        body=body,
        token=expected_token,
    )
    return hmac.compare_digest(supplied_sig, expected_sig)


def sign_discovery_payload(payload: dict[str, Any], token: str) -> bytes:
    """Serialize and HMAC-SHA256 sign a UDP discovery packet (token is never transmitted)."""
    body = dict(payload)
    body.setdefault("v", DISCOVERY_VERSION)
    body.setdefault("ts", int(time.time()))
    canonical = json.dumps(body, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
    sig = hmac.new(token.encode("utf-8"), canonical, hashlib.sha256).hexdigest()
    envelope = {"payload": body, "sig": sig}
    return json.dumps(envelope, separators=(",", ":"), ensure_ascii=False).encode("utf-8")


def verify_discovery_payload(
    raw: bytes,
    token: str,
    max_clock_skew: float = 60.0,
    sender_ip: Optional[str] = None,
) -> Optional[dict[str, Any]]:
    """Verify HMAC signature, timestamp window, and optional sender IP binding of a UDP discovery packet."""
    if not token or not raw or len(raw) > 4096:
        return None
    try:
        envelope = json.loads(raw.decode("utf-8"))
        if not isinstance(envelope, dict):
            return None
        payload = envelope.get("payload")
        sig = envelope.get("sig")
        if not isinstance(payload, dict) or not isinstance(sig, str):
            return None
        canonical = json.dumps(payload, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
        expected_sig = hmac.new(token.encode("utf-8"), canonical, hashlib.sha256).hexdigest()
        if not hmac.compare_digest(sig, expected_sig):
            return None
        ts = payload.get("ts")
        if not isinstance(ts, (int, float)):
            return None
        if abs(time.time() - float(ts)) > max_clock_skew:
            return None

        if sender_ip is not None and payload.get("type") == "announce":
            norm_sender = normalize_ip_str(sender_ip)
            if not norm_sender:
                return None
            raw_ips = payload.get("ips")
            if not isinstance(raw_ips, list) or not raw_ips:
                return None
            declared_ips = {
                norm for entry in raw_ips if isinstance(entry, str) and (norm := normalize_ip_str(entry))
            }
            if norm_sender not in declared_ips:
                return None

        return payload
    except Exception:
        return None


def get_primary_lan_ip() -> Optional[str]:
    """Best-effort detection of this machine's primary LAN IPv4 address without sending traffic."""
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        sock.connect(("10.255.255.255", 1))
        ip = sock.getsockname()[0]
        if ip and not ip.startswith("127."):
            return ip
    except Exception:
        pass
    finally:
        sock.close()
    return None


def get_local_lan_ips(allowed_networks: Optional[list[NetworkType]] = None) -> list[str]:
    """Dynamically enumerate this host's active non-loopback LAN IPv4 addresses (Linux + Windows)."""
    candidates: set[str] = set()

    primary = get_primary_lan_ip()
    if primary:
        candidates.add(primary)

    if sys.platform.startswith("linux"):
        try:
            import fcntl

            siocgifaddr = 0x8915
            with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
                for _, ifname in socket.if_nameindex():
                    try:
                        ifreq = struct.pack("256s", ifname.encode("utf-8")[:15])
                        res = fcntl.ioctl(sock.fileno(), siocgifaddr, ifreq)
                        ip_str = socket.inet_ntoa(res[20:24])
                        if ip_str:
                            candidates.add(ip_str)
                    except OSError:
                        continue
        except Exception:
            pass

    try:
        for info in socket.getaddrinfo(socket.gethostname(), None, socket.AF_INET):
            ip_str = info[4][0]
            if ip_str:
                candidates.add(ip_str)
    except OSError:
        pass

    result: list[str] = []
    for raw in sorted(candidates):
        norm = normalize_ip_str(raw)
        if not norm:
            continue
        addr = ipaddress.ip_address(norm)
        if addr.is_loopback or addr.is_unspecified or addr.is_link_local:
            continue
        if allowed_networks and not is_ip_allowed(norm, allowed_networks):
            continue
        result.append(norm)
    return result


def get_lan_broadcast_targets(primary_ip: Optional[str] = None) -> list[str]:
    """Return UDP broadcast targets (global + primary /24 subnet broadcast for Windows compatibility)."""
    targets = ["255.255.255.255"]
    lan_ip = primary_ip if primary_ip is not None else get_primary_lan_ip()
    if lan_ip:
        try:
            net = ipaddress.IPv4Network(f"{lan_ip}/24", strict=False)
            bcast = str(net.broadcast_address)
            if bcast not in targets:
                targets.append(bcast)
        except ValueError:
            pass
    return targets


@dataclass
class PeerInfo:
    name: str
    url: str
    os: str = ""
    desc: str = ""
    source: str = "discovered"  # "discovered" | "static"
    last_seen: float = 0.0
    ip: Optional[str] = None
    port: int = 8765

    def to_dict(self) -> dict[str, Any]:
        age = round(max(0.0, time.time() - self.last_seen), 1) if self.last_seen else None
        return {
            "name": self.name,
            "url": self.url,
            "os": self.os,
            "desc": self.desc,
            "source": self.source,
            "last_seen": self.last_seen,
            "online_age_seconds": age,
            "ip": self.ip,
            "port": self.port,
        }


def load_static_peers(peers_file: Path) -> dict[str, PeerInfo]:
    """Load optional static peer definitions from mesh_peers.json with mtime caching."""
    if not peers_file.exists():
        _STATIC_PEERS_CACHE.pop(peers_file, None)
        return {}
    try:
        mtime = peers_file.stat().st_mtime
        cached = _STATIC_PEERS_CACHE.get(peers_file)
        if cached and cached[0] == mtime:
            return dict(cached[1])

        raw = json.loads(peers_file.read_text(encoding="utf-8"))
        if not isinstance(raw, dict):
            return {}
        peers: dict[str, PeerInfo] = {}
        for name, info in raw.items():
            if not isinstance(info, dict):
                continue
            url = str(info.get("url", "")).strip().rstrip("/")
            if not url:
                continue
            norm = str(name).strip().lower()
            if not norm:
                continue
            peers[norm] = PeerInfo(
                name=norm,
                url=url,
                os=str(info.get("os", "")).strip(),
                desc=str(info.get("desc", "")).strip(),
                source="static",
                last_seen=0.0,
            )
        _STATIC_PEERS_CACHE[peers_file] = (mtime, peers)
        return dict(peers)
    except Exception as e:
        logger.warning("Failed to load static mesh peers from %s: %s", peers_file, e)
        return {}
