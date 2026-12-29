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
        Self {
            cuda_sched: CudaSchedMode::Blocking,
            nvenc_io_streams: true,
            cross_gpu_dmabuf: CrossGpuDmabufMode::Auto,
            desktop_fp16_shader: true,
            nvenc_timeline_sync: true,
            desktop_gpu_adaptive: true,
            desktop_dynamic_refresh: true,
            qsv_pipeline: true,
            vkraw_async: false,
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
    }

    #[test]
    fn partial_json_falls_back_to_balanced_defaults() {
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
