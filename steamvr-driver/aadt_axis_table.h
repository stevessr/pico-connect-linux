#pragma once
#include <cstdint>
#include <cmath>
namespace pico_nv12 {
constexpr uint32_t kAxisMax=16384; // max width + height at 8192 per axis
constexpr uint32_t kAxisBytes=kAxisMax*sizeof(float);
struct AxisKey {
    uint32_t w=0,h=0,mode=0,large=0;
    float gx=0,gy=0;
    static AxisKey Make(uint32_t w,uint32_t h,uint32_t mode,uint32_t large,float gx,float gy) {
        if(!w||!h||w>8192||h>8192)return {};
        // Fixed and plain modes do not depend on gaze; plain also ignores large.
        if(mode!=0){gx=gy=0;}
        if(mode==2)large=0;
        if(!std::isfinite(gx)||!std::isfinite(gy))return {};
        return {w,h,mode,large,gx,gy};
    }
    bool Valid()const{return w!=0 && h!=0;}
    bool operator==(const AxisKey& other)const{
        return w==other.w&&h==other.h&&mode==other.mode&&large==other.large&&gx==other.gx&&gy==other.gy;
    }
};
constexpr uint32_t AxisTapCount(float footprint,unsigned quality) {
    const uint32_t n=footprint<=1.25f?1:footprint<=2.75f?2:4;
    const uint32_t cap=quality==0?4:quality==1?3:2;
    return n<cap?n:cap;
}
}
