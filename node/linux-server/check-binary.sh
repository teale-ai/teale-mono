#!/usr/bin/env bash
# Checks that a teale-node binary meets the server package's floor: it may
# require glibc 2.35 (Ubuntu 22.04) at most, and link only the libraries
# below. Fails when it needs more, or when readelf's output cannot be read.
#
#   node/linux-server/check-binary.sh <teale-node-bin>
#
# Reads the glibc versions the way cli/build-linux-release.sh does
# (readelf -V, compared with sort -V), but only from the version-needs
# entries the loader enforces. An entry flagged WEAK does not count: the
# linker sets that flag when every symbol bound to the version is a weak
# reference (Rust std's optional pidfd_spawnp/pidfd_getpid, GLIBC_2.39, when
# built against a newer glibc), and the loader does not refuse a binary
# whose weak version need is missing.
set -euo pipefail

GLIBC_FLOOR="2.35"
# OpenSSL 3 (reqwest's native-tls), the GCC unwinder, glibc's libm and libc,
# and glibc's own loader (every dynamically linked binary's interpreter).
ALLOWED_NEEDED="libssl.so.3 libcrypto.so.3 libgcc_s.so.1 libm.so.6 libc.so.6 ld-linux-x86-64.so.2"

if [[ "$#" -ne 1 ]]; then
  echo "usage: $0 <teale-node-bin>" >&2
  exit 64
fi
BIN="$1"
FAILED=0

echo "== libraries (NEEDED)"
NEEDED="$(readelf -d "$BIN" | sed -n 's/.*(NEEDED).*Shared library: \[\(.*\)\]$/\1/p')"
if [[ -z "$NEEDED" ]]; then
  echo "no NEEDED entries found in $BIN" >&2
  exit 1
fi
while IFS= read -r lib; do
  if [[ " $ALLOWED_NEEDED " == *" $lib "* ]]; then
    echo "  $lib"
  else
    echo "  $lib  NOT ALLOWED (allowed: $ALLOWED_NEEDED)" >&2
    FAILED=1
  fi
done <<< "$NEEDED"

echo "== version needs (.gnu.version_r)"
# binutils prints one line per needed version:
#   0x0010:   Name: GLIBC_2.34  Flags: none  Version: 3
# The symbol-version table lines elsewhere in -V's output name versions in
# parentheses and are not read.
NEEDS="$(readelf -V "$BIN" | awk '
  / Name: [^ ]+  Flags: / {
    name = $0; sub(/.* Name: /, "", name); sub(/ .*/, "", name)
    flags = $0; sub(/.*  Flags: /, "", flags); sub(/  Version: .*/, "", flags)
    print ((flags ~ /WEAK/) ? "weak" : "required"), name
  }')"
if [[ -z "$NEEDS" ]]; then
  echo "no version needs found in $BIN" >&2
  exit 1
fi
printf '%s\n' "$NEEDS" | grep -v ' GLIBC_' | sed 's/^/  /' || true

REQUIRED_GLIBC="$(printf '%s\n' "$NEEDS" | sed -n 's/^required GLIBC_//p' | sort -V)"
WEAK_GLIBC="$(printf '%s\n' "$NEEDS" | sed -n 's/^weak GLIBC_//p' | sort -V)"
if [[ -z "$REQUIRED_GLIBC" ]]; then
  echo "no GLIBC version needs found in $BIN" >&2
  exit 1
fi
if printf '%s\n' "$REQUIRED_GLIBC" | grep -qv '^[0-9][0-9.]*$'; then
  echo "unexpected GLIBC version need: $(printf '%s\n' "$REQUIRED_GLIBC" | grep -v '^[0-9][0-9.]*$' | tr '\n' ' ')" >&2
  FAILED=1
fi
NEEDS_GLIBC="$(printf '%s\n' "$REQUIRED_GLIBC" | grep '^[0-9][0-9.]*$' | tail -n 1 || true)"
echo "  glibc, required: $(printf '%s\n' "$REQUIRED_GLIBC" | tr '\n' ' ')"
echo "  glibc, weak (not required): $(printf '%s\n' "${WEAK_GLIBC:-none}" | tr '\n' ' ')"

if [[ -z "$NEEDS_GLIBC" ]]; then
  FAILED=1
elif [[ "$(printf '%s\n' "$NEEDS_GLIBC" "$GLIBC_FLOOR" | sort -V | tail -n 1)" != "$GLIBC_FLOOR" ]]; then
  echo "$BIN requires glibc $NEEDS_GLIBC, newer than the $GLIBC_FLOOR floor" >&2
  FAILED=1
fi

if [[ "$FAILED" -ne 0 ]]; then
  echo "FAILED: $BIN does not meet the server package's floor" >&2
  exit 1
fi
echo "ok: requires glibc $NEEDS_GLIBC or newer (floor $GLIBC_FLOOR); links only allowed libraries"
