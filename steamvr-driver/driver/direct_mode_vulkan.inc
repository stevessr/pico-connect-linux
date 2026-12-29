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
            if (vsync_interval_ns_.load(std::memory_order_relaxed) != iv_ns) {
                vsync_interval_ns_.store(iv_ns, std::memory_order_relaxed);
            }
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

    void SetBridgeState(uint32_t dp_mode, uint32_t dp_rotation,
                        const pico_dp::DpEyeMetadata& left_meta,
                        const pico_dp::DpEyeMetadata& right_meta,
                        uint32_t enc_codec, uint32_t enc_bitrate_kbps, uint32_t fps,
                        uint32_t force_idr_seq, const float hmd_rot[4],
                        const float hmd_pos[3], const float hmd_ang_vel[3],
                        int64_t pose_ts_ns, uint32_t aadt_mode = 0);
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
        vr::IVRDriverDirectModeComponent::SwapTextureSet_t* pOut);

    bool WaitSwapTextureReadsLocked() {
        if (!RetireCaptureFenceLocked(UINT64_MAX)) return false;
        for (uint32_t s = 0; s < kDmabufSlots; ++s) {
            if (dmabuf_fence_inflight_[s]) {
                if (!device_ || !dmabuf_fences_[s] || !pfn_wait_fences_) return false;
                if (pfn_wait_fences_(device_, 1, &dmabuf_fences_[s], VK_TRUE, 200'000'000ULL) != VK_SUCCESS) {
                    return false;
                }
                dmabuf_fence_inflight_[s] = false;
            }
        }
        if (dp_out_.WaitAsyncRendersIdle(std::chrono::steady_clock::now() + std::chrono::milliseconds(500))) {
            return true;
        }
        // The KMS path owns its own fences. Never free textures referenced by them.
        return device_ && pfn_dev_wait_idle_ && pfn_dev_wait_idle_(device_) == VK_SUCCESS;
    }

    void DestroySwapTextureSet(vr::SharedTextureHandle_t h);

    void DestroyAllSwapTextureSets(uint32_t pid);

    void GetNextSwapTextureSetIndex(vr::SharedTextureHandle_t handles[2], uint32_t (*pIndices)[2]);

    void SubmitLayer(const vr::IVRDriverDirectModeComponent::SubmitLayerPerEye_t (&perEye)[2]);

    void Present();

    void PostPresent(uint32_t throttle_frames);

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
        float eye01_diff = 0.0f;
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

    struct AsyncEncodeMeta {
        uint64_t frame = 0;
        float pose_rot[4]{0, 0, 0, 1};
        float pose_pos[3]{};
        int64_t pose_ts_ns = 0;
        std::chrono::steady_clock::time_point enqueue_tp{};
        static AsyncEncodeMeta FromJob(const EncodeJob& j) {
            AsyncEncodeMeta m{};
            m.frame = j.frame;
            std::memcpy(m.pose_rot, j.pose_rot, sizeof(m.pose_rot));
            std::memcpy(m.pose_pos, j.pose_pos, sizeof(m.pose_pos));
            m.pose_ts_ns = j.pose_ts_ns;
            m.enqueue_tp = j.enqueue_tp;
            return m;
        }
    };

    void CollectCaptureProfileLocked(const pico_nv12::AxisKey* axis_pending,const bool* axis_generated,
                                    bool use_fused,bool tuning,bool adapt_frame,unsigned variant_mask,
                                    bool sample_ts);

    struct DeferredCaptureProfile {
        pico_nv12::AxisKey axis[2]{};
        bool generated[2]{};
        bool tuning=false,adapt=false,sample_ts=false;
        unsigned mask=1;
        std::chrono::steady_clock::time_point submitted{};
    };

    bool RetireCaptureFenceLocked(uint64_t timeout);

    void MarkRead(uint64_t frame) {
        if (frame == 0) return;
        {
            std::lock_guard<std::mutex> rlk(read_mu_);
            read_tracker_.Retire(frame);
        }
        read_cv_.notify_all();
    }

    // Import (once) SteamVR's OPAQUE_FD timeline semaphore for GPU- or CPU-side waits.
    VkSemaphore ImportTimelineLocked(uint64_t sem_handle);

    // Host timeline waits can run concurrently with the capture fence wait.
    // The caller must retain the semaphore and device until this call returns.
    bool WaitEncodeTimeline(VkSemaphore sem,uint64_t value,uint64_t timeout) const;

    void CollectWriterTimelinePair(const SubmittedLayer& layer, WriterTimelineBatch& targets);

    VulkanWriterTimelineBatch ImportWriterTimelineTargetsLocked(const WriterTimelineBatch& targets);

    TimelineWaitResult WaitWriterTimelinesLocked(
        const WriterTimelineBatch& targets, std::chrono::steady_clock::time_point deadline);

    TimelineWaitResult WaitImportedWritersLocked(
        const VulkanWriterTimelineBatch& imported, std::chrono::steady_clock::time_point deadline);

    void DestroyTimelineSemLocked(uint64_t sem_handle);

    void DestroyAllTimelineSemsLocked();

    std::chrono::nanoseconds GetVsyncInterval() const {
        int64_t ns = vsync_interval_ns_.load(std::memory_order_relaxed);
        if (ns < 5'000'000LL || ns > 40'000'000LL) {
            ns = 11'111'111LL; // 90 Hz default
        }
        return std::chrono::nanoseconds(ns);
    }

    void StartBackgroundThreads();

    void StopBackgroundThreads();

    // Destroy holds enc_mu_ -> present_mu_ before taking the job leaf lock.
    void AdvanceSwapEpochAndDrainLocked();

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
    void UpdateAdaptiveLead(std::chrono::steady_clock::time_point done);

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
    void UpdateAdaptiveLeadAsync();

    void VsyncAnnouncerLoop();

    void EncodeWorkerLoop();

    bool ProcessEncodeJobLocked(const EncodeJob& job, int64_t* out_aadt_us, int64_t* out_nvenc_us,
                                const VulkanWriterTimelineBatch* writer_waits = nullptr);
    bool InitLocked();

    void ShutdownLocked();

    void OpenShm();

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
                                   VkFormat fmt, uint32_t pid, ImportedTex* out);

    void DestroySingleTextureLocked(vr::SharedTextureHandle_t h);

    void DestroyAllTexturesLocked();

    void InvalidateFusedDescriptorsLocked() {
        for (auto& slot : fused_desc_cache_)
            for (auto& eye_cache : slot) eye_cache.InvalidateKeys();
    }

    void InvalidateAadtDescriptorsLocked() {
        for (auto& slot : aadt_desc_cache_)
            for (auto& layer_cache : slot) layer_cache.InvalidateKeys();
    }

    void EnsurePipelineCacheLocked();

    void SavePipelineCacheLocked();

    void LoadTileCacheLocked();

    VkPipeline SelectFusedPipelineLocked(uint32_t layers,uint32_t mode) const;

    VkPipeline SelectFusedVariantLocked(uint32_t mode,unsigned variant) const;

    unsigned FusedVariantMaskLocked(uint32_t mode) const;

    void DestroyFusedNv12Locked();

    bool EnsureFusedNv12PipelineLocked();

    bool EnsureStreamAadtPipelineLocked();

    VkImageView GetOrCreateStreamEyeViewLocked(VkImage img, VkFormat fmt);

    void DestroyStreamEyeViewLocked(VkImage img);

    void DestroyStreamAadtLocked();

    bool EnsureResolveImageLocked(uint32_t w, uint32_t h);

    void DestroyResolveImageLocked();

    bool EnsureStagingLocked(size_t bytes);

    void DestroyStagingLocked();

    void CloseDmabufSocketLocked();

    void DestroyDmabufExportLocked();

    uint32_t FindDmabufMemoryType(uint32_t type_bits) const;

    void EnsureDmabufSyncObjectsLocked();

    bool EnsureDmabufNv12ExportLocked(uint32_t eye_w, uint32_t eye_h);

    bool TryConnectDmabufSocketLocked();

    bool DrainDmabufAcksLocked();

    bool EnsureDmabufExportLocked(uint32_t w, uint32_t h, bool is_bgra);

    bool SendDmabufInitLocked();

    bool IsEncodeJobStale(const EncodeJob& job) const;
    bool IsEncodeMetaStale(const AsyncEncodeMeta& meta) const;

    enum class EncodeFrameResult { Skipped, Encoded, Failed };

    EncodeFrameResult RunEncodedFrame(const AsyncEncodeMeta& meta,uint32_t eye_w,uint32_t eye_h,
                         uint32_t cur_enc_codec,uint32_t cur_idr_seq,
                         const float used_gaze_l[2],const float used_gaze_r[2],
                         int64_t cap_ns,int64_t vk_aadt_us,unsigned encode_slot,int64_t* out_nvenc_us,
                         uint64_t ready_value);

    EncodeFrameResult RunEncodedFrameImpl(const AsyncEncodeMeta& meta,uint32_t eye_w,uint32_t eye_h,
                         uint32_t cur_enc_codec,uint32_t cur_idr_seq,
                         const float used_gaze_l[2],const float used_gaze_r[2],
                         int64_t cap_ns,int64_t vk_aadt_us,unsigned encode_slot,int64_t* out_nvenc_us);

    bool DrainAsyncNvencLocked();

    bool TryEnableAsyncNvencLocked(uint64_t bytes);

    bool EnsureNvencExportLocked(uint32_t eye_w, uint32_t eye_h, uint32_t fps,
                                 uint32_t codec, uint32_t bitrate_kbps, uint32_t nv12_pitch = 0);

    void TryEnableEncodeTimelineLocked(unsigned count);

    void DestroyNvencExportLocked();

    void CloseEncodedSockLocked();

    bool EnsureEncodedSockLocked();

    bool SendEncodedStereoLocked(uint32_t frame_index,uint32_t codec,uint32_t width,uint32_t height,
                                 bool idr_l,bool idr_r,const float rot[4],const float pos[3],
                                 const float gaze_l[2],const float gaze_r[2],int64_t pose_ts_ns,
                                 int64_t cap_ts_ns,int64_t enc_start_ms,int64_t enc_finish_ms,
                                 std::span<const uint8_t> left,std::span<const uint8_t> right);

    template <typename T>
    void LoadInst(T& fn, const char* name) {
        fn = reinterpret_cast<T>(pfn_get_inst_(instance_, name));
    }
    template <typename T>
    void LoadDev(T& fn, const char* name) {
        fn = reinterpret_cast<T>(pfn_get_dev_proc_(device_, name));
    }

    void LoadInstanceProcs();

    void LoadDeviceProcs();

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
    uint32_t ts_frame_counter_=0;
    uint32_t timestamp_bits_=0;
    double timestamp_period_ns_=0;
    uint64_t gpu_us_sum_=0,gpu_samples_=0,fused_gpu_us_sum_=0,fused_gpu_samples_=0;
    std::atomic<uint64_t> socket_us_sum_{0},socket_samples_{0};
    std::atomic<uint64_t> bytes_l_sum_{0},bytes_r_sum_{0};
    std::atomic<uint32_t> bytes_l_max_{0},bytes_r_max_{0},idr_l_cnt_{0},idr_r_cnt_{0};
    std::atomic<uint32_t> eye01_max_milli_{0};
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
    static constexpr size_t kAadtDescPoolEntries = 4;
    struct AadtDescKey {
        VkImageView view_l = VK_NULL_HANDLE;
        VkImageView view_r = VK_NULL_HANDLE;
        bool operator==(const AadtDescKey&) const = default;
    };
    VkDescriptorPool aadt_desc_pool_ = VK_NULL_HANDLE;
    VkDescriptorSet aadt_dsets_[2][kMaxStreamLayers][kAadtDescPoolEntries][2]{};
    pico_nv12::DescriptorLruCache<AadtDescKey, kAadtDescPoolEntries> aadt_desc_cache_[2][kMaxStreamLayers]{};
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
    static constexpr size_t kFusedDescPoolEntries = 6;
    struct FusedDescKey {
        std::array<VkImageView, kFusedNv12Layers> views{};
        VkBuffer buffer = VK_NULL_HANDLE;
        bool operator==(const FusedDescKey&) const = default;
    };
    VkDescriptorPool fused_pool_ = VK_NULL_HANDLE;
    VkDescriptorSet fused_sets_[2][2][kFusedDescPoolEntries]{};
    pico_nv12::DescriptorLruCache<FusedDescKey, kFusedDescPoolEntries> fused_desc_cache_[2][2]{};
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

#include "direct_mode_vulkan/init_shutdown.inc"
#include "direct_mode_vulkan/sync_timeline.inc"
#include "direct_mode_vulkan/present.inc"
#include "direct_mode_vulkan/encode_worker.inc"
#include "direct_mode_vulkan/aadt_pipeline.inc"
#include "direct_mode_vulkan/dmabuf_export.inc"
#include "direct_mode_vulkan/nvenc_export.inc"
