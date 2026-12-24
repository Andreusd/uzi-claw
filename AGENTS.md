# UziClaw Agent Guidelines

## Fast Build & Zero-Race Reload (Linux)
- Always use `./scripts/redeploy.sh` when applying changes to UziClaw:
  - Runs unit tests (`cargo test --bin uziclaw --quiet`), builds with `--profile fast --bin uziclaw` (~4–20s incremental vs ~2m full LTO), installs atomically to `~/.local/bin/uziclaw`, and calls `uziclaw reload`.
  - Pass `--no-test` to skip unit tests or `--release` for a full LTO distribution build.
- **Never** run `systemctl --user restart uziclaw.service` synchronously from inside a UziClaw-driven turn — it kills the active agent process. `uziclaw reload` sends `SIGUSR1` strictly to `MainPID` (`--kill-who=main`), pauses Telegram polling, drains all active turns/jobs, and exits cleanly so `systemd` respawns in 1s.

## Windows
- Use `scripts/install.ps1` for builds and installation (`uziclaw.exe` + hidden `uziclaww.exe` launcher).
- `uziclaw reload` works cross-platform via `%APPDATA%\uziclaw\.reload_requested`.

## Architecture Quick Reference
- `src/telegram/`: Telegram long-polling (`mod.rs`), Bot API client with 5xx/429 retries (`api.rs`), turn lifecycle & context injection (`chat.rs`), commands & callbacks (`commands.rs`), forum routing (`forum.rs`).
- `src/harness/`: Multi-harness runners (`agy`, `claude`, `codex`).
- `src/mesh/`: LAN agent-to-agent HMAC-authenticated mesh (`server.rs`, `client.rs`, `discovery.rs`).
- `src/web.rs` & `web/index.html`: Uzi HTTPS PWA Web UI (port `8005`, 6-digit PIN auth).
- `src/scheduler.rs`: Persistent SQLite cron/one-shot scheduler reusing topic sessions.
