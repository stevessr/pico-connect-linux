# Pull request checks

- **PR fast checks / Rust smoke tests** runs independently of the full suite. It
  checks PR diff whitespace and a small set of transport, audio, encoder-selection,
  HEVC parser, and refresh-rate tests. It does not replace any merge checks.
- **Desktop checks** still runs the full set of desktop/VR regressions and the
  binary build check, along with the separate SteamVR and software Vulkan job.
  CUDA PTX checks remain separate.

Both Rust jobs use the same dependency cache key: Cargo manifests and lockfile,
Rust version, compiler flags, and installed native dependency versions. The fast
job saves successful caches; the full desktop job only restores. A PR cache is
private to that PR's merge ref. The fast job also warms the base branch's cache
when dependency inputs change on `main`, or when dispatched on `main`.
Workspace binaries, Cargo-installed tools and secrets are not cached. A miss
does not skip any checks. Compare the fast job's exact-hit and elapsed fields in
the run summary before drawing performance conclusions.
