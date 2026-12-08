#pragma once
#include <algorithm>
#include <array>
#include <cmath>
#include <cstdint>
namespace pico_nv12 {
// Four blocks in ABBA order, 4 warm-up + 12 timed frames per block.
// No per-frame extra dispatch or synchronous timing query.
class TileTuner {
public:
    static constexpr unsigned kWarm=4,kMeasure=12,kBlock=kWarm+kMeasure,kTotal=4*kBlock;
    void Reset(){*this=TileTuner{};}
    bool Done()const{return frame_>=kTotal;}
    unsigned Choice()const{
        if(Done())return winner_;
        unsigned block=frame_/kBlock;
        return (block==1 || block==2)?1u:0u;
    }
    unsigned Frames()const{return frame_;}
    void Restore(unsigned choice,double a,double b){Reset();frame_=kTotal;winner_=choice;med_[0]=a;med_[1]=b;}
    double Median(unsigned i)const{return i<2?med_[i]:0;}
    bool Observe(double us) {
        if(Done()||!std::isfinite(us)||us<=0||us>1e6)return false;
        unsigned candidate=Choice(),offset=frame_%kBlock;
        if(offset>=kWarm)samples_[candidate][counts_[candidate]++]=us;
        if(++frame_!=kTotal)return false;
        for(unsigned i=0;i<2;++i){
            auto sorted=samples_[i];
            std::sort(sorted.begin(),sorted.end());
            med_[i]=(sorted[kMeasure-1]+sorted[kMeasure])*.5;
        }
        // Conservative minimum improvement: keep primary within 5%.
        winner_=med_[1]<med_[0]*.95?1u:0u;
        return true;
    }
private:
    unsigned frame_=0,winner_=0;
    unsigned counts_[2]{};
    std::array<double,2*kMeasure> samples_[2]{};
    double med_[2]{};
};
}
