#!/usr/bin/env bash
# Removes the teale-node server install of the current user: stops and
# removes the systemd user unit and the binary. Keeps the config, the
# identity key and the state, and says where they are.
set -euo pipefail

XDG_DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"
XDG_CONFIG_HOME="${XDG_CONFIG_HOME:-$HOME/.config}"
XDG_STATE_HOME="${XDG_STATE_HOME:-$HOME/.local/state}"

INSTALL_ROOT="${XDG_DATA_HOME}/teale"
BIN_DIR="${INSTALL_ROOT}/bin"
CONFIG_FILE="${XDG_CONFIG_HOME}/teale/teale-node.toml"
STATE_ROOT="${XDG_STATE_HOME}/teale"
SERVICE_FILE="${XDG_CONFIG_HOME}/systemd/user/teale-node.service"
# What `systemctl --user enable` links; removed here too in case systemctl
# cannot reach this user's systemd.
WANTS_LINK="${XDG_CONFIG_HOME}/systemd/user/default.target.wants/teale-node.service"
# The node keeps its identity under $HOME whatever XDG_DATA_HOME says.
NODE_DATA_DIR="${HOME}/.local/share/teale"

SYSTEMD_USER=0
if command -v systemctl >/dev/null 2>&1 && systemctl --user show-environment >/dev/null 2>&1; then
  SYSTEMD_USER=1
  systemctl --user disable --now teale-node.service >/dev/null 2>&1 || true
fi

rm -f "${SERVICE_FILE}" "${WANTS_LINK}" "${BIN_DIR}/teale-node"
# Only if empty: the node's identity key may live in INSTALL_ROOT.
rmdir "${BIN_DIR}" "${INSTALL_ROOT}" 2>/dev/null || true

if [[ "${SYSTEMD_USER}" -eq 1 ]]; then
  systemctl --user daemon-reload >/dev/null 2>&1 || true
fi

echo "teale-node removed from this user profile (the unit and the binary)."
if [[ "${SYSTEMD_USER}" -eq 0 ]] && command -v systemctl >/dev/null 2>&1; then
  echo "systemctl --user could not reach this user's systemd, so a running teale-node.service was not"
  echo "stopped: from a login session of this user, run  systemctl --user stop teale-node"
fi
echo "A teale-node started by hand keeps running: stop it with Ctrl-C or kill -TERM <its PID>."
echo "Kept (delete them yourself when no longer needed):"
echo "  Config:       ${CONFIG_FILE}"
echo "  Identity key: ${NODE_DATA_DIR}/wan-identity.key (the node's ID; a new key is a new node)"
echo "  State:        ${STATE_ROOT}"
echo "                ${NODE_DATA_DIR}"
