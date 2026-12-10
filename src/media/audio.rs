//! Audio streaming matching `ps_engine::AudioSenderDynamic` & `AudioReceiverDynamic`.
//!
//! Verified from `BuildAudioStreamParam` & `AudioSenderDynamic::SendAudioData`:
//! - Format: PCM (`kPcm = 1`), 48000 Hz, 16-bit signed little-endian (`s16le`), 2 channels (stereo).
//! - Wire framing: raw PCM chunks sent directly over the allocated audio channel.
//! - Linux integration (PipeWire native tools only, no `pactl`):
//!   - PC -> HMD speaker: by default a `pw-cat --record` stream is exposed as an `Audio/Sink`
//!     device ("PICO Headset") and made the default output while streaming, so audio plays only in
//!     the headset. With `keep_pc_output` it instead records the current default sink's monitor
//!     (audio plays on both).
//!   - HMD mic -> PC: a `pw-cat --playback` stream is exposed as an `Audio/Source` device
//!     ("PICO Headset Microphone"), made the default input while streaming unless `keep_pc_mic`.
//!   - Both devices live exactly as long as the stream; previous defaults are restored on stop
//!     (and on the next start if the server died while streaming).

use std::os::fd::{AsRawFd, RawFd};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use bytes::Bytes;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use crate::transport::tcp::PeerSender;
use crate::vr::steamvr_bridge::pico_data_dir;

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
    let out = Command::new("pw-metadata")
        .args(["-n", "default", "0", key])
        .output()
        .await
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().find(|l| l.contains(&format!("key:'{key}'")))?;
    let v = line.split("value:'").nth(1)?.split("' type:").next()?;
    serde_json::from_str::<serde_json::Value>(v)
        .ok()?
        .get("name")?
        .as_str()
        .map(str::to_string)
}

async fn set_configured_default(kind: DefaultKind, name: Option<&str>) {
    let res = match name {
        Some(n) => {
            let value = serde_json::json!({ "name": n }).to_string();
            Command::new("pw-metadata")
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
                    "no previous default to restore and SteamVR is running; leaving it set \
                     (deleting it crashes vrserver)"
                );
                return;
            }
            Command::new("pw-metadata")
                .args(["-n", "default", "-d", "0", kind.key()])
                .output()
                .await
        }
    };
    if let Err(e) = res {
        warn!(key = kind.key(), "pw-metadata failed: {e}");
    }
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
    info!(key = kind.key(), node, previous = ?route.saved, "switched default audio device to headset");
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
    if get_configured_default(kind).await.as_deref() == Some(node) {
        set_configured_default(kind, route.saved.as_deref()).await;
        info!(key = kind.key(), restored = ?route.saved, "restored default audio device");
    }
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
    let state = load_routing_state();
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
        if get_configured_default(kind).await.as_deref() == Some(node) {
            set_configured_default(kind, saved.as_str()).await;
            info!(key = kind.key(), restored = ?saved.as_str(), "recovered default audio device from a previous session");
        }
    }
    save_routing_state(&serde_json::Map::new());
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
        let Ok(out) = Command::new("pw-dump").output().await else {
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
        info!(
            playback = ids.0,
            recording = ids.1,
            "published headset audio node ids for SteamVR"
        );
    }
}

/// Make a `pw-cat` child die with the server: its virtual device must not outlive us (e.g. when
/// the GUI exits without dropping the runtime).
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

/// Most audio queued in the pipe (~100 ms). PipeWire does not run a source nobody records from, so
/// `pw-cat` stops reading; past this, new packets are dropped so a recording app that starts
/// later does not get stale audio.
const MIC_QUEUE_MAX: usize = 19200;

/// Cushion rebuilt whenever the pipe ran dry (~40 ms). The headset delivers its 10 ms packets in
/// bursts up to ~40 ms apart, while `pw-cat` pulls a whole graph quantum (1024 frames, 4 KiB) per
/// cycle; with nothing queued it plays silence in between, heard as a crackling "electric" mic.
const MIC_PREFILL: usize = 7680;

/// Bytes queued in a pipe (`FIONREAD` works on either end).
fn pipe_queued(fd: RawFd) -> Option<usize> {
    let mut n: libc::c_int = 0;
    // SAFETY: FIONREAD writes one c_int.
    (unsafe { libc::ioctl(fd, libc::FIONREAD, &mut n) } == 0).then_some(n.max(0) as usize)
}

/// Jitter buffer in front of the microphone pipe: holds packets back until `MIC_PREFILL` is
/// available after the pipe ran dry, and caps the pipe at `MIC_QUEUE_MAX`.
struct MicQueue {
    fd: RawFd,
    pending: Vec<u8>,
    priming: bool,
}

impl MicQueue {
    fn new(fd: RawFd) -> Self {
        Self {
            fd,
            pending: Vec::with_capacity(MIC_PREFILL + AUDIO_FRAME_BYTES),
            priming: true,
        }
    }

    /// Queue one packet; returns the bytes dropped, or an error if the pipe broke.
    fn push(&mut self, pcm: &[u8]) -> std::io::Result<usize> {
        let queued = pipe_queued(self.fd).unwrap_or(0);
        if !self.priming && queued == 0 {
            self.priming = true;
        }
        if self.priming {
            self.pending.extend_from_slice(pcm);
            if self.pending.len() < MIC_PREFILL {
                return Ok(0);
            }
            self.priming = false;
            let res = write_mic_pcm(self.fd, &self.pending);
            self.pending.clear();
            return res;
        }
        if queued + pcm.len() > MIC_QUEUE_MAX {
            return Ok(pcm.len());
        }
        write_mic_pcm(self.fd, pcm)
    }
}

/// Write PCM to the microphone pipe without ever blocking. Chunks of at most `PIPE_BUF` bytes
/// (a multiple of the 4-byte stereo frame) are written atomically, so a full pipe drops whole
/// chunks and never misaligns samples. Returns the bytes dropped, or an error if the pipe broke.
fn write_mic_pcm(fd: RawFd, pcm: &[u8]) -> std::io::Result<usize> {
    const CHUNK: usize = libc::PIPE_BUF;
    let mut dropped = 0;
    for chunk in pcm.chunks(CHUNK) {
        loop {
            // SAFETY: `chunk` is a valid buffer for its whole length.
            let n = unsafe { libc::write(fd, chunk.as_ptr().cast(), chunk.len()) };
            if n >= 0 {
                break;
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
    mut stop_rx: watch::Receiver<bool>,
    routing: AudioRouting,
) {
    tokio::spawn(async move {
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
        if routing.keep_pc_output {
            // Mirror whatever the PC plays (default sink monitor); PC speakers keep playing.
            cmd.arg("stream.capture.sink=true");
        } else {
            // Be the "PICO Headset" output device ourselves: apps play into this stream.
            cmd.arg(format!(
                "media.class=Audio/Sink node.name={HEADSET_SPEAKER_NODE} node.description=\"PICO Headset\" \
                 node.nick=\"PICO Headset\" device.icon-name=audio-headset"
            ));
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
                    headset_only = !routing.keep_pc_output,
                    "started PipeWire desktop audio capture (48kHz s16le 2ch)"
                );
                if !routing.keep_pc_output {
                    acquire_default(DefaultKind::Sink, HEADSET_SPEAKER_NODE).await;
                }
                tokio::spawn(publish_audio_nodes());
                let mut stdout = proc.stdout.take().unwrap();
                let mut buf = vec![0u8; AUDIO_FRAME_BYTES];
                // Frames the transport had no room for are dropped (audio keeps headroom in the
                // control queue for RPC); count them, since drops sound like a dull, gritty stream.
                let (mut sent, mut dropped) = (0u64, 0u64);
                let mut window = std::time::Instant::now();
                let reason = loop {
                    tokio::select! {
                        res = stop_rx.changed() => {
                            if res.is_err() || *stop_rx.borrow() {
                                break "stopped";
                            }
                        }
                        res = stdout.read_exact(&mut buf) => {
                            if let Err(e) = res {
                                debug!("PipeWire audio capture read failed: {e}");
                                break "pw-cat capture ended";
                            }
                            let ch = channel.load(Ordering::Relaxed);
                            match sender.try_send_audio(ch, Bytes::copy_from_slice(&buf)) {
                                Ok(true) => sent += 1,
                                Ok(false) => dropped += 1,
                                Err(_) => break "transport closed",
                            }
                            if window.elapsed() >= std::time::Duration::from_secs(10) {
                                if dropped > 0 {
                                    warn!(channel = ch, sent, dropped, "desktop audio frames dropped in the last 10 s");
                                } else {
                                    debug!(channel = ch, sent, "desktop audio frames sent in the last 10 s");
                                }
                                (sent, dropped) = (0, 0);
                                window = std::time::Instant::now();
                            }
                        }
                    }
                };
                info!(
                    channel = channel.load(Ordering::Relaxed),
                    reason, "PipeWire desktop audio capture stopped"
                );
                if !routing.keep_pc_output {
                    release_default(DefaultKind::Sink, HEADSET_SPEAKER_NODE).await;
                }
                let _ = proc.kill().await;
                let _ = std::fs::remove_file(audio_nodes_path());
            }
            Err(e) => {
                warn!(
                    channel = channel.load(Ordering::Relaxed),
                    "pw-cat unavailable ({e}); audio sender idle"
                );
                while !*stop_rx.borrow() {
                    if stop_rx.changed().await.is_err() {
                        break;
                    }
                }
            }
        }
    });
}

/// Spawn headset microphone receiver (HMD mic -> "PICO Headset Microphone" input device).
pub fn spawn_audio_receiver(
    mut rx: mpsc::Receiver<Bytes>,
    mut stop_rx: watch::Receiver<bool>,
    routing: AudioRouting,
) {
    tokio::spawn(async move {
        // The playback stream itself is the `Audio/Source` device apps record from; it is never
        // linked to the PC speakers (no feedback loop).
        let mut cmd = Command::new("pw-cat");
        cmd.args([
                "--playback",
                "--raw",
                "--format=s16",
                "--rate=48000",
                "--channels=2",
                "--latency=10ms",
                "-P",
                &format!(
                    "media.class=Audio/Source node.name={HEADSET_MIC_NODE} \
                     node.description=\"PICO Headset Microphone\" node.nick=\"PICO Headset Microphone\" \
                     device.icon-name=audio-input-microphone"
                ),
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
        die_with_parent(&mut cmd);
        let child = cmd.spawn();
        let mut proc_opt = match child {
            Ok(p) => {
                info!(
                    default_input = !routing.keep_pc_mic,
                    "started PICO headset microphone source"
                );
                if !routing.keep_pc_mic {
                    acquire_default(DefaultKind::Source, HEADSET_MIC_NODE).await;
                }
                Some(p)
            }
            Err(e) => {
                warn!("pw-cat playback unavailable ({e}); discarding HMD mic PCM");
                None
            }
        };
        let mut mic_bytes: u64 = 0;
        let mut dropped_bytes: u64 = 0;
        // 10 s window: packets, bytes dropped at the pipe, largest gap between packets.
        let mut win_start = std::time::Instant::now();
        let mut win_pkts: u32 = 0;
        let mut win_dropped: u64 = 0;
        let mut win_max_gap = std::time::Duration::ZERO;
        let mut last_pkt: Option<std::time::Instant> = None;
        // Written with non-blocking `write(2)` (see `write_mic_pcm`): an awaited write would hang
        // once the pipe fills while nothing records, and this task would then never see `stop_rx`,
        // leaking one `pw-cat` per session.
        let stdin = proc_opt.as_mut().and_then(|p| p.stdin.take());
        let mic_fd = stdin.as_ref().map(|s| s.as_raw_fd());
        if let Some(fd) = mic_fd {
            // SAFETY: plain fcntl calls on a pipe fd we own.
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFL);
                libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                libc::fcntl(fd, libc::F_SETPIPE_SZ, MIC_PIPE_BYTES);
            }
        }
        let mut mic_queue = mic_fd.map(MicQueue::new);

        loop {
            tokio::select! {
                res = stop_rx.changed() => {
                    if res.is_err() || *stop_rx.borrow() {
                        break;
                    }
                }
                pkt = rx.recv() => {
                    let Some(pcm) = pkt else { break };
                    if mic_bytes == 0 {
                        info!(bytes = pcm.len(), "first headset microphone audio received");
                    }
                    mic_bytes += pcm.len() as u64;
                    let now = std::time::Instant::now();
                    if let Some(prev) = last_pkt.replace(now) {
                        win_max_gap = win_max_gap.max(now - prev);
                    }
                    win_pkts += 1;
                    if now - win_start >= std::time::Duration::from_secs(10) {
                        info!(
                            packets = win_pkts,
                            dropped_bytes = win_dropped,
                            max_gap_ms = win_max_gap.as_millis() as u64,
                            "headset microphone 10 s stats"
                        );
                        win_start = now;
                        win_pkts = 0;
                        win_dropped = 0;
                        win_max_gap = std::time::Duration::ZERO;
                    }
                    if let Some(q) = mic_queue.as_mut() {
                        match q.push(&pcm) {
                            Ok(n) => {
                                dropped_bytes += n as u64;
                                win_dropped += n as u64;
                            }
                            Err(e) => {
                                debug!("headset microphone pipe closed: {e}");
                                mic_queue = None;
                            }
                        }
                    }
                }
            }
        }
        drop(stdin);
        if let Some(mut p) = proc_opt {
            if !routing.keep_pc_mic {
                release_default(DefaultKind::Source, HEADSET_MIC_NODE).await;
            }
            let _ = p.kill().await;
        }
        debug!(
            mic_bytes,
            dropped_bytes, "headset microphone receiver stopped"
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mic_queue_prefills_then_caps_the_pipe() {
        let mut fds = [0; 2];
        // SAFETY: plain pipe/fcntl calls on fds owned by this test.
        unsafe {
            assert_eq!(libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK), 0);
            libc::fcntl(fds[1], libc::F_SETPIPE_SZ, MIC_PIPE_BYTES);
        }
        let pcm = vec![7u8; AUDIO_FRAME_BYTES];
        let mut q = MicQueue::new(fds[1]);
        // Held back until the cushion is there, then written in one go.
        for _ in 0..MIC_PREFILL / AUDIO_FRAME_BYTES - 1 {
            assert_eq!(q.push(&pcm).unwrap(), 0);
            assert_eq!(pipe_queued(fds[0]), Some(0));
        }
        assert_eq!(q.push(&pcm).unwrap(), 0);
        assert_eq!(pipe_queued(fds[0]), Some(MIC_PREFILL));
        // Nobody reads: the pipe stops growing at the cap.
        let mut dropped = 0;
        for _ in 0..64 {
            dropped += q.push(&pcm).unwrap();
        }
        assert!(dropped > 0);
        let queued = pipe_queued(fds[0]).unwrap();
        assert!(queued <= MIC_QUEUE_MAX && queued + AUDIO_FRAME_BYTES > MIC_QUEUE_MAX);
        // Drained: the next packet starts a new cushion instead of going straight through.
        let mut sink = vec![0u8; MIC_PIPE_BYTES as usize];
        // SAFETY: reading into our own buffer.
        unsafe { libc::read(fds[0], sink.as_mut_ptr().cast(), sink.len()) };
        assert_eq!(q.push(&pcm).unwrap(), 0);
        assert_eq!(pipe_queued(fds[0]), Some(0));
        // SAFETY: closing our own fds.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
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
