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

type VkInstance = *mut c_void;
type VkPhysicalDevice = *mut c_void;
type VkDevice = *mut c_void;
type VkQueue = *mut c_void;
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

#[cfg(feature = "vulkan-video")]
unsafe extern "C" {
    fn pico_vk_video_device(phys: VkPhysicalDevice, create: *const VkDeviceCreateInfo,
        device: *mut VkDevice, family: *mut u32) -> i32;
}

/// Vulkan compute device for converting Wayland DMA-BUF/SHM frames into NV12 in VRAM.
pub struct VulkanNv12Context {
    #[cfg(feature = "vulkan-video")]
    video: Option<(VkPhysicalDevice, u32)>,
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

// Keep teardown in reverse acquisition order even if a symbol lookup
// short-circuits. Guards are disarmed only when the context takes ownership.
struct OnInitFailure<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> OnInitFailure<F> {
    fn new(cleanup: F) -> Self { Self(Some(cleanup)) }
    fn disarm(mut self) { self.0 = None; }
}

impl<F: FnOnce()> Drop for OnInitFailure<F> {
    fn drop(&mut self) {
        if let Some(cleanup) = self.0.take() {
            cleanup();
        }
    }
}

fn reset_for_recording(
    submitted: bool,
    reset_fence: impl FnOnce() -> i32,
    reset_command: impl FnOnce() -> i32,
) -> Result<()> {
    anyhow::ensure!(!submitted, "previous Vulkan compute submission still in flight");
    let rc = reset_fence();
    anyhow::ensure!(rc == VK_SUCCESS, "vkResetFences failed: {rc}");
    let rc = reset_command();
    anyhow::ensure!(rc == VK_SUCCESS, "vkResetCommandBuffer failed: {rc}");
    Ok(())
}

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
        Self::create_nvidia(requested,false)
    }

    #[cfg(feature = "vulkan-video")]
    pub(super) fn exclusive_video(uuid: DeviceId) -> Result<Arc<Self>> {
        Ok(Arc::new(Self::create_nvidia(Some(uuid), true)?))
    }

    fn create_nvidia(requested: Option<DeviceId>, video: bool) -> Result<Self> {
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
            // Resolve the Vulkan loader's core destruction trampolines before
            // creating anything: a missing entry point cannot strand a handle.
            let di = libc::dlsym(lib, c"vkDestroyInstance".as_ptr());
            let dd = libc::dlsym(lib, c"vkDestroyDevice".as_ptr());
            anyhow::ensure!(!di.is_null() && !dd.is_null(), "missing Vulkan core destructors");
            let destroy_instance: unsafe extern "C" fn(VkInstance, *const c_void) =
                std::mem::transmute(di);
            let destroy_device: unsafe extern "C" fn(VkDevice, *const c_void) =
                std::mem::transmute(dd);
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
            let instance_guard = OnInitFailure::new(|| destroy_instance(instance, std::ptr::null()));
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
                bail!("{}", crate::i18n::tr("no Vulkan physical devices found", "未找到 Vulkan 物理设备"));
            }
            let mut pds = vec![std::ptr::null_mut(); dev_count as usize];
            if enumerate_physical_devices(instance, &mut dev_count, pds.as_mut_ptr()) != VK_SUCCESS {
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
                bail!("{}", crate::i18n::tr("cannot query Vulkan device extensions", "无法查询 Vulkan 设备扩展"));
            }
            let mut extensions: Vec<VkExtensionProperties> = (0..ext_count).map(|_| VkExtensionProperties {
                name: [0; 256], spec_version: 0,
            }).collect();
            if enumerate_ext(phys, std::ptr::null(), &mut ext_count, extensions.as_mut_ptr()) != VK_SUCCESS {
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
                // The importer handles packed single-plane RGB only. Sampling and
                // linear-filter support are required by the compute shader.
                let mut result: Vec<u64> = items.into_iter().filter(|m|
                    m.plane_count == 1 && m.features & 0x1001 == 0x1001)
                    .map(|m| m.modifier).collect();
                result.truncate(32);
                result
            };
            let bgra_modifiers = modifiers(VK_FORMAT_B8G8R8A8_UNORM);
            let rgba_modifiers = modifiers(VK_FORMAT_R8G8B8A8_UNORM);
            let dci = VkDeviceCreateInfo {
                s_type: VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
                queue_create_info_count: 1,
                p_queue_create_infos: &qci,
                enabled_extension_count: dev_exts.len() as u32,
                pp_enabled_extension_names: dev_exts.as_ptr(),
                ..Default::default()
            };
            let mut device: VkDevice = std::ptr::null_mut();
            #[cfg(feature = "vulkan-video")]
            let mut family = 0;
            let rc = if video {
                #[cfg(feature = "vulkan-video")]
                { pico_vk_video_device(phys, &dci, &mut device, &mut family) }
                #[cfg(not(feature = "vulkan-video"))]
                { unreachable!() }
            } else {
                create_device(phys, &dci, std::ptr::null(), &mut device)
            };
            if rc != VK_SUCCESS || device.is_null() {
                bail!("{}", crate::tr_fmt!("vkCreateDevice({dev_name}) failed: {rc}", "vkCreateDevice({dev_name}) 调用失败：{rc}"));
            }

            let device_guard = OnInitFailure::new(|| destroy_device(device, std::ptr::null()));
            macro_rules! dproc {
                ($name:expr) => {
                    std::mem::transmute(get_dev_proc(get_device_proc_addr, device, $name)?)
                };
            }
            let fns = VkFns {
                destroy_instance,
                destroy_device,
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
                bail!("{}", crate::tr_fmt!("vkCreateSampler failed: {rc}", "vkCreateSampler 调用失败：{rc}"));
            }
            let sampler_guard = OnInitFailure::new(|| {
                (fns.destroy_sampler)(device, sampler, std::ptr::null());
            });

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
                bail!("{}", crate::tr_fmt!("vkCreateDescriptorSetLayout failed: {rc}", "vkCreateDescriptorSetLayout 调用失败：{rc}"));
            }
            let set_layout_guard = OnInitFailure::new(|| {
                (fns.destroy_descriptor_set_layout)(device, set_layout, std::ptr::null());
            });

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
                bail!("{}", crate::tr_fmt!("vkCreatePipelineLayout failed: {rc}", "vkCreatePipelineLayout 调用失败：{rc}"));
            }
            let pipeline_layout_guard = OnInitFailure::new(|| {
                (fns.destroy_pipeline_layout)(device, pipeline_layout, std::ptr::null());
            });

            let optimized_shader = std::env::var_os("PICO_DESKTOP_FAST_SHADER").is_none_or(|v| v != "0");
            let shader_bytes = if optimized_shader { BGRA_TO_NV12_OPT_SPV } else { BGRA_TO_NV12_SPV };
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
                bail!("{}", crate::tr_fmt!("vkCreateShaderModule failed: {rc}", "vkCreateShaderModule 调用失败：{rc}"));
            }
            let shader_guard = OnInitFailure::new(|| {
                (fns.destroy_shader_module)(device, shader, std::ptr::null());
            });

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
            // A batch can return valid pipeline handles even on partial failure.
            let pipeline_guard = OnInitFailure::new(|| {
                if pipeline != 0 {
                    (fns.destroy_pipeline)(device, pipeline, std::ptr::null());
                }
            });
            if rc != VK_SUCCESS {
                bail!("{}", crate::tr_fmt!("vkCreateComputePipelines failed: {rc}", "vkCreateComputePipelines 调用失败：{rc}"));
            }

            tracing::debug!(gpu = %dev_name, queue_count, "{}", crate::i18n::tr("initialized headless Vulkan NV12 compute context", "已初始化无窗口 Vulkan NV12 计算上下文"));
            pipeline_guard.disarm();
            shader_guard.disarm();
            pipeline_layout_guard.disarm();
            set_layout_guard.disarm();
            sampler_guard.disarm();
            device_guard.disarm();
            instance_guard.disarm();
            Ok(Self {
                _loader: loader,
                fns,
                instance,
                device,
                queues,
                next_queue: AtomicUsize::new(0),
                queue_family,
                mem_props,
                #[cfg(feature = "vulkan-video")]
                video: video.then_some((phys, family)),
                device_uuid,
                color_shader: optimized_shader && cfg!(desktop_color_shader),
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

    fn local_video(&self) -> bool {
        #[cfg(feature = "vulkan-video")]
        { self.video.is_some() }
        #[cfg(not(feature = "vulkan-video"))]
        { false }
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
            // Private video queues are drained by their individual fence owners.
            if !self.local_video() { (self.fns.device_wait_idle)(self.device); }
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
    dst_buffer: VkBuffer,
    dst_memory: VkDeviceMemory,
    desc_pool: VkDescriptorPool,
    cmd_pool: VkCommandPool,
    cmd_buf: VkCommandBuffer,
    fence: VkFence,
    submitted: std::cell::Cell<bool>,
    output_external: std::cell::Cell<bool>,
    slots: Vec<ImportedImage>,
    shm_staging: Option<(VkBuffer, VkDeviceMemory, *mut u8, u64, u32, u32, u32)>,
}

unsafe impl Send for VulkanNv12Stream {}

// The coded width is a protocol property, while the device pitch is an
// internal byte stride. Align the latter independently for GPU memory access.
fn nv12_geometry(width: u32, height: u32, pad: u32) -> Result<(u32, u32, u64)> {
    let coded = width.checked_add(pad).unwrap_or(0);
    if width == 0 || height == 0 || coded == 0 || coded > 8192 || height > 8192
        || !coded.is_multiple_of(2) || !height.is_multiple_of(2) {
        bail!("{}", crate::i18n::tr("invalid NV12 dimensions", "NV12 尺寸无效"));
    }
    let pitch = coded.next_multiple_of(256);
    Ok((coded, pitch, u64::from(pitch) * u64::from(height) * 3 / 2))
}

impl VulkanNv12Stream {
    /// Allocate an `OPAQUE_FD` NV12 output buffer in GPU VRAM and return `(stream, opaque_fd)`.
    pub fn new(
        ctx: Arc<VulkanNv12Context>,
        dst_w: u32,
        dst_h: u32,
        pad_right: u32,
    ) -> Result<(Self, OwnedFd)> {
        let (padded_w, y_stride, buf_size) = nv12_geometry(dst_w, dst_h, pad_right)?;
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
                usage: VK_BUFFER_USAGE_STORAGE_BUFFER_BIT |
                    if ctx.local_video() { VK_BUFFER_USAGE_TRANSFER_SRC_BIT } else { 0 },
                sharing_mode: VK_SHARING_MODE_EXCLUSIVE,
                ..Default::default()
            };
            let mut dst_buffer: VkBuffer = 0;
            let rc = (ctx.fns.create_buffer)(ctx.device, &buf_ci, std::ptr::null(), &mut dst_buffer);
            if rc != VK_SUCCESS {
                bail!("{}", crate::tr_fmt!("vkCreateBuffer(NV12) failed: {rc}", "vkCreateBuffer(NV12) 调用失败：{rc}"));
            }
            let buffer_guard = OnInitFailure::new(|| {
                (ctx.fns.destroy_buffer)(ctx.device, dst_buffer, std::ptr::null());
            });

            let mut req = VkMemoryRequirements::default();
            (ctx.fns.get_buffer_memory_requirements)(ctx.device, dst_buffer, &mut req);
            let Some(mt) = ctx.find_memory_type(req.memory_type_bits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT) else {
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
                bail!("{}", crate::tr_fmt!("vkAllocateMemory(NV12) failed: {rc}", "vkAllocateMemory(NV12) 调用失败：{rc}"));
            }
            let memory_guard = OnInitFailure::new(|| {
                (ctx.fns.free_memory)(ctx.device, dst_memory, std::ptr::null());
            });
            let bound_buffer = buffer_guard; // Destroy the resource before freeing its memory.
            let rc = (ctx.fns.bind_buffer_memory)(ctx.device, dst_buffer, dst_memory, 0);
            if rc != VK_SUCCESS {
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
                bail!("{}", crate::tr_fmt!("vkCreateDescriptorPool failed: {rc}", "vkCreateDescriptorPool 调用失败：{rc}"));
            }
            let descriptor_guard = OnInitFailure::new(|| {
                (ctx.fns.destroy_descriptor_pool)(ctx.device, desc_pool, std::ptr::null());
            });

            let cp_ci = VkCommandPoolCreateInfo {
                s_type: VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
                flags: VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT,
                queue_family_index: ctx.queue_family,
                ..Default::default()
            };
            let mut cmd_pool: VkCommandPool = 0;
            let rc = (ctx.fns.create_command_pool)(ctx.device, &cp_ci, std::ptr::null(), &mut cmd_pool);
            if rc != VK_SUCCESS {
                bail!("{}", crate::tr_fmt!("vkCreateCommandPool failed: {rc}", "vkCreateCommandPool 调用失败：{rc}"));
            }
            let pool_guard = OnInitFailure::new(|| {
                (ctx.fns.destroy_command_pool)(ctx.device, cmd_pool, std::ptr::null());
            });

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
                bail!("{}", crate::tr_fmt!("vkAllocateCommandBuffers failed: {rc}", "vkAllocateCommandBuffers 调用失败：{rc}"));
            }

            let f_ci = VkFenceCreateInfo {
                s_type: VK_STRUCTURE_TYPE_FENCE_CREATE_INFO,
                ..Default::default()
            };
            let mut fence: VkFence = 0;
            let rc = (ctx.fns.create_fence)(ctx.device, &f_ci, std::ptr::null(), &mut fence);
            if rc != VK_SUCCESS {
                bail!("{}", crate::tr_fmt!("vkCreateFence failed: {rc}", "vkCreateFence 调用失败：{rc}"));
            }

            pool_guard.disarm();
            descriptor_guard.disarm();
            memory_guard.disarm();
            bound_buffer.disarm();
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
                    submitted: std::cell::Cell::new(false),
                    output_external: std::cell::Cell::new(false),
                    color_flags: 0,
                    slots: Vec::new(),
                    shm_staging: None,
                },
                opaque_fd,
            ))
        }
    }

    #[cfg(feature = "vulkan-video")]
    pub(super) fn video_handles(&self) -> super::vulkan_video::Handles {
        let (phys, encode_family) = self.ctx.video.expect("private video context");
        super::vulkan_video::Handles {
            instance: self.ctx.instance, phys, device: self.ctx.device,
            compute_family: self.ctx.queue_family, encode_family,
            buffer: self.dst_buffer, pitch: self.y_stride,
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
        unsafe {
            let dup_fd = libc::fcntl(dmabuf_fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0);
            if dup_fd < 0 {
                bail!("{}", crate::i18n::tr("fcntl(F_DUPFD_CLOEXEC) on dmabuf failed", "DMA-BUF 的 fcntl(F_DUPFD_CLOEXEC) 调用失败"));
            }
            let fd_guard = OnInitFailure::new(|| {
                libc::close(dup_fd);
            });
            let layout = VkSubresourceLayout {
                offset: u64::from(offset),
                size: 0,
                row_pitch: u64::from(stride),
                array_pitch: 0,
                depth_pitch: 0,
            };
            let mod_ci = VkImageDrmFormatModifierExplicitCreateInfoEXT {
                s_type: VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_EXPLICIT_CREATE_INFO_EXT,
                drm_format_modifier: modifier,
                drm_format_modifier_plane_count: 1,
                p_plane_layouts: &layout,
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
                bail!("{}", crate::tr_fmt!("vkCreateImage(DMABUF) failed: {rc}", "vkCreateImage(DMABUF) 调用失败：{rc}"));
            }
            let image_guard = OnInitFailure::new(|| {
                (self.ctx.fns.destroy_image)(self.ctx.device, image, std::ptr::null());
            });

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
                bail!("{}", crate::tr_fmt!("vkGetMemoryFdPropertiesKHR(DMABUF) failed: {rc}", "vkGetMemoryFdPropertiesKHR(DMABUF) 调用失败：{rc}"));
            }
            let comb = req.memory_type_bits & fd_props.memory_type_bits;
            if comb == 0 {
                bail!("{}", crate::i18n::tr("no compatible memory type for imported DMA-BUF", "导入的 DMA-BUF 没有兼容的内存类型"));
            }
            let mt = comb.trailing_zeros();
            // Linux DMA-BUFs expose allocation size through SEEK_END.
            let allocation = libc::lseek(dup_fd, 0, libc::SEEK_END);
            if allocation < 0 || (allocation as u64) < req.size {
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
                bail!("{}", crate::tr_fmt!("vkAllocateMemory(DMABUF import) failed: {rc}", "vkAllocateMemory(DMABUF import) 调用失败：{rc}"));
            }
            fd_guard.disarm(); // Vulkan took ownership of the imported fd.
            let memory_guard = OnInitFailure::new(|| {
                (self.ctx.fns.free_memory)(self.ctx.device, memory, std::ptr::null());
            });
            let bound_image = image_guard; // Destroy the resource before freeing its memory.
            let rc = (self.ctx.fns.bind_image_memory)(self.ctx.device, image, memory, 0);
            if rc != VK_SUCCESS {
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
                bail!("{}", crate::tr_fmt!("vkCreateImageView failed: {rc}", "vkCreateImageView 调用失败：{rc}"));
            }
            let view_guard = OnInitFailure::new(|| {
                (self.ctx.fns.destroy_image_view)(self.ctx.device, view, std::ptr::null());
            });

            let desc_set = self.alloc_and_bind_desc(view)?;
            self.slots.push(ImportedImage {
                image,
                memory,
                view,
                desc_set,
                layout: VK_IMAGE_LAYOUT_GENERAL,
            });
            view_guard.disarm();
            memory_guard.disarm();
            bound_image.disarm();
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
            let buffer_guard = OnInitFailure::new(|| {
                (self.ctx.fns.destroy_buffer)(self.ctx.device, buf, std::ptr::null());
            });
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
                bail!("{}", crate::tr_fmt!("vkAllocateMemory(SHM staging) failed: {rc}", "vkAllocateMemory(SHM staging) 调用失败：{rc}"));
            }
            let memory_guard = OnInitFailure::new(|| {
                (self.ctx.fns.free_memory)(self.ctx.device, mem, std::ptr::null());
            });
            let bound_buffer = buffer_guard; // Destroy the resource before freeing its memory.
            let rc = (self.ctx.fns.bind_buffer_memory)(self.ctx.device, buf, mem, 0);
            if rc != VK_SUCCESS {
                bail!("{}", crate::tr_fmt!("vkBindBufferMemory(SHM staging) failed: {rc}", "vkBindBufferMemory(SHM staging) 调用失败：{rc}"));
            }
            let mut ptr: *mut c_void = std::ptr::null_mut();
            let rc = (self.ctx.fns.map_memory)(self.ctx.device, mem, 0, staging_bytes, 0, &mut ptr);
            if rc != VK_SUCCESS || ptr.is_null() {
                bail!("{}", crate::tr_fmt!("vkMapMemory(SHM staging) failed: {rc}", "vkMapMemory(SHM staging) 调用失败：{rc}"));
            }
            let map_guard = OnInitFailure::new(|| {
                (self.ctx.fns.unmap_memory)(self.ctx.device, mem);
            });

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
                bail!("{}", crate::tr_fmt!("vkCreateImage(SHM tex) failed: {rc}", "vkCreateImage(SHM tex) 调用失败：{rc}"));
            }
            let image_guard = OnInitFailure::new(|| {
                (self.ctx.fns.destroy_image)(self.ctx.device, image, std::ptr::null());
            });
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
                bail!("{}", crate::tr_fmt!("vkAllocateMemory(SHM tex) failed: {rc}", "vkAllocateMemory(SHM tex) 调用失败：{rc}"));
            }
            let texture_guard = OnInitFailure::new(|| {
                (self.ctx.fns.free_memory)(self.ctx.device, imem, std::ptr::null());
            });
            let bound_image = image_guard; // Destroy the resource before freeing its memory.
            let rc = (self.ctx.fns.bind_image_memory)(self.ctx.device, image, imem, 0);
            if rc != VK_SUCCESS {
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
                bail!("{}", crate::tr_fmt!("vkCreateImageView(SHM tex) failed: {rc}", "vkCreateImageView(SHM tex) 调用失败：{rc}"));
            }
            let view_guard = OnInitFailure::new(|| {
                (self.ctx.fns.destroy_image_view)(self.ctx.device, view, std::ptr::null());
            });
            let desc_set = self.alloc_and_bind_desc(view)?;
            self.slots.push(ImportedImage {
                image,
                memory: imem,
                view,
                desc_set,
                layout: VK_IMAGE_LAYOUT_UNDEFINED,
            });
            self.shm_staging = Some((buf, mem, ptr.cast::<u8>(), staging_bytes, src_w, src_h, vk_format));
            view_guard.disarm();
            texture_guard.disarm();
            bound_image.disarm();
            map_guard.disarm();
            memory_guard.disarm();
            bound_buffer.disarm();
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

    /// Convert an imported DMA-BUF slot into the NV12 VRAM buffer.
    pub fn convert_dmabuf(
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

        self.dispatch_convert(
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

    /// Upload an SHM pixel buffer and convert it into the NV12 VRAM buffer.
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

        self.dispatch_convert(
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

    #[allow(clippy::too_many_arguments)]
    fn dispatch_convert(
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
        let params = PushParams {
            dst_w: self.dst_w,
            dst_h: self.dst_h,
            padded_w: self.padded_w,
            y_stride: self.y_stride,
            transform,
            y_invert: u32::from(y_invert),
            swap_rb: u32::from(swap_rb) | self.color_flags,
        };
        unsafe {
            reset_for_recording(
                self.submitted.get(),
                || (self.ctx.fns.reset_fences)(self.ctx.device, 1, &self.fence),
                || (self.ctx.fns.reset_command_buffer)(self.cmd_buf, 0),
            )?;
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
            // Private Vulkan Video devices copy this storage buffer into a
            // multi-planar encode image on the same compute queue. No external
            // ownership transfer or CUDA registration on that route.
            let local = self.ctx.local_video();
            let release = VkBufferMemoryBarrier {
                s_type: 44, src_access_mask: VK_ACCESS_SHADER_WRITE_BIT,
                dst_access_mask: if local { 0x800 /* TRANSFER_READ */ } else { 0 },
                src_queue_family_index: if local { VK_QUEUE_FAMILY_IGNORED } else { self.ctx.queue_family },
                dst_queue_family_index: if local { VK_QUEUE_FAMILY_IGNORED } else { VK_QUEUE_FAMILY_EXTERNAL },
                buffer: self.dst_buffer, size: VK_WHOLE_SIZE, ..Default::default()
            };
            (self.ctx.fns.cmd_pipeline_barrier)(self.cmd_buf, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                if local { VK_PIPELINE_STAGE_TRANSFER_BIT } else { VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT },
                0, 0, std::ptr::null(), 1, (&release as *const VkBufferMemoryBarrier).cast(), 0, std::ptr::null());

            let rc = (self.ctx.fns.end_command_buffer)(self.cmd_buf);
            if rc != VK_SUCCESS {
                bail!("{}", crate::tr_fmt!("vkEndCommandBuffer failed: {rc}", "vkEndCommandBuffer 调用失败：{rc}"));
            }

            let si = VkSubmitInfo {
                s_type: VK_STRUCTURE_TYPE_SUBMIT_INFO,
                command_buffer_count: 1,
                p_command_buffers: &self.cmd_buf,
                ..Default::default()
            };
            {
                let q = self.ctx.queues[self.queue_index].lock().unwrap();
                let rc = (self.ctx.fns.queue_submit)(*q, 1, &si, self.fence);
                if rc != VK_SUCCESS {
                    bail!("{}", crate::tr_fmt!("vkQueueSubmit failed: {rc}", "vkQueueSubmit 调用失败：{rc}"));
                }
                self.submitted.set(true);
            }
            let timeout = if self.ctx.local_video() { 2_000_000_000 } else { u64::MAX };
            let rc = (self.ctx.fns.wait_for_fences)(self.ctx.device, 1, &self.fence, 1, timeout);
            if rc != VK_SUCCESS {
                bail!("{}", crate::tr_fmt!("vkWaitForFences failed: {rc}", "vkWaitForFences 调用失败：{rc}"));
            }
            self.submitted.set(false);
            self.output_external.set(!local);
            Ok(())
        }
    }

    pub fn clear_slots(&mut self) {
        unsafe {
            // All conversions normally wait on their own fence before returning.
            // A failed wait must not allow an in-flight buffer to be destroyed.
            if self.submitted.get() {
                // A timed-out private worker is detached from the session, not
                // its GPU objects. Keep ownership until completion or device loss.
                loop {
                    let rc = (self.ctx.fns.wait_for_fences)(self.ctx.device, 1, &self.fence, 1, 100_000_000);
                    if rc == VK_SUCCESS || rc == -4 /* VK_ERROR_DEVICE_LOST */ { break; }
                    if rc != 2 /* VK_TIMEOUT */ { std::thread::sleep(std::time::Duration::from_millis(100)); }
                }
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
    unsafe extern "C" { fn pico_vk_abi_size(id: u32) -> usize; }
    #[test]
    fn strict_vulkan_reset_failure_stops_before_recording() {
        assert!(reset_for_recording(true, || panic!(), || panic!()).is_err());
        let fence = reset_for_recording(false, || -4, || panic!()).unwrap_err();
        assert!(fence.to_string().contains("vkResetFences"));
        let cmd = reset_for_recording(false, || 0, || -1).unwrap_err();
        assert!(cmd.to_string().contains("vkResetCommandBuffer"));
        reset_for_recording(false, || 0, || 0).unwrap();
    }

    #[test]
    fn strict_vulkan_partial_init_unwinds_before_loader() {
        use std::cell::RefCell;
        let released = RefCell::new(Vec::new());
        let start = |fail_at: u8| -> Result<()> {
            let _loader = OnInitFailure::new(|| released.borrow_mut().push("loader"));
            let instance = OnInitFailure::new(|| released.borrow_mut().push("instance"));
            anyhow::ensure!(fail_at != 1, "missing instance proc");
            let device = OnInitFailure::new(|| released.borrow_mut().push("device"));
            anyhow::ensure!(fail_at != 2, "missing device proc");
            device.disarm();
            instance.disarm();
            Ok(())
        };
        assert!(start(1).is_err());
        assert_eq!(released.take(), ["instance", "loader"]);
        assert!(start(2).is_err());
        assert_eq!(released.take(), ["device", "instance", "loader"]);
        start(0).unwrap();
        assert_eq!(released.take(), ["loader"]);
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
        ];
        for (i, size) in sizes.into_iter().enumerate() {
            let native = unsafe { pico_vk_abi_size(i as u32) };
            if native != 0 { assert_eq!(size, native, "Vulkan ABI struct {i}"); }
        }
    }
}
