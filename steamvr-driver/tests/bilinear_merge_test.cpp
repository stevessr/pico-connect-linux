#include <algorithm>
#include <array>
#include <cassert>
#include <cmath>
#include <random>
// CPU reference of the bilinear-cell merge. Hardware interpolation has
// implementation-dependent subtexel precision, so this checks the math only.
static int cell(double u,int size){return int(std::floor(std::clamp(u,0.,1.)*size-.5));}
static double sample(const std::array<double,16>& data,double u){
    double t=std::clamp(u,0.,1.)*16-.5;
    int i=int(std::floor(t));double f=t-i;
    return data[std::clamp(i,0,15)]*(1-f)+data[std::clamp(i+1,0,15)]*f;
}
int main(){
    std::mt19937 rng(42);std::uniform_real_distribution<double> uv(-.2,1.2),step(-.5,.5),val(0,1);
    for(int iter=0;iter<10000;++iter){
        std::array<double,16> tex{};for(auto& p:tex)p=val(rng);
        double center=uv(rng),delta=step(rng);
        for(int count=1;count<=4;++count){
            double ref=0,merged=0;
            auto tap=[&](int i){return std::clamp(center+delta*((i+.5)/count-.5),0.,1.);};
            for(int i=0;i<count;++i)ref+=sample(tex,tap(i));
            for(int i=0;i<count;){
                double a=tap(i),b=tap(i+1);
                bool same=i+1<count&&cell(a,16)==cell(b,16);
                merged+=same?2*sample(tex,(a+b)*.5):sample(tex,a);
                i+=same?2:1;
            }
            assert(std::abs(ref-merged)<1e-10);
        }
    }
}
