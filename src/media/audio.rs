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
//!   - Both devices are pipewire-pulse modules (`pactl`) created on first use and reused while
//!     streaming. When the last microphone receiver stops, any attached recording streams are
//!     handed back to the default source and the microphone source is unloaded if no app still
//!     uses it; on service stop (or by hand via `remove_headset_devices`), both devices hand off
//!     active streams and unload if unused. Previous defaults are restored on stop (and on the
//!     next start if the server died while streaming).

use std::os::fd::{AsRawFd, RawFd};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};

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
    fn media_class(self) -> &'static str {
        match self {
            DefaultKind::Sink => "Audio/Sink",
            DefaultKind::Source => "Audio/Source",
        }
    }
}

/// Incremented whenever the server runtime stops so in-flight audio tasks cannot re-acquire
/// headset defaults after `restore_audio_routing()` has run.
static AUDIO_ROUTING_EPOCH: AtomicU64 = AtomicU64::new(0);

fn current_routing_epoch() -> u64 {
    AUDIO_ROUTING_EPOCH.load(Ordering::SeqCst)
}

/// Prevent any already-spawned audio stream tasks from switching the system default audio device
/// to the headset while the runtime is shutting down.
pub fn cancel_audio_routing() {
    AUDIO_ROUTING_EPOCH.fetch_add(1, Ordering::SeqCst);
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

fn should_restore_default(
    configured: Option<&str>,
    effective: Option<&str>,
    headset_node: &str,
) -> bool {
    configured == Some(headset_node)
        || (configured.is_none() && effective == Some(headset_node))
}

fn json_u64(v: &serde_json::Value) -> u64 {
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .unwrap_or(0)
}

/// Pick the best non-headset audio sink/source from `pw-dump` output when no previous default
/// was saved (e.g. fresh session where PipeWire had no configured default or a stale module
/// hijacked the effective default). Prefers real hardware (`device.class == "sound"`) and higher
/// `priority.session`.
fn select_fallback_default_from_pw_dump(
    objs: &[serde_json::Value],
    media_class: &str,
    exclude: &str,
) -> Option<String> {
    objs.iter()
        .filter(|o| o["type"].as_str() == Some("PipeWire:Interface:Node"))
        .filter_map(|o| {
            let props = o.get("info")?.get("props")?;
            if props["media.class"].as_str() != Some(media_class) {
                return None;
            }
            if props["node.disabled"].as_bool() == Some(true) {
                return None;
            }
            let name = props["node.name"].as_str()?;
            if name == exclude || name == HEADSET_SPEAKER_NODE || name == HEADSET_MIC_NODE {
                return None;
            }
            let is_sound = props["device.class"].as_str() == Some("sound");
            let prio_session = json_u64(&props["priority.session"]);
            let prio_driver = json_u64(&props["priority.driver"]);
            Some(((is_sound, prio_session, prio_driver), name.to_string()))
        })
        .max_by_key(|(rank, _)| *rank)
        .map(|(_, name)| name)
}

async fn pick_fallback_default(kind: DefaultKind, exclude: &str) -> Option<String> {
    let out = Command::new("pw-dump").output().await.ok()?;
    let objs = serde_json::from_slice::<Vec<serde_json::Value>>(&out.stdout).ok()?;
    select_fallback_default_from_pw_dump(&objs, kind.media_class(), exclude)
}

async fn restore_default_if_headset(
    kind: DefaultKind,
    node: &str,
    saved: Option<&str>,
    reason: &str,
) {
    let configured = get_configured_default(kind).await;
    let effective = get_default_entry(kind.effective_key()).await;
    if !should_restore_default(configured.as_deref(), effective.as_deref(), node) {
        return;
    }
    let target = match saved.filter(|s| *s != node) {
        Some(s) => Some(s.to_string()),
        None => pick_fallback_default(kind, node).await,
    };
    set_configured_default(kind, target.as_deref()).await;
    info!(key = kind.key(), restored = ?target, "{reason}");
}

/// Make `node` the default output/input while at least one stream holds it.
/// Returns `true` if this call acquired a reference (and must pair with `release_default`).
async fn acquire_default(
    kind: DefaultKind,
    node: &str,
    epoch: u64,
    stop_rx: &watch::Receiver<bool>,
) -> bool {
    let mut r = routes().lock().await;
    if *stop_rx.borrow() || current_routing_epoch() != epoch {
        return false;
    }
    let route = match kind {
        DefaultKind::Sink => &mut r.sink,
        DefaultKind::Source => &mut r.source,
    };
    route.refs += 1;
    if route.refs > 1 {
        return true;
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
    true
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
    let saved = route.saved.take();
    restore_default_if_headset(kind, node, saved.as_deref(), "restored default audio device").await;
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

/// Synchronously restore default output/input devices if they are still pointing at the PICO
/// headset devices. Called during server shutdown so exiting the process never leaves PipeWire
/// routed to the headset while detached stream tasks are still winding down.
pub async fn restore_audio_routing() {
    let mut r = routes().lock().await;
    let state = load_routing_state();
    for (kind, node) in [
        (DefaultKind::Sink, HEADSET_SPEAKER_NODE),
        (DefaultKind::Source, HEADSET_MIC_NODE),
    ] {
        let route = match kind {
            DefaultKind::Sink => &mut r.sink,
            DefaultKind::Source => &mut r.source,
        };
        route.refs = 0;
        let saved = route.saved.take().or_else(|| {
            state
                .get(kind.state_key())
                .and_then(|v| v.as_str())
                .map(str::to_string)
        });
        restore_default_if_headset(
            kind,
            node,
            saved.as_deref(),
            "restored default audio device on shutdown",
        )
        .await;
    }
    save_routing_state(&serde_json::Map::new());
    let _ = std::fs::remove_file(audio_nodes_path());
}

/// Restore defaults left switched to the headset devices by a server that exited while
/// streaming. Call once at startup.
pub async fn recover_audio_routing() {
    let _r = routes().lock().await;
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
        restore_default_if_headset(
            kind,
            node,
            saved.as_str(),
            "recovered default audio device from a previous session",
        )
        .await;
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

/// FIFO the headset microphone pipe source reads from.
fn mic_fifo_path() -> std::path::PathBuf {
    pico_data_dir().join("headset-mic.fifo")
}

/// Run `pactl`; stdout on success.
async fn pactl(args: &[&str]) -> Option<String> {
    let out = Command::new("pactl").args(args).output().await;
    match out {
        Ok(o) if o.status.success() => Some(String::from_utf8_lossy(&o.stdout).into_owned()),
        Ok(o) => {
            warn!(?args, stderr = %String::from_utf8_lossy(&o.stderr).trim(), "pactl failed");
            None
        }
        Err(e) => {
            warn!(?args, "pactl unavailable: {e}");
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

static ACTIVE_SPEAKER_SENDERS: AtomicUsize = AtomicUsize::new(0);
static ACTIVE_MIC_RECEIVERS: AtomicUsize = AtomicUsize::new(0);

/// Refcount guard keeping a shared headset audio device alive while a sender or receiver uses it.
struct ActiveDeviceGuard(&'static AtomicUsize);

impl ActiveDeviceGuard {
    fn acquire(counter: &'static AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self(counter)
    }
}

impl Drop for ActiveDeviceGuard {
    fn drop(&mut self) {
        let _ = self
            .0
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                Some(n.saturating_sub(1))
            });
    }
}

/// Extract column 0 (device ID) for every `pactl list short sinks|sources` line whose name matches
/// any entry in `names`.
fn parse_short_device_ids<'a>(list_short: &'a str, names: &[&str]) -> Vec<&'a str> {
    list_short
        .lines()
        .filter_map(|line| {
            let mut cols = line.split('\t');
            let id = cols.next()?.trim();
            let name = cols.next()?.trim();
            (!id.is_empty() && names.contains(&name)).then_some(id)
        })
        .collect()
}

/// Extract column 0 (stream ID) for every `pactl list short sink-inputs|source-outputs` line
/// attached to any device ID in `device_ids`.
fn parse_streams_on_devices<'a>(streams_short: &'a str, device_ids: &[&str]) -> Vec<&'a str> {
    if device_ids.is_empty() {
        return Vec::new();
    }
    streams_short
        .lines()
        .filter_map(|line| {
            let mut cols = line.split('\t');
            let stream_id = cols.next()?.trim();
            let dev_id = cols.next()?.trim();
            (!stream_id.is_empty() && device_ids.contains(&dev_id)).then_some(stream_id)
        })
        .collect()
}

/// Try to move any playback streams off `sink_name` onto the current default sink, then verify
/// neither `sink_name` nor its `.monitor` source still has attached streams. Returns `false` if
/// any application is still attached or if `pactl` cannot verify the device is idle.
async fn handoff_and_check_sink_idle(sink_name: &str) -> bool {
    let (Some(sinks), Some(sink_inputs), Some(sources), Some(source_outputs)) = (
        pactl(&["list", "short", "sinks"]).await,
        pactl(&["list", "short", "sink-inputs"]).await,
        pactl(&["list", "short", "sources"]).await,
        pactl(&["list", "short", "source-outputs"]).await,
    ) else {
        return false;
    };
    let sink_ids = parse_short_device_ids(&sinks, &[sink_name]);
    if sink_ids.is_empty() {
        return true;
    }
    let attached_inputs = parse_streams_on_devices(&sink_inputs, &sink_ids);
    if !attached_inputs.is_empty() {
        let target = pactl(&["get-default-sink"])
            .await
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && s != sink_name);
        if let Some(target) = target {
            for id in &attached_inputs {
                let _ = pactl(&["move-sink-input", id, &target]).await;
            }
        }
        let Some(after) = pactl(&["list", "short", "sink-inputs"]).await else {
            return false;
        };
        let remaining = parse_streams_on_devices(&after, &sink_ids);
        if !remaining.is_empty() {
            info!(
                node = sink_name,
                streams = remaining.len(),
                "keeping PICO headset speaker device loaded while still in use"
            );
            return false;
        }
    }
    let monitor = format!("{sink_name}.monitor");
    let monitor_ids = parse_short_device_ids(&sources, &[monitor.as_str()]);
    let attached_monitors = parse_streams_on_devices(&source_outputs, &monitor_ids);
    if !attached_monitors.is_empty() {
        info!(
            node = sink_name,
            streams = attached_monitors.len(),
            "keeping PICO headset speaker device loaded while its monitor is in use"
        );
        return false;
    }
    true
}

/// Try to move any recording streams off `source_name` onto the current default source, then
/// verify no recording stream remains attached. Returns `false` if any application is still
/// attached or if `pactl` cannot verify the device is idle.
async fn handoff_and_check_source_idle(source_name: &str) -> bool {
    let (Some(sources), Some(source_outputs)) = (
        pactl(&["list", "short", "sources"]).await,
        pactl(&["list", "short", "source-outputs"]).await,
    ) else {
        return false;
    };
    let source_ids = parse_short_device_ids(&sources, &[source_name]);
    if source_ids.is_empty() {
        return true;
    }
    let attached = parse_streams_on_devices(&source_outputs, &source_ids);
    if !attached.is_empty() {
        let target = pactl(&["get-default-source"])
            .await
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && s != source_name && !s.ends_with(".monitor"));
        if let Some(target) = target {
            for id in &attached {
                let _ = pactl(&["move-source-output", id, &target]).await;
            }
        }
        let Some(after) = pactl(&["list", "short", "source-outputs"]).await else {
            return false;
        };
        let remaining = parse_streams_on_devices(&after, &source_ids);
        if !remaining.is_empty() {
            info!(
                node = source_name,
                streams = remaining.len(),
                "keeping PICO headset microphone device loaded while still in use"
            );
            return false;
        }
    }
    true
}

/// Make sure the "PICO Headset" null sink exists (reused if present) and acquire an active sender
/// guard so concurrent cleanup never unloads the sink while we are using it.
async fn ensure_headset_speaker() -> Option<ActiveDeviceGuard> {
    let _g = devices_lock().lock().await;
    if device_exists("sinks", HEADSET_SPEAKER_NODE).await {
        return Some(ActiveDeviceGuard::acquire(&ACTIVE_SPEAKER_SENDERS));
    }
    let name = format!("sink_name={HEADSET_SPEAKER_NODE}");
    let ok = pactl(&[
        "load-module",
        "module-null-sink",
        &name,
        "rate=48000",
        "channels=2",
        "sink_properties='device.description=\"PICO Headset\" priority.session=100'",
    ])
    .await
    .is_some();
    if ok {
        info!(
            node = HEADSET_SPEAKER_NODE,
            "created PICO headset speaker device"
        );
        Some(ActiveDeviceGuard::acquire(&ACTIVE_SPEAKER_SENDERS))
    } else {
        None
    }
}

/// Make sure the "PICO Headset Microphone" pipe source exists (reused if present) and acquire an
/// active receiver guard; returns the FIFO feeding it plus the refcount guard.
async fn ensure_headset_mic() -> Option<(std::path::PathBuf, ActiveDeviceGuard)> {
    let _g = devices_lock().lock().await;
    let fifo = mic_fifo_path();
    let have_fifo = std::fs::metadata(&fifo).is_ok_and(|m| {
        use std::os::unix::fs::FileTypeExt;
        m.file_type().is_fifo()
    });
    if device_exists("sources", HEADSET_MIC_NODE).await {
        if have_fifo {
            return Some((fifo, ActiveDeviceGuard::acquire(&ACTIVE_MIC_RECEIVERS)));
        }
        warn!(
            node = HEADSET_MIC_NODE,
            "a headset microphone device without our FIFO exists (another PICO Connect?); adding ours"
        );
    }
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
        "source_properties='device.description=\"PICO Headset Microphone\" priority.session=100'",
    ])
    .await?;
    info!(node = HEADSET_MIC_NODE, fifo = %fifo.display(), "created PICO headset microphone device");
    Some((fifo, ActiveDeviceGuard::acquire(&ACTIVE_MIC_RECEIVERS)))
}

/// Unload our headset PipeWire-Pulse modules (`speaker` null sink and/or `mic` pipe source) after
/// verifying no active sender/receiver or external application still uses each device (handing off
/// attached streams to the current default sink/source first).
async fn unload_headset_modules(remove_speaker: bool, remove_mic: bool) -> usize {
    let _g = devices_lock().lock().await;
    let can_remove_speaker = remove_speaker
        && ACTIVE_SPEAKER_SENDERS.load(Ordering::Acquire) == 0
        && handoff_and_check_sink_idle(HEADSET_SPEAKER_NODE).await;
    let can_remove_mic = remove_mic
        && ACTIVE_MIC_RECEIVERS.load(Ordering::Acquire) == 0
        && handoff_and_check_source_idle(HEADSET_MIC_NODE).await;
    if !can_remove_speaker && !can_remove_mic {
        return 0;
    }
    let Some(modules) = pactl(&["list", "short", "modules"]).await else {
        return 0;
    };
    let speaker = format!("sink_name={HEADSET_SPEAKER_NODE}");
    let mic = format!("source_name={HEADSET_MIC_NODE}");
    let mut removed = 0;
    for line in modules.lines() {
        let mut cols = line.split('\t');
        let (Some(id), Some(module), args) = (cols.next(), cols.next(), cols.next().unwrap_or(""))
        else {
            continue;
        };
        let is_speaker = can_remove_speaker
            && module == "module-null-sink"
            && args.split_whitespace().any(|a| a == speaker);
        let is_mic = can_remove_mic
            && module == "module-pipe-source"
            && args.split_whitespace().any(|a| a == mic);
        if (is_speaker || is_mic) && pactl(&["unload-module", id]).await.is_some() {
            removed += 1;
        }
    }
    removed
}

/// Remove the headset microphone pipe source when the last receiver stops and no app still uses it.
async fn remove_headset_mic_if_unused() -> usize {
    let removed = unload_headset_modules(false, true).await;
    if removed > 0 {
        info!(
            removed,
            node = HEADSET_MIC_NODE,
            "removed PICO headset microphone device"
        );
    }
    removed
}

/// Wait briefly for stopping audio sender/receiver tasks to release their guards, then restore
/// defaults and remove any unused headset audio devices on service shutdown.
pub async fn remove_headset_devices_on_stop() -> usize {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(500);
    while (ACTIVE_SPEAKER_SENDERS.load(Ordering::Acquire) > 0
        || ACTIVE_MIC_RECEIVERS.load(Ordering::Acquire) > 0)
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    remove_headset_devices().await
}

/// Remove the headset devices (on service stop or manually) when no active stream or app still
/// holds them. Defaults are restored and attached streams are handed off to the default device
/// before unloading. Returns how many were removed.
pub async fn remove_headset_devices() -> usize {
    restore_audio_routing().await;
    let removed = unload_headset_modules(true, true).await;
    info!(removed, "removed PICO headset audio devices");
    removed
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

fn pw_cat_record_args(headset_sink: bool) -> Vec<String> {
    let mut args = vec![
        "--record".to_string(),
        "--raw".to_string(),
        "--format=s16".to_string(),
        "--rate=48000".to_string(),
        "--channels=2".to_string(),
        "--latency=10ms".to_string(),
        // Record a sink's monitor: the "PICO Headset" sink apps play into, or (keep_pc_output)
        // whatever the PC plays on its default sink, whose speakers keep playing.
        "-P".to_string(),
        "stream.capture.sink=true".to_string(),
    ];
    if headset_sink {
        // Keep WirePlumber from redirecting the capture stream onto an upstream smart filter
        // (such as Superwhisper Muffle): apps that target `pico_headset_speaker` directly with
        // `node.dont-reconnect=true` (e.g. Folio) bypass smart filters and only appear on the
        // headset sink's own monitor.
        args.push("-P".to_string());
        args.push("node.dont-reconnect=true".to_string());
        args.push(format!("--target={HEADSET_SPEAKER_NODE}"));
    }
    args.push("-".to_string());
    args
}

/// Spawn desktop audio capture (PC -> HMD speaker) on `channel`.
pub fn spawn_audio_sender(
    sender: PeerSender,
    channel: Arc<AtomicU8>,
    mut stop_rx: watch::Receiver<bool>,
    routing: AudioRouting,
) {
    let epoch = current_routing_epoch();
    tokio::spawn(async move {
        if *stop_rx.borrow() || current_routing_epoch() != epoch {
            return;
        }
        let speaker_guard = if !routing.keep_pc_output {
            ensure_headset_speaker().await
        } else {
            None
        };
        let headset_sink = speaker_guard.is_some();
        if *stop_rx.borrow() || current_routing_epoch() != epoch {
            drop(speaker_guard);
            return;
        }
        let mut cmd = Command::new("pw-cat");
        cmd.args(pw_cat_record_args(headset_sink));
        die_with_parent(&mut cmd);
        let child = cmd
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
                let acquired = if headset_sink {
                    acquire_default(DefaultKind::Sink, HEADSET_SPEAKER_NODE, epoch, &stop_rx).await
                } else {
                    false
                };
                if *stop_rx.borrow() || current_routing_epoch() != epoch {
                    if acquired {
                        release_default(DefaultKind::Sink, HEADSET_SPEAKER_NODE).await;
                    }
                    let _ = proc.kill().await;
                    drop(speaker_guard);
                    return;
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
                if acquired {
                    release_default(DefaultKind::Sink, HEADSET_SPEAKER_NODE).await;
                }
                let _ = proc.kill().await;
                let _ = std::fs::remove_file(audio_nodes_path());
                drop(speaker_guard);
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
    let epoch = current_routing_epoch();
    tokio::spawn(async move {
        if *stop_rx.borrow() || current_routing_epoch() != epoch {
            return;
        }
        // The pipe source is the device apps record from; it is never linked to the PC speakers
        // (no feedback loop). Written with non-blocking `write(2)` (see `write_mic_pcm`): an
        // awaited write would hang once the FIFO fills while nothing records, and this task would
        // then never see `stop_rx`.
        let (fifo, mic_guard) = match ensure_headset_mic().await {
            Some((path, guard)) => {
                use std::os::unix::fs::OpenOptionsExt;
                let file = match std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&path)
                {
                    Ok(f) => Some(f),
                    Err(e) => {
                        warn!(fifo = %path.display(), "cannot open headset microphone FIFO ({e}); discarding HMD mic PCM");
                        None
                    }
                };
                (file, Some(guard))
            }
            None => {
                warn!("headset microphone device unavailable; discarding HMD mic PCM");
                (None, None)
            }
        };
        if *stop_rx.borrow() || current_routing_epoch() != epoch {
            drop(fifo);
            if mic_guard.is_some() {
                drop(mic_guard);
                remove_headset_mic_if_unused().await;
            }
            return;
        }
        let acquired = if fifo.is_some() {
            info!(
                default_input = !routing.keep_pc_mic,
                "started PICO headset microphone source"
            );
            if !routing.keep_pc_mic {
                acquire_default(DefaultKind::Source, HEADSET_MIC_NODE, epoch, &stop_rx).await
            } else {
                false
            }
        } else {
            false
        };
        if *stop_rx.borrow() || current_routing_epoch() != epoch {
            if acquired {
                release_default(DefaultKind::Source, HEADSET_MIC_NODE).await;
            }
            drop(fifo);
            if mic_guard.is_some() {
                drop(mic_guard);
                remove_headset_mic_if_unused().await;
            }
            return;
        }
        let mut mic_bytes: u64 = 0;
        let mut dropped_bytes: u64 = 0;
        // 10 s window: packets, bytes dropped at the pipe, largest gap between packets.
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
        if acquired {
            release_default(DefaultKind::Source, HEADSET_MIC_NODE).await;
        }
        drop(mic_queue);
        drop(fifo);
        if mic_guard.is_some() {
            drop(mic_guard);
            remove_headset_mic_if_unused().await;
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

    #[test]
    fn should_restore_default_respects_user_override_and_catches_autopick() {
        assert!(should_restore_default(
            Some(HEADSET_SPEAKER_NODE),
            Some(HEADSET_SPEAKER_NODE),
            HEADSET_SPEAKER_NODE,
        ));
        assert!(should_restore_default(
            Some(HEADSET_SPEAKER_NODE),
            Some("alsa_output.speaker"),
            HEADSET_SPEAKER_NODE,
        ));
        assert!(should_restore_default(
            None,
            Some(HEADSET_MIC_NODE),
            HEADSET_MIC_NODE,
        ));
        assert!(!should_restore_default(
            Some("alsa_output.hdmi"),
            Some("alsa_output.hdmi"),
            HEADSET_SPEAKER_NODE,
        ));
        assert!(!should_restore_default(
            None,
            Some("alsa_input.mic"),
            HEADSET_MIC_NODE,
        ));
    }

    #[test]
    fn select_fallback_default_prefers_highest_priority_hardware_device() {
        let dump: Vec<serde_json::Value> = serde_json::from_value(serde_json::json!([
            {
                "type": "PipeWire:Interface:Node",
                "info": {
                    "props": {
                        "node.name": HEADSET_SPEAKER_NODE,
                        "media.class": "Audio/Sink",
                        "priority.session": 2000
                    }
                }
            },
            {
                "type": "PipeWire:Interface:Node",
                "info": {
                    "props": {
                        "node.name": "superwhisper_muffle",
                        "media.class": "Audio/Sink",
                        "priority.session": 5000
                    }
                }
            },
            {
                "type": "PipeWire:Interface:Node",
                "info": {
                    "props": {
                        "node.name": "alsa_output.hdmi1",
                        "media.class": "Audio/Sink",
                        "device.class": "sound",
                        "priority.session": 705,
                        "priority.driver": 705
                    }
                }
            },
            {
                "type": "PipeWire:Interface:Node",
                "info": {
                    "props": {
                        "node.name": "alsa_output.speaker",
                        "media.class": "Audio/Sink",
                        "device.class": "sound",
                        "priority.session": 1009,
                        "priority.driver": 1009
                    }
                }
            },
            {
                "type": "PipeWire:Interface:Node",
                "info": {
                    "props": {
                        "node.name": HEADSET_MIC_NODE,
                        "media.class": "Audio/Source",
                        "priority.session": 2000,
                        "priority.driver": 50000
                    }
                }
            },
            {
                "type": "PipeWire:Interface:Node",
                "info": {
                    "props": {
                        "node.name": "alsa_input.mic1",
                        "media.class": "Audio/Source",
                        "device.class": "sound",
                        "priority.session": "1648",
                        "priority.driver": 1648
                    }
                }
            }
        ]))
        .unwrap();

        assert_eq!(
            select_fallback_default_from_pw_dump(&dump, "Audio/Sink", HEADSET_SPEAKER_NODE)
                .as_deref(),
            Some("alsa_output.speaker")
        );
        assert_eq!(
            select_fallback_default_from_pw_dump(&dump, "Audio/Source", HEADSET_MIC_NODE)
                .as_deref(),
            Some("alsa_input.mic1")
        );
    }

    #[tokio::test]
    async fn cancel_audio_routing_blocks_stale_acquire() {
        let epoch = current_routing_epoch();
        let (_stop_tx, stop_rx) = watch::channel(false);
        cancel_audio_routing();
        assert!(
            !acquire_default(DefaultKind::Sink, HEADSET_SPEAKER_NODE, epoch, &stop_rx).await
        );
        let (stop_tx2, stop_rx2) = watch::channel(true);
        let _ = stop_tx2;
        let fresh_epoch = current_routing_epoch();
        assert!(
            !acquire_default(DefaultKind::Source, HEADSET_MIC_NODE, fresh_epoch, &stop_rx2).await
        );
    }

    #[test]
    fn pw_cat_record_args_pins_headset_sink_monitor_directly() {
        let headset = pw_cat_record_args(true);
        assert!(headset.iter().any(|a| a == "stream.capture.sink=true"));
        assert!(headset.iter().any(|a| a == "node.dont-reconnect=true"));
        assert!(
            headset
                .iter()
                .any(|a| a == &format!("--target={HEADSET_SPEAKER_NODE}"))
        );
        assert_eq!(headset.last().map(String::as_str), Some("-"));

        let shared = pw_cat_record_args(false);
        assert!(shared.iter().any(|a| a == "stream.capture.sink=true"));
        assert!(!shared.iter().any(|a| a == "node.dont-reconnect=true"));
        assert!(!shared.iter().any(|a| a.starts_with("--target=")));
        assert_eq!(shared.last().map(String::as_str), Some("-"));
    }

    #[test]
    fn parses_pactl_device_and_attached_stream_ids() {
        let sinks = "\
104\tsuperwhisper_muffle\tPipeWire\tfloat32le 2ch 48000Hz\tSUSPENDED
210\tpico_headset_speaker\tPipeWire\ts16le 2ch 48000Hz\tRUNNING
165\talsa_output.speaker\tPipeWire\ts32le 2ch 48000Hz\tSUSPENDED
";
        let sink_inputs = "\
105\t165\t-\tPipeWire\tfloat32le 2ch 48000Hz
311\t210\t42\tprotocol-native.c\tfloat32le 2ch 48000Hz
312\t210\t43\tPipeWire\tfloat32le 2ch 48000Hz
";
        let sink_ids = parse_short_device_ids(sinks, &[HEADSET_SPEAKER_NODE]);
        assert_eq!(sink_ids, vec!["210"]);
        assert_eq!(
            parse_streams_on_devices(sink_inputs, &sink_ids),
            vec!["311", "312"]
        );
        assert!(parse_streams_on_devices(sink_inputs, &["999"]).is_empty());

        let sources = "\
210\tpico_headset_speaker.monitor\tPipeWire\ts16le 2ch 48000Hz\tRUNNING
211\tpico_headset_mic\tPipeWire\ts16le 2ch 48000Hz\tRUNNING
";
        let source_outputs = "\
401\t210\t-\tPipeWire\ts16le 2ch 48000Hz
402\t211\t55\tprotocol-native.c\ts16le 2ch 48000Hz
";
        let mic_ids = parse_short_device_ids(sources, &[HEADSET_MIC_NODE]);
        assert_eq!(mic_ids, vec!["211"]);
        assert_eq!(parse_streams_on_devices(source_outputs, &mic_ids), vec!["402"]);
        let mon_ids =
            parse_short_device_ids(sources, &[&format!("{HEADSET_SPEAKER_NODE}.monitor")]);
        assert_eq!(mon_ids, vec!["210"]);
        assert_eq!(parse_streams_on_devices(source_outputs, &mon_ids), vec!["401"]);
    }

    #[test]
    fn active_device_guard_tracks_concurrent_users() {
        static TEST_COUNTER: AtomicUsize = AtomicUsize::new(0);
        let g1 = ActiveDeviceGuard::acquire(&TEST_COUNTER);
        assert_eq!(TEST_COUNTER.load(Ordering::Acquire), 1);
        let g2 = ActiveDeviceGuard::acquire(&TEST_COUNTER);
        assert_eq!(TEST_COUNTER.load(Ordering::Acquire), 2);
        drop(g1);
        assert_eq!(TEST_COUNTER.load(Ordering::Acquire), 1);
        drop(g2);
        assert_eq!(TEST_COUNTER.load(Ordering::Acquire), 0);
    }
}
