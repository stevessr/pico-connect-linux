//! Headless Vulkan compute pipeline (`libvulkan.so.1` via `dlopen`) that imports a Wayland
//! DMA-BUF (or SHM fallback) frame, applies rotation/flip, bilinear scaling, right-padding, and
//! BT.709 full-range RGB->NV12 conversion in a single GPU pass into an `OPAQUE_FD` VRAM buffer
//! for zero-copy CUDA/NVENC encoding.

use std::ffi::{CStr, c_char, c_void};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::sync::{Arc, Mutex, OnceLock, Weak, atomic::{AtomicUsize, Ordering}};

use anyhow::{Result, bail};


mod stream;
#[cfg(test)]
mod tests;
mod vk_abi;

use vk_abi::*;
pub use stream::{drm_fourcc_to_vk, VulkanNv12Stream};
#[cfg(test)]
use stream::{nv12_geometry, yuv420_geometry};

/// Shared Vulkan compute device for converting Wayland DMA-BUF/SHM frames into NV12 in VRAM.
pub struct VulkanNv12Context {
    pub(super) _loader: VulkanLoader,
    pub(super) fns: VkFns,
    pub(super) instance: VkInstance,
    pub(super) device: VkDevice,
    pub(super) queues: Vec<Mutex<VkQueue>>,
    pub(super) next_queue: AtomicUsize,
    pub(super) queue_family: u32,
    pub(super) mem_props: VkPhysicalDeviceMemoryProperties,
    pub device_uuid: [u8; 16],
    pub color_shader: bool,
    #[cfg(test)]
    pub fp16_shader: bool,
    pub timeline_supported: bool,
    pub(super) bgra_modifiers: Vec<u64>,
    pub(super) rgba_modifiers: Vec<u64>,
    pub(super) sampler: VkSampler,
    pub(super) set_layout: VkDescriptorSetLayout,
    pub(super) pipeline_layout: VkPipelineLayout,
    pub(super) shader: VkShaderModule,
    pub(super) pipeline: VkPipeline,
}

unsafe impl Send for VulkanNv12Context {}
unsafe impl Sync for VulkanNv12Context {}

// Hold the loader through vkDestroyInstance, including repeated GUI scans.
pub(in crate::desktop) struct VulkanLoader(*mut c_void);
impl Drop for VulkanLoader {
    fn drop(&mut self) { unsafe { libc::dlclose(self.0); } }
}

type DeviceId = [u8; 16];
type Contexts<T, K = Option<DeviceId>> = std::collections::HashMap<K, Weak<T>>;

fn cached<T, K: Eq + std::hash::Hash>(
    contexts: &mut Contexts<T, K>,
    key: K,
    create: impl FnOnce() -> Result<T>,
) -> Result<Arc<T>> {
    contexts.retain(|_, ctx| ctx.strong_count() != 0);
    if let Some(ctx) = contexts.get(&key).and_then(Weak::upgrade) {
        return Ok(ctx);
    }
    let ctx = Arc::new(create()?);
    contexts.insert(key, Arc::downgrade(&ctx));
    Ok(ctx)
}

fn matches_gpu(vendor: u32, uuid: DeviceId, requested: Option<DeviceId>) -> bool {
    vendor == 0x10de && uuid != [0; 16] && requested.is_none_or(|id| id == uuid)
}

impl VulkanNv12Context {
    /// Keep automatic routing separate: a pinned stream must never redirect another display.
    #[cfg(test)]
    pub fn shared_nvidia(device: Option<&str>) -> Result<Arc<Self>> {
        let tuning = crate::media::encoder::PerformanceTuning::default();
        Self::shared_nvidia_tuned(
            device,
            tuning.effective_fp16_shader(),
            tuning.effective_nvenc_timeline_sync(),
        )
    }

    pub fn shared_nvidia_tuned(
        device: Option<&str>,
        allow_fp16: bool,
        allow_timeline: bool,
    ) -> Result<Arc<Self>> {
        static CACHE: OnceLock<Mutex<Contexts<VulkanNv12Context, (Option<DeviceId>, bool, bool)>>> =
            OnceLock::new();
        let requested = device.map(|id| super::nvidia_budget::parse_nvml_uuid(id)
            .ok_or_else(|| anyhow::anyhow!("invalid NVIDIA device UUID"))).transpose()?;
        let mut contexts = CACHE.get_or_init(Default::default).lock().unwrap();
        cached(&mut contexts, (requested, allow_fp16, allow_timeline), || {
            Self::new_nvidia_tuned(requested, allow_fp16, allow_timeline)
        })
    }

    // A scan must not retain a context, wait on the stream cache, or use a
    // previously cached device after a driver change.
    pub(crate) fn probe(uuid: DeviceId) -> Result<()> {
        Self::new_nvidia(Some(uuid)).map(drop)
    }

    pub(super) fn new_nvidia(requested: Option<DeviceId>) -> Result<Self> {
        let tuning = crate::media::encoder::PerformanceTuning::default();
        Self::new_nvidia_tuned(
            requested,
            tuning.effective_fp16_shader(),
            tuning.effective_nvenc_timeline_sync(),
        )
    }

    #[cfg(test)]
    pub(super) fn new_nvidia_with_fp16(requested: Option<DeviceId>, allow_fp16: bool) -> Result<Self> {
        let tuning = crate::media::encoder::PerformanceTuning::default();
        Self::new_nvidia_tuned(
            requested,
            allow_fp16,
            tuning.effective_nvenc_timeline_sync(),
        )
    }

    pub(super) fn new_nvidia_tuned(
        requested: Option<DeviceId>,
        allow_fp16: bool,
        allow_timeline: bool,
    ) -> Result<Self> {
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
            let gipa = std::mem::transmute::<
                *mut c_void,
                unsafe extern "C" fn(VkInstance, *const c_char) -> *const c_void,
            >(sym);

            let create_instance = std::mem::transmute::<
                *const c_void,
                unsafe extern "C" fn(
                    *const VkInstanceCreateInfo,
                    *const c_void,
                    *mut VkInstance,
                ) -> i32,
            >(get_inst_proc(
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
                ($name:expr, $ty:ty) => {
                    std::mem::transmute::<*const c_void, $ty>(get_inst_proc(
                        gipa, instance, $name,
                    )?)
                };
            }
            let destroy_instance = iproc!(
                c"vkDestroyInstance",
                unsafe extern "C" fn(VkInstance, *const c_void)
            );
            let enumerate_physical_devices = iproc!(
                c"vkEnumeratePhysicalDevices",
                unsafe extern "C" fn(VkInstance, *mut u32, *mut VkPhysicalDevice) -> i32
            );
            let get_physical_device_properties2 = iproc!(
                c"vkGetPhysicalDeviceProperties2",
                unsafe extern "C" fn(VkPhysicalDevice, *mut VkPhysicalDeviceProperties2)
            );
            let get_physical_device_queue_family_properties = iproc!(
                c"vkGetPhysicalDeviceQueueFamilyProperties",
                unsafe extern "C" fn(VkPhysicalDevice, *mut u32, *mut VkQueueFamilyProperties)
            );
            let get_physical_device_memory_properties = iproc!(
                c"vkGetPhysicalDeviceMemoryProperties",
                unsafe extern "C" fn(VkPhysicalDevice, *mut VkPhysicalDeviceMemoryProperties)
            );
            let create_device = iproc!(
                c"vkCreateDevice",
                unsafe extern "C" fn(
                    VkPhysicalDevice,
                    *const VkDeviceCreateInfo,
                    *const c_void,
                    *mut VkDevice,
                ) -> i32
            );
            let get_device_proc_addr = iproc!(
                c"vkGetDeviceProcAddr",
                unsafe extern "C" fn(VkDevice, *const c_char) -> *const c_void
            );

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
            // Prefer a dedicated async compute queue family when exposed.
            let queue_family = qfs
                .iter()
                .position(|q| {
                    q.queue_flags & VK_QUEUE_COMPUTE_BIT != 0
                        && q.queue_flags & VK_QUEUE_GRAPHICS_BIT == 0
                })
                .or_else(|| {
                    qfs.iter()
                        .position(|q| q.queue_flags & VK_QUEUE_COMPUTE_BIT != 0)
                })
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
            let enumerate_ext = iproc!(
                c"vkEnumerateDeviceExtensionProperties",
                unsafe extern "C" fn(
                    VkPhysicalDevice,
                    *const c_char,
                    *mut u32,
                    *mut VkExtensionProperties,
                ) -> i32
            );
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
            let get_format_properties = iproc!(
                c"vkGetPhysicalDeviceFormatProperties2",
                unsafe extern "C" fn(VkPhysicalDevice, u32, *mut VkFormatProperties2)
            );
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
            let get_features2 = get_inst_proc(gipa, instance, c"vkGetPhysicalDeviceFeatures2")
                .ok()
                .map(|p| {
                    std::mem::transmute::<
                        *const c_void,
                        unsafe extern "C" fn(VkPhysicalDevice, *mut VkPhysicalDeviceFeatures2),
                    >(p)
                });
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
                && allow_timeline;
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

            let fns = VkFns::load(get_device_proc_addr, device, enable_timeline, destroy_instance)?;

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
                #[cfg(test)]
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

    pub(super) fn find_memory_type(&self, type_bits: u32, required: u32) -> Option<u32> {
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

