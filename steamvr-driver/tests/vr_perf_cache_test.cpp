#include "../vr_perf_cache.h"
#include "../tile_tuner.h"
#include <cassert>
#include <limits>
int main(){
    using namespace pico_nv12;
    char dir[]="/tmp/pico-perf-test-XXXXXX";assert(::mkdtemp(dir));
    std::string path=std::string(dir)+"/tune";
    TuneCache c;TuneRecord r{};
    c.Load(path,123);assert(!c.Find(42,r));
    c.Store({42,1000,800,1,0});assert(c.Save());
    c.Load(path,123);assert(c.Find(42,r)&&r.choice==1&&r.primary==1000);
    TileTuner t;t.Restore(r.choice,r.primary,r.alternate);assert(t.Done()&&t.Choice()==1);
    c.Load(path,124);assert(!c.Find(42,r));
    c.Load(path,123);c.Store({43,1000,980,1,0});assert(!c.Find(43,r));
    c.Store({43,1000,std::numeric_limits<double>::quiet_NaN(),0,0});assert(!c.Find(43,r));
    for(uint64_t i=100;i<170;++i)c.Store({i,1000,980,0,0});
    assert(!c.Find(42,r)&&c.Find(169,r));assert(c.Save());
    assert(ReadCache(path,4).empty());
    c.Load(path,123);assert(c.Find(169,r));
    assert(WriteCache(path,"bad",3));c.Load(path,123);assert(!c.Find(169,r));
    ::unlink(path.c_str());::rmdir(dir);
}
