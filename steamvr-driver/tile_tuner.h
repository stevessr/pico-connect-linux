#pragma once
#include <algorithm>
#include <array>
#include <cmath>
#include <cstdint>
namespace pico_nv12 {
// Forward/reverse blocks reduce temporal drift. Candidate bit 0 toggles
// geometry; bit 1 toggles subgroup implementation. Precision stays fixed.
class TileTuner {
public:
    static constexpr unsigned kWarm=4,kMeasure=12,kBlock=kWarm+kMeasure,kTotal=4*kBlock;
    void Reset(unsigned mask=3){
        *this=TileTuner{};
        mask_=(mask&15u)|1u;
        count_=0;
        for(unsigned i=0;i<4;++i)if(mask_&(1u<<i))order_[count_++]=i;
    }
    unsigned Total()const{return 2*count_*kBlock;}
    bool Done()const{return frame_>=Total();}
    unsigned Choice()const{
        if(Done())return winner_;
        unsigned block=frame_/kBlock;
        return order_[block<count_?block:2*count_-1-block];
    }
    unsigned Frames()const{return frame_;}
    void Restore(unsigned choice,double a,double b){
        frame_=Total();winner_=choice;med_[0]=a;best_alt_=b;
        if(choice)med_[choice]=b;
    }
    double Median(unsigned i)const{return i<4?med_[i]:0;}
    double BestAlternate()const{return best_alt_;}
    bool Observe(double us) {
        if(Done()||!std::isfinite(us)||us<=0||us>1e6)return false;
        unsigned candidate=Choice(),offset=frame_%kBlock;
        if(offset>=kWarm)samples_[candidate][counts_[candidate]++]=us;
        if(++frame_!=Total())return false;
        for(unsigned i=0;i<4;++i)if(mask_&(1u<<i)){
            auto sorted=samples_[i];
            std::sort(sorted.begin(),sorted.end());
            med_[i]=(sorted[kMeasure-1]+sorted[kMeasure])*.5;
        }
        unsigned best=0;
        for(unsigned i=1;i<4;++i)if(mask_&(1u<<i)){
            if(!best||med_[i]<med_[best])best=i;
        }
        best_alt_=best?med_[best]:med_[0];
        winner_=best&&best_alt_<med_[0]*.95?best:0;
        return true;
    }
private:
    unsigned frame_=0,winner_=0,mask_=3,count_=2;
    unsigned order_[4]{0,1,0,0},counts_[4]{};
    std::array<double,2*kMeasure> samples_[4]{};
    double med_[4]{},best_alt_=0;
};
}
