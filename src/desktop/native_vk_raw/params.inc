// Included by native_vk_raw.c.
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
    VkVideoEncodeQualityLevelInfoKHR ql = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_QUALITY_LEVEL_INFO_KHR,
        .pNext = &h264_spci,
        .qualityLevel = 0,
    };
    VkVideoSessionParametersCreateInfoKHR spci = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_SESSION_PARAMETERS_CREATE_INFO_KHR,
        .pNext = s->quality_level_supported ? (void *)&ql : (void *)&h264_spci,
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
    VkVideoEncodeQualityLevelInfoKHR ql = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_QUALITY_LEVEL_INFO_KHR,
        .pNext = &h265_spci,
        .qualityLevel = 0,
    };
    VkVideoSessionParametersCreateInfoKHR spci = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_SESSION_PARAMETERS_CREATE_INFO_KHR,
        .pNext = s->quality_level_supported ? (void *)&ql : (void *)&h265_spci,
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

