// Included inside anonymous namespace in driver_pico_linux.cpp.
// SteamVR per-texture Vulkan timeline semaphore reader (learned from Valve's driver_vrlink.so
// & ALVR PR #3425 SteamVrSync.h). On NVIDIA Linux, OPAQUE_FD shared images carry no implicit
// dma-buf fence, so waiting on SteamVR's per-texture timeline semaphore synchronizes our
// Vulkan AADT read to the exact microsecond VRChat/vrcompositor finishes drawing each eye.
class SteamVrSync {
public:
    static constexpr size_t kStateSize = 0x48;
    static constexpr size_t kImageSemaphoreOffset = 0x40;

    static uint32_t Crc32(const char* data, size_t len) {
        uint32_t crc = 0xffffffffu;
        for (size_t i = 0; i < len; ++i) {
            crc ^= static_cast<uint8_t>(data[i]);
            for (int b = 0; b < 8; ++b) {
                crc = (crc >> 1) ^ (0xedb88320u & (0u - (crc & 1u)));
            }
        }
        return ~crc;
    }

    uint64_t SemaphoreOf(uint64_t texture_handle) {
        if (texture_handle == 0) return 0;
        std::lock_guard<std::mutex> lk(mu_);
        auto it = sem_of_.find(texture_handle);
        if (it != sem_of_.end()) return it->second;
        const volatile uint8_t* st = StateLocked(texture_handle);
        if (!st) return 0;
        uint64_t sem = __atomic_load_n(
            reinterpret_cast<const volatile uint64_t*>(st + kImageSemaphoreOffset), __ATOMIC_ACQUIRE);
        if (sem != 0) {
            sem_of_[texture_handle] = sem;
        }
        return sem;
    }

    bool Value(uint64_t sem_handle, uint64_t* out_val) {
        if (sem_handle == 0 || !out_val) return false;
        std::lock_guard<std::mutex> lk(mu_);
        const volatile uint8_t* st = StateLocked(sem_handle);
        if (!st) return false;
        *out_val = __atomic_load_n(reinterpret_cast<const volatile uint64_t*>(st), __ATOMIC_ACQUIRE);
        return true;
    }

    int DupFd(uint64_t sem_handle) {
        if (sem_handle == 0) return -1;
        std::lock_guard<std::mutex> lk(mu_);
        auto it = fds_.find(sem_handle);
        if (it == fds_.end()) {
            auto* ipc = vr::VRIPCResourceManager();
            if (!ipc) return -1;
            uint64_t ipc_handle = 0;
            int fd = -1;
            if (!ipc->RefResource(sem_handle, &ipc_handle)) {
                return -1;
            }
            if (!ipc->ReceiveSharedFd(ipc_handle, &fd) || fd < 0) {
                if (fd >= 0) ::close(fd);
                ipc->UnrefResource(sem_handle);
                return -1;
            }
            it = fds_.emplace(sem_handle, fd).first;
        }
        return (it->second >= 0) ? ::dup(it->second) : -1;
    }

    uint64_t ForgetTexture(uint64_t tex_handle) {
        std::lock_guard<std::mutex> lk(mu_);
        uint64_t sem_out = 0;
        auto sit = sem_of_.find(tex_handle);
        if (sit != sem_of_.end()) {
            sem_out = sit->second;
            sem_of_.erase(sit);
            // Several images can share a timeline semaphore. Retire it only
            // after the last known texture association has been removed.
            const bool still_used=std::any_of(sem_of_.begin(),sem_of_.end(),
                [sem_out](const auto& entry){return entry.second==sem_out;});
            if(still_used){
                UnmapLocked(tex_handle);
                return 0;
            }
            UnmapLocked(sem_out);
            auto fit = fds_.find(sem_out);
            if (fit != fds_.end()) {
                if (fit->second >= 0) {
                    ::close(fit->second);
                    if (auto* ipc = vr::VRIPCResourceManager()) {
                        ipc->UnrefResource(sem_out);
                    }
                }
                fds_.erase(fit);
            }
        }
        UnmapLocked(tex_handle);
        return sem_out;
    }

    void ForgetAll() {
        std::lock_guard<std::mutex> lk(mu_);
        auto* ipc = vr::VRIPCResourceManager();
        for (auto& [sem, fd] : fds_) {
            if (fd >= 0) {
                ::close(fd);
                if (ipc) ipc->UnrefResource(sem);
            }
        }
        fds_.clear();
        for (auto& [h, ptr] : states_) {
            if (ptr) ::munmap(const_cast<void*>(static_cast<const volatile void*>(ptr)), kStateSize);
        }
        states_.clear();
        sem_of_.clear();
    }

private:
    std::mutex mu_;
    std::unordered_map<uint64_t, const volatile uint8_t*> states_;
    std::unordered_map<uint64_t, uint64_t> sem_of_;
    std::unordered_map<uint64_t, int> fds_;

    void UnmapLocked(uint64_t handle) {
        auto it = states_.find(handle);
        if (it != states_.end()) {
            if (it->second) ::munmap(const_cast<void*>(static_cast<const volatile void*>(it->second)), kStateSize);
            states_.erase(it);
        }
    }

    const volatile uint8_t* StateLocked(uint64_t handle) {
        auto it = states_.find(handle);
        if (it != states_.end()) return it->second;
        char name[96];
        std::snprintf(name, sizeof(name), "VR_CompositorResourceState_%llx_0_%u",
                      static_cast<unsigned long long>(handle), static_cast<unsigned>(::getpid()));
        char path[96];
        std::snprintf(path, sizeof(path), "/dev/shm/u%u-Shm_%x",
                      static_cast<unsigned>(::getuid()), Crc32(name, std::strlen(name)));
        int fd = ::open(path, O_RDONLY | O_CLOEXEC);
        if (fd < 0) return nullptr;
        void* map = ::mmap(nullptr, kStateSize, PROT_READ, MAP_SHARED, fd, 0);
        ::close(fd);
        if (map == MAP_FAILED) return nullptr;
        auto* ptr = static_cast<const volatile uint8_t*>(map);
        states_[handle] = ptr;
        return ptr;
    }
};

inline bool IsPidVrCompositor(uint32_t pid) {
    char path[48];
    std::snprintf(path, sizeof(path), "/proc/%u/comm", pid);
    FILE* f = std::fopen(path, "r");
    if (!f) return false;
    char buf[32]{};
    bool is_comp = false;
    if (std::fgets(buf, sizeof(buf), f)) {
        is_comp = (std::strncmp(buf, "vrcompositor", 12) == 0);
    }
    std::fclose(f);
    return is_comp;
}

// Convert quaternion [x, y, z, w] to row-major 3x3 rotation matrix matching OpenVR HmdMatrix34_t.
inline void QuatXyzwToMat33(const float q[4], float m[3][3]) {
    float x = q[0], y = q[1], z = q[2], w = q[3];
    const float n2 = x * x + y * y + z * z + w * w;
    if (n2 > 1e-8f) {
        const float inv = 1.0f / std::sqrt(n2);
        x *= inv; y *= inv; z *= inv; w *= inv;
    } else {
        x = 0.0f; y = 0.0f; z = 0.0f; w = 1.0f;
    }
    const float xx = x * x, yy = y * y, zz = z * z;
    const float xy = x * y, xz = x * z, yz = y * z;
    const float wx = w * x, wy = w * y, wz = w * z;
    m[0][0] = 1.0f - 2.0f * (yy + zz);
    m[0][1] = 2.0f * (xy - wz);
    m[0][2] = 2.0f * (xz + wy);
    m[1][0] = 2.0f * (xy + wz);
    m[1][1] = 1.0f - 2.0f * (xx + zz);
    m[1][2] = 2.0f * (yz - wx);
    m[2][0] = 2.0f * (xz - wy);
    m[2][1] = 2.0f * (yz + wx);
    m[2][2] = 1.0f - 2.0f * (xx + yy);
}

// OpenVR IPC resource manager _004 adds bDepthStencil and bMutable.
 // Resolve the signature at compile time, never cast across interface ABIs.
template<class IPC>
static bool NewSharedColorImage(IPC* ipc, uint32_t format, uint32_t width,
                                uint32_t height, uint32_t usage,
                                vr::SharedTextureHandle_t* handle) {
    if constexpr (requires {
        ipc->NewSharedVulkanImage(format,width,height,true,false,false,false,false,
                                  1u,1u,0u,usage,handle);
    }) {
        // Renderable color image: no mapping, depth/stencil, compute or mutable format.
        return ipc->NewSharedVulkanImage(format,width,height,true,false,false,false,false,
                                         1u,1u,0u,usage,handle);
    } else {
        return ipc->NewSharedVulkanImage(format,width,height,true,false,false,
                                         1u,1u,0u,usage,handle);
    }
}

