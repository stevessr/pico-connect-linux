#pragma once
#include <cstdint>

// The same swap set can back both eye views (side-by-side or mono layer).
// Advance each distinct set exactly once per GetNextSwapTextureSetIndex() call.
template <class Set>
inline void NextStereoSwapIndices(Set* left, Set* right, uint32_t (&indices)[2]) {
    auto advance = [](Set* s) -> uint32_t {
        if (!s) return 0;
        const uint32_t index = s->next_index;
        s->next_index = (index + 1u) % 3u;
        return index;
    };
    indices[0] = advance(left);
    indices[1] = (right && right == left) ? indices[0] : advance(right);
}
