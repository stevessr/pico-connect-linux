// Out-of-line LinuxDirectModeVulkan method definitions (aadt_pipeline.inc).
// Included at the bottom of direct_mode_vulkan.inc inside the anonymous namespace.

bool LinuxDirectModeVulkan::ImportOpaqueFdImageLocked(vr::SharedTextureHandle_t handle, int& fd, uint32_t w, uint32_t h,
                               VkFormat fmt, uint32_t pid, ImportedTex* out) {
    VkExternalMemoryImageCreateInfo ext_info{};
    ext_info.sType = VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO;
    ext_info.handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT;

    VkImageCreateInfo ici{};
    ici.sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO;
    ici.pNext = &ext_info;
    ici.imageType = VK_IMAGE_TYPE_2D;
    ici.format = fmt;
    ici.extent = {w, h, 1};
    ici.mipLevels = 1;
    ici.arrayLayers = 1;
    ici.samples = VK_SAMPLE_COUNT_1_BIT;
    ici.tiling = VK_IMAGE_TILING_OPTIMAL;
    ici.usage = VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_SAMPLED_BIT |
                VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT;
    ici.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
    ici.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;

    VkImage img = VK_NULL_HANDLE;
    if (pfn_create_image_(device_, &ici, nullptr, &img) != VK_SUCCESS) {
        return false;
    }

    VkMemoryRequirements req{};
    pfn_get_img_mem_reqs_(device_, img, &req);
    uint32_t mem_type = FindMemoryType(req.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
    if (mem_type == UINT32_MAX) {
        mem_type = FindMemoryType(req.memoryTypeBits, 0);
    }
    if (mem_type == UINT32_MAX) {
        pfn_destroy_image_(device_, img, nullptr);
        return false;
    }

    // Dedicated allocation is critical on NVIDIA proprietary drivers for OPAQUE_FD images!
    VkMemoryDedicatedAllocateInfo ded_info{};
    ded_info.sType = VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO;
    ded_info.image = img;

    VkImportMemoryFdInfoKHR imp_info{};
    imp_info.sType = VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR;
    imp_info.pNext = &ded_info;
    imp_info.handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT;
    imp_info.fd = fd;

    VkMemoryAllocateInfo mai{};
    mai.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
    mai.pNext = &imp_info;
    mai.allocationSize = req.size;
    mai.memoryTypeIndex = mem_type;

    VkDeviceMemory mem = VK_NULL_HANDLE;
    if (pfn_alloc_mem_(device_, &mai, nullptr, &mem) != VK_SUCCESS) {
        pfn_destroy_image_(device_, img, nullptr);
        return false;
    }
    // Vulkan now owns `fd` — clear caller's handle so it can never be double-closed!
    fd = -1;

    if (pfn_bind_img_mem_(device_, img, mem, 0) != VK_SUCCESS) {
        pfn_free_mem_(device_, mem, nullptr);
        pfn_destroy_image_(device_, img, nullptr);
        return false;
    }

    out->handle = handle;
    out->image = img;
    out->memory = mem;
    out->width = w;
    out->height = h;
    out->format = fmt;
    out->pid = pid;
    return true;
}

void LinuxDirectModeVulkan::DestroySingleTextureLocked(vr::SharedTextureHandle_t h) {
    if (h == 0) return;
    uint64_t sem_h = steamvr_sync_.ForgetTexture(h);
    if (sem_h != 0) {
        DestroyTimelineSemLocked(sem_h);
    }
    auto it = textures_.find(h);
    if (it != textures_.end()) {
        dp_out_.NotifyImportedImageDestroyed(it->second.image);
        DestroyStreamEyeViewLocked(it->second.image);
        if (it->second.sync_fd >= 0) {
            ::close(it->second.sync_fd);
            it->second.sync_fd = -1;
        }
        if (device_) {
            if (it->second.image && pfn_destroy_image_)
                pfn_destroy_image_(device_, it->second.image, nullptr);
            if (it->second.memory && pfn_free_mem_)
                pfn_free_mem_(device_, it->second.memory, nullptr);
        }
        textures_.erase(it);
    }
    if (auto* ipc = vr::VRIPCResourceManager()) {
        ipc->UnrefResource(h);
    }
}

void LinuxDirectModeVulkan::DestroyAllTexturesLocked() {
    auto* ipc = vr::VRIPCResourceManager();
    for (auto& [h, tex] : textures_) {
        dp_out_.NotifyImportedImageDestroyed(tex.image);
        DestroyStreamEyeViewLocked(tex.image);
        if (tex.sync_fd >= 0) {
            ::close(tex.sync_fd);
            tex.sync_fd = -1;
        }
        if (device_) {
            if (tex.image && pfn_destroy_image_) pfn_destroy_image_(device_, tex.image, nullptr);
            if (tex.memory && pfn_free_mem_) pfn_free_mem_(device_, tex.memory, nullptr);
        }
        if (ipc && h != 0) {
            ipc->UnrefResource(h);
        }
    }
    textures_.clear();
    swap_sets_.clear();
}

void LinuxDirectModeVulkan::EnsurePipelineCacheLocked() {
    if(!perf_cache_enabled_ || perf_pipeline_cache_ || !pfn_create_pipeline_cache_ ||
        !pfn_get_pipeline_cache_ || !pfn_destroy_pipeline_cache_)return;
    // Vulkan's version-one cache header identifies compatible driver data.
    const auto& p=perf_device_props_;
    char name[96];
    std::snprintf(name,sizeof(name),"/vr-pipeline-%08x-%08x-%08x.bin",p.vendorID,p.deviceID,p.driverVersion);
    pipeline_cache_path_=GetDataDir()+name;
    auto bytes=pico_nv12::ReadCache(pipeline_cache_path_,16u*1024u*1024u);
    if(bytes.size()>=32) {
        uint32_t v[4]{};std::memcpy(v,bytes.data(),sizeof(v));
        if(v[0]<32||v[0]>bytes.size()||v[1]!=VK_PIPELINE_CACHE_HEADER_VERSION_ONE||
           v[2]!=p.vendorID||v[3]!=p.deviceID||
           std::memcmp(bytes.data()+16,p.pipelineCacheUUID,VK_UUID_SIZE)!=0)bytes.clear();
    } else bytes.clear();
    VkPipelineCacheCreateInfo ci{VK_STRUCTURE_TYPE_PIPELINE_CACHE_CREATE_INFO};
    ci.initialDataSize=bytes.size();ci.pInitialData=bytes.empty()?nullptr:bytes.data();
    if(pfn_create_pipeline_cache_(device_,&ci,nullptr,&perf_pipeline_cache_)!=VK_SUCCESS) {
        perf_pipeline_cache_=VK_NULL_HANDLE;ci.initialDataSize=0;ci.pInitialData=nullptr;
        if(pfn_create_pipeline_cache_(device_,&ci,nullptr,&perf_pipeline_cache_)!=VK_SUCCESS)
            perf_pipeline_cache_=VK_NULL_HANDLE;
    }
}

void LinuxDirectModeVulkan::SavePipelineCacheLocked() {
    if(!perf_pipeline_cache_)return;
    size_t bytes=0;
    if(pfn_get_pipeline_cache_(device_,perf_pipeline_cache_,&bytes,nullptr)==VK_SUCCESS &&
       bytes>0 && bytes<=16u*1024u*1024u) {
        std::vector<uint8_t> blob(bytes);
        if(pfn_get_pipeline_cache_(device_,perf_pipeline_cache_,&bytes,blob.data())==VK_SUCCESS)
            pico_nv12::WriteCache(pipeline_cache_path_,blob.data(),bytes);
    }
    pfn_destroy_pipeline_cache_(device_,perf_pipeline_cache_,nullptr);
    perf_pipeline_cache_=VK_NULL_HANDLE;
}

void LinuxDirectModeVulkan::LoadTileCacheLocked() {
    if(!autotune_tiles_)return;
    const auto& p=perf_device_props_;
    uint64_t fingerprint=pico_nv12::CacheHash(p.pipelineCacheUUID,VK_UUID_SIZE);
    if(has_uuid_)fingerprint=pico_nv12::CacheHash(vk_uuid_,16,fingerprint);
    const uint32_t flags[]{p.vendorID,p.deviceID,p.driverVersion,
        uint32_t(fused_primary_wide_),uint32_t(fused_half_active_),uint32_t(fused_warp_active_),
        uint32_t(fused_merge_taps_),uint32_t(fused_anisotropic_),uint32_t(fused_lut_pipe_!=VK_NULL_HANDLE)};
    fingerprint=pico_nv12::CacheHash(flags,sizeof(flags),fingerprint);
    // Binary content invalidates prior measurements after shader changes.
    const auto hash=[&](const void* ptr,size_t bytes){fingerprint=pico_nv12::CacheHash(ptr,bytes,fingerprint);};
    hash(kStreamAadtNv12Spv,kStreamAadtNv12SpvSize);
    hash(kStreamAadtNv12WideSpv,kStreamAadtNv12WideSpvSize);
    hash(kStreamAadtNv12LutSpv,kStreamAadtNv12LutSpvSize);
    hash(kStreamAadtNv12HalfSpv,kStreamAadtNv12HalfSpvSize);
    hash(kStreamAadtNv12HalfWideSpv,kStreamAadtNv12HalfWideSpvSize);
    hash(kStreamAadtNv12WarpSpv,kStreamAadtNv12WarpSpvSize);
    hash(kStreamAadtNv12WarpWideSpv,kStreamAadtNv12WarpWideSpvSize);
    hash(kStreamAadtNv12HalfWarpSpv,kStreamAadtNv12HalfWarpSpvSize);
    hash(kStreamAadtNv12HalfWarpWideSpv,kStreamAadtNv12HalfWarpWideSpvSize);
    if(!perf_options_.tune_cache){tile_cache_.Load("",fingerprint);return;}
    char name[64];std::snprintf(name,sizeof(name),"/vr-tune-%016llx.bin",static_cast<unsigned long long>(fingerprint));
    tile_cache_.Load(GetDataDir()+name,fingerprint);
}

VkPipeline LinuxDirectModeVulkan::SelectFusedPipelineLocked(uint32_t layers,uint32_t mode) const {
    if(layers==1 && mode<3 && fused_mode_pipes_[mode])return fused_mode_pipes_[mode];
    return layers==1 && fused_single_pipe_?fused_single_pipe_:fused_pipe_;
}

VkPipeline LinuxDirectModeVulkan::SelectFusedVariantLocked(uint32_t mode,unsigned variant) const {
    if(mode>=3 || variant<1 || variant>3)return VK_NULL_HANDLE;
    // Require the same specialization for every candidate.
    return fused_mode_pipes_[mode]?fused_alt_mode_pipes_[variant-1][mode]:
        fused_single_pipe_?fused_alt_single_pipe_[variant-1]:VK_NULL_HANDLE;
}

unsigned LinuxDirectModeVulkan::FusedVariantMaskLocked(uint32_t mode) const {
    unsigned mask=1;
    for(unsigned i=1;i<4;++i)if(SelectFusedVariantLocked(mode,i))mask|=1u<<i;
    return mask;
}

void LinuxDirectModeVulkan::DestroyFusedNv12Locked() {
    for(auto& row:fused_alt_mode_pipes_)for(auto& p:row) {if(p)pfn_destroy_pipe_(device_,p,nullptr);p=VK_NULL_HANDLE;}
    for(auto& p:fused_alt_single_pipe_) {if(p)pfn_destroy_pipe_(device_,p,nullptr);p=VK_NULL_HANDLE;}
    tile_cache_.Save();
    tile_tuner_.Reset();tile_tune_key_={};
    for(auto& p:fused_mode_pipes_) {if(p)pfn_destroy_pipe_(device_,p,nullptr);p=VK_NULL_HANDLE;}
    if(fused_lut_pipe_)pfn_destroy_pipe_(device_,fused_lut_pipe_,nullptr);
    fused_lut_pipe_=VK_NULL_HANDLE;
    if (fused_single_pipe_) pfn_destroy_pipe_(device_, fused_single_pipe_, nullptr);
    if (fused_pipe_) pfn_destroy_pipe_(device_, fused_pipe_, nullptr);
    if (fused_layout_) pfn_destroy_pipe_layout_(device_, fused_layout_, nullptr);
    if (fused_pool_) pfn_destroy_desc_pool_(device_, fused_pool_, nullptr);
    if (fused_dsl_) pfn_destroy_dsl_(device_, fused_dsl_, nullptr);
    fused_single_pipe_ = VK_NULL_HANDLE;
    fused_pipe_ = VK_NULL_HANDLE; fused_layout_ = VK_NULL_HANDLE;
    fused_pool_ = VK_NULL_HANDLE; fused_dsl_ = VK_NULL_HANDLE;
    for (auto& slot : fused_sets_)
        for (auto& eye : slot)
            for (auto& set : eye) set = VK_NULL_HANDLE;
    for (auto& slot : fused_desc_cache_)
        for (auto& eye_cache : slot) eye_cache.ResetAll();
    if(fused_axis_buf_)pfn_destroy_buf_(device_,fused_axis_buf_,nullptr);
    if(fused_axis_mem_)pfn_free_mem_(device_,fused_axis_mem_,nullptr);
    fused_axis_buf_=VK_NULL_HANDLE;fused_axis_mem_=VK_NULL_HANDLE;
    fused_axis_keys_[0]=fused_axis_keys_[1]={};
}

bool LinuxDirectModeVulkan::EnsureFusedNv12PipelineLocked() {
    if (fused_pipe_) return true;
    if (fused_failed_ || !has_compute_queue_ || !pfn_create_compute_pipes_ || !pfn_cmd_dispatch_)
        return false;
    auto fail = [&] { DestroyFusedNv12Locked(); fused_failed_ = true; return false; };
    EnsurePipelineCacheLocked();
    // Tiny GPU-local axis table, one fixed aligned region per eye.
    VkBufferCreateInfo axis_buf{VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO};
    axis_buf.size=2u*pico_nv12::kAxisBytes;axis_buf.usage=VK_BUFFER_USAGE_STORAGE_BUFFER_BIT;
    axis_buf.sharingMode=VK_SHARING_MODE_EXCLUSIVE;
    if(pfn_create_buf_(device_,&axis_buf,nullptr,&fused_axis_buf_)!=VK_SUCCESS)return fail();
    VkMemoryRequirements axis_req{};
    pfn_get_buf_mem_reqs_(device_,fused_axis_buf_,&axis_req);
    uint32_t axis_type=FindMemoryType(axis_req.memoryTypeBits,VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
    if(axis_type==UINT32_MAX)return fail();
    VkMemoryAllocateInfo axis_mem{VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO};
    axis_mem.allocationSize=axis_req.size;axis_mem.memoryTypeIndex=axis_type;
    if(pfn_alloc_mem_(device_,&axis_mem,nullptr,&fused_axis_mem_)!=VK_SUCCESS ||
       pfn_bind_buf_mem_(device_,fused_axis_buf_,fused_axis_mem_,0)!=VK_SUCCESS)return fail();
    fused_anisotropic_=perf_options_.axis;
    VkDescriptorSetLayoutBinding bindings[3]{};
    bindings[0] = {0, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, kFusedNv12Layers, VK_SHADER_STAGE_COMPUTE_BIT, nullptr};
    bindings[1] = {1, VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, 1, VK_SHADER_STAGE_COMPUTE_BIT, nullptr};
    VkDescriptorSetLayoutCreateInfo dsl{VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO};
    bindings[2]={2,VK_DESCRIPTOR_TYPE_STORAGE_BUFFER,1,VK_SHADER_STAGE_COMPUTE_BIT,nullptr};
    dsl.bindingCount = 3; dsl.pBindings = bindings;
    if (pfn_create_dsl_(device_, &dsl, nullptr, &fused_dsl_) != VK_SUCCESS) return fail();
    constexpr uint32_t kFusedTotalSets = 2u * 2u * static_cast<uint32_t>(kFusedDescPoolEntries);
    VkDescriptorPoolSize sizes[2]{
        {VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, kFusedTotalSets * kFusedNv12Layers},
        {VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, kFusedTotalSets * 2u},
    };
    VkDescriptorPoolCreateInfo pool{VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO};
    pool.maxSets = kFusedTotalSets; pool.poolSizeCount = 2; pool.pPoolSizes = sizes;
    if (pfn_create_desc_pool_(device_, &pool, nullptr, &fused_pool_) != VK_SUCCESS) return fail();
    VkDescriptorSetLayout layouts[kFusedTotalSets]{};
    for (auto& l : layouts) l = fused_dsl_;
    VkDescriptorSetAllocateInfo alloc{VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO};
    alloc.descriptorPool = fused_pool_; alloc.descriptorSetCount = kFusedTotalSets; alloc.pSetLayouts = layouts;
    VkDescriptorSet sets[kFusedTotalSets]{};
    if (pfn_alloc_desc_(device_, &alloc, sets) != VK_SUCCESS) return fail();
    for (unsigned slot = 0; slot < 2; ++slot)
        for (unsigned eye = 0; eye < 2; ++eye)
            for (size_t k = 0; k < kFusedDescPoolEntries; ++k)
                fused_sets_[slot][eye][k] = sets[(slot * 2u + eye) * kFusedDescPoolEntries + k];
    VkPushConstantRange range{VK_SHADER_STAGE_COMPUTE_BIT,0,sizeof(StreamNv12Push)};
    VkPipelineLayoutCreateInfo layout{VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO};
    layout.setLayoutCount=1; layout.pSetLayouts=&fused_dsl_;
    layout.pushConstantRangeCount=1; layout.pPushConstantRanges=&range;
    if (pfn_create_pipe_layout_(device_, &layout, nullptr, &fused_layout_) != VK_SUCCESS) return fail();
    VkShaderModuleCreateInfo sm{VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO};
    const bool use_wide=perf_options_.wide;
    fused_primary_wide_=use_wide;
    fused_tile_w_=use_wide?64u:32u;fused_tile_h_=use_wide?8u:16u;
    sm.codeSize=use_wide?kStreamAadtNv12WideSpvSize:kStreamAadtNv12SpvSize;
    sm.pCode=use_wide?kStreamAadtNv12WideSpv:kStreamAadtNv12Spv;
    const auto base_code=sm.pCode;const auto base_size=sm.codeSize;
    fused_half_active_=fused_half_supported_;
    fused_warp_active_=fused_warp_supported_ && fused_warp_requested_;
    if(fused_half_active_ && fused_warp_active_) {
        sm.pCode=use_wide?kStreamAadtNv12HalfWarpWideSpv:kStreamAadtNv12HalfWarpSpv;
        sm.codeSize=use_wide?kStreamAadtNv12HalfWarpWideSpvSize:kStreamAadtNv12HalfWarpSpvSize;
    } else if(fused_half_active_) {
        sm.pCode=use_wide?kStreamAadtNv12HalfWideSpv:kStreamAadtNv12HalfSpv;
        sm.codeSize=use_wide?kStreamAadtNv12HalfWideSpvSize:kStreamAadtNv12HalfSpvSize;
    } else if(fused_warp_active_) {
        sm.pCode=use_wide?kStreamAadtNv12WarpWideSpv:kStreamAadtNv12WarpSpv;
        sm.codeSize=use_wide?kStreamAadtNv12WarpWideSpvSize:kStreamAadtNv12WarpSpvSize;
    }
    VkShaderModule shader=VK_NULL_HANDLE;
    if(pfn_create_shader_(device_,&sm,nullptr,&shader)!=VK_SUCCESS) {
        fused_half_active_=fused_warp_active_=false;
        sm.pCode=base_code;sm.codeSize=base_size;
        if(pfn_create_shader_(device_,&sm,nullptr,&shader)!=VK_SUCCESS)return fail();
    }
    VkComputePipelineCreateInfo pipe{VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO};
    pipe.stage.sType=VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO;
    pipe.stage.stage=VK_SHADER_STAGE_COMPUTE_BIT; pipe.stage.module=shader; pipe.stage.pName="main";
    pipe.layout=fused_layout_;
    fused_merge_taps_=perf_options_.merge;
    const bool specialize_modes=perf_options_.specialize;
    struct Spec {uint32_t layers;int32_t mode;uint32_t merge;};
    const VkSpecializationMapEntry entries[3]{{0,offsetof(Spec,layers),4},{1,offsetof(Spec,mode),4},{2,offsetof(Spec,merge),4}};
    const auto make=[&](uint32_t layers,int32_t mode,VkPipeline* target) {
        const Spec data{layers,mode,fused_merge_taps_?1u:0u};
        const VkSpecializationInfo spec{3,entries,sizeof(data),&data};
        pipe.stage.pSpecializationInfo=&spec;
        const VkResult rc=pfn_create_compute_pipes_(device_,perf_pipeline_cache_,1,&pipe,nullptr,target);
        if(rc!=VK_SUCCESS && *target){pfn_destroy_pipe_(device_,*target,nullptr);*target=VK_NULL_HANDLE;}
        return rc;
    };
    VkResult result=make(4,-1,&fused_pipe_);
    if(result!=VK_SUCCESS && (fused_half_active_||fused_warp_active_)) {
        pfn_destroy_shader_(device_,shader,nullptr);shader=VK_NULL_HANDLE;
        fused_half_active_=fused_warp_active_=false;
        sm.pCode=base_code;sm.codeSize=base_size;
        if(pfn_create_shader_(device_,&sm,nullptr,&shader)!=VK_SUCCESS)return fail();
        pipe.stage.module=shader;
        result=make(4,-1,&fused_pipe_);
    }
    if(result==VK_SUCCESS) {
        make(1,-1,&fused_single_pipe_);
        if(specialize_modes)for(int32_t mode=0;mode<3;++mode)make(1,mode,&fused_mode_pipes_[mode]);
    }
    pfn_destroy_shader_(device_, shader, nullptr);
    if (result != VK_SUCCESS) return fail();
    if(autotune_tiles_ && timestamp_pool_ && fused_single_pipe_) for(unsigned variant=1;variant<4;++variant) {
        if((variant&2u) && !(autotune_variants_ && fused_warp_supported_))continue;
        const bool w=use_wide!=bool(variant&1u);
        const bool shuffle=fused_warp_active_!=bool(variant&2u);
        VkShaderModuleCreateInfo alt{VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO};
        if(fused_half_active_ && shuffle) {
            alt.pCode=w?kStreamAadtNv12HalfWarpWideSpv:kStreamAadtNv12HalfWarpSpv;
            alt.codeSize=w?kStreamAadtNv12HalfWarpWideSpvSize:kStreamAadtNv12HalfWarpSpvSize;
        } else if(fused_half_active_) {
            alt.pCode=w?kStreamAadtNv12HalfWideSpv:kStreamAadtNv12HalfSpv;
            alt.codeSize=w?kStreamAadtNv12HalfWideSpvSize:kStreamAadtNv12HalfSpvSize;
        } else if(shuffle) {
            alt.pCode=w?kStreamAadtNv12WarpWideSpv:kStreamAadtNv12WarpSpv;
            alt.codeSize=w?kStreamAadtNv12WarpWideSpvSize:kStreamAadtNv12WarpSpvSize;
        } else {
            alt.pCode=w?kStreamAadtNv12WideSpv:kStreamAadtNv12Spv;
            alt.codeSize=w?kStreamAadtNv12WideSpvSize:kStreamAadtNv12SpvSize;
        }
        VkShaderModule module=VK_NULL_HANDLE;
        if(pfn_create_shader_(device_,&alt,nullptr,&module)==VK_SUCCESS) {
            pipe.stage.module=module;
            make(1,-1,&fused_alt_single_pipe_[variant-1]);
            for(int32_t mode=0;mode<3;++mode)
                if(fused_mode_pipes_[mode])make(1,mode,&fused_alt_mode_pipes_[variant-1][mode]);
            pfn_destroy_shader_(device_,module,nullptr);
        }
    }
    if(perf_options_.lut) {
        VkShaderModuleCreateInfo lm{VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO};
        lm.codeSize=kStreamAadtNv12LutSpvSize;lm.pCode=kStreamAadtNv12LutSpv;
        VkShaderModule ls=VK_NULL_HANDLE;
        if(pfn_create_shader_(device_,&lm,nullptr,&ls)==VK_SUCCESS) {
            pipe.stage.module=ls;pipe.stage.pSpecializationInfo=nullptr;
            if(pfn_create_compute_pipes_(device_,perf_pipeline_cache_,1,&pipe,nullptr,&fused_lut_pipe_)!=VK_SUCCESS) {
                if(fused_lut_pipe_)pfn_destroy_pipe_(device_,fused_lut_pipe_,nullptr);
                fused_lut_pipe_=VK_NULL_HANDLE;
            }
            pfn_destroy_shader_(device_,ls,nullptr);
        }
    }
    LoadTileCacheLocked();
    return true;
}

bool LinuxDirectModeVulkan::EnsureStreamAadtPipelineLocked() {
    if (aadt_ready_) return true;
    if (aadt_failed_ || !device_ || !has_graphics_queue_) return false;
    if (!pfn_create_img_view_ || !pfn_destroy_img_view_ || !pfn_create_sampler_ ||
        !pfn_destroy_sampler_ || !pfn_create_shader_ || !pfn_destroy_shader_ ||
        !pfn_create_rp_ || !pfn_destroy_rp_ || !pfn_create_fb_ || !pfn_destroy_fb_ ||
        !pfn_create_dsl_ || !pfn_destroy_dsl_ || !pfn_create_desc_pool_ ||
        !pfn_destroy_desc_pool_ || !pfn_alloc_desc_ || !pfn_update_desc_ ||
        !pfn_create_pipe_layout_ || !pfn_destroy_pipe_layout_ || !pfn_create_gfx_pipes_ ||
        !pfn_destroy_pipe_ || !pfn_cmd_begin_rp_ || !pfn_cmd_end_rp_ ||
        !pfn_cmd_bind_pipe_ || !pfn_cmd_bind_desc_ || !pfn_cmd_push_const_ ||
        !pfn_cmd_set_vp_ || !pfn_cmd_set_sc_ || !pfn_cmd_draw_) {
        aadt_failed_ = true;
        return false;
    }

    VkSamplerCreateInfo sci{};
    sci.sType = VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO;
    sci.magFilter = VK_FILTER_LINEAR;
    sci.minFilter = VK_FILTER_LINEAR;
    sci.mipmapMode = VK_SAMPLER_MIPMAP_MODE_NEAREST;
    sci.addressModeU = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE;
    sci.addressModeV = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE;
    sci.addressModeW = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE;
    if (pfn_create_sampler_(device_, &sci, nullptr, &aadt_sampler_) != VK_SUCCESS) {
        DestroyStreamAadtLocked();
        aadt_failed_ = true;
        return false;
    }

    VkDescriptorSetLayoutBinding bnd{};
    bnd.binding = 0;
    bnd.descriptorType = VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER;
    bnd.descriptorCount = 1;
    bnd.stageFlags = VK_SHADER_STAGE_FRAGMENT_BIT;
    VkDescriptorSetLayoutCreateInfo dslci{};
    dslci.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO;
    dslci.bindingCount = 1;
    dslci.pBindings = &bnd;
    if (pfn_create_dsl_(device_, &dslci, nullptr, &aadt_dsl_) != VK_SUCCESS) {
        DestroyStreamAadtLocked();
        aadt_failed_ = true;
        return false;
    }

    constexpr uint32_t kTotalSets =
        2u * kMaxStreamLayers * static_cast<uint32_t>(kAadtDescPoolEntries) * 2u;
    VkDescriptorPoolSize pool_sz{VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, kTotalSets};
    VkDescriptorPoolCreateInfo dpci{};
    dpci.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO;
    dpci.maxSets = kTotalSets;
    dpci.poolSizeCount = 1;
    dpci.pPoolSizes = &pool_sz;
    if (pfn_create_desc_pool_(device_, &dpci, nullptr, &aadt_desc_pool_) != VK_SUCCESS) {
        DestroyStreamAadtLocked();
        aadt_failed_ = true;
        return false;
    }

    VkDescriptorSetLayout dsls[kTotalSets]{};
    for (uint32_t i = 0; i < kTotalSets; ++i) dsls[i] = aadt_dsl_;
    VkDescriptorSetAllocateInfo dsai{};
    dsai.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO;
    dsai.descriptorPool = aadt_desc_pool_;
    dsai.descriptorSetCount = kTotalSets;
    dsai.pSetLayouts = dsls;
    VkDescriptorSet flat_sets[kTotalSets]{};
    if (pfn_alloc_desc_(device_, &dsai, flat_sets) != VK_SUCCESS) {
        DestroyStreamAadtLocked();
        aadt_failed_ = true;
        return false;
    }
    uint32_t flat_idx = 0;
    for (uint32_t slot = 0; slot < 2u; ++slot)
        for (uint32_t li = 0; li < kMaxStreamLayers; ++li)
            for (size_t k = 0; k < kAadtDescPoolEntries; ++k) {
                aadt_dsets_[slot][li][k][0] = flat_sets[flat_idx++];
                aadt_dsets_[slot][li][k][1] = flat_sets[flat_idx++];
            }

    VkAttachmentDescription att{};
    att.format = VK_FORMAT_R8G8B8A8_SRGB;
    att.samples = VK_SAMPLE_COUNT_1_BIT;
    att.loadOp = VK_ATTACHMENT_LOAD_OP_DONT_CARE;
    att.storeOp = VK_ATTACHMENT_STORE_OP_STORE;
    att.stencilLoadOp = VK_ATTACHMENT_LOAD_OP_DONT_CARE;
    att.stencilStoreOp = VK_ATTACHMENT_STORE_OP_DONT_CARE;
    att.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;
    att.finalLayout = VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL;

    VkAttachmentReference cref{0, VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL};
    VkSubpassDescription sub{};
    sub.pipelineBindPoint = VK_PIPELINE_BIND_POINT_GRAPHICS;
    sub.colorAttachmentCount = 1;
    sub.pColorAttachments = &cref;

    VkSubpassDependency dep{};
    dep.srcSubpass = 0;
    dep.dstSubpass = VK_SUBPASS_EXTERNAL;
    dep.srcStageMask = VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT;
    dep.dstStageMask = VK_PIPELINE_STAGE_TRANSFER_BIT;
    dep.srcAccessMask = VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT;
    dep.dstAccessMask = VK_ACCESS_TRANSFER_READ_BIT;

    VkRenderPassCreateInfo rpci{};
    rpci.sType = VK_STRUCTURE_TYPE_RENDER_PASS_CREATE_INFO;
    rpci.attachmentCount = 1;
    rpci.pAttachments = &att;
    rpci.subpassCount = 1;
    rpci.pSubpasses = &sub;
    rpci.dependencyCount = 1;
    rpci.pDependencies = &dep;
    if (pfn_create_rp_(device_, &rpci, nullptr, &aadt_rp_) != VK_SUCCESS) {
        DestroyStreamAadtLocked();
        aadt_failed_ = true;
        return false;
    }

    VkPushConstantRange pcr{};
    pcr.stageFlags = VK_SHADER_STAGE_FRAGMENT_BIT;
    pcr.offset = 0;
    pcr.size = sizeof(StreamAadtPush);

    VkPipelineLayoutCreateInfo plci{};
    plci.sType = VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO;
    plci.setLayoutCount = 1;
    plci.pSetLayouts = &aadt_dsl_;
    plci.pushConstantRangeCount = 1;
    plci.pPushConstantRanges = &pcr;
    if (pfn_create_pipe_layout_(device_, &plci, nullptr, &aadt_pipe_layout_) != VK_SUCCESS) {
        DestroyStreamAadtLocked();
        aadt_failed_ = true;
        return false;
    }

    VkShaderModule vs = VK_NULL_HANDLE;
    VkShaderModule fs = VK_NULL_HANDLE;
    VkShaderModuleCreateInfo vsci{};
    vsci.sType = VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO;
    vsci.codeSize = sizeof(kDpFullscreenVertSpv);
    vsci.pCode = kDpFullscreenVertSpv;
    VkShaderModuleCreateInfo fsci{};
    fsci.sType = VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO;
    fsci.codeSize = kStreamAadtFragSpvSize;
    fsci.pCode = kStreamAadtFragSpv;
    if (pfn_create_shader_(device_, &vsci, nullptr, &vs) != VK_SUCCESS ||
        pfn_create_shader_(device_, &fsci, nullptr, &fs) != VK_SUCCESS) {
        if (vs) pfn_destroy_shader_(device_, vs, nullptr);
        if (fs) pfn_destroy_shader_(device_, fs, nullptr);
        DestroyStreamAadtLocked();
        aadt_failed_ = true;
        return false;
    }

    VkPipelineShaderStageCreateInfo stages[2]{};
    stages[0].sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO;
    stages[0].stage = VK_SHADER_STAGE_VERTEX_BIT;
    stages[0].module = vs;
    stages[0].pName = "main";
    stages[1].sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO;
    stages[1].stage = VK_SHADER_STAGE_FRAGMENT_BIT;
    stages[1].module = fs;
    stages[1].pName = "main";

    VkPipelineVertexInputStateCreateInfo vi{};
    vi.sType = VK_STRUCTURE_TYPE_PIPELINE_VERTEX_INPUT_STATE_CREATE_INFO;
    VkPipelineInputAssemblyStateCreateInfo ia{};
    ia.sType = VK_STRUCTURE_TYPE_PIPELINE_INPUT_ASSEMBLY_STATE_CREATE_INFO;
    ia.topology = VK_PRIMITIVE_TOPOLOGY_TRIANGLE_LIST;
    VkPipelineViewportStateCreateInfo vp{};
    vp.sType = VK_STRUCTURE_TYPE_PIPELINE_VIEWPORT_STATE_CREATE_INFO;
    vp.viewportCount = 1;
    vp.scissorCount = 1;
    VkPipelineRasterizationStateCreateInfo rs{};
    rs.sType = VK_STRUCTURE_TYPE_PIPELINE_RASTERIZATION_STATE_CREATE_INFO;
    rs.polygonMode = VK_POLYGON_MODE_FILL;
    rs.cullMode = VK_CULL_MODE_NONE;
    rs.frontFace = VK_FRONT_FACE_COUNTER_CLOCKWISE;
    rs.lineWidth = 1.0f;
    VkPipelineMultisampleStateCreateInfo ms{};
    ms.sType = VK_STRUCTURE_TYPE_PIPELINE_MULTISAMPLE_STATE_CREATE_INFO;
    ms.rasterizationSamples = VK_SAMPLE_COUNT_1_BIT;
    VkPipelineColorBlendAttachmentState cba{};
    cba.colorWriteMask = VK_COLOR_COMPONENT_R_BIT | VK_COLOR_COMPONENT_G_BIT |
                         VK_COLOR_COMPONENT_B_BIT | VK_COLOR_COMPONENT_A_BIT;
    VkPipelineColorBlendStateCreateInfo cb{};
    cb.sType = VK_STRUCTURE_TYPE_PIPELINE_COLOR_BLEND_STATE_CREATE_INFO;
    cb.attachmentCount = 1;
    cb.pAttachments = &cba;
    VkDynamicState dyn[2] = {VK_DYNAMIC_STATE_VIEWPORT, VK_DYNAMIC_STATE_SCISSOR};
    VkPipelineDynamicStateCreateInfo ds{};
    ds.sType = VK_STRUCTURE_TYPE_PIPELINE_DYNAMIC_STATE_CREATE_INFO;
    ds.dynamicStateCount = 2;
    ds.pDynamicStates = dyn;

    VkGraphicsPipelineCreateInfo gpci{};
    gpci.sType = VK_STRUCTURE_TYPE_GRAPHICS_PIPELINE_CREATE_INFO;
    gpci.stageCount = 2;
    gpci.pStages = stages;
    gpci.pVertexInputState = &vi;
    gpci.pInputAssemblyState = &ia;
    gpci.pViewportState = &vp;
    gpci.pRasterizationState = &rs;
    gpci.pMultisampleState = &ms;
    gpci.pColorBlendState = &cb;
    gpci.pDynamicState = &ds;
    gpci.layout = aadt_pipe_layout_;
    gpci.renderPass = aadt_rp_;
    gpci.subpass = 0;

    VkResult pr = pfn_create_gfx_pipes_(device_, VK_NULL_HANDLE, 1, &gpci, nullptr, &aadt_pipe_);
    VkResult pr_blend = VK_SUCCESS;
    if (pr == VK_SUCCESS) {
        cba.blendEnable = VK_TRUE;
        cba.srcColorBlendFactor = VK_BLEND_FACTOR_SRC_ALPHA;
        cba.dstColorBlendFactor = VK_BLEND_FACTOR_ONE_MINUS_SRC_ALPHA;
        cba.colorBlendOp = VK_BLEND_OP_ADD;
        cba.srcAlphaBlendFactor = VK_BLEND_FACTOR_ONE;
        cba.dstAlphaBlendFactor = VK_BLEND_FACTOR_ONE_MINUS_SRC_ALPHA;
        cba.alphaBlendOp = VK_BLEND_OP_ADD;
        pr_blend = pfn_create_gfx_pipes_(device_, VK_NULL_HANDLE, 1, &gpci, nullptr, &aadt_blend_pipe_);
    }
    pfn_destroy_shader_(device_, vs, nullptr);
    pfn_destroy_shader_(device_, fs, nullptr);
    if (pr != VK_SUCCESS || pr_blend != VK_SUCCESS) {
        DestroyStreamAadtLocked();
        aadt_failed_ = true;
        return false;
    }
    aadt_ready_ = true;
    return true;
}

VkImageView LinuxDirectModeVulkan::GetOrCreateStreamEyeViewLocked(VkImage img, VkFormat fmt) {
    auto it = stream_eye_views_.find(img);
    if (it != stream_eye_views_.end()) return it->second;
    if (!device_ || !pfn_create_img_view_) return VK_NULL_HANDLE;
    VkImageViewCreateInfo ivci{};
    ivci.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO;
    ivci.image = img;
    ivci.viewType = VK_IMAGE_VIEW_TYPE_2D;
    ivci.format = fmt;
    ivci.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
    VkImageView v = VK_NULL_HANDLE;
    if (pfn_create_img_view_(device_, &ivci, nullptr, &v) != VK_SUCCESS) {
        return VK_NULL_HANDLE;
    }
    stream_eye_views_[img] = v;
    return v;
}

void LinuxDirectModeVulkan::DestroyStreamEyeViewLocked(VkImage img) {
    auto it = stream_eye_views_.find(img);
    if (it != stream_eye_views_.end()) {
        // Vulkan may recycle numeric handles; never reuse stale descriptor contents.
        InvalidateFusedDescriptorsLocked();
        InvalidateAadtDescriptorsLocked();
        if (device_ && it->second && pfn_destroy_img_view_) {
            pfn_destroy_img_view_(device_, it->second, nullptr);
        }
        stream_eye_views_.erase(it);
    }
}

void LinuxDirectModeVulkan::DestroyStreamAadtLocked() {
    if (device_) {
        for (auto& [img, v] : stream_eye_views_) {
            if (v && pfn_destroy_img_view_) pfn_destroy_img_view_(device_, v, nullptr);
        }
        if (aadt_blend_pipe_ && pfn_destroy_pipe_)
            pfn_destroy_pipe_(device_, aadt_blend_pipe_, nullptr);
        if (aadt_pipe_ && pfn_destroy_pipe_) pfn_destroy_pipe_(device_, aadt_pipe_, nullptr);
        if (aadt_pipe_layout_ && pfn_destroy_pipe_layout_)
            pfn_destroy_pipe_layout_(device_, aadt_pipe_layout_, nullptr);
        if (aadt_rp_ && pfn_destroy_rp_) pfn_destroy_rp_(device_, aadt_rp_, nullptr);
        if (aadt_desc_pool_ && pfn_destroy_desc_pool_)
            pfn_destroy_desc_pool_(device_, aadt_desc_pool_, nullptr);
        if (aadt_dsl_ && pfn_destroy_dsl_) pfn_destroy_dsl_(device_, aadt_dsl_, nullptr);
        if (aadt_sampler_ && pfn_destroy_sampler_)
            pfn_destroy_sampler_(device_, aadt_sampler_, nullptr);
    }
    stream_eye_views_.clear();
    aadt_blend_pipe_ = VK_NULL_HANDLE;
    aadt_pipe_ = VK_NULL_HANDLE;
    aadt_pipe_layout_ = VK_NULL_HANDLE;
    aadt_rp_ = VK_NULL_HANDLE;
    aadt_desc_pool_ = VK_NULL_HANDLE;
    aadt_dsl_ = VK_NULL_HANDLE;
    aadt_sampler_ = VK_NULL_HANDLE;
    for (auto& slot : aadt_dsets_)
        for (auto& layer : slot)
            for (auto& entry : layer)
                for (auto& ds : entry) ds = VK_NULL_HANDLE;
    for (auto& slot : aadt_desc_cache_)
        for (auto& layer_cache : slot) layer_cache.ResetAll();
    aadt_ready_ = false;
}

bool LinuxDirectModeVulkan::EnsureResolveImageLocked(uint32_t w, uint32_t h) {
    if (resolve_img_ != VK_NULL_HANDLE && resolve_w_ == w && resolve_h_ == h) {
        return true;
    }
    DestroyResolveImageLocked();

    VkImageCreateInfo ici{};
    ici.sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO;
    ici.imageType = VK_IMAGE_TYPE_2D;
    // SteamVR swapchains are VK_FORMAT_R8G8B8A8_SRGB (43); resolving into SRGB keeps
    // gamma-correct filtering and hardware Linear->sRGB encoding in AADT render pass.
    ici.format = VK_FORMAT_R8G8B8A8_SRGB;
    ici.extent = {w, h, 1};
    ici.mipLevels = 1;
    ici.arrayLayers = 1;
    ici.samples = VK_SAMPLE_COUNT_1_BIT;
    ici.tiling = VK_IMAGE_TILING_OPTIMAL;
    ici.usage = VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT |
                VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT;
    ici.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
    ici.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;

    if (pfn_create_image_(device_, &ici, nullptr, &resolve_img_) != VK_SUCCESS) {
        return false;
    }
    VkMemoryRequirements req{};
    pfn_get_img_mem_reqs_(device_, resolve_img_, &req);
    uint32_t mem_type = FindMemoryType(req.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
    if (mem_type == UINT32_MAX) mem_type = FindMemoryType(req.memoryTypeBits, 0);
    if (mem_type == UINT32_MAX) {
        DestroyResolveImageLocked();
        return false;
    }
    VkMemoryAllocateInfo mai{};
    mai.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
    mai.allocationSize = req.size;
    mai.memoryTypeIndex = mem_type;
    if (pfn_alloc_mem_(device_, &mai, nullptr, &resolve_mem_) != VK_SUCCESS ||
        pfn_bind_img_mem_(device_, resolve_img_, resolve_mem_, 0) != VK_SUCCESS) {
        DestroyResolveImageLocked();
        return false;
    }
    if (aadt_rp_ != VK_NULL_HANDLE && pfn_create_img_view_ && pfn_create_fb_) {
        VkImageViewCreateInfo ivci{};
        ivci.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO;
        ivci.image = resolve_img_;
        ivci.viewType = VK_IMAGE_VIEW_TYPE_2D;
        ivci.format = VK_FORMAT_R8G8B8A8_SRGB;
        ivci.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
        if (pfn_create_img_view_(device_, &ivci, nullptr, &resolve_view_) == VK_SUCCESS) {
            VkFramebufferCreateInfo fbci{};
            fbci.sType = VK_STRUCTURE_TYPE_FRAMEBUFFER_CREATE_INFO;
            fbci.renderPass = aadt_rp_;
            fbci.attachmentCount = 1;
            fbci.pAttachments = &resolve_view_;
            fbci.width = w;
            fbci.height = h;
            fbci.layers = 1;
            if (pfn_create_fb_(device_, &fbci, nullptr, &resolve_fb_) != VK_SUCCESS) {
                resolve_fb_ = VK_NULL_HANDLE;
            }
        }
    }
    resolve_w_ = w;
    resolve_h_ = h;
    return true;
}

void LinuxDirectModeVulkan::DestroyResolveImageLocked() {
    if (device_) {
        if (resolve_fb_ && pfn_destroy_fb_) pfn_destroy_fb_(device_, resolve_fb_, nullptr);
        if (resolve_view_ && pfn_destroy_img_view_) pfn_destroy_img_view_(device_, resolve_view_, nullptr);
        if (resolve_img_ && pfn_destroy_image_) pfn_destroy_image_(device_, resolve_img_, nullptr);
        if (resolve_mem_ && pfn_free_mem_) pfn_free_mem_(device_, resolve_mem_, nullptr);
    }
    resolve_fb_ = VK_NULL_HANDLE;
    resolve_view_ = VK_NULL_HANDLE;
    resolve_img_ = VK_NULL_HANDLE;
    resolve_mem_ = VK_NULL_HANDLE;
    resolve_w_ = 0;
    resolve_h_ = 0;
}

bool LinuxDirectModeVulkan::EnsureStagingLocked(size_t bytes) {
    if (staging_size_ >= bytes && staging_mapped_) return true;
    DestroyStagingLocked();

    VkBufferCreateInfo bci{};
    bci.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO;
    bci.size = bytes;
    bci.usage = VK_BUFFER_USAGE_TRANSFER_DST_BIT;
    bci.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
    if (pfn_create_buf_(device_, &bci, nullptr, &staging_buf_) != VK_SUCCESS) return false;

    VkMemoryRequirements req{};
    pfn_get_buf_mem_reqs_(device_, staging_buf_, &req);
    // Prefer HOST_CACHED system RAM for GPU->CPU readback! Without HOST_CACHED_BIT,
    // NVIDIA picks uncached write-combining memory where 52 MB CPU memcpy takes ~120ms
    // instead of ~1.5ms, starving both vrcompositor and vr-frames.shm readers.
    uint32_t mem_type = FindMemoryType(
        req.memoryTypeBits,
        VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT |
            VK_MEMORY_PROPERTY_HOST_CACHED_BIT);
    if (mem_type == UINT32_MAX) {
        mem_type = FindMemoryType(
            req.memoryTypeBits,
            VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT);
    }
    if (mem_type == UINT32_MAX) {
        DestroyStagingLocked();
        return false;
    }
    if (auto* log = vr::VRDriverLog()) {
        char msg[160];
        std::snprintf(msg, sizeof(msg),
                      "[pico_linux] EnsureStagingLocked: bytes=%zu mem_type=%u flags=0x%x\n",
                      bytes, mem_type, mem_props_.memoryTypes[mem_type].propertyFlags);
        log->Log(msg);
    }
    VkMemoryAllocateInfo mai{};
    mai.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
    mai.allocationSize = req.size;
    mai.memoryTypeIndex = mem_type;
    if (pfn_alloc_mem_(device_, &mai, nullptr, &staging_mem_) != VK_SUCCESS) {
        DestroyStagingLocked();
        return false;
    }
    if (pfn_bind_buf_mem_(device_, staging_buf_, staging_mem_, 0) != VK_SUCCESS ||
        pfn_map_mem_(device_, staging_mem_, 0, bytes, 0, &staging_mapped_) != VK_SUCCESS) {
        DestroyStagingLocked();
        return false;
    }
    staging_size_ = bytes;
    return true;
}

void LinuxDirectModeVulkan::DestroyStagingLocked() {
    if (device_) {
        if (staging_mapped_ && staging_mem_ && pfn_unmap_mem_) {
            pfn_unmap_mem_(device_, staging_mem_);
        }
        if (staging_buf_ && pfn_destroy_buf_) pfn_destroy_buf_(device_, staging_buf_, nullptr);
        if (staging_mem_ && pfn_free_mem_) pfn_free_mem_(device_, staging_mem_, nullptr);
    }
    staging_mapped_ = nullptr;
    staging_buf_ = VK_NULL_HANDLE;
    staging_mem_ = VK_NULL_HANDLE;
    staging_size_ = 0;
}
