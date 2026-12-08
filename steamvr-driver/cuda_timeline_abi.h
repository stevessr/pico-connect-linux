#pragma once
#include <cstddef>
#include <cstdint>
namespace pico_nvenc {
// CUDA Driver API external semaphore v1 ABI, Linux 64-bit.
// Only the timeline fence field is used; remaining fields must be zero.
struct TimelineHandleDesc {
    int type;
    union {int fd;struct {void* handle;const void* name;} win32;const void* nvSciSyncObj;} handle;
    unsigned flags,reserved[16];
};
struct TimelineWaitParams {
    struct {unsigned long long value;unsigned long long nvSciSync;
        struct {unsigned long long key;unsigned timeoutMs;} keyedMutex;
        unsigned reserved[10];} params;
    unsigned flags,reserved[16];
};
struct TimelineSignalParams {
    struct {unsigned long long value;unsigned long long nvSciSync;
        unsigned long long key;unsigned reserved[12];} params;
    unsigned flags,reserved[16];
};
static_assert(sizeof(TimelineHandleDesc)==96 && offsetof(TimelineHandleDesc,flags)==24);
static_assert(sizeof(TimelineWaitParams)==144 && offsetof(TimelineWaitParams,flags)==72);
static_assert(sizeof(TimelineSignalParams)==144 && offsetof(TimelineSignalParams,flags)==72);
constexpr int kTimelineFdType=9;
}
