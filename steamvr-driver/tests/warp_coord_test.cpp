#include <cassert>
#include <array>
#include <cstdint>
int main(){
    for(unsigned wx:{8u,16u}){
        unsigned wy=64/wx,rows=32/wx;
        std::array<unsigned,64> seen{};
        for(unsigned sg=0;sg<2;++sg)for(unsigned lane=0;lane<32;++lane){
            unsigned idx=sg*32+lane,x=idx%wx,y=idx/wx;
            assert(y<wy);
            ++seen[y*wx+x];
            for(unsigned k=0;k<4;++k){
                unsigned src=x*4+k;
                assert(src<wx*4);
                assert(src%32+(src>=32?32:0)==src);
            }
            for(unsigned k=0;k<2;++k){
                unsigned src=(y%rows)*2+k;
                assert(src<32);
                assert(sg*rows*2+src==y*2+k);
            }
        }
        for(auto n:seen)assert(n==1);
    }
}
