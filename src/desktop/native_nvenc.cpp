#include "../../steamvr-driver/nvenc_direct.h"
#include <new>

namespace {
using DevicePtr = pico_nvenc::CUdeviceptr;
using Result = pico_nvenc::CUresult;
constexpr const char* kAdaPtx =
#include "shaders/ada_nv12_ptx.inc"
;

// All methods are invoked with the NVENC-owned CUDA context current.
// No CUDA toolkit, NVRTC, or extra context is needed.
struct AdaConverter {
    void* module = nullptr;
    void* kernel = nullptr;
    DevicePtr staging = 0;
    size_t capacity = 0;
    bool attempted = false;
    bool available = false;
    Result (*unload)(void*) = nullptr;
    Result (*free_mem)(DevicePtr) = nullptr;
    Result (*alloc)(DevicePtr*, size_t) = nullptr;
    Result (*upload)(DevicePtr, const void*, size_t) = nullptr;
    Result (*launch)(void*, unsigned, unsigned, unsigned, unsigned, unsigned, unsigned,
                     unsigned, void*, void**, void**) = nullptr;
    Result (*sync)() = nullptr;

    void release() {
        if (staging && free_mem) free_mem(staging);
        if (module && unload) unload(module);
        staging = 0; module = nullptr; kernel = nullptr; capacity = 0; available = false;
    }

    bool init(void* lib, size_t bytes) {
        attempted = true;
        auto get_device = reinterpret_cast<Result (*)(int*)>(::dlsym(lib, "cuCtxGetDevice"));
        auto get_attr = reinterpret_cast<Result (*)(int*, int, int)>(::dlsym(lib, "cuDeviceGetAttribute"));
        auto load = reinterpret_cast<Result (*)(void**, const void*)>(::dlsym(lib, "cuModuleLoadData"));
        auto get_fn = reinterpret_cast<Result (*)(void**, void*, const char*)>(::dlsym(lib, "cuModuleGetFunction"));
        unload = reinterpret_cast<decltype(unload)>(::dlsym(lib, "cuModuleUnload"));
        free_mem = reinterpret_cast<decltype(free_mem)>(::dlsym(lib, "cuMemFree_v2"));
        alloc = reinterpret_cast<decltype(alloc)>(::dlsym(lib, "cuMemAlloc_v2"));
        upload = reinterpret_cast<decltype(upload)>(::dlsym(lib, "cuMemcpyHtoD_v2"));
        launch = reinterpret_cast<decltype(launch)>(::dlsym(lib, "cuLaunchKernel"));
        sync = reinterpret_cast<decltype(sync)>(::dlsym(lib, "cuCtxSynchronize"));
        if (!get_device || !get_attr || !load || !get_fn || !unload || !free_mem ||
            !alloc || !upload || !launch || !sync) return false;
        int device = 0, major = 0, minor = 0;
        // CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MAJOR/MINOR.
        if (get_device(&device) != 0 || get_attr(&major, 75, device) != 0 ||
            get_attr(&minor, 76, device) != 0 || major != 8 || minor != 9) return false;
        if (load(&module, kAdaPtx) != 0 || get_fn(&kernel, module, "pico_ada_rgb_to_nv12") != 0 ||
            alloc(&staging, bytes) != 0) {
            release();
            return false;
        }
        capacity = bytes;
        available = true;
        return true;
    }

    int convert(void* lib, DevicePtr output, uint32_t coded_w, uint32_t h, uint32_t dst_pitch,
                const uint8_t* pixels, size_t len, uint32_t active_w, uint32_t src_pitch,
                uint32_t is_rgb, uint32_t invert_y) {
        if (!pixels || !active_w || !h || h % 2 || active_w % 4 ||
            coded_w % 4 || coded_w < active_w || dst_pitch < coded_w || dst_pitch % 4 ||
            uint64_t(src_pitch) < uint64_t(active_w) * 4 || src_pitch % 16 ||
            coded_w > 8192 || h > 8192 || src_pitch > 65536 ||
            uint64_t(src_pitch) * h > len) return 0;
        const size_t bytes = size_t(src_pitch) * h;
        if (!attempted && !init(lib, bytes)) return 0;
        if (!available || bytes != capacity) return 0;
        // A runtime failure after launch is fatal to this native worker. Do not
        // reuse a potentially corrupted CUDA/Vulkan shared surface.
        if (upload(staging, pixels, bytes) != 0) return -1;
        void* args[] = {&staging, &output, &active_w, &coded_w, &h, &src_pitch,
                        &dst_pitch, &is_rgb, &invert_y};
        const Result launched = launch(kernel, (coded_w + 127) / 128, (h + 7) / 8, 1,
                                       32, 4, 1, 0, nullptr, args, nullptr);
        const Result completed = sync();
        return launched == 0 && completed == 0 ? 1 : -1;
    }
};
} // namespace

struct DesktopEncoder {
    pico_nvenc::DirectStereoNvenc encoder;
    std::vector<uint8_t> au;
    AdaConverter ada;
    ~DesktopEncoder() {
        if (ada.attempted) encoder.WithDesktopCuda([&](void*, DevicePtr, uint32_t, uint32_t, uint32_t) {
            ada.release();
            return 1;
        });
    }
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
// Returns 1 on success, 0 on unsupported device/geometry/JIT and -1 on
// a runtime fault. Caller must already have released Vulkan ownership.
int pico_nvenc_ada_convert(void* ptr, const uint8_t* pixels, size_t len,
                          uint32_t active_w, uint32_t src_pitch, uint32_t is_rgb,
                          uint32_t invert_y) noexcept {
    try {
        auto* d = static_cast<DesktopEncoder*>(ptr);
        return d->encoder.WithDesktopCuda([&](void* lib, DevicePtr dst, uint32_t w, uint32_t h, uint32_t pitch) {
            return d->ada.convert(lib, dst, w, h, pitch, pixels, len, active_w, src_pitch, is_rgb, invert_y);
        });
    } catch (...) { return -1; }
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
