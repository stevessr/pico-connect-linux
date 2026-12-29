// Out-of-line LinuxDpDirectOutput Vulkan binding, loader, init, and shutdown methods.
// Included inside namespace pico_dp at the bottom of direct_output_impl.inc.

inline void LinuxDpDirectOutput::BindVulkan(
    VkInstance instance,
    VkPhysicalDevice phys,
    VkDevice device,
    VkQueue queue,
    uint32_t queue_family,
    const VkPhysicalDeviceMemoryProperties& mem_props,
    PFN_vkGetInstanceProcAddr pfn_get_inst,
    PFN_vkGetDeviceProcAddr pfn_get_dev) {
    instance_ = instance;
    phys_ = phys;
    device_ = device;
    queue_ = queue;
    queue_family_ = queue_family;
    mem_props_ = mem_props;
    pfn_get_inst_ = pfn_get_inst;
    pfn_get_dev_ = pfn_get_dev;
    LoadProcs();
}

inline bool LinuxDpDirectOutput::EnsureActive() {
    if (active_.load(std::memory_order_acquire)) return true;
    if (!device_ || !HasRequiredProcs()) return false;
    auto now = std::chrono::steady_clock::now();
    if (has_tried_ &&
        std::chrono::duration_cast<std::chrono::milliseconds>(now - last_try_).count() < retry_ms_) {
        return false;
    }
    retry_ms_ = 2000;
    has_tried_ = true;
    last_try_ = now;
    bool ok = false;
    if (UseKmsScanout()) {
        bool lease_missing = false;
        ok = InitOutputKms(&lease_missing);
        if (!ok) {
            Shutdown();
            // KWin offers the lease only once the HMD output is disabled on the desktop (and not
            // during its DP hotplug); keep retrying KMS instead of grabbing the display through
            // VK_KHR_display, which duplicates the left half to both eyes.
            // The HMD abandons a DP-VR start after ~6 s without a picture, and the lease only
            // appears a few seconds in (after the HMD retrains its DP link and KDE drops the
            // output), so poll for it quickly instead of every 2 s.
            if (lease_missing) {
                status_.store(kStatusNoLease, std::memory_order_release);
                retry_ms_ = 500;
                return false;
            }
            if (kms_.LastInitNoMode()) status_.store(kStatusNoVrMode, std::memory_order_release);
            DpLog("[pico_dp] KMS scanout init failed, falling back to VK_KHR_display\n");
        }
    }
    if (!ok && !InitOutput()) {
        Shutdown();
        return false;
    }
    if (!kms_mode_) {
        // VK_KHR_display path: the mode is set when the swapchain is created.
        modesets_.fetch_add(1, std::memory_order_acq_rel);
        status_.store(kStatusScanout, std::memory_order_release);
    }
    active_.store(true, std::memory_order_release);
    return true;
}

inline void LinuxDpDirectOutput::Shutdown() {
    StopKmsAsync();
    vblank_closing_.store(true, std::memory_order_release);
    vblank_enabled_.store(false, std::memory_order_release);
    first_present_done_.store(false, std::memory_order_release);
    active_.store(false, std::memory_order_release);
    {
        std::lock_guard<std::mutex> lk(vblank_mu_);
        active_display_ = VK_NULL_HANDLE;
        vblank_reg_fails_ = 0;
        vblank_wait_err_logged_ = false;
    }
    if (device_ && pfn_dev_wait_idle_) {
        pfn_dev_wait_idle_(device_);
    }
    for (auto& [img, view] : eye_views_) {
        if (device_ && pfn_destroy_img_view_) pfn_destroy_img_view_(device_, view, nullptr);
    }
    eye_views_.clear();

    if (device_) {
        for (auto fb : framebuffers_) {
            if (fb && pfn_destroy_fb_) pfn_destroy_fb_(device_, fb, nullptr);
        }
        framebuffers_.clear();
        for (auto iv : swap_views_) {
            if (iv && pfn_destroy_img_view_) pfn_destroy_img_view_(device_, iv, nullptr);
        }
        swap_views_.clear();
        swap_images_.clear();
        if (swapchain_ && pfn_destroy_swapchain_) {
            pfn_destroy_swapchain_(device_, swapchain_, nullptr);
            swapchain_ = VK_NULL_HANDLE;
        }
        if (pack_pipe_ && pfn_destroy_pipe_) pfn_destroy_pipe_(device_, pack_pipe_, nullptr);
        if (pack_blend_pipe_ && pfn_destroy_pipe_) pfn_destroy_pipe_(device_, pack_blend_pipe_, nullptr);
        if (meta_pipe_ && pfn_destroy_pipe_) pfn_destroy_pipe_(device_, meta_pipe_, nullptr);
        pack_pipe_ = VK_NULL_HANDLE;
        pack_blend_pipe_ = VK_NULL_HANDLE;
        meta_pipe_ = VK_NULL_HANDLE;
        if (pack_layout_ && pfn_destroy_pipe_layout_) pfn_destroy_pipe_layout_(device_, pack_layout_, nullptr);
        if (meta_layout_ && pfn_destroy_pipe_layout_) pfn_destroy_pipe_layout_(device_, meta_layout_, nullptr);
        pack_layout_ = VK_NULL_HANDLE;
        meta_layout_ = VK_NULL_HANDLE;
        if (desc_pool_ && pfn_destroy_desc_pool_) pfn_destroy_desc_pool_(device_, desc_pool_, nullptr);
        desc_pool_ = VK_NULL_HANDLE;
        std::memset(pack_desc_l_, 0, sizeof(pack_desc_l_));
        std::memset(pack_desc_r_, 0, sizeof(pack_desc_r_));
        for (uint32_t s = 0; s < kMaxKmsBufs; ++s) {
            for (uint32_t l = 0; l < kMaxDpLayers; ++l) {
                pack_desc_cache_l_[s][l].ResetAll();
                pack_desc_cache_r_[s][l].ResetAll();
            }
        }
        if (pack_dsl_ && pfn_destroy_dsl_) pfn_destroy_dsl_(device_, pack_dsl_, nullptr);
        if (meta_dsl_ && pfn_destroy_dsl_) pfn_destroy_dsl_(device_, meta_dsl_, nullptr);
        pack_dsl_ = VK_NULL_HANDLE;
        meta_dsl_ = VK_NULL_HANDLE;
        if (render_pass_ && pfn_destroy_rp_) pfn_destroy_rp_(device_, render_pass_, nullptr);
        render_pass_ = VK_NULL_HANDLE;
        if (sampler_ && pfn_destroy_sampler_) pfn_destroy_sampler_(device_, sampler_, nullptr);
        sampler_ = VK_NULL_HANDLE;
        if (meta_ubo_mapped_ && meta_ubo_mem_ && pfn_unmap_mem_) {
            pfn_unmap_mem_(device_, meta_ubo_mem_);
            meta_ubo_mapped_ = nullptr;
        }
        if (meta_ubo_buf_ && pfn_destroy_buf_) pfn_destroy_buf_(device_, meta_ubo_buf_, nullptr);
        if (meta_ubo_mem_ && pfn_free_mem_) pfn_free_mem_(device_, meta_ubo_mem_, nullptr);
        meta_ubo_buf_ = VK_NULL_HANDLE;
        meta_ubo_mem_ = VK_NULL_HANDLE;
        if (acquire_sem_ && pfn_destroy_sem_) pfn_destroy_sem_(device_, acquire_sem_, nullptr);
        acquire_sem_ = VK_NULL_HANDLE;
        for (auto sem : render_done_sems_) {
            if (sem && pfn_destroy_sem_) pfn_destroy_sem_(device_, sem, nullptr);
        }
        render_done_sems_.clear();
    }
    if (kms_mode_ || !kms_bufs_.empty()) {
        for (auto& kb : kms_bufs_) kms_.RemoveFb(kb.fb_id, kb.gem_handle);
        kms_.Stop();
        for (auto& kb : kms_bufs_) {
            if (device_ && kb.fence && pfn_destroy_fence_) pfn_destroy_fence_(device_, kb.fence, nullptr);
            if (device_ && kb.done_sem && pfn_destroy_sem_) pfn_destroy_sem_(device_, kb.done_sem, nullptr);
            if (kb.dmabuf_fd >= 0) ::close(kb.dmabuf_fd);
            if (device_ && kb.img && pfn_destroy_image_) pfn_destroy_image_(device_, kb.img, nullptr);
            if (device_ && kb.mem && pfn_free_mem_) pfn_free_mem_(device_, kb.mem, nullptr);
            if (device_ && kb.lbuf && pfn_destroy_buf_) pfn_destroy_buf_(device_, kb.lbuf, nullptr);
            if (device_ && kb.lmem && pfn_free_mem_) pfn_free_mem_(device_, kb.lmem, nullptr);
        }
        kms_bufs_.clear();
        if (device_ && kms_cmd_pool_ && pfn_destroy_cmd_pool_) {
            pfn_destroy_cmd_pool_(device_, kms_cmd_pool_, nullptr);  // frees the per-buffer cmd buffers
        }
        kms_cmd_pool_ = VK_NULL_HANDLE;
        kms_mode_ = false;
        kms_modeset_done_ = false;
    }

    if (instance_) {
        if (surface_ && pfn_destroy_surface_) {
            pfn_destroy_surface_(instance_, surface_, nullptr);
            surface_ = VK_NULL_HANDLE;
        }
        if (acquired_display_ != VK_NULL_HANDLE && pfn_release_display_) {
            pfn_release_display_(phys_, acquired_display_);
            acquired_display_ = VK_NULL_HANDLE;
        }
    }
    if (lease_.lease_fd >= 0) {
        ::close(lease_.lease_fd);
        lease_.lease_fd = -1;
    }
    if (lease_.wl_fd >= 0) {
        ::close(lease_.wl_fd);
        lease_.wl_fd = -1;
    }
    active_.store(false, std::memory_order_release);
    swap_w_ = 0;
    swap_h_ = 0;
}

inline void LinuxDpDirectOutput::LoadProcs() {
    LoadInst(pfn_get_disp_props_, "vkGetPhysicalDeviceDisplayPropertiesKHR");
    LoadInst(pfn_get_disp_planes_, "vkGetPhysicalDeviceDisplayPlanePropertiesKHR");
    LoadInst(pfn_get_plane_displays_, "vkGetDisplayPlaneSupportedDisplaysKHR");
    LoadInst(pfn_get_disp_modes_, "vkGetDisplayModePropertiesKHR");
    LoadInst(pfn_create_disp_mode_, "vkCreateDisplayModeKHR");
    LoadInst(pfn_create_display_surf_, "vkCreateDisplayPlaneSurfaceKHR");
    LoadInst(pfn_destroy_surface_, "vkDestroySurfaceKHR");
    LoadInst(pfn_get_surf_support_, "vkGetPhysicalDeviceSurfaceSupportKHR");
    LoadInst(pfn_get_surf_caps_, "vkGetPhysicalDeviceSurfaceCapabilitiesKHR");
    LoadInst(pfn_get_surf_fmts_, "vkGetPhysicalDeviceSurfaceFormatsKHR");
    LoadInst(pfn_get_surf_present_, "vkGetPhysicalDeviceSurfacePresentModesKHR");
    LoadInst(pfn_get_drm_display_, "vkGetDrmDisplayEXT");
    LoadInst(pfn_acquire_drm_display_, "vkAcquireDrmDisplayEXT");
    LoadInst(pfn_release_display_, "vkReleaseDisplayEXT");

    LoadDev(pfn_dev_wait_idle_, "vkDeviceWaitIdle");
    LoadDev(pfn_create_swapchain_, "vkCreateSwapchainKHR");
    LoadDev(pfn_destroy_swapchain_, "vkDestroySwapchainKHR");
    LoadDev(pfn_get_swap_imgs_, "vkGetSwapchainImagesKHR");
    LoadDev(pfn_acquire_next_, "vkAcquireNextImageKHR");
    LoadDev(pfn_queue_present_, "vkQueuePresentKHR");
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
    LoadDev(pfn_destroy_pipe_, "vkDestroyPipeline");
    LoadDev(pfn_create_buf_, "vkCreateBuffer");
    LoadDev(pfn_destroy_buf_, "vkDestroyBuffer");
    LoadDev(pfn_get_buf_reqs_, "vkGetBufferMemoryRequirements");
    LoadDev(pfn_alloc_mem_, "vkAllocateMemory");
    LoadDev(pfn_free_mem_, "vkFreeMemory");
    LoadDev(pfn_bind_buf_mem_, "vkBindBufferMemory");
    LoadDev(pfn_map_mem_, "vkMapMemory");
    LoadDev(pfn_unmap_mem_, "vkUnmapMemory");
    LoadDev(pfn_create_sem_, "vkCreateSemaphore");
    LoadDev(pfn_destroy_sem_, "vkDestroySemaphore");
    LoadDev(pfn_reset_fences_, "vkResetFences");
    LoadDev(pfn_reset_cmd_buf_, "vkResetCommandBuffer");
    LoadDev(pfn_begin_cmd_buf_, "vkBeginCommandBuffer");
    LoadDev(pfn_end_cmd_buf_, "vkEndCommandBuffer");
    LoadDev(pfn_cmd_barrier_, "vkCmdPipelineBarrier");
    LoadDev(pfn_cmd_begin_rp_, "vkCmdBeginRenderPass");
    LoadDev(pfn_cmd_end_rp_, "vkCmdEndRenderPass");
    LoadDev(pfn_cmd_bind_pipe_, "vkCmdBindPipeline");
    LoadDev(pfn_cmd_bind_desc_, "vkCmdBindDescriptorSets");
    LoadDev(pfn_cmd_push_const_, "vkCmdPushConstants");
    LoadDev(pfn_cmd_set_vp_, "vkCmdSetViewport");
    LoadDev(pfn_cmd_set_sc_, "vkCmdSetScissor");
    LoadDev(pfn_cmd_draw_, "vkCmdDraw");
    LoadDev(pfn_cmd_clear_attachments_, "vkCmdClearAttachments");
    LoadDev(pfn_queue_submit_, "vkQueueSubmit");
    LoadDev(pfn_register_disp_event_, "vkRegisterDisplayEventEXT");
    LoadDev(pfn_wait_fences_, "vkWaitForFences");
    LoadDev(pfn_destroy_fence_, "vkDestroyFence");
    LoadInst(pfn_get_fmt_props2_, "vkGetPhysicalDeviceFormatProperties2");
    LoadDev(pfn_create_image_, "vkCreateImage");
    LoadDev(pfn_destroy_image_, "vkDestroyImage");
    LoadDev(pfn_get_img_reqs_, "vkGetImageMemoryRequirements");
    LoadDev(pfn_bind_img_mem_, "vkBindImageMemory");
    LoadDev(pfn_get_subres_layout_, "vkGetImageSubresourceLayout");
    LoadDev(pfn_get_img_mod_props_, "vkGetImageDrmFormatModifierPropertiesEXT");
    LoadDev(pfn_get_mem_fd_, "vkGetMemoryFdKHR");
    LoadDev(pfn_cmd_copy_img_to_buf_, "vkCmdCopyImageToBuffer");
    LoadDev(pfn_get_mem_fd_props_, "vkGetMemoryFdPropertiesKHR");
    LoadDev(pfn_get_sem_fd_, "vkGetSemaphoreFdKHR");
    LoadDev(pfn_create_cmd_pool_, "vkCreateCommandPool");
    LoadDev(pfn_destroy_cmd_pool_, "vkDestroyCommandPool");
    LoadDev(pfn_alloc_cmd_bufs_, "vkAllocateCommandBuffers");
    LoadDev(pfn_create_fence_, "vkCreateFence");
    LoadDev(pfn_get_fence_status_, "vkGetFenceStatus");
}

inline bool LinuxDpDirectOutput::HasRequiredProcs() const {
    return pfn_get_disp_modes_ && pfn_get_disp_planes_ && pfn_get_plane_displays_ &&
           pfn_create_display_surf_ && pfn_destroy_surface_ && pfn_get_surf_support_ &&
           pfn_get_surf_caps_ && pfn_get_surf_fmts_ && pfn_create_swapchain_ &&
           pfn_destroy_swapchain_ && pfn_get_swap_imgs_ && pfn_acquire_next_ &&
           pfn_queue_present_ && pfn_create_img_view_ && pfn_destroy_img_view_ &&
           pfn_create_sampler_ && pfn_destroy_sampler_ && pfn_create_shader_ &&
           pfn_destroy_shader_ && pfn_create_rp_ && pfn_destroy_rp_ && pfn_create_fb_ &&
           pfn_destroy_fb_ && pfn_create_dsl_ && pfn_destroy_dsl_ && pfn_create_desc_pool_ &&
           pfn_destroy_desc_pool_ && pfn_alloc_desc_ && pfn_update_desc_ &&
           pfn_create_pipe_layout_ && pfn_destroy_pipe_layout_ && pfn_create_gfx_pipes_ &&
           pfn_destroy_pipe_ && pfn_create_buf_ && pfn_destroy_buf_ && pfn_get_buf_reqs_ &&
           pfn_alloc_mem_ && pfn_free_mem_ && pfn_bind_buf_mem_ && pfn_map_mem_ &&
           pfn_unmap_mem_ && pfn_create_sem_ && pfn_destroy_sem_ && pfn_reset_fences_ &&
           pfn_reset_cmd_buf_ && pfn_begin_cmd_buf_ && pfn_end_cmd_buf_ && pfn_cmd_barrier_ &&
           pfn_cmd_begin_rp_ && pfn_cmd_end_rp_ && pfn_cmd_bind_pipe_ && pfn_cmd_bind_desc_ &&
           pfn_cmd_push_const_ && pfn_cmd_set_vp_ && pfn_cmd_set_sc_ && pfn_cmd_draw_ &&
           pfn_queue_submit_;
}
