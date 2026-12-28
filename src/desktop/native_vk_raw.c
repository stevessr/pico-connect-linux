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
    uint32_t dst_w, dst_h, padded_w, padded_h, rotation, swap_rb, limited;
} RawPushParams;

typedef struct {
    VkImage src_img;
    VkDeviceMemory src_mem;
    VkImageView src_view_full, src_view_y, src_view_uv;
    VkImageLayout src_layout;

    VkBuffer bs_buf;
    VkDeviceMemory bs_mem;
    uint8_t *bs_mapped;

    VkDescriptorSet ds;
    VkCommandBuffer comp_cb, enc_cb;
    VkSemaphore acquire_sem, comp_done_sem;
    VkFence comp_fence, enc_fence;
    VkQueryPool query_pool;

    int comp_submitted;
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

static int init_h264_params(PicoVkRaw *s, char *error) {
    uint32_t crop_r = (s->coded_w > s->out_w) ? (s->coded_w - s->out_w) / 2u : 0u;
    uint32_t crop_b = (s->coded_h > s->out_h) ? (s->coded_h - s->out_h) / 2u : 0u;
    StdVideoH264SequenceParameterSetVui vui = {
        .flags = {
            .video_signal_type_present_flag = 1,
            .video_full_range_flag = 0,
            .color_description_present_flag = 1,
            .timing_info_present_flag = 1,
            .fixed_frame_rate_flag = 1,
            .bitstream_restriction_flag = 1,
        },
        .video_format = 5,
        .colour_primaries = 1,
        .transfer_characteristics = 1,
        .matrix_coefficients = 1,
        .num_units_in_tick = 1,
        .time_scale = (uint32_t)(s->fps * 2),
        .max_num_reorder_frames = 0,
        .max_dec_frame_buffering = 1,
    };
    StdVideoH264SequenceParameterSet sps = {
        .flags = {
            .direct_8x8_inference_flag = 1,
            .frame_mbs_only_flag = 1,
            .frame_cropping_flag = (crop_r || crop_b) ? 1u : 0u,
            .vui_parameters_present_flag = 1,
        },
        .profile_idc = STD_VIDEO_H264_PROFILE_IDC_HIGH,
        .level_idc = STD_VIDEO_H264_LEVEL_IDC_5_1,
        .chroma_format_idc = STD_VIDEO_H264_CHROMA_FORMAT_IDC_420,
        .seq_parameter_set_id = 0,
        .log2_max_frame_num_minus4 = 0,
        .pic_order_cnt_type = STD_VIDEO_H264_POC_TYPE_2,
        .max_num_ref_frames = 1,
        .pic_width_in_mbs_minus1 = s->coded_w / 16u - 1u,
        .pic_height_in_map_units_minus1 = s->coded_h / 16u - 1u,
        .frame_crop_right_offset = crop_r,
        .frame_crop_bottom_offset = crop_b,
        .pSequenceParameterSetVui = &vui,
    };
    StdVideoH264PictureParameterSet pps = {
        .flags = {
            .transform_8x8_mode_flag = 1,
            .deblocking_filter_control_present_flag = 1,
            .entropy_coding_mode_flag = 1,
        },
        .seq_parameter_set_id = 0,
        .pic_parameter_set_id = 0,
        .num_ref_idx_l0_default_active_minus1 = 0,
        .pic_init_qp_minus26 = 0,
    };
    VkVideoEncodeH264SessionParametersAddInfoKHR add = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_SESSION_PARAMETERS_ADD_INFO_KHR,
        .stdSPSCount = 1,
        .pStdSPSs = &sps,
        .stdPPSCount = 1,
        .pStdPPSs = &pps,
    };
    VkVideoEncodeH264SessionParametersCreateInfoKHR h264_spci = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_SESSION_PARAMETERS_CREATE_INFO_KHR,
        .maxStdSPSCount = 1,
        .maxStdPPSCount = 1,
        .pParametersAddInfo = &add,
    };
    VkVideoSessionParametersCreateInfoKHR spci = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_SESSION_PARAMETERS_CREATE_INFO_KHR,
        .pNext = &h264_spci,
        .videoSession = s->session,
    };
    if (s->create_vsp(s->dev, &spci, NULL, &s->params) != VK_SUCCESS) {
        snprintf(error, 256, "vkCreateVideoSessionParametersKHR(h264) failed");
        return -1;
    }
    VkVideoEncodeH264SessionParametersGetInfoKHR h264_get = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_SESSION_PARAMETERS_GET_INFO_KHR,
        .writeStdSPS = VK_TRUE,
        .writeStdPPS = VK_TRUE,
        .stdSPSId = 0,
        .stdPPSId = 0,
    };
    VkVideoEncodeSessionParametersGetInfoKHR get_info = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_SESSION_PARAMETERS_GET_INFO_KHR,
        .pNext = &h264_get,
        .videoSessionParameters = s->params,
    };
    VkVideoEncodeH264SessionParametersFeedbackInfoKHR h264_fb = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_SESSION_PARAMETERS_FEEDBACK_INFO_KHR,
    };
    VkVideoEncodeSessionParametersFeedbackInfoKHR fb = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_SESSION_PARAMETERS_FEEDBACK_INFO_KHR,
        .pNext = &h264_fb,
    };
    size_t sz = 0;
    if (s->get_enc_vsp(s->dev, &get_info, &fb, &sz, NULL) != VK_SUCCESS || sz == 0) {
        snprintf(error, 256, "vkGetEncodedVideoSessionParametersKHR(h264) size failed");
        return -1;
    }
    s->hdr_buf = malloc(sz);
    if (!s->hdr_buf) { snprintf(error, 256, "oom hdr_buf"); return -1; }
    if (s->get_enc_vsp(s->dev, &get_info, &fb, &sz, s->hdr_buf) != VK_SUCCESS) {
        snprintf(error, 256, "vkGetEncodedVideoSessionParametersKHR(h264) data failed");
        return -1;
    }
    s->hdr_len = sz;
    return 0;
}

static int init_h265_params(PicoVkRaw *s, const VkVideoEncodeH265CapabilitiesKHR *h265_caps, char *error) {
    uint32_t ctb_size = 32u;
    if (h265_caps->ctbSizes & VK_VIDEO_ENCODE_H265_CTB_SIZE_64_BIT_KHR) ctb_size = 64u;
    else if (h265_caps->ctbSizes & VK_VIDEO_ENCODE_H265_CTB_SIZE_32_BIT_KHR) ctb_size = 32u;
    else if (h265_caps->ctbSizes & VK_VIDEO_ENCODE_H265_CTB_SIZE_16_BIT_KHR) ctb_size = 16u;

    uint32_t min_tb = 4u, max_tb = 32u;
    if (h265_caps->transformBlockSizes & VK_VIDEO_ENCODE_H265_TRANSFORM_BLOCK_SIZE_4_BIT_KHR) min_tb = 4u;
    else if (h265_caps->transformBlockSizes & VK_VIDEO_ENCODE_H265_TRANSFORM_BLOCK_SIZE_8_BIT_KHR) min_tb = 8u;
    if (h265_caps->transformBlockSizes & VK_VIDEO_ENCODE_H265_TRANSFORM_BLOCK_SIZE_32_BIT_KHR) max_tb = 32u;
    else if (h265_caps->transformBlockSizes & VK_VIDEO_ENCODE_H265_TRANSFORM_BLOCK_SIZE_16_BIT_KHR) max_tb = 16u;
    else max_tb = 8u;
    if (max_tb > ctb_size) max_tb = ctb_size;
    if (min_tb > max_tb) min_tb = max_tb;

    uint32_t log2_min_cb = 3u; // 8x8
    if (ctb_size < 16u) log2_min_cb = 3u;
    uint32_t log2_max_cb = log2_u32(ctb_size);
    uint32_t log2_diff_cb = (log2_max_cb > log2_min_cb) ? (log2_max_cb - log2_min_cb) : 0u;
    uint32_t log2_min_tb = log2_u32(min_tb);
    uint32_t log2_max_tb = log2_u32(max_tb);
    uint32_t log2_diff_tb = (log2_max_tb > log2_min_tb) ? (log2_max_tb - log2_min_tb) : 0u;
    uint32_t max_tr_depth = (log2_max_cb > log2_min_tb) ? (log2_max_cb - log2_min_tb) : 0u;
    if (max_tr_depth > 2u) max_tr_depth = 2u;

    uint32_t conf_r = (s->coded_w > s->out_w) ? (s->coded_w - s->out_w) / 2u : 0u;
    uint32_t conf_b = (s->coded_h > s->out_h) ? (s->coded_h - s->out_h) / 2u : 0u;
    uint8_t bit_depth_m8 = s->p010 ? 2u : 0u;

    StdVideoH265ProfileTierLevel ptl = {
        .flags = {
            .general_tier_flag = 0,
            .general_progressive_source_flag = 1,
            .general_non_packed_constraint_flag = 1,
            .general_frame_only_constraint_flag = 1,
        },
        .general_profile_idc = s->p010 ? STD_VIDEO_H265_PROFILE_IDC_MAIN_10 : STD_VIDEO_H265_PROFILE_IDC_MAIN,
        .general_level_idc = STD_VIDEO_H265_LEVEL_IDC_5_1,
    };
    StdVideoH265DecPicBufMgr dpb_mgr = {0};
    dpb_mgr.max_dec_pic_buffering_minus1[0] = 1;
    dpb_mgr.max_num_reorder_pics[0] = 0;

    StdVideoH265ShortTermRefPicSet st_rps = {
        .num_negative_pics = 1,
        .num_positive_pics = 0,
        .used_by_curr_pic_s0_flag = 1,
        .delta_poc_s0_minus1 = {0},
    };
    StdVideoH265VideoParameterSet vps = {
        .flags = {
            .vps_temporal_id_nesting_flag = 1,
            .vps_sub_layer_ordering_info_present_flag = 1,
            .vps_timing_info_present_flag = 1,
        },
        .vps_video_parameter_set_id = 0,
        .vps_max_sub_layers_minus1 = 0,
        .vps_num_units_in_tick = 1,
        .vps_time_scale = (uint32_t)s->fps,
        .pDecPicBufMgr = &dpb_mgr,
        .pProfileTierLevel = &ptl,
    };
    StdVideoH265SequenceParameterSetVui vui = {
        .flags = {
            .video_signal_type_present_flag = 1,
            .video_full_range_flag = 0,
            .colour_description_present_flag = 1,
            .vui_timing_info_present_flag = 1,
        },
        .video_format = 5,
        .colour_primaries = 1,
        .transfer_characteristics = 1,
        .matrix_coeffs = 1,
        .vui_num_units_in_tick = 1,
        .vui_time_scale = (uint32_t)s->fps,
    };
    StdVideoH265SequenceParameterSet sps = {
        .flags = {
            .sps_temporal_id_nesting_flag = 1,
            .conformance_window_flag = (conf_r || conf_b) ? 1u : 0u,
            .sps_sub_layer_ordering_info_present_flag = 1,
            .sample_adaptive_offset_enabled_flag = (h265_caps->stdSyntaxFlags & VK_VIDEO_ENCODE_H265_STD_SAMPLE_ADAPTIVE_OFFSET_ENABLED_FLAG_SET_BIT_KHR) ? 1u : 0u,
            .strong_intra_smoothing_enabled_flag = 1,
            .vui_parameters_present_flag = 1,
        },
        .chroma_format_idc = STD_VIDEO_H265_CHROMA_FORMAT_IDC_420,
        .pic_width_in_luma_samples = s->coded_w,
        .pic_height_in_luma_samples = s->coded_h,
        .sps_video_parameter_set_id = 0,
        .sps_max_sub_layers_minus1 = 0,
        .sps_seq_parameter_set_id = 0,
        .bit_depth_luma_minus8 = bit_depth_m8,
        .bit_depth_chroma_minus8 = bit_depth_m8,
        .log2_max_pic_order_cnt_lsb_minus4 = 4,
        .log2_min_luma_coding_block_size_minus3 = (uint8_t)(log2_min_cb - 3u),
        .log2_diff_max_min_luma_coding_block_size = (uint8_t)log2_diff_cb,
        .log2_min_luma_transform_block_size_minus2 = (uint8_t)(log2_min_tb - 2u),
        .log2_diff_max_min_luma_transform_block_size = (uint8_t)log2_diff_tb,
        .max_transform_hierarchy_depth_inter = (uint8_t)max_tr_depth,
        .max_transform_hierarchy_depth_intra = (uint8_t)max_tr_depth,
        .num_short_term_ref_pic_sets = 1,
        .num_long_term_ref_pics_sps = 0,
        .conf_win_right_offset = conf_r,
        .conf_win_bottom_offset = conf_b,
        .pProfileTierLevel = &ptl,
        .pDecPicBufMgr = &dpb_mgr,
        .pShortTermRefPicSet = &st_rps,
        .pSequenceParameterSetVui = &vui,
    };
    StdVideoH265PictureParameterSet pps = {
        .flags = {
            .deblocking_filter_control_present_flag = 1,
        },
        .pps_pic_parameter_set_id = 0,
        .pps_seq_parameter_set_id = 0,
        .sps_video_parameter_set_id = 0,
        .num_ref_idx_l0_default_active_minus1 = 0,
        .init_qp_minus26 = 0,
    };
    VkVideoEncodeH265SessionParametersAddInfoKHR add = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H265_SESSION_PARAMETERS_ADD_INFO_KHR,
        .stdVPSCount = 1,
        .pStdVPSs = &vps,
        .stdSPSCount = 1,
        .pStdSPSs = &sps,
        .stdPPSCount = 1,
        .pStdPPSs = &pps,
    };
    VkVideoEncodeH265SessionParametersCreateInfoKHR h265_spci = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H265_SESSION_PARAMETERS_CREATE_INFO_KHR,
        .maxStdVPSCount = 1,
        .maxStdSPSCount = 1,
        .maxStdPPSCount = 1,
        .pParametersAddInfo = &add,
    };
    VkVideoSessionParametersCreateInfoKHR spci = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_SESSION_PARAMETERS_CREATE_INFO_KHR,
        .pNext = &h265_spci,
        .videoSession = s->session,
    };
    VkResult vr = s->create_vsp(s->dev, &spci, NULL, &s->params);
    if (vr != VK_SUCCESS) {
        snprintf(error, 256, "vkCreateVideoSessionParametersKHR(h265) failed: %d", (int)vr);
        return -1;
    }
    VkVideoEncodeH265SessionParametersGetInfoKHR h265_get = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H265_SESSION_PARAMETERS_GET_INFO_KHR,
        .writeStdVPS = VK_TRUE,
        .writeStdSPS = VK_TRUE,
        .writeStdPPS = VK_TRUE,
        .stdVPSId = 0,
        .stdSPSId = 0,
        .stdPPSId = 0,
    };
    VkVideoEncodeSessionParametersGetInfoKHR get_info = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_SESSION_PARAMETERS_GET_INFO_KHR,
        .pNext = &h265_get,
        .videoSessionParameters = s->params,
    };
    VkVideoEncodeH265SessionParametersFeedbackInfoKHR h265_fb = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H265_SESSION_PARAMETERS_FEEDBACK_INFO_KHR,
    };
    VkVideoEncodeSessionParametersFeedbackInfoKHR fb = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_SESSION_PARAMETERS_FEEDBACK_INFO_KHR,
        .pNext = &h265_fb,
    };
    size_t sz = 0;
    if (s->get_enc_vsp(s->dev, &get_info, &fb, &sz, NULL) != VK_SUCCESS || sz == 0) {
        snprintf(error, 256, "vkGetEncodedVideoSessionParametersKHR(h265) size failed");
        return -1;
    }
    s->hdr_buf = malloc(sz);
    if (!s->hdr_buf) { snprintf(error, 256, "oom hdr_buf"); return -1; }
    if (s->get_enc_vsp(s->dev, &get_info, &fb, &sz, s->hdr_buf) != VK_SUCCESS) {
        snprintf(error, 256, "vkGetEncodedVideoSessionParametersKHR(h265) data failed");
        return -1;
    }
    s->hdr_len = sz;
    return 0;
}

PicoVkRaw *pico_vkraw_open(const char *drm_node, unsigned w, unsigned h, unsigned pad,
                           unsigned rotation, int codec_id, int fps, int kbps, int p010, char *error) {
    if ((codec_id != 1 && codec_id != 2) || (p010 && codec_id != 2)) {
        snprintf(error, 256, "unsupported raw Vulkan Video codec=%d p010=%d", codec_id, p010);
        return NULL;
    }
    PicoVkRaw *s = calloc(1, sizeof(*s));
    if (!s) { snprintf(error, 256, "oom"); return NULL; }
    s->codec_id = codec_id;
    s->p010 = p010 ? 1 : 0;
    s->pic_fmt = s->p010 ? VK_FORMAT_G10X6_B10X6R10X6_2PLANE_420_UNORM_3PACK16 : VK_FORMAT_G8_B8R8_2PLANE_420_UNORM;
    s->y_fmt = s->p010 ? VK_FORMAT_R16_UNORM : VK_FORMAT_R8_UNORM;
    s->uv_fmt = s->p010 ? VK_FORMAT_R16G16_UNORM : VK_FORMAT_R8G8_UNORM;
    s->fps = fps > 0 ? fps : 60;
    s->kbps = kbps > 0 ? kbps : 20000;
    s->rc_dirty = 1;
    s->rotation = rotation & 3u;
    s->active_w = w;
    s->active_h = h;
    s->out_w = w + pad;
    s->out_h = h;
    s->coded_w = (unsigned)align_up(s->out_w, 16);
    s->coded_h = (unsigned)align_up(s->out_h, 16);
    const char *async_env = getenv("PICO_VKRAW_ASYNC");
    s->async_mode = (async_env && strcmp(async_env, "1") == 0) ? 1 : 0;

    int64_t target_maj = -1, target_min = -1;
    if (drm_node && drm_node[0]) {
        struct stat st;
        if (stat(drm_node, &st) == 0) {
            target_maj = (int64_t)major(st.st_rdev);
            target_min = (int64_t)minor(st.st_rdev);
        }
    }

    s->loader = dlopen("libvulkan.so.1", RTLD_NOW | RTLD_LOCAL);
    if (!s->loader) s->loader = dlopen("libvulkan.so", RTLD_NOW | RTLD_LOCAL);
    if (!s->loader) { snprintf(error, 256, "libvulkan.so.1 unavailable"); goto fail; }
    s->gipa = (PFN_vkGetInstanceProcAddr)dlsym(s->loader, "vkGetInstanceProcAddr");
    if (!s->gipa) { snprintf(error, 256, "missing vkGetInstanceProcAddr"); goto fail; }

    PFN_vkCreateInstance create_inst = (PFN_vkCreateInstance)s->gipa(NULL, "vkCreateInstance");
    if (!create_inst) { snprintf(error, 256, "missing vkCreateInstance"); goto fail; }
    VkApplicationInfo app = {
        .sType = VK_STRUCTURE_TYPE_APPLICATION_INFO,
        .pApplicationName = "pico-connect-linux",
        .apiVersion = VK_API_VERSION_1_3,
    };
    const char *inst_exts[] = {VK_KHR_GET_PHYSICAL_DEVICE_PROPERTIES_2_EXTENSION_NAME};
    VkInstanceCreateInfo ici = {
        .sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
        .pApplicationInfo = &app,
        .enabledExtensionCount = 1,
        .ppEnabledExtensionNames = inst_exts,
    };
    if (create_inst(&ici, NULL, &s->inst) != VK_SUCCESS) {
        snprintf(error, 256, "vkCreateInstance failed");
        goto fail;
    }

#define ILOAD(sym) (PFN_##sym)s->gipa(s->inst, #sym)
    s->destroy_inst = (PFN_vkDestroyInstance)s->gipa(s->inst, "vkDestroyInstance");
    s->gdpa = (PFN_vkGetDeviceProcAddr)s->gipa(s->inst, "vkGetDeviceProcAddr");
    s->get_fmt_props2 = ILOAD(vkGetPhysicalDeviceFormatProperties2);
    PFN_vkEnumeratePhysicalDevices enum_pd = ILOAD(vkEnumeratePhysicalDevices);
    PFN_vkGetPhysicalDeviceProperties2 get_props2 = ILOAD(vkGetPhysicalDeviceProperties2);
    PFN_vkGetPhysicalDeviceFeatures2 get_feats2 = ILOAD(vkGetPhysicalDeviceFeatures2);
    PFN_vkGetPhysicalDeviceQueueFamilyProperties2 get_qf2 = ILOAD(vkGetPhysicalDeviceQueueFamilyProperties2);
    PFN_vkGetPhysicalDeviceMemoryProperties get_mp = ILOAD(vkGetPhysicalDeviceMemoryProperties);
    PFN_vkEnumerateDeviceExtensionProperties enum_ext = ILOAD(vkEnumerateDeviceExtensionProperties);
    PFN_vkCreateDevice create_dev = ILOAD(vkCreateDevice);
    PFN_vkGetPhysicalDeviceVideoCapabilitiesKHR get_vid_caps = ILOAD(vkGetPhysicalDeviceVideoCapabilitiesKHR);
    if (!enum_pd || !get_props2 || !get_feats2 || !get_qf2 || !get_mp || !enum_ext || !create_dev || !get_vid_caps || !s->gdpa) {
        snprintf(error, 256, "missing Vulkan 1.3 video instance procs");
        goto fail;
    }
#undef ILOAD

    const char *codec_ext = (s->codec_id == 2)
        ? VK_KHR_VIDEO_ENCODE_H265_EXTENSION_NAME
        : VK_KHR_VIDEO_ENCODE_H264_EXTENSION_NAME;
    VkVideoCodecOperationFlagBitsKHR codec_op = (s->codec_id == 2)
        ? VK_VIDEO_CODEC_OPERATION_ENCODE_H265_BIT_KHR
        : VK_VIDEO_CODEC_OPERATION_ENCODE_H264_BIT_KHR;

    uint32_t pd_count = 0;
    if (enum_pd(s->inst, &pd_count, NULL) != VK_SUCCESS || pd_count == 0) {
        snprintf(error, 256, "no Vulkan physical devices");
        goto fail;
    }
    VkPhysicalDevice *pds = calloc(pd_count, sizeof(*pds));
    enum_pd(s->inst, &pd_count, pds);

    int use_ir = 0;
    const char *ir_env = getenv("PICO_INTRA_REFRESH");
    int want_ir = (!ir_env || strcmp(ir_env, "0") != 0);
    VkVideoEncodeIntraRefreshModeFlagBitsKHR ir_mode = VK_VIDEO_ENCODE_INTRA_REFRESH_MODE_NONE_KHR;

    for (uint32_t i = 0; i < pd_count; i++) {
        uint32_t ec = 0;
        enum_ext(pds[i], NULL, &ec, NULL);
        VkExtensionProperties *ep = calloc(ec ? ec : 1, sizeof(*ep));
        enum_ext(pds[i], NULL, &ec, ep);
        int ok = has_ext(ep, ec, VK_KHR_VIDEO_QUEUE_EXTENSION_NAME)
            && has_ext(ep, ec, VK_KHR_VIDEO_ENCODE_QUEUE_EXTENSION_NAME)
            && has_ext(ep, ec, codec_ext)
            && has_ext(ep, ec, VK_EXT_EXTERNAL_MEMORY_DMA_BUF_EXTENSION_NAME)
            && has_ext(ep, ec, VK_EXT_IMAGE_DRM_FORMAT_MODIFIER_EXTENSION_NAME)
            && has_ext(ep, ec, VK_EXT_QUEUE_FAMILY_FOREIGN_EXTENSION_NAME)
            && has_ext(ep, ec, VK_KHR_EXTERNAL_SEMAPHORE_FD_EXTENSION_NAME);
        if (ok && target_maj >= 0 && has_ext(ep, ec, VK_EXT_PHYSICAL_DEVICE_DRM_EXTENSION_NAME)) {
            VkPhysicalDeviceDrmPropertiesEXT drm_p = {.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DRM_PROPERTIES_EXT};
            VkPhysicalDeviceProperties2 p2 = {.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2, .pNext = &drm_p};
            get_props2(pds[i], &p2);
            if (!drm_p.hasRender || drm_p.renderMajor != target_maj || drm_p.renderMinor != target_min) {
                ok = 0;
            }
        }
        if (ok) {
            s->phys = pds[i];
            use_ir = want_ir && has_ext(ep, ec, VK_KHR_VIDEO_ENCODE_INTRA_REFRESH_EXTENSION_NAME);
            free(ep);
            break;
        }
        free(ep);
    }
    free(pds);
    if (!s->phys) {
        snprintf(error, 256, "no matching GPU with raw %s", codec_ext);
        goto fail;
    }

    get_mp(s->phys, &s->mem_props);

    uint32_t qfc = 0;
    get_qf2(s->phys, &qfc, NULL);
    VkQueueFamilyProperties2 *qfp = calloc(qfc, sizeof(*qfp));
    VkQueueFamilyVideoPropertiesKHR *qvp = calloc(qfc, sizeof(*qvp));
    for (uint32_t i = 0; i < qfc; i++) {
        qvp[i].sType = VK_STRUCTURE_TYPE_QUEUE_FAMILY_VIDEO_PROPERTIES_KHR;
        qfp[i].sType = VK_STRUCTURE_TYPE_QUEUE_FAMILY_PROPERTIES_2;
        qfp[i].pNext = &qvp[i];
    }
    get_qf2(s->phys, &qfc, qfp);
    int comp_idx = -1, enc_idx = -1;
    for (uint32_t i = 0; i < qfc; i++) {
        if (comp_idx < 0 && (qfp[i].queueFamilyProperties.queueFlags & VK_QUEUE_COMPUTE_BIT)) comp_idx = (int)i;
        if (enc_idx < 0 && (qfp[i].queueFamilyProperties.queueFlags & VK_QUEUE_VIDEO_ENCODE_BIT_KHR)
            && (qvp[i].videoCodecOperations & codec_op)) {
            enc_idx = (int)i;
        }
    }
    free(qvp);
    free(qfp);
    if (comp_idx < 0 || enc_idx < 0) {
        snprintf(error, 256, "missing compute or video encode queue family for codec=%d", s->codec_id);
        goto fail;
    }
    s->comp_qf = (uint32_t)comp_idx;
    s->enc_qf = (uint32_t)enc_idx;

    s->h264_profile = (VkVideoEncodeH264ProfileInfoKHR){
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_PROFILE_INFO_KHR,
        .stdProfileIdc = STD_VIDEO_H264_PROFILE_IDC_HIGH,
    };
    s->h265_profile = (VkVideoEncodeH265ProfileInfoKHR){
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H265_PROFILE_INFO_KHR,
        .stdProfileIdc = s->p010 ? STD_VIDEO_H265_PROFILE_IDC_MAIN_10 : STD_VIDEO_H265_PROFILE_IDC_MAIN,
    };
    s->usage_info = (VkVideoEncodeUsageInfoKHR){
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_USAGE_INFO_KHR,
        .pNext = (s->codec_id == 2) ? (void *)&s->h265_profile : (void *)&s->h264_profile,
        .videoUsageHints = VK_VIDEO_ENCODE_USAGE_STREAMING_BIT_KHR,
        .videoContentHints = VK_VIDEO_ENCODE_CONTENT_RENDERED_BIT_KHR,
        .tuningMode = VK_VIDEO_ENCODE_TUNING_MODE_ULTRA_LOW_LATENCY_KHR,
    };
    VkVideoComponentBitDepthFlagsKHR depth = s->p010 ? VK_VIDEO_COMPONENT_BIT_DEPTH_10_BIT_KHR : VK_VIDEO_COMPONENT_BIT_DEPTH_8_BIT_KHR;
    s->profile = (VkVideoProfileInfoKHR){
        .sType = VK_STRUCTURE_TYPE_VIDEO_PROFILE_INFO_KHR,
        .pNext = &s->usage_info,
        .videoCodecOperation = codec_op,
        .chromaSubsampling = VK_VIDEO_CHROMA_SUBSAMPLING_420_BIT_KHR,
        .lumaBitDepth = depth,
        .chromaBitDepth = depth,
    };
    s->profile_list = (VkVideoProfileListInfoKHR){
        .sType = VK_STRUCTURE_TYPE_VIDEO_PROFILE_LIST_INFO_KHR,
        .profileCount = 1,
        .pProfiles = &s->profile,
    };

    VkVideoEncodeIntraRefreshCapabilitiesKHR ir_caps = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_INTRA_REFRESH_CAPABILITIES_KHR,
    };
    VkVideoEncodeH264CapabilitiesKHR h264_caps = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_CAPABILITIES_KHR,
        .pNext = use_ir ? &ir_caps : NULL,
    };
    VkVideoEncodeH265CapabilitiesKHR h265_caps = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H265_CAPABILITIES_KHR,
        .pNext = use_ir ? &ir_caps : NULL,
    };
    VkVideoEncodeCapabilitiesKHR enc_caps = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_CAPABILITIES_KHR,
        .pNext = (s->codec_id == 2) ? (void *)&h265_caps : (void *)&h264_caps,
    };
    VkVideoCapabilitiesKHR vcaps = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_CAPABILITIES_KHR,
        .pNext = &enc_caps,
    };
    if (get_vid_caps(s->phys, &s->profile, &vcaps) != VK_SUCCESS) {
        snprintf(error, 256, "vkGetPhysicalDeviceVideoCapabilitiesKHR(codec=%d p010=%d) failed", s->codec_id, s->p010);
        goto fail;
    }
    uint32_t gran_w = vcaps.pictureAccessGranularity.width ? vcaps.pictureAccessGranularity.width : 16;
    uint32_t gran_h = vcaps.pictureAccessGranularity.height ? vcaps.pictureAccessGranularity.height : 16;
    if (gran_w < 16) gran_w = 16;
    if (gran_h < 16) gran_h = 16;
    s->coded_w = (unsigned)align_up(s->out_w, gran_w);
    s->coded_h = (unsigned)align_up(s->out_h, gran_h);
    s->bs_offset_align = vcaps.minBitstreamBufferOffsetAlignment ? vcaps.minBitstreamBufferOffsetAlignment : 1;
    s->bs_size_align = vcaps.minBitstreamBufferSizeAlignment ? vcaps.minBitstreamBufferSizeAlignment : 1;
    s->bs_alloc_size = align_up(VKRAW_BS_SIZE, s->bs_size_align);

    if (use_ir) {
        VkPhysicalDeviceVideoEncodeIntraRefreshFeaturesKHR ir_f = {
            .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VIDEO_ENCODE_INTRA_REFRESH_FEATURES_KHR,
        };
        VkPhysicalDeviceFeatures2 f2 = {.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2, .pNext = &ir_f};
        get_feats2(s->phys, &f2);
        if (!ir_f.videoEncodeIntraRefresh || ir_caps.maxIntraRefreshCycleDuration < 4) {
            use_ir = 0;
        } else if (ir_caps.intraRefreshModes & VK_VIDEO_ENCODE_INTRA_REFRESH_MODE_BLOCK_ROW_BASED_BIT_KHR) {
            ir_mode = VK_VIDEO_ENCODE_INTRA_REFRESH_MODE_BLOCK_ROW_BASED_BIT_KHR;
        } else if (ir_caps.intraRefreshModes & VK_VIDEO_ENCODE_INTRA_REFRESH_MODE_PER_PICTURE_PARTITION_BIT_KHR) {
            ir_mode = VK_VIDEO_ENCODE_INTRA_REFRESH_MODE_PER_PICTURE_PARTITION_BIT_KHR;
        } else if (ir_caps.intraRefreshModes & VK_VIDEO_ENCODE_INTRA_REFRESH_MODE_BLOCK_BASED_BIT_KHR) {
            ir_mode = VK_VIDEO_ENCODE_INTRA_REFRESH_MODE_BLOCK_BASED_BIT_KHR;
        } else {
            use_ir = 0;
        }
    }

    float qprio = 1.0f;
    VkDeviceQueueCreateInfo qcis[2] = {
        {.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO, .queueFamilyIndex = s->comp_qf, .queueCount = 1, .pQueuePriorities = &qprio},
        {.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO, .queueFamilyIndex = s->enc_qf, .queueCount = 1, .pQueuePriorities = &qprio},
    };
    uint32_t nq = (s->comp_qf == s->enc_qf) ? 1u : 2u;

    const char *dev_exts[14];
    uint32_t nexts = 0;
    dev_exts[nexts++] = VK_KHR_VIDEO_QUEUE_EXTENSION_NAME;
    dev_exts[nexts++] = VK_KHR_VIDEO_ENCODE_QUEUE_EXTENSION_NAME;
    dev_exts[nexts++] = codec_ext;
    dev_exts[nexts++] = VK_KHR_EXTERNAL_MEMORY_EXTENSION_NAME;
    dev_exts[nexts++] = VK_KHR_EXTERNAL_MEMORY_FD_EXTENSION_NAME;
    dev_exts[nexts++] = VK_EXT_EXTERNAL_MEMORY_DMA_BUF_EXTENSION_NAME;
    dev_exts[nexts++] = VK_EXT_IMAGE_DRM_FORMAT_MODIFIER_EXTENSION_NAME;
    dev_exts[nexts++] = VK_EXT_QUEUE_FAMILY_FOREIGN_EXTENSION_NAME;
    dev_exts[nexts++] = VK_KHR_EXTERNAL_SEMAPHORE_EXTENSION_NAME;
    dev_exts[nexts++] = VK_KHR_EXTERNAL_SEMAPHORE_FD_EXTENSION_NAME;
    if (use_ir) dev_exts[nexts++] = VK_KHR_VIDEO_ENCODE_INTRA_REFRESH_EXTENSION_NAME;

    VkPhysicalDeviceVideoEncodeIntraRefreshFeaturesKHR dci_ir = {
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VIDEO_ENCODE_INTRA_REFRESH_FEATURES_KHR,
        .videoEncodeIntraRefresh = VK_TRUE,
    };
    VkDeviceCreateInfo dci = {
        .sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
        .pNext = use_ir ? &dci_ir : NULL,
        .queueCreateInfoCount = nq,
        .pQueueCreateInfos = qcis,
        .enabledExtensionCount = nexts,
        .ppEnabledExtensionNames = dev_exts,
    };
    if (create_dev(s->phys, &dci, NULL, &s->dev) != VK_SUCCESS) {
        snprintf(error, 256, "vkCreateDevice(raw vkvideo) failed");
        goto fail;
    }

#define DLOAD(field, sym) do { \
    s->field = (typeof(s->field))s->gdpa(s->dev, sym); \
    if (!s->field) { snprintf(error, 256, "missing %s", sym); goto fail; } \
} while (0)
    DLOAD(destroy_dev, "vkDestroyDevice");
    DLOAD(get_queue, "vkGetDeviceQueue");
    DLOAD(create_image, "vkCreateImage");
    DLOAD(destroy_image, "vkDestroyImage");
    DLOAD(get_img_req, "vkGetImageMemoryRequirements");
    DLOAD(get_fd_props, "vkGetMemoryFdPropertiesKHR");
    DLOAD(create_buf, "vkCreateBuffer");
    DLOAD(destroy_buf, "vkDestroyBuffer");
    DLOAD(get_buf_req, "vkGetBufferMemoryRequirements");
    DLOAD(alloc_mem, "vkAllocateMemory");
    DLOAD(free_mem, "vkFreeMemory");
    DLOAD(bind_img_mem, "vkBindImageMemory");
    DLOAD(bind_buf_mem, "vkBindBufferMemory");
    DLOAD(map_mem, "vkMapMemory");
    DLOAD(unmap_mem, "vkUnmapMemory");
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
    DLOAD(create_pipes, "vkCreateComputePipelines");
    DLOAD(destroy_pipe, "vkDestroyPipeline");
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
    DLOAD(import_sem_fd, "vkImportSemaphoreFdKHR");
    DLOAD(queue_submit, "vkQueueSubmit");
    DLOAD(dev_wait_idle, "vkDeviceWaitIdle");
    DLOAD(create_qp, "vkCreateQueryPool");
    DLOAD(destroy_qp, "vkDestroyQueryPool");
    DLOAD(cmd_reset_qp, "vkCmdResetQueryPool");
    DLOAD(cmd_begin_qp, "vkCmdBeginQuery");
    DLOAD(cmd_end_qp, "vkCmdEndQuery");
    DLOAD(get_qp_results, "vkGetQueryPoolResults");
    DLOAD(create_vs, "vkCreateVideoSessionKHR");
    DLOAD(destroy_vs, "vkDestroyVideoSessionKHR");
    DLOAD(get_vs_mem_req, "vkGetVideoSessionMemoryRequirementsKHR");
    DLOAD(bind_vs_mem, "vkBindVideoSessionMemoryKHR");
    DLOAD(create_vsp, "vkCreateVideoSessionParametersKHR");
    DLOAD(destroy_vsp, "vkDestroyVideoSessionParametersKHR");
    DLOAD(get_enc_vsp, "vkGetEncodedVideoSessionParametersKHR");
    DLOAD(cmd_begin_vc, "vkCmdBeginVideoCodingKHR");
    DLOAD(cmd_end_vc, "vkCmdEndVideoCodingKHR");
    DLOAD(cmd_control_vc, "vkCmdControlVideoCodingKHR");
    DLOAD(cmd_encode, "vkCmdEncodeVideoKHR");
#undef DLOAD

    s->get_queue(s->dev, s->comp_qf, 0, &s->comp_queue);
    s->get_queue(s->dev, s->enc_qf, 0, &s->enc_queue);

    VkVideoEncodeSessionIntraRefreshCreateInfoKHR vs_ir = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_SESSION_INTRA_REFRESH_CREATE_INFO_KHR,
        .intraRefreshMode = ir_mode,
    };
    VkVideoSessionCreateInfoKHR vsci = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_SESSION_CREATE_INFO_KHR,
        .pNext = use_ir ? &vs_ir : NULL,
        .queueFamilyIndex = s->enc_qf,
        .flags = VK_VIDEO_SESSION_CREATE_ALLOW_ENCODE_PARAMETER_OPTIMIZATIONS_BIT_KHR,
        .pVideoProfile = &s->profile,
        .pictureFormat = s->pic_fmt,
        .maxCodedExtent = {s->coded_w, s->coded_h},
        .referencePictureFormat = s->pic_fmt,
        .maxDpbSlots = 2,
        .maxActiveReferencePictures = 1,
        .pStdHeaderVersion = &vcaps.stdHeaderVersion,
    };
    if (s->create_vs(s->dev, &vsci, NULL, &s->session) != VK_SUCCESS) {
        if (use_ir) {
            use_ir = 0;
            vsci.pNext = NULL;
            if (s->create_vs(s->dev, &vsci, NULL, &s->session) != VK_SUCCESS) {
                vsci.flags = 0;
                if (s->create_vs(s->dev, &vsci, NULL, &s->session) != VK_SUCCESS) {
                    snprintf(error, 256, "vkCreateVideoSessionKHR failed");
                    goto fail;
                }
            }
        } else {
            vsci.flags = 0;
            if (s->create_vs(s->dev, &vsci, NULL, &s->session) != VK_SUCCESS) {
                snprintf(error, 256, "vkCreateVideoSessionKHR failed");
                goto fail;
            }
        }
    }
    if (use_ir) {
        uint32_t cyc = (uint32_t)(s->fps / 2);
        if (cyc < 16) cyc = 16;
        if (cyc > 60) cyc = 60;
        if (cyc > ir_caps.maxIntraRefreshCycleDuration) cyc = ir_caps.maxIntraRefreshCycleDuration;
        s->ir_cycle = cyc;
        s->intra_refresh_active = 1;
    }

    uint32_t mr_count = 0;
    s->get_vs_mem_req(s->dev, s->session, &mr_count, NULL);
    if (mr_count > 0) {
        VkVideoSessionMemoryRequirementsKHR *mr = calloc(mr_count, sizeof(*mr));
        VkBindVideoSessionMemoryInfoKHR *bm = calloc(mr_count, sizeof(*bm));
        s->vs_mems = calloc(mr_count, sizeof(*s->vs_mems));
        s->vs_mem_count = mr_count;
        for (uint32_t i = 0; i < mr_count; i++) {
            mr[i].sType = VK_STRUCTURE_TYPE_VIDEO_SESSION_MEMORY_REQUIREMENTS_KHR;
        }
        s->get_vs_mem_req(s->dev, s->session, &mr_count, mr);
        for (uint32_t i = 0; i < mr_count; i++) {
            int mt = find_mem(&s->mem_props, mr[i].memoryRequirements.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
            if (mt < 0) mt = find_mem(&s->mem_props, mr[i].memoryRequirements.memoryTypeBits, 0);
            VkMemoryAllocateInfo mai = {
                .sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
                .allocationSize = mr[i].memoryRequirements.size,
                .memoryTypeIndex = (uint32_t)mt,
            };
            if (mt < 0 || s->alloc_mem(s->dev, &mai, NULL, &s->vs_mems[i]) != VK_SUCCESS) {
                free(mr); free(bm);
                snprintf(error, 256, "alloc video session mem failed");
                goto fail;
            }
            bm[i] = (VkBindVideoSessionMemoryInfoKHR){
                .sType = VK_STRUCTURE_TYPE_BIND_VIDEO_SESSION_MEMORY_INFO_KHR,
                .memoryBindIndex = mr[i].memoryBindIndex,
                .memory = s->vs_mems[i],
                .memoryOffset = 0,
                .memorySize = mr[i].memoryRequirements.size,
            };
        }
        VkResult br = s->bind_vs_mem(s->dev, s->session, mr_count, bm);
        free(mr); free(bm);
        if (br != VK_SUCCESS) {
            snprintf(error, 256, "vkBindVideoSessionMemoryKHR failed: %d", (int)br);
            goto fail;
        }
    }

    if (s->codec_id == 2) {
        if (init_h265_params(s, &h265_caps, error) < 0) goto fail;
    } else {
        if (init_h264_params(s, error) < 0) goto fail;
    }

    // Shared 2-layer DPB image.
    VkImageCreateInfo dpb_ci = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
        .pNext = &s->profile_list,
        .imageType = VK_IMAGE_TYPE_2D,
        .format = s->pic_fmt,
        .extent = {s->coded_w, s->coded_h, 1},
        .mipLevels = 1,
        .arrayLayers = 2,
        .samples = VK_SAMPLE_COUNT_1_BIT,
        .tiling = VK_IMAGE_TILING_OPTIMAL,
        .usage = VK_IMAGE_USAGE_VIDEO_ENCODE_DPB_BIT_KHR,
        .sharingMode = VK_SHARING_MODE_EXCLUSIVE,
        .initialLayout = VK_IMAGE_LAYOUT_UNDEFINED,
    };
    if (s->create_image(s->dev, &dpb_ci, NULL, &s->dpb_img) != VK_SUCCESS) {
        snprintf(error, 256, "vkCreateImage(raw DPB) failed");
        goto fail;
    }
    VkMemoryRequirements dreq = {0};
    s->get_img_req(s->dev, s->dpb_img, &dreq);
    int dmt = find_mem(&s->mem_props, dreq.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
    VkMemoryAllocateInfo dmai = {.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, .allocationSize = dreq.size, .memoryTypeIndex = (uint32_t)dmt};
    if (dmt < 0 || s->alloc_mem(s->dev, &dmai, NULL, &s->dpb_mem) != VK_SUCCESS ||
        s->bind_img_mem(s->dev, s->dpb_img, s->dpb_mem, 0) != VK_SUCCESS) {
        snprintf(error, 256, "alloc/bind raw DPB failed");
        goto fail;
    }
    for (uint32_t i = 0; i < 2; i++) {
        VkImageViewCreateInfo dv = {
            .sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO, .image = s->dpb_img, .viewType = VK_IMAGE_VIEW_TYPE_2D,
            .format = s->pic_fmt, .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, i, 1},
        };
        if (s->create_view(s->dev, &dv, NULL, &s->dpb_views[i]) != VK_SUCCESS) {
            snprintf(error, 256, "vkCreateImageView(raw DPB) failed");
            goto fail;
        }
    }
    s->dpb_layout = VK_IMAGE_LAYOUT_UNDEFINED;

    // Shared compute pipeline (bgra_to_nv12_img.comp or bgra_to_p010_img.comp).
    VkSamplerCreateInfo sci = {
        .sType = VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO,
        .magFilter = VK_FILTER_LINEAR, .minFilter = VK_FILTER_LINEAR,
        .mipmapMode = VK_SAMPLER_MIPMAP_MODE_NEAREST,
        .addressModeU = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
        .addressModeV = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
        .addressModeW = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
        .maxLod = 1.0f,
    };
    if (s->create_sampler(s->dev, &sci, NULL, &s->sampler) != VK_SUCCESS) goto fail;
    VkDescriptorSetLayoutBinding bindings[3] = {
        {0, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, 1, VK_SHADER_STAGE_COMPUTE_BIT, NULL},
        {1, VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, 1, VK_SHADER_STAGE_COMPUTE_BIT, NULL},
        {2, VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, 1, VK_SHADER_STAGE_COMPUTE_BIT, NULL},
    };
    VkDescriptorSetLayoutCreateInfo dsl_ci = {.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO, .bindingCount = 3, .pBindings = bindings};
    if (s->create_dsl(s->dev, &dsl_ci, NULL, &s->dsl) != VK_SUCCESS) goto fail;
    VkPushConstantRange pcr = {.stageFlags = VK_SHADER_STAGE_COMPUTE_BIT, .size = sizeof(RawPushParams)};
    VkPipelineLayoutCreateInfo pl_ci = {.sType = VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO, .setLayoutCount = 1, .pSetLayouts = &s->dsl, .pushConstantRangeCount = 1, .pPushConstantRanges = &pcr};
    if (s->create_pl(s->dev, &pl_ci, NULL, &s->pl) != VK_SUCCESS) goto fail;
    VkShaderModuleCreateInfo sm_ci = {
        .sType = VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO,
        .codeSize = s->p010 ? sizeof(kBgToP010ImgSpv) : sizeof(kBgToNv12ImgSpv),
        .pCode = s->p010 ? kBgToP010ImgSpv : kBgToNv12ImgSpv,
    };
    if (s->create_shader(s->dev, &sm_ci, NULL, &s->shader) != VK_SUCCESS) goto fail;
    VkComputePipelineCreateInfo pipe_ci = {
        .sType = VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO,
        .stage = {.sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO, .stage = VK_SHADER_STAGE_COMPUTE_BIT, .module = s->shader, .pName = "main"},
        .layout = s->pl,
    };
    if (s->create_pipes(s->dev, VK_NULL_HANDLE, 1, &pipe_ci, NULL, &s->pipe) != VK_SUCCESS) goto fail;
    VkDescriptorPoolSize psizes[2] = {
        {VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, VKRAW_SLOTS},
        {VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, VKRAW_SLOTS * 2},
    };
    VkDescriptorPoolCreateInfo dp_ci = {.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO, .maxSets = VKRAW_SLOTS, .poolSizeCount = 2, .pPoolSizes = psizes};
    if (s->create_dp(s->dev, &dp_ci, NULL, &s->dp) != VK_SUCCESS) goto fail;

    VkCommandPoolCreateInfo cp0 = {.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO, .flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT, .queueFamilyIndex = s->comp_qf};
    VkCommandPoolCreateInfo cp1 = {.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO, .flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT, .queueFamilyIndex = s->enc_qf};
    if (s->create_cp(s->dev, &cp0, NULL, &s->comp_cp) != VK_SUCCESS ||
        s->create_cp(s->dev, &cp1, NULL, &s->enc_cp) != VK_SUCCESS) goto fail;

    uint32_t qf_pair[2] = {s->comp_qf, s->enc_qf};
    for (int i = 0; i < VKRAW_SLOTS; i++) {
        RawFrameSlot *sl = &s->slots[i];
        VkImageCreateInfo src_ci = {
            .sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
            .pNext = &s->profile_list,
            .flags = VK_IMAGE_CREATE_MUTABLE_FORMAT_BIT | VK_IMAGE_CREATE_EXTENDED_USAGE_BIT,
            .imageType = VK_IMAGE_TYPE_2D,
            .format = s->pic_fmt,
            .extent = {s->coded_w, s->coded_h, 1},
            .mipLevels = 1,
            .arrayLayers = 1,
            .samples = VK_SAMPLE_COUNT_1_BIT,
            .tiling = VK_IMAGE_TILING_OPTIMAL,
            .usage = VK_IMAGE_USAGE_VIDEO_ENCODE_SRC_BIT_KHR | VK_IMAGE_USAGE_STORAGE_BIT,
            .sharingMode = (nq > 1) ? VK_SHARING_MODE_CONCURRENT : VK_SHARING_MODE_EXCLUSIVE,
            .queueFamilyIndexCount = (nq > 1) ? 2u : 0u,
            .pQueueFamilyIndices = (nq > 1) ? qf_pair : NULL,
            .initialLayout = VK_IMAGE_LAYOUT_UNDEFINED,
        };
        if (s->create_image(s->dev, &src_ci, NULL, &sl->src_img) != VK_SUCCESS) {
            snprintf(error, 256, "vkCreateImage(raw src) failed");
            goto fail;
        }
        VkMemoryRequirements sreq = {0};
        s->get_img_req(s->dev, sl->src_img, &sreq);
        int smt = find_mem(&s->mem_props, sreq.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
        VkMemoryAllocateInfo smai = {.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, .allocationSize = sreq.size, .memoryTypeIndex = (uint32_t)smt};
        if (smt < 0 || s->alloc_mem(s->dev, &smai, NULL, &sl->src_mem) != VK_SUCCESS ||
            s->bind_img_mem(s->dev, sl->src_img, sl->src_mem, 0) != VK_SUCCESS) {
            snprintf(error, 256, "alloc/bind raw src failed");
            goto fail;
        }
        VkImageViewCreateInfo sv_full = {
            .sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO, .image = sl->src_img, .viewType = VK_IMAGE_VIEW_TYPE_2D,
            .format = s->pic_fmt, .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
        };
        VkImageViewCreateInfo sv_y = {
            .sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO, .image = sl->src_img, .viewType = VK_IMAGE_VIEW_TYPE_2D,
            .format = s->y_fmt, .subresourceRange = {VK_IMAGE_ASPECT_PLANE_0_BIT, 0, 1, 0, 1},
        };
        VkImageViewCreateInfo sv_uv = {
            .sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO, .image = sl->src_img, .viewType = VK_IMAGE_VIEW_TYPE_2D,
            .format = s->uv_fmt, .subresourceRange = {VK_IMAGE_ASPECT_PLANE_1_BIT, 0, 1, 0, 1},
        };
        if (s->create_view(s->dev, &sv_full, NULL, &sl->src_view_full) != VK_SUCCESS ||
            s->create_view(s->dev, &sv_y, NULL, &sl->src_view_y) != VK_SUCCESS ||
            s->create_view(s->dev, &sv_uv, NULL, &sl->src_view_uv) != VK_SUCCESS) {
            snprintf(error, 256, "vkCreateImageView(raw src) failed");
            goto fail;
        }
        sl->src_layout = VK_IMAGE_LAYOUT_UNDEFINED;

        VkBufferCreateInfo bci = {
            .sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
            .pNext = &s->profile_list,
            .size = s->bs_alloc_size,
            .usage = VK_BUFFER_USAGE_VIDEO_ENCODE_DST_BIT_KHR,
            .sharingMode = VK_SHARING_MODE_EXCLUSIVE,
        };
        if (s->create_buf(s->dev, &bci, NULL, &sl->bs_buf) != VK_SUCCESS) {
            snprintf(error, 256, "vkCreateBuffer(bitstream) failed");
            goto fail;
        }
        VkMemoryRequirements breq = {0};
        s->get_buf_req(s->dev, sl->bs_buf, &breq);
        int bmt = find_mem(&s->mem_props, breq.memoryTypeBits,
                           VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT |
                           VK_MEMORY_PROPERTY_HOST_CACHED_BIT);
        if (bmt < 0) {
            bmt = find_mem(&s->mem_props, breq.memoryTypeBits,
                           VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT);
        }
        VkMemoryAllocateInfo bmai = {.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, .allocationSize = breq.size, .memoryTypeIndex = (uint32_t)bmt};
        if (bmt < 0 || s->alloc_mem(s->dev, &bmai, NULL, &sl->bs_mem) != VK_SUCCESS ||
            s->bind_buf_mem(s->dev, sl->bs_buf, sl->bs_mem, 0) != VK_SUCCESS ||
            s->map_mem(s->dev, sl->bs_mem, 0, s->bs_alloc_size, 0, (void **)&sl->bs_mapped) != VK_SUCCESS) {
            snprintf(error, 256, "alloc/map bitstream buffer failed");
            goto fail;
        }

        VkDescriptorSetAllocateInfo ds_ai = {.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO, .descriptorPool = s->dp, .descriptorSetCount = 1, .pSetLayouts = &s->dsl};
        if (s->alloc_ds(s->dev, &ds_ai, &sl->ds) != VK_SUCCESS) goto fail;
        VkDescriptorImageInfo yi = {.imageView = sl->src_view_y, .imageLayout = VK_IMAGE_LAYOUT_GENERAL};
        VkDescriptorImageInfo uvi = {.imageView = sl->src_view_uv, .imageLayout = VK_IMAGE_LAYOUT_GENERAL};
        VkWriteDescriptorSet writes[2] = {
            {.sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, .dstSet = sl->ds, .dstBinding = 1, .descriptorCount = 1, .descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, .pImageInfo = &yi},
            {.sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, .dstSet = sl->ds, .dstBinding = 2, .descriptorCount = 1, .descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, .pImageInfo = &uvi},
        };
        s->update_ds(s->dev, 2, writes, 0, NULL);

        VkCommandBufferAllocateInfo cba0 = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO, .commandPool = s->comp_cp, .level = VK_COMMAND_BUFFER_LEVEL_PRIMARY, .commandBufferCount = 1};
        VkCommandBufferAllocateInfo cba1 = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO, .commandPool = s->enc_cp, .level = VK_COMMAND_BUFFER_LEVEL_PRIMARY, .commandBufferCount = 1};
        if (s->alloc_cb(s->dev, &cba0, &sl->comp_cb) != VK_SUCCESS ||
            s->alloc_cb(s->dev, &cba1, &sl->enc_cb) != VK_SUCCESS) goto fail;

        VkSemaphoreCreateInfo sem_ci = {.sType = VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO};
        VkFenceCreateInfo f_ci = {.sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO};
        if (s->create_sem(s->dev, &sem_ci, NULL, &sl->acquire_sem) != VK_SUCCESS ||
            s->create_sem(s->dev, &sem_ci, NULL, &sl->comp_done_sem) != VK_SUCCESS ||
            s->create_fence(s->dev, &f_ci, NULL, &sl->comp_fence) != VK_SUCCESS ||
            s->create_fence(s->dev, &f_ci, NULL, &sl->enc_fence) != VK_SUCCESS) goto fail;

        VkQueryPoolVideoEncodeFeedbackCreateInfoKHR qpf = {
            .sType = VK_STRUCTURE_TYPE_QUERY_POOL_VIDEO_ENCODE_FEEDBACK_CREATE_INFO_KHR,
            .pNext = &s->profile,
            .encodeFeedbackFlags = VK_VIDEO_ENCODE_FEEDBACK_BITSTREAM_BUFFER_OFFSET_BIT_KHR |
                                   VK_VIDEO_ENCODE_FEEDBACK_BITSTREAM_BYTES_WRITTEN_BIT_KHR,
        };
        VkQueryPoolCreateInfo qpi = {
            .sType = VK_STRUCTURE_TYPE_QUERY_POOL_CREATE_INFO,
            .pNext = &qpf,
            .queryType = VK_QUERY_TYPE_VIDEO_ENCODE_FEEDBACK_KHR,
            .queryCount = 1,
        };
        if (s->create_qp(s->dev, &qpi, NULL, &sl->query_pool) != VK_SUCCESS) {
            snprintf(error, 256, "vkCreateQueryPool(VIDEO_ENCODE_FEEDBACK) failed");
            goto fail;
        }
    }

    return s;
fail:
    if (!error[0]) snprintf(error, 256, "raw Vulkan Video init failed");
    pico_vkraw_close(s);
    return NULL;
}

static RawDmabufEntry *raw_import_dmabuf(PicoVkRaw *s, unsigned num_planes,
                                         const int fds[4], const unsigned strides[4],
                                         const unsigned offsets[4], unsigned src_w, unsigned src_h,
                                         uint32_t drm_fourcc, uint64_t modifier, char *error) {
    VkFormat fmt = drm_to_vk_rgb(drm_fourcc);
    if (fmt == VK_FORMAT_UNDEFINED || num_planes == 0 || num_planes > 4) {
        snprintf(error, 256, "unsupported DMA-BUF format");
        return NULL;
    }
    struct stat st0 = {0};
    if (fds[0] < 0 || fstat(fds[0], &st0) != 0) {
        snprintf(error, 256, "DMA-BUF fstat failed");
        return NULL;
    }
    for (int i = 0; i < VKRAW_DMABUF_CACHE; i++) {
        RawDmabufEntry *e = &s->dmabuf_cache[i];
        if (e->image && e->dev == (uint64_t)st0.st_dev && e->ino == (uint64_t)st0.st_ino &&
            e->w == src_w && e->h == src_h && e->fourcc == drm_fourcc &&
            e->modifier == modifier && e->num_planes == num_planes) {
            return e;
        }
    }
    RawDmabufEntry *e = &s->dmabuf_cache[s->dmabuf_lru++ % VKRAW_DMABUF_CACHE];
    if (e->view || e->image || e->mem) {
        // Ensure no in-flight compute/encode slot still references this imported image
        // without clearing enc_in_flight (which harvest_slot still needs to read back).
        for (int i = 0; i < VKRAW_SLOTS; i++) {
            RawFrameSlot *sl = &s->slots[i];
            if (sl->enc_in_flight &&
                s->wait_fences(s->dev, 1, &sl->enc_fence, VK_TRUE, UINT64_MAX) != VK_SUCCESS) {
                snprintf(error, 256, "vkWaitForFences(dmabuf evict enc) failed");
                return NULL;
            }
            if (sl->comp_submitted &&
                s->wait_fences(s->dev, 1, &sl->comp_fence, VK_TRUE, UINT64_MAX) != VK_SUCCESS) {
                snprintf(error, 256, "vkWaitForFences(dmabuf evict comp) failed");
                return NULL;
            }
        }
    }
    if (e->view) s->destroy_view(s->dev, e->view, NULL);
    if (e->image) s->destroy_image(s->dev, e->image, NULL);
    if (e->mem) s->free_mem(s->dev, e->mem, NULL);
    memset(e, 0, sizeof(*e));

    VkSubresourceLayout layouts[4] = {0};
    for (unsigned p = 0; p < num_planes; p++) {
        layouts[p].offset = offsets[p];
        layouts[p].rowPitch = strides[p];
    }
    int dup_fd = fcntl(fds[0], F_DUPFD_CLOEXEC, 0);
    if (dup_fd < 0) { snprintf(error, 256, "fcntl dup failed"); return NULL; }
    VkImageDrmFormatModifierExplicitCreateInfoEXT mci = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_EXPLICIT_CREATE_INFO_EXT,
        .drmFormatModifier = modifier,
        .drmFormatModifierPlaneCount = num_planes,
        .pPlaneLayouts = layouts,
    };
    VkExternalMemoryImageCreateInfo eci = {
        .sType = VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO,
        .pNext = &mci,
        .handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
    };
    VkImageCreateInfo ici = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
        .pNext = &eci,
        .imageType = VK_IMAGE_TYPE_2D,
        .format = fmt,
        .extent = {src_w, src_h, 1},
        .mipLevels = 1, .arrayLayers = 1, .samples = VK_SAMPLE_COUNT_1_BIT,
        .tiling = VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT,
        .usage = VK_IMAGE_USAGE_SAMPLED_BIT,
        .sharingMode = VK_SHARING_MODE_EXCLUSIVE,
        .initialLayout = VK_IMAGE_LAYOUT_UNDEFINED,
    };
    if (s->create_image(s->dev, &ici, NULL, &e->image) != VK_SUCCESS) {
        close(dup_fd); snprintf(error, 256, "vkCreateImage(raw dmabuf) failed"); return NULL;
    }
    VkMemoryRequirements req = {0};
    s->get_img_req(s->dev, e->image, &req);
    VkMemoryFdPropertiesKHR fp = {.sType = VK_STRUCTURE_TYPE_MEMORY_FD_PROPERTIES_KHR};
    if (s->get_fd_props(s->dev, VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT, dup_fd, &fp) != VK_SUCCESS) {
        close(dup_fd); s->destroy_image(s->dev, e->image, NULL); e->image = VK_NULL_HANDLE;
        snprintf(error, 256, "vkGetMemoryFdPropertiesKHR failed"); return NULL;
    }
    uint32_t bits = req.memoryTypeBits & fp.memoryTypeBits;
    int mt = find_mem(&s->mem_props, bits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
    if (mt < 0) mt = find_mem(&s->mem_props, bits, 0);
    VkImportMemoryFdInfoKHR imp = {.sType = VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR, .handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT, .fd = dup_fd};
    VkMemoryDedicatedAllocateInfo ded = {.sType = VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO, .pNext = &imp, .image = e->image};
    VkMemoryAllocateInfo mai = {.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, .pNext = &ded, .allocationSize = req.size, .memoryTypeIndex = (uint32_t)mt};
    if (mt < 0 || s->alloc_mem(s->dev, &mai, NULL, &e->mem) != VK_SUCCESS) {
        close(dup_fd); s->destroy_image(s->dev, e->image, NULL); e->image = VK_NULL_HANDLE;
        snprintf(error, 256, "vkAllocateMemory(raw dmabuf) failed"); return NULL;
    }
    if (s->bind_img_mem(s->dev, e->image, e->mem, 0) != VK_SUCCESS) {
        s->free_mem(s->dev, e->mem, NULL); s->destroy_image(s->dev, e->image, NULL);
        e->image = VK_NULL_HANDLE; e->mem = VK_NULL_HANDLE;
        snprintf(error, 256, "vkBindImageMemory(raw dmabuf) failed"); return NULL;
    }
    VkImageViewCreateInfo iv = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO, .image = e->image, .viewType = VK_IMAGE_VIEW_TYPE_2D,
        .format = fmt, .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
    };
    if (s->create_view(s->dev, &iv, NULL, &e->view) != VK_SUCCESS) {
        s->free_mem(s->dev, e->mem, NULL); s->destroy_image(s->dev, e->image, NULL);
        e->image = VK_NULL_HANDLE; e->mem = VK_NULL_HANDLE;
        snprintf(error, 256, "vkCreateImageView(raw dmabuf) failed"); return NULL;
    }
    e->dev = (uint64_t)st0.st_dev;
    e->ino = (uint64_t)st0.st_ino;
    e->w = src_w; e->h = src_h; e->fourcc = drm_fourcc; e->modifier = modifier; e->num_planes = num_planes;
    e->layout = VK_IMAGE_LAYOUT_UNDEFINED;
    return e;
}

static int harvest_slot(PicoVkRaw *s, uint32_t slot, const uint8_t **data, int64_t *pts, char *error) {
    RawFrameSlot *sl = &s->slots[slot];
    if (!sl->enc_in_flight) return 0;
    if (s->wait_fences(s->dev, 1, &sl->enc_fence, VK_TRUE, UINT64_MAX) != VK_SUCCESS) {
        sl->enc_in_flight = 0;
        snprintf(error, 256, "vkWaitForFences(enc) failed");
        return -1;
    }
    sl->enc_in_flight = 0;
    uint32_t results[3] = {0};
    VkResult qr = s->get_qp_results(s->dev, sl->query_pool, 0, 1, sizeof(results), results, sizeof(results),
                                    VK_QUERY_RESULT_WAIT_BIT | VK_QUERY_RESULT_WITH_STATUS_BIT_KHR);
    if (qr != VK_SUCCESS || results[2] == 0 || results[1] == 0) {
        snprintf(error, 256, "video encode feedback query failed qr=%d offset=%u bytes=%u status=%u",
                 (int)qr, results[0], results[1], results[2]);
        return -1;
    }
    uint32_t off = results[0], bytes = results[1];
    if ((uint64_t)off + bytes > s->bs_alloc_size) {
        snprintf(error, 256, "bitstream overflow off=%u bytes=%u", off, bytes);
        return -1;
    }
    *pts = sl->enc_pts;
    if (sl->enc_is_idr && s->hdr_len > 0) {
        size_t need = s->hdr_len + bytes;
        if (need > s->out_cap) {
            uint8_t *nbuf = realloc(s->out_buf, need);
            if (!nbuf) { snprintf(error, 256, "oom out_buf"); return -1; }
            s->out_buf = nbuf;
            s->out_cap = need;
        }
        memcpy(s->out_buf, s->hdr_buf, s->hdr_len);
        memcpy(s->out_buf + s->hdr_len, sl->bs_mapped + off, bytes);
        *data = s->out_buf;
        return (int)need;
    }
    *data = sl->bs_mapped + off;
    return (int)bytes;
}

static int submit_encode_slot(PicoVkRaw *s, uint32_t slot, int idr, int wait_comp, char *error) {
    RawFrameSlot *sl = &s->slots[slot];
    int is_idr = (idr || !s->dpb_valid) ? 1 : 0;
    uint32_t cur_slot = is_idr ? 0u : (s->frame_num & 1u);
    uint32_t ref_slot = cur_slot ^ 1u;
    uint32_t fn = is_idr ? 0u : (s->frame_num & 15u);
    uint32_t ref_fn = (s->frame_num > 0) ? ((s->frame_num - 1u) & 15u) : 0u;
    int32_t poc = is_idr ? 0 : (int32_t)(s->gop_count & 255u);
    int32_t ref_poc = (s->gop_count > 0) ? (int32_t)((s->gop_count - 1u) & 255u) : 0;

    s->reset_fences(s->dev, 1, &sl->enc_fence);
    s->reset_cb(sl->enc_cb, 0);
    VkCommandBufferBeginInfo bi = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO, .flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT};
    if (s->begin_cb(sl->enc_cb, &bi) != VK_SUCCESS) {
        snprintf(error, 256, "vkBeginCommandBuffer(enc) failed");
        return -1;
    }

    VkImageMemoryBarrier bars[2] = {0};
    uint32_t nb = 0;
    bars[nb++] = (VkImageMemoryBarrier){
        .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
        .srcAccessMask = VK_ACCESS_MEMORY_WRITE_BIT,
        .dstAccessMask = VK_ACCESS_MEMORY_READ_BIT,
        .oldLayout = sl->src_layout,
        .newLayout = VK_IMAGE_LAYOUT_VIDEO_ENCODE_SRC_KHR,
        .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
        .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
        .image = sl->src_img,
        .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
    };
    if (s->dpb_layout == VK_IMAGE_LAYOUT_UNDEFINED) {
        bars[nb++] = (VkImageMemoryBarrier){
            .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
            .oldLayout = VK_IMAGE_LAYOUT_UNDEFINED,
            .newLayout = VK_IMAGE_LAYOUT_VIDEO_ENCODE_DPB_KHR,
            .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
            .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
            .image = s->dpb_img,
            .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 2},
        };
        s->dpb_layout = VK_IMAGE_LAYOUT_VIDEO_ENCODE_DPB_KHR;
    }
    s->cmd_barrier(sl->enc_cb, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, 0, 0, NULL, 0, NULL, nb, bars);
    sl->src_layout = VK_IMAGE_LAYOUT_VIDEO_ENCODE_SRC_KHR;

    // dpb_views[i] are single-layer 2D views already selecting layer i, so baseArrayLayer is 0.
    VkVideoPictureResourceInfoKHR cur_pic = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_PICTURE_RESOURCE_INFO_KHR,
        .codedOffset = {0, 0},
        .codedExtent = {s->coded_w, s->coded_h},
        .baseArrayLayer = 0,
        .imageViewBinding = s->dpb_views[cur_slot],
    };
    VkVideoPictureResourceInfoKHR ref_pic = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_PICTURE_RESOURCE_INFO_KHR,
        .codedOffset = {0, 0},
        .codedExtent = {s->coded_w, s->coded_h},
        .baseArrayLayer = 0,
        .imageViewBinding = s->dpb_views[ref_slot],
    };
    VkVideoPictureResourceInfoKHR src_pic = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_PICTURE_RESOURCE_INFO_KHR,
        .codedOffset = {0, 0},
        .codedExtent = {s->coded_w, s->coded_h},
        .baseArrayLayer = 0,
        .imageViewBinding = sl->src_view_full,
    };

    // H.264 per-frame structs
    StdVideoEncodeH264ReferenceInfo h264_setup_std_ref = {
        .primary_pic_type = is_idr ? STD_VIDEO_H264_PICTURE_TYPE_IDR : STD_VIDEO_H264_PICTURE_TYPE_P,
        .FrameNum = fn,
        .PicOrderCnt = (int32_t)(fn * 2u),
    };
    VkVideoEncodeH264DpbSlotInfoKHR h264_setup_dpb = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_DPB_SLOT_INFO_KHR,
        .pStdReferenceInfo = &h264_setup_std_ref,
    };
    StdVideoEncodeH264ReferenceInfo h264_ref_std_ref = {
        .primary_pic_type = s->last_was_idr ? STD_VIDEO_H264_PICTURE_TYPE_IDR : STD_VIDEO_H264_PICTURE_TYPE_P,
        .FrameNum = ref_fn,
        .PicOrderCnt = (int32_t)(ref_fn * 2u),
    };
    VkVideoEncodeH264DpbSlotInfoKHR h264_ref_dpb = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_DPB_SLOT_INFO_KHR,
        .pStdReferenceInfo = &h264_ref_std_ref,
    };

    // H.265 per-frame structs
    StdVideoEncodeH265ReferenceInfo h265_setup_std_ref = {
        .pic_type = is_idr ? STD_VIDEO_H265_PICTURE_TYPE_IDR : STD_VIDEO_H265_PICTURE_TYPE_P,
        .PicOrderCntVal = poc,
    };
    VkVideoEncodeH265DpbSlotInfoKHR h265_setup_dpb = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H265_DPB_SLOT_INFO_KHR,
        .pStdReferenceInfo = &h265_setup_std_ref,
    };
    StdVideoEncodeH265ReferenceInfo h265_ref_std_ref = {
        .pic_type = s->last_was_idr ? STD_VIDEO_H265_PICTURE_TYPE_IDR : STD_VIDEO_H265_PICTURE_TYPE_P,
        .PicOrderCntVal = ref_poc,
    };
    VkVideoEncodeH265DpbSlotInfoKHR h265_ref_dpb = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H265_DPB_SLOT_INFO_KHR,
        .pStdReferenceInfo = &h265_ref_std_ref,
    };

    void *setup_dpb_ptr = (s->codec_id == 2) ? (void *)&h265_setup_dpb : (void *)&h264_setup_dpb;
    void *ref_dpb_ptr = (s->codec_id == 2) ? (void *)&h265_ref_dpb : (void *)&h264_ref_dpb;

    VkVideoReferenceSlotInfoKHR setup_slot = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_REFERENCE_SLOT_INFO_KHR,
        .pNext = setup_dpb_ptr,
        .slotIndex = (int32_t)cur_slot,
        .pPictureResource = &cur_pic,
    };
    VkVideoReferenceSlotInfoKHR ref_slot_info = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_REFERENCE_SLOT_INFO_KHR,
        .pNext = ref_dpb_ptr,
        .slotIndex = (int32_t)ref_slot,
        .pPictureResource = &ref_pic,
    };

    VkVideoReferenceSlotInfoKHR begin_slots[2];
    uint32_t nbegin = 0;
    VkVideoReferenceSlotInfoKHR setup_begin = setup_slot;
    setup_begin.slotIndex = -1;
    begin_slots[nbegin++] = setup_begin;
    if (!is_idr) begin_slots[nbegin++] = ref_slot_info;

    // vkCmdResetQueryPool MUST be recorded outside a video coding scope.
    s->cmd_reset_qp(sl->enc_cb, sl->query_pool, 0, 1);

    VkVideoBeginCodingInfoKHR vbegin = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_BEGIN_CODING_INFO_KHR,
        .videoSession = s->session,
        .videoSessionParameters = s->params,
        .referenceSlotCount = nbegin,
        .pReferenceSlots = begin_slots,
    };
    s->cmd_begin_vc(sl->enc_cb, &vbegin);

    if (s->rc_dirty) {
        VkVideoEncodeH264RateControlLayerInfoKHR h264_rcl = {
            .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_RATE_CONTROL_LAYER_INFO_KHR,
        };
        VkVideoEncodeH265RateControlLayerInfoKHR h265_rcl = {
            .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H265_RATE_CONTROL_LAYER_INFO_KHR,
        };
        VkVideoEncodeRateControlLayerInfoKHR rcl = {
            .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_RATE_CONTROL_LAYER_INFO_KHR,
            .pNext = (s->codec_id == 2) ? (void *)&h265_rcl : (void *)&h264_rcl,
            .averageBitrate = (uint64_t)s->kbps * 1000ull,
            .maxBitrate = (uint64_t)s->kbps * 1000ull,
            .frameRateNumerator = (uint32_t)s->fps,
            .frameRateDenominator = 1,
        };
        VkVideoEncodeH264RateControlInfoKHR h264_rc = {
            .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_RATE_CONTROL_INFO_KHR,
            .gopFrameCount = s->intra_refresh_active ? 0u : (uint32_t)(s->fps * 4),
            .idrPeriod = s->intra_refresh_active ? 0u : (uint32_t)(s->fps * 4),
            .consecutiveBFrameCount = 0,
            .temporalLayerCount = 1,
        };
        VkVideoEncodeH265RateControlInfoKHR h265_rc = {
            .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H265_RATE_CONTROL_INFO_KHR,
            .gopFrameCount = s->intra_refresh_active ? 0u : (uint32_t)(s->fps * 4),
            .idrPeriod = s->intra_refresh_active ? 0u : (uint32_t)(s->fps * 4),
            .consecutiveBFrameCount = 0,
            .subLayerCount = 1,
        };
        VkVideoEncodeRateControlInfoKHR rc = {
            .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_RATE_CONTROL_INFO_KHR,
            .pNext = (s->codec_id == 2) ? (void *)&h265_rc : (void *)&h264_rc,
            .rateControlMode = VK_VIDEO_ENCODE_RATE_CONTROL_MODE_CBR_BIT_KHR,
            .layerCount = 1,
            .pLayers = &rcl,
            .virtualBufferSizeInMs = 100,
            .initialVirtualBufferSizeInMs = 50,
        };
        VkVideoCodingControlFlagsKHR cflags = VK_VIDEO_CODING_CONTROL_ENCODE_RATE_CONTROL_BIT_KHR;
        if (!s->dpb_valid) cflags |= VK_VIDEO_CODING_CONTROL_RESET_BIT_KHR;
        VkVideoCodingControlInfoKHR cci = {
            .sType = VK_STRUCTURE_TYPE_VIDEO_CODING_CONTROL_INFO_KHR,
            .pNext = &rc,
            .flags = cflags,
        };
        s->cmd_control_vc(sl->enc_cb, &cci);
        s->rc_dirty = 0;
    }

    s->cmd_begin_qp(sl->enc_cb, sl->query_pool, 0, 0);

    // H.264 picture info
    StdVideoEncodeH264SliceHeader h264_slice_hdr = {
        .slice_type = is_idr ? STD_VIDEO_H264_SLICE_TYPE_I : STD_VIDEO_H264_SLICE_TYPE_P,
        .disable_deblocking_filter_idc = STD_VIDEO_H264_DISABLE_DEBLOCKING_FILTER_IDC_DISABLED,
    };
    VkVideoEncodeH264NaluSliceInfoKHR h264_slice_info = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_NALU_SLICE_INFO_KHR,
        .pStdSliceHeader = &h264_slice_hdr,
    };
    StdVideoEncodeH264ReferenceListsInfo h264_reflists = {0};
    for (uint32_t i = 0; i < STD_VIDEO_H264_MAX_NUM_LIST_REF; i++) {
        h264_reflists.RefPicList0[i] = STD_VIDEO_H264_NO_REFERENCE_PICTURE;
        h264_reflists.RefPicList1[i] = STD_VIDEO_H264_NO_REFERENCE_PICTURE;
    }
    if (!is_idr) {
        h264_reflists.num_ref_idx_l0_active_minus1 = 0;
        h264_reflists.RefPicList0[0] = (uint8_t)ref_slot;
    }
    StdVideoEncodeH264PictureInfo h264_std_pic = {
        .flags = {
            .IdrPicFlag = is_idr ? 1u : 0u,
            .is_reference = 1u,
        },
        .seq_parameter_set_id = 0,
        .pic_parameter_set_id = 0,
        .idr_pic_id = is_idr ? (s->idr_pic_id++) : 0u,
        .primary_pic_type = is_idr ? STD_VIDEO_H264_PICTURE_TYPE_IDR : STD_VIDEO_H264_PICTURE_TYPE_P,
        .frame_num = fn,
        .PicOrderCnt = (int32_t)(fn * 2u),
        .pRefLists = &h264_reflists,
    };
    VkVideoEncodeH264PictureInfoKHR h264_pic = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_PICTURE_INFO_KHR,
        .naluSliceEntryCount = 1,
        .pNaluSliceEntries = &h264_slice_info,
        .pStdPictureInfo = &h264_std_pic,
    };

    // H.265 picture info
    StdVideoEncodeH265SliceSegmentHeader h265_slice_hdr = {
        .flags = {
            .first_slice_segment_in_pic_flag = 1,
            .slice_sao_luma_flag = 0,
            .slice_sao_chroma_flag = 0,
        },
        .slice_type = is_idr ? STD_VIDEO_H265_SLICE_TYPE_I : STD_VIDEO_H265_SLICE_TYPE_P,
        .MaxNumMergeCand = 5,
    };
    VkVideoEncodeH265NaluSliceSegmentInfoKHR h265_slice_info = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H265_NALU_SLICE_SEGMENT_INFO_KHR,
        .pStdSliceSegmentHeader = &h265_slice_hdr,
    };
    StdVideoEncodeH265ReferenceListsInfo h265_reflists = {0};
    for (uint32_t i = 0; i < STD_VIDEO_H265_MAX_NUM_LIST_REF; i++) {
        h265_reflists.RefPicList0[i] = STD_VIDEO_H265_NO_REFERENCE_PICTURE;
        h265_reflists.RefPicList1[i] = STD_VIDEO_H265_NO_REFERENCE_PICTURE;
    }
    if (!is_idr) {
        h265_reflists.num_ref_idx_l0_active_minus1 = 0;
        h265_reflists.RefPicList0[0] = (uint8_t)ref_slot;
    }
    StdVideoH265ShortTermRefPicSet st_rps = {
        .num_negative_pics = 1,
        .num_positive_pics = 0,
        .used_by_curr_pic_flag = 1,
        .used_by_curr_pic_s0_flag = 1,
        .delta_poc_s0_minus1 = {0},
    };
    StdVideoEncodeH265PictureInfo h265_std_pic = {
        .flags = {
            .is_reference = 1u,
            .IrapPicFlag = is_idr ? 1u : 0u,
            .pic_output_flag = 1u,
            .short_term_ref_pic_set_sps_flag = 0u,
        },
        .pic_type = is_idr ? STD_VIDEO_H265_PICTURE_TYPE_IDR : STD_VIDEO_H265_PICTURE_TYPE_P,
        .sps_video_parameter_set_id = 0,
        .pps_seq_parameter_set_id = 0,
        .pps_pic_parameter_set_id = 0,
        .short_term_ref_pic_set_idx = 0,
        .PicOrderCntVal = poc,
        .TemporalId = 0,
        .pRefLists = &h265_reflists,
        .pShortTermRefPicSet = &st_rps,
    };
    VkVideoEncodeH265PictureInfoKHR h265_pic = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H265_PICTURE_INFO_KHR,
        .naluSliceSegmentEntryCount = 1,
        .pNaluSliceSegmentEntries = &h265_slice_info,
        .pStdPictureInfo = &h265_std_pic,
    };

    void *codec_pic_ptr = (s->codec_id == 2) ? (void *)&h265_pic : (void *)&h264_pic;

    uint32_t ir_idx = (s->ir_cycle > 0 && s->gop_count > 0) ? ((s->gop_count - 1u) % s->ir_cycle) : 0u;
    VkVideoEncodeIntraRefreshInfoKHR ir_info = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_INTRA_REFRESH_INFO_KHR,
        .intraRefreshCycleDuration = s->ir_cycle,
        .intraRefreshIndex = ir_idx,
    };
    VkVideoReferenceIntraRefreshInfoKHR ref_ir = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_REFERENCE_INTRA_REFRESH_INFO_KHR,
        .dirtyIntraRefreshRegions = s->prev_dirty_regions,
    };
    int use_ir_frame = (s->intra_refresh_active && !is_idr && s->ir_cycle > 0);
    if (use_ir_frame) {
        ir_info.pNext = codec_pic_ptr;
        ref_slot_info.pNext = &ref_ir;
        ref_ir.pNext = ref_dpb_ptr;
    }

    VkVideoEncodeInfoKHR enc_info = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_INFO_KHR,
        .pNext = use_ir_frame ? (void *)&ir_info : codec_pic_ptr,
        .dstBuffer = sl->bs_buf,
        .dstBufferOffset = 0,
        .dstBufferRange = s->bs_alloc_size,
        .srcPictureResource = src_pic,
        .pSetupReferenceSlot = &setup_slot,
        .referenceSlotCount = is_idr ? 0u : 1u,
        .pReferenceSlots = is_idr ? NULL : &ref_slot_info,
    };
    s->cmd_encode(sl->enc_cb, &enc_info);
    s->cmd_end_qp(sl->enc_cb, sl->query_pool, 0);

    VkVideoEndCodingInfoKHR vend = {.sType = VK_STRUCTURE_TYPE_VIDEO_END_CODING_INFO_KHR};
    s->cmd_end_vc(sl->enc_cb, &vend);

    VkResult end_rc = s->end_cb(sl->enc_cb);
    if (end_rc != VK_SUCCESS) {
        snprintf(error, 256, "vkEndCommandBuffer(enc codec=%d) failed: %d", s->codec_id, (int)end_rc);
        return -1;
    }

    VkPipelineStageFlags wait_stage = VK_PIPELINE_STAGE_ALL_COMMANDS_BIT;
    VkSubmitInfo sub = {
        .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
        .waitSemaphoreCount = wait_comp ? 1u : 0u,
        .pWaitSemaphores = wait_comp ? &sl->comp_done_sem : NULL,
        .pWaitDstStageMask = wait_comp ? &wait_stage : NULL,
        .commandBufferCount = 1,
        .pCommandBuffers = &sl->enc_cb,
    };
    if (s->queue_submit(s->enc_queue, 1, &sub, sl->enc_fence) != VK_SUCCESS) {
        snprintf(error, 256, "vkQueueSubmit(enc) failed");
        return -1;
    }

    sl->enc_in_flight = 1;
    sl->enc_is_idr = is_idr;
    sl->enc_pts = s->pts++;
    s->dpb_valid = 1;
    s->cached_valid = 1;
    s->last_slot = slot;
    s->last_was_idr = is_idr;
    if (is_idr) {
        s->prev_dirty_regions = 0;
    } else if (use_ir_frame) {
        s->prev_dirty_regions = (ir_idx + 1u < s->ir_cycle) ? (s->ir_cycle - 1u - ir_idx) : 0u;
    } else {
        s->prev_dirty_regions = 0;
    }
    s->frame_num = is_idr ? 1u : (s->frame_num + 1u);
    s->gop_count = is_idr ? 1u : (s->gop_count + 1u);
    return 0;
}

int pico_vkraw_flush(PicoVkRaw *s, const uint8_t **data, int64_t *pts, char *error) {
    if (!s || !data || !pts) { snprintf(error, 256, "invalid args"); return -1; }
    uint32_t oldest = s->slot_idx & 1u;
    if (s->slots[oldest].enc_in_flight) return harvest_slot(s, oldest, data, pts, error);
    uint32_t other = oldest ^ 1u;
    if (s->slots[other].enc_in_flight) return harvest_slot(s, other, data, pts, error);
    return 0;
}

int pico_vkraw_encode_dmabuf(PicoVkRaw *s, unsigned num_planes,
                             const int fds[4], const unsigned strides[4],
                             const unsigned offsets[4], unsigned src_w, unsigned src_h,
                             uint32_t drm_fourcc, uint64_t modifier, int kbps, int idr,
                             const uint8_t **data, int64_t *pts, char *error) {
    if (!s || !fds || !strides || !offsets) { snprintf(error, 256, "invalid args"); return -1; }
    if (kbps > 0 && kbps != s->kbps) { s->kbps = kbps; s->rc_dirty = 1; }
    RawDmabufEntry *src = raw_import_dmabuf(s, num_planes, fds, strides, offsets, src_w, src_h, drm_fourcc, modifier, error);
    if (!src) return -1;

    uint32_t slot = s->slot_idx & 1u;
    RawFrameSlot *sl = &s->slots[slot];
    // Wait on this slot's previous compute/encode only before reusing it.
    if (sl->enc_in_flight) {
        if (s->wait_fences(s->dev, 1, &sl->enc_fence, VK_TRUE, UINT64_MAX) != VK_SUCCESS) {
            snprintf(error, 256, "vkWaitForFences(slot enc reuse) failed");
            return -1;
        }
        sl->enc_in_flight = 0;
    }
    if (sl->comp_submitted) {
        s->wait_fences(s->dev, 1, &sl->comp_fence, VK_TRUE, UINT64_MAX);
        sl->comp_submitted = 0;
    }

    VkDescriptorImageInfo si = {.sampler = s->sampler, .imageView = src->view, .imageLayout = VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL};
    VkWriteDescriptorSet w0 = {.sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, .dstSet = sl->ds, .dstBinding = 0, .descriptorCount = 1, .descriptorType = VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, .pImageInfo = &si};
    s->update_ds(s->dev, 1, &w0, 0, NULL);

    int wait_acq = 0;
    if (sl->acquire_sem && s->import_sem_fd) {
        struct pico_vkraw_export_sync_file ex = {.flags = PICO_RAW_DMA_BUF_SYNC_READ, .fd = -1};
        if (ioctl(fds[0], PICO_RAW_DMA_BUF_IOCTL_EXPORT_SYNC_FILE, &ex) == 0 && ex.fd >= 0) {
            VkImportSemaphoreFdInfoKHR imp = {
                .sType = VK_STRUCTURE_TYPE_IMPORT_SEMAPHORE_FD_INFO_KHR,
                .semaphore = sl->acquire_sem,
                .flags = VK_SEMAPHORE_IMPORT_TEMPORARY_BIT,
                .handleType = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT,
                .fd = ex.fd,
            };
            if (s->import_sem_fd(s->dev, &imp) == VK_SUCCESS) wait_acq = 1;
            else close(ex.fd);
        }
    }

    s->reset_fences(s->dev, 1, &sl->comp_fence);
    s->reset_cb(sl->comp_cb, 0);
    VkCommandBufferBeginInfo bi = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO, .flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT};
    s->begin_cb(sl->comp_cb, &bi);
    VkImageMemoryBarrier bars[2] = {
        {
            .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
            .dstAccessMask = VK_ACCESS_SHADER_READ_BIT,
            .oldLayout = src->layout,
            .newLayout = VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
            .srcQueueFamilyIndex = VK_QUEUE_FAMILY_FOREIGN_EXT,
            .dstQueueFamilyIndex = s->comp_qf,
            .image = src->image,
            .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
        },
        {
            .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
            .dstAccessMask = VK_ACCESS_SHADER_WRITE_BIT,
            .oldLayout = sl->src_layout,
            .newLayout = VK_IMAGE_LAYOUT_GENERAL,
            .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
            .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
            .image = sl->src_img,
            .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
        },
    };
    s->cmd_barrier(sl->comp_cb, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, 0, 0, NULL, 0, NULL, 2, bars);
    s->cmd_bind_pipe(sl->comp_cb, VK_PIPELINE_BIND_POINT_COMPUTE, s->pipe);
    s->cmd_bind_ds(sl->comp_cb, VK_PIPELINE_BIND_POINT_COMPUTE, s->pl, 0, 1, &sl->ds, 0, NULL);
    RawPushParams push = {
        .dst_w = s->active_w,
        .dst_h = s->active_h,
        .padded_w = s->coded_w,
        .padded_h = s->coded_h,
        .rotation = s->rotation,
        .swap_rb = 0,
        .limited = 1,
    };
    s->cmd_push(sl->comp_cb, s->pl, VK_SHADER_STAGE_COMPUTE_BIT, 0, sizeof(push), &push);
    s->cmd_dispatch(sl->comp_cb, (s->coded_w + 15u) / 16u, (s->coded_h + 15u) / 16u, 1);
    VkImageMemoryBarrier rel = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
        .srcAccessMask = VK_ACCESS_SHADER_READ_BIT,
        .oldLayout = VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
        .newLayout = VK_IMAGE_LAYOUT_GENERAL,
        .srcQueueFamilyIndex = s->comp_qf,
        .dstQueueFamilyIndex = VK_QUEUE_FAMILY_FOREIGN_EXT,
        .image = src->image,
        .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
    };
    s->cmd_barrier(sl->comp_cb, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, 0, 0, NULL, 0, NULL, 1, &rel);
    src->layout = VK_IMAGE_LAYOUT_GENERAL;
    sl->src_layout = VK_IMAGE_LAYOUT_GENERAL;
    s->end_cb(sl->comp_cb);

    VkPipelineStageFlags ws = VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT;
    VkSubmitInfo sub = {
        .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
        .waitSemaphoreCount = wait_acq ? 1u : 0u,
        .pWaitSemaphores = wait_acq ? &sl->acquire_sem : NULL,
        .pWaitDstStageMask = wait_acq ? &ws : NULL,
        .commandBufferCount = 1,
        .pCommandBuffers = &sl->comp_cb,
        .signalSemaphoreCount = 1,
        .pSignalSemaphores = &sl->comp_done_sem,
    };
    if (s->queue_submit(s->comp_queue, 1, &sub, sl->comp_fence) != VK_SUCCESS) {
        snprintf(error, 256, "vkQueueSubmit(comp) failed");
        return -1;
    }
    sl->comp_submitted = 1;

    if (submit_encode_slot(s, slot, idr, 1, error) < 0) {
        return -1;
    }
    s->slot_idx = (slot + 1u) & 1u;

    if (s->async_mode) {
        uint32_t prev = slot ^ 1u;
        if (s->slots[prev].enc_in_flight) {
            return harvest_slot(s, prev, data, pts, error);
        }
        return 0;
    }
    return harvest_slot(s, slot, data, pts, error);
}

int pico_vkraw_repeat_cached(PicoVkRaw *s, int idr, const uint8_t **data, int64_t *pts, char *error) {
    if (!s || !s->cached_valid) { snprintf(error, 256, "no cached frame"); return -1; }
    uint32_t slot = s->last_slot;
    RawFrameSlot *sl = &s->slots[slot];
    if (sl->enc_in_flight) {
        if (s->wait_fences(s->dev, 1, &sl->enc_fence, VK_TRUE, UINT64_MAX) != VK_SUCCESS) {
            snprintf(error, 256, "vkWaitForFences(cached) failed");
            return -1;
        }
        sl->enc_in_flight = 0;
    }
    if (submit_encode_slot(s, slot, idr, 0, error) < 0) return -1;
    return harvest_slot(s, slot, data, pts, error);
}
