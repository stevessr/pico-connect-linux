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
pub(in crate::desktop::virtual_display) const DEFAULT_VKMS_CONNECTORS: usize = 8;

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
        Path::new("/sys/class/drm"),
        connector_count,
        connect_first,
        effective_uid,
        group_name,
    )
}

pub(super) fn vkms_set_connector(
    idx: usize,
    connected: bool,
    owner_uid: Option<u32>,
) -> Result<()> {
    let connectors_dir = Path::new(VKMS_CONNECTORS_DIR);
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
