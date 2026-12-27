#!/usr/bin/env bash
# Smoke test of the server package, run as an ordinary user under a fresh
# HOME: unpack, install --no-backend, start the installed binary, check the
# unit and run its ExecStart once, uninstall, and check that a second
# install keeps an existing config. Run it without network access (the
# workflow uses docker run --network none).
#
#   node/linux-server/smoke-test.sh <teale-node-linux-x86_64.tar.gz>
set -euo pipefail

if [[ "$#" -ne 1 ]]; then
  echo "usage: $0 <teale-node-linux-x86_64.tar.gz>" >&2
  exit 64
fi
TARBALL="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
export HOME="$WORK/home"
mkdir "$HOME"
unset XDG_DATA_HOME XDG_CONFIG_HOME XDG_STATE_HOME

NODE_BIN="$HOME/.local/share/teale/bin/teale-node"
CONFIG_FILE="$HOME/.config/teale/teale-node.toml"
SERVICE_FILE="$HOME/.config/systemd/user/teale-node.service"

echo "== unpack"
tar -C "$WORK" -xzf "$TARBALL"
PACKAGE="$WORK/teale-node-linux-x86_64"
ls -l "$PACKAGE" "$PACKAGE/bin"

echo "== install.sh --no-backend"
"$PACKAGE/install.sh" --no-backend

echo "== the installed binary starts"
"$NODE_BIN" --help >/dev/null
echo "$NODE_BIN --help: exit 0"

echo "== unit"
EXEC_START="$(grep '^ExecStart=' "$SERVICE_FILE")"
echo "$EXEC_START"
test "$EXEC_START" = "ExecStart=$NODE_BIN --config $CONFIG_FILE --no-backend"
grep -qx 'Restart=always' "$SERVICE_FILE"
cmp "$PACKAGE/teale-node.server.example.toml" "$CONFIG_FILE"
test "$(stat -c %a "$CONFIG_FILE")" = 600

echo "== the unit's ExecStart, run once: the config loads and the identity key is written"
# With the example's placeholders and nothing on its port, the node gives up
# on its backend 10 s after its start, before it connects out to anything.
if (exec 3<>/dev/tcp/127.0.0.1/8000) 2>/dev/null; then
  echo "something listens on 127.0.0.1:8000; not starting the node" >&2
  exit 1
fi
WORKING_DIR="$(sed -n 's/^WorkingDirectory=//p' "$SERVICE_FILE")"
read -r -a COMMAND <<< "${EXEC_START#ExecStart=}"
STATUS=0
(cd "$WORKING_DIR" && timeout 60 "${COMMAND[@]}") > "$WORK/node.log" 2>&1 || STATUS=$?
cat "$WORK/node.log"
echo "exit $STATUS"
test "$STATUS" -ne 0 && test "$STATUS" -ne 124
grep -q 'Node ID: ' "$WORK/node.log"
test "$(stat -c %a "$HOME/.local/share/teale/wan-identity.key")" = 600
test -f "$WORKING_DIR/config/model-registry.json"

echo "== uninstall.sh"
"$PACKAGE/uninstall.sh"
test ! -e "$NODE_BIN"
test ! -e "$SERVICE_FILE"
test -f "$CONFIG_FILE"
test -f "$HOME/.local/share/teale/wan-identity.key"

echo "== a second install.sh keeps the existing config"
echo '# edited by the administrator' >> "$CONFIG_FILE"
BEFORE="$(sha256sum < "$CONFIG_FILE")"
"$PACKAGE/install.sh" --no-backend
test "$(sha256sum < "$CONFIG_FILE")" = "$BEFORE"
test -x "$NODE_BIN"

echo "smoke test passed"
