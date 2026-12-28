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
    int slot_is_nv12[2];
    unsigned slot_w[2], slot_h[2];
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
#define PICO_VPL_SLOTS 4
    VASurfaceID inputs[PICO_VPL_SLOTS];
    VABufferID pipelines[PICO_VPL_SLOTS];
    VASurfaceID slot_fence_dst[PICO_VPL_SLOTS];
    mfxFrameSurface1 *slot_fence_surf[PICO_VPL_SLOTS];
    VARectangle region;
    VARectangle src_region[2];
    int has_src_region[2];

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

static int load_vpl_syms(PicoVpl *s, char *error) {
    s->vpl_lib = dlopen("libvpl.so.2", RTLD_NOW | RTLD_LOCAL);
    if (!s->vpl_lib) {
        snprintf(error, 256, "dlopen(libvpl.so.2): %s", dlerror());
        return -1;
    }
#define LOAD(field, sym) do { \
    s->field = dlsym(s->vpl_lib, sym); \
    if (!s->field) { snprintf(error, 256, "missing symbol %s", sym); return -1; } \
} while (0)
    LOAD(fn_load, "MFXLoad");
    LOAD(fn_unload, "MFXUnload");
    LOAD(fn_cfg, "MFXCreateConfig");
    LOAD(fn_filter, "MFXSetConfigFilterProperty");
    LOAD(fn_create, "MFXCreateSession");
    LOAD(fn_close, "MFXClose");
    LOAD(fn_sethdl, "MFXVideoCORE_SetHandle");
    LOAD(fn_sync, "MFXVideoCORE_SyncOperation");
    LOAD(fn_init, "MFXVideoENCODE_Init");
    LOAD(fn_reset, "MFXVideoENCODE_Reset");
    LOAD(fn_eclose, "MFXVideoENCODE_Close");
    LOAD(fn_enc, "MFXVideoENCODE_EncodeFrameAsync");
    LOAD(fn_getsurf, "MFXMemory_GetSurfaceForEncode");
    s->fn_gethdl = dlsym(s->vpl_lib, "MFXVideoCORE_GetHandle");
#undef LOAD
    return 0;
}

PicoVpl *pico_vpl_open(const char *node, unsigned w, unsigned h, unsigned pad,
                       unsigned rotation, int codec_id, int fps, int kbps,
                       int bt601, int full, int p010, int low_power,
                       int tile_cols, int async_depth, char *error) {
    PicoVpl *s = calloc(1, sizeof(*s));
    REQUIRE(s);
    if (async_depth < 1) async_depth = 1;
    if (async_depth > VPL_MAX_INFLIGHT) async_depth = VPL_MAX_INFLIGHT;
    s->async_depth = async_depth;
    s->drm_fd = -1;
    s->config = s->context = VA_INVALID_ID;
    for (int i = 0; i < PICO_VPL_SLOTS; i++) {
        s->inputs[i] = s->slot_fence_dst[i] = VA_INVALID_ID;
        s->pipelines[i] = VA_INVALID_ID;
    }
    mfxU32 mfx_codec = codec_id_to_mfx(codec_id);
    REQUIRE(mfx_codec != 0);
    REQUIRE(!p010 || codec_id == 2);
    REQUIRE(node && w >= 16 && h >= 16 && fps >= 15);
    s->width = w;
    s->height = h;
    s->pad = pad;
    s->rotation = rotation;
    s->codec_id = codec_id;
    s->fps = fps;
    s->bt601 = bt601;
    s->full = full;
    s->p010 = p010;
    s->low_power = low_power;
    s->last_packet_pts = -1;

    s->drm_fd = open(node, O_RDWR | O_CLOEXEC);
    if (s->drm_fd < 0) {
        snprintf(error, 256, "open(%s) failed", node);
        goto fail;
    }
    s->display = vaGetDisplayDRM(s->drm_fd);
    REQUIRE(s->display != NULL);
    int maj = 0, min = 0;
    CHECK_VA(vaInitialize(s->display, &maj, &min));
    s->va_inited = 1;

    if (low_power && !supports_low_power(s->display, codec_id, p010)) {
        snprintf(error, 256, "low_power VA entrypoint unsupported");
        goto fail;
    }

    CHECK_VA(vaCreateConfig(s->display, VAProfileNone, VAEntrypointVideoProc, NULL, 0, &s->config));
    CHECK_VA(vaCreateContext(s->display, s->config, w + pad, h, VA_PROGRESSIVE, NULL, 0, &s->context));
    VAProcPipelineCaps caps = {0};
    CHECK_VA(vaQueryVideoProcPipelineCaps(s->display, s->context, NULL, 0, &caps));
    REQUIRE(!rotation || (caps.rotation_flags & (1u << rotation)));

    if (load_vpl_syms(s, error) < 0) goto fail;

    s->loader = s->fn_load();
    REQUIRE(s->loader != NULL);
    mfxConfig cfg = s->fn_cfg(s->loader);
    REQUIRE(cfg != NULL);
    mfxVariant v = {0};
    v.Version.Version = MFX_VARIANT_VERSION;
    v.Type = MFX_VARIANT_TYPE_U32;
    v.Data.U32 = MFX_IMPL_TYPE_HARDWARE;
    REQUIRE(s->fn_filter(cfg, (const mfxU8 *)"mfxImplDescription.Impl", v) == MFX_ERR_NONE);
    v.Data.U32 = MFX_ACCEL_MODE_VIA_VAAPI;
    REQUIRE(s->fn_filter(cfg, (const mfxU8 *)"mfxImplDescription.AccelerationMode", v) == MFX_ERR_NONE);
    v.Data.U32 = mfx_codec;
    REQUIRE(s->fn_filter(cfg, (const mfxU8 *)"mfxImplDescription.mfxEncoderDescription.encoder.CodecID", v) == MFX_ERR_NONE);

    mfxStatus st = s->fn_create(s->loader, 0, &s->session);
    if (st != MFX_ERR_NONE || !s->session) {
        snprintf(error, 256, "MFXCreateSession failed: %d", st);
        goto fail;
    }
    st = s->fn_sethdl(s->session, MFX_HANDLE_VA_DISPLAY, s->display);
    if (st != MFX_ERR_NONE) {
        snprintf(error, 256, "MFXVideoCORE_SetHandle(VA) failed: %d", st);
        goto fail;
    }

    int num_ext = 0;
    if (codec_id == 1 || codec_id == 2) {
        s->co.Header.BufferId = MFX_EXTBUFF_CODING_OPTION;
        s->co.Header.BufferSz = sizeof(s->co);
        s->co.AUDelimiter = MFX_CODINGOPTION_OFF;
        s->co.PicTimingSEI = MFX_CODINGOPTION_OFF;
        s->co.NalHrdConformance = MFX_CODINGOPTION_OFF;
        s->co.VuiNalHrdParameters = MFX_CODINGOPTION_OFF;
        s->co.MaxDecFrameBuffering = 1;
        s->exts[num_ext++] = &s->co.Header;

        s->co2.Header.BufferId = MFX_EXTBUFF_CODING_OPTION2;
        s->co2.Header.BufferSz = sizeof(s->co2);
        s->co2.RepeatPPS = MFX_CODINGOPTION_ON;
        s->co2.BRefType = MFX_B_REF_OFF;
        s->co2.AdaptiveI = MFX_CODINGOPTION_OFF;
        s->co2.AdaptiveB = MFX_CODINGOPTION_OFF;
        s->co2.LookAheadDepth = 0;
        s->exts[num_ext++] = &s->co2.Header;
    }
    s->co3.Header.BufferId = MFX_EXTBUFF_CODING_OPTION3;
    s->co3.Header.BufferSz = sizeof(s->co3);
    s->co3.ScenarioInfo = MFX_SCENARIO_GAME_STREAMING;
    if (codec_id == 2) s->co3.GPB = MFX_CODINGOPTION_OFF;
    if ((codec_id == 1 || codec_id == 2) && low_power) s->co3.LowDelayBRC = MFX_CODINGOPTION_ON;
    s->co3.EnableQPOffset = MFX_CODINGOPTION_OFF;
    s->exts[num_ext++] = &s->co3.Header;

    s->vsi.Header.BufferId = MFX_EXTBUFF_VIDEO_SIGNAL_INFO;
    s->vsi.Header.BufferSz = sizeof(s->vsi);
    s->vsi.VideoFormat = 5;
    s->vsi.VideoFullRange = full ? 1 : 0;
    s->vsi.ColourDescriptionPresent = 1;
    s->vsi.ColourPrimaries = 1;
    s->vsi.TransferCharacteristics = 1;
    s->vsi.MatrixCoefficients = bt601 ? 6 : 1;
    s->exts[num_ext++] = &s->vsi.Header;

    if (codec_id == 2 && tile_cols > 1 && (w + pad) >= (unsigned)tile_cols * 256u) {
        s->tiles.Header.BufferId = MFX_EXTBUFF_HEVC_TILES;
        s->tiles.Header.BufferSz = sizeof(s->tiles);
        s->tiles.NumTileColumns = (mfxU16)tile_cols;
        s->tiles.NumTileRows = 1;
        s->exts[num_ext++] = &s->tiles.Header;
    }

    s->param.mfx.CodecId = mfx_codec;
    if (codec_id == 1) s->param.mfx.CodecProfile = MFX_PROFILE_AVC_HIGH;
    else if (codec_id == 2) s->param.mfx.CodecProfile = p010 ? MFX_PROFILE_HEVC_MAIN10 : MFX_PROFILE_HEVC_MAIN;
    else s->param.mfx.CodecProfile = MFX_PROFILE_AV1_MAIN;

    s->param.mfx.TargetUsage = MFX_TARGETUSAGE_BEST_SPEED;
    s->param.mfx.RateControlMethod = MFX_RATECONTROL_CBR;
    s->param.mfx.GopPicSize = (mfxU16)(fps * 2);
    s->param.mfx.GopRefDist = 1;
    s->param.mfx.NumRefFrame = 1;
    s->param.mfx.IdrInterval = (codec_id == 2) ? 1 : 0;

    int want_gdr = (codec_id == 1 || codec_id == 2);
    if (want_gdr) {
        const char *gdr_env = getenv("PICO_INTRA_REFRESH");
        if (gdr_env && strcmp(gdr_env, "0") == 0) want_gdr = 0;
    }
    if (want_gdr) {
        int refresh_cnt = fps / 2;
        if (refresh_cnt < 16) refresh_cnt = 16;
        if (refresh_cnt > 60) refresh_cnt = 60;
        const char *cnt_env = getenv("PICO_INTRA_REFRESH_FRAMES");
        if (cnt_env) {
            int parsed = atoi(cnt_env);
            if (parsed >= 2 && parsed <= 240) refresh_cnt = parsed;
        }
        int refresh_dist = refresh_cnt * 2;
        if (refresh_dist < fps * 2) refresh_dist = fps * 2;
        if (refresh_dist > 65535) refresh_dist = 65535;
        s->co.RecoveryPointSEI = MFX_CODINGOPTION_ON;
        s->co2.IntRefType = MFX_REFRESH_HORIZONTAL;
        s->co2.IntRefCycleSize = (mfxU16)refresh_cnt;
        s->co2.IntRefQPDelta = -2;
        s->co3.IntRefCycleDist = (mfxU16)refresh_dist;
        s->param.mfx.GopPicSize = 0xFFFF;
        s->intra_refresh_active = 1;
    }
    s->param.mfx.LowPower = low_power ? MFX_CODINGOPTION_ON : MFX_CODINGOPTION_OFF;
    s->param.mfx.FrameInfo.FourCC = p010 ? MFX_FOURCC_P010 : MFX_FOURCC_NV12;
    s->param.mfx.FrameInfo.ChromaFormat = MFX_CHROMAFORMAT_YUV420;
    s->param.mfx.FrameInfo.PicStruct = MFX_PICSTRUCT_PROGRESSIVE;
    s->param.mfx.FrameInfo.BitDepthLuma = p010 ? 10 : 8;
    s->param.mfx.FrameInfo.BitDepthChroma = p010 ? 10 : 8;
    s->param.mfx.FrameInfo.Shift = p010 ? 1 : 0;
    s->param.mfx.FrameInfo.FrameRateExtN = (mfxU32)fps;
    s->param.mfx.FrameInfo.FrameRateExtD = 1;
    s->param.mfx.FrameInfo.CropW = (mfxU16)(w + pad);
    s->param.mfx.FrameInfo.CropH = (mfxU16)h;
    s->param.mfx.FrameInfo.Width = (mfxU16)align16(w + pad);
    s->param.mfx.FrameInfo.Height = (mfxU16)align16(h);
    s->param.IOPattern = MFX_IOPATTERN_IN_VIDEO_MEMORY;
    s->param.AsyncDepth = (mfxU16)s->async_depth;
    s->param.ExtParam = s->exts;
    s->param.NumExtParam = (mfxU16)num_ext;

    apply_bitrate(s, kbps);

    st = s->fn_init(s->session, &s->param);
    if (st < MFX_ERR_NONE && s->intra_refresh_active) {
        s->co.RecoveryPointSEI = MFX_CODINGOPTION_OFF;
        s->co2.IntRefType = MFX_REFRESH_NO;
        s->co2.IntRefCycleSize = 0;
        s->co2.IntRefQPDelta = 0;
        s->co3.IntRefCycleDist = 0;
        s->param.mfx.GopPicSize = (mfxU16)(fps * 2);
        s->intra_refresh_active = 0;
        st = s->fn_init(s->session, &s->param);
    }
    if (st < MFX_ERR_NONE) {
        snprintf(error, 256, "MFXVideoENCODE_Init failed: %d", st);
        goto fail;
    }
    s->enc_open = 1;
    const char *dnv12_env = getenv("PICO_VPL_DIRECT_NV12");
    if (dnv12_env && strcmp(dnv12_env, "0") == 0) {
        s->direct_nv12_disabled = 1;
    } else if (s->fn_gethdl) {
        mfxMemoryInterface *iface = NULL;
        if (s->fn_gethdl(s->session, MFX_HANDLE_MEMORY_INTERFACE, (mfxHDL *)&iface) == MFX_ERR_NONE && iface) {
            s->mem_iface = iface;
        }
    }

    for (int i = 0; i < VPL_MAX_INFLIGHT; i++) {
        s->bs[i].MaxLength = 4u * 1024u * 1024u;
        s->bs[i].Data = malloc(s->bs[i].MaxLength);
        REQUIRE(s->bs[i].Data != NULL);
    }
    return s;
fail:
    pico_vpl_close(s);
    return NULL;
}

int pico_vpl_set_bitrate(PicoVpl *s, int kbps, char *error) {
    REQUIRE(s && s->enc_open);
    drain_inflight(s);
    apply_bitrate(s, kbps);
    mfxStatus st = s->fn_reset(s->session, &s->param);
    if (st >= MFX_ERR_NONE) {
        return 0;
    }
    // HEVC on libmfx-gen rejects in-place bitrate Reset (-14); release all
    // encoder-owned surfaces BEFORE Close(), then re-init on the same session,
    // VA display, VPP pipeline, and DMA-BUF slots.
    for (int i = 0; i < PICO_VPL_SLOTS; i++) {
        if (s->slot_fence_dst[i] != VA_INVALID_ID && s->va_inited) {
            vaSyncSurface(s->display, s->slot_fence_dst[i]);
            s->slot_fence_dst[i] = VA_INVALID_ID;
        }
        release_surface(&s->slot_fence_surf[i]);
    }
    release_surface(&s->cached);
    s->fn_eclose(s->session);
    s->enc_open = 0;
    st = s->fn_init(s->session, &s->param);
    if (st < MFX_ERR_NONE) {
        snprintf(error, 256, "MFXVideoENCODE_Init (bitrate re-init) failed: %d", st);
        return -1;
    }
    s->enc_open = 1;
    return 0;
fail:
    return -1;
}

int pico_vpl_sync_slot(PicoVpl *s, int slot, char *error) {
    REQUIRE(s && slot >= 0 && slot < PICO_VPL_SLOTS);
    if (s->slot_fence_dst[slot] != VA_INVALID_ID) {
        VAStatus rc = vaSyncSurface(s->display, s->slot_fence_dst[slot]);
        s->slot_fence_dst[slot] = VA_INVALID_ID;
        release_surface(&s->slot_fence_surf[slot]);
        if (rc != VA_STATUS_SUCCESS) {
            snprintf(error, 256, "vaSyncSurface: %s", vaErrorStr(rc));
            return -1;
        }
    }
    return 0;
fail:
    return -1;
}

static int create_pipeline(PicoVpl *s, int slot, char *error) {
    s->region = (VARectangle){0, 0, (uint16_t)s->width, (uint16_t)s->height};
    VAProcPipelineParameterBuffer p = {0};
    p.surface = s->inputs[slot];
    if (s->has_src_region[slot]) {
        p.surface_region = &s->src_region[slot];
    }
    p.output_region = &s->region;
    p.output_background_color = 0xff000000;
    p.rotation_state = s->rotation;
    p.output_color_standard = s->bt601 ? VAProcColorStandardBT601 : VAProcColorStandardBT709;
    p.input_color_properties.color_range = VA_SOURCE_RANGE_FULL;
    p.output_color_properties.color_range = s->full ? VA_SOURCE_RANGE_FULL : VA_SOURCE_RANGE_REDUCED;
    p.filter_flags = VA_FILTER_SCALING_FAST;
    CHECK_VA(vaCreateBuffer(s->display, s->context, VAProcPipelineParameterBufferType,
                            sizeof(p), 1, &p, &s->pipelines[slot]));
    return 0;
fail:
    return -1;
}

int pico_vpl_bind_slot_planes(PicoVpl *s, int slot, unsigned num_planes,
                              const int fds[4], const unsigned strides[4],
                              const unsigned offsets[4], unsigned w, unsigned h,
                              unsigned drm, uint64_t modifier,
                              unsigned src_x, unsigned src_y, unsigned src_w, unsigned src_h,
                              char *error) {
    REQUIRE(s && slot >= 0 && slot < PICO_VPL_SLOTS);
    REQUIRE(num_planes >= 1 && num_planes <= 4 && fds && strides && offsets);
    unsigned va_fourcc = drm_to_va_fourcc(drm);
    REQUIRE(va_fourcc != 0);
    if (src_w != 0 || src_h != 0) {
        REQUIRE(src_w >= 4 && src_h >= 4 &&
                src_x <= INT16_MAX && src_y <= INT16_MAX &&
                src_w <= UINT16_MAX && src_h <= UINT16_MAX &&
                src_x + src_w <= w && src_y + src_h <= h);
    }
    if (pico_vpl_sync_slot(s, slot, error) < 0) goto fail;
    if (s->pipelines[slot] != VA_INVALID_ID) {
        CHECK_VA(vaDestroyBuffer(s->display, s->pipelines[slot]));
        s->pipelines[slot] = VA_INVALID_ID;
    }
    if (s->inputs[slot] != VA_INVALID_ID) {
        CHECK_VA(vaDestroySurfaces(s->display, &s->inputs[slot], 1));
        s->inputs[slot] = VA_INVALID_ID;
    }
    VADRMPRIMESurfaceDescriptor d = {0};
    d.fourcc = va_fourcc;
    d.width = w;
    d.height = h;
    d.num_layers = 1;
    d.layers[0].drm_format = drm;
    d.layers[0].num_planes = num_planes;
    struct stat obj_stats[4] = {0};
    uint32_t obj_count = 0;
    for (unsigned p = 0; p < num_planes; p++) {
        REQUIRE(fds[p] >= 0 && strides[p] > 0);
        struct stat st = {0};
        REQUIRE(fstat(fds[p], &st) == 0);
        int obj_idx = -1;
        for (uint32_t j = 0; j < obj_count; j++) {
            if (obj_stats[j].st_dev == st.st_dev && obj_stats[j].st_ino == st.st_ino) {
                obj_idx = (int)j;
                break;
            }
        }
        if (obj_idx < 0) {
            REQUIRE(obj_count < 4);
            obj_idx = (int)obj_count++;
            obj_stats[obj_idx] = st;
            uint64_t min_size = (uint64_t)offsets[p] + (uint64_t)strides[p] * h;
            off_t end = lseek(fds[p], 0, SEEK_END);
            uint64_t size = (end > 0 && (uint64_t)end >= min_size) ? (uint64_t)end : min_size;
            REQUIRE(size <= UINT32_MAX);
            d.objects[obj_idx].fd = fds[p];
            d.objects[obj_idx].size = (uint32_t)size;
            d.objects[obj_idx].drm_format_modifier = modifier;
        }
        d.layers[0].object_index[p] = (uint32_t)obj_idx;
        d.layers[0].offset[p] = offsets[p];
        d.layers[0].pitch[p] = strides[p];
    }
    d.num_objects = obj_count;
    VASurfaceAttrib attrs[] = {
        {VASurfaceAttribMemoryType, VA_SURFACE_ATTRIB_SETTABLE,
         {VAGenericValueTypeInteger, {.i = VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2}}},
        {VASurfaceAttribExternalBufferDescriptor, VA_SURFACE_ATTRIB_SETTABLE,
         {VAGenericValueTypePointer, {.p = &d}}}
    };
    CHECK_VA(vaCreateSurfaces(s->display, VA_RT_FORMAT_RGB32, w, h, &s->inputs[slot], 1, attrs, 2));
    if (src_w != 0 || src_h != 0) {
        s->src_region[slot] = (VARectangle){(int16_t)src_x, (int16_t)src_y,
                                            (uint16_t)src_w, (uint16_t)src_h};
        s->has_src_region[slot] = 1;
    } else {
        s->has_src_region[slot] = 0;
    }
    s->slot_is_nv12[slot] = 0;
    return create_pipeline(s, slot, error);
fail:
    return -1;
}

int pico_vpl_bind_slot_crop(PicoVpl *s, int slot, int fd, unsigned w, unsigned h,
                            unsigned stride, unsigned drm, uint64_t modifier,
                            unsigned src_x, unsigned src_y, unsigned src_w, unsigned src_h,
                            char *error) {
    int fds[4] = {fd, -1, -1, -1};
    unsigned strides[4] = {stride, 0, 0, 0};
    unsigned offsets[4] = {0, 0, 0, 0};
    return pico_vpl_bind_slot_planes(s, slot, 1, fds, strides, offsets,
                                     w, h, drm, modifier,
                                     src_x, src_y, src_w, src_h, error);
}

// Import a linear NV12 DMA-BUF slice (e.g. one eye from a stacked stereo VkBuffer) into VA VPP.
int pico_vpl_bind_slot_nv12(PicoVpl *s, int slot, int fd, unsigned eye_w, unsigned eye_h,
                            unsigned pitch, unsigned eye_offset, unsigned total_size,
                            char *error) {
    REQUIRE(s && slot >= 0 && slot < PICO_VPL_SLOTS);
    REQUIRE(fd >= 0 && eye_w >= 4 && eye_h >= 4 && pitch >= eye_w);
    if (pico_vpl_sync_slot(s, slot, error) < 0) goto fail;
    if (s->pipelines[slot] != VA_INVALID_ID) {
        CHECK_VA(vaDestroyBuffer(s->display, s->pipelines[slot]));
        s->pipelines[slot] = VA_INVALID_ID;
    }
    if (s->inputs[slot] != VA_INVALID_ID) {
        CHECK_VA(vaDestroySurfaces(s->display, &s->inputs[slot], 1));
        s->inputs[slot] = VA_INVALID_ID;
    }
    uint64_t min_size = (uint64_t)eye_offset + (uint64_t)pitch * eye_h * 3u / 2u;
    off_t end = lseek(fd, 0, SEEK_END);
    uint64_t size = total_size > min_size ? total_size : min_size;
    if (end > 0 && (uint64_t)end >= min_size) size = (uint64_t)end;
    REQUIRE(size <= UINT32_MAX);
    VADRMPRIMESurfaceDescriptor d = {0};
    d.fourcc = VA_FOURCC_NV12;
    d.width = eye_w;
    d.height = eye_h;
    d.num_objects = 1;
    d.objects[0].fd = fd;
    d.objects[0].size = (uint32_t)size;
    d.objects[0].drm_format_modifier = 0;
    d.num_layers = 1;
    d.layers[0].drm_format = VA_FOURCC('N', 'V', '1', '2');
    d.layers[0].num_planes = 2;
    d.layers[0].object_index[0] = 0;
    d.layers[0].offset[0] = eye_offset;
    d.layers[0].pitch[0] = pitch;
    d.layers[0].object_index[1] = 0;
    d.layers[0].offset[1] = eye_offset + pitch * eye_h;
    d.layers[0].pitch[1] = pitch;
    VASurfaceAttrib attrs[] = {
        {VASurfaceAttribMemoryType, VA_SURFACE_ATTRIB_SETTABLE,
         {VAGenericValueTypeInteger, {.i = VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2}}},
        {VASurfaceAttribExternalBufferDescriptor, VA_SURFACE_ATTRIB_SETTABLE,
         {VAGenericValueTypePointer, {.p = &d}}}
    };
    CHECK_VA(vaCreateSurfaces(s->display, VA_RT_FORMAT_YUV420, eye_w, eye_h, &s->inputs[slot], 1, attrs, 2));
    s->has_src_region[slot] = 0;
    s->slot_is_nv12[slot] = 1;
    s->slot_w[slot] = eye_w;
    s->slot_h[slot] = eye_h;
    return create_pipeline(s, slot, error);
fail:
    return -1;
}

int pico_vpl_bind_slot(PicoVpl *s, int slot, int fd, unsigned w, unsigned h,
                       unsigned stride, unsigned drm, uint64_t modifier, char *error) {
    return pico_vpl_bind_slot_crop(s, slot, fd, w, h, stride, drm, modifier,
                                   0, 0, 0, 0, error);
}

int pico_vpl_direct_nv12_used(const PicoVpl *s) {
    return s ? s->direct_nv12_used : 0;
}

int pico_vpl_intra_refresh_active(const PicoVpl *s) {
    return s ? s->intra_refresh_active : 0;
}

static mfxFrameSurface1 *try_direct_nv12(PicoVpl *s, int slot) {
    if (s->direct_nv12_disabled || !s->mem_iface || !s->mem_iface->ImportFrameSurface) {
        return NULL;
    }
    if (!s->slot_is_nv12[slot] || s->inputs[slot] == VA_INVALID_ID ||
        s->p010 || s->pad != 0 || s->rotation != 0 ||
        s->slot_w[slot] != s->width || s->slot_h[slot] != s->height) {
        return NULL;
    }
    mfxSurfaceVAAPI va_surf = {0};
    va_surf.SurfaceInterface.Header.SurfaceType = MFX_SURFACE_TYPE_VAAPI;
    va_surf.SurfaceInterface.Header.SurfaceFlags = MFX_SURFACE_FLAG_IMPORT_SHARED;
    va_surf.SurfaceInterface.Header.StructSize = sizeof(va_surf);
    va_surf.vaDisplay = s->display;
    va_surf.vaSurfaceID = s->inputs[slot];
    mfxFrameSurface1 *imported = NULL;
    mfxStatus st = s->mem_iface->ImportFrameSurface(
        s->mem_iface,
        MFX_SURFACE_COMPONENT_ENCODE,
        &va_surf.SurfaceInterface.Header,
        &imported);
    if (st == MFX_ERR_NONE && imported) {
        s->direct_nv12_used = 1;
        if (imported->FrameInterface && imported->FrameInterface->AddRef) {
            imported->FrameInterface->AddRef(imported);
        }
        release_surface(&s->slot_fence_surf[slot]);
        s->slot_fence_surf[slot] = imported;
        s->slot_fence_dst[slot] = s->inputs[slot];
        return imported;
    }
    s->direct_nv12_disabled = 1;
    return NULL;
}

void *pico_vpl_vpp(PicoVpl *s, int slot, char *error) {
    mfxFrameSurface1 *surf = NULL;
    REQUIRE(s && slot >= 0 && slot < PICO_VPL_SLOTS);
    mfxFrameSurface1 *direct = try_direct_nv12(s, slot);
    if (direct) return direct;
    REQUIRE(s->pipelines[slot] != VA_INVALID_ID);
    mfxStatus st = s->fn_getsurf(s->session, &surf);
    if (st != MFX_ERR_NONE || !surf) {
        snprintf(error, 256, "MFXMemory_GetSurfaceForEncode failed: %d", st);
        goto fail;
    }
    mfxHDL hdl = NULL;
    mfxResourceType rtype = 0;
    st = surf->FrameInterface->GetNativeHandle(surf, &hdl, &rtype);
    if (st != MFX_ERR_NONE || !hdl) {
        snprintf(error, 256, "GetNativeHandle failed: %d", st);
        goto fail;
    }
    VASurfaceID dst = *(VASurfaceID *)hdl;
    CHECK_VA(vaBeginPicture(s->display, s->context, dst));
    CHECK_VA(vaRenderPicture(s->display, s->context, &s->pipelines[slot], 1));
    CHECK_VA(vaEndPicture(s->display, s->context));
    if (surf->FrameInterface->AddRef) {
        surf->FrameInterface->AddRef(surf);
    }
    release_surface(&s->slot_fence_surf[slot]);
    s->slot_fence_surf[slot] = surf;
    s->slot_fence_dst[slot] = dst;
    return surf;
fail:
    release_surface(&surf);
    return NULL;
}

void pico_vpl_surface_free(void *surface) {
    mfxFrameSurface1 *surf = surface;
    release_surface(&surf);
}

int pico_vpl_inflight(const PicoVpl *s) {
    return s ? s->inflight_count : 0;
}

int pico_vpl_submit(PicoVpl *s, void *surface, int idr, char *error) {
    mfxFrameSurface1 *in_surf = NULL;
    REQUIRE(s && s->enc_open);
    REQUIRE(s->inflight_count < VPL_MAX_INFLIGHT);
    if (surface) {
        in_surf = (mfxFrameSurface1 *)surface;
        release_surface(&s->cached);
        s->cached = in_surf;
        if (in_surf->FrameInterface && in_surf->FrameInterface->AddRef) {
            in_surf->FrameInterface->AddRef(in_surf);
        } else {
            // Keep caller ownership safe by tracking only once.
            s->cached = NULL;
        }
    } else {
        REQUIRE(s->cached != NULL);
        in_surf = s->cached;
        if (in_surf->FrameInterface && in_surf->FrameInterface->AddRef) {
            in_surf->FrameInterface->AddRef(in_surf);
        } else {
            s->cached = NULL;
        }
    }
    int tail = (s->inflight_head + s->inflight_count) % VPL_MAX_INFLIGHT;
    mfxBitstream *bs = &s->bs[tail];
    in_surf->Data.TimeStamp = (mfxU64)s->pts++;
    mfxEncodeCtrl ctrl = {0};
    if (idr) {
        ctrl.FrameType = MFX_FRAMETYPE_I | MFX_FRAMETYPE_REF | MFX_FRAMETYPE_IDR;
    }
    bs->DataLength = 0;
    bs->DataOffset = 0;
    mfxSyncPoint sp = NULL;
    mfxStatus st = MFX_ERR_NONE;
    int retries = 0;
    for (;;) {
        st = s->fn_enc(s->session, idr ? &ctrl : NULL, in_surf, bs, &sp);
        if (st == MFX_WRN_DEVICE_BUSY && retries < 50) {
            unsigned int delay_us = retries < 2 ? 25u : (retries < 5 ? 50u : 100u);
            retries++;
            usleep(delay_us);
            continue;
        }
        if (st == MFX_ERR_NOT_ENOUGH_BUFFER && bs->MaxLength < 16u * 1024u * 1024u) {
            mfxU32 next = bs->MaxLength * 2u;
            mfxU8 *grown = realloc(bs->Data, next);
            if (!grown) {
                release_surface(&in_surf);
                snprintf(error, 256, "realloc bitstream failed");
                return -1;
            }
            bs->Data = grown;
            bs->MaxLength = next;
            bs->DataLength = 0;
            bs->DataOffset = 0;
            continue;
        }
        break;
    }
    if (st == MFX_ERR_MORE_DATA) {
        release_surface(&in_surf);
        return 0;
    }
    if (st < MFX_ERR_NONE) {
        release_surface(&in_surf);
        snprintf(error, 256, "MFXVideoENCODE_EncodeFrameAsync failed: %d", st);
        return -1;
    }
    s->sp[tail] = sp;
    s->inflight_surf[tail] = in_surf;
    s->inflight_count++;
    return 1;
fail:
    return -1;
}

int pico_vpl_collect(PicoVpl *s, const uint8_t **data, int64_t *pts, char *error) {
    REQUIRE(s && s->enc_open);
    if (s->inflight_count == 0) return 0;
    int idx = s->inflight_head;
    s->inflight_head = (idx + 1) % VPL_MAX_INFLIGHT;
    s->inflight_count--;
    mfxSyncPoint sp = s->sp[idx];
    s->sp[idx] = NULL;
    mfxStatus st = MFX_ERR_NONE;
    if (sp) {
        st = s->fn_sync(s->session, sp, 1000);
    }
    release_surface(&s->inflight_surf[idx]);
    if (st != MFX_ERR_NONE) {
        snprintf(error, 256, "MFXVideoCORE_SyncOperation failed: %d", st);
        goto fail;
    }
    mfxBitstream *bs = &s->bs[idx];
    if (bs->DataLength == 0) return 0;
    int64_t out_pts = (int64_t)bs->TimeStamp;
    REQUIRE(out_pts > s->last_packet_pts);
    s->last_packet_pts = out_pts;
    *pts = out_pts;
    *data = bs->Data + bs->DataOffset;
    return (int)bs->DataLength;
fail:
    return -1;
}

int pico_vpl_encode(PicoVpl *s, void *surface, int idr, const uint8_t **data, int64_t *pts, char *error) {
    int rc = pico_vpl_submit(s, surface, idr, error);
    if (rc <= 0) return rc;
    return pico_vpl_collect(s, data, pts, error);
}

static int upload_rgb0(PicoVpl *s, int slot, const uint8_t *src, size_t len, char *error) {
    VAImage img = {0};
    int derived = 0;
    const size_t row = (size_t)s->width * 4;
    REQUIRE(src && row && s->height && len == row * s->height);
    if (pico_vpl_sync_slot(s, slot, error) < 0) return -1;
    if (s->inputs[slot] == VA_INVALID_ID) {
        VASurfaceAttrib attr = {VASurfaceAttribPixelFormat, VA_SURFACE_ATTRIB_SETTABLE,
            {VAGenericValueTypeInteger, {.i = VA_FOURCC_RGBX}}};
        CHECK_VA(vaCreateSurfaces(s->display, VA_RT_FORMAT_RGB32, s->width, s->height,
                                  &s->inputs[slot], 1, &attr, 1));
        s->has_src_region[slot] = 0;
        s->slot_is_nv12[slot] = 0;
        if (create_pipeline(s, slot, error) < 0) return -1;
    }
    CHECK_VA(vaDeriveImage(s->display, s->inputs[slot], &img));
    derived = 1;
    // Intel iHD 26.3+ reports little-endian R,G,B,X surfaces as 'XBGR' (0x52474258).
    REQUIRE((img.format.fourcc == VA_FOURCC_RGBX ||
             img.format.fourcc == VA_FOURCC('X', 'B', 'G', 'R')) &&
            img.num_planes == 1);
    REQUIRE(img.width >= s->width && img.height >= s->height && img.pitches[0] >= row);
    REQUIRE((uint64_t)img.offsets[0] + (uint64_t)(s->height - 1) * img.pitches[0] + row <= img.data_size);
    void *mapped = NULL;
    CHECK_VA(vaMapBuffer(s->display, img.buf, &mapped));
    REQUIRE(mapped);
    uint8_t *dst = (uint8_t *)mapped + img.offsets[0];
    if (img.pitches[0] == row) {
        memcpy(dst, src, row * s->height);
    } else {
        for (unsigned y = 0; y < s->height; y++)
            memcpy(dst + (size_t)y * img.pitches[0], src + (size_t)y * row, row);
    }
    CHECK_VA(vaUnmapBuffer(s->display, img.buf));
    derived = 0;
    CHECK_VA(vaDestroyImage(s->display, img.image_id));
    return 0;
fail:
    if (derived) vaDestroyImage(s->display, img.image_id);
    return -1;
}

int pico_vpl_encode_rgb0(PicoVpl *s, const uint8_t *src, size_t len, int idr,
                         const uint8_t **data, int64_t *pts, char *error) {
    int slot = (int)(s->pts & (PICO_VPL_SLOTS - 1));
    if (upload_rgb0(s, slot, src, len, error) < 0) return -1;
    void *surface = pico_vpl_vpp(s, slot, error);
    if (!surface) return -1;
    return pico_vpl_encode(s, surface, idr, data, pts, error);
}
