#!/usr/bin/env bash
# Linux build and test environment for teale-gateway (see README.md).
#
#   gateway/dev/env.sh image     build the dev image (toolchain, libopus, ffmpeg, prlimit)
#   gateway/dev/env.sh build     locked release build; prints the binary's sha256
#   gateway/dev/env.sh test      cargo test --locked -p teale-protocol -p teale-gateway
#   gateway/dev/env.sh ffmpeg    ffmpeg under prlimit decodes a synthetic Ogg Opus tone
#   gateway/dev/env.sh harness   audio jobs, offline: gateway + mock relay + mock Mac
#   gateway/dev/env.sh shell     an interactive shell in the same container
#
# PLATFORM defaults to linux/amd64 (the deploy target). On an Apple-silicon
# Mac that runs under Rosetta, where ffmpeg needs more than 896 MiB of address
# space just to load, so the intake's own decode (prlimit --as=768 MiB) fails
# there; PLATFORM=linux/arm64 runs the same image natively. Each platform has
# its own image tag and target volume; the Cargo home volume is shared.
#
# The repository is mounted read-write at /src; Cargo's home and target
# directories live in named volumes so repeated runs are incremental. Outputs
# (the binary, logs) land in $OUT, default <repo>/target/gateway-dev (ignored
# by git). Nothing here touches the network except crates.io on a cold build;
# test, ffmpeg and harness run with --network none.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
REPO="$(cd "$HERE/../.." && pwd -P)"
PLATFORM="${PLATFORM:-linux/amd64}"
case "$PLATFORM" in
linux/amd64) arch=x86_64; tag=1.95.0 ;;
linux/arm64) arch=aarch64; tag=1.95.0-arm64 ;;
*) echo "PLATFORM must be linux/amd64 or linux/arm64" >&2; exit 2 ;;
esac
IMAGE="${IMAGE:-teale-gateway-dev:$tag}"
CARGO_VOL="${CARGO_VOL:-teale-gateway-dev-cargo}"
TARGET_VOL="${TARGET_VOL:-teale-gateway-dev-target${tag#1.95.0}}"
OUT="${OUT:-$REPO/target/gateway-dev}"
JOBS="${JOBS:-8}" # -j 32 on a 32-core host has had rustc OOM-killed under emulation
mkdir -p "$OUT"

run() {
    docker run --rm --platform "$PLATFORM" \
        -v "$REPO:/src" -v "$OUT:/out" \
        -v "$CARGO_VOL:/cargo" -v "$TARGET_VOL:/target" \
        -w /src "$@"
}

cmd="${1:-}"
case "$cmd" in
image)
    docker build --platform "$PLATFORM" -t "$IMAGE" -f "$HERE/Dockerfile" "$HERE"
    ;;
build)
    run -e ARCH="$arch" "$IMAGE" bash -euc '
        start=$(date +%s)
        cargo build --locked --release -j '"$JOBS"' -p teale-gateway
        end=$(date +%s)
        cp /target/release/teale-gateway "/out/teale-gateway-linux-$ARCH"
        cd /out
        echo "build seconds: $((end - start))"
        sha256sum "teale-gateway-linux-$ARCH"
        ldd "teale-gateway-linux-$ARCH"
        "./teale-gateway-linux-$ARCH" --help | head -n 3
    '
    ;;
test)
    run --network none "$IMAGE" \
        cargo test --locked -j "$JOBS" -p teale-protocol -p teale-gateway --no-fail-fast
    ;;
ffmpeg)
    run --network none -e SECONDS_OF_TONE="${SECONDS_OF_TONE:-5}" "$IMAGE" bash gateway/dev/ffmpeg-check.sh
    ;;
harness)
    run --network none -e JOBS="$JOBS" -e SECONDS_OF_TONE="${SECONDS_OF_TONE:-5}" \
        "$IMAGE" bash gateway/dev/harness/run.sh
    ;;
shell)
    run -it "$IMAGE" bash
    ;;
*)
    sed -n '2,9p' "$0"
    exit 2
    ;;
esac
