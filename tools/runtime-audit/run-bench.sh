#!/usr/bin/env bash
set -euo pipefail
root=$(cd -- "$(dirname -- "$0")" && pwd)
out=$(mktemp -d)
trap 'rm -f -- "$out/bench"; rmdir -- "$out"' EXIT
rustc --edition=2024 -O "$root/bench.rs" -o "$out/bench"
"$out/bench"
