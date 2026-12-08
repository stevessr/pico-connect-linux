#include "../single_flight_worker.h"
#include "../frame_read_tracker.h"
#include <atomic>
#include <cassert>
#include <mutex>
#include <thread>
int main(){
    pico_nv12::SingleFlightWorker completion;
    pico_nv12::FrameReadTracker reads;
    std::mutex mu;
    std::atomic<bool> gpu_done{false};
    int result=0;
    reads.Queue(1);
    assert(completion.Submit([&]{
        while(!gpu_done.load())std::this_thread::yield();
        {std::lock_guard<std::mutex> lock(mu);reads.Retire(1);}
        result=1;
    }));
    // Later frames can be dropped without marking the active read complete.
    for(uint64_t frame=2;frame<1000;++frame) {
        std::lock_guard<std::mutex> lock(mu);
        assert(!completion.Ready());
        reads.Queue(frame);reads.Retire(frame);
        assert(!reads.CompleteThrough(frame));
    }
    gpu_done=true;completion.Wait();assert(completion.Ready()&&result==1);
    {std::lock_guard<std::mutex> lock(mu);assert(reads.CompleteThrough(999));}
    completion.Stop();
}
