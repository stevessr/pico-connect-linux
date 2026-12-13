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

// Every active producer holds a subscription from before creation until its
// route has been restored. A suspended negotiated pair holds no subscription.
pub(super) fn users() -> &'static watch::Sender<()> {
    static USERS: std::sync::OnceLock<watch::Sender<()>> = std::sync::OnceLock::new();
    USERS.get_or_init(|| watch::channel(()).0)
}

pub(super) struct Lease(watch::Receiver<()>);

impl Lease {
    pub fn acquire() -> Self {
        Self(users().subscribe())
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        if self.0.has_changed().is_ok() && users().receiver_count() == 1 {
            let _ = std::fs::remove_file(audio_nodes_path());
        }
    }
}

pub async fn drain_audio() {
    if tokio::time::timeout(std::time::Duration::from_secs(4), users().closed())
        .await
        .is_err()
    {
        warn!("audio routing still in use; retaining recovery state");
    }
}

async fn inspect() -> Result<DeviceStatus> {
    let (sinks, sources) = tokio::join!(
        pactl(&["list", "short", "sinks"]),
        pactl(&["list", "short", "sources"])
    );
    let has = |list: Option<String>, name: &str| -> Result<bool> {
        Ok(list
            .context("pactl / PipeWire-Pulse")?
            .lines()
            .any(|l| l.split('\t').nth(1) == Some(name)))
    };
    Ok(DeviceStatus {
        speaker: has(sinks, HEADSET_SPEAKER_NODE)?,
        mic: has(sources, HEADSET_MIC_NODE)?,
        automatic: automatic(),
        busy: users().receiver_count() > 0,
    })
}

// Never unload by module name (that removes other programs' instances).
// Restrict removal to the exact device identity and our creation arguments.
fn owned_module<'a>(line: &'a str, fifo: &std::path::Path) -> Option<&'a str> {
    let mut cols = line.split('\t');
    let id = cols.next()?;
    id.parse::<u32>().ok()?;
    let module = cols.next()?;
    let args = cols.next()?;
    let named = |key: &str| args.split_whitespace().any(|arg| arg == key);
    match module {
        "module-null-sink"
            if named(&format!("sink_name={HEADSET_SPEAKER_NODE}"))
                && args.contains("device.description=\"PICO Headset\"") =>
        {
            Some(id)
        }
        "module-pipe-source"
            if named(&format!("source_name={HEADSET_MIC_NODE}"))
                && format!(" {args} ").contains(&format!(" file={} ", fifo.display())) =>
        {
            Some(id)
        }
        _ => None,
    }
}

pub async fn manage_devices(action: DeviceAction) -> Result<DeviceStatus> {
    let _lock = devices_lock().lock().await;
    match action {
        DeviceAction::Inspect => return inspect().await,
        DeviceAction::Auto(on) => set_automatic(on)?,
        DeviceAction::Install => {
            ensure!(ensure_headset_speaker(true).await, "PICO Headset / pactl");
            ensure!(
                ensure_headset_mic(true).await.is_some(),
                "PICO Microphone / pactl"
            );
        }
        DeviceAction::Uninstall => {
            ensure!(
                users().receiver_count() == 0,
                "{}",
                crate::i18n::tr("Stop streaming before uninstalling", "请先停止串流再卸载")
            );
            let modules = pactl(&["list", "short", "modules"])
                .await
                .context("pactl list modules")?;
            let fifo = mic_fifo_path();
            set_automatic(false)?;
            recover_audio_routing().await;
            for id in modules.lines().filter_map(|l| owned_module(l, &fifo)) {
                pactl(&["unload-module", id])
                    .await
                    .context("pactl unload-module")?;
            }
        }
    }
    let mut state = inspect().await?;
    if matches!(action, DeviceAction::Install | DeviceAction::Uninstall) {
        let installing = action == DeviceAction::Install;
        // PipeWire nodes appear asynchronously. Never report successful
        // installation/removal based only on the module command's exit code.
        for _ in 0..10 {
            if state.speaker == installing && state.mic == installing {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(75)).await;
            state = inspect().await?;
        }
        ensure!(
            state.speaker == installing && state.mic == installing,
            "{}",
            crate::i18n::tr(
                "Incomplete change; check PICO device ownership and PipeWire",
                "设备状态未完全改变，请检查 PICO 设备归属和 PipeWire"
            )
        );
        if !installing {
            let _ = std::fs::remove_file(audio_nodes_path());
        }
    }
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn removal_is_scoped_to_known_modules_and_fifo() {
        let fifo = std::path::Path::new("/a b/mic");
        assert_eq!(
            owned_module(
                "9\tmodule-pipe-source\tsource_name=pico_headset_mic file=/a b/mic format=s16le",
                fifo
            ),
            Some("9")
        );
        assert_eq!(
            owned_module(
                "10\tmodule-null-sink\tsink_name=pico_headset_speaker sink_properties=device.description=\"PICO Headset\"",
                fifo
            ),
            Some("10")
        );
        for s in [
            "11\tmodule-pipe-source\tsource_name=pico_headset_mic file=/another/mic",
            "12\tmodule-null-sink\tsink_name=pico_headset_speaker_extra sink_properties=device.description=\"PICO Headset\"",
            "13\tmodule-null-sink\tsink_name=pico_headset_speaker",
            "not-id\tmodule-pipe-source\tsource_name=pico_headset_mic file=/a b/mic",
        ] {
            assert_eq!(owned_module(s, fifo), None);
        }
    }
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
case "$1 $2 $3" in
    "list short sinks")
        printf '1\tsystem\n'
        if read -r line < speaker; then printf '2\tpico_headset_speaker\n'; fi ;;
    "list short sources")
        if read -r line < mic; then printf '3\tpico_headset_mic\n'; fi ;;
    "list short modules")
        while read -r line; do printf '2\tmodule-null-sink\t%s\n' "$line"; done < speaker
        while read -r line; do printf '3\tmodule-pipe-source\t%s\n' "$line"; done < mic
        printf '4\tmodule-null-sink\tsink_name=another\n' ;;
    "load-module module-null-sink "*) shift 2; printf '%s\n' "$*" > speaker ;;
    "load-module module-pipe-source "*) shift 2; printf '%s\n' "$*" > mic ;;
    "unload-module 2 " ) : > speaker ;;
    "unload-module 3 " ) : > mic ;;
    *) exit 1 ;;
esac
"#,
            ),
            (
                "pw-metadata",
                r#"#!/bin/sh
if [ "$#" = 4 ]; then
    read -r value < "$HOME/default"
    printf "key:'%s' value:'%s' type:JSON\n" "$4" "$value"
else
    printf '%s\n' "$5" > "$HOME/default"
fi
"#,
            ),
        ] {
            let file = root.join(name);
            fs::write(&file, script).unwrap();
            fs::set_permissions(file, fs::Permissions::from_mode(0o700)).unwrap();
        }
        for f in ["speaker", "mic"] {
            fs::write(root.join(f), "").unwrap();
        }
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
            let lease = Lease::acquire();
            assert!(manage_devices(Uninstall).await.is_err());
            let sink = DefaultKind::Sink;
            assert!(set_configured_default(sink, Some("disconnected")).await);
            for _ in 0..2 {
                acquire_default(sink, HEADSET_SPEAKER_NODE).await;
            }
            release_default(sink, HEADSET_SPEAKER_NODE).await;
            assert_eq!(
                get_configured_default(sink).await.as_deref(),
                Some(HEADSET_SPEAKER_NODE)
            );
            release_default(sink, HEADSET_SPEAKER_NODE).await;
            assert_eq!(
                get_configured_default(sink).await.as_deref(),
                Some("system")
            );
            acquire_default(sink, HEADSET_SPEAKER_NODE).await;
            assert!(set_configured_default(sink, Some("chosen")).await);
            release_default(sink, HEADSET_SPEAKER_NODE).await;
            assert_eq!(
                get_configured_default(sink).await.as_deref(),
                Some("chosen")
            );
            drop(lease);
            let removed = manage_devices(Uninstall).await.unwrap();
            assert!(!removed.speaker && !removed.mic && !removed.automatic);
            assert!(!ensure_headset_speaker(automatic()).await);
            assert!(manage_devices(Auto(true)).await.unwrap().automatic);
            assert!(ensure_headset_speaker(automatic()).await);
        });
}
