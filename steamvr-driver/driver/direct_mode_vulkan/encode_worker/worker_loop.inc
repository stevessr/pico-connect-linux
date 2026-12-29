// EncodeWorkerLoop() (part 1/4 of encode_worker.inc).
// Included in order by ../encode_worker.inc inside the anonymous namespace.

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

        if (pico_nv12::ShouldSkipBackpressuredEncode(
                nonblocking_encode_, async_outstanding_, async_nvenc_worker_)) {
            CloseWaitFds(job.wait_fds);
            MarkRead(job.frame);
            ++encode_backpressure_drops_;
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
        VulkanWriterTimelineBatch writer_waits{};
        const VulkanWriterTimelineBatch* gpu_writer_waits = nullptr;
        if (job.writer_timelines.count > 0 && has_timeline_sem_) {
            // Exact SteamVR per-texture Vulkan timeline semaphore wait (ALVR PR #3425):
            // import handles once, wait complete base-scene targets on the GPU queue,
            // and fall back to a bounded CPU wait when any target is unresolved.
            const auto t_tl0 = std::chrono::steady_clock::now();
            writer_waits = ImportWriterTimelineTargetsLocked(job.writer_timelines);
            if (writer_waits.missing != job.writer_timelines.missing) {
                if (tl_fail_log_count_ < 8) {
                    ++tl_fail_log_count_;
                    if (auto* log = vr::VRDriverLog()) {
                        char msg[192];
                        std::snprintf(msg, sizeof(msg),
                                      "[pico_linux] Batched writer timeline import failed (#%u): count=%u missing=%u/%u\n",
                                      tl_fail_log_count_, job.writer_timelines.count,
                                      writer_waits.missing, job.writer_timelines.missing);
                        log->Log(msg);
                    }
                }
                CloseWaitFds(job.wait_fds);
                MarkRead(job.frame);
                ++stat_skip_tl;
                continue;
            }
            if (writer_waits.Complete()) {
                CloseWaitFds(job.wait_fds);
                used_timeline = true;
                needs_writer_guard = false;
                gpu_writer_waits = &writer_waits;
            } else {
                const auto res = WaitImportedWritersLocked(writer_waits, age_deadline);
                const bool confirmed = res == TimelineWaitResult::Reached;
                if (!confirmed && tl_fail_log_count_ < 8) {
                    ++tl_fail_log_count_;
                    if (auto* log = vr::VRDriverLog()) {
                        char msg[192];
                        std::snprintf(msg, sizeof(msg),
                                      "[pico_linux] Batched writer timeline wait failed (#%u): count=%u res=%d\n",
                                      tl_fail_log_count_, job.writer_timelines.count, static_cast<int>(res));
                        log->Log(msg);
                    }
                }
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
            }
            tl_wait_us = std::chrono::duration_cast<std::chrono::microseconds>(
                std::chrono::steady_clock::now() - t_tl0).count();
            if (job.layer_count > 1) {
                if (gpu_writer_waits) {
                    const auto overlay_waits = ImportWriterTimelineTargetsLocked(job.overlay_timelines);
                    if (overlay_waits.Complete()) {
                        auto merged = writer_waits;
                        for (uint32_t k = 0; k < overlay_waits.count; ++k) {
                            merged.Add(overlay_waits.handles[k], overlay_waits.values[k]);
                        }
                        if (merged.Complete()) {
                            writer_waits = merged;
                        } else {
                            job.layer_count = 1;
                        }
                    } else {
                        job.layer_count = 1;
                    }
                } else {
                    // CPU fallback path: slow overlays may consume only a small part of remaining budget.
                    const auto now = std::chrono::steady_clock::now();
                    const auto margin = std::chrono::milliseconds(1);
                    if (age_deadline - now <= margin ||
                        WaitWriterTimelinesLocked(job.overlay_timelines,
                            std::min(age_deadline - margin, now + margin)) != TimelineWaitResult::Reached) {
                        job.layer_count = 1;
                    }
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
        if (ProcessEncodeJobLocked(job, &aadt_us, &nvenc_us, gpu_writer_waits)) {
            ++stat_enc;
            const uint32_t e01_m = static_cast<uint32_t>(std::min<double>(
                std::max(0.0, static_cast<double>(job.eye01_diff)) * 1000000.0, double(UINT32_MAX)));
            uint32_t cur_e01 = eye01_max_milli_.load(std::memory_order_relaxed);
            while (e01_m > cur_e01 && !eye01_max_milli_.compare_exchange_weak(cur_e01, e01_m, std::memory_order_relaxed)) {}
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
                    const auto bl_sum=bytes_l_sum_.exchange(0);
                    const auto br_sum=bytes_r_sum_.exchange(0);
                    const auto bl_max=bytes_l_max_.exchange(0);
                    const auto br_max=bytes_r_max_.exchange(0);
                    const auto idr_l=idr_l_cnt_.exchange(0);
                    const auto idr_r=idr_r_cnt_.exchange(0);
                    const auto e01_max=eye01_max_milli_.exchange(0);
                    const auto sent=sent_pairs_.exchange(0);
                    const auto late=late_encode_drops_.exchange(0);
                    const auto skips=socket_skips_.exchange(0);
                    const auto failures=encode_failures_.exchange(0);
                    gpu_samples_=gpu_us_sum_=0;
                    std::snprintf(
                        msg, sizeof(msg),
                        "[pico_linux] Worker 5s: enc=%u skip_age=%u superseded=%u skip_tl=%u skip_syncfd=%u tl=%u(avg=%lldus partial=%u) aadt=%lldus nvenc=%lldus async_wait=%lldus gpu=%lluus(n=%llu) fused_gpu=%lluus(n=%llu) read_timeout=%u backpressure_drop=%u early_tl=%u/%u deferred=%u/%llu(avg=%lluus) capture_drop=%u socket=%lluus(n=%llu) sent=%u late_enc=%u socket_skip=%u enc_fail=%u L=%llu/%uB(idr=%u) R=%llu/%uB(idr=%u) eye01=%.6f desc_writes=%u sample_q=%u tile=%ux%u lut_build=%u lut_hit=%u axis=%d merge_taps=%d fp16=%d warp=%d tune=%u/%u hist=%u/%u comp=%u layers=%u..%u gaze=%s L=[%.3f,%.3f] R=[%.3f,%.3f] moves=%u\n",
                        stat_enc, stat_skip_age, stat_superseded, stat_skip_tl, stat_skip_syncfd, stat_tl_used,
                        static_cast<long long>(avg_tl), stat_tl_partial, static_cast<long long>(avg_aadt),
                        static_cast<long long>(avg_nvenc), static_cast<long long>(async_wait_us_),
                        static_cast<unsigned long long>(gpu_avg),static_cast<unsigned long long>(gpu_samples),
                        static_cast<unsigned long long>(fused_avg),static_cast<unsigned long long>(fused_samples),read_hold_timeouts_.exchange(0),encode_backpressure_drops_.exchange(0),early_timeline_dispatches_.exchange(0),early_timeline_timeouts_.exchange(0),
                        deferred_capture_submits_,static_cast<unsigned long long>(deferred_capture_samples_),
                        static_cast<unsigned long long>(deferred_avg),capture_backpressure_drops_,
                        static_cast<unsigned long long>(socket_samples?socket_sum/socket_samples:0),static_cast<unsigned long long>(socket_samples),
                        sent,late,skips,failures,
                        static_cast<unsigned long long>(socket_samples?bl_sum/socket_samples:0),bl_max,idr_l,
                        static_cast<unsigned long long>(socket_samples?br_sum/socket_samples:0),br_max,idr_r,
                        static_cast<double>(e01_max)/1000000.0,
                        fused_desc_writes_,sampling_quality_.Level(),fused_tile_w_,fused_tile_h_,axis_lut_builds_,axis_lut_hits_,fused_anisotropic_?1:0,fused_merge_taps_?1:0,fused_half_active_?1:0,fused_frame_warp_?1:0,tile_tuner_.Frames(),autotune_tiles_?tile_tuner_.Total():0u,stat_hist_hit, stat_enc, stat_comp,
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
