#include "../gpu_timestamp.h"
#include <cassert>
#include <cmath>
#include <cstdint>
int main(){
    using pico_nv12::TimestampMicros;
    assert(TimestampMicros(100,110,64,100)==1);
    assert(TimestampMicros(250,4,8,100)==1);
    assert(TimestampMicros(UINT64_MAX-5,4,64,100)==1);
    assert(TimestampMicros(0,100,0,1)<0);
    assert(TimestampMicros(0,100,65,1)<0);
    assert(TimestampMicros(0,100,64,0)<0);
}
