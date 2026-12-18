"""Select checks from the complete PR merge diff. Paths never become commands."""
import os
import shlex
import subprocess
import sys
from pathlib import Path

# Tokens ending in :: are nextest library name filters. The other tokens select
# complete test binaries, native checks or an explicitly supported ignored test.
FULL_RUST = {"all-rust", "vulkan-video", "onevpl", "hevc", "desktop-wire", "x11"}
FULL = FULL_RUST | {"driver", "vulkan"}
HEVC_TESTS = [
    "ffmpeg_hevc_startup_feedback_preserves_first_pose_and_idr",
    "invalid_qsv_node_falls_back_to_ffmpeg_with_a_fresh_idr",
    "shm_fallback_pipeline_produces_hevc_access_units",
]
WIRE_TEST = "desktop_restart_preserves_wire_sequence_with_software_capture"

# These include suites which invoke FFmpeg or software-capture checks that
# otherwise might silently skip on a minimal hosted runner.
FFMPEG_SCOPES = {"all-rust", "hevc", "desktop-wire", "protocol", "x11", "media::",
                 "media::encoder::", "media::encoder_probe::", "session::refresh_cap_tests::"}

DRIVER_SHARED = {"nvenc_direct.h", "cuda_timeline_abi.h", "third_party/nvEncodeAPI.h"}
NV12_INPUTS = {
    "build.sh", "bench-nv12.sh", "tests/nv12_gpu_bench.cpp", "aadt_axis_table.h",
    "gpu_timestamp.h", "stereo_nv12_layout.h", "stream_aadt_spv.h",
}


def affected(path):
    if path.endswith((".md", ".rst")) or path.startswith("docs/") or path in {".gitignore", "LICENSE", "NOTICE"}:
        return set()
    if path.startswith("steamvr-driver/"):
        name = path.removeprefix("steamvr-driver/")
        checks = {"driver"}
        if name.startswith("shaders/") or name in NV12_INPUTS:
            checks.add("vulkan")
        if name in DRIVER_SHARED:
            checks.add("desktop::")
        if name == "third_party/nvEncodeAPI.h":
            checks.update({"media::encoder_probe::", "onevpl"})
        if name == "driver_pico_linux.cpp":
            checks.add("vr::")  # IPC ABI shared with the Rust bridge
        return checks
    if path.startswith("src/gui/pages/encoder_picker"):
        return {"gui", "x11"}
    if path.startswith("src/gui/") or path == "tools/pack_controllers.py":
        return {"gui"}
    if path == "src/main.rs":
        return {"cli"}
    if path == "src/i18n.rs":
        return {"i18n::", "gui", "cli"}
    if path in {"src/desktop/benchmark.rs", "src/desktop/capture.rs", "src/desktop/virtual_display.rs"}:
        checks = {"desktop::", "session::refresh_cap_tests::", "gui", "media::encoder_probe::", "x11"}
        if path == "src/desktop/capture.rs":
            checks.update({"desktop-wire", "vulkan-video"})
        return checks
    if path == "src/desktop/input.rs":
        # The GUI editor round-trips desktop input bindings and tuning.
        return {"desktop::", "session::refresh_cap_tests::", "gui"}
    if path in {"src/desktop/native_qsv.c", "src/desktop/native_qsv.rs"}:
        return {"desktop::", "session::refresh_cap_tests::", "vr::", "hevc"}
    if path.startswith("src/desktop/vulkan_video/") or path in {
        "src/desktop/vulkan_nv12.rs", "src/desktop/native_screencopy.rs",
        "src/desktop/shaders/bgra_to_nv12.comp", "tests/vulkan_video_h264.sh",
    }:
        return {"desktop::", "session::refresh_cap_tests::", "vulkan-video"}
    if path.startswith("src/desktop/"):
        return {"desktop::", "session::refresh_cap_tests::"}
    if path.startswith("src/vr/"):
        checks = {"vr::", "runtime::", "session::"}
        if path in {"src/vr/session.rs", "src/vr/mod.rs", "src/vr/shm_encoder.rs", "src/vr/steamvr_bridge.rs"}:
            checks.add("hevc")
        return checks
    if path in {"src/transport/speaker.rs", "src/media/audio.rs"}:
        return {"transport::speaker::", "media::audio::"}
    if path.startswith("src/transport/"):
        checks = {"transport::", "session::", "protocol"}
        if path == "src/transport/tcp.rs":
            checks.update({"desktop::benchmark::", "desktop-wire", "x11", "vulkan-video"})
        return checks
    if path.startswith("src/media/"):
        if path in {"src/media/gpu.rs", "src/media/encoder_probe.rs", "src/media/native_probe.cpp"}:
            checks = {"media::", "desktop::", "gui", "onevpl", "session::", "x11"}
            if path in {"src/media/gpu.rs", "src/media/encoder_probe.rs"}:
                checks.add("vulkan-video")
            return checks
        if path in {"src/media/encoder.rs", "src/media/mod.rs"}:
            return {"media::", "desktop::", "vr::", "session::", "onevpl", "hevc", "desktop-wire", "x11"}
        return {"media::", "desktop::", "vr::", "session::", "transport::"}
    if path == "src/refresh_rate.rs":
        return {"refresh_rate::", "desktop::", "session::"}
    if path.startswith("src/discovery/"):
        return {"discovery::", "runtime::"}
    if path.startswith("src/rpc/"):
        return {"rpc::", "session::", "protocol"}
    if path == "tests/onevpl_probe.cpp":
        return {"onevpl", "media::encoder_probe::"}
    if path == "tests/protocol_e2e.rs":
        return {"protocol"}
    if path == "tests/niri.rs":
        return {"niri", "desktop::"}
    if path.startswith("examples/"):
        return {"examples"}
    if path in {".github/workflows/ada-ptx.yml", ".github/workflows/release-linux.yml"}:
        return set()  # independent workflows; fast syntax lint still applies
    if path.startswith(".github/"):
        return FULL
    # Includes Cargo.lock, manifests, build.rs, proto, toolchains, shared
    # session/runtime dispatch and new/unmapped modules. Never guess "no tests".
    return FULL_RUST


def plan(paths, manual=False):
    checks = FULL.copy() if manual else set().union(*(affected(p) for p in paths))
    if "all-rust" in checks:
        return FULL_RUST | (checks & {"driver", "vulkan"})
    return checks


def commands(checks):
    cargo = ["cargo", "+stable"]
    test = cargo + ["nextest", "run", "--locked", "--no-tests", "fail"]
    check = cargo + ["check", "--locked"]
    if "all-rust" in checks:
        yield test
    else:
        filters = sorted(t for t in checks if t.endswith("::"))
        if filters:
            yield test + ["--lib", *filters]
        for label, binary in [("gui", "pico-connect-gui"), ("cli", "pico-connect-linux")]:
            if label in checks:
                yield test + ["--bin", binary]
        if "protocol" in checks:
            yield test + ["--test", "protocol_e2e"]
        if "niri" in checks:
            # All current niri hooks require a consenting interactive session.
            yield check + ["--test", "niri"]
    if "vulkan-video" in checks:
        # The default build deliberately excludes the video queue backend.
        yield test + ["--features", "vulkan-video", "--lib", "desktop::vulkan_video::", "strict_vulkan"]
        yield check + ["--features", "vulkan-video", "--bins"]
    if "hevc" in checks:
        yield test + ["--lib", "--run-ignored", "only", *HEVC_TESTS]
    if "desktop-wire" in checks:
        yield test + ["--lib", "--run-ignored", "only", WIRE_TEST]
    if checks & {"examples", "all-rust"}:
        yield check + ["--examples"]
    rust = checks - {"driver", "vulkan", "examples", "x11"}
    if rust:
        if rust in ({"gui"}, {"cli"}):
            yield check + ["--bin", "pico-connect-gui" if "gui" in checks else "pico-connect-linux"]
        else:
            yield check + ["--bins"]


def changed(base=None, head=None, *, cwd=None):
    # Checkout is GitHub's test merge, not the PR head. Compare the merge tree
    # to the actual base parent, so unrelated base-branch commits do not affect
    # scope and conflict resolutions on the PR still count. A shallow checkout
    # retains the parent IDs in the raw commit.
    parents = subprocess.check_output(
        ["git", "show", "-s", "--format=%P", "HEAD"], cwd=cwd, text=True).split()
    if len(parents) != 2 or (base and parents[0] != base) or (head and parents[1] != head):
        raise ValueError("expected the pull request test merge with the reported base/head parents")
    raw = subprocess.check_output(
        ["git", "diff", "--no-ext-diff", "--name-only", "--no-renames", "-z", parents[0], "HEAD"],
        cwd=cwd)
    return [os.fsdecode(p) for p in raw.split(b"\0") if p]


def job_outputs(checks):
    return {
        "scope": " ".join(sorted(checks)), "rust": bool(list(commands(checks))),
        "driver": "driver" in checks, "vulkan": "vulkan" in checks,
        "onevpl": "onevpl" in checks, "ffmpeg": bool(checks & FFMPEG_SCOPES),
        "x11": "x11" in checks,
    }



def main():
    if sys.argv[1:] == ["run"]:
        for command in commands(set(os.environ["SCOPE"].split())):
            print("+", shlex.join(command), flush=True)
            subprocess.run(command, check=True)
        return
    event = os.environ["GITHUB_EVENT_NAME"]
    if event == "workflow_dispatch":
        checks = plan([], manual=True)
    elif event == "pull_request":
        checks = plan(changed(os.environ["PR_BASE_SHA"], os.environ["PR_HEAD_SHA"]))
    else:
        raise ValueError(f"unsupported scope event: {event}")
    outputs = job_outputs(checks)
    selected = outputs["scope"]
    with Path(os.environ["GITHUB_OUTPUT"]).open("a") as out:
        for key, value in outputs.items():
            print(f"{key}={str(value).lower()}", file=out)
    with Path(os.environ["GITHUB_STEP_SUMMARY"]).open("a") as summary:
        print("### Selected checks\n\n" + (f"`{selected}`" if selected else "Fast checks only"), file=summary)
        for command in commands(checks):
            print(f"- `{shlex.join(command)}`", file=summary)
        print("\nAda PTX is selected independently by its own workflow.", file=summary)


if __name__ == "__main__":
    main()
