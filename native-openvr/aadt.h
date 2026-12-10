#pragma once
#include <algorithm>
#include <cmath>
#include <cstdint>
#include <vector>

namespace pico_openvr {
inline uint32_t encoded_dimension(uint32_t dim, uint32_t mode, bool large) {
    if (mode==1) return std::max(320u,((large?dim*11/20:dim*2/3)+63)&~63u);
    if (mode==0) return std::max(320u,((large?dim*5/12:dim/2)+31)&~63u);
    return dim;
}
inline float fixed_forward(float s) {
    if (s<0.25f) return 2*s*s;
    if (s>0.75f) return 1-2*(1-s)*(1-s);
    return (s-0.25f)*1.5f+0.125f;
}
inline float forward_at_mesh_node(unsigned i,bool large) {
    const float s=float(i==0?0:i==30?32:i+1)/32;
    const float v=fixed_forward(s);
    const float inner=large?1.6f:4.f/3;
    const float outer=large?0.64f:0.8f;
    return std::min(v,0.3125f)*outer
        +std::clamp(v-0.3125f,0.f,0.375f)*inner+std::max(v-0.6875f,0.f)*outer;
}
inline float inverse_aadt(float v,uint32_t mode,bool large) {
    // Matches the existing shader's centered gaze and the two fixed AADT curves.
    if (mode==2) return v;
    if (mode==1) {
        const float lo=large?2.f/11:0.125f, hi=1-lo;
        const float a=large?0.5809375f:0.5f;
        if (v<=lo) return std::sqrt(v*a);
        if (v>=hi) return 1-std::sqrt((1-v)*a);
        return (v-lo)*(large?0.55f:2.f/3)+(large?0.325f:0.25f);
    }
    for(unsigned i=1;i<=30;++i) {
        const float hi=forward_at_mesh_node(i,large);
        if(v<=hi || i==30) {
            const float lo=forward_at_mesh_node(i-1,large);
            const auto node=[](unsigned j){return float(j==0?0:j==30?32:j+1)/32;};
            return std::clamp(node(i-1)+(v-lo)/(hi-lo)*(node(i)-node(i-1)),0.f,1.f);
        }
    }
    return 1;
}
inline std::vector<uint32_t> sample_axis(uint32_t size,uint32_t input,float begin,float end,
                                          uint32_t mode,bool large) {
    std::vector<uint32_t> out(size);
    for(uint32_t i=0;i<size;++i) {
        const float t=inverse_aadt((i+0.5f)/size,mode,large);
        out[i]=std::min(input-1,uint32_t(std::clamp(begin+(end-begin)*t,0.f,1.f)*input));
    }
    return out;
}
}
