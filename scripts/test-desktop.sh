#!/usr/bin/env bash
# X11/PICO 4 regression suite. Never run the input tests on the user's X display.
set -euo pipefail
cd "$(dirname "$0")/.."
rounds=${1:-1}
[[ $rounds =~ ^[1-9][0-9]*$ ]] || { echo "Usage: $0 [rounds]" >&2; exit 2; }
for tool in python3 xvfb-run xauth xrandr ffmpeg ffprobe gst-launch-1.0; do
    command -v "$tool" >/dev/null || { echo "Missing $tool" >&2; exit 1; }
done
# The GTK test needs a Python 3 with the GTK 3 bindings (PyGObject). Take $PYTHON if set,
# else the first python3 on PATH that has them: a venv or Nix shell python may not.
find_gtk_python() {
    local candidates=() dir
    [[ -n ${PYTHON:-} ]] && candidates+=("$PYTHON")
    IFS=: read -ra dirs <<< "$PATH"
    for dir in "${dirs[@]}"; do
        [[ -x $dir/python3 ]] && candidates+=("$dir/python3")
    done
    for py in "${candidates[@]}"; do
        "$py" -c 'import gi; gi.require_version("Gtk", "3.0"); from gi.repository import Gtk' \
            2>/dev/null && { echo "$py"; return; }
    done
    return 1
}
PICO_TEST_PYTHON=$(find_gtk_python) || {
    echo "No python3 with the GTK 3 bindings (PyGObject) on PATH; set PYTHON" >&2
    exit 1
}
export PICO_TEST_PYTHON
echo "GTK tests use $PICO_TEST_PYTHON"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cargo test --release --locked --lib --bins --tests \
    --no-run --message-format=json-render-diagnostics > "$tmp/artifacts"
# Ask Cargo which executables were just built. Never pick a stale hash from target/.
python3 - "$tmp/artifacts" > "$tmp/bins" <<'PY'
import json, os, sys
found={}
for line in open(sys.argv[1]):
    a=json.loads(line)
    if a['reason']!='compiler-artifact' or not a['profile']['test'] or not a.get('executable'): continue
    name=a['target']['kind'][0]+'/'+a['target']['name']
    path=a['executable']
    assert os.access(path,os.X_OK),path
    found[name]=path
for key in ['lib/pico_connect_linux','bin/pico-connect-linux','bin/pico-connect-gui','test/protocol_e2e','test/x11']:
    print(found[key])
PY
mapfile -t bins < "$tmp/bins"
unset WAYLAND_DISPLAY NIRI_SOCKET HYPRLAND_INSTANCE_SIGNATURE PICO_LONG_PRESS_MS PICO_JOYSTICK_SCROLL_INVERT PICO_TOUCH_OUTPUT
export XDG_SESSION_TYPE=x11 PIPEWIRE_REMOTE=pico-test-isolated
export XDG_RUNTIME_DIR="$tmp" XDG_CONFIG_HOME="$tmp/config" PULSE_SERVER="unix:$tmp/no-pulse"
for ((i=1; i<=rounds; ++i)); do
    echo "Desktop round $i / $rounds"
    xvfb-run -a -s '-screen 0 3840x2160x24 -noreset -nolisten tcp' bash -ec '
        export PICO_TEST_XVFB="$DISPLAY"
        for bin in "$@"; do
            timeout 120 "$bin" --include-ignored --test-threads=1
        done
    ' bash "${bins[@]}"
done
