//! Desktop capture frame-pacing probe (no headset needed).
//!
//! Opens the ScreenCast portal for the first physical monitor (reusing the saved restore token,
//! like the GUI does at startup), then runs several GStreamer pipelines on that PipeWire stream
//! for a few seconds each and reports how many frames arrive and how evenly. Keep something
//! animating on that monitor (e.g. a UFO test in a browser) while it runs.
//!
//!   cargo run --release --example capture_probe -- [seconds per variant] [variant ...]
//!   cargo run --release --example capture_probe -- hdr=out.h265   # encode the HDR test chart
//!
//! Variants: prod[FPS] (the server's zero-copy NVENC pipeline, capped at FPS), raw (frames dropped
//! right away), glonly (GL import + NV12, no encoding), gl / gl2cuda / auto / auto90 (encoder
//! experiments), shmraw / shm (system-memory frames).

use std::collections::BTreeMap;
use std::os::fd::AsRawFd;
use std::process::Stdio;
use std::time::{Duration, Instant};

use pico_connect_linux::desktop::capture::{
    NvencInput, NvencPipeline, hdr_test_frame_p010, hdr_test_gst_args, hdr_test_metadata,
    insert_hevc_cll_sei, nvenc_encoder, nvenc_gst_args, strip_leading_aud,
};
use pico_connect_linux::desktop::display::detect_displays;
use pico_connect_linux::desktop::virtual_display::VirtualDisplayManager;
use pico_connect_linux::media::encoder::VideoFrameSplitter;
use pico_connect_linux::proto::ps_rpc::pico_connect::DisplayType;
use pico_connect_linux::proto::ps_rpc::video_codec_config::VideoCodecType;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;

const ENC: &str = "nvh265enc preset=p1 tune=low-latency zerolatency=true rc-mode=cbr bitrate=60000 \
                   gop-size=60 repeat-sequence-header=true bframes=0 aud=false ! \
                   video/x-h265,stream-format=byte-stream,alignment=au ! fdsink fd=1";

fn variant_tail(name: &str, w: u32, h: u32) -> Option<String> {
    Some(match name {
        "raw" => "video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=AR24:0x0300000000606014 ! queue max-size-buffers=2 leaky=downstream ! identity silent=false ! fakesink sync=false".to_string(),
        "gl" => format!(
            "video/x-raw(memory:DMABuf) ! queue max-size-buffers=2 leaky=downstream ! glupload ! \
             glcolorconvert ! glcolorscale ! glcolorconvert ! \
             video/x-raw(memory:GLMemory),width={w},height={h},format=NV12 ! {ENC}"
        ),
        "glonly" => format!(
            "video/x-raw(memory:DMABuf) ! queue max-size-buffers=2 leaky=downstream ! glupload ! \
             glcolorconvert ! glcolorscale ! glcolorconvert ! \
             video/x-raw(memory:GLMemory),width={w},height={h},format=NV12 ! identity silent=false ! fakesink sync=false"
        ),
        "shmraw" => "video/x-raw(memory:SystemMemory),format=BGRA ! queue max-size-buffers=2 leaky=downstream ! \
                     identity silent=false ! fakesink sync=false"
            .to_string(),
        "gl2cuda" => format!(
            "video/x-raw(memory:DMABuf) ! queue max-size-buffers=2 leaky=downstream ! glupload ! \
             glcolorconvert ! glcolorscale ! glcolorconvert ! \
             video/x-raw(memory:GLMemory),width={w},height={h},format=NV12 ! cudaupload ! \
             video/x-raw(memory:CUDAMemory) ! {ENC}"
        ),
        "auto" => format!(
            "video/x-raw(memory:DMABuf) ! queue max-size-buffers=2 leaky=downstream ! glupload ! \
             glcolorconvert ! glcolorscale ! glcolorconvert ! \
             video/x-raw(memory:GLMemory),width={w},height={h},format=NV12 ! {}",
            ENC.replacen("nvh265enc", "nvautogpuh265enc", 1).replace("repeat-sequence-header=true ", "")
        ),
        "auto90" => format!(
            "video/x-raw(memory:DMABuf),max-framerate=90/1 ! queue max-size-buffers=2 leaky=downstream ! glupload ! \
             glcolorconvert ! glcolorscale ! glcolorconvert ! \
             video/x-raw(memory:GLMemory),width={w},height={h},format=NV12 ! {}",
            ENC.replacen("nvh265enc", "nvautogpuh265enc", 1).replace("repeat-sequence-header=true ", "")
        ),
        "shm" => format!(
            "queue max-size-buffers=2 leaky=downstream ! cudaupload ! cudaconvertscale ! \
             video/x-raw(memory:CUDAMemory),width={w},height={h} ! {ENC}"
        ),
        _ => return None,
    })
}

/// NAL unit types (H.265) in an Annex-B access unit.
fn hevc_nal_types(au: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 3 < au.len() {
        if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
            out.push((au[i + 3] >> 1) & 0x3f);
            i += 3;
        } else {
            i += 1;
        }
    }
    out
}

fn report(name: &str, arrivals: &[Instant]) {
    if arrivals.len() < 2 {
        println!("{name:>4}: {} frames", arrivals.len());
        return;
    }
    let secs = arrivals
        .last()
        .unwrap()
        .duration_since(arrivals[0])
        .as_secs_f64();
    let ms: Vec<f64> = arrivals
        .windows(2)
        .map(|w| w[1].duration_since(w[0]).as_secs_f64() * 1000.0)
        .collect();
    let mut sorted = ms.clone();
    sorted.sort_by(f64::total_cmp);
    let pct = |p: f64| sorted[((sorted.len() - 1) as f64 * p) as usize];
    println!(
        "{name:>4}: {:.1} fps ({} frames / {secs:.1} s), interval ms p50 {:.1} p90 {:.1} p99 {:.1} max {:.1}",
        arrivals.len() as f64 / secs,
        arrivals.len(),
        pct(0.5),
        pct(0.9),
        pct(0.99),
        pct(1.0)
    );
    let mut hist: BTreeMap<i64, usize> = BTreeMap::new();
    for m in &ms {
        *hist.entry((m / 4.1667).round() as i64).or_default() += 1;
    }
    let line: Vec<String> = hist.iter().map(|(k, v)| format!("{k}x:{v}")).collect();
    println!("      intervals in 240 Hz periods: {}", line.join(" "));
}

async fn run_variant(
    mgr: &VirtualDisplayManager,
    display_id: &str,
    name: &str,
    secs: u64,
    w: u32,
    h: u32,
) {
    let Some(pw) = mgr.open_pipewire_source(display_id).await else {
        eprintln!("{name}: no PipeWire source");
        return;
    };
    // `prod[FPS]`: exactly the pipeline the server runs (zero-copy NVENC), capped at FPS.
    let prod_fps = name.strip_prefix("prod").map(|f| f.parse().unwrap_or(240));
    let tail = if prod_fps.is_some() {
        String::new()
    } else if let Some(t) = variant_tail(name, w, h) {
        t
    } else {
        eprintln!("unknown variant {name}");
        return;
    };
    // `-v` prints identity's per-buffer `last-message` (and `-q` would silence it).
    let counted_on_stdout = matches!(name, "raw" | "glonly" | "shmraw");
    let mut args: Vec<String> = vec![if counted_on_stdout { "-v" } else { "-q" }.into()];
    if let Some(max_fps) = prod_fps {
        let encoder = nvenc_encoder(VideoCodecType::KH265).expect("NVENC encoder");
        args = nvenc_gst_args(&NvencPipeline {
            node_id: pw.node_id,
            portal_fd: pw.pw_fd.is_some(),
            input: NvencInput::ZeroCopy,
            crop: None,
            width: w,
            height: h,
            max_fps,
            bitrate_kbps: 60_000,
            encoder,
        });
    } else {
        let src = format!(
            "pipewiresrc {} path={} do-timestamp=true max-buffers=4 ! {tail}",
            if pw.pw_fd.is_some() { "fd=3" } else { "" },
            pw.node_id
        );
        args.extend(src.split_whitespace().map(String::from));
    }
    let mut cmd = Command::new("gst-launch-1.0");
    cmd.args(&args)
        .stdout(Stdio::piped())
        .stderr(if std::env::var_os("PROBE_DEBUG").is_some() {
            Stdio::inherit()
        } else {
            Stdio::null()
        })
        .kill_on_drop(true);
    if let Some(fd) = pw.pw_fd.as_ref() {
        let raw = fd.as_raw_fd();
        // SAFETY: dup2 is async-signal-safe.
        unsafe {
            cmd.pre_exec(move || {
                if libc::dup2(raw, 3) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let mut child = cmd.spawn().expect("gst-launch-1.0");
    drop(pw.pw_fd);
    let mut stdout = child.stdout.take().unwrap();
    let mut arrivals = Vec::new();
    let (mut idr, mut idr_with_headers) = (0u32, 0u32);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs + 1);
    let warmup = Instant::now() + Duration::from_secs(1);
    if counted_on_stdout {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Ok(Some(l))) = tokio::time::timeout_at(deadline, lines.next_line()).await {
            if std::env::var_os("PROBE_DEBUG").is_some() && arrivals.len() < 3 {
                eprintln!("raw> {l}");
            }
            if l.contains(":sink) (") && l.contains("identity") && Instant::now() >= warmup {
                arrivals.push(Instant::now());
            }
        }
    } else {
        let mut splitter = VideoFrameSplitter::new(VideoCodecType::KH265);
        let mut buf = vec![0u8; 256 * 1024];
        while let Ok(Ok(n)) = tokio::time::timeout_at(deadline, stdout.read(&mut buf)).await {
            if n == 0 {
                break;
            }
            for au in splitter.push(&buf[..n]) {
                let au = strip_leading_aud(VideoCodecType::KH265, au);
                let nal_types = hevc_nal_types(&au);
                if std::env::var_os("PROBE_NALS").is_some()
                    && (arrivals.len() < 2 || nal_types.contains(&32))
                    && idr < 3
                {
                    let head: Vec<String> = au.iter().take(8).map(|b| format!("{b:02x}")).collect();
                    eprintln!(
                        "{name} AU {} bytes, NAL types {:?}, starts {}",
                        au.len(),
                        nal_types,
                        head.join(" ")
                    );
                }
                if nal_types.iter().any(|t| *t == 19 || *t == 20) {
                    idr += 1;
                    if nal_types.contains(&32) && nal_types.contains(&33) && nal_types.contains(&34)
                    {
                        idr_with_headers += 1;
                    }
                }
                if Instant::now() >= warmup {
                    arrivals.push(Instant::now());
                }
            }
        }
    }
    let _ = child.kill().await;
    report(name, &arrivals);
    if !counted_on_stdout {
        println!("      keyframes: {idr}, with VPS/SPS/PPS: {idr_with_headers}");
    }
}

/// Encode the HDR test chart for `secs` seconds into `out` (Annex-B HEVC) and report its NALs.
async fn run_hdr_chart(out: &str, secs: u64) {
    let (w, h) = (3840, 2160);
    let frame = std::env::temp_dir().join("pico-hdr-probe.p010");
    std::fs::write(&frame, hdr_test_frame_p010(w, h, None)).expect("write chart");
    let meta = hdr_test_metadata();
    let args = hdr_test_gst_args(&frame.to_string_lossy(), w, h, 90, 60_000, meta);
    let mut child = Command::new("gst-launch-1.0")
        .args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .expect("gst-launch-1.0");
    let mut stdout = child.stdout.take().unwrap();
    let mut data = Vec::new();
    let mut buf = vec![0u8; 256 * 1024];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    while let Ok(Ok(n)) = tokio::time::timeout_at(deadline, stdout.read(&mut buf)).await {
        if n == 0 {
            break;
        }
        data.extend_from_slice(&buf[..n]);
    }
    let _ = child.kill().await;
    let mut splitter = VideoFrameSplitter::new(VideoCodecType::KH265);
    let aus: Vec<_> = splitter
        .push(&data)
        .into_iter()
        .map(|au| strip_leading_aud(VideoCodecType::KH265, au))
        .map(|au| match meta {
            Some(m) => insert_hevc_cll_sei(au, m.max_cll, m.max_fall),
            None => au,
        })
        .collect();
    let mut file = Vec::new();
    for au in &aus {
        file.extend_from_slice(au);
    }
    std::fs::write(out, &file).expect("write stream");
    println!(
        "hdr chart: {} access units, {} bytes -> {out}",
        aus.len(),
        file.len()
    );
    if let Some(first) = aus.first() {
        println!("  first AU NAL types {:?}", hevc_nal_types(first));
    }
}

#[tokio::main]
async fn main() {
    if let Some(out) = std::env::args()
        .nth(1)
        .and_then(|a| a.strip_prefix("hdr=").map(String::from))
    {
        run_hdr_chart(&out, 2).await;
        return;
    }
    let mut args = std::env::args().skip(1);
    let secs: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(8);
    let mut variants: Vec<String> = args.collect();
    if variants.is_empty() {
        variants = vec!["raw".into(), "gl".into(), "shm".into()];
    }
    let displays: Vec<_> = detect_displays()
        .into_iter()
        .filter(|d| d.display_type == DisplayType::KDisplayTypePhysical as i32)
        .collect();
    let Some(first) = displays.first().cloned() else {
        eprintln!("no physical display");
        return;
    };
    let mgr = VirtualDisplayManager::new();
    mgr.ensure_physical_monitors(&displays).await;
    let (w, h) = mgr
        .pipewire_capture_size(&first.display_id)
        .await
        .unwrap_or((1920, 1080));
    println!(
        "display {} ({}) stream {w}x{h}, {secs} s per variant",
        first.display_id, first.display_name
    );
    for v in &variants {
        run_variant(&mgr, &first.display_id, v, secs, w, h).await;
    }
    mgr.close_all().await;
}
