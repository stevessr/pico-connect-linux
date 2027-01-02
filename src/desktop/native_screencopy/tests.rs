use super::*;

#[test]
fn damage_lead_is_bounded_and_ignores_idle_and_late_submissions() {
    let base = Duration::from_millis(12);
    let mut lead = DamageLead::default();
    for _ in 0..8 { lead.observe(base, Duration::from_millis(17), base * 2); }
    assert_eq!(lead.guard(base), base);
    lead.observe(base, base, base * 2);
    assert_eq!(lead.guard(base), base);
    for _ in 0..15 { lead.observe(base, base, base * 2); }
    assert_eq!(lead.guard(base), Duration::from_millis(10));
    for _ in 0..32 { lead.observe(base, base, Duration::from_millis(16)); }
    assert_eq!(lead.guard(base), Duration::from_micros(10_500));
    lead.observe(base, base, Duration::from_secs(2));
    assert_eq!(lead.guard(base), base);
}

#[test]
fn ring_slot_alternates_when_double_buffered_and_stays_zero_when_single() {
    assert_eq!(advance_ring_slot(0, 1), 0);
    assert_eq!(advance_ring_slot(0, 2), 1);
    assert_eq!(advance_ring_slot(1, 2), 0);
    let empty: [Option<Buffer>; 3] = [None, None, None];
    let spec = ShmSpec { width: 1920, height: 1080, stride: 7680, format: wl_shm::Format::Xrgb8888 };
    assert!(!shm_same_mode(&empty, spec));
}
#[test]
fn isolated_edits_get_bounded_fresh_followups() {
    let mut remaining = Some(0);
    let waits: Vec<_> = (0..10).map(|i| wait_for_damage(i != 0, &mut remaining)).collect();
    assert_eq!(waits, [false, false, false, true, false, false, true, false, false, true]);
    assert!(!wait_for_damage(false, &mut None));
    assert!(wait_for_damage(true, &mut None));
}
#[test]
fn cadence_absorbs_jitter_but_not_idle_time() {
    let start = Instant::now();
    let period = Duration::from_micros(16_666);
    let mut slot = start;
    for n in 1..=120 {
        slot = advance_slot(slot, period, slot + period + Duration::from_micros(150));
        assert_eq!(slot, start + period * n);
    }
    // A 3/4-slot overrun should not throw away the entire next slot.
    // Still leave half a frame between requests, never a catch-up burst.
    let late = slot + period + period * 3 / 4;
    assert_eq!(advance_slot(slot, period, late) + period, late + period / 2);
    let resumed = slot + Duration::from_secs(2);
    assert_eq!(advance_slot(slot, period, resumed), resumed);
}
#[test] fn rejects_invalid_shm_stride_and_size() {
    assert_eq!(valid_size(1920,1080,7680), Some(8_294_400));
    assert!(valid_size(1920,1080,7679).is_none());
    assert!(valid_size(9000,1080,36000).is_none());
    assert_eq!(fourcc(wl_shm::Format::Xrgb8888), Some(gbm::DRM_FORMAT_XRGB8888));
}
#[test]
fn short_worker_poll_does_not_spin_or_block_a_zero_probe() {
    for budget in [Duration::ZERO, Duration::from_micros(975),
        Duration::from_millis(10), Duration::from_nanos(1_000_000_001)] {
        let ts = poll_budget(budget);
        assert_eq!(Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32), budget);
    }
    assert_eq!(frame_interval(240), Duration::from_nanos(4_166_666));
}
#[test]
fn vblank_guard_locks_native_rates_and_skips_downpacing() {
    assert_eq!(frame_interval(165), Duration::from_nanos(6_060_606));
    assert!(!will_wait_for_damage(false, Some(0)));
    assert!(will_wait_for_damage(true, Some(0)));
    assert!(!will_wait_for_damage(true, Some(2)));
    assert!(will_wait_for_damage(true, None));
    assert_eq!(native_vblank_guard(60, Some(60_002)), Some(Duration::from_nanos(12_499_583)));
    assert_eq!(native_vblank_guard(120, Some(120_006)), Some(Duration::from_nanos(6_249_687)));
    assert_eq!(native_vblank_guard(165, Some(165_002)), Some(Duration::from_nanos(4_545_399)));
    // Down-pacing (e.g. 90 fps on 165 Hz) keeps fixed timer slot cadence.
    assert_eq!(native_vblank_guard(90, Some(165_002)), None);
    assert_eq!(native_vblank_guard(120, None), None);
}
#[test]
fn next_copy_delay_resumes_uncopied_pending_frame() {
    let now = Instant::now();
    let future = now + Duration::from_millis(8);
    assert_eq!(next_copy_delay_for(1, false, false, now, now), None);
    assert_eq!(next_copy_delay_for(2, true, true, now, now), None);
    // Un-copied pending capture must be resumed immediately even if next_due is ahead.
    assert_eq!(next_copy_delay_for(2, true, false, future, now), Some(Duration::ZERO));
    assert_eq!(next_copy_delay_for(2, false, false, future, now), Some(Duration::from_millis(8)));
    assert_eq!(next_copy_delay_for(2, false, false, now, future), Some(Duration::ZERO));
}

#[test]
#[ignore = "requires an active Wayland output supporting both capture protocols"]
fn live_ext_fallback() -> Result<()> {
    let output = std::env::var("PICO_PROBE_OUTPUT")?;
    for dma in [false, true] {
        let mut cap = Capture::open(&output, 60, dma, dma, PerformanceTuning::default())?;
        cap.enable_ring();
        cap.set_damage(false);
        let mut frame = PwFrame::empty();
        for i in 0..12 {
            if i == 6 {
                // Simulate a stopped session without changing the user's display.
                cap.set_damage(true);
                cap.state.ext.stopped = true;
            }
            let start = Instant::now();
            while !cap.next_with_timeout(&mut frame, 30)? {
                anyhow::ensure!(start.elapsed() < Duration::from_secs(4), "timeout at {i}");
            }
            eprintln!("frame={i} ext={} dma={} {}x{}",cap.ext.is_some(),frame.fd>=0,frame.width,frame.height);
            assert_eq!(cap.ext.is_some(), i < 6);
            assert!(frame.width > 0 && frame.height > 0);
            if i == 6 { cap.set_damage(false); }
        }
    }
    Ok(())
}
