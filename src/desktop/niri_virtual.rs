//! Compatibility with niri-wm/niri#3800 (not part of stock niri).
use std::{
    fs::{self, OpenOptions},
    io::ErrorKind,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Output},
};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

use super::niri::Layout;
use crate::proto::ps_rpc::pico_connect::DisplayInfo;

const CREATE: &str = "create-virtual-output";
const REMOVE: &str = "remove-virtual-output";
const PREFIX: &str = "PICO-Virtual-";

pub(super) fn is_pico_name(name: &str) -> bool {
    name.strip_prefix(PREFIX).is_some_and(|id| {
        id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    })
}

fn check_help(subcommand: &str, output: Output) -> Result<bool> {
    if output.status.success() {
        return Ok(true);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.contains(&format!("unrecognized subcommand '{subcommand}'")) {
        return Ok(false);
    }
    bail!("niri {subcommand} capability check failed: {}", stderr.trim());
}

pub(super) fn supported() -> Result<bool> {
    let help = |subcommand| {
        let output = Command::new("niri")
            .args(["msg", subcommand, "--help"])
            .env("LC_ALL", "C")
            .output()
            .with_context(|| format!("running niri msg {subcommand} --help"))?;
        check_help(subcommand, output)
    };
    let create = help(CREATE)?;
    let remove = help(REMOVE)?;
    ensure!(create == remove, "niri virtual-output commands are incomplete");
    ensure!(create || !std::env::var("PICO_NIRI_REQUIRE_NATIVE").is_ok_and(|value| value == "1"),
        "PICO_NIRI_REQUIRE_NATIVE=1 but niri lacks the virtual-output commands from PR #3800");
    Ok(create)
}

fn command(subcommand: &str, args: &[&str]) -> Result<Vec<u8>> {
    let result = Command::new("niri")
        .args(["msg", "--json", subcommand])
        .args(args)
        .output()
        .with_context(|| format!("running niri msg {subcommand}"))?;
    ensure!(
        result.status.success(),
        "niri {subcommand} failed (no VKMS fallback): {}",
        String::from_utf8_lossy(&result.stderr).trim()
    );
    Ok(result.stdout)
}

#[derive(Deserialize)]
struct Created {
    name: String,
}

fn create_args<'a>(name: &'a str, dims: &'a [String; 3]) -> [&'a str; 8] {
    [
        "--name", name, "--width", &dims[0], "--height", &dims[1],
        "--refresh-rate", &dims[2],
    ]
}

pub(super) fn create(width: u32, height: u32, fps: u32) -> Result<DisplayInfo> {
    // Random exact names separate concurrent instances and never adopt existing outputs.
    let name = format!("{PREFIX}{}", uuid::Uuid::new_v4().simple());
    let dims = [width.to_string(), height.to_string(), fps.to_string()];
    let response = command(CREATE, &create_args(&name, &dims))?;
    let created: Created = serde_json::from_slice(&response).context("decoding niri create response")?;
    ensure!(created.name == name, "niri returned an unexpected output name");
    let result = (|| {
        let info = Layout::query()?
            .displays()
            .into_iter()
            .find(|d| d.display_name == name)
            .context("created niri virtual output is not active")?;
        ensure!(
            info.current_resolution.as_ref().is_some_and(|r|
                (r.width, r.height) == (width as f32, height as f32))
                && info.refresh_rate_khz == fps as i32 * 1000,
            "niri did not apply the requested {width}x{height}@{fps} mode"
        );
        Ok(info)
    })();
    if result.is_err() && let Err(error) = remove(&name) {
        tracing::warn!(%name, %error, "cleanup after niri virtual-output setup failed");
    }
    result
}

pub(super) fn remove(name: &str) -> Result<()> {
    ensure!(is_pico_name(name), "not a PICO-owned virtual output name");
    command(REMOVE, &[name])?;
    Ok(())
}

pub(super) fn set_mode(name: &str, width: u32, height: u32, fps: u32) -> Result<()> {
    let mode = format!("{width}x{height}@{fps}.000");
    command("output", &[name, "custom-mode", &mode])?;
    Ok(())
}

// CLI commands run in separate processes. Scope empty ownership markers to the live
// compositor socket and record only the exact names this CLI successfully created.
// Session-managed outputs use in-memory ownership and are not controlled by this CLI.
pub(super) struct Standalone {
    dir: PathBuf,
}

impl Standalone {
    pub(super) fn current() -> Result<Self> {
        let base = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
        let socket = std::env::var_os("NIRI_SOCKET").context("NIRI_SOCKET is not set")?;
        let socket = fs::metadata(socket).context("reading the niri session socket")?;
        ensure!(socket.file_type().is_socket(), "NIRI_SOCKET is not a socket");
        let dir = Path::new(&base).join(format!(
            "pico-niri-virtual-{}-{}-{}-{}", socket.dev(), socket.ino(), socket.ctime(), socket.ctime_nsec(),
        ));
        Ok(Self { dir })
    }

    fn names(&self) -> Result<Vec<String>> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_file() { continue }
            if let Ok(name) = entry.file_name().into_string() && is_pico_name(&name) {
                names.push(name);
            }
        }
        names.sort_unstable();
        Ok(names)
    }

    pub(super) fn remember(&self, name: &str) -> Result<()> {
        ensure!(is_pico_name(name), "invalid PICO virtual output name");
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&self.dir)?;
        OpenOptions::new().write(true).create_new(true).mode(0o600)
            .open(self.dir.join(name))?;
        Ok(())
    }

    pub(super) fn summaries(&self) -> Result<Vec<super::niri::OutputSummary>> {
        let layout = Layout::query()?;
        Ok(self.names()?.into_iter().filter_map(|name| {
            let geometry = layout.output_summary(&name)?;
            Some((name, geometry))
        }).collect())
    }

    pub(super) fn targets(&self, target: Option<&str>) -> Result<Vec<super::niri::OutputSummary>> {
        let live = self.summaries()?;
        if let Some(target) = target.filter(|name| !name.is_empty()) {
            let owned = live.into_iter().find(|(name, _)| name == target)
                .context("not a live virtual output created by PICO's standalone CLI")?;
            return Ok(vec![owned]);
        }
        Ok(live)
    }

    pub(super) fn forget(&self, name: &str) -> Result<()> {
        ensure!(is_pico_name(name), "invalid PICO virtual output name");
        match fs::remove_file(self.dir.join(name)) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    fn help_output(code: i32, stderr: &str) -> Output {
        Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    #[test]
    fn stock_niri_is_the_only_help_failure_that_enables_legacy_fallback() {
        assert!(check_help(CREATE, help_output(0, "")).unwrap());
        assert!(!check_help(CREATE, help_output(
            2, "error: unrecognized subcommand 'create-virtual-output'"
        )).unwrap());
        assert!(check_help(CREATE, help_output(1, "permission denied")).is_err());
        assert!(check_help(CREATE, help_output(
            2, "error: unrecognized subcommand 'msg'"
        )).is_err());
    }

    #[test]
    fn uses_upstream_create_flags_and_exact_names() {
        let name = "PICO-Virtual-012345678901234567890123456789ab";
        let dims = ["1200".into(), "1920".into(), "90".into()];
        assert_eq!(create_args(name, &dims), [
            "--name", name, "--width", "1200", "--height", "1920", "--refresh-rate", "90"
        ]);
        assert!(is_pico_name(name));
        for bad in ["../Virtual-1", "Virtual-1", "HEADLESS-1", "PICO-Virtual-unrelated"] {
            assert!(!is_pico_name(bad));
        }
    }

    #[test]
    fn standalone_ownership_tracks_only_recorded_names() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = Standalone { dir: tmp.path().join("registry") };
        assert!(registry.names().unwrap().is_empty());
        let name = "PICO-Virtual-012345678901234567890123456789ab";
        registry.remember(name).unwrap();
        assert!(registry.remember(name).is_err());
        assert!(registry.remember("../external").is_err());
        fs::write(registry.dir.join("HEADLESS-1"), "").unwrap();
        fs::create_dir(registry.dir.join("PICO-Virtual-eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee")).unwrap();
        assert_eq!(registry.names().unwrap(), [name]);
        registry.forget(name).unwrap();
        assert!(registry.names().unwrap().is_empty());
        assert!(registry.dir.join("HEADLESS-1").exists());
    }
}
