// DP-VR KMS "running start": detecting an app that cannot keep up with the refresh rate.
//
// The adaptive lead tells SteamVR that vsync comes `lead` before the real vblank so a frame
// finishes just before scanout. When the app is GPU-bound below the refresh rate every frame is
// late anyway: the lead would sit at its maximum, could not save a single frame and would only
// sample the pose earlier (more latency). While this detector reports the app as GPU-bound the
// driver drops the lead to 0, and restarts adaptation once frames come on time again.
#pragma once

#include <cstdint>

namespace pico_dp {

class GpuBoundDetector {
public:
    static constexpr uint64_t kWindowMs = 1000;
    static constexpr double kEnterRatio = 0.80;  // below 80% of the refresh rate ...
    static constexpr double kExitRatio = 0.95;   // ... until back at 95% or more
    static constexpr int kWindows = 2;           // consecutive windows to switch either way

    enum class Change { None, Entered, Left };

    // Call once per presented frame. `now_ms` is a monotonic clock.
    Change OnFrame(uint64_t now_ms, double refresh_hz) {
        if (!started_) {
            started_ = true;
            start_ms_ = now_ms;
            frames_ = 0;
        }
        ++frames_;
        const uint64_t elapsed = now_ms - start_ms_;
        if (elapsed < kWindowMs || refresh_hz <= 0) return Change::None;
        fps_ = double(frames_) * 1000.0 / double(elapsed);
        start_ms_ = now_ms;
        frames_ = 0;
        if (fps_ < kEnterRatio * refresh_hz) {
            ++low_;
            ok_ = 0;
        } else if (fps_ >= kExitRatio * refresh_hz) {
            ++ok_;
            low_ = 0;
        } else {
            low_ = ok_ = 0;
        }
        if (!bound_ && low_ >= kWindows) {
            bound_ = true;
            return Change::Entered;
        }
        if (bound_ && ok_ >= kWindows) {
            bound_ = false;
            return Change::Left;
        }
        return Change::None;
    }

    void Reset() { *this = GpuBoundDetector{}; }
    bool Bound() const { return bound_; }
    double LastFps() const { return fps_; }

private:
    bool started_ = false, bound_ = false;
    uint64_t start_ms_ = 0;
    uint32_t frames_ = 0;
    int low_ = 0, ok_ = 0;
    double fps_ = 0;
};

}  // namespace pico_dp
