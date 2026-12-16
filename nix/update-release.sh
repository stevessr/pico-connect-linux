#!/usr/bin/env bash
# Pin nix/release.json to a published GitHub release: nix/update-release.sh 0.1.0
set -euo pipefail
version="${1:?usage: $0 <version>}"
version="${version#v}"
url="https://github.com/xkeyC/pico-connect-linux/releases/download/v${version}/pico-connect-linux-${version}-x86_64.tar.gz"
hash="$(nix store prefetch-file --json "$url" | sed -n 's/.*"hash": *"\([^"]*\)".*/\1/p')"
[ -n "$hash" ] || { echo "prefetch of $url failed" >&2; exit 1; }
cat > "$(dirname "$0")/release.json" <<JSON
{
  "version": "${version}",
  "hash": "${hash}"
}
JSON
echo "nix/release.json -> ${version} (${hash})"
