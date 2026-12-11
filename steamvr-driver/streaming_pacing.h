#pragma once

#include <algorithm>
#include <cmath>
#include <cstdint>
#include <cstdlib>

namespace pico_pacing {

// Phase-locks SteamVR's software VSync announcement thread to incoming HMD pose
// arrival cadence so compositor wait/rendering starts right after a fresh HMD pose
// instead of drifting across a full frame period (~0-11 ms beat jitter at 90 Hz).
struct StreamingVsyncPll {
    static constexpr int64_t kTargetAfterPoseNs = 600'000; // 0.6 ms after fresh pose arrival
    static constexpr int64_t kDeadbandNs = 150'000;       // +/-150 us phase deadband

    void RecordPoseArrival(int64_t pose_arrival_ns, int64_t interval_ns) {
        if (pose_arrival_ns <= 0 || interval_ns <= 0) {
            return;
        }
        const int64_t min_dt = (interval_ns * 35) / 100;
        const int64_t max_dt = (interval_ns * 250) / 100;
        const int64_t dt = prev_pose_ns_ > 0 ? (pose_arrival_ns - prev_pose_ns_) : 0;
        const bool valid_dt = prev_pose_ns_ > 0 && dt >= min_dt && dt <= max_dt;
        prev_pose_ns_ = pose_arrival_ns;
        cadence_ok_ = valid_dt;
        if (valid_dt) {
            last_valid_pose_ns_ = pose_arrival_ns;
        }
    }

    void Reset() {
        prev_pose_ns_ = 0;
        last_valid_pose_ns_ = 0;
        cadence_ok_ = false;
    }

    int64_t ComputeNudgeNs(int64_t next_vsync_ns, int64_t running_start_ns, int64_t interval_ns) const {
        if (!cadence_ok_ || interval_ns <= 0 || last_valid_pose_ns_ <= 0) {
            return 0;
        }
        const int64_t announce_ns = next_vsync_ns - running_start_ns;
        if ((announce_ns - last_valid_pose_ns_) > interval_ns * 3 ||
            (last_valid_pose_ns_ - announce_ns) > interval_ns * 2) {
            return 0;
        }
        const int64_t target_ns = last_valid_pose_ns_ + kTargetAfterPoseNs;
        int64_t err = (announce_ns - target_ns) % interval_ns;
        if (err < 0) {
            err += interval_ns;
        }
        if (err >= interval_ns / 2) {
            err -= interval_ns;
        }
        if (std::llabs(err) <= kDeadbandNs) {
            return 0;
        }
        const int64_t max_step = std::max<int64_t>(100'000, interval_ns / 20);
        const int64_t nudge = -(err * 15 / 100);
        return std::clamp(nudge, -max_step, max_step);
    }

private:
    int64_t prev_pose_ns_ = 0;
    int64_t last_valid_pose_ns_ = 0;
    bool cadence_ok_ = false;
};

// Estimates SteamVR's `Prop_SecondsFromVsyncToPhotons_Float` from observed streaming
// capture+encode pipeline latency + baseline transport time, with conservative warm-up.
struct StreamingV2pEstimator {
    void RecordPipelineUs(int64_t pipeline_us) {
        const int64_t clamped = std::clamp<int64_t>(pipeline_us, 0, 30'000);
        if (samples_ == 0) {
            ema_us_ = clamped;
        } else {
            ema_us_ = (ema_us_ * 7 + clamped) / 8;
        }
        ++samples_;
    }

    void Reset() {
        ema_us_ = 0;
        samples_ = 0;
    }

    int64_t EstimateV2pUs(float fps, int64_t transport_baseline_us = 2'000) const {
        const float clamped_fps = std::clamp(fps, 30.0f, 144.0f);
        const int64_t frame_us = static_cast<int64_t>(std::llround(1'000'000.0 / clamped_fps));
        if (samples_ < 4) {
            return frame_us;
        }
        const int64_t est = frame_us + ema_us_ + std::clamp<int64_t>(transport_baseline_us, 0, 10'000);
        return std::clamp<int64_t>(est, frame_us, (frame_us * 5) / 2);
    }

private:
    int64_t ema_us_ = 0;
    uint32_t samples_ = 0;
};

} // namespace pico_pacing
