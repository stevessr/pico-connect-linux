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
            EncoderBackend::Qsv => self.vendor == 0x8086,
            EncoderBackend::Vaapi => self.vendor != 0x10de,
            EncoderBackend::Software => false,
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

/// Encoder actually producing a video stream, not the compositor or a card
/// that happens to expose a utilization sensor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DesktopEncoderApi {
    Backend(EncoderBackend),
    VulkanVideo,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopEncoderDevice {
    pub api: DesktopEncoderApi,
    pub pci_id: Option<String>,
    pub label: Option<String>,
}

impl DesktopEncoderDevice {
    pub fn nvidia(&self) -> bool {
        matches!(self.api, DesktopEncoderApi::VulkanVideo | DesktopEncoderApi::Backend(EncoderBackend::Nvenc))
    }
}

/// Match preferences by PCI or render node, without creating a CUDA context.
/// resolve_gpu intentionally drops single-GPU overrides, which is unsafe here.
pub(crate) fn vulkan_device(uuid: &str) -> DesktopEncoderDevice {
    let gpu = encoder_gpus().into_iter().find(|g| g.vendor == 0x10de &&
        fs::read_to_string(format!("/proc/driver/nvidia/gpus/{}/information", g.id)).is_ok_and(|info|
            info.lines().any(|line| line.strip_prefix("GPU UUID:").is_some_and(|v| v.trim().eq_ignore_ascii_case(uuid)))));
    DesktopEncoderDevice {
        api: DesktopEncoderApi::VulkanVideo,
        pci_id: gpu.as_ref().map(|g| g.id.clone()),
        label: Some(gpu.map_or_else(|| uuid.to_owned(), |g| g.label)),
    }
}

pub(crate) fn desktop_encoder_device(backend: EncoderBackend, device: Option<&str>) -> DesktopEncoderDevice {
    let mut observed = DesktopEncoderDevice { api: DesktopEncoderApi::Backend(backend), pci_id: None, label: None };
    if matches!(backend, EncoderBackend::Auto | EncoderBackend::Software) { return observed; }
    let gpus = encoder_gpus();
    let mut compatible = gpus.iter().filter(|g| g.supports(backend));
    let gpu = match device {
        Some(id) => compatible.find(|gpu| {
            id == gpu.id || id == gpu.node || (backend == EncoderBackend::Nvenc && id.starts_with("GPU-")
                && fs::read_to_string(format!("/proc/driver/nvidia/gpus/{}/information", gpu.id)).is_ok_and(|info|
                    info.lines().any(|line| line.strip_prefix("GPU UUID:").is_some_and(|v| v.trim() == id))))
        }),
        // Never guess the default device on a multi-adapter system. VA-API's
        // implicit render node need not be the only locally enumerated device.
        None if backend == EncoderBackend::Nvenc => {
            let only = compatible.next();
            if compatible.next().is_none()
                && fs::read_dir("/proc/driver/nvidia/gpus").is_ok_and(|d| d.count() == 1) { only } else { None }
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
    if id.is_none() && backend != EncoderBackend::Qsv {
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
pub fn nearest_display_selection(output_name: &str) -> Option<EncoderSelection> {
    let gpu = display_gpu(output_name)?;
    Some(EncoderSelection {
        backend: gpu.preferred(),
        gpu: Some(gpu.id),
    })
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
}
