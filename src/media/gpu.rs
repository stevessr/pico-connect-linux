//! Encoder selection is independent of the compositor's capture/render device.
use super::encoder::EncoderBackend;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct EncoderGpu {
    pub id: String,
    pub node: String,
    pub label: String,
    vendor: u16,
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
}
