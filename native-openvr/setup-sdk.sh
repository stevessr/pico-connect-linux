#!/usr/bin/env bash
# Fetch build-only upstream ABI inputs; no system or Steam configuration changes.
set -euo pipefail
dst=${1:?pass a destination for build dependencies}
mkdir -p "$dst"/{openvr/headers,openvr/src,openvr/lib/linux64,abi,json/nlohmann}
commit=89a78f2224fae83a99334ee87609be92daed17f1
base=https://raw.githubusercontent.com/ValveSoftware/openvr
for file in headers/openvr.h src/ivrclientcore.h lib/linux64/libopenvr_api.so; do
  curl -fSsL --retry 3 "$base/$commit/$file" -o "$dst/openvr/$file"
done
for v in 1.16.8 2.5.1 2.12.14 2.15.6; do
  curl -fSsL --retry 3 "$base/v$v/headers/openvr.h" -o "$dst/abi/$v.h"
done
curl -fSsL --retry 3 https://raw.githubusercontent.com/nlohmann/json/v3.12.0/single_include/nlohmann/json.hpp \
  -o "$dst/json/nlohmann/json.hpp"
