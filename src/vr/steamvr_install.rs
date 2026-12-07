//! SteamVR OpenVR Driver & Vulkan Capture Layer installer/manager for Linux (NixOS-friendly).
//!
//! Manages:
//! - `~/.local/share/pico-connect-linux/driver/` (`driver.vrdrivermanifest`, `driver_pico_linux.so`,
//!   `resources/input/pico_controller_profile.json`, `resources/settings/default.vrsettings`)
//! - `~/.config/openvr/openvrpaths.vrpath` (`external_drivers` registration with automatic backup)
//! - `~/.local/share/vulkan/implicit_layer.d/VkLayer_pico_connect.json` (ALVR-style Vulkan capture layer)

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use tracing::{info, warn};

use super::steamvr_bridge::pico_data_dir;

#[derive(Debug, Clone, Default)]
pub struct SteamVrStatus {
    pub vrserver_running: bool,
    pub driver_installed: bool,
    pub driver_registered: bool,
    pub vk_layer_installed: bool,
    pub driver_dir: PathBuf,
    pub vk_layer_json: PathBuf,
}

fn home_dir() -> PathBuf {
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

/// Copy a `.so` file (which may come from a read-only `/nix/store` path) into a writable destination.
fn copy_writable_so(src: &Path, dst: &Path) -> Result<()> {
    let _ = fs::remove_file(dst);
    fs::copy(src, dst).with_context(|| format!("copying {}", src.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dst, fs::Permissions::from_mode(0o755));
    }
    Ok(())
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

/// Install `driver_pico_linux.so`, input profiles, optional legacy Vulkan capture layer,
/// and register in `openvrpaths.vrpath`.
///
/// By default (`install_vk_layer = false`), uses SteamVR's modern Linux Direct Mode API
/// (`IVRDriverDirectModeComponent_009` + `IVRIPCResourceManagerClient_003`) built directly into
/// `driver_pico_linux.so` without requiring any Vulkan implicit layer.
pub fn install_and_register_steamvr(install_vk_layer: bool) -> Result<String> {
    let driver_dir = installed_driver_dir();
    let bin_dir = driver_dir.join("bin/linux64");
    let input_dir = driver_dir.join("resources/input");
    let settings_dir = driver_dir.join("resources/settings");

    fs::create_dir_all(&bin_dir)?;
    fs::create_dir_all(&input_dir)?;
    fs::create_dir_all(&settings_dir)?;

    let src_driver = find_built_so("driver_pico_linux.so").ok_or_else(|| {
        anyhow::anyhow!("driver_pico_linux.so not found; run `./steamvr-driver/build.sh` first")
    })?;
    copy_writable_so(&src_driver, &bin_dir.join("driver_pico_linux.so"))?;

    // Write driver.vrdrivermanifest
    fs::write(
        driver_dir.join("driver.vrdrivermanifest"),
        r#"{
  "alwaysActivate": true,
  "name": "pico_linux",
  "directory": "",
  "resourceOnly": false,
  "hmd_presence": []
}
"#,
    )?;

    // Write default.vrsettings
    fs::write(
        settings_dir.join("default.vrsettings"),
        r#"{
  "driver_pico_linux": {
    "enable": true,
    "loadPriority": 100
  }
}
"#,
    )?;

    // Write PICO Space Pro OpenVR input profiles (controllers + native hand tracking)
    ensure_driver_input_profiles()?;

    // Register in ~/.config/openvr/openvrpaths.vrpath (preserving existing entries!)
    register_driver_in_openvrpaths(&driver_dir)?;

    // Optionally install legacy ALVR-style Vulkan implicit capture layer
    let mut layer_note = String::from(" (native Direct Mode API built-in)");
    if install_vk_layer {
        if let Some(src_layer) = find_built_so("libpico_vulkan_layer.so") {
            let dst_so = installed_vk_layer_so();
            copy_writable_so(&src_layer, &dst_so)?;
            let json_path = installed_vk_layer_json();
            if let Some(p) = json_path.parent() {
                fs::create_dir_all(p)?;
            }
            let layer_json = serde_json::json!({
                "file_format_version": "1.0.0",
                "layer": {
                    "name": "VK_LAYER_PICO_CONNECT_capture",
                    "type": "GLOBAL",
                    "library_path": dst_so.to_string_lossy(),
                    "api_version": "1.3.261",
                    "implementation_version": "1",
                    "description": "PICO Connect Linux SteamVR vrcompositor fallback capture layer",
                    "disable_environment": {
                        "DISABLE_PICO_VK_CAPTURE": "1"
                    }
                }
            });
            fs::write(&json_path, serde_json::to_string_pretty(&layer_json)?)?;
            layer_note = " + optional fallback Vulkan capture layer installed".to_string();
        }
    } else {
        // Ensure stale legacy implicit layer manifest does not interfere with Direct Mode
        let _ = fs::remove_file(installed_vk_layer_json());
    }

    info!(dir = %driver_dir.display(), "installed & registered PICO Linux SteamVR driver");
    Ok(format!(
        "SteamVR driver installed and registered{layer_note}"
    ))
}

/// Unregister driver from `openvrpaths.vrpath` and remove Vulkan capture layer manifest.
pub fn unregister_steamvr() -> Result<String> {
    let driver_dir = installed_driver_dir();
    let driver_str = driver_dir.to_string_lossy().to_string();
    let vrpath = openvr_paths_file();
    if vrpath.exists() {
        let txt = fs::read_to_string(&vrpath)?;
        let mut v: serde_json::Value = serde_json::from_str(&txt)?;
        if let Some(arr) = v.get_mut("external_drivers").and_then(|x| x.as_array_mut()) {
            arr.retain(|item| item.as_str() != Some(driver_str.as_str()));
        }
        fs::write(&vrpath, serde_json::to_string_pretty(&v)?)?;
    }
    let _ = fs::remove_file(installed_vk_layer_json());
    Ok("Unregistered SteamVR driver and Vulkan capture layer".to_string())
}

fn register_driver_in_openvrpaths(driver_dir: &Path) -> Result<()> {
    let vrpath = openvr_paths_file();
    if let Some(parent) = vrpath.parent() {
        fs::create_dir_all(parent)?;
    }

    let mut root = if vrpath.exists() {
        let raw = fs::read_to_string(&vrpath)?;
        let backup = vrpath.with_extension("vrpath.pico-backup");
        if !backup.exists() {
            let _ = fs::write(&backup, &raw);
        }
        serde_json::from_str::<serde_json::Value>(&raw)?
    } else {
        serde_json::json!({
            "config": [home_dir().join(".local/share/Steam/config").to_string_lossy()],
            "external_drivers": [],
            "jsonid": "vrpathreg",
            "log": [home_dir().join(".local/share/Steam/logs").to_string_lossy()],
            "runtime": [home_dir().join(".local/share/Steam/steamapps/common/SteamVR").to_string_lossy()],
            "version": 1
        })
    };

    let driver_str = driver_dir.to_string_lossy().to_string();
    let arr = root
        .as_object_mut()
        .context("openvrpaths root not object")?
        .entry("external_drivers")
        .or_insert_with(|| serde_json::json!([]));
    if let Some(list) = arr.as_array_mut()
        && !list.iter().any(|x| x.as_str() == Some(driver_str.as_str()))
    {
        list.push(serde_json::Value::String(driver_str));
    }

    fs::write(&vrpath, serde_json::to_string_pretty(&root)?)?;
    Ok(())
}

/// What `refresh_installed_driver` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriverRefresh {
    /// `PICO_NO_DRIVER_AUTO_UPDATE=1`.
    Disabled,
    /// The driver was never installed (installing stays an explicit step).
    NotInstalled,
    /// No built driver to install from.
    NoBuild,
    UpToDate,
    /// The installed driver was replaced; a running SteamVR keeps the old one until restarted.
    Updated {
        steamvr_running: bool,
    },
}

/// Keep an installed `driver_pico_linux.so` (and its input profiles) in sync with the one
/// shipped with this build. The driver and the server exchange a versioned binary packet, so
/// a stale driver silently drops every tracking packet: the headset then only shows the first
/// frame. Set `PICO_NO_DRIVER_AUTO_UPDATE=1` to leave the installed driver alone.
pub fn refresh_installed_driver() -> Result<DriverRefresh> {
    if std::env::var("PICO_NO_DRIVER_AUTO_UPDATE").is_ok_and(|v| !v.is_empty() && v != "0") {
        return Ok(DriverRefresh::Disabled);
    }
    let driver_dir = installed_driver_dir();
    let installed = driver_dir.join("bin/linux64/driver_pico_linux.so");
    if !driver_dir.join("driver.vrdrivermanifest").exists() || !installed.exists() {
        return Ok(DriverRefresh::NotInstalled);
    }
    let Some(built) = find_built_so("driver_pico_linux.so") else {
        return Ok(DriverRefresh::NoBuild);
    };
    if fs::canonicalize(&built).ok() == fs::canonicalize(&installed).ok() {
        return Ok(DriverRefresh::UpToDate);
    }
    ensure_driver_input_profiles()?;
    let same = match (fs::read(&built), fs::read(&installed)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if same {
        return Ok(DriverRefresh::UpToDate);
    }
    copy_writable_so(&built, &installed)?;
    let steamvr_running = inspect_steamvr_status().vrserver_running;
    Ok(DriverRefresh::Updated { steamvr_running })
}

/// `refresh_installed_driver`, logged loudly when the driver changed. Returns the message
/// worth showing to the user, if any.
pub fn refresh_installed_driver_logged() -> Option<String> {
    let banner = "============================================================";
    match refresh_installed_driver() {
        Ok(DriverRefresh::Updated { steamvr_running }) => {
            let msg = if steamvr_running {
                "SteamVR driver updated to this build. SteamVR is running the old one: RESTART STEAMVR, \
                 or VR streaming shows only a frozen first frame"
            } else {
                "SteamVR driver updated to this build"
            };
            warn!("{banner}");
            warn!("{msg}");
            warn!("(set PICO_NO_DRIVER_AUTO_UPDATE=1 to keep the installed driver)");
            warn!("{banner}");
            Some(msg.to_string())
        }
        Ok(DriverRefresh::Disabled) => {
            info!("SteamVR driver auto-update disabled (PICO_NO_DRIVER_AUTO_UPDATE)");
            None
        }
        Ok(_) => None,
        Err(e) => {
            warn!("{banner}");
            warn!("could not update the installed SteamVR driver: {e:#}");
            warn!("{banner}");
            Some(format!(
                "could not update the installed SteamVR driver: {e:#}"
            ))
        }
    }
}

pub fn launch_steamvr() -> Result<()> {
    let _ = refresh_installed_driver_logged();
    let _ = ensure_driver_input_profiles();
    Command::new("xdg-open")
        .arg("steam://rungameid/250820")
        .spawn()
        .context("launching SteamVR via steam://rungameid/250820")?;
    Ok(())
}

/// Write/refresh OpenVR input profiles & SteamVR Dashboard bindings for both physical PICO
/// controllers and native PICO optical hand tracking (`pico_hand`).
pub fn ensure_driver_input_profiles() -> Result<()> {
    let input_dir = installed_driver_dir().join("resources/input");
    fs::create_dir_all(&input_dir)?;
    fs::write(
        input_dir.join("pico_controller_profile.json"),
        PICO_CONTROLLER_PROFILE_JSON,
    )?;
    fs::write(
        input_dir.join("pico_controller_remapping.json"),
        PICO_CONTROLLER_REMAPPING_JSON,
    )?;
    fs::write(
        input_dir.join("vrcompositor_bindings_pico_controller.json"),
        PICO_CONTROLLER_VRCOMPOSITOR_BINDINGS_JSON,
    )?;
    fs::write(
        input_dir.join("legacy_bindings_pico_controller.json"),
        PICO_CONTROLLER_LEGACY_BINDINGS_JSON,
    )?;
    fs::write(
        input_dir.join("pico_hand_profile.json"),
        PICO_HAND_PROFILE_JSON,
    )?;
    fs::write(
        input_dir.join("vrcompositor_bindings_pico_hand.json"),
        PICO_HAND_VRCOMPOSITOR_BINDINGS_JSON,
    )?;
    fs::write(
        input_dir.join("pico_hand_remapping.json"),
        PICO_HAND_REMAPPING_JSON,
    )?;
    if let Err(e) = ensure_controller_render_models() {
        warn!("controller render models not set up (using the Steam Link ones): {e:#}");
    }
    Ok(())
}

/// The official PICO driver's `tip` (aim) component for its PICO 4S / 4 Ultra controller
/// models (`pico_4s_{left,right}controller.json`): origin and `rotate_xyz` in degrees. The Steam
/// Link models share the official geometry but aim ~12 degrees off in yaw.
const OFFICIAL_CONTROLLER_TIP: [(&str, [f64; 3], [f64; 3]); 2] = [
    ("left", [0.0, -0.022, 0.02], [-30.082, 3.8, 0.0]),
    ("right", [0.0, -0.025, 0.02], [-29.282, -4.0, 0.0]),
];

/// SteamVR's install directory (from `openvrpaths.vrpath`, else Steam's default library).
fn steamvr_runtime_dir() -> PathBuf {
    fs::read_to_string(openvr_paths_file())
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| {
            v.get("runtime")?
                .as_array()?
                .iter()
                .filter_map(|p| p.as_str().map(PathBuf::from))
                .find(|p| p.exists())
        })
        .unwrap_or_else(|| home_dir().join(".local/share/Steam/steamapps/common/SteamVR"))
}

/// `pico_linux_controller_{left,right}`: the Steam Link PICO 4 Ultra controller model (meshes
/// and textures symlinked from the local SteamVR install, nothing copied or shipped) with the
/// official driver's `tip` pose, so laser pointers and aim follow the official orientation.
pub fn ensure_controller_render_models() -> Result<()> {
    let src_root = steamvr_runtime_dir().join("drivers/vrlink/resources/rendermodels");
    let dst_root = installed_driver_dir().join("resources/rendermodels");
    for (side, origin, rotate) in OFFICIAL_CONTROLLER_TIP {
        let src = src_root.join(format!("pico_4_ultra_controller_{side}"));
        let src_json = src.join(format!("pico_4_ultra_controller_{side}.json"));
        let name = format!("pico_linux_controller_{side}");
        let dst = dst_root.join(&name);
        let raw = fs::read_to_string(&src_json)
            .with_context(|| format!("reading {}", src_json.display()))?;
        let mut model: serde_json::Value = serde_json::from_str(&raw)
            .with_context(|| format!("parsing {}", src_json.display()))?;
        let tip = model
            .pointer_mut("/components/tip")
            .and_then(|t| t.as_object_mut())
            .context("no tip component")?;
        tip.insert(
            "component_local".into(),
            serde_json::json!({ "origin": origin, "rotate_xyz": rotate }),
        );
        let _ = fs::remove_dir_all(&dst);
        fs::create_dir_all(&dst)?;
        for entry in fs::read_dir(&src)? {
            let path = entry?.path();
            if path == src_json {
                continue;
            }
            if let Some(file) = path.file_name() {
                std::os::unix::fs::symlink(&path, dst.join(file))?;
            }
        }
        fs::write(
            dst.join(format!("{name}.json")),
            serde_json::to_string_pretty(&model)?,
        )?;
    }
    Ok(())
}

const PICO_CONTROLLER_PROFILE_JSON: &str = r#"{
  "jsonid": "input_profile",
  "controller_type": "pico_controller",
  "device_class": "TrackedDeviceClass_Controller",
  "resource_root": "pico_linux",
  "driver_name": "pico_linux",
  "legacy_binding": "{pico_linux}/input/legacy_bindings_pico_controller.json",
  "remapping": "{pico_linux}/input/pico_controller_remapping.json",
  "input_bindingui_mode": "controller_handed",
  "should_show_binding_errors": true,
  "input_bindingui_left": {
    "image": "{vrlink}/icons/pico4ultracontroller_left.svg"
  },
  "input_bindingui_right": {
    "image": "{vrlink}/icons/pico4ultracontroller_right.svg"
  },
  "input_source": {
    "/input/a": { "type": "button", "side": "right", "click": true, "touch": true, "order": 1 },
    "/input/b": { "type": "button", "side": "right", "click": true, "touch": true, "order": 2 },
    "/input/x": { "type": "button", "side": "left", "click": true, "touch": true, "order": 3 },
    "/input/y": { "type": "button", "side": "left", "click": true, "touch": true, "order": 4 },
    "/input/system": { "type": "button", "click": true, "touch": true, "order": 5 },
    "/input/trigger": { "type": "trigger", "value": true, "click": true, "touch": true, "order": 6 },
    "/input/grip": { "type": "trigger", "value": true, "click": true, "touch": true, "order": 7 },
    "/input/joystick": { "type": "joystick", "click": true, "touch": true, "order": 8 },
    "/input/thumbrest": { "type": "button", "touch": true, "order": 9 },
    "/input/skeleton/left": { "type": "skeleton", "skeleton": "/skeleton/hand/left", "side": "left", "order": 10 },
    "/input/skeleton/right": { "type": "skeleton", "skeleton": "/skeleton/hand/right", "side": "right", "order": 11 },
    "/pose/raw": { "type": "pose" },
    "/pose/base": { "type": "pose" },
    "/pose/handgrip": { "type": "pose" },
    "/pose/tip": { "type": "pose" },
    "/pose/openxr_aim": { "type": "pose" },
    "/output/haptic": { "type": "vibration" }
  },
  "default_bindings": [
    {
      "app_key": "openvr.component.vrcompositor",
      "binding_url": "vrcompositor_bindings_pico_controller.json"
    }
  ]
}
"#;

const PICO_CONTROLLER_REMAPPING_JSON: &str = r#"{
  "to_controller_type": "pico_controller",
  "layouts": [
    {
      "priority": 100,
      "from_controller_type": "khr_generic_controller",
      "simulate_controller_type": false,
      "simulate_render_model": false,
      "simulate_HMD": false,
      "autoremappings": [
        { "from": "/user/hand/right/input/grip", "to": "/user/hand/right/input/grip" },
        { "from": "/user/hand/right/input/trigger", "to": "/user/hand/right/input/trigger" },
        { "from": "/user/hand/right/input/thumbstick", "to": "/user/hand/right/input/joystick" },
        { "from": "/user/hand/left/input/primary", "to": "/user/hand/left/input/x", "mirror": false },
        { "from": "/user/hand/left/input/secondary", "to": "/user/hand/left/input/y", "mirror": false },
        { "from": "/user/hand/right/input/primary", "to": "/user/hand/right/input/a", "mirror": false },
        { "from": "/user/hand/right/input/secondary", "to": "/user/hand/right/input/b", "mirror": false }
      ]
    },
    {
      "priority": 95,
      "from_controller_type": "oculus_touch",
      "simulate_controller_type": true,
      "simulate_render_model": true,
      "simulate_HMD": true,
      "autoremappings": [
        { "from": "/user/hand/right/input/grip", "to": "/user/hand/right/input/grip" },
        { "from": "/user/hand/right/input/trigger", "to": "/user/hand/right/input/trigger" },
        { "from": "/user/hand/right/input/joystick", "to": "/user/hand/right/input/joystick" },
        { "from": "/user/hand/right/input/thumbrest", "to": "/user/hand/right/input/thumbrest" },
        { "from": "/user/hand/left/input/x", "to": "/user/hand/left/input/x", "mirror": false },
        { "from": "/user/hand/left/input/y", "to": "/user/hand/left/input/y", "mirror": false },
        { "from": "/user/hand/right/input/a", "to": "/user/hand/right/input/a", "mirror": false },
        { "from": "/user/hand/right/input/b", "to": "/user/hand/right/input/b", "mirror": false }
      ]
    },
    {
      "priority": 90,
      "from_controller_type": "knuckles",
      "simulate_controller_type": true,
      "simulate_render_model": true,
      "simulate_HMD": true,
      "autoremappings": [
        {
          "from": "/user/hand/right/input/grip",
          "to": "/user/hand/right/input/grip",
          "parameters": {
            "click_activate_threshold": "0.7",
            "click_deactivate_threshold": "0.65",
            "touch_activate_threshold": "0.05",
            "touch_deactivate_threshold": "0.02"
          }
        },
        { "from": "/user/hand/right/input/thumbstick", "to": "/user/hand/right/input/joystick" },
        { "from": "/user/hand/right/input/pinch", "to": "/user/hand/right/input/trigger" },
        { "from": "/user/hand/left/input/a", "to": "/user/hand/left/input/x", "mirror": false },
        { "from": "/user/hand/left/input/b", "to": "/user/hand/left/input/y", "mirror": false }
      ]
    },
    {
      "priority": 70,
      "from_controller_type": "hand_interaction_ext",
      "simulate_controller_type": false,
      "simulate_render_model": false,
      "simulate_HMD": false,
      "autoremappings": [
        { "from": "/user/hand/right/input/grasp_ext", "to": "/user/hand/right/input/grip" },
        { "from": "/user/hand/right/input/pinch_ext", "to": "/user/hand/right/input/trigger" },
        { "from": "/user/hand/right/input/aim_activate_ext", "to": "/user/hand/right/input/trigger" }
      ]
    },
    {
      "priority": 20,
      "from_controller_type": "vive_controller",
      "simulate_controller_type": true,
      "simulate_render_model": true,
      "simulate_HMD": true,
      "autoremappings": [
        {
          "from": "/user/hand/right/input/grip",
          "to": "/user/hand/right/input/grip",
          "parameters": {
            "click_activate_threshold": "0.7",
            "click_deactivate_threshold": "0.65",
            "touch_activate_threshold": "0.05",
            "touch_deactivate_threshold": "0.02"
          }
        },
        { "from": "/user/hand/right/input/trackpad", "to": "/user/hand/right/input/joystick" },
        { "from": "/user/hand/right/input/application_menu", "to": "/user/hand/right/input/a", "mirror": false },
        { "from": "/user/hand/left/input/application_menu", "to": "/user/hand/left/input/x", "mirror": false }
      ]
    },
    {
      "priority": 10,
      "from_controller_type": "khr_simple_controller",
      "simulate_controller_type": false,
      "simulate_render_model": false,
      "simulate_HMD": false,
      "autoremappings": [
        { "from": "/user/hand/right/input/select", "to": "/user/hand/right/input/trigger" },
        { "from": "/user/hand/right/input/menu", "to": "/user/hand/right/input/a", "mirror": false },
        { "from": "/user/hand/left/input/menu", "to": "/user/hand/left/input/x", "mirror": false }
      ]
    }
  ]
}
"#;

const PICO_CONTROLLER_VRCOMPOSITOR_BINDINGS_JSON: &str = r#"{
  "action_manifest_version": 0,
  "alias_info": {},
  "app_key": "openvr.component.vrcompositor",
  "bindings": {
    "/actions/dualanalog": {
      "sources": [
        { "inputs": { "click": { "output": "/actions/dualanalog/in/leftclick" } }, "mode": "button", "path": "/user/hand/left/input/trigger" },
        { "inputs": { "click": { "output": "/actions/dualanalog/in/leftclick" }, "position": { "output": "/actions/dualanalog/in/leftvalue" }, "touch": { "output": "/actions/dualanalog/in/lefttouch" } }, "mode": "joystick", "path": "/user/hand/left/input/joystick" },
        { "inputs": { "click": { "output": "/actions/dualanalog/in/modeswitch1" } }, "mode": "button", "path": "/user/hand/left/input/grip" },
        { "inputs": { "click": { "output": "/actions/dualanalog/in/rightclick" }, "position": { "output": "/actions/dualanalog/in/rightvalue" }, "touch": { "output": "/actions/dualanalog/in/righttouch" } }, "mode": "joystick", "path": "/user/hand/right/input/joystick" },
        { "inputs": { "click": { "output": "/actions/dualanalog/in/modeswitch2" } }, "mode": "button", "path": "/user/hand/right/input/grip" },
        { "inputs": { "click": { "output": "/actions/dualanalog/in/rightclick" } }, "mode": "button", "path": "/user/hand/right/input/trigger" }
      ]
    },
    "/actions/lasermouse": {
      "haptics": [
        { "output": "/actions/lasermouse/out/haptic", "path": "/user/hand/left/output/haptic" },
        { "output": "/actions/lasermouse/out/haptic", "path": "/user/hand/right/output/haptic" }
      ],
      "poses": [
        { "output": "/actions/lasermouse/in/Pointer", "path": "/user/hand/left/pose/tip" },
        { "output": "/actions/lasermouse/in/Pointer", "path": "/user/hand/right/pose/tip" }
      ],
      "sources": [
        { "inputs": { "click": { "output": "/actions/lasermouse/in/leftclick" } }, "mode": "button", "parameters": { "click_activate_threshold": "0.65", "click_deactivate_threshold": "0.6" }, "path": "/user/hand/left/input/trigger" },
        { "inputs": { "click": { "output": "/actions/lasermouse/in/LockMousePosition" } }, "mode": "button", "parameters": { "click_activate_threshold": "0.1", "click_deactivate_threshold": "0.05", "haptic_amplitude": "0" }, "path": "/user/hand/left/input/trigger" },
        { "inputs": { "click": { "output": "/actions/lasermouse/in/leftclick" } }, "mode": "button", "parameters": { "click_activate_threshold": "0.65", "click_deactivate_threshold": "0.6" }, "path": "/user/hand/right/input/trigger" },
        { "inputs": { "click": { "output": "/actions/lasermouse/in/LockMousePosition" } }, "mode": "button", "parameters": { "click_activate_threshold": "0.1", "click_deactivate_threshold": "0.05", "haptic_amplitude": "0" }, "path": "/user/hand/right/input/trigger" },
        { "inputs": { "click": { "output": "/actions/lasermouse/in/rightclick" } }, "mode": "button", "path": "/user/hand/left/input/x" },
        { "inputs": { "click": { "output": "/actions/lasermouse/in/home" } }, "mode": "button", "path": "/user/hand/left/input/y" },
        { "inputs": { "click": { "output": "/actions/lasermouse/in/rightclick" } }, "mode": "button", "path": "/user/hand/right/input/a" },
        { "inputs": { "click": { "output": "/actions/lasermouse/in/home" } }, "mode": "button", "path": "/user/hand/right/input/b" },
        { "inputs": { "position": { "output": "/actions/lasermouse/in/trackpadvalue" }, "touch": { "output": "/actions/lasermouse/in/trackpadtouch" } }, "mode": "joystick", "path": "/user/hand/left/input/joystick" }
      ]
    },
    "/actions/lasermouse_secondary": {
      "sources": [
        { "inputs": { "click": { "output": "/actions/lasermouse_secondary/in/switchlaserhand" } }, "mode": "button", "parameters": { "click_activate_threshold": "0.7", "click_deactivate_threshold": "0.65", "haptic_amplitude": "0" }, "path": "/user/hand/left/input/trigger" },
        { "inputs": { "click": { "output": "/actions/lasermouse_secondary/in/switchlaserhand" } }, "mode": "button", "parameters": { "click_activate_threshold": "0.7", "click_deactivate_threshold": "0.65", "haptic_amplitude": "0" }, "path": "/user/hand/right/input/trigger" }
      ]
    },
    "/actions/scroll_discrete": {
      "sources": [
        { "inputs": { "scroll": { "output": "/actions/scroll_discrete/in/scroll" } }, "mode": "scroll", "path": "/user/hand/left/input/joystick" },
        { "inputs": { "scroll": { "output": "/actions/scroll_discrete/in/scroll" } }, "mode": "scroll", "path": "/user/hand/right/input/joystick" }
      ]
    },
    "/actions/scroll_smooth": {
      "sources": [
        { "inputs": { "scroll": { "output": "/actions/scroll_smooth/in/scroll" } }, "mode": "scroll", "parameters": { "scroll_mode": "smooth" }, "path": "/user/hand/left/input/joystick" },
        { "inputs": { "scroll": { "output": "/actions/scroll_smooth/in/scroll" } }, "mode": "scroll", "parameters": { "scroll_mode": "smooth" }, "path": "/user/hand/right/input/joystick" }
      ]
    },
    "/actions/system": {
      "sources": [
        {
          "inputs": {
            "click": { "output": "/actions/system/in/ToggleDashboard" }
          },
          "mode": "button",
          "path": "/user/hand/left/input/system"
        },
        {
          "inputs": {
            "click": { "output": "/actions/system/in/ToggleDashboard" }
          },
          "mode": "button",
          "path": "/user/hand/right/input/system"
        }
      ]
    }
  },
  "category": "steamvr_input",
  "controller_type": "pico_controller",
  "description": "Default VR Dashboard bindings for PICO Connect Linux Controller",
  "name": "PICO Connect Linux Dashboard Bindings",
  "options": {},
  "simulated_actions": []
}
"#;

const PICO_CONTROLLER_LEGACY_BINDINGS_JSON: &str = r#"{
  "bindings": {
    "/actions/legacy": {
      "haptics": [
        { "output": "/actions/legacy/out/left_haptic", "path": "/user/hand/left/output/haptic" },
        { "output": "/actions/legacy/out/right_haptic", "path": "/user/hand/right/output/haptic" }
      ],
      "poses": [
        { "output": "/actions/legacy/in/Left_Pose", "path": "/user/hand/left/pose/raw" },
        { "output": "/actions/legacy/in/Right_Pose", "path": "/user/hand/right/pose/raw" }
      ],
      "sources": [
        { "inputs": { "click": { "output": "/actions/legacy/in/left_axis1_press" }, "pull": { "output": "/actions/legacy/in/left_axis1_value" }, "touch": { "output": "/actions/legacy/in/left_axis1_touch" } }, "parameters": { "haptic_amplitude": "0" }, "mode": "trigger", "path": "/user/hand/left/input/trigger" },
        { "inputs": { "click": { "output": "/actions/legacy/in/left_axis0_press" }, "position": { "output": "/actions/legacy/in/left_axis0_value" }, "touch": { "output": "/actions/legacy/in/left_axis0_touch" } }, "mode": "joystick", "path": "/user/hand/left/input/joystick" },
        { "inputs": { "click": { "output": "/actions/legacy/in/left_axis2_press" }, "pull": { "output": "/actions/legacy/in/left_axis2_value1" }, "touch": { "output": "/actions/legacy/in/left_axis2_touch" } }, "parameters": { "haptic_amplitude": "0" }, "mode": "trigger", "path": "/user/hand/left/input/grip" },
        { "inputs": { "click": { "output": "/actions/legacy/in/left_grip_press" }, "touch": { "output": "/actions/legacy/in/left_grip_touch" } }, "parameters": { "haptic_amplitude": "0" }, "mode": "button", "path": "/user/hand/left/input/grip" },
        { "inputs": { "click": { "output": "/actions/legacy/in/left_a_press" }, "touch": { "output": "/actions/legacy/in/left_a_touch" } }, "mode": "button", "path": "/user/hand/left/input/x" },
        { "inputs": { "click": { "output": "/actions/legacy/in/left_applicationmenu_press" }, "touch": { "output": "/actions/legacy/in/left_applicationmenu_touch" } }, "mode": "button", "path": "/user/hand/left/input/y" },
        { "inputs": { "click": { "output": "/actions/legacy/in/right_axis1_press" }, "pull": { "output": "/actions/legacy/in/right_axis1_value" }, "touch": { "output": "/actions/legacy/in/right_axis1_touch" } }, "parameters": { "haptic_amplitude": "0" }, "mode": "trigger", "path": "/user/hand/right/input/trigger" },
        { "inputs": { "click": { "output": "/actions/legacy/in/right_axis0_press" }, "position": { "output": "/actions/legacy/in/right_axis0_value" }, "touch": { "output": "/actions/legacy/in/right_axis0_touch" } }, "mode": "joystick", "path": "/user/hand/right/input/joystick" },
        { "inputs": { "click": { "output": "/actions/legacy/in/right_axis2_press" }, "pull": { "output": "/actions/legacy/in/right_axis2_value1" }, "touch": { "output": "/actions/legacy/in/right_axis2_touch" } }, "parameters": { "haptic_amplitude": "0" }, "mode": "trigger", "path": "/user/hand/right/input/grip" },
        { "inputs": { "click": { "output": "/actions/legacy/in/right_grip_press" }, "touch": { "output": "/actions/legacy/in/right_grip_touch" } }, "parameters": { "haptic_amplitude": "0" }, "mode": "button", "path": "/user/hand/right/input/grip" },
        { "inputs": { "click": { "output": "/actions/legacy/in/right_a_press" }, "touch": { "output": "/actions/legacy/in/right_a_touch" } }, "mode": "button", "path": "/user/hand/right/input/a" },
        { "inputs": { "click": { "output": "/actions/legacy/in/right_applicationmenu_press" }, "touch": { "output": "/actions/legacy/in/right_applicationmenu_touch" } }, "mode": "button", "path": "/user/hand/right/input/b" }
      ]
    }
  },
  "controller_type": "pico_controller",
  "description": "Default mapping for PICO Connect Linux controllers into the legacy interface.",
  "name": "PICO Controller Legacy Bindings",
  "options": {
    "simulated_controller_type": "oculus_touch",
    "simulate_rendermodel": true
  }
}
"#;

const PICO_HAND_PROFILE_JSON: &str = r#"{
  "jsonid": "input_profile",
  "controller_type": "pico_hand",
  "device_class": "TrackedDeviceClass_Controller",
  "resource_root": "pico_linux",
  "driver_name": "pico_linux",
  "hand_priority": -1,
  "legacy_binding": "{vrlink}/input/legacy_bindings_svl_hand_interaction_augmented.json",
  "remapping": "{pico_linux}/input/pico_hand_remapping.json",
  "input_bindingui_mode": "controller_handed",
  "should_show_binding_errors": true,
  "input_bindingui_left": {
    "image": "{vrlink}/icons/handtracking_left.svg"
  },
  "input_bindingui_right": {
    "image": "{vrlink}/icons/handtracking_right.svg"
  },
  "input_source": {
    "/input/trigger": { "type": "trigger", "value": true, "touch": true, "order": 0 },
    "/input/index_pinch": { "type": "trigger", "value": true, "click": true, "order": 1 },
    "/input/middle_pinch": { "type": "trigger", "value": true, "click": true, "order": 2 },
    "/input/ring_pinch": { "type": "trigger", "value": true, "click": true, "order": 3 },
    "/input/pinky_pinch": { "type": "trigger", "value": true, "click": true, "order": 4 },
    "/input/grip": { "type": "trigger", "value": true, "click": true, "order": 5 },
    "/input/index_point": { "type": "trigger", "touch": true, "order": 6 },
    "/input/system": { "type": "button", "click": true, "order": 7 },
    "/input/skeleton/left": { "type": "skeleton", "side": "left", "skeleton": "/skeleton/hand/left" },
    "/input/skeleton/right": { "type": "skeleton", "side": "right", "skeleton": "/skeleton/hand/right" },
    "/pose/raw": { "type": "pose" },
    "/pose/grip": { "type": "pose" },
    "/pose/tip": { "type": "pose" },
    "/output/haptic": { "type": "vibration" }
  },
  "default_bindings": [
    {
      "app_key": "openvr.component.vrcompositor",
      "binding_url": "vrcompositor_bindings_pico_hand.json"
    },
    {
      "app_key": "steam.app.450390",
      "binding_url": "{vrlink}/input/steam_app_450390_bindings_svl_hand_interaction_augmented.json"
    }
  ]
}
"#;

const PICO_HAND_VRCOMPOSITOR_BINDINGS_JSON: &str = r#"{
  "action_manifest_version": 0,
  "alias_info": {},
  "app_key": "openvr.component.vrcompositor",
  "bindings": {
    "/actions/system": {
      "sources": [
        {
          "inputs": { "click": { "output": "/actions/system/in/ToggleDashboard" } },
          "mode": "button",
          "path": "/user/hand/left/input/system"
        },
        {
          "inputs": { "click": { "output": "/actions/system/in/ToggleDashboard" } },
          "mode": "button",
          "path": "/user/hand/right/input/system"
        }
      ]
    },
    "/actions/dualanalog": {
      "sources": [
        {
          "inputs": { "click": { "output": "/actions/dualanalog/in/LeftClick" } },
          "mode": "button",
          "parameters": { "click_activate_threshold": "0.65", "click_deactivate_threshold": "0.50" },
          "path": "/user/hand/left/input/trigger"
        },
        {
          "inputs": { "click": { "output": "/actions/dualanalog/in/RightClick" } },
          "mode": "button",
          "parameters": { "click_activate_threshold": "0.65", "click_deactivate_threshold": "0.50" },
          "path": "/user/hand/right/input/trigger"
        }
      ]
    },
    "/actions/lasermouse": {
      "poses": [
        { "output": "/actions/lasermouse/in/Pointer", "path": "/user/hand/left/pose/tip" },
        { "output": "/actions/lasermouse/in/Pointer", "path": "/user/hand/right/pose/tip" }
      ],
      "sources": [
        {
          "inputs": { "click": { "output": "/actions/lasermouse/in/LeftClick" } },
          "mode": "button",
          "parameters": { "click_activate_threshold": "0.65", "click_deactivate_threshold": "0.50" },
          "path": "/user/hand/left/input/trigger"
        },
        {
          "inputs": { "click": { "output": "/actions/lasermouse/in/LeftClick" } },
          "mode": "button",
          "parameters": { "click_activate_threshold": "0.65", "click_deactivate_threshold": "0.50" },
          "path": "/user/hand/right/input/trigger"
        },
        {
          "inputs": { "click": { "output": "/actions/lasermouse/in/LeftClick" } },
          "mode": "button",
          "path": "/user/hand/left/input/index_pinch"
        },
        {
          "inputs": { "click": { "output": "/actions/lasermouse/in/LeftClick" } },
          "mode": "button",
          "path": "/user/hand/right/input/index_pinch"
        },
        {
          "inputs": { "click": { "output": "/actions/lasermouse/in/RightClick" } },
          "mode": "button",
          "path": "/user/hand/left/input/pinky_pinch"
        },
        {
          "inputs": { "click": { "output": "/actions/lasermouse/in/RightClick" } },
          "mode": "button",
          "path": "/user/hand/right/input/pinky_pinch"
        }
      ]
    },
    "/actions/lasermouse_secondary": {
      "sources": [
        {
          "inputs": { "click": { "output": "/actions/lasermouse_secondary/in/SwitchLaserHand" } },
          "mode": "button",
          "parameters": { "click_activate_threshold": "0.70", "click_deactivate_threshold": "0.55", "haptic_amplitude": "0" },
          "path": "/user/hand/left/input/trigger"
        },
        {
          "inputs": { "click": { "output": "/actions/lasermouse_secondary/in/SwitchLaserHand" } },
          "mode": "button",
          "parameters": { "click_activate_threshold": "0.70", "click_deactivate_threshold": "0.55", "haptic_amplitude": "0" },
          "path": "/user/hand/right/input/trigger"
        }
      ]
    }
  },
  "category": "steamvr_input",
  "controller_type": "pico_hand",
  "description": "Default VR Dashboard bindings for PICO Connect Linux Native Hand Tracking",
  "interaction_profile": "",
  "name": "PICO Native Hand Tracking Dashboard Bindings",
  "options": {},
  "simulated_actions": []
}
"#;

const PICO_HAND_REMAPPING_JSON: &str = r#"{
  "to_controller_type": "pico_hand",
  "layouts": [
    {
      "priority": 95,
      "from_controller_type": "oculus_touch",
      "simulate_controller_type": true,
      "simulate_render_model": "full",
      "simulate_HMD": true,
      "autoremappings": [
        { "from": "/user/hand/right/input/trigger", "to": "/user/hand/right/input/trigger" },
        { "from": "/user/hand/right/input/grip", "to": "/user/hand/right/input/grip" },
        { "from": "/user/hand/right/input/b", "to": "/user/hand/right/input/pinky_pinch", "mirror": false },
        { "from": "/user/hand/left/input/y", "to": "/user/hand/left/input/pinky_pinch", "mirror": false }
      ]
    },
    {
      "priority": 90,
      "from_controller_type": "knuckles",
      "simulate_controller_type": true,
      "simulate_render_model": "full",
      "simulate_HMD": true,
      "autoremappings": [
        { "from": "/user/hand/right/input/trigger", "to": "/user/hand/right/input/trigger" },
        { "from": "/user/hand/right/input/grip", "to": "/user/hand/right/input/grip" },
        { "from": "/user/hand/right/input/b", "to": "/user/hand/right/input/pinky_pinch", "mirror": false },
        { "from": "/user/hand/left/input/b", "to": "/user/hand/left/input/pinky_pinch", "mirror": false }
      ]
    },
    {
      "priority": 80,
      "from_controller_type": "hand_interaction_ext",
      "simulate_controller_type": false,
      "simulate_render_model": "full",
      "simulate_HMD": false,
      "autoremappings": [
        { "from": "/user/hand/right/input/pinch_ext", "to": "/user/hand/right/input/index_pinch" },
        { "from": "/user/hand/right/input/aim_activate_ext", "to": "/user/hand/right/input/index_point" },
        { "from": "/user/hand/right/input/grasp_ext", "to": "/user/hand/right/input/grip" }
      ]
    }
  ]
}
"#;

#[cfg(test)]
mod input_profile_tests {
    use super::*;

    #[test]
    fn embedded_input_files_are_valid_json() {
        for (name, body) in [
            ("controller profile", PICO_CONTROLLER_PROFILE_JSON),
            ("controller remapping", PICO_CONTROLLER_REMAPPING_JSON),
            (
                "controller dashboard bindings",
                PICO_CONTROLLER_VRCOMPOSITOR_BINDINGS_JSON,
            ),
            (
                "controller legacy bindings",
                PICO_CONTROLLER_LEGACY_BINDINGS_JSON,
            ),
            ("hand profile", PICO_HAND_PROFILE_JSON),
            (
                "hand compositor bindings",
                PICO_HAND_VRCOMPOSITOR_BINDINGS_JSON,
            ),
            ("hand remapping", PICO_HAND_REMAPPING_JSON),
        ] {
            assert!(
                serde_json::from_str::<serde_json::Value>(body).is_ok(),
                "{name}"
            );
        }
    }

    #[test]
    fn hand_system_button_opens_the_dashboard() {
        let profile: serde_json::Value = serde_json::from_str(PICO_HAND_PROFILE_JSON).unwrap();
        assert!(profile["input_source"]["/input/system"]["click"].as_bool() == Some(true));
        let bindings: serde_json::Value =
            serde_json::from_str(PICO_HAND_VRCOMPOSITOR_BINDINGS_JSON).unwrap();
        let sources = bindings["bindings"]["/actions/system"]["sources"]
            .as_array()
            .unwrap();
        assert!(sources.iter().any(|s| {
            s["path"] == "/user/hand/left/input/system"
                && s["inputs"]["click"]["output"] == "/actions/system/in/ToggleDashboard"
        }));
    }

    // A pinch drives the trigger straight to 1.0 and holds it there, so a "lock the mouse while
    // the trigger is part-pressed" binding would keep the dashboard cursor frozen for the whole
    // press and nothing could be dragged. The driver's click stabilisation does that job instead.
    #[test]
    fn hand_bindings_do_not_lock_the_laser_mouse() {
        assert!(!PICO_HAND_VRCOMPOSITOR_BINDINGS_JSON.contains("LockMousePosition"));
    }
}
