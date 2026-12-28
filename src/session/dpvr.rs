use super::*;

/// Session id of the DP-VR session that owns the PICO DP output (0 = none). KDE must keep the
/// output disabled while it is owned so the SteamVR driver can lease it, and the runtime's
/// DP-desktop keeper only re-enables it while nobody owns it. Ownership is per session so that
/// an old session finishing its cleanup cannot hand the output back to KDE under the lease of
/// the session that replaced it.
pub(super) static DPVR_OUTPUT_OWNER: AtomicU64 = AtomicU64::new(0);

/// After the PC side of DP-VR is ready (DP output leased), wait this long before telling the HMD
/// to switch, so the HMD never re-muxes its DP-in while KDE or the driver still change the link.
const DPVR_SWITCH_SETTLE: Duration = Duration::from_millis(500);
/// Longest wait for the driver to lease the DP output (KDE can take ~5 s to give it up while the
/// HMD hotplugs). The DP link must not change after the HMD switched: once it shows frames, a
/// link drop makes it leave DP-VR.
const DPVR_SWITCH_TIMEOUT: Duration = Duration::from_secs(10);
/// The connector still lacks the DP-VR mode this long after the switch: re-announce.
const DPVR_NO_MODE_LIMIT: Duration = Duration::from_secs(4);
/// Gap between withdrawing and re-announcing the DP mode.
const DPVR_REANNOUNCE_GAP: Duration = Duration::from_millis(1500);
const DPVR_MAX_REANNOUNCES: u32 = 2;

/// What the DP-VR switch pacing wants the session to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DpvrAction {
    None,
    /// Tell the HMD the DP mode and send the DP-VR session parameters.
    Announce,
    /// The driver's output is still running from before: restart it (it stays dark ~1.5 s) and
    /// tell the HMD at once, so the link comes back only after the HMD switched its DP-in.
    RelinkAndAnnounce,
    /// Withdraw the DP mode; `Announce` follows after `DPVR_REANNOUNCE_GAP`.
    Withdraw,
    /// Have the driver restart the DP output (GUI button only: on a headset that already shows
    /// frames, the link drop makes it leave DP-VR).
    Relink,
}

/// Paces a DP-VR start (the HMD is told only once the driver holds the DP output). The HMD's
/// DP-in shows DP-VR frames only if the video starts after it switched: with the output still
/// running from an earlier DP-VR session it never sees a start and leaves DP-VR after ~8 s, so a
/// running output is restarted together with the switch (`RelinkAndAnnounce`). It also recovers
/// the HMD getting stuck on its loading screen:
/// - it retrained the link before switching its EDID, so the connector lacks the DP-VR mode
///   -> withdraw and re-announce the DP mode so the HMD switches (and hotplugs) again;
/// - its DP-in missed the video start (frames keep flowing, it never shows them) -> restart the
///   output, by hand only: the PC cannot tell this from a headset that shows the frames.
#[derive(Debug)]
pub(super) struct DpvrSwitch {
    started: Instant,
    announced_at: Option<Instant>,
    reannounce_at: Option<Instant>,
    reannounces: u32,
    no_vr_mode_since: Option<Instant>,
}

impl DpvrSwitch {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            started: now,
            announced_at: None,
            reannounce_at: None,
            reannounces: 0,
            no_vr_mode_since: None,
        }
    }

    /// `report`: the driver's (status, modesets); `manual`: the GUI's "reconnect DP" button.
    pub(super) fn step(&mut self, now: Instant, report: Option<(u32, u32)>, manual: bool) -> DpvrAction {
        use crate::vr::session::{DP_STATUS_NO_VR_MODE, DP_STATUS_SCANOUT};
        let status = report.map(|r| r.0);
        if status == Some(DP_STATUS_NO_VR_MODE) {
            self.no_vr_mode_since.get_or_insert(now);
        } else {
            self.no_vr_mode_since = None;
        }

        if let Some(at) = self.reannounce_at {
            if now < at {
                return DpvrAction::None;
            }
            self.reannounce_at = None;
            return self.announce(now);
        }
        let Some(announced) = self.announced_at else {
            // Without a driver report (SteamVR not up yet) there is no lease to wait for.
            let ready = matches!(
                status,
                None | Some(DP_STATUS_NO_VR_MODE | DP_STATUS_SCANOUT)
            );
            let waited = now.duration_since(self.started);
            if manual || (ready && waited >= DPVR_SWITCH_SETTLE) || waited >= DPVR_SWITCH_TIMEOUT {
                let action = self.announce(now);
                if status == Some(DP_STATUS_SCANOUT) {
                    return DpvrAction::RelinkAndAnnounce;
                }
                return action;
            }
            return DpvrAction::None;
        };
        let since = now.duration_since(announced);
        let stale_edid = self
            .no_vr_mode_since
            .is_some_and(|t| now.duration_since(t) >= DPVR_NO_MODE_LIMIT);
        if manual {
            if status == Some(DP_STATUS_NO_VR_MODE) {
                return self.withdraw(now);
            }
            return DpvrAction::Relink;
        }
        if stale_edid && since >= DPVR_NO_MODE_LIMIT && self.reannounces < DPVR_MAX_REANNOUNCES {
            self.reannounces += 1;
            return self.withdraw(now);
        }
        DpvrAction::None
    }

    pub(super) fn announce(&mut self, now: Instant) -> DpvrAction {
        self.announced_at = Some(now);
        self.no_vr_mode_since = None;
        DpvrAction::Announce
    }

    pub(super) fn withdraw(&mut self, now: Instant) -> DpvrAction {
        self.reannounce_at = Some(now + DPVR_REANNOUNCE_GAP);
        self.no_vr_mode_since = None;
        DpvrAction::Withdraw
    }
}

/// True while a DP-VR session owns the PICO DP output.
pub fn dpvr_output_held() -> bool {
    DPVR_OUTPUT_OWNER.load(Ordering::Acquire) != 0
}

/// Give up the PICO DP output if `session_id` owns it.
pub(super) fn release_dpvr_output_owner(session_id: u64) {
    let _ = DPVR_OUTPUT_OWNER.compare_exchange(session_id, 0, Ordering::AcqRel, Ordering::Acquire);
}
