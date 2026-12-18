#!/usr/bin/env bash
# Offline release fixtures. Run in a disposable directory on Linux.
set -euo pipefail
script="$(pwd)/cli/download-linux.sh"
cd "$(mktemp -d)"
printf 'sample binary' > fixture
curl() {
  local url="${6}" output="${8}"
  [[ "$url" == "https://github.com/teale-ai/teale-mono/releases/download/teale-fixture/$output" ]] || return 1
  case "$output" in
    teale-linux-x86_64.sha256)
      [[ "$mode" != missing ]] || return 22
      sha256sum ../fixture | sed 's|  ../fixture$|  teale-linux-x86_64|' > "$output" ;;
    teale-linux-x86_64)
      cp ../fixture "$output"
      if [[ "$mode" == corrupt ]]; then printf x >> "$output"; fi ;;
    *) return 1 ;;
  esac
}
export -f curl
mode=valid bash "$script" teale-fixture good
test -x good/teale-linux-x86_64
for mode in missing corrupt; do
  if mode="$mode" bash "$script" teale-fixture "$mode"; then exit 1; fi
  test ! -x "$mode/teale-linux-x86_64"
done
echo "Verified complete, missing and corrupt release pairs"
