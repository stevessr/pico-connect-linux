// ProcessEncodeJobLocked() release barriers, submit, async NVENC/DMA-BUF/SHM completion, and IsEncodeJobStale() (part 4/4 of encode_worker.inc).
// Continuation of process_record.inc; included in order by ../encode_worker.inc.

    VkBufferMemoryBarrier nvenc_release{};
    VkPipelineStageFlags rel_src_stage = work_stage;
    uint32_t rel_buf_count = 0;
    if (use_nvenc && !use_fused) {
        nvenc_release.sType = VK_STRUCTURE_TYPE_BUFFER_MEMORY_BARRIER;
        nvenc_release.srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT;
        nvenc_release.srcQueueFamilyIndex = queue_family_;
        nvenc_release.dstQueueFamilyIndex = VK_QUEUE_FAMILY_EXTERNAL;
        nvenc_release.buffer = nvenc_export_buf_;
        nvenc_release.size = VK_WHOLE_SIZE;
        rel_src_stage |= VK_PIPELINE_STAGE_TRANSFER_BIT;
        rel_buf_count = 1;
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
    pfn_cmd_barrier_(cmd_buf_, rel_src_stage,
                     VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, 0, 0, nullptr, rel_buf_count,
                     rel_buf_count ? &nvenc_release : nullptr, barrier_count, to_gen);

    if(sample_ts)pfn_write_timestamp_(cmd_buf_,VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT,timestamp_pool_,1);
    if(pfn_end_cmd_buf_(cmd_buf_)!=VK_SUCCESS)return false;

    VkSubmitInfo si{};
    si.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO;
    si.commandBufferCount = 1;
    si.pCommandBuffers = &active_cmd;
    const VkSemaphore timeline=use_fused && !use_dmabuf?encode_timeline_[encode_slot]:VK_NULL_HANDLE;
    auto& timeline_state=encode_timeline_state_[encode_slot];
    const uint64_t ready_value=timeline?timeline_state.NextReady():0;
    const uint64_t returned_value=timeline?timeline_state.WaitBeforeWrite():0;
    VkSemaphore wait_sems[kMaxWriterTimelines + 1]{};
    uint64_t wait_vals[kMaxWriterTimelines + 1]{};
    VkPipelineStageFlags wait_stages[kMaxWriterTimelines + 1]{};
    uint32_t wait_count = 0;
    if (writer_waits && writer_waits->Complete()) {
        const uint32_t n = std::min<uint32_t>(writer_waits->count, kMaxWriterTimelines);
        for (uint32_t i = 0; i < n; ++i) {
            wait_sems[wait_count] = writer_waits->handles[i];
            wait_vals[wait_count] = writer_waits->values[i];
            // Protect fragment/transfer/layout-transition and timestamp_pool_[0].
            wait_stages[wait_count] = VK_PIPELINE_STAGE_ALL_COMMANDS_BIT;
            ++wait_count;
        }
    }
    if (timeline && returned_value) {
        wait_sems[wait_count] = timeline;
        wait_vals[wait_count] = returned_value;
        wait_stages[wait_count] = VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT;
        ++wait_count;
    }
    VkTimelineSemaphoreSubmitInfo timeline_info{VK_STRUCTURE_TYPE_TIMELINE_SEMAPHORE_SUBMIT_INFO};
    const uint64_t bin_sig_val = 0;
    const bool need_timeline_info = (wait_count > 0) || (timeline != VK_NULL_HANDLE);
    if (wait_count > 0) {
        si.waitSemaphoreCount = wait_count;
        si.pWaitSemaphores = wait_sems;
        si.pWaitDstStageMask = wait_stages;
        timeline_info.waitSemaphoreValueCount = wait_count;
        timeline_info.pWaitSemaphoreValues = wait_vals;
    }
    if (timeline) {
        si.signalSemaphoreCount = 1;
        si.pSignalSemaphores = &timeline;
        timeline_info.signalSemaphoreValueCount = 1;
        timeline_info.pSignalSemaphoreValues = &ready_value;
    } else if (use_dmabuf_sync) {
        si.signalSemaphoreCount = 1;
        si.pSignalSemaphores = &dmabuf_sync_sems_[dmabuf_slot];
        if (need_timeline_info) {
            timeline_info.signalSemaphoreValueCount = 1;
            timeline_info.pSignalSemaphoreValues = &bin_sig_val;
        }
    }
    if (need_timeline_info) {
        si.pNext = &timeline_info;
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
            const AsyncEncodeMeta enc_meta = AsyncEncodeMeta::FromJob(job);
            const std::array<float,2> gl{used_gaze_l[0],used_gaze_l[1]};
            const std::array<float,2> gr{used_gaze_r[0],used_gaze_r[1]};
            async_encode_result_=EncodeFrameResult::Failed;async_encode_us_=0;
            const bool defer=deferred_capture_;
            const uint64_t timeout=strict_read_hold_?UINT64_MAX:200'000'000ULL;
            if(defer)capture_completion_.Reset();
            if(async_nvenc_worker_.Submit([this,enc_meta,eye_w,eye_h,cur_enc_codec,cur_idr_seq,
                gl,gr,encode_slot,timeline,ready_value,t_submit,defer,timeout] {
                if(defer) {
                    // A single bounded fence wait serves BOTH capture retirement
                    // and encoder readiness. Do not hold the completion latch
                    // until NVENC or socket transmission finishes.
                    const VkResult result=pfn_wait_fences_(device_,1,&fence_,VK_TRUE,timeout);
                    const auto completed_at=std::chrono::steady_clock::now();
                    if(result==VK_SUCCESS || result==VK_ERROR_DEVICE_LOST)MarkRead(enc_meta.frame);
                    capture_completion_.Publish(result,completed_at);
                    if(result!=VK_SUCCESS){++early_timeline_timeouts_;return;}
                } else if(!WaitEncodeTimeline(timeline,ready_value,200'000'000ULL)){
                    ++early_timeline_timeouts_;return;
                }
                const auto ready=std::chrono::steady_clock::now();
                const auto elapsed=std::chrono::duration_cast<std::chrono::microseconds>(ready-t_submit).count();
                async_encode_result_=RunEncodedFrame(enc_meta,eye_w,eye_h,cur_enc_codec,cur_idr_seq,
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
        deferred_capture_profile_.sample_ts=sample_ts;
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
                const AsyncEncodeMeta enc_meta = AsyncEncodeMeta::FromJob(job);
                const std::array<float,2> gl{used_gaze_l[0],used_gaze_l[1]};
                const std::array<float,2> gr{used_gaze_r[0],used_gaze_r[1]};
                async_encode_result_=EncodeFrameResult::Failed;async_encode_us_=0;
                // Start NVENC before CPU reads timestamp results or runs
                // adaptation/cache bookkeeping; capture fence is already retired.
                if(async_nvenc_worker_.Submit([this,enc_meta,eye_w,eye_h,cur_enc_codec,cur_idr_seq,gl,gr,
                                               cap_ns,vk_aadt_us,encode_slot,ready_value] {
                    async_encode_result_=RunEncodedFrame(enc_meta,eye_w,eye_h,cur_enc_codec,cur_idr_seq,
                        gl.data(),gr.data(),cap_ns,vk_aadt_us,encode_slot,&async_encode_us_,ready_value);
                })) {
                    async_outstanding_=true;next_nvenc_slot_=1u-encode_slot;early_encoded=true;
                }
            }
        }
    }
    CollectCaptureProfileLocked(axis_pending,axis_generated,use_fused,tuning,adapt_frame,variant_mask,sample_ts);

    if (use_nvenc) {
        if(out_aadt_us)*out_aadt_us=vk_aadt_us;
        if(async_failed||async_stale)return false;
        if(early_encoded)return true;
        // Thread startup failure: encode the completed slot synchronously.
        const auto result=RunEncodedFrame(AsyncEncodeMeta::FromJob(job),eye_w,eye_h,cur_enc_codec,cur_idr_seq,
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

bool LinuxDirectModeVulkan::IsEncodeMetaStale(const AsyncEncodeMeta& meta) const {
    const auto budget = pico_nv12::FrameAgeBudget::EncodeStale(GetVsyncInterval());
    return std::chrono::steady_clock::now() - meta.enqueue_tp > budget;
}
