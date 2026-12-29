// PICO Connect Linux OpenVR Driver (driver_pico_linux.so)
//
// Implements OpenVR:
//   - IServerTrackedDeviceProvider_004
//   - ITrackedDeviceServerDriver_005
//   - IVRDisplayComponent_003
//   - IVRDriverDirectModeComponent_009  (New SteamVR Linux Direct-Mode Capture API!)
//   - IVRIPCResourceManagerClient_003   (Vulkan OPAQUE_FD shared swapchain textures)
//   - IVRDriverInput_005
//
// Communicates with `pico-connect-linux` over Unix paths inside `$HOME/.local/share/pico-connect-linux/`
// (shared seamlessly across NixOS host, Steam bubblewrap sandbox, and uu-netns):
//   - `vr-bridge.sock`: 6DoF poses, controller inputs, FOV/IPD -> vrserver, haptics <- vrserver
//   - `vr-frames.shm`:  seqlock mmap stereo frame buffer written directly by Present()!

#define VK_NO_PROTOTYPES
#include <vulkan/vulkan.h>
#include <openvr_driver.h>

#include "realtime_thread.h"
#include "dp_direct_output.h"
#include "nvenc_direct.h"
#include "bridge_dedup.h"
#include "hand_gestures.h"
#include "swap_index.h"
#include "stream_aadt_spv.h"
#include <stream_aadt_nv12_generated.h>
#include <stream_aadt_nv12_wide_generated.h>
#include <stream_aadt_nv12_lut_generated.h>
#include <stream_aadt_nv12_half_generated.h>
#include <stream_aadt_nv12_halfwide_generated.h>
#include <stream_aadt_nv12_warp_generated.h>
#include <stream_aadt_nv12_warpwide_generated.h>
#include <stream_aadt_nv12_halfwarp_generated.h>
#include <stream_aadt_nv12_halfwarpwide_generated.h>
#include "aadt_axis_table.h"
#include "descriptor_cache.h"
#include "sampling_quality.h"
#include "tile_tuner.h"
#include "external_timeline_slot.h"
#include "frame_read_tracker.h"
#include "capture_completion.h"
#include "writer_fence_wait.h"
#include "vr_perf_options.h"
#include "vr_perf_cache.h"
#include "stereo_nv12_layout.h"
#include "single_flight_worker.h"
#include "encoded_socket_write.h"
#include "gpu_timestamp.h"
#include <array>

#include <algorithm>
#include <atomic>
#include <chrono>
#include <cmath>
#include <condition_variable>
#include <cstdarg>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <dlfcn.h>
#include <cerrno>
#include <fcntl.h>
#include <poll.h>
#include <drm/drm_fourcc.h>
#include <mutex>
#include <string>
#include <span>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <cstdarg>
#include <sys/un.h>
#include <dirent.h>
#include <pthread.h>
#include <sched.h>
#include <thread>
#include <unistd.h>
#include <unordered_map>
#include <vector>

namespace {


#include "driver/protocol_helpers.inc"
#include "driver/steamvr_sync.inc"
#include "driver/direct_mode_vulkan.inc"
#include "driver/pico_hmd_device.inc"
#include "driver/pico_controller_device.inc"
#include "driver/pico_hand_device.inc"
#include "driver/pico_body_tracker_device.inc"

class PicoServerDriverProvider : public vr::IServerTrackedDeviceProvider {
public:
    vr::EVRInitError Init(vr::IVRDriverContext* pDriverContext) override {
        VR_INIT_SERVER_DRIVER_CONTEXT(pDriverContext);

        uint32_t eye_w = 2592;
        uint32_t eye_h = 2592;
        float fps = 90.0f;
        uint32_t dp_mode = 0;
        uint32_t dp_rotation = 0;
        LoadDriverDisplayConfig(eye_w, eye_h, fps, dp_mode, dp_rotation);

        hmd_ = new PicoHmdDevice(eye_w, eye_h, fps, dp_mode, dp_rotation);
        left_ctrl_ = new PicoControllerDevice(true);
        right_ctrl_ = new PicoControllerDevice(false);
        left_hand_ = new PicoHandDevice(true);
        right_hand_ = new PicoHandDevice(false);

        vr::VRServerDriverHost()->TrackedDeviceAdded("PICO_HMD_LINUX", vr::TrackedDeviceClass_HMD, hmd_);
        vr::VRServerDriverHost()->TrackedDeviceAdded("PICO_CTRL_L_LINUX", vr::TrackedDeviceClass_Controller, left_ctrl_);
        vr::VRServerDriverHost()->TrackedDeviceAdded("PICO_CTRL_R_LINUX", vr::TrackedDeviceClass_Controller, right_ctrl_);
        // Register PICO_HAND_L/R_LINUX lazily when bare-hand tracking actually activates so
        // physical-controller sessions (e.g. VRChat) do not see 4 oculus_touch devices.

        // Register body trackers lazily only when pkt.body_trackers[i].active != 0 so
        // normal controller/hand sessions do not show 8 spurious tracker icons in SteamVR.
        for (size_t i = 0; i < kBodyTrackerCount; ++i) {
            body_trackers_[i] = new PicoBodyTrackerDevice(i, kTrackerSerials[i], kTrackerRoles[i]);
        }

        running_.store(true);
        io_thread_ = std::thread(&PicoServerDriverProvider::BridgeLoop, this);
        return vr::VRInitError_None;
    }

    void Cleanup() override {
        running_.store(false);
        {
            // Only shutdown() here — BridgeLoop() exclusively owns closing the fd to prevent double-close!
            std::lock_guard<std::mutex> lk(sock_mu_);
            if (sock_fd_ >= 0) {
                ::shutdown(sock_fd_, SHUT_RDWR);
            }
        }
        if (io_thread_.joinable()) io_thread_.join();
        delete hmd_; hmd_ = nullptr;
        delete left_ctrl_; left_ctrl_ = nullptr;
        delete right_ctrl_; right_ctrl_ = nullptr;
        delete left_hand_; left_hand_ = nullptr;
        delete right_hand_; right_hand_ = nullptr;
        for (size_t i = 0; i < kBodyTrackerCount; ++i) {
            delete body_trackers_[i];
            body_trackers_[i] = nullptr;
        }
        VR_CLEANUP_SERVER_DRIVER_CONTEXT();
    }

    const char* const* GetInterfaceVersions() override { return vr::k_InterfaceVersions; }

    void RunFrame() override {
        SendDpStatus();
        if (want_left_hand_add_.exchange(false, std::memory_order_acq_rel) &&
            !left_hand_added_.load(std::memory_order_acquire) && left_hand_) {
            vr::VRServerDriverHost()->TrackedDeviceAdded("PICO_HAND_L_LINUX", vr::TrackedDeviceClass_Controller, left_hand_);
            left_hand_added_.store(true, std::memory_order_release);
        }
        if (want_right_hand_add_.exchange(false, std::memory_order_acq_rel) &&
            !right_hand_added_.load(std::memory_order_acquire) && right_hand_) {
            vr::VRServerDriverHost()->TrackedDeviceAdded("PICO_HAND_R_LINUX", vr::TrackedDeviceClass_Controller, right_hand_);
            right_hand_added_.store(true, std::memory_order_release);
        }
        for (size_t i = 0; i < kBodyTrackerCount; ++i) {
            if (want_body_tracker_add_[i].exchange(false, std::memory_order_acq_rel) &&
                !body_tracker_added_[i].load(std::memory_order_acquire) && body_trackers_[i]) {
                vr::VRServerDriverHost()->TrackedDeviceAdded(
                    kTrackerSerials[i], vr::TrackedDeviceClass_GenericTracker, body_trackers_[i]);
                body_tracker_added_[i].store(true, std::memory_order_release);
            }
        }
        vr::VREvent_t ev{};
        while (vr::VRServerDriverHost()->PollNextEvent(&ev, sizeof(ev))) {
            if (ev.eventType == vr::VREvent_Input_HapticVibration) {
                auto& h = ev.data.hapticVibration;
                uint32_t side = 0;
                if (left_ctrl_ && h.componentHandle == left_ctrl_->haptic_handle()) side = 1;
                else if (right_ctrl_ && h.componentHandle == right_ctrl_->haptic_handle()) side = 2;
                if (side != 0) {
                    // Like the official driver (PicoDriverProvider::RunFrame): pulses shorter than
                    // 40 ms become 40 ms and the frequency is at least 5 Hz. SteamVR UI ticks and
                    // legacy TriggerHapticPulse() are a few ms, which the headset's motors (driven
                    // through xrApplyHapticFeedback) do not render perceptibly.
                    const float duration = h.fDurationSeconds < 0.04f ? 0.04f : h.fDurationSeconds;
                    const float frequency = std::max(h.fFrequency, 5.0f);
                    BridgeHapticPacket pkt{kBridgeMagic, side, h.fAmplitude, duration, frequency};
                    std::lock_guard<std::mutex> lk(sock_mu_);
                    if (sock_fd_ >= 0) {
                        ssize_t ignored = ::send(sock_fd_, &pkt, sizeof(pkt), MSG_NOSIGNAL);
                        (void)ignored;
                    }
                }
            }
        }
    }

    bool ShouldBlockStandbyMode() override { return false; }
    void EnterStandby() override {}
    void LeaveStandby() override {}

private:
    // Report DP output changes to the GUI (it paces the HMD's DP-VR switch and recovers stuck
    // starts from them); re-sent once a second so a reconnected GUI catches up.
    uint32_t dp_status_sent_ = UINT32_MAX;
    uint32_t dp_modesets_sent_ = UINT32_MAX;
    std::chrono::steady_clock::time_point dp_status_sent_at_{};

    void SendDpStatus() {
        if (!hmd_) return;
        const uint32_t status = hmd_->DpStatus();
        const uint32_t modesets = hmd_->DpModesets();
        const auto now = std::chrono::steady_clock::now();
        if (status == dp_status_sent_ && modesets == dp_modesets_sent_ && now - dp_status_sent_at_ < std::chrono::seconds(1)) {
            return;
        }
        BridgeDpStatusPacket pkt{kDpStatusMagic, status, modesets, {0, 0}};
        std::lock_guard<std::mutex> lk(sock_mu_);
        if (sock_fd_ < 0) return;
        if (::send(sock_fd_, &pkt, sizeof(pkt), MSG_NOSIGNAL) == static_cast<ssize_t>(sizeof(pkt))) {
            dp_status_sent_ = status;
            dp_modesets_sent_ = modesets;
            dp_status_sent_at_ = now;
        }
    }

    void BridgeLoop() {
        ConfigureRealtimeMediaThread("vr-bridge-io");
        const std::string path = GetBridgeSocketPath();
        while (running_.load()) {
            int fd = ::socket(AF_UNIX, SOCK_STREAM, 0);
            if (fd < 0) {
                std::this_thread::sleep_for(std::chrono::seconds(1));
                continue;
            }
            sockaddr_un addr{};
            addr.sun_family = AF_UNIX;
            std::strncpy(addr.sun_path, path.c_str(), sizeof(addr.sun_path) - 1);
            if (::connect(fd, reinterpret_cast<sockaddr*>(&addr), sizeof(addr)) != 0) {
                ::close(fd);
                std::this_thread::sleep_for(std::chrono::milliseconds(500));
                continue;
            }
            {
                std::lock_guard<std::mutex> lk(sock_mu_);
                sock_fd_ = fd;
            }

            BridgeTrackingPacket pkt{};
            while (running_.load()) {
                uint8_t* ptr = reinterpret_cast<uint8_t*>(&pkt);
                size_t got = 0;
                while (got < sizeof(pkt)) {
                    ssize_t n = ::recv(fd, ptr + got, sizeof(pkt) - got, 0);
                    if (n <= 0) {
                        got = 0;
                        break;
                    }
                    got += static_cast<size_t>(n);
                }
                if (got != sizeof(pkt)) break;
                if (pkt.magic != kBridgeMagic || pkt.version != kBridgeVersion) continue;

                if (hmd_) hmd_->UpdateFromBridge(pkt);
                // Hands decide the input mode. PICO 4 Ultra keeps the controllers tracked while the
                // headset's active input device is hands, so live hand joints must mute the
                // controllers instead of the controllers gating the hands.
                const uint64_t hand_now_ms = SteadyMs();
                // Pressing a controller is the explicit way back to controllers: suppress the hand
                // for a moment so the first click is never swallowed by the hand hold.
                constexpr uint64_t kControllerOverrideMs = 500;
                if (pkt.left_buttons != 0 || pkt.left_trigger > 0.05f || pkt.left_grip > 0.05f) {
                    left_ctrl_override_until_ = hand_now_ms + kControllerOverrideMs;
                }
                if (pkt.right_buttons != 0 || pkt.right_trigger > 0.05f || pkt.right_grip > 0.05f) {
                    right_ctrl_override_until_ = hand_now_ms + kControllerOverrideMs;
                }
                const bool left_hands = left_hand_prio_.Update(
                    HandDataLive(pkt.left_hand) && hand_now_ms >= left_ctrl_override_until_, hand_now_ms);
                const bool right_hands = right_hand_prio_.Update(
                    HandDataLive(pkt.right_hand) && hand_now_ms >= right_ctrl_override_until_, hand_now_ms);
                if (left_ctrl_) {
                    left_ctrl_->UpdateFromBridge(pkt.left_active != 0 && !left_hands, pkt.left_pos, pkt.left_rot,
                                                 pkt.left_lin_vel, pkt.left_ang_vel, pkt.left_buttons,
                                                 pkt.left_joy_x, pkt.left_joy_y, pkt.left_trigger, pkt.left_grip,
                                                 pkt.left_battery, pkt.left_lin_acc);
                }
                if (right_ctrl_) {
                    right_ctrl_->UpdateFromBridge(pkt.right_active != 0 && !right_hands, pkt.right_pos, pkt.right_rot,
                                                  pkt.right_lin_vel, pkt.right_ang_vel, pkt.right_buttons,
                                                  pkt.right_joy_x, pkt.right_joy_y, pkt.right_trigger, pkt.right_grip,
                                                  pkt.right_battery, pkt.right_lin_acc);
                }
                if (left_hand_) {
                    if (left_hand_added_.load(std::memory_order_acquire)) {
                        left_hand_->UpdateFromBridge(pkt.left_hand);
                    } else if (HandDataLive(pkt.left_hand)) {
                        want_left_hand_add_.store(true, std::memory_order_release);
                    }
                }
                if (right_hand_) {
                    if (right_hand_added_.load(std::memory_order_acquire)) {
                        right_hand_->UpdateFromBridge(pkt.right_hand);
                    } else if (HandDataLive(pkt.right_hand)) {
                        want_right_hand_add_.store(true, std::memory_order_release);
                    }
                }
                for (size_t i = 0; i < kBodyTrackerCount; ++i) {
                    if (body_trackers_[i]) {
                        if (body_tracker_added_[i].load(std::memory_order_acquire)) {
                            body_trackers_[i]->UpdateFromBridge(pkt.body_trackers[i]);
                        } else if (pkt.body_trackers[i].active != 0) {
                            want_body_tracker_add_[i].store(true, std::memory_order_release);
                        }
                    }
                }
            }

            left_hand_prio_.Reset();
            right_hand_prio_.Reset();
            {
                std::lock_guard<std::mutex> lk(sock_mu_);
                if (sock_fd_ == fd) sock_fd_ = -1;
            }
            ::close(fd);
        }
    }

    PicoHmdDevice* hmd_ = nullptr;
    PicoControllerDevice* left_ctrl_ = nullptr;
    PicoControllerDevice* right_ctrl_ = nullptr;
    PicoHandDevice* left_hand_ = nullptr;
    PicoHandDevice* right_hand_ = nullptr;
    std::atomic<bool> left_hand_added_{false};
    std::atomic<bool> right_hand_added_{false};
    std::atomic<bool> want_left_hand_add_{false};
    std::atomic<bool> want_right_hand_add_{false};
    hg::HandPriority left_hand_prio_;
    hg::HandPriority right_hand_prio_;
    uint64_t left_ctrl_override_until_ = 0;
    uint64_t right_ctrl_override_until_ = 0;
    static constexpr const char* kTrackerSerials[kBodyTrackerCount] = {
        "PICO_TRACKER_WAIST_LINUX",
        "PICO_TRACKER_CHEST_LINUX",
        "PICO_TRACKER_LFOOT_LINUX",
        "PICO_TRACKER_RFOOT_LINUX",
        "PICO_TRACKER_LKNEE_LINUX",
        "PICO_TRACKER_RKNEE_LINUX",
        "PICO_TRACKER_LELBOW_LINUX",
        "PICO_TRACKER_RELBOW_LINUX",
    };
    static constexpr const char* kTrackerRoles[kBodyTrackerCount] = {
        "vive_tracker_waist",
        "vive_tracker_chest",
        "vive_tracker_left_foot",
        "vive_tracker_right_foot",
        "vive_tracker_left_knee",
        "vive_tracker_right_knee",
        "vive_tracker_left_elbow",
        "vive_tracker_right_elbow",
    };
    PicoBodyTrackerDevice* body_trackers_[kBodyTrackerCount]{};
    std::atomic<bool> body_tracker_added_[kBodyTrackerCount]{};
    std::atomic<bool> want_body_tracker_add_[kBodyTrackerCount]{};
    std::atomic<bool> running_{false};
    std::thread io_thread_;
    std::mutex sock_mu_;
    int sock_fd_ = -1;
};

PicoServerDriverProvider g_provider;

} // namespace

extern "C" __attribute__((visibility("default")))
void* HmdDriverFactory(const char* pInterfaceName, int* pReturnCode) {
    if (std::strcmp(vr::IServerTrackedDeviceProvider_Version, pInterfaceName) == 0) {
        return &g_provider;
    }
    if (pReturnCode) {
        *pReturnCode = vr::VRInitError_Init_InterfaceNotFound;
    }
    return nullptr;
}
