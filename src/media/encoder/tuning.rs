//! User-configurable power-saving vs performance tuning toggles for native desktop
//! and encoder backends. Matching `PICO_*` environment variables always take precedence
//! over saved GUI settings.

use serde::{Deserialize, Serialize};

/// CUDA driver context scheduling policy for native desktop NVENC workers.
/// Does not affect SteamVR stereo sessions.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CudaSchedMode {
    /// `CU_CTX_SCHED_BLOCKING_SYNC` (4): sleeps instead of busy-polling.
    #[default]
    Blocking,
    /// `CU_CTX_SCHED_AUTO` (0): CUDA driver heuristic (spins on multi-core hosts).
    Auto,
    /// `CU_CTX_SCHED_SPIN` (1): lowest-latency busy spin, highest CPU usage.
    Spin,
    /// `CU_CTX_SCHED_YIELD` (2): yields thread slice while polling.
    Yield,
}

impl CudaSchedMode {
    pub fn as_ctx_flag(self) -> i32 {
        match self {
            Self::Auto => 0,
            Self::Spin => 1,
            Self::Yield => 2,
            Self::Blocking => 4,
        }
    }

    pub fn from_env_str(s: &str) -> Option<Self> {
        match s.trim() {
            "blocking" => Some(Self::Blocking),
            "auto" => Some(Self::Auto),
            "spin" => Some(Self::Spin),
            "yield" => Some(Self::Yield),
            _ => None,
        }
    }
}

/// Conversion path for linear cross-GPU DMA-BUFs (e.g. Intel iGPU -> NVIDIA NVENC).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CrossGpuDmabufMode {
    /// Auto: Ada PTX on cross-GPU linear DMA-BUF (lower GPU power/PCIe), Vulkan on same-GPU.
    #[default]
    Auto,
    /// Force Ada SM 8.9 PTX CPU-mmap path when eligible (lower GPU power & PCIe traffic).
    AdaPtx,
    /// Force Vulkan DMA-BUF import (lowest CPU usage, higher GPU power & PCIe traffic).
    Vulkan,
}

/// Desktop NVENC preset/AQ policy.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NvencQualityMode {
    /// P2 + quarter-res 2-pass + Spatial/Temporal AQ on single <=60 Hz <=2560x1600 streams; P1 otherwise.
    #[default]
    Auto,
    /// Always prefer P1 single-pass (lowest power & encode latency).
    Speed,
    /// Always prefer P2 + quarter-res 2-pass + Spatial/Temporal AQ.
    Quality,
}

/// Intel oneVPL async pipeline queue depth.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VplAsyncDepth {
    /// Single frame in flight (lowest single-frame latency).
    One,
    /// Two frames overlapped (higher sustained throughput).
    #[default]
    Two,
}

impl VplAsyncDepth {
    pub const fn as_u32(self) -> u32 {
        match self {
            Self::One => 1,
            Self::Two => 2,
        }
    }
}

/// SteamVR driver `vr-perf-profile` preset (takes effect on next SteamVR startup).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VrPerfProfile {
    /// Serial legacy pipeline (no fused NV12 or async NVENC overlap).
    Legacy,
    /// Overlapped capture + NVENC (`fused` + `async` + `lut` + `specialize` + `autotune`).
    #[default]
    Balanced,
    /// Balanced plus nonblocking encode and deferred capture (lowest VR motion-to-photon latency).
    Latency,
}

impl VrPerfProfile {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::Balanced => "balanced",
            Self::Latency => "latency",
        }
    }

    pub fn from_env_str(s: &str) -> Option<Self> {
        match s.trim() {
            "legacy" => Some(Self::Legacy),
            "balanced" => Some(Self::Balanced),
            "latency" => Some(Self::Latency),
            _ => None,
        }
    }
}

/// Linux `SO_BUSY_POLL` target duration for TCP media sockets.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TcpBusyPollMode {
    /// Disable busy polling (0 us; lowest idle CPU).
    Off,
    /// Adaptive 50 us busy polling while media is active.
    #[default]
    Balanced,
    /// Adaptive 100 us busy polling while media is active (lowest receive jitter).
    Aggressive,
}

impl TcpBusyPollMode {
    pub const fn as_us(self) -> u16 {
        match self {
            Self::Off => 0,
            Self::Balanced => 50,
            Self::Aggressive => 100,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuningPreset {
    PowerSaving,
    Balanced,
    Performance,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PerformanceTuning {
    pub cuda_sched: CudaSchedMode,
    pub nvenc_io_streams: bool,
    pub cross_gpu_dmabuf: CrossGpuDmabufMode,
    pub desktop_fp16_shader: bool,
    pub nvenc_timeline_sync: bool,
    pub desktop_gpu_adaptive: bool,
    pub desktop_dynamic_refresh: bool,
    pub qsv_pipeline: bool,
    pub vkraw_async: bool,
    pub nvenc_quality: NvencQualityMode,
    pub intra_refresh: bool,
    pub desktop_partial_damage: bool,
    pub desktop_ext_capture: bool,
    pub desktop_damage_tracking: bool,
    pub precise_frame_wait: bool,
    pub intel_tiled_dmabuf: bool,
    pub vpl_async_depth: VplAsyncDepth,
    pub vaapi_low_power: bool,
    pub vr_perf_profile: VrPerfProfile,
    pub pin_pcores: bool,
    pub rt_priority: bool,
    pub tcp_busy_poll: TcpBusyPollMode,
    pub desktop_low_buffer: bool,
}

impl Default for PerformanceTuning {
    fn default() -> Self {
        Self::balanced()
    }
}

fn env_bool_override(name: &str) -> Option<bool> {
    let val = std::env::var(name).ok()?;
    match val.trim() {
        "0" | "false" | "off" => Some(false),
        "1" | "true" | "on" => Some(true),
        _ => None,
    }
}

impl PerformanceTuning {
    pub const fn balanced() -> Self {
        use crate::defaults;
        Self {
            cuda_sched: defaults::NVENC_CUDA_SCHED,
            nvenc_io_streams: defaults::NVENC_IO_STREAMS,
            cross_gpu_dmabuf: defaults::CROSS_GPU_DMABUF,
            desktop_fp16_shader: defaults::NVENC_FP16_SHADER,
            nvenc_timeline_sync: defaults::NVENC_TIMELINE_SYNC,
            desktop_gpu_adaptive: defaults::DESKTOP_GPU_ADAPTIVE,
            desktop_dynamic_refresh: defaults::DESKTOP_DYNAMIC_REFRESH,
            qsv_pipeline: defaults::QSV_PIPELINE,
            vkraw_async: defaults::VKRAW_ASYNC,
            nvenc_quality: defaults::NVENC_QUALITY,
            intra_refresh: defaults::INTRA_REFRESH,
            desktop_partial_damage: true,
            desktop_ext_capture: true,
            desktop_damage_tracking: defaults::DESKTOP_DAMAGE_TRACKING,
            precise_frame_wait: defaults::PRECISE_FRAME_WAIT,
            intel_tiled_dmabuf: defaults::QSV_TILED_DMABUF,
            vpl_async_depth: defaults::VPL_ASYNC_DEPTH,
            vaapi_low_power: defaults::VAAPI_LOW_POWER,
            vr_perf_profile: defaults::VR_PERF_PROFILE,
            pin_pcores: defaults::PIN_PCORES,
            rt_priority: defaults::RT_PRIORITY,
            tcp_busy_poll: defaults::TCP_BUSY_POLL,
            desktop_low_buffer: defaults::DESKTOP_LOW_BUFFER,
        }
    }

    pub const fn power_saving() -> Self {
        Self {
            cuda_sched: CudaSchedMode::Blocking,
            nvenc_io_streams: true,
            cross_gpu_dmabuf: CrossGpuDmabufMode::AdaPtx,
            desktop_fp16_shader: true,
            nvenc_timeline_sync: true,
            desktop_gpu_adaptive: true,
            desktop_dynamic_refresh: true,
            qsv_pipeline: true,
            vkraw_async: false,
            nvenc_quality: NvencQualityMode::Speed,
            intra_refresh: true,
            desktop_partial_damage: true,
            desktop_ext_capture: true,
            desktop_damage_tracking: true,
            precise_frame_wait: false,
            intel_tiled_dmabuf: true,
            vpl_async_depth: VplAsyncDepth::Two,
            vaapi_low_power: true,
            vr_perf_profile: VrPerfProfile::Balanced,
            pin_pcores: false,
            rt_priority: false,
            tcp_busy_poll: TcpBusyPollMode::Off,
            desktop_low_buffer: true,
        }
    }

    pub const fn performance() -> Self {
        Self {
            // Blocking measured highest on 3-display desktop streaming (304 FPS @ 26% CPU);
            // Auto/Spin remain selectable individually for extreme single-stream synthetic pacing.
            cuda_sched: CudaSchedMode::Blocking,
            nvenc_io_streams: true,
            cross_gpu_dmabuf: CrossGpuDmabufMode::Vulkan,
            desktop_fp16_shader: true,
            nvenc_timeline_sync: true,
            desktop_gpu_adaptive: false,
            desktop_dynamic_refresh: false,
            qsv_pipeline: true,
            vkraw_async: true,
            nvenc_quality: NvencQualityMode::Speed,
            intra_refresh: true,
            desktop_partial_damage: true,
            desktop_ext_capture: true,
            desktop_damage_tracking: true,
            precise_frame_wait: true,
            intel_tiled_dmabuf: true,
            vpl_async_depth: VplAsyncDepth::Two,
            vaapi_low_power: true,
            vr_perf_profile: VrPerfProfile::Latency,
            pin_pcores: true,
            rt_priority: true,
            tcp_busy_poll: TcpBusyPollMode::Aggressive,
            desktop_low_buffer: true,
        }
    }

    pub fn matched_preset(self) -> Option<TuningPreset> {
        if self == Self::power_saving() {
            Some(TuningPreset::PowerSaving)
        } else if self == Self::balanced() {
            Some(TuningPreset::Balanced)
        } else if self == Self::performance() {
            Some(TuningPreset::Performance)
        } else {
            None
        }
    }

    pub fn effective_cuda_sched(self) -> CudaSchedMode {
        std::env::var("PICO_DESKTOP_CUDA_SCHED")
            .ok()
            .and_then(|v| CudaSchedMode::from_env_str(&v))
            .unwrap_or(self.cuda_sched)
    }

    pub fn effective_nvenc_io_streams(self) -> bool {
        env_bool_override("PICO_NVENC_IO_STREAMS").unwrap_or(self.nvenc_io_streams)
    }

    pub fn effective_ada_dmabuf(self, same_gpu_capture: bool) -> bool {
        if let Some(v) = env_bool_override("PICO_NVENC_ADA_DMABUF") {
            return v;
        }
        match self.cross_gpu_dmabuf {
            CrossGpuDmabufMode::Auto => !same_gpu_capture,
            CrossGpuDmabufMode::AdaPtx => true,
            CrossGpuDmabufMode::Vulkan => false,
        }
    }

    pub fn effective_fp16_shader(self) -> bool {
        env_bool_override("PICO_DESKTOP_FP16_SHADER").unwrap_or(self.desktop_fp16_shader)
    }

    pub fn effective_nvenc_timeline_sync(self) -> bool {
        env_bool_override("PICO_DESKTOP_NVENC_TIMELINE").unwrap_or(self.nvenc_timeline_sync)
    }

    pub fn effective_gpu_adaptive(self) -> bool {
        env_bool_override("PICO_DESKTOP_GPU_ADAPTIVE").unwrap_or(self.desktop_gpu_adaptive)
    }

    pub fn effective_dynamic_refresh(self) -> bool {
        env_bool_override("PICO_DESKTOP_DYNAMIC_REFRESH").unwrap_or(self.desktop_dynamic_refresh)
    }

    pub fn effective_qsv_pipeline(self) -> bool {
        env_bool_override("PICO_QSV_PIPELINE").unwrap_or(self.qsv_pipeline)
    }

    pub fn effective_vkraw_async(self) -> bool {
        env_bool_override("PICO_VKRAW_ASYNC").unwrap_or(self.vkraw_async)
    }

    pub fn effective_intra_refresh(self) -> bool {
        env_bool_override("PICO_INTRA_REFRESH").unwrap_or(self.intra_refresh)
    }

    pub fn effective_partial_damage(self) -> bool {
        env_bool_override("PICO_DESKTOP_PARTIAL_DAMAGE").unwrap_or(self.desktop_partial_damage)
    }

    pub fn effective_damage_tracking(self) -> bool {
        env_bool_override("PICO_DESKTOP_DAMAGE").unwrap_or(self.desktop_damage_tracking)
    }

    pub fn effective_precise_frame_wait(self) -> bool {
        env_bool_override("PICO_DESKTOP_PRECISE_WAIT").unwrap_or(self.precise_frame_wait)
    }

    pub fn effective_intel_tiled_dmabuf(self) -> bool {
        env_bool_override("PICO_QSV_TILED").unwrap_or(self.intel_tiled_dmabuf)
    }

    pub fn effective_vpl_async_depth(self) -> u32 {
        std::env::var("PICO_VPL_ASYNC_DEPTH")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .map(|d| d.clamp(1, 2))
            .unwrap_or_else(|| self.vpl_async_depth.as_u32())
    }

    pub fn effective_vaapi_low_power(self) -> bool {
        env_bool_override("PICO_VAAPI_LOW_POWER").unwrap_or(self.vaapi_low_power)
    }

    pub fn effective_vr_perf_profile(self) -> VrPerfProfile {
        std::env::var("PICO_VR_PERF_PROFILE")
            .ok()
            .and_then(|v| VrPerfProfile::from_env_str(&v))
            .unwrap_or(self.vr_perf_profile)
    }

    pub fn effective_pin_pcores(self) -> bool {
        env_bool_override("PICO_PIN_PCORES").unwrap_or(self.pin_pcores)
    }

    pub fn effective_rt_priority(self) -> bool {
        env_bool_override("PICO_RT_PRIORITY").unwrap_or(self.rt_priority)
    }

    pub fn effective_tcp_busy_poll_us(self) -> u16 {
        std::env::var("PICO_TCP_BUSY_POLL_US")
            .ok()
            .and_then(|v| v.trim().parse::<u16>().ok())
            .unwrap_or_else(|| self.tcp_busy_poll.as_us())
    }

    pub fn effective_desktop_low_buffer(self) -> bool {
        env_bool_override("PICO_DESKTOP_LOW_BUFFER").unwrap_or(self.desktop_low_buffer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_match_and_round_trip() {
        for (preset, val) in [
            (TuningPreset::PowerSaving, PerformanceTuning::power_saving()),
            (TuningPreset::Balanced, PerformanceTuning::balanced()),
            (TuningPreset::Performance, PerformanceTuning::performance()),
        ] {
            assert_eq!(val.matched_preset(), Some(preset));
            let json = serde_json::to_string(&val).unwrap();
            assert_eq!(serde_json::from_str::<PerformanceTuning>(&json).unwrap(), val);
        }
        let custom = PerformanceTuning {
            cuda_sched: CudaSchedMode::Spin,
            ..Default::default()
        };
        assert_eq!(custom.matched_preset(), None);
        assert_eq!(CudaSchedMode::Blocking.as_ctx_flag(), 4);
        assert_eq!(CudaSchedMode::Auto.as_ctx_flag(), 0);
        assert_eq!(CudaSchedMode::Spin.as_ctx_flag(), 1);
        assert_eq!(CudaSchedMode::Yield.as_ctx_flag(), 2);
        assert_eq!(VplAsyncDepth::One.as_u32(), 1);
        assert_eq!(VplAsyncDepth::Two.as_u32(), 2);
        assert_eq!(VrPerfProfile::Legacy.as_str(), "legacy");
        assert_eq!(VrPerfProfile::Balanced.as_str(), "balanced");
        assert_eq!(VrPerfProfile::Latency.as_str(), "latency");
        assert_eq!(VrPerfProfile::from_env_str(" latency "), Some(VrPerfProfile::Latency));
        assert_eq!(VrPerfProfile::from_env_str("invalid"), None);
        assert_eq!(TcpBusyPollMode::Off.as_us(), 0);
        assert_eq!(TcpBusyPollMode::Balanced.as_us(), 50);
        assert_eq!(TcpBusyPollMode::Aggressive.as_us(), 100);
    }

    #[test]
    fn partial_and_legacy_json_fall_back_to_balanced_defaults() {
        let empty: PerformanceTuning = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, PerformanceTuning::balanced());

        let legacy: PerformanceTuning = serde_json::from_str(
            r#"{
                "cuda_sched": "blocking",
                "nvenc_io_streams": true,
                "cross_gpu_dmabuf": "vulkan",
                "desktop_fp16_shader": true,
                "nvenc_timeline_sync": true,
                "desktop_gpu_adaptive": false,
                "desktop_dynamic_refresh": false,
                "qsv_pipeline": true,
                "vkraw_async": true
            }"#,
        )
        .unwrap();
        assert!(legacy.vkraw_async);
        assert_eq!(legacy.cross_gpu_dmabuf, CrossGpuDmabufMode::Vulkan);
        assert_eq!(legacy.nvenc_quality, NvencQualityMode::Auto);
        assert!(legacy.intra_refresh);
        assert!(legacy.desktop_partial_damage);
        assert!(legacy.desktop_ext_capture);
        assert!(legacy.desktop_damage_tracking);
        assert!(legacy.precise_frame_wait);
        assert!(legacy.intel_tiled_dmabuf);
        assert_eq!(legacy.vpl_async_depth, VplAsyncDepth::Two);
        assert!(legacy.vaapi_low_power);
        assert_eq!(legacy.vr_perf_profile, VrPerfProfile::Balanced);
        assert!(legacy.pin_pcores);
        assert!(legacy.rt_priority);
        assert_eq!(legacy.tcp_busy_poll, TcpBusyPollMode::Balanced);
        assert!(legacy.desktop_low_buffer);

        let parsed: PerformanceTuning = serde_json::from_str(r#"{"vkraw_async": true}"#).unwrap();
        assert!(parsed.vkraw_async);
        assert_eq!(parsed.cuda_sched, CudaSchedMode::Blocking);
        assert!(parsed.nvenc_io_streams);
        assert_eq!(parsed.cross_gpu_dmabuf, CrossGpuDmabufMode::Auto);
        assert!(parsed.desktop_fp16_shader);
        assert!(parsed.nvenc_timeline_sync);
        assert!(parsed.desktop_gpu_adaptive);
        assert!(parsed.desktop_dynamic_refresh);
        assert!(parsed.qsv_pipeline);
    }

    #[test]
    fn effective_helpers_reflect_struct_fields_when_env_unset() {
        let p = PerformanceTuning::power_saving();
        if std::env::var_os("PICO_INTRA_REFRESH").is_none() {
            assert!(p.effective_intra_refresh());
        }
        if std::env::var_os("PICO_DESKTOP_DAMAGE").is_none() {
            assert!(p.effective_damage_tracking());
        }
        if std::env::var_os("PICO_DESKTOP_PRECISE_WAIT").is_none() {
            assert!(!p.effective_precise_frame_wait());
        }
        if std::env::var_os("PICO_QSV_TILED").is_none() {
            assert!(p.effective_intel_tiled_dmabuf());
        }
        if std::env::var_os("PICO_VPL_ASYNC_DEPTH").is_none() {
            assert_eq!(p.effective_vpl_async_depth(), 2);
        }
        if std::env::var_os("PICO_VAAPI_LOW_POWER").is_none() {
            assert!(p.effective_vaapi_low_power());
        }
        if std::env::var_os("PICO_VR_PERF_PROFILE").is_none() {
            assert_eq!(p.effective_vr_perf_profile(), VrPerfProfile::Balanced);
            assert_eq!(
                PerformanceTuning::performance().effective_vr_perf_profile(),
                VrPerfProfile::Latency
            );
        }
        if std::env::var_os("PICO_PIN_PCORES").is_none() {
            assert!(!p.effective_pin_pcores());
        }
        if std::env::var_os("PICO_RT_PRIORITY").is_none() {
            assert!(!p.effective_rt_priority());
        }
        if std::env::var_os("PICO_TCP_BUSY_POLL_US").is_none() {
            assert_eq!(p.effective_tcp_busy_poll_us(), 0);
            assert_eq!(PerformanceTuning::balanced().effective_tcp_busy_poll_us(), 50);
            assert_eq!(PerformanceTuning::performance().effective_tcp_busy_poll_us(), 100);
        }
        if std::env::var_os("PICO_DESKTOP_LOW_BUFFER").is_none() {
            assert!(p.effective_desktop_low_buffer());
        }
    }

    #[test]
    fn cross_gpu_dmabuf_mode_respects_same_gpu_flag() {
        if std::env::var_os("PICO_NVENC_ADA_DMABUF").is_none() {
            let mut t = PerformanceTuning::balanced();
            assert!(t.effective_ada_dmabuf(false));
            assert!(!t.effective_ada_dmabuf(true));
            t.cross_gpu_dmabuf = CrossGpuDmabufMode::Vulkan;
            assert!(!t.effective_ada_dmabuf(false));
            t.cross_gpu_dmabuf = CrossGpuDmabufMode::AdaPtx;
            assert!(t.effective_ada_dmabuf(true));
        }
    }
}
