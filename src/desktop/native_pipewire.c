/* Native PipeWire consumer. Only mapped packed RGB is negotiated here:
 * modifier-aware DMA-BUF import requires explicit producer/GPU synchronization.
 * All PipeWire functions execute on one dedicated, non-RT worker.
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

struct pico_pw_frame {
    const uint8_t *pixels;
    size_t len;
    uint32_t width, height, stride, fourcc;
    int damage; /* -1 unknown, 0 unchanged, 1 changed */
};
struct capture {
    struct pw_main_loop *loop;
    struct pw_context *context;
    struct pw_core *core;
    struct pw_stream *stream;
    struct spa_hook listener;
    struct spa_video_info_raw fmt;
    struct pw_buffer *held;
    int failed, entered, ready;
};
static pthread_once_t init_once = PTHREAD_ONCE_INIT;
static void init_pw(void) { pw_init(NULL, NULL); }
static void state(void *arg, enum pw_stream_state old, enum pw_stream_state now, const char *error) {
    (void)old; (void)error;
    struct capture *c = arg;
    if (now == PW_STREAM_STATE_ERROR || now == PW_STREAM_STATE_UNCONNECTED) c->failed = 1;
}
static void format(void *arg, uint32_t id, const struct spa_pod *param) {
    struct capture *c = arg;
    if (id != SPA_PARAM_Format || !param) return;
    struct spa_video_info_raw f = {0};
    if (spa_format_video_raw_parse(param, &f) < 0 || !f.size.width || !f.size.height ||
        f.size.width > 8192 || f.size.height > 8192) { c->failed = 1; return; }
    if (c->ready && (c->fmt.size.width != f.size.width || c->fmt.size.height != f.size.height ||
        c->fmt.format != f.format)) { c->failed = 1; return; }
    c->fmt = f;
    c->ready = 1;
    uint8_t storage[1024];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(storage, sizeof(storage));
    const struct spa_pod *params[2];
    params[0] = spa_pod_builder_add_object(&b, SPA_TYPE_OBJECT_ParamBuffers, SPA_PARAM_Buffers,
        SPA_PARAM_BUFFERS_buffers, SPA_POD_CHOICE_RANGE_Int(2, 2, 4),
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
    .param_changed = format, .process = process,
};
void pico_pw_close(void *ptr) {
    struct capture *c = ptr;
    if (!c) return;
    if (c->held) pw_stream_queue_buffer(c->stream, c->held);
    if (c->stream) pw_stream_destroy(c->stream);
    if (c->core) pw_core_disconnect(c->core);
    if (c->context) pw_context_destroy(c->context);
    if (c->entered) pw_loop_leave(pw_main_loop_get_loop(c->loop));
    if (c->loop) pw_main_loop_destroy(c->loop);
    free(c);
}
void *pico_pw_open(int fd, uint32_t node, uint32_t fps) {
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
    uint8_t storage[1024];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(storage, sizeof(storage));
    const struct spa_pod *param = spa_pod_builder_add_object(&b,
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
        PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS, &param, 1) < 0) goto fail;
    return c;
fail:
    if (fd >= 0) close(fd);
    pico_pw_close(c);
    return NULL;
}
static int damage(struct spa_buffer *b) {
    struct spa_meta *m = spa_buffer_find_meta(b, SPA_META_VideoDamage);
    if (!m || !m->data || m->size < sizeof(struct spa_meta_region)) return -1;
    struct spa_meta_region *r = m->data;
    return (r->region.size.width && r->region.size.height) ? 1 : 0;
}
void pico_pw_release(void *ptr) {
    struct capture *c = ptr;
    if (c->held) { pw_stream_queue_buffer(c->stream, c->held); c->held = NULL; }
}
/* Returns one newest frame, 0 on timeout, -1 on failure. Damage from discarded
 * buffers is retained so skipping a newest undamaged buffer cannot hide changes. */
int pico_pw_next(void *ptr, int timeout, struct pico_pw_frame *out) {
    struct capture *c = ptr;
    pico_pw_release(c);
    int rc = pw_loop_iterate(pw_main_loop_get_loop(c->loop), timeout);
    if (c->failed || (rc < 0 && rc != -EINTR)) return -1;
    if (!c->ready) return 0;
    int dirty = 0;
    struct pw_buffer *b;
    while ((b = pw_stream_dequeue_buffer(c->stream))) {
        int d = damage(b->buffer);
        if (d != 0) dirty = d == 1 || dirty == 1 ? 1 : -1;
        if (c->held) pw_stream_queue_buffer(c->stream, c->held);
        c->held = b;
    }
    if (!c->held) return 0;
    struct spa_buffer *buf = c->held->buffer;
    if (buf->n_datas != 1) return -1;
    struct spa_data *d = &buf->datas[0];
    if (!d->data || !d->chunk || d->chunk->stride <= 0) return -1;
    uint32_t w = c->fmt.size.width, h = c->fmt.size.height;
    uint32_t stride = d->chunk->stride, off = d->chunk->offset;
    size_t len = (size_t)stride * h;
    if (stride < w * 4 || stride % 4 || off > d->maxsize ||
        len > d->maxsize - off || len > d->chunk->size) return -1;
    uint32_t fourcc;
    switch (c->fmt.format) {
        case SPA_VIDEO_FORMAT_BGRx: fourcc = 0x34325258; break; /* XR24 */
        case SPA_VIDEO_FORMAT_BGRA: fourcc = 0x34325241; break; /* AR24 */
        case SPA_VIDEO_FORMAT_RGBx: fourcc = 0x34324258; break; /* XB24 */
        case SPA_VIDEO_FORMAT_RGBA: fourcc = 0x34324241; break; /* AB24 */
        default: return -1;
    }
    *out = (struct pico_pw_frame){(const uint8_t*)d->data + off, len, w, h, stride, fourcc, dirty};
    return 1;
}
