/* Native PipeWire consumer. Prefer negotiated single-plane DMA-BUFs, with
 * mapped packed RGB as fallback. All PipeWire calls run on one non-RT worker.
 */
#include <pipewire/pipewire.h>
#include <spa/param/video/format-utils.h>
#include <spa/param/buffers.h>
#include <spa/pod/builder.h>
#include <spa/buffer/meta.h>
#include <pthread.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <errno.h>
#include <limits.h>
#include <spa/pod/iter.h>

struct pico_pw_frame {
    const uint8_t *pixels;
    size_t len;
    uint32_t width, height, stride, fourcc;
    uint64_t modifier;
    uint32_t offset;
    int fd;
    int damage; /* -1 unknown, 0 unchanged, 1 changed */
    uint32_t num_planes;
    int plane_fds[4];
    uint32_t plane_strides[4];
    uint32_t plane_offsets[4];
};
size_t pico_pw_frame_size(void) { return sizeof(struct pico_pw_frame); }
struct capture {
    struct pw_main_loop *loop;
    struct pw_context *context;
    struct pw_core *core;
    struct pw_stream *stream;
    struct spa_hook listener;
    struct spa_video_info_raw fmt;
    struct pw_buffer *held[2];
    int pool_buffers;
    int damage_valid;
    uint32_t damage_x, damage_y, damage_w, damage_h;
    int failed, entered, ready, dma;
};
static pthread_once_t init_once = PTHREAD_ONCE_INIT;
static void init_pw(void) { pw_init(NULL, NULL); }
static void state(void *arg, enum pw_stream_state old, enum pw_stream_state now, const char *error) {
    (void)old; (void)error;
    struct capture *c = arg;
    if (now == PW_STREAM_STATE_ERROR || now == PW_STREAM_STATE_UNCONNECTED) c->failed = 1;
}
static void add_buffer(void *arg, struct pw_buffer *b) {
    (void)b;
    struct capture *c = arg;
    c->pool_buffers++;
}
static void remove_buffer(void *arg, struct pw_buffer *b) {
    struct capture *c = arg;
    if (c->pool_buffers > 0) c->pool_buffers--;
    for (int i = 0; i < 2; ++i) {
        if (c->held[i] == b) c->held[i] = NULL;
    }
}
static void format(void *arg, uint32_t id, const struct spa_pod *param) {
    struct capture *c = arg;
    if (id != SPA_PARAM_Format || !param) return;
    const struct spa_pod_prop *mod = spa_pod_find_prop(param, NULL, SPA_FORMAT_VIDEO_modifier);
    if (mod && (mod->flags & SPA_POD_PROP_FLAG_DONT_FIXATE)) return;
    int dma = mod != NULL;
    struct spa_video_info_raw f = {0};
    if (spa_format_video_raw_parse(param, &f) < 0 || !f.size.width || !f.size.height ||
        f.size.width > 8192 || f.size.height > 8192) { c->failed = 1; return; }
    if (c->ready && (c->fmt.size.width != f.size.width || c->fmt.size.height != f.size.height ||
        c->fmt.format != f.format || c->dma != dma ||
        c->fmt.transfer_function != f.transfer_function || c->fmt.color_primaries != f.color_primaries ||
        c->fmt.color_range != f.color_range ||
        (dma && c->fmt.modifier != f.modifier))) { c->failed = 1; return; }
    c->fmt = f;
    c->dma = dma;
    c->ready = 1;
    uint8_t storage[1024];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(storage, sizeof(storage));
    const struct spa_pod *params[2];
    if (dma) {
        params[0] = spa_pod_builder_add_object(&b, SPA_TYPE_OBJECT_ParamBuffers, SPA_PARAM_Buffers,
            SPA_PARAM_BUFFERS_buffers, SPA_POD_CHOICE_RANGE_Int(3, 2, 4),
            SPA_PARAM_BUFFERS_blocks, SPA_POD_CHOICE_RANGE_Int(1, 1, 4),
            SPA_PARAM_BUFFERS_dataType, SPA_POD_CHOICE_FLAGS_Int(1 << SPA_DATA_DmaBuf));
    } else params[0] = spa_pod_builder_add_object(&b, SPA_TYPE_OBJECT_ParamBuffers, SPA_PARAM_Buffers,
        SPA_PARAM_BUFFERS_buffers, SPA_POD_CHOICE_RANGE_Int(3, 2, 4),
        SPA_PARAM_BUFFERS_blocks, SPA_POD_Int(1),
        SPA_PARAM_BUFFERS_size, SPA_POD_Int(f.size.width * f.size.height * 4),
        SPA_PARAM_BUFFERS_stride, SPA_POD_Int(f.size.width * 4),
        SPA_PARAM_BUFFERS_dataType, SPA_POD_CHOICE_FLAGS_Int((1 << SPA_DATA_MemFd) | (1 << SPA_DATA_MemPtr)));
    params[1] = spa_pod_builder_add_object(&b, SPA_TYPE_OBJECT_ParamMeta, SPA_PARAM_Meta,
        SPA_PARAM_META_type, SPA_POD_Id(SPA_META_VideoDamage),
        SPA_PARAM_META_size, SPA_POD_CHOICE_RANGE_Int(16 * sizeof(struct spa_meta_region),
            sizeof(struct spa_meta_region), 64 * sizeof(struct spa_meta_region)));
    if (pw_stream_update_params(c->stream, params, 2) < 0) c->failed = 1;
}
static void process(void *arg) { (void)arg; /* dequeue in the owning loop after dispatch */ }
static const struct pw_stream_events events = {
    .version = PW_VERSION_STREAM_EVENTS, .state_changed = state,
    .param_changed = format, .add_buffer = add_buffer,
    .remove_buffer = remove_buffer, .process = process,
};
void pico_pw_close(void *ptr) {
    struct capture *c = ptr;
    if (!c) return;
    if (c->stream) {
        for (int i = 0; i < 2; ++i) {
            if (c->held[i]) {
                pw_stream_queue_buffer(c->stream, c->held[i]);
                c->held[i] = NULL;
            }
        }
        pw_stream_destroy(c->stream);
    }
    if (c->core) pw_core_disconnect(c->core);
    if (c->context) pw_context_destroy(c->context);
    if (c->entered) pw_loop_leave(pw_main_loop_get_loop(c->loop));
    if (c->loop) pw_main_loop_destroy(c->loop);
    free(c);
}
static const struct spa_pod *dma_format(struct spa_pod_builder *b, uint32_t fmt,
        const uint64_t *mods, size_t count, uint32_t fps) {
    struct spa_pod_frame object, choice;
    spa_pod_builder_push_object(b, &object, SPA_TYPE_OBJECT_Format, SPA_PARAM_EnumFormat);
    spa_pod_builder_add(b, SPA_FORMAT_mediaType, SPA_POD_Id(SPA_MEDIA_TYPE_video),
        SPA_FORMAT_mediaSubtype, SPA_POD_Id(SPA_MEDIA_SUBTYPE_raw),
        SPA_FORMAT_VIDEO_format, SPA_POD_Id(fmt), 0);
    spa_pod_builder_prop(b, SPA_FORMAT_VIDEO_modifier,
        SPA_POD_PROP_FLAG_MANDATORY | SPA_POD_PROP_FLAG_DONT_FIXATE);
    spa_pod_builder_push_choice(b, &choice, SPA_CHOICE_Enum, 0);
    spa_pod_builder_long(b, (int64_t)mods[0]);
    for (size_t i = 0; i < count; i++) spa_pod_builder_long(b, (int64_t)mods[i]);
    spa_pod_builder_pop(b, &choice);
    spa_pod_builder_add(b, SPA_FORMAT_VIDEO_size,
        SPA_POD_CHOICE_RANGE_Rectangle(&SPA_RECTANGLE(1920,1080), &SPA_RECTANGLE(1,1), &SPA_RECTANGLE(8192,8192)),
        SPA_FORMAT_VIDEO_framerate, SPA_POD_CHOICE_RANGE_Fraction(&SPA_FRACTION(0,1),
        &SPA_FRACTION(0,1), &SPA_FRACTION(fps,1)),
        SPA_FORMAT_VIDEO_maxFramerate, SPA_POD_Fraction(&SPA_FRACTION(fps,1)), 0);
    return spa_pod_builder_pop(b, &object);
}

void *pico_pw_open(int fd, uint32_t node, uint32_t fps,
        const uint64_t *bgra, size_t bgra_count, const uint64_t *rgba, size_t rgba_count) {
    pthread_once(&init_once, init_pw);
    struct capture *c = calloc(1, sizeof(*c));
    if (!c) { if (fd >= 0) close(fd); return NULL; }
    c->loop = pw_main_loop_new(NULL);
    if (!c->loop) goto fail;
    struct pw_loop *loop = pw_main_loop_get_loop(c->loop);
    pw_loop_enter(loop); c->entered = 1;
    c->context = pw_context_new(loop, NULL, 0);
    if (!c->context) goto fail;
    if (fd >= 0) { c->core = pw_context_connect_fd(c->context, fd, NULL, 0); fd = -1; }
    else c->core = pw_context_connect(c->context, NULL, 0);
    if (!c->core) goto fail;
    c->stream = pw_stream_new(c->core, "PICO native desktop", pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Video", PW_KEY_MEDIA_CATEGORY, "Capture",
        PW_KEY_MEDIA_ROLE, "Screen", "node.dont-fallback", "true",
        "node.dont-reconnect", "true", NULL));
    if (!c->stream) goto fail;
    pw_stream_add_listener(c->stream, &c->listener, &events, c);
    uint8_t storage[8192];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(storage, sizeof(storage));
    const struct spa_pod *params[5];
    uint32_t count = 0;
    if (bgra_count) {
        params[count++] = dma_format(&b, SPA_VIDEO_FORMAT_BGRx, bgra, bgra_count, fps);
        params[count++] = dma_format(&b, SPA_VIDEO_FORMAT_BGRA, bgra, bgra_count, fps);
    }
    if (rgba_count) {
        params[count++] = dma_format(&b, SPA_VIDEO_FORMAT_RGBx, rgba, rgba_count, fps);
        params[count++] = dma_format(&b, SPA_VIDEO_FORMAT_RGBA, rgba, rgba_count, fps);
    }
    params[count++] = spa_pod_builder_add_object(&b,
        SPA_TYPE_OBJECT_Format, SPA_PARAM_EnumFormat,
        SPA_FORMAT_mediaType, SPA_POD_Id(SPA_MEDIA_TYPE_video),
        SPA_FORMAT_mediaSubtype, SPA_POD_Id(SPA_MEDIA_SUBTYPE_raw),
        SPA_FORMAT_VIDEO_format, SPA_POD_CHOICE_ENUM_Id(5, SPA_VIDEO_FORMAT_BGRx,
            SPA_VIDEO_FORMAT_BGRx, SPA_VIDEO_FORMAT_BGRA, SPA_VIDEO_FORMAT_RGBx, SPA_VIDEO_FORMAT_RGBA),
        SPA_FORMAT_VIDEO_size, SPA_POD_CHOICE_RANGE_Rectangle(&SPA_RECTANGLE(1920,1080),
            &SPA_RECTANGLE(1,1), &SPA_RECTANGLE(8192,8192)),
        SPA_FORMAT_VIDEO_framerate, SPA_POD_CHOICE_RANGE_Fraction(&SPA_FRACTION(0,1),
            &SPA_FRACTION(0,1), &SPA_FRACTION(fps,1)),
        SPA_FORMAT_VIDEO_maxFramerate, SPA_POD_Fraction(&SPA_FRACTION(fps,1)));
    if (pw_stream_connect(c->stream, PW_DIRECTION_INPUT, node,
        PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS, params, count) < 0) goto fail;
    return c;
fail:
    if (fd >= 0) close(fd);
    pico_pw_close(c);
    return NULL;
}
static int damage_bbox(struct spa_buffer *b, uint32_t fw, uint32_t fh,
                       int *bbox_state, uint32_t *bx, uint32_t *by,
                       uint32_t *bw, uint32_t *bh) {
    struct spa_meta *m = spa_buffer_find_meta(b, SPA_META_VideoDamage);
    if (!m || !m->data || m->size < sizeof(struct spa_meta_region)) {
        *bbox_state = 0;
        return -1;
    }
    if (m->size % sizeof(struct spa_meta_region)) {
        *bbox_state = 0;
        return -1;
    }
    const struct spa_meta_region *r = m->data;
    size_t n = m->size / sizeof(*r);
    if (n > 64) {
        *bbox_state = 0;
        return -1;
    }
    // Conservatively examine all advertised entries. Empty entries are
    // harmless; malformed half-empty rectangles mean unknown damage.
    int dirty = 0;
    for (size_t i = 0; i < n; ++i) {
        int32_t rx = r[i].region.position.x;
        int32_t ry = r[i].region.position.y;
        uint32_t rw = r[i].region.size.width;
        uint32_t rh = r[i].region.size.height;
        if (rw && rh) {
            dirty = 1;
            int64_t x0 = (int64_t)rx;
            int64_t y0 = (int64_t)ry;
            int64_t x1 = x0 + (int64_t)rw;
            int64_t y1 = y0 + (int64_t)rh;
            if (x0 < 0 || y0 < 0 || x1 > (int64_t)fw || y1 > (int64_t)fh ||
                x1 <= x0 || y1 <= y0) {
                *bbox_state = 0;
            } else if (*bbox_state == 1) {
                int64_t ux0 = (int64_t)*bx < x0 ? (int64_t)*bx : x0;
                int64_t uy0 = (int64_t)*by < y0 ? (int64_t)*by : y0;
                int64_t ux1 = (int64_t)*bx + (int64_t)*bw > x1 ? (int64_t)*bx + (int64_t)*bw : x1;
                int64_t uy1 = (int64_t)*by + (int64_t)*bh > y1 ? (int64_t)*by + (int64_t)*bh : y1;
                *bx = (uint32_t)ux0;
                *by = (uint32_t)uy0;
                *bw = (uint32_t)(ux1 - ux0);
                *bh = (uint32_t)(uy1 - uy0);
            } else if (*bbox_state == -1) {
                *bx = (uint32_t)x0;
                *by = (uint32_t)y0;
                *bw = (uint32_t)(x1 - x0);
                *bh = (uint32_t)(y1 - y0);
                *bbox_state = 1;
            }
        } else if (rw || rh) {
            *bbox_state = 0;
            return -1;
        }
    }
    return dirty;
}
/* Low two bits: 0 SDR/unknown, 1 PQ BT.2020, 2 HLG BT.2020, 3 HDR
 * with unsupported/unknown primaries. Bit 2: limited RGB input.
 * Do not infer HDR from display capability. */
uint32_t pico_pw_input_color(void *ptr) {
    struct capture *c = ptr;
    uint32_t range = c->fmt.color_range == SPA_VIDEO_COLOR_RANGE_16_235 ? 4 : 0;
#ifdef PICO_SPA_HDR_TRANSFER
    if (c->fmt.transfer_function != SPA_VIDEO_TRANSFER_SMPTE2084 &&
        c->fmt.transfer_function != SPA_VIDEO_TRANSFER_ARIB_STD_B67) return range;
    if (c->fmt.color_primaries != SPA_VIDEO_COLOR_PRIMARIES_BT2020) return range | 3;
    return range | (c->fmt.transfer_function == SPA_VIDEO_TRANSFER_SMPTE2084 ? 1 : 2);
#else
    /* Old headers do not describe HDR transfer IDs. Manual input override
     * remains available; do not guess from primaries alone. */
    return range;
#endif
}
uint32_t pico_pw_pool_buffers(void *ptr) {
    struct capture *c = ptr;
    return (c && c->pool_buffers > 0) ? (uint32_t)c->pool_buffers : 0;
}
void pico_pw_release_slot(void *ptr, int slot) {
    struct capture *c = ptr;
    if (!c || (slot != 0 && slot != 1)) return;
    if (c->held[slot]) {
        pw_stream_queue_buffer(c->stream, c->held[slot]);
        c->held[slot] = NULL;
    }
}
void pico_pw_release(void *ptr) {
    pico_pw_release_slot(ptr, 0);
}
int pico_pw_last_damage(void *ptr, uint32_t *x, uint32_t *y, uint32_t *w, uint32_t *h) {
    struct capture *c = ptr;
    if (!c || !c->damage_valid) return 0;
    if (x) *x = c->damage_x;
    if (y) *y = c->damage_y;
    if (w) *w = c->damage_w;
    if (h) *h = c->damage_h;
    return 1;
}
/* Returns one newest frame in `slot` (0 or 1), 0 on timeout, -1 on failure.
 * Damage from discarded buffers is retained so skipping a newest undamaged
 * buffer cannot hide changes. */
int pico_pw_next_slot(void *ptr, int timeout, int slot, struct pico_pw_frame *out) {
    struct capture *c = ptr;
    if (!c || !out || (slot != 0 && slot != 1)) return -1;
    pico_pw_release_slot(c, slot);
    c->damage_valid = 0;
    c->damage_x = 0;
    c->damage_y = 0;
    c->damage_w = 0;
    c->damage_h = 0;
    int rc = pw_loop_iterate(pw_main_loop_get_loop(c->loop), timeout);
    if (c->failed || (rc < 0 && rc != -EINTR)) return -1;
    if (!c->ready) return 0;
    int dirty = 0;
    int bbox_state = -1;
    uint32_t bx = 0, by = 0, bw = 0, bh = 0;
    uint32_t w = c->fmt.size.width, h = c->fmt.size.height;
    struct pw_buffer *b;
    for (int i = 0; i < 8 && (b = pw_stream_dequeue_buffer(c->stream)); ++i) {
        int d = damage_bbox(b->buffer, w, h, &bbox_state, &bx, &by, &bw, &bh);
        if (d != 0) dirty = d == 1 || dirty == 1 ? 1 : -1;
        if (c->held[slot]) pw_stream_queue_buffer(c->stream, c->held[slot]);
        c->held[slot] = b;
    }
    if (!c->held[slot]) return 0;
    if (dirty == 1 && bbox_state == 1) {
        c->damage_valid = 1;
        c->damage_x = bx;
        c->damage_y = by;
        c->damage_w = bw;
        c->damage_h = bh;
    }
    struct spa_buffer *buf = c->held[slot]->buffer;
    int fd = -1;
    uint32_t stride = 0, off = 0;
    size_t len = 0;
    const uint8_t *pixels = NULL;
    uint32_t num_planes = 0;
    int plane_fds[4] = {-1, -1, -1, -1};
    uint32_t plane_strides[4] = {0, 0, 0, 0};
    uint32_t plane_offsets[4] = {0, 0, 0, 0};
    if (c->dma) {
        if (buf->n_datas < 1 || buf->n_datas > 4) return -1;
        num_planes = buf->n_datas;
        for (uint32_t p = 0; p < num_planes; ++p) {
            struct spa_data *pd = &buf->datas[p];
            if (pd->type != SPA_DATA_DmaBuf || pd->fd < 0 || pd->fd > INT_MAX ||
                !pd->chunk || pd->chunk->stride <= 0) return -1;
            uint32_t po = pd->chunk->offset;
            if (pd->mapoffset > UINT32_MAX - po) return -1;
            plane_fds[p] = (int)pd->fd;
            plane_strides[p] = (uint32_t)pd->chunk->stride;
            plane_offsets[p] = po + pd->mapoffset;
        }
        if (plane_strides[0] < w * 4 || (plane_strides[0] % 4)) return -1;
        fd = plane_fds[0];
        stride = plane_strides[0];
        off = plane_offsets[0];
        len = (size_t)stride * h;
    } else {
        if (buf->n_datas != 1) return -1;
        struct spa_data *d = &buf->datas[0];
        if (!d->chunk || d->chunk->stride <= 0) return -1;
        stride = (uint32_t)d->chunk->stride;
        off = d->chunk->offset;
        len = (size_t)stride * h;
        if (stride < w * 4 || stride % 4) return -1;
        if ((d->type != SPA_DATA_MemFd && d->type != SPA_DATA_MemPtr) ||
            !d->data || off > d->maxsize || len > d->maxsize - off ||
            len > d->chunk->size) return -1;
        pixels = (const uint8_t*)d->data + off;
    }
    uint32_t fourcc;
    switch (c->fmt.format) {
        case SPA_VIDEO_FORMAT_BGRx: fourcc = 0x34325258; break; /* XR24 */
        case SPA_VIDEO_FORMAT_BGRA: fourcc = 0x34325241; break; /* AR24 */
        case SPA_VIDEO_FORMAT_RGBx: fourcc = 0x34324258; break; /* XB24 */
        case SPA_VIDEO_FORMAT_RGBA: fourcc = 0x34324241; break; /* AB24 */
        default: return -1;
    }
    *out = (struct pico_pw_frame){pixels, len, w, h, stride, fourcc,
        c->fmt.modifier, off, fd, dirty, num_planes,
        {plane_fds[0], plane_fds[1], plane_fds[2], plane_fds[3]},
        {plane_strides[0], plane_strides[1], plane_strides[2], plane_strides[3]},
        {plane_offsets[0], plane_offsets[1], plane_offsets[2], plane_offsets[3]}};
    return 1;
}
int pico_pw_next(void *ptr, int timeout, struct pico_pw_frame *out) {
    return pico_pw_next_slot(ptr, timeout, 0, out);
}
