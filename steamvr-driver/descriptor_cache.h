#pragma once

#include <array>
#include <cstddef>
#include <cstdint>

namespace pico_nv12 {

// Fixed-capacity LRU descriptor set cache for a single command-buffer slot/eye (or slot/layer).
// Partitioning pools per command-buffer slot guarantees that an active slot's fence has retired
// before any miss evicts or updates an entry in that slot.
template <typename Key, size_t Capacity>
class DescriptorLruCache {
    static_assert(Capacity > 0, "DescriptorLruCache requires non-zero capacity");
public:
    struct LookupResult {
        size_t index = 0;
        bool hit = false;
        bool was_valid = false;
        Key prev_key{};
    };

    LookupResult Acquire(const Key& key) {
        for (size_t i = 0; i < Capacity; ++i) {
            if (entries_[i].valid && entries_[i].key == key) {
                entries_[i].last_use = ++tick_;
                return {i, true, true, entries_[i].key};
            }
        }
        size_t victim = 0;
        for (size_t i = 0; i < Capacity; ++i) {
            if (!entries_[i].valid) {
                victim = i;
                break;
            }
            if (entries_[i].last_use < entries_[victim].last_use) {
                victim = i;
            }
        }
        LookupResult res{victim, false, entries_[victim].valid, entries_[victim].key};
        entries_[victim].valid = true;
        entries_[victim].key = key;
        entries_[victim].last_use = ++tick_;
        return res;
    }

    // Marks keys stale when a VkImageView or VkBuffer is destroyed and numeric handles may be
    // recycled, while keeping immutable per-set bindings marked initialized.
    void InvalidateKeys() {
        for (auto& e : entries_) {
            e.valid = false;
            e.key = Key{};
        }
    }

    // Full reset when the descriptor pool itself is destroyed/recreated.
    void ResetAll() {
        for (auto& e : entries_) e = Entry{};
        tick_ = 0;
    }

    bool IsInitialized(size_t index) const { return entries_[index].initialized; }
    void MarkInitialized(size_t index) { entries_[index].initialized = true; }

private:
    struct Entry {
        bool valid = false;
        bool initialized = false;
        Key key{};
        uint64_t last_use = 0;
    };
    std::array<Entry, Capacity> entries_{};
    uint64_t tick_ = 0;
};

} // namespace pico_nv12
