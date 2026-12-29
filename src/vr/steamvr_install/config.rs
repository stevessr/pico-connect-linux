use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Result;

use crate::vr::steamvr_bridge::pico_data_dir;

#[derive(Debug, Clone, Default)]
pub struct SteamVrStatus {
    pub vrserver_running: bool,
    pub driver_installed: bool,
    pub driver_registered: bool,
    pub vk_layer_installed: bool,
    pub driver_dir: PathBuf,
    pub vk_layer_json: PathBuf,
}

pub(super) fn home_dir() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string()))
}

pub fn openvr_paths_file() -> PathBuf {
    home_dir().join(".config/openvr/openvrpaths.vrpath")
}

pub fn installed_driver_dir() -> PathBuf {
    pico_data_dir().join("driver")
}

pub fn installed_vk_layer_so() -> PathBuf {
    pico_data_dir().join("libpico_vulkan_layer.so")
}

pub fn installed_vk_layer_json() -> PathBuf {
    home_dir().join(".local/share/vulkan/implicit_layer.d/VkLayer_pico_connect.json")
}

pub fn driver_config_path() -> PathBuf {
    pico_data_dir().join("driver-config.txt")
}

/// Persist per-eye render resolution, refresh rate, and DP-VR Direct Mode settings for
/// `driver_pico_linux.so` to read on SteamVR startup (supports up to 8192x8192 per eye).
pub fn write_driver_full_config(
    eye_width: u32,
    eye_height: u32,
    fps: u32,
    dp_mode: u32,
    dp_rotation: u32,
) -> Result<()> {
    let w = eye_width.clamp(320, 8192) & !1;
    let h = eye_height.clamp(320, 8192) & !1;
    let f = fps.clamp(30, 144);
    let dm = dp_mode.min(3);
    let dr = dp_rotation.min(3);
    let path = driver_config_path();
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!("driver-config.{}.{}.tmp", std::process::id(), seq));
    let body = format!("width={w}\nheight={h}\nfps={f}\ndp_mode={dm}\ndp_rotation={dr}\n");
    if let Err(e) = fs::write(&tmp, body) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    if let Err(e) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

/// Bare-hand input switches for `driver_pico_linux.so` (gestures adapted from PICO Enhancements).
/// The driver re-reads them within a second, so changes apply without restarting SteamVR.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct HandGestures {
    /// One Euro smoothing of the whole hand and its ray.
    pub smoothing: bool,
    /// Left palm up + index pinch held for 1 s opens the SteamVR Dashboard.
    pub dashboard: bool,
    /// Keep the ray where it was while a pinch click closes.
    pub click_stabilize: bool,
    /// A four-finger fist is the grip button.
    pub fist_grip: bool,
}

impl Default for HandGestures {
    fn default() -> Self {
        HandGestures {
            smoothing: true,
            dashboard: true,
            click_stabilize: true,
            fist_grip: true,
        }
    }
}

/// The headset model name the SteamVR driver reports (`Prop_ModelNumber_String`).
pub fn headset_model_path() -> PathBuf {
    pico_data_dir().join("headset-model.txt")
}

pub fn write_headset_model(name: &str) -> Result<()> {
    let path = headset_model_path();
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("txt.tmp");
    fs::write(&tmp, format!("{name}\n"))?;
    fs::rename(&tmp, &path)?;
    Ok(())
}

/// Whether Wi-Fi streaming foveation follows the gaze (`stream-live-gaze`, 1 or 0). The driver
/// re-reads it every second.
pub fn write_stream_live_gaze(on: bool) -> Result<()> {
    let path = pico_data_dir().join("stream-live-gaze");
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(path, if on { "1\n" } else { "0\n" })?;
    Ok(())
}

pub fn hand_gestures_path() -> PathBuf {
    pico_data_dir().join("hand-gestures.txt")
}

/// Write the hand switches for the driver (atomically, so it never reads half a file).
pub fn write_hand_gestures(g: &HandGestures) -> Result<()> {
    let path = hand_gestures_path();
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let body = format!(
        "smoothing={}\ndashboard={}\nclick_stabilize={}\nfist_grip={}\n",
        u8::from(g.smoothing),
        u8::from(g.dashboard),
        u8::from(g.click_stabilize),
        u8::from(g.fist_grip),
    );
    if fs::read_to_string(&path).is_ok_and(|old| old == body) {
        return Ok(());
    }
    let tmp = path.with_file_name(format!("hand-gestures.{}.tmp", std::process::id()));
    fs::write(&tmp, body)?;
    if let Err(e) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

pub fn write_driver_display_config(eye_width: u32, eye_height: u32, fps: u32) -> Result<()> {
    write_driver_full_config(eye_width, eye_height, fps, 0, 0)
}

/// Seed the driver's VR performance profile (`vr-perf-profile`, read by `driver_pico_linux.so` at
/// init). The balanced preset overlaps NVENC with capture (`fused` + `async`), removing the serial
/// encode stall that made 90 Hz direct NVENC fall to ~72 fps with visible judder. Only writes when
/// the file is absent, so explicit user edits and `PICO_VR_*` environment experiments always win.
pub fn vr_perf_profile_path() -> PathBuf {
    pico_data_dir().join("vr-perf-profile")
}

const MANAGED_VR_PROFILE_HEADER: &str = "# managed by pico-connect-linux\n";

fn write_vr_perf_profile_at(
    path: &std::path::Path,
    profile: crate::media::encoder::VrPerfProfile,
    force_overwrite: bool,
) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let body = format!("{MANAGED_VR_PROFILE_HEADER}profile={}\n", profile.as_str());
    if let Ok(existing) = fs::read_to_string(path) {
        if existing == body {
            return Ok(());
        }
        let managed = existing == "profile=balanced\n"
            || existing.starts_with(MANAGED_VR_PROFILE_HEADER);
        if !force_overwrite && !managed {
            return Ok(());
        }
    }
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!("vr-perf-profile.{}.{}.tmp", std::process::id(), seq));
    if let Err(e) = fs::write(&tmp, body) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

/// Write the selected SteamVR `vr-perf-profile` preset atomically.
/// When `force_overwrite` is `false`, manual user-edited custom profiles are preserved.
pub fn write_vr_perf_profile(
    profile: crate::media::encoder::VrPerfProfile,
    force_overwrite: bool,
) -> Result<()> {
    write_vr_perf_profile_at(&vr_perf_profile_path(), profile, force_overwrite)
}

pub fn ensure_vr_perf_profile() -> Result<()> {
    let path = vr_perf_profile_path();
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    if fs::exists(&path)? {
        return Ok(());
    }
    fs::write(&path, "profile=balanced\n")?;
    Ok(())
}

/// Locate pre-built C++ driver `.so` via `PICO_CONNECT_DRIVER_DIR`, Nix package `share/`/`lib/`,
/// next to current executable, or in `./steamvr-driver/build/`.
pub fn find_built_so(filename: &str) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(env_dir) = std::env::var("PICO_CONNECT_DRIVER_DIR")
        && !env_dir.is_empty()
    {
        candidates.push(PathBuf::from(env_dir).join(filename));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join(filename));
        candidates.push(dir.join("../share/pico-connect-linux").join(filename));
        candidates.push(dir.join("../lib/pico-connect-linux").join(filename));
        candidates.push(dir.join("../steamvr-driver/build").join(filename));
        candidates.push(dir.join("../../steamvr-driver/build").join(filename));
    }
    candidates.push(PathBuf::from("steamvr-driver/build").join(filename));
    candidates.push(pico_data_dir().join(filename));
    candidates.into_iter().find(|p| p.exists())
}

pub fn inspect_steamvr_status() -> SteamVrStatus {
    let vrserver_running = Command::new("pgrep")
        .args(["-x", "vrserver"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);

    let driver_dir = installed_driver_dir();
    let driver_so = driver_dir.join("bin/linux64/driver_pico_linux.so");
    let driver_installed = driver_so.exists();

    let driver_str = driver_dir.to_string_lossy().to_string();
    let driver_registered = fs::read_to_string(openvr_paths_file())
        .ok()
        .and_then(|txt| serde_json::from_str::<serde_json::Value>(&txt).ok())
        .and_then(|v| {
            v.get("external_drivers")?
                .as_array()
                .map(|arr| arr.iter().any(|x| x.as_str() == Some(driver_str.as_str())))
        })
        .unwrap_or(false);

    let vk_layer_json = installed_vk_layer_json();
    let vk_layer_installed = vk_layer_json.exists() && installed_vk_layer_so().exists();

    SteamVrStatus {
        vrserver_running,
        driver_installed,
        driver_registered,
        vk_layer_installed,
        driver_dir,
        vk_layer_json,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::encoder::VrPerfProfile;

    #[test]
    fn write_vr_perf_profile_manages_and_preserves_custom_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vr-perf-profile");

        // Fresh create uses managed header and exact profile line.
        write_vr_perf_profile_at(&path, VrPerfProfile::Balanced, false).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# managed by pico-connect-linux\nprofile=balanced\n"
        );

        // Managed file updates when force_overwrite = false.
        write_vr_perf_profile_at(&path, VrPerfProfile::Latency, false).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# managed by pico-connect-linux\nprofile=latency\n"
        );

        // Legacy seeded file also updates cleanly.
        fs::write(&path, "profile=balanced\n").unwrap();
        write_vr_perf_profile_at(&path, VrPerfProfile::Legacy, false).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# managed by pico-connect-linux\nprofile=legacy\n"
        );

        // Custom user-edited file is preserved unless force_overwrite = true.
        let custom = "profile=balanced\nfused=0\n";
        fs::write(&path, custom).unwrap();
        write_vr_perf_profile_at(&path, VrPerfProfile::Latency, false).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), custom);

        // Explicit GUI switch overwrites with managed preset.
        write_vr_perf_profile_at(&path, VrPerfProfile::Latency, true).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# managed by pico-connect-linux\nprofile=latency\n"
        );
    }
}
