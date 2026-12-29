use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DefaultKind {
    Sink,
    Source,
}

impl DefaultKind {
    pub(super) fn key(self) -> &'static str {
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
pub(super) struct DefaultRoute {
    pub(super) refs: u32,
    pub(super) engaged: bool,
    /// Previously configured default (`None` = there was no configured default).
    pub(super) saved: Option<String>,
}

pub(super) struct Routes {
    pub(super) sink: DefaultRoute,
    pub(super) source: DefaultRoute,
}

pub(super) fn routes() -> &'static tokio::sync::Mutex<Routes> {
    static R: std::sync::OnceLock<tokio::sync::Mutex<Routes>> = std::sync::OnceLock::new();
    R.get_or_init(|| {
        tokio::sync::Mutex::new(Routes {
            sink: DefaultRoute::default(),
            source: DefaultRoute::default(),
        })
    })
}

pub(super) fn routing_state_path() -> std::path::PathBuf {
    pico_data_dir().join("audio-routing.json")
}

pub(super) fn load_routing_state() -> serde_json::Map<String, serde_json::Value> {
    std::fs::read(routing_state_path())
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

pub(super) fn save_routing_state(map: &serde_json::Map<String, serde_json::Value>) -> bool {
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
pub(super) fn found_default_metadata(text: &str) -> bool {
    text.lines().any(|l| l.strip_prefix("Found \"default\" metadata ")
        .is_some_and(|id| id.trim().parse::<u32>().is_ok()))
}

/// Distinguish a valid empty key from an unavailable or malformed metadata server.
pub(super) async fn get_default_entry(key: &str) -> anyhow::Result<Option<String>> {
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

pub(super) async fn set_configured_default(kind: DefaultKind, name: Option<&str>) -> bool {
    tokio::time::timeout(std::time::Duration::from_secs(1), write_default(kind, name))
        .await.unwrap_or(false)
}
pub(super) async fn write_default(kind: DefaultKind, name: Option<&str>) -> bool {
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
pub(super) async fn acquire_default(kind: DefaultKind, node: &str) {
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
pub(super) fn previous_sink<'a>(sinks: &'a str, saved: Option<&str>) -> Option<&'a str> {
    let names = sinks.lines().filter_map(|line| line.split('\t').nth(1))
        .filter(|s| {
            !s.is_empty()
                && *s != HEADSET_SPEAKER_NODE
                && *s != HEADSET_MIC_NODE
                && *s != "auto_null"
        });
    names.clone().find(|&name| Some(name) == saved).or_else(|| names.into_iter().next())
}

pub(super) async fn restore_default(kind: DefaultKind, node: &str, saved: Option<&str>) -> bool {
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
pub(super) async fn release_default(kind: DefaultKind, node: &str) {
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

pub(super) fn vrserver_running() -> bool {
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
pub(super) fn audio_nodes_path() -> std::path::PathBuf {
    pico_data_dir().join("audio-nodes.txt")
}

/// Look up the headset devices' node ids (`pw-dump`) and write `audio-nodes.txt`. The nodes
/// register asynchronously after `pw-cat` starts, so this retries for a moment.
/// When `include_speaker` is false (simultaneous PC + headset output), omit `playback=` so
/// SteamVR does not route UI audio to an unmonitored `pico_headset_speaker` sink.
pub(super) async fn publish_audio_nodes(include_speaker: bool) {
    let Ok(snapshot) = devices::Inventory::read().await else {
        return;
    };
    let sink_owner = if include_speaker {
        snapshot.owner(DefaultKind::Sink).ok().flatten()
    } else {
        None
    };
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
pub(super) fn mic_fifo_path() -> std::path::PathBuf {
    pico_data_dir().join("headset-mic.fifo")
}

/// Run `pactl`; stdout on success.
pub(super) async fn pactl(args: &[&str]) -> Option<String> {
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
pub(super) fn devices_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}



/// Make a `pw-cat` child die with the server (e.g. when the GUI exits without dropping the
/// runtime).
#[cfg(not(native_desktop))]
pub(super) fn die_with_parent(cmd: &mut Command) {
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

