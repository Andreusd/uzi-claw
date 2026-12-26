# UziClaw Agent Guidelines

## Fast Build & Zero-Race Reload (Linux)
- Always use `./scripts/redeploy.sh` when applying changes to UziClaw:
  - Runs unit tests (`cargo test --bin uziclaw --quiet`), builds with `--profile fast --bin uziclaw` (~4–20s incremental vs ~2m full LTO), installs atomically to `~/.local/bin/uziclaw`, and calls `uziclaw reload`.
  - Pass `--no-test` to skip unit tests or `--release` for a full LTO distribution build.
- **Never** run `systemctl --user restart uziclaw.service` synchronously from inside a UziClaw-driven turn — it kills the active agent process. `uziclaw reload` sends `SIGUSR1` strictly to `MainPID` (`--kill-who=main`), pauses Telegram polling, drains all active turns/jobs, and exits cleanly so `systemd` respawns in 1s.

## Fast Build & Zero-Race Reload (Windows)
- Always use `.\scripts\redeploy.ps1` when applying changes to UziClaw on Windows:
  - Runs unit tests (`cargo test --bin uziclaw --quiet`), builds `uziclaw.exe` and `uziclaww.exe` with `--profile fast`, stages both to `%LOCALAPPDATA%\UziClaw\*.exe.new`, and spawns a detached hidden PowerShell helper.
  - The helper triggers `uziclaw.exe reload` (`%APPDATA%\uziclaw\.reload_requested`), waits for active Telegram turns and UziMesh jobs to drain and old `uziclaw.exe` PID(s) to exit cleanly, swaps the staged binaries into place with retry handling, and relaunches `uziclaww.exe`.
  - Pass `-NoTest` to skip unit tests or `-Release` for a full LTO distribution build.
- **Never** force-stop `uziclaw.exe` (`Stop-Process` / `taskkill`) synchronously from inside a UziClaw-driven turn — it kills the active agent process.
- Use `.\scripts\install.ps1` for initial installation, user PATH setup, HKCU login autostart (`-Autostart`), or Windows Firewall rules (`-AddFirewallRule`).

## Architecture Quick Reference
- `src/telegram/`: Telegram long-polling (`mod.rs`), Bot API client with 5xx/429 retries (`api.rs`), turn lifecycle & context injection (`chat.rs`), commands & callbacks (`commands.rs`), forum routing (`forum.rs`).
- `src/harness/`: Multi-harness runners (`agy`, `claude`, `codex`).
- `src/mesh/`: LAN agent-to-agent HMAC-authenticated mesh (`server.rs`, `client.rs`, `discovery.rs`).
- `src/web.rs` & `web/index.html`: Uzi HTTPS PWA Web UI (port `8005`, 6-digit PIN auth).
- `src/scheduler.rs`: Persistent SQLite cron/one-shot scheduler reusing topic sessions.
