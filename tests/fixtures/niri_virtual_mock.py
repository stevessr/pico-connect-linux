#!/usr/bin/env python3
"""A process-boundary fixture for the CLI. Never touches a real compositor."""
import json
import os
from pathlib import Path
import sys

kind = os.environ["TEST_NIRI"]
state = Path(os.environ["TEST_STATE"])
args = sys.argv[1:]
verbs = {"create-virtual-output", "remove-virtual-output"}
if args[:1] == ["msg"] and args[1] in verbs and args[2:] == ["--help"]:
    if kind == "stock":
        print(f"error: unrecognized subcommand '{args[1]}'", file=sys.stderr)
        sys.exit(2)
    sys.exit(0)

# Control existing outputs through the ordinary CLI, just as stock niri.
# Creation/removal and enumeration still have to request machine-readable replies.
if args[:2] == ["msg", "output"]:
    verb, *tail = args[1:]
else:
    assert args[:2] == ["msg", "--json"], args
    verb, *tail = args[2:]
    assert verb != "output", args


def output(width, height, hz, enabled):
    return {
        "modes": [{"width": width, "height": height, "refresh_rate": hz * 1000}],
        "current_mode": 0 if enabled else None,
        "logical": {"x": 1920, "y": 0, "width": width, "height": height,
                    "transform": "Normal"} if enabled else None,
    }


if kind == "stock":
    outputs = {"Virtual-1": output(1200, 1920, 60, False)}
elif state.exists():
    outputs = json.loads(state.read_text())
else:
    outputs = {"external": output(1920, 1080, 60, True)}

reply = {}
if verb == "create-virtual-output":
    if kind == "fail":
        print("native request rejected", file=sys.stderr)
        sys.exit(1)
    assert kind == "native" and tail[::2] == ["--name", "--width", "--height", "--refresh-rate"], tail
    name, width, height, hz = tail[1::2]
    assert name.startswith("PICO-Virtual-") and name not in outputs, name
    outputs[name] = output(int(width), int(height), int(hz), True)
    state.write_text(json.dumps(outputs))
    reply = {"name": name}
elif verb == "remove-virtual-output":
    assert kind == "native" and len(tail) == 1 and tail[0] != "external", tail
    del outputs[tail[0]]
    state.write_text(json.dumps(outputs))
elif verb == "output":
    name, action, *rest = tail
    assert name in outputs and name != "external", tail
    if kind == "stock":
        assert (action, rest) in (
            ("on", []),
            ("custom-mode", ["1200x1920@60.000"]),
            ("position", ["set", "--", "0", "0"]),
        ), tail
    else:
        assert action == "off" and not rest, tail
        mode = outputs[name]["modes"][0]
        outputs[name] = output(mode["width"], mode["height"], mode["refresh_rate"] // 1000, False)
        state.write_text(json.dumps(outputs))
elif verb == "outputs":
    assert not tail, tail
    reply = outputs
else:
    raise AssertionError(args)
print(json.dumps(reply))
