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

/// Seed the driver's VR performance profile (`vr-perf-profile`, read by `driver_pico_linux.so` at
/// init). The balanced preset overlaps NVENC with capture (`fused` + `async`), removing the serial
/// encode stall that made 90 Hz direct NVENC fall to ~72 fps with visible judder. Only writes when
/// the file is absent, so explicit user edits and `PICO_VR_*` environment experiments always win.
pub fn ensure_vr_perf_profile() -> Result<()> {
    let path = pico_data_dir().join("vr-perf-profile");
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
        anyhow::anyhow!(
            "{}",
            crate::i18n::tr(
                "driver_pico_linux.so not found; run `./steamvr-driver/build.sh` first",
                "未找到 driver_pico_linux.so；请先运行 `./steamvr-driver/build.sh`",
            )
        )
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

    // Clear SteamVR Safe Mode block / disabled flag if present in steamvr.vrsettings
    if let Err(e) = ensure_driver_enabled_in_steamvr_settings() {
        warn!(?e, "{}", crate::i18n::tr("failed to check/unblock driver_pico_linux in steamvr.vrsettings", "检查或解除 steamvr.vrsettings 中的 driver_pico_linux 屏蔽失败"));
    }

    // Optionally install legacy ALVR-style Vulkan implicit capture layer
    let mut installed_layer = false;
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
            installed_layer = true;
        }
    } else {
        // Ensure stale legacy implicit layer manifest does not interfere with Direct Mode
        let _ = fs::remove_file(installed_vk_layer_json());
    }

    info!(dir = %driver_dir.display(), "{}", crate::i18n::tr("installed & registered PICO Linux SteamVR driver", "已安装并注册 PICO Linux SteamVR 驱动"));
    let msg = if installed_layer {
        crate::i18n::tr(
            "SteamVR driver installed and registered + optional fallback Vulkan capture layer installed",
            "SteamVR 驱动已安装并注册（同时安装了可选的回退 Vulkan 捕获层）",
        )
    } else {
        crate::i18n::tr(
            "SteamVR driver installed and registered (native Direct Mode API built-in)",
            "SteamVR 驱动已安装并注册（内置原生直连模式 API）",
        )
    };
    Ok(msg.to_string())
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
    Ok(crate::i18n::tr(
        "Unregistered SteamVR driver and Vulkan capture layer",
        "已注销 SteamVR 驱动及 Vulkan 捕获层",
    ).to_string())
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
        .or_insert(serde_json::Value::Null);
    // SteamVR writes null when no external drivers are registered.
    if arr.is_null() {
        *arr = serde_json::json!([]);
    }
    let list = arr
        .as_array_mut()
        .context("external_drivers must be an array or null")?;
    if !list.iter().any(|x| x.as_str() == Some(driver_str.as_str())) {
        list.push(serde_json::Value::String(driver_str));
    }

    fs::write(&vrpath, serde_json::to_string_pretty(&root)?)?;
    Ok(())
}

pub fn steamvr_settings_file() -> Option<PathBuf> {
    if let Ok(txt) = fs::read_to_string(openvr_paths_file()) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
            if let Some(arr) = v.get("config").and_then(|x| x.as_array()) {
                for entry in arr {
                    if let Some(dir) = entry.as_str() {
                        let p = PathBuf::from(dir).join("steamvr.vrsettings");
                        if p.exists() {
                            return Some(p);
                        }
                    }
                }
            }
        }
    }
    let home = home_dir();
    [
        home.join(".steam/steam/config/steamvr.vrsettings"),
        home.join(".local/share/Steam/config/steamvr.vrsettings"),
    ]
    .into_iter()
    .find(|p| p.exists())
}

fn unblock_driver_in_settings_json(root: &mut serde_json::Value) -> bool {
    let Some(driver_cfg) = root
        .as_object_mut()
        .and_then(|o| o.get_mut("driver_pico_linux"))
        .and_then(|v| v.as_object_mut())
    else {
        return false;
    };
    let blocked = driver_cfg
        .get("blocked_by_safe_mode")
        .and_then(|v| v.as_bool())
        == Some(true);
    let disabled = driver_cfg.get("enable").and_then(|v| v.as_bool()) == Some(false);
    if !blocked && !disabled {
        return false;
    }
    driver_cfg.insert("blocked_by_safe_mode".to_string(), serde_json::json!(false));
    driver_cfg.insert("enable".to_string(), serde_json::json!(true));
    true
}

/// Returns `true` when Steam's legacy `scout` runtime `run.sh` has been replaced by
/// `legacy-run-stub.sh`, which does not set `STEAM_RUNTIME`.
///
/// SteamVR Home (`steamtours.sh`) re-execs `~/.steam/bin/steam-runtime/run.sh` whenever
/// `STEAM_RUNTIME` is unset, causing an infinite exec loop that leaves `vrserver` stuck in
/// `LaunchingApp_Key` for `openvr.tool.steamvr_environments` and makes Steam VR game launches
/// (such as VRChat) fail at `WaitingOpenVRAppQuit` with error `111`.
fn legacy_steam_runtime_is_stubbed(home: &Path) -> bool {
    [
        home.join(".steam/bin/steam-runtime/run.sh"),
        home.join(".local/share/Steam/ubuntu12_32/steam-runtime/run.sh"),
    ]
    .into_iter()
    .any(|p| {
        let target = fs::read_link(&p).ok();
        let resolved = fs::canonicalize(&p).ok();
        [target.as_deref(), resolved.as_deref()]
            .into_iter()
            .flatten()
            .any(|path| {
                path.file_name().and_then(|n| n.to_str()) == Some("legacy-run-stub.sh")
            })
    })
}

/// Disable SteamVR Home (`steamvr.enableHomeApp = false`) so `vrserver` does not get stuck
/// launching `steamtours.sh`. Returns `true` if `root` was modified.
fn disable_broken_home_app_in_settings_json(root: &mut serde_json::Value) -> bool {
    let Some(root_obj) = root.as_object_mut() else {
        return false;
    };
    let steamvr_obj = root_obj
        .entry("steamvr")
        .or_insert_with(|| serde_json::json!({}));
    let Some(steamvr_cfg) = steamvr_obj.as_object_mut() else {
        return false;
    };
    if steamvr_cfg.get("enableHomeApp").and_then(|v| v.as_bool()) == Some(false) {
        return false;
    }
    steamvr_cfg.insert("enableHomeApp".to_string(), serde_json::json!(false));
    true
}

pub fn ensure_driver_enabled_in_steamvr_settings() -> Result<bool> {
    let Some(path) = steamvr_settings_file() else {
        return Ok(false);
    };
    let raw = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let mut root: serde_json::Value =
        serde_json::from_str(&raw).with_context(|| format!("parsing {}", path.display()))?;
    let unblocked = unblock_driver_in_settings_json(&mut root);
    let home = home_dir();
    let legacy_runtime_run = home.join(".local/share/Steam/steamapps/common/LegacySteamRuntime/steam-runtime/run.sh");
    let steamtours = home.join(".local/share/Steam/steamapps/common/SteamVR/tools/steamvr_environments/game/steamtours.sh");
    let mut fixed_steamtours = false;
    if legacy_runtime_run.exists() && steamtours.exists() {
        if let Ok(sh) = fs::read_to_string(&steamtours) {
            let needle = "exec \"$HOME/.steam/bin/steam-runtime/run.sh\" \"$0\" \"$@\"";
            if sh.contains(needle) && !sh.contains("LegacySteamRuntime/steam-runtime/run.sh") {
                let replacement = "SCOUT_RUN=\"${STEAM_BASE_FOLDER}/steamapps/common/LegacySteamRuntime/steam-runtime/run.sh\"\n\tif [ ! -x \"$SCOUT_RUN\" ]; then\n\t\tSCOUT_RUN=\"$HOME/.steam/bin/steam-runtime/run.sh\"\n\tfi\n\texec \"$SCOUT_RUN\" \"$0\" \"$@\"";
                let updated = sh.replace(needle, replacement);
                if fs::write(&steamtours, updated).is_ok() {
                    fixed_steamtours = true;
                    info!(path = %steamtours.display(), "{}", crate::i18n::tr("patched steamtours.sh to use LegacySteamRuntime", "已修改 steamtours.sh 以使用 LegacySteamRuntime"));
                }
            } else if sh.contains("LegacySteamRuntime/steam-runtime/run.sh") {
                fixed_steamtours = true;
            }
        }
    }
    let disabled_home = if legacy_steam_runtime_is_stubbed(&home) && !fixed_steamtours {
        disable_broken_home_app_in_settings_json(&mut root)
    } else {
        false
    };
    if !unblocked && !disabled_home {
        return Ok(false);
    }
    fs::write(&path, serde_json::to_string_pretty(&root)?)?;
    if unblocked {
        info!(path = %path.display(), "{}", crate::i18n::tr("cleared driver_pico_linux Safe Mode / disabled flag in steamvr.vrsettings", "已清除 steamvr.vrsettings 中的 driver_pico_linux 安全模式/禁用标志"));
    }
    if disabled_home {
        warn!(path = %path.display(), "{}", crate::i18n::tr("disabled SteamVR Home (enableHomeApp=false) because Steam's legacy-run-stub.sh causes steamtours.sh to loop and block VR game launches", "已禁用 SteamVR Home（enableHomeApp=false），因为 Steam 的 legacy-run-stub.sh 会导致 steamtours.sh 死循环并阻塞 VR 游戏启动"));
    }
    Ok(true)
}

/// Whether the installed driver differs from the built one and must be re-copied.
///
/// Compares content, not modification times: a checkout, archive or Nix store path gives every
/// file an arbitrary mtime, so an *older* build can look newer than the installed driver and
/// silently overwrite it at startup. Same size + same bytes means up to date, whatever the clock
/// says; anything else is reinstalled.
fn installed_driver_needs_update(installed_so: &Path, built_so: &Path) -> bool {
    let (Ok(dst_meta), Ok(src_meta)) = (fs::metadata(installed_so), fs::metadata(built_so)) else {
        return true;
    };
    if dst_meta.len() != src_meta.len() {
        return true;
    }
    if dst_meta.len() == 0 {
        return false;
    }
    let (Ok(mut dst), Ok(mut src)) = (fs::File::open(installed_so), fs::File::open(built_so)) else {
        return true;
    };
    // Chunked compare keeps memory flat (the driver is a few hundred KB, but stays correct for
    // any size) and short-circuits on the first differing block.
    let mut abuf = [0u8; 64 * 1024];
    let mut bbuf = [0u8; 64 * 1024];
    loop {
        let (a, b) = match (read_full(&mut dst, &mut abuf), read_full(&mut src, &mut bbuf)) {
            (Ok(a), Ok(b)) => (a, b),
            _ => return true,
        };
        if a == 0 && b == 0 {
            return false;
        }
        if a != b || abuf[..a] != bbuf[..b] {
            return true;
        }
    }
}

/// Fill `buf` as far as possible; returns the number of bytes read (0 at EOF).
fn read_full(f: &mut fs::File, buf: &mut [u8]) -> std::io::Result<usize> {
    use std::io::Read;
    let mut n = 0;
    while n < buf.len() {
        let k = f.read(&mut buf[n..])?;
        if k == 0 {
            break;
        }
        n += k;
    }
    Ok(n)
}

/// Ensure `driver_pico_linux.so` is installed, registered in `openvrpaths.vrpath`,
/// up-to-date against local build artifacts, and not blocked in `steamvr.vrsettings`.
pub fn ensure_steamvr_driver_ready() -> Result<bool> {
    let st = inspect_steamvr_status();
    let dst_so = st.driver_dir.join("bin/linux64/driver_pico_linux.so");
    let so_stale = find_built_so("driver_pico_linux.so")
        .is_some_and(|src| installed_driver_needs_update(&dst_so, &src));
    if !st.driver_installed || !st.driver_registered || so_stale {
        install_and_register_steamvr(false)?;
        return Ok(true);
    }
    ensure_driver_enabled_in_steamvr_settings()
}

/// Returns `None` if no `vrserver` process is running, `Some(true)` if at least one running
/// `vrserver` has `driver_pico_linux.so` mapped, or `Some(false)` if `vrserver` is stale.
pub fn vrserver_has_pico_driver_loaded() -> Option<bool> {
    let out = Command::new("pgrep").args(["-x", "vrserver"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let pids: Vec<&str> = std::str::from_utf8(&out.stdout)
        .ok()?
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if pids.is_empty() {
        return None;
    }
    let loaded = pids.into_iter().any(|pid| {
        fs::read_to_string(format!("/proc/{pid}/maps"))
            .map(|maps| maps.contains("driver_pico_linux.so"))
            .unwrap_or(false)
    });
    Some(loaded)
}

/// Ensure driver readiness, restart a stale `vrserver` that started without `driver_pico_linux.so`,
/// and launch SteamVR (`steam://rungameid/250820`).
pub fn launch_or_restart_steamvr_for_driver() -> Result<bool> {
    if let Err(e) = ensure_steamvr_driver_ready() {
        warn!(?e, "{}", crate::i18n::tr("ensure_steamvr_driver_ready failed; attempting SteamVR launch anyway", "准备 SteamVR 驱动失败；仍尝试启动 SteamVR"));
    }
    let _ = ensure_driver_input_profiles();

    let mut restarted = false;
    if vrserver_has_pico_driver_loaded() == Some(false) {
        info!("{}", crate::i18n::tr("detected running SteamVR vrserver without driver_pico_linux.so; restarting SteamVR", "检测到正在运行的 SteamVR vrserver 未加载 driver_pico_linux.so；正在重启 SteamVR"));
        let _ = Command::new("pkill").args(["-x", "vrserver"]).status();
        let _ = Command::new("pkill").args(["-x", "vrmonitor"]).status();
        for _ in 0..20 {
            if vrserver_has_pico_driver_loaded().is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        restarted = true;
    }

    if super::steamvr_logs::launch("steam",true).is_err() {
        super::steamvr_logs::launch("xdg-open",true)
            .context("launching SteamVR via steam / xdg-open")?;
    }
    Ok(restarted)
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
                crate::i18n::tr("SteamVR driver updated to this build. SteamVR is running the old one: RESTART STEAMVR, \
                 or VR streaming shows only a frozen first frame", "SteamVR 驱动已更新，但 SteamVR 仍在使用旧版驱动。请重启 SteamVR，否则 VR 串流将停在首帧。")
            } else {
                crate::i18n::tr("SteamVR driver updated to this build", "SteamVR 驱动已更新到当前版本")
            };
            warn!("{banner}");
            warn!("{msg}");
            warn!("{}", crate::i18n::tr("(set PICO_NO_DRIVER_AUTO_UPDATE=1 to keep the installed driver)", "（设置 PICO_NO_DRIVER_AUTO_UPDATE=1 可保留已安装的驱动）"));
            warn!("{banner}");
            Some(msg.to_string())
        }
        Ok(DriverRefresh::Disabled) => {
            info!("{}", crate::i18n::tr("SteamVR driver auto-update disabled (PICO_NO_DRIVER_AUTO_UPDATE)", "SteamVR 驱动自动更新已禁用（PICO_NO_DRIVER_AUTO_UPDATE）"));
            None
        }
        Ok(_) => None,
        Err(e) => {
            warn!("{banner}");
            let msg = crate::tr_fmt!("could not update the installed SteamVR driver: {e:#}", "更新已安装的 SteamVR 驱动失败：{e:#}");
            warn!("{msg}");
            warn!("{banner}");
            Some(msg)
        }
    }
}

pub fn launch_steamvr() -> Result<()> {
    let _ = ensure_steamvr_driver_ready();
    let _ = refresh_installed_driver_logged();
    let _ = ensure_driver_input_profiles();
    // Prefer the Steam launcher so GUI capture can retain its diagnostics.
    // Keep xdg-open for environments without a steam executable.
    if super::steamvr_logs::launch("steam",false).is_err(){
        super::steamvr_logs::launch("xdg-open",false)
            .context("launching SteamVR via steam://rungameid/250820")?;
    }
    Ok(())
}

/// Write/refresh OpenVR input profiles & SteamVR Dashboard bindings for both physical PICO
/// controllers and native PICO optical hand tracking (`pico_hand`).
pub fn ensure_driver_input_profiles() -> Result<()> {
    let _ = ensure_vr_perf_profile();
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
        warn!("{}", crate::tr_fmt!("controller render models not set up (using the Steam Link ones): {e:#}", "未能配置手柄渲染模型，将使用 Steam Link 模型：{e:#}"));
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
    "/input/a": { "type": "button", "binding_image_point": [27, 35], "side": "right", "click": true, "touch": true, "order": 1 },
    "/input/b": { "type": "button", "binding_image_point": [20, 23], "side": "right", "click": true, "touch": true, "order": 2 },
    "/input/x": { "type": "button", "binding_image_point": [34, 33], "side": "left", "click": true, "touch": true, "order": 3 },
    "/input/y": { "type": "button", "binding_image_point": [25, 23], "side": "left", "click": true, "touch": true, "order": 4 },
    "/input/system": { "type": "button", "binding_image_point": [55, 33], "click": true, "touch": true, "order": 5 },
    "/input/trigger": { "type": "trigger", "binding_image_point": [37, 6], "value": true, "click": true, "touch": true, "order": 6 },
    "/input/grip": { "type": "trigger", "binding_image_point": [20, 53], "value": true, "click": true, "touch": true, "order": 7 },
    "/input/joystick": { "type": "joystick", "binding_image_point": [42, 18], "click": true, "touch": true, "order": 8 },
    "/input/thumbrest": { "type": "button", "binding_image_point": [35, 15], "touch": true, "order": 9 },
    "/input/skeleton/left": { "type": "skeleton", "binding_image_point": [25, 25], "skeleton": "/skeleton/hand/left", "side": "left", "order": 10 },
    "/input/skeleton/right": { "type": "skeleton", "binding_image_point": [25, 25], "skeleton": "/skeleton/hand/right", "side": "right", "order": 11 },
    "/pose/raw": { "type": "pose", "binding_image_point": [25, 25] },
    "/pose/base": { "type": "pose", "binding_image_point": [25, 25] },
    "/pose/handgrip": { "type": "pose", "binding_image_point": [25, 25] },
    "/pose/tip": { "type": "pose", "binding_image_point": [25, 25] },
    "/pose/openxr_aim": { "type": "pose", "binding_image_point": [25, 25] },
    "/output/haptic": { "type": "vibration", "binding_image_point": [25, 25] }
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
    "/input/trigger": { "type": "trigger", "binding_image_point": [15, 25], "value": true, "touch": true, "order": 0 },
    "/input/index_pinch": { "type": "trigger", "binding_image_point": [15, 25], "value": true, "click": true, "order": 1 },
    "/input/middle_pinch": { "type": "trigger", "binding_image_point": [35, 6], "value": true, "click": true, "order": 2 },
    "/input/ring_pinch": { "type": "trigger", "binding_image_point": [47, 8], "value": true, "click": true, "order": 3 },
    "/input/pinky_pinch": { "type": "trigger", "binding_image_point": [57, 15], "value": true, "click": true, "order": 4 },
    "/input/grip": { "type": "trigger", "binding_image_point": [45, 50], "value": true, "click": true, "order": 5 },
    "/input/index_point": { "type": "trigger", "binding_image_point": [25, 10], "touch": true, "order": 6 },
    "/input/system": { "type": "button", "binding_image_point": [72, 39], "click": true, "order": 7 },
    "/input/skeleton/left": { "type": "skeleton", "binding_image_point": [40, 50], "side": "left", "skeleton": "/skeleton/hand/left" },
    "/input/skeleton/right": { "type": "skeleton", "binding_image_point": [40, 50], "side": "right", "skeleton": "/skeleton/hand/right" },
    "/pose/raw": { "type": "pose", "binding_image_point": [14, 16] },
    "/pose/grip": { "type": "pose", "binding_image_point": [14, 16] },
    "/pose/tip": { "type": "pose", "binding_image_point": [14, 16] },
    "/output/haptic": { "type": "vibration", "binding_image_point": [5, 35] },
    "/pose/handgrip": { "type": "pose", "binding_image_point": [14, 16] }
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
        { "from": "/user/hand/right/input/a", "to": "/user/hand/right/input/middle_pinch", "mirror": false },
        { "from": "/user/hand/left/input/x", "to": "/user/hand/left/input/middle_pinch", "mirror": false },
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
        { "from": "/user/hand/right/input/a", "to": "/user/hand/right/input/middle_pinch", "mirror": false },
        { "from": "/user/hand/left/input/a", "to": "/user/hand/left/input/middle_pinch", "mirror": false },
        { "from": "/user/hand/right/input/b", "to": "/user/hand/right/input/pinky_pinch", "mirror": false },
        { "from": "/user/hand/left/input/b", "to": "/user/hand/left/input/pinky_pinch", "mirror": false }
      ]
    },
    {
      "priority": 80,
      "from_controller_type": "hand_interaction_ext",
      "simulate_controller_type": false,
      "simulate_render_model": false,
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
mod tests {
    use super::*;

    #[test]
    fn unblock_driver_in_settings_json_clears_safe_mode_and_preserves_other_keys() {
        let mut root = serde_json::json!({
            "driver_pico_linux": {
                "blocked_by_safe_mode": true,
                "enable": false,
                "customSetting": 42
            },
            "steamvr": {
                "preferredRefreshRate": 90
            }
        });
        assert!(unblock_driver_in_settings_json(&mut root));
        assert_eq!(root["driver_pico_linux"]["blocked_by_safe_mode"], false);
        assert_eq!(root["driver_pico_linux"]["enable"], true);
        assert_eq!(root["driver_pico_linux"]["customSetting"], 42);
        assert_eq!(root["steamvr"]["preferredRefreshRate"], 90);
        // Idempotent once already unblocked/enabled
        assert!(!unblock_driver_in_settings_json(&mut root));
    }

    #[test]
    fn disable_broken_home_app_sets_false_and_is_idempotent() {
        let mut root = serde_json::json!({
            "steamvr": {
                "enableHomeApp": true,
                "preferredRefreshRate": 90
            }
        });
        assert!(disable_broken_home_app_in_settings_json(&mut root));
        assert_eq!(root["steamvr"]["enableHomeApp"], false);
        assert_eq!(root["steamvr"]["preferredRefreshRate"], 90);
        assert!(!disable_broken_home_app_in_settings_json(&mut root));
    }

    #[test]
    fn legacy_steam_runtime_is_stubbed_detects_symlink() {
        let base = std::env::temp_dir().join(format!(
            "pico-connect-stub-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let rt_dir = base.join(".steam/bin/steam-runtime");
        fs::create_dir_all(&rt_dir).unwrap();
        let stub = base.join(".steam/bin/legacy-run-stub.sh");
        fs::write(&stub, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("../legacy-run-stub.sh", rt_dir.join("run.sh")).unwrap();

        assert!(legacy_steam_runtime_is_stubbed(&base));
        let _ = fs::remove_dir_all(&base);
        assert!(!legacy_steam_runtime_is_stubbed(&base));
    }

    /// Temp dir that cleans itself up; avoids adding a dependency on `tempfile`.
    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "pico-drv-{}-{}",
                tag,
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write(path: &Path, bytes: &[u8]) {
        fs::write(path, bytes).unwrap();
    }

    /// Build artifacts carry arbitrary mtimes (git checkout, archives, the Nix store). An
    /// older build whose mtime happens to be later must NOT overwrite the installed driver.
    #[test]
    fn same_content_is_up_to_date_regardless_of_mtime() {
        let d = TempDir::new("same");
        let installed = d.path("installed.so");
        let built = d.path("built.so");
        write(&installed, b"driver-v2");
        write(&built, b"driver-v2");
        // Installed 1 day ago, "built" 1 day from now: identical bytes, so still up to date.
        let day = std::time::Duration::from_secs(86_400);
        set_mtime(&installed, std::time::SystemTime::now() - day).unwrap();
        set_mtime(&built, std::time::SystemTime::now() + day).unwrap();
        assert!(!installed_driver_needs_update(&installed, &built));
    }

    #[test]
    fn different_content_needs_update_even_with_same_size_and_older_mtime() {
        let d = TempDir::new("diff");
        let installed = d.path("installed.so");
        let built = d.path("built.so");
        // Same length, different bytes: a timestamp check would call this "up to date".
        write(&installed, b"driver-v1");
        write(&built, b"driver-v2");
        assert!(installed_driver_needs_update(&installed, &built));
    }

    #[test]
    fn missing_or_different_size_needs_update() {
        let d = TempDir::new("size");
        let installed = d.path("installed.so");
        let built = d.path("built.so");
        write(&built, b"12345678");
        assert!(installed_driver_needs_update(&installed, &built), "missing installed driver");
        write(&installed, b"1234");
        assert!(installed_driver_needs_update(&installed, &built), "different size");
    }

    #[test]
    fn comparison_is_chunked_not_size_limited() {
        // Larger than one 64 KiB compare block, differing only in the last byte.
        let d = TempDir::new("big");
        let installed = d.path("installed.so");
        let built = d.path("built.so");
        let n = 200_000;
        let mut a = vec![7u8; n];
        let b = vec![7u8; n];
        write(&installed, &a);
        write(&built, &b);
        assert!(!installed_driver_needs_update(&installed, &built));
        a[n - 1] = 8;
        write(&installed, &a);
        assert!(installed_driver_needs_update(&installed, &built));
    }

    /// `File::set_times` needs no extra crate and works on every filesystem the tests use.
    fn set_mtime(p: &Path, t: std::time::SystemTime) -> std::io::Result<()> {
        let f = fs::OpenOptions::new().write(true).open(p)?;
        f.set_times(fs::FileTimes::new().set_modified(t))
    }
}

#[cfg(test)]
mod input_profile_tests {
    use super::*;

    #[test]
    fn embedded_input_files_are_valid_json() {
        for (name, body) in [
            ("controller profile", PICO_CONTROLLER_PROFILE_JSON),
            ("controller remapping", PICO_CONTROLLER_REMAPPING_JSON),
            (
                "controller compositor bindings",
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
    fn every_input_source_has_a_binding_image_point() {
        // The SteamVR binding UI indexes `binding_image_point[0]` for every input source and
        // throws (blank page) when one is missing.
        for (name, body) in [
            ("controller", PICO_CONTROLLER_PROFILE_JSON),
            ("hand", PICO_HAND_PROFILE_JSON),
        ] {
            let profile: serde_json::Value = serde_json::from_str(body).unwrap();
            for (path, source) in profile["input_source"].as_object().unwrap() {
                let point = source["binding_image_point"].as_array();
                assert!(
                    point.is_some_and(|p| p.len() == 2),
                    "{name} {path} has no binding_image_point"
                );
            }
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
