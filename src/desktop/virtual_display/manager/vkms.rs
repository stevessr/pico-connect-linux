//! Pure-Rust VKMS ConfigFS management and privileged CLI helper (zero `sh -c`).

use std::ffi::CString;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};

pub(super) const VKMS_MODULE_DIR: &str = "/sys/module/vkms";
pub(super) const VKMS_CONFIGFS_ROOT: &str = "/sys/kernel/config/vkms";
pub(super) const VKMS_PICO_DIR: &str = "/sys/kernel/config/vkms/pico";
pub(super) const VKMS_CONNECTORS_DIR: &str = "/sys/kernel/config/vkms/pico/connectors";
pub(super) const DRM_CLASS_DIR: &str = "/sys/class/drm";
pub(super) const DEBUGFS_DRI_DIR: &str = "/sys/kernel/debug/dri";
pub(in crate::desktop::virtual_display) const DEFAULT_VKMS_CONNECTORS: usize = 8;

/// EDID monitor descriptor (`0xFC`) holds at most 13 ASCII bytes.
pub(in crate::desktop::virtual_display) fn virtual_display_model_name(virtual_num: usize) -> String {
    let raw = if virtual_num < 10 {
        format!("Pico Visual {virtual_num}")
    } else {
        format!("PicoVisual {virtual_num}")
    };
    raw.chars().take(13).collect()
}

fn write_edid_text_descriptor(dst: &mut [u8], tag: u8, text: &str) {
    dst[0..5].copy_from_slice(&[0x00, 0x00, 0x00, tag, 0x00]);
    let bytes = text.as_bytes();
    let len = bytes.len().min(13);
    dst[5..5 + len].copy_from_slice(&bytes[..len]);
    if len < 13 {
        dst[5 + len] = 0x0A;
        dst[6 + len..18].fill(0x20);
    }
}

/// Build a valid 128-byte EDID 1.4 block naming a VKMS virtual output `Pico Visual X`.
pub(in crate::desktop::virtual_display) fn build_virtual_edid(virtual_num: usize) -> [u8; 128] {
    let mut edid = [0u8; 128];
    edid[0..8].copy_from_slice(&[0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00]);
    // Leave PNP manufacturer ID unset (0x0000) so compositors do not report an
    // unrelated vendor or "Invalid Vendor Codename - ...".
    let prod = (virtual_num.min(u16::MAX as usize) as u16).to_le_bytes();
    edid[10..12].copy_from_slice(&prod);
    let serial = (virtual_num.min(u32::MAX as usize) as u32).to_le_bytes();
    edid[12..16].copy_from_slice(&serial);
    edid[16] = 1; // week 1
    edid[17] = 36; // 1990 + 36 = 2026
    edid[18] = 1; // EDID 1.4
    edid[19] = 4;
    // Digital 8bpc DisplayPort, 53x30 cm, gamma 2.2, RGB444 + preferred + continuous freq.
    edid[20..25].copy_from_slice(&[0xA5, 53, 30, 120, 0x07]);
    // Standard sRGB chromaticity coordinates.
    edid[25..35].copy_from_slice(&[0xEE, 0x91, 0xA3, 0x54, 0x4C, 0x99, 0x26, 0x0F, 0x50, 0x54]);
    // Established timings: 640x480@60, 800x600@60, 1024x768@60.
    edid[35..38].copy_from_slice(&[0x21, 0x08, 0x00]);
    // Standard timings (@60 Hz): 1920x1080, 1680x1050, 1600x900, 1440x900,
    // 1280x1024, 1280x800, 1280x720, 1920x1200.
    edid[38..54].copy_from_slice(&[
        0xD1, 0xC0, 0xB3, 0x00, 0xA9, 0xC0, 0x95, 0x00, 0x81, 0x80, 0x81, 0x00, 0x81, 0xC0, 0xD1,
        0x00,
    ]);
    // DTD 1 (preferred): 1920x1080 @ 60.00 Hz (148.50 MHz pixel clock).
    edid[54..72].copy_from_slice(&[
        0x02, 0x3A, 0x80, 0x18, 0x71, 0x38, 0x2D, 0x40, 0x58, 0x2C, 0x45, 0x00, 0x13, 0x2B, 0x21,
        0x00, 0x00, 0x1E,
    ]);
    // Descriptor 2: Display Range Limits (24-165 Hz, 15-255 kHz, 600 MHz max clock).
    edid[72..90].copy_from_slice(&[
        0x00, 0x00, 0x00, 0xFD, 0x00, 24, 165, 15, 255, 60, 0x00, 0x0A, 0x20, 0x20, 0x20, 0x20,
        0x20, 0x20,
    ]);
    // Descriptor 3: Monitor Name (`Pico Visual X`).
    write_edid_text_descriptor(&mut edid[90..108], 0xFC, &virtual_display_model_name(virtual_num));
    // Descriptor 4: Monitor Serial (`PV-X`).
    write_edid_text_descriptor(&mut edid[108..126], 0xFF, &format!("PV-{virtual_num}"));
    edid[126] = 0; // extension count
    let sum: u8 = edid[..127].iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    edid[127] = 0u8.wrapping_sub(sum);
    edid
}

fn is_vkms_drm_card(card_dir: &Path) -> bool {
    if let Ok(target) = std::fs::read_link(card_dir.join("device")) {
        let s = target.to_string_lossy();
        if s.ends_with("/faux/pico") || s.contains("/vkms") {
            return true;
        }
    }
    std::fs::read_to_string(card_dir.join("device").join("uevent")).is_ok_and(|uevent| {
        uevent.lines().any(|line| {
            line == "DRIVER=vkms" || line == "MODALIAS=platform:vkms"
        })
    })
}

pub(in crate::desktop::virtual_display) fn apply_virtual_edids_at(
    drm_dir: &Path,
    debugfs_dri_dir: &Path,
) -> usize {
    let Ok(entries) = std::fs::read_dir(drm_dir) else {
        return 0;
    };
    let mut updated = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some((card_name, conn_name)) = name.split_once("-Virtual-") else {
            continue;
        };
        let Some(card_num) = card_name.strip_prefix("card") else {
            continue;
        };
        let Ok(vnum) = conn_name.parse::<usize>() else {
            continue;
        };
        if vnum == 0 || !is_vkms_drm_card(&drm_dir.join(card_name)) {
            continue;
        }
        let override_path = debugfs_dri_dir
            .join(card_num)
            .join(format!("Virtual-{vnum}"))
            .join("edid_override");
        if override_path.exists() {
            let edid = build_virtual_edid(vnum);
            if std::fs::write(&override_path, edid).is_ok() {
                updated += 1;
            }
        }
    }
    updated
}

fn apply_virtual_edids() {
    if unsafe { libc::geteuid() } != 0 {
        return;
    }
    let _ = apply_virtual_edids_at(Path::new(DRM_CLASS_DIR), Path::new(DEBUGFS_DRI_DIR));
}

fn pkexec_uid_from_env() -> Option<u32> {
    std::env::var("PKEXEC_UID")
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
}

fn lookup_group_gid(name: &str) -> Option<u32> {
    let c_name = CString::new(name).ok()?;
    let grp = unsafe { libc::getgrnam(c_name.as_ptr()) };
    if grp.is_null() {
        None
    } else {
        Some(unsafe { (*grp).gr_gid })
    }
}

pub(super) fn load_vkms_module() -> Result<()> {
    if Path::new(VKMS_MODULE_DIR).exists() {
        return Ok(());
    }
    let first = Command::new("modprobe")
        .args(["vkms", "create_default_dev=0"])
        .status();
    if !matches!(first, Ok(st) if st.success()) {
        let fallback = Command::new("modprobe")
            .arg("vkms")
            .status()
            .context("running modprobe vkms")?;
        ensure!(fallback.success(), "modprobe vkms failed ({fallback})");
    }
    for _ in 0..20 {
        if Path::new(VKMS_CONFIGFS_ROOT).exists() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

pub(in crate::desktop::virtual_display) fn next_disconnected_connector(
    connectors_dir: &Path,
) -> Option<(usize, PathBuf)> {
    let mut candidates: Vec<(usize, PathBuf)> = std::fs::read_dir(connectors_dir)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            let idx = name.strip_prefix("conn")?.parse::<usize>().ok()?;
            Some((idx, entry.path().join("status")))
        })
        .collect();
    candidates.sort_by_key(|(idx, _)| *idx);
    candidates.into_iter().find_map(|(idx, status_path)| {
        let status = std::fs::read_to_string(&status_path).ok()?;
        (status.trim() == "2").then_some((idx, status_path))
    })
}

pub(super) fn next_disconnected_connector_needs_privilege() -> bool {
    let Some((_, path)) = next_disconnected_connector(Path::new(VKMS_CONNECTORS_DIR)) else {
        return false;
    };
    let Ok(cstr) = CString::new(path.as_os_str().as_encoded_bytes()) else {
        return true;
    };
    unsafe { libc::access(cstr.as_ptr(), libc::W_OK) != 0 }
}

pub(in crate::desktop::virtual_display) fn apply_connector_permissions(
    connectors_dir: &Path,
    owner_uid: Option<u32>,
    group_name: Option<&str>,
) -> Result<()> {
    let gid = group_name.and_then(lookup_group_gid);
    let mode = if gid.is_some() { 0o664 } else { 0o644 };
    let is_root = unsafe { libc::geteuid() } == 0;
    let Ok(entries) = std::fs::read_dir(connectors_dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.starts_with("conn") {
            continue;
        }
        let status_path = entry.path().join("status");
        if !status_path.exists() {
            continue;
        }
        if owner_uid.is_some() || gid.is_some() {
            let Ok(c_path) = CString::new(status_path.as_os_str().as_encoded_bytes()) else {
                continue;
            };
            let uid = owner_uid.unwrap_or(u32::MAX);
            let target_gid = gid.unwrap_or(u32::MAX);
            let rc = unsafe { libc::chown(c_path.as_ptr(), uid, target_gid) };
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                if is_root {
                    return Err(err).with_context(|| {
                        format!("chown {} failed", status_path.display())
                    });
                }
            }
        }
        let perms = std::fs::Permissions::from_mode(mode);
        if let Err(err) = std::fs::set_permissions(&status_path, perms)
            && is_root
        {
            return Err(err)
                .with_context(|| format!("chmod {mode:o} {} failed", status_path.display()));
        }
    }
    Ok(())
}

fn any_drm_virtual_present(drm_dir: &Path, virtual_num: usize) -> bool {
    let suffix = format!("-Virtual-{virtual_num}");
    let Ok(entries) = std::fs::read_dir(drm_dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let fname = entry.file_name();
        fname
            .to_str()
            .is_some_and(|s| s.ends_with(&suffix) && entry.path().join("status").exists())
    })
}

fn any_connector_connected(connectors_dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(connectors_dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else {
            return false;
        };
        if !name.starts_with("conn") {
            return false;
        }
        std::fs::read_to_string(entry.path().join("status"))
            .is_ok_and(|s| s.trim() == "1")
    })
}

fn link_configfs(target: &Path, link_dir: &Path, name: &str) -> Result<()> {
    std::fs::create_dir_all(link_dir)
        .with_context(|| format!("creating {}", link_dir.display()))?;
    let link_path = link_dir.join(name);
    if !link_path.exists() {
        symlink(target, &link_path).with_context(|| {
            format!("symlinking {} -> {}", link_path.display(), target.display())
        })?;
    }
    Ok(())
}

pub(in crate::desktop::virtual_display) fn init_vkms_device_at(
    vkms_root: &Path,
    drm_dir: &Path,
    connector_count: usize,
    connect_first: bool,
    owner_uid: Option<u32>,
    group_name: Option<&str>,
) -> Result<()> {
    let count = connector_count.clamp(1, 31);
    let dev = vkms_root.join("pico");
    let connectors_dir = dev.join("connectors");
    if dev.exists() {
        apply_connector_permissions(&connectors_dir, owner_uid, group_name)?;
        if connect_first
            && !any_connector_connected(&connectors_dir)
            && let Some((_, status_path)) = next_disconnected_connector(&connectors_dir)
        {
            std::fs::write(&status_path, "1\n")
                .with_context(|| format!("writing {}", status_path.display()))?;
        }
        return Ok(());
    }

    std::fs::create_dir_all(&dev).with_context(|| format!("creating {}", dev.display()))?;
    let mut activated = false;
    for i in 0..count {
        let n = i + 1;
        let status = if connect_first && !activated && !any_drm_virtual_present(drm_dir, n) {
            activated = true;
            "1\n"
        } else {
            "2\n"
        };

        let crtc_name = format!("crtc{i}");
        let crtc_dir = dev.join("crtcs").join(&crtc_name);
        std::fs::create_dir_all(&crtc_dir)
            .with_context(|| format!("creating {}", crtc_dir.display()))?;

        let primary_dir = dev.join("planes").join(format!("primary{i}"));
        std::fs::create_dir_all(&primary_dir)
            .with_context(|| format!("creating {}", primary_dir.display()))?;
        std::fs::write(primary_dir.join("type"), "1\n")
            .with_context(|| format!("writing primary{i}/type"))?;
        link_configfs(&crtc_dir, &primary_dir.join("possible_crtcs"), &crtc_name)?;

        let cursor_dir = dev.join("planes").join(format!("cursor{i}"));
        std::fs::create_dir_all(&cursor_dir)
            .with_context(|| format!("creating {}", cursor_dir.display()))?;
        std::fs::write(cursor_dir.join("type"), "2\n")
            .with_context(|| format!("writing cursor{i}/type"))?;
        link_configfs(&crtc_dir, &cursor_dir.join("possible_crtcs"), &crtc_name)?;

        let enc_name = format!("enc{i}");
        let enc_dir = dev.join("encoders").join(&enc_name);
        std::fs::create_dir_all(&enc_dir)
            .with_context(|| format!("creating {}", enc_dir.display()))?;
        link_configfs(&crtc_dir, &enc_dir.join("possible_crtcs"), &crtc_name)?;

        let conn_dir = connectors_dir.join(format!("conn{i}"));
        std::fs::create_dir_all(&conn_dir)
            .with_context(|| format!("creating {}", conn_dir.display()))?;
        std::fs::write(conn_dir.join("status"), status)
            .with_context(|| format!("writing conn{i}/status"))?;
        link_configfs(&enc_dir, &conn_dir.join("possible_encoders"), &enc_name)?;
    }

    apply_connector_permissions(&connectors_dir, owner_uid, group_name)?;
    std::fs::write(dev.join("enabled"), "1\n").with_context(|| "enabling VKMS device pico")?;
    Ok(())
}

pub(in crate::desktop::virtual_display) fn set_connector_status_at(
    connectors_dir: &Path,
    idx: usize,
    connected: bool,
) -> Result<()> {
    ensure!(idx < 31, "invalid VKMS connector index: {idx}");
    let status_path = connectors_dir.join(format!("conn{idx}")).join("status");
    let val = if connected { "1\n" } else { "2\n" };
    std::fs::write(&status_path, val)
        .with_context(|| format!("writing {} to {}", val.trim(), status_path.display()))?;
    Ok(())
}

pub(in crate::desktop::virtual_display) fn disconnect_all_connectors_at(
    connectors_dir: &Path,
) -> Result<usize> {
    let mut entries: Vec<(usize, PathBuf)> = match std::fs::read_dir(connectors_dir) {
        Ok(rd) => rd
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name();
                let name = name.to_str()?;
                let idx = name.strip_prefix("conn")?.parse::<usize>().ok()?;
                Some((idx, entry.path().join("status")))
            })
            .collect(),
        Err(_) => return Ok(0),
    };
    entries.sort_by_key(|(idx, _)| *idx);
    let mut disconnected = 0usize;
    for (_, status_path) in entries {
        let cur = std::fs::read_to_string(&status_path).unwrap_or_default();
        if cur.trim() != "2" {
            std::fs::write(&status_path, "2\n")
                .with_context(|| format!("disconnecting {}", status_path.display()))?;
            disconnected += 1;
        }
    }
    Ok(disconnected)
}

fn remove_children_in(dir: &Path, is_file_like: bool) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let res = if is_file_like {
            std::fs::remove_file(&path)
        } else {
            std::fs::remove_dir(&path)
        };
        let _ = res;
    }
}

fn clear_links_in_group(group_dir: &Path, link_subdir: &str) {
    let Ok(entries) = std::fs::read_dir(group_dir) else {
        return;
    };
    for entry in entries.flatten() {
        remove_children_in(&entry.path().join(link_subdir), true);
    }
}

pub(in crate::desktop::virtual_display) fn teardown_vkms_at(vkms_root: &Path) -> Result<()> {
    let Ok(entries) = std::fs::read_dir(vkms_root) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let dev = entry.path();
        if !dev.is_dir() {
            continue;
        }
        let enabled = dev.join("enabled");
        if enabled.exists() {
            let _ = std::fs::write(&enabled, "0\n");
        }
        clear_links_in_group(&dev.join("planes"), "possible_crtcs");
        clear_links_in_group(&dev.join("encoders"), "possible_crtcs");
        clear_links_in_group(&dev.join("connectors"), "possible_encoders");
        remove_children_in(&dev.join("connectors"), false);
        remove_children_in(&dev.join("encoders"), false);
        remove_children_in(&dev.join("planes"), false);
        remove_children_in(&dev.join("crtcs"), false);
        let _ = std::fs::remove_dir(&dev);
    }
    Ok(())
}

fn find_cli_binary() -> Result<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if exe.file_name().and_then(|s| s.to_str()) == Some("pico-connect-linux") {
            return Ok(exe);
        }
        if let Some(parent) = exe.parent() {
            let sibling = parent.join("pico-connect-linux");
            if sibling.is_file() {
                return Ok(sibling);
            }
        }
    }
    for candidate in ["/usr/bin/pico-connect-linux", "/usr/local/bin/pico-connect-linux"] {
        let path = Path::new(candidate);
        if path.is_file() {
            return Ok(path.to_path_buf());
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join("pico-connect-linux");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    bail!(
        "could not locate pico-connect-linux binary for privileged VKMS setup"
    )
}

pub(super) fn run_privileged_cli(args: &[String]) -> Result<()> {
    let cli = find_cli_binary()?;
    let status = Command::new("pkexec")
        .arg(&cli)
        .args(args)
        .status()
        .with_context(|| format!("running pkexec {} {}", cli.display(), args.join(" ")))?;
    ensure!(
        status.success(),
        "privileged VKMS command failed ({status}): {} {}",
        cli.display(),
        args.join(" ")
    );
    Ok(())
}

pub(super) fn vkms_init(
    connector_count: usize,
    connect_first: bool,
    owner_uid: Option<u32>,
    group_name: Option<&str>,
    if_supported: bool,
) -> Result<()> {
    load_vkms_module()?;
    if !Path::new(VKMS_CONFIGFS_ROOT).exists() {
        if if_supported {
            return Ok(());
        }
        bail!("/sys/kernel/config/vkms is unavailable (kernel lacks VKMS ConfigFS support)");
    }
    let effective_uid = owner_uid.or_else(pkexec_uid_from_env);
    init_vkms_device_at(
        Path::new(VKMS_CONFIGFS_ROOT),
        Path::new(DRM_CLASS_DIR),
        connector_count,
        connect_first,
        effective_uid,
        group_name,
    )?;
    apply_virtual_edids();
    Ok(())
}

pub(super) fn vkms_set_connector(
    idx: usize,
    connected: bool,
    owner_uid: Option<u32>,
) -> Result<()> {
    let connectors_dir = Path::new(VKMS_CONNECTORS_DIR);
    if connected {
        apply_virtual_edids();
    }
    set_connector_status_at(connectors_dir, idx, connected)?;
    if let Some(uid) = owner_uid.or_else(pkexec_uid_from_env) {
        let _ = apply_connector_permissions(connectors_dir, Some(uid), None);
    }
    Ok(())
}

pub(super) fn vkms_disconnect_all() -> Result<usize> {
    disconnect_all_connectors_at(Path::new(VKMS_CONNECTORS_DIR))
}

pub(super) fn vkms_teardown() -> Result<()> {
    teardown_vkms_at(Path::new(VKMS_CONFIGFS_ROOT))?;
    let _ = Command::new("modprobe").args(["-r", "vkms"]).status();
    Ok(())
}

pub(super) fn vkms_restart(
    connector_count: usize,
    owner_uid: Option<u32>,
    group_name: Option<&str>,
    if_supported: bool,
) -> Result<()> {
    let _ = disconnect_all_connectors_at(Path::new(VKMS_CONNECTORS_DIR));
    std::thread::sleep(Duration::from_millis(100));
    vkms_teardown()?;
    std::thread::sleep(Duration::from_millis(150));
    vkms_init(connector_count, false, owner_uid, group_name, if_supported)
}

pub(super) fn restart_vkms_privileged(connector_count: usize) -> Result<()> {
    let count = connector_count
        .max(DEFAULT_VKMS_CONNECTORS)
        .clamp(1, 31);
    for (name, enabled) in crate::desktop::niri::list_virtual_outputs() {
        if enabled {
            let _ = crate::desktop::niri::set_virtual_output_enabled(&name, false, 0, 0, 0, None);
        }
    }
    let euid = unsafe { libc::geteuid() };
    if euid == 0 {
        vkms_restart(count, None, None, false)
    } else {
        run_privileged_cli(&[
            "virtual-display".into(),
            "vkms-restart".into(),
            "--connectors".into(),
            count.to_string(),
            "--uid".into(),
            euid.to_string(),
        ])
    }
}
