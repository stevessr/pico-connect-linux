//! Host screen keyboard; independent of the headset IME and physical key passthrough.
use anyhow::{Result, bail, Context};
use std::process::Stdio;
use tokio::process::{Child, Command};

#[derive(Default)]
pub struct ScreenKeyboard {
    owned: Option<Child>,
}

impl ScreenKeyboard {
    pub fn close_owned(&mut self) {
        if let Some(mut child) = self.owned.take() {
            let _ = child.start_kill();
        }
    }

    pub async fn toggle(&mut self) -> Result<String> {
        let name = super::backend::session_name();
        if !name.contains("Wayland") { bail!("No supported Wayland screen keyboard"); }
        if name.contains("KWin") {
            let base = ["--user", "--timeout=1s"];
            let service = ["org.kde.KWin", "/VirtualKeyboard", "org.kde.kwin.VirtualKeyboard"];
            let query = Command::new("busctl").args(base).arg("get-property").args(service).arg("visible").output().await.context("query KWin virtual keyboard")?;
            if !query.status.success() { bail!("KWin virtual keyboard interface unavailable"); }
            let result = if String::from_utf8_lossy(&query.stdout).trim() == "b true" {
                Command::new("busctl").args(base).arg("set-property").args(service).args(["active", "b", "false"]).output().await?
            } else {
                Command::new("busctl").args(base).arg("call").args(service).arg("forceActivate").output().await?
            };
            if !result.status.success() { bail!("KWin virtual keyboard request failed"); }
            return Ok("KWin screen keyboard toggle requested".into());
        }
        if !(name.contains("niri") || name.contains("Sway") || name.contains("Hyprland")) {
            bail!("No screen keyboard adapter for this Wayland compositor");
        }
        if let Some(mut child) = self.owned.take() {
            if child.try_wait()?.is_none() {
                child.kill().await?;
                return Ok("Closed session-owned screen keyboard".into());
            }
        }
        for executable in ["wvkbd-mobintl", "wvkbd-deskintl", "wvkbd"] {
            match Command::new(executable).kill_on_drop(true).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
                Ok(child) => { self.owned = Some(child); return Ok(format!("Started {executable} screen keyboard")); }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            }
        }
        bail!("Install wvkbd to use the host screen keyboard")
    }
}
