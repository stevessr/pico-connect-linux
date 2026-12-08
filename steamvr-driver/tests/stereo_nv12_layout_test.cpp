#include "../stereo_nv12_layout.h"
#include <cassert>
#include <cstdint>
#include <vector>

using pico_nv12::MakeStereoLayout;
static_assert(!MakeStereoLayout(0,2));
static_assert(!MakeStereoLayout(5,4));
static_assert(!MakeStereoLayout(4,5));
static_assert(!MakeStereoLayout(16384,16384));
static_assert(MakeStereoLayout(2648,2648).pitch==2688);
static_assert(MakeStereoLayout(2648,2648).bytes==uint64_t(2688)*2648*3);

static void check(uint32_t w,uint32_t h) {
    const auto l=MakeStereoLayout(w,h);
    assert(l && l.bytes==uint64_t(l.eye_words)*8u);
    const uint32_t row=l.pitch/4u;
    std::vector<uint8_t> writes(l.bytes/4u,0);
    for(uint32_t eye=0;eye<2;++eye) {
        const uint32_t base=eye*l.eye_words;
        auto mark=[&](uint32_t at) {
            assert(at>=base && at<base+l.eye_words);
            assert(writes.at(at)==0);
            ++writes[at];
        };
        for(uint32_t y=0;y<h;y+=2)
            for(uint32_t x=0;x<w;x+=4) {
                mark(base+y*row+x/4);
                mark(base+(y+1)*row+x/4);
                mark(base+h*row+(y/2)*row+x/4);
            }
        for(uint32_t y=0;y<h+h/2;++y)
            for(uint32_t x=0;x<row;++x)
                assert(writes.at(base+y*row+x)==(x<(w+3)/4 ? 1 : 0));
    }
}
int main() {
    check(2,2); check(126,6); check(128,8); check(130,10);
    check(1324,1324); check(2648,2648); check(1920,1080);
}
