#include "../sampling_quality.h"
#include <cassert>
#include <limits>
int main(){
    pico_nv12::SamplingQuality q;
    for(int i=0;i<100;++i)q.Observe(1000,11000);
    assert(q.Level()==0);
    q.Observe(9000,11000);assert(q.Level()==0);
    for(int i=0;i<200;++i)q.Observe(5000,11000);
    assert(q.Level()==2);
    for(int i=0;i<50;++i)q.Observe(1000,11000);
    assert(q.Level()==2);
    for(int i=0;i<500;++i)q.Observe(1000,11000);
    assert(q.Level()==0);
    q.Observe(std::numeric_limits<double>::quiet_NaN(),11000);
    assert(q.Level()==0);
    for(int i=0;i<200;++i)q.Observe(5000,11000);
    q.Reset();assert(q.Level()==0 && q.AverageUs()==0);
}
