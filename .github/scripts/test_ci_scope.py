import subprocess
import tempfile
import unittest
from pathlib import Path

from ci_scope import FULL, FULL_RUST, HEVC_TESTS, WIRE_TEST, changed, commands, job_outputs, plan


class ScopeTests(unittest.TestCase):
    def test_no_heavy_jobs(self):
        for path in ["README.md", "docs/ci-checks.md", "LICENSE", ".github/workflows/ada-ptx.yml"]:
            self.assertFalse(plan([path]), path)
        self.assertFalse(list(commands(set())))

    def test_leaf_edits(self):
        self.assertEqual(plan(["src/gui/pages/logs.rs"]), {"gui"})
        self.assertEqual(plan(["src/main.rs"]), {"cli"})
        self.assertEqual(plan(["src/media/audio.rs"]), {"media::audio::", "transport::speaker::"})
        self.assertEqual(plan(["src/desktop/input.rs"]), {"desktop::", "session::refresh_cap_tests::", "gui"})
        self.assertEqual(plan(["src/transport/lan.rs"]), {"transport::", "session::", "protocol"})
        self.assertEqual(plan(["src/vr/vrcft.rs"]), {"vr::", "session::", "runtime::"})
        self.assertIn("onevpl", plan(["src/media/native_probe.cpp"]))
        self.assertIn("x11", plan(["src/desktop/benchmark.rs"]))
        self.assertIn("hevc", plan(["src/vr/shm_encoder.rs"]))

    def test_native_edges(self):
        self.assertEqual(plan(["steamvr-driver/hand_gestures.h"]), {"driver"})
        self.assertEqual(plan(["steamvr-driver/shaders/stream_aadt_nv12.comp"]), {"driver", "vulkan"})
        self.assertEqual(plan(["steamvr-driver/cuda_timeline_abi.h"]), {"desktop::", "driver"})
        self.assertIn("onevpl", plan(["steamvr-driver/third_party/nvEncodeAPI.h"]))
        self.assertNotIn("driver", plan(["src/desktop/shaders/ada_nv12_ptx.inc"]))
        self.assertFalse(list(commands({"driver", "vulkan"})))

    def test_vulkan_video_is_actually_built(self):
        for path in ("src/desktop/vulkan_video/h264.cpp", "src/desktop/vulkan_nv12.rs",
                     "src/desktop/capture.rs", "src/transport/tcp.rs", "src/media/gpu.rs",
                     "src/media/encoder_probe.rs", "build.rs", "tests/vulkan_video_h264.sh"):
            jobs = list(commands(plan([path])))
            self.assertTrue(any("nextest" in cmd and "vulkan-video" in cmd and
                                "desktop::vulkan_video::" in cmd for cmd in jobs), path)
            self.assertTrue(any("check" in cmd and "vulkan-video" in cmd and "--bins" in cmd
                                for cmd in jobs), path)
        self.assertNotIn("vulkan-video", plan(["src/desktop/input.rs"]))

    def test_broad_inputs_and_manual(self):
        for path in ["Cargo.lock", "Cargo.toml", "build.rs", ".cargo/config.toml", "proto/message.proto",
                     "src/session.rs", "src/runtime.rs", "src/new_shared.rs", "tests/new.rs"]:
            self.assertEqual(plan([path]), FULL_RUST, path)
        for path in [".github/scripts/ci_scope.py", ".github/actions/a/action.yml", ".github/workflows/new.yml"]:
            self.assertEqual(plan([path]), FULL)
        self.assertEqual(plan([], manual=True), FULL)
        full = list(commands(FULL))
        self.assertIn(["cargo", "+stable", "nextest", "run", "--locked", "--no-tests", "fail"], full)
        self.assertTrue(any(cmd[-3:] == HEVC_TESTS for cmd in full))
        self.assertIn(["cargo", "+stable", "check", "--locked", "--bins"], full)

    def test_union_and_target_arguments(self):
        checks = plan(["src/gui/actions.rs", "src/transport/framing.rs", "steamvr-driver/hand_gestures.h"])
        self.assertEqual(checks, {"gui", "transport::", "session::", "protocol", "driver"})
        jobs = list(commands(checks))
        self.assertIn(["--bin", "pico-connect-gui"], [cmd[-2:] for cmd in jobs])
        self.assertIn(["--test", "protocol_e2e"], [cmd[-2:] for cmd in jobs])
        self.assertTrue(any(cmd[-3:] == ["--lib", "session::", "transport::"] for cmd in jobs))
        self.assertFalse(any("pico-connect-linux" in cmd for cmd in jobs))
        self.assertNotIn("--lib", sum(commands({"gui"}), []))

    def test_optional_software_dependencies_and_nextest_fail_closed(self):
        for paths in [
            ["src/desktop/capture.rs"], ["src/transport/tcp.rs"],
            ["src/media/encoder.rs"], ["src/session.rs"],
        ]:
            chosen = plan(paths)
            self.assertIn("desktop-wire", chosen)
            self.assertTrue(job_outputs(chosen)["ffmpeg"])
            self.assertTrue(any(cmd[-1] == WIRE_TEST for cmd in commands(chosen)))
        self.assertTrue(job_outputs(plan(["src/desktop/benchmark.rs"]))["x11"])
        self.assertTrue(job_outputs(plan(["src/media/gpu.rs"]))["ffmpeg"])
        # The refresh-cap budget test starts TestPattern streams before
        # injecting a single failed worker. Other workers need real FFmpeg.
        self.assertTrue(job_outputs(plan(["src/desktop/input.rs"]))["ffmpeg"])
        for paths in [["src/gui/main.rs"], ["src/media/audio.rs"], ["README.md"]]:
            self.assertFalse(job_outputs(plan(paths))["ffmpeg"])
        self.assertTrue(all("--no-tests" in cmd for cmd in commands(FULL) if "nextest" in cmd))

    def test_real_merge_diff_keeps_both_paths_and_ignores_base_only_changes(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)

            def git(*args):
                return subprocess.check_output(
                    ["git", "-c", "user.name=CI Test", "-c", "user.email=ci@example.invalid", *args],
                    cwd=root, text=True, stderr=subprocess.PIPE).strip()

            def write(path, text="test"):
                file = root / path
                file.parent.mkdir(parents=True, exist_ok=True)
                file.write_text(text)

            git("init", "-b", "base")
            write("src/vr/old.rs")
            write("src/desktop/input.rs")
            git("add", ".")
            git("commit", "-m", "Initial tree")
            git("switch", "-c", "proposal")
            renamed = "src/gui/new\x1fname\nwith space.rs"
            write(renamed)
            (root / "src/vr/old.rs").unlink()
            (root / "src/desktop/input.rs").unlink()
            for i in range(305):
                write(f"docs/a{i:03d}.md")
            git("add", "-A")
            git("commit", "-m", "Mixed large change")
            head = git("rev-parse", "HEAD")
            with self.assertRaises(ValueError):
                changed(cwd=root)
            git("switch", "base")
            write("src/new_shared.rs")
            git("add", ".")
            git("commit", "-m", "Base-only change")
            base = git("rev-parse", "HEAD")
            git("merge", "--no-ff", "proposal", "-m", "Synthetic merge")
            paths = changed(base, head, cwd=root)
            self.assertEqual(len(paths), 308)
            self.assertTrue({renamed, "src/vr/old.rs", "src/desktop/input.rs"}.issubset(paths))
            self.assertNotIn("src/new_shared.rs", paths)
            self.assertNotIn("all-rust", plan(paths))
            self.assertIn("gui", plan(paths))
            self.assertIn("vr::", plan(paths))
            for wrong_base, wrong_head in [(head, head), (base, base)]:
                with self.assertRaises(ValueError):
                    changed(wrong_base, wrong_head, cwd=root)


if __name__ == "__main__":
    unittest.main()
