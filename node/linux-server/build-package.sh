#!/usr/bin/env bash
set -euo pipefail

if [[ "$#" -ne 2 ]]; then
  echo "usage: $0 <teale-node-bin> <output-dir>" >&2
  exit 64
fi

NODE_BIN="$1"
OUTPUT_DIR="$2"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

rm -rf "$OUTPUT_DIR"
mkdir -p "$OUTPUT_DIR/bin"

install -m 0755 "$NODE_BIN" "$OUTPUT_DIR/bin/teale-node"
install -m 0755 "$SCRIPT_DIR/install.sh" "$OUTPUT_DIR/install.sh"
install -m 0755 "$SCRIPT_DIR/uninstall.sh" "$OUTPUT_DIR/uninstall.sh"
install -m 0644 "$SCRIPT_DIR/README.md" "$OUTPUT_DIR/README.md"
install -m 0644 "$REPO_ROOT/node/teale-node.example.toml" "$OUTPUT_DIR/teale-node.example.toml"
install -m 0644 "$SCRIPT_DIR/teale-node.server.example.toml" "$OUTPUT_DIR/teale-node.server.example.toml"

# Integrity manifest for install.sh: every shipped file except the manifest
# itself. The release also publishes teale-node-linux-x86_64-checksums.txt
# for the tarball; verify that before extracting:
#   sha256sum -c teale-node-linux-x86_64-checksums.txt
(
  cd "$OUTPUT_DIR"
  find . -type f ! -name SHA256SUMS -print0 | sort -z | xargs -0 sha256sum > SHA256SUMS
)
