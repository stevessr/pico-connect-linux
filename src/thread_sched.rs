//! Hybrid CPU P-core affinity and best-effort real-time thread priority tuning.
//!
//! On Intel hybrid CPUs (e.g., Alder Lake-HX i7-12800HX: 8P16T @ 4.7-4.8 GHz + 8E @ 3.4 GHz),
//! scheduling capture, color-conversion, encode, or transport threads onto E-cores introduces
//! tail-latency spikes under load. This module detects P-cores from `cpuinfo_max_freq` and
//! applies best-effort affinity and priority without requiring elevated privileges.

use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "linux")]
use std::sync::OnceLock;

static PIN_PCORES_RUNTIME: AtomicBool = AtomicBool::new(true);
static RT_PRIORITY_RUNTIME: AtomicBool = AtomicBool::new(true);

/// Update runtime default for hybrid P-core pinning (`PICO_PIN_PCORES` env var overrides).
pub fn set_pin_pcores(enabled: bool) {
    PIN_PCORES_RUNTIME.store(enabled, Ordering::Relaxed);
}

/// Update runtime default for media thread priority boost (`PICO_RT_PRIORITY` env var overrides).
pub fn set_rt_priority(enabled: bool) {
    RT_PRIORITY_RUNTIME.store(enabled, Ordering::Relaxed);
}

fn pin_pcores_enabled() -> bool {
    match std::env::var_os("PICO_PIN_PCORES") {
        Some(v) => v != "0",
        None => PIN_PCORES_RUNTIME.load(Ordering::Relaxed),
    }
}

fn rt_priority_enabled() -> bool {
    match std::env::var_os("PICO_RT_PRIORITY") {
        Some(v) => v != "0",
        None => RT_PRIORITY_RUNTIME.load(Ordering::Relaxed),
    }
}

/// Classify P-core CPU indices from `(cpu_id, max_freq_khz)` pairs.
///
/// Returns `None` for empty inputs or homogeneous CPUs where no distinct lower-frequency tier
/// exists (i.e., `min_freq * 100 >= max_freq * 85`).
pub fn classify_pcores(cpu_max_freqs_khz: &[(usize, u64)]) -> Option<Vec<usize>> {
    let mut global_max = 0u64;
    let mut global_min = u64::MAX;
    for &(_, freq) in cpu_max_freqs_khz {
        if freq == 0 {
            continue;
        }
        global_max = global_max.max(freq);
        global_min = global_min.min(freq);
    }
    if global_max == 0 || global_min == global_max {
        return None;
    }
    // Distinct frequency tiers: e.g. 3400 MHz / 4800 MHz = 70.8% < 85%.
    if global_min.saturating_mul(100) >= global_max.saturating_mul(85) {
        return None;
    }
    let mut pcores: Vec<usize> = cpu_max_freqs_khz
        .iter()
        .filter(|&&(_, freq)| freq > 0 && freq.saturating_mul(100) >= global_max.saturating_mul(85))
        .map(|&(cpu, _)| cpu)
        .collect();
    pcores.sort_unstable();
    pcores.dedup();
    if pcores.is_empty() || pcores.len() == cpu_max_freqs_khz.iter().filter(|&&(_, f)| f > 0).count()
    {
        return None;
    }
    Some(pcores)
}

#[cfg(target_os = "linux")]
pub fn detect_pcores() -> Option<&'static [usize]> {
    static PCORES: OnceLock<Option<Vec<usize>>> = OnceLock::new();
    PCORES
        .get_or_init(|| {
            let entries = std::fs::read_dir("/sys/devices/system/cpu").ok()?;
            let mut freqs = Vec::new();
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(s) = name.to_str() else { continue };
                let Some(num) = s.strip_prefix("cpu") else { continue };
                if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
                    continue;
                }
                let Ok(cpu_id) = num.parse::<usize>() else { continue };
                let path = entry.path().join("cpufreq/cpuinfo_max_freq");
                let Ok(text) = std::fs::read_to_string(path) else { continue };
                if let Ok(khz) = text.trim().parse::<u64>() {
                    freqs.push((cpu_id, khz));
                }
            }
            classify_pcores(&freqs)
        })
        .as_deref()
}

#[cfg(not(target_os = "linux"))]
pub fn detect_pcores() -> Option<&'static [usize]> {
    None
}

/// Pin the calling thread to detected P-cores unless `PICO_PIN_PCORES=0`.
pub fn pin_current_thread_to_pcores(role: &str) -> bool {
    if !pin_pcores_enabled() {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        let Some(pcores) = detect_pcores() else {
            return false;
        };
        unsafe {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            libc::CPU_ZERO(&mut set);
            let mut added = 0usize;
            for &cpu in pcores {
                if cpu < libc::CPU_SETSIZE as usize {
                    libc::CPU_SET(cpu, &mut set);
                    added += 1;
                }
            }
            if added == 0 {
                return false;
            }
            let rc = libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set);
            if rc != 0 {
                tracing::trace!(role, errno = %std::io::Error::last_os_error(), "sched_setaffinity failed");
                return false;
            }
            true
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = role;
        false
    }
}

/// Best-effort priority boost for a latency-critical media thread unless `PICO_RT_PRIORITY=0`.
///
/// Tries `SCHED_RR` priority 10 first; falls back to `nice(-5)` when lacking `CAP_SYS_NICE`.
pub fn boost_current_thread_priority(role: &str) -> &'static str {
    if !rt_priority_enabled() {
        return "default";
    }
    #[cfg(target_os = "linux")]
    {
        unsafe {
            let param = libc::sched_param { sched_priority: 10 };
            if libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_RR, &param) == 0 {
                return "sched_rr";
            }
            if libc::setpriority(libc::PRIO_PROCESS, 0, -5) == 0 {
                return "nice";
            }
        }
        tracing::trace!(role, "realtime priority unavailable; keeping default scheduling");
        "default"
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = role;
        "default"
    }
}

/// Pin the calling media thread to P-cores and boost its scheduling priority (best-effort).
pub fn configure_realtime_media_thread(role: &str) {
    let pinned = pin_current_thread_to_pcores(role);
    let prio = boost_current_thread_priority(role);
    let count = detect_pcores().map_or(0, |p| p.len());
    tracing::debug!(role, pinned, pcore_count = count, prio, "configured realtime media thread");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_pcores_hybrid_alder_lake_hx() {
        let mut freqs = Vec::new();
        for cpu in 0..16 {
            freqs.push((cpu, if cpu == 12 || cpu == 13 { 4_800_000 } else { 4_700_000 }));
        }
        for cpu in 16..24 {
            freqs.push((cpu, 3_400_000));
        }
        let pcores = classify_pcores(&freqs).expect("hybrid CPU should yield P-cores");
        assert_eq!(pcores, (0..16).collect::<Vec<_>>());
    }

    #[test]
    fn classify_pcores_homogeneous_and_empty() {
        assert_eq!(classify_pcores(&[]), None);
        let homo: Vec<_> = (0..8).map(|i| (i, 4_200_000)).collect();
        assert_eq!(classify_pcores(&homo), None);
        let narrow: Vec<_> = (0..8)
            .map(|i| (i, if i < 4 { 4_500_000 } else { 4_000_000 }))
            .collect();
        assert_eq!(classify_pcores(&narrow), None);
    }

    #[test]
    fn detect_pcores_smoke() {
        let pcores = detect_pcores();
        if let Some(list) = pcores {
            assert!(!list.is_empty());
        }
    }

    #[test]
    fn runtime_toggles_control_pin_and_priority_when_env_unset() {
        if std::env::var_os("PICO_PIN_PCORES").is_none() {
            set_pin_pcores(false);
            assert!(!pin_pcores_enabled());
            set_pin_pcores(true);
            assert!(pin_pcores_enabled());
        }
        if std::env::var_os("PICO_RT_PRIORITY").is_none() {
            set_rt_priority(false);
            assert!(!rt_priority_enabled());
            set_rt_priority(true);
            assert!(rt_priority_enabled());
        }
    }
}
