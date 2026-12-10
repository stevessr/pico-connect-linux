#include <vulkan/vulkan.h>
#include <cassert>
#include <cstdio>
#include <cstdlib>
#include <dlfcn.h>
#include <vector>

int main(int argc, char **argv) {
    assert(argc == 2);
    auto instance_api = vkGetInstanceProcAddr(nullptr, "vkCreateInstance");
    assert(instance_api);
    const char *layer = "VK_LAYER_PICO_native_cache";
    const bool expect_transient = bool(std::getenv("PICO_TEST_TRANSIENT_CACHE"));
    VkInstanceCreateInfo info{VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO};
    info.enabledLayerCount = 1;
    info.ppEnabledLayerNames = &layer;
    VkInstance instance{};
    assert(vkCreateInstance(&info, nullptr, &instance) == VK_SUCCESS);
    auto so = dlopen(argv[1], RTLD_NOW | RTLD_NOLOAD);
    assert(so);
    auto attach = reinterpret_cast<int (*)(VkDevice, unsigned)>(dlsym(so, "pico_test_attach_probe"));
    auto tracked = reinterpret_cast<bool (*)(VkDevice)>(dlsym(so, "pico_test_is_tracked"));
    auto released = reinterpret_cast<unsigned (*)()>(dlsym(so, "pico_test_releases"));
    assert(attach && tracked && released);
    uint32_t num = 0;
    assert(vkEnumeratePhysicalDevices(instance, &num, nullptr) == VK_SUCCESS && num);
    std::vector<VkPhysicalDevice> physicals(num);
    assert(vkEnumeratePhysicalDevices(instance, &num, physicals.data()) == VK_SUCCESS);
    auto physical = physicals.front();
    uint32_t count = 0;
    vkGetPhysicalDeviceQueueFamilyProperties(physical, &count, nullptr);
    std::vector<VkQueueFamilyProperties> queues(count);
    vkGetPhysicalDeviceQueueFamilyProperties(physical, &count, queues.data());
    uint32_t family = 0;
    while (family < count && !(queues[family].queueFlags & VK_QUEUE_COMPUTE_BIT)) ++family;
    assert(family < count);
    const float priority = 1;
    VkDeviceQueueCreateInfo qi{VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO};
    qi.queueFamilyIndex = family;
    qi.queueCount = 1;
    qi.pQueuePriorities = &priority;
    VkDeviceCreateInfo di{VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO};
    di.queueCreateInfoCount = 1;
    di.pQueueCreateInfos = &qi;
    auto make = [&] {
        VkDevice device{};
        assert(vkCreateDevice(physical, &di, nullptr, &device) == VK_SUCCESS);
        assert(tracked(device));
        if (expect_transient) {
            assert(attach(device,4096) == -1);
            return device;
        }
        assert(attach(device,4096) == 0);
        assert(attach(device,4096) == 1);  // hit: no second buffer
        return device;
    };
    auto a = make();
    auto b = make();
    if (expect_transient) {
        vkDestroyDevice(a, nullptr);
        vkDestroyDevice(b, nullptr);
        assert(!tracked(a) && !tracked(b) && released() == 0);
        vkDestroyInstance(instance, nullptr);
        dlclose(so);
        std::puts("Vulkan layer: upper validation remains on the transient path");
        return 0;
    }
    assert(released() == 0);
    assert(attach(a,8192) == 0 && released() == 1);  // resize retires exactly one resource
    assert(attach(a,8192) == 1);
    vkDestroyDevice(a, nullptr);
    assert(!tracked(a) && tracked(b) && released() == 2);
    auto c = make();  // same VkDevice address is allowed to be reused
    assert(released() == 2);
    vkDestroyDevice(b, nullptr);
    vkDestroyDevice(c, nullptr);
    assert(!tracked(b) && !tracked(c) && released() == 4);
    vkDestroyInstance(instance, nullptr);
    dlclose(so);
    std::puts("Vulkan layer: reuse, resize, independent devices and recreation retired the cached buffers before device destruction");
}
