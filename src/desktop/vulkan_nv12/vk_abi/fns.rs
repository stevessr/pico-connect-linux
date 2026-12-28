use std::ffi::{CStr, c_char, c_void};

use anyhow::{Result, bail};

use super::*;

macro_rules! vk_fns {
    (
        instance {
            destroy_instance: unsafe extern "C" fn($($di_arg:ty),* $(,)?),
        }
        required {
            $($rfield:ident: unsafe extern "C" fn($($rarg:ty),* $(,)?) $(-> $rret:ty)? = $rsym:expr,)*
        }
        optional {
            $($ofield:ident: unsafe extern "C" fn($($oarg:ty),* $(,)?) $(-> $oret:ty)? = $osym:expr,)*
        }
    ) => {
        pub(in crate::desktop) struct VkFns {
            pub(in crate::desktop::vulkan_nv12) destroy_instance: unsafe extern "C" fn($($di_arg),*),
            $(pub(in crate::desktop::vulkan_nv12) $rfield: unsafe extern "C" fn($($rarg),*) $(-> $rret)?,)*
            $(pub(in crate::desktop::vulkan_nv12) $ofield: Option<unsafe extern "C" fn($($oarg),*) $(-> $oret)?>,)*
        }

        impl VkFns {
            pub(in crate::desktop::vulkan_nv12) unsafe fn load(
                gdpa: unsafe extern "C" fn(VkDevice, *const c_char) -> *const c_void,
                device: VkDevice,
                enable_timeline: bool,
                destroy_instance: unsafe extern "C" fn($($di_arg),*),
            ) -> Result<Self> {
                unsafe {
                    Ok(Self {
                        destroy_instance,
                        $($rfield: std::mem::transmute::<
                            *const c_void,
                            unsafe extern "C" fn($($rarg),*) $(-> $rret)?,
                        >(get_dev_proc(gdpa, device, $rsym)?),)*
                        $($ofield: if enable_timeline {
                            get_dev_proc(gdpa, device, $osym).ok().map(|p| {
                                std::mem::transmute::<
                                    *const c_void,
                                    unsafe extern "C" fn($($oarg),*) $(-> $oret)?,
                                >(p)
                            })
                        } else {
                            None
                        },)*
                    })
                }
            }
        }
    };
}

vk_fns! {
    instance {
        destroy_instance: unsafe extern "C" fn(VkInstance, *const c_void),
    }
    required {
        destroy_device: unsafe extern "C" fn(VkDevice, *const c_void) = c"vkDestroyDevice",
        get_device_queue: unsafe extern "C" fn(VkDevice, u32, u32, *mut VkQueue) = c"vkGetDeviceQueue",
        create_image: unsafe extern "C" fn(
            VkDevice,
            *const VkImageCreateInfo,
            *const c_void,
            *mut VkImage,
        ) -> i32 = c"vkCreateImage",
        destroy_image: unsafe extern "C" fn(VkDevice, VkImage, *const c_void) = c"vkDestroyImage",
        get_image_memory_requirements:
            unsafe extern "C" fn(VkDevice, VkImage, *mut VkMemoryRequirements) = c"vkGetImageMemoryRequirements",
        bind_image_memory: unsafe extern "C" fn(VkDevice, VkImage, VkDeviceMemory, u64) -> i32 = c"vkBindImageMemory",
        create_buffer: unsafe extern "C" fn(
            VkDevice,
            *const VkBufferCreateInfo,
            *const c_void,
            *mut VkBuffer,
        ) -> i32 = c"vkCreateBuffer",
        destroy_buffer: unsafe extern "C" fn(VkDevice, VkBuffer, *const c_void) = c"vkDestroyBuffer",
        get_buffer_memory_requirements:
            unsafe extern "C" fn(VkDevice, VkBuffer, *mut VkMemoryRequirements) = c"vkGetBufferMemoryRequirements",
        bind_buffer_memory: unsafe extern "C" fn(VkDevice, VkBuffer, VkDeviceMemory, u64) -> i32 = c"vkBindBufferMemory",
        allocate_memory: unsafe extern "C" fn(
            VkDevice,
            *const VkMemoryAllocateInfo,
            *const c_void,
            *mut VkDeviceMemory,
        ) -> i32 = c"vkAllocateMemory",
        free_memory: unsafe extern "C" fn(VkDevice, VkDeviceMemory, *const c_void) = c"vkFreeMemory",
        map_memory:
            unsafe extern "C" fn(VkDevice, VkDeviceMemory, u64, u64, u32, *mut *mut c_void) -> i32 = c"vkMapMemory",
        unmap_memory: unsafe extern "C" fn(VkDevice, VkDeviceMemory) = c"vkUnmapMemory",
        get_memory_fd_khr: unsafe extern "C" fn(VkDevice, *const VkMemoryGetFdInfoKHR, *mut i32) -> i32 = c"vkGetMemoryFdKHR",
        get_memory_fd_properties_khr:
            unsafe extern "C" fn(VkDevice, u32, i32, *mut VkMemoryFdPropertiesKHR) -> i32 = c"vkGetMemoryFdPropertiesKHR",
        create_image_view: unsafe extern "C" fn(
            VkDevice,
            *const VkImageViewCreateInfo,
            *const c_void,
            *mut VkImageView,
        ) -> i32 = c"vkCreateImageView",
        destroy_image_view: unsafe extern "C" fn(VkDevice, VkImageView, *const c_void) = c"vkDestroyImageView",
        create_sampler: unsafe extern "C" fn(
            VkDevice,
            *const VkSamplerCreateInfo,
            *const c_void,
            *mut VkSampler,
        ) -> i32 = c"vkCreateSampler",
        destroy_sampler: unsafe extern "C" fn(VkDevice, VkSampler, *const c_void) = c"vkDestroySampler",
        create_shader_module: unsafe extern "C" fn(
            VkDevice,
            *const VkShaderModuleCreateInfo,
            *const c_void,
            *mut VkShaderModule,
        ) -> i32 = c"vkCreateShaderModule",
        destroy_shader_module: unsafe extern "C" fn(VkDevice, VkShaderModule, *const c_void) = c"vkDestroyShaderModule",
        create_descriptor_set_layout: unsafe extern "C" fn(
            VkDevice,
            *const VkDescriptorSetLayoutCreateInfo,
            *const c_void,
            *mut VkDescriptorSetLayout,
        ) -> i32 = c"vkCreateDescriptorSetLayout",
        destroy_descriptor_set_layout:
            unsafe extern "C" fn(VkDevice, VkDescriptorSetLayout, *const c_void) = c"vkDestroyDescriptorSetLayout",
        create_descriptor_pool: unsafe extern "C" fn(
            VkDevice,
            *const VkDescriptorPoolCreateInfo,
            *const c_void,
            *mut VkDescriptorPool,
        ) -> i32 = c"vkCreateDescriptorPool",
        destroy_descriptor_pool: unsafe extern "C" fn(VkDevice, VkDescriptorPool, *const c_void) = c"vkDestroyDescriptorPool",
        allocate_descriptor_sets: unsafe extern "C" fn(
            VkDevice,
            *const VkDescriptorSetAllocateInfo,
            *mut VkDescriptorSet,
        ) -> i32 = c"vkAllocateDescriptorSets",
        update_descriptor_sets:
            unsafe extern "C" fn(VkDevice, u32, *const VkWriteDescriptorSet, u32, *const c_void) = c"vkUpdateDescriptorSets",
        create_pipeline_layout: unsafe extern "C" fn(
            VkDevice,
            *const VkPipelineLayoutCreateInfo,
            *const c_void,
            *mut VkPipelineLayout,
        ) -> i32 = c"vkCreatePipelineLayout",
        destroy_pipeline_layout: unsafe extern "C" fn(VkDevice, VkPipelineLayout, *const c_void) = c"vkDestroyPipelineLayout",
        create_compute_pipelines: unsafe extern "C" fn(
            VkDevice,
            u64,
            u32,
            *const VkComputePipelineCreateInfo,
            *const c_void,
            *mut VkPipeline,
        ) -> i32 = c"vkCreateComputePipelines",
        destroy_pipeline: unsafe extern "C" fn(VkDevice, VkPipeline, *const c_void) = c"vkDestroyPipeline",
        create_command_pool: unsafe extern "C" fn(
            VkDevice,
            *const VkCommandPoolCreateInfo,
            *const c_void,
            *mut VkCommandPool,
        ) -> i32 = c"vkCreateCommandPool",
        destroy_command_pool: unsafe extern "C" fn(VkDevice, VkCommandPool, *const c_void) = c"vkDestroyCommandPool",
        allocate_command_buffers: unsafe extern "C" fn(
            VkDevice,
            *const VkCommandBufferAllocateInfo,
            *mut VkCommandBuffer,
        ) -> i32 = c"vkAllocateCommandBuffers",
        reset_command_buffer: unsafe extern "C" fn(VkCommandBuffer, u32) -> i32 = c"vkResetCommandBuffer",
        begin_command_buffer:
            unsafe extern "C" fn(VkCommandBuffer, *const VkCommandBufferBeginInfo) -> i32 = c"vkBeginCommandBuffer",
        end_command_buffer: unsafe extern "C" fn(VkCommandBuffer) -> i32 = c"vkEndCommandBuffer",
        cmd_pipeline_barrier: unsafe extern "C" fn(
            VkCommandBuffer,
            u32,
            u32,
            u32,
            u32,
            *const VkMemoryBarrier,
            u32,
            *const c_void,
            u32,
            *const VkImageMemoryBarrier,
        ) = c"vkCmdPipelineBarrier",
        cmd_bind_pipeline: unsafe extern "C" fn(VkCommandBuffer, u32, VkPipeline) = c"vkCmdBindPipeline",
        cmd_bind_descriptor_sets:
            unsafe extern "C" fn(VkCommandBuffer, u32, VkPipelineLayout, u32, u32, *const VkDescriptorSet, u32, *const u32) = c"vkCmdBindDescriptorSets",
        cmd_push_constants:
            unsafe extern "C" fn(VkCommandBuffer, VkPipelineLayout, u32, u32, u32, *const c_void) = c"vkCmdPushConstants",
        cmd_dispatch: unsafe extern "C" fn(VkCommandBuffer, u32, u32, u32) = c"vkCmdDispatch",
        cmd_dispatch_base: unsafe extern "C" fn(VkCommandBuffer, u32, u32, u32, u32, u32, u32) = c"vkCmdDispatchBase",
        cmd_copy_buffer_to_image: unsafe extern "C" fn(
            VkCommandBuffer,
            VkBuffer,
            VkImage,
            u32,
            u32,
            *const VkBufferImageCopy,
        ) = c"vkCmdCopyBufferToImage",
        create_fence: unsafe extern "C" fn(
            VkDevice,
            *const VkFenceCreateInfo,
            *const c_void,
            *mut VkFence,
        ) -> i32 = c"vkCreateFence",
        destroy_fence: unsafe extern "C" fn(VkDevice, VkFence, *const c_void) = c"vkDestroyFence",
        reset_fences: unsafe extern "C" fn(VkDevice, u32, *const VkFence) -> i32 = c"vkResetFences",
        wait_for_fences: unsafe extern "C" fn(VkDevice, u32, *const VkFence, u32, u64) -> i32 = c"vkWaitForFences",
        queue_submit: unsafe extern "C" fn(VkQueue, u32, *const VkSubmitInfo, VkFence) -> i32 = c"vkQueueSubmit",
        device_wait_idle: unsafe extern "C" fn(VkDevice) -> i32 = c"vkDeviceWaitIdle",
    }
    optional {
        create_semaphore: unsafe extern "C" fn(
            VkDevice,
            *const VkSemaphoreCreateInfo,
            *const c_void,
            *mut VkSemaphore,
        ) -> i32 = c"vkCreateSemaphore",
        destroy_semaphore: unsafe extern "C" fn(VkDevice, VkSemaphore, *const c_void) = c"vkDestroySemaphore",
        get_semaphore_fd_khr:
            unsafe extern "C" fn(VkDevice, *const VkSemaphoreGetFdInfoKHR, *mut i32) -> i32 = c"vkGetSemaphoreFdKHR",
        import_semaphore_fd_khr:
            unsafe extern "C" fn(VkDevice, *const VkImportSemaphoreFdInfoKHR) -> i32 = c"vkImportSemaphoreFdInfoKHR",
    }
}

unsafe impl Send for VkFns {}
unsafe impl Sync for VkFns {}

pub(in crate::desktop::vulkan_nv12) unsafe fn get_inst_proc(
    gipa: unsafe extern "C" fn(VkInstance, *const c_char) -> *const c_void,
    inst: VkInstance,
    name: &CStr,
) -> Result<*const c_void> {
    let p = unsafe { gipa(inst, name.as_ptr()) };
    if p.is_null() {
        bail!("{}", crate::tr_fmt!("missing Vulkan instance proc {}", "缺少 Vulkan 实例函数 {}", name.to_string_lossy()));
    }
    Ok(p)
}

pub(in crate::desktop::vulkan_nv12) unsafe fn get_dev_proc(
    gdpa: unsafe extern "C" fn(VkDevice, *const c_char) -> *const c_void,
    dev: VkDevice,
    name: &CStr,
) -> Result<*const c_void> {
    let p = unsafe { gdpa(dev, name.as_ptr()) };
    if p.is_null() {
        bail!("{}", crate::tr_fmt!("missing Vulkan device proc {}", "缺少 Vulkan 设备函数 {}", name.to_string_lossy()));
    }
    Ok(p)
}
