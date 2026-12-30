// Included by native_vpl.c.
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
                       int tile_cols, int async_depth, int intra_refresh,
                       char *error) {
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
#ifndef PICO_DEFAULT_VPL_RC_MODE
#define PICO_DEFAULT_VPL_RC_MODE "vbr"
#endif
    const char *rc_env = getenv("PICO_VPL_RC_MODE");
    const char *rc_mode = rc_env ? rc_env : PICO_DEFAULT_VPL_RC_MODE;
    int use_vbr = (strcmp(rc_mode, "cbr") != 0);
    s->co3.Header.BufferId = MFX_EXTBUFF_CODING_OPTION3;
    s->co3.Header.BufferSz = sizeof(s->co3);
    s->co3.ScenarioInfo = MFX_SCENARIO_GAME_STREAMING;
    if (codec_id == 2) s->co3.GPB = MFX_CODINGOPTION_OFF;
    // Intel VBR with LowDelayBRC=ON drops throughput ~40%; OFF keeps full speed
    // while eliminating ~18-20 Mbps of CBR zero-byte padding on static/simple frames.
    if ((codec_id == 1 || codec_id == 2) && low_power && !use_vbr) s->co3.LowDelayBRC = MFX_CODINGOPTION_ON;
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
    s->param.mfx.RateControlMethod = use_vbr ? MFX_RATECONTROL_VBR : MFX_RATECONTROL_CBR;
    s->param.mfx.GopPicSize = (mfxU16)(fps * 2);
    s->param.mfx.GopRefDist = 1;
    s->param.mfx.NumRefFrame = 1;
    s->param.mfx.IdrInterval = (codec_id == 2) ? 1 : 0;

    int want_gdr = (codec_id == 1 || codec_id == 2);
    if (want_gdr) {
        const char *gdr_env = getenv("PICO_INTRA_REFRESH");
        if (gdr_env) {
            want_gdr = strcmp(gdr_env, "0") != 0;
        } else if (intra_refresh == 0 || intra_refresh == 1) {
            want_gdr = intra_refresh != 0;
        }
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
