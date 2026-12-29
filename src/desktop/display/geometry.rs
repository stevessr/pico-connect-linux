use std::collections::HashMap;

use crate::proto::ps_rpc::pico_connect::DisplayInfo;

/// Exact logical geometry of a physical monitor in the Wayland compositor coordinate space
/// (matching KDE `kscreen-doctor -j` `pos` and `size / scale`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogicalMonitorRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Compositor output of each virtual display (`display_name` -> output name and its last known
/// rect), recorded when the display is created: the output that appeared in the layout (KDE:
/// `Virtual-virtual-xdp-kde-…`, `…-1` for the next one). Its size is the stream's, which can
/// differ from the requested one (aligned to the codec block).
pub(super) type VirtualOutputs = HashMap<String, (String, LogicalMonitorRect)>;

pub(super) fn virtual_outputs() -> &'static std::sync::Mutex<VirtualOutputs> {
    static MAP: std::sync::OnceLock<std::sync::Mutex<VirtualOutputs>> = std::sync::OnceLock::new();
    MAP.get_or_init(Default::default)
}

pub fn register_virtual_output(display_name: &str, output: Option<(String, LogicalMonitorRect)>) {
    let mut map = virtual_outputs().lock().unwrap();
    match output {
        Some(output) => map.insert(display_name.to_string(), output),
        None => map.remove(display_name),
    };
}

/// Follow the recorded virtual outputs to where the compositor has them now.
pub(super) fn update_virtual_output_rects(current: &HashMap<String, LogicalMonitorRect>) {
    for (output, rect) in virtual_outputs().lock().unwrap().values_mut() {
        if let Some(now) = current.get(output) {
            *rect = *now;
        }
    }
}

/// Give every display a rect in `rects` (keyed by output name), so callers can look displays up
/// by `display_name`. Our virtual displays are named `PICO Virtual (PW#n)`, but the compositor
/// names their output itself: a display takes the output recorded for it at creation
/// ([`register_virtual_output`]), else the unclaimed output of its size nearest to its reported
/// origin. Displays the compositor does not list at all fall back to their own origin and
/// resolution.
pub fn fill_missing_display_rects(
    rects: &mut HashMap<String, LogicalMonitorRect>,
    displays: &[DisplayInfo],
) {
    let named: std::collections::HashSet<&str> =
        displays.iter().map(|d| d.display_name.as_str()).collect();
    let mut unclaimed: Vec<LogicalMonitorRect> = rects
        .iter()
        .filter(|(name, _)| !named.contains(name.as_str()))
        .map(|(_, r)| *r)
        .collect();
    let recorded = virtual_outputs().lock().unwrap().clone();
    for d in displays {
        if rects.contains_key(&d.display_name) {
            continue;
        }
        if let Some(&(_, rect)) = recorded.get(&d.display_name) {
            unclaimed.retain(|r| *r != rect);
            rects.insert(d.display_name.clone(), rect);
            continue;
        }
        let Some(res) = d
            .current_resolution
            .as_ref()
            .filter(|r| r.width.is_finite() && r.height.is_finite())
        else {
            continue;
        };
        let own = LogicalMonitorRect {
            x: d.origin_x.round() as i32,
            y: d.origin_y.round() as i32,
            width: (res.width.round() as i32).max(1),
            height: (res.height.round() as i32).max(1),
        };
        let distance =
            |r: &LogicalMonitorRect| (r.x - own.x).unsigned_abs() + (r.y - own.y).unsigned_abs();
        let claimed = unclaimed
            .iter()
            .enumerate()
            .filter(|(_, r)| r.width == own.width && r.height == own.height)
            .min_by_key(|(_, r)| distance(r))
            .map(|(i, _)| i)
            // A scaled output reports another logical size; one left over is still ours.
            .or((unclaimed.len() == 1).then_some(0));
        let rect = match claimed {
            Some(i) => unclaimed.swap_remove(i),
            None => own,
        };
        rects.insert(d.display_name.clone(), rect);
    }
}

/// Current rects of the virtual displays' outputs.
pub fn virtual_output_rects() -> Vec<LogicalMonitorRect> {
    virtual_outputs()
        .lock()
        .unwrap()
        .values()
        .map(|(_, rect)| *rect)
        .collect()
}

/// Compositor-native logical coordinates (portal stream matching and input mapping).
pub fn detect_logical_rects() -> HashMap<String, LogicalMonitorRect> {
    crate::desktop::backend::primary().logical_rects()
}

/// Last layout a [`detect_logical_rects`] query returned, and a counter bumped on every update.
fn layout_cache() -> &'static std::sync::Mutex<HashMap<String, LogicalMonitorRect>> {
    static LAST: std::sync::OnceLock<std::sync::Mutex<HashMap<String, LogicalMonitorRect>>> =
        std::sync::OnceLock::new();
    LAST.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}
static LAYOUT_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static LAYOUT_REFRESHING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn store_layout(rects: &HashMap<String, LogicalMonitorRect>) {
    let mut g = layout_cache().lock().unwrap_or_else(|e| e.into_inner());
    *g = rects.clone();
    LAYOUT_GEN.fetch_add(1, std::sync::atomic::Ordering::Release);
}

/// Current layout cache generation counter (lock-free fast check).
pub fn cached_logical_rects_gen() -> u64 {
    LAYOUT_GEN.load(std::sync::atomic::Ordering::Acquire)
}

/// Return the cached layout only when its generation differs from `known_gen`.
pub fn cached_logical_rects_if_newer(
    known_gen: u64,
) -> Option<(u64, HashMap<String, LogicalMonitorRect>)> {
    if cached_logical_rects_gen() == known_gen {
        return None;
    }
    let g = layout_cache().lock().unwrap_or_else(|e| e.into_inner());
    let gen_ = LAYOUT_GEN.load(std::sync::atomic::Ordering::Acquire);
    if gen_ == known_gen {
        return None;
    }
    Some((gen_, g.clone()))
}

/// The cached layout and its generation (see [`request_logical_rects_refresh`]).
pub fn cached_logical_rects() -> (u64, HashMap<String, LogicalMonitorRect>) {
    let g = layout_cache().lock().unwrap_or_else(|e| e.into_inner());
    let gen_ = LAYOUT_GEN.load(std::sync::atomic::Ordering::Acquire);
    (gen_, g.clone())
}

/// Query the layout in the background (at most one query at a time); the result lands in the
/// cache and bumps its generation.
pub fn request_logical_rects_refresh() {
    use std::sync::atomic::Ordering;
    if LAYOUT_REFRESHING.swap(true, Ordering::AcqRel) {
        return;
    }
    std::thread::spawn(|| {
        store_layout(&detect_logical_rects());
        LAYOUT_REFRESHING.store(false, Ordering::Release);
    });
}

/// [`detect_logical_rects`] for latency-sensitive callers (the session event loop): give up
/// after `timeout` and return the last known layout. `kscreen-doctor` can block for seconds
/// while a DP hotplug (e.g. the HMD switching modes) is in progress; a query that times out
/// still updates the cache when it finishes.
pub fn detect_logical_rects_bounded(
    timeout: std::time::Duration,
) -> HashMap<String, LogicalMonitorRect> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rects = detect_logical_rects();
        store_layout(&rects);
        let _ = tx.send(rects);
    });
    match rx.recv_timeout(timeout) {
        Ok(rects) => rects,
        Err(_) => {
            tracing::warn!(
                ?timeout,
                "{}",
                crate::i18n::tr(
                    "logical monitor layout query timed out; using the last known layout",
                    "逻辑显示器布局查询超时；继续使用上次已知布局",
                )
            );
            cached_logical_rects().1
        }
    }
}
