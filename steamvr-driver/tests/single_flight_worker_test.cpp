#include "../single_flight_worker.h"
#include <atomic>
#include <cassert>
#include <thread>
int main(){
    pico_nv12::SingleFlightWorker worker;
    std::atomic<bool> release{false},entered{false};
    int result=0;
    assert(worker.Submit([&]{entered=true;while(!release.load())std::this_thread::yield();result=42;}));
    while(!entered.load())std::this_thread::yield();
    assert(!worker.Submit([]{})); // bounded to one in-flight task
    release=true;
    worker.Wait();
    assert(result==42);
    for(int i=0;i<1000;++i){assert(worker.Submit([&]{++result;}));worker.Wait();}
    assert(result==1042);
    worker.Stop();
    assert(worker.Submit([&]{result=7;}));
    worker.Stop();
    assert(result==7);
}
