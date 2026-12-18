// Strict, opt-in VK_KHR_video_encode_h264 backend. No vendor codec SDK.
// The Rust worker owns a private Vulkan device and its compute output.
// We borrow both for the lifetime of an encoder, on that same thread.
#include <algorithm>
#include <array>
#include <cstdint>
#include <chrono>
#include <thread>
#include <cstdio>
#include <cstring>
#include <memory>
#include <numeric>
#include <stdexcept>
#include <string>
#include <vector>
#include <vulkan/vulkan.h>

namespace {
constexpr auto kCodec = VK_VIDEO_CODEC_OPERATION_ENCODE_H264_BIT_KHR;
constexpr auto kFormat = VK_FORMAT_G8_B8R8_2PLANE_420_UNORM;
constexpr auto kProfile = STD_VIDEO_H264_PROFILE_IDC_HIGH;
constexpr uint32_t kFeedback = VK_VIDEO_ENCODE_FEEDBACK_BITSTREAM_BUFFER_OFFSET_BIT_KHR |
                               VK_VIDEO_ENCODE_FEEDBACK_BITSTREAM_BYTES_WRITTEN_BIT_KHR;
constexpr auto kVideo = VK_PIPELINE_STAGE_2_VIDEO_ENCODE_BIT_KHR;
constexpr auto kWrite = VK_ACCESS_2_VIDEO_ENCODE_WRITE_BIT_KHR;
constexpr auto kRead = VK_ACCESS_2_VIDEO_ENCODE_READ_BIT_KHR;
constexpr bool valid_span(uint32_t offset, uint32_t size, VkDeviceSize capacity) {
    return size && uint64_t(offset) + size <= capacity;
}
static_assert(valid_span(0, 16, 16) && valid_span(12, 4, 16) && !valid_span(12, 5, 16) &&
              !valid_span(0, 0, 16) && !valid_span(UINT32_MAX, 1, 16));

void require(bool valid, const char *message) {
    if (!valid)
        throw std::runtime_error(message);
}
void check(VkResult status, const char *what) {
    if (status != VK_SUCCESS)
        throw std::runtime_error(std::string(what) + ": " + std::to_string(status));
}
#define VK_TRY(call) check((call), #call)

// One second per GOP, as advertised by the desktop session. Count the
// current picture in VkVideoEncodeH264GopRemainingFrameInfoKHR. A forced
// IDR (e.g. dropped transport packet) starts a new, full-length GOP.
struct GopPicture {
    uint32_t number;
    uint32_t remaining_p;
    constexpr bool idr() const { return number == 0; }
};

constexpr GopPicture picture_for(uint32_t period, uint32_t next, bool force) {
    if (force || next == 0 || next >= period)
        return {0, period - 1};
    return {next, period - next};
}

constexpr bool check_gop(uint32_t period) {
    uint32_t next = 0;
    for (uint32_t i = 0; i <= 2 * period + 7; ++i) {
        const auto pic = picture_for(period, next, i == period + 7);
        if (pic.idr() != (i == 0 || i == period || i == period + 7 || i == 2 * period + 7))
            return false;
        if (pic.number + pic.remaining_p + uint32_t(pic.idr()) != period)
            return false;
        next = pic.number + 1;
    }
    return true;
}
static_assert(check_gop(60) && check_gop(90) && check_gop(120) && check_gop(165) && check_gop(240));

uint32_t align_up(uint32_t n, uint32_t granularity) {
    require(granularity && granularity <= 65536, "unexpected alignment");
    return (n + granularity - 1) / granularity * granularity;
}

// Allocate enough source texels for both the implementation's picture
// access and encode-input granularity, including the AVC macroblock edge.
// Keep codedExtent/SPS based on the *visible* dimensions.
uint32_t input_alignment(uint32_t access, uint32_t encode) {
    require(access && access <= 65536 && encode && encode <= 65536, "invalid video granularity");
    const auto combined = std::lcm(std::lcm(uint64_t(access), uint64_t(encode)), uint64_t(16));
    require(combined <= 65536, "unsupported combined video granularity");
    return static_cast<uint32_t>(combined);
}

struct SourcePadding {
    std::array<VkBufferImageCopy, 4> regions{};
    uint32_t count{};
    VkDeviceSize luma_bytes{}, total_bytes{};
};

constexpr SourcePadding source_padding(VkExtent2D visible, VkExtent2D input) {
    SourcePadding plan{};
    // Only copy nonoverlapping right/bottom strips. Reuse the same constant
    // bytes for both strips within a plane; the active picture is untouched.
    for (uint32_t plane = 0; plane != 2; ++plane) {
        const uint32_t divisor = 1 + plane;
        const VkImageAspectFlags aspect =
            plane ? VK_IMAGE_ASPECT_PLANE_1_BIT : VK_IMAGE_ASPECT_PLANE_0_BIT;
        const VkExtent2D v{visible.width / divisor, visible.height / divisor};
        const VkExtent2D a{input.width / divisor, input.height / divisor};
        const VkDeviceSize offset = plan.total_bytes;
        VkDeviceSize bytes = 0;
        const auto add = [&](uint32_t x, uint32_t y, uint32_t w, uint32_t h) {
            if (!w || !h)
                return;
            auto &region = plan.regions[plan.count++];
            region.bufferOffset = offset;
            region.imageSubresource = {aspect, 0, 0, 1};
            region.imageOffset = {static_cast<int32_t>(x), static_cast<int32_t>(y), 0};
            region.imageExtent = {w, h, 1};
            bytes = std::max(bytes, VkDeviceSize(w) * h * divisor);
        };
        add(v.width, 0, a.width - v.width, v.height);
        add(0, v.height, a.width, a.height - v.height);
        // Four-byte buffer offsets also satisfy transfer-only queue rules.
        plan.total_bytes += (bytes + 3) & ~VkDeviceSize(3);
        if (!plane)
            plan.luma_bytes = plan.total_bytes;
    }
    return plan;
}

constexpr auto kSmokePadding = source_padding({640, 358}, {640, 368});
static_assert(kSmokePadding.count == 2 && kSmokePadding.luma_bytes == 6400 &&
              kSmokePadding.total_bytes == 9600 &&
              kSmokePadding.regions[0].imageOffset.y == 358 &&
              kSmokePadding.regions[1].imageOffset.y == 179 &&
              kSmokePadding.regions[1].bufferOffset == 6400);
constexpr auto kCornerPadding = source_padding({638, 358}, {640, 368});
static_assert(kCornerPadding.count == 4 && kCornerPadding.regions[0].imageExtent.width == 2 &&
              kCornerPadding.regions[0].imageExtent.height == 358 &&
              kCornerPadding.regions[2].imageOffset.x == 319 &&
              kCornerPadding.regions[2].imageExtent.width == 1 &&
              kCornerPadding.total_bytes == 9600);
static_assert(source_padding({640, 368}, {640, 368}).total_bytes == 0);

// H.264 Annex A, progressive High profile. Don't advertise an insufficient
// level for a high-refresh desktop. Avoid unnecessarily high level signaling.
StdVideoH264LevelIdc level_for(uint32_t width, uint32_t height, uint32_t fps, uint32_t kbps) {
    struct Level {
        StdVideoH264LevelIdc id;
        uint32_t mbs, rate, max_kbps;
    };
    constexpr Level levels[] = {
        {STD_VIDEO_H264_LEVEL_IDC_4_0, 8192, 245760, 25000},
        {STD_VIDEO_H264_LEVEL_IDC_4_1, 8192, 245760, 62500},
        {STD_VIDEO_H264_LEVEL_IDC_4_2, 8704, 522240, 62500},
        {STD_VIDEO_H264_LEVEL_IDC_5_0, 22080, 589824, 168750},
        {STD_VIDEO_H264_LEVEL_IDC_5_1, 36864, 983040, 300000},
        {STD_VIDEO_H264_LEVEL_IDC_5_2, 36864, 2073600, 300000},
        {STD_VIDEO_H264_LEVEL_IDC_6_0, 139264, 4177920, 300000},
        {STD_VIDEO_H264_LEVEL_IDC_6_1, 139264, 8355840, 600000},
        {STD_VIDEO_H264_LEVEL_IDC_6_2, 139264, 16711680, 1000000},
    };
    const uint64_t w = (width + 15) / 16, h = (height + 15) / 16;
    for (const auto &l : levels) {
        if (w * h <= l.mbs && w * w <= l.mbs * 8 && h * h <= l.mbs * 8 && w * h * fps <= l.rate &&
            kbps <= l.max_kbps)
            return l.id;
    }
    throw std::runtime_error("unsupported H.264 level");
}

struct Handles {
    VkInstance instance;
    VkPhysicalDevice phys;
    VkDevice device;
    uint32_t compute_family, encode_family;
    uint64_t buffer;
    uint32_t pitch;
};

struct Surface {
    VkImage image{};
    VkImageView view{};
    VkDeviceMemory memory{};
};

struct Commands {
    VkCommandPool pool{};
    VkCommandBuffer cmd{};
    VkQueue queue{};
    void init(VkDevice d, uint32_t family) {
        vkGetDeviceQueue(d, family, 0, &queue);
        VkCommandPoolCreateInfo create{VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO};
        create.flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT;
        create.queueFamilyIndex = family;
        VK_TRY(vkCreateCommandPool(d, &create, nullptr, &pool));
        VkCommandBufferAllocateInfo alloc{VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO};
        alloc.commandPool = pool;
        alloc.level = VK_COMMAND_BUFFER_LEVEL_PRIMARY;
        alloc.commandBufferCount = 1;
        VK_TRY(vkAllocateCommandBuffers(d, &alloc, &cmd));
    }
    void begin() const {
        VK_TRY(vkResetCommandBuffer(cmd, 0));
        VkCommandBufferBeginInfo one{VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO};
        one.flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT;
        VK_TRY(vkBeginCommandBuffer(cmd, &one));
    }
};

struct Encoder {
    Handles h{};
    VkDevice d{};
    VkPhysicalDeviceMemoryProperties mem{};
    VkVideoEncodeH264ProfileInfoKHR avc{VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_PROFILE_INFO_KHR};
    VkVideoProfileInfoKHR profile{VK_STRUCTURE_TYPE_VIDEO_PROFILE_INFO_KHR};
    VkVideoProfileListInfoKHR profiles{VK_STRUCTURE_TYPE_VIDEO_PROFILE_LIST_INFO_KHR};
    VkVideoEncodeH264CapabilitiesKHR hcaps{VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_CAPABILITIES_KHR};
    VkVideoEncodeCapabilitiesKHR ecaps{VK_STRUCTURE_TYPE_VIDEO_ENCODE_CAPABILITIES_KHR};
    VkVideoCapabilitiesKHR caps{VK_STRUCTURE_TYPE_VIDEO_CAPABILITIES_KHR};
    VkVideoSessionKHR session{};
    VkVideoSessionParametersKHR params{};
    VkQueryPool feedback{};
    VkBuffer dst{};
    VkDeviceMemory dst_memory{};
    VkBuffer padding{};
    VkDeviceMemory padding_memory{};
    SourcePadding padding_plan{};
    VkDeviceSize dst_bytes{};
    void *mapped{};
    std::vector<VkDeviceMemory> bindings;
    std::vector<uint8_t> headers;
    Surface source, dpb;
    Commands copy, video;
    VkFence fences[2]{}; // copy, encode
    uint32_t submitted = 0;
    VkSemaphore ready{};
    VkExtent2D visible{}, extent{}, input_extent{};
    uint32_t next_frame{};
    uint16_t idr_id{};
    bool first = true;
    StdVideoEncodeH264ReferenceInfo last{};
    uint32_t previous_slot = 1;
    VkVideoEncodeRateControlLayerInfoKHR layer{VK_STRUCTURE_TYPE_VIDEO_ENCODE_RATE_CONTROL_LAYER_INFO_KHR};
    VkVideoEncodeRateControlInfoKHR rate{VK_STRUCTURE_TYPE_VIDEO_ENCODE_RATE_CONTROL_INFO_KHR};
    VkVideoEncodeH264RateControlInfoKHR avc_rate{VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_RATE_CONTROL_INFO_KHR};
    PFN_vkGetPhysicalDeviceVideoCapabilitiesKHR capabilities{};
    PFN_vkGetPhysicalDeviceVideoFormatPropertiesKHR formats{};
    PFN_vkCreateVideoSessionKHR create_session{};
    PFN_vkDestroyVideoSessionKHR destroy_session{};
    PFN_vkGetVideoSessionMemoryRequirementsKHR requirements{};
    PFN_vkBindVideoSessionMemoryKHR bind_memory{};
    PFN_vkCreateVideoSessionParametersKHR create_parameters{};
    PFN_vkDestroyVideoSessionParametersKHR destroy_parameters{};
    PFN_vkGetEncodedVideoSessionParametersKHR get_parameters{};
    PFN_vkCmdPipelineBarrier2KHR barrier{};
    PFN_vkCmdBeginVideoCodingKHR begin_coding{};
    PFN_vkCmdEndVideoCodingKHR end_coding{};
    PFN_vkCmdControlVideoCodingKHR control{};
    PFN_vkCmdEncodeVideoKHR encode_video{};

    ~Encoder() {
        if (!d)
            return;
        // The session has already detached on timeout. Its bounded worker
        // retains all objects, including the borrowed compute buffer. A failed
        // second submission leaves only the copy fence valid to wait on.
        while (submitted) {
            auto rc = vkWaitForFences(d, submitted, fences, VK_TRUE, 100000000ull);
            if (rc == VK_SUCCESS || rc == VK_ERROR_DEVICE_LOST)
                submitted = 0;
            else if (rc != VK_TIMEOUT)
                std::this_thread::sleep_for(std::chrono::milliseconds(100));
        }
        vkDestroyCommandPool(d, video.pool, nullptr);
        vkDestroyCommandPool(d, copy.pool, nullptr);
        for (auto f : fences)
            vkDestroyFence(d, f, nullptr);
        vkDestroySemaphore(d, ready, nullptr);
        vkDestroyQueryPool(d, feedback, nullptr);
        if (mapped)
            vkUnmapMemory(d, dst_memory);
        vkDestroyBuffer(d, dst, nullptr);
        vkFreeMemory(d, dst_memory, nullptr);
        vkDestroyBuffer(d, padding, nullptr);
        vkFreeMemory(d, padding_memory, nullptr);
        for (Surface *s : {&dpb, &source}) {
            vkDestroyImageView(d, s->view, nullptr);
            vkDestroyImage(d, s->image, nullptr);
            vkFreeMemory(d, s->memory, nullptr);
        }
        if (params)
            destroy_parameters(d, params, nullptr);
        if (session)
            destroy_session(d, session, nullptr);
        for (auto m : bindings)
            vkFreeMemory(d, m, nullptr);
    }

    void load() {
#define PROC(field, name, loader, owner)                                                                   \
    field = reinterpret_cast<PFN_##name>(loader(owner, #name));                                            \
    require(field != nullptr, "missing " #name)
        PROC(capabilities, vkGetPhysicalDeviceVideoCapabilitiesKHR, vkGetInstanceProcAddr, h.instance);
        PROC(formats, vkGetPhysicalDeviceVideoFormatPropertiesKHR, vkGetInstanceProcAddr, h.instance);
#define DEVICE(field, name) PROC(field, name, vkGetDeviceProcAddr, d)
        DEVICE(create_session, vkCreateVideoSessionKHR);
        DEVICE(destroy_session, vkDestroyVideoSessionKHR);
        DEVICE(requirements, vkGetVideoSessionMemoryRequirementsKHR);
        DEVICE(bind_memory, vkBindVideoSessionMemoryKHR);
        DEVICE(create_parameters, vkCreateVideoSessionParametersKHR);
        DEVICE(destroy_parameters, vkDestroyVideoSessionParametersKHR);
        DEVICE(get_parameters, vkGetEncodedVideoSessionParametersKHR);
        DEVICE(barrier, vkCmdPipelineBarrier2KHR);
        DEVICE(begin_coding, vkCmdBeginVideoCodingKHR);
        DEVICE(end_coding, vkCmdEndVideoCodingKHR);
        DEVICE(control, vkCmdControlVideoCodingKHR);
        DEVICE(encode_video, vkCmdEncodeVideoKHR);
#undef DEVICE
#undef PROC
    }

    VkDeviceMemory allocate(const VkMemoryRequirements &req, VkMemoryPropertyFlags flags,
                            const VkMemoryDedicatedAllocateInfo *dedicated = nullptr) {
        for (uint32_t i = 0; i < mem.memoryTypeCount; ++i) {
            if (!(req.memoryTypeBits & (1u << i)) || (mem.memoryTypes[i].propertyFlags & flags) != flags)
                continue;
            VkMemoryAllocateInfo ai{VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, dedicated};
            ai.memoryTypeIndex = i;
            ai.allocationSize = req.size;
            VkDeviceMemory memory{};
            VK_TRY(vkAllocateMemory(d, &ai, nullptr, &memory));
            return memory;
        }
        throw std::runtime_error("no compatible Vulkan Video memory type");
    }

    void picture(Surface &surface, bool is_source) {
        const VkImageUsageFlags usage =
            is_source ? VK_IMAGE_USAGE_VIDEO_ENCODE_SRC_BIT_KHR | VK_IMAGE_USAGE_TRANSFER_DST_BIT
                      : VK_IMAGE_USAGE_VIDEO_ENCODE_DPB_BIT_KHR;
        VkPhysicalDeviceVideoFormatInfoKHR fi{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VIDEO_FORMAT_INFO_KHR,
                                              &profiles};
        fi.imageUsage = usage;
        uint32_t count = 0;
        VK_TRY(formats(h.phys, &fi, &count, nullptr));
        require(count > 0, "no Vulkan Video picture formats");
        std::vector<VkVideoFormatPropertiesKHR> supported(count,
                                                          {VK_STRUCTURE_TYPE_VIDEO_FORMAT_PROPERTIES_KHR});
        VK_TRY(formats(h.phys, &fi, &count, supported.data()));
        auto it = std::find_if(supported.begin(), supported.end(), [usage](const auto &f) {
            return f.format == kFormat && f.imageType == VK_IMAGE_TYPE_2D &&
                   f.imageTiling == VK_IMAGE_TILING_OPTIMAL && (f.imageUsageFlags & usage) == usage;
        });
        require(it != supported.end(), is_source ? "no NV12 transfer-destination encode source"
                                                 : "no compatible NV12 reference format");
        const uint32_t families[] = {h.compute_family, h.encode_family};
        VkImageCreateInfo ci{VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO, &profiles};
        ci.imageType = VK_IMAGE_TYPE_2D;
        ci.format = kFormat;
        const auto image_extent = is_source ? input_extent : extent;
        ci.extent = {image_extent.width, image_extent.height, 1};
        ci.mipLevels = 1;
        ci.arrayLayers = is_source ? 1 : 2;
        ci.samples = VK_SAMPLE_COUNT_1_BIT;
        ci.tiling = VK_IMAGE_TILING_OPTIMAL;
        ci.usage = usage;
        if (is_source && families[0] != families[1]) {
            ci.sharingMode = VK_SHARING_MODE_CONCURRENT;
            ci.queueFamilyIndexCount = 2;
            ci.pQueueFamilyIndices = families;
        }
        VK_TRY(vkCreateImage(d, &ci, nullptr, &surface.image));
        VkMemoryRequirements req{};
        vkGetImageMemoryRequirements(d, surface.image, &req);
        VkMemoryDedicatedAllocateInfo ded{VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO};
        ded.image = surface.image;
        surface.memory = allocate(req, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT, &ded);
        VK_TRY(vkBindImageMemory(d, surface.image, surface.memory, 0));
        VkImageViewCreateInfo view{VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO};
        view.image = surface.image;
        view.viewType = is_source ? VK_IMAGE_VIEW_TYPE_2D : VK_IMAGE_VIEW_TYPE_2D_ARRAY;
        view.format = kFormat;
        view.components = it->componentMapping;
        view.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, ci.arrayLayers};
        VK_TRY(vkCreateImageView(d, &view, nullptr, &surface.view));
    }

    void prepare_padding() {
        padding_plan = source_padding(visible, input_extent);
        if (!padding_plan.count)
            return;
        VkBufferCreateInfo buffer{VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO};
        buffer.size = padding_plan.total_bytes;
        buffer.usage = VK_BUFFER_USAGE_TRANSFER_SRC_BIT;
        VK_TRY(vkCreateBuffer(d, &buffer, nullptr, &padding));
        VkMemoryRequirements req{};
        vkGetBufferMemoryRequirements(d, padding, &req);
        padding_memory =
            allocate(req, VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT);
        VK_TRY(vkBindBufferMemory(d, padding, padding_memory, 0));
        void *mapped_padding = nullptr;
        VK_TRY(vkMapMemory(d, padding_memory, 0, buffer.size, 0, &mapped_padding));
        // Limited-range BT.709 black: the same neutral chroma byte for Cb/Cr.
        std::memset(mapped_padding, 16, padding_plan.luma_bytes);
        std::memset(static_cast<uint8_t *>(mapped_padding) + padding_plan.luma_bytes, 128,
                    padding_plan.total_bytes - padding_plan.luma_bytes);
        vkUnmapMemory(d, padding_memory);
    }

    void init(Handles handles, uint32_t width, uint32_t height, uint32_t fps, uint32_t kbps) {
        h = handles;
        d = handles.device;
        require(width && height && !(width % 2 || height % 2) && width <= 16384 && height <= 16384 &&
                    h.pitch >= width && h.pitch % 2 == 0 &&
                    // 8-bit frame_num and 9-bit POC LSB, incremented by two.
                    fps && fps <= 256 && kbps && kbps <= 1000000,
                "invalid stream geometry or rate");
        load();
        vkGetPhysicalDeviceMemoryProperties(h.phys, &mem);
        avc.stdProfileIdc = kProfile;
        profile.pNext = &avc;
        profile.videoCodecOperation = kCodec;
        profile.chromaSubsampling = VK_VIDEO_CHROMA_SUBSAMPLING_420_BIT_KHR;
        profile.lumaBitDepth = profile.chromaBitDepth = VK_VIDEO_COMPONENT_BIT_DEPTH_8_BIT_KHR;
        profiles.profileCount = 1;
        profiles.pProfiles = &profile;
        caps.pNext = &ecaps;
        ecaps.pNext = &hcaps;
        VK_TRY(capabilities(h.phys, &profile, &caps));
        const auto level = level_for(width, height, fps, kbps);
        require(caps.maxDpbSlots >= 2 && caps.maxActiveReferencePictures &&
                    hcaps.maxPPictureL0ReferenceCount && hcaps.maxSliceCount,
                "H.264 High single-reference IP mode not supported");
        require(level <= hcaps.maxLevelIdc,
                "requested H.264 level exceeds GPU limit; reduce dimensions, fps or bitrate");
        require((ecaps.supportedEncodeFeedbackFlags & kFeedback) == kFeedback, "missing encode feedback");
        require((ecaps.rateControlModes & VK_VIDEO_ENCODE_RATE_CONTROL_MODE_CBR_BIT_KHR) &&
                    ecaps.maxRateControlLayers, "H.264 CBR unavailable");
        if (ecaps.maxBitrate < kbps * 1000)
            throw std::runtime_error("CBR " + std::to_string(kbps) + " kbps exceeds GPU limit " +
                                     std::to_string(ecaps.maxBitrate / 1000) + " kbps");
        visible = {width, height};
        extent = {align_up(width, caps.pictureAccessGranularity.width),
                  align_up(height, caps.pictureAccessGranularity.height)};
        input_extent = {align_up(width, input_alignment(caps.pictureAccessGranularity.width,
                                                        ecaps.encodeInputPictureGranularity.width)),
                        align_up(height, input_alignment(caps.pictureAccessGranularity.height,
                                                         ecaps.encodeInputPictureGranularity.height))};
        require(width >= caps.minCodedExtent.width && height >= caps.minCodedExtent.height &&
                    input_extent.width <= caps.maxCodedExtent.width &&
                    input_extent.height <= caps.maxCodedExtent.height,
                "visible or aligned source extent outside encoder limits");
        layer.averageBitrate = layer.maxBitrate = kbps * 1000;
        layer.frameRateNumerator = fps;
        layer.frameRateDenominator = 1;
        rate.rateControlMode = VK_VIDEO_ENCODE_RATE_CONTROL_MODE_CBR_BIT_KHR;
        // Supply nominal one-second cadence (rather than driver defaults).
        // Do not claim REGULAR_GOP: a forced recovery IDR can shorten it.
        avc_rate.gopFrameCount = avc_rate.idrPeriod = fps;
        avc_rate.temporalLayerCount = 1;
        rate.pNext = &avc_rate;
        rate.layerCount = 1;
        rate.pLayers = &layer;
        rate.virtualBufferSizeInMs = 100;
        rate.initialVirtualBufferSizeInMs = 50;
        VkExtensionProperties std_version{VK_STD_VULKAN_VIDEO_CODEC_H264_ENCODE_EXTENSION_NAME,
                                          VK_STD_VULKAN_VIDEO_CODEC_H264_ENCODE_SPEC_VERSION};
        // VUID-VkVideoSessionCreateInfoKHR-pStdHeaderVersion-07190/07191.
        require(std::strncmp(std_version.extensionName, caps.stdHeaderVersion.extensionName,
                             VK_MAX_EXTENSION_NAME_SIZE) == 0 &&
                    std_version.specVersion <= caps.stdHeaderVersion.specVersion,
                "incompatible driver H.264 standard header name/version");
        VkVideoSessionCreateInfoKHR ci{VK_STRUCTURE_TYPE_VIDEO_SESSION_CREATE_INFO_KHR};
        ci.queueFamilyIndex = h.encode_family;
        ci.pVideoProfile = &profile;
        ci.pictureFormat = ci.referencePictureFormat = kFormat;
        ci.maxCodedExtent = extent;
        ci.maxDpbSlots = 2;
        ci.maxActiveReferencePictures = 1;
        ci.pStdHeaderVersion = &std_version;
        VK_TRY(create_session(d, &ci, nullptr, &session));
        uint32_t count = 0;
        VK_TRY(requirements(d, session, &count, nullptr));
        std::vector<VkVideoSessionMemoryRequirementsKHR> req(
            count, {VK_STRUCTURE_TYPE_VIDEO_SESSION_MEMORY_REQUIREMENTS_KHR});
        VK_TRY(requirements(d, session, &count, req.data()));
        bindings.resize(count);
        std::vector<VkBindVideoSessionMemoryInfoKHR> entries(
            count, {VK_STRUCTURE_TYPE_BIND_VIDEO_SESSION_MEMORY_INFO_KHR});
        for (uint32_t i = 0; i < count; ++i) {
            entries[i].memoryBindIndex = req[i].memoryBindIndex;
            entries[i].memorySize = req[i].memoryRequirements.size;
            entries[i].memory = bindings[i] = allocate(req[i].memoryRequirements, 0);
        }
        if (count)
            VK_TRY(bind_memory(d, session, count, entries.data()));
        parameters(level);
        picture(source, true);
        picture(dpb, false);
        prepare_padding();
        VkBufferCreateInfo buffer{VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO, &profiles};
        dst_bytes = buffer.size = align_up(16u << 20, caps.minBitstreamBufferSizeAlignment);
        buffer.usage = VK_BUFFER_USAGE_VIDEO_ENCODE_DST_BIT_KHR;
        VK_TRY(vkCreateBuffer(d, &buffer, nullptr, &dst));
        VkMemoryRequirements br{};
        vkGetBufferMemoryRequirements(d, dst, &br);
        dst_memory =
            allocate(br, VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT);
        VK_TRY(vkBindBufferMemory(d, dst, dst_memory, 0));
        VK_TRY(vkMapMemory(d, dst_memory, 0, dst_bytes, 0, &mapped));
        VkQueryPoolVideoEncodeFeedbackCreateInfoKHR info{
            VK_STRUCTURE_TYPE_QUERY_POOL_VIDEO_ENCODE_FEEDBACK_CREATE_INFO_KHR, &profile};
        info.encodeFeedbackFlags = kFeedback;
        VkQueryPoolCreateInfo q{VK_STRUCTURE_TYPE_QUERY_POOL_CREATE_INFO, &info};
        q.queryType = VK_QUERY_TYPE_VIDEO_ENCODE_FEEDBACK_KHR;
        q.queryCount = 1;
        VK_TRY(vkCreateQueryPool(d, &q, nullptr, &feedback));
        copy.init(d, h.compute_family);
        video.init(d, h.encode_family);
        VkSemaphoreCreateInfo si{VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO};
        VK_TRY(vkCreateSemaphore(d, &si, nullptr, &ready));
        VkFenceCreateInfo fi{VK_STRUCTURE_TYPE_FENCE_CREATE_INFO};
        for (auto &f : fences)
            VK_TRY(vkCreateFence(d, &fi, nullptr, &f));
    }

    void parameters(StdVideoH264LevelIdc level) {
        StdVideoH264SequenceParameterSetVui vui{};
        vui.flags.video_signal_type_present_flag = vui.flags.color_description_present_flag = 1;
        // Progressive H.264 uses two clock ticks per picture. Advertise
        // nominal cadence, not CFR: a static or congested display skips AUs.
        vui.flags.timing_info_present_flag = 1;
        vui.num_units_in_tick = layer.frameRateDenominator;
        vui.time_scale = 2 * layer.frameRateNumerator;
        vui.video_format = 5;
        vui.colour_primaries = vui.transfer_characteristics = vui.matrix_coefficients = 1;
        StdVideoH264SequenceParameterSet sps{};
        sps.profile_idc = kProfile;
        sps.level_idc = level;
        sps.chroma_format_idc = STD_VIDEO_H264_CHROMA_FORMAT_IDC_420;
        sps.log2_max_frame_num_minus4 = 4;
        sps.pic_order_cnt_type = STD_VIDEO_H264_POC_TYPE_0;
        sps.log2_max_pic_order_cnt_lsb_minus4 = 5;
        sps.max_num_ref_frames = 1;
        sps.pic_width_in_mbs_minus1 = (visible.width - 1) / 16;
        sps.pic_height_in_map_units_minus1 = (visible.height - 1) / 16;
        sps.flags.frame_mbs_only_flag = sps.flags.direct_8x8_inference_flag = 1;
        sps.frame_crop_right_offset = (align_up(visible.width, 16) - visible.width) / 2;
        sps.frame_crop_bottom_offset = (align_up(visible.height, 16) - visible.height) / 2;
        sps.flags.frame_cropping_flag = sps.frame_crop_right_offset || sps.frame_crop_bottom_offset;
        sps.flags.vui_parameters_present_flag = 1;
        sps.pSequenceParameterSetVui = &vui;
        StdVideoH264PictureParameterSet pps{};
        pps.flags.entropy_coding_mode_flag = 1;
        pps.flags.deblocking_filter_control_present_flag = 1;
        VkVideoEncodeH264SessionParametersAddInfoKHR add{
            VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_SESSION_PARAMETERS_ADD_INFO_KHR};
        add.stdSPSCount = add.stdPPSCount = 1;
        add.pStdSPSs = &sps;
        add.pStdPPSs = &pps;
        VkVideoEncodeH264SessionParametersCreateInfoKHR codec{
            VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_SESSION_PARAMETERS_CREATE_INFO_KHR};
        codec.maxStdSPSCount = codec.maxStdPPSCount = 1;
        codec.pParametersAddInfo = &add;
        VkVideoSessionParametersCreateInfoKHR ci{VK_STRUCTURE_TYPE_VIDEO_SESSION_PARAMETERS_CREATE_INFO_KHR,
                                                 &codec};
        ci.videoSession = session;
        VK_TRY(create_parameters(d, &ci, nullptr, &params));
        VkVideoEncodeH264SessionParametersGetInfoKHR get{
            VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_SESSION_PARAMETERS_GET_INFO_KHR};
        get.writeStdSPS = get.writeStdPPS = VK_TRUE;
        VkVideoEncodeSessionParametersGetInfoKHR gi{
            VK_STRUCTURE_TYPE_VIDEO_ENCODE_SESSION_PARAMETERS_GET_INFO_KHR, &get};
        gi.videoSessionParameters = params;
        size_t n = 0;
        VK_TRY(get_parameters(d, &gi, nullptr, &n, nullptr));
        require(n && n <= 65536, "invalid parameter set size");
        headers.resize(n);
        VK_TRY(get_parameters(d, &gi, nullptr, &n, headers.data()));
        require(n && n <= headers.size(), "incomplete parameter sets");
        headers.resize(n);
    }

    void upload() {
        copy.begin();
        VkImageMemoryBarrier2KHR b{VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2_KHR};
        b.image = source.image;
        b.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
        b.srcQueueFamilyIndex = b.dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
        b.newLayout = VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL;
        b.dstStageMask = VK_PIPELINE_STAGE_2_TRANSFER_BIT;
        b.dstAccessMask = VK_ACCESS_2_TRANSFER_WRITE_BIT;
        VkDependencyInfoKHR dep{VK_STRUCTURE_TYPE_DEPENDENCY_INFO_KHR};
        dep.imageMemoryBarrierCount = 1;
        dep.pImageMemoryBarriers = &b;
        barrier(copy.cmd, &dep);
        VkBufferImageCopy planes[2]{};
        planes[0].bufferRowLength = h.pitch;
        planes[0].imageSubresource = {VK_IMAGE_ASPECT_PLANE_0_BIT, 0, 0, 1};
        planes[0].imageExtent = {visible.width, visible.height, 1};
        planes[1].bufferOffset = VkDeviceSize(h.pitch) * visible.height;
        planes[1].bufferRowLength = h.pitch / 2;
        planes[1].imageSubresource = {VK_IMAGE_ASPECT_PLANE_1_BIT, 0, 0, 1};
        planes[1].imageExtent = {visible.width / 2, visible.height / 2, 1};
        vkCmdCopyBufferToImage(copy.cmd, (VkBuffer)h.buffer, source.image, b.newLayout, 2, planes);
        if (padding_plan.count)
            vkCmdCopyBufferToImage(copy.cmd, padding, source.image, b.newLayout, padding_plan.count,
                                   padding_plan.regions.data());
        b.oldLayout = b.newLayout;
        b.newLayout = VK_IMAGE_LAYOUT_VIDEO_ENCODE_SRC_KHR;
        std::swap(b.srcStageMask, b.dstStageMask);
        std::swap(b.srcAccessMask, b.dstAccessMask);
        barrier(copy.cmd, &dep);
        VK_TRY(vkEndCommandBuffer(copy.cmd));
    }

    size_t frame(bool force, const uint8_t **data, const uint8_t **prefix, size_t *prefix_size) {
        const auto cadence = picture_for(layer.frameRateNumerator, next_frame, force);
        const bool idr = cadence.idr();
        const uint32_t frame_num = cadence.number;
        if (idr)
            ++idr_id;
        upload();
        video.begin();
        auto cmd = video.cmd;
        vkCmdResetQueryPool(cmd, feedback, 0, 1);
        VkImageMemoryBarrier2KHR b{VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2_KHR};
        b.image = dpb.image;
        b.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 2};
        b.srcQueueFamilyIndex = b.dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
        b.newLayout = VK_IMAGE_LAYOUT_VIDEO_ENCODE_DPB_KHR;
        b.oldLayout = first ? VK_IMAGE_LAYOUT_UNDEFINED : b.newLayout;
        b.srcStageMask = b.dstStageMask = kVideo;
        b.srcAccessMask = b.dstAccessMask = kRead | kWrite;
        VkDependencyInfoKHR dep{VK_STRUCTURE_TYPE_DEPENDENCY_INFO_KHR};
        dep.imageMemoryBarrierCount = 1;
        dep.pImageMemoryBarriers = &b;
        barrier(cmd, &dep);

        StdVideoEncodeH264ReferenceInfo current{};
        current.FrameNum = frame_num;
        current.PicOrderCnt = 2 * frame_num;
        current.primary_pic_type = idr ? STD_VIDEO_H264_PICTURE_TYPE_IDR : STD_VIDEO_H264_PICTURE_TYPE_P;
        auto pic = [&](VkImageView view, uint32_t idx) {
            VkVideoPictureResourceInfoKHR p{VK_STRUCTURE_TYPE_VIDEO_PICTURE_RESOURCE_INFO_KHR};
            p.imageViewBinding = view;
            p.baseArrayLayer = idx;
            p.codedExtent = visible;
            return p;
        };
        const int32_t slot = 1 - previous_slot;
        auto output = pic(dpb.view, slot), previous = pic(dpb.view, previous_slot);
        VkVideoEncodeH264DpbSlotInfoKHR last_info{VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_DPB_SLOT_INFO_KHR,
                                                  nullptr, &last};
        VkVideoEncodeH264DpbSlotInfoKHR this_info{VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_DPB_SLOT_INFO_KHR,
                                                  nullptr, &current};
        VkVideoReferenceSlotInfoKHR slots[] = {
            {VK_STRUCTURE_TYPE_VIDEO_REFERENCE_SLOT_INFO_KHR, nullptr, -1, &output},
            {VK_STRUCTURE_TYPE_VIDEO_REFERENCE_SLOT_INFO_KHR, &last_info, int32_t(previous_slot),
             &previous}};
        VkVideoReferenceSlotInfoKHR setup{VK_STRUCTURE_TYPE_VIDEO_REFERENCE_SLOT_INFO_KHR, &this_info, slot,
                                          &output};
        VkVideoBeginCodingInfoKHR begin{VK_STRUCTURE_TYPE_VIDEO_BEGIN_CODING_INFO_KHR};
        begin.videoSession = session;
        begin.videoSessionParameters = params;
        VkVideoEncodeH264GopRemainingFrameInfoKHR gop{
            VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_GOP_REMAINING_FRAME_INFO_KHR, &rate};
        gop.useGopRemainingFrames = VK_TRUE;
        gop.gopRemainingI = idr ? 1 : 0;
        gop.gopRemainingP = cadence.remaining_p;
        begin.pNext = first ? nullptr : &gop;
        begin.referenceSlotCount = idr ? 1 : 2;
        begin.pReferenceSlots = slots;
        begin_coding(cmd, &begin);
        if (first) {
            VkVideoCodingControlInfoKHR ctrl{VK_STRUCTURE_TYPE_VIDEO_CODING_CONTROL_INFO_KHR, &rate};
            ctrl.flags =
                VK_VIDEO_CODING_CONTROL_RESET_BIT_KHR | VK_VIDEO_CODING_CONTROL_ENCODE_RATE_CONTROL_BIT_KHR;
            control(cmd, &ctrl);
        }
        StdVideoEncodeH264ReferenceListsInfo refs{};
        memset(refs.RefPicList0, 0xff, sizeof refs.RefPicList0);
        memset(refs.RefPicList1, 0xff, sizeof refs.RefPicList1);
        if (!idr)
            refs.RefPicList0[0] = previous_slot;
        StdVideoEncodeH264PictureInfo p{};
        p.flags.IdrPicFlag = idr;
        p.flags.is_reference = 1;
        p.primary_pic_type = current.primary_pic_type;
        p.frame_num = frame_num;
        p.PicOrderCnt = current.PicOrderCnt;
        p.idr_pic_id = idr ? idr_id : 0;
        p.pRefLists = idr ? nullptr : &refs;
        StdVideoEncodeH264SliceHeader slice{};
        slice.slice_type = idr ? STD_VIDEO_H264_SLICE_TYPE_I : STD_VIDEO_H264_SLICE_TYPE_P;
        VkVideoEncodeH264NaluSliceInfoKHR nalu{VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_NALU_SLICE_INFO_KHR};
        nalu.pStdSliceHeader = &slice;
        VkVideoEncodeH264PictureInfoKHR picture{VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_PICTURE_INFO_KHR};
        picture.pStdPictureInfo = &p;
        picture.naluSliceEntryCount = 1;
        picture.pNaluSliceEntries = &nalu;
        VkVideoEncodeInfoKHR encode{VK_STRUCTURE_TYPE_VIDEO_ENCODE_INFO_KHR, &picture};
        encode.dstBuffer = dst;
        encode.dstBufferRange = dst_bytes;
        encode.srcPictureResource = pic(source.view, 0);
        encode.pSetupReferenceSlot = &setup;
        encode.referenceSlotCount = idr ? 0 : 1;
        encode.pReferenceSlots = idr ? nullptr : slots + 1;
        vkCmdBeginQuery(cmd, feedback, 0, 0);
        encode_video(cmd, &encode);
        vkCmdEndQuery(cmd, feedback, 0);
        VkVideoEndCodingInfoKHR end{VK_STRUCTURE_TYPE_VIDEO_END_CODING_INFO_KHR};
        end_coding(cmd, &end);
        VkMemoryBarrier2KHR host{VK_STRUCTURE_TYPE_MEMORY_BARRIER_2_KHR,
                                 nullptr,
                                 kVideo,
                                 kWrite,
                                 VK_PIPELINE_STAGE_2_HOST_BIT,
                                 VK_ACCESS_2_HOST_READ_BIT};
        dep.imageMemoryBarrierCount = 0;
        dep.memoryBarrierCount = 1;
        dep.pMemoryBarriers = &host;
        barrier(cmd, &dep);
        VK_TRY(vkEndCommandBuffer(cmd));
        VK_TRY(vkResetFences(d, 2, fences));
        VkSubmitInfo submit{VK_STRUCTURE_TYPE_SUBMIT_INFO};
        submit.commandBufferCount = 1;
        submit.pCommandBuffers = &copy.cmd;
        submit.signalSemaphoreCount = 1;
        submit.pSignalSemaphores = &ready;
        VK_TRY(vkQueueSubmit(copy.queue, 1, &submit, fences[0]));
        submitted = 1;
        VkPipelineStageFlags stage = VK_PIPELINE_STAGE_ALL_COMMANDS_BIT;
        submit.signalSemaphoreCount = 0;
        submit.waitSemaphoreCount = 1;
        submit.pWaitDstStageMask = &stage;
        submit.pWaitSemaphores = &ready;
        submit.pCommandBuffers = &video.cmd;
        VK_TRY(vkQueueSubmit(video.queue, 1, &submit, fences[1]));
        submitted = 2;
        VK_TRY(vkWaitForFences(d, submitted, fences, VK_TRUE, 2000000000ull));
        submitted = 0;
        struct {
            uint32_t offset, size;
            VkQueryResultStatusKHR status;
        } result{};
        VK_TRY(vkGetQueryPoolResults(d, feedback, 0, 1, sizeof result, &result, sizeof result,
                                     VK_QUERY_RESULT_WITH_STATUS_BIT_KHR));
        require(result.status == VK_QUERY_RESULT_STATUS_COMPLETE_KHR &&
                    valid_span(result.offset, result.size, dst_bytes),
                "incomplete Vulkan Video encode");
        last = current;
        previous_slot = slot;
        next_frame = frame_num + 1;
        first = false;
        // Borrow until the next submit. No pointers leave this worker; Rust
        // copies both slices straight into the final owned packet.
        *data = static_cast<const uint8_t *>(mapped) + result.offset;
        *prefix = idr ? headers.data() : nullptr;
        *prefix_size = idr ? headers.size() : 0;
        return result.size;
    }
};
} // namespace

extern "C" int32_t pico_vk_video_device(VkPhysicalDevice phys, const VkDeviceCreateInfo *base,
                                        VkDevice *device, uint32_t *family) try {
    VkPhysicalDeviceProperties props{};
    vkGetPhysicalDeviceProperties(phys, &props);
    if (props.vendorID != 0x10de || props.apiVersion < VK_API_VERSION_1_2)
        return VK_ERROR_INCOMPATIBLE_DRIVER;
    const char *required[] = {VK_KHR_VIDEO_QUEUE_EXTENSION_NAME, VK_KHR_VIDEO_ENCODE_QUEUE_EXTENSION_NAME,
                              VK_KHR_VIDEO_ENCODE_H264_EXTENSION_NAME,
                              VK_KHR_SYNCHRONIZATION_2_EXTENSION_NAME};
    uint32_t n = 0;
    auto rc = vkEnumerateDeviceExtensionProperties(phys, nullptr, &n, nullptr);
    if (rc != VK_SUCCESS)
        return rc;
    std::vector<VkExtensionProperties> supported(n);
    rc = vkEnumerateDeviceExtensionProperties(phys, nullptr, &n, supported.data());
    if (rc != VK_SUCCESS)
        return rc;
    for (auto name : required) {
        if (std::none_of(supported.begin(), supported.end(),
                         [name](const auto &ext) { return !strcmp(name, ext.extensionName); }))
            return VK_ERROR_EXTENSION_NOT_PRESENT;
    }
    vkGetPhysicalDeviceQueueFamilyProperties2(phys, &n, nullptr);
    std::vector<VkQueueFamilyProperties2> q(n, {VK_STRUCTURE_TYPE_QUEUE_FAMILY_PROPERTIES_2});
    std::vector<VkQueueFamilyVideoPropertiesKHR> v(n,
                                                   {VK_STRUCTURE_TYPE_QUEUE_FAMILY_VIDEO_PROPERTIES_KHR});
    for (size_t i = 0; i < n; ++i)
        q[i].pNext = &v[i];
    vkGetPhysicalDeviceQueueFamilyProperties2(phys, &n, q.data());
    uint32_t index = 0;
    for (; index < n; ++index) {
        if ((q[index].queueFamilyProperties.queueFlags & VK_QUEUE_VIDEO_ENCODE_BIT_KHR) &&
            (v[index].videoCodecOperations & kCodec))
            break;
    }
    if (index == n)
        return VK_ERROR_FEATURE_NOT_PRESENT;
    VkPhysicalDeviceSynchronization2Features sync{
        VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SYNCHRONIZATION_2_FEATURES};
    VkPhysicalDeviceFeatures2 features{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2, &sync};
    vkGetPhysicalDeviceFeatures2(phys, &features);
    if (!sync.synchronization2)
        return VK_ERROR_FEATURE_NOT_PRESENT;
    auto ci = *base;
    sync.pNext = const_cast<void *>(ci.pNext);
    ci.pNext = &sync;
    std::vector<const char *> extensions(ci.ppEnabledExtensionNames,
                                         ci.ppEnabledExtensionNames + ci.enabledExtensionCount);
    extensions.insert(extensions.end(), std::begin(required), std::end(required));
    ci.enabledExtensionCount = extensions.size();
    ci.ppEnabledExtensionNames = extensions.data();
    const float priority = 1.0f;
    VkDeviceQueueCreateInfo queues[2] = {
        base->pQueueCreateInfos[0],
        {VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO, nullptr, 0, index, 1, &priority}};
    ci.pQueueCreateInfos = queues;
    ci.queueCreateInfoCount = index == queues[0].queueFamilyIndex ? 1 : 2;
    *family = index;
    return vkCreateDevice(phys, &ci, nullptr, device);
} catch (...) {
    return VK_ERROR_OUT_OF_HOST_MEMORY;
}

extern "C" Encoder *pico_video_open(Handles h, uint32_t w, uint32_t height, uint32_t fps, uint32_t kbps,
                                    char *error) try {
    auto e = std::make_unique<Encoder>();
    e->init(h, w, height, fps, kbps);
    return e.release();
} catch (const std::exception &ex) {
    snprintf(error, 256, "%s", ex.what());
    return nullptr;
}

extern "C" size_t pico_video_frame(Encoder *e, bool idr, const uint8_t **data,
                                   const uint8_t **prefix, size_t *prefix_size, char *error) try {
    *data = *prefix = nullptr;
    *prefix_size = 0;
    return e->frame(idr, data, prefix, prefix_size);
} catch (const std::exception &ex) {
    snprintf(error, 256, "%s", ex.what());
    return 0;
}

extern "C" void pico_video_close(Encoder *e) { delete e; }
