#pragma once
#include <cstdint>
namespace pico_nv12 {
// Per allocation. Producer signals odd values; consumer signals even values
// only after successful retirement. A dropped/unconsumed frame never creates
// an unsatisfiable return dependency.
struct ExternalTimelineSlot {
    uint64_t submitted=0;
    uint64_t returned=0;
    uint64_t NextReady()const{return submitted+2u-(submitted==0?1u:0u);}
    uint64_t WaitBeforeWrite()const{return returned;}
    void Submitted(uint64_t v){submitted=v;returned=0;}
    bool Returned(uint64_t v){
        if(!submitted || v!=submitted+1u)return false;
        returned=v;return true;
    }
};
}
