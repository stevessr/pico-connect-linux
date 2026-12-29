#include "../single_flight_worker.h"
#include <atomic>
#include <cassert>
#include <cstdint>
#include <cstdlib>
#include <new>
#include <sys/prctl.h>
#include <thread>

static std::atomic<size_t> g_alloc_count{0};
void* operator new(std::size_t n) {
    g_alloc_count.fetch_add(1, std::memory_order_relaxed);
    if (void* p = std::malloc(n ? n : 1)) return p;
    throw std::bad_alloc{};
}
void operator delete(void* p) noexcept { std::free(p); }
void operator delete(void* p, std::size_t) noexcept { std::free(p); }

int main(){
    pico_nv12::SingleFlightWorker worker;
    std::atomic<bool> release{false},entered{false};
    int result=0;
    long worker_slack=-1;
    assert(worker.Submit([&]{
#ifdef PR_GET_TIMERSLACK
        worker_slack=::prctl(PR_GET_TIMERSLACK,0UL,0UL,0UL,0UL);
#endif
        entered=true;while(!release.load())std::this_thread::yield();result=42;
    }));
    while(!entered.load())std::this_thread::yield();
    assert(!worker.Submit([]{})); // bounded to one in-flight task
    release=true;
    worker.Wait();
    assert(result==42);
#ifdef PR_GET_TIMERSLACK
    if(worker_slack>0) assert(worker_slack==1);
#endif
    // Steady-state Submit/Wait must perform zero heap allocations.
    struct Meta { uint64_t a, b, c, d, e, f, g, h; } meta{1,2,3,4,5,6,7,8};
    const size_t allocs_before = g_alloc_count.load(std::memory_order_relaxed);
    for(int i=0;i<1000;++i){assert(worker.Submit([&,meta]{result+=int(meta.a); }));worker.Wait();}
    const size_t allocs_after = g_alloc_count.load(std::memory_order_relaxed);
    assert(allocs_after == allocs_before);
    assert(result==1042);
    worker.Stop();
    assert(worker.Submit([&]{result=7;}));
    worker.Stop();
    assert(result==7);
}
