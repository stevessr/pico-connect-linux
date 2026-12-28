use crate::desktop::display::LogicalMonitorRect;

use super::barriers::{ZoneRect, edge_barriers};
use super::capture::next_eis_capture_event;
use super::{MAX_RECONNECTS, PchEdge, RECONNECT_BASE_DELAY, reconnect_delay};

#[tokio::test]
async fn eis_eof_keeps_the_capture_select_arm_enabled() {
    let mut events = futures_util::stream::empty();
    tokio::select! {
        item = next_eis_capture_event(&mut events) => {
            assert_eq!(item.unwrap_err().to_string(), "EIS stream ended");
        }
        else => panic!("EOF disabled the InputCapture event arm"),
    }
}

fn rect(x: i32, y: i32, width: i32, height: i32) -> LogicalMonitorRect {
    LogicalMonitorRect {
        x,
        y,
        width,
        height,
    }
}

fn sides(
    regions: &[ZoneRect],
    edge: PchEdge,
    virt: &[LogicalMonitorRect],
) -> Vec<(PchEdge, LogicalMonitorRect)> {
    let (barriers, edges) = edge_barriers(regions, edge, virt);
    assert_eq!(barriers.len(), edges.len());
    let mut v: Vec<_> = edges.into_iter().collect();
    v.sort_by_key(|(id, _)| *id);
    v.into_iter().map(|(_, e)| e).collect()
}

// The 4K@2x monitor and two virtual displays moved apart by `isolate_virtual_output`.
const MONITOR: ZoneRect = (0, 0, 1920, 1080);
const VIRT_A: ZoneRect = (1984, 0, 3840, 2176);
const VIRT_B: ZoneRect = (5888, 0, 1920, 1088);

fn virt() -> Vec<LogicalMonitorRect> {
    vec![rect(1984, 0, 3840, 2176), rect(5888, 0, 1920, 1088)]
}

#[test]
fn virtual_displays_get_all_four_edges_in_single_edge_mode() {
    let got = sides(&[MONITOR, VIRT_A, VIRT_B], PchEdge::Right, &virt());
    // The monitor is the desktop's right edge although the virtual displays lie further right.
    assert_eq!(got[0], (PchEdge::Right, rect(0, 0, 1920, 1080)));
    let a: Vec<_> = got
        .iter()
        .filter(|(_, r)| r.x == 1984)
        .map(|(e, _)| *e)
        .collect();
    let b: Vec<_> = got
        .iter()
        .filter(|(_, r)| r.x == 5888)
        .map(|(e, _)| *e)
        .collect();
    let all = vec![PchEdge::Left, PchEdge::Right, PchEdge::Top, PchEdge::Bottom];
    assert_eq!((a, b), (all.clone(), all));
    assert_eq!(got.len(), 9);
}

#[test]
fn reconnects_back_off_and_stop() {
    assert_eq!(reconnect_delay(0), Some(RECONNECT_BASE_DELAY));
    assert_eq!(reconnect_delay(1), Some(RECONNECT_BASE_DELAY * 2));
    assert_eq!(
        reconnect_delay(MAX_RECONNECTS - 1),
        Some(RECONNECT_BASE_DELAY * 32)
    );
    assert_eq!(reconnect_delay(MAX_RECONNECTS), None);
}

#[test]
fn shared_edges_get_no_barrier() {
    // Two monitors side by side and a virtual display still touching the second one.
    let regions = [
        (0, 0, 1920, 1080),
        (1920, 0, 1920, 1080),
        (3840, 0, 1280, 720),
    ];
    let got = sides(&regions, PchEdge::All, &[rect(3840, 0, 1280, 720)]);
    assert!(!got.contains(&(PchEdge::Right, rect(0, 0, 1920, 1080))));
    assert!(!got.contains(&(PchEdge::Left, rect(1920, 0, 1920, 1080))));
    assert!(!got.contains(&(PchEdge::Right, rect(1920, 0, 1920, 1080))));
    assert!(!got.contains(&(PchEdge::Left, rect(3840, 0, 1280, 720))));
    assert_eq!(got.len(), 8);
}
