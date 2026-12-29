// AcquireTargetDisplay, UseKmsScanout, InitOutputKms, and PresentKms (part 2/3 of drm_lease_submit.inc).
// Included in order by ../drm_lease_submit.inc inside namespace pico_dp.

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
        render_fmt_ = swap_fmt_;
        if (kms_linear_copy_ && pfn_get_fmt_props2_) {
            const VkFormat srgb_fmt = SrgbVariantVkFormat(swap_fmt_);
            if (srgb_fmt != swap_fmt_) {
                VkFormatProperties2 fp2{};
                fp2.sType = VK_STRUCTURE_TYPE_FORMAT_PROPERTIES_2;
                pfn_get_fmt_props2_(phys_, srgb_fmt, &fp2);
                const VkFormatFeatureFlags need =
                    VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BIT |
                    VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BLEND_BIT;
                if ((fp2.formatProperties.optimalTilingFeatures & need) == need) {
                    render_fmt_ = srgb_fmt;
                }
            }
        }
        built = true;
        break;
    }
    if (!built) {
        DpLog("[pico_dp] KMS: no scanout format/modifier shared by plane and Vulkan\n");
        return false;
    }
    swap_images_.clear();
    for (const auto& kb : kms_bufs_) swap_images_.push_back(kb.img);
    if (!InitRenderResources(
            static_cast<uint32_t>(kms_bufs_.size()),
            kms_linear_copy_ ? VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL : VK_IMAGE_LAYOUT_GENERAL)) {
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
    DpLog("[pico_dp] InitOutput: KMS scanout ready %ux%u @ %u mHz fmt=%d render_fmt=%d buffers=%zu foreign_qf=%d linear_copy=%d\n",
          swap_w_, swap_h_, kms_.RefreshMhz(), static_cast<int>(swap_fmt_), static_cast<int>(render_fmt_),
          kms_bufs_.size(), kms_foreign_ ? 1 : 0, kms_linear_copy_ ? 1 : 0);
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
