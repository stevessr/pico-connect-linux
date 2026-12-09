#pragma once

#include <algorithm>
#include <cerrno>
#include <cstddef>
#include <cstdint>
#include <chrono>
#include <poll.h>

namespace pico_capture {

// Keep one absolute deadline across both eyes and EINTR. A signalled sync-file
// stays readable, so remove it from the next poll without reading or closing it.
template<typename Poll = decltype(&::ppoll)>
bool WaitWriterFences(const int (&fds)[2],
                      std::chrono::steady_clock::time_point deadline,
                      Poll poll_wait = ::ppoll) {
    pollfd entries[2]{{fds[0], POLLIN, 0}, {fds[1], POLLIN, 0}};
    unsigned pending = unsigned(fds[0] >= 0) + unsigned(fds[1] >= 0);
    while (pending != 0) {
        const auto remaining = std::chrono::duration_cast<std::chrono::nanoseconds>(
            deadline - std::chrono::steady_clock::now());
        if (remaining.count() <= 0) return false;
        const auto seconds = std::chrono::duration_cast<std::chrono::seconds>(remaining);
        const timespec timeout{seconds.count(), (remaining - seconds).count()};
        const int rc = poll_wait(entries, 2, &timeout, nullptr);
        if (rc < 0 && errno == EINTR) continue;
        if (rc <= 0) return false;
        for (auto& entry : entries) {
            if (entry.fd < 0) continue;
            if (entry.revents & POLLIN) {
                entry.fd = -1;
                --pending;
            } else if (entry.revents & (POLLERR | POLLHUP | POLLNVAL)) {
                return false;
            }
        }
    }
    return true;
}

// An unresolved texture is not equivalent to another texture sharing a
// semaphore. Count gaps per texture; deduplicate only usable wait targets.
template<typename Handle, std::size_t Capacity>
struct WriterTimelineTargets {
    Handle handles[Capacity]{};
    uint64_t values[Capacity]{};
    uint32_t count = 0;
    uint32_t missing = 0;

    bool Complete() const { return count != 0 && missing == 0; }

    void Add(Handle handle, uint64_t value) {
        if (!handle) {
            ++missing;
            return;
        }
        for (uint32_t i = 0; i < count; ++i) {
            if (handles[i] == handle) {
                values[i] = std::max(values[i], value);
                return;
            }
        }
        if (count == Capacity) {
            ++missing;
            return;
        }
        handles[count] = handle;
        values[count++] = value;
    }
};

enum class WriterFenceAction { Guard, Proceed, Drop };

// Only the primary eye textures export fences. Retain the legacy guard for
// extra layers, even when both primary fences have signalled.
inline WriterFenceAction ResolveStereoWriterFences(
    const int (&fds)[2], unsigned layer_count, std::chrono::steady_clock::time_point deadline) {
    if (fds[0] < 0 && fds[1] < 0) return WriterFenceAction::Guard;
    if (fds[0] < 0 || fds[1] < 0 || !WaitWriterFences(fds, deadline))
        return WriterFenceAction::Drop;
    return layer_count == 1 ? WriterFenceAction::Proceed : WriterFenceAction::Guard;
}

} // namespace pico_capture
