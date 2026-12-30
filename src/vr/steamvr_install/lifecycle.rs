use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use tracing::{info, warn};

use super::config::{
    find_built_so, home_dir, inspect_steamvr_status, installed_driver_dir,
    installed_vk_layer_json, installed_vk_layer_so, openvr_paths_file,
};
use super::input_profiles::ensure_driver_input_profiles;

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

pub(super) fn unblock_driver_in_settings_json(root: &mut serde_json::Value) -> bool {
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
pub(super) fn legacy_steam_runtime_is_stubbed(home: &Path) -> bool {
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
pub(super) fn disable_broken_home_app_in_settings_json(root: &mut serde_json::Value) -> bool {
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
pub(super) fn installed_driver_needs_update(installed_so: &Path, built_so: &Path) -> bool {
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

    launch_steamvr_uri(true)?;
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

fn launch_steamvr_uri(quiet: bool) -> Result<()> {
    // Prefer the configured Steam launcher (`PICO_STEAM_COMMAND` or `steam`) with adaptive
    // session args so Wayland Desktop View gets `-pipewire` and GUI capture retains diagnostics.
    // Keep `xdg-open` (without Steam-specific flags) for environments without a Steam executable.
    let steam = crate::vr::steam_control::steam_command();
    let uri = "steam://rungameid/250820";
    let mut args = crate::vr::steam_control::adaptive_steam_args(&[uri]);
    args.push(uri);
    if crate::vr::steamvr_logs::launch_with_args(&steam, &args, quiet).is_err() {
        crate::vr::steamvr_logs::launch("xdg-open", quiet)
            .context("launching SteamVR via steam / xdg-open")?;
    }
    Ok(())
}

pub fn launch_steamvr() -> Result<()> {
    let _ = ensure_steamvr_driver_ready();
    let _ = refresh_installed_driver_logged();
    let _ = ensure_driver_input_profiles();
    launch_steamvr_uri(false)
}
