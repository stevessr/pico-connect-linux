#include "../swap_index.h"

#include <cassert>

int main() {
    struct Set {
        uint32_t next_index = 0;
    };
    Set a{}, b{};
    uint32_t out[2]{};
    for (uint32_t i = 0; i < 6; ++i) {
        NextStereoSwapIndices(&a, &a, out);
        assert(out[0] == i % 3 && out[1] == i % 3);
    }
    NextStereoSwapIndices(&a, &b, out);
    assert(out[0] == 0 && out[1] == 0 && a.next_index == 1 && b.next_index == 1);
    NextStereoSwapIndices(static_cast<Set*>(nullptr), &b, out);
    assert(out[0] == 0 && out[1] == 1 && b.next_index == 2);
    return 0;
}
