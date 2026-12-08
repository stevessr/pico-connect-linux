#include <algorithm>
#include <array>
#include <cassert>
#include <cmath>
#include <cstdint>

// CPU reference to compare the old linear and new binary mesh search and
// the fused shader's normalized workgroup mapping / source-over composition.
static float node(int i){return float(i==0?0:i==30?32:i+1)/32.0f;}
static float fixed(float s){
    if(s<.25f)return 2*s*s;
    if(s>.75f)return 1-2*(1-s)*(1-s);
    return (s-.25f)*1.5f+.125f;
}
static float warp(float u,float g,bool large){
    float n=g-.1875f,f=n+.375f;
    float outer=large?.64f:.8f,inner=large?1.6f:4.0f/3.0f;
    if(u<n)return u*outer;
    if(u<f)return n*outer+(u-n)*inner;
    return n*outer+.375f*inner+(u-f)*outer;
}
static float value(int i,float g,bool large){return warp(fixed(node(i)),g,large);}
static float lerp_node(float y,int lo,int hi,float g,bool large){
    float a=value(lo,g,large),b=value(hi,g,large);
    return std::clamp(node(lo)+(y-a)/std::max(b-a,1e-6f)*(node(hi)-node(lo)),0.0f,1.0f);
}
static float linear(float y,float g,bool large){
    for(int i=1;i<=30;++i)if(y<=value(i,g,large)||i==30)return lerp_node(y,i-1,i,g,large);
    return 1.0f;
}
static float binary(float y,float g,bool large){
    int lo=0,hi=30;
    for(int i=0;i<5&&hi-lo>1;++i){int m=(lo+hi)/2;if(y<=value(m,g,large))hi=m;else lo=m;}
    assert(hi-lo==1);
    return lerp_node(y,lo,hi,g,large);
}
static void check_axis(uint32_t size,uint32_t group){
    for(uint32_t start=0;start<size;start+=group){
        std::array<float,32> shared{};
        for(uint32_t k=0;k<group;++k)
            shared[k]=binary((float(std::min(start+k,size-1))+.5f)/size,.53f,true);
        for(uint32_t k=0;k<group;++k)
            assert(std::abs(shared[k]-linear((float(std::min(start+k,size-1))+.5f)/size,.53f,true))<1e-6f);
    }
}
int main(){
    for(bool large:{false,true})for(int g=0;g<=32;++g)for(int y=0;y<=4096;++y){
        float gaze=.375f+g*.25f/32,uv=float(y)/4096;
        assert(std::abs(linear(uv,gaze,large)-binary(uv,gaze,large))<1e-6f);
    }
    for(uint32_t size:{2u,126u,130u,1324u,2648u}){check_axis(size,32);check_axis(size,16);}
}
