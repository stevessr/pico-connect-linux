//! Coordinated PC-side and headset-side refresh-rate management.
//!
//! Aligns the PC streaming cadence (VR and desktop capture/encode FPS) with the headset's hardware
//! panel refresh rate via ADB + `pico_window_suite` (`fpspatch.sh` + `pxrfps`) when available:
//! - Desktop capture follows each output independently; the panel still uses 60/72/90 Hz.
//! - 60 Hz desktop monitors (e.g. `DP-1`) switch the headset to 60 Hz when streamed alone, while
//!   multi-display sessions pick the highest active desktop refresh bucket (`90 Hz` when any monitor
//!   runs above `80 Hz`).
//! - Stops and disconnects cleanly restore the headset's prior `/data/adb/pico_fps/config`.

use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::process::Command;
use tokio::sync::{oneshot, watch};
use tracing::{debug, info, warn};

pub const DEFAULT_DESKTOP_FPS: u32 = 0;
/// Common bound for advertised modes, native capture, and the PipeWire fallback.
pub const MAX_DESKTOP_FPS: u32 = 240;
pub const DEFAULT_VR_FPS: u32 = 90;

const PWS_BIN: &str = "/data/adb/modules/pico_window_suite/system/bin";
const FPS_CONF: &str = "/data/adb/pico_fps/config";
const FPS_ORIG: &str = "/data/adb/pico_fps/.pico_connect_orig";
const FPS_LOCK: &str = "/data/adb/pico_fps/.lock";

const ADB_DETECT_TIMEOUT: Duration = Duration::from_secs(2);
const ADB_CMD_TIMEOUT: Duration = Duration::from_secs(3);

/// Map a streaming FPS target to the discrete PICO headset panel refresh rate (60 / 72 / 90 Hz).
pub fn headset_hz_for_fps(fps: u32) -> u32 {
    if fps <= 65 {
        60
    } else if fps <= 80 {
        72
    } else {
        90
    }
}

/// Physical output refresh, not the headset's request, sets the cadence; a non-zero host ceiling
/// allows capping high-refresh outputs (e.g. 165 Hz -> 90 fps) to match the headset's 90 Hz panel.
pub fn desktop_target_fps(refresh_mhz: i32, request: i32, limit: u32) -> u32 {
    let rate = if refresh_mhz > 0 {
        (refresh_mhz as u32 + 500) / 1000
    } else if request > 1000 {
        (request as u32 + 500) / 1000
    } else if request > 0 {
        request as u32
    } else {
        60
    };
    let cap = if limit == 0 {
        MAX_DESKTOP_FPS
    } else {
        limit.clamp(15, MAX_DESKTOP_FPS)
    };
    rate.clamp(15, cap)
}

fn multi_display_fps_cap() -> Option<u32> {
    static CAP: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| {
        std::env::var("PICO_DESKTOP_MULTI_FPS_CAP")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .filter(|&c| c > 0)
            .map(|c| c.clamp(15, MAX_DESKTOP_FPS))
    })
}

fn apply_multi_display_fps_cap(
    configured_limit: u32,
    active_display_count: usize,
    cap: Option<u32>,
) -> u32 {
    if active_display_count >= 2
        && let Some(cap) = cap.filter(|&c| c > 0)
    {
        if configured_limit == 0 {
            cap
        } else {
            configured_limit.min(cap)
        }
    } else {
        configured_limit
    }
}

/// Preserve the configured desktop FPS limit across single- and multi-display sessions by default,
/// with an optional `PICO_DESKTOP_MULTI_FPS_CAP` ceiling for bandwidth-constrained headsets.
pub fn effective_desktop_fps_limit(configured_limit: u32, active_display_count: usize) -> u32 {
    apply_multi_display_fps_cap(configured_limit, active_display_count, multi_display_fps_cap())
}

/// Desired headset refresh rate for the current streaming scene, or `None` when idle.
///
/// VR takes priority over desktop overlays; desktop sessions select the bucket corresponding to
/// the highest active display refresh rate (e.g. `90` Hz when any monitor exceeds `80` fps).
pub fn target_headset_hz(
    vr_active: bool,
    vr_fps: u32,
    active_desktop_fps: &[u32],
) -> Option<u32> {
    if vr_active {
        Some(headset_hz_for_fps(vr_fps))
    } else if let Some(&max_fps) = active_desktop_fps.iter().max() {
        Some(headset_hz_for_fps(max_fps))
    } else {
        None
    }
}

fn patch_mode_for_hz(hz: u32) -> &'static str {
    if hz >= 90 {
        "force90"
    } else if hz == 72 {
        "restore"
    } else {
        "allow60"
    }
}

/// Build the root shell script executed on the headset to apply a target refresh rate and update
/// `pico_window_suite`'s `fpsd` config (including `SHELL_FPS`) so the rate holds while `vrshell` is
/// foregrounded.
pub(crate) fn build_apply_script(hz: u32) -> String {
    let hz = headset_hz_for_fps(hz);
    let patch = patch_mode_for_hz(hz);
    // `fpspatch.sh allow60` only patches the whitelist check and does NOT unpatch the
    // `force90` `mov w20, #90` hook at `0x3a198`, so run `restore` first when switching down.
    let patch_cmds = if patch == "allow60" {
        "sh \"$BIN/fpspatch.sh\" restore >/dev/null 2>&1\nsh \"$BIN/fpspatch.sh\" allow60 >/dev/null 2>&1"
            .to_string()
    } else {
        format!("sh \"$BIN/fpspatch.sh\" {patch} >/dev/null 2>&1")
    };
    format!(
        r#"BIN={PWS_BIN}
CONF={FPS_CONF}
ORIG={FPS_ORIG}
LOCK={FPS_LOCK}
n=0
while ! mkdir "$LOCK" 2>/dev/null; do
  n=$((n + 1))
  if [ "$n" -ge 50 ]; then rmdir "$LOCK" 2>/dev/null; break; fi
  sleep 0.1
done
mkdir -p /data/adb/pico_fps
touch "$CONF"
if [ ! -f "$ORIG" ]; then
  cp -f "$CONF" "$ORIG" 2>/dev/null
fi
set_key() {{
  if grep -q "^$1=" "$CONF" 2>/dev/null; then
    sed -i "s|^$1=.*|$1=$2|" "$CONF"
  else
    echo "$1=$2" >> "$CONF"
  fi
}}
set_key MODE fixed
set_key FPS {hz}
set_key SHELL_FPS {hz}
{patch_cmds}
"$BIN/pxrfps" {hz} >/dev/null 2>&1
"$BIN/pxrfps" 0 read 2>/dev/null
if [ -x "$BIN/fpsd-stop" ] && [ -x "$BIN/fpsd-start" ] && [ -f /data/adb/pico_fps/fpsd.pid ]; then
  sh "$BIN/fpsd-stop" >/dev/null 2>&1
  sh "$BIN/fpsd-start" >/dev/null 2>&1
fi
rmdir "$LOCK" 2>/dev/null
true"#
    )
}

/// Build the root shell script executed on the headset to restore `/data/adb/pico_fps/config` and
/// re-apply the user's pre-session refresh rate / patch state.
pub(crate) fn build_restore_script() -> String {
    format!(
        r#"BIN={PWS_BIN}
CONF={FPS_CONF}
ORIG={FPS_ORIG}
LOCK={FPS_LOCK}
n=0
while ! mkdir "$LOCK" 2>/dev/null; do
  n=$((n + 1))
  if [ "$n" -ge 50 ]; then rmdir "$LOCK" 2>/dev/null; break; fi
  sleep 0.1
done
if [ -f "$ORIG" ]; then
  mv -f "$ORIG" "$CONF" 2>/dev/null
fi
MODE=$(grep '^MODE=' "$CONF" 2>/dev/null | cut -d= -f2)
FPS=$(grep '^FPS=' "$CONF" 2>/dev/null | cut -d= -f2)
SHELL_FPS=$(grep '^SHELL_FPS=' "$CONF" 2>/dev/null | cut -d= -f2)
[ -z "$FPS" ] && FPS=72
[ -z "$SHELL_FPS" ] && SHELL_FPS=72
fg_pkg=$(settings get global pvr.app.data.top_app_on_default_display 2>/dev/null | cut -d/ -f1)
if [ "$MODE" = "default" ]; then
  sh "$BIN/fpspatch.sh" restore >/dev/null 2>&1
else
  target=72
  [ "$MODE" = "fixed" ] && target="$FPS"
  for sp in com.picoxr.xrshell com.pvr.vrshell com.pvr.home com.pico.mrservice com.pvr.seethrough.setting; do
    if [ "$fg_pkg" = "$sp" ]; then
      target="$SHELL_FPS"
      break
    fi
  done
  if [ "$target" = "90" ]; then
    sh "$BIN/fpspatch.sh" force90 >/dev/null 2>&1
  elif [ "$target" = "72" ]; then
    sh "$BIN/fpspatch.sh" restore >/dev/null 2>&1
  else
    sh "$BIN/fpspatch.sh" restore >/dev/null 2>&1
    sh "$BIN/fpspatch.sh" allow60 >/dev/null 2>&1
  fi
  "$BIN/pxrfps" "$target" >/dev/null 2>&1
fi
"$BIN/pxrfps" 0 read 2>/dev/null
if [ -x "$BIN/fpsd-stop" ] && [ -x "$BIN/fpsd-start" ] && [ -f /data/adb/pico_fps/fpsd.pid ]; then
  sh "$BIN/fpsd-stop" >/dev/null 2>&1
  sh "$BIN/fpsd-start" >/dev/null 2>&1
fi
rmdir "$LOCK" 2>/dev/null
true"#
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum AdbBackend {
    Unknown,
    Unavailable,
    Ready(Option<String>),
}

async fn run_adb(serial: Option<&str>, args: &[&str], timeout: Duration) -> Option<String> {
    let mut cmd = Command::new("adb");
    if let Some(s) = serial {
        cmd.arg("-s").arg(s);
    }
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(timeout, cmd.output())
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

async fn run_adb_su(serial: Option<&str>, script: &str) -> Option<String> {
    let escaped = script.replace('\'', "'\\''");
    let shell_cmd = format!("su -c '{escaped}'");
    run_adb(serial, &["shell", &shell_cmd], ADB_CMD_TIMEOUT).await
}

async fn detect_pico_adb_backend() -> AdbBackend {
    let explicit = std::env::var("PICO_ADB_SERIAL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let serial = if let Some(s) = explicit {
        Some(s)
    } else {
        let Some(list) = run_adb(None, &["devices"], ADB_DETECT_TIMEOUT).await else {
            return AdbBackend::Unavailable;
        };
        let serials: Vec<String> = list
            .lines()
            .filter_map(|line| {
                let mut parts = line.split_whitespace();
                let serial = parts.next()?;
                let state = parts.next()?;
                if state == "device" {
                    Some(serial.to_string())
                } else {
                    None
                }
            })
            .collect();
        if serials.is_empty() {
            return AdbBackend::Unavailable;
        }
        if serials.len() == 1 {
            Some(serials.into_iter().next().unwrap())
        } else {
            let mut matched = None;
            for s in serials {
                if let Some(props) = run_adb(
                    Some(&s),
                    &[
                        "shell",
                        "getprop ro.product.brand; getprop ro.product.model",
                    ],
                    ADB_DETECT_TIMEOUT,
                )
                .await
                    && props.to_ascii_lowercase().contains("pico")
                {
                    matched = Some(s);
                    break;
                }
            }
            if matched.is_none() {
                return AdbBackend::Unavailable;
            }
            matched
        }
    };

    let probe = format!(
        "test -x {PWS_BIN}/pxrfps && test -x {PWS_BIN}/fpspatch.sh && echo PWS || echo NONE"
    );
    let Some(out) = run_adb_su(serial.as_deref(), &probe).await else {
        return AdbBackend::Unavailable;
    };
    if out.lines().any(|l| l.trim() == "PWS") {
        AdbBackend::Ready(serial)
    } else {
        AdbBackend::Unavailable
    }
}

fn parse_pxrfps_val(output: &str) -> Option<String> {
    output.split_whitespace().find_map(|tok| {
        tok.strip_prefix("val=")
            .map(|v| v.trim_end_matches(',').to_string())
    })
}

async fn apply_or_restore(
    backend: &mut AdbBackend,
    target: Option<u32>,
    applied_any: &mut bool,
    last_applied: &mut Option<u32>,
    active: &AtomicBool,
) {
    if matches!(backend, AdbBackend::Unknown) {
        if target.is_none() {
            return;
        }
        *backend = detect_pico_adb_backend().await;
        match backend {
            AdbBackend::Ready(serial) => {
                active.store(true, Ordering::Release);
                info!(serial = ?serial, "{}", crate::i18n::tr("ADB headset refresh sync active (pico_window_suite)", "ADB 头显刷新率同步已激活 (pico_window_suite)"));
            }
            AdbBackend::Unavailable => {
                active.store(false, Ordering::Release);
                info!("{}", crate::i18n::tr("ADB headset refresh sync unavailable (no rooted PICO + pico_window_suite detected); continuing without panel switching", "ADB 头显刷新率同步不可用（未检测到已 root 的 PICO 与 pico_window_suite）；继续运行但不切换面板刷新率"));
                return;
            }
            AdbBackend::Unknown => return,
        }
    }

    let AdbBackend::Ready(serial) = backend else {
        active.store(false, Ordering::Release);
        return;
    };

    match target {
        Some(hz) => {
            let hz = headset_hz_for_fps(hz);
            if *last_applied == Some(hz) {
                return;
            }
            let script = build_apply_script(hz);
            match run_adb_su(serial.as_deref(), &script).await {
                Some(out) => {
                    *applied_any = true;
                    *last_applied = Some(hz);
                    active.store(true, Ordering::Release);
                    let readback = parse_pxrfps_val(&out);
                    info!(target_hz = hz, readback = ?readback, "{}", crate::i18n::tr("updated headset display refresh rate", "已更新头显屏幕刷新率"));
                }
                None => {
                    warn!(target_hz = hz, "{}", crate::i18n::tr("failed to apply headset refresh rate via ADB", "通过 ADB 应用头显刷新率失败"));
                }
            }
        }
        None => {
            active.store(false, Ordering::Release);
            if !*applied_any {
                return;
            }
            let script = build_restore_script();
            match run_adb_su(serial.as_deref(), &script).await {
                Some(out) => {
                    *applied_any = false;
                    *last_applied = None;
                    let readback = parse_pxrfps_val(&out);
                    info!(readback = ?readback, "{}", crate::i18n::tr("restored headset display refresh rate config", "已恢复头显屏幕刷新率配置"));
                }
                None => {
                    warn!("{}", crate::i18n::tr("failed to restore headset display refresh rate via ADB", "通过 ADB 恢复头显刷新率失败"));
                }
            }
        }
    }
}

/// Background coordinator that coalesces refresh-rate transitions and restores the headset on exit.
pub struct HeadsetRefreshController {
    enabled: bool,
    active: Arc<AtomicBool>,
    tx: watch::Sender<Option<u32>>,
    shutdown_tx: Option<oneshot::Sender<oneshot::Sender<()>>>,
    task: Option<tokio::task::JoinHandle<()>>,
    last_requested: Option<u32>,
}

impl HeadsetRefreshController {
    /// Create a controller. Safe to call outside a Tokio runtime (falls back to a no-op stub).
    pub fn new(enabled: bool) -> Self {
        let active = Arc::new(AtomicBool::new(false));
        let (tx, mut rx) = watch::channel::<Option<u32>>(None);
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<oneshot::Sender<()>>();

        let (shutdown_tx, task) = if enabled {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let active_bg = Arc::clone(&active);
                let join = handle.spawn(async move {
                    let mut backend = AdbBackend::Unknown;
                    let mut applied_any = false;
                    let mut last_applied = None;

                    loop {
                        tokio::select! {
                            biased;
                            res = &mut shutdown_rx => {
                                active_bg.store(false, Ordering::Release);
                                if applied_any {
                                    apply_or_restore(&mut backend, None, &mut applied_any, &mut last_applied, &active_bg).await;
                                }
                                if let Ok(ack) = res {
                                    let _ = ack.send(());
                                }
                                break;
                            }
                            changed = rx.changed() => {
                                if changed.is_err() {
                                    active_bg.store(false, Ordering::Release);
                                    if applied_any {
                                        apply_or_restore(&mut backend, None, &mut applied_any, &mut last_applied, &active_bg).await;
                                    }
                                    break;
                                }
                                let target = *rx.borrow_and_update();
                                apply_or_restore(&mut backend, target, &mut applied_any, &mut last_applied, &active_bg).await;
                            }
                        }
                    }
                    debug!("{}", crate::i18n::tr("HeadsetRefreshController worker exited", "头显刷新率控制线程已退出"));
                });
                (Some(shutdown_tx), Some(join))
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };

        Self {
            enabled,
            active,
            tx,
            shutdown_tx,
            task,
            last_requested: None,
        }
    }

    /// True only when ADB refresh sync is enabled and a rooted `pico_window_suite` backend was confirmed.
    pub fn is_active(&self) -> bool {
        self.enabled && self.active.load(Ordering::Acquire)
    }

    /// Queue a desired headset refresh rate (`None` restores the pre-session configuration).
    /// Returns `true` when the requested target changed.
    pub fn set_target(&mut self, target_hz: Option<u32>) -> bool {
        let normalized = target_hz.map(headset_hz_for_fps);
        if !self.enabled || self.last_requested == normalized {
            return false;
        }
        self.last_requested = normalized;
        let _ = self.tx.send(normalized);
        true
    }

    /// Restore the headset's original refresh-rate config (if modified) and stop the worker.
    pub async fn restore_and_shutdown(&mut self) {
        self.last_requested = None;
        self.active.store(false, Ordering::Release);
        if let Some(stx) = self.shutdown_tx.take() {
            let (ack_tx, ack_rx) = oneshot::channel();
            if stx.send(ack_tx).is_ok() {
                let _ = tokio::time::timeout(Duration::from_millis(3500), ack_rx).await;
            }
        }
        if let Some(task) = self.task.take() {
            let _ = tokio::time::timeout(Duration::from_millis(500), task).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headset_hz_buckets() {
        assert_eq!(headset_hz_for_fps(59), 60);
        assert_eq!(headset_hz_for_fps(60), 60);
        assert_eq!(headset_hz_for_fps(65), 60);
        assert_eq!(headset_hz_for_fps(72), 72);
        assert_eq!(headset_hz_for_fps(75), 72);
        assert_eq!(headset_hz_for_fps(85), 90);
        assert_eq!(headset_hz_for_fps(90), 90);
        assert_eq!(headset_hz_for_fps(120), 90);
        assert_eq!(headset_hz_for_fps(165), 90);
    }

    #[test]
    fn auto_preserves_independent_output_rates_and_panel_buckets() {
        let targets = [165_002, 120_006, 59_997, 239_990, 360_000]
            .map(|mhz| desktop_target_fps(mhz, 90, DEFAULT_DESKTOP_FPS));
        assert_eq!(targets, [165, 120, 60, 240, 240]);
        assert_eq!(target_headset_hz(false, 90, &targets), Some(90));
        assert_eq!(desktop_target_fps(240_000, 60, 180), 180);
    }

    #[test]
    fn desktop_target_fps_cases() {
        assert_eq!(desktop_target_fps(59_997, 30, 90), 60);
        assert_eq!(desktop_target_fps(60_002, 165, 90), 60);
        assert_eq!(desktop_target_fps(165_002, 30, 90), 90);
        assert_eq!(desktop_target_fps(165_002, 30, 0), 165);
        assert_eq!(desktop_target_fps(165_002, 30, 60), 60);
        assert_eq!(desktop_target_fps(0, 30_000, 0), 30);
        assert_eq!(desktop_target_fps(0, 0, 0), 60);
    }

    #[test]
    fn effective_desktop_fps_limit_preserves_full_rates_unless_capped() {
        assert_eq!(effective_desktop_fps_limit(90, 0), 90);
        assert_eq!(effective_desktop_fps_limit(90, 1), 90);
        assert_eq!(effective_desktop_fps_limit(90, 2), 90);
        assert_eq!(effective_desktop_fps_limit(90, 3), 90);
        assert_eq!(effective_desktop_fps_limit(0, 1), 0);
        assert_eq!(effective_desktop_fps_limit(0, 3), 0);
        assert_eq!(effective_desktop_fps_limit(60, 3), 60);
        assert_eq!(effective_desktop_fps_limit(165, 3), 165);
        assert_eq!(apply_multi_display_fps_cap(90, 2, Some(60)), 60);
        assert_eq!(apply_multi_display_fps_cap(0, 3, Some(60)), 60);
        assert_eq!(apply_multi_display_fps_cap(30, 3, Some(60)), 30);
    }

    #[test]
    fn scene_policy_vr_and_desktop() {
        assert_eq!(target_headset_hz(true, 90, &[60]), Some(90));
        assert_eq!(target_headset_hz(false, 90, &[60]), Some(60));
        assert_eq!(target_headset_hz(false, 90, &[60, 60]), Some(60));
        assert_eq!(target_headset_hz(false, 90, &[60, 72]), Some(72));
        assert_eq!(target_headset_hz(false, 90, &[60, 90]), Some(90));
        assert_eq!(target_headset_hz(false, 90, &[60, 120, 165]), Some(90));
        assert_eq!(target_headset_hz(false, 90, &[90, 90]), Some(90));
        assert_eq!(target_headset_hz(false, 90, &[90]), Some(90));
        assert_eq!(target_headset_hz(false, 90, &[72]), Some(72));
        assert_eq!(target_headset_hz(false, 90, &[]), None);
    }

    #[test]
    fn apply_and_restore_scripts_contain_expected_commands() {
        let s90 = build_apply_script(90);
        assert!(s90.contains("set_key MODE fixed"));
        assert!(s90.contains("set_key FPS 90"));
        assert!(s90.contains("set_key SHELL_FPS 90"));
        assert!(s90.contains("fpspatch.sh\" force90"));
        assert!(s90.contains("pxrfps\" 90"));

        let s60 = build_apply_script(60);
        assert!(s60.contains("set_key FPS 60"));
        assert!(s60.contains("set_key SHELL_FPS 60"));
        let r_pos = s60.find("fpspatch.sh\" restore").expect("restore before allow60");
        let a_pos = s60.find("fpspatch.sh\" allow60").expect("allow60 after restore");
        assert!(r_pos < a_pos);
        assert!(s60.contains("pxrfps\" 60"));
        assert!(s60.contains("fpsd-stop"));
        assert!(s60.contains("fpsd-start"));

        let sr = build_restore_script();
        assert!(sr.contains("mv -f \"$ORIG\" \"$CONF\""));
        assert!(sr.contains("pxrfps\" \"$target\""));
        assert!(sr.contains("fpsd-stop"));
        assert!(sr.contains("fpsd-start"));
    }

    #[tokio::test]
    #[ignore = "requires a rooted PICO headset connected via ADB with pico_window_suite"]
    async fn live_headset_switch_and_restore() {
        let backend = detect_pico_adb_backend().await;
        let AdbBackend::Ready(serial) = backend else {
            panic!("headset ADB backend unavailable: {backend:?}");
        };
        let orig_conf = run_adb_su(serial.as_deref(), &format!("cat {FPS_CONF}"))
            .await
            .expect("read original pico_fps/config");

        let mut ctl = HeadsetRefreshController::new(true);

        assert!(ctl.set_target(Some(90)));
        tokio::time::sleep(Duration::from_secs(3)).await;
        let out90 = run_adb_su(serial.as_deref(), &format!("{PWS_BIN}/pxrfps 0 read"))
            .await
            .expect("read pxrfps after 90Hz");
        let val90 = parse_pxrfps_val(&out90).unwrap_or_default();
        assert!(
            val90.starts_with("90"),
            "expected 90Hz to hold after 3s, got {out90:?}"
        );

        assert!(ctl.set_target(Some(60)));
        tokio::time::sleep(Duration::from_secs(3)).await;
        let out60 = run_adb_su(serial.as_deref(), &format!("{PWS_BIN}/pxrfps 0 read"))
            .await
            .expect("read pxrfps after 60Hz");
        let val60 = parse_pxrfps_val(&out60).unwrap_or_default();
        assert!(
            val60.starts_with("60"),
            "expected 60Hz to hold after 3s, got {out60:?}"
        );

        ctl.restore_and_shutdown().await;
        let restored_conf = run_adb_su(serial.as_deref(), &format!("cat {FPS_CONF}"))
            .await
            .expect("read restored pico_fps/config");
        assert_eq!(restored_conf.trim(), orig_conf.trim());

        let orig_exists = run_adb_su(
            serial.as_deref(),
            &format!("test -e {FPS_ORIG} && echo YES || echo NO"),
        )
        .await
        .unwrap_or_default();
        assert_eq!(orig_exists.trim(), "NO");
    }
}
