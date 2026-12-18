#!/usr/bin/env bash
# Inside the dev image: prove /usr/bin/ffmpeg, run under /usr/bin/prlimit,
# decodes a synthetic 48 kHz mono Ogg Opus tone to 16 kHz mono s16le WAV of
# the right length. Synthetic tone only; never real speech.
#
#   gateway/dev/env.sh ffmpeg
#
# SECONDS_OF_TONE (default 5) sets the tone's length. Outputs go to /out/ffmpeg/.
set -euo pipefail

seconds="${SECONDS_OF_TONE:-5}"
dir=/out/ffmpeg
mkdir -p "$dir"
rm -f "$dir/tone-48k-mono.ogg" "$dir/tone-16k-mono.wav"

echo "== versions"
/usr/bin/ffmpeg -hide_banner -version | head -n 1
/usr/bin/prlimit --version

echo "== synthetic tone: ${seconds} s, 440 Hz sine, 48 kHz mono, Ogg Opus (libopus, 32 kb/s)"
/usr/bin/ffmpeg -hide_banner -loglevel error -nostdin \
    -f lavfi -i "sine=frequency=440:sample_rate=48000:duration=${seconds}" \
    -ac 1 -c:a libopus -b:a 32k -fflags +bitexact -flags:a +bitexact \
    "$dir/tone-48k-mono.ogg"
/usr/bin/ffprobe -hide_banner -loglevel error -show_entries stream=codec_name,sample_rate,channels \
    -of compact=p=0 "$dir/tone-48k-mono.ogg"

echo "== decode under prlimit: 16 kHz mono s16le WAV"
# The limits a request-time decode would run under: 10 s of CPU, 1 GiB of
# address space, a 64 MiB output cap, no core file, 64 open files.
start=$(date +%s%N)
/usr/bin/prlimit --cpu=10 --as=1073741824 --fsize=67108864 --core=0 --nofile=64 -- \
    /usr/bin/ffmpeg -hide_banner -loglevel error -nostdin -i "$dir/tone-48k-mono.ogg" \
    -vn -ac 1 -ar 16000 -c:a pcm_s16le -fflags +bitexact -flags:a +bitexact \
    -f wav "$dir/tone-16k-mono.wav"
end=$(date +%s%N)
echo "decode ms: $(( (end - start) / 1000000 ))"

python3 -I - "$dir/tone-16k-mono.wav" "$seconds" <<'PY'
import sys, wave, array, math
path, seconds = sys.argv[1], float(sys.argv[2])
with wave.open(path, "rb") as w:
    rate, channels, width, frames = w.getframerate(), w.getnchannels(), w.getsampwidth(), w.getnframes()
    data = w.readframes(frames)
samples = array.array("h", data)
expected = int(round(seconds * 16000))
rms = math.sqrt(sum(s * s for s in samples) / max(len(samples), 1)) / 32768
print(f"wav: {rate} Hz, {channels} channel(s), {8 * width}-bit, {frames} frames "
      f"({frames / rate:.4f} s), rms {rms:.3f}; expected {expected} frames")
# lavfi's sine source peaks at 1/8 full scale: rms 0.125 / sqrt(2) = 0.088.
ok = rate == 16000 and channels == 1 and width == 2 and frames == expected and 0.07 < rms < 0.11
print("FFMPEG CHECK " + ("PASS" if ok else "FAIL"))
sys.exit(0 if ok else 1)
PY
sha256sum "$dir/tone-48k-mono.ogg" "$dir/tone-16k-mono.wav"
