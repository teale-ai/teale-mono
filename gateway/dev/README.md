# teale-gateway dev environment

A Linux build and test environment for `teale-gateway` with the audio
tooling the intake needs (`/usr/bin/ffmpeg`, `/usr/bin/prlimit`, libopus),
plus an offline end-to-end harness. Docker only; nothing to install on the
host.

| Command | What it does |
| --- | --- |
| `gateway/dev/env.sh image` | Builds the dev image `teale-gateway-dev:1.95.0` (rust 1.95.0 by digest, build-essential, pkg-config, libopus-dev, libogg-dev, ffmpeg, util-linux, python3). |
| `gateway/dev/env.sh build` | `cargo build --locked --release -p teale-gateway`; copies the binary to `target/gateway-dev/teale-gateway-linux-<arch>` and prints its sha256 and libraries. |
| `gateway/dev/env.sh test` | `cargo test --locked -p teale-protocol -p teale-gateway --no-fail-fast`, offline. |
| `gateway/dev/env.sh ffmpeg` | Proves ffmpeg under prlimit decodes a synthetic 48 kHz mono Ogg Opus tone to 16 kHz mono s16le WAV of the exact length. |
| `gateway/dev/env.sh harness` | The offline end-to-end run below. |

`PLATFORM` picks the architecture: `linux/amd64` (default, the deploy
target) or `linux/arm64`. Run `PLATFORM=linux/arm64 gateway/dev/env.sh image`
once before the first arm64 run. Cargo's home and target directories live
in named volumes (`teale-gateway-dev-cargo`, `teale-gateway-dev-target`,
`teale-gateway-dev-target-arm64`); outputs go to `target/gateway-dev/`.

## Apple-silicon Macs: run the harness on arm64

On an Apple-silicon Mac, `linux/amd64` runs under Rosetta. There ffmpeg needs
more than 896 MiB of address space just to load its libraries, so the
intake's decode (`prlimit --as=805306368`, 768 MiB) fails and every audio
POST ends `422 invalid_audio`. Natively, ffmpeg loads under a 256 MiB cap.
The amd64 build and the library-level job are unaffected. On such a Mac run:

    PLATFORM=linux/arm64 gateway/dev/env.sh image     # once
    PLATFORM=linux/arm64 gateway/dev/env.sh harness

On an x86_64 Linux host, plain `gateway/dev/env.sh harness` runs natively.

## The harness (`gateway/dev/harness/run.sh`, `gateway/examples/audio_harness.rs`)

Inside one container started with `--network none`, everything on 127.0.0.1:

1. builds `teale-gateway` and the `audio_harness` example (release, `--locked`);
2. makes two synthetic 48 kHz mono Ogg Opus inputs with ffmpeg: *syllables*
   (a 125 Hz voiced buzz with a syllable envelope, noise bursts and pauses,
   built to pass the intake's speech screen) and *tone* (a steady 440 Hz sine,
   which the screen calls no speech). Never real speech;
3. starts a mock relay (relay/server.ts semantics: register, discover, and
   targeted relayOpen/relayReady/relayData/relayClose forwarding) and a mock
   Mac receiver (registers with `audioCapabilities`, completes the Noise
   handshake as responder with node/src/pin/noise.rs, says audioHello, answers
   each audioRequest with an audioResult that names the PCM's sample count,
   duration, RMS and sha256; no model runs);
4. boots the `teale-gateway` binary against the mock relay with a disposable
   `TEALE_AUDIO_PILOT` grant pinned to the mock Mac (random keys and token
   per run; no real key, host or credential);
5. POSTs the syllables Ogg to `/v1/chat/completions`: the binary checks the
   Ogg, decodes it with ffmpeg under prlimit, screens it and sends the PCM
   through AudioDispatcher, the relay and Noise to the mock Mac. Checks: HTTP
   200, `status: ok`, and the Mac saw the PCM the harness decodes itself;
6. POSTs the tone: expects `no_speech` and no dispatch;
7. runs the library-level job: the gateway's relay client and AudioDispatcher
   in a process of their own send the tone's PCM.

It prints each process's log, the timings and `HARNESS PASS` or
`HARNESS FAIL`, and leaves everything in `target/gateway-dev/harness/`.
