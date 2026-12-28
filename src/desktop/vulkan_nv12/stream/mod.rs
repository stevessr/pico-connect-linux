use super::*;

mod slots;
mod submit;

struct ImportedImage {
    image: VkImage,
    memory: VkDeviceMemory,
    view: VkImageView,
    desc_set: VkDescriptorSet,
    layout: u32,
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
