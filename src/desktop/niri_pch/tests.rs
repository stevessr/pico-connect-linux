use std::time::{Duration, Instant};

use futures_util::FutureExt;

use super::session::wait_for_pointer_lock_timeout;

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
