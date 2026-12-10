#include "../vr_perf_options.h"
#include <cassert>
#include <map>
#include <string>
int main(){
    std::map<std::string,std::string> env;
    auto load=[&]{return pico_nv12::PerfOptions::Load([&](const char* k)->const char*{
        auto i=env.find(k);return i==env.end()?nullptr:i->second.c_str();
    });};
    auto o=load();assert(!o.fused&&!o.async&&!o.half&&!o.gpu_writer_wait&&o.pipeline_cache&&o.tune_cache);
    env["PICO_VR_PERF_PROFILE"]="balanced";o=load();
    assert(o.fused&&o.async&&o.lut&&o.specialize&&o.joint&&o.tune&&o.gpu_writer_wait&&!o.deferred&&!o.half&&!o.external);
    env["PICO_VR_PERF_PROFILE"]="latency";o=load();assert(o.deferred&&o.early&&o.nonblocking&&o.gpu_writer_wait);
    env["PICO_VR_DEFERRED_CAPTURE"]="0";env["PICO_VR_ASYNC_NVENC"]="0";env["PICO_VR_AUTOTUNE_VARIANTS"]="0";
    env["PICO_VR_GPU_WRITER_WAIT"]="0";
    o=load();assert(!o.deferred&&!o.early&&!o.async&&!o.joint&&!o.tune&&!o.gpu_writer_wait);
    env["PICO_VR_FP16_SAMPLING"]="1";env["PICO_VR_TUNE_CACHE"]="0";
    o=load();assert(o.half&&!o.tune_cache);
    env.clear();env["PICO_VR_PERF_PROFILE"]="unknown";o=load();assert(!o.fused&&!o.deferred&&!o.gpu_writer_wait);
    env.clear();
    auto load_file=[&](const char* fp){return pico_nv12::PerfOptions::Load([&](const char* k)->const char*{
        auto i=env.find(k);return i==env.end()?nullptr:i->second.c_str();
    },fp);};
    o=load_file("balanced");assert(o.fused&&o.async&&o.gpu_writer_wait&&!o.deferred);
    env["PICO_VR_PERF_PROFILE"]="legacy";
    o=load_file("latency");assert(!o.fused&&!o.deferred&&!o.gpu_writer_wait);
}
