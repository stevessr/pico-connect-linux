#include "../tile_tuner.h"
#include <cassert>
#include <limits>
int main(){
    using pico_nv12::TileTuner;
    TileTuner t;
    assert(!t.Observe(std::numeric_limits<double>::quiet_NaN()));
    assert(t.Frames()==0);
    unsigned counts[2]{};
    for(unsigned i=0;i<TileTuner::kTotal;++i){
        unsigned c=t.Choice();++counts[c];
        double v=c?800:1000;
        // Huge switch warm-up cost and outliers must not select the wrong winner.
        if(i%TileTuner::kBlock<TileTuner::kWarm)v=50000;
        else if(i%TileTuner::kBlock==TileTuner::kWarm)v=90000;
        assert(t.Observe(v)==(i+1==TileTuner::kTotal));
    }
    assert(counts[0]==32&&counts[1]==32);
    assert(t.Done()&&t.Choice()==1&&t.Median(0)==1000&&t.Median(1)==800);
    t.Reset();
    for(unsigned i=0;i<TileTuner::kTotal;++i)t.Observe(t.Choice()?970:1000);
    assert(t.Done()&&t.Choice()==0);
    t.Reset();
    for(unsigned i=0;i<TileTuner::kTotal;++i)t.Observe(t.Choice()?1100:1000);
    assert(t.Done()&&t.Choice()==0);
}
