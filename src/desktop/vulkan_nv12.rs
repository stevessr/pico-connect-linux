//! Headless Vulkan compute pipeline (`libvulkan.so.1` via `dlopen`) that imports a Wayland
//! DMA-BUF (or SHM fallback) frame, applies rotation/flip, bilinear scaling, right-padding, and
//! BT.709 full-range RGB->NV12 conversion in a single GPU pass into an `OPAQUE_FD` VRAM buffer
//! for zero-copy CUDA/NVENC encoding.

use std::ffi::{CStr, c_char, c_void};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::sync::{Arc, Mutex, OnceLock, Weak, atomic::{AtomicUsize, Ordering}};

use anyhow::{Result, bail};

const BGRA_TO_NV12_SPV: &[u8] = include_bytes!("shaders/bgra_to_nv12.spv");
const BGRA_TO_NV12_OPT_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/bgra_to_nv12_opt.spv"));
const BGRA_TO_NV12_FP16_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/bgra_to_nv12_fp16.spv"));

const VK_SUCCESS: i32 = 0;
const VK_API_VERSION_1_2: u32 = (1 << 22) | (2 << 12);
const VK_QUEUE_FAMILY_IGNORED: u32 = u32::MAX;
const VK_QUEUE_FAMILY_EXTERNAL: u32 = u32::MAX - 1;
const VK_QUEUE_FAMILY_FOREIGN: u32 = u32::MAX - 2;
const VK_WHOLE_SIZE: u64 = u64::MAX;

const VK_FORMAT_R8G8B8A8_UNORM: u32 = 37;
const VK_FORMAT_B8G8R8A8_UNORM: u32 = 44;
const VK_IMAGE_TYPE_2D: u32 = 1;
const VK_IMAGE_VIEW_TYPE_2D: u32 = 1;
const VK_SAMPLE_COUNT_1_BIT: u32 = 1;
const VK_IMAGE_TILING_OPTIMAL: u32 = 0;
const VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT: u32 = 1000158000;
const VK_IMAGE_LAYOUT_UNDEFINED: u32 = 0;
const VK_IMAGE_LAYOUT_GENERAL: u32 = 1;
const VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL: u32 = 5;
const VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL: u32 = 7;
const VK_IMAGE_USAGE_TRANSFER_DST_BIT: u32 = 2;
const VK_IMAGE_USAGE_SAMPLED_BIT: u32 = 4;
const VK_IMAGE_ASPECT_COLOR_BIT: u32 = 1;
const VK_SHARING_MODE_EXCLUSIVE: u32 = 0;

const VK_BUFFER_USAGE_TRANSFER_SRC_BIT: u32 = 1;
const VK_BUFFER_USAGE_STORAGE_BUFFER_BIT: u32 = 32;

const VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT: u32 = 1;
const VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT: u32 = 2;
const VK_MEMORY_PROPERTY_HOST_COHERENT_BIT: u32 = 4;

const VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT: u32 = 1;
const VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT: u32 = 512;

const VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER: u32 = 1;
const VK_DESCRIPTOR_TYPE_STORAGE_BUFFER: u32 = 7;
const VK_SHADER_STAGE_COMPUTE_BIT: u32 = 32;
const VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT: u32 = 1;
const VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT: u32 = 2048;
const VK_PIPELINE_STAGE_TRANSFER_BIT: u32 = 4096;
const VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT: u32 = 8192;

const VK_ACCESS_SHADER_READ_BIT: u32 = 32;
const VK_ACCESS_SHADER_WRITE_BIT: u32 = 64;
const VK_ACCESS_TRANSFER_WRITE_BIT: u32 = 4096;

const VK_QUEUE_COMPUTE_BIT: u32 = 2;
const VK_FILTER_LINEAR: u32 = 1;
const VK_SAMPLER_MIPMAP_MODE_NEAREST: u32 = 0;
const VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE: u32 = 2;
const VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT: u32 = 2;
const VK_COMMAND_BUFFER_LEVEL_PRIMARY: u32 = 0;
const VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT: u32 = 1;
const VK_DESCRIPTOR_POOL_CREATE_FREE_DESCRIPTOR_SET_BIT: u32 = 1;

const VK_STRUCTURE_TYPE_APPLICATION_INFO: i32 = 0;
const VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO: i32 = 1;
const VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO: i32 = 2;
const VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO: i32 = 3;
const VK_STRUCTURE_TYPE_SUBMIT_INFO: i32 = 4;
const VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO: i32 = 5;
const VK_STRUCTURE_TYPE_FENCE_CREATE_INFO: i32 = 8;
const VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO: i32 = 12;
const VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO: i32 = 14;
const VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO: i32 = 15;
const VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO: i32 = 16;
const VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO: i32 = 18;
const VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO: i32 = 29;
const VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO: i32 = 30;
const VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO: i32 = 31;
const VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO: i32 = 32;
const VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO: i32 = 33;
const VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO: i32 = 34;
const VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET: i32 = 35;
const VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO: i32 = 39;
const VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO: i32 = 40;
const VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO: i32 = 42;
const VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER: i32 = 45;
const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2: i32 = 1000059001;
const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES: i32 = 1000071004;
const VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_BUFFER_CREATE_INFO: i32 = 1000072000;
const VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO: i32 = 1000072001;
const VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO: i32 = 1000072002;
const VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR: i32 = 1000074000;
const VK_STRUCTURE_TYPE_MEMORY_FD_PROPERTIES_KHR: i32 = 1000074001;
const VK_STRUCTURE_TYPE_MEMORY_GET_FD_INFO_KHR: i32 = 1000074002;
const VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO: i32 = 1000127001;
const VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_EXPLICIT_CREATE_INFO_EXT: i32 = 1000158004;
const VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO: i32 = 9;
const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2: i32 = 1000059000;
const VK_STRUCTURE_TYPE_EXPORT_SEMAPHORE_CREATE_INFO: i32 = 1000077000;
const VK_STRUCTURE_TYPE_IMPORT_SEMAPHORE_FD_INFO_KHR: i32 = 1000079000;
const VK_STRUCTURE_TYPE_SEMAPHORE_GET_FD_INFO_KHR: i32 = 1000079001;
const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_TIMELINE_SEMAPHORE_FEATURES: i32 = 1000207000;
const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SHADER_FLOAT16_INT8_FEATURES: i32 = 1000082000;
const VK_STRUCTURE_TYPE_SEMAPHORE_TYPE_CREATE_INFO: i32 = 1000207002;
const VK_STRUCTURE_TYPE_TIMELINE_SEMAPHORE_SUBMIT_INFO: i32 = 1000207003;
const VK_SEMAPHORE_TYPE_TIMELINE: u32 = 1;
const VK_SEMAPHORE_IMPORT_TEMPORARY_BIT: u32 = 1;
const VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD_BIT: u32 = 1;
const VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT: u32 = 0x10;
const DMA_BUF_IOCTL_EXPORT_SYNC_FILE: libc::c_ulong = 0xC008_6202;
const DMA_BUF_SYNC_READ: u32 = 1;

#[repr(C)]
struct DmaBufExportSyncFile {
    flags: u32,
    fd: i32,
}

type VkInstance = *mut c_void;
type VkPhysicalDevice = *mut c_void;
type VkDevice = *mut c_void;
type VkQueue = *mut c_void;
type VkSemaphore = u64;
type VkCommandBuffer = *mut c_void;

type VkImage = u64;
type VkBuffer = u64;
type VkDeviceMemory = u64;
type VkImageView = u64;
type VkSampler = u64;
type VkShaderModule = u64;
type VkDescriptorSetLayout = u64;
type VkDescriptorPool = u64;
type VkDescriptorSet = u64;
type VkPipelineLayout = u64;
type VkPipeline = u64;
type VkCommandPool = u64;
type VkFence = u64;

#[repr(C)]
#[derive(Default)]
struct VkApplicationInfo {
    s_type: i32,
    p_next: *const c_void,
    p_application_name: *const c_char,
    application_version: u32,
    p_engine_name: *const c_char,
    engine_version: u32,
    api_version: u32,
}

#[repr(C)]
#[derive(Default)]
struct VkInstanceCreateInfo {
    s_type: i32,
    p_next: *const c_void,
    flags: u32,
    p_application_info: *const VkApplicationInfo,
    enabled_layer_count: u32,
    pp_enabled_layer_names: *const *const c_char,
    enabled_extension_count: u32,
    pp_enabled_extension_names: *const *const c_char,
}

#[repr(C)]
#[derive(Default)]
struct VkDeviceQueueCreateInfo {
    s_type: i32,
    p_next: *const c_void,
    flags: u32,
    queue_family_index: u32,
    queue_count: u32,
    p_queue_priorities: *const f32,
}

#[repr(C)]
#[derive(Default)]
struct VkDeviceCreateInfo {
    s_type: i32,
    p_next: *const c_void,
    flags: u32,
    queue_create_info_count: u32,
    p_queue_create_infos: *const VkDeviceQueueCreateInfo,
    enabled_layer_count: u32,
    pp_enabled_layer_names: *const *const c_char,
    enabled_extension_count: u32,
    pp_enabled_extension_names: *const *const c_char,
    p_enabled_features: *const c_void,
}

#[repr(C, align(8))]
#[derive(Clone, Copy)]
struct VkPhysicalDeviceProperties {
    raw: [u8; 824],
}
impl Default for VkPhysicalDeviceProperties {
    fn default() -> Self {
        Self { raw: [0; 824] }
    }
}
impl VkPhysicalDeviceProperties {
    fn vendor_id(&self) -> u32 {
        u32::from_ne_bytes(self.raw[8..12].try_into().unwrap())
    }
    fn device_name(&self) -> String {
        let end = self.raw[20..276]
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(256);
        String::from_utf8_lossy(&self.raw[20..20 + end]).into_owned()
    }
}

#[repr(C)]
#[derive(Default)]
struct VkPhysicalDeviceIDProperties {
    s_type: i32,
    p_next: *mut c_void,
    device_uuid: [u8; 16],
    driver_uuid: [u8; 16],
    device_luid: [u8; 8],
    device_node_mask: u32,
    device_luid_valid: u32,
}

#[repr(C)]
#[derive(Default)]
struct VkPhysicalDeviceProperties2 {
    s_type: i32,
    p_next: *mut c_void,
    properties: VkPhysicalDeviceProperties,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct VkQueueFamilyProperties {
    queue_flags: u32,
    queue_count: u32,
    timestamp_valid_bits: u32,
    min_image_transfer_granularity: [u32; 3],
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct VkMemoryType {
    property_flags: u32,
    heap_index: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkPhysicalDeviceMemoryProperties {
    memory_type_count: u32,
    memory_types: [VkMemoryType; 32],
    memory_heap_count: u32,
    memory_heaps: [[u64; 2]; 16],
}
impl Default for VkPhysicalDeviceMemoryProperties {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct VkExtent3D {
    width: u32,
    height: u32,
    depth: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct VkSubresourceLayout {
    offset: u64,
    size: u64,
    row_pitch: u64,
    array_pitch: u64,
    depth_pitch: u64,
}

#[repr(C)]
#[derive(Default)]
struct VkImageDrmFormatModifierExplicitCreateInfoEXT {
    s_type: i32,
    p_next: *const c_void,
    drm_format_modifier: u64,
    drm_format_modifier_plane_count: u32,
    p_plane_layouts: *const VkSubresourceLayout,
}

#[repr(C)]
#[derive(Default)]
struct VkExternalMemoryImageCreateInfo {
    s_type: i32,
    p_next: *const c_void,
    handle_types: u32,
}

#[repr(C)]
#[derive(Default)]
struct VkImageCreateInfo {
    s_type: i32,
    p_next: *const c_void,
    flags: u32,
    image_type: u32,
    format: u32,
    extent: VkExtent3D,
    mip_levels: u32,
    array_layers: u32,
    samples: u32,
    tiling: u32,
    usage: u32,
    sharing_mode: u32,
    queue_family_index_count: u32,
    p_queue_family_indices: *const u32,
    initial_layout: u32,
}

#[repr(C)]
#[derive(Default)]
struct VkExternalMemoryBufferCreateInfo {
    s_type: i32,
    p_next: *const c_void,
    handle_types: u32,
}

#[repr(C)]
#[derive(Default)]
struct VkBufferCreateInfo {
    s_type: i32,
    p_next: *const c_void,
    flags: u32,
    size: u64,
    usage: u32,
    sharing_mode: u32,
    queue_family_index_count: u32,
    p_queue_family_indices: *const u32,
}

#[repr(C)]
#[derive(Default)]
struct VkMemoryRequirements {
    size: u64,
    alignment: u64,
    memory_type_bits: u32,
}

#[repr(C)]
#[derive(Default)]
struct VkExportMemoryAllocateInfo {
    s_type: i32,
    p_next: *const c_void,
    handle_types: u32,
}

#[repr(C)]
#[derive(Default)]
struct VkImportMemoryFdInfoKHR {
    s_type: i32,
    p_next: *const c_void,
    handle_type: u32,
    fd: i32,
}

#[repr(C)]
#[derive(Default)]
struct VkMemoryDedicatedAllocateInfo {
    s_type: i32,
    p_next: *const c_void,
    image: VkImage,
    buffer: VkBuffer,
}

#[repr(C)]
#[derive(Default)]
struct VkMemoryAllocateInfo {
    s_type: i32,
    p_next: *const c_void,
    allocation_size: u64,
    memory_type_index: u32,
}

#[repr(C)]
#[derive(Default)]
struct VkMemoryGetFdInfoKHR {
    s_type: i32,
    p_next: *const c_void,
    memory: VkDeviceMemory,
    handle_type: u32,
}

#[repr(C)]
#[derive(Default)]
struct VkMemoryFdPropertiesKHR {
    s_type: i32,
    p_next: *mut c_void,
    memory_type_bits: u32,
}

#[repr(C)]
#[derive(Default)]
struct VkImageSubresourceRange {
    aspect_mask: u32,
    base_mip_level: u32,
    level_count: u32,
    base_array_layer: u32,
    layer_count: u32,
}

#[repr(C)]
#[derive(Default)]
struct VkImageViewCreateInfo {
    s_type: i32,
    p_next: *const c_void,
    flags: u32,
    image: VkImage,
    view_type: u32,
    format: u32,
    components: [u32; 4],
    subresource_range: VkImageSubresourceRange,
}

#[repr(C)]
#[derive(Default)]
struct VkSamplerCreateInfo {
    s_type: i32,
    p_next: *const c_void,
    flags: u32,
    mag_filter: u32,
    min_filter: u32,
    mipmap_mode: u32,
    address_mode_u: u32,
    address_mode_v: u32,
    address_mode_w: u32,
    mip_lod_bias: f32,
    anisotropy_enable: u32,
    max_anisotropy: f32,
    compare_enable: u32,
    compare_op: u32,
    min_lod: f32,
    max_lod: f32,
    border_color: u32,
    unnormalized_coordinates: u32,
}

#[repr(C)]
#[derive(Default)]
struct VkShaderModuleCreateInfo {
    s_type: i32,
    p_next: *const c_void,
    flags: u32,
    code_size: usize,
    p_code: *const u32,
}

#[repr(C)]
#[derive(Default)]
struct VkDescriptorSetLayoutBinding {
    binding: u32,
    descriptor_type: u32,
    descriptor_count: u32,
    stage_flags: u32,
    p_immutable_samplers: *const VkSampler,
}

#[repr(C)]
#[derive(Default)]
struct VkDescriptorSetLayoutCreateInfo {
    s_type: i32,
    p_next: *const c_void,
    flags: u32,
    binding_count: u32,
    p_bindings: *const VkDescriptorSetLayoutBinding,
}

#[repr(C)]
#[derive(Default)]
struct VkDescriptorPoolSize {
    ty: u32,
    descriptor_count: u32,
}

#[repr(C)]
#[derive(Default)]
struct VkDescriptorPoolCreateInfo {
    s_type: i32,
    p_next: *const c_void,
    flags: u32,
    max_sets: u32,
    pool_size_count: u32,
    p_pool_sizes: *const VkDescriptorPoolSize,
}

#[repr(C)]
#[derive(Default)]
struct VkDescriptorSetAllocateInfo {
    s_type: i32,
    p_next: *const c_void,
    descriptor_pool: VkDescriptorPool,
    descriptor_set_count: u32,
    p_set_layouts: *const VkDescriptorSetLayout,
}

#[repr(C)]
#[derive(Default)]
struct VkDescriptorImageInfo {
    sampler: VkSampler,
    image_view: VkImageView,
    image_layout: u32,
}

#[repr(C)]
#[derive(Default)]
struct VkDescriptorBufferInfo {
    buffer: VkBuffer,
    offset: u64,
    range: u64,
}

#[repr(C)]
#[derive(Default)]
struct VkWriteDescriptorSet {
    s_type: i32,
    p_next: *const c_void,
    dst_set: VkDescriptorSet,
    dst_binding: u32,
    dst_array_element: u32,
    descriptor_count: u32,
    descriptor_type: u32,
    p_image_info: *const VkDescriptorImageInfo,
    p_buffer_info: *const VkDescriptorBufferInfo,
    p_texel_buffer_view: *const u64,
}

#[repr(C)]
#[derive(Default)]
struct VkPushConstantRange {
    stage_flags: u32,
    offset: u32,
    size: u32,
}

#[repr(C)]
#[derive(Default)]
struct VkPipelineLayoutCreateInfo {
    s_type: i32,
    p_next: *const c_void,
    flags: u32,
    set_layout_count: u32,
    p_set_layouts: *const VkDescriptorSetLayout,
    push_constant_range_count: u32,
    p_push_constant_ranges: *const VkPushConstantRange,
}

#[repr(C)]
#[derive(Default)]
struct VkPipelineShaderStageCreateInfo {
    s_type: i32,
    p_next: *const c_void,
    flags: u32,
    stage: u32,
    module: VkShaderModule,
    p_name: *const c_char,
    p_specialization_info: *const c_void,
}

#[repr(C)]
#[derive(Default)]
struct VkComputePipelineCreateInfo {
    s_type: i32,
    p_next: *const c_void,
    flags: u32,
    stage: VkPipelineShaderStageCreateInfo,
    layout: VkPipelineLayout,
    base_pipeline_handle: VkPipeline,
    base_pipeline_index: i32,
}

#[repr(C)]
#[derive(Default)]
struct VkCommandPoolCreateInfo {
    s_type: i32,
    p_next: *const c_void,
    flags: u32,
    queue_family_index: u32,
}

#[repr(C)]
#[derive(Default)]
struct VkCommandBufferAllocateInfo {
    s_type: i32,
    p_next: *const c_void,
    command_pool: VkCommandPool,
    level: u32,
    command_buffer_count: u32,
}

#[repr(C)]
#[derive(Default)]
struct VkCommandBufferBeginInfo {
    s_type: i32,
    p_next: *const c_void,
    flags: u32,
    p_inheritance_info: *const c_void,
}

#[repr(C)]
#[derive(Default)]
struct VkImageMemoryBarrier {
    s_type: i32,
    p_next: *const c_void,
    src_access_mask: u32,
    dst_access_mask: u32,
    old_layout: u32,
    new_layout: u32,
    src_queue_family_index: u32,
    dst_queue_family_index: u32,
    image: VkImage,
    subresource_range: VkImageSubresourceRange,
}

#[repr(C)]
#[derive(Default)]
struct VkBufferMemoryBarrier {
    s_type: i32, p_next: *const c_void,
    src_access_mask: u32, dst_access_mask: u32,
    src_queue_family_index: u32, dst_queue_family_index: u32,
    buffer: VkBuffer, offset: u64, size: u64,
}

#[repr(C)]
struct VkExtensionProperties { name: [c_char; 256], spec_version: u32 }
#[repr(C)]
#[derive(Default)]
struct VkFormatProperties2 {
    s_type: i32, p_next: *mut c_void, properties: [u32; 3],
}
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct VkDrmModifierProperties {
    modifier: u64, plane_count: u32, features: u32,
}
#[repr(C)]
#[derive(Default)]
struct VkDrmModifierList {
    s_type: i32, p_next: *mut c_void,
    count: u32, properties: *mut VkDrmModifierProperties,
}

#[repr(C)]
#[derive(Default)]
struct VkMemoryBarrier {
    s_type: i32,
    p_next: *const c_void,
    src_access_mask: u32,
    dst_access_mask: u32,
}

#[repr(C)]
#[derive(Default)]
struct VkSubmitInfo {
    s_type: i32,
    p_next: *const c_void,
    wait_semaphore_count: u32,
    p_wait_semaphores: *const u64,
    p_wait_dst_stage_mask: *const u32,
    command_buffer_count: u32,
    p_command_buffers: *const VkCommandBuffer,
    signal_semaphore_count: u32,
    p_signal_semaphores: *const u64,
}

#[repr(C)]
#[derive(Default)]
struct VkFenceCreateInfo {
    s_type: i32,
    p_next: *const c_void,
    flags: u32,
}

#[repr(C)]
#[derive(Default)]
struct VkPhysicalDeviceTimelineSemaphoreFeatures {
    s_type: i32,
    p_next: *mut c_void,
    timeline_semaphore: u32,
}

#[repr(C)]
#[derive(Default)]
struct VkPhysicalDeviceShaderFloat16Int8Features {
    s_type: i32,
    p_next: *mut c_void,
    shader_float16: u32,
    shader_int8: u32,
}

const _: () = {
    assert!(std::mem::size_of::<VkPhysicalDeviceShaderFloat16Int8Features>() == 24);
};

#[repr(C)]
#[derive(Default)]
struct VkSemaphoreCreateInfo {
    s_type: i32,
    p_next: *const c_void,
    flags: u32,
}

#[repr(C)]
#[derive(Default)]
struct VkSemaphoreTypeCreateInfo {
    s_type: i32,
    p_next: *const c_void,
    semaphore_type: u32,
    initial_value: u64,
}

#[repr(C)]
#[derive(Default)]
struct VkExportSemaphoreCreateInfo {
    s_type: i32,
    p_next: *const c_void,
    handle_types: u32,
}

#[repr(C)]
#[derive(Default)]
struct VkSemaphoreGetFdInfoKHR {
    s_type: i32,
    p_next: *const c_void,
    semaphore: VkSemaphore,
    handle_type: u32,
}

#[repr(C)]
#[derive(Default)]
struct VkImportSemaphoreFdInfoKHR {
    s_type: i32,
    p_next: *const c_void,
    semaphore: VkSemaphore,
    flags: u32,
    handle_type: u32,
    fd: i32,
}

#[repr(C)]
#[derive(Default)]
struct VkTimelineSemaphoreSubmitInfo {
    s_type: i32,
    p_next: *const c_void,
    wait_semaphore_value_count: u32,
    p_wait_semaphore_values: *const u64,
    signal_semaphore_value_count: u32,
    p_signal_semaphore_values: *const u64,
}

#[repr(C)]
struct VkPhysicalDeviceFeatures2 {
    s_type: i32,
    p_next: *mut c_void,
    features: [u32; 55],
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
struct VkImageSubresourceLayers {
    aspect_mask: u32,
    mip_level: u32,
    base_array_layer: u32,
    layer_count: u32,
}

#[repr(C)]
#[derive(Default)]
struct VkBufferImageCopy {
    buffer_offset: u64,
    buffer_row_length: u32,
    buffer_image_height: u32,
    image_subresource: VkImageSubresourceLayers,
    image_offset: [i32; 3],
    image_extent: VkExtent3D,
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
struct PushParams {
    dst_w: u32,
    dst_h: u32,
    padded_w: u32,
    y_stride: u32,
    transform: u32,
    y_invert: u32,
    swap_rb: u32,
}

struct VkFns {
    destroy_instance: unsafe extern "C" fn(VkInstance, *const c_void),
    destroy_device: unsafe extern "C" fn(VkDevice, *const c_void),
    get_device_queue: unsafe extern "C" fn(VkDevice, u32, u32, *mut VkQueue),
    create_image: unsafe extern "C" fn(
        VkDevice,
        *const VkImageCreateInfo,
        *const c_void,
        *mut VkImage,
    ) -> i32,
    destroy_image: unsafe extern "C" fn(VkDevice, VkImage, *const c_void),
    get_image_memory_requirements:
        unsafe extern "C" fn(VkDevice, VkImage, *mut VkMemoryRequirements),
    bind_image_memory: unsafe extern "C" fn(VkDevice, VkImage, VkDeviceMemory, u64) -> i32,
    create_buffer: unsafe extern "C" fn(
        VkDevice,
        *const VkBufferCreateInfo,
        *const c_void,
        *mut VkBuffer,
    ) -> i32,
    destroy_buffer: unsafe extern "C" fn(VkDevice, VkBuffer, *const c_void),
    get_buffer_memory_requirements:
        unsafe extern "C" fn(VkDevice, VkBuffer, *mut VkMemoryRequirements),
    bind_buffer_memory: unsafe extern "C" fn(VkDevice, VkBuffer, VkDeviceMemory, u64) -> i32,
    allocate_memory: unsafe extern "C" fn(
        VkDevice,
        *const VkMemoryAllocateInfo,
        *const c_void,
        *mut VkDeviceMemory,
    ) -> i32,
    free_memory: unsafe extern "C" fn(VkDevice, VkDeviceMemory, *const c_void),
    map_memory:
        unsafe extern "C" fn(VkDevice, VkDeviceMemory, u64, u64, u32, *mut *mut c_void) -> i32,
    unmap_memory: unsafe extern "C" fn(VkDevice, VkDeviceMemory),
    get_memory_fd_khr: unsafe extern "C" fn(VkDevice, *const VkMemoryGetFdInfoKHR, *mut i32) -> i32,
    get_memory_fd_properties_khr:
        unsafe extern "C" fn(VkDevice, u32, i32, *mut VkMemoryFdPropertiesKHR) -> i32,
    create_image_view: unsafe extern "C" fn(
        VkDevice,
        *const VkImageViewCreateInfo,
        *const c_void,
        *mut VkImageView,
    ) -> i32,
    destroy_image_view: unsafe extern "C" fn(VkDevice, VkImageView, *const c_void),
    create_sampler: unsafe extern "C" fn(
        VkDevice,
        *const VkSamplerCreateInfo,
        *const c_void,
        *mut VkSampler,
    ) -> i32,
    destroy_sampler: unsafe extern "C" fn(VkDevice, VkSampler, *const c_void),
    create_shader_module: unsafe extern "C" fn(
        VkDevice,
        *const VkShaderModuleCreateInfo,
        *const c_void,
        *mut VkShaderModule,
    ) -> i32,
    destroy_shader_module: unsafe extern "C" fn(VkDevice, VkShaderModule, *const c_void),
    create_descriptor_set_layout: unsafe extern "C" fn(
        VkDevice,
        *const VkDescriptorSetLayoutCreateInfo,
        *const c_void,
        *mut VkDescriptorSetLayout,
    ) -> i32,
    destroy_descriptor_set_layout:
        unsafe extern "C" fn(VkDevice, VkDescriptorSetLayout, *const c_void),
    create_descriptor_pool: unsafe extern "C" fn(
        VkDevice,
        *const VkDescriptorPoolCreateInfo,
        *const c_void,
        *mut VkDescriptorPool,
    ) -> i32,
    destroy_descriptor_pool: unsafe extern "C" fn(VkDevice, VkDescriptorPool, *const c_void),
    allocate_descriptor_sets: unsafe extern "C" fn(
        VkDevice,
        *const VkDescriptorSetAllocateInfo,
        *mut VkDescriptorSet,
    ) -> i32,
    update_descriptor_sets:
        unsafe extern "C" fn(VkDevice, u32, *const VkWriteDescriptorSet, u32, *const c_void),
    create_pipeline_layout: unsafe extern "C" fn(
        VkDevice,
        *const VkPipelineLayoutCreateInfo,
        *const c_void,
        *mut VkPipelineLayout,
    ) -> i32,
    destroy_pipeline_layout: unsafe extern "C" fn(VkDevice, VkPipelineLayout, *const c_void),
    create_compute_pipelines: unsafe extern "C" fn(
        VkDevice,
        u64,
        u32,
        *const VkComputePipelineCreateInfo,
        *const c_void,
        *mut VkPipeline,
    ) -> i32,
    destroy_pipeline: unsafe extern "C" fn(VkDevice, VkPipeline, *const c_void),
    create_command_pool: unsafe extern "C" fn(
        VkDevice,
        *const VkCommandPoolCreateInfo,
        *const c_void,
        *mut VkCommandPool,
    ) -> i32,
    destroy_command_pool: unsafe extern "C" fn(VkDevice, VkCommandPool, *const c_void),
    allocate_command_buffers: unsafe extern "C" fn(
        VkDevice,
        *const VkCommandBufferAllocateInfo,
        *mut VkCommandBuffer,
    ) -> i32,
    reset_command_buffer: unsafe extern "C" fn(VkCommandBuffer, u32) -> i32,
    begin_command_buffer:
        unsafe extern "C" fn(VkCommandBuffer, *const VkCommandBufferBeginInfo) -> i32,
    end_command_buffer: unsafe extern "C" fn(VkCommandBuffer) -> i32,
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
    ),
    cmd_bind_pipeline: unsafe extern "C" fn(VkCommandBuffer, u32, VkPipeline),
    cmd_bind_descriptor_sets:
        unsafe extern "C" fn(VkCommandBuffer, u32, VkPipelineLayout, u32, u32, *const VkDescriptorSet, u32, *const u32),
    cmd_push_constants:
        unsafe extern "C" fn(VkCommandBuffer, VkPipelineLayout, u32, u32, u32, *const c_void),
    cmd_dispatch: unsafe extern "C" fn(VkCommandBuffer, u32, u32, u32),
    cmd_dispatch_base: unsafe extern "C" fn(VkCommandBuffer, u32, u32, u32, u32, u32, u32),
    cmd_copy_buffer_to_image: unsafe extern "C" fn(
        VkCommandBuffer,
        VkBuffer,
        VkImage,
        u32,
        u32,
        *const VkBufferImageCopy,
    ),
    create_fence: unsafe extern "C" fn(
        VkDevice,
        *const VkFenceCreateInfo,
        *const c_void,
        *mut VkFence,
    ) -> i32,
    destroy_fence: unsafe extern "C" fn(VkDevice, VkFence, *const c_void),
    reset_fences: unsafe extern "C" fn(VkDevice, u32, *const VkFence) -> i32,
    wait_for_fences: unsafe extern "C" fn(VkDevice, u32, *const VkFence, u32, u64) -> i32,
    create_semaphore: Option<
        unsafe extern "C" fn(
            VkDevice,
            *const VkSemaphoreCreateInfo,
            *const c_void,
            *mut VkSemaphore,
        ) -> i32,
    >,
    destroy_semaphore: Option<unsafe extern "C" fn(VkDevice, VkSemaphore, *const c_void)>,
    get_semaphore_fd_khr:
        Option<unsafe extern "C" fn(VkDevice, *const VkSemaphoreGetFdInfoKHR, *mut i32) -> i32>,
    import_semaphore_fd_khr:
        Option<unsafe extern "C" fn(VkDevice, *const VkImportSemaphoreFdInfoKHR) -> i32>,
    queue_submit: unsafe extern "C" fn(VkQueue, u32, *const VkSubmitInfo, VkFence) -> i32,
    device_wait_idle: unsafe extern "C" fn(VkDevice) -> i32,
}

unsafe impl Send for VkFns {}
unsafe impl Sync for VkFns {}

unsafe fn get_inst_proc(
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

unsafe fn get_dev_proc(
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

/// Shared Vulkan compute device for converting Wayland DMA-BUF/SHM frames into NV12 in VRAM.
pub struct VulkanNv12Context {
    _loader: VulkanLoader,
    fns: VkFns,
    instance: VkInstance,
    device: VkDevice,
    queues: Vec<Mutex<VkQueue>>,
    next_queue: AtomicUsize,
    queue_family: u32,
    mem_props: VkPhysicalDeviceMemoryProperties,
    pub device_uuid: [u8; 16],
    pub color_shader: bool,
    pub fp16_shader: bool,
    pub timeline_supported: bool,
    bgra_modifiers: Vec<u64>,
    rgba_modifiers: Vec<u64>,
    sampler: VkSampler,
    set_layout: VkDescriptorSetLayout,
    pipeline_layout: VkPipelineLayout,
    shader: VkShaderModule,
    pipeline: VkPipeline,
}

unsafe impl Send for VulkanNv12Context {}
unsafe impl Sync for VulkanNv12Context {}

// Hold the loader through vkDestroyInstance, including repeated GUI scans.
struct VulkanLoader(*mut c_void);
impl Drop for VulkanLoader {
    fn drop(&mut self) { unsafe { libc::dlclose(self.0); } }
}

type DeviceId = [u8; 16];
type Contexts<T> = std::collections::HashMap<Option<DeviceId>, Weak<T>>;

fn cached<T>(
    contexts: &mut Contexts<T>,
    requested: Option<DeviceId>,
    create: impl FnOnce() -> Result<T>,
) -> Result<Arc<T>> {
    contexts.retain(|_, ctx| ctx.strong_count() != 0);
    if let Some(ctx) = contexts.get(&requested).and_then(Weak::upgrade) {
        return Ok(ctx);
    }
    let ctx = Arc::new(create()?);
    contexts.insert(requested, Arc::downgrade(&ctx));
    Ok(ctx)
}

fn matches_gpu(vendor: u32, uuid: DeviceId, requested: Option<DeviceId>) -> bool {
    vendor == 0x10de && uuid != [0; 16] && requested.is_none_or(|id| id == uuid)
}

impl VulkanNv12Context {
    /// Keep automatic routing separate: a pinned stream must never redirect another display.
    pub fn shared_nvidia(device: Option<&str>) -> Result<Arc<Self>> {
        static CACHE: OnceLock<Mutex<Contexts<VulkanNv12Context>>> = OnceLock::new();
        let requested = device.map(|id| super::nvidia_budget::parse_nvml_uuid(id)
            .ok_or_else(|| anyhow::anyhow!("invalid NVIDIA device UUID"))).transpose()?;
        let mut contexts = CACHE.get_or_init(Default::default).lock().unwrap();
        cached(&mut contexts, requested, || Self::new_nvidia(requested))
    }

    // A scan must not retain a context, wait on the stream cache, or use a
    // previously cached device after a driver change.
    pub(crate) fn probe(uuid: DeviceId) -> Result<()> {
        Self::new_nvidia(Some(uuid)).map(drop)
    }

    fn new_nvidia(requested: Option<DeviceId>) -> Result<Self> {
        Self::new_nvidia_with_fp16(
            requested,
            std::env::var_os("PICO_DESKTOP_FP16_SHADER").is_none_or(|v| v != "0"),
        )
    }

    fn new_nvidia_with_fp16(requested: Option<DeviceId>, allow_fp16: bool) -> Result<Self> {
        unsafe {
            let lib = [c"libvulkan.so.1", c"libvulkan.so"]
                .into_iter()
                .find_map(|name| {
                    let h = libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
                    (!h.is_null()).then_some(h)
                })
                .ok_or_else(|| anyhow::anyhow!("{}", crate::i18n::tr("libvulkan.so.1 unavailable", "libvulkan.so.1 不可用")))?;

            let loader = VulkanLoader(lib);
            let sym = libc::dlsym(lib, c"vkGetInstanceProcAddr".as_ptr());
            if sym.is_null() {
                bail!("{}", crate::i18n::tr("missing vkGetInstanceProcAddr", "缺少 vkGetInstanceProcAddr"));
            }
            let gipa: unsafe extern "C" fn(VkInstance, *const c_char) -> *const c_void =
                std::mem::transmute(sym);

            let create_instance: unsafe extern "C" fn(
                *const VkInstanceCreateInfo,
                *const c_void,
                *mut VkInstance,
            ) -> i32 = std::mem::transmute(get_inst_proc(
                gipa,
                std::ptr::null_mut(),
                c"vkCreateInstance",
            )?);

            let app_name = c"pico-connect-linux";
            let app = VkApplicationInfo {
                s_type: VK_STRUCTURE_TYPE_APPLICATION_INFO,
                p_application_name: app_name.as_ptr(),
                api_version: VK_API_VERSION_1_2,
                ..Default::default()
            };
            let inst_exts = [
                c"VK_KHR_external_memory_capabilities".as_ptr(),
                c"VK_KHR_get_physical_device_properties2".as_ptr(),
            ];
            let ici = VkInstanceCreateInfo {
                s_type: VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
                p_application_info: &app,
                enabled_extension_count: inst_exts.len() as u32,
                pp_enabled_extension_names: inst_exts.as_ptr(),
                ..Default::default()
            };
            let mut instance: VkInstance = std::ptr::null_mut();
            let rc = create_instance(&ici, std::ptr::null(), &mut instance);
            if rc != VK_SUCCESS || instance.is_null() {
                bail!("{}", crate::tr_fmt!("vkCreateInstance failed: {rc}", "vkCreateInstance 调用失败：{rc}"));
            }

            macro_rules! iproc {
                ($name:expr) => {
                    std::mem::transmute(get_inst_proc(gipa, instance, $name)?)
                };
            }
            let destroy_instance: unsafe extern "C" fn(VkInstance, *const c_void) =
                iproc!(c"vkDestroyInstance");
            let enumerate_physical_devices: unsafe extern "C" fn(
                VkInstance,
                *mut u32,
                *mut VkPhysicalDevice,
            ) -> i32 = iproc!(c"vkEnumeratePhysicalDevices");
            let get_physical_device_properties2: unsafe extern "C" fn(
                VkPhysicalDevice,
                *mut VkPhysicalDeviceProperties2,
            ) = iproc!(c"vkGetPhysicalDeviceProperties2");
            let get_physical_device_queue_family_properties: unsafe extern "C" fn(
                VkPhysicalDevice,
                *mut u32,
                *mut VkQueueFamilyProperties,
            ) = iproc!(c"vkGetPhysicalDeviceQueueFamilyProperties");
            let get_physical_device_memory_properties: unsafe extern "C" fn(
                VkPhysicalDevice,
                *mut VkPhysicalDeviceMemoryProperties,
            ) = iproc!(c"vkGetPhysicalDeviceMemoryProperties");
            let create_device: unsafe extern "C" fn(
                VkPhysicalDevice,
                *const VkDeviceCreateInfo,
                *const c_void,
                *mut VkDevice,
            ) -> i32 = iproc!(c"vkCreateDevice");
            let get_device_proc_addr: unsafe extern "C" fn(
                VkDevice,
                *const c_char,
            ) -> *const c_void = iproc!(c"vkGetDeviceProcAddr");

            let mut dev_count = 0u32;
            if enumerate_physical_devices(instance, &mut dev_count, std::ptr::null_mut()) != VK_SUCCESS || dev_count == 0 {
                destroy_instance(instance, std::ptr::null());
                bail!("{}", crate::i18n::tr("no Vulkan physical devices found", "未找到 Vulkan 物理设备"));
            }
            let mut pds = vec![std::ptr::null_mut(); dev_count as usize];
            if enumerate_physical_devices(instance, &mut dev_count, pds.as_mut_ptr()) != VK_SUCCESS {
                destroy_instance(instance, std::ptr::null());
                bail!("Vulkan device enumeration changed");
            }
            let chosen = pds.into_iter().take(dev_count as usize).find_map(|pd| {
                let mut id = VkPhysicalDeviceIDProperties {
                    s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES,
                    ..Default::default()
                };
                let mut props = VkPhysicalDeviceProperties2 {
                    s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2,
                    p_next: (&mut id as *mut VkPhysicalDeviceIDProperties).cast(),
                    ..Default::default()
                };
                get_physical_device_properties2(pd, &mut props);
                matches_gpu(props.properties.vendor_id(), id.device_uuid, requested)
                    .then(|| (pd, props.properties.device_name(), id.device_uuid))
            });
            let Some((phys, dev_name, device_uuid)) = chosen else {
                destroy_instance(instance, std::ptr::null());
                bail!("{}", crate::i18n::tr("no matching NVIDIA Vulkan GPU found", "未找到匹配的 NVIDIA Vulkan GPU"));
            };

            let mut qf_count = 0u32;
            get_physical_device_queue_family_properties(phys, &mut qf_count, std::ptr::null_mut());
            let mut qfs = vec![VkQueueFamilyProperties::default(); qf_count as usize];
            get_physical_device_queue_family_properties(phys, &mut qf_count, qfs.as_mut_ptr());
            let queue_family = qfs
                .iter()
                .position(|q| q.queue_flags & VK_QUEUE_COMPUTE_BIT != 0)
                .map(|i| i as u32)
                .ok_or_else(|| {
                    destroy_instance(instance, std::ptr::null());
                    anyhow::anyhow!("{}", crate::tr_fmt!("no Vulkan compute queue family on {dev_name}", "{dev_name} 上没有 Vulkan 计算队列族"))
                })?;

            let mut mem_props = VkPhysicalDeviceMemoryProperties::default();
            get_physical_device_memory_properties(phys, &mut mem_props);

            // Independent displays can submit on independent queues when the
            // GPU exposes them; all use the same compute queue family.
            let queue_count = qfs[queue_family as usize].queue_count.clamp(1, 4);
            let priorities = [1.0f32; 4];
            let qci = VkDeviceQueueCreateInfo {
                s_type: VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
                queue_family_index: queue_family,
                queue_count,
                p_queue_priorities: priorities.as_ptr(),
                ..Default::default()
            };
            let enumerate_ext: unsafe extern "C" fn(VkPhysicalDevice, *const c_char,
                *mut u32, *mut VkExtensionProperties) -> i32 =
                iproc!(c"vkEnumerateDeviceExtensionProperties");
            let mut ext_count = 0;
            if enumerate_ext(phys, std::ptr::null(), &mut ext_count, std::ptr::null_mut()) != VK_SUCCESS {
                destroy_instance(instance, std::ptr::null());
                bail!("{}", crate::i18n::tr("cannot query Vulkan device extensions", "无法查询 Vulkan 设备扩展"));
            }
            let mut extensions: Vec<VkExtensionProperties> = (0..ext_count).map(|_| VkExtensionProperties {
                name: [0; 256], spec_version: 0,
            }).collect();
            if enumerate_ext(phys, std::ptr::null(), &mut ext_count, extensions.as_mut_ptr()) != VK_SUCCESS {
                destroy_instance(instance, std::ptr::null());
                bail!("{}", crate::i18n::tr("cannot enumerate Vulkan device extensions", "无法枚举 Vulkan 设备扩展"));
            }
            let dma_exts = [c"VK_EXT_external_memory_dma_buf", c"VK_EXT_image_drm_format_modifier",
                c"VK_EXT_queue_family_foreign"];
            let supports_dma = dma_exts.iter().all(|name| extensions.iter().any(|e|
                CStr::from_ptr(e.name.as_ptr()) == *name));
            let mut dev_exts = vec![c"VK_KHR_external_memory".as_ptr(), c"VK_KHR_external_memory_fd".as_ptr()];
            if supports_dma { dev_exts.extend(dma_exts.iter().map(|e| e.as_ptr())); }
            let get_format_properties: unsafe extern "C" fn(VkPhysicalDevice, u32, *mut VkFormatProperties2) =
                iproc!(c"vkGetPhysicalDeviceFormatProperties2");
            let modifiers = |format| {
                if !supports_dma { return Vec::new(); }
                let mut list = VkDrmModifierList { s_type: 1000158000, ..Default::default() };
                let mut props = VkFormatProperties2 { s_type: 1000059002,
                    p_next: (&mut list as *mut VkDrmModifierList).cast(), ..Default::default() };
                get_format_properties(phys, format, &mut props);
                if list.count == 0 || list.count > 4096 { return Vec::new(); }
                let mut items = vec![VkDrmModifierProperties::default(); list.count as usize];
                list.properties = items.as_mut_ptr();
                get_format_properties(phys, format, &mut props);
                items.truncate(list.count as usize);
                // Accept 1..=4 planes (single-plane linear/tiled and CCS/DCC multi-plane).
                // Sampling and linear-filter support are required by the compute shader.
                let mut result: Vec<u64> = items.into_iter().filter(|m|
                    (1..=4).contains(&m.plane_count) && m.features & 0x1001 == 0x1001)
                    .map(|m| m.modifier).collect();
                result.truncate(32);
                result
            };
            let bgra_modifiers = modifiers(VK_FORMAT_B8G8R8A8_UNORM);
            let rgba_modifiers = modifiers(VK_FORMAT_R8G8B8A8_UNORM);
            let sem_exts = [c"VK_KHR_external_semaphore", c"VK_KHR_external_semaphore_fd"];
            let has_sem_exts = sem_exts.iter().all(|name| extensions.iter().any(|e|
                CStr::from_ptr(e.name.as_ptr()) == *name));
            let mut fp16_features = VkPhysicalDeviceShaderFloat16Int8Features {
                s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SHADER_FLOAT16_INT8_FEATURES,
                ..Default::default()
            };
            let mut tl_features = VkPhysicalDeviceTimelineSemaphoreFeatures {
                s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_TIMELINE_SEMAPHORE_FEATURES,
                p_next: (&mut fp16_features as *mut VkPhysicalDeviceShaderFloat16Int8Features).cast(),
                ..Default::default()
            };
            let get_features2: Option<unsafe extern "C" fn(VkPhysicalDevice, *mut VkPhysicalDeviceFeatures2)> =
                get_inst_proc(gipa, instance, c"vkGetPhysicalDeviceFeatures2").ok().map(|p| std::mem::transmute(p));
            let (has_timeline_feature, has_fp16_feature) = if let Some(gf2) = get_features2 {
                let mut f2 = VkPhysicalDeviceFeatures2 {
                    p_next: (&mut tl_features as *mut VkPhysicalDeviceTimelineSemaphoreFeatures).cast(),
                    ..Default::default()
                };
                gf2(phys, &mut f2);
                (tl_features.timeline_semaphore != 0, fp16_features.shader_float16 != 0)
            } else {
                (false, false)
            };
            let optimized_shader = std::env::var_os("PICO_DESKTOP_FAST_SHADER").is_none_or(|v| v != "0");
            let enable_fp16 = allow_fp16
                && optimized_shader
                && cfg!(desktop_fp16_shader)
                && has_fp16_feature;
            let enable_timeline = has_sem_exts
                && has_timeline_feature
                && std::env::var_os("PICO_DESKTOP_NVENC_TIMELINE").is_none_or(|v| v != "0");
            if enable_timeline {
                dev_exts.extend(sem_exts.iter().map(|e| e.as_ptr()));
            }
            let mut dci_fp16 = VkPhysicalDeviceShaderFloat16Int8Features {
                s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SHADER_FLOAT16_INT8_FEATURES,
                p_next: std::ptr::null_mut(),
                shader_float16: 1,
                shader_int8: 0,
            };
            let mut dci_tl = VkPhysicalDeviceTimelineSemaphoreFeatures {
                s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_TIMELINE_SEMAPHORE_FEATURES,
                p_next: if enable_fp16 {
                    (&mut dci_fp16 as *mut VkPhysicalDeviceShaderFloat16Int8Features).cast()
                } else {
                    std::ptr::null_mut()
                },
                timeline_semaphore: 1,
            };
            let dci_pnext = if enable_timeline {
                (&mut dci_tl as *mut VkPhysicalDeviceTimelineSemaphoreFeatures).cast()
            } else if enable_fp16 {
                (&mut dci_fp16 as *mut VkPhysicalDeviceShaderFloat16Int8Features).cast()
            } else {
                std::ptr::null()
            };
            let dci = VkDeviceCreateInfo {
                s_type: VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
                p_next: dci_pnext,
                queue_create_info_count: 1,
                p_queue_create_infos: &qci,
                enabled_extension_count: dev_exts.len() as u32,
                pp_enabled_extension_names: dev_exts.as_ptr(),
                ..Default::default()
            };
            let mut device: VkDevice = std::ptr::null_mut();
            let rc = create_device(phys, &dci, std::ptr::null(), &mut device);
            if rc != VK_SUCCESS || device.is_null() {
                destroy_instance(instance, std::ptr::null());
                bail!("{}", crate::tr_fmt!("vkCreateDevice({dev_name}) failed: {rc}", "vkCreateDevice({dev_name}) 调用失败：{rc}"));
            }

            macro_rules! dproc {
                ($name:expr) => {
                    std::mem::transmute(get_dev_proc(get_device_proc_addr, device, $name)?)
                };
            }
            let fns = VkFns {
                destroy_instance,
                destroy_device: dproc!(c"vkDestroyDevice"),
                get_device_queue: dproc!(c"vkGetDeviceQueue"),
                create_image: dproc!(c"vkCreateImage"),
                destroy_image: dproc!(c"vkDestroyImage"),
                get_image_memory_requirements: dproc!(c"vkGetImageMemoryRequirements"),
                bind_image_memory: dproc!(c"vkBindImageMemory"),
                create_buffer: dproc!(c"vkCreateBuffer"),
                destroy_buffer: dproc!(c"vkDestroyBuffer"),
                get_buffer_memory_requirements: dproc!(c"vkGetBufferMemoryRequirements"),
                bind_buffer_memory: dproc!(c"vkBindBufferMemory"),
                allocate_memory: dproc!(c"vkAllocateMemory"),
                free_memory: dproc!(c"vkFreeMemory"),
                map_memory: dproc!(c"vkMapMemory"),
                unmap_memory: dproc!(c"vkUnmapMemory"),
                get_memory_fd_khr: dproc!(c"vkGetMemoryFdKHR"),
                get_memory_fd_properties_khr: dproc!(c"vkGetMemoryFdPropertiesKHR"),
                create_image_view: dproc!(c"vkCreateImageView"),
                destroy_image_view: dproc!(c"vkDestroyImageView"),
                create_sampler: dproc!(c"vkCreateSampler"),
                destroy_sampler: dproc!(c"vkDestroySampler"),
                create_shader_module: dproc!(c"vkCreateShaderModule"),
                destroy_shader_module: dproc!(c"vkDestroyShaderModule"),
                create_descriptor_set_layout: dproc!(c"vkCreateDescriptorSetLayout"),
                destroy_descriptor_set_layout: dproc!(c"vkDestroyDescriptorSetLayout"),
                create_descriptor_pool: dproc!(c"vkCreateDescriptorPool"),
                destroy_descriptor_pool: dproc!(c"vkDestroyDescriptorPool"),
                allocate_descriptor_sets: dproc!(c"vkAllocateDescriptorSets"),
                update_descriptor_sets: dproc!(c"vkUpdateDescriptorSets"),
                create_pipeline_layout: dproc!(c"vkCreatePipelineLayout"),
                destroy_pipeline_layout: dproc!(c"vkDestroyPipelineLayout"),
                create_compute_pipelines: dproc!(c"vkCreateComputePipelines"),
                destroy_pipeline: dproc!(c"vkDestroyPipeline"),
                create_command_pool: dproc!(c"vkCreateCommandPool"),
                destroy_command_pool: dproc!(c"vkDestroyCommandPool"),
                allocate_command_buffers: dproc!(c"vkAllocateCommandBuffers"),
                reset_command_buffer: dproc!(c"vkResetCommandBuffer"),
                begin_command_buffer: dproc!(c"vkBeginCommandBuffer"),
                end_command_buffer: dproc!(c"vkEndCommandBuffer"),
                cmd_pipeline_barrier: dproc!(c"vkCmdPipelineBarrier"),
                cmd_bind_pipeline: dproc!(c"vkCmdBindPipeline"),
                cmd_bind_descriptor_sets: dproc!(c"vkCmdBindDescriptorSets"),
                cmd_push_constants: dproc!(c"vkCmdPushConstants"),
                cmd_dispatch: dproc!(c"vkCmdDispatch"),
                cmd_dispatch_base: dproc!(c"vkCmdDispatchBase"),
                cmd_copy_buffer_to_image: dproc!(c"vkCmdCopyBufferToImage"),
                create_fence: dproc!(c"vkCreateFence"),
                destroy_fence: dproc!(c"vkDestroyFence"),
                reset_fences: dproc!(c"vkResetFences"),
                wait_for_fences: dproc!(c"vkWaitForFences"),
                create_semaphore: if enable_timeline {
                    get_dev_proc(get_device_proc_addr, device, c"vkCreateSemaphore").ok().map(|p| std::mem::transmute(p))
                } else { None },
                destroy_semaphore: if enable_timeline {
                    get_dev_proc(get_device_proc_addr, device, c"vkDestroySemaphore").ok().map(|p| std::mem::transmute(p))
                } else { None },
                get_semaphore_fd_khr: if enable_timeline {
                    get_dev_proc(get_device_proc_addr, device, c"vkGetSemaphoreFdKHR").ok().map(|p| std::mem::transmute(p))
                } else { None },
                import_semaphore_fd_khr: if enable_timeline {
                    get_dev_proc(get_device_proc_addr, device, c"vkImportSemaphoreFdKHR").ok().map(|p| std::mem::transmute(p))
                } else { None },
                queue_submit: dproc!(c"vkQueueSubmit"),
                device_wait_idle: dproc!(c"vkDeviceWaitIdle"),
            };

            let mut queues = Vec::with_capacity(queue_count as usize);
            for index in 0..queue_count {
                let mut queue: VkQueue = std::ptr::null_mut();
                (fns.get_device_queue)(device, queue_family, index, &mut queue);
                queues.push(Mutex::new(queue));
            }

            let sci = VkSamplerCreateInfo {
                s_type: VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO,
                mag_filter: VK_FILTER_LINEAR,
                min_filter: VK_FILTER_LINEAR,
                mipmap_mode: VK_SAMPLER_MIPMAP_MODE_NEAREST,
                address_mode_u: VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
                address_mode_v: VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
                address_mode_w: VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
                max_lod: 1.0,
                ..Default::default()
            };
            let mut sampler: VkSampler = 0;
            let rc = (fns.create_sampler)(device, &sci, std::ptr::null(), &mut sampler);
            if rc != VK_SUCCESS {
                (fns.destroy_device)(device, std::ptr::null());
                destroy_instance(instance, std::ptr::null());
                bail!("{}", crate::tr_fmt!("vkCreateSampler failed: {rc}", "vkCreateSampler 调用失败：{rc}"));
            }

            let bindings = [
                VkDescriptorSetLayoutBinding {
                    binding: 0,
                    descriptor_type: VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
                    descriptor_count: 1,
                    stage_flags: VK_SHADER_STAGE_COMPUTE_BIT,
                    p_immutable_samplers: std::ptr::null(),
                },
                VkDescriptorSetLayoutBinding {
                    binding: 1,
                    descriptor_type: VK_DESCRIPTOR_TYPE_STORAGE_BUFFER,
                    descriptor_count: 1,
                    stage_flags: VK_SHADER_STAGE_COMPUTE_BIT,
                    p_immutable_samplers: std::ptr::null(),
                },
            ];
            let dsl_ci = VkDescriptorSetLayoutCreateInfo {
                s_type: VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO,
                binding_count: bindings.len() as u32,
                p_bindings: bindings.as_ptr(),
                ..Default::default()
            };
            let mut set_layout: VkDescriptorSetLayout = 0;
            let rc =
                (fns.create_descriptor_set_layout)(device, &dsl_ci, std::ptr::null(), &mut set_layout);
            if rc != VK_SUCCESS {
                (fns.destroy_sampler)(device, sampler, std::ptr::null());
                (fns.destroy_device)(device, std::ptr::null());
                destroy_instance(instance, std::ptr::null());
                bail!("{}", crate::tr_fmt!("vkCreateDescriptorSetLayout failed: {rc}", "vkCreateDescriptorSetLayout 调用失败：{rc}"));
            }

            let pc_range = VkPushConstantRange {
                stage_flags: VK_SHADER_STAGE_COMPUTE_BIT,
                offset: 0,
                size: std::mem::size_of::<PushParams>() as u32,
            };
            let pl_ci = VkPipelineLayoutCreateInfo {
                s_type: VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO,
                set_layout_count: 1,
                p_set_layouts: &set_layout,
                push_constant_range_count: 1,
                p_push_constant_ranges: &pc_range,
                ..Default::default()
            };
            let mut pipeline_layout: VkPipelineLayout = 0;
            let rc = (fns.create_pipeline_layout)(
                device,
                &pl_ci,
                std::ptr::null(),
                &mut pipeline_layout,
            );
            if rc != VK_SUCCESS {
                (fns.destroy_descriptor_set_layout)(device, set_layout, std::ptr::null());
                (fns.destroy_sampler)(device, sampler, std::ptr::null());
                (fns.destroy_device)(device, std::ptr::null());
                destroy_instance(instance, std::ptr::null());
                bail!("{}", crate::tr_fmt!("vkCreatePipelineLayout failed: {rc}", "vkCreatePipelineLayout 调用失败：{rc}"));
            }

            let shader_bytes = if !optimized_shader {
                BGRA_TO_NV12_SPV
            } else if enable_fp16 {
                BGRA_TO_NV12_FP16_SPV
            } else {
                BGRA_TO_NV12_OPT_SPV
            };
            let spv_words: Vec<u32> = shader_bytes
                .chunks_exact(4)
                .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect();
            let sm_ci = VkShaderModuleCreateInfo {
                s_type: VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO,
                code_size: spv_words.len() * 4,
                p_code: spv_words.as_ptr(),
                ..Default::default()
            };
            let mut shader: VkShaderModule = 0;
            let rc = (fns.create_shader_module)(device, &sm_ci, std::ptr::null(), &mut shader);
            if rc != VK_SUCCESS {
                (fns.destroy_pipeline_layout)(device, pipeline_layout, std::ptr::null());
                (fns.destroy_descriptor_set_layout)(device, set_layout, std::ptr::null());
                (fns.destroy_sampler)(device, sampler, std::ptr::null());
                (fns.destroy_device)(device, std::ptr::null());
                destroy_instance(instance, std::ptr::null());
                bail!("{}", crate::tr_fmt!("vkCreateShaderModule failed: {rc}", "vkCreateShaderModule 调用失败：{rc}"));
            }

            let cp_ci = VkComputePipelineCreateInfo {
                s_type: VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO,
                flags: 0x10, // VK_PIPELINE_CREATE_DISPATCH_BASE_BIT
                stage: VkPipelineShaderStageCreateInfo {
                    s_type: VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
                    stage: VK_SHADER_STAGE_COMPUTE_BIT,
                    module: shader,
                    p_name: c"main".as_ptr(),
                    ..Default::default()
                },
                layout: pipeline_layout,
                ..Default::default()
            };
            let mut pipeline: VkPipeline = 0;
            let rc =
                (fns.create_compute_pipelines)(device, 0, 1, &cp_ci, std::ptr::null(), &mut pipeline);
            if rc != VK_SUCCESS {
                (fns.destroy_shader_module)(device, shader, std::ptr::null());
                (fns.destroy_pipeline_layout)(device, pipeline_layout, std::ptr::null());
                (fns.destroy_descriptor_set_layout)(device, set_layout, std::ptr::null());
                (fns.destroy_sampler)(device, sampler, std::ptr::null());
                (fns.destroy_device)(device, std::ptr::null());
                destroy_instance(instance, std::ptr::null());
                bail!("{}", crate::tr_fmt!("vkCreateComputePipelines failed: {rc}", "vkCreateComputePipelines 调用失败：{rc}"));
            }

            tracing::debug!(gpu = %dev_name, queue_count, fp16_shader = enable_fp16, "{}", crate::i18n::tr("initialized headless Vulkan NV12 compute context", "已初始化无窗口 Vulkan NV12 计算上下文"));
            let timeline_supported = enable_timeline
                && fns.create_semaphore.is_some()
                && fns.destroy_semaphore.is_some()
                && fns.get_semaphore_fd_khr.is_some();
            Ok(Self {
                _loader: loader,
                fns,
                instance,
                device,
                queues,
                next_queue: AtomicUsize::new(0),
                queue_family,
                mem_props,
                device_uuid,
                color_shader: optimized_shader && cfg!(desktop_color_shader),
                fp16_shader: enable_fp16,
                timeline_supported,
                bgra_modifiers,
                rgba_modifiers,
                sampler,
                set_layout,
                pipeline_layout,
                shader,
                pipeline,
            })
        }
    }

    pub fn dma_modifiers(&self) -> (&[u64], &[u64]) {
        (&self.bgra_modifiers, &self.rgba_modifiers)
    }

    fn find_memory_type(&self, type_bits: u32, required: u32) -> Option<u32> {
        for i in 0..self.mem_props.memory_type_count.min(32) {
            if (type_bits & (1 << i)) != 0
                && (self.mem_props.memory_types[i as usize].property_flags & required) == required
            {
                return Some(i);
            }
        }
        None
    }
}

impl Drop for VulkanNv12Context {
    fn drop(&mut self) {
        unsafe {
            (self.fns.device_wait_idle)(self.device);
            (self.fns.destroy_pipeline)(self.device, self.pipeline, std::ptr::null());
            (self.fns.destroy_shader_module)(self.device, self.shader, std::ptr::null());
            (self.fns.destroy_pipeline_layout)(self.device, self.pipeline_layout, std::ptr::null());
            (self.fns.destroy_descriptor_set_layout)(self.device, self.set_layout, std::ptr::null());
            (self.fns.destroy_sampler)(self.device, self.sampler, std::ptr::null());
            (self.fns.destroy_device)(self.device, std::ptr::null());
            (self.fns.destroy_instance)(self.instance, std::ptr::null());
        }
    }
}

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
fn yuv420_geometry(width: u32, height: u32, pad: u32, bit_depth_10: bool) -> Result<(u32, u32, u64)> {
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
fn nv12_geometry(width: u32, height: u32, pad: u32) -> Result<(u32, u32, u64)> {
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
        super::gbm::DRM_FORMAT_XRGB8888 | super::gbm::DRM_FORMAT_ARGB8888 => {
            Some((VK_FORMAT_B8G8R8A8_UNORM, false))
        }
        super::gbm::DRM_FORMAT_XBGR8888 | super::gbm::DRM_FORMAT_ABGR8888 => {
            Some((VK_FORMAT_R8G8B8A8_UNORM, false))
        }
        _ => None,
    }
}

#[cfg(test)]
mod abi_tests {
    use super::*;
    unsafe extern "C" {
        fn pico_vk_abi_size(id: u32) -> usize;
        fn pico_dmabuf_sync_file_ioctls(export_req: *mut libc::c_ulong, import_req: *mut libc::c_ulong);
    }
    #[test]
    fn vulkan_uuid_selection_is_independent_of_enumeration_order() {
        let a = [1; 16];
        let b = [2; 16];
        for ids in [[a, b], [b, a]] {
            assert_eq!(ids.into_iter().find(|id| matches_gpu(0x10de, *id, Some(b))), Some(b));
            assert!(!ids.into_iter().any(|id| matches_gpu(0x10de, id, Some([3; 16]))));
        }
        assert!(!matches_gpu(0x8086, b, Some(b)));
        assert!(!matches_gpu(0x10de, [0; 16], None));
        assert!(VulkanNv12Context::shared_nvidia(Some("invalid")).is_err());
    }

    #[test]
    fn vulkan_cache_separates_automatic_and_pinned_streams() {
        let mut cache = Contexts::new();
        let a = cached(&mut cache, Some([1; 16]), || Ok(1)).unwrap();
        let b = cached(&mut cache, Some([2; 16]), || Ok(2)).unwrap();
        let auto = cached(&mut cache, None, || Ok(3)).unwrap();
        assert_eq!((*a, *b, *auto), (1, 2, 3));
        let again = cached(&mut cache, Some([1; 16]), || panic!()).unwrap();
        assert!(Arc::ptr_eq(&a, &again));
        drop((a, again));
        assert!(cached(&mut cache, Some([1; 16]), || anyhow::bail!("offline")).is_err());
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn portrait_nv12_pitch_is_independent_of_coded_width() {
        assert_eq!(nv12_geometry(1200, 1920, 16).unwrap(), (1216, 1280, 3_686_400));
        assert_eq!(nv12_geometry(2560, 1600, 0).unwrap(), (2560, 2560, 6_144_000));
        assert_eq!(nv12_geometry(1200, 1920, 0).unwrap().1, 1280);
        assert!(nv12_geometry(1200, 1919, 16).is_err());
    }

    #[test]
    fn p010_geometry_doubles_row_bytes_and_aligns_pitch_to_256() {
        assert_eq!(yuv420_geometry(1920, 1080, 0, false).unwrap(), (1920, 2048, 3_317_760));
        assert_eq!(yuv420_geometry(1920, 1080, 0, true).unwrap(), (1920, 3840, 6_220_800));
        assert_eq!(yuv420_geometry(1200, 1920, 16, true).unwrap(), (1216, 2560, 7_372_800));
        assert_eq!(yuv420_geometry(2560, 1600, 0, true).unwrap(), (2560, 5120, 12_288_000));
        assert_eq!(yuv420_geometry(3840, 2160, 0, true).unwrap(), (3840, 7680, 24_883_200));
        assert!(yuv420_geometry(1200, 1919, 16, true).is_err());
    }
    #[test]
    fn native_vulkan_ffi_layout_matches_installed_headers() {
        let sizes = [
            std::mem::size_of::<VkPhysicalDeviceProperties>(),
            std::mem::size_of::<VkPhysicalDeviceProperties2>(),
            std::mem::size_of::<VkPhysicalDeviceMemoryProperties>(),
            std::mem::size_of::<VkPhysicalDeviceIDProperties>(),
            std::mem::size_of::<VkFormatProperties2>(),
            std::mem::size_of::<VkDrmModifierProperties>(),
            std::mem::size_of::<VkDrmModifierList>(),
            std::mem::size_of::<VkBufferMemoryBarrier>(),
            std::mem::size_of::<VkImageMemoryBarrier>(),
            std::mem::size_of::<VkImageCreateInfo>(),
            std::mem::size_of::<VkMemoryAllocateInfo>(),
            std::mem::size_of::<VkPhysicalDeviceTimelineSemaphoreFeatures>(),
            std::mem::size_of::<VkSemaphoreCreateInfo>(),
            std::mem::size_of::<VkSemaphoreTypeCreateInfo>(),
            std::mem::size_of::<VkExportSemaphoreCreateInfo>(),
            std::mem::size_of::<VkSemaphoreGetFdInfoKHR>(),
            std::mem::size_of::<VkTimelineSemaphoreSubmitInfo>(),
            std::mem::size_of::<VkPhysicalDeviceFeatures2>(),
            std::mem::size_of::<VkImportSemaphoreFdInfoKHR>(),
        ];
        for (i, size) in sizes.into_iter().enumerate() {
            let native = unsafe { pico_vk_abi_size(i as u32) };
            if native != 0 { assert_eq!(size, native, "Vulkan ABI struct {i}"); }
        }
        let (mut export_req, mut import_req) = (0, 0);
        unsafe { pico_dmabuf_sync_file_ioctls(&mut export_req, &mut import_req) };
        if export_req != 0 {
            assert_eq!(DMA_BUF_IOCTL_EXPORT_SYNC_FILE, export_req);
        }
    }

    #[test]
    #[ignore = "requires NVIDIA GPU with Vulkan shaderFloat16"]
    fn live_fp16_desktop_shader_matches_fp32() -> Result<()> {
        let ctx_f32 = Arc::new(VulkanNv12Context::new_nvidia_with_fp16(None, false)?);
        let ctx_f16 = Arc::new(VulkanNv12Context::new_nvidia_with_fp16(None, true)?);
        assert!(ctx_f16.fp16_shader, "expected shaderFloat16 active on RTX 4070m");
        let (w, h) = (128u32, 64u32);
        let stride = w * 4;
        let mut pixels = vec![0u8; (stride * h) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                pixels[i] = ((x * 2) & 0xff) as u8;
                pixels[i + 1] = ((y * 4) & 0xff) as u8;
                pixels[i + 2] = (((x + y) * 3) & 0xff) as u8;
                pixels[i + 3] = 255;
            }
        }
        for p010 in [false, true] {
            let (mut s32, _fd32) = VulkanNv12Stream::new_with_format(Arc::clone(&ctx_f32), w, h, 0, p010)?;
            let (mut s16, _fd16) = VulkanNv12Stream::new_with_format(Arc::clone(&ctx_f16), w, h, 0, p010)?;
            let t0 = std::time::Instant::now();
            for _ in 0..20 {
                s32.convert_shm(&pixels, w, h, stride, VK_FORMAT_B8G8R8A8_UNORM, 0, false, true)?;
            }
            let d32 = t0.elapsed();
            let t1 = std::time::Instant::now();
            for _ in 0..20 {
                s16.convert_shm(&pixels, w, h, stride, VK_FORMAT_B8G8R8A8_UNORM, 0, false, true)?;
            }
            let d16 = t1.elapsed();
            eprintln!("desktop shader p010={p010}: fp32={d32:?} fp16={d16:?}");
        }
        Ok(())
    }
}
