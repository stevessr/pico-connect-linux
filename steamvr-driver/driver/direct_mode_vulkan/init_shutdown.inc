// Out-of-line LinuxDirectModeVulkan method definitions (init_shutdown.inc).
// Included at the bottom of direct_mode_vulkan.inc inside the anonymous namespace.

bool LinuxDirectModeVulkan::InitLocked() {
    perf_options_=pico_nv12::PerfOptions::FromEnvOrFile();
    if(auto* log=vr::VRDriverLog()) {
        char msg[256];std::snprintf(msg,sizeof(msg),"[pico_linux] VR profile=%s requested fused=%d async=%d deferred=%d nonblock=%d external=%d fp16=%d adaptive=%d\\n",perf_options_.name,int(perf_options_.fused),int(perf_options_.async),int(perf_options_.deferred),int(perf_options_.nonblocking),int(perf_options_.external),int(perf_options_.half),int(perf_options_.adaptive));log->Log(msg);
    }
    OpenShm();

    vk_lib_ = ::dlopen("libvulkan.so.1", RTLD_NOW | RTLD_LOCAL);
    if (!vk_lib_) return false;
    pfn_get_inst_ = reinterpret_cast<PFN_vkGetInstanceProcAddr>(
        ::dlsym(vk_lib_, "vkGetInstanceProcAddr"));
    if (!pfn_get_inst_) return false;

    auto pfn_create_inst = reinterpret_cast<PFN_vkCreateInstance>(
        pfn_get_inst_(VK_NULL_HANDLE, "vkCreateInstance"));
    if (!pfn_create_inst) return false;

    VkApplicationInfo app{};
    app.sType = VK_STRUCTURE_TYPE_APPLICATION_INFO;
    app.pApplicationName = "pico_connect_linux_driver";
    app.apiVersion = VK_API_VERSION_1_2;

    auto pfn_enum_inst_ext = reinterpret_cast<PFN_vkEnumerateInstanceExtensionProperties>(
        pfn_get_inst_(VK_NULL_HANDLE, "vkEnumerateInstanceExtensionProperties"));
    std::vector<const char*> inst_exts;
    auto try_add_inst_ext = [&](const char* name) -> bool {
        if (!pfn_enum_inst_ext) return false;
        uint32_t cnt = 0;
        if (pfn_enum_inst_ext(nullptr, &cnt, nullptr) != VK_SUCCESS || cnt == 0) return false;
        std::vector<VkExtensionProperties> props(cnt);
        pfn_enum_inst_ext(nullptr, &cnt, props.data());
        for (const auto& p : props) {
            if (std::strcmp(p.extensionName, name) == 0) {
                inst_exts.push_back(name);
                return true;
            }
        }
        return false;
    };
    try_add_inst_ext(VK_KHR_EXTERNAL_MEMORY_CAPABILITIES_EXTENSION_NAME);
    try_add_inst_ext(VK_KHR_EXTERNAL_SEMAPHORE_CAPABILITIES_EXTENSION_NAME);
    try_add_inst_ext(VK_KHR_SURFACE_EXTENSION_NAME);
    try_add_inst_ext(VK_KHR_DISPLAY_EXTENSION_NAME);
    try_add_inst_ext(VK_EXT_DIRECT_MODE_DISPLAY_EXTENSION_NAME);
    try_add_inst_ext(VK_EXT_ACQUIRE_DRM_DISPLAY_EXTENSION_NAME);
    const bool has_disp_surf_counter =
        try_add_inst_ext(VK_EXT_DISPLAY_SURFACE_COUNTER_EXTENSION_NAME);

    VkInstanceCreateInfo ici{};
    ici.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO;
    ici.pApplicationInfo = &app;
    ici.enabledExtensionCount = static_cast<uint32_t>(inst_exts.size());
    ici.ppEnabledExtensionNames = inst_exts.empty() ? nullptr : inst_exts.data();

    bool vk12_inst = true;
    if (pfn_create_inst(&ici, nullptr, &instance_) != VK_SUCCESS) {
        app.apiVersion = VK_API_VERSION_1_1;
        vk12_inst = false;
        if (pfn_create_inst(&ici, nullptr, &instance_) != VK_SUCCESS) {
            ici.enabledExtensionCount = 0;
            ici.ppEnabledExtensionNames = nullptr;
            if (pfn_create_inst(&ici, nullptr, &instance_) != VK_SUCCESS) {
                return false;
            }
        }
    }

    LoadInstanceProcs();
    if (!pfn_enum_phys_ || !pfn_create_device_ || !pfn_get_dev_proc_) {
        return false;
    }

    uint32_t gpu_count = 0;
    pfn_enum_phys_(instance_, &gpu_count, nullptr);
    if (gpu_count == 0) return false;
    std::vector<VkPhysicalDevice> gpus(gpu_count);
    pfn_enum_phys_(instance_, &gpu_count, gpus.data());

    // Prefer discrete GPU (e.g. NVIDIA RTX 4090)
    phys_ = gpus[0];
    for (auto g : gpus) {
        VkPhysicalDeviceProperties props{};
        pfn_get_phys_props_(g, &props);
        if (props.deviceType == VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU) {
            phys_ = g;
            break;
        }
    }

    // Capture adapter LUID & UUID so vrcompositor & CUDA pick our exact physical GPU.
    //
    // Vulkan on Linux always reports deviceLUIDValid == VK_FALSE and leaves deviceLUID
    // zeroed, yet SteamVR on Linux matches Prop_GraphicsAdapterLuid_Uint64 against the
    // first 8 bytes of the Vulkan deviceUUID (this is exactly how Valve's vrlink driver
    // logs "[HMDVulkan] VRSystem adapter LUID set to 0x..."). Without a LUID, vrcompositor
    // starts on the first enumerated Vulkan device; on a hybrid Intel + NVIDIA laptop that
    // is the Intel iGPU, which cannot import the dma-buf swapchain textures our NVIDIA
    // device creates -> "Failed to start compositor:
    // VRInitError_Compositor_CreateDriverDirectModeResolveTextures (475)".
    if (pfn_get_phys_props2_) {
        VkPhysicalDeviceProperties dev_props{};
        pfn_get_phys_props_(phys_, &dev_props);
        phys_vendor_id_ = dev_props.vendorID;
        std::snprintf(gpu_name_, sizeof(gpu_name_), "%s", dev_props.deviceName);

        VkPhysicalDeviceIDProperties id_props{};
        id_props.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES;
        VkPhysicalDeviceProperties2 props2{};
        props2.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2;
        props2.pNext = &id_props;
        pfn_get_phys_props2_(phys_, &props2);
        std::memcpy(vk_uuid_, id_props.deviceUUID, 16);
        has_uuid_ = true;
        if (id_props.deviceLUIDValid) {
            std::memcpy(&adapter_luid_, id_props.deviceLUID, sizeof(adapter_luid_));
            has_luid_ = true;
        } else {
            // Linux fallback: SteamVR's convention is the low 8 bytes of deviceUUID.
            std::memcpy(&adapter_luid_, id_props.deviceUUID, sizeof(adapter_luid_));
            has_luid_ = true;
        }
    }

    pfn_get_mem_props_(phys_, &mem_props_);

    uint32_t qf_count = 0;
    pfn_get_qf_props_(phys_, &qf_count, nullptr);
    std::vector<VkQueueFamilyProperties> qfs(qf_count);
    pfn_get_qf_props_(phys_, &qf_count, qfs.data());
    queue_family_ = 0;
    has_graphics_queue_ = false;
    has_compute_queue_ = false;
    for (uint32_t i = 0; i < qf_count; ++i) {
        if (qfs[i].queueFlags & VK_QUEUE_GRAPHICS_BIT) {
            queue_family_ = i;
            has_graphics_queue_ = true;
            has_compute_queue_ = (qfs[i].queueFlags & VK_QUEUE_COMPUTE_BIT) != 0;
            break;
        }
    }
    if (!has_graphics_queue_) {
        for (uint32_t i = 0; i < qf_count; ++i) {
            if (qfs[i].queueFlags & VK_QUEUE_TRANSFER_BIT) {
                queue_family_ = i;
                break;
            }
        }
    }

    timestamp_bits_=qfs.empty()?0:qfs[queue_family_].timestampValidBits;
    VkPhysicalDeviceProperties timing_props{};
    pfn_get_phys_props_(phys_,&timing_props);
    timestamp_period_ns_=timing_props.limits.timestampPeriod;
    perf_device_props_=timing_props;
    float prio = 1.0f;
    VkDeviceQueueCreateInfo qci{};
    qci.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO;
    qci.queueFamilyIndex = queue_family_;
    qci.queueCount = 1;
    qci.pQueuePriorities = &prio;

    std::vector<const char*> dev_exts = {
        VK_KHR_EXTERNAL_MEMORY_EXTENSION_NAME,
        VK_KHR_EXTERNAL_MEMORY_FD_EXTENSION_NAME,
    };
    bool has_ext_sem = false;
    bool has_ext_sem_fd = false;
    bool has_qf_foreign = false;
    if (auto pfn_enum_dev_ext = reinterpret_cast<PFN_vkEnumerateDeviceExtensionProperties>(
            pfn_get_inst_(instance_, "vkEnumerateDeviceExtensionProperties"))) {
        uint32_t cnt = 0;
        if (pfn_enum_dev_ext(phys_, nullptr, &cnt, nullptr) == VK_SUCCESS && cnt > 0) {
            std::vector<VkExtensionProperties> props(cnt);
            pfn_enum_dev_ext(phys_, nullptr, &cnt, props.data());
            auto has_ext = [&](const char* name) {
                for (const auto& p : props) {
                    if (std::strcmp(p.extensionName, name) == 0) return true;
                }
                return false;
            };
            bool has_swapchain = false;
            if (has_ext(VK_KHR_SWAPCHAIN_EXTENSION_NAME)) {
                dev_exts.push_back(VK_KHR_SWAPCHAIN_EXTENSION_NAME);
                has_swapchain = true;
            }
            if (has_swapchain && has_disp_surf_counter &&
                has_ext(VK_EXT_DISPLAY_CONTROL_EXTENSION_NAME)) {
                dev_exts.push_back(VK_EXT_DISPLAY_CONTROL_EXTENSION_NAME);
            }
            // DP-VR KMS scanout: render into dma-buf images with a DRM format modifier.
            if (has_ext(VK_EXT_EXTERNAL_MEMORY_DMA_BUF_EXTENSION_NAME) &&
                has_ext(VK_EXT_IMAGE_DRM_FORMAT_MODIFIER_EXTENSION_NAME)) {
                dev_exts.push_back(VK_EXT_EXTERNAL_MEMORY_DMA_BUF_EXTENSION_NAME);
                dev_exts.push_back(VK_EXT_IMAGE_DRM_FORMAT_MODIFIER_EXTENSION_NAME);
                has_dmabuf_ext_ = true;
                if (has_ext(VK_KHR_IMAGE_FORMAT_LIST_EXTENSION_NAME)) {
                    dev_exts.push_back(VK_KHR_IMAGE_FORMAT_LIST_EXTENSION_NAME);
                }
                if (has_ext(VK_EXT_QUEUE_FAMILY_FOREIGN_EXTENSION_NAME)) {
                    dev_exts.push_back(VK_EXT_QUEUE_FAMILY_FOREIGN_EXTENSION_NAME);
                    has_qf_foreign = true;
                }
            }
            if (has_ext(VK_KHR_EXTERNAL_SEMAPHORE_EXTENSION_NAME) &&
                has_ext(VK_KHR_EXTERNAL_SEMAPHORE_FD_EXTENSION_NAME)) {
                dev_exts.push_back(VK_KHR_EXTERNAL_SEMAPHORE_EXTENSION_NAME);
                dev_exts.push_back(VK_KHR_EXTERNAL_SEMAPHORE_FD_EXTENSION_NAME);
                has_ext_sem = true;
                has_ext_sem_fd = true;
            }
        }
    }

    // Enable Vulkan 1.2 timeline semaphores so we can wait directly on SteamVR's
    // per-texture OPAQUE_FD timeline semaphores (exact GPU sync on NVIDIA Linux!).
    bool want_timeline = false;
    VkPhysicalDeviceTimelineSemaphoreFeatures tl_feat{};
    tl_feat.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_TIMELINE_SEMAPHORE_FEATURES;
    if (vk12_inst && has_ext_sem && has_ext_sem_fd) {
        VkPhysicalDeviceProperties dev_props{};
        pfn_get_phys_props_(phys_, &dev_props);
        if (dev_props.apiVersion >= VK_API_VERSION_1_2) {
            if (pfn_get_phys_feats2_) {
                VkPhysicalDeviceFeatures2 feats2{};
                feats2.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2;
                feats2.pNext = &tl_feat;
                pfn_get_phys_feats2_(phys_, &feats2);
                want_timeline = (tl_feat.timelineSemaphore == VK_TRUE);
            } else {
                tl_feat.timelineSemaphore = VK_TRUE;
                want_timeline = true;
            }
        }
    }

    VkPhysicalDeviceShaderFloat16Int8Features half_feat{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SHADER_FLOAT16_INT8_FEATURES};
    bool want_half=false;
    if(vk12_inst && timing_props.apiVersion>=VK_API_VERSION_1_2 && pfn_get_phys_feats2_ &&
       perf_options_.half) {
        VkPhysicalDeviceFeatures2 f{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2};
        f.pNext=&half_feat;pfn_get_phys_feats2_(phys_,&f);
        want_half=half_feat.shaderFloat16;
        half_feat.shaderInt8=VK_FALSE;
    }
    autotune_variants_=perf_options_.joint;
    fused_warp_requested_=perf_options_.warp;
    fused_warp_supported_=false;
    if(vk12_inst && timing_props.apiVersion>=VK_API_VERSION_1_1 && pfn_get_phys_props2_ &&
       (fused_warp_requested_ || autotune_variants_)) {
        VkPhysicalDeviceSubgroupProperties sub{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SUBGROUP_PROPERTIES};
        VkPhysicalDeviceProperties2 p{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2};
        p.pNext=&sub;pfn_get_phys_props2_(phys_,&p);
        fused_warp_supported_=sub.subgroupSize==32 &&
            (sub.supportedStages&VK_SHADER_STAGE_COMPUTE_BIT) &&
            (sub.supportedOperations&VK_SUBGROUP_FEATURE_SHUFFLE_BIT) &&
            (sub.supportedOperations&VK_SUBGROUP_FEATURE_BASIC_BIT);
    }
    half_feat.pNext=want_timeline?&tl_feat:nullptr;
    VkDeviceCreateInfo dci{};
    dci.sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO;
    dci.pNext = want_half?static_cast<const void*>(&half_feat):
                want_timeline?static_cast<const void*>(&tl_feat):nullptr;
    dci.queueCreateInfoCount = 1;
    dci.pQueueCreateInfos = &qci;
    dci.enabledExtensionCount = static_cast<uint32_t>(dev_exts.size());
    dci.ppEnabledExtensionNames = dev_exts.data();

    VkResult device_result=pfn_create_device_(phys_,&dci,nullptr,&device_);
    if(device_result!=VK_SUCCESS && want_half) {
        want_half=false;dci.pNext=want_timeline?&tl_feat:nullptr;
        device_result=pfn_create_device_(phys_,&dci,nullptr,&device_);
    }
    if(device_result!=VK_SUCCESS && want_timeline) {
        want_timeline=false;dci.pNext=nullptr;
        device_result=pfn_create_device_(phys_,&dci,nullptr,&device_);
    }
    if(device_result!=VK_SUCCESS)return false;
    fused_half_supported_=want_half;

    LoadDeviceProcs();
    has_timeline_sem_ =
        want_timeline && pfn_create_sem_ && pfn_destroy_sem_ && pfn_wait_sems_ && pfn_import_sem_fd_;
    if (!pfn_create_image_ || !pfn_alloc_mem_ || !pfn_bind_img_mem_ || !pfn_queue_submit_) {
        return false;
    }

    pfn_get_dev_queue_(device_, queue_family_, 0, &queue_);

    VkCommandPoolCreateInfo cpci{};
    cpci.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO;
    cpci.flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT;
    cpci.queueFamilyIndex = queue_family_;
    if (pfn_create_cmd_pool_(device_, &cpci, nullptr, &cmd_pool_) != VK_SUCCESS) {
        return false;
    }

    VkCommandBufferAllocateInfo cbai{};
    cbai.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO;
    cbai.commandPool = cmd_pool_;
    cbai.level = VK_COMMAND_BUFFER_LEVEL_PRIMARY;
    cbai.commandBufferCount = 1;
    if (pfn_alloc_cmd_buf_(device_, &cbai, &cmd_buf_) != VK_SUCCESS) {
        return false;
    }

    VkFenceCreateInfo fci{};
    fci.sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO;
    if (pfn_create_fence_(device_, &fci, nullptr, &fence_) != VK_SUCCESS) {
        return false;
    }

    // Optional profiling, no extra GPU submission or query WAIT flag.
    adaptive_sampling_=perf_options_.adaptive;
    strict_read_hold_=perf_options_.strict;
    nonblocking_encode_=perf_options_.nonblocking;
    early_timeline_dispatch_=perf_options_.early;
    deferred_capture_=perf_options_.deferred;
    autotune_tiles_=perf_options_.tune;
    perf_cache_enabled_=perf_options_.pipeline_cache;
    if((perf_options_.timing||adaptive_sampling_||autotune_tiles_) && timestamp_bits_ &&
       pfn_create_query_pool_ && pfn_destroy_query_pool_ && pfn_reset_query_pool_cmd_ &&
       pfn_write_timestamp_ && pfn_get_query_results_) {
        VkQueryPoolCreateInfo qi{VK_STRUCTURE_TYPE_QUERY_POOL_CREATE_INFO};
        qi.queryType=VK_QUERY_TYPE_TIMESTAMP;qi.queryCount=4;
        if(pfn_create_query_pool_(device_,&qi,nullptr,&timestamp_pool_)!=VK_SUCCESS)
            timestamp_pool_=VK_NULL_HANDLE;
    }
    dp_out_.SetForeignQueueSupported(has_qf_foreign);
    dp_out_.BindVulkan(instance_, phys_, device_, queue_, queue_family_, mem_props_,
                       pfn_get_inst_, pfn_get_dev_proc_);
    ready_ = true;
    return true;
}

void LinuxDirectModeVulkan::ShutdownLocked() {
    // No worker may retain a VkFence/device after destruction.
    if(deferred_profile_pending_)RetireCaptureFenceLocked(UINT64_MAX);
    if (device_ && pfn_dev_wait_idle_) {
        pfn_dev_wait_idle_(device_);
    }
    fence_in_flight_ = false;
    capture_fence_frame_=0;
    deferred_retire_outstanding_=deferred_profile_pending_=false;
    capture_device_lost_=false;
    {std::lock_guard<std::mutex> lock(read_mu_);read_tracker_.Clear();}
    read_cv_.notify_all();
    dp_out_.Shutdown();
    DestroyNvencExportLocked();
    async_nvenc_worker_.Stop();
    CloseEncodedSockLocked();
    DestroyAllTimelineSemsLocked();
    DestroyAllTexturesLocked();
    DestroyResolveImageLocked();
    DestroyFusedNv12Locked();
    DestroyStreamAadtLocked();
    DestroyStagingLocked();
    DestroyDmabufExportLocked();
    CloseDmabufSocketLocked();
    if (device_) {
        tile_cache_.Save();
        SavePipelineCacheLocked();
        if(timestamp_pool_ && pfn_destroy_query_pool_)pfn_destroy_query_pool_(device_,timestamp_pool_,nullptr);
        timestamp_pool_=VK_NULL_HANDLE;
        if (fence_ && pfn_destroy_fence_) pfn_destroy_fence_(device_, fence_, nullptr);
        if (cmd_pool_ && pfn_destroy_cmd_pool_) pfn_destroy_cmd_pool_(device_, cmd_pool_, nullptr);
        if (pfn_destroy_device_) pfn_destroy_device_(device_, nullptr);
        device_ = VK_NULL_HANDLE;
        fence_ = VK_NULL_HANDLE;
        cmd_pool_ = VK_NULL_HANDLE;
        cmd_buf_ = VK_NULL_HANDLE;
    }
    if (instance_ && pfn_destroy_instance_) {
        pfn_destroy_instance_(instance_, nullptr);
        instance_ = VK_NULL_HANDLE;
    }
    if (shm_ptr_) {
        ::munmap(shm_ptr_, kShmTotalSize);
        shm_ptr_ = nullptr;
    }
    if (shm_fd_ >= 0) {
        ::close(shm_fd_);
        shm_fd_ = -1;
    }
    if (vk_lib_) {
        ::dlclose(vk_lib_);
        vk_lib_ = nullptr;
    }
    ready_ = false;
}

void LinuxDirectModeVulkan::OpenShm() {
    std::string path = GetShmFramePath();
    shm_fd_ = ::open(path.c_str(), O_RDWR | O_CREAT, 0666);
    if (shm_fd_ < 0) return;
    if (::ftruncate(shm_fd_, static_cast<off_t>(kShmTotalSize)) != 0) {
        ::close(shm_fd_);
        shm_fd_ = -1;
        return;
    }
    void* p = ::mmap(nullptr, kShmTotalSize, PROT_READ | PROT_WRITE, MAP_SHARED, shm_fd_, 0);
    if (p == MAP_FAILED) {
        ::close(shm_fd_);
        shm_fd_ = -1;
        return;
    }
    shm_ptr_ = static_cast<uint8_t*>(p);
}

void LinuxDirectModeVulkan::StartBackgroundThreads() {
    {
        std::lock_guard<std::mutex> jlk(job_mu_);
        worker_stop_ = false;
        job_pending_ = false;
    }
    if (!encode_thread_.joinable()) {
        encode_thread_ = std::thread(&LinuxDirectModeVulkan::EncodeWorkerLoop, this);
    }
    vsync_stop_.store(false, std::memory_order_release);
    if (!vsync_thread_.joinable()) {
        vsync_thread_ = std::thread(&LinuxDirectModeVulkan::VsyncAnnouncerLoop, this);
    }
}

void LinuxDirectModeVulkan::StopBackgroundThreads() {
    // Stop VSync announcer before encode worker (exact ALVR teardown order).
    vsync_stop_.store(true, std::memory_order_release);
    dp_vblank_cv_.notify_all();
    if (vsync_thread_.joinable()) {
        vsync_thread_.join();
    }
    uint64_t dropped = 0;
    {
        std::lock_guard<std::mutex> jlk(job_mu_);
        worker_stop_ = true;
        if (job_pending_) {
            CloseWaitFds(pending_job_.wait_fds);
            dropped = pending_job_.frame;
            job_pending_ = false;
        }
    }
    if (dropped != 0) MarkRead(dropped);
    read_cv_.notify_all();
    dp_vblank_cv_.notify_all();
    job_cv_.notify_all();
    if (encode_thread_.joinable()) {
        encode_thread_.join();
    }
}

void LinuxDirectModeVulkan::LoadInstanceProcs() {
    LoadInst(pfn_destroy_instance_, "vkDestroyInstance");
    LoadInst(pfn_enum_phys_, "vkEnumeratePhysicalDevices");
    LoadInst(pfn_get_phys_props_, "vkGetPhysicalDeviceProperties");
    LoadInst(pfn_get_phys_props2_, "vkGetPhysicalDeviceProperties2");
    LoadInst(pfn_get_phys_feats2_, "vkGetPhysicalDeviceFeatures2");
    LoadInst(pfn_get_mem_props_, "vkGetPhysicalDeviceMemoryProperties");
    LoadInst(pfn_get_qf_props_, "vkGetPhysicalDeviceQueueFamilyProperties");
    LoadInst(pfn_create_device_, "vkCreateDevice");
    LoadInst(pfn_get_dev_proc_, "vkGetDeviceProcAddr");
}

void LinuxDirectModeVulkan::LoadDeviceProcs() {
    LoadDev(pfn_destroy_device_, "vkDestroyDevice");
    LoadDev(pfn_create_pipeline_cache_,"vkCreatePipelineCache");
    LoadDev(pfn_destroy_pipeline_cache_,"vkDestroyPipelineCache");
    LoadDev(pfn_get_pipeline_cache_,"vkGetPipelineCacheData");
    LoadDev(pfn_dev_wait_idle_, "vkDeviceWaitIdle");
    LoadDev(pfn_get_dev_queue_, "vkGetDeviceQueue");
    LoadDev(pfn_create_image_, "vkCreateImage");
    LoadDev(pfn_destroy_image_, "vkDestroyImage");
    LoadDev(pfn_get_img_mem_reqs_, "vkGetImageMemoryRequirements");
    LoadDev(pfn_bind_img_mem_, "vkBindImageMemory");
    LoadDev(pfn_create_buf_, "vkCreateBuffer");
    LoadDev(pfn_destroy_buf_, "vkDestroyBuffer");
    LoadDev(pfn_get_buf_mem_reqs_, "vkGetBufferMemoryRequirements");
    LoadDev(pfn_bind_buf_mem_, "vkBindBufferMemory");
    LoadDev(pfn_alloc_mem_, "vkAllocateMemory");
    LoadDev(pfn_free_mem_, "vkFreeMemory");
    LoadDev(pfn_map_mem_, "vkMapMemory");
    LoadDev(pfn_unmap_mem_, "vkUnmapMemory");
    LoadDev(pfn_create_cmd_pool_, "vkCreateCommandPool");
    LoadDev(pfn_destroy_cmd_pool_, "vkDestroyCommandPool");
    LoadDev(pfn_alloc_cmd_buf_, "vkAllocateCommandBuffers");
    LoadDev(pfn_reset_cmd_buf_, "vkResetCommandBuffer");
    LoadDev(pfn_begin_cmd_buf_, "vkBeginCommandBuffer");
    LoadDev(pfn_end_cmd_buf_, "vkEndCommandBuffer");
    LoadDev(pfn_cmd_barrier_, "vkCmdPipelineBarrier");
    LoadDev(pfn_cmd_blit_img_, "vkCmdBlitImage");
    LoadDev(pfn_cmd_copy_img_, "vkCmdCopyImage");
    LoadDev(pfn_cmd_copy_img_to_buf_, "vkCmdCopyImageToBuffer");
    LoadDev(pfn_get_img_subres_layout_, "vkGetImageSubresourceLayout");
    LoadDev(pfn_create_fence_, "vkCreateFence");
    LoadDev(pfn_destroy_fence_, "vkDestroyFence");
    LoadDev(pfn_reset_fences_, "vkResetFences");
    LoadDev(pfn_wait_fences_, "vkWaitForFences");
    LoadDev(pfn_queue_submit_, "vkQueueSubmit");
    LoadDev(pfn_create_query_pool_,"vkCreateQueryPool");
    LoadDev(pfn_destroy_query_pool_,"vkDestroyQueryPool");
    LoadDev(pfn_reset_query_pool_cmd_,"vkCmdResetQueryPool");
    LoadDev(pfn_write_timestamp_,"vkCmdWriteTimestamp");
    LoadDev(pfn_get_query_results_,"vkGetQueryPoolResults");
    LoadDev(pfn_create_img_view_, "vkCreateImageView");
    LoadDev(pfn_destroy_img_view_, "vkDestroyImageView");
    LoadDev(pfn_create_sampler_, "vkCreateSampler");
    LoadDev(pfn_destroy_sampler_, "vkDestroySampler");
    LoadDev(pfn_create_shader_, "vkCreateShaderModule");
    LoadDev(pfn_destroy_shader_, "vkDestroyShaderModule");
    LoadDev(pfn_create_rp_, "vkCreateRenderPass");
    LoadDev(pfn_destroy_rp_, "vkDestroyRenderPass");
    LoadDev(pfn_create_fb_, "vkCreateFramebuffer");
    LoadDev(pfn_destroy_fb_, "vkDestroyFramebuffer");
    LoadDev(pfn_create_dsl_, "vkCreateDescriptorSetLayout");
    LoadDev(pfn_destroy_dsl_, "vkDestroyDescriptorSetLayout");
    LoadDev(pfn_create_desc_pool_, "vkCreateDescriptorPool");
    LoadDev(pfn_destroy_desc_pool_, "vkDestroyDescriptorPool");
    LoadDev(pfn_alloc_desc_, "vkAllocateDescriptorSets");
    LoadDev(pfn_update_desc_, "vkUpdateDescriptorSets");
    LoadDev(pfn_create_pipe_layout_, "vkCreatePipelineLayout");
    LoadDev(pfn_destroy_pipe_layout_, "vkDestroyPipelineLayout");
    LoadDev(pfn_create_gfx_pipes_, "vkCreateGraphicsPipelines");
    LoadDev(pfn_create_compute_pipes_, "vkCreateComputePipelines");
    LoadDev(pfn_cmd_dispatch_, "vkCmdDispatch");
    LoadDev(pfn_destroy_pipe_, "vkDestroyPipeline");
    LoadDev(pfn_cmd_begin_rp_, "vkCmdBeginRenderPass");
    LoadDev(pfn_cmd_end_rp_, "vkCmdEndRenderPass");
    LoadDev(pfn_cmd_bind_pipe_, "vkCmdBindPipeline");
    LoadDev(pfn_cmd_bind_desc_, "vkCmdBindDescriptorSets");
    LoadDev(pfn_cmd_push_const_, "vkCmdPushConstants");
    LoadDev(pfn_cmd_set_vp_, "vkCmdSetViewport");
    LoadDev(pfn_cmd_set_sc_, "vkCmdSetScissor");
    LoadDev(pfn_cmd_draw_, "vkCmdDraw");
    LoadDev(pfn_get_mem_fd_, "vkGetMemoryFdKHR");
    LoadDev(pfn_create_sem_, "vkCreateSemaphore");
    LoadDev(pfn_destroy_sem_, "vkDestroySemaphore");
    LoadDev(pfn_wait_sems_, "vkWaitSemaphores");
    LoadDev(pfn_import_sem_fd_, "vkImportSemaphoreFdKHR");
    LoadDev(pfn_get_sem_fd_,"vkGetSemaphoreFdKHR");
}
