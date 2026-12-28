// Out-of-line LinuxDirectModeVulkan method definitions (encode_worker.inc).
// Included at the bottom of direct_mode_vulkan.inc inside the anonymous namespace.

void LinuxDirectModeVulkan::EncodeWorkerLoop() {
    ConfigureRealtimeMediaThread("vr-encode-worker");
    pico_nv12::CaptureCatchUp catch_up;
    uint32_t stat_superseded = 0;
    auto stat_window_start = std::chrono::steady_clock::now();
    uint32_t stat_enc = 0;
    uint32_t stat_skip_age = 0;
    uint32_t stat_skip_tl = 0;
    uint32_t stat_skip_syncfd = 0;
    uint32_t stat_hist_hit = 0;
    uint32_t stat_comp = 0;
    uint32_t stat_layers_min=UINT32_MAX,stat_layers_max=0;
    uint32_t stat_tl_used = 0;
    uint32_t stat_tl_partial = 0;
    int64_t stat_tl_wait_us_sum = 0;
    int64_t stat_aadt_us_sum = 0;
    uint32_t stat_aadt_samples=0;
    int64_t stat_nvenc_us_sum = 0;

    while (true) {
        EncodeJob job{};
        {
            std::unique_lock<std::mutex> jlk(job_mu_);
            job_cv_.wait(jlk, [this] { return job_pending_ || worker_stop_; });
            if (worker_stop_) break;
            job = pending_job_;
            pending_job_.wait_fds[0] = -1;
            pending_job_.wait_fds[1] = -1;
            job_pending_ = false;
        }

        const auto interval = GetVsyncInterval();
        const auto age_limit = pico_nv12::FrameAgeBudget::WriterWait(interval);
        const auto age_deadline = job.enqueue_tp + age_limit;
        if (std::chrono::steady_clock::now() >= age_deadline) {
            CloseWaitFds(job.wait_fds);
            MarkRead(job.frame);
            ++stat_skip_age;
            continue;
        }

        // Hold ONLY `enc_mu_` during timeline wait + Vulkan AADT + NVENC + socket send so
        // SubmitLayer(), GetNextSwapTextureSetIndex(), and Present() NEVER block!
        std::lock_guard<std::mutex> elk(enc_mu_);
        if (dp_out_.IsActive()) {
            dp_out_.MarkIdle();
            dp_out_.Shutdown();
        }
        // Deferred capture never waits for a busy fence on the frame path.
        // It is safe to drop this job; no GPU command references it yet.
        if(capture_device_lost_ || (deferred_profile_pending_ && !RetireCaptureFenceLocked(0))) {
            CloseWaitFds(job.wait_fds);
            MarkRead(job.frame);
            ++capture_backpressure_drops_;
            continue;
        }

        bool generation_ok = false;
        {
            std::lock_guard<std::mutex> plk(present_mu_);
            generation_ok = ready_ && (job.generation == swap_generation_);
        }
        if (!generation_ok) {
            CloseWaitFds(job.wait_fds);
            MarkRead(job.frame);
            continue;
        }

        if (std::chrono::steady_clock::now() >= age_deadline) {
            CloseWaitFds(job.wait_fds);
            MarkRead(job.frame);
            ++stat_skip_age;
            continue;
        }

        int64_t tl_wait_us = 0;
        bool used_timeline = false;
        bool needs_writer_guard = false;
        if (job.writer_timelines.count > 0 && has_timeline_sem_) {
            // Exact SteamVR per-texture Vulkan timeline semaphore wait (ALVR PR #3425):
            // Wait for both eyes together, but never block the worker for a frame
            // that will already exceed its age limit by the time it is sampled.
            const auto t_tl0 = std::chrono::steady_clock::now();
            const auto res = WaitWriterTimelinesLocked(job.writer_timelines, age_deadline);
            const bool confirmed=res==TimelineWaitResult::Reached;
            if(!confirmed && tl_fail_log_count_<8) {
                ++tl_fail_log_count_;
                if(auto* log=vr::VRDriverLog()){
                    char msg[192];
                    std::snprintf(msg,sizeof(msg),"[pico_linux] Batched writer timeline wait failed (#%u): count=%u res=%d\n",
                        tl_fail_log_count_,job.writer_timelines.count,static_cast<int>(res));
                    log->Log(msg);
                }
            }
            tl_wait_us = std::chrono::duration_cast<std::chrono::microseconds>(
                std::chrono::steady_clock::now() - t_tl0).count();
            CloseWaitFds(job.wait_fds);
            if (!confirmed) {
                MarkRead(job.frame);
                ++stat_skip_tl;
                continue;
            }
            used_timeline = true;
            // Waiting on all *known* targets does not cover textures whose
            // writer timeline or value could not be resolved at Present.
            needs_writer_guard = job.writer_timelines.missing != 0;
            if (job.layer_count > 1) {
                // Slow overlays may consume only a small part of the scene's remaining budget.
                const auto now = std::chrono::steady_clock::now();
                const auto margin = std::chrono::milliseconds(1);
                if (age_deadline - now <= margin ||
                    WaitWriterTimelinesLocked(job.overlay_timelines,
                        std::min(age_deadline - margin, now + margin)) != TimelineWaitResult::Reached) {
                    job.layer_count = 1;
                }
            }
        } else {
            // When SteamVR does not expose timelines, use the primary dma-buf
            // fences if present. A timed-out fence is not equivalent to no fence.
            const auto action = pico_capture::ResolveStereoWriterFences(
                job.wait_fds, job.layer_count, age_deadline);
            CloseWaitFds(job.wait_fds);
            if (action == pico_capture::WriterFenceAction::Drop) {
                if (++stat_skip_syncfd == 1) {
                    if (auto* log = vr::VRDriverLog()) {
                        log->Log("[pico_linux] EncodeWorker: dropped frame with unconfirmed dma-buf writer fences\n");
                    }
                }
                MarkRead(job.frame);
                continue;
            }
            needs_writer_guard = action == pico_capture::WriterFenceAction::Guard;
        }

        if (needs_writer_guard && kGuardSleepMs > 0) {
            const auto guard_end = std::chrono::steady_clock::now() + std::chrono::milliseconds(kGuardSleepMs);
            if (guard_end >= age_deadline) {
                MarkRead(job.frame);
                ++stat_skip_age;
                continue;
            }
            std::this_thread::sleep_until(guard_end);
        }
        if (worker_stop_) {
            MarkRead(job.frame);
            break;
        }

        // The writer wait or lock acquisition can consume the entire age budget.
        if(std::chrono::steady_clock::now()>=age_deadline) {
            MarkRead(job.frame);
            ++stat_skip_age;
            continue;
        }
        // Writer waits can leave a full refresh of lag while a newer
        // complete stereo job is pending. No vkQueueSubmit or NVENC
        // reference yet. Both writer wait FDs have already been closed.
        const auto checked_at = std::chrono::steady_clock::now();
        const auto age = checked_at - job.enqueue_tp;
        uint64_t newer = 0, newer_epoch = 0;
        std::chrono::nanoseconds newer_age{};
        if (age >= interval) {
            std::lock_guard<std::mutex> jlk(job_mu_);
            if (job_pending_) {
                newer = pending_job_.frame;
                newer_epoch = pending_job_.generation;
                newer_age = std::chrono::steady_clock::now() - pending_job_.enqueue_tp;
            }
        }
        if (catch_up.Yield(job.frame, job.generation, age, newer, newer_epoch, newer_age, interval)) {
            MarkRead(job.frame);
            ++stat_superseded;
            continue;
        }
        int64_t aadt_us = 0;
        int64_t nvenc_us = 0;
        if (ProcessEncodeJobLocked(job, &aadt_us, &nvenc_us)) {
            ++stat_enc;
            if (used_timeline) {
                ++stat_tl_used;
                if (job.writer_timelines.missing != 0) ++stat_tl_partial;
                stat_tl_wait_us_sum += tl_wait_us;
            }
            if (job.pose_matched_history) ++stat_hist_hit;
            if (job.compositor_owned) ++stat_comp;
            stat_layers_min=std::min(stat_layers_min,job.layer_count);
            stat_layers_max=std::max(stat_layers_max,job.layer_count);
            if(aadt_us>0){stat_aadt_us_sum+=aadt_us;++stat_aadt_samples;}
            stat_nvenc_us_sum += nvenc_us;
        }
        // An early error before submit retires immediately; an in-flight
        // capture is retired only after its actual GPU fence completes.
        if(capture_fence_frame_!=job.frame)MarkRead(job.frame);

        const auto now_tp = std::chrono::steady_clock::now();
        if (now_tp - stat_window_start >= std::chrono::seconds(5)) {
            if (stat_enc > 0 || stat_skip_age > 0 || stat_skip_tl > 0 || stat_skip_syncfd > 0 || gpu_samples_ ||
                late_encode_drops_.load() || socket_skips_.load() || encode_failures_.load() || read_hold_timeouts_.load() || encode_backpressure_drops_.load() || early_timeline_timeouts_.load() || deferred_capture_submits_ || capture_backpressure_drops_) {
                if (auto* log = vr::VRDriverLog()) {
                    const int64_t avg_tl = stat_tl_used ? (stat_tl_wait_us_sum / stat_tl_used) : 0;
                    const int64_t avg_aadt = stat_aadt_samples ? (stat_aadt_us_sum / stat_aadt_samples) : 0;
                    const int64_t avg_nvenc = stat_enc ? (stat_nvenc_us_sum / stat_enc) : 0;
                    char msg[896];
                    const auto gpu_samples=gpu_samples_;
                    const auto gpu_avg=gpu_samples?gpu_us_sum_/gpu_samples:0;
                    const auto deferred_avg=deferred_capture_samples_?deferred_capture_us_sum_/deferred_capture_samples_:0;
                    const auto fused_samples=fused_gpu_samples_;
                    const auto fused_avg=fused_samples?fused_gpu_us_sum_/fused_samples:0;
                    fused_gpu_samples_=fused_gpu_us_sum_=0;
                    const auto socket_samples=socket_samples_.exchange(0);
                    const auto socket_sum=socket_us_sum_.exchange(0);
                    const auto sent=sent_pairs_.exchange(0);
                    const auto late=late_encode_drops_.exchange(0);
                    const auto skips=socket_skips_.exchange(0);
                    const auto failures=encode_failures_.exchange(0);
                    gpu_samples_=gpu_us_sum_=0;
                    std::snprintf(
                        msg, sizeof(msg),
                        "[pico_linux] Worker 5s: enc=%u skip_age=%u superseded=%u skip_tl=%u skip_syncfd=%u tl=%u(avg=%lldus partial=%u) aadt=%lldus nvenc=%lldus async_wait=%lldus gpu=%lluus(n=%llu) fused_gpu=%lluus(n=%llu) read_timeout=%u backpressure_drop=%u early_tl=%u/%u deferred=%u/%llu(avg=%lluus) capture_drop=%u socket=%lluus(n=%llu) sent=%u late_enc=%u socket_skip=%u enc_fail=%u desc_writes=%u sample_q=%u tile=%ux%u lut_build=%u lut_hit=%u axis=%d merge_taps=%d fp16=%d warp=%d tune=%u/%u hist=%u/%u comp=%u layers=%u..%u gaze=%s L=[%.3f,%.3f] R=[%.3f,%.3f] moves=%u\n",
                        stat_enc, stat_skip_age, stat_superseded, stat_skip_tl, stat_skip_syncfd, stat_tl_used,
                        static_cast<long long>(avg_tl), stat_tl_partial, static_cast<long long>(avg_aadt),
                        static_cast<long long>(avg_nvenc), static_cast<long long>(async_wait_us_),
                        static_cast<unsigned long long>(gpu_avg),static_cast<unsigned long long>(gpu_samples),
                        static_cast<unsigned long long>(fused_avg),static_cast<unsigned long long>(fused_samples),read_hold_timeouts_.exchange(0),encode_backpressure_drops_.exchange(0),early_timeline_dispatches_.exchange(0),early_timeline_timeouts_.exchange(0),
                        deferred_capture_submits_,static_cast<unsigned long long>(deferred_capture_samples_),
                        static_cast<unsigned long long>(deferred_avg),capture_backpressure_drops_,
                        static_cast<unsigned long long>(socket_samples?socket_sum/socket_samples:0),static_cast<unsigned long long>(socket_samples),
                        sent,late,skips,failures,fused_desc_writes_,sampling_quality_.Level(),fused_tile_w_,fused_tile_h_,axis_lut_builds_,axis_lut_hits_,fused_anisotropic_?1:0,fused_merge_taps_?1:0,fused_half_active_?1:0,fused_frame_warp_?1:0,tile_tuner_.Frames(),autotune_tiles_?tile_tuner_.Total():0u,stat_hist_hit, stat_enc, stat_comp,
                        stat_enc?stat_layers_min:0u,stat_layers_max,
                        StreamLiveGazeEnabled() ? "live" : "locked",
                        stream_gaze_hold_l_[0], stream_gaze_hold_l_[1],
                        stream_gaze_hold_r_[0], stream_gaze_hold_r_[1],
                        stream_gaze_moves_.exchange(0, std::memory_order_relaxed));
                    log->Log(msg);
                    deferred_capture_submits_=capture_backpressure_drops_=0;
                    deferred_capture_us_sum_=deferred_capture_samples_=0;
                    fused_desc_writes_=0;
                    axis_lut_builds_=axis_lut_hits_=0;
                }
            }
            stat_window_start = now_tp;
            stat_enc = 0;
            stat_skip_age = 0;
            stat_superseded = 0;
            stat_skip_tl = 0;
            stat_skip_syncfd = 0;
            stat_hist_hit = 0;
            stat_comp = 0;
            stat_layers_min=UINT32_MAX;stat_layers_max=0;
            stat_tl_used = 0;
            stat_tl_partial = 0;
            stat_tl_wait_us_sum = 0;
            stat_aadt_us_sum = 0;stat_aadt_samples=0;
            stat_nvenc_us_sum = 0;
        }
    }
}

bool LinuxDirectModeVulkan::ProcessEncodeJobLocked(const EncodeJob& job, int64_t* out_aadt_us, int64_t* out_nvenc_us) {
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

    if (use_aadt) {
        VkDescriptorImageInfo dii[kMaxStreamLayers * 2u]{};
        VkWriteDescriptorSet writes[kMaxStreamLayers * 2u]{};
        for (uint32_t li = 0; li < aadt_layer_cnt; ++li) {
            const uint32_t idx_l = li * 2u;
            const uint32_t idx_r = li * 2u + 1u;
            dii[idx_l] = {aadt_sampler_, resolved_layers[li].view_l,
                          VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL};
            dii[idx_r] = {aadt_sampler_, resolved_layers[li].view_r,
                          VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL};
            writes[idx_l].sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET;
            writes[idx_l].dstSet = aadt_dsets_[idx_l];
            writes[idx_l].dstBinding = 0;
            writes[idx_l].descriptorCount = 1;
            writes[idx_l].descriptorType = VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER;
            writes[idx_l].pImageInfo = &dii[idx_l];

            writes[idx_r].sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET;
            writes[idx_r].dstSet = aadt_dsets_[idx_r];
            writes[idx_r].dstBinding = 0;
            writes[idx_r].descriptorCount = 1;
            writes[idx_r].descriptorType = VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER;
            writes[idx_r].pImageInfo = &dii[idx_r];
        }
        pfn_update_desc_(device_, aadt_layer_cnt * 2u, writes, 0, nullptr);
    }

    const bool use_dmabuf_sync = use_dmabuf && dmabuf_sync_sems_[dmabuf_slot] &&
        dmabuf_fences_[dmabuf_slot] && dmabuf_cmd_bufs_[dmabuf_slot] && pfn_get_sem_fd_;
    const VkCommandBuffer active_cmd = use_dmabuf_sync ? dmabuf_cmd_bufs_[dmabuf_slot] : cmd_buf_;
    const VkFence active_fence = use_dmabuf_sync ? dmabuf_fences_[dmabuf_slot] : fence_;
    if (use_dmabuf_sync && dmabuf_fence_inflight_[dmabuf_slot]) {
        const VkResult wr = pfn_wait_fences_(device_, 1, &active_fence, VK_TRUE, 200'000'000ULL);
        if (wr != VK_SUCCESS) return false;
        dmabuf_fence_inflight_[dmabuf_slot] = false;
    }
    if(pfn_reset_fences_(device_,1,&active_fence)!=VK_SUCCESS ||
       pfn_reset_cmd_buf_(active_cmd,0)!=VK_SUCCESS)return false;

    VkCommandBufferBeginInfo bi{};
    bi.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO;
    bi.flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT;
    if(pfn_begin_cmd_buf_(active_cmd,&bi)!=VK_SUCCESS)return false;
    const VkCommandBuffer saved_cmd_buf = cmd_buf_;
    cmd_buf_ = active_cmd;
    struct CmdRestore { VkCommandBuffer& dst; VkCommandBuffer orig; ~CmdRestore() { dst = orig; } } cmd_restore{cmd_buf_, saved_cmd_buf};
    if(timestamp_pool_) {
        pfn_reset_query_pool_cmd_(cmd_buf_,timestamp_pool_,0,4);
        pfn_write_timestamp_(cmd_buf_,VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,timestamp_pool_,0);
    }

    // Cross-process OPAQUE_FD acquire + transition for sampling or transfer
    VkImage unique_imgs[kMaxStreamLayers * 2u]{};
    uint32_t barrier_count = 0;
    auto push_unique_img = [&](VkImage img) {
        if (img == VK_NULL_HANDLE) return;
        for (uint32_t k = 0; k < barrier_count; ++k) {
            if (unique_imgs[k] == img) return;
        }
        if (barrier_count < kMaxStreamLayers * 2u) {
            unique_imgs[barrier_count++] = img;
        }
    };
    if (use_aadt || use_fused) {
        const uint32_t layers = use_fused ? resolved_cnt : aadt_layer_cnt;
        for (uint32_t li = 0; li < layers; ++li) {
            push_unique_img(resolved_layers[li].tl.image);
            push_unique_img(resolved_layers[li].tr.image);
        }
    } else {
        push_unique_img(tl->image);
        push_unique_img(tr->image);
    }

    const VkImageLayout work_layout =
        (use_aadt || use_fused) ? VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL : VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL;
    const VkAccessFlags work_access =
        (use_aadt || use_fused) ? VK_ACCESS_SHADER_READ_BIT : VK_ACCESS_TRANSFER_READ_BIT;
    const VkPipelineStageFlags work_stage =
        use_fused ? VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT :
        (use_aadt ? VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT : VK_PIPELINE_STAGE_TRANSFER_BIT);

    VkImageMemoryBarrier to_src[kMaxStreamLayers * 2u]{};
    for (uint32_t i = 0; i < barrier_count; ++i) {
        to_src[i].sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER;
        to_src[i].srcAccessMask = 0;
        to_src[i].dstAccessMask = work_access;
        to_src[i].oldLayout = VK_IMAGE_LAYOUT_GENERAL;
        to_src[i].newLayout = work_layout;
        to_src[i].srcQueueFamilyIndex = VK_QUEUE_FAMILY_EXTERNAL;
        to_src[i].dstQueueFamilyIndex = queue_family_;
        to_src[i].image = unique_imgs[i];
        to_src[i].subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
    }
    pfn_cmd_barrier_(cmd_buf_, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                     work_stage, 0, 0, nullptr, 0, nullptr, barrier_count, to_src);

    uint32_t out_shm_format = 1u; // RGBA8
    if(use_nvenc && !use_fused && nvenc_external_owned_[0]) {
        VkBufferMemoryBarrier acquire{VK_STRUCTURE_TYPE_BUFFER_MEMORY_BARRIER};
        acquire.dstAccessMask=VK_ACCESS_TRANSFER_WRITE_BIT;
        acquire.srcQueueFamilyIndex=VK_QUEUE_FAMILY_EXTERNAL;acquire.dstQueueFamilyIndex=queue_family_;
        acquire.buffer=nvenc_export_buf_;acquire.size=VK_WHOLE_SIZE;
        pfn_cmd_barrier_(cmd_buf_,VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,VK_PIPELINE_STAGE_TRANSFER_BIT,
            0,0,nullptr,1,&acquire,0,nullptr);
    }
    if (use_fused) {
        const VkBuffer target_buf = (use_dmabuf && dmabuf_is_nv12) ? dmabuf_nv12_bufs_[dmabuf_slot] : fused_buffer;
        const unsigned target_slot = (use_dmabuf && dmabuf_is_nv12) ? dmabuf_slot : encode_slot;
        // Acquire shared storage after the preceding encode/consumer read.
        if ((use_dmabuf && dmabuf_is_nv12) ? dmabuf_nv12_owned_[dmabuf_slot] : nvenc_external_owned_[encode_slot]) {
            VkBufferMemoryBarrier acquire{VK_STRUCTURE_TYPE_BUFFER_MEMORY_BARRIER};
            acquire.dstAccessMask = VK_ACCESS_SHADER_WRITE_BIT;
            acquire.srcQueueFamilyIndex = VK_QUEUE_FAMILY_EXTERNAL;
            acquire.dstQueueFamilyIndex = queue_family_;
            acquire.buffer = target_buf;
            acquire.size = VK_WHOLE_SIZE;
            pfn_cmd_barrier_(cmd_buf_, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, 0, 0, nullptr, 1, &acquire, 0, nullptr);
        }
        // Per-slot descriptors: the output buffer binding stays fixed across frames.
        // Image bindings only change when SteamVR rotates swapchain views.
        VkDescriptorBufferInfo storage{target_buf,0,VK_WHOLE_SIZE};
        VkDescriptorImageInfo images[2][kFusedNv12Layers]{};
        VkWriteDescriptorSet writes[6]{};
        VkDescriptorBufferInfo axes[2]{};
        uint32_t write_count=0;
        for(uint32_t eye=0;eye<2;++eye) {
            auto& cached=fused_desc_cache_[target_slot][eye];
            bool image_changed=!cached.valid;
            VkImageView views[kFusedNv12Layers]{};
            for(uint32_t li=0;li<kFusedNv12Layers;++li) {
                views[li]=fused_views[eye][li<resolved_cnt?li:0];
                images[eye][li]={aadt_sampler_,views[li],VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL};
                image_changed |= cached.views[li]!=views[li];
            }
            if(image_changed) {
                auto& w=writes[write_count++];
                w.sType=VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET;
                w.dstSet=fused_sets_[target_slot][eye];w.dstBinding=0;
                w.descriptorCount=kFusedNv12Layers;
                w.descriptorType=VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER;
                w.pImageInfo=images[eye];
                std::copy_n(views,kFusedNv12Layers,cached.views);
            }
            if(!cached.valid || cached.buffer!=target_buf) {
                auto& w=writes[write_count++];
                w.sType=VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET;
                w.dstSet=fused_sets_[target_slot][eye];w.dstBinding=1;
                w.descriptorCount=1;w.descriptorType=VK_DESCRIPTOR_TYPE_STORAGE_BUFFER;
                w.pBufferInfo=&storage;
                cached.buffer=target_buf;
            }
            if(!cached.valid) {
                axes[eye]={fused_axis_buf_,VkDeviceSize(eye)*pico_nv12::kAxisBytes,pico_nv12::kAxisBytes};
                auto& w=writes[write_count++];w.sType=VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET;
                w.dstSet=fused_sets_[target_slot][eye];w.dstBinding=2;
                w.descriptorCount=1;w.descriptorType=VK_DESCRIPTOR_TYPE_STORAGE_BUFFER;w.pBufferInfo=&axes[eye];
            }
            cached.valid=true;
        }
        if(write_count) {
            pfn_update_desc_(device_,write_count,writes,0,nullptr);
            fused_desc_writes_+=write_count;
        }
        if(timestamp_pool_)pfn_write_timestamp_(cmd_buf_,VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,timestamp_pool_,2);
        const VkPipeline sample_pipe=frame_variant?SelectFusedVariantLocked(aadt_mode,frame_variant):
            SelectFusedPipelineLocked(resolved_cnt,aadt_mode);
        pfn_cmd_bind_pipe_(cmd_buf_,VK_PIPELINE_BIND_POINT_COMPUTE,sample_pipe);
        for (uint32_t eye = 0; eye < 2; ++eye) {
            const float* gaze = eye ? used_gaze_r : used_gaze_l;
            StreamNv12Push pc{};
            for(uint32_t li=0;li<resolved_cnt;++li) {
                const auto& layer=resolved_layers[li];
                const auto& bounds=eye?layer.right_bounds:layer.left_bounds;
                const auto format=eye?layer.tr.format:layer.tl.format;
                bool u=std::fabs(bounds.uMax-bounds.uMin)>1e-4f;
                bool v=std::fabs(bounds.vMax-bounds.vMin)>1e-4f;
                pc.bounds[li][0]=u?bounds.uMin:0.0f;
                pc.bounds[li][1]=u?bounds.uMax:1.0f;
                pc.bounds[li][2]=v?bounds.vMin:0.0f;
                pc.bounds[li][3]=v?bounds.vMax:1.0f;
                pc.decode_srgb[li]=(format==VK_FORMAT_R8G8B8A8_UNORM ||
                    format==VK_FORMAT_B8G8R8A8_UNORM || format==VK_FORMAT_A8B8G8R8_UNORM_PACK32)?1:0;
            }
            pc.gaze[0]=gaze[0]; pc.gaze[1]=gaze[1];
            pc.large_size=aadt_large?1:0;
            pc.aadt_mode=static_cast<int32_t>(aadt_mode);
            pc.layer_count=resolved_cnt;
            pc.sample_quality=sample_quality;
            pc.anisotropic=fused_anisotropic_?1u:0u;
            pc.width = eye_w; pc.height = eye_h; pc.pitch = fused_pitch;
            pc.base_words = eye * fused_layout.eye_words;
            axis_pending[eye]=pico_nv12::AxisKey::Make(eye_w,eye_h,aadt_mode,pc.large_size,pc.gaze[0],pc.gaze[1]);
            pc.use_lut=fused_lut_pipe_ && axis_pending[eye].Valid() && aadt_mode!=2;
            pfn_cmd_bind_desc_(cmd_buf_, VK_PIPELINE_BIND_POINT_COMPUTE, fused_layout_,
                0, 1, &fused_sets_[target_slot][eye], 0, nullptr);
            pfn_cmd_push_const_(cmd_buf_, fused_layout_, VK_SHADER_STAGE_COMPUTE_BIT, 0, sizeof(pc), &pc);
            if(pc.use_lut && !(axis_pending[eye]==fused_axis_keys_[eye])) {
                // The preceding frame's fence has retired reads of this eye's table.
                VkBufferMemoryBarrier before{VK_STRUCTURE_TYPE_BUFFER_MEMORY_BARRIER};
                before.srcAccessMask=VK_ACCESS_SHADER_READ_BIT|VK_ACCESS_SHADER_WRITE_BIT;
                before.dstAccessMask=VK_ACCESS_SHADER_WRITE_BIT;
                before.srcQueueFamilyIndex=before.dstQueueFamilyIndex=VK_QUEUE_FAMILY_IGNORED;
                before.buffer=fused_axis_buf_;before.offset=VkDeviceSize(eye)*pico_nv12::kAxisBytes;
                before.size=pico_nv12::kAxisBytes;
                pfn_cmd_barrier_(cmd_buf_,VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                    0,0,nullptr,1,&before,0,nullptr);
                pfn_cmd_bind_pipe_(cmd_buf_,VK_PIPELINE_BIND_POINT_COMPUTE,fused_lut_pipe_);
                pfn_cmd_dispatch_(cmd_buf_,(eye_w+eye_h+63u)/64u,1,1);
                before.srcAccessMask=VK_ACCESS_SHADER_WRITE_BIT;before.dstAccessMask=VK_ACCESS_SHADER_READ_BIT;
                pfn_cmd_barrier_(cmd_buf_,VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                    0,0,nullptr,1,&before,0,nullptr);
                fused_axis_keys_[eye]={}; // publish only after successful fence
                axis_generated[eye]=true;
                ++axis_lut_builds_;
                pfn_cmd_bind_pipe_(cmd_buf_,VK_PIPELINE_BIND_POINT_COMPUTE,sample_pipe);
            } else if(pc.use_lut) ++axis_lut_hits_;
            pfn_cmd_dispatch_(cmd_buf_, (eye_w+fused_tile_w_-1u)/fused_tile_w_,
                (eye_h+fused_tile_h_-1u)/fused_tile_h_, 1);
        }
        if(timestamp_pool_)pfn_write_timestamp_(cmd_buf_,VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,timestamp_pool_,3);
        VkBufferMemoryBarrier release{VK_STRUCTURE_TYPE_BUFFER_MEMORY_BARRIER};
        release.srcAccessMask = VK_ACCESS_SHADER_WRITE_BIT;
        release.srcQueueFamilyIndex = queue_family_;
        release.dstQueueFamilyIndex = VK_QUEUE_FAMILY_EXTERNAL;
        release.buffer = target_buf;
        release.size = VK_WHOLE_SIZE;
        pfn_cmd_barrier_(cmd_buf_, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
            VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, 0, 0, nullptr, 1, &release, 0, nullptr);
    } else if (direct_eye_copy) {
        VkBufferImageCopy eye{};
        eye.bufferRowLength = eye_w;
        eye.bufferImageHeight = eye_h;
        eye.imageSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
        eye.imageExtent = {eye_w, eye_h, 1};
        pfn_cmd_copy_img_to_buf_(cmd_buf_, tl->image, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                                 nvenc_export_buf_, 1, &eye);
        eye.bufferOffset = static_cast<VkDeviceSize>(eye_w) * eye_h * 4u;
        pfn_cmd_copy_img_to_buf_(cmd_buf_, tr->image, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                                 nvenc_export_buf_, 1, &eye);
    } else if (use_aadt) {
        auto needs_srgb_decode = [](VkFormat f) -> int32_t {
            // UNORM 8-bit images hold sRGB bytes directly; convert to linear before SRGB RT
            return (f == VK_FORMAT_R8G8B8A8_UNORM || f == VK_FORMAT_B8G8R8A8_UNORM ||
                    f == VK_FORMAT_A8B8G8R8_UNORM_PACK32)
                       ? 1
                       : 0;
        };
        auto sanitize_bounds = [](const vr::VRTextureBounds_t& b, float out[4]) {
            bool valid_u = std::fabs(b.uMax - b.uMin) > 1e-4f;
            bool valid_v = std::fabs(b.vMax - b.vMin) > 1e-4f;
            out[0] = valid_u ? b.uMin : 0.0f;
            out[1] = valid_u ? b.uMax : 1.0f;
            out[2] = valid_v ? b.vMin : 0.0f;
            out[3] = valid_v ? b.vMax : 1.0f;
        };

        VkRenderPassBeginInfo rpbi{};
        rpbi.sType = VK_STRUCTURE_TYPE_RENDER_PASS_BEGIN_INFO;
        rpbi.renderPass = aadt_rp_;
        rpbi.framebuffer = resolve_fb_;
        rpbi.renderArea = {{0, 0}, {res_w, res_h}};
        pfn_cmd_begin_rp_(cmd_buf_, &rpbi, VK_SUBPASS_CONTENTS_INLINE);

        // Layer 0 writes opaque; Layers 1..N-1 alpha-blend SteamVR overlays/Dashboard on top.
        for (uint32_t li = 0; li < aadt_layer_cnt; ++li) {
            pfn_cmd_bind_pipe_(cmd_buf_, VK_PIPELINE_BIND_POINT_GRAPHICS,
                               (li == 0u) ? aadt_pipe_ : aadt_blend_pipe_);

            // Left eye -> [0..eye_w, 0..eye_h]
            VkViewport vp_l{0.0f, 0.0f, static_cast<float>(eye_w), static_cast<float>(eye_h), 0.0f, 1.0f};
            VkRect2D sc_l{{0, 0}, {eye_w, eye_h}};
            pfn_cmd_set_vp_(cmd_buf_, 0, 1, &vp_l);
            pfn_cmd_set_sc_(cmd_buf_, 0, 1, &sc_l);
            pfn_cmd_bind_desc_(cmd_buf_, VK_PIPELINE_BIND_POINT_GRAPHICS, aadt_pipe_layout_,
                               0, 1, &aadt_dsets_[li * 2u], 0, nullptr);
            StreamAadtPush pc_l{};
            sanitize_bounds(resolved_layers[li].left_bounds, pc_l.bounds);
            pc_l.gaze[0] = used_gaze_l[0];
            pc_l.gaze[1] = used_gaze_l[1];
            pc_l.large_size = aadt_large ? 1 : 0;
            pc_l.decode_srgb = needs_srgb_decode(resolved_layers[li].tl.format);
            pc_l.aadt_mode = static_cast<int32_t>(aadt_mode);
            pc_l.overlay = li != 0u;
            pfn_cmd_push_const_(cmd_buf_, aadt_pipe_layout_, VK_SHADER_STAGE_FRAGMENT_BIT,
                                0, sizeof(pc_l), &pc_l);
            pfn_cmd_draw_(cmd_buf_, 3, 1, 0, 0);

            // Right eye -> stacked [0..eye_w, eye_h..2*eye_h] for NVENC contiguous VRAM,
            // or side-by-side [eye_w..2*eye_w, 0..eye_h] for SHM fallback!
            const float rx_f = use_nvenc ? 0.0f : static_cast<float>(eye_w);
            const float ry_f = use_nvenc ? static_cast<float>(eye_h) : 0.0f;
            const int32_t rx_i = use_nvenc ? 0 : static_cast<int32_t>(eye_w);
            const int32_t ry_i = use_nvenc ? static_cast<int32_t>(eye_h) : 0;
            VkViewport vp_r{rx_f, ry_f, static_cast<float>(eye_w), static_cast<float>(eye_h), 0.0f, 1.0f};
            VkRect2D sc_r{{rx_i, ry_i}, {eye_w, eye_h}};
            pfn_cmd_set_vp_(cmd_buf_, 0, 1, &vp_r);
            pfn_cmd_set_sc_(cmd_buf_, 0, 1, &sc_r);
            pfn_cmd_bind_desc_(cmd_buf_, VK_PIPELINE_BIND_POINT_GRAPHICS, aadt_pipe_layout_,
                               0, 1, &aadt_dsets_[li * 2u + 1u], 0, nullptr);
            StreamAadtPush pc_r{};
            sanitize_bounds(resolved_layers[li].right_bounds, pc_r.bounds);
            pc_r.gaze[0] = used_gaze_r[0];
            pc_r.gaze[1] = used_gaze_r[1];
            pc_r.large_size = aadt_large ? 1 : 0;
            pc_r.decode_srgb = needs_srgb_decode(resolved_layers[li].tr.format);
            pc_r.aadt_mode = static_cast<int32_t>(aadt_mode);
            pc_r.overlay = li != 0u;
            pfn_cmd_push_const_(cmd_buf_, aadt_pipe_layout_, VK_SHADER_STAGE_FRAGMENT_BIT,
                                0, sizeof(pc_r), &pc_r);
            pfn_cmd_draw_(cmd_buf_, 3, 1, 0, 0);
        }

        pfn_cmd_end_rp_(cmd_buf_);

        // RenderPass finalLayout is VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL (with external subpass dep)
        if (use_dmabuf) {
            VkImageMemoryBarrier to_dst{};
            to_dst.sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER;
            to_dst.srcAccessMask = 0;
            to_dst.dstAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT;
            to_dst.oldLayout = VK_IMAGE_LAYOUT_UNDEFINED;
            to_dst.newLayout = VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL;
            to_dst.srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
            to_dst.dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
            to_dst.image = dmabuf_imgs_[dmabuf_slot];
            to_dst.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
            pfn_cmd_barrier_(cmd_buf_, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                             VK_PIPELINE_STAGE_TRANSFER_BIT, 0, 0, nullptr, 0, nullptr, 1, &to_dst);
            VkImageCopy copy{};
            copy.srcSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
            copy.dstSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
            copy.extent = {res_w, res_h, 1};
            pfn_cmd_copy_img_(cmd_buf_, resolve_img_, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                              dmabuf_imgs_[dmabuf_slot], VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                              1, &copy);
            VkImageMemoryBarrier release{};
            release.sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER;
            release.srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT;
            release.dstAccessMask = 0;
            release.oldLayout = VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL;
            release.newLayout = VK_IMAGE_LAYOUT_GENERAL;
            release.srcQueueFamilyIndex = queue_family_;
            release.dstQueueFamilyIndex = VK_QUEUE_FAMILY_EXTERNAL;
            release.image = dmabuf_imgs_[dmabuf_slot];
            release.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
            pfn_cmd_barrier_(cmd_buf_, VK_PIPELINE_STAGE_TRANSFER_BIT,
                             VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, 0, 0, nullptr, 0, nullptr, 1, &release);
        } else {
            VkBufferImageCopy reg{};
            reg.bufferOffset = 0;
            reg.bufferRowLength = res_w;
            reg.bufferImageHeight = res_h;
            reg.imageSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
            reg.imageExtent = {res_w, res_h, 1};
            pfn_cmd_copy_img_to_buf_(cmd_buf_, resolve_img_, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                                     use_nvenc ? nvenc_export_buf_ : staging_buf_, 1, &reg);
        }
        out_shm_format = 1u; // resolve_img_ is VK_FORMAT_R8G8B8A8_SRGB
    } else if (use_blit) {
        VkImageMemoryBarrier res_to_dst{};
        res_to_dst.sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER;
        res_to_dst.srcAccessMask = 0;
        res_to_dst.dstAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT;
        res_to_dst.oldLayout = VK_IMAGE_LAYOUT_UNDEFINED;
        res_to_dst.newLayout = VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL;
        res_to_dst.srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
        res_to_dst.dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
        res_to_dst.image = resolve_img_;
        res_to_dst.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
        pfn_cmd_barrier_(cmd_buf_, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                         VK_PIPELINE_STAGE_TRANSFER_BIT, 0, 0, nullptr, 0, nullptr, 1, &res_to_dst);

        auto make_blit = [](uint32_t sw, uint32_t sh, const vr::VRTextureBounds_t& b,
                            int32_t dx0, int32_t dx1, int32_t dy1) {
            VkImageBlit blit{};
            blit.srcSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
            blit.srcOffsets[0] = {ClampCoord(b.uMin, sw), ClampCoord(b.vMin, sh), 0};
            blit.srcOffsets[1] = {ClampCoord(b.uMax, sw), ClampCoord(b.vMax, sh), 1};
            if (blit.srcOffsets[0].x == blit.srcOffsets[1].x) {
                blit.srcOffsets[0].x = 0;
                blit.srcOffsets[1].x = static_cast<int32_t>(sw);
            }
            if (blit.srcOffsets[0].y == blit.srcOffsets[1].y) {
                blit.srcOffsets[0].y = 0;
                blit.srcOffsets[1].y = static_cast<int32_t>(sh);
            }
            blit.dstSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
            blit.dstOffsets[0] = {dx0, 0, 0};
            blit.dstOffsets[1] = {dx1, dy1, 1};
            return blit;
        };

        VkImageBlit bl_l = make_blit(tl->width, tl->height, active->left_bounds,
                                     0, static_cast<int32_t>(eye_w), static_cast<int32_t>(eye_h));
        pfn_cmd_blit_img_(cmd_buf_, tl->image, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                          resolve_img_, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                          1, &bl_l, VK_FILTER_LINEAR);

        VkImageBlit bl_r = make_blit(tr->width, tr->height, active->right_bounds,
                                     static_cast<int32_t>(eye_w), static_cast<int32_t>(total_w),
                                     static_cast<int32_t>(eye_h));
        pfn_cmd_blit_img_(cmd_buf_, tr->image, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                          resolve_img_, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                          1, &bl_r, VK_FILTER_LINEAR);

        VkImageMemoryBarrier res_to_src{};
        res_to_src.sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER;
        res_to_src.srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT;
        res_to_src.dstAccessMask = VK_ACCESS_TRANSFER_READ_BIT;
        res_to_src.oldLayout = VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL;
        res_to_src.newLayout = VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL;
        res_to_src.srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
        res_to_src.dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
        res_to_src.image = resolve_img_;
        res_to_src.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
        pfn_cmd_barrier_(cmd_buf_, VK_PIPELINE_STAGE_TRANSFER_BIT,
                         VK_PIPELINE_STAGE_TRANSFER_BIT, 0, 0, nullptr, 0, nullptr, 1, &res_to_src);

        if (use_dmabuf) {
            VkImageMemoryBarrier to_dst{};
            to_dst.sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER;
            to_dst.srcAccessMask = 0;
            to_dst.dstAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT;
            to_dst.oldLayout = VK_IMAGE_LAYOUT_UNDEFINED;
            to_dst.newLayout = VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL;
            to_dst.srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
            to_dst.dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
            to_dst.image = dmabuf_imgs_[dmabuf_slot];
            to_dst.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
            pfn_cmd_barrier_(cmd_buf_, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                             VK_PIPELINE_STAGE_TRANSFER_BIT, 0, 0, nullptr, 0, nullptr, 1, &to_dst);
            VkImageCopy copy{};
            copy.srcSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
            copy.dstSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
            copy.extent = {total_w, eye_h, 1};
            pfn_cmd_copy_img_(cmd_buf_, resolve_img_, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                              dmabuf_imgs_[dmabuf_slot], VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                              1, &copy);
            VkImageMemoryBarrier release{};
            release.sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER;
            release.srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT;
            release.dstAccessMask = 0;
            release.oldLayout = VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL;
            release.newLayout = VK_IMAGE_LAYOUT_GENERAL;
            release.srcQueueFamilyIndex = queue_family_;
            release.dstQueueFamilyIndex = VK_QUEUE_FAMILY_EXTERNAL;
            release.image = dmabuf_imgs_[dmabuf_slot];
            release.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
            pfn_cmd_barrier_(cmd_buf_, VK_PIPELINE_STAGE_TRANSFER_BIT,
                             VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, 0, 0, nullptr, 0, nullptr, 1, &release);
        } else {
            VkBufferImageCopy reg{};
            reg.bufferOffset = 0;
            reg.bufferRowLength = total_w;
            reg.bufferImageHeight = eye_h;
            reg.imageSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
            reg.imageExtent = {total_w, eye_h, 1};
            pfn_cmd_copy_img_to_buf_(cmd_buf_, resolve_img_, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                                     staging_buf_, 1, &reg);
        }
        out_shm_format = 1u;
    } else {
        // Direct 4-BPP copy: Left eye to [0..eye_w) and Right eye to [eye_w..2*eye_w)
        if (use_dmabuf) {
            VkImageMemoryBarrier to_dst{};
            to_dst.sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER;
            to_dst.srcAccessMask = 0;
            to_dst.dstAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT;
            to_dst.oldLayout = VK_IMAGE_LAYOUT_UNDEFINED;
            to_dst.newLayout = VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL;
            to_dst.srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
            to_dst.dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
            to_dst.image = dmabuf_imgs_[dmabuf_slot];
            to_dst.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
            pfn_cmd_barrier_(cmd_buf_, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                             VK_PIPELINE_STAGE_TRANSFER_BIT, 0, 0, nullptr, 0, nullptr, 1, &to_dst);
            VkImageCopy copy_l{};
            copy_l.srcSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
            copy_l.dstSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
            copy_l.extent = {eye_w, eye_h, 1};
            pfn_cmd_copy_img_(cmd_buf_, tl->image, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                              dmabuf_imgs_[dmabuf_slot], VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                              1, &copy_l);
            VkImageCopy copy_r = copy_l;
            copy_r.dstOffset = {static_cast<int32_t>(eye_w), 0, 0};
            pfn_cmd_copy_img_(cmd_buf_, tr->image, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                              dmabuf_imgs_[dmabuf_slot], VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                              1, &copy_r);
            VkImageMemoryBarrier release{};
            release.sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER;
            release.srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT;
            release.dstAccessMask = 0;
            release.oldLayout = VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL;
            release.newLayout = VK_IMAGE_LAYOUT_GENERAL;
            release.srcQueueFamilyIndex = queue_family_;
            release.dstQueueFamilyIndex = VK_QUEUE_FAMILY_EXTERNAL;
            release.image = dmabuf_imgs_[dmabuf_slot];
            release.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
            pfn_cmd_barrier_(cmd_buf_, VK_PIPELINE_STAGE_TRANSFER_BIT,
                             VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, 0, 0, nullptr, 0, nullptr, 1, &release);
        } else {
            VkBufferImageCopy reg_l{};
            reg_l.bufferOffset = 0;
            reg_l.bufferRowLength = total_w;
            reg_l.bufferImageHeight = eye_h;
            reg_l.imageSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
            reg_l.imageExtent = {eye_w, eye_h, 1};
            pfn_cmd_copy_img_to_buf_(cmd_buf_, tl->image, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                                     staging_buf_, 1, &reg_l);

            VkBufferImageCopy reg_r = reg_l;
            reg_r.bufferOffset = static_cast<VkDeviceSize>(eye_w) * 4;
            pfn_cmd_copy_img_to_buf_(cmd_buf_, tr->image, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                                     staging_buf_, 1, &reg_r);
        }
        out_shm_format = IsBgraFormat(tl->format) ? 2u : 1u;
    }

    if(use_nvenc && !use_fused) {
        VkBufferMemoryBarrier release{VK_STRUCTURE_TYPE_BUFFER_MEMORY_BARRIER};
        release.srcAccessMask=VK_ACCESS_TRANSFER_WRITE_BIT;
        release.srcQueueFamilyIndex=queue_family_;release.dstQueueFamilyIndex=VK_QUEUE_FAMILY_EXTERNAL;
        release.buffer=nvenc_export_buf_;release.size=VK_WHOLE_SIZE;
        pfn_cmd_barrier_(cmd_buf_,VK_PIPELINE_STAGE_TRANSFER_BIT,VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT,
            0,0,nullptr,1,&release,0,nullptr);
    }

    // Release back to VK_QUEUE_FAMILY_EXTERNAL / GENERAL layout for vrcompositor
    VkImageMemoryBarrier to_gen[kMaxStreamLayers * 2u]{};
    for (uint32_t i = 0; i < barrier_count; ++i) {
        to_gen[i].sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER;
        to_gen[i].srcAccessMask = work_access;
        to_gen[i].dstAccessMask = 0;
        to_gen[i].oldLayout = work_layout;
        to_gen[i].newLayout = VK_IMAGE_LAYOUT_GENERAL;
        to_gen[i].srcQueueFamilyIndex = queue_family_;
        to_gen[i].dstQueueFamilyIndex = VK_QUEUE_FAMILY_EXTERNAL;
        to_gen[i].image = unique_imgs[i];
        to_gen[i].subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
    }
    pfn_cmd_barrier_(cmd_buf_, work_stage,
                     VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, 0, 0, nullptr, 0, nullptr, barrier_count, to_gen);

    if(timestamp_pool_)pfn_write_timestamp_(cmd_buf_,VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT,timestamp_pool_,1);
    if(pfn_end_cmd_buf_(cmd_buf_)!=VK_SUCCESS)return false;

    VkSubmitInfo si{};
    si.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO;
    si.commandBufferCount = 1;
    si.pCommandBuffers = &active_cmd;
    const VkSemaphore timeline=use_fused && !use_dmabuf?encode_timeline_[encode_slot]:VK_NULL_HANDLE;
    auto& timeline_state=encode_timeline_state_[encode_slot];
    const uint64_t ready_value=timeline?timeline_state.NextReady():0;
    const uint64_t returned_value=timeline?timeline_state.WaitBeforeWrite():0;
    VkTimelineSemaphoreSubmitInfo timeline_info{VK_STRUCTURE_TYPE_TIMELINE_SEMAPHORE_SUBMIT_INFO};
    const VkPipelineStageFlags wait_stage=VK_PIPELINE_STAGE_ALL_COMMANDS_BIT;
    if(timeline) {
        timeline_info.signalSemaphoreValueCount=1;timeline_info.pSignalSemaphoreValues=&ready_value;
        si.pNext=&timeline_info;si.signalSemaphoreCount=1;si.pSignalSemaphores=&timeline;
        if(returned_value) {
            timeline_info.waitSemaphoreValueCount=1;timeline_info.pWaitSemaphoreValues=&returned_value;
            si.waitSemaphoreCount=1;si.pWaitSemaphores=&timeline;si.pWaitDstStageMask=&wait_stage;
        }
    } else if (use_dmabuf_sync) {
        si.signalSemaphoreCount = 1;
        si.pSignalSemaphores = &dmabuf_sync_sems_[dmabuf_slot];
    }
    auto t_submit = std::chrono::steady_clock::now();
    if (pfn_queue_submit_(queue_, 1, &si, active_fence) != VK_SUCCESS) return false;
    if(timeline)timeline_state.Submitted(ready_value);
    if (use_dmabuf_sync) {
        dmabuf_fence_inflight_[dmabuf_slot] = true;
        if (dmabuf_is_nv12) dmabuf_nv12_owned_[dmabuf_slot] = true;
        VkSemaphoreGetFdInfoKHR sfi{VK_STRUCTURE_TYPE_SEMAPHORE_GET_FD_INFO_KHR};
        sfi.semaphore = dmabuf_sync_sems_[dmabuf_slot];
        sfi.handleType = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT;
        int sync_fd = -1;
        const bool got_sync = pfn_get_sem_fd_(device_, &sfi, &sync_fd) == VK_SUCCESS && sync_fd >= 0;
        const float q2 = job.pose_rot[0] * job.pose_rot[0] + job.pose_rot[1] * job.pose_rot[1] +
                         job.pose_rot[2] * job.pose_rot[2] + job.pose_rot[3] * job.pose_rot[3];
        const bool pose_ok = std::isfinite(q2) && q2 > 0.5f && q2 < 1.5f &&
                             std::isfinite(job.pose_pos[0]) && std::isfinite(job.pose_pos[1]) &&
                             std::isfinite(job.pose_pos[2]);
        DmabufFramePacket pkt{};
        pkt.magic = kDmabufFrameMagic;
        pkt.generation = dmabuf_gen_;
        pkt.slot = dmabuf_slot;
        pkt.frame_index = ++dmabuf_frame_index_;
        if (pkt.frame_index == 0) pkt.frame_index = ++dmabuf_frame_index_;
        pkt.width = total_w;
        pkt.height = eye_h;
        pkt.pose_flags = pose_ok ? 1u : 0u;
        for (int i = 0; i < 4; ++i) pkt.pose_rot[i] = job.pose_rot[i];
        for (int i = 0; i < 3; ++i) pkt.pose_pos[i] = job.pose_pos[i];
        pkt.left_gaze[0] = used_gaze_l[0];
        pkt.left_gaze[1] = used_gaze_l[1];
        pkt.right_gaze[0] = used_gaze_r[0];
        pkt.right_gaze[1] = used_gaze_r[1];
        pkt.pose_ts_ns = job.pose_ts_ns;
        pkt.capture_ts_ns = NowNs();
        struct iovec iov{};
        iov.iov_base = &pkt;
        iov.iov_len = sizeof(pkt);
        alignas(struct cmsghdr) char cmsg_buf[CMSG_SPACE(sizeof(int))]{};
        struct msghdr msg{};
        msg.msg_iov = &iov;
        msg.msg_iovlen = 1;
        if (got_sync) {
            msg.msg_control = cmsg_buf;
            msg.msg_controllen = sizeof(cmsg_buf);
            struct cmsghdr* cmsg = CMSG_FIRSTHDR(&msg);
            cmsg->cmsg_level = SOL_SOCKET;
            cmsg->cmsg_type = SCM_RIGHTS;
            cmsg->cmsg_len = CMSG_LEN(sizeof(int));
            std::memcpy(CMSG_DATA(cmsg), &sync_fd, sizeof(int));
        }
        const ssize_t sent = ::sendmsg(dmabuf_sock_, &msg, MSG_NOSIGNAL);
        if (sync_fd >= 0) ::close(sync_fd);
        if (sent != static_cast<ssize_t>(sizeof(pkt))) {
            CloseDmabufSocketLocked();
            return false;
        }
        dmabuf_slot_busy_[dmabuf_slot] = true;
        dmabuf_next_slot_ = 1u - dmabuf_slot;
        if (out_aadt_us) *out_aadt_us = 0;
        if (out_nvenc_us) *out_nvenc_us = 0;
        return true;
    }
    fence_in_flight_ = true;
    capture_fence_frame_=job.frame;
    if (use_nvenc) nvenc_external_owned_[encode_slot] = true;

    // Optional early consumer dispatch. A bounded Vulkan host wait is
    // required before issuing CUDA's external wait, since the latter has
    // no timeout if a GPU/driver fails to produce the ready signal.
    bool early_encoded=false,async_failed=false,async_stale=false;
    if(early_timeline_dispatch_ && use_async && (timeline || deferred_capture_) &&
        (!async_outstanding_ || async_nvenc_worker_.Ready())) {
        async_failed=!DrainAsyncNvencLocked();
        async_wait_us_=0;
        if(out_nvenc_us)*out_nvenc_us=async_last_us_;
        if(!async_failed && !IsEncodeJobStale(job)) {
            const std::array<float,2> gl{used_gaze_l[0],used_gaze_l[1]};
            const std::array<float,2> gr{used_gaze_r[0],used_gaze_r[1]};
            async_encode_result_=EncodeFrameResult::Failed;async_encode_us_=0;
            const bool defer=deferred_capture_;
            const uint64_t timeout=strict_read_hold_?UINT64_MAX:200'000'000ULL;
            if(defer)capture_completion_.Reset();
            if(async_nvenc_worker_.Submit([this,job,eye_w,eye_h,cur_enc_codec,cur_idr_seq,
                gl,gr,encode_slot,timeline,ready_value,t_submit,defer,timeout] {
                if(defer) {
                    // A single bounded fence wait serves BOTH capture retirement
                    // and encoder readiness. Do not hold the completion latch
                    // until NVENC or socket transmission finishes.
                    const VkResult result=pfn_wait_fences_(device_,1,&fence_,VK_TRUE,timeout);
                    const auto completed_at=std::chrono::steady_clock::now();
                    if(result==VK_SUCCESS || result==VK_ERROR_DEVICE_LOST)MarkRead(job.frame);
                    capture_completion_.Publish(result,completed_at);
                    if(result!=VK_SUCCESS){++early_timeline_timeouts_;return;}
                } else if(!WaitEncodeTimeline(timeline,ready_value,200'000'000ULL)){
                    ++early_timeline_timeouts_;return;
                }
                const auto ready=std::chrono::steady_clock::now();
                const auto elapsed=std::chrono::duration_cast<std::chrono::microseconds>(ready-t_submit).count();
                async_encode_result_=RunEncodedFrame(job,eye_w,eye_h,cur_enc_codec,cur_idr_seq,
                    gl.data(),gr.data(),NowNs(),elapsed,encode_slot,&async_encode_us_,ready_value);
            })) {
                async_outstanding_=true;next_nvenc_slot_=1u-encode_slot;early_encoded=true;
                ++early_timeline_dispatches_;
            }
        }
    }

    if(deferred_capture_ && early_encoded) {
        for(unsigned eye=0;eye<2;++eye){
            deferred_capture_profile_.axis[eye]=axis_pending[eye];
            deferred_capture_profile_.generated[eye]=axis_generated[eye];
        }
        deferred_capture_profile_.tuning=tuning;
        deferred_capture_profile_.adapt=adapt_frame;
        deferred_capture_profile_.mask=variant_mask;
        deferred_capture_profile_.submitted=t_submit;
        deferred_retire_outstanding_=true;
        deferred_profile_pending_=true;
        ++deferred_capture_submits_;
        // The encoder worker owns the fence wait until it publishes the
        // completion milestone. It can continue encoding independently.
        return true;
    }

    if(!RetireCaptureFenceLocked(200'000'000ULL)) {
        // The worker may have no later jobs. Strict hold must not depend
        // on a future Present to retire a timed-out capture.
        if(strict_read_hold_ && fence_in_flight_)RetireCaptureFenceLocked(UINT64_MAX);
        return false;
    }
    auto t_fenced = std::chrono::steady_clock::now();
    const int64_t cap_ns=NowNs();
    const int64_t vk_aadt_us=std::chrono::duration_cast<std::chrono::microseconds>(t_fenced-t_submit).count();
    if(use_async && !early_encoded && !async_failed) {
        const auto wait_start=std::chrono::steady_clock::now();
        if(nonblocking_encode_ && async_outstanding_ && !async_nvenc_worker_.Ready()) {
            // Keep the current capture slot free for the next frame. The
            // other slot remains exclusively owned by the active consumer.
            ++encode_backpressure_drops_;async_stale=true;
        } else async_failed=!DrainAsyncNvencLocked();
        async_wait_us_=std::chrono::duration_cast<std::chrono::microseconds>(
            std::chrono::steady_clock::now()-wait_start).count();
        if(out_nvenc_us)*out_nvenc_us=async_last_us_;
        if(!async_failed && !async_stale) {
            if(IsEncodeJobStale(job)){++late_encode_drops_;async_stale=true;}
            else {
                const std::array<float,2> gl{used_gaze_l[0],used_gaze_l[1]};
                const std::array<float,2> gr{used_gaze_r[0],used_gaze_r[1]};
                async_encode_result_=EncodeFrameResult::Failed;async_encode_us_=0;
                // Start NVENC before CPU reads timestamp results or runs
                // adaptation/cache bookkeeping; capture fence is already retired.
                if(async_nvenc_worker_.Submit([this,job,eye_w,eye_h,cur_enc_codec,cur_idr_seq,gl,gr,
                                               cap_ns,vk_aadt_us,encode_slot,ready_value] {
                    async_encode_result_=RunEncodedFrame(job,eye_w,eye_h,cur_enc_codec,cur_idr_seq,
                        gl.data(),gr.data(),cap_ns,vk_aadt_us,encode_slot,&async_encode_us_,ready_value);
                })) {
                    async_outstanding_=true;next_nvenc_slot_=1u-encode_slot;early_encoded=true;
                }
            }
        }
    }
    CollectCaptureProfileLocked(axis_pending,axis_generated,use_fused,tuning,adapt_frame,variant_mask);

    if (use_nvenc) {
        if(out_aadt_us)*out_aadt_us=vk_aadt_us;
        if(async_failed||async_stale)return false;
        if(early_encoded)return true;
        // Thread startup failure: encode the completed slot synchronously.
        const auto result=RunEncodedFrame(job,eye_w,eye_h,cur_enc_codec,cur_idr_seq,
            used_gaze_l,used_gaze_r,cap_ns,vk_aadt_us,encode_slot,out_nvenc_us,ready_value);
        if(result==EncodeFrameResult::Failed && use_fused) fused_failed_=true;
        return result==EncodeFrameResult::Encoded;
    }

    if (use_dmabuf) {
        const float q2 = job.pose_rot[0] * job.pose_rot[0] + job.pose_rot[1] * job.pose_rot[1] +
                         job.pose_rot[2] * job.pose_rot[2] + job.pose_rot[3] * job.pose_rot[3];
        const bool pose_ok = std::isfinite(q2) && q2 > 0.5f && q2 < 1.5f &&
                             std::isfinite(job.pose_pos[0]) && std::isfinite(job.pose_pos[1]) &&
                             std::isfinite(job.pose_pos[2]);
        DmabufFramePacket pkt{};
        pkt.magic = kDmabufFrameMagic;
        pkt.generation = dmabuf_gen_;
        pkt.slot = dmabuf_slot;
        pkt.frame_index = ++dmabuf_frame_index_;
        if (pkt.frame_index == 0) pkt.frame_index = ++dmabuf_frame_index_;
        pkt.width = total_w;
        pkt.height = eye_h;
        pkt.pose_flags = pose_ok ? 1u : 0u;
        for (int i = 0; i < 4; ++i) pkt.pose_rot[i] = job.pose_rot[i];
        for (int i = 0; i < 3; ++i) pkt.pose_pos[i] = job.pose_pos[i];
        pkt.left_gaze[0] = used_gaze_l[0];
        pkt.left_gaze[1] = used_gaze_l[1];
        pkt.right_gaze[0] = used_gaze_r[0];
        pkt.right_gaze[1] = used_gaze_r[1];
        pkt.pose_ts_ns = job.pose_ts_ns;
        pkt.capture_ts_ns = cap_ns;
        const ssize_t sent = ::send(dmabuf_sock_, &pkt, sizeof(pkt), MSG_NOSIGNAL);
        if (sent != static_cast<ssize_t>(sizeof(pkt))) {
            CloseDmabufSocketLocked();
            return false;
        }
        dmabuf_slot_busy_[dmabuf_slot] = true;
        dmabuf_next_slot_ = 1u - dmabuf_slot;
        if (out_aadt_us) *out_aadt_us = vk_aadt_us;
        if (out_nvenc_us) *out_nvenc_us = 0;
        if (timing_log_count_ < 5) {
            ++timing_log_count_;
            if (auto* log = vr::VRDriverLog()) {
                char msg[192];
                std::snprintf(msg, sizeof(msg),
                              "[pico_linux] Present DMA-BUF timing #%u: gpu_wait=%lldus slot=%u %ux%u\n",
                              timing_log_count_, static_cast<long long>(vk_aadt_us),
                              dmabuf_slot, total_w, eye_h);
                log->Log(msg);
            }
        }
        return true;
    }

    // Fallback SHM path (non-NVIDIA GPUs)
    auto* hdr = reinterpret_cast<ShmFrameHeader*>(shm_ptr_);
    hdr->magic = kShmMagic;
    hdr->version = 2;
    uint64_t seq = (hdr->seq.load(std::memory_order_relaxed) + 1ULL) & ~1ULL;
    hdr->seq.store(seq + 1, std::memory_order_release); // odd = writing
    std::atomic_thread_fence(std::memory_order_release);
    hdr->width = total_w;
    hdr->height = eye_h;
    hdr->stride = stride;
    hdr->format = out_shm_format;
    hdr->timestamp_ns = NowNs();
    hdr->left_gaze[0] = used_gaze_l[0];
    hdr->left_gaze[1] = used_gaze_l[1];
    hdr->right_gaze[0] = used_gaze_r[0];
    hdr->right_gaze[1] = used_gaze_r[1];
    const float q2 = job.pose_rot[0] * job.pose_rot[0] + job.pose_rot[1] * job.pose_rot[1] +
                     job.pose_rot[2] * job.pose_rot[2] + job.pose_rot[3] * job.pose_rot[3];
    const bool pose_ok = std::isfinite(q2) && q2 > 0.5f && q2 < 1.5f &&
                         std::isfinite(job.pose_pos[0]) && std::isfinite(job.pose_pos[1]) &&
                         std::isfinite(job.pose_pos[2]);
    for (int i = 0; i < 4; ++i) hdr->pose_rot[i] = job.pose_rot[i];
    for (int i = 0; i < 3; ++i) hdr->pose_pos[i] = job.pose_pos[i];
    hdr->pose_ts_ns = job.pose_ts_ns;
    hdr->pose_flags = pose_ok ? 1u : 0u;
    std::memcpy(shm_ptr_ + kShmHeaderSize, staging_mapped_, bytes);
    hdr->seq.store(seq + 2, std::memory_order_release); // even = stable
    auto t_copied = std::chrono::steady_clock::now();
    const int64_t wait_us =
        std::chrono::duration_cast<std::chrono::microseconds>(t_fenced - t_submit).count();
    const int64_t copy_us =
        std::chrono::duration_cast<std::chrono::microseconds>(t_copied - t_fenced).count();
    if (out_aadt_us) *out_aadt_us = wait_us;
    if (out_nvenc_us) *out_nvenc_us = copy_us;

    if (timing_log_count_ < 5) {
        ++timing_log_count_;
        if (auto* log = vr::VRDriverLog()) {
            char msg[192];
            std::snprintf(msg, sizeof(msg),
                          "[pico_linux] Present timing #%u: gpu_wait=%lldus shm_memcpy=%lldus bytes=%zu\n",
                          timing_log_count_, static_cast<long long>(wait_us),
                          static_cast<long long>(copy_us), bytes);
            log->Log(msg);
        }
    }
    return true;
}

bool LinuxDirectModeVulkan::IsEncodeJobStale(const EncodeJob& job) const {
    const auto budget = pico_nv12::FrameAgeBudget::EncodeStale(GetVsyncInterval());
    return std::chrono::steady_clock::now() - job.enqueue_tp > budget;
}
