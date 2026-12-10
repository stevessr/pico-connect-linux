#pragma once
#include "aadt.h"
#include <vulkan/vulkan.h>
#include <openvr.h>
#include <algorithm>
#include <cmath>
#include <cstdint>
#include <cstring>
#include <vector>

namespace pico_openvr {
struct Readback {
    VkDevice device{};
    VkCommandPool pool{};
    VkBuffer buffer{};
    VkDeviceMemory memory{};
    VkFence fence{};
    ~Readback() {
        if (fence) vkDestroyFence(device, fence, nullptr);
        if (pool) vkDestroyCommandPool(device, pool, nullptr);
        if (buffer) vkDestroyBuffer(device, buffer, nullptr);
        if (memory) vkFreeMemory(device, memory, nullptr);
    }
};

// Producer contract: single-sampled RGBA/BGRA 8-bit, transfer-src layout and queue.
inline bool copy_eye(const vr::VRVulkanTextureData_t &t, const vr::VRTextureBounds_t &b,
                     uint32_t width, uint32_t height, uint32_t mode, bool large, std::vector<uint8_t> &dst) {
    const bool bgra = t.m_nFormat == VK_FORMAT_B8G8R8A8_UNORM || t.m_nFormat == VK_FORMAT_B8G8R8A8_SRGB;
    if ((!bgra && t.m_nFormat != VK_FORMAT_R8G8B8A8_UNORM && t.m_nFormat != VK_FORMAT_R8G8B8A8_SRGB)
        || t.m_nSampleCount != 1 || !t.m_nImage || !t.m_pDevice || !t.m_pQueue || !t.m_pPhysicalDevice
        || !width || !height || width > 4096 || height > 4096
        || !t.m_nWidth || !t.m_nHeight || t.m_nWidth > 8192 || t.m_nHeight > 8192
        || !std::isfinite(b.uMin) || !std::isfinite(b.vMin) || !std::isfinite(b.uMax) || !std::isfinite(b.vMax)
        || std::min(b.uMin,b.uMax) < 0 || std::max(b.uMin,b.uMax) > 1
        || std::min(b.vMin,b.vMax) < 0 || std::max(b.vMin,b.vMax) > 1
        || b.uMin == b.uMax || b.vMin == b.vMax) return false;
    Readback r;
    r.device = t.m_pDevice;
    VkBufferCreateInfo bc{VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO};
    bc.size = VkDeviceSize(t.m_nWidth) * t.m_nHeight * 4;
    bc.usage = VK_BUFFER_USAGE_TRANSFER_DST_BIT;
    if (vkCreateBuffer(r.device,&bc,nullptr,&r.buffer) != VK_SUCCESS) return false;
    VkMemoryRequirements req{};
    vkGetBufferMemoryRequirements(r.device,r.buffer,&req);
    VkPhysicalDeviceMemoryProperties props{};
    vkGetPhysicalDeviceMemoryProperties(t.m_pPhysicalDevice,&props);
    uint32_t type = 0;
    constexpr auto host = VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT;
    for (; type < props.memoryTypeCount; ++type)
        if ((req.memoryTypeBits & (1u<<type)) && (props.memoryTypes[type].propertyFlags & host) == host) break;
    if (type == props.memoryTypeCount) return false;
    VkMemoryAllocateInfo ma{VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO};
    ma.allocationSize = req.size; ma.memoryTypeIndex = type;
    if (vkAllocateMemory(r.device,&ma,nullptr,&r.memory) != VK_SUCCESS
        || vkBindBufferMemory(r.device,r.buffer,r.memory,0) != VK_SUCCESS) return false;
    VkCommandPoolCreateInfo pc{VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO};
    pc.flags = VK_COMMAND_POOL_CREATE_TRANSIENT_BIT; pc.queueFamilyIndex = t.m_nQueueFamilyIndex;
    if (vkCreateCommandPool(r.device,&pc,nullptr,&r.pool) != VK_SUCCESS) return false;
    VkCommandBufferAllocateInfo ca{VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO};
    ca.commandPool = r.pool; ca.level = VK_COMMAND_BUFFER_LEVEL_PRIMARY; ca.commandBufferCount = 1;
    VkCommandBuffer cmd{};
    if (vkAllocateCommandBuffers(r.device,&ca,&cmd) != VK_SUCCESS) return false;
    VkFenceCreateInfo fc{VK_STRUCTURE_TYPE_FENCE_CREATE_INFO};
    if (vkCreateFence(r.device,&fc,nullptr,&r.fence) != VK_SUCCESS) return false;
    VkCommandBufferBeginInfo begin{VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO};
    begin.flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT;
    if (vkBeginCommandBuffer(cmd,&begin) != VK_SUCCESS) return false;
    VkBufferImageCopy region{};
    region.imageSubresource = {VK_IMAGE_ASPECT_COLOR_BIT,0,0,1};
    region.imageExtent = {t.m_nWidth,t.m_nHeight,1};
    vkCmdCopyImageToBuffer(cmd,reinterpret_cast<VkImage>(t.m_nImage),VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,r.buffer,1,&region);
    VkBufferMemoryBarrier barrier{VK_STRUCTURE_TYPE_BUFFER_MEMORY_BARRIER};
    barrier.srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT; barrier.dstAccessMask = VK_ACCESS_HOST_READ_BIT;
    barrier.srcQueueFamilyIndex = barrier.dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
    barrier.buffer = r.buffer; barrier.size = VK_WHOLE_SIZE;
    vkCmdPipelineBarrier(cmd,VK_PIPELINE_STAGE_TRANSFER_BIT,VK_PIPELINE_STAGE_HOST_BIT,0,0,nullptr,1,&barrier,0,nullptr);
    if (vkEndCommandBuffer(cmd) != VK_SUCCESS) return false;
    VkSubmitInfo si{VK_STRUCTURE_TYPE_SUBMIT_INFO};
    si.commandBufferCount = 1; si.pCommandBuffers = &cmd;
    // Don't return a borrowed game image before the GPU copy has retired.
    if (vkQueueSubmit(t.m_pQueue,1,&si,r.fence) != VK_SUCCESS
        || vkWaitForFences(r.device,1,&r.fence,VK_TRUE,UINT64_MAX) != VK_SUCCESS) return false;
    dst.resize(size_t(width)*height*4);
    const auto xs=sample_axis(width,t.m_nWidth,b.uMin,b.uMax,mode,large);
    const auto ys=sample_axis(height,t.m_nHeight,b.vMin,b.vMax,mode,large);
    void *mapped{};
    if (vkMapMemory(r.device,r.memory,0,bc.size,0,&mapped) != VK_SUCCESS) return false;
    const auto *src = static_cast<const uint8_t *>(mapped);
    for (uint32_t y=0; y<height; ++y) {
        const auto sy=ys[y];
        for (uint32_t x=0; x<width; ++x) {
            const auto sx=xs[x];
            const auto *p=src+(size_t(sy)*t.m_nWidth+sx)*4;
            auto *d=dst.data()+(size_t(y)*width+x)*4;
            std::memcpy(d,p,4);
            if (bgra) std::swap(d[0],d[2]);
        }
    }
    vkUnmapMemory(r.device,r.memory);
    return true;
}
}
