//! Measure the desktop streaming path, not synthetic codec capacity. The meter
//! never creates a transport connection, input session, or virtual display.
use super::{backend, capture, virtual_display::VirtualDisplayManager};
use crate::{
    media::{
        encoder::{CaptureSource, EncoderBackend, VideoEncoderConfig, effective_backend},
        encoder_probe::{Format, Resolver},
        gpu::{EncoderRouting, EncoderSelection, nearest_display_selection},
    },
    proto::ps_rpc::{
        pico_connect::{DisplayInfo, Resolution},
        video_codec_config::VideoCodecType,
    },
    refresh_rate::desktop_target_fps,
    session::{ServerConfig, desktop_target_kbps, nvenc_hevc_pad_right},
    transport::tcp::PeerSender,
};
use anyhow::{Result, ensure};
use std::{
    sync::{Arc, atomic::AtomicU8},
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::{sleep, timeout},
};

const WARMUP: Duration = Duration::from_secs(2);
const SAMPLE: Duration = Duration::from_secs(4);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Missing {
    Route,
    NotShared,
    Stopped,
    NoFrames,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub output: String,
    pub route: String,
    pub size: (u32, u32),
    pub target: u32,
    pub frames: Result<u64, Missing>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    pub seconds: f64,
    pub samples: Vec<Sample>,
}
impl Report {
    pub fn rates(&self) -> (usize, f64) {
        let mut count = 0;
        let mut frames = 0;
        for row in &self.samples {
            if let Ok(n) = row.frames {
                count += 1;
                frames += n;
            }
        }
        (count, frames as f64 / self.seconds)
    }
}

// X11 uses framebuffer offsets, NOT layout coordinates relative to the
// laptop panel. Ignore connected but disabled connectors (no mode + offset).
fn x11_outputs(text: &str) -> Vec<DisplayInfo> {
    let mut displays = Vec::new();
    let mut active: Option<usize> = None;
    for line in text.lines() {
        if line.starts_with(char::is_whitespace) {
            if let Some(index) = active
                && let Some(rate) = line.split_whitespace().find(|v| v.contains('*'))
                && let Ok(hz) = rate.trim_end_matches(['*', '+']).parse::<f32>()
            {
                let d: &mut DisplayInfo = &mut displays[index];
                d.refresh_rate_khz = (hz * 1000.).round() as i32;
            }
            continue;
        }
        active = None;
        let mut words = line.split_whitespace();
        let Some(name) = words.next() else { continue };
        if words.next() != Some("connected") {
            continue;
        }
        let Some((width, height, x, y)) = words.find_map(|token| {
            let (mode, off) = token.split_once('+')?;
            let (w, h) = mode.split_once('x')?;
            let (x, y) = off.split_once('+')?;
            Some((
                w.parse().ok()?,
                h.parse().ok()?,
                x.parse().ok()?,
                y.parse().ok()?,
            ))
        }) else {
            continue;
        };
        active = Some(displays.len());
        displays.push(DisplayInfo {
            display_name: name.into(),
            display_id: name.into(),
            connected: true,
            capturable: Some(true),
            origin_x: x,
            origin_y: y,
            current_resolution: Some(Resolution {
                width,
                height,
                scale: 1.,
            }),
            ..Default::default()
        });
    }
    displays
}

async fn detect(source: CaptureSource) -> Result<(Vec<DisplayInfo>, CaptureSource)> {
    ensure!(
        source != CaptureSource::TestPattern && !capture::hdr_test_mode(),
        "test patterns disabled during live benchmark"
    );
    ensure!(
        std::env::var_os("PICO_PW_NODE").is_none(),
        "a single overridden node cannot identify the outputs"
    );
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let (mut outputs, source) = if source == CaptureSource::X11
        || !wayland && source == CaptureSource::Auto
    {
        ensure!(std::env::var_os("DISPLAY").is_some(), "no local X display");
        let out = tokio::process::Command::new("xrandr")
            .arg("--current")
            .kill_on_drop(true)
            .output()
            .await?;
        ensure!(out.status.success(), "xrandr failed");
        (
            x11_outputs(&String::from_utf8_lossy(&out.stdout)),
            CaptureSource::X11,
        )
    } else {
        ensure!(wayland, "Wayland is not available");
        // Do not synthesize Linux Primary Display or use inactive DRM connectors.
        let active = tokio::task::spawn_blocking(|| backend::primary().detect_displays()).await?;
        (active.unwrap_or_default(), source)
    };
    outputs.retain(|d| d.connected && d.capturable != Some(false) && !d.display_name.is_empty());
    ensure!(!outputs.is_empty(), "no active outputs");
    Ok((outputs, source))
}

fn route(cfg: &ServerConfig, name: &str, forced: Option<&EncoderSelection>) -> EncoderSelection {
    forced
        .or_else(|| cfg.display_encoders.get(name))
        .cloned()
        .or_else(|| {
            (cfg.encoder_routing == EncoderRouting::Nearest)
                .then(|| nearest_display_selection(name))
                .flatten()
        })
        .unwrap_or_else(|| EncoderSelection::new(cfg.encoder_backend, cfg.encoder_gpu.clone()))
}

// Match start_server_runtime: global Auto uses the protocol-adjusted format;
// explicit per-display overrides use the desktop QSV color setting. Nearest
// already names a concrete backend; only Auto probes codec capabilities.
fn qsv_route_mode(
    backend: EncoderBackend,
    codec: VideoCodecType,
    native_qsv: bool,
    qsv_low_power: bool,
) -> &'static str {
    if matches!(backend, EncoderBackend::Qsv | EncoderBackend::Vpl)
        && native_qsv
        && matches!(codec, VideoCodecType::KH264 | VideoCodecType::KH265)
    {
        if qsv_low_power && std::env::var_os("PICO_QSV_LOW_POWER").is_none_or(|v| v != "0") {
            " (VDENC)"
        } else {
            " (Standard)"
        }
    } else {
        ""
    }
}

fn probe_format(cfg: &ServerConfig, output: &str, route: &EncoderSelection) -> Format {
    let ten_bit = if cfg.display_encoders.contains_key(output) {
        cfg.qsv_color.ten_bit(route.backend, cfg.codec, true)
    } else {
        cfg.effective_bit_depth() == 10
    };
    Format {
        codec: cfg.codec,
        ten_bit,
    }
}

struct Workers {
    stop: watch::Sender<bool>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}
impl Drop for Workers {
    fn drop(&mut self) {
        self.stop.send_replace(true);
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// One candidate across all active screens, or the current per-display routing.
/// Serial comparison of candidates must wait for this future to finish cleanup.
pub async fn run(
    cfg: ServerConfig,
    peer: Option<String>,
    candidate: Option<(EncoderSelection, Format)>,
    mut cancel: oneshot::Receiver<()>,
) -> Result<Report> {
    let (displays, source) = tokio::select! {
        biased;
        _ = &mut cancel => anyhow::bail!("cancelled"),
        output = timeout(Duration::from_secs(5),detect(cfg.capture_source)) => output??,
    };
    measure(cfg, peer, candidate, cancel, displays, source).await
}

/// Benchmark captures at each display's native refresh rate, ignoring the
/// configured desktop FPS cap and multi-display FPS ceiling.
fn benchmark_target_fps(refresh_rate_khz: i32) -> u32 {
    desktop_target_fps(refresh_rate_khz, 0, 0)
}

async fn measure(
    mut cfg: ServerConfig,
    peer: Option<String>,
    candidate: Option<(EncoderSelection, Format)>,
    mut cancel: oneshot::Receiver<()>,
    displays: Vec<DisplayInfo>,
    source: CaptureSource,
) -> Result<Report> {
    cfg.restrict_protocol_features(None);
    let package = cfg.media_package(peer.as_deref());
    let mut resolver = Resolver::default();
    let manager = VirtualDisplayManager::new();
    let mut jobs = Vec::new();
    let mut samples = Vec::new();
    let rates = super::budget::allocate(displays.iter().map(|d|
        (d.display_id.clone(), cfg.display_target_kbps(Some(d)))).collect(), cfg.desktop_cap_kbps())?;
    let mut needs_portal = false;
    for d in &displays {
        let selection = route(&cfg, &d.display_name, candidate.as_ref().map(|v| &v.0));
        let (width, height) = d
            .current_resolution
            .as_ref()
            .map(|r| {
                (
                    (r.width.round() as u32) & !1,
                    (r.height.round() as u32) & !1,
                )
            })
            .unwrap_or_default();
        let fps = benchmark_target_fps(d.refresh_rate_khz);
        let index = samples.len();
        samples.push(Sample {
            output: d.display_name.clone(),
            route: format!("{:?}", selection.backend),
            size: (width, height),
            target: fps,
            frames: Err(Missing::Route),
        });
        if !(320..=16384).contains(&width) || !(240..=16384).contains(&height) {
            continue;
        }
        // One native cache across all outputs. Never guess Auto from the
        // presence of a device file before asking the per-format resolver.
        let requested = candidate
            .as_ref()
            .map(|v| v.1)
            .unwrap_or_else(|| probe_format(&cfg, &d.display_name, &selection));
        let resolved = tokio::select! {
            biased;
            _ = &mut cancel => anyhow::bail!("cancelled"),
            route = resolver.resolve_for_format(
                selection.backend, selection.gpu.as_deref(), requested
            ) => route,
        };
        let Ok((backend, device)) = resolved else {
            continue;
        };
        let codec = crate::session::desktop_video_codec_for(&cfg, peer.as_deref(), backend);
        let backend = effective_backend(backend);
        let native = capture::native_nvenc_device(device.as_deref()) && capture::native_desktop_quality_enabled(source, backend);
        let native_qsv = capture::native_qsv_quality_enabled(source, backend, device.as_deref());
        let native_vpl = capture::native_vpl_quality_enabled(source, backend, device.as_deref());
        let native_intel = native_qsv || native_vpl;
        let format = candidate.as_ref().map(|v| v.1).unwrap_or(Format {
            codec,
            ten_bit: cfg
                .qsv_color
                .ten_bit(backend, codec, !package.legacy_dynamic)
                && matches!(source, CaptureSource::Auto | CaptureSource::Screencopy),
        });
        let native_svt_hevc =
            capture::native_svt_hevc_enabled(source, backend, format.codec);
        samples[index].route = if backend == EncoderBackend::Software {
            match format.codec {
                VideoCodecType::KAv1 => "Software (libaom-av1)",
                VideoCodecType::KH265 => "Software (x265)",
                _ => "Software (x264)",
            }
            .to_owned()
        } else if backend == EncoderBackend::Svt {
            match format.codec {
                VideoCodecType::KAv1 => "Intel SVT-AV1",
                VideoCodecType::KH265 if format.ten_bit => "Intel SVT-HEVC 10-bit",
                _ => "Intel SVT-HEVC",
            }
            .to_owned()
        } else {
            format!(
                "{backend:?}{} {} {}",
                qsv_route_mode(backend, format.codec, native_intel, cfg.qsv_low_power),
                match format.codec {
                    VideoCodecType::KH265 if format.ten_bit => "HEVC 10-bit",
                    VideoCodecType::KH265 => "HEVC",
                    VideoCodecType::KAv1 => "AV1",
                    _ => "H.264",
                },
                selection.gpu.as_deref().or(device.as_deref()).unwrap_or("")
            )
        };
        let config = VideoEncoderConfig {
            width,
            height,
            fps,
            codec: format.codec,
            bit_depth_10: format.ten_bit,
            bitrate_kbps: desktop_target_kbps(rates[&d.display_id], 0, false, native, native_intel),
            gop: fps,
            backend,
            device,
            nvenc_vulkan_fallback: cfg.nvenc_vulkan_fallback,
            qsv_low_power: cfg.qsv_low_power,
            qsv_color: cfg.qsv_color,
            tuning: cfg.tuning,
        };
        let portal =
            capture::needs_physical_portal(source, backend) && !native_intel && !native_svt_hevc;
        needs_portal |= portal;
        jobs.push((index, d, config, portal));
    }
    if needs_portal {
        tokio::select! {
            biased;
            _ = &mut cancel => anyhow::bail!("cancelled"),
            grant = timeout(Duration::from_secs(45),manager.open_benchmark_portal(&displays)) => {
                if !matches!(grant,Ok(Ok(()))) {
                    tracing::debug!("benchmark portal grant unavailable");
                }
            }
        }
    }
    let (stop, rx) = watch::channel(false);
    let mut workers = Workers {
        stop,
        tasks: Vec::new(),
    };
    let mut meters = Vec::new();
    for (index, d, config, portal) in jobs {
        if portal && manager.pipewire_node_id(&d.display_id).await.is_none() {
            samples[index].frames = Err(Missing::NotShared);
            continue;
        }
        let origin = if source == CaptureSource::X11 {
            (d.origin_x as u32, d.origin_y as u32)
        } else {
            (0, 0)
        };
        let meter = PeerSender::benchmark_sink(origin);
        let (kf_tx, kf_rx) = mpsc::channel(1);
        let pad = nvenc_hevc_pad_right(config.width, config.codec, config.backend);
        workers.tasks.push(capture::spawn_desktop_video_streamer(
            d.display_id.clone(),
            Some(d.display_name.clone()),
            Arc::new(AtomicU8::new(1)),
            package,
            source,
            manager.clone(),
            config,
            pad,
            meter.clone(),
            kf_rx,
            rx.clone(),
        ));
        meters.push((index, meter, kf_tx));
    }
    let collect = async {
        if meters.is_empty() {
            return Report {
                seconds: SAMPLE.as_secs_f64(),
                samples,
            };
        }
        sleep(WARMUP).await;
        let counts: Vec<_> = meters.iter().map(|(_, m, _)| m.video_counts(1).0).collect();
        let start = Instant::now();
        sleep(SAMPLE).await;
        let seconds = start.elapsed().as_secs_f64();
        for (((index, meter, _), before), task) in meters.iter().zip(counts).zip(&workers.tasks) {
            let n = meter.video_counts(1).0.saturating_sub(before);
            samples[*index].frames = if task.is_finished() {
                Err(Missing::Stopped)
            } else if n == 0 {
                Err(Missing::NoFrames)
            } else {
                Ok(n)
            };
        }
        Report { seconds, samples }
    };
    let result = tokio::select! {
        biased;
        _ = &mut cancel => Err(anyhow::anyhow!("cancelled")),
        report = collect => Ok(report),
    };
    workers.stop.send_replace(true);
    let joined = timeout(
        Duration::from_secs(3),
        futures_util::future::join_all(workers.tasks.iter_mut()),
    )
    .await;
    drop(workers);
    timeout(Duration::from_secs(2), manager.close_all()).await?;
    joined?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::encoder::EncoderBackend;

    #[test]
    fn qsv_route_mode_labels_vdenc_and_standard_only_for_native_avc_hevc() {
        if std::env::var_os("PICO_QSV_LOW_POWER").is_none() {
            assert_eq!(qsv_route_mode(EncoderBackend::Qsv, VideoCodecType::KH264, true, true), " (VDENC)");
            assert_eq!(qsv_route_mode(EncoderBackend::Qsv, VideoCodecType::KH265, true, true), " (VDENC)");
        }
        assert_eq!(qsv_route_mode(EncoderBackend::Qsv, VideoCodecType::KH264, true, false), " (Standard)");
        assert_eq!(qsv_route_mode(EncoderBackend::Qsv, VideoCodecType::KH265, true, false), " (Standard)");
        assert_eq!(qsv_route_mode(EncoderBackend::Vpl, VideoCodecType::KH265, true, false), " (Standard)");
        if std::env::var_os("PICO_QSV_LOW_POWER").is_none() {
            assert_eq!(qsv_route_mode(EncoderBackend::Vpl, VideoCodecType::KH264, true, true), " (VDENC)");
            assert_eq!(qsv_route_mode(EncoderBackend::Vpl, VideoCodecType::KH265, true, true), " (VDENC)");
        }
        assert_eq!(qsv_route_mode(EncoderBackend::Vpl, VideoCodecType::KAv1, true, true), "");
        assert_eq!(qsv_route_mode(EncoderBackend::Qsv, VideoCodecType::KAv1, true, true), "");
        assert_eq!(qsv_route_mode(EncoderBackend::Qsv, VideoCodecType::KH265, false, true), "");
        assert_eq!(qsv_route_mode(EncoderBackend::Nvenc, VideoCodecType::KH265, true, true), "");
    }

    const LAYOUT: &str = "left connected primary 640x480+0+0\n  640x480 59.94*+\noff connected (normal)\nright connected 640x480+640+0\n  640x480 120.0*";

    #[test]
    fn active_geometry_routing_and_partial_throughput() {
        let displays = x11_outputs(LAYOUT);
        assert_eq!(displays.len(), 2);
        assert_eq!(displays[1].origin_x, 640.);
        assert_eq!(displays[0].refresh_rate_khz, 59940);
        assert_eq!(displays[1].refresh_rate_khz, 120000);
        let mut cfg = ServerConfig::default();
        cfg.encoder_routing = EncoderRouting::Nearest;
        let intel = EncoderSelection::new(EncoderBackend::Qsv, Some("/dev/dri/renderD129".into()));
        let software = EncoderSelection::new(EncoderBackend::Software, None);
        cfg.display_encoders.insert("left".into(), intel.clone());
        assert_eq!(route(&cfg, "left", None), intel);
        assert_eq!(route(&cfg, "left", Some(&software)), software);
        let row = |frames| Sample {
            output: String::new(),
            route: String::new(),
            size: (640, 480),
            target: 60,
            frames,
        };
        let report = Report {
            seconds: 4.,
            samples: vec![row(Ok(200)), row(Err(Missing::NoFrames)), row(Ok(240))],
        };
        assert_eq!(report.rates(), (2, 110.));
    }

    #[test]
    fn auto_resolution_uses_the_requested_format_per_output() {
        let mut cfg = ServerConfig {
            codec: Format::ALL[2].codec,
            bit_depth_10: true,
            encoder_backend: EncoderBackend::Auto,
            ..Default::default()
        };
        let pinned = EncoderSelection::new(EncoderBackend::Auto, Some("0000:00:02.0".into()));
        cfg.display_encoders.insert("left".into(), pinned.clone());
        let global = route(&cfg, "right", None);
        assert_eq!(probe_format(&cfg, "right", &global), Format::ALL[2]);
        let local = route(&cfg, "left", None);
        assert_eq!(local, pinned);
        assert_eq!(probe_format(&cfg, "left", &local), Format::ALL[1]);
        cfg.qsv_color.p010 = true;
        let qsv = EncoderSelection::new(EncoderBackend::Qsv, None);
        assert_eq!(probe_format(&cfg, "left", &qsv), Format::ALL[2]);
    }

    #[tokio::test]
    async fn no_portal_grant_never_counts_test_frames() {
        let manager = VirtualDisplayManager::new();
        let sink = PeerSender::benchmark_sink((0, 0));
        let (_kf, keyframe) = mpsc::channel(1);
        let (_stop, stop) = watch::channel(false);
        let worker = capture::spawn_desktop_video_streamer(
            "not-shared".into(),
            None,
            Arc::new(AtomicU8::new(1)),
            ServerConfig::default().media_package(None),
            CaptureSource::PipeWire,
            manager,
            VideoEncoderConfig {
                backend: EncoderBackend::Software,
                ..Default::default()
            },
            0,
            sink.clone(),
            keyframe,
            stop,
        );
        timeout(Duration::from_secs(2), worker)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sink.video_counts(1), (0, 0));
        assert!(detect(CaptureSource::TestPattern).await.is_err());
        let packet = bytes::Bytes::from_static(b"sample");
        assert!(sink.try_send_desktop_frame(1, packet.clone(), true, 60));
        assert!(sink.try_send_native_desktop_frame(1, packet, false, 60));
        assert_eq!(sink.video_counts(1), (2, 12));
    }

    #[test]
    fn benchmark_target_fps_ignores_configured_cap() {
        assert_eq!(benchmark_target_fps(165_002), 165);
        assert_eq!(benchmark_target_fps(60_002), 60);
        assert_eq!(benchmark_target_fps(120_000), 120);
        assert_eq!(benchmark_target_fps(240_000), 240);
        assert_eq!(benchmark_target_fps(360_000), 240);
        assert_eq!(benchmark_target_fps(0), 60);
    }

    /// Compare the real two-stage path without changing compositor modes.
    /// Only the test's requested encoder cadence is capped, not the full-rate GUI benchmark.
    #[tokio::test]
    #[ignore = "requires active Wayland desktop with NVIDIA GPU and both screencopy protocols"]
    async fn live_nvenc_protocol_comparison_90() {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_ansi(false)
            .try_init();
        let (mut displays, source) = detect(CaptureSource::Screencopy).await.unwrap();
        if let Ok(output) = std::env::var("PICO_PROBE_OUTPUT") {
            displays.retain(|d| d.display_name == output);
            assert!(!displays.is_empty(), "missing output {output}");
        }
        for d in &mut displays {
            d.refresh_rate_khz = d.refresh_rate_khz.min(90_000);
        }
        for prefer_ext in [true, false, false, true] {
            let mut cfg = ServerConfig::default();
            cfg.tuning.desktop_ext_capture = prefer_ext;
            let (_tx, rx) = oneshot::channel();
            let report = measure(
                cfg, None,
                Some((EncoderSelection::new(EncoderBackend::Nvenc, None), Format::ALL[1])),
                rx, displays.clone(), source,
            ).await.unwrap();
            assert!(!report.samples.is_empty());
            for sample in report.samples {
                let count = sample.frames.expect("missing encoded frames");
                eprintln!("prefer_ext={prefer_ext} {} {} target={} actual={:.2}",
                    sample.output, sample.route.trim(), sample.target, count as f64 / report.seconds);
                assert!(count > 0);
            }
        }
    }

    #[tokio::test]
    #[ignore = "requires active Wayland desktop with NVIDIA GPU"]
    async fn live_nvenc_benchmark_all_outputs_full_rate() {
        let cfg = ServerConfig {
            desktop_fps: 60,
            codec: Format::ALL[1].codec,
            ..Default::default()
        };
        let (displays, _) = detect(cfg.capture_source).await.unwrap();
        let (_tx, rx) = oneshot::channel();
        let report = run(
            cfg,
            None,
            Some((EncoderSelection::new(EncoderBackend::Nvenc, None), Format::ALL[1])),
            rx,
        )
        .await
        .unwrap();
        eprintln!("NVENC benchmark report: {report:#?}");
        assert!(!report.samples.is_empty());
        for s in &report.samples {
            let frames = s.frames.unwrap_or_else(|e| panic!("{} failed: {e:?}", s.output));
            let fps = frames as f64 / report.seconds;
            let expected_target = displays
                .iter()
                .find(|d| d.display_name == s.output)
                .map(|d| benchmark_target_fps(d.refresh_rate_khz))
                .expect("sample display must exist in detected outputs");
            eprintln!(
                "{} ({}): {:.1} FPS ({} frames, target {} Hz)",
                s.output,
                s.route.trim(),
                fps,
                frames,
                s.target
            );
            assert_eq!(s.target, expected_target, "{} target mismatch", s.output);
            assert!(fps >= 25.0, "{} too slow: {:.1} FPS", s.output, fps);
        }
    }

    #[tokio::test]
    #[ignore = "requires active Wayland desktop with Intel VA-API renderD128"]
    async fn live_vaapi_dmabuf_benchmark() {
        for fmt in [Format::ALL[0], Format::ALL[1], Format::ALL[2]] {
            let cfg = ServerConfig {
                codec: fmt.codec,
                bit_depth_10: fmt.ten_bit,
                ..Default::default()
            };
            let (_tx, rx) = oneshot::channel();
            let report = run(
                cfg,
                None,
                Some((
                    EncoderSelection::new(EncoderBackend::Vaapi, Some("/dev/dri/renderD128".into())),
                    fmt,
                )),
                rx,
            )
            .await
            .unwrap();
            for s in &report.samples {
                let frames = s.frames.unwrap_or_else(|e| panic!("VA-API {:?} {} failed: {e:?}", fmt, s.output));
                let fps = frames as f64 / report.seconds;
                eprintln!(
                    "VA-API {:?} {} ({}): {:.1} FPS ({} frames, target {} Hz)",
                    fmt,
                    s.output,
                    s.route.trim(),
                    fps,
                    frames,
                    s.target
                );
                assert!(fps >= 25.0, "VA-API {:?} {} too slow: {:.1} FPS", fmt, s.output, fps);
            }
        }
    }

    #[tokio::test]
    #[ignore = "requires an isolated X11 framebuffer >=1280x480 and ffmpeg/libx264"]
    async fn concurrent_x11_regions_and_cancel() {
        let cfg = ServerConfig {
            desktop_fps: 30,
            encoder_backend: EncoderBackend::Software,
            codec: Format::ALL[0].codec,
            ..Default::default()
        };
        let (_tx, rx) = oneshot::channel();
        let report = measure(
            cfg.clone(),
            None,
            None,
            rx,
            x11_outputs(LAYOUT),
            CaptureSource::X11,
        )
        .await
        .unwrap();
        eprintln!("{report:?}");
        assert_eq!(report.rates().0, 2);
        assert!(report.samples.iter().all(|r| r.frames.is_ok_and(|n| n > 2)));
        let (cancel, rx) = oneshot::channel();
        let job = tokio::spawn(measure(
            cfg,
            None,
            None,
            rx,
            x11_outputs(LAYOUT),
            CaptureSource::X11,
        ));
        sleep(Duration::from_millis(500)).await;
        cancel.send(()).unwrap();
        assert!(
            timeout(Duration::from_secs(3), job)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
    }
}
