// Direct Intel oneVPL (libvpl.so.2 via dlopen) + libva VPP encoder.
// Bypasses libavcodec completely for lower overhead, Game-Streaming scenario
// hints, and fast in-session bitrate reconfiguration.
#define _GNU_SOURCE
#define MFX_DEPRECATED_OFF
#define ONEVPL_EXPERIMENTAL
#include <vpl/mfxdispatcher.h>
#include <vpl/mfxmemory.h>
#include <vpl/mfxvideo.h>
#include <va/va.h>
#include <va/va_drm.h>
#include <va/va_drmcommon.h>
#include <va/va_vpp.h>
#include <dlfcn.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/stat.h>

typedef mfxLoader (*pfn_MFXLoad)(void);
typedef void (*pfn_MFXUnload)(mfxLoader);
typedef mfxConfig (*pfn_MFXCreateConfig)(mfxLoader);
typedef mfxStatus (*pfn_MFXSetConfigFilterProperty)(mfxConfig, const mfxU8 *, mfxVariant);
typedef mfxStatus (*pfn_MFXCreateSession)(mfxLoader, mfxU32, mfxSession *);
typedef mfxStatus (*pfn_MFXClose)(mfxSession);
typedef mfxStatus (*pfn_MFXVideoCORE_SetHandle)(mfxSession, mfxHandleType, mfxHDL);
typedef mfxStatus (*pfn_MFXVideoCORE_GetHandle)(mfxSession, mfxHandleType, mfxHDL *);
typedef mfxStatus (*pfn_MFXVideoCORE_SyncOperation)(mfxSession, mfxSyncPoint, mfxU32);
typedef mfxStatus (*pfn_MFXVideoENCODE_Init)(mfxSession, mfxVideoParam *);
typedef mfxStatus (*pfn_MFXVideoENCODE_Reset)(mfxSession, mfxVideoParam *);
typedef mfxStatus (*pfn_MFXVideoENCODE_Close)(mfxSession);
typedef mfxStatus (*pfn_MFXVideoENCODE_EncodeFrameAsync)(
    mfxSession, mfxEncodeCtrl *, mfxFrameSurface1 *, mfxBitstream *, mfxSyncPoint *);
typedef mfxStatus (*pfn_MFXMemory_GetSurfaceForEncode)(mfxSession, mfxFrameSurface1 **);

#define PICO_VPL_SLOTS 4

typedef struct {
    void *vpl_lib;
    pfn_MFXLoad fn_load;
    pfn_MFXUnload fn_unload;
    pfn_MFXCreateConfig fn_cfg;
    pfn_MFXSetConfigFilterProperty fn_filter;
    pfn_MFXCreateSession fn_create;
    pfn_MFXClose fn_close;
    pfn_MFXVideoCORE_SetHandle fn_sethdl;
    pfn_MFXVideoCORE_GetHandle fn_gethdl;
    pfn_MFXVideoCORE_SyncOperation fn_sync;
    mfxMemoryInterface *mem_iface;
    int slot_is_nv12[PICO_VPL_SLOTS];
    unsigned slot_w[PICO_VPL_SLOTS], slot_h[PICO_VPL_SLOTS];
    int direct_nv12_disabled;
    int direct_nv12_used;
    pfn_MFXVideoENCODE_Init fn_init;
    pfn_MFXVideoENCODE_Reset fn_reset;
    pfn_MFXVideoENCODE_Close fn_eclose;
    pfn_MFXVideoENCODE_EncodeFrameAsync fn_enc;
    pfn_MFXMemory_GetSurfaceForEncode fn_getsurf;

    mfxLoader loader;
    mfxSession session;
    int enc_open;

    int drm_fd;
    VADisplay display;
    int va_inited;
    VAConfigID config;
    VAContextID context;
    VASurfaceID inputs[PICO_VPL_SLOTS];
    VABufferID pipelines[PICO_VPL_SLOTS];
    VASurfaceID slot_fence_dst[PICO_VPL_SLOTS];
    mfxFrameSurface1 *slot_fence_surf[PICO_VPL_SLOTS];
    VARectangle region;
    VARectangle src_region[PICO_VPL_SLOTS];
    int has_src_region[PICO_VPL_SLOTS];

#define VPL_MAX_INFLIGHT 2

    mfxFrameSurface1 *cached;
    mfxBitstream bs[VPL_MAX_INFLIGHT];
    mfxSyncPoint sp[VPL_MAX_INFLIGHT];
    mfxFrameSurface1 *inflight_surf[VPL_MAX_INFLIGHT];
    int inflight_head, inflight_count;
    int async_depth;

    mfxVideoParam param;
    mfxExtCodingOption co;
    mfxExtCodingOption2 co2;
    mfxExtCodingOption3 co3;
    mfxExtVideoSignalInfo vsi;
    mfxExtHEVCTiles tiles;
    mfxExtBuffer *exts[5];

    unsigned width, height, pad, rotation;
    int codec_id, fps, bt601, full, p010, low_power;
    int intra_refresh_active;
    int64_t pts, last_packet_pts;
} PicoVpl;

#define CHECK_VA(x) do { VAStatus rc = (x); if (rc != VA_STATUS_SUCCESS) { snprintf(error, 256, "%s: %s", #x, vaErrorStr(rc)); goto fail; } } while (0)
#define REQUIRE(x) do { if (!(x)) { snprintf(error, 256, "failed: %s", #x); goto fail; } } while (0)

static unsigned align16(unsigned v) { return (v + 15u) & ~15u; }

static void release_surface(mfxFrameSurface1 **s) {
    if (s && *s) {
        if ((*s)->FrameInterface && (*s)->FrameInterface->Release) {
            (*s)->FrameInterface->Release(*s);
        }
        *s = NULL;
    }
}

static unsigned drm_to_va_fourcc(unsigned drm) {
    if (drm == VA_FOURCC('X', 'R', '2', '4')) return VA_FOURCC_BGRX;
    if (drm == VA_FOURCC('A', 'R', '2', '4')) return VA_FOURCC_BGRA;
    if (drm == VA_FOURCC('X', 'B', '2', '4')) return VA_FOURCC_RGBX;
    if (drm == VA_FOURCC('A', 'B', '2', '4')) return VA_FOURCC_RGBA;
    return 0;
}

static mfxU32 codec_id_to_mfx(int codec_id) {
    if (codec_id == 1) return MFX_CODEC_AVC;
    if (codec_id == 2) return MFX_CODEC_HEVC;
    if (codec_id == 3) return MFX_CODEC_AV1;
    return 0;
}

static int supports_low_power(VADisplay dpy, int codec_id, int p010) {
    VAProfile profile = VAProfileNone;
    if (codec_id == 1) profile = VAProfileH264High;
    else if (codec_id == 2) profile = p010 ? VAProfileHEVCMain10 : VAProfileHEVCMain;
    else if (codec_id == 3) profile = VAProfileAV1Profile0;
    else return 0;

    int max_eps = vaMaxNumEntrypoints(dpy);
    if (max_eps <= 0) return 0;
    VAEntrypoint *eps = calloc((size_t)max_eps, sizeof(*eps));
    if (!eps) return 0;
    int count = 0;
    int ok = 0;
    if (vaQueryConfigEntrypoints(dpy, profile, eps, &count) == VA_STATUS_SUCCESS) {
        for (int i = 0; i < count; i++) {
            if (eps[i] == VAEntrypointEncSliceLP) {
                ok = 1;
                break;
            }
        }
    }
    free(eps);
    return ok;
}

static void apply_bitrate(PicoVpl *s, int kbps) {
    if (kbps < 500) kbps = 500;
    if (kbps > 1000000) kbps = 1000000;
    mfxU32 mult = (mfxU32)((kbps + 59999) / 60000);
    if (mult < 1) mult = 1;
    mfxU32 target = (mfxU32)kbps / mult;
    if (target < 1) target = 1;
    if (target > 65535u) target = 65535u;
    int64_t buf_bits = ((int64_t)kbps * 1000LL * 2LL) / (s->fps > 0 ? s->fps : 60);
    int64_t buf_kb = buf_bits / 8000LL;
    if (buf_kb < 500) buf_kb = 500;
    if (s->codec_id == 2) {
        int64_t px_kb = ((int64_t)(s->width + s->pad) * (int64_t)s->height * 2LL) / 8000LL;
        if (px_kb < 500) px_kb = 500;
        if (buf_kb < px_kb) buf_kb = px_kb;
    }
    mfxU32 scaled_buf = (mfxU32)(buf_kb / (int64_t)mult);
    if (scaled_buf < 1) scaled_buf = 1;
    if (scaled_buf > 65535u) scaled_buf = 65535u;
    s->param.mfx.BRCParamMultiplier = (mfxU16)mult;
    s->param.mfx.TargetKbps = (mfxU16)target;
    s->param.mfx.MaxKbps = (mfxU16)target;
    s->param.mfx.BufferSizeInKB = (mfxU16)scaled_buf;
    s->param.mfx.InitialDelayInKB = (mfxU16)(scaled_buf / 2u ? scaled_buf / 2u : 1u);
}

static void drain_inflight(PicoVpl *s) {
    if (!s) return;
    while (s->inflight_count > 0) {
        int idx = s->inflight_head;
        if (s->sp[idx] && s->fn_sync && s->session) {
            s->fn_sync(s->session, s->sp[idx], 1000);
            s->sp[idx] = NULL;
        }
        release_surface(&s->inflight_surf[idx]);
        s->inflight_head = (s->inflight_head + 1) % VPL_MAX_INFLIGHT;
        s->inflight_count--;
    }
    s->inflight_head = 0;
}

void pico_vpl_close(PicoVpl *s) {
    if (!s) return;
    drain_inflight(s);
    for (int i = 0; i < PICO_VPL_SLOTS; i++) {
        if (s->slot_fence_dst[i] != VA_INVALID_ID && s->va_inited) {
            vaSyncSurface(s->display, s->slot_fence_dst[i]);
        }
        release_surface(&s->slot_fence_surf[i]);
    }
    release_surface(&s->cached);
    for (int i = 0; i < VPL_MAX_INFLIGHT; i++) {
        free(s->bs[i].Data);
        s->bs[i].Data = NULL;
    }
    if (s->enc_open && s->fn_eclose && s->session) {
        s->fn_eclose(s->session);
        s->enc_open = 0;
    }
    if (s->session && s->fn_close) {
        s->fn_close(s->session);
        s->session = NULL;
    }
    if (s->loader && s->fn_unload) {
        s->fn_unload(s->loader);
        s->loader = NULL;
    }
    if (s->va_inited) {
        for (int i = 0; i < PICO_VPL_SLOTS; i++) {
            if (s->pipelines[i] != VA_INVALID_ID) vaDestroyBuffer(s->display, s->pipelines[i]);
            if (s->inputs[i] != VA_INVALID_ID) vaDestroySurfaces(s->display, &s->inputs[i], 1);
        }
        if (s->context != VA_INVALID_ID) vaDestroyContext(s->display, s->context);
        if (s->config != VA_INVALID_ID) vaDestroyConfig(s->display, s->config);
        vaTerminate(s->display);
        s->va_inited = 0;
    }
    if (s->drm_fd >= 0) {
        close(s->drm_fd);
        s->drm_fd = -1;
    }
    if (s->vpl_lib) {
        dlclose(s->vpl_lib);
        s->vpl_lib = NULL;
    }
    free(s);
}

#include "native_vpl_c/init.inc"
#include "native_vpl_c/slots.inc"
#include "native_vpl_c/encode.inc"
