// SetBridgeState, swap texture lifecycle, and SubmitLayer (part 1/3 of present.inc).
// Included in order by ../present.inc inside the anonymous namespace.

void LinuxDirectModeVulkan::SetBridgeState(
    uint32_t dp_mode, uint32_t dp_rotation,
    const pico_dp::DpEyeMetadata& left_meta,
    const pico_dp::DpEyeMetadata& right_meta,
    uint32_t enc_codec, uint32_t enc_bitrate_kbps, uint32_t fps,
    uint32_t force_idr_seq, const float hmd_rot[4],
    const float hmd_pos[3], const float hmd_ang_vel[3],
    int64_t pose_ts_ns, uint32_t aadt_mode) {
    if (fps >= 30 && fps <= 144) {
        SetRefreshRate(static_cast<float>(fps));
    }
    std::lock_guard<std::mutex> lk(dp_meta_mu_);
    dp_mode_ = dp_mode;
    dp_rotation_ = dp_rotation;
    dp_meta_left_ = left_meta;
    dp_meta_right_ = right_meta;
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
