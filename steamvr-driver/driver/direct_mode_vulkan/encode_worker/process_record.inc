// ProcessEncodeJobLocked() command recording: descriptors, acquire barriers, fused/copy/AADT/blit/4-BPP (part 3/4 of encode_worker.inc).
// Continuation of process_setup.inc; continues in process_submit.inc; included in order by ../encode_worker.inc.

    const bool use_dmabuf_sync = use_dmabuf && dmabuf_sync_sems_[dmabuf_slot] &&
        dmabuf_fences_[dmabuf_slot] && dmabuf_cmd_bufs_[dmabuf_slot] && pfn_get_sem_fd_;
    const VkCommandBuffer active_cmd = use_dmabuf_sync ? dmabuf_cmd_bufs_[dmabuf_slot] : cmd_buf_;
    const VkFence active_fence = use_dmabuf_sync ? dmabuf_fences_[dmabuf_slot] : fence_;
    if (use_dmabuf_sync && dmabuf_fence_inflight_[dmabuf_slot]) {
        const VkResult wr = pfn_wait_fences_(device_, 1, &active_fence, VK_TRUE, 200'000'000ULL);
        if (wr != VK_SUCCESS) return false;
        dmabuf_fence_inflight_[dmabuf_slot] = false;
    } else if (!use_dmabuf_sync && (use_fused || use_aadt)) {
        // Guard against a prior async DMA-BUF submit on the same descriptor slot before mutating it.
        const unsigned guard_slot = use_fused ? ((use_dmabuf && dmabuf_is_nv12) ? dmabuf_slot : encode_slot) : 0u;
        if (dmabuf_fence_inflight_[guard_slot] && dmabuf_fences_[guard_slot]) {
            const VkResult wr = pfn_wait_fences_(device_, 1, &dmabuf_fences_[guard_slot], VK_TRUE, 200'000'000ULL);
            if (wr != VK_SUCCESS) return false;
            dmabuf_fence_inflight_[guard_slot] = false;
        }
    }

    VkDescriptorSet selected_aadt_l[kMaxStreamLayers]{};
    VkDescriptorSet selected_aadt_r[kMaxStreamLayers]{};
    if (use_aadt) {
        const unsigned aadt_slot = use_dmabuf_sync ? dmabuf_slot : 0u;
        VkDescriptorImageInfo dii[kMaxStreamLayers * 2u]{};
        VkWriteDescriptorSet writes[kMaxStreamLayers * 2u]{};
        uint32_t write_count = 0;
        for (uint32_t li = 0; li < aadt_layer_cnt; ++li) {
            const AadtDescKey key{resolved_layers[li].view_l, resolved_layers[li].view_r};
            const auto res = aadt_desc_cache_[aadt_slot][li].Acquire(key);
            selected_aadt_l[li] = aadt_dsets_[aadt_slot][li][res.index][0];
            selected_aadt_r[li] = aadt_dsets_[aadt_slot][li][res.index][1];
            if (!res.hit) {
                if (!res.was_valid || res.prev_key.view_l != key.view_l) {
                    const uint32_t wi = write_count++;
                    dii[wi] = {aadt_sampler_, key.view_l, VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL};
                    writes[wi].sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET;
                    writes[wi].dstSet = selected_aadt_l[li];
                    writes[wi].dstBinding = 0;
                    writes[wi].descriptorCount = 1;
                    writes[wi].descriptorType = VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER;
                    writes[wi].pImageInfo = &dii[wi];
                }
                if (!res.was_valid || res.prev_key.view_r != key.view_r) {
                    const uint32_t wi = write_count++;
                    dii[wi] = {aadt_sampler_, key.view_r, VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL};
                    writes[wi].sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET;
                    writes[wi].dstSet = selected_aadt_r[li];
                    writes[wi].dstBinding = 0;
                    writes[wi].descriptorCount = 1;
                    writes[wi].descriptorType = VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER;
                    writes[wi].pImageInfo = &dii[wi];
                }
            }
        }
        if (write_count > 0) {
            pfn_update_desc_(device_, write_count, writes, 0, nullptr);
        }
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
    const bool sample_ts = timestamp_pool_ && !use_dmabuf_sync &&
        (tuning || adapt_frame || ((ts_frame_counter_++ & 15u) == 0u));
    if(sample_ts) {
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
    const bool need_nvenc_buf_acquire = use_nvenc && !use_fused && nvenc_external_owned_[0];
    VkBufferMemoryBarrier nvenc_acquire{};
    VkPipelineStageFlags acq_dst_stage = work_stage;
    uint32_t acq_buf_count = 0;
    if (need_nvenc_buf_acquire) {
        nvenc_acquire.sType = VK_STRUCTURE_TYPE_BUFFER_MEMORY_BARRIER;
        nvenc_acquire.dstAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT;
        nvenc_acquire.srcQueueFamilyIndex = VK_QUEUE_FAMILY_EXTERNAL;
        nvenc_acquire.dstQueueFamilyIndex = queue_family_;
        nvenc_acquire.buffer = nvenc_export_buf_;
        nvenc_acquire.size = VK_WHOLE_SIZE;
        acq_dst_stage |= VK_PIPELINE_STAGE_TRANSFER_BIT;
        acq_buf_count = 1;
    }
    pfn_cmd_barrier_(cmd_buf_, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                     acq_dst_stage, 0, 0, nullptr, acq_buf_count,
                     acq_buf_count ? &nvenc_acquire : nullptr, barrier_count, to_src);

    uint32_t out_shm_format = 1u; // RGBA8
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
            // Match the COMPUTE_SHADER_BIT timeline wait stage on the QFOT acquire.
            pfn_cmd_barrier_(cmd_buf_, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, 0, 0, nullptr, 1, &acquire, 0, nullptr);
        }
        // Per-(slot, eye) LRU descriptor pool: keeps all 3 rotating SteamVR swapchain views
        // (plus overlay combinations) resident across 2 ping-pong target slots (0 steady-state writes).
        VkDescriptorBufferInfo storage{target_buf, 0, VK_WHOLE_SIZE};
        VkDescriptorImageInfo images[2][kFusedNv12Layers]{};
        VkWriteDescriptorSet writes[6]{};
        VkDescriptorBufferInfo axes[2]{};
        VkDescriptorSet selected_fused_sets[2]{};
        uint32_t write_count = 0;
        for (uint32_t eye = 0; eye < 2; ++eye) {
            FusedDescKey key{};
            key.buffer = target_buf;
            for (uint32_t li = 0; li < kFusedNv12Layers; ++li) {
                key.views[li] = fused_views[eye][li < resolved_cnt ? li : 0];
            }
            auto& cache = fused_desc_cache_[target_slot][eye];
            const auto res = cache.Acquire(key);
            selected_fused_sets[eye] = fused_sets_[target_slot][eye][res.index];
            if (!res.hit) {
                if (!res.was_valid || res.prev_key.views != key.views) {
                    for (uint32_t li = 0; li < kFusedNv12Layers; ++li) {
                        images[eye][li] = {aadt_sampler_, key.views[li], VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL};
                    }
                    auto& w = writes[write_count++];
                    w.sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET;
                    w.dstSet = selected_fused_sets[eye];
                    w.dstBinding = 0;
                    w.descriptorCount = kFusedNv12Layers;
                    w.descriptorType = VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER;
                    w.pImageInfo = images[eye];
                }
                if (!res.was_valid || res.prev_key.buffer != key.buffer) {
                    auto& w = writes[write_count++];
                    w.sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET;
                    w.dstSet = selected_fused_sets[eye];
                    w.dstBinding = 1;
                    w.descriptorCount = 1;
                    w.descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_BUFFER;
                    w.pBufferInfo = &storage;
                }
                if (!cache.IsInitialized(res.index)) {
                    axes[eye] = {fused_axis_buf_, VkDeviceSize(eye) * pico_nv12::kAxisBytes, pico_nv12::kAxisBytes};
                    auto& w = writes[write_count++];
                    w.sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET;
                    w.dstSet = selected_fused_sets[eye];
                    w.dstBinding = 2;
                    w.descriptorCount = 1;
                    w.descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_BUFFER;
                    w.pBufferInfo = &axes[eye];
                    cache.MarkInitialized(res.index);
                }
            }
        }
        if (write_count) {
            pfn_update_desc_(device_, write_count, writes, 0, nullptr);
            fused_desc_writes_ += write_count;
        }
        if (sample_ts) pfn_write_timestamp_(cmd_buf_, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, timestamp_pool_, 2);

        StreamNv12Push pcs[2]{};
        bool need_lut[2]{};
        for (uint32_t eye = 0; eye < 2; ++eye) {
            const float* gaze = eye ? used_gaze_r : used_gaze_l;
            auto& pc = pcs[eye];
            for (uint32_t li = 0; li < resolved_cnt; ++li) {
                const auto& layer = resolved_layers[li];
                const auto& bounds = eye ? layer.right_bounds : layer.left_bounds;
                const auto format = eye ? layer.tr.format : layer.tl.format;
                bool u = std::fabs(bounds.uMax - bounds.uMin) > 1e-4f;
                bool v = std::fabs(bounds.vMax - bounds.vMin) > 1e-4f;
                pc.bounds[li][0] = u ? bounds.uMin : 0.0f;
                pc.bounds[li][1] = u ? bounds.uMax : 1.0f;
                pc.bounds[li][2] = v ? bounds.vMin : 0.0f;
                pc.bounds[li][3] = v ? bounds.vMax : 1.0f;
                pc.decode_srgb[li] = (format == VK_FORMAT_R8G8B8A8_UNORM ||
                    format == VK_FORMAT_B8G8R8A8_UNORM || format == VK_FORMAT_A8B8G8R8_UNORM_PACK32) ? 1 : 0;
            }
            pc.gaze[0] = gaze[0]; pc.gaze[1] = gaze[1];
            pc.large_size = aadt_large ? 1 : 0;
            pc.aadt_mode = static_cast<int32_t>(aadt_mode);
            pc.layer_count = resolved_cnt;
            pc.sample_quality = sample_quality;
            pc.anisotropic = fused_anisotropic_ ? 1u : 0u;
            pc.width = eye_w; pc.height = eye_h; pc.pitch = fused_pitch;
            pc.base_words = eye * fused_layout.eye_words;
            axis_pending[eye] = pico_nv12::AxisKey::Make(eye_w, eye_h, aadt_mode, pc.large_size, pc.gaze[0], pc.gaze[1]);
            pc.use_lut = fused_lut_pipe_ && axis_pending[eye].Valid() && aadt_mode != 2;
            if (pc.use_lut) {
                if (!(axis_pending[eye] == fused_axis_keys_[eye])) {
                    need_lut[eye] = true;
                } else {
                    ++axis_lut_hits_;
                }
            }
        }

        // Phase 1: build any needed axis LUT(s) with one pre-barrier and one post-barrier.
        if (need_lut[0] || need_lut[1]) {
            VkBufferMemoryBarrier lut_bar{VK_STRUCTURE_TYPE_BUFFER_MEMORY_BARRIER};
            lut_bar.srcAccessMask = VK_ACCESS_SHADER_READ_BIT | VK_ACCESS_SHADER_WRITE_BIT;
            lut_bar.dstAccessMask = VK_ACCESS_SHADER_WRITE_BIT;
            lut_bar.srcQueueFamilyIndex = lut_bar.dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
            lut_bar.buffer = fused_axis_buf_;
            if (need_lut[0] && need_lut[1]) {
                lut_bar.offset = 0;
                lut_bar.size = 2u * pico_nv12::kAxisBytes;
            } else {
                lut_bar.offset = need_lut[1] ? pico_nv12::kAxisBytes : 0;
                lut_bar.size = pico_nv12::kAxisBytes;
            }
            pfn_cmd_barrier_(cmd_buf_, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, 0, 0, nullptr, 1, &lut_bar, 0, nullptr);
            pfn_cmd_bind_pipe_(cmd_buf_, VK_PIPELINE_BIND_POINT_COMPUTE, fused_lut_pipe_);
            const uint32_t lut_groups = (eye_w + eye_h + 63u) / 64u;
            for (uint32_t eye = 0; eye < 2; ++eye) {
                if (!need_lut[eye]) continue;
                pfn_cmd_bind_desc_(cmd_buf_, VK_PIPELINE_BIND_POINT_COMPUTE, fused_layout_,
                    0, 1, &selected_fused_sets[eye], 0, nullptr);
                pfn_cmd_push_const_(cmd_buf_, fused_layout_, VK_SHADER_STAGE_COMPUTE_BIT,
                    0, sizeof(pcs[eye]), &pcs[eye]);
                pfn_cmd_dispatch_(cmd_buf_, lut_groups, 1, 1);
                fused_axis_keys_[eye] = {}; // publish only after successful fence
                axis_generated[eye] = true;
                ++axis_lut_builds_;
            }
            lut_bar.srcAccessMask = VK_ACCESS_SHADER_WRITE_BIT;
            lut_bar.dstAccessMask = VK_ACCESS_SHADER_READ_BIT;
            pfn_cmd_barrier_(cmd_buf_, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, 0, 0, nullptr, 1, &lut_bar, 0, nullptr);
        }

        // Phase 2: bind sample_pipe once and dispatch Eye 0 and Eye 1 back-to-back with no barrier.
        const VkPipeline sample_pipe = frame_variant ? SelectFusedVariantLocked(aadt_mode, frame_variant) :
            SelectFusedPipelineLocked(resolved_cnt, aadt_mode);
        pfn_cmd_bind_pipe_(cmd_buf_, VK_PIPELINE_BIND_POINT_COMPUTE, sample_pipe);
        const uint32_t sample_gx = (eye_w + fused_tile_w_ - 1u) / fused_tile_w_;
        const uint32_t sample_gy = (eye_h + fused_tile_h_ - 1u) / fused_tile_h_;
        for (uint32_t eye = 0; eye < 2; ++eye) {
            pfn_cmd_bind_desc_(cmd_buf_, VK_PIPELINE_BIND_POINT_COMPUTE, fused_layout_,
                0, 1, &selected_fused_sets[eye], 0, nullptr);
            pfn_cmd_push_const_(cmd_buf_, fused_layout_, VK_SHADER_STAGE_COMPUTE_BIT,
                0, sizeof(pcs[eye]), &pcs[eye]);
            pfn_cmd_dispatch_(cmd_buf_, sample_gx, sample_gy, 1);
        }
        if(sample_ts)pfn_write_timestamp_(cmd_buf_,VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,timestamp_pool_,3);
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
                               0, 1, &selected_aadt_l[li], 0, nullptr);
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
                               0, 1, &selected_aadt_r[li], 0, nullptr);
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
