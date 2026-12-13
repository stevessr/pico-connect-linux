//! PC-side capture and encoder frame-rate policy. Never changes the headset panel.

pub const DEFAULT_DESKTOP_FPS: u32 = 0;
/// Common bound for advertised modes, native capture, and the PipeWire fallback.
pub const MAX_DESKTOP_FPS: u32 = 240;
pub const DEFAULT_VR_FPS: u32 = 90;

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_preserves_independent_output_rates() {
        let targets = [165_002, 120_006, 59_997, 239_990, 360_000]
            .map(|mhz| desktop_target_fps(mhz, 90, DEFAULT_DESKTOP_FPS));
        assert_eq!(targets, [165, 120, 60, 240, 240]);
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

}
