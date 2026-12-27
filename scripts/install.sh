#!/usr/bin/env bash
set -euo pipefail

PROJECT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN_DEST="${HOME}/.local/bin/uziclaw"
ICONS_DEST="${HOME}/.local/share/uziclaw/icons"
SERVICE_DEST="${HOME}/.config/systemd/user/uziclaw.service"

echo "==> Building UziClaw (Rust release)..."
cd "$PROJECT_DIR"
cargo build --release

echo "==> Installing binary to ${BIN_DEST}..."
mkdir -p "${HOME}/.local/bin"
install -m 755 "${PROJECT_DIR}/target/release/uziclaw" "${BIN_DEST}"

echo "==> Installing tray icons to ${ICONS_DEST}..."
mkdir -p "${ICONS_DEST}"
cp -f "${PROJECT_DIR}/icons/"uziclaw*.png "${ICONS_DEST}/"

echo "==> Installing systemd user service to ${SERVICE_DEST}..."
mkdir -p "${HOME}/.config/systemd/user"
cp -f "${PROJECT_DIR}/uziclaw.service" "${SERVICE_DEST}"
systemctl --user daemon-reload

echo "==> UziClaw harnesses:"
"${BIN_DEST}" harnesses

echo "==> Web UI PIN:"
"${BIN_DEST}" pin

echo ""
echo "Done! To start/restart the service run:"
echo "  systemctl --user restart uziclaw.service"
