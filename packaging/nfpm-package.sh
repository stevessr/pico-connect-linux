#!/usr/bin/env bash
# Make the .deb / .rpm / Arch packages from an unpacked release tree with nfpm.
# nfpm does not expand environment variables in `contents[].src`, so packaging/nfpm.yaml is
# rendered with envsubst first.
# Usage: packaging/nfpm-package.sh <stage-dir> <version> <outdir> [packager...]
#        (packagers default to: deb rpm archlinux)
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
STAGE="$(cd "${1:?usage: $0 <stage-dir> <version> <outdir> [packager...]}" && pwd)"
VERSION="${2:?version}"
OUT="${3:?outdir}"
shift 3
[ $# -gt 0 ] || set -- deb rpm archlinux

mkdir -p "$OUT"
config="$(mktemp --suffix=.yaml)"
trap 'rm -f "$config"' EXIT
STAGE="$STAGE" VERSION="${VERSION#v}" ROOT="$ROOT" envsubst '${STAGE} ${VERSION} ${ROOT}' \
  < "$ROOT/packaging/nfpm.yaml" > "$config"
for packager in "$@"; do
  nfpm package -f "$config" -p "$packager" -t "$OUT/"
done
