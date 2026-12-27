#pragma once
#include <algorithm>
#include <cstdint>
#include <chrono>
#include <vector>
namespace pico_nv12 {
// Present allocates frame IDs under present_mu_, then publishes under
// job_mu_. A producer delayed between these locks must not roll back a
// queued OR already dequeued frame. Caller serializes this with job_mu_.
class FramePublication {
public:
    void BeginEpoch(uint64_t epoch) {
        epoch_ = epoch;
        last_ = 0;
    }
    bool Publish(uint64_t epoch, uint64_t frame) {
        if (!frame || epoch < epoch_ || (epoch == epoch_ && frame <= last_)) return false;
        epoch_ = epoch;
        last_ = frame;
        return true;
    }
private:
    uint64_t epoch_ = 0, last_ = 0;
};

// Called only on the worker, before any GPU read. Never yield two
// consecutive viable captures even if every writer wait is slow.
class CaptureCatchUp {
public:
    bool Yield(uint64_t frame, uint64_t epoch, std::chrono::nanoseconds age,
               uint64_t next, uint64_t next_epoch, std::chrono::nanoseconds next_age,
               std::chrono::nanoseconds period) {
        yielded_ = !yielded_ && next > frame && epoch == next_epoch &&
                   age >= period && next_age < period / 2;
        return yielded_;
    }
private:
    bool yielded_ = false;
};

// External lock required. Track outstanding reads, not the maximum
// completed frame: a later pending frame can be dropped out of order.
class FrameReadTracker {
public:
    void Queue(uint64_t frame) {
        if(frame && std::find(pending_.begin(),pending_.end(),frame)==pending_.end())
            pending_.push_back(frame);
    }
    void Retire(uint64_t frame) {
        pending_.erase(std::remove(pending_.begin(),pending_.end(),frame),pending_.end());
    }
    bool CompleteThrough(uint64_t frame) const {
        return std::none_of(pending_.begin(),pending_.end(),[&](uint64_t p){return p<=frame;});
    }
    void Clear(){pending_.clear();}
private:
    std::vector<uint64_t> pending_;
};

// Keep writer-timeline waits and encode staleness checks well above a single
// frame interval so GPU-bound apps (e.g. 17-35 ms frames at 90 Hz) do not hit
// a starvation cliff while still timing out genuinely hung GPUs.
struct FrameAgeBudget {
    static constexpr double kWriterWaitFrames = 4.0;
    static constexpr std::chrono::nanoseconds kMinWriterWait = std::chrono::milliseconds(45);
    static constexpr double kEncodeStaleFrames = 6.0;
    static constexpr std::chrono::nanoseconds kMinEncodeStale = std::chrono::milliseconds(65);

    static std::chrono::nanoseconds WriterWait(std::chrono::nanoseconds interval) {
        const auto scaled = std::chrono::duration_cast<std::chrono::nanoseconds>(
            std::chrono::duration<double, std::nano>(interval.count() * kWriterWaitFrames));
        return std::max(scaled, kMinWriterWait);
    }

    static std::chrono::nanoseconds EncodeStale(std::chrono::nanoseconds interval) {
        const auto scaled = std::chrono::duration_cast<std::chrono::nanoseconds>(
            std::chrono::duration<double, std::nano>(interval.count() * kEncodeStaleFrames));
        return std::max(scaled, kMinEncodeStale);
    }
};
}
