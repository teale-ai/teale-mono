#!/usr/bin/env bash
# Builds the standalone Linux `teale` binary the way cli-release.yml does, so
# a release can be rebuilt from its tag and compared by SHA-256
# (docs/cli-release.md).
#
#   cli/build-linux-release.sh <target> <output-dir>
#   cli/build-linux-release.sh --toolchain   # print the pinned Rust toolchain
#
# <target> is x86_64-unknown-linux-gnu or aarch64-unknown-linux-gnu and must
# be this machine's own: the built binary is run once as a check.
set -euo pipefail

# Bump deliberately: a new toolchain changes the release binary's bytes.
RUST_TOOLCHAIN="1.99.1"
# Oldest glibc a release binary may require. The build image bounds it:
# Ubuntu 24.04 ships 2.39, so lowering this means building on an older image.
GLIBC_FLOOR="2.39"

if [[ "$#" -eq 1 && "$1" == "--toolchain" ]]; then
  echo "$RUST_TOOLCHAIN"
  exit 0
fi
if [[ "$#" -ne 2 ]]; then
  echo "usage: $0 <target> <output-dir> | $0 --toolchain" >&2
  exit 64
fi

TARGET="$1"
case "$TARGET" in
  x86_64-unknown-linux-gnu) ASSET="teale-linux-x86_64" ;;
  aarch64-unknown-linux-gnu) ASSET="teale-linux-aarch64" ;;
  *)
    echo "unsupported target: $TARGET" >&2
    exit 64
    ;;
esac
mkdir -p "$2"
OUTPUT_DIR="$(cd "$2" && pwd)"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
cd "$REPO_ROOT"

HOST="$(rustc "+$RUST_TOOLCHAIN" -vV | sed -n 's/^host: //p')"
if [[ "$HOST" != "$TARGET" ]]; then
  echo "build $TARGET on a $TARGET machine (this one is $HOST)" >&2
  exit 64
fi

echo "== toolchain"
rustc "+$RUST_TOOLCHAIN" -vV
cargo "+$RUST_TOOLCHAIN" -V
cc --version | sed -n 1p
ld --version | sed -n 1p

echo "== build"
# Map the checkout and cargo home to fixed names so the binary does not
# depend on where it was built. Encoded form: one flag per 0x1f-separated
# field, so paths with spaces survive.
export CARGO_TARGET_DIR="$REPO_ROOT/target"
export CARGO_ENCODED_RUSTFLAGS="--remap-path-prefix=$REPO_ROOT=/teale-mono"$'\x1f'"--remap-path-prefix=$CARGO_HOME=/cargo"
export CARGO_PROFILE_RELEASE_STRIP=symbols
cargo "+$RUST_TOOLCHAIN" build --locked --release --target "$TARGET" -p teale-cli
install -m 0755 "$CARGO_TARGET_DIR/$TARGET/release/teale" "$OUTPUT_DIR/$ASSET"

echo "== checks"
"$OUTPUT_DIR/$ASSET" --version
USAGE="$("$OUTPUT_DIR/$ASSET" transcribe --help)"
if [[ "$USAGE" != *"teale transcribe FILE"* ]]; then
  echo "unexpected \`teale transcribe --help\` output: $USAGE" >&2
  exit 1
fi

readelf -d "$OUTPUT_DIR/$ASSET" | grep NEEDED || true
NEEDS_GLIBC="$(readelf -V "$OUTPUT_DIR/$ASSET" | grep -o 'GLIBC_[0-9][0-9.]*' | sed 's/^GLIBC_//' | sort -V | tail -n 1 || true)"
if [[ -z "$NEEDS_GLIBC" ]]; then
  echo "no GLIBC symbol versions found in $ASSET" >&2
  exit 1
fi
if [[ "$(printf '%s\n' "$NEEDS_GLIBC" "$GLIBC_FLOOR" | sort -V | tail -n 1)" != "$GLIBC_FLOOR" ]]; then
  echo "$ASSET requires glibc $NEEDS_GLIBC, newer than the $GLIBC_FLOOR floor" >&2
  exit 1
fi
echo "requires glibc $NEEDS_GLIBC or newer (floor $GLIBC_FLOOR)"

# Bare file name so `sha256sum -c` works next to the downloaded asset.
(cd "$OUTPUT_DIR" && sha256sum "$ASSET" > "$ASSET.sha256" && sha256sum -c "$ASSET.sha256")
cat "$OUTPUT_DIR/$ASSET.sha256"
