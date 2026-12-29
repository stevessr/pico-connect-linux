use super::super::*;

impl VulkanNv12Stream {
    /// Submit an imported DMA-BUF slot conversion into the NV12/P010 VRAM buffer without waiting.
    pub fn submit_dmabuf(
        &mut self,
        slot_idx: usize,
        transform: u32,
        y_invert: bool,
        swap_rb: bool,
        groups: Option<[u32; 4]>,
    ) -> Result<()> {
        let slot = self
            .slots
            .get_mut(slot_idx)
            .ok_or_else(|| anyhow::anyhow!("{}", crate::tr_fmt!("invalid DMA-BUF slot {slot_idx}", "无效的 DMA-BUF 槽位 {slot_idx}")))?;
        let image = slot.image;
        let desc_set = slot.desc_set;
        let old_layout = slot.layout;
        slot.layout = VK_IMAGE_LAYOUT_GENERAL;

        self.submit_convert(
            image,
            desc_set,
            old_layout,
            None,
            transform,
            y_invert,
            swap_rb,
            groups,
        )
    }

    /// Convert an imported DMA-BUF slot into the NV12/P010 VRAM buffer.
    #[cfg(test)]
    pub fn convert_dmabuf(
        &mut self,
        slot_idx: usize,
        transform: u32,
        y_invert: bool,
        swap_rb: bool,
        groups: Option<[u32; 4]>,
    ) -> Result<()> {
        self.submit_dmabuf(slot_idx, transform, y_invert, swap_rb, groups)?;
        self.wait_convert()
    }

    /// Upload an SHM pixel buffer and submit conversion into the NV12/P010 VRAM buffer without waiting.
    pub fn submit_shm(
        &mut self,
        pixels: &[u8],
        src_w: u32,
        src_h: u32,
        stride: u32,
        vk_format: u32,
        transform: u32,
        y_invert: bool,
        swap_rb: bool,
    ) -> Result<()> {
        self.ensure_shm_slot(src_w, src_h, stride, vk_format)?;
        let (buf, _, ptr, staging_bytes, _, _, _) = self.shm_staging.unwrap();
        if pixels.len() < staging_bytes as usize {
            bail!("{}", crate::i18n::tr("incomplete SHM frame", "共享内存画面数据不完整"));
        }
        let copy_len = staging_bytes as usize;
        unsafe {
            std::ptr::copy_nonoverlapping(pixels.as_ptr(), ptr, copy_len);
        }
        let image = self.slots[0].image;
        let desc_set = self.slots[0].desc_set;
        let old_layout = self.slots[0].layout;
        self.slots[0].layout = VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL;

        self.submit_convert(
            image,
            desc_set,
            old_layout,
            Some((buf, src_w, src_h, stride)),
            transform,
            y_invert,
            swap_rb,
            None,
        )
    }

    /// Upload an SHM pixel buffer and convert it into the NV12/P010 VRAM buffer.
    #[cfg(test)]
    pub fn convert_shm(
        &mut self,
        pixels: &[u8],
        src_w: u32,
        src_h: u32,
        stride: u32,
        vk_format: u32,
        transform: u32,
        y_invert: bool,
        swap_rb: bool,
    ) -> Result<()> {
        self.submit_shm(pixels, src_w, src_h, stride, vk_format, transform, y_invert, swap_rb)?;
        self.wait_convert()
    }

    pub fn timeline_supported(&self) -> bool {
        self.ctx.timeline_supported
    }

    /// Create and export a Vulkan 1.2 timeline semaphore (`OPAQUE_FD`) for
    /// zero-CPU-wait Vulkan<->CUDA synchronization on this output slot.
    pub fn export_timeline(&mut self) -> Result<OwnedFd> {
        if self.timeline_sem != 0 {
            bail!("timeline semaphore already exported");
        }
        let (Some(create_sem), Some(destroy_sem), Some(get_fd)) = (
            self.ctx.fns.create_semaphore,
            self.ctx.fns.destroy_semaphore,
            self.ctx.fns.get_semaphore_fd_khr,
        ) else {
            bail!("Vulkan timeline semaphore extensions unavailable");
        };
        unsafe {
            let export_ci = VkExportSemaphoreCreateInfo {
                s_type: VK_STRUCTURE_TYPE_EXPORT_SEMAPHORE_CREATE_INFO,
                handle_types: VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD_BIT,
                ..Default::default()
            };
            let type_ci = VkSemaphoreTypeCreateInfo {
                s_type: VK_STRUCTURE_TYPE_SEMAPHORE_TYPE_CREATE_INFO,
                p_next: (&export_ci as *const VkExportSemaphoreCreateInfo).cast(),
                semaphore_type: VK_SEMAPHORE_TYPE_TIMELINE,
                initial_value: 0,
            };
            let ci = VkSemaphoreCreateInfo {
                s_type: VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO,
                p_next: (&type_ci as *const VkSemaphoreTypeCreateInfo).cast(),
                flags: 0,
            };
            let mut sem: VkSemaphore = 0;
            let rc = create_sem(self.ctx.device, &ci, std::ptr::null(), &mut sem);
            if rc != VK_SUCCESS || sem == 0 {
                bail!("vkCreateSemaphore(timeline) failed: {rc}");
            }
            let get = VkSemaphoreGetFdInfoKHR {
                s_type: VK_STRUCTURE_TYPE_SEMAPHORE_GET_FD_INFO_KHR,
                semaphore: sem,
                handle_type: VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD_BIT,
                ..Default::default()
            };
            let mut raw_fd: i32 = -1;
            let rc = get_fd(self.ctx.device, &get, &mut raw_fd);
            if rc != VK_SUCCESS || raw_fd < 0 {
                destroy_sem(self.ctx.device, sem, std::ptr::null());
                bail!("vkGetSemaphoreFdKHR failed: {rc}");
            }
            self.timeline_sem = sem;
            Ok(OwnedFd::from_raw_fd(raw_fd))
        }
    }

    pub fn last_timeline_value(&self) -> u64 {
        self.timeline_val.get()
    }

    pub fn set_timeline_wait(&self, val: u64) {
        self.timeline_wait.set(val);
    }

    /// Export the DMA-BUF's current implicit write fence as a `sync_file` and
    /// import it into this stream's binary acquire semaphore so Vulkan waits
    /// on the GPU without stalling the CPU in `poll()`.
    pub fn import_dmabuf_sync_fd(&self, dmabuf_fd: std::os::fd::RawFd) -> bool {
        if self.acquire_sem == 0 {
            return false;
        }
        let Some(import_fd) = self.ctx.fns.import_semaphore_fd_khr else {
            return false;
        };
        let mut info = DmaBufExportSyncFile {
            flags: DMA_BUF_SYNC_READ,
            fd: -1,
        };
        let rc = unsafe { libc::ioctl(dmabuf_fd, DMA_BUF_IOCTL_EXPORT_SYNC_FILE, &mut info) };
        if rc != 0 || info.fd < 0 {
            return false;
        }
        let import_info = VkImportSemaphoreFdInfoKHR {
            s_type: VK_STRUCTURE_TYPE_IMPORT_SEMAPHORE_FD_INFO_KHR,
            p_next: std::ptr::null(),
            semaphore: self.acquire_sem,
            flags: VK_SEMAPHORE_IMPORT_TEMPORARY_BIT,
            handle_type: VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT,
            fd: info.fd,
        };
        let vrc = unsafe { import_fd(self.ctx.device, &import_info) };
        if vrc != VK_SUCCESS {
            unsafe { libc::close(info.fd) };
            self.acquire_sem_armed.set(false);
            return false;
        }
        // Vulkan owns info.fd on success.
        self.acquire_sem_armed.set(true);
        true
    }

    /// Wait up to `timeout` for the submitted conversion fence.
    /// Returns `Ok(true)` once complete, `Ok(false)` on `VK_TIMEOUT`.
    pub fn wait_convert_timeout(&self, timeout: std::time::Duration) -> Result<bool> {
        if !self.submitted.get() {
            return Ok(true);
        }
        const VK_TIMEOUT: i32 = 2;
        let ns = timeout.as_nanos().min(u64::MAX as u128) as u64;
        let rc = unsafe { (self.ctx.fns.wait_for_fences)(self.ctx.device, 1, &self.fence, 1, ns) };
        if rc == VK_SUCCESS {
            self.submitted.set(false);
            self.output_external.set(true);
            Ok(true)
        } else if rc == VK_TIMEOUT {
            Ok(false)
        } else {
            bail!("{}", crate::tr_fmt!("vkWaitForFences failed: {rc}", "vkWaitForFences 调用失败：{rc}"));
        }
    }

    /// Wait indefinitely for the submitted conversion fence to complete.
    pub fn wait_convert(&self) -> Result<()> {
        if !self.submitted.get() {
            return Ok(());
        }
        let rc = unsafe { (self.ctx.fns.wait_for_fences)(self.ctx.device, 1, &self.fence, 1, u64::MAX) };
        if rc != VK_SUCCESS {
            bail!("{}", crate::tr_fmt!("vkWaitForFences failed: {rc}", "vkWaitForFences 调用失败：{rc}"));
        }
        self.submitted.set(false);
        self.output_external.set(true);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn submit_convert(
        &self,
        image: VkImage,
        desc_set: VkDescriptorSet,
        old_layout: u32,
        shm_upload: Option<(VkBuffer, u32, u32, u32)>,
        transform: u32,
        y_invert: bool,
        swap_rb: bool,
        groups: Option<[u32; 4]>,
    ) -> Result<()> {
        let p010_flag = if self.bit_depth_10 { 32u32 } else { 0u32 };
        let params = PushParams {
            dst_w: self.dst_w,
            dst_h: self.dst_h,
            padded_w: self.padded_w,
            y_stride: self.y_stride,
            transform,
            y_invert: u32::from(y_invert),
            swap_rb: u32::from(swap_rb) | self.color_flags | p010_flag,
        };
        if self.submitted.get() {
            self.wait_convert()?;
        }
        unsafe {
            (self.ctx.fns.reset_fences)(self.ctx.device, 1, &self.fence);
            (self.ctx.fns.reset_command_buffer)(self.cmd_buf, 0);
            let bi = VkCommandBufferBeginInfo {
                s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
                flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
                ..Default::default()
            };
            let rc = (self.ctx.fns.begin_command_buffer)(self.cmd_buf, &bi);
            if rc != VK_SUCCESS {
                bail!("{}", crate::tr_fmt!("vkBeginCommandBuffer failed: {rc}", "vkBeginCommandBuffer 调用失败：{rc}"));
            }

            let output_external = self.output_external.get();
            let acquire_dst = VkBufferMemoryBarrier {
                s_type: 44,
                dst_access_mask: VK_ACCESS_SHADER_WRITE_BIT,
                src_queue_family_index: VK_QUEUE_FAMILY_EXTERNAL,
                dst_queue_family_index: self.ctx.queue_family,
                buffer: self.dst_buffer,
                size: VK_WHOLE_SIZE,
                ..Default::default()
            };
            let (buf_acquire_cnt, buf_acquire_ptr) = if output_external {
                (1u32, (&acquire_dst as *const VkBufferMemoryBarrier).cast())
            } else {
                (0u32, std::ptr::null())
            };
            if let Some((buf, w, h, stride)) = shm_upload {
                let to_dst = VkImageMemoryBarrier {
                    s_type: VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                    src_access_mask: 0,
                    dst_access_mask: VK_ACCESS_TRANSFER_WRITE_BIT,
                    old_layout,
                    new_layout: VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                    src_queue_family_index: VK_QUEUE_FAMILY_IGNORED,
                    dst_queue_family_index: VK_QUEUE_FAMILY_IGNORED,
                    image,
                    subresource_range: VkImageSubresourceRange {
                        aspect_mask: VK_IMAGE_ASPECT_COLOR_BIT,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    },
                    ..Default::default()
                };
                // Merge optional CUDA->Vulkan output buffer acquire with the
                // initial image transition into a single pipeline barrier.
                let dst_stages = if output_external {
                    VK_PIPELINE_STAGE_TRANSFER_BIT | VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT
                } else {
                    VK_PIPELINE_STAGE_TRANSFER_BIT
                };
                (self.ctx.fns.cmd_pipeline_barrier)(
                    self.cmd_buf,
                    VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                    dst_stages,
                    0,
                    0,
                    std::ptr::null(),
                    buf_acquire_cnt,
                    buf_acquire_ptr,
                    1,
                    &to_dst,
                );
                let copy = VkBufferImageCopy {
                    buffer_offset: 0,
                    buffer_row_length: stride / 4,
                    buffer_image_height: h,
                    image_subresource: VkImageSubresourceLayers {
                        aspect_mask: VK_IMAGE_ASPECT_COLOR_BIT,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    },
                    image_offset: [0, 0, 0],
                    image_extent: VkExtent3D {
                        width: w,
                        height: h,
                        depth: 1,
                    },
                };
                (self.ctx.fns.cmd_copy_buffer_to_image)(
                    self.cmd_buf,
                    buf,
                    image,
                    VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                    1,
                    &copy,
                );
                let to_read = VkImageMemoryBarrier {
                    s_type: VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                    src_access_mask: VK_ACCESS_TRANSFER_WRITE_BIT,
                    dst_access_mask: VK_ACCESS_SHADER_READ_BIT,
                    old_layout: VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                    new_layout: VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
                    src_queue_family_index: VK_QUEUE_FAMILY_IGNORED,
                    dst_queue_family_index: VK_QUEUE_FAMILY_IGNORED,
                    image,
                    subresource_range: to_dst.subresource_range,
                    ..Default::default()
                };
                (self.ctx.fns.cmd_pipeline_barrier)(
                    self.cmd_buf,
                    VK_PIPELINE_STAGE_TRANSFER_BIT,
                    VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                    0,
                    0,
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    1,
                    &to_read,
                );
            } else {
                // Single merged acquire barrier for both the DMA-BUF source
                // image (FOREIGN -> queue) and optional exported output buffer.
                let barrier = VkImageMemoryBarrier {
                    s_type: VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                    src_access_mask: 0,
                    dst_access_mask: VK_ACCESS_SHADER_READ_BIT,
                    old_layout,
                    new_layout: VK_IMAGE_LAYOUT_GENERAL,
                    src_queue_family_index: VK_QUEUE_FAMILY_FOREIGN,
                    dst_queue_family_index: self.ctx.queue_family,
                    image,
                    subresource_range: VkImageSubresourceRange {
                        aspect_mask: VK_IMAGE_ASPECT_COLOR_BIT,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    },
                    ..Default::default()
                };
                (self.ctx.fns.cmd_pipeline_barrier)(
                    self.cmd_buf,
                    VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                    VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                    0,
                    0,
                    std::ptr::null(),
                    buf_acquire_cnt,
                    buf_acquire_ptr,
                    1,
                    &barrier,
                );
            }

            (self.ctx.fns.cmd_bind_pipeline)(self.cmd_buf, 1 /* COMPUTE */, self.ctx.pipeline);
            (self.ctx.fns.cmd_bind_descriptor_sets)(
                self.cmd_buf,
                1,
                self.ctx.pipeline_layout,
                0,
                1,
                &desc_set,
                0,
                std::ptr::null(),
            );
            (self.ctx.fns.cmd_push_constants)(
                self.cmd_buf,
                self.ctx.pipeline_layout,
                VK_SHADER_STAGE_COMPUTE_BIT,
                0,
                std::mem::size_of::<PushParams>() as u32,
                (&params as *const PushParams).cast(),
            );
            // Workgroup is local_size(16, 4): each thread writes 4x2 pixels -> 64x8 tile.
            let full_x = self.padded_w.div_ceil(64);
            let full_y = self.dst_h.div_ceil(8);
            // Partial writes are safe only once the complete NV12 image exists.
            if let Some([x, y, nx, ny]) = groups.filter(|[x, y, nx, ny]|
                self.output_external.get() && *nx > 0 && *ny > 0 &&
                x.saturating_add(*nx) <= full_x && y.saturating_add(*ny) <= full_y) {
                (self.ctx.fns.cmd_dispatch_base)(self.cmd_buf, x, y, 0, nx, ny, 1);
            } else {
                (self.ctx.fns.cmd_dispatch)(self.cmd_buf, full_x, full_y, 1);
            }

            // Return the captured image to the foreign producer and the NV12
            // output to CUDA in a single merged release barrier; the caller
            // waits for this fence (or timeline semaphore) before reuse/NVENC.
            let release_img = VkImageMemoryBarrier {
                s_type: VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                src_access_mask: VK_ACCESS_SHADER_READ_BIT,
                old_layout: VK_IMAGE_LAYOUT_GENERAL,
                new_layout: VK_IMAGE_LAYOUT_GENERAL,
                src_queue_family_index: self.ctx.queue_family,
                dst_queue_family_index: VK_QUEUE_FAMILY_FOREIGN,
                image,
                subresource_range: VkImageSubresourceRange {
                    aspect_mask: VK_IMAGE_ASPECT_COLOR_BIT,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                },
                ..Default::default()
            };
            let release_buf = VkBufferMemoryBarrier {
                s_type: 44,
                src_access_mask: VK_ACCESS_SHADER_WRITE_BIT,
                src_queue_family_index: self.ctx.queue_family,
                dst_queue_family_index: VK_QUEUE_FAMILY_EXTERNAL,
                buffer: self.dst_buffer,
                size: VK_WHOLE_SIZE,
                ..Default::default()
            };
            let (img_rel_cnt, img_rel_ptr) = if shm_upload.is_none() {
                (1u32, &release_img as *const VkImageMemoryBarrier)
            } else {
                (0u32, std::ptr::null())
            };
            (self.ctx.fns.cmd_pipeline_barrier)(
                self.cmd_buf,
                VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT,
                0,
                0,
                std::ptr::null(),
                1,
                (&release_buf as *const VkBufferMemoryBarrier).cast(),
                img_rel_cnt,
                img_rel_ptr,
            );

            let rc = (self.ctx.fns.end_command_buffer)(self.cmd_buf);
            if rc != VK_SUCCESS {
                bail!("{}", crate::tr_fmt!("vkEndCommandBuffer failed: {rc}", "vkEndCommandBuffer 调用失败：{rc}"));
            }

            let wait_val = self.timeline_wait.get();
            let signal_val = if self.timeline_sem != 0 {
                self.timeline_val.get().max(wait_val) + 1
            } else {
                0
            };
            let mut wait_sems = [0u64; 2];
            let mut wait_stages = [0u32; 2];
            let mut wait_vals = [0u64; 2];
            let mut wait_count = 0usize;
            if self.timeline_sem != 0 && wait_val > 0 {
                wait_sems[wait_count] = self.timeline_sem;
                wait_stages[wait_count] = VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT;
                wait_vals[wait_count] = wait_val;
                wait_count += 1;
            }
            if shm_upload.is_none() && self.acquire_sem_armed.replace(false) && self.acquire_sem != 0 {
                wait_sems[wait_count] = self.acquire_sem;
                wait_stages[wait_count] = VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT;
                wait_vals[wait_count] = 0; // Ignored for binary semaphores per Vulkan 1.2 spec
                wait_count += 1;
            }
            let tl_info = VkTimelineSemaphoreSubmitInfo {
                s_type: VK_STRUCTURE_TYPE_TIMELINE_SEMAPHORE_SUBMIT_INFO,
                p_next: std::ptr::null(),
                wait_semaphore_value_count: wait_count as u32,
                p_wait_semaphore_values: if wait_count > 0 { wait_vals.as_ptr() } else { std::ptr::null() },
                signal_semaphore_value_count: 1,
                p_signal_semaphore_values: &signal_val,
            };
            let si = VkSubmitInfo {
                s_type: VK_STRUCTURE_TYPE_SUBMIT_INFO,
                p_next: if self.timeline_sem != 0 {
                    (&tl_info as *const VkTimelineSemaphoreSubmitInfo).cast()
                } else {
                    std::ptr::null()
                },
                wait_semaphore_count: wait_count as u32,
                p_wait_semaphores: if wait_count > 0 { wait_sems.as_ptr() } else { std::ptr::null() },
                p_wait_dst_stage_mask: if wait_count > 0 { wait_stages.as_ptr() } else { std::ptr::null() },
                command_buffer_count: 1,
                p_command_buffers: &self.cmd_buf,
                signal_semaphore_count: u32::from(self.timeline_sem != 0),
                p_signal_semaphores: if self.timeline_sem != 0 {
                    &self.timeline_sem
                } else {
                    std::ptr::null()
                },
            };
            {
                let q = self.ctx.queues[self.queue_index].lock().unwrap();
                let rc = (self.ctx.fns.queue_submit)(*q, 1, &si, self.fence);
                if rc != VK_SUCCESS {
                    bail!("{}", crate::tr_fmt!("vkQueueSubmit failed: {rc}", "vkQueueSubmit 调用失败：{rc}"));
                }
                self.submitted.set(true);
                self.output_external.set(true);
                if self.timeline_sem != 0 {
                    self.timeline_val.set(signal_val);
                }
            }
            Ok(())
        }
    }
}
