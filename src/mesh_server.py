"""UziMesh LAN HTTP server, HMAC-signed UDP auto-discovery, and async job runner."""

from __future__ import annotations

import asyncio
import html
import inspect
import json
import logging
import os
import platform
import socket
import time
import uuid
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Callable, Optional

from aiohttp import web

from .antigravity_runner import AntigravityRunner
from .auth import load_authorized_users
from .config import (
    AUTOPILOT_DEFAULT,
    DEFAULT_EFFORT,
    DEFAULT_MODE,
    DEFAULT_MODEL,
    DEFAULT_WORKSPACE,
    FORUM_GROUP_ID,
    MESH_ALLOWED_SUBNETS,
    MESH_BIND_HOST,
    MESH_DISCOVERY_ENABLED,
    MESH_DISCOVERY_INTERVAL,
    MESH_DISCOVERY_PORT,
    MESH_ENABLED,
    MESH_MAX_CONCURRENT_JOBS,
    MESH_MAX_HOPS,
    MESH_NODE_DESC,
    MESH_NODE_NAME,
    MESH_NOTIFY_CHAT_ID,
    MESH_NOTIFY_TELEGRAM,
    MESH_PEERS_CACHE_FILE,
    MESH_PEERS_FILE,
    MESH_PORT,
    MESH_TOKEN,
)
from .formatters import safe_edit, safe_send
from .mesh_crypto import (
    DISCOVERY_VERSION,
    NetworkType,
    PeerInfo,
    build_hmac_headers,
    build_response_hmac_signature,
    get_lan_broadcast_targets,
    get_local_lan_ips,
    get_primary_lan_ip,
    is_ip_allowed,
    load_static_peers as _load_static_peers_from_file,
    normalize_ip_str,
    parse_allowed_subnets,
    sign_discovery_payload,
    verify_discovery_payload,
    verify_hmac_headers,
    verify_response_hmac_headers,
)

logger = logging.getLogger(__name__)

MAX_STORED_JOBS = 100
_LAN_NET_CACHE_TTL = 60.0


def load_static_peers(peers_file: Path = MESH_PEERS_FILE) -> dict[str, PeerInfo]:
    """Load optional static peer definitions from mesh_peers.json."""
    return _load_static_peers_from_file(peers_file)


@dataclass
class MeshJob:
    job_id: str
    from_node: str
    prompt: str
    hop: int
    max_hops: int
    cwd: Optional[str] = None
    conversation_id: Optional[str] = None
    status: str = "running"  # "running" | "done" | "error" | "cancelled"
    response: str = ""
    error: Optional[str] = None
    created_at: float = field(default_factory=time.time)
    finished_at: Optional[float] = None
    runner: Optional[AntigravityRunner] = field(default=None, repr=False)
    task: Optional[asyncio.Task] = field(default=None, repr=False)
    done_event: asyncio.Event = field(default_factory=asyncio.Event, repr=False)
    telegram_messages: list[Any] = field(default_factory=list, repr=False)
    forum_topics: dict[int, int] = field(default_factory=dict, repr=False)

    def to_dict(self, node_name: str) -> dict[str, Any]:
        return {
            "job_id": self.job_id,
            "node": node_name,
            "from_node": self.from_node,
            "status": self.status,
            "hop": self.hop,
            "max_hops": self.max_hops,
            "conversation_id": self.conversation_id,
            "response": self.response,
            "error": self.error,
            "created_at": self.created_at,
            "finished_at": self.finished_at,
        }


# ---------------------------------------------------------------------------
# UDP Auto-Discovery Protocol
# ---------------------------------------------------------------------------

class _MeshDiscoveryProtocol(asyncio.DatagramProtocol):
    def __init__(self, service: "MeshService"):
        self.service = service
        self.transport: Optional[asyncio.DatagramTransport] = None

    def connection_made(self, transport: asyncio.BaseTransport) -> None:
        self.transport = transport  # type: ignore[assignment]

    def datagram_received(self, data: bytes, addr: tuple[str, int]) -> None:
        sender_ip, sender_port = addr[0], addr[1]
        self.service.handle_discovery_datagram(data, sender_ip, sender_port, self.transport)

    def error_received(self, exc: Exception) -> None:
        logger.debug("Mesh UDP discovery error: %s", exc)


# ---------------------------------------------------------------------------
# Mesh Service
# ---------------------------------------------------------------------------

def _split_plain_for_html(text: str, max_escaped_len: int) -> list[str]:
    """Split plain text into chunks whose html.escape(quote=False) output stays within max_escaped_len."""
    clean = (text or "").strip()
    if not clean:
        return [""]

    limit = max(64, max_escaped_len)
    if len(html.escape(clean, quote=False)) <= limit:
        return [clean]

    chunks: list[str] = []
    remaining = clean
    while remaining:
        if len(html.escape(remaining, quote=False)) <= limit:
            chunks.append(remaining)
            break

        # Find the largest prefix whose HTML-escaped length fits inside limit
        lo, hi = 1, min(len(remaining), limit)
        while lo < hi:
            mid = (lo + hi + 1) // 2
            if len(html.escape(remaining[:mid], quote=False)) <= limit:
                lo = mid
            else:
                hi = mid - 1
        cut = lo

        # Prefer breaking on a newline or space if reasonably close to the end
        nl = remaining.rfind("\n", 0, cut)
        if nl >= cut // 2:
            cut = nl + 1
        else:
            sp = remaining.rfind(" ", 0, cut)
            if sp >= cut // 2:
                cut = sp + 1

        piece = remaining[:cut].rstrip()
        if not piece:
            piece = remaining[:lo]
            cut = lo
        chunks.append(piece)
        remaining = remaining[cut:].lstrip("\n")

    return chunks


def _format_mesh_notification_chunks(
    header_html: str,
    sections: list[tuple[str, str, Optional[str]]],
    footer_html: str = "",
    max_len: int = 3900,
) -> list[str]:
    """
    Build one or more Telegram HTML messages containing the complete sections without truncation.

    Each section is (prefix_html, raw_text, wrap_tag) where wrap_tag is e.g. 'i' or None.
    """
    messages: list[str] = []
    current = header_html

    def _wrap(raw_chunk: str, tag: Optional[str]) -> str:
        escaped = html.escape(raw_chunk, quote=False)
        return f"<{tag}>{escaped}</{tag}>" if tag else escaped

    for prefix_html, raw_text, wrap_tag in sections:
        clean_text = (raw_text or "").strip()
        if not clean_text:
            continue

        tag_overhead = (len(wrap_tag) * 2 + 5) if wrap_tag else 0
        full_block = f"{prefix_html}{_wrap(clean_text, wrap_tag)}"

        if len(current) + 1 + len(full_block) <= max_len:
            current = f"{current}\n{full_block}" if current else full_block
            continue

        # Split this section cleanly so nothing is truncated
        first_budget = max_len - len(current) - 1 - len(prefix_html) - tag_overhead
        if first_budget < 200 and current:
            messages.append(current)
            current = ""
            first_budget = max_len - len(prefix_html) - tag_overhead

        cont_budget = max_len - tag_overhead
        # Take first slice sized for first_budget, then remaining slices sized for cont_budget
        first_parts = _split_plain_for_html(clean_text, first_budget)
        first_piece = first_parts[0]
        block = f"{prefix_html}{_wrap(first_piece, wrap_tag)}"
        current = f"{current}\n{block}" if current else block

        rest_text = clean_text[len(first_piece):].lstrip("\n")
        if rest_text:
            messages.append(current)
            current = ""
            rest_parts = _split_plain_for_html(rest_text, cont_budget)
            for idx, part in enumerate(rest_parts):
                wrapped = _wrap(part, wrap_tag)
                if idx < len(rest_parts) - 1:
                    messages.append(wrapped)
                else:
                    current = wrapped

    if footer_html:
        if current and len(current) + 1 + len(footer_html) <= max_len:
            current = f"{current}\n{footer_html}"
        else:
            if current:
                messages.append(current)
            current = footer_html

    if current:
        messages.append(current)

    return messages or [header_html]


class MeshService:
    """Manages UziMesh HTTP API, LAN UDP auto-discovery, and isolated remote agent tasks."""

    def __init__(
        self,
        enabled: Optional[bool] = None,
        node_name: Optional[str] = None,
        node_desc: Optional[str] = None,
        token: Optional[str] = None,
        bind_host: Optional[str] = None,
        port: Optional[int] = None,
        discovery_enabled: Optional[bool] = None,
        discovery_port: Optional[int] = None,
        discovery_interval: Optional[float] = None,
        allowed_subnets: Optional[list[str]] = None,
        max_hops: Optional[int] = None,
        notify_telegram: Optional[bool] = None,
        notify_chat_id: Optional[int] = None,
        peers_file: Optional[Path] = None,
        peers_cache_file: Optional[Path] = None,
        runner_factory: Optional[Callable[[], AntigravityRunner]] = None,
        max_concurrent_jobs: Optional[int] = None,
        session_manager: Optional[Any] = None,
    ):
        self.enabled = MESH_ENABLED if enabled is None else enabled
        self.node_name = (MESH_NODE_NAME if node_name is None else node_name).strip().lower()
        self.node_desc = MESH_NODE_DESC if node_desc is None else node_desc
        self.token = MESH_TOKEN if token is None else token
        self.bind_host = MESH_BIND_HOST if bind_host is None else bind_host
        self.port = MESH_PORT if port is None else port
        self.discovery_enabled = MESH_DISCOVERY_ENABLED if discovery_enabled is None else discovery_enabled
        self.discovery_port = MESH_DISCOVERY_PORT if discovery_port is None else discovery_port
        self.discovery_interval = MESH_DISCOVERY_INTERVAL if discovery_interval is None else discovery_interval
        self.allowed_networks = parse_allowed_subnets(
            MESH_ALLOWED_SUBNETS if allowed_subnets is None else allowed_subnets
        )
        self.max_hops = max(1, MESH_MAX_HOPS if max_hops is None else max_hops)
        self.max_concurrent_jobs = max(
            1, MESH_MAX_CONCURRENT_JOBS if max_concurrent_jobs is None else max_concurrent_jobs
        )
        self.notify_telegram = MESH_NOTIFY_TELEGRAM if notify_telegram is None else notify_telegram
        self.notify_chat_id = MESH_NOTIFY_CHAT_ID if notify_chat_id is None else notify_chat_id
        self.peers_file = MESH_PEERS_FILE if peers_file is None else peers_file
        self.peers_cache_file = MESH_PEERS_CACHE_FILE if peers_cache_file is None else peers_cache_file
        self.runner_factory = runner_factory or AntigravityRunner

        self.os_name = platform.system().lower()
        self._bot: Any = None
        self._session_manager: Any = session_manager
        self._app: Optional[web.Application] = None
        self._runner: Optional[web.AppRunner] = None
        self._site: Optional[web.TCPSite] = None
        self._discovery_transport: Optional[asyncio.DatagramTransport] = None
        self._beacon_task: Optional[asyncio.Task] = None
        self._started_at: float = 0.0
        self._running: bool = False

        self._discovered_peers: dict[str, PeerInfo] = {}
        self._jobs: dict[str, MeshJob] = {}
        self._seen_nonces: dict[str, float] = {}
        self._forum_chat_cache: dict[int, bool] = {}
        self._conv_topics: dict[tuple[int, str], int] = {}
        self._job_semaphore: Optional[asyncio.Semaphore] = None
        self._job_semaphore_loop: Optional[object] = None
        self._cached_lan_ips: list[str] = []
        self._cached_broadcast_targets: list[str] = []
        self._lan_net_cache_ts: float = 0.0

    def _get_job_semaphore(self) -> asyncio.Semaphore:
        try:
            loop = asyncio.get_running_loop()
        except RuntimeError:
            loop = None
        if self._job_semaphore is None or (loop is not None and self._job_semaphore_loop is not loop):
            self._job_semaphore = asyncio.Semaphore(self.max_concurrent_jobs)
            self._job_semaphore_loop = loop
        return self._job_semaphore

    def _refresh_lan_network_info_sync(self) -> tuple[list[str], list[str]]:
        ips = get_local_lan_ips(self.allowed_networks)
        primary = ips[0] if ips else get_primary_lan_ip()
        targets = get_lan_broadcast_targets(primary_ip=primary)
        return ips, targets

    async def _refresh_lan_network_cache(self, force: bool = False) -> None:
        now = time.monotonic()
        if not force and self._cached_lan_ips and (now - self._lan_net_cache_ts) < _LAN_NET_CACHE_TTL:
            return
        try:
            ips, targets = await asyncio.to_thread(self._refresh_lan_network_info_sync)
            self._cached_lan_ips = ips
            self._cached_broadcast_targets = targets
            self._lan_net_cache_ts = time.monotonic()
        except Exception as e:
            logger.debug("Failed refreshing LAN network info: %s", e)

    @property
    def is_running(self) -> bool:
        return self._running

    @property
    def peer_ttl(self) -> float:
        return max(45.0, self.discovery_interval * 3.5)

    # ------------------------------------------------------------------
    # Lifecycle
    # ------------------------------------------------------------------

    async def start(self, bot: Any = None, session_manager: Any = None) -> bool:
        """Start the aiohttp server and optional UDP LAN auto-discovery."""
        if not self.enabled:
            logger.info("UziMesh is disabled (MESH_ENABLED=false).")
            return False

        if not self.token:
            logger.warning("UziMesh enabled but MESH_TOKEN is empty — refusing to start for security.")
            return False

        if self._running:
            return True

        self._bot = bot
        if session_manager is not None:
            self._session_manager = session_manager
        self._started_at = time.time()

        app = web.Application(middlewares=[self._security_middleware])
        app.router.add_get("/v1/health", self._handle_health)
        app.router.add_get("/v1/peers", self._handle_peers)
        app.router.add_get("/v1/tasks", self._handle_list_tasks)
        app.router.add_post("/v1/tasks", self._handle_create_task)
        app.router.add_get("/v1/tasks/{job_id}", self._handle_get_task)
        app.router.add_post("/v1/tasks/{job_id}/cancel", self._handle_cancel_task)

        runner = web.AppRunner(app, access_log=None)
        await runner.setup()
        site = web.TCPSite(runner, host=self.bind_host, port=self.port)
        await site.start()

        # If port=0 was passed (e.g. in tests), capture the actual ephemeral port
        if self.port == 0 and site._server and site._server.sockets:
            self.port = site._server.sockets[0].getsockname()[1]

        self._app = app
        self._runner = runner
        self._site = site
        self._running = True

        logger.info(
            "UziMesh HTTP server started: node=%s bind=%s:%d subnets=%d",
            self.node_name,
            self.bind_host,
            self.port,
            len(self.allowed_networks),
        )

        if self.discovery_enabled:
            await self._start_discovery()

        self._write_peers_cache()
        return True

    async def stop(self) -> None:
        """Gracefully stop UDP discovery, cancel active jobs, and shut down HTTP server."""
        self._running = False

        if self._beacon_task and not self._beacon_task.done():
            self._beacon_task.cancel()
            try:
                await self._beacon_task
            except asyncio.CancelledError:
                pass
        self._beacon_task = None

        if self._discovery_transport:
            try:
                self._discovery_transport.close()
            except Exception:
                pass
            self._discovery_transport = None

        # Cancel any running mesh jobs
        for job in list(self._jobs.values()):
            if job.status == "running":
                await self.cancel_job(job.job_id)

        if self._runner:
            try:
                await self._runner.cleanup()
            except Exception as e:
                logger.debug("Error cleaning up UziMesh runner: %s", e)
        self._runner = None
        self._site = None
        self._app = None
        logger.info("UziMesh stopped.")

    # ------------------------------------------------------------------
    # LAN UDP Discovery
    # ------------------------------------------------------------------

    async def _start_discovery(self) -> None:
        loop = asyncio.get_running_loop()
        sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        if hasattr(socket, "SO_REUSEPORT"):
            try:
                sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEPORT, 1)
            except OSError:
                pass
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_BROADCAST, 1)
        try:
            sock.bind(("", self.discovery_port))
        except OSError as e:
            sock.close()
            logger.warning(
                "UziMesh UDP discovery could not bind port %d (%s); continuing with static peers only.",
                self.discovery_port,
                e,
            )
            return

        try:
            transport, _ = await loop.create_datagram_endpoint(
                lambda: _MeshDiscoveryProtocol(self),
                sock=sock,
            )
            self._discovery_transport = transport  # type: ignore[assignment]
            self._beacon_task = asyncio.create_task(self._beacon_loop())
            logger.info("UziMesh UDP LAN discovery listening on port %d", self.discovery_port)
        except Exception as e:
            sock.close()
            logger.warning("Failed to initialize UziMesh UDP discovery: %s", e)

    def _build_announce_packet(self) -> bytes:
        ips = self._cached_lan_ips or get_local_lan_ips(self.allowed_networks)
        return sign_discovery_payload(
            {
                "type": "announce",
                "node": self.node_name,
                "port": self.port,
                "os": self.os_name,
                "desc": self.node_desc,
                "ips": ips,
            },
            self.token,
        )

    def _build_probe_packet(self) -> bytes:
        return sign_discovery_payload(
            {
                "type": "probe",
                "node": self.node_name,
            },
            self.token,
        )

    def _broadcast_packet(self, packet: bytes) -> None:
        if not self._discovery_transport or self._discovery_transport.is_closing():
            return
        targets = self._cached_broadcast_targets or get_lan_broadcast_targets()
        for target in targets:
            try:
                self._discovery_transport.sendto(packet, (target, self.discovery_port))
            except OSError as e:
                logger.debug("UDP broadcast to %s:%d failed: %s", target, self.discovery_port, e)

    async def _beacon_loop(self) -> None:
        # Populate LAN IPs / broadcast targets off the event loop before initial broadcast
        await self._refresh_lan_network_cache(force=True)
        # Send immediate probe + announce on startup so peers appear right away
        self._broadcast_packet(self._build_probe_packet())
        self._broadcast_packet(self._build_announce_packet())
        while self._running:
            try:
                await asyncio.sleep(self.discovery_interval)
                if not self._running:
                    break
                await self._refresh_lan_network_cache(force=False)
                self._prune_stale_peers()
                self._broadcast_packet(self._build_announce_packet())
            except asyncio.CancelledError:
                break
            except Exception as e:
                logger.debug("UziMesh beacon loop error: %s", e)

    def handle_discovery_datagram(
        self,
        data: bytes,
        sender_ip: str,
        sender_port: int,
        transport: Optional[asyncio.DatagramTransport],
    ) -> None:
        if not is_ip_allowed(sender_ip, self.allowed_networks):
            return

        payload = verify_discovery_payload(data, self.token, sender_ip=sender_ip)
        if not payload:
            return

        norm_sender_ip = normalize_ip_str(sender_ip)
        if not norm_sender_ip:
            return

        msg_type = payload.get("type")
        peer_node = str(payload.get("node", "")).strip().lower()
        if not peer_node or peer_node == self.node_name:
            return

        if msg_type == "probe":
            if transport and not transport.is_closing():
                try:
                    transport.sendto(self._build_announce_packet(), (sender_ip, sender_port))
                except OSError:
                    pass
            return

        if msg_type == "announce":
            raw_port = payload.get("port", 8765)
            try:
                peer_port = int(raw_port)
            except (TypeError, ValueError):
                return
            if not (1 <= peer_port <= 65535):
                return

            prev = self._discovered_peers.get(peer_node)
            new_url = f"http://{norm_sender_ip}:{peer_port}"
            changed = prev is None or prev.url != new_url or prev.desc != str(payload.get("desc", ""))
            self._discovered_peers[peer_node] = PeerInfo(
                name=peer_node,
                url=new_url,
                os=str(payload.get("os", "")).strip(),
                desc=str(payload.get("desc", "")).strip(),
                source="discovered",
                last_seen=time.time(),
                ip=norm_sender_ip,
                port=peer_port,
            )
            if changed:
                logger.info("UziMesh discovered peer '%s' at %s", peer_node, new_url)
                self._write_peers_cache()

    def _prune_stale_peers(self) -> bool:
        now = time.time()
        ttl = self.peer_ttl
        removed = False
        for name in list(self._discovered_peers.keys()):
            if now - self._discovered_peers[name].last_seen > ttl:
                logger.info("UziMesh peer '%s' expired from LAN discovery cache.", name)
                del self._discovered_peers[name]
                removed = True
        if removed:
            self._write_peers_cache()
        return removed

    def get_peers(self) -> dict[str, PeerInfo]:
        """Return merged view of discovered + static peers (excluding self)."""
        self._prune_stale_peers()
        merged: dict[str, PeerInfo] = {}
        for name, p in self._discovered_peers.items():
            if name != self.node_name:
                merged[name] = p

        static_peers = load_static_peers(self.peers_file)
        for name, sp in static_peers.items():
            if name == self.node_name:
                continue
            if name in merged:
                # Keep live last_seen & discovered os/desc if static didn't provide them
                live = merged[name]
                merged[name] = PeerInfo(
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
                merged[name] = sp
        return merged

    def _write_peers_cache(self) -> None:
        """Persist current peer map to disk so short-lived CLI helpers can read it."""
        try:
            self.peers_cache_file.parent.mkdir(parents=True, exist_ok=True)
            data = {
                "node": self.node_name,
                "updated_at": time.time(),
                "peers": {name: p.to_dict() for name, p in self.get_peers().items()},
            }
            tmp_path = self.peers_cache_file.with_suffix(".tmp")
            tmp_path.write_text(json.dumps(data, ensure_ascii=False, indent=2), encoding="utf-8")
            for attempt in range(3):
                try:
                    os.replace(tmp_path, self.peers_cache_file)
                    break
                except PermissionError:
                    if attempt == 2:
                        raise
                    time.sleep(0.03 * (attempt + 1))
        except Exception as e:
            logger.debug("Failed to write mesh peers cache: %s", e)

    # ------------------------------------------------------------------
    # HTTP Middleware & Endpoints
    # ------------------------------------------------------------------

    @web.middleware
    async def _security_middleware(self, request: web.Request, handler):
        if not is_ip_allowed(request.remote, self.allowed_networks):
            logger.warning("UziMesh rejected request from disallowed IP: %s", request.remote)
            return web.json_response({"error": "forbidden_ip"}, status=403)

        body = await request.read()
        if not verify_hmac_headers(
            method=request.method,
            path_qs=request.rel_url.raw_path_qs,
            body=body,
            headers=request.headers,
            expected_token=self.token,
            seen_nonces=self._seen_nonces,
        ):
            logger.warning("UziMesh rejected unauthorized/invalid HMAC request from %s", request.remote)
            return web.json_response({"error": "unauthorized"}, status=401)

        req_nonce = request.headers.get("X-Mesh-Nonce", "")
        resp = await handler(request)
        if isinstance(resp, web.Response):
            raw_body = bytes(resp.body) if resp.body is not None else b""
            resp.headers["X-Mesh-Response-Signature"] = build_response_hmac_signature(
                method=request.method,
                path_qs=request.rel_url.raw_path_qs,
                req_nonce=req_nonce,
                status_code=resp.status,
                body=raw_body,
                token=self.token,
            )
        return resp

    async def _handle_health(self, request: web.Request) -> web.Response:
        active = sum(1 for j in self._jobs.values() if j.status == "running")
        return web.json_response({
            "status": "ok",
            "node": self.node_name,
            "os": self.os_name,
            "desc": self.node_desc,
            "port": self.port,
            "uptime_seconds": round(max(0.0, time.time() - self._started_at), 1),
            "active_jobs": active,
            "max_hops": self.max_hops,
        })

    async def _handle_peers(self, request: web.Request) -> web.Response:
        peers = self.get_peers()
        return web.json_response({
            "node": self.node_name,
            "peers": {name: p.to_dict() for name, p in peers.items()},
        })

    async def _handle_list_tasks(self, request: web.Request) -> web.Response:
        jobs_sorted = sorted(self._jobs.values(), key=lambda j: j.created_at, reverse=True)
        return web.json_response({
            "node": self.node_name,
            "tasks": [j.to_dict(self.node_name) for j in jobs_sorted[:30]],
        })

    async def _handle_create_task(self, request: web.Request) -> web.Response:
        try:
            body = await request.json()
        except Exception:
            return web.json_response({"error": "invalid_json"}, status=400)

        if not isinstance(body, dict):
            return web.json_response({"error": "invalid_body"}, status=400)

        prompt = str(body.get("prompt", "")).strip()
        if not prompt:
            return web.json_response({"error": "prompt_required"}, status=400)

        from_node = str(body.get("from_node", "unknown")).strip().lower() or "unknown"

        try:
            hop = int(body.get("hop", 1))
        except (TypeError, ValueError):
            hop = 1
        if hop < 1:
            hop = 1

        try:
            req_max_hops = int(body.get("max_hops", self.max_hops))
        except (TypeError, ValueError):
            req_max_hops = self.max_hops
        effective_max_hops = max(1, min(req_max_hops, self.max_hops))

        if hop > effective_max_hops:
            logger.warning(
                "UziMesh loop protection triggered: from=%s hop=%d > max_hops=%d",
                from_node,
                hop,
                effective_max_hops,
            )
            return web.json_response(
                {
                    "error": "hop_limit_exceeded",
                    "message": f"Loop protection: hop {hop} exceeds max_hops {effective_max_hops}.",
                },
                status=400,
            )

        cwd = body.get("cwd")
        cwd_str = str(cwd).strip() if cwd else None
        conversation_id = body.get("conversation_id")
        conv_str = str(conversation_id).strip() if conversation_id else None

        try:
            wait_seconds = float(body.get("wait_seconds", 0))
        except (TypeError, ValueError):
            wait_seconds = 0.0
        wait_seconds = max(0.0, min(wait_seconds, 30.0))

        job_id = uuid.uuid4().hex[:8]
        job = MeshJob(
            job_id=job_id,
            from_node=from_node,
            prompt=prompt,
            hop=hop,
            max_hops=effective_max_hops,
            cwd=cwd_str,
            conversation_id=conv_str,
        )
        self._jobs[job_id] = job
        self._prune_old_jobs()

        job.task = asyncio.create_task(self._execute_job(job))

        if wait_seconds > 0:
            try:
                await asyncio.wait_for(job.done_event.wait(), timeout=wait_seconds)
            except asyncio.TimeoutError:
                pass

        status_code = 200 if job.done_event.is_set() else 202
        return web.json_response(job.to_dict(self.node_name), status=status_code)

    async def _handle_get_task(self, request: web.Request) -> web.Response:
        job_id = request.match_info.get("job_id", "").strip()
        job = self._jobs.get(job_id)
        if not job:
            return web.json_response({"error": "not_found"}, status=404)
        return web.json_response(job.to_dict(self.node_name))

    async def _handle_cancel_task(self, request: web.Request) -> web.Response:
        job_id = request.match_info.get("job_id", "").strip()
        cancelled = await self.cancel_job(job_id)
        if cancelled is None:
            return web.json_response({"error": "not_found"}, status=404)
        job = self._jobs[job_id]
        return web.json_response({
            "cancelled": cancelled,
            "job": job.to_dict(self.node_name),
        })

    # ------------------------------------------------------------------
    # Job Execution & Telegram Notification
    # ------------------------------------------------------------------

    def _prune_old_jobs(self) -> None:
        if len(self._jobs) <= MAX_STORED_JOBS:
            return
        finished = sorted(
            (j for j in self._jobs.values() if j.status != "running"),
            key=lambda j: j.finished_at or j.created_at,
        )
        excess = len(self._jobs) - MAX_STORED_JOBS
        for job in finished[:excess]:
            self._jobs.pop(job.job_id, None)

    def _build_mesh_prompt(self, job: MeshJob) -> str:
        if job.hop >= job.max_hops:
            delegation_rule = (
                "HOP LIMIT REACHED: Do NOT delegate or call mesh_helper to contact other nodes. "
                "Answer directly using only your local tools."
            )
        else:
            delegation_rule = (
                f"Only delegate to another peer if strictly necessary, and if you do, pass "
                f"'--hop {job.hop + 1} --max-hops {job.max_hops}' to 'python -m src.mesh_helper ask'."
            )

        prefix = (
            f"[UziMesh Inter-Agent Request: You are UziClaw on node '{self.node_name}' ({self.os_name}). "
            f"This request was sent by peer agent '{job.from_node}' (job {job.job_id}, hop {job.hop}/{job.max_hops}). "
            f"Provide a clear, factual, concise response directly answering the peer agent's request. "
            f"Do NOT send thank-you or conversational bounce-back messages. {delegation_rule}]\n\n"
        )
        return f"{prefix}{job.prompt}"

    def _resolve_notification_chats(self) -> list[int]:
        if self.notify_chat_id is not None:
            return [self.notify_chat_id]
        if FORUM_GROUP_ID is not None:
            return [FORUM_GROUP_ID]
        chat_ids: list[int] = []
        for entry in load_authorized_users():
            try:
                chat_ids.append(int(entry))
            except ValueError:
                pass
        return chat_ids

    async def _is_forum_chat(self, chat_id: int) -> bool:
        """Return True if chat_id is a Telegram forum supergroup supporting dedicated topics."""
        if FORUM_GROUP_ID is not None and chat_id == FORUM_GROUP_ID:
            return True
        if chat_id in self._forum_chat_cache:
            return self._forum_chat_cache[chat_id]
        is_forum = False
        if self._bot is not None:
            get_chat = getattr(self._bot, "get_chat", None)
            if callable(get_chat):
                try:
                    res = get_chat(chat_id)
                    chat_obj = await res if inspect.isawaitable(res) else res
                    is_forum = getattr(chat_obj, "is_forum", False) is True
                except Exception as e:
                    logger.debug("Could not inspect chat %s for forum support: %s", chat_id, e)
        self._forum_chat_cache[chat_id] = is_forum
        return is_forum

    def _build_mesh_topic_name(self, job: MeshJob) -> str:
        """Build a compact Telegram forum topic title like '[D->F] Prompt summary'."""
        from .handlers import forum_helper as fh

        from_abbr = fh.abbreviate_node_name(job.from_node)
        to_abbr = fh.abbreviate_node_name(self.node_name, topic_prefix=fh.TOPIC_NAME_PREFIX or None)
        prefix = f"[{from_abbr}->{to_abbr}] "
        summary = fh.generate_topic_name(job.prompt, default_prefix="UziMesh")
        title = f"{prefix}{summary}"
        if len(title) > 128:
            title = title[:125] + "..."
        return title

    def _remember_conv_topic(self, chat_id: int, conversation_id: str, thread_id: int) -> None:
        if not conversation_id or thread_id <= 1:
            return
        if len(self._conv_topics) >= 500:
            self._conv_topics.pop(next(iter(self._conv_topics)), None)
        self._conv_topics[(chat_id, conversation_id)] = thread_id

    def _find_existing_mesh_topic(self, chat_id: int, conversation_id: Optional[str]) -> Optional[int]:
        if not conversation_id:
            return None
        cached = self._conv_topics.get((chat_id, conversation_id))
        if cached and cached > 1:
            return cached
        if self._session_manager is not None:
            finder = getattr(self._session_manager, "find_topic_for_conversation", None)
            if callable(finder):
                try:
                    found = finder(conversation_id)
                    if isinstance(found, int) and found > 1:
                        self._remember_conv_topic(chat_id, conversation_id, found)
                        return found
                except Exception as e:
                    logger.debug("Error looking up topic for mesh conversation %s: %s", conversation_id, e)
        return None

    async def _create_mesh_topic(self, chat_id: int, job: MeshJob) -> Optional[int]:
        from .handlers.forum_helper import (
            FORUM_TOPIC_ICONS,
            create_forum_topic_with_retry,
        )

        topic_name = self._build_mesh_topic_name(job)
        topic = await create_forum_topic_with_retry(
            bot=self._bot,
            chat_id=chat_id,
            name=topic_name,
            icon_custom_emoji_id=FORUM_TOPIC_ICONS["ai"],
        )
        thread_id = getattr(topic, "message_thread_id", None) if topic else None
        if isinstance(thread_id, int) and thread_id > 1:
            if self._session_manager is not None and hasattr(self._session_manager, "claim_topic"):
                try:
                    self._session_manager.claim_topic(chat_id, thread_id)
                except Exception as e:
                    logger.debug("Failed to claim mesh topic %s:%s: %s", chat_id, thread_id, e)
            if job.conversation_id:
                self._remember_conv_topic(chat_id, job.conversation_id, thread_id)
            return thread_id
        return None

    async def _resolve_or_create_mesh_topic(self, chat_id: int, job: MeshJob) -> tuple[Optional[int], bool]:
        """Return (thread_id, was_reused) for a forum chat, or (None, False) for non-forum chats."""
        if not await self._is_forum_chat(chat_id):
            return None, False
        existing = self._find_existing_mesh_topic(chat_id, job.conversation_id)
        if existing is not None:
            return existing, True
        created = await self._create_mesh_topic(chat_id, job)
        return created, False

    def _bind_mesh_session(self, job: MeshJob) -> None:
        """Link created/reused forum topics to the mesh job's conversation so users can reply directly."""
        if not job.forum_topics:
            return
        for cid, thread_id in job.forum_topics.items():
            if job.conversation_id:
                self._remember_conv_topic(cid, job.conversation_id, thread_id)
            if self._session_manager is not None:
                try:
                    session = self._session_manager.get_session(cid, thread_id)
                    changed = False
                    if job.conversation_id and session.conversation_id != job.conversation_id:
                        session.conversation_id = job.conversation_id
                        changed = True
                    if session.forum_topic_id != thread_id:
                        session.forum_topic_id = thread_id
                        changed = True
                    if job.cwd and session.cwd != job.cwd:
                        session.cwd = job.cwd
                        changed = True
                    if changed:
                        self._session_manager.save_session(session)
                except Exception as e:
                    logger.debug("Failed to bind mesh session for %s:%s: %s", cid, thread_id, e)

    async def _send_mesh_chunks(
        self,
        chat_id: int,
        chunks: list[str],
        thread_id: Optional[int],
        markup: Any,
    ) -> Optional[Any]:
        last_msg = None
        for idx, chunk in enumerate(chunks):
            is_last = idx == len(chunks) - 1
            msg = await safe_send(
                self._bot,
                chat_id=chat_id,
                text=chunk,
                thread_id=thread_id,
                reply_markup=markup if is_last else None,
                parse_mode="HTML",
            )
            if msg is None:
                return None if idx == 0 else last_msg
            last_msg = msg
        return last_msg

    async def _notify_job_started(self, job: MeshJob) -> None:
        if not self.notify_telegram or not self._bot:
            return
        chat_ids = self._resolve_notification_chats()
        if not chat_ids:
            return

        from telegram import InlineKeyboardButton, InlineKeyboardMarkup

        markup = InlineKeyboardMarkup([
            [InlineKeyboardButton(f"⏹️ Cancelar job {job.job_id}", callback_data=f"mesh_cancel_job:{job.job_id}")]
        ])
        header = (
            f"🔗 <b>[UziMesh]</b> <code>{html.escape(job.from_node, quote=False)}</code> → "
            f"<code>{html.escape(self.node_name, quote=False)}</code> "
            f"<i>(hop {job.hop}/{job.max_hops})</i>"
        )
        footer = f"⏳ Executando job <code>{html.escape(job.job_id, quote=False)}</code>..."
        chunks = _format_mesh_notification_chunks(
            header_html=header,
            sections=[("📝 ", job.prompt, "i")],
            footer_html=footer,
        )
        for cid in chat_ids:
            try:
                thread_id, was_reused = await self._resolve_or_create_mesh_topic(cid, job)
                last_msg = await self._send_mesh_chunks(cid, chunks, thread_id, markup)

                # If a reused forum topic was manually deleted in Telegram, recreate it and retry once
                if last_msg is None and was_reused and thread_id is not None:
                    if job.conversation_id:
                        self._conv_topics.pop((cid, job.conversation_id), None)
                    thread_id = await self._create_mesh_topic(cid, job)
                    if thread_id is not None:
                        last_msg = await self._send_mesh_chunks(cid, chunks, thread_id, markup)

                if thread_id is not None:
                    job.forum_topics[cid] = thread_id
                if last_msg:
                    job.telegram_messages.append((cid, thread_id, last_msg))
            except Exception as e:
                logger.debug("Failed to send mesh start notification to chat %s: %s", cid, e)

    async def _notify_job_finished(self, job: MeshJob) -> None:
        if not self.notify_telegram or not job.telegram_messages:
            return

        duration = (job.finished_at or time.time()) - job.created_at

        if job.status == "done":
            header = (
                f"✅ <b>[UziMesh]</b> <code>{html.escape(job.from_node, quote=False)}</code> → "
                f"<code>{html.escape(self.node_name, quote=False)}</code> "
                f"<i>(hop {job.hop}/{job.max_hops} • {duration:.1f}s)</i>"
            )
            sections = [
                ("📝 ", job.prompt, "i"),
                ("💬 ", job.response or "(sem resposta)", None),
            ]
        elif job.status == "cancelled":
            header = (
                f"⏹️ <b>[UziMesh]</b> <code>{html.escape(job.from_node, quote=False)}</code> → "
                f"<code>{html.escape(self.node_name, quote=False)}</code> "
                f"<i>(job {html.escape(job.job_id, quote=False)} cancelado após {duration:.1f}s)</i>"
            )
            sections = [("📝 ", job.prompt, "i")]
        else:
            header = (
                f"❌ <b>[UziMesh]</b> <code>{html.escape(job.from_node, quote=False)}</code> → "
                f"<code>{html.escape(self.node_name, quote=False)}</code> "
                f"<i>(erro após {duration:.1f}s)</i>"
            )
            sections = [
                ("📝 ", job.prompt, "i"),
                ("⚠️ ", job.error or "erro desconhecido", None),
            ]

        chunks = _format_mesh_notification_chunks(header_html=header, sections=sections)

        for entry in job.telegram_messages:
            thread_id: Optional[int] = None
            if isinstance(entry, tuple) and len(entry) == 3:
                cid, thread_id, msg = entry
            elif isinstance(entry, tuple) and len(entry) == 2:
                cid, msg = entry
                thread_id = job.forum_topics.get(cid)
            else:
                msg = entry
                cid = getattr(msg, "chat_id", None)
                thread_id = job.forum_topics.get(cid) if cid is not None else None
            try:
                await safe_edit(msg, chunks[0], parse_mode="HTML", reply_markup=None)
                if len(chunks) > 1 and self._bot and cid is not None:
                    for extra_chunk in chunks[1:]:
                        await safe_send(
                            self._bot,
                            chat_id=cid,
                            text=extra_chunk,
                            thread_id=thread_id,
                            parse_mode="HTML",
                        )
            except Exception as e:
                logger.debug("Failed to update mesh finish notification: %s", e)

    def _notify_tray(self) -> None:
        try:
            from .tray import notify_tray_state_changed
            notify_tray_state_changed()
        except Exception:
            pass

    async def _execute_job(self, job: MeshJob) -> None:
        runner = self.runner_factory()
        job.runner = runner
        self._notify_tray()

        try:
            await self._notify_job_started(job)
            self._bind_mesh_session(job)

            # In case it was cancelled while sending notification
            if job.status == "cancelled":
                return

            primary_session = None
            if self._session_manager is not None and job.forum_topics:
                primary_cid, primary_tid = next(iter(job.forum_topics.items()))
                try:
                    primary_session = self._session_manager.get_session(primary_cid, primary_tid)
                except Exception as e:
                    logger.debug("Could not fetch session for mesh topic %s:%s: %s", primary_cid, primary_tid, e)

            class _NoOpLock:
                async def __aenter__(self):
                    return self

                async def __aexit__(self, exc_type, exc, tb):
                    return False

            full_prompt = self._build_mesh_prompt(job)
            sem = self._get_job_semaphore()
            async with sem:
                if job.status == "cancelled":
                    return
                session_lock = primary_session.lock if primary_session is not None else _NoOpLock()
                async with session_lock:
                    if job.status == "cancelled":
                        return
                    if primary_session is not None:
                        primary_session.is_busy = True
                    try:
                        result = await runner.run(
                            prompt=full_prompt,
                            conversation_id=job.conversation_id,
                            cwd=job.cwd or (primary_session.cwd if primary_session is not None else None) or DEFAULT_WORKSPACE,
                            autopilot=AUTOPILOT_DEFAULT,
                            mode=DEFAULT_MODE or None,
                            model=DEFAULT_MODEL or None,
                            effort=DEFAULT_EFFORT or None,
                        )
                        if result.get("conversation_id"):
                            job.conversation_id = str(result["conversation_id"])
                        if job.status == "cancelled" or result.get("status") == "CANCELLED":
                            job.status = "cancelled"
                            job.error = result.get("error") or "Cancelled"
                        elif result.get("status") == "SUCCESS":
                            job.status = "done"
                            job.response = str(result.get("response") or "")
                        else:
                            job.status = "error"
                            job.error = str(result.get("error") or "Execution failed")
                            job.response = str(result.get("response") or "")
                        self._bind_mesh_session(job)
                    finally:
                        if primary_session is not None:
                            primary_session.is_busy = False
        except asyncio.CancelledError:
            job.status = "cancelled"
            job.error = job.error or "Cancelled"
        except Exception as e:
            logger.error("UziMesh job %s failed: %s", job.job_id, e, exc_info=True)
            job.status = "error"
            job.error = str(e)
        finally:
            job.finished_at = time.time()
            job.done_event.set()
            self._notify_tray()
            await self._notify_job_finished(job)

    async def cancel_job(self, job_id: str) -> Optional[bool]:
        """Cancel a running mesh job. Returns None if not found, True if cancelled, False if already finished."""
        job = self._jobs.get(job_id)
        if not job:
            return None
        if job.status != "running":
            return False

        job.status = "cancelled"
        job.error = "Cancelled by user or peer"
        if job.runner and job.runner.is_running:
            try:
                await job.runner.cancel()
            except Exception as e:
                logger.debug("Error cancelling mesh runner for job %s: %s", job_id, e)
        if job.task and not job.task.done():
            job.task.cancel()
        return True

    def get_active_jobs(self) -> list[MeshJob]:
        return [j for j in self._jobs.values() if j.status == "running"]


# Module-level singleton used by bot.py and handlers
mesh_service = MeshService()
