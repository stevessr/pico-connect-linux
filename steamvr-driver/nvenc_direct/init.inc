// Out-of-line DirectStereoNvenc initialization, library loading, reconfiguration, and shutdown.
// Included inside namespace pico_nvenc at the bottom of nvenc_direct.h.

inline bool DirectStereoNvenc::Init(
    const uint8_t vk_uuid[16], bool has_uuid,
    int& ext_mem_fd, uint64_t ext_mem_size, uint64_t buf_size,
    uint32_t eye_w, uint32_t eye_h, uint32_t fps,
    uint32_t codec, uint32_t per_eye_bitrate_kbps,
    std::string* err_out, uint32_t desktop_pitch, bool desktop_limited, uint32_t stereo_nv12_pitch,
    NV_ENC_BUFFER_FORMAT packed,
    bool desktop_10bit, uint32_t desktop_quality_tier,
    int desktop_cuda_sched, int desktop_io_streams,
    int desktop_intra_refresh, int vr_cuda_sched) {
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
    desktop_io_streams_ = desktop_pitch_ ? desktop_io_streams : -1;
    desktop_intra_refresh_ = desktop_pitch_ ? desktop_intra_refresh : -1;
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

    // Explicit CUDA driver scheduling policy. Desktop defaults to BLOCKING_SYNC;
    // VR defaults to CU_CTX_SCHED_AUTO unless caller or PICO_VR_CUDA_SCHED overrides.
    unsigned int ctx_flags = 0;
    if (desktop_pitch_) {
        if (desktop_cuda_sched == 0 || desktop_cuda_sched == 1 ||
            desktop_cuda_sched == 2 || desktop_cuda_sched == 4) {
            ctx_flags = static_cast<unsigned int>(desktop_cuda_sched);
        } else {
            ctx_flags = 4; // CU_CTX_SCHED_BLOCKING_SYNC
            const char* sched = std::getenv("PICO_DESKTOP_CUDA_SCHED");
            if (sched && std::strcmp(sched, "auto") == 0) ctx_flags = 0; // CU_CTX_SCHED_AUTO
            else if (sched && std::strcmp(sched, "spin") == 0) ctx_flags = 1; // CU_CTX_SCHED_SPIN
            else if (sched && std::strcmp(sched, "yield") == 0) ctx_flags = 2; // CU_CTX_SCHED_YIELD
            else if (sched && std::strcmp(sched, "blocking") == 0) ctx_flags = 4; // CU_CTX_SCHED_BLOCKING_SYNC
        }
    } else if (vr_cuda_sched == 0 || vr_cuda_sched == 1 ||
               vr_cuda_sched == 2 || vr_cuda_sched == 4) {
        ctx_flags = static_cast<unsigned int>(vr_cuda_sched);
    } else if (const char* sched = std::getenv("PICO_VR_CUDA_SCHED")) {
        if (std::strcmp(sched, "auto") == 0) ctx_flags = 0;
        else if (std::strcmp(sched, "spin") == 0) ctx_flags = 1;
        else if (std::strcmp(sched, "yield") == 0) ctx_flags = 2;
        else if (std::strcmp(sched, "blocking") == 0) ctx_flags = 4;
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

inline bool DirectStereoNvenc::ReconfigureBitrate(uint32_t new_per_eye_bitrate_kbps) {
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

inline void DirectStereoNvenc::Shutdown() {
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
    desktop_intra_refresh_ = -1;
    intra_refresh_active_ = false;
    temporal_aq_active_ = false;
    active_slices_ = 1;
    io_streams_bound_ = false;
}

inline bool DirectStereoNvenc::PushCtx() {
    return cu_ctx_ && pfn_cu_ctx_push_ && (pfn_cu_ctx_push_(cu_ctx_) == CUDA_SUCCESS);
}

inline void DirectStereoNvenc::PopCtx() {
    if (pfn_cu_ctx_pop_) {
        CUcontext popped = nullptr;
        pfn_cu_ctx_pop_(&popped);
    }
}

inline bool DirectStereoNvenc::LoadLibraries() {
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
    pfn_cu_memcpy_htod_ = reinterpret_cast<PFN_cuMemcpyHtoD>(::dlsym(cuda_lib_, "cuMemcpyHtoD_v2"));
    pfn_cu_ctx_sync_ = reinterpret_cast<PFN_cuCtxSynchronize>(::dlsym(cuda_lib_, "cuCtxSynchronize"));
    pfn_nvenc_create_inst_ = reinterpret_cast<PFN_NvEncodeAPICreateInstance>(
        ::dlsym(nvenc_lib_, "NvEncodeAPICreateInstance"));

    libs_loaded_ = pfn_cu_init_ && pfn_cu_dev_count_ && pfn_cu_dev_get_ &&
                   pfn_cu_ctx_create_ && pfn_cu_ctx_destroy_ && pfn_cu_ctx_push_ &&
                   pfn_cu_ctx_pop_ && pfn_cu_import_ext_mem_ && pfn_cu_ext_mem_map_buf_ &&
                   pfn_cu_destroy_ext_mem_ && pfn_cu_mem_free_ && pfn_nvenc_create_inst_;
    return libs_loaded_;
}

inline bool DirectStereoNvenc::InitEyeSession(
    int eye, CUdeviceptr eye_ptr, uint32_t w, uint32_t h, uint32_t fps,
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
    } else if (desktop_pitch_ && (desktop_intra_refresh_ == 0 || desktop_intra_refresh_ == 1)) {
        want_gdr = desktop_intra_refresh_ != 0;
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
        enc_cfg.encodeCodecConfig.h264Config.enableFillerDataInsertion = 0;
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
        enc_cfg.encodeCodecConfig.hevcConfig.enableFillerDataInsertion = 0;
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
        enc_cfg.encodeCodecConfig.av1Config.enableBitstreamPadding = 0;
        if (desktop_pitch_) {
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
