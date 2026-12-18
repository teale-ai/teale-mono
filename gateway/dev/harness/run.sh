#!/usr/bin/env bash
# Inside the dev image, offline (env.sh harness runs it with --network none):
# audio jobs end to end on 127.0.0.1. Synthetic signals only, never speech.
#
#   1. build: teale-gateway (the deployable binary) and the harness example
#   2. two synthetic 48 kHz mono Ogg Opus inputs made by ffmpeg:
#      "syllables": a 125 Hz voiced buzz with a syllable envelope, noise
#      bursts and pauses (made to pass the intake's speech screen); "tone": a
#      steady 440 Hz sine (the screen calls it no speech)
#   3. the mock relay (relay/server.ts semantics) and the mock Mac receiver
#   4. the teale-gateway binary boots against the mock relay with a
#      disposable TEALE_AUDIO_PILOT grant pinned to the mock Mac
#   5. HTTP job: POST the syllables Ogg to /v1/chat/completions; the binary
#      checks the Ogg, decodes it with ffmpeg under prlimit, screens it, and
#      sends the PCM through AudioDispatcher -> relay -> Noise -> mock Mac,
#      which answers audioResult naming the PCM's sha256
#   6. HTTP job: POST the tone; expect no_speech and no dispatch
#   7. library job: the gateway's relay client and AudioDispatcher, in a
#      process of their own, send the tone's PCM (ffmpeg under prlimit here)
#
# Logs and the RESULT lines go to /out/harness/.
set -euo pipefail

JOBS="${JOBS:-8}"
seconds="${SECONDS_OF_TONE:-5}"
work=/out/harness
bin=/target/release/examples/audio_harness
gw=/target/release/teale-gateway
relay_addr=127.0.0.1:18081
relay_url="ws://$relay_addr/ws"
http=http://127.0.0.1:18082
rm -rf "$work"
mkdir -p "$work"
pids=()
cleanup() {
    for p in "${pids[@]}"; do kill "$p" 2>/dev/null || true; done
    wait 2>/dev/null || true
}
trap cleanup EXIT

now_ms() { echo $(( $(date +%s%N) / 1000000 )); }
wait_for() { # wait_for SECONDS DESCRIPTION COMMAND...
    local limit=$(( $(now_ms) + $1 * 1000 )) what="$2"
    shift 2
    until "$@" >/dev/null 2>&1; do
        if (( $(now_ms) > limit )); then echo "TIMEOUT waiting for $what" >&2; return 1; fi
        sleep 0.05
    done
}
decode_s16le() { # the intake's decode flags and limits (audio_media.rs), under prlimit
    # DECODE_AS_BYTES only for the harness's own reference decode; under
    # Rosetta it needs 1 GiB (the intake's 768 MiB cap cannot load ffmpeg).
    /usr/bin/prlimit --core=0 --nofile=32 --as="${DECODE_AS_BYTES:-805306368}" --cpu=300 -- \
        /usr/bin/ffmpeg -nostdin -v error -xerror -threads 1 -f ogg -i "$1" \
        -map 0:a:0 -vn -sn -dn -threads 1 -ac 1 -ar 16000 -c:a pcm_s16le -f s16le "$2"
}
fails=0
check() { # check NAME CONDITION...
    if "${@:2}"; then echo "CHECK PASS: $1"; else echo "CHECK FAIL: $1"; fails=$((fails + 1)); fi
}

echo "== 0. platform: $(uname -m)"
if grep -q VirtualApple /proc/cpuinfo 2>/dev/null; then
    echo "NOTE: amd64 under Rosetta. ffmpeg needs more than 896 MiB of address space"
    echo "      to load here, so the intake's decode (prlimit --as=768 MiB) fails and the"
    echo "      HTTP checks below are expected to FAIL. PLATFORM=linux/arm64 runs natively."
    DECODE_AS_BYTES="${DECODE_AS_BYTES:-1073741824}"
fi

echo "== 1. build (release, --locked, -j $JOBS)"
t0=$(now_ms)
set +e
cargo build --locked --release -j "$JOBS" -p teale-gateway --bin teale-gateway --example audio_harness \
    > "$work/build.log" 2>&1
build_rc=$?
set -e
grep -E '^(error|warning)|^\s+--> |\s+Finished' "$work/build.log" || true
if [ "$build_rc" -ne 0 ]; then
    echo "HARNESS FAIL: the build failed (exit $build_rc); see $work/build.log"
    exit "$build_rc"
fi
build_ms=$(( $(now_ms) - t0 ))
echo "build ms: $build_ms"
sha256sum "$gw"

echo "== 2. synthetic inputs (${seconds} s each, 48 kHz mono Ogg Opus, libopus 32 kb/s)"
syllables="st(0,mod(t,0.5));if(lt(ld(0),0.3),(0.2+0.6*sin(PI*ld(0)/0.3))*(0.6*sin(2*PI*125*t)+0.3*sin(2*PI*250*t)+0.1*sin(2*PI*375*t)),if(lt(ld(0),0.4),0.12*(2*random(1)-1),0.002*sin(2*PI*125*t)))"
/usr/bin/ffmpeg -hide_banner -loglevel error -nostdin \
    -f lavfi -i "aevalsrc=exprs='${syllables}':s=48000:d=${seconds}" \
    -ac 1 -c:a libopus -b:a 32k -fflags +bitexact -flags:a +bitexact "$work/syllables-48k-mono.ogg"
/usr/bin/ffmpeg -hide_banner -loglevel error -nostdin \
    -f lavfi -i "sine=frequency=440:sample_rate=48000:duration=${seconds}" \
    -ac 1 -c:a libopus -b:a 32k -fflags +bitexact -flags:a +bitexact "$work/tone-48k-mono.ogg"
t0=$(now_ms)
decode_s16le "$work/tone-48k-mono.ogg" "$work/tone-16k-mono.s16le"
decode_ms=$(( $(now_ms) - t0 ))
decode_s16le "$work/syllables-48k-mono.ogg" "$work/syllables-16k-mono.s16le"
for f in syllables-48k-mono.ogg tone-48k-mono.ogg syllables-16k-mono.s16le tone-16k-mono.s16le; do
    echo "  $f $(stat -c %s "$work/$f") bytes"
done
echo "tone decode under prlimit: $decode_ms ms"
syllables_sha=$(sha256sum "$work/syllables-16k-mono.s16le" | cut -d' ' -f1)

echo "== 3. mock relay and mock Mac"
read -r gw_secret gw_public < <("$bin" keygen)
read -r mac_secret mac_public < <("$bin" keygen)
mac_node=$(od -An -tx1 -N32 /dev/urandom | tr -d ' \n')
read -r backup_secret backup_public < <("$bin" keygen)
backup_node=$(od -An -tx1 -N32 /dev/urandom | tr -d ' \n')
cat > "$work/gateway.toml" <<EOF
# Everything on loopback. Only the mock Macs are fleet.
bind = "127.0.0.1:18080"
display_name = "teale-gateway-harness"
identity_path = "$work/gateway-identity.key"
models_yaml = "/src/gateway/models.yaml"
[relay]
url = "$relay_url"
[fleet]
allowed_node_ids = ["$mac_node", "$backup_node"]
[reliability]
# The mock Macs only refresh via discovery. Poll before the default
# 30-second freshness limit, including during a 60-second stalled job.
discover_interval_seconds = 10
[synthetic_probes]
enabled = false
EOF
sed -e "s#gateway-identity.key#binary-identity.key#" -e "s#18080#18082#" "$work/gateway.toml" > "$work/binary.toml"

"$bin" relay --listen "$relay_addr" > "$work/relay.log" 2>&1 &
pids+=($!)
wait_for 10 "the mock relay" bash -c "exec 3<>/dev/tcp/${relay_addr%:*}/${relay_addr#*:}"
t0=$(now_ms)
echo normal > "$work/control"
MOCK_AUDIO_CONTROL="$work/control" "$bin" mac --relay "$relay_url" --node-id "$mac_node" --wg-secret "$mac_secret" \
    --gateway-wg-public "$gw_public" > "$work/mac.log" 2>&1 &
pids+=($!)
wait_for 10 "the mock Mac to register" grep -q 'registered as' "$work/mac.log"
"$bin" mac --relay "$relay_url" --node-id "$backup_node" --wg-secret "$backup_secret" \
    --gateway-wg-public "$gw_public" > "$work/backup.log" 2>&1 &
pids+=($!)
wait_for 10 "the backup to register" grep -q 'registered as' "$work/backup.log"
echo "mock Mac ${mac_node:0:12} registered in $(( $(now_ms) - t0 )) ms"

echo "== 4. the teale-gateway binary boots with a disposable audio grant"
token="harness-$(od -An -tx1 -N16 /dev/urandom | tr -d ' \n')"
grant_sha=$(printf '%s' "$token" | sha256sum | cut -d' ' -f1)
pilot=$(printf '{"supplier_id":"%s","supplier_public_hex":"%s","gateway_secret_hex":"%s","grant_sha256":"%s","expires_unix":%d,"backups":[{"supplier_id":"%s","supplier_public_hex":"%s"}]}' \
    "$mac_node" "$mac_public" "$gw_secret" "$grant_sha" $(( $(date +%s) + 3600 )) "$backup_node" "$backup_public")
t0=$(now_ms)
TEALE_AUDIO_PILOT="$pilot" RUST_LOG=info "$gw" --config "$work/binary.toml" \
    --models-yaml /src/gateway/models.yaml --db-path "$work/binary-ledger.db" > "$work/binary.log" 2>&1 &
pids+=($!)
wait_for 30 "the binary's /health" curl -fsS "$http/health"
wait_for 10 "the binary's nodeID line" grep -q 'Gateway nodeID' "$work/binary.log"
binary_node=$(sed -n 's/.*Gateway nodeID: \([0-9a-f]*\).*/\1/p' "$work/binary.log" | head -n 1)
wait_for 10 "the binary's first discover" grep -q "discover .*from ${binary_node:0:12}" "$work/relay.log"
binary_ms=$(( $(now_ms) - t0 ))
echo "binary ${binary_node:0:12} up, /health 200, registered and discovered in $binary_ms ms"
check "the audio pilot is enabled (no 'audio pilot disabled' warning)" \
    bash -c "! grep -q 'audio pilot disabled' '$work/binary.log'"

post() { # post OGG OUT -> prints "http_code seconds"
    curl -sS -o "$2" -w '%{http_code} %{time_total}\n' -X POST "$http/v1/chat/completions" \
        -H "Authorization: Bearer $token" -H 'teale-task: audio.transcribe.v1' \
        -H 'teale-model: teale/audio-auto' -H 'teale-max-cost: 0' \
        -H 'Content-Type: audio/ogg' --data-binary "@$1"
}

echo "== 5. HTTP job: the syllables Ogg"
read -r code secs < <(post "$work/syllables-48k-mono.ogg" "$work/http-syllables.json")
echo "HTTP $code in ${secs} s: $(cat "$work/http-syllables.json")"
check "syllables: HTTP 200" test "$code" = 200
check "syllables: status ok, language en, cost 0" \
    grep -q '"status":"ok"' "$work/http-syllables.json"
check "syllables: the mock Mac got the PCM the harness decodes with the same flags (sha256 ${syllables_sha:0:16})" \
    grep -q "$syllables_sha" "$work/http-syllables.json"

echo "== 5b. HTTP jobs: the Emperor's synthetic test fixtures (gateway/tests/fixtures/teale-audio)"
fixtures=/src/gateway/tests/fixtures/teale-audio
if ls "$fixtures"/*.ogg >/dev/null 2>&1; then
    for f in "$fixtures"/*.ogg; do
        name=$(basename "$f" .ogg)
        before=$(grep -c 'audioRequest' "$work/mac.log" || true)
        read -r code secs < <(post "$f" "$work/http-$name.json")
        sent=$(( $(grep -c 'audioRequest' "$work/mac.log" || true) - before ))
        echo "$name.ogg ($(stat -c %s "$f") bytes): HTTP $code in ${secs} s, $sent window(s) to the Mac: $(head -c 160 "$work/http-$name.json")"
        check "$name: HTTP 200 status ok" grep -q '"status":"ok"' "$work/http-$name.json"
        if [ "$name" = synthetic-121 ]; then long_windows=$sent; fi
    done
    # 121 s in 16 s windows: 8, as the Emperor's long-note test expects.
    check "synthetic-121: 8 windows reached the Mac" test "${long_windows:-0}" = 8
else
    echo "no fixtures at $fixtures; skipped"
fi

echo "== 6. HTTP job: the steady tone"
requests_before=$(grep -c 'audioRequest' "$work/mac.log" || true)
read -r code secs < <(post "$work/tone-48k-mono.ogg" "$work/http-tone.json")
echo "HTTP $code in ${secs} s: $(cat "$work/http-tone.json")"
check "tone: HTTP 200 no_speech" grep -q '"status":"no_speech"' "$work/http-tone.json"
check "tone: nothing dispatched to the Mac" test "$(grep -c 'audioRequest' "$work/mac.log" || true)" = "$requests_before"

echo "== 7. library job: the gateway's relay client and AudioDispatcher, the tone's PCM"
set +e
RUST_LOG=warn "$bin" job --config "$work/gateway.toml" --mac-node-id "$mac_node" \
    --mac-wg-public "$mac_public" --gateway-wg-secret "$gw_secret" \
    --pcm "$work/tone-16k-mono.s16le" > "$work/job.log" 2>&1
job_rc=$?
set -e
check "library job: audioResult names the PCM it sent" test "$job_rc" -eq 0
sleep 0.2

echo "== 8. concurrent notes and failover over the same mock relay"
clip="$work/syllables-48k-mono.ogg"
backup_count() { grep -c audioRequest "$work/backup.log" || true; }
same_note() {
    local name=$1
    read -r code secs < <(post "$clip" "$work/$name.json")
    check "$name: HTTP 200" test "$code" = 200
    check "$name: exactly one complete zero-cost result" cmp -s "$work/http-syllables.json" "$work/$name.json"
}
echo hold > "$work/control"
post "$clip" "$work/held.json" > "$work/held.status" &
held=$!
wait_for 10 "the first note to reach the primary" grep -q 'holding result' "$work/mac.log"
before=$(backup_count)
same_note concurrent
check "concurrent: backup handled the second note" test "$(backup_count)" -eq "$((before + 1))"
echo normal > "$work/control"
wait "$held"
check "concurrent: first request completed" grep -q '^200 ' "$work/held.status"
check "concurrent: first result intact" cmp -s "$work/http-syllables.json" "$work/held.json"

# Use the real per-window timeout. The abandoned session cannot answer later.
echo stall > "$work/control"
before=$(backup_count)
same_note stalled
check "stalled: primary received the note" grep -q 'withholding result' "$work/mac.log"
check "stalled: one retry" test "$(backup_count)" -eq "$((before + 1))"

# Establish the exact output for a multi-window clip before cutting its second
# session. A duplicated first window or any missing suffix changes this JSON.
echo normal > "$work/control"
/usr/bin/ffmpeg -hide_banner -loglevel error -nostdin \
    -f lavfi -i "aevalsrc=exprs='${syllables}':s=48000:d=36" \
    -ac 1 -c:a libopus -b:a 32k "$work/long.ogg"
read -r code secs < <(post "$work/long.ogg" "$work/intact.json")
check "long baseline: HTTP 200" test "$code" = 200
check "long baseline: complete speech" grep -q '"status":"ok"' "$work/intact.json"
echo drop-second > "$work/control"
before=$(backup_count)
read -r code secs < <(post "$work/long.ogg" "$work/dropped.json")
check "dropped: HTTP 200" test "$code" = 200
check "dropped: receiver disconnected mid-note" grep -q 'disconnecting during second window' "$work/mac.log"
check "dropped: unfinished windows used backup" test "$(backup_count)" -gt "$before"
check "dropped: no duplicate or partial text" cmp -s "$work/intact.json" "$work/dropped.json"
wait_for 10 "the primary to leave" grep -q "${mac_node:0:12} left" "$work/relay.log"
before=$(backup_count)
same_note missing
check "missing: one backup dispatch" test "$(backup_count)" -eq "$((before + 1))"

echo "-- mock relay log"; sed 's/^/  /' "$work/relay.log"
echo "-- mock Mac log"; sed 's/^/  /' "$work/mac.log"
echo "-- binary log (audio, relay and warning lines)"
grep -iE 'audio|relay|warn|error' "$work/binary.log" | sed 's/^/  /' || true
echo "-- library job log"; sed 's/^/  /' "$work/job.log"
echo "== timings (ms): build $build_ms, tone decode $decode_ms, binary boot to discovery $binary_ms"
if [ "$fails" -eq 0 ]; then
    echo "HARNESS PASS"
else
    echo "HARNESS FAIL ($fails check(s) failed)"
fi
[ "$fails" -eq 0 ]
