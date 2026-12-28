// Included inside anonymous namespace in driver_pico_linux.cpp.
// Lightweight Vulkan importer + stereo frame copier for SteamVR Linux Direct Mode
// (IVRDriverDirectModeComponent_009 + SDK-selected IPC resource manager).
class LinuxDirectModeVulkan {
public:
    struct ImportedTex {
        vr::SharedTextureHandle_t handle = 0;
        VkImage image = VK_NULL_HANDLE;
        VkDeviceMemory memory = VK_NULL_HANDLE;
        int sync_fd = -1; // dup of shared image fd for DMA_BUF_IOCTL_EXPORT_SYNC_FILE
        bool sync_file_unavailable = false;
        uint32_t width = 0;
        uint32_t height = 0;
        VkFormat format = VK_FORMAT_R8G8B8A8_SRGB;
        uint32_t pid = 0;
        bool compositor_owned = false;
    };

    struct SwapSet {
        uint32_t pid = 0;
        vr::SharedTextureHandle_t handles[3] = {0, 0, 0};
        uint32_t next_index = 0;
    };

    struct SubmittedLayer {
        vr::SharedTextureHandle_t left = 0;
        vr::SharedTextureHandle_t right = 0;
        vr::VRTextureBounds_t left_bounds{0.0f, 0.0f, 1.0f, 1.0f};
        vr::VRTextureBounds_t right_bounds{0.0f, 0.0f, 1.0f, 1.0f};
        float pose_rot[4] = {0.0f, 0.0f, 0.0f, 1.0f};
        float pose_pos[3] = {0.0f, 1.6f, 0.0f};
        float live_rot[4] = {0.0f, 0.0f, 0.0f, 1.0f};
        float ang_vel[3] = {0.0f, 0.0f, 0.0f};
        float best_err = 0.0f;
        float pred_s = 0.0f;
        float eye01_diff = 0.0f;
        int64_t pose_ts_ns = 0;
        bool pose_matched_history = false;
    };

    bool Init() {
        {
            std::lock_guard<std::mutex> elk(enc_mu_);
            std::lock_guard<std::mutex> plk(present_mu_);
            if (ready_) return true;
            if (!InitLocked()) {
                ShutdownLocked();
                return false;
            }
            // Fence any Present delayed across shutdown/re-init.
            std::lock_guard<std::mutex> jlk(job_mu_);
            publication_.BeginEpoch(++swap_generation_);
        }
        StartBackgroundThreads();
        return true;
    }

    void Shutdown() {
        StopBackgroundThreads();
        std::lock_guard<std::mutex> elk(enc_mu_);
        std::lock_guard<std::mutex> plk(present_mu_);
        ShutdownLocked();
    }

    bool IsReady() const { return ready_; }
    void SetTargetEyeSize(uint32_t w, uint32_t h) {
        if (w >= 320 && w <= 8192 && h >= 320 && h <= 8192) {
            target_eye_w_.store(w & ~1u, std::memory_order_relaxed);
            target_eye_h_.store(h & ~1u, std::memory_order_relaxed);
        }
    }
    void SetRefreshRate(float fps) {
        if (fps >= 30.0f && fps <= 144.0f) {
            const int64_t iv_ns = static_cast<int64_t>(std::llround(1e9 / static_cast<double>(fps)));
            vsync_interval_ns_.store(iv_ns, std::memory_order_relaxed);
        }
    }
    void SetDpState(uint32_t dp_mode, uint32_t dp_rotation,
                    const pico_dp::DpEyeMetadata& left_meta,
                    const pico_dp::DpEyeMetadata& right_meta) {
        std::lock_guard<std::mutex> lk(dp_meta_mu_);
        dp_mode_ = dp_mode;
        dp_rotation_ = dp_rotation;
        dp_meta_left_ = left_meta;
        dp_meta_right_ = right_meta;
    }
    struct PoseHistoryEntry {
        float rot[4] = {0.0f, 0.0f, 0.0f, 1.0f};
        float pos[3] = {0.0f, 1.6f, 0.0f};
        float mat[3][3] = {{1,0,0},{0,1,0},{0,0,1}};
        int64_t ts_ns = 0;
        std::chrono::steady_clock::time_point recv_tp{};
        bool valid = false;
    };

    // `seq` comes with every bridge packet; a change asks for a DP output restart.
    void SetDpRelinkSeq(uint32_t seq) {
        const uint32_t prev = dp_relink_seq_.exchange(seq, std::memory_order_acq_rel);
        if (dp_relink_seq_seen_ && prev != seq) dp_relink_pending_.store(true, std::memory_order_release);
        dp_relink_seq_seen_ = true;
    }
    uint32_t DpStatus() const { return dp_out_.Status(); }
    uint32_t DpModesets() const { return dp_out_.Modesets(); }

    void SetStreamState(uint32_t enc_codec, uint32_t enc_bitrate_kbps, uint32_t fps,
                        uint32_t force_idr_seq, const float hmd_rot[4],
                        const float hmd_pos[3], const float hmd_ang_vel[3],
                        int64_t pose_ts_ns, uint32_t aadt_mode = 0) {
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
    bool HasAdapterLuid(uint64_t* out_luid) const {
        if (has_luid_ && out_luid) {
            *out_luid = adapter_luid_;
            return true;
        }
        return false;
    }
    const char* GpuName() const { return gpu_name_; }

    void CreateSwapTextureSet(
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

    bool WaitSwapTextureReadsLocked() {
        if (!RetireCaptureFenceLocked(UINT64_MAX)) return false;
        if (dp_out_.WaitAsyncRendersIdle(std::chrono::steady_clock::now() + std::chrono::milliseconds(500))) {
            return true;
        }
        // The KMS path owns its own fences. Never free textures referenced by them.
        return device_ && pfn_dev_wait_idle_ && pfn_dev_wait_idle_(device_) == VK_SUCCESS;
    }

    void DestroySwapTextureSet(vr::SharedTextureHandle_t h) {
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

    void DestroyAllSwapTextureSets(uint32_t pid) {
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

    void GetNextSwapTextureSetIndex(vr::SharedTextureHandle_t handles[2], uint32_t (*pIndices)[2]) {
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

    void SubmitLayer(const vr::IVRDriverDirectModeComponent::SubmitLayerPerEye_t (&perEye)[2]) {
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

    void Present() {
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

    void PostPresent(uint32_t throttle_frames) {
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

    uint32_t TakeSkippedVsyncs() {
        std::lock_guard<std::mutex> vlk(vsync_mu_);
        const uint64_t skipped = vsync_skipped_;
        vsync_skipped_ = 0;
        return static_cast<uint32_t>(std::min<uint64_t>(skipped, UINT32_MAX));
    }

private:
    static constexpr int kGuardSleepMs = 4;
    static std::chrono::microseconds GetVsyncRunningStart() {
        static const std::chrono::microseconds lead = []() {
            int us = 2000;
            if (const char* env = std::getenv("PICO_VSYNC_RUNNING_START_US")) {
                const int parsed = std::atoi(env);
                if (parsed >= 500 && parsed <= 6000) us = parsed;
            }
            return std::chrono::microseconds(us);
        }();
        return lead;
    }

    static constexpr uint32_t kMaxStreamLayers = pico_dp::LinuxDpDirectOutput::kMaxDpLayers;

    static constexpr uint32_t kMaxWriterTimelines = kMaxStreamLayers * 2u;
    using WriterTimelineBatch = pico_capture::WriterTimelineTargets<uint64_t, kMaxWriterTimelines>;
    using VulkanWriterTimelineBatch = pico_capture::WriterTimelineTargets<VkSemaphore, kMaxWriterTimelines>;

    struct EncodeJob {
        struct Layer {
            vr::SharedTextureHandle_t left_handle = 0;
            vr::SharedTextureHandle_t right_handle = 0;
            vr::VRTextureBounds_t left_bounds{0.0f, 0.0f, 1.0f, 1.0f};
            vr::VRTextureBounds_t right_bounds{0.0f, 0.0f, 1.0f, 1.0f};
        };
        uint64_t frame = 0;
        uint32_t layer_count = 0;
        Layer layers[kMaxStreamLayers]{};
        float pose_rot[4] = {0.0f, 0.0f, 0.0f, 1.0f};
        float pose_pos[3] = {0.0f, 1.6f, 0.0f};
        int64_t pose_ts_ns = 0;
        bool pose_matched_history = false;
        bool compositor_owned = false;
        uint32_t enc_codec = 0;
        uint32_t enc_bitrate_kbps = 75000;
        uint32_t enc_fps = 90;
        uint32_t idr_seq = 0;
        uint32_t aadt_mode = 0;  // 0 = ET+Fixed, 1 = Fixed only (10.6.6), 2 = plain copy
        pico_dp::DpEyeMetadata meta_l{};
        pico_dp::DpEyeMetadata meta_r{};
        uint64_t generation = 0;
        WriterTimelineBatch writer_timelines{};
        WriterTimelineBatch overlay_timelines{};
        int wait_fds[2] = {-1, -1};
        std::chrono::steady_clock::time_point enqueue_tp{};
    };

    enum class TimelineWaitResult {
        Reached,
        TimedOut,
        NotImportable,
    };

    void CollectCaptureProfileLocked(const pico_nv12::AxisKey* axis_pending,const bool* axis_generated,
                                    bool use_fused,bool tuning,bool adapt_frame,unsigned variant_mask) {
        for(unsigned eye=0;eye<2;++eye)if(axis_generated[eye])fused_axis_keys_[eye]=axis_pending[eye];
        if(timestamp_pool_) {
            uint64_t ticks[4]{};
            const uint32_t count=use_fused?4u:2u;
            if(pfn_get_query_results_(device_,timestamp_pool_,0,count,count*sizeof(uint64_t),ticks,sizeof(uint64_t),
                    VK_QUERY_RESULT_64_BIT)==VK_SUCCESS) {
                const double gpu_us=pico_nv12::TimestampMicros(ticks[0],ticks[1],timestamp_bits_,timestamp_period_ns_);
                if(gpu_us>=0 && gpu_us<1e7) {
                    ++gpu_samples_;
                    gpu_us_sum_+=static_cast<uint64_t>(gpu_us+0.5);
                    double fused_us=-1;
                    if(use_fused) {
                        fused_us=pico_nv12::TimestampMicros(ticks[2],ticks[3],timestamp_bits_,timestamp_period_ns_);
                        if(fused_us>0 && fused_us<1e7){++fused_gpu_samples_;fused_gpu_us_sum_+=static_cast<uint64_t>(fused_us+.5);}
                    }
                    if(tuning) {
                        if(tile_tuner_.Observe(fused_us)) {
                            tile_cache_.Store({tile_record_key_,tile_tuner_.Median(0),tile_tuner_.BestAlternate(),tile_tuner_.Choice(),0});
                            if(auto* log=vr::VRDriverLog()) {
                                char msg[224];
                                const unsigned winner=tile_tuner_.Choice();
                                std::snprintf(msg,sizeof(msg),"[pico_linux] Variant autotune: mask=%x medians=[%.1f,%.1f,%.1f,%.1f]us selected=%u tile=%s warp=%d\n",
                                    variant_mask,tile_tuner_.Median(0),tile_tuner_.Median(1),tile_tuner_.Median(2),tile_tuner_.Median(3),
                                    winner,(fused_primary_wide_!=bool(winner&1u))?"64x8":"32x16",
                                    int(fused_warp_active_!=bool(winner&2u)));
                                log->Log(msg);
                            }
                        }
                    } else if(adapt_frame) sampling_quality_.Observe(gpu_us,GetVsyncInterval().count()/1000.0);
                }
            }
        }

    }

    struct DeferredCaptureProfile {
        pico_nv12::AxisKey axis[2]{};
        bool generated[2]{};
        bool tuning=false,adapt=false;
        unsigned mask=1;
        std::chrono::steady_clock::time_point submitted{};
    };

    bool RetireCaptureFenceLocked(uint64_t timeout) {
        if(!fence_in_flight_)return !capture_device_lost_;
        if(!device_||!fence_||!pfn_wait_fences_)return false;
        VkResult result=VK_NOT_READY;
        if(deferred_retire_outstanding_) {
            pico_nv12::CaptureCompletion::Result completed{};
            if(!capture_completion_.Get(completed,timeout!=0))return false;
            deferred_retire_outstanding_=false;
            result=static_cast<VkResult>(completed.status);
            deferred_retire_time_=completed.time;
        }
        if(result!=VK_SUCCESS && result!=VK_ERROR_DEVICE_LOST) {
            result=pfn_wait_fences_(device_,1,&fence_,VK_TRUE,timeout);
            if(result==VK_SUCCESS)deferred_retire_time_=std::chrono::steady_clock::now();
        }
        if(result!=VK_SUCCESS && result!=VK_ERROR_DEVICE_LOST)return false;
        fence_in_flight_=false;
        const auto frame=capture_fence_frame_;capture_fence_frame_=0;
        MarkRead(frame);
        if(deferred_profile_pending_) {
            if(result==VK_SUCCESS) {
                const auto& p=deferred_capture_profile_;
                ++deferred_capture_samples_;
                deferred_capture_us_sum_+=static_cast<uint64_t>(std::max<int64_t>(0,
                    std::chrono::duration_cast<std::chrono::microseconds>(deferred_retire_time_-p.submitted).count()));
                CollectCaptureProfileLocked(p.axis,p.generated,true,p.tuning,p.adapt,p.mask);
            }
            deferred_profile_pending_=false;
        }
        if(result==VK_ERROR_DEVICE_LOST)capture_device_lost_=true;
        return result==VK_SUCCESS;
    }

    void MarkRead(uint64_t frame) {
        if (frame == 0) return;
        {
            std::lock_guard<std::mutex> rlk(read_mu_);
            read_tracker_.Retire(frame);
        }
        read_cv_.notify_all();
    }

    // Import (once) SteamVR's OPAQUE_FD timeline semaphore for GPU- or CPU-side waits.
    VkSemaphore ImportTimelineLocked(uint64_t sem_handle) {
        if(!has_timeline_sem_ || !device_ || !pfn_create_sem_ || !pfn_import_sem_fd_ || !pfn_wait_sems_)
            return VK_NULL_HANDLE;
        auto it = timeline_sems_.find(sem_handle);
        if (it == timeline_sems_.end()) {
            int fd = steamvr_sync_.DupFd(sem_handle);
            if (fd < 0) return VK_NULL_HANDLE;
            VkSemaphoreTypeCreateInfo stci{};
            stci.sType = VK_STRUCTURE_TYPE_SEMAPHORE_TYPE_CREATE_INFO;
            stci.semaphoreType = VK_SEMAPHORE_TYPE_TIMELINE;
            stci.initialValue = 0;
            VkSemaphoreCreateInfo sci{};
            sci.sType = VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO;
            sci.pNext = &stci;
            VkSemaphore sem = VK_NULL_HANDLE;
            if (pfn_create_sem_(device_, &sci, nullptr, &sem) != VK_SUCCESS || sem == VK_NULL_HANDLE) {
                ::close(fd);
                return VK_NULL_HANDLE;
            }
            VkImportSemaphoreFdInfoKHR isi{};
            isi.sType = VK_STRUCTURE_TYPE_IMPORT_SEMAPHORE_FD_INFO_KHR;
            isi.semaphore = sem;
            isi.flags = 0;
            isi.handleType = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD_BIT;
            isi.fd = fd;
            if (pfn_import_sem_fd_(device_, &isi) != VK_SUCCESS) {
                ::close(fd);
                if (pfn_destroy_sem_) pfn_destroy_sem_(device_, sem, nullptr);
                return VK_NULL_HANDLE;
            }
            // Vulkan now owns `fd` on successful import.
            it = timeline_sems_.emplace(sem_handle, sem).first;
        }
        return it->second;
    }

    // Host timeline waits can run concurrently with the capture fence wait.
    // The caller must retain the semaphore and device until this call returns.
    bool WaitEncodeTimeline(VkSemaphore sem,uint64_t value,uint64_t timeout) const {
        if(!sem||!device_||!pfn_wait_sems_)return false;
        VkSemaphoreWaitInfo wi{VK_STRUCTURE_TYPE_SEMAPHORE_WAIT_INFO};
        wi.semaphoreCount=1;wi.pSemaphores=&sem;wi.pValues=&value;
        return pfn_wait_sems_(device_,&wi,timeout)==VK_SUCCESS;
    }

    void CollectWriterTimelinePair(const SubmittedLayer& layer, WriterTimelineBatch& targets) {
        if (!has_timeline_sem_) return;
        const uint64_t handles[]{layer.left, layer.right};
        for (const auto handle : handles) {
            const uint64_t semaphore = steamvr_sync_.SemaphoreOf(handle);
            uint64_t value = 0;
            const bool usable = semaphore != 0 && steamvr_sync_.Value(semaphore, &value);
            targets.Add(usable ? semaphore : 0, value);
        }
    }

    VulkanWriterTimelineBatch ImportWriterTimelineTargetsLocked(const WriterTimelineBatch& targets) {
        VulkanWriterTimelineBatch imported{};
        imported.missing = targets.missing;
        for (uint32_t i = 0; i < targets.count; ++i) {
            imported.Add(ImportTimelineLocked(targets.handles[i]), targets.values[i]);
        }
        return imported;
    }

    TimelineWaitResult WaitWriterTimelinesLocked(
        const WriterTimelineBatch& targets, std::chrono::steady_clock::time_point deadline) {
        const auto imported = ImportWriterTimelineTargetsLocked(targets);
        // Keep the streaming rule: failure to import any known target rejects the frame.
        if (imported.missing != targets.missing) return TimelineWaitResult::NotImportable;
        return WaitImportedWritersLocked(imported, deadline);
    }

    TimelineWaitResult WaitImportedWritersLocked(
        const VulkanWriterTimelineBatch& imported, std::chrono::steady_clock::time_point deadline) {
        if (!imported.count) return TimelineWaitResult::NotImportable;
        const auto remaining = std::chrono::duration_cast<std::chrono::nanoseconds>(
            deadline - std::chrono::steady_clock::now()).count();
        if (remaining <= 0) return TimelineWaitResult::TimedOut;

        VkSemaphoreWaitInfo wait{VK_STRUCTURE_TYPE_SEMAPHORE_WAIT_INFO};
        wait.semaphoreCount = imported.count;
        wait.pSemaphores = imported.handles;
        wait.pValues = imported.values;
        return pfn_wait_sems_(device_, &wait, static_cast<uint64_t>(remaining)) == VK_SUCCESS
            ? TimelineWaitResult::Reached : TimelineWaitResult::TimedOut;
    }

    void DestroyTimelineSemLocked(uint64_t sem_handle) {
        if (sem_handle == 0) return;
        auto it = timeline_sems_.find(sem_handle);
        if (it != timeline_sems_.end()) {
            if (device_ && it->second && pfn_destroy_sem_) {
                pfn_destroy_sem_(device_, it->second, nullptr);
            }
            timeline_sems_.erase(it);
        }
    }

    void DestroyAllTimelineSemsLocked() {
        if (device_ && pfn_destroy_sem_) {
            for (auto& [h, sem] : timeline_sems_) {
                if (sem) pfn_destroy_sem_(device_, sem, nullptr);
            }
        }
        timeline_sems_.clear();
        steamvr_sync_.ForgetAll();
    }

    std::chrono::nanoseconds GetVsyncInterval() const {
        int64_t ns = vsync_interval_ns_.load(std::memory_order_relaxed);
        if (ns < 5'000'000LL || ns > 40'000'000LL) {
            ns = 11'111'111LL; // 90 Hz default
        }
        return std::chrono::nanoseconds(ns);
    }

    void StartBackgroundThreads() {
        {
            std::lock_guard<std::mutex> jlk(job_mu_);
            worker_stop_ = false;
            job_pending_ = false;
        }
        if (!encode_thread_.joinable()) {
            encode_thread_ = std::thread(&LinuxDirectModeVulkan::EncodeWorkerLoop, this);
        }
        vsync_stop_.store(false, std::memory_order_release);
        if (!vsync_thread_.joinable()) {
            vsync_thread_ = std::thread(&LinuxDirectModeVulkan::VsyncAnnouncerLoop, this);
        }
    }

    void StopBackgroundThreads() {
        // Stop VSync announcer before encode worker (exact ALVR teardown order).
        vsync_stop_.store(true, std::memory_order_release);
        dp_vblank_cv_.notify_all();
        if (vsync_thread_.joinable()) {
            vsync_thread_.join();
        }
        uint64_t dropped = 0;
        {
            std::lock_guard<std::mutex> jlk(job_mu_);
            worker_stop_ = true;
            if (job_pending_) {
                CloseWaitFds(pending_job_.wait_fds);
                dropped = pending_job_.frame;
                job_pending_ = false;
            }
        }
        if (dropped != 0) MarkRead(dropped);
        read_cv_.notify_all();
        dp_vblank_cv_.notify_all();
        job_cv_.notify_all();
        if (encode_thread_.joinable()) {
            encode_thread_.join();
        }
    }

    // Destroy holds enc_mu_ -> present_mu_ before taking the job leaf lock.
    void AdvanceSwapEpochAndDrainLocked() {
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

public:
    // Current running-start lead (0 unless KMS scanout is active).
    int64_t CurrentLeadUs() const {
        if (!dp_out_.IsKmsScanout()) return 0;
        const int64_t mode = KmsLeadMode();
        if (mode >= 0) return mode;
        return dp_lead_us_.load(std::memory_order_acquire);
    }

private:
    // `done`: when our page flip was committed. work = done - announced vsync covers the
    // compositor and our render/copy; the flip must be committed before the real vblank, which
    // is `lead` after the announced one.
    void UpdateAdaptiveLead(std::chrono::steady_clock::time_point done) {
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

    // Largest running-start lead: just under one refresh period (~10.4 ms at 90 Hz). A fixed 9 ms
    // cap was too low under game load: compositor + copy + flip then took slightly longer, every
    // frame missed its vblank by a hair and SteamVR sat at half the refresh rate.
    int64_t LeadCapUs() {
        int64_t period_us = 11111;
        {
            std::lock_guard<std::mutex> plk(dp_vblank_mu_);
            if (dp_hw_vblank_period_ns_ > 5'000'000LL && dp_hw_vblank_period_ns_ < 25'000'000LL) {
                period_us = dp_hw_vblank_period_ns_ / 1000LL;
            }
        }
        return std::max<int64_t>(3000, period_us - 700);
    }

    // Async KMS: adapt the running-start lead from landed flips. Keep the GPU-done -> vblank margin
    // around 1.5 ms: grow at once when frames come in tight or slip a vblank, shrink slowly.
    void UpdateAdaptiveLeadAsync() {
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

    void VsyncAnnouncerLoop() {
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

    void EncodeWorkerLoop() {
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

    bool ProcessEncodeJobLocked(const EncodeJob& job, int64_t* out_aadt_us, int64_t* out_nvenc_us) {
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
    bool InitLocked() {
        perf_options_=pico_nv12::PerfOptions::FromEnvOrFile();
        if(auto* log=vr::VRDriverLog()) {
            char msg[256];std::snprintf(msg,sizeof(msg),"[pico_linux] VR profile=%s requested fused=%d async=%d deferred=%d nonblock=%d external=%d fp16=%d adaptive=%d\\n",perf_options_.name,int(perf_options_.fused),int(perf_options_.async),int(perf_options_.deferred),int(perf_options_.nonblocking),int(perf_options_.external),int(perf_options_.half),int(perf_options_.adaptive));log->Log(msg);
        }
        OpenShm();

        vk_lib_ = ::dlopen("libvulkan.so.1", RTLD_NOW | RTLD_LOCAL);
        if (!vk_lib_) return false;
        pfn_get_inst_ = reinterpret_cast<PFN_vkGetInstanceProcAddr>(
            ::dlsym(vk_lib_, "vkGetInstanceProcAddr"));
        if (!pfn_get_inst_) return false;

        auto pfn_create_inst = reinterpret_cast<PFN_vkCreateInstance>(
            pfn_get_inst_(VK_NULL_HANDLE, "vkCreateInstance"));
        if (!pfn_create_inst) return false;

        VkApplicationInfo app{};
        app.sType = VK_STRUCTURE_TYPE_APPLICATION_INFO;
        app.pApplicationName = "pico_connect_linux_driver";
        app.apiVersion = VK_API_VERSION_1_2;

        auto pfn_enum_inst_ext = reinterpret_cast<PFN_vkEnumerateInstanceExtensionProperties>(
            pfn_get_inst_(VK_NULL_HANDLE, "vkEnumerateInstanceExtensionProperties"));
        std::vector<const char*> inst_exts;
        auto try_add_inst_ext = [&](const char* name) -> bool {
            if (!pfn_enum_inst_ext) return false;
            uint32_t cnt = 0;
            if (pfn_enum_inst_ext(nullptr, &cnt, nullptr) != VK_SUCCESS || cnt == 0) return false;
            std::vector<VkExtensionProperties> props(cnt);
            pfn_enum_inst_ext(nullptr, &cnt, props.data());
            for (const auto& p : props) {
                if (std::strcmp(p.extensionName, name) == 0) {
                    inst_exts.push_back(name);
                    return true;
                }
            }
            return false;
        };
        try_add_inst_ext(VK_KHR_EXTERNAL_MEMORY_CAPABILITIES_EXTENSION_NAME);
        try_add_inst_ext(VK_KHR_EXTERNAL_SEMAPHORE_CAPABILITIES_EXTENSION_NAME);
        try_add_inst_ext(VK_KHR_SURFACE_EXTENSION_NAME);
        try_add_inst_ext(VK_KHR_DISPLAY_EXTENSION_NAME);
        try_add_inst_ext(VK_EXT_DIRECT_MODE_DISPLAY_EXTENSION_NAME);
        try_add_inst_ext(VK_EXT_ACQUIRE_DRM_DISPLAY_EXTENSION_NAME);
        const bool has_disp_surf_counter =
            try_add_inst_ext(VK_EXT_DISPLAY_SURFACE_COUNTER_EXTENSION_NAME);

        VkInstanceCreateInfo ici{};
        ici.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO;
        ici.pApplicationInfo = &app;
        ici.enabledExtensionCount = static_cast<uint32_t>(inst_exts.size());
        ici.ppEnabledExtensionNames = inst_exts.empty() ? nullptr : inst_exts.data();

        bool vk12_inst = true;
        if (pfn_create_inst(&ici, nullptr, &instance_) != VK_SUCCESS) {
            app.apiVersion = VK_API_VERSION_1_1;
            vk12_inst = false;
            if (pfn_create_inst(&ici, nullptr, &instance_) != VK_SUCCESS) {
                ici.enabledExtensionCount = 0;
                ici.ppEnabledExtensionNames = nullptr;
                if (pfn_create_inst(&ici, nullptr, &instance_) != VK_SUCCESS) {
                    return false;
                }
            }
        }

        LoadInstanceProcs();
        if (!pfn_enum_phys_ || !pfn_create_device_ || !pfn_get_dev_proc_) {
            return false;
        }

        uint32_t gpu_count = 0;
        pfn_enum_phys_(instance_, &gpu_count, nullptr);
        if (gpu_count == 0) return false;
        std::vector<VkPhysicalDevice> gpus(gpu_count);
        pfn_enum_phys_(instance_, &gpu_count, gpus.data());

        // Prefer discrete GPU (e.g. NVIDIA RTX 4090)
        phys_ = gpus[0];
        for (auto g : gpus) {
            VkPhysicalDeviceProperties props{};
            pfn_get_phys_props_(g, &props);
            if (props.deviceType == VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU) {
                phys_ = g;
                break;
            }
        }

        // Capture adapter LUID & UUID so vrcompositor & CUDA pick our exact physical GPU.
        //
        // Vulkan on Linux always reports deviceLUIDValid == VK_FALSE and leaves deviceLUID
        // zeroed, yet SteamVR on Linux matches Prop_GraphicsAdapterLuid_Uint64 against the
        // first 8 bytes of the Vulkan deviceUUID (this is exactly how Valve's vrlink driver
        // logs "[HMDVulkan] VRSystem adapter LUID set to 0x..."). Without a LUID, vrcompositor
        // starts on the first enumerated Vulkan device; on a hybrid Intel + NVIDIA laptop that
        // is the Intel iGPU, which cannot import the dma-buf swapchain textures our NVIDIA
        // device creates -> "Failed to start compositor:
        // VRInitError_Compositor_CreateDriverDirectModeResolveTextures (475)".
        if (pfn_get_phys_props2_) {
            VkPhysicalDeviceProperties dev_props{};
            pfn_get_phys_props_(phys_, &dev_props);
            phys_vendor_id_ = dev_props.vendorID;
            std::snprintf(gpu_name_, sizeof(gpu_name_), "%s", dev_props.deviceName);

            VkPhysicalDeviceIDProperties id_props{};
            id_props.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES;
            VkPhysicalDeviceProperties2 props2{};
            props2.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2;
            props2.pNext = &id_props;
            pfn_get_phys_props2_(phys_, &props2);
            std::memcpy(vk_uuid_, id_props.deviceUUID, 16);
            has_uuid_ = true;
            if (id_props.deviceLUIDValid) {
                std::memcpy(&adapter_luid_, id_props.deviceLUID, sizeof(adapter_luid_));
                has_luid_ = true;
            } else {
                // Linux fallback: SteamVR's convention is the low 8 bytes of deviceUUID.
                std::memcpy(&adapter_luid_, id_props.deviceUUID, sizeof(adapter_luid_));
                has_luid_ = true;
            }
        }

        pfn_get_mem_props_(phys_, &mem_props_);

        uint32_t qf_count = 0;
        pfn_get_qf_props_(phys_, &qf_count, nullptr);
        std::vector<VkQueueFamilyProperties> qfs(qf_count);
        pfn_get_qf_props_(phys_, &qf_count, qfs.data());
        queue_family_ = 0;
        has_graphics_queue_ = false;
        has_compute_queue_ = false;
        for (uint32_t i = 0; i < qf_count; ++i) {
            if (qfs[i].queueFlags & VK_QUEUE_GRAPHICS_BIT) {
                queue_family_ = i;
                has_graphics_queue_ = true;
                has_compute_queue_ = (qfs[i].queueFlags & VK_QUEUE_COMPUTE_BIT) != 0;
                break;
            }
        }
        if (!has_graphics_queue_) {
            for (uint32_t i = 0; i < qf_count; ++i) {
                if (qfs[i].queueFlags & VK_QUEUE_TRANSFER_BIT) {
                    queue_family_ = i;
                    break;
                }
            }
        }

        timestamp_bits_=qfs.empty()?0:qfs[queue_family_].timestampValidBits;
        VkPhysicalDeviceProperties timing_props{};
        pfn_get_phys_props_(phys_,&timing_props);
        timestamp_period_ns_=timing_props.limits.timestampPeriod;
        perf_device_props_=timing_props;
        float prio = 1.0f;
        VkDeviceQueueCreateInfo qci{};
        qci.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO;
        qci.queueFamilyIndex = queue_family_;
        qci.queueCount = 1;
        qci.pQueuePriorities = &prio;

        std::vector<const char*> dev_exts = {
            VK_KHR_EXTERNAL_MEMORY_EXTENSION_NAME,
            VK_KHR_EXTERNAL_MEMORY_FD_EXTENSION_NAME,
        };
        bool has_ext_sem = false;
        bool has_ext_sem_fd = false;
        bool has_qf_foreign = false;
        if (auto pfn_enum_dev_ext = reinterpret_cast<PFN_vkEnumerateDeviceExtensionProperties>(
                pfn_get_inst_(instance_, "vkEnumerateDeviceExtensionProperties"))) {
            uint32_t cnt = 0;
            if (pfn_enum_dev_ext(phys_, nullptr, &cnt, nullptr) == VK_SUCCESS && cnt > 0) {
                std::vector<VkExtensionProperties> props(cnt);
                pfn_enum_dev_ext(phys_, nullptr, &cnt, props.data());
                auto has_ext = [&](const char* name) {
                    for (const auto& p : props) {
                        if (std::strcmp(p.extensionName, name) == 0) return true;
                    }
                    return false;
                };
                bool has_swapchain = false;
                if (has_ext(VK_KHR_SWAPCHAIN_EXTENSION_NAME)) {
                    dev_exts.push_back(VK_KHR_SWAPCHAIN_EXTENSION_NAME);
                    has_swapchain = true;
                }
                if (has_swapchain && has_disp_surf_counter &&
                    has_ext(VK_EXT_DISPLAY_CONTROL_EXTENSION_NAME)) {
                    dev_exts.push_back(VK_EXT_DISPLAY_CONTROL_EXTENSION_NAME);
                }
                // DP-VR KMS scanout: render into dma-buf images with a DRM format modifier.
                if (has_ext(VK_EXT_EXTERNAL_MEMORY_DMA_BUF_EXTENSION_NAME) &&
                    has_ext(VK_EXT_IMAGE_DRM_FORMAT_MODIFIER_EXTENSION_NAME)) {
                    dev_exts.push_back(VK_EXT_EXTERNAL_MEMORY_DMA_BUF_EXTENSION_NAME);
                    dev_exts.push_back(VK_EXT_IMAGE_DRM_FORMAT_MODIFIER_EXTENSION_NAME);
                    has_dmabuf_ext_ = true;
                    if (has_ext(VK_KHR_IMAGE_FORMAT_LIST_EXTENSION_NAME)) {
                        dev_exts.push_back(VK_KHR_IMAGE_FORMAT_LIST_EXTENSION_NAME);
                    }
                    if (has_ext(VK_EXT_QUEUE_FAMILY_FOREIGN_EXTENSION_NAME)) {
                        dev_exts.push_back(VK_EXT_QUEUE_FAMILY_FOREIGN_EXTENSION_NAME);
                        has_qf_foreign = true;
                    }
                }
                if (has_ext(VK_KHR_EXTERNAL_SEMAPHORE_EXTENSION_NAME) &&
                    has_ext(VK_KHR_EXTERNAL_SEMAPHORE_FD_EXTENSION_NAME)) {
                    dev_exts.push_back(VK_KHR_EXTERNAL_SEMAPHORE_EXTENSION_NAME);
                    dev_exts.push_back(VK_KHR_EXTERNAL_SEMAPHORE_FD_EXTENSION_NAME);
                    has_ext_sem = true;
                    has_ext_sem_fd = true;
                }
            }
        }

        // Enable Vulkan 1.2 timeline semaphores so we can wait directly on SteamVR's
        // per-texture OPAQUE_FD timeline semaphores (exact GPU sync on NVIDIA Linux!).
        bool want_timeline = false;
        VkPhysicalDeviceTimelineSemaphoreFeatures tl_feat{};
        tl_feat.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_TIMELINE_SEMAPHORE_FEATURES;
        if (vk12_inst && has_ext_sem && has_ext_sem_fd) {
            VkPhysicalDeviceProperties dev_props{};
            pfn_get_phys_props_(phys_, &dev_props);
            if (dev_props.apiVersion >= VK_API_VERSION_1_2) {
                if (pfn_get_phys_feats2_) {
                    VkPhysicalDeviceFeatures2 feats2{};
                    feats2.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2;
                    feats2.pNext = &tl_feat;
                    pfn_get_phys_feats2_(phys_, &feats2);
                    want_timeline = (tl_feat.timelineSemaphore == VK_TRUE);
                } else {
                    tl_feat.timelineSemaphore = VK_TRUE;
                    want_timeline = true;
                }
            }
        }

        VkPhysicalDeviceShaderFloat16Int8Features half_feat{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SHADER_FLOAT16_INT8_FEATURES};
        bool want_half=false;
        if(vk12_inst && timing_props.apiVersion>=VK_API_VERSION_1_2 && pfn_get_phys_feats2_ &&
           perf_options_.half) {
            VkPhysicalDeviceFeatures2 f{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2};
            f.pNext=&half_feat;pfn_get_phys_feats2_(phys_,&f);
            want_half=half_feat.shaderFloat16;
            half_feat.shaderInt8=VK_FALSE;
        }
        autotune_variants_=perf_options_.joint;
        fused_warp_requested_=perf_options_.warp;
        fused_warp_supported_=false;
        if(vk12_inst && timing_props.apiVersion>=VK_API_VERSION_1_1 && pfn_get_phys_props2_ &&
           (fused_warp_requested_ || autotune_variants_)) {
            VkPhysicalDeviceSubgroupProperties sub{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SUBGROUP_PROPERTIES};
            VkPhysicalDeviceProperties2 p{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2};
            p.pNext=&sub;pfn_get_phys_props2_(phys_,&p);
            fused_warp_supported_=sub.subgroupSize==32 &&
                (sub.supportedStages&VK_SHADER_STAGE_COMPUTE_BIT) &&
                (sub.supportedOperations&VK_SUBGROUP_FEATURE_SHUFFLE_BIT) &&
                (sub.supportedOperations&VK_SUBGROUP_FEATURE_BASIC_BIT);
        }
        half_feat.pNext=want_timeline?&tl_feat:nullptr;
        VkDeviceCreateInfo dci{};
        dci.sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO;
        dci.pNext = want_half?static_cast<const void*>(&half_feat):
                    want_timeline?static_cast<const void*>(&tl_feat):nullptr;
        dci.queueCreateInfoCount = 1;
        dci.pQueueCreateInfos = &qci;
        dci.enabledExtensionCount = static_cast<uint32_t>(dev_exts.size());
        dci.ppEnabledExtensionNames = dev_exts.data();

        VkResult device_result=pfn_create_device_(phys_,&dci,nullptr,&device_);
        if(device_result!=VK_SUCCESS && want_half) {
            want_half=false;dci.pNext=want_timeline?&tl_feat:nullptr;
            device_result=pfn_create_device_(phys_,&dci,nullptr,&device_);
        }
        if(device_result!=VK_SUCCESS && want_timeline) {
            want_timeline=false;dci.pNext=nullptr;
            device_result=pfn_create_device_(phys_,&dci,nullptr,&device_);
        }
        if(device_result!=VK_SUCCESS)return false;
        fused_half_supported_=want_half;

        LoadDeviceProcs();
        has_timeline_sem_ =
            want_timeline && pfn_create_sem_ && pfn_destroy_sem_ && pfn_wait_sems_ && pfn_import_sem_fd_;
        if (!pfn_create_image_ || !pfn_alloc_mem_ || !pfn_bind_img_mem_ || !pfn_queue_submit_) {
            return false;
        }

        pfn_get_dev_queue_(device_, queue_family_, 0, &queue_);

        VkCommandPoolCreateInfo cpci{};
        cpci.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO;
        cpci.flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT;
        cpci.queueFamilyIndex = queue_family_;
        if (pfn_create_cmd_pool_(device_, &cpci, nullptr, &cmd_pool_) != VK_SUCCESS) {
            return false;
        }

        VkCommandBufferAllocateInfo cbai{};
        cbai.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO;
        cbai.commandPool = cmd_pool_;
        cbai.level = VK_COMMAND_BUFFER_LEVEL_PRIMARY;
        cbai.commandBufferCount = 1;
        if (pfn_alloc_cmd_buf_(device_, &cbai, &cmd_buf_) != VK_SUCCESS) {
            return false;
        }

        VkFenceCreateInfo fci{};
        fci.sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO;
        if (pfn_create_fence_(device_, &fci, nullptr, &fence_) != VK_SUCCESS) {
            return false;
        }

        // Optional profiling, no extra GPU submission or query WAIT flag.
        adaptive_sampling_=perf_options_.adaptive;
        strict_read_hold_=perf_options_.strict;
        nonblocking_encode_=perf_options_.nonblocking;
        early_timeline_dispatch_=perf_options_.early;
        deferred_capture_=perf_options_.deferred;
        autotune_tiles_=perf_options_.tune;
        perf_cache_enabled_=perf_options_.pipeline_cache;
        if((perf_options_.timing||adaptive_sampling_||autotune_tiles_) && timestamp_bits_ &&
           pfn_create_query_pool_ && pfn_destroy_query_pool_ && pfn_reset_query_pool_cmd_ &&
           pfn_write_timestamp_ && pfn_get_query_results_) {
            VkQueryPoolCreateInfo qi{VK_STRUCTURE_TYPE_QUERY_POOL_CREATE_INFO};
            qi.queryType=VK_QUERY_TYPE_TIMESTAMP;qi.queryCount=4;
            if(pfn_create_query_pool_(device_,&qi,nullptr,&timestamp_pool_)!=VK_SUCCESS)
                timestamp_pool_=VK_NULL_HANDLE;
        }
        dp_out_.SetForeignQueueSupported(has_qf_foreign);
        dp_out_.BindVulkan(instance_, phys_, device_, queue_, queue_family_, mem_props_,
                           pfn_get_inst_, pfn_get_dev_proc_);
        ready_ = true;
        return true;
    }

    void ShutdownLocked() {
        // No worker may retain a VkFence/device after destruction.
        if(deferred_profile_pending_)RetireCaptureFenceLocked(UINT64_MAX);
        if (device_ && pfn_dev_wait_idle_) {
            pfn_dev_wait_idle_(device_);
        }
        fence_in_flight_ = false;
        capture_fence_frame_=0;
        deferred_retire_outstanding_=deferred_profile_pending_=false;
        capture_device_lost_=false;
        {std::lock_guard<std::mutex> lock(read_mu_);read_tracker_.Clear();}
        read_cv_.notify_all();
        dp_out_.Shutdown();
        DestroyNvencExportLocked();
        async_nvenc_worker_.Stop();
        CloseEncodedSockLocked();
        DestroyAllTimelineSemsLocked();
        DestroyAllTexturesLocked();
        DestroyResolveImageLocked();
        DestroyFusedNv12Locked();
        DestroyStreamAadtLocked();
        DestroyStagingLocked();
        DestroyDmabufExportLocked();
        CloseDmabufSocketLocked();
        if (device_) {
            tile_cache_.Save();
            SavePipelineCacheLocked();
            if(timestamp_pool_ && pfn_destroy_query_pool_)pfn_destroy_query_pool_(device_,timestamp_pool_,nullptr);
            timestamp_pool_=VK_NULL_HANDLE;
            if (fence_ && pfn_destroy_fence_) pfn_destroy_fence_(device_, fence_, nullptr);
            if (cmd_pool_ && pfn_destroy_cmd_pool_) pfn_destroy_cmd_pool_(device_, cmd_pool_, nullptr);
            if (pfn_destroy_device_) pfn_destroy_device_(device_, nullptr);
            device_ = VK_NULL_HANDLE;
            fence_ = VK_NULL_HANDLE;
            cmd_pool_ = VK_NULL_HANDLE;
            cmd_buf_ = VK_NULL_HANDLE;
        }
        if (instance_ && pfn_destroy_instance_) {
            pfn_destroy_instance_(instance_, nullptr);
            instance_ = VK_NULL_HANDLE;
        }
        if (shm_ptr_) {
            ::munmap(shm_ptr_, kShmTotalSize);
            shm_ptr_ = nullptr;
        }
        if (shm_fd_ >= 0) {
            ::close(shm_fd_);
            shm_fd_ = -1;
        }
        if (vk_lib_) {
            ::dlclose(vk_lib_);
            vk_lib_ = nullptr;
        }
        ready_ = false;
    }

    void OpenShm() {
        std::string path = GetShmFramePath();
        shm_fd_ = ::open(path.c_str(), O_RDWR | O_CREAT, 0666);
        if (shm_fd_ < 0) return;
        if (::ftruncate(shm_fd_, static_cast<off_t>(kShmTotalSize)) != 0) {
            ::close(shm_fd_);
            shm_fd_ = -1;
            return;
        }
        void* p = ::mmap(nullptr, kShmTotalSize, PROT_READ | PROT_WRITE, MAP_SHARED, shm_fd_, 0);
        if (p == MAP_FAILED) {
            ::close(shm_fd_);
            shm_fd_ = -1;
            return;
        }
        shm_ptr_ = static_cast<uint8_t*>(p);
    }

    uint32_t FindMemoryType(uint32_t type_bits, VkMemoryPropertyFlags flags) const {
        for (uint32_t i = 0; i < mem_props_.memoryTypeCount; ++i) {
            if ((type_bits & (1u << i)) &&
                (mem_props_.memoryTypes[i].propertyFlags & flags) == flags) {
                return i;
            }
        }
        return UINT32_MAX;
    }

    bool ImportOpaqueFdImageLocked(vr::SharedTextureHandle_t handle, int& fd, uint32_t w, uint32_t h,
                                   VkFormat fmt, uint32_t pid, ImportedTex* out) {
        VkExternalMemoryImageCreateInfo ext_info{};
        ext_info.sType = VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO;
        ext_info.handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT;

        VkImageCreateInfo ici{};
        ici.sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO;
        ici.pNext = &ext_info;
        ici.imageType = VK_IMAGE_TYPE_2D;
        ici.format = fmt;
        ici.extent = {w, h, 1};
        ici.mipLevels = 1;
        ici.arrayLayers = 1;
        ici.samples = VK_SAMPLE_COUNT_1_BIT;
        ici.tiling = VK_IMAGE_TILING_OPTIMAL;
        ici.usage = VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_SAMPLED_BIT |
                    VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT;
        ici.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
        ici.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;

        VkImage img = VK_NULL_HANDLE;
        if (pfn_create_image_(device_, &ici, nullptr, &img) != VK_SUCCESS) {
            return false;
        }

        VkMemoryRequirements req{};
        pfn_get_img_mem_reqs_(device_, img, &req);
        uint32_t mem_type = FindMemoryType(req.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
        if (mem_type == UINT32_MAX) {
            mem_type = FindMemoryType(req.memoryTypeBits, 0);
        }
        if (mem_type == UINT32_MAX) {
            pfn_destroy_image_(device_, img, nullptr);
            return false;
        }

        // Dedicated allocation is critical on NVIDIA proprietary drivers for OPAQUE_FD images!
        VkMemoryDedicatedAllocateInfo ded_info{};
        ded_info.sType = VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO;
        ded_info.image = img;

        VkImportMemoryFdInfoKHR imp_info{};
        imp_info.sType = VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR;
        imp_info.pNext = &ded_info;
        imp_info.handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT;
        imp_info.fd = fd;

        VkMemoryAllocateInfo mai{};
        mai.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
        mai.pNext = &imp_info;
        mai.allocationSize = req.size;
        mai.memoryTypeIndex = mem_type;

        VkDeviceMemory mem = VK_NULL_HANDLE;
        if (pfn_alloc_mem_(device_, &mai, nullptr, &mem) != VK_SUCCESS) {
            pfn_destroy_image_(device_, img, nullptr);
            return false;
        }
        // Vulkan now owns `fd` — clear caller's handle so it can never be double-closed!
        fd = -1;

        if (pfn_bind_img_mem_(device_, img, mem, 0) != VK_SUCCESS) {
            pfn_free_mem_(device_, mem, nullptr);
            pfn_destroy_image_(device_, img, nullptr);
            return false;
        }

        out->handle = handle;
        out->image = img;
        out->memory = mem;
        out->width = w;
        out->height = h;
        out->format = fmt;
        out->pid = pid;
        return true;
    }

    void DestroySingleTextureLocked(vr::SharedTextureHandle_t h) {
        if (h == 0) return;
        uint64_t sem_h = steamvr_sync_.ForgetTexture(h);
        if (sem_h != 0) {
            DestroyTimelineSemLocked(sem_h);
        }
        auto it = textures_.find(h);
        if (it != textures_.end()) {
            dp_out_.NotifyImportedImageDestroyed(it->second.image);
            DestroyStreamEyeViewLocked(it->second.image);
            if (it->second.sync_fd >= 0) {
                ::close(it->second.sync_fd);
                it->second.sync_fd = -1;
            }
            if (device_) {
                if (it->second.image && pfn_destroy_image_)
                    pfn_destroy_image_(device_, it->second.image, nullptr);
                if (it->second.memory && pfn_free_mem_)
                    pfn_free_mem_(device_, it->second.memory, nullptr);
            }
            textures_.erase(it);
        }
        if (auto* ipc = vr::VRIPCResourceManager()) {
            ipc->UnrefResource(h);
        }
    }

    void DestroyAllTexturesLocked() {
        auto* ipc = vr::VRIPCResourceManager();
        for (auto& [h, tex] : textures_) {
            dp_out_.NotifyImportedImageDestroyed(tex.image);
            DestroyStreamEyeViewLocked(tex.image);
            if (tex.sync_fd >= 0) {
                ::close(tex.sync_fd);
                tex.sync_fd = -1;
            }
            if (device_) {
                if (tex.image && pfn_destroy_image_) pfn_destroy_image_(device_, tex.image, nullptr);
                if (tex.memory && pfn_free_mem_) pfn_free_mem_(device_, tex.memory, nullptr);
            }
            if (ipc && h != 0) {
                ipc->UnrefResource(h);
            }
        }
        textures_.clear();
        swap_sets_.clear();
    }

    void InvalidateFusedDescriptorsLocked() {
        for(auto& slot:fused_desc_cache_)for(auto& entry:slot)entry={};
    }

    void EnsurePipelineCacheLocked() {
        if(!perf_cache_enabled_ || perf_pipeline_cache_ || !pfn_create_pipeline_cache_ ||
            !pfn_get_pipeline_cache_ || !pfn_destroy_pipeline_cache_)return;
        // Vulkan's version-one cache header identifies compatible driver data.
        const auto& p=perf_device_props_;
        char name[96];
        std::snprintf(name,sizeof(name),"/vr-pipeline-%08x-%08x-%08x.bin",p.vendorID,p.deviceID,p.driverVersion);
        pipeline_cache_path_=GetDataDir()+name;
        auto bytes=pico_nv12::ReadCache(pipeline_cache_path_,16u*1024u*1024u);
        if(bytes.size()>=32) {
            uint32_t v[4]{};std::memcpy(v,bytes.data(),sizeof(v));
            if(v[0]<32||v[0]>bytes.size()||v[1]!=VK_PIPELINE_CACHE_HEADER_VERSION_ONE||
               v[2]!=p.vendorID||v[3]!=p.deviceID||
               std::memcmp(bytes.data()+16,p.pipelineCacheUUID,VK_UUID_SIZE)!=0)bytes.clear();
        } else bytes.clear();
        VkPipelineCacheCreateInfo ci{VK_STRUCTURE_TYPE_PIPELINE_CACHE_CREATE_INFO};
        ci.initialDataSize=bytes.size();ci.pInitialData=bytes.empty()?nullptr:bytes.data();
        if(pfn_create_pipeline_cache_(device_,&ci,nullptr,&perf_pipeline_cache_)!=VK_SUCCESS) {
            perf_pipeline_cache_=VK_NULL_HANDLE;ci.initialDataSize=0;ci.pInitialData=nullptr;
            if(pfn_create_pipeline_cache_(device_,&ci,nullptr,&perf_pipeline_cache_)!=VK_SUCCESS)
                perf_pipeline_cache_=VK_NULL_HANDLE;
        }
    }

    void SavePipelineCacheLocked() {
        if(!perf_pipeline_cache_)return;
        size_t bytes=0;
        if(pfn_get_pipeline_cache_(device_,perf_pipeline_cache_,&bytes,nullptr)==VK_SUCCESS &&
           bytes>0 && bytes<=16u*1024u*1024u) {
            std::vector<uint8_t> blob(bytes);
            if(pfn_get_pipeline_cache_(device_,perf_pipeline_cache_,&bytes,blob.data())==VK_SUCCESS)
                pico_nv12::WriteCache(pipeline_cache_path_,blob.data(),bytes);
        }
        pfn_destroy_pipeline_cache_(device_,perf_pipeline_cache_,nullptr);
        perf_pipeline_cache_=VK_NULL_HANDLE;
    }

    void LoadTileCacheLocked() {
        if(!autotune_tiles_)return;
        const auto& p=perf_device_props_;
        uint64_t fingerprint=pico_nv12::CacheHash(p.pipelineCacheUUID,VK_UUID_SIZE);
        if(has_uuid_)fingerprint=pico_nv12::CacheHash(vk_uuid_,16,fingerprint);
        const uint32_t flags[]{p.vendorID,p.deviceID,p.driverVersion,
            uint32_t(fused_primary_wide_),uint32_t(fused_half_active_),uint32_t(fused_warp_active_),
            uint32_t(fused_merge_taps_),uint32_t(fused_anisotropic_),uint32_t(fused_lut_pipe_!=VK_NULL_HANDLE)};
        fingerprint=pico_nv12::CacheHash(flags,sizeof(flags),fingerprint);
        // Binary content invalidates prior measurements after shader changes.
        const auto hash=[&](const void* ptr,size_t bytes){fingerprint=pico_nv12::CacheHash(ptr,bytes,fingerprint);};
        hash(kStreamAadtNv12Spv,kStreamAadtNv12SpvSize);
        hash(kStreamAadtNv12WideSpv,kStreamAadtNv12WideSpvSize);
        hash(kStreamAadtNv12LutSpv,kStreamAadtNv12LutSpvSize);
        hash(kStreamAadtNv12HalfSpv,kStreamAadtNv12HalfSpvSize);
        hash(kStreamAadtNv12HalfWideSpv,kStreamAadtNv12HalfWideSpvSize);
        hash(kStreamAadtNv12WarpSpv,kStreamAadtNv12WarpSpvSize);
        hash(kStreamAadtNv12WarpWideSpv,kStreamAadtNv12WarpWideSpvSize);
        hash(kStreamAadtNv12HalfWarpSpv,kStreamAadtNv12HalfWarpSpvSize);
        hash(kStreamAadtNv12HalfWarpWideSpv,kStreamAadtNv12HalfWarpWideSpvSize);
        if(!perf_options_.tune_cache){tile_cache_.Load("",fingerprint);return;}
        char name[64];std::snprintf(name,sizeof(name),"/vr-tune-%016llx.bin",static_cast<unsigned long long>(fingerprint));
        tile_cache_.Load(GetDataDir()+name,fingerprint);
    }

    VkPipeline SelectFusedPipelineLocked(uint32_t layers,uint32_t mode) const {
        if(layers==1 && mode<3 && fused_mode_pipes_[mode])return fused_mode_pipes_[mode];
        return layers==1 && fused_single_pipe_?fused_single_pipe_:fused_pipe_;
    }

    VkPipeline SelectFusedVariantLocked(uint32_t mode,unsigned variant) const {
        if(mode>=3 || variant<1 || variant>3)return VK_NULL_HANDLE;
        // Require the same specialization for every candidate.
        return fused_mode_pipes_[mode]?fused_alt_mode_pipes_[variant-1][mode]:
            fused_single_pipe_?fused_alt_single_pipe_[variant-1]:VK_NULL_HANDLE;
    }

    unsigned FusedVariantMaskLocked(uint32_t mode) const {
        unsigned mask=1;
        for(unsigned i=1;i<4;++i)if(SelectFusedVariantLocked(mode,i))mask|=1u<<i;
        return mask;
    }

    void DestroyFusedNv12Locked() {
        for(auto& row:fused_alt_mode_pipes_)for(auto& p:row) {if(p)pfn_destroy_pipe_(device_,p,nullptr);p=VK_NULL_HANDLE;}
        for(auto& p:fused_alt_single_pipe_) {if(p)pfn_destroy_pipe_(device_,p,nullptr);p=VK_NULL_HANDLE;}
        tile_cache_.Save();
        tile_tuner_.Reset();tile_tune_key_={};
        for(auto& p:fused_mode_pipes_) {if(p)pfn_destroy_pipe_(device_,p,nullptr);p=VK_NULL_HANDLE;}
        if(fused_lut_pipe_)pfn_destroy_pipe_(device_,fused_lut_pipe_,nullptr);
        fused_lut_pipe_=VK_NULL_HANDLE;
        if (fused_single_pipe_) pfn_destroy_pipe_(device_, fused_single_pipe_, nullptr);
        if (fused_pipe_) pfn_destroy_pipe_(device_, fused_pipe_, nullptr);
        if (fused_layout_) pfn_destroy_pipe_layout_(device_, fused_layout_, nullptr);
        if (fused_pool_) pfn_destroy_desc_pool_(device_, fused_pool_, nullptr);
        if (fused_dsl_) pfn_destroy_dsl_(device_, fused_dsl_, nullptr);
        fused_single_pipe_ = VK_NULL_HANDLE;
        fused_pipe_ = VK_NULL_HANDLE; fused_layout_ = VK_NULL_HANDLE;
        fused_pool_ = VK_NULL_HANDLE; fused_dsl_ = VK_NULL_HANDLE;
        for(auto& slot:fused_sets_) for(auto& set:slot) set=VK_NULL_HANDLE;
        InvalidateFusedDescriptorsLocked();
        if(fused_axis_buf_)pfn_destroy_buf_(device_,fused_axis_buf_,nullptr);
        if(fused_axis_mem_)pfn_free_mem_(device_,fused_axis_mem_,nullptr);
        fused_axis_buf_=VK_NULL_HANDLE;fused_axis_mem_=VK_NULL_HANDLE;
        fused_axis_keys_[0]=fused_axis_keys_[1]={};
    }

    bool EnsureFusedNv12PipelineLocked() {
        if (fused_pipe_) return true;
        if (fused_failed_ || !has_compute_queue_ || !pfn_create_compute_pipes_ || !pfn_cmd_dispatch_)
            return false;
        auto fail = [&] { DestroyFusedNv12Locked(); fused_failed_ = true; return false; };
        EnsurePipelineCacheLocked();
        // Tiny GPU-local axis table, one fixed aligned region per eye.
        VkBufferCreateInfo axis_buf{VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO};
        axis_buf.size=2u*pico_nv12::kAxisBytes;axis_buf.usage=VK_BUFFER_USAGE_STORAGE_BUFFER_BIT;
        axis_buf.sharingMode=VK_SHARING_MODE_EXCLUSIVE;
        if(pfn_create_buf_(device_,&axis_buf,nullptr,&fused_axis_buf_)!=VK_SUCCESS)return fail();
        VkMemoryRequirements axis_req{};
        pfn_get_buf_mem_reqs_(device_,fused_axis_buf_,&axis_req);
        uint32_t axis_type=FindMemoryType(axis_req.memoryTypeBits,VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
        if(axis_type==UINT32_MAX)return fail();
        VkMemoryAllocateInfo axis_mem{VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO};
        axis_mem.allocationSize=axis_req.size;axis_mem.memoryTypeIndex=axis_type;
        if(pfn_alloc_mem_(device_,&axis_mem,nullptr,&fused_axis_mem_)!=VK_SUCCESS ||
           pfn_bind_buf_mem_(device_,fused_axis_buf_,fused_axis_mem_,0)!=VK_SUCCESS)return fail();
        fused_anisotropic_=perf_options_.axis;
        VkDescriptorSetLayoutBinding bindings[3]{};
        bindings[0] = {0, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, kFusedNv12Layers, VK_SHADER_STAGE_COMPUTE_BIT, nullptr};
        bindings[1] = {1, VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, 1, VK_SHADER_STAGE_COMPUTE_BIT, nullptr};
        VkDescriptorSetLayoutCreateInfo dsl{VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO};
        bindings[2]={2,VK_DESCRIPTOR_TYPE_STORAGE_BUFFER,1,VK_SHADER_STAGE_COMPUTE_BIT,nullptr};
        dsl.bindingCount = 3; dsl.pBindings = bindings;
        if (pfn_create_dsl_(device_, &dsl, nullptr, &fused_dsl_) != VK_SUCCESS) return fail();
        VkDescriptorPoolSize sizes[2]{{VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,4*kFusedNv12Layers},{VK_DESCRIPTOR_TYPE_STORAGE_BUFFER,8}};
        VkDescriptorPoolCreateInfo pool{VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO};
        pool.maxSets=4; pool.poolSizeCount=2; pool.pPoolSizes=sizes;
        if (pfn_create_desc_pool_(device_, &pool, nullptr, &fused_pool_) != VK_SUCCESS) return fail();
        VkDescriptorSetLayout layouts[4]{fused_dsl_,fused_dsl_,fused_dsl_,fused_dsl_};
        VkDescriptorSetAllocateInfo alloc{VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO};
        alloc.descriptorPool=fused_pool_; alloc.descriptorSetCount=4; alloc.pSetLayouts=layouts;
        VkDescriptorSet sets[4]{};
        if (pfn_alloc_desc_(device_, &alloc, sets) != VK_SUCCESS) return fail();
        for(unsigned slot=0;slot<2;++slot)for(unsigned eye=0;eye<2;++eye)fused_sets_[slot][eye]=sets[slot*2+eye];
        VkPushConstantRange range{VK_SHADER_STAGE_COMPUTE_BIT,0,sizeof(StreamNv12Push)};
        VkPipelineLayoutCreateInfo layout{VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO};
        layout.setLayoutCount=1; layout.pSetLayouts=&fused_dsl_;
        layout.pushConstantRangeCount=1; layout.pPushConstantRanges=&range;
        if (pfn_create_pipe_layout_(device_, &layout, nullptr, &fused_layout_) != VK_SUCCESS) return fail();
        VkShaderModuleCreateInfo sm{VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO};
        const bool use_wide=perf_options_.wide;
        fused_primary_wide_=use_wide;
        fused_tile_w_=use_wide?64u:32u;fused_tile_h_=use_wide?8u:16u;
        sm.codeSize=use_wide?kStreamAadtNv12WideSpvSize:kStreamAadtNv12SpvSize;
        sm.pCode=use_wide?kStreamAadtNv12WideSpv:kStreamAadtNv12Spv;
        const auto base_code=sm.pCode;const auto base_size=sm.codeSize;
        fused_half_active_=fused_half_supported_;
        fused_warp_active_=fused_warp_supported_ && fused_warp_requested_;
        if(fused_half_active_ && fused_warp_active_) {
            sm.pCode=use_wide?kStreamAadtNv12HalfWarpWideSpv:kStreamAadtNv12HalfWarpSpv;
            sm.codeSize=use_wide?kStreamAadtNv12HalfWarpWideSpvSize:kStreamAadtNv12HalfWarpSpvSize;
        } else if(fused_half_active_) {
            sm.pCode=use_wide?kStreamAadtNv12HalfWideSpv:kStreamAadtNv12HalfSpv;
            sm.codeSize=use_wide?kStreamAadtNv12HalfWideSpvSize:kStreamAadtNv12HalfSpvSize;
        } else if(fused_warp_active_) {
            sm.pCode=use_wide?kStreamAadtNv12WarpWideSpv:kStreamAadtNv12WarpSpv;
            sm.codeSize=use_wide?kStreamAadtNv12WarpWideSpvSize:kStreamAadtNv12WarpSpvSize;
        }
        VkShaderModule shader=VK_NULL_HANDLE;
        if(pfn_create_shader_(device_,&sm,nullptr,&shader)!=VK_SUCCESS) {
            fused_half_active_=fused_warp_active_=false;
            sm.pCode=base_code;sm.codeSize=base_size;
            if(pfn_create_shader_(device_,&sm,nullptr,&shader)!=VK_SUCCESS)return fail();
        }
        VkComputePipelineCreateInfo pipe{VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO};
        pipe.stage.sType=VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO;
        pipe.stage.stage=VK_SHADER_STAGE_COMPUTE_BIT; pipe.stage.module=shader; pipe.stage.pName="main";
        pipe.layout=fused_layout_;
        fused_merge_taps_=perf_options_.merge;
        const bool specialize_modes=perf_options_.specialize;
        struct Spec {uint32_t layers;int32_t mode;uint32_t merge;};
        const VkSpecializationMapEntry entries[3]{{0,offsetof(Spec,layers),4},{1,offsetof(Spec,mode),4},{2,offsetof(Spec,merge),4}};
        const auto make=[&](uint32_t layers,int32_t mode,VkPipeline* target) {
            const Spec data{layers,mode,fused_merge_taps_?1u:0u};
            const VkSpecializationInfo spec{3,entries,sizeof(data),&data};
            pipe.stage.pSpecializationInfo=&spec;
            const VkResult rc=pfn_create_compute_pipes_(device_,perf_pipeline_cache_,1,&pipe,nullptr,target);
            if(rc!=VK_SUCCESS && *target){pfn_destroy_pipe_(device_,*target,nullptr);*target=VK_NULL_HANDLE;}
            return rc;
        };
        VkResult result=make(4,-1,&fused_pipe_);
        if(result!=VK_SUCCESS && (fused_half_active_||fused_warp_active_)) {
            pfn_destroy_shader_(device_,shader,nullptr);shader=VK_NULL_HANDLE;
            fused_half_active_=fused_warp_active_=false;
            sm.pCode=base_code;sm.codeSize=base_size;
            if(pfn_create_shader_(device_,&sm,nullptr,&shader)!=VK_SUCCESS)return fail();
            pipe.stage.module=shader;
            result=make(4,-1,&fused_pipe_);
        }
        if(result==VK_SUCCESS) {
            make(1,-1,&fused_single_pipe_);
            if(specialize_modes)for(int32_t mode=0;mode<3;++mode)make(1,mode,&fused_mode_pipes_[mode]);
        }
        pfn_destroy_shader_(device_, shader, nullptr);
        if (result != VK_SUCCESS) return fail();
        if(autotune_tiles_ && timestamp_pool_ && fused_single_pipe_) for(unsigned variant=1;variant<4;++variant) {
            if((variant&2u) && !(autotune_variants_ && fused_warp_supported_))continue;
            const bool w=use_wide!=bool(variant&1u);
            const bool shuffle=fused_warp_active_!=bool(variant&2u);
            VkShaderModuleCreateInfo alt{VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO};
            if(fused_half_active_ && shuffle) {
                alt.pCode=w?kStreamAadtNv12HalfWarpWideSpv:kStreamAadtNv12HalfWarpSpv;
                alt.codeSize=w?kStreamAadtNv12HalfWarpWideSpvSize:kStreamAadtNv12HalfWarpSpvSize;
            } else if(fused_half_active_) {
                alt.pCode=w?kStreamAadtNv12HalfWideSpv:kStreamAadtNv12HalfSpv;
                alt.codeSize=w?kStreamAadtNv12HalfWideSpvSize:kStreamAadtNv12HalfSpvSize;
            } else if(shuffle) {
                alt.pCode=w?kStreamAadtNv12WarpWideSpv:kStreamAadtNv12WarpSpv;
                alt.codeSize=w?kStreamAadtNv12WarpWideSpvSize:kStreamAadtNv12WarpSpvSize;
            } else {
                alt.pCode=w?kStreamAadtNv12WideSpv:kStreamAadtNv12Spv;
                alt.codeSize=w?kStreamAadtNv12WideSpvSize:kStreamAadtNv12SpvSize;
            }
            VkShaderModule module=VK_NULL_HANDLE;
            if(pfn_create_shader_(device_,&alt,nullptr,&module)==VK_SUCCESS) {
                pipe.stage.module=module;
                make(1,-1,&fused_alt_single_pipe_[variant-1]);
                for(int32_t mode=0;mode<3;++mode)
                    if(fused_mode_pipes_[mode])make(1,mode,&fused_alt_mode_pipes_[variant-1][mode]);
                pfn_destroy_shader_(device_,module,nullptr);
            }
        }
        if(perf_options_.lut) {
            VkShaderModuleCreateInfo lm{VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO};
            lm.codeSize=kStreamAadtNv12LutSpvSize;lm.pCode=kStreamAadtNv12LutSpv;
            VkShaderModule ls=VK_NULL_HANDLE;
            if(pfn_create_shader_(device_,&lm,nullptr,&ls)==VK_SUCCESS) {
                pipe.stage.module=ls;pipe.stage.pSpecializationInfo=nullptr;
                if(pfn_create_compute_pipes_(device_,perf_pipeline_cache_,1,&pipe,nullptr,&fused_lut_pipe_)!=VK_SUCCESS) {
                    if(fused_lut_pipe_)pfn_destroy_pipe_(device_,fused_lut_pipe_,nullptr);
                    fused_lut_pipe_=VK_NULL_HANDLE;
                }
                pfn_destroy_shader_(device_,ls,nullptr);
            }
        }
        LoadTileCacheLocked();
        return true;
    }

    bool EnsureStreamAadtPipelineLocked() {
        if (aadt_ready_) return true;
        if (aadt_failed_ || !device_ || !has_graphics_queue_) return false;
        if (!pfn_create_img_view_ || !pfn_destroy_img_view_ || !pfn_create_sampler_ ||
            !pfn_destroy_sampler_ || !pfn_create_shader_ || !pfn_destroy_shader_ ||
            !pfn_create_rp_ || !pfn_destroy_rp_ || !pfn_create_fb_ || !pfn_destroy_fb_ ||
            !pfn_create_dsl_ || !pfn_destroy_dsl_ || !pfn_create_desc_pool_ ||
            !pfn_destroy_desc_pool_ || !pfn_alloc_desc_ || !pfn_update_desc_ ||
            !pfn_create_pipe_layout_ || !pfn_destroy_pipe_layout_ || !pfn_create_gfx_pipes_ ||
            !pfn_destroy_pipe_ || !pfn_cmd_begin_rp_ || !pfn_cmd_end_rp_ ||
            !pfn_cmd_bind_pipe_ || !pfn_cmd_bind_desc_ || !pfn_cmd_push_const_ ||
            !pfn_cmd_set_vp_ || !pfn_cmd_set_sc_ || !pfn_cmd_draw_) {
            aadt_failed_ = true;
            return false;
        }

        VkSamplerCreateInfo sci{};
        sci.sType = VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO;
        sci.magFilter = VK_FILTER_LINEAR;
        sci.minFilter = VK_FILTER_LINEAR;
        sci.mipmapMode = VK_SAMPLER_MIPMAP_MODE_NEAREST;
        sci.addressModeU = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE;
        sci.addressModeV = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE;
        sci.addressModeW = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE;
        if (pfn_create_sampler_(device_, &sci, nullptr, &aadt_sampler_) != VK_SUCCESS) {
            DestroyStreamAadtLocked();
            aadt_failed_ = true;
            return false;
        }

        VkDescriptorSetLayoutBinding bnd{};
        bnd.binding = 0;
        bnd.descriptorType = VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER;
        bnd.descriptorCount = 1;
        bnd.stageFlags = VK_SHADER_STAGE_FRAGMENT_BIT;
        VkDescriptorSetLayoutCreateInfo dslci{};
        dslci.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO;
        dslci.bindingCount = 1;
        dslci.pBindings = &bnd;
        if (pfn_create_dsl_(device_, &dslci, nullptr, &aadt_dsl_) != VK_SUCCESS) {
            DestroyStreamAadtLocked();
            aadt_failed_ = true;
            return false;
        }

        constexpr uint32_t kTotalSets = kMaxStreamLayers * 2u;
        VkDescriptorPoolSize pool_sz{VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, kTotalSets};
        VkDescriptorPoolCreateInfo dpci{};
        dpci.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO;
        dpci.maxSets = kTotalSets;
        dpci.poolSizeCount = 1;
        dpci.pPoolSizes = &pool_sz;
        if (pfn_create_desc_pool_(device_, &dpci, nullptr, &aadt_desc_pool_) != VK_SUCCESS) {
            DestroyStreamAadtLocked();
            aadt_failed_ = true;
            return false;
        }

        VkDescriptorSetLayout dsls[kTotalSets]{};
        for (uint32_t i = 0; i < kTotalSets; ++i) dsls[i] = aadt_dsl_;
        VkDescriptorSetAllocateInfo dsai{};
        dsai.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO;
        dsai.descriptorPool = aadt_desc_pool_;
        dsai.descriptorSetCount = kTotalSets;
        dsai.pSetLayouts = dsls;
        if (pfn_alloc_desc_(device_, &dsai, aadt_dsets_) != VK_SUCCESS) {
            DestroyStreamAadtLocked();
            aadt_failed_ = true;
            return false;
        }

        VkAttachmentDescription att{};
        att.format = VK_FORMAT_R8G8B8A8_SRGB;
        att.samples = VK_SAMPLE_COUNT_1_BIT;
        att.loadOp = VK_ATTACHMENT_LOAD_OP_DONT_CARE;
        att.storeOp = VK_ATTACHMENT_STORE_OP_STORE;
        att.stencilLoadOp = VK_ATTACHMENT_LOAD_OP_DONT_CARE;
        att.stencilStoreOp = VK_ATTACHMENT_STORE_OP_DONT_CARE;
        att.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;
        att.finalLayout = VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL;

        VkAttachmentReference cref{0, VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL};
        VkSubpassDescription sub{};
        sub.pipelineBindPoint = VK_PIPELINE_BIND_POINT_GRAPHICS;
        sub.colorAttachmentCount = 1;
        sub.pColorAttachments = &cref;

        VkSubpassDependency dep{};
        dep.srcSubpass = 0;
        dep.dstSubpass = VK_SUBPASS_EXTERNAL;
        dep.srcStageMask = VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT;
        dep.dstStageMask = VK_PIPELINE_STAGE_TRANSFER_BIT;
        dep.srcAccessMask = VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT;
        dep.dstAccessMask = VK_ACCESS_TRANSFER_READ_BIT;

        VkRenderPassCreateInfo rpci{};
        rpci.sType = VK_STRUCTURE_TYPE_RENDER_PASS_CREATE_INFO;
        rpci.attachmentCount = 1;
        rpci.pAttachments = &att;
        rpci.subpassCount = 1;
        rpci.pSubpasses = &sub;
        rpci.dependencyCount = 1;
        rpci.pDependencies = &dep;
        if (pfn_create_rp_(device_, &rpci, nullptr, &aadt_rp_) != VK_SUCCESS) {
            DestroyStreamAadtLocked();
            aadt_failed_ = true;
            return false;
        }

        VkPushConstantRange pcr{};
        pcr.stageFlags = VK_SHADER_STAGE_FRAGMENT_BIT;
        pcr.offset = 0;
        pcr.size = sizeof(StreamAadtPush);

        VkPipelineLayoutCreateInfo plci{};
        plci.sType = VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO;
        plci.setLayoutCount = 1;
        plci.pSetLayouts = &aadt_dsl_;
        plci.pushConstantRangeCount = 1;
        plci.pPushConstantRanges = &pcr;
        if (pfn_create_pipe_layout_(device_, &plci, nullptr, &aadt_pipe_layout_) != VK_SUCCESS) {
            DestroyStreamAadtLocked();
            aadt_failed_ = true;
            return false;
        }

        VkShaderModule vs = VK_NULL_HANDLE;
        VkShaderModule fs = VK_NULL_HANDLE;
        VkShaderModuleCreateInfo vsci{};
        vsci.sType = VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO;
        vsci.codeSize = sizeof(kDpFullscreenVertSpv);
        vsci.pCode = kDpFullscreenVertSpv;
        VkShaderModuleCreateInfo fsci{};
        fsci.sType = VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO;
        fsci.codeSize = kStreamAadtFragSpvSize;
        fsci.pCode = kStreamAadtFragSpv;
        if (pfn_create_shader_(device_, &vsci, nullptr, &vs) != VK_SUCCESS ||
            pfn_create_shader_(device_, &fsci, nullptr, &fs) != VK_SUCCESS) {
            if (vs) pfn_destroy_shader_(device_, vs, nullptr);
            if (fs) pfn_destroy_shader_(device_, fs, nullptr);
            DestroyStreamAadtLocked();
            aadt_failed_ = true;
            return false;
        }

        VkPipelineShaderStageCreateInfo stages[2]{};
        stages[0].sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO;
        stages[0].stage = VK_SHADER_STAGE_VERTEX_BIT;
        stages[0].module = vs;
        stages[0].pName = "main";
        stages[1].sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO;
        stages[1].stage = VK_SHADER_STAGE_FRAGMENT_BIT;
        stages[1].module = fs;
        stages[1].pName = "main";

        VkPipelineVertexInputStateCreateInfo vi{};
        vi.sType = VK_STRUCTURE_TYPE_PIPELINE_VERTEX_INPUT_STATE_CREATE_INFO;
        VkPipelineInputAssemblyStateCreateInfo ia{};
        ia.sType = VK_STRUCTURE_TYPE_PIPELINE_INPUT_ASSEMBLY_STATE_CREATE_INFO;
        ia.topology = VK_PRIMITIVE_TOPOLOGY_TRIANGLE_LIST;
        VkPipelineViewportStateCreateInfo vp{};
        vp.sType = VK_STRUCTURE_TYPE_PIPELINE_VIEWPORT_STATE_CREATE_INFO;
        vp.viewportCount = 1;
        vp.scissorCount = 1;
        VkPipelineRasterizationStateCreateInfo rs{};
        rs.sType = VK_STRUCTURE_TYPE_PIPELINE_RASTERIZATION_STATE_CREATE_INFO;
        rs.polygonMode = VK_POLYGON_MODE_FILL;
        rs.cullMode = VK_CULL_MODE_NONE;
        rs.frontFace = VK_FRONT_FACE_COUNTER_CLOCKWISE;
        rs.lineWidth = 1.0f;
        VkPipelineMultisampleStateCreateInfo ms{};
        ms.sType = VK_STRUCTURE_TYPE_PIPELINE_MULTISAMPLE_STATE_CREATE_INFO;
        ms.rasterizationSamples = VK_SAMPLE_COUNT_1_BIT;
        VkPipelineColorBlendAttachmentState cba{};
        cba.colorWriteMask = VK_COLOR_COMPONENT_R_BIT | VK_COLOR_COMPONENT_G_BIT |
                             VK_COLOR_COMPONENT_B_BIT | VK_COLOR_COMPONENT_A_BIT;
        VkPipelineColorBlendStateCreateInfo cb{};
        cb.sType = VK_STRUCTURE_TYPE_PIPELINE_COLOR_BLEND_STATE_CREATE_INFO;
        cb.attachmentCount = 1;
        cb.pAttachments = &cba;
        VkDynamicState dyn[2] = {VK_DYNAMIC_STATE_VIEWPORT, VK_DYNAMIC_STATE_SCISSOR};
        VkPipelineDynamicStateCreateInfo ds{};
        ds.sType = VK_STRUCTURE_TYPE_PIPELINE_DYNAMIC_STATE_CREATE_INFO;
        ds.dynamicStateCount = 2;
        ds.pDynamicStates = dyn;

        VkGraphicsPipelineCreateInfo gpci{};
        gpci.sType = VK_STRUCTURE_TYPE_GRAPHICS_PIPELINE_CREATE_INFO;
        gpci.stageCount = 2;
        gpci.pStages = stages;
        gpci.pVertexInputState = &vi;
        gpci.pInputAssemblyState = &ia;
        gpci.pViewportState = &vp;
        gpci.pRasterizationState = &rs;
        gpci.pMultisampleState = &ms;
        gpci.pColorBlendState = &cb;
        gpci.pDynamicState = &ds;
        gpci.layout = aadt_pipe_layout_;
        gpci.renderPass = aadt_rp_;
        gpci.subpass = 0;

        VkResult pr = pfn_create_gfx_pipes_(device_, VK_NULL_HANDLE, 1, &gpci, nullptr, &aadt_pipe_);
        VkResult pr_blend = VK_SUCCESS;
        if (pr == VK_SUCCESS) {
            cba.blendEnable = VK_TRUE;
            cba.srcColorBlendFactor = VK_BLEND_FACTOR_SRC_ALPHA;
            cba.dstColorBlendFactor = VK_BLEND_FACTOR_ONE_MINUS_SRC_ALPHA;
            cba.colorBlendOp = VK_BLEND_OP_ADD;
            cba.srcAlphaBlendFactor = VK_BLEND_FACTOR_ONE;
            cba.dstAlphaBlendFactor = VK_BLEND_FACTOR_ONE_MINUS_SRC_ALPHA;
            cba.alphaBlendOp = VK_BLEND_OP_ADD;
            pr_blend = pfn_create_gfx_pipes_(device_, VK_NULL_HANDLE, 1, &gpci, nullptr, &aadt_blend_pipe_);
        }
        pfn_destroy_shader_(device_, vs, nullptr);
        pfn_destroy_shader_(device_, fs, nullptr);
        if (pr != VK_SUCCESS || pr_blend != VK_SUCCESS) {
            DestroyStreamAadtLocked();
            aadt_failed_ = true;
            return false;
        }
        aadt_ready_ = true;
        return true;
    }

    VkImageView GetOrCreateStreamEyeViewLocked(VkImage img, VkFormat fmt) {
        auto it = stream_eye_views_.find(img);
        if (it != stream_eye_views_.end()) return it->second;
        if (!device_ || !pfn_create_img_view_) return VK_NULL_HANDLE;
        VkImageViewCreateInfo ivci{};
        ivci.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO;
        ivci.image = img;
        ivci.viewType = VK_IMAGE_VIEW_TYPE_2D;
        ivci.format = fmt;
        ivci.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
        VkImageView v = VK_NULL_HANDLE;
        if (pfn_create_img_view_(device_, &ivci, nullptr, &v) != VK_SUCCESS) {
            return VK_NULL_HANDLE;
        }
        stream_eye_views_[img] = v;
        return v;
    }

    void DestroyStreamEyeViewLocked(VkImage img) {
        auto it = stream_eye_views_.find(img);
        if (it != stream_eye_views_.end()) {
            // Vulkan may recycle numeric handles; never reuse stale descriptor contents.
            InvalidateFusedDescriptorsLocked();
            if (device_ && it->second && pfn_destroy_img_view_) {
                pfn_destroy_img_view_(device_, it->second, nullptr);
            }
            stream_eye_views_.erase(it);
        }
    }

    void DestroyStreamAadtLocked() {
        if (device_) {
            for (auto& [img, v] : stream_eye_views_) {
                if (v && pfn_destroy_img_view_) pfn_destroy_img_view_(device_, v, nullptr);
            }
            if (aadt_blend_pipe_ && pfn_destroy_pipe_)
                pfn_destroy_pipe_(device_, aadt_blend_pipe_, nullptr);
            if (aadt_pipe_ && pfn_destroy_pipe_) pfn_destroy_pipe_(device_, aadt_pipe_, nullptr);
            if (aadt_pipe_layout_ && pfn_destroy_pipe_layout_)
                pfn_destroy_pipe_layout_(device_, aadt_pipe_layout_, nullptr);
            if (aadt_rp_ && pfn_destroy_rp_) pfn_destroy_rp_(device_, aadt_rp_, nullptr);
            if (aadt_desc_pool_ && pfn_destroy_desc_pool_)
                pfn_destroy_desc_pool_(device_, aadt_desc_pool_, nullptr);
            if (aadt_dsl_ && pfn_destroy_dsl_) pfn_destroy_dsl_(device_, aadt_dsl_, nullptr);
            if (aadt_sampler_ && pfn_destroy_sampler_)
                pfn_destroy_sampler_(device_, aadt_sampler_, nullptr);
        }
        stream_eye_views_.clear();
        aadt_blend_pipe_ = VK_NULL_HANDLE;
        aadt_pipe_ = VK_NULL_HANDLE;
        aadt_pipe_layout_ = VK_NULL_HANDLE;
        aadt_rp_ = VK_NULL_HANDLE;
        aadt_desc_pool_ = VK_NULL_HANDLE;
        aadt_dsl_ = VK_NULL_HANDLE;
        aadt_sampler_ = VK_NULL_HANDLE;
        for (auto& ds : aadt_dsets_) ds = VK_NULL_HANDLE;
        aadt_ready_ = false;
    }

    bool EnsureResolveImageLocked(uint32_t w, uint32_t h) {
        if (resolve_img_ != VK_NULL_HANDLE && resolve_w_ == w && resolve_h_ == h) {
            return true;
        }
        DestroyResolveImageLocked();

        VkImageCreateInfo ici{};
        ici.sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO;
        ici.imageType = VK_IMAGE_TYPE_2D;
        // SteamVR swapchains are VK_FORMAT_R8G8B8A8_SRGB (43); resolving into SRGB keeps
        // gamma-correct filtering and hardware Linear->sRGB encoding in AADT render pass.
        ici.format = VK_FORMAT_R8G8B8A8_SRGB;
        ici.extent = {w, h, 1};
        ici.mipLevels = 1;
        ici.arrayLayers = 1;
        ici.samples = VK_SAMPLE_COUNT_1_BIT;
        ici.tiling = VK_IMAGE_TILING_OPTIMAL;
        ici.usage = VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT |
                    VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT;
        ici.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
        ici.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;

        if (pfn_create_image_(device_, &ici, nullptr, &resolve_img_) != VK_SUCCESS) {
            return false;
        }
        VkMemoryRequirements req{};
        pfn_get_img_mem_reqs_(device_, resolve_img_, &req);
        uint32_t mem_type = FindMemoryType(req.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
        if (mem_type == UINT32_MAX) mem_type = FindMemoryType(req.memoryTypeBits, 0);
        if (mem_type == UINT32_MAX) {
            DestroyResolveImageLocked();
            return false;
        }
        VkMemoryAllocateInfo mai{};
        mai.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
        mai.allocationSize = req.size;
        mai.memoryTypeIndex = mem_type;
        if (pfn_alloc_mem_(device_, &mai, nullptr, &resolve_mem_) != VK_SUCCESS ||
            pfn_bind_img_mem_(device_, resolve_img_, resolve_mem_, 0) != VK_SUCCESS) {
            DestroyResolveImageLocked();
            return false;
        }
        if (aadt_rp_ != VK_NULL_HANDLE && pfn_create_img_view_ && pfn_create_fb_) {
            VkImageViewCreateInfo ivci{};
            ivci.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO;
            ivci.image = resolve_img_;
            ivci.viewType = VK_IMAGE_VIEW_TYPE_2D;
            ivci.format = VK_FORMAT_R8G8B8A8_SRGB;
            ivci.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
            if (pfn_create_img_view_(device_, &ivci, nullptr, &resolve_view_) == VK_SUCCESS) {
                VkFramebufferCreateInfo fbci{};
                fbci.sType = VK_STRUCTURE_TYPE_FRAMEBUFFER_CREATE_INFO;
                fbci.renderPass = aadt_rp_;
                fbci.attachmentCount = 1;
                fbci.pAttachments = &resolve_view_;
                fbci.width = w;
                fbci.height = h;
                fbci.layers = 1;
                if (pfn_create_fb_(device_, &fbci, nullptr, &resolve_fb_) != VK_SUCCESS) {
                    resolve_fb_ = VK_NULL_HANDLE;
                }
            }
        }
        resolve_w_ = w;
        resolve_h_ = h;
        return true;
    }

    void DestroyResolveImageLocked() {
        if (device_) {
            if (resolve_fb_ && pfn_destroy_fb_) pfn_destroy_fb_(device_, resolve_fb_, nullptr);
            if (resolve_view_ && pfn_destroy_img_view_) pfn_destroy_img_view_(device_, resolve_view_, nullptr);
            if (resolve_img_ && pfn_destroy_image_) pfn_destroy_image_(device_, resolve_img_, nullptr);
            if (resolve_mem_ && pfn_free_mem_) pfn_free_mem_(device_, resolve_mem_, nullptr);
        }
        resolve_fb_ = VK_NULL_HANDLE;
        resolve_view_ = VK_NULL_HANDLE;
        resolve_img_ = VK_NULL_HANDLE;
        resolve_mem_ = VK_NULL_HANDLE;
        resolve_w_ = 0;
        resolve_h_ = 0;
    }

    bool EnsureStagingLocked(size_t bytes) {
        if (staging_size_ >= bytes && staging_mapped_) return true;
        DestroyStagingLocked();

        VkBufferCreateInfo bci{};
        bci.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO;
        bci.size = bytes;
        bci.usage = VK_BUFFER_USAGE_TRANSFER_DST_BIT;
        bci.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
        if (pfn_create_buf_(device_, &bci, nullptr, &staging_buf_) != VK_SUCCESS) return false;

        VkMemoryRequirements req{};
        pfn_get_buf_mem_reqs_(device_, staging_buf_, &req);
        // Prefer HOST_CACHED system RAM for GPU->CPU readback! Without HOST_CACHED_BIT,
        // NVIDIA picks uncached write-combining memory where 52 MB CPU memcpy takes ~120ms
        // instead of ~1.5ms, starving both vrcompositor and vr-frames.shm readers.
        uint32_t mem_type = FindMemoryType(
            req.memoryTypeBits,
            VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT |
                VK_MEMORY_PROPERTY_HOST_CACHED_BIT);
        if (mem_type == UINT32_MAX) {
            mem_type = FindMemoryType(
                req.memoryTypeBits,
                VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT);
        }
        if (mem_type == UINT32_MAX) {
            DestroyStagingLocked();
            return false;
        }
        if (auto* log = vr::VRDriverLog()) {
            char msg[160];
            std::snprintf(msg, sizeof(msg),
                          "[pico_linux] EnsureStagingLocked: bytes=%zu mem_type=%u flags=0x%x\n",
                          bytes, mem_type, mem_props_.memoryTypes[mem_type].propertyFlags);
            log->Log(msg);
        }
        VkMemoryAllocateInfo mai{};
        mai.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
        mai.allocationSize = req.size;
        mai.memoryTypeIndex = mem_type;
        if (pfn_alloc_mem_(device_, &mai, nullptr, &staging_mem_) != VK_SUCCESS) {
            DestroyStagingLocked();
            return false;
        }
        if (pfn_bind_buf_mem_(device_, staging_buf_, staging_mem_, 0) != VK_SUCCESS ||
            pfn_map_mem_(device_, staging_mem_, 0, bytes, 0, &staging_mapped_) != VK_SUCCESS) {
            DestroyStagingLocked();
            return false;
        }
        staging_size_ = bytes;
        return true;
    }

    void DestroyStagingLocked() {
        if (device_) {
            if (staging_mapped_ && staging_mem_ && pfn_unmap_mem_) {
                pfn_unmap_mem_(device_, staging_mem_);
            }
            if (staging_buf_ && pfn_destroy_buf_) pfn_destroy_buf_(device_, staging_buf_, nullptr);
            if (staging_mem_ && pfn_free_mem_) pfn_free_mem_(device_, staging_mem_, nullptr);
        }
        staging_mapped_ = nullptr;
        staging_buf_ = VK_NULL_HANDLE;
        staging_mem_ = VK_NULL_HANDLE;
        staging_size_ = 0;
    }

    void CloseDmabufSocketLocked() {
        if (dmabuf_sock_ >= 0) {
            ::close(dmabuf_sock_);
            dmabuf_sock_ = -1;
        }
        dmabuf_sent_init_ = false;
        dmabuf_slot_busy_[0] = false;
        dmabuf_slot_busy_[1] = false;
    }

    void DestroyDmabufExportLocked() {
        for (uint32_t i = 0; i < kDmabufSlots; ++i) {
            if (device_ && dmabuf_fence_inflight_[i] && dmabuf_fences_[i] && pfn_wait_fences_) {
                pfn_wait_fences_(device_, 1, &dmabuf_fences_[i], VK_TRUE, 200'000'000ULL);
            }
            dmabuf_fence_inflight_[i] = false;
            if (dmabuf_fds_[i] >= 0) {
                ::close(dmabuf_fds_[i]);
                dmabuf_fds_[i] = -1;
            }
            if (device_) {
                if (dmabuf_imgs_[i] && pfn_destroy_image_) {
                    pfn_destroy_image_(device_, dmabuf_imgs_[i], nullptr);
                }
                if (dmabuf_nv12_bufs_[i] && pfn_destroy_buf_) {
                    pfn_destroy_buf_(device_, dmabuf_nv12_bufs_[i], nullptr);
                }
                if (dmabuf_mems_[i] && pfn_free_mem_) {
                    pfn_free_mem_(device_, dmabuf_mems_[i], nullptr);
                }
                if (dmabuf_sync_sems_[i] && pfn_destroy_sem_) {
                    pfn_destroy_sem_(device_, dmabuf_sync_sems_[i], nullptr);
                }
                if (dmabuf_fences_[i] && pfn_destroy_fence_) {
                    pfn_destroy_fence_(device_, dmabuf_fences_[i], nullptr);
                }
            }
            dmabuf_imgs_[i] = VK_NULL_HANDLE;
            dmabuf_nv12_bufs_[i] = VK_NULL_HANDLE;
            dmabuf_mems_[i] = VK_NULL_HANDLE;
            dmabuf_sync_sems_[i] = VK_NULL_HANDLE;
            dmabuf_fences_[i] = VK_NULL_HANDLE;
            dmabuf_cmd_bufs_[i] = VK_NULL_HANDLE;
            dmabuf_nv12_owned_[i] = false;
            dmabuf_strides_[i] = 0;
            dmabuf_sizes_[i] = 0;
            dmabuf_slot_busy_[i] = false;
        }
        dmabuf_w_ = 0;
        dmabuf_h_ = 0;
        dmabuf_fourcc_ = 0;
        dmabuf_flags_ = 0;
        dmabuf_vk_fmt_ = VK_FORMAT_UNDEFINED;
        dmabuf_sent_init_ = false;
    }

    uint32_t FindDmabufMemoryType(uint32_t type_bits) const {
        static const bool force_same_gpu = [] {
            const char* v = std::getenv("PICO_VR_DMABUF_SAME_GPU");
            return v && std::strcmp(v, "1") == 0;
        }();
        const bool prefer_vram = force_same_gpu || phys_vendor_id_ == 0x8086u;
        uint32_t mt = UINT32_MAX;
        if (prefer_vram) {
            mt = FindMemoryType(type_bits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
            if (mt == UINT32_MAX) mt = FindMemoryType(type_bits, VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT);
        } else {
            mt = FindMemoryType(type_bits, VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT);
            if (mt == UINT32_MAX) mt = FindMemoryType(type_bits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
        }
        if (mt == UINT32_MAX) mt = FindMemoryType(type_bits, 0);
        return mt;
    }

    void EnsureDmabufSyncObjectsLocked() {
        static const bool env_sync_fd = [] {
            const char* v = std::getenv("PICO_VR_DMABUF_SYNC_FD");
            return !v || std::strcmp(v, "0") != 0;
        }();
        if (!env_sync_fd || !pfn_create_sem_ || !pfn_get_sem_fd_ || !pfn_create_fence_ || !pfn_alloc_cmd_buf_ || !cmd_pool_) return;
        for (uint32_t i = 0; i < kDmabufSlots; ++i) {
            if (!dmabuf_sync_sems_[i]) {
                VkExportSemaphoreCreateInfo ext{VK_STRUCTURE_TYPE_EXPORT_SEMAPHORE_CREATE_INFO};
                ext.handleTypes = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT;
                VkSemaphoreCreateInfo sci{VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO};
                sci.pNext = &ext;
                if (pfn_create_sem_(device_, &sci, nullptr, &dmabuf_sync_sems_[i]) != VK_SUCCESS) {
                    dmabuf_sync_sems_[i] = VK_NULL_HANDLE;
                }
            }
            if (!dmabuf_fences_[i]) {
                VkFenceCreateInfo fci{VK_STRUCTURE_TYPE_FENCE_CREATE_INFO};
                if (pfn_create_fence_(device_, &fci, nullptr, &dmabuf_fences_[i]) != VK_SUCCESS) {
                    dmabuf_fences_[i] = VK_NULL_HANDLE;
                }
            }
            if (!dmabuf_cmd_bufs_[i]) {
                VkCommandBufferAllocateInfo cbai{VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO};
                cbai.commandPool = cmd_pool_;
                cbai.level = VK_COMMAND_BUFFER_LEVEL_PRIMARY;
                cbai.commandBufferCount = 1;
                if (pfn_alloc_cmd_buf_(device_, &cbai, &dmabuf_cmd_bufs_[i]) != VK_SUCCESS) {
                    dmabuf_cmd_bufs_[i] = VK_NULL_HANDLE;
                }
            }
        }
    }

    bool EnsureDmabufNv12ExportLocked(uint32_t eye_w, uint32_t eye_h) {
        const auto layout = pico_nv12::MakeStereoLayout(eye_w, eye_h);
        if (!layout) return false;
        const uint32_t total_w = eye_w * 2u;
        if (dmabuf_nv12_bufs_[0] && dmabuf_nv12_bufs_[1] && dmabuf_fds_[0] >= 0 && dmabuf_fds_[1] >= 0 &&
            dmabuf_w_ == total_w && dmabuf_h_ == eye_h && dmabuf_fourcc_ == kDrmFormatNv12) {
            return true;
        }
        if (!has_dmabuf_ext_ || !pfn_get_mem_fd_ || !pfn_create_buf_ || !pfn_get_buf_mem_reqs_ ||
            !pfn_alloc_mem_ || !pfn_bind_buf_mem_) {
            return false;
        }
        DestroyDmabufExportLocked();
        ++dmabuf_gen_;
        if (dmabuf_gen_ == 0) ++dmabuf_gen_;
        for (uint32_t i = 0; i < kDmabufSlots; ++i) {
            VkExternalMemoryBufferCreateInfo embci{VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_BUFFER_CREATE_INFO};
            embci.handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
            VkBufferCreateInfo bci{VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO};
            bci.pNext = &embci;
            bci.size = layout.bytes;
            bci.usage = VK_BUFFER_USAGE_STORAGE_BUFFER_BIT;
            bci.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
            if (pfn_create_buf_(device_, &bci, nullptr, &dmabuf_nv12_bufs_[i]) != VK_SUCCESS) {
                DestroyDmabufExportLocked();
                return false;
            }
            VkMemoryRequirements req{};
            pfn_get_buf_mem_reqs_(device_, dmabuf_nv12_bufs_[i], &req);
            const uint32_t mt = FindDmabufMemoryType(req.memoryTypeBits);
            if (mt == UINT32_MAX || req.size > UINT32_MAX) {
                DestroyDmabufExportLocked();
                return false;
            }
            VkMemoryDedicatedAllocateInfo dai{VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO};
            dai.buffer = dmabuf_nv12_bufs_[i];
            VkExportMemoryAllocateInfo eai{VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO};
            eai.pNext = &dai;
            eai.handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
            VkMemoryAllocateInfo mai{VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO};
            mai.pNext = &eai;
            mai.allocationSize = req.size;
            mai.memoryTypeIndex = mt;
            if (pfn_alloc_mem_(device_, &mai, nullptr, &dmabuf_mems_[i]) != VK_SUCCESS ||
                pfn_bind_buf_mem_(device_, dmabuf_nv12_bufs_[i], dmabuf_mems_[i], 0) != VK_SUCCESS) {
                DestroyDmabufExportLocked();
                return false;
            }
            VkMemoryGetFdInfoKHR gfi{VK_STRUCTURE_TYPE_MEMORY_GET_FD_INFO_KHR};
            gfi.memory = dmabuf_mems_[i];
            gfi.handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
            int fd = -1;
            if (pfn_get_mem_fd_(device_, &gfi, &fd) != VK_SUCCESS || fd < 0) {
                DestroyDmabufExportLocked();
                return false;
            }
            dmabuf_fds_[i] = fd;
            dmabuf_strides_[i] = layout.pitch;
            dmabuf_sizes_[i] = static_cast<uint32_t>(req.size);
        }
        EnsureDmabufSyncObjectsLocked();
        dmabuf_w_ = total_w;
        dmabuf_h_ = eye_h;
        dmabuf_fourcc_ = kDrmFormatNv12;
        dmabuf_flags_ = kDmabufInitFlagStackedNv12 | ((dmabuf_sync_sems_[0] && dmabuf_sync_sems_[1]) ? kDmabufInitFlagSyncFd : 0u);
        dmabuf_sent_init_ = false;
        if (auto* log = vr::VRDriverLog()) {
            char msg[192];
            std::snprintf(msg, sizeof(msg),
                          "[pico_linux] Allocated stacked NV12 DMA-BUF export: 2x %ux%u pitch=%u sync_fd=%d gen=%u\n",
                          eye_w, eye_h, layout.pitch, (dmabuf_flags_ & kDmabufInitFlagSyncFd) ? 1 : 0, dmabuf_gen_);
            log->Log(msg);
        }
        return true;
    }

    bool TryConnectDmabufSocketLocked() {
        if (dmabuf_sock_ >= 0) return true;
        if (dmabuf_vk_unsupported_ || dmabuf_rejected_) return false;
        const auto now = std::chrono::steady_clock::now();
        if (now - dmabuf_last_connect_try_ < std::chrono::milliseconds(250)) return false;
        dmabuf_last_connect_try_ = now;
        const std::string path = GetDmabufSocketPath();
        struct sockaddr_un addr{};
        if (path.empty() || path.size() >= sizeof(addr.sun_path)) return false;
        const int fd = ::socket(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
        if (fd < 0) return false;
        addr.sun_family = AF_UNIX;
        std::memcpy(addr.sun_path, path.c_str(), path.size() + 1);
        if (::connect(fd, reinterpret_cast<const struct sockaddr*>(&addr), sizeof(addr)) != 0) {
            ::close(fd);
            return false;
        }
        dmabuf_sock_ = fd;
        dmabuf_sent_init_ = false;
        dmabuf_slot_busy_[0] = false;
        dmabuf_slot_busy_[1] = false;
        if (auto* log = vr::VRDriverLog()) {
            log->Log("[pico_linux] Connected to vr-dmabuf.sock for zero-copy QSV VR\n");
        }
        return true;
    }

    bool DrainDmabufAcksLocked() {
        if (dmabuf_sock_ < 0) return false;
        for (;;) {
            DmabufAckPacket ack{};
            const ssize_t n = ::recv(dmabuf_sock_, &ack, sizeof(ack), MSG_DONTWAIT);
            if (n < 0) {
                if (errno == EAGAIN || errno == EWOULDBLOCK) break;
                if (errno == EINTR) continue;
                CloseDmabufSocketLocked();
                return false;
            }
            if (n == 0) {
                CloseDmabufSocketLocked();
                return false;
            }
            if (n == static_cast<ssize_t>(sizeof(ack)) && ack.magic == kDmabufAckMagic) {
                if (ack.status != 0) {
                    if (auto* log = vr::VRDriverLog()) {
                        log->Log("[pico_linux] Consumer rejected DMA-BUF import; falling back to SHM\n");
                    }
                    dmabuf_rejected_ = true;
                    CloseDmabufSocketLocked();
                    return false;
                }
                if (ack.generation == dmabuf_gen_ && ack.slot < kDmabufSlots) {
                    dmabuf_slot_busy_[ack.slot] = false;
                }
            }
        }
        return dmabuf_sock_ >= 0;
    }

    bool EnsureDmabufExportLocked(uint32_t w, uint32_t h, bool is_bgra) {
        const uint32_t fourcc = is_bgra ? DRM_FORMAT_ARGB8888 : DRM_FORMAT_ABGR8888;
        if (dmabuf_imgs_[0] && dmabuf_imgs_[1] && dmabuf_fds_[0] >= 0 && dmabuf_fds_[1] >= 0 &&
            dmabuf_w_ == w && dmabuf_h_ == h && dmabuf_fourcc_ == fourcc) {
            return true;
        }
        if (!has_dmabuf_ext_ || !pfn_get_mem_fd_ || !pfn_cmd_copy_img_ ||
            !pfn_get_img_subres_layout_ || !pfn_create_image_ || !pfn_get_img_mem_reqs_ ||
            !pfn_alloc_mem_ || !pfn_bind_img_mem_) {
            dmabuf_vk_unsupported_ = true;
            return false;
        }
        DestroyDmabufExportLocked();
        ++dmabuf_gen_;
        if (dmabuf_gen_ == 0) ++dmabuf_gen_;

        const uint64_t linear_mod = DRM_FORMAT_MOD_LINEAR;
        const VkFormat candidates[2] = {
            is_bgra ? VK_FORMAT_B8G8R8A8_SRGB : VK_FORMAT_R8G8B8A8_SRGB,
            is_bgra ? VK_FORMAT_B8G8R8A8_UNORM : VK_FORMAT_R8G8B8A8_UNORM,
        };
        VkFormat chosen_fmt = VK_FORMAT_UNDEFINED;

        for (uint32_t i = 0; i < kDmabufSlots; ++i) {
            VkImage img = VK_NULL_HANDLE;
            if (i == 0) {
                for (VkFormat fmt : candidates) {
                    VkImageDrmFormatModifierListCreateInfoEXT mlci{};
                    mlci.sType = VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_LIST_CREATE_INFO_EXT;
                    mlci.drmFormatModifierCount = 1;
                    mlci.pDrmFormatModifiers = &linear_mod;
                    VkExternalMemoryImageCreateInfo emci{};
                    emci.sType = VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO;
                    emci.pNext = &mlci;
                    emci.handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
                    VkImageCreateInfo ici{};
                    ici.sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO;
                    ici.pNext = &emci;
                    ici.imageType = VK_IMAGE_TYPE_2D;
                    ici.format = fmt;
                    ici.extent = {w, h, 1};
                    ici.mipLevels = 1;
                    ici.arrayLayers = 1;
                    ici.samples = VK_SAMPLE_COUNT_1_BIT;
                    ici.tiling = VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT;
                    ici.usage = VK_IMAGE_USAGE_TRANSFER_DST_BIT;
                    ici.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
                    ici.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;
                    if (pfn_create_image_(device_, &ici, nullptr, &img) == VK_SUCCESS) {
                        chosen_fmt = fmt;
                        break;
                    }
                }
            } else {
                VkImageDrmFormatModifierListCreateInfoEXT mlci{};
                mlci.sType = VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_LIST_CREATE_INFO_EXT;
                mlci.drmFormatModifierCount = 1;
                mlci.pDrmFormatModifiers = &linear_mod;
                VkExternalMemoryImageCreateInfo emci{};
                emci.sType = VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO;
                emci.pNext = &mlci;
                emci.handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
                VkImageCreateInfo ici{};
                ici.sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO;
                ici.pNext = &emci;
                ici.imageType = VK_IMAGE_TYPE_2D;
                ici.format = chosen_fmt;
                ici.extent = {w, h, 1};
                ici.mipLevels = 1;
                ici.arrayLayers = 1;
                ici.samples = VK_SAMPLE_COUNT_1_BIT;
                ici.tiling = VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT;
                ici.usage = VK_IMAGE_USAGE_TRANSFER_DST_BIT;
                ici.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
                ici.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;
                if (pfn_create_image_(device_, &ici, nullptr, &img) != VK_SUCCESS) {
                    img = VK_NULL_HANDLE;
                }
            }
            if (!img) {
                DestroyDmabufExportLocked();
                dmabuf_vk_unsupported_ = true;
                return false;
            }
            dmabuf_imgs_[i] = img;

            VkMemoryRequirements req{};
            pfn_get_img_mem_reqs_(device_, img, &req);
            // Prefer DEVICE_LOCAL on same-GPU (e.g. single Intel/AMD), coherent sysmem for cross-GPU PRIME.
            uint32_t mt = FindDmabufMemoryType(req.memoryTypeBits);
            if (mt == UINT32_MAX || req.size > UINT32_MAX) {
                DestroyDmabufExportLocked();
                dmabuf_vk_unsupported_ = true;
                return false;
            }
            VkMemoryDedicatedAllocateInfo dai{};
            dai.sType = VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO;
            dai.image = img;
            VkExportMemoryAllocateInfo eai{};
            eai.sType = VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO;
            eai.pNext = &dai;
            eai.handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
            VkMemoryAllocateInfo mai{};
            mai.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
            mai.pNext = &eai;
            mai.allocationSize = req.size;
            mai.memoryTypeIndex = mt;
            if (pfn_alloc_mem_(device_, &mai, nullptr, &dmabuf_mems_[i]) != VK_SUCCESS ||
                pfn_bind_img_mem_(device_, img, dmabuf_mems_[i], 0) != VK_SUCCESS) {
                DestroyDmabufExportLocked();
                dmabuf_vk_unsupported_ = true;
                return false;
            }
            VkImageSubresource sub{VK_IMAGE_ASPECT_MEMORY_PLANE_0_BIT_EXT, 0, 0};
            VkSubresourceLayout lay{};
            pfn_get_img_subres_layout_(device_, img, &sub, &lay);
            if (lay.offset != 0 || lay.rowPitch < static_cast<VkDeviceSize>(w) * 4u ||
                lay.rowPitch > UINT32_MAX) {
                DestroyDmabufExportLocked();
                dmabuf_vk_unsupported_ = true;
                return false;
            }
            VkMemoryGetFdInfoKHR gfi{};
            gfi.sType = VK_STRUCTURE_TYPE_MEMORY_GET_FD_INFO_KHR;
            gfi.memory = dmabuf_mems_[i];
            gfi.handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
            int fd = -1;
            if (pfn_get_mem_fd_(device_, &gfi, &fd) != VK_SUCCESS || fd < 0) {
                DestroyDmabufExportLocked();
                dmabuf_vk_unsupported_ = true;
                return false;
            }
            dmabuf_fds_[i] = fd;
            dmabuf_strides_[i] = static_cast<uint32_t>(lay.rowPitch);
            dmabuf_sizes_[i] = static_cast<uint32_t>(req.size);
        }
        EnsureDmabufSyncObjectsLocked();
        dmabuf_w_ = w;
        dmabuf_h_ = h;
        dmabuf_fourcc_ = fourcc;
        dmabuf_flags_ = (dmabuf_sync_sems_[0] && dmabuf_sync_sems_[1]) ? kDmabufInitFlagSyncFd : 0u;
        dmabuf_vk_fmt_ = chosen_fmt;
        dmabuf_sent_init_ = false;
        if (auto* log = vr::VRDriverLog()) {
            char msg[192];
            std::snprintf(msg, sizeof(msg),
                          "[pico_linux] Allocated DMA-BUF stereo export: %ux%u fmt=%d fourcc=0x%x pitch=%u gen=%u\n",
                          w, h, static_cast<int>(chosen_fmt), fourcc, dmabuf_strides_[0], dmabuf_gen_);
            log->Log(msg);
        }
        return true;
    }

    bool SendDmabufInitLocked() {
        if (dmabuf_sock_ < 0 || dmabuf_fds_[0] < 0 || dmabuf_fds_[1] < 0) return false;
        DmabufInitPacket pkt{};
        pkt.magic = kDmabufInitMagic;
        pkt.version = kDmabufProtocolVersion;
        pkt.generation = dmabuf_gen_;
        pkt.slot_count = kDmabufSlots;
        pkt.width = dmabuf_w_;
        pkt.height = dmabuf_h_;
        pkt.drm_fourcc = dmabuf_fourcc_;
        pkt.pad = dmabuf_flags_;
        pkt.modifier = DRM_FORMAT_MOD_LINEAR;
        pkt.strides[0] = dmabuf_strides_[0];
        pkt.strides[1] = dmabuf_strides_[1];
        pkt.sizes[0] = dmabuf_sizes_[0];
        pkt.sizes[1] = dmabuf_sizes_[1];
        struct iovec iov{};
        iov.iov_base = &pkt;
        iov.iov_len = sizeof(pkt);
        alignas(struct cmsghdr) char cmsg_buf[CMSG_SPACE(sizeof(int) * kDmabufSlots)]{};
        struct msghdr msg{};
        msg.msg_iov = &iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg_buf;
        msg.msg_controllen = sizeof(cmsg_buf);
        struct cmsghdr* cmsg = CMSG_FIRSTHDR(&msg);
        cmsg->cmsg_level = SOL_SOCKET;
        cmsg->cmsg_type = SCM_RIGHTS;
        cmsg->cmsg_len = CMSG_LEN(sizeof(int) * kDmabufSlots);
        std::memcpy(CMSG_DATA(cmsg), dmabuf_fds_, sizeof(int) * kDmabufSlots);
        if (::sendmsg(dmabuf_sock_, &msg, MSG_NOSIGNAL) != static_cast<ssize_t>(sizeof(pkt))) {
            CloseDmabufSocketLocked();
            return false;
        }
        dmabuf_sent_init_ = true;
        dmabuf_slot_busy_[0] = false;
        dmabuf_slot_busy_[1] = false;
        return true;
    }

    bool IsEncodeJobStale(const EncodeJob& job) const {
        const auto budget = pico_nv12::FrameAgeBudget::EncodeStale(GetVsyncInterval());
        return std::chrono::steady_clock::now() - job.enqueue_tp > budget;
    }

    enum class EncodeFrameResult { Skipped, Encoded, Failed };

    EncodeFrameResult RunEncodedFrame(const EncodeJob& job,uint32_t eye_w,uint32_t eye_h,
                         uint32_t cur_enc_codec,uint32_t cur_idr_seq,
                         const float used_gaze_l[2],const float used_gaze_r[2],
                         int64_t cap_ns,int64_t vk_aadt_us,unsigned encode_slot,int64_t* out_nvenc_us,
                         uint64_t ready_value) {
        if(ready_value && !nvenc_.WaitStereoTimeline(encode_slot,ready_value)) {
            ++encode_failures_;return EncodeFrameResult::Failed;
        }
        const auto result=RunEncodedFrameImpl(job,eye_w,eye_h,cur_enc_codec,cur_idr_seq,
            used_gaze_l,used_gaze_r,cap_ns,vk_aadt_us,encode_slot,out_nvenc_us);
        // Both NVENC inputs have been retired on success, or never consumed.
        // Do not publish a return dependency if CUDA/NVENC failed.
        if(ready_value && result!=EncodeFrameResult::Failed) {
            const uint64_t done=ready_value+1u;
            if(!nvenc_.SignalStereoTimeline(encode_slot,done) ||
               !encode_timeline_state_[encode_slot].Returned(done)) {
                ++encode_failures_;return EncodeFrameResult::Failed;
            }
        }
        return result;
    }

    EncodeFrameResult RunEncodedFrameImpl(const EncodeJob& job,uint32_t eye_w,uint32_t eye_h,
                         uint32_t cur_enc_codec,uint32_t cur_idr_seq,
                         const float used_gaze_l[2],const float used_gaze_r[2],
                         int64_t cap_ns,int64_t vk_aadt_us,unsigned encode_slot,int64_t* out_nvenc_us) {
            // Recheck at consumer entry. Dropping an unencoded frame preserves reference state.
            if(IsEncodeJobStale(job)) { ++late_encode_drops_; return EncodeFrameResult::Skipped; }
            // Connection unavailability is not an encoder failure.
            if (!EnsureEncodedSockLocked()) { ++socket_skips_; return EncodeFrameResult::Skipped; }
            const int64_t enc_start_ms = NowEpochMs();
            auto t_enc_begin = std::chrono::steady_clock::now();
            bool need_idr = (cur_idr_seq != last_idr_seq_) || (enc_frame_index_ == 0) || enc_sock_reconnected_;
            last_idr_seq_ = cur_idr_seq;
            enc_sock_reconnected_ = false;
            uint32_t fidx = ++enc_frame_index_;
            if (fidx == 0) fidx = ++enc_frame_index_;

            bool sent=false, idr_l=false,idr_r=false;
            size_t size_l=0,size_r=0;
            int64_t enc_us=0;
            // Consume NVENC's host-visible bytes before unlocking; sendmsg
            // copies directly into the kernel, without an owning NAL vector.
            const auto send_pair=[&](pico_nvenc::DirectStereoNvenc::BitstreamView l,
                                     pico_nvenc::DirectStereoNvenc::BitstreamView r) {
                const int64_t enc_finish_ms=NowEpochMs();
                const auto send_begin=std::chrono::steady_clock::now();
                enc_us=std::chrono::duration_cast<std::chrono::microseconds>(send_begin-t_enc_begin).count();
                size_l=l.size;size_r=r.size;idr_l=l.idr;idr_r=r.idr;
                sent=SendEncodedStereoLocked(fidx,cur_enc_codec,eye_w,eye_h,idr_l,idr_r,
                    job.pose_rot,job.pose_pos,used_gaze_l,used_gaze_r,job.pose_ts_ns,
                    cap_ns,enc_start_ms,enc_finish_ms,{l.data,l.size},{r.data,r.size});
                const auto send_us=std::chrono::duration_cast<std::chrono::microseconds>(
                    std::chrono::steady_clock::now()-send_begin).count();
                socket_us_sum_.fetch_add(static_cast<uint64_t>(send_us),std::memory_order_relaxed);
                ++socket_samples_;
                if(sent) ++sent_pairs_; else ++socket_skips_;
            };
            bool ok=false;
            if(perf_options_.copy) {
                ok=nvenc_.EncodeStereo(need_idr,nal_buf_l_,nal_buf_r_,idr_l,idr_r,encode_slot);
                if(ok)send_pair({nal_buf_l_.data(),nal_buf_l_.size(),idr_l},
                                {nal_buf_r_.data(),nal_buf_r_.size(),idr_r});
            } else {
                ok=nvenc_.WithStereoBitstreams(need_idr,encode_slot,send_pair);
            }
            if(!sent)enc_sock_reconnected_=true;
            if(!ok) {
                ++encode_failures_;
                if(!enc_us)enc_us=std::chrono::duration_cast<std::chrono::microseconds>(
                    std::chrono::steady_clock::now()-t_enc_begin).count();
            }
            if(out_nvenc_us) *out_nvenc_us=enc_us;
            if (timing_log_count_ < 5) {
                ++timing_log_count_;
                if (auto* log = vr::VRDriverLog()) {
                    char msg[224];
                    std::snprintf(msg, sizeof(msg),
                                  "[pico_linux] Direct NVENC #%u (Worker): vk_aadt=%lldus nvenc_2eye=%lldus L=%zuB R=%zuB idr=%d\n",
                                  timing_log_count_, static_cast<long long>(vk_aadt_us),
                                  static_cast<long long>(enc_us), size_l, size_r,
                                  (idr_l || idr_r) ? 1 : 0);
                    log->Log(msg);
                }
            }
            return !ok ? EncodeFrameResult::Failed : (sent ? EncodeFrameResult::Encoded : EncodeFrameResult::Skipped);
    }

    bool DrainAsyncNvencLocked() {
        if(!async_outstanding_) return true;
        async_nvenc_worker_.Wait();
        async_outstanding_=false;
        async_last_us_=async_encode_us_;
        if(async_encode_result_==EncodeFrameResult::Failed) {
            fused_failed_=true;
            enc_sock_reconnected_=true;
            return false;
        }
        return true;
    }

    bool TryEnableAsyncNvencLocked(uint64_t bytes) {
        if(!perf_options_.async || !bytes || bytes>64ULL*1024u*1024u) return false;
        VkBuffer buf=VK_NULL_HANDLE;
        VkDeviceMemory mem=VK_NULL_HANDLE;
        int fd=-1;
        auto fail=[&] {
            if(fd>=0) ::close(fd);
            if(buf) pfn_destroy_buf_(device_,buf,nullptr);
            if(mem) pfn_free_mem_(device_,mem,nullptr);
            return false;
        };
        VkExternalMemoryBufferCreateInfo ext{VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_BUFFER_CREATE_INFO};
        ext.handleTypes=VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT;
        VkBufferCreateInfo info{VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO};
        info.pNext=&ext;info.size=bytes;info.usage=VK_BUFFER_USAGE_STORAGE_BUFFER_BIT|VK_BUFFER_USAGE_TRANSFER_DST_BIT;
        info.sharingMode=VK_SHARING_MODE_EXCLUSIVE;
        if(pfn_create_buf_(device_,&info,nullptr,&buf)!=VK_SUCCESS)return fail();
        VkMemoryRequirements req{};
        pfn_get_buf_mem_reqs_(device_,buf,&req);
        const uint32_t type=FindMemoryType(req.memoryTypeBits,VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
        if(type==UINT32_MAX)return fail();
        VkMemoryDedicatedAllocateInfo dedicated{VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO};
        dedicated.buffer=buf;
        VkExportMemoryAllocateInfo export_info{VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO};
        export_info.pNext=&dedicated;export_info.handleTypes=VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT;
        VkMemoryAllocateInfo alloc{VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO};
        alloc.pNext=&export_info;alloc.allocationSize=req.size;alloc.memoryTypeIndex=type;
        if(pfn_alloc_mem_(device_,&alloc,nullptr,&mem)!=VK_SUCCESS ||
            pfn_bind_buf_mem_(device_,buf,mem,0)!=VK_SUCCESS)return fail();
        VkMemoryGetFdInfoKHR get{VK_STRUCTURE_TYPE_MEMORY_GET_FD_INFO_KHR};
        get.memory=mem;get.handleType=VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT;
        if(pfn_get_mem_fd_(device_,&get,&fd)!=VK_SUCCESS || fd<0)return fail();
        if(!nvenc_.EnableStereoSecondSlot(fd,req.size,bytes))return fail();
        nvenc_second_buf_=buf;nvenc_second_mem_=mem;
        return true;
    }

    bool EnsureNvencExportLocked(uint32_t eye_w, uint32_t eye_h, uint32_t fps,
                                 uint32_t codec, uint32_t bitrate_kbps, uint32_t nv12_pitch = 0) {
        if (nvenc_disabled_) return false;
        if (nvenc_.IsReady() && nvenc_.Width() == eye_w && nvenc_.Height() == eye_h &&
            nvenc_.Codec() == codec && nvenc_.Fps() == fps &&
            nvenc_export_buf_ != VK_NULL_HANDLE && nvenc_export_pitch_ == nv12_pitch) {
            if (nvenc_.BitrateKbps() == bitrate_kbps) {
                return true;
            }
            if (!DrainAsyncNvencLocked()) return false;
            if (nvenc_.ReconfigureBitrate(bitrate_kbps)) {
                return true;
            }
        }
        DestroyNvencExportLocked();
        if (!device_ || !pfn_get_mem_fd_ || !pfn_create_buf_ || !pfn_alloc_mem_ || !pfn_bind_buf_mem_) {
            if (!nv12_pitch) nvenc_disabled_ = true;
            return false;
        }

        const uint64_t buf_bytes = nv12_pitch ? uint64_t(nv12_pitch) * eye_h * 3ULL :
            uint64_t(eye_w) * eye_h * 8ULL;
        VkExternalMemoryBufferCreateInfo emb{};
        emb.sType = VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_BUFFER_CREATE_INFO;
        emb.handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT;

        VkBufferCreateInfo bci{};
        bci.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO;
        bci.pNext = &emb;
        bci.size = buf_bytes;
        bci.usage = VK_BUFFER_USAGE_TRANSFER_DST_BIT | (nv12_pitch ? VK_BUFFER_USAGE_STORAGE_BUFFER_BIT : 0u);
        bci.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
        if (pfn_create_buf_(device_, &bci, nullptr, &nvenc_export_buf_) != VK_SUCCESS) {
            if (!nv12_pitch) nvenc_disabled_ = true;
            return false;
        }

        VkMemoryRequirements req{};
        pfn_get_buf_mem_reqs_(device_, nvenc_export_buf_, &req);
        uint32_t mem_type = FindMemoryType(req.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
        if (mem_type == UINT32_MAX) {
            DestroyNvencExportLocked();
            if (!nv12_pitch) nvenc_disabled_ = true;
            return false;
        }

        VkMemoryDedicatedAllocateInfo ded{};
        ded.sType = VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO;
        ded.buffer = nvenc_export_buf_;

        VkExportMemoryAllocateInfo exp{};
        exp.sType = VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO;
        exp.pNext = &ded;
        exp.handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT;

        VkMemoryAllocateInfo mai{};
        mai.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
        mai.pNext = &exp;
        mai.allocationSize = req.size;
        mai.memoryTypeIndex = mem_type;
        if (pfn_alloc_mem_(device_, &mai, nullptr, &nvenc_export_mem_) != VK_SUCCESS ||
            pfn_bind_buf_mem_(device_, nvenc_export_buf_, nvenc_export_mem_, 0) != VK_SUCCESS) {
            DestroyNvencExportLocked();
            if (!nv12_pitch) nvenc_disabled_ = true;
            return false;
        }

        VkMemoryGetFdInfoKHR fg{};
        fg.sType = VK_STRUCTURE_TYPE_MEMORY_GET_FD_INFO_KHR;
        fg.memory = nvenc_export_mem_;
        fg.handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT;
        int fd = -1;
        if (pfn_get_mem_fd_(device_, &fg, &fd) != VK_SUCCESS || fd < 0) {
            DestroyNvencExportLocked();
            if (!nv12_pitch) nvenc_disabled_ = true;
            return false;
        }

        std::string err;
        if (!nvenc_.Init(vk_uuid_, has_uuid_, fd, req.size, buf_bytes,
                         eye_w, eye_h, fps, codec, bitrate_kbps, &err, 0, false, nv12_pitch)) {
            if (fd >= 0) ::close(fd);
            if (auto* log = vr::VRDriverLog()) {
                char msg[256];
                std::snprintf(msg, sizeof(msg),
                              "[pico_linux] Direct NVENC init failed (%s); falling back to SHM\n",
                              err.c_str());
                log->Log(msg);
            }
            DestroyNvencExportLocked();
            if (!nv12_pitch) nvenc_disabled_ = true;
            return false;
        }

        nvenc_export_pitch_ = nv12_pitch;
        // Keep the IPC serial alive across same-socket encoder recreation:
        // if the first IDR fails to encode, its retry must not look older
        // than the previous encoder's final pair.
        enc_sock_reconnected_ = true;
        const bool async_enabled=nv12_pitch && TryEnableAsyncNvencLocked(buf_bytes);
        if(nv12_pitch)TryEnableEncodeTimelineLocked(async_enabled?2u:1u);
        if (auto* log = vr::VRDriverLog()) {
            char msg[224];
            std::snprintf(msg, sizeof(msg),
                          "[pico_linux] Zero-copy Vulkan->CUDA->NVENC active: 2x %ux%u@%ufps codec=%u bitrate=%ukbps/eye fused_nv12=%d async_nvenc=%d\n",
                          eye_w, eye_h, fps, codec, bitrate_kbps, nv12_pitch ? 1 : 0, async_enabled ? 1 : 0);
            log->Log(msg);
        }
        return true;
    }

    void TryEnableEncodeTimelineLocked(unsigned count) {
        if(!perf_options_.external||!has_timeline_sem_||!pfn_get_sem_fd_)return;
        auto props=reinterpret_cast<PFN_vkGetPhysicalDeviceExternalSemaphoreProperties>(pfn_get_inst_(instance_,"vkGetPhysicalDeviceExternalSemaphoreProperties"));
        if(!props)return;
        VkSemaphoreTypeCreateInfo type{VK_STRUCTURE_TYPE_SEMAPHORE_TYPE_CREATE_INFO};type.semaphoreType=VK_SEMAPHORE_TYPE_TIMELINE;
        VkPhysicalDeviceExternalSemaphoreInfo query{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_SEMAPHORE_INFO};
        query.pNext=&type;query.handleType=VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD_BIT;
        VkExternalSemaphoreProperties support{VK_STRUCTURE_TYPE_EXTERNAL_SEMAPHORE_PROPERTIES};props(phys_,&query,&support);
        if(!(support.externalSemaphoreFeatures&VK_EXTERNAL_SEMAPHORE_FEATURE_EXPORTABLE_BIT))return;
        for(unsigned slot=0;slot<count;++slot){
            VkExportSemaphoreCreateInfo ext{VK_STRUCTURE_TYPE_EXPORT_SEMAPHORE_CREATE_INFO};
            ext.handleTypes=VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD_BIT;
            type.pNext=&ext;
            VkSemaphoreCreateInfo ci{VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO};ci.pNext=&type;
            VkSemaphore sem=VK_NULL_HANDLE;
            if(pfn_create_sem_(device_,&ci,nullptr,&sem)!=VK_SUCCESS)continue;
            VkSemaphoreGetFdInfoKHR get{VK_STRUCTURE_TYPE_SEMAPHORE_GET_FD_INFO_KHR};get.semaphore=sem;get.handleType=VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD_BIT;
            int fd=-1;
            if(pfn_get_sem_fd_(device_,&get,&fd)==VK_SUCCESS && fd>=0 && nvenc_.ImportStereoTimeline(slot,fd)) {
                encode_timeline_[slot]=sem;
            } else {
                if(fd>=0)::close(fd);
                pfn_destroy_sem_(device_,sem,nullptr);
            }
        }
        if(auto* log=vr::VRDriverLog()) {
            char msg[128];std::snprintf(msg,sizeof(msg),"[pico_linux] External encode timeline: slots=%d,%d\n",int(encode_timeline_[0]!=VK_NULL_HANDLE),int(encode_timeline_[1]!=VK_NULL_HANDLE));log->Log(msg);
        }
    }

    void DestroyNvencExportLocked() {
        DrainAsyncNvencLocked();
        InvalidateFusedDescriptorsLocked();
        nvenc_.Shutdown();
        for(unsigned slot=0;slot<2;++slot){
            if(device_&&encode_timeline_[slot])pfn_destroy_sem_(device_,encode_timeline_[slot],nullptr);
            encode_timeline_[slot]=VK_NULL_HANDLE;encode_timeline_state_[slot]={};
        }
        if (device_) {
            if (nvenc_export_buf_ && pfn_destroy_buf_)
                pfn_destroy_buf_(device_, nvenc_export_buf_, nullptr);
            if (nvenc_export_mem_ && pfn_free_mem_)
                pfn_free_mem_(device_, nvenc_export_mem_, nullptr);
        }
        if(device_ && nvenc_second_buf_) pfn_destroy_buf_(device_,nvenc_second_buf_,nullptr);
        if(device_ && nvenc_second_mem_) pfn_free_mem_(device_,nvenc_second_mem_,nullptr);
        nvenc_second_buf_=VK_NULL_HANDLE;nvenc_second_mem_=VK_NULL_HANDLE;
        next_nvenc_slot_=0;
        nvenc_export_buf_ = VK_NULL_HANDLE;
        nvenc_export_mem_ = VK_NULL_HANDLE;
        nvenc_export_pitch_ = 0;
        nvenc_external_owned_[0]=nvenc_external_owned_[1]=false;
    }

    void CloseEncodedSockLocked() {
        if (enc_sock_fd_ >= 0) {
            ::close(enc_sock_fd_);
            enc_sock_fd_ = -1;
        }
    }

    bool EnsureEncodedSockLocked() {
        if (enc_sock_fd_ >= 0) return true;
        auto now = std::chrono::steady_clock::now();
        if (now - last_enc_sock_try_ < std::chrono::milliseconds(200)) return false;
        last_enc_sock_try_ = now;

        int fd = ::socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
        if (fd < 0) return false;
        sockaddr_un addr{};
        addr.sun_family = AF_UNIX;
        std::string path = GetEncodedSocketPath();
        if (path.size() >= sizeof(addr.sun_path)) {
            ::close(fd);
            return false;
        }
        std::strncpy(addr.sun_path, path.c_str(), sizeof(addr.sun_path) - 1);
        if (::connect(fd, reinterpret_cast<sockaddr*>(&addr), sizeof(addr)) != 0) {
            ::close(fd);
            return false;
        }
        int sndbuf = 4 * 1024 * 1024;
        ::setsockopt(fd, SOL_SOCKET, SO_SNDBUF, &sndbuf, sizeof(sndbuf));
        enc_sock_fd_ = fd;
        enc_sock_reconnected_ = true;
        return true;
    }

    bool SendEncodedStereoLocked(uint32_t frame_index,uint32_t codec,uint32_t width,uint32_t height,
                                 bool idr_l,bool idr_r,const float rot[4],const float pos[3],
                                 const float gaze_l[2],const float gaze_r[2],int64_t pose_ts_ns,
                                 int64_t cap_ts_ns,int64_t enc_start_ms,int64_t enc_finish_ms,
                                 std::span<const uint8_t> left,std::span<const uint8_t> right) {
        if(left.empty() || right.empty() || enc_sock_fd_<0)return false;
        EncodedEyePacketHeader headers[2]{};
        const std::span<const uint8_t> payloads[2]{left,right};
        const float* gazes[2]{gaze_l,gaze_r};
        const bool idrs[2]{idr_l,idr_r};
        iovec vec[4]{};
        for(uint32_t eye=0;eye<2;++eye){
            auto& hdr=headers[eye];
            hdr.magic=kEncodedMagic;hdr.eye=eye;hdr.frame_index=frame_index;hdr.codec=codec;
            hdr.width=width;hdr.height=height;hdr.payload_len=static_cast<uint32_t>(payloads[eye].size());
            hdr.flags=idrs[eye]?1u:0u;
            for(int i=0;i<4;++i)hdr.orientation[i]=rot[i];
            for(int i=0;i<3;++i)hdr.position[i]=pos[i];
            hdr.gaze[0]=gazes[eye][0];hdr.gaze[1]=gazes[eye][1];
            hdr.pose_ts_ns=pose_ts_ns;hdr.capture_ts_ns=cap_ts_ns;
            hdr.encode_start_ms=enc_start_ms;hdr.encode_finish_ms=enc_finish_ms;
            vec[eye*2]={&hdr,sizeof(hdr)};
            vec[eye*2+1]={const_cast<uint8_t*>(payloads[eye].data()),payloads[eye].size()};
        }
        // Same wire byte order, normally one syscall for both eyes.
        // A partial pair is fatal to framing: close and force IDR on reconnect.
        // Borrowed NVENC locks must not be held across a long blocked send.
        const int budget_ms=nvenc_second_buf_ ? 8 : 100;
        if(!pico_nv12::SendVectors(enc_sock_fd_,vec,4,budget_ms)){
            CloseEncodedSockLocked();
            enc_sock_reconnected_=true;
            return false;
        }
        return true;
    }

    template <typename T>
    void LoadInst(T& fn, const char* name) {
        fn = reinterpret_cast<T>(pfn_get_inst_(instance_, name));
    }
    template <typename T>
    void LoadDev(T& fn, const char* name) {
        fn = reinterpret_cast<T>(pfn_get_dev_proc_(device_, name));
    }

    void LoadInstanceProcs() {
        LoadInst(pfn_destroy_instance_, "vkDestroyInstance");
        LoadInst(pfn_enum_phys_, "vkEnumeratePhysicalDevices");
        LoadInst(pfn_get_phys_props_, "vkGetPhysicalDeviceProperties");
        LoadInst(pfn_get_phys_props2_, "vkGetPhysicalDeviceProperties2");
        LoadInst(pfn_get_phys_feats2_, "vkGetPhysicalDeviceFeatures2");
        LoadInst(pfn_get_mem_props_, "vkGetPhysicalDeviceMemoryProperties");
        LoadInst(pfn_get_qf_props_, "vkGetPhysicalDeviceQueueFamilyProperties");
        LoadInst(pfn_create_device_, "vkCreateDevice");
        LoadInst(pfn_get_dev_proc_, "vkGetDeviceProcAddr");
    }

    void LoadDeviceProcs() {
        LoadDev(pfn_destroy_device_, "vkDestroyDevice");
        LoadDev(pfn_create_pipeline_cache_,"vkCreatePipelineCache");
        LoadDev(pfn_destroy_pipeline_cache_,"vkDestroyPipelineCache");
        LoadDev(pfn_get_pipeline_cache_,"vkGetPipelineCacheData");
        LoadDev(pfn_dev_wait_idle_, "vkDeviceWaitIdle");
        LoadDev(pfn_get_dev_queue_, "vkGetDeviceQueue");
        LoadDev(pfn_create_image_, "vkCreateImage");
        LoadDev(pfn_destroy_image_, "vkDestroyImage");
        LoadDev(pfn_get_img_mem_reqs_, "vkGetImageMemoryRequirements");
        LoadDev(pfn_bind_img_mem_, "vkBindImageMemory");
        LoadDev(pfn_create_buf_, "vkCreateBuffer");
        LoadDev(pfn_destroy_buf_, "vkDestroyBuffer");
        LoadDev(pfn_get_buf_mem_reqs_, "vkGetBufferMemoryRequirements");
        LoadDev(pfn_bind_buf_mem_, "vkBindBufferMemory");
        LoadDev(pfn_alloc_mem_, "vkAllocateMemory");
        LoadDev(pfn_free_mem_, "vkFreeMemory");
        LoadDev(pfn_map_mem_, "vkMapMemory");
        LoadDev(pfn_unmap_mem_, "vkUnmapMemory");
        LoadDev(pfn_create_cmd_pool_, "vkCreateCommandPool");
        LoadDev(pfn_destroy_cmd_pool_, "vkDestroyCommandPool");
        LoadDev(pfn_alloc_cmd_buf_, "vkAllocateCommandBuffers");
        LoadDev(pfn_reset_cmd_buf_, "vkResetCommandBuffer");
        LoadDev(pfn_begin_cmd_buf_, "vkBeginCommandBuffer");
        LoadDev(pfn_end_cmd_buf_, "vkEndCommandBuffer");
        LoadDev(pfn_cmd_barrier_, "vkCmdPipelineBarrier");
        LoadDev(pfn_cmd_blit_img_, "vkCmdBlitImage");
        LoadDev(pfn_cmd_copy_img_, "vkCmdCopyImage");
        LoadDev(pfn_cmd_copy_img_to_buf_, "vkCmdCopyImageToBuffer");
        LoadDev(pfn_get_img_subres_layout_, "vkGetImageSubresourceLayout");
        LoadDev(pfn_create_fence_, "vkCreateFence");
        LoadDev(pfn_destroy_fence_, "vkDestroyFence");
        LoadDev(pfn_reset_fences_, "vkResetFences");
        LoadDev(pfn_wait_fences_, "vkWaitForFences");
        LoadDev(pfn_queue_submit_, "vkQueueSubmit");
        LoadDev(pfn_create_query_pool_,"vkCreateQueryPool");
        LoadDev(pfn_destroy_query_pool_,"vkDestroyQueryPool");
        LoadDev(pfn_reset_query_pool_cmd_,"vkCmdResetQueryPool");
        LoadDev(pfn_write_timestamp_,"vkCmdWriteTimestamp");
        LoadDev(pfn_get_query_results_,"vkGetQueryPoolResults");
        LoadDev(pfn_create_img_view_, "vkCreateImageView");
        LoadDev(pfn_destroy_img_view_, "vkDestroyImageView");
        LoadDev(pfn_create_sampler_, "vkCreateSampler");
        LoadDev(pfn_destroy_sampler_, "vkDestroySampler");
        LoadDev(pfn_create_shader_, "vkCreateShaderModule");
        LoadDev(pfn_destroy_shader_, "vkDestroyShaderModule");
        LoadDev(pfn_create_rp_, "vkCreateRenderPass");
        LoadDev(pfn_destroy_rp_, "vkDestroyRenderPass");
        LoadDev(pfn_create_fb_, "vkCreateFramebuffer");
        LoadDev(pfn_destroy_fb_, "vkDestroyFramebuffer");
        LoadDev(pfn_create_dsl_, "vkCreateDescriptorSetLayout");
        LoadDev(pfn_destroy_dsl_, "vkDestroyDescriptorSetLayout");
        LoadDev(pfn_create_desc_pool_, "vkCreateDescriptorPool");
        LoadDev(pfn_destroy_desc_pool_, "vkDestroyDescriptorPool");
        LoadDev(pfn_alloc_desc_, "vkAllocateDescriptorSets");
        LoadDev(pfn_update_desc_, "vkUpdateDescriptorSets");
        LoadDev(pfn_create_pipe_layout_, "vkCreatePipelineLayout");
        LoadDev(pfn_destroy_pipe_layout_, "vkDestroyPipelineLayout");
        LoadDev(pfn_create_gfx_pipes_, "vkCreateGraphicsPipelines");
        LoadDev(pfn_create_compute_pipes_, "vkCreateComputePipelines");
        LoadDev(pfn_cmd_dispatch_, "vkCmdDispatch");
        LoadDev(pfn_destroy_pipe_, "vkDestroyPipeline");
        LoadDev(pfn_cmd_begin_rp_, "vkCmdBeginRenderPass");
        LoadDev(pfn_cmd_end_rp_, "vkCmdEndRenderPass");
        LoadDev(pfn_cmd_bind_pipe_, "vkCmdBindPipeline");
        LoadDev(pfn_cmd_bind_desc_, "vkCmdBindDescriptorSets");
        LoadDev(pfn_cmd_push_const_, "vkCmdPushConstants");
        LoadDev(pfn_cmd_set_vp_, "vkCmdSetViewport");
        LoadDev(pfn_cmd_set_sc_, "vkCmdSetScissor");
        LoadDev(pfn_cmd_draw_, "vkCmdDraw");
        LoadDev(pfn_get_mem_fd_, "vkGetMemoryFdKHR");
        LoadDev(pfn_create_sem_, "vkCreateSemaphore");
        LoadDev(pfn_destroy_sem_, "vkDestroySemaphore");
        LoadDev(pfn_wait_sems_, "vkWaitSemaphores");
        LoadDev(pfn_import_sem_fd_, "vkImportSemaphoreFdKHR");
        LoadDev(pfn_get_sem_fd_,"vkGetSemaphoreFdKHR");
    }

    // Lock ordering: enc_mu_ -> present_mu_ -> dp_meta_mu_ (job_mu_ and vsync_mu_ are leaf locks).
    // enc_mu_ serializes Vulkan AADT + NVENC + swapchain teardown;
    // present_mu_ protects the submitted layer batch, swap_sets_, and textures_ (< 20 us holds).
    std::mutex enc_mu_;
    std::mutex present_mu_;
    bool ready_ = false;
    pico_nv12::PerfOptions perf_options_{};
    bool has_graphics_queue_ = false;
    bool has_compute_queue_ = false;
    bool fence_in_flight_ = false;
    uint64_t capture_fence_frame_=0;
    bool deferred_capture_=false,capture_device_lost_=false;
    bool deferred_retire_outstanding_=false,deferred_profile_pending_=false;
    pico_nv12::CaptureCompletion capture_completion_;
    std::chrono::steady_clock::time_point deferred_retire_time_{};
    DeferredCaptureProfile deferred_capture_profile_;
    uint64_t deferred_capture_us_sum_=0,deferred_capture_samples_=0;
    uint32_t deferred_capture_submits_=0,capture_backpressure_drops_=0;
    VkQueryPool timestamp_pool_=VK_NULL_HANDLE;
    uint32_t timestamp_bits_=0;
    double timestamp_period_ns_=0;
    uint64_t gpu_us_sum_=0,gpu_samples_=0,fused_gpu_us_sum_=0,fused_gpu_samples_=0;
    std::atomic<uint64_t> socket_us_sum_{0},socket_samples_{0};
    std::atomic<uint32_t> sent_pairs_{0},late_encode_drops_{0},socket_skips_{0},encode_failures_{0};
    bool logged_first_present_ = false;
    uint32_t timing_log_count_ = 0;
    uint32_t submit_pose_log_count_ = 0;
    void* vk_lib_ = nullptr;
    PFN_vkGetInstanceProcAddr pfn_get_inst_ = nullptr;

    VkInstance instance_ = VK_NULL_HANDLE;
    VkPhysicalDevice phys_ = VK_NULL_HANDLE;
    uint32_t phys_vendor_id_ = 0;
    VkPhysicalDeviceMemoryProperties mem_props_{};
    uint32_t queue_family_ = 0;
    VkDevice device_ = VK_NULL_HANDLE;
    VkQueue queue_ = VK_NULL_HANDLE;
    VkCommandPool cmd_pool_ = VK_NULL_HANDLE;
    VkCommandBuffer cmd_buf_ = VK_NULL_HANDLE;
    VkFence fence_ = VK_NULL_HANDLE;

    bool has_luid_ = false;
    uint64_t adapter_luid_ = 0;
    bool has_uuid_ = false;
    uint8_t vk_uuid_[16]{};
    char gpu_name_[256]{};

    VkImage resolve_img_ = VK_NULL_HANDLE;
    VkDeviceMemory resolve_mem_ = VK_NULL_HANDLE;
    VkImageView resolve_view_ = VK_NULL_HANDLE;
    VkFramebuffer resolve_fb_ = VK_NULL_HANDLE;
    uint32_t resolve_w_ = 0;
    uint32_t resolve_h_ = 0;

    bool aadt_ready_ = false;
    bool aadt_failed_ = false;
    VkSampler aadt_sampler_ = VK_NULL_HANDLE;
    VkDescriptorSetLayout aadt_dsl_ = VK_NULL_HANDLE;
    VkDescriptorPool aadt_desc_pool_ = VK_NULL_HANDLE;
    VkDescriptorSet aadt_dsets_[kMaxStreamLayers * 2u]{};
    VkRenderPass aadt_rp_ = VK_NULL_HANDLE;
    VkPipelineLayout aadt_pipe_layout_ = VK_NULL_HANDLE;
    VkPipeline aadt_pipe_ = VK_NULL_HANDLE;
    VkPipeline aadt_blend_pipe_ = VK_NULL_HANDLE;
    std::unordered_map<VkImage, VkImageView> stream_eye_views_;

    bool fused_failed_ = false;
    bool nvenc_external_owned_[2]{};
    VkSemaphore encode_timeline_[2]{};
    pico_nv12::ExternalTimelineSlot encode_timeline_state_[2]{};
    VkBuffer nvenc_second_buf_=VK_NULL_HANDLE;
    VkDeviceMemory nvenc_second_mem_=VK_NULL_HANDLE;
    unsigned next_nvenc_slot_=0;
    pico_nv12::SingleFlightWorker async_nvenc_worker_;
    bool async_outstanding_=false;
    EncodeFrameResult async_encode_result_=EncodeFrameResult::Skipped;
    int64_t async_encode_us_=0,async_last_us_=0,async_wait_us_=0;
    std::chrono::steady_clock::time_point fused_retry_after_{};
    VkDescriptorSetLayout fused_dsl_ = VK_NULL_HANDLE;
    VkDescriptorPool fused_pool_ = VK_NULL_HANDLE;
    VkDescriptorSet fused_sets_[2][2]{};
    struct FusedDescriptorCache {
        bool valid=false;
        VkImageView views[kFusedNv12Layers]{};
        VkBuffer buffer=VK_NULL_HANDLE;
    } fused_desc_cache_[2][2]{};
    uint32_t fused_desc_writes_=0;
    VkPipelineLayout fused_layout_ = VK_NULL_HANDLE;
    VkPipeline fused_pipe_ = VK_NULL_HANDLE;
    VkPipeline fused_single_pipe_ = VK_NULL_HANDLE;
    VkPipeline fused_mode_pipes_[3]{};
    VkPipeline fused_alt_single_pipe_[3]{},fused_alt_mode_pipes_[3][3]{};
    bool autotune_variants_=false,fused_warp_requested_=false,fused_frame_warp_=false;
    bool autotune_tiles_=false,fused_primary_wide_=false;
    pico_nv12::TileTuner tile_tuner_;
    std::array<uint32_t,17> tile_tune_key_{};
    uint64_t tile_record_key_=0;
    pico_nv12::TuneCache tile_cache_;
    VkPhysicalDeviceProperties perf_device_props_{};
    VkPipelineCache perf_pipeline_cache_=VK_NULL_HANDLE;
    bool perf_cache_enabled_=true;
    std::string pipeline_cache_path_;
    bool fused_merge_taps_=false;
    bool fused_half_supported_=false,fused_warp_supported_=false;
    bool fused_half_active_=false,fused_warp_active_=false;
    VkPipeline fused_lut_pipe_=VK_NULL_HANDLE;
    VkBuffer fused_axis_buf_=VK_NULL_HANDLE;
    VkDeviceMemory fused_axis_mem_=VK_NULL_HANDLE;
    pico_nv12::AxisKey fused_axis_keys_[2]{};
    bool fused_anisotropic_=false;
    uint32_t axis_lut_builds_=0,axis_lut_hits_=0;
    uint32_t fused_tile_w_=32,fused_tile_h_=16;
    bool adaptive_sampling_=false;
    pico_nv12::SamplingQuality sampling_quality_;
    std::array<uint32_t,5> quality_key_{};
    uint32_t nvenc_export_pitch_ = 0;
    bool nvenc_disabled_ = false;
    VkBuffer nvenc_export_buf_ = VK_NULL_HANDLE;
    VkDeviceMemory nvenc_export_mem_ = VK_NULL_HANDLE;
    pico_nvenc::DirectStereoNvenc nvenc_;
    std::vector<uint8_t> nal_buf_l_;
    std::vector<uint8_t> nal_buf_r_;
    int enc_sock_fd_ = -1;
    bool enc_sock_reconnected_ = false;
    std::chrono::steady_clock::time_point last_enc_sock_try_{};
    uint32_t enc_frame_index_ = 0;
    uint32_t last_idr_seq_ = 0;
    bool logged_sync_fd_mode_ = false;
    uint32_t sync_export_fail_log_count_ = 0;
    bool has_timeline_sem_ = false;
    uint32_t tl_fail_log_count_ = 0;
    uint32_t dp_writer_fail_log_count_ = 0;
    uint64_t swap_generation_ = 0;
    SteamVrSync steamvr_sync_;
    std::unordered_map<uint64_t, VkSemaphore> timeline_sems_;

    // PostPresent hold (only for vrcompositor-owned textures, released right after GPU read)
    uint64_t present_frame_ = 0;
    std::mutex read_mu_;
    std::condition_variable read_cv_;
    uint64_t last_queued_frame_ = 0;
    pico_nv12::FrameReadTracker read_tracker_;
    bool strict_read_hold_=false,nonblocking_encode_=false,early_timeline_dispatch_=false;
    std::atomic<uint32_t> early_timeline_dispatches_{0},early_timeline_timeouts_{0};
    std::atomic<uint32_t> encode_backpressure_drops_{0};
    std::atomic<uint32_t> read_hold_timeouts_{0};
    bool hold_until_read_ = false;
    bool queued_this_present_ = false;

    // ALVR Linux Direct-Mode VSync grid & async EncodeWorker state
    std::atomic<int64_t> vsync_interval_ns_{11'111'111LL};
    std::atomic<bool> vsync_stop_{false};
    std::thread vsync_thread_;
    std::mutex vsync_mu_;
    std::chrono::steady_clock::time_point vsync_next_{};
    std::chrono::steady_clock::time_point vsync_last_tick_{};
    bool vsync_has_last_tick_ = false;
    uint64_t vsync_skipped_ = 0;

    // DP-VR hardware VBlank pacing & telemetry
    std::mutex dp_vblank_mu_;
    std::condition_variable dp_vblank_cv_;
    uint64_t dp_vblank_seq_ = 0;
    uint64_t dp_target_vblank_seq_ = 0;
    bool dp_present_pending_ = false;
    bool dp_has_hw_vblank_tp_ = false;
    std::chrono::steady_clock::time_point dp_last_hw_vblank_tp_{};
    int64_t dp_hw_vblank_period_ns_ = 11'118'600LL; // 89.939 Hz PICO Space Pro default
    static constexpr size_t kLeadHist = 180;  // 2 s at 90 Hz
    static constexpr int64_t kLeadStartUs = 5000;
    std::atomic<int64_t> dp_lead_us_{kLeadStartUs};
    std::array<int64_t, kLeadHist> lead_hist_{};
    size_t lead_hist_n_ = 0;
    uint32_t lead_ok_frames_ = 0;
    uint64_t dp_async_frame_ = 0;
    std::chrono::steady_clock::time_point dp_async_present_tp_{};
    int64_t lead_min_margin_ = INT64_MAX;
    bool dp_has_prev_yaw_ = false;
    float dp_prev_yaw_sub_ = 0.0f;
    int64_t dp_prev_pose_ts_ns_ = 0;
    bool dp_motion_log_armed_ = false;
    uint32_t dp_motion_log_count_ = 0;
    std::atomic<uint64_t> dp_hw_vblank_count_{0};
    std::atomic<uint64_t> dp_pose_rx_count_{0};
    bool dp_stat_init_ = false;
    std::chrono::steady_clock::time_point dp_stat_window_start_{};
    uint64_t dp_stat_vb_start_ = 0;
    uint64_t dp_stat_pose_start_ = 0;
    uint32_t dp_stat_frames_ = 0;
    int64_t dp_stat_tl_sum_ = 0;
    int64_t dp_stat_acq_sum_ = 0;
    int64_t dp_stat_sub_sum_ = 0;
    int64_t dp_stat_pres_sum_ = 0;
    int64_t dp_stat_fence_sum_ = 0;
    uint32_t dp_stat_layers_max_ = 0;

    std::thread encode_thread_;
    std::mutex job_mu_;
    pico_nv12::FramePublication publication_;
    std::condition_variable job_cv_;
    EncodeJob pending_job_{};
    bool job_pending_ = false;
    std::atomic<bool> worker_stop_{false};

    VkBuffer staging_buf_ = VK_NULL_HANDLE;
    VkDeviceMemory staging_mem_ = VK_NULL_HANDLE;
    void* staging_mapped_ = nullptr;
    size_t staging_size_ = 0;

    bool has_dmabuf_ext_ = false;
    int dmabuf_sock_ = -1;
    bool dmabuf_vk_unsupported_ = false;
    bool dmabuf_rejected_ = false;
    bool dmabuf_sent_init_ = false;
    std::atomic<bool> dmabuf_reset_pending_{false};
    std::chrono::steady_clock::time_point dmabuf_last_connect_try_{};
    VkImage dmabuf_imgs_[kDmabufSlots]{VK_NULL_HANDLE, VK_NULL_HANDLE};
    VkBuffer dmabuf_nv12_bufs_[kDmabufSlots]{VK_NULL_HANDLE, VK_NULL_HANDLE};
    VkDeviceMemory dmabuf_mems_[kDmabufSlots]{VK_NULL_HANDLE, VK_NULL_HANDLE};
    VkSemaphore dmabuf_sync_sems_[kDmabufSlots]{VK_NULL_HANDLE, VK_NULL_HANDLE};
    VkFence dmabuf_fences_[kDmabufSlots]{VK_NULL_HANDLE, VK_NULL_HANDLE};
    VkCommandBuffer dmabuf_cmd_bufs_[kDmabufSlots]{VK_NULL_HANDLE, VK_NULL_HANDLE};
    bool dmabuf_fence_inflight_[kDmabufSlots]{false, false};
    bool dmabuf_nv12_owned_[kDmabufSlots]{false, false};
    int dmabuf_fds_[kDmabufSlots]{-1, -1};
    uint32_t dmabuf_strides_[kDmabufSlots]{0, 0};
    uint32_t dmabuf_sizes_[kDmabufSlots]{0, 0};
    uint32_t dmabuf_w_ = 0, dmabuf_h_ = 0, dmabuf_fourcc_ = 0, dmabuf_flags_ = 0, dmabuf_gen_ = 0;
    VkFormat dmabuf_vk_fmt_ = VK_FORMAT_UNDEFINED;
    bool dmabuf_slot_busy_[kDmabufSlots]{false, false};
    uint32_t dmabuf_next_slot_ = 0;
    uint32_t dmabuf_frame_index_ = 0;

    int shm_fd_ = -1;
    uint8_t* shm_ptr_ = nullptr;
    std::atomic<uint32_t> target_eye_w_{0};
    std::atomic<uint32_t> target_eye_h_{0};

    std::mutex dp_meta_mu_;
    uint32_t dp_mode_ = 0;
    uint32_t dp_rotation_ = 0;
    uint32_t dp_frame_index_ = 0;
    uint32_t enc_codec_ = 0;
    uint32_t enc_bitrate_kbps_ = 75000;
    uint32_t enc_fps_ = 90;
    uint32_t enc_force_idr_seq_ = 0;
    std::atomic<uint32_t> dp_relink_seq_{0};
    bool dp_relink_seq_seen_ = false;  // bridge thread only
    std::atomic<bool> dp_relink_pending_{false};
    uint32_t enc_aadt_mode_ = 0;  // guarded by dp_meta_mu_
    float cur_pose_rot_[4] = {0.0f, 0.0f, 0.0f, 1.0f};
    float cur_pose_pos_[3] = {0.0f, 1.6f, 0.0f};
    float cur_pose_ang_vel_[3] = {0.0f, 0.0f, 0.0f};
    int64_t cur_pose_ts_ns_ = 0;
    int64_t last_ring_ts_ns_ = 0;
    static constexpr uint32_t kPoseRingSize = 360;
    PoseHistoryEntry pose_ring_[kPoseRingSize]{};
    uint32_t pose_ring_head_ = 0;
    pico_dp::DpEyeMetadata dp_meta_left_{};
    // Streaming ET-AADT gaze last sent per eye (deadband, see HoldStreamGaze).
    float stream_gaze_hold_l_[2] = {0.5f, 0.5f};
    float stream_gaze_hold_r_[2] = {0.5f, 0.5f};
    std::atomic<uint32_t> stream_gaze_moves_{0};
    pico_dp::DpEyeMetadata dp_meta_right_{};
    pico_dp::LinuxDpDirectOutput dp_out_;

    std::unordered_map<vr::SharedTextureHandle_t, ImportedTex> textures_;
    std::vector<SwapSet> swap_sets_;
    // SubmitLayer has always accepted at most eight submissions per Present.
    static constexpr uint32_t kMaxSubmittedLayers = 8;
    std::array<SubmittedLayer, kMaxSubmittedLayers> submitted_layers_{};
    uint32_t submitted_layer_count_ = 0;
    uint32_t last_submitted_count_=UINT32_MAX,last_valid_count_=UINT32_MAX,last_missing_count_=UINT32_MAX;
    bool last_comp_owned_=false;
    std::chrono::steady_clock::time_point last_layer_log_{};

    // Vulkan function pointers
    PFN_vkDestroyInstance pfn_destroy_instance_ = nullptr;
    PFN_vkEnumeratePhysicalDevices pfn_enum_phys_ = nullptr;
    PFN_vkGetPhysicalDeviceProperties pfn_get_phys_props_ = nullptr;
    PFN_vkGetPhysicalDeviceProperties2 pfn_get_phys_props2_ = nullptr;
    PFN_vkGetPhysicalDeviceFeatures2 pfn_get_phys_feats2_ = nullptr;
    PFN_vkGetPhysicalDeviceMemoryProperties pfn_get_mem_props_ = nullptr;
    PFN_vkGetPhysicalDeviceQueueFamilyProperties pfn_get_qf_props_ = nullptr;
    PFN_vkCreateDevice pfn_create_device_ = nullptr;
    PFN_vkGetDeviceProcAddr pfn_get_dev_proc_ = nullptr;
    PFN_vkDestroyDevice pfn_destroy_device_ = nullptr;
    PFN_vkDeviceWaitIdle pfn_dev_wait_idle_ = nullptr;
    PFN_vkGetDeviceQueue pfn_get_dev_queue_ = nullptr;
    PFN_vkCreateImage pfn_create_image_ = nullptr;
    PFN_vkDestroyImage pfn_destroy_image_ = nullptr;
    PFN_vkGetImageMemoryRequirements pfn_get_img_mem_reqs_ = nullptr;
    PFN_vkBindImageMemory pfn_bind_img_mem_ = nullptr;
    PFN_vkCreateBuffer pfn_create_buf_ = nullptr;
    PFN_vkDestroyBuffer pfn_destroy_buf_ = nullptr;
    PFN_vkGetBufferMemoryRequirements pfn_get_buf_mem_reqs_ = nullptr;
    PFN_vkBindBufferMemory pfn_bind_buf_mem_ = nullptr;
    PFN_vkAllocateMemory pfn_alloc_mem_ = nullptr;
    PFN_vkFreeMemory pfn_free_mem_ = nullptr;
    PFN_vkMapMemory pfn_map_mem_ = nullptr;
    PFN_vkUnmapMemory pfn_unmap_mem_ = nullptr;
    PFN_vkCreateCommandPool pfn_create_cmd_pool_ = nullptr;
    PFN_vkDestroyCommandPool pfn_destroy_cmd_pool_ = nullptr;
    PFN_vkAllocateCommandBuffers pfn_alloc_cmd_buf_ = nullptr;
    PFN_vkResetCommandBuffer pfn_reset_cmd_buf_ = nullptr;
    PFN_vkBeginCommandBuffer pfn_begin_cmd_buf_ = nullptr;
    PFN_vkEndCommandBuffer pfn_end_cmd_buf_ = nullptr;
    PFN_vkCmdPipelineBarrier pfn_cmd_barrier_ = nullptr;
    PFN_vkCmdBlitImage pfn_cmd_blit_img_ = nullptr;
    PFN_vkCmdCopyImage pfn_cmd_copy_img_ = nullptr;
    PFN_vkCmdCopyImageToBuffer pfn_cmd_copy_img_to_buf_ = nullptr;
    PFN_vkGetImageSubresourceLayout pfn_get_img_subres_layout_ = nullptr;
    PFN_vkCreateFence pfn_create_fence_ = nullptr;
    PFN_vkDestroyFence pfn_destroy_fence_ = nullptr;
    PFN_vkResetFences pfn_reset_fences_ = nullptr;
    PFN_vkWaitForFences pfn_wait_fences_ = nullptr;
    PFN_vkQueueSubmit pfn_queue_submit_ = nullptr;
    PFN_vkCreateQueryPool pfn_create_query_pool_=nullptr;
    PFN_vkDestroyQueryPool pfn_destroy_query_pool_=nullptr;
    PFN_vkCmdResetQueryPool pfn_reset_query_pool_cmd_=nullptr;
    PFN_vkCmdWriteTimestamp pfn_write_timestamp_=nullptr;
    PFN_vkGetQueryPoolResults pfn_get_query_results_=nullptr;
    PFN_vkCreateImageView pfn_create_img_view_ = nullptr;
    PFN_vkDestroyImageView pfn_destroy_img_view_ = nullptr;
    PFN_vkCreateSampler pfn_create_sampler_ = nullptr;
    PFN_vkDestroySampler pfn_destroy_sampler_ = nullptr;
    PFN_vkCreateShaderModule pfn_create_shader_ = nullptr;
    PFN_vkDestroyShaderModule pfn_destroy_shader_ = nullptr;
    PFN_vkCreateRenderPass pfn_create_rp_ = nullptr;
    PFN_vkDestroyRenderPass pfn_destroy_rp_ = nullptr;
    PFN_vkCreateFramebuffer pfn_create_fb_ = nullptr;
    PFN_vkDestroyFramebuffer pfn_destroy_fb_ = nullptr;
    PFN_vkCreateDescriptorSetLayout pfn_create_dsl_ = nullptr;
    PFN_vkDestroyDescriptorSetLayout pfn_destroy_dsl_ = nullptr;
    PFN_vkCreateDescriptorPool pfn_create_desc_pool_ = nullptr;
    PFN_vkDestroyDescriptorPool pfn_destroy_desc_pool_ = nullptr;
    PFN_vkAllocateDescriptorSets pfn_alloc_desc_ = nullptr;
    PFN_vkUpdateDescriptorSets pfn_update_desc_ = nullptr;
    PFN_vkCreatePipelineLayout pfn_create_pipe_layout_ = nullptr;
    PFN_vkDestroyPipelineLayout pfn_destroy_pipe_layout_ = nullptr;
    PFN_vkCreateGraphicsPipelines pfn_create_gfx_pipes_ = nullptr;
    PFN_vkCreatePipelineCache pfn_create_pipeline_cache_=nullptr;
    PFN_vkDestroyPipelineCache pfn_destroy_pipeline_cache_=nullptr;
    PFN_vkGetPipelineCacheData pfn_get_pipeline_cache_=nullptr;
    PFN_vkCreateComputePipelines pfn_create_compute_pipes_ = nullptr;
    PFN_vkCmdDispatch pfn_cmd_dispatch_ = nullptr;
    PFN_vkDestroyPipeline pfn_destroy_pipe_ = nullptr;
    PFN_vkCmdBeginRenderPass pfn_cmd_begin_rp_ = nullptr;
    PFN_vkCmdEndRenderPass pfn_cmd_end_rp_ = nullptr;
    PFN_vkCmdBindPipeline pfn_cmd_bind_pipe_ = nullptr;
    PFN_vkCmdBindDescriptorSets pfn_cmd_bind_desc_ = nullptr;
    PFN_vkCmdPushConstants pfn_cmd_push_const_ = nullptr;
    PFN_vkCmdSetViewport pfn_cmd_set_vp_ = nullptr;
    PFN_vkCmdSetScissor pfn_cmd_set_sc_ = nullptr;
    PFN_vkCmdDraw pfn_cmd_draw_ = nullptr;
    PFN_vkGetMemoryFdKHR pfn_get_mem_fd_ = nullptr;
    PFN_vkCreateSemaphore pfn_create_sem_ = nullptr;
    PFN_vkDestroySemaphore pfn_destroy_sem_ = nullptr;
    PFN_vkWaitSemaphores pfn_wait_sems_ = nullptr;
    PFN_vkImportSemaphoreFdKHR pfn_import_sem_fd_ = nullptr;
    PFN_vkGetSemaphoreFdKHR pfn_get_sem_fd_=nullptr;
};

