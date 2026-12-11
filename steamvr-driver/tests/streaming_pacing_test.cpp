#include "../streaming_pacing.h"

#include <cassert>
#include <cmath>
#include <cstdint>
#include <cstdio>

namespace {

int64_t WrapPhaseErr(int64_t announce_ns, int64_t target_ns, int64_t interval_ns) {
    int64_t err = (announce_ns - target_ns) % interval_ns;
    if (err < 0) err += interval_ns;
    if (err >= interval_ns / 2) err -= interval_ns;
    return err;
}

void TestPllConvergesFromPositiveAndNegativeError() {
    constexpr int64_t kInterval = 11'111'111LL; // 90 Hz
    constexpr int64_t kRunningStart = 2'000'000LL;
    constexpr int64_t kMaxStep = kInterval / 20;

    for (const int64_t init_err : {5'000'000LL, -5'000'000LL}) {
        pico_pacing::StreamingVsyncPll pll;
        int64_t pose_ns = 1'000'000'000LL;
        pll.RecordPoseArrival(pose_ns, kInterval);
        pose_ns += kInterval;
        pll.RecordPoseArrival(pose_ns, kInterval);
        int64_t next_vsync_ns =
            pose_ns + pico_pacing::StreamingVsyncPll::kTargetAfterPoseNs + init_err + kRunningStart;

        for (int frame = 0; frame < 25; ++frame) {
            const int64_t nudge = pll.ComputeNudgeNs(next_vsync_ns, kRunningStart, kInterval);
            assert(std::llabs(nudge) <= kMaxStep);
            next_vsync_ns += kInterval + nudge;
            pose_ns += kInterval;
            pll.RecordPoseArrival(pose_ns, kInterval);
        }
        const int64_t final_err = WrapPhaseErr(
            next_vsync_ns - kRunningStart,
            pose_ns + pico_pacing::StreamingVsyncPll::kTargetAfterPoseNs,
            kInterval);
        assert(std::llabs(final_err) <= pico_pacing::StreamingVsyncPll::kDeadbandNs);
    }
}

void TestPllDeadbandStaleAndErratic() {
    constexpr int64_t kInterval = 11'111'111LL;
    constexpr int64_t kRunningStart = 2'000'000LL;

    pico_pacing::StreamingVsyncPll pll;
    pll.RecordPoseArrival(1'000'000'000LL, kInterval);
    // First pose alone has no cadence yet.
    assert(pll.ComputeNudgeNs(1'002'600'000LL, kRunningStart, kInterval) == 0);

    // Valid cadence -> within 150 us deadband returns 0.
    pll.RecordPoseArrival(1'011'111'111LL, kInterval);
    assert(pll.ComputeNudgeNs(
               1'011'111'111LL + pico_pacing::StreamingVsyncPll::kTargetAfterPoseNs + kRunningStart + 100'000LL,
               kRunningStart,
               kInterval) == 0);

    // Stale pose (> 3 intervals behind announce) -> 0.
    assert(pll.ComputeNudgeNs(1'060'000'000LL, kRunningStart, kInterval) == 0);

    // Erratic pose gap (> 2.5 intervals) breaks cadence lock.
    pll.RecordPoseArrival(1'050'000'000LL, kInterval);
    assert(pll.ComputeNudgeNs(
               1'055'000'000LL + kRunningStart, kRunningStart, kInterval) == 0);

    // Reset clears lock.
    pll.RecordPoseArrival(1'061'111'111LL, kInterval);
    assert(pll.ComputeNudgeNs(
               1'061'111'111LL + kRunningStart + 3'000'000LL, kRunningStart, kInterval) != 0);
    pll.Reset();
    assert(pll.ComputeNudgeNs(
               1'061'111'111LL + kRunningStart + 3'000'000LL, kRunningStart, kInterval) == 0);
}

void TestV2pEstimator() {
    pico_pacing::StreamingV2pEstimator est;
    // Before 4 samples, returns conservative 1/fps (~11111 us at 90 Hz).
    assert(est.EstimateV2pUs(90.0f) == 11'111);
    est.RecordPipelineUs(3'000);
    est.RecordPipelineUs(3'000);
    est.RecordPipelineUs(3'000);
    assert(est.EstimateV2pUs(90.0f) == 11'111);

    // 4th sample unlocks estimate: 11111 + 3000 + 2000 = 16111 us.
    est.RecordPipelineUs(3'000);
    assert(est.EstimateV2pUs(90.0f) == 16'111);

    // Extreme samples clamp upper bound at 2.5x frame time (27777 us at 90 Hz).
    for (int i = 0; i < 64; ++i) {
        est.RecordPipelineUs(50'000);
    }
    assert(est.EstimateV2pUs(90.0f) == (11'111 * 5) / 2);

    est.Reset();
    assert(est.EstimateV2pUs(90.0f) == 11'111);
}

} // namespace

int main() {
    TestPllConvergesFromPositiveAndNegativeError();
    TestPllDeadbandStaleAndErratic();
    TestV2pEstimator();
    std::printf("streaming_pacing_test passed\n");
    return 0;
}
