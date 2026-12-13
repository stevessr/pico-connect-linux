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
//!   - HMD mic -> PC: a pipe source ("PICO Headset Microphone") fed through a FIFO, made the
//!     default input while streaming unless `keep_pc_mic`.
//!   - Both devices are pipewire-pulse modules (`pactl`) that are never removed at runtime: they
//!     are created on first use, reused afterwards (also by a restarted server), and only removed
//!     by hand (`manage_devices`). Apps whose device disappears (VRChat under Proton) hang.
//!     Sessions only switch the defaults; previous defaults are restored on stop (and on the next
//!     start if the server died while streaming).

use std::os::fd::{AsRawFd, RawFd};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use bytes::Bytes;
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

/// Where streamed audio goes while a session is active.
#[derive(Debug, Clone, Copy, Default)]
pub struct AudioRouting {
    /// Keep playing on the PC's own output too (records the default sink's monitor instead of
    /// switching the default output to the headset).
    pub keep_pc_output: bool,
    /// Keep the PC's default microphone instead of switching it to the headset microphone.
    pub keep_pc_mic: bool,
}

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

fn save_routing_state(map: &serde_json::Map<String, serde_json::Value>) {
    let path = routing_state_path();
    if map.is_empty() {
        let _ = std::fs::remove_file(path);
    } else if let Ok(b) = serde_json::to_vec_pretty(map) {
        let _ = std::fs::write(path, b);
    }
}

/// Configured default node name from the PipeWire `default` metadata.
async fn get_configured_default(kind: DefaultKind) -> Option<String> {
    get_default_entry(kind.key()).await
}

/// Node name stored under `key` in the PipeWire `default` metadata.
async fn get_default_entry(key: &str) -> Option<String> {
    let out = tokio::time::timeout(std::time::Duration::from_secs(1),
        Command::new("pw-metadata").args(["-n", "default", "0", key])
          .kill_on_drop(true).output()).await.ok()?.ok()?;
    if !out.status.success() { return None; }
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().find(|l| l.contains(&format!("key:'{key}'")))?;
    let v = line.split("value:'").nth(1)?.split("' type:").next()?;
    serde_json::from_str::<serde_json::Value>(v)
        .ok()?
        .get("name")?
        .as_str()
        .map(str::to_string)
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
    let ok = res.is_ok_and(|o| o.status.success());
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
    // Without a configured default, remember the one in use so that restoring never has to
    // delete the key (see set_configured_default).
    let prev = match get_configured_default(kind).await.filter(|p| p != node) {
        Some(p) => Some(p),
        None => get_default_entry(kind.effective_key()).await,
    };
    // Don't save ourselves (e.g. a crashed session left our node configured).
    route.saved = prev.filter(|p| p != node);
    let mut state = load_routing_state();
    state.insert(
        kind.state_key().to_string(),
        route
            .saved
            .clone()
            .map(serde_json::Value::String)
            .unwrap_or(serde_json::Value::Null),
    );
    save_routing_state(&state);
    set_configured_default(kind, Some(node)).await;
    info!(key = kind.key(), node, previous = ?route.saved, "{}", crate::i18n::tr("switched default audio device to headset", "已将默认音频设备切换至头显"));
}

// Never restore a vanished output, a monitor or the headset itself.
fn previous_sink<'a>(sinks: &'a str, saved: Option<&str>) -> Option<&'a str> {
    let names = sinks.lines().filter_map(|line| line.split('\t').nth(1))
        .filter(|s| !s.is_empty() && *s != HEADSET_SPEAKER_NODE && *s != "auto_null");
    names.clone().find(|&name| Some(name) == saved).or_else(|| names.into_iter().next())
}

async fn restore_default(kind: DefaultKind, node: &str, saved: Option<&str>) -> bool {
    let sinks = if kind == DefaultKind::Sink { pactl(&["list", "short", "sinks"]).await } else { None };
    let target = match &sinks {
        Some(list) => previous_sink(list, saved),
        None => saved.filter(|s| *s != node),
    };
    // Query after enumeration so an intervening user choice wins.
    match get_configured_default(kind).await {
        Some(current) if current == node => set_configured_default(kind, target).await,
        Some(_) => true,
        None => false, // Keep recovery state if metadata is temporarily unavailable.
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
    if !restore_default(kind, node, route.saved.as_deref()).await { return; }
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
    let r = routes().lock().await;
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
        let route = if kind == DefaultKind::Sink { &r.sink } else { &r.source };
        if route.refs == 0 && restore_default(kind, node, saved.as_str()).await {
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
    let mut ids = (0u64, 0u64);
    for _ in 0..20 {
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        let Ok(out) = Command::new("pw-dump").kill_on_drop(true).output().await else {
            return;
        };
        let Ok(objs) = serde_json::from_slice::<Vec<serde_json::Value>>(&out.stdout) else {
            continue;
        };
        let id_of = |name: &str| {
            objs.iter()
                .find(|o| {
                    o["type"].as_str() == Some("PipeWire:Interface:Node")
                        && o["info"]["props"]["node.name"].as_str() == Some(name)
                })
                .and_then(|o| o["id"].as_u64())
                .unwrap_or(0)
        };
        ids = (id_of(HEADSET_SPEAKER_NODE), id_of(HEADSET_MIC_NODE));
        if ids.0 != 0 && ids.1 != 0 {
            break;
        }
    }
    let body = format!(
        "playback={} {HEADSET_SPEAKER_NODE}\nrecording={} {HEADSET_MIC_NODE}\n",
        ids.0, ids.1
    );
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

/// Whether a sink or source (`list` = "sinks" / "sources") named `name` exists.
async fn device_exists(list: &str, name: &str) -> bool {
    pactl(&["list", "short", list])
        .await
        .is_some_and(|out| out.lines().any(|l| l.split('\t').nth(1) == Some(name)))
}

/// Serializes creating / removing the headset devices.
fn devices_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Make sure the "PICO Headset" null sink exists (reused if present, never removed here).
async fn ensure_headset_speaker(create: bool) -> bool {
    if device_exists("sinks", HEADSET_SPEAKER_NODE).await {
        return true;
    }
    if !create { return false; }
    let name = format!("sink_name={HEADSET_SPEAKER_NODE}");
    let ok = pactl(&[
        "load-module",
        "module-null-sink",
        &name,
        "rate=48000",
        "channels=2",
        "sink_properties=device.description=\"PICO Headset\"",
    ])
    .await
    .is_some();
    if ok {
        info!(
            node = HEADSET_SPEAKER_NODE,
            "{}", crate::i18n::tr("created PICO headset speaker device", "已创建 PICO 头显扬声器设备")
        );
    }
    ok
}

/// Make sure the "PICO Headset Microphone" pipe source exists (reused if present, never removed
/// here); returns the FIFO feeding it.
async fn ensure_headset_mic(create: bool) -> Option<std::path::PathBuf> {
    let fifo = mic_fifo_path();
    let have_fifo = std::fs::symlink_metadata(&fifo).is_ok_and(|m| {
        use std::os::unix::fs::FileTypeExt;
        m.file_type().is_fifo()
    });
    if device_exists("sources", HEADSET_MIC_NODE).await {
        if have_fifo {
            return Some(fifo);
        }
        warn!("refusing to replace a microphone with a different FIFO");
        return None;
    }
    if !create || (!have_fifo && fifo.symlink_metadata().is_ok()) { return None; }
    let name = format!("source_name={HEADSET_MIC_NODE}");
    let file = format!("file={}", fifo.display());
    pactl(&[
        "load-module",
        "module-pipe-source",
        &name,
        &file,
        "format=s16le",
        "rate=48000",
        "channels=2",
        "source_properties=device.description=\"PICO Headset Microphone\"",
    ])
    .await?;
    info!(node = HEADSET_MIC_NODE, fifo = %fifo.display(), "{}", crate::i18n::tr("created PICO headset microphone device", "已创建 PICO 头显麦克风设备"));
    Some(fifo)
}

/// Make a `pw-cat` child die with the server (e.g. when the GUI exits without dropping the
/// runtime).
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

/// Pipe capacity towards the headset microphone source (~170 ms of audio, above `MIC_QUEUE_MAX`).
const MIC_PIPE_BYTES: libc::c_int = 32768;

/// A full session inbox may have lost live packets to
/// try_send, so don't play its old contents after a slow device setup or a stalled task.
pub(crate) const MIC_INBOX_PACKETS: usize = 64;
const MIC_SAMPLE_BYTES: usize = (AUDIO_CHANNELS * AUDIO_SAMPLE_DEPTH / 8) as usize;

/// Most audio queued in the pipe (100 ms). An idle source may stop reading altogether.
const MIC_QUEUE_MAX: usize = 10 * AUDIO_FRAME_BYTES;

/// Cushion rebuilt whenever the pipe ran dry (40 ms). The headset delivers its 10 ms packets
/// in bursts up to ~40 ms apart; PipeWire pulls a graph quantum (e.g. 1024 frames) at once.
const MIC_PREFILL: usize = 4 * AUDIO_FRAME_BYTES;

/// Bytes queued in a pipe (`FIONREAD` works on either end).
fn pipe_queued(fd: RawFd) -> Option<usize> {
    let mut n: libc::c_int = 0;
    // SAFETY: FIONREAD writes one c_int.
    (unsafe { libc::ioctl(fd, libc::FIONREAD, &mut n) } == 0).then_some(n.max(0) as usize)
}

struct MicQueue {
    fd: RawFd,
    pending: Vec<u8>,
    pending_since: std::time::Instant,
}

impl MicQueue {
    fn new(fd: RawFd) -> Self {
        Self {
            fd,
            pending: Vec::with_capacity(MIC_QUEUE_MAX),
            pending_since: std::time::Instant::now(),
        }
    }

    /// Consume only packets already available, without waiting for a batch to fill. One depth
    /// query per burst, one direct write for a normal live packet. Returns bytes discarded.
    fn push(&mut self, packets: &[Bytes], now: std::time::Instant) -> std::io::Result<usize> {
        let received: usize = packets.iter().map(Bytes::len).sum();
        if packets.len() == MIC_INBOX_PACKETS {
            let dropped = received + self.pending.len();
            self.pending.clear();
            return Ok(dropped);
        }
        let mut dropped = 0;
        if !self.pending.is_empty()
            && now.duration_since(self.pending_since) >= std::time::Duration::from_millis(100)
        {
            dropped += self.pending.len();
            self.pending.clear();
        }

        let queued = pipe_queued(self.fd).unwrap_or(0);
        let room = MIC_QUEUE_MAX.saturating_sub(queued);
        let valid = |p: &Bytes| {
            !p.is_empty() && p.len().is_multiple_of(MIC_SAMPLE_BYTES) && p.len() <= MIC_QUEUE_MAX
        };
        // Prefer a fresh cushion to playing a long backlog. Never splice partial stereo frames,
        // even if malformed or oversized packets arrive while priming.
        let mut kept = 0;
        let mut start = packets.len();
        for (i, p) in packets.iter().enumerate().rev() {
            if !valid(p) {
                continue;
            }
            if kept + p.len() > room || (received > MIC_QUEUE_MAX && kept >= MIC_PREFILL) {
                break;
            }
            start = i;
            kept += p.len();
        }
        dropped += received - kept;
        if kept == 0 {
            return Ok(dropped);
        }
        if self.pending.len() + kept > room || received > MIC_QUEUE_MAX {
            dropped += self.pending.len();
            self.pending.clear();
        }
        let ready = queued != 0 || self.pending.len() + kept >= MIC_PREFILL;
        if self.pending.is_empty() {
            if ready && kept == packets[start].len() {
                return Ok(dropped + write_mic_pcm(self.fd, &packets[start])?);
            }
            self.pending_since = now;
        }
        for p in &packets[start..] {
            if valid(p) {
                self.pending.extend_from_slice(p);
            }
        }
        if ready {
            dropped += write_mic_pcm(self.fd, &self.pending)?;
            self.pending.clear();
        }
        Ok(dropped)
    }
}

/// Write PCM to the microphone pipe without ever blocking. Chunks of at most `PIPE_BUF` bytes
/// (a multiple of the 4-byte stereo frame) are written atomically, so a full pipe drops whole
/// chunks and never misaligns samples. Returns the bytes dropped, or an error if the pipe broke.
fn write_mic_pcm(fd: RawFd, pcm: &[u8]) -> std::io::Result<usize> {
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
                // Nonblocking FIFO writes <= PIPE_BUF are atomic; fail closed if not a FIFO.
                return Err(std::io::Error::other("short microphone FIFO write"));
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
    mut stop_rx: watch::Receiver<bool>,
    routing: AudioRouting,
) {
    tokio::spawn(async move {
        while stop_rx.wait_for(|stopped| !stopped).await.is_ok() {
            if stop_rx.has_changed().is_err() { break; }
            let _lease = devices::Lease::acquire();
            let headset_sink = if routing.keep_pc_output {
                false
            } else {
                let _lock = devices_lock().lock().await;
                ensure_headset_speaker(devices::automatic()).await
            };
            if *stop_rx.borrow() || stop_rx.has_changed().is_err() { continue; }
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
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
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
            drop(_lease);
            // Capture EOF must not spin or re-acquire the default until resume.
            if stop_rx.wait_for(|stopped| *stopped).await.is_err() { break; }
        }
    });
}

/// Keep reading the monitor while paused or waiting for the remote channel.
/// Split owned PCM directly from a small slab instead of copying each frame.
async fn forward_speaker(
    mut capture: impl tokio::io::AsyncRead + Unpin,
    sender: &PeerSender,
    channel: &AtomicU8,
    paused: &AtomicBool,
    stop: &mut watch::Receiver<bool>,
) -> &'static str {
    let mut pcm = bytes::BytesMut::with_capacity(4 * AUDIO_FRAME_BYTES);
    let mut admitted = 0u64;
    let mut rejected = 0u64;
    let mut previous_drops = sender.audio_drops();
    let mut window = std::time::Instant::now();
    loop {
        let epoch = sender.audio_epoch();
        if *stop.borrow() {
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
                res = stop.changed() => {
                    if res.is_err() || *stop.borrow() {
                        return "stopped";
                    }
                }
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
            let dropped = current.wrapping_sub(previous_drops) + rejected;
            if dropped > 0 {
                warn!(channel = ch, admitted, dropped, "{}", crate::i18n::tr("desktop audio frames dropped in the last 10 s", "过去 10 秒内发生桌面音频丢帧"));
            } else {
                debug!(channel = ch, admitted, "{}", crate::i18n::tr("desktop audio frames queued in the last 10 s", "过去 10 秒内入队的桌面音频帧"));
            }
            previous_drops = current;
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
        let (stop, mut rx) = watch::channel(false);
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
            stop.send(true).unwrap();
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
    mut stop_rx: watch::Receiver<bool>,
    routing: AudioRouting,
) {
    tokio::spawn(async move {
        while stop_rx.wait_for(|stopped| !stopped).await.is_ok() {
            if stop_rx.has_changed().is_err() { break; }
            // Don't replay the old session's microphone inbox on resume.
            for _ in 0..MIC_INBOX_PACKETS { if rx.try_recv().is_err() { break; } }
            let _lease = devices::Lease::acquire();
            // The pipe source is the device apps record from; it is never linked to the PC speakers
            // (no feedback loop). Written with non-blocking `write(2)` (see `write_mic_pcm`): an
            // awaited write would hang once the FIFO fills while nothing records, and this task would
            // then never see `stop_rx`.
            let path = {
                let _lock = devices_lock().lock().await;
                ensure_headset_mic(devices::automatic()).await
            };
            if *stop_rx.borrow() || stop_rx.has_changed().is_err() { continue; }
            let fifo = match path {
                Some(path) => {
                    use std::os::unix::fs::OpenOptionsExt;
                    match std::fs::OpenOptions::new()
                        .write(true)
                        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
                        .open(&path)
                    {
                        Ok(f) => Some(f),
                        Err(e) => {
                            warn!(fifo = %path.display(), "{}", crate::tr_fmt!("cannot open headset microphone FIFO ({e}); discarding HMD mic PCM", "无法打开头显麦克风 FIFO（{e}），将丢弃头显麦克风 PCM 数据"));
                            None
                        }
                    }
                }
                None => {
                    warn!("{}", crate::i18n::tr("headset microphone device unavailable; discarding HMD mic PCM", "头显麦克风设备不可用，将丢弃头显麦克风 PCM 数据"));
                    None
                }
            };
            if fifo.is_some() {
                info!(
                    default_input = !routing.keep_pc_mic,
                    "{}", crate::i18n::tr("started PICO headset microphone source", "已启动 PICO 头显麦克风音频源")
                );
                if !routing.keep_pc_mic {
                    acquire_default(DefaultKind::Source, HEADSET_MIC_NODE).await;
                }
            }
            let mut mic_bytes: u64 = 0;
            let mut dropped_bytes: u64 = 0;
            // 10 s window: packets, discarded PCM bytes, largest gap between batches.
            let mut win_start = std::time::Instant::now();
            let mut win_pkts: u32 = 0;
            let mut win_dropped: u64 = 0;
            let mut win_max_gap = std::time::Duration::ZERO;
            let mut last_pkt: Option<std::time::Instant> = None;
            let mic_fd = fifo.as_ref().map(|f| f.as_raw_fd());
            if let Some(fd) = mic_fd {
                // SAFETY: plain fcntl call on a FIFO fd we own.
                unsafe {
                    libc::fcntl(fd, libc::F_SETPIPE_SZ, MIC_PIPE_BYTES);
                }
            }
            let mut mic_queue = mic_fd.map(MicQueue::new);
            let mut batch = Vec::with_capacity(MIC_INBOX_PACKETS);

            loop {
                tokio::select! {
                    biased;
                    res = stop_rx.changed() => {
                        if res.is_err() || *stop_rx.borrow() {
                            break;
                        }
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
                        if let Some(q) = mic_queue.as_mut() {
                            match q.push(&batch, now) {
                                Ok(n) => {
                                    dropped_bytes += n as u64;
                                    win_dropped += n as u64;
                                }
                                Err(e) => {
                                    debug!("{}", crate::tr_fmt!("headset microphone pipe closed: {e}", "头显麦克风管道已关闭：{e}"));
                                    mic_queue = None;
                                }
                            }
                        }
                        batch.clear();
                    }
                }
            }
            // The device stays; only the default goes back.
            if fifo.is_some() && !routing.keep_pc_mic {
                release_default(DefaultKind::Source, HEADSET_MIC_NODE).await;
            }
            drop(mic_queue);
            drop(fifo);
            if rx.is_closed() { break; }
            debug!(
                mic_bytes,
                dropped_bytes, "{}", crate::i18n::tr("headset microphone receiver stopped", "头显麦克风接收已停止")
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playback_falls_back_only_to_non_headset_sinks() {
        let sinks = "0\tpico_headset_speaker\tVirtual\n1\tanalog\tDriver\n2\thdmi\tDriver";
        assert_eq!(previous_sink(sinks, Some("hdmi")), Some("hdmi"));
        assert_eq!(previous_sink(sinks, Some("removed")), Some("analog"));
        assert_eq!(previous_sink("0\tpico_headset_speaker", None), None);
    }

    #[test]
    fn mic_queue_prefills_then_caps_the_pipe() {
        let mut fds = [0; 2];
        // SAFETY: plain pipe/fcntl calls on fds owned by this test.
        unsafe {
            assert_eq!(libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK), 0);
            libc::fcntl(fds[1], libc::F_SETPIPE_SZ, MIC_PIPE_BYTES);
        }
        let pcm = [Bytes::from(vec![7u8; AUDIO_FRAME_BYTES])];
        let mut q = MicQueue::new(fds[1]);
        let now = std::time::Instant::now();
        // Held back until the cushion is there, then written in one go.
        for _ in 0..MIC_PREFILL / AUDIO_FRAME_BYTES - 1 {
            assert_eq!(q.push(&pcm, now).unwrap(), 0);
            assert_eq!(pipe_queued(fds[0]), Some(0));
        }
        assert_eq!(q.push(&pcm, now).unwrap(), 0);
        assert_eq!(pipe_queued(fds[0]), Some(MIC_PREFILL));
        // Nobody reads: the pipe stops growing at the cap.
        let mut dropped = 0;
        for _ in 0..64 {
            dropped += q.push(&pcm, now).unwrap();
        }
        assert!(dropped > 0);
        let queued = pipe_queued(fds[0]).unwrap();
        assert!(queued <= MIC_QUEUE_MAX && queued + AUDIO_FRAME_BYTES > MIC_QUEUE_MAX);
        // Drained: the next packet starts a new cushion instead of going straight through.
        let mut sink = vec![0u8; MIC_PIPE_BYTES as usize];
        // SAFETY: reading into our own buffer.
        unsafe { libc::read(fds[0], sink.as_mut_ptr().cast(), sink.len()) };
        assert_eq!(q.push(&pcm, now).unwrap(), 0);
        assert_eq!(pipe_queued(fds[0]), Some(0));
        // SAFETY: closing our own fds.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }

    #[test]
    fn mic_bursts_recover_live_and_preserve_stereo_boundaries() {
        use std::io::Read;
        use std::os::fd::FromRawFd;
        use std::time::{Duration, Instant};

        let mut fds = [0; 2];
        // SAFETY: each end of the new nonblocking pipe is owned by exactly one File.
        let (mut reader, writer) = unsafe {
            assert_eq!(libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK), 0);
            (
                std::fs::File::from_raw_fd(fds[0]),
                std::fs::File::from_raw_fd(fds[1]),
            )
        };
        let mut q = MicQueue::new(writer.as_raw_fd());
        let packet = |v: u8| Bytes::from(vec![v; AUDIO_FRAME_BYTES]);
        let now = Instant::now();
        let mut output = vec![0u8; MIC_PREFILL];

        // A full try_send inbox may no longer contain any current audio.
        q.push(&[packet(1)], now).unwrap();
        let full = vec![packet(2); MIC_INBOX_PACKETS];
        assert_eq!(
            q.push(&full, now).unwrap(),
            (MIC_INBOX_PACKETS + 1) * AUDIO_FRAME_BYTES
        );
        assert_eq!(pipe_queued(reader.as_raw_fd()), Some(0));

        // For a smaller backlog longer than the pipe budget, resume at the newest cushion.
        let burst: Vec<_> = (0..20).map(packet).collect();
        assert_eq!(q.push(&burst, now).unwrap(), 16 * AUDIO_FRAME_BYTES);
        reader.read_exact(&mut output).unwrap();
        assert_eq!(output, burst[16..].concat());

        // Never combine old partial prefill with new samples across a long silence.
        q.push(&[packet(1)], now).unwrap();
        let resumed = now + Duration::from_millis(101);
        let bad = Bytes::from_static(&[1, 2, 3]);
        let huge = Bytes::from(vec![0; MIC_QUEUE_MAX + MIC_SAMPLE_BYTES]);
        let discarded = AUDIO_FRAME_BYTES + bad.len() + huge.len();
        assert_eq!(q.push(&[bad, packet(3), huge], resumed).unwrap(), discarded);
        assert_eq!(pipe_queued(reader.as_raw_fd()), Some(0));
        assert_eq!(
            q.push(&[packet(4), packet(5), packet(6)], resumed).unwrap(),
            0
        );
        reader.read_exact(&mut output).unwrap();
        assert_eq!(
            output,
            [packet(3), packet(4), packet(5), packet(6)].concat()
        );
    }

    #[test]
    fn mic_writes_drop_whole_chunks_instead_of_blocking() {
        let mut fds = [0; 2];
        // SAFETY: plain pipe/fcntl calls on fds owned by this test.
        unsafe {
            assert_eq!(libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK), 0);
            libc::fcntl(fds[1], libc::F_SETPIPE_SZ, MIC_PIPE_BYTES);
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
        assert!(written > 0 && written <= MIC_PIPE_BYTES as usize);
        assert!(dropped > 0);
        assert_eq!(written % 4, 0, "stereo s16 frames stay aligned");
        // SAFETY: closing our own fds.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }
}
