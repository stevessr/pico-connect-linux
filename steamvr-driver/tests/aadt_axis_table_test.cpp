#include "../aadt_axis_table.h"
#include <cassert>
#include <limits>
int main(){
    using namespace pico_nv12;
    static_assert(kAxisBytes==65536);
    assert(AxisKey::Make(8192,8192,0,1,.5f,.5f).Valid());
    assert(!AxisKey::Make(8193,1,0,1,.5f,.5f).Valid());
    assert(AxisKey::Make(2648,2648,1,0,.4f,.6f)==AxisKey::Make(2648,2648,1,0,.6f,.4f));
    assert(!(AxisKey::Make(2648,2648,0,0,.4f,.6f)==AxisKey::Make(2648,2648,0,0,.6f,.4f)));
    assert(!(AxisKey::Make(2648,2648,1,0,.5f,.5f)==AxisKey::Make(2648,2648,1,1,.5f,.5f)));
    assert(AxisKey::Make(2648,2648,2,0,.4f,.6f)==AxisKey::Make(2648,2648,2,1,.6f,.4f));
    assert(!AxisKey::Make(2648,2648,0,0,std::numeric_limits<float>::quiet_NaN(),.5f).Valid());
    static_assert(AxisTapCount(1.0f,0)*AxisTapCount(4.0f,0)==4);
    static_assert(AxisTapCount(3.0f,1)*AxisTapCount(3.0f,1)==9);
    static_assert(AxisTapCount(3.0f,2)*AxisTapCount(3.0f,2)==4);
}
