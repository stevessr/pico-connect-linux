#include "../external_timeline_slot.h"
#include "../cuda_timeline_abi.h"
#include <cassert>
int main(){
    pico_nv12::ExternalTimelineSlot slots[2]{};
    for(unsigned i=0;i<1000;++i){
        auto& s=slots[i%2];auto next=s.NextReady();
        assert(next%2==1 && next>s.WaitBeforeWrite());
        s.Submitted(next);assert(s.WaitBeforeWrite()==0);
        assert(!s.Returned(next+3));
        if(i%7!=0){assert(s.Returned(next+1));assert(s.WaitBeforeWrite()==next+1);}
    }
    assert(slots[0].submitted==999&&slots[1].submitted==999);
}
