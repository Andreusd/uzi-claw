# UziClaw Agent Guidelines

## Build & Graceful Reload
Never kill or restart `uziclaw` synchronously from inside a UziClaw-driven turn (it terminates the active agent). Always use the redeploy scripts, which run tests, build with `--profile fast`, install, and trigger `uziclaw reload` (draining active turns/mesh jobs before exiting cleanly):
- **Linux:** `./scripts/redeploy.sh` (`[--no-test] [--release]`)
- **Windows:** `.\scripts\redeploy.ps1` (`[-NoTest] [-Release]`) — use `.\scripts\install.ps1` for initial PATH/autostart/firewall setup.

## Architecture Quick Reference
- `src/telegram/`: Long-polling (`mod.rs`), Bot API client with 5xx/429 retries (`api.rs`), turn lifecycle & context injection (`chat.rs`), commands & callbacks (`commands.rs`), forum routing (`forum.rs`).
- `src/harness/`: Multi-harness runners (`agy`, `claude`, `codex`).
- `src/mesh/`: LAN agent-to-agent HMAC-authenticated mesh (`server.rs`, `client.rs`, `discovery.rs`).
- `src/web.rs` & `web/index.html`: Uzi HTTPS PWA Web UI (port `8005`, 6-digit PIN auth).
- `src/scheduler.rs`: Persistent SQLite cron/one-shot scheduler reusing topic sessions.
