#pragma once
#include "realtime_thread.h"
#include <condition_variable>
#include <cstddef>
#include <mutex>
#include <new>
#include <thread>
#include <type_traits>
#include <utility>

namespace pico_nv12 {
// Fixed-size inline callable storage so 90 Hz RT submissions never allocate on the heap.
template<size_t kSize = 256, size_t kAlign = 16>
class InlineTask {
public:
    InlineTask() = default;
    InlineTask(const InlineTask&) = delete;
    InlineTask& operator=(const InlineTask&) = delete;
    InlineTask(InlineTask&& other) noexcept { MoveFrom(other); }
    InlineTask& operator=(InlineTask&& other) noexcept {
        if (this != &other) {
            Reset();
            MoveFrom(other);
        }
        return *this;
    }
    ~InlineTask() { Reset(); }

    template<class F>
    explicit InlineTask(F&& f) {
        using T = std::decay_t<F>;
        static_assert(sizeof(T) <= kSize, "SingleFlightWorker task exceeds inline SBO capacity");
        static_assert(alignof(T) <= kAlign, "SingleFlightWorker task alignment exceeds inline SBO alignment");
        static_assert(std::is_move_constructible_v<T>, "SingleFlightWorker task must be move-constructible");
        new (storage_) T(std::forward<F>(f));
        ops_ = &OpsFor<T>::kOps;
    }

    explicit operator bool() const noexcept { return ops_ != nullptr; }
    void operator()() { if (ops_) ops_->call(storage_); }
    void Reset() noexcept {
        if (ops_) {
            ops_->destroy(storage_);
            ops_ = nullptr;
        }
    }

private:
    struct Ops {
        void (*call)(void*);
        void (*move_to)(void* dst, void* src) noexcept;
        void (*destroy)(void*) noexcept;
    };
    template<class T>
    struct OpsFor {
        static void Call(void* p) { (*static_cast<T*>(p))(); }
        static void MoveTo(void* dst, void* src) noexcept {
            T* s = static_cast<T*>(src);
            new (dst) T(std::move(*s));
            s->~T();
        }
        static void Destroy(void* p) noexcept { static_cast<T*>(p)->~T(); }
        static constexpr Ops kOps{&Call, &MoveTo, &Destroy};
    };
    void MoveFrom(InlineTask& other) noexcept {
        if (other.ops_) {
            other.ops_->move_to(storage_, other.storage_);
            ops_ = other.ops_;
            other.ops_ = nullptr;
        }
    }
    alignas(kAlign) unsigned char storage_[kSize]{};
    const Ops* ops_ = nullptr;
};

// One persistent consumer, no queue growth. A producer must Wait before
// changing shared encoder resources or submitting the next encode.
class SingleFlightWorker {
public:
    static constexpr size_t kInlineTaskSize = 256;
    static constexpr size_t kInlineTaskAlign = 16;

    ~SingleFlightWorker(){ Stop(); }
    SingleFlightWorker()=default;
    SingleFlightWorker(const SingleFlightWorker&)=delete;
    SingleFlightWorker& operator=(const SingleFlightWorker&)=delete;

    template<class F>
    bool Submit(F&& task) {
        using T = std::decay_t<F>;
        static_assert(sizeof(T) <= kInlineTaskSize, "SingleFlightWorker task exceeds inline SBO capacity");
        static_assert(alignof(T) <= kInlineTaskAlign, "SingleFlightWorker task alignment exceeds inline SBO alignment");
        std::lock_guard<std::mutex> lock(mu_);
        if(busy_ || stop_) return false;
        if(!thread_.joinable()) {
            try { thread_=std::thread([this]{ Loop(); }); }
            catch(...) { return false; }
        }
        task_=InlineTask<kInlineTaskSize, kInlineTaskAlign>(std::forward<F>(task));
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
            task.Reset();
            lock.lock();
            busy_=false;
            cv_.notify_all();
        }
    }
    std::mutex mu_;
    std::condition_variable cv_;
    std::thread thread_;
    InlineTask<kInlineTaskSize, kInlineTaskAlign> task_;
    bool busy_=false,stop_=false;
};

inline bool ShouldSkipBackpressuredEncode(
    bool nonblocking, bool async_outstanding, SingleFlightWorker& worker) {
    return nonblocking && async_outstanding && !worker.Ready();
}
} // namespace pico_nv12
