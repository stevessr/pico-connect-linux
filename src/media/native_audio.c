/* Native PipeWire low-latency audio engine (thread-loop backed).
 *
 * Replaces module-pipe-source (whose libpipewire-module-pipe-tunnel imposes
 * a 170 ms target buffer, 4 MiB ring zero-fill, and broken DLL rate control)
 * and eliminates pw-cat stdio buffering on speaker monitor capture.
 *
 * For the microphone feed, WirePlumber classifies `Audio/Source/Virtual` as
 * `item.node.direction = "output"` and refuses to auto-link a
 * `Stream/Output/Audio` playback stream to it. So the mic stream disables
 * autoconnect and links `output_FL/FR` -> `<target>:input_FL/FR` explicitly
 * through PipeWire's `link-factory`.
 *
 * Both streams run on dedicated PipeWire pw_thread_loop threads with real-time
 * process callbacks (`PW_STREAM_FLAG_RT_PROCESS`). Rust callbacks must never
 * block, allocate, or log.
 */

#include <errno.h>
#include <math.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <pipewire/pipewire.h>
#include <spa/param/audio/format-utils.h>
#include <spa/param/props.h>
#include <spa/pod/builder.h>
#include <spa/pod/iter.h>

typedef void (*pico_pw_mic_pull_fn)(void *userdata, uint8_t *dst, size_t bytes);
typedef void (*pico_pw_capture_push_fn)(void *userdata, const uint8_t *src, size_t bytes);
typedef void (*pico_pw_volume_fn)(void *userdata, float gain_l, float gain_r);
typedef void (*pico_pw_streaming_fn)(void *userdata, int streaming);
typedef void (*pico_pw_state_fn)(void *userdata);

static pthread_once_t g_pw_audio_init_once = PTHREAD_ONCE_INIT;

static void init_pw_audio(void) {
    pw_init(NULL, NULL);
}

#define PICO_PW_PORT_CACHE_CAP 64
#define PICO_PW_LINK_CACHE_CAP 256
#define PICO_PW_ACTIVE_LINK_CAP 16
#define PICO_PW_MAX_CHANNELS 64

struct pico_pw_cached_port {
    uint32_t port_id;
    uint32_t node_id;
    uint8_t is_in;
    uint8_t ch_idx; /* 0 = FL, 1 = FR */
};

struct pico_pw_cached_link {
    uint32_t link_id;
    uint32_t out_node;
    uint32_t in_node;
};

struct pico_pw_active_link {
    uint32_t link_id;
    uint32_t out_node;
};

struct pico_pw_audio {
    struct pw_thread_loop *loop;
    struct pw_context *context;
    struct pw_core *core;
    struct pw_registry *registry;
    struct pw_stream *stream;
    struct spa_hook core_listener;
    struct spa_hook registry_listener;
    struct spa_hook stream_listener;
    int core_hooked;
    int registry_hooked;
    int stream_hooked;
    int loop_started;

    int is_capture;
    uint32_t stride;
    uint32_t latency_frames;

    char *target_node;
    uint32_t target_node_id;
    uint32_t target_in_fl;
    uint32_t target_in_fr;
    uint32_t self_node_id;
    uint32_t self_out_fl;
    uint32_t self_out_fr;

    struct pw_proxy *link_fl;
    struct pw_proxy *link_fr;
    struct spa_hook link_fl_listener;
    struct spa_hook link_fr_listener;
    int link_fl_hooked;
    int link_fr_hooked;

    struct pico_pw_cached_port port_cache[PICO_PW_PORT_CACHE_CAP];
    size_t port_cache_len;

    struct pico_pw_cached_link link_cache[PICO_PW_LINK_CACHE_CAP];
    size_t link_cache_len;
    struct pico_pw_active_link active_links[PICO_PW_ACTIVE_LINK_CAP];
    size_t active_links_len;

    struct pw_node *sink_node;
    struct spa_hook sink_node_listener;
    struct spa_hook sink_proxy_listener;
    int sink_node_hooked;
    int sink_proxy_hooked;
    uint32_t sink_node_id;
    float sink_volume;
    int sink_mute;
    float sink_ch_vols[PICO_PW_MAX_CHANNELS];
    uint32_t sink_n_ch_vols;
    uint32_t sink_ch_map[PICO_PW_MAX_CHANNELS];
    uint32_t sink_n_ch_map;
    int sink_has_soft_mute;
    int sink_soft_mute;
    float sink_soft_vols[PICO_PW_MAX_CHANNELS];
    uint32_t sink_n_soft_vols;
    int sink_prop_mcv;  /* -1 unknown, 0 false, 1 true */
    int sink_param_mcv; /* -1 unknown, 0 false, 1 true */
    float last_gain_l;
    float last_gain_r;

    pico_pw_mic_pull_fn pull_cb;
    pico_pw_capture_push_fn push_cb;
    pico_pw_volume_fn volume_cb;
    pico_pw_streaming_fn streaming_cb;
    pico_pw_state_fn dead_cb;
    void *userdata;

    atomic_int is_streaming;
    atomic_int failed;
    atomic_int closing;
};

static void signal_dead(struct pico_pw_audio *s) {
    if (atomic_load_explicit(&s->closing, memory_order_acquire)) {
        return;
    }
    if (atomic_exchange_explicit(&s->failed, 1, memory_order_acq_rel) == 0 && s->dead_cb) {
        s->dead_cb(s->userdata);
    }
}

static void destroy_link(struct pw_proxy **proxy, struct spa_hook *hook, int *hooked) {
    if (*hooked) {
        spa_hook_remove(hook);
        *hooked = 0;
    }
    if (*proxy) {
        pw_proxy_destroy(*proxy);
        *proxy = NULL;
    }
}

static void on_link_fl_destroy(void *data) {
    struct pico_pw_audio *s = data;
    if (s->link_fl_hooked) {
        spa_hook_remove(&s->link_fl_listener);
        s->link_fl_hooked = 0;
    }
    s->link_fl = NULL;
}

static void on_link_fr_destroy(void *data) {
    struct pico_pw_audio *s = data;
    if (s->link_fr_hooked) {
        spa_hook_remove(&s->link_fr_listener);
        s->link_fr_hooked = 0;
    }
    s->link_fr = NULL;
}

static const struct pw_proxy_events g_link_fl_events = {
    PW_VERSION_PROXY_EVENTS,
    .destroy = on_link_fl_destroy,
};

static const struct pw_proxy_events g_link_fr_events = {
    PW_VERSION_PROXY_EVENTS,
    .destroy = on_link_fr_destroy,
};

static void refresh_self_node_id(struct pico_pw_audio *s) {
    if (!s->stream || s->self_node_id != UINT32_MAX) {
        return;
    }
    uint32_t sid = pw_stream_get_node_id(s->stream);
    if (sid != PW_ID_ANY) {
        s->self_node_id = sid;
    }
}

static void apply_port(struct pico_pw_audio *s, uint32_t port_id, uint32_t node_id, int is_in, int ch_idx) {
    if (s->target_node_id != UINT32_MAX && node_id == s->target_node_id && is_in) {
        if (ch_idx == 0) {
            s->target_in_fl = port_id;
        } else if (ch_idx == 1) {
            s->target_in_fr = port_id;
        }
    } else if (s->self_node_id != UINT32_MAX && node_id == s->self_node_id && !is_in) {
        if (ch_idx == 0) {
            s->self_out_fl = port_id;
        } else if (ch_idx == 1) {
            s->self_out_fr = port_id;
        }
    }
}

static void rescan_port_cache(struct pico_pw_audio *s) {
    for (size_t i = 0; i < s->port_cache_len; i++) {
        const struct pico_pw_cached_port *cp = &s->port_cache[i];
        apply_port(s, cp->port_id, cp->node_id, cp->is_in, cp->ch_idx);
    }
}

static void cache_port(struct pico_pw_audio *s, uint32_t port_id, uint32_t node_id, int is_in, int ch_idx) {
    for (size_t i = 0; i < s->port_cache_len; i++) {
        if (s->port_cache[i].port_id == port_id) {
            s->port_cache[i].node_id = node_id;
            s->port_cache[i].is_in = (uint8_t)is_in;
            s->port_cache[i].ch_idx = (uint8_t)ch_idx;
            return;
        }
    }
    if (s->port_cache_len < PICO_PW_PORT_CACHE_CAP) {
        s->port_cache[s->port_cache_len++] = (struct pico_pw_cached_port){
            .port_id = port_id,
            .node_id = node_id,
            .is_in = (uint8_t)is_in,
            .ch_idx = (uint8_t)ch_idx,
        };
    }
}

static void remove_cached_port(struct pico_pw_audio *s, uint32_t port_id) {
    for (size_t i = 0; i < s->port_cache_len; i++) {
        if (s->port_cache[i].port_id == port_id) {
            s->port_cache[i] = s->port_cache[--s->port_cache_len];
            return;
        }
    }
}

static struct pw_proxy *create_port_link(
    struct pico_pw_audio *s,
    uint32_t out_node,
    uint32_t out_port,
    uint32_t in_node,
    uint32_t in_port,
    struct spa_hook *hook,
    int *hooked,
    const struct pw_proxy_events *events
) {
    struct pw_properties *lp = pw_properties_new(
        PW_KEY_OBJECT_LINGER, "false",
        NULL
    );
    if (!lp) {
        return NULL;
    }
    pw_properties_setf(lp, PW_KEY_LINK_OUTPUT_NODE, "%u", out_node);
    pw_properties_setf(lp, PW_KEY_LINK_OUTPUT_PORT, "%u", out_port);
    pw_properties_setf(lp, PW_KEY_LINK_INPUT_NODE, "%u", in_node);
    pw_properties_setf(lp, PW_KEY_LINK_INPUT_PORT, "%u", in_port);
    struct pw_proxy *proxy = pw_core_create_object(
        s->core,
        "link-factory",
        PW_TYPE_INTERFACE_Link,
        PW_VERSION_LINK,
        &lp->dict,
        0
    );
    pw_properties_free(lp);
    if (proxy) {
        pw_proxy_add_listener(proxy, hook, events, s);
        *hooked = 1;
    }
    return proxy;
}

static void try_create_mic_links(struct pico_pw_audio *s) {
    if (s->is_capture || atomic_load_explicit(&s->closing, memory_order_acquire) || !s->core) {
        return;
    }
    refresh_self_node_id(s);
    if (s->self_node_id == UINT32_MAX || s->target_node_id == UINT32_MAX) {
        return;
    }
    if (!s->link_fl && s->self_out_fl != UINT32_MAX && s->target_in_fl != UINT32_MAX) {
        s->link_fl = create_port_link(
            s,
            s->self_node_id,
            s->self_out_fl,
            s->target_node_id,
            s->target_in_fl,
            &s->link_fl_listener,
            &s->link_fl_hooked,
            &g_link_fl_events
        );
    }
    if (!s->link_fr && s->self_out_fr != UINT32_MAX && s->target_in_fr != UINT32_MAX) {
        s->link_fr = create_port_link(
            s,
            s->self_node_id,
            s->self_out_fr,
            s->target_node_id,
            s->target_in_fr,
            &s->link_fr_listener,
            &s->link_fr_hooked,
            &g_link_fr_events
        );
    }
}

static void reset_sink_props(struct pico_pw_audio *s) {
    s->sink_volume = 1.0f;
    s->sink_mute = 0;
    s->sink_n_ch_vols = 0;
    s->sink_n_ch_map = 0;
    s->sink_has_soft_mute = 0;
    s->sink_soft_mute = 0;
    s->sink_n_soft_vols = 0;
    s->sink_prop_mcv = -1;
    s->sink_param_mcv = -1;
}

static float sanitize_gain_c(float g) {
    if (!isfinite(g)) {
        return 1.0f;
    }
    if (g < 0.0f) {
        return 0.0f;
    }
    if (g > 4.0f) {
        return 4.0f;
    }
    if (fabsf(g - 1.0f) < 1e-4f) {
        return 1.0f;
    }
    if (g < 1e-5f) {
        return 0.0f;
    }
    return g;
}

static void emit_capture_gain(struct pico_pw_audio *s, float gl, float gr) {
    gl = sanitize_gain_c(gl);
    gr = sanitize_gain_c(gr);
    if (gl != s->last_gain_l || gr != s->last_gain_r) {
        s->last_gain_l = gl;
        s->last_gain_r = gr;
        if (s->volume_cb && !atomic_load_explicit(&s->closing, memory_order_acquire)) {
            s->volume_cb(s->userdata, gl, gr);
        }
    }
}

static void extract_stereo_vols(
    const float *vols,
    uint32_t n_vols,
    const uint32_t *ch_map,
    uint32_t n_ch_map,
    float *out_l,
    float *out_r
) {
    if (n_vols == 0) {
        *out_l = 1.0f;
        *out_r = 1.0f;
        return;
    }
    if (n_vols == 1) {
        *out_l = vols[0];
        *out_r = vols[0];
        return;
    }
    uint32_t idx_l = UINT32_MAX;
    uint32_t idx_r = UINT32_MAX;
    uint32_t limit = n_ch_map < n_vols ? n_ch_map : n_vols;
    for (uint32_t i = 0; i < limit; i++) {
        if (ch_map[i] == SPA_AUDIO_CHANNEL_FL && idx_l == UINT32_MAX) {
            idx_l = i;
        } else if (ch_map[i] == SPA_AUDIO_CHANNEL_FR && idx_r == UINT32_MAX) {
            idx_r = i;
        }
    }
    if (idx_l == UINT32_MAX) {
        idx_l = 0;
    }
    if (idx_r == UINT32_MAX) {
        idx_r = 1;
    }
    *out_l = vols[idx_l];
    *out_r = vols[idx_r];
}

static float residual_gain(float target, float already) {
    if (target <= 0.0f) {
        return 0.0f;
    }
    if (already > 1e-6f) {
        return target / already;
    }
    return 1.0f;
}

static void recompute_sink_gain(struct pico_pw_audio *s) {
    float ch_l = 1.0f;
    float ch_r = 1.0f;
    extract_stereo_vols(s->sink_ch_vols, s->sink_n_ch_vols, s->sink_ch_map, s->sink_n_ch_map, &ch_l, &ch_r);
    float target_l = s->sink_mute ? 0.0f : s->sink_volume * ch_l;
    float target_r = s->sink_mute ? 0.0f : s->sink_volume * ch_r;
    int mcv = (s->sink_param_mcv >= 0) ? s->sink_param_mcv : (s->sink_prop_mcv > 0 ? 1 : 0);
    if (!mcv) {
        emit_capture_gain(s, target_l, target_r);
        return;
    }
    if (!s->sink_has_soft_mute && s->sink_n_soft_vols == 0) {
        /* PipeWire reports monitor.channel-volumes=true without soft volume details;
         * assume it already applied sink volume to monitor ports. */
        emit_capture_gain(s, 1.0f, 1.0f);
        return;
    }
    float soft_l = 1.0f;
    float soft_r = 1.0f;
    extract_stereo_vols(s->sink_soft_vols, s->sink_n_soft_vols, s->sink_ch_map, s->sink_n_ch_map, &soft_l, &soft_r);
    if (s->sink_soft_mute) {
        soft_l = 0.0f;
        soft_r = 0.0f;
    }
    emit_capture_gain(s, residual_gain(target_l, soft_l), residual_gain(target_r, soft_r));
}

static void unbind_sink_node(struct pico_pw_audio *s) {
    if (s->sink_node_hooked) {
        spa_hook_remove(&s->sink_node_listener);
        s->sink_node_hooked = 0;
    }
    if (s->sink_proxy_hooked) {
        spa_hook_remove(&s->sink_proxy_listener);
        s->sink_proxy_hooked = 0;
    }
    if (s->sink_node) {
        pw_proxy_destroy((struct pw_proxy *)s->sink_node);
        s->sink_node = NULL;
    }
    s->sink_node_id = UINT32_MAX;
    reset_sink_props(s);
}

static void on_sink_proxy_destroy(void *data) {
    struct pico_pw_audio *s = data;
    if (s->sink_node_hooked) {
        spa_hook_remove(&s->sink_node_listener);
        s->sink_node_hooked = 0;
    }
    if (s->sink_proxy_hooked) {
        spa_hook_remove(&s->sink_proxy_listener);
        s->sink_proxy_hooked = 0;
    }
    s->sink_node = NULL;
    s->sink_node_id = UINT32_MAX;
    reset_sink_props(s);
}

static const struct pw_proxy_events g_sink_proxy_events = {
    PW_VERSION_PROXY_EVENTS,
    .destroy = on_sink_proxy_destroy,
};

static int parse_bool_str(const char *v) {
    return (v && (strcmp(v, "true") == 0 || strcmp(v, "1") == 0)) ? 1 : 0;
}

static void on_sink_node_info(void *data, const struct pw_node_info *info) {
    struct pico_pw_audio *s = data;
    if (!info || !info->props) {
        return;
    }
    const char *mcv = spa_dict_lookup(info->props, "monitor.channel-volumes");
    if (mcv) {
        s->sink_prop_mcv = parse_bool_str(mcv);
        recompute_sink_gain(s);
    }
}

static void on_sink_node_param(
    void *data,
    int seq,
    uint32_t id,
    uint32_t index,
    uint32_t next,
    const struct spa_pod *param
) {
    struct pico_pw_audio *s = data;
    (void)seq;
    (void)index;
    (void)next;
    if (id != SPA_PARAM_Props || !param || !spa_pod_is_object(param)) {
        return;
    }
    const struct spa_pod_prop *prop;
    SPA_POD_OBJECT_FOREACH((const struct spa_pod_object *)param, prop) {
        switch (prop->key) {
        case SPA_PROP_volume: {
            float v = 1.0f;
            if (spa_pod_get_float(&prop->value, &v) == 0) {
                s->sink_volume = v;
            }
            break;
        }
        case SPA_PROP_mute: {
            bool b = false;
            if (spa_pod_get_bool(&prop->value, &b) == 0) {
                s->sink_mute = b ? 1 : 0;
            }
            break;
        }
        case SPA_PROP_channelVolumes: {
            uint32_t n = 0, sz = 0, type = 0;
            const void *vals = spa_pod_get_array_full(&prop->value, &n, &sz, &type);
            if (vals && type == SPA_TYPE_Float && sz == sizeof(float)) {
                if (n > PICO_PW_MAX_CHANNELS) {
                    n = PICO_PW_MAX_CHANNELS;
                }
                memcpy(s->sink_ch_vols, vals, (size_t)n * sizeof(float));
                s->sink_n_ch_vols = n;
            }
            break;
        }
        case SPA_PROP_channelMap: {
            uint32_t n = 0, sz = 0, type = 0;
            const void *vals = spa_pod_get_array_full(&prop->value, &n, &sz, &type);
            if (vals && type == SPA_TYPE_Id && sz == sizeof(uint32_t)) {
                if (n > PICO_PW_MAX_CHANNELS) {
                    n = PICO_PW_MAX_CHANNELS;
                }
                memcpy(s->sink_ch_map, vals, (size_t)n * sizeof(uint32_t));
                s->sink_n_ch_map = n;
            }
            break;
        }
        case SPA_PROP_softMute: {
            bool b = false;
            if (spa_pod_get_bool(&prop->value, &b) == 0) {
                s->sink_has_soft_mute = 1;
                s->sink_soft_mute = b ? 1 : 0;
            }
            break;
        }
        case SPA_PROP_softVolumes: {
            uint32_t n = 0, sz = 0, type = 0;
            const void *vals = spa_pod_get_array_full(&prop->value, &n, &sz, &type);
            if (vals && type == SPA_TYPE_Float && sz == sizeof(float)) {
                if (n > PICO_PW_MAX_CHANNELS) {
                    n = PICO_PW_MAX_CHANNELS;
                }
                memcpy(s->sink_soft_vols, vals, (size_t)n * sizeof(float));
                s->sink_n_soft_vols = n;
            }
            break;
        }
        case SPA_PROP_params: {
            if (spa_pod_is_struct(&prop->value)) {
                int expect_val = 0;
                int want_mcv = 0;
                const struct spa_pod *item;
                SPA_POD_STRUCT_FOREACH((const struct spa_pod_struct *)&prop->value, item) {
                    if (!expect_val) {
                        const char *k = NULL;
                        want_mcv = (spa_pod_get_string(item, &k) == 0 && k &&
                                    strcmp(k, "monitor.channel-volumes") == 0);
                        expect_val = 1;
                    } else {
                        if (want_mcv) {
                            bool b = false;
                            const char *vs = NULL;
                            if (spa_pod_get_bool(item, &b) == 0) {
                                s->sink_param_mcv = b ? 1 : 0;
                            } else if (spa_pod_get_string(item, &vs) == 0 && vs) {
                                s->sink_param_mcv = parse_bool_str(vs);
                            }
                        }
                        expect_val = 0;
                        want_mcv = 0;
                    }
                }
            }
            break;
        }
        default:
            break;
        }
    }
    recompute_sink_gain(s);
}

static const struct pw_node_events g_sink_node_events = {
    PW_VERSION_NODE_EVENTS,
    .info = on_sink_node_info,
    .param = on_sink_node_param,
};

static void update_capture_sink_binding(struct pico_pw_audio *s) {
    if (!s->is_capture) {
        return;
    }
    uint32_t desired = UINT32_MAX;
    if (s->active_links_len > 0) {
        desired = s->active_links[s->active_links_len - 1].out_node;
    } else if (s->target_node_id != UINT32_MAX) {
        desired = s->target_node_id;
    }
    if (desired == s->sink_node_id) {
        return;
    }
    unbind_sink_node(s);
    if (desired == UINT32_MAX || !s->registry ||
        atomic_load_explicit(&s->closing, memory_order_acquire)) {
        emit_capture_gain(s, 1.0f, 1.0f);
        return;
    }
    s->sink_node = pw_registry_bind(
        s->registry,
        desired,
        PW_TYPE_INTERFACE_Node,
        PW_VERSION_NODE,
        0
    );
    if (!s->sink_node) {
        emit_capture_gain(s, 1.0f, 1.0f);
        return;
    }
    s->sink_node_id = desired;
    pw_proxy_add_listener(
        (struct pw_proxy *)s->sink_node,
        &s->sink_proxy_listener,
        &g_sink_proxy_events,
        s
    );
    s->sink_proxy_hooked = 1;
    pw_node_add_listener(s->sink_node, &s->sink_node_listener, &g_sink_node_events, s);
    s->sink_node_hooked = 1;
    uint32_t param_ids[1] = { SPA_PARAM_Props };
    pw_node_subscribe_params(s->sink_node, param_ids, 1);
    pw_node_enum_params(s->sink_node, 0, SPA_PARAM_Props, 0, UINT32_MAX, NULL);
}

static int parse_u32_prop(const char *str, uint32_t *out) {
    if (!str || str[0] == '\0') {
        return 0;
    }
    char *end = NULL;
    unsigned long parsed = strtoul(str, &end, 10);
    if (end == str || *end != '\0' || parsed >= UINT32_MAX) {
        return 0;
    }
    *out = (uint32_t)parsed;
    return 1;
}

static void record_active_link(struct pico_pw_audio *s, uint32_t link_id, uint32_t out_node) {
    for (size_t i = 0; i < s->active_links_len; i++) {
        if (s->active_links[i].link_id == link_id) {
            s->active_links[i].out_node = out_node;
            return;
        }
    }
    if (s->active_links_len < PICO_PW_ACTIVE_LINK_CAP) {
        s->active_links[s->active_links_len++] = (struct pico_pw_active_link){
            .link_id = link_id,
            .out_node = out_node,
        };
    } else {
        memmove(
            &s->active_links[0],
            &s->active_links[1],
            (PICO_PW_ACTIVE_LINK_CAP - 1) * sizeof(s->active_links[0])
        );
        s->active_links[PICO_PW_ACTIVE_LINK_CAP - 1] = (struct pico_pw_active_link){
            .link_id = link_id,
            .out_node = out_node,
        };
    }
}

static void cache_link(struct pico_pw_audio *s, uint32_t link_id, uint32_t out_node, uint32_t in_node) {
    for (size_t i = 0; i < s->link_cache_len; i++) {
        if (s->link_cache[i].link_id == link_id) {
            s->link_cache[i].out_node = out_node;
            s->link_cache[i].in_node = in_node;
            return;
        }
    }
    if (s->link_cache_len < PICO_PW_LINK_CACHE_CAP) {
        s->link_cache[s->link_cache_len++] = (struct pico_pw_cached_link){
            .link_id = link_id,
            .out_node = out_node,
            .in_node = in_node,
        };
    }
}

static void promote_cached_links(struct pico_pw_audio *s) {
    if (s->self_node_id == UINT32_MAX) {
        return;
    }
    for (size_t i = 0; i < s->link_cache_len; i++) {
        if (s->link_cache[i].in_node == s->self_node_id) {
            record_active_link(s, s->link_cache[i].link_id, s->link_cache[i].out_node);
        }
    }
    s->link_cache_len = 0;
}

static int remove_cached_link(struct pico_pw_audio *s, uint32_t link_id) {
    for (size_t i = 0; i < s->link_cache_len; i++) {
        if (s->link_cache[i].link_id == link_id) {
            s->link_cache[i] = s->link_cache[--s->link_cache_len];
            return 1;
        }
    }
    return 0;
}

static int remove_active_link(struct pico_pw_audio *s, uint32_t link_id) {
    for (size_t i = 0; i < s->active_links_len; i++) {
        if (s->active_links[i].link_id == link_id) {
            if (i + 1 < s->active_links_len) {
                memmove(
                    &s->active_links[i],
                    &s->active_links[i + 1],
                    (s->active_links_len - i - 1) * sizeof(s->active_links[0])
                );
            }
            s->active_links_len--;
            return 1;
        }
    }
    return 0;
}

static void on_registry_global(
    void *data,
    uint32_t id,
    uint32_t permissions,
    const char *type,
    uint32_t version,
    const struct spa_dict *props
) {
    struct pico_pw_audio *s = data;
    (void)permissions;
    (void)version;
    if (!props || atomic_load_explicit(&s->closing, memory_order_acquire)) {
        return;
    }

    if (s->is_capture) {
        if (strcmp(type, PW_TYPE_INTERFACE_Node) == 0) {
            const char *name = spa_dict_lookup(props, PW_KEY_NODE_NAME);
            if (name && s->target_node && strcmp(name, s->target_node) == 0) {
                s->target_node_id = id;
                update_capture_sink_binding(s);
            }
            return;
        }
        if (strcmp(type, PW_TYPE_INTERFACE_Link) == 0) {
            uint32_t out_node = UINT32_MAX;
            uint32_t in_node = UINT32_MAX;
            if (!parse_u32_prop(spa_dict_lookup(props, PW_KEY_LINK_OUTPUT_NODE), &out_node) ||
                !parse_u32_prop(spa_dict_lookup(props, PW_KEY_LINK_INPUT_NODE), &in_node)) {
                return;
            }
            refresh_self_node_id(s);
            if (s->self_node_id != UINT32_MAX) {
                if (in_node == s->self_node_id) {
                    record_active_link(s, id, out_node);
                    update_capture_sink_binding(s);
                }
            } else {
                cache_link(s, id, out_node, in_node);
            }
        }
        return;
    }

    if (strcmp(type, PW_TYPE_INTERFACE_Node) == 0) {
        const char *name = spa_dict_lookup(props, PW_KEY_NODE_NAME);
        if (name && s->target_node && strcmp(name, s->target_node) == 0) {
            s->target_node_id = id;
            rescan_port_cache(s);
            try_create_mic_links(s);
        }
        return;
    }

    if (strcmp(type, PW_TYPE_INTERFACE_Port) == 0) {
        const char *node_id_str = spa_dict_lookup(props, PW_KEY_NODE_ID);
        const char *dir = spa_dict_lookup(props, "port.direction");
        const char *ch = spa_dict_lookup(props, PW_KEY_AUDIO_CHANNEL);
        const char *pname = spa_dict_lookup(props, PW_KEY_PORT_NAME);
        if (!node_id_str || !dir) {
            return;
        }
        uint32_t port_node_id = UINT32_MAX;
        if (!parse_u32_prop(node_id_str, &port_node_id)) {
            return;
        }

        int is_in = -1;
        if (strcmp(dir, "in") == 0) {
            is_in = 1;
        } else if (strcmp(dir, "out") == 0) {
            is_in = 0;
        } else {
            return;
        }

        int ch_idx = -1;
        if ((ch && strcmp(ch, "FL") == 0) ||
            (pname && (strcmp(pname, "input_FL") == 0 || strcmp(pname, "output_FL") == 0))) {
            ch_idx = 0;
        } else if ((ch && strcmp(ch, "FR") == 0) ||
                   (pname && (strcmp(pname, "input_FR") == 0 || strcmp(pname, "output_FR") == 0))) {
            ch_idx = 1;
        } else {
            return;
        }

        refresh_self_node_id(s);
        if (port_node_id == s->target_node_id || port_node_id == s->self_node_id) {
            apply_port(s, id, port_node_id, is_in, ch_idx);
            try_create_mic_links(s);
        } else {
            cache_port(s, id, port_node_id, is_in, ch_idx);
        }
    }
}

static void on_registry_global_remove(void *data, uint32_t id) {
    struct pico_pw_audio *s = data;
    if (s->is_capture) {
        (void)remove_cached_link(s, id);
        int changed = remove_active_link(s, id);
        if (id == s->target_node_id) {
            s->target_node_id = UINT32_MAX;
            changed = 1;
        }
        if (changed || id == s->sink_node_id) {
            update_capture_sink_binding(s);
        }
        return;
    }
    remove_cached_port(s, id);
    if (id == s->target_node_id) {
        destroy_link(&s->link_fl, &s->link_fl_listener, &s->link_fl_hooked);
        destroy_link(&s->link_fr, &s->link_fr_listener, &s->link_fr_hooked);
        s->target_node_id = UINT32_MAX;
        s->target_in_fl = UINT32_MAX;
        s->target_in_fr = UINT32_MAX;
        return;
    }
    if (id == s->target_in_fl) {
        destroy_link(&s->link_fl, &s->link_fl_listener, &s->link_fl_hooked);
        s->target_in_fl = UINT32_MAX;
    }
    if (id == s->self_out_fl) {
        destroy_link(&s->link_fl, &s->link_fl_listener, &s->link_fl_hooked);
        s->self_out_fl = UINT32_MAX;
    }
    if (id == s->target_in_fr) {
        destroy_link(&s->link_fr, &s->link_fr_listener, &s->link_fr_hooked);
        s->target_in_fr = UINT32_MAX;
    }
    if (id == s->self_out_fr) {
        destroy_link(&s->link_fr, &s->link_fr_listener, &s->link_fr_hooked);
        s->self_out_fr = UINT32_MAX;
    }
}

static const struct pw_registry_events g_registry_events = {
    PW_VERSION_REGISTRY_EVENTS,
    .global = on_registry_global,
    .global_remove = on_registry_global_remove,
};

static void on_core_error(void *data, uint32_t id, int seq, int res, const char *message) {
    struct pico_pw_audio *s = data;
    (void)seq;
    (void)message;
    if (id == PW_ID_CORE && res == -EPIPE) {
        signal_dead(s);
    }
}

static const struct pw_core_events g_core_events = {
    PW_VERSION_CORE_EVENTS,
    .error = on_core_error,
};

static void on_stream_state_changed(
    void *data,
    enum pw_stream_state old,
    enum pw_stream_state state,
    const char *error
) {
    struct pico_pw_audio *s = data;
    (void)error;
    uint32_t prev = s->self_node_id;
    refresh_self_node_id(s);
    if (prev == UINT32_MAX && s->self_node_id != UINT32_MAX) {
        if (s->is_capture) {
            promote_cached_links(s);
            update_capture_sink_binding(s);
        } else {
            rescan_port_cache(s);
            try_create_mic_links(s);
        }
    }
    int now_streaming = (state == PW_STREAM_STATE_STREAMING) ? 1 : 0;
    if (!atomic_load_explicit(&s->closing, memory_order_acquire) &&
        atomic_exchange_explicit(&s->is_streaming, now_streaming, memory_order_acq_rel) != now_streaming &&
        s->streaming_cb) {
        s->streaming_cb(s->userdata, now_streaming);
    }
    if (state == PW_STREAM_STATE_ERROR ||
        (state == PW_STREAM_STATE_UNCONNECTED && old != PW_STREAM_STATE_UNCONNECTED)) {
        signal_dead(s);
    }
}

static void on_mic_process(void *data) {
    struct pico_pw_audio *s = data;
    struct pw_buffer *b = pw_stream_dequeue_buffer(s->stream);
    if (!b) {
        return;
    }
    struct spa_buffer *buf = b->buffer;
    if (!buf || buf->n_datas == 0 || !buf->datas[0].data || !buf->datas[0].chunk) {
        pw_stream_queue_buffer(s->stream, b);
        return;
    }
    struct spa_data *d = &buf->datas[0];
    uint32_t stride = s->stride;
    uint32_t max_frames = stride ? (d->maxsize / stride) : 0;
    if (max_frames == 0) {
        d->chunk->offset = 0;
        d->chunk->stride = stride;
        d->chunk->size = 0;
        b->size = 0;
        pw_stream_queue_buffer(s->stream, b);
        return;
    }

    uint32_t n_frames = b->requested ? (uint32_t)b->requested : s->latency_frames;
    if (n_frames == 0) {
        n_frames = max_frames;
    }
    if (n_frames > max_frames) {
        n_frames = max_frames;
    }

    size_t n_bytes = (size_t)n_frames * (size_t)stride;
    if (s->pull_cb) {
        s->pull_cb(s->userdata, (uint8_t *)d->data, n_bytes);
    } else {
        memset(d->data, 0, n_bytes);
    }

    d->chunk->offset = 0;
    d->chunk->stride = stride;
    d->chunk->size = (uint32_t)n_bytes;
    b->size = n_frames;
    pw_stream_queue_buffer(s->stream, b);
}

static void on_capture_process(void *data) {
    struct pico_pw_audio *s = data;
    struct pw_buffer *b = pw_stream_dequeue_buffer(s->stream);
    if (!b) {
        return;
    }
    struct spa_buffer *buf = b->buffer;
    if (buf && buf->n_datas > 0 && buf->datas[0].data && buf->datas[0].chunk) {
        struct spa_data *d = &buf->datas[0];
        uint32_t offset = d->chunk->offset;
        if (offset > d->maxsize) {
            offset = d->maxsize;
        }
        uint32_t size = d->chunk->size;
        uint32_t avail = d->maxsize - offset;
        if (size > avail) {
            size = avail;
        }
        if (size > 0 && s->push_cb) {
            s->push_cb(s->userdata, (const uint8_t *)d->data + offset, (size_t)size);
        }
    }
    pw_stream_queue_buffer(s->stream, b);
}

static const struct pw_stream_events g_mic_stream_events = {
    PW_VERSION_STREAM_EVENTS,
    .state_changed = on_stream_state_changed,
    .process = on_mic_process,
};

static const struct pw_stream_events g_capture_stream_events = {
    PW_VERSION_STREAM_EVENTS,
    .state_changed = on_stream_state_changed,
    .process = on_capture_process,
};

static void destroy_audio_stream(struct pico_pw_audio *s) {
    if (!s) {
        return;
    }
    atomic_store_explicit(&s->closing, 1, memory_order_release);

    if (s->loop) {
        if (s->loop_started) {
            pw_thread_loop_lock(s->loop);
        }
        destroy_link(&s->link_fl, &s->link_fl_listener, &s->link_fl_hooked);
        destroy_link(&s->link_fr, &s->link_fr_listener, &s->link_fr_hooked);
        unbind_sink_node(s);
        if (s->registry_hooked) {
            spa_hook_remove(&s->registry_listener);
            s->registry_hooked = 0;
        }
        if (s->registry) {
            pw_proxy_destroy((struct pw_proxy *)s->registry);
            s->registry = NULL;
        }
        if (s->stream_hooked) {
            spa_hook_remove(&s->stream_listener);
            s->stream_hooked = 0;
        }
        if (s->stream) {
            pw_stream_destroy(s->stream);
            s->stream = NULL;
        }
        if (s->core_hooked) {
            spa_hook_remove(&s->core_listener);
            s->core_hooked = 0;
        }
        if (s->core) {
            pw_core_disconnect(s->core);
            s->core = NULL;
        }
        if (s->context) {
            pw_context_destroy(s->context);
            s->context = NULL;
        }
        if (s->loop_started) {
            pw_thread_loop_unlock(s->loop);
            pw_thread_loop_stop(s->loop);
            s->loop_started = 0;
        }
        pw_thread_loop_destroy(s->loop);
        s->loop = NULL;
    }

    free(s->target_node);
    free(s);
}

static struct pico_pw_audio *open_audio_stream(
    int is_capture,
    const char *target_node,
    uint32_t rate,
    uint32_t channels,
    uint32_t latency_frames,
    pico_pw_mic_pull_fn pull_cb,
    pico_pw_capture_push_fn push_cb,
    pico_pw_volume_fn volume_cb,
    pico_pw_streaming_fn streaming_cb,
    pico_pw_state_fn dead_cb,
    void *userdata
) {
    if (rate == 0 || channels == 0 || channels > 2) {
        return NULL;
    }
    if (!is_capture && (!target_node || target_node[0] == '\0')) {
        return NULL;
    }

    pthread_once(&g_pw_audio_init_once, init_pw_audio);

    struct pico_pw_audio *s = calloc(1, sizeof(*s));
    if (!s) {
        return NULL;
    }
    s->is_capture = is_capture;
    s->stride = channels * sizeof(int16_t);
    s->latency_frames = latency_frames;
    s->target_node_id = UINT32_MAX;
    s->target_in_fl = UINT32_MAX;
    s->target_in_fr = UINT32_MAX;
    s->self_node_id = UINT32_MAX;
    s->self_out_fl = UINT32_MAX;
    s->self_out_fr = UINT32_MAX;
    s->sink_node_id = UINT32_MAX;
    s->last_gain_l = 1.0f;
    s->last_gain_r = 1.0f;
    reset_sink_props(s);
    s->pull_cb = pull_cb;
    s->push_cb = push_cb;
    s->volume_cb = volume_cb;
    s->streaming_cb = streaming_cb;
    s->dead_cb = dead_cb;
    s->userdata = userdata;
    atomic_init(&s->is_streaming, 0);
    atomic_init(&s->failed, 0);
    atomic_init(&s->closing, 0);

    if (target_node && target_node[0] != '\0') {
        s->target_node = strdup(target_node);
        if (!s->target_node) {
            destroy_audio_stream(s);
            return NULL;
        }
    }

    const char *loop_name = is_capture ? "pico-pw-capture" : "pico-pw-mic";
    s->loop = pw_thread_loop_new(loop_name, NULL);
    if (!s->loop) {
        destroy_audio_stream(s);
        return NULL;
    }

    if (pw_thread_loop_start(s->loop) < 0) {
        destroy_audio_stream(s);
        return NULL;
    }
    s->loop_started = 1;

    pw_thread_loop_lock(s->loop);

    s->context = pw_context_new(pw_thread_loop_get_loop(s->loop), NULL, 0);
    if (!s->context) {
        pw_thread_loop_unlock(s->loop);
        destroy_audio_stream(s);
        return NULL;
    }

    s->core = pw_context_connect(s->context, NULL, 0);
    if (!s->core) {
        pw_thread_loop_unlock(s->loop);
        destroy_audio_stream(s);
        return NULL;
    }
    pw_core_add_listener(s->core, &s->core_listener, &g_core_events, s);
    s->core_hooked = 1;

    s->registry = pw_core_get_registry(s->core, PW_VERSION_REGISTRY, 0);
    if (!s->registry) {
        pw_thread_loop_unlock(s->loop);
        destroy_audio_stream(s);
        return NULL;
    }
    pw_registry_add_listener(s->registry, &s->registry_listener, &g_registry_events, s);
    s->registry_hooked = 1;

    char latency_buf[64];
    char rate_buf[64];
    snprintf(latency_buf, sizeof(latency_buf), "%u/%u", latency_frames ? latency_frames : 480, rate);
    snprintf(rate_buf, sizeof(rate_buf), "1/%u", rate ? rate : 48000);

    struct pw_properties *props = is_capture
        ? pw_properties_new(
              PW_KEY_MEDIA_TYPE, "Audio",
              PW_KEY_MEDIA_CATEGORY, "Capture",
              PW_KEY_MEDIA_ROLE, "Game",
              PW_KEY_APP_NAME, "PICO Connect",
              PW_KEY_NODE_NAME, "pico-headset-speaker-capture",
              PW_KEY_NODE_DESCRIPTION, "PICO Headset Speaker Capture",
              PW_KEY_STREAM_CAPTURE_SINK, "true",
              PW_KEY_NODE_LATENCY, latency_buf,
              PW_KEY_NODE_RATE, rate_buf,
              NULL
          )
        : pw_properties_new(
              PW_KEY_MEDIA_TYPE, "Audio",
              PW_KEY_MEDIA_CATEGORY, "Playback",
              PW_KEY_MEDIA_ROLE, "Communication",
              PW_KEY_APP_NAME, "PICO Connect",
              PW_KEY_NODE_NAME, "pico-headset-mic-feed",
              PW_KEY_NODE_DESCRIPTION, "PICO Headset Microphone Feed",
              PW_KEY_NODE_AUTOCONNECT, "false",
              PW_KEY_NODE_DONT_RECONNECT, "true",
              "node.dont-move", "true",
              PW_KEY_NODE_LATENCY, latency_buf,
              PW_KEY_NODE_RATE, rate_buf,
              NULL
          );
    if (!props) {
        pw_thread_loop_unlock(s->loop);
        destroy_audio_stream(s);
        return NULL;
    }

    if (is_capture && target_node && target_node[0] != '\0') {
        pw_properties_set(props, PW_KEY_TARGET_OBJECT, target_node);
        pw_properties_set(props, "node.dont-fallback", "true");
        pw_properties_set(props, "node.dont-move", "true");
        pw_properties_set(props, "node.linger", "true");
    }

    const char *stream_name = is_capture
        ? "pico-headset-speaker-capture"
        : "pico-headset-mic-feed";
    s->stream = pw_stream_new(s->core, stream_name, props);
    /* pw_stream_new takes ownership of props even on failure. */
    if (!s->stream) {
        pw_thread_loop_unlock(s->loop);
        destroy_audio_stream(s);
        return NULL;
    }

    pw_stream_add_listener(
        s->stream,
        &s->stream_listener,
        is_capture ? &g_capture_stream_events : &g_mic_stream_events,
        s
    );
    s->stream_hooked = 1;

    uint8_t pod_buf[1024];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(pod_buf, sizeof(pod_buf));
    struct spa_audio_info_raw info = SPA_AUDIO_INFO_RAW_INIT(
        .format = SPA_AUDIO_FORMAT_S16_LE,
        .rate = rate,
        .channels = channels
    );
    if (channels == 1) {
        info.position[0] = SPA_AUDIO_CHANNEL_MONO;
    } else {
        info.position[0] = SPA_AUDIO_CHANNEL_FL;
        info.position[1] = SPA_AUDIO_CHANNEL_FR;
    }
    const struct spa_pod *params[1];
    params[0] = spa_format_audio_raw_build(&b, SPA_PARAM_EnumFormat, &info);

    enum pw_stream_flags flags = PW_STREAM_FLAG_MAP_BUFFERS | PW_STREAM_FLAG_RT_PROCESS;
    if (is_capture) {
        flags |= PW_STREAM_FLAG_AUTOCONNECT;
    }

    int res = pw_stream_connect(
        s->stream,
        is_capture ? PW_DIRECTION_INPUT : PW_DIRECTION_OUTPUT,
        PW_ID_ANY,
        flags,
        params,
        1
    );
    if (res >= 0) {
        refresh_self_node_id(s);
        if (is_capture) {
            promote_cached_links(s);
            update_capture_sink_binding(s);
        } else {
            rescan_port_cache(s);
            try_create_mic_links(s);
        }
    }
    pw_thread_loop_unlock(s->loop);

    if (res < 0) {
        destroy_audio_stream(s);
        return NULL;
    }
    return s;
}

void *pico_pw_mic_open(
    const char *target_node,
    uint32_t rate,
    uint32_t channels,
    uint32_t latency_frames,
    pico_pw_mic_pull_fn pull_cb,
    pico_pw_streaming_fn streaming_cb,
    pico_pw_state_fn dead_cb,
    void *userdata
) {
    return open_audio_stream(
        0, target_node, rate, channels, latency_frames, pull_cb, NULL, NULL, streaming_cb, dead_cb, userdata
    );
}

int pico_pw_mic_is_alive(const void *ptr) {
    const struct pico_pw_audio *s = ptr;
    if (!s) {
        return 0;
    }
    return atomic_load_explicit(&s->failed, memory_order_acquire) == 0 ? 1 : 0;
}

void pico_pw_mic_close(void *ptr) {
    destroy_audio_stream((struct pico_pw_audio *)ptr);
}

void *pico_pw_capture_open(
    const char *target_node,
    uint32_t rate,
    uint32_t channels,
    uint32_t latency_frames,
    pico_pw_capture_push_fn push_cb,
    pico_pw_volume_fn volume_cb,
    pico_pw_state_fn dead_cb,
    void *userdata
) {
    return open_audio_stream(
        1, target_node, rate, channels, latency_frames, NULL, push_cb, volume_cb, NULL, dead_cb, userdata
    );
}

int pico_pw_capture_is_alive(const void *ptr) {
    const struct pico_pw_audio *s = ptr;
    if (!s) {
        return 0;
    }
    return atomic_load_explicit(&s->failed, memory_order_acquire) == 0 ? 1 : 0;
}

void pico_pw_capture_close(void *ptr) {
    destroy_audio_stream((struct pico_pw_audio *)ptr);
}
