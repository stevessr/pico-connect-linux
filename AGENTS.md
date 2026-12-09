# Repository instructions for coding agents

## Rust testing

- Use `cargo nextest run --locked` as the default Rust unit and integration test runner. Do not use plain `cargo test` for these tests.
- Run tests from the repository root; use `cargo nextest run --locked --lib 'module::'` for targeted library tests, and combine multiple name filters in one invocation when possible.
- Use `cargo nextest run --release --locked` for release-mode validation. Keep CI, developer documentation, and Nix development shells aligned with nextest.
- Run Rust documentation tests separately with `cargo test --locked --doc` (add `--release` for release validation), since nextest does not run doctests.
- Preserve `PICO_REQUIRE_NATIVE_DESKTOP=1` and `PICO_REQUIRE_OPT_SHADER=1` when validating the desktop CI regression suite, and retain `cargo check --locked --bins`.
- Do not replace or skip native C++ SteamVR, Vulkan shader or CUDA PTX validation with nextest. Run the relevant native checks when changing those components.
- Report test failures and unrun checks explicitly; do not weaken coverage or silently fall back to the default Cargo test runner.

Use `nix develop` to obtain cargo-nextest or install it separately using the [official instructions](https://nexte.st/docs/installation/pre-built-binaries/).
