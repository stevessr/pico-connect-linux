// Host-side regression for the loader and background probe used by Proton 11.
// This exercises the real PICO ABI and socket lifecycle, not Wine or a game.
#include <openvr.h>
#include <ivrclientcore.h>
#include <cassert>
#include <cstddef>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <filesystem>
#include <string_view>
#include <dlfcn.h>
#include <poll.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

int main(int argc, char **argv) {
    assert(argc == 2 || (argc == 3 && !std::strcmp(argv[2], "--factory-only")));
    auto *lib = dlopen(argv[1], RTLD_NOW | RTLD_LOCAL);
    if (!lib) { std::fprintf(stderr, "%s\n", dlerror()); return 1; }
    using Factory = void *(*)(const char *, int *);
    const auto legacy = reinterpret_cast<Factory>(dlsym(lib, "HmdSystemFactory"));
    const auto factory = reinterpret_cast<Factory>(dlsym(lib, "VRClientCoreFactory"));
    assert(legacy && factory);
    int code = 0;
    assert(!legacy("IHmdSystem_001", &code) && code == vr::VRInitError_Init_InterfaceNotFound);
    auto *core = static_cast<vr::IVRClientCore *>(factory("IVRClientCore_003", &code));
    assert(core && code == vr::VRInitError_None);
    assert(std::string_view(vr::IVRCompositor_Version) == "IVRCompositor_028");
    auto error = vr::VRInitError_Unknown;
    auto *comp = static_cast<vr::IVRCompositor *>(core->GetGenericInterface("IVRCompositor_028", &error));
    assert(comp && error == vr::VRInitError_None);
    assert(comp->GetVulkanInstanceExtensionsRequired(nullptr, 0) == 1);
    char empty = 'x';
    assert(comp->GetVulkanInstanceExtensionsRequired(&empty, 1) == 1 && empty == '\0');
    if (argc == 3) {
        assert(dlclose(lib) == 0);
        std::puts("Proton loader exports and IVRCompositor_028 passed");
        return 0;
    }

    // Do not inherit a live headset socket. Initially the probe must fail.
    char temp[] = "/tmp/pico-proton-XXXXXX";
    assert(mkdtemp(temp) && setenv("HOME", temp, 1) == 0);
    const auto root = std::filesystem::path(temp);
    const auto dir = root / ".local/share/pico-connect-linux";
    std::filesystem::create_directories(dir);
    assert(!core->BIsHmdPresent());
    assert(core->Init(vr::VRApplication_Background, nullptr) == vr::VRInitError_Init_HmdNotFound);

    // A listening socket, with no pose packets, is enough for the background probe.
    const int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    assert(fd >= 0);
    sockaddr_un address{};
    address.sun_family = AF_UNIX;
    const auto path = (dir / "native-openvr-tracking.sock").string();
    assert(path.size() < sizeof(address.sun_path));
    std::memcpy(address.sun_path, path.c_str(), path.size() + 1);
    assert(bind(fd, reinterpret_cast<sockaddr *>(&address),
                offsetof(sockaddr_un, sun_path) + path.size() + 1) == 0);
    assert(listen(fd, 2) == 0);
    assert(core->Init(vr::VRApplication_Background, nullptr) == vr::VRInitError_None);
    assert(core->BIsHmdPresent());
    pollfd probe{fd, POLLIN, 0};
    assert(poll(&probe, 1, 120) == 0);  // No tracker may consume the socket.
    core->Cleanup();
    close(fd);
    std::filesystem::remove_all(root);
    assert(dlclose(lib) == 0);
    std::puts("Proton loader exports, IVRCompositor_028 and background probe passed");
}
