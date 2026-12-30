//! Single-source-of-truth local host tuning defaults.
//!
//! Edit this file to inspect or customize default encoder, capture, scheduling,
//! and transport settings for this machine. `build.rs` forwards the C-consumed
//! constants (`VKVIDEO_*`, `VPL_*`, `VAAPI_*`, `QSV_*`) as `-DPICO_DEFAULT_*`
//! compiler definitions so Rust and native C backends stay in lockstep.
//!
//! Matching `PICO_*` environment variables always take precedence at runtime.
//!
//! Reference measurements on Intel i7-13700H (UHD 770) + NVIDIA RTX 4070m (1080p):
//! - Vulkan Video `tune=ll` vs `ull`: ~1.6-2.5x throughput (H.264 464->876 FPS,
//!   HEVC 522->907 FPS, P010 517->927 FPS, `vkraw async` 555->1029 FPS, AV1 526->868 FPS).
//! - Intel capped VBR vs CBR: eliminates ~18-20 Mbps static/simple-frame zero-byte padding
//!   (269x-482x smaller blank streams) and raises oneVPL `depth=2` 674->822 FPS (+22%),
//!   VR NV12 171->197 stereo FPS (+15%), VA-API HEVC 10-bit 360->405 FPS (+13%).

use crate::media::encoder::{
    CrossGpuDmabufMode, CudaSchedMode, NvencQualityMode, TcpBusyPollMode, VplAsyncDepth,
    VrPerfProfile,
};

// ---------------------------------------------------------------------------
// Vulkan Video (`src/desktop/native_vk_raw`, `src/desktop/native_vulkan_video`)
// ---------------------------------------------------------------------------

/// Vulkan Video tuning mode: `"ll"` | `"ull"` | `"hq"` | `"default"`.
/// Override: `PICO_VKVIDEO_TUNE`.
pub const VKVIDEO_TUNE: &str = "ll";

/// FFmpeg Vulkan Video `async_depth` (`1..=4`). Keep `1` for minimal latency;
/// `2` increases throughput (e.g. AV1 868->1008 FPS) at +1 frame pipeline buffering.
/// Override: `PICO_VKVIDEO_ASYNC_DEPTH`.
pub const VKVIDEO_ASYNC_DEPTH: u32 = 1;

/// Raw `VK_KHR_video_encode` 1-frame Compute||Encode overlap (`false` = zero-frame latency).
/// Override: `PICO_VKRAW_ASYNC=0|1`.
pub const VKRAW_ASYNC: bool = false;

/// Use direct Vulkan compute shader for DMA-BUF -> NV12/P010 before FFmpeg Vulkan Video.
/// Override: `PICO_VKVIDEO_DIRECT_COMPUTE=0|1`.
pub const VKVIDEO_DIRECT_COMPUTE: bool = true;

// ---------------------------------------------------------------------------
// Intel oneVPL / VA-API / QSV (`native_vpl`, `native_vaapi`, `native_qsv`)
// ---------------------------------------------------------------------------

/// Intel oneVPL rate control: `"vbr"` (capped `MaxKbps == TargetKbps`, `LowDelayBRC=OFF`)
/// or `"cbr"`. Override: `PICO_VPL_RC_MODE`.
pub const VPL_RC_MODE: &str = "vbr";

/// Intel oneVPL async pipeline queue depth (`One` or `Two`).
/// Override: `PICO_VPL_ASYNC_DEPTH=1|2`.
pub const VPL_ASYNC_DEPTH: VplAsyncDepth = VplAsyncDepth::Two;

/// Intel VA-API rate control: `"VBR"` (capped) or `"CBR"`.
/// Override: `PICO_VAAPI_RC_MODE`.
pub const VAAPI_RC_MODE: &str = "VBR";

/// Intel VA-API `compression_level` (`1..=7`, iHD `7` = fastest TU7).
/// Override: `PICO_VAAPI_COMPRESSION_LEVEL`.
pub const VAAPI_COMPRESSION_LEVEL: i32 = 7;

/// Intel VA-API `async_depth` (`1..=4`). Keep `1` for minimal latency; `2` boosts throughput.
/// Override: `PICO_VAAPI_ASYNC_DEPTH`.
pub const VAAPI_ASYNC_DEPTH: u32 = 1;

/// Use Intel VDENC `low_power=1` entrypoint for VA-API.
/// Override: `PICO_VAAPI_LOW_POWER=0|1`.
pub const VAAPI_LOW_POWER: bool = true;

/// Intel QSV rate control: `"vbr"` (triggers capped VBR via `rc_max_rate = bit_rate + 1000`)
/// or `"cbr"`. Override: `PICO_QSV_RC_MODE`.
pub const QSV_RC_MODE: &str = "vbr";

/// Intel QSV `async_depth` (`1..=4`). Keep `1` for minimal latency.
/// Override: `PICO_QSV_ASYNC_DEPTH`.
pub const QSV_ASYNC_DEPTH: u32 = 1;

/// Use Intel VDENC `low_power=1` entrypoint for QSV.
/// Override: `PICO_QSV_LOW_POWER=0|1`.
pub const QSV_LOW_POWER: bool = true;

/// Negotiate Intel tiled DMA-BUF modifiers on same-GPU screencopy.
/// Override: `PICO_QSV_TILED=0|1`.
pub const QSV_TILED_DMABUF: bool = true;

/// Enable overlapped QSV VPP/encode pipeline.
/// Override: `PICO_QSV_PIPELINE=0|1`.
pub const QSV_PIPELINE: bool = true;

// ---------------------------------------------------------------------------
// NVIDIA NVENC Desktop (`src/desktop/native_desktop`, `native_nvenc.cpp`)
// ---------------------------------------------------------------------------

/// CUDA context scheduling policy for desktop NVENC (`Blocking` sleeps instead of spinning).
/// Override: `PICO_DESKTOP_CUDA_SCHED=blocking|auto|spin|yield`.
pub const NVENC_CUDA_SCHED: CudaSchedMode = CudaSchedMode::Blocking;

/// Bind separate CUDA IO streams (`nvEncSetIOCudaStreams`) for async GPU staging.
/// Override: `PICO_NVENC_IO_STREAMS=0|1`.
pub const NVENC_IO_STREAMS: bool = true;

/// Desktop NVENC preset/AQ policy (`Auto`: P2+AQ on single <=60 Hz <=2560x1600, P1 otherwise).
/// Override: `PICO_DESKTOP_NVENC_PRESET` / `PICO_DESKTOP_NVENC_AQ`.
pub const NVENC_QUALITY: NvencQualityMode = NvencQualityMode::Auto;

/// Vulkan<->CUDA timeline semaphore sync for zero-CPU-wait handoff.
/// Override: `PICO_DESKTOP_NVENC_TIMELINE=0|1`.
pub const NVENC_TIMELINE_SYNC: bool = true;

/// Use FP16 variant of desktop `bgra_to_nv12.comp` when supported.
/// Override: `PICO_DESKTOP_FP16_SHADER=0|1`.
pub const NVENC_FP16_SHADER: bool = true;

/// Linear cross-GPU DMA-BUF conversion policy (`Auto`: Ada PTX cross-GPU, Vulkan same-GPU).
/// Override: `PICO_NVENC_ADA_DMABUF=0|1`.
pub const CROSS_GPU_DMABUF: CrossGpuDmabufMode = CrossGpuDmabufMode::Auto;

/// Gradual decoder refresh (intra-refresh) replacing periodic full IDR spikes on healthy links.
/// Override: `PICO_INTRA_REFRESH=0|1`.
pub const INTRA_REFRESH: bool = true;

// ---------------------------------------------------------------------------
// Capture, Scheduling, Transport & VR
// ---------------------------------------------------------------------------

/// Skip unchanged desktop frames using compositor damage metadata.
/// Override: `PICO_DESKTOP_DAMAGE=0|1`.
pub const DESKTOP_DAMAGE_TRACKING: bool = true;

/// Dynamically pace desktop capture under shared GPU load.
/// Override: `PICO_DESKTOP_GPU_ADAPTIVE=0|1`.
pub const DESKTOP_GPU_ADAPTIVE: bool = true;

/// Adapt desktop capture refresh rate to link pressure.
/// Override: `PICO_DESKTOP_DYNAMIC_REFRESH=0|1`.
pub const DESKTOP_DYNAMIC_REFRESH: bool = true;

/// Use high-resolution timerfd/sleep pacing on desktop capture loops.
/// Override: `PICO_DESKTOP_PRECISE_WAIT=0|1`.
pub const PRECISE_FRAME_WAIT: bool = true;

/// Keep desktop transport queue latency low (drop stale frames aggressively).
/// Override: `PICO_DESKTOP_LOW_BUFFER=0|1`.
pub const DESKTOP_LOW_BUFFER: bool = true;

/// Pin real-time media threads to hybrid performance cores (P-cores).
/// Override: `PICO_PIN_PCORES=0|1`.
pub const PIN_PCORES: bool = true;

/// Elevate media threads to real-time scheduling priority when permitted.
/// Override: `PICO_RT_PRIORITY=0|1`.
pub const RT_PRIORITY: bool = true;

/// TCP media socket `SO_BUSY_POLL` policy (`Balanced` = 50 us while active).
/// Override: `PICO_TCP_BUSY_POLL_US`.
pub const TCP_BUSY_POLL: TcpBusyPollMode = TcpBusyPollMode::Balanced;

/// Default SteamVR driver perf profile (`Balanced` enables fused NV12 + async NVENC).
/// Override: `PICO_VR_PERF_PROFILE=legacy|balanced|latency`.
pub const VR_PERF_PROFILE: VrPerfProfile = VrPerfProfile::Balanced;

/// Coalesce small Bulk OUT packets into one USB URB (keep `false` until verified on headset).
/// Override: `PICO_USB_OUT_COALESCE=0|1`.
pub const USB_OUT_COALESCE: bool = false;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_tuning_values_are_in_valid_ranges() {
        assert!(["ll", "ull", "hq", "default"].contains(&VKVIDEO_TUNE));
        assert!((1..=4).contains(&VKVIDEO_ASYNC_DEPTH));
        assert!(["vbr", "cbr"].contains(&VPL_RC_MODE));
        assert!(["VBR", "CBR"].contains(&VAAPI_RC_MODE));
        assert!((1..=7).contains(&VAAPI_COMPRESSION_LEVEL));
        assert!((1..=4).contains(&VAAPI_ASYNC_DEPTH));
        assert!(["vbr", "cbr"].contains(&QSV_RC_MODE));
        assert!((1..=4).contains(&QSV_ASYNC_DEPTH));
        // Confirm bool/enum defaults compile and match balanced preset.
        assert_eq!(VKRAW_ASYNC, crate::media::encoder::PerformanceTuning::balanced().vkraw_async);
        assert!(VKVIDEO_DIRECT_COMPUTE);
        assert!(!USB_OUT_COALESCE);
    }
}
