// Native checks for hand_gestures.h, run by build.sh. Synthetic OpenXR hands: wrist at the
// origin, fingers along -Z, world +Y up.
#include "../hand_gestures.h"

#include <cstdio>
#include <cstdlib>

using namespace hg;

static int checks = 0;
static void check(bool ok, const char* what) {
    ++checks;
    if (!ok) {
        std::fprintf(stderr, "FAILED: %s\n", what);
        std::exit(1);
    }
}

// Palm facing down, fingers straight. `left` mirrors X. `curl` bends the four fingers.
static Joints Hand(bool left = false, double curl = 0) {
    Joints p{};
    const double sx = left ? -1 : 1;
    p[0] = {0, 0, -0.04};  // palm
    p[1] = {0, 0, 0};      // wrist
    const double xs[4] = {-0.03, -0.01, 0.01, 0.03};  // index, middle, ring, little (right hand)
    for (int f = 0; f < 4; ++f) {
        int base = 6 + 5 * f;
        double x = xs[f] * sx;
        p[base] = {x, 0, -0.03};  // metacarpal
        V cur{x, 0, -0.08};
        p[base + 1] = cur;  // proximal
        // Each segment turns `curl` radians further toward the palm (-Y).
        const double seg[3] = {0.04, 0.025, 0.02};
        double angle = 0;
        for (int j = 0; j < 3; ++j) {
            angle += curl;
            cur = cur + V{0, -std::sin(angle), -std::cos(angle)} * seg[j];
            p[base + 2 + j] = cur;
        }
    }
    p[2] = {-0.03 * sx, 0, -0.01};
    p[3] = {-0.05 * sx, 0, -0.03};
    p[4] = {-0.065 * sx, 0, -0.05};
    p[5] = {-0.075 * sx, 0, -0.07};  // thumb tip, well away from the index tip
    return p;
}
static Joints Pinching(bool left = false) {
    Joints p = Hand(left);
    p[kThumbTip] = p[kIndexTip] + V{0, 0.004, 0};
    return p;
}
// Rotate a hand 180 degrees about Z (palm up), around the wrist.
static Joints Flip(Joints p) {
    for (auto& j : p) j = {-j.x, -j.y, j.z};
    return p;
}

static void GeometryTests() {
    std::array<double, 4> curls{};
    check(FingerCurls(Hand(), curls) && curls[0] < 0.01 && curls[3] < 0.01, "straight fingers have no curl");
    check(FingerCurls(Hand(false, 1.1), curls) && curls[0] > 0.28 && curls[3] > 0.28, "bent fingers curl");
    PinchGeometry g, g_pre;
    check(IndexPinchGeometry(Hand(), g) && g.indexDistance > ReleaseDistance && !g.fist, "open hand is not pinching");
    check(FingerCurls(Hand(), curls) && IndexPinchGeometry(Hand(), curls, g_pre) &&
              g_pre.indexDistance == g.indexDistance && g_pre.otherDistance == g.otherDistance &&
              g_pre.fist == g.fist,
          "precomputed curls overload matches IndexPinchGeometry on open hand");
    check(IndexPinchGeometry(Pinching(), g) && g.indexDistance < PressDistance, "thumb on index tip is a pinch");
    check(FingerCurls(Pinching(), curls) && IndexPinchGeometry(Pinching(), curls, g_pre) &&
              g_pre.indexDistance == g.indexDistance && g_pre.otherDistance == g.otherDistance &&
              g_pre.fist == g.fist,
          "precomputed curls overload matches IndexPinchGeometry on pinch");
    check(FingerCurls(Hand(false, 1.1), curls) && IndexPinchGeometry(Hand(false, 1.1), curls, g_pre) && g_pre.fist,
          "precomputed curls overload detects fist");
    Joints broken = Hand();
    broken[kLittleProximal] = broken[kIndexProximal];
    check(!IndexPinchGeometry(broken, g), "degenerate palm width is rejected");
    check(FingerCurls(broken, curls) && !IndexPinchGeometry(broken, curls, g_pre),
          "degenerate palm width is rejected with precomputed curls");

    double dot = 0;
    check(PalmUpDot(Hand(false), false, dot) && dot < -0.9, "right palm down");
    check(PalmUpDot(Flip(Hand(false)), false, dot) && dot > 0.9, "right palm up");
    check(PalmUpDot(Hand(true), true, dot) && dot < -0.9, "left palm down");
    check(PalmUpDot(Flip(Hand(true)), true, dot) && dot > 0.9, "left palm up");
    check(PalmUpDotFromPalmJoint(Q{}, dot) && dot < -0.99, "palm joint with +Y (back of hand) up: palm down");
    check(PalmUpDotFromPalmJoint(Q{0, 0, 0, 1}, dot) && dot > 0.99, "palm joint turned over: palm up");
}

static void PinchTests() {
    PinchGeometry open, pinch;
    IndexPinchGeometry(Hand(), open);
    IndexPinchGeometry(Pinching(), pinch);
    IndexPinch p;
    p.Update(pinch, 0, true, 0, false, RelaxedIndex);
    check(!p.held, "a pinch already closed when tracking starts does not click");
    p.Update(open, 10, true, 0, false, RelaxedIndex);
    p.Update(open, 90, true, 0, false, RelaxedIndex);
    p.Update(pinch, 100, true, 0, false, RelaxedIndex);
    check(p.held, "open then pinch clicks");
    p.Update(open, 110, true, 0, false, RelaxedIndex);
    check(p.held, "a brief opening does not release yet");
    p.Update(open, 190, true, 0, false, RelaxedIndex);
    check(!p.held, "opening for 70 ms releases");

    // Dashboard: strict rule, 1 s hold, 70 ms pulse.
    IndexPinch d;
    d.Update(open, 0, true, 1000, true, StrictIndex);
    d.Update(open, 80, true, 1000, true, StrictIndex);
    bool pulse = d.Update(pinch, 100, true, 1000, true, StrictIndex);
    check(!pulse && d.pressing, "hold starts");
    pulse = d.Update(pinch, 1050, true, 1000, true, StrictIndex);
    check(!pulse, "no pulse before 1 s");
    pulse = d.Update(pinch, 1100, true, 1000, true, StrictIndex);
    check(pulse, "pulse after 1 s");
    check(!d.Update(pinch, 1200, true, 1000, true, StrictIndex), "pulse lasts 70 ms");

    PalmUpGate gate;
    check(!gate.Update(std::cos(60 * 3.14159265358979 / 180), true), "60 degrees from up is outside 55");
    check(gate.Update(std::cos(50 * 3.14159265358979 / 180), true), "50 degrees is inside");
    check(gate.Update(std::cos(60 * 3.14159265358979 / 180), true), "once admitted, 60 degrees stays (buffer)");
    check(!gate.Update(0.9, false), "invalid tracking closes the gate");

    FourFingerGrip grip;
    std::array<double, 4> curls{};
    FingerCurls(Hand(false, 1.1), curls);
    check(grip.Update(curls, 0), "fist grips immediately");
    FingerCurls(Hand(), curls);
    check(grip.Update(curls, 10), "opening waits 30 ms");
    check(!grip.Update(curls, 45), "then releases");
}

static void StabilizerTests() {
    ClickStabilizer s;
    for (uint64_t t = 0; t <= 200; t += 10) {
        // The ray tilts 0.1 degree per ms of pinching after t=100.
        double deg = t > 100 ? (t - 100) * 0.03 : 0;
        double h = deg * 3.14159265358979 / 360;
        s.Record({{0, 0, 0}, {std::cos(h), std::sin(h), 0, 0}}, t);
    }
    s.onsetTime = 100;
    check(s.Press(200), "press anchors");
    check(s.lastAnchorAgeMs == 100, "anchor is the onset pose");
    double h = 3.0 * 3.14159265358979 / 360;
    Pose live{{0, 0, 0}, {std::cos(h), std::sin(h), 0, 0}};
    Pose out = s.Apply(live, 210);
    check(AngleDegrees(out.rot, Q{}) < 1e-6, "ray held at the onset pose during a tap");
    s.Release(250);
    out = s.Apply(live, 400);
    check(AngleDegrees(out.rot, live.rot) < 1e-6 || s.Active(), "returns to live after the tap");
    out = s.Apply(live, 1000);
    check(!s.Active() && AngleDegrees(out.rot, live.rot) < 1e-6, "back to the live ray");

    ClickStabilizer drag;
    for (uint64_t t = 0; t <= 100; t += 10) drag.Record({{0, 0, 0}, {}}, t);
    drag.onsetTime = 90;
    drag.Press(100);
    Pose moved{{0.1, 0, 0}, {}};
    drag.Apply(moved, 110);
    out = drag.Apply(moved, 200);
    check(!drag.Active() && out.pos.x == 0.1, "clear movement breaks out (a drag follows the hand)");
}

static void FilterTests() {
    PoseFilter f;
    FilteredPose first = f.Update({{0.2, 1, 0}, {}}, 1000);
    check(first.pose.pos.x == 0.2 && Length(first.velocity) == 0, "seeds at the first pose without velocity");
    FilteredPose step = f.Update({{0.3, 1, 0}, {}}, 1011);
    check(step.pose.pos.x > 0.2 && step.pose.pos.x < 0.3, "a step is smoothed");
    check(step.velocity.x > 0, "velocity follows the filtered motion");
    check(f.Update({{0.3, 1, 0}, {}}, 1011).pose.pos.x == step.pose.pos.x, "same tick is not filtered twice");
    FilteredPose gap = f.Update({{2, 1, 0}, {}}, 1300);
    check(gap.pose.pos.x == 2, "a tracking gap restarts at the new pose");
    Pose nan{{std::nan(""), 0, 0}, {}};
    f.Update(nan, 1310);
    check(f.Update({{0.5, 1, 0}, {}}, 1320).pose.pos.x == 0.5, "recovers after a malformed sample");

    // Jitter is reduced while the hand is still; a fast move is followed closely.
    PoseFilter still;
    double raw_spread = 0, out_spread = 0;
    for (int i = 0; i < 200; ++i) {
        double noise = (i % 2 ? 1 : -1) * 0.002;
        auto o = still.Update({{noise, 1, 0}, {}}, 2000 + uint64_t(i) * 11);
        if (i > 20) {
            raw_spread = std::max(raw_spread, std::fabs(noise));
            out_spread = std::max(out_spread, std::fabs(o.pose.pos.x));
        }
    }
    check(out_spread < raw_spread * 0.5, "still-hand jitter at least halved");
    PoseFilter fast;
    double lag = 0;
    for (int i = 0; i < 60; ++i) {
        double x = i * 0.011 * 1.0;  // 1 m/s
        auto o = fast.Update({{x, 1, 0}, {}}, 5000 + uint64_t(i) * 11);
        lag = x - o.pose.pos.x;
    }
    check(lag < 0.02, "1 m/s motion lags less than 2 cm");
}

// Live hand data switches the driver to hands; a short tracking dropout keeps them active so the
// controller does not come back for a single frame, and a real hand exit releases them.
static void HandPriorityTests() {
    HandPriority hp;
    check(!hp.Update(false, 1000), "hands start inactive");
    check(hp.Update(true, 1000), "live hand data activates hands");
    check(hp.Update(false, 1100), "a 100 ms dropout keeps hands active");
    check(hp.Update(false, 1300), "the hold still covers a 300 ms dropout");
    check(!hp.Update(false, 1301), "hands release after the hold expires");
    check(hp.Update(true, 1400), "hands can activate again");
    hp.Reset();
    check(!hp.Update(false, 1500), "Reset clears the hold");
    check(hp.Update(true, 1600) && hp.Update(false, 1601), "a fresh hold starts on new data");
}

int main() {
    GeometryTests();
    PinchTests();
    StabilizerTests();
    FilterTests();
    HandPriorityTests();
    std::printf("hand_gestures: %d checks passed\n", checks);
    return 0;
}
