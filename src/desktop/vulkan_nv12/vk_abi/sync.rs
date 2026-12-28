use std::ffi::c_void;

use super::structs::*;
use super::{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2, VkCommandBuffer, VkSemaphore};

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkMemoryBarrier {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) src_access_mask: u32,
    pub(in crate::desktop::vulkan_nv12) dst_access_mask: u32,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkSubmitInfo {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) wait_semaphore_count: u32,
    pub(in crate::desktop::vulkan_nv12) p_wait_semaphores: *const u64,
    pub(in crate::desktop::vulkan_nv12) p_wait_dst_stage_mask: *const u32,
    pub(in crate::desktop::vulkan_nv12) command_buffer_count: u32,
    pub(in crate::desktop::vulkan_nv12) p_command_buffers: *const VkCommandBuffer,
    pub(in crate::desktop::vulkan_nv12) signal_semaphore_count: u32,
    pub(in crate::desktop::vulkan_nv12) p_signal_semaphores: *const u64,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkFenceCreateInfo {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) flags: u32,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkPhysicalDeviceTimelineSemaphoreFeatures {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *mut c_void,
    pub(in crate::desktop::vulkan_nv12) timeline_semaphore: u32,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkPhysicalDeviceShaderFloat16Int8Features {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *mut c_void,
    pub(in crate::desktop::vulkan_nv12) shader_float16: u32,
    pub(in crate::desktop::vulkan_nv12) shader_int8: u32,
}

const _: () = {
    assert!(std::mem::size_of::<VkPhysicalDeviceShaderFloat16Int8Features>() == 24);
};

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkSemaphoreCreateInfo {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) flags: u32,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkSemaphoreTypeCreateInfo {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) semaphore_type: u32,
    pub(in crate::desktop::vulkan_nv12) initial_value: u64,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkExportSemaphoreCreateInfo {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) handle_types: u32,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkSemaphoreGetFdInfoKHR {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) semaphore: VkSemaphore,
    pub(in crate::desktop::vulkan_nv12) handle_type: u32,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkImportSemaphoreFdInfoKHR {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) semaphore: VkSemaphore,
    pub(in crate::desktop::vulkan_nv12) flags: u32,
    pub(in crate::desktop::vulkan_nv12) handle_type: u32,
    pub(in crate::desktop::vulkan_nv12) fd: i32,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkTimelineSemaphoreSubmitInfo {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) wait_semaphore_value_count: u32,
    pub(in crate::desktop::vulkan_nv12) p_wait_semaphore_values: *const u64,
    pub(in crate::desktop::vulkan_nv12) signal_semaphore_value_count: u32,
    pub(in crate::desktop::vulkan_nv12) p_signal_semaphore_values: *const u64,
}

#[repr(C)]
pub(in crate::desktop::vulkan_nv12) struct VkPhysicalDeviceFeatures2 {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *mut c_void,
    pub(in crate::desktop::vulkan_nv12) features: [u32; 55],
}

impl Default for VkPhysicalDeviceFeatures2 {
    fn default() -> Self {
        Self {
            s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2,
            p_next: std::ptr::null_mut(),
            features: [0; 55],
        }
    }
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkImageSubresourceLayers {
    pub(in crate::desktop::vulkan_nv12) aspect_mask: u32,
    pub(in crate::desktop::vulkan_nv12) mip_level: u32,
    pub(in crate::desktop::vulkan_nv12) base_array_layer: u32,
    pub(in crate::desktop::vulkan_nv12) layer_count: u32,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkBufferImageCopy {
    pub(in crate::desktop::vulkan_nv12) buffer_offset: u64,
    pub(in crate::desktop::vulkan_nv12) buffer_row_length: u32,
    pub(in crate::desktop::vulkan_nv12) buffer_image_height: u32,
    pub(in crate::desktop::vulkan_nv12) image_subresource: VkImageSubresourceLayers,
    pub(in crate::desktop::vulkan_nv12) image_offset: [i32; 3],
    pub(in crate::desktop::vulkan_nv12) image_extent: VkExtent3D,
}

const _: () = {
    assert!(std::mem::size_of::<VkPhysicalDeviceProperties>() == 824);
    assert!(std::mem::size_of::<VkPhysicalDeviceIDProperties>() == 64);
    assert!(std::mem::size_of::<VkImageDrmFormatModifierExplicitCreateInfoEXT>() == 40);
    assert!(std::mem::size_of::<VkSubresourceLayout>() == 40);
    assert!(std::mem::size_of::<VkImageCreateInfo>() == 88);
    assert!(std::mem::size_of::<VkBufferCreateInfo>() == 56);
    assert!(std::mem::size_of::<VkImageViewCreateInfo>() == 80);
    assert!(std::mem::size_of::<VkSamplerCreateInfo>() == 80);
    assert!(std::mem::size_of::<VkShaderModuleCreateInfo>() == 40);
    assert!(std::mem::size_of::<VkDescriptorSetLayoutBinding>() == 24);
    assert!(std::mem::size_of::<VkDescriptorSetLayoutCreateInfo>() == 32);
    assert!(std::mem::size_of::<VkDescriptorPoolCreateInfo>() == 40);
    assert!(std::mem::size_of::<VkDescriptorSetAllocateInfo>() == 40);
    assert!(std::mem::size_of::<VkWriteDescriptorSet>() == 64);
    assert!(std::mem::size_of::<VkPipelineLayoutCreateInfo>() == 48);
    assert!(std::mem::size_of::<VkPipelineShaderStageCreateInfo>() == 48);
    assert!(std::mem::size_of::<VkComputePipelineCreateInfo>() == 96);
    assert!(std::mem::size_of::<VkSubmitInfo>() == 72);
    assert!(std::mem::size_of::<VkImageMemoryBarrier>() == 72);
    assert!(std::mem::size_of::<VkMemoryBarrier>() == 24);
    assert!(std::mem::size_of::<VkBufferImageCopy>() == 56);
};

#[repr(C)]
#[derive(Clone, Copy)]
pub(in crate::desktop::vulkan_nv12) struct PushParams {
    pub(in crate::desktop::vulkan_nv12) dst_w: u32,
    pub(in crate::desktop::vulkan_nv12) dst_h: u32,
    pub(in crate::desktop::vulkan_nv12) padded_w: u32,
    pub(in crate::desktop::vulkan_nv12) y_stride: u32,
    pub(in crate::desktop::vulkan_nv12) transform: u32,
    pub(in crate::desktop::vulkan_nv12) y_invert: u32,
    pub(in crate::desktop::vulkan_nv12) swap_rb: u32,
}
