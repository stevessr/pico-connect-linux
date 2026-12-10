#include "aadt.h"
#include <cassert>
using namespace pico_openvr;
int main() {
    assert(encoded_dimension(2160,1,false)==1472);
    assert(encoded_dimension(3840,1,true)==2112);
    assert(encoded_dimension(2592,0,false)==1280);
    assert(encoded_dimension(3840,0,true)==1600);
    for(const bool large:{false,true})
        for(uint32_t mode:{0u,1u,2u}) {
            float last=0;
            for(int i=0;i<=1000;i++) {
                const float x=i/1000.f;
                const float y=inverse_aadt(x,mode,large);
                assert(y>=last && y>=0 && y<=1);
                assert(std::abs(1-y-inverse_aadt(1-x,mode,large))<2e-5);
                last=y;
            }
        }
    assert((sample_axis(4,8,0.5f,1,2,false)==std::vector<uint32_t>{4,5,6,7}));
    assert((sample_axis(4,8,1,0.5f,2,false)==std::vector<uint32_t>{7,6,5,4}));
}
