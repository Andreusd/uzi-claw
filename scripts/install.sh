#!/usr/bin/env bash
set -euo pipefail

PROJECT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN_DEST="${HOME}/.local/bin/uziclaw"
ICONS_DEST="${HOME}/.local/share/uziclaw/icons"
CONFIG_DIR="${XDG_CONFIG_HOME:-${HOME}/.config}/uziclaw"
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

# One-time migration of legacy repo-local runtime files into ~/.config/uziclaw
mkdir -p "${CONFIG_DIR}"
if [[ ! -f "${CONFIG_DIR}/.env" && -f "${PROJECT_DIR}/.env" ]]; then
  echo "==> Migrating runtime config/data into ${CONFIG_DIR}..."
  cp -n "${PROJECT_DIR}/.env" "${CONFIG_DIR}/.env"
  [[ -f "${PROJECT_DIR}/authorized_users.txt" ]] && cp -n "${PROJECT_DIR}/authorized_users.txt" "${CONFIG_DIR}/authorized_users.txt"
  [[ -f "${PROJECT_DIR}/mesh_peers.json" ]] && cp -n "${PROJECT_DIR}/mesh_peers.json" "${CONFIG_DIR}/mesh_peers.json"
  [[ -d "${PROJECT_DIR}/data" ]] && cp -rn "${PROJECT_DIR}/data" "${CONFIG_DIR}/"
  [[ -d "${PROJECT_DIR}/media" ]] && cp -rn "${PROJECT_DIR}/media" "${CONFIG_DIR}/"
fi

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
