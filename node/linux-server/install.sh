#!/usr/bin/env bash
# Installs teale-node for the current user on a Linux server: no root, no
# desktop libraries, no network access.
#
#   ./install.sh [--no-backend] [--enable]
#
#   --no-backend  serve through a model server that is already running on
#                 this machine; the unit passes --no-backend and a new config
#                 is written from teale-node.server.example.toml
#   --enable      enable and (re)start the systemd user unit
#
# Verify the downloaded tarball first (both files are on the GitHub release):
#   sha256sum -c teale-node-linux-x86_64-checksums.txt
# This script then checks every extracted file against the package's
# SHA256SUMS manifest and refuses to install anything that does not match.
set -euo pipefail

usage() {
  echo "usage: $0 [--no-backend] [--enable]" >&2
  exit 64
}

NO_BACKEND=0
ENABLE=0
for arg in "$@"; do
  case "${arg}" in
    --no-backend) NO_BACKEND=1 ;;
    --enable) ENABLE=1 ;;
    *) usage ;;
  esac
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
XDG_DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"
XDG_CONFIG_HOME="${XDG_CONFIG_HOME:-$HOME/.config}"
XDG_STATE_HOME="${XDG_STATE_HOME:-$HOME/.local/state}"

INSTALL_ROOT="${XDG_DATA_HOME}/teale"
CONFIG_ROOT="${XDG_CONFIG_HOME}/teale"
STATE_ROOT="${XDG_STATE_HOME}/teale"
SERVICE_DIR="${XDG_CONFIG_HOME}/systemd/user"

BIN_DIR="${INSTALL_ROOT}/bin"
NODE_BIN="${BIN_DIR}/teale-node"
LOG_DIR="${STATE_ROOT}/logs"
CONFIG_FILE="${CONFIG_ROOT}/teale-node.toml"
SERVICE_FILE="${SERVICE_DIR}/teale-node.service"
# The node keeps its identity under $HOME whatever XDG_DATA_HOME says.
NODE_DATA_DIR="${HOME}/.local/share/teale"

if [[ "${NO_BACKEND}" -eq 1 ]]; then
  EXAMPLE="teale-node.server.example.toml"
  NODE_ARGS="--config ${CONFIG_FILE} --no-backend"
else
  EXAMPLE="teale-node.example.toml"
  NODE_ARGS="--config ${CONFIG_FILE}"
fi
# The unit runs the node here; a relative registry_path resolves under it.
RUN_BY_HAND="cd ${STATE_ROOT} && ${NODE_BIN} ${NODE_ARGS}"

check_paths() {
  local path
  for path in "${INSTALL_ROOT}" "${CONFIG_ROOT}" "${STATE_ROOT}" "${SERVICE_DIR}" "${NODE_DATA_DIR}"; do
    case "${path}" in
      /*) ;;
      *)
        echo "Install paths must be absolute, got: ${path}" >&2
        exit 1
        ;;
    esac
    # These would need quoting in the systemd unit and the printed commands.
    case "${path}" in
      *[[:space:]\"\'\\\$%]*)
        echo "Install path contains a space, quote, backslash, \$ or %: ${path}" >&2
        echo "Set HOME (or XDG_DATA_HOME, XDG_CONFIG_HOME, XDG_STATE_HOME) to a plain path." >&2
        exit 1
        ;;
    esac
  done
}

verify_bundle() {
  if [[ ! -f "${SCRIPT_DIR}/SHA256SUMS" ]]; then
    echo "SHA256SUMS is missing from the package; refusing to install unverified files." >&2
    exit 1
  fi
  if ! command -v sha256sum >/dev/null 2>&1; then
    echo "sha256sum is required to verify the package (coreutils)." >&2
    exit 1
  fi
  if ! (cd "${SCRIPT_DIR}" && sha256sum --check --quiet --strict SHA256SUMS); then
    echo "Package verification failed: a file does not match SHA256SUMS." >&2
    exit 1
  fi
  # A manifest with lines removed would pass the check above.
  local file
  for file in bin/teale-node teale-node.example.toml teale-node.server.example.toml; do
    if ! awk -v want="./${file}" '$2 == want { found = 1 } END { exit !found }' "${SCRIPT_DIR}/SHA256SUMS"; then
      echo "Package verification failed: SHA256SUMS does not list ${file}." >&2
      exit 1
    fi
  done
}

require_binary_starts() {
  local error
  if error="$("${SCRIPT_DIR}/bin/teale-node" --help 2>&1 >/dev/null)"; then
    return 0
  fi
  echo "teale-node cannot start on this machine:" >&2
  echo "  ${error:-(no error output)}" >&2
  echo >&2
  echo "It needs x86_64 Linux with glibc 2.35 or newer (Ubuntu 22.04 or newer)" >&2
  echo "and OpenSSL 3 (libssl.so.3 and libcrypto.so.3, from the distribution's" >&2
  echo "OpenSSL 3 package). Nothing was installed." >&2
  exit 1
}

stage_files() {
  mkdir -p "${BIN_DIR}" "${CONFIG_ROOT}" "${LOG_DIR}" "${SERVICE_DIR}"
  install -m 0755 "${SCRIPT_DIR}/bin/teale-node" "${NODE_BIN}"
}

write_config_if_missing() {
  if [[ -e "${CONFIG_FILE}" || -L "${CONFIG_FILE}" ]]; then
    echo "Kept the existing config ${CONFIG_FILE} (it is never overwritten)."
    echo "If it was written for the other mode, compare it with ${SCRIPT_DIR}/${EXAMPLE}."
    return 0
  fi
  install -m 0600 "${SCRIPT_DIR}/${EXAMPLE}" "${CONFIG_FILE}"
  echo "Wrote ${CONFIG_FILE} from ${EXAMPLE}; edit it before the first start."
}

write_service() {
  cat > "${SERVICE_FILE}" <<EOF
[Unit]
Description=Teale node
# No After=network-online.target: a user unit cannot order itself after a
# system target. The node retries the relay with a backoff instead.

[Service]
Type=simple
WorkingDirectory=${STATE_ROOT}
ExecStart=${NODE_BIN} ${NODE_ARGS}
# The node exits when its backend is not healthy 10 s after its start;
# restarting covers a model server that comes up later.
Restart=always
RestartSec=10
# The node drains in-flight requests for up to 30 s on SIGTERM.
TimeoutStopSec=45
Environment=HOME=%h
Environment=RUST_LOG=info
StandardOutput=append:${LOG_DIR}/teale-node.log
StandardError=append:${LOG_DIR}/teale-node.log

[Install]
WantedBy=default.target
EOF
}

systemd_user_usable() {
  command -v systemctl >/dev/null 2>&1 && systemctl --user show-environment >/dev/null 2>&1
}

register_service() {
  if systemd_user_usable; then
    systemctl --user daemon-reload
    if [[ "${ENABLE}" -eq 1 ]]; then
      systemctl --user enable teale-node.service
      systemctl --user restart teale-node.service
    elif systemctl --user is-active --quiet teale-node.service; then
      echo "teale-node.service still runs the previous binary; restart it with:"
      echo "  systemctl --user restart teale-node"
    fi
    return 0
  fi

  if ! command -v systemctl >/dev/null 2>&1; then
    echo "systemctl is not available; the unit was written but not loaded." >&2
  else
    echo "A systemd user session is not active; the unit was written but not loaded." >&2
  fi
  if [[ "${ENABLE}" -eq 1 ]]; then
    echo "--enable was not applied. Start the node by hand (Start: below)." >&2
  fi
}

print_summary() {
  echo
  if [[ "${NO_BACKEND}" -eq 1 ]]; then
    echo "teale-node installed (--no-backend: beside a model server that already runs)."
  else
    echo "teale-node installed (it starts the backend named in the config)."
  fi
  echo "Config:       ${CONFIG_FILE}"
  echo "Identity key: ${NODE_DATA_DIR}/wan-identity.key (made at the first start; keep it)"
  echo "State:        ${STATE_ROOT} (logs/, the model registry)"
  echo "              ${NODE_DATA_DIR} (the identity key and the node's own data)"
  if systemd_user_usable; then
    echo "Start:        systemctl --user start teale-node"
    echo "Stop:         systemctl --user stop teale-node"
  else
    echo "Start:        ${RUN_BY_HAND}"
    echo "Stop:         Ctrl-C in that terminal, or kill -TERM <its PID>"
  fi
}

check_paths
verify_bundle
require_binary_starts
stage_files
write_config_if_missing
write_service
register_service
print_summary
