#include "../vr_perf_options.h"
#include <cassert>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <map>
#include <string>
#include <sys/wait.h>
#include <unistd.h>
int main(){
    std::map<std::string,std::string> env;
    auto load=[&]{return pico_nv12::PerfOptions::Load([&](const char* k)->const char*{
        auto i=env.find(k);return i==env.end()?nullptr:i->second.c_str();
    });};
    auto o=load();assert(!o.fused&&!o.async&&!o.half&&o.pipeline_cache&&o.tune_cache);
    env["PICO_VR_PERF_PROFILE"]="balanced";o=load();
    assert(o.fused&&o.async&&o.lut&&o.specialize&&o.joint&&o.tune&&o.axis&&o.cuda_sched==4&&!o.deferred&&!o.half&&!o.external);
    env["PICO_VR_PERF_PROFILE"]="latency";o=load();assert(o.deferred&&o.early&&o.nonblocking&&o.axis&&o.cuda_sched==0);
    env["PICO_VR_CUDA_SCHED"]="yield";o=load();assert(o.cuda_sched==2);
    env.erase("PICO_VR_CUDA_SCHED");
    env["PICO_VR_DEFERRED_CAPTURE"]="0";env["PICO_VR_ASYNC_NVENC"]="0";env["PICO_VR_AUTOTUNE_VARIANTS"]="0";
    o=load();assert(!o.deferred&&!o.early&&!o.async&&!o.joint&&!o.tune);
    env["PICO_VR_FP16_SAMPLING"]="1";env["PICO_VR_TUNE_CACHE"]="0";
    o=load();assert(o.half&&!o.tune_cache);
    env.clear();env["PICO_VR_PERF_PROFILE"]="unknown";o=load();assert(!o.fused&&!o.deferred);

    // File-backed profile (`vr-perf-profile`): each case runs in a forked child so the
    // one-shot file cache initializes fresh; the child exits with a pass/fail status.
    const char* home=std::getenv("HOME");
    assert(home);
    std::string dir=std::string(home)+"/.local/share/pico-connect-linux";
    assert(system(("mkdir -p '"+dir+"'").c_str())==0);
    std::string path=dir+"/vr-perf-profile";
    auto child=[&](const char* contents,const char* profile,bool fused,bool async,bool deferred){
        pid_t pid=fork();
        assert(pid>=0);
        if(pid==0){
            FILE* fp=std::fopen(path.c_str(),"w");
            if(!fp)_exit(2);
            std::fputs(contents,fp);
            std::fclose(fp);
            auto v=pico_nv12::PerfOptions::FromEnvOrFile();
            bool ok=std::strcmp(v.name,profile)==0 && v.fused==fused && v.async==async && v.deferred==deferred;
            std::remove(path.c_str());
            _exit(ok?0:1);
        }
        int status=0;waitpid(pid,&status,0);
        assert(WIFEXITED(status)&&WEXITSTATUS(status)==0);
    };
    child("legacy\n","legacy",false,false,false);
    child("profile=balanced\n","balanced",true,true,false);
    child("profile=balanced\nfused=0\nasync=1\n","balanced",false,true,false);
    child("profile=latency\n","latency",true,true,true);
    child("fused=1\n","legacy",true,false,false);
    std::remove(path.c_str());
}