#include "../../steamvr-driver/nvenc_direct.h"
#include <new>
#include <algorithm>
#include <atomic>
#include <cmath>
#include <fcntl.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#if __has_include(<linux/dma-buf.h>)
#include <linux/dma-buf.h>
#endif
#if defined(__x86_64__) || defined(_M_X64)
#include <immintrin.h>
#endif

namespace {
#if defined(__x86_64__) || defined(_M_X64)
__attribute__((target("avx2")))
void wc_copy_avx2(uint8_t* dst, const uint8_t* src, size_t n) noexcept {
    if (n < 64) {
        if (n) std::memcpy(dst, src, n);
        return;
    }
    const uintptr_t mis = reinterpret_cast<uintptr_t>(src) & 63u;
    if (mis) {
        const size_t head = 64u - mis;
        std::memcpy(dst, src, head);
        dst += head;
        src += head;
        n -= head;
    }
    while (n >= 64) {
        const __m256i v0 = _mm256_stream_load_si256(reinterpret_cast<const __m256i*>(src));
        const __m256i v1 = _mm256_stream_load_si256(reinterpret_cast<const __m256i*>(src + 32));
        _mm256_storeu_si256(reinterpret_cast<__m256i*>(dst), v0);
        _mm256_storeu_si256(reinterpret_cast<__m256i*>(dst + 32), v1);
        src += 64;
        dst += 64;
        n -= 64;
    }
    if (n >= 32) {
        const __m256i v0 = _mm256_stream_load_si256(reinterpret_cast<const __m256i*>(src));
        _mm256_storeu_si256(reinterpret_cast<__m256i*>(dst), v0);
        src += 32;
        dst += 32;
        n -= 32;
    }
    if (n) std::memcpy(dst, src, n);
    _mm_sfence();
}

__attribute__((target("sse4.1")))
void wc_copy_sse41(uint8_t* dst, const uint8_t* src, size_t n) noexcept {
    if (n < 64) {
        if (n) std::memcpy(dst, src, n);
        return;
    }
    const uintptr_t mis = reinterpret_cast<uintptr_t>(src) & 63u;
    if (mis) {
        const size_t head = 64u - mis;
        std::memcpy(dst, src, head);
        dst += head;
        src += head;
        n -= head;
    }
    while (n >= 64) {
        const __m128i v0 = _mm_stream_load_si128(reinterpret_cast<__m128i*>(const_cast<uint8_t*>(src)));
        const __m128i v1 = _mm_stream_load_si128(reinterpret_cast<__m128i*>(const_cast<uint8_t*>(src + 16)));
        const __m128i v2 = _mm_stream_load_si128(reinterpret_cast<__m128i*>(const_cast<uint8_t*>(src + 32)));
        const __m128i v3 = _mm_stream_load_si128(reinterpret_cast<__m128i*>(const_cast<uint8_t*>(src + 48)));
        _mm_storeu_si128(reinterpret_cast<__m128i*>(dst), v0);
        _mm_storeu_si128(reinterpret_cast<__m128i*>(dst + 16), v1);
        _mm_storeu_si128(reinterpret_cast<__m128i*>(dst + 32), v2);
        _mm_storeu_si128(reinterpret_cast<__m128i*>(dst + 48), v3);
        src += 64;
        dst += 64;
        n -= 64;
    }
    while (n >= 16) {
        const __m128i v0 = _mm_stream_load_si128(reinterpret_cast<__m128i*>(const_cast<uint8_t*>(src)));
        _mm_storeu_si128(reinterpret_cast<__m128i*>(dst), v0);
        src += 16;
        dst += 16;
        n -= 16;
    }
    if (n) std::memcpy(dst, src, n);
    _mm_sfence();
}

void wc_memcpy(void* dst_v, const void* src_v, size_t n) noexcept {
    if (!n) return;
    static const int mode = []() noexcept {
#if defined(__GNUC__) && !defined(__clang__)
        __builtin_cpu_init();
#endif
        if (__builtin_cpu_supports("avx2")) return 2;
        if (__builtin_cpu_supports("sse4.1")) return 1;
        return 0;
    }();
    auto* dst = static_cast<uint8_t*>(dst_v);
    const auto* src = static_cast<const uint8_t*>(src_v);
    if (mode == 2) {
        wc_copy_avx2(dst, src, n);
    } else if (mode == 1) {
        wc_copy_sse41(dst, src, n);
    } else {
        std::memcpy(dst, src, n);
    }
}
#else
void wc_memcpy(void* dst_v, const void* src_v, size_t n) noexcept {
    if (n) std::memcpy(dst_v, src_v, n);
}
#endif

using DevicePtr = pico_nvenc::CUdeviceptr;
using Result = pico_nvenc::CUresult;
constexpr const char* kAdaPtx =
#include "shaders/ada_nv12_ptx.inc"
;

// Byte-address affine map matching bgra_to_nv12.comp's map_texel.
// Only exact-size transforms are accepted. The four corners prove bounds.
struct Affine {
    int32_t origin, dx, dy;
};
bool affine_map(uint32_t sw, uint32_t sh, uint32_t dw, uint32_t dh,
                uint32_t pitch, uint32_t transform, uint32_t invert_y, Affine& out) {
    if (!sw || !sh || !dw || !dh || sw > 8192 || sh > 8192 ||
        dw > 8192 || dh > 8192 || pitch > 65536 || pitch < sw * 4 ||
        (pitch % 4) || transform > 7 || invert_y > 1) return false;
    if ((transform & 1) ? (sw != dh || sh != dw) : (sw != dw || sh != dh)) return false;
    const int32_t w = int32_t(sw - 1), h = int32_t(sh - 1), p = int32_t(pitch);
    switch (transform) {
        case 0: out = {0, 4, p}; break;
        case 1: out = {h*p, -p, 4}; break;
        case 2: out = {h*p + w*4, -4, -p}; break;
        case 3: out = {w*4, p, -4}; break;
        case 4: out = {w*4, -4, p}; break;
        case 5: out = {0, p, 4}; break;
        case 6: out = {h*p, 4, -p}; break;
        default: out = {h*p + w*4, -p, -4}; break;
    }
    if (invert_y) {
        // Decompose signed row/pixel steps; the row contribution is +/-pitch.
        out.origin = (h - out.origin / p) * p + out.origin % p;
        if (out.dx == p || out.dx == -p) out.dx = -out.dx;
        if (out.dy == p || out.dy == -p) out.dy = -out.dy;
    }
    for (uint32_t x : {0u, dw-1}) for (uint32_t y : {0u, dh-1}) {
        const int64_t at = int64_t(out.origin) + int64_t(x)*out.dx + int64_t(y)*out.dy;
        if (at < 0 || at >= int64_t(pitch)*sh || at % pitch > int64_t(sw-1)*4) return false;
    }
    return true;
}

// All methods are invoked with the NVENC-owned CUDA context current.
// No CUDA toolkit, NVRTC, or extra context is needed.
struct AdaConverter {
    void* module = nullptr;
    void* kernel = nullptr;
    void* affine_kernel = nullptr;
    void* scale_kernel = nullptr;
    void* streams[2]{};
    DevicePtr staging[2]{};
    size_t capacity = 0;
    bool attempted = false;
    bool available = false;
    Result (*unload)(void*) = nullptr;
    Result (*free_mem)(DevicePtr) = nullptr;
    Result (*alloc)(DevicePtr*, size_t) = nullptr;
    Result (*upload)(DevicePtr, const void*, size_t) = nullptr;
    Result (*launch)(void*, unsigned, unsigned, unsigned, unsigned, unsigned, unsigned,
                     unsigned, void*, void**, void**) = nullptr;
    Result (*stream_create)(void**, unsigned) = nullptr;
    Result (*stream_destroy)(void*) = nullptr;
    Result (*stream_sync)(void*) = nullptr;
    Result (*download)(void*, DevicePtr, size_t) = nullptr;
    Result (*event_create)(void**, unsigned) = nullptr;
    Result (*event_destroy)(void*) = nullptr;
    Result (*event_record)(void*, void*) = nullptr;
    Result (*event_sync)(void*) = nullptr;

    // Double-buffered pinned staging + per-slot CUevents so capture thread only
    // waits for the same slot's HtoD completion while NVENC reader thread waits
    // on `ada_done[slot]` right before encoding.
    void* pinned[2]{};
    void* htod_done[2]{};
    void* ada_done[2]{};
    bool htod_pending[2]{};
    std::atomic<bool> ada_pending[2]{{false}, {false}};
    void* graph[2]{};
    void* graph_exec[2]{};
    bool graph_enabled = false;
    size_t pinned_bytes = 0;
    struct GraphKey {
        DevicePtr input, output;
        uint32_t w, coded, h, sp, dp, rgb, inv;
        int32_t origin, dx, dy;
        bool vector;
        bool operator==(const GraphKey& b) const {
            return input==b.input && output==b.output && w==b.w && coded==b.coded
                && h==b.h && sp==b.sp && dp==b.dp && rgb==b.rgb && inv==b.inv
                && origin==b.origin && dx==b.dx && dy==b.dy && vector==b.vector;
        }
    } graph_key[2]{};
    bool graph_key_valid[2]{};
    Result (*host_alloc)(void**, size_t, unsigned) = nullptr;
    Result (*host_free)(void*) = nullptr;
    Result (*upload_async)(DevicePtr, const void*, size_t, void*) = nullptr;
    Result (*begin_capture)(void*, int) = nullptr;
    Result (*end_capture)(void*, void**) = nullptr;
    Result (*instantiate)(void**, void*, unsigned long long) = nullptr;
    Result (*graph_launch)(void*, void*) = nullptr;
    Result (*graph_destroy)(void*) = nullptr;
    Result (*exec_destroy)(void*) = nullptr;

    bool wait_htod(uint32_t slot) noexcept {
        if (slot >= 2 || !htod_pending[slot]) return true;
        const Result rc = event_sync(htod_done[slot]);
        htod_pending[slot] = false;
        return rc == 0;
    }

    bool sync_ada_event(uint32_t slot) noexcept {
        if (slot >= 2 || !ada_done[slot] || !event_sync) return true;
        return event_sync(ada_done[slot]) == 0;
    }

    void clear_graph_slot(uint32_t slot) {
        if (slot >= 2) return;
        if ((graph_exec[slot] || graph[slot]) && streams[slot] && stream_sync) stream_sync(streams[slot]);
        if (graph_exec[slot] && exec_destroy) exec_destroy(graph_exec[slot]);
        if (graph[slot] && graph_destroy) graph_destroy(graph[slot]);
        graph_exec[slot] = nullptr;
        graph[slot] = nullptr;
        graph_key_valid[slot] = false;
    }
    void clear_graph() {
        clear_graph_slot(0);
        clear_graph_slot(1);
    }
    void disable_graph() {
        for (uint32_t i = 0; i < 2; ++i) {
            if (streams[i] && stream_sync) stream_sync(streams[i]);
        }
        htod_pending[0] = htod_pending[1] = false;
        clear_graph();
        graph_enabled = false;
    }
    void release_graph() {
        if (pinned[0] || pinned[1] || graph_exec[0] || graph_exec[1] || graph[0] || graph[1]) {
            for (uint32_t i = 0; i < 2; ++i) {
                if (streams[i] && stream_sync) stream_sync(streams[i]);
            }
        }
        htod_pending[0] = htod_pending[1] = false;
        clear_graph();
        for (uint32_t i = 0; i < 2; ++i) {
            if (pinned[i] && host_free) host_free(pinned[i]);
            pinned[i] = nullptr;
        }
        pinned_bytes = 0;
        graph_enabled = false;
    }

    void init_graph(void* lib, size_t bytes) {
        const char* setting = std::getenv("PICO_DESKTOP_CUDA_GRAPH");
        const bool explicit_off = setting && std::strcmp(setting, "0") == 0;
        const bool explicit_on = setting && std::strcmp(setting, "1") == 0;
        const size_t cap = explicit_on ? (128u * 1024u * 1024u) : (64u * 1024u * 1024u);
        if (!bytes || bytes > cap) return;
        host_alloc=reinterpret_cast<decltype(host_alloc)>(::dlsym(lib,"cuMemHostAlloc"));
        host_free=reinterpret_cast<decltype(host_free)>(::dlsym(lib,"cuMemFreeHost"));
        upload_async=reinterpret_cast<decltype(upload_async)>(::dlsym(lib,"cuMemcpyHtoDAsync_v2"));
        begin_capture=reinterpret_cast<decltype(begin_capture)>(::dlsym(lib,"cuStreamBeginCapture_v2"));
        end_capture=reinterpret_cast<decltype(end_capture)>(::dlsym(lib,"cuStreamEndCapture"));
        instantiate=reinterpret_cast<decltype(instantiate)>(::dlsym(lib,"cuGraphInstantiateWithFlags"));
        graph_launch=reinterpret_cast<decltype(graph_launch)>(::dlsym(lib,"cuGraphLaunch"));
        graph_destroy=reinterpret_cast<decltype(graph_destroy)>(::dlsym(lib,"cuGraphDestroy"));
        exec_destroy=reinterpret_cast<decltype(exec_destroy)>(::dlsym(lib,"cuGraphExecDestroy"));
        if (!host_alloc || !host_free || !upload_async) return;
        // Write-combined pinned host memory (0x04 = CU_MEMHOSTALLOC_WRITECOMBINED) for CPU write-only staging.
        for (uint32_t i = 0; i < 2; ++i) {
            if (host_alloc(&pinned[i], bytes, 0x04u) != 0 && host_alloc(&pinned[i], bytes, 0) != 0) {
                release_graph();
                return;
            }
        }
        pinned_bytes = bytes;
        if (!explicit_off && begin_capture && end_capture && instantiate &&
            graph_launch && graph_destroy && exec_destroy) {
            graph_enabled = true;
        }
    }

    // Build once per slot for stable buffers and geometry, not once per frame.
    // 0: unsupported graph setup, safe to use direct path; -1: submitted
    // graph failed, surface state cannot be trusted; 1: launched asynchronously.
    int run_graph(const uint8_t* pixels, size_t bytes, const GraphKey& key, uint32_t slot, bool wc_src) {
        if (!graph_enabled || slot >= 2 || !pinned[slot] || bytes != pinned_bytes) return 0;
        void* s = streams[slot];
        if (!graph_exec[slot] || !graph_key_valid[slot] || !(graph_key[slot] == key)) {
            if (stream_sync(s) != 0) return -1;
            htod_pending[slot] = false;
            clear_graph_slot(slot);
            if (begin_capture(s, 2) != 0) { disable_graph(); return 0; } // RELAXED
            const Result uploaded = upload_async(key.input, pinned[slot], bytes, s);
            auto input = key.input, output = key.output;
            auto uv_dst = key.output + uint64_t(key.h) * key.dp;
            auto w = key.w, coded = key.coded, h = key.h, sp = key.sp, dp = key.dp, rgb = key.rgb, inv = key.inv;
            auto origin = key.origin, dx = key.dx, dy = key.dy;
            void* vec_args[] = {&input, &output, &w, &coded, &h, &sp, &dp, &rgb, &inv, &uv_dst};
            void* aff_args[] = {&input, &output, &w, &coded, &h, &sp, &dp, &rgb, &inv, &origin, &dx, &dy};
            const Result launched = uploaded == 0 ? launch(
                key.vector ? kernel : affine_kernel,
                (coded + 127) / 128, (h + 7) / 8, 1, 32, 4, 1, 0, s,
                key.vector ? vec_args : aff_args, nullptr) : uploaded;
            const Result ended = end_capture(s, &graph[slot]);
            if (ended != 0) {
                // EndCapture errors can indicate an invalidated capture;
                // never submit direct work to a stream of uncertain state.
                return -1;
            }
            if (uploaded != 0 || launched != 0 || !graph[slot] || instantiate(&graph_exec[slot], graph[slot], 0) != 0) {
                disable_graph();
                return 0;
            }
            graph_key[slot] = key;
            graph_key_valid[slot] = true;
        }
        if (!wait_htod(slot)) return -1;
        if (wc_src) {
            wc_memcpy(pinned[slot], pixels, bytes);
        } else {
            std::memcpy(pinned[slot], pixels, bytes);
        }
        if (graph_launch(graph_exec[slot], s) != 0) return -1;
        if (event_record(htod_done[slot], s) != 0) return -1;
        htod_pending[slot] = true;
        if (event_record(ada_done[slot], s) != 0) return -1;
        ada_pending[slot].store(true, std::memory_order_release);
        return 1;
    }

    // Prefer per-slot pinned HtoDAsync on `streams[slot]`, recording `htod_done[slot]`
    // immediately after the DMA copy so capture can return without waiting on PTX.
    bool upload_async_or_ready(uint32_t slot, DevicePtr dst, const uint8_t* pixels, size_t bytes, bool wc_src) {
        if (slot < 2 && pinned[slot] && upload_async && bytes <= pinned_bytes) {
            if (!wait_htod(slot)) return false;
            if (wc_src) {
                wc_memcpy(pinned[slot], pixels, bytes);
            } else {
                std::memcpy(pinned[slot], pixels, bytes);
            }
            if (upload_async(dst, pinned[slot], bytes, streams[slot]) != 0) return false;
            if (event_record(htod_done[slot], streams[slot]) != 0) return false;
            htod_pending[slot] = true;
            return true;
        }
        // Fallback when pinned host staging is unavailable: sync `streams[slot]` first so
        // default-stream upload never overwrites `staging[slot]` while an earlier PTX reads it.
        if (stream_sync(streams[slot]) != 0) return false;
        htod_pending[slot] = false;
        return upload_ready(dst, pixels, bytes);
    }

    void release() {
        for (uint32_t i = 0; i < 2; ++i) {
            if (streams[i] && stream_sync) stream_sync(streams[i]);
        }
        release_graph();
        for (uint32_t i = 0; i < 2; ++i) {
            if (htod_done[i] && event_destroy) event_destroy(htod_done[i]);
            if (ada_done[i] && event_destroy) event_destroy(ada_done[i]);
            htod_done[i] = nullptr;
            ada_done[i] = nullptr;
            htod_pending[i] = false;
            ada_pending[i].store(false, std::memory_order_relaxed);
            if (staging[i] && free_mem) free_mem(staging[i]);
            staging[i] = 0;
            if (streams[i] && stream_destroy) stream_destroy(streams[i]);
            streams[i] = nullptr;
        }
        if (module && unload) unload(module);
        module = nullptr; kernel = nullptr; affine_kernel = nullptr; scale_kernel = nullptr;
        capacity = 0; available = false;
    }

    bool init(void* lib, size_t bytes) {
        attempted = true;
        auto get_device = reinterpret_cast<Result (*)(int*)>(::dlsym(lib, "cuCtxGetDevice"));
        auto get_attr = reinterpret_cast<Result (*)(int*, int, int)>(::dlsym(lib, "cuDeviceGetAttribute"));
        auto load = reinterpret_cast<Result (*)(void**, const void*)>(::dlsym(lib, "cuModuleLoadData"));
        auto get_fn = reinterpret_cast<Result (*)(void**, void*, const char*)>(::dlsym(lib, "cuModuleGetFunction"));
        unload = reinterpret_cast<decltype(unload)>(::dlsym(lib, "cuModuleUnload"));
        free_mem = reinterpret_cast<decltype(free_mem)>(::dlsym(lib, "cuMemFree_v2"));
        alloc = reinterpret_cast<decltype(alloc)>(::dlsym(lib, "cuMemAlloc_v2"));
        upload = reinterpret_cast<decltype(upload)>(::dlsym(lib, "cuMemcpyHtoD_v2"));
        launch = reinterpret_cast<decltype(launch)>(::dlsym(lib, "cuLaunchKernel"));
        stream_create = reinterpret_cast<decltype(stream_create)>(::dlsym(lib, "cuStreamCreate"));
        stream_destroy = reinterpret_cast<decltype(stream_destroy)>(::dlsym(lib, "cuStreamDestroy_v2"));
        stream_sync = reinterpret_cast<decltype(stream_sync)>(::dlsym(lib, "cuStreamSynchronize"));
        download = reinterpret_cast<decltype(download)>(::dlsym(lib, "cuMemcpyDtoH_v2"));
        event_create = reinterpret_cast<decltype(event_create)>(::dlsym(lib, "cuEventCreate"));
        event_destroy = reinterpret_cast<decltype(event_destroy)>(::dlsym(lib, "cuEventDestroy_v2"));
        event_record = reinterpret_cast<decltype(event_record)>(::dlsym(lib, "cuEventRecord"));
        event_sync = reinterpret_cast<decltype(event_sync)>(::dlsym(lib, "cuEventSynchronize"));
        if (!get_device || !get_attr || !load || !get_fn || !unload || !free_mem ||
            !alloc || !upload || !launch || !stream_create || !stream_destroy || !stream_sync ||
            !download || !event_create || !event_destroy || !event_record || !event_sync) return false;
        int device = 0, major = 0, minor = 0;
        // CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MAJOR/MINOR.
        if (get_device(&device) != 0 || get_attr(&major, 75, device) != 0 ||
            get_attr(&minor, 76, device) != 0 || major != 8 || minor != 9) return false;
        if (load(&module, kAdaPtx) != 0 || get_fn(&kernel, module, "pico_ada_rgb_to_nv12") != 0 ||
            get_fn(&affine_kernel, module, "pico_ada_affine_to_nv12") != 0 ||
            get_fn(&scale_kernel, module, "pico_ada_scale_to_nv12") != 0) {
            release();
            return false;
        }
        // CU_EVENT_DISABLE_TIMING = 0x02u; inherits context's BLOCKING_SYNC policy.
        // Separate non-blocking streams + staging buffers let slot 0/1 overlap HtoD+PTX.
        for (uint32_t i = 0; i < 2; ++i) {
            if (stream_create(&streams[i], 1) != 0 || alloc(&staging[i], bytes) != 0 ||
                event_create(&htod_done[i], 0x02u) != 0 || event_create(&ada_done[i], 0x02u) != 0) {
                release();
                return false;
            }
        }
        capacity = bytes;
        // Check real GPU output before modifying the encoder-owned surface.
        // Return to Vulkan if JIT, channel order, padding or rotations disagree.
        if (!self_test()) {
            release();
            return false;
        }
        init_graph(lib, bytes);
        available = true;
        return true;
    }

    bool run_vector(DevicePtr input, DevicePtr y_dst, DevicePtr uv_dst, uint32_t active_w,
                    uint32_t coded_w, uint32_t h, uint32_t src_pitch, uint32_t dst_pitch,
                    uint32_t is_rgb, uint32_t invert_y, bool sync, uint32_t slot = 0) {
        void* s = streams[slot & 1u];
        void* args[] = {&input, &y_dst, &active_w, &coded_w, &h, &src_pitch,
                        &dst_pitch, &is_rgb, &invert_y, &uv_dst};
        const Result launched = launch(kernel,
            (coded_w + 127) / 128, (h + 7) / 8, 1, 32, 4, 1, 0, s, args, nullptr);
        if (launched != 0) return false;
        return !sync || stream_sync(s) == 0;
    }

    bool run(DevicePtr input, DevicePtr output, uint32_t active_w, uint32_t coded_w, uint32_t h,
             uint32_t src_pitch, uint32_t dst_pitch, uint32_t is_rgb, uint32_t invert_y,
             const Affine& map, bool vector_path, bool sync = true, uint32_t slot = 0) {
        if (vector_path) {
            const DevicePtr uv_dst = output + uint64_t(h) * dst_pitch;
            return run_vector(input, output, uv_dst, active_w, coded_w, h,
                              src_pitch, dst_pitch, is_rgb, invert_y, sync, slot);
        }
        void* s = streams[slot & 1u];
        int32_t origin = map.origin, dx = map.dx, dy = map.dy;
        void* args[] = {&input, &output, &active_w, &coded_w, &h, &src_pitch,
                        &dst_pitch, &is_rgb, &invert_y, &origin, &dx, &dy};
        const Result launched = launch(affine_kernel,
            (coded_w + 127) / 128, (h + 7) / 8, 1, 32, 4, 1, 0, s, args, nullptr);
        if (launched != 0) return false;
        return !sync || stream_sync(s) == 0;
    }

    bool run_scaled(DevicePtr input, DevicePtr output, uint32_t w, uint32_t coded, uint32_t h,
                    uint32_t sp, uint32_t dp, uint32_t rgb, uint32_t inv, const Affine& map,
                    uint32_t lw, uint32_t lh, bool sync = true, uint32_t slot = 0) {
        void* s = streams[slot & 1u];
        int32_t origin=map.origin, dx=map.dx, dy=map.dy;
        float sx=float(lw)/float(w), sy=float(lh)/float(h);
        void* args[]={&input,&output,&w,&coded,&h,&sp,&dp,&rgb,&inv,&origin,&dx,&dy,&lw,&lh,&sx,&sy};
        const Result launched=launch(scale_kernel,(coded+127)/128,(h+7)/8,1,32,4,1,0,s,args,nullptr);
        if (launched != 0) return false;
        return !sync || stream_sync(s) == 0;
    }

    // Pageable synchronous HtoD may return before DMA completes on the
    // default stream. Explicitly order it before the nonblocking kernel.
    bool upload_ready(DevicePtr dst,const void* src,size_t bytes) {
        return upload(dst,src,bytes)==0 && stream_sync(nullptr)==0;
    }
    bool self_test() {
        // Non-square source catches swapped axes, distinct colors catch channel
        // order, and nonzero alpha catches accidental use of the fourth byte.
        constexpr uint32_t sw=8, sh=4, sp=32, dp=16;
        uint8_t input[sp*sh]{};
        DevicePtr test_input=0, test_output=0;
        if (alloc(&test_input, sizeof(input)) != 0) return false;
        if (alloc(&test_output, dp*8*3/2) != 0) { free_mem(test_input); return false; }
        bool ok=true;
        auto clamp = [](int n) { return n<0 ? 0 : n>255 ? 255 : n; };
        auto expected_range = [](int v, bool luma, uint32_t limited) {
            if (!limited) return v;
            if (luma) return 16 + (v*219+127)/255;
            const int d=v-128;
            return 128+(d<0?-1:1)*((std::abs(d)*224+127)/255);
        };
        for (uint32_t rgb=0; rgb<2 && ok; ++rgb) {
            for (uint32_t i=0; i<sw*sh; ++i) {
                const uint8_t r=(i*67+11)%256, g=(i*43+79)%256, b=(i*97+5)%256;
                input[i*4]=rgb?r:b; input[i*4+1]=g; input[i*4+2]=rgb?b:r; input[i*4+3]=0xff;
            }
            ok=upload_ready(test_input, input, sizeof(input));
            for (uint32_t tf=0; tf<8 && ok; ++tf) for (uint32_t inv=0; inv<2 && ok; ++inv) {
                const uint32_t w=(tf&1)?sh:sw, h=(tf&1)?sw:sh, coded=w+4;
                Affine map{};
                if (!affine_map(sw,sh,w,h,sp,tf,inv,map)) { ok=false; break; }
                uint8_t actual[dp*8*3/2]{};
                uint8_t expected[dp*8*3/2]{};
                auto color = [&](uint32_t x,uint32_t y,int& r,int& g,int& b) {
                    if (x>=w) {r=g=b=0;return;}
                    // Independent coordinate reference, not the affine address
                    // calculation used by the kernel.
                    uint32_t sx=0,sy=0;
                    switch(tf) {
                        case 0:sx=x;sy=y;break;
                        case 1:sx=y;sy=sh-1-x;break;
                        case 2:sx=sw-1-x;sy=sh-1-y;break;
                        case 3:sx=sw-1-y;sy=x;break;
                        case 4:sx=sw-1-x;sy=y;break;
                        case 5:sx=y;sy=x;break;
                        case 6:sx=x;sy=sh-1-y;break;
                        default:sx=sw-1-y;sy=sh-1-x;break;
                    }
                    if(inv)sy=sh-1-sy;
                    const auto* p=input+sy*sp+sx*4;
                    r=p[rgb?0:2];g=p[1];b=p[rgb?2:0];
                };
                for(uint32_t y=0;y<h;++y)for(uint32_t x=0;x<coded;++x){
                    int r,g,b;color(x,y,r,g,b);
                    expected[y*dp+x]=uint8_t((54*r+183*g+19*b+128)>>8);
                }
                for(uint32_t y=0;y<h;y+=2)for(uint32_t x=0;x<coded;x+=2){
                    int su=0,sv=0;
                    for(uint32_t j=0;j<2;++j)for(uint32_t i=0;i<2;++i){
                        int r,g,b;color(x+i,y+j,r,g,b);
                        su+=-15*r-49*g+64*b;sv+=64*r-58*g-6*b;
                    }
                    expected[h*dp+(y/2)*dp+x]=uint8_t(clamp(128+((su+256)>>9)));
                    expected[h*dp+(y/2)*dp+x+1]=uint8_t(clamp(128+((sv+256)>>9)));
                }
                // Validate both vector and affine implementations on upright frames.
                for(uint32_t limited=0;limited<2 && ok;++limited)
                    for(int vector=0;vector<=(tf==0?1:0) && ok;++vector){
                        ok=run(test_input,test_output,w,coded,h,sp,dp,rgb|(limited<<1),inv,map,vector!=0)
                            && download(actual,test_output,dp*h*3/2)==0;
                        for(uint32_t y=0;y<h*3/2 && ok;++y)for(uint32_t x=0;x<coded && ok;++x)
                            ok=actual[y*dp+x]==expected_range(expected[y*dp+x],y<h,limited);
                    }
            }
        }
        // Verify nonintegral scaling and edge clamping against an independent
        // scalar bilinear reference. Reuse the test buffer, check coded padding.
        for (uint32_t rgb=0;rgb<2 && ok;++rgb) {
            for(uint32_t i=0;i<sw*sh;++i) {
                input[i*4]=(i*67+11)%256; input[i*4+1]=(i*43+79)%256;
                input[i*4+2]=(i*97+5)%256; input[i*4+3]=255;
            }
            ok=upload_ready(test_input,input,sizeof(input));
            for(uint32_t tf=0;tf<8 && ok;++tf) for(uint32_t inv=0;inv<2 && ok;++inv) {
                constexpr uint32_t w=4,h=6,coded=8;
                const uint32_t lw=(tf&1)?sh:sw,lh=(tf&1)?sw:sh;
                Affine map{};
                if(!affine_map(sw,sh,lw,lh,sp,tf,inv,map)) {ok=false;break;}
                uint8_t actual[dp*8*3/2]{},expected[dp*8*3/2]{};
                auto color=[&](uint32_t x,uint32_t y,int& r,int& g,int& b) {
                    if(x>=w){r=g=b=0;return;}
                    auto clamp_coord=[](double p,uint32_t n){return std::max(0.0,std::min(p,double(n-1)));};
                    const double u=clamp_coord((double(x)+0.5)*lw/w-0.5,lw);
                    const double v=clamp_coord((double(y)+0.5)*lh/h-0.5,lh);
                    uint32_t x0=uint32_t(u),y0=uint32_t(v),x1=std::min(x0+1,lw-1),y1=std::min(y0+1,lh-1);
                    auto pixel=[&](uint32_t xx,uint32_t yy,int c){
                        return double(input[map.origin+int32_t(xx)*map.dx+int32_t(yy)*map.dy+c]);
                    };
                    auto channel=[&](int c){
                        const double a=pixel(x0,y0,c)+(pixel(x1,y0,c)-pixel(x0,y0,c))*(u-x0);
                        const double b=pixel(x0,y1,c)+(pixel(x1,y1,c)-pixel(x0,y1,c))*(u-x0);
                        return int(std::nearbyint(a+(b-a)*(v-y0)));
                    };
                    r=channel(rgb?0:2);g=channel(1);b=channel(rgb?2:0);
                };
                for(uint32_t y=0;y<h;++y)for(uint32_t x=0;x<coded;++x){
                    int r,g,b;color(x,y,r,g,b);
                    expected[y*dp+x]=uint8_t((54*r+183*g+19*b+128)>>8);
                }
                for(uint32_t y=0;y<h;y+=2)for(uint32_t x=0;x<coded;x+=2){
                    int su=0,sv=0;
                    for(uint32_t j=0;j<2;++j)for(uint32_t i=0;i<2;++i){
                        int r,g,b;color(x+i,y+j,r,g,b);
                        su+=-15*r-49*g+64*b;sv+=64*r-58*g-6*b;
                    }
                    expected[h*dp+(y/2)*dp+x]=uint8_t(clamp(128+((su+256)>>9)));
                    expected[h*dp+(y/2)*dp+x+1]=uint8_t(clamp(128+((sv+256)>>9)));
                }
                for(uint32_t limited=0;limited<2 && ok;++limited){
                    ok=run_scaled(test_input,test_output,w,coded,h,sp,dp,rgb|(limited<<1),inv,map,lw,lh)
                        && download(actual,test_output,dp*h*3/2)==0;
                    for(uint32_t y=0;y<h*3/2 && ok;++y)for(uint32_t x=0;x<coded && ok;++x)
                        ok=std::abs(int(actual[y*dp+x])-expected_range(expected[y*dp+x],y<h,limited))<=(x<w?1:0);
                }
            }
        }
        // Verify upright partial dirty row-band update preserves untouched rows
        // and writes exact Y + UV planes for the updated band [2..4).
        if (ok) {
            constexpr uint32_t coded = sw + 4;
            uint8_t base_in[sp * sh]{};
            uint8_t mod_in[sp * sh]{};
            for (uint32_t i = 0; i < sw * sh; ++i) {
                base_in[i * 4] = uint8_t((i * 29 + 13) & 0xff);
                base_in[i * 4 + 1] = uint8_t((i * 53 + 7) & 0xff);
                base_in[i * 4 + 2] = uint8_t((i * 97 + 41) & 0xff);
                base_in[i * 4 + 3] = 0xff;
                mod_in[i * 4] = (i >= sw * 2) ? uint8_t((i * 83 + 199) & 0xff) : base_in[i * 4];
                mod_in[i * 4 + 1] = (i >= sw * 2) ? uint8_t((i * 17 + 131) & 0xff) : base_in[i * 4 + 1];
                mod_in[i * 4 + 2] = (i >= sw * 2) ? uint8_t((i * 61 + 211) & 0xff) : base_in[i * 4 + 2];
                mod_in[i * 4 + 3] = 0xff;
            }
            for (uint32_t limited = 0; limited < 2 && ok; ++limited) {
                uint8_t expected[dp * sh * 3 / 2]{};
                uint8_t actual[dp * sh * 3 / 2]{};
                ok = upload_ready(test_input, mod_in, sizeof(mod_in))
                    && run_vector(test_input, test_output, test_output + uint64_t(sh) * dp,
                                  sw, coded, sh, sp, dp, limited << 1, 0, true)
                    && download(expected, test_output, sizeof(expected)) == 0
                    && upload_ready(test_input, base_in, sizeof(base_in))
                    && run_vector(test_input, test_output, test_output + uint64_t(sh) * dp,
                                  sw, coded, sh, sp, dp, limited << 1, 0, true)
                    && upload_ready(test_input, mod_in + 2 * sp, 2 * sp)
                    && run_vector(test_input, test_output + uint64_t(2) * dp,
                                  test_output + uint64_t(sh) * dp + uint64_t(1) * dp,
                                  sw, coded, 2, sp, dp, limited << 1, 0, true)
                    && download(actual, test_output, sizeof(actual)) == 0;
                for (uint32_t y = 0; y < sh * 3 / 2 && ok; ++y)
                    for (uint32_t x = 0; x < coded && ok; ++x)
                        ok = actual[y * dp + x] == expected[y * dp + x];
            }
        }
        free_mem(test_output); free_mem(test_input);
        return ok;
    }

    int convert(void* lib, DevicePtr output, uint32_t coded_w, uint32_t h, uint32_t dst_pitch,
                const uint8_t* pixels, size_t len, uint32_t active_w, uint32_t src_w, uint32_t src_h,
                uint32_t src_pitch, uint32_t transform, uint32_t is_rgb, uint32_t invert_y,
                uint32_t slot, bool wc_src, uint32_t dirty_y0, uint32_t dirty_y1) {
        Affine map{};
        const uint32_t lw=(transform&1)?src_h:src_w, lh=(transform&1)?src_w:src_h;
        const bool scaled=lw!=active_w || lh!=h;
        if (!pixels || !active_w || !h || h % 2 || active_w % 4 ||
            coded_w % 4 || coded_w < active_w || dst_pitch < coded_w || dst_pitch % 4 ||
            coded_w > 8192 || h > 8192 || is_rgb > 3 || slot >= 2 ||
            !affine_map(src_w,src_h,lw,lh,src_pitch,transform,invert_y,map) ||
            uint64_t(src_pitch)*src_h > len) return 0;
        const size_t bytes = size_t(src_pitch) * src_h;
        if (!attempted && !init(lib, bytes)) return 0;
        if (!available || bytes != capacity) return 0;
        // A runtime failure after launch is fatal to this native worker. Do not
        // reuse a potentially corrupted CUDA/Vulkan shared surface.
        if (scaled) {
            if (!upload_async_or_ready(slot, staging[slot], pixels, bytes, wc_src)) return -1;
            if (!run_scaled(staging[slot], output, active_w, coded_w, h, src_pitch, dst_pitch,
                            is_rgb, invert_y, map, lw, lh, false, slot)) return -1;
            if (event_record(ada_done[slot], streams[slot]) != 0) return -1;
            ada_pending[slot].store(true, std::memory_order_release);
            return 3;
        }
        const bool vector_path = transform == 0 && src_pitch % 16 == 0;
        const bool partial_band = vector_path && invert_y == 0 &&
            dirty_y1 > dirty_y0 && dirty_y1 <= h &&
            (dirty_y0 % 2 == 0) && (dirty_y1 % 2 == 0) &&
            (dirty_y1 - dirty_y0) < (h / 2);
        if (partial_band) {
            const uint32_t band_h = dirty_y1 - dirty_y0;
            const size_t src_off = size_t(dirty_y0) * src_pitch;
            const size_t band_bytes = size_t(band_h) * src_pitch;
            if (!upload_async_or_ready(slot, staging[slot], pixels + src_off, band_bytes, wc_src)) return -1;
            const DevicePtr y_dst = output + uint64_t(dirty_y0) * dst_pitch;
            const DevicePtr uv_dst = output + uint64_t(h) * dst_pitch + uint64_t(dirty_y0 / 2) * dst_pitch;
            if (!run_vector(staging[slot], y_dst, uv_dst, active_w, coded_w, band_h,
                            src_pitch, dst_pitch, is_rgb, 0, false, slot)) return -1;
            if (event_record(ada_done[slot], streams[slot]) != 0) return -1;
            ada_pending[slot].store(true, std::memory_order_release);
            return 4;
        }
        const GraphKey key{staging[slot], output, active_w, coded_w, h, src_pitch, dst_pitch, is_rgb, invert_y,
                           map.origin, map.dx, map.dy, vector_path};
        const int graph_result = run_graph(pixels, bytes, key, slot, wc_src);
        if (graph_result < 0) return -1;
        if (graph_result > 0) return 2;
        if (!upload_async_or_ready(slot, staging[slot], pixels, bytes, wc_src)) return -1;
        if (!run(staging[slot], output, active_w, coded_w, h, src_pitch, dst_pitch, is_rgb, invert_y,
                 map, vector_path, false, slot)) return -1;
        if (event_record(ada_done[slot], streams[slot]) != 0) return -1;
        ada_pending[slot].store(true, std::memory_order_release);
        return 1;
    }
};

struct DmabufMmapCache {
    static constexpr size_t kSlots = 4;
    struct Entry {
        uint64_t dev = 0;
        uint64_t ino = 0;
        void* mapped = nullptr;
        size_t len = 0;
        int dup_fd = -1;
    };
    Entry entries[kSlots]{};
    size_t lru = 0;

    static void release_entry(Entry& e) noexcept {
        if (e.mapped) ::munmap(e.mapped, e.len);
        if (e.dup_fd >= 0) ::close(e.dup_fd);
        e = Entry{};
    }

    void clear() noexcept {
        for (auto& e : entries) release_entry(e);
        lru = 0;
    }

    void* map_or_get(int dmabuf_fd, size_t dmabuf_len) noexcept {
        struct stat st{};
        if (::fstat(dmabuf_fd, &st) != 0) return nullptr;
        const uint64_t dev = static_cast<uint64_t>(st.st_dev);
        const uint64_t ino = static_cast<uint64_t>(st.st_ino);
        for (auto& e : entries) {
            if (e.mapped && e.dev == dev && e.ino == ino) {
                if (e.len >= dmabuf_len) return e.mapped;
                release_entry(e);
                break;
            }
        }
        // Keep a dup'd fd alive while mapped so the kernel cannot recycle (st_dev, st_ino).
        const int dup_fd = ::fcntl(dmabuf_fd, F_DUPFD_CLOEXEC, 0);
        if (dup_fd < 0) return nullptr;
        void* mapped = ::mmap(nullptr, dmabuf_len, PROT_READ, MAP_SHARED, dup_fd, 0);
        if (mapped == MAP_FAILED) {
            ::close(dup_fd);
            return nullptr;
        }
        Entry* target = nullptr;
        for (auto& e : entries) {
            if (!e.mapped) {
                target = &e;
                break;
            }
        }
        if (!target) {
            target = &entries[lru++ % kSlots];
            release_entry(*target);
        }
        target->dev = dev;
        target->ino = ino;
        target->mapped = mapped;
        target->len = dmabuf_len;
        target->dup_fd = dup_fd;
        return target->mapped;
    }
};
} // namespace

struct DesktopEncoder {
    pico_nvenc::DirectStereoNvenc encoder;
    std::vector<uint8_t> au;
    AdaConverter ada;
    DmabufMmapCache dmabuf_mmaps;

    void* take_ada_wait_event(uint32_t slot) noexcept {
        if (slot >= 2) return nullptr;
        if (!ada.ada_pending[slot].exchange(false, std::memory_order_acq_rel)) return nullptr;
        return ada.ada_done[slot];
    }

    bool wait_ada_slot(uint32_t slot) noexcept {
        if (slot >= 2) return false;
        if (!ada.ada_pending[slot].exchange(false, std::memory_order_acq_rel)) return true;
        return encoder.WithDesktopCuda([&](void*, DevicePtr, uint32_t, uint32_t, uint32_t) {
            return ada.sync_ada_event(slot) ? 1 : 0;
        }, false) == 1;
    }

    ~DesktopEncoder() {
        dmabuf_mmaps.clear();
        if (ada.attempted) encoder.WithDesktopCuda([&](void*, DevicePtr, uint32_t, uint32_t, uint32_t) {
            ada.release();
            return 1;
        });
    }
};
extern "C" {
void* pico_nvenc_open_rgb(const uint8_t* uuid, uint32_t w, uint32_t h, uint32_t stride,
                          uint32_t fps, uint32_t codec, uint32_t kbps, uint32_t abgr) noexcept {
    DesktopEncoder* d = nullptr;
    try {
        if (!uuid || abgr > 1) return nullptr;
        d = new DesktopEncoder;
        int fd = -1;
        const auto format = abgr ? NV_ENC_BUFFER_FORMAT_ABGR : NV_ENC_BUFFER_FORMAT_ARGB;
        if (d->encoder.Init(uuid, true, fd, 0, 0, w, h, fps, codec, kbps, nullptr,
                            stride, true, 0, format)) return d;
    } catch (...) {}
    delete d;
    return nullptr;
}

int pico_nvenc_upload_rgb(void* ptr, const uint8_t* pixels, size_t len) noexcept {
    try { return ptr && static_cast<DesktopEncoder*>(ptr)->encoder.UploadDesktopRgb(pixels, len); }
    catch (...) { return 0; }
}

void* pico_nvenc_open(const uint8_t* uuid, int fd, uint64_t allocation, uint64_t size,
                      uint32_t width, uint32_t height, uint32_t pitch, uint32_t fps,
                      uint32_t codec, uint32_t kbps, uint32_t limited,
                      uint32_t bit_depth_10, uint32_t quality_tier,
                      int cuda_sched, int io_streams, int intra_refresh,
                      char* error_out, size_t error_len) noexcept {
    // The bridge always consumes the passed descriptor, including on failure.
    DesktopEncoder* d = nullptr;
    try {
        d = new DesktopEncoder;
        std::string error;
        if (d->encoder.Init(uuid, true, fd, allocation, size, width, height, fps,
                            codec, kbps, &error, pitch, limited != 0, 0,
                            NV_ENC_BUFFER_FORMAT_UNDEFINED, bit_depth_10 != 0, quality_tier,
                            cuda_sched, io_streams, intra_refresh)) return d;
        if (error_out && error_len) std::snprintf(error_out, error_len, "%s", error.c_str());
    } catch (...) {
        if (error_out && error_len) std::snprintf(error_out, error_len, "%s", "native encoder exception");
    }
    if (fd >= 0) ::close(fd);
    delete d;
    return nullptr;
}
// Returns 4 for partial dirty row-band, 3 for scaled, 2 for graph, 1 for direct success,
// 0 on unsupported device/geometry/JIT and -1 on a runtime fault.
// Caller must already have released Vulkan ownership.
int pico_nvenc_ada_convert_band(void* ptr, const uint8_t* pixels, size_t len,
                                uint32_t active_w, uint32_t src_w, uint32_t src_h,
                                uint32_t src_pitch, uint32_t transform, uint32_t is_rgb,
                                uint32_t invert_y, uint32_t slot,
                                uint32_t dirty_y0, uint32_t dirty_y1) noexcept {
    try {
        if (!ptr || slot > 1) return -1;
        auto* d = static_cast<DesktopEncoder*>(ptr);
        return d->encoder.WithDesktopCuda([&](void* lib, DevicePtr dst, uint32_t w, uint32_t h, uint32_t pitch) {
            return d->ada.convert(lib, dst, w, h, pitch, pixels, len, active_w, src_w, src_h,
                                  src_pitch, transform, is_rgb, invert_y, slot, false, dirty_y0, dirty_y1);
        }, slot == 1);
    } catch (...) { return -1; }
}
int pico_nvenc_ada_convert(void* ptr, const uint8_t* pixels, size_t len,
                          uint32_t active_w, uint32_t src_w, uint32_t src_h,
                          uint32_t src_pitch, uint32_t transform, uint32_t is_rgb,
                          uint32_t invert_y, uint32_t slot) noexcept {
    return pico_nvenc_ada_convert_band(ptr, pixels, len, active_w, src_w, src_h,
                                       src_pitch, transform, is_rgb, invert_y, slot, 0, 0);
}
// Direct linear DMA-BUF -> Ada SM 8.9 PTX / CUDA Graph converter (WC VMOVNTDQA staging + async CUevent).
int pico_nvenc_ada_convert_dmabuf_band(void* ptr, int dmabuf_fd, size_t dmabuf_len, uint32_t offset,
                                       uint32_t active_w, uint32_t src_w, uint32_t src_h,
                                       uint32_t src_pitch, uint32_t transform, uint32_t is_rgb,
                                       uint32_t invert_y, uint32_t slot,
                                       uint32_t dirty_y0, uint32_t dirty_y1) noexcept {
    try {
        if (!ptr || dmabuf_fd < 0 || slot > 1 || dmabuf_len == 0 || offset >= dmabuf_len) return -1;
        const size_t min_len = static_cast<size_t>(offset) + static_cast<size_t>(src_pitch) * src_h;
        if (dmabuf_len < min_len) return -1;
        auto* d = static_cast<DesktopEncoder*>(ptr);
        if (d->ada.attempted && !d->ada.available) return 0;
#if __has_include(<linux/dma-buf.h>)
        struct dma_buf_sync sync_start{};
        sync_start.flags = DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ;
        (void)::ioctl(dmabuf_fd, DMA_BUF_IOCTL_SYNC, &sync_start);
#endif
        void* mapped = d->dmabuf_mmaps.map_or_get(dmabuf_fd, dmabuf_len);
        if (!mapped) {
#if __has_include(<linux/dma-buf.h>)
            struct dma_buf_sync sync_end{};
            sync_end.flags = DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ;
            (void)::ioctl(dmabuf_fd, DMA_BUF_IOCTL_SYNC, &sync_end);
#endif
            return 0; // fall back cleanly to Vulkan DMA-BUF import
        }
        const uint8_t* pixels = static_cast<const uint8_t*>(mapped) + offset;
        const size_t avail = dmabuf_len - offset;
        const int rc = d->encoder.WithDesktopCuda([&](void* lib, DevicePtr dst, uint32_t w, uint32_t h, uint32_t pitch) {
            return d->ada.convert(lib, dst, w, h, pitch, pixels, avail, active_w, src_w, src_h,
                                  src_pitch, transform, is_rgb, invert_y, slot, true, dirty_y0, dirty_y1);
        }, slot == 1);
#if __has_include(<linux/dma-buf.h>)
        struct dma_buf_sync sync_end{};
        sync_end.flags = DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ;
        (void)::ioctl(dmabuf_fd, DMA_BUF_IOCTL_SYNC, &sync_end);
#endif
        if (!d->ada.available) {
            d->dmabuf_mmaps.clear();
        }
        return rc;
    } catch (...) { return -1; }
}
int pico_nvenc_ada_convert_dmabuf(void* ptr, int dmabuf_fd, size_t dmabuf_len, uint32_t offset,
                                  uint32_t active_w, uint32_t src_w, uint32_t src_h,
                                  uint32_t src_pitch, uint32_t transform, uint32_t is_rgb,
                                  uint32_t invert_y, uint32_t slot) noexcept {
    return pico_nvenc_ada_convert_dmabuf_band(ptr, dmabuf_fd, dmabuf_len, offset, active_w, src_w,
                                              src_h, src_pitch, transform, is_rgb, invert_y, slot, 0, 0);
}
int pico_nvenc_ada_sync_slot(void* ptr, uint32_t slot) noexcept {
    try {
        if (!ptr || slot > 1) return 0;
        return static_cast<DesktopEncoder*>(ptr)->wait_ada_slot(slot) ? 1 : 0;
    } catch (...) { return 0; }
}
void pico_nvenc_wc_memcpy(void* dst, const void* src, size_t len) noexcept {
    if (dst && src && len) wc_memcpy(dst, src, len);
}
int pico_nvenc_bitrate(void* ptr, uint32_t kbps) noexcept {
    try { return static_cast<DesktopEncoder*>(ptr)->encoder.ReconfigureBitrate(kbps); }
    catch (...) { return 0; }
}
int pico_nvenc_intra_refresh_active(void* ptr) noexcept {
    try { return ptr && static_cast<DesktopEncoder*>(ptr)->encoder.IntraRefreshActive() ? 1 : 0; }
    catch (...) { return 0; }
}
int pico_nvenc_temporal_aq_active(void* ptr) noexcept {
    try { return ptr && static_cast<DesktopEncoder*>(ptr)->encoder.TemporalAqActive() ? 1 : 0; }
    catch (...) { return 0; }
}
uint32_t pico_nvenc_active_slices(void* ptr) noexcept {
    try { return ptr ? static_cast<DesktopEncoder*>(ptr)->encoder.ActiveSlices() : 1u; }
    catch (...) { return 1u; }
}
int pico_nvenc_io_streams_bound(void* ptr) noexcept {
    try { return ptr && static_cast<DesktopEncoder*>(ptr)->encoder.IoCudaStreamsBound() ? 1 : 0; }
    catch (...) { return 0; }
}
int pico_nvenc_frame(void* ptr, int idr, const uint8_t** data, size_t* len) noexcept {
    try {
        if (!ptr) return 0;
        auto* d = static_cast<DesktopEncoder*>(ptr);
        if (!d->wait_ada_slot(0)) return 0;
        bool keyframe = false;
        if (!d->encoder.EncodeEye(0, idr != 0, d->au, keyframe)) return 0;
        *data = d->au.data();
        *len = d->au.size();
        return 1;
    } catch (...) { return 0; }
}
int pico_nvenc_import_slot(void* ptr,int fd,uint64_t allocation,uint64_t bytes) noexcept {
    int result=0;
    try{result=static_cast<DesktopEncoder*>(ptr)->encoder.EnableDesktopExternalSlot(fd,allocation,bytes);}
    catch(...){}
    if(fd>=0)::close(fd);
    return result;
}
int pico_nvenc_import_timeline(void* ptr, uint32_t slot, int fd) noexcept {
    int result = 0;
    try {
        if (ptr && slot <= 1) {
            result = static_cast<DesktopEncoder*>(ptr)->encoder.ImportDesktopTimeline(slot, fd) ? 1 : 0;
        }
    } catch (...) {}
    if (fd >= 0) ::close(fd);
    return result;
}
int pico_nvenc_enable_snapshot(void* ptr) noexcept {
    try{return static_cast<DesktopEncoder*>(ptr)->encoder.EnableDesktopSnapshot();}catch(...){return 0;}
}
int pico_nvenc_copy_snapshot(void* ptr) noexcept {
    try {
        if (!ptr) return 0;
        auto* d = static_cast<DesktopEncoder*>(ptr);
        if (!d->wait_ada_slot(0)) return 0;
        return d->encoder.CopyDesktopSnapshot();
    } catch (...) { return 0; }
}
using PicoNvencBitstreamCb = void (*)(const uint8_t* data, size_t len, int keyframe, void* user);

int pico_nvenc_encode_cb(void* ptr, uint32_t slot, int idr,
                         PicoNvencBitstreamCb cb, void* user) noexcept {
    try {
        if (!ptr || slot > 1 || !cb) return 0;
        auto* d = static_cast<DesktopEncoder*>(ptr);
        void* wait_ev = d->take_ada_wait_event(slot);
        return d->encoder.WithDesktopBitstream(idr != 0, slot == 1,
            [&](const pico_nvenc::DirectStereoNvenc::BitstreamView& view) {
                cb(view.data, view.size, view.idr ? 1 : 0, user);
            }, wait_ev) ? 1 : 0;
    } catch (...) { return 0; }
}

int pico_nvenc_encode_cb_timeline(void* ptr, uint32_t slot, int idr,
                                  uint64_t wait_val, uint64_t signal_val,
                                  PicoNvencBitstreamCb cb, void* user) noexcept {
    try {
        if (!ptr || slot > 1 || !cb) return 0;
        auto* d = static_cast<DesktopEncoder*>(ptr);
        void* wait_ev = d->take_ada_wait_event(slot);
        return d->encoder.WithDesktopBitstreamTimeline(idr != 0, slot == 1, wait_val, signal_val,
            [&](const pico_nvenc::DirectStereoNvenc::BitstreamView& view) {
                cb(view.data, view.size, view.idr ? 1 : 0, user);
            }, wait_ev) ? 1 : 0;
    } catch (...) { return 0; }
}

int pico_nvenc_slot_frame(void* ptr,uint32_t slot,int idr,const uint8_t** data,size_t* len) noexcept {
    try{
        if(!ptr || slot>1)return 0;
        auto* d=static_cast<DesktopEncoder*>(ptr);
        if(!d->wait_ada_slot(slot))return 0;
        bool keyframe=false;
        if(!d->encoder.EncodeEye(0,idr!=0,d->au,keyframe,slot==1))return 0;
        *data=d->au.data();*len=d->au.size();return 1;
    }catch(...){return 0;}
}
void pico_nvenc_close(void* ptr) noexcept { delete static_cast<DesktopEncoder*>(ptr); }
}

#if __has_include(<vulkan/vulkan.h>)
#include <vulkan/vulkan.h>
extern "C" size_t pico_vk_abi_size(uint32_t id) {
    switch (id) {
        case 0: return sizeof(VkPhysicalDeviceProperties);
        case 1: return sizeof(VkPhysicalDeviceProperties2);
        case 2: return sizeof(VkPhysicalDeviceMemoryProperties);
        case 3: return sizeof(VkPhysicalDeviceIDProperties);
        case 4: return sizeof(VkFormatProperties2);
        case 5: return sizeof(VkDrmFormatModifierPropertiesEXT);
        case 6: return sizeof(VkDrmFormatModifierPropertiesListEXT);
        case 7: return sizeof(VkBufferMemoryBarrier);
        case 8: return sizeof(VkImageMemoryBarrier);
        case 9: return sizeof(VkImageCreateInfo);
        case 10: return sizeof(VkMemoryAllocateInfo);
        case 11: return sizeof(VkPhysicalDeviceTimelineSemaphoreFeatures);
        case 12: return sizeof(VkSemaphoreCreateInfo);
        case 13: return sizeof(VkSemaphoreTypeCreateInfo);
        case 14: return sizeof(VkExportSemaphoreCreateInfo);
        case 15: return sizeof(VkSemaphoreGetFdInfoKHR);
        case 16: return sizeof(VkTimelineSemaphoreSubmitInfo);
        case 17: return sizeof(VkPhysicalDeviceFeatures2);
        case 18: return sizeof(VkImportSemaphoreFdInfoKHR);
        default: return 0;
    }
}
#else
extern "C" size_t pico_vk_abi_size(uint32_t) { return 0; }
#endif

#if __has_include(<linux/dma-buf.h>)
#include <linux/dma-buf.h>
extern "C" void pico_dmabuf_sync_file_ioctls(unsigned long* export_req, unsigned long* import_req) {
    if (export_req) *export_req = static_cast<unsigned long>(DMA_BUF_IOCTL_EXPORT_SYNC_FILE);
    if (import_req) *import_req = static_cast<unsigned long>(DMA_BUF_IOCTL_IMPORT_SYNC_FILE);
}
#else
extern "C" void pico_dmabuf_sync_file_ioctls(unsigned long* export_req, unsigned long* import_req) {
    if (export_req) *export_req = 0;
    if (import_req) *import_req = 0;
}
#endif
