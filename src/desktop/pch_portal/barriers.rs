use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::{Arc, RwLock};

use ashpd::desktop::input_capture::{Barrier, BarrierPosition, Zones};

use crate::desktop::display::{
    LogicalMonitorRect, fill_missing_display_rects, virtual_output_rects,
};
use crate::runtime::RuntimeState;

use super::PchEdge;

/// A zone as (x, y, width, height), the shape of the portal's regions.
pub(super) type ZoneRect = (i32, i32, u32, u32);

pub(super) fn build_edge_barriers(
    zones: &Zones,
    edge: PchEdge,
) -> (Vec<Barrier>, HashMap<u32, (PchEdge, LogicalMonitorRect)>) {
    let regions: Vec<ZoneRect> = zones
        .regions()
        .iter()
        .map(|r| (r.x_offset(), r.y_offset(), r.width(), r.height()))
        .collect();
    edge_barriers(&regions, edge, &virtual_output_rects())
}

/// Barriers for `edge` on the zones' outer edges (the portal refuses an edge shared with
/// another zone). Virtual displays (`virtual_rects`) are reached only through the headset, so
/// they get all their free edges whatever `edge` is, and the desktop's outer edges for `edge`
/// are those of the other zones.
pub(super) fn edge_barriers(
    regions: &[ZoneRect],
    edge: PchEdge,
    virtual_rects: &[LogicalMonitorRect],
) -> (Vec<Barrier>, HashMap<u32, (PchEdge, LogicalMonitorRect)>) {
    let rect_of = |&(x, y, w, h): &ZoneRect| LogicalMonitorRect {
        x,
        y,
        width: w as i32,
        height: h as i32,
    };
    let is_virtual = |r: &ZoneRect| virtual_rects.contains(&rect_of(r));
    let desktop: Vec<LogicalMonitorRect> = match regions
        .iter()
        .filter(|r| !is_virtual(r))
        .map(rect_of)
        .collect::<Vec<_>>()
    {
        d if d.is_empty() => regions.iter().map(rect_of).collect(),
        d => d,
    };
    let min_x = desktop.iter().map(|r| r.x).min().unwrap_or(0);
    let min_y = desktop.iter().map(|r| r.y).min().unwrap_or(0);
    let max_x = desktop.iter().map(|r| r.x + r.width).max().unwrap_or(1920);
    let max_y = desktop.iter().map(|r| r.y + r.height).max().unwrap_or(1080);

    let mut barriers = Vec::new();
    let mut barrier_edges = HashMap::new();
    let mut next_id = 1u32;

    for (i, region) in regions.iter().enumerate() {
        let rect = rect_of(region);
        let (rx0, ry0) = (rect.x, rect.y);
        let (rx1, ry1) = (rx0 + rect.width, ry0 + rect.height);
        let others = || {
            regions
                .iter()
                .enumerate()
                .filter(move |(j, _)| *j != i)
                .map(|(_, o)| rect_of(o))
        };
        let overlaps_y = |o: &LogicalMonitorRect| o.y < ry1 && o.y + o.height > ry0;
        let overlaps_x = |o: &LogicalMonitorRect| o.x < rx1 && o.x + o.width > rx0;
        let free = |side: PchEdge| match side {
            PchEdge::Left => !others().any(|o| o.x + o.width == rx0 && overlaps_y(&o)),
            PchEdge::Right => !others().any(|o| o.x == rx1 && overlaps_y(&o)),
            PchEdge::Top => !others().any(|o| o.y + o.height == ry0 && overlaps_x(&o)),
            PchEdge::Bottom => !others().any(|o| o.y == ry1 && overlaps_x(&o)),
            PchEdge::All => false,
        };
        let wanted = |side: PchEdge| {
            if is_virtual(region) || edge == PchEdge::All {
                return true;
            }
            side == edge
                && match side {
                    PchEdge::Left => rx0 == min_x,
                    PchEdge::Right => rx1 == max_x,
                    PchEdge::Top => ry0 == min_y,
                    PchEdge::Bottom => ry1 == max_y,
                    PchEdge::All => false,
                }
        };
        for side in [PchEdge::Left, PchEdge::Right, PchEdge::Top, PchEdge::Bottom] {
            if !wanted(side) || !free(side) {
                continue;
            }
            let position = match side {
                PchEdge::Left => BarrierPosition::new(rx0, ry0, rx0, ry1 - 1),
                PchEdge::Right => BarrierPosition::new(rx1, ry0, rx1, ry1 - 1),
                PchEdge::Top => BarrierPosition::new(rx0, ry0, rx1 - 1, ry0),
                _ => BarrierPosition::new(rx0, ry1, rx1 - 1, ry1),
            };
            if let Some(id) = NonZeroU32::new(next_id) {
                barriers.push(Barrier::new(id, position));
                barrier_edges.insert(next_id, (side, rect));
                next_id += 1;
            }
        }
    }

    (barriers, barrier_edges)
}

/// Map cursor exit position `(cx, cy)` to the exact PICO `display_id` and normalized
/// edge coordinate `(0.0..=1.0)` so `PCHRequestEvent` spawns the HMD cursor right
/// where the mouse left the monitor.
pub(super) fn resolve_activation_target(
    active_edge: PchEdge,
    active_barrier: Option<(PchEdge, LogicalMonitorRect)>,
    cursor_pos: Option<(f32, f32)>,
    status: &Arc<RwLock<RuntimeState>>,
) -> (u64, f32, f32, Option<(f64, f64)>) {
    let mut exit_display_id: u64 = 1;
    let mut exit_x: f32 = match active_edge {
        PchEdge::Left => 0.0,
        PchEdge::Right | PchEdge::All => 1.0,
        _ => 0.5,
    };
    let mut exit_y: f32 = match active_edge {
        PchEdge::Top => 0.0,
        PchEdge::Bottom => 1.0,
        _ => 0.5,
    };
    let mut safe_return_pos = None;

    if let Some((cx, cy)) = cursor_pos {
        let (_, mut logical_rects) = crate::desktop::display::cached_logical_rects();
        crate::desktop::display::request_logical_rects_refresh();
        if logical_rects.is_empty() {
            logical_rects = crate::desktop::display::detect_logical_rects_bounded(
                std::time::Duration::from_millis(120),
            );
        }
        let displays = status
            .read()
            .map(|s| s.displays.clone())
            .unwrap_or_default();
        // Virtual displays: their compositor output carries another name.
        fill_missing_display_rects(&mut logical_rects, &displays);
        let barrier_rect = active_barrier.map(|(_, rect)| rect);
        let mut best_dist = f64::MAX;
        let mut matched_rect = None;
        // The barrier's own display first: displays are kept apart, but the cursor
        // may stand past the edge, nearer to another one.
        if let Some(rect) = barrier_rect
            && let Some(d) = displays
                .iter()
                .find(|d| logical_rects.get(&d.display_name) == Some(&rect))
            && let Ok(id_num) = d.display_id.parse::<u64>()
        {
            exit_display_id = id_num;
            matched_rect = Some(rect);
        }
        let by_barrier = matched_rect.is_some();
        for d in displays.iter().filter(|_| !by_barrier) {
            if let Some(lr) = logical_rects.get(&d.display_name) {
                let dx = if (cx as f64) < lr.x as f64 {
                    lr.x as f64 - cx as f64
                } else if (cx as f64) > (lr.x + lr.width) as f64 {
                    cx as f64 - (lr.x + lr.width) as f64
                } else {
                    0.0
                };
                let dy = if (cy as f64) < lr.y as f64 {
                    lr.y as f64 - cy as f64
                } else if (cy as f64) > (lr.y + lr.height) as f64 {
                    cy as f64 - (lr.y + lr.height) as f64
                } else {
                    0.0
                };
                let dist = dx * dx + dy * dy;
                if dist < best_dist {
                    best_dist = dist;
                    if let Ok(id_num) = d.display_id.parse::<u64>() {
                        exit_display_id = id_num;
                    }
                    matched_rect = Some(*lr);
                }
            }
        }
        // The portal supplies logical geometry even when the desktop backend
        // cannot query it (for example on Wayfire).
        if matched_rect.is_none()
            && let Some(rect) = barrier_rect
            && let Some(display) = displays
                .iter()
                .filter(|display| display.connected)
                .find(|display| {
                    display.origin_x == rect.x as f32 && display.origin_y == rect.y as f32
                })
            && let Ok(id) = display.display_id.parse()
        {
            exit_display_id = id;
        }
        if let Some(rect) = matched_rect.or(barrier_rect) {
            let x = f64::from(rect.x);
            let y = f64::from(rect.y);
            let width = f64::from(rect.width.max(1));
            let height = f64::from(rect.height.max(1));
            exit_x = ((f64::from(cx) - x) / width).clamp(0.0, 1.0) as f32;
            exit_y = ((f64::from(cy) - y) / height).clamp(0.0, 1.0) as f32;
            // Return inside the monitor to avoid immediately re-triggering capture.
            let inset_x = 32.0_f64.min(width * 0.25);
            let inset_y = 32.0_f64.min(height * 0.25);
            safe_return_pos = Some((
                f64::from(cx).clamp(x + inset_x, x + width - inset_x),
                f64::from(cy).clamp(y + inset_y, y + height - inset_y),
            ));
        }
    }

    (exit_display_id, exit_x, exit_y, safe_return_pos)
}
