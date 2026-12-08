#include "../single_flight_worker.h"
#include "../frame_read_tracker.h"
#include "../capture_completion.h"
#include <atomic>
#include <cassert>
#include <mutex>
#include <thread>
int main(){
    pico_nv12::SingleFlightWorker encoder;
    pico_nv12::CaptureCompletion completion;
    pico_nv12::FrameReadTracker reads;
    std::mutex mu;
    std::atomic<bool> gpu_done{false},encode_done{false};
    pico_nv12::CaptureCompletion::Result result{};
    reads.Queue(1);
    assert(encoder.Submit([&]{
        while(!gpu_done.load())std::this_thread::yield();
        completion.Publish(0,std::chrono::steady_clock::now());
        {std::lock_guard<std::mutex> lock(mu);reads.Retire(1);}
        while(!encode_done.load())std::this_thread::yield();
    }));
    for(uint64_t frame=2;frame<1000;++frame) {
        std::lock_guard<std::mutex> lock(mu);
        assert(!completion.Get(result,false));
        reads.Queue(frame);reads.Retire(frame);
        assert(!reads.CompleteThrough(frame));
    }
    gpu_done=true;
    assert(completion.Get(result,true)&&result.status==0);
    // Command-buffer retirement is observable while NVENC is still busy.
    assert(!encoder.Ready());
    encode_done=true;encoder.Wait();
    {std::lock_guard<std::mutex> lock(mu);assert(reads.CompleteThrough(999));}
    completion.Reset();assert(!completion.Get(result,false));
    completion.Publish(2,std::chrono::steady_clock::now());
    assert(completion.Get(result,false)&&result.status==2);
    encoder.Stop();
}
