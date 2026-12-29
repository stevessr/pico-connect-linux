// Bare-hand gestures, pinch click stabilisation and whole-hand One Euro smoothing.
//
// Ported from PICO Enhancements (https://github.com/doxtor6/pico-connect-enhancements,
// hand/gesture_math.h, palm_gesture.h, click_stabilizer.h, hand_pose_filter.h), MIT License,
// Copyright (c) 2026 PICO Enhancements contributors. Thresholds and timings are theirs.
//
// Differences from the original: it read positions back out of PICO's 31-bone OpenVR skeleton
// inside a proxy of PICO's Windows driver; here the input is the 26 OpenXR hand joints in driver
// world space (the joint numbering matches the OpenVR bones 0..25), poses are plain
// position/quaternion pairs, and the palm normal comes from the joint positions.
//
// The original code's license:
//
//   MIT License
//
//   Copyright (c) 2026 PICO Enhancements contributors
//
//   Permission is hereby granted, free of charge, to any person obtaining a copy
//   of this software and associated documentation files (the "Software"), to deal
//   in the Software without restriction, including without limitation the rights
//   to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
//   copies of the Software, and to permit persons to whom the Software is
//   furnished to do so, subject to the following conditions:
//
//   The above copyright notice and this permission notice shall be included in all
//   copies or substantial portions of the Software.
//
//   THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
//   IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
//   FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
//   AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
//   LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
//   OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
//   SOFTWARE.
#pragma once

#include <algorithm>
#include <array>
#include <cmath>
#include <cstdint>
#include <deque>

namespace hg {

// ---- Small vector / quaternion helpers (double precision, quaternion as w, x, y, z) ----------
struct V {
    double x = 0, y = 0, z = 0;
};
inline V operator+(V a, V b) { return {a.x + b.x, a.y + b.y, a.z + b.z}; }
inline V operator-(V a, V b) { return {a.x - b.x, a.y - b.y, a.z - b.z}; }
inline V operator*(V a, double s) { return {a.x * s, a.y * s, a.z * s}; }
inline V Cross(V a, V b) { return {a.y * b.z - a.z * b.y, a.z * b.x - a.x * b.z, a.x * b.y - a.y * b.x}; }
inline double Length(V a) { return std::sqrt(a.x * a.x + a.y * a.y + a.z * a.z); }
inline bool Finite(V a) { return std::isfinite(a.x) && std::isfinite(a.y) && std::isfinite(a.z); }

struct Q {
    double w = 1, x = 0, y = 0, z = 0;
};
inline double Dot(Q a, Q b) { return a.w * b.w + a.x * b.x + a.y * b.y + a.z * b.z; }
inline Q Unit(Q q) {
    double n = std::sqrt(Dot(q, q));
    if (!std::isfinite(n) || n < 1e-9) return {};
    return {q.w / n, q.x / n, q.y / n, q.z / n};
}
inline bool Usable(Q q) {
    double n = Dot(q, q);
    return std::isfinite(n) && n > .25 && n < 4;
}
inline Q Conjugate(Q q) { return {q.w, -q.x, -q.y, -q.z}; }
inline Q Product(Q a, Q b) {
    return {a.w * b.w - a.x * b.x - a.y * b.y - a.z * b.z, a.w * b.x + a.x * b.w + a.y * b.z - a.z * b.y,
            a.w * b.y - a.x * b.z + a.y * b.w + a.z * b.x, a.w * b.z + a.x * b.y - a.y * b.x + a.z * b.w};
}
inline V Rotate(Q q, V v) {
    V u{q.x, q.y, q.z};
    V t = Cross(u, v) * 2;
    return v + t * q.w + Cross(u, t);
}
inline Q Slerp(Q a, Q b, double t) {
    double d = Dot(a, b);
    if (d < 0) {
        b = {-b.w, -b.x, -b.y, -b.z};
        d = -d;
    }
    d = std::clamp(d, 0.0, 1.0);
    double wa = 1 - t, wb = t;
    if (d < .9995) {
        double th = std::acos(d), s = std::sin(th);
        wa = std::sin((1 - t) * th) / s;
        wb = std::sin(t * th) / s;
    }
    return Unit({wa * a.w + wb * b.w, wa * a.x + wb * b.x, wa * a.y + wb * b.y, wa * a.z + wb * b.z});
}
inline double AngleDegrees(Q a, Q b) {
    double d = std::min(1.0, std::fabs(Dot(a, b)) / std::sqrt(Dot(a, a) * Dot(b, b)));
    return 2 * std::acos(d) * 180 / 3.14159265358979323846;
}

struct Pose {
    V pos;
    Q rot;
};
inline bool Usable(const Pose& p) { return Finite(p.pos) && Usable(p.rot); }

// ---- Hand geometry from OpenXR joints ---------------------------------------------------------
// XR_EXT_hand_tracking joint indices (identical to OpenVR HandSkeletonBone 0..25).
constexpr int kWrist = 1, kThumbTip = 5, kIndexProximal = 7, kIndexTip = 10, kLittleProximal = 22;
using Joints = std::array<V, 26>;

// Curl of index, middle, ring and little: 1 - (proximal-to-tip chord / joint chain length).
// Independent of hand size, handedness and where the hand is in the room.
inline bool FingerCurls(const Joints& p, std::array<double, 4>& curls) {
    for (int f = 0; f < 4; ++f) {
        int proximal = 7 + 5 * f;
        double chain = 0;
        for (int j = 0; j < 3; ++j) chain += Length(p[proximal + j + 1] - p[proximal + j]);
        if (!std::isfinite(chain) || chain < 0.015 || chain > 0.25) return false;
        double chord = Length(p[proximal + 3] - p[proximal]);
        curls[f] = std::clamp(1 - chord / chain, 0.0, 1.0);
    }
    return true;
}

struct PinchGeometry {
    double indexDistance = 1, otherDistance = 0;  // thumb tip to finger tips, in palm widths
    bool fist = false;
};
inline bool IndexPinchGeometry(const Joints& p, const std::array<double, 4>& curls, PinchGeometry& out) {
    // Proximal index-to-little width gives a stable scale independent of palm orientation.
    double width = Length(p[kIndexProximal] - p[kLittleProximal]);
    if (!std::isfinite(width) || width < 0.025 || width > 0.18) return false;
    out.indexDistance = Length(p[kThumbTip] - p[kIndexTip]) / width;
    out.otherDistance =
        std::min({Length(p[kThumbTip] - p[15]), Length(p[kThumbTip] - p[20]), Length(p[kThumbTip] - p[25])}) / width;
    out.fist = *std::min_element(curls.begin(), curls.end()) >= 0.28;
    return std::isfinite(out.indexDistance) && std::isfinite(out.otherDistance);
}
inline bool IndexPinchGeometry(const Joints& p, PinchGeometry& out) {
    std::array<double, 4> curls{};
    if (!FingerCurls(p, curls)) return false;
    return IndexPinchGeometry(p, curls, out);
}

// Upward component (world +Y) of the unit vector leaving the palm, from the palm joint's
// orientation: OpenXR gives every joint +Y out of the back of the hand, for both hands.
inline bool PalmUpDotFromPalmJoint(Q palm, double& dotUp) {
    if (!Usable(palm)) return false;
    dotUp = std::clamp(-Rotate(Unit(palm), V{0, 1, 0}).y, -1.0, 1.0);
    return std::isfinite(dotUp);
}

// The same from joint positions (fallback): for OpenXR joints,
// cross(index proximal - wrist, little proximal - wrist) leaves the palm of a right hand and
// the back of a left hand.
inline bool PalmUpDot(const Joints& p, bool left, double& dotUp) {
    V n = Cross(p[kIndexProximal] - p[kWrist], p[kLittleProximal] - p[kWrist]);
    double len = Length(n);
    if (!std::isfinite(len) || len < 1e-5) return false;
    dotUp = std::clamp((left ? -n.y : n.y) / len, -1.0, 1.0);
    return std::isfinite(dotUp);
}

// ---- Gesture state machines ---------------------------------------------------------------
struct FourFingerGrip {
    bool down = false, pending = false;
    uint64_t since = 0;
    void Reset() { down = pending = false; since = 0; }
    bool Update(const std::array<double, 4>& curls, uint64_t now, bool includeIndex = true) {
        // Index (optional), middle, ring and little must all curl. Thumb is excluded.
        double least = *std::min_element(curls.begin() + (includeIndex ? 0 : 1), curls.end());
        bool next = down ? least > 0.18 : least >= 0.28;
        if (next == down) {
            pending = false;
            return down;
        }
        if (!pending) {
            pending = true;
            since = now;
        }
        if (now - since >= (next ? 0u : 30u)) {
            down = next;
            pending = false;
        }
        return down;
    }
};

// Which finger counts as "the" pinching finger.
//  Strict (Dashboard, a deliberate hold where a false trigger is costly): the index must be
//    clearly closest to the thumb; any near tie blocks or cancels.
//  Relaxed (trigger, used for every click and drag): in a natural pinch the middle fingertip is
//    often as close as the index, so a near tie still counts and only a clearly different finger
//    blocks or cancels.
struct FingerRule {
    double pressTolerance, cancelMargin;
};
constexpr FingerRule StrictIndex{-.03, -.03};
constexpr FingerRule RelaxedIndex{.05, .08};
constexpr double PressDistance = .25, ReleaseDistance = .40;
constexpr double HoldDistance = .32;  // a started timed hold continues up to this distance
constexpr uint64_t HoldGapMs = 150;   // tracking wobbles shorter than this do not restart a hold

struct IndexPinch {
    bool armed = false, held = false, pressing = false, releasing = false;
    uint64_t pressSince = 0, releaseSince = 0, pulseUntil = 0, lapseSince = 0;
    void Reset() {
        armed = held = pressing = releasing = false;
        pulseUntil = lapseSince = 0;
    }
    // Returns true during the 70 ms pulse after a completed press (timed holds); `held` is the
    // level state used for clicks and drags.
    bool Update(const PinchGeometry& g, uint64_t now, bool valid, uint64_t activationHoldMs, bool rejectFist,
                FingerRule rule) {
        if (!valid || !std::isfinite(g.indexDistance) || !std::isfinite(g.otherDistance)) {
            Reset();
            return false;
        }
        bool blockedFist = rejectFist && g.fist;
        if (blockedFist) held = false;
        if (g.indexDistance >= ReleaseDistance) {
            pressing = false;
            lapseSince = 0;
            if (!releasing) {
                releasing = true;
                releaseSince = now;
            }
            if (now - releaseSince >= 70) {
                armed = true;
                held = false;
            }
        } else {
            releasing = false;
            bool indexLeads = g.indexDistance < g.otherDistance + rule.pressTolerance;
            if (blockedFist || g.otherDistance + rule.cancelMargin < g.indexDistance) held = false;
            bool start = g.indexDistance <= PressDistance && indexLeads && !blockedFist;
            bool keep = pressing && g.indexDistance <= std::max(PressDistance, HoldDistance) && indexLeads &&
                        !blockedFist;
            if (armed && !held && (start || keep)) {
                if (!pressing) {
                    pressing = true;
                    pressSince = now;
                }
                lapseSince = 0;
                if (now - pressSince >= activationHoldMs) {
                    pulseUntil = now + 70;
                    held = true;
                    armed = false;
                    pressing = false;
                }
            } else if (pressing && armed && !held && activationHoldMs > 0) {
                if (!lapseSince) lapseSince = now;
                if (now - lapseSince >= HoldGapMs) {
                    pressing = false;
                    lapseSince = 0;
                }
            } else {
                pressing = false;
                lapseSince = 0;
            }
        }
        return now < pulseUntil;
    }
};

struct PalmUpGate {
    bool up = false;
    void Reset() { up = false; }
    bool Update(double dotUp, bool valid, double maxAngle = 55) {
        if (!valid || !std::isfinite(dotUp)) {
            Reset();
            return false;
        }
        maxAngle = std::clamp(maxAngle, 15.0, 75.0);
        // Once admitted, a 10-degree buffer keeps boundary noise from interrupting the gesture.
        double limit = std::cos((maxAngle + (up ? 10 : 0)) * 3.14159265358979323846 / 180);
        up = dotUp >= limit;
        return up;
    }
};

// ---- Pinch click stabilisation ------------------------------------------------------------
// Closing thumb and index moves the hand (and its ray) a few degrees, so a tap lands beside the
// target. On press the ray is anchored to where it was when the fingers started closing, held
// through a normal tap (its release drifts too) and then blended back. Clearly intentional
// movement (a drag or re-aim) breaks out at once, so it never acts as a fixed-time lock.
namespace clickstab {
constexpr uint64_t HistoryMs = 260;       // pose history kept for onset lookup
constexpr uint64_t MaxLookbackMs = 200;   // never anchor older than this before the press
constexpr uint64_t TapWindowMs = 260;     // a press shorter than this is a tap
constexpr uint64_t ReleaseHoldMs = 80;    // keep the anchor briefly after a tap is released
constexpr uint64_t BlendMs = 110;         // return from anchor to the live pose
constexpr uint64_t BreakoutBlendMs = 60;  // faster return when the user clearly moves
constexpr double BreakoutDegrees = 7;
constexpr double BreakoutMeters = .035;
constexpr double OnsetDistance = .55;  // thumb-index distance (palm widths) meaning "still open"
}  // namespace clickstab

class ClickStabilizer {
    struct Sample {
        uint64_t time;
        Pose pose;
    };
    std::deque<Sample> history_;
    enum class Phase { Idle, Hold, Blend } phase_ = Phase::Idle;
    Pose anchor_{}, blendFrom_{};
    uint64_t pressTime_ = 0, releaseTime_ = 0, blendStart_ = 0, blendMs_ = clickstab::BlendMs;
    bool released_ = false;
    void StartBlend(uint64_t now, uint64_t ms) {
        blendFrom_ = anchor_;
        blendStart_ = now;
        blendMs_ = ms;
        phase_ = Phase::Blend;
    }

public:
    uint64_t onsetTime = 0;  // last sample with the fingers still clearly open
    uint64_t lastAnchorAgeMs = 0;
    bool Active() const { return phase_ != Phase::Idle; }
    void Reset() {
        history_.clear();
        phase_ = Phase::Idle;
        onsetTime = 0;
    }
    void Record(const Pose& live, uint64_t now) {
        if (!Usable(live)) {
            history_.clear();
            return;
        }
        history_.push_back({now, live});
        while (!history_.empty() && now - history_.front().time > clickstab::HistoryMs) history_.pop_front();
    }
    bool Press(uint64_t now) {
        if (history_.empty()) return false;
        uint64_t target = onsetTime && onsetTime <= now ? onsetTime : now;
        if (now - target > clickstab::MaxLookbackMs) target = now - clickstab::MaxLookbackMs;
        const Sample* chosen = &history_.front();
        for (const auto& s : history_) {
            if (s.time <= target) chosen = &s;
            else break;
        }
        if (now - chosen->time > clickstab::HistoryMs) return false;
        anchor_ = chosen->pose;
        lastAnchorAgeMs = now - chosen->time;
        pressTime_ = now;
        released_ = false;
        phase_ = Phase::Hold;
        return true;
    }
    void Release(uint64_t now) {
        if (phase_ == Phase::Hold && !released_) {
            released_ = true;
            releaseTime_ = now;
        }
    }
    Pose Apply(const Pose& live, uint64_t now) {
        if (phase_ == Phase::Idle) return live;
        if (!Usable(live)) {
            phase_ = Phase::Idle;
            return live;
        }
        if (phase_ == Phase::Hold) {
            double angle = AngleDegrees(anchor_.rot, live.rot);
            bool moved = angle > clickstab::BreakoutDegrees || Length(live.pos - anchor_.pos) > clickstab::BreakoutMeters;
            // Blend from the expiry instant, not the next sample, so a late sample cannot stretch the hold.
            uint64_t expiry = released_ ? std::min(releaseTime_ + clickstab::ReleaseHoldMs,
                                                   pressTime_ + clickstab::TapWindowMs + clickstab::ReleaseHoldMs)
                                        : pressTime_ + clickstab::TapWindowMs;
            if (moved) StartBlend(now, clickstab::BreakoutBlendMs);
            else if (now >= expiry) StartBlend(expiry, clickstab::BlendMs);
        }
        if (phase_ == Phase::Hold) return anchor_;
        double t = double(now - blendStart_) / double(blendMs_);
        if (t >= 1) {
            phase_ = Phase::Idle;
            return live;
        }
        t = t * t * (3 - 2 * t);
        return {blendFrom_.pos + (live.pos - blendFrom_.pos) * t, Slerp(blendFrom_.rot, live.rot, t)};
    }
};

// ---- Whole-hand One Euro filter ------------------------------------------------------------
// Speed-adaptive first-order filtering in metres and radians. The derivative is taken from the
// raw signal (not from the filter lag), and the velocities handed to SteamVR for prediction are
// rebuilt from the filtered motion instead of reintroducing the noisy raw motion.
struct FilterConfig {
    double positionMinCutoff = 2, positionBeta = 15;
    double rotationMinCutoff = 2, rotationBeta = 3;
    double derivativeCutoff = 1, velocityCutoff = 6, maxCutoff = 30;
};


struct FilteredPose {
    Pose pose;
    V velocity, angularVelocity;  // world space, m/s and rad/s
};

class PoseFilter {
    bool ready_ = false;
    uint64_t time_ = 0;
    FilteredPose cached_{};
    V previousRaw_{}, derivative_{}, angularDerivative_{};
    Q previousRawQ_{};
    FilterConfig config_{};

    static double Alpha(double hz, double dt) { return (2 * 3.14159265358979323846 * hz * dt) / (1 + 2 * 3.14159265358979323846 * hz * dt); }
    static V Mix(V a, V b, double t) { return a + (b - a) * t; }
    // Left-multiplied delta: angular velocity in world space, as DriverPose_t expects.
    static V AngularDelta(Q next, Q previous, double dt) {
        Q q = Unit(Product(next, Conjugate(previous)));
        if (q.w < 0) q = {-q.w, -q.x, -q.y, -q.z};
        double s = std::sqrt(q.x * q.x + q.y * q.y + q.z * q.z);
        double scale = s < 1e-10 ? 2 / dt : 2 * std::atan2(s, std::clamp(q.w, 0.0, 1.0)) / (s * dt);
        return {q.x * scale, q.y * scale, q.z * scale};
    }
    const FilteredPose& Seed(const Pose& p, uint64_t now) {
        ready_ = true;
        time_ = now;
        cached_ = {{p.pos, Unit(p.rot)}, {}, {}};
        previousRaw_ = p.pos;
        previousRawQ_ = cached_.pose.rot;
        derivative_ = angularDerivative_ = {};
        return cached_;
    }

public:
    static constexpr uint64_t MaxGapMs = 150;
    void Reset() { ready_ = false; }
    void Configure(const FilterConfig& c) { config_ = c; }
    // `now` in milliseconds. A gap of MaxGapMs or more restarts at the new pose.
    FilteredPose Update(const Pose& raw, uint64_t now) {
        if (!Usable(raw)) {
            Reset();
            return {raw, {}, {}};
        }
        if (!ready_ || now < time_ || now - time_ >= MaxGapMs) return Seed(raw, now);
        if (now == time_) return cached_;  // no repeated filtering within one tick
        double dt = double(now - time_) / 1000;
        V rawPos = raw.pos;
        Q rawQ = Unit(raw.rot);
        double da = Alpha(config_.derivativeCutoff, dt);
        derivative_ = Mix(derivative_, (rawPos - previousRaw_) * (1 / dt), da);
        angularDerivative_ = Mix(angularDerivative_, AngularDelta(rawQ, previousRawQ_, dt), da);
        double pc = std::min(config_.maxCutoff, config_.positionMinCutoff + config_.positionBeta * Length(derivative_));
        double rc = std::min(config_.maxCutoff, config_.rotationMinCutoff + config_.rotationBeta * Length(angularDerivative_));
        V nextPos = Mix(cached_.pose.pos, rawPos, Alpha(pc, dt));
        Q nextQ = Slerp(cached_.pose.rot, rawQ, Alpha(rc, dt));
        double va = Alpha(config_.velocityCutoff, dt);
        cached_.velocity = Mix(cached_.velocity, (nextPos - cached_.pose.pos) * (1 / dt), va);
        cached_.angularVelocity = Mix(cached_.angularVelocity, AngularDelta(nextQ, cached_.pose.rot, dt), va);
        cached_.pose = {nextPos, nextQ};
        previousRaw_ = rawPos;
        previousRawQ_ = rawQ;
        time_ = now;
        return cached_;
    }
};

// ---- Hand / controller priority --------------------------------------------------------------
// The headset only reports live hand joints while its active input device is hands, so live hand
// data is the input-mode signal. PICO 4 Ultra keeps the controllers tracked (poses valid) in that
// mode too - they are usually still lying on the desk - so "controllers inactive" cannot be used
// as the switch. A short hold keeps a one-frame hand tracking dropout (an occluded finger) from
// flapping the controller and hand devices.
struct HandPriority {
    bool hands = false;
    uint64_t lastLiveMs = 0;

    bool Update(bool handLiveNow, uint64_t now, uint64_t holdMs = 300) {
        if (handLiveNow) {
            lastLiveMs = now;
            hands = true;
        } else if (hands && (now < lastLiveMs || now - lastLiveMs > holdMs)) {
            hands = false;
        }
        return hands;
    }

    void Reset() {
        hands = false;
        lastLiveMs = 0;
    }
};

}  // namespace hg
