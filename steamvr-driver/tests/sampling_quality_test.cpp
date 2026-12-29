#include "../sampling_quality.h"
#include <cassert>
#include <cmath>
#include <limits>
static float exact_srgb(float c){
    return c<0.0031308f?c*12.92f:1.055f*std::pow(c,1.0f/2.4f)-0.055f;
}
static float fast_srgb(float c){
    if(c<0.0031308f)return c*12.92f;
    float s1=std::sqrt(c),s2=std::sqrt(s1),s3=std::sqrt(s2);
    return 0.006262084f-0.016626239f*c+0.63305794f*s1+0.738502321f*s2-0.361215284f*s3;
}
int main(){
    // Verify 0-ULP 8-bit exact roundtrip across all 256 sRGB codes.
    for(int v=0;v<256;++v){
        float s=v/255.0f;
        float lin=s<=0.04045f?s/12.92f:std::pow((s+0.055f)/1.055f,2.4f);
        int got=int(std::lround(std::fmin(std::fmax(fast_srgb(lin),0.0f),1.0f)*255.0f));
        assert(got==v);
    }
    for(int i=0;i<=4096;++i){
        float c=i/4096.0f;
        assert(std::fabs(exact_srgb(c)-fast_srgb(c))<2.5e-4f);
    }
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
