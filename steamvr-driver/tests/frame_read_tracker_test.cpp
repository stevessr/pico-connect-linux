#include "../frame_read_tracker.h"
#include <cassert>
int main(){
    using namespace std::chrono_literals;
    pico_nv12::FramePublication publication;
    publication.BeginEpoch(7);
    const uint64_t a=101,b=102;
    pico_nv12::FrameReadTracker reads;
    assert(publication.Publish(7,b));
    reads.Queue(b);
    assert(!publication.Publish(7,a)); // delayed publisher while B pending
    assert(!reads.CompleteThrough(b));
    reads.Retire(b);
    assert(!publication.Publish(7,a)); // cannot roll back an empty pending slot
    assert(!publication.Publish(7,b));
    assert(publication.Publish(7,103));
    publication.BeginEpoch(8);
    assert(!publication.Publish(7,104));
    assert(publication.Publish(8,1));
    assert(publication.Publish(9,1)); // swap-generation change
    assert(!publication.Publish(8,99));
    pico_nv12::CaptureCatchUp catch_up;
    reads.Queue(1); reads.Queue(2);
    assert(!catch_up.Yield(1,9,9ms,2,9,1ms,10ms)); // still fresh
    assert(!catch_up.Yield(1,9,12ms,2,10,1ms,10ms)); // another generation
    assert(!catch_up.Yield(1,9,12ms,2,9,9ms,10ms)); // also delayed
    assert(!catch_up.Yield(1,9,12ms,0,0,0ms,10ms)); // static final frame
    assert(catch_up.Yield(1,9,12ms,2,9,2ms,10ms));
    reads.Retire(1);
    assert(reads.CompleteThrough(1) && !reads.CompleteThrough(2));
    assert(!catch_up.Yield(2,9,12ms,3,9,2ms,10ms)); // prevent starvation
    reads.Retire(2);
    assert(reads.CompleteThrough(2));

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

    // FrameAgeBudget checks at 120 Hz, 90 Hz, and 72 Hz.
    const auto w120 = pico_nv12::FrameAgeBudget::WriterWait(8333333ns);
    const auto s120 = pico_nv12::FrameAgeBudget::EncodeStale(8333333ns);
    assert(w120 == 45ms && s120 == 65ms);

    const auto w90 = pico_nv12::FrameAgeBudget::WriterWait(11111111ns);
    const auto s90 = pico_nv12::FrameAgeBudget::EncodeStale(11111111ns);
    assert(w90 == 45ms && s90 >= 65ms && (s90 - w90) >= 20ms);

    const auto w72 = pico_nv12::FrameAgeBudget::WriterWait(13888888ns);
    const auto s72 = pico_nv12::FrameAgeBudget::EncodeStale(13888888ns);
    assert(w72 > 55ms && s72 > 83ms);
}
