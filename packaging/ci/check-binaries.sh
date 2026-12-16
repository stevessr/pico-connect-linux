#!/usr/bin/env bash
# Sanity checks on an unpacked release tree (packaging/build-release.sh output):
#  - no ELF needs a glibc newer than the baseline (default 2.35 = Ubuntu 22.04 / Debian 12+),
#  - no RPATH/RUNPATH leaks a build-machine path,
#  - the shared objects resolve their own NEEDED libraries on this machine.
# Usage: check-binaries.sh <stage-dir> [max-glibc]
set -euo pipefail
STAGE="${1:?usage: $0 <stage-dir> [max-glibc]}"
MAX="${2:-2.35}"
fail=0
while IFS= read -r -d '' f; do
  file -b "$f" | grep -q '^ELF' || continue
  newest="$(objdump -T "$f" | grep -o 'GLIBC_[0-9.]*' | sed 's/GLIBC_//' | sort -uV | tail -1)"
  if [ -n "$newest" ] && [ "$(printf '%s\n%s\n' "$newest" "$MAX" | sort -V | tail -1)" != "$MAX" ]; then
    echo "::error::$f needs GLIBC_$newest (> $MAX)"; fail=1
  fi
  if readelf -d "$f" | grep -qE 'R(UN)?PATH'; then
    echo "::error::$f has an RPATH/RUNPATH: $(readelf -d "$f" | grep -E 'R(UN)?PATH')"; fail=1
  fi
  missing="$(ldd "$f" 2>&1 | grep 'not found' || true)"
  if [ -n "$missing" ]; then echo "::error::$f: unresolved libraries:"; echo "$missing"; fail=1; fi
  echo "ok  ${f#"$STAGE"/}  (glibc ${newest:-none})"
done < <(find "$STAGE" -type f -print0)
exit "$fail"
