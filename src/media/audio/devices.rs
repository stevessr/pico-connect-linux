//! Persistent virtual devices are independent of the short-lived routing lease.
use super::*;
use anyhow::{Context, Result, ensure};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DeviceAction {
    #[default]
    Inspect,
    Install,
    Uninstall,
    Auto(bool),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceStatus {
    pub speaker: bool,
    pub mic: bool,
    pub automatic: bool,
    pub busy: bool,
}

fn opt_out() -> std::path::PathBuf {
    pico_data_dir().join("audio-no-autoinstall")
}

pub(super) fn automatic() -> bool {
    matches!(opt_out().try_exists(), Ok(false))
}

fn set_automatic(on: bool) -> Result<()> {
    if on {
        match std::fs::remove_file(opt_out()) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            other => other?,
        }
    } else {
        std::fs::write(opt_out(), b"manual\n")?;
    }
    Ok(())
}

// A negotiated but idle channel holds no lease. Acquisition is serialized
// with management, and final cleanup stays inside the same watch write lock
// as the transition to zero (including concurrent peer shutdown).
fn users() -> &'static watch::Sender<usize> {
    static USERS: std::sync::OnceLock<watch::Sender<usize>> = std::sync::OnceLock::new();
    USERS.get_or_init(|| watch::channel(0).0)
}

pub(super) struct Lease;
impl Lease {
    pub fn acquire(_guard: &tokio::sync::MutexGuard<'_, ()>) -> Self {
        users().send_modify(|n| *n += 1);
        Self
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        users().send_modify(|n| {
            *n -= 1;
            if *n == 0 {
                let _ = std::fs::remove_file(audio_nodes_path());
            }
        });
    }
}

pub async fn drain_audio() {
    let mut active = users().subscribe();
    let drain = async {
        let _ = active.wait_for(|n| *n == 0).await;
        // An in-flight manual install/removal must finish before runtime teardown.
        drop(devices_lock().lock().await);
    };
    if tokio::time::timeout(std::time::Duration::from_secs(5), drain)
        .await
        .is_err()
    {
        warn!("audio routing still in use; retaining recovery state");
    }
}

impl DefaultKind {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Sink => HEADSET_SPEAKER_NODE,
            Self::Source => HEADSET_MIC_NODE,
        }
    }

    fn spec(self) -> (&'static str, Vec<String>) {
        match self {
            Self::Sink => (
                "module-null-sink",
                vec![
                    format!("sink_name={HEADSET_SPEAKER_NODE}"),
                    "rate=48000".into(),
                    "channels=2".into(),
                    "sink_properties='device.description=\"PICO Headset\"'".into(),
                ],
            ),
            Self::Source => (
                "module-pipe-source",
                vec![
                    format!("source_name={HEADSET_MIC_NODE}"),
                    format!("file={}", mic_fifo_path().display()),
                    "format=s16le".into(),
                    "rate=48000".into(),
                    "channels=2".into(),
                    "source_properties='device.description=\"PICO Headset Microphone\"'".into(),
                ],
            ),
        }
    }
}

pub(super) fn number(v: &serde_json::Value) -> Option<u32> {
    v.as_u64()
        .and_then(|n| n.try_into().ok())
        .or_else(|| v.as_str()?.parse().ok())
}

fn fifo_identity() -> Result<Option<(u64, u64)>> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    match mic_fifo_path().symlink_metadata() {
        Ok(m) => {
            ensure!(
                m.file_type().is_fifo() && m.uid() == unsafe { libc::geteuid() } && m.nlink() == 1,
                "{}",
                crate::i18n::tr("Unsafe microphone FIFO", "麦克风管道类型或归属不正确")
            );
            Ok(Some((m.dev(), m.ino())))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub(super) struct Inventory(serde_json::Value);
impl Inventory {
    pub async fn read() -> Result<Self> {
        // pactl's JSON module objects omit the numeric module index. Use
        // short text for that list only, and structured JSON for node owners.
        let (sinks, sources, modules) = tokio::join!(
            pactl(&["-f", "json", "list", "sinks"]),
            pactl(&["-f", "json", "list", "sources"]),
            pactl(&["list", "short", "modules"]),
        );
        let sinks: serde_json::Value = serde_json::from_str(&sinks.context("pactl list sinks")?)?;
        let sources: serde_json::Value =
            serde_json::from_str(&sources.context("pactl list sources")?)?;
        let modules: Vec<_> = modules
            .context("pactl list modules")?
            .lines()
            .filter_map(|line| {
                let mut fields = line.split('\t');
                let index = fields.next()?.parse::<u32>().ok()?;
                let name = fields.next()?;
                let argument = fields.next()?;
                Some(serde_json::json!({ "index":index, "name":name, "argument":argument }))
            })
            .collect();
        Ok(Self(
            serde_json::json!({ "sinks":sinks, "sources":sources, "modules":modules }),
        ))
    }
    // Never trust the name alone. Match the unique live node to the exact
    // original creation signature via its Pulse module, including the FIFO.
    pub fn owner(&self, kind: DefaultKind) -> Result<Option<u32>> {
        let (module, args) = kind.spec();
        let signature = args.join(" ");
        // Devices created by older builds used an unquoted properties block.
        let legacy = signature.replace("_properties='device.description=", "_properties=device.description=");
        let legacy = legacy.strip_suffix('\'').unwrap_or(&legacy);
        let nodes = if kind == DefaultKind::Sink {
            "sinks"
        } else {
            "sources"
        };
        let mut candidates = self.0[nodes]
            .as_array()
            .context("pactl nodes")?
            .iter()
            .filter(|n| n["name"] == kind.name());
        let mut modules = self.0["modules"]
            .as_array()
            .context("pactl modules")?
            .iter()
            .filter(|m| m["name"] == module && (m["argument"] == signature || m["argument"] == legacy));
        let node = candidates.next();
        let matching = modules.next();
        if node.is_none() && matching.is_none() {
            return Ok(None);
        }
        let owner = node.and_then(|n| {
            number(&n["properties"]["pulse.module.id"]).or_else(|| number(&n["owner_module"]))
        });
        let id = matching
            .and_then(|m| number(&m["index"]))
            .filter(|&n| n != u32::MAX);
        ensure!(
            id.is_some() && owner == id && candidates.next().is_none() && modules.next().is_none(),
            "{}: {}",
            kind.name(),
            crate::i18n::tr(
                "Conflicting or unverified device",
                "设备同名冲突或归属未确认"
            )
        );
        if kind == DefaultKind::Source {
            ensure!(fifo_identity()?.is_some(), "PICO microphone FIFO missing");
        }
        Ok(id)
    }
    fn status(&self) -> Result<DeviceStatus> {
        Ok(DeviceStatus {
            speaker: self.owner(DefaultKind::Sink)?.is_some(),
            mic: self.owner(DefaultKind::Source)?.is_some(),
            automatic: automatic(),
            busy: *users().borrow() != 0,
        })
    }
}

pub(super) async fn ensure_device(kind: DefaultKind, create: bool) -> Result<bool> {
    if Inventory::read().await?.owner(kind)?.is_some() {
        return Ok(true);
    }
    if !create {
        return Ok(false);
    }
    if kind == DefaultKind::Source {
        fifo_identity()?;
    }
    let (module, args) = kind.spec();
    let mut command = vec!["load-module", module];
    command.extend(args.iter().map(String::as_str));
    let id: u32 = pactl(&command)
        .await
        .context("pactl load-module")?
        .trim()
        .parse()?;
    for _ in 0..10 {
        if matches!(Inventory::read().await?.owner(kind), Ok(Some(found)) if found == id) {
            return Ok(true);
        }
        tokio::time::sleep(std::time::Duration::from_millis(75)).await;
    }
    anyhow::bail!(
        "{}: {}",
        kind.name(),
        crate::i18n::tr("Installation not verified", "未确认安装成功")
    )
}

pub(super) fn open_fifo() -> Result<std::fs::File> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let expected = fifo_identity()?.context("missing microphone FIFO")?;
    let file = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(mic_fifo_path())?;
    let meta = file.metadata()?;
    ensure!(
        expected == (meta.dev(), meta.ino()),
        "microphone FIFO changed"
    );
    Ok(file)
}

pub async fn manage_devices(action: DeviceAction) -> Result<DeviceStatus> {
    let _lock = devices_lock().lock().await;
    if matches!(action, DeviceAction::Install | DeviceAction::Uninstall) {
        ensure!(
            *users().borrow() == 0,
            "{}",
            crate::i18n::tr("Stop streaming first", "请先停止串流")
        );
    }
    match action {
        DeviceAction::Inspect => (),
        DeviceAction::Auto(on) => set_automatic(on)?,
        DeviceAction::Install => {
            Inventory::read().await?.status()?; // reject conflicts before creating either device
            ensure_device(DefaultKind::Sink, true).await?;
            ensure_device(DefaultKind::Source, true).await?;
        }
        DeviceAction::Uninstall => {
            let before = Inventory::read().await?;
            before.status()?;
            recover_audio_routing().await;
            ensure!(
                load_routing_state().is_empty(),
                "{}",
                crate::i18n::tr("Audio restore pending", "音频路由恢复尚未完成")
            );
            set_automatic(false)?;
            for kind in [DefaultKind::Sink, DefaultKind::Source] {
                if let Some(id) = before.owner(kind)? {
                    ensure!(
                        Inventory::read().await?.owner(kind)? == Some(id),
                        "PICO module changed"
                    );
                    pactl(&["unload-module", &id.to_string()])
                        .await
                        .context("pactl unload-module")?;
                }
            }
            let _ = std::fs::remove_file(audio_nodes_path());
            for _ in 0..10 {
                if let Ok(state) = Inventory::read().await?.status()
                    && !state.speaker
                    && !state.mic
                {
                    return Ok(state);
                }
                tokio::time::sleep(std::time::Duration::from_millis(75)).await;
            }
            anyhow::bail!(
                "{}",
                crate::i18n::tr("Uninstall not verified", "未确认卸载成功")
            );
        }
    }
    Inventory::read().await?.status()
}

// Use a separate test process so neither HOME nor PATH can affect parallel tests.
// The fake tools use only shell builtins: no route to the host audio daemon.
#[test]
fn virtual_audio_lifecycle() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    if std::env::var_os("PICO_FAKE_AUDIO_CHILD").is_none() {
        let root = std::env::temp_dir().join(format!("pico-fake-audio-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        for (name, script) in [
            (
                "pactl",
                r#"#!/bin/sh
cd "$HOME" || exit 1
case "$1 $2 $3 $4" in
    "-f json list sinks")
        if read -r line < speaker; then
            printf '[{"name":"pico_headset_speaker","owner_module":%s}]' "$(read -r id < sink-id && echo "$id" || echo 2)"
        else printf '[]'; fi ;;
    "-f json list sources")
        if read -r line < mic; then
            printf '[{"name":"pico_headset_mic","properties":{"pulse.module.id":"%s"}}]' "$(read -r id < source-id && echo "$id" || echo 3)"
        else printf '[]'; fi ;;
    "list short sinks ")
        printf '1\tsystem\n8\toriginal\n'
        if read -r line < speaker; then printf '2\tpico_headset_speaker\n'; fi ;;
    "list short modules ")
        while read -r line; do printf '2\tmodule-null-sink\t%s\n' "$line"; done < speaker
        while read -r line; do printf '3\tmodule-pipe-source\t%s\n' "$line"; done < mic
        printf '4\tmodule-null-sink\tsink_name=another\n' ;;
    "load-module module-null-sink "*) shift 2; printf '%s\n' "$*" > speaker; echo 2 ;;
    "load-module module-pipe-source "*) shift 2; printf '%s\n' "$*" > mic; echo 3 ;;
    "unload-module 2  " ) : > speaker ;;
    "unload-module 3  " ) : > mic ;;
    *) exit 1 ;;
esac
"#,
            ),
            (
                "pw-metadata",
                r#"#!/bin/sh
if [ -f "$HOME/no-object" ]; then exit 0; fi
echo 'Found "default" metadata 12'
if [ "$#" = 4 ]; then
    if [ -f "$HOME/offline" ]; then exit 1; fi
    if [ ! -f "$HOME/default" ]; then exit 0; fi
    read -r value < "$HOME/default"
    printf "key:'%s' value:'%s' type:JSON\n" "$4" "$value"
else
    if [ -f "$HOME/fail" ]; then exit 1; fi
    if [ -f "$HOME/noop" ]; then exit 0; fi
    printf '%s\n' "$5" > "$HOME/default"
fi
"#,
            ),
        ] {
            let file = root.join(name);
            fs::write(&file, script).unwrap();
            fs::set_permissions(file, fs::Permissions::from_mode(0o700)).unwrap();
        }
        for f in ["speaker", "mic", "sink-id", "source-id"] {
            fs::write(root.join(f), "").unwrap();
        }
        let dir = root.join(".local/share/pico-connect-linux");
        fs::create_dir_all(&dir).unwrap();
        assert!(
            std::process::Command::new("mkfifo")
                .arg(dir.join("headset-mic.fifo"))
                .status()
                .unwrap()
                .success()
        );
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("virtual_audio_lifecycle")
            .arg("--nocapture")
            .env("PICO_FAKE_AUDIO_CHILD", "1")
            .env("HOME", &root)
            .env("PATH", &root)
            .output()
            .unwrap();
        fs::remove_dir_all(root).unwrap();
        assert!(
            result.status.success() && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
            "{result:?}"
        );
        return;
    }
    assert_eq!(std::env::var_os("HOME"), std::env::var_os("PATH"));
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            use DeviceAction::*;
            let status = manage_devices(Inspect).await.unwrap();
            assert!(status.automatic && !status.mic && !status.speaker);
            let installed = manage_devices(Install).await.unwrap();
            assert!(installed.mic && installed.speaker);
            let dir = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
            let sink = DefaultKind::Sink;
            let lease = Lease::acquire(&devices_lock().lock().await);
            assert!(manage_devices(Install).await.is_err());
            assert!(manage_devices(Uninstall).await.is_err());
            assert!(set_configured_default(sink, Some("disconnected")).await);
            for _ in 0..2 {
                acquire_default(sink, HEADSET_SPEAKER_NODE).await;
            }
            release_default(sink, HEADSET_SPEAKER_NODE).await;
            assert_eq!(
                get_default_entry(sink.key()).await.unwrap().as_deref(),
                Some(HEADSET_SPEAKER_NODE)
            );
            release_default(sink, HEADSET_SPEAKER_NODE).await;
            assert_eq!(
                get_default_entry(sink.key()).await.unwrap().as_deref(),
                Some("system")
            );
            acquire_default(sink, HEADSET_SPEAKER_NODE).await;
            assert!(set_configured_default(sink, Some("chosen")).await);
            release_default(sink, HEADSET_SPEAKER_NODE).await;
            assert_eq!(
                get_default_entry(sink.key()).await.unwrap().as_deref(),
                Some("chosen")
            );
            // Failed restoration and a server restart must not replace the
            // original sink with PICO or a fallback (system is listed first).
            assert!(set_configured_default(sink, Some("original")).await);
            acquire_default(sink, HEADSET_SPEAKER_NODE).await;
            fs::write(dir.join("fail"), "").unwrap();
            release_default(sink, HEADSET_SPEAKER_NODE).await;
            assert_eq!(load_routing_state()["sink"], "original");
            routes().lock().await.sink = Default::default();
            recover_audio_routing().await;
            fs::remove_file(dir.join("fail")).unwrap();
            acquire_default(sink, HEADSET_SPEAKER_NODE).await;
            assert_eq!(load_routing_state()["sink"], "original");
            release_default(sink, HEADSET_SPEAKER_NODE).await;
            assert_eq!(
                get_default_entry(sink.key()).await.unwrap().as_deref(),
                Some("original")
            );

            fs::write(audio_nodes_path(), "test").unwrap();
            let peer = Lease::acquire(&devices_lock().lock().await);
            {
                let barrier = std::sync::Barrier::new(2);
                std::thread::scope(|workers| {
                    workers.spawn(|| {
                        barrier.wait();
                        drop(peer);
                    });
                    barrier.wait();
                    drop(lease);
                });
            }
            assert!(!audio_nodes_path().exists());

            // A matching name, local FIFO and even a matching stale module
            // cannot establish ownership when the live owner is different.
            for (file, kind) in [("sink-id", sink), ("source-id", DefaultKind::Source)] {
                fs::write(dir.join(file), "91\n").unwrap();
                for action in [Inspect, Install, Uninstall] {
                    assert!(manage_devices(action).await.is_err());
                }
                assert!(ensure_device(kind, true).await.is_err());
                acquire_default(kind, kind.name()).await;
                release_default(kind, kind.name()).await;
                assert_eq!(
                    get_default_entry(sink.key()).await.unwrap().as_deref(),
                    Some("original")
                );
                assert!(automatic());
                fs::write(dir.join(file), "").unwrap();
                assert_eq!(manage_devices(Inspect).await.unwrap(), installed);
            }

            let fifo = mic_fifo_path();
            let saved = fifo.with_extension("saved");
            fs::rename(&fifo, &saved).unwrap();
            std::os::unix::fs::symlink(&saved, &fifo).unwrap();
            assert!(manage_devices(Inspect).await.is_err());
            assert!(ensure_device(DefaultKind::Source, true).await.is_err());
            fs::remove_file(&fifo).unwrap();
            fs::rename(saved, fifo).unwrap();
            // Successful command with no server-side mutation: the sink is
            // still PICO, so retain the journal and refuse removal.
            acquire_default(sink, HEADSET_SPEAKER_NODE).await;
            fs::write(dir.join("noop"), "").unwrap();
            release_default(sink, HEADSET_SPEAKER_NODE).await;
            assert!(manage_devices(Uninstall).await.is_err());
            assert_eq!(load_routing_state()["sink"], "original");
            assert!(manage_devices(Inspect).await.unwrap().speaker);
            fs::remove_file(dir.join("noop")).unwrap();
            recover_audio_routing().await;
            assert_eq!(get_default_entry(sink.key()).await.unwrap().as_deref(), Some("original"));
            assert!(load_routing_state().is_empty());

            // No metadata server, a failed command and an explicitly unset
            // configured key must not all be interpreted as "Auto".
            acquire_default(sink, HEADSET_SPEAKER_NODE).await;
            fs::write(dir.join("offline"), "").unwrap();
            release_default(sink, HEADSET_SPEAKER_NODE).await;
            assert!(manage_devices(Uninstall).await.is_err());
            fs::remove_file(dir.join("offline")).unwrap();
            fs::write(dir.join("no-object"), "").unwrap();
            assert!(manage_devices(Uninstall).await.is_err());
            assert_eq!(load_routing_state()["sink"], "original");
            fs::remove_file(dir.join("no-object")).unwrap();
            fs::remove_file(dir.join("default")).unwrap();
            let removed = manage_devices(Uninstall).await.unwrap();
            assert!(!dir.join("default").exists());
            assert!(load_routing_state().is_empty());
            assert!(!removed.speaker && !removed.mic && !removed.automatic);
            assert!(!ensure_device(DefaultKind::Sink, automatic()).await.unwrap());
            assert!(manage_devices(Auto(true)).await.unwrap().automatic);
            assert!(ensure_device(DefaultKind::Sink, automatic()).await.unwrap());
        });
}
