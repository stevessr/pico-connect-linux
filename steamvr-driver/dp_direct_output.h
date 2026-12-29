// Linux Native DisplayPort Direct Mode (DP-VR) Vulkan Output for PICO Space Pro
//
// Zero-copy GPU-to-DisplayPort pipeline replacing Windows NvAPI DirectMode / AMD LiquidVR:
//   1. Display acquisition:
//        - Path A: Wayland `wp_drm_lease_v1` (KWin 6 / wlroots) -> `VK_EXT_acquire_drm_display`
//        - Path B: Direct Vulkan `VK_KHR_display` matching EDID vendor `PIR` (0x3241) / `5176x2804`
//   2. Pass 1 (`dp_pack.frag`): Packs SteamVR Left/Right GPU `VkImage`s into `5176 x 2800`
//      (rows y = 2..2802) with exact official PICO Connect v20.6.7.8 AADT / ET-AADT warps
//      (dpMode 1: 2800x2588 linear, dpMode 2: 4200x3882 fixed AADT, dpMode 3: 5600x5176 ET-AADT)
//      and configurable eye panel rotation (90 CW default / 90 CCW / 0 / 180).
//   3. Pass 2 (`dp_metadata.frag`): Encodes bit-exact 457-bit per-eye metadata (0xAA preamble +
//      56-byte frame_index/fov/orientation/position/gaze + 1-bit odd parity) into top row 0
//      (row 1 black guard) and bottom row 2803 (row 2802 black guard).
//   4. Presents directly to the DisplayPort 1.4+DSC headset swapchain via `vkQueuePresentKHR`.

#pragma once

#include <deque>
#include "descriptor_cache.h"
#include "dp_shaders_spv.h"
#include "dp_kms.h"

#include <vulkan/vulkan.h>
#include <openvr_driver.h>

#include <algorithm>
#include <array>
#include <atomic>
#include <chrono>
#include <cmath>
#include <cstdarg>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <dirent.h>
#include <fcntl.h>
#include <mutex>
#include <string>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>
#include <unordered_map>
#include <vector>

namespace pico_dp {

inline void DpLog(const char* fmt, ...) {
    auto* log = vr::VRDriverLog();
    if (!log) return;
    char buf[512];
    va_list ap;
    va_start(ap, fmt);
    std::vsnprintf(buf, sizeof(buf), fmt, ap);
    va_end(ap);
    log->Log(buf);
}

constexpr uint32_t kDpTargetWidth = 5176;
constexpr uint32_t kDpTargetHeight = 2804;
constexpr uint32_t kDpTargetRefreshMhz = 90000;

// Test switch: $HOME/.local/share/pico-connect-linux/dp-test-mode containing "WxH@mHz"
// (e.g. "5120x1440@89996") makes DP-VR pick that EDID mode instead of 5176x2804@90.
struct DpTestMode {
    uint32_t w = 0, h = 0, mhz = 0;
};
inline DpTestMode DpTestModeOverride() {
    static const DpTestMode v = []() -> DpTestMode {
        DpTestMode m{};
        const char* home = std::getenv("HOME");
        if (!home) return m;
        std::string path = std::string(home) + "/.local/share/pico-connect-linux/dp-test-mode";
        if (FILE* f = std::fopen(path.c_str(), "r")) {
            unsigned w = 0, h = 0, r = 0;
            if (std::fscanf(f, "%ux%u@%u", &w, &h, &r) == 3 && w >= 640 && h >= 480 && r >= 30000) {
                m.w = w;
                m.h = h;
                m.mhz = r;
            }
            std::fclose(f);
        }
        return m;
    }();
    return v;
}
inline uint32_t DpTargetRefreshMhz() {
    const auto t = DpTestModeOverride();
    return t.mhz ? t.mhz : kDpTargetRefreshMhz;
}
inline uint32_t DpTargetWidth() {
    const auto t = DpTestModeOverride();
    return t.w ? t.w : kDpTargetWidth;
}
inline uint32_t DpTargetHeight() {
    const auto t = DpTestModeOverride();
    return t.h ? t.h : kDpTargetHeight;
}
constexpr uint32_t kDpMetadataRows = 4;
constexpr uint32_t kDpEncodedBits = 457;

struct DpEyeMetadata {
    uint32_t frame_index = 0;
    float fov[4] = {-0.89f, 0.89f, 0.89f, -0.89f};       // left, right, up, down
    float orientation[4] = {0.0f, 0.0f, 0.0f, 1.0f};     // x, y, z, w
    float position[3] = {0.0f, 1.6f, 0.0f};              // x, y, z
    float gaze[2] = {0.5f, 0.5f};                        // normalized 0..1
};
static_assert(sizeof(DpEyeMetadata) == 56, "DpEyeMetadata must be exactly 56 bytes (14 u32 words)");

struct alignas(16) DpMetadataUbo {
    uint32_t words[32];    // [0..15] left eye, [16..31] right eye (128 bytes)
    float layout[4];       // origin_x, eye_width, target_y, 0.0 (16 bytes)
};
static_assert(sizeof(DpMetadataUbo) == 144, "DpMetadataUbo must be 144 bytes");

struct DpPackPush {
    float bounds[4];       // uMin, uMax, vMin, vMax
    float gaze[2];         // normalized 0..1
    int32_t dp_mode;       // 1, 2, or 3
    int32_t rotation;      // 0=90CW, 1=90CCW, 2=0, 3=180
    int32_t encode_srgb;   // 1 = linear->sRGB (UNORM target), 0 = pass-through, -1 = sRGB->linear (UNORM eye into SRGB target)
};
static_assert(sizeof(DpPackPush) == 36, "DpPackPush must be 36 bytes");

inline bool IsSrgbVkFormat(VkFormat f) {
    return f == VK_FORMAT_R8G8B8A8_SRGB || f == VK_FORMAT_B8G8R8A8_SRGB ||
           f == VK_FORMAT_A8B8G8R8_SRGB_PACK32;
}

inline VkFormat SrgbVariantVkFormat(VkFormat f) {
    if (f == VK_FORMAT_B8G8R8A8_UNORM) return VK_FORMAT_B8G8R8A8_SRGB;
    if (f == VK_FORMAT_R8G8B8A8_UNORM) return VK_FORMAT_R8G8B8A8_SRGB;
    return f;
}

inline uint32_t Popcount32(uint32_t x) {
    return static_cast<uint32_t>(__builtin_popcount(x));
}

// Bit-exact match to official `VideoProcessDPWindows` (`0x14031d260` + `0x14031e4c0` + `0x140322e6f`):
// Clamps top-down gaze UV to [0.375, 0.625] and snaps to the 6-pixel ET-AADT grid
// (dim=5600, margin=4 for X; dim=5176, margin=5 for Y — matching official render dims at [r14+0x358]/[r14+0x360])
// so shader & 457-bit metadata agree bit-for-bit with the HMD's ET-AADT unwarper.
inline float QuantizeDpGazeAxis(float v, uint32_t dim, uint32_t margin) {
    if (!std::isfinite(v)) return 0.5f;
    const double clamped = std::clamp(static_cast<double>(v), 0.375, 0.625);
    if (dim == 0) return static_cast<float>(clamped);
    const double ddim = static_cast<double>(dim);
    const double span = ddim * 0.25;
    const double dm = static_cast<double>(margin);
    if (dm > span) return static_cast<float>(clamped);
    const double max_steps = std::floor((span - dm) / 6.0);
    const double step = std::clamp(std::llround(((clamped - 0.375) * ddim - dm) / 6.0) * 1.0,
                                   0.0, max_steps);
    const double px = dm + step * 6.0;
    return static_cast<float>(std::clamp(0.375 + px / ddim, 0.375, 0.625));
}

inline void SanitizeDpGaze(float gaze[2]) {
    if (!std::isfinite(gaze[0]) || !std::isfinite(gaze[1]) ||
        (gaze[0] == 0.0f && gaze[1] == 0.0f)) {
        gaze[0] = 0.5f;
        gaze[1] = 0.5f;
    }
    gaze[0] = QuantizeDpGazeAxis(gaze[0], 5600u, 4u);
    gaze[1] = QuantizeDpGazeAxis(gaze[1], 5176u, 5u);
}

// Bit-exact match to `ps_engine::VideoProcessMetaData::UpdateConstantBuffer`:
//   byte 0     = 0xAA sync preamble (8 bits)
//   byte 1..56 = DpEyeMetadata (14 u32 words = 448 bits)
//   byte 57 b0 = odd parity (~popcount(14 words)) & 1 (1 bit)
//   Total = 457 bits packed little-endian into 16 uint32 words.
inline void PackDpEyeMetadataWords(const DpEyeMetadata& eye, uint32_t out_words[16]) {
    uint8_t raw[64]{};
    raw[0] = 0xAAu;
    std::memcpy(&raw[1], &eye, sizeof(DpEyeMetadata));

    uint32_t w14[14]{};
    std::memcpy(w14, &eye, sizeof(w14));
    uint32_t ones = 0;
    for (int i = 0; i < 14; ++i) {
        ones += Popcount32(w14[i]);
    }
    raw[57] = static_cast<uint8_t>((~ones) & 1u);

    for (int i = 0; i < 16; ++i) {
        out_words[i] = static_cast<uint32_t>(raw[i * 4 + 0]) |
                       (static_cast<uint32_t>(raw[i * 4 + 1]) << 8u) |
                       (static_cast<uint32_t>(raw[i * 4 + 2]) << 16u) |
                       (static_cast<uint32_t>(raw[i * 4 + 3]) << 24u);
    }
}

// Check if a DRM connector's sysfs EDID has PICO manufacturer ID "PIR" (0x3241 LE / 0x4132 BE)
// or contains a 5176x2804 mode.
inline bool SysfsConnectorMatchesPico(const std::string& conn_name) {
    DIR* dir = ::opendir("/sys/class/drm");
    if (!dir) return false;
    bool matched = false;
    while (auto* ent = ::readdir(dir)) {
        std::string dname(ent->d_name);
        if (dname.find("card") != 0) continue;
        if (!conn_name.empty()) {
            std::string suffix = "-" + conn_name;
            if (dname.size() < suffix.size() ||
                dname.compare(dname.size() - suffix.size(), suffix.size(), suffix) != 0) {
                continue;
            }
        }
        std::string edid_path = "/sys/class/drm/" + dname + "/edid";
        int fd = ::open(edid_path.c_str(), O_RDONLY);
        if (fd >= 0) {
            uint8_t edid[128]{};
            ssize_t n = ::read(fd, edid, sizeof(edid));
            ::close(fd);
            // EDID bytes 8..9 store big-endian compressed 3-letter PNP ID:
            // 'P'=16 (10000), 'I'=9 (01001), 'R'=18 (10010) -> 0_10000_01001_10010 = 0x4132 BE (0x3241 LE)
            if (n >= 10 && edid[8] == 0x41 && edid[9] == 0x32) {
                matched = true;
                break;
            }
        }
        // Also check sysfs modes for exact 5176x2804 DP-VR timing (in case PNP ID differs on Space Pro)
        std::string modes_path = "/sys/class/drm/" + dname + "/modes";
        if (FILE* mf = std::fopen(modes_path.c_str(), "r")) {
            char line[128];
            while (std::fgets(line, sizeof(line), mf)) {
                if (std::strstr(line, "5176x2804") != nullptr) {
                    matched = true;
                    break;
                }
            }
            std::fclose(mf);
            if (matched) break;
        }
    }
    ::closedir(dir);
    return matched;
}


#include "dp/drm_lease.inc"
#include "dp/direct_output_impl.inc"


} // namespace pico_dp
