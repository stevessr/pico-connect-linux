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
} DmabufCacheEntry;

typedef struct {
    VkImage img0;
    VkImage img1;
    VkImageView view_y;
    VkImageView view_uv;
    VkDescriptorSet desc_set;
} DstCacheEntry;

typedef struct {
    uint32_t dst_w;
    uint32_t dst_h;
    uint32_t padded_w;
    uint32_t padded_h;
    uint32_t rotation;
    uint32_t swap_rb;
    uint32_t limited;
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
    if (av_opt_find(c->priv_data, "tune", NULL, 0, 0))
        av_opt_set(c->priv_data, "tune", "ull", 0);
    if (av_opt_find(c->priv_data, "rc_mode", NULL, 0, 0))
        av_opt_set(c->priv_data, "rc_mode", "cbr", 0);
    if (av_opt_find(c->priv_data, "async_depth", NULL, 0, 0))
        av_opt_set_int(c->priv_data, "async_depth", 1, 0);
    if (s->p010 && av_opt_find(c->priv_data, "profile", NULL, 0, 0))
        av_opt_set(c->priv_data, "profile", "main10", 0);
    CHECK_AV(avcodec_open2(c, enc, NULL));
    return 0;
fail:
    avcodec_free_context(&s->codec);
    return -1;
}

#ifdef PICO_HAS_VKVIDEO_DIRECT_SPV
static int init_direct_compute(PicoVkVideo *s, int kbps, char *error) {
    DirectVkCompute *dc = &s->dc;
    memset(dc, 0, sizeof(*dc));
    if (!s->vk_dev || !s->vk_dev->data) return -1;
    AVHWDeviceContext *hwdev = (AVHWDeviceContext *)s->vk_dev->data;
    AVVulkanDeviceContext *vkctx = hwdev->hwctx;
    if (!vkctx || !vkctx->get_proc_addr || !vkctx->inst || !vkctx->phys_dev || !vkctx->act_dev) {
        return -1;
    }

    int qf_idx = -1;
    for (int i = 0; i < vkctx->nb_qf; i++) {
        if ((vkctx->qf[i].flags & VK_QUEUE_COMPUTE_BIT) && vkctx->qf[i].num > 0) {
            qf_idx = vkctx->qf[i].idx;
            break;
        }
    }
    if (qf_idx < 0) {
        snprintf(error, 256, "no Vulkan compute queue family in AVVulkanDeviceContext");
        return -1;
    }

    dc->inst = vkctx->inst;
    dc->phys = vkctx->phys_dev;
    dc->dev = vkctx->act_dev;
    dc->queue_family = (uint32_t)qf_idx;

    PFN_vkGetInstanceProcAddr gipa = vkctx->get_proc_addr;
    dc->get_dev_proc = (PFN_vkGetDeviceProcAddr)gipa(dc->inst, "vkGetDeviceProcAddr");
    dc->get_mem_props = (PFN_vkGetPhysicalDeviceMemoryProperties)gipa(dc->inst, "vkGetPhysicalDeviceMemoryProperties");
    if (!dc->get_dev_proc || !dc->get_mem_props) return -1;
    dc->get_mem_props(dc->phys, &dc->mem_props);

#define DLOAD(field, sym) do { \
    dc->field = (typeof(dc->field))dc->get_dev_proc(dc->dev, sym); \
    if (!dc->field) { snprintf(error, 256, "missing Vulkan fn %s", sym); goto fail; } \
} while (0)
    DLOAD(get_queue, "vkGetDeviceQueue");
    DLOAD(create_image, "vkCreateImage");
    DLOAD(destroy_image, "vkDestroyImage");
    DLOAD(get_img_req, "vkGetImageMemoryRequirements");
    DLOAD(get_fd_props, "vkGetMemoryFdPropertiesKHR");
    DLOAD(alloc_mem, "vkAllocateMemory");
    DLOAD(free_mem, "vkFreeMemory");
    DLOAD(bind_img_mem, "vkBindImageMemory");
    DLOAD(create_view, "vkCreateImageView");
    DLOAD(destroy_view, "vkDestroyImageView");
    DLOAD(create_sampler, "vkCreateSampler");
    DLOAD(destroy_sampler, "vkDestroySampler");
    DLOAD(create_shader, "vkCreateShaderModule");
    DLOAD(destroy_shader, "vkDestroyShaderModule");
    DLOAD(create_dsl, "vkCreateDescriptorSetLayout");
    DLOAD(destroy_dsl, "vkDestroyDescriptorSetLayout");
    DLOAD(create_dp, "vkCreateDescriptorPool");
    DLOAD(destroy_dp, "vkDestroyDescriptorPool");
    DLOAD(alloc_ds, "vkAllocateDescriptorSets");
    DLOAD(update_ds, "vkUpdateDescriptorSets");
    DLOAD(create_pl, "vkCreatePipelineLayout");
    DLOAD(destroy_pl, "vkDestroyPipelineLayout");
    DLOAD(create_pipelines, "vkCreateComputePipelines");
    DLOAD(destroy_pipeline, "vkDestroyPipeline");
    DLOAD(create_cp, "vkCreateCommandPool");
    DLOAD(destroy_cp, "vkDestroyCommandPool");
    DLOAD(alloc_cb, "vkAllocateCommandBuffers");
    DLOAD(reset_cb, "vkResetCommandBuffer");
    DLOAD(begin_cb, "vkBeginCommandBuffer");
    DLOAD(end_cb, "vkEndCommandBuffer");
    DLOAD(cmd_barrier, "vkCmdPipelineBarrier");
    DLOAD(cmd_bind_pipe, "vkCmdBindPipeline");
    DLOAD(cmd_bind_ds, "vkCmdBindDescriptorSets");
    DLOAD(cmd_push, "vkCmdPushConstants");
    DLOAD(cmd_dispatch, "vkCmdDispatch");
    DLOAD(create_fence, "vkCreateFence");
    DLOAD(destroy_fence, "vkDestroyFence");
    DLOAD(reset_fences, "vkResetFences");
    DLOAD(wait_fences, "vkWaitForFences");
    DLOAD(create_sem, "vkCreateSemaphore");
    DLOAD(destroy_sem, "vkDestroySemaphore");
    DLOAD(queue_submit, "vkQueueSubmit");
    DLOAD(dev_wait_idle, "vkDeviceWaitIdle");
    dc->cmd_barrier2 = (PFN_vkCmdPipelineBarrier2)dc->get_dev_proc(dc->dev, "vkCmdPipelineBarrier2");
    dc->queue_submit2 = (PFN_vkQueueSubmit2)dc->get_dev_proc(dc->dev, "vkQueueSubmit2");
    dc->import_sem_fd = (PFN_vkImportSemaphoreFdKHR)dc->get_dev_proc(dc->dev, "vkImportSemaphoreFdKHR");
#undef DLOAD

    dc->get_queue(dc->dev, dc->queue_family, 0, &dc->queue);

    unsigned coded_w = s->dst_w + s->pad;
    unsigned out_w = (s->rotation == 1 || s->rotation == 3) ? s->dst_h : coded_w;
    unsigned out_h = (s->rotation == 1 || s->rotation == 3) ? coded_w : s->dst_h;
    dc->coded_w = coded_w;
    dc->out_w = out_w;
    dc->out_h = out_h;

    s->enc_frames = av_hwframe_ctx_alloc(s->vk_dev);
    if (!s->enc_frames) goto fail;
    AVHWFramesContext *fctx = (AVHWFramesContext *)s->enc_frames->data;
    AVVulkanFramesContext *vkfctx = fctx->hwctx;
    fctx->format = AV_PIX_FMT_VULKAN;
    fctx->sw_format = s->p010 ? AV_PIX_FMT_P010 : AV_PIX_FMT_NV12;
    fctx->width = (int)out_w;
    fctx->height = (int)out_h;
    fctx->initial_pool_size = 0;
    vkfctx->tiling = VK_IMAGE_TILING_OPTIMAL;
    vkfctx->usage = (VkImageUsageFlagBits)(
        VK_IMAGE_USAGE_VIDEO_ENCODE_SRC_BIT_KHR |
        VK_IMAGE_USAGE_STORAGE_BIT |
        VK_IMAGE_USAGE_SAMPLED_BIT |
        VK_IMAGE_USAGE_TRANSFER_DST_BIT);
    vkfctx->img_flags = VK_IMAGE_CREATE_MUTABLE_FORMAT_BIT | VK_IMAGE_CREATE_EXTENDED_USAGE_BIT;
    int rc = av_hwframe_ctx_init(s->enc_frames);
    if (rc < 0) {
        snprintf(error, 256, "av_hwframe_ctx_init(direct vk enc): %s", av_err2str(rc));
        goto fail;
    }

    if (open_codec(s, s->enc_frames, (int)out_w, (int)out_h, kbps, error) < 0) {
        goto fail;
    }

    VkSamplerCreateInfo sci = {
        .sType = VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO,
        .magFilter = VK_FILTER_LINEAR,
        .minFilter = VK_FILTER_LINEAR,
        .mipmapMode = VK_SAMPLER_MIPMAP_MODE_NEAREST,
        .addressModeU = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
        .addressModeV = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
        .addressModeW = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
        .maxLod = 1.0f,
    };
    if (dc->create_sampler(dc->dev, &sci, NULL, &dc->sampler) != VK_SUCCESS) goto fail;

    VkDescriptorSetLayoutBinding bindings[3] = {
        {.binding = 0, .descriptorType = VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, .descriptorCount = 1, .stageFlags = VK_SHADER_STAGE_COMPUTE_BIT},
        {.binding = 1, .descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, .descriptorCount = 1, .stageFlags = VK_SHADER_STAGE_COMPUTE_BIT},
        {.binding = 2, .descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, .descriptorCount = 1, .stageFlags = VK_SHADER_STAGE_COMPUTE_BIT},
    };
    VkDescriptorSetLayoutCreateInfo dsl_ci = {
        .sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO,
        .bindingCount = 3,
        .pBindings = bindings,
    };
    if (dc->create_dsl(dc->dev, &dsl_ci, NULL, &dc->dsl) != VK_SUCCESS) goto fail;

    VkPushConstantRange pcr = {
        .stageFlags = VK_SHADER_STAGE_COMPUTE_BIT,
        .offset = 0,
        .size = sizeof(DirectPushParams),
    };
    VkPipelineLayoutCreateInfo pl_ci = {
        .sType = VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO,
        .setLayoutCount = 1,
        .pSetLayouts = &dc->dsl,
        .pushConstantRangeCount = 1,
        .pPushConstantRanges = &pcr,
    };
    if (dc->create_pl(dc->dev, &pl_ci, NULL, &dc->pl) != VK_SUCCESS) goto fail;

    const uint32_t *code = s->p010 ? kBgToP010ImgSpv : kBgToNv12ImgSpv;
    size_t code_sz = s->p010 ? sizeof(kBgToP010ImgSpv) : sizeof(kBgToNv12ImgSpv);
    VkShaderModuleCreateInfo sm_ci = {
        .sType = VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO,
        .codeSize = code_sz,
        .pCode = code,
    };
    if (dc->create_shader(dc->dev, &sm_ci, NULL, &dc->shader) != VK_SUCCESS) goto fail;

    VkComputePipelineCreateInfo cp_ci = {
        .sType = VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO,
        .stage = {
            .sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
            .stage = VK_SHADER_STAGE_COMPUTE_BIT,
            .module = dc->shader,
            .pName = "main",
        },
        .layout = dc->pl,
    };
    if (dc->create_pipelines(dc->dev, VK_NULL_HANDLE, 1, &cp_ci, NULL, &dc->pipeline) != VK_SUCCESS) goto fail;

    VkDescriptorPoolSize psizes[2] = {
        {.type = VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, .descriptorCount = VK_DIRECT_DST_CACHE},
        {.type = VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, .descriptorCount = VK_DIRECT_DST_CACHE * 2},
    };
    VkDescriptorPoolCreateInfo dp_ci = {
        .sType = VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO,
        .maxSets = VK_DIRECT_DST_CACHE,
        .poolSizeCount = 2,
        .pPoolSizes = psizes,
    };
    if (dc->create_dp(dc->dev, &dp_ci, NULL, &dc->dp) != VK_SUCCESS) goto fail;

    VkCommandPoolCreateInfo cpl_ci = {
        .sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
        .flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT,
        .queueFamilyIndex = dc->queue_family,
    };
    if (dc->create_cp(dc->dev, &cpl_ci, NULL, &dc->cp) != VK_SUCCESS) goto fail;

    VkCommandBufferAllocateInfo cb_ai = {
        .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
        .commandPool = dc->cp,
        .level = VK_COMMAND_BUFFER_LEVEL_PRIMARY,
        .commandBufferCount = VK_DIRECT_RING,
    };
    if (dc->alloc_cb(dc->dev, &cb_ai, dc->cbs) != VK_SUCCESS) goto fail;

    VkFenceCreateInfo f_ci = {.sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO};
    VkSemaphoreCreateInfo s_ci = {.sType = VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO};
    for (int i = 0; i < VK_DIRECT_RING; i++) {
        if (dc->create_fence(dc->dev, &f_ci, NULL, &dc->fences[i]) != VK_SUCCESS) goto fail;
        if (dc->import_sem_fd) {
            if (dc->create_sem(dc->dev, &s_ci, NULL, &dc->acquire_sems[i]) != VK_SUCCESS) {
                dc->acquire_sems[i] = VK_NULL_HANDLE;
            }
        }
    }

    dc->ready = 1;
    s->use_direct = 1;
    return 0;
fail:
    avcodec_free_context(&s->codec);
    av_buffer_unref(&s->enc_frames);
    destroy_direct_compute(dc);
    dc->failed = 1;
    return -1;
}

static DmabufCacheEntry *get_or_import_dmabuf(DirectVkCompute *dc, unsigned num_planes,
                                              const int fds[4], const unsigned strides[4],
                                              const unsigned offsets[4], unsigned src_w, unsigned src_h,
                                              uint32_t drm_fourcc, uint64_t modifier,
                                              uint32_t *swap_rb, char *error) {
    VkFormat fmt = drm_to_vk_format(drm_fourcc, swap_rb);
    if (fmt == VK_FORMAT_UNDEFINED || num_planes == 0 || num_planes > 4) {
        snprintf(error, 256, "unsupported DMA-BUF format/planes for direct Vulkan compute");
        return NULL;
    }
    struct stat st0 = {0};
    if (fds[0] < 0 || fstat(fds[0], &st0) != 0) {
        snprintf(error, 256, "fstat failed on DMA-BUF fd");
        return NULL;
    }
    for (int i = 0; i < VK_DIRECT_DMABUF_CACHE; i++) {
        DmabufCacheEntry *e = &dc->src_cache[i];
        if (e->image && e->dev == (uint64_t)st0.st_dev && e->ino == (uint64_t)st0.st_ino &&
            e->w == src_w && e->h == src_h && e->fourcc == drm_fourcc &&
            e->modifier == modifier && e->num_planes == num_planes) {
            return e;
        }
    }

    // Evict LRU slot (wait ring fences first to ensure no in-flight reference).
    DmabufCacheEntry *e = &dc->src_cache[dc->src_lru++ % VK_DIRECT_DMABUF_CACHE];
    for (int i = 0; i < VK_DIRECT_RING; i++) {
        if (dc->fence_submitted[i]) {
            dc->wait_fences(dc->dev, 1, &dc->fences[i], VK_TRUE, UINT64_MAX);
            dc->fence_submitted[i] = 0;
        }
    }
    if (e->view) dc->destroy_view(dc->dev, e->view, NULL);
    if (e->image) dc->destroy_image(dc->dev, e->image, NULL);
    if (e->mem) dc->free_mem(dc->dev, e->mem, NULL);
    memset(e, 0, sizeof(*e));

    VkSubresourceLayout layouts[4] = {0};
    for (unsigned p = 0; p < num_planes; p++) {
        if (fds[p] < 0) {
            snprintf(error, 256, "invalid plane fd %u", p);
            return NULL;
        }
        if (p > 0) {
            struct stat stp = {0};
            if (fstat(fds[p], &stp) != 0 || stp.st_dev != st0.st_dev || stp.st_ino != st0.st_ino) {
                snprintf(error, 256, "disjoint multi-object DMA-BUF unsupported in direct compute");
                return NULL;
            }
        }
        layouts[p].offset = offsets[p];
        layouts[p].rowPitch = strides[p];
    }

    int dup_fd = fcntl(fds[0], F_DUPFD_CLOEXEC, 0);
    if (dup_fd < 0) {
        snprintf(error, 256, "fcntl(F_DUPFD_CLOEXEC) failed");
        return NULL;
    }

    VkImageDrmFormatModifierExplicitCreateInfoEXT mod_ci = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_EXPLICIT_CREATE_INFO_EXT,
        .drmFormatModifier = modifier,
        .drmFormatModifierPlaneCount = num_planes,
        .pPlaneLayouts = layouts,
    };
    VkExternalMemoryImageCreateInfo ext_ci = {
        .sType = VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO,
        .pNext = &mod_ci,
        .handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
    };
    VkImageCreateInfo ici = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
        .pNext = &ext_ci,
        .imageType = VK_IMAGE_TYPE_2D,
        .format = fmt,
        .extent = {src_w, src_h, 1},
        .mipLevels = 1,
        .arrayLayers = 1,
        .samples = VK_SAMPLE_COUNT_1_BIT,
        .tiling = VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT,
        .usage = VK_IMAGE_USAGE_SAMPLED_BIT,
        .sharingMode = VK_SHARING_MODE_EXCLUSIVE,
        .initialLayout = VK_IMAGE_LAYOUT_UNDEFINED,
    };
    if (dc->create_image(dc->dev, &ici, NULL, &e->image) != VK_SUCCESS) {
        close(dup_fd);
        snprintf(error, 256, "vkCreateImage(DMABUF) failed");
        return NULL;
    }
    VkMemoryRequirements req = {0};
    dc->get_img_req(dc->dev, e->image, &req);
    VkMemoryFdPropertiesKHR fd_props = {.sType = VK_STRUCTURE_TYPE_MEMORY_FD_PROPERTIES_KHR};
    if (dc->get_fd_props(dc->dev, VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT, dup_fd, &fd_props) != VK_SUCCESS) {
        close(dup_fd);
        dc->destroy_image(dc->dev, e->image, NULL);
        e->image = VK_NULL_HANDLE;
        snprintf(error, 256, "vkGetMemoryFdPropertiesKHR failed");
        return NULL;
    }
    uint32_t bits = req.memoryTypeBits & fd_props.memoryTypeBits;
    int mt = find_mem_type(&dc->mem_props, bits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
    if (mt < 0) mt = find_mem_type(&dc->mem_props, bits, 0);
    if (mt < 0) {
        close(dup_fd);
        dc->destroy_image(dc->dev, e->image, NULL);
        e->image = VK_NULL_HANDLE;
        snprintf(error, 256, "no compatible memory type for DMA-BUF");
        return NULL;
    }
    VkImportMemoryFdInfoKHR imp = {
        .sType = VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR,
        .handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
        .fd = dup_fd,
    };
    VkMemoryDedicatedAllocateInfo ded = {
        .sType = VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO,
        .pNext = &imp,
        .image = e->image,
    };
    VkMemoryAllocateInfo mai = {
        .sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
        .pNext = &ded,
        .allocationSize = req.size,
        .memoryTypeIndex = (uint32_t)mt,
    };
    if (dc->alloc_mem(dc->dev, &mai, NULL, &e->mem) != VK_SUCCESS) {
        close(dup_fd);
        dc->destroy_image(dc->dev, e->image, NULL);
        e->image = VK_NULL_HANDLE;
        snprintf(error, 256, "vkAllocateMemory(DMABUF) failed");
        return NULL;
    }
    // Vulkan now owns dup_fd.
    if (dc->bind_img_mem(dc->dev, e->image, e->mem, 0) != VK_SUCCESS) {
        dc->free_mem(dc->dev, e->mem, NULL);
        dc->destroy_image(dc->dev, e->image, NULL);
        e->image = VK_NULL_HANDLE;
        e->mem = VK_NULL_HANDLE;
        snprintf(error, 256, "vkBindImageMemory(DMABUF) failed");
        return NULL;
    }
    VkImageViewCreateInfo iv_ci = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO,
        .image = e->image,
        .viewType = VK_IMAGE_VIEW_TYPE_2D,
        .format = fmt,
        .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
    };
    if (dc->create_view(dc->dev, &iv_ci, NULL, &e->view) != VK_SUCCESS) {
        dc->free_mem(dc->dev, e->mem, NULL);
        dc->destroy_image(dc->dev, e->image, NULL);
        e->image = VK_NULL_HANDLE;
        e->mem = VK_NULL_HANDLE;
        snprintf(error, 256, "vkCreateImageView(DMABUF) failed");
        return NULL;
    }
    e->dev = (uint64_t)st0.st_dev;
    e->ino = (uint64_t)st0.st_ino;
    e->w = src_w;
    e->h = src_h;
    e->fourcc = drm_fourcc;
    e->modifier = modifier;
    e->num_planes = num_planes;
    e->layout = VK_IMAGE_LAYOUT_UNDEFINED;
    return e;
}

static DstCacheEntry *get_or_create_dst_entry(DirectVkCompute *dc, const AVVkFrame *vkf, int p010, char *error) {
    for (uint32_t i = 0; i < dc->dst_count; i++) {
        if (dc->dst_cache[i].img0 == vkf->img[0] && dc->dst_cache[i].img1 == vkf->img[1]) {
            return &dc->dst_cache[i];
        }
    }
    if (dc->dst_count >= VK_DIRECT_DST_CACHE) {
        snprintf(error, 256, "direct Vulkan dst view cache full");
        return NULL;
    }
    DstCacheEntry *d = &dc->dst_cache[dc->dst_count];
    memset(d, 0, sizeof(*d));
    int multiplane = (vkf->img[1] == VK_NULL_HANDLE);
    VkImageViewCreateInfo vy = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO,
        .image = vkf->img[0],
        .viewType = VK_IMAGE_VIEW_TYPE_2D,
        .format = p010 ? VK_FORMAT_R16_UNORM : VK_FORMAT_R8_UNORM,
        .subresourceRange = {multiplane ? VK_IMAGE_ASPECT_PLANE_0_BIT : VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
    };
    VkImageViewCreateInfo vuv = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO,
        .image = multiplane ? vkf->img[0] : vkf->img[1],
        .viewType = VK_IMAGE_VIEW_TYPE_2D,
        .format = p010 ? VK_FORMAT_R16G16_UNORM : VK_FORMAT_R8G8_UNORM,
        .subresourceRange = {multiplane ? VK_IMAGE_ASPECT_PLANE_1_BIT : VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
    };
    if (dc->create_view(dc->dev, &vy, NULL, &d->view_y) != VK_SUCCESS ||
        dc->create_view(dc->dev, &vuv, NULL, &d->view_uv) != VK_SUCCESS) {
        if (d->view_y) dc->destroy_view(dc->dev, d->view_y, NULL);
        if (d->view_uv) dc->destroy_view(dc->dev, d->view_uv, NULL);
        snprintf(error, 256, "vkCreateImageView(NV12/P010 dst) failed");
        return NULL;
    }
    VkDescriptorSetAllocateInfo ds_ai = {
        .sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO,
        .descriptorPool = dc->dp,
        .descriptorSetCount = 1,
        .pSetLayouts = &dc->dsl,
    };
    if (dc->alloc_ds(dc->dev, &ds_ai, &d->desc_set) != VK_SUCCESS) {
        dc->destroy_view(dc->dev, d->view_y, NULL);
        dc->destroy_view(dc->dev, d->view_uv, NULL);
        snprintf(error, 256, "vkAllocateDescriptorSets failed");
        return NULL;
    }
    VkDescriptorImageInfo yi = {.imageView = d->view_y, .imageLayout = VK_IMAGE_LAYOUT_GENERAL};
    VkDescriptorImageInfo uvi = {.imageView = d->view_uv, .imageLayout = VK_IMAGE_LAYOUT_GENERAL};
    VkWriteDescriptorSet writes[2] = {
        {.sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, .dstSet = d->desc_set, .dstBinding = 1, .descriptorCount = 1, .descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, .pImageInfo = &yi},
        {.sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, .dstSet = d->desc_set, .dstBinding = 2, .descriptorCount = 1, .descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, .pImageInfo = &uvi},
    };
    dc->update_ds(dc->dev, 2, writes, 0, NULL);
    d->img0 = vkf->img[0];
    d->img1 = vkf->img[1];
    dc->dst_count++;
    return d;
}

static int encode_direct_dmabuf(PicoVkVideo *s, unsigned num_planes,
                                const int fds[4], const unsigned strides[4],
                                const unsigned offsets[4], unsigned src_w, unsigned src_h,
                                uint32_t drm_fourcc, uint64_t modifier, int idr,
                                const uint8_t **data, int64_t *pts, char *error) {
    DirectVkCompute *dc = &s->dc;
    uint32_t swap_rb = 0;
    DmabufCacheEntry *src = get_or_import_dmabuf(
        dc, num_planes, fds, strides, offsets, src_w, src_h, drm_fourcc, modifier, &swap_rb, error);
    if (!src) return -1;

    av_frame_unref(s->vk_frame);
    CHECK_AV(av_hwframe_get_buffer(s->enc_frames, s->vk_frame, 0));
    AVVkFrame *vkf = (AVVkFrame *)s->vk_frame->data[0];
    AVHWFramesContext *fctx = (AVHWFramesContext *)s->enc_frames->data;
    AVVulkanFramesContext *vkfctx = fctx->hwctx;
    AVHWDeviceContext *hwdev = (AVHWDeviceContext *)s->vk_dev->data;
    int multiplane = (vkf->img[1] == VK_NULL_HANDLE);

    DstCacheEntry *dst = get_or_create_dst_entry(dc, vkf, s->p010, error);
    if (!dst) goto fail;

    uint32_t slot = dc->ring_idx++ % VK_DIRECT_RING;
    if (dc->fence_submitted[slot]) {
        dc->wait_fences(dc->dev, 1, &dc->fences[slot], VK_TRUE, UINT64_MAX);
        dc->fence_submitted[slot] = 0;
    }
    dc->reset_fences(dc->dev, 1, &dc->fences[slot]);

    // Update binding 0 with the current DMA-BUF source image view.
    VkDescriptorImageInfo si = {
        .sampler = dc->sampler,
        .imageView = src->view,
        .imageLayout = VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
    };
    VkWriteDescriptorSet w0 = {
        .sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET,
        .dstSet = dst->desc_set,
        .dstBinding = 0,
        .descriptorCount = 1,
        .descriptorType = VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
        .pImageInfo = &si,
    };
    dc->update_ds(dc->dev, 1, &w0, 0, NULL);

    // Optional GPU-only DMA-BUF implicit write fence import via sync_file.
    int wait_acq = 0;
    if (dc->acquire_sems[slot] && dc->import_sem_fd) {
        struct pico_dma_buf_export_sync_file ex = {.flags = PICO_DMA_BUF_SYNC_READ, .fd = -1};
        if (ioctl(fds[0], PICO_DMA_BUF_IOCTL_EXPORT_SYNC_FILE, &ex) == 0 && ex.fd >= 0) {
            VkImportSemaphoreFdInfoKHR imp = {
                .sType = VK_STRUCTURE_TYPE_IMPORT_SEMAPHORE_FD_INFO_KHR,
                .semaphore = dc->acquire_sems[slot],
                .flags = VK_SEMAPHORE_IMPORT_TEMPORARY_BIT,
                .handleType = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT,
                .fd = ex.fd,
            };
            if (dc->import_sem_fd(dc->dev, &imp) == VK_SUCCESS) {
                wait_acq = 1;
            } else {
                close(ex.fd);
            }
        }
    }

    VkCommandBuffer cb = dc->cbs[slot];
    dc->reset_cb(cb, 0);
    VkCommandBufferBeginInfo bi = {
        .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
        .flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
    };
    if (dc->begin_cb(cb, &bi) != VK_SUCCESS) {
        snprintf(error, 256, "vkBeginCommandBuffer failed");
        goto fail;
    }

    if (vkfctx->lock_frame) vkfctx->lock_frame(fctx, vkf);
    uint64_t wait_sem_val[2] = {vkf->sem_value[0], multiplane ? 0 : vkf->sem_value[1]};
    uint64_t sig_sem_val[2] = {vkf->sem_value[0] + 1, multiplane ? 0 : (vkf->sem_value[1] + 1)};

    VkImageMemoryBarrier barriers[3] = {0};
    uint32_t nb = 0;
    barriers[nb++] = (VkImageMemoryBarrier){
        .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
        .srcAccessMask = 0,
        .dstAccessMask = VK_ACCESS_SHADER_READ_BIT,
        .oldLayout = src->layout,
        .newLayout = VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
        .srcQueueFamilyIndex = VK_QUEUE_FAMILY_FOREIGN_EXT,
        .dstQueueFamilyIndex = dc->queue_family,
        .image = src->image,
        .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
    };
    barriers[nb++] = (VkImageMemoryBarrier){
        .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
        .srcAccessMask = 0,
        .dstAccessMask = VK_ACCESS_SHADER_WRITE_BIT,
        .oldLayout = vkf->layout[0],
        .newLayout = VK_IMAGE_LAYOUT_GENERAL,
        .srcQueueFamilyIndex = vkf->queue_family[0],
        .dstQueueFamilyIndex = dc->queue_family,
        .image = vkf->img[0],
        .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
    };
    if (!multiplane) {
        barriers[nb++] = (VkImageMemoryBarrier){
            .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
            .srcAccessMask = 0,
            .dstAccessMask = VK_ACCESS_SHADER_WRITE_BIT,
            .oldLayout = vkf->layout[1],
            .newLayout = VK_IMAGE_LAYOUT_GENERAL,
            .srcQueueFamilyIndex = vkf->queue_family[1],
            .dstQueueFamilyIndex = dc->queue_family,
            .image = vkf->img[1],
            .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
        };
    }
    dc->cmd_barrier(cb, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                    0, 0, NULL, 0, NULL, nb, barriers);

    dc->cmd_bind_pipe(cb, VK_PIPELINE_BIND_POINT_COMPUTE, dc->pipeline);
    dc->cmd_bind_ds(cb, VK_PIPELINE_BIND_POINT_COMPUTE, dc->pl, 0, 1, &dst->desc_set, 0, NULL);
    DirectPushParams push = {
        .dst_w = (s->rotation == 1 || s->rotation == 3) ? s->dst_h : s->dst_w,
        .dst_h = (s->rotation == 1 || s->rotation == 3) ? s->dst_w : s->dst_h,
        .padded_w = dc->out_w,
        .padded_h = dc->out_h,
        .rotation = s->rotation,
        .swap_rb = swap_rb,
        .limited = 1u,
    };
    dc->cmd_push(cb, dc->pl, VK_SHADER_STAGE_COMPUTE_BIT, 0, sizeof(push), &push);
    uint32_t gx = (dc->out_w + 15u) / 16u;
    uint32_t gy = (dc->out_h + 15u) / 16u;
    dc->cmd_dispatch(cb, gx, gy, 1);

    VkImageMemoryBarrier rel = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
        .srcAccessMask = VK_ACCESS_SHADER_READ_BIT,
        .dstAccessMask = 0,
        .oldLayout = VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
        .newLayout = VK_IMAGE_LAYOUT_GENERAL,
        .srcQueueFamilyIndex = dc->queue_family,
        .dstQueueFamilyIndex = VK_QUEUE_FAMILY_FOREIGN_EXT,
        .image = src->image,
        .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
    };
    dc->cmd_barrier(cb, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT,
                    0, 0, NULL, 0, NULL, 1, &rel);
    src->layout = VK_IMAGE_LAYOUT_GENERAL;

    if (dc->end_cb(cb) != VK_SUCCESS) {
        if (vkfctx->unlock_frame) vkfctx->unlock_frame(fctx, vkf);
        snprintf(error, 256, "vkEndCommandBuffer failed");
        goto fail;
    }

    VkSemaphore wait_sems[3] = {0};
    VkPipelineStageFlags wait_stages[3] = {0};
    uint64_t wait_vals[3] = {0};
    uint32_t nwait = 0;
    if (vkf->sem[0]) {
        wait_sems[nwait] = vkf->sem[0];
        wait_stages[nwait] = VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT;
        wait_vals[nwait] = wait_sem_val[0];
        nwait++;
    }
    if (!multiplane && vkf->sem[1]) {
        wait_sems[nwait] = vkf->sem[1];
        wait_stages[nwait] = VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT;
        wait_vals[nwait] = wait_sem_val[1];
        nwait++;
    }
    if (wait_acq) {
        wait_sems[nwait] = dc->acquire_sems[slot];
        wait_stages[nwait] = VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT;
        wait_vals[nwait] = 0;
        nwait++;
    }

    VkSemaphore sig_sems[2] = {vkf->sem[0], multiplane ? VK_NULL_HANDLE : vkf->sem[1]};
    uint32_t nsig = multiplane ? 1u : 2u;
    VkTimelineSemaphoreSubmitInfo tl_info = {
        .sType = VK_STRUCTURE_TYPE_TIMELINE_SEMAPHORE_SUBMIT_INFO,
        .waitSemaphoreValueCount = nwait,
        .pWaitSemaphoreValues = nwait ? wait_vals : NULL,
        .signalSemaphoreValueCount = nsig,
        .pSignalSemaphoreValues = sig_sem_val,
    };
    VkSubmitInfo sub = {
        .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
        .pNext = &tl_info,
        .waitSemaphoreCount = nwait,
        .pWaitSemaphores = nwait ? wait_sems : NULL,
        .pWaitDstStageMask = nwait ? wait_stages : NULL,
        .commandBufferCount = 1,
        .pCommandBuffers = &cb,
        .signalSemaphoreCount = nsig,
        .pSignalSemaphores = sig_sems,
    };
    lock_vk_queue(hwdev, dc->queue_family, 0);
    VkResult vrc = dc->queue_submit(dc->queue, 1, &sub, dc->fences[slot]);
    unlock_vk_queue(hwdev, dc->queue_family, 0);
    if (vrc != VK_SUCCESS) {
        if (vkfctx->unlock_frame) vkfctx->unlock_frame(fctx, vkf);
        snprintf(error, 256, "vkQueueSubmit(direct compute) failed: %d", (int)vrc);
        goto fail;
    }
    dc->fence_submitted[slot] = 1;
    vkf->sem_value[0] = sig_sem_val[0];
    vkf->layout[0] = VK_IMAGE_LAYOUT_GENERAL;
    vkf->access[0] = VK_ACCESS_2_SHADER_WRITE_BIT;
    vkf->queue_family[0] = dc->queue_family;
    if (!multiplane) {
        vkf->sem_value[1] = sig_sem_val[1];
        vkf->layout[1] = VK_IMAGE_LAYOUT_GENERAL;
        vkf->access[1] = VK_ACCESS_2_SHADER_WRITE_BIT;
        vkf->queue_family[1] = dc->queue_family;
    }
    if (vkfctx->unlock_frame) vkfctx->unlock_frame(fctx, vkf);

    s->vk_frame->pts = s->pts++;
    s->vk_frame->pict_type = idr ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
    CHECK_AV(avcodec_send_frame(s->codec, s->vk_frame));
    av_frame_unref(s->cached);
    s->cached = av_frame_clone(s->vk_frame);
    av_frame_unref(s->vk_frame);

    av_packet_unref(s->packet);
    int received = avcodec_receive_packet(s->codec, s->packet);
    if (received == AVERROR(EAGAIN)) return 0;
    CHECK_AV(received);
    if (s->packet->pts != AV_NOPTS_VALUE) {
        REQUIRE(s->packet->pts > s->last_packet_pts);
        s->last_packet_pts = s->packet->pts;
    }
    *pts = s->packet->pts;
    *data = s->packet->data;
    return s->packet->size;
fail:
    av_frame_unref(s->vk_frame);
    return -1;
}
#endif

PicoVkVideo *pico_vkvideo_open(const char *drm_node, unsigned w, unsigned h, unsigned pad,
                               unsigned rotation, int codec_id, int fps, int kbps,
                               int p010, char *error) {
    PicoVkVideo *s = calloc(1, sizeof(*s));
    REQUIRE(s);
    REQUIRE(codec_id >= 1 && codec_id <= 3);
    REQUIRE(!p010 || codec_id == 2);
    s->dst_w = w;
    s->dst_h = h;
    s->pad = pad;
    s->rotation = rotation;
    s->codec_id = codec_id;
    s->fps = fps;
    s->p010 = p010;
    s->last_packet_pts = AV_NOPTS_VALUE;
    s->packet = av_packet_alloc();
    s->drm_frame = av_frame_alloc();
    s->vk_in_frame = av_frame_alloc();
    s->vk_frame = av_frame_alloc();
    REQUIRE(s->packet && s->drm_frame && s->vk_in_frame && s->vk_frame);

    const char *dev = (drm_node && drm_node[0]) ? drm_node : NULL;
    // Derive Vulkan device from the requested DRM render node so we land on the exact GPU.
    if (dev) {
        int rc = av_hwdevice_ctx_create(&s->drm_dev, AV_HWDEVICE_TYPE_DRM, dev, NULL, 0);
        if (rc >= 0) {
            rc = av_hwdevice_ctx_create_derived(&s->vk_dev, AV_HWDEVICE_TYPE_VULKAN, s->drm_dev, 0);
        }
        if (rc < 0) {
            av_buffer_unref(&s->drm_dev);
            CHECK_AV(av_hwdevice_ctx_create(&s->vk_dev, AV_HWDEVICE_TYPE_VULKAN, dev, NULL, 0));
        }
    } else {
        CHECK_AV(av_hwdevice_ctx_create(&s->vk_dev, AV_HWDEVICE_TYPE_VULKAN, NULL, NULL, 0));
    }

#ifdef PICO_HAS_VKVIDEO_DIRECT_SPV
    const char *dc_env = getenv("PICO_VKVIDEO_DIRECT_COMPUTE");
    if (!dc_env || strcmp(dc_env, "0") != 0) {
        char dc_err[256] = {0};
        if (init_direct_compute(s, kbps, dc_err) != 0) {
            // Fall back cleanly to libplacebo filtergraph on unsupported drivers.
            error[0] = '\0';
        }
    }
#else
    (void)kbps;
#endif
    return s;
fail:
    pico_vkvideo_close(s);
    return NULL;
}

static AVFilterContext *add_vk_filter(AVFilterGraph *graph, const char *name,
                                      const char *inst, const char *opts,
                                      AVBufferRef *vk_dev, AVFilterContext *prev,
                                      char *error) {
    const AVFilter *flt = avfilter_get_by_name(name);
    if (!flt) {
        snprintf(error, 256, "missing FFmpeg filter: %s", name);
        return NULL;
    }
    AVFilterContext *f = avfilter_graph_alloc_filter(graph, flt, inst);
    if (!f) {
        snprintf(error, 256, "avfilter_graph_alloc_filter(%s) failed", name);
        return NULL;
    }
    f->hw_device_ctx = av_buffer_ref(vk_dev);
    int rc = avfilter_init_str(f, opts);
    if (rc < 0) {
        snprintf(error, 256, "avfilter_init_str(%s, %s): %s", name, opts ? opts : "", av_err2str(rc));
        return NULL;
    }
    rc = avfilter_link(prev, 0, f, 0);
    if (rc < 0) {
        snprintf(error, 256, "avfilter_link(%s): %s", name, av_err2str(rc));
        return NULL;
    }
    return f;
}

static int init_graph_and_codec(PicoVkVideo *s, int src_w, int src_h, uint32_t drm_fourcc,
                                int kbps, char *error) {
    avfilter_graph_free(&s->graph);
    avcodec_free_context(&s->codec);
    av_buffer_unref(&s->vk_in_frames);
    av_buffer_unref(&s->drm_frames);

    enum AVPixelFormat sw_fmt = drm_to_sw_pixfmt(drm_fourcc);
    REQUIRE(sw_fmt != AV_PIX_FMT_NONE);

    s->graph = avfilter_graph_alloc();
    REQUIRE(s->graph);

    const AVFilter *bufsrc = avfilter_get_by_name("buffer");
    const AVFilter *bufsink = avfilter_get_by_name("buffersink");
    REQUIRE(bufsrc && bufsink);

    s->src_ctx = avfilter_graph_alloc_filter(s->graph, bufsrc, "in");
    REQUIRE(s->src_ctx);
    CHECK_AV(avfilter_graph_create_filter(&s->sink_ctx, bufsink, "out", NULL, NULL, s->graph));

    AVBufferSrcParameters *par = av_buffersrc_parameters_alloc();
    REQUIRE(par);
    par->format = AV_PIX_FMT_DRM_PRIME;
    par->width = src_w;
    par->height = src_h;
    par->time_base = (AVRational){1, s->fps};
    par->sample_aspect_ratio = (AVRational){1, 1};
    AVBufferRef *drm_ref = s->drm_dev;
    AVBufferRef *tmp_drm = NULL;
    if (!drm_ref) {
        CHECK_AV(av_hwdevice_ctx_create_derived(&tmp_drm, AV_HWDEVICE_TYPE_DRM, s->vk_dev, 0));
        drm_ref = tmp_drm;
    }
    AVBufferRef *drm_frames = av_hwframe_ctx_alloc(drm_ref);
    av_buffer_unref(&tmp_drm);
    if (!drm_frames) {
        av_free(par);
        snprintf(error, 256, "av_hwframe_ctx_alloc(DRM) failed");
        goto fail;
    }
    AVHWFramesContext *fctx = (AVHWFramesContext *)drm_frames->data;
    fctx->format = AV_PIX_FMT_DRM_PRIME;
    fctx->sw_format = sw_fmt;
    fctx->width = src_w;
    fctx->height = src_h;
    int rc = av_hwframe_ctx_init(drm_frames);
    if (rc < 0) {
        av_buffer_unref(&drm_frames);
        av_free(par);
        snprintf(error, 256, "av_hwframe_ctx_init(DRM): %s", av_err2str(rc));
        goto fail;
    }
    s->drm_frames = drm_frames;
    CHECK_AV(av_hwframe_ctx_create_derived(&s->vk_in_frames, AV_PIX_FMT_VULKAN, s->vk_dev, s->drm_frames, 0));
    par->format = AV_PIX_FMT_VULKAN;
    par->hw_frames_ctx = av_buffer_ref(s->vk_in_frames);
    rc = av_buffersrc_parameters_set(s->src_ctx, par);
    av_free(par);
    if (rc < 0) {
        snprintf(error, 256, "av_buffersrc_parameters_set: %s", av_err2str(rc));
        goto fail;
    }
    CHECK_AV(avfilter_init_str(s->src_ctx, NULL));

    char opts[256];
    const char *out_fmt = s->p010 ? "p010" : "nv12";
    unsigned coded_w = s->dst_w + s->pad;
    AVFilterContext *cur = s->src_ctx;
    if (avfilter_get_by_name("libplacebo")) {
        snprintf(opts, sizeof(opts),
                 "w=%u:h=%u:format=%s:colorspace=bt709:range=limited:upscaler=none:downscaler=bilinear",
                 coded_w, s->dst_h, out_fmt);
        cur = add_vk_filter(s->graph, "libplacebo", "placebo", opts, s->vk_dev, cur, error);
    } else {
        snprintf(opts, sizeof(opts), "w=%u:h=%u:format=%s", coded_w, s->dst_h, out_fmt);
        cur = add_vk_filter(s->graph, "scale_vulkan", "scalevk", opts, s->vk_dev, cur, error);
    }
    if (!cur) goto fail;
    if (s->rotation == 1) {
        cur = add_vk_filter(s->graph, "transpose_vulkan", "rot", "dir=clock", s->vk_dev, cur, error);
        if (!cur) goto fail;
    } else if (s->rotation == 2) {
        cur = add_vk_filter(s->graph, "vflip_vulkan", "vflip", NULL, s->vk_dev, cur, error);
        if (!cur) goto fail;
        cur = add_vk_filter(s->graph, "hflip_vulkan", "hflip", NULL, s->vk_dev, cur, error);
        if (!cur) goto fail;
    } else if (s->rotation == 3) {
        cur = add_vk_filter(s->graph, "transpose_vulkan", "rot", "dir=cclock", s->vk_dev, cur, error);
        if (!cur) goto fail;
    }
    CHECK_AV(avfilter_link(cur, 0, s->sink_ctx, 0));
    CHECK_AV(avfilter_graph_config(s->graph, NULL));

    AVBufferRef *sink_hw = av_buffersink_get_hw_frames_ctx(s->sink_ctx);
    if (sink_hw) {
        if (open_codec(s, sink_hw, av_buffersink_get_w(s->sink_ctx),
                       av_buffersink_get_h(s->sink_ctx), kbps, error) < 0) goto fail;
    }

    s->graph_w = src_w;
    s->graph_h = src_h;
    s->graph_drm = drm_fourcc;
    return 0;
fail:
    return -1;
}

static void free_drm_desc(void *opaque, uint8_t *data) {
    (void)opaque;
    AVDRMFrameDescriptor *d = (AVDRMFrameDescriptor *)data;
    if (!d) return;
    for (int i = 0; i < d->nb_objects; i++) {
        if (d->objects[i].fd >= 0) close(d->objects[i].fd);
    }
    av_free(d);
}

int pico_vkvideo_encode_dmabuf(PicoVkVideo *s, unsigned num_planes,
                               const int fds[4], const unsigned strides[4],
                               const unsigned offsets[4], unsigned src_w, unsigned src_h,
                               uint32_t drm_fourcc, uint64_t modifier, int kbps, int idr,
                               const uint8_t **data, int64_t *pts, char *error) {
    REQUIRE(s && num_planes >= 1 && num_planes <= 4 && fds && strides && offsets);
#ifdef PICO_HAS_VKVIDEO_DIRECT_SPV
    if (s->use_direct && s->dc.ready) {
        return encode_direct_dmabuf(s, num_planes, fds, strides, offsets,
                                    src_w, src_h, drm_fourcc, modifier, idr, data, pts, error);
    }
#endif
    if (!s->graph || s->graph_w != (int)src_w || s->graph_h != (int)src_h || s->graph_drm != drm_fourcc) {
        if (init_graph_and_codec(s, (int)src_w, (int)src_h, drm_fourcc, kbps, error) < 0) goto fail;
    }

    AVDRMFrameDescriptor *desc = av_mallocz(sizeof(*desc));
    REQUIRE(desc);
    for (int i = 0; i < AV_DRM_MAX_PLANES; i++) desc->objects[i].fd = -1;
    desc->nb_layers = 1;
    desc->layers[0].format = drm_fourcc;
    desc->layers[0].nb_planes = (int)num_planes;

    struct stat obj_stats[4] = {0};
    int obj_count = 0;
    for (unsigned p = 0; p < num_planes; p++) {
        struct stat st = {0};
        if (fds[p] < 0 || fstat(fds[p], &st) != 0) {
            free_drm_desc(NULL, (uint8_t *)desc);
            snprintf(error, 256, "DMA-BUF fstat failed on plane %u", p);
            goto fail;
        }
        int idx = -1;
        for (int j = 0; j < obj_count; j++) {
            if (obj_stats[j].st_dev == st.st_dev && obj_stats[j].st_ino == st.st_ino) {
                idx = j;
                break;
            }
        }
        if (idx < 0) {
            int dup_fd = dup(fds[p]);
            if (dup_fd < 0) {
                free_drm_desc(NULL, (uint8_t *)desc);
                snprintf(error, 256, "dup DMA-BUF fd failed");
                goto fail;
            }
            off_t end = lseek(dup_fd, 0, SEEK_END);
            size_t min_sz = (size_t)offsets[p] + (size_t)strides[p] * src_h;
            idx = obj_count++;
            obj_stats[idx] = st;
            desc->objects[idx].fd = dup_fd;
            desc->objects[idx].size = (end > 0 && (size_t)end >= min_sz) ? (size_t)end : min_sz;
            desc->objects[idx].format_modifier = modifier;
        }
        desc->layers[0].planes[p].object_index = idx;
        desc->layers[0].planes[p].offset = (ptrdiff_t)offsets[p];
        desc->layers[0].planes[p].pitch = (ptrdiff_t)strides[p];
    }
    desc->nb_objects = obj_count;

    av_frame_unref(s->drm_frame);
    s->drm_frame->format = AV_PIX_FMT_DRM_PRIME;
    s->drm_frame->width = (int)src_w;
    s->drm_frame->height = (int)src_h;
    s->drm_frame->pts = s->pts++;
    s->drm_frame->data[0] = (uint8_t *)desc;
    if (s->drm_frames) {
        s->drm_frame->hw_frames_ctx = av_buffer_ref(s->drm_frames);
    }
    s->drm_frame->buf[0] = av_buffer_create((uint8_t *)desc, sizeof(*desc), free_drm_desc, NULL, 0);
    if (!s->drm_frame->buf[0]) {
        free_drm_desc(NULL, (uint8_t *)desc);
        snprintf(error, 256, "av_buffer_create failed");
        goto fail;
    }

    av_frame_unref(s->vk_in_frame);
    s->vk_in_frame->format = AV_PIX_FMT_VULKAN;
    s->vk_in_frame->hw_frames_ctx = av_buffer_ref(s->vk_in_frames);
    CHECK_AV(av_hwframe_map(s->vk_in_frame, s->drm_frame, AV_HWFRAME_MAP_READ));
    s->vk_in_frame->pts = s->drm_frame->pts;
    av_frame_unref(s->drm_frame);

    CHECK_AV(av_buffersrc_add_frame_flags(s->src_ctx, s->vk_in_frame, AV_BUFFERSRC_FLAG_KEEP_REF));
    av_frame_unref(s->vk_in_frame);
    av_frame_unref(s->vk_frame);
    int sink_rc = av_buffersink_get_frame(s->sink_ctx, s->vk_frame);
    if (sink_rc == AVERROR(EAGAIN)) return 0;
    CHECK_AV(sink_rc);
    if (!s->codec) {
        if (!s->vk_frame->hw_frames_ctx) {
            snprintf(error, 256, "Vulkan filter output missing hw_frames_ctx (pix_fmt=%d)", s->vk_frame->format);
            goto fail;
        }
        if (open_codec(s, s->vk_frame->hw_frames_ctx, s->vk_frame->width, s->vk_frame->height, kbps, error) < 0) {
            goto fail;
        }
    }
    s->vk_frame->pict_type = idr ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
    CHECK_AV(avcodec_send_frame(s->codec, s->vk_frame));
    av_frame_unref(s->cached);
    s->cached = av_frame_clone(s->vk_frame);
    av_frame_unref(s->vk_frame);

    av_packet_unref(s->packet);
    int received = avcodec_receive_packet(s->codec, s->packet);
    if (received == AVERROR(EAGAIN)) return 0;
    CHECK_AV(received);
    if (s->packet->pts != AV_NOPTS_VALUE) {
        REQUIRE(s->packet->pts > s->last_packet_pts);
        s->last_packet_pts = s->packet->pts;
    }
    *pts = s->packet->pts;
    *data = s->packet->data;
    return s->packet->size;
fail:
    av_frame_unref(s->drm_frame);
    av_frame_unref(s->vk_in_frame);
    av_frame_unref(s->vk_frame);
    return -1;
}

size_t pico_vkvideo_get_modifiers(const PicoVkVideo *s, uint32_t drm_fourcc,
                                   uint64_t *out, size_t max_out) {
    if (!s || !s->vk_dev || !out || max_out == 0) return 0;
    AVHWDeviceContext *hwdev = (AVHWDeviceContext *)s->vk_dev->data;
    if (!hwdev || !hwdev->hwctx) return 0;
    AVVulkanDeviceContext *vkctx = (AVVulkanDeviceContext *)hwdev->hwctx;
    if (!vkctx->phys_dev || !vkctx->get_proc_addr) return 0;
    PFN_vkGetPhysicalDeviceFormatProperties2 get_fp2 =
        (PFN_vkGetPhysicalDeviceFormatProperties2)vkctx->get_proc_addr(
            vkctx->inst, "vkGetPhysicalDeviceFormatProperties2");
    if (!get_fp2) return 0;
    uint32_t swap = 0;
    VkFormat fmt = drm_to_vk_format(drm_fourcc, &swap);
    if (fmt == VK_FORMAT_UNDEFINED) return 0;
    VkDrmFormatModifierPropertiesListEXT list = {
        .sType = VK_STRUCTURE_TYPE_DRM_FORMAT_MODIFIER_PROPERTIES_LIST_EXT,
    };
    VkFormatProperties2 fp2 = {
        .sType = VK_STRUCTURE_TYPE_FORMAT_PROPERTIES_2,
        .pNext = &list,
    };
    get_fp2(vkctx->phys_dev, fmt, &fp2);
    if (list.drmFormatModifierCount == 0) return 0;
    uint32_t count = list.drmFormatModifierCount;
    VkDrmFormatModifierPropertiesEXT *props = calloc(count, sizeof(*props));
    if (!props) return 0;
    list.pDrmFormatModifierProperties = props;
    get_fp2(vkctx->phys_dev, fmt, &fp2);
    size_t n = 0;
    int has_linear = 0;
    for (uint32_t i = 0; i < list.drmFormatModifierCount && n < max_out; i++) {
        if ((props[i].drmFormatModifierTilingFeatures & VK_FORMAT_FEATURE_SAMPLED_IMAGE_BIT) == 0) continue;
        if (props[i].drmFormatModifierPlaneCount < 1 || props[i].drmFormatModifierPlaneCount > 4) continue;
        uint64_t mod = props[i].drmFormatModifier;
        if (mod == 0) {
            has_linear = 1;
            continue;
        }
        int dup = 0;
        for (size_t j = 0; j < n; j++) {
            if (out[j] == mod) { dup = 1; break; }
        }
        if (!dup) out[n++] = mod;
    }
    if (has_linear && n < max_out) out[n++] = 0;
    free(props);
    return n;
}

int pico_vkvideo_repeat_cached(PicoVkVideo *s, int idr,
                               const uint8_t **data, int64_t *pts, char *error) {
    REQUIRE(s && s->codec && s->cached);
    s->cached->pts = s->pts++;
    s->cached->pict_type = idr ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
    CHECK_AV(avcodec_send_frame(s->codec, s->cached));
    av_packet_unref(s->packet);
    int received = avcodec_receive_packet(s->codec, s->packet);
    if (received == AVERROR(EAGAIN)) return 0;
    CHECK_AV(received);
    if (s->packet->pts != AV_NOPTS_VALUE) {
        REQUIRE(s->packet->pts > s->last_packet_pts);
        s->last_packet_pts = s->packet->pts;
    }
    *pts = s->packet->pts;
    *data = s->packet->data;
    return s->packet->size;
fail:
    return -1;
}
