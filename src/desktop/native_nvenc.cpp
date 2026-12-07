#include "../../steamvr-driver/nvenc_direct.h"
#include <new>

struct DesktopEncoder {
    pico_nvenc::DirectStereoNvenc encoder;
    std::vector<uint8_t> au;
};
extern "C" {
void* pico_nvenc_open(const uint8_t* uuid, int fd, uint64_t allocation, uint64_t size,
                      uint32_t width, uint32_t height, uint32_t pitch, uint32_t fps,
                      uint32_t codec, uint32_t kbps, char* error_out, size_t error_len) noexcept {
    // The bridge always consumes the passed descriptor, including on failure.
    DesktopEncoder* d = nullptr;
    try {
        d = new DesktopEncoder;
        std::string error;
        if (d->encoder.Init(uuid, true, fd, allocation, size, width, height, fps,
                            codec, kbps, &error, pitch)) return d;
        if (error_out && error_len) std::snprintf(error_out, error_len, "%s", error.c_str());
    } catch (...) {
        if (error_out && error_len) std::snprintf(error_out, error_len, "%s", "native encoder exception");
    }
    if (fd >= 0) ::close(fd);
    delete d;
    return nullptr;
}
int pico_nvenc_bitrate(void* ptr, uint32_t kbps) noexcept {
    try { return static_cast<DesktopEncoder*>(ptr)->encoder.ReconfigureBitrate(kbps); }
    catch (...) { return 0; }
}
int pico_nvenc_frame(void* ptr, int idr, const uint8_t** data, size_t* len) noexcept {
    try {
        auto* d = static_cast<DesktopEncoder*>(ptr);
        bool keyframe = false;
        if (!d->encoder.EncodeEye(0, idr != 0, d->au, keyframe)) return 0;
        *data = d->au.data();
        *len = d->au.size();
        return 1;
    } catch (...) { return 0; }
}
void pico_nvenc_close(void* ptr) noexcept { delete static_cast<DesktopEncoder*>(ptr); }
}

#if __has_include(<vulkan/vulkan.h>)
#include <vulkan/vulkan.h>
extern "C" size_t pico_vk_abi_size(uint32_t id) {
    switch (id) {
        case 0: return sizeof(VkPhysicalDeviceProperties);
        case 1: return sizeof(VkPhysicalDeviceProperties2);
        case 2: return sizeof(VkPhysicalDeviceMemoryProperties);
        case 3: return sizeof(VkPhysicalDeviceIDProperties);
        case 4: return sizeof(VkFormatProperties2);
        case 5: return sizeof(VkDrmFormatModifierPropertiesEXT);
        case 6: return sizeof(VkDrmFormatModifierPropertiesListEXT);
        case 7: return sizeof(VkBufferMemoryBarrier);
        case 8: return sizeof(VkImageMemoryBarrier);
        case 9: return sizeof(VkImageCreateInfo);
        case 10: return sizeof(VkMemoryAllocateInfo);
        default: return 0;
    }
}
#else
extern "C" size_t pico_vk_abi_size(uint32_t) { return 0; }
#endif
