use std::time::{Duration, Instant};

use futures_util::FutureExt;

use super::session::{
    MAX_CONSECUTIVE_LOCK_FAILURES, ScrollFrameState, should_fallback_on_lock_timeout,
    sync_modifiers_from_keys, wait_for_pointer_lock_timeout,
};

#[tokio::test]
async fn lock_watchdog_is_pending_when_inactive_or_locked() {
    let past = Instant::now() - Duration::from_millis(10);
    assert!(wait_for_pointer_lock_timeout(false, false, Some(past)).now_or_never().is_none());
    assert!(wait_for_pointer_lock_timeout(true, true, Some(past)).now_or_never().is_none());
    assert!(wait_for_pointer_lock_timeout(true, false, None).now_or_never().is_none());
    tokio::time::timeout(Duration::from_secs(1), wait_for_pointer_lock_timeout(true, false, Some(past))).await.unwrap();
    let future = Instant::now() + Duration::from_secs(5);
    assert!(wait_for_pointer_lock_timeout(true, false, Some(future)).now_or_never().is_none());
}

#[test]
fn fallback_waits_for_consecutive_lock_timeouts() {
    assert!(!should_fallback_on_lock_timeout(0));
    assert!(!should_fallback_on_lock_timeout(1));
    assert!(!should_fallback_on_lock_timeout(MAX_CONSECUTIVE_LOCK_FAILURES - 1));
    assert!(should_fallback_on_lock_timeout(MAX_CONSECUTIVE_LOCK_FAILURES));
}

#[test]
fn scroll_frame_prefers_value120_and_falls_back_to_axis() {
    let mut scroll = ScrollFrameState::default();
    // Both axis and value120 in the same frame must not double-count discrete ticks.
    scroll.push_axis(false, 15.0);
    scroll.push_value120(false, 120);
    scroll.push_axis(true, 15.0);
    scroll.push_value120(true, 120);
    assert_eq!(scroll.flush(), Some((1.0, -1.0)));

    // Smooth scrolling without value120 falls back to axis / 15.0 with carry-over.
    scroll.push_axis(false, -7.5);
    assert_eq!(scroll.flush(), None);
    scroll.push_axis(false, -7.5);
    assert_eq!(scroll.flush(), Some((0.0, 1.0)));
}

#[test]
fn modifier_sync_from_keyboard_enter_keys() {
    let (mut lc, mut rc, mut la, mut ra) = (false, false, false, false);
    sync_modifiers_from_keys(&[29, 100, 30], &mut lc, &mut rc, &mut la, &mut ra);
    assert!(lc && !rc && !la && ra);
    sync_modifiers_from_keys(&[97, 56], &mut lc, &mut rc, &mut la, &mut ra);
    assert!(!lc && rc && la && !ra);
}
