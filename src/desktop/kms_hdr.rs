//! HDR desktop of a physical monitor.
//!
//! KWin's ScreenCast only gives 8-bit SDR frames. With HDR on, the monitor's scanout buffer
//! holds the desktop as a PQ / BT.2020 signal, so a physical monitor running HDR is streamed
//! from there instead (once `pico-kms-fd` has been allowed to read scanout buffers):
//!
//! `picokmssrc` (scanout + cursor, mapped for the headset, `super::kms_src`) -> CUDA NV12
//! BT.709 -> NVENC, an ordinary SDR stream. With `DesktopHdr::hdr10`: CUDA P010 BT.2100 PQ ->
//! 10-bit NVENC HEVC with HDR10 metadata, so the headset switches to its HDR mode.
//!
//! Virtual displays, SDR monitors, other encoders and every failure keep the usual capture
//! path; nothing else (pointer, keyboard and mouse sharing, portals) changes.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

use super::capture::{
    FramePacing, GdpFrames, LostFrame, NvencEncoder, append_prefix_bytes, bt2020_mastering_display_info,
    die_with_parent, gst_element_available, nvenc_encoder, nvenc_low_latency_props,
    package_desktop_au_parts, prepare_hevc_cll_sei, strip_leading_aud,
};
use super::hdr::{self, DesktopHdr, HEADSET_MAX_CLL, HEADSET_MAX_FALL};
use crate::media::dynamic_packet::VideoPacketFormat;
use crate::media::encoder::{VideoEncoderConfig, spawn_stderr_drain};
use crate::proto::ps_rpc::video_codec_config::VideoCodecType;
use crate::session::DESKTOP_UNLOCKED_MAX_KBPS;
use crate::transport::PacketPrefix;
use crate::transport::tcp::PeerSender;

/// A physical monitor that can be streamed as HDR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KmsHdrSource {
    pub helper: PathBuf,
    pub connector: String,
    /// Scanout format, e.g. AB4H (FP16) or AB30 (10-bit).
    pub format: String,
    /// Send HDR10 (`DesktopHdr::hdr10`) instead of the mapped picture as SDR.
    pub hdr10: bool,
}

const HELPER: &str = "pico-kms-fd";

/// Where `pico-kms-fd` is: `PICO_KMS_FD`, the NixOS capability wrapper, or beside the binary
/// (`../lib/pico-connect-linux/`, `../libexec/pico-connect-linux/`).
pub fn helper_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("PICO_KMS_FD") {
        return Some(PathBuf::from(p)).filter(|p| p.exists());
    }
    let mut candidates = vec![PathBuf::from("/run/wrappers/bin").join(HELPER)];
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        for sub in [
            "../lib/pico-connect-linux",
            "../libexec/pico-connect-linux",
            ".",
        ] {
            candidates.push(dir.join(sub).join(HELPER));
        }
    }
    candidates.into_iter().find(|p| p.exists())
}

/// Why the HDR desktop cannot be used on this machine at all (as opposed to one monitor that
/// is not in HDR mode right now).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HdrBlocked {
    /// No NVENC H.264 / H.265 encoder in GStreamer.
    NoNvenc,
    /// No `cudaconvertscale` (needs the CUDA build).
    NoCuda,
    /// `pico-kms-fd` is not installed.
    NoHelper,
    /// `pico-kms-fd` lacks CAP_SYS_ADMIN.
    NoPermission(PathBuf),
    /// The helper failed in some other way.
    Helper(String),
}

impl HdrBlocked {
    /// (Chinese, English) for the GUI.
    pub fn text(&self) -> (String, String) {
        match self {
            Self::NoNvenc => (
                "没有 NVENC 编码器（需要 NVIDIA 显卡）".into(),
                "No NVENC encoder (needs an NVIDIA GPU)".into(),
            ),
            Self::NoCuda => (
                "没有 CUDA 转换器（需要 CUDA 版本）".into(),
                "No CUDA converter (needs the CUDA build)".into(),
            ),
            Self::NoHelper => (
                format!("未安装 {HELPER}"),
                format!("{HELPER} is not installed"),
            ),
            Self::NoPermission(p) => (
                format!(
                    "{} 未授权：NixOS 设 programs.pico-connect-linux.desktopHdr = true，其他发行版执行 sudo setcap cap_sys_admin+ep {}",
                    HELPER,
                    p.display()
                ),
                format!(
                    "{} is not allowed to read scanout buffers: on NixOS set programs.pico-connect-linux.desktopHdr = true, elsewhere run sudo setcap cap_sys_admin+ep {}",
                    HELPER,
                    p.display()
                ),
            ),
            Self::Helper(e) => (format!("{HELPER} 出错：{e}"), format!("{HELPER} failed: {e}")),
        }
    }
}

/// A lit monitor as `pico-kms-fd --check` sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HdrOutput {
    pub connector: String,
    /// Running PQ with a scanout of more than 8 bits: its desktop is streamed as HDR.
    pub hdr: bool,
}

/// Whether the HDR desktop can work on this machine, and which monitors would use it now.
/// Blocks briefly (runs the helper); the GUI polls it.
pub fn check_support() -> Result<Vec<HdrOutput>, HdrBlocked> {
    if nvenc_encoder(VideoCodecType::KH265).is_none()
        && nvenc_encoder(VideoCodecType::KH264).is_none()
    {
        return Err(HdrBlocked::NoNvenc);
    }
    if !gst_element_available("cudaconvertscale") {
        return Err(HdrBlocked::NoCuda);
    }
    let helper = helper_path().ok_or(HdrBlocked::NoHelper)?;
    let out = std::process::Command::new(&helper)
        .arg("--check")
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| HdrBlocked::Helper(e.to_string()))?;
    parse_check(helper, &String::from_utf8_lossy(&out.stdout))
        .map_err(|e| match e {
            HdrBlocked::Helper(m) if m.is_empty() => {
                HdrBlocked::Helper(String::from_utf8_lossy(&out.stderr).trim().to_string())
            }
            e => e,
        })
}

/// Read `pico-kms-fd --check`.
pub fn parse_check(helper: PathBuf, text: &str) -> Result<Vec<HdrOutput>, HdrBlocked> {
    let mut lines = text.lines();
    match lines.next().and_then(|l| l.strip_prefix("capture=")) {
        Some("ok") => {}
        Some("no-permission") => return Err(HdrBlocked::NoPermission(helper)),
        // No lit monitor with a framebuffer: nothing to say against HDR itself.
        Some(_) => return Ok(Vec::new()),
        None => return Err(HdrBlocked::Helper(String::new())),
    }
    Ok(lines
        .filter_map(|l| {
            let kv: std::collections::HashMap<&str, &str> =
                l.split(' ').filter_map(|w| w.split_once('=')).collect();
            Some(HdrOutput {
                connector: kv.get("output")?.to_string(),
                hdr: kv.get("capture") == Some(&"ok")
                    && kv.get("hdr_eotf") == Some(&"2")
                    && HDR_FORMATS.contains(kv.get("fb_format").unwrap_or(&"")),
            })
        })
        .collect())
}

/// Scanout formats that carry more than 8 bits (FP16 and 10-bit RGB).
const HDR_FORMATS: [&str; 8] = [
    "AB4H", "XB4H", "AR4H", "XR4H", "AB30", "XB30", "AR30", "XR30",
];

/// Read `pico-kms-fd --info`: usable when the buffer can be exported, the monitor runs PQ and
/// scans out more than 8 bits.
pub fn parse_info(connector: &str, helper: PathBuf, text: &str) -> Result<KmsHdrSource, String> {
    let kv: std::collections::HashMap<&str, &str> =
        text.lines().filter_map(|l| l.split_once('=')).collect();
    let get = |k: &str| kv.get(k).copied().unwrap_or("");
    match get("capture") {
        "ok" => {}
        "no-permission" => {
            return Err(format!(
                "{} may not read scanout buffers (grant it CAP_SYS_ADMIN, see docs/HDR.md)",
                helper.display()
            ));
        }
        other => return Err(format!("no scanout buffer ({other})")),
    }
    if get("hdr_eotf") != "2" {
        return Err("the monitor is not in HDR (PQ) mode".into());
    }
    let format = get("fb_format");
    if !HDR_FORMATS.contains(&format) {
        return Err(format!("scanout format {format} has no HDR range"));
    }
    Ok(KmsHdrSource {
        helper,
        connector: connector.to_string(),
        format: format.to_string(),
        hdr10: false,
    })
}

/// Whether physical monitor `connector` can be streamed from its HDR scanout, as HDR10 when
/// `hdr10`. Blocks briefly (runs the helper).
pub fn probe(connector: &str, codec: VideoCodecType, hdr10: bool) -> Result<KmsHdrSource, String> {
    if hdr10 && codec != VideoCodecType::KH265 {
        return Err("HDR10 needs H.265".into());
    }
    if nvenc_encoder(codec).is_none() {
        return Err(format!("no NVENC encoder for {codec:?}"));
    }
    if !gst_element_available("cudaconvertscale") {
        return Err("no CUDA converter (needs NVIDIA's NVRTC: the CUDA build)".into());
    }
    let helper = helper_path().ok_or_else(|| format!("{HELPER} is not installed"))?;
    let out = std::process::Command::new(&helper)
        .args(["--connector", connector, "--info"])
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("{}: {e}", helper.display()))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    let mut src = parse_info(connector, helper, &String::from_utf8_lossy(&out.stdout))?;
    src.hdr10 = hdr10;
    Ok(src)
}

/// `--gst-pipeline` arguments: `picokmssrc` at the stream size -> CUDA NV12 BT.709 -> NVENC
/// (SDR), or with `src.hdr10` CUDA P010 BT.2100 PQ -> 10-bit NVENC with the HDR10 metadata the
/// headset's curve was measured with.
pub fn gst_args(
    src: &KmsHdrSource,
    encoder: &NvencEncoder,
    (w, h): (u32, u32),
    fps: u32,
    bitrate_kbps: u32,
    cal: DesktopHdr,
    framed: bool,
) -> Vec<String> {
    let cal = cal.sanitized();
    let fps = fps.clamp(15, 240);
    let (w, h) = (w.max(16) & !1, h.max(16) & !1);
    let mut a: Vec<String> = vec![
        "-q".into(),
        super::kms_src::ELEMENT.into(),
        "name=kms".into(),
        format!("connector={}", src.connector),
        format!("helper={}", src.helper.display()),
        format!("min-nits={}", cal.min_nits),
        format!("max-nits={}", cal.max_nits),
        format!("sdr={}", !src.hdr10),
        "!".into(),
    ];
    // range:matrix:transfer:primaries — RGB, PQ, BT.2020 or RGB, sRGB, BT.709.
    let (rgb, out) = if src.hdr10 {
        ("1:1:14:9", "format=P010_10LE,colorimetry=bt2100-pq")
    } else {
        ("1:1:7:1", "format=NV12,colorimetry=bt709")
    };
    a.extend([
        format!(
            "video/x-raw(memory:GLMemory),format=RGB10A2_LE,width={w},height={h},framerate={fps}/1,colorimetry=(string){rgb}"
        ),
        "!".into(),
        "cudaupload".into(),
        "!".into(),
        "cudaconvertscale".into(),
        "!".into(),
        format!("video/x-raw(memory:CUDAMemory),{out},width={w},height={h}"),
        "!".into(),
    ]);
    if src.hdr10 {
        a.extend([
            "capssetter".into(),
            format!(
                "caps=video/x-raw,mastering-display-info=(string){},content-light-level=(string){}:{}",
                bt2020_mastering_display_info(HEADSET_MAX_CLL),
                HEADSET_MAX_CLL,
                HEADSET_MAX_FALL
            ),
            "!".into(),
        ]);
    }
    a.extend([
        "queue".into(),
        "max-size-buffers=2".into(),
        "leaky=downstream".into(),
        "!".into(),
        encoder.element.into(),
        "preset=p1".into(),
        "tune=low-latency".into(),
        nvenc_low_latency_props(encoder.element)[0].into(),
        "rc-mode=cbr".into(),
        format!(
            "bitrate={}",
            bitrate_kbps.clamp(4_000, DESKTOP_UNLOCKED_MAX_KBPS)
        ),
        "gop-size=-1".into(),
        nvenc_low_latency_props(encoder.element)[1].into(),
        "aud=false".into(),
    ]);
    match encoder.parser {
        Some(parser) => a.extend(["!".into(), parser.into(), "config-interval=-1".into()]),
        None => a.push("repeat-sequence-header=true".into()),
    }
    a.extend(["!".into(), encoder.out_caps.into(), "!".into()]);
    if framed {
        a.extend(["gdppay".into(), "crc-header=false".into(), "!".into()]);
    }
    a.extend(["fdsink".into(), "fd=1".into()]);
    a
}

/// Stream the HDR desktop of `src` until the stream stops. Returns `false` when it never
/// produced a frame, so the caller can fall back to the usual SDR capture.
#[allow(clippy::too_many_arguments)]
pub async fn run(
    display_id: &str,
    src: &KmsHdrSource,
    video_channel: &AtomicU8,
    package_type: VideoPacketFormat,
    cfg: &VideoEncoderConfig,
    sender: &PeerSender,
    keyframe_rx: &mut mpsc::Receiver<()>,
    stop_rx: &mut watch::Receiver<bool>,
) -> bool {
    let Some(encoder) = nvenc_encoder(cfg.codec) else {
        return false;
    };
    let size = (cfg.width.max(16) & !1, cfg.height.max(16) & !1);
    let mut framed = encoder.parser.is_some() && gst_element_available("gdppay");
    let mut cal_rx = hdr::subscribe();
    let mut frame_index: u32 = 1;
    let mut any_frames = false;
    let mut failures = 0u32;
    let mut last_kf = Instant::now() - Duration::from_secs(5);
    while !*stop_rx.borrow() {
        let cal = *cal_rx.borrow_and_update();
        let args = gst_args(src, &encoder, size, cfg.fps, cfg.bitrate_kbps, cal, framed);
        let mut cmd = super::gst_pipeline::command(&args);
        // EGL for the DMA-BUF import, desktop GL for CUDA's GL interop (GLES falls back to a
        // CPU copy).
        cmd.env("GST_GL_PLATFORM", "egl")
            .env("GST_GL_API", "opengl3")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        die_with_parent(&mut cmd);
        info!(
            display = %display_id,
            connector = %src.connector,
            scanout = %src.format,
            output = if src.hdr10 { "HDR10" } else { "SDR" },
            encoded_size = %format!("{}x{}", size.0, size.1),
            max_fps = cfg.fps,
            min_nits = cal.min_nits,
            max_nits = cal.max_nits,
            "starting HDR desktop stream from the scanout buffer"
        );
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                warn!(display = %display_id, "HDR capture helper: {e}");
                return any_frames;
            }
        };
        let mut stdout = child.stdout.take().unwrap();
        let mut control = child.stdin.take();
        if let Some(stderr) = child.stderr.take() {
            spawn_stderr_drain(stderr, "kms-hdr");
        }
        let mut gdp = GdpFrames::default();
        let mut lost = LostFrame::default();
        let mut splitter = crate::media::encoder::VideoFrameSplitter::new(cfg.codec);
        let mut aus = Vec::new();
        let mut frames: u64 = 0;
        let mut pacing = FramePacing::default();
        let mut stopped = false;
        loop {
            tokio::select! {
                res = stop_rx.changed() => {
                    if res.is_err() || *stop_rx.borrow() {
                        info!(display = %display_id, frames, "stopping HDR desktop stream");
                        stopped = true;
                        break;
                    }
                }
                Ok(()) = cal_rx.changed() => {
                    let cal = cal_rx.borrow_and_update().sanitized();
                    let line = super::gst_pipeline::hdr_command(cal.min_nits, cal.max_nits);
                    if let Some(c) = control.as_mut() {
                        let _ = c.write_all(line.as_bytes()).await;
                    }
                }
                _ = lost.due() => {
                    lost.clear();
                    last_kf = Instant::now();
                    if let Some(c) = control.as_mut() && c.write_all(b"k").await.is_ok() {
                        info!(display = %display_id, "video frame lost before sending -> forcing an IDR");
                    }
                }
                Some(()) = keyframe_rx.recv() => {
                    if frames != 0 && last_kf.elapsed() >= Duration::from_millis(250) {
                        last_kf = Instant::now();
                        lost.clear();
                        if let Some(c) = control.as_mut() && c.write_all(b"k").await.is_ok() {
                            info!(display = %display_id, "keyframe requested -> forcing an IDR");
                        }
                    } else if frames != 0 {
                        lost.record(last_kf);
                    }
                }
                res = stdout.read_buf(if framed {
                    gdp.read_buf_mut(64 * 1024)
                } else {
                    splitter.read_buf_mut(64 * 1024)
                }) => {
                    match res {
                        Ok(0) | Err(_) => {
                            warn!(display = %display_id, frames, "HDR desktop stream ended");
                            break;
                        }
                        Ok(_) => {}
                    }
                    if framed {
                        if let Err(e) = gdp.drain_into(&mut aus) {
                            warn!(display = %display_id, "HDR frame reader: {e}");
                            break;
                        }
                    } else {
                        splitter.drain_into(&mut aus);
                    }
                    for au in aus.drain(..) {
                        let au = strip_leading_aud(cfg.codec, au);
                        // NVENC writes the mastering display SEI, not the content light level one.
                        let (sei_prefix, au) = if src.hdr10 {
                            prepare_hevc_cll_sei(au, HEADSET_MAX_CLL, HEADSET_MAX_FALL)
                        } else {
                            (None, au)
                        };
                        let (prefix, au) = package_desktop_au_parts(package_type, frame_index, au);
                        let (prefix, au) = match sei_prefix.as_ref() {
                            Some((sei, len)) => append_prefix_bytes(prefix, &sei[..*len], au),
                            None => (prefix, au),
                        };
                        let ch = video_channel.load(Ordering::Relaxed);
                        let bytes = prefix.as_ref().map_or(0, PacketPrefix::len) + au.len();
                        if frames == 0 {
                            info!(display = %display_id, channel = ch, bytes, "first HDR desktop frame transmitted to HMD");
                        }
                        if !sender.try_send_video_prefixed(ch, prefix, au) {
                            lost.record(last_kf);
                        }
                        frame_index = frame_index.wrapping_add(1);
                        frames += 1;
                        pacing.frame(bytes, display_id);
                    }
                }
            }
        }
        let _ = child.kill().await;
        any_frames |= frames > 0;
        if stopped {
            return true;
        }
        if frames == 0 {
            if framed {
                warn!(display = %display_id, "framed HDR stream produced 0 frames; retrying Annex-B output");
                framed = false;
                continue;
            }
            return any_frames;
        }
        // E.g. the monitor changed mode or format.
        failures += 1;
        if failures > 5 {
            warn!(display = %display_id, "HDR capture keeps failing; giving up");
            return any_frames;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_tells_permission_and_hdr_monitors() {
        let helper = PathBuf::from("/run/wrappers/bin/pico-kms-fd");
        let ok = "capture=ok\noutput=HDMI-A-1 capture=ok fb_format=AB4H hdr_eotf=2\noutput=DP-1 capture=ok fb_format=XR24 hdr_eotf=0\n";
        assert_eq!(
            parse_check(helper.clone(), ok).unwrap(),
            vec![
                HdrOutput { connector: "HDMI-A-1".into(), hdr: true },
                HdrOutput { connector: "DP-1".into(), hdr: false },
            ]
        );
        let denied = "capture=no-permission\noutput=HDMI-A-1 capture=no-permission fb_format= hdr_eotf=2\n";
        assert_eq!(
            parse_check(helper.clone(), denied),
            Err(HdrBlocked::NoPermission(helper.clone()))
        );
        assert_eq!(parse_check(helper.clone(), "capture=no-framebuffer\n"), Ok(vec![]));
        assert_eq!(parse_check(helper, ""), Err(HdrBlocked::Helper(String::new())));
    }

    #[test]
    fn info_decides_whether_hdr_is_used() {
        let helper = PathBuf::from("/run/wrappers/bin/pico-kms-fd");
        let ok = "connector=HDMI-A-1\nfb_format=AB4H\ncapture=ok\nhdr_eotf=2\nhdr_max_cll=315\n";
        let src = parse_info("HDMI-A-1", helper.clone(), ok).unwrap();
        assert_eq!(src.format, "AB4H");
        assert!(
            parse_info(
                "HDMI-A-1",
                helper.clone(),
                &ok.replace("capture=ok", "capture=no-permission")
            )
            .unwrap_err()
            .contains("CAP_SYS_ADMIN")
        );
        assert!(
            parse_info(
                "HDMI-A-1",
                helper.clone(),
                &ok.replace("hdr_eotf=2", "hdr_eotf=0")
            )
            .is_err()
        );
        assert!(parse_info("HDMI-A-1", helper, &ok.replace("AB4H", "XR24")).is_err());
    }

    #[test]
    fn pipeline_carries_size_calibration_and_metadata() {
        let src = KmsHdrSource {
            helper: PathBuf::from("/run/wrappers/bin/pico-kms-fd"),
            connector: "HDMI-A-1".into(),
            format: "AB4H".into(),
            hdr10: true,
        };
        let enc = NvencEncoder {
            element: "nvautogpuh265enc",
            parser: Some("h265parse"),
            out_caps: "video/x-h265,stream-format=byte-stream,alignment=au",
        };
        let cal = DesktopHdr {
            max_nits: 210.0,
            ..Default::default()
        };
        let a = gst_args(&src, &enc, (3841, 2160), 90, 60_000, cal, true).join(" ");
        assert!(a.starts_with("-q picokmssrc name=kms connector=HDMI-A-1"));
        assert!(a.contains("max-nits=210"));
        assert!(a.contains("width=3840,height=2160,framerate=90/1"));
        assert!(a.contains("format=P010_10LE"));
        assert!(a.contains("content-light-level=(string)1000:400"));
        assert!(a.ends_with("gdppay crc-header=false ! fdsink fd=1"));
        assert!(a.contains("sdr=false"));

        // The default: the mapped picture as 8-bit SDR, no HDR metadata.
        let sdr = KmsHdrSource { hdr10: false, ..src };
        let a = gst_args(&sdr, &enc, (3840, 2160), 90, 60_000, cal, true).join(" ");
        assert!(a.contains("sdr=true"));
        assert!(a.contains("colorimetry=(string)1:1:7:1"));
        assert!(a.contains("format=NV12,colorimetry=bt709"));
        assert!(!a.contains("capssetter") && !a.contains("P010"));
    }
}
