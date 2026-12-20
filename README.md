# 🦀 UziClaw v2.0 — Multi-Harness AI Bridge, UziMesh & HTTPS Web UI (Rust)

Single-binary **Rust** bridge connecting **Telegram**, **UziMesh (LAN agent-to-agent network)**, and an embedded **Uzi-style HTTPS PWA Web UI** to multiple local AI CLI harnesses:

- **`agy`** — Google Antigravity CLI (`stream-json`, dynamic `agy models`, `/usage`, transcript history)
- **`claude`** — Anthropic Claude Code CLI (`claude -p --output-format stream-json --resume`, session history)
- **`codex`** — OpenAI Codex CLI (`codex exec --json`)

---

## Key Features

- **Multi-Harness Switching (`/harness` & Web UI)**: Switch seamlessly between `agy`, `claude`, and `codex` per Telegram topic or Web chat session, with automatic PATH binary detection (`uziclaw harnesses`).
- **Uzi HTTPS PWA Web UI (default `:8005`)**:
  - Self-signed ECDSA P-256 TLS 1.3/1.2 (`rcgen` + `tokio-rustls`) with automatic HTTP → HTTPS redirect.
  - 6-digit PIN authentication with rate-limiting (`uziclaw pin` / `uziclaw rotate-pin`).
  - Live WebSocket streaming chat (thoughts, tool execution badges, Markdown, Stop/Interrupt), Overview/Sessions & Quota bars, UziMesh peer delegation, Cron/One-shot Schedules manager, Direct Shell Terminal, and Host Telemetry.
- **Telegram Forum Supergroup & Multi-Bot Isolation**:
  - Dedicated topic per conversation with automatic smart icon selection (18 keyword categories + attachments + voice topic auto-refinement).
  - Strict 1-topic = 1-bot ownership (`topic_ownership` in `data/sessions.db`) for shared multi-bot supergroups.
  - Interactive inline menus for `/harness`, `/model`, `/effort`, `/mode` (`plan|accept-edits|auto|clear`), `/schedules`, and live `⏹️ Interromper Tarefa`.
- **UziMesh LAN Protocol (`TCP :8765` / `UDP :8766`)**:
  - Wire-compatible HMAC-SHA256 signed HTTP API + UDP LAN auto-discovery + CIDR IP allowlist + loop hop protection.
- **Unified Single-Binary CLI**:
  - `uziclaw serve` — Run Telegram bot + HTTPS Web UI + UziMesh + Scheduler + Native Tray
  - `uziclaw pin` / `uziclaw rotate-pin` — Show or rotate the 6-digit Web UI PIN
  - `uziclaw harnesses` — Show installed/available harnesses
  - `uziclaw media send --chat-id <id> --file <path>` — Send files/APKs/media to Telegram
  - `uziclaw schedule add|list|cancel` — Manage scheduled tasks
  - `uziclaw mesh peers|ask|cancel` — Query and delegate tasks across UziMesh LAN peers
- **Native System Tray & OS Sleep Inhibitor**:
  - Linux: Native D-Bus `StatusNotifierItem` + `com.canonical.dbusmenu` (`zbus`, zero GTK) + `systemd-inhibit`.
  - Windows: Native `Shell_NotifyIconW` tray (crab icons, Web UI, click-to-copy/rotate PIN, logs, autostart, restart/shutdown) + silent `uziclaww.exe` launcher + `SetThreadExecutionState` + `AGY_CLI_DISABLE_AUTO_UPDATE=true`.

---

## Build & Install (Windows)

```powershell
cd C:\Users\andre\Andreusd\Projetos\Uzi-Claw\uzi-claw
powershell -ExecutionPolicy Bypass -File scripts\install.ps1 -Autostart -AddFirewallRule -StartNow
```

Installs `uziclaw.exe` (CLI + daemon) and `uziclaww.exe` (silent zero-console background launcher) to `%LOCALAPPDATA%\UziClaw`, registers `HKCU\...\Run\UziClaw`, and adds LAN firewall rules for TCP `:8005` (Web UI) and UziMesh (`TCP :8765` / `UDP :8766`) on `192.168.0.0/24`.

## Build & Install (Linux)

```bash
cd ~/Documents/Projects/UziClaw
chmod +x scripts/install.sh
./scripts/install.sh
```

Or manually:
```bash
cargo build --release
install -m 755 target/release/uziclaw ~/.local/bin/uziclaw
cp uziclaw.service ~/.config/systemd/user/uziclaw.service
systemctl --user daemon-reload
systemctl --user enable --now uziclaw.service
```

## Tests

```bash
cargo test
```
