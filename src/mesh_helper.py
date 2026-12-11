"""CLI helper tool for UziClaw agents to discover and communicate with LAN mesh peers."""

from __future__ import annotations

import argparse
import json
import socket
import sys
import time
from pathlib import Path
from typing import Any, Optional

import httpx

# Ensure project root is in sys.path when invoked as `python -m src.mesh_helper`
PROJECT_ROOT = Path(__file__).resolve().parents[1]
if str(PROJECT_ROOT) not in sys.path:
    sys.path.insert(0, str(PROJECT_ROOT))

from src.config import (
    MESH_DISCOVERY_ENABLED,
    MESH_DISCOVERY_PORT,
    MESH_MAX_HOPS,
    MESH_NODE_NAME,
    MESH_PEERS_CACHE_FILE,
    MESH_PEERS_FILE,
    MESH_PORT,
    MESH_TOKEN,
)
from src.mesh_crypto import (
    PeerInfo,
    build_hmac_headers,
    get_lan_broadcast_targets,
    load_static_peers,
    normalize_ip_str,
    sign_discovery_payload,
    verify_discovery_payload,
    verify_response_hmac_headers,
)


class MeshResponseAuthError(RuntimeError):
    """Raised when an HTTP response from a mesh peer fails HMAC verification."""


def _verify_peer_response(
    method: str,
    path_qs: str,
    req_nonce: str,
    resp: httpx.Response,
    token: str,
) -> httpx.Response:
    # Pre-auth 401/403 rejections are intentionally unsigned by the server
    if resp.status_code in (401, 403):
        return resp
    if not verify_response_hmac_headers(
        method=method,
        path_qs=path_qs,
        req_nonce=req_nonce,
        status_code=resp.status_code,
        body=resp.content,
        headers=resp.headers,
        expected_token=token,
    ):
        raise MeshResponseAuthError(
            f"Assinatura HMAC de resposta ausente ou inválida de {resp.url} (HTTP {resp.status_code})"
        )
    return resp


def _signed_get(
    url: str,
    path_qs: str,
    token: Optional[str] = None,
    timeout: float = 10.0,
    client: Optional[httpx.Client] = None,
) -> httpx.Response:
    tok = MESH_TOKEN if token is None else token
    headers = build_hmac_headers("GET", path_qs, b"", tok)
    full_url = f"{url.rstrip('/')}{path_qs}"
    resp = (
        client.get(full_url, headers=headers, timeout=timeout)
        if client is not None
        else httpx.get(full_url, headers=headers, timeout=timeout)
    )
    return _verify_peer_response("GET", path_qs, headers["X-Mesh-Nonce"], resp, tok)


def _signed_post(
    url: str,
    path_qs: str,
    payload: Optional[dict[str, Any]] = None,
    token: Optional[str] = None,
    timeout: float = 10.0,
    client: Optional[httpx.Client] = None,
) -> httpx.Response:
    tok = MESH_TOKEN if token is None else token
    body = (
        json.dumps(payload, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
        if payload is not None
        else b""
    )
    headers = build_hmac_headers("POST", path_qs, body, tok)
    if payload is not None:
        headers["Content-Type"] = "application/json"
    full_url = f"{url.rstrip('/')}{path_qs}"
    resp = (
        client.post(full_url, content=body, headers=headers, timeout=timeout)
        if client is not None
        else httpx.post(full_url, content=body, headers=headers, timeout=timeout)
    )
    return _verify_peer_response("POST", path_qs, headers["X-Mesh-Nonce"], resp, tok)


def probe_lan_peers(
    token: Optional[str] = None,
    node_name: Optional[str] = None,
    discovery_port: Optional[int] = None,
    timeout: float = 1.0,
) -> dict[str, PeerInfo]:
    """Send an HMAC-signed UDP probe on the LAN and collect peer replies briefly."""
    token = MESH_TOKEN if token is None else token
    node_name = MESH_NODE_NAME if node_name is None else node_name
    discovery_port = MESH_DISCOVERY_PORT if discovery_port is None else discovery_port
    if not token:
        return {}

    found: dict[str, PeerInfo] = {}
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_BROADCAST, 1)
        sock.bind(("", 0))
        sock.settimeout(0.2)

        probe_pkt = sign_discovery_payload({"type": "probe", "node": node_name}, token)
        for target in get_lan_broadcast_targets():
            try:
                sock.sendto(probe_pkt, (target, discovery_port))
            except OSError:
                pass

        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                break
            sock.settimeout(min(0.2, remaining))
            try:
                data, (sender_ip, _) = sock.recvfrom(4096)
            except socket.timeout:
                continue
            except OSError:
                break

            payload = verify_discovery_payload(data, token, sender_ip=sender_ip)
            if not payload or payload.get("type") != "announce":
                continue
            norm_sender_ip = normalize_ip_str(sender_ip)
            if not norm_sender_ip:
                continue
            peer_node = str(payload.get("node", "")).strip().lower()
            if not peer_node or peer_node == node_name.lower():
                continue
            try:
                peer_port = int(payload.get("port", 8765))
            except (TypeError, ValueError):
                continue
            if not (1 <= peer_port <= 65535):
                continue
            found[peer_node] = PeerInfo(
                name=peer_node,
                url=f"http://{norm_sender_ip}:{peer_port}",
                os=str(payload.get("os", "")).strip(),
                desc=str(payload.get("desc", "")).strip(),
                source="discovered",
                last_seen=time.time(),
                ip=norm_sender_ip,
                port=peer_port,
            )
    except OSError:
        pass
    finally:
        sock.close()
    return found


def _load_peers_from_local_daemon(
    port: Optional[int] = None,
    token: Optional[str] = None,
) -> dict[str, PeerInfo]:
    """Query the local UziClaw daemon for its live discovered + static peers."""
    port = MESH_PORT if port is None else port
    token = MESH_TOKEN if token is None else token
    if not token:
        return {}
    try:
        resp = _signed_get(f"http://127.0.0.1:{port}", "/v1/peers", token=token, timeout=1.5)
        if resp.status_code != 200:
            return {}
        data = resp.json()
        raw_peers = data.get("peers", {})
        result: dict[str, PeerInfo] = {}
        for name, info in raw_peers.items():
            if not isinstance(info, dict) or not info.get("url"):
                continue
            result[name.lower()] = PeerInfo(
                name=name.lower(),
                url=str(info["url"]).rstrip("/"),
                os=str(info.get("os", "")),
                desc=str(info.get("desc", "")),
                source=str(info.get("source", "discovered")),
                last_seen=float(info.get("last_seen") or 0.0),
                ip=info.get("ip"),
                port=int(info.get("port") or 8765),
            )
        return result
    except Exception:
        return {}


def _load_peers_from_cache(cache_file: Optional[Path] = None) -> dict[str, PeerInfo]:
    cache_file = MESH_PEERS_CACHE_FILE if cache_file is None else cache_file
    if not cache_file.exists():
        return {}
    try:
        data = json.loads(cache_file.read_text(encoding="utf-8"))
        raw_peers = data.get("peers", {}) if isinstance(data, dict) else {}
        result: dict[str, PeerInfo] = {}
        for name, info in raw_peers.items():
            if not isinstance(info, dict) or not info.get("url"):
                continue
            result[name.lower()] = PeerInfo(
                name=name.lower(),
                url=str(info["url"]).rstrip("/"),
                os=str(info.get("os", "")),
                desc=str(info.get("desc", "")),
                source=str(info.get("source", "cached")),
                last_seen=float(info.get("last_seen") or 0.0),
                ip=info.get("ip"),
                port=int(info.get("port") or 8765),
            )
        return result
    except Exception:
        return {}


def collect_peers(
    allow_probe: bool = False,
    token: Optional[str] = None,
    node_name: Optional[str] = None,
    port: Optional[int] = None,
    discovery_port: Optional[int] = None,
    peers_file: Optional[Path] = None,
    cache_file: Optional[Path] = None,
) -> dict[str, PeerInfo]:
    """Resolve peers from local daemon, cache, static file, and optional active LAN UDP probe."""
    token = MESH_TOKEN if token is None else token
    node_name = MESH_NODE_NAME if node_name is None else node_name
    port = MESH_PORT if port is None else port
    discovery_port = MESH_DISCOVERY_PORT if discovery_port is None else discovery_port
    peers_file = MESH_PEERS_FILE if peers_file is None else peers_file
    cache_file = MESH_PEERS_CACHE_FILE if cache_file is None else cache_file

    peers: dict[str, PeerInfo] = {}
    peers.update(_load_peers_from_cache(cache_file))
    peers.update(_load_peers_from_local_daemon(port=port, token=token))

    if allow_probe and MESH_DISCOVERY_ENABLED and token:
        peers.update(
            probe_lan_peers(
                token=token,
                node_name=node_name,
                discovery_port=discovery_port,
                timeout=1.0,
            )
        )

    static = load_static_peers(peers_file)
    for name, sp in static.items():
        if name == node_name.lower():
            continue
        if name in peers:
            live = peers[name]
            peers[name] = PeerInfo(
                name=name,
                url=sp.url or live.url,
                os=sp.os or live.os,
                desc=sp.desc or live.desc,
                source="static+discovered",
                last_seen=live.last_seen,
                ip=live.ip,
                port=live.port,
            )
        else:
            peers[name] = sp

    peers.pop(node_name.lower(), None)
    return peers


def resolve_peer_url(
    target: str,
    token: Optional[str] = None,
    node_name: Optional[str] = None,
    port: Optional[int] = None,
    discovery_port: Optional[int] = None,
    peers_file: Optional[Path] = None,
    cache_file: Optional[Path] = None,
) -> tuple[str, str]:
    """Resolve a peer name or direct URL into (peer_name, base_url)."""
    token = MESH_TOKEN if token is None else token
    node_name = MESH_NODE_NAME if node_name is None else node_name
    port = MESH_PORT if port is None else port
    discovery_port = MESH_DISCOVERY_PORT if discovery_port is None else discovery_port
    peers_file = MESH_PEERS_FILE if peers_file is None else peers_file
    cache_file = MESH_PEERS_CACHE_FILE if cache_file is None else cache_file

    raw = target.strip()
    if raw.startswith("http://") or raw.startswith("https://"):
        return raw, raw.rstrip("/")

    norm = raw.lower()
    if norm == node_name.lower():
        raise ValueError(f"Target '{norm}' is this local node itself.")

    peers = collect_peers(
        allow_probe=False,
        token=token,
        node_name=node_name,
        port=port,
        discovery_port=discovery_port,
        peers_file=peers_file,
        cache_file=cache_file,
    )
    if norm not in peers:
        # Try an active UDP probe once in case the peer just came online
        peers = collect_peers(
            allow_probe=True,
            token=token,
            node_name=node_name,
            port=port,
            discovery_port=discovery_port,
            peers_file=peers_file,
            cache_file=cache_file,
        )

    if norm not in peers:
        available = ", ".join(sorted(peers.keys())) or "none"
        raise ValueError(f"Unknown or offline peer '{norm}'. Known peers: {available}")

    return norm, peers[norm].url.rstrip("/")


def check_peer_health(
    url: str,
    token: Optional[str] = None,
    timeout: float = 2.5,
    client: Optional[httpx.Client] = None,
) -> dict[str, Any]:
    """Check GET /v1/health on a peer URL."""
    token = MESH_TOKEN if token is None else token
    try:
        resp = _signed_get(url, "/v1/health", token=token, timeout=timeout, client=client)
        if resp.status_code == 200:
            data = resp.json()
            data["online"] = True
            return data
        return {"online": False, "error": f"HTTP {resp.status_code}"}
    except Exception as e:
        return {"online": False, "error": str(e)}


# ---------------------------------------------------------------------------
# CLI Commands
# ---------------------------------------------------------------------------

def cmd_peers(args: argparse.Namespace) -> int:
    if not MESH_TOKEN:
        print("❌ MESH_TOKEN não configurado no .env.", file=sys.stderr)
        return 1

    peers = collect_peers(allow_probe=bool(args.probe or True))
    results: list[dict[str, Any]] = []

    with httpx.Client() as client:
        for name in sorted(peers.keys()):
            p = peers[name]
            entry = p.to_dict()
            if not args.no_check:
                health = check_peer_health(p.url, token=MESH_TOKEN, timeout=2.5, client=client)
                entry["online"] = bool(health.get("online"))
                if health.get("online"):
                    entry["os"] = health.get("os") or entry["os"]
                    entry["desc"] = health.get("desc") or entry["desc"]
                    entry["active_jobs"] = health.get("active_jobs", 0)
                    entry["uptime_seconds"] = health.get("uptime_seconds", 0)
                else:
                    entry["health_error"] = health.get("error", "unreachable")
            results.append(entry)

    if args.json:
        print(json.dumps({"node": MESH_NODE_NAME, "peers": results}, ensure_ascii=False, indent=2))
        return 0

    print(f"🔗 UziMesh — Nó local: {MESH_NODE_NAME}")
    if not results:
        print("Nenhum peer descoberto ou configurado na LAN.")
        return 0

    for item in results:
        if args.no_check:
            icon = "🔹"
            status_str = item["source"]
        elif item.get("online"):
            icon = "🟢"
            jobs = item.get("active_jobs", 0)
            status_str = f"online ({jobs} job(s) ativos)"
        else:
            icon = "⚪"
            status_str = f"offline ({item.get('health_error', 'sem resposta')})"
        os_str = f" [{item['os']}]" if item.get("os") else ""
        desc_str = f" — {item['desc']}" if item.get("desc") else ""
        print(f"{icon} {item['name']}{os_str} ({item['url']}) — {status_str}{desc_str}")
    return 0


def cmd_ask(args: argparse.Namespace) -> int:
    if not MESH_TOKEN:
        print("❌ MESH_TOKEN não configurado no .env.", file=sys.stderr)
        return 1

    hop = max(1, int(args.hop))
    max_hops = max(1, min(int(args.max_hops), MESH_MAX_HOPS))
    if hop > max_hops:
        err = {"status": "error", "error": "hop_limit_exceeded", "message": f"hop {hop} > max_hops {max_hops}"}
        if args.json:
            print(json.dumps(err, ensure_ascii=False))
        else:
            print(f"❌ Limite de saltos atingido (hop {hop} > max_hops {max_hops}).", file=sys.stderr)
        return 1

    try:
        peer_name, peer_url = resolve_peer_url(args.to)
    except ValueError as e:
        if args.json:
            print(json.dumps({"status": "error", "error": str(e)}, ensure_ascii=False))
        else:
            print(f"❌ {e}", file=sys.stderr)
        return 1

    payload: dict[str, Any] = {
        "from_node": MESH_NODE_NAME,
        "prompt": args.prompt,
        "hop": hop,
        "max_hops": max_hops,
        "wait_seconds": 0 if args.async_mode else min(15.0, float(args.timeout)),
    }
    if args.cwd:
        payload["cwd"] = args.cwd
    if args.conversation_id:
        payload["conversation_id"] = args.conversation_id

    with httpx.Client() as client:
        try:
            resp = _signed_post(
                peer_url,
                "/v1/tasks",
                payload=payload,
                token=MESH_TOKEN,
                timeout=max(20.0, payload["wait_seconds"] + 5.0),
                client=client,
            )
        except Exception as e:
            msg = f"Falha ao conectar em '{peer_name}' ({peer_url}): {e}"
            if args.json:
                print(json.dumps({"status": "error", "peer": peer_name, "error": msg}, ensure_ascii=False))
            else:
                print(f"❌ {msg}", file=sys.stderr)
            return 1

        if resp.status_code not in (200, 202):
            if args.json:
                print(json.dumps({"status": "error", "peer": peer_name, "http_status": resp.status_code, "body": resp.text}, ensure_ascii=False))
            else:
                print(f"❌ Peer '{peer_name}' retornou HTTP {resp.status_code}: {resp.text}", file=sys.stderr)
            return 1

        job = resp.json()
        job_id = job.get("job_id")

        if args.async_mode or job.get("status") != "running":
            return _print_job_result(job, peer_name, as_json=args.json)

        # Poll until finished or timeout reusing a single persistent HTTP connection
        deadline = time.monotonic() + float(args.timeout)
        poll_interval = max(0.5, float(args.poll_interval))
        while time.monotonic() < deadline:
            time.sleep(min(poll_interval, max(0.1, deadline - time.monotonic())))
            try:
                poll_resp = _signed_get(
                    peer_url,
                    f"/v1/tasks/{job_id}",
                    token=MESH_TOKEN,
                    timeout=10.0,
                    client=client,
                )
                if poll_resp.status_code == 200:
                    job = poll_resp.json()
                    if job.get("status") != "running":
                        return _print_job_result(job, peer_name, as_json=args.json)
            except Exception as e:
                msg = f"Erro ao consultar status do job {job_id} em '{peer_name}': {e}"
                if args.json:
                    print(json.dumps({"status": "error", "job_id": job_id, "error": msg}, ensure_ascii=False))
                else:
                    print(f"❌ {msg}", file=sys.stderr)
                return 1

    # Timeout reached while still running
    out = {
        "status": "timeout",
        "peer": peer_name,
        "job_id": job_id,
        "message": f"Job {job_id} ainda está em execução após {args.timeout}s. Use 'mesh_helper status --to {peer_name} --job {job_id}' para acompanhar.",
    }
    if args.json:
        print(json.dumps(out, ensure_ascii=False, indent=2))
    else:
        print(f"⏳ {out['message']}", file=sys.stderr)
    return 2


def cmd_status(args: argparse.Namespace) -> int:
    if not MESH_TOKEN:
        print("❌ MESH_TOKEN não configurado no .env.", file=sys.stderr)
        return 1
    try:
        peer_name, peer_url = resolve_peer_url(args.to)
    except ValueError as e:
        print(f"❌ {e}", file=sys.stderr)
        return 1

    try:
        resp = _signed_get(peer_url, f"/v1/tasks/{args.job}", token=MESH_TOKEN, timeout=10.0)
        if resp.status_code != 200:
            print(f"❌ HTTP {resp.status_code}: {resp.text}", file=sys.stderr)
            return 1
        return _print_job_result(resp.json(), peer_name, as_json=args.json)
    except Exception as e:
        print(f"❌ Erro ao consultar '{peer_name}': {e}", file=sys.stderr)
        return 1


def cmd_cancel(args: argparse.Namespace) -> int:
    if not MESH_TOKEN:
        print("❌ MESH_TOKEN não configurado no .env.", file=sys.stderr)
        return 1
    try:
        peer_name, peer_url = resolve_peer_url(args.to)
    except ValueError as e:
        print(f"❌ {e}", file=sys.stderr)
        return 1

    try:
        resp = _signed_post(peer_url, f"/v1/tasks/{args.job}/cancel", payload=None, token=MESH_TOKEN, timeout=10.0)
        if resp.status_code != 200:
            print(f"❌ HTTP {resp.status_code}: {resp.text}", file=sys.stderr)
            return 1
        data = resp.json()
        if args.json:
            print(json.dumps(data, ensure_ascii=False, indent=2))
        else:
            if data.get("cancelled"):
                print(f"⏹️ Job {args.job} em '{peer_name}' cancelado com sucesso.")
            else:
                print(f"ℹ️ Job {args.job} em '{peer_name}' já não estava em execução.")
        return 0
    except Exception as e:
        print(f"❌ Erro ao cancelar job em '{peer_name}': {e}", file=sys.stderr)
        return 1


def _print_job_result(job: dict[str, Any], peer_name: str, as_json: bool = False) -> int:
    if as_json:
        print(json.dumps(job, ensure_ascii=False, indent=2))
        return 0 if job.get("status") in ("done", "running") else 1

    status = job.get("status", "unknown")
    job_id = job.get("job_id", "?")
    conv_id = job.get("conversation_id")

    if status == "running":
        print(f"⏳ Job {job_id} disparado em '{peer_name}' (em execução).")
        print(f"Use: python -m src.mesh_helper status --to {peer_name} --job {job_id}")
        return 0

    if status == "done":
        header = f"✅ Resposta de '{peer_name}' (job {job_id}"
        if conv_id:
            header += f", conversation_id={conv_id}"
        header += "):"
        print(header)
        print(job.get("response") or "(sem resposta)")
        return 0

    if status == "cancelled":
        print(f"⏹️ Job {job_id} em '{peer_name}' foi cancelado.", file=sys.stderr)
        return 1

    print(f"❌ Erro no job {job_id} em '{peer_name}': {job.get('error') or 'erro desconhecido'}", file=sys.stderr)
    if job.get("response"):
        print(job["response"], file=sys.stderr)
    return 1


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="python -m src.mesh_helper",
        description="UziMesh CLI helper for LAN agent-to-agent communication.",
    )
    sub = parser.add_subparsers(dest="command", required=True)

    p_peers = sub.add_parser("peers", help="List known/discovered LAN mesh peers and their health")
    p_peers.add_argument("--probe", action="store_true", help="Actively broadcast a UDP probe on the LAN")
    p_peers.add_argument("--no-check", action="store_true", help="Skip HTTP health checks")
    p_peers.add_argument("--json", action="store_true", help="Output JSON")
    p_peers.set_defaults(func=cmd_peers)

    p_ask = sub.add_parser("ask", help="Send a prompt/task to another UziClaw peer on the LAN")
    p_ask.add_argument("--to", required=True, help="Target peer name (e.g. desktop, yoga, fedora) or URL")
    p_ask.add_argument("--prompt", required=True, help="Prompt/task text to execute on the peer")
    p_ask.add_argument("--cwd", default=None, help="Optional working directory on the target peer")
    p_ask.add_argument("--conversation-id", default=None, help="Optional conversation ID to continue multi-turn chat")
    p_ask.add_argument("--hop", type=int, default=1, help="Current hop depth (for loop protection)")
    p_ask.add_argument("--max-hops", type=int, default=MESH_MAX_HOPS, help="Maximum hop depth")
    p_ask.add_argument("--async", dest="async_mode", action="store_true", help="Return immediately with job_id without waiting")
    p_ask.add_argument("--timeout", type=float, default=300.0, help="Max seconds to wait for completion (default 300)")
    p_ask.add_argument("--poll-interval", type=float, default=2.0, help="Seconds between status polls (default 2)")
    p_ask.add_argument("--json", action="store_true", help="Output JSON")
    p_ask.set_defaults(func=cmd_ask)

    p_status = sub.add_parser("status", help="Check status/result of a remote mesh job")
    p_status.add_argument("--to", required=True, help="Target peer name or URL")
    p_status.add_argument("--job", required=True, help="Job ID returned by ask --async")
    p_status.add_argument("--json", action="store_true", help="Output JSON")
    p_status.set_defaults(func=cmd_status)

    p_cancel = sub.add_parser("cancel", help="Cancel a running remote mesh job")
    p_cancel.add_argument("--to", required=True, help="Target peer name or URL")
    p_cancel.add_argument("--job", required=True, help="Job ID to cancel")
    p_cancel.add_argument("--json", action="store_true", help="Output JSON")
    p_cancel.set_defaults(func=cmd_cancel)

    return parser


def main(argv: Optional[list[str]] = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    sys.exit(main())
