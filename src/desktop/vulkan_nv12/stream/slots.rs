use super::super::*;
use super::ImportedImage;

impl VulkanNv12Stream {
    #[cfg(test)]
    pub fn add_dmabuf_slot(
        &mut self,
        dmabuf_fd: BorrowedFd<'_>,
        src_w: u32,
        src_h: u32,
        stride: u32,
        offset: u32,
        modifier: u64,
        vk_format: u32,
    ) -> Result<usize> {
        self.add_dmabuf_slot_planes(&[(dmabuf_fd, stride, offset)], src_w, src_h, modifier, vk_format)
    }

    pub fn add_dmabuf_slot_planes(
        &mut self,
        planes: &[(BorrowedFd<'_>, u32, u32)],
        src_w: u32,
        src_h: u32,
        modifier: u64,
        vk_format: u32,
    ) -> Result<usize> {
        if planes.is_empty() || planes.len() > 4 {
            bail!("unsupported DMA-BUF plane count: {}", planes.len());
        }
        unsafe {
            let mut primary_stat: Option<(u64, u64)> = None;
            let mut layouts = [VkSubresourceLayout::default(); 4];
            for (idx, &(fd, stride, offset)) in planes.iter().enumerate() {
                let mut st: libc::stat = std::mem::zeroed();
                if libc::fstat(fd.as_raw_fd(), &mut st) != 0 {
                    bail!("{}", crate::i18n::tr("DMA-BUF fstat failed", "DMA-BUF fstat 调用失败"));
                }
                let id = (st.st_dev, st.st_ino);
                match primary_stat {
                    None => primary_stat = Some(id),
                    Some(first) if first != id => {
                        bail!("disjoint multi-object DMA-BUF planes not supported");
                    }
                    Some(_) => {}
                }
                layouts[idx] = VkSubresourceLayout {
                    offset: u64::from(offset),
                    size: 0,
                    row_pitch: u64::from(stride),
                    array_pitch: 0,
                    depth_pitch: 0,
                };
            }
            let dup_fd = libc::fcntl(planes[0].0.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0);
            if dup_fd < 0 {
                bail!("{}", crate::i18n::tr("fcntl(F_DUPFD_CLOEXEC) on dmabuf failed", "DMA-BUF 的 fcntl(F_DUPFD_CLOEXEC) 调用失败"));
            }
            let mod_ci = VkImageDrmFormatModifierExplicitCreateInfoEXT {
                s_type: VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_EXPLICIT_CREATE_INFO_EXT,
                drm_format_modifier: modifier,
                drm_format_modifier_plane_count: planes.len() as u32,
                p_plane_layouts: layouts.as_ptr(),
                ..Default::default()
            };
            let emici = VkExternalMemoryImageCreateInfo {
                s_type: VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO,
                p_next: (&mod_ci as *const VkImageDrmFormatModifierExplicitCreateInfoEXT).cast(),
                handle_types: VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
            };
            let ici = VkImageCreateInfo {
                s_type: VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
                p_next: (&emici as *const VkExternalMemoryImageCreateInfo).cast(),
                image_type: VK_IMAGE_TYPE_2D,
                format: vk_format,
                extent: VkExtent3D {
                    width: src_w,
                    height: src_h,
                    depth: 1,
                },
                mip_levels: 1,
                array_layers: 1,
                samples: VK_SAMPLE_COUNT_1_BIT,
                tiling: VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT,
                usage: VK_IMAGE_USAGE_SAMPLED_BIT,
                sharing_mode: VK_SHARING_MODE_EXCLUSIVE,
                initial_layout: VK_IMAGE_LAYOUT_UNDEFINED,
                ..Default::default()
            };
            let mut image: VkImage = 0;
            let rc = (self.ctx.fns.create_image)(self.ctx.device, &ici, std::ptr::null(), &mut image);
            if rc != VK_SUCCESS {
                libc::close(dup_fd);
                bail!("{}", crate::tr_fmt!("vkCreateImage(DMABUF) failed: {rc}", "vkCreateImage(DMABUF) 调用失败：{rc}"));
            }

            let mut req = VkMemoryRequirements::default();
            (self.ctx.fns.get_image_memory_requirements)(self.ctx.device, image, &mut req);
            let mut fd_props = VkMemoryFdPropertiesKHR {
                s_type: VK_STRUCTURE_TYPE_MEMORY_FD_PROPERTIES_KHR,
                ..Default::default()
            };
            let rc = (self.ctx.fns.get_memory_fd_properties_khr)(
                self.ctx.device,
                VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
                dup_fd,
                &mut fd_props,
            );
            if rc != VK_SUCCESS {
                (self.ctx.fns.destroy_image)(self.ctx.device, image, std::ptr::null());
                libc::close(dup_fd);
                bail!("{}", crate::tr_fmt!("vkGetMemoryFdPropertiesKHR(DMABUF) failed: {rc}", "vkGetMemoryFdPropertiesKHR(DMABUF) 调用失败：{rc}"));
            }
            let comb = req.memory_type_bits & fd_props.memory_type_bits;
            if comb == 0 {
                (self.ctx.fns.destroy_image)(self.ctx.device, image, std::ptr::null());
                libc::close(dup_fd);
                bail!("{}", crate::i18n::tr("no compatible memory type for imported DMA-BUF", "导入的 DMA-BUF 没有兼容的内存类型"));
            }
            let mt = comb.trailing_zeros();
            // Linux DMA-BUFs expose allocation size through SEEK_END.
            let allocation = libc::lseek(dup_fd, 0, libc::SEEK_END);
            if allocation < 0 || (allocation as u64) < req.size {
                (self.ctx.fns.destroy_image)(self.ctx.device, image, std::ptr::null());
                libc::close(dup_fd);
                bail!("{}", crate::i18n::tr("invalid DMA-BUF allocation size", "DMA-BUF 分配大小无效"));
            }
            let _ = libc::lseek(dup_fd, 0, libc::SEEK_SET);

            let import_fd = VkImportMemoryFdInfoKHR {
                s_type: VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR,
                handle_type: VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
                fd: dup_fd,
                ..Default::default()
            };
            let ded = VkMemoryDedicatedAllocateInfo {
                s_type: VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO,
                p_next: (&import_fd as *const VkImportMemoryFdInfoKHR).cast(),
                image,
                ..Default::default()
            };
            let mai = VkMemoryAllocateInfo {
                s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
                p_next: (&ded as *const VkMemoryDedicatedAllocateInfo).cast(),
                allocation_size: allocation as u64,
                memory_type_index: mt,
            };
            let mut memory: VkDeviceMemory = 0;
            let rc = (self.ctx.fns.allocate_memory)(self.ctx.device, &mai, std::ptr::null(), &mut memory);
            if rc != VK_SUCCESS {
                (self.ctx.fns.destroy_image)(self.ctx.device, image, std::ptr::null());
                libc::close(dup_fd);
                bail!("{}", crate::tr_fmt!("vkAllocateMemory(DMABUF import) failed: {rc}", "vkAllocateMemory(DMABUF import) 调用失败：{rc}"));
            }
            // Note: successful vkAllocateMemory with VK_IMPORT_MEMORY_FD_INFO_KHR takes ownership of dup_fd!
            let rc = (self.ctx.fns.bind_image_memory)(self.ctx.device, image, memory, 0);
            if rc != VK_SUCCESS {
                (self.ctx.fns.free_memory)(self.ctx.device, memory, std::ptr::null());
                (self.ctx.fns.destroy_image)(self.ctx.device, image, std::ptr::null());
                bail!("{}", crate::tr_fmt!("vkBindImageMemory(DMABUF) failed: {rc}", "vkBindImageMemory(DMABUF) 调用失败：{rc}"));
            }

            let iv_ci = VkImageViewCreateInfo {
                s_type: VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO,
                image,
                view_type: VK_IMAGE_VIEW_TYPE_2D,
                format: vk_format,
                subresource_range: VkImageSubresourceRange {
                    aspect_mask: VK_IMAGE_ASPECT_COLOR_BIT,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                },
                ..Default::default()
            };
            let mut view: VkImageView = 0;
            let rc = (self.ctx.fns.create_image_view)(self.ctx.device, &iv_ci, std::ptr::null(), &mut view);
            if rc != VK_SUCCESS {
                (self.ctx.fns.free_memory)(self.ctx.device, memory, std::ptr::null());
                (self.ctx.fns.destroy_image)(self.ctx.device, image, std::ptr::null());
                bail!("{}", crate::tr_fmt!("vkCreateImageView failed: {rc}", "vkCreateImageView 调用失败：{rc}"));
            }

            let desc_set = self.alloc_and_bind_desc(view, VK_IMAGE_LAYOUT_GENERAL)?;
            self.slots.push(ImportedImage {
                image,
                memory,
                view,
                desc_set,
                layout: VK_IMAGE_LAYOUT_GENERAL,
            });
            Ok(self.slots.len() - 1)
        }
    }

    pub fn ensure_shm_slot(&mut self, src_w: u32, src_h: u32, stride: u32, vk_format: u32) -> Result<usize> {
        if let Some((_, _, _, bytes, sw, sh, fmt)) = self.shm_staging
            && sw == src_w
            && sh == src_h
            && fmt == vk_format
            && bytes == u64::from(stride) * u64::from(src_h)
        {
            return Ok(0);
        }
        self.clear_slots();
        unsafe {
            let staging_bytes = u64::from(stride) * u64::from(src_h);
            let bci = VkBufferCreateInfo {
                s_type: VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
                size: staging_bytes,
                usage: VK_BUFFER_USAGE_TRANSFER_SRC_BIT,
                sharing_mode: VK_SHARING_MODE_EXCLUSIVE,
                ..Default::default()
            };
            let mut buf: VkBuffer = 0;
            let rc = (self.ctx.fns.create_buffer)(self.ctx.device, &bci, std::ptr::null(), &mut buf);
            if rc != VK_SUCCESS {
                bail!("{}", crate::tr_fmt!("vkCreateBuffer(SHM staging) failed: {rc}", "vkCreateBuffer(SHM staging) 调用失败：{rc}"));
            }
            let mut req = VkMemoryRequirements::default();
            (self.ctx.fns.get_buffer_memory_requirements)(self.ctx.device, buf, &mut req);
            let mt = self
                .ctx
                .find_memory_type(
                    req.memory_type_bits,
                    VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT,
                )
                .ok_or_else(|| anyhow::anyhow!("{}", crate::i18n::tr("no host-visible memory type", "没有主机可见的内存类型")))?;
            let mai = VkMemoryAllocateInfo {
                s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
                allocation_size: req.size,
                memory_type_index: mt,
                ..Default::default()
            };
            let mut mem: VkDeviceMemory = 0;
            let rc = (self.ctx.fns.allocate_memory)(self.ctx.device, &mai, std::ptr::null(), &mut mem);
            if rc != VK_SUCCESS {
                (self.ctx.fns.destroy_buffer)(self.ctx.device, buf, std::ptr::null());
                bail!("{}", crate::tr_fmt!("vkAllocateMemory(SHM staging) failed: {rc}", "vkAllocateMemory(SHM staging) 调用失败：{rc}"));
            }
            let rc = (self.ctx.fns.bind_buffer_memory)(self.ctx.device, buf, mem, 0);
            if rc != VK_SUCCESS {
                (self.ctx.fns.free_memory)(self.ctx.device, mem, std::ptr::null());
                (self.ctx.fns.destroy_buffer)(self.ctx.device, buf, std::ptr::null());
                bail!("{}", crate::tr_fmt!("vkBindBufferMemory(SHM staging) failed: {rc}", "vkBindBufferMemory(SHM staging) 调用失败：{rc}"));
            }
            let mut ptr: *mut c_void = std::ptr::null_mut();
            let rc = (self.ctx.fns.map_memory)(self.ctx.device, mem, 0, staging_bytes, 0, &mut ptr);
            if rc != VK_SUCCESS || ptr.is_null() {
                (self.ctx.fns.free_memory)(self.ctx.device, mem, std::ptr::null());
                (self.ctx.fns.destroy_buffer)(self.ctx.device, buf, std::ptr::null());
                bail!("{}", crate::tr_fmt!("vkMapMemory(SHM staging) failed: {rc}", "vkMapMemory(SHM staging) 调用失败：{rc}"));
            }

            let ici = VkImageCreateInfo {
                s_type: VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
                image_type: VK_IMAGE_TYPE_2D,
                format: vk_format,
                extent: VkExtent3D {
                    width: src_w,
                    height: src_h,
                    depth: 1,
                },
                mip_levels: 1,
                array_layers: 1,
                samples: VK_SAMPLE_COUNT_1_BIT,
                tiling: VK_IMAGE_TILING_OPTIMAL,
                usage: VK_IMAGE_USAGE_TRANSFER_DST_BIT | VK_IMAGE_USAGE_SAMPLED_BIT,
                sharing_mode: VK_SHARING_MODE_EXCLUSIVE,
                initial_layout: VK_IMAGE_LAYOUT_UNDEFINED,
                ..Default::default()
            };
            let mut image: VkImage = 0;
            let rc = (self.ctx.fns.create_image)(self.ctx.device, &ici, std::ptr::null(), &mut image);
            if rc != VK_SUCCESS {
                (self.ctx.fns.unmap_memory)(self.ctx.device, mem);
                (self.ctx.fns.free_memory)(self.ctx.device, mem, std::ptr::null());
                (self.ctx.fns.destroy_buffer)(self.ctx.device, buf, std::ptr::null());
                bail!("{}", crate::tr_fmt!("vkCreateImage(SHM tex) failed: {rc}", "vkCreateImage(SHM tex) 调用失败：{rc}"));
            }
            let mut ireq = VkMemoryRequirements::default();
            (self.ctx.fns.get_image_memory_requirements)(self.ctx.device, image, &mut ireq);
            let imt = self
                .ctx
                .find_memory_type(ireq.memory_type_bits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT)
                .ok_or_else(|| anyhow::anyhow!("{}", crate::i18n::tr("no device-local memory for SHM tex", "共享内存纹理没有设备本地内存")))?;
            let imai = VkMemoryAllocateInfo {
                s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
                allocation_size: ireq.size,
                memory_type_index: imt,
                ..Default::default()
            };
            let mut imem: VkDeviceMemory = 0;
            let rc = (self.ctx.fns.allocate_memory)(self.ctx.device, &imai, std::ptr::null(), &mut imem);
            if rc != VK_SUCCESS {
                (self.ctx.fns.destroy_image)(self.ctx.device, image, std::ptr::null());
                (self.ctx.fns.unmap_memory)(self.ctx.device, mem);
                (self.ctx.fns.free_memory)(self.ctx.device, mem, std::ptr::null());
                (self.ctx.fns.destroy_buffer)(self.ctx.device, buf, std::ptr::null());
                bail!("{}", crate::tr_fmt!("vkAllocateMemory(SHM tex) failed: {rc}", "vkAllocateMemory(SHM tex) 调用失败：{rc}"));
            }
            let rc = (self.ctx.fns.bind_image_memory)(self.ctx.device, image, imem, 0);
            if rc != VK_SUCCESS {
                (self.ctx.fns.free_memory)(self.ctx.device, imem, std::ptr::null());
                (self.ctx.fns.destroy_image)(self.ctx.device, image, std::ptr::null());
                (self.ctx.fns.unmap_memory)(self.ctx.device, mem);
                (self.ctx.fns.free_memory)(self.ctx.device, mem, std::ptr::null());
                (self.ctx.fns.destroy_buffer)(self.ctx.device, buf, std::ptr::null());
                bail!("{}", crate::tr_fmt!("vkBindImageMemory(SHM tex) failed: {rc}", "vkBindImageMemory(SHM tex) 调用失败：{rc}"));
            }
            let iv_ci = VkImageViewCreateInfo {
                s_type: VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO,
                image,
                view_type: VK_IMAGE_VIEW_TYPE_2D,
                format: vk_format,
                subresource_range: VkImageSubresourceRange {
                    aspect_mask: VK_IMAGE_ASPECT_COLOR_BIT,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                },
                ..Default::default()
            };
            let mut view: VkImageView = 0;
            let rc = (self.ctx.fns.create_image_view)(self.ctx.device, &iv_ci, std::ptr::null(), &mut view);
            if rc != VK_SUCCESS {
                (self.ctx.fns.free_memory)(self.ctx.device, imem, std::ptr::null());
                (self.ctx.fns.destroy_image)(self.ctx.device, image, std::ptr::null());
                (self.ctx.fns.unmap_memory)(self.ctx.device, mem);
                (self.ctx.fns.free_memory)(self.ctx.device, mem, std::ptr::null());
                (self.ctx.fns.destroy_buffer)(self.ctx.device, buf, std::ptr::null());
                bail!("{}", crate::tr_fmt!("vkCreateImageView(SHM tex) failed: {rc}", "vkCreateImageView(SHM tex) 调用失败：{rc}"));
            }
            let desc_set = self.alloc_and_bind_desc(view, VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL)?;
            self.slots.push(ImportedImage {
                image,
                memory: imem,
                view,
                desc_set,
                layout: VK_IMAGE_LAYOUT_UNDEFINED,
            });
            self.shm_staging = Some((buf, mem, ptr.cast::<u8>(), staging_bytes, src_w, src_h, vk_format));
            Ok(0)
        }
    }

    unsafe fn alloc_and_bind_desc(&self, view: VkImageView, image_layout: u32) -> Result<VkDescriptorSet> {
        let ds_ai = VkDescriptorSetAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO,
            descriptor_pool: self.desc_pool,
            descriptor_set_count: 1,
            p_set_layouts: &self.ctx.set_layout,
            ..Default::default()
        };
        let mut desc_set: VkDescriptorSet = 0;
        let rc = unsafe { (self.ctx.fns.allocate_descriptor_sets)(self.ctx.device, &ds_ai, &mut desc_set) };
        if rc != VK_SUCCESS {
            bail!("{}", crate::tr_fmt!("vkAllocateDescriptorSets failed: {rc}", "vkAllocateDescriptorSets 调用失败：{rc}"));
        }
        let img_info = VkDescriptorImageInfo {
            sampler: self.ctx.sampler,
            image_view: view,
            image_layout,
        };
        let buf_info = VkDescriptorBufferInfo {
            buffer: self.dst_buffer,
            offset: 0,
            range: VK_WHOLE_SIZE,
        };
        let writes = [
            VkWriteDescriptorSet {
                s_type: VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET,
                dst_set: desc_set,
                dst_binding: 0,
                descriptor_count: 1,
                descriptor_type: VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
                p_image_info: &img_info,
                ..Default::default()
            },
            VkWriteDescriptorSet {
                s_type: VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET,
                dst_set: desc_set,
                dst_binding: 1,
                descriptor_count: 1,
                descriptor_type: VK_DESCRIPTOR_TYPE_STORAGE_BUFFER,
                p_buffer_info: &buf_info,
                ..Default::default()
            },
        ];
        unsafe {
            (self.ctx.fns.update_descriptor_sets)(
                self.ctx.device,
                writes.len() as u32,
                writes.as_ptr(),
                0,
                std::ptr::null(),
            );
        }
        Ok(desc_set)
    }

    pub fn clear_slots(&mut self) {
        unsafe {
            // All conversions normally wait on their own fence before returning.
            // A failed wait must not allow an in-flight buffer to be destroyed.
            if self.submitted.get() {
                let _ = (self.ctx.fns.wait_for_fences)(self.ctx.device, 1, &self.fence, 1, u64::MAX);
                self.submitted.set(false);
            }
            for slot in self.slots.drain(..) {
                (self.ctx.fns.destroy_image_view)(self.ctx.device, slot.view, std::ptr::null());
                (self.ctx.fns.destroy_image)(self.ctx.device, slot.image, std::ptr::null());
                (self.ctx.fns.free_memory)(self.ctx.device, slot.memory, std::ptr::null());
            }
            if let Some((buf, mem, _, _, _, _, _)) = self.shm_staging.take() {
                (self.ctx.fns.unmap_memory)(self.ctx.device, mem);
                (self.ctx.fns.destroy_buffer)(self.ctx.device, buf, std::ptr::null());
                (self.ctx.fns.free_memory)(self.ctx.device, mem, std::ptr::null());
            }
        }
    }
}
