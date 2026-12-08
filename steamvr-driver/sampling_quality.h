#pragma once
#include <algorithm>
#include <cmath>
#include <cstdint>
namespace pico_nv12 {
// Slow, bounded adaptation, only on opt-in single-layer fused frames.
// Budget reserves most of the display interval for the game and encoder.
class SamplingQuality {
public:
    void Reset(){*this=SamplingQuality{};}
    unsigned Level()const{return level_;}
    double AverageUs()const{return ema_;}
    bool Observe(double us,double frame_us) {
        if(!std::isfinite(us)||!std::isfinite(frame_us)||us<0||frame_us<=0||us>1e6)return false;
        ema_=samples_?ema_*.875+us*.125:us;
        if(samples_<32)++samples_;
        if(cooldown_){--cooldown_;return false;}
        if(samples_<16)return false;
        // Do not react to a single spike; recovery is intentionally slower.
        high_=ema_>frame_us*.30?high_+1:0;
        low_=ema_<frame_us*.18?low_+1:0;
        if(high_>=12 && level_<2){++level_;Changed();return true;}
        if(low_>=120 && level_>0){--level_;Changed();return true;}
        // Bound counters in indefinitely steady extreme conditions.
        high_=std::min(high_,12u);low_=std::min(low_,120u);
        return false;
    }
private:
    void Changed(){high_=low_=0;cooldown_=90;samples_=0;ema_=0;}
    unsigned level_=0,samples_=0,high_=0,low_=0,cooldown_=0;
    double ema_=0;
};
}
