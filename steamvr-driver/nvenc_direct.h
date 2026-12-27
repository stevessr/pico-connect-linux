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
              bool desktop_10bit = false, uint32_t desktop_quality_tier = 0) {
        Shutdown();
        desktop_rgb_ = packed;
        if (packed && ((packed != NV_ENC_BUFFER_FORMAT_ARGB && packed != NV_ENC_BUFFER_FORMAT_ABGR) ||
            !desktop_limited || ext_mem_fd >= 0 || stereo_nv12_pitch ||
            (codec != kCodecH264 && codec != kCodecH265) || !eye_w || !eye_h ||
            ((eye_w | eye_h) & 1) || eye_w > 8192 || eye_h > 8192 ||
            desktop_pitch < eye_w * 4 || desktop_pitch > 65536 || desktop_pitch % 4)) return false;
        desktop_pitch_ = desktop_pitch;
        desktop_limited_ = desktop_pitch != 0 && desktop_limited;
        desktop_10bit_ = desktop_pitch_ != 0 && !desktop_rgb_ && desktop_10bit &&
                         (codec == kCodecH265 || codec == kCodecAv1);
        desktop_quality_tier_ = desktop_pitch_ ? desktop_quality_tier : 0u;
        stereo_nv12_pitch_ = desktop_pitch ? 0u : stereo_nv12_pitch;
        if (stereo_nv12_pitch_ && ((eye_w | eye_h | stereo_nv12_pitch_) & 1u || stereo_nv12_pitch_ < eye_w)) return false;

        auto fail = [&](const char* msg) -> bool {
            if (err_out) *err_out = msg;
            Shutdown();
            return false;
        };

        if (!LoadLibraries()) {
            return fail("libcuda.so.1 or libnvidia-encode.so.1 unavailable");
        }

        if (pfn_cu_init_(0) != CUDA_SUCCESS) {
            return fail("cuInit failed");
        }
        int dev_count = 0;
        if (pfn_cu_dev_count_(&dev_count) != CUDA_SUCCESS || dev_count <= 0) {
            return fail("no CUDA devices");
        }

        CUdevice chosen_dev = 0;
        if (pfn_cu_dev_get_(&chosen_dev, 0) != CUDA_SUCCESS) {
            return fail("cuDeviceGet(0) failed");
        }
        bool matched_uuid = false;
        if (has_uuid && pfn_cu_dev_uuid_) {
            for (int i = 0; i < dev_count; ++i) {
                CUdevice d = 0;
                CUuuid u{};
                if (pfn_cu_dev_get_(&d, i) == CUDA_SUCCESS &&
                    pfn_cu_dev_uuid_(&u, d) == CUDA_SUCCESS &&
                    std::memcmp(u.bytes, vk_uuid, 16) == 0) {
                    chosen_dev = d;
                    matched_uuid = true;
                    break;
                }
            }
        }

        if (!has_uuid || !matched_uuid) return fail("Vulkan/CUDA GPU UUID mismatch");

        // Explicit CUDA driver scheduling policy for mobile NVIDIA desktops.
        // Default AUTO remains unchanged; blocking reduces CPU polling at a
        // possible latency cost, spin does the opposite. VR is not affected.
        unsigned int ctx_flags = 0;
        if (desktop_pitch_) {
            const char* sched = std::getenv("PICO_DESKTOP_CUDA_SCHED");
            if (sched && std::strcmp(sched, "blocking") == 0) ctx_flags = 4; // CU_CTX_SCHED_BLOCKING_SYNC
            else if (sched && std::strcmp(sched, "spin") == 0) ctx_flags = 1; // CU_CTX_SCHED_SPIN
            else if (sched && std::strcmp(sched, "yield") == 0) ctx_flags = 2; // CU_CTX_SCHED_YIELD
        }
        if (pfn_cu_ctx_create_(&cu_ctx_, ctx_flags, chosen_dev) != CUDA_SUCCESS || !cu_ctx_) {
            return fail("cuCtxCreate_v2 failed");
        }

        if (desktop_rgb_) {
            // Dedicated, reusable GPU input. This is an upload, not a DMA-BUF import.
            const auto alloc = reinterpret_cast<CUresult (*)(CUdeviceptr*,size_t)>(
                ::dlsym(cuda_lib_, "cuMemAlloc_v2"));
            buf_size = uint64_t(desktop_pitch_) * eye_h;
            if (!alloc || alloc(&dev_ptr_, size_t(buf_size)) != CUDA_SUCCESS || !dev_ptr_) {
                PopCtx();
                return fail("packed desktop allocation failed");
            }
        } else {
            // Import Vulkan OPAQUE_FD device-local buffer into CUDA VRAM (zero-copy!)
            CUDA_EXTERNAL_MEMORY_HANDLE_DESC hd{};
            hd.type = CU_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD;
            hd.handle.fd = ext_mem_fd;
            hd.size = ext_mem_size;
            hd.flags = 1u; // CUDA dedicated external memory (both Vulkan exporters use dedicated allocations)
            if (pfn_cu_import_ext_mem_(&ext_mem_, &hd) != CUDA_SUCCESS) {
                PopCtx();
                return fail("cuImportExternalMemory(OPAQUE_FD) failed");
            }
            ext_mem_fd = -1; // CUDA now owns the fd

            CUDA_EXTERNAL_MEMORY_BUFFER_DESC bd{};
            bd.offset = 0;
            bd.size = buf_size;
            bd.flags = 0;
            if (pfn_cu_ext_mem_map_buf_(&dev_ptr_, ext_mem_, &bd) != CUDA_SUCCESS || dev_ptr_ == 0) {
                PopCtx();
                return fail("cuExternalMemoryGetMappedBuffer failed");
            }
        }

        // Load NVENC 12.1 function table
        nv_fns_ = {};
        nv_fns_.version = NV_ENCODE_API_FUNCTION_LIST_VER;
        if (pfn_nvenc_create_inst_(&nv_fns_) != NV_ENC_SUCCESS) {
            PopCtx();
            return fail("NvEncodeAPICreateInstance failed");
        }

        const uint32_t nv12_pitch = desktop_pitch_ ? desktop_pitch_ : stereo_nv12_pitch_;
        const uint64_t eye_stride_bytes = desktop_rgb_ ? buf_size : nv12_pitch ? uint64_t(nv12_pitch) * eye_h * 3 / 2 : uint64_t(eye_w) * eye_h * 4;
        const int session_count = desktop_pitch_ ? 1 : 2;
        if (buf_size < eye_stride_bytes * session_count) {
            PopCtx();
            return fail("external buffer smaller than encoder input");
        }

        for (int eye = 0; eye < session_count; ++eye) {
            CUdeviceptr eye_ptr = dev_ptr_ + static_cast<CUdeviceptr>(eye) * eye_stride_bytes;
            if (!InitEyeSession(eye, eye_ptr, eye_w, eye_h, fps, codec, per_eye_bitrate_kbps, err_out)) {
                PopCtx();
                Shutdown();
                return false;
            }
        }

        PopCtx();
        width_ = eye_w;
        height_ = eye_h;
        fps_ = fps;
        codec_ = codec;
        bitrate_kbps_ = per_eye_bitrate_kbps;
        ready_ = true;
        return true;
    }

    // Zero-stall live bitrate adjustment via nvEncReconfigureEncoder (used by TCP Wi-Fi ABR).
    bool ReconfigureBitrate(uint32_t new_per_eye_bitrate_kbps) {
        if (new_per_eye_bitrate_kbps == bitrate_kbps_) return true;
        if (!ready_ || !nv_fns_.nvEncReconfigureEncoder || new_per_eye_bitrate_kbps < 2000u) {
            return false;
        }
        if (!PushCtx()) return false;

        const uint32_t safe_fps = fps_ > 0 ? fps_ : 90;
        for (int eye = 0; eye < (desktop_pitch_ ? 1 : 2); ++eye) {
            auto& s = eyes_[eye];
            if (!s.encoder) {
                PopCtx();
                return false;
            }
            NV_ENC_CONFIG new_cfg = s.enc_cfg;
            new_cfg.version = NV_ENC_CONFIG_VER;
            new_cfg.rcParams.averageBitRate = new_per_eye_bitrate_kbps * 1000u;
            new_cfg.rcParams.maxBitRate = new_per_eye_bitrate_kbps * 1000u;
            new_cfg.rcParams.vbvBufferSize = (new_per_eye_bitrate_kbps * 1000u * (desktop_pitch_ ? 3u : 2u)) / safe_fps;
            new_cfg.rcParams.vbvInitialDelay = new_cfg.rcParams.vbvBufferSize;

            NV_ENC_INITIALIZE_PARAMS new_init = s.init_params;
            new_init.version = NV_ENC_INITIALIZE_PARAMS_VER;
            new_init.encodeConfig = &new_cfg;

            NV_ENC_RECONFIGURE_PARAMS reconf{};
            reconf.version = NV_ENC_RECONFIGURE_PARAMS_VER;
            reconf.reInitEncodeParams = new_init;
            reconf.resetEncoder = 0;
            reconf.forceIDR = 0;

            if (nv_fns_.nvEncReconfigureEncoder(s.encoder, &reconf) != NV_ENC_SUCCESS) {
                PopCtx();
                return false;
            }
            s.enc_cfg = new_cfg;
            s.init_params = new_init;
            s.init_params.encodeConfig = &s.enc_cfg;
        }

        PopCtx();
        bitrate_kbps_ = new_per_eye_bitrate_kbps;
        return true;
    }

    struct BitstreamView {
        const uint8_t* data=nullptr;
        size_t size=0;
        bool idr=false;
    };

    // The callback borrows both host-visible NVENC bitstreams. It must finish
    // consuming them before returning and must not retain pointers or reenter
    // the encoder. Both output locks and input mappings are always retired.
    template<class Consumer>
    bool WithStereoBitstreams(bool force_idr,unsigned slot,Consumer&& consume) {
        if(!ready_ || desktop_pitch_ || slot>1 || (slot && !stereo_second_ptr_) || !PushCtx())
            return false;
        PendingEye l{},r{};
        const bool submitted_l=SubmitEye(0,force_idr,l,false,slot);
        const bool submitted_r=SubmitEye(1,force_idr,r,false,slot);
        LockedEye left{},right{};
        const bool ok_l=LockEye(0,submitted_l,left);
        const bool ok_r=LockEye(1,submitted_r,right);
        bool ok=ok_l && ok_r;
        if(ok) {
            try { consume(left.view,right.view); }
            catch(...) { ok=false; }
        }
        // Even when one eye fails or the consumer throws, retire both.
        const bool retired_l=RetireEye(0,l,left);
        const bool retired_r=RetireEye(1,r,right);
        PopCtx();
        return ok && retired_l && retired_r;
    }

    // Compatibility API for callers requiring an owning byte buffer.
    bool EncodeStereo(bool force_idr,std::vector<uint8_t>& left,std::vector<uint8_t>& right,
                      bool& idr_l,bool& idr_r,unsigned slot=0) {
        left.clear();right.clear();idr_l=idr_r=false;
        return WithStereoBitstreams(force_idr,slot,[&](BitstreamView l,BitstreamView r) {
            left.assign(l.data,l.data+l.size);
            right.assign(r.data,r.data+r.size);
            idr_l=l.idr;idr_r=r.idr;
        });
    }

    // A second dedicated Vulkan allocation, registered with the SAME stereo sessions.
    // No duplicated encoder sessions and no device-to-device pixel copy.
    bool EnableStereoSecondSlot(int& fd, uint64_t allocation, uint64_t bytes) {
        if (!ready_ || desktop_pitch_ || !stereo_nv12_pitch_ || stereo_second_ptr_ ||
            fd<0 || bytes!=uint64_t(stereo_nv12_pitch_)*height_*3u || allocation<bytes || !PushCtx())
            return false;
        auto cleanup=[&] {
            for(auto& eye:eyes_) {
                if(eye.second_registered) nv_fns_.nvEncUnregisterResource(eye.encoder,eye.second_registered);
                eye.second_registered=nullptr;
            }
            if(stereo_second_ptr_) pfn_cu_mem_free_(stereo_second_ptr_);
            stereo_second_ptr_=0;
            if(stereo_second_mem_) pfn_cu_destroy_ext_mem_(stereo_second_mem_);
            stereo_second_mem_=nullptr;
            PopCtx();
            return false;
        };
        CUDA_EXTERNAL_MEMORY_HANDLE_DESC hd{};
        hd.type=CU_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD;
        hd.handle.fd=fd; hd.size=allocation; hd.flags=1u;
        if(pfn_cu_import_ext_mem_(&stereo_second_mem_,&hd)!=CUDA_SUCCESS) {
            stereo_second_mem_=nullptr; PopCtx(); return false;
        }
        fd=-1;
        CUDA_EXTERNAL_MEMORY_BUFFER_DESC bd{};
        bd.size=bytes;
        if(pfn_cu_ext_mem_map_buf_(&stereo_second_ptr_,stereo_second_mem_,&bd)!=CUDA_SUCCESS || !stereo_second_ptr_)
            return cleanup();
        for(unsigned eye=0;eye<2;++eye) {
            NV_ENC_REGISTER_RESOURCE reg{};
            reg.version=NV_ENC_REGISTER_RESOURCE_VER;
            reg.resourceType=NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR;
            reg.width=width_;reg.height=height_;reg.pitch=stereo_nv12_pitch_;
            reg.resourceToRegister=reinterpret_cast<void*>(stereo_second_ptr_+eye*(bytes/2));
            reg.bufferFormat=NV_ENC_BUFFER_FORMAT_NV12;reg.bufferUsage=NV_ENC_INPUT_IMAGE;
            if(nv_fns_.nvEncRegisterResource(eyes_[eye].encoder,&reg)!=NV_ENC_SUCCESS)
                return cleanup();
            eyes_[eye].second_registered=reg.registeredResource;
        }
        PopCtx();
        return true;
    }

    bool EnsureTimelineStream() {
        if (timeline_stream_) return true;
        if (!cu_stream_create_) {
            cu_stream_create_ = reinterpret_cast<decltype(cu_stream_create_)>(::dlsym(cuda_lib_, "cuStreamCreate"));
        }
        if (!cu_stream_destroy_) {
            cu_stream_destroy_ = reinterpret_cast<decltype(cu_stream_destroy_)>(::dlsym(cuda_lib_, "cuStreamDestroy_v2"));
        }
        if (!cu_stream_create_ || !cu_stream_destroy_) return false;
        // CU_STREAM_NON_BLOCKING = 1: never implicitly synchronizes with default stream 0.
        if (cu_stream_create_(&timeline_stream_, 1u) != CUDA_SUCCESS) {
            timeline_stream_ = nullptr;
            return false;
        }
        return true;
    }

    bool BindIoCudaStreams() {
        if (io_streams_bound_) return true;
        const char* env = std::getenv("PICO_NVENC_IO_STREAMS");
        if (!env || std::strcmp(env, "1") != 0) return false;
        if (!timeline_stream_ || !nv_fns_.nvEncSetIOCudaStreams) return false;
        const int n_eyes = desktop_pitch_ ? 1 : 2;
        for (int i = 0; i < n_eyes; ++i) {
            if (!eyes_[i].encoder) return false;
            if (nv_fns_.nvEncSetIOCudaStreams(eyes_[i].encoder, &timeline_stream_, &timeline_stream_) != NV_ENC_SUCCESS) {
                for (int j = 0; j < i; ++j) {
                    if (eyes_[j].encoder) {
                        (void)nv_fns_.nvEncSetIOCudaStreams(eyes_[j].encoder, nullptr, nullptr);
                    }
                }
                return false;
            }
        }
        io_streams_bound_ = true;
        return true;
    }

    bool IoCudaStreamsBound() const { return io_streams_bound_; }

    // Import timeline semaphores in the encoder's existing CUDA context.
    // CUDA takes ownership of fd on successful import.
    bool ImportStereoTimeline(unsigned slot,int& fd) {
        if(!ready_||desktop_pitch_||slot>1||fd<0||stereo_timeline_[slot]||!PushCtx())return false;
        timeline_import_=reinterpret_cast<decltype(timeline_import_)>(::dlsym(cuda_lib_,"cuImportExternalSemaphore"));
        timeline_wait_=reinterpret_cast<decltype(timeline_wait_)>(::dlsym(cuda_lib_,"cuWaitExternalSemaphoresAsync"));
        timeline_signal_=reinterpret_cast<decltype(timeline_signal_)>(::dlsym(cuda_lib_,"cuSignalExternalSemaphoresAsync"));
        timeline_destroy_=reinterpret_cast<decltype(timeline_destroy_)>(::dlsym(cuda_lib_,"cuDestroyExternalSemaphore"));
        timeline_sync_=reinterpret_cast<decltype(timeline_sync_)>(::dlsym(cuda_lib_,"cuStreamSynchronize"));
        bool ok=false;
        if(timeline_import_&&timeline_wait_&&timeline_signal_&&timeline_destroy_&&timeline_sync_) {
            TimelineHandleDesc desc{};desc.type=kTimelineFdType;desc.handle.fd=fd;
            ok=timeline_import_(&stereo_timeline_[slot],&desc)==CUDA_SUCCESS;
            if(ok){fd=-1;if(EnsureTimelineStream())(void)BindIoCudaStreams();}else stereo_timeline_[slot]=nullptr;
        }
        PopCtx();return ok;
    }
    bool WaitStereoTimeline(unsigned slot,uint64_t value) {
        if(slot>1||!value||!stereo_timeline_[slot]||!PushCtx())return false;
        TimelineWaitParams params{};params.params.value=value;
        void* stream=EnsureTimelineStream()?timeline_stream_:nullptr;
        // NVENC is a separate engine, not an ordinary CUDA stream kernel.
        // Complete the wait on a dedicated non-blocking stream before mapping/submitting.
        bool ok=timeline_wait_(&stereo_timeline_[slot],&params,1,stream)==CUDA_SUCCESS;
        if(ok)ok=timeline_sync_(stream)==CUDA_SUCCESS;
        PopCtx();return ok;
    }
    bool SignalStereoTimeline(unsigned slot,uint64_t value) {
        if(slot>1||!value||!stereo_timeline_[slot]||!PushCtx())return false;
        TimelineSignalParams params{};params.params.value=value;
        void* stream=EnsureTimelineStream()?timeline_stream_:nullptr;
        // Enqueue the GPU semaphore signal without stalling the host; Vulkan waits on the GPU.
        bool ok=timeline_signal_(&stereo_timeline_[slot],&params,1,stream)==CUDA_SUCCESS;
        PopCtx();return ok;
    }

    // Import timeline semaphores in the desktop encoder's existing CUDA context.
    // CUDA takes ownership of fd on successful import.
    bool ImportDesktopTimeline(unsigned slot, int& fd) {
        if (!ready_ || !desktop_pitch_ || desktop_rgb_ || slot > 1 || fd < 0 ||
            stereo_timeline_[slot] || !PushCtx()) return false;
        timeline_import_ = reinterpret_cast<decltype(timeline_import_)>(::dlsym(cuda_lib_, "cuImportExternalSemaphore"));
        timeline_wait_ = reinterpret_cast<decltype(timeline_wait_)>(::dlsym(cuda_lib_, "cuWaitExternalSemaphoresAsync"));
        timeline_signal_ = reinterpret_cast<decltype(timeline_signal_)>(::dlsym(cuda_lib_, "cuSignalExternalSemaphoresAsync"));
        timeline_destroy_ = reinterpret_cast<decltype(timeline_destroy_)>(::dlsym(cuda_lib_, "cuDestroyExternalSemaphore"));
        timeline_sync_ = reinterpret_cast<decltype(timeline_sync_)>(::dlsym(cuda_lib_, "cuStreamSynchronize"));
        bool ok = false;
        if (timeline_import_ && timeline_wait_ && timeline_signal_ && timeline_destroy_ && timeline_sync_) {
            TimelineHandleDesc desc{};
            desc.type = kTimelineFdType;
            desc.handle.fd = fd;
            ok = timeline_import_(&stereo_timeline_[slot], &desc) == CUDA_SUCCESS;
            if (ok) {
                fd = -1;
                if (EnsureTimelineStream()) (void)BindIoCudaStreams();
            } else {
                stereo_timeline_[slot] = nullptr;
            }
        }
        PopCtx();
        return ok;
    }

    // Zero-copy desktop path with optional Vulkan<->CUDA timeline sync.
    // Always signals `signal_val` on exit (even if wait/encode failed) so Vulkan never hangs.
    template <typename Consumer>
    bool WithDesktopBitstreamTimeline(bool force_idr, bool snapshot,
                                      uint64_t wait_val, uint64_t signal_val,
                                      Consumer&& consume) {
        if (!ready_ || !desktop_pitch_ ||
            (snapshot && !snapshot_registered_) || !PushCtx()) {
            return false;
        }
        const unsigned slot = snapshot ? 1u : 0u;
        void* sem = stereo_timeline_[slot];
        void* stream = (sem && EnsureTimelineStream()) ? timeline_stream_ : nullptr;
        bool ok = true;
        if (wait_val > 0 && sem && timeline_wait_ && timeline_sync_) {
            TimelineWaitParams params{};
            params.params.value = wait_val;
            ok = timeline_wait_(&sem, &params, 1, stream) == CUDA_SUCCESS &&
                 timeline_sync_(stream) == CUDA_SUCCESS;
        }
        PendingEye pending{};
        LockedEye locked{};
        bool retired = true;
        if (ok) {
            const bool submitted = SubmitEye(0, force_idr, pending, snapshot);
            ok = LockEye(0, submitted, locked);
            if (ok) {
                try { consume(locked.view); }
                catch (...) { ok = false; }
            }
            retired = RetireEye(0, pending, locked);
        }
        bool signaled = true;
        if (signal_val > 0 && sem && timeline_signal_) {
            TimelineSignalParams params{};
            params.params.value = signal_val;
            // Enqueue GPU semaphore signal without host-blocking stream sync.
            signaled = timeline_signal_(&sem, &params, 1, stream) == CUDA_SUCCESS;
        }
        PopCtx();
        return ok && retired && signaled;
    }

    // Zero-copy desktop path: invoke `consume(BitstreamView)` directly while
    // `nvEncLockBitstream` holds the host-visible NVENC output buffer, avoiding
    // an intermediate `std::vector<uint8_t>` copy per frame.
    template <typename Consumer>
    bool WithDesktopBitstream(bool force_idr, bool snapshot, Consumer&& consume) {
        if (!ready_ || !desktop_pitch_ ||
            (snapshot && !snapshot_registered_) || !PushCtx()) {
            return false;
        }
        PendingEye pending{};
        const bool submitted = SubmitEye(0, force_idr, pending, snapshot);
        LockedEye locked{};
        bool ok = LockEye(0, submitted, locked);
        if (ok) {
            try { consume(locked.view); }
            catch (...) { ok = false; }
        }
        const bool retired = RetireEye(0, pending, locked);
        PopCtx();
        return ok && retired;
    }

    // Synchronous single-eye path (also used by compatibility callers).
    bool EncodeEye(int eye, bool force_idr, std::vector<uint8_t>& out_nal, bool& out_is_idr, bool snapshot=false) {
        out_nal.clear();
        out_is_idr = false;
        if (!ready_ || (eye != 0 && eye != 1) ||
            (snapshot && (!desktop_pitch_ || eye != 0 || !snapshot_registered_)) || !PushCtx()) return false;
        PendingEye pending{};
        const bool submitted = SubmitEye(eye, force_idr, pending, snapshot);
        const bool ok = FinishEye(eye, pending, submitted, out_nal, out_is_idr);
        PopCtx();
        return ok;
    }

    // Import a second Vulkan-exported NV12 allocation into the *same*
    // CUDA context and NVENC session. Both slots can be converted directly.
    // Consumes fd on successful CUDA import, even if registration later fails.
    bool EnableDesktopExternalSlot(int& fd, uint64_t allocation, uint64_t bytes) {
        if (desktop_rgb_) return false;
        if (!ready_ || !desktop_pitch_ || snapshot_ptr_ || fd<0 ||
            bytes!=uint64_t(desktop_pitch_)*height_*3/2 ||
            bytes>64u*1024u*1024u || allocation<bytes || !PushCtx()) return false;
        CUDA_EXTERNAL_MEMORY_HANDLE_DESC hd{};
        hd.type=CU_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD;
        hd.handle.fd=fd;hd.size=allocation;hd.flags=1u;
        if(pfn_cu_import_ext_mem_(&snapshot_ext_mem_,&hd)!=CUDA_SUCCESS){
            snapshot_ext_mem_=nullptr;PopCtx();return false;
        }
        fd=-1;
        CUDA_EXTERNAL_MEMORY_BUFFER_DESC bd{};
        bd.size=bytes;
        if(pfn_cu_ext_mem_map_buf_(&snapshot_ptr_,snapshot_ext_mem_,&bd)!=CUDA_SUCCESS || !snapshot_ptr_){
            pfn_cu_destroy_ext_mem_(snapshot_ext_mem_);snapshot_ext_mem_=nullptr;
            snapshot_ptr_=0;PopCtx();return false;
        }
        if(!RegisterDesktopSecondSlot()){
            pfn_cu_mem_free_(snapshot_ptr_);snapshot_ptr_=0;
            pfn_cu_destroy_ext_mem_(snapshot_ext_mem_);snapshot_ext_mem_=nullptr;
            PopCtx();return false;
        }
        snapshot_bytes_=size_t(bytes);
        PopCtx();return true;
    }

    // A second registered input in the same session, owned by the reader.
    // Compatibility fallback for devices that cannot import another allocation.
    bool EnableDesktopSnapshot() {
        if (desktop_rgb_) return false;
        if (!ready_ || !desktop_pitch_ || snapshot_ptr_ || !PushCtx()) return false;
        auto alloc=reinterpret_cast<CUresult (*)(CUdeviceptr*,size_t)>(::dlsym(cuda_lib_,"cuMemAlloc_v2"));
        snapshot_copy_=reinterpret_cast<decltype(snapshot_copy_)>(::dlsym(cuda_lib_,"cuMemcpyDtoD_v2"));
        snapshot_sync_=reinterpret_cast<decltype(snapshot_sync_)>(::dlsym(cuda_lib_,"cuStreamSynchronize"));
        uint64_t bytes=uint64_t(desktop_pitch_)*height_*3/2;
        if (!alloc || !snapshot_copy_ || !snapshot_sync_ || !bytes || bytes>64u*1024u*1024u ||
            alloc(&snapshot_ptr_,size_t(bytes))!=CUDA_SUCCESS) {snapshot_ptr_=0;PopCtx();return false;}
        if(!RegisterDesktopSecondSlot()){
            pfn_cu_mem_free_(snapshot_ptr_);snapshot_ptr_=0;PopCtx();return false;
        }
        snapshot_bytes_=size_t(bytes);
        PopCtx();return true;
    }
    bool CopyDesktopSnapshot(){
        if(!ready_ || !snapshot_registered_ || snapshot_ext_mem_ || !snapshot_copy_ || !snapshot_sync_ || !PushCtx())return false;
        auto rc=snapshot_copy_(snapshot_ptr_,dev_ptr_,snapshot_bytes_);
        auto synced=snapshot_sync_(nullptr);
        PopCtx();return rc==CUDA_SUCCESS && synced==CUDA_SUCCESS;
    }

    // Serial RGB path: WithDesktopBitstream retires its mapping before the
    // next upload. Complete the transfer before NVENC or source recycling.
    bool UploadDesktopRgb(const uint8_t* pixels, size_t len) {
        if (!desktop_rgb_ || !ready_ || !pixels || len != size_t(desktop_pitch_) * height_ ||
            !PushCtx()) return false;
        const auto upload = reinterpret_cast<CUresult (*)(CUdeviceptr,const void*,size_t)>(
            ::dlsym(cuda_lib_, "cuMemcpyHtoD_v2"));
        const auto sync = reinterpret_cast<CUresult (*)()>(::dlsym(cuda_lib_, "cuCtxSynchronize"));
        const bool ok = upload && sync && upload(dev_ptr_, pixels, len) == CUDA_SUCCESS && sync() == CUDA_SUCCESS;
        PopCtx();
        return ok;
    }

    // Optional native desktop kernel runs inside this encoder's existing CUDA
    // context and writes the same imported NV12 buffer. Never expose the
    // device pointer to a different context or allow VR callers to use it.
    template <typename Fn>
    int WithDesktopCuda(Fn&& fn, bool second=false) {
        if (desktop_rgb_ || !ready_ || !desktop_pitch_ || (second && !snapshot_ext_mem_) || !PushCtx()) return -1;
        struct PopGuard {
            DirectStereoNvenc* self;
            ~PopGuard() { self->PopCtx(); }
        } guard{this};
        return fn(cuda_lib_, second?snapshot_ptr_:dev_ptr_, width_, height_, desktop_pitch_);
    }

    void Shutdown() {
        if (cu_ctx_ && pfn_cu_ctx_push_) {
            pfn_cu_ctx_push_(cu_ctx_);
        }
        if (timeline_stream_ && timeline_sync_) {
            (void)timeline_sync_(timeline_stream_);
        }
        for(auto& sem:stereo_timeline_) {if(sem && timeline_destroy_)timeline_destroy_(sem);sem=nullptr;}
        if (timeline_stream_ && cu_stream_destroy_) {
            (void)cu_stream_destroy_(timeline_stream_);
            timeline_stream_ = nullptr;
        }
        if(snapshot_registered_ && eyes_[0].encoder && nv_fns_.nvEncUnregisterResource)
            nv_fns_.nvEncUnregisterResource(eyes_[0].encoder,snapshot_registered_);
        snapshot_registered_=nullptr;
        if(snapshot_ptr_ && pfn_cu_mem_free_)pfn_cu_mem_free_(snapshot_ptr_);
        snapshot_ptr_=0;snapshot_bytes_=0;
        if(snapshot_ext_mem_ && pfn_cu_destroy_ext_mem_)pfn_cu_destroy_ext_mem_(snapshot_ext_mem_);
        snapshot_ext_mem_=nullptr;
        for (int eye = 0; eye < 2; ++eye) {
            auto& s = eyes_[eye];
            if (s.encoder) {
                if (s.second_registered && nv_fns_.nvEncUnregisterResource)
                    nv_fns_.nvEncUnregisterResource(s.encoder,s.second_registered);
                if (s.registered && nv_fns_.nvEncUnregisterResource) {
                    nv_fns_.nvEncUnregisterResource(s.encoder, s.registered);
                }
                if (s.bitstream && nv_fns_.nvEncDestroyBitstreamBuffer) {
                    nv_fns_.nvEncDestroyBitstreamBuffer(s.encoder, s.bitstream);
                }
                if (nv_fns_.nvEncDestroyEncoder) {
                    nv_fns_.nvEncDestroyEncoder(s.encoder);
                }
            }
            s = {};
        }
        if(stereo_second_ptr_) pfn_cu_mem_free_(stereo_second_ptr_);
        stereo_second_ptr_=0;
        if(stereo_second_mem_) pfn_cu_destroy_ext_mem_(stereo_second_mem_);
        stereo_second_mem_=nullptr;
        if (dev_ptr_ && pfn_cu_mem_free_) {
            pfn_cu_mem_free_(dev_ptr_);
            dev_ptr_ = 0;
        }
        if (ext_mem_ && pfn_cu_destroy_ext_mem_) {
            pfn_cu_destroy_ext_mem_(ext_mem_);
            ext_mem_ = nullptr;
        }
        if (cu_ctx_) {
            if (pfn_cu_ctx_pop_) {
                CUcontext popped = nullptr;
                pfn_cu_ctx_pop_(&popped);
            }
            if (pfn_cu_ctx_destroy_) {
                pfn_cu_ctx_destroy_(cu_ctx_);
            }
            cu_ctx_ = nullptr;
        }
        ready_ = false;
        width_ = 0;
        height_ = 0;
        fps_ = 0;
        codec_ = 0;
        bitrate_kbps_ = 0;
        desktop_10bit_ = false;
        desktop_quality_tier_ = 0;
        intra_refresh_active_ = false;
        temporal_aq_active_ = false;
        active_slices_ = 1;
        io_streams_bound_ = false;
    }

    bool IntraRefreshActive() const { return intra_refresh_active_; }
    bool TemporalAqActive() const { return temporal_aq_active_; }
    uint32_t ActiveSlices() const { return active_slices_; }

private:
    bool RegisterDesktopSecondSlot(){
        NV_ENC_REGISTER_RESOURCE reg{};
        reg.version=NV_ENC_REGISTER_RESOURCE_VER;
        reg.resourceType=NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR;
        reg.width=width_;reg.height=height_;reg.pitch=desktop_pitch_;
        reg.resourceToRegister=reinterpret_cast<void*>(snapshot_ptr_);
        reg.bufferFormat=desktop_10bit_ ? NV_ENC_BUFFER_FORMAT_YUV420_10BIT : NV_ENC_BUFFER_FORMAT_NV12;
        reg.bufferUsage=NV_ENC_INPUT_IMAGE;
        if(nv_fns_.nvEncRegisterResource(eyes_[0].encoder,&reg)!=NV_ENC_SUCCESS)return false;
        snapshot_registered_=reg.registeredResource;
        return true;
    }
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

    // Caller holds the CUDA context until FinishEye retires the mapping.
    bool SubmitEye(int eye, bool force_idr, PendingEye& pending, bool snapshot=false, unsigned slot=0) {
        auto& s = eyes_[eye];
        if (!s.encoder || !s.registered || !s.bitstream) return false;
        NV_ENC_MAP_INPUT_RESOURCE map_params{};
        map_params.version = NV_ENC_MAP_INPUT_RESOURCE_VER;
        map_params.registeredResource = snapshot ? snapshot_registered_ : (slot ? s.second_registered : s.registered);
        if(!map_params.registeredResource) return false;
        if (nv_fns_.nvEncMapInputResource(s.encoder, &map_params) != NV_ENC_SUCCESS)
            return false;
        pending.mapped = map_params.mappedResource;
        if (desktop_rgb_ && map_params.mappedBufferFmt != desktop_rgb_) return false;

        NV_ENC_PIC_PARAMS pic{};
        pic.version = NV_ENC_PIC_PARAMS_VER;
        pic.inputWidth = width_;
        pic.inputHeight = height_;
        pic.inputPitch = desktop_pitch_ ? desktop_pitch_ : (stereo_nv12_pitch_ ? stereo_nv12_pitch_ : width_ * 4u);
        pic.encodePicFlags = force_idr ? (NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS) : 0u;
        pic.frameIdx = s.frame_idx++;
        pic.inputTimeStamp = s.frame_idx;
        pic.inputDuration = 1;
        pic.inputBuffer = pending.mapped;
        pic.outputBitstream = s.bitstream;
        pic.bufferFmt = map_params.mappedBufferFmt;
        pic.pictureStruct = NV_ENC_PIC_STRUCT_FRAME;
        return nv_fns_.nvEncEncodePicture(s.encoder, &pic) == NV_ENC_SUCCESS;
    }

    struct LockedEye {
        BitstreamView view{};
        bool locked=false;
    };

    bool LockEye(int eye,bool submitted,LockedEye& out) {
        if(!submitted)return false;
        auto& s=eyes_[eye];
        NV_ENC_LOCK_BITSTREAM lock{};
        lock.version=NV_ENC_LOCK_BITSTREAM_VER;
        lock.outputBitstream=s.bitstream;
        if(nv_fns_.nvEncLockBitstream(s.encoder,&lock)!=NV_ENC_SUCCESS)return false;
        out.locked=true;
        if(!lock.bitstreamSizeInBytes || !lock.bitstreamBufferPtr)return false;
        out.view.data=static_cast<const uint8_t*>(lock.bitstreamBufferPtr);
        out.view.size=lock.bitstreamSizeInBytes;
        out.view.idr=lock.pictureType==NV_ENC_PIC_TYPE_IDR || lock.pictureType==NV_ENC_PIC_TYPE_I;
        return true;
    }

    bool RetireEye(int eye,PendingEye& pending,LockedEye& out) {
        auto& s=eyes_[eye];
        bool ok=true;
        if(out.locked) {
            ok=nv_fns_.nvEncUnlockBitstream(s.encoder,s.bitstream)==NV_ENC_SUCCESS;
            out={};
        }
        if(pending.mapped) {
            const bool unmapped=nv_fns_.nvEncUnmapInputResource(s.encoder,pending.mapped)==NV_ENC_SUCCESS;
            pending.mapped=nullptr;
            ok=ok && unmapped;
        }
        return ok;
    }

    bool FinishEye(int eye,PendingEye& pending,bool submitted,
                   std::vector<uint8_t>& out_nal,bool& out_is_idr) {
        LockedEye locked{};
        bool ok=LockEye(eye,submitted,locked);
        if(ok) {
            try {
                out_nal.assign(locked.view.data,locked.view.data+locked.view.size);
                out_is_idr=locked.view.idr;
            } catch(...) { ok=false; }
        }
        const bool retired=RetireEye(eye,pending,locked);
        return ok && retired;
    }

    bool PushCtx() {
        return cu_ctx_ && pfn_cu_ctx_push_ && (pfn_cu_ctx_push_(cu_ctx_) == CUDA_SUCCESS);
    }

    void PopCtx() {
        if (pfn_cu_ctx_pop_) {
            CUcontext popped = nullptr;
            pfn_cu_ctx_pop_(&popped);
        }
    }

    bool LoadLibraries() {
        if (libs_loaded_) return true;
        cuda_lib_ = ::dlopen("libcuda.so.1", RTLD_NOW | RTLD_LOCAL);
        if (!cuda_lib_) cuda_lib_ = ::dlopen("/run/opengl-driver/lib/libcuda.so.1", RTLD_NOW | RTLD_LOCAL);
        nvenc_lib_ = ::dlopen("libnvidia-encode.so.1", RTLD_NOW | RTLD_LOCAL);
        if (!nvenc_lib_) nvenc_lib_ = ::dlopen("/run/opengl-driver/lib/libnvidia-encode.so.1", RTLD_NOW | RTLD_LOCAL);
        if (!cuda_lib_ || !nvenc_lib_) return false;

        pfn_cu_init_ = reinterpret_cast<PFN_cuInit>(::dlsym(cuda_lib_, "cuInit"));
        pfn_cu_dev_count_ = reinterpret_cast<PFN_cuDeviceGetCount>(::dlsym(cuda_lib_, "cuDeviceGetCount"));
        pfn_cu_dev_get_ = reinterpret_cast<PFN_cuDeviceGet>(::dlsym(cuda_lib_, "cuDeviceGet"));
        pfn_cu_dev_uuid_ = reinterpret_cast<PFN_cuDeviceGetUuid>(::dlsym(cuda_lib_, "cuDeviceGetUuid"));
        pfn_cu_ctx_create_ = reinterpret_cast<PFN_cuCtxCreate>(::dlsym(cuda_lib_, "cuCtxCreate_v2"));
        pfn_cu_ctx_destroy_ = reinterpret_cast<PFN_cuCtxDestroy>(::dlsym(cuda_lib_, "cuCtxDestroy_v2"));
        pfn_cu_ctx_push_ = reinterpret_cast<PFN_cuCtxPushCurrent>(::dlsym(cuda_lib_, "cuCtxPushCurrent_v2"));
        pfn_cu_ctx_pop_ = reinterpret_cast<PFN_cuCtxPopCurrent>(::dlsym(cuda_lib_, "cuCtxPopCurrent_v2"));
        pfn_cu_import_ext_mem_ = reinterpret_cast<PFN_cuImportExternalMemory>(::dlsym(cuda_lib_, "cuImportExternalMemory"));
        pfn_cu_ext_mem_map_buf_ = reinterpret_cast<PFN_cuExternalMemoryGetMappedBuffer>(::dlsym(cuda_lib_, "cuExternalMemoryGetMappedBuffer"));
        pfn_cu_destroy_ext_mem_ = reinterpret_cast<PFN_cuDestroyExternalMemory>(::dlsym(cuda_lib_, "cuDestroyExternalMemory"));
        pfn_cu_mem_free_ = reinterpret_cast<PFN_cuMemFree>(::dlsym(cuda_lib_, "cuMemFree_v2"));
        pfn_nvenc_create_inst_ = reinterpret_cast<PFN_NvEncodeAPICreateInstance>(
            ::dlsym(nvenc_lib_, "NvEncodeAPICreateInstance"));

        libs_loaded_ = pfn_cu_init_ && pfn_cu_dev_count_ && pfn_cu_dev_get_ &&
                       pfn_cu_ctx_create_ && pfn_cu_ctx_destroy_ && pfn_cu_ctx_push_ &&
                       pfn_cu_ctx_pop_ && pfn_cu_import_ext_mem_ && pfn_cu_ext_mem_map_buf_ &&
                       pfn_cu_destroy_ext_mem_ && pfn_cu_mem_free_ && pfn_nvenc_create_inst_;
        return libs_loaded_;
    }

    bool InitEyeSession(int eye, CUdeviceptr eye_ptr, uint32_t w, uint32_t h, uint32_t fps,
                        uint32_t codec, uint32_t bitrate_kbps, std::string* err_out) {
        auto& s = eyes_[eye];
        NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS open_params{};
        open_params.version = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER;
        open_params.deviceType = NV_ENC_DEVICE_TYPE_CUDA;
        open_params.device = cu_ctx_;
        open_params.apiVersion = NVENCAPI_VERSION;

        NVENCSTATUS st = nv_fns_.nvEncOpenEncodeSessionEx(&open_params, &s.encoder);
        if (st != NV_ENC_SUCCESS || !s.encoder) {
            if (err_out) {
                char buf[96];
                std::snprintf(buf, sizeof(buf), "nvEncOpenEncodeSessionEx failed rc=%d", static_cast<int>(st));
                *err_out = buf;
            }
            return false;
        }

        GUID codec_guid = NV_ENC_CODEC_HEVC_GUID;
        if (codec == kCodecH264) {
            codec_guid = NV_ENC_CODEC_H264_GUID;
        } else if (codec == kCodecAv1) {
            codec_guid = NV_ENC_CODEC_AV1_GUID;
        }
        if (desktop_rgb_) {
            // Enumerations are session- and codec-specific, never inferred from GPU generation.
            if (!nv_fns_.nvEncGetInputFormats || !nv_fns_.nvEncGetEncodeProfileGUIDs) return false;
            NV_ENC_BUFFER_FORMAT formats[64]{};
            GUID profiles[64]{};
            uint32_t count = 0, nprofiles = 0;
            if (nv_fns_.nvEncGetInputFormats(s.encoder, codec_guid, formats, 64, &count) != NV_ENC_SUCCESS ||
                count > 64 || nv_fns_.nvEncGetEncodeProfileGUIDs(s.encoder, codec_guid, profiles, 64,
                &nprofiles) != NV_ENC_SUCCESS || nprofiles > 64) return false;
            const GUID profile = codec == kCodecH264 ? NV_ENC_H264_PROFILE_HIGH_GUID : NV_ENC_HEVC_PROFILE_MAIN_GUID;
            bool input_ok = false, profile_ok = false;
            for (uint32_t i = 0; i < count; ++i) input_ok |= formats[i] == desktop_rgb_;
            for (uint32_t i = 0; i < nprofiles; ++i)
                profile_ok |= std::memcmp(&profiles[i], &profile, sizeof(profile)) == 0;
            if (!input_ok || !profile_ok) return false;
        }
        // P1 + ULTRA_LOW_LATENCY finishes 2x 1600x1600 HEVC eyes in ~3.8 ms (rock-solid 90.0 FPS);
        // P4 + Spatial AQ took ~9.7 ms for 2 eyes, blowing the 11.1 ms 90 Hz budget and dropping to 84 FPS.
        // For desktop streams, caller passes deterministic desktop_quality_tier_ (0 = speed/multi/high-fps/VR,
        // >=1 = quality single <=60 Hz desktop). PICO_DESKTOP_NVENC_PRESET overrides explicitly (p1/p2/p3/p4).
        // Never affect the SteamVR preset.
        const uint32_t safe_fps = fps > 0 ? fps : 90;
        GUID preset_guid = NV_ENC_PRESET_P1_GUID;
        if (desktop_pitch_) {
            preset_guid = (desktop_quality_tier_ >= 1u)
                ? NV_ENC_PRESET_P2_GUID
                : NV_ENC_PRESET_P1_GUID;
            const char* preset = std::getenv("PICO_DESKTOP_NVENC_PRESET");
            if (preset) {
                if (std::strcmp(preset, "p1") == 0 || std::strcmp(preset, "P1") == 0) preset_guid = NV_ENC_PRESET_P1_GUID;
                else if (std::strcmp(preset, "p2") == 0 || std::strcmp(preset, "P2") == 0) preset_guid = NV_ENC_PRESET_P2_GUID;
                else if (std::strcmp(preset, "p3") == 0 || std::strcmp(preset, "P3") == 0) preset_guid = NV_ENC_PRESET_P3_GUID;
                else if (std::strcmp(preset, "p4") == 0 || std::strcmp(preset, "P4") == 0) preset_guid = NV_ENC_PRESET_P4_GUID;
            }
        }
        NV_ENC_TUNING_INFO tuning = NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY;

        NV_ENC_PRESET_CONFIG preset_cfg{};
        preset_cfg.version = NV_ENC_PRESET_CONFIG_VER;
        preset_cfg.presetCfg.version = NV_ENC_CONFIG_VER;
        st = nv_fns_.nvEncGetEncodePresetConfigEx(s.encoder, codec_guid, preset_guid, tuning, &preset_cfg);
        if (st != NV_ENC_SUCCESS) {
            if (err_out) {
                char buf[96];
                std::snprintf(buf, sizeof(buf), "nvEncGetEncodePresetConfigEx failed rc=%d", static_cast<int>(st));
                *err_out = buf;
            }
            return false;
        }

        NV_ENC_CONFIG enc_cfg = preset_cfg.presetCfg;
        enc_cfg.version = NV_ENC_CONFIG_VER;
        const uint32_t default_gop = desktop_pitch_ ? safe_fps * 10u : safe_fps * 4u;
        bool want_gdr = true;
        if (const char* gdr_env = std::getenv("PICO_INTRA_REFRESH")) {
            want_gdr = std::strcmp(gdr_env, "0") != 0;
        }
        uint32_t refresh_cnt = std::max(16u, std::min(60u, safe_fps / 2u));
        if (const char* cnt_env = std::getenv("PICO_INTRA_REFRESH_FRAMES")) {
            const int parsed = std::atoi(cnt_env);
            if (parsed >= 4 && parsed <= 240) refresh_cnt = static_cast<uint32_t>(parsed);
        }
        const uint32_t refresh_period = std::max(
            refresh_cnt * 2u,
            desktop_pitch_ ? safe_fps * 4u : safe_fps * 2u);
        // With GDR (intra-refresh) enabled, NVENC requires NVENC_INFINITE_GOPLENGTH so periodic
        // full-IDR spikes are replaced by rolling intra macroblock/CTU refreshes. Forced IDRs on
        // startup, reconnect, and packet loss still work via NV_ENC_PIC_FLAG_FORCEIDR.
        enc_cfg.gopLength = want_gdr ? NVENC_INFINITE_GOPLENGTH : default_gop;
        enc_cfg.frameIntervalP = 1; // zero B-frames (I/P only -> zero reordering latency)
        enc_cfg.rcParams.rateControlMode = NV_ENC_PARAMS_RC_CBR;
        enc_cfg.rcParams.averageBitRate = bitrate_kbps * 1000u;
        enc_cfg.rcParams.maxBitRate = bitrate_kbps * 1000u;
        enc_cfg.rcParams.vbvBufferSize = (bitrate_kbps * 1000u * (desktop_pitch_ ? 3u : 2u)) / safe_fps;
        enc_cfg.rcParams.vbvInitialDelay = enc_cfg.rcParams.vbvBufferSize;
        enc_cfg.rcParams.zeroReorderDelay = 1;
        enc_cfg.rcParams.lowDelayKeyFrameScale = 2;
        bool want_temporal_aq = false;
        if (desktop_pitch_) {
            enc_cfg.rcParams.enableLookahead = 0;
            enc_cfg.rcParams.lookaheadDepth = 0;
            bool want_aq = (desktop_quality_tier_ >= 1u);
            if (const char* aq = std::getenv("PICO_DESKTOP_NVENC_AQ")) {
                want_aq = std::strcmp(aq, "0") != 0;
            }
            enc_cfg.rcParams.enableAQ = want_aq ? 1 : 0;
            enc_cfg.rcParams.aqStrength = want_aq ? 6 : 0;
            want_temporal_aq = want_aq && codec != kCodecAv1;
            if (const char* taq = std::getenv("PICO_DESKTOP_NVENC_TEMPORAL_AQ")) {
                want_temporal_aq = std::strcmp(taq, "0") != 0 && codec != kCodecAv1;
                if (want_temporal_aq && !enc_cfg.rcParams.enableAQ) {
                    enc_cfg.rcParams.enableAQ = 1;
                    enc_cfg.rcParams.aqStrength = 6;
                }
            }
            enc_cfg.rcParams.enableTemporalAQ = want_temporal_aq ? 1 : 0;
            NV_ENC_MULTI_PASS multi_pass = (desktop_quality_tier_ >= 1u)
                ? NV_ENC_TWO_PASS_QUARTER_RESOLUTION
                : NV_ENC_MULTI_PASS_DISABLED;
            if (const char* mp = std::getenv("PICO_DESKTOP_NVENC_MULTIPASS")) {
                if (std::strcmp(mp, "0") == 0) multi_pass = NV_ENC_MULTI_PASS_DISABLED;
                else if (std::strcmp(mp, "quarter") == 0) multi_pass = NV_ENC_TWO_PASS_QUARTER_RESOLUTION;
                else if (std::strcmp(mp, "full") == 0) multi_pass = NV_ENC_TWO_PASS_FULL_RESOLUTION;
            }
            enc_cfg.rcParams.multiPass = multi_pass;
        }
        uint32_t want_slices = 1;
        if (const char* sl = std::getenv("PICO_NVENC_SLICES")) {
            const int parsed = std::atoi(sl);
            if (parsed > 1) want_slices = static_cast<uint32_t>(std::min(8, parsed));
        }

        if (codec == kCodecH264) {
            enc_cfg.profileGUID = NV_ENC_H264_PROFILE_HIGH_GUID;
            enc_cfg.encodeCodecConfig.h264Config.idrPeriod = enc_cfg.gopLength;
            enc_cfg.encodeCodecConfig.h264Config.repeatSPSPPS = 1;
            if (want_gdr) {
                enc_cfg.encodeCodecConfig.h264Config.enableIntraRefresh = 1;
                enc_cfg.encodeCodecConfig.h264Config.intraRefreshPeriod = refresh_period;
                enc_cfg.encodeCodecConfig.h264Config.intraRefreshCnt = refresh_cnt;
                enc_cfg.encodeCodecConfig.h264Config.outputRecoveryPointSEI = 1;
            }
            if (want_slices > 1) {
                enc_cfg.encodeCodecConfig.h264Config.sliceMode = 3;
                enc_cfg.encodeCodecConfig.h264Config.sliceModeData = want_slices;
            }
            if (desktop_pitch_) enc_cfg.encodeCodecConfig.h264Config.enableFillerDataInsertion = 0;
            enc_cfg.encodeCodecConfig.h264Config.chromaFormatIDC = 1; // YUV 4:2:0
            enc_cfg.encodeCodecConfig.h264Config.h264VUIParameters.colourDescriptionPresentFlag = 1;
            enc_cfg.encodeCodecConfig.h264Config.h264VUIParameters.colourPrimaries = NV_ENC_VUI_COLOR_PRIMARIES_BT709;
            enc_cfg.encodeCodecConfig.h264Config.h264VUIParameters.transferCharacteristics = NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709;
            enc_cfg.encodeCodecConfig.h264Config.h264VUIParameters.colourMatrix = NV_ENC_VUI_MATRIX_COEFFS_BT709;
            enc_cfg.encodeCodecConfig.h264Config.h264VUIParameters.videoSignalTypePresentFlag = 1;
            enc_cfg.encodeCodecConfig.h264Config.h264VUIParameters.videoFullRangeFlag = desktop_limited_ ? 0 : 1;
        } else if (codec == kCodecH265) {
            enc_cfg.profileGUID = desktop_10bit_ ? NV_ENC_HEVC_PROFILE_MAIN10_GUID : NV_ENC_HEVC_PROFILE_MAIN_GUID;
            enc_cfg.encodeCodecConfig.hevcConfig.idrPeriod = enc_cfg.gopLength;
            enc_cfg.encodeCodecConfig.hevcConfig.repeatSPSPPS = 1;
            if (want_gdr) {
                enc_cfg.encodeCodecConfig.hevcConfig.enableIntraRefresh = 1;
                enc_cfg.encodeCodecConfig.hevcConfig.intraRefreshPeriod = refresh_period;
                enc_cfg.encodeCodecConfig.hevcConfig.intraRefreshCnt = refresh_cnt;
                enc_cfg.encodeCodecConfig.hevcConfig.outputRecoveryPointSEI = 1;
            }
            if (want_slices > 1) {
                enc_cfg.encodeCodecConfig.hevcConfig.sliceMode = 3;
                enc_cfg.encodeCodecConfig.hevcConfig.sliceModeData = want_slices;
            }
            if (desktop_pitch_) enc_cfg.encodeCodecConfig.hevcConfig.enableFillerDataInsertion = 0;
            enc_cfg.encodeCodecConfig.hevcConfig.chromaFormatIDC = 1; // YUV 4:2:0
            enc_cfg.encodeCodecConfig.hevcConfig.pixelBitDepthMinus8 = desktop_10bit_ ? 2 : 0;
            enc_cfg.encodeCodecConfig.hevcConfig.hevcVUIParameters.colourDescriptionPresentFlag = 1;
            enc_cfg.encodeCodecConfig.hevcConfig.hevcVUIParameters.colourPrimaries = NV_ENC_VUI_COLOR_PRIMARIES_BT709;
            enc_cfg.encodeCodecConfig.hevcConfig.hevcVUIParameters.transferCharacteristics = NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709;
            enc_cfg.encodeCodecConfig.hevcConfig.hevcVUIParameters.colourMatrix = NV_ENC_VUI_MATRIX_COEFFS_BT709;
            enc_cfg.encodeCodecConfig.hevcConfig.hevcVUIParameters.videoSignalTypePresentFlag = 1;
            enc_cfg.encodeCodecConfig.hevcConfig.hevcVUIParameters.videoFullRangeFlag = desktop_limited_ ? 0 : 1;
        } else if (codec == kCodecAv1) {
            enc_cfg.profileGUID = NV_ENC_AV1_PROFILE_MAIN_GUID;
            enc_cfg.encodeCodecConfig.av1Config.idrPeriod = enc_cfg.gopLength;
            enc_cfg.encodeCodecConfig.av1Config.repeatSeqHdr = 1;
            if (want_gdr) {
                enc_cfg.encodeCodecConfig.av1Config.enableIntraRefresh = 1;
                enc_cfg.encodeCodecConfig.av1Config.intraRefreshPeriod = refresh_period;
                enc_cfg.encodeCodecConfig.av1Config.intraRefreshCnt = refresh_cnt;
            }
            enc_cfg.encodeCodecConfig.av1Config.chromaFormatIDC = 1;
            enc_cfg.encodeCodecConfig.av1Config.inputPixelBitDepthMinus8 = desktop_10bit_ ? 2 : 0;
            enc_cfg.encodeCodecConfig.av1Config.pixelBitDepthMinus8 = desktop_10bit_ ? 2 : 0;
            if (desktop_pitch_) {
                enc_cfg.encodeCodecConfig.av1Config.enableBitstreamPadding = 0;
                enc_cfg.encodeCodecConfig.av1Config.colorPrimaries = NV_ENC_VUI_COLOR_PRIMARIES_BT709;
                enc_cfg.encodeCodecConfig.av1Config.transferCharacteristics = NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709;
                enc_cfg.encodeCodecConfig.av1Config.matrixCoefficients = NV_ENC_VUI_MATRIX_COEFFS_BT709;
                enc_cfg.encodeCodecConfig.av1Config.colorRange = desktop_limited_ ? 0 : 1;
            }
        }

        NV_ENC_INITIALIZE_PARAMS init_params{};
        init_params.version = NV_ENC_INITIALIZE_PARAMS_VER;
        init_params.encodeGUID = codec_guid;
        init_params.presetGUID = preset_guid;
        init_params.encodeWidth = w;
        init_params.encodeHeight = h;
        init_params.darWidth = w;
        init_params.darHeight = h;
        init_params.frameRateNum = fps > 0 ? fps : 90;
        init_params.frameRateDen = 1;
        init_params.enableEncodeAsync = 0; // synchronous ultra-low-latency lock
        init_params.enablePTD = 1;
        init_params.encodeConfig = &enc_cfg;
        init_params.maxEncodeWidth = w;
        init_params.maxEncodeHeight = h;
        init_params.tuningInfo = tuning;
        if (desktop_pitch_ && (codec == kCodecH265 || codec == kCodecAv1)) {
            const char* split = std::getenv("PICO_DESKTOP_NVENC_SPLIT");
            if (!split || std::strcmp(split, "0") != 0) {
                init_params.splitEncodeMode = NV_ENC_SPLIT_AUTO_FORCED_MODE;
            }
        }

        s.enc_cfg = enc_cfg;
        s.init_params = init_params;
        s.init_params.encodeConfig = &s.enc_cfg;

        st = nv_fns_.nvEncInitializeEncoder(s.encoder, &s.init_params);
        if (st != NV_ENC_SUCCESS && s.init_params.splitEncodeMode != NV_ENC_SPLIT_AUTO_MODE) {
            s.init_params.splitEncodeMode = NV_ENC_SPLIT_AUTO_MODE;
            st = nv_fns_.nvEncInitializeEncoder(s.encoder, &s.init_params);
        }
        if (st != NV_ENC_SUCCESS && s.enc_cfg.rcParams.multiPass != NV_ENC_MULTI_PASS_DISABLED) {
            s.enc_cfg.rcParams.multiPass = NV_ENC_MULTI_PASS_DISABLED;
            st = nv_fns_.nvEncInitializeEncoder(s.encoder, &s.init_params);
        }
        if (st != NV_ENC_SUCCESS && want_temporal_aq) {
            want_temporal_aq = false;
            s.enc_cfg.rcParams.enableTemporalAQ = 0;
            st = nv_fns_.nvEncInitializeEncoder(s.encoder, &s.init_params);
        }
        if (st != NV_ENC_SUCCESS && want_slices > 1) {
            want_slices = 1;
            if (codec == kCodecH264) {
                s.enc_cfg.encodeCodecConfig.h264Config.sliceMode = 0;
                s.enc_cfg.encodeCodecConfig.h264Config.sliceModeData = 0;
            } else if (codec == kCodecH265) {
                s.enc_cfg.encodeCodecConfig.hevcConfig.sliceMode = 0;
                s.enc_cfg.encodeCodecConfig.hevcConfig.sliceModeData = 0;
            }
            st = nv_fns_.nvEncInitializeEncoder(s.encoder, &s.init_params);
        }
        if (st != NV_ENC_SUCCESS && want_gdr) {
            want_gdr = false;
            s.enc_cfg.gopLength = default_gop;
            if (codec == kCodecH264) {
                s.enc_cfg.encodeCodecConfig.h264Config.idrPeriod = default_gop;
                s.enc_cfg.encodeCodecConfig.h264Config.enableIntraRefresh = 0;
                s.enc_cfg.encodeCodecConfig.h264Config.intraRefreshPeriod = 0;
                s.enc_cfg.encodeCodecConfig.h264Config.intraRefreshCnt = 0;
                s.enc_cfg.encodeCodecConfig.h264Config.outputRecoveryPointSEI = 0;
            } else if (codec == kCodecH265) {
                s.enc_cfg.encodeCodecConfig.hevcConfig.idrPeriod = default_gop;
                s.enc_cfg.encodeCodecConfig.hevcConfig.enableIntraRefresh = 0;
                s.enc_cfg.encodeCodecConfig.hevcConfig.intraRefreshPeriod = 0;
                s.enc_cfg.encodeCodecConfig.hevcConfig.intraRefreshCnt = 0;
                s.enc_cfg.encodeCodecConfig.hevcConfig.outputRecoveryPointSEI = 0;
            } else if (codec == kCodecAv1) {
                s.enc_cfg.encodeCodecConfig.av1Config.idrPeriod = default_gop;
                s.enc_cfg.encodeCodecConfig.av1Config.enableIntraRefresh = 0;
                s.enc_cfg.encodeCodecConfig.av1Config.intraRefreshPeriod = 0;
                s.enc_cfg.encodeCodecConfig.av1Config.intraRefreshCnt = 0;
            }
            st = nv_fns_.nvEncInitializeEncoder(s.encoder, &s.init_params);
        }
        if (st != NV_ENC_SUCCESS) {
            if (err_out) {
                char buf[96];
                std::snprintf(buf, sizeof(buf), "nvEncInitializeEncoder failed rc=%d", static_cast<int>(st));
                *err_out = buf;
            }
            return false;
        }
        intra_refresh_active_ = want_gdr;
        temporal_aq_active_ = want_temporal_aq;
        active_slices_ = (codec == kCodecH264 || codec == kCodecH265) ? want_slices : 1u;

        // Register zero-copy VRAM CUdeviceptr directly as ABGR (= Vulkan R8G8B8A8_SRGB in LE memory)
        NV_ENC_REGISTER_RESOURCE reg{};
        reg.version = NV_ENC_REGISTER_RESOURCE_VER;
        reg.resourceType = NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR;
        reg.width = w;
        reg.height = h;
        reg.pitch = desktop_pitch_ ? desktop_pitch_ : (stereo_nv12_pitch_ ? stereo_nv12_pitch_ : w * 4u);
        reg.resourceToRegister = reinterpret_cast<void*>(eye_ptr);
        reg.bufferFormat = desktop_rgb_ ? desktop_rgb_
            : (desktop_pitch_ && desktop_10bit_) ? NV_ENC_BUFFER_FORMAT_YUV420_10BIT
            : (desktop_pitch_ || stereo_nv12_pitch_) ? NV_ENC_BUFFER_FORMAT_NV12
            : NV_ENC_BUFFER_FORMAT_ABGR;
        reg.bufferUsage = NV_ENC_INPUT_IMAGE;
        st = nv_fns_.nvEncRegisterResource(s.encoder, &reg);
        if (st != NV_ENC_SUCCESS) {
            if (err_out) {
                char buf[96];
                std::snprintf(buf, sizeof(buf), "nvEncRegisterResource failed rc=%d", static_cast<int>(st));
                *err_out = buf;
            }
            return false;
        }
        s.registered = reg.registeredResource;

        NV_ENC_CREATE_BITSTREAM_BUFFER bs{};
        bs.version = NV_ENC_CREATE_BITSTREAM_BUFFER_VER;
        st = nv_fns_.nvEncCreateBitstreamBuffer(s.encoder, &bs);
        if (st != NV_ENC_SUCCESS) {
            if (err_out) {
                char buf[96];
                std::snprintf(buf, sizeof(buf), "nvEncCreateBitstreamBuffer failed rc=%d", static_cast<int>(st));
                *err_out = buf;
            }
            return false;
        }
        s.bitstream = bs.bitstreamBuffer;
        return true;
    }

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
    NV_ENCODE_API_FUNCTION_LIST nv_fns_{};
    EyeSession eyes_[2]{};

    bool ready_ = false;
    bool desktop_10bit_ = false;
    uint32_t desktop_quality_tier_ = 0;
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

} // namespace pico_nvenc
