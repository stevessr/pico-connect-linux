#include "../tile_tuner.h"
#include <cassert>
#include <limits>
int main(){
    using pico_nv12::TileTuner;
    TileTuner t;t.Reset(15);
    assert(t.Total()==128);
    unsigned counts[4]{};
    while(!t.Done()){
        unsigned c=t.Choice();++counts[c];
        const double speed[4]{1000,850,900,700};
        t.Observe(speed[c]);
    }
    for(unsigned n:counts)assert(n==32);
    assert(t.Choice()==3&&t.BestAlternate()==700&&t.Median(2)==900);
    t.Reset(5);assert(t.Total()==64);
    while(!t.Done())t.Observe(t.Choice()==2?800:1000);
    assert(t.Choice()==2);
    t.Reset(9);t.Restore(3,1000,800);assert(t.Done()&&t.Choice()==3);
    t.Reset(15);
    while(!t.Done())t.Observe(t.Choice()?960:1000);
    assert(t.Choice()==0&&t.BestAlternate()==960);
}
