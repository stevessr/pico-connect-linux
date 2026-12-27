//! Diagnostic only: exact nearest-rank percentiles over disjoint 256-frame windows.
const WINDOW: usize = 256;

#[derive(Default)]
pub(crate) struct Samples(Vec<u64>);

pub(crate) fn enabled() -> bool {
    tracing::enabled!(target: "pico_connect_linux::frame_timing", tracing::Level::DEBUG)
}

impl Samples {
    fn push(&mut self, us: u64) -> Option<[u64; 3]> {
        if self.0.capacity() == 0 {
            self.0.reserve_exact(WINDOW);
        }
        self.0.push(us);
        if self.0.len() < WINDOW {
            return None;
        }
        self.0.sort_unstable();
        let result = [50, 95, 99].map(|p| self.0[(WINDOW * p).div_ceil(100) - 1]);
        self.0.clear();
        Some(result)
    }

    pub(crate) fn record(&mut self, stage: &'static str, source: &str, channel: u8, us: u64) {
        if let Some([p50_us, p95_us, p99_us]) = self.push(us) {
            tracing::debug!(target: "pico_connect_linux::frame_timing",
                stage, source, channel, samples = WINDOW, p50_us, p95_us, p99_us,
                "frame timing");
        }
    }
}

// Native encoder workers own a single stream. Reset on channel/peer change,
// without adding any shared locks to the per-frame encode path.
pub(crate) fn encode(peer: &str, channel: u8, us: u64) {
    if !enabled() {
        return;
    }
    thread_local! {
        static LOCAL: std::cell::RefCell<(String, u8, Samples)> = Default::default();
    }
    LOCAL.with_borrow_mut(|(name, ch, samples)| {
        if *ch != channel || name != peer {
            peer.clone_into(name);
            *ch = channel;
            samples.0.clear();
        }
        samples.record("encode", peer, channel, us);
    });
}

#[test]
fn nearest_rank_and_window_reset() {
    let mut samples = Samples::default();
    for offset in [0, 500] {
        for n in (2..=256).rev() {
            assert_eq!(samples.push(n + offset), None);
        }
        assert_eq!(samples.push(1 + offset), Some([128, 244, 254].map(|n| n + offset)));
    }
}
