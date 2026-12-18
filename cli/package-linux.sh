#!/usr/bin/env bash
# Run from the workspace root on a Linux x86-64 builder.
set -euo pipefail
target=x86_64-unknown-linux-gnu
cargo test --locked --target "$target" -p teale-cli
cargo build --locked --release --target "$target" -p teale-cli
out=${1:-.build}
mkdir -p "$out"
install -m 0755 "${CARGO_TARGET_DIR:-target}/$target/release/teale" "$out/teale-linux-x86_64"
cd "$out"
./teale-linux-x86_64 --help | grep -w status
sha256sum teale-linux-x86_64 > teale-linux-x86_64.sha256
sha256sum -c teale-linux-x86_64.sha256
