// Zero-copy Vulkan -> CUDA -> NVENC Direct Hardware Encoder for PICO Connect Linux
//
// Runs directly inside `driver_pico_linux.so` (`vrserver`):
//   1. Dynamically `dlopen`s `libcuda.so.1` and `libnvidia-encode.so.1` (zero compile/link dependency;
//      cleanly returns false on AMD/Intel GPUs so fallback SHM path remains intact).
//   2. Imports a `VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT` exportable `VkBuffer` (`OPAQUE_FD`) into CUDA
//      via `cuImportExternalMemory` + `cuExternalMemoryGetMappedBuffer` — ZERO CPU pixel copy!
//   3. Encodes Left & Right AADT-compressed `ABGR` (Vulkan `R8G8B8A8_SRGB`) eye buffers in VRAM
//      directly into ultra-low-latency H.265 / H.264 / AV1 Annex-B/OBU bitstreams (~1 ms on RTX 4090).
//   4. Supports zero-restart instant force-IDR (`NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS`).

#pragma once

#include "third_party/nvEncodeAPI.h"
#include "cuda_timeline_abi.h"

#include <atomic>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <cstdlib>
#include <dlfcn.h>
#include <unistd.h>
#include <vector>
#include <string>
#include <cstddef>

namespace pico_nvenc {

// Minimal CUDA Driver API ABI (exact match to cuda.h v11+/v12+/v13+)
using CUresult = int;
using CUdevice = int;
using CUcontext = void*;
using CUexternalMemory = void*;
using CUdeviceptr = unsigned long long;

struct CUuuid {
    char bytes[16];
};

enum CUexternalMemoryHandleType : int {
    CU_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD = 1,
};

struct CUDA_EXTERNAL_MEMORY_HANDLE_DESC {
    CUexternalMemoryHandleType type;
    union {
        int fd;
        struct {
            void* handle;
            const void* name;
        } win32;
        const void* nvSciBufObject;
    } handle;
    unsigned long long size;
    unsigned int flags;
    unsigned int reserved[16];
};

struct CUDA_EXTERNAL_MEMORY_BUFFER_DESC {
    unsigned long long offset;
    unsigned long long size;
    unsigned int flags;
    unsigned int reserved[16];
};

constexpr CUresult CUDA_SUCCESS = 0;

// Wire codec enum matching `BridgeTrackingPacket::enc_codec`
enum CodecId : uint32_t {
    kCodecH264 = 1,
    kCodecH265 = 2,
    kCodecAv1 = 3,
};

class DirectStereoNvenc {
public:
    DirectStereoNvenc() = default;
    ~DirectStereoNvenc() { Shutdown(); }

    DirectStereoNvenc(const DirectStereoNvenc&) = delete;
    DirectStereoNvenc& operator=(const DirectStereoNvenc&) = delete;

    bool IsReady() const { return ready_; }
    uint32_t Width() const { return width_; }
    uint32_t Height() const { return height_; }
    uint32_t Codec() const { return codec_; }
    uint32_t BitrateKbps() const { return bitrate_kbps_; }
    uint32_t Fps() const { return fps_; }

    // Initialize CUDA context (matching Vulkan GPU UUID if provided) + two NVENC sessions
    // (left & right eye) mapped directly onto an exported Vulkan OPAQUE_FD VRAM buffer.
    // NOTE: On success, `ext_mem_fd` ownership is transferred to CUDA (and set to -1).
    bool Init(const uint8_t vk_uuid[16], bool has_uuid,
              int& ext_mem_fd, uint64_t ext_mem_size, uint64_t buf_size,
              uint32_t eye_w, uint32_t eye_h, uint32_t fps,
              uint32_t codec, uint32_t per_eye_bitrate_kbps,
              std::string* err_out = nullptr, uint32_t desktop_pitch = 0, bool desktop_limited = false, uint32_t stereo_nv12_pitch = 0,
              NV_ENC_BUFFER_FORMAT packed = NV_ENC_BUFFER_FORMAT_UNDEFINED,
              bool desktop_10bit = false, uint32_t desktop_quality_tier = 0,
              int desktop_cuda_sched = -1, int desktop_io_streams = -1,
              int desktop_intra_refresh = -1, int vr_cuda_sched = -1);

    // Zero-stall live bitrate adjustment via nvEncReconfigureEncoder (used by TCP Wi-Fi ABR).
    bool ReconfigureBitrate(uint32_t new_per_eye_bitrate_kbps);

    struct BitstreamView {
        const uint8_t* data=nullptr;
        size_t size=0;
        bool idr=false;
    };

    // The callback borrows both host-visible NVENC bitstreams. It must finish
    // consuming them before returning and must not retain pointers or reenter
    // the encoder. Both output locks and input mappings are always retired.
    template<class Consumer>
    bool WithStereoBitstreams(bool force_idr,unsigned slot,Consumer&& consume);

    // Zero-copy stereo path with optional Vulkan<->CUDA timeline sync in a single PushCtx.
    // Signals `signal_val` only when both eyes encode, consume, and retire cleanly.
    template<class Consumer>
    bool WithStereoBitstreamsTimeline(bool force_idr,unsigned slot,
                                      uint64_t wait_val,uint64_t signal_val,
                                      Consumer&& consume);

    // Compatibility API for callers requiring an owning byte buffer.
    bool EncodeStereo(bool force_idr,std::vector<uint8_t>& left,std::vector<uint8_t>& right,
                      bool& idr_l,bool& idr_r,unsigned slot=0);

    // A second dedicated Vulkan allocation, registered with the SAME stereo sessions.
    // No duplicated encoder sessions and no device-to-device pixel copy.
    bool EnableStereoSecondSlot(int& fd, uint64_t allocation, uint64_t bytes);

    bool EnsureTimelineStream();
    bool BindIoCudaStreams();
    bool IoCudaStreamsBound() const { return io_streams_bound_; }

    // Import timeline semaphores in the encoder's existing CUDA context.
    // CUDA takes ownership of fd on successful import.
    bool ImportStereoTimeline(unsigned slot,int& fd);
    bool WaitStereoTimeline(unsigned slot,uint64_t value);
    bool SignalStereoTimeline(unsigned slot,uint64_t value);

    // Import timeline semaphores in the desktop encoder's existing CUDA context.
    // CUDA takes ownership of fd on successful import.
    bool ImportDesktopTimeline(unsigned slot, int& fd);

    // Zero-copy desktop path with optional Vulkan<->CUDA timeline sync.
    // Always signals `signal_val` on exit (even if wait/encode failed) so Vulkan never hangs.
    template <typename Consumer>
    bool WithDesktopBitstreamTimeline(bool force_idr, bool snapshot,
                                      uint64_t wait_val, uint64_t signal_val,
                                      Consumer&& consume, void* wait_event = nullptr);

    // Zero-copy desktop path: invoke `consume(BitstreamView)` directly while
    // `nvEncLockBitstream` holds the host-visible NVENC output buffer, avoiding
    // an intermediate `std::vector<uint8_t>` copy per frame.
    template <typename Consumer>
    bool WithDesktopBitstream(bool force_idr, bool snapshot, Consumer&& consume,
                              void* wait_event = nullptr);

    // Synchronous single-eye path (also used by compatibility callers).
    bool EncodeEye(int eye, bool force_idr, std::vector<uint8_t>& out_nal, bool& out_is_idr, bool snapshot=false);

    // Import a second Vulkan-exported NV12 allocation into the *same*
    // CUDA context and NVENC session. Both slots can be converted directly.
    // Consumes fd on successful CUDA import, even if registration later fails.
    bool EnableDesktopExternalSlot(int& fd, uint64_t allocation, uint64_t bytes);

    // A second registered input in the same session, owned by the reader.
    // Compatibility fallback for devices that cannot import another allocation.
    bool EnableDesktopSnapshot();
    bool CopyDesktopSnapshot();

    // Serial RGB path: WithDesktopBitstream retires its mapping before the
    // next upload. Complete the transfer before NVENC or source recycling.
    bool UploadDesktopRgb(const uint8_t* pixels, size_t len);

    // Optional native desktop kernel runs inside this encoder's existing CUDA
    // context and writes the same imported NV12 buffer. Never expose the
    // device pointer to a different context or allow VR callers to use it.
    template <typename Fn>
    int WithDesktopCuda(Fn&& fn, bool second=false);

    void Shutdown();

    bool IntraRefreshActive() const { return intra_refresh_active_; }
    bool TemporalAqActive() const { return temporal_aq_active_; }
    uint32_t ActiveSlices() const { return active_slices_; }

private:
    bool RegisterDesktopSecondSlot();

    struct EyeSession {
        void* encoder = nullptr;
        NV_ENC_REGISTERED_PTR registered = nullptr;
        NV_ENC_REGISTERED_PTR second_registered = nullptr;
        NV_ENC_OUTPUT_PTR bitstream = nullptr;
        uint32_t frame_idx = 0;
        NV_ENC_CONFIG enc_cfg{};
        NV_ENC_INITIALIZE_PARAMS init_params{};
    };

    struct PendingEye {
        NV_ENC_INPUT_PTR mapped = nullptr;
    };

    struct LockedEye {
        BitstreamView view{};
        bool locked=false;
    };

    // Caller holds the CUDA context until FinishEye retires the mapping.
    bool SubmitEye(int eye, bool force_idr, PendingEye& pending, bool snapshot=false, unsigned slot=0);
    bool LockEye(int eye,bool submitted,LockedEye& out);
    bool RetireEye(int eye,PendingEye& pending,LockedEye& out);
    bool FinishEye(int eye,PendingEye& pending,bool submitted,
                   std::vector<uint8_t>& out_nal,bool& out_is_idr);

    bool PushCtx();
    void PopCtx();
    bool LoadLibraries();
    bool InitEyeSession(int eye, CUdeviceptr eye_ptr, uint32_t w, uint32_t h, uint32_t fps,
                        uint32_t codec, uint32_t bitrate_kbps, std::string* err_out);

    using PFN_cuInit = CUresult (*)(unsigned int);
    using PFN_cuDeviceGetCount = CUresult (*)(int*);
    using PFN_cuDeviceGet = CUresult (*)(CUdevice*, int);
    using PFN_cuDeviceGetUuid = CUresult (*)(CUuuid*, CUdevice);
    using PFN_cuCtxCreate = CUresult (*)(CUcontext*, unsigned int, CUdevice);
    using PFN_cuCtxDestroy = CUresult (*)(CUcontext);
    using PFN_cuCtxPushCurrent = CUresult (*)(CUcontext);
    using PFN_cuCtxPopCurrent = CUresult (*)(CUcontext*);
    using PFN_cuImportExternalMemory = CUresult (*)(CUexternalMemory*, const CUDA_EXTERNAL_MEMORY_HANDLE_DESC*);
    using PFN_cuExternalMemoryGetMappedBuffer = CUresult (*)(CUdeviceptr*, CUexternalMemory, const CUDA_EXTERNAL_MEMORY_BUFFER_DESC*);
    using PFN_cuDestroyExternalMemory = CUresult (*)(CUexternalMemory);
    using PFN_cuMemFree = CUresult (*)(CUdeviceptr);
    using PFN_cuMemcpyHtoD = CUresult (*)(CUdeviceptr, const void*, size_t);
    using PFN_cuCtxSynchronize = CUresult (*)();
    using PFN_NvEncodeAPICreateInstance = NVENCSTATUS (*)(NV_ENCODE_API_FUNCTION_LIST*);

    void* stereo_timeline_[2]{};
    void* timeline_stream_ = nullptr;
    CUresult (*cu_stream_create_)(void**, unsigned) = nullptr;
    CUresult (*cu_stream_destroy_)(void*) = nullptr;
    CUresult (*timeline_import_)(void**,const TimelineHandleDesc*)=nullptr;
    CUresult (*timeline_wait_)(void* const*,const TimelineWaitParams*,unsigned,void*)=nullptr;
    CUresult (*timeline_signal_)(void* const*,const TimelineSignalParams*,unsigned,void*)=nullptr;
    CUresult (*timeline_destroy_)(void*)=nullptr;
    CUresult (*timeline_sync_)(void*)=nullptr;
    void* cuda_lib_ = nullptr;
    void* nvenc_lib_ = nullptr;
    bool libs_loaded_ = false;

    PFN_cuInit pfn_cu_init_ = nullptr;
    PFN_cuDeviceGetCount pfn_cu_dev_count_ = nullptr;
    PFN_cuDeviceGet pfn_cu_dev_get_ = nullptr;
    PFN_cuDeviceGetUuid pfn_cu_dev_uuid_ = nullptr;
    PFN_cuCtxCreate pfn_cu_ctx_create_ = nullptr;
    PFN_cuCtxDestroy pfn_cu_ctx_destroy_ = nullptr;
    PFN_cuCtxPushCurrent pfn_cu_ctx_push_ = nullptr;
    PFN_cuCtxPopCurrent pfn_cu_ctx_pop_ = nullptr;
    PFN_cuImportExternalMemory pfn_cu_import_ext_mem_ = nullptr;
    PFN_cuExternalMemoryGetMappedBuffer pfn_cu_ext_mem_map_buf_ = nullptr;
    PFN_cuDestroyExternalMemory pfn_cu_destroy_ext_mem_ = nullptr;
    PFN_cuMemFree pfn_cu_mem_free_ = nullptr;
    PFN_cuMemcpyHtoD pfn_cu_memcpy_htod_ = nullptr;
    PFN_cuCtxSynchronize pfn_cu_ctx_sync_ = nullptr;
    PFN_NvEncodeAPICreateInstance pfn_nvenc_create_inst_ = nullptr;

    CUcontext cu_ctx_ = nullptr;
    CUexternalMemory ext_mem_ = nullptr;
    CUdeviceptr dev_ptr_ = 0;
    CUdeviceptr stereo_second_ptr_=0;
    CUexternalMemory stereo_second_mem_=nullptr;
    CUdeviceptr snapshot_ptr_=0;
    CUexternalMemory snapshot_ext_mem_=nullptr;
    NV_ENC_REGISTERED_PTR snapshot_registered_=nullptr;
    size_t snapshot_bytes_=0;
    CUresult (*snapshot_copy_)(CUdeviceptr,CUdeviceptr,size_t)=nullptr;
    CUresult (*snapshot_sync_)(void*)=nullptr;
    CUresult (*cu_stream_wait_event_)(void*, void*, unsigned int)=nullptr;
    CUresult (*cu_event_sync_)(void*)=nullptr;
    NV_ENCODE_API_FUNCTION_LIST nv_fns_{};
    EyeSession eyes_[2]{};

    bool ready_ = false;
    bool desktop_10bit_ = false;
    uint32_t desktop_quality_tier_ = 0;
    int desktop_io_streams_ = -1;
    int desktop_intra_refresh_ = -1;
    bool intra_refresh_active_ = false;
    bool temporal_aq_active_ = false;
    uint32_t active_slices_ = 1;
    bool io_streams_bound_ = false;
    uint32_t width_ = 0;
    uint32_t height_ = 0;
    uint32_t fps_ = 0;
    uint32_t codec_ = 0;
    uint32_t bitrate_kbps_ = 0;
    uint32_t desktop_pitch_ = 0;
    uint32_t stereo_nv12_pitch_ = 0;
    NV_ENC_BUFFER_FORMAT desktop_rgb_ = NV_ENC_BUFFER_FORMAT_UNDEFINED;
    bool desktop_limited_ = false;
};

#include "nvenc_direct/init.inc"
#include "nvenc_direct/timeline.inc"
#include "nvenc_direct/encode.inc"

} // namespace pico_nvenc
