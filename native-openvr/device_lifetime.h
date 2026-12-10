#pragma once

#include <memory>
#include <mutex>
#include <utility>
#include <vulkan/vulkan.h>

namespace pico_openvr::lifetime {
// Only devices created through the opt-in Vulkan layer are eligible for reuse.
// The same DSO implements the layer and the OpenVR runtime, so no cross-module
// ownership or callback ABI is needed.
struct Device {
    PFN_vkGetDeviceProcAddr next{};
    PFN_vkDestroyDevice destroy{};
    std::mutex lock;
    bool closing{};
    bool cache_allowed{};
    std::shared_ptr<void> capture;
};

// Caller holds Device::lock and may use the result only while holding it.
template<class Capture, class Matches, class Init>
std::pair<Capture *, bool> reuse(Device &device, Matches matches, Init init) {
    if (device.closing || !device.cache_allowed) return {nullptr, false};
    auto *current = static_cast<Capture *>(device.capture.get());
    if (current && matches(*current)) return {current, true};
    device.capture.reset();
    auto fresh = std::make_shared<Capture>();
    if (!init(*fresh)) return {nullptr, false};
    auto *ptr = fresh.get();
    device.capture = std::move(fresh);
    return {ptr, false};
}

std::shared_ptr<Device> tracked(VkDevice device);
}
