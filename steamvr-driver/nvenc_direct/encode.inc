// Out-of-line DirectStereoNvenc frame submission, locking, retirement, and encode entrypoints.
// Included inside namespace pico_nvenc at the bottom of nvenc_direct.h.

template<class Consumer>
inline bool DirectStereoNvenc::WithStereoBitstreams(bool force_idr,unsigned slot,Consumer&& consume) {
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

template<class Consumer>
inline bool DirectStereoNvenc::WithStereoBitstreamsTimeline(
    bool force_idr,unsigned slot,
    uint64_t wait_val,uint64_t signal_val,
    Consumer&& consume) {
    if(!ready_ || desktop_pitch_ || slot>1 || (slot && !stereo_second_ptr_) || !PushCtx())
        return false;
    void* sem = (slot < 2) ? stereo_timeline_[slot] : nullptr;
    void* stream = (sem && EnsureTimelineStream()) ? timeline_stream_ : nullptr;
    bool ok = true;
    if (wait_val > 0) {
        if (!sem || !timeline_wait_ || !timeline_sync_) {
            PopCtx();
            return false;
        }
        TimelineWaitParams params{};
        params.params.value = wait_val;
        static const bool force_host_sync = [] {
            const char* env = std::getenv("PICO_NVENC_TIMELINE_HOST_SYNC");
            return env && std::strcmp(env, "1") == 0;
        }();
        const bool gpu_ordered = io_streams_bound_ && stream != nullptr &&
                                 stream == timeline_stream_ && !force_host_sync;
        ok = timeline_wait_(&sem, &params, 1, stream) == CUDA_SUCCESS &&
             (gpu_ordered || timeline_sync_(stream) == CUDA_SUCCESS);
    }
    PendingEye l{}, r{};
    LockedEye left{}, right{};
    if (ok) {
        const bool submitted_l = SubmitEye(0, force_idr, l, false, slot);
        const bool submitted_r = SubmitEye(1, force_idr, r, false, slot);
        const bool ok_l = LockEye(0, submitted_l, left);
        const bool ok_r = LockEye(1, submitted_r, right);
        ok = ok_l && ok_r;
        if (ok) {
            try { consume(left.view, right.view); }
            catch (...) { ok = false; }
        }
    }
    // Always retire both eyes on every exit path.
    const bool retired_l = RetireEye(0, l, left);
    const bool retired_r = RetireEye(1, r, right);
    bool signaled = true;
    if (signal_val > 0 && ok && retired_l && retired_r) {
        if (!sem || !timeline_signal_) {
            signaled = false;
        } else {
            TimelineSignalParams params{};
            params.params.value = signal_val;
            signaled = timeline_signal_(&sem, &params, 1, stream) == CUDA_SUCCESS;
        }
    }
    PopCtx();
    return ok && retired_l && retired_r && signaled;
}

inline bool DirectStereoNvenc::EncodeStereo(
    bool force_idr,std::vector<uint8_t>& left,std::vector<uint8_t>& right,
    bool& idr_l,bool& idr_r,unsigned slot) {
    left.clear();right.clear();idr_l=idr_r=false;
    return WithStereoBitstreams(force_idr,slot,[&](BitstreamView l,BitstreamView r) {
        left.assign(l.data,l.data+l.size);
        right.assign(r.data,r.data+r.size);
        idr_l=l.idr;idr_r=r.idr;
    });
}

template <typename Consumer>
inline bool DirectStereoNvenc::WithDesktopBitstreamTimeline(
    bool force_idr, bool snapshot,
    uint64_t wait_val, uint64_t signal_val,
    Consumer&& consume, void* wait_event) {
    if (!ready_ || !desktop_pitch_ ||
        (snapshot && !snapshot_registered_) || !PushCtx()) {
        return false;
    }
    const unsigned slot = snapshot ? 1u : 0u;
    void* sem = stereo_timeline_[slot];
    void* stream = (sem && EnsureTimelineStream()) ? timeline_stream_ : nullptr;
    bool ok = true;
    if (wait_event) {
        if (!cu_stream_wait_event_) {
            cu_stream_wait_event_ = reinterpret_cast<decltype(cu_stream_wait_event_)>(
                ::dlsym(cuda_lib_, "cuStreamWaitEvent"));
        }
        if (!cu_event_sync_) {
            cu_event_sync_ = reinterpret_cast<decltype(cu_event_sync_)>(
                ::dlsym(cuda_lib_, "cuEventSynchronize"));
        }
        if (io_streams_bound_ && EnsureTimelineStream() && cu_stream_wait_event_) {
            ok = cu_stream_wait_event_(timeline_stream_, wait_event, 0u) == CUDA_SUCCESS;
        } else if (cu_event_sync_) {
            ok = cu_event_sync_(wait_event) == CUDA_SUCCESS;
        }
    }
    if (ok && wait_val > 0 && sem && timeline_wait_ && timeline_sync_) {
        TimelineWaitParams params{};
        params.params.value = wait_val;
        // When nvEncSetIOCudaStreams bound NVENC input/output to `timeline_stream_`,
        // queuing the external semaphore wait on that same stream orders NVENC on the
        // GPU without stalling the host thread in cuStreamSynchronize.
        static const bool force_host_sync = [] {
            const char* env = std::getenv("PICO_NVENC_TIMELINE_HOST_SYNC");
            return env && std::strcmp(env, "1") == 0;
        }();
        const bool gpu_ordered = io_streams_bound_ && stream == timeline_stream_ && !force_host_sync;
        ok = timeline_wait_(&sem, &params, 1, stream) == CUDA_SUCCESS &&
             (gpu_ordered || timeline_sync_(stream) == CUDA_SUCCESS);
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

template <typename Consumer>
inline bool DirectStereoNvenc::WithDesktopBitstream(bool force_idr, bool snapshot,
                                                    Consumer&& consume, void* wait_event) {
    if (!ready_ || !desktop_pitch_ ||
        (snapshot && !snapshot_registered_) || !PushCtx()) {
        return false;
    }
    bool ok = true;
    if (wait_event) {
        if (!cu_stream_wait_event_) {
            cu_stream_wait_event_ = reinterpret_cast<decltype(cu_stream_wait_event_)>(
                ::dlsym(cuda_lib_, "cuStreamWaitEvent"));
        }
        if (!cu_event_sync_) {
            cu_event_sync_ = reinterpret_cast<decltype(cu_event_sync_)>(
                ::dlsym(cuda_lib_, "cuEventSynchronize"));
        }
        if (io_streams_bound_ && EnsureTimelineStream() && cu_stream_wait_event_) {
            ok = cu_stream_wait_event_(timeline_stream_, wait_event, 0u) == CUDA_SUCCESS;
        } else if (cu_event_sync_) {
            ok = cu_event_sync_(wait_event) == CUDA_SUCCESS;
        }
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
    PopCtx();
    return ok && retired;
}

inline bool DirectStereoNvenc::EncodeEye(
    int eye, bool force_idr, std::vector<uint8_t>& out_nal, bool& out_is_idr, bool snapshot) {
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

inline bool DirectStereoNvenc::UploadDesktopRgb(const uint8_t* pixels, size_t len) {
    if (!desktop_rgb_ || !ready_ || !pixels || len != size_t(desktop_pitch_) * height_ ||
        !PushCtx()) return false;
    const bool ok = pfn_cu_memcpy_htod_ && pfn_cu_ctx_sync_ &&
                    pfn_cu_memcpy_htod_(dev_ptr_, pixels, len) == CUDA_SUCCESS &&
                    pfn_cu_ctx_sync_() == CUDA_SUCCESS;
    PopCtx();
    return ok;
}

template <typename Fn>
inline int DirectStereoNvenc::WithDesktopCuda(Fn&& fn, bool second) {
    if (desktop_rgb_ || !ready_ || !desktop_pitch_ || (second && !snapshot_ext_mem_) || !PushCtx()) return -1;
    struct PopGuard {
        DirectStereoNvenc* self;
        ~PopGuard() { self->PopCtx(); }
    } guard{this};
    return fn(cuda_lib_, second?snapshot_ptr_:dev_ptr_, width_, height_, desktop_pitch_);
}

inline bool DirectStereoNvenc::SubmitEye(
    int eye, bool force_idr, PendingEye& pending, bool snapshot, unsigned slot) {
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

inline bool DirectStereoNvenc::LockEye(int eye,bool submitted,LockedEye& out) {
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

inline bool DirectStereoNvenc::RetireEye(int eye,PendingEye& pending,LockedEye& out) {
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

inline bool DirectStereoNvenc::FinishEye(
    int eye,PendingEye& pending,bool submitted,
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
