// Encoder inventory only: no surfaces, frames, CLI, or dependency on a running compositor.
// Optional driver libraries stay local to the query; never cache a live session.
#include "../../steamvr-driver/third_party/nvEncodeAPI.h"
#include <algorithm>
#include <array>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <dlfcn.h>
#include <fcntl.h>
#include <filesystem>
#include <fstream>
#include <optional>
#include <string>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <unistd.h>
#include <vector>

#if __has_include(<va/va_drm.h>)
#include <va/va_drm.h>
#define MFX_DEPRECATED_OFF
#if __has_include(<vpl/mfxvideo.h>)
#include <vpl/mfxdispatcher.h>
#include <vpl/mfxvideo.h>
#elif __has_include(<mfx/mfxvideo.h>)
#include <mfx/mfxvideo.h>
#endif
#endif

#if __has_include(<vulkan/vulkan.h>)
#define VK_NO_PROTOTYPES
#include <vulkan/vulkan.h>
#endif

// Opt into Mesa ANV's Vulkan Video encode extensions before main() spawns
// threads or loads the Vulkan ICD (unless explicitly disabled via env = 0).
#if defined(__linux__)
__attribute__((constructor)) static void pico_enable_anv_video_encode() {
    const char *opt = std::getenv("PICO_ANV_VIDEO_ENCODE");
    if (opt && std::strcmp(opt, "0") == 0) return;
    const char *cur = std::getenv("ANV_DEBUG");
    if (!cur || !*cur) {
        setenv("ANV_DEBUG", "video-encode", 1);
        return;
    }
    std::string s(cur);
    size_t pos = 0;
    while (pos <= s.size()) {
        size_t comma = s.find(',', pos);
        std::string tok = (comma == std::string::npos) ? s.substr(pos) : s.substr(pos, comma - pos);
        if (tok == "video-encode") return;
        if (comma == std::string::npos) break;
        pos = comma + 1;
    }
    s.append(",video-encode");
    setenv("ANV_DEBUG", s.c_str(), 1);
}
#endif

namespace {
// Bit order is shared with Format::ALL.
enum : uint32_t { AVC = 1, HEVC = 2, MAIN10 = 4, AV1 = 8 };

struct Library {
    void *handle;
    explicit Library(const char *name) : handle(dlopen(name, RTLD_NOW | RTLD_LOCAL)) {}
    Library(const Library &) = delete;
    ~Library() { if (handle) dlclose(handle); }

    template<typename T> T symbol(const char *name) const {
        return handle ? reinterpret_cast<T>(dlsym(handle, name)) : nullptr;
    }
};
#define LOAD(lib, fn) lib.symbol<decltype(&fn)>(#fn)

#ifdef VA_MAJOR_VERSION
uint32_t va_formats(const Library &va, VADisplay display) {
    const auto max_entries = LOAD(va, vaMaxNumEntrypoints);
    const auto query = LOAD(va, vaQueryConfigEntrypoints);
    const auto attributes = LOAD(va, vaGetConfigAttributes);
    if (!max_entries || !query || !attributes) return 0;
    const int limit = max_entries(display);
    if (limit <= 0 || limit > 1024) return 0;
    std::vector<VAEntrypoint> entries(limit);
    uint32_t found = 0;
    const struct { VAProfile profile; uint32_t format; } profiles[] = {
        {VAProfileH264High, AVC}, {VAProfileH264Main, AVC},
        {VAProfileH264ConstrainedBaseline, AVC},
        {VAProfileHEVCMain, HEVC}, {VAProfileHEVCMain10, MAIN10},
#if VA_CHECK_VERSION(1, 8, 0)
        {VAProfileAV1Profile0, AV1},
#endif
    };
    for (const auto &[profile, format] : profiles) {
        int count = 0;
        if ((found & format) || query(display, profile, entries.data(), &count) != VA_STATUS_SUCCESS
                || count < 1 || count > limit) continue;
        for (int i = 0; i < count; ++i) {
            const auto entry = entries[i];
            if (entry != VAEntrypointEncSlice && entry != VAEntrypointEncSliceLP) continue;
            VAConfigAttrib attr{VAConfigAttribRTFormat, 0};
            const uint32_t required = format == MAIN10 ? VA_RT_FORMAT_YUV420_10 : VA_RT_FORMAT_YUV420;
            if (attributes(display, profile, entry, &attr, 1) == VA_STATUS_SUCCESS
                    && attr.value != VA_ATTRIB_NOT_SUPPORTED && (attr.value & required)) {
                found |= format;
                break;
            }
        }
    }
    return found;
}

#ifdef MFX_VERSION
// Share codec checks across the modern dispatcher and the Media SDK fallback.
uint32_t qsv_session_formats(const Library &vpl, mfxSession session, uint32_t va) {
    const auto query = LOAD(vpl, MFXVideoENCODE_Query);
    if (!query) return 0;
    uint32_t found = 0;
    const struct { uint32_t format; mfxU32 codec; mfxU16 profile; } profiles[] = {
        {AVC, MFX_CODEC_AVC, MFX_PROFILE_AVC_HIGH},
        {HEVC, MFX_CODEC_HEVC, MFX_PROFILE_HEVC_MAIN},
        {MAIN10, MFX_CODEC_HEVC, MFX_PROFILE_HEVC_MAIN10},
#if MFX_VERSION >= 2000
        {AV1, MFX_CODEC_AV1, MFX_PROFILE_AV1_MAIN},
#endif
    };
    for (const auto &[format, codec, profile] : profiles) {
        if (!(va & format)) continue;
        mfxVideoParam in{}, out{};
        in.IOPattern = MFX_IOPATTERN_IN_VIDEO_MEMORY;
        in.mfx.CodecId = out.mfx.CodecId = codec;
        in.mfx.CodecProfile = profile;
        auto &frame = in.mfx.FrameInfo;
        frame.FourCC = format == MAIN10 ? MFX_FOURCC_P010 : MFX_FOURCC_NV12;
        frame.BitDepthLuma = frame.BitDepthChroma = format == MAIN10 ? 10 : 8;
        frame.Shift = format == MAIN10;
        frame.ChromaFormat = MFX_CHROMAFORMAT_YUV420;
        frame.PicStruct = MFX_PICSTRUCT_PROGRESSIVE;
        frame.Width = frame.CropW = 1280;
        frame.Height = frame.CropH = 768;
        frame.FrameRateExtN = 30;
        frame.FrameRateExtD = 1;
        const auto status = query(session, &in, &out);
        const auto &actual = out.mfx.FrameInfo;
        if ((status == MFX_ERR_NONE || status == MFX_WRN_INCOMPATIBLE_VIDEO_PARAM)
                && out.mfx.CodecId == codec && out.mfx.CodecProfile == profile
                && actual.FourCC == frame.FourCC && actual.BitDepthLuma == frame.BitDepthLuma
                && actual.BitDepthChroma == frame.BitDepthChroma
                && actual.ChromaFormat == frame.ChromaFormat)
            found |= format;
    }
    return found;
}

#if MFX_VERSION >= 2000
// The dispatcher must select the physical device before MFXCreateSession.
// A successfully queried session with zero codecs is a definitive answer.
std::optional<uint32_t> qsv_modern(const Library &vpl, VADisplay display,
                                   mfxU32 render_node, uint32_t va) {
    const auto load = LOAD(vpl, MFXLoad);
    const auto unload = LOAD(vpl, MFXUnload);
    const auto config = LOAD(vpl, MFXCreateConfig);
    const auto filter = LOAD(vpl, MFXSetConfigFilterProperty);
    const auto create = LOAD(vpl, MFXCreateSession);
    const auto close = LOAD(vpl, MFXClose);
    const auto bind = LOAD(vpl, MFXVideoCORE_SetHandle);
    if (!load || !unload || !config || !filter || !create || !close || !bind
            || !LOAD(vpl, MFXVideoENCODE_Query)) return std::nullopt;
    const auto loader = load();
    if (!loader) return std::nullopt;
    const auto set = [&](const char *key, mfxU32 value) {
        const auto cfg = config(loader);
        mfxVariant variant{};
        variant.Version.Version = MFX_VARIANT_VERSION;
        variant.Type = MFX_VARIANT_TYPE_U32;
        variant.Data.U32 = value;
        return cfg && filter(cfg, reinterpret_cast<const mfxU8 *>(key), variant) == MFX_ERR_NONE;
    };
    mfxVersion minimum{};
    minimum.Major = 2;
    std::optional<uint32_t> result;
    if (set("mfxImplDescription.Impl", MFX_IMPL_TYPE_HARDWARE)
            && set("mfxImplDescription.AccelerationMode", MFX_ACCEL_MODE_VIA_VAAPI)
            && set("mfxImplDescription.ApiVersion.Version", minimum.Version)
            && set("mfxExtendedDeviceId.DRMRenderNodeNum", render_node)) {
        mfxSession session = nullptr;
        const auto status = create(loader, 0, &session);
        if (status == MFX_ERR_NONE && session) {
            // If an exact implementation exists but cannot use this display, do not retry
            // with HARDWARE_ANY or claim capabilities from a different device.
            result = bind(session, MFX_HANDLE_VA_DISPLAY, display) == MFX_ERR_NONE
                ? qsv_session_formats(vpl, session, va) : 0;
        }
        if (session) close(session);
    }
    unload(loader);
    return result;
}
#endif

uint32_t qsv_legacy(const Library &msdk, VADisplay display, uint32_t va) {
    const auto init = LOAD(msdk, MFXInit);
    const auto close = LOAD(msdk, MFXClose);
    const auto bind = LOAD(msdk, MFXVideoCORE_SetHandle);
    if (!init || !close || !bind) return 0;
    mfxSession session = nullptr;
    mfxVersion version{};
    version.Major = 1;
    version.Minor = 27;
    const auto status = init(MFX_IMPL_HARDWARE_ANY | MFX_IMPL_VIA_VAAPI, &version, &session);
    uint32_t result = 0;
    if (status == MFX_ERR_NONE && session
            && bind(session, MFX_HANDLE_VA_DISPLAY, display) == MFX_ERR_NONE) {
        // AV1 belongs to the modern runtime. Do not infer it via the 1.x path.
        result = qsv_session_formats(msdk, session, va & ~AV1);
    }
    if (session) close(session);
    return result;
}

bool is_only_intel_render_node(unsigned render_node) {
    // Media SDK cannot filter by DRM render-node number. Do not guess on
    // hosts with multiple Intel render nodes.
    std::error_code error;
    std::filesystem::directory_iterator it("/sys/class/drm", error), end;
    bool found = false;
    const auto selected = "renderD" + std::to_string(render_node);
    for (; !error && it != end; it.increment(error)) {
        const auto name = it->path().filename().string();
        if (name.compare(0, 7, "renderD") != 0) continue;
        unsigned vendor = 0;
        if (!(std::ifstream(it->path() / "device/vendor") >> std::hex >> vendor)
                || vendor != 0x8086) continue;
        if (name != selected) return false;
        found = true;
    }
    return !error && found;
}

uint32_t qsv_formats(int fd, VADisplay display, uint32_t va) {
    struct stat st{};
    if (fstat(fd, &st) || !S_ISCHR(st.st_mode) || major(st.st_rdev) != 226
            || minor(st.st_rdev) < 128) return 0;
    const auto render_node = minor(st.st_rdev);
    const Library vpl("libvpl.so.2");
#if MFX_VERSION >= 2000
    if (const auto modern = qsv_modern(vpl, display, render_node, va)) return *modern;
#endif
    if (!is_only_intel_render_node(render_node)) return 0;
    const Library msdk("libmfx.so.1");
    return msdk.handle ? qsv_legacy(msdk, display, va) : qsv_legacy(vpl, display, va);
}
#endif
#endif

bool equal_guid(const GUID &a, const GUID &b) { return std::memcmp(&a, &b, sizeof(a)) == 0; }

uint32_t nv_formats(const NV_ENCODE_API_FUNCTION_LIST &api, void *session) {
    uint32_t n = 0;
    std::array<GUID, 64> codecs{}, profiles{};
    std::array<NV_ENC_BUFFER_FORMAT, 64> inputs{};
    if (!api.nvEncGetEncodeGUIDs || !api.nvEncGetEncodeProfileGUIDs || !api.nvEncGetInputFormats
            || api.nvEncGetEncodeGUIDs(session, codecs.data(), codecs.size(), &n) != NV_ENC_SUCCESS
            || n > codecs.size()) return 0;
    uint32_t found = 0;
    for (uint32_t i = 0; i < n; ++i) {
        const auto codec = codecs[i];
        uint32_t p = 0, f = 0;
        if (api.nvEncGetEncodeProfileGUIDs(session, codec, profiles.data(), profiles.size(), &p) != NV_ENC_SUCCESS
                || api.nvEncGetInputFormats(session, codec, inputs.data(), inputs.size(), &f) != NV_ENC_SUCCESS
                || p > profiles.size() || f > inputs.size()) continue;
        auto has = [&](const GUID &profile, NV_ENC_BUFFER_FORMAT input = NV_ENC_BUFFER_FORMAT_NV12) {
            return std::any_of(profiles.begin(), profiles.begin() + p, [&](auto &g) { return equal_guid(profile, g); })
                && std::find(inputs.begin(), inputs.begin() + f, input) != inputs.begin() + f;
        };
        if (equal_guid(codec, NV_ENC_CODEC_H264_GUID) &&
                (has(NV_ENC_H264_PROFILE_HIGH_GUID) || has(NV_ENC_H264_PROFILE_MAIN_GUID)
                 || has(NV_ENC_H264_PROFILE_BASELINE_GUID))) found |= AVC;
        if (equal_guid(codec, NV_ENC_CODEC_AV1_GUID) && has(NV_ENC_AV1_PROFILE_MAIN_GUID)) found |= AV1;
        if (!equal_guid(codec, NV_ENC_CODEC_HEVC_GUID)) continue;
        if (has(NV_ENC_HEVC_PROFILE_MAIN_GUID)) found |= HEVC;
        NV_ENC_CAPS_PARAM caps{};
        caps.version = NV_ENC_CAPS_PARAM_VER;
        caps.capsToQuery = NV_ENC_CAPS_SUPPORT_10BIT_ENCODE;
        int ten_bit = 0;
        if (has(NV_ENC_HEVC_PROFILE_MAIN10_GUID, NV_ENC_BUFFER_FORMAT_YUV420_10BIT)
                && api.nvEncGetEncodeCaps
                && api.nvEncGetEncodeCaps(session, codec, &caps, &ten_bit) == NV_ENC_SUCCESS
                && ten_bit == 1) found |= MAIN10;
    }
    return found;
}
} // namespace

// Match the CUDA adapter selected by the DRM device's PCI address to
// VkPhysicalDeviceIDProperties::deviceUUID. Never assume ordinal zero.
extern "C" bool pico_cuda_device_uuid(const char *pci_id, uint8_t *out) {
    struct Uuid { char bytes[16]; } uuid{};
    const Library cuda("libcuda.so.1");
    const auto init = cuda.symbol<int (*)(unsigned)>("cuInit");
    const auto device = cuda.symbol<int (*)(int *, const char *)>("cuDeviceGetByPCIBusId");
    const auto get_uuid = cuda.symbol<int (*)(Uuid *, int)>("cuDeviceGetUuid");
    int ordinal = -1;
    if (!init || !device || !get_uuid || init(0) || device(&ordinal, pci_id) ||
        get_uuid(&uuid, ordinal)) return false;
    std::memcpy(out, uuid.bytes, sizeof(uuid.bytes));
    return true;
}

extern "C" uint32_t pico_nvenc_formats(const char *pci_id) {
    const Library cuda("libcuda.so.1"), nv("libnvidia-encode.so.1");
    const auto init = cuda.symbol<int (*)(unsigned)>("cuInit");
    const auto device = cuda.symbol<int (*)(int *, const char *)>("cuDeviceGetByPCIBusId");
    const auto create = cuda.symbol<int (*)(void **, unsigned, int)>("cuCtxCreate_v2");
    const auto destroy = cuda.symbol<int (*)(void *)>("cuCtxDestroy_v2");
    const auto instance = LOAD(nv, NvEncodeAPICreateInstance);
    int ordinal = -1;
    if (!init || !device || !create || !destroy || !instance || init(0) || device(&ordinal, pci_id)) return 0;
    NV_ENCODE_API_FUNCTION_LIST api{};
    api.version = NV_ENCODE_API_FUNCTION_LIST_VER;
    if (instance(&api) != NV_ENC_SUCCESS || !api.nvEncOpenEncodeSessionEx || !api.nvEncDestroyEncoder) return 0;
    void *context = nullptr, *session = nullptr;
    if (create(&context, 0, ordinal)) return 0;
    NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS args{};
    args.version = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER;
    args.apiVersion = NVENCAPI_VERSION;
    args.deviceType = NV_ENC_DEVICE_TYPE_CUDA;
    args.device = context;
    uint32_t result = 0;
    if (api.nvEncOpenEncodeSessionEx(&args, &session) == NV_ENC_SUCCESS && session) {
        result = nv_formats(api, session);
        api.nvEncDestroyEncoder(session);
    }
    destroy(context);
    return result;
}

extern "C" uint32_t pico_va_formats(const char *node, uint32_t *qsv) {
#ifdef VA_MAJOR_VERSION
    const Library va("libva.so.2"), drm("libva-drm.so.2");
    const auto display_for = LOAD(drm, vaGetDisplayDRM);
    const auto init = LOAD(va, vaInitialize);
    const auto terminate = LOAD(va, vaTerminate);
    if (!display_for || !init || !terminate) return 0;
    const int fd = open(node, O_RDWR | O_CLOEXEC);
    if (fd < 0) return 0;
    const VADisplay display = display_for(fd);
    int major = 0, minor = 0;
    uint32_t result = 0;
    if (display && init(display, &major, &minor) == VA_STATUS_SUCCESS) {
        result = va_formats(va, display);
#ifdef MFX_VERSION
        if (qsv && result) *qsv = qsv_formats(fd, display, result);
#endif
        terminate(display);
    }
    close(fd);
    return result;
#else
    return 0;
#endif
}

// Probe Intel oneVPL 2.x (libvpl.so.2 modern dispatcher only, no legacy libmfx).
extern "C" uint32_t pico_vpl_formats(const char *node) {
#if defined(VA_MAJOR_VERSION) && defined(MFX_VERSION) && MFX_VERSION >= 2000
    const Library va("libva.so.2"), drm("libva-drm.so.2"), vpl("libvpl.so.2");
    if (!vpl.handle) return 0;
    const auto display_for = LOAD(drm, vaGetDisplayDRM);
    const auto init = LOAD(va, vaInitialize);
    const auto terminate = LOAD(va, vaTerminate);
    if (!display_for || !init || !terminate) return 0;
    const int fd = open(node, O_RDWR | O_CLOEXEC);
    if (fd < 0) return 0;
    const VADisplay display = display_for(fd);
    int major = 0, minor = 0;
    uint32_t result = 0;
    if (display && init(display, &major, &minor) == VA_STATUS_SUCCESS) {
        const uint32_t va_mask = va_formats(va, display);
        struct stat st{};
        if (va_mask && !fstat(fd, &st) && S_ISCHR(st.st_mode) && major(st.st_rdev) == 226
                && minor(st.st_rdev) >= 128) {
            if (const auto modern = qsv_modern(vpl, display, minor(st.st_rdev), va_mask)) {
                result = *modern & va_mask;
            }
        }
        terminate(display);
    }
    close(fd);
    return result;
#else
    (void)node;
    return 0;
#endif
}

// Software codecs do not have a GPU capability API. Inspect libavcodec's
// registry in-process, not the PATH executable (which may be a different build).
extern "C" uint32_t pico_software_formats() {
    for (const char *name : {"libavcodec.so", "libavcodec.so.63", "libavcodec.so.62",
                             "libavcodec.so.61", "libavcodec.so.60", "libavcodec.so.59", "libavcodec.so.58"}) {
        const Library av(name);
        const auto find = av.symbol<const void *(*)(const char *)>("avcodec_find_encoder_by_name");
        if (!find) continue;
        const auto pixel = av.symbol<int (*)(const char *)>("av_get_pix_fmt");
        const auto config = av.symbol<int (*)(const void *, const void *, int, unsigned, const void **, int *)>(
            "avcodec_get_supported_config");
        const auto supports = [&](const char *encoder, bool ten_bit = false) {
            const auto codec = find(encoder);
            if (!codec) return false;
            // Older libavcodec has no public opaque pixel-format query. Never
            // infer 10-bit support from an 8-bit x265 registration alone.
            if (!config || !pixel) return !ten_bit;
            const int target = pixel(ten_bit ? "yuv420p10le" : "yuv420p");
            const void *formats = nullptr;
            int count = 0;
            // AV_CODEC_CONFIG_PIX_FORMAT = 0; NULL list means unrestricted.
            if (target < 0 || config(nullptr, codec, 0, 0, &formats, &count) < 0) return false;
            const auto *list = static_cast<const int *>(formats);
            return !list || (count > 0 && std::find(list, list + count, target) != list + count);
        };
        return (supports("libx264") ? AVC : 0u) | (supports("libx265") ? HEVC : 0u)
             | (supports("libx265", true) ? MAIN10 : 0u) | (supports("libaom-av1") ? AV1 : 0u);
    }
    return 0;
}

extern "C" uint32_t pico_svt_av1_formats() {
    for (const char *name : {"libavcodec.so", "libavcodec.so.63", "libavcodec.so.62",
                             "libavcodec.so.61", "libavcodec.so.60", "libavcodec.so.59", "libavcodec.so.58"}) {
        const Library av(name);
        const auto find = av.symbol<const void *(*)(const char *)>("avcodec_find_encoder_by_name");
        if (!find) continue;
        return find("libsvtav1") ? AV1 : 0u;
    }
    return 0;
}

// Probe libSvtHevcEnc.so.1 symbols ONLY (never call EbInitEncoder here, since
// initializing SVT-HEVC allocates ~2.3-3.3 GB RAM and ~96 worker threads).
extern "C" uint32_t pico_svt_hevc_formats() {
    const Library svt("libSvtHevcEnc.so.1");
    if (!svt.handle) return 0;
    const bool ok =
        svt.symbol<void *>("EbInitHandle") &&
        svt.symbol<void *>("EbH265EncSetParameter") &&
        svt.symbol<void *>("EbInitEncoder") &&
        svt.symbol<void *>("EbH265EncSendPicture") &&
        svt.symbol<void *>("EbH265GetPacket") &&
        svt.symbol<void *>("EbH265ReleaseOutBuffer") &&
        svt.symbol<void *>("EbDeinitEncoder") &&
        svt.symbol<void *>("EbDeinitHandle");
    return ok ? (HEVC | MAIN10) : 0u;
}

extern "C" uint32_t pico_vulkan_formats(const char *pci_id, char *uuid_out, size_t uuid_cap) {
#if __has_include(<vulkan/vulkan.h>) && defined(VK_KHR_VIDEO_ENCODE_QUEUE_EXTENSION_NAME)
    if (!pci_id || !*pci_id) return 0;
    uint32_t av_mask = 0;
    for (const char *name : {"libavcodec.so", "libavcodec.so.63", "libavcodec.so.62",
                             "libavcodec.so.61", "libavcodec.so.60", "libavcodec.so.59", "libavcodec.so.58"}) {
        const Library av(name);
        const auto find = av.symbol<const void *(*)(const char *)>("avcodec_find_encoder_by_name");
        if (!find) continue;
        if (find("h264_vulkan")) av_mask |= AVC;
        if (find("hevc_vulkan")) av_mask |= HEVC | MAIN10;
        if (find("av1_vulkan")) av_mask |= AV1;
        break;
    }
    if (!av_mask) return 0;

    const Library vk("libvulkan.so.1");
    const auto gipa = vk.symbol<PFN_vkGetInstanceProcAddr>("vkGetInstanceProcAddr");
    if (!gipa) return 0;
    const auto create_inst = reinterpret_cast<PFN_vkCreateInstance>(gipa(VK_NULL_HANDLE, "vkCreateInstance"));
    if (!create_inst) return 0;

    VkApplicationInfo app{};
    app.sType = VK_STRUCTURE_TYPE_APPLICATION_INFO;
    app.apiVersion = VK_API_VERSION_1_3;
    VkInstanceCreateInfo ci{};
    ci.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO;
    ci.pApplicationInfo = &app;
    VkInstance instance = VK_NULL_HANDLE;
    if (create_inst(&ci, nullptr, &instance) != VK_SUCCESS || !instance) return 0;

    const auto destroy_inst = reinterpret_cast<PFN_vkDestroyInstance>(gipa(instance, "vkDestroyInstance"));
    const auto enum_devs = reinterpret_cast<PFN_vkEnumeratePhysicalDevices>(gipa(instance, "vkEnumeratePhysicalDevices"));
    const auto get_props2 = reinterpret_cast<PFN_vkGetPhysicalDeviceProperties2>(gipa(instance, "vkGetPhysicalDeviceProperties2"));
    const auto enum_ext = reinterpret_cast<PFN_vkEnumerateDeviceExtensionProperties>(gipa(instance, "vkEnumerateDeviceExtensionProperties"));
    const auto get_vcap = reinterpret_cast<PFN_vkGetPhysicalDeviceVideoCapabilitiesKHR>(gipa(instance, "vkGetPhysicalDeviceVideoCapabilitiesKHR"));

    uint32_t result = 0;
    uint32_t dev_count = 0;
    if (enum_devs && get_props2 && enum_ext &&
        enum_devs(instance, &dev_count, nullptr) == VK_SUCCESS && dev_count > 0 && dev_count <= 32) {
        std::vector<VkPhysicalDevice> devs(dev_count);
        if (enum_devs(instance, &dev_count, devs.data()) == VK_SUCCESS) {
            for (VkPhysicalDevice dev : devs) {
                VkPhysicalDevicePCIBusInfoPropertiesEXT pci{};
                pci.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PCI_BUS_INFO_PROPERTIES_EXT;
                VkPhysicalDeviceIDProperties idp{};
                idp.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES;
                idp.pNext = &pci;
                VkPhysicalDeviceProperties2 p2{};
                p2.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2;
                p2.pNext = &idp;
                get_props2(dev, &p2);
                char addr[32]{};
                std::snprintf(addr, sizeof(addr), "%04x:%02x:%02x.%x",
                              pci.pciDomain, pci.pciBus, pci.pciDevice, pci.pciFunction);
                if (std::strcmp(addr, pci_id) != 0) continue;

                uint32_t ext_count = 0;
                if (enum_ext(dev, nullptr, &ext_count, nullptr) != VK_SUCCESS || ext_count == 0) break;
                std::vector<VkExtensionProperties> exts(ext_count);
                if (enum_ext(dev, nullptr, &ext_count, exts.data()) != VK_SUCCESS) break;
                const auto has_ext = [&](const char *name) {
                    return std::any_of(exts.begin(), exts.end(), [&](const VkExtensionProperties &e) {
                        return std::strcmp(e.extensionName, name) == 0;
                    });
                };
                if (!has_ext(VK_KHR_VIDEO_QUEUE_EXTENSION_NAME) ||
                    !has_ext(VK_KHR_VIDEO_ENCODE_QUEUE_EXTENSION_NAME)) {
                    break;
                }
                if ((av_mask & AVC) && has_ext(VK_KHR_VIDEO_ENCODE_H264_EXTENSION_NAME)) {
                    result |= AVC;
                }
                if ((av_mask & HEVC) && has_ext(VK_KHR_VIDEO_ENCODE_H265_EXTENSION_NAME)) {
                    result |= HEVC;
                    if (get_vcap) {
                        VkVideoEncodeH265ProfileInfoKHR h265_prof{};
                        h265_prof.sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H265_PROFILE_INFO_KHR;
                        h265_prof.stdProfileIdc = STD_VIDEO_H265_PROFILE_IDC_MAIN_10;
                        VkVideoProfileInfoKHR prof{};
                        prof.sType = VK_STRUCTURE_TYPE_VIDEO_PROFILE_INFO_KHR;
                        prof.pNext = &h265_prof;
                        prof.videoCodecOperation = VK_VIDEO_CODEC_OPERATION_ENCODE_H265_BIT_KHR;
                        prof.chromaSubsampling = VK_VIDEO_CHROMA_SUBSAMPLING_420_BIT_KHR;
                        prof.lumaBitDepth = VK_VIDEO_COMPONENT_BIT_DEPTH_10_BIT_KHR;
                        prof.chromaBitDepth = VK_VIDEO_COMPONENT_BIT_DEPTH_10_BIT_KHR;
                        VkVideoEncodeH265CapabilitiesKHR h265_cap{};
                        h265_cap.sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H265_CAPABILITIES_KHR;
                        VkVideoEncodeCapabilitiesKHR enc_cap{};
                        enc_cap.sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_CAPABILITIES_KHR;
                        enc_cap.pNext = &h265_cap;
                        VkVideoCapabilitiesKHR vcap{};
                        vcap.sType = VK_STRUCTURE_TYPE_VIDEO_CAPABILITIES_KHR;
                        vcap.pNext = &enc_cap;
                        if (get_vcap(dev, &prof, &vcap) == VK_SUCCESS) {
                            result |= MAIN10;
                        }
                    }
                }
#ifdef VK_KHR_VIDEO_ENCODE_AV1_EXTENSION_NAME
                if ((av_mask & AV1) && has_ext(VK_KHR_VIDEO_ENCODE_AV1_EXTENSION_NAME)) {
                    result |= AV1;
                }
#endif
                if (result && uuid_out && uuid_cap >= 37) {
                    const uint8_t *u = idp.deviceUUID;
                    std::snprintf(uuid_out, uuid_cap,
                                  "%02x%02x%02x%02x-%02x%02x-%02x%02x-%02x%02x-%02x%02x%02x%02x%02x%02x",
                                  u[0], u[1], u[2], u[3], u[4], u[5], u[6], u[7],
                                  u[8], u[9], u[10], u[11], u[12], u[13], u[14], u[15]);
                }
                break;
            }
        }
    }
    if (destroy_inst) destroy_inst(instance, nullptr);
    return result;
#else
    (void)pci_id; (void)uuid_out; (void)uuid_cap;
    return 0;
#endif
}
