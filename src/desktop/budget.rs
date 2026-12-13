//! Per-output encoder targets. This is not a packet shaper.
use crate::proto::ps_rpc::pico_connect::{DisplayInfo, DisplayType};
use crate::session::{MAX_DESKTOP_BITRATE_KBPS, ServerConfig};
use std::collections::BTreeMap;
use tokio::sync::{mpsc, watch};

pub const FLOOR: u32 = 4_000; // The GStreamer routes clamp to at least 4 Mbps.
pub type Rates = BTreeMap<String, u32>;

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct DesktopBudget {
    pub independent_kbps: u32,
    pub follow_vr: bool,
    pub targets: Rates,
}

impl Default for DesktopBudget {
    fn default() -> Self {
        Self {
            independent_kbps: MAX_DESKTOP_BITRATE_KBPS,
            follow_vr: false,
            targets: Rates::new(),
        }
    }
}

impl DesktopBudget {
    pub fn normalize(&mut self) {
        self.independent_kbps = self.independent_kbps.clamp(FLOOR, MAX_DESKTOP_BITRATE_KBPS);
        self.targets.retain(|key, value| {
            *value = (*value).clamp(FLOOR, MAX_DESKTOP_BITRATE_KBPS);
            !key.is_empty()
        });
    }
}

// Physical wire IDs can be reassigned by a rescan. Virtual display names can
// contain ephemeral PipeWire node numbers; use their logical ID instead.
pub fn output_key(d: &DisplayInfo) -> Option<String> {
    if d.display_type == DisplayType::KDisplayTypePicoVirtual as i32 {
        (!d.display_id.is_empty()).then(|| format!("virtual:{}", d.display_id))
    } else {
        (!d.display_name.is_empty()).then(|| format!("output:{}", d.display_name))
    }
}

impl ServerConfig {
    pub fn desktop_cap_kbps(&self) -> u32 {
        if self.desktop_budget.follow_vr {
            self.wireless_vr_initial_max_kbps() // configured stereo maximum, not the Wi-Fi startup rate
        } else {
            self.desktop_budget
                .independent_kbps
                .clamp(FLOOR, MAX_DESKTOP_BITRATE_KBPS)
        }
    }

    pub fn display_target_kbps(&self, display: Option<&DisplayInfo>) -> u32 {
        display
            .and_then(output_key)
            .and_then(|key| self.desktop_budget.targets.get(&key).copied())
            .unwrap_or(self.desktop_bitrate_kbps)
            .clamp(FLOOR, MAX_DESKTOP_BITRATE_KBPS)
    }
}

/// Proportional water filling with a hard floor. Freeze small targets at the
/// floor, then use largest remainders (stable ID tie-break) for the last kbps.
pub(crate) fn allocate(mut rates: Rates, cap: u32) -> anyhow::Result<Rates> {
    anyhow::ensure!(
        rates.len() <= (cap / FLOOR) as usize,
        "Desktop budget {cap} kbps cannot support {} outputs at {FLOOR} kbps each",
        rates.len()
    );
    let mut remaining = u64::from(cap);
    let mut result = Rates::new();
    while !rates.is_empty() {
        let total: u64 = rates.values().copied().map(u64::from).sum();
        if total <= remaining {
            result.append(&mut rates);
            break;
        }
        let before = rates.len();
        rates.retain(|id, requested| {
            if remaining * u64::from(*requested) < total * u64::from(FLOOR) {
                result.insert(id.clone(), FLOOR);
                false
            } else {
                true
            }
        });
        if before != rates.len() {
            remaining -= (before - rates.len()) as u64 * u64::from(FLOOR);
            continue;
        }
        let mut extras = Vec::new();
        let mut unassigned = remaining;
        for (id, requested) in rates {
            let product = remaining * u64::from(requested);
            let assigned = product / total;
            unassigned -= assigned;
            result.insert(id.clone(), assigned as u32);
            extras.push((std::cmp::Reverse(product % total), id));
        }
        extras.sort_unstable();
        for (_, id) in extras.into_iter().take(unassigned as usize) {
            *result.get_mut(&id).unwrap() += 1;
        }
        break;
    }
    Ok(result)
}

/// A stop signal alone does not mean the old encoder has shut down. Await
/// actual worker exits outside the RPC loop (which must keep serving pings).
/// Even a cancelled replacement cannot remove an earlier worker's barrier.
pub(crate) struct Workers {
    live: Vec<(watch::Receiver<bool>, watch::Receiver<()>)>,
    failed: mpsc::UnboundedSender<watch::Receiver<bool>>,
    failures: mpsc::UnboundedReceiver<watch::Receiver<bool>>,
}

impl Default for Workers {
    fn default() -> Self {
        let (failed, failures) = mpsc::unbounded_channel();
        Self { live: Vec::new(), failed, failures }
    }
}

impl Workers {
    pub(crate) async fn failed(&mut self) -> Option<watch::Receiver<bool>> {
        self.failures.recv().await
    }

    pub(crate) fn launch(
        &mut self,
        stop: watch::Receiver<bool>,
        start: impl FnOnce() -> tokio::task::JoinHandle<()> + Send + 'static,
    ) {
        self.live.retain(|(_, done)| done.has_changed().is_ok());
        let retiring: Vec<_> = self
            .live
            .iter()
            .filter(|(s, _)| *s.borrow() || s.has_changed().is_err())
            .map(|(_, done)| done.clone())
            .collect();
        let (finished, done) = watch::channel(());
        self.live.push((stop.clone(), done));
        let failed = self.failed.clone();
        tokio::spawn(async move {
            for mut worker in retiring {
                let _ = worker.changed().await;
            }
            if !*stop.borrow() && stop.has_changed().is_ok() {
                if let Err(e) = start().await {
                    tracing::warn!(%e, "desktop encoder task failed");
                }
            }
            drop(finished);
            if !*stop.borrow() && stop.has_changed().is_ok() {
                let _ = failed.send(stop);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_budget_identity_follow_and_floors() {
        let mut cfg = ServerConfig {
            vr_bitrate_kbps: 970_000,
            p4u_tcp_max_bitrate_kbps: 50_000,
            ..Default::default()
        };
        assert_eq!(cfg.desktop_cap_kbps(), 1_000_000);
        cfg.desktop_budget.follow_vr = true;
        assert_eq!(cfg.desktop_cap_kbps(), 970_000);
        let mut d = DisplayInfo {
            display_id: "1".into(),
            display_name: "DP-1".into(),
            ..Default::default()
        };
        cfg.desktop_budget
            .targets
            .insert(output_key(&d).unwrap(), 50_000);
        d.display_id = "5".into();
        assert_eq!(cfg.display_target_kbps(Some(&d)), 50_000);
        d.display_type = DisplayType::KDisplayTypePicoVirtual as i32;
        assert_eq!(cfg.display_target_kbps(Some(&d)), 30_000);
        cfg.desktop_budget
            .targets
            .insert(output_key(&d).unwrap(), 40_000);
        d.display_name = "PW#42".into();
        assert_eq!(cfg.display_target_kbps(Some(&d)), 40_000);
        let wants = Rates::from([
            ("a".into(), 80_000),
            ("b".into(), 40_000),
            ("c".into(), 5_000),
        ]);
        assert!(allocate(wants.clone(), 11_999).is_err());
        let rates = allocate(wants.clone(), 34_001).unwrap();
        assert_eq!(
            (rates["a"], rates["b"], rates["c"]),
            (20_001, 10_000, 4_000)
        );
        for cap in (12_000..=130_000).step_by(73) {
            let rates = allocate(wants.clone(), cap).unwrap();
            assert_eq!(rates.values().sum::<u32>(), cap.min(125_000));
            assert!(rates.iter().all(|(id, v)| (FLOOR..=wants[id]).contains(v)));
        }
    }

    #[tokio::test]
    async fn desktop_budget_restart_waits_for_actual_exit_and_skips_superseded_start() {
        let mut workers = Workers::default();
        let (old, stop) = watch::channel(false);
        let (ready, started) = tokio::sync::oneshot::channel();
        let (release, draining) = tokio::sync::oneshot::channel();
        workers.launch(stop, move || {
            tokio::spawn(async move {
                ready.send(()).unwrap();
                draining.await.unwrap();
            })
        });
        started.await.unwrap();
        old.send_replace(true);
        let (cancel, stop) = watch::channel(false);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let first = tx.clone();
        workers.launch(stop, move || {
            tokio::spawn(async move {
                first.send(1).unwrap();
            })
        });
        cancel.send_replace(true);
        let (_keep, stop) = watch::channel(false);
        workers.launch(stop, move || {
            tokio::spawn(async move {
                tx.send(2).unwrap();
            })
        });
        tokio::task::yield_now().await;
        assert!(rx.try_recv().is_err());
        release.send(()).unwrap();
        assert_eq!(rx.recv().await, Some(2));
        assert_eq!(rx.recv().await, None);
    }
}
