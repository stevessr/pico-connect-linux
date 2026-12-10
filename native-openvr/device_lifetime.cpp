#include "device_lifetime.h"

#include <algorithm>
#include <cstring>
#include <unordered_map>
#include <vulkan/vk_layer.h>

namespace pico_openvr::lifetime {
namespace {
struct Instance {
    PFN_vkGetInstanceProcAddr next{};
    PFN_vkDestroyInstance destroy{};
    PFN_GetPhysicalDeviceProcAddr physical{};
};
struct Registry {
    std::mutex lock;
    std::unordered_map<VkInstance, Instance> instances;
    std::unordered_map<void *, VkInstance> instance_keys;
    std::unordered_map<VkDevice, std::shared_ptr<Device>> devices;
};
Registry &registry() {
    // The OpenVR singleton can shut down during loader teardown. Keep the
    // registry callable until process exit; entries themselves are erased.
    static Registry *r = new Registry;
    return *r;
}
// Instance and physical-device loader handles share the instance dispatch key.
void *dispatch_key(const void *handle) {
    void *key = nullptr;
    if (handle) std::memcpy(&key, handle, sizeof(key));
    return key;
}
VkInstance parent_instance(VkPhysicalDevice physical) {
    auto &r = registry();
    std::lock_guard lock(r.lock);
    const auto i = r.instance_keys.find(dispatch_key(physical));
    return i == r.instance_keys.end() ? VK_NULL_HANDLE : i->second;
}
Instance instance_dispatch(VkInstance instance) {
    auto &r = registry();
    std::lock_guard lock(r.lock);
    const auto i = r.instances.find(instance);
    return i == r.instances.end() ? Instance{} : i->second;
}
template<class Link, class Info>
Link *chain_link(const Info *info, VkStructureType type) {
    if (!info) return nullptr;
    for (const auto *p = static_cast<const VkBaseInStructure *>(info->pNext); p; p = p->pNext) {
        if (p->sType != type) continue;
        auto *link = reinterpret_cast<const Link *>(p);
        if (link->function == VK_LAYER_LINK_INFO && link->u.pLayerInfo)
            return const_cast<Link *>(link);
    }
    return nullptr;
}

VKAPI_ATTR VkResult VKAPI_CALL create_instance(const VkInstanceCreateInfo *info,
    const VkAllocationCallbacks *alloc, VkInstance *instance) {
    auto *link = chain_link<VkLayerInstanceCreateInfo>(info, VK_STRUCTURE_TYPE_LOADER_INSTANCE_CREATE_INFO);
    if (!link) return VK_ERROR_INITIALIZATION_FAILED;
    const auto *next = link->u.pLayerInfo;
    const auto gipa = next->pfnNextGetInstanceProcAddr;
    const auto physical = next->pfnNextGetPhysicalDeviceProcAddr;
    if (!gipa) return VK_ERROR_INITIALIZATION_FAILED;
    const auto create = reinterpret_cast<PFN_vkCreateInstance>(gipa(nullptr, "vkCreateInstance"));
    if (!create) return VK_ERROR_INITIALIZATION_FAILED;
    link->u.pLayerInfo = next->pNext;
    const auto result = create(info, alloc, instance);
    if (result != VK_SUCCESS) return result;
    const auto destroy = reinterpret_cast<PFN_vkDestroyInstance>(gipa(*instance, "vkDestroyInstance"));
    try {
        auto &r = registry();
        std::lock_guard lock(r.lock);
        r.instances.emplace(*instance, Instance{gipa, destroy, physical});
        try {
            r.instance_keys.insert_or_assign(dispatch_key(*instance), *instance);
        } catch (...) {
            r.instances.erase(*instance);
            throw;
        }
    } catch (...) {
        if (destroy) destroy(*instance, alloc);
        *instance = VK_NULL_HANDLE;
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    return VK_SUCCESS;
}

VKAPI_ATTR void VKAPI_CALL destroy_instance(VkInstance instance, const VkAllocationCallbacks *alloc) {
    const auto dispatch = instance_dispatch(instance);
    {
        auto &r = registry();
        std::lock_guard lock(r.lock);
        r.instance_keys.erase(dispatch_key(instance));
        r.instances.erase(instance);
    }
    if (dispatch.destroy) dispatch.destroy(instance, alloc);
}

VKAPI_ATTR VkResult VKAPI_CALL create_device(VkPhysicalDevice physical, const VkDeviceCreateInfo *info,
    const VkAllocationCallbacks *alloc, VkDevice *device) {
    auto *link = chain_link<VkLayerDeviceCreateInfo>(info, VK_STRUCTURE_TYPE_LOADER_DEVICE_CREATE_INFO);
    if (!link) return VK_ERROR_INITIALIZATION_FAILED;
    const auto *next = link->u.pLayerInfo;
    const auto gipa = next->pfnNextGetInstanceProcAddr;
    const auto gdpa = next->pfnNextGetDeviceProcAddr;
    if (!gipa || !gdpa) return VK_ERROR_INITIALIZATION_FAILED;
    const auto create = reinterpret_cast<PFN_vkCreateDevice>(gipa(parent_instance(physical), "vkCreateDevice"));
    if (!create) return VK_ERROR_INITIALIZATION_FAILED;
    link->u.pLayerInfo = next->pNext;
    const auto result = create(physical, info, alloc, device);
    if (result != VK_SUCCESS) return result;
    const auto destroy = reinterpret_cast<PFN_vkDestroyDevice>(gdpa(*device, "vkDestroyDevice"));
    try {
        auto state = std::make_shared<Device>();
        state->next = gdpa;
        state->destroy = destroy;
        auto &r = registry();
        std::lock_guard lock(r.lock);
        r.devices.insert_or_assign(*device, std::move(state));
    } catch (...) {
        if (destroy) destroy(*device, alloc);
        *device = VK_NULL_HANDLE;
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    return VK_SUCCESS;
}

VKAPI_ATTR void VKAPI_CALL destroy_device(VkDevice device, const VkAllocationCallbacks *alloc) {
    auto state = tracked(device);
    if (!state) return;
    {
        std::lock_guard lock(state->lock);
        state->closing = true;
        // The cache owner holds this lock across submit and fence retirement.
        // Destroy all PICO objects before forwarding destruction to the game device.
        state->capture.reset();
    }
    if (state->destroy) state->destroy(device, alloc);
    auto &r = registry();
    std::lock_guard lock(r.lock);
    const auto found = r.devices.find(device);
    if (found != r.devices.end() && found->second == state) r.devices.erase(found);
}

VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL gdpa(VkDevice device, const char *name) {
    if (!name) return nullptr;
    if (!std::strcmp(name, "vkGetDeviceProcAddr")) return reinterpret_cast<PFN_vkVoidFunction>(gdpa);
    if (!std::strcmp(name, "vkDestroyDevice")) return reinterpret_cast<PFN_vkVoidFunction>(destroy_device);
    const auto dispatch = tracked(device);
    return dispatch && dispatch->next ? dispatch->next(device, name) : nullptr;
}
VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL gipa(VkInstance instance, const char *name) {
    if (!name) return nullptr;
    if (!std::strcmp(name, "vkGetInstanceProcAddr")) return reinterpret_cast<PFN_vkVoidFunction>(gipa);
    if (!std::strcmp(name, "vkCreateInstance")) return reinterpret_cast<PFN_vkVoidFunction>(create_instance);
    if (!instance) return nullptr;
    if (!std::strcmp(name, "vkDestroyInstance")) return reinterpret_cast<PFN_vkVoidFunction>(destroy_instance);
    if (!std::strcmp(name, "vkCreateDevice")) return reinterpret_cast<PFN_vkVoidFunction>(create_device);
    if (!std::strcmp(name, "vkDestroyDevice")) return reinterpret_cast<PFN_vkVoidFunction>(destroy_device);
    if (!std::strcmp(name, "vkGetDeviceProcAddr")) return reinterpret_cast<PFN_vkVoidFunction>(gdpa);
    const auto dispatch = instance_dispatch(instance);
    return dispatch.next ? dispatch.next(instance, name) : nullptr;
}
VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL physical_proc(VkInstance instance, const char *name) {
    const auto dispatch = instance_dispatch(instance);
    return dispatch.physical ? dispatch.physical(instance, name) : nullptr;
}
}

std::shared_ptr<Device> tracked(VkDevice device) {
    auto &r = registry();
    std::lock_guard lock(r.lock);
    const auto i = r.devices.find(device);
    return i == r.devices.end() ? nullptr : i->second;
}
}

extern "C" __attribute__((visibility("default"))) VKAPI_ATTR VkResult VKAPI_CALL
vkNegotiateLoaderLayerInterfaceVersion(VkNegotiateLayerInterface *info) {
    using namespace pico_openvr::lifetime;
    if (!info || info->sType != LAYER_NEGOTIATE_INTERFACE_STRUCT || info->loaderLayerInterfaceVersion < 2)
        return VK_ERROR_INITIALIZATION_FAILED;
    info->loaderLayerInterfaceVersion = 2;
    info->pfnGetInstanceProcAddr = gipa;
    info->pfnGetDeviceProcAddr = gdpa;
    info->pfnGetPhysicalDeviceProcAddr = physical_proc;
    return VK_SUCCESS;
}
