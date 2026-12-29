#pragma once
#include "realtime_thread.h"
#include <condition_variable>
#include <functional>
#include <mutex>
#include <thread>
#include <utility>

namespace pico_nv12 {
// One persistent consumer, no queue growth. A producer must Wait before
// changing shared encoder resources or submitting the next encode.
class SingleFlightWorker {
public:
    ~SingleFlightWorker(){ Stop(); }
    SingleFlightWorker()=default;
    SingleFlightWorker(const SingleFlightWorker&)=delete;
    SingleFlightWorker& operator=(const SingleFlightWorker&)=delete;
    bool Submit(std::function<void()> task) {
        std::lock_guard<std::mutex> lock(mu_);
        if(busy_ || stop_) return false;
        if(!thread_.joinable()) {
            try { thread_=std::thread([this]{ Loop(); }); }
            catch(...) { return false; }
        }
        task_=std::move(task);
        busy_=true;
        cv_.notify_all();
        return true;
    }
    // Acquiring the lock observes the completed task's result without blocking on it.
    bool Ready() {
        std::lock_guard<std::mutex> lock(mu_);
        return !busy_;
    }
    void Wait() {
        std::unique_lock<std::mutex> lock(mu_);
        cv_.wait(lock,[this]{return !busy_;});
    }
    void Stop() {
        Wait();
        {
            std::lock_guard<std::mutex> lock(mu_);
            stop_=true;
            cv_.notify_all();
        }
        if(thread_.joinable()) thread_.join();
        std::lock_guard<std::mutex> lock(mu_);
        stop_=false;
    }
private:
    void Loop() {
        pico_rt::ConfigureRealtimeMediaThread("vr-async-nvenc");
        std::unique_lock<std::mutex> lock(mu_);
        for(;;) {
            cv_.wait(lock,[this]{return busy_||stop_;});
            if(stop_) return;
            auto task=std::move(task_);
            lock.unlock();
            // Driver task owns its exception handling; never leave busy_ set.
            try {task();} catch(...) {}
            lock.lock();
            busy_=false;
            cv_.notify_all();
        }
    }
    std::mutex mu_;
    std::condition_variable cv_;
    std::thread thread_;
    std::function<void()> task_;
    bool busy_=false,stop_=false;
};

inline bool ShouldSkipBackpressuredEncode(
    bool nonblocking, bool async_outstanding, SingleFlightWorker& worker) {
    return nonblocking && async_outstanding && !worker.Ready();
}
} // namespace pico_nv12
