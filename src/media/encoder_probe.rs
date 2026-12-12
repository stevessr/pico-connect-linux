//! Smoke-test the actual FFmpeg command on synthetic frames, never a live desktop.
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
}

async fn works(backend: EncoderBackend, device: Option<String>, format: Format) -> bool {
    let cfg = VideoEncoderConfig {
        width: 640,
        height: 360,
        fps: 30,
        bitrate_kbps: 2500,
        gop: 30,
        codec: format.codec,
        bit_depth_10: format.ten_bit,
        qsv_color: Default::default(),
        backend,
        device,
    };
    let (name, pre, post) = build_ffmpeg_encoder_args(&cfg, backend, None);
    let mut cmd = cfg.ffmpeg_command();
    cmd.kill_on_drop(true)
        .stdin(Stdio::null())
        .args(["-nostdin", "-v", "error", "-filter_threads", "1"])
        .args(pre)
        .args([
            "-f",
            "lavfi",
            "-i",
            "color=size=640x360:rate=30",
            "-frames:v",
            "3",
            "-threads",
            "2",
        ])
        .args(post);
    match timeout(Duration::from_secs(5), cmd.output()).await {
        Ok(Ok(out)) if out.status.success() && out.stdout.len() > 32 => true,
        result => {
            tracing::debug!(encoder = name, ?format, device = ?cfg.device, timeout = result.is_err(), "encoder probe failed");
            false
        }
    }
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

const BACKENDS: [EncoderBackend; 4] = [
    EncoderBackend::Nvenc,
    EncoderBackend::Qsv,
    EncoderBackend::Vaapi,
    EncoderBackend::Software,
];

/// Check just the requested format at service start, including after a cold start
/// without a GUI inventory. Do not probe a different card when the user pinned one.
pub async fn resolve_for_format(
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
    let probe = async {
        for candidate in BACKENDS {
            if candidate == EncoderBackend::Software {
                if works(candidate, None, format).await {
                    return Some((candidate, None));
                }
                break;
            }
            for gpu in &gpus {
                if !gpu.supports(candidate) || id.is_some_and(|id| id != gpu.id && id != gpu.node) {
                    continue;
                }
                let Ok((_, device)) = resolve_gpu(candidate, Some(&gpu.id)) else {
                    continue;
                };
                if works(candidate, device.clone(), format).await {
                    tracing::info!(gpu = %gpu.label, ?candidate, ?format, "Auto encoder probe succeeded");
                    // Keep the tested backend. A single NVIDIA GPU still has no device
                    // override, so native desktop and in-driver VR encoding stay enabled.
                    return Some((candidate, device));
                }
            }
        }
        None
    };
    // A slow or missing FFmpeg should never prevent native-only installations starting.
    Ok(timeout(Duration::from_secs(3), probe)
        .await
        .ok()
        .flatten()
        .unwrap_or(fallback))
}

async fn device_choices(gpu: Option<EncoderGpu>) -> DeviceChoices {
    let id = gpu.as_ref().map(|g| g.id.clone());
    let label = gpu
        .as_ref()
        .map_or_else(|| "CPU".to_owned(), |g| g.label.clone());
    let mut encoders = Vec::new();
    for backend in BACKENDS {
        if !gpu
            .as_ref()
            .map_or(backend == EncoderBackend::Software, |g| g.supports(backend))
        {
            continue;
        }
        let Ok((_, device)) = resolve_gpu(backend, id.as_deref()) else {
            continue;
        };
        let mut formats = Vec::new();
        for format in Format::ALL {
            if works(backend, device.clone(), format).await {
                formats.push(format);
            }
        }
        if !formats.is_empty() {
            encoders.push(EncoderChoice { backend, formats });
        }
    }
    DeviceChoices {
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

/// Limit concurrent processes and serialize probes for the same device.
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
    #[ignore = "requires FFmpeg and an Intel GPU supporting H.264 QSV"]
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
