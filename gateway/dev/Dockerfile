# Dev build and test image for teale-gateway on linux/amd64.
#
# This is NOT the deploy image (that is gateway/Dockerfile). It holds the
# toolchain and the native audio libraries only; the repository is mounted at
# /src and Cargo's home and target directories live in named volumes, so the
# image never needs rebuilding when the code changes. gateway/dev/env.sh
# drives it; gateway/dev/README.md lists the commands.
#
# Toolchain: CI builds on stable (dtolnay/rust-toolchain@stable), which is
# 1.95.0 today; this pins that release and the exact image by digest.
FROM rust:1.95.0@sha256:f49565f188ee00bc2a18dd418183f2c5f23ef7d6e691890517ed341a598f67c3

# build-essential + pkg-config: the C toolchain and linker that Cargo's build
#   scripts (ring, rusqlite's bundled SQLite, audiopus_sys) need.
# libopus-dev + libogg-dev: the system Opus decoder the audio-decode feature
#   links through pkg-config (no CMake build of a bundled copy).
# opus-tools + sox: opusenc and a tone synthesiser, to make synthetic Ogg Opus
#   fixtures (never real speech).
# python3: the offline end-to-end harness's mock relay and mock Mac receiver.
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        build-essential pkg-config \
        libopus-dev libogg-dev \
        opus-tools sox \
        python3 \
    && rm -rf /var/lib/apt/lists/*

ENV CARGO_HOME=/cargo \
    CARGO_TARGET_DIR=/target \
    CARGO_TERM_COLOR=never
WORKDIR /src
