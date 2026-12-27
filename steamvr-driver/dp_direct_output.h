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
    int32_t encode_srgb;   // 1 = apply Linear->sRGB OETF for UNORM swapchain
};
static_assert(sizeof(DpPackPush) == 36, "DpPackPush must be 36 bytes");

inline bool IsSrgbVkFormat(VkFormat f) {
    return f == VK_FORMAT_R8G8B8A8_SRGB || f == VK_FORMAT_B8G8R8A8_SRGB ||
           f == VK_FORMAT_A8B8G8R8_SRGB_PACK32;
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

// Minimal zero-dependency Wayland `wp_drm_lease_v1` wire client (supports KWin 6 / wlroots
// without linking libwayland-client, safe inside SteamVR's bubblewrap container).
struct WaylandLeaseResult {
    int wl_fd = -1;       // Must remain open while lease is active
    int lease_fd = -1;    // Leased DRM master fd for vkGetDrmDisplayEXT / vkAcquireDrmDisplayEXT
    uint32_t drm_connector_id = 0;
    std::string connector_name;
};

class WaylandDrmLeaseClient {
public:
    static bool TryAcquire(WaylandLeaseResult& out) {
        const char* runtime_dir = std::getenv("XDG_RUNTIME_DIR");
        const char* wl_disp = std::getenv("WAYLAND_DISPLAY");
        if (!runtime_dir || !wl_disp || !*wl_disp) return false;

        std::string sock_path = (wl_disp[0] == '/')
                                    ? std::string(wl_disp)
                                    : (std::string(runtime_dir) + "/" + wl_disp);
        int fd = ::socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
        if (fd < 0) return false;

        sockaddr_un addr{};
        addr.sun_family = AF_UNIX;
        if (sock_path.size() >= sizeof(addr.sun_path)) {
            ::close(fd);
            return false;
        }
        std::strncpy(addr.sun_path, sock_path.c_str(), sizeof(addr.sun_path) - 1);
        if (::connect(fd, reinterpret_cast<sockaddr*>(&addr), sizeof(addr)) != 0) {
            ::close(fd);
            return false;
        }
        timeval tv{0, 200000}; // 200ms timeout so vrcompositor Present() never stalls
        ::setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv));
        ::setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof(tv));

        auto send_msg = [fd](uint32_t obj, uint16_t op, const std::vector<uint32_t>& words) {
            std::vector<uint32_t> pkt(2 + words.size());
            pkt[0] = obj;
            uint32_t sz = static_cast<uint32_t>(pkt.size() * 4);
            pkt[1] = (sz << 16u) | static_cast<uint32_t>(op);
            for (size_t i = 0; i < words.size(); ++i) pkt[2 + i] = words[i];
            return ::send(fd, pkt.data(), pkt.size() * 4, MSG_NOSIGNAL) ==
                   static_cast<ssize_t>(pkt.size() * 4);
        };
        auto pack_str = [](std::vector<uint32_t>& dst, const char* s) {
            uint32_t len = static_cast<uint32_t>(std::strlen(s)) + 1;
            dst.push_back(len);
            size_t nwords = (len + 3) / 4;
            size_t base = dst.size();
            dst.resize(base + nwords, 0);
            std::memcpy(&dst[base], s, len);
        };

        std::vector<uint8_t> rx_buf;
        std::vector<int> rx_fds;
        auto pump = [&]() -> bool {
            uint8_t tmp[4096];
            char cbuf[CMSG_SPACE(sizeof(int) * 8)]{};
            iovec iov{tmp, sizeof(tmp)};
            msghdr msg{};
            msg.msg_iov = &iov;
            msg.msg_iovlen = 1;
            msg.msg_control = cbuf;
            msg.msg_controllen = sizeof(cbuf);
            ssize_t n = ::recvmsg(fd, &msg, MSG_CMSG_CLOEXEC);
            if (n <= 0) return false;
            rx_buf.insert(rx_buf.end(), tmp, tmp + n);
            for (cmsghdr* c = CMSG_FIRSTHDR(&msg); c; c = CMSG_NXTHDR(&msg, c)) {
                if (c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_RIGHTS) {
                    size_t nfds = (c->cmsg_len - CMSG_LEN(0)) / sizeof(int);
                    const int* fds = reinterpret_cast<const int*>(CMSG_DATA(c));
                    for (size_t i = 0; i < nfds; ++i) rx_fds.push_back(fds[i]);
                }
            }
            return true;
        };

        auto pop_fd = [&]() -> int {
            if (rx_fds.empty()) return -1;
            int f = rx_fds.front();
            rx_fds.erase(rx_fds.begin());
            return f;
        };
        auto close_unused_fds = [&]() {
            for (int f : rx_fds) {
                if (f >= 0) ::close(f);
            }
            rx_fds.clear();
        };

        // Roundtrip 1: wl_display(1).get_registry(op=1, new_id=2) + sync(op=0, new_id=3)
        if (!send_msg(1, 1, {2}) || !send_msg(1, 0, {3})) {
            ::close(fd);
            return false;
        }

        std::vector<std::pair<uint32_t, uint32_t>> lease_dev_globals;
        bool sync_done = false;
        bool proto_error = false;
        auto read_until_sync = [&](uint32_t sync_id, auto&& handler) -> bool {
            sync_done = false;
            proto_error = false;
            while (!sync_done && !proto_error) {
                while (rx_buf.size() >= 8) {
                    uint32_t obj = 0, hdr = 0;
                    std::memcpy(&obj, rx_buf.data(), 4);
                    std::memcpy(&hdr, rx_buf.data() + 4, 4);
                    uint16_t op = static_cast<uint16_t>(hdr & 0xffffu);
                    uint16_t sz = static_cast<uint16_t>(hdr >> 16u);
                    if (sz < 8 || (sz & 3u) != 0) return false;
                    if (rx_buf.size() < sz) break;
                    const uint8_t* body = rx_buf.data() + 8;
                    size_t body_sz = sz - 8;
                    if (obj == 1 && op == 0) {
                        proto_error = true; // wl_display::error
                        return false;
                    }
                    if (obj == sync_id && op == 0) {
                        sync_done = true;
                    } else {
                        handler(obj, op, body, body_sz);
                    }
                    rx_buf.erase(rx_buf.begin(), rx_buf.begin() + sz);
                }
                if (!sync_done && !proto_error && !pump()) return false;
            }
            return sync_done && !proto_error;
        };

        auto read_wl_str = [](const uint8_t* p, size_t len, size_t& off) -> std::string {
            if (off + 4 > len) return {};
            uint32_t slen = 0;
            std::memcpy(&slen, p + off, 4);
            off += 4;
            if (slen == 0 || off + slen > len) return {};
            std::string s(reinterpret_cast<const char*>(p + off), slen - 1);
            off += (slen + 3u) & ~3u;
            return s;
        };

        if (!read_until_sync(3, [&](uint32_t obj, uint16_t op, const uint8_t* b, size_t n) {
                if (obj == 2 && op == 0 && n >= 12) {
                    uint32_t name = 0;
                    std::memcpy(&name, b, 4);
                    size_t off = 4;
                    std::string iface = read_wl_str(b, n, off);
                    if (iface == "wp_drm_lease_device_v1" && off + 4 <= n) {
                        uint32_t ver = 1;
                        std::memcpy(&ver, b + off, 4);
                        lease_dev_globals.emplace_back(name, std::min(ver, 1u));
                    }
                }
            }) ||
            lease_dev_globals.empty()) {
            DpLog("[pico_dp] Wayland lease: no wp_drm_lease_device_v1 globals advertised (sock=%s)\n",
                  sock_path.c_str());
            close_unused_fds();
            ::close(fd);
            return false;
        }

        // Bind ALL wp_drm_lease_device_v1 globals (multi-GPU / hybrid systems expose one per card)
        uint32_t next_id = 4;
        std::vector<uint32_t> dev_obj_ids;
        for (const auto& [gname, gver] : lease_dev_globals) {
            uint32_t dev_id = next_id++;
            std::vector<uint32_t> bind_args = {gname};
            pack_str(bind_args, "wp_drm_lease_device_v1");
            bind_args.push_back(gver);
            bind_args.push_back(dev_id);
            if (!send_msg(2, 0, bind_args)) {
                close_unused_fds();
                ::close(fd);
                return false;
            }
            dev_obj_ids.push_back(dev_id);
        }
        uint32_t sync2_id = next_id++;
        if (!send_msg(1, 0, {sync2_id})) {
            close_unused_fds();
            ::close(fd);
            return false;
        }

        struct ConnInfo {
            uint32_t obj_id = 0;
            uint32_t dev_obj_id = 0;
            uint32_t drm_conn_id = 0;
            std::string name;
            std::string desc;
        };
        std::unordered_map<uint32_t, ConnInfo> conns;

        auto is_dev_obj = [&](uint32_t obj) {
            return std::find(dev_obj_ids.begin(), dev_obj_ids.end(), obj) != dev_obj_ids.end();
        };

        if (!read_until_sync(sync2_id, [&](uint32_t obj, uint16_t op, const uint8_t* b, size_t n) {
                if (is_dev_obj(obj)) {
                    if (op == 0) {
                        int dfd = pop_fd();
                        if (dfd >= 0) ::close(dfd);
                    } else if (op == 1 && n >= 4) {
                        uint32_t cid = 0;
                        std::memcpy(&cid, b, 4);
                        conns[cid] = ConnInfo{cid, obj, 0, {}, {}};
                    }
                } else {
                    auto it = conns.find(obj);
                    if (it != conns.end()) {
                        size_t off = 0;
                        if (op == 0) {
                            it->second.name = read_wl_str(b, n, off);
                        } else if (op == 1) {
                            it->second.desc = read_wl_str(b, n, off);
                        } else if (op == 2 && n >= 4) {
                            std::memcpy(&it->second.drm_conn_id, b, 4);
                        } else if (op == 4) {
                            // wp_drm_lease_connector_v1::withdrawn
                            conns.erase(it);
                        }
                    }
                }
            })) {
            close_unused_fds();
            ::close(fd);
            return false;
        }

        // Select matching PICO connector (strictly honor PICO_DP_CONNECTOR if set)
        DpLog("[pico_dp] Wayland lease: %zu device(s), %zu leasable connector(s)\n",
              lease_dev_globals.size(), conns.size());
        for (const auto& [id, c] : conns) {
            DpLog("[pico_dp]   leasable connector: name='%s' desc='%s' drm_id=%u\n",
                  c.name.c_str(), c.desc.c_str(), c.drm_conn_id);
        }
        const char* env_conn = std::getenv("PICO_DP_CONNECTOR");
        const ConnInfo* chosen = nullptr;
        for (const auto& [id, c] : conns) {
            if (c.drm_conn_id == 0) continue;
            if (env_conn && *env_conn) {
                if (c.name.find(env_conn) != std::string::npos ||
                    c.desc.find(env_conn) != std::string::npos) {
                    chosen = &c;
                    break;
                }
                continue;
            }
            if (c.desc.find("PICO") != std::string::npos ||
                c.desc.find("PIR") != std::string::npos ||
                c.desc.find("Space") != std::string::npos ||
                c.desc.find("Swan") != std::string::npos ||
                SysfsConnectorMatchesPico(c.name)) {
                chosen = &c;
                break;
            }
        }
        if (!chosen && (!env_conn || !*env_conn) && conns.size() == 1 &&
            conns.begin()->second.drm_conn_id != 0) {
            chosen = &conns.begin()->second;
        }
        if (!chosen) {
            DpLog("[pico_dp] Wayland lease: no matching PICO connector found (hint: check DRM non-desktop property or PICO_DP_CONNECTOR)\n");
            close_unused_fds();
            ::close(fd);
            return false;
        }

        // Roundtrip 3: create_lease_request -> request_connector -> submit -> sync
        uint32_t req_id = next_id++;
        uint32_t lease_id = next_id++;
        uint32_t sync3_id = next_id++;
        if (!send_msg(chosen->dev_obj_id, 0, {req_id}) ||
            !send_msg(req_id, 0, {chosen->obj_id}) ||
            !send_msg(req_id, 1, {lease_id}) ||
            !send_msg(1, 0, {sync3_id})) {
            close_unused_fds();
            ::close(fd);
            return false;
        }

        int leased_fd = -1;
        bool lease_finished = false;
        bool sync3_ok = read_until_sync(sync3_id, [&](uint32_t obj, uint16_t op, const uint8_t*, size_t) {
            if (obj == lease_id && op == 0) {
                int lf = pop_fd();
                if (leased_fd >= 0) ::close(leased_fd);
                leased_fd = lf;
            } else if (obj == lease_id && op == 1) {
                lease_finished = true;
            } else if (is_dev_obj(obj) && op == 0) {
                // Pop & discard any late drm_fd event so rx_fds stays aligned
                int dfd = pop_fd();
                if (dfd >= 0) ::close(dfd);
            }
        });
        close_unused_fds();

        if (!sync3_ok || lease_finished || leased_fd < 0) {
            if (leased_fd >= 0) ::close(leased_fd);
            ::close(fd);
            return false;
        }
        out.wl_fd = fd;
        out.lease_fd = leased_fd;
        out.drm_connector_id = chosen->drm_conn_id;
        out.connector_name = chosen->name;
        return true;
    }
};

class LinuxDpDirectOutput {
public:
    ~LinuxDpDirectOutput() { StopKmsAsync(); }
    static constexpr uint32_t kMaxDpLayers = 8;
    // Per-scanout-buffer descriptor/UBO slots (async KMS present keeps up to this many frames in flight).
    static constexpr uint32_t kMaxKmsBufs = 4;

    struct DpEyeLayerInput {
        VkImage left_img = VK_NULL_HANDLE;
        VkFormat left_fmt = VK_FORMAT_UNDEFINED;
        vr::VRTextureBounds_t left_bounds{0.0f, 0.0f, 1.0f, 1.0f};
        VkImage right_img = VK_NULL_HANDLE;
        VkFormat right_fmt = VK_FORMAT_UNDEFINED;
        vr::VRTextureBounds_t right_bounds{0.0f, 0.0f, 1.0f, 1.0f};
    };

    enum class PresentSubmission { None, CallerFence, BufferFence };

    struct PresentTimings {
        // Set immediately after a successful submit, even if presentation later fails.
        PresentSubmission submission = PresentSubmission::None;
        int64_t acq_us = 0;
        int64_t sub_us = 0;
        int64_t pres_us = 0;
        uint32_t img_idx = 0;
    };

    bool IsActive() const { return active_.load(std::memory_order_acquire); }

    // DP output state reported to the GUI (`BridgeDpStatusPacket`).
    enum : uint32_t {
        kStatusIdle = 0,       // not driving the PICO DP output
        kStatusNoLease = 1,    // waiting for KWin to offer the connector
        kStatusNoVrMode = 2,   // leased, but the connector lacks the DP-VR mode (HMD desktop EDID)
        kStatusScanout = 3,    // DP-VR mode set, frames on screen
    };
    uint32_t Status() const { return status_.load(std::memory_order_acquire); }
    // Full modesets so far; the GUI uses it to tell whether the link came up after the HMD switched.
    uint32_t Modesets() const { return modesets_.load(std::memory_order_acquire); }
    void MarkIdle() { status_.store(kStatusIdle, std::memory_order_release); }

    // Turn the output off and give the lease back; EnsureActive() leases it again 1.5 s later and
    // does a full modeset. The HMD's DP-in only shows DP-VR frames after it saw the video start
    // following its own switch; the GUI restarts a running output right when it tells the HMD to
    // switch, and the dark gap lets the HMD finish switching before the link comes back.
    void Relink() {
        if (!active_.load(std::memory_order_acquire)) {
            DpLog("[pico_dp] relink requested while the output is inactive; nothing to do\n");
            return;
        }
        DpLog("[pico_dp] relink: restarting the DP output\n");
        if (kms_mode_ && kms_modeset_done_) {
            StopKmsAsync();
            kms_.PowerOff();
        }
        Shutdown();
        status_.store(kStatusNoLease, std::memory_order_release);
        has_tried_ = true;
        last_try_ = std::chrono::steady_clock::now();
        retry_ms_ = 1500;
    }

    void SetForeignQueueSupported(bool v) { kms_foreign_ = v; }
    bool IsKmsScanout() const { return active_.load(std::memory_order_acquire) && kms_mode_; }
    bool IsKmsAsync() const { return IsKmsScanout() && kms_async_; }
    // Until the first modeset is done, PresentDirect() takes the synchronous path even in
    // async mode, so callers must not hand it timelines or skip the wait on their fence.
    bool CanSubmitKmsAsync() const { return IsKmsAsync() && kms_modeset_done_; }

    // Lead-control samples from landed async flips: `margin_us` = vblank time - GPU render done
    // (negative / `missed` when the frame slipped to a later vblank).
    struct LeadSample {
        int64_t margin_us = 0;
        bool missed = false;
    };
    // Wait (bounded) until the compositor may start its next frame after submitting `frame`: the
    // previous frame is on screen and `frame` itself is committed, so one frame can still render
    // while the app already works on the next one. Waiting for `frame` itself to land instead
    // serializes the app and the GPU: any frame a little longer than the lead then costs two whole
    // vblanks, and the rate sticks at half the refresh rate even after the load drops.
    // The price is that a hitch can leave a finished frame waiting in front of every vblank (+1
    // refresh of latency for good), so once that is seen, wait for `frame` itself one time.
    void WaitPipelineSlot(uint64_t frame, std::chrono::steady_clock::time_point deadline) {
        std::unique_lock<std::mutex> lk(kq_mu_);
        const bool drain = kq_late_run_ >= kStandingQueueFrames;
        if (drain) {
            kq_late_run_ = 0;
            ++kq_drains_;
        }
        kq_cv_.wait_until(lk, deadline, [this, frame, drain] {
            return kq_stop_ || kq_landed_frame_ >= frame || (!drain && kq_pending_.buf < 0);
        });
    }

    // Present -> on screen latency and queue counters since the last call.
    struct PacingStats {
        int64_t avg_latency_us = 0;
        uint64_t dropped = 0;
        uint64_t drains = 0;
    };
    PacingStats TakePacingStats() {
        std::lock_guard<std::mutex> lk(kq_mu_);
        PacingStats st;
        if (kq_latency_n_ > 0) st.avg_latency_us = kq_latency_sum_us_ / static_cast<int64_t>(kq_latency_n_);
        st.dropped = kq_dropped_ - kq_dropped_reported_;
        st.drains = kq_drains_ - kq_drains_reported_;
        kq_latency_sum_us_ = 0;
        kq_latency_n_ = 0;
        kq_dropped_reported_ = kq_dropped_;
        kq_drains_reported_ = kq_drains_;
        return st;
    }

    // Wait (bounded) until every async render submitted so far has finished on the GPU, so the
    // eye textures it sampled can be destroyed. True when idle (or no async present ran).
    bool WaitAsyncRendersIdle(std::chrono::steady_clock::time_point deadline) {
        if (!IsKmsAsync()) return true;
        std::unique_lock<std::mutex> lk(kq_mu_);
        return kq_cv_.wait_until(lk, deadline, [this] { return kq_watch_.empty() || kq_stop_; }) ||
               kq_watch_.empty();
    }

    bool PopLeadSample(LeadSample* out) {
        std::lock_guard<std::mutex> lk(kq_mu_);
        if (lead_samples_.empty()) return false;
        *out = lead_samples_.front();
        lead_samples_.erase(lead_samples_.begin());
        return true;
    }

    // KMS pacing: block until the page flip queued by the last PresentDirect() has landed (the
    // frame is on screen). Pacing the compositor on *its own* flip keeps at most one frame in
    // flight; pacing on "any flip event" let a 2-deep queue persist (+1 frame of latency).
    std::chrono::steady_clock::time_point LastFlipTime() { return kms_.LastFlipTime(); }

    bool WaitPresentedFlip(uint64_t timeout_ns) {
        const uint64_t target = kms_flip_target_.load(std::memory_order_acquire);
        if (!IsKmsScanout() || target == 0) return false;
        return kms_.WaitFlipSeq(target, timeout_ns);
    }
    uint32_t SwapWidth() const { return swap_w_; }
    uint32_t SwapHeight() const { return swap_h_; }
    uint32_t SwapImageCount() const { return static_cast<uint32_t>(swap_images_.size()); }
    bool HasHardwareVBlank() const {
        return active_.load(std::memory_order_acquire) &&
               first_present_done_.load(std::memory_order_acquire) &&
               vblank_enabled_.load(std::memory_order_acquire) &&
               !vblank_closing_.load(std::memory_order_acquire);
    }

    // Wait for the next DisplayPort hardware VBlank (`VK_DISPLAY_EVENT_TYPE_FIRST_PIXEL_OUT_EXT`)
    // via `VK_EXT_display_control`. Thread-safe against `Shutdown()`.
    bool WaitForVBlank(uint64_t timeout_ns = 25'000'000ULL) {
        if (!HasHardwareVBlank()) return false;
        std::lock_guard<std::mutex> lk(vblank_mu_);
        if (kms_mode_) {
            if (!active_.load(std::memory_order_acquire) ||
                vblank_closing_.load(std::memory_order_acquire)) {
                return false;
            }
            return kms_.WaitVBlank(timeout_ns);
        }
        if (!active_.load(std::memory_order_acquire) ||
            vblank_closing_.load(std::memory_order_acquire) ||
            !vblank_enabled_.load(std::memory_order_acquire) ||
            device_ == VK_NULL_HANDLE || active_display_ == VK_NULL_HANDLE ||
            !pfn_register_disp_event_ || !pfn_wait_fences_ || !pfn_destroy_fence_) {
            return false;
        }
        VkDisplayEventInfoEXT dei{};
        dei.sType = VK_STRUCTURE_TYPE_DISPLAY_EVENT_INFO_EXT;
        dei.displayEvent = VK_DISPLAY_EVENT_TYPE_FIRST_PIXEL_OUT_EXT;
        VkFence vb_fence = VK_NULL_HANDLE;
        VkResult reg = pfn_register_disp_event_(device_, active_display_, &dei, nullptr, &vb_fence);
        if (reg != VK_SUCCESS || vb_fence == VK_NULL_HANDLE) {
            uint32_t fails = ++vblank_reg_fails_;
            if (fails == 1u || fails == 5u) {
                DpLog("[pico_dp] vkRegisterDisplayEventEXT failed (res=%d fails=%u)%s\n",
                      static_cast<int>(reg), fails,
                      (fails >= 5u) ? "; disabling HW VBlank" : "");
            }
            if (fails >= 5u) {
                vblank_enabled_.store(false, std::memory_order_release);
            }
            return false;
        }
        vblank_reg_fails_ = 0;
        VkResult w = pfn_wait_fences_(device_, 1, &vb_fence, VK_TRUE, timeout_ns);
        pfn_destroy_fence_(device_, vb_fence, nullptr);
        if (w == VK_SUCCESS) {
            return true;
        }
        if (w != VK_TIMEOUT && !vblank_wait_err_logged_) {
            vblank_wait_err_logged_ = true;
            DpLog("[pico_dp] HW VBlank wait failed (res=%d)\n", static_cast<int>(w));
        }
        return false;
    }

    void BindVulkan(
        VkInstance instance,
        VkPhysicalDevice phys,
        VkDevice device,
        VkQueue queue,
        uint32_t queue_family,
        const VkPhysicalDeviceMemoryProperties& mem_props,
        PFN_vkGetInstanceProcAddr pfn_get_inst,
        PFN_vkGetDeviceProcAddr pfn_get_dev) {
        instance_ = instance;
        phys_ = phys;
        device_ = device;
        queue_ = queue;
        queue_family_ = queue_family;
        mem_props_ = mem_props;
        pfn_get_inst_ = pfn_get_inst;
        pfn_get_dev_ = pfn_get_dev;
        LoadProcs();
    }

    // Attempt to acquire PICO DP headset display & build the zero-copy Vulkan swapchain + shaders.
    // Throttled to once every 2 seconds if no DP headset is plugged in yet.
    bool EnsureActive() {
        if (active_.load(std::memory_order_acquire)) return true;
        if (!device_ || !HasRequiredProcs()) return false;
        auto now = std::chrono::steady_clock::now();
        if (has_tried_ &&
            std::chrono::duration_cast<std::chrono::milliseconds>(now - last_try_).count() < retry_ms_) {
            return false;
        }
        retry_ms_ = 2000;
        has_tried_ = true;
        last_try_ = now;
        bool ok = false;
        if (UseKmsScanout()) {
            bool lease_missing = false;
            ok = InitOutputKms(&lease_missing);
            if (!ok) {
                Shutdown();
                // KWin offers the lease only once the HMD output is disabled on the desktop (and not
                // during its DP hotplug); keep retrying KMS instead of grabbing the display through
                // VK_KHR_display, which duplicates the left half to both eyes.
                // The HMD abandons a DP-VR start after ~6 s without a picture, and the lease only
                // appears a few seconds in (after the HMD retrains its DP link and KDE drops the
                // output), so poll for it quickly instead of every 2 s.
                if (lease_missing) {
                    status_.store(kStatusNoLease, std::memory_order_release);
                    retry_ms_ = 500;
                    return false;
                }
                if (kms_.LastInitNoMode()) status_.store(kStatusNoVrMode, std::memory_order_release);
                DpLog("[pico_dp] KMS scanout init failed, falling back to VK_KHR_display\n");
            }
        }
        if (!ok && !InitOutput()) {
            Shutdown();
            return false;
        }
        if (!kms_mode_) {
            // VK_KHR_display path: the mode is set when the swapchain is created.
            modesets_.fetch_add(1, std::memory_order_acq_rel);
            status_.store(kStatusScanout, std::memory_order_release);
        }
        active_.store(true, std::memory_order_release);
        return true;
    }

    void NotifyImportedImageDestroyed(VkImage img) {
        auto it = eye_views_.find(img);
        if (it != eye_views_.end()) {
            if (device_ && pfn_destroy_img_view_) {
                pfn_destroy_img_view_(device_, it->second, nullptr);
            }
            eye_views_.erase(it);
        }
    }

    void Shutdown() {
        StopKmsAsync();
        vblank_closing_.store(true, std::memory_order_release);
        vblank_enabled_.store(false, std::memory_order_release);
        first_present_done_.store(false, std::memory_order_release);
        active_.store(false, std::memory_order_release);
        {
            std::lock_guard<std::mutex> lk(vblank_mu_);
            active_display_ = VK_NULL_HANDLE;
            vblank_reg_fails_ = 0;
            vblank_wait_err_logged_ = false;
        }
        if (device_ && pfn_dev_wait_idle_) {
            pfn_dev_wait_idle_(device_);
        }
        for (auto& [img, view] : eye_views_) {
            if (device_ && pfn_destroy_img_view_) pfn_destroy_img_view_(device_, view, nullptr);
        }
        eye_views_.clear();

        if (device_) {
            for (auto fb : framebuffers_) {
                if (fb && pfn_destroy_fb_) pfn_destroy_fb_(device_, fb, nullptr);
            }
            framebuffers_.clear();
            for (auto iv : swap_views_) {
                if (iv && pfn_destroy_img_view_) pfn_destroy_img_view_(device_, iv, nullptr);
            }
            swap_views_.clear();
            swap_images_.clear();
            if (swapchain_ && pfn_destroy_swapchain_) {
                pfn_destroy_swapchain_(device_, swapchain_, nullptr);
                swapchain_ = VK_NULL_HANDLE;
            }
            if (pack_pipe_ && pfn_destroy_pipe_) pfn_destroy_pipe_(device_, pack_pipe_, nullptr);
            if (pack_blend_pipe_ && pfn_destroy_pipe_) pfn_destroy_pipe_(device_, pack_blend_pipe_, nullptr);
            if (meta_pipe_ && pfn_destroy_pipe_) pfn_destroy_pipe_(device_, meta_pipe_, nullptr);
            pack_pipe_ = VK_NULL_HANDLE;
            pack_blend_pipe_ = VK_NULL_HANDLE;
            meta_pipe_ = VK_NULL_HANDLE;
            if (pack_layout_ && pfn_destroy_pipe_layout_) pfn_destroy_pipe_layout_(device_, pack_layout_, nullptr);
            if (meta_layout_ && pfn_destroy_pipe_layout_) pfn_destroy_pipe_layout_(device_, meta_layout_, nullptr);
            pack_layout_ = VK_NULL_HANDLE;
            meta_layout_ = VK_NULL_HANDLE;
            if (desc_pool_ && pfn_destroy_desc_pool_) pfn_destroy_desc_pool_(device_, desc_pool_, nullptr);
            desc_pool_ = VK_NULL_HANDLE;
            if (pack_dsl_ && pfn_destroy_dsl_) pfn_destroy_dsl_(device_, pack_dsl_, nullptr);
            if (meta_dsl_ && pfn_destroy_dsl_) pfn_destroy_dsl_(device_, meta_dsl_, nullptr);
            pack_dsl_ = VK_NULL_HANDLE;
            meta_dsl_ = VK_NULL_HANDLE;
            if (render_pass_ && pfn_destroy_rp_) pfn_destroy_rp_(device_, render_pass_, nullptr);
            render_pass_ = VK_NULL_HANDLE;
            if (sampler_ && pfn_destroy_sampler_) pfn_destroy_sampler_(device_, sampler_, nullptr);
            sampler_ = VK_NULL_HANDLE;
            if (meta_ubo_mapped_ && meta_ubo_mem_ && pfn_unmap_mem_) {
                pfn_unmap_mem_(device_, meta_ubo_mem_);
                meta_ubo_mapped_ = nullptr;
            }
            if (meta_ubo_buf_ && pfn_destroy_buf_) pfn_destroy_buf_(device_, meta_ubo_buf_, nullptr);
            if (meta_ubo_mem_ && pfn_free_mem_) pfn_free_mem_(device_, meta_ubo_mem_, nullptr);
            meta_ubo_buf_ = VK_NULL_HANDLE;
            meta_ubo_mem_ = VK_NULL_HANDLE;
            if (acquire_sem_ && pfn_destroy_sem_) pfn_destroy_sem_(device_, acquire_sem_, nullptr);
            acquire_sem_ = VK_NULL_HANDLE;
            for (auto sem : render_done_sems_) {
                if (sem && pfn_destroy_sem_) pfn_destroy_sem_(device_, sem, nullptr);
            }
            render_done_sems_.clear();
        }
        if (kms_mode_ || !kms_bufs_.empty()) {
            for (auto& kb : kms_bufs_) kms_.RemoveFb(kb.fb_id, kb.gem_handle);
            kms_.Stop();
            for (auto& kb : kms_bufs_) {
                if (device_ && kb.fence && pfn_destroy_fence_) pfn_destroy_fence_(device_, kb.fence, nullptr);
                if (device_ && kb.done_sem && pfn_destroy_sem_) pfn_destroy_sem_(device_, kb.done_sem, nullptr);
                if (kb.dmabuf_fd >= 0) ::close(kb.dmabuf_fd);
                if (device_ && kb.img && pfn_destroy_image_) pfn_destroy_image_(device_, kb.img, nullptr);
                if (device_ && kb.mem && pfn_free_mem_) pfn_free_mem_(device_, kb.mem, nullptr);
                if (device_ && kb.lbuf && pfn_destroy_buf_) pfn_destroy_buf_(device_, kb.lbuf, nullptr);
                if (device_ && kb.lmem && pfn_free_mem_) pfn_free_mem_(device_, kb.lmem, nullptr);
            }
            kms_bufs_.clear();
            if (device_ && kms_cmd_pool_ && pfn_destroy_cmd_pool_) {
                pfn_destroy_cmd_pool_(device_, kms_cmd_pool_, nullptr);  // frees the per-buffer cmd buffers
            }
            kms_cmd_pool_ = VK_NULL_HANDLE;
            kms_mode_ = false;
            kms_modeset_done_ = false;
        }

        if (instance_) {
            if (surface_ && pfn_destroy_surface_) {
                pfn_destroy_surface_(instance_, surface_, nullptr);
                surface_ = VK_NULL_HANDLE;
            }
            if (acquired_display_ != VK_NULL_HANDLE && pfn_release_display_) {
                pfn_release_display_(phys_, acquired_display_);
                acquired_display_ = VK_NULL_HANDLE;
            }
        }
        if (lease_.lease_fd >= 0) {
            ::close(lease_.lease_fd);
            lease_.lease_fd = -1;
        }
        if (lease_.wl_fd >= 0) {
            ::close(lease_.wl_fd);
            lease_.wl_fd = -1;
        }
        active_.store(false, std::memory_order_release);
        swap_w_ = 0;
        swap_h_ = 0;
    }

    // Record and submit zero-copy GPU DP-VR frame:
    //   1. Pack Left + Right eye VkImages -> (0..swap_w/2, 2..swap_h-2) and (swap_w/2..swap_w, 2..swap_h-2)
    //      (Layer 0 opaque + Layers 1..N-1 alpha-blended SteamVR overlays/Dashboard)
    //   2. Encode 457-bit metadata -> row 0 (row 1 guard) and row swap_h-1 (row swap_h-2 guard)
    //   3. Present directly to DisplayPort HMD swapchain.
    // `wait_sems`/`wait_vals`: SteamVR's per-texture timeline semaphores. With KMS scanout they make
    // the present fully asynchronous: the GPU waits for them, the display waits for our render via
    // an IN_FENCE_FD sync_file, and this call returns right after vkQueueSubmit (no CPU waits).
    bool PresentDirect(
        VkCommandBuffer cmd_buf_in,
        VkFence fence_in,
        const DpEyeLayerInput* layers,
        uint32_t layer_count,
        const DpEyeMetadata& meta_left,
        const DpEyeMetadata& meta_right,
        int32_t dp_mode,
        int32_t dp_rotation,
        PresentTimings* out_timings = nullptr,
        const VkSemaphore* wait_sems = nullptr,
        const uint64_t* wait_vals = nullptr,
        uint32_t wait_cnt = 0) {
        if (out_timings) *out_timings = {};
        if (kms_lost_.exchange(false, std::memory_order_acq_rel)) {
            DpLog("[pico_dp] KMS: lease lost (page flips keep failing); releasing it and leasing again\n");
            Shutdown();
            return false;
        }
        if (!active_.load(std::memory_order_acquire) || swap_w_ < 920 || swap_h_ < 8 ||
            !layers || layer_count == 0) {
            return false;
        }
        const uint32_t nlayers = std::min(layer_count, kMaxDpLayers);

        VkImageView left_views[kMaxDpLayers]{};
        VkImageView right_views[kMaxDpLayers]{};
        VkImage unique_imgs[kMaxDpLayers * 2]{};
        uint32_t unique_cnt = 0;
        auto add_unique_img = [&](VkImage img) {
            for (uint32_t i = 0; i < unique_cnt; ++i) {
                if (unique_imgs[i] == img) return;
            }
            if (unique_cnt < kMaxDpLayers * 2) {
                unique_imgs[unique_cnt++] = img;
            }
        };
        for (uint32_t li = 0; li < nlayers; ++li) {
            left_views[li] = GetOrCreateEyeView(layers[li].left_img, layers[li].left_fmt);
            right_views[li] = GetOrCreateEyeView(layers[li].right_img, layers[li].right_fmt);
            if (left_views[li] == VK_NULL_HANDLE || right_views[li] == VK_NULL_HANDLE) {
                return false;
            }
            add_unique_img(layers[li].left_img);
            add_unique_img(layers[li].right_img);
        }

        const auto t_p0 = std::chrono::steady_clock::now();
        uint32_t img_idx = 0;
        VkResult acq = VK_SUCCESS;
        const bool async = CanSubmitKmsAsync() && wait_cnt > 0 && wait_sems && wait_vals;
        VkCommandBuffer cmd_buf = cmd_buf_in;
        VkFence fence = fence_in;
        if (async) {
            const int b = AcquireKmsBuffer();
            if (b < 0) return false;
            img_idx = static_cast<uint32_t>(b);
            cmd_buf = kms_bufs_[img_idx].cmd;
            fence = kms_bufs_[img_idx].fence;
        } else if (kms_mode_) {
            // 3 buffers round-robin: at most one is on screen and one is queued for the next flip.
            img_idx = kms_next_;
            kms_next_ = (kms_next_ + 1u) % static_cast<uint32_t>(kms_bufs_.size());
        } else {
            acq = pfn_acquire_next_(device_, swapchain_, 50'000'000ULL, acquire_sem_,
                                    VK_NULL_HANDLE, &img_idx);
        }
        const auto t_p1 = std::chrono::steady_clock::now();
        if (acq == VK_ERROR_OUT_OF_DATE_KHR || acq == VK_ERROR_SURFACE_LOST_KHR) {
            Shutdown();
            return false;
        }
        if ((acq != VK_SUCCESS && acq != VK_SUBOPTIMAL_KHR) || img_idx >= framebuffers_.size()) {
            return false;
        }
        // Descriptor/UBO slot: per buffer when frames overlap on the GPU, else slot 0.
        const uint32_t ds = async ? img_idx : 0u;

        // Update Left & Right eye sampler descriptors for all submitted layers
        VkDescriptorImageInfo dis[kMaxDpLayers * 2]{};
        VkWriteDescriptorSet writes[kMaxDpLayers * 2]{};
        for (uint32_t li = 0; li < nlayers; ++li) {
            const uint32_t idx_l = li * 2u;
            const uint32_t idx_r = li * 2u + 1u;
            dis[idx_l] = {sampler_, left_views[li], VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL};
            dis[idx_r] = {sampler_, right_views[li], VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL};

            writes[idx_l].sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET;
            writes[idx_l].dstSet = pack_desc_l_[ds][li];
            writes[idx_l].dstBinding = 0;
            writes[idx_l].descriptorCount = 1;
            writes[idx_l].descriptorType = VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER;
            writes[idx_l].pImageInfo = &dis[idx_l];

            writes[idx_r] = writes[idx_l];
            writes[idx_r].dstSet = pack_desc_r_[ds][li];
            writes[idx_r].pImageInfo = &dis[idx_r];
        }
        pfn_update_desc_(device_, nlayers * 2u, writes, 0, nullptr);

        // Official PICO Connect v20.6.7.8 `VideoProcessDPWindows` (`0x140324d38`) + `VideoProcessMetaData`
        // (`0x140351f90`): for `dp_mode == 1` (linear) and `dp_mode == 2` (fixed AADT), metadata gaze
        // stays `(0.0, 0.0)`. For `dp_mode == 3` (ET-AADT) the live eye-tracking gaze drives the
        // foveation (falls back to the centre without eye data). Lock it to the centre with
        // `PICO_DP_LIVE_GAZE=0` or a `dp-live-gaze` flag file containing 0.
        static const bool kDpLiveGaze = []() -> bool {
            if (const char* env = std::getenv("PICO_DP_LIVE_GAZE")) return env[0] != '0';
            const char* home = std::getenv("HOME");
            if (!home) return true;
            std::string f = std::string(home) + "/.local/share/pico-connect-linux/dp-live-gaze";
            int v = 1;
            if (FILE* fp = std::fopen(f.c_str(), "r")) {
                if (std::fscanf(fp, "%d", &v) != 1) v = 1;
                std::fclose(fp);
            }
            return v != 0;
        }();
        DpEyeMetadata q_meta_left = meta_left;
        DpEyeMetadata q_meta_right = meta_right;
        if (dp_mode == 3) {
            if (kDpLiveGaze) {
                SanitizeDpGaze(q_meta_left.gaze);
                SanitizeDpGaze(q_meta_right.gaze);
            } else {
                q_meta_left.gaze[0] = 0.5f;
                q_meta_left.gaze[1] = 0.5f;
                q_meta_right.gaze[0] = 0.5f;
                q_meta_right.gaze[1] = 0.5f;
            }
        } else {
            q_meta_left.gaze[0] = 0.0f;
            q_meta_left.gaze[1] = 0.0f;
            q_meta_right.gaze[0] = 0.0f;
            q_meta_right.gaze[1] = 0.0f;
        }

        auto sanitize_bounds = [](const vr::VRTextureBounds_t& b, float out[4]) {
            bool valid_u = std::fabs(b.uMax - b.uMin) > 1e-4f;
            bool valid_v = std::fabs(b.vMax - b.vMin) > 1e-4f;
            out[0] = valid_u ? b.uMin : 0.0f;
            out[1] = valid_u ? b.uMax : 1.0f;
            out[2] = valid_v ? b.vMin : 0.0f;
            out[3] = valid_v ? b.vMax : 1.0f;
        };
        float l_bounds0[4]{};
        float r_bounds0[4]{};
        sanitize_bounds(layers[0].left_bounds, l_bounds0);
        sanitize_bounds(layers[0].right_bounds, r_bounds0);

        if (q_meta_left.frame_index <= 3u) {
            DpLog("[pico_dp] Frame #%u: mode=%d rot=%d layers=%u bL=[%.2f,%.2f,%.2f,%.2f] bR=[%.2f,%.2f,%.2f,%.2f] "
                  "fovL=[%.4f,%.4f,%.4f,%.4f] fovR=[%.4f,%.4f,%.4f,%.4f] "
                  "q=[%.4f,%.4f,%.4f,%.4f] p=[%.3f,%.3f,%.3f] gL=[%.4f,%.4f] gR=[%.4f,%.4f]\n",
                  q_meta_left.frame_index, dp_mode, dp_rotation, nlayers,
                  l_bounds0[0], l_bounds0[1], l_bounds0[2], l_bounds0[3],
                  r_bounds0[0], r_bounds0[1], r_bounds0[2], r_bounds0[3],
                  q_meta_left.fov[0], q_meta_left.fov[1], q_meta_left.fov[2], q_meta_left.fov[3],
                  q_meta_right.fov[0], q_meta_right.fov[1], q_meta_right.fov[2], q_meta_right.fov[3],
                  q_meta_left.orientation[0], q_meta_left.orientation[1],
                  q_meta_left.orientation[2], q_meta_left.orientation[3],
                  q_meta_left.position[0], q_meta_left.position[1], q_meta_left.position[2],
                  q_meta_left.gaze[0], q_meta_left.gaze[1],
                  q_meta_right.gaze[0], q_meta_right.gaze[1]);
        }

        // Pack 457-bit metadata into Top UBO (slot 0, target_y=0.0) & Bottom UBO (slot 1, target_y=swap_h)
        const uint32_t half_w = swap_w_ / 2u;
        const uint32_t right_w = swap_w_ - half_w;
        const uint32_t active_h = swap_h_ - kDpMetadataRows;

        DpMetadataUbo ubo_top{};
        PackDpEyeMetadataWords(q_meta_left, &ubo_top.words[0]);
        PackDpEyeMetadataWords(q_meta_right, &ubo_top.words[16]);
        ubo_top.layout[0] = 0.0f;
        ubo_top.layout[1] = static_cast<float>(half_w);
        ubo_top.layout[2] = 0.0f;
        ubo_top.layout[3] = 0.0f;

        DpMetadataUbo ubo_bot = ubo_top;
        ubo_bot.layout[2] = static_cast<float>(swap_h_);

        auto* ubo_bytes = static_cast<uint8_t*>(meta_ubo_mapped_) + kUboSlotStride * 2u * ds;
        std::memcpy(ubo_bytes, &ubo_top, sizeof(DpMetadataUbo));
        std::memcpy(ubo_bytes + kUboSlotStride, &ubo_bot, sizeof(DpMetadataUbo));

        pfn_reset_fences_(device_, 1, &fence);
        pfn_reset_cmd_buf_(cmd_buf, 0);

        VkCommandBufferBeginInfo bi{};
        bi.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO;
        bi.flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT;
        pfn_begin_cmd_buf_(cmd_buf, &bi);

        // Acquire all unique SteamVR shared eye images from external queue into SHADER_READ_ONLY_OPTIMAL
        VkImageMemoryBarrier to_read[kMaxDpLayers * 2]{};
        for (uint32_t i = 0; i < unique_cnt; ++i) {
            to_read[i].sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER;
            to_read[i].srcAccessMask = 0;
            to_read[i].dstAccessMask = VK_ACCESS_SHADER_READ_BIT;
            to_read[i].oldLayout = VK_IMAGE_LAYOUT_GENERAL;
            to_read[i].newLayout = VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL;
            to_read[i].srcQueueFamilyIndex = VK_QUEUE_FAMILY_EXTERNAL;
            to_read[i].dstQueueFamilyIndex = queue_family_;
            to_read[i].image = unique_imgs[i];
            to_read[i].subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
        }
        pfn_cmd_barrier_(cmd_buf, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                         VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT, 0, 0, nullptr, 0, nullptr,
                         unique_cnt, to_read);

        // KMS scanout memory is shared with the display engine: acquire from / release to the
        // foreign queue family, as Vulkan requires for memory used outside the API.
        VkImageMemoryBarrier kms_bar{};
        kms_bar.sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER;
        kms_bar.image = kms_mode_ ? swap_images_[img_idx] : VK_NULL_HANDLE;
        kms_bar.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
        if (kms_mode_ && kms_foreign_ && !kms_linear_copy_) {
            kms_bar.srcAccessMask = 0;
            kms_bar.dstAccessMask = VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT;
            kms_bar.oldLayout = VK_IMAGE_LAYOUT_UNDEFINED;
            kms_bar.newLayout = VK_IMAGE_LAYOUT_GENERAL;
            kms_bar.srcQueueFamilyIndex = VK_QUEUE_FAMILY_FOREIGN_EXT;
            kms_bar.dstQueueFamilyIndex = queue_family_;
            pfn_cmd_barrier_(cmd_buf, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                             VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT, 0, 0, nullptr, 0, nullptr, 1,
                             &kms_bar);
        }

        VkRenderPassBeginInfo rpbi{};
        rpbi.sType = VK_STRUCTURE_TYPE_RENDER_PASS_BEGIN_INFO;
        rpbi.renderPass = render_pass_;
        rpbi.framebuffer = framebuffers_[img_idx];
        rpbi.renderArea = {{0, 0}, {swap_w_, swap_h_}};
        pfn_cmd_begin_rp_(cmd_buf, &rpbi, VK_SUBPASS_CONTENTS_INLINE);

        auto set_vp_sc = [&](float x, float y, float w, float h) {
            VkViewport vp{x, y, w, h, 0.0f, 1.0f};
            VkRect2D sc{{static_cast<int32_t>(x), static_cast<int32_t>(y)},
                        {static_cast<uint32_t>(w), static_cast<uint32_t>(h)}};
            pfn_cmd_set_vp_(cmd_buf, 0, 1, &vp);
            pfn_cmd_set_sc_(cmd_buf, 0, 1, &sc);
        };

        const bool swap_is_srgb = IsSrgbVkFormat(swap_fmt_);

        // Pass 1: Left & Right Eye DP packing (rows y = 2 .. swap_h - 2)
        // Layer 0 writes opaque; Layers 1..N-1 alpha-blend SteamVR overlays/Dashboard on top.
        for (uint32_t li = 0; li < nlayers; ++li) {
            pfn_cmd_bind_pipe_(cmd_buf, VK_PIPELINE_BIND_POINT_GRAPHICS,
                               (li == 0u) ? pack_pipe_ : pack_blend_pipe_);
            float lb[4]{};
            float rb[4]{};
            sanitize_bounds(layers[li].left_bounds, lb);
            sanitize_bounds(layers[li].right_bounds, rb);
            const int32_t encode_srgb_l =
                (!swap_is_srgb &&
                 (IsSrgbVkFormat(layers[li].left_fmt) ||
                  layers[li].left_fmt == VK_FORMAT_R16G16B16A16_SFLOAT))
                    ? 1
                    : 0;
            const int32_t encode_srgb_r =
                (!swap_is_srgb &&
                 (IsSrgbVkFormat(layers[li].right_fmt) ||
                  layers[li].right_fmt == VK_FORMAT_R16G16B16A16_SFLOAT))
                    ? 1
                    : 0;

            DpPackPush pc_l{
                {lb[0], lb[1], lb[2], lb[3]},
                {q_meta_left.gaze[0], q_meta_left.gaze[1]},
                dp_mode,
                dp_rotation,
                encode_srgb_l,
            };
            set_vp_sc(0.0f, 2.0f, static_cast<float>(half_w), static_cast<float>(active_h));
            pfn_cmd_bind_desc_(cmd_buf, VK_PIPELINE_BIND_POINT_GRAPHICS, pack_layout_, 0, 1,
                               &pack_desc_l_[ds][li], 0, nullptr);
            pfn_cmd_push_const_(cmd_buf, pack_layout_, VK_SHADER_STAGE_FRAGMENT_BIT, 0,
                                sizeof(DpPackPush), &pc_l);
            pfn_cmd_draw_(cmd_buf, 3, 1, 0, 0);

            DpPackPush pc_r{
                {rb[0], rb[1], rb[2], rb[3]},
                {q_meta_right.gaze[0], q_meta_right.gaze[1]},
                dp_mode,
                dp_rotation,
                encode_srgb_r,
            };
            set_vp_sc(static_cast<float>(half_w), 2.0f, static_cast<float>(right_w),
                      static_cast<float>(active_h));
            pfn_cmd_bind_desc_(cmd_buf, VK_PIPELINE_BIND_POINT_GRAPHICS, pack_layout_, 0, 1,
                               &pack_desc_r_[ds][li], 0, nullptr);
            pfn_cmd_push_const_(cmd_buf, pack_layout_, VK_SHADER_STAGE_FRAGMENT_BIT, 0,
                                sizeof(DpPackPush), &pc_r);
            pfn_cmd_draw_(cmd_buf, 3, 1, 0, 0);
        }

        // Pass 2A: Top 2 metadata rows (y = 0 bits, y = 1 black guard)
        pfn_cmd_bind_pipe_(cmd_buf, VK_PIPELINE_BIND_POINT_GRAPHICS, meta_pipe_);
        set_vp_sc(0.0f, 0.0f, static_cast<float>(swap_w_), 2.0f);
        pfn_cmd_bind_desc_(cmd_buf, VK_PIPELINE_BIND_POINT_GRAPHICS, meta_layout_, 0, 1,
                           &meta_desc_top_[ds], 0, nullptr);
        pfn_cmd_draw_(cmd_buf, 3, 1, 0, 0);

        // Pass 2B: Bottom 2 metadata rows (y = swap_h-2 black guard, y = swap_h-1 bits)
        set_vp_sc(0.0f, static_cast<float>(swap_h_ - 2u), static_cast<float>(swap_w_), 2.0f);
        pfn_cmd_bind_desc_(cmd_buf, VK_PIPELINE_BIND_POINT_GRAPHICS, meta_layout_, 0, 1,
                           &meta_desc_bot_[ds], 0, nullptr);
        pfn_cmd_draw_(cmd_buf, 3, 1, 0, 0);

        // Debug (PICO_DP_DEBUG_MARKERS=1): solid GREEN block in the left half and RED block in the
        // right half, at different positions, to check how the HMD's DP-in bridge splits the frame.
        static const bool kDebugMarkers = []() -> bool {
            const char* env = std::getenv("PICO_DP_DEBUG_MARKERS");
            if (env && env[0] == '1') return true;
            const char* home = std::getenv("HOME");
            if (!home) return false;
            std::string flag = std::string(home) + "/.local/share/pico-connect-linux/dp-debug-markers";
            return ::access(flag.c_str(), F_OK) == 0;
        }();
        if (kDebugMarkers && pfn_cmd_clear_attachments_) {
            VkClearAttachment ca[2]{};
            VkClearRect cr[2]{};
            ca[0].aspectMask = VK_IMAGE_ASPECT_COLOR_BIT;
            ca[0].colorAttachment = 0;
            ca[0].clearValue.color = {{0.0f, 1.0f, 0.0f, 1.0f}};
            cr[0].rect = {{400, 400}, {400, 400}};
            cr[0].layerCount = 1;
            ca[1] = ca[0];
            ca[1].clearValue.color = {{1.0f, 0.0f, 0.0f, 1.0f}};
            cr[1].rect = {{static_cast<int32_t>(half_w) + 1200, 400}, {400, 400}};
            cr[1].layerCount = 1;
            pfn_cmd_clear_attachments_(cmd_buf, 1, &ca[0], 1, &cr[0]);
            pfn_cmd_clear_attachments_(cmd_buf, 1, &ca[1], 1, &cr[1]);
        }

        pfn_cmd_end_rp_(cmd_buf);

        if (kms_mode_ && kms_linear_copy_) {
            // Render target -> exported pitch-linear scanout buffer, then hand it to the display.
            kms_bar.srcAccessMask = VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT;
            kms_bar.dstAccessMask = VK_ACCESS_TRANSFER_READ_BIT;
            kms_bar.oldLayout = VK_IMAGE_LAYOUT_GENERAL;
            kms_bar.newLayout = VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL;
            kms_bar.srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
            kms_bar.dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
            pfn_cmd_barrier_(cmd_buf, VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
                             VK_PIPELINE_STAGE_TRANSFER_BIT, 0, 0, nullptr, 0, nullptr, 1, &kms_bar);
            const KmsBuf& kb = kms_bufs_[img_idx];
            VkBufferImageCopy reg{};
            reg.bufferOffset = 0;
            reg.bufferRowLength = kb.pitch / 4u;
            reg.bufferImageHeight = swap_h_;
            reg.imageSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
            reg.imageOffset = {0, 0, 0};
            reg.imageExtent = {swap_w_, swap_h_, 1};
            pfn_cmd_copy_img_to_buf_(cmd_buf, kb.img, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, kb.lbuf, 1, &reg);
            VkBufferMemoryBarrier bb{};
            bb.sType = VK_STRUCTURE_TYPE_BUFFER_MEMORY_BARRIER;
            bb.srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT;
            bb.dstAccessMask = 0;
            bb.srcQueueFamilyIndex = kms_foreign_ ? queue_family_ : VK_QUEUE_FAMILY_IGNORED;
            bb.dstQueueFamilyIndex = kms_foreign_ ? VK_QUEUE_FAMILY_FOREIGN_EXT : VK_QUEUE_FAMILY_IGNORED;
            bb.buffer = kb.lbuf;
            bb.offset = 0;
            bb.size = VK_WHOLE_SIZE;
            pfn_cmd_barrier_(cmd_buf, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, 0, 0,
                             nullptr, 1, &bb, 0, nullptr);
        } else if (kms_mode_) {
            kms_bar.srcAccessMask = VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT;
            kms_bar.dstAccessMask = 0;
            kms_bar.oldLayout = VK_IMAGE_LAYOUT_GENERAL;
            kms_bar.newLayout = VK_IMAGE_LAYOUT_GENERAL;
            kms_bar.srcQueueFamilyIndex = kms_foreign_ ? queue_family_ : VK_QUEUE_FAMILY_IGNORED;
            kms_bar.dstQueueFamilyIndex = kms_foreign_ ? VK_QUEUE_FAMILY_FOREIGN_EXT : VK_QUEUE_FAMILY_IGNORED;
            pfn_cmd_barrier_(cmd_buf, VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
                             VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, 0, 0, nullptr, 0, nullptr, 1, &kms_bar);
        }

        // Release all unique SteamVR shared eye images back to external queue / GENERAL
        VkImageMemoryBarrier to_gen[kMaxDpLayers * 2]{};
        for (uint32_t i = 0; i < unique_cnt; ++i) {
            to_gen[i].sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER;
            to_gen[i].srcAccessMask = VK_ACCESS_SHADER_READ_BIT;
            to_gen[i].dstAccessMask = 0;
            to_gen[i].oldLayout = VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL;
            to_gen[i].newLayout = VK_IMAGE_LAYOUT_GENERAL;
            to_gen[i].srcQueueFamilyIndex = queue_family_;
            to_gen[i].dstQueueFamilyIndex = VK_QUEUE_FAMILY_EXTERNAL;
            to_gen[i].image = unique_imgs[i];
            to_gen[i].subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
        }
        pfn_cmd_barrier_(cmd_buf, VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT,
                         VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, 0, 0, nullptr, 0, nullptr,
                         unique_cnt, to_gen);

        pfn_end_cmd_buf_(cmd_buf);

        if (async) {
            KmsBuf& kb = kms_bufs_[img_idx];
            VkPipelineStageFlags wstages[kMaxDpLayers * 2]{};
            uint64_t sig_vals[1] = {0};
            for (uint32_t i = 0; i < wait_cnt; ++i) wstages[i] = VK_PIPELINE_STAGE_ALL_COMMANDS_BIT;
            VkTimelineSemaphoreSubmitInfo tsi{};
            tsi.sType = VK_STRUCTURE_TYPE_TIMELINE_SEMAPHORE_SUBMIT_INFO;
            tsi.waitSemaphoreValueCount = wait_cnt;
            tsi.pWaitSemaphoreValues = wait_vals;
            tsi.signalSemaphoreValueCount = 1;
            tsi.pSignalSemaphoreValues = sig_vals;
            VkSubmitInfo si{};
            si.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO;
            si.pNext = &tsi;
            si.waitSemaphoreCount = wait_cnt;
            si.pWaitSemaphores = wait_sems;
            si.pWaitDstStageMask = wstages;
            si.commandBufferCount = 1;
            si.pCommandBuffers = &cmd_buf;
            si.signalSemaphoreCount = 1;
            si.pSignalSemaphores = &kb.done_sem;
            if (pfn_queue_submit_(queue_, 1, &si, fence) != VK_SUCCESS) {
                Shutdown();
                return false;
            }
            if (out_timings) out_timings->submission = PresentSubmission::BufferFence;
            const auto t_p2 = std::chrono::steady_clock::now();
            int sync_fd = -1;
            VkSemaphoreGetFdInfoKHR gfi{};
            gfi.sType = VK_STRUCTURE_TYPE_SEMAPHORE_GET_FD_INFO_KHR;
            gfi.semaphore = kb.done_sem;
            gfi.handleType = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT;
            if (pfn_get_sem_fd_(device_, &gfi, &sync_fd) != VK_SUCCESS) sync_fd = -1;
            QueueKmsFlip(static_cast<int>(img_idx), sync_fd, q_meta_left.frame_index, t_p0);
            first_present_done_.store(true, std::memory_order_release);
            if (out_timings) {
                out_timings->acq_us = std::chrono::duration_cast<std::chrono::microseconds>(t_p1 - t_p0).count();
                out_timings->sub_us = std::chrono::duration_cast<std::chrono::microseconds>(t_p2 - t_p1).count();
                out_timings->pres_us = std::chrono::duration_cast<std::chrono::microseconds>(
                                           std::chrono::steady_clock::now() - t_p2)
                                           .count();
                out_timings->img_idx = img_idx;
            }
            return true;
        }

        if (kms_mode_) {
            VkPipelineStageFlags wstages[kMaxDpLayers * 2]{};
            for (uint32_t i = 0; i < wait_cnt && i < kMaxDpLayers * 2; ++i) wstages[i] = VK_PIPELINE_STAGE_ALL_COMMANDS_BIT;
            VkTimelineSemaphoreSubmitInfo tsi{};
            tsi.sType = VK_STRUCTURE_TYPE_TIMELINE_SEMAPHORE_SUBMIT_INFO;
            tsi.waitSemaphoreValueCount = wait_cnt;
            tsi.pWaitSemaphoreValues = wait_vals;
            VkSubmitInfo si{};
            si.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO;
            if (wait_cnt > 0 && wait_sems && wait_vals) {
                si.pNext = &tsi;
                si.waitSemaphoreCount = wait_cnt;
                si.pWaitSemaphores = wait_sems;
                si.pWaitDstStageMask = wstages;
            }
            si.commandBufferCount = 1;
            si.pCommandBuffers = &cmd_buf;
            if (pfn_queue_submit_(queue_, 1, &si, fence) != VK_SUCCESS) {
                Shutdown();
                return false;
            }
            if (out_timings) out_timings->submission = PresentSubmission::CallerFence;
            const auto t_p2 = std::chrono::steady_clock::now();
            if (!PresentKms(fence, img_idx)) return false;
            const auto t_p3 = std::chrono::steady_clock::now();
            first_present_done_.store(true, std::memory_order_release);
            if (out_timings) {
                out_timings->acq_us = 0;
                out_timings->sub_us =
                    std::chrono::duration_cast<std::chrono::microseconds>(t_p2 - t_p1).count();
                out_timings->pres_us =
                    std::chrono::duration_cast<std::chrono::microseconds>(t_p3 - t_p2).count();
                out_timings->img_idx = img_idx;
            }
            return true;
        }

        VkSemaphore done_sem = render_done_sems_[img_idx];
        VkPipelineStageFlags wait_stage = VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT;
        VkSubmitInfo si{};
        si.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO;
        si.waitSemaphoreCount = 1;
        si.pWaitSemaphores = &acquire_sem_;
        si.pWaitDstStageMask = &wait_stage;
        si.commandBufferCount = 1;
        si.pCommandBuffers = &cmd_buf;
        si.signalSemaphoreCount = 1;
        si.pSignalSemaphores = &done_sem;
        if (pfn_queue_submit_(queue_, 1, &si, fence) != VK_SUCCESS) {
            Shutdown();
            return false;
        }
        if (out_timings) out_timings->submission = PresentSubmission::CallerFence;
        const auto t_p2 = std::chrono::steady_clock::now();

        VkPresentInfoKHR pi{};
        pi.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR;
        pi.waitSemaphoreCount = 1;
        pi.pWaitSemaphores = &done_sem;
        pi.swapchainCount = 1;
        pi.pSwapchains = &swapchain_;
        pi.pImageIndices = &img_idx;
        VkResult pres = pfn_queue_present_(queue_, &pi);
        const auto t_p3 = std::chrono::steady_clock::now();
        if (pres != VK_SUCCESS && pres != VK_SUBOPTIMAL_KHR) {
            Shutdown();
            return false;
        }
        first_present_done_.store(true, std::memory_order_release);
        if (out_timings) {
            out_timings->acq_us =
                std::chrono::duration_cast<std::chrono::microseconds>(t_p1 - t_p0).count();
            out_timings->sub_us =
                std::chrono::duration_cast<std::chrono::microseconds>(t_p2 - t_p1).count();
            out_timings->pres_us =
                std::chrono::duration_cast<std::chrono::microseconds>(t_p3 - t_p2).count();
            out_timings->img_idx = img_idx;
        }
        return true;
    }

private:
    static constexpr VkDeviceSize kUboSlotStride = 256;
    struct KmsBuf {
        VkImage img = VK_NULL_HANDLE;
        VkDeviceMemory mem = VK_NULL_HANDLE;
        // Linear-copy mode: `img` is a private render target, `lbuf` the exported scanout buffer.
        VkBuffer lbuf = VK_NULL_HANDLE;
        VkDeviceMemory lmem = VK_NULL_HANDLE;
        uint32_t pitch = 0;
        // Async present: per-buffer command buffer, fence, and SYNC_FD-exportable "render done".
        VkCommandBuffer cmd = VK_NULL_HANDLE;
        VkFence fence = VK_NULL_HANDLE;
        VkSemaphore done_sem = VK_NULL_HANDLE;
        bool watch_pending = false;                       // GPU-done watcher still owns `fence`
        std::chrono::steady_clock::time_point gpu_done{}; // when this buffer's render finished
        int dmabuf_fd = -1;
        uint32_t fb_id = 0;
        uint32_t gem_handle = 0;
    };

    template <typename T>
    void LoadInst(T& fn, const char* name) {
        fn = pfn_get_inst_ ? reinterpret_cast<T>(pfn_get_inst_(instance_, name)) : nullptr;
    }
    template <typename T>
    void LoadDev(T& fn, const char* name) {
        fn = pfn_get_dev_ ? reinterpret_cast<T>(pfn_get_dev_(device_, name)) : nullptr;
    }

    void LoadProcs() {
        LoadInst(pfn_get_disp_props_, "vkGetPhysicalDeviceDisplayPropertiesKHR");
        LoadInst(pfn_get_disp_planes_, "vkGetPhysicalDeviceDisplayPlanePropertiesKHR");
        LoadInst(pfn_get_plane_displays_, "vkGetDisplayPlaneSupportedDisplaysKHR");
        LoadInst(pfn_get_disp_modes_, "vkGetDisplayModePropertiesKHR");
        LoadInst(pfn_create_disp_mode_, "vkCreateDisplayModeKHR");
        LoadInst(pfn_create_display_surf_, "vkCreateDisplayPlaneSurfaceKHR");
        LoadInst(pfn_destroy_surface_, "vkDestroySurfaceKHR");
        LoadInst(pfn_get_surf_support_, "vkGetPhysicalDeviceSurfaceSupportKHR");
        LoadInst(pfn_get_surf_caps_, "vkGetPhysicalDeviceSurfaceCapabilitiesKHR");
        LoadInst(pfn_get_surf_fmts_, "vkGetPhysicalDeviceSurfaceFormatsKHR");
        LoadInst(pfn_get_surf_present_, "vkGetPhysicalDeviceSurfacePresentModesKHR");
        LoadInst(pfn_get_drm_display_, "vkGetDrmDisplayEXT");
        LoadInst(pfn_acquire_drm_display_, "vkAcquireDrmDisplayEXT");
        LoadInst(pfn_release_display_, "vkReleaseDisplayEXT");

        LoadDev(pfn_dev_wait_idle_, "vkDeviceWaitIdle");
        LoadDev(pfn_create_swapchain_, "vkCreateSwapchainKHR");
        LoadDev(pfn_destroy_swapchain_, "vkDestroySwapchainKHR");
        LoadDev(pfn_get_swap_imgs_, "vkGetSwapchainImagesKHR");
        LoadDev(pfn_acquire_next_, "vkAcquireNextImageKHR");
        LoadDev(pfn_queue_present_, "vkQueuePresentKHR");
        LoadDev(pfn_create_img_view_, "vkCreateImageView");
        LoadDev(pfn_destroy_img_view_, "vkDestroyImageView");
        LoadDev(pfn_create_sampler_, "vkCreateSampler");
        LoadDev(pfn_destroy_sampler_, "vkDestroySampler");
        LoadDev(pfn_create_shader_, "vkCreateShaderModule");
        LoadDev(pfn_destroy_shader_, "vkDestroyShaderModule");
        LoadDev(pfn_create_rp_, "vkCreateRenderPass");
        LoadDev(pfn_destroy_rp_, "vkDestroyRenderPass");
        LoadDev(pfn_create_fb_, "vkCreateFramebuffer");
        LoadDev(pfn_destroy_fb_, "vkDestroyFramebuffer");
        LoadDev(pfn_create_dsl_, "vkCreateDescriptorSetLayout");
        LoadDev(pfn_destroy_dsl_, "vkDestroyDescriptorSetLayout");
        LoadDev(pfn_create_desc_pool_, "vkCreateDescriptorPool");
        LoadDev(pfn_destroy_desc_pool_, "vkDestroyDescriptorPool");
        LoadDev(pfn_alloc_desc_, "vkAllocateDescriptorSets");
        LoadDev(pfn_update_desc_, "vkUpdateDescriptorSets");
        LoadDev(pfn_create_pipe_layout_, "vkCreatePipelineLayout");
        LoadDev(pfn_destroy_pipe_layout_, "vkDestroyPipelineLayout");
        LoadDev(pfn_create_gfx_pipes_, "vkCreateGraphicsPipelines");
        LoadDev(pfn_destroy_pipe_, "vkDestroyPipeline");
        LoadDev(pfn_create_buf_, "vkCreateBuffer");
        LoadDev(pfn_destroy_buf_, "vkDestroyBuffer");
        LoadDev(pfn_get_buf_reqs_, "vkGetBufferMemoryRequirements");
        LoadDev(pfn_alloc_mem_, "vkAllocateMemory");
        LoadDev(pfn_free_mem_, "vkFreeMemory");
        LoadDev(pfn_bind_buf_mem_, "vkBindBufferMemory");
        LoadDev(pfn_map_mem_, "vkMapMemory");
        LoadDev(pfn_unmap_mem_, "vkUnmapMemory");
        LoadDev(pfn_create_sem_, "vkCreateSemaphore");
        LoadDev(pfn_destroy_sem_, "vkDestroySemaphore");
        LoadDev(pfn_reset_fences_, "vkResetFences");
        LoadDev(pfn_reset_cmd_buf_, "vkResetCommandBuffer");
        LoadDev(pfn_begin_cmd_buf_, "vkBeginCommandBuffer");
        LoadDev(pfn_end_cmd_buf_, "vkEndCommandBuffer");
        LoadDev(pfn_cmd_barrier_, "vkCmdPipelineBarrier");
        LoadDev(pfn_cmd_begin_rp_, "vkCmdBeginRenderPass");
        LoadDev(pfn_cmd_end_rp_, "vkCmdEndRenderPass");
        LoadDev(pfn_cmd_bind_pipe_, "vkCmdBindPipeline");
        LoadDev(pfn_cmd_bind_desc_, "vkCmdBindDescriptorSets");
        LoadDev(pfn_cmd_push_const_, "vkCmdPushConstants");
        LoadDev(pfn_cmd_set_vp_, "vkCmdSetViewport");
        LoadDev(pfn_cmd_set_sc_, "vkCmdSetScissor");
        LoadDev(pfn_cmd_draw_, "vkCmdDraw");
        LoadDev(pfn_cmd_clear_attachments_, "vkCmdClearAttachments");
        LoadDev(pfn_queue_submit_, "vkQueueSubmit");
        LoadDev(pfn_register_disp_event_, "vkRegisterDisplayEventEXT");
        LoadDev(pfn_wait_fences_, "vkWaitForFences");
        LoadDev(pfn_destroy_fence_, "vkDestroyFence");
        LoadInst(pfn_get_fmt_props2_, "vkGetPhysicalDeviceFormatProperties2");
        LoadDev(pfn_create_image_, "vkCreateImage");
        LoadDev(pfn_destroy_image_, "vkDestroyImage");
        LoadDev(pfn_get_img_reqs_, "vkGetImageMemoryRequirements");
        LoadDev(pfn_bind_img_mem_, "vkBindImageMemory");
        LoadDev(pfn_get_subres_layout_, "vkGetImageSubresourceLayout");
        LoadDev(pfn_get_img_mod_props_, "vkGetImageDrmFormatModifierPropertiesEXT");
        LoadDev(pfn_get_mem_fd_, "vkGetMemoryFdKHR");
        LoadDev(pfn_cmd_copy_img_to_buf_, "vkCmdCopyImageToBuffer");
        LoadDev(pfn_get_mem_fd_props_, "vkGetMemoryFdPropertiesKHR");
        LoadDev(pfn_get_sem_fd_, "vkGetSemaphoreFdKHR");
        LoadDev(pfn_create_cmd_pool_, "vkCreateCommandPool");
        LoadDev(pfn_destroy_cmd_pool_, "vkDestroyCommandPool");
        LoadDev(pfn_alloc_cmd_bufs_, "vkAllocateCommandBuffers");
        LoadDev(pfn_create_fence_, "vkCreateFence");
        LoadDev(pfn_get_fence_status_, "vkGetFenceStatus");
    }

    bool HasRequiredProcs() const {
        return pfn_get_disp_modes_ && pfn_get_disp_planes_ && pfn_get_plane_displays_ &&
               pfn_create_display_surf_ && pfn_destroy_surface_ && pfn_get_surf_support_ &&
               pfn_get_surf_caps_ && pfn_get_surf_fmts_ && pfn_create_swapchain_ &&
               pfn_destroy_swapchain_ && pfn_get_swap_imgs_ && pfn_acquire_next_ &&
               pfn_queue_present_ && pfn_create_img_view_ && pfn_destroy_img_view_ &&
               pfn_create_sampler_ && pfn_destroy_sampler_ && pfn_create_shader_ &&
               pfn_destroy_shader_ && pfn_create_rp_ && pfn_destroy_rp_ && pfn_create_fb_ &&
               pfn_destroy_fb_ && pfn_create_dsl_ && pfn_destroy_dsl_ && pfn_create_desc_pool_ &&
               pfn_destroy_desc_pool_ && pfn_alloc_desc_ && pfn_update_desc_ &&
               pfn_create_pipe_layout_ && pfn_destroy_pipe_layout_ && pfn_create_gfx_pipes_ &&
               pfn_destroy_pipe_ && pfn_create_buf_ && pfn_destroy_buf_ && pfn_get_buf_reqs_ &&
               pfn_alloc_mem_ && pfn_free_mem_ && pfn_bind_buf_mem_ && pfn_map_mem_ &&
               pfn_unmap_mem_ && pfn_create_sem_ && pfn_destroy_sem_ && pfn_reset_fences_ &&
               pfn_reset_cmd_buf_ && pfn_begin_cmd_buf_ && pfn_end_cmd_buf_ && pfn_cmd_barrier_ &&
               pfn_cmd_begin_rp_ && pfn_cmd_end_rp_ && pfn_cmd_bind_pipe_ && pfn_cmd_bind_desc_ &&
               pfn_cmd_push_const_ && pfn_cmd_set_vp_ && pfn_cmd_set_sc_ && pfn_cmd_draw_ &&
               pfn_queue_submit_;
    }

    uint32_t FindMemoryType(uint32_t type_bits, VkMemoryPropertyFlags flags) const {
        for (uint32_t i = 0; i < mem_props_.memoryTypeCount; ++i) {
            if ((type_bits & (1u << i)) &&
                (mem_props_.memoryTypes[i].propertyFlags & flags) == flags) {
                return i;
            }
        }
        return UINT32_MAX;
    }

    VkImageView GetOrCreateEyeView(VkImage img, VkFormat fmt) {
        auto it = eye_views_.find(img);
        if (it != eye_views_.end()) return it->second;
        if (!pfn_create_img_view_) return VK_NULL_HANDLE;
        VkImageViewCreateInfo ivci{};
        ivci.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO;
        ivci.image = img;
        ivci.viewType = VK_IMAGE_VIEW_TYPE_2D;
        ivci.format = fmt;
        ivci.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
        VkImageView view = VK_NULL_HANDLE;
        if (pfn_create_img_view_(device_, &ivci, nullptr, &view) != VK_SUCCESS) {
            return VK_NULL_HANDLE;
        }
        eye_views_[img] = view;
        return view;
    }

    bool AcquireTargetDisplay(VkDisplayKHR& out_disp) {
        // Path A: Wayland wp_drm_lease_v1 (KWin 6 / wlroots)
        if (pfn_get_drm_display_ && pfn_acquire_drm_display_) {
            WaylandLeaseResult lr{};
            if (WaylandDrmLeaseClient::TryAcquire(lr)) {
                VkDisplayKHR d = VK_NULL_HANDLE;
                VkResult r1 = pfn_get_drm_display_(phys_, lr.lease_fd, lr.drm_connector_id, &d);
                VkResult r2 = (r1 == VK_SUCCESS && d != VK_NULL_HANDLE)
                                  ? pfn_acquire_drm_display_(phys_, lr.lease_fd, d)
                                  : VK_ERROR_INITIALIZATION_FAILED;
                if (r1 == VK_SUCCESS && d != VK_NULL_HANDLE && r2 == VK_SUCCESS) {
                    DpLog("[pico_dp] Acquired Wayland DRM lease display: conn='%s' drm_id=%u\n",
                          lr.connector_name.c_str(), lr.drm_connector_id);
                    lease_ = lr;
                    acquired_display_ = d;
                    out_disp = d;
                    return true;
                }
                DpLog("[pico_dp] Wayland DRM lease Vulkan acquire failed: conn='%s' drm_id=%u get=%d acq=%d\n",
                      lr.connector_name.c_str(), lr.drm_connector_id, static_cast<int>(r1), static_cast<int>(r2));
                ::close(lr.lease_fd);
                ::close(lr.wl_fd);
            }
        } else {
            DpLog("[pico_dp] VK_EXT_acquire_drm_display procs missing (get=%d acq=%d)\n",
                  pfn_get_drm_display_ ? 1 : 0, pfn_acquire_drm_display_ ? 1 : 0);
        }

        // Path B: Direct Vulkan VK_KHR_display enumeration
        if (!pfn_get_disp_props_ || !pfn_get_disp_modes_) {
            DpLog("[pico_dp] VK_KHR_display procs missing\n");
            return false;
        }
        uint32_t dcount = 0;
        VkResult dr = pfn_get_disp_props_(phys_, &dcount, nullptr);
        if (dr != VK_SUCCESS || dcount == 0) {
            DpLog("[pico_dp] VK_KHR_display returned count=%u (res=%d)\n", dcount, static_cast<int>(dr));
            return false;
        }
        std::vector<VkDisplayPropertiesKHR> dprops(dcount);
        if (pfn_get_disp_props_(phys_, &dcount, dprops.data()) != VK_SUCCESS) return false;
        DpLog("[pico_dp] VK_KHR_display enumerated %u display(s)\n", dcount);

        const char* env_conn = std::getenv("PICO_DP_CONNECTOR");
        for (const auto& dp : dprops) {
            std::string name = dp.displayName ? dp.displayName : "";
            DpLog("[pico_dp]   VK_KHR_display: '%s' (%ux%u)\n", name.c_str(),
                  dp.physicalResolution.width, dp.physicalResolution.height);
            if (env_conn && *env_conn) {
                if (name.find(env_conn) != std::string::npos) {
                    out_disp = dp.display;
                    return true;
                }
                continue;
            }
            if (name.find("PICO") != std::string::npos || name.find("PIR") != std::string::npos ||
                name.find("Space") != std::string::npos || name.find("Swan") != std::string::npos) {
                out_disp = dp.display;
                return true;
            }
            uint32_t mcnt = 0;
            if (pfn_get_disp_modes_(phys_, dp.display, &mcnt, nullptr) == VK_SUCCESS && mcnt > 0) {
                std::vector<VkDisplayModePropertiesKHR> modes(mcnt);
                pfn_get_disp_modes_(phys_, dp.display, &mcnt, modes.data());
                for (const auto& m : modes) {
                    if (m.parameters.visibleRegion.width == kDpTargetWidth &&
                        m.parameters.visibleRegion.height == kDpTargetHeight) {
                        out_disp = dp.display;
                        return true;
                    }
                }
            }
        }
        DpLog("[pico_dp] No matching PICO DP display found on primary Vulkan GPU\n");
        return false;
    }

    bool InitOutput() {
        VkDisplayKHR display = VK_NULL_HANDLE;
        if (!AcquireTargetDisplay(display) || display == VK_NULL_HANDLE) return false;

        // Pick exact 5176x2804@90Hz mode (or create it if EDID omitted it)
        uint32_t mcnt = 0;
        VkDisplayModeKHR chosen_mode = VK_NULL_HANDLE;
        uint32_t best_w = 0, best_h = 0;
        uint32_t best_rate_mhz = 0;
        uint32_t best_rate_diff = UINT32_MAX;
        if (pfn_get_disp_modes_(phys_, display, &mcnt, nullptr) == VK_SUCCESS && mcnt > 0) {
            std::vector<VkDisplayModePropertiesKHR> modes(mcnt);
            pfn_get_disp_modes_(phys_, display, &mcnt, modes.data());
            DpLog("[pico_dp] InitOutput: %u display mode(s) enumerated:\n", mcnt);
            for (const auto& m : modes) {
                const auto& r = m.parameters.visibleRegion;
                DpLog("[pico_dp]   mode: %ux%u @ %u mHz\n",
                      r.width, r.height, m.parameters.refreshRate);
                if (r.width == DpTargetWidth() && r.height == DpTargetHeight()) {
                    uint32_t diff = (m.parameters.refreshRate > DpTargetRefreshMhz())
                                        ? (m.parameters.refreshRate - DpTargetRefreshMhz())
                                        : (DpTargetRefreshMhz() - m.parameters.refreshRate);
                    if (diff < best_rate_diff) {
                        best_rate_diff = diff;
                        best_rate_mhz = m.parameters.refreshRate;
                        chosen_mode = m.displayMode;
                        best_w = r.width;
                        best_h = r.height;
                    }
                }
            }
            if (chosen_mode == VK_NULL_HANDLE && std::getenv("PICO_DP_ALLOW_ANY_MODE")) {
                chosen_mode = modes[0].displayMode;
                best_w = modes[0].parameters.visibleRegion.width;
                best_h = modes[0].parameters.visibleRegion.height;
                best_rate_mhz = modes[0].parameters.refreshRate;
            }
        }
        if (DpTestModeOverride().mhz != 0 && best_rate_diff > 500) {
            DpLog("[pico_dp] InitOutput: test refresh %u mHz not in EDID, creating custom mode\n",
                  DpTargetRefreshMhz());
            chosen_mode = VK_NULL_HANDLE;
        }
        if (chosen_mode == VK_NULL_HANDLE && pfn_create_disp_mode_) {
            VkDisplayModeCreateInfoKHR dmci{};
            dmci.sType = VK_STRUCTURE_TYPE_DISPLAY_MODE_CREATE_INFO_KHR;
            dmci.parameters.visibleRegion = {DpTargetWidth(), DpTargetHeight()};
            dmci.parameters.refreshRate = DpTargetRefreshMhz();
            const VkResult cr = pfn_create_disp_mode_(phys_, display, &dmci, nullptr, &chosen_mode);
            DpLog("[pico_dp] InitOutput: vkCreateDisplayModeKHR(%ux%u @ %u mHz) -> %d\n",
                  DpTargetWidth(), DpTargetHeight(), DpTargetRefreshMhz(), static_cast<int>(cr));
            if (cr == VK_SUCCESS) {
                best_w = DpTargetWidth();
                best_h = DpTargetHeight();
                best_rate_mhz = DpTargetRefreshMhz();
            }
        }
        if (chosen_mode == VK_NULL_HANDLE || best_w < 920 || best_h < 8) {
            DpLog("[pico_dp] InitOutput: no valid 5176x2804 display mode found (mcnt=%u)\n", mcnt);
            return false;
        }
        DpLog("[pico_dp] InitOutput: selected display mode %ux%u @ %u mHz (rate_diff=%u mHz)\n",
              best_w, best_h, best_rate_mhz, best_rate_diff);

        // Find a compatible display plane (fail cleanly instead of guessing plane 0)
        uint32_t plane_idx = 0;
        uint32_t plane_stack = 0;
        bool found_plane = false;
        {
            uint32_t pcnt = 0;
            if (pfn_get_disp_planes_(phys_, &pcnt, nullptr) == VK_SUCCESS && pcnt > 0) {
                std::vector<VkDisplayPlanePropertiesKHR> pprops(pcnt);
                if (pfn_get_disp_planes_(phys_, &pcnt, pprops.data()) == VK_SUCCESS) {
                    for (uint32_t i = 0; i < pcnt; ++i) {
                        if (pprops[i].currentDisplay != VK_NULL_HANDLE &&
                            pprops[i].currentDisplay != display) {
                            continue;
                        }
                        uint32_t scnt = 0;
                        if (pfn_get_plane_displays_(phys_, i, &scnt, nullptr) != VK_SUCCESS || scnt == 0) {
                            continue;
                        }
                        std::vector<VkDisplayKHR> supp(scnt);
                        if (pfn_get_plane_displays_(phys_, i, &scnt, supp.data()) != VK_SUCCESS) {
                            continue;
                        }
                        if (std::find(supp.begin(), supp.end(), display) != supp.end()) {
                            plane_idx = i;
                            plane_stack = pprops[i].currentStackIndex;
                            found_plane = true;
                            break;
                        }
                    }
                }
            }
        }
        if (!found_plane) {
            DpLog("[pico_dp] InitOutput: no compatible display plane found\n");
            return false;
        }

        VkDisplaySurfaceCreateInfoKHR dsci{};
        dsci.sType = VK_STRUCTURE_TYPE_DISPLAY_SURFACE_CREATE_INFO_KHR;
        dsci.displayMode = chosen_mode;
        dsci.planeIndex = plane_idx;
        dsci.planeStackIndex = plane_stack;
        dsci.transform = VK_SURFACE_TRANSFORM_IDENTITY_BIT_KHR;
        dsci.globalAlpha = 1.0f;
        dsci.alphaMode = VK_DISPLAY_PLANE_ALPHA_OPAQUE_BIT_KHR;
        dsci.imageExtent = {best_w, best_h};
        if (pfn_create_display_surf_(instance_, &dsci, nullptr, &surface_) != VK_SUCCESS) {
            return false;
        }

        VkBool32 surf_supported = VK_FALSE;
        if (pfn_get_surf_support_(phys_, queue_family_, surface_, &surf_supported) != VK_SUCCESS ||
            surf_supported != VK_TRUE) {
            return false;
        }

        VkSurfaceCapabilitiesKHR caps{};
        if (pfn_get_surf_caps_(phys_, surface_, &caps) != VK_SUCCESS) return false;

        // Log supported present modes & surface capabilities for DP-1 diagnostics
        if (pfn_get_surf_present_) {
            uint32_t pmcnt = 0;
            if (pfn_get_surf_present_(phys_, surface_, &pmcnt, nullptr) == VK_SUCCESS && pmcnt > 0) {
                std::vector<VkPresentModeKHR> pms(pmcnt);
                if (pfn_get_surf_present_(phys_, surface_, &pmcnt, pms.data()) == VK_SUCCESS) {
                    std::string pmlist;
                    for (uint32_t i = 0; i < pmcnt; ++i) {
                        if (i > 0) pmlist += ",";
                        pmlist += std::to_string(static_cast<int>(pms[i]));
                    }
                    DpLog("[pico_dp] InitOutput: caps minImg=%u maxImg=%u curTf=0x%x suppTf=0x%x presentModes=[%s]\n",
                          caps.minImageCount, caps.maxImageCount,
                          static_cast<unsigned>(caps.currentTransform),
                          static_cast<unsigned>(caps.supportedTransforms),
                          pmlist.c_str());
                }
            }
        }

        // Prefer R8G8B8A8_UNORM (official NV_FORMAT 0x20 -> DXGI_FORMAT_R8G8B8A8_UNORM),
        // fallback to B8G8R8A8_UNORM or A2B10G10R10_UNORM_PACK32.
        uint32_t fcnt = 0;
        if (pfn_get_surf_fmts_(phys_, surface_, &fcnt, nullptr) != VK_SUCCESS || fcnt == 0) {
            return false;
        }
        std::vector<VkSurfaceFormatKHR> fmts(fcnt);
        if (pfn_get_surf_fmts_(phys_, surface_, &fcnt, fmts.data()) != VK_SUCCESS) return false;
        {
            std::string fmtlist;
            for (uint32_t i = 0; i < fcnt && i < 12u; ++i) {
                if (i > 0) fmtlist += ",";
                fmtlist += std::to_string(static_cast<int>(fmts[i].format)) + "/" +
                           std::to_string(static_cast<int>(fmts[i].colorSpace));
            }
            DpLog("[pico_dp] InitOutput: surfaceFormats(%u)=[%s]\n", fcnt, fmtlist.c_str());
        }
        VkSurfaceFormatKHR chosen_fmt = fmts[0];
        for (VkFormat pref : {VK_FORMAT_R8G8B8A8_UNORM, VK_FORMAT_A8B8G8R8_UNORM_PACK32,
                              VK_FORMAT_B8G8R8A8_UNORM, VK_FORMAT_A2B10G10R10_UNORM_PACK32}) {
            auto it = std::find_if(fmts.begin(), fmts.end(),
                                   [pref](const VkSurfaceFormatKHR& f) { return f.format == pref; });
            if (it != fmts.end()) {
                chosen_fmt = *it;
                break;
            }
        }
        swap_fmt_ = chosen_fmt.format;
        swap_w_ = (caps.currentExtent.width != UINT32_MAX) ? caps.currentExtent.width : best_w;
        swap_h_ = (caps.currentExtent.height != UINT32_MAX) ? caps.currentExtent.height : best_h;

        uint32_t img_cnt = std::max(caps.minImageCount, 2u);
        if (caps.maxImageCount > 0) img_cnt = std::min(img_cnt, caps.maxImageCount);

        VkSurfaceTransformFlagBitsKHR pre_tf =
            (caps.supportedTransforms & VK_SURFACE_TRANSFORM_IDENTITY_BIT_KHR)
                ? VK_SURFACE_TRANSFORM_IDENTITY_BIT_KHR
                : caps.currentTransform;
        VkCompositeAlphaFlagBitsKHR comp_alpha = VK_COMPOSITE_ALPHA_OPAQUE_BIT_KHR;
        for (VkCompositeAlphaFlagBitsKHR ca : {VK_COMPOSITE_ALPHA_OPAQUE_BIT_KHR,
                                               VK_COMPOSITE_ALPHA_INHERIT_BIT_KHR,
                                               VK_COMPOSITE_ALPHA_PRE_MULTIPLIED_BIT_KHR,
                                               VK_COMPOSITE_ALPHA_POST_MULTIPLIED_BIT_KHR}) {
            if (caps.supportedCompositeAlpha & ca) {
                comp_alpha = ca;
                break;
            }
        }

        VkSwapchainCreateInfoKHR sci{};
        sci.sType = VK_STRUCTURE_TYPE_SWAPCHAIN_CREATE_INFO_KHR;
        sci.surface = surface_;
        sci.minImageCount = img_cnt;
        sci.imageFormat = chosen_fmt.format;
        sci.imageColorSpace = chosen_fmt.colorSpace;
        sci.imageExtent = {swap_w_, swap_h_};
        sci.imageArrayLayers = 1;
        sci.imageUsage = VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT;
        sci.imageSharingMode = VK_SHARING_MODE_EXCLUSIVE;
        sci.preTransform = pre_tf;
        sci.compositeAlpha = comp_alpha;
        sci.presentMode = VK_PRESENT_MODE_FIFO_KHR;
        sci.clipped = VK_TRUE;
        if (pfn_create_swapchain_(device_, &sci, nullptr, &swapchain_) != VK_SUCCESS) {
            DpLog("[pico_dp] InitOutput: vkCreateSwapchainKHR failed (%ux%u fmt=%d)\n",
                  swap_w_, swap_h_, static_cast<int>(chosen_fmt.format));
            return false;
        }

        uint32_t sc_cnt = 0;
        if (pfn_get_swap_imgs_(device_, swapchain_, &sc_cnt, nullptr) != VK_SUCCESS || sc_cnt == 0) {
            return false;
        }
        swap_images_.resize(sc_cnt);
        if (pfn_get_swap_imgs_(device_, swapchain_, &sc_cnt, swap_images_.data()) != VK_SUCCESS) {
            return false;
        }
        const bool hw_vb_avail = (pfn_register_disp_event_ && pfn_wait_fences_ && pfn_destroy_fence_);
        DpLog("[pico_dp] InitOutput: swapchain ready %ux%u fmt=%d cs=%d req_imgs=%u actual_imgs=%u preTf=0x%x hw_vblank_api=%d\n",
              swap_w_, swap_h_, static_cast<int>(chosen_fmt.format),
              static_cast<int>(chosen_fmt.colorSpace), img_cnt, sc_cnt,
              static_cast<unsigned>(pre_tf), hw_vb_avail ? 1 : 0);

        if (!InitRenderResources(sc_cnt, VK_IMAGE_LAYOUT_PRESENT_SRC_KHR)) return false;

        VkSemaphoreCreateInfo semci{VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO, nullptr, 0};
        if (pfn_create_sem_(device_, &semci, nullptr, &acquire_sem_) != VK_SUCCESS) {
            return false;
        }
        render_done_sems_.resize(sc_cnt, VK_NULL_HANDLE);
        for (uint32_t i = 0; i < sc_cnt; ++i) {
            if (pfn_create_sem_(device_, &semci, nullptr, &render_done_sems_[i]) != VK_SUCCESS) {
                return false;
            }
        }
        {
            std::lock_guard<std::mutex> lk(vblank_mu_);
            active_display_ = display;
            vblank_reg_fails_ = 0;
            vblank_wait_err_logged_ = false;
        }
        vblank_closing_.store(false, std::memory_order_release);
        first_present_done_.store(false, std::memory_order_release);
        vblank_enabled_.store(hw_vb_avail, std::memory_order_release);
        return true;
    }

    // KMS scanout is the default; PICO_DP_VK_DISPLAY=1 or the `dp-vk-display` flag file selects
    // the old VK_KHR_display swapchain (which duplicates the left half on NVIDIA at 5176x2804).
    static bool UseKmsScanout() {
        static const bool v = []() -> bool {
            const char* env = std::getenv("PICO_DP_VK_DISPLAY");
            if (env && env[0] == '1') return false;
            const char* home = std::getenv("HOME");
            if (!home) return true;
            std::string flag = std::string(home) + "/.local/share/pico-connect-linux/dp-vk-display";
            return ::access(flag.c_str(), F_OK) != 0;
        }();
        return v;
    }

    // Modifiers Vulkan can render to for `fmt` (single memory plane, color attachment).
    std::vector<uint64_t> VkRenderableModifiers(VkFormat fmt) {
        std::vector<uint64_t> out;
        if (!pfn_get_fmt_props2_) return out;
        VkDrmFormatModifierPropertiesListEXT ml{};
        ml.sType = VK_STRUCTURE_TYPE_DRM_FORMAT_MODIFIER_PROPERTIES_LIST_EXT;
        VkFormatProperties2 fp{};
        fp.sType = VK_STRUCTURE_TYPE_FORMAT_PROPERTIES_2;
        fp.pNext = &ml;
        pfn_get_fmt_props2_(phys_, fmt, &fp);
        if (ml.drmFormatModifierCount == 0) return out;
        std::vector<VkDrmFormatModifierPropertiesEXT> props(ml.drmFormatModifierCount);
        ml.pDrmFormatModifierProperties = props.data();
        pfn_get_fmt_props2_(phys_, fmt, &fp);
        for (uint32_t i = 0; i < ml.drmFormatModifierCount; ++i) {
            if (props[i].drmFormatModifierPlaneCount == 1 &&
                (props[i].drmFormatModifierTilingFeatures & VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BIT)) {
                out.push_back(props[i].drmFormatModifier);
            }
        }
        return out;
    }

    // Private optimal render target + a linear DRM dumb buffer that KMS scans out (imported into
    // Vulkan as a VkBuffer and filled with vkCmdCopyImageToBuffer each frame).
    // On NVIDIA, dma-bufs *exported by Vulkan* (block-linear images or linear buffers alike)
    // scanned out unrelated VRAM after PRIME import into nvidia-drm: residue of other surfaces,
    // random per allocation (HMD showed flickering ghost images, bottom metadata invalid).
    // Memory allocated by nvidia-drm itself scans out correctly.
    bool CreateKmsLinearBuffer(VkFormat fmt, uint32_t fourcc, KmsBuf& kb) {
        VkImageCreateInfo ici{};
        ici.sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO;
        ici.imageType = VK_IMAGE_TYPE_2D;
        ici.format = fmt;
        ici.extent = {swap_w_, swap_h_, 1};
        ici.mipLevels = 1;
        ici.arrayLayers = 1;
        ici.samples = VK_SAMPLE_COUNT_1_BIT;
        ici.tiling = VK_IMAGE_TILING_OPTIMAL;
        ici.usage = VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT;
        ici.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
        ici.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;
        if (pfn_create_image_(device_, &ici, nullptr, &kb.img) != VK_SUCCESS) return false;
        VkMemoryRequirements req{};
        pfn_get_img_reqs_(device_, kb.img, &req);
        uint32_t mtype = FindMemoryType(req.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
        if (mtype == UINT32_MAX) return false;
        VkMemoryAllocateInfo mai{VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, nullptr, req.size, mtype};
        if (pfn_alloc_mem_(device_, &mai, nullptr, &kb.mem) != VK_SUCCESS ||
            pfn_bind_img_mem_(device_, kb.img, kb.mem, 0) != VK_SUCCESS) {
            return false;
        }

        uint64_t dumb_size = 0;
        if (!kms_.CreateDumbFb(swap_w_, swap_h_, fourcc, &kb.fb_id, &kb.gem_handle, &kb.pitch, &dumb_size,
                               &kb.dmabuf_fd)) {
            return false;
        }
        VkMemoryFdPropertiesKHR fdp{};
        fdp.sType = VK_STRUCTURE_TYPE_MEMORY_FD_PROPERTIES_KHR;
        VkResult r = pfn_get_mem_fd_props_
                         ? pfn_get_mem_fd_props_(device_, VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
                                                 kb.dmabuf_fd, &fdp)
                         : VK_ERROR_FEATURE_NOT_PRESENT;
        if (r != VK_SUCCESS || fdp.memoryTypeBits == 0) {
            DpLog("[pico_dp] KMS: vkGetMemoryFdPropertiesKHR(dumb dma-buf) -> %d bits=0x%x\n", static_cast<int>(r),
                  fdp.memoryTypeBits);
            return false;
        }
        VkExternalMemoryBufferCreateInfo ebci{};
        ebci.sType = VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_BUFFER_CREATE_INFO;
        ebci.handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
        VkBufferCreateInfo bci{};
        bci.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO;
        bci.pNext = &ebci;
        bci.size = static_cast<VkDeviceSize>(kb.pitch) * swap_h_;
        bci.usage = VK_BUFFER_USAGE_TRANSFER_DST_BIT;
        bci.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
        if (pfn_create_buf_(device_, &bci, nullptr, &kb.lbuf) != VK_SUCCESS) return false;
        VkMemoryRequirements breq{};
        pfn_get_buf_reqs_(device_, kb.lbuf, &breq);
        // nvidia-drm puts dumb buffers in VRAM on a dGPU: prefer a DEVICE_LOCAL type for the import.
        const uint32_t bits = breq.memoryTypeBits & fdp.memoryTypeBits;
        uint32_t btype = FindMemoryType(bits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
        if (btype == UINT32_MAX) btype = FindMemoryType(bits, 0);
        if (btype == UINT32_MAX) {
            DpLog("[pico_dp] KMS: no memory type for dumb import (buf=0x%x fd=0x%x)\n", breq.memoryTypeBits,
                  fdp.memoryTypeBits);
            return false;
        }
        const int import_fd = ::dup(kb.dmabuf_fd);  // Vulkan owns it on success
        VkMemoryDedicatedAllocateInfo dai{};
        dai.sType = VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO;
        dai.buffer = kb.lbuf;
        VkImportMemoryFdInfoKHR imp{};
        imp.sType = VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR;
        imp.pNext = &dai;
        imp.handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
        imp.fd = import_fd;
        VkMemoryAllocateInfo bmai{};
        bmai.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
        bmai.pNext = &imp;
        bmai.allocationSize = std::max<VkDeviceSize>(breq.size, dumb_size);
        bmai.memoryTypeIndex = btype;
        r = pfn_alloc_mem_(device_, &bmai, nullptr, &kb.lmem);
        if (r != VK_SUCCESS) {
            if (import_fd >= 0) ::close(import_fd);
            DpLog("[pico_dp] KMS: import dumb dma-buf (%llu bytes, type %u) -> %d\n",
                  static_cast<unsigned long long>(bmai.allocationSize), btype, static_cast<int>(r));
            return false;
        }
        if (pfn_bind_buf_mem_(device_, kb.lbuf, kb.lmem, 0) != VK_SUCCESS) return false;
        const VkDeviceSize breq_size = dumb_size;
        (void)breq_size;
        DpLog("[pico_dp] KMS: dumb scanout buffer #%zu fb=%u %ux%u pitch=%u size=%llu memtype=%u\n",
              kms_bufs_.size(), kb.fb_id, swap_w_, swap_h_, kb.pitch, static_cast<unsigned long long>(dumb_size),
              btype);
        return true;
    }

    bool CreateKmsBuffer(VkFormat fmt, uint32_t fourcc, const std::vector<uint64_t>& mods, KmsBuf& kb) {
        VkImageDrmFormatModifierListCreateInfoEXT mlci{};
        mlci.sType = VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_LIST_CREATE_INFO_EXT;
        mlci.drmFormatModifierCount = static_cast<uint32_t>(mods.size());
        mlci.pDrmFormatModifiers = mods.data();
        VkExternalMemoryImageCreateInfo emci{};
        emci.sType = VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO;
        emci.pNext = &mlci;
        emci.handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
        VkImageCreateInfo ici{};
        ici.sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO;
        ici.pNext = &emci;
        ici.imageType = VK_IMAGE_TYPE_2D;
        ici.format = fmt;
        ici.extent = {swap_w_, kms_alloc_h_, 1};
        ici.mipLevels = 1;
        ici.arrayLayers = 1;
        ici.samples = VK_SAMPLE_COUNT_1_BIT;
        ici.tiling = VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT;
        ici.usage = VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT;
        ici.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
        ici.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;
        VkResult r = pfn_create_image_(device_, &ici, nullptr, &kb.img);
        if (r != VK_SUCCESS) {
            DpLog("[pico_dp] KMS: vkCreateImage(%ux%u fmt=%d, %zu modifiers) -> %d\n", swap_w_, swap_h_,
                  static_cast<int>(fmt), mods.size(), static_cast<int>(r));
            return false;
        }
        VkMemoryRequirements req{};
        pfn_get_img_reqs_(device_, kb.img, &req);
        uint32_t mtype = FindMemoryType(req.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
        if (mtype == UINT32_MAX) mtype = FindMemoryType(req.memoryTypeBits, 0);
        if (mtype == UINT32_MAX) return false;
        VkMemoryDedicatedAllocateInfo dai{};
        dai.sType = VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO;
        dai.image = kb.img;
        VkExportMemoryAllocateInfo eai{};
        eai.sType = VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO;
        eai.pNext = &dai;
        eai.handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
        VkMemoryAllocateInfo mai{};
        mai.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
        mai.pNext = &eai;
        mai.allocationSize = req.size;
        mai.memoryTypeIndex = mtype;
        r = pfn_alloc_mem_(device_, &mai, nullptr, &kb.mem);
        if (r != VK_SUCCESS || pfn_bind_img_mem_(device_, kb.img, kb.mem, 0) != VK_SUCCESS) {
            DpLog("[pico_dp] KMS: allocate/bind %llu bytes -> %d\n",
                  static_cast<unsigned long long>(req.size), static_cast<int>(r));
            return false;
        }
        VkImageDrmFormatModifierPropertiesEXT mp{};
        mp.sType = VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_PROPERTIES_EXT;
        if (pfn_get_img_mod_props_(device_, kb.img, &mp) != VK_SUCCESS) return false;
        VkImageSubresource sub{VK_IMAGE_ASPECT_MEMORY_PLANE_0_BIT_EXT, 0, 0};
        VkSubresourceLayout lay{};
        pfn_get_subres_layout_(device_, kb.img, &sub, &lay);
        VkMemoryGetFdInfoKHR gfi{};
        gfi.sType = VK_STRUCTURE_TYPE_MEMORY_GET_FD_INFO_KHR;
        gfi.memory = kb.mem;
        gfi.handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
        if (pfn_get_mem_fd_(device_, &gfi, &kb.dmabuf_fd) != VK_SUCCESS || kb.dmabuf_fd < 0) {
            DpLog("[pico_dp] KMS: vkGetMemoryFdKHR(DMA_BUF) failed\n");
            kb.dmabuf_fd = -1;
            return false;
        }
        if (!kms_.AddFb(kb.dmabuf_fd, swap_w_, kms_alloc_h_, fourcc, static_cast<uint32_t>(lay.rowPitch),
                        static_cast<uint32_t>(lay.offset), mp.drmFormatModifier, &kb.fb_id, &kb.gem_handle)) {
            return false;
        }
        {
            DpLog("[pico_dp] KMS: buffer #%zu fb=%u %ux%u (shown %ux%u) modifier=0x%llx pitch=%llu offset=%llu size=%llu\n",
                  kms_bufs_.size(), kb.fb_id, swap_w_, kms_alloc_h_, swap_w_, swap_h_,
                  static_cast<unsigned long long>(mp.drmFormatModifier),
                  static_cast<unsigned long long>(lay.rowPitch), static_cast<unsigned long long>(lay.offset),
                  static_cast<unsigned long long>(req.size));
        }
        return true;
    }

    bool InitOutputKms(bool* lease_missing) {
        if (!pfn_get_fmt_props2_ || !pfn_create_image_ || !pfn_destroy_image_ || !pfn_get_img_reqs_ ||
            !pfn_bind_img_mem_ || !pfn_get_subres_layout_ || !pfn_get_img_mod_props_ || !pfn_get_mem_fd_ ||
            !pfn_wait_fences_) {
            DpLog("[pico_dp] KMS: Vulkan dma-buf/DRM-modifier procs missing (mod=%d fd=%d)\n",
                  pfn_get_img_mod_props_ ? 1 : 0, pfn_get_mem_fd_ ? 1 : 0);
            return false;
        }
        WaylandLeaseResult lr{};
        if (!WaylandDrmLeaseClient::TryAcquire(lr)) {
            DpLog("[pico_dp] KMS: no Wayland DRM lease for the PICO connector yet, retrying\n");
            *lease_missing = true;
            return false;
        }
        lease_ = lr;
        DpLog("[pico_dp] KMS: acquired Wayland DRM lease conn='%s' drm_id=%u\n", lr.connector_name.c_str(),
              lr.drm_connector_id);
        if (!kms_.Init(lr.lease_fd, lr.drm_connector_id, DpTargetWidth(), DpTargetHeight(),
                       DpTargetRefreshMhz())) {
            return false;
        }
        swap_w_ = kms_.Width();
        swap_h_ = kms_.Height();
        // Debug-only direct path (PICO_DP_KMS_TILED=1): whole 128-row blocks, plane SRC_H crops.
        kms_alloc_h_ = (swap_h_ + 127u) & ~127u;

        struct Cand {
            VkFormat vk;
            uint32_t fourcc;
        };
        const Cand cands[] = {{VK_FORMAT_B8G8R8A8_UNORM, DRM_FORMAT_XRGB8888},
                              {VK_FORMAT_R8G8B8A8_UNORM, DRM_FORMAT_XBGR8888}};
        bool built = false;
        for (const auto& c : cands) {
            std::vector<uint64_t> plane_mods = kms_.PlaneModifiers(c.fourcc);
            if (plane_mods.empty()) plane_mods.push_back(DRM_FORMAT_MOD_LINEAR);
            const std::vector<uint64_t> vk_mods = VkRenderableModifiers(c.vk);
            std::vector<uint64_t> mods;
            for (uint64_t m : vk_mods) {
                if (std::find(plane_mods.begin(), plane_mods.end(), m) != plane_mods.end()) mods.push_back(m);
            }
            DpLog("[pico_dp] KMS: fourcc=0x%x plane_mods=%zu vk_mods=%zu common=%zu\n", c.fourcc,
                  plane_mods.size(), vk_mods.size(), mods.size());
            static const bool kTiledDirect = []() -> bool {
                const char* env = std::getenv("PICO_DP_KMS_TILED");
                return env && env[0] == '1';
            }();
            const bool plane_linear =
                std::find(plane_mods.begin(), plane_mods.end(), DRM_FORMAT_MOD_LINEAR) != plane_mods.end();
            kms_linear_copy_ = plane_linear && !kTiledDirect;
            if (!kms_linear_copy_ && mods.empty()) continue;
            // Default: dumb-buffer copy path. PICO_DP_KMS_TILED=1 renders straight into a
            // Vulkan-exported block-linear image (broken on NVIDIA, kept for driver testing).
            kms_mode_ = true;  // so Shutdown() tears down partial buffers
            bool ok = true;
            uint32_t nbufs = 3;
            if (const char* home = std::getenv("HOME")) {
                std::string f = std::string(home) + "/.local/share/pico-connect-linux/dp-kms-buffers";
                if (FILE* fp = std::fopen(f.c_str(), "r")) {
                    unsigned v = 0;
                    if (std::fscanf(fp, "%u", &v) == 1 && v >= 1 && v <= 4) nbufs = v;
                    std::fclose(fp);
                }
            }
            for (uint32_t i = 0; i < nbufs && ok; ++i) {
                KmsBuf kb{};
                ok = kms_linear_copy_ ? CreateKmsLinearBuffer(c.vk, c.fourcc, kb)
                                      : CreateKmsBuffer(c.vk, c.fourcc, mods, kb);
                kms_bufs_.push_back(kb);
            }
            if (!ok) return false;
            swap_fmt_ = c.vk;
            built = true;
            break;
        }
        if (!built) {
            DpLog("[pico_dp] KMS: no scanout format/modifier shared by plane and Vulkan\n");
            return false;
        }
        swap_images_.clear();
        for (const auto& kb : kms_bufs_) swap_images_.push_back(kb.img);
        if (!InitRenderResources(static_cast<uint32_t>(kms_bufs_.size()), VK_IMAGE_LAYOUT_GENERAL)) {
            return false;
        }
        kms_.StartEventThread();
        InitKmsAsync();
        kms_mode_ = true;
        kms_modeset_done_ = false;
        kms_next_ = 0;
        kms_flip_fails_ = 0;
        kms_flips_ = 0;
        kms_flip_target_.store(0, std::memory_order_release);
        {
            std::lock_guard<std::mutex> lk(vblank_mu_);
            active_display_ = VK_NULL_HANDLE;
            vblank_reg_fails_ = 0;
            vblank_wait_err_logged_ = false;
        }
        vblank_closing_.store(false, std::memory_order_release);
        first_present_done_.store(false, std::memory_order_release);
        vblank_enabled_.store(true, std::memory_order_release);
        DpLog("[pico_dp] InitOutput: KMS scanout ready %ux%u @ %u mHz fmt=%d buffers=%zu foreign_qf=%d linear_copy=%d\n",
              swap_w_, swap_h_, kms_.RefreshMhz(), static_cast<int>(swap_fmt_), kms_bufs_.size(),
              kms_foreign_ ? 1 : 0, kms_linear_copy_ ? 1 : 0);
        return true;
    }

    // Wait for the render to finish (NVIDIA KMS has no implicit fencing), then modeset on the
    // first frame or queue a page flip (after the previous flip landed: 1 frame in flight).
    bool PresentKms(VkFence fence, uint32_t img_idx) {
        if (pfn_wait_fences_(device_, 1, &fence, VK_TRUE, 100'000'000ULL) != VK_SUCCESS) {
            DpLog("[pico_dp] KMS: render fence timeout\n");
            return false;
        }
        const uint32_t fb = kms_bufs_[img_idx].fb_id;
        if (!kms_modeset_done_) {
            if (!kms_.Modeset(fb)) {
                Shutdown();
                return false;
            }
            kms_modeset_done_ = true;
            modesets_.fetch_add(1, std::memory_order_acq_rel);
            status_.store(kStatusScanout, std::memory_order_release);
            {
                std::lock_guard<std::mutex> lk(kq_mu_);
                kq_on_screen_ = static_cast<int>(img_idx);  // async path must not render into it
            }
            DpLog("[pico_dp] KMS: modeset done, first frame on screen (fb=%u)\n", fb);
            return true;
        }
        if (!kms_.WaitFlipDone(40)) {
            DpLog("[pico_dp] KMS: previous page flip still pending after 40ms\n");
        }
        const uint64_t flip_target = kms_.FlipSeq() + 1u;
        if (!kms_.Flip(fb, img_idx)) {
            const int err = errno;
            ++kms_flip_fails_;
            if (kms_flip_fails_ <= 3u || (kms_flip_fails_ % 100u) == 0u) {
                DpLog("[pico_dp] KMS: page flip failed errno=%d (fails=%u)\n", err, kms_flip_fails_);
            }
            if (kms_flip_fails_ >= 90u) Shutdown();
            return false;
        }
        kms_flip_fails_ = 0;
        ++kms_flips_;
        kms_flip_target_.store(flip_target, std::memory_order_release);
        return true;
    }

    // ---- Async KMS present ------------------------------------------------------------------
    bool InitKmsAsync() {
        kms_async_ = false;
        if (!kms_.HasInFence() || !pfn_get_sem_fd_ || !pfn_create_cmd_pool_ || !pfn_alloc_cmd_bufs_ ||
            !pfn_create_fence_ || !pfn_get_fence_status_ || !pfn_wait_fences_) {
            DpLog("[pico_dp] KMS: async present unavailable (in_fence=%d sem_fd=%d)\n", kms_.HasInFence() ? 1 : 0,
                  pfn_get_sem_fd_ ? 1 : 0);
            return false;
        }
        VkCommandPoolCreateInfo cpci{};
        cpci.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO;
        cpci.flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT;
        cpci.queueFamilyIndex = queue_family_;
        if (pfn_create_cmd_pool_(device_, &cpci, nullptr, &kms_cmd_pool_) != VK_SUCCESS) return false;
        for (auto& kb : kms_bufs_) {
            VkCommandBufferAllocateInfo cai{};
            cai.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO;
            cai.commandPool = kms_cmd_pool_;
            cai.level = VK_COMMAND_BUFFER_LEVEL_PRIMARY;
            cai.commandBufferCount = 1;
            if (pfn_alloc_cmd_bufs_(device_, &cai, &kb.cmd) != VK_SUCCESS) return false;
            VkFenceCreateInfo fci{};
            fci.sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO;
            fci.flags = VK_FENCE_CREATE_SIGNALED_BIT;
            if (pfn_create_fence_(device_, &fci, nullptr, &kb.fence) != VK_SUCCESS) return false;
            VkExportSemaphoreCreateInfo esci{};
            esci.sType = VK_STRUCTURE_TYPE_EXPORT_SEMAPHORE_CREATE_INFO;
            esci.handleTypes = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT;
            VkSemaphoreCreateInfo sci{};
            sci.sType = VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO;
            sci.pNext = &esci;
            if (pfn_create_sem_(device_, &sci, nullptr, &kb.done_sem) != VK_SUCCESS) return false;
        }
        {
            std::lock_guard<std::mutex> lk(kq_mu_);
            kq_stop_ = false;
            kms_flip_fails_ = 0;
            kms_lost_.store(false, std::memory_order_release);
            kq_on_screen_ = -1;
            kq_queued_ = -1;
            kq_pending_ = KqPending{};
            kq_late_run_ = 0;
            kq_watch_.clear();
            lead_samples_.clear();
        }
        kq_flip_thread_ = std::thread([this] { KmsFlipLoop(); });
        kq_watch_thread_ = std::thread([this] { KmsWatchLoop(); });
        kms_async_ = true;
        DpLog("[pico_dp] KMS: async present enabled (GPU waits SteamVR timelines, IN_FENCE_FD flips)\n");
        return true;
    }

    void StopKmsAsync() {
        {
            std::lock_guard<std::mutex> lk(kq_mu_);
            kq_stop_ = true;
        }
        kq_cv_.notify_all();
        if (kq_flip_thread_.joinable()) kq_flip_thread_.join();
        if (kq_watch_thread_.joinable()) kq_watch_thread_.join();
        std::lock_guard<std::mutex> lk(kq_mu_);
        if (kq_pending_.fd >= 0) ::close(kq_pending_.fd);
        kq_pending_ = KqPending{};
        kms_async_ = false;
    }

    // Pick a buffer that is not on screen, not queued for a flip, and whose previous render has
    // finished. Steals the not-yet-committed pending frame's buffer instead of blocking. If the GPU
    // is so far behind that every buffer is still busy, drop this frame after a short wait: blocking
    // Present() makes vrcompositor hit "WaitForAcquire timed out" and stalls it even more.
    int AcquireKmsBuffer() {
        std::unique_lock<std::mutex> lk(kq_mu_);
        const int n = static_cast<int>(kms_bufs_.size());
        const auto deadline = std::chrono::steady_clock::now() + std::chrono::milliseconds(2);
        for (;;) {
            int pick = -1;
            for (int k = 0; k < n; ++k) {
                const int i = static_cast<int>((kms_next_ + static_cast<uint32_t>(k)) % static_cast<uint32_t>(n));
                if (i != kq_on_screen_ && i != kq_queued_ && i != kq_pending_.buf && !kms_bufs_[i].watch_pending) {
                    pick = i;
                    break;
                }
            }
            if (pick < 0 && kq_pending_.buf >= 0 && !kms_bufs_[kq_pending_.buf].watch_pending) {
                pick = kq_pending_.buf;  // drop the stale, never-committed frame
                if (kq_pending_.fd >= 0) ::close(kq_pending_.fd);
                kq_pending_ = KqPending{};
                ++kq_dropped_;
            }
            if (pick >= 0) {
                kms_next_ = static_cast<uint32_t>((pick + 1) % n);
                lk.unlock();
                // Normally already signaled (the watcher saw it); never block long here.
                if (pfn_get_fence_status_(device_, kms_bufs_[pick].fence) != VK_SUCCESS) {
                    pfn_wait_fences_(device_, 1, &kms_bufs_[pick].fence, VK_TRUE, 50'000'000ULL);
                }
                return pick;
            }
            if (kq_cv_.wait_until(lk, deadline) == std::cv_status::timeout) {
                if ((++kq_busy_drops_ % 90u) == 1u) {
                    DpLog("[pico_dp] KMS: GPU behind, all scanout buffers busy; dropping frame "
                          "(on_screen=%d queued=%d pending=%d drops=%llu)\n",
                          kq_on_screen_, kq_queued_, kq_pending_.buf,
                          static_cast<unsigned long long>(kq_busy_drops_));
                }
                return -1;
            }
        }
    }

    void QueueKmsFlip(int buf, int sync_fd, uint64_t frame, std::chrono::steady_clock::time_point present_tp) {
        {
            std::lock_guard<std::mutex> lk(kq_mu_);
            if (kq_pending_.fd >= 0) ::close(kq_pending_.fd);
            if (kq_pending_.buf >= 0) ++kq_dropped_;
            kq_pending_ = KqPending{buf, sync_fd, frame, present_tp};
            kms_bufs_[buf].watch_pending = true;
            kq_watch_.push_back(buf);
        }
        kq_cv_.notify_all();
    }

    // Records when each submitted render finishes (off the critical path: nothing waits on this
    // thread except buffer reuse, which happens frames later).
    void KmsWatchLoop() {
        std::unique_lock<std::mutex> lk(kq_mu_);
        while (!kq_stop_) {
            if (kq_watch_.empty()) {
                kq_cv_.wait_for(lk, std::chrono::milliseconds(100));
                continue;
            }
            const int b = kq_watch_.front();
            VkFence f = kms_bufs_[b].fence;
            lk.unlock();
            VkResult r = VK_TIMEOUT;
            while (r == VK_TIMEOUT) {
                r = pfn_wait_fences_(device_, 1, &f, VK_TRUE, 100'000'000ULL);
                if (r == VK_TIMEOUT) {
                    std::lock_guard<std::mutex> g(kq_mu_);
                    if (kq_stop_) return;
                }
            }
            const auto done = std::chrono::steady_clock::now();
            lk.lock();
            kms_bufs_[b].gpu_done = done;
            kms_bufs_[b].watch_pending = false;
            kq_watch_.erase(kq_watch_.begin());
            kq_cv_.notify_all();
        }
    }

    // Commits queued frames as non-blocking atomic flips with IN_FENCE_FD (one flip in flight),
    // and tracks which buffer is on screen.
    void KmsFlipLoop() {
        const int64_t period_ns = kms_.ModePeriodNs();
        std::unique_lock<std::mutex> lk(kq_mu_);
        while (!kq_stop_) {
            if (kq_queued_ >= 0) {
                lk.unlock();
                const bool landed = kms_.WaitFlipDone(100);
                lk.lock();
                if (!landed) continue;
                const auto when = kms_.LastFlipTime();
                KmsBuf& kb = kms_bufs_[kq_queued_];
                // Rendered more than a full refresh before it landed: not late, but held up by the
                // flip in front of it. More lead would not help, WaitPipelineSlot() drains it.
                const bool held_up = period_ns > 0 && !kb.watch_pending &&
                                     (when - kb.gpu_done) > std::chrono::nanoseconds(period_ns);
                kq_late_run_ = held_up ? kq_late_run_ + 1u : 0u;
                kq_latency_sum_us_ +=
                    std::chrono::duration_cast<std::chrono::microseconds>(when - kq_queued_present_).count();
                ++kq_latency_n_;
                LeadSample smp;
                smp.missed = period_ns > 0 && !held_up &&
                             (when - kq_queued_present_) > std::chrono::nanoseconds(period_ns + 500'000);
                smp.margin_us = (kb.gpu_done.time_since_epoch().count() != 0)
                                    ? std::chrono::duration_cast<std::chrono::microseconds>(when - kb.gpu_done).count()
                                    : 0;
                if (lead_samples_.size() < 512) lead_samples_.push_back(smp);
                kq_on_screen_ = kq_queued_;
                kq_landed_frame_ = kq_queued_frame_;
                kq_queued_ = -1;
                kq_cv_.notify_all();
                continue;
            }
            if (kq_pending_.buf < 0) {
                kq_cv_.wait_for(lk, std::chrono::milliseconds(100));
                continue;
            }
            const KqPending p = kq_pending_;
            kq_pending_ = KqPending{};
            const uint32_t fb = kms_bufs_[p.buf].fb_id;
            lk.unlock();
            const bool ok = kms_.Flip(fb, p.frame, p.fd);
            const int err = errno;
            if (p.fd >= 0) ::close(p.fd);
            lk.lock();
            if (ok) {
                kq_queued_ = p.buf;
                kq_queued_present_ = p.present_tp;
                kq_queued_frame_ = p.frame;
                kms_flip_fails_ = 0;
                ++kms_flips_;
            } else {
                if (++kms_flip_fails_ <= 3u || (kms_flip_fails_ % 100u) == 0u) {
                    DpLog("[pico_dp] KMS: async page flip failed errno=%d (fails=%u)\n", err, kms_flip_fails_);
                }
                // ~1 s of failed flips: the compositor revoked the lease (e.g. KWin re-enabled the
                // output). Let the present thread tear down and lease the connector again; this
                // thread cannot do it because Shutdown() joins it.
                if (kms_flip_fails_ == 90u) kms_lost_.store(true, std::memory_order_release);
            }
            kq_cv_.notify_all();
        }
    }

    // Render pass, framebuffers (over swap_images_), sampler, metadata UBO, descriptors and
    // pipelines shared by the VK_KHR_display swapchain path and the KMS scanout path.
    bool InitRenderResources(uint32_t sc_cnt, VkImageLayout final_layout) {
        // RenderPass with explicit incoming & outgoing external dependencies
        VkAttachmentDescription att{};
        att.format = swap_fmt_;
        att.samples = VK_SAMPLE_COUNT_1_BIT;
        att.loadOp = VK_ATTACHMENT_LOAD_OP_DONT_CARE;
        att.storeOp = VK_ATTACHMENT_STORE_OP_STORE;
        att.stencilLoadOp = VK_ATTACHMENT_LOAD_OP_DONT_CARE;
        att.stencilStoreOp = VK_ATTACHMENT_STORE_OP_DONT_CARE;
        att.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;
        att.finalLayout = final_layout;

        VkAttachmentReference cref{0, VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL};
        VkSubpassDescription sub{};
        sub.pipelineBindPoint = VK_PIPELINE_BIND_POINT_GRAPHICS;
        sub.colorAttachmentCount = 1;
        sub.pColorAttachments = &cref;

        VkSubpassDependency deps[2]{};
        deps[0].srcSubpass = VK_SUBPASS_EXTERNAL;
        deps[0].dstSubpass = 0;
        deps[0].srcStageMask = VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT;
        deps[0].dstStageMask = VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT;
        deps[0].srcAccessMask = 0;
        deps[0].dstAccessMask = VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT;

        deps[1].srcSubpass = 0;
        deps[1].dstSubpass = VK_SUBPASS_EXTERNAL;
        deps[1].srcStageMask = VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT;
        deps[1].dstStageMask = VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT;
        deps[1].srcAccessMask = VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT;
        deps[1].dstAccessMask = 0;

        VkRenderPassCreateInfo rpci{};
        rpci.sType = VK_STRUCTURE_TYPE_RENDER_PASS_CREATE_INFO;
        rpci.attachmentCount = 1;
        rpci.pAttachments = &att;
        rpci.subpassCount = 1;
        rpci.pSubpasses = &sub;
        rpci.dependencyCount = 2;
        rpci.pDependencies = deps;
        if (pfn_create_rp_(device_, &rpci, nullptr, &render_pass_) != VK_SUCCESS) return false;

        swap_views_.resize(sc_cnt);
        framebuffers_.resize(sc_cnt);
        for (uint32_t i = 0; i < sc_cnt; ++i) {
            VkImageViewCreateInfo ivci{};
            ivci.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO;
            ivci.image = swap_images_[i];
            ivci.viewType = VK_IMAGE_VIEW_TYPE_2D;
            ivci.format = swap_fmt_;
            ivci.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
            if (pfn_create_img_view_(device_, &ivci, nullptr, &swap_views_[i]) != VK_SUCCESS) {
                return false;
            }
            VkFramebufferCreateInfo fbci{};
            fbci.sType = VK_STRUCTURE_TYPE_FRAMEBUFFER_CREATE_INFO;
            fbci.renderPass = render_pass_;
            fbci.attachmentCount = 1;
            fbci.pAttachments = &swap_views_[i];
            fbci.width = swap_w_;
            fbci.height = swap_h_;
            fbci.layers = 1;
            if (pfn_create_fb_(device_, &fbci, nullptr, &framebuffers_[i]) != VK_SUCCESS) {
                return false;
            }
        }

        // Linear clamp sampler
        VkSamplerCreateInfo smci{};
        smci.sType = VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO;
        smci.magFilter = VK_FILTER_LINEAR;
        smci.minFilter = VK_FILTER_LINEAR;
        smci.addressModeU = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE;
        smci.addressModeV = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE;
        smci.addressModeW = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE;
        if (pfn_create_sampler_(device_, &smci, nullptr, &sampler_) != VK_SUCCESS) return false;

        // Metadata UBO (2 slots of 256 bytes: top rows + bottom rows)
        VkBufferCreateInfo bci{};
        bci.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO;
        bci.size = kUboSlotStride * 2 * kMaxKmsBufs;
        bci.usage = VK_BUFFER_USAGE_UNIFORM_BUFFER_BIT;
        bci.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
        if (pfn_create_buf_(device_, &bci, nullptr, &meta_ubo_buf_) != VK_SUCCESS) return false;

        VkMemoryRequirements req{};
        pfn_get_buf_reqs_(device_, meta_ubo_buf_, &req);
        uint32_t mtype = FindMemoryType(
            req.memoryTypeBits,
            VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT);
        if (mtype == UINT32_MAX) return false;
        VkMemoryAllocateInfo mai{VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, nullptr, req.size, mtype};
        if (pfn_alloc_mem_(device_, &mai, nullptr, &meta_ubo_mem_) != VK_SUCCESS ||
            pfn_bind_buf_mem_(device_, meta_ubo_buf_, meta_ubo_mem_, 0) != VK_SUCCESS ||
            pfn_map_mem_(device_, meta_ubo_mem_, 0, kUboSlotStride * 2 * kMaxKmsBufs, 0, &meta_ubo_mapped_) !=
                VK_SUCCESS) {
            return false;
        }

        // Descriptor set layouts + pool + sets
        VkDescriptorSetLayoutBinding b_pack{0, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, 1,
                                            VK_SHADER_STAGE_FRAGMENT_BIT, nullptr};
        VkDescriptorSetLayoutCreateInfo dsl_pack{
            VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO, nullptr, 0, 1, &b_pack};
        if (pfn_create_dsl_(device_, &dsl_pack, nullptr, &pack_dsl_) != VK_SUCCESS) return false;

        VkDescriptorSetLayoutBinding b_meta{0, VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER, 1,
                                            VK_SHADER_STAGE_FRAGMENT_BIT, nullptr};
        VkDescriptorSetLayoutCreateInfo dsl_meta{
            VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO, nullptr, 0, 1, &b_meta};
        if (pfn_create_dsl_(device_, &dsl_meta, nullptr, &meta_dsl_) != VK_SUCCESS) return false;

        constexpr uint32_t kSetsPerSlot = kMaxDpLayers * 2u + 2u;
        VkDescriptorPoolSize psizes[2] = {
            {VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, kMaxDpLayers * 2u * kMaxKmsBufs},
            {VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER, 2u * kMaxKmsBufs},
        };
        VkDescriptorPoolCreateInfo dpci{
            VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO, nullptr, 0, kSetsPerSlot * kMaxKmsBufs, 2,
            psizes};
        if (pfn_create_desc_pool_(device_, &dpci, nullptr, &desc_pool_) != VK_SUCCESS) return false;

        for (uint32_t slot = 0; slot < kMaxKmsBufs; ++slot) {
            VkDescriptorSetLayout layouts_all[kSetsPerSlot]{};
            VkDescriptorSet sets_all[kSetsPerSlot]{};
            for (uint32_t i = 0; i < kMaxDpLayers * 2u; ++i) layouts_all[i] = pack_dsl_;
            layouts_all[kMaxDpLayers * 2u] = meta_dsl_;
            layouts_all[kMaxDpLayers * 2u + 1u] = meta_dsl_;
            VkDescriptorSetAllocateInfo dsai{
                VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO, nullptr, desc_pool_, kSetsPerSlot, layouts_all};
            if (pfn_alloc_desc_(device_, &dsai, sets_all) != VK_SUCCESS) return false;
            for (uint32_t li = 0; li < kMaxDpLayers; ++li) {
                pack_desc_l_[slot][li] = sets_all[li * 2u];
                pack_desc_r_[slot][li] = sets_all[li * 2u + 1u];
            }
            meta_desc_top_[slot] = sets_all[kMaxDpLayers * 2u];
            meta_desc_bot_[slot] = sets_all[kMaxDpLayers * 2u + 1u];

            // Bind this slot's static UBO ranges to its top & bottom metadata descriptor sets
            const VkDeviceSize base = kUboSlotStride * 2u * slot;
            VkDescriptorBufferInfo bi_top{meta_ubo_buf_, base, sizeof(DpMetadataUbo)};
            VkDescriptorBufferInfo bi_bot{meta_ubo_buf_, base + kUboSlotStride, sizeof(DpMetadataUbo)};
            VkWriteDescriptorSet wmeta[2]{};
            wmeta[0].sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET;
            wmeta[0].dstSet = meta_desc_top_[slot];
            wmeta[0].dstBinding = 0;
            wmeta[0].descriptorCount = 1;
            wmeta[0].descriptorType = VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER;
            wmeta[0].pBufferInfo = &bi_top;
            wmeta[1] = wmeta[0];
            wmeta[1].dstSet = meta_desc_bot_[slot];
            wmeta[1].pBufferInfo = &bi_bot;
            pfn_update_desc_(device_, 2, wmeta, 0, nullptr);
        }

        // Pipeline layouts & Graphics pipelines
        VkPushConstantRange pcr{VK_SHADER_STAGE_FRAGMENT_BIT, 0, sizeof(DpPackPush)};
        VkPipelineLayoutCreateInfo pl_pack{
            VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO, nullptr, 0, 1, &pack_dsl_, 1, &pcr};
        if (pfn_create_pipe_layout_(device_, &pl_pack, nullptr, &pack_layout_) != VK_SUCCESS) {
            return false;
        }
        VkPipelineLayoutCreateInfo pl_meta{
            VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO, nullptr, 0, 1, &meta_dsl_, 0, nullptr};
        if (pfn_create_pipe_layout_(device_, &pl_meta, nullptr, &meta_layout_) != VK_SUCCESS) {
            return false;
        }

        if (!CreateFullscreenPipeline(kDpPackFragSpv, sizeof(kDpPackFragSpv), pack_layout_, &pack_pipe_, false) ||
            !CreateFullscreenPipeline(kDpPackFragSpv, sizeof(kDpPackFragSpv), pack_layout_, &pack_blend_pipe_, true) ||
            !CreateFullscreenPipeline(kDpMetadataFragSpv, sizeof(kDpMetadataFragSpv), meta_layout_, &meta_pipe_, false)) {
            return false;
        }

        return true;
    }

    bool CreateFullscreenPipeline(const uint32_t* frag_spv, size_t frag_bytes,
                                  VkPipelineLayout layout, VkPipeline* out_pipe,
                                  bool enable_blend = false) {
        VkShaderModuleCreateInfo vs_ci{VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO, nullptr, 0,
                                       sizeof(kDpFullscreenVertSpv), kDpFullscreenVertSpv};
        VkShaderModuleCreateInfo fs_ci{VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO, nullptr, 0,
                                       frag_bytes, frag_spv};
        VkShaderModule vs = VK_NULL_HANDLE, fs = VK_NULL_HANDLE;
        if (pfn_create_shader_(device_, &vs_ci, nullptr, &vs) != VK_SUCCESS ||
            pfn_create_shader_(device_, &fs_ci, nullptr, &fs) != VK_SUCCESS) {
            if (vs) pfn_destroy_shader_(device_, vs, nullptr);
            if (fs) pfn_destroy_shader_(device_, fs, nullptr);
            return false;
        }

        VkPipelineShaderStageCreateInfo stages[2]{};
        stages[0].sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO;
        stages[0].stage = VK_SHADER_STAGE_VERTEX_BIT;
        stages[0].module = vs;
        stages[0].pName = "main";
        stages[1].sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO;
        stages[1].stage = VK_SHADER_STAGE_FRAGMENT_BIT;
        stages[1].module = fs;
        stages[1].pName = "main";

        VkPipelineVertexInputStateCreateInfo vi{
            VK_STRUCTURE_TYPE_PIPELINE_VERTEX_INPUT_STATE_CREATE_INFO};
        VkPipelineInputAssemblyStateCreateInfo ia{
            VK_STRUCTURE_TYPE_PIPELINE_INPUT_ASSEMBLY_STATE_CREATE_INFO, nullptr, 0,
            VK_PRIMITIVE_TOPOLOGY_TRIANGLE_LIST, VK_FALSE};
        VkPipelineViewportStateCreateInfo vp{
            VK_STRUCTURE_TYPE_PIPELINE_VIEWPORT_STATE_CREATE_INFO, nullptr, 0, 1, nullptr, 1, nullptr};
        VkPipelineRasterizationStateCreateInfo rs{
            VK_STRUCTURE_TYPE_PIPELINE_RASTERIZATION_STATE_CREATE_INFO};
        rs.polygonMode = VK_POLYGON_MODE_FILL;
        rs.cullMode = VK_CULL_MODE_NONE;
        rs.frontFace = VK_FRONT_FACE_COUNTER_CLOCKWISE;
        rs.lineWidth = 1.0f;
        VkPipelineMultisampleStateCreateInfo ms{
            VK_STRUCTURE_TYPE_PIPELINE_MULTISAMPLE_STATE_CREATE_INFO, nullptr, 0,
            VK_SAMPLE_COUNT_1_BIT};
        VkPipelineColorBlendAttachmentState cba{};
        cba.colorWriteMask = VK_COLOR_COMPONENT_R_BIT | VK_COLOR_COMPONENT_G_BIT |
                             VK_COLOR_COMPONENT_B_BIT | VK_COLOR_COMPONENT_A_BIT;
        if (enable_blend) {
            cba.blendEnable = VK_TRUE;
            cba.srcColorBlendFactor = VK_BLEND_FACTOR_SRC_ALPHA;
            cba.dstColorBlendFactor = VK_BLEND_FACTOR_ONE_MINUS_SRC_ALPHA;
            cba.colorBlendOp = VK_BLEND_OP_ADD;
            cba.srcAlphaBlendFactor = VK_BLEND_FACTOR_ONE;
            cba.dstAlphaBlendFactor = VK_BLEND_FACTOR_ONE_MINUS_SRC_ALPHA;
            cba.alphaBlendOp = VK_BLEND_OP_ADD;
        }
        VkPipelineColorBlendStateCreateInfo cb{
            VK_STRUCTURE_TYPE_PIPELINE_COLOR_BLEND_STATE_CREATE_INFO, nullptr, 0, VK_FALSE,
            VK_LOGIC_OP_COPY, 1, &cba};
        VkDynamicState dyn[2] = {VK_DYNAMIC_STATE_VIEWPORT, VK_DYNAMIC_STATE_SCISSOR};
        VkPipelineDynamicStateCreateInfo ds{
            VK_STRUCTURE_TYPE_PIPELINE_DYNAMIC_STATE_CREATE_INFO, nullptr, 0, 2, dyn};

        VkGraphicsPipelineCreateInfo gpci{VK_STRUCTURE_TYPE_GRAPHICS_PIPELINE_CREATE_INFO};
        gpci.stageCount = 2;
        gpci.pStages = stages;
        gpci.pVertexInputState = &vi;
        gpci.pInputAssemblyState = &ia;
        gpci.pViewportState = &vp;
        gpci.pRasterizationState = &rs;
        gpci.pMultisampleState = &ms;
        gpci.pColorBlendState = &cb;
        gpci.pDynamicState = &ds;
        gpci.layout = layout;
        gpci.renderPass = render_pass_;
        gpci.subpass = 0;

        VkResult r = pfn_create_gfx_pipes_(device_, VK_NULL_HANDLE, 1, &gpci, nullptr, out_pipe);
        pfn_destroy_shader_(device_, vs, nullptr);
        pfn_destroy_shader_(device_, fs, nullptr);
        return r == VK_SUCCESS;
    }

    VkInstance instance_ = VK_NULL_HANDLE;
    VkPhysicalDevice phys_ = VK_NULL_HANDLE;
    VkDevice device_ = VK_NULL_HANDLE;
    VkQueue queue_ = VK_NULL_HANDLE;
    uint32_t queue_family_ = 0;
    VkPhysicalDeviceMemoryProperties mem_props_{};
    PFN_vkGetInstanceProcAddr pfn_get_inst_ = nullptr;
    PFN_vkGetDeviceProcAddr pfn_get_dev_ = nullptr;

    std::atomic<bool> active_{false};
    std::atomic<bool> first_present_done_{false};
    std::atomic<bool> vblank_enabled_{false};
    std::atomic<bool> vblank_closing_{false};
    std::mutex vblank_mu_;
    VkDisplayKHR active_display_ = VK_NULL_HANDLE;
    uint32_t vblank_reg_fails_ = 0;
    bool vblank_wait_err_logged_ = false;
    bool has_tried_ = false;
    std::chrono::steady_clock::time_point last_try_{};

    WaylandLeaseResult lease_{};
    VkDisplayKHR acquired_display_ = VK_NULL_HANDLE;
    VkSurfaceKHR surface_ = VK_NULL_HANDLE;
    VkSwapchainKHR swapchain_ = VK_NULL_HANDLE;
    VkFormat swap_fmt_ = VK_FORMAT_R8G8B8A8_UNORM;
    uint32_t swap_w_ = 0;
    uint32_t swap_h_ = 0;
    std::vector<VkImage> swap_images_;
    std::vector<VkImageView> swap_views_;
    std::vector<VkFramebuffer> framebuffers_;

    VkRenderPass render_pass_ = VK_NULL_HANDLE;
    VkSampler sampler_ = VK_NULL_HANDLE;
    VkBuffer meta_ubo_buf_ = VK_NULL_HANDLE;
    VkDeviceMemory meta_ubo_mem_ = VK_NULL_HANDLE;
    void* meta_ubo_mapped_ = nullptr;

    VkDescriptorSetLayout pack_dsl_ = VK_NULL_HANDLE;
    VkDescriptorSetLayout meta_dsl_ = VK_NULL_HANDLE;
    VkDescriptorPool desc_pool_ = VK_NULL_HANDLE;
    VkDescriptorSet pack_desc_l_[kMaxKmsBufs][kMaxDpLayers]{};
    VkDescriptorSet pack_desc_r_[kMaxKmsBufs][kMaxDpLayers]{};
    VkDescriptorSet meta_desc_top_[kMaxKmsBufs]{};
    VkDescriptorSet meta_desc_bot_[kMaxKmsBufs]{};
    VkPipelineLayout pack_layout_ = VK_NULL_HANDLE;
    VkPipelineLayout meta_layout_ = VK_NULL_HANDLE;
    VkPipeline pack_pipe_ = VK_NULL_HANDLE;
    VkPipeline pack_blend_pipe_ = VK_NULL_HANDLE;
    VkPipeline meta_pipe_ = VK_NULL_HANDLE;

    VkSemaphore acquire_sem_ = VK_NULL_HANDLE;
    std::vector<VkSemaphore> render_done_sems_;

    // KMS scanout path (default): exportable dma-buf images flipped on the leased CRTC.
    bool kms_mode_ = false;
    bool kms_modeset_done_ = false;
    std::atomic<uint32_t> status_{kStatusIdle};
    std::atomic<uint32_t> modesets_{0};
    uint32_t kms_next_ = 0;
    uint32_t kms_flip_fails_ = 0;
    uint32_t kms_alloc_h_ = 0;
    bool kms_foreign_ = false;
    bool kms_linear_copy_ = false;
    struct KqPending {
        int buf = -1;
        int fd = -1;
        uint64_t frame = 0;
        std::chrono::steady_clock::time_point present_tp{};
    };
    bool kms_async_ = false;
    // Set by the flip thread when flips keep failing; handled on the present thread.
    std::atomic<bool> kms_lost_{false};
    // Minimum time between EnsureActive() attempts (shorter while waiting for the DRM lease).
    int64_t retry_ms_ = 2000;
    VkCommandPool kms_cmd_pool_ = VK_NULL_HANDLE;
    std::mutex kq_mu_;
    std::condition_variable kq_cv_;
    bool kq_stop_ = false;
    int kq_on_screen_ = -1;
    int kq_queued_ = -1;
    std::chrono::steady_clock::time_point kq_queued_present_{};
    uint64_t kq_queued_frame_ = 0;
    uint64_t kq_landed_frame_ = 0;
    KqPending kq_pending_;
    std::vector<int> kq_watch_;
    std::vector<LeadSample> lead_samples_;
    uint64_t kq_dropped_ = 0;
    uint64_t kq_dropped_reported_ = 0;
    // Consecutive landed frames that had been ready for more than a full refresh (see
    // WaitPipelineSlot). A few are normal while the frame time varies around the refresh period.
    static constexpr uint32_t kStandingQueueFrames = 3;
    uint32_t kq_late_run_ = 0;
    uint64_t kq_drains_ = 0;
    uint64_t kq_drains_reported_ = 0;
    int64_t kq_latency_sum_us_ = 0;
    uint64_t kq_latency_n_ = 0;
    uint64_t kq_busy_drops_ = 0;
    std::thread kq_flip_thread_;
    std::thread kq_watch_thread_;
    std::atomic<uint64_t> kms_flip_target_{0};
    uint64_t kms_flips_ = 0;
    std::vector<KmsBuf> kms_bufs_;
    DrmLeaseKms kms_;
    std::unordered_map<VkImage, VkImageView> eye_views_;

    // Vulkan procs
    PFN_vkGetPhysicalDeviceDisplayPropertiesKHR pfn_get_disp_props_ = nullptr;
    PFN_vkGetPhysicalDeviceDisplayPlanePropertiesKHR pfn_get_disp_planes_ = nullptr;
    PFN_vkGetDisplayPlaneSupportedDisplaysKHR pfn_get_plane_displays_ = nullptr;
    PFN_vkGetDisplayModePropertiesKHR pfn_get_disp_modes_ = nullptr;
    PFN_vkCreateDisplayModeKHR pfn_create_disp_mode_ = nullptr;
    PFN_vkCreateDisplayPlaneSurfaceKHR pfn_create_display_surf_ = nullptr;
    PFN_vkDestroySurfaceKHR pfn_destroy_surface_ = nullptr;
    PFN_vkGetPhysicalDeviceSurfaceSupportKHR pfn_get_surf_support_ = nullptr;
    PFN_vkGetPhysicalDeviceSurfaceCapabilitiesKHR pfn_get_surf_caps_ = nullptr;
    PFN_vkGetPhysicalDeviceSurfaceFormatsKHR pfn_get_surf_fmts_ = nullptr;
    PFN_vkGetPhysicalDeviceSurfacePresentModesKHR pfn_get_surf_present_ = nullptr;
    PFN_vkGetDrmDisplayEXT pfn_get_drm_display_ = nullptr;
    PFN_vkAcquireDrmDisplayEXT pfn_acquire_drm_display_ = nullptr;
    PFN_vkReleaseDisplayEXT pfn_release_display_ = nullptr;

    PFN_vkDeviceWaitIdle pfn_dev_wait_idle_ = nullptr;
    PFN_vkCreateSwapchainKHR pfn_create_swapchain_ = nullptr;
    PFN_vkDestroySwapchainKHR pfn_destroy_swapchain_ = nullptr;
    PFN_vkGetSwapchainImagesKHR pfn_get_swap_imgs_ = nullptr;
    PFN_vkAcquireNextImageKHR pfn_acquire_next_ = nullptr;
    PFN_vkQueuePresentKHR pfn_queue_present_ = nullptr;
    PFN_vkCreateImageView pfn_create_img_view_ = nullptr;
    PFN_vkDestroyImageView pfn_destroy_img_view_ = nullptr;
    PFN_vkCreateSampler pfn_create_sampler_ = nullptr;
    PFN_vkDestroySampler pfn_destroy_sampler_ = nullptr;
    PFN_vkCreateShaderModule pfn_create_shader_ = nullptr;
    PFN_vkDestroyShaderModule pfn_destroy_shader_ = nullptr;
    PFN_vkCreateRenderPass pfn_create_rp_ = nullptr;
    PFN_vkDestroyRenderPass pfn_destroy_rp_ = nullptr;
    PFN_vkCreateFramebuffer pfn_create_fb_ = nullptr;
    PFN_vkDestroyFramebuffer pfn_destroy_fb_ = nullptr;
    PFN_vkCreateDescriptorSetLayout pfn_create_dsl_ = nullptr;
    PFN_vkDestroyDescriptorSetLayout pfn_destroy_dsl_ = nullptr;
    PFN_vkCreateDescriptorPool pfn_create_desc_pool_ = nullptr;
    PFN_vkDestroyDescriptorPool pfn_destroy_desc_pool_ = nullptr;
    PFN_vkAllocateDescriptorSets pfn_alloc_desc_ = nullptr;
    PFN_vkUpdateDescriptorSets pfn_update_desc_ = nullptr;
    PFN_vkCreatePipelineLayout pfn_create_pipe_layout_ = nullptr;
    PFN_vkDestroyPipelineLayout pfn_destroy_pipe_layout_ = nullptr;
    PFN_vkCreateGraphicsPipelines pfn_create_gfx_pipes_ = nullptr;
    PFN_vkDestroyPipeline pfn_destroy_pipe_ = nullptr;
    PFN_vkCreateBuffer pfn_create_buf_ = nullptr;
    PFN_vkDestroyBuffer pfn_destroy_buf_ = nullptr;
    PFN_vkGetBufferMemoryRequirements pfn_get_buf_reqs_ = nullptr;
    PFN_vkAllocateMemory pfn_alloc_mem_ = nullptr;
    PFN_vkFreeMemory pfn_free_mem_ = nullptr;
    PFN_vkBindBufferMemory pfn_bind_buf_mem_ = nullptr;
    PFN_vkMapMemory pfn_map_mem_ = nullptr;
    PFN_vkUnmapMemory pfn_unmap_mem_ = nullptr;
    PFN_vkCreateSemaphore pfn_create_sem_ = nullptr;
    PFN_vkDestroySemaphore pfn_destroy_sem_ = nullptr;
    PFN_vkResetFences pfn_reset_fences_ = nullptr;
    PFN_vkResetCommandBuffer pfn_reset_cmd_buf_ = nullptr;
    PFN_vkBeginCommandBuffer pfn_begin_cmd_buf_ = nullptr;
    PFN_vkEndCommandBuffer pfn_end_cmd_buf_ = nullptr;
    PFN_vkCmdPipelineBarrier pfn_cmd_barrier_ = nullptr;
    PFN_vkCmdBeginRenderPass pfn_cmd_begin_rp_ = nullptr;
    PFN_vkCmdEndRenderPass pfn_cmd_end_rp_ = nullptr;
    PFN_vkCmdBindPipeline pfn_cmd_bind_pipe_ = nullptr;
    PFN_vkCmdBindDescriptorSets pfn_cmd_bind_desc_ = nullptr;
    PFN_vkCmdPushConstants pfn_cmd_push_const_ = nullptr;
    PFN_vkCmdSetViewport pfn_cmd_set_vp_ = nullptr;
    PFN_vkCmdSetScissor pfn_cmd_set_sc_ = nullptr;
    PFN_vkCmdDraw pfn_cmd_draw_ = nullptr;
    PFN_vkCmdClearAttachments pfn_cmd_clear_attachments_ = nullptr;
    PFN_vkQueueSubmit pfn_queue_submit_ = nullptr;
    PFN_vkRegisterDisplayEventEXT pfn_register_disp_event_ = nullptr;
    PFN_vkWaitForFences pfn_wait_fences_ = nullptr;
    PFN_vkDestroyFence pfn_destroy_fence_ = nullptr;
    PFN_vkGetPhysicalDeviceFormatProperties2 pfn_get_fmt_props2_ = nullptr;
    PFN_vkCreateImage pfn_create_image_ = nullptr;
    PFN_vkDestroyImage pfn_destroy_image_ = nullptr;
    PFN_vkGetImageMemoryRequirements pfn_get_img_reqs_ = nullptr;
    PFN_vkBindImageMemory pfn_bind_img_mem_ = nullptr;
    PFN_vkGetImageSubresourceLayout pfn_get_subres_layout_ = nullptr;
    PFN_vkGetImageDrmFormatModifierPropertiesEXT pfn_get_img_mod_props_ = nullptr;
    PFN_vkGetMemoryFdKHR pfn_get_mem_fd_ = nullptr;
    PFN_vkCmdCopyImageToBuffer pfn_cmd_copy_img_to_buf_ = nullptr;
    PFN_vkGetMemoryFdPropertiesKHR pfn_get_mem_fd_props_ = nullptr;
    PFN_vkGetSemaphoreFdKHR pfn_get_sem_fd_ = nullptr;
    PFN_vkCreateCommandPool pfn_create_cmd_pool_ = nullptr;
    PFN_vkDestroyCommandPool pfn_destroy_cmd_pool_ = nullptr;
    PFN_vkAllocateCommandBuffers pfn_alloc_cmd_bufs_ = nullptr;
    PFN_vkCreateFence pfn_create_fence_ = nullptr;
    PFN_vkGetFenceStatus pfn_get_fence_status_ = nullptr;
};

} // namespace pico_dp
