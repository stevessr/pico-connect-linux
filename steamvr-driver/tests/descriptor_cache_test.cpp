#include "../descriptor_cache.h"

#include <array>
#include <cassert>
#include <cstdint>
#include <cstdio>

namespace {

struct FakeFusedKey {
    std::array<uint64_t, 4> views{};
    uint64_t buffer = 0;
    bool operator==(const FakeFusedKey&) const = default;
};

struct FakeAadtKey {
    uint64_t view_l = 0;
    uint64_t view_r = 0;
    bool operator==(const FakeAadtKey&) const = default;
};

void TestFusedSteadyStateHitRate() {
    // 2 ping-pong NVENC slots x 3 rotating SteamVR swapchain views (gcd(2, 3) == 1).
    pico_nv12::DescriptorLruCache<FakeFusedKey, 6> caches[2]{};
    const uint64_t swap_views[3] = {101, 102, 103};
    const uint64_t bufs[2] = {500, 501};

    size_t warmup_misses = 0;
    size_t steady_misses = 0;
    size_t axis_writes = 0;

    for (size_t frame = 0; frame < 606; ++frame) {
        const size_t slot = frame % 2;
        const uint64_t v = swap_views[frame % 3];
        const FakeFusedKey key{{v, v, v, v}, bufs[slot]};
        const auto res = caches[slot].Acquire(key);
        if (!res.hit) {
            if (frame < 6) ++warmup_misses;
            else ++steady_misses;
            if (!caches[slot].IsInitialized(res.index)) {
                caches[slot].MarkInitialized(res.index);
                ++axis_writes;
            }
        }
    }
    assert(warmup_misses == 6);
    assert(steady_misses == 0);
    assert(axis_writes == 6);

    // Invalidating keys (e.g., on image view destruction) forces re-binding of views/buffer
    // while keeping binding 2 (axis buffer) marked initialized.
    caches[0].InvalidateKeys();
    const FakeFusedKey k0{{101, 101, 101, 101}, 500};
    const auto r0 = caches[0].Acquire(k0);
    assert(!r0.hit && !r0.was_valid);
    assert(caches[0].IsInitialized(r0.index));

    // Full reset (pool recreated) clears initialized state too.
    caches[0].ResetAll();
    const auto r1 = caches[0].Acquire(k0);
    assert(!r1.hit && !r1.was_valid);
    assert(!caches[0].IsInitialized(r1.index));
}

void TestLruEviction() {
    pico_nv12::DescriptorLruCache<FakeFusedKey, 4> cache;
    for (uint64_t i = 1; i <= 4; ++i) {
        auto r = cache.Acquire({{i, i, i, i}, 900});
        assert(!r.hit && r.index == i - 1);
    }
    // Touch entry 0 so entry 1 becomes the LRU victim.
    auto hit0 = cache.Acquire({{1, 1, 1, 1}, 900});
    assert(hit0.hit && hit0.index == 0);

    auto evict = cache.Acquire({{5, 5, 5, 5}, 900});
    assert(!evict.hit && evict.was_valid && evict.index == 1);
    assert(evict.prev_key.views[0] == 2 && evict.prev_key.buffer == 900);

    // Entries 0, 2, 3, and newly inserted 5 must all hit.
    assert(cache.Acquire({{1, 1, 1, 1}, 900}).hit);
    assert(cache.Acquire({{3, 3, 3, 3}, 900}).hit);
    assert(cache.Acquire({{4, 4, 4, 4}, 900}).hit);
    assert(cache.Acquire({{5, 5, 5, 5}, 900}).hit);
}

void TestAadtPairCache() {
    pico_nv12::DescriptorLruCache<FakeAadtKey, 4> cache;
    const uint64_t l[3] = {10, 11, 12};
    const uint64_t r[3] = {20, 21, 22};

    for (size_t i = 0; i < 3; ++i) {
        auto res = cache.Acquire({l[i], r[i]});
        assert(!res.hit && !res.was_valid);
    }
    for (size_t f = 0; f < 30; ++f) {
        auto res = cache.Acquire({l[f % 3], r[f % 3]});
        assert(res.hit);
    }
    // Partial view change on eviction preserves prev_key so only the changed eye writes.
    auto res4 = cache.Acquire({13, 23});
    assert(!res4.hit && !res4.was_valid);
    auto evict = cache.Acquire({10, 29});
    assert(!evict.hit && evict.was_valid);
    assert(evict.prev_key.view_l == 10 && evict.prev_key.view_r == 20);
}

} // namespace

int main() {
    TestFusedSteadyStateHitRate();
    TestLruEviction();
    TestAadtPairCache();
    std::printf("descriptor_cache: all checks passed\n");
    return 0;
}
