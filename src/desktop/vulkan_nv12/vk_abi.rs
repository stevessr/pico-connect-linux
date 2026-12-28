use super::*;

pub(super) const BGRA_TO_NV12_SPV: &[u8] = include_bytes!("../shaders/bgra_to_nv12.spv");
pub(super) const BGRA_TO_NV12_OPT_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/bgra_to_nv12_opt.spv"));
pub(super) const BGRA_TO_NV12_FP16_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/bgra_to_nv12_fp16.spv"));

pub(super) const VK_SUCCESS: i32 = 0;
pub(super) const VK_API_VERSION_1_2: u32 = (1 << 22) | (2 << 12);
pub(super) const VK_QUEUE_FAMILY_IGNORED: u32 = u32::MAX;
pub(super) const VK_QUEUE_FAMILY_EXTERNAL: u32 = u32::MAX - 1;
pub(super) const VK_QUEUE_FAMILY_FOREIGN: u32 = u32::MAX - 2;
pub(super) const VK_WHOLE_SIZE: u64 = u64::MAX;

pub(super) const VK_FORMAT_R8G8B8A8_UNORM: u32 = 37;
pub(super) const VK_FORMAT_B8G8R8A8_UNORM: u32 = 44;
pub(super) const VK_IMAGE_TYPE_2D: u32 = 1;
pub(super) const VK_IMAGE_VIEW_TYPE_2D: u32 = 1;
pub(super) const VK_SAMPLE_COUNT_1_BIT: u32 = 1;
pub(super) const VK_IMAGE_TILING_OPTIMAL: u32 = 0;
pub(super) const VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT: u32 = 1000158000;
pub(super) const VK_IMAGE_LAYOUT_UNDEFINED: u32 = 0;
pub(super) const VK_IMAGE_LAYOUT_GENERAL: u32 = 1;
pub(super) const VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL: u32 = 5;
pub(super) const VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL: u32 = 7;
pub(super) const VK_IMAGE_USAGE_TRANSFER_DST_BIT: u32 = 2;
pub(super) const VK_IMAGE_USAGE_SAMPLED_BIT: u32 = 4;
pub(super) const VK_IMAGE_ASPECT_COLOR_BIT: u32 = 1;
pub(super) const VK_SHARING_MODE_EXCLUSIVE: u32 = 0;

pub(super) const VK_BUFFER_USAGE_TRANSFER_SRC_BIT: u32 = 1;
pub(super) const VK_BUFFER_USAGE_STORAGE_BUFFER_BIT: u32 = 32;

pub(super) const VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT: u32 = 1;
pub(super) const VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT: u32 = 2;
pub(super) const VK_MEMORY_PROPERTY_HOST_COHERENT_BIT: u32 = 4;

pub(super) const VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT: u32 = 1;
pub(super) const VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT: u32 = 512;

pub(super) const VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER: u32 = 1;
pub(super) const VK_DESCRIPTOR_TYPE_STORAGE_BUFFER: u32 = 7;
pub(super) const VK_SHADER_STAGE_COMPUTE_BIT: u32 = 32;
pub(super) const VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT: u32 = 1;
pub(super) const VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT: u32 = 2048;
pub(super) const VK_PIPELINE_STAGE_TRANSFER_BIT: u32 = 4096;
pub(super) const VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT: u32 = 8192;

pub(super) const VK_ACCESS_SHADER_READ_BIT: u32 = 32;
pub(super) const VK_ACCESS_SHADER_WRITE_BIT: u32 = 64;
pub(super) const VK_ACCESS_TRANSFER_WRITE_BIT: u32 = 4096;

pub(super) const VK_QUEUE_COMPUTE_BIT: u32 = 2;
pub(super) const VK_FILTER_LINEAR: u32 = 1;
pub(super) const VK_SAMPLER_MIPMAP_MODE_NEAREST: u32 = 0;
pub(super) const VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE: u32 = 2;
pub(super) const VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT: u32 = 2;
pub(super) const VK_COMMAND_BUFFER_LEVEL_PRIMARY: u32 = 0;
pub(super) const VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT: u32 = 1;
pub(super) const VK_DESCRIPTOR_POOL_CREATE_FREE_DESCRIPTOR_SET_BIT: u32 = 1;

pub(super) const VK_STRUCTURE_TYPE_APPLICATION_INFO: i32 = 0;
pub(super) const VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO: i32 = 1;
pub(super) const VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO: i32 = 2;
pub(super) const VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO: i32 = 3;
pub(super) const VK_STRUCTURE_TYPE_SUBMIT_INFO: i32 = 4;
pub(super) const VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO: i32 = 5;
pub(super) const VK_STRUCTURE_TYPE_FENCE_CREATE_INFO: i32 = 8;
pub(super) const VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO: i32 = 12;
pub(super) const VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO: i32 = 14;
pub(super) const VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO: i32 = 15;
pub(super) const VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO: i32 = 16;
pub(super) const VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO: i32 = 18;
pub(super) const VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO: i32 = 29;
pub(super) const VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO: i32 = 30;
pub(super) const VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO: i32 = 31;
pub(super) const VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO: i32 = 32;
pub(super) const VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO: i32 = 33;
pub(super) const VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO: i32 = 34;
pub(super) const VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET: i32 = 35;
pub(super) const VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO: i32 = 39;
pub(super) const VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO: i32 = 40;
pub(super) const VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO: i32 = 42;
pub(super) const VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER: i32 = 45;
pub(super) const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2: i32 = 1000059001;
pub(super) const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES: i32 = 1000071004;
pub(super) const VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_BUFFER_CREATE_INFO: i32 = 1000072000;
pub(super) const VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO: i32 = 1000072001;
pub(super) const VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO: i32 = 1000072002;
pub(super) const VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR: i32 = 1000074000;
pub(super) const VK_STRUCTURE_TYPE_MEMORY_FD_PROPERTIES_KHR: i32 = 1000074001;
pub(super) const VK_STRUCTURE_TYPE_MEMORY_GET_FD_INFO_KHR: i32 = 1000074002;
pub(super) const VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO: i32 = 1000127001;
pub(super) const VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_EXPLICIT_CREATE_INFO_EXT: i32 = 1000158004;
pub(super) const VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO: i32 = 9;
pub(super) const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2: i32 = 1000059000;
pub(super) const VK_STRUCTURE_TYPE_EXPORT_SEMAPHORE_CREATE_INFO: i32 = 1000077000;
pub(super) const VK_STRUCTURE_TYPE_IMPORT_SEMAPHORE_FD_INFO_KHR: i32 = 1000079000;
pub(super) const VK_STRUCTURE_TYPE_SEMAPHORE_GET_FD_INFO_KHR: i32 = 1000079001;
pub(super) const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_TIMELINE_SEMAPHORE_FEATURES: i32 = 1000207000;
pub(super) const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SHADER_FLOAT16_INT8_FEATURES: i32 = 1000082000;
pub(super) const VK_STRUCTURE_TYPE_SEMAPHORE_TYPE_CREATE_INFO: i32 = 1000207002;
pub(super) const VK_STRUCTURE_TYPE_TIMELINE_SEMAPHORE_SUBMIT_INFO: i32 = 1000207003;
pub(super) const VK_SEMAPHORE_TYPE_TIMELINE: u32 = 1;
pub(super) const VK_SEMAPHORE_IMPORT_TEMPORARY_BIT: u32 = 1;
pub(super) const VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD_BIT: u32 = 1;
pub(super) const VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT: u32 = 0x10;
pub(super) const DMA_BUF_IOCTL_EXPORT_SYNC_FILE: libc::c_ulong = 0xC008_6202;
pub(super) const DMA_BUF_SYNC_READ: u32 = 1;

#[repr(C)]
pub(super) struct DmaBufExportSyncFile {
    pub(super) flags: u32,
    pub(super) fd: i32,
}

pub(super) type VkInstance = *mut c_void;
pub(super) type VkPhysicalDevice = *mut c_void;
pub(super) type VkDevice = *mut c_void;
pub(super) type VkQueue = *mut c_void;
pub(super) type VkSemaphore = u64;
pub(super) type VkCommandBuffer = *mut c_void;

pub(super) type VkImage = u64;
pub(super) type VkBuffer = u64;
pub(super) type VkDeviceMemory = u64;
pub(super) type VkImageView = u64;
pub(super) type VkSampler = u64;
pub(super) type VkShaderModule = u64;
pub(super) type VkDescriptorSetLayout = u64;
pub(super) type VkDescriptorPool = u64;
pub(super) type VkDescriptorSet = u64;
pub(super) type VkPipelineLayout = u64;
pub(super) type VkPipeline = u64;
pub(super) type VkCommandPool = u64;
pub(super) type VkFence = u64;

#[repr(C)]
#[derive(Default)]
pub(super) struct VkApplicationInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) p_application_name: *const c_char,
    pub(super) application_version: u32,
    pub(super) p_engine_name: *const c_char,
    pub(super) engine_version: u32,
    pub(super) api_version: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkInstanceCreateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) flags: u32,
    pub(super) p_application_info: *const VkApplicationInfo,
    pub(super) enabled_layer_count: u32,
    pub(super) pp_enabled_layer_names: *const *const c_char,
    pub(super) enabled_extension_count: u32,
    pub(super) pp_enabled_extension_names: *const *const c_char,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkDeviceQueueCreateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) flags: u32,
    pub(super) queue_family_index: u32,
    pub(super) queue_count: u32,
    pub(super) p_queue_priorities: *const f32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkDeviceCreateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) flags: u32,
    pub(super) queue_create_info_count: u32,
    pub(super) p_queue_create_infos: *const VkDeviceQueueCreateInfo,
    pub(super) enabled_layer_count: u32,
    pub(super) pp_enabled_layer_names: *const *const c_char,
    pub(super) enabled_extension_count: u32,
    pub(super) pp_enabled_extension_names: *const *const c_char,
    pub(super) p_enabled_features: *const c_void,
}

#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub(super) struct VkPhysicalDeviceProperties {
    pub(super) raw: [u8; 824],
}
impl Default for VkPhysicalDeviceProperties {
    fn default() -> Self {
        Self { raw: [0; 824] }
    }
}
impl VkPhysicalDeviceProperties {
    pub(super) fn vendor_id(&self) -> u32 {
        u32::from_ne_bytes(self.raw[8..12].try_into().unwrap())
    }
    pub(super) fn device_name(&self) -> String {
        let end = self.raw[20..276]
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(256);
        String::from_utf8_lossy(&self.raw[20..20 + end]).into_owned()
    }
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkPhysicalDeviceIDProperties {
    pub(super) s_type: i32,
    pub(super) p_next: *mut c_void,
    pub(super) device_uuid: [u8; 16],
    pub(super) driver_uuid: [u8; 16],
    pub(super) device_luid: [u8; 8],
    pub(super) device_node_mask: u32,
    pub(super) device_luid_valid: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkPhysicalDeviceProperties2 {
    pub(super) s_type: i32,
    pub(super) p_next: *mut c_void,
    pub(super) properties: VkPhysicalDeviceProperties,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub(super) struct VkQueueFamilyProperties {
    pub(super) queue_flags: u32,
    pub(super) queue_count: u32,
    pub(super) timestamp_valid_bits: u32,
    pub(super) min_image_transfer_granularity: [u32; 3],
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub(super) struct VkMemoryType {
    pub(super) property_flags: u32,
    pub(super) heap_index: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(in crate::desktop) struct VkPhysicalDeviceMemoryProperties {
    pub(super) memory_type_count: u32,
    pub(super) memory_types: [VkMemoryType; 32],
    pub(super) memory_heap_count: u32,
    pub(super) memory_heaps: [[u64; 2]; 16],
}
impl Default for VkPhysicalDeviceMemoryProperties {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub(super) struct VkExtent3D {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) depth: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub(super) struct VkSubresourceLayout {
    pub(super) offset: u64,
    pub(super) size: u64,
    pub(super) row_pitch: u64,
    pub(super) array_pitch: u64,
    pub(super) depth_pitch: u64,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkImageDrmFormatModifierExplicitCreateInfoEXT {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) drm_format_modifier: u64,
    pub(super) drm_format_modifier_plane_count: u32,
    pub(super) p_plane_layouts: *const VkSubresourceLayout,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkExternalMemoryImageCreateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) handle_types: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkImageCreateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) flags: u32,
    pub(super) image_type: u32,
    pub(super) format: u32,
    pub(super) extent: VkExtent3D,
    pub(super) mip_levels: u32,
    pub(super) array_layers: u32,
    pub(super) samples: u32,
    pub(super) tiling: u32,
    pub(super) usage: u32,
    pub(super) sharing_mode: u32,
    pub(super) queue_family_index_count: u32,
    pub(super) p_queue_family_indices: *const u32,
    pub(super) initial_layout: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkExternalMemoryBufferCreateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) handle_types: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkBufferCreateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) flags: u32,
    pub(super) size: u64,
    pub(super) usage: u32,
    pub(super) sharing_mode: u32,
    pub(super) queue_family_index_count: u32,
    pub(super) p_queue_family_indices: *const u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkMemoryRequirements {
    pub(super) size: u64,
    pub(super) alignment: u64,
    pub(super) memory_type_bits: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkExportMemoryAllocateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) handle_types: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkImportMemoryFdInfoKHR {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) handle_type: u32,
    pub(super) fd: i32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkMemoryDedicatedAllocateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) image: VkImage,
    pub(super) buffer: VkBuffer,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkMemoryAllocateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) allocation_size: u64,
    pub(super) memory_type_index: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkMemoryGetFdInfoKHR {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) memory: VkDeviceMemory,
    pub(super) handle_type: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkMemoryFdPropertiesKHR {
    pub(super) s_type: i32,
    pub(super) p_next: *mut c_void,
    pub(super) memory_type_bits: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkImageSubresourceRange {
    pub(super) aspect_mask: u32,
    pub(super) base_mip_level: u32,
    pub(super) level_count: u32,
    pub(super) base_array_layer: u32,
    pub(super) layer_count: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkImageViewCreateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) flags: u32,
    pub(super) image: VkImage,
    pub(super) view_type: u32,
    pub(super) format: u32,
    pub(super) components: [u32; 4],
    pub(super) subresource_range: VkImageSubresourceRange,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkSamplerCreateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) flags: u32,
    pub(super) mag_filter: u32,
    pub(super) min_filter: u32,
    pub(super) mipmap_mode: u32,
    pub(super) address_mode_u: u32,
    pub(super) address_mode_v: u32,
    pub(super) address_mode_w: u32,
    pub(super) mip_lod_bias: f32,
    pub(super) anisotropy_enable: u32,
    pub(super) max_anisotropy: f32,
    pub(super) compare_enable: u32,
    pub(super) compare_op: u32,
    pub(super) min_lod: f32,
    pub(super) max_lod: f32,
    pub(super) border_color: u32,
    pub(super) unnormalized_coordinates: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkShaderModuleCreateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) flags: u32,
    pub(super) code_size: usize,
    pub(super) p_code: *const u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkDescriptorSetLayoutBinding {
    pub(super) binding: u32,
    pub(super) descriptor_type: u32,
    pub(super) descriptor_count: u32,
    pub(super) stage_flags: u32,
    pub(super) p_immutable_samplers: *const VkSampler,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkDescriptorSetLayoutCreateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) flags: u32,
    pub(super) binding_count: u32,
    pub(super) p_bindings: *const VkDescriptorSetLayoutBinding,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkDescriptorPoolSize {
    pub(super) ty: u32,
    pub(super) descriptor_count: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkDescriptorPoolCreateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) flags: u32,
    pub(super) max_sets: u32,
    pub(super) pool_size_count: u32,
    pub(super) p_pool_sizes: *const VkDescriptorPoolSize,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkDescriptorSetAllocateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) descriptor_pool: VkDescriptorPool,
    pub(super) descriptor_set_count: u32,
    pub(super) p_set_layouts: *const VkDescriptorSetLayout,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkDescriptorImageInfo {
    pub(super) sampler: VkSampler,
    pub(super) image_view: VkImageView,
    pub(super) image_layout: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkDescriptorBufferInfo {
    pub(super) buffer: VkBuffer,
    pub(super) offset: u64,
    pub(super) range: u64,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkWriteDescriptorSet {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) dst_set: VkDescriptorSet,
    pub(super) dst_binding: u32,
    pub(super) dst_array_element: u32,
    pub(super) descriptor_count: u32,
    pub(super) descriptor_type: u32,
    pub(super) p_image_info: *const VkDescriptorImageInfo,
    pub(super) p_buffer_info: *const VkDescriptorBufferInfo,
    pub(super) p_texel_buffer_view: *const u64,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkPushConstantRange {
    pub(super) stage_flags: u32,
    pub(super) offset: u32,
    pub(super) size: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkPipelineLayoutCreateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) flags: u32,
    pub(super) set_layout_count: u32,
    pub(super) p_set_layouts: *const VkDescriptorSetLayout,
    pub(super) push_constant_range_count: u32,
    pub(super) p_push_constant_ranges: *const VkPushConstantRange,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkPipelineShaderStageCreateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) flags: u32,
    pub(super) stage: u32,
    pub(super) module: VkShaderModule,
    pub(super) p_name: *const c_char,
    pub(super) p_specialization_info: *const c_void,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkComputePipelineCreateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) flags: u32,
    pub(super) stage: VkPipelineShaderStageCreateInfo,
    pub(super) layout: VkPipelineLayout,
    pub(super) base_pipeline_handle: VkPipeline,
    pub(super) base_pipeline_index: i32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkCommandPoolCreateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) flags: u32,
    pub(super) queue_family_index: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkCommandBufferAllocateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) command_pool: VkCommandPool,
    pub(super) level: u32,
    pub(super) command_buffer_count: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkCommandBufferBeginInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) flags: u32,
    pub(super) p_inheritance_info: *const c_void,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkImageMemoryBarrier {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) src_access_mask: u32,
    pub(super) dst_access_mask: u32,
    pub(super) old_layout: u32,
    pub(super) new_layout: u32,
    pub(super) src_queue_family_index: u32,
    pub(super) dst_queue_family_index: u32,
    pub(super) image: VkImage,
    pub(super) subresource_range: VkImageSubresourceRange,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkBufferMemoryBarrier {
    pub(super) s_type: i32, pub(super) p_next: *const c_void,
    pub(super) src_access_mask: u32, pub(super) dst_access_mask: u32,
    pub(super) src_queue_family_index: u32, pub(super) dst_queue_family_index: u32,
    pub(super) buffer: VkBuffer, pub(super) offset: u64, pub(super) size: u64,
}

#[repr(C)]
pub(super) struct VkExtensionProperties { pub(super) name: [c_char; 256], pub(super) spec_version: u32 }
#[repr(C)]
#[derive(Default)]
pub(super) struct VkFormatProperties2 {
    pub(super) s_type: i32, pub(super) p_next: *mut c_void, pub(super) properties: [u32; 3],
}
#[repr(C)]
#[derive(Default, Clone, Copy)]
pub(super) struct VkDrmModifierProperties {
    pub(super) modifier: u64, pub(super) plane_count: u32, pub(super) features: u32,
}
#[repr(C)]
#[derive(Default)]
pub(super) struct VkDrmModifierList {
    pub(super) s_type: i32, pub(super) p_next: *mut c_void,
    pub(super) count: u32, pub(super) properties: *mut VkDrmModifierProperties,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkMemoryBarrier {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) src_access_mask: u32,
    pub(super) dst_access_mask: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkSubmitInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) wait_semaphore_count: u32,
    pub(super) p_wait_semaphores: *const u64,
    pub(super) p_wait_dst_stage_mask: *const u32,
    pub(super) command_buffer_count: u32,
    pub(super) p_command_buffers: *const VkCommandBuffer,
    pub(super) signal_semaphore_count: u32,
    pub(super) p_signal_semaphores: *const u64,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkFenceCreateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) flags: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkPhysicalDeviceTimelineSemaphoreFeatures {
    pub(super) s_type: i32,
    pub(super) p_next: *mut c_void,
    pub(super) timeline_semaphore: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkPhysicalDeviceShaderFloat16Int8Features {
    pub(super) s_type: i32,
    pub(super) p_next: *mut c_void,
    pub(super) shader_float16: u32,
    pub(super) shader_int8: u32,
}

const _: () = {
    assert!(std::mem::size_of::<VkPhysicalDeviceShaderFloat16Int8Features>() == 24);
};

#[repr(C)]
#[derive(Default)]
pub(super) struct VkSemaphoreCreateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) flags: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkSemaphoreTypeCreateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) semaphore_type: u32,
    pub(super) initial_value: u64,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkExportSemaphoreCreateInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) handle_types: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkSemaphoreGetFdInfoKHR {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) semaphore: VkSemaphore,
    pub(super) handle_type: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkImportSemaphoreFdInfoKHR {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) semaphore: VkSemaphore,
    pub(super) flags: u32,
    pub(super) handle_type: u32,
    pub(super) fd: i32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkTimelineSemaphoreSubmitInfo {
    pub(super) s_type: i32,
    pub(super) p_next: *const c_void,
    pub(super) wait_semaphore_value_count: u32,
    pub(super) p_wait_semaphore_values: *const u64,
    pub(super) signal_semaphore_value_count: u32,
    pub(super) p_signal_semaphore_values: *const u64,
}

#[repr(C)]
pub(super) struct VkPhysicalDeviceFeatures2 {
    pub(super) s_type: i32,
    pub(super) p_next: *mut c_void,
    pub(super) features: [u32; 55],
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
pub(super) struct VkImageSubresourceLayers {
    pub(super) aspect_mask: u32,
    pub(super) mip_level: u32,
    pub(super) base_array_layer: u32,
    pub(super) layer_count: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct VkBufferImageCopy {
    pub(super) buffer_offset: u64,
    pub(super) buffer_row_length: u32,
    pub(super) buffer_image_height: u32,
    pub(super) image_subresource: VkImageSubresourceLayers,
    pub(super) image_offset: [i32; 3],
    pub(super) image_extent: VkExtent3D,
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
pub(super) struct PushParams {
    pub(super) dst_w: u32,
    pub(super) dst_h: u32,
    pub(super) padded_w: u32,
    pub(super) y_stride: u32,
    pub(super) transform: u32,
    pub(super) y_invert: u32,
    pub(super) swap_rb: u32,
}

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
            pub(super) destroy_instance: unsafe extern "C" fn($($di_arg),*),
            $(pub(super) $rfield: unsafe extern "C" fn($($rarg),*) $(-> $rret)?,)*
            $(pub(super) $ofield: Option<unsafe extern "C" fn($($oarg),*) $(-> $oret)?>,)*
        }

        impl VkFns {
            pub(super) unsafe fn load(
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
            unsafe extern "C" fn(VkDevice, *const VkImportSemaphoreFdInfoKHR) -> i32 = c"vkImportSemaphoreFdKHR",
    }
}

unsafe impl Send for VkFns {}
unsafe impl Sync for VkFns {}

pub(super) unsafe fn get_inst_proc(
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

pub(super) unsafe fn get_dev_proc(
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

