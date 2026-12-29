#pragma once
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <strings.h>
#include <string>
namespace pico_nv12 {
// Snapshot once per Vulkan initialization. Explicit 0/1 flags override presets.
struct PerfOptions {
    const char* name="legacy";
    bool fused=false,async=false,timing=false,lut=false,specialize=false,joint=false;
    bool half=false,warp=false,wide=false,axis=false,merge=false,adaptive=false;
    bool strict=false,nonblocking=false,early=false,deferred=false,external=false,copy=false,tune=false;
    bool pipeline_cache=true,tune_cache=true;
    int cuda_sched=-1; // -1=driver default, 0=auto, 1=spin, 2=yield, 4=blocking
    template<class Lookup>
    static PerfOptions Load(Lookup get){
        PerfOptions o;
        const char* profile=get("PICO_VR_PERF_PROFILE");
        const bool balanced=profile&&std::strcmp(profile,"balanced")==0;
        const bool latency=profile&&std::strcmp(profile,"latency")==0;
        if(balanced||latency){
            o.name=latency?"latency":"balanced";
            o.fused=o.async=o.timing=o.lut=o.specialize=o.joint=true;
            o.axis=true;
            o.nonblocking=o.deferred=latency;
            o.cuda_sched=latency?0:4; // blocking sync on balanced avoids ~34% P-core RT spin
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
        flag("PICO_VR_AUTOTUNE",o.tune);flag("PICO_VR_PIPELINE_CACHE",o.pipeline_cache);
        flag("PICO_VR_TUNE_CACHE",o.tune_cache);
        if(const char* sched=get("PICO_VR_CUDA_SCHED")){
            if(std::strcmp(sched,"auto")==0)o.cuda_sched=0;
            else if(std::strcmp(sched,"spin")==0)o.cuda_sched=1;
            else if(std::strcmp(sched,"yield")==0)o.cuda_sched=2;
            else if(std::strcmp(sched,"blocking")==0)o.cuda_sched=4;
        }
        if(o.deferred)o.early=true;
        if(o.joint)o.tune=true;
        return o;
    }
    static PerfOptions FromEnv(){return Load([](const char* k)->const char*{return std::getenv(k);});}
    // Server-managed profile: `~/.local/share/pico-connect-linux/vr-perf-profile` (one
    // `key=value` per line, `profile=balanced|latency` selects a preset). Environment
    // variables keep priority so manual experiments always win.
    static PerfOptions FromEnvOrFile(){
        struct KV{char k[260];char v[260];};
        static const unsigned kMaxKvs=24;
        static KV kvs[kMaxKvs];
        static unsigned kv_count=0;
        static bool loaded=false;
        if(!loaded){
            loaded=true;
            const char* home=std::getenv("HOME");
            if(home){
                std::string path=std::string(home)+"/.local/share/pico-connect-linux/vr-perf-profile";
                FILE* fp=std::fopen(path.c_str(),"r");
                if(fp){
                    char line[256];
                    while(kv_count<kMaxKvs&&std::fgets(line,sizeof(line),fp)){
                        char* end=std::strchr(line,'\n');
                        if(end)*end=0;
                        end=std::strchr(line,'\r');
                        if(end)*end=0;
                        char* eq=std::strchr(line,'=');
                        char* key=line;
                        const char* value="1";
                        if(eq){*eq=0;value=eq+1;}
                        // Trim leading spaces; skip comments (#) and empties.
                        while(*key==' ')++key;
                        if(*key==0||*key=='#')continue;
                        KV& dst=kvs[kv_count++];
                        std::snprintf(dst.k,sizeof(dst.k),"%s",key);
                        std::snprintf(dst.v,sizeof(dst.v),"%s",value);
                    }
                    std::fclose(fp);
                }
            }
        }
        return Load([](const char* k)->const char*{
            const char* env=std::getenv(k);
            if(env)return env;
            // Accept bare, lower-case aliases (`fused=1`, `async_nvenc=0`, `profile=balanced`).
            for(unsigned i=0;i<kv_count;++i){
                if(std::strcmp(kvs[i].k,k)==0)return (const char*)kvs[i].v;
                if(std::strncmp(k,"PICO_VR_",8)==0&&
                    strcasecmp(kvs[i].k,k+8)==0)return (const char*)kvs[i].v;
            }
            // Short aliases for the long PICO_VR_* flag names.
            static const struct{const char* short_key;const char* full_key;} aliases[]={
                {"fused","PICO_VR_FUSED_NV12"},{"async","PICO_VR_ASYNC_NVENC"},
                {"timing","PICO_VR_GPU_TIMING"},{"lut","PICO_VR_AADT_LUT"},
                {"specialize","PICO_VR_SPECIALIZE_AADT"},{"joint","PICO_VR_AUTOTUNE_VARIANTS"},
                {"half","PICO_VR_FP16_SAMPLING"},{"warp","PICO_VR_WARP_COORD"},
                {"wide","PICO_VR_WIDE_WORKGROUP"},{"axis","PICO_VR_AXIS_SAMPLING"},
                {"merge","PICO_VR_MERGE_TAPS"},{"adaptive","PICO_VR_ADAPTIVE_SAMPLING"},
                {"strict","PICO_VR_STRICT_READ_HOLD"},{"nonblocking","PICO_VR_NONBLOCKING_ENCODE"},
                {"early","PICO_VR_EARLY_TIMELINE_DISPATCH"},{"deferred","PICO_VR_DEFERRED_CAPTURE"},
                {"external","PICO_VR_EXTERNAL_TIMELINE"},{"copy","PICO_VR_COPY_BITSTREAM"},
                {"tune","PICO_VR_AUTOTUNE"},
            };
            for(const auto& a:aliases){
                if(std::strcmp(k,a.full_key)==0){
                    for(unsigned i=0;i<kv_count;++i){
                        if(strcasecmp(kvs[i].k,a.short_key)==0)return (const char*)kvs[i].v;
                    }
                }
            }
            if(std::strcmp(k,"PICO_VR_PERF_PROFILE")==0){
                for(unsigned i=0;i<kv_count;++i){
                    if(strcasecmp(kvs[i].k,"profile")==0)return (const char*)kvs[i].v;
                }
            }
            return (const char*)nullptr;
        });
    }
};
}
