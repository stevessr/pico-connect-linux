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

async fn device_choices(gpu: Option<EncoderGpu>) -> DeviceChoices {
    let id = gpu.as_ref().map(|g| g.id.clone());
    let label = gpu
        .as_ref()
        .map_or_else(|| "CPU".to_owned(), |g| g.label.clone());
    let mut encoders = Vec::new();
    for backend in [
        EncoderBackend::Nvenc,
        EncoderBackend::Qsv,
        EncoderBackend::Vaapi,
        EncoderBackend::Software,
    ] {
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
        for device in devices {
            for enc in device.encoders {
                assert!(!enc.formats.is_empty());
                assert!(enc.formats.windows(2).all(|w| w[0] != w[1]));
            }
        }
    }
}
