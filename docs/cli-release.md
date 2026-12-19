# Linux `teale` CLI releases

The standalone `teale` command-line tool (crate `teale-cli`) for Linux is
published by `.github/workflows/cli-release.yml`. The build itself lives in
`cli/build-linux-release.sh`, so CI and a local rebuild run the same commands.
The macOS CLI ships with the Mac app (`mac-app-release.yml`).

## What a release contains

| Asset | Runs on |
|---|---|
| `teale-linux-x86_64`, `teale-linux-x86_64.sha256` | x86_64 Linux with glibc 2.39 or newer |
| `teale-linux-aarch64`, `teale-linux-aarch64.sha256` | aarch64 Linux with glibc 2.39 or newer |

glibc 2.39 is Ubuntu 24.04's. The binaries are built on GitHub's
`ubuntu-24.04` and `ubuntu-24.04-arm` images, and the build fails if a binary
requires a glibc symbol version newer than `GLIBC_FLOOR` in the build script.
The build log prints the newest version the binary actually requires.

Pinned: the Rust toolchain (`RUST_TOOLCHAIN` in `cli/build-linux-release.sh`;
the workflow installs exactly that version with rustup), every dependency
(`Cargo.lock`, built with `--locked`), the runner images by name, and the
actions at the same refs as the repo's other workflows. Releases carry SHA-256
files; like the repo's other releases, they are not signed and carry no build
provenance.

## Cutting a release

1. Merge to `main` with the `rust` workflow green.
2. Tag that exact commit and push the tag:
   ```bash
   TAG="cli-v$(date -u '+%Y.%m.%d.%H%M')"
   git tag "$TAG" <commit>
   git push origin "$TAG"
   ```
   Only the `cli-v` prefix releases the CLI; a `teale-*` tag starts a desktop
   release instead.
3. The workflow runs the `teale-cli` tests (the transcribe tests included) on
   both architectures, builds both binaries, then creates the GitHub release
   with the four files. It is not marked Latest: link to the tag, or to the
   [CLI releases list](https://github.com/teale-ai/teale-mono/releases?q=cli-v&expanded=true).

To try a build without publishing, run the workflow by hand (Actions -> CLI
Release -> Run workflow). It tests and builds, and keeps the files as workflow
artifacts for 90 days; a manual run never creates a release.

A tag publishes once. If publishing fails part-way, delete that tag's
(draft) release and re-run the failed jobs. Never put different bytes under a
tag that has been published: cut a new tag.

## Verifying a download

On the machine that will run it:

```bash
TAG=cli-vYYYY.MM.DD.HHMM          # the release to install
ASSET="teale-linux-$(uname -m)"   # teale-linux-x86_64 or teale-linux-aarch64
BASE="https://github.com/teale-ai/teale-mono/releases/download/$TAG"
curl -fsSLO "$BASE/$ASSET"
curl -fsSLO "$BASE/$ASSET.sha256"
sha256sum -c "$ASSET.sha256"      # must print "<asset>: OK"
chmod 0755 "$ASSET"
ldd --version | head -n 1         # glibc must be 2.39 or newer
./"$ASSET" --version
```

The `.sha256` file catches a damaged or truncated download. It comes from the
same release, so it does not show who built the binary: for that, compare the
hash with one you received another way, or rebuild the binary as below.

## Rebuilding a release locally

Any x86_64 or aarch64 machine with Docker can rebuild a release for its own
architecture in the same Ubuntu release the runners use:

```bash
git clone https://github.com/teale-ai/teale-mono.git
cd teale-mono
git checkout cli-vYYYY.MM.DD.HHMM
docker run --rm -e DEBIAN_FRONTEND=noninteractive -v "$PWD:/src" -w /src ubuntu:24.04 bash -euc '
  apt-get update
  apt-get install -y build-essential ca-certificates curl
  curl --proto "=https" --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none
  . "$HOME/.cargo/env"
  rustup toolchain install "$(cli/build-linux-release.sh --toolchain)" --profile minimal
  cli/build-linux-release.sh "$(uname -m)-unknown-linux-gnu" /src/.build
'
cat .build/teale-linux-*.sha256
```

Compare the printed hash with the release's `.sha256` file. The script pins
the toolchain and every dependency and maps the checkout and cargo paths to
fixed names, so the bytes are expected to match. If they differ, compare the
`== toolchain` lines the script prints (rustc, cargo, cc, ld) with the same
lines in the workflow's "Build release binary" log: the C compiler and linker
come from Ubuntu 24.04's packages and are the one part not pinned.

The container writes `target/` and `.build/` into the checkout as root. To
run the tests the way CI does, use a normal (non-root) user:
`cargo "+$(cli/build-linux-release.sh --toolchain)" test --locked -p teale-cli`.

## Changing the pins

- Toolchain: edit `RUST_TOOLCHAIN` in `cli/build-linux-release.sh`; the
  workflow reads it from there. Binaries from later tags will differ in bytes
  from earlier ones.
- glibc: supporting an older glibc means building on an older image (Ubuntu
  22.04 ships 2.35) in both the workflow matrix and the rebuild container,
  then lowering `GLIBC_FLOOR`. Moving to a newer image without touching the
  floor fails the build if the binary picks up newer glibc symbols.
