#include "../single_flight_worker.h"
#include <atomic>
#include <cassert>
#include <thread>
int main(){
    pico_nv12::SingleFlightWorker worker;
    std::atomic<bool> release{false};
    int result=0;
    assert(worker.Ready());
    assert(!pico_nv12::ShouldSkipBackpressuredEncode(true, true, worker));
    assert(!pico_nv12::ShouldSkipBackpressuredEncode(false, true, worker));
    assert(!pico_nv12::ShouldSkipBackpressuredEncode(true, false, worker));

    assert(worker.Submit([&]{while(!release.load())std::this_thread::yield();result=42;}));
    for(unsigned i=0;i<1000;++i){
        assert(!worker.Ready());
        assert(pico_nv12::ShouldSkipBackpressuredEncode(true, true, worker));
        assert(!pico_nv12::ShouldSkipBackpressuredEncode(false, true, worker));
        assert(!pico_nv12::ShouldSkipBackpressuredEncode(true, false, worker));
        assert(!pico_nv12::ShouldSkipBackpressuredEncode(false, false, worker));
        assert(!worker.Submit([]{}));
    }

    release=true;
    worker.Wait();
    assert(worker.Ready() && result==42);
    assert(!pico_nv12::ShouldSkipBackpressuredEncode(true, true, worker));

    assert(worker.Submit([&]{result=43;}));
    worker.Wait();
    assert(worker.Ready() && result==43);
    worker.Stop();
    assert(!pico_nv12::ShouldSkipBackpressuredEncode(true, true, worker));
    assert(worker.Submit([&]{result=44;}));
    worker.Wait();
    assert(worker.Ready() && result==44);
}
