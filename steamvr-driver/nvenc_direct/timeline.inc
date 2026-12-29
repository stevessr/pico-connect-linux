// Out-of-line DirectStereoNvenc external slot registration and CUDA timeline semaphore helpers.
// Included inside namespace pico_nvenc at the bottom of nvenc_direct.h.

inline bool DirectStereoNvenc::EnableStereoSecondSlot(int& fd, uint64_t allocation, uint64_t bytes) {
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

inline bool DirectStereoNvenc::EnsureTimelineStream() {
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

inline bool DirectStereoNvenc::BindIoCudaStreams() {
    if (io_streams_bound_) return true;
    // Default on for desktop timeline sessions (measured +7%..+13% throughput);
    // keep stereo VR opt-in via PICO_NVENC_IO_STREAMS=1 until live-verified.
    if (desktop_pitch_) {
        if (desktop_io_streams_ == 0) return false;
        if (desktop_io_streams_ != 1) {
            const char* env = std::getenv("PICO_NVENC_IO_STREAMS");
            if (env && std::strcmp(env, "0") == 0) return false;
        }
    } else {
        const char* env = std::getenv("PICO_NVENC_IO_STREAMS");
        if (!env || std::strcmp(env, "1") != 0) return false;
    }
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

inline bool DirectStereoNvenc::ImportStereoTimeline(unsigned slot,int& fd) {
    if(!ready_||desktop_pitch_||slot>1||fd<0||stereo_timeline_[slot]||!PushCtx())return false;
    timeline_import_=reinterpret_cast<decltype(timeline_import_)>(::dlsym(cuda_lib_,"cuImportExternalSemaphore"));
    timeline_wait_=reinterpret_cast<decltype(timeline_wait_)>(::dlsym(cuda_lib_,"cuWaitExternalSemaphoresAsync"));
    timeline_signal_=reinterpret_cast<decltype(timeline_signal_)>(::dlsym(cuda_lib_,"cuSignalExternalSemaphoresAsync"));
    timeline_destroy_=reinterpret_cast<decltype(timeline_destroy_)>(::dlsym(cuda_lib_,"cuDestroyExternalSemaphore"));
    timeline_sync_=reinterpret_cast<decltype(timeline_sync_)>(::dlsym(cuda_lib_,"cuStreamSynchronize"));
    cu_stream_wait_event_=reinterpret_cast<decltype(cu_stream_wait_event_)>(::dlsym(cuda_lib_,"cuStreamWaitEvent"));
    cu_event_sync_=reinterpret_cast<decltype(cu_event_sync_)>(::dlsym(cuda_lib_,"cuEventSynchronize"));
    bool ok=false;
    if(timeline_import_&&timeline_wait_&&timeline_signal_&&timeline_destroy_&&timeline_sync_) {
        TimelineHandleDesc desc{};desc.type=kTimelineFdType;desc.handle.fd=fd;
        ok=timeline_import_(&stereo_timeline_[slot],&desc)==CUDA_SUCCESS;
        if(ok){fd=-1;if(EnsureTimelineStream())(void)BindIoCudaStreams();}else stereo_timeline_[slot]=nullptr;
    }
    PopCtx();return ok;
}

inline bool DirectStereoNvenc::WaitStereoTimeline(unsigned slot,uint64_t value) {
    if(slot>1||!value||!stereo_timeline_[slot]||!PushCtx())return false;
    TimelineWaitParams params{};params.params.value=value;
    void* stream=EnsureTimelineStream()?timeline_stream_:nullptr;
    // NVENC is a separate engine, not an ordinary CUDA stream kernel.
    // Complete the wait on a dedicated non-blocking stream before mapping/submitting.
    bool ok=timeline_wait_(&stereo_timeline_[slot],&params,1,stream)==CUDA_SUCCESS;
    if(ok)ok=timeline_sync_(stream)==CUDA_SUCCESS;
    PopCtx();return ok;
}

inline bool DirectStereoNvenc::SignalStereoTimeline(unsigned slot,uint64_t value) {
    if(slot>1||!value||!stereo_timeline_[slot]||!PushCtx())return false;
    TimelineSignalParams params{};params.params.value=value;
    void* stream=EnsureTimelineStream()?timeline_stream_:nullptr;
    // Enqueue the GPU semaphore signal without stalling the host; Vulkan waits on the GPU.
    bool ok=timeline_signal_(&stereo_timeline_[slot],&params,1,stream)==CUDA_SUCCESS;
    PopCtx();return ok;
}

inline bool DirectStereoNvenc::ImportDesktopTimeline(unsigned slot, int& fd) {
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

inline bool DirectStereoNvenc::EnableDesktopExternalSlot(int& fd, uint64_t allocation, uint64_t bytes) {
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

inline bool DirectStereoNvenc::EnableDesktopSnapshot() {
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

inline bool DirectStereoNvenc::CopyDesktopSnapshot() {
    if(!ready_ || !snapshot_registered_ || snapshot_ext_mem_ || !snapshot_copy_ || !snapshot_sync_ || !PushCtx())return false;
    auto rc=snapshot_copy_(snapshot_ptr_,dev_ptr_,snapshot_bytes_);
    auto synced=snapshot_sync_(nullptr);
    PopCtx();return rc==CUDA_SUCCESS && synced==CUDA_SUCCESS;
}

inline bool DirectStereoNvenc::RegisterDesktopSecondSlot() {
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
