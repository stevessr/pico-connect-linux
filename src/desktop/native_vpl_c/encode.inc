// Included by native_vpl.c.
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

void pico_vpl_surface_free(void *surface) {
    mfxFrameSurface1 *surf = surface;
    release_surface(&surf);
}

int pico_vpl_inflight(const PicoVpl *s) {
    return s ? __atomic_load_n(&s->inflight_count, __ATOMIC_ACQUIRE) : 0;
}

int pico_vpl_submit_slot(PicoVpl *s, int bs_slot, void *surface, int idr, char *error) {
    mfxFrameSurface1 *in_surf = NULL;
    REQUIRE(s && s->enc_open);
    REQUIRE(bs_slot >= 0 && bs_slot < VPL_MAX_INFLIGHT);
    REQUIRE(!s->sp[bs_slot] && !s->inflight_surf[bs_slot]);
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
    mfxBitstream *bs = &s->bs[bs_slot];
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
    s->sp[bs_slot] = sp;
    s->inflight_surf[bs_slot] = in_surf;
    __atomic_fetch_add(&s->inflight_count, 1, __ATOMIC_RELEASE);
    return 1;
fail:
    if (surface && !in_surf) {
        mfxFrameSurface1 *tmp = (mfxFrameSurface1 *)surface;
        release_surface(&tmp);
    } else {
        release_surface(&in_surf);
    }
    return -1;
}

int pico_vpl_collect_slot(PicoVpl *s, int bs_slot, const uint8_t **data, int64_t *pts, char *error) {
    REQUIRE(s && s->enc_open);
    REQUIRE(bs_slot >= 0 && bs_slot < VPL_MAX_INFLIGHT);
    mfxSyncPoint sp = s->sp[bs_slot];
    if (!sp && !s->inflight_surf[bs_slot]) return 0;
    s->sp[bs_slot] = NULL;
    if (__atomic_load_n(&s->inflight_count, __ATOMIC_RELAXED) > 0) {
        __atomic_fetch_sub(&s->inflight_count, 1, __ATOMIC_ACQ_REL);
    }
    mfxStatus st = MFX_ERR_NONE;
    if (sp) {
        st = s->fn_sync(s->session, sp, 1000);
    }
    release_surface(&s->inflight_surf[bs_slot]);
    if (st != MFX_ERR_NONE) {
        snprintf(error, 256, "MFXVideoCORE_SyncOperation failed: %d", st);
        goto fail;
    }
    mfxBitstream *bs = &s->bs[bs_slot];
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

int pico_vpl_submit(PicoVpl *s, void *surface, int idr, char *error) {
    REQUIRE(s && s->enc_open);
    REQUIRE(__atomic_load_n(&s->inflight_count, __ATOMIC_ACQUIRE) < VPL_MAX_INFLIGHT);
    int tail = (s->inflight_head + __atomic_load_n(&s->inflight_count, __ATOMIC_RELAXED)) % VPL_MAX_INFLIGHT;
    return pico_vpl_submit_slot(s, tail, surface, idr, error);
fail:
    if (surface) {
        mfxFrameSurface1 *tmp = (mfxFrameSurface1 *)surface;
        release_surface(&tmp);
    }
    return -1;
}

int pico_vpl_collect(PicoVpl *s, const uint8_t **data, int64_t *pts, char *error) {
    REQUIRE(s && s->enc_open);
    if (__atomic_load_n(&s->inflight_count, __ATOMIC_ACQUIRE) == 0) return 0;
    int idx = s->inflight_head;
    s->inflight_head = (idx + 1) % VPL_MAX_INFLIGHT;
    return pico_vpl_collect_slot(s, idx, data, pts, error);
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
