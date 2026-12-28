// Out-of-line LinuxDirectModeVulkan method definitions (present.inc).
// Included at the bottom of direct_mode_vulkan.inc inside the anonymous namespace.

void LinuxDirectModeVulkan::SetStreamState(uint32_t enc_codec, uint32_t enc_bitrate_kbps, uint32_t fps,
                    uint32_t force_idr_seq, const float hmd_rot[4],
                    const float hmd_pos[3], const float hmd_ang_vel[3],
                    int64_t pose_ts_ns, uint32_t aadt_mode) {
    if (fps >= 30 && fps <= 144) {
        SetRefreshRate(static_cast<float>(fps));
    }
    std::lock_guard<std::mutex> lk(dp_meta_mu_);
    const uint32_t prev_codec = enc_codec_;
    enc_codec_ = enc_codec;
    if (prev_codec == 0 && enc_codec != 0) {
        dmabuf_reset_pending_.store(true, std::memory_order_release);
    } else if (prev_codec != 0 && enc_codec == 0) {
        dmabuf_reset_pending_.store(true, std::memory_order_release);
    }
    // 0 = ET-AADT + Fixed Curve 1 (20.6.7+), 1 = Fixed-AADT Curve 1/2 (10.6.6 / PICO 4 Ultra), 2 = plain copy
    enc_aadt_mode_ = (aadt_mode <= 2u) ? aadt_mode : 0u;
    if (enc_bitrate_kbps >= 2000) enc_bitrate_kbps_ = enc_bitrate_kbps;
    if (fps >= 30 && fps <= 144) enc_fps_ = fps;
    enc_force_idr_seq_ = force_idr_seq;
    if (hmd_ang_vel) {
        for (int i = 0; i < 3; ++i) cur_pose_ang_vel_[i] = hmd_ang_vel[i];
    }
    const float qn2 = hmd_rot[0] * hmd_rot[0] + hmd_rot[1] * hmd_rot[1] +
                      hmd_rot[2] * hmd_rot[2] + hmd_rot[3] * hmd_rot[3];
    if (std::isfinite(qn2) && qn2 >= 0.5f) {
        for (int i = 0; i < 4; ++i) cur_pose_rot_[i] = hmd_rot[i];
        for (int i = 0; i < 3; ++i) cur_pose_pos_[i] = hmd_pos[i];
        cur_pose_ts_ns_ = pose_ts_ns;
        if (pose_ts_ns > 0 && pose_ts_ns != last_ring_ts_ns_) {
            last_ring_ts_ns_ = pose_ts_ns;
            auto& slot = pose_ring_[pose_ring_head_];
            for (int i = 0; i < 4; ++i) slot.rot[i] = hmd_rot[i];
            for (int i = 0; i < 3; ++i) slot.pos[i] = hmd_pos[i];
            QuatXyzwToMat33(hmd_rot, slot.mat);
            slot.ts_ns = pose_ts_ns;
            slot.recv_tp = std::chrono::steady_clock::now();
            slot.valid = true;
            pose_ring_head_ = (pose_ring_head_ + 1u) % kPoseRingSize;
            dp_pose_rx_count_.fetch_add(1, std::memory_order_relaxed);
        }
    }
}

void LinuxDirectModeVulkan::CreateSwapTextureSet(
    uint32_t unPid,
    const vr::IVRDriverDirectModeComponent::SwapTextureSetDesc_t* pDesc,
    vr::IVRDriverDirectModeComponent::SwapTextureSet_t* pOut) {
    auto logf = [](const char* fmt, ...) {
        if (auto* log = vr::VRDriverLog()) {
            char msg[512];
            va_list ap;
            va_start(ap, fmt);
            std::vsnprintf(msg, sizeof(msg), fmt, ap);
            va_end(ap);
            log->Log(msg);
        }
    };
    std::lock_guard<std::mutex> elk(enc_mu_);
    std::lock_guard<std::mutex> plk(present_mu_);
    if (!pDesc || !pOut) return;
    for (int i = 0; i < 3; ++i) pOut->rSharedTextureHandles[i] = 0;
    pOut->unTextureFlags = 0;
    if (!ready_) {
        logf("[pico_linux] CreateSwapTextureSet: not ready (pid=%u)\n", unPid);
        return;
    }

    auto* ipc = vr::VRIPCResourceManager();
    if (!ipc) {
        logf("[pico_linux] CreateSwapTextureSet: VRIPCResourceManager() null (pid=%u)\n", unPid);
        return;
    }

    VkFormat vk_fmt = ResolveVkFormat(pDesc->nFormat);
    const bool is_comp_owned = IsPidVrCompositor(unPid);
    SwapSet set{};
    set.pid = unPid;
    set.next_index = 0;
    bool all_ok = true;
    logf("[pico_linux] CreateSwapTextureSet: pid=%u(%s) req %ux%u fmt=%u samples=%u -> vk=%d\n",
         unPid, is_comp_owned ? "compositor" : "app", pDesc->nWidth, pDesc->nHeight,
         pDesc->nFormat, pDesc->nSampleCount, static_cast<int>(vk_fmt));

    for (int i = 0; i < 3; ++i) {
        vr::SharedTextureHandle_t h = 0;
        bool ok = NewSharedColorImage(ipc, static_cast<uint32_t>(vk_fmt),
            pDesc->nWidth, pDesc->nHeight,
            VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_SAMPLED_BIT |
                VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT, &h);
        if (!ok || h == 0) {
            logf("[pico_linux] CreateSwapTextureSet: NewSharedVulkanImage[%d] FAILED pid=%u %ux%u fmt=%u(vk=%d) h=0x%llx\n",
                 i, unPid, pDesc->nWidth, pDesc->nHeight, pDesc->nFormat,
                 static_cast<int>(vk_fmt), static_cast<unsigned long long>(h));
            all_ok = false;
            break;
        }
        uint64_t ipc_handle = 0;
        int fd = -1;
        if (!ipc->RefResource(h, &ipc_handle) || !ipc->ReceiveSharedFd(ipc_handle, &fd) || fd < 0) {
            logf("[pico_linux] CreateSwapTextureSet: RefResource/ReceiveSharedFd[%d] FAILED pid=%u h=0x%llx ipc=0x%llx fd=%d\n",
                 i, unPid, static_cast<unsigned long long>(h),
                 static_cast<unsigned long long>(ipc_handle), fd);
            if (fd >= 0) ::close(fd);
            ipc->UnrefResource(h);
            all_ok = false;
            break;
        }

        int sync_fd = ::dup(fd);
        ImportedTex tex{};
        if (!ImportOpaqueFdImageLocked(h, fd, pDesc->nWidth, pDesc->nHeight, vk_fmt, unPid, &tex)) {
            logf("[pico_linux] CreateSwapTextureSet: ImportOpaqueFdImage[%d] FAILED pid=%u %ux%u vk=%d fd=%d (cross-GPU dma-buf import?)\n",
                 i, unPid, pDesc->nWidth, pDesc->nHeight, static_cast<int>(vk_fmt), fd);
            if (sync_fd >= 0) ::close(sync_fd);
            if (fd >= 0) ::close(fd);
            ipc->UnrefResource(h);
            all_ok = false;
            break;
        }
        tex.sync_fd = sync_fd;
        tex.compositor_owned = is_comp_owned;
        // Keep the creation/process reference alive until DestroySwapTextureSet();
        // RefResource() is per-process, so unreffing here destroys the handle before vrcompositor can ref it.
        textures_[h] = tex;
        set.handles[i] = h;
        pOut->rSharedTextureHandles[i] = h;
    }

    if (!all_ok) {
        for (int i = 0; i < 3; ++i) {
            if (set.handles[i] != 0) {
                DestroySingleTextureLocked(set.handles[i]);
            }
            pOut->rSharedTextureHandles[i] = 0;
        }
        return;
    }

    if (auto* log = vr::VRDriverLog()) {
        char msg[256];
        std::snprintf(msg, sizeof(msg),
                      "[pico_linux] CreateSwapTextureSet: pid=%u(%s) %ux%u fmt=%u (vk=%d) h0=0x%llx\n",
                      unPid, is_comp_owned ? "compositor" : "app",
                      pDesc->nWidth, pDesc->nHeight, pDesc->nFormat,
                      static_cast<int>(vk_fmt),
                      static_cast<unsigned long long>(set.handles[0]));
        log->Log(msg);
    }
    swap_sets_.push_back(set);
}

void LinuxDirectModeVulkan::DestroySwapTextureSet(vr::SharedTextureHandle_t h) {
    if (h == 0) return;
    std::lock_guard<std::mutex> elk(enc_mu_);
    std::lock_guard<std::mutex> plk(present_mu_);
    AdvanceSwapEpochAndDrainLocked();
    if (!WaitSwapTextureReadsLocked()) return;
    auto it = std::find_if(swap_sets_.begin(), swap_sets_.end(), [h](const SwapSet& s) {
        return s.handles[0] == h || s.handles[1] == h || s.handles[2] == h;
    });
    if (it == swap_sets_.end()) return;
    for (auto sh : it->handles) {
        DestroySingleTextureLocked(sh);
    }
    swap_sets_.erase(it);
}

void LinuxDirectModeVulkan::DestroyAllSwapTextureSets(uint32_t pid) {
    std::lock_guard<std::mutex> elk(enc_mu_);
    std::lock_guard<std::mutex> plk(present_mu_);
    AdvanceSwapEpochAndDrainLocked();
    if (!WaitSwapTextureReadsLocked()) return;
    for (auto it = swap_sets_.begin(); it != swap_sets_.end();) {
        if (it->pid == pid) {
            for (auto sh : it->handles) {
                DestroySingleTextureLocked(sh);
            }
            it = swap_sets_.erase(it);
        } else {
            ++it;
        }
    }
}

void LinuxDirectModeVulkan::GetNextSwapTextureSetIndex(vr::SharedTextureHandle_t handles[2], uint32_t (*pIndices)[2]) {
    std::lock_guard<std::mutex> plk(present_mu_);
    if (!pIndices) return;
    SwapSet* sets[2]{};
    for(int eye=0;eye<2;++eye){
        if(!handles[eye])continue;
        for(auto& s:swap_sets_){
            if(s.handles[0]==handles[eye] || s.handles[1]==handles[eye] || s.handles[2]==handles[eye]){
                sets[eye]=&s;break;
            }
        }
    }
    NextStereoSwapIndices(sets[0],sets[1],*pIndices);
}

void LinuxDirectModeVulkan::SubmitLayer(const vr::IVRDriverDirectModeComponent::SubmitLayerPerEye_t (&perEye)[2]) {
    std::lock_guard<std::mutex> plk(present_mu_);
    if (submitted_layer_count_ == submitted_layers_.size()) return;
    if (perEye[0].hTexture == 0 && perEye[1].hTexture == 0) return;
    SubmittedLayer layer{};
    layer.left = perEye[0].hTexture;
    layer.right = perEye[1].hTexture;
    layer.left_bounds = perEye[0].bounds;
    layer.right_bounds = perEye[1].bounds;

    float mat_rot[4]{};
    float mat_pos[3]{};
    const bool has_mat_pose = ExtractRigidPoseFromHmdMatrix34(perEye[0].mHmdPose, mat_rot, mat_pos);

    float fallback_rot[4]{};
    float fallback_pos[3]{};
    float cur_ang_vel[3]{};
    float matched_rot[4]{};
    float matched_pos[3]{};
    int64_t matched_ts_ns = 0;
    bool matched_history = false;
    float best_err = 1e9f;
    {
        std::lock_guard<std::mutex> dlk(dp_meta_mu_);
        for (int i = 0; i < 4; ++i) fallback_rot[i] = cur_pose_rot_[i];
        for (int i = 0; i < 3; ++i) fallback_pos[i] = cur_pose_pos_[i];
        for (int i = 0; i < 3; ++i) cur_ang_vel[i] = cur_pose_ang_vel_[i];
        matched_ts_ns = cur_pose_ts_ns_;
        if (has_mat_pose) {
            // ALVR PoseHistory::GetBestPoseMatch: search newest-first within 250 ms
            // using Frobenius distance on the 3x3 rotation matrix so we recover the EXACT
            // verbatim HMD quaternion, position, and HMD-clock `pose_ts_ns` (zero matrix->quat
            // sign flips, zero float rounding drift, zero playspace transform mismatch!).
            const auto now_tp = std::chrono::steady_clock::now();
            constexpr auto kMatchWindow = std::chrono::milliseconds(250);
            for (uint32_t step = 0; step < kPoseRingSize; ++step) {
                const uint32_t idx = (pose_ring_head_ + kPoseRingSize - 1u - step) % kPoseRingSize;
                const auto& e = pose_ring_[idx];
                if (!e.valid) break;
                if (now_tp - e.recv_tp > kMatchWindow) break;
                float dist = 0.0f;
                for (int r = 0; r < 3; ++r) {
                    for (int c = 0; c < 3; ++c) {
                        const float d = e.mat[r][c] - perEye[0].mHmdPose.m[r][c];
                        dist += d * d;
                    }
                }
                if (dist < best_err) {
                    best_err = dist;
                    matched_ts_ns = e.ts_ns;
                    for (int i = 0; i < 4; ++i) matched_rot[i] = e.rot[i];
                    for (int i = 0; i < 3; ++i) matched_pos[i] = e.pos[i];
                    matched_history = true;
                    // Squared distance cannot get smaller; keep the newest exact match.
                    if (dist == 0.0f) break;
                }
            }
        }
    }
    if (matched_history && best_err < 1e-5f) {
        for (int i = 0; i < 4; ++i) layer.pose_rot[i] = matched_rot[i];
        for (int i = 0; i < 3; ++i) layer.pose_pos[i] = matched_pos[i];
        layer.pose_matched_history = true;
    } else if (has_mat_pose) {
        // Keep quaternion hemisphere aligned with HMD's live quaternion to prevent q/-q flips
        // when SteamVR smoothly extrapolates mHmdPose between 90Hz USB pose packets.
        const float dot = mat_rot[0] * fallback_rot[0] + mat_rot[1] * fallback_rot[1] +
                          mat_rot[2] * fallback_rot[2] + mat_rot[3] * fallback_rot[3];
        const float sign = (dot < 0.0f) ? -1.0f : 1.0f;
        for (int i = 0; i < 4; ++i) layer.pose_rot[i] = mat_rot[i] * sign;
        for (int i = 0; i < 3; ++i) layer.pose_pos[i] = mat_pos[i];
    } else {
        for (int i = 0; i < 4; ++i) layer.pose_rot[i] = fallback_rot[i];
        for (int i = 0; i < 3; ++i) layer.pose_pos[i] = fallback_pos[i];
    }
    for (int i = 0; i < 4; ++i) layer.live_rot[i] = fallback_rot[i];
    for (int i = 0; i < 3; ++i) layer.ang_vel[i] = cur_ang_vel[i];
    layer.best_err = best_err;
    layer.pred_s = perEye[0].flHmdPosePredictionTimeInSecondsFromNow;
    float e01 = 0.0f;
    for (int r = 0; r < 3; ++r) {
        for (int c = 0; c < 4; ++c) {
            e01 = std::max(e01, std::fabs(perEye[0].mHmdPose.m[r][c] - perEye[1].mHmdPose.m[r][c]));
        }
    }
    layer.eye01_diff = e01;
    layer.pose_ts_ns = matched_ts_ns;

    if (submit_pose_log_count_ < 5) {
        ++submit_pose_log_count_;
        if (auto* log = vr::VRDriverLog()) {
            char msg[420];
            std::snprintf(
                msg, sizeof(msg),
                "[pico_linux] SubmitLayer #%u: mat=%d hist=%d(err=%.6f) pose q=[%.4f,%.4f,%.4f,%.4f] p=[%.3f,%.3f,%.3f] cur q=[%.4f,%.4f,%.4f,%.4f]\n",
                submit_pose_log_count_, has_mat_pose ? 1 : 0, matched_history ? 1 : 0, best_err,
                layer.pose_rot[0], layer.pose_rot[1], layer.pose_rot[2], layer.pose_rot[3],
                layer.pose_pos[0], layer.pose_pos[1], layer.pose_pos[2],
                fallback_rot[0], fallback_rot[1], fallback_rot[2], fallback_rot[3]);
            log->Log(msg);
        }
    }
    submitted_layers_[submitted_layer_count_++] = layer;
}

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
        bool any_compositor_owned=false;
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
        } else if (cur_enc_codec == 0) {
            // Idle fast-path (`enc_codec == 0` when VR streaming is stopped or not yet started):
            // return in < 5 us so vrcompositor never hits WaitForAcquire timeouts or crashes on exit!
            return;
        } else {
            job.layer_count = dp_valid_layers;
            for (uint32_t li = 0; li < dp_valid_layers; ++li) {
                job.layers[li].left_handle = dp_layers[li].left;
                job.layers[li].right_handle = dp_layers[li].right;
                job.layers[li].left_bounds = dp_layers[li].left_bounds;
                job.layers[li].right_bounds = dp_layers[li].right_bounds;
            }
            for (int i = 0; i < 4; ++i) job.pose_rot[i] = active->pose_rot[i];
            for (int i = 0; i < 3; ++i) job.pose_pos[i] = active->pose_pos[i];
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
        WriterTimelineBatch dp_timelines{};
        std::lock_guard<std::mutex> elk(enc_mu_);
        DrainAsyncNvencLocked();
        pico_dp::LinuxDpDirectOutput::DpEyeLayerInput dp_inputs[pico_dp::LinuxDpDirectOutput::kMaxDpLayers]{};
        uint32_t dp_input_cnt = 0;
        bool primary_comp_owned = false;
        const SubmittedLayer& dp_layer = dp_layers[0];
        {
            std::lock_guard<std::mutex> plk(present_mu_);
            if (!ready_) return;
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
                if (dp_motion_log_armed_ && dp_motion_log_count_ < 35u) {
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

void LinuxDirectModeVulkan::PostPresent(uint32_t throttle_frames) {
    const auto interval = GetVsyncInterval();

    // DP-VR hardware VBlank lock with running-start lead time:
    // Wait until the DisplayPort VBlank that scans out our presented frame, then sleep to
    // `lead_us` (default 3000us) BEFORE the *next* HW VBlank so `vrcompositor` renders with
    // the freshest HMD pose and `PresentDirect` (~1.8ms) completes BEFORE VBlank (cutting
    // 11.1ms of scanout queue delay while staying 1:1 locked at 90.0 Hz!).
    {
        std::unique_lock<std::mutex> dvlk(dp_vblank_mu_);
        if (dp_present_pending_ && dp_async_frame_ != 0 && dp_out_.IsKmsAsync()) {
            // Async KMS: wait (at most ~1 frame) until the previous frame is on screen, then
            // release the compositor at the next running-start point (`lead` before a real
            // vblank). Our own frame may still be rendering, which keeps the GPU fed and lets
            // the rate follow the GPU instead of falling to half the refresh rate.
            dp_present_pending_ = false;
            int64_t period_ns = dp_hw_vblank_period_ns_;
            if (period_ns < 5'000'000LL || period_ns > 25'000'000LL) {
                period_ns = std::chrono::duration_cast<std::chrono::nanoseconds>(interval).count();
            }
            const uint64_t frame = dp_async_frame_;
            const auto present_tp = dp_async_present_tp_;
            dvlk.unlock();
            dp_out_.WaitPipelineSlot(frame, present_tp + std::chrono::nanoseconds(period_ns) +
                                                std::chrono::milliseconds(1));
            std::chrono::steady_clock::time_point vb_tp;
            {
                std::lock_guard<std::mutex> plk(dp_vblank_mu_);
                vb_tp = dp_last_hw_vblank_tp_;
            }
            const int64_t lead_us = CurrentLeadUs();
            const auto per = std::chrono::nanoseconds(period_ns);
            const auto now = std::chrono::steady_clock::now();
            auto wake = vb_tp + per * (1u + throttle_frames) - std::chrono::microseconds(lead_us);
            while (wake <= now) wake += per;
            std::this_thread::sleep_until(wake);
            return;
        }
        if (dp_present_pending_ && dp_out_.IsKmsScanout()) {
            // KMS: release the compositor exactly when our own flip lands (1 frame in flight).
            dp_present_pending_ = false;
            dvlk.unlock();
            const auto max_wait = interval * 2u + std::chrono::milliseconds(5);
            const bool landed = dp_out_.WaitPresentedFlip(
                static_cast<uint64_t>(std::chrono::duration_cast<std::chrono::nanoseconds>(max_wait).count()));
            // Running start (experimental, off by default): hold the compositor until `lead` us
            // before the next vblank so its frame lands on that vblank instead of idling ~10 ms
            // in the queue. KMS flips can't tear; set via the `dp-lead-us` flag file.
            const int64_t kKmsLeadUs = CurrentLeadUs();
            if (landed && kKmsLeadUs > 0 && throttle_frames == 0) {
                int64_t period_ns = 0;
                {
                    std::lock_guard<std::mutex> plk(dp_vblank_mu_);
                    period_ns = dp_hw_vblank_period_ns_;
                }
                if (period_ns < 5'000'000LL || period_ns > 25'000'000LL) {
                    period_ns = std::chrono::duration_cast<std::chrono::nanoseconds>(interval).count();
                }
                const auto wake = dp_out_.LastFlipTime() +
                                  std::chrono::nanoseconds(period_ns - kKmsLeadUs * 1000LL);
                if (wake > std::chrono::steady_clock::now()) std::this_thread::sleep_until(wake);
            }
            if (throttle_frames > 0) {
                std::unique_lock<std::mutex> tlk(dp_vblank_mu_);
                const uint64_t wait_seq = dp_vblank_seq_ + static_cast<uint64_t>(throttle_frames);
                dp_vblank_cv_.wait_for(tlk, interval * throttle_frames + std::chrono::milliseconds(5),
                                       [this, wait_seq] {
                                           return dp_vblank_seq_ >= wait_seq ||
                                                  vsync_stop_.load(std::memory_order_acquire) || worker_stop_;
                                       });
            }
            return;
        }
        if (dp_present_pending_) {
            dp_present_pending_ = false;
            const uint64_t wait_seq = dp_target_vblank_seq_ + static_cast<uint64_t>(throttle_frames);
            const auto max_wait = interval * (1u + throttle_frames) + std::chrono::milliseconds(5);
            dp_vblank_cv_.wait_for(dvlk, max_wait, [this, wait_seq] {
                return dp_vblank_seq_ >= wait_seq || vsync_stop_.load(std::memory_order_acquire) ||
                       worker_stop_;
            });
            const bool has_vb_tp = dp_has_hw_vblank_tp_;
            const auto vb_tp = dp_last_hw_vblank_tp_;
            const int64_t period_ns = dp_hw_vblank_period_ns_;
            dvlk.unlock();

            // Keep default lead time at 0us so vrcompositor & scene apps (e.g. VRChat) get the
            // full 11.12ms frame budget and PresentDirect lands right after HW VBlank (avoiding
            // mid-scanout vertical tear lines on the 90 deg CW rotated panel and 45 FPS locks).
            static const int64_t kLeadUs = []() -> int64_t {
                if (const char* env = std::getenv("PICO_DP_LEAD_US")) {
                    long v = std::strtol(env, nullptr, 10);
                    if (v >= 0 && v <= 9000) return static_cast<int64_t>(v);
                }
                return 0;
            }();
            if (has_vb_tp && kLeadUs > 0 && period_ns > (kLeadUs + 1000) * 1000LL) {
                const auto wake_tp = vb_tp + std::chrono::nanoseconds(period_ns - kLeadUs * 1000LL);
                const auto now = std::chrono::steady_clock::now();
                if (wake_tp > now) {
                    std::this_thread::sleep_until(wake_tp);
                }
            }
            return;
        }
    }

    // ALVR PR #3425 Commit 5 (Wi-Fi / USB streaming path):
    // - While idle (`!queued`) or when SteamVR asks to throttle (`throttle_frames > 0`),
    //   keep upstream vsync-grid pacing so idle compositor doesn't spin or hit Xid 32.
    // - For `vrcompositor`'s own textures (`hold_until_read == true`, e.g. empty room / Home /
    //   Dashboard), hold PostPresent ONLY until EncodeWorker finishes the GPU read (~0.7-1.5ms,
    //   capped at 1 frame interval) so vrcompositor's right-eye write doesn't overlap our read.
    // - For scene application textures (e.g. VRChat!), return IMMEDIATELY (0 ms hold!) so
    //   holding SteamVR's submit thread never stalls the app or drops FPS!
    bool queued = false;
    bool hold_read = false;
    uint64_t wait_frame = 0;
    {
        std::lock_guard<std::mutex> rlk(read_mu_);
        queued = queued_this_present_;
        hold_read = hold_until_read_;
        wait_frame = last_queued_frame_;
    }

    if (queued && throttle_frames == 0) {
        if (hold_read && wait_frame != 0) {
            std::unique_lock<std::mutex> rlk(read_mu_);
            const auto complete=[this,wait_frame]{return read_tracker_.CompleteThrough(wait_frame)||worker_stop_;};
            if(strict_read_hold_)read_cv_.wait(rlk,complete);
            else if(!read_cv_.wait_for(rlk,interval,complete))++read_hold_timeouts_;
        }
        return;
    }

    std::chrono::steady_clock::time_point target{};
    bool has_tick = false;
    {
        std::lock_guard<std::mutex> vlk(vsync_mu_);
        if (vsync_has_last_tick_) {
            target = vsync_last_tick_ + interval * (1u + throttle_frames);
            has_tick = true;
        }
    }
    if (!has_tick) {
        std::this_thread::sleep_for(interval);
        return;
    }
    const auto now = std::chrono::steady_clock::now();
    if (target > now) {
        std::this_thread::sleep_until(target);
    }
}

void LinuxDirectModeVulkan::AdvanceSwapEpochAndDrainLocked() {
    uint64_t dropped = 0;
    {
        std::lock_guard<std::mutex> jlk(job_mu_);
        publication_.BeginEpoch(++swap_generation_);
        if (job_pending_) {
            CloseWaitFds(pending_job_.wait_fds);
            dropped = pending_job_.frame;
            job_pending_ = false;
        }
    }
    if (dropped != 0) MarkRead(dropped);
}

void LinuxDirectModeVulkan::UpdateAdaptiveLead(std::chrono::steady_clock::time_point done) {
    std::chrono::steady_clock::time_point ann{};
    {
        std::lock_guard<std::mutex> vlk(vsync_mu_);
        if (!vsync_has_last_tick_) return;
        ann = vsync_last_tick_;
    }
    int64_t period_us = 11119;
    {
        std::lock_guard<std::mutex> plk(dp_vblank_mu_);
        if (dp_hw_vblank_period_ns_ > 5'000'000LL && dp_hw_vblank_period_ns_ < 25'000'000LL) {
            period_us = dp_hw_vblank_period_ns_ / 1000LL;
        }
    }
    const int64_t work = std::chrono::duration_cast<std::chrono::microseconds>(done - ann).count();
    if (work < 0 || work > period_us) return;  // stale announcement / stalled frame
    const int64_t lead = dp_lead_us_.load(std::memory_order_acquire);
    constexpr int64_t kMin = 2500, kMargin = 1500;
    const int64_t kMax = LeadCapUs();
    auto set_lead = [&](int64_t nl, const char* why, int64_t ref) {
        nl = std::clamp<int64_t>(nl, kMin, kMax);
        if (nl == lead) return;
        dp_lead_us_.store(nl, std::memory_order_release);
        pico_dp::DpLog("[pico_dp] KMS lead %lld -> %lld us (%s, work=%lld us)\n", static_cast<long long>(lead),
                       static_cast<long long>(nl), why, static_cast<long long>(ref));
    };
    if (work > lead - 500) {  // about to miss the real vblank: back off right away
        set_lead(std::max(lead + kMargin, work + kMargin + 500), "near miss", work);
        lead_hist_n_ = 0;
        return;
    }
    lead_hist_[lead_hist_n_++] = work;
    if (lead_hist_n_ >= kLeadHist) {
        std::array<int64_t, kLeadHist> v = lead_hist_;
        std::sort(v.begin(), v.end());
        const int64_t p98 = v[(kLeadHist * 98) / 100];
        const int64_t target = p98 + kMargin;
        set_lead(target > lead ? target : std::max(target, lead - 250), "p98", p98);
        lead_hist_n_ = 0;
    }
}

void LinuxDirectModeVulkan::UpdateAdaptiveLeadAsync() {
    pico_dp::LinuxDpDirectOutput::LeadSample smp;
    while (dp_out_.PopLeadSample(&smp)) {
        const int64_t lead = dp_lead_us_.load(std::memory_order_acquire);
        constexpr int64_t kMin = 2500;
        const int64_t kMax = LeadCapUs();
        auto set_lead = [&](int64_t nl, const char* why) {
            nl = std::clamp<int64_t>(nl, kMin, kMax);
            if (nl == lead) return;
            dp_lead_us_.store(nl, std::memory_order_release);
            pico_dp::DpLog("[pico_dp] KMS lead %lld -> %lld us (%s, margin=%lld us)\n",
                           static_cast<long long>(lead), static_cast<long long>(nl), why,
                           static_cast<long long>(smp.margin_us));
        };
        if (smp.missed) {
            set_lead(lead + 1000, "missed vblank");
            lead_ok_frames_ = 0;
            lead_min_margin_ = INT64_MAX;
            continue;
        }
        if (smp.margin_us < 700) {
            set_lead(lead + (1500 - smp.margin_us), "tight");
            lead_ok_frames_ = 0;
            lead_min_margin_ = INT64_MAX;
            continue;
        }
        lead_min_margin_ = std::min(lead_min_margin_, smp.margin_us);
        if (++lead_ok_frames_ >= 180) {  // ~2 s without tight frames
            if (lead_min_margin_ > 2000) set_lead(lead - std::min<int64_t>(250, lead_min_margin_ - 1500), "slack");
            lead_ok_frames_ = 0;
            lead_min_margin_ = INT64_MAX;
        }
    }
}

void LinuxDirectModeVulkan::VsyncAnnouncerLoop() {
    ConfigureRealtimeMediaThread("vr-vsync");
    const auto running_start = GetVsyncRunningStart();
    std::fprintf(stderr, "[pico_linux] Vsync running-start lead: %lldus\n",
                 static_cast<long long>(running_start.count()));
    {
        std::lock_guard<std::mutex> vlk(vsync_mu_);
        vsync_next_ = std::chrono::steady_clock::now() + GetVsyncInterval();
        vsync_has_last_tick_ = false;
        vsync_skipped_ = 0;
    }
    uint32_t hw_vb_log_count = 0;
    bool has_prev_hw_vb = false;
    std::chrono::steady_clock::time_point prev_hw_vb{};

    while (!vsync_stop_.load(std::memory_order_acquire)) {
        const auto interval = GetVsyncInterval();

        // Hardware DisplayPort VBlank lock (exact Linux equivalent of official
        // `NvDirectModeModule::BeforeRender` waiting on the DisplayPort VSync event):
        if (dp_out_.HasHardwareVBlank()) {
            if (dp_out_.WaitForVBlank(25'000'000ULL)) {
                if (vsync_stop_.load(std::memory_order_acquire)) break;
                const auto now = std::chrono::steady_clock::now();
                if (hw_vb_log_count < 5u) {
                    const int64_t dt_us =
                        has_prev_hw_vb
                            ? std::chrono::duration_cast<std::chrono::microseconds>(now - prev_hw_vb)
                                  .count()
                            : 0;
                    ++hw_vb_log_count;
                    pico_dp::DpLog("[pico_dp] HW VBlank #%u: dt_us=%lld\n",
                                   hw_vb_log_count, static_cast<long long>(dt_us));
                }
                prev_hw_vb = now;
                has_prev_hw_vb = true;

                dp_hw_vblank_count_.fetch_add(1u, std::memory_order_relaxed);
                {
                    std::lock_guard<std::mutex> dvlk(dp_vblank_mu_);
                    if (dp_has_hw_vblank_tp_) {
                        const int64_t dt_ns =
                            std::chrono::duration_cast<std::chrono::nanoseconds>(
                                now - dp_last_hw_vblank_tp_)
                                .count();
                        if (dt_ns > 5'000'000LL && dt_ns < 25'000'000LL) {
                            dp_hw_vblank_period_ns_ =
                                (dp_hw_vblank_period_ns_ * 7LL + dt_ns) / 8LL;
                        }
                    }
                    dp_last_hw_vblank_tp_ = now;
                    dp_has_hw_vblank_tp_ = true;
                    ++dp_vblank_seq_;
                }
                dp_vblank_cv_.notify_all();

                // KMS running start: announce the vblank `lead` early (relative to the next one).
                auto announced = now;
                if (const int64_t lead_us = CurrentLeadUs(); lead_us > 0) {
                    int64_t period_ns = 0;
                    {
                        std::lock_guard<std::mutex> plk(dp_vblank_mu_);
                        period_ns = dp_hw_vblank_period_ns_;
                    }
                    announced = now + std::chrono::nanoseconds(period_ns - lead_us * 1000LL);
                    std::this_thread::sleep_until(announced);
                    if (vsync_stop_.load(std::memory_order_acquire)) break;
                }
                if (auto* host = vr::VRServerDriverHost()) {
                    host->VsyncEvent(0.0);
                }
                {
                    std::lock_guard<std::mutex> vlk(vsync_mu_);
                    vsync_last_tick_ = announced;
                    vsync_has_last_tick_ = true;
                    vsync_next_ = now + interval;
                }
                continue;
            }
            if (vsync_stop_.load(std::memory_order_acquire)) break;
            // Transient timeout or HW VBlank disabled: reset software grid to avoid catchup burst
            has_prev_hw_vb = false;
            {
                std::lock_guard<std::mutex> vlk(vsync_mu_);
                vsync_next_ = std::chrono::steady_clock::now() + interval;
            }
        } else {
            has_prev_hw_vb = false;
        }

        std::chrono::steady_clock::time_point next{};
        {
            std::lock_guard<std::mutex> vlk(vsync_mu_);
            next = vsync_next_;
        }
        const auto announce = next - GetVsyncRunningStart();
        const auto before = std::chrono::steady_clock::now();
        if (announce > before) {
            std::this_thread::sleep_until(announce);
        }
        if (vsync_stop_.load(std::memory_order_acquire)) break;

        // Signed offset (negative if wake overshot): absorbs OS timer jitter instead of drifting!
        const auto now = std::chrono::steady_clock::now();
        const double offset_s = std::chrono::duration<double>(announce - now).count();
        {
            std::lock_guard<std::mutex> dvlk(dp_vblank_mu_);
            ++dp_vblank_seq_;
        }
        dp_vblank_cv_.notify_all();
        if (auto* host = vr::VRServerDriverHost()) {
            host->VsyncEvent(offset_s);
        }

        {
            std::lock_guard<std::mutex> vlk(vsync_mu_);
            vsync_last_tick_ = next;
            vsync_has_last_tick_ = true;
            auto advance = next + interval;
            const auto after = std::chrono::steady_clock::now();
            while (advance <= after) {
                advance += interval;
                ++vsync_skipped_;
            }
            vsync_next_ = advance;
        }
    }
    dp_vblank_cv_.notify_all();
    std::lock_guard<std::mutex> vlk(vsync_mu_);
    vsync_has_last_tick_ = false;
}
