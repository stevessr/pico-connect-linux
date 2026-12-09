#include "../writer_fence_wait.h"

#include <cassert>
#include <cstdio>
#include <sys/eventfd.h>
#include <unistd.h>

using namespace std::chrono_literals;
using Clock = std::chrono::steady_clock;

int main() {
    const int fds[2]{42, 43};
    unsigned calls = 0;
    // Model a level-triggered left fd, interrupted wait, then right completion.
    // If the left fd stays armed, the same poll returns immediately again.
    const auto staggered = [&](pollfd* entries, nfds_t count, const timespec* timeout, const sigset_t*) {
        assert(count == 2 && timeout->tv_sec >= 0 && timeout->tv_nsec >= 0);
        assert(entries[1].fd == fds[1]);
        entries[0].revents = entries[1].revents = 0;
        if (++calls == 1) {
            assert(entries[0].fd == fds[0]);
            entries[0].revents = POLLIN;
        } else {
            assert(entries[0].fd == -1);
            if (calls == 2) {
                errno = EINTR;
                return -1;
            }
            entries[1].revents = POLLIN;
        }
        return 1;
    };
    assert(pico_capture::WaitWriterFences(fds, Clock::now() + 1s, staggered));
    assert(calls == 3);

    const int event = eventfd(1, EFD_CLOEXEC | EFD_NONBLOCK);
    assert(event >= 0);
    const int one[2]{-1, event};
    assert(pico_capture::WaitWriterFences(one, Clock::now() + 1s));
    assert(!pico_capture::WaitWriterFences(one, Clock::now() - 1ms));
    using pico_capture::ResolveStereoWriterFences;
    using pico_capture::WriterFenceAction;
    const int second = eventfd(1, EFD_CLOEXEC | EFD_NONBLOCK);
    assert(second >= 0);
    const int ready[2]{event, second};
    const int absent[2]{-1, -1};
    assert(ResolveStereoWriterFences(ready, 1, Clock::now() + 1s) == WriterFenceAction::Proceed);
    assert(ResolveStereoWriterFences(ready, 2, Clock::now() + 1s) == WriterFenceAction::Guard);
    assert(ResolveStereoWriterFences(absent, 1, Clock::now() + 1s) == WriterFenceAction::Guard);
    assert(ResolveStereoWriterFences(one, 1, Clock::now() + 1s) == WriterFenceAction::Drop);
    assert(ResolveStereoWriterFences(ready, 1, Clock::now() - 1ms) == WriterFenceAction::Drop);
    eventfd_t value{};
    assert(eventfd_read(second, &value) == 0);
    assert(ResolveStereoWriterFences(ready, 1, Clock::now() + 1ms) == WriterFenceAction::Drop);
    assert(close(second) == 0);
    assert(ResolveStereoWriterFences(ready, 1, Clock::now() + 1s) == WriterFenceAction::Drop);
    assert(close(event) == 0);
    assert(!pico_capture::WaitWriterFences(one, Clock::now() + 1s));
    pico_capture::WriterTimelineTargets<uint64_t, 2> targets;
    assert(!targets.Complete());
    targets.Add(101, 0);
    assert(targets.count == 1 && targets.missing == 0 && targets.values[0] == 0);
    targets.Add(101, 7);
    targets.Add(101, 3);
    assert(targets.Complete() && targets.count == 1 && targets.values[0] == 7);
    targets.Add(0, 0);
    targets.Add(102, 4);
    targets.Add(103, 1);
    assert(!targets.Complete() && targets.count == 2 && targets.missing == 2 &&
           targets.handles[1] == 102 && targets.values[1] == 4);
    std::puts("writer sync: fence policy, EINTR, deadline, timeline dedup and incomplete coverage passed");
}
