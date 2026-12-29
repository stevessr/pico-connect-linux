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

} // namespace pico_bridge
