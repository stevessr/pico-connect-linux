#pragma once
#include <cstdint>
#include <cmath>
namespace pico_nv12 {
// Vulkan timestamps wrap at the queue family's timestampValidBits.
inline double TimestampMicros(uint64_t begin,uint64_t end,uint32_t bits,double period_ns) {
    if(!bits||bits>64||!std::isfinite(period_ns)||period_ns<=0)return -1;
    const uint64_t mask=bits==64?~uint64_t(0):(uint64_t(1)<<bits)-1;
    return double((end-begin)&mask)*period_ns/1000.0;
}
}
