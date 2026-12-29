// Included inside namespace pico_dp in dp_direct_output.h.

class LinuxDpDirectOutput {
public:
    ~LinuxDpDirectOutput() { StopKmsAsync(); }
    static constexpr uint32_t kMaxDpLayers = 8;
    // Per-scanout-buffer descriptor/UBO slots (async KMS present keeps up to this many frames in flight).
    static constexpr uint32_t kMaxKmsBufs = 4;
    static constexpr size_t kDpDescPoolEntries = 6;

    struct DpEyeLayerInput {
        VkImage left_img = VK_NULL_HANDLE;
        VkFormat left_fmt = VK_FORMAT_UNDEFINED;
        vr::VRTextureBounds_t left_bounds{0.0f, 0.0f, 1.0f, 1.0f};
        VkImage right_img = VK_NULL_HANDLE;
        VkFormat right_fmt = VK_FORMAT_UNDEFINED;
        vr::VRTextureBounds_t right_bounds{0.0f, 0.0f, 1.0f, 1.0f};
    };

    enum class PresentSubmission { None, CallerFence, BufferFence };

    struct PresentTimings {
        // Set immediately after a successful submit, even if presentation later fails.
        PresentSubmission submission = PresentSubmission::None;
        int64_t acq_us = 0;
        int64_t sub_us = 0;
        int64_t pres_us = 0;
        uint32_t img_idx = 0;
    };

    bool IsActive() const { return active_.load(std::memory_order_acquire); }

    // DP output state reported to the GUI (`BridgeDpStatusPacket`).
    enum : uint32_t {
        kStatusIdle = 0,       // not driving the PICO DP output
        kStatusNoLease = 1,    // waiting for KWin to offer the connector
        kStatusNoVrMode = 2,   // leased, but the connector lacks the DP-VR mode (HMD desktop EDID)
        kStatusScanout = 3,    // DP-VR mode set, frames on screen
    };
    uint32_t Status() const { return status_.load(std::memory_order_acquire); }
    // Full modesets so far; the GUI uses it to tell whether the link came up after the HMD switched.
    uint32_t Modesets() const { return modesets_.load(std::memory_order_acquire); }
    void MarkIdle() { status_.store(kStatusIdle, std::memory_order_release); }

    // Turn the output off and give the lease back; EnsureActive() leases it again 1.5 s later and
    // does a full modeset. The HMD's DP-in only shows DP-VR frames after it saw the video start
    // following its own switch; the GUI restarts a running output right when it tells the HMD to
    // switch, and the dark gap lets the HMD finish switching before the link comes back.
    void Relink();

    void SetForeignQueueSupported(bool v) { kms_foreign_ = v; }
    bool IsKmsScanout() const { return active_.load(std::memory_order_acquire) && kms_mode_; }
    bool IsKmsAsync() const { return IsKmsScanout() && kms_async_; }
    // Until the first modeset is done, PresentDirect() takes the synchronous path even in
    // async mode, so callers must not hand it timelines or skip the wait on their fence.
    bool CanSubmitKmsAsync() const { return IsKmsAsync() && kms_modeset_done_; }

    // Lead-control samples from landed async flips: `margin_us` = vblank time - GPU render done
    // (negative / `missed` when the frame slipped to a later vblank).
    struct LeadSample {
        int64_t margin_us = 0;
        bool missed = false;
    };
    // Wait (bounded) until the compositor may start its next frame after submitting `frame`: the
    // previous frame is on screen and `frame` itself is committed, so one frame can still render
    // while the app already works on the next one. Waiting for `frame` itself to land instead
    // serializes the app and the GPU: any frame a little longer than the lead then costs two whole
    // vblanks, and the rate sticks at half the refresh rate even after the load drops.
    // The price is that a hitch can leave a finished frame waiting in front of every vblank (+1
    // refresh of latency for good), so once that is seen, wait for `frame` itself one time.
    void WaitPipelineSlot(uint64_t frame, std::chrono::steady_clock::time_point deadline) {
        std::unique_lock<std::mutex> lk(kq_mu_);
        const bool drain = kq_late_run_ >= kStandingQueueFrames;
        if (drain) {
            kq_late_run_ = 0;
            ++kq_drains_;
        }
        kq_cv_.wait_until(lk, deadline, [this, frame, drain] {
            return kq_stop_ || kq_landed_frame_ >= frame || (!drain && kq_pending_.buf < 0);
        });
    }

    // Present -> on screen latency and queue counters since the last call.
    struct PacingStats {
        int64_t avg_latency_us = 0;
        uint64_t dropped = 0;
        uint64_t drains = 0;
    };
    PacingStats TakePacingStats() {
        std::lock_guard<std::mutex> lk(kq_mu_);
        PacingStats st;
        if (kq_latency_n_ > 0) st.avg_latency_us = kq_latency_sum_us_ / static_cast<int64_t>(kq_latency_n_);
        st.dropped = kq_dropped_ - kq_dropped_reported_;
        st.drains = kq_drains_ - kq_drains_reported_;
        kq_latency_sum_us_ = 0;
        kq_latency_n_ = 0;
        kq_dropped_reported_ = kq_dropped_;
        kq_drains_reported_ = kq_drains_;
        return st;
    }

    // Wait (bounded) until every async render submitted so far has finished on the GPU, so the
    // eye textures it sampled can be destroyed. True when idle (or no async present ran).
    bool WaitAsyncRendersIdle(std::chrono::steady_clock::time_point deadline) {
        if (!IsKmsAsync()) return true;
        std::unique_lock<std::mutex> lk(kq_mu_);
        return kq_cv_.wait_until(lk, deadline, [this] { return kq_watch_.empty() || kq_stop_; }) ||
               kq_watch_.empty();
    }

    bool PopLeadSample(LeadSample* out) {
        std::lock_guard<std::mutex> lk(kq_mu_);
        if (lead_samples_.empty()) return false;
        *out = lead_samples_.front();
        lead_samples_.erase(lead_samples_.begin());
        return true;
    }

    // KMS pacing: block until the page flip queued by the last PresentDirect() has landed (the
    // frame is on screen). Pacing the compositor on *its own* flip keeps at most one frame in
    // flight; pacing on "any flip event" let a 2-deep queue persist (+1 frame of latency).
    std::chrono::steady_clock::time_point LastFlipTime() { return kms_.LastFlipTime(); }

    bool WaitPresentedFlip(uint64_t timeout_ns) {
        const uint64_t target = kms_flip_target_.load(std::memory_order_acquire);
        if (!IsKmsScanout() || target == 0) return false;
        return kms_.WaitFlipSeq(target, timeout_ns);
    }
    uint32_t SwapWidth() const { return swap_w_; }
    uint32_t SwapHeight() const { return swap_h_; }
    uint32_t SwapImageCount() const { return static_cast<uint32_t>(swap_images_.size()); }
    bool HasHardwareVBlank() const {
        return active_.load(std::memory_order_acquire) &&
               first_present_done_.load(std::memory_order_acquire) &&
               vblank_enabled_.load(std::memory_order_acquire) &&
               !vblank_closing_.load(std::memory_order_acquire);
    }

    // Wait for the next DisplayPort hardware VBlank (`VK_DISPLAY_EVENT_TYPE_FIRST_PIXEL_OUT_EXT`)
    // via `VK_EXT_display_control`. Thread-safe against `Shutdown()`.
    bool WaitForVBlank(uint64_t timeout_ns = 25'000'000ULL);

    void BindVulkan(
        VkInstance instance,
        VkPhysicalDevice phys,
        VkDevice device,
        VkQueue queue,
        uint32_t queue_family,
        const VkPhysicalDeviceMemoryProperties& mem_props,
        PFN_vkGetInstanceProcAddr pfn_get_inst,
        PFN_vkGetDeviceProcAddr pfn_get_dev);

    // Attempt to acquire PICO DP headset display & build the zero-copy Vulkan swapchain + shaders.
    // Throttled to once every 2 seconds if no DP headset is plugged in yet.
    bool EnsureActive();

    void NotifyImportedImageDestroyed(VkImage img) {
        auto it = eye_views_.find(img);
        if (it != eye_views_.end()) {
            const VkImageView view = it->second;
            for (uint32_t s = 0; s < kMaxKmsBufs; ++s) {
                for (uint32_t l = 0; l < kMaxDpLayers; ++l) {
                    pack_desc_cache_l_[s][l].InvalidateKeys();
                    pack_desc_cache_r_[s][l].InvalidateKeys();
                }
            }
            if (device_ && pfn_destroy_img_view_) {
                pfn_destroy_img_view_(device_, view, nullptr);
            }
            eye_views_.erase(it);
        }
    }

    void Shutdown();

    // Record and submit zero-copy GPU DP-VR frame:
    //   1. Pack Left + Right eye VkImages -> (0..swap_w/2, 2..swap_h-2) and (swap_w/2..swap_w, 2..swap_h-2)
    //      (Layer 0 opaque + Layers 1..N-1 alpha-blended SteamVR overlays/Dashboard)
    //   2. Encode 457-bit metadata -> row 0 (row 1 guard) and row swap_h-1 (row swap_h-2 guard)
    //   3. Present directly to DisplayPort HMD swapchain.
    // `wait_sems`/`wait_vals`: SteamVR's per-texture timeline semaphores. With KMS scanout they make
    // the present fully asynchronous: the GPU waits for them, the display waits for our render via
    // an IN_FENCE_FD sync_file, and this call returns right after vkQueueSubmit (no CPU waits).
    bool PresentDirect(
        VkCommandBuffer cmd_buf_in,
        VkFence fence_in,
        const DpEyeLayerInput* layers,
        uint32_t layer_count,
        const DpEyeMetadata& meta_left,
        const DpEyeMetadata& meta_right,
        int32_t dp_mode,
        int32_t dp_rotation,
        PresentTimings* out_timings = nullptr,
        const VkSemaphore* wait_sems = nullptr,
        const uint64_t* wait_vals = nullptr,
        uint32_t wait_cnt = 0);

private:
    static constexpr VkDeviceSize kUboSlotStride = 256;
    struct KmsBuf {
        VkImage img = VK_NULL_HANDLE;
        VkDeviceMemory mem = VK_NULL_HANDLE;
        // Linear-copy mode: `img` is a private render target, `lbuf` the exported scanout buffer.
        VkBuffer lbuf = VK_NULL_HANDLE;
        VkDeviceMemory lmem = VK_NULL_HANDLE;
        uint32_t pitch = 0;
        // Async present: per-buffer command buffer, fence, and SYNC_FD-exportable "render done".
        VkCommandBuffer cmd = VK_NULL_HANDLE;
        VkFence fence = VK_NULL_HANDLE;
        VkSemaphore done_sem = VK_NULL_HANDLE;
        bool watch_pending = false;                       // GPU-done watcher still owns `fence`
        std::chrono::steady_clock::time_point gpu_done{}; // when this buffer's render finished
        int dmabuf_fd = -1;
        uint32_t fb_id = 0;
        uint32_t gem_handle = 0;
    };

    template <typename T>
    void LoadInst(T& fn, const char* name) {
        fn = pfn_get_inst_ ? reinterpret_cast<T>(pfn_get_inst_(instance_, name)) : nullptr;
    }
    template <typename T>
    void LoadDev(T& fn, const char* name) {
        fn = pfn_get_dev_ ? reinterpret_cast<T>(pfn_get_dev_(device_, name)) : nullptr;
    }

    void LoadProcs();

    bool HasRequiredProcs() const;

    uint32_t FindMemoryType(uint32_t type_bits, VkMemoryPropertyFlags flags) const {
        for (uint32_t i = 0; i < mem_props_.memoryTypeCount; ++i) {
            if ((type_bits & (1u << i)) &&
                (mem_props_.memoryTypes[i].propertyFlags & flags) == flags) {
                return i;
            }
        }
        return UINT32_MAX;
    }

    VkImageView GetOrCreateEyeView(VkImage img, VkFormat fmt);

    bool AcquireTargetDisplay(VkDisplayKHR& out_disp);

    bool InitOutput();

    // KMS scanout is the default; PICO_DP_VK_DISPLAY=1 or the `dp-vk-display` flag file selects
    // the old VK_KHR_display swapchain (which duplicates the left half on NVIDIA at 5176x2804).
    static bool UseKmsScanout();

    // Modifiers Vulkan can render to for `fmt` (single memory plane, color attachment).
    std::vector<uint64_t> VkRenderableModifiers(VkFormat fmt);

    // Private optimal render target + a linear DRM dumb buffer that KMS scans out (imported into
    // Vulkan as a VkBuffer and filled with vkCmdCopyImageToBuffer each frame).
    // On NVIDIA, dma-bufs *exported by Vulkan* (block-linear images or linear buffers alike)
    // scanned out unrelated VRAM after PRIME import into nvidia-drm: residue of other surfaces,
    // random per allocation (HMD showed flickering ghost images, bottom metadata invalid).
    // Memory allocated by nvidia-drm itself scans out correctly.
    bool CreateKmsLinearBuffer(VkFormat fmt, uint32_t fourcc, KmsBuf& kb);

    bool CreateKmsBuffer(VkFormat fmt, uint32_t fourcc, const std::vector<uint64_t>& mods, KmsBuf& kb);

    bool InitOutputKms(bool* lease_missing);

    // Wait for the render to finish (NVIDIA KMS has no implicit fencing), then modeset on the
    // first frame or queue a page flip (after the previous flip landed: 1 frame in flight).
    bool PresentKms(VkFence fence, uint32_t img_idx);

    // ---- Async KMS present ------------------------------------------------------------------
    bool InitKmsAsync();

    void StopKmsAsync();

    // Pick a buffer that is not on screen, not queued for a flip, and whose previous render has
    // finished. Steals the not-yet-committed pending frame's buffer instead of blocking. If the GPU
    // is so far behind that every buffer is still busy, drop this frame after a short wait: blocking
    // Present() makes vrcompositor hit "WaitForAcquire timed out" and stalls it even more.
    int AcquireKmsBuffer();

    void QueueKmsFlip(int buf, int sync_fd, uint64_t frame, std::chrono::steady_clock::time_point present_tp);

    // Records when each submitted render finishes (off the critical path: nothing waits on this
    // thread except buffer reuse, which happens frames later).
    void KmsWatchLoop();

    // Commits queued frames as non-blocking atomic flips with IN_FENCE_FD (one flip in flight),
    // and tracks which buffer is on screen.
    void KmsFlipLoop();

    // Render pass, framebuffers (over swap_images_), sampler, metadata UBO, descriptors and
    // pipelines shared by the VK_KHR_display swapchain path and the KMS scanout path.
    bool InitRenderResources(uint32_t sc_cnt, VkImageLayout final_layout);

    bool CreateFullscreenPipeline(const uint32_t* frag_spv, size_t frag_bytes,
                                  VkPipelineLayout layout, VkPipeline* out_pipe,
                                  bool enable_blend = false);

    VkInstance instance_ = VK_NULL_HANDLE;
    VkPhysicalDevice phys_ = VK_NULL_HANDLE;
    VkDevice device_ = VK_NULL_HANDLE;
    VkQueue queue_ = VK_NULL_HANDLE;
    uint32_t queue_family_ = 0;
    VkPhysicalDeviceMemoryProperties mem_props_{};
    PFN_vkGetInstanceProcAddr pfn_get_inst_ = nullptr;
    PFN_vkGetDeviceProcAddr pfn_get_dev_ = nullptr;

    std::atomic<bool> active_{false};
    std::atomic<bool> first_present_done_{false};
    std::atomic<bool> vblank_enabled_{false};
    std::atomic<bool> vblank_closing_{false};
    std::mutex vblank_mu_;
    VkDisplayKHR active_display_ = VK_NULL_HANDLE;
    uint32_t vblank_reg_fails_ = 0;
    bool vblank_wait_err_logged_ = false;
    bool has_tried_ = false;
    std::chrono::steady_clock::time_point last_try_{};

    WaylandLeaseResult lease_{};
    VkDisplayKHR acquired_display_ = VK_NULL_HANDLE;
    VkSurfaceKHR surface_ = VK_NULL_HANDLE;
    VkSwapchainKHR swapchain_ = VK_NULL_HANDLE;
    VkFormat swap_fmt_ = VK_FORMAT_R8G8B8A8_UNORM;
    VkFormat render_fmt_ = VK_FORMAT_R8G8B8A8_UNORM;
    uint32_t swap_w_ = 0;
    uint32_t swap_h_ = 0;
    std::vector<VkImage> swap_images_;
    std::vector<VkImageView> swap_views_;
    std::vector<VkFramebuffer> framebuffers_;

    VkRenderPass render_pass_ = VK_NULL_HANDLE;
    VkSampler sampler_ = VK_NULL_HANDLE;
    VkBuffer meta_ubo_buf_ = VK_NULL_HANDLE;
    VkDeviceMemory meta_ubo_mem_ = VK_NULL_HANDLE;
    void* meta_ubo_mapped_ = nullptr;

    VkDescriptorSetLayout pack_dsl_ = VK_NULL_HANDLE;
    VkDescriptorSetLayout meta_dsl_ = VK_NULL_HANDLE;
    VkDescriptorPool desc_pool_ = VK_NULL_HANDLE;
    VkDescriptorSet pack_desc_l_[kMaxKmsBufs][kMaxDpLayers][kDpDescPoolEntries]{};
    VkDescriptorSet pack_desc_r_[kMaxKmsBufs][kMaxDpLayers][kDpDescPoolEntries]{};
    pico_nv12::DescriptorLruCache<VkImageView, kDpDescPoolEntries> pack_desc_cache_l_[kMaxKmsBufs][kMaxDpLayers]{};
    pico_nv12::DescriptorLruCache<VkImageView, kDpDescPoolEntries> pack_desc_cache_r_[kMaxKmsBufs][kMaxDpLayers]{};
    VkDescriptorSet meta_desc_top_[kMaxKmsBufs]{};
    VkDescriptorSet meta_desc_bot_[kMaxKmsBufs]{};
    VkPipelineLayout pack_layout_ = VK_NULL_HANDLE;
    VkPipelineLayout meta_layout_ = VK_NULL_HANDLE;
    VkPipeline pack_pipe_ = VK_NULL_HANDLE;
    VkPipeline pack_blend_pipe_ = VK_NULL_HANDLE;
    VkPipeline meta_pipe_ = VK_NULL_HANDLE;

    VkSemaphore acquire_sem_ = VK_NULL_HANDLE;
    std::vector<VkSemaphore> render_done_sems_;

    // KMS scanout path (default): exportable dma-buf images flipped on the leased CRTC.
    bool kms_mode_ = false;
    bool kms_modeset_done_ = false;
    std::atomic<uint32_t> status_{kStatusIdle};
    std::atomic<uint32_t> modesets_{0};
    uint32_t kms_next_ = 0;
    uint32_t kms_flip_fails_ = 0;
    uint32_t kms_alloc_h_ = 0;
    bool kms_foreign_ = false;
    bool kms_linear_copy_ = false;
    struct KqPending {
        int buf = -1;
        int fd = -1;
        uint64_t frame = 0;
        std::chrono::steady_clock::time_point present_tp{};
    };
    bool kms_async_ = false;
    // Set by the flip thread when flips keep failing; handled on the present thread.
    std::atomic<bool> kms_lost_{false};
    // Minimum time between EnsureActive() attempts (shorter while waiting for the DRM lease).
    int64_t retry_ms_ = 2000;
    VkCommandPool kms_cmd_pool_ = VK_NULL_HANDLE;
    std::mutex kq_mu_;
    std::condition_variable kq_cv_;
    bool kq_stop_ = false;
    int kq_on_screen_ = -1;
    int kq_queued_ = -1;
    std::chrono::steady_clock::time_point kq_queued_present_{};
    uint64_t kq_queued_frame_ = 0;
    uint64_t kq_landed_frame_ = 0;
    KqPending kq_pending_;
    std::vector<int> kq_watch_;
    std::vector<LeadSample> lead_samples_;
    uint64_t kq_dropped_ = 0;
    uint64_t kq_dropped_reported_ = 0;
    // Consecutive landed frames that had been ready for more than a full refresh (see
    // WaitPipelineSlot). A few are normal while the frame time varies around the refresh period.
    static constexpr uint32_t kStandingQueueFrames = 3;
    uint32_t kq_late_run_ = 0;
    uint64_t kq_drains_ = 0;
    uint64_t kq_drains_reported_ = 0;
    int64_t kq_latency_sum_us_ = 0;
    uint64_t kq_latency_n_ = 0;
    uint64_t kq_busy_drops_ = 0;
    std::thread kq_flip_thread_;
    std::thread kq_watch_thread_;
    std::atomic<uint64_t> kms_flip_target_{0};
    uint64_t kms_flips_ = 0;
    std::vector<KmsBuf> kms_bufs_;
    DrmLeaseKms kms_;
    std::unordered_map<VkImage, VkImageView> eye_views_;

    // Vulkan procs
    PFN_vkGetPhysicalDeviceDisplayPropertiesKHR pfn_get_disp_props_ = nullptr;
    PFN_vkGetPhysicalDeviceDisplayPlanePropertiesKHR pfn_get_disp_planes_ = nullptr;
    PFN_vkGetDisplayPlaneSupportedDisplaysKHR pfn_get_plane_displays_ = nullptr;
    PFN_vkGetDisplayModePropertiesKHR pfn_get_disp_modes_ = nullptr;
    PFN_vkCreateDisplayModeKHR pfn_create_disp_mode_ = nullptr;
    PFN_vkCreateDisplayPlaneSurfaceKHR pfn_create_display_surf_ = nullptr;
    PFN_vkDestroySurfaceKHR pfn_destroy_surface_ = nullptr;
    PFN_vkGetPhysicalDeviceSurfaceSupportKHR pfn_get_surf_support_ = nullptr;
    PFN_vkGetPhysicalDeviceSurfaceCapabilitiesKHR pfn_get_surf_caps_ = nullptr;
    PFN_vkGetPhysicalDeviceSurfaceFormatsKHR pfn_get_surf_fmts_ = nullptr;
    PFN_vkGetPhysicalDeviceSurfacePresentModesKHR pfn_get_surf_present_ = nullptr;
    PFN_vkGetDrmDisplayEXT pfn_get_drm_display_ = nullptr;
    PFN_vkAcquireDrmDisplayEXT pfn_acquire_drm_display_ = nullptr;
    PFN_vkReleaseDisplayEXT pfn_release_display_ = nullptr;

    PFN_vkDeviceWaitIdle pfn_dev_wait_idle_ = nullptr;
    PFN_vkCreateSwapchainKHR pfn_create_swapchain_ = nullptr;
    PFN_vkDestroySwapchainKHR pfn_destroy_swapchain_ = nullptr;
    PFN_vkGetSwapchainImagesKHR pfn_get_swap_imgs_ = nullptr;
    PFN_vkAcquireNextImageKHR pfn_acquire_next_ = nullptr;
    PFN_vkQueuePresentKHR pfn_queue_present_ = nullptr;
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
    PFN_vkDestroyPipeline pfn_destroy_pipe_ = nullptr;
    PFN_vkCreateBuffer pfn_create_buf_ = nullptr;
    PFN_vkDestroyBuffer pfn_destroy_buf_ = nullptr;
    PFN_vkGetBufferMemoryRequirements pfn_get_buf_reqs_ = nullptr;
    PFN_vkAllocateMemory pfn_alloc_mem_ = nullptr;
    PFN_vkFreeMemory pfn_free_mem_ = nullptr;
    PFN_vkBindBufferMemory pfn_bind_buf_mem_ = nullptr;
    PFN_vkMapMemory pfn_map_mem_ = nullptr;
    PFN_vkUnmapMemory pfn_unmap_mem_ = nullptr;
    PFN_vkCreateSemaphore pfn_create_sem_ = nullptr;
    PFN_vkDestroySemaphore pfn_destroy_sem_ = nullptr;
    PFN_vkResetFences pfn_reset_fences_ = nullptr;
    PFN_vkResetCommandBuffer pfn_reset_cmd_buf_ = nullptr;
    PFN_vkBeginCommandBuffer pfn_begin_cmd_buf_ = nullptr;
    PFN_vkEndCommandBuffer pfn_end_cmd_buf_ = nullptr;
    PFN_vkCmdPipelineBarrier pfn_cmd_barrier_ = nullptr;
    PFN_vkCmdBeginRenderPass pfn_cmd_begin_rp_ = nullptr;
    PFN_vkCmdEndRenderPass pfn_cmd_end_rp_ = nullptr;
    PFN_vkCmdBindPipeline pfn_cmd_bind_pipe_ = nullptr;
    PFN_vkCmdBindDescriptorSets pfn_cmd_bind_desc_ = nullptr;
    PFN_vkCmdPushConstants pfn_cmd_push_const_ = nullptr;
    PFN_vkCmdSetViewport pfn_cmd_set_vp_ = nullptr;
    PFN_vkCmdSetScissor pfn_cmd_set_sc_ = nullptr;
    PFN_vkCmdDraw pfn_cmd_draw_ = nullptr;
    PFN_vkCmdClearAttachments pfn_cmd_clear_attachments_ = nullptr;
    PFN_vkQueueSubmit pfn_queue_submit_ = nullptr;
    PFN_vkRegisterDisplayEventEXT pfn_register_disp_event_ = nullptr;
    PFN_vkWaitForFences pfn_wait_fences_ = nullptr;
    PFN_vkDestroyFence pfn_destroy_fence_ = nullptr;
    PFN_vkGetPhysicalDeviceFormatProperties2 pfn_get_fmt_props2_ = nullptr;
    PFN_vkCreateImage pfn_create_image_ = nullptr;
    PFN_vkDestroyImage pfn_destroy_image_ = nullptr;
    PFN_vkGetImageMemoryRequirements pfn_get_img_reqs_ = nullptr;
    PFN_vkBindImageMemory pfn_bind_img_mem_ = nullptr;
    PFN_vkGetImageSubresourceLayout pfn_get_subres_layout_ = nullptr;
    PFN_vkGetImageDrmFormatModifierPropertiesEXT pfn_get_img_mod_props_ = nullptr;
    PFN_vkGetMemoryFdKHR pfn_get_mem_fd_ = nullptr;
    PFN_vkCmdCopyImageToBuffer pfn_cmd_copy_img_to_buf_ = nullptr;
    PFN_vkGetMemoryFdPropertiesKHR pfn_get_mem_fd_props_ = nullptr;
    PFN_vkGetSemaphoreFdKHR pfn_get_sem_fd_ = nullptr;
    PFN_vkCreateCommandPool pfn_create_cmd_pool_ = nullptr;
    PFN_vkDestroyCommandPool pfn_destroy_cmd_pool_ = nullptr;
    PFN_vkAllocateCommandBuffers pfn_alloc_cmd_bufs_ = nullptr;
    PFN_vkCreateFence pfn_create_fence_ = nullptr;
    PFN_vkGetFenceStatus pfn_get_fence_status_ = nullptr;
};

#include "direct_output/vulkan_init.inc"
#include "direct_output/swapchain_pack.inc"
#include "direct_output/drm_lease_submit.inc"
