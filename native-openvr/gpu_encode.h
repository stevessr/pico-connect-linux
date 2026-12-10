#pragma once
#include "aadt.h"
#include "device_lifetime.h"
#include "gpu_nv12_spv.h"
#include "../steamvr-driver/nvenc_direct.h"
#include <openvr.h>
#include <vulkan/vulkan.h>
#include <array>
#include <cstdint>
#include <cstring>
#include <string>
#include <vector>
#include <unistd.h>

namespace pico_openvr {
constexpr VkExternalMemoryHandleTypeFlagBits gpu_fd_type=VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT;
constexpr VkBufferUsageFlags gpu_usage=VK_BUFFER_USAGE_STORAGE_BUFFER_BIT;

inline std::array<uint8_t,VK_UUID_SIZE> device_uuid(VkPhysicalDevice physical) {
    VkPhysicalDeviceIDProperties id{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES};
    VkPhysicalDeviceProperties2 properties{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2,&id};
    vkGetPhysicalDeviceProperties2(physical,&properties);
    std::array<uint8_t,VK_UUID_SIZE> result{};
    std::copy_n(id.deviceUUID,VK_UUID_SIZE,result.begin());
    return result;
}
inline bool supports_fd(VkPhysicalDevice physical) {
    if (!physical) return false;
    VkPhysicalDeviceProperties props{};
    vkGetPhysicalDeviceProperties(physical,&props);
    if (props.apiVersion<VK_API_VERSION_1_2 || props.vendorID!=0x10de) return false;
    uint32_t count=0;
    if(vkEnumerateDeviceExtensionProperties(physical,nullptr,&count,nullptr)!=VK_SUCCESS) return false;
    std::vector<VkExtensionProperties> extensions(count);
    if(vkEnumerateDeviceExtensionProperties(physical,nullptr,&count,extensions.data())!=VK_SUCCESS) return false;
    auto has=[&](const char *name) { return std::any_of(extensions.begin(),extensions.end(),[&](auto &entry){
        return !std::strcmp(entry.extensionName,name);
    }); };
    return has(VK_KHR_EXTERNAL_MEMORY_FD_EXTENSION_NAME)&&has(VK_KHR_EXTERNAL_SEMAPHORE_FD_EXTENSION_NAME);
}
inline bool create_shared_buffer(VkDevice dev,VkDeviceSize bytes,VkBuffer &buf) {
    VkExternalMemoryBufferCreateInfo ext{VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_BUFFER_CREATE_INFO};
    ext.handleTypes=gpu_fd_type;
    VkBufferCreateInfo inf{VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,&ext};
    inf.size=bytes;inf.usage=gpu_usage;
    return vkCreateBuffer(dev,&inf,nullptr,&buf)==VK_SUCCESS;
}
struct GpuShape {
    uint32_t w{},h{},hz{},codec{};
    uint32_t pitch() const { return (w+63u)&~63u; }
    VkDeviceSize bytes() const { return VkDeviceSize(pitch())*h*3; }
    bool valid() const {
        return w>=320&&h>=320&&w<=4096&&h<=4096&&!(w%4)&&!(h%2)
            &&hz>=30&&hz<=144&&codec>=1&&codec<=3;
    }
    bool operator==(const GpuShape &) const = default;
};
// The runtime owns this device, independent of the application's destruction order.
// Only dedicated opaque-FD allocations are exported to CUDA and to transient game-device aliases.
struct GpuOwner {
    VkInstance instance{};
    VkPhysicalDevice physical{};
    VkDevice dev{};
    VkBuffer buf{};
    VkDeviceMemory mem{};
    VkDeviceSize allocation{};
    uint32_t mem_type{};
    std::array<uint8_t,VK_UUID_SIZE> uuid{};
    PFN_vkGetMemoryFdKHR get_fd{};
    PFN_vkGetSemaphoreFdKHR get_sem_fd{};
    VkSemaphore timeline{};
    uint64_t sequence{};
    uint64_t cache_hits{}, cache_misses{};
    std::weak_ptr<lifetime::Device> capture_device;

    void release_capture() {
        if (auto entry=capture_device.lock()) {
            std::lock_guard hold(entry->lock);
            entry->capture.reset();
        }
        capture_device.reset();
    }
    GpuShape shape{};
    pico_nvenc::DirectStereoNvenc encoder;

    ~GpuOwner(){reset();}
    void reset() {
        release_capture();
        encoder.Shutdown();
        if(timeline) vkDestroySemaphore(dev,timeline,nullptr);
        if(buf) vkDestroyBuffer(dev,buf,nullptr);
        if(mem) vkFreeMemory(dev,mem,nullptr);
        if(dev) vkDestroyDevice(dev,nullptr);
        if(instance) vkDestroyInstance(instance,nullptr);
        buf={};mem={};dev={};instance={};physical={};get_fd={};get_sem_fd={};timeline={};sequence=0;allocation=0;shape={};
    }
    int fd() const {
        VkMemoryGetFdInfoKHR info{VK_STRUCTURE_TYPE_MEMORY_GET_FD_INFO_KHR};
        info.memory=mem;info.handleType=gpu_fd_type;
        int out=-1;
        return get_fd&&get_fd(dev,&info,&out)==VK_SUCCESS?out:-1;
    }
    int timeline_fd() const {
        VkSemaphoreGetFdInfoKHR info{VK_STRUCTURE_TYPE_SEMAPHORE_GET_FD_INFO_KHR};
        info.semaphore=timeline;info.handleType=VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD_BIT;
        int fd=-1;
        return get_sem_fd&&get_sem_fd(dev,&info,&fd)==VK_SUCCESS?fd:-1;
    }
    bool init(const std::array<uint8_t,VK_UUID_SIZE> &want,GpuShape requested,uint32_t bitrate,std::string &err) {
        reset();
        auto fail=[&](const char *message){if(err.empty())err=message;reset();return false;};
        if(!requested.valid()) return fail("invalid native NVENC dimensions, codec or refresh");
        VkApplicationInfo app{VK_STRUCTURE_TYPE_APPLICATION_INFO};
        app.pApplicationName="PICO Native OpenVR NVENC";app.apiVersion=VK_API_VERSION_1_2;
        VkInstanceCreateInfo ici{VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO};
        ici.pApplicationInfo=&app;
        if(vkCreateInstance(&ici,nullptr,&instance)!=VK_SUCCESS) return fail("cannot create encoder Vulkan instance");
        uint32_t n=0;
        if(vkEnumeratePhysicalDevices(instance,&n,nullptr)!=VK_SUCCESS || !n) return fail("no Vulkan device");
        std::vector<VkPhysicalDevice> devices(n);
        if(vkEnumeratePhysicalDevices(instance,&n,devices.data())!=VK_SUCCESS) return fail("cannot enumerate Vulkan devices");
        for(auto d:devices) if(supports_fd(d)&&device_uuid(d)==want){physical=d;break;}
        if(!physical) return fail("no matching Vulkan GPU with opaque-FD support");
        VkPhysicalDeviceExternalBufferInfo bi{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_BUFFER_INFO};
        bi.usage=gpu_usage;bi.handleType=gpu_fd_type;
        VkExternalBufferProperties eb{VK_STRUCTURE_TYPE_EXTERNAL_BUFFER_PROPERTIES};
        vkGetPhysicalDeviceExternalBufferProperties(physical,&bi,&eb);
        constexpr auto required=VK_EXTERNAL_MEMORY_FEATURE_EXPORTABLE_BIT|VK_EXTERNAL_MEMORY_FEATURE_IMPORTABLE_BIT;
        if((eb.externalMemoryProperties.externalMemoryFeatures&required)!=required) return fail("device-local NV12 buffer cannot be shared");
        uint32_t count=0;
        vkGetPhysicalDeviceQueueFamilyProperties(physical,&count,nullptr);
        std::vector<VkQueueFamilyProperties> queues(count);
        vkGetPhysicalDeviceQueueFamilyProperties(physical,&count,queues.data());
        uint32_t family=0;
        while(family<count && (!queues[family].queueCount || !(queues[family].queueFlags&VK_QUEUE_COMPUTE_BIT))) ++family;
        if(family==count) return fail("no compute queue");
        float priority=1;
        VkDeviceQueueCreateInfo qi{VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO};
        qi.queueFamilyIndex=family;qi.queueCount=1;qi.pQueuePriorities=&priority;
        const char *extensions[]{VK_KHR_EXTERNAL_MEMORY_FD_EXTENSION_NAME,VK_KHR_EXTERNAL_SEMAPHORE_FD_EXTENSION_NAME};
        VkPhysicalDeviceTimelineSemaphoreFeatures tf{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_TIMELINE_SEMAPHORE_FEATURES};
        VkPhysicalDeviceFeatures2 features{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2,&tf};
        vkGetPhysicalDeviceFeatures2(physical,&features);
        if(!tf.timelineSemaphore)return fail("no timeline semaphores");
        VkDeviceCreateInfo di{VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,&tf};
        di.queueCreateInfoCount=1;di.pQueueCreateInfos=&qi;di.enabledExtensionCount=2;di.ppEnabledExtensionNames=extensions;
        if(vkCreateDevice(physical,&di,nullptr,&dev)!=VK_SUCCESS) return fail("cannot create encoder Vulkan device");
        get_fd=reinterpret_cast<PFN_vkGetMemoryFdKHR>(vkGetDeviceProcAddr(dev,"vkGetMemoryFdKHR"));
        if(!get_fd || !create_shared_buffer(dev,requested.bytes(),buf)) return fail("cannot allocate shared NV12 buffer");
        VkMemoryRequirements req{};
        vkGetBufferMemoryRequirements(dev,buf,&req);
        VkPhysicalDeviceMemoryProperties prop{};
        vkGetPhysicalDeviceMemoryProperties(physical,&prop);
        mem_type=0;
        while(mem_type<prop.memoryTypeCount &&
             (!(req.memoryTypeBits&(1u<<mem_type)) || !(prop.memoryTypes[mem_type].propertyFlags&VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT))) ++mem_type;
        if(mem_type==prop.memoryTypeCount) return fail("no exportable VRAM memory type");
        VkMemoryDedicatedAllocateInfo da{VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO};
        da.buffer=buf;
        VkExportMemoryAllocateInfo ex{VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO,&da};
        ex.handleTypes=gpu_fd_type;
        VkMemoryAllocateInfo ma{VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,&ex};
        ma.allocationSize=allocation=req.size;ma.memoryTypeIndex=mem_type;
        if(vkAllocateMemory(dev,&ma,nullptr,&mem)!=VK_SUCCESS || vkBindBufferMemory(dev,buf,mem,0)!=VK_SUCCESS)
            return fail("cannot bind dedicated encoder VRAM");
        int exported=fd();
        if(exported<0) return fail("cannot export encoder VRAM");
        bool ready=encoder.Init(want.data(),true,exported,allocation,requested.bytes(),requested.w,requested.h,
            requested.hz,requested.codec,bitrate,&err,0,false,requested.pitch());
        if(exported>=0) ::close(exported);
        if(!ready) return fail("cannot open CUDA/NVENC stereo sessions");
        get_sem_fd=reinterpret_cast<PFN_vkGetSemaphoreFdKHR>(vkGetDeviceProcAddr(dev,"vkGetSemaphoreFdKHR"));
        VkSemaphoreTypeCreateInfo st{VK_STRUCTURE_TYPE_SEMAPHORE_TYPE_CREATE_INFO};
        st.semaphoreType=VK_SEMAPHORE_TYPE_TIMELINE;
        VkExportSemaphoreCreateInfo sx{VK_STRUCTURE_TYPE_EXPORT_SEMAPHORE_CREATE_INFO,&st};
        sx.handleTypes=VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD_BIT;
        VkSemaphoreCreateInfo si{VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO,&sx};
        if(!get_sem_fd||vkCreateSemaphore(dev,&si,nullptr,&timeline)!=VK_SUCCESS)
            return fail("cannot export GPU timeline");
        int sem_fd=timeline_fd();
        if(sem_fd<0)return fail("cannot get GPU timeline FD");
        bool imported=encoder.ImportStereoTimeline(0,sem_fd);
        if(sem_fd>=0)::close(sem_fd);
        if(!imported)return fail("cannot share GPU timeline with CUDA");
        uuid=want;shape=requested;
        return true;
    }
};

struct GpuPush {
    float bounds[4][4]{};
    int32_t decode[4]{};
    float gaze[2]{0.5f,0.5f};
    int32_t large{},mode{};
    uint32_t w{},h{},pitch{},offset{},layers{1},quality{2},lut{},anisotropic{};
};
static_assert(sizeof(GpuPush)==128 && offsetof(GpuPush,w)==96 && offsetof(GpuPush,offset)==108);
struct GpuCapture {
    VkDevice dev{};
    VkBuffer alias{};
    VkDeviceMemory alias_mem{}, img_mem{};
    VkImage image{};
    VkImageView view{};
    VkSampler sampler{};
    VkDescriptorPool dp{};
    VkDescriptorSetLayout layout{};
    VkShaderModule shader{};
    VkPipelineLayout pl{};
    VkPipeline pipeline{};
    VkCommandPool pool{};
    VkFence fence{};
    VkSemaphore timeline{};
    VkCommandBuffer cmd{};
    VkDescriptorSet set{};
    uint32_t source_w{}, source_h{}, queue_family{};
    VkFormat source_format{};

    bool matches(const vr::VRVulkanTextureData_t &t) const {
        return dev==t.m_pDevice && source_w==t.m_nWidth && source_h==t.m_nHeight
            && queue_family==t.m_nQueueFamilyIndex && source_format==static_cast<VkFormat>(t.m_nFormat);
    }
    ~GpuCapture(){
        if(pipeline)vkDestroyPipeline(dev,pipeline,nullptr);
        if(pl)vkDestroyPipelineLayout(dev,pl,nullptr);
        if(shader)vkDestroyShaderModule(dev,shader,nullptr);
        if(dp)vkDestroyDescriptorPool(dev,dp,nullptr);
        if(layout)vkDestroyDescriptorSetLayout(dev,layout,nullptr);
        if(sampler)vkDestroySampler(dev,sampler,nullptr);
        if(view)vkDestroyImageView(dev,view,nullptr);
        if(image)vkDestroyImage(dev,image,nullptr);
        if(img_mem)vkFreeMemory(dev,img_mem,nullptr);
        if(alias)vkDestroyBuffer(dev,alias,nullptr);
        if(alias_mem)vkFreeMemory(dev,alias_mem,nullptr);
        if(pool)vkDestroyCommandPool(dev,pool,nullptr);
        if(fence)vkDestroyFence(dev,fence,nullptr);
        if(timeline)vkDestroySemaphore(dev,timeline,nullptr);
    }
};

inline bool init_capture(GpuCapture &r,const GpuOwner &owner,const vr::VRVulkanTextureData_t &t) {
    const auto format=static_cast<VkFormat>(t.m_nFormat);
    const auto import_sem=reinterpret_cast<PFN_vkImportSemaphoreFdKHR>(
        vkGetDeviceProcAddr(t.m_pDevice,"vkImportSemaphoreFdKHR"));
    if(!import_sem || !vkGetDeviceProcAddr(t.m_pDevice,"vkGetMemoryFdKHR")) return false;
    uint32_t count=0;vkGetPhysicalDeviceQueueFamilyProperties(t.m_pPhysicalDevice,&count,nullptr);
    std::vector<VkQueueFamilyProperties> queues(count);
    vkGetPhysicalDeviceQueueFamilyProperties(t.m_pPhysicalDevice,&count,queues.data());
    if(t.m_nQueueFamilyIndex>=count || !(queues[t.m_nQueueFamilyIndex].queueFlags&VK_QUEUE_COMPUTE_BIT))return false;
    VkFormatProperties fp{};vkGetPhysicalDeviceFormatProperties(t.m_pPhysicalDevice,format,&fp);
    if(!(fp.optimalTilingFeatures&VK_FORMAT_FEATURE_SAMPLED_IMAGE_FILTER_LINEAR_BIT))return false;
    r.dev=t.m_pDevice;
    r.source_w=t.m_nWidth;
    r.source_h=t.m_nHeight;
    r.queue_family=t.m_nQueueFamilyIndex;
    r.source_format=format;
    const auto shape=owner.shape;
    VkSemaphoreTypeCreateInfo st{VK_STRUCTURE_TYPE_SEMAPHORE_TYPE_CREATE_INFO};
    st.semaphoreType=VK_SEMAPHORE_TYPE_TIMELINE;
    VkSemaphoreCreateInfo se{VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO,&st};
    if(vkCreateSemaphore(r.dev,&se,nullptr,&r.timeline)!=VK_SUCCESS)return false;
    const int sfd=owner.timeline_fd();
    if(sfd<0)return false;
    VkImportSemaphoreFdInfoKHR sf{VK_STRUCTURE_TYPE_IMPORT_SEMAPHORE_FD_INFO_KHR};
    sf.semaphore=r.timeline;sf.handleType=VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD_BIT;sf.fd=sfd;
    if(import_sem(r.dev,&sf)!=VK_SUCCESS){::close(sfd);return false;}
    if(!create_shared_buffer(r.dev,shape.bytes(),r.alias))return false;
    VkMemoryRequirements mr{};
    vkGetBufferMemoryRequirements(r.dev,r.alias,&mr);
    if(mr.size!=owner.allocation || !(mr.memoryTypeBits&(1u<<owner.mem_type)))return false;
    int fd=owner.fd();
    if(fd<0)return false;
    VkMemoryDedicatedAllocateInfo da{VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO};
    da.buffer=r.alias;
    VkImportMemoryFdInfoKHR fi{VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR,&da};
    fi.handleType=gpu_fd_type;fi.fd=fd;
    VkMemoryAllocateInfo a{VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,&fi};
    a.allocationSize=mr.size;a.memoryTypeIndex=owner.mem_type;
    if(vkAllocateMemory(r.dev,&a,nullptr,&r.alias_mem)!=VK_SUCCESS){::close(fd);return false;}
    if(vkBindBufferMemory(r.dev,r.alias,r.alias_mem,0)!=VK_SUCCESS)return false;

    // Copy the application's transfer-source image into a sampleable device-local image.
    // Do not assume the application's image has SAMPLED usage or create-mutable-format flags.
    VkImageCreateInfo im{VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO};
    im.imageType=VK_IMAGE_TYPE_2D;im.format=format;im.extent={t.m_nWidth,t.m_nHeight,1};
    im.mipLevels=im.arrayLayers=1;im.samples=VK_SAMPLE_COUNT_1_BIT;
    im.usage=VK_IMAGE_USAGE_TRANSFER_DST_BIT|VK_IMAGE_USAGE_SAMPLED_BIT;
    if(vkCreateImage(r.dev,&im,nullptr,&r.image)!=VK_SUCCESS)return false;
    vkGetImageMemoryRequirements(r.dev,r.image,&mr);
    VkPhysicalDeviceMemoryProperties mp{};vkGetPhysicalDeviceMemoryProperties(t.m_pPhysicalDevice,&mp);
    uint32_t mt=0;
    while(mt<mp.memoryTypeCount && (!(mr.memoryTypeBits&(1u<<mt)) ||
        !(mp.memoryTypes[mt].propertyFlags&VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT)))++mt;
    if(mt==mp.memoryTypeCount)return false;
    a.pNext=nullptr;a.allocationSize=mr.size;a.memoryTypeIndex=mt;
    if(vkAllocateMemory(r.dev,&a,nullptr,&r.img_mem)!=VK_SUCCESS ||
       vkBindImageMemory(r.dev,r.image,r.img_mem,0)!=VK_SUCCESS)return false;
    VkImageViewCreateInfo vi{VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO};
    vi.image=r.image;vi.viewType=VK_IMAGE_VIEW_TYPE_2D;vi.format=format;
    vi.subresourceRange={VK_IMAGE_ASPECT_COLOR_BIT,0,1,0,1};
    if(vkCreateImageView(r.dev,&vi,nullptr,&r.view)!=VK_SUCCESS)return false;
    VkSamplerCreateInfo sa{VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO};
    sa.magFilter=sa.minFilter=VK_FILTER_LINEAR;
    sa.addressModeU=sa.addressModeV=sa.addressModeW=VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE;
    if(vkCreateSampler(r.dev,&sa,nullptr,&r.sampler)!=VK_SUCCESS)return false;
    VkDescriptorSetLayoutBinding bindings[]{
        {0,VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,4,VK_SHADER_STAGE_COMPUTE_BIT,nullptr},
        {1,VK_DESCRIPTOR_TYPE_STORAGE_BUFFER,1,VK_SHADER_STAGE_COMPUTE_BIT,nullptr},
        {2,VK_DESCRIPTOR_TYPE_STORAGE_BUFFER,1,VK_SHADER_STAGE_COMPUTE_BIT,nullptr},
    };
    VkDescriptorSetLayoutCreateInfo li{VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO};
    li.bindingCount=3;li.pBindings=bindings;
    if(vkCreateDescriptorSetLayout(r.dev,&li,nullptr,&r.layout)!=VK_SUCCESS)return false;
    VkDescriptorPoolSize sizes[]{{VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,4},{VK_DESCRIPTOR_TYPE_STORAGE_BUFFER,2}};
    VkDescriptorPoolCreateInfo dpi{VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO};
    dpi.maxSets=1;dpi.poolSizeCount=2;dpi.pPoolSizes=sizes;
    if(vkCreateDescriptorPool(r.dev,&dpi,nullptr,&r.dp)!=VK_SUCCESS)return false;
    VkDescriptorSetAllocateInfo dei{VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO};
    dei.descriptorPool=r.dp;dei.descriptorSetCount=1;dei.pSetLayouts=&r.layout;
    if(vkAllocateDescriptorSets(r.dev,&dei,&r.set)!=VK_SUCCESS)return false;
    std::array<VkDescriptorImageInfo,4> views;
    views.fill({r.sampler,r.view,VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL});
    VkDescriptorBufferInfo nv12{r.alias,0,shape.bytes()};
    // The shader does not access its LUT binding when use_lut is zero.
    VkDescriptorBufferInfo unused_lut{r.alias,0,4};
    const VkWriteDescriptorSet writes[]{
        {VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET,nullptr,r.set,0,0,4,VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,views.data(),nullptr,nullptr},
        {VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET,nullptr,r.set,1,0,1,VK_DESCRIPTOR_TYPE_STORAGE_BUFFER,nullptr,&nv12,nullptr},
        {VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET,nullptr,r.set,2,0,1,VK_DESCRIPTOR_TYPE_STORAGE_BUFFER,nullptr,&unused_lut,nullptr},
    };
    vkUpdateDescriptorSets(r.dev,3,writes,0,nullptr);
    VkShaderModuleCreateInfo sm{VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO};
    sm.codeSize=sizeof(kNativeNv12Spv);sm.pCode=kNativeNv12Spv;
    if(vkCreateShaderModule(r.dev,&sm,nullptr,&r.shader)!=VK_SUCCESS)return false;
    VkPushConstantRange push{VK_SHADER_STAGE_COMPUTE_BIT,0,sizeof(GpuPush)};
    VkPipelineLayoutCreateInfo pli{VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO};
    pli.setLayoutCount=1;pli.pSetLayouts=&r.layout;pli.pushConstantRangeCount=1;pli.pPushConstantRanges=&push;
    if(vkCreatePipelineLayout(r.dev,&pli,nullptr,&r.pl)!=VK_SUCCESS)return false;
    const uint32_t one=1;
    const VkSpecializationMapEntry spec_map{0,0,sizeof(one)};
    const VkSpecializationInfo spec{1,&spec_map,sizeof(one),&one};
    VkComputePipelineCreateInfo ci{VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO};
    ci.layout=r.pl;
    ci.stage={VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,nullptr,0,VK_SHADER_STAGE_COMPUTE_BIT,r.shader,"main",&spec};
    if(vkCreateComputePipelines(r.dev,VK_NULL_HANDLE,1,&ci,nullptr,&r.pipeline)!=VK_SUCCESS)return false;

    VkCommandPoolCreateInfo pc{VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO};
    pc.queueFamilyIndex=t.m_nQueueFamilyIndex;
    pc.flags=VK_COMMAND_POOL_CREATE_TRANSIENT_BIT;
    if(vkCreateCommandPool(r.dev,&pc,nullptr,&r.pool)!=VK_SUCCESS)return false;
    VkCommandBufferAllocateInfo cb{VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO};
    cb.commandPool=r.pool;cb.level=VK_COMMAND_BUFFER_LEVEL_PRIMARY;cb.commandBufferCount=1;
    if(vkAllocateCommandBuffers(r.dev,&cb,&r.cmd)!=VK_SUCCESS)return false;
    VkFenceCreateInfo fc{VK_STRUCTURE_TYPE_FENCE_CREATE_INFO};
    if(vkCreateFence(r.dev,&fc,nullptr,&r.fence)!=VK_SUCCESS)return false;
    return true;
}

// Called while the application owns its queue submission lock (Proton's D3D11 bridge does).
// Cache only when the explicit layer tracks device destruction. Otherwise
// all app-device references are transient, as in the original GPU path.
inline bool compute_eye(GpuOwner &owner,const vr::VRVulkanTextureData_t &t,
                        const vr::VRTextureBounds_t &bounds,uint32_t eye,uint32_t mode,bool large){
    const auto format=static_cast<VkFormat>(t.m_nFormat);
    const bool srgb=format==VK_FORMAT_R8G8B8A8_SRGB||format==VK_FORMAT_B8G8R8A8_SRGB;
    if(!owner.encoder.IsReady()||eye>1||mode>2||t.m_nSampleCount!=1||!t.m_nImage||!t.m_pDevice||
       !t.m_pPhysicalDevice||!t.m_pQueue||!t.m_nWidth||!t.m_nHeight||t.m_nWidth>8192||t.m_nHeight>8192||
       (!srgb&&format!=VK_FORMAT_R8G8B8A8_UNORM&&format!=VK_FORMAT_B8G8R8A8_UNORM))return false;
    for(float x:{bounds.uMin,bounds.uMax,bounds.vMin,bounds.vMax}) if(!std::isfinite(x)||x<0||x>1)return false;
    if(bounds.uMin==bounds.uMax||bounds.vMin==bounds.vMax)return false;
    if(device_uuid(t.m_pPhysicalDevice)!=owner.uuid) return false;

    auto entry=lifetime::tracked(t.m_pDevice);
    if(owner.capture_device.lock()!=entry) owner.release_capture();
    std::unique_lock<std::mutex> capture_lock;
    GpuCapture transient;
    GpuCapture *capture=&transient;
    if(entry && entry->cache_allowed){
        capture_lock=std::unique_lock(entry->lock);
        const auto [cached, hit]=lifetime::reuse<GpuCapture>(*entry,
            [&](const auto &r){return r.matches(t);},
            [&](auto &r){return init_capture(r,owner,t);});
        if(hit) ++owner.cache_hits; else ++owner.cache_misses;
        if(!cached) return false;
        capture=cached;
        owner.capture_device=entry;
    } else {
        ++owner.cache_misses;
        if(!init_capture(transient,owner,t)) return false;
    }
    auto &r=*capture;
    const auto shape=owner.shape;
    const auto cmd=r.cmd;
    if(vkResetFences(r.dev,1,&r.fence)!=VK_SUCCESS ||
       vkResetCommandPool(r.dev,r.pool,0)!=VK_SUCCESS) return false;
    VkCommandBufferBeginInfo begin{VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO};
    begin.flags=VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT;
    if(vkBeginCommandBuffer(cmd,&begin)!=VK_SUCCESS)return false;
    VkImageMemoryBarrier ib{VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER};
    ib.dstAccessMask=VK_ACCESS_TRANSFER_WRITE_BIT;ib.oldLayout=VK_IMAGE_LAYOUT_UNDEFINED;
    ib.newLayout=VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL;ib.srcQueueFamilyIndex=ib.dstQueueFamilyIndex=VK_QUEUE_FAMILY_IGNORED;
    ib.image=r.image;ib.subresourceRange={VK_IMAGE_ASPECT_COLOR_BIT,0,1,0,1};
    vkCmdPipelineBarrier(cmd,VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,VK_PIPELINE_STAGE_TRANSFER_BIT,0,0,nullptr,0,nullptr,1,&ib);
    VkImageCopy copy{};
    copy.srcSubresource=copy.dstSubresource={VK_IMAGE_ASPECT_COLOR_BIT,0,0,1};copy.extent={t.m_nWidth,t.m_nHeight,1};
    vkCmdCopyImage(cmd,reinterpret_cast<VkImage>(t.m_nImage),VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,r.image,
        VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,1,&copy);
    ib.srcAccessMask=VK_ACCESS_TRANSFER_WRITE_BIT;ib.dstAccessMask=VK_ACCESS_SHADER_READ_BIT;
    ib.oldLayout=VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL;ib.newLayout=VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL;
    VkBufferMemoryBarrier ext_buffer{VK_STRUCTURE_TYPE_BUFFER_MEMORY_BARRIER};
    ext_buffer.dstAccessMask=VK_ACCESS_SHADER_WRITE_BIT;
    ext_buffer.srcQueueFamilyIndex=VK_QUEUE_FAMILY_EXTERNAL;ext_buffer.dstQueueFamilyIndex=t.m_nQueueFamilyIndex;
    ext_buffer.buffer=r.alias;ext_buffer.offset=0;ext_buffer.size=VK_WHOLE_SIZE;
    vkCmdPipelineBarrier(cmd,VK_PIPELINE_STAGE_TRANSFER_BIT,VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,0,0,nullptr,1,&ext_buffer,1,&ib);
    vkCmdBindPipeline(cmd,VK_PIPELINE_BIND_POINT_COMPUTE,r.pipeline);
    vkCmdBindDescriptorSets(cmd,VK_PIPELINE_BIND_POINT_COMPUTE,r.pl,0,1,&r.set,0,nullptr);
    GpuPush p{};
    p.bounds[0][0]=bounds.uMin;p.bounds[0][1]=bounds.uMax;p.bounds[0][2]=bounds.vMin;p.bounds[0][3]=bounds.vMax;
    p.decode[0]=!srgb;p.large=large;p.mode=static_cast<int32_t>(mode);p.w=shape.w;p.h=shape.h;
    p.pitch=shape.pitch();p.offset=static_cast<uint32_t>(eye*shape.bytes()/8);
    vkCmdPushConstants(cmd,r.pl,VK_SHADER_STAGE_COMPUTE_BIT,0,sizeof(p),&p);
    vkCmdDispatch(cmd,(shape.w+31)/32,(shape.h+15)/16,1);
    ext_buffer.srcAccessMask=VK_ACCESS_SHADER_WRITE_BIT;ext_buffer.dstAccessMask=0;
    std::swap(ext_buffer.srcQueueFamilyIndex,ext_buffer.dstQueueFamilyIndex);
    vkCmdPipelineBarrier(cmd,VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT,0,0,nullptr,1,&ext_buffer,0,nullptr);
    if(vkEndCommandBuffer(cmd)!=VK_SUCCESS)return false;
    const uint64_t prior=owner.sequence, next=prior+1;
    VkTimelineSemaphoreSubmitInfo ti{VK_STRUCTURE_TYPE_TIMELINE_SEMAPHORE_SUBMIT_INFO};
    ti.waitSemaphoreValueCount=ti.signalSemaphoreValueCount=1;
    ti.pWaitSemaphoreValues=&prior;ti.pSignalSemaphoreValues=&next;
    VkPipelineStageFlags wait_stage=VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT;
    VkSubmitInfo si{VK_STRUCTURE_TYPE_SUBMIT_INFO,&ti};si.commandBufferCount=1;si.pCommandBuffers=&cmd;
    si.waitSemaphoreCount=si.signalSemaphoreCount=1;
    si.pWaitSemaphores=si.pSignalSemaphores=&r.timeline;si.pWaitDstStageMask=&wait_stage;
    if(vkQueueSubmit(t.m_pQueue,1,&si,r.fence)!=VK_SUCCESS ||
        vkWaitForFences(r.dev,1,&r.fence,VK_TRUE,UINT64_MAX)!=VK_SUCCESS)return false;
    owner.sequence=next;
    return true;
}
}
