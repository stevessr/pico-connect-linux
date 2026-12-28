use std::time::{Duration, Instant};

use tracing::debug;

use super::device::{Press, VirtualInputDevice};
use super::input_now;
use super::joystick::CONTROLLER_BUTTON_MASKS;
use super::uinput::{BTN_LEFT, EV_KEY};
use crate::proto::ps_rpc::ControllerButtonEvent;
use crate::proto::ps_rpc::pico_connect::MotionEvent;

/// Match the physical trigger edge to the corresponding XRShell VIEW DOWN.
pub(super) const CONTROLLER_EDGE_WINDOW: Duration = Duration::from_millis(250);
/// Bound an off-panel grab if the independent UP is lost or the
/// headset suspends controller reporting. Repeated seam packets cannot
/// renew this deadline without an actual contact on a mapped panel.
pub(super) const CONTROLLER_SEAM_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy)]
pub(super) struct TriggerReport {
    pub(super) timestamp_ms: i64,
    /// Arrival time of the physical rising edge, not the last sample.
    pub(super) pressed_at: Option<Instant>,
}

#[derive(Clone, Copy)]
pub(super) struct NativeRayOwner {
    pub(super) side: usize,
    /// The one physical trigger press associated with this view contact.
    pub(super) trigger_edge: Option<Instant>,
    /// Once UP/no-hit occurs, the independent trigger owns the remaining release.
    pub(super) bridged: bool,
    pub(super) deadline: Option<Instant>,
}

#[derive(Default)]
pub(super) struct NativeControllerSeam {
    pub(super) enabled: bool,
    pub(super) trace: bool,
    pub(super) trace_routes: [Option<bool>; 2],
    pub(super) trace_triggers: [Option<(bool, bool)>; 2],
    pub(super) reports: [Option<TriggerReport>; 2],
    pub(super) owner: Option<NativeRayOwner>,
    // A seam-ended controller can still send a trailing view UP.
    pub(super) retired_side: Option<usize>,
}

impl NativeControllerSeam {
    pub(super) fn source(ev: &MotionEvent) -> Option<usize> {
        // XRShell's EventDispatcher adds 100000 to the device tag. Only
        // controller rays have a matching independent ControllerButtonEvent.
        match ev.device_id {
            100001 => Some(0),
            100002 => Some(1),
            _ => None,
        }
    }

    pub(super) fn pressed_at(&self, side: usize) -> Option<Instant> {
        self.reports[side].and_then(|report| report.pressed_at)
    }

    pub(super) fn matching_edge(&self, side: usize, started: Instant) -> Option<Instant> {
        self.pressed_at(side).filter(|edge| {
            started.saturating_duration_since(*edge) <= CONTROLLER_EDGE_WINDOW
                && edge.saturating_duration_since(started) <= CONTROLLER_EDGE_WINDOW
        })
    }

    pub(super) fn owner_held(&self, owner: NativeRayOwner) -> bool {
        owner.trigger_edge.is_some() && self.pressed_at(owner.side) == owner.trigger_edge
    }

    pub(super) fn retire_owner(&mut self) {
        if let Some(owner) = self.owner.take().filter(|owner| owner.bridged) {
            self.retired_side = Some(owner.side);
        }
    }

    pub(super) fn parked(&self) -> bool {
        self.owner.is_some_and(|owner| owner.deadline.is_some())
    }
}

impl VirtualInputDevice {
    pub(crate) fn trace_seam_controller_ingress(&mut self, stream: bool, accepted: bool) {
        if !self.native_seam.trace {
            return;
        }
        let route = usize::from(stream);
        if self.native_seam.trace_routes[route] == Some(accepted) {
            return;
        }
        self.native_seam.trace_routes[route] = Some(accepted);
        tracing::info!(target: "pico_connect_linux::input_seam", kind = "controller_ingress",
            transport = if stream { "tracking" } else { "switch" }, accepted);
    }

    pub(super) fn record_seam_trigger(&mut self, side: usize, ev: &ControllerButtonEvent) {
        let held = ev.active && ev.state & CONTROLLER_BUTTON_MASKS[3] != 0;
        if self.native_seam.trace && self.native_seam.trace_triggers[side] != Some((ev.active, held)) {
            self.native_seam.trace_triggers[side] = Some((ev.active, held));
            tracing::info!(target: "pico_connect_linux::input_seam", kind = "trigger_state",
                hand = if side == 0 { "left" } else { "right" }, active = ev.active, held);
        }
        if !self.native_seam.enabled {
            return;
        }
        let now = input_now();
        self.expire_seam_drag(now);
        if ev.timestamp_ms > 0
            && self.native_seam.reports[side].is_some_and(|report| report.timestamp_ms >= ev.timestamp_ms)
        {
            return; // stale or duplicate sample, including from another transport
        }
        let pressed_at = held.then(|| self.native_seam.pressed_at(side).unwrap_or(now));
        self.native_seam.reports[side] = Some(TriggerReport { timestamp_ms: ev.timestamp_ms, pressed_at });
        if let Some(mut owner) = self.native_seam.owner.filter(|owner| owner.side == side) {
            if owner.trigger_edge.is_none()
                && let Some((_, started, ..)) = &self.press
            {
                owner.trigger_edge = self.native_seam.matching_edge(side, *started);
                self.native_seam.owner = Some(owner);
            }
            if owner.bridged && !self.native_seam.owner_held(owner) {
                self.finish_seam_drag("trigger released or inactive");
            }
        }
    }

    pub(super) fn finish_seam_drag(&mut self, reason: &'static str) {
        self.trace_seam_boundary(reason);
        self.native_seam.retire_owner();
        if self.press.take().is_some_and(|(state, ..)| state == Press::LeftDown) {
            self.emit(EV_KEY, BTN_LEFT, 0);
            self.sync();
            debug!(reason, "niri controller seam drag finished");
        }
    }

    pub(super) fn expire_seam_drag(&mut self, now: Instant) {
        if self.native_seam.owner.is_some_and(|owner| owner.deadline.is_some_and(|stop| now >= stop)) {
            self.finish_seam_drag("gap deadline elapsed");
        }
    }

    /// XRShell synthesizes a per-window UP/DOWN while the trigger is physically
    /// held. Its independent desktop controller sender sends state changes,
    /// not idle heartbeats: it compares the controls (not the timestamp) and
    /// also emits when a stick is deflected. Qualify the rising edge once,
    /// then bound each off-panel gap, rather than expiring an unchanged hold.
    pub(super) fn route_controller_seam(&mut self, ev: &MotionEvent, x: f32) -> bool {
        if !self.native_seam.enabled {
            return false;
        }
        let now = input_now();
        self.expire_seam_drag(now);
        let source = NativeControllerSeam::source(ev);
        if source.is_some() && source == self.native_seam.retired_side {
            match ev.action_event {
                0 => self.native_seam.retired_side = None,
                1 => return true, // Late view UP after release, cancel, or watchdog.
                _ => {}
            }
        }
        let Some(mut owner) = self.native_seam.owner else {
            return false;
        };
        if source != Some(owner.side) {
            // Protect a confirmed physical contact from other rays. Without a
            // matching report, leave the original pointer path in charge.
            // A source-less CANCEL still cancels the device's whole gesture.
            return self.native_seam.owner_held(owner)
                && matches!(ev.action_event, 0..=4 | 7 | 9 | 10)
                && !(ev.device_id == 0 && ev.action_event == 3);
        }
        let Some((Press::LeftDown, ..)) = &self.press else {
            return false;
        };
        let mapped = self.mapped_aim(&ev.display_id, x, ev.normalized_y).is_some();
        if owner.deadline.is_some() && matches!(ev.action_event, 0 | 2) && mapped {
            // Only an actual contact, not passive hover, ends a gap.
            owner.deadline = None;
            self.native_seam.owner = Some(owner);
            self.trace_seam_boundary("contact_resumed");
            if ev.action_event == 0 {
                // Re-entry DOWN continues the existing grab, never re-presses.
                if self.aim(&ev.display_id, x, ev.normalized_y) {
                    self.sync();
                }
                return true;
            }
        } else if ev.action_event == 0 && owner.deadline.is_some() {
            return true; // Still no mapped contact position.
        }
        let no_hit = matches!(ev.action_event, 4 | 10) || (ev.action_event == 2 && !mapped);
        if (ev.action_event == 1 || no_hit) && self.native_seam.owner_held(owner) {
            if owner.deadline.is_none() {
                owner.deadline = Some(now + CONTROLLER_SEAM_TIMEOUT);
                self.trace_seam_boundary("gap_retained");
            }
            owner.bridged = true;
            self.native_seam.owner = Some(owner);
            return true;
        }
        false
    }

    pub(super) fn trace_controller_seam_motion(&self, ev: &MotionEvent, x: f32) {
        if !self.native_seam.trace || !matches!(ev.action_event, 0 | 1 | 3 | 4 | 9 | 10) {
            return;
        }
        let (source, side) = match ev.device_id {
            100001 => ("controller_left", Some(0)),
            100002 => ("controller_right", Some(1)),
            100003 | 100004 => ("hand", None),
            100000 => ("headset", None),
            0 => ("untagged", None),
            _ => ("other", None),
        };
        let phase = match &self.press {
            Some((Press::Pending, ..)) => "pending",
            Some((Press::LeftDown, ..)) => "drag",
            None => "idle",
        };
        let panel = if ev.display_id.is_empty() {
            "missing"
        } else if self.outputs.contains_key(&ev.display_id) {
            "known"
        } else {
            "unmapped"
        };
        let report_present = side.is_some_and(|side| self.native_seam.reports[side].is_some());
        let matched_trigger = self.native_seam.owner.is_some_and(|owner| {
            Some(owner.side) == side && self.native_seam.owner_held(owner)
        });
        tracing::info!(target: "pico_connect_linux::input_seam", kind = "motion",
            source, action = ev.action_event, panel,
            mapped = self.mapped_aim(&ev.display_id, x, ev.normalized_y).is_some(),
            phase, report_present, matched_trigger, parked = self.native_seam.parked());
    }
}
