#pragma once
#include <cstdlib>
#include <cstring>
namespace pico_nv12 {
// Snapshot once per Vulkan initialization. Explicit 0/1 flags override presets.
struct PerfOptions {
    const char* name="legacy";
    bool fused=false,async=false,timing=false,lut=false,specialize=false,joint=false;
    bool half=false,warp=false,wide=false,axis=false,merge=false,adaptive=false;
    bool strict=false,nonblocking=false,early=false,deferred=false,external=false,copy=false,tune=false;
    bool gpu_writer_wait=false;
    bool pipeline_cache=true,tune_cache=true;
    template<class Lookup>
    static PerfOptions Load(Lookup get,const char* file_profile=nullptr){
        PerfOptions o;
        const char* env_p=get("PICO_VR_PERF_PROFILE");
        const char* profile=(env_p&&env_p[0])?env_p:file_profile;
        const bool balanced=profile&&std::strcmp(profile,"balanced")==0;
        const bool latency=profile&&std::strcmp(profile,"latency")==0;
        if(balanced||latency){
            o.name=latency?"latency":"balanced";
            o.fused=o.async=o.timing=o.lut=o.specialize=o.joint=o.gpu_writer_wait=true;
            o.nonblocking=o.deferred=latency;
        }
        auto flag=[&](const char* key,bool& value){
            const char* v=get(key);
            if(!v)return;
            if(std::strcmp(v,"1")==0)value=true;
            else if(std::strcmp(v,"0")==0)value=false;
        };
        flag("PICO_VR_FUSED_NV12",o.fused);flag("PICO_VR_ASYNC_NVENC",o.async);
        flag("PICO_VR_GPU_TIMING",o.timing);flag("PICO_VR_AADT_LUT",o.lut);
        flag("PICO_VR_SPECIALIZE_AADT",o.specialize);flag("PICO_VR_AUTOTUNE_VARIANTS",o.joint);
        flag("PICO_VR_FP16_SAMPLING",o.half);flag("PICO_VR_WARP_COORD",o.warp);
        flag("PICO_VR_WIDE_WORKGROUP",o.wide);flag("PICO_VR_AXIS_SAMPLING",o.axis);
        flag("PICO_VR_MERGE_TAPS",o.merge);flag("PICO_VR_ADAPTIVE_SAMPLING",o.adaptive);
        flag("PICO_VR_STRICT_READ_HOLD",o.strict);flag("PICO_VR_NONBLOCKING_ENCODE",o.nonblocking);
        flag("PICO_VR_EARLY_TIMELINE_DISPATCH",o.early);flag("PICO_VR_DEFERRED_CAPTURE",o.deferred);
        flag("PICO_VR_EXTERNAL_TIMELINE",o.external);flag("PICO_VR_COPY_BITSTREAM",o.copy);
        flag("PICO_VR_AUTOTUNE",o.tune);flag("PICO_VR_GPU_WRITER_WAIT",o.gpu_writer_wait);
        flag("PICO_VR_PIPELINE_CACHE",o.pipeline_cache);
        flag("PICO_VR_TUNE_CACHE",o.tune_cache);
        if(o.deferred)o.early=true;
        if(o.joint)o.tune=true;
        return o;
    }
    static PerfOptions FromEnv(const char* file_profile=nullptr){
        return Load([](const char* k){return std::getenv(k);},file_profile);
    }
};
}
