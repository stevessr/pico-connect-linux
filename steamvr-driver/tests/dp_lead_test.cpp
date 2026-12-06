// Native checks for dp_lead.h, run by build.sh.
#include "../dp_lead.h"

#include <cstdio>
#include <cstdlib>

using pico_dp::GpuBoundDetector;
using Change = GpuBoundDetector::Change;

static int checks = 0;
static void check(bool ok, const char* what) {
    ++checks;
    if (!ok) {
        std::fprintf(stderr, "FAILED: %s\n", what);
        std::exit(1);
    }
}

// Present `seconds` worth of frames at `fps`; returns the first change and when it happened.
static Change Run(GpuBoundDetector& d, double& t_ms, double fps, double seconds, double* at = nullptr) {
    Change first = Change::None;
    const int n = int(fps * seconds);
    for (int i = 0; i < n; ++i) {
        t_ms += 1000.0 / fps;
        Change c = d.OnFrame(uint64_t(t_ms), 89.939);
        if (c != Change::None && first == Change::None) {
            first = c;
            if (at) *at = t_ms;
        }
    }
    return first;
}

int main() {
    GpuBoundDetector d;
    double t = 0;
    check(Run(d, t, 90, 30) == Change::None && !d.Bound(), "steady 90 fps never counts as GPU-bound");
    check(Run(d, t, 80, 10) == Change::None && !d.Bound(), "80 fps (between thresholds) changes nothing");
    double start = t, at = 0;
    check(Run(d, t, 40, 5, &at) == Change::Entered && d.Bound(), "40 fps enters the GPU-bound state");
    check(at - start <= 2100 && at - start >= 1900, "after two one-second windows");
    check(d.LastFps() > 38 && d.LastFps() < 42, "measured fps is reported");
    check(Run(d, t, 80, 5) == Change::None && d.Bound(), "80 fps is not enough to leave");
    start = t;
    check(Run(d, t, 90, 5, &at) == Change::Left && !d.Bound(), "back at 90 fps leaves");
    check(at - start <= 2100, "after two good windows");

    // One slow window (a hitch) is not enough.
    GpuBoundDetector h;
    t = 0;
    Run(h, t, 90, 5);
    Run(h, t, 40, 1);
    check(Run(h, t, 90, 5) == Change::None && !h.Bound(), "a single slow second is ignored");

    std::printf("dp_lead: %d checks passed\n", checks);
    return 0;
}
