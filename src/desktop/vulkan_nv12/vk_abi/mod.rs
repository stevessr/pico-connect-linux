mod fns;
mod structs;
mod sync;

use std::ffi::c_void;

pub(in crate::desktop) use fns::VkFns;
pub(super) use fns::get_inst_proc;
pub(in crate::desktop) use structs::VkPhysicalDeviceMemoryProperties;
#[cfg(test)]
pub(super) use structs::VkPhysicalDeviceProperties;
pub(super) use structs::{
    VkApplicationInfo, VkBufferCreateInfo, VkBufferMemoryBarrier, VkCommandBufferAllocateInfo,
    VkCommandBufferBeginInfo, VkCommandPoolCreateInfo, VkComputePipelineCreateInfo,
    VkDescriptorBufferInfo, VkDescriptorImageInfo, VkDescriptorPoolCreateInfo,
    VkDescriptorPoolSize, VkDescriptorSetAllocateInfo, VkDescriptorSetLayoutBinding,
    VkDescriptorSetLayoutCreateInfo, VkDeviceCreateInfo, VkDeviceQueueCreateInfo,
    VkDrmModifierList, VkDrmModifierProperties, VkExportMemoryAllocateInfo, VkExtensionProperties,
    VkExtent3D, VkExternalMemoryBufferCreateInfo, VkExternalMemoryImageCreateInfo,
    VkFormatProperties2, VkImageCreateInfo, VkImageDrmFormatModifierExplicitCreateInfoEXT,
    VkImageMemoryBarrier, VkImageSubresourceRange, VkImageViewCreateInfo, VkImportMemoryFdInfoKHR,
    VkInstanceCreateInfo, VkMemoryAllocateInfo, VkMemoryDedicatedAllocateInfo,
    VkMemoryFdPropertiesKHR, VkMemoryGetFdInfoKHR, VkMemoryRequirements,
    VkPhysicalDeviceIDProperties, VkPhysicalDeviceProperties2,
    VkPipelineLayoutCreateInfo, VkPipelineShaderStageCreateInfo, VkPushConstantRange,
    VkQueueFamilyProperties, VkSamplerCreateInfo, VkShaderModuleCreateInfo, VkSubresourceLayout,
    VkWriteDescriptorSet,
};
pub(super) use sync::{
    PushParams, VkBufferImageCopy, VkExportSemaphoreCreateInfo, VkFenceCreateInfo,
    VkImageSubresourceLayers, VkImportSemaphoreFdInfoKHR, VkMemoryBarrier,
    VkPhysicalDeviceFeatures2, VkPhysicalDeviceShaderFloat16Int8Features,
    VkPhysicalDeviceTimelineSemaphoreFeatures, VkSemaphoreCreateInfo, VkSemaphoreGetFdInfoKHR,
    VkSemaphoreTypeCreateInfo, VkSubmitInfo, VkTimelineSemaphoreSubmitInfo,
};

pub(super) const BGRA_TO_NV12_SPV: &[u8] = include_bytes!("../../shaders/bgra_to_nv12.spv");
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

pub(super) const VK_QUEUE_GRAPHICS_BIT: u32 = 1;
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
