#!/usr/bin/env bash
# Linux x86_64 build and test environment for teale-gateway (see README.md).
#
#   gateway/dev/env.sh image     build the dev image (toolchain + libopus)
#   gateway/dev/env.sh build     locked release build; prints the binary's sha256
#   gateway/dev/env.sh ffmpeg    ffmpeg under prlimit decodes a synthetic Ogg Opus tone
#   gateway/dev/env.sh harness   one audio job, offline: gateway + mock relay + mock Mac
#   gateway/dev/env.sh shell     an interactive shell in the same container
#
# The repository is mounted read-write at /src; Cargo's home and target
# directories live in named volumes so repeated runs are incremental. Outputs
# (the binary, logs) land in $OUT, default <repo>/target/gateway-dev (ignored
# by git). Nothing here touches the network except crates.io on a cold build,
# and the harness runs with --network none.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
REPO="$(cd "$HERE/../.." && pwd -P)"
IMAGE="${IMAGE:-teale-gateway-dev:1.95.0}"
CARGO_VOL="${CARGO_VOL:-teale-gateway-dev-cargo}"
TARGET_VOL="${TARGET_VOL:-teale-gateway-dev-target}"
OUT="${OUT:-$REPO/target/gateway-dev}"
JOBS="${JOBS:-8}" # -j 32 on a 32-core host has had rustc OOM-killed under emulation
mkdir -p "$OUT"

run() {
    docker run --rm --platform linux/amd64 \
        -v "$REPO:/src" -v "$OUT:/out" \
        -v "$CARGO_VOL:/cargo" -v "$TARGET_VOL:/target" \
        -w /src "$@"
}

cmd="${1:-}"
case "$cmd" in
image)
    docker build --platform linux/amd64 -t "$IMAGE" -f "$HERE/Dockerfile" "$HERE"
    ;;
build)
    run "$IMAGE" bash -euc '
        start=$(date +%s)
        cargo build --locked --release -j '"$JOBS"' -p teale-gateway
        end=$(date +%s)
        cp /target/release/teale-gateway /out/teale-gateway-linux-x86_64
        cd /out
        echo "build seconds: $((end - start))"
        sha256sum teale-gateway-linux-x86_64
        file teale-gateway-linux-x86_64 2>/dev/null || true
        ldd teale-gateway-linux-x86_64
        ./teale-gateway-linux-x86_64 --help | head -n 3
    '
    ;;
ffmpeg)
    run --network none -e SECONDS_OF_TONE="${SECONDS_OF_TONE:-5}" "$IMAGE" bash gateway/dev/ffmpeg-check.sh
    ;;
harness)
    # Offline: a synthetic tone, ffmpeg under prlimit, the gateway's relay
    # client and audio dispatcher, a mock relay and a mock Mac receiver.
    run --network none -e JOBS="$JOBS" -e SECONDS_OF_TONE="${SECONDS_OF_TONE:-5}" \
        "$IMAGE" bash gateway/dev/harness/run.sh
    ;;
shell)
    run -it "$IMAGE" bash
    ;;
*)
    sed -n '2,8p' "$0"
    exit 2
    ;;
esac
