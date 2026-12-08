#include "../frame_read_tracker.h"
#include <cassert>
int main(){
    pico_nv12::FrameReadTracker t;
    for(uint64_t i=1;i<10000;i+=3){
        t.Queue(i);t.Queue(i+1);
        t.Retire(i+1);
        assert(!t.CompleteThrough(i));assert(!t.CompleteThrough(i+1));
        t.Queue(i+2);t.Retire(i);
        assert(t.CompleteThrough(i+1));assert(!t.CompleteThrough(i+2));
        t.Retire(i+2);assert(t.CompleteThrough(i+2));
    }
    t.Queue(10001);t.Queue(10001);t.Retire(10001);assert(t.CompleteThrough(10001));
    t.Queue(10002);t.Clear();assert(t.CompleteThrough(10002));
}
