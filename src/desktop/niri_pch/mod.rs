//! Experimental `niri` PC-to-HMD reverse keyboard & mouse sharing (PCH).
//!
//! Strategy:
//! 1. **Plan A (Wayland native)**: uses `zwlr_layer_shell_v1` (1px outer-edge trigger strips
//!    that expand to a fullscreen transparent `Overlay` surface on entry) +
//!    `zwp_pointer_constraints_v1` (`lock_pointer`) + `zwp_relative_pointer_manager_v1` +
//!    `zwp_keyboard_shortcuts_inhibit_manager_v1` + `wp_viewporter` + `zwlr_virtual_pointer_v1`.
//! 2. **Plan B (`evdev` fallback)**: if Plan A cannot initialize or the compositor refuses
//!    `zwp_locked_pointer_v1` on the layer-shell surface, automatically falls back to
//!    `evdev_pch::run_evdev_pch_loop` (`EVIOCGRAB` toggled by `Ctrl+Alt+P`).

mod session;
mod wayland;
#[cfg(test)]
mod tests;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use tokio::sync::{broadcast, watch};
use tracing::warn;

use crate::desktop::evdev_pch::run_evdev_pch_loop;
use crate::desktop::pch_portal::{PchEdge, PchPortalHandle, set_portal_status};
use crate::proto::ps_rpc::pico_connect::InputDeviceEvent;
use crate::runtime::{RuntimeState, TrackingControlCmd, push_runtime_log};

use session::run_wayland_niri_pch;

struct AliveGuard(Arc<AtomicBool>);
impl Drop for AliveGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Spawn experimental `niri` PCH capture: tries Plan A (Wayland native) first, then falls
/// back to Plan B (`evdev` `EVIOCGRAB`) if Plan A is unavailable or pointer lock fails.
pub fn spawn_experimental_niri_pch(
    edge: PchEdge,
    cmd_tx: broadcast::Sender<TrackingControlCmd>,
    pch_input_tx: broadcast::Sender<InputDeviceEvent>,
    status: Arc<RwLock<RuntimeState>>,
) -> PchPortalHandle {
    let (stop_tx, stop_rx) = watch::channel(false);
    let (release_tx, mut release_rx) = tokio::sync::mpsc::channel::<()>(8);
    let alive = Arc::new(AtomicBool::new(true));
    let alive_thread = Arc::clone(&alive);

    let spawn_res = std::thread::Builder::new()
        .name("pico-niri-pch".into())
        .spawn(move || {
            let _guard = AliveGuard(alive_thread);
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                set_portal_status(&status, "Failed to initialize experimental niri PCH runtime");
                return;
            };
            let local = tokio::task::LocalSet::new();
            local.block_on(&rt, async move {
                set_portal_status(
                    &status,
                    "Starting experimental niri PCH (Plan A: Wayland native)...",
                );
                let plan_a_res = run_wayland_niri_pch(
                    edge,
                    cmd_tx.clone(),
                    pch_input_tx.clone(),
                    Arc::clone(&status),
                    stop_rx.clone(),
                    &mut release_rx,
                )
                .await;

                if *stop_rx.borrow() {
                    set_portal_status(&status, "Stopped");
                    return;
                }

                if let Err(e) = plan_a_res {
                    warn!(
                        err = %e,
                        "{}",
                        crate::i18n::tr(
                            "Experimental niri Wayland PCH (Plan A) unavailable/failed -> falling back to evdev (Plan B)",
                            "实验性 niri Wayland PCH（方案 A）不可用或失败 -> 正在退化为 evdev（方案 B）"
                        )
                    );
                    push_runtime_log(
                        &Some(Arc::clone(&status)),
                        crate::tr_fmt!(
                            "niri PCH Plan A failed ({e}); falling back to evdev (Plan B)",
                            "niri PCH 方案 A 失败（{e}）；正在退化为 evdev（方案 B）"
                        ),
                    );
                    if let Err(eb) = run_evdev_pch_loop(
                        cmd_tx,
                        pch_input_tx,
                        Arc::clone(&status),
                        stop_rx,
                        release_rx,
                    )
                    .await
                    {
                        warn!(
                            err = %eb,
                            "{}",
                            crate::i18n::tr(
                                "Evdev PCH fallback (Plan B) stopped",
                                "Evdev PCH 退化方案（方案 B）已停止"
                            )
                        );
                        set_portal_status(&status, format!("Inactive: {eb}"));
                    } else {
                        set_portal_status(&status, "Stopped");
                    }
                } else {
                    set_portal_status(&status, "Stopped");
                }
            });
        });

    if spawn_res.is_err() {
        alive.store(false, Ordering::Release);
    }

    PchPortalHandle::from_parts(stop_tx, release_tx, alive)
}
