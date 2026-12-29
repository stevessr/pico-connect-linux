// ProcessEncodeJobLocked() setup: layers, sizing, gaze, backend & DMA-BUF selection (part 2/4 of encode_worker.inc).
// Continues in process_record.inc; included in order by ../encode_worker.inc.

bool LinuxDirectModeVulkan::ProcessEncodeJobLocked(const EncodeJob& job, int64_t* out_aadt_us, int64_t* out_nvenc_us,
                                                   const VulkanWriterTimelineBatch* writer_waits) {
    struct ResolvedLayer {
        ImportedTex tl{};
        ImportedTex tr{};
        vr::VRTextureBounds_t left_bounds{0.0f, 0.0f, 1.0f, 1.0f};
        vr::VRTextureBounds_t right_bounds{0.0f, 0.0f, 1.0f, 1.0f};
        VkImageView view_l = VK_NULL_HANDLE;
        VkImageView view_r = VK_NULL_HANDLE;
    };
    ResolvedLayer resolved_layers[kMaxStreamLayers]{};
    uint32_t resolved_cnt = 0;
    {
        std::lock_guard<std::mutex> plk(present_mu_);
        if (!ready_ || job.generation != swap_generation_ || job.layer_count == 0) return false;
        const uint32_t n = std::min(job.layer_count, kMaxStreamLayers);
        for (uint32_t li = 0; li < n; ++li) {
            auto it_l = textures_.find(job.layers[li].left_handle);
            auto it_r = textures_.find(job.layers[li].right_handle);
            if (it_l == textures_.end() || it_r == textures_.end()) {
                if (li == 0) return false;
                continue;
            }
            resolved_layers[resolved_cnt].tl = it_l->second;
            resolved_layers[resolved_cnt].tr = it_r->second;
            resolved_layers[resolved_cnt].left_bounds = job.layers[li].left_bounds;
            resolved_layers[resolved_cnt].right_bounds = job.layers[li].right_bounds;
            ++resolved_cnt;
        }
        if (resolved_cnt == 0) return false;
    }
    if(!RetireCaptureFenceLocked(UINT64_MAX))return false;
    const ImportedTex* tl = &resolved_layers[0].tl;
    const ImportedTex* tr = &resolved_layers[0].tr;

    const uint32_t cur_enc_codec = job.enc_codec;
    const uint32_t cur_enc_bitrate_kbps = job.enc_bitrate_kbps;
    const uint32_t cur_enc_fps = job.enc_fps;
    const uint32_t cur_idr_seq = job.idr_seq;
    const uint32_t aadt_mode = (job.aadt_mode <= 2u) ? job.aadt_mode : 0u;
    const pico_dp::DpEyeMetadata& cur_meta_l = job.meta_l;
    const pico_dp::DpEyeMetadata& cur_meta_r = job.meta_r;
    const EncodeJob::Layer* active = &job.layers[0];

    auto span_dim = [](uint32_t full, float mn, float mx) -> uint32_t {
        float span = std::fabs(std::clamp(mx, 0.0f, 1.0f) - std::clamp(mn, 0.0f, 1.0f));
        if (span < 1e-4f) return full;
        return std::max<uint32_t>(4u, static_cast<uint32_t>(std::lround(span * static_cast<float>(full))));
    };
    uint32_t l_w = span_dim(tl->width, active->left_bounds.uMin, active->left_bounds.uMax);
    uint32_t l_h = span_dim(tl->height, active->left_bounds.vMin, active->left_bounds.vMax);
    uint32_t r_w = span_dim(tr->width, active->right_bounds.uMin, active->right_bounds.uMax);
    uint32_t r_h = span_dim(tr->height, active->right_bounds.vMin, active->right_bounds.vMax);
    uint32_t src_eye_w = std::min(l_w, r_w);
    uint32_t src_eye_h = std::min(l_h, r_h);
    if (src_eye_w < 4 || src_eye_h < 4) return false;

    // Streaming mode: HMD `AADTModuleGLES` (`PipeConfig[0] = 4`) ALWAYS runs ET-AADT +
    // `CalculateExpansionUV` expansion on incoming video frames. Pre-compressing each eye on
    // the GPU with the exact mathematical inverse (`stream_aadt.frag`) both eliminates lens
    // warp/magnification distortion AND reduces pixel count by 4x (5.76x for render_w >= 3000)
    // while preserving 1:1 native sharpness in the fovea!
    const uint32_t tgt_w = target_eye_w_.load(std::memory_order_relaxed);
    const uint32_t tgt_h = target_eye_h_.load(std::memory_order_relaxed);
    const uint32_t render_w = (tgt_w >= 320) ? tgt_w : src_eye_w;
    const uint32_t render_h = (tgt_h >= 320) ? tgt_h : src_eye_h;
    const bool aadt_large = (render_w >= kAadtHighResThreshold);
    const bool can_aadt = has_graphics_queue_ && EnsureStreamAadtPipelineLocked();

    uint32_t eye_w;
    uint32_t eye_h;
    if (aadt_mode == 2u && can_aadt) {
        eye_w = render_w;
        eye_h = render_h;
    } else if (aadt_mode == 1u && can_aadt) {
        eye_w = CalcFixedAadtDim(render_w, aadt_large);
        eye_h = CalcFixedAadtDim(render_h, aadt_large);
    } else {
        eye_w = can_aadt ? CalcStreamAadtDim(render_w, aadt_large) : src_eye_w;
        eye_h = can_aadt ? CalcStreamAadtDim(render_h, aadt_large) : src_eye_h;
        if (!can_aadt && tgt_w >= 320 && tgt_h >= 320 && (eye_w > tgt_w || eye_h > tgt_h)) {
            eye_w = std::min(eye_w, tgt_w) & ~1u;
            eye_h = std::min(eye_h, tgt_h) & ~1u;
        }
    }
    size_t bytes = static_cast<size_t>(eye_w) * 2u * 4u * static_cast<size_t>(eye_h);
    if (bytes > kShmSlotCapacity) {
        double scale = std::sqrt(static_cast<double>(kShmSlotCapacity) / static_cast<double>(bytes));
        eye_w = std::max<uint32_t>(4u, static_cast<uint32_t>(std::floor(eye_w * scale)) & ~1u);
        eye_h = std::max<uint32_t>(4u, static_cast<uint32_t>(std::floor(eye_h * scale)) & ~1u);
        bytes = static_cast<size_t>(eye_w) * 2u * 4u * static_cast<size_t>(eye_h);
    }
    uint32_t total_w = eye_w * 2u;
    uint32_t stride = total_w * 4u;
    if (eye_w < 4 || eye_h < 4 || bytes > kShmSlotCapacity) return false;

    // ET-AADT warp centre. Following the eye-tracking gaze keeps whatever the user looks at
    // at full detail, as the official PICO Connect does; locked to (0.5, 0.5) the sharp
    // region stays in the middle and looking elsewhere shows the ~4x compressed periphery.
    // The same gaze goes into the frame header (GazePoint2D), so the headset expands with it.
    float used_gaze_l[2] = {0.5f, 0.5f};
    float used_gaze_r[2] = {0.5f, 0.5f};
    if (StreamLiveGazeEnabled()) {
        SanitizeStreamGaze(cur_meta_l.gaze, used_gaze_l);
        SanitizeStreamGaze(cur_meta_r.gaze, used_gaze_r);
        // Ignore eye-tracker noise and microsaccades (~2 deg): the sharp region is far wider,
        // and re-warping on every small wobble only makes the periphery shimmer and costs
        // bitrate as inter prediction breaks.
        const bool moved_l = HoldStreamGaze(stream_gaze_hold_l_, used_gaze_l);
        const bool moved_r = HoldStreamGaze(stream_gaze_hold_r_, used_gaze_r);
        if (moved_l || moved_r) {
            stream_gaze_moves_.fetch_add(1, std::memory_order_relaxed);
            LogStreamGazeMove(used_gaze_l, used_gaze_r, cur_meta_l.gaze, cur_meta_r.gaze);
        }
    }

    // Zero-copy in-VRAM Vulkan -> CUDA -> NVENC direct hardware encoding path!
    // Eliminates FFmpeg subprocesses, OS pipes, and all 6 CPU pixel copies.
    const auto fused_now = std::chrono::steady_clock::now();
    const bool layer_count_supported = resolved_cnt == job.layer_count &&
        resolved_cnt > 0 && resolved_cnt <= kFusedNv12Layers;
    if (!layer_count_supported)
        fused_retry_after_ = fused_now + std::chrono::seconds(3);
    VkImageView fused_views[2][kFusedNv12Layers]{};
    const auto supported_fused_format = [](VkFormat f) {
        return f == VK_FORMAT_R8G8B8A8_SRGB || f == VK_FORMAT_B8G8R8A8_SRGB ||
               f == VK_FORMAT_R8G8B8A8_UNORM || f == VK_FORMAT_B8G8R8A8_UNORM ||
               f == VK_FORMAT_A8B8G8R8_UNORM_PACK32;
    };
    const auto fused_layout = pico_nv12::MakeStereoLayout(eye_w, eye_h);
    bool want_fused = perf_options_.fused &&
        !fused_failed_ && fused_now >= fused_retry_after_ && can_aadt &&
        layer_count_supported &&
        (cur_enc_codec == 1 || cur_enc_codec == 2) && fused_layout &&
        EnsureFusedNv12PipelineLocked();
    if (want_fused) {
        for (uint32_t li=0;li<resolved_cnt;++li) {
            const auto& layer=resolved_layers[li];
            if (!supported_fused_format(layer.tl.format) || !supported_fused_format(layer.tr.format)) {
                want_fused=false; break;
            }
            fused_views[0][li]=GetOrCreateStreamEyeViewLocked(layer.tl.image,layer.tl.format);
            fused_views[1][li]=GetOrCreateStreamEyeViewLocked(layer.tr.image,layer.tr.format);
            if (!fused_views[0][li] || !fused_views[1][li]) {want_fused=false;break;}
        }
        if (!want_fused) fused_retry_after_=fused_now+std::chrono::seconds(3);
    }
    const uint32_t fused_pitch = fused_layout.pitch;
    bool use_fused = want_fused &&
        EnsureNvencExportLocked(eye_w, eye_h, cur_enc_fps, cur_enc_codec, cur_enc_bitrate_kbps, fused_pitch);
    if (want_fused && !use_fused) fused_failed_ = true;
    const bool try_nvenc = use_fused ||
        (can_aadt && (cur_enc_codec >= 1 && cur_enc_codec <= 3) &&
        EnsureNvencExportLocked(eye_w, eye_h, cur_enc_fps, cur_enc_codec, cur_enc_bitrate_kbps));
    const bool use_async = use_fused && nvenc_second_buf_ != VK_NULL_HANDLE;
    const bool adapt_frame=adaptive_sampling_ && timestamp_pool_ && use_fused && resolved_cnt==1;
    const std::array<uint32_t,5> quality_key{eye_w,eye_h,cur_enc_fps,aadt_mode,resolved_cnt};
    if(!adapt_frame || quality_key!=quality_key_) { sampling_quality_.Reset();quality_key_=quality_key; }
    const unsigned variant_mask=use_fused && resolved_cnt==1 && aadt_mode<3?
        FusedVariantMaskLocked(aadt_mode):1u;
    const bool tune_frame=autotune_tiles_ && timestamp_pool_ && variant_mask!=1u;
    // Compare like-for-like geometry and source formats; reset on session changes.
    const std::array<uint32_t,17> tune_key{variant_mask,eye_w,eye_h,src_eye_w,src_eye_h,cur_enc_fps,aadt_mode,
        uint32_t(aadt_large),uint32_t(use_async),uint32_t(fused_lut_pipe_!=VK_NULL_HANDLE),
        uint32_t(aadt_mode<3 && fused_mode_pipes_[aadt_mode]!=VK_NULL_HANDLE),
        static_cast<uint32_t>(tl->format),static_cast<uint32_t>(tr->format),
        static_cast<uint32_t>(tl->width),static_cast<uint32_t>(tl->height),
        static_cast<uint32_t>(tr->width),static_cast<uint32_t>(tr->height)};
    if(tune_frame && tune_key!=tile_tune_key_) {
        tile_tuner_.Reset(variant_mask);tile_tune_key_=tune_key;sampling_quality_.Reset();
        tile_record_key_=pico_nv12::CacheHash(tune_key.data(),sizeof(tune_key));
        pico_nv12::TuneRecord saved{};
        if(tile_cache_.Find(tile_record_key_,saved) && (variant_mask&(1u<<saved.choice))) {
            tile_tuner_.Restore(saved.choice,saved.primary,saved.alternate);
            if(auto* log=vr::VRDriverLog())log->Log("[pico_linux] Tile autotune: restored cached result\n");
        }
    }
    const bool tuning=tune_frame && !tile_tuner_.Done();
    const unsigned frame_variant=tune_frame?tile_tuner_.Choice():0u;
    const bool frame_wide=fused_primary_wide_!=bool(frame_variant&1u);
    fused_frame_warp_=fused_warp_active_!=bool(frame_variant&2u);
    fused_tile_w_=frame_wide?64u:32u;fused_tile_h_=frame_wide?8u:16u;
    // Hold full sampling quality during measurement; adaptation resumes after selection.
    const unsigned sample_quality=adapt_frame && !tuning?sampling_quality_.Level():0u;
    pico_nv12::AxisKey axis_pending[2]{};
    bool axis_generated[2]{};
    if (!use_async) { DrainAsyncNvencLocked(); async_wait_us_=0; }
    const unsigned encode_slot = use_async ? next_nvenc_slot_ : 0u;
    const VkBuffer fused_buffer = encode_slot ? nvenc_second_buf_ : nvenc_export_buf_;
    const uint32_t res_w = try_nvenc ? eye_w : total_w;
    const uint32_t res_h = try_nvenc ? (eye_h * 2u) : eye_h;

    if (!try_nvenc && !shm_ptr_) return false;

    // Determine if we run GPU AADT shader pass, fallback blit, or direct 4-BPP copy
    auto is_identity_bounds = [](const vr::VRTextureBounds_t& b) {
        return std::fabs(b.uMin - 0.0f) < 1e-4f && std::fabs(b.uMax - 1.0f) < 1e-4f &&
               std::fabs(b.vMin - 0.0f) < 1e-4f && std::fabs(b.vMax - 1.0f) < 1e-4f;
    };
    const bool same_image = (tl->image == tr->image);
    const bool resized = (eye_w != src_eye_w) || (eye_h != src_eye_h);

    // Plain-copy mode can bypass the intermediate render target entirely.
    // Only exact, full-size RGBA8 sRGB eyes with no overlays or crop qualify.
    const bool direct_eye_copy = try_nvenc && !use_fused && aadt_mode == 2u &&
        resolved_cnt == 1u && !same_image && !resized &&
        tl->width == eye_w && tl->height == eye_h &&
        tr->width == eye_w && tr->height == eye_h &&
        tl->format == VK_FORMAT_R8G8B8A8_SRGB && tr->format == VK_FORMAT_R8G8B8A8_SRGB &&
        is_identity_bounds(active->left_bounds) && is_identity_bounds(active->right_bounds);
    bool use_aadt = false;
    uint32_t aadt_layer_cnt = 0;
    if (!use_fused && !direct_eye_copy && can_aadt && EnsureResolveImageLocked(res_w, res_h) && resolve_fb_ != VK_NULL_HANDLE) {
        for (uint32_t li = 0; li < resolved_cnt; ++li) {
            VkImageView vl = GetOrCreateStreamEyeViewLocked(
                resolved_layers[li].tl.image, resolved_layers[li].tl.format);
            VkImageView vr_view = GetOrCreateStreamEyeViewLocked(
                resolved_layers[li].tr.image, resolved_layers[li].tr.format);
            if (vl == VK_NULL_HANDLE || vr_view == VK_NULL_HANDLE) {
                if (li == 0) {
                    aadt_layer_cnt = 0;
                    break;
                }
                continue;
            }
            if (aadt_layer_cnt != li) {
                resolved_layers[aadt_layer_cnt] = resolved_layers[li];
            }
            resolved_layers[aadt_layer_cnt].view_l = vl;
            resolved_layers[aadt_layer_cnt].view_r = vr_view;
            ++aadt_layer_cnt;
        }
        use_aadt = (aadt_layer_cnt > 0);
    }
    const bool use_nvenc = try_nvenc && (use_fused || use_aadt || direct_eye_copy);
    const bool need_blit =
        !use_fused && !use_aadt && !direct_eye_copy &&
        (same_image || resized ||
         !Is4BppFormat(tl->format) || !Is4BppFormat(tr->format) ||
         (IsBgraFormat(tl->format) != IsBgraFormat(tr->format)) ||
         !is_identity_bounds(active->left_bounds) || !is_identity_bounds(active->right_bounds));

    const bool use_blit = need_blit && has_graphics_queue_ && pfn_cmd_blit_img_ &&
                          EnsureResolveImageLocked(total_w, eye_h);
    if (!use_fused && !use_aadt && !use_blit && (resized || !Is4BppFormat(tl->format) || !Is4BppFormat(tr->format))) {
        return false;
    }
    if (!use_fused && !use_aadt && !use_blit && (eye_w > tl->width || eye_h > tl->height || eye_w > tr->width || eye_h > tr->height)) {
        return false;
    }

    if (dmabuf_reset_pending_.exchange(false, std::memory_order_acq_rel)) {
        CloseDmabufSocketLocked();
        dmabuf_rejected_ = false;
    }
    const bool dmabuf_is_bgra = !use_aadt && !use_blit && IsBgraFormat(tl->format);
    static const bool env_dmabuf_nv12 = [] {
        const char* v = std::getenv("PICO_VR_DMABUF_NV12");
        return !v || std::strcmp(v, "0") != 0;
    }();
    bool want_dmabuf_nv12 = !use_nvenc && env_dmabuf_nv12 && perf_options_.fused &&
        can_aadt && layer_count_supported && fused_layout && EnsureFusedNv12PipelineLocked();
    if (want_dmabuf_nv12) {
        for (uint32_t li = 0; li < resolved_cnt; ++li) {
            const auto& layer = resolved_layers[li];
            if (!supported_fused_format(layer.tl.format) || !supported_fused_format(layer.tr.format)) {
                want_dmabuf_nv12 = false; break;
            }
            fused_views[0][li] = GetOrCreateStreamEyeViewLocked(layer.tl.image, layer.tl.format);
            fused_views[1][li] = GetOrCreateStreamEyeViewLocked(layer.tr.image, layer.tr.format);
            if (!fused_views[0][li] || !fused_views[1][li]) { want_dmabuf_nv12 = false; break; }
        }
    }
    bool use_dmabuf = false;
    bool dmabuf_is_nv12 = false;
    uint32_t dmabuf_slot = 0;
    if (!use_nvenc && TryConnectDmabufSocketLocked() && DrainDmabufAcksLocked()) {
        bool export_ok = false;
        if (want_dmabuf_nv12 && EnsureDmabufNv12ExportLocked(eye_w, eye_h)) {
            dmabuf_is_nv12 = true;
            export_ok = true;
        } else if (EnsureDmabufExportLocked(total_w, eye_h, dmabuf_is_bgra)) {
            export_ok = true;
        }
        if (export_ok && (dmabuf_sent_init_ || SendDmabufInitLocked())) {
            if (!dmabuf_slot_busy_[dmabuf_next_slot_]) {
                dmabuf_slot = dmabuf_next_slot_;
                use_dmabuf = true;
            } else if (!dmabuf_slot_busy_[1u - dmabuf_next_slot_]) {
                dmabuf_slot = 1u - dmabuf_next_slot_;
                use_dmabuf = true;
            } else {
                struct pollfd pfd{};
                pfd.fd = dmabuf_sock_;
                pfd.events = POLLIN;
                const int pr = ::poll(&pfd, 1, 2);
                if (pr > 0 && DrainDmabufAcksLocked()) {
                    if (!dmabuf_slot_busy_[dmabuf_next_slot_]) {
                        dmabuf_slot = dmabuf_next_slot_;
                        use_dmabuf = true;
                    } else if (!dmabuf_slot_busy_[1u - dmabuf_next_slot_]) {
                        dmabuf_slot = 1u - dmabuf_next_slot_;
                        use_dmabuf = true;
                    }
                }
                if (!use_dmabuf && dmabuf_sock_ >= 0) {
                    return false; // Drop cleanly instead of stalling vrcompositor
                }
            }
        }
    }
    if (use_dmabuf && dmabuf_is_nv12) {
        use_fused = true;
        use_aadt = false;
    }
    if (!use_nvenc && !use_dmabuf && !shm_ptr_) return false;

    if (!logged_first_present_) {
        logged_first_present_ = true;
        if (auto* log = vr::VRDriverLog()) {
            char msg[416];
            std::snprintf(
                msg, sizeof(msg),
                "[pico_linux] Present first frame: tl=%ux%u(fmt=%d) tr=%ux%u render=%ux%u eye=%ux%u aadt=%d(large=%d) aadt_mode=%u nvenc=%d(codec=%u,%ukbps) dmabuf=%d blit=%d direct_copy=%d fused_nv12=%d fused_layers=%u raw_gazeL=[%.3f,%.3f] raw_gazeR=[%.3f,%.3f]\n",
                tl->width, tl->height, static_cast<int>(tl->format),
                tr->width, tr->height, render_w, render_h, eye_w, eye_h,
                use_aadt ? 1 : 0, aadt_large ? 1 : 0, aadt_mode,
                use_nvenc ? 1 : 0, cur_enc_codec, cur_enc_bitrate_kbps,
                use_dmabuf ? 1 : 0, use_blit ? 1 : 0,
                direct_eye_copy ? 1 : 0, use_fused ? 1 : 0, use_fused ? resolved_cnt : 0u,
                cur_meta_l.gaze[0], cur_meta_l.gaze[1], cur_meta_r.gaze[0], cur_meta_r.gaze[1]);
            log->Log(msg);
        }
    }
    if (!use_nvenc && !use_dmabuf && !EnsureStagingLocked(bytes)) return false;
