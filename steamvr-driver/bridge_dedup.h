#pragma once

#include <cstdint>
#include <cstring>
#include <type_traits>

namespace pico_bridge {

inline bool BitEq(float a, float b) {
    return std::memcmp(&a, &b, sizeof(float)) == 0;
}

struct ControllerInputDelta {
    bool buttons = false;
    bool trig = false;
    bool grip = false;
    bool joy_x = false;
    bool joy_y = false;
    bool skeleton = false;
};

class ControllerInputDedup {
public:
    ControllerInputDelta Update(uint32_t btns, float jx, float jy, float trig, float grip, bool thumb_t) {
        ControllerInputDelta d{};
        if (!has_input_) {
            has_input_ = true;
            has_skel_ = true;
            btns_ = btns;
            jx_ = jx;
            jy_ = jy;
            trig_ = trig;
            grip_ = grip;
            skel_trig_ = trig;
            skel_grip_ = grip;
            skel_thumb_ = thumb_t;
            return {true, true, true, true, true, true};
        }
        if (btns != btns_) {
            btns_ = btns;
            d.buttons = true;
        }
        if (!BitEq(trig, trig_)) {
            trig_ = trig;
            d.trig = true;
        }
        if (!BitEq(grip, grip_)) {
            grip_ = grip;
            d.grip = true;
        }
        if (!BitEq(jx, jx_)) {
            jx_ = jx;
            d.joy_x = true;
        }
        if (!BitEq(jy, jy_)) {
            jy_ = jy;
            d.joy_y = true;
        }
        if (!has_skel_ || !BitEq(trig, skel_trig_) || !BitEq(grip, skel_grip_) || thumb_t != skel_thumb_) {
            has_skel_ = true;
            skel_trig_ = trig;
            skel_grip_ = grip;
            skel_thumb_ = thumb_t;
            d.skeleton = true;
        }
        return d;
    }

    void Reset() {
        has_input_ = false;
        has_skel_ = false;
    }

private:
    bool has_input_ = false;
    uint32_t btns_ = 0;
    float jx_ = 0.0f;
    float jy_ = 0.0f;
    float trig_ = 0.0f;
    float grip_ = 0.0f;
    bool has_skel_ = false;
    float skel_trig_ = 0.0f;
    float skel_grip_ = 0.0f;
    bool skel_thumb_ = false;
};

class EyeTrackingDedup {
public:
    bool ShouldEmit(bool valid, const float target[3]) {
        if (has_last_ && valid == last_valid_ &&
            (!valid || (BitEq(target[0], last_target_[0]) &&
                        BitEq(target[1], last_target_[1]) &&
                        BitEq(target[2], last_target_[2])))) {
            return false;
        }
        has_last_ = true;
        last_valid_ = valid;
        last_target_[0] = target[0];
        last_target_[1] = target[1];
        last_target_[2] = target[2];
        return true;
    }

    void Reset() {
        has_last_ = false;
    }

private:
    bool has_last_ = false;
    bool last_valid_ = false;
    float last_target_[3]{0.0f, 0.0f, -1.0f};
};

template <typename T>
class BodyTrackerDedup {
    static_assert(std::is_trivially_copyable_v<T>);

public:
    bool ShouldEmit(bool active, const T& data) {
        if (!active && !was_connected_) {
            return false;
        }
        if (active && was_connected_ && std::memcmp(&data, &last_, sizeof(T)) == 0) {
            return false;
        }
        was_connected_ = active;
        last_ = data;
        return true;
    }

    bool WasConnected() const { return was_connected_; }

    void Reset() {
        was_connected_ = false;
        last_ = {};
    }

private:
    bool was_connected_ = false;
    T last_{};
};

struct HandInputDelta {
    bool idx_val = false;
    bool idx_click = false;
    bool trig_touch = false;
    bool mid_val = false;
    bool mid_click = false;
    bool rng_val = false;
    bool rng_click = false;
    bool pnk_val = false;
    bool pnk_click = false;
    bool grp_val = false;
    bool grp_click = false;
    bool idx_point = false;
};

class HandInputDedup {
public:
    HandInputDelta Update(float idx_v, bool idx_c, bool trig_touch,
                          float mid_v, bool mid_c,
                          float rng_v, bool rng_c,
                          float pnk_v, bool pnk_c,
                          float grp_v, bool grp_c,
                          bool idx_point) {
        if (!has_input_) {
            has_input_ = true;
            idx_v_ = idx_v;
            idx_c_ = idx_c;
            trig_touch_ = trig_touch;
            mid_v_ = mid_v;
            mid_c_ = mid_c;
            rng_v_ = rng_v;
            rng_c_ = rng_c;
            pnk_v_ = pnk_v;
            pnk_c_ = pnk_c;
            grp_v_ = grp_v;
            grp_c_ = grp_c;
            idx_point_ = idx_point;
            return {true, true, true, true, true, true, true, true, true, true, true, true};
        }
        HandInputDelta d{};
        if (!BitEq(idx_v, idx_v_)) { idx_v_ = idx_v; d.idx_val = true; }
        if (idx_c != idx_c_) { idx_c_ = idx_c; d.idx_click = true; }
        if (trig_touch != trig_touch_) { trig_touch_ = trig_touch; d.trig_touch = true; }
        if (!BitEq(mid_v, mid_v_)) { mid_v_ = mid_v; d.mid_val = true; }
        if (mid_c != mid_c_) { mid_c_ = mid_c; d.mid_click = true; }
        if (!BitEq(rng_v, rng_v_)) { rng_v_ = rng_v; d.rng_val = true; }
        if (rng_c != rng_c_) { rng_c_ = rng_c; d.rng_click = true; }
        if (!BitEq(pnk_v, pnk_v_)) { pnk_v_ = pnk_v; d.pnk_val = true; }
        if (pnk_c != pnk_c_) { pnk_c_ = pnk_c; d.pnk_click = true; }
        if (!BitEq(grp_v, grp_v_)) { grp_v_ = grp_v; d.grp_val = true; }
        if (grp_c != grp_c_) { grp_c_ = grp_c; d.grp_click = true; }
        if (idx_point != idx_point_) { idx_point_ = idx_point; d.idx_point = true; }
        return d;
    }

    void Reset() { has_input_ = false; }

private:
    bool has_input_ = false;
    float idx_v_ = 0.0f;
    float mid_v_ = 0.0f;
    float rng_v_ = 0.0f;
    float pnk_v_ = 0.0f;
    float grp_v_ = 0.0f;
    bool idx_c_ = false;
    bool trig_touch_ = false;
    bool mid_c_ = false;
    bool rng_c_ = false;
    bool pnk_c_ = false;
    bool grp_c_ = false;
    bool idx_point_ = false;
};

struct BridgeStateSnapshot {
    int64_t timestamp_ns = 0;
    uint32_t dp_mode = 0;
    uint32_t dp_rotation = 0;
    uint32_t enc_codec = 0;
    uint32_t enc_bitrate_kbps = 0;
    uint32_t fps = 0;
    uint32_t enc_force_idr_seq = 0;
    uint32_t enc_aadt_mode = 0;
    uint32_t valid_hmd_quat = 0;
    float left_fov[4]{};
    float right_fov[4]{};
    float left_gaze[2]{};
    float right_gaze[2]{};
    float hmd_rot[4]{};
    float hmd_pos[3]{};
    float hmd_ang_vel[3]{};
};
static_assert(sizeof(BridgeStateSnapshot) == 128, "BridgeStateSnapshot must have no padding bytes");

class BridgeStateDedup {
public:
    bool ShouldEmit(const BridgeStateSnapshot& snap) {
        if (has_last_ && std::memcmp(&snap, &last_, sizeof(snap)) == 0) {
            return false;
        }
        has_last_ = true;
        last_ = snap;
        return true;
    }

    void Reset() {
        has_last_ = false;
        last_ = {};
    }

private:
    bool has_last_ = false;
    BridgeStateSnapshot last_{};
};

} // namespace pico_bridge
