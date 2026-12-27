//! Per-device native encoder inventory. Only the explicit benchmark encodes test frames.
use super::encoder::{EncoderBackend, VideoEncoderConfig, build_ffmpeg_encoder_args};
use super::gpu::{EncoderGpu, encoder_gpus, resolve_gpu};
use crate::proto::ps_rpc::video_codec_config::VideoCodecType;
use futures_util::{StreamExt, stream};
use std::{process::Stdio, time::Duration};
use tokio::time::timeout;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub codec: VideoCodecType,
    pub ten_bit: bool,
}

impl Format {
    pub const ALL: [Self; 4] = [
        Self {
            codec: VideoCodecType::KH264,
            ten_bit: false,
        },
        Self {
            codec: VideoCodecType::KH265,
            ten_bit: false,
        },
        Self {
            codec: VideoCodecType::KH265,
            ten_bit: true,
        },
        Self {
            codec: VideoCodecType::KAv1,
            ten_bit: false,
        },
    ];
}

#[derive(Clone, Debug)]
pub struct EncoderChoice {
    pub backend: EncoderBackend,
    pub formats: Vec<Format>,
}

#[derive(Clone, Debug)]
pub struct DeviceChoices {
    pub id: Option<String>,
    pub label: String,
    pub encoders: Vec<EncoderChoice>,
    /// Separate from codec support: only the desktop NV12 compute pipeline.
    pub desktop_vulkan: Option<bool>,
}

/// A fixed synthetic workload for comparing the FFmpeg paths. No desktop
/// pixels, headset traffic or temporary files. Includes process startup.
pub async fn benchmark(
    backend: EncoderBackend,
    id: Option<&str>,
    format: Format,
    mut cancel: tokio::sync::oneshot::Receiver<()>,
) -> anyhow::Result<f64> {
    use tokio::io::AsyncReadExt;
    anyhow::ensure!(backend != EncoderBackend::Auto, "select a concrete encoder");
    let (_, device) = resolve_gpu(backend, id)?;
    let cfg = VideoEncoderConfig {
        width: 1920,
        height: 1080,
        fps: 60,
        gop: 60,
        bitrate_kbps: 20_000,
        codec: format.codec,
        bit_depth_10: format.ten_bit,
        backend,
        device,
        ..Default::default()
    };
    let (name, pre, post) = build_ffmpeg_encoder_args(&cfg, backend, None);
    let mut cmd = cfg.ffmpeg_command();
    cmd.kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .args([
            "-nostdin",
            "-v",
            "error",
            "-nostats",
            "-progress",
            "pipe:2",
            "-stats_period",
            "60",
            "-filter_threads",
            "1",
        ])
        .args(pre)
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=1920x1080:rate=60",
            "-frames:v",
            "120",
            "-threads",
            "2",
        ])
        .args(post);
    let start = std::time::Instant::now();
    let mut child = cmd.spawn()?;
    let mut stderr = child.stderr.take().unwrap();
    let mut progress = String::new();
    let outcome = tokio::select! {
        biased;
        _ = &mut cancel => None,
        _ = tokio::time::sleep(Duration::from_secs(20)) => None,
        result = async {
            let (exit, read) = tokio::try_join!(child.wait(), stderr.read_to_string(&mut progress))?;
            Ok::<_, std::io::Error>((exit, read))
        } => Some(result?),
    };
    let Some((status, _)) = outcome else {
        let _ = child.kill().await;
        anyhow::bail!("benchmark stopped or timed out");
    };
    let elapsed = start.elapsed().as_secs_f64();
    anyhow::ensure!(
        status.success()
            && progress.lines().any(|line| line == "frame=120")
            && progress.lines().any(|line| line == "progress=end"),
        "{name} did not finish: {}",
        progress.chars().take(240).collect::<String>()
    );
    Ok(120.0 / elapsed)
}

// One native query returns all four format bits, in Format::ALL order.
fn choice(backend: EncoderBackend, mask: u32) -> Option<EncoderChoice> {
    let formats: Vec<_> = Format::ALL
        .into_iter()
        .enumerate()
        .filter_map(|(i, f)| (mask & (1 << i) != 0).then_some(f))
        .collect();
    (!formats.is_empty()).then_some(EncoderChoice { backend, formats })
}

#[cfg(native_encoder_probe)]
fn native_choices(gpu: Option<&EncoderGpu>) -> Vec<EncoderChoice> {
    use std::ffi::{CString, c_char};
    unsafe extern "C" {
        fn pico_nvenc_formats(pci_id: *const c_char) -> u32;
        fn pico_va_formats(node: *const c_char, qsv: *mut u32) -> u32;
        #[cfg(native_vpl)]
        fn pico_vpl_formats(node: *const c_char) -> u32;
        fn pico_vulkan_formats(
            pci_id: *const c_char,
            uuid_out: *mut c_char,
            uuid_cap: usize,
        ) -> u32;
        #[cfg(native_svt_hevc)]
        fn pico_svt_hevc_formats() -> u32;
        fn pico_svt_av1_formats() -> u32;
        fn pico_software_formats() -> u32;
    }

    let Some(gpu) = gpu else {
        let mut svt_mask = unsafe { pico_svt_av1_formats() };
        #[cfg(native_svt_hevc)]
        {
            svt_mask |= unsafe { pico_svt_hevc_formats() };
        }
        return [
            choice(EncoderBackend::Software, unsafe { pico_software_formats() }),
            choice(EncoderBackend::Svt, svt_mask),
        ]
        .into_iter()
        .flatten()
        .collect();
    };
    let vk = CString::new(gpu.id.as_str()).ok().and_then(|id| {
        choice(EncoderBackend::Vulkan, unsafe {
            pico_vulkan_formats(id.as_ptr(), std::ptr::null_mut(), 0)
        })
    });
    if gpu.supports(EncoderBackend::Nvenc) {
        let Ok(id) = CString::new(gpu.id.as_str()) else {
            return vec![];
        };
        // Query by PCI even when a single GPU has no CUDA_VISIBLE_DEVICES override.
        return [
            choice(EncoderBackend::Nvenc, unsafe {
                pico_nvenc_formats(id.as_ptr())
            }),
            vk,
        ]
        .into_iter()
        .flatten()
        .collect();
    }
    let Ok(node) = CString::new(gpu.node.as_str()) else {
        return vec![];
    };
    let mut qsv = 0;
    let intel = gpu.supports(EncoderBackend::Qsv);
    // SAFETY: pointers remain alive for this synchronous call. The drivers
    // release their QSV session before the shared VA display and render fd.
    let va = unsafe {
        pico_va_formats(
            node.as_ptr(),
            if intel {
                &mut qsv
            } else {
                std::ptr::null_mut()
            },
        )
    };
    #[cfg(native_vpl)]
    let vpl = if intel {
        unsafe { pico_vpl_formats(node.as_ptr()) }
    } else {
        0
    };
    #[cfg(not(native_vpl))]
    let vpl = 0;
    [
        choice(EncoderBackend::Qsv, qsv & va),
        choice(EncoderBackend::Vpl, vpl & va),
        choice(EncoderBackend::Vaapi, va),
        vk,
    ]
    .into_iter()
    .flatten()
    .collect()
}

#[cfg(not(native_encoder_probe))]
fn native_choices(_: Option<&EncoderGpu>) -> Vec<EncoderChoice> {
    vec![]
}

async fn probe(gpu: Option<EncoderGpu>) -> Vec<EncoderChoice> {
    // Timing out a blocking driver call cannot kill it. Keep its permit until
    // the worker actually returns so repeated scans cannot flood the pool.
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    let scan = async {
        let permit = SLOTS
            .acquire()
            .await
            .expect("probe semaphore is never closed");
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            native_choices(gpu.as_ref())
        })
        .await
    };
    match timeout(Duration::from_secs(3), scan).await {
        Ok(Ok(choices)) => choices,
        _ => {
            tracing::warn!("Native encoder capability query failed or timed out");
            vec![]
        }
    }
}

/// Per-startup snapshots only: a GUI rescan or the next start must see driver
/// and hotplug changes. A pinned GPU must not cause probes of other cards.
#[derive(Default)]
pub(crate) struct Resolver {
    cache: std::collections::HashMap<Option<String>, Vec<EncoderChoice>>,
}

impl Resolver {
    async fn supports(
        &mut self,
        gpu: Option<&EncoderGpu>,
        backend: EncoderBackend,
        format: Format,
    ) -> bool {
        use std::collections::hash_map::Entry;
        let key = gpu.map(|g| g.node.clone());
        let choices = match self.cache.entry(key) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => e.insert(probe(gpu.cloned()).await),
        };
        choices
            .iter()
            .any(|e| e.backend == backend && e.formats.contains(&format))
    }

    async fn select(
        &mut self,
        gpus: &[EncoderGpu],
        id: Option<&str>,
        format: Format,
    ) -> Option<(EncoderBackend, Option<String>)> {
        for candidate in [
            EncoderBackend::Nvenc,
            EncoderBackend::Qsv,
            EncoderBackend::Vpl,
            EncoderBackend::Vaapi,
            EncoderBackend::Vulkan,
        ] {
            for gpu in gpus {
                if !gpu.supports(candidate) || id.is_some_and(|id| id != gpu.id && id != gpu.node) {
                    continue;
                }
                if self.supports(Some(gpu), candidate, format).await
                    && let Ok(resolved) = resolve_gpu(candidate, Some(&gpu.id))
                {
                    tracing::info!(gpu = %gpu.label, ?candidate, ?format, "Native encoder capability found");
                    return Some(resolved);
                }
            }
        }
        if id.is_some() {
            // A missing profile or unavailable API is not permission to reroute
            // a pinned display or VR stream to the CPU.
            return None;
        }
        if format.codec == VideoCodecType::KAv1
            && self.supports(None, EncoderBackend::Svt, format).await
        {
            return Some((EncoderBackend::Svt, None));
        }
        self.supports(None, EncoderBackend::Software, format)
            .await
            .then_some((EncoderBackend::Software, None))
    }

    pub(crate) async fn resolve_for_format(
        &mut self,
        backend: EncoderBackend,
        id: Option<&str>,
        format: Format,
    ) -> anyhow::Result<(EncoderBackend, Option<String>)> {
        let fallback = resolve_gpu(backend, id)?;
        if backend != EncoderBackend::Auto {
            return Ok(fallback);
        }
        let gpus = encoder_gpus();
        if gpus.is_empty() {
            return Ok(fallback);
        }
        // Preserve the previous fallback for inconclusive scans, including
        // installations relying exclusively on the in-driver native path.
        match timeout(Duration::from_secs(3), self.select(&gpus, id, format)).await {
            Ok(Some(selection)) => Ok(selection),
            _ => {
                tracing::warn!(
                    ?id,
                    ?format,
                    "No confirmed native format; retaining original encoder route"
                );
                Ok(fallback)
            }
        }
    }
}

pub async fn resolve_for_format(
    backend: EncoderBackend,
    id: Option<&str>,
    format: Format,
) -> anyhow::Result<(EncoderBackend, Option<String>)> {
    Resolver::default()
        .resolve_for_format(backend, id, format)
        .await
}

#[cfg(all(native_encoder_probe, native_desktop))]
pub(crate) fn cuda_uuid(pci: &str) -> Option<[u8; 16]> {
    use std::ffi::{CString, c_char};
    unsafe extern "C" {
        fn pico_cuda_device_uuid(pci_id: *const c_char, out: *mut u8) -> bool;
    }
    let id = CString::new(pci).ok()?;
    let mut uuid = [0u8; 16];
    (unsafe { pico_cuda_device_uuid(id.as_ptr(), uuid.as_mut_ptr()) } && uuid != [0;16]).then_some(uuid)
}

#[cfg(all(not(native_encoder_probe), native_desktop))]
pub(crate) fn cuda_uuid(_: &str) -> Option<[u8; 16]> { None }

#[cfg(all(native_encoder_probe, native_desktop))]
async fn desktop_vulkan(pci: &str) -> bool {
    let id = pci.to_owned();
    // Optional and isolated: a slow Vulkan loader must not erase valid NVENC
    // formats, stall stream startup, or spawn more workers on repeated scans.
    static GATE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    let Ok(permit) = GATE.try_acquire() else { return false };
    let scan = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let Some(uuid) = cuda_uuid(&id) else { return false };
        match crate::desktop::vulkan_nv12::VulkanNv12Context::probe(uuid) {
            Ok(()) => true,
            Err(err) => {
                tracing::debug!(?id, %err, "Desktop Vulkan NV12 pipeline not verified");
                false
            }
        }
    });
    matches!(timeout(Duration::from_secs(3), scan).await, Ok(Ok(true)))
}

#[cfg(not(all(native_encoder_probe, native_desktop)))]
async fn desktop_vulkan(_: &str) -> bool { false }

async fn device_choices(gpu: Option<EncoderGpu>) -> DeviceChoices {
    let id = gpu.as_ref().map(|g| g.id.clone());
    let label = gpu
        .as_ref()
        .map_or_else(|| "CPU".to_owned(), |g| g.label.clone());
    let encoders = probe(gpu).await;
    let desktop_vulkan = match id.as_deref() {
        Some(pci) if encoders.iter().any(|e| e.backend == EncoderBackend::Nvenc
            && e.formats.iter().any(|f| Format::ALL[..2].contains(f))) => {
            Some(desktop_vulkan(pci).await)
        }
        _ => None,
    };
    DeviceChoices {
        desktop_vulkan,
        id,
        label,
        encoders,
    }
}

// PCI names are optional: distributions without pciutils still get the DRM node and PCI address.
async fn pci_names() -> String {
    let mut cmd = tokio::process::Command::new("lspci");
    cmd.args(["-D", "-mm"]).kill_on_drop(true);
    match timeout(Duration::from_secs(2), cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => String::from_utf8_lossy(&out.stdout).into_owned(),
        _ => String::new(),
    }
}

fn model<'a>(names: &'a str, id: &str) -> Option<&'a str> {
    let line = names
        .lines()
        .find(|l| l.split_whitespace().next() == Some(id))?;
    let name = line.split('"').nth(5)?;
    Some(
        name.split_once('[')
            .and_then(|(_, rest)| rest.split_once(']'))
            .map_or(name, |(short, _)| short),
    )
}

/// Serialize each device’s driver queries and bound concurrent initializations.
pub async fn detect() -> Vec<DeviceChoices> {
    let devices = encoder_gpus()
        .into_iter()
        .map(Some)
        .chain(std::iter::once(None));
    let probes = stream::iter(devices)
        .map(device_choices)
        .buffered(2)
        .collect::<Vec<_>>();
    let (mut choices, names) = tokio::join!(probes, pci_names());
    for device in &mut choices {
        if let Some(id) = &device.id
            && let Some(name) = model(&names, id)
        {
            device.label = format!("{name} · {}", device.label);
        }
    }
    choices
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_preserve_profile_and_depth_without_broadening() {
        use EncoderBackend::Vaapi;
        assert!(choice(Vaapi, 0).is_none());
        assert!(choice(Vaapi, 16).is_none());
        assert_eq!(choice(Vaapi, 4).unwrap().formats, [Format::ALL[2]]);
        assert_eq!(
            choice(Vaapi, 11).unwrap().formats,
            [Format::ALL[0], Format::ALL[1], Format::ALL[3]]
        );
    }

    #[tokio::test]
    async fn cold_inventory_and_auto_use_native_queries() {
        let inventory = detect().await;
        let cpu = inventory.iter().find(|d| d.id.is_none()).unwrap();
        assert_eq!(cpu.desktop_vulkan, None);
        assert!(!desktop_vulkan("not-a-pci-address").await);
        assert!(
            cpu.encoders
                .iter()
                .all(|e| matches!(e.backend, EncoderBackend::Software | EncoderBackend::Svt))
        );
        eprintln!("Native inventory: {inventory:#?}");
        let mut resolver = Resolver::default();
        for f in Format::ALL {
            resolver
                .resolve_for_format(EncoderBackend::Auto, None, f)
                .await
                .unwrap();
        }
        assert!(resolver.cache.len() <= inventory.len());
        assert!(
            resolve_for_format(EncoderBackend::Auto, Some("missing-gpu"), Format::ALL[0])
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn pinned_gpu_does_not_fall_through_to_cpu() {
        let gpu = EncoderGpu {
            id: "0000:00:02.0".into(),
            label: "Intel".into(),
            node: "/dev/dri/renderD130".into(),
            vendor: 0x8086,
        };
        let mut resolver = Resolver::default();
        resolver.cache.insert(Some(gpu.node.clone()), vec![]);
        resolver
            .cache
            .insert(None, vec![choice(EncoderBackend::Software, 15).unwrap()]);
        for id in [&gpu.node, &gpu.id] {
            assert_eq!(
                resolver
                    .select(std::slice::from_ref(&gpu), Some(id), Format::ALL[1])
                    .await,
                None
            );
        }
        assert_eq!(
            resolver.select(&[gpu], None, Format::ALL[1]).await,
            Some((EncoderBackend::Software, None))
        );
    }

    #[cfg(native_encoder_probe)]
    #[test]
    fn nonexistent_hardware_is_not_a_capability() {
        for (vendor, backend) in [
            (0x8086, EncoderBackend::Qsv),
            (0x10de, EncoderBackend::Nvenc),
        ] {
            let missing = EncoderGpu {
                id: "not-a-pci-address".into(),
                label: String::new(),
                node: "/dev/dri/no-such-render-device".into(),
                vendor,
            };
            assert!(missing.supports(backend));
            assert!(native_choices(Some(&missing)).is_empty());
        }
    }

    #[tokio::test]
    #[ignore = "runs a real serial FFmpeg benchmark on local GPUs and CPU"]
    async fn live_serial_benchmark() {
        let mut passed = 0;
        for gpu in detect().await {
            for enc in gpu.encoders {
                for format in enc.formats {
                    let (_tx, rx) = tokio::sync::oneshot::channel();
                    let result = benchmark(enc.backend, gpu.id.as_deref(), format, rx).await;
                    eprintln!("{} {:?} {:?}: {result:?}", gpu.label, enc.backend, format);
                    passed += usize::from(result.is_ok());
                }
            }
        }
        assert!(passed > 0);
    }

    #[tokio::test]
    #[ignore = "requires GPU with Vulkan Video encode"]
    async fn live_vulkan_probe_inventory() {
        let devices = detect().await;
        if let Some(intel) = devices.iter().find(|d| d.label.contains("Intel")) {
            let intel_vk = intel
                .encoders
                .iter()
                .find(|e| e.backend == EncoderBackend::Vulkan)
                .unwrap_or_else(|| panic!("expected Vulkan Video on Intel iGPU: {intel:?}"));
            for fmt in &Format::ALL[..3] {
                assert!(intel_vk.formats.contains(fmt), "Intel missing {fmt:?}: {intel_vk:?}");
            }
        }
        if let Some(nv) = devices.iter().find(|d| d.label.contains("NVIDIA")) {
            let nv_vk = nv
                .encoders
                .iter()
                .find(|e| e.backend == EncoderBackend::Vulkan)
                .unwrap_or_else(|| panic!("expected Vulkan Video on NVIDIA GPU: {nv:?}"));
            for fmt in &Format::ALL {
                assert!(nv_vk.formats.contains(fmt), "NVIDIA missing {fmt:?}: {nv_vk:?}");
            }
        }
        let any_vk = devices
            .iter()
            .flat_map(|d| &d.encoders)
            .any(|e| e.backend == EncoderBackend::Vulkan);
        assert!(any_vk, "expected at least one Vulkan Video encoder");
    }

    #[tokio::test]
    #[ignore = "requires an Intel GPU with VA-API and oneVPL H.264 encoding"]
    async fn live_encoder_inventory() {
        let devices = detect().await;
        eprintln!("{devices:#?}");
        assert!(
            devices
                .iter()
                .flat_map(|d| &d.encoders)
                .any(|e| e.backend == EncoderBackend::Qsv && e.formats.contains(&Format::ALL[0]))
        );
        let intel = devices
            .iter()
            .find(|d| d.encoders.iter().any(|e| e.backend == EncoderBackend::Qsv))
            .unwrap();
        let (backend, node) =
            resolve_for_format(EncoderBackend::Auto, intel.id.as_deref(), Format::ALL[0])
                .await
                .unwrap();
        assert_eq!(backend, EncoderBackend::Qsv);
        assert!(node.unwrap().starts_with("/dev/dri/renderD"));
        if devices
            .iter()
            .flat_map(|d| &d.encoders)
            .any(|e| e.backend == EncoderBackend::Nvenc && e.formats.contains(&Format::ALL[0]))
        {
            let auto = resolve_for_format(EncoderBackend::Auto, None, Format::ALL[0])
                .await
                .unwrap();
            assert_eq!(auto.0, EncoderBackend::Nvenc);
        }
        for device in devices {
            for enc in device.encoders {
                assert!(!enc.formats.is_empty());
                assert!(enc.formats.windows(2).all(|w| w[0] != w[1]));
            }
        }
    }
}
