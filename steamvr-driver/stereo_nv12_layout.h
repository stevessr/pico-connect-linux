#pragma once
#include <cstdint>

namespace pico_nv12 {
// Vulkan 1.0 guarantees at least 128 MiB maxStorageBufferRange.
// Use 128-byte pitch alignment and bound the complete stereo descriptor.
struct StereoLayout {
    uint32_t pitch=0;
    uint32_t eye_words=0;
    uint64_t bytes=0;
    constexpr explicit operator bool() const { return pitch!=0; }
};
constexpr StereoLayout MakeStereoLayout(uint32_t w,uint32_t h) {
    if (!w || !h || ((w|h)&1u) || w>16384u || h>16384u) return {};
    const uint32_t pitch=(w+127u)&~127u;
    const uint64_t bytes=uint64_t(pitch)*h*3u;
    if (bytes>128ULL*1024u*1024u) return {};
    return {pitch,static_cast<uint32_t>(bytes/8u),bytes};
}
} // namespace pico_nv12
