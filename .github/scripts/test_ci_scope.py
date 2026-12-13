import unittest
from unittest.mock import patch

from ci_scope import FULL, FULL_RUST, HEVC_TESTS, changed, commands, plan


class ScopeTests(unittest.TestCase):
    def test_no_heavy_jobs(self):
        for path in ["README.md", "docs/ci-checks.md", "LICENSE", ".github/workflows/ada-ptx.yml"]:
            self.assertFalse(plan([path]), path)
        self.assertFalse(list(commands(set())))

    def test_leaf_edits(self):
        self.assertEqual(plan(["src/gui/pages/logs.rs"]), {"gui"})
        self.assertEqual(plan(["src/main.rs"]), {"cli"})
        self.assertEqual(plan(["src/media/audio.rs"]), {"media::audio::", "transport::speaker::"})
        self.assertEqual(plan(["src/desktop/input.rs"]), {"desktop::", "session::refresh_cap_tests::"})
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

    def test_broad_inputs_and_manual(self):
        for path in ["Cargo.lock", "Cargo.toml", "build.rs", ".cargo/config.toml", "proto/message.proto",
                     "src/session.rs", "src/runtime.rs", "src/new_shared.rs", "tests/new.rs"]:
            self.assertEqual(plan([path]), FULL_RUST, path)
        for path in [".github/scripts/ci_scope.py", ".github/actions/a/action.yml", ".github/workflows/new.yml"]:
            self.assertEqual(plan([path]), FULL)
        self.assertEqual(plan([], manual=True), FULL)
        full = list(commands(FULL))
        self.assertIn(["cargo", "+stable", "nextest", "run", "--locked"], full)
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

    def test_merge_diff_keeps_deletions_renames_and_unusual_paths(self):
        with patch("ci_scope.subprocess.check_output", return_value=b"src/vr/old.rs\0src/gui/new\nname.rs\0") as diff:
            checks = plan(changed())
            diff.assert_called_once_with(["git", "diff", "--name-only", "--no-renames", "-z", "HEAD^1", "HEAD"])
        self.assertIn("vr::", checks)
        self.assertIn("gui", checks)
        self.assertNotIn("all-rust", checks)
        self.assertIn("gui", plan(["README.md"] * 301 + ["src/gui/main.rs"]))


if __name__ == "__main__":
    unittest.main()
