#include "../device_lifetime.h"

#include <atomic>
#include <cassert>

namespace {
std::atomic<unsigned> releases{};
struct Probe {
    VkDevice device{};
    VkBuffer buffer{};
    unsigned shape{};
    ~Probe() {
        if (buffer) {
            vkDestroyBuffer(device, buffer, nullptr);
            ++releases;
        }
    }
};
}

extern "C" __attribute__((visibility("default"))) int pico_test_attach_probe(VkDevice device, unsigned shape) {
    auto entry = pico_openvr::lifetime::tracked(device);
    if (!entry) return -1;
    std::lock_guard lock(entry->lock);
    const auto [probe, hit] = pico_openvr::lifetime::reuse<Probe>(*entry,
        [&](const Probe &p) { return p.shape == shape; },
        [&](Probe &p) {
            p.device = device;
            p.shape = shape;
            VkBufferCreateInfo info{VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO};
            info.size = shape;
            info.usage = VK_BUFFER_USAGE_STORAGE_BUFFER_BIT;
            return vkCreateBuffer(device, &info, nullptr, &p.buffer) == VK_SUCCESS;
        });
    return !probe ? -1 : hit ? 1 : 0;
}
extern "C" __attribute__((visibility("default"))) bool pico_test_is_tracked(VkDevice device) {
    return bool(pico_openvr::lifetime::tracked(device));
}
extern "C" __attribute__((visibility("default"))) unsigned pico_test_releases() {
    return releases.load();
}
