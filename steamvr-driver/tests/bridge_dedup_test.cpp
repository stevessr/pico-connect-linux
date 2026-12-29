#include "../bridge_dedup.h"

#include <cassert>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <limits>

namespace {

struct FakeTracker {
    uint32_t active;
    uint32_t joint_type;
    float pos[3];
    float rot[4];
    float lin_vel[3];
    float ang_vel[3];
    uint32_t pad;
};

void TestControllerInputDedup() {
    pico_bridge::ControllerInputDedup d;
    auto r = d.Update(0, 0.0f, 0.0f, 0.0f, 0.0f, false);
    assert(r.buttons && r.trig && r.grip && r.joy_x && r.joy_y && r.skeleton);

    r = d.Update(0, 0.0f, 0.0f, 0.0f, 0.0f, false);
    assert(!r.buttons && !r.trig && !r.grip && !r.joy_x && !r.joy_y && !r.skeleton);

    // Buttons only do not disturb axes or skeleton unless thumb_t changes.
    r = d.Update(1u, 0.0f, 0.0f, 0.0f, 0.0f, false);
    assert(r.buttons && !r.trig && !r.grip && !r.joy_x && !r.joy_y && !r.skeleton);

    // Thumb touch triggers skeleton update without disturbing scalar axes.
    r = d.Update(1u, 0.0f, 0.0f, 0.0f, 0.0f, true);
    assert(!r.buttons && !r.trig && !r.grip && !r.joy_x && !r.joy_y && r.skeleton);

    // Individual joystick axes stay isolated and do not trigger skeleton.
    r = d.Update(1u, 0.5f, 0.0f, 0.0f, 0.0f, true);
    assert(!r.buttons && !r.trig && !r.grip && r.joy_x && !r.joy_y && !r.skeleton);

    r = d.Update(1u, 0.5f, -0.25f, 0.0f, 0.0f, true);
    assert(!r.buttons && !r.trig && !r.grip && !r.joy_x && r.joy_y && !r.skeleton);

    // Trigger and grip trigger their own scalar plus skeleton.
    r = d.Update(1u, 0.5f, -0.25f, 0.75f, 0.0f, true);
    assert(!r.buttons && r.trig && !r.grip && !r.joy_x && !r.joy_y && r.skeleton);

    r = d.Update(1u, 0.5f, -0.25f, 0.75f, 0.4f, true);
    assert(!r.buttons && !r.trig && r.grip && !r.joy_x && !r.joy_y && r.skeleton);

    // NaN stays bit-equal so it never re-emits forever.
    const float qnan = std::numeric_limits<float>::quiet_NaN();
    r = d.Update(1u, qnan, -0.25f, 0.75f, 0.4f, true);
    assert(r.joy_x && !r.joy_y && !r.trig && !r.grip && !r.buttons && !r.skeleton);
    r = d.Update(1u, qnan, -0.25f, 0.75f, 0.4f, true);
    assert(!r.joy_x && !r.joy_y && !r.trig && !r.grip && !r.buttons && !r.skeleton);

    // Disconnect reset forces full re-emit on reconnect.
    d.Reset();
    r = d.Update(1u, qnan, -0.25f, 0.75f, 0.4f, true);
    assert(r.buttons && r.trig && r.grip && r.joy_x && r.joy_y && r.skeleton);
}

void TestEyeTrackingDedup() {
    pico_bridge::EyeTrackingDedup eye;
    const float forward[3]{0.0f, 0.0f, -1.0f};
    const float right[3]{0.25f, 0.0f, -0.9682f};
    const float up[3]{0.0f, 0.25f, -0.9682f};

    assert(eye.ShouldEmit(false, forward));
    assert(!eye.ShouldEmit(false, forward));
    assert(!eye.ShouldEmit(false, right));

    assert(eye.ShouldEmit(true, right));
    assert(!eye.ShouldEmit(true, right));
    assert(eye.ShouldEmit(true, up));
    assert(!eye.ShouldEmit(true, up));

    assert(eye.ShouldEmit(false, forward));
    assert(!eye.ShouldEmit(false, forward));

    eye.Reset();
    assert(eye.ShouldEmit(false, forward));
    eye.Reset();
    assert(eye.ShouldEmit(true, right));
}

void TestBodyTrackerDedup() {
    pico_bridge::BodyTrackerDedup<FakeTracker> bt;
    FakeTracker t{};
    assert(!bt.WasConnected());
    assert(!bt.ShouldEmit(false, t));

    t.active = 1;
    t.pos[0] = 0.5f;
    t.rot[3] = 1.0f;
    assert(bt.ShouldEmit(true, t));
    assert(bt.WasConnected());
    assert(!bt.ShouldEmit(true, t));

    t.pos[1] = 1.1f;
    assert(bt.ShouldEmit(true, t));
    assert(!bt.ShouldEmit(true, t));

    t.lin_vel[2] = -0.3f;
    assert(bt.ShouldEmit(true, t));
    assert(!bt.ShouldEmit(true, t));

    t.active = 0;
    assert(bt.ShouldEmit(false, t));
    assert(!bt.WasConnected());
    assert(!bt.ShouldEmit(false, t));

    t.active = 1;
    assert(bt.ShouldEmit(true, t));
    bt.Reset();
    assert(!bt.WasConnected());
    assert(bt.ShouldEmit(true, t));
}

void TestHandInputDedup() {
    pico_bridge::HandInputDedup h;
    auto d = h.Update(0.0f, false, false, 0.0f, false, 0.0f, false, 0.0f, false, 0.0f, false, false);
    assert(d.idx_val && d.idx_click && d.trig_touch && d.mid_val && d.mid_click &&
           d.rng_val && d.rng_click && d.pnk_val && d.pnk_click && d.grp_val && d.grp_click && d.idx_point);

    d = h.Update(0.0f, false, false, 0.0f, false, 0.0f, false, 0.0f, false, 0.0f, false, false);
    assert(!d.idx_val && !d.idx_click && !d.trig_touch && !d.mid_val && !d.mid_click &&
           !d.rng_val && !d.rng_click && !d.pnk_val && !d.pnk_click && !d.grp_val && !d.grp_click && !d.idx_point);

    d = h.Update(0.4f, false, true, 0.0f, false, 0.0f, false, 0.0f, false, 0.0f, false, true);
    assert(d.idx_val && !d.idx_click && d.trig_touch && !d.mid_val && !d.mid_click &&
           !d.rng_val && !d.rng_click && !d.pnk_val && !d.pnk_click && !d.grp_val && !d.grp_click && d.idx_point);

    d = h.Update(0.4f, true, true, 0.7f, true, 0.8f, true, 0.9f, true, 1.0f, true, false);
    assert(!d.idx_val && d.idx_click && !d.trig_touch && d.mid_val && d.mid_click &&
           d.rng_val && d.rng_click && d.pnk_val && d.pnk_click && d.grp_val && d.grp_click && d.idx_point);

    // NaN stays bit-equal and does not re-emit every tick.
    const float qnan = std::numeric_limits<float>::quiet_NaN();
    d = h.Update(qnan, true, true, 0.7f, true, 0.8f, true, 0.9f, true, 1.0f, true, false);
    assert(d.idx_val && !d.idx_click && !d.grp_val);
    d = h.Update(qnan, true, true, 0.7f, true, 0.8f, true, 0.9f, true, 1.0f, true, false);
    assert(!d.idx_val && !d.idx_click && !d.grp_val);

    h.Reset();
    d = h.Update(qnan, true, true, 0.7f, true, 0.8f, true, 0.9f, true, 1.0f, true, false);
    assert(d.idx_val && d.idx_click && d.trig_touch && d.mid_val && d.mid_click &&
           d.rng_val && d.rng_click && d.pnk_val && d.pnk_click && d.grp_val && d.grp_click && d.idx_point);
}

void TestBridgeStateDedup() {
    pico_bridge::BridgeStateDedup bd;
    pico_bridge::BridgeStateSnapshot s{};
    s.timestamp_ns = 1000;
    s.enc_codec = 2;
    s.enc_bitrate_kbps = 100000;
    s.fps = 90;
    s.valid_hmd_quat = 1;
    s.hmd_rot[3] = 1.0f;
    s.left_gaze[0] = s.left_gaze[1] = 0.5f;
    s.right_gaze[0] = s.right_gaze[1] = 0.5f;

    assert(bd.ShouldEmit(s));
    assert(!bd.ShouldEmit(s));

    s.timestamp_ns = 2000;
    assert(bd.ShouldEmit(s));
    assert(!bd.ShouldEmit(s));

    s.enc_force_idr_seq = 1;
    assert(bd.ShouldEmit(s));
    assert(!bd.ShouldEmit(s));

    s.left_gaze[0] = 0.55f;
    assert(bd.ShouldEmit(s));
    assert(!bd.ShouldEmit(s));

    s.hmd_pos[1] = 1.65f;
    assert(bd.ShouldEmit(s));
    assert(!bd.ShouldEmit(s));

    s.enc_aadt_mode = 1;
    assert(bd.ShouldEmit(s));
    assert(!bd.ShouldEmit(s));

    const float qnan = std::numeric_limits<float>::quiet_NaN();
    s.hmd_ang_vel[0] = qnan;
    assert(bd.ShouldEmit(s));
    assert(!bd.ShouldEmit(s));

    bd.Reset();
    assert(bd.ShouldEmit(s));
}

} // namespace

int main() {
    TestControllerInputDedup();
    TestEyeTrackingDedup();
    TestBodyTrackerDedup();
    TestHandInputDedup();
    TestBridgeStateDedup();
    std::printf("bridge_dedup: all checks passed\n");
    return 0;
}
