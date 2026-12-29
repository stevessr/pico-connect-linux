// DRM/KMS scanout for the PICO DP-VR output on a Wayland DRM-lease fd.
//
// Why: on NVIDIA, presenting 5176x2804@90 through VK_KHR_display delivers the *left half of the
// frame to both HMD eyes* (verified with the HMD's own DP-in buffer dumps), while KWin's KMS
// scanout of the very same mode splits correctly. So the driver renders into exportable
// (dma-buf + DRM format modifier) Vulkan images and scans them out itself with atomic KMS on the
// leased connector/CRTC/plane, exactly like a Wayland compositor (or gamescope) does.
//
// Raw uapi ioctls only (no libdrm dependency inside SteamVR's runtime container).
#pragma once

#include "realtime_thread.h"

#include <drm/drm.h>
#include <drm/drm_fourcc.h>
#include <drm/drm_mode.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <sys/ioctl.h>
#include <unistd.h>

#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <mutex>
#include <string>
#include <thread>
#include <unordered_map>
#include <vector>

namespace pico_dp {

inline void DpLog(const char* fmt, ...);

class DrmLeaseKms {
public:
    ~DrmLeaseKms() { Stop(); }

    // `fd` is the lease fd (owned by the caller); `conn_id` the leased connector.
    bool Init(int fd, uint32_t conn_id, uint32_t want_w, uint32_t want_h, uint32_t want_mhz) {
        fd_ = fd;
        conn_id_ = conn_id;
        crtc_id_ = plane_id_ = mode_blob_ = 0;
        prop_fb_id_ = prop_crtc_id_ = prop_src_x_id_ = prop_src_y_id_ = 0;
        prop_src_w_id_ = prop_src_h_id_ = prop_crtc_x_id_ = prop_crtc_y_id_ = 0;
        prop_crtc_w_id_ = prop_crtc_h_id_ = prop_in_fence_id_ = 0;
        retimed_ = false;
        no_mode_ = false;
        flip_pending_ = false;
        seq_unsupported_ = false;
        stop_.store(false);
        SetCap(DRM_CLIENT_CAP_UNIVERSAL_PLANES, 1);
        if (!SetCap(DRM_CLIENT_CAP_ATOMIC, 1)) {
            DpLog("[pico_dp] KMS: DRM_CLIENT_CAP_ATOMIC failed (errno=%d)\n", errno);
            return false;
        }

        // CRTC: a lessee only sees the leased objects.
        drm_mode_card_res res{};
        if (!Ioctl(DRM_IOCTL_MODE_GETRESOURCES, &res)) return Fail("GETRESOURCES");
        std::vector<uint32_t> crtcs(res.count_crtcs), conns(res.count_connectors);
        drm_mode_card_res res2{};
        res2.count_crtcs = res.count_crtcs;
        res2.crtc_id_ptr = reinterpret_cast<uintptr_t>(crtcs.data());
        res2.count_connectors = res.count_connectors;
        res2.connector_id_ptr = reinterpret_cast<uintptr_t>(conns.data());
        if (!Ioctl(DRM_IOCTL_MODE_GETRESOURCES, &res2)) return Fail("GETRESOURCES(2)");
        if (crtcs.empty()) return Fail("no leased CRTC");
        crtc_id_ = crtcs[0];

        // Connector modes
        drm_mode_get_connector gc{};
        gc.connector_id = conn_id_;
        if (!Ioctl(DRM_IOCTL_MODE_GETCONNECTOR, &gc)) return Fail("GETCONNECTOR");
        std::vector<drm_mode_modeinfo> modes(gc.count_modes);
        std::vector<uint32_t> encs(gc.count_encoders);
        std::vector<uint32_t> cprops(gc.count_props);
        std::vector<uint64_t> cvals(gc.count_props);
        drm_mode_get_connector gc2{};
        gc2.connector_id = conn_id_;
        gc2.count_modes = gc.count_modes;
        gc2.modes_ptr = reinterpret_cast<uintptr_t>(modes.data());
        gc2.count_encoders = gc.count_encoders;
        gc2.encoders_ptr = reinterpret_cast<uintptr_t>(encs.data());
        gc2.count_props = gc.count_props;
        gc2.props_ptr = reinterpret_cast<uintptr_t>(cprops.data());
        gc2.prop_values_ptr = reinterpret_cast<uintptr_t>(cvals.data());
        if (!Ioctl(DRM_IOCTL_MODE_GETCONNECTOR, &gc2)) return Fail("GETCONNECTOR(2)");
        bool found = false;
        uint32_t best_diff = UINT32_MAX;
        for (uint32_t i = 0; i < gc2.count_modes && i < modes.size(); ++i) {
            const auto& m = modes[i];
            if (m.hdisplay != want_w || m.vdisplay != want_h || m.htotal == 0 || m.vtotal == 0) continue;
            const uint32_t mhz = RefreshMhz(m);
            const uint32_t diff = mhz > want_mhz ? mhz - want_mhz : want_mhz - mhz;
            if (diff < best_diff) {
                best_diff = diff;
                mode_ = m;
                found = true;
            }
        }
        if (!found) {
            DpLog("[pico_dp] KMS: connector %u has no %ux%u mode (%u modes)\n", conn_id_, want_w, want_h,
                  gc2.count_modes);
            no_mode_ = true;
            return false;
        }

        // Primary plane (lessee sees only leased planes)
        drm_mode_get_plane_res pr{};
        if (!Ioctl(DRM_IOCTL_MODE_GETPLANERESOURCES, &pr)) return Fail("GETPLANERESOURCES");
        std::vector<uint32_t> planes(pr.count_planes);
        drm_mode_get_plane_res pr2{};
        pr2.count_planes = pr.count_planes;
        pr2.plane_id_ptr = reinterpret_cast<uintptr_t>(planes.data());
        if (!Ioctl(DRM_IOCTL_MODE_GETPLANERESOURCES, &pr2)) return Fail("GETPLANERESOURCES(2)");
        for (uint32_t p : planes) {
            auto props = GetProps(p, DRM_MODE_OBJECT_PLANE);
            auto it = props.find("type");
            if (it != props.end() && it->second.value == 1 /* DRM_PLANE_TYPE_PRIMARY */) {
                plane_id_ = p;
                break;
            }
            if (plane_id_ == 0) plane_id_ = p;
        }
        if (plane_id_ == 0) return Fail("no leased plane");

        conn_props_ = GetProps(conn_id_, DRM_MODE_OBJECT_CONNECTOR);
        crtc_props_ = GetProps(crtc_id_, DRM_MODE_OBJECT_CRTC);
        plane_props_ = GetProps(plane_id_, DRM_MODE_OBJECT_PLANE);
        for (const char* n : {"CRTC_ID"}) {
            if (!conn_props_.count(n)) return Fail("connector prop missing");
        }
        for (const char* n : {"MODE_ID", "ACTIVE"}) {
            if (!crtc_props_.count(n)) return Fail("CRTC prop missing");
        }
        for (const char* n : {"FB_ID", "CRTC_ID", "SRC_X", "SRC_Y", "SRC_W", "SRC_H", "CRTC_X", "CRTC_Y",
                              "CRTC_W", "CRTC_H"}) {
            if (!plane_props_.count(n)) return Fail("plane prop missing");
        }
        prop_fb_id_ = plane_props_["FB_ID"].id;
        prop_crtc_id_ = plane_props_["CRTC_ID"].id;
        prop_src_x_id_ = plane_props_["SRC_X"].id;
        prop_src_y_id_ = plane_props_["SRC_Y"].id;
        prop_src_w_id_ = plane_props_["SRC_W"].id;
        prop_src_h_id_ = plane_props_["SRC_H"].id;
        prop_crtc_x_id_ = plane_props_["CRTC_X"].id;
        prop_crtc_y_id_ = plane_props_["CRTC_Y"].id;
        prop_crtc_w_id_ = plane_props_["CRTC_W"].id;
        prop_crtc_h_id_ = plane_props_["CRTC_H"].id;
        if (auto it = plane_props_.find("IN_FENCE_FD"); it != plane_props_.end()) {
            prop_in_fence_id_ = it->second.id;
        }

        // The HMD panel runs at exactly 90.000 Hz, but the EDID's only 5176x2804 timing is 89.939 Hz:
        // the DP-in phase then drifts through the HMD's capture window every ~15.7 s and the HMD
        // reads half-captured frames (bottom metadata invalid -> 2-3 s flicker bursts). Re-time the
        // EDID mode to the requested refresh by nudging only the pixel clock.
        const char* exact_env = std::getenv("PICO_DP_KMS_EDID_RATE");
        if (!(exact_env && exact_env[0] == '1') && want_mhz != 0) {
            const uint64_t tot = static_cast<uint64_t>(mode_.htotal) * mode_.vtotal;
            const uint32_t new_clock = static_cast<uint32_t>((tot * want_mhz + 500000ull) / 1000000ull);
            const uint32_t old_clock = mode_.clock;
            const uint32_t dclk = new_clock > old_clock ? new_clock - old_clock : old_clock - new_clock;
            if (dclk != 0 && dclk * 200u < old_clock) {  // stay within 0.5%
                edid_mode_ = mode_;
                retimed_ = true;
                mode_.clock = new_clock;
                mode_.vrefresh = (want_mhz + 500u) / 1000u;
                mode_.type &= ~static_cast<uint32_t>(DRM_MODE_TYPE_PREFERRED);
                mode_.type |= DRM_MODE_TYPE_USERDEF;
                std::snprintf(mode_.name, sizeof(mode_.name), "%ux%u@%u", mode_.hdisplay, mode_.vdisplay,
                              want_mhz);
                DpLog("[pico_dp] KMS: re-timed mode clock %u -> %u kHz (%u -> %u mHz)\n", old_clock, new_clock,
                      static_cast<uint32_t>(static_cast<uint64_t>(old_clock) * 1000000ull / tot),
                      RefreshMhz(mode_));
            }
        }

        drm_mode_create_blob cb{};
        cb.data = reinterpret_cast<uintptr_t>(&mode_);
        cb.length = sizeof(mode_);
        if (!Ioctl(DRM_IOCTL_MODE_CREATEPROPBLOB, &cb)) return Fail("CREATEPROPBLOB");
        mode_blob_ = cb.blob_id;

        DpLog("[pico_dp] KMS: lease fd=%d conn=%u crtc=%u plane=%u mode=%ux%u@%umHz clock=%ukHz htotal=%u vtotal=%u (%u leased crtcs, %u planes)\n",
              fd_, conn_id_, crtc_id_, plane_id_, mode_.hdisplay, mode_.vdisplay, RefreshMhz(mode_),
              mode_.clock, mode_.htotal, mode_.vtotal, res.count_crtcs, pr.count_planes);
        return true;
    }

    uint32_t Width() const { return mode_.hdisplay; }
    uint32_t Height() const { return mode_.vdisplay; }
    uint32_t RefreshMhz() const { return RefreshMhz(mode_); }

    // Modifiers the plane can scan out for `fourcc` (empty = plane has no IN_FORMATS, unknown).
    std::vector<uint64_t> PlaneModifiers(uint32_t fourcc) {
        std::vector<uint64_t> out;
        auto it = plane_props_.find("IN_FORMATS");
        if (it == plane_props_.end() || it->second.value == 0) return out;
        drm_mode_get_blob gb{};
        gb.blob_id = static_cast<uint32_t>(it->second.value);
        if (!Ioctl(DRM_IOCTL_MODE_GETPROPBLOB, &gb) || gb.length == 0) return out;
        std::vector<uint8_t> data(gb.length);
        gb.data = reinterpret_cast<uintptr_t>(data.data());
        if (!Ioctl(DRM_IOCTL_MODE_GETPROPBLOB, &gb)) return out;
        if (data.size() < sizeof(drm_format_modifier_blob)) return out;
        const auto* hdr = reinterpret_cast<const drm_format_modifier_blob*>(data.data());
        const auto* fmts = reinterpret_cast<const uint32_t*>(data.data() + hdr->formats_offset);
        const auto* mods = reinterpret_cast<const drm_format_modifier*>(data.data() + hdr->modifiers_offset);
        int fmt_idx = -1;
        for (uint32_t i = 0; i < hdr->count_formats; ++i) {
            if (fmts[i] == fourcc) {
                fmt_idx = static_cast<int>(i);
                break;
            }
        }
        if (fmt_idx < 0) return out;
        for (uint32_t i = 0; i < hdr->count_modifiers; ++i) {
            const auto& m = mods[i];
            if (fmt_idx >= static_cast<int>(m.offset) && fmt_idx < static_cast<int>(m.offset) + 64 &&
                (m.formats & (1ull << (fmt_idx - m.offset)))) {
                out.push_back(m.modifier);
            }
        }
        return out;
    }

    bool AddFb(int dmabuf_fd, uint32_t w, uint32_t h, uint32_t fourcc, uint32_t pitch, uint32_t offset,
               uint64_t modifier, uint32_t* out_fb, uint32_t* out_handle) {
        drm_prime_handle ph{};
        ph.fd = dmabuf_fd;
        if (!Ioctl(DRM_IOCTL_PRIME_FD_TO_HANDLE, &ph)) return Fail("PRIME_FD_TO_HANDLE");
        drm_mode_fb_cmd2 fb{};
        fb.width = w;
        fb.height = h;
        fb.pixel_format = fourcc;
        fb.flags = DRM_MODE_FB_MODIFIERS;
        fb.handles[0] = ph.handle;
        fb.pitches[0] = pitch;
        fb.offsets[0] = offset;
        fb.modifier[0] = modifier;
        if (!Ioctl(DRM_IOCTL_MODE_ADDFB2, &fb)) {
            DpLog("[pico_dp] KMS: ADDFB2 failed errno=%d (%ux%u fourcc=0x%x pitch=%u mod=0x%llx)\n", errno, w, h,
                  fourcc, pitch, static_cast<unsigned long long>(modifier));
            CloseHandle(ph.handle);
            return false;
        }
        *out_fb = fb.fb_id;
        *out_handle = ph.handle;
        return true;
    }

    // Driver-allocated linear scanout buffer (the display engine's own memory); exported as a
    // dma-buf for Vulkan to import. Vulkan-exported dma-bufs scanned out garbage on NVIDIA.
    bool CreateDumbFb(uint32_t w, uint32_t h, uint32_t fourcc, uint32_t* out_fb, uint32_t* out_handle,
                      uint32_t* out_pitch, uint64_t* out_size, int* out_fd) {
        drm_mode_create_dumb cd{};
        cd.width = w;
        cd.height = h;
        cd.bpp = 32;
        if (!Ioctl(DRM_IOCTL_MODE_CREATE_DUMB, &cd)) return Fail("CREATE_DUMB");
        drm_mode_fb_cmd2 fb{};
        fb.width = w;
        fb.height = h;
        fb.pixel_format = fourcc;
        fb.handles[0] = cd.handle;
        fb.pitches[0] = cd.pitch;
        if (!Ioctl(DRM_IOCTL_MODE_ADDFB2, &fb)) {
            DpLog("[pico_dp] KMS: ADDFB2(dumb) failed errno=%d\n", errno);
            CloseHandle(cd.handle);
            return false;
        }
        drm_prime_handle ph{};
        ph.handle = cd.handle;
        ph.flags = DRM_CLOEXEC | DRM_RDWR;
        if (!Ioctl(DRM_IOCTL_PRIME_HANDLE_TO_FD, &ph)) {
            DpLog("[pico_dp] KMS: PRIME_HANDLE_TO_FD(dumb) failed errno=%d\n", errno);
            uint32_t id = fb.fb_id;
            Ioctl(DRM_IOCTL_MODE_RMFB, &id);
            CloseHandle(cd.handle);
            return false;
        }
        *out_fb = fb.fb_id;
        *out_handle = cd.handle;
        *out_pitch = cd.pitch;
        *out_size = cd.size;
        *out_fd = ph.fd;
        return true;
    }

    void RemoveFb(uint32_t fb_id, uint32_t handle) {
        if (fd_ < 0) return;
        if (fb_id) {
            uint32_t id = fb_id;
            Ioctl(DRM_IOCTL_MODE_RMFB, &id);
        }
        if (handle) CloseHandle(handle);
    }

    // Value of enum property `prop_id` named `name` (or -1).
    int64_t EnumValue(uint32_t prop_id, const char* name) {
        drm_mode_get_property gp{};
        gp.prop_id = prop_id;
        if (!Ioctl(DRM_IOCTL_MODE_GETPROPERTY, &gp) || gp.count_enum_blobs == 0) return -1;
        std::vector<drm_mode_property_enum> en(gp.count_enum_blobs);
        std::vector<uint64_t> vals(gp.count_values);
        drm_mode_get_property gp2{};
        gp2.prop_id = prop_id;
        gp2.count_enum_blobs = gp.count_enum_blobs;
        gp2.enum_blob_ptr = reinterpret_cast<uintptr_t>(en.data());
        gp2.count_values = gp.count_values;
        gp2.values_ptr = reinterpret_cast<uintptr_t>(vals.data());
        if (!Ioctl(DRM_IOCTL_MODE_GETPROPERTY, &gp2)) return -1;
        for (const auto& e : en) {
            if (std::strcmp(e.name, name) == 0) return static_cast<int64_t>(e.value);
        }
        return -1;
    }

    // Blocking full modeset that also shows `fb_id`.
    bool Modeset(uint32_t fb_id) {
        Atomic a;
        a.Add(conn_id_, conn_props_["CRTC_ID"].id, crtc_id_);
        // The HMD decodes per-frame metadata from exact pixel bits in the first/last rows; NVIDIA's
        // default "auto" (temporal) dithering perturbs them frame to frame. Turn it off, and drop any
        // colour transforms a previous owner (KWin) left on the CRTC.
        if (conn_props_.count("dithering mode")) {
            const int64_t off = EnumValue(conn_props_["dithering mode"].id, "off");
            if (off >= 0) a.Add(conn_id_, conn_props_["dithering mode"].id, static_cast<uint64_t>(off));
        }
        for (const char* n : {"GAMMA_LUT", "DEGAMMA_LUT", "CTM", "NV_CRTC_REGAMMA_LUT"}) {
            if (crtc_props_.count(n)) a.Add(crtc_id_, crtc_props_[n].id, 0);
        }
        a.Add(crtc_id_, crtc_props_["MODE_ID"].id, mode_blob_);
        a.Add(crtc_id_, crtc_props_["ACTIVE"].id, 1);
        AddPlaneProps(a, fb_id);
        if (!Commit(a, DRM_MODE_ATOMIC_ALLOW_MODESET, 0)) {
            DpLog("[pico_dp] KMS: modeset commit failed errno=%d (%ux%u@%umHz clock=%ukHz)\n", errno,
                  mode_.hdisplay, mode_.vdisplay, RefreshMhz(mode_), mode_.clock);
            if (!retimed_) return false;
            // Driver refused the re-timed clock: fall back to the EDID timing.
            retimed_ = false;
            mode_ = edid_mode_;
            drm_mode_create_blob cb{};
            cb.data = reinterpret_cast<uintptr_t>(&mode_);
            cb.length = sizeof(mode_);
            if (!Ioctl(DRM_IOCTL_MODE_CREATEPROPBLOB, &cb)) return Fail("CREATEPROPBLOB(edid)");
            drm_mode_destroy_blob db{};
            db.blob_id = mode_blob_;
            Ioctl(DRM_IOCTL_MODE_DESTROYPROPBLOB, &db);
            mode_blob_ = cb.blob_id;
            return Modeset(fb_id);
        }
        DpLog("[pico_dp] KMS: modeset %ux%u@%umHz clock=%ukHz ok\n", mode_.hdisplay, mode_.vdisplay,
              RefreshMhz(mode_), mode_.clock);
        return true;
    }

    // The last Init() failed only because the connector lacks the wanted mode: the HMD still
    // shows its desktop EDID (it has not switched its DP-in to DP-VR yet, or missed it).
    bool LastInitNoMode() const { return no_mode_; }

    // Blocking modeset that turns the CRTC off (plane, connector and mode detached). The next
    // Modeset() then brings the link up from scratch, so the DP link retrains and the HMD's
    // DP-in sees a fresh video start.
    bool PowerOff() {
        WaitFlipDone(40);
        Atomic a;
        a.Add(plane_id_, plane_props_["FB_ID"].id, 0);
        a.Add(plane_id_, plane_props_["CRTC_ID"].id, 0);
        a.Add(conn_id_, conn_props_["CRTC_ID"].id, 0);
        a.Add(crtc_id_, crtc_props_["MODE_ID"].id, 0);
        a.Add(crtc_id_, crtc_props_["ACTIVE"].id, 0);
        if (!Commit(a, DRM_MODE_ATOMIC_ALLOW_MODESET, 0)) {
            DpLog("[pico_dp] KMS: power-off commit failed errno=%d\n", errno);
            return false;
        }
        DpLog("[pico_dp] KMS: output powered off for relink\n");
        return true;
    }

    bool HasInFence() const { return prop_in_fence_id_ != 0; }

    // Non-blocking page flip with completion event; returns false (errno set) on failure.
    // `in_fence_fd` (sync_file, optional): the display engine waits for it before latching the
    // new FB, so the CPU never has to wait for the GPU.
    bool Flip(uint32_t fb_id, uint64_t user_data, int in_fence_fd = -1) {
        const uint64_t w = mode_.hdisplay;
        const uint64_t h = mode_.vdisplay;
        const uint32_t obj_id = plane_id_;
        uint32_t prop_ids[11] = {
            prop_fb_id_,
            prop_crtc_id_,
            prop_src_x_id_,
            prop_src_y_id_,
            prop_src_w_id_,
            prop_src_h_id_,
            prop_crtc_x_id_,
            prop_crtc_y_id_,
            prop_crtc_w_id_,
            prop_crtc_h_id_,
            0,
        };
        uint64_t prop_vals[11] = {
            fb_id,
            crtc_id_,
            0,
            0,
            w << 16,
            h << 16,
            0,
            0,
            w,
            h,
            0,
        };
        uint32_t prop_count = 10;
        if (in_fence_fd >= 0 && prop_in_fence_id_ != 0) {
            prop_ids[prop_count] = prop_in_fence_id_;
            prop_vals[prop_count] = static_cast<uint64_t>(in_fence_fd);
            ++prop_count;
        }
        {
            std::lock_guard<std::mutex> lk(mu_);
            flip_pending_ = true;
        }
        if (!CommitRaw(&obj_id, &prop_count, 1, prop_ids, prop_vals,
                       DRM_MODE_ATOMIC_NONBLOCK | DRM_MODE_PAGE_FLIP_EVENT, user_data)) {
            std::lock_guard<std::mutex> lk(mu_);
            flip_pending_ = false;
            return false;
        }
        return true;
    }

    // Wait until no flip is pending (FIFO pacing). Returns false on timeout.
    bool WaitFlipDone(int timeout_ms) {
        std::unique_lock<std::mutex> lk(mu_);
        return cv_.wait_for(lk, std::chrono::milliseconds(timeout_ms),
                            [this] { return !flip_pending_ || stop_.load(); }) &&
               !flip_pending_;
    }

    // Wait for the next flip completion (used as the hardware VBlank signal).
    bool WaitNextFlip(uint64_t timeout_ns) {
        std::unique_lock<std::mutex> lk(mu_);
        const uint64_t seq = flip_seq_;
        return cv_.wait_for(lk, std::chrono::nanoseconds(timeout_ns),
                            [this, seq] { return flip_seq_ != seq || stop_.load(); }) &&
               flip_seq_ != seq;
    }

    // Wait for the next hardware vblank of the leased CRTC (DRM_IOCTL_CRTC_QUEUE_SEQUENCE event);
    // falls back to the next page-flip completion if the driver lacks CRTC sequence events.
    bool WaitVBlank(uint64_t timeout_ns) {
        if (fd_ < 0 || stop_.load()) return false;
        if (!seq_unsupported_) {
            uint64_t tag;
            {
                std::lock_guard<std::mutex> lk(mu_);
                tag = ++seq_tag_;
            }
            drm_crtc_queue_sequence q{};
            q.crtc_id = crtc_id_;
            q.flags = DRM_CRTC_SEQUENCE_RELATIVE;
            q.sequence = 1;
            q.user_data = tag;
            if (Ioctl(DRM_IOCTL_CRTC_QUEUE_SEQUENCE, &q)) {
                std::unique_lock<std::mutex> lk(mu_);
                return cv_.wait_for(lk, std::chrono::nanoseconds(timeout_ns),
                                    [this, tag] { return seq_done_tag_ >= tag || stop_.load(); }) &&
                       seq_done_tag_ >= tag;
            }
            const int err = errno;
            if (err == EOPNOTSUPP || err == ENOTTY) seq_unsupported_ = true;
            if (seq_logged_++ < 3) {
                DpLog("[pico_dp] KMS: CRTC_QUEUE_SEQUENCE failed (errno=%d), using flip event as vblank\n", err);
            }
        }
        return WaitSyntheticVBlank(timeout_ns);
    }

    // nvidia-drm has no CRTC sequence events, and flip events only exist while we flip every
    // refresh. When the app is slower than the display, keep a steady vblank clock anyway:
    // real flip completions re-anchor it, otherwise vblanks are predicted from the last real one
    // using the exact mode period (SteamVR's frame pacing collapses without regular vsyncs).
    bool WaitSyntheticVBlank(uint64_t timeout_ns) {
        const int64_t period_ns = ModePeriodNs();
        if (period_ns <= 0) return WaitNextFlip(timeout_ns);
        std::unique_lock<std::mutex> lk(mu_);
        const auto per = std::chrono::nanoseconds(period_ns);
        const auto deadline = std::chrono::steady_clock::now() + std::chrono::nanoseconds(timeout_ns);
        for (;;) {
            const auto now = std::chrono::steady_clock::now();
            auto anchor = (flip_seq_ > 0) ? last_flip_tp_ : now;
            if (synth_last_ > anchor) anchor = synth_last_;
            auto target = anchor + per;
            while (target <= now) target += per;
            // Don't report two vblanks closer than half a period.
            if (target - synth_last_ < per / 2) target += per;
            const uint64_t seq = flip_seq_;
            if (target > deadline) return false;
            const bool flipped =
                cv_.wait_until(lk, target, [this, seq] { return flip_seq_ != seq || stop_.load(); });
            if (stop_.load()) return false;
            if (!flipped) {
                synth_last_ = target;
                return true;
            }
            // A flip completing within half a period of the last reported vblank is that same
            // vblank (the predicted clock drifts against the real one): re-anchor on it, but do not
            // report it again. Reporting both doubled vsyncs to SteamVR whenever the announcer was
            // waiting here right after a predicted one (no running-start sleep in between).
            const auto gap = last_flip_tp_ > synth_last_ ? last_flip_tp_ - synth_last_ : synth_last_ - last_flip_tp_;
            const bool same_vblank = synth_last_.time_since_epoch().count() != 0 && gap < per / 2;
            synth_last_ = last_flip_tp_;
            if (!same_vblank) return true;
        }
    }

    int64_t ModePeriodNs() const {
        if (!mode_.clock || !mode_.htotal || !mode_.vtotal) return 0;
        return static_cast<int64_t>(static_cast<uint64_t>(mode_.htotal) * mode_.vtotal * 1000000ull / mode_.clock);
    }

    std::chrono::steady_clock::time_point LastFlipTime() {
        std::lock_guard<std::mutex> lk(mu_);
        return last_flip_tp_;
    }

    uint64_t FlipSeq() {
        std::lock_guard<std::mutex> lk(mu_);
        return flip_seq_;
    }

    // Wait until `target` page flips have completed in total (flip_seq_ >= target).
    bool WaitFlipSeq(uint64_t target, uint64_t timeout_ns) {
        std::unique_lock<std::mutex> lk(mu_);
        return cv_.wait_for(lk, std::chrono::nanoseconds(timeout_ns),
                            [this, target] { return flip_seq_ >= target || stop_.load(); }) &&
               flip_seq_ >= target;
    }

    uint64_t LastFlipUserData() {
        std::lock_guard<std::mutex> lk(mu_);
        return last_user_data_;
    }

    void StartEventThread() {
        stop_.store(false);
        if (evt_thread_.joinable()) return;
        evt_thread_ = std::thread([this] { EventLoop(); });
    }

    void Stop() {
        stop_.store(true);
        cv_.notify_all();
        if (evt_thread_.joinable()) evt_thread_.join();
        if (fd_ >= 0 && mode_blob_) {
            drm_mode_destroy_blob db{};
            db.blob_id = mode_blob_;
            Ioctl(DRM_IOCTL_MODE_DESTROYPROPBLOB, &db);
        }
        mode_blob_ = 0;
        prop_fb_id_ = prop_crtc_id_ = prop_src_x_id_ = prop_src_y_id_ = 0;
        prop_src_w_id_ = prop_src_h_id_ = prop_crtc_x_id_ = prop_crtc_y_id_ = 0;
        prop_crtc_w_id_ = prop_crtc_h_id_ = prop_in_fence_id_ = 0;
        fd_ = -1;
    }

private:
    struct Prop {
        uint32_t id = 0;
        uint64_t value = 0;
    };
    struct Atomic {
        std::vector<uint32_t> objs, counts, props;
        std::vector<uint64_t> values;
        void Add(uint32_t obj, uint32_t prop, uint64_t value) {
            if (objs.empty() || objs.back() != obj) {
                objs.push_back(obj);
                counts.push_back(0);
            }
            counts.back()++;
            props.push_back(prop);
            values.push_back(value);
        }
    };

    static uint32_t RefreshMhz(const drm_mode_modeinfo& m) {
        if (!m.htotal || !m.vtotal) return 0;
        return static_cast<uint32_t>(static_cast<uint64_t>(m.clock) * 1000000ull /
                                     (static_cast<uint64_t>(m.htotal) * m.vtotal));
    }

    bool Ioctl(unsigned long req, void* arg) {
        int r;
        do {
            r = ::ioctl(fd_, req, arg);
        } while (r == -1 && (errno == EINTR || errno == EAGAIN));
        return r == 0;
    }
    bool SetCap(uint64_t cap, uint64_t v) {
        drm_set_client_cap c{cap, v};
        return Ioctl(DRM_IOCTL_SET_CLIENT_CAP, &c);
    }
    bool Fail(const char* what) {
        DpLog("[pico_dp] KMS: %s failed (errno=%d)\n", what, errno);
        return false;
    }
    void CloseHandle(uint32_t handle) {
        drm_gem_close gc{};
        gc.handle = handle;
        Ioctl(DRM_IOCTL_GEM_CLOSE, &gc);
    }

    std::unordered_map<std::string, Prop> GetProps(uint32_t obj, uint32_t type) {
        std::unordered_map<std::string, Prop> out;
        drm_mode_obj_get_properties op{};
        op.obj_id = obj;
        op.obj_type = type;
        if (!Ioctl(DRM_IOCTL_MODE_OBJ_GETPROPERTIES, &op)) return out;
        std::vector<uint32_t> ids(op.count_props);
        std::vector<uint64_t> vals(op.count_props);
        op.props_ptr = reinterpret_cast<uintptr_t>(ids.data());
        op.prop_values_ptr = reinterpret_cast<uintptr_t>(vals.data());
        if (!Ioctl(DRM_IOCTL_MODE_OBJ_GETPROPERTIES, &op)) return out;
        for (uint32_t i = 0; i < op.count_props && i < ids.size(); ++i) {
            drm_mode_get_property gp{};
            gp.prop_id = ids[i];
            if (!Ioctl(DRM_IOCTL_MODE_GETPROPERTY, &gp)) continue;
            out[std::string(gp.name)] = Prop{ids[i], vals[i]};
        }
        return out;
    }

    void AddPlaneProps(Atomic& a, uint32_t fb_id) {
        const uint64_t w = mode_.hdisplay, h = mode_.vdisplay;
        a.Add(plane_id_, prop_fb_id_, fb_id);
        a.Add(plane_id_, prop_crtc_id_, crtc_id_);
        a.Add(plane_id_, prop_src_x_id_, 0);
        a.Add(plane_id_, prop_src_y_id_, 0);
        a.Add(plane_id_, prop_src_w_id_, w << 16);
        a.Add(plane_id_, prop_src_h_id_, h << 16);
        a.Add(plane_id_, prop_crtc_x_id_, 0);
        a.Add(plane_id_, prop_crtc_y_id_, 0);
        a.Add(plane_id_, prop_crtc_w_id_, w);
        a.Add(plane_id_, prop_crtc_h_id_, h);
    }

    bool CommitRaw(const uint32_t* objs, const uint32_t* counts, uint32_t obj_count,
                   const uint32_t* props, const uint64_t* values, uint32_t flags, uint64_t user_data) {
        drm_mode_atomic at{};
        at.flags = flags;
        at.count_objs = obj_count;
        at.objs_ptr = reinterpret_cast<uintptr_t>(objs);
        at.count_props_ptr = reinterpret_cast<uintptr_t>(counts);
        at.props_ptr = reinterpret_cast<uintptr_t>(props);
        at.prop_values_ptr = reinterpret_cast<uintptr_t>(values);
        at.user_data = user_data;
        int r;
        do {
            r = ::ioctl(fd_, DRM_IOCTL_MODE_ATOMIC, &at);
        } while (r == -1 && errno == EINTR);
        return r == 0;
    }

    bool Commit(Atomic& a, uint32_t flags, uint64_t user_data) {
        return CommitRaw(a.objs.data(), a.counts.data(), static_cast<uint32_t>(a.objs.size()),
                         a.props.data(), a.values.data(), flags, user_data);
    }

    void EventLoop() {
        pico_rt::ConfigureRealtimeMediaThread("dp-kms-event");
        alignas(8) char buf[1024];
        while (!stop_.load()) {
            pollfd p{fd_, POLLIN, 0};
            const int pr = ::poll(&p, 1, 100);
            if (pr <= 0 || !(p.revents & POLLIN)) continue;
            const ssize_t n = ::read(fd_, buf, sizeof(buf));
            if (n <= 0) continue;
            ssize_t off = 0;
            while (off + static_cast<ssize_t>(sizeof(drm_event)) <= n) {
                const auto* ev = reinterpret_cast<const drm_event*>(buf + off);
                if (ev->length == 0) break;
                if (ev->type == DRM_EVENT_FLIP_COMPLETE &&
                    ev->length >= sizeof(drm_event_vblank)) {
                    const auto* vb = reinterpret_cast<const drm_event_vblank*>(ev);
                    {
                        std::lock_guard<std::mutex> lk(mu_);
                        flip_pending_ = false;
                        ++flip_seq_;
                        last_flip_tp_ = std::chrono::steady_clock::now();
                        last_user_data_ = vb->user_data;
                    }
                    cv_.notify_all();
                } else if (ev->type == DRM_EVENT_CRTC_SEQUENCE &&
                           ev->length >= sizeof(drm_event_crtc_sequence)) {
                    const auto* cs = reinterpret_cast<const drm_event_crtc_sequence*>(ev);
                    {
                        std::lock_guard<std::mutex> lk(mu_);
                        if (cs->user_data > seq_done_tag_) seq_done_tag_ = cs->user_data;
                    }
                    cv_.notify_all();
                }
                off += ev->length;
            }
        }
    }

    int fd_ = -1;
    uint32_t conn_id_ = 0, crtc_id_ = 0, plane_id_ = 0, mode_blob_ = 0;
    uint32_t prop_fb_id_ = 0, prop_crtc_id_ = 0;
    uint32_t prop_src_x_id_ = 0, prop_src_y_id_ = 0, prop_src_w_id_ = 0, prop_src_h_id_ = 0;
    uint32_t prop_crtc_x_id_ = 0, prop_crtc_y_id_ = 0, prop_crtc_w_id_ = 0, prop_crtc_h_id_ = 0;
    uint32_t prop_in_fence_id_ = 0;
    drm_mode_modeinfo mode_{};
    drm_mode_modeinfo edid_mode_{};
    bool retimed_ = false;
    bool no_mode_ = false;
    std::unordered_map<std::string, Prop> conn_props_, crtc_props_, plane_props_;

    std::mutex mu_;
    std::condition_variable cv_;
    bool flip_pending_ = false;
    uint64_t flip_seq_ = 0;
    uint64_t last_user_data_ = 0;
    std::chrono::steady_clock::time_point last_flip_tp_{};
    std::chrono::steady_clock::time_point synth_last_{};
    uint64_t seq_tag_ = 0;
    uint64_t seq_done_tag_ = 0;
    bool seq_unsupported_ = false;
    uint32_t seq_logged_ = 0;
    std::atomic<bool> stop_{false};
    std::thread evt_thread_;
};

}  // namespace pico_dp
