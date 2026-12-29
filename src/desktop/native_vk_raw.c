// Direct raw Vulkan Video H.264 / HEVC (8-bit NV12 & 10-bit P010) encoder
// (VK_KHR_video_encode_queue + VK_KHR_video_encode_h264 / VK_KHR_video_encode_h265)
// with optional native VK_KHR_video_encode_intra_refresh and 2-slot double-buffering
// (sync default; PICO_VKRAW_ASYNC=1 enables 1-frame Compute||Encode overlap).
// Zero FFmpeg/avcodec dependency!
#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <unistd.h>
#include <vulkan/vulkan.h>

#include "bgra_to_nv12_img_spv.h"

#ifndef DMA_BUF_IOCTL_EXPORT_SYNC_FILE
struct pico_vkraw_export_sync_file {
    uint32_t flags;
    int32_t fd;
};
#define PICO_RAW_DMA_BUF_SYNC_READ 1u
#define PICO_RAW_DMA_BUF_IOCTL_EXPORT_SYNC_FILE _IOWR('b', 2, struct pico_vkraw_export_sync_file)
#else
#define pico_vkraw_export_sync_file dma_buf_export_sync_file
#define PICO_RAW_DMA_BUF_SYNC_READ DMA_BUF_SYNC_READ
#define PICO_RAW_DMA_BUF_IOCTL_EXPORT_SYNC_FILE DMA_BUF_IOCTL_EXPORT_SYNC_FILE
#endif

#define VKRAW_DMABUF_CACHE 4
#define VKRAW_SLOTS 2
#define VKRAW_BS_SIZE (4u * 1024u * 1024u)

typedef struct {
    uint64_t dev, ino;
    uint32_t w, h, fourcc, num_planes;
    uint64_t modifier;
    VkImage image;
    VkDeviceMemory mem;
    VkImageView view;
    VkImageLayout layout;
} RawDmabufEntry;

typedef struct {
    uint32_t dst_w, dst_h, padded_w, padded_h, rotation, swap_rb, limited, src_w, src_h;
} RawPushParams;

typedef struct {
    VkImage src_img;
    VkDeviceMemory src_mem;
    VkImageView src_view_full, src_view_y, src_view_uv;
    VkImageLayout src_layout;

    VkBuffer bs_buf;
    VkDeviceMemory bs_mem;
    uint8_t *bs_mapped;

    VkDescriptorSet ds[VKRAW_DMABUF_CACHE];
    VkImageView bound_src_view[VKRAW_DMABUF_CACHE];
    VkCommandBuffer comp_cb, enc_cb;
    VkSemaphore acquire_sem, comp_done_sem;
    VkFence comp_fence, enc_fence;
    VkQueryPool query_pool;

    int comp_submitted;
    int src_initialized;
    int enc_in_flight;
    int enc_is_idr;
    int64_t enc_pts;
} RawFrameSlot;

typedef struct {
    void *loader;
    PFN_vkGetInstanceProcAddr gipa;
    VkInstance inst;
    VkPhysicalDevice phys;
    VkDevice dev;
    VkPhysicalDeviceMemoryProperties mem_props;

    uint32_t comp_qf, enc_qf;
    VkQueue comp_queue, enc_queue;

    PFN_vkDestroyInstance destroy_inst;
    PFN_vkGetDeviceProcAddr gdpa;
    PFN_vkGetPhysicalDeviceFormatProperties2 get_fmt_props2;
    PFN_vkDestroyDevice destroy_dev;
    PFN_vkGetDeviceQueue get_queue;
    PFN_vkCreateImage create_image;
    PFN_vkDestroyImage destroy_image;
    PFN_vkGetImageMemoryRequirements get_img_req;
    PFN_vkGetMemoryFdPropertiesKHR get_fd_props;
    PFN_vkCreateBuffer create_buf;
    PFN_vkDestroyBuffer destroy_buf;
    PFN_vkGetBufferMemoryRequirements get_buf_req;
    PFN_vkAllocateMemory alloc_mem;
    PFN_vkFreeMemory free_mem;
    PFN_vkBindImageMemory bind_img_mem;
    PFN_vkBindBufferMemory bind_buf_mem;
    PFN_vkMapMemory map_mem;
    PFN_vkUnmapMemory unmap_mem;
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
    PFN_vkCreateComputePipelines create_pipes;
    PFN_vkDestroyPipeline destroy_pipe;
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
    PFN_vkCreateQueryPool create_qp;
    PFN_vkDestroyQueryPool destroy_qp;
    PFN_vkCmdResetQueryPool cmd_reset_qp;
    PFN_vkCmdBeginQuery cmd_begin_qp;
    PFN_vkCmdEndQuery cmd_end_qp;
    PFN_vkGetQueryPoolResults get_qp_results;

    PFN_vkCreateVideoSessionKHR create_vs;
    PFN_vkDestroyVideoSessionKHR destroy_vs;
    PFN_vkGetVideoSessionMemoryRequirementsKHR get_vs_mem_req;
    PFN_vkBindVideoSessionMemoryKHR bind_vs_mem;
    PFN_vkCreateVideoSessionParametersKHR create_vsp;
    PFN_vkDestroyVideoSessionParametersKHR destroy_vsp;
    PFN_vkGetEncodedVideoSessionParametersKHR get_enc_vsp;
    PFN_vkCmdBeginVideoCodingKHR cmd_begin_vc;
    PFN_vkCmdEndVideoCodingKHR cmd_end_vc;
    PFN_vkCmdControlVideoCodingKHR cmd_control_vc;
    PFN_vkCmdEncodeVideoKHR cmd_encode;

    VkVideoProfileInfoKHR profile;
    VkVideoEncodeH264ProfileInfoKHR h264_profile;
    VkVideoEncodeH265ProfileInfoKHR h265_profile;
    VkVideoEncodeUsageInfoKHR usage_info;
    VkVideoProfileListInfoKHR profile_list;
    VkVideoSessionKHR session;
    VkDeviceMemory *vs_mems;
    uint32_t vs_mem_count;
    VkVideoSessionParametersKHR params;

    uint8_t *hdr_buf;
    size_t hdr_len;

    VkImage dpb_img;
    VkDeviceMemory dpb_mem;
    VkImageView dpb_views[2];
    VkImageLayout dpb_layout;

    uint64_t bs_offset_align;
    uint64_t bs_size_align;
    uint64_t bs_alloc_size;

    VkSampler sampler;
    VkDescriptorSetLayout dsl;
    VkDescriptorPool dp;
    VkPipelineLayout pl;
    VkShaderModule shader;
    VkPipeline pipe;
    VkCommandPool comp_cp, enc_cp;

    RawFrameSlot slots[VKRAW_SLOTS];
    uint32_t slot_idx;
    uint32_t last_slot;
    int async_mode;

    RawDmabufEntry dmabuf_cache[VKRAW_DMABUF_CACHE];
    uint32_t dmabuf_lru;

    uint8_t *out_buf;
    size_t out_cap;

    int codec_id; // 1 = H.264, 2 = HEVC
    int p010;
    VkFormat pic_fmt;
    VkFormat y_fmt;
    VkFormat uv_fmt;
    unsigned active_w, active_h, rotation;
    unsigned out_w, out_h, coded_w, coded_h;
    int fps, kbps;
    int intra_refresh_active;
    int quality_level_supported;
    int quality_level_set;
    uint32_t ir_cycle;
    uint32_t prev_dirty_regions;
    uint32_t frame_num;
    uint32_t gop_count;
    uint16_t idr_pic_id;
    int last_was_idr;
    int rc_dirty;
    int dpb_valid;
    int64_t pts;
    int cached_valid;
} PicoVkRaw;

static uint64_t align_up(uint64_t v, uint64_t a) {
    return a <= 1 ? v : (v + a - 1) & ~(a - 1);
}

static int find_mem(const VkPhysicalDeviceMemoryProperties *mp, uint32_t bits, VkMemoryPropertyFlags req) {
    for (uint32_t i = 0; i < mp->memoryTypeCount && i < 32; i++) {
        if ((bits & (1u << i)) && (mp->memoryTypes[i].propertyFlags & req) == req) {
            return (int)i;
        }
    }
    return -1;
}

static int has_ext(const VkExtensionProperties *exts, uint32_t count, const char *name) {
    for (uint32_t i = 0; i < count; i++) {
        if (strcmp(exts[i].extensionName, name) == 0) return 1;
    }
    return 0;
}

static VkFormat drm_to_vk_rgb(uint32_t drm_fourcc) {
    const uint32_t XR24 = ('X') | ('R' << 8) | ('2' << 16) | ('4' << 24);
    const uint32_t AR24 = ('A') | ('R' << 8) | ('2' << 16) | ('4' << 24);
    const uint32_t XB24 = ('X') | ('B' << 8) | ('2' << 16) | ('4' << 24);
    const uint32_t AB24 = ('A') | ('B' << 8) | ('2' << 16) | ('4' << 24);
    if (drm_fourcc == XR24 || drm_fourcc == AR24) return VK_FORMAT_B8G8R8A8_UNORM;
    if (drm_fourcc == XB24 || drm_fourcc == AB24) return VK_FORMAT_R8G8B8A8_UNORM;
    return VK_FORMAT_UNDEFINED;
}

static uint32_t log2_u32(uint32_t v) {
    uint32_t r = 0;
    while ((1u << r) < v && r < 31) r++;
    return r;
}

int pico_vkraw_intra_refresh_active(const PicoVkRaw *s) {
    return s ? s->intra_refresh_active : 0;
}

int pico_vkraw_codec_id(const PicoVkRaw *s) {
    return s ? s->codec_id : 0;
}

int pico_vkraw_async_active(const PicoVkRaw *s) {
    return s ? s->async_mode : 0;
}

size_t pico_vkraw_get_modifiers(const PicoVkRaw *s, uint32_t drm_fourcc,
                                uint64_t *out, size_t max_out) {
    if (!s || !s->phys || !s->get_fmt_props2 || !out || max_out == 0) return 0;
    VkFormat fmt = drm_to_vk_rgb(drm_fourcc);
    if (fmt == VK_FORMAT_UNDEFINED) return 0;
    VkDrmFormatModifierPropertiesListEXT list = {
        .sType = VK_STRUCTURE_TYPE_DRM_FORMAT_MODIFIER_PROPERTIES_LIST_EXT,
    };
    VkFormatProperties2 fp2 = {
        .sType = VK_STRUCTURE_TYPE_FORMAT_PROPERTIES_2,
        .pNext = &list,
    };
    s->get_fmt_props2(s->phys, fmt, &fp2);
    if (list.drmFormatModifierCount == 0) return 0;
    uint32_t count = list.drmFormatModifierCount;
    VkDrmFormatModifierPropertiesEXT *props = calloc(count, sizeof(*props));
    if (!props) return 0;
    list.pDrmFormatModifierProperties = props;
    s->get_fmt_props2(s->phys, fmt, &fp2);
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

void pico_vkraw_close(PicoVkRaw *s) {
    if (!s) return;
    if (s->dev && s->dev_wait_idle) s->dev_wait_idle(s->dev);
    for (int i = 0; i < VKRAW_DMABUF_CACHE; i++) {
        RawDmabufEntry *e = &s->dmabuf_cache[i];
        if (e->view && s->destroy_view) s->destroy_view(s->dev, e->view, NULL);
        if (e->image && s->destroy_image) s->destroy_image(s->dev, e->image, NULL);
        if (e->mem && s->free_mem) s->free_mem(s->dev, e->mem, NULL);
    }
    for (int i = 0; i < VKRAW_SLOTS; i++) {
        RawFrameSlot *sl = &s->slots[i];
        if (sl->query_pool && s->destroy_qp) s->destroy_qp(s->dev, sl->query_pool, NULL);
        if (sl->comp_fence && s->destroy_fence) s->destroy_fence(s->dev, sl->comp_fence, NULL);
        if (sl->enc_fence && s->destroy_fence) s->destroy_fence(s->dev, sl->enc_fence, NULL);
        if (sl->acquire_sem && s->destroy_sem) s->destroy_sem(s->dev, sl->acquire_sem, NULL);
        if (sl->comp_done_sem && s->destroy_sem) s->destroy_sem(s->dev, sl->comp_done_sem, NULL);
        if (sl->bs_mapped && sl->bs_mem && s->unmap_mem) s->unmap_mem(s->dev, sl->bs_mem);
        if (sl->bs_buf && s->destroy_buf) s->destroy_buf(s->dev, sl->bs_buf, NULL);
        if (sl->bs_mem && s->free_mem) s->free_mem(s->dev, sl->bs_mem, NULL);
        if (sl->src_view_y && s->destroy_view) s->destroy_view(s->dev, sl->src_view_y, NULL);
        if (sl->src_view_uv && s->destroy_view) s->destroy_view(s->dev, sl->src_view_uv, NULL);
        if (sl->src_view_full && s->destroy_view) s->destroy_view(s->dev, sl->src_view_full, NULL);
        if (sl->src_img && s->destroy_image) s->destroy_image(s->dev, sl->src_img, NULL);
        if (sl->src_mem && s->free_mem) s->free_mem(s->dev, sl->src_mem, NULL);
    }
    if (s->comp_cp && s->destroy_cp) s->destroy_cp(s->dev, s->comp_cp, NULL);
    if (s->enc_cp && s->destroy_cp) s->destroy_cp(s->dev, s->enc_cp, NULL);
    if (s->dp && s->destroy_dp) s->destroy_dp(s->dev, s->dp, NULL);
    if (s->pipe && s->destroy_pipe) s->destroy_pipe(s->dev, s->pipe, NULL);
    if (s->shader && s->destroy_shader) s->destroy_shader(s->dev, s->shader, NULL);
    if (s->pl && s->destroy_pl) s->destroy_pl(s->dev, s->pl, NULL);
    if (s->dsl && s->destroy_dsl) s->destroy_dsl(s->dev, s->dsl, NULL);
    if (s->sampler && s->destroy_sampler) s->destroy_sampler(s->dev, s->sampler, NULL);
    for (int i = 0; i < 2; i++) {
        if (s->dpb_views[i] && s->destroy_view) s->destroy_view(s->dev, s->dpb_views[i], NULL);
    }
    if (s->dpb_img && s->destroy_image) s->destroy_image(s->dev, s->dpb_img, NULL);
    if (s->dpb_mem && s->free_mem) s->free_mem(s->dev, s->dpb_mem, NULL);
    if (s->params && s->destroy_vsp) s->destroy_vsp(s->dev, s->params, NULL);
    if (s->session && s->destroy_vs) s->destroy_vs(s->dev, s->session, NULL);
    if (s->vs_mems) {
        for (uint32_t i = 0; i < s->vs_mem_count; i++) {
            if (s->vs_mems[i] && s->free_mem) s->free_mem(s->dev, s->vs_mems[i], NULL);
        }
        free(s->vs_mems);
    }
    if (s->dev && s->destroy_dev) s->destroy_dev(s->dev, NULL);
    if (s->inst && s->destroy_inst) s->destroy_inst(s->inst, NULL);
    if (s->loader) dlclose(s->loader);
    free(s->hdr_buf);
    free(s->out_buf);
    free(s);
}


#include "native_vk_raw/params.inc"
#include "native_vk_raw/init.inc"
#include "native_vk_raw/encode.inc"
