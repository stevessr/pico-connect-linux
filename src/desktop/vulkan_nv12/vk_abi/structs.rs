use std::ffi::{c_char, c_void};

use super::{
    VkBuffer, VkCommandPool, VkDescriptorPool, VkDescriptorSet, VkDescriptorSetLayout,
    VkDeviceMemory, VkImage, VkImageView, VkPipeline, VkPipelineLayout, VkSampler, VkShaderModule,
};

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkApplicationInfo {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) p_application_name: *const c_char,
    pub(in crate::desktop::vulkan_nv12) application_version: u32,
    pub(in crate::desktop::vulkan_nv12) p_engine_name: *const c_char,
    pub(in crate::desktop::vulkan_nv12) engine_version: u32,
    pub(in crate::desktop::vulkan_nv12) api_version: u32,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkInstanceCreateInfo {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) flags: u32,
    pub(in crate::desktop::vulkan_nv12) p_application_info: *const VkApplicationInfo,
    pub(in crate::desktop::vulkan_nv12) enabled_layer_count: u32,
    pub(in crate::desktop::vulkan_nv12) pp_enabled_layer_names: *const *const c_char,
    pub(in crate::desktop::vulkan_nv12) enabled_extension_count: u32,
    pub(in crate::desktop::vulkan_nv12) pp_enabled_extension_names: *const *const c_char,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkDeviceQueueCreateInfo {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) flags: u32,
    pub(in crate::desktop::vulkan_nv12) queue_family_index: u32,
    pub(in crate::desktop::vulkan_nv12) queue_count: u32,
    pub(in crate::desktop::vulkan_nv12) p_queue_priorities: *const f32,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkDeviceCreateInfo {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) flags: u32,
    pub(in crate::desktop::vulkan_nv12) queue_create_info_count: u32,
    pub(in crate::desktop::vulkan_nv12) p_queue_create_infos: *const VkDeviceQueueCreateInfo,
    pub(in crate::desktop::vulkan_nv12) enabled_layer_count: u32,
    pub(in crate::desktop::vulkan_nv12) pp_enabled_layer_names: *const *const c_char,
    pub(in crate::desktop::vulkan_nv12) enabled_extension_count: u32,
    pub(in crate::desktop::vulkan_nv12) pp_enabled_extension_names: *const *const c_char,
    pub(in crate::desktop::vulkan_nv12) p_enabled_features: *const c_void,
}

#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub(in crate::desktop::vulkan_nv12) struct VkPhysicalDeviceProperties {
    pub(in crate::desktop::vulkan_nv12) raw: [u8; 824],
}
impl Default for VkPhysicalDeviceProperties {
    fn default() -> Self {
        Self { raw: [0; 824] }
    }
}
impl VkPhysicalDeviceProperties {
    pub(in crate::desktop::vulkan_nv12) fn vendor_id(&self) -> u32 {
        u32::from_ne_bytes(self.raw[8..12].try_into().unwrap())
    }
    pub(in crate::desktop::vulkan_nv12) fn device_name(&self) -> String {
        let end = self.raw[20..276]
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(256);
        String::from_utf8_lossy(&self.raw[20..20 + end]).into_owned()
    }
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkPhysicalDeviceIDProperties {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *mut c_void,
    pub(in crate::desktop::vulkan_nv12) device_uuid: [u8; 16],
    pub(in crate::desktop::vulkan_nv12) driver_uuid: [u8; 16],
    pub(in crate::desktop::vulkan_nv12) device_luid: [u8; 8],
    pub(in crate::desktop::vulkan_nv12) device_node_mask: u32,
    pub(in crate::desktop::vulkan_nv12) device_luid_valid: u32,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkPhysicalDeviceProperties2 {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *mut c_void,
    pub(in crate::desktop::vulkan_nv12) properties: VkPhysicalDeviceProperties,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub(in crate::desktop::vulkan_nv12) struct VkQueueFamilyProperties {
    pub(in crate::desktop::vulkan_nv12) queue_flags: u32,
    pub(in crate::desktop::vulkan_nv12) queue_count: u32,
    pub(in crate::desktop::vulkan_nv12) timestamp_valid_bits: u32,
    pub(in crate::desktop::vulkan_nv12) min_image_transfer_granularity: [u32; 3],
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub(in crate::desktop::vulkan_nv12) struct VkMemoryType {
    pub(in crate::desktop::vulkan_nv12) property_flags: u32,
    pub(in crate::desktop::vulkan_nv12) heap_index: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(in crate::desktop) struct VkPhysicalDeviceMemoryProperties {
    pub(in crate::desktop::vulkan_nv12) memory_type_count: u32,
    pub(in crate::desktop::vulkan_nv12) memory_types: [VkMemoryType; 32],
    pub(in crate::desktop::vulkan_nv12) memory_heap_count: u32,
    pub(in crate::desktop::vulkan_nv12) memory_heaps: [[u64; 2]; 16],
}
impl Default for VkPhysicalDeviceMemoryProperties {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub(in crate::desktop::vulkan_nv12) struct VkExtent3D {
    pub(in crate::desktop::vulkan_nv12) width: u32,
    pub(in crate::desktop::vulkan_nv12) height: u32,
    pub(in crate::desktop::vulkan_nv12) depth: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub(in crate::desktop::vulkan_nv12) struct VkSubresourceLayout {
    pub(in crate::desktop::vulkan_nv12) offset: u64,
    pub(in crate::desktop::vulkan_nv12) size: u64,
    pub(in crate::desktop::vulkan_nv12) row_pitch: u64,
    pub(in crate::desktop::vulkan_nv12) array_pitch: u64,
    pub(in crate::desktop::vulkan_nv12) depth_pitch: u64,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkImageDrmFormatModifierExplicitCreateInfoEXT {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) drm_format_modifier: u64,
    pub(in crate::desktop::vulkan_nv12) drm_format_modifier_plane_count: u32,
    pub(in crate::desktop::vulkan_nv12) p_plane_layouts: *const VkSubresourceLayout,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkExternalMemoryImageCreateInfo {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) handle_types: u32,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkImageCreateInfo {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) flags: u32,
    pub(in crate::desktop::vulkan_nv12) image_type: u32,
    pub(in crate::desktop::vulkan_nv12) format: u32,
    pub(in crate::desktop::vulkan_nv12) extent: VkExtent3D,
    pub(in crate::desktop::vulkan_nv12) mip_levels: u32,
    pub(in crate::desktop::vulkan_nv12) array_layers: u32,
    pub(in crate::desktop::vulkan_nv12) samples: u32,
    pub(in crate::desktop::vulkan_nv12) tiling: u32,
    pub(in crate::desktop::vulkan_nv12) usage: u32,
    pub(in crate::desktop::vulkan_nv12) sharing_mode: u32,
    pub(in crate::desktop::vulkan_nv12) queue_family_index_count: u32,
    pub(in crate::desktop::vulkan_nv12) p_queue_family_indices: *const u32,
    pub(in crate::desktop::vulkan_nv12) initial_layout: u32,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkExternalMemoryBufferCreateInfo {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) handle_types: u32,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkBufferCreateInfo {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) flags: u32,
    pub(in crate::desktop::vulkan_nv12) size: u64,
    pub(in crate::desktop::vulkan_nv12) usage: u32,
    pub(in crate::desktop::vulkan_nv12) sharing_mode: u32,
    pub(in crate::desktop::vulkan_nv12) queue_family_index_count: u32,
    pub(in crate::desktop::vulkan_nv12) p_queue_family_indices: *const u32,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkMemoryRequirements {
    pub(in crate::desktop::vulkan_nv12) size: u64,
    pub(in crate::desktop::vulkan_nv12) alignment: u64,
    pub(in crate::desktop::vulkan_nv12) memory_type_bits: u32,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkExportMemoryAllocateInfo {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) handle_types: u32,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkImportMemoryFdInfoKHR {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) handle_type: u32,
    pub(in crate::desktop::vulkan_nv12) fd: i32,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkMemoryDedicatedAllocateInfo {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) image: VkImage,
    pub(in crate::desktop::vulkan_nv12) buffer: VkBuffer,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkMemoryAllocateInfo {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) allocation_size: u64,
    pub(in crate::desktop::vulkan_nv12) memory_type_index: u32,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkMemoryGetFdInfoKHR {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) memory: VkDeviceMemory,
    pub(in crate::desktop::vulkan_nv12) handle_type: u32,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkMemoryFdPropertiesKHR {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *mut c_void,
    pub(in crate::desktop::vulkan_nv12) memory_type_bits: u32,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkImageSubresourceRange {
    pub(in crate::desktop::vulkan_nv12) aspect_mask: u32,
    pub(in crate::desktop::vulkan_nv12) base_mip_level: u32,
    pub(in crate::desktop::vulkan_nv12) level_count: u32,
    pub(in crate::desktop::vulkan_nv12) base_array_layer: u32,
    pub(in crate::desktop::vulkan_nv12) layer_count: u32,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkImageViewCreateInfo {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) flags: u32,
    pub(in crate::desktop::vulkan_nv12) image: VkImage,
    pub(in crate::desktop::vulkan_nv12) view_type: u32,
    pub(in crate::desktop::vulkan_nv12) format: u32,
    pub(in crate::desktop::vulkan_nv12) components: [u32; 4],
    pub(in crate::desktop::vulkan_nv12) subresource_range: VkImageSubresourceRange,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkSamplerCreateInfo {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) flags: u32,
    pub(in crate::desktop::vulkan_nv12) mag_filter: u32,
    pub(in crate::desktop::vulkan_nv12) min_filter: u32,
    pub(in crate::desktop::vulkan_nv12) mipmap_mode: u32,
    pub(in crate::desktop::vulkan_nv12) address_mode_u: u32,
    pub(in crate::desktop::vulkan_nv12) address_mode_v: u32,
    pub(in crate::desktop::vulkan_nv12) address_mode_w: u32,
    pub(in crate::desktop::vulkan_nv12) mip_lod_bias: f32,
    pub(in crate::desktop::vulkan_nv12) anisotropy_enable: u32,
    pub(in crate::desktop::vulkan_nv12) max_anisotropy: f32,
    pub(in crate::desktop::vulkan_nv12) compare_enable: u32,
    pub(in crate::desktop::vulkan_nv12) compare_op: u32,
    pub(in crate::desktop::vulkan_nv12) min_lod: f32,
    pub(in crate::desktop::vulkan_nv12) max_lod: f32,
    pub(in crate::desktop::vulkan_nv12) border_color: u32,
    pub(in crate::desktop::vulkan_nv12) unnormalized_coordinates: u32,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkShaderModuleCreateInfo {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) flags: u32,
    pub(in crate::desktop::vulkan_nv12) code_size: usize,
    pub(in crate::desktop::vulkan_nv12) p_code: *const u32,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkDescriptorSetLayoutBinding {
    pub(in crate::desktop::vulkan_nv12) binding: u32,
    pub(in crate::desktop::vulkan_nv12) descriptor_type: u32,
    pub(in crate::desktop::vulkan_nv12) descriptor_count: u32,
    pub(in crate::desktop::vulkan_nv12) stage_flags: u32,
    pub(in crate::desktop::vulkan_nv12) p_immutable_samplers: *const VkSampler,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkDescriptorSetLayoutCreateInfo {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) flags: u32,
    pub(in crate::desktop::vulkan_nv12) binding_count: u32,
    pub(in crate::desktop::vulkan_nv12) p_bindings: *const VkDescriptorSetLayoutBinding,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkDescriptorPoolSize {
    pub(in crate::desktop::vulkan_nv12) ty: u32,
    pub(in crate::desktop::vulkan_nv12) descriptor_count: u32,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkDescriptorPoolCreateInfo {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) flags: u32,
    pub(in crate::desktop::vulkan_nv12) max_sets: u32,
    pub(in crate::desktop::vulkan_nv12) pool_size_count: u32,
    pub(in crate::desktop::vulkan_nv12) p_pool_sizes: *const VkDescriptorPoolSize,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkDescriptorSetAllocateInfo {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) descriptor_pool: VkDescriptorPool,
    pub(in crate::desktop::vulkan_nv12) descriptor_set_count: u32,
    pub(in crate::desktop::vulkan_nv12) p_set_layouts: *const VkDescriptorSetLayout,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkDescriptorImageInfo {
    pub(in crate::desktop::vulkan_nv12) sampler: VkSampler,
    pub(in crate::desktop::vulkan_nv12) image_view: VkImageView,
    pub(in crate::desktop::vulkan_nv12) image_layout: u32,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkDescriptorBufferInfo {
    pub(in crate::desktop::vulkan_nv12) buffer: VkBuffer,
    pub(in crate::desktop::vulkan_nv12) offset: u64,
    pub(in crate::desktop::vulkan_nv12) range: u64,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkWriteDescriptorSet {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) dst_set: VkDescriptorSet,
    pub(in crate::desktop::vulkan_nv12) dst_binding: u32,
    pub(in crate::desktop::vulkan_nv12) dst_array_element: u32,
    pub(in crate::desktop::vulkan_nv12) descriptor_count: u32,
    pub(in crate::desktop::vulkan_nv12) descriptor_type: u32,
    pub(in crate::desktop::vulkan_nv12) p_image_info: *const VkDescriptorImageInfo,
    pub(in crate::desktop::vulkan_nv12) p_buffer_info: *const VkDescriptorBufferInfo,
    pub(in crate::desktop::vulkan_nv12) p_texel_buffer_view: *const u64,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkPushConstantRange {
    pub(in crate::desktop::vulkan_nv12) stage_flags: u32,
    pub(in crate::desktop::vulkan_nv12) offset: u32,
    pub(in crate::desktop::vulkan_nv12) size: u32,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkPipelineLayoutCreateInfo {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) flags: u32,
    pub(in crate::desktop::vulkan_nv12) set_layout_count: u32,
    pub(in crate::desktop::vulkan_nv12) p_set_layouts: *const VkDescriptorSetLayout,
    pub(in crate::desktop::vulkan_nv12) push_constant_range_count: u32,
    pub(in crate::desktop::vulkan_nv12) p_push_constant_ranges: *const VkPushConstantRange,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkPipelineShaderStageCreateInfo {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) flags: u32,
    pub(in crate::desktop::vulkan_nv12) stage: u32,
    pub(in crate::desktop::vulkan_nv12) module: VkShaderModule,
    pub(in crate::desktop::vulkan_nv12) p_name: *const c_char,
    pub(in crate::desktop::vulkan_nv12) p_specialization_info: *const c_void,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkComputePipelineCreateInfo {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) flags: u32,
    pub(in crate::desktop::vulkan_nv12) stage: VkPipelineShaderStageCreateInfo,
    pub(in crate::desktop::vulkan_nv12) layout: VkPipelineLayout,
    pub(in crate::desktop::vulkan_nv12) base_pipeline_handle: VkPipeline,
    pub(in crate::desktop::vulkan_nv12) base_pipeline_index: i32,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkCommandPoolCreateInfo {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) flags: u32,
    pub(in crate::desktop::vulkan_nv12) queue_family_index: u32,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkCommandBufferAllocateInfo {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) command_pool: VkCommandPool,
    pub(in crate::desktop::vulkan_nv12) level: u32,
    pub(in crate::desktop::vulkan_nv12) command_buffer_count: u32,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkCommandBufferBeginInfo {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) flags: u32,
    pub(in crate::desktop::vulkan_nv12) p_inheritance_info: *const c_void,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkImageMemoryBarrier {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) src_access_mask: u32,
    pub(in crate::desktop::vulkan_nv12) dst_access_mask: u32,
    pub(in crate::desktop::vulkan_nv12) old_layout: u32,
    pub(in crate::desktop::vulkan_nv12) new_layout: u32,
    pub(in crate::desktop::vulkan_nv12) src_queue_family_index: u32,
    pub(in crate::desktop::vulkan_nv12) dst_queue_family_index: u32,
    pub(in crate::desktop::vulkan_nv12) image: VkImage,
    pub(in crate::desktop::vulkan_nv12) subresource_range: VkImageSubresourceRange,
}

#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkBufferMemoryBarrier {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *const c_void,
    pub(in crate::desktop::vulkan_nv12) src_access_mask: u32,
    pub(in crate::desktop::vulkan_nv12) dst_access_mask: u32,
    pub(in crate::desktop::vulkan_nv12) src_queue_family_index: u32,
    pub(in crate::desktop::vulkan_nv12) dst_queue_family_index: u32,
    pub(in crate::desktop::vulkan_nv12) buffer: VkBuffer,
    pub(in crate::desktop::vulkan_nv12) offset: u64,
    pub(in crate::desktop::vulkan_nv12) size: u64,
}

#[repr(C)]
pub(in crate::desktop::vulkan_nv12) struct VkExtensionProperties {
    pub(in crate::desktop::vulkan_nv12) name: [c_char; 256],
    pub(in crate::desktop::vulkan_nv12) spec_version: u32,
}
#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkFormatProperties2 {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *mut c_void,
    pub(in crate::desktop::vulkan_nv12) properties: [u32; 3],
}
#[repr(C)]
#[derive(Default, Clone, Copy)]
pub(in crate::desktop::vulkan_nv12) struct VkDrmModifierProperties {
    pub(in crate::desktop::vulkan_nv12) modifier: u64,
    pub(in crate::desktop::vulkan_nv12) plane_count: u32,
    pub(in crate::desktop::vulkan_nv12) features: u32,
}
#[repr(C)]
#[derive(Default)]
pub(in crate::desktop::vulkan_nv12) struct VkDrmModifierList {
    pub(in crate::desktop::vulkan_nv12) s_type: i32,
    pub(in crate::desktop::vulkan_nv12) p_next: *mut c_void,
    pub(in crate::desktop::vulkan_nv12) count: u32,
    pub(in crate::desktop::vulkan_nv12) properties: *mut VkDrmModifierProperties,
}
