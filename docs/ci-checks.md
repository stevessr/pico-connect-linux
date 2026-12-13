# Pull request checks

Every pull request gets a lightweight **Diff and syntax** job and a **Desktop checks / scope**
summary. Scope verifies the two test-merge parents supplied by the PR event and compares the
merge tree with its base parent using a NUL-delimited Git diff. Both sides of a rename count,
including deleted files; unrelated base-only commits are ignored. The main check planner does
not depend on GitHub's 300-file workflow path filter. Multiple edits take the union of the
following checks:

| Change | Selected checks |
| --- | --- |
| Documentation only | Whitespace, syntax and scope; no Rust, driver or Vulkan builds |
| GUI / CLI | The corresponding binary's tests and check. Encoder-picker changes also exercise X11 where available. |
| Desktop | Desktop and session refresh tests. Input mapping also exercises its GUI editor. Capture and benchmark changes exercise encoder probing and isolated X11 capture. Capture and transport restart paths run the actual H.264-over-TCP reconfiguration regression. |
| VR / transport | VR and session/runtime, or transport and session/protocol. SHM and encoder changes include the software HEVC regressions. |
| Audio / speaker | Media audio and speaker tests |
| Native encoder discovery | Media, desktop, GUI, session and the oneVPL stub |
| SteamVR driver | Native driver and OpenVR checks; shader and NV12 benchmark inputs also exercise software Vulkan. Shared headers additionally select their Rust consumers. |
| Cargo, build.rs, proto, shared session/runtime, unknown source | All Rust targets and binary checks, including the explicitly supported software HEVC tests and oneVPL |
| Scope, shared CI actions, desktop workflow | Full Rust and native checks |

Manual **Desktop checks** always selects the full suite. **Ada PTX assembly** keeps its own
input filters and manual trigger. Release packaging remains separate. Interactive hardware tests
stay opt-in; the X11 benchmark uses isolated Xvfb regions, not the host's physical displays.

The single PR Rust job restores and saves dependency artifacts keyed by Cargo inputs, compiler
flags, Rust version and native package versions. **PR fast checks / Warm Rust cache** seeds
the same key on dependency changes on main or manual dispatch; it does not compile a second
time on PRs. Workspace binaries, Cargo-installed tools and secrets are excluded. A cache miss
does not change which tests run.

Run `python3 -B .github/scripts/test_ci_scope.py` locally to check the path-to-command mapping.
The Actions summary lists selected targets and exact Cargo commands, plus cache hit and duration.
The stable **Affected checks** job succeeds only if every selected job passed and each unselected
job was skipped. Empty nextest selections fail rather than silently passing.
