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
    assert(close(event) == 0);
    assert(!pico_capture::WaitWriterFences(one, Clock::now() + 1s));
    std::puts("writer fences: staggered readiness, EINTR, expired deadline and invalid fd passed");
}
