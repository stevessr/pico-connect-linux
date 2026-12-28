//! Audio streaming matching `ps_engine::AudioSenderDynamic` & `AudioReceiverDynamic`.
//!
//! Verified from `BuildAudioStreamParam` & `AudioSenderDynamic::SendAudioData`:
//! - Format: PCM (`kPcm = 1`), 48000 Hz, 16-bit signed little-endian (`s16le`), 2 channels (stereo).
//! - Wire framing: raw PCM chunks sent directly over the allocated audio channel.
//! - Linux integration:
//!   - PC -> HMD speaker: by default a null sink ("PICO Headset") is made the default output while
//!     streaming and its monitor is recorded with `pw-cat`, so audio plays only in the headset.
//!     With `keep_pc_output` it instead records the current default sink's monitor (audio plays
//!     on both).
//! - HMD mic -> PC: a virtual `module-null-sink` with `media.class=Audio/Source/Virtual`
//!   ("PICO Headset Microphone"), fed directly by a native PipeWire `pw_stream`
//!   (`src/media/native_audio.c`) backed by a low-latency adaptive jitter buffer.
//!   Earlier `module-pipe-source` devices are automatically migrated in place.
//!   Both devices are pipewire-pulse modules (`pactl`) that are never removed at runtime: they
//!   are created on first use, reused afterwards (also by a restarted server), and only removed
//!   by hand (`manage_devices`). Apps whose device disappears (VRChat under Proton) hang.
//!   Sessions only switch the defaults; previous defaults are restored on stop (and on the next
//!   start if the server died while streaming).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use bytes::Bytes;
#[cfg(any(not(native_desktop), test))]
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use crate::transport::tcp::PeerSender;
use crate::vr::steamvr_bridge::pico_data_dir;

mod devices;
pub use devices::{DeviceAction, DeviceStatus, drain_audio, manage_devices};

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u32 = 2;
pub const AUDIO_SAMPLE_DEPTH: u32 = 16;
/// 10 ms frame = 480 samples * 2 ch * 2 bytes = 1920 bytes
pub const AUDIO_FRAME_BYTES: usize = 1920;

/// PipeWire node names of the virtual headset devices.
pub const HEADSET_SPEAKER_NODE: &str = "pico_headset_speaker";
pub const HEADSET_MIC_NODE: &str = "pico_headset_mic";

// ---- default device switching (refcounted, crash-safe) -------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum DefaultKind {
    Sink,
    Source,
}

impl DefaultKind {
    fn key(self) -> &'static str {
        match self {
            DefaultKind::Sink => "default.configured.audio.sink",
            DefaultKind::Source => "default.configured.audio.source",
        }
    }
    /// The default WirePlumber actually uses (the configured one if it exists, else its pick).
    fn effective_key(self) -> &'static str {
        match self {
            DefaultKind::Sink => "default.audio.sink",
            DefaultKind::Source => "default.audio.source",
        }
    }
    fn state_key(self) -> &'static str {
        match self {
            DefaultKind::Sink => "sink",
            DefaultKind::Source => "source",
        }
    }
}

#[derive(Default)]
struct DefaultRoute {
    refs: u32,
    engaged: bool,
    /// Previously configured default (`None` = there was no configured default).
    saved: Option<String>,
}

struct Routes {
    sink: DefaultRoute,
    source: DefaultRoute,
}

fn routes() -> &'static tokio::sync::Mutex<Routes> {
    static R: std::sync::OnceLock<tokio::sync::Mutex<Routes>> = std::sync::OnceLock::new();
    R.get_or_init(|| {
        tokio::sync::Mutex::new(Routes {
            sink: DefaultRoute::default(),
            source: DefaultRoute::default(),
        })
    })
}

fn routing_state_path() -> std::path::PathBuf {
    pico_data_dir().join("audio-routing.json")
}

fn load_routing_state() -> serde_json::Map<String, serde_json::Value> {
    std::fs::read(routing_state_path())
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn save_routing_state(map: &serde_json::Map<String, serde_json::Value>) -> bool {
    let path = routing_state_path();
    if map.is_empty() {
        return match std::fs::remove_file(path) {
            Ok(()) => true,
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        };
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::Value::Object(map.clone()).to_string()).is_ok()
        && std::fs::rename(tmp, path).is_ok()
}

// pw-metadata can exit successfully even if no metadata object exists.
// Only a matching object with no configured key means user-selected Auto.
fn found_default_metadata(text: &str) -> bool {
    text.lines().any(|l| l.strip_prefix("Found \"default\" metadata ")
        .is_some_and(|id| id.trim().parse::<u32>().is_ok()))
}

/// Distinguish a valid empty key from an unavailable or malformed metadata server.
async fn get_default_entry(key: &str) -> anyhow::Result<Option<String>> {
    use anyhow::Context;
    let out = tokio::time::timeout(std::time::Duration::from_secs(1),
        Command::new("pw-metadata").args(["-n", "default", "0", key])
          .kill_on_drop(true).output()).await??;
    anyhow::ensure!(out.status.success(), "pw-metadata");
    let text = std::str::from_utf8(&out.stdout)?;
    anyhow::ensure!(found_default_metadata(text), "default metadata unavailable");
    let Some(line) = text.lines().rev().find(|l| l.contains(&format!("key:'{key}'"))) else { return Ok(None); };
    if line.starts_with("remove:") { return Ok(None); }
    let v = line.split("value:'").nth(1).context("metadata value")?.split("' type:").next().unwrap_or("");
    let value = serde_json::from_str::<serde_json::Value>(v)?;
    Ok(Some(value["name"].as_str().context("metadata name")?.to_owned()))
}

async fn set_configured_default(kind: DefaultKind, name: Option<&str>) -> bool {
    tokio::time::timeout(std::time::Duration::from_secs(1), write_default(kind, name))
        .await.unwrap_or(false)
}
async fn write_default(kind: DefaultKind, name: Option<&str>) -> bool {
    let res = match name {
        Some(n) => {
            let value = serde_json::json!({ "name": n }).to_string();
            Command::new("pw-metadata").kill_on_drop(true)
                .args(["-n", "default", "0", kind.key(), &value, "Spa:String:JSON"])
                .output()
                .await
        }
        None => {
            // Deleting the key makes PipeWire report it with a NULL value, and SteamVR's
            // vrserver (CVRPipewireAppManager) passes that value straight to strstr() and
            // crashes. Only delete while no vrserver is running; otherwise leave it set.
            if vrserver_running() {
                warn!(
                    key = kind.key(),
                    "{}", crate::i18n::tr("no previous default to restore and SteamVR is running; leaving it set \
                     (deleting it crashes vrserver)", "无可恢复的默认设备且 SteamVR 正在运行，保留当前设置以免删除时导致 vrserver 崩溃")
                );
                return false;
            }
            Command::new("pw-metadata").kill_on_drop(true)
                .args(["-n", "default", "-d", "0", kind.key()])
                .output()
                .await
        }
    };
    let ok = res.is_ok_and(|o| o.status.success() && found_default_metadata(&String::from_utf8_lossy(&o.stdout)));
    if !ok { warn!(key = kind.key(), "pw-metadata failed"); }
    ok
}

/// Make `node` the default output/input while at least one stream holds it.
async fn acquire_default(kind: DefaultKind, node: &str) {
    let mut r = routes().lock().await;
    let route = match kind {
        DefaultKind::Sink => &mut r.sink,
        DefaultKind::Source => &mut r.source,
    };
    route.refs += 1;
    if route.refs > 1 {
        return;
    }
    route.engaged = false;
    let Ok(snapshot) = devices::Inventory::read().await else { return; };
    if !matches!(snapshot.owner(kind), Ok(Some(_))) { return; }
    let mut state = load_routing_state();
    let key = kind.state_key();
    let Ok(current) = get_default_entry(kind.key()).await else { return; };
    let effective = if current.is_none() {
        let Ok(value) = get_default_entry(kind.effective_key()).await else { return; };
        value
    } else { current };
    if state.contains_key(key) && effective.as_deref().is_some_and(|s| s != node) {
        // The user picked a different device while recovery was pending.
        state.remove(key);
        save_routing_state(&state);
        route.saved = None;
        return;
    }
    // A failed release can outlive the process. Carry forward its original
    // destination rather than saving our own node (or null) over it.
    route.saved = effective.filter(|p| p != node)
        .or_else(|| state.get(key)?.as_str().filter(|&p| p != node).map(str::to_owned))
        .or_else(|| route.saved.take());
    state.insert(key.to_owned(), serde_json::json!(route.saved));
    if !save_routing_state(&state) {
        warn!("could not journal default audio route");
        return;
    }
    route.engaged = true;
    if set_configured_default(kind, Some(node)).await {
        info!(key = kind.key(), node, previous = ?route.saved, "{}", crate::i18n::tr("switched default audio device to headset", "已将默认音频设备切换至头显"));
    }
}

// Never restore a vanished output, a monitor or either headset device.
fn previous_sink<'a>(sinks: &'a str, saved: Option<&str>) -> Option<&'a str> {
    let names = sinks.lines().filter_map(|line| line.split('\t').nth(1))
        .filter(|s| {
            !s.is_empty()
                && *s != HEADSET_SPEAKER_NODE
                && *s != HEADSET_MIC_NODE
                && *s != "auto_null"
        });
    names.clone().find(|&name| Some(name) == saved).or_else(|| names.into_iter().next())
}

async fn restore_default(kind: DefaultKind, node: &str, saved: Option<&str>) -> bool {
    // The original module may have been replaced while we were streaming.
    let Ok(snapshot) = devices::Inventory::read().await else { return false; };
    if snapshot.owner(kind).is_err() { return false; }
    let sinks = if kind == DefaultKind::Sink { pactl(&["list", "short", "sinks"]).await } else { None };
    let target = match &sinks {
        Some(list) => previous_sink(list, saved),
        None => saved.filter(|s| *s != node),
    };
    // Query after enumeration so an intervening user choice wins.
    match get_default_entry(kind.key()).await {
        Ok(Some(current)) if current == node => {
            // pw-metadata may exit successfully even when the server rejected
            // the write. Do not forget the original device or allow uninstall
            // until the key actually moved off PICO (including a user edit).
            set_configured_default(kind, target).await
                && matches!(get_default_entry(kind.key()).await, Ok(value) if value.as_deref() != Some(node))
        }
        Ok(_) => true, // User selected another device or returned to automatic selection.
        Err(_) => false, // Keep recovery state if metadata is temporarily unavailable.
    }
}

/// Undo `acquire_default` when the last holder stops (only if the user didn't change it meanwhile).
async fn release_default(kind: DefaultKind, node: &str) {
    let mut r = routes().lock().await;
    let route = match kind {
        DefaultKind::Sink => &mut r.sink,
        DefaultKind::Source => &mut r.source,
    };
    if route.refs == 0 {
        return;
    }
    route.refs -= 1;
    if route.refs > 0 {
        return;
    }
    if !route.engaged || !restore_default(kind, node, route.saved.as_deref()).await { return; }
    route.engaged = false;
    route.saved = None;
    let mut state = load_routing_state();
    state.remove(kind.state_key());
    save_routing_state(&state);
}

fn vrserver_running() -> bool {
    std::fs::read_dir("/proc")
        .map(|dir| {
            dir.flatten().any(|e| {
                std::fs::read_to_string(e.path().join("comm"))
                    .is_ok_and(|c| c.trim_end() == "vrserver")
            })
        })
        .unwrap_or(false)
}

/// Restore defaults left switched to the headset devices by a server that exited while
/// streaming. Call once at startup.
pub async fn recover_audio_routing() {
    let mut r = routes().lock().await;
    let mut state = load_routing_state();
    if state.is_empty() {
        return;
    }
    for (kind, node) in [
        (DefaultKind::Sink, HEADSET_SPEAKER_NODE),
        (DefaultKind::Source, HEADSET_MIC_NODE),
    ] {
        let Some(saved) = state.get(kind.state_key()) else {
            continue;
        };
        let route = if kind == DefaultKind::Sink { &mut r.sink } else { &mut r.source };
        if route.refs == 0 && restore_default(kind, node, saved.as_str()).await {
            route.saved = None;
            route.engaged = false;
            state.remove(kind.state_key());
        }
    }
    save_routing_state(&state);
}

/// `audio-nodes.txt`: the PipeWire node ids of the headset devices, for the SteamVR driver to
/// report as the HMD's audio devices (`Prop_Audio_Pipewire{Playback,Recording}Node_Int32`).
/// SteamVR plays its own sounds (dashboard, UI) only to the HMD's devices.
fn audio_nodes_path() -> std::path::PathBuf {
    pico_data_dir().join("audio-nodes.txt")
}

/// Look up the headset devices' node ids (`pw-dump`) and write `audio-nodes.txt`. The nodes
/// register asynchronously after `pw-cat` starts, so this retries for a moment.
async fn publish_audio_nodes() {
    let Ok(snapshot) = devices::Inventory::read().await else {
        return;
    };
    let sink_owner = snapshot.owner(DefaultKind::Sink).ok().flatten();
    let source_owner = snapshot.owner(DefaultKind::Source).ok().flatten();
    if sink_owner.is_none() && source_owner.is_none() {
        return;
    }
    let mut ids = (0u64, 0u64);
    for attempt in 0..20 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        }
        let Ok(out) = Command::new("pw-dump").kill_on_drop(true).output().await else {
            return;
        };
        let Ok(objs) = serde_json::from_slice::<Vec<serde_json::Value>>(&out.stdout) else {
            continue;
        };
        let id_of = |kind: DefaultKind, owner: u32| {
            let name = kind.name();
            objs.iter()
                .find(|o| {
                    o["type"].as_str() == Some("PipeWire:Interface:Node")
                        && o["info"]["props"]["node.name"].as_str() == Some(name)
                        && devices::number(&o["info"]["props"]["pulse.module.id"]) == Some(owner)
                })
                .and_then(|o| o["id"].as_u64())
                .unwrap_or(0)
        };
        if ids.0 == 0 && let Some(owner) = sink_owner {
            ids.0 = id_of(DefaultKind::Sink, owner);
        }
        if ids.1 == 0 && let Some(owner) = source_owner {
            ids.1 = id_of(DefaultKind::Source, owner);
        }
        if (sink_owner.is_none() || ids.0 != 0) && (source_owner.is_none() || ids.1 != 0) {
            break;
        }
    }
    let mut body = String::new();
    if ids.0 != 0 { body.push_str(&format!("playback={} {HEADSET_SPEAKER_NODE}\n", ids.0)); }
    if ids.1 != 0 { body.push_str(&format!("recording={} {HEADSET_MIC_NODE}\n", ids.1)); }
    if body.is_empty() { return; }
    let path = audio_nodes_path();
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, body).is_ok() && std::fs::rename(&tmp, &path).is_ok() {
        debug!(
            playback = ids.0,
            recording = ids.1,
            "{}", crate::i18n::tr("published headset audio node ids for SteamVR", "已向 SteamVR 发布头显音频节点 ID")
        );
    }
}

/// FIFO the headset microphone pipe source reads from.
fn mic_fifo_path() -> std::path::PathBuf {
    pico_data_dir().join("headset-mic.fifo")
}

/// Run `pactl`; stdout on success.
async fn pactl(args: &[&str]) -> Option<String> {
    let Ok(out) = tokio::time::timeout(std::time::Duration::from_secs(2),
        Command::new("pactl").args(args).kill_on_drop(true).output()).await else {
        warn!(?args, "pactl timed out");
        return None;
    };
    match out {
        Ok(o) if o.status.success() => Some(String::from_utf8_lossy(&o.stdout).into_owned()),
        Ok(o) => {
            warn!(?args, stderr = %String::from_utf8_lossy(&o.stderr).trim(), "{}", crate::i18n::tr("pactl failed", "pactl 执行失败"));
            None
        }
        Err(e) => {
            warn!(?args, "{}", crate::tr_fmt!("pactl unavailable: {e}", "pactl 不可用：{e}"));
            None
        }
    }
}

/// Serializes creating / removing the headset devices.
fn devices_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}



/// Make a `pw-cat` child die with the server (e.g. when the GUI exits without dropping the
/// runtime).
#[cfg(not(native_desktop))]
fn die_with_parent(cmd: &mut Command) {
    // SAFETY: only an async-signal-safe syscall runs between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Target PipeWire stream latency in frames (10 ms @ 48 kHz = 480 frames).
#[cfg(native_desktop)]
const AUDIO_LATENCY_FRAMES: u32 = 480;

#[cfg(any(native_desktop, test))]
fn target_audio_latency_frames_with_override(usb: bool, env_override: Option<u32>) -> u32 {
    if let Some(frames) = env_override {
        return frames.clamp(128, 960);
    }
    #[cfg(native_desktop)]
    let default_net = AUDIO_LATENCY_FRAMES;
    #[cfg(not(native_desktop))]
    let default_net = 480;
    if usb { 240 } else { default_net }
}

#[cfg(native_desktop)]
fn target_audio_latency_frames(usb: bool) -> u32 {
    let env_override = std::env::var("PICO_AUDIO_LATENCY_FRAMES")
        .ok()
        .and_then(|v| v.parse::<u32>().ok());
    target_audio_latency_frames_with_override(usb, env_override)
}

/// A full session inbox may have lost live packets to
/// try_send, so don't play its old contents after a slow device setup or a stalled task.
pub(crate) const MIC_INBOX_PACKETS: usize = 64;
const MIC_SAMPLE_BYTES: usize = (AUDIO_CHANNELS * AUDIO_SAMPLE_DEPTH / 8) as usize;

/// Initial/minimum jitter cushion (20 ms = 2 packets = 3,840 bytes on Wi-Fi; 10 ms on USB).
const MIC_MIN_PREFILL: usize = 2 * AUDIO_FRAME_BYTES;
const MIC_USB_MIN_PREFILL: usize = AUDIO_FRAME_BYTES;
/// Maximum adaptive jitter cushion (40 ms = 4 packets = 7,680 bytes).
const MIC_MAX_PREFILL: usize = 4 * AUDIO_FRAME_BYTES;
/// Extra ring headroom above effective prefill before trimming oldest audio (40 ms).
const MIC_EXTRA_HEADROOM: usize = 4 * AUDIO_FRAME_BYTES;
/// Fixed preallocated ring capacity constant kept unused removal clean.
#[allow(dead_code)]
const MIC_RING_CAPACITY: usize = 16 * AUDIO_FRAME_BYTES;
/// Linear ramp length for click-free discontinuities (2 ms at 48 kHz).
const MIC_RAMP_FRAMES: usize = 96;
/// Drop stale partial ring audio after silence / transport stall longer than this.
const MIC_STALE_GAP: std::time::Duration = std::time::Duration::from_millis(120);
/// Window for clock-drift floor tracking before gently trimming excess buffered frames.
const MIC_DRIFT_WINDOW: std::time::Duration = std::time::Duration::from_secs(4);
/// Clean playback duration required before stepping adaptive prefill down by 10 ms.
const MIC_PREFILL_DECAY: std::time::Duration = std::time::Duration::from_secs(30);
/// Only raise adaptive prefill when an underrun happens during active incoming audio.
const MIC_ACTIVE_PUSH_WINDOW: std::time::Duration = std::time::Duration::from_millis(80);

fn ramp_from_sample(pcm: &mut [u8], prev: [i16; 2]) {
    let frames = (pcm.len() / MIC_SAMPLE_BYTES).min(MIC_RAMP_FRAMES);
    if frames == 0 {
        return;
    }
    let denom = frames as i32;
    for (i, frame) in pcm.chunks_exact_mut(MIC_SAMPLE_BYTES).take(frames).enumerate() {
        let weight = (i + 1) as i32;
        for (c, sample) in frame.chunks_exact_mut(2).enumerate() {
            let current = i32::from(i16::from_le_bytes([sample[0], sample[1]]));
            let blended = (i32::from(prev[c]) * (denom - weight) + current * weight) / denom;
            sample.copy_from_slice(&(blended as i16).to_le_bytes());
        }
    }
}

fn fade_out_to_zero(pcm: &mut [u8]) {
    let frames = (pcm.len() / MIC_SAMPLE_BYTES).min(MIC_RAMP_FRAMES);
    if frames == 0 {
        return;
    }
    let start = pcm.len() - frames * MIC_SAMPLE_BYTES;
    let denom = frames as i32;
    for (i, frame) in pcm[start..].chunks_exact_mut(MIC_SAMPLE_BYTES).enumerate() {
        let weight = (frames - 1 - i) as i32;
        for sample in frame.chunks_exact_mut(2) {
            let current = i32::from(i16::from_le_bytes([sample[0], sample[1]]));
            let faded = (current * weight) / denom;
            sample.copy_from_slice(&(faded as i16).to_le_bytes());
        }
    }
}

fn read_last_stereo_sample(pcm: &[u8]) -> [i16; 2] {
    if pcm.len() < MIC_SAMPLE_BYTES {
        return [0, 0];
    }
    let tail = &pcm[pcm.len() - MIC_SAMPLE_BYTES..];
    [
        i16::from_le_bytes([tail[0], tail[1]]),
        i16::from_le_bytes([tail[2], tail[3]]),
    ]
}

/// Power-of-2 capacity for wait-free SPSC audio byte rings (~341 ms of 48 kHz s16le stereo).
const AUDIO_SPSC_CAP: usize = 65_536;
const AUDIO_SPSC_MASK: usize = AUDIO_SPSC_CAP - 1;
const _: () = assert!(AUDIO_SPSC_CAP.is_power_of_two());

#[repr(align(64))]
struct CacheAlignedU64(std::sync::atomic::AtomicU64);

/// Cache-line-aligned, wait-free, single-producer single-consumer byte ring.
///
/// Safety invariant: at most one thread calls producer methods (`push_*`, `write_pos`,
/// `producer_used`) and at most one thread calls consumer methods (`pop_*`, `skip_up_to`,
/// `advance_read_to`, `read_pos`, `consumer_available`) concurrently.
struct SpscRing {
    buf: Box<[std::cell::UnsafeCell<u8>]>,
    write_idx: CacheAlignedU64,
    read_idx: CacheAlignedU64,
}

// SAFETY: Access to disjoint ring slots is strictly serialized between one producer and
// one consumer via Acquire/Release ordering on `write_idx` and `read_idx`.
unsafe impl Send for SpscRing {}
unsafe impl Sync for SpscRing {}

impl SpscRing {
    fn new() -> Self {
        let mut v = Vec::with_capacity(AUDIO_SPSC_CAP);
        for _ in 0..AUDIO_SPSC_CAP {
            v.push(std::cell::UnsafeCell::new(0));
        }
        Self {
            buf: v.into_boxed_slice(),
            write_idx: CacheAlignedU64(std::sync::atomic::AtomicU64::new(0)),
            read_idx: CacheAlignedU64(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    #[inline]
    fn write_pos(&self) -> u64 {
        self.write_idx.0.load(Ordering::Relaxed)
    }

    #[inline]
    fn producer_used(&self) -> usize {
        let w = self.write_idx.0.load(Ordering::Relaxed);
        let r = self.read_idx.0.load(Ordering::Acquire);
        w.wrapping_sub(r) as usize
    }

    #[inline]
    fn consumer_available(&self) -> usize {
        let r = self.read_idx.0.load(Ordering::Relaxed);
        let w = self.write_idx.0.load(Ordering::Acquire);
        w.wrapping_sub(r) as usize
    }

    #[inline]
    unsafe fn write_bytes_at(&self, pos: u64, src: &[u8]) {
        let base = (pos as usize) & AUDIO_SPSC_MASK;
        let first = src.len().min(AUDIO_SPSC_CAP - base);
        let base_ptr = self.buf.as_ptr();
        // SAFETY: caller ensured `src.len() <= free_space`, so `[base..]` is owned by producer.
        unsafe {
            let dst0 = (*base_ptr.add(base)).get();
            std::ptr::copy_nonoverlapping(src.as_ptr(), dst0, first);
            let rem = src.len() - first;
            if rem > 0 {
                let dst_wrap = (*base_ptr).get();
                std::ptr::copy_nonoverlapping(src.as_ptr().add(first), dst_wrap, rem);
            }
        }
    }

    #[inline]
    unsafe fn read_bytes_at(&self, pos: u64, dst: &mut [u8]) {
        let base = (pos as usize) & AUDIO_SPSC_MASK;
        let first = dst.len().min(AUDIO_SPSC_CAP - base);
        let base_ptr = self.buf.as_ptr();
        // SAFETY: caller ensured `dst.len() <= available`, so `[base..]` is owned by consumer.
        unsafe {
            let src0 = (*base_ptr.add(base)).get().cast_const();
            std::ptr::copy_nonoverlapping(src0, dst.as_mut_ptr(), first);
            let rem = dst.len() - first;
            if rem > 0 {
                let src_wrap = (*base_ptr).get().cast_const();
                std::ptr::copy_nonoverlapping(src_wrap, dst.as_mut_ptr().add(first), rem);
            }
        }
    }

    /// Producer: write the entire slice or nothing.
    fn push_exact(&self, src: &[u8]) -> bool {
        let w = self.write_idx.0.load(Ordering::Relaxed);
        let r = self.read_idx.0.load(Ordering::Acquire);
        let used = w.wrapping_sub(r) as usize;
        if src.len() > AUDIO_SPSC_CAP - used {
            return false;
        }
        // SAFETY: `src.len() <= AUDIO_SPSC_CAP - used`.
        unsafe { self.write_bytes_at(w, src) };
        self.write_idx
            .0
            .store(w.wrapping_add(src.len() as u64), Ordering::Release);
        true
    }

    /// Producer: write as many complete `align`-byte units as fit; returns bytes written.
    #[cfg(any(native_desktop, test))]
    fn push_aligned(&self, src: &[u8], align: usize) -> usize {
        let w = self.write_idx.0.load(Ordering::Relaxed);
        let r = self.read_idx.0.load(Ordering::Acquire);
        let free = AUDIO_SPSC_CAP - (w.wrapping_sub(r) as usize);
        let n = (src.len().min(free) / align) * align;
        if n == 0 {
            return 0;
        }
        // SAFETY: `n <= free`.
        unsafe { self.write_bytes_at(w, &src[..n]) };
        self.write_idx
            .0
            .store(w.wrapping_add(n as u64), Ordering::Release);
        n
    }

    /// Consumer: read `dst.len()` bytes if available.
    fn pop_exact(&self, dst: &mut [u8]) -> bool {
        let r = self.read_idx.0.load(Ordering::Relaxed);
        let w = self.write_idx.0.load(Ordering::Acquire);
        if dst.len() > w.wrapping_sub(r) as usize {
            return false;
        }
        // SAFETY: `dst.len() <= w - r`.
        unsafe { self.read_bytes_at(r, dst) };
        self.read_idx
            .0
            .store(r.wrapping_add(dst.len() as u64), Ordering::Release);
        true
    }

    /// Consumer: append `len` bytes into `dst` without zero-filling spare capacity.
    #[cfg(native_desktop)]
    fn pop_exact_into(&self, dst: &mut bytes::BytesMut, len: usize) -> bool {
        let r = self.read_idx.0.load(Ordering::Relaxed);
        let w = self.write_idx.0.load(Ordering::Acquire);
        if len > w.wrapping_sub(r) as usize {
            return false;
        }
        if dst.capacity() - dst.len() < len {
            dst.reserve(len);
        }
        let base = (r as usize) & AUDIO_SPSC_MASK;
        let first = len.min(AUDIO_SPSC_CAP - base);
        let base_ptr = self.buf.as_ptr();
        let old_len = dst.len();
        let dst_ptr = dst.spare_capacity_mut().as_mut_ptr().cast::<u8>();
        // SAFETY: `len <= w - r`, `spare_capacity_mut().len() >= len`, and all
        // `len` bytes are initialized by `copy_nonoverlapping` before `set_len`.
        unsafe {
            let src0 = (*base_ptr.add(base)).get().cast_const();
            std::ptr::copy_nonoverlapping(src0, dst_ptr, first);
            let rem = len - first;
            if rem > 0 {
                let src_wrap = (*base_ptr).get().cast_const();
                std::ptr::copy_nonoverlapping(src_wrap, dst_ptr.add(first), rem);
            }
            dst.set_len(old_len + len);
        }
        self.read_idx
            .0
            .store(r.wrapping_add(len as u64), Ordering::Release);
        true
    }

    /// Consumer: advance read index by up to `n` bytes; returns bytes skipped.
    fn skip_up_to(&self, n: usize) -> usize {
        let r = self.read_idx.0.load(Ordering::Relaxed);
        let w = self.write_idx.0.load(Ordering::Acquire);
        let skip = n.min(w.wrapping_sub(r) as usize);
        if skip > 0 {
            self.read_idx
                .0
                .store(r.wrapping_add(skip as u64), Ordering::Release);
        }
        skip
    }

    /// Consumer: jump `read_idx` forward to `target` if `r < target <= w`.
    /// Returns `true` if `read_idx` actually advanced.
    fn advance_read_to(&self, target: u64) -> bool {
        let r = self.read_idx.0.load(Ordering::Relaxed);
        let w = self.write_idx.0.load(Ordering::Acquire);
        let delta = target.wrapping_sub(r);
        let avail = w.wrapping_sub(r);
        if delta != 0 && delta <= avail {
            self.read_idx.0.store(target, Ordering::Release);
            true
        } else {
            false
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct MicJitterStats {
    underruns: u64,
    overruns: u64,
    drift_trims: u64,
    prefill_bytes: usize,
    buffered_bytes: usize,
}

struct MicShared {
    ring: SpscRing,
    reset_to_idx: std::sync::atomic::AtomicU64,
    streaming: AtomicBool,
    min_prefill: usize,
    epoch_origin: std::time::Instant,
    last_push_ns: std::sync::atomic::AtomicU64,
    underruns: std::sync::atomic::AtomicU64,
    overruns: std::sync::atomic::AtomicU64,
    drift_trims: std::sync::atomic::AtomicU64,
    prefill_bytes: std::sync::atomic::AtomicUsize,
    buffered_bytes: std::sync::atomic::AtomicUsize,
}

impl MicShared {
    #[cfg(test)]
    fn new(streaming: bool) -> Self {
        Self::new_with_prefill(streaming, MIC_MIN_PREFILL)
    }

    fn new_with_prefill(streaming: bool, min_prefill: usize) -> Self {
        let clamped = min_prefill.clamp(AUDIO_FRAME_BYTES, MIC_MAX_PREFILL);
        Self {
            ring: SpscRing::new(),
            reset_to_idx: std::sync::atomic::AtomicU64::new(0),
            streaming: AtomicBool::new(streaming),
            min_prefill: clamped,
            epoch_origin: std::time::Instant::now(),
            last_push_ns: std::sync::atomic::AtomicU64::new(u64::MAX),
            underruns: std::sync::atomic::AtomicU64::new(0),
            overruns: std::sync::atomic::AtomicU64::new(0),
            drift_trims: std::sync::atomic::AtomicU64::new(0),
            prefill_bytes: std::sync::atomic::AtomicUsize::new(clamped),
            buffered_bytes: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    #[inline]
    fn record_push(&self, now: std::time::Instant) {
        let ns = now
            .saturating_duration_since(self.epoch_origin)
            .as_nanos()
            .min(u128::from(u64::MAX - 1)) as u64;
        self.last_push_ns.store(ns, Ordering::Release);
    }

    #[inline]
    fn push_was_recent(&self, now: std::time::Instant, window: std::time::Duration) -> bool {
        let last = self.last_push_ns.load(Ordering::Acquire);
        if last == u64::MAX {
            return false;
        }
        let now_ns = now
            .saturating_duration_since(self.epoch_origin)
            .as_nanos()
            .min(u128::from(u64::MAX - 1)) as u64;
        now_ns.saturating_sub(last) <= window.as_nanos() as u64
    }

    fn stats(&self) -> MicJitterStats {
        MicJitterStats {
            underruns: self.underruns.load(Ordering::Relaxed),
            overruns: self.overruns.load(Ordering::Relaxed),
            drift_trims: self.drift_trims.load(Ordering::Relaxed),
            prefill_bytes: self.prefill_bytes.load(Ordering::Relaxed),
            buffered_bytes: self.buffered_bytes.load(Ordering::Relaxed),
        }
    }
}

/// Producer half of the lock-free headset microphone jitter buffer (Tokio receiver task).
struct MicProducer {
    shared: Arc<MicShared>,
    staging: Vec<u8>,
    last_push: Option<std::time::Instant>,
}

impl MicProducer {
    fn new(shared: Arc<MicShared>) -> Self {
        let cap = shared.min_prefill;
        Self {
            shared,
            staging: Vec::with_capacity(cap),
            last_push: None,
        }
    }

    /// Push a batch of incoming PCM packets without taking any lock. Returns bytes discarded.
    fn push(&mut self, packets: &[Bytes], now: std::time::Instant) -> usize {
        let received: usize = packets.iter().map(Bytes::len).sum();
        if packets.len() == MIC_INBOX_PACKETS {
            let dropped = received + self.staging.len();
            self.staging.clear();
            self.shared
                .reset_to_idx
                .store(self.shared.ring.write_pos(), Ordering::Release);
            self.last_push = Some(now);
            self.shared.record_push(now);
            return dropped;
        }

        let mut dropped = 0;
        if self
            .last_push
            .is_some_and(|prev| now.saturating_duration_since(prev) >= MIC_STALE_GAP)
        {
            dropped += self.staging.len();
            self.staging.clear();
            self.shared
                .reset_to_idx
                .store(self.shared.ring.write_pos(), Ordering::Release);
        }

        let valid = |p: &Bytes| {
            !p.is_empty() && p.len().is_multiple_of(MIC_SAMPLE_BYTES) && p.len() <= AUDIO_SPSC_CAP
        };

        let streaming = self.shared.streaming.load(Ordering::Acquire);
        let mut any_valid = false;
        let min_prefill = self.shared.min_prefill;
        if !streaming {
            for p in packets {
                if !valid(p) {
                    dropped += p.len();
                    continue;
                }
                any_valid = true;
                if p.len() >= min_prefill {
                    let start = (p.len() - min_prefill) & !(MIC_SAMPLE_BYTES - 1);
                    dropped += self.staging.len() + start;
                    self.staging.clear();
                    self.staging.extend_from_slice(&p[start..]);
                } else {
                    let total = self.staging.len() + p.len();
                    if total > min_prefill {
                        let excess = (total - min_prefill) & !(MIC_SAMPLE_BYTES - 1);
                        let drop = excess.min(self.staging.len());
                        self.staging.drain(..drop);
                        dropped += drop;
                    }
                    self.staging.extend_from_slice(p);
                }
            }
        } else {
            if !self.staging.is_empty() {
                if !self.shared.ring.push_exact(&self.staging) {
                    dropped += self.staging.len();
                    self.shared.overruns.fetch_add(1, Ordering::Relaxed);
                }
                self.staging.clear();
            }
            for p in packets {
                if !valid(p) {
                    dropped += p.len();
                    continue;
                }
                any_valid = true;
                if !self.shared.ring.push_exact(p) {
                    dropped += p.len();
                    self.shared.overruns.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        if any_valid {
            self.last_push = Some(now);
            self.shared.record_push(now);
        }
        dropped
    }

    fn stats(&self) -> MicJitterStats {
        let mut s = self.shared.stats();
        if !self.shared.streaming.load(Ordering::Relaxed) {
            s.buffered_bytes = self.staging.len();
        }
        s
    }
}

/// Wait-free RT consumer half of the headset microphone jitter buffer (`mic_pull_cb`).
struct MicConsumer {
    shared: Arc<MicShared>,
    priming: bool,
    discontinuity: bool,
    last_sample: [i16; 2],
    prefill: usize,
    max_quantum: usize,
    last_underrun: Option<std::time::Instant>,
    drift_window_start: Option<std::time::Instant>,
    drift_min_level: usize,
}

impl MicConsumer {
    fn new(shared: Arc<MicShared>) -> Self {
        let min_prefill = shared.min_prefill;
        Self {
            shared,
            priming: true,
            discontinuity: true,
            last_sample: [0, 0],
            prefill: min_prefill,
            max_quantum: 0,
            last_underrun: None,
            drift_window_start: None,
            drift_min_level: usize::MAX,
        }
    }

    fn effective_prefill(&self) -> usize {
        self.prefill
            .max((self.max_quantum + AUDIO_FRAME_BYTES).min(AUDIO_SPSC_CAP / 2))
            & !(MIC_SAMPLE_BYTES - 1)
    }

    fn max_buffered(&self) -> usize {
        (self.effective_prefill() + MIC_EXTRA_HEADROOM).min(AUDIO_SPSC_CAP)
            & !(MIC_SAMPLE_BYTES - 1)
    }

    fn reset_state(&mut self) {
        self.priming = true;
        self.discontinuity = true;
        self.drift_window_start = None;
        self.drift_min_level = usize::MAX;
    }

    /// Fill `dst` with stereo s16le PCM for one PipeWire RT cycle (wait-free, zero alloc).
    fn pull(&mut self, dst: &mut [u8], now: std::time::Instant) {
        let req = dst.len() & !(MIC_SAMPLE_BYTES - 1);
        if req < dst.len() {
            dst[req..].fill(0);
        }
        if req == 0 {
            return;
        }
        self.max_quantum = self.max_quantum.max(req);
        let eff_prefill = self.effective_prefill();

        let reset_to = self.shared.reset_to_idx.load(Ordering::Acquire);
        if self.shared.ring.advance_read_to(reset_to) {
            self.reset_state();
        }

        let max_buf = self.max_buffered();
        let mut avail = self.shared.ring.consumer_available();
        if avail > max_buf {
            let target = (eff_prefill + AUDIO_FRAME_BYTES).min(AUDIO_SPSC_CAP);
            let excess = avail.saturating_sub(target) & !(MIC_SAMPLE_BYTES - 1);
            if self.shared.ring.skip_up_to(excess) > 0 {
                self.discontinuity = true;
                self.shared.overruns.fetch_add(1, Ordering::Relaxed);
                self.drift_window_start = None;
                self.drift_min_level = usize::MAX;
                avail = self.shared.ring.consumer_available();
            }
        }

        if self.priming {
            if avail < eff_prefill {
                dst[..req].fill(0);
                self.last_sample = [0, 0];
                self.shared.prefill_bytes.store(eff_prefill, Ordering::Relaxed);
                self.shared.buffered_bytes.store(avail, Ordering::Relaxed);
                return;
            }
            self.priming = false;
            self.discontinuity = true;
            self.drift_window_start = Some(now);
            self.drift_min_level = usize::MAX;
        }

        if avail >= req {
            let ok = self.shared.ring.pop_exact(&mut dst[..req]);
            debug_assert!(ok);
            if self.discontinuity {
                ramp_from_sample(&mut dst[..req], self.last_sample);
                self.discontinuity = false;
            }
            self.last_sample = read_last_stereo_sample(&dst[..req]);
            let remaining = self.shared.ring.consumer_available();

            // Track the lowest post-pull fill over 4 s so sustained clock drift is trimmed
            // smoothly without false-triggering on transient Wi-Fi bursts.
            match self.drift_window_start {
                None => {
                    self.drift_window_start = Some(now);
                    self.drift_min_level = remaining;
                }
                Some(start) => {
                    self.drift_min_level = self.drift_min_level.min(remaining);
                    if now.saturating_duration_since(start) >= MIC_DRIFT_WINDOW {
                        if self.drift_min_level >= eff_prefill + 2 * AUDIO_FRAME_BYTES {
                            let trim =
                                (self.drift_min_level - eff_prefill) & !(MIC_SAMPLE_BYTES - 1);
                            if self.shared.ring.skip_up_to(trim) > 0 {
                                self.discontinuity = true;
                                self.shared.drift_trims.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        self.drift_window_start = Some(now);
                        self.drift_min_level = usize::MAX;
                    }
                }
            }

            if let Some(last_u) = self.last_underrun
                && now.saturating_duration_since(last_u) >= MIC_PREFILL_DECAY
                && self.prefill > self.shared.min_prefill
            {
                self.prefill = self
                    .prefill
                    .saturating_sub(AUDIO_FRAME_BYTES)
                    .max(self.shared.min_prefill);
                self.last_underrun = Some(now);
            }
            self.shared
                .prefill_bytes
                .store(self.effective_prefill(), Ordering::Relaxed);
            self.shared
                .buffered_bytes
                .store(self.shared.ring.consumer_available(), Ordering::Relaxed);
        } else {
            let take = avail & !(MIC_SAMPLE_BYTES - 1);
            if take > 0 {
                let ok = self.shared.ring.pop_exact(&mut dst[..take]);
                debug_assert!(ok);
                if self.discontinuity {
                    ramp_from_sample(&mut dst[..take], self.last_sample);
                }
                fade_out_to_zero(&mut dst[..take]);
            }
            dst[take..req].fill(0);
            self.last_sample = [0, 0];
            self.reset_state();
            self.shared.underruns.fetch_add(1, Ordering::Relaxed);
            if self.shared.push_was_recent(now, MIC_ACTIVE_PUSH_WINDOW) {
                self.prefill = (self.prefill + AUDIO_FRAME_BYTES).min(MIC_MAX_PREFILL);
                self.last_underrun = Some(now);
            }
            self.shared
                .prefill_bytes
                .store(self.effective_prefill(), Ordering::Relaxed);
            self.shared
                .buffered_bytes
                .store(self.shared.ring.consumer_available(), Ordering::Relaxed);
        }
    }
}

/// Frames arbitrary PipeWire capture chunks into exact `AUDIO_FRAME_BYTES` PCM packets.
#[cfg(test)]
struct SpeakerFramer {
    buf: Vec<u8>,
}

#[cfg(test)]
impl SpeakerFramer {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(4 * AUDIO_FRAME_BYTES),
        }
    }

    fn clear(&mut self) {
        self.buf.clear();
    }

    fn push(&mut self, mut src: &[u8], mut emit: impl FnMut(Bytes)) {
        while !src.is_empty() {
            if self.buf.is_empty() && src.len() >= AUDIO_FRAME_BYTES {
                emit(Bytes::copy_from_slice(&src[..AUDIO_FRAME_BYTES]));
                src = &src[AUDIO_FRAME_BYTES..];
                continue;
            }
            let need = AUDIO_FRAME_BYTES - self.buf.len();
            let take = need.min(src.len());
            self.buf.extend_from_slice(&src[..take]);
            src = &src[take..];
            if self.buf.len() == AUDIO_FRAME_BYTES {
                emit(Bytes::copy_from_slice(&self.buf));
                self.buf.clear();
            }
        }
    }
}

#[cfg(native_desktop)]
mod native_pw_audio {
    use super::*;
    use std::cell::UnsafeCell;
    use std::ffi::{CString, c_char, c_int, c_void};
    use tokio::sync::Notify;

    unsafe extern "C" {
        fn pico_pw_mic_open(
            target_node: *const c_char,
            rate: u32,
            channels: u32,
            latency_frames: u32,
            pull_cb: extern "C" fn(*mut c_void, *mut u8, usize),
            streaming_cb: extern "C" fn(*mut c_void, c_int),
            dead_cb: extern "C" fn(*mut c_void),
            userdata: *mut c_void,
        ) -> *mut c_void;
        fn pico_pw_mic_close(ptr: *mut c_void);

        fn pico_pw_capture_open(
            target_node: *const c_char,
            rate: u32,
            channels: u32,
            latency_frames: u32,
            push_cb: extern "C" fn(*mut c_void, *const u8, usize),
            dead_cb: extern "C" fn(*mut c_void),
            userdata: *mut c_void,
        ) -> *mut c_void;
        fn pico_pw_capture_close(ptr: *mut c_void);
    }

    struct MicCallbackState {
        // PipeWire guarantees single-threaded `on_process` invocations per stream.
        consumer: UnsafeCell<MicConsumer>,
        shared: Arc<MicShared>,
        dead: Arc<Notify>,
    }

    // SAFETY: `consumer` is accessed exclusively from the stream's single RT callback thread;
    // `shared` and `dead` are Sync.
    unsafe impl Sync for MicCallbackState {}

    extern "C" fn mic_pull_cb(userdata: *mut c_void, dst: *mut u8, bytes: usize) {
        if userdata.is_null() || dst.is_null() || bytes == 0 {
            return;
        }
        // SAFETY: `userdata` lives until `pico_pw_mic_close` finishes stopping the stream,
        // and PipeWire invokes `on_process` strictly single-threaded.
        let state = unsafe { &*(userdata as *const MicCallbackState) };
        let out = unsafe { std::slice::from_raw_parts_mut(dst, bytes) };
        let consumer = unsafe { &mut *state.consumer.get() };
        consumer.pull(out, std::time::Instant::now());
    }

    extern "C" fn mic_streaming_cb(userdata: *mut c_void, streaming: c_int) {
        if userdata.is_null() {
            return;
        }
        // SAFETY: `userdata` lives until `pico_pw_mic_close` finishes stopping the stream.
        let state = unsafe { &*(userdata as *const MicCallbackState) };
        state.shared.streaming.store(streaming != 0, Ordering::Release);
    }

    extern "C" fn mic_dead_cb(userdata: *mut c_void) {
        if userdata.is_null() {
            return;
        }
        // SAFETY: `userdata` lives until `pico_pw_mic_close` finishes stopping the stream.
        let state = unsafe { &*(userdata as *const MicCallbackState) };
        state.dead.notify_one();
    }

    pub struct NativeMicStream {
        ptr: *mut c_void,
        // Dropped only after `pico_pw_mic_close` has returned.
        _state: Box<MicCallbackState>,
    }

    // SAFETY: PipeWire stream handle is synchronized via pw_thread_loop inside native_audio.c.
    unsafe impl Send for NativeMicStream {}

    impl NativeMicStream {
        pub fn open(
            target_node: &str,
            rate: u32,
            channels: u32,
            latency_frames: u32,
            shared: Arc<MicShared>,
            dead: Arc<Notify>,
        ) -> Option<Self> {
            let target = CString::new(target_node).ok()?;
            let mut state = Box::new(MicCallbackState {
                consumer: UnsafeCell::new(MicConsumer::new(Arc::clone(&shared))),
                shared,
                dead,
            });
            let userdata = (&mut *state as *mut MicCallbackState).cast::<c_void>();
            // SAFETY: callbacks only access `state` while the stream is alive; Drop closes first.
            let ptr = unsafe {
                pico_pw_mic_open(
                    target.as_ptr(),
                    rate,
                    channels,
                    latency_frames,
                    mic_pull_cb,
                    mic_streaming_cb,
                    mic_dead_cb,
                    userdata,
                )
            };
            if ptr.is_null() {
                return None;
            }
            Some(Self { ptr, _state: state })
        }
    }

    impl Drop for NativeMicStream {
        fn drop(&mut self) {
            // SAFETY: `ptr` is valid and non-null, and `_state` is dropped after this returns.
            unsafe {
                pico_pw_mic_close(self.ptr);
            }
        }
    }

    pub struct CaptureShared {
        pub ring: SpscRing,
        pub reset_to_idx: std::sync::atomic::AtomicU64,
        pub channel: Arc<AtomicU8>,
        pub paused: Arc<AtomicBool>,
        pub overruns: std::sync::atomic::AtomicU64,
        pub wake: Notify,
        pub dead: Notify,
    }

    impl CaptureShared {
        pub fn new(channel: Arc<AtomicU8>, paused: Arc<AtomicBool>) -> Self {
            Self {
                ring: SpscRing::new(),
                reset_to_idx: std::sync::atomic::AtomicU64::new(0),
                channel,
                paused,
                overruns: std::sync::atomic::AtomicU64::new(0),
                wake: Notify::new(),
                dead: Notify::new(),
            }
        }
    }

    extern "C" fn capture_push_cb(userdata: *mut c_void, src: *const u8, bytes: usize) {
        if userdata.is_null() || src.is_null() || bytes == 0 {
            return;
        }
        // SAFETY: `userdata` lives until `pico_pw_capture_close` finishes stopping the stream.
        let shared = unsafe { &*(userdata as *const CaptureShared) };
        if shared.channel.load(Ordering::Relaxed) == 0 || shared.paused.load(Ordering::Relaxed) {
            shared
                .reset_to_idx
                .store(shared.ring.write_pos(), Ordering::Release);
            return;
        }
        let data = unsafe { std::slice::from_raw_parts(src, bytes) };
        let prev = shared.ring.producer_used();
        let written = shared.ring.push_aligned(data, MIC_SAMPLE_BYTES);
        if written < data.len() {
            shared.overruns.fetch_add(1, Ordering::Relaxed);
        }
        if prev < AUDIO_FRAME_BYTES && prev + written >= AUDIO_FRAME_BYTES {
            shared.wake.notify_one();
        }
    }

    extern "C" fn capture_dead_cb(userdata: *mut c_void) {
        if userdata.is_null() {
            return;
        }
        // SAFETY: `userdata` lives until `pico_pw_capture_close` finishes stopping the stream.
        let shared = unsafe { &*(userdata as *const CaptureShared) };
        shared.dead.notify_one();
    }

    pub struct NativeCaptureStream {
        ptr: *mut c_void,
        // Keep shared alive until after `pico_pw_capture_close` finishes.
        _shared: Arc<CaptureShared>,
    }

    // SAFETY: PipeWire stream handle is synchronized via pw_thread_loop inside native_audio.c.
    unsafe impl Send for NativeCaptureStream {}

    impl NativeCaptureStream {
        pub fn open(
            target_node: Option<&str>,
            rate: u32,
            channels: u32,
            latency_frames: u32,
            shared: Arc<CaptureShared>,
        ) -> Option<Self> {
            let target_c = target_node.and_then(|s| CString::new(s).ok());
            let target_ptr = target_c.as_ref().map_or(std::ptr::null(), |s| s.as_ptr());
            let userdata = Arc::as_ptr(&shared).cast_mut().cast::<c_void>();
            // SAFETY: callbacks only access `shared` while the stream is alive; Drop closes first.
            let ptr = unsafe {
                pico_pw_capture_open(
                    target_ptr,
                    rate,
                    channels,
                    latency_frames,
                    capture_push_cb,
                    capture_dead_cb,
                    userdata,
                )
            };
            if ptr.is_null() {
                return None;
            }
            Some(Self { ptr, _shared: shared })
        }
    }

    impl Drop for NativeCaptureStream {
        fn drop(&mut self) {
            // SAFETY: `ptr` is valid and non-null, and `_shared` is dropped after this returns.
            unsafe {
                pico_pw_capture_close(self.ptr);
            }
        }
    }
}

/// Write PCM to a non-blocking pipe without ever blocking. Chunks of at most `PIPE_BUF` bytes
/// (a multiple of the 4-byte stereo frame) are written atomically, so a full pipe drops whole
/// chunks and never misaligns samples. Returns the bytes dropped, or an error if the pipe broke.
#[cfg(any(not(native_desktop), test))]
fn write_mic_pcm(fd: std::os::fd::RawFd, pcm: &[u8]) -> std::io::Result<usize> {
    const CHUNK: usize = libc::PIPE_BUF;
    const _: () = assert!(CHUNK.is_multiple_of(MIC_SAMPLE_BYTES));
    debug_assert!(pcm.len().is_multiple_of(MIC_SAMPLE_BYTES));
    let mut dropped = 0;
    for chunk in pcm.chunks(CHUNK) {
        loop {
            // SAFETY: `chunk` is a valid buffer for its whole length.
            let n = unsafe { libc::write(fd, chunk.as_ptr().cast(), chunk.len()) };
            if n == chunk.len() as isize {
                break;
            }
            if n >= 0 {
                // Nonblocking writes <= PIPE_BUF are atomic; fail closed if not a pipe.
                return Err(std::io::Error::other("short microphone pipe write"));
            }
            let err = std::io::Error::last_os_error();
            match err.kind() {
                std::io::ErrorKind::Interrupted => continue,
                std::io::ErrorKind::WouldBlock => {
                    dropped += chunk.len();
                    break;
                }
                _ => return Err(err),
            }
        }
    }
    Ok(dropped)
}

/// Spawn desktop audio capture (PC -> HMD speaker) on `channel`.
pub fn spawn_audio_sender(
    sender: PeerSender,
    channel: Arc<AtomicU8>,
    paused: Arc<AtomicBool>,
    mut stop_rx: watch::Receiver<Option<bool>>,
) {
    tokio::spawn(async move {
        loop {
            let Ok(Some(keep_pc)) = stop_rx.wait_for(Option::is_some).await.map(|r| *r) else { break };
            let lock = devices_lock().lock().await;
            match stop_rx.has_changed() {
                Err(_) => break,
                Ok(true) => continue,
                Ok(false) => (),
            }
            let _lease = devices::Lease::acquire(&lock);
            let headset_sink = !keep_pc && devices::ensure_device(DefaultKind::Sink,devices::automatic())
                .await.unwrap_or_else(|err| { warn!(%err, "headset output unavailable"); false });
            drop(lock);
            if !matches!(stop_rx.has_changed(), Ok(false)) { continue; }
            #[cfg(native_desktop)]
            {
                let target = headset_sink.then_some(HEADSET_SPEAKER_NODE);
                let shared = Arc::new(native_pw_audio::CaptureShared::new(
                    Arc::clone(&channel),
                    Arc::clone(&paused),
                ));
                let latency_frames = target_audio_latency_frames(sender.is_usb());
                if let Some(stream) = native_pw_audio::NativeCaptureStream::open(
                    target,
                    AUDIO_SAMPLE_RATE,
                    AUDIO_CHANNELS,
                    latency_frames,
                    Arc::clone(&shared),
                ) {
                    info!(
                        channel = channel.load(Ordering::Relaxed),
                        headset_only = headset_sink,
                        latency_frames,
                        "{}",
                        crate::i18n::tr(
                            "started native PipeWire desktop audio capture (48kHz s16le 2ch)",
                            "已启动原生 PipeWire 桌面音频采集 (48kHz s16le 2ch)",
                        )
                    );
                    if headset_sink {
                        acquire_default(DefaultKind::Sink, HEADSET_SPEAKER_NODE).await;
                    }
                    let publish = tokio::spawn(publish_audio_nodes());
                    let mut slab = bytes::BytesMut::with_capacity(8 * AUDIO_FRAME_BYTES);
                    let mut admitted = 0u64;
                    let mut rejected = 0u64;
                    let mut previous_drops = sender.audio_drops();
                    let mut previous_expired = sender.audio_expired();
                    let mut previous_overruns = shared.overruns.load(Ordering::Relaxed);
                    let mut ticker = tokio::time::interval(std::time::Duration::from_secs(10));
                    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    ticker.tick().await;
                    let reason = loop {
                        tokio::select! {
                            biased;
                            _ = stop_rx.changed() => break "stopped",
                            _ = shared.dead.notified() => break "native PipeWire capture ended",
                            _ = shared.wake.notified() => {
                                let reset_to = shared.reset_to_idx.load(Ordering::Acquire);
                                if shared.ring.advance_read_to(reset_to) {
                                    slab.clear();
                                }
                                let ch = channel.load(Ordering::Relaxed);
                                if ch == 0 || paused.load(Ordering::Relaxed) {
                                    let avail = shared.ring.consumer_available();
                                    shared.ring.skip_up_to(avail);
                                    slab.clear();
                                    continue;
                                }
                                let epoch = sender.audio_epoch();
                                let mut closed = false;
                                while shared.ring.consumer_available() >= AUDIO_FRAME_BYTES {
                                    if slab.capacity() < AUDIO_FRAME_BYTES {
                                        slab.reserve(8 * AUDIO_FRAME_BYTES);
                                    }
                                    let ok = shared.ring.pop_exact_into(&mut slab, AUDIO_FRAME_BYTES);
                                    debug_assert!(ok);
                                    match sender.try_send_audio_at(epoch, ch, slab.split().freeze()) {
                                        Ok(true) => admitted += 1,
                                        Ok(false) => rejected += 1,
                                        Err(_) => {
                                            closed = true;
                                            break;
                                        }
                                    }
                                }
                                if closed {
                                    break "transport closed";
                                }
                            }
                            _ = ticker.tick() => {
                                let ch = channel.load(Ordering::Relaxed);
                                let current = sender.audio_drops();
                                let expired = sender.audio_expired();
                                let overruns = shared.overruns.load(Ordering::Relaxed);
                                let queue_dropped = current.wrapping_sub(previous_drops);
                                let age_dropped = expired.wrapping_sub(previous_expired);
                                let ring_overruns = overruns.wrapping_sub(previous_overruns);
                                let dropped = queue_dropped + rejected;
                                if dropped > 0 || ring_overruns > 0 {
                                    warn!(channel = ch, admitted, dropped, queue_dropped, expired = age_dropped, overflow = queue_dropped.saturating_sub(age_dropped), ring_overruns, rejected, "{}", crate::i18n::tr("desktop audio frames dropped in the last 10 s", "过去 10 秒内发生桌面音频丢帧"));
                                } else if admitted > 0 {
                                    debug!(channel = ch, admitted, "{}", crate::i18n::tr("desktop audio frames queued in the last 10 s", "过去 10 秒内入队的桌面音频帧"));
                                }
                                previous_drops = current;
                                previous_expired = expired;
                                previous_overruns = overruns;
                                (admitted, rejected) = (0, 0);
                            }
                        }
                    };
                    publish.abort();
                    let _ = publish.await;
                    drop(stream);
                    info!(
                        channel = channel.load(Ordering::Relaxed),
                        reason, "{}", crate::i18n::tr("PipeWire desktop audio capture stopped", "PipeWire 桌面音频采集已停止")
                    );
                    if headset_sink {
                        release_default(DefaultKind::Sink, HEADSET_SPEAKER_NODE).await;
                    }
                    if reason == "stopped" { continue; }
                } else {
                    warn!(
                        channel = channel.load(Ordering::Relaxed),
                        "{}",
                        crate::i18n::tr(
                            "native PipeWire capture unavailable; audio sender idle",
                            "原生 PipeWire 采集不可用；音频发送器处于空闲状态",
                        )
                    );
                }
            }
            #[cfg(not(native_desktop))]
            {
                let mut cmd = Command::new("pw-cat");
                cmd.args([
                    "--record",
                    "--raw",
                    "--format=s16",
                    "--rate=48000",
                    "--channels=2",
                    "--latency=10ms",
                    "-P",
                ]);
                // Record a sink's monitor: the "PICO Headset" sink apps play into, or (keep_pc_output)
                // whatever the PC plays on its default sink, whose speakers keep playing.
                cmd.arg("stream.capture.sink=true");
                if headset_sink {
                    cmd.arg(format!("--target={HEADSET_SPEAKER_NODE}"));
                }
                die_with_parent(&mut cmd);
                let child = cmd
                    .arg("-")
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::null())
                    .kill_on_drop(true)
                    .spawn();

                match child {
                    Ok(mut proc) => {
                        info!(
                            channel = channel.load(Ordering::Relaxed),
                            headset_only = headset_sink,
                            "{}",
                            crate::i18n::tr(
                                "started PipeWire desktop audio capture (48kHz s16le 2ch)",
                                "已启动 PipeWire 桌面音频采集 (48kHz s16le 2ch)",
                            )
                        );
                        if headset_sink {
                            acquire_default(DefaultKind::Sink, HEADSET_SPEAKER_NODE).await;
                        }
                        let publish = tokio::spawn(publish_audio_nodes());
                        let reason = forward_speaker(
                            proc.stdout.take().unwrap(), &sender, &channel, &paused, &mut stop_rx,
                        ).await;
                        publish.abort();
                        let _ = publish.await;
                        let _ = proc.kill().await;
                        info!(
                            channel = channel.load(Ordering::Relaxed),
                            reason, "{}", crate::i18n::tr("PipeWire desktop audio capture stopped", "PipeWire 桌面音频采集已停止")
                        );
                        if headset_sink {
                            release_default(DefaultKind::Sink, HEADSET_SPEAKER_NODE).await;
                        }
                        if reason == "stopped" { continue; }
                    }
                    Err(e) => {
                        warn!(
                            channel = channel.load(Ordering::Relaxed),
                            err = %e,
                            "{}",
                            crate::i18n::tr("pw-cat unavailable; audio sender idle", "pw-cat 不可用；音频发送器处于空闲状态")
                        );
                    }
                }
            }
            drop(_lease);
            // Capture EOF must not spin or re-acquire the default until resume.
            if stop_rx.changed().await.is_err() { break; }
        }
    });
}

/// Keep reading the monitor while paused or waiting for the remote channel.
/// Split owned PCM directly from a small slab instead of copying each frame.
#[cfg(any(not(native_desktop), test))]
async fn forward_speaker(
    mut capture: impl tokio::io::AsyncRead + Unpin,
    sender: &PeerSender,
    channel: &AtomicU8,
    paused: &AtomicBool,
    stop: &mut watch::Receiver<Option<bool>>,
) -> &'static str {
    let mut pcm = bytes::BytesMut::with_capacity(4 * AUDIO_FRAME_BYTES);
    let mut admitted = 0u64;
    let mut rejected = 0u64;
    let mut previous_drops = sender.audio_drops();
    let mut previous_expired = sender.audio_expired();
    let mut window = std::time::Instant::now();
    loop {
        let epoch = sender.audio_epoch();
        if stop.has_changed().unwrap_or(true) {
            return "stopped";
        }
        if pcm.capacity() < AUDIO_FRAME_BYTES {
            pcm.reserve(4 * AUDIO_FRAME_BYTES);
        }
        // Capture may fragment at any byte. Never send a partial frame or one
        // that crossed a pause, channel reassignment, stop or reconnect.
        let mut reader = (&mut capture).take(AUDIO_FRAME_BYTES as u64);
        while pcm.len() < AUDIO_FRAME_BYTES {
            tokio::select! {
                biased;
                _ = stop.changed() => return "stopped",
                res = reader.read_buf(&mut pcm) => match res {
                    Ok(0) => return "pw-cat capture ended",
                    Ok(_) => {}
                    Err(e) => {
                        debug!("{}", crate::tr_fmt!("PipeWire audio capture read failed: {e}", "读取 PipeWire 采集音频失败：{e}"));
                        return "pw-cat capture ended";
                    }
                }
            }
        }
        let ch = channel.load(Ordering::Relaxed);
        if ch == 0 || paused.load(Ordering::Relaxed) {
            pcm.clear();
            continue;
        }
        match sender.try_send_audio_at(epoch, ch, pcm.split().freeze()) {
            Ok(true) => admitted += 1,
            Ok(false) => rejected += 1,
            Err(_) => return "transport closed",
        }
        if window.elapsed() >= std::time::Duration::from_secs(10) {
            let current = sender.audio_drops();
            let expired = sender.audio_expired();
            let queue_dropped = current.wrapping_sub(previous_drops);
            let age_dropped = expired.wrapping_sub(previous_expired);
            let dropped = queue_dropped + rejected;
            if dropped > 0 {
                warn!(channel = ch, admitted, dropped, queue_dropped, expired = age_dropped, overflow = queue_dropped.saturating_sub(age_dropped), rejected, "{}", crate::i18n::tr("desktop audio frames dropped in the last 10 s", "过去 10 秒内发生桌面音频丢帧"));
            } else {
                debug!(channel = ch, admitted, "{}", crate::i18n::tr("desktop audio frames queued in the last 10 s", "过去 10 秒内入队的桌面音频帧"));
            }
            previous_drops = current;
            previous_expired = expired;
            (admitted, rejected) = (0, 0);
            window = std::time::Instant::now();
        }
    }
}

#[cfg(test)]
mod speaker_tests {
    use super::*;
    use crate::transport::tcp::spawn_tcp_transport;
    use tokio::io::AsyncWriteExt;
    use tokio::net::{TcpListener, TcpStream};

    #[tokio::test]
    async fn fragmented_monitor_pcm_reaches_tcp_only_on_active_remote_channel() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (server, addr) = listener.accept().await.unwrap();
        let (sender, _rx) = spawn_tcp_transport(server, addr);
        let (stop, mut rx) = watch::channel(Some(false));
        let ch = AtomicU8::new(0);
        let paused = AtomicBool::new(false);
        let silence = [0u8; AUDIO_FRAME_BYTES];
        forward_speaker(&silence[..], &sender, &ch, &paused, &mut rx).await;
        ch.store(9, Ordering::Relaxed);
        paused.store(true, Ordering::Relaxed);
        forward_speaker(&silence[..], &sender, &ch, &paused, &mut rx).await;
        paused.store(false, Ordering::Relaxed);
        let pcm: Vec<u8> = (0..AUDIO_FRAME_BYTES).map(|i| i as u8).collect();
        let (mut source, capture) = tokio::io::duplex(73);
        let work = forward_speaker(capture, &sender, &ch, &paused, &mut rx);
        let check = async {
            source.write_all(&pcm).await.unwrap();
            let mut frame = [0u8; 5 + AUDIO_FRAME_BYTES];
            client.read_exact(&mut frame).await.unwrap();
            assert_eq!(&frame[..5], &[9, 0, 0, 7, 128]);
            assert_eq!(&frame[5..], &pcm);
            source.write_all(&pcm[..17]).await.unwrap();
            stop.send(None).unwrap();
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let (reason, ()) = tokio::join!(work, check);
            assert_eq!(reason, "stopped");
        }).await.unwrap();
    }
}

/// Spawn headset microphone receiver (HMD mic -> "PICO Headset Microphone" input device).
pub fn spawn_audio_receiver(
    mut rx: mpsc::Receiver<Bytes>,
    mut stop_rx: watch::Receiver<Option<bool>>,
    is_usb: bool,
) {
    tokio::spawn(async move {
        loop {
            let Ok(Some(keep_pc)) = stop_rx.wait_for(Option::is_some).await.map(|r| *r) else { break };
            let lock = devices_lock().lock().await;
            match stop_rx.has_changed() {
                Err(_) => break,
                Ok(true) => continue,
                Ok(false) => (),
            }
            // Don't replay the old session's microphone inbox on resume.
            for _ in 0..MIC_INBOX_PACKETS { if rx.try_recv().is_err() { break; } }
            let _lease = devices::Lease::acquire(&lock);
            let mic_ready = match devices::ensure_device(DefaultKind::Source, devices::automatic()).await {
                Ok(ready) => ready,
                Err(err) => {
                    warn!(%err, "microphone device unavailable");
                    false
                }
            };
            drop(lock);
            if stop_rx.has_changed().unwrap_or(true) { continue; }
            #[cfg(native_desktop)]
            {
                let min_prefill = if is_usb { MIC_USB_MIN_PREFILL } else { MIC_MIN_PREFILL };
                let shared = Arc::new(MicShared::new_with_prefill(false, min_prefill));
                let mut producer = MicProducer::new(Arc::clone(&shared));
                let dead = Arc::new(tokio::sync::Notify::new());
                let mic_latency_frames = target_audio_latency_frames(is_usb);
                let mut stream = if mic_ready {
                    let s = native_pw_audio::NativeMicStream::open(
                        HEADSET_MIC_NODE,
                        AUDIO_SAMPLE_RATE,
                        AUDIO_CHANNELS,
                        mic_latency_frames,
                        Arc::clone(&shared),
                        Arc::clone(&dead),
                    );
                    if s.is_none() {
                        warn!("{}", crate::i18n::tr("native PipeWire microphone stream unavailable", "原生 PipeWire 麦克风流不可用"));
                    }
                    s
                } else {
                    None
                };
                let active = stream.is_some();
                if active {
                    info!(
                        default_input = !keep_pc,
                        "{}", crate::i18n::tr("started PICO headset microphone source", "已启动 PICO 头显麦克风音频源")
                    );
                    if !keep_pc {
                        acquire_default(DefaultKind::Source, HEADSET_MIC_NODE).await;
                    }
                }
                let mut mic_bytes: u64 = 0;
                let mut dropped_bytes: u64 = 0;
                let mut win_start = std::time::Instant::now();
                let mut win_pkts: u32 = 0;
                let mut win_dropped: u64 = 0;
                let mut win_max_gap = std::time::Duration::ZERO;
                let mut last_pkt: Option<std::time::Instant> = None;
                let mut batch = Vec::with_capacity(MIC_INBOX_PACKETS);

                loop {
                    tokio::select! {
                        biased;
                        _ = stop_rx.changed() => break,
                        _ = dead.notified(), if stream.is_some() => {
                            warn!("{}", crate::i18n::tr("headset microphone PipeWire stream stopped", "头显麦克风 PipeWire 流已停止"));
                            stream = None;
                        }
                        count = rx.recv_many(&mut batch, MIC_INBOX_PACKETS) => {
                            if count == 0 { break; }
                            if mic_bytes == 0 {
                                debug!(bytes = batch[0].len(), "{}", crate::i18n::tr("first headset microphone audio received", "已收到首包头显麦克风音频"));
                            }
                            mic_bytes += batch.iter().map(Bytes::len).sum::<usize>() as u64;
                            let now = std::time::Instant::now();
                            if let Some(prev) = last_pkt.replace(now) {
                                win_max_gap = win_max_gap.max(now - prev);
                            }
                            win_pkts += count as u32;
                            let dropped = producer.push(&batch, now);
                            dropped_bytes += dropped as u64;
                            win_dropped += dropped as u64;
                            if now - win_start >= std::time::Duration::from_secs(10) {
                                let stats = producer.stats();
                                debug!(
                                    packets = win_pkts,
                                    dropped_bytes = win_dropped,
                                    underruns = stats.underruns,
                                    overruns = stats.overruns,
                                    drift_trims = stats.drift_trims,
                                    prefill_ms = (stats.prefill_bytes / MIC_SAMPLE_BYTES) as u64 * 1000 / AUDIO_SAMPLE_RATE as u64,
                                    buffered_ms = (stats.buffered_bytes / MIC_SAMPLE_BYTES) as u64 * 1000 / AUDIO_SAMPLE_RATE as u64,
                                    max_gap_ms = win_max_gap.as_millis() as u64,
                                    "{}", crate::i18n::tr("headset microphone 10 s stats", "头显麦克风统计（最近 10 秒）")
                                );
                                win_start = now;
                                win_pkts = 0;
                                win_dropped = 0;
                                win_max_gap = std::time::Duration::ZERO;
                            }
                            batch.clear();
                        }
                    }
                }
                if active && !keep_pc {
                    release_default(DefaultKind::Source, HEADSET_MIC_NODE).await;
                }
                drop(stream);
                if rx.is_closed() { break; }
                debug!(
                    mic_bytes,
                    dropped_bytes, "{}", crate::i18n::tr("headset microphone receiver stopped", "头显麦克风接收已停止")
                );
            }
            #[cfg(not(native_desktop))]
            {
                use std::os::fd::AsRawFd;
                let mut proc_opt = if mic_ready {
                    let mut cmd = Command::new("pw-cat");
                    cmd.args([
                        "--playback",
                        "--raw",
                        "--format=s16",
                        "--rate=48000",
                        "--channels=2",
                        "--latency=10ms",
                        "-P",
                        "node.autoconnect=false node.name=pico-headset-mic-feed",
                        "-",
                    ]);
                    die_with_parent(&mut cmd);
                    cmd.stdin(std::process::Stdio::piped())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .kill_on_drop(true)
                        .spawn()
                        .map_err(|e| warn!(err = %e, "{}", crate::i18n::tr("pw-cat unavailable for headset microphone", "pw-cat 不可用，头显麦克风未启动")))
                        .ok()
                } else {
                    None
                };
                let link_task = proc_opt.as_ref().map(|_| {
                    tokio::spawn(async {
                        let (mut fl, mut fr) = (false, false);
                        for _ in 0..20 {
                            if !fl {
                                fl = Command::new("pw-link")
                                    .args([
                                        "pico-headset-mic-feed:output_FL",
                                        &format!("{HEADSET_MIC_NODE}:input_FL"),
                                    ])
                                    .stdout(std::process::Stdio::null())
                                    .stderr(std::process::Stdio::null())
                                    .kill_on_drop(true)
                                    .status()
                                    .await
                                    .is_ok_and(|s| s.success());
                            }
                            if !fr {
                                fr = Command::new("pw-link")
                                    .args([
                                        "pico-headset-mic-feed:output_FR",
                                        &format!("{HEADSET_MIC_NODE}:input_FR"),
                                    ])
                                    .stdout(std::process::Stdio::null())
                                    .stderr(std::process::Stdio::null())
                                    .kill_on_drop(true)
                                    .status()
                                    .await
                                    .is_ok_and(|s| s.success());
                            }
                            if fl && fr {
                                break;
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        }
                    })
                });
                let stdin = proc_opt.as_mut().and_then(|p| p.stdin.take());
                let mut mic_fd = stdin.as_ref().map(|s| s.as_raw_fd());
                if let Some(fd) = mic_fd {
                    // SAFETY: plain fcntl calls on a pipe fd we own.
                    unsafe {
                        let flags = libc::fcntl(fd, libc::F_GETFL);
                        if flags >= 0 {
                            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                        }
                        libc::fcntl(fd, libc::F_SETPIPE_SZ, 32768);
                    }
                }
                if proc_opt.is_some() {
                    info!(
                        default_input = !keep_pc,
                        "{}", crate::i18n::tr("started PICO headset microphone source", "已启动 PICO 头显麦克风音频源")
                    );
                    if !keep_pc {
                        acquire_default(DefaultKind::Source, HEADSET_MIC_NODE).await;
                    }
                }
                let mut mic_bytes: u64 = 0;
                let mut dropped_bytes: u64 = 0;
                let mut win_start = std::time::Instant::now();
                let mut win_pkts: u32 = 0;
                let mut win_dropped: u64 = 0;
                let mut win_max_gap = std::time::Duration::ZERO;
                let mut last_pkt: Option<std::time::Instant> = None;
                let mut batch = Vec::with_capacity(MIC_INBOX_PACKETS);

                loop {
                    tokio::select! {
                        biased;
                        _ = stop_rx.changed() => break,
                        count = rx.recv_many(&mut batch, MIC_INBOX_PACKETS) => {
                            if count == 0 { break; }
                            if mic_bytes == 0 {
                                debug!(bytes = batch[0].len(), "{}", crate::i18n::tr("first headset microphone audio received", "已收到首包头显麦克风音频"));
                            }
                            mic_bytes += batch.iter().map(Bytes::len).sum::<usize>() as u64;
                            let now = std::time::Instant::now();
                            if let Some(prev) = last_pkt.replace(now) {
                                win_max_gap = win_max_gap.max(now - prev);
                            }
                            win_pkts += count as u32;
                            if let Some(fd) = mic_fd {
                                if batch.len() == MIC_INBOX_PACKETS {
                                    let d = batch.iter().map(Bytes::len).sum::<usize>() as u64;
                                    dropped_bytes += d;
                                    win_dropped += d;
                                } else {
                                    for p in &batch {
                                        if p.is_empty() || !p.len().is_multiple_of(MIC_SAMPLE_BYTES) {
                                            dropped_bytes += p.len() as u64;
                                            win_dropped += p.len() as u64;
                                            continue;
                                        }
                                        match write_mic_pcm(fd, p) {
                                            Ok(n) => {
                                                dropped_bytes += n as u64;
                                                win_dropped += n as u64;
                                            }
                                            Err(e) => {
                                                debug!("{}", crate::tr_fmt!("headset microphone pipe closed: {e}", "头显麦克风管道已关闭：{e}"));
                                                mic_fd = None;
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                            if now - win_start >= std::time::Duration::from_secs(10) {
                                debug!(
                                    packets = win_pkts,
                                    dropped_bytes = win_dropped,
                                    max_gap_ms = win_max_gap.as_millis() as u64,
                                    "{}", crate::i18n::tr("headset microphone 10 s stats", "头显麦克风统计（最近 10 秒）")
                                );
                                win_start = now;
                                win_pkts = 0;
                                win_dropped = 0;
                                win_max_gap = std::time::Duration::ZERO;
                            }
                            batch.clear();
                        }
                    }
                }
                if proc_opt.is_some() && !keep_pc {
                    release_default(DefaultKind::Source, HEADSET_MIC_NODE).await;
                }
                if let Some(task) = link_task {
                    task.abort();
                    let _ = task.await;
                }
                drop(stdin);
                if let Some(mut p) = proc_opt {
                    let _ = p.kill().await;
                }
                if rx.is_closed() { break; }
                debug!(
                    mic_bytes,
                    dropped_bytes, "{}", crate::i18n::tr("headset microphone receiver stopped", "头显麦克风接收已停止")
                );
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lock-free test harness wrapping `MicProducer` + `MicConsumer`.
    struct MicJitterBuffer {
        producer: MicProducer,
        consumer: MicConsumer,
    }

    impl MicJitterBuffer {
        fn new() -> Self {
            Self::with_streaming(true)
        }

        fn with_streaming(streaming: bool) -> Self {
            let shared = Arc::new(MicShared::new(streaming));
            Self {
                producer: MicProducer::new(Arc::clone(&shared)),
                consumer: MicConsumer::new(shared),
            }
        }

        fn push(&mut self, packets: &[Bytes], now: std::time::Instant) -> usize {
            self.producer.push(packets, now)
        }

        fn pull(&mut self, dst: &mut [u8], now: std::time::Instant) {
            self.consumer.pull(dst, now);
        }

        fn effective_prefill(&self) -> usize {
            self.consumer.effective_prefill()
        }

        fn max_buffered(&self) -> usize {
            self.consumer.max_buffered()
        }

        fn prefill(&self) -> usize {
            self.consumer.prefill
        }

        fn stats(&self) -> MicJitterStats {
            self.producer.stats()
        }
    }

    fn constant_pcm(sample: i16, len: usize) -> Bytes {
        let mut out = Vec::with_capacity(len);
        for _ in 0..len / MIC_SAMPLE_BYTES {
            out.extend_from_slice(&sample.to_le_bytes());
            out.extend_from_slice(&sample.to_le_bytes());
        }
        Bytes::from(out)
    }

    fn sample_at(buf: &[u8], frame: usize) -> i16 {
        let o = frame * MIC_SAMPLE_BYTES;
        i16::from_le_bytes([buf[o], buf[o + 1]])
    }

    #[test]
    fn playback_falls_back_only_to_non_headset_sinks() {
        let sinks = "0\tpico_headset_speaker\tVirtual\n1\tanalog\tDriver\n2\thdmi\tDriver\n3\tpico_headset_mic\tVirtual";
        assert_eq!(previous_sink(sinks, Some("hdmi")), Some("hdmi"));
        assert_eq!(previous_sink(sinks, Some("removed")), Some("analog"));
        assert_eq!(previous_sink("0\tpico_headset_speaker\n1\tpico_headset_mic", None), None);
    }

    #[test]
    fn mic_jitter_prefills_20ms_and_fades_in_from_silence() {
        let mut jb = MicJitterBuffer::new();
        let now = std::time::Instant::now();
        let mut out = vec![9u8; AUDIO_FRAME_BYTES];

        // First 10 ms packet stays primed -> silence output.
        assert_eq!(jb.push(&[constant_pcm(10_000, AUDIO_FRAME_BYTES)], now), 0);
        jb.pull(&mut out, now);
        assert!(out.iter().all(|&b| b == 0));

        // Second 10 ms packet meets 20 ms prefill -> starts playing with a 2 ms ramp from 0.
        assert_eq!(jb.push(&[constant_pcm(10_000, AUDIO_FRAME_BYTES)], now), 0);
        jb.pull(&mut out, now);
        assert!(sample_at(&out, 0) > 0 && sample_at(&out, 0) < 1_000);
        assert_eq!(sample_at(&out, MIC_RAMP_FRAMES - 1), 10_000);
        assert_eq!(sample_at(&out, 479), 10_000);

        // Next pull continues seamlessly with no ramp.
        jb.pull(&mut out, now);
        assert_eq!(sample_at(&out, 0), 10_000);
        assert_eq!(jb.stats().underruns, 0);
    }

    #[test]
    fn target_audio_latency_frames_prefers_5ms_on_usb() {
        assert_eq!(target_audio_latency_frames_with_override(true, None), 240);
        assert_eq!(target_audio_latency_frames_with_override(false, None), 480);
        assert_eq!(target_audio_latency_frames_with_override(true, Some(320)), 320);
        assert_eq!(target_audio_latency_frames_with_override(false, Some(64)), 128);
        assert_eq!(target_audio_latency_frames_with_override(false, Some(2000)), 960);
    }

    #[test]
    fn mic_usb_starts_with_10ms_prefill() {
        let shared = Arc::new(MicShared::new_with_prefill(true, MIC_USB_MIN_PREFILL));
        let consumer = MicConsumer::new(Arc::clone(&shared));
        assert_eq!(shared.min_prefill, MIC_USB_MIN_PREFILL);
        assert_eq!(consumer.effective_prefill(), MIC_USB_MIN_PREFILL);
        let wifi = Arc::new(MicShared::new(true));
        let wifi_consumer = MicConsumer::new(Arc::clone(&wifi));
        assert_eq!(wifi_consumer.effective_prefill(), MIC_MIN_PREFILL);
    }

    #[test]
    fn mic_jitter_raises_effective_prefill_for_large_quantum() {
        let mut jb = MicJitterBuffer::new();
        let now = std::time::Instant::now();
        let mut big_quantum = vec![0u8; 1024 * MIC_SAMPLE_BYTES]; // 4096 bytes (~21.3 ms)

        // Discover quantum size while priming.
        jb.pull(&mut big_quantum, now);
        assert!(big_quantum.iter().all(|&b| b == 0));
        assert!(jb.effective_prefill() >= big_quantum.len() + AUDIO_FRAME_BYTES);

        // 30 ms (3 packets = 5760 bytes) is still below 4096 + 1920 = 6016 bytes.
        assert_eq!(
            jb.push(&[constant_pcm(5000, 3 * AUDIO_FRAME_BYTES)], now),
            0
        );
        jb.pull(&mut big_quantum, now);
        assert!(big_quantum.iter().all(|&b| b == 0));

        // 4th packet unblocks and satisfies the full 4096-byte pull without underrun.
        assert_eq!(jb.push(&[constant_pcm(5000, AUDIO_FRAME_BYTES)], now), 0);
        jb.pull(&mut big_quantum, now);
        assert_eq!(sample_at(&big_quantum, MIC_RAMP_FRAMES), 5000);
        assert_eq!(jb.stats().underruns, 0);
    }

    #[test]
    fn mic_jitter_discards_full_inbox_and_stale_gaps_preserving_alignment() {
        let mut jb = MicJitterBuffer::new();
        let now = std::time::Instant::now();
        let pkt = constant_pcm(1234, AUDIO_FRAME_BYTES);

        // Full try_send inbox discards the entire batch and schedules reset_to_idx so the
        // RT consumer skips any stale bytes already queued in the ring without taking a lock.
        let mut out = vec![0u8; AUDIO_FRAME_BYTES];
        assert_eq!(jb.push(std::slice::from_ref(&pkt), now), 0);
        let full = vec![pkt.clone(); MIC_INBOX_PACKETS];
        assert_eq!(jb.push(&full, now), MIC_INBOX_PACKETS * AUDIO_FRAME_BYTES);
        jb.pull(&mut out, now);
        assert_eq!(jb.stats().buffered_bytes, 0);

        // Stale gap drops leftover ring audio, ignores malformed/oversized packets,
        // and keeps stereo s16le alignment.
        assert_eq!(jb.push(std::slice::from_ref(&pkt), now), 0);
        let resumed = now + MIC_STALE_GAP + std::time::Duration::from_millis(1);
        let bad = Bytes::from_static(&[1, 2, 3]);
        let huge = Bytes::from(vec![0u8; AUDIO_SPSC_CAP + MIC_SAMPLE_BYTES]);
        let discarded = bad.len() + huge.len();
        assert_eq!(
            jb.push(&[bad, constant_pcm(2000, AUDIO_FRAME_BYTES), huge], resumed),
            discarded
        );
        // Pull consumes reset_to_idx (dropping the stale packet) and primes on the fresh packet.
        jb.pull(&mut out, resumed);
        assert_eq!(jb.stats().buffered_bytes, AUDIO_FRAME_BYTES);
        assert_eq!(
            jb.push(&[constant_pcm(2000, AUDIO_FRAME_BYTES)], resumed),
            0
        );
        jb.pull(&mut out, resumed);
        assert_eq!(sample_at(&out, MIC_RAMP_FRAMES), 2000);
    }

    #[test]
    fn mic_jitter_overflow_caps_oldest_and_crossfades() {
        let mut jb = MicJitterBuffer::new();
        let now = std::time::Instant::now();
        let mut out = vec![0u8; AUDIO_FRAME_BYTES];

        // Prime and emit positive samples so last_sample = +20000.
        assert_eq!(
            jb.push(&[constant_pcm(20_000, 2 * AUDIO_FRAME_BYTES)], now),
            0
        );
        jb.pull(&mut out, now);
        assert_eq!(sample_at(&out, 479), 20_000);

        // Flood with negative samples beyond max_buffered -> consumer drops oldest, crossfades from +20000.
        let flood: Vec<_> = (0..12).map(|_| constant_pcm(-20_000, AUDIO_FRAME_BYTES)).collect();
        jb.push(&flood, now);
        jb.pull(&mut out, now);
        assert!(jb.stats().overruns > 0);
        assert!(jb.stats().buffered_bytes <= jb.max_buffered());
        assert!(sample_at(&out, 0) > 15_000);
        assert_eq!(sample_at(&out, MIC_RAMP_FRAMES - 1), -20_000);
    }

    #[test]
    fn mic_jitter_paused_staging_and_spsc_wraparound() {
        let mut jb = MicJitterBuffer::with_streaming(false);
        let now = std::time::Instant::now();
        // While PipeWire is not streaming, staging retains only the newest 20 ms cushion.
        let dropped = jb.push(
            &[
                constant_pcm(111, AUDIO_FRAME_BYTES),
                constant_pcm(222, AUDIO_FRAME_BYTES),
                constant_pcm(333, AUDIO_FRAME_BYTES),
            ],
            now,
        );
        assert_eq!(dropped, AUDIO_FRAME_BYTES);
        assert_eq!(jb.stats().buffered_bytes, MIC_MIN_PREFILL);
        assert_eq!(jb.producer.shared.ring.consumer_available(), 0);

        // Once streaming begins, staging flushes immediately with fresh samples (222 then 333).
        jb.producer.shared.streaming.store(true, Ordering::Release);
        jb.push(&[], now);
        let mut out = vec![0u8; AUDIO_FRAME_BYTES];
        jb.pull(&mut out, now);
        assert_eq!(sample_at(&out, MIC_RAMP_FRAMES), 222);
        jb.pull(&mut out, now);
        assert_eq!(sample_at(&out, 0), 333);

        // Force SPSC wrap-around across the 64 KiB boundary with zero corruption.
        let ring = SpscRing::new();
        let chunk = vec![0x5Au8; 10_000];
        let mut out_chunk = vec![0u8; 10_000];
        for i in 0..16u8 {
            let pat = vec![i.wrapping_add(1); 10_000];
            assert_eq!(ring.push_aligned(&pat, MIC_SAMPLE_BYTES), pat.len());
            assert!(ring.pop_exact(&mut out_chunk));
            assert_eq!(out_chunk, pat);
        }
        assert!(ring.push_exact(&chunk));
        assert_eq!(ring.consumer_available(), chunk.len());
        assert!(ring.pop_exact(&mut out_chunk));
        assert_eq!(out_chunk, chunk);
    }

    #[test]
    fn mic_jitter_underrun_fades_out_adapts_prefill_and_decays() {
        let mut jb = MicJitterBuffer::new();
        let t0 = std::time::Instant::now();
        let mut out = vec![0u8; AUDIO_FRAME_BYTES];

        // Start playing at 20 ms prefill (leaves 1 packet buffered), drain that packet,
        // then feed only half a packet so the next pull hits a partial underrun.
        jb.push(&[constant_pcm(12_000, 2 * AUDIO_FRAME_BYTES)], t0);
        jb.pull(&mut out, t0);
        jb.pull(&mut out, t0 + std::time::Duration::from_millis(10));
        jb.push(&[constant_pcm(12_000, AUDIO_FRAME_BYTES / 2)], t0 + std::time::Duration::from_millis(15));

        // Partial pull triggers underrun: fades tail smoothly to zero, bumps prefill to 30 ms.
        let t1 = t0 + std::time::Duration::from_millis(20);
        jb.pull(&mut out, t1);
        assert_eq!(sample_at(&out, 0), 12_000);
        let tail_start = (AUDIO_FRAME_BYTES / 2) / MIC_SAMPLE_BYTES;
        assert!(sample_at(&out, tail_start - 1).abs() < 200);
        assert!(out[AUDIO_FRAME_BYTES / 2..].iter().all(|&b| b == 0));
        assert_eq!(jb.stats().underruns, 1);
        assert_eq!(jb.prefill(), 3 * AUDIO_FRAME_BYTES);

        // After 30 s of steady playback, prefill decays back down to 20 ms.
        let t_later = t1 + MIC_PREFILL_DECAY;
        jb.push(&[constant_pcm(12_000, 3 * AUDIO_FRAME_BYTES)], t_later);
        jb.pull(&mut out, t_later);
        assert_eq!(jb.prefill(), MIC_MIN_PREFILL);
    }

    #[test]
    fn mic_jitter_drift_trim_triggers_only_on_sustained_surplus() {
        let mut jb = MicJitterBuffer::new();
        let t0 = std::time::Instant::now();
        let mut out = vec![0u8; AUDIO_FRAME_BYTES];
        let step = std::time::Duration::from_millis(10);

        // Start with 5 packets (50 ms) buffered while prefill is 20 ms.
        jb.push(&[constant_pcm(1000, 5 * AUDIO_FRAME_BYTES)], t0);
        jb.pull(&mut out, t0);
        assert_eq!(jb.stats().drift_trims, 0);

        // Sustain 40 ms post-pull reserve across the 4 s drift window (10 ms cadence).
        for i in 1..400u32 {
            let t = t0 + step * i;
            jb.push(&[constant_pcm(1000, AUDIO_FRAME_BYTES)], t);
            jb.pull(&mut out, t);
            assert_eq!(jb.stats().drift_trims, 0);
        }

        let t_end = t0 + MIC_DRIFT_WINDOW;
        jb.push(&[constant_pcm(1000, AUDIO_FRAME_BYTES)], t_end);
        jb.pull(&mut out, t_end);
        assert_eq!(jb.stats().drift_trims, 1);
        assert!(jb.stats().buffered_bytes <= jb.effective_prefill() + AUDIO_FRAME_BYTES);
    }

    #[test]
    fn speaker_framer_handles_arbitrary_quanta_and_clear() {
        let mut framer = SpeakerFramer::new();
        let mut frames = Vec::new();
        // 1024 bytes (256 frames) + 4096 bytes (1024 frames) + 640 bytes (160 frames) = 5760 = 3 * 1920.
        let full: Vec<u8> = (0..(3 * AUDIO_FRAME_BYTES)).map(|i| (i % 251) as u8).collect();
        framer.push(&full[..1024], |f| frames.push(f));
        assert!(frames.is_empty());
        framer.push(&full[1024..5120], |f| frames.push(f));
        assert_eq!(frames.len(), 2);
        framer.push(&full[5120..], |f| frames.push(f));
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0].as_ref(), &full[..AUDIO_FRAME_BYTES]);
        assert_eq!(frames[1].as_ref(), &full[AUDIO_FRAME_BYTES..2 * AUDIO_FRAME_BYTES]);
        assert_eq!(frames[2].as_ref(), &full[2 * AUDIO_FRAME_BYTES..]);

        // Clearing discards partial frame so audio after pause never splices old bytes.
        framer.push(&full[..17], |_| panic!("should not emit partial frame"));
        framer.clear();
        frames.clear();
        framer.push(&full[..AUDIO_FRAME_BYTES], |f| frames.push(f));
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].as_ref(), &full[..AUDIO_FRAME_BYTES]);
    }

    #[test]
    fn mic_writes_drop_whole_chunks_instead_of_blocking() {
        const TEST_PIPE_BYTES: libc::c_int = 32768;
        let mut fds = [0; 2];
        // SAFETY: plain pipe/fcntl calls on fds owned by this test.
        unsafe {
            assert_eq!(libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK), 0);
            libc::fcntl(fds[1], libc::F_SETPIPE_SZ, TEST_PIPE_BYTES);
        }
        let pcm = vec![7u8; AUDIO_FRAME_BYTES];
        let mut written = 0;
        let mut dropped = 0;
        // Nobody reads: the pipe fills up and later writes must drop, not block.
        for _ in 0..64 {
            let d = write_mic_pcm(fds[1], &pcm).unwrap();
            written += pcm.len() - d;
            dropped += d;
        }
        assert!(written > 0 && written <= TEST_PIPE_BYTES as usize);
        assert!(dropped > 0);
        assert_eq!(written % 4, 0, "stereo s16 frames stay aligned");
        // SAFETY: closing our own fds.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }
}
