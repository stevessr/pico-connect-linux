use super::*;

pub(super) struct ImportedImage {
    pub(super) image: VkImage,
    pub(super) memory: VkDeviceMemory,
    pub(super) view: VkImageView,
    pub(super) desc_set: VkDescriptorSet,
    pub(super) layout: u32,
}

/// Per-stream Vulkan NV12 converter holding an `OPAQUE_FD` VRAM output buffer and imported input image(s).
pub struct VulkanNv12Stream {
    ctx: Arc<VulkanNv12Context>,
    queue_index: usize,
    pub dst_w: u32,
    pub dst_h: u32,
    pub padded_w: u32,
    pub y_stride: u32,
    pub buf_size: u64,
    pub mem_alloc_size: u64,
    pub color_flags: u32,
    pub bit_depth_10: bool,
    dst_buffer: VkBuffer,
    dst_memory: VkDeviceMemory,
    desc_pool: VkDescriptorPool,
    cmd_pool: VkCommandPool,
    cmd_buf: VkCommandBuffer,
    fence: VkFence,
    timeline_sem: VkSemaphore,
    timeline_val: std::cell::Cell<u64>,
    timeline_wait: std::cell::Cell<u64>,
    acquire_sem: VkSemaphore,
    acquire_sem_armed: std::cell::Cell<bool>,
    submitted: std::cell::Cell<bool>,
    output_external: std::cell::Cell<bool>,
    slots: Vec<ImportedImage>,
    shm_staging: Option<(VkBuffer, VkDeviceMemory, *mut u8, u64, u32, u32, u32)>,
}

unsafe impl Send for VulkanNv12Stream {}

// The coded width is a protocol property, while the device pitch is an
// internal byte stride. Align the latter independently for GPU memory access.
pub(super) fn yuv420_geometry(width: u32, height: u32, pad: u32, bit_depth_10: bool) -> Result<(u32, u32, u64)> {
    let coded = width.checked_add(pad).unwrap_or(0);
    if width == 0 || height == 0 || coded == 0 || coded > 8192 || height > 8192
        || !coded.is_multiple_of(2) || !height.is_multiple_of(2) {
        bail!("{}", crate::i18n::tr("invalid NV12 dimensions", "NV12 尺寸无效"));
    }
    let row_bytes = if bit_depth_10 {
        coded.checked_mul(2).ok_or_else(|| anyhow::anyhow!("{}", crate::i18n::tr("invalid NV12 dimensions", "NV12 尺寸无效")))?
    } else {
        coded
    };
    let pitch = row_bytes.next_multiple_of(256);
    Ok((coded, pitch, u64::from(pitch) * u64::from(height) * 3 / 2))
}

#[cfg(test)]
pub(super) fn nv12_geometry(width: u32, height: u32, pad: u32) -> Result<(u32, u32, u64)> {
    yuv420_geometry(width, height, pad, false)
}

impl VulkanNv12Stream {
    /// Allocate an `OPAQUE_FD` NV12 output buffer in GPU VRAM and return `(stream, opaque_fd)`.
    #[allow(dead_code)]
    pub fn new(
        ctx: Arc<VulkanNv12Context>,
        dst_w: u32,
        dst_h: u32,
        pad_right: u32,
    ) -> Result<(Self, OwnedFd)> {
        Self::new_with_format(ctx, dst_w, dst_h, pad_right, false)
    }

    /// Allocate an `OPAQUE_FD` NV12 (8-bit) or P010 (10-bit) output buffer in GPU VRAM.
    pub fn new_with_format(
        ctx: Arc<VulkanNv12Context>,
        dst_w: u32,
        dst_h: u32,
        pad_right: u32,
        bit_depth_10: bool,
    ) -> Result<(Self, OwnedFd)> {
        let (padded_w, y_stride, buf_size) = yuv420_geometry(dst_w, dst_h, pad_right, bit_depth_10)?;
        let queue_index = ctx.next_queue.fetch_add(1, Ordering::Relaxed) % ctx.queues.len();

        unsafe {
            let ext_buf_ci = VkExternalMemoryBufferCreateInfo {
                s_type: VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_BUFFER_CREATE_INFO,
                handle_types: VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT,
                ..Default::default()
            };
            let buf_ci = VkBufferCreateInfo {
                s_type: VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
                p_next: (&ext_buf_ci as *const VkExternalMemoryBufferCreateInfo).cast(),
                size: buf_size,
                usage: VK_BUFFER_USAGE_STORAGE_BUFFER_BIT,
                sharing_mode: VK_SHARING_MODE_EXCLUSIVE,
                ..Default::default()
            };
            let mut dst_buffer: VkBuffer = 0;
            let rc = (ctx.fns.create_buffer)(ctx.device, &buf_ci, std::ptr::null(), &mut dst_buffer);
            if rc != VK_SUCCESS {
                bail!("{}", crate::tr_fmt!("vkCreateBuffer(NV12) failed: {rc}", "vkCreateBuffer(NV12) 调用失败：{rc}"));
            }

            let mut req = VkMemoryRequirements::default();
            (ctx.fns.get_buffer_memory_requirements)(ctx.device, dst_buffer, &mut req);
            let Some(mt) = ctx.find_memory_type(req.memory_type_bits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT) else {
                (ctx.fns.destroy_buffer)(ctx.device, dst_buffer, std::ptr::null());
                bail!("{}", crate::i18n::tr("no DEVICE_LOCAL memory type for NV12 buffer", "NV12 缓冲区没有 DEVICE_LOCAL 内存类型"));
            };
            let export_ai = VkExportMemoryAllocateInfo {
                s_type: VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO,
                handle_types: VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT,
                ..Default::default()
            };
            let ded_ai = VkMemoryDedicatedAllocateInfo {
                s_type: VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO,
                p_next: (&export_ai as *const VkExportMemoryAllocateInfo).cast(),
                buffer: dst_buffer,
                ..Default::default()
            };
            let mai = VkMemoryAllocateInfo {
                s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
                p_next: (&ded_ai as *const VkMemoryDedicatedAllocateInfo).cast(),
                allocation_size: req.size,
                memory_type_index: mt,
            };
            let mut dst_memory: VkDeviceMemory = 0;
            let rc = (ctx.fns.allocate_memory)(ctx.device, &mai, std::ptr::null(), &mut dst_memory);
            if rc != VK_SUCCESS {
                (ctx.fns.destroy_buffer)(ctx.device, dst_buffer, std::ptr::null());
                bail!("{}", crate::tr_fmt!("vkAllocateMemory(NV12) failed: {rc}", "vkAllocateMemory(NV12) 调用失败：{rc}"));
            }
            let rc = (ctx.fns.bind_buffer_memory)(ctx.device, dst_buffer, dst_memory, 0);
            if rc != VK_SUCCESS {
                (ctx.fns.free_memory)(ctx.device, dst_memory, std::ptr::null());
                (ctx.fns.destroy_buffer)(ctx.device, dst_buffer, std::ptr::null());
                bail!("{}", crate::tr_fmt!("vkBindBufferMemory(NV12) failed: {rc}", "vkBindBufferMemory(NV12) 调用失败：{rc}"));
            }

            let get_fd_info = VkMemoryGetFdInfoKHR {
                s_type: VK_STRUCTURE_TYPE_MEMORY_GET_FD_INFO_KHR,
                memory: dst_memory,
                handle_type: VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT,
                ..Default::default()
            };
            let mut raw_fd: i32 = -1;
            let rc = (ctx.fns.get_memory_fd_khr)(ctx.device, &get_fd_info, &mut raw_fd);
            if rc != VK_SUCCESS || raw_fd < 0 {
                (ctx.fns.free_memory)(ctx.device, dst_memory, std::ptr::null());
                (ctx.fns.destroy_buffer)(ctx.device, dst_buffer, std::ptr::null());
                bail!("{}", crate::tr_fmt!("vkGetMemoryFdKHR(OPAQUE_FD) failed: {rc}", "vkGetMemoryFdKHR(OPAQUE_FD) 调用失败：{rc}"));
            }
            let opaque_fd = OwnedFd::from_raw_fd(raw_fd);

            let pool_sizes = [
                VkDescriptorPoolSize {
                    ty: VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
                    descriptor_count: 8,
                },
                VkDescriptorPoolSize {
                    ty: VK_DESCRIPTOR_TYPE_STORAGE_BUFFER,
                    descriptor_count: 8,
                },
            ];
            let dp_ci = VkDescriptorPoolCreateInfo {
                s_type: VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO,
                flags: VK_DESCRIPTOR_POOL_CREATE_FREE_DESCRIPTOR_SET_BIT,
                max_sets: 8,
                pool_size_count: pool_sizes.len() as u32,
                p_pool_sizes: pool_sizes.as_ptr(),
                ..Default::default()
            };
            let mut desc_pool: VkDescriptorPool = 0;
            let rc = (ctx.fns.create_descriptor_pool)(ctx.device, &dp_ci, std::ptr::null(), &mut desc_pool);
            if rc != VK_SUCCESS {
                (ctx.fns.free_memory)(ctx.device, dst_memory, std::ptr::null());
                (ctx.fns.destroy_buffer)(ctx.device, dst_buffer, std::ptr::null());
                bail!("{}", crate::tr_fmt!("vkCreateDescriptorPool failed: {rc}", "vkCreateDescriptorPool 调用失败：{rc}"));
            }

            let cp_ci = VkCommandPoolCreateInfo {
                s_type: VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
                flags: VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT,
                queue_family_index: ctx.queue_family,
                ..Default::default()
            };
            let mut cmd_pool: VkCommandPool = 0;
            let rc = (ctx.fns.create_command_pool)(ctx.device, &cp_ci, std::ptr::null(), &mut cmd_pool);
            if rc != VK_SUCCESS {
                (ctx.fns.destroy_descriptor_pool)(ctx.device, desc_pool, std::ptr::null());
                (ctx.fns.free_memory)(ctx.device, dst_memory, std::ptr::null());
                (ctx.fns.destroy_buffer)(ctx.device, dst_buffer, std::ptr::null());
                bail!("{}", crate::tr_fmt!("vkCreateCommandPool failed: {rc}", "vkCreateCommandPool 调用失败：{rc}"));
            }

            let cb_ai = VkCommandBufferAllocateInfo {
                s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
                command_pool: cmd_pool,
                level: VK_COMMAND_BUFFER_LEVEL_PRIMARY,
                command_buffer_count: 1,
                ..Default::default()
            };
            let mut cmd_buf: VkCommandBuffer = std::ptr::null_mut();
            let rc = (ctx.fns.allocate_command_buffers)(ctx.device, &cb_ai, &mut cmd_buf);
            if rc != VK_SUCCESS {
                (ctx.fns.destroy_command_pool)(ctx.device, cmd_pool, std::ptr::null());
                (ctx.fns.destroy_descriptor_pool)(ctx.device, desc_pool, std::ptr::null());
                (ctx.fns.free_memory)(ctx.device, dst_memory, std::ptr::null());
                (ctx.fns.destroy_buffer)(ctx.device, dst_buffer, std::ptr::null());
                bail!("{}", crate::tr_fmt!("vkAllocateCommandBuffers failed: {rc}", "vkAllocateCommandBuffers 调用失败：{rc}"));
            }

            let f_ci = VkFenceCreateInfo {
                s_type: VK_STRUCTURE_TYPE_FENCE_CREATE_INFO,
                ..Default::default()
            };
            let mut fence: VkFence = 0;
            let rc = (ctx.fns.create_fence)(ctx.device, &f_ci, std::ptr::null(), &mut fence);
            if rc != VK_SUCCESS {
                (ctx.fns.destroy_command_pool)(ctx.device, cmd_pool, std::ptr::null());
                (ctx.fns.destroy_descriptor_pool)(ctx.device, desc_pool, std::ptr::null());
                (ctx.fns.free_memory)(ctx.device, dst_memory, std::ptr::null());
                (ctx.fns.destroy_buffer)(ctx.device, dst_buffer, std::ptr::null());
                bail!("{}", crate::tr_fmt!("vkCreateFence failed: {rc}", "vkCreateFence 调用失败：{rc}"));
            }

            let mut acquire_sem: VkSemaphore = 0;
            if let Some(create_sem) = ctx.fns.create_semaphore
                && ctx.fns.import_semaphore_fd_khr.is_some()
            {
                let sem_ci = VkSemaphoreCreateInfo {
                    s_type: VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO,
                    ..Default::default()
                };
                if create_sem(ctx.device, &sem_ci, std::ptr::null(), &mut acquire_sem) != VK_SUCCESS {
                    acquire_sem = 0;
                }
            }

            Ok((
                Self {
                    ctx,
                    queue_index,
                    dst_w,
                    dst_h,
                    padded_w,
                    y_stride,
                    buf_size,
                    mem_alloc_size: req.size,
                    dst_buffer,
                    dst_memory,
                    desc_pool,
                    cmd_pool,
                    cmd_buf,
                    fence,
                    timeline_sem: 0,
                    timeline_val: std::cell::Cell::new(0),
                    timeline_wait: std::cell::Cell::new(0),
                    acquire_sem,
                    acquire_sem_armed: std::cell::Cell::new(false),
                    submitted: std::cell::Cell::new(false),
                    output_external: std::cell::Cell::new(false),
                    color_flags: 0,
                    bit_depth_10,
                    slots: Vec::new(),
                    shm_staging: None,
                },
                opaque_fd,
            ))
        }
    }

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

            let desc_set = self.alloc_and_bind_desc(view)?;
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
            let desc_set = self.alloc_and_bind_desc(view)?;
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

    unsafe fn alloc_and_bind_desc(&self, view: VkImageView) -> Result<VkDescriptorSet> {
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
            image_layout: VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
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
    pub(super) fn submit_convert(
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

            if self.output_external.get() {
                // NVENC completed synchronously before this submission. Acquire
                // the exported CUDA/Vulkan buffer before overwriting its contents.
                let acquire = VkBufferMemoryBarrier {
                    s_type: 44, dst_access_mask: VK_ACCESS_SHADER_WRITE_BIT,
                    src_queue_family_index: VK_QUEUE_FAMILY_EXTERNAL,
                    dst_queue_family_index: self.ctx.queue_family,
                    buffer: self.dst_buffer, size: VK_WHOLE_SIZE, ..Default::default()
                };
                (self.ctx.fns.cmd_pipeline_barrier)(self.cmd_buf,
                    VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, 0,
                    0, std::ptr::null(), 1, (&acquire as *const VkBufferMemoryBarrier).cast(),
                    0, std::ptr::null());
            }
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
                (self.ctx.fns.cmd_pipeline_barrier)(
                    self.cmd_buf,
                    VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                    VK_PIPELINE_STAGE_TRANSFER_BIT,
                    0,
                    0,
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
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
                let barrier = VkImageMemoryBarrier {
                    s_type: VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                    src_access_mask: 0,
                    dst_access_mask: VK_ACCESS_SHADER_READ_BIT,
                    old_layout,
                    new_layout: VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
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
                    0,
                    std::ptr::null(),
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
            let full_x = self.padded_w.div_ceil(32);
            let full_y = self.dst_h.div_ceil(16);
            // Partial writes are safe only once the complete NV12 image exists.
            if let Some([x, y, nx, ny]) = groups.filter(|[x, y, nx, ny]|
                self.output_external.get() && *nx > 0 && *ny > 0 &&
                x.saturating_add(*nx) <= full_x && y.saturating_add(*ny) <= full_y) {
                (self.ctx.fns.cmd_dispatch_base)(self.cmd_buf, x, y, 0, nx, ny, 1);
            } else {
                (self.ctx.fns.cmd_dispatch)(self.cmd_buf, full_x, full_y, 1);
            }

            // Return the captured image to the foreign producer and the NV12
            // output to CUDA; the caller waits for this fence before returning
            // the PipeWire buffer or invoking NVENC.
            if shm_upload.is_none() {
                let release = VkImageMemoryBarrier {
                    s_type: VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                    src_access_mask: VK_ACCESS_SHADER_READ_BIT,
                    old_layout: VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
                    new_layout: VK_IMAGE_LAYOUT_GENERAL,
                    src_queue_family_index: self.ctx.queue_family,
                    dst_queue_family_index: VK_QUEUE_FAMILY_FOREIGN,
                    image, subresource_range: VkImageSubresourceRange {
                        aspect_mask: VK_IMAGE_ASPECT_COLOR_BIT, base_mip_level: 0,
                        level_count: 1, base_array_layer: 0, layer_count: 1,
                    }, ..Default::default()
                };
                (self.ctx.fns.cmd_pipeline_barrier)(self.cmd_buf, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                    VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, 0, 0, std::ptr::null(),
                    0, std::ptr::null(), 1, &release);
            }
            let release = VkBufferMemoryBarrier {
                s_type: 44, src_access_mask: VK_ACCESS_SHADER_WRITE_BIT,
                src_queue_family_index: self.ctx.queue_family,
                dst_queue_family_index: VK_QUEUE_FAMILY_EXTERNAL,
                buffer: self.dst_buffer, size: VK_WHOLE_SIZE, ..Default::default()
            };
            (self.ctx.fns.cmd_pipeline_barrier)(self.cmd_buf, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, 0, 0, std::ptr::null(),
                1, (&release as *const VkBufferMemoryBarrier).cast(), 0, std::ptr::null());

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

impl Drop for VulkanNv12Stream {
    fn drop(&mut self) {
        self.clear_slots();
        unsafe {
            if self.acquire_sem != 0
                && let Some(destroy_sem) = self.ctx.fns.destroy_semaphore
            {
                destroy_sem(self.ctx.device, self.acquire_sem, std::ptr::null());
                self.acquire_sem = 0;
            }
            if self.timeline_sem != 0
                && let Some(destroy_sem) = self.ctx.fns.destroy_semaphore
            {
                destroy_sem(self.ctx.device, self.timeline_sem, std::ptr::null());
                self.timeline_sem = 0;
            }
            (self.ctx.fns.destroy_fence)(self.ctx.device, self.fence, std::ptr::null());
            (self.ctx.fns.destroy_command_pool)(self.ctx.device, self.cmd_pool, std::ptr::null());
            (self.ctx.fns.destroy_descriptor_pool)(self.ctx.device, self.desc_pool, std::ptr::null());
            (self.ctx.fns.destroy_buffer)(self.ctx.device, self.dst_buffer, std::ptr::null());
            (self.ctx.fns.free_memory)(self.ctx.device, self.dst_memory, std::ptr::null());
        }
    }
}

pub fn drm_fourcc_to_vk(fourcc: u32) -> Option<(u32, bool)> {
    match fourcc {
        crate::desktop::gbm::DRM_FORMAT_XRGB8888 | crate::desktop::gbm::DRM_FORMAT_ARGB8888 => {
            Some((VK_FORMAT_B8G8R8A8_UNORM, false))
        }
        crate::desktop::gbm::DRM_FORMAT_XBGR8888 | crate::desktop::gbm::DRM_FORMAT_ABGR8888 => {
            Some((VK_FORMAT_R8G8B8A8_UNORM, false))
        }
        _ => None,
    }
}

