//! NVIDIA-specific device-wide desktop budget. NVML is optional at runtime;
//! no toolkit, process spawning, or GPU queries on the encoding hot path.
use std::{
    collections::HashMap,
    ffi::{CString, c_char, c_void},
    sync::{Arc, Mutex, OnceLock, Weak, atomic::{AtomicBool, AtomicUsize, Ordering}},
    time::{Duration, Instant},
};

type Device = *mut c_void;
type QueryU32 = unsafe extern "C" fn(Device, *mut u32) -> i32;
#[repr(C)]
#[derive(Default)]
struct Utilization { gpu: u32, memory: u32 }
#[repr(C)]
#[derive(Default)]
struct Memory { total: u64, free: u64, used: u64 }

struct Api {
    handle_by_uuid: unsafe extern "C" fn(*const c_char, *mut Device) -> i32,
    device_count: Option<unsafe extern "C" fn(*mut u32) -> i32>,
    handle_by_index: Option<unsafe extern "C" fn(u32, *mut Device) -> i32>,
    device_uuid: Option<unsafe extern "C" fn(Device, *mut c_char, u32) -> i32>,
    utilization: Option<unsafe extern "C" fn(Device, *mut Utilization) -> i32>,
    encoder: Option<unsafe extern "C" fn(Device, *mut u32, *mut u32) -> i32>,
    temperature: Option<unsafe extern "C" fn(Device, u32, *mut u32) -> i32>,
    power: Option<QueryU32>,
    memory: Option<unsafe extern "C" fn(Device, *mut Memory) -> i32>,
    name: Option<unsafe extern "C" fn(Device, *mut c_char, u32) -> i32>,
}

impl Api {
    fn get() -> Option<&'static Self> {
        static API: OnceLock<Option<Api>> = OnceLock::new();
        API.get_or_init(|| {
            // Keep the successfully initialized driver library resident for the
            // process lifetime. All device monitors share this one NVML init.
            unsafe {
                let lib = libc::dlopen(c"libnvidia-ml.so.1".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
                if lib.is_null() { return None; }
                macro_rules! symbol {
                    ($name:expr, $ty:ty) => {{
                        let ptr = libc::dlsym(lib, $name.as_ptr());
                        if ptr.is_null() { None } else { Some(std::mem::transmute::<*mut c_void, $ty>(ptr)) }
                    }}
                }
                let init = symbol!(c"nvmlInit_v2", unsafe extern "C" fn() -> i32);
                let handle_by_uuid = symbol!(c"nvmlDeviceGetHandleByUUID", unsafe extern "C" fn(*const c_char, *mut Device) -> i32);
                let (Some(init), Some(handle_by_uuid)) = (init, handle_by_uuid) else {
                    libc::dlclose(lib); return None;
                };
                if init() != 0 { libc::dlclose(lib); return None; }
                Some(Self {
                    handle_by_uuid,
                    device_count: symbol!(c"nvmlDeviceGetCount_v2", unsafe extern "C" fn(*mut u32) -> i32),
                    handle_by_index: symbol!(c"nvmlDeviceGetHandleByIndex_v2", unsafe extern "C" fn(u32, *mut Device) -> i32),
                    device_uuid: symbol!(c"nvmlDeviceGetUUID", unsafe extern "C" fn(Device, *mut c_char, u32) -> i32),
                    utilization: symbol!(c"nvmlDeviceGetUtilizationRates", unsafe extern "C" fn(Device, *mut Utilization) -> i32),
                    encoder: symbol!(c"nvmlDeviceGetEncoderUtilization", unsafe extern "C" fn(Device, *mut u32, *mut u32) -> i32),
                    temperature: symbol!(c"nvmlDeviceGetTemperature", unsafe extern "C" fn(Device, u32, *mut u32) -> i32),
                    power: symbol!(c"nvmlDeviceGetPowerUsage", QueryU32),
                    memory: symbol!(c"nvmlDeviceGetMemoryInfo", unsafe extern "C" fn(Device, *mut Memory) -> i32),
                    name: symbol!(c"nvmlDeviceGetName", unsafe extern "C" fn(Device, *mut c_char, u32) -> i32),
                })
            }
        }).as_ref()
    }

    fn sample(&self, device: Device, name: &str) -> GpuSample {
        let mut s = GpuSample {
            sampled_at: Instant::now(), name: name.to_owned(),
            gpu_percent: None, memory_controller_percent: None, encoder_percent: None,
            temperature_c: None, power_mw: None, vram_percent: None, desktop_budget_percent: 100,
        };
        unsafe {
            if let Some(f) = self.utilization {
                let mut u = Utilization::default();
                if f(device, &mut u) == 0 {
                    s.gpu_percent = valid_percent(u.gpu);
                    s.memory_controller_percent = valid_percent(u.memory);
                }
            }
            if let Some(f) = self.encoder {
                let (mut usage, mut period) = (0, 0);
                if f(device, &mut usage, &mut period) == 0 { s.encoder_percent = valid_percent(usage); }
            }
            if let Some(f) = self.temperature {
                let mut t = 0;
                if f(device, 0, &mut t) == 0 && t <= 150 { s.temperature_c = Some(t); }
            }
            if let Some(f) = self.power {
                let mut p = 0;
                if f(device, &mut p) == 0 { s.power_mw = Some(p); }
            }
            if let Some(f) = self.memory {
                let mut m = Memory::default();
                if f(device, &mut m) == 0 && m.total > 0 && m.used <= m.total {
                    s.vram_percent = Some(((u128::from(m.used) * 100) / u128::from(m.total)) as u32);
                }
            }
        }
        s.sampled_at = Instant::now();
        s
    }
}

fn valid_percent(v: u32) -> Option<u32> { (v <= 100).then_some(v) }

pub(crate) fn nvml_uuid(uuid: [u8; 16]) -> String {
    let mut result = String::from("GPU-");
    for (i, b) in uuid.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) { result.push('-'); }
        use std::fmt::Write;
        let _ = write!(result, "{b:02x}");
    }
    result
}

pub(crate) fn parse_nvml_uuid(raw: &str) -> Option<[u8; 16]> {
    if !raw.is_ascii() || raw.len() != 40 { return None; }
    let hex: String = raw.strip_prefix("GPU-")?.chars().filter(|&c| c != '-').collect();
    if hex.len() != 32 { return None; }
    let mut out = [0u8; 16];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    (out != [0; 16] && nvml_uuid(out).eq_ignore_ascii_case(raw)).then_some(out)
}

#[derive(Debug, Clone)]
pub struct GpuSample {
    pub sampled_at: Instant,
    pub name: String,
    pub gpu_percent: Option<u32>,
    pub memory_controller_percent: Option<u32>,
    pub encoder_percent: Option<u32>,
    pub temperature_c: Option<u32>,
    pub power_mw: Option<u32>,
    pub vram_percent: Option<u32>,
    pub desktop_budget_percent: u32,
}

impl GpuSample {
    fn fresh(&self) -> bool { self.sampled_at.elapsed() < Duration::from_secs(3) }
    fn has_pressure_metric(&self) -> bool {
        self.gpu_percent.is_some() || self.memory_controller_percent.is_some()
            || self.encoder_percent.is_some() || self.temperature_c.is_some()
    }
}

struct Budget { percent: u32, busy: u8, healthy: u8 }
impl Default for Budget {
    fn default() -> Self { Self { percent: 100, busy: 0, healthy: 0 } }
}
impl Budget {
    fn sample(&mut self, s: &GpuSample, vr_active: bool) -> u32 {
        // These are software pacing heuristics, not hardware safety limits.
        // Reserve more rendering/encode headroom during VR without changing VR FPS.
        if !s.has_pressure_metric() { *self = Self::default(); return 100; }
        let hot = s.temperature_c.is_some_and(|v| v >= 87);
        let overloaded = s.gpu_percent.is_some_and(|v| v >= if vr_active { 85 } else { 94 })
            || s.memory_controller_percent.is_some_and(|v| v >= if vr_active { 82 } else { 94 })
            || s.encoder_percent.is_some_and(|v| v >= if vr_active { 80 } else { 92 })
            || s.temperature_c.is_some_and(|v| v >= 83);
        let healthy = s.gpu_percent.is_none_or(|v| v <= 74)
            && s.memory_controller_percent.is_none_or(|v| v <= 72)
            && s.encoder_percent.is_none_or(|v| v <= 68)
            && s.temperature_c.is_none_or(|v| v <= 78);
        if hot || overloaded {
            self.busy = self.busy.saturating_add(1);
            self.healthy = 0;
            if hot || self.busy >= 2 {
                self.percent = (self.percent * if hot { 70 } else { 85 } / 100).max(35);
                self.busy = 0;
            }
        } else if healthy {
            self.busy = 0;
            self.healthy = self.healthy.saturating_add(1);
            if self.healthy >= 5 {
                self.percent = (self.percent + 10).min(100);
                self.healthy = 0;
            }
        } else { self.busy = 0; self.healthy = 0; }
        self.percent
    }
}

// RAII: even a session dropped without normal teardown releases VR priority.
static VR_SESSIONS: AtomicUsize = AtomicUsize::new(0);
pub(crate) struct VrPriority;
impl VrPriority {
    pub(crate) fn acquire() -> Self { VR_SESSIONS.fetch_add(1, Ordering::Relaxed); Self }
}
impl Drop for VrPriority {
    fn drop(&mut self) { VR_SESSIONS.fetch_sub(1, Ordering::Relaxed); }
}
pub(crate) fn vr_active() -> bool { VR_SESSIONS.load(Ordering::Relaxed) != 0 }

pub(crate) struct Monitor { latest: Mutex<Option<GpuSample>> }
type Registry = HashMap<[u8; 16], Weak<Monitor>>;
fn registry() -> &'static Mutex<Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

static SOLE_NVIDIA_UNAVAILABLE: AtomicBool = AtomicBool::new(false);

fn sole_slot() -> &'static Mutex<Weak<Monitor>> {
    static SOLE: OnceLock<Mutex<Weak<Monitor>>> = OnceLock::new();
    SOLE.get_or_init(|| Mutex::new(Weak::new()))
}

impl Monitor {
    pub(crate) fn for_gpu(uuid: [u8; 16]) -> Option<Arc<Self>> {
        if std::env::var_os("PICO_DESKTOP_NVML").is_some_and(|v| v == "0") { return None; }
        let mut devices = registry().lock().ok()?;
        devices.retain(|_, monitor| monitor.strong_count() > 0);
        if let Some(existing) = devices.get(&uuid).and_then(Weak::upgrade) { return Some(existing); }
        let monitor = Arc::new(Self { latest: Mutex::new(None) });
        let weak = Arc::downgrade(&monitor);
        std::thread::Builder::new().name("pico-nvml".into()).spawn(move || {
            // All NVML initialization and calls happen here, outside media threads.
            let Some(api) = Api::get() else { return; };
            let Ok(uuid) = CString::new(nvml_uuid(uuid)) else { return; };
            let mut device: Device = std::ptr::null_mut();
            if unsafe { (api.handle_by_uuid)(uuid.as_ptr(), &mut device) } != 0 || device.is_null() {
                tracing::debug!("{}", crate::i18n::tr("NVML has no device matching Vulkan UUID; local pacing remains active", "NVML 未找到与 Vulkan UUID 匹配的设备，继续使用本地帧率控制"));
                return;
            }
            let mut buf = [0u8; 128];
            let name = if api.name.is_some_and(|f| unsafe { f(device, buf.as_mut_ptr().cast(), buf.len() as u32) } == 0) {
                let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
                String::from_utf8_lossy(&buf[..len]).into_owned()
            } else { String::new() };
            let mut budget = Budget::default();
            loop {
                let Some(monitor) = weak.upgrade() else { break; };
                let mut sample = api.sample(device, &name);
                sample.desktop_budget_percent = budget.sample(&sample, VR_SESSIONS.load(Ordering::Relaxed) != 0);
                if let Ok(mut slot) = monitor.latest.lock() { *slot = Some(sample); }
                drop(monitor);
                std::thread::sleep(Duration::from_secs(1));
            }
        }).ok()?;
        devices.insert(uuid, Arc::downgrade(&monitor));
        Some(monitor)
    }

    /// Start or reuse a monitor when the host has exactly one NVIDIA GPU.
    /// Used by VR streaming (which encodes inside SteamVR rather than a local
    /// native desktop worker) without guessing on multi-NVIDIA systems.
    /// Loads and initializes NVML on the sampling thread so callers never block.
    pub(crate) fn for_sole_nvidia_gpu() -> Option<Arc<Self>> {
        if std::env::var_os("PICO_DESKTOP_NVML").is_some_and(|v| v == "0") { return None; }
        if SOLE_NVIDIA_UNAVAILABLE.load(Ordering::Relaxed) { return None; }
        let mut sole = sole_slot().lock().ok()?;
        if let Some(existing) = sole.upgrade() { return Some(existing); }
        let monitor = Arc::new(Self { latest: Mutex::new(None) });
        let weak = Arc::downgrade(&monitor);
        std::thread::Builder::new().name("pico-nvml".into()).spawn(move || {
            let Some(api) = Api::get() else {
                SOLE_NVIDIA_UNAVAILABLE.store(true, Ordering::Relaxed);
                return;
            };
            let (Some(count_fn), Some(by_index_fn), Some(uuid_fn)) =
                (api.device_count, api.handle_by_index, api.device_uuid)
            else {
                SOLE_NVIDIA_UNAVAILABLE.store(true, Ordering::Relaxed);
                return;
            };
            let mut count = 0u32;
            if unsafe { count_fn(&mut count) } != 0 || count != 1 {
                SOLE_NVIDIA_UNAVAILABLE.store(true, Ordering::Relaxed);
                return;
            }
            let mut device: Device = std::ptr::null_mut();
            if unsafe { by_index_fn(0, &mut device) } != 0 || device.is_null() { return; }
            let mut buf = [0u8; 96];
            if unsafe { uuid_fn(device, buf.as_mut_ptr().cast(), buf.len() as u32) } != 0 { return; }
            let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            let Some(uuid) = std::str::from_utf8(&buf[..len]).ok().and_then(parse_nvml_uuid) else { return; };
            let mut name_buf = [0u8; 128];
            let name = if api.name.is_some_and(|f| unsafe { f(device, name_buf.as_mut_ptr().cast(), name_buf.len() as u32) } == 0) {
                let len = name_buf.iter().position(|&b| b == 0).unwrap_or(name_buf.len());
                String::from_utf8_lossy(&name_buf[..len]).into_owned()
            } else { String::new() };
            let mut budget = Budget::default();
            loop {
                let Some(monitor) = weak.upgrade() else { break; };
                let owns = if let Ok(mut devices) = registry().lock() {
                    devices.retain(|_, m| m.strong_count() > 0);
                    match devices.get(&uuid).and_then(Weak::upgrade) {
                        None => {
                            devices.insert(uuid, weak.clone());
                            true
                        }
                        Some(existing) => Arc::ptr_eq(&existing, &monitor),
                    }
                } else {
                    false
                };
                if owns {
                    let mut sample = api.sample(device, &name);
                    sample.desktop_budget_percent = budget.sample(&sample, VR_SESSIONS.load(Ordering::Relaxed) != 0);
                    if let Ok(mut slot) = monitor.latest.lock() { *slot = Some(sample); }
                }
                drop(monitor);
                std::thread::sleep(Duration::from_secs(1));
            }
        }).ok()?;
        *sole = Arc::downgrade(&monitor);
        Some(monitor)
    }

    fn snapshot(&self) -> Option<GpuSample> {
        self.latest.try_lock().ok()?.as_ref().filter(|s| s.fresh()).cloned()
    }
    pub(crate) fn budget_percent(&self) -> u32 {
        self.snapshot().map_or(100, |s| s.desktop_budget_percent)
    }
}

/// Only report device-wide telemetry when the active native desktop workers
/// use one unambiguous GPU. Never pick an arbitrary GPU on a hybrid system.
pub(crate) fn latest_unique() -> Option<GpuSample> {
    let devices = registry().try_lock().ok()?;
    let mut active = devices.values().filter_map(Weak::upgrade);
    let monitor = active.next()?;
    if active.next().is_some() { return None; }
    monitor.snapshot()
}

pub(crate) fn desktop_fps_cap(requested: u32, percent: u32) -> u32 {
    let requested = requested.clamp(1, crate::refresh_rate::MAX_DESKTOP_FPS);
    (requested * percent.clamp(35, 100) / 100).max(requested.min(30)).min(requested)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample(gpu: Option<u32>, enc: Option<u32>, temp: Option<u32>) -> GpuSample {
        GpuSample { sampled_at: Instant::now(), name: String::new(), gpu_percent: gpu,
            memory_controller_percent: None, encoder_percent: enc, temperature_c: temp,
            power_mw: None, vram_percent: None, desktop_budget_percent: 100 }
    }
    #[test]
    fn uuid_matches_nvml_format() {
        let bytes = [0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15];
        let s = nvml_uuid(bytes);
        assert_eq!(s, "GPU-00010203-0405-0607-0809-0a0b0c0d0e0f");
        assert_eq!(parse_nvml_uuid(&s), Some(bytes));
        assert_eq!(parse_nvml_uuid("GPU-5d1c41e4-618d-d7d1-eb3a-5045544c85f6"), Some([0x5d,0x1c,0x41,0xe4,0x61,0x8d,0xd7,0xd1,0xeb,0x3a,0x50,0x45,0x54,0x4c,0x85,0xf6]));
        assert_eq!(parse_nvml_uuid("MIG-00010203-0405-0607-0809-0a0b0c0d0e0f"), None);
        assert_eq!(parse_nvml_uuid("GPU-short"), None);
        assert_eq!(parse_nvml_uuid("GPU-00000000-0000-0000-0000-000000000000"), None);
        assert_eq!(parse_nvml_uuid("GPU-0001020-30405-0607-0809-0a0b0c0d0e0f"), None);
        assert_eq!(parse_nvml_uuid("GPU-00010203-0405-0607-0809-0a0b0c0d0eé"), None);
    }
    #[test]
    fn vr_reserves_headroom_and_recovers_slowly() {
        let mut b = Budget::default();
        let load = sample(Some(87), Some(82), Some(75));
        assert_eq!(b.sample(&load, false), 100);
        assert_eq!(b.sample(&load, false), 100);
        assert_eq!(b.sample(&load, true), 100);
        assert_eq!(b.sample(&load, true), 85);
        let healthy = sample(Some(50), Some(50), Some(65));
        for _ in 0..4 { assert_eq!(b.sample(&healthy, true), 85); }
        assert_eq!(b.sample(&healthy, true), 95);
        assert_eq!(desktop_fps_cap(90, 35), 31);
        assert_eq!(desktop_fps_cap(24, 35), 24);
    }
    #[test]
    fn thermal_pressure_and_unavailable_data_fail_open() {
        let mut b = Budget::default();
        let hot = sample(None, None, Some(88));
        assert_eq!(b.sample(&hot, false), 70);
        for _ in 0..10 { b.sample(&hot, false); }
        assert_eq!(b.percent, 35);
        assert_eq!(b.sample(&sample(None, None, None), false), 100);
        assert_eq!(valid_percent(0), Some(0));
        assert_eq!(valid_percent(101), None);
    }
}
