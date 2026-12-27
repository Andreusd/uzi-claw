#!/usr/bin/env bash
# Fast incremental build, atomic install, and zero-race graceful reload for UziClaw.
# Usage:
#   ./scripts/redeploy.sh            # cargo test + --profile fast (~10-15s) + graceful reload
#   ./scripts/redeploy.sh --no-test  # skip unit tests
#   ./scripts/redeploy.sh --release  # full LTO release build (smaller binary, slower compile)
set -euo pipefail

PROJECT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN_DEST="${HOME}/.local/bin/uziclaw"
ICONS_DEST="${HOME}/.local/share/uziclaw/icons"
CONFIG_DIR="${XDG_CONFIG_HOME:-${HOME}/.config}/uziclaw"
SERVICE_SRC="${PROJECT_DIR}/uziclaw.service"
SERVICE_DEST="${HOME}/.config/systemd/user/uziclaw.service"

PROFILE="fast"
RUN_TESTS=1

for arg in "$@"; do
  case "$arg" in
    --no-test) RUN_TESTS=0 ;;
    --release) PROFILE="release" ;;
    *)
      echo "Unknown option: $arg" >&2
      echo "Usage: $0 [--no-test] [--release]" >&2
      exit 2
      ;;
  esac
done

cd "$PROJECT_DIR"

if [[ "$RUN_TESTS" -eq 1 ]]; then
  echo "==> Running unit tests..."
  cargo test --bin uziclaw --quiet
fi

echo "==> Building uziclaw (profile=${PROFILE})..."
if [[ "$PROFILE" == "release" ]]; then
  cargo build --release --bin uziclaw
  BIN_SRC="${PROJECT_DIR}/target/release/uziclaw"
else
  cargo build --profile fast --bin uziclaw
  BIN_SRC="${PROJECT_DIR}/target/fast/uziclaw"
fi

echo "==> Installing binary atomically to ${BIN_DEST}..."
mkdir -p "${HOME}/.local/bin"
install -m 755 "$BIN_SRC" "${BIN_DEST}.new"
mv -f "${BIN_DEST}.new" "$BIN_DEST"

if [[ -d "${PROJECT_DIR}/icons" ]]; then
  mkdir -p "${ICONS_DEST}"
  cp -f "${PROJECT_DIR}/icons/"uziclaw*.png "${ICONS_DEST}/"
fi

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

if [[ -f "$SERVICE_SRC" ]]; then
  mkdir -p "${HOME}/.config/systemd/user"
  if ! cmp -s "$SERVICE_SRC" "$SERVICE_DEST" 2>/dev/null; then
    echo "==> Updating systemd unit ${SERVICE_DEST}..."
    cp -f "$SERVICE_SRC" "$SERVICE_DEST"
    systemctl --user daemon-reload
  fi
fi

echo "==> Triggering graceful drain-and-restart..."
"$BIN_DEST" reload
