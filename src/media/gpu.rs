//! Encoder selection is independent of the compositor's capture/render device.
use super::encoder::EncoderBackend;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// GPU routing policy across physical displays and VR.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EncoderRouting {
    /// Use one global encoder/GPU setting for all displays and VR unless overridden.
    #[default]
    Global,
    /// Route each physical display to the encoder GPU owning its connected DRM connector,
    /// while VR independently prefers its rendering/NVENC GPU.
    Nearest,
}

/// Explicit encoder backend + optional GPU selection for a display or VR stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncoderSelection {
    pub backend: EncoderBackend,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu: Option<String>,
}

impl EncoderSelection {
    pub fn new(backend: EncoderBackend, gpu: Option<String>) -> Self {
        Self { backend, gpu }
    }
}

#[derive(Clone, Debug)]
pub struct EncoderGpu {
    pub id: String,
    pub node: String,
    pub label: String,
    pub(super) vendor: u16,
}

impl EncoderGpu {
    pub fn supports(&self, backend: EncoderBackend) -> bool {
        match backend {
            EncoderBackend::Auto => true,
            EncoderBackend::Nvenc => self.vendor == 0x10de,
            EncoderBackend::Qsv | EncoderBackend::Vpl => self.vendor == 0x8086,
            EncoderBackend::Vaapi => self.vendor != 0x10de,
            EncoderBackend::Vulkan => true,
            EncoderBackend::Svt | EncoderBackend::Software => false,
        }
    }

    pub fn preferred(&self) -> EncoderBackend {
        match self.vendor {
            0x10de => EncoderBackend::Nvenc,
            0x8086 => EncoderBackend::Qsv,
            _ => EncoderBackend::Vaapi,
        }
    }
}

#[cfg(native_encoder_probe)]
pub(crate) fn vulkan_device_caps(pci_id: &str) -> Option<(u32, String)> {
    use std::ffi::{CStr, CString, c_char};
    unsafe extern "C" {
        fn pico_vulkan_formats(
            pci_id: *const c_char,
            uuid_out: *mut c_char,
            uuid_cap: usize,
        ) -> u32;
    }
    let id = CString::new(pci_id).ok()?;
    let mut uuid = [0 as c_char; 64];
    let mask = unsafe { pico_vulkan_formats(id.as_ptr(), uuid.as_mut_ptr(), uuid.len()) };
    if mask == 0 {
        return None;
    }
    let s = unsafe { CStr::from_ptr(uuid.as_ptr()) }.to_string_lossy();
    (!s.is_empty()).then(|| (mask, s.into_owned()))
}

#[cfg(not(native_encoder_probe))]
pub(crate) fn vulkan_device_caps(_pci_id: &str) -> Option<(u32, String)> {
    None
}

pub(crate) fn vulkan_device_uuid(pci_id: &str) -> Option<String> {
    vulkan_device_caps(pci_id).map(|(_, u)| u)
}

/// Encoder actually producing a video stream, not the compositor or a card
/// that happens to expose a utilization sensor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopEncoderDevice {
    pub backend: EncoderBackend,
    pub pci_id: Option<String>,
    pub label: Option<String>,
}

fn cached_pci_is_nvidia(pci_id: &str) -> bool {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some(&hit) = guard.get(pci_id)
    {
        return hit;
    }
    let is_nv = fs::read_to_string(format!("/sys/bus/pci/devices/{pci_id}/vendor"))
        .is_ok_and(|vendor| vendor.trim().eq_ignore_ascii_case("0x10de"));
    if let Ok(mut guard) = cache.lock() {
        guard.insert(pci_id.to_owned(), is_nv);
    }
    is_nv
}

impl DesktopEncoderDevice {
    /// True when the active encoder runs on an NVIDIA GPU (either `Nvenc` or `Vulkan` Video
    /// targeting an NVIDIA adapter, both of which drive NVENC hardware measured by NVML).
    pub fn is_nvidia(&self) -> bool {
        match self.backend {
            EncoderBackend::Nvenc => true,
            EncoderBackend::Vulkan => {
                if let Some(pci_id) = self.pci_id.as_deref()
                    && cached_pci_is_nvidia(pci_id)
                {
                    return true;
                }
                self.label.as_deref().is_some_and(|label| {
                    let lower = label.to_ascii_lowercase();
                    ["nvidia", "geforce", "rtx", "gtx", "quadro"]
                        .iter()
                        .any(|needle| lower.contains(needle))
                })
            }
            _ => false,
        }
    }
}

pub(crate) fn desktop_encoder_device(backend: EncoderBackend, device: Option<&str>) -> DesktopEncoderDevice {
    let mut observed = DesktopEncoderDevice { backend, pci_id: None, label: None };
    if matches!(
        backend,
        EncoderBackend::Auto | EncoderBackend::Software | EncoderBackend::Svt
    ) {
        return observed;
    }
    let gpus = encoder_gpus();
    let mut compatible = gpus.iter().filter(|g| g.supports(backend));
    let gpu = match device {
        Some(id) => compatible.find(|gpu| {
            id == gpu.id
                || id == gpu.node
                || (backend == EncoderBackend::Nvenc
                    && id.starts_with("GPU-")
                    && fs::read_to_string(format!("/proc/driver/nvidia/gpus/{}/information", gpu.id))
                        .is_ok_and(|info| {
                            info.lines().any(|line| {
                                line.strip_prefix("GPU UUID:").is_some_and(|v| v.trim() == id)
                            })
                        }))
                || (backend == EncoderBackend::Vulkan
                    && vulkan_device_uuid(&gpu.id).as_deref() == Some(id))
        }),
        // Never guess the default device on a multi-adapter system. VA-API's
        // implicit render node need not be the only locally enumerated device.
        None if backend == EncoderBackend::Nvenc => {
            let only = compatible.next();
            if compatible.next().is_none()
                && fs::read_dir("/proc/driver/nvidia/gpus").is_ok_and(|d| d.count() == 1) { only } else { None }
        }
        None if backend == EncoderBackend::Vulkan => {
            let only = compatible.next();
            if compatible.next().is_none() { only } else { None }
        }
        None => None,
    };
    if let Some(gpu) = gpu {
        observed.pci_id = Some(gpu.id.clone());
        observed.label = Some(gpu.label.clone());
    } else if let Some(node) = device.filter(|v| v.starts_with("/dev/dri/renderD")) {
        observed.label = Some(node.to_owned());
    }
    observed
}

pub fn encoder_gpus() -> Vec<EncoderGpu> {
    let mut gpus = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/class/drm") else {
        return gpus;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("renderD") {
            continue;
        }
        let node = format!("/dev/dri/{name}");
        if !std::path::Path::new(&node).exists() {
            continue;
        }
        let Ok(device) = entry.path().join("device").canonicalize() else {
            continue;
        };
        let Ok(vendor) = fs::read_to_string(device.join("vendor")) else {
            continue;
        };
        let Ok(vendor) = u16::from_str_radix(vendor.trim().trim_start_matches("0x"), 16) else {
            continue;
        };
        let Some(id) = device.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let brand = match vendor {
            0x8086 => "Intel",
            0x10de => "NVIDIA",
            0x1002 => "AMD",
            _ => "GPU",
        };
        let label = format!(
            "{brand} · {name} · {}",
            id.strip_prefix("0000:").unwrap_or(id)
        );
        gpus.push(EncoderGpu {
            id: id.into(),
            node,
            label,
            vendor,
        });
    }
    gpus.sort_by(|a, b| a.id.cmp(&b.id));
    gpus
}

/// Resolve saved PCI addresses afresh at service start. No selection preserves the
/// existing automatic fast paths. A device override requires a device-aware encoder.
pub fn resolve_gpu(
    backend: EncoderBackend,
    id: Option<&str>,
) -> anyhow::Result<(EncoderBackend, Option<String>)> {
    if backend == EncoderBackend::Vulkan {
        let gpus = encoder_gpus();
        let (gpu, uuid) = match id {
            Some(id) => {
                let gpu = gpus
                    .iter()
                    .find(|g| id == g.id || id == g.node)
                    .ok_or_else(|| anyhow::anyhow!("Encoder GPU not found: {id}"))?;
                let uuid = vulkan_device_uuid(&gpu.id);
                #[cfg(native_encoder_probe)]
                if uuid.is_none() {
                    anyhow::bail!("{} does not expose Vulkan Video encode", gpu.label);
                }
                (gpu, uuid)
            }
            None => gpus
                .iter()
                .filter_map(|g| vulkan_device_caps(&g.id).map(|(mask, u)| (g, mask, u)))
                .max_by_key(|(g, mask, _)| (mask.count_ones(), usize::from(g.vendor != 0x8086)))
                .map(|(g, _, u)| (g, Some(u)))
                .ok_or_else(|| anyhow::anyhow!("No GPU with Vulkan Video encode found"))?,
        };
        tracing::info!(gpu = %gpu.label, ?backend, device = ?uuid, "Selected video encoder GPU");
        return Ok((EncoderBackend::Vulkan, uuid));
    }
    if id.is_none()
        && !matches!(backend, EncoderBackend::Qsv | EncoderBackend::Vpl)
    {
        return Ok((backend, None));
    }
    let gpus = encoder_gpus();
    let gpu = gpus
        .iter()
        .find(|gpu| match id {
            Some(id) => id == gpu.id || id == gpu.node,
            None => gpu.supports(backend),
        })
        .ok_or_else(|| anyhow::anyhow!("Encoder GPU not found: {}", id.unwrap_or("Intel QSV")))?;
    anyhow::ensure!(
        gpu.supports(backend),
        "{} is incompatible with {backend:?}",
        gpu.label
    );
    let backend = if backend == EncoderBackend::Auto {
        gpu.preferred()
    } else {
        backend
    };
    let device = if backend != EncoderBackend::Nvenc {
        Some(gpu.node.clone())
    } else if gpus.iter().filter(|g| g.supports(backend)).count() == 1
        && fs::read_dir("/proc/driver/nvidia/gpus").is_ok_and(|d| d.count() == 1)
    {
        // Only one CUDA adapter: keep native DMA-BUF and driver NVENC available.
        None
    } else {
        let info = fs::read_to_string(format!("/proc/driver/nvidia/gpus/{}/information", gpu.id))?;
        let uuid = info
            .lines()
            .find_map(|line| line.strip_prefix("GPU UUID:"))
            .map(str::trim)
            .filter(|s| s.starts_with("GPU-"))
            .ok_or_else(|| anyhow::anyhow!("Missing NVIDIA UUID for {}", gpu.id))?;
        Some(uuid.to_owned())
    };
    tracing::info!(gpu = %gpu.label, ?backend, ?device, "Selected video encoder GPU");
    Ok((backend, device))
}

/// Resolve an explicit [`EncoderSelection`] to `(EncoderBackend, Option<device>)`.
pub fn resolve_selection(
    selection: &EncoderSelection,
) -> anyhow::Result<(EncoderBackend, Option<String>)> {
    resolve_gpu(selection.backend, selection.gpu.as_deref())
}

/// Find the GPU owning a physically connected DRM display output (`DP-1`, `HDMI-A-1`, `eDP-1`).
pub fn display_gpu(output_name: &str) -> Option<EncoderGpu> {
    let trimmed = output_name.trim();
    if trimmed.is_empty() {
        return None;
    }
    let gpus = encoder_gpus();
    display_gpu_in_drm_root(Path::new("/sys/class/drm"), trimmed, &gpus)
}

/// Return the nearest smart encoder selection (`gpu.preferred()`) for a connected physical display.
/// Cached for 30 s to avoid probing `/sys/class/drm` and Vulkan on every 1 Hz adaptation tick.
pub fn nearest_display_selection(output_name: &str) -> Option<EncoderSelection> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    static CACHE: OnceLock<Mutex<HashMap<String, (Instant, Option<EncoderSelection>)>>> =
        OnceLock::new();
    const TTL: Duration = Duration::from_secs(30);
    let trimmed = output_name.trim();
    if trimmed.is_empty() {
        return None;
    }
    let cache = CACHE.get_or_init(Default::default);
    let now = Instant::now();
    if let Ok(guard) = cache.lock()
        && let Some((at, sel)) = guard.get(trimmed)
        && now.saturating_duration_since(*at) < TTL
    {
        return sel.clone();
    }
    let sel = display_gpu(trimmed).map(|gpu| EncoderSelection {
        backend: gpu.preferred(),
        gpu: Some(gpu.id),
    });
    if let Ok(mut guard) = cache.lock() {
        if guard.len() > 32 {
            guard.retain(|_, (at, _)| now.saturating_duration_since(*at) < TTL);
        }
        guard.insert(trimmed.to_string(), (now, sel.clone()));
    }
    sel
}

/// Detect the GPU currently used by the active Wayland compositor via `SO_PEERCRED` on
/// `$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY` and `/proc/<pid>/fd`.
#[cfg(target_os = "linux")]
pub fn compositor_render_gpu() -> Option<EncoderGpu> {
    use std::os::unix::io::AsRawFd;
    use std::os::unix::net::UnixStream;
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    let display = std::env::var_os("WAYLAND_DISPLAY")?;
    let sock_path = Path::new(&runtime_dir).join(display);
    let stream = UnixStream::connect(&sock_path).ok()?;
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast::<libc::c_void>(),
            &mut len,
        )
    };
    if rc != 0 || cred.pid <= 0 {
        return None;
    }
    let fd_dir = format!("/proc/{}/fd", cred.pid);
    let entries = fs::read_dir(fd_dir).ok()?;
    let gpus = encoder_gpus();
    let mut found: Vec<String> = Vec::new();
    for entry in entries.flatten() {
        let Ok(target) = fs::read_link(entry.path()) else {
            continue;
        };
        let Some(s) = target.to_str() else { continue };
        if s.starts_with("/dev/dri/renderD") && !found.iter().any(|x| x == s) {
            found.push(s.to_owned());
        }
    }
    // Prefer discrete NVIDIA render node if compositor holds both (e.g. niri on RTX 4070m).
    found
        .into_iter()
        .filter_map(|node| gpus.iter().find(|g| g.node == node).cloned())
        .max_by_key(|g| usize::from(g.vendor == 0x10de))
}

#[cfg(not(target_os = "linux"))]
pub fn compositor_render_gpu() -> Option<EncoderGpu> {
    None
}

fn smart_desktop_selection_from_gpus(
    compositor_gpu: Option<EncoderGpu>,
    display_gpu: Option<EncoderGpu>,
    prefer_vpl: bool,
) -> Option<EncoderSelection> {
    let gpu = compositor_gpu.or(display_gpu)?;
    let backend = match gpu.vendor {
        0x10de => EncoderBackend::Nvenc,
        0x8086 if prefer_vpl => EncoderBackend::Vpl,
        0x8086 => EncoderBackend::Qsv,
        _ => EncoderBackend::Vaapi,
    };
    Some(EncoderSelection {
        backend,
        gpu: Some(gpu.id),
    })
}

/// Prefer the active Wayland compositor's render GPU (zero-PCIe copy on hybrid laptops where
/// e.g. `niri` renders on RTX 4070m while `eDP-1` is wired to Intel iGPU); fall back to the
/// physical connector owner. On Intel, prefers in-process oneVPL when built.
pub fn smart_desktop_selection(output_name: &str) -> Option<EncoderSelection> {
    let prefer_vpl = cfg!(native_vpl) && std::env::var_os("PICO_PREFER_VPL").is_none_or(|v| v != "0");
    smart_desktop_selection_from_gpus(compositor_render_gpu(), display_gpu(output_name), prefer_vpl)
}

fn display_gpu_in_drm_root(
    drm_root: &Path,
    output_name: &str,
    gpus: &[EncoderGpu],
) -> Option<EncoderGpu> {
    let suffix = format!("-{output_name}");
    let entries = fs::read_dir(drm_root).ok()?;
    let mut matches: Vec<PathBuf> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            if name.starts_with("card") && name.ends_with(&suffix) {
                Some(entry.path())
            } else {
                None
            }
        })
        .collect();
    matches.sort();

    for conn_path in matches {
        let Ok(status) = fs::read_to_string(conn_path.join("status")) else {
            continue;
        };
        if status.trim() != "connected" {
            continue;
        }
        let pci_id = fs::canonicalize(conn_path.join("device"))
            .ok()
            .or_else(|| {
                let conn_name = conn_path.file_name()?.to_str()?;
                let (card_name, _) = conn_name.split_once('-')?;
                fs::canonicalize(drm_root.join(card_name).join("device")).ok()
            })
            .and_then(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_owned));
        let Some(pci_id) = pci_id else {
            continue;
        };
        if let Some(gpu) = gpus.iter().find(|g| g.id == pci_id) {
            return Some(gpu.clone());
        }
    }
    None
}

/// Count VDBOX (`vcs*`) engines on an Intel DRM render node (`/dev/dri/renderD*`).
pub fn intel_vcs_engines(node: &str) -> usize {
    let resolved = fs::canonicalize(node).unwrap_or_else(|_| PathBuf::from(node));
    let Some(render_name) = resolved.file_name().and_then(|n| n.to_str()) else {
        return 0;
    };
    if !render_name.starts_with("renderD") {
        return 0;
    }
    intel_vcs_engines_in_drm_root(Path::new("/sys/class/drm"), render_name)
}

fn intel_vcs_engines_in_drm_root(drm_root: &Path, render_name: &str) -> usize {
    let device_dir = drm_root.join(render_name).join("device");
    let Ok(vendor) = fs::read_to_string(device_dir.join("vendor")) else {
        return 0;
    };
    let Ok(vendor) = u16::from_str_radix(vendor.trim().trim_start_matches("0x"), 16) else {
        return 0;
    };
    if vendor != 0x8086 {
        return 0;
    }
    let Ok(entries) = fs::read_dir(device_dir.join("drm")) else {
        return 0;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with("card") {
            continue;
        }
        let Ok(engines) = fs::read_dir(entry.path().join("engine")) else {
            continue;
        };
        let count = engines
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("vcs"))
            .count();
        if count > 0 {
            return count;
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_vendor_constrains_backends() {
        for (vendor, expected) in [
            (0x8086, EncoderBackend::Qsv),
            (0x10de, EncoderBackend::Nvenc),
            (0x1002, EncoderBackend::Vaapi),
        ] {
            let gpu = EncoderGpu {
                id: String::new(),
                node: String::new(),
                label: String::new(),
                vendor,
            };
            assert_eq!(gpu.preferred(), expected);
            assert!(gpu.supports(expected));
            assert!(gpu.supports(EncoderBackend::Auto));
            assert_eq!(gpu.supports(EncoderBackend::Vaapi), vendor != 0x10de);
            assert_eq!(gpu.supports(EncoderBackend::Qsv), vendor == 0x8086);
            assert_eq!(gpu.supports(EncoderBackend::Nvenc), vendor == 0x10de);
            assert!(!gpu.supports(EncoderBackend::Software));
        }
    }

    #[test]
    fn unset_gpu_keeps_auto_and_missing_gpu_is_not_silently_replaced() {
        assert_eq!(
            resolve_gpu(EncoderBackend::Auto, None).unwrap(),
            (EncoderBackend::Auto, None)
        );
        assert!(resolve_gpu(EncoderBackend::Auto, Some("missing-gpu")).is_err());
    }

    #[test]
    fn counts_intel_vcs_engines_from_drm_sysfs_layout() {
        let root = std::env::temp_dir().join(format!(
            "pico-drm-vcs-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let card = root.join("renderD128/device/drm/card1/engine");
        fs::create_dir_all(&card).unwrap();
        assert_eq!(intel_vcs_engines_in_drm_root(&root, "renderD128"), 0);
        assert_eq!(intel_vcs_engines_in_drm_root(&root, "missing"), 0);

        fs::write(root.join("renderD128/device/vendor"), "0x10de\n").unwrap();
        for eng in ["rcs0", "vcs0", "vcs1", "vecs0"] {
            fs::create_dir_all(card.join(eng)).unwrap();
        }
        assert_eq!(intel_vcs_engines_in_drm_root(&root, "renderD128"), 0);

        fs::write(root.join("renderD128/device/vendor"), "0x8086\n").unwrap();
        assert_eq!(intel_vcs_engines_in_drm_root(&root, "renderD128"), 2);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn maps_connected_drm_connectors_to_physical_encoder_gpu() {
        let root = std::env::temp_dir().join(format!(
            "pico-drm-conn-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let nvidia_pci = root.join("pci/0000:01:00.0");
        let intel_pci = root.join("pci/0000:00:02.0");
        fs::create_dir_all(&nvidia_pci).unwrap();
        fs::create_dir_all(&intel_pci).unwrap();

        let drm = root.join("drm");
        fs::create_dir_all(drm.join("card0")).unwrap();
        fs::create_dir_all(drm.join("card1")).unwrap();
        std::os::unix::fs::symlink(&nvidia_pci, drm.join("card0/device")).unwrap();
        std::os::unix::fs::symlink(&intel_pci, drm.join("card1/device")).unwrap();

        for (conn, status, link_dev) in [
            ("card0-DP-1", "connected\n", true),
            ("card0-HDMI-A-1", "connected\n", false), // falls back to card0/device
            ("card0-eDP-2", "disconnected\n", true),
            ("card1-eDP-1", "connected\n", true),
        ] {
            let dir = drm.join(conn);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("status"), status).unwrap();
            if link_dev {
                let target = if conn.starts_with("card0") {
                    &nvidia_pci
                } else {
                    &intel_pci
                };
                std::os::unix::fs::symlink(target, dir.join("device")).unwrap();
            }
        }

        let gpus = vec![
            EncoderGpu {
                id: "0000:00:02.0".into(),
                node: "/dev/dri/renderD128".into(),
                label: "Intel".into(),
                vendor: 0x8086,
            },
            EncoderGpu {
                id: "0000:01:00.0".into(),
                node: "/dev/dri/renderD129".into(),
                label: "NVIDIA".into(),
                vendor: 0x10de,
            },
        ];

        assert_eq!(
            display_gpu_in_drm_root(&drm, "DP-1", &gpus).unwrap().preferred(),
            EncoderBackend::Nvenc
        );
        assert_eq!(
            display_gpu_in_drm_root(&drm, "HDMI-A-1", &gpus).unwrap().id,
            "0000:01:00.0"
        );
        assert_eq!(
            display_gpu_in_drm_root(&drm, "eDP-1", &gpus).unwrap().preferred(),
            EncoderBackend::Qsv
        );
        assert!(display_gpu_in_drm_root(&drm, "eDP-2", &gpus).is_none());
        assert!(display_gpu_in_drm_root(&drm, "virtual-1", &gpus).is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn smart_desktop_selection_prefers_compositor_gpu_and_vpl() {
        let intel = EncoderGpu {
            id: "0000:00:02.0".into(),
            node: "/dev/dri/renderD128".into(),
            label: "Intel".into(),
            vendor: 0x8086,
        };
        let nvidia = EncoderGpu {
            id: "0000:01:00.0".into(),
            node: "/dev/dri/renderD129".into(),
            label: "NVIDIA".into(),
            vendor: 0x10de,
        };
        // Hybrid: eDP-1 on Intel, compositor on NVIDIA -> pick NVIDIA NVENC (0 PCIe copy).
        let sel = smart_desktop_selection_from_gpus(Some(nvidia.clone()), Some(intel.clone()), true).unwrap();
        assert_eq!((sel.backend, sel.gpu.as_deref()), (EncoderBackend::Nvenc, Some("0000:01:00.0")));
        // Fallback to display GPU when compositor GPU unknown -> Intel VPL or QSV.
        let sel_vpl = smart_desktop_selection_from_gpus(None, Some(intel.clone()), true).unwrap();
        assert_eq!(sel_vpl.backend, EncoderBackend::Vpl);
        let sel_qsv = smart_desktop_selection_from_gpus(None, Some(intel), false).unwrap();
        assert_eq!(sel_qsv.backend, EncoderBackend::Qsv);
        assert!(smart_desktop_selection_from_gpus(None, None, true).is_none());
        // Smoke check on current host.
        let _ = compositor_render_gpu();
    }

    #[test]
    fn desktop_encoder_device_is_nvidia_covers_vulkan_video() {
        let nv_enc = DesktopEncoderDevice {
            backend: EncoderBackend::Nvenc,
            pci_id: None,
            label: None,
        };
        assert!(nv_enc.is_nvidia());

        let nv_vk = DesktopEncoderDevice {
            backend: EncoderBackend::Vulkan,
            pci_id: None,
            label: Some("NVIDIA GeForce RTX 4070 Laptop GPU".into()),
        };
        assert!(nv_vk.is_nvidia());

        let intel_vk = DesktopEncoderDevice {
            backend: EncoderBackend::Vulkan,
            pci_id: None,
            label: Some("Intel(R) UHD Graphics (ADL-S GT1)".into()),
        };
        assert!(!intel_vk.is_nvidia());

        for backend in [EncoderBackend::Qsv, EncoderBackend::Vpl, EncoderBackend::Vaapi] {
            assert!(!DesktopEncoderDevice {
                backend,
                pci_id: None,
                label: Some("NVIDIA GeForce RTX 4070 Laptop GPU".into()),
            }.is_nvidia());
        }
    }
}
