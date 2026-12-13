"""Tests for UziMesh LAN server, UDP discovery signing, loop protection, notifications, and CLI helper."""

from __future__ import annotations

import asyncio
import json
import sys
import time
from pathlib import Path
from unittest.mock import AsyncMock, MagicMock

import httpx
import pytest

PROJECT_ROOT = Path(__file__).resolve().parents[1]
if str(PROJECT_ROOT) not in sys.path:
    sys.path.insert(0, str(PROJECT_ROOT))

from src.mesh_server import (
    MeshService,
    build_hmac_headers,
    build_response_hmac_signature,
    is_ip_allowed,
    parse_allowed_subnets,
    sign_discovery_payload,
    verify_discovery_payload,
    verify_hmac_headers,
    verify_response_hmac_headers,
)
from src import mesh_helper


class FakeRunner:
    """Deterministic async runner for testing MeshService without spawning agy."""

    def __init__(self, delay: float = 0.02, response: str = "Fake peer answer", status: str = "SUCCESS"):
        self.delay = delay
        self.response = response
        self.status = status
        self.is_running = False
        self.cancelled = False
        self.last_prompt: str = ""
        self.last_conversation_id: str | None = None
        self._cancel_event = asyncio.Event()

    async def cancel(self) -> bool:
        self.cancelled = True
        self._cancel_event.set()
        return True

    async def run(self, prompt: str, conversation_id=None, **kwargs):
        self.last_prompt = prompt
        self.last_conversation_id = conversation_id
        self.is_running = True
        try:
            try:
                await asyncio.wait_for(self._cancel_event.wait(), timeout=self.delay)
                return {"status": "CANCELLED", "response": "", "error": "Cancelled"}
            except asyncio.TimeoutError:
                pass
            if self.cancelled:
                return {"status": "CANCELLED", "response": "", "error": "Cancelled"}
            return {
                "status": self.status,
                "response": self.response,
                "conversation_id": conversation_id or "conv-mesh-123",
                "error": None if self.status == "SUCCESS" else "simulated error",
            }
        finally:
            self.is_running = False


# ---------------------------------------------------------------------------
# Security & Discovery Unit Tests
# ---------------------------------------------------------------------------

def test_subnet_allowlist_ipv4_and_mapped_ipv6():
    nets = parse_allowed_subnets(["127.0.0.1/32", "192.168.0.0/24"])
    assert is_ip_allowed("127.0.0.1", nets)
    assert is_ip_allowed("192.168.0.42", nets)
    assert is_ip_allowed("::ffff:192.168.0.15", nets)
    assert not is_ip_allowed("192.168.1.10", nets)
    assert not is_ip_allowed("8.8.8.8", nets)
    assert not is_ip_allowed("", nets)
    assert not is_ip_allowed("not-an-ip", nets)


def test_hmac_http_signing_tamper_and_replay_protection():
    token = "secret-123"
    body = b'{"prompt":"hello"}'
    seen: dict[str, float] = {}

    headers = build_hmac_headers("POST", "/v1/tasks", body, token)
    # Token itself never appears in any header
    assert all(token not in v for v in headers.values())

    # Valid first use passes
    assert verify_hmac_headers("POST", "/v1/tasks", body, headers, token, seen_nonces=seen)
    # Exact replay with same nonce fails
    assert not verify_hmac_headers("POST", "/v1/tasks", body, headers, token, seen_nonces=seen)

    # Tampered body fails
    h2 = build_hmac_headers("POST", "/v1/tasks", body, token)
    assert not verify_hmac_headers("POST", "/v1/tasks", b'{"prompt":"evil"}', h2, token, seen_nonces=seen)

    # Tampered path fails
    assert not verify_hmac_headers("POST", "/v1/health", body, h2, token, seen_nonces=seen)

    # Wrong token fails
    assert not verify_hmac_headers("POST", "/v1/tasks", body, h2, "wrong-token", seen_nonces=seen)

    # Expired timestamp fails
    old_h = build_hmac_headers("GET", "/v1/health", b"", token, timestamp=int(time.time()) - 180)
    assert not verify_hmac_headers("GET", "/v1/health", b"", old_h, token, seen_nonces=seen)


def test_discovery_hmac_signing_and_replay_protection():
    token = "super-secret-mesh-token"
    pkt = sign_discovery_payload({"type": "announce", "node": "desktop", "port": 8765}, token)

    # Token itself must not appear in the UDP packet
    assert token.encode() not in pkt

    verified = verify_discovery_payload(pkt, token)
    assert verified is not None
    assert verified["node"] == "desktop"
    assert verified["port"] == 8765

    # Wrong token fails
    assert verify_discovery_payload(pkt, "wrong-token") is None

    # Tampered packet fails
    tampered = json.loads(pkt.decode())
    tampered["payload"]["port"] = 9999
    assert verify_discovery_payload(json.dumps(tampered).encode(), token) is None

    # Expired timestamp fails replay check
    old_pkt = sign_discovery_payload(
        {"type": "announce", "node": "desktop", "port": 8765, "ts": int(time.time()) - 300},
        token,
    )
    assert verify_discovery_payload(old_pkt, token, max_clock_skew=60.0) is None


def test_discovery_sender_ip_binding_blocks_cross_ip_replay():
    token = "super-secret-mesh-token"
    pkt = sign_discovery_payload(
        {"type": "announce", "node": "fedora", "port": 8765, "ips": ["192.168.0.21", "192.168.0.29"]},
        token,
    )

    # Matching declared IPv4 (and IPv4-mapped IPv6) passes
    assert verify_discovery_payload(pkt, token, sender_ip="192.168.0.21") is not None
    assert verify_discovery_payload(pkt, token, sender_ip="::ffff:192.168.0.29") is not None

    # Replayed from a different LAN IP is rejected
    assert verify_discovery_payload(pkt, token, sender_ip="192.168.0.99") is None

    # Missing, empty, or malformed ips list rejected when sender_ip enforcement is active
    no_ips_pkt = sign_discovery_payload({"type": "announce", "node": "fedora", "port": 8765}, token)
    assert verify_discovery_payload(no_ips_pkt, token, sender_ip="192.168.0.21") is None

    empty_ips_pkt = sign_discovery_payload({"type": "announce", "node": "fedora", "port": 8765, "ips": []}, token)
    assert verify_discovery_payload(empty_ips_pkt, token, sender_ip="192.168.0.21") is None

    bad_type_pkt = sign_discovery_payload(
        {"type": "announce", "node": "fedora", "port": 8765, "ips": "192.168.0.21"},
        token,
    )
    assert verify_discovery_payload(bad_type_pkt, token, sender_ip="192.168.0.21") is None

    # Probe packets do not require ips
    probe_pkt = sign_discovery_payload({"type": "probe", "node": "yoga"}, token)
    assert verify_discovery_payload(probe_pkt, token, sender_ip="192.168.0.2") is not None


def test_http_response_hmac_signing_and_verification():
    token = "resp-secret"
    body = b'{"status":"ok"}'
    sig = build_response_hmac_signature("GET", "/v1/health", "nonce1234", 200, body, token)
    headers = {"X-Mesh-Response-Signature": sig}

    assert verify_response_hmac_headers("GET", "/v1/health", "nonce1234", 200, body, headers, token)
    assert not verify_response_hmac_headers("GET", "/v1/health", "wrongnonce", 200, body, headers, token)
    assert not verify_response_hmac_headers("GET", "/v1/health", "nonce1234", 500, body, headers, token)
    assert not verify_response_hmac_headers("GET", "/v1/health", "nonce1234", 200, b'{"status":"evil"}', headers, token)
    assert not verify_response_hmac_headers("GET", "/v1/health", "nonce1234", 200, body, headers, "wrong-token")
    assert not verify_response_hmac_headers("GET", "/v1/health", "nonce1234", 200, body, {}, token)

    # Unsigned 200 response rejected by mesh_helper; unsigned 401/403 passed through as auth error
    unsigned_200 = httpx.Response(200, content=body, request=httpx.Request("GET", "http://127.0.0.1:8765/v1/health"))
    with pytest.raises(mesh_helper.MeshResponseAuthError):
        mesh_helper._verify_peer_response("GET", "/v1/health", "nonce1234", unsigned_200, token)

    unsigned_401 = httpx.Response(401, content=b'{"error":"unauthorized"}', request=httpx.Request("GET", "http://127.0.0.1:8765/v1/health"))
    assert mesh_helper._verify_peer_response("GET", "/v1/health", "nonce1234", unsigned_401, token).status_code == 401


# ---------------------------------------------------------------------------
# End-to-End HTTP Server, Jobs, Anti-Loop & Telegram Notification Tests
# ---------------------------------------------------------------------------

def test_mesh_server_http_auth_tasks_and_loop_protection(tmp_path: Path):
    async def _scenario():
        runners: list[FakeRunner] = []

        def factory():
            r = FakeRunner(delay=0.05, response="Build green on desktop!")
            runners.append(r)
            return r

        peers_file = tmp_path / "mesh_peers.json"
        peers_file.write_text(
            json.dumps({"yoga": {"url": "http://192.168.0.50:8765", "os": "windows", "desc": "Laptop"}}),
            encoding="utf-8",
        )
        cache_file = tmp_path / "cache.json"

        sent_msg = MagicMock()
        sent_msg.edit_text = AsyncMock(return_value=sent_msg)
        fake_bot = MagicMock()
        fake_bot.send_message = AsyncMock(return_value=sent_msg)

        svc = MeshService(
            enabled=True,
            node_name="desktop",
            node_desc="Desktop Windows",
            token="tok-abc",
            bind_host="127.0.0.1",
            port=0,
            discovery_enabled=False,
            allowed_subnets=["127.0.0.1/32"],
            max_hops=3,
            notify_telegram=True,
            notify_chat_id=123456,
            peers_file=peers_file,
            peers_cache_file=cache_file,
            runner_factory=factory,
        )

        started = await svc.start(bot=fake_bot)
        assert started is True
        base_url = f"http://127.0.0.1:{svc.port}"

        def signed_get_headers(path: str) -> dict[str, str]:
            return build_hmac_headers("GET", path, b"", "tok-abc")

        def signed_post(path: str, payload: dict) -> tuple[bytes, dict[str, str]]:
            raw = json.dumps(payload, separators=(",", ":")).encode("utf-8")
            hdrs = build_hmac_headers("POST", path, raw, "tok-abc")
            hdrs["Content-Type"] = "application/json"
            return raw, hdrs

        try:
            async with httpx.AsyncClient(timeout=5.0) as client:
                # 1. Missing headers & legacy plaintext Bearer both rejected (and pre-auth 401 is unsigned)
                r_unauth = await client.get(f"{base_url}/v1/health")
                assert r_unauth.status_code == 401
                assert "X-Mesh-Response-Signature" not in r_unauth.headers
                r_bearer = await client.get(
                    f"{base_url}/v1/health",
                    headers={"Authorization": "Bearer tok-abc"},
                )
                assert r_bearer.status_code == 401
                assert "X-Mesh-Response-Signature" not in r_bearer.headers

                # 2. Health succeeds with valid HMAC headers + signed response, and replaying same headers fails
                h_once = signed_get_headers("/v1/health")
                r_health = await client.get(f"{base_url}/v1/health", headers=h_once)
                assert r_health.status_code == 200
                assert verify_response_hmac_headers(
                    "GET",
                    "/v1/health",
                    h_once["X-Mesh-Nonce"],
                    r_health.status_code,
                    r_health.content,
                    r_health.headers,
                    "tok-abc",
                )
                hdata = r_health.json()
                assert hdata["node"] == "desktop"
                assert hdata["status"] == "ok"

                r_replay = await client.get(f"{base_url}/v1/health", headers=h_once)
                assert r_replay.status_code == 401

                # 3. UDP discovery packet merges with static peers (requires matching declared IP)
                spoofed_pkt = sign_discovery_payload(
                    {
                        "type": "announce",
                        "node": "spoofed",
                        "port": 8765,
                        "os": "linux",
                        "desc": "Spoofed replay",
                        "ips": ["192.168.0.21"],
                    },
                    "tok-abc",
                )
                svc.handle_discovery_datagram(spoofed_pkt, "127.0.0.1", 55555, None)
                assert "spoofed" not in svc.get_peers()

                pkt = sign_discovery_payload(
                    {
                        "type": "announce",
                        "node": "fedora",
                        "port": 8765,
                        "os": "linux",
                        "desc": "Home Linux",
                        "ips": ["127.0.0.1"],
                    },
                    "tok-abc",
                )
                svc.handle_discovery_datagram(pkt, "127.0.0.1", 55555, None)
                r_peers = await client.get(f"{base_url}/v1/peers", headers=signed_get_headers("/v1/peers"))
                assert r_peers.status_code == 200
                peers_map = r_peers.json()["peers"]
                assert "fedora" in peers_map
                assert "yoga" in peers_map
                assert peers_map["fedora"]["url"] == "http://127.0.0.1:8765"

                # 4. Run task and wait inline
                raw1, hdrs1 = signed_post(
                    "/v1/tasks",
                    {"from_node": "fedora", "prompt": "Run tests", "hop": 1, "wait_seconds": 5},
                )
                r_task = await client.post(f"{base_url}/v1/tasks", headers=hdrs1, content=raw1)
                assert r_task.status_code == 200
                tdata = r_task.json()
                assert tdata["status"] == "done"
                assert tdata["response"] == "Build green on desktop!"
                assert tdata["conversation_id"] == "conv-mesh-123"
                assert "hop 1/3" in runners[-1].last_prompt

                # Telegram notification was sent on start and edited on finish
                assert fake_bot.send_message.await_count == 1
                assert sent_msg.edit_text.await_count == 1

                # 5. Hop at max_hops injects HOP LIMIT REACHED warning
                raw2, hdrs2 = signed_post(
                    "/v1/tasks",
                    {"from_node": "fedora", "prompt": "Final check", "hop": 3, "wait_seconds": 5},
                )
                r_hop_max = await client.post(f"{base_url}/v1/tasks", headers=hdrs2, content=raw2)
                assert r_hop_max.status_code == 200
                assert "HOP LIMIT REACHED" in runners[-1].last_prompt

                # 6. Exceeding hop limit rejected immediately (loop protection)
                raw3, hdrs3 = signed_post(
                    "/v1/tasks",
                    {"from_node": "fedora", "prompt": "Loop!", "hop": 4},
                )
                r_loop = await client.post(f"{base_url}/v1/tasks", headers=hdrs3, content=raw3)
                assert r_loop.status_code == 400
                assert r_loop.json()["error"] == "hop_limit_exceeded"
        finally:
            await svc.stop()

    asyncio.run(_scenario())


def test_mesh_server_disallowed_subnet_returns_403(tmp_path: Path):
    async def _scenario():
        svc = MeshService(
            enabled=True,
            node_name="fedora",
            token="tok-xyz",
            bind_host="127.0.0.1",
            port=0,
            discovery_enabled=False,
            allowed_subnets=["192.168.0.0/24"],  # 127.0.0.1 intentionally excluded
            notify_telegram=False,
            peers_file=tmp_path / "none.json",
            peers_cache_file=tmp_path / "cache.json",
        )
        await svc.start()
        try:
            async with httpx.AsyncClient(timeout=5.0) as client:
                r = await client.get(
                    f"http://127.0.0.1:{svc.port}/v1/health",
                    headers=build_hmac_headers("GET", "/v1/health", b"", "tok-xyz"),
                )
                assert r.status_code == 403
                assert "X-Mesh-Response-Signature" not in r.headers
        finally:
            await svc.stop()

    asyncio.run(_scenario())


def test_mesh_server_async_job_cancel(tmp_path: Path):
    async def _scenario():
        svc = MeshService(
            enabled=True,
            node_name="desktop",
            token="tok-cancel",
            bind_host="127.0.0.1",
            port=0,
            discovery_enabled=False,
            allowed_subnets=["127.0.0.1/32"],
            notify_telegram=False,
            peers_file=tmp_path / "none.json",
            peers_cache_file=tmp_path / "cache.json",
            runner_factory=lambda: FakeRunner(delay=10.0),
        )
        await svc.start()
        base_url = f"http://127.0.0.1:{svc.port}"
        try:
            async with httpx.AsyncClient(timeout=5.0) as client:
                raw = json.dumps({"from_node": "fedora", "prompt": "Long job", "wait_seconds": 0}, separators=(",", ":")).encode()
                hdrs = build_hmac_headers("POST", "/v1/tasks", raw, "tok-cancel")
                hdrs["Content-Type"] = "application/json"
                r = await client.post(f"{base_url}/v1/tasks", headers=hdrs, content=raw)
                assert r.status_code == 202
                job_id = r.json()["job_id"]
                assert r.json()["status"] == "running"

                # Cancel it
                cancel_path = f"/v1/tasks/{job_id}/cancel"
                rc = await client.post(
                    f"{base_url}{cancel_path}",
                    headers=build_hmac_headers("POST", cancel_path, b"", "tok-cancel"),
                )
                assert rc.status_code == 200
                assert rc.json()["cancelled"] is True

                await asyncio.sleep(0.05)
                get_path = f"/v1/tasks/{job_id}"
                rs = await client.get(
                    f"{base_url}{get_path}",
                    headers=build_hmac_headers("GET", get_path, b"", "tok-cancel"),
                )
                assert rs.status_code == 200
                assert rs.json()["status"] == "cancelled"
        finally:
            await svc.stop()

    asyncio.run(_scenario())


def test_mesh_helper_cli_against_live_server(tmp_path: Path, monkeypatch, capsys):
    """Run mesh_helper ask/status/peers CLI against a real local MeshService in a background thread."""
    import threading

    loop = asyncio.new_event_loop()
    svc = MeshService(
        enabled=True,
        node_name="desktop",
        node_desc="Windows PC",
        token="tok-cli",
        bind_host="127.0.0.1",
        port=0,
        discovery_enabled=False,
        allowed_subnets=["127.0.0.1/32"],
        notify_telegram=False,
        peers_file=tmp_path / "server_peers.json",
        peers_cache_file=tmp_path / "server_cache.json",
        runner_factory=lambda: FakeRunner(delay=0.02, response="Hello from Desktop CLI test"),
    )

    ready = threading.Event()

    def _run_server():
        asyncio.set_event_loop(loop)
        loop.run_until_complete(svc.start())
        ready.set()
        loop.run_forever()

    t = threading.Thread(target=_run_server, daemon=True)
    t.start()
    assert ready.wait(timeout=5.0)

    try:
        peers_file = tmp_path / "client_peers.json"
        peers_file.write_text(
            json.dumps({"desktop": {"url": f"http://127.0.0.1:{svc.port}", "os": "windows", "desc": "Windows PC"}}),
            encoding="utf-8",
        )
        monkeypatch.setattr(mesh_helper, "MESH_TOKEN", "tok-cli")
        monkeypatch.setattr(mesh_helper, "MESH_NODE_NAME", "fedora")
        monkeypatch.setattr(mesh_helper, "MESH_DISCOVERY_ENABLED", False)
        monkeypatch.setattr(mesh_helper, "MESH_PEERS_FILE", peers_file)
        monkeypatch.setattr(mesh_helper, "MESH_PEERS_CACHE_FILE", tmp_path / "empty_cache.json")
        monkeypatch.setattr(mesh_helper, "MESH_PORT", 1)  # no local daemon on port 1

        rc = mesh_helper.main(["ask", "--to", "desktop", "--prompt", "Ping?", "--json"])
        assert rc == 0
        out = json.loads(capsys.readouterr().out)
        assert out["status"] == "done"
        assert out["response"] == "Hello from Desktop CLI test"

        rc_peers = mesh_helper.main(["peers", "--json"])
        assert rc_peers == 0
        pdata = json.loads(capsys.readouterr().out)
        assert pdata["peers"][0]["name"] == "desktop"
        assert pdata["peers"][0]["online"] is True
    finally:
        fut = asyncio.run_coroutine_threadsafe(svc.stop(), loop)
        fut.result(timeout=5.0)
        loop.call_soon_threadsafe(loop.stop)
        t.join(timeout=5.0)
        loop.close()


def test_build_prompt_with_context_includes_mesh_hint(monkeypatch):
    from src.handlers import chat as chat_mod

    fake_mesh = MagicMock()
    fake_mesh.is_running = True
    fake_mesh.node_name = "fedora"
    fake_peer = MagicMock()
    fake_peer.desc = "Windows GPU PC"
    fake_peer.os = "windows"
    fake_mesh.get_peers.return_value = {"desktop": fake_peer}

    monkeypatch.setattr(chat_mod, "mesh_service", fake_mesh)
    res = chat_mod.build_prompt_with_context("Check desktop", is_first_turn=True)
    assert "UziMesh" in res
    assert "node 'fedora'" in res
    assert "desktop (Windows GPU PC)" in res
    assert "python -m src.mesh_helper ask" in res


def test_mesh_telegram_notifications_do_not_truncate_and_chunk_long_messages(tmp_path: Path):
    async def _scenario():
        long_prompt = "Line 1: " + ("A" * 500) + "\nLine 2: END_OF_PROMPT"
        long_response = "Start response: " + ("B" * 4200) + "\nEND_OF_RESPONSE"

        sent_texts: list[str] = []
        edited_texts: list[str] = []

        sent_msg = MagicMock()
        async def _fake_edit(text, **kwargs):
            edited_texts.append(text)
            return sent_msg
        sent_msg.edit_text = AsyncMock(side_effect=_fake_edit)

        fake_bot = MagicMock()
        async def _fake_send(chat_id, text, **kwargs):
            sent_texts.append(text)
            return sent_msg
        fake_bot.send_message = AsyncMock(side_effect=_fake_send)

        svc = MeshService(
            enabled=True,
            node_name="yoga",
            token="tok-notif",
            bind_host="127.0.0.1",
            port=0,
            discovery_enabled=False,
            allowed_subnets=["127.0.0.1/32"],
            notify_telegram=True,
            notify_chat_id=740821374,
            peers_file=tmp_path / "none.json",
            peers_cache_file=tmp_path / "cache.json",
            runner_factory=lambda: FakeRunner(delay=0.01, response=long_response),
        )
        await svc.start(bot=fake_bot)
        try:
            async with httpx.AsyncClient(timeout=5.0) as client:
                raw = json.dumps(
                    {"from_node": "fedora", "prompt": long_prompt, "hop": 1, "wait_seconds": 5},
                    separators=(",", ":"),
                ).encode("utf-8")
                hdrs = build_hmac_headers("POST", "/v1/tasks", raw, "tok-notif")
                hdrs["Content-Type"] = "application/json"
                r = await client.post(f"http://127.0.0.1:{svc.port}/v1/tasks", headers=hdrs, content=raw)
                assert r.status_code == 200

            # Start notification contained the full prompt (no 220-char truncation)
            assert any("END_OF_PROMPT" in t for t in sent_texts)

            # Finish edit + overflow follow-up messages contain both full prompt and full response
            finished_combined = "\n".join(edited_texts + sent_texts[1:])
            assert "END_OF_PROMPT" in finished_combined
            assert "END_OF_RESPONSE" in finished_combined
            assert all(len(t) <= 4096 for t in sent_texts + edited_texts)
        finally:
            await svc.stop()

    asyncio.run(_scenario())


def test_mesh_concurrency_semaphore_and_queued_cancellation(tmp_path: Path):
    async def _scenario():
        active_now = 0
        max_active = 0

        class CountingRunner(FakeRunner):
            async def run(self, prompt: str, conversation_id=None, **kwargs):
                nonlocal active_now, max_active
                active_now += 1
                max_active = max(max_active, active_now)
                try:
                    return await super().run(prompt, conversation_id=conversation_id, **kwargs)
                finally:
                    active_now -= 1

        svc = MeshService(
            enabled=True,
            node_name="desktop",
            token="tok-sem",
            bind_host="127.0.0.1",
            port=0,
            discovery_enabled=False,
            allowed_subnets=["127.0.0.1/32"],
            notify_telegram=False,
            peers_file=tmp_path / "none.json",
            peers_cache_file=tmp_path / "cache.json",
            runner_factory=lambda: CountingRunner(delay=0.25, response="ok"),
            max_concurrent_jobs=1,
        )
        await svc.start()
        try:
            async with httpx.AsyncClient(timeout=5.0) as client:
                async def _submit(p: str):
                    raw = json.dumps(
                        {"from_node": "fedora", "prompt": p, "hop": 1, "wait_seconds": 0},
                        separators=(",", ":"),
                    ).encode("utf-8")
                    hdrs = build_hmac_headers("POST", "/v1/tasks", raw, "tok-sem")
                    hdrs["Content-Type"] = "application/json"
                    r = await client.post(f"http://127.0.0.1:{svc.port}/v1/tasks", headers=hdrs, content=raw)
                    assert r.status_code == 202
                    return r.json()["job_id"]

                j1 = await _submit("job 1")
                j2 = await _submit("job 2")
                j3 = await _submit("job 3")

                await asyncio.sleep(0.05)
                assert max_active == 1

                # Cancel j3 while queued behind semaphore
                cancelled = await svc.cancel_job(j3)
                assert cancelled is True
                await asyncio.wait_for(svc._jobs[j3].done_event.wait(), timeout=2.0)
                assert svc._jobs[j3].status == "cancelled"

                await asyncio.wait_for(svc._jobs[j1].done_event.wait(), timeout=3.0)
                await asyncio.wait_for(svc._jobs[j2].done_event.wait(), timeout=3.0)
                assert svc._jobs[j1].status == "done"
                assert svc._jobs[j2].status == "done"
                assert max_active == 1
        finally:
            await svc.stop()

    asyncio.run(_scenario())


def test_mesh_dedicated_forum_topic_continuity_overflow_and_deleted_recovery(tmp_path: Path, monkeypatch):
    from src import mesh_server as ms_mod
    from src.handlers import forum_helper as fh_mod
    from src.handlers.forum_helper import FORUM_TOPIC_ICONS
    from src.session_manager import SessionManager

    async def _scenario():
        forum_id = -100999888777
        monkeypatch.setattr(ms_mod, "FORUM_GROUP_ID", forum_id)
        monkeypatch.setattr(fh_mod, "TOPIC_NAME_PREFIX", "")

        sm = SessionManager(db_path=tmp_path / "sessions.db")

        created_topics: list[dict] = []
        next_topic_id = [500]
        deleted_topics: set[int] = set()
        sent_calls: list[dict] = []
        edited_calls: list[str] = []

        async def _fake_create_topic(**kwargs):
            tid = next_topic_id[0]
            next_topic_id[0] += 1
            created_topics.append({"tid": tid, **kwargs})
            t = MagicMock()
            t.message_thread_id = tid
            return t

        async def _fake_send_message(chat_id, text, **kwargs):
            tid = kwargs.get("message_thread_id")
            if tid in deleted_topics:
                from telegram.error import BadRequest
                raise BadRequest("Message thread not found")
            sent_calls.append({"chat_id": chat_id, "thread_id": tid, "text": text})
            msg = MagicMock()
            msg.chat_id = chat_id
            async def _fake_edit(edit_text, **ek):
                edited_calls.append(edit_text)
                return msg
            msg.edit_text = AsyncMock(side_effect=_fake_edit)
            return msg

        fake_bot = MagicMock()
        fake_bot.create_forum_topic = AsyncMock(side_effect=_fake_create_topic)
        fake_bot.unpin_all_forum_topic_messages = AsyncMock()
        fake_bot.send_message = AsyncMock(side_effect=_fake_send_message)

        long_response = "Detailed answer: " + ("X" * 4300) + " TAIL_MARKER"
        svc = MeshService(
            enabled=True,
            node_name="fedora",
            token="tok-topic",
            bind_host="127.0.0.1",
            port=0,
            discovery_enabled=False,
            allowed_subnets=["127.0.0.1/32"],
            notify_telegram=True,
            notify_chat_id=forum_id,
            peers_file=tmp_path / "none.json",
            peers_cache_file=tmp_path / "cache.json",
            runner_factory=lambda: FakeRunner(delay=0.01, response=long_response),
        )
        await svc.start(bot=fake_bot, session_manager=sm)
        try:
            async with httpx.AsyncClient(timeout=5.0) as client:
                def _post(payload: dict):
                    raw = json.dumps(payload, separators=(",", ":")).encode("utf-8")
                    hdrs = build_hmac_headers("POST", "/v1/tasks", raw, "tok-topic")
                    hdrs["Content-Type"] = "application/json"
                    return client.post(f"http://127.0.0.1:{svc.port}/v1/tasks", headers=hdrs, content=raw)

                # 1. First turn creates a dedicated topic with AI icon & peer prefix, keeps overflow in same topic
                r1 = await _post({
                    "from_node": "andreusd-yoga",
                    "prompt": "Inspect autostart implementation",
                    "cwd": "/tmp/project",
                    "wait_seconds": 5,
                })
                assert r1.status_code == 200
                cid = r1.json()["conversation_id"]
                assert cid == "conv-mesh-123"

                assert len(created_topics) == 1
                assert created_topics[0]["tid"] == 500
                assert created_topics[0]["name"].startswith("[Y->F] ")
                assert created_topics[0]["icon_custom_emoji_id"] == FORUM_TOPIC_ICONS["ai"]

                # Both start message and overflow finish chunks targeted thread_id=500 (never General)
                assert len(sent_calls) >= 2
                assert all(c["thread_id"] == 500 for c in sent_calls)
                assert any("TAIL_MARKER" in c["text"] for c in sent_calls)

                # Session manager bound (forum_id, 500) -> conv-mesh-123 + cwd for interactive user replies
                bound_session = sm.get_session(forum_id, 500)
                assert bound_session.conversation_id == "conv-mesh-123"
                assert bound_session.forum_topic_id == 500
                assert bound_session.cwd == "/tmp/project"
                assert sm.find_topic_for_conversation("conv-mesh-123") == 500

                # 2. Follow-up turn with same conversation_id reuses topic 500 (no new topic created)
                prev_send_count = len(sent_calls)
                r2 = await _post({
                    "from_node": "andreusd-yoga",
                    "prompt": "Follow up question",
                    "conversation_id": "conv-mesh-123",
                    "wait_seconds": 5,
                })
                assert r2.status_code == 200
                assert len(created_topics) == 1
                assert all(c["thread_id"] == 500 for c in sent_calls[prev_send_count:])

                # 3. If user deleted topic 500 in Telegram, next follow-up recreates topic 501 cleanly
                deleted_topics.add(500)
                prev_send_count = len(sent_calls)
                r3 = await _post({
                    "from_node": "andreusd-yoga",
                    "prompt": "After topic deletion",
                    "conversation_id": "conv-mesh-123",
                    "wait_seconds": 5,
                })
                assert r3.status_code == 200
                assert len(created_topics) == 2
                assert created_topics[1]["tid"] == 501
                assert all(c["thread_id"] == 501 for c in sent_calls[prev_send_count:])
                assert sm.get_session(forum_id, 501).conversation_id == "conv-mesh-123"
        finally:
            await svc.stop()

    asyncio.run(_scenario())
