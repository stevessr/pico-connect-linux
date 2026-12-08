#pragma once
#include <algorithm>
#include <cstdint>
#include <vector>
namespace pico_nv12 {
// External lock required. Track outstanding reads, not the maximum
// completed frame: a later pending frame can be dropped out of order.
class FrameReadTracker {
public:
    void Queue(uint64_t frame) {
        if(frame && std::find(pending_.begin(),pending_.end(),frame)==pending_.end())
            pending_.push_back(frame);
    }
    void Retire(uint64_t frame) {
        pending_.erase(std::remove(pending_.begin(),pending_.end(),frame),pending_.end());
    }
    bool CompleteThrough(uint64_t frame) const {
        return std::none_of(pending_.begin(),pending_.end(),[&](uint64_t p){return p<=frame;});
    }
    void Clear(){pending_.clear();}
private:
    std::vector<uint64_t> pending_;
};
}
