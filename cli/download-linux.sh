#!/usr/bin/env bash
# Download into a fresh directory. Leave installation to the caller.
set -euo pipefail
if [[ $# != 2 || ! $1 =~ ^teale-[A-Za-z0-9._-]+$ ]]; then
  echo "Usage: bash cli/download-linux.sh teale-TAG NEW_DIRECTORY" >&2
  exit 2
fi
base="https://github.com/teale-ai/teale-mono/releases/download/$1"
asset=teale-linux-x86_64
mkdir -m 700 -- "$2"
cd -- "$2"
fetch() {
  curl --proto '=https' --proto-redir '=https' -fsSL "$base/$1" -o "$1"
}
fetch "$asset.sha256"
fetch "$asset"
# Compare the exact line instead of interpreting an arbitrary list of paths.
[[ "$(sha256sum "$asset")" == "$(cat "$asset.sha256")" ]] || {
  echo "CLI checksum mismatch" >&2
  exit 1
}
chmod 0755 "$asset"
