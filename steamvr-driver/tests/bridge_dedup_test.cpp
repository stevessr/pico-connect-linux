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

} // namespace

int main() {
    TestControllerInputDedup();
    TestEyeTrackingDedup();
    TestBodyTrackerDedup();
    std::printf("bridge_dedup: all checks passed\n");
    return 0;
}
