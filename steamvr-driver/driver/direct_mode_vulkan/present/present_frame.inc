// Present() (part 2/3 of present.inc).
// Included in order by ../present.inc inside the anonymous namespace.

void LinuxDirectModeVulkan::Present() {
    {
        std::lock_guard<std::mutex> rlk(read_mu_);
        queued_this_present_ = false;
        hold_until_read_ = false;
    }
    {
        std::lock_guard<std::mutex> dvlk(dp_vblank_mu_);
        dp_present_pending_ = false;
    }
    EncodeJob job{};
    bool enqueue_job = false;
    bool run_dp = false;
    SubmittedLayer dp_layers[pico_dp::LinuxDpDirectOutput::kMaxDpLayers]{};
    pico_dp::LinuxDpDirectOutput::DpEyeLayerInput dp_inputs[pico_dp::LinuxDpDirectOutput::kMaxDpLayers]{};
    uint32_t dp_input_cnt = 0;
    WriterTimelineBatch dp_timelines{};
    uint64_t dp_gen = 0;
    bool any_compositor_owned = false;
    uint32_t dp_valid_layers = 0;
    uint32_t dp_layers_cnt = 0;
    uint32_t cur_dp_mode = 0;
    uint32_t cur_dp_rot = 0;
    pico_dp::DpEyeMetadata cur_meta_l{};
    pico_dp::DpEyeMetadata cur_meta_r{};
    {
        // Lock ONLY `present_mu_` (< 20 us): NEVER contend with `enc_mu_` held by EncodeWorker!
        std::lock_guard<std::mutex> plk(present_mu_);
        // Consume the batch even on an early return. The fixed backing store stays
        // valid until present_mu_ is released, so no allocation or copy is needed.
        dp_layers_cnt = submitted_layer_count_;
        submitted_layer_count_ = 0;
        if (!ready_ || dp_layers_cnt == 0) return;

        // Collect all layers that have valid imported textures for both eyes
        const SubmittedLayer* active = nullptr;
        ImportedTex* tl = nullptr;
        ImportedTex* tr = nullptr;
        uint32_t missing_layers=0;
        for (uint32_t i = 0; i < dp_layers_cnt; ++i) {
            const auto& layer = submitted_layers_[i];
            auto it_l = textures_.find(layer.left);
            auto it_r = textures_.find(layer.right);
            if (it_l != textures_.end() && it_r != textures_.end()) {
                if (!active) {
                    active = &layer;
                    tl = &it_l->second;
                    tr = &it_r->second;
                }
                if (dp_valid_layers < pico_dp::LinuxDpDirectOutput::kMaxDpLayers) {
                    auto& dst = dp_inputs[dp_valid_layers];
                    dst.left_img = it_l->second.image;
                    dst.left_fmt = it_l->second.format;
                    dst.left_bounds = layer.left_bounds;
                    dst.right_img = it_r->second.image;
                    dst.right_fmt = it_r->second.format;
                    dst.right_bounds = layer.right_bounds;
                    dp_layers[dp_valid_layers++] = layer;
                    any_compositor_owned |= it_l->second.compositor_owned || it_r->second.compositor_owned;
                }
            } else {++missing_layers;}
        }
        // Rate-limit diagnostics; topology changes reveal whether the
        // Dashboard reaches SubmitLayer or is lost before compositing.
        const auto layer_now=std::chrono::steady_clock::now();
        const bool layer_changed=dp_layers_cnt!=last_submitted_count_ || dp_valid_layers!=last_valid_count_
            || missing_layers!=last_missing_count_ || any_compositor_owned!=last_comp_owned_;
        if ((layer_changed && layer_now-last_layer_log_>=std::chrono::seconds(2))
            || layer_now-last_layer_log_>=std::chrono::seconds(10)) {
            last_layer_log_=layer_now;
            last_submitted_count_=dp_layers_cnt;last_valid_count_=dp_valid_layers;
            last_missing_count_=missing_layers;last_comp_owned_=any_compositor_owned;
            if (auto* log=vr::VRDriverLog()){
                char msg[256];
                std::snprintf(msg,sizeof(msg),
                    "[pico_linux] Layer topology: submitted=%u valid=%u missing=%u compositor_owned=%d\n",
                    dp_layers_cnt,dp_valid_layers,missing_layers,any_compositor_owned?1:0);
                log->Log(msg);
                for (uint32_t i=0;i<dp_valid_layers;++i){
                    const auto& layer=dp_layers[i];
                    const auto& l=textures_.at(layer.left);const auto& r=textures_.at(layer.right);
                    std::snprintf(msg,sizeof(msg),
                        "[pico_linux] Layer %u: L=%ux%u fmt=%d R=%ux%u fmt=%d comp=%d boundsL=[%.3f %.3f %.3f %.3f]\n",
                        i,l.width,l.height,int(l.format),r.width,r.height,int(r.format),
                        (l.compositor_owned||r.compositor_owned)?1:0,
                        layer.left_bounds.uMin,layer.left_bounds.uMax,layer.left_bounds.vMin,layer.left_bounds.vMax);
                    log->Log(msg);
                }
            }
        }
        if (!active || !tl || !tr || dp_valid_layers == 0) return;

        uint32_t cur_enc_codec = 0;
        uint32_t cur_enc_bitrate_kbps = 75000;
        uint32_t cur_enc_fps = 90;
        uint32_t cur_idr_seq = 0;
        uint32_t cur_aadt_mode = 0;
        {
            std::lock_guard<std::mutex> dlk(dp_meta_mu_);
            cur_dp_mode = dp_mode_;
            cur_dp_rot = dp_rotation_;
            cur_enc_codec = enc_codec_;
            cur_enc_bitrate_kbps = enc_bitrate_kbps_;
            cur_enc_fps = enc_fps_;
            cur_idr_seq = enc_force_idr_seq_;
            cur_aadt_mode = enc_aadt_mode_;
            cur_meta_l = dp_meta_left_;
            cur_meta_r = dp_meta_right_;
        }

        if (cur_dp_mode > 0 && has_graphics_queue_) {
            run_dp = true;
            dp_gen = swap_generation_;
            dp_input_cnt = dp_valid_layers;
            for (uint32_t li = 0; li < dp_valid_layers; ++li) {
                CollectWriterTimelinePair(dp_layers[li], dp_timelines);
            }
        } else if (cur_enc_codec == 0) {
            // Idle fast-path (`enc_codec == 0` when VR streaming is stopped or not yet started):
            // return in < 5 us so vrcompositor never hits WaitForAcquire timeouts or crashes on exit!
            return;
        } else {
            // Never promote a surviving overlay to the opaque stream base.
            if (active != &submitted_layers_[0]) return;
            job.layer_count = dp_valid_layers;
            for (uint32_t li = 0; li < dp_valid_layers; ++li) {
                job.layers[li].left_handle = dp_layers[li].left;
                job.layers[li].right_handle = dp_layers[li].right;
                job.layers[li].left_bounds = dp_layers[li].left_bounds;
                job.layers[li].right_bounds = dp_layers[li].right_bounds;
            }
            for (int i = 0; i < 4; ++i) job.pose_rot[i] = active->pose_rot[i];
            for (int i = 0; i < 3; ++i) job.pose_pos[i] = active->pose_pos[i];
            job.eye01_diff = active->eye01_diff;
            job.pose_ts_ns = active->pose_ts_ns;
            job.pose_matched_history = active->pose_matched_history;
            // Dashboard can be a later compositor-owned layer over an app scene.
            job.compositor_owned = any_compositor_owned;
            job.enc_codec = cur_enc_codec;
            job.enc_bitrate_kbps = cur_enc_bitrate_kbps;
            job.enc_fps = cur_enc_fps;
            job.idr_seq = cur_idr_seq;
            job.aadt_mode = cur_aadt_mode;
            job.meta_l = cur_meta_l;
            job.meta_r = cur_meta_r;
            job.generation = swap_generation_;
            job.enqueue_tp = std::chrono::steady_clock::now();

            // Read SteamVR's per-texture Vulkan timeline semaphore target values NOW (at Present)
            // while the write submitted for this frame is the latest value in shm!
            CollectWriterTimelinePair(dp_layers[0], job.writer_timelines);
            // Overlays do not have the scene's dma-buf/guard fallback; sample only
            // overlays with both timeline targets. Keep the scene even if none qualify.
            uint32_t kept_layers = 1;
            if (has_timeline_sem_ && job.writer_timelines.Complete()) {
                for (uint32_t li = 1; li < job.layer_count; ++li) {
                    WriterTimelineBatch layer_waits{};
                    CollectWriterTimelinePair(dp_layers[li], layer_waits);
                    if (!layer_waits.Complete()) continue;
                    for (uint32_t k = 0; k < layer_waits.count; ++k) {
                        job.overlay_timelines.Add(layer_waits.handles[k], layer_waits.values[k]);
                    }
                    job.layers[kept_layers++] = job.layers[li];
                }
            }
            job.layer_count = kept_layers;

            // Keep each confirmed fence even when the other texture uses
            // the compatibility guard. An export error must not disarm waits.
            if (job.writer_timelines.count == 0) {
                const auto left = pico_capture::ExportReadSyncFile(tl->sync_fd, tl->sync_file_unavailable);
                const auto right = pico_capture::ExportReadSyncFile(tr->sync_fd, tr->sync_file_unavailable);
                job.wait_fds[0] = left.fd;
                job.wait_fds[1] = right.fd;
                if (left.error || right.error) {
                    CloseWaitFds(job.wait_fds);
                    if (sync_export_fail_log_count_ < 8) {
                        ++sync_export_fail_log_count_;
                        if (auto* log = vr::VRDriverLog()) {
                            char msg[160];
                            std::snprintf(msg, sizeof(msg),
                                "[pico_linux] Present: dropped frame after sync_file export failure (errno L=%d R=%d)\n",
                                left.error, right.error);
                            log->Log(msg);
                        }
                    }
                    return;
                }
            }
            if (!logged_sync_fd_mode_) {
                logged_sync_fd_mode_ = true;
                if (auto* log = vr::VRDriverLog()) {
                    char msg[224];
                    std::snprintf(
                        msg, sizeof(msg),
                        "[pico_linux] Present sync mode: timeline_sem=%u timeline_missing=%u (vk_tl=%d) dma_buf_sync_file=%d/2 guard_sleep_ms=%d\n",
                        job.writer_timelines.count, job.writer_timelines.missing, has_timeline_sem_ ? 1 : 0,
                        int(job.wait_fds[0] >= 0) + int(job.wait_fds[1] >= 0), kGuardSleepMs);
                    log->Log(msg);
                }
            }
            job.frame = ++present_frame_;
            enqueue_job = true;
        }
    }

    if (run_dp) {
        std::lock_guard<std::mutex> elk(enc_mu_);
        DrainAsyncNvencLocked();
        bool primary_comp_owned = any_compositor_owned;
        const SubmittedLayer& dp_layer = dp_layers[0];
        {
            std::lock_guard<std::mutex> plk(present_mu_);
            if (!ready_) return;
            if (dp_gen != swap_generation_) {
                dp_input_cnt = 0;
                dp_timelines = {};
                primary_comp_owned = false;
                for (uint32_t li = 0; li < dp_valid_layers; ++li) {
                    auto it_l = textures_.find(dp_layers[li].left);
                    auto it_r = textures_.find(dp_layers[li].right);
                    if (it_l == textures_.end() || it_r == textures_.end()) continue;
                    auto& dst = dp_inputs[dp_input_cnt++];
                    dst.left_img = it_l->second.image;
                    dst.left_fmt = it_l->second.format;
                    dst.left_bounds = dp_layers[li].left_bounds;
                    dst.right_img = it_r->second.image;
                    dst.right_fmt = it_r->second.format;
                    dst.right_bounds = dp_layers[li].right_bounds;
                    primary_comp_owned |= it_l->second.compositor_owned || it_r->second.compositor_owned;
                    CollectWriterTimelinePair(dp_layers[li], dp_timelines);
                }
            }
        }
        if (dp_input_cnt == 0) return;
        if(!RetireCaptureFenceLocked(UINT64_MAX))return;
        // DP async handoff requires a completed modeset and a usable writer
        // target for every sampled texture. Otherwise confirm what we can on the CPU.
        const auto t_dp0 = std::chrono::steady_clock::now();
        if (dp_relink_pending_.exchange(false, std::memory_order_acq_rel)) {
            dp_out_.Relink();
        }
        if (dp_out_.EnsureActive()) {
            const auto dp_writer_deadline = std::chrono::steady_clock::now() + std::chrono::milliseconds(50);
            const auto dp_waits = ImportWriterTimelineTargetsLocked(dp_timelines);
            const bool dp_tl_ok = dp_waits.Complete();
            const bool dp_async = dp_out_.CanSubmitKmsAsync() && dp_tl_ok;
            if (!dp_async) {
                if (dp_waits.count && WaitImportedWritersLocked(dp_waits, dp_writer_deadline) !=
                                          TimelineWaitResult::Reached) {
                    if (dp_writer_fail_log_count_ < 8) {
                        ++dp_writer_fail_log_count_;
                        pico_dp::DpLog("[pico_dp] Dropped DP frame: writer wait failed (known=%u missing=%u)\n",
                                       dp_waits.count, dp_waits.missing);
                    }
                    return;
                }
                if (!dp_tl_ok && kGuardSleepMs > 0)
                    std::this_thread::sleep_for(std::chrono::milliseconds(kGuardSleepMs));
            }
            const auto t_dp1 = std::chrono::steady_clock::now();
            uint32_t fidx = ++dp_frame_index_;
            cur_meta_l.frame_index = fidx;
            cur_meta_r.frame_index = fidx;
            // Use the exact HMD pose SteamVR rendered this layer with (for artifact-free HMD TimeWarp),
            // guarding against degenerate zero quaternions.
            const float dqn2 = dp_layer.pose_rot[0] * dp_layer.pose_rot[0] +
                               dp_layer.pose_rot[1] * dp_layer.pose_rot[1] +
                               dp_layer.pose_rot[2] * dp_layer.pose_rot[2] +
                               dp_layer.pose_rot[3] * dp_layer.pose_rot[3];
            if (std::isfinite(dqn2) && dqn2 >= 0.5f) {
                for (int i = 0; i < 4; ++i) {
                    cur_meta_l.orientation[i] = dp_layer.pose_rot[i];
                    cur_meta_r.orientation[i] = dp_layer.pose_rot[i];
                }
                for (int i = 0; i < 3; ++i) {
                    cur_meta_l.position[i] = dp_layer.pose_pos[i];
                    cur_meta_r.position[i] = dp_layer.pose_pos[i];
                }
            }
            uint64_t pre_vb_seq = 0;
            int64_t vb_off_us = -1;
            {
                std::lock_guard<std::mutex> dvlk(dp_vblank_mu_);
                pre_vb_seq = dp_vblank_seq_;
                if (dp_has_hw_vblank_tp_) {
                    vb_off_us = std::chrono::duration_cast<std::chrono::microseconds>(
                                    t_dp1 - dp_last_hw_vblank_tp_)
                                    .count();
                }
            }
            pico_dp::LinuxDpDirectOutput::PresentTimings pt{};
            const bool presented = dp_out_.PresentDirect(
                cmd_buf_, fence_, dp_inputs, dp_input_cnt, cur_meta_l, cur_meta_r,
                static_cast<int32_t>(cur_dp_mode), static_cast<int32_t>(cur_dp_rot), &pt,
                dp_async ? dp_waits.handles : nullptr,
                dp_async ? dp_waits.values : nullptr,
                dp_async ? dp_waits.count : 0u);
            const auto t_dp2 = std::chrono::steady_clock::now();
            using Submission = pico_dp::LinuxDpDirectOutput::PresentSubmission;
            if (pt.submission == Submission::CallerFence) {
                // The first KMS modeset may submit synchronously even when async
                // was requested. A failed flip can also leave a submitted GPU read.
                fence_in_flight_ = true;
                RetireCaptureFenceLocked(200'000'000ULL);
            }
            if (presented) {
                const bool used_own_fence = pt.submission == Submission::BufferFence;
                const auto now = std::chrono::steady_clock::now();
                const int64_t tl_us =
                    std::chrono::duration_cast<std::chrono::microseconds>(t_dp1 - t_dp0).count();
                const int64_t fence_us =
                    std::chrono::duration_cast<std::chrono::microseconds>(now - t_dp2).count();
                const uint32_t sc_cnt = dp_out_.SwapImageCount();
                const bool hw_vb = dp_out_.HasHardwareVBlank();

                // Live head-motion pose diagnostic (logs 35 consecutive frames once head turns
                // after initial 2s startup settle)
                if (dp_motion_log_count_ < 35u) {
                    auto quat_yaw_deg = [](const float q[4]) -> float {
                        const float x = q[0], y = q[1], z = q[2], w = q[3];
                        const float siny = 2.0f * (w * y + x * z);
                        const float cosy = 1.0f - 2.0f * (y * y + x * x);
                        return std::atan2(siny, cosy) * (180.0f / 3.14159265358979323846f);
                    };
                    const float yaw_sub = quat_yaw_deg(cur_meta_l.orientation);
                    const float yaw_live = quat_yaw_deg(dp_layer.live_rot);
                    float dyaw_sub = 0.0f;
                    if (dp_has_prev_yaw_) {
                        dyaw_sub = yaw_sub - dp_prev_yaw_sub_;
                        if (dyaw_sub > 180.0f) dyaw_sub -= 360.0f;
                        if (dyaw_sub < -180.0f) dyaw_sub += 360.0f;
                    }
                    dp_prev_yaw_sub_ = yaw_sub;
                    dp_has_prev_yaw_ = true;
                    const int64_t ts_dt_us =
                        (dp_prev_pose_ts_ns_ > 0 && dp_layer.pose_ts_ns > 0)
                            ? ((dp_layer.pose_ts_ns - dp_prev_pose_ts_ns_) / 1000LL)
                            : 0LL;
                    dp_prev_pose_ts_ns_ = dp_layer.pose_ts_ns;
                    if (!dp_motion_log_armed_ && fidx > 180u && std::fabs(dyaw_sub) > 0.6f) {
                        dp_motion_log_armed_ = true;
                    }
                    if (dp_motion_log_armed_) {
                        ++dp_motion_log_count_;
                        float yaw_gap = yaw_sub - yaw_live;
                        if (yaw_gap > 180.0f) yaw_gap -= 360.0f;
                        if (yaw_gap < -180.0f) yaw_gap += 360.0f;
                        pico_dp::DpLog(
                            "[pico_dp] Motion #%02u f=%u vb_off=%lldus tl=%lldus fnc=%lldus ts_dt=%lldus hist=%d(err=%.5f) pred=%.2fms layers=%u yaw_sub=%.2f(d=%.2f) yaw_live=%.2f(gap=%.2f) w=%.3f/%.3f\n",
                            dp_motion_log_count_, fidx,
                            static_cast<long long>(vb_off_us),
                            static_cast<long long>(tl_us),
                            static_cast<long long>(fence_us),
                            static_cast<long long>(ts_dt_us),
                            dp_layer.pose_matched_history ? 1 : 0, dp_layer.best_err,
                            dp_layer.pred_s * 1000.0f, dp_input_cnt,
                            yaw_sub, dyaw_sub, yaw_live, yaw_gap,
                            cur_meta_l.orientation[3], dp_layer.live_rot[3]);
                    }
                }

                if (fidx <= 5u) {
                    pico_dp::DpLog(
                        "[pico_dp] Sync #%u: tl_cnt=%u tl_missing=%u tl_ok=%d tl_us=%lld acq_us=%lld sub_us=%lld pres_us=%lld fence_us=%lld img=%u/%u layers=%u/%u hw_vb=%d comp=%d\n",
                        fidx, dp_waits.count, dp_waits.missing, dp_tl_ok ? 1 : 0,
                        static_cast<long long>(tl_us),
                        static_cast<long long>(pt.acq_us),
                        static_cast<long long>(pt.sub_us),
                        static_cast<long long>(pt.pres_us),
                        static_cast<long long>(fence_us),
                        pt.img_idx, sc_cnt, dp_input_cnt, dp_layers_cnt, hw_vb ? 1 : 0,
                        primary_comp_owned ? 1 : 0);
                }

                // 2-second steady-state DP-VR pacing & timing telemetry
                if (!dp_stat_init_) {
                    dp_stat_init_ = true;
                    dp_stat_window_start_ = now;
                    dp_stat_vb_start_ = dp_hw_vblank_count_.load(std::memory_order_relaxed);
                    dp_stat_pose_start_ = dp_pose_rx_count_.load(std::memory_order_relaxed);
                }
                ++dp_stat_frames_;
                dp_stat_tl_sum_ += tl_us;
                dp_stat_acq_sum_ += pt.acq_us;
                dp_stat_sub_sum_ += pt.sub_us;
                dp_stat_pres_sum_ += pt.pres_us;
                dp_stat_fence_sum_ += fence_us;
                if (dp_layers_cnt > dp_stat_layers_max_) dp_stat_layers_max_ = dp_layers_cnt;
                const auto win_ms = std::chrono::duration_cast<std::chrono::milliseconds>(
                                        now - dp_stat_window_start_)
                                        .count();
                if (win_ms >= 2000 && dp_stat_frames_ > 0) {
                    const uint64_t vb_now = dp_hw_vblank_count_.load(std::memory_order_relaxed);
                    const uint64_t vb_delta = vb_now - dp_stat_vb_start_;
                    const uint64_t pose_now = dp_pose_rx_count_.load(std::memory_order_relaxed);
                    const uint64_t pose_delta = pose_now - dp_stat_pose_start_;
                    const double secs = static_cast<double>(win_ms) / 1000.0;
                    const double fps = static_cast<double>(dp_stat_frames_) / secs;
                    const double vb_hz = static_cast<double>(vb_delta) / secs;
                    const double pose_hz = static_cast<double>(pose_delta) / secs;
                    const auto pacing = dp_out_.TakePacingStats();
                    pico_dp::DpLog(
                        "[pico_dp] Stats 2s: frames=%u fps=%.1f lat=%lldus drop=%llu drain=%llu hw_vb=%d vb_hz=%.1f pose_hz=%.1f tl=%lldus acq=%lldus sub=%lldus pres=%lldus fence=%lldus sc=%u layers_max=%u q=[%.3f,%.3f,%.3f,%.3f]\n",
                        dp_stat_frames_, fps, static_cast<long long>(pacing.avg_latency_us),
                        static_cast<unsigned long long>(pacing.dropped),
                        static_cast<unsigned long long>(pacing.drains), hw_vb ? 1 : 0, vb_hz, pose_hz,
                        static_cast<long long>(dp_stat_tl_sum_ / dp_stat_frames_),
                        static_cast<long long>(dp_stat_acq_sum_ / dp_stat_frames_),
                        static_cast<long long>(dp_stat_sub_sum_ / dp_stat_frames_),
                        static_cast<long long>(dp_stat_pres_sum_ / dp_stat_frames_),
                        static_cast<long long>(dp_stat_fence_sum_ / dp_stat_frames_),
                        sc_cnt, dp_stat_layers_max_,
                        cur_meta_l.orientation[0], cur_meta_l.orientation[1],
                        cur_meta_l.orientation[2], cur_meta_l.orientation[3]);
                    dp_stat_window_start_ = now;
                    dp_stat_vb_start_ = vb_now;
                    dp_stat_pose_start_ = pose_now;
                    dp_stat_frames_ = 0;
                    dp_stat_tl_sum_ = 0;
                    dp_stat_acq_sum_ = 0;
                    dp_stat_sub_sum_ = 0;
                    dp_stat_pres_sum_ = 0;
                    dp_stat_fence_sum_ = 0;
                    dp_stat_layers_max_ = 0;
                }

                // Lock DP-VR to strictly 1 presented frame per DisplayPort VBlank:
                // If `PresentDirect` returned quickly without crossing a VBlank (e.g. triple-buffered
                // swapchain), `PostPresent()` waits for `pre_vb_seq + 1` so we NEVER slam 200+ FPS
                // into the FIFO queue or tear mid-scanout. If `vkAcquireNextImageKHR` already waited
                // across VBlank, `dp_vblank_seq_ >= pre_vb_seq + 1` is already satisfied (0ms extra wait).
                // If modeset stalled (`pres_us > 25ms` on Frame #1), re-anchor to current `dp_vblank_seq_`.
                {
                    std::lock_guard<std::mutex> dvlk(dp_vblank_mu_);
                    dp_target_vblank_seq_ = (pt.pres_us > 25000) ? (dp_vblank_seq_ + 1u) : (pre_vb_seq + 1u);
                    dp_present_pending_ = true;
                    dp_async_frame_ = used_own_fence ? fidx : 0;
                    if (used_own_fence) dp_async_present_tp_ = t_dp0;
                }
                // The lead keeps adapting while the app runs below the refresh rate. Switching it
                // off then (a87379a) only saved a little pose latency in GPU-bound apps, but
                // without it every frame misses its vblank on this path, so an app that merely
                // hitched (a loading screen) was held at half the refresh rate for good.
                if (dp_out_.IsKmsScanout() && KmsLeadMode() < 0) {
                    if (used_own_fence) {
                        UpdateAdaptiveLeadAsync();
                    } else {
                        UpdateAdaptiveLead(t_dp2);
                    }
                }
                std::lock_guard<std::mutex> rlk(read_mu_);
                queued_this_present_ = true;
                hold_until_read_ = false;
            }
        }
        return;
    }

    if (enqueue_job) {
        uint64_t replaced_frame = 0;
        {
            std::lock_guard<std::mutex> jlk(job_mu_);
            if (worker_stop_ || !publication_.Publish(job.generation, job.frame)) {
                // Not yet registered with read_tracker_; only these FDs belong to us.
                CloseWaitFds(job.wait_fds);
                return;
            }
            if (job_pending_) {
                CloseWaitFds(pending_job_.wait_fds);
                replaced_frame = pending_job_.frame;
            }
            // Register the read before publishing the job to the consumer.
            {
                std::lock_guard<std::mutex> rlk(read_mu_);
                read_tracker_.Queue(job.frame);
                read_tracker_.Retire(replaced_frame);
                last_queued_frame_ = job.frame;
                hold_until_read_ = job.compositor_owned;
                queued_this_present_ = true;
            }
            pending_job_ = job;
            job_pending_ = true;
        }
        if(replaced_frame)read_cv_.notify_all();
        job_cv_.notify_one();
    }
}
