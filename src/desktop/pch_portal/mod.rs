//! True Wayland / KDE Plasma 6 Seamless Edge-Crossing Mouse & Keyboard Sharing (PCH)
//! using `org.freedesktop.portal.InputCapture` (v2) + `reis` (pure-Rust `libei` / EIS).
//!
//! When enabled:
//! 1. Places an invisible 1-pixel Pointer Barrier along the chosen outer edge of the Linux desktop
//!    (Right / Left / Top / Bottom edge across all KDE monitors).
//! 2. When the user physically slides their mouse across that monitor edge, KDE KWin traps the
//!    desktop cursor, emits `Activated`, and streams real relative mouse deltas, clicks, scroll,
//!    and full Linux evdev keyboard keys over the EIS Unix socket.
//! 3. This module immediately activates PCH on the PICO headset (`PCHActiveEvent` + `PCHRequestEvent`)
//!    and forwards every mouse/keyboard event as `InputDeviceEvent` directly into the headset!
//! 4. Moving the HMD cursor back onto any PC desktop window OR pressing `Ctrl + Alt + Esc`
//!    releases the InputCapture portal and smoothly returns the cursor to the KDE desktop!

mod barriers;
mod capture;
#[cfg(test)]
mod tests;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use tokio::sync::{broadcast, watch};
use tracing::warn;

use crate::proto::ps_rpc::pico_connect::InputDeviceEvent;
use crate::runtime::{RuntimeState, TrackingControlCmd, push_runtime_log};

use capture::run_input_capture_loop;

/// Which outer edge of the Linux desktop transitions the mouse into the PICO headset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PchEdge {
    All,
    Right,
    Left,
    Top,
    Bottom,
}

impl PchEdge {
    pub fn label(self) -> &'static str {
        match self {
            PchEdge::All => crate::i18n::tr("All outer desktop edges -> HMD", "全部桌面外边缘 -> 头显"),
            PchEdge::Right => crate::i18n::tr("Right desktop edge -> HMD", "桌面右边缘 -> 头显"),
            PchEdge::Left => crate::i18n::tr("Left desktop edge -> HMD", "桌面左边缘 -> 头显"),
            PchEdge::Top => crate::i18n::tr("Top desktop edge -> HMD", "桌面上边缘 -> 头显"),
            PchEdge::Bottom => crate::i18n::tr("Bottom desktop edge -> HMD", "桌面下边缘 -> 头显"),
        }
    }

    pub fn label_en(self) -> &'static str {
        match self {
            PchEdge::All => "All outer desktop edges -> HMD",
            PchEdge::Right => "Right desktop edge -> HMD",
            PchEdge::Left => "Left desktop edge -> HMD",
            PchEdge::Top => "Top desktop edge -> HMD",
            PchEdge::Bottom => "Bottom desktop edge -> HMD",
        }
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            PchEdge::All => "桌面全部外边缘 → 进入头显",
            PchEdge::Right => "桌面最右边缘 → 进入头显",
            PchEdge::Left => "桌面最左边缘 → 进入头显",
            PchEdge::Top => "桌面最上边缘 → 进入头显",
            PchEdge::Bottom => "桌面最下边缘 → 进入头显",
        }
    }
}

/// Handle to stop or force-release an active Wayland InputCapture edge barrier session.
pub struct PchPortalHandle {
    stop_tx: watch::Sender<bool>,
    release_tx: tokio::sync::mpsc::Sender<()>,
    alive: Arc<AtomicBool>,
}

impl PchPortalHandle {
    pub(crate) fn from_parts(
        stop_tx: watch::Sender<bool>,
        release_tx: tokio::sync::mpsc::Sender<()>,
        alive: Arc<AtomicBool>,
    ) -> Self {
        Self {
            stop_tx,
            release_tx,
            alive,
        }
    }

    pub fn stop(&self) {
        let _ = self.stop_tx.send(true);
    }

    pub fn release_cursor(&self) {
        let _ = self.release_tx.try_send(());
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }
}

impl Drop for PchPortalHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

struct AliveGuard(Arc<AtomicBool>);
impl Drop for AliveGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Wait before the first InputCapture reconnect; doubles with every further attempt.
const RECONNECT_BASE_DELAY: Duration = Duration::from_millis(350);
/// Reconnects in a row before the barrier gives up.
const MAX_RECONNECTS: u32 = 6;
/// A session that stayed up this long resets the reconnect count.
const RECONNECT_STABLE_AFTER: Duration = Duration::from_secs(30);

/// Delay before reconnect `attempt` (counted from 0), or `None` once the attempts are used up.
fn reconnect_delay(attempt: u32) -> Option<Duration> {
    (attempt < MAX_RECONNECTS).then(|| RECONNECT_BASE_DELAY * 2u32.pow(attempt))
}

/// Start the native Wayland `org.freedesktop.portal.InputCapture` + `reis` EIS barrier loop.
pub fn spawn_wayland_pch_barrier(
    edge: PchEdge,
    cmd_tx: broadcast::Sender<TrackingControlCmd>,
    pch_input_tx: broadcast::Sender<InputDeviceEvent>,
    status: Arc<RwLock<RuntimeState>>,
) -> PchPortalHandle {
    let (stop_tx, stop_rx) = watch::channel(false);
    let (release_tx, release_rx) = tokio::sync::mpsc::channel::<()>(8);
    let alive = Arc::new(AtomicBool::new(true));
    let alive_thread = Arc::clone(&alive);

    // Run on a dedicated current-thread runtime + LocalSet because `reis::EiConvertEventStream` is `!Send`.
    let spawn_res = std::thread::Builder::new()
        .name("pico-pch-portal".into())
        .spawn(move || {
            let _guard = AliveGuard(alive_thread);
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                set_portal_status(
                    &status,
                    crate::i18n::tr(
                        "Failed to initialize InputCapture runtime",
                        "初始化 InputCapture 运行时失败",
                    ),
                );
                return;
            };
            let local = tokio::task::LocalSet::new();
            local.block_on(&rt, async move {
                set_portal_status(
                    &status,
                    crate::i18n::tr(
                        "Requesting Wayland InputCapture portal permission...",
                        "正在请求 Wayland InputCapture 门户权限…",
                    ),
                );
                let mut stop_rx = stop_rx;
                let mut release_rx = release_rx;
                // Reconnects since the last session that stayed up for a while.
                let mut attempt: u32 = 0;
                loop {
                    let started = Instant::now();
                    match run_input_capture_loop(
                        edge,
                        &cmd_tx,
                        &pch_input_tx,
                        &status,
                        &mut stop_rx,
                        &mut release_rx,
                    )
                    .await
                    {
                        Ok(true) => {
                            if started.elapsed() >= RECONNECT_STABLE_AFTER {
                                attempt = 0;
                            }
                        }
                        Ok(false) => break,
                        // The zones that made the old session fail may still be settling.
                        Err(e) if attempt > 0 => {
                            warn!(attempt, "re-opening Wayland InputCapture failed: {e:#}");
                        }
                        Err(e) => {
                            warn!("Wayland InputCapture PCH stopped: {e:#}");
                            set_portal_status(
                                &status,
                                crate::tr_fmt!("Inactive: {e}", "未激活: {e}"),
                            );
                            push_runtime_log(
                                &Some(Arc::clone(&status)),
                                crate::tr_fmt!(
                                    "PCH edge input capture ended: {e}",
                                    "PCH 边缘输入捕获已结束: {e}"
                                ),
                            );
                            return;
                        }
                    }
                    let Some(delay) = reconnect_delay(attempt) else {
                        warn!(
                            attempt,
                            "Wayland InputCapture kept failing to re-arm, giving up"
                        );
                        set_portal_status(
                            &status,
                            crate::i18n::tr(
                                "Inactive: InputCapture kept failing to re-arm",
                                "未激活: InputCapture 持续重新布防失败",
                            ),
                        );
                        push_runtime_log(
                            &Some(Arc::clone(&status)),
                            crate::i18n::tr(
                                "PCH edge input capture ended: re-arming kept failing",
                                "PCH 边缘输入捕获已结束: 持续重新布防失败",
                            ),
                        );
                        return;
                    };
                    attempt += 1;
                    set_portal_status(
                        &status,
                        crate::i18n::tr(
                            "Reconnecting Wayland InputCapture...",
                            "正在重新连接 Wayland InputCapture…",
                        ),
                    );
                    // Compositors may publish another zone set as the output is positioned.
                    tokio::select! {
                        _ = tokio::time::sleep(delay) => {},
                        _ = stop_rx.changed() => break,
                    }
                    if *stop_rx.borrow() {
                        break;
                    }
                }
                set_portal_status(&status, crate::i18n::tr("Stopped", "已停止"));
            });
        });

    if spawn_res.is_err() {
        alive.store(false, Ordering::Release);
    }

    PchPortalHandle {
        stop_tx,
        release_tx,
        alive,
    }
}

pub(crate) fn set_portal_status(status: &Arc<RwLock<RuntimeState>>, msg: impl Into<String>) {
    if let Ok(mut guard) = status.write() {
        let next = msg.into();
        if guard.pch_portal_status != next {
            guard.pch_portal_status = next;
            guard.mark_changed();
        }
    }
}
