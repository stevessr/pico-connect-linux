#pragma once
#include <chrono>
#include <condition_variable>
#include <mutex>
namespace pico_nv12 {
// A completion milestone within a longer single-flight task. Publishing
// fence retirement does not require the subsequent encode to finish.
class CaptureCompletion {
public:
    struct Result {int status=0;std::chrono::steady_clock::time_point time{};};
    void Reset(){std::lock_guard<std::mutex> l(mu_);ready_=false;result_={};}
    void Publish(int status,std::chrono::steady_clock::time_point time){
        {std::lock_guard<std::mutex> l(mu_);result_={status,time};ready_=true;}
        cv_.notify_all();
    }
    bool Get(Result& out,bool block){
        std::unique_lock<std::mutex> l(mu_);
        if(block)cv_.wait(l,[&]{return ready_;});
        if(!ready_)return false;
        out=result_;return true;
    }
private:
    std::mutex mu_;
    std::condition_variable cv_;
    bool ready_=false;
    Result result_{};
};
}
