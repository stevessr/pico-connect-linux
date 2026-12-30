// Direct in-process DMA-BUF -> Vulkan compute (bgra_to_nv12_img.comp -> AVVkFrame)
// -> h264_vulkan / hevc_vulkan / av1_vulkan. Falls back to FFmpeg libplacebo filtergraph
// if direct compute imageStore is disabled or unsupported.
#define _GNU_SOURCE
#include <libavcodec/avcodec.h>
#include <libavfilter/avfilter.h>
#include <libavfilter/buffersink.h>
#include <libavfilter/buffersrc.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_drm.h>
#include <libavutil/hwcontext_vulkan.h>
#include <libavutil/opt.h>
#include <libavutil/pixdesc.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <unistd.h>
#include <vulkan/vulkan.h>

#ifdef PICO_HAS_VKVIDEO_DIRECT_SPV
#include "bgra_to_nv12_img_spv.h"
#endif

#ifndef DMA_BUF_IOCTL_EXPORT_SYNC_FILE
struct pico_dma_buf_export_sync_file {
    uint32_t flags;
    int32_t fd;
};
#define PICO_DMA_BUF_SYNC_READ 1u
#define PICO_DMA_BUF_IOCTL_EXPORT_SYNC_FILE _IOWR('b', 2, struct pico_dma_buf_export_sync_file)
#else
#define pico_dma_buf_export_sync_file dma_buf_export_sync_file
#define PICO_DMA_BUF_SYNC_READ DMA_BUF_SYNC_READ
#define PICO_DMA_BUF_IOCTL_EXPORT_SYNC_FILE DMA_BUF_IOCTL_EXPORT_SYNC_FILE
#endif

#define VK_DIRECT_DMABUF_CACHE 4
#define VK_DIRECT_DST_CACHE 16
#define VK_DIRECT_RING 4

typedef struct {
    uint64_t dev;
    uint64_t ino;
    uint32_t w, h;
    uint32_t fourcc;
    uint64_t modifier;
    uint32_t num_planes;
    VkImage image;
    VkDeviceMemory mem;
    VkImageView view;
    VkImageLayout layout;
    int has_ring_slot;
    uint32_t last_ring_slot;
} DmabufCacheEntry;

typedef struct {
    VkImage img0;
    VkImage img1;
    VkImageView view_y;
    VkImageView view_uv;
    VkDescriptorSet ds[VK_DIRECT_DMABUF_CACHE];
    VkImageView ds_src_view[VK_DIRECT_DMABUF_CACHE];
    int initialized;
} DstCacheEntry;

typedef struct {
    uint32_t dst_w;
    uint32_t dst_h;
    uint32_t padded_w;
    uint32_t padded_h;
    uint32_t rotation;
    uint32_t swap_rb;
    uint32_t limited;
    uint32_t src_w;
    uint32_t src_h;
} DirectPushParams;

typedef struct {
    int ready;
    int failed;
    VkInstance inst;
    VkPhysicalDevice phys;
    VkDevice dev;
    VkQueue queue;
    uint32_t queue_family;
    VkPhysicalDeviceMemoryProperties mem_props;

    PFN_vkGetDeviceProcAddr get_dev_proc;
    PFN_vkGetPhysicalDeviceMemoryProperties get_mem_props;
    PFN_vkGetDeviceQueue get_queue;
    PFN_vkCreateImage create_image;
    PFN_vkDestroyImage destroy_image;
    PFN_vkGetImageMemoryRequirements get_img_req;
    PFN_vkGetMemoryFdPropertiesKHR get_fd_props;
    PFN_vkAllocateMemory alloc_mem;
    PFN_vkFreeMemory free_mem;
    PFN_vkBindImageMemory bind_img_mem;
    PFN_vkCreateImageView create_view;
    PFN_vkDestroyImageView destroy_view;
    PFN_vkCreateSampler create_sampler;
    PFN_vkDestroySampler destroy_sampler;
    PFN_vkCreateShaderModule create_shader;
    PFN_vkDestroyShaderModule destroy_shader;
    PFN_vkCreateDescriptorSetLayout create_dsl;
    PFN_vkDestroyDescriptorSetLayout destroy_dsl;
    PFN_vkCreateDescriptorPool create_dp;
    PFN_vkDestroyDescriptorPool destroy_dp;
    PFN_vkAllocateDescriptorSets alloc_ds;
    PFN_vkUpdateDescriptorSets update_ds;
    PFN_vkCreatePipelineLayout create_pl;
    PFN_vkDestroyPipelineLayout destroy_pl;
    PFN_vkCreateComputePipelines create_pipelines;
    PFN_vkDestroyPipeline destroy_pipeline;
    PFN_vkCreateCommandPool create_cp;
    PFN_vkDestroyCommandPool destroy_cp;
    PFN_vkAllocateCommandBuffers alloc_cb;
    PFN_vkResetCommandBuffer reset_cb;
    PFN_vkBeginCommandBuffer begin_cb;
    PFN_vkEndCommandBuffer end_cb;
    PFN_vkCmdPipelineBarrier cmd_barrier;
    PFN_vkCmdPipelineBarrier2 cmd_barrier2;
    PFN_vkCmdBindPipeline cmd_bind_pipe;
    PFN_vkCmdBindDescriptorSets cmd_bind_ds;
    PFN_vkCmdPushConstants cmd_push;
    PFN_vkCmdDispatch cmd_dispatch;
    PFN_vkCmdDispatchBase cmd_dispatch_base;
    PFN_vkCreateFence create_fence;
    PFN_vkDestroyFence destroy_fence;
    PFN_vkResetFences reset_fences;
    PFN_vkWaitForFences wait_fences;
    PFN_vkCreateSemaphore create_sem;
    PFN_vkDestroySemaphore destroy_sem;
    PFN_vkImportSemaphoreFdKHR import_sem_fd;
    PFN_vkQueueSubmit queue_submit;
    PFN_vkQueueSubmit2 queue_submit2;
    PFN_vkDeviceWaitIdle dev_wait_idle;

    VkSampler sampler;
    VkDescriptorSetLayout dsl;
    VkDescriptorPool dp;
    VkPipelineLayout pl;
    VkShaderModule shader;
    VkPipeline pipeline;
    VkCommandPool cp;
    VkCommandBuffer cbs[VK_DIRECT_RING];
    VkFence fences[VK_DIRECT_RING];
    VkSemaphore acquire_sems[VK_DIRECT_RING];
    int fence_submitted[VK_DIRECT_RING];
    uint32_t ring_idx;
    uint32_t last_slot;

    DmabufCacheEntry src_cache[VK_DIRECT_DMABUF_CACHE];
    uint32_t src_lru;
    DstCacheEntry dst_cache[VK_DIRECT_DST_CACHE];
    uint32_t dst_count;

    unsigned out_w, out_h, coded_w;
} DirectVkCompute;

typedef struct {
    AVBufferRef *vk_dev;
    AVBufferRef *drm_dev;
    AVBufferRef *drm_frames;
    AVBufferRef *vk_in_frames;
    AVBufferRef *enc_frames;
    AVCodecContext *codec;
    AVFilterGraph *graph;
    AVFilterContext *src_ctx;
    AVFilterContext *sink_ctx;
    AVPacket *packet;
    AVFrame *drm_frame;
    AVFrame *vk_in_frame;
    AVFrame *vk_frame;
    AVFrame *cached;
    DirectVkCompute dc;
    int use_direct;
    unsigned dst_w, dst_h, pad, rotation;
    int codec_id, fps, p010;
    int graph_w, graph_h;
    uint32_t graph_drm;
    int64_t pts, last_packet_pts;
} PicoVkVideo;

#define CHECK_AV(x) do { int rc = (x); if (rc < 0) { snprintf(error, 256, "%s: %s", #x, av_err2str(rc)); goto fail; } } while (0)
#define REQUIRE(x) do { if (!(x)) { snprintf(error, 256, "failed: %s", #x); goto fail; } } while (0)

static const uint32_t kXR24 = ('X') | ('R' << 8) | ('2' << 16) | ('4' << 24);
static const uint32_t kAR24 = ('A') | ('R' << 8) | ('2' << 16) | ('4' << 24);
static const uint32_t kXB24 = ('X') | ('B' << 8) | ('2' << 16) | ('4' << 24);
static const uint32_t kAB24 = ('A') | ('B' << 8) | ('2' << 16) | ('4' << 24);

static enum AVPixelFormat drm_to_sw_pixfmt(uint32_t drm) {
    if (drm == kXR24) return AV_PIX_FMT_BGR0;
    if (drm == kAR24) return AV_PIX_FMT_BGRA;
    if (drm == kXB24) return AV_PIX_FMT_RGB0;
    if (drm == kAB24) return AV_PIX_FMT_RGBA;
    return AV_PIX_FMT_NONE;
}

static VkFormat drm_to_vk_format(uint32_t drm, uint32_t *swap_rb) {
    if (drm == kXR24 || drm == kAR24) {
        *swap_rb = 0;
        return VK_FORMAT_B8G8R8A8_UNORM;
    }
    if (drm == kXB24 || drm == kAB24) {
        *swap_rb = 0;
        return VK_FORMAT_R8G8B8A8_UNORM;
    }
    return VK_FORMAT_UNDEFINED;
}

static int find_mem_type(const VkPhysicalDeviceMemoryProperties *mp, uint32_t bits, VkMemoryPropertyFlags req) {
    for (uint32_t i = 0; i < mp->memoryTypeCount && i < 32; i++) {
        if ((bits & (1u << i)) && (mp->memoryTypes[i].propertyFlags & req) == req) {
            return (int)i;
        }
    }
    return -1;
}

static void lock_vk_queue(AVHWDeviceContext *hwdev, uint32_t qf, uint32_t idx) {
    AVVulkanDeviceContext *vkctx = hwdev->hwctx;
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wdeprecated-declarations"
    if (vkctx->lock_queue) vkctx->lock_queue(hwdev, qf, idx);
#pragma GCC diagnostic pop
}

static void unlock_vk_queue(AVHWDeviceContext *hwdev, uint32_t qf, uint32_t idx) {
    AVVulkanDeviceContext *vkctx = hwdev->hwctx;
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wdeprecated-declarations"
    if (vkctx->unlock_queue) vkctx->unlock_queue(hwdev, qf, idx);
#pragma GCC diagnostic pop
}

static void destroy_direct_compute(DirectVkCompute *dc) {
    if (!dc || !dc->dev) return;
    if (dc->dev_wait_idle) dc->dev_wait_idle(dc->dev);
    for (int i = 0; i < VK_DIRECT_DMABUF_CACHE; i++) {
        DmabufCacheEntry *e = &dc->src_cache[i];
        if (e->view && dc->destroy_view) dc->destroy_view(dc->dev, e->view, NULL);
        if (e->image && dc->destroy_image) dc->destroy_image(dc->dev, e->image, NULL);
        if (e->mem && dc->free_mem) dc->free_mem(dc->dev, e->mem, NULL);
        memset(e, 0, sizeof(*e));
    }
    for (uint32_t i = 0; i < dc->dst_count; i++) {
        DstCacheEntry *d = &dc->dst_cache[i];
        if (d->view_y && dc->destroy_view) dc->destroy_view(dc->dev, d->view_y, NULL);
        if (d->view_uv && dc->destroy_view) dc->destroy_view(dc->dev, d->view_uv, NULL);
    }
    dc->dst_count = 0;
    for (int i = 0; i < VK_DIRECT_RING; i++) {
        if (dc->fences[i] && dc->destroy_fence) dc->destroy_fence(dc->dev, dc->fences[i], NULL);
        if (dc->acquire_sems[i] && dc->destroy_sem) dc->destroy_sem(dc->dev, dc->acquire_sems[i], NULL);
    }
    if (dc->cp && dc->destroy_cp) dc->destroy_cp(dc->dev, dc->cp, NULL);
    if (dc->dp && dc->destroy_dp) dc->destroy_dp(dc->dev, dc->dp, NULL);
    if (dc->pipeline && dc->destroy_pipeline) dc->destroy_pipeline(dc->dev, dc->pipeline, NULL);
    if (dc->shader && dc->destroy_shader) dc->destroy_shader(dc->dev, dc->shader, NULL);
    if (dc->pl && dc->destroy_pl) dc->destroy_pl(dc->dev, dc->pl, NULL);
    if (dc->dsl && dc->destroy_dsl) dc->destroy_dsl(dc->dev, dc->dsl, NULL);
    if (dc->sampler && dc->destroy_sampler) dc->destroy_sampler(dc->dev, dc->sampler, NULL);
    memset(dc, 0, sizeof(*dc));
}

int pico_vkvideo_using_direct_compute(const PicoVkVideo *s) {
    return (s && s->use_direct && s->dc.ready) ? 1 : 0;
}

int pico_vkvideo_wait_compute(PicoVkVideo *s, uint32_t ring_slot) {
    if (!s || !s->use_direct || !s->dc.ready) return 0;
    if (ring_slot >= VK_DIRECT_RING) return -1;
    DirectVkCompute *dc = &s->dc;
    if (!dc->fence_submitted[ring_slot]) return 0;
    if (dc->wait_fences(dc->dev, 1, &dc->fences[ring_slot], VK_TRUE, UINT64_MAX) != VK_SUCCESS) {
        return -1;
    }
    dc->fence_submitted[ring_slot] = 0;
    return 1;
}

uint32_t pico_vkvideo_last_slot(const PicoVkVideo *s) {
    return (s && s->use_direct && s->dc.ready) ? s->dc.last_slot : 0u;
}

void pico_vkvideo_close(PicoVkVideo *s) {
    if (!s) return;
    destroy_direct_compute(&s->dc);
    av_packet_free(&s->packet);
    av_frame_free(&s->cached);
    av_frame_free(&s->vk_frame);
    av_frame_free(&s->vk_in_frame);
    av_frame_free(&s->drm_frame);
    avfilter_graph_free(&s->graph);
    avcodec_free_context(&s->codec);
    av_buffer_unref(&s->enc_frames);
    av_buffer_unref(&s->vk_in_frames);
    av_buffer_unref(&s->drm_frames);
    av_buffer_unref(&s->drm_dev);
    av_buffer_unref(&s->vk_dev);
    free(s);
}

static int open_codec(PicoVkVideo *s, AVBufferRef *hw_frames, int w, int h, int kbps, char *error) {
    REQUIRE(hw_frames);
    const char *enc_name = s->codec_id == 3 ? "av1_vulkan" : (s->codec_id == 2 ? "hevc_vulkan" : "h264_vulkan");
    const AVCodec *enc = avcodec_find_encoder_by_name(enc_name);
    REQUIRE(enc);
    AVCodecContext *c = s->codec = avcodec_alloc_context3(enc);
    REQUIRE(c);
    c->hw_frames_ctx = av_buffer_ref(hw_frames);
    c->width = w;
    c->height = h;
    c->pix_fmt = AV_PIX_FMT_VULKAN;
    c->time_base = (AVRational){1, s->fps};
    c->framerate = (AVRational){s->fps, 1};
    c->bit_rate = c->rc_max_rate = (int64_t)kbps * 1000;
    c->rc_buffer_size = FFMAX(1000000LL, c->bit_rate * 2 / s->fps);
    c->gop_size = s->fps * 2;
    c->max_b_frames = 0;
    c->refs = 1;
#ifndef PICO_DEFAULT_VKVIDEO_TUNE
#define PICO_DEFAULT_VKVIDEO_TUNE "ll"
#endif
#ifndef PICO_DEFAULT_VKVIDEO_ASYNC_DEPTH
#define PICO_DEFAULT_VKVIDEO_ASYNC_DEPTH 1
#endif
    if (av_opt_find(c->priv_data, "tune", NULL, 0, 0)) {
        const char *tune = getenv("PICO_VKVIDEO_TUNE");
        if (!tune || (strcmp(tune, "ull") != 0 && strcmp(tune, "ll") != 0 &&
                      strcmp(tune, "hq") != 0 && strcmp(tune, "default") != 0)) {
            tune = PICO_DEFAULT_VKVIDEO_TUNE;
        }
        av_opt_set(c->priv_data, "tune", tune, 0);
    }
    if (av_opt_find(c->priv_data, "rc_mode", NULL, 0, 0))
        av_opt_set(c->priv_data, "rc_mode", "cbr", 0);
    if (av_opt_find(c->priv_data, "async_depth", NULL, 0, 0)) {
        const char *ad = getenv("PICO_VKVIDEO_ASYNC_DEPTH");
        int depth = ad ? atoi(ad) : PICO_DEFAULT_VKVIDEO_ASYNC_DEPTH;
        if (depth < 1) depth = 1;
        if (depth > 4) depth = 4;
        av_opt_set_int(c->priv_data, "async_depth", depth, 0);
    }
    if (s->p010 && av_opt_find(c->priv_data, "profile", NULL, 0, 0))
        av_opt_set(c->priv_data, "profile", "main10", 0);
    CHECK_AV(avcodec_open2(c, enc, NULL));
    return 0;
fail:
    avcodec_free_context(&s->codec);
    return -1;
}

#include "native_vulkan_video/direct_compute.inc"
#include "native_vulkan_video/ffmpeg_fallback.inc"
