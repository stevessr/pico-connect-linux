// Out-of-line LinuxDpDirectOutput DRM lease, KMS presentation, async flip loop, and VBlank methods.
// Included inside namespace pico_dp at the bottom of direct_output_impl.inc.

inline void LinuxDpDirectOutput::Relink() {
    if (!active_.load(std::memory_order_acquire)) {
        DpLog("[pico_dp] relink requested while the output is inactive; nothing to do\n");
        return;
    }
    DpLog("[pico_dp] relink: restarting the DP output\n");
    if (kms_mode_ && kms_modeset_done_) {
        StopKmsAsync();
        kms_.PowerOff();
    }
    Shutdown();
    status_.store(kStatusNoLease, std::memory_order_release);
    has_tried_ = true;
    last_try_ = std::chrono::steady_clock::now();
    retry_ms_ = 1500;
}

inline bool LinuxDpDirectOutput::WaitForVBlank(uint64_t timeout_ns) {
    if (!HasHardwareVBlank()) return false;
    std::lock_guard<std::mutex> lk(vblank_mu_);
    if (kms_mode_) {
        if (!active_.load(std::memory_order_acquire) ||
            vblank_closing_.load(std::memory_order_acquire)) {
            return false;
        }
        return kms_.WaitVBlank(timeout_ns);
    }
    if (!active_.load(std::memory_order_acquire) ||
        vblank_closing_.load(std::memory_order_acquire) ||
        !vblank_enabled_.load(std::memory_order_acquire) ||
        device_ == VK_NULL_HANDLE || active_display_ == VK_NULL_HANDLE ||
        !pfn_register_disp_event_ || !pfn_wait_fences_ || !pfn_destroy_fence_) {
        return false;
    }
    VkDisplayEventInfoEXT dei{};
    dei.sType = VK_STRUCTURE_TYPE_DISPLAY_EVENT_INFO_EXT;
    dei.displayEvent = VK_DISPLAY_EVENT_TYPE_FIRST_PIXEL_OUT_EXT;
    VkFence vb_fence = VK_NULL_HANDLE;
    VkResult reg = pfn_register_disp_event_(device_, active_display_, &dei, nullptr, &vb_fence);
    if (reg != VK_SUCCESS || vb_fence == VK_NULL_HANDLE) {
        uint32_t fails = ++vblank_reg_fails_;
        if (fails == 1u || fails == 5u) {
            DpLog("[pico_dp] vkRegisterDisplayEventEXT failed (res=%d fails=%u)%s\n",
                  static_cast<int>(reg), fails,
                  (fails >= 5u) ? "; disabling HW VBlank" : "");
        }
        if (fails >= 5u) {
            vblank_enabled_.store(false, std::memory_order_release);
        }
        return false;
    }
    vblank_reg_fails_ = 0;
    VkResult w = pfn_wait_fences_(device_, 1, &vb_fence, VK_TRUE, timeout_ns);
    pfn_destroy_fence_(device_, vb_fence, nullptr);
    if (w == VK_SUCCESS) {
        return true;
    }
    if (w != VK_TIMEOUT && !vblank_wait_err_logged_) {
        vblank_wait_err_logged_ = true;
        DpLog("[pico_dp] HW VBlank wait failed (res=%d)\n", static_cast<int>(w));
    }
    return false;
}

inline bool LinuxDpDirectOutput::PresentDirect(
    VkCommandBuffer cmd_buf_in,
    VkFence fence_in,
    const DpEyeLayerInput* layers,
    uint32_t layer_count,
    const DpEyeMetadata& meta_left,
    const DpEyeMetadata& meta_right,
    int32_t dp_mode,
    int32_t dp_rotation,
    PresentTimings* out_timings,
    const VkSemaphore* wait_sems,
    const uint64_t* wait_vals,
    uint32_t wait_cnt) {
    if (out_timings) *out_timings = {};
    if (kms_lost_.exchange(false, std::memory_order_acq_rel)) {
        DpLog("[pico_dp] KMS: lease lost (page flips keep failing); releasing it and leasing again\n");
        Shutdown();
        return false;
    }
    if (!active_.load(std::memory_order_acquire) || swap_w_ < 920 || swap_h_ < 8 ||
        !layers || layer_count == 0) {
        return false;
    }
    const uint32_t nlayers = std::min(layer_count, kMaxDpLayers);

    VkImageView left_views[kMaxDpLayers]{};
    VkImageView right_views[kMaxDpLayers]{};
    VkImage unique_imgs[kMaxDpLayers * 2]{};
    uint32_t unique_cnt = 0;
    auto add_unique_img = [&](VkImage img) {
        for (uint32_t i = 0; i < unique_cnt; ++i) {
            if (unique_imgs[i] == img) return;
        }
        if (unique_cnt < kMaxDpLayers * 2) {
            unique_imgs[unique_cnt++] = img;
        }
    };
    for (uint32_t li = 0; li < nlayers; ++li) {
        left_views[li] = GetOrCreateEyeView(layers[li].left_img, layers[li].left_fmt);
        right_views[li] = GetOrCreateEyeView(layers[li].right_img, layers[li].right_fmt);
        if (left_views[li] == VK_NULL_HANDLE || right_views[li] == VK_NULL_HANDLE) {
            return false;
        }
        add_unique_img(layers[li].left_img);
        add_unique_img(layers[li].right_img);
    }

    const auto t_p0 = std::chrono::steady_clock::now();
    uint32_t img_idx = 0;
    VkResult acq = VK_SUCCESS;
    const bool async = CanSubmitKmsAsync() && wait_cnt > 0 && wait_sems && wait_vals;
    VkCommandBuffer cmd_buf = cmd_buf_in;
    VkFence fence = fence_in;
    if (async) {
        const int b = AcquireKmsBuffer();
        if (b < 0) return false;
        img_idx = static_cast<uint32_t>(b);
        cmd_buf = kms_bufs_[img_idx].cmd;
        fence = kms_bufs_[img_idx].fence;
    } else if (kms_mode_) {
        // 3 buffers round-robin: at most one is on screen and one is queued for the next flip.
        img_idx = kms_next_;
        kms_next_ = (kms_next_ + 1u) % static_cast<uint32_t>(kms_bufs_.size());
    } else {
        acq = pfn_acquire_next_(device_, swapchain_, 50'000'000ULL, acquire_sem_,
                                VK_NULL_HANDLE, &img_idx);
    }
    const auto t_p1 = std::chrono::steady_clock::now();
    if (acq == VK_ERROR_OUT_OF_DATE_KHR || acq == VK_ERROR_SURFACE_LOST_KHR) {
        Shutdown();
        return false;
    }
    if ((acq != VK_SUCCESS && acq != VK_SUBOPTIMAL_KHR) || img_idx >= framebuffers_.size()) {
        return false;
    }
    // Descriptor/UBO slot: per buffer when frames overlap on the GPU, else slot 0.
    const uint32_t ds = async ? img_idx : 0u;

    // Update Left & Right eye sampler descriptors for all submitted layers
    VkDescriptorImageInfo dis[kMaxDpLayers * 2]{};
    VkWriteDescriptorSet writes[kMaxDpLayers * 2]{};
    for (uint32_t li = 0; li < nlayers; ++li) {
        const uint32_t idx_l = li * 2u;
        const uint32_t idx_r = li * 2u + 1u;
        dis[idx_l] = {sampler_, left_views[li], VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL};
        dis[idx_r] = {sampler_, right_views[li], VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL};

        writes[idx_l].sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET;
        writes[idx_l].dstSet = pack_desc_l_[ds][li];
        writes[idx_l].dstBinding = 0;
        writes[idx_l].descriptorCount = 1;
        writes[idx_l].descriptorType = VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER;
        writes[idx_l].pImageInfo = &dis[idx_l];

        writes[idx_r] = writes[idx_l];
        writes[idx_r].dstSet = pack_desc_r_[ds][li];
        writes[idx_r].pImageInfo = &dis[idx_r];
    }
    pfn_update_desc_(device_, nlayers * 2u, writes, 0, nullptr);

    // Official PICO Connect v20.6.7.8 `VideoProcessDPWindows` (`0x140324d38`) + `VideoProcessMetaData`
    // (`0x140351f90`): for `dp_mode == 1` (linear) and `dp_mode == 2` (fixed AADT), metadata gaze
    // stays `(0.0, 0.0)`. For `dp_mode == 3` (ET-AADT) the live eye-tracking gaze drives the
    // foveation (falls back to the centre without eye data). Lock it to the centre with
    // `PICO_DP_LIVE_GAZE=0` or a `dp-live-gaze` flag file containing 0.
    static const bool kDpLiveGaze = []() -> bool {
        if (const char* env = std::getenv("PICO_DP_LIVE_GAZE")) return env[0] != '0';
        const char* home = std::getenv("HOME");
        if (!home) return true;
        std::string f = std::string(home) + "/.local/share/pico-connect-linux/dp-live-gaze";
        int v = 1;
        if (FILE* fp = std::fopen(f.c_str(), "r")) {
            if (std::fscanf(fp, "%d", &v) != 1) v = 1;
            std::fclose(fp);
        }
        return v != 0;
    }();
    DpEyeMetadata q_meta_left = meta_left;
    DpEyeMetadata q_meta_right = meta_right;
    if (dp_mode == 3) {
        if (kDpLiveGaze) {
            SanitizeDpGaze(q_meta_left.gaze);
            SanitizeDpGaze(q_meta_right.gaze);
        } else {
            q_meta_left.gaze[0] = 0.5f;
            q_meta_left.gaze[1] = 0.5f;
            q_meta_right.gaze[0] = 0.5f;
            q_meta_right.gaze[1] = 0.5f;
        }
    } else {
        q_meta_left.gaze[0] = 0.0f;
        q_meta_left.gaze[1] = 0.0f;
        q_meta_right.gaze[0] = 0.0f;
        q_meta_right.gaze[1] = 0.0f;
    }

    auto sanitize_bounds = [](const vr::VRTextureBounds_t& b, float out[4]) {
        bool valid_u = std::fabs(b.uMax - b.uMin) > 1e-4f;
        bool valid_v = std::fabs(b.vMax - b.vMin) > 1e-4f;
        out[0] = valid_u ? b.uMin : 0.0f;
        out[1] = valid_u ? b.uMax : 1.0f;
        out[2] = valid_v ? b.vMin : 0.0f;
        out[3] = valid_v ? b.vMax : 1.0f;
    };
    float l_bounds0[4]{};
    float r_bounds0[4]{};
    sanitize_bounds(layers[0].left_bounds, l_bounds0);
    sanitize_bounds(layers[0].right_bounds, r_bounds0);

    if (q_meta_left.frame_index <= 3u) {
        DpLog("[pico_dp] Frame #%u: mode=%d rot=%d layers=%u bL=[%.2f,%.2f,%.2f,%.2f] bR=[%.2f,%.2f,%.2f,%.2f] "
              "fovL=[%.4f,%.4f,%.4f,%.4f] fovR=[%.4f,%.4f,%.4f,%.4f] "
              "q=[%.4f,%.4f,%.4f,%.4f] p=[%.3f,%.3f,%.3f] gL=[%.4f,%.4f] gR=[%.4f,%.4f]\n",
              q_meta_left.frame_index, dp_mode, dp_rotation, nlayers,
              l_bounds0[0], l_bounds0[1], l_bounds0[2], l_bounds0[3],
              r_bounds0[0], r_bounds0[1], r_bounds0[2], r_bounds0[3],
              q_meta_left.fov[0], q_meta_left.fov[1], q_meta_left.fov[2], q_meta_left.fov[3],
              q_meta_right.fov[0], q_meta_right.fov[1], q_meta_right.fov[2], q_meta_right.fov[3],
              q_meta_left.orientation[0], q_meta_left.orientation[1],
              q_meta_left.orientation[2], q_meta_left.orientation[3],
              q_meta_left.position[0], q_meta_left.position[1], q_meta_left.position[2],
              q_meta_left.gaze[0], q_meta_left.gaze[1],
              q_meta_right.gaze[0], q_meta_right.gaze[1]);
    }

    // Pack 457-bit metadata into Top UBO (slot 0, target_y=0.0) & Bottom UBO (slot 1, target_y=swap_h)
    const uint32_t half_w = swap_w_ / 2u;
    const uint32_t right_w = swap_w_ - half_w;
    const uint32_t active_h = swap_h_ - kDpMetadataRows;

    DpMetadataUbo ubo_top{};
    PackDpEyeMetadataWords(q_meta_left, &ubo_top.words[0]);
    PackDpEyeMetadataWords(q_meta_right, &ubo_top.words[16]);
    ubo_top.layout[0] = 0.0f;
    ubo_top.layout[1] = static_cast<float>(half_w);
    ubo_top.layout[2] = 0.0f;
    ubo_top.layout[3] = 0.0f;

    DpMetadataUbo ubo_bot = ubo_top;
    ubo_bot.layout[2] = static_cast<float>(swap_h_);

    auto* ubo_bytes = static_cast<uint8_t*>(meta_ubo_mapped_) + kUboSlotStride * 2u * ds;
    std::memcpy(ubo_bytes, &ubo_top, sizeof(DpMetadataUbo));
    std::memcpy(ubo_bytes + kUboSlotStride, &ubo_bot, sizeof(DpMetadataUbo));

    pfn_reset_fences_(device_, 1, &fence);
    pfn_reset_cmd_buf_(cmd_buf, 0);

    VkCommandBufferBeginInfo bi{};
    bi.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO;
    bi.flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT;
    pfn_begin_cmd_buf_(cmd_buf, &bi);

    // Acquire all unique SteamVR shared eye images from external queue into SHADER_READ_ONLY_OPTIMAL
    VkImageMemoryBarrier to_read[kMaxDpLayers * 2]{};
    for (uint32_t i = 0; i < unique_cnt; ++i) {
        to_read[i].sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER;
        to_read[i].srcAccessMask = 0;
        to_read[i].dstAccessMask = VK_ACCESS_SHADER_READ_BIT;
        to_read[i].oldLayout = VK_IMAGE_LAYOUT_GENERAL;
        to_read[i].newLayout = VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL;
        to_read[i].srcQueueFamilyIndex = VK_QUEUE_FAMILY_EXTERNAL;
        to_read[i].dstQueueFamilyIndex = queue_family_;
        to_read[i].image = unique_imgs[i];
        to_read[i].subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
    }
    pfn_cmd_barrier_(cmd_buf, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                     VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT, 0, 0, nullptr, 0, nullptr,
                     unique_cnt, to_read);

    // KMS scanout memory is shared with the display engine: acquire from / release to the
    // foreign queue family, as Vulkan requires for memory used outside the API.
    VkImageMemoryBarrier kms_bar{};
    kms_bar.sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER;
    kms_bar.image = kms_mode_ ? swap_images_[img_idx] : VK_NULL_HANDLE;
    kms_bar.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
    if (kms_mode_ && kms_foreign_ && !kms_linear_copy_) {
        kms_bar.srcAccessMask = 0;
        kms_bar.dstAccessMask = VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT;
        kms_bar.oldLayout = VK_IMAGE_LAYOUT_UNDEFINED;
        kms_bar.newLayout = VK_IMAGE_LAYOUT_GENERAL;
        kms_bar.srcQueueFamilyIndex = VK_QUEUE_FAMILY_FOREIGN_EXT;
        kms_bar.dstQueueFamilyIndex = queue_family_;
        pfn_cmd_barrier_(cmd_buf, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                         VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT, 0, 0, nullptr, 0, nullptr, 1,
                         &kms_bar);
    }

    VkRenderPassBeginInfo rpbi{};
    rpbi.sType = VK_STRUCTURE_TYPE_RENDER_PASS_BEGIN_INFO;
    rpbi.renderPass = render_pass_;
    rpbi.framebuffer = framebuffers_[img_idx];
    rpbi.renderArea = {{0, 0}, {swap_w_, swap_h_}};
    pfn_cmd_begin_rp_(cmd_buf, &rpbi, VK_SUBPASS_CONTENTS_INLINE);

    auto set_vp_sc = [&](float x, float y, float w, float h) {
        VkViewport vp{x, y, w, h, 0.0f, 1.0f};
        VkRect2D sc{{static_cast<int32_t>(x), static_cast<int32_t>(y)},
                    {static_cast<uint32_t>(w), static_cast<uint32_t>(h)}};
        pfn_cmd_set_vp_(cmd_buf, 0, 1, &vp);
        pfn_cmd_set_sc_(cmd_buf, 0, 1, &sc);
    };

    const bool swap_is_srgb = IsSrgbVkFormat(swap_fmt_);

    // Pass 1: Left & Right Eye DP packing (rows y = 2 .. swap_h - 2)
    // Layer 0 writes opaque; Layers 1..N-1 alpha-blend SteamVR overlays/Dashboard on top.
    for (uint32_t li = 0; li < nlayers; ++li) {
        pfn_cmd_bind_pipe_(cmd_buf, VK_PIPELINE_BIND_POINT_GRAPHICS,
                           (li == 0u) ? pack_pipe_ : pack_blend_pipe_);
        float lb[4]{};
        float rb[4]{};
        sanitize_bounds(layers[li].left_bounds, lb);
        sanitize_bounds(layers[li].right_bounds, rb);
        const int32_t encode_srgb_l =
            (!swap_is_srgb &&
             (IsSrgbVkFormat(layers[li].left_fmt) ||
              layers[li].left_fmt == VK_FORMAT_R16G16B16A16_SFLOAT))
                ? 1
                : 0;
        const int32_t encode_srgb_r =
            (!swap_is_srgb &&
             (IsSrgbVkFormat(layers[li].right_fmt) ||
              layers[li].right_fmt == VK_FORMAT_R16G16B16A16_SFLOAT))
                ? 1
                : 0;

        DpPackPush pc_l{
            {lb[0], lb[1], lb[2], lb[3]},
            {q_meta_left.gaze[0], q_meta_left.gaze[1]},
            dp_mode,
            dp_rotation,
            encode_srgb_l,
        };
        set_vp_sc(0.0f, 2.0f, static_cast<float>(half_w), static_cast<float>(active_h));
        pfn_cmd_bind_desc_(cmd_buf, VK_PIPELINE_BIND_POINT_GRAPHICS, pack_layout_, 0, 1,
                           &pack_desc_l_[ds][li], 0, nullptr);
        pfn_cmd_push_const_(cmd_buf, pack_layout_, VK_SHADER_STAGE_FRAGMENT_BIT, 0,
                            sizeof(DpPackPush), &pc_l);
        pfn_cmd_draw_(cmd_buf, 3, 1, 0, 0);

        DpPackPush pc_r{
            {rb[0], rb[1], rb[2], rb[3]},
            {q_meta_right.gaze[0], q_meta_right.gaze[1]},
            dp_mode,
            dp_rotation,
            encode_srgb_r,
        };
        set_vp_sc(static_cast<float>(half_w), 2.0f, static_cast<float>(right_w),
                  static_cast<float>(active_h));
        pfn_cmd_bind_desc_(cmd_buf, VK_PIPELINE_BIND_POINT_GRAPHICS, pack_layout_, 0, 1,
                           &pack_desc_r_[ds][li], 0, nullptr);
        pfn_cmd_push_const_(cmd_buf, pack_layout_, VK_SHADER_STAGE_FRAGMENT_BIT, 0,
                            sizeof(DpPackPush), &pc_r);
        pfn_cmd_draw_(cmd_buf, 3, 1, 0, 0);
    }

    // Pass 2A: Top 2 metadata rows (y = 0 bits, y = 1 black guard)
    pfn_cmd_bind_pipe_(cmd_buf, VK_PIPELINE_BIND_POINT_GRAPHICS, meta_pipe_);
    set_vp_sc(0.0f, 0.0f, static_cast<float>(swap_w_), 2.0f);
    pfn_cmd_bind_desc_(cmd_buf, VK_PIPELINE_BIND_POINT_GRAPHICS, meta_layout_, 0, 1,
                       &meta_desc_top_[ds], 0, nullptr);
    pfn_cmd_draw_(cmd_buf, 3, 1, 0, 0);

    // Pass 2B: Bottom 2 metadata rows (y = swap_h-2 black guard, y = swap_h-1 bits)
    set_vp_sc(0.0f, static_cast<float>(swap_h_ - 2u), static_cast<float>(swap_w_), 2.0f);
    pfn_cmd_bind_desc_(cmd_buf, VK_PIPELINE_BIND_POINT_GRAPHICS, meta_layout_, 0, 1,
                       &meta_desc_bot_[ds], 0, nullptr);
    pfn_cmd_draw_(cmd_buf, 3, 1, 0, 0);

    // Debug (PICO_DP_DEBUG_MARKERS=1): solid GREEN block in the left half and RED block in the
    // right half, at different positions, to check how the HMD's DP-in bridge splits the frame.
    static const bool kDebugMarkers = []() -> bool {
        const char* env = std::getenv("PICO_DP_DEBUG_MARKERS");
        if (env && env[0] == '1') return true;
        const char* home = std::getenv("HOME");
        if (!home) return false;
        std::string flag = std::string(home) + "/.local/share/pico-connect-linux/dp-debug-markers";
        return ::access(flag.c_str(), F_OK) == 0;
    }();
    if (kDebugMarkers && pfn_cmd_clear_attachments_) {
        VkClearAttachment ca[2]{};
        VkClearRect cr[2]{};
        ca[0].aspectMask = VK_IMAGE_ASPECT_COLOR_BIT;
        ca[0].colorAttachment = 0;
        ca[0].clearValue.color = {{0.0f, 1.0f, 0.0f, 1.0f}};
        cr[0].rect = {{400, 400}, {400, 400}};
        cr[0].layerCount = 1;
        ca[1] = ca[0];
        ca[1].clearValue.color = {{1.0f, 0.0f, 0.0f, 1.0f}};
        cr[1].rect = {{static_cast<int32_t>(half_w) + 1200, 400}, {400, 400}};
        cr[1].layerCount = 1;
        pfn_cmd_clear_attachments_(cmd_buf, 1, &ca[0], 1, &cr[0]);
        pfn_cmd_clear_attachments_(cmd_buf, 1, &ca[1], 1, &cr[1]);
    }

    pfn_cmd_end_rp_(cmd_buf);

    if (kms_mode_ && kms_linear_copy_) {
        // Render target -> exported pitch-linear scanout buffer, then hand it to the display.
        kms_bar.srcAccessMask = VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT;
        kms_bar.dstAccessMask = VK_ACCESS_TRANSFER_READ_BIT;
        kms_bar.oldLayout = VK_IMAGE_LAYOUT_GENERAL;
        kms_bar.newLayout = VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL;
        kms_bar.srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
        kms_bar.dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
        pfn_cmd_barrier_(cmd_buf, VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
                         VK_PIPELINE_STAGE_TRANSFER_BIT, 0, 0, nullptr, 0, nullptr, 1, &kms_bar);
        const KmsBuf& kb = kms_bufs_[img_idx];
        VkBufferImageCopy reg{};
        reg.bufferOffset = 0;
        reg.bufferRowLength = kb.pitch / 4u;
        reg.bufferImageHeight = swap_h_;
        reg.imageSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
        reg.imageOffset = {0, 0, 0};
        reg.imageExtent = {swap_w_, swap_h_, 1};
        pfn_cmd_copy_img_to_buf_(cmd_buf, kb.img, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, kb.lbuf, 1, &reg);
        VkBufferMemoryBarrier bb{};
        bb.sType = VK_STRUCTURE_TYPE_BUFFER_MEMORY_BARRIER;
        bb.srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT;
        bb.dstAccessMask = 0;
        bb.srcQueueFamilyIndex = kms_foreign_ ? queue_family_ : VK_QUEUE_FAMILY_IGNORED;
        bb.dstQueueFamilyIndex = kms_foreign_ ? VK_QUEUE_FAMILY_FOREIGN_EXT : VK_QUEUE_FAMILY_IGNORED;
        bb.buffer = kb.lbuf;
        bb.offset = 0;
        bb.size = VK_WHOLE_SIZE;
        pfn_cmd_barrier_(cmd_buf, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, 0, 0,
                         nullptr, 1, &bb, 0, nullptr);
    } else if (kms_mode_) {
        kms_bar.srcAccessMask = VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT;
        kms_bar.dstAccessMask = 0;
        kms_bar.oldLayout = VK_IMAGE_LAYOUT_GENERAL;
        kms_bar.newLayout = VK_IMAGE_LAYOUT_GENERAL;
        kms_bar.srcQueueFamilyIndex = kms_foreign_ ? queue_family_ : VK_QUEUE_FAMILY_IGNORED;
        kms_bar.dstQueueFamilyIndex = kms_foreign_ ? VK_QUEUE_FAMILY_FOREIGN_EXT : VK_QUEUE_FAMILY_IGNORED;
        pfn_cmd_barrier_(cmd_buf, VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
                         VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, 0, 0, nullptr, 0, nullptr, 1, &kms_bar);
    }

    // Release all unique SteamVR shared eye images back to external queue / GENERAL
    VkImageMemoryBarrier to_gen[kMaxDpLayers * 2]{};
    for (uint32_t i = 0; i < unique_cnt; ++i) {
        to_gen[i].sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER;
        to_gen[i].srcAccessMask = VK_ACCESS_SHADER_READ_BIT;
        to_gen[i].dstAccessMask = 0;
        to_gen[i].oldLayout = VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL;
        to_gen[i].newLayout = VK_IMAGE_LAYOUT_GENERAL;
        to_gen[i].srcQueueFamilyIndex = queue_family_;
        to_gen[i].dstQueueFamilyIndex = VK_QUEUE_FAMILY_EXTERNAL;
        to_gen[i].image = unique_imgs[i];
        to_gen[i].subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
    }
    pfn_cmd_barrier_(cmd_buf, VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT,
                     VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, 0, 0, nullptr, 0, nullptr,
                     unique_cnt, to_gen);

    pfn_end_cmd_buf_(cmd_buf);

    if (async) {
        KmsBuf& kb = kms_bufs_[img_idx];
        VkPipelineStageFlags wstages[kMaxDpLayers * 2]{};
        uint64_t sig_vals[1] = {0};
        for (uint32_t i = 0; i < wait_cnt; ++i) wstages[i] = VK_PIPELINE_STAGE_ALL_COMMANDS_BIT;
        VkTimelineSemaphoreSubmitInfo tsi{};
        tsi.sType = VK_STRUCTURE_TYPE_TIMELINE_SEMAPHORE_SUBMIT_INFO;
        tsi.waitSemaphoreValueCount = wait_cnt;
        tsi.pWaitSemaphoreValues = wait_vals;
        tsi.signalSemaphoreValueCount = 1;
        tsi.pSignalSemaphoreValues = sig_vals;
        VkSubmitInfo si{};
        si.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO;
        si.pNext = &tsi;
        si.waitSemaphoreCount = wait_cnt;
        si.pWaitSemaphores = wait_sems;
        si.pWaitDstStageMask = wstages;
        si.commandBufferCount = 1;
        si.pCommandBuffers = &cmd_buf;
        si.signalSemaphoreCount = 1;
        si.pSignalSemaphores = &kb.done_sem;
        if (pfn_queue_submit_(queue_, 1, &si, fence) != VK_SUCCESS) {
            Shutdown();
            return false;
        }
        if (out_timings) out_timings->submission = PresentSubmission::BufferFence;
        const auto t_p2 = std::chrono::steady_clock::now();
        int sync_fd = -1;
        VkSemaphoreGetFdInfoKHR gfi{};
        gfi.sType = VK_STRUCTURE_TYPE_SEMAPHORE_GET_FD_INFO_KHR;
        gfi.semaphore = kb.done_sem;
        gfi.handleType = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT;
        if (pfn_get_sem_fd_(device_, &gfi, &sync_fd) != VK_SUCCESS) sync_fd = -1;
        QueueKmsFlip(static_cast<int>(img_idx), sync_fd, q_meta_left.frame_index, t_p0);
        first_present_done_.store(true, std::memory_order_release);
        if (out_timings) {
            out_timings->acq_us = std::chrono::duration_cast<std::chrono::microseconds>(t_p1 - t_p0).count();
            out_timings->sub_us = std::chrono::duration_cast<std::chrono::microseconds>(t_p2 - t_p1).count();
            out_timings->pres_us = std::chrono::duration_cast<std::chrono::microseconds>(
                                       std::chrono::steady_clock::now() - t_p2)
                                       .count();
            out_timings->img_idx = img_idx;
        }
        return true;
    }

    if (kms_mode_) {
        VkPipelineStageFlags wstages[kMaxDpLayers * 2]{};
        for (uint32_t i = 0; i < wait_cnt && i < kMaxDpLayers * 2; ++i) wstages[i] = VK_PIPELINE_STAGE_ALL_COMMANDS_BIT;
        VkTimelineSemaphoreSubmitInfo tsi{};
        tsi.sType = VK_STRUCTURE_TYPE_TIMELINE_SEMAPHORE_SUBMIT_INFO;
        tsi.waitSemaphoreValueCount = wait_cnt;
        tsi.pWaitSemaphoreValues = wait_vals;
        VkSubmitInfo si{};
        si.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO;
        if (wait_cnt > 0 && wait_sems && wait_vals) {
            si.pNext = &tsi;
            si.waitSemaphoreCount = wait_cnt;
            si.pWaitSemaphores = wait_sems;
            si.pWaitDstStageMask = wstages;
        }
        si.commandBufferCount = 1;
        si.pCommandBuffers = &cmd_buf;
        if (pfn_queue_submit_(queue_, 1, &si, fence) != VK_SUCCESS) {
            Shutdown();
            return false;
        }
        if (out_timings) out_timings->submission = PresentSubmission::CallerFence;
        const auto t_p2 = std::chrono::steady_clock::now();
        if (!PresentKms(fence, img_idx)) return false;
        const auto t_p3 = std::chrono::steady_clock::now();
        first_present_done_.store(true, std::memory_order_release);
        if (out_timings) {
            out_timings->acq_us = 0;
            out_timings->sub_us =
                std::chrono::duration_cast<std::chrono::microseconds>(t_p2 - t_p1).count();
            out_timings->pres_us =
                std::chrono::duration_cast<std::chrono::microseconds>(t_p3 - t_p2).count();
            out_timings->img_idx = img_idx;
        }
        return true;
    }

    VkSemaphore done_sem = render_done_sems_[img_idx];
    VkPipelineStageFlags wait_stage = VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT;
    VkSubmitInfo si{};
    si.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO;
    si.waitSemaphoreCount = 1;
    si.pWaitSemaphores = &acquire_sem_;
    si.pWaitDstStageMask = &wait_stage;
    si.commandBufferCount = 1;
    si.pCommandBuffers = &cmd_buf;
    si.signalSemaphoreCount = 1;
    si.pSignalSemaphores = &done_sem;
    if (pfn_queue_submit_(queue_, 1, &si, fence) != VK_SUCCESS) {
        Shutdown();
        return false;
    }
    if (out_timings) out_timings->submission = PresentSubmission::CallerFence;
    const auto t_p2 = std::chrono::steady_clock::now();

    VkPresentInfoKHR pi{};
    pi.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR;
    pi.waitSemaphoreCount = 1;
    pi.pWaitSemaphores = &done_sem;
    pi.swapchainCount = 1;
    pi.pSwapchains = &swapchain_;
    pi.pImageIndices = &img_idx;
    VkResult pres = pfn_queue_present_(queue_, &pi);
    const auto t_p3 = std::chrono::steady_clock::now();
    if (pres != VK_SUCCESS && pres != VK_SUBOPTIMAL_KHR) {
        Shutdown();
        return false;
    }
    first_present_done_.store(true, std::memory_order_release);
    if (out_timings) {
        out_timings->acq_us =
            std::chrono::duration_cast<std::chrono::microseconds>(t_p1 - t_p0).count();
        out_timings->sub_us =
            std::chrono::duration_cast<std::chrono::microseconds>(t_p2 - t_p1).count();
        out_timings->pres_us =
            std::chrono::duration_cast<std::chrono::microseconds>(t_p3 - t_p2).count();
        out_timings->img_idx = img_idx;
    }
    return true;
}

inline bool LinuxDpDirectOutput::AcquireTargetDisplay(VkDisplayKHR& out_disp) {
    // Path A: Wayland wp_drm_lease_v1 (KWin 6 / wlroots)
    if (pfn_get_drm_display_ && pfn_acquire_drm_display_) {
        WaylandLeaseResult lr{};
        if (WaylandDrmLeaseClient::TryAcquire(lr)) {
            VkDisplayKHR d = VK_NULL_HANDLE;
            VkResult r1 = pfn_get_drm_display_(phys_, lr.lease_fd, lr.drm_connector_id, &d);
            VkResult r2 = (r1 == VK_SUCCESS && d != VK_NULL_HANDLE)
                              ? pfn_acquire_drm_display_(phys_, lr.lease_fd, d)
                              : VK_ERROR_INITIALIZATION_FAILED;
            if (r1 == VK_SUCCESS && d != VK_NULL_HANDLE && r2 == VK_SUCCESS) {
                DpLog("[pico_dp] Acquired Wayland DRM lease display: conn='%s' drm_id=%u\n",
                      lr.connector_name.c_str(), lr.drm_connector_id);
                lease_ = lr;
                acquired_display_ = d;
                out_disp = d;
                return true;
            }
            DpLog("[pico_dp] Wayland DRM lease Vulkan acquire failed: conn='%s' drm_id=%u get=%d acq=%d\n",
                  lr.connector_name.c_str(), lr.drm_connector_id, static_cast<int>(r1), static_cast<int>(r2));
            ::close(lr.lease_fd);
            ::close(lr.wl_fd);
        }
    } else {
        DpLog("[pico_dp] VK_EXT_acquire_drm_display procs missing (get=%d acq=%d)\n",
              pfn_get_drm_display_ ? 1 : 0, pfn_acquire_drm_display_ ? 1 : 0);
    }

    // Path B: Direct Vulkan VK_KHR_display enumeration
    if (!pfn_get_disp_props_ || !pfn_get_disp_modes_) {
        DpLog("[pico_dp] VK_KHR_display procs missing\n");
        return false;
    }
    uint32_t dcount = 0;
    VkResult dr = pfn_get_disp_props_(phys_, &dcount, nullptr);
    if (dr != VK_SUCCESS || dcount == 0) {
        DpLog("[pico_dp] VK_KHR_display returned count=%u (res=%d)\n", dcount, static_cast<int>(dr));
        return false;
    }
    std::vector<VkDisplayPropertiesKHR> dprops(dcount);
    if (pfn_get_disp_props_(phys_, &dcount, dprops.data()) != VK_SUCCESS) return false;
    DpLog("[pico_dp] VK_KHR_display enumerated %u display(s)\n", dcount);

    const char* env_conn = std::getenv("PICO_DP_CONNECTOR");
    for (const auto& dp : dprops) {
        std::string name = dp.displayName ? dp.displayName : "";
        DpLog("[pico_dp]   VK_KHR_display: '%s' (%ux%u)\n", name.c_str(),
              dp.physicalResolution.width, dp.physicalResolution.height);
        if (env_conn && *env_conn) {
            if (name.find(env_conn) != std::string::npos) {
                out_disp = dp.display;
                return true;
            }
            continue;
        }
        if (name.find("PICO") != std::string::npos || name.find("PIR") != std::string::npos ||
            name.find("Space") != std::string::npos || name.find("Swan") != std::string::npos) {
            out_disp = dp.display;
            return true;
        }
        uint32_t mcnt = 0;
        if (pfn_get_disp_modes_(phys_, dp.display, &mcnt, nullptr) == VK_SUCCESS && mcnt > 0) {
            std::vector<VkDisplayModePropertiesKHR> modes(mcnt);
            pfn_get_disp_modes_(phys_, dp.display, &mcnt, modes.data());
            for (const auto& m : modes) {
                if (m.parameters.visibleRegion.width == kDpTargetWidth &&
                    m.parameters.visibleRegion.height == kDpTargetHeight) {
                    out_disp = dp.display;
                    return true;
                }
            }
        }
    }
    DpLog("[pico_dp] No matching PICO DP display found on primary Vulkan GPU\n");
    return false;
}

inline bool LinuxDpDirectOutput::UseKmsScanout() {
    static const bool v = []() -> bool {
        const char* env = std::getenv("PICO_DP_VK_DISPLAY");
        if (env && env[0] == '1') return false;
        const char* home = std::getenv("HOME");
        if (!home) return true;
        std::string flag = std::string(home) + "/.local/share/pico-connect-linux/dp-vk-display";
        return ::access(flag.c_str(), F_OK) != 0;
    }();
    return v;
}

inline bool LinuxDpDirectOutput::InitOutputKms(bool* lease_missing) {
    if (!pfn_get_fmt_props2_ || !pfn_create_image_ || !pfn_destroy_image_ || !pfn_get_img_reqs_ ||
        !pfn_bind_img_mem_ || !pfn_get_subres_layout_ || !pfn_get_img_mod_props_ || !pfn_get_mem_fd_ ||
        !pfn_wait_fences_) {
        DpLog("[pico_dp] KMS: Vulkan dma-buf/DRM-modifier procs missing (mod=%d fd=%d)\n",
              pfn_get_img_mod_props_ ? 1 : 0, pfn_get_mem_fd_ ? 1 : 0);
        return false;
    }
    WaylandLeaseResult lr{};
    if (!WaylandDrmLeaseClient::TryAcquire(lr)) {
        DpLog("[pico_dp] KMS: no Wayland DRM lease for the PICO connector yet, retrying\n");
        *lease_missing = true;
        return false;
    }
    lease_ = lr;
    DpLog("[pico_dp] KMS: acquired Wayland DRM lease conn='%s' drm_id=%u\n", lr.connector_name.c_str(),
          lr.drm_connector_id);
    if (!kms_.Init(lr.lease_fd, lr.drm_connector_id, DpTargetWidth(), DpTargetHeight(),
                   DpTargetRefreshMhz())) {
        return false;
    }
    swap_w_ = kms_.Width();
    swap_h_ = kms_.Height();
    // Debug-only direct path (PICO_DP_KMS_TILED=1): whole 128-row blocks, plane SRC_H crops.
    kms_alloc_h_ = (swap_h_ + 127u) & ~127u;

    struct Cand {
        VkFormat vk;
        uint32_t fourcc;
    };
    const Cand cands[] = {{VK_FORMAT_B8G8R8A8_UNORM, DRM_FORMAT_XRGB8888},
                          {VK_FORMAT_R8G8B8A8_UNORM, DRM_FORMAT_XBGR8888}};
    bool built = false;
    for (const auto& c : cands) {
        std::vector<uint64_t> plane_mods = kms_.PlaneModifiers(c.fourcc);
        if (plane_mods.empty()) plane_mods.push_back(DRM_FORMAT_MOD_LINEAR);
        const std::vector<uint64_t> vk_mods = VkRenderableModifiers(c.vk);
        std::vector<uint64_t> mods;
        for (uint64_t m : vk_mods) {
            if (std::find(plane_mods.begin(), plane_mods.end(), m) != plane_mods.end()) mods.push_back(m);
        }
        DpLog("[pico_dp] KMS: fourcc=0x%x plane_mods=%zu vk_mods=%zu common=%zu\n", c.fourcc,
              plane_mods.size(), vk_mods.size(), mods.size());
        static const bool kTiledDirect = []() -> bool {
            const char* env = std::getenv("PICO_DP_KMS_TILED");
            return env && env[0] == '1';
        }();
        const bool plane_linear =
            std::find(plane_mods.begin(), plane_mods.end(), DRM_FORMAT_MOD_LINEAR) != plane_mods.end();
        kms_linear_copy_ = plane_linear && !kTiledDirect;
        if (!kms_linear_copy_ && mods.empty()) continue;
        // Default: dumb-buffer copy path. PICO_DP_KMS_TILED=1 renders straight into a
        // Vulkan-exported block-linear image (broken on NVIDIA, kept for driver testing).
        kms_mode_ = true;  // so Shutdown() tears down partial buffers
        bool ok = true;
        uint32_t nbufs = 3;
        if (const char* home = std::getenv("HOME")) {
            std::string f = std::string(home) + "/.local/share/pico-connect-linux/dp-kms-buffers";
            if (FILE* fp = std::fopen(f.c_str(), "r")) {
                unsigned v = 0;
                if (std::fscanf(fp, "%u", &v) == 1 && v >= 1 && v <= 4) nbufs = v;
                std::fclose(fp);
            }
        }
        for (uint32_t i = 0; i < nbufs && ok; ++i) {
            KmsBuf kb{};
            ok = kms_linear_copy_ ? CreateKmsLinearBuffer(c.vk, c.fourcc, kb)
                                  : CreateKmsBuffer(c.vk, c.fourcc, mods, kb);
            kms_bufs_.push_back(kb);
        }
        if (!ok) return false;
        swap_fmt_ = c.vk;
        built = true;
        break;
    }
    if (!built) {
        DpLog("[pico_dp] KMS: no scanout format/modifier shared by plane and Vulkan\n");
        return false;
    }
    swap_images_.clear();
    for (const auto& kb : kms_bufs_) swap_images_.push_back(kb.img);
    if (!InitRenderResources(static_cast<uint32_t>(kms_bufs_.size()), VK_IMAGE_LAYOUT_GENERAL)) {
        return false;
    }
    kms_.StartEventThread();
    InitKmsAsync();
    kms_mode_ = true;
    kms_modeset_done_ = false;
    kms_next_ = 0;
    kms_flip_fails_ = 0;
    kms_flips_ = 0;
    kms_flip_target_.store(0, std::memory_order_release);
    {
        std::lock_guard<std::mutex> lk(vblank_mu_);
        active_display_ = VK_NULL_HANDLE;
        vblank_reg_fails_ = 0;
        vblank_wait_err_logged_ = false;
    }
    vblank_closing_.store(false, std::memory_order_release);
    first_present_done_.store(false, std::memory_order_release);
    vblank_enabled_.store(true, std::memory_order_release);
    DpLog("[pico_dp] InitOutput: KMS scanout ready %ux%u @ %u mHz fmt=%d buffers=%zu foreign_qf=%d linear_copy=%d\n",
          swap_w_, swap_h_, kms_.RefreshMhz(), static_cast<int>(swap_fmt_), kms_bufs_.size(),
          kms_foreign_ ? 1 : 0, kms_linear_copy_ ? 1 : 0);
    return true;
}

inline bool LinuxDpDirectOutput::PresentKms(VkFence fence, uint32_t img_idx) {
    if (pfn_wait_fences_(device_, 1, &fence, VK_TRUE, 100'000'000ULL) != VK_SUCCESS) {
        DpLog("[pico_dp] KMS: render fence timeout\n");
        return false;
    }
    const uint32_t fb = kms_bufs_[img_idx].fb_id;
    if (!kms_modeset_done_) {
        if (!kms_.Modeset(fb)) {
            Shutdown();
            return false;
        }
        kms_modeset_done_ = true;
        modesets_.fetch_add(1, std::memory_order_acq_rel);
        status_.store(kStatusScanout, std::memory_order_release);
        {
            std::lock_guard<std::mutex> lk(kq_mu_);
            kq_on_screen_ = static_cast<int>(img_idx);  // async path must not render into it
        }
        DpLog("[pico_dp] KMS: modeset done, first frame on screen (fb=%u)\n", fb);
        return true;
    }
    if (!kms_.WaitFlipDone(40)) {
        DpLog("[pico_dp] KMS: previous page flip still pending after 40ms\n");
    }
    const uint64_t flip_target = kms_.FlipSeq() + 1u;
    if (!kms_.Flip(fb, img_idx)) {
        const int err = errno;
        ++kms_flip_fails_;
        if (kms_flip_fails_ <= 3u || (kms_flip_fails_ % 100u) == 0u) {
            DpLog("[pico_dp] KMS: page flip failed errno=%d (fails=%u)\n", err, kms_flip_fails_);
        }
        if (kms_flip_fails_ >= 90u) Shutdown();
        return false;
    }
    kms_flip_fails_ = 0;
    ++kms_flips_;
    kms_flip_target_.store(flip_target, std::memory_order_release);
    return true;
}

inline bool LinuxDpDirectOutput::InitKmsAsync() {
    kms_async_ = false;
    if (!kms_.HasInFence() || !pfn_get_sem_fd_ || !pfn_create_cmd_pool_ || !pfn_alloc_cmd_bufs_ ||
        !pfn_create_fence_ || !pfn_get_fence_status_ || !pfn_wait_fences_) {
        DpLog("[pico_dp] KMS: async present unavailable (in_fence=%d sem_fd=%d)\n", kms_.HasInFence() ? 1 : 0,
              pfn_get_sem_fd_ ? 1 : 0);
        return false;
    }
    VkCommandPoolCreateInfo cpci{};
    cpci.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO;
    cpci.flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT;
    cpci.queueFamilyIndex = queue_family_;
    if (pfn_create_cmd_pool_(device_, &cpci, nullptr, &kms_cmd_pool_) != VK_SUCCESS) return false;
    for (auto& kb : kms_bufs_) {
        VkCommandBufferAllocateInfo cai{};
        cai.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO;
        cai.commandPool = kms_cmd_pool_;
        cai.level = VK_COMMAND_BUFFER_LEVEL_PRIMARY;
        cai.commandBufferCount = 1;
        if (pfn_alloc_cmd_bufs_(device_, &cai, &kb.cmd) != VK_SUCCESS) return false;
        VkFenceCreateInfo fci{};
        fci.sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO;
        fci.flags = VK_FENCE_CREATE_SIGNALED_BIT;
        if (pfn_create_fence_(device_, &fci, nullptr, &kb.fence) != VK_SUCCESS) return false;
        VkExportSemaphoreCreateInfo esci{};
        esci.sType = VK_STRUCTURE_TYPE_EXPORT_SEMAPHORE_CREATE_INFO;
        esci.handleTypes = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT;
        VkSemaphoreCreateInfo sci{};
        sci.sType = VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO;
        sci.pNext = &esci;
        if (pfn_create_sem_(device_, &sci, nullptr, &kb.done_sem) != VK_SUCCESS) return false;
    }
    {
        std::lock_guard<std::mutex> lk(kq_mu_);
        kq_stop_ = false;
        kms_flip_fails_ = 0;
        kms_lost_.store(false, std::memory_order_release);
        kq_on_screen_ = -1;
        kq_queued_ = -1;
        kq_pending_ = KqPending{};
        kq_late_run_ = 0;
        kq_watch_.clear();
        lead_samples_.clear();
    }
    kq_flip_thread_ = std::thread([this] { KmsFlipLoop(); });
    kq_watch_thread_ = std::thread([this] { KmsWatchLoop(); });
    kms_async_ = true;
    DpLog("[pico_dp] KMS: async present enabled (GPU waits SteamVR timelines, IN_FENCE_FD flips)\n");
    return true;
}

inline void LinuxDpDirectOutput::StopKmsAsync() {
    {
        std::lock_guard<std::mutex> lk(kq_mu_);
        kq_stop_ = true;
    }
    kq_cv_.notify_all();
    if (kq_flip_thread_.joinable()) kq_flip_thread_.join();
    if (kq_watch_thread_.joinable()) kq_watch_thread_.join();
    std::lock_guard<std::mutex> lk(kq_mu_);
    if (kq_pending_.fd >= 0) ::close(kq_pending_.fd);
    kq_pending_ = KqPending{};
    kms_async_ = false;
}

inline int LinuxDpDirectOutput::AcquireKmsBuffer() {
    std::unique_lock<std::mutex> lk(kq_mu_);
    const int n = static_cast<int>(kms_bufs_.size());
    const auto deadline = std::chrono::steady_clock::now() + std::chrono::milliseconds(2);
    for (;;) {
        int pick = -1;
        for (int k = 0; k < n; ++k) {
            const int i = static_cast<int>((kms_next_ + static_cast<uint32_t>(k)) % static_cast<uint32_t>(n));
            if (i != kq_on_screen_ && i != kq_queued_ && i != kq_pending_.buf && !kms_bufs_[i].watch_pending) {
                pick = i;
                break;
            }
        }
        if (pick < 0 && kq_pending_.buf >= 0 && !kms_bufs_[kq_pending_.buf].watch_pending) {
            pick = kq_pending_.buf;  // drop the stale, never-committed frame
            if (kq_pending_.fd >= 0) ::close(kq_pending_.fd);
            kq_pending_ = KqPending{};
            ++kq_dropped_;
        }
        if (pick >= 0) {
            kms_next_ = static_cast<uint32_t>((pick + 1) % n);
            lk.unlock();
            // Normally already signaled (the watcher saw it); never block long here.
            if (pfn_get_fence_status_(device_, kms_bufs_[pick].fence) != VK_SUCCESS) {
                pfn_wait_fences_(device_, 1, &kms_bufs_[pick].fence, VK_TRUE, 50'000'000ULL);
            }
            return pick;
        }
        if (kq_cv_.wait_until(lk, deadline) == std::cv_status::timeout) {
            if ((++kq_busy_drops_ % 90u) == 1u) {
                DpLog("[pico_dp] KMS: GPU behind, all scanout buffers busy; dropping frame "
                      "(on_screen=%d queued=%d pending=%d drops=%llu)\n",
                      kq_on_screen_, kq_queued_, kq_pending_.buf,
                      static_cast<unsigned long long>(kq_busy_drops_));
            }
            return -1;
        }
    }
}

inline void LinuxDpDirectOutput::QueueKmsFlip(int buf, int sync_fd, uint64_t frame, std::chrono::steady_clock::time_point present_tp) {
    {
        std::lock_guard<std::mutex> lk(kq_mu_);
        if (kq_pending_.fd >= 0) ::close(kq_pending_.fd);
        if (kq_pending_.buf >= 0) ++kq_dropped_;
        kq_pending_ = KqPending{buf, sync_fd, frame, present_tp};
        kms_bufs_[buf].watch_pending = true;
        kq_watch_.push_back(buf);
    }
    kq_cv_.notify_all();
}

inline void LinuxDpDirectOutput::KmsWatchLoop() {
    std::unique_lock<std::mutex> lk(kq_mu_);
    while (!kq_stop_) {
        if (kq_watch_.empty()) {
            kq_cv_.wait_for(lk, std::chrono::milliseconds(100));
            continue;
        }
        const int b = kq_watch_.front();
        VkFence f = kms_bufs_[b].fence;
        lk.unlock();
        VkResult r = VK_TIMEOUT;
        while (r == VK_TIMEOUT) {
            r = pfn_wait_fences_(device_, 1, &f, VK_TRUE, 100'000'000ULL);
            if (r == VK_TIMEOUT) {
                std::lock_guard<std::mutex> g(kq_mu_);
                if (kq_stop_) return;
            }
        }
        const auto done = std::chrono::steady_clock::now();
        lk.lock();
        kms_bufs_[b].gpu_done = done;
        kms_bufs_[b].watch_pending = false;
        kq_watch_.erase(kq_watch_.begin());
        kq_cv_.notify_all();
    }
}

inline void LinuxDpDirectOutput::KmsFlipLoop() {
    const int64_t period_ns = kms_.ModePeriodNs();
    std::unique_lock<std::mutex> lk(kq_mu_);
    while (!kq_stop_) {
        if (kq_queued_ >= 0) {
            lk.unlock();
            const bool landed = kms_.WaitFlipDone(100);
            lk.lock();
            if (!landed) continue;
            const auto when = kms_.LastFlipTime();
            KmsBuf& kb = kms_bufs_[kq_queued_];
            // Rendered more than a full refresh before it landed: not late, but held up by the
            // flip in front of it. More lead would not help, WaitPipelineSlot() drains it.
            const bool held_up = period_ns > 0 && !kb.watch_pending &&
                                 (when - kb.gpu_done) > std::chrono::nanoseconds(period_ns);
            kq_late_run_ = held_up ? kq_late_run_ + 1u : 0u;
            kq_latency_sum_us_ +=
                std::chrono::duration_cast<std::chrono::microseconds>(when - kq_queued_present_).count();
            ++kq_latency_n_;
            LeadSample smp;
            smp.missed = period_ns > 0 && !held_up &&
                         (when - kq_queued_present_) > std::chrono::nanoseconds(period_ns + 500'000);
            smp.margin_us = (kb.gpu_done.time_since_epoch().count() != 0)
                                ? std::chrono::duration_cast<std::chrono::microseconds>(when - kb.gpu_done).count()
                                : 0;
            if (lead_samples_.size() < 512) lead_samples_.push_back(smp);
            kq_on_screen_ = kq_queued_;
            kq_landed_frame_ = kq_queued_frame_;
            kq_queued_ = -1;
            kq_cv_.notify_all();
            continue;
        }
        if (kq_pending_.buf < 0) {
            kq_cv_.wait_for(lk, std::chrono::milliseconds(100));
            continue;
        }
        const KqPending p = kq_pending_;
        kq_pending_ = KqPending{};
        const uint32_t fb = kms_bufs_[p.buf].fb_id;
        lk.unlock();
        const bool ok = kms_.Flip(fb, p.frame, p.fd);
        const int err = errno;
        if (p.fd >= 0) ::close(p.fd);
        lk.lock();
        if (ok) {
            kq_queued_ = p.buf;
            kq_queued_present_ = p.present_tp;
            kq_queued_frame_ = p.frame;
            kms_flip_fails_ = 0;
            ++kms_flips_;
        } else {
            if (++kms_flip_fails_ <= 3u || (kms_flip_fails_ % 100u) == 0u) {
                DpLog("[pico_dp] KMS: async page flip failed errno=%d (fails=%u)\n", err, kms_flip_fails_);
            }
            // ~1 s of failed flips: the compositor revoked the lease (e.g. KWin re-enabled the
            // output). Let the present thread tear down and lease the connector again; this
            // thread cannot do it because Shutdown() joins it.
            if (kms_flip_fails_ == 90u) kms_lost_.store(true, std::memory_order_release);
        }
        kq_cv_.notify_all();
    }
}
