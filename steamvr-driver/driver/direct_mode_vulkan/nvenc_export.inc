// Out-of-line LinuxDirectModeVulkan method definitions (nvenc_export.inc).
// Included at the bottom of direct_mode_vulkan.inc inside the anonymous namespace.

LinuxDirectModeVulkan::EncodeFrameResult LinuxDirectModeVulkan::RunEncodedFrame(const AsyncEncodeMeta& job,uint32_t eye_w,uint32_t eye_h,
                     uint32_t cur_enc_codec,uint32_t cur_idr_seq,
                     const float used_gaze_l[2],const float used_gaze_r[2],
                     int64_t cap_ns,int64_t vk_aadt_us,unsigned encode_slot,int64_t* out_nvenc_us,
                     uint64_t ready_value) {
        // Recheck at consumer entry. Dropping an unencoded frame preserves reference state.
        if(IsEncodeMetaStale(job)) { ++late_encode_drops_; return EncodeFrameResult::Skipped; }
        // Connection unavailability is not an encoder failure.
        if (!EnsureEncodedSockLocked()) { ++socket_skips_; return EncodeFrameResult::Skipped; }
        const int64_t enc_start_ms = NowEpochMs();
        auto t_enc_begin = std::chrono::steady_clock::now();
        bool need_idr = (cur_idr_seq != last_idr_seq_) || (enc_frame_index_ == 0) || enc_sock_reconnected_;
        last_idr_seq_ = cur_idr_seq;
        enc_sock_reconnected_ = false;
        uint32_t fidx = ++enc_frame_index_;
        if (fidx == 0) fidx = ++enc_frame_index_;

        bool sent=false, idr_l=false,idr_r=false;
        size_t size_l=0,size_r=0;
        int64_t enc_us=0;
        // Consume NVENC's host-visible bytes before unlocking; sendmsg
        // copies directly into the kernel, without an owning NAL vector.
        const auto send_pair=[&](pico_nvenc::DirectStereoNvenc::BitstreamView l,
                                 pico_nvenc::DirectStereoNvenc::BitstreamView r) {
            const int64_t enc_finish_ms=NowEpochMs();
            const auto send_begin=std::chrono::steady_clock::now();
            enc_us=std::chrono::duration_cast<std::chrono::microseconds>(send_begin-t_enc_begin).count();
            size_l=l.size;size_r=r.size;idr_l=l.idr;idr_r=r.idr;
            sent=SendEncodedStereoLocked(fidx,cur_enc_codec,eye_w,eye_h,idr_l,idr_r,
                job.pose_rot,job.pose_pos,used_gaze_l,used_gaze_r,job.pose_ts_ns,
                cap_ns,enc_start_ms,enc_finish_ms,{l.data,l.size},{r.data,r.size});
            const auto send_us=std::chrono::duration_cast<std::chrono::microseconds>(
                std::chrono::steady_clock::now()-send_begin).count();
            socket_us_sum_.fetch_add(static_cast<uint64_t>(send_us),std::memory_order_relaxed);
            ++socket_samples_;
            bytes_l_sum_.fetch_add(size_l, std::memory_order_relaxed);
            bytes_r_sum_.fetch_add(size_r, std::memory_order_relaxed);
            auto update_max = [](std::atomic<uint32_t>& dst, uint32_t v) {
                uint32_t cur = dst.load(std::memory_order_relaxed);
                while (v > cur && !dst.compare_exchange_weak(cur, v, std::memory_order_relaxed)) {}
            };
            update_max(bytes_l_max_, static_cast<uint32_t>(std::min<size_t>(size_l, UINT32_MAX)));
            update_max(bytes_r_max_, static_cast<uint32_t>(std::min<size_t>(size_r, UINT32_MAX)));
            if (idr_l) idr_l_cnt_.fetch_add(1, std::memory_order_relaxed);
            if (idr_r) idr_r_cnt_.fetch_add(1, std::memory_order_relaxed);
            if (sent) ++sent_pairs_; else ++socket_skips_;
        };
        const uint64_t done = ready_value ? (ready_value + 1u) : 0;
        bool encode_ok = false;
        if(perf_options_.copy) {
            nal_buf_l_.clear();
            nal_buf_r_.clear();
            idr_l = idr_r = false;
            encode_ok = nvenc_.WithStereoBitstreamsTimeline(
                need_idr, encode_slot, ready_value, done,
                [&](pico_nvenc::DirectStereoNvenc::BitstreamView l,
                    pico_nvenc::DirectStereoNvenc::BitstreamView r) {
                    nal_buf_l_.assign(l.data, l.data + l.size);
                    nal_buf_r_.assign(r.data, r.data + r.size);
                    idr_l = l.idr;
                    idr_r = r.idr;
                });
            if (encode_ok) {
                send_pair({nal_buf_l_.data(), nal_buf_l_.size(), idr_l},
                          {nal_buf_r_.data(), nal_buf_r_.size(), idr_r});
            }
        } else {
            encode_ok = nvenc_.WithStereoBitstreamsTimeline(
                need_idr, encode_slot, ready_value, done, send_pair);
        }
        bool ok = encode_ok;
        if (ready_value != 0 && encode_ok && !encode_timeline_state_[encode_slot].Returned(done)) {
            ok = false;
        }
        if(!sent)enc_sock_reconnected_=true;
        if(!ok) {
            ++encode_failures_;
            if(!enc_us)enc_us=std::chrono::duration_cast<std::chrono::microseconds>(
                std::chrono::steady_clock::now()-t_enc_begin).count();
        }
        if(out_nvenc_us) *out_nvenc_us=enc_us;
        if (timing_log_count_ < 5) {
            ++timing_log_count_;
            if (auto* log = vr::VRDriverLog()) {
                char msg[224];
                std::snprintf(msg, sizeof(msg),
                              "[pico_linux] Direct NVENC #%u (Worker): vk_aadt=%lldus nvenc_2eye=%lldus L=%zuB R=%zuB idr=%d\n",
                              timing_log_count_, static_cast<long long>(vk_aadt_us),
                              static_cast<long long>(enc_us), size_l, size_r,
                              (idr_l || idr_r) ? 1 : 0);
                log->Log(msg);
            }
        }
        return !ok ? EncodeFrameResult::Failed : (sent ? EncodeFrameResult::Encoded : EncodeFrameResult::Skipped);
}

LinuxDirectModeVulkan::EncodeFrameResult LinuxDirectModeVulkan::RunEncodedFrameImpl(const AsyncEncodeMeta& job,uint32_t eye_w,uint32_t eye_h,
                     uint32_t cur_enc_codec,uint32_t cur_idr_seq,
                     const float used_gaze_l[2],const float used_gaze_r[2],
                     int64_t cap_ns,int64_t vk_aadt_us,unsigned encode_slot,int64_t* out_nvenc_us) {
    return RunEncodedFrame(job,eye_w,eye_h,cur_enc_codec,cur_idr_seq,
        used_gaze_l,used_gaze_r,cap_ns,vk_aadt_us,encode_slot,out_nvenc_us,0);
}

bool LinuxDirectModeVulkan::DrainAsyncNvencLocked() {
    if(!async_outstanding_) return true;
    async_nvenc_worker_.Wait();
    async_outstanding_=false;
    async_last_us_=async_encode_us_;
    if(async_encode_result_==EncodeFrameResult::Failed) {
        fused_failed_=true;
        enc_sock_reconnected_=true;
        return false;
    }
    return true;
}

bool LinuxDirectModeVulkan::TryEnableAsyncNvencLocked(uint64_t bytes) {
    if(!perf_options_.async || !bytes || bytes>64ULL*1024u*1024u) return false;
    VkBuffer buf=VK_NULL_HANDLE;
    VkDeviceMemory mem=VK_NULL_HANDLE;
    int fd=-1;
    auto fail=[&] {
        if(fd>=0) ::close(fd);
        if(buf) pfn_destroy_buf_(device_,buf,nullptr);
        if(mem) pfn_free_mem_(device_,mem,nullptr);
        return false;
    };
    VkExternalMemoryBufferCreateInfo ext{VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_BUFFER_CREATE_INFO};
    ext.handleTypes=VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT;
    VkBufferCreateInfo info{VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO};
    info.pNext=&ext;info.size=bytes;info.usage=VK_BUFFER_USAGE_STORAGE_BUFFER_BIT|VK_BUFFER_USAGE_TRANSFER_DST_BIT;
    info.sharingMode=VK_SHARING_MODE_EXCLUSIVE;
    if(pfn_create_buf_(device_,&info,nullptr,&buf)!=VK_SUCCESS)return fail();
    VkMemoryRequirements req{};
    pfn_get_buf_mem_reqs_(device_,buf,&req);
    const uint32_t type=FindMemoryType(req.memoryTypeBits,VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
    if(type==UINT32_MAX)return fail();
    VkMemoryDedicatedAllocateInfo dedicated{VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO};
    dedicated.buffer=buf;
    VkExportMemoryAllocateInfo export_info{VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO};
    export_info.pNext=&dedicated;export_info.handleTypes=VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT;
    VkMemoryAllocateInfo alloc{VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO};
    alloc.pNext=&export_info;alloc.allocationSize=req.size;alloc.memoryTypeIndex=type;
    if(pfn_alloc_mem_(device_,&alloc,nullptr,&mem)!=VK_SUCCESS ||
        pfn_bind_buf_mem_(device_,buf,mem,0)!=VK_SUCCESS)return fail();
    VkMemoryGetFdInfoKHR get{VK_STRUCTURE_TYPE_MEMORY_GET_FD_INFO_KHR};
    get.memory=mem;get.handleType=VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT;
    if(pfn_get_mem_fd_(device_,&get,&fd)!=VK_SUCCESS || fd<0)return fail();
    if(!nvenc_.EnableStereoSecondSlot(fd,req.size,bytes))return fail();
    nvenc_second_buf_=buf;nvenc_second_mem_=mem;
    return true;
}

bool LinuxDirectModeVulkan::EnsureNvencExportLocked(uint32_t eye_w, uint32_t eye_h, uint32_t fps,
                             uint32_t codec, uint32_t bitrate_kbps, uint32_t nv12_pitch) {
    if (nvenc_disabled_) return false;
    if (nvenc_.IsReady() && nvenc_.Width() == eye_w && nvenc_.Height() == eye_h &&
        nvenc_.Codec() == codec && nvenc_.Fps() == fps &&
        nvenc_export_buf_ != VK_NULL_HANDLE && nvenc_export_pitch_ == nv12_pitch) {
        if (nvenc_.BitrateKbps() == bitrate_kbps) {
            return true;
        }
        if (!DrainAsyncNvencLocked()) return false;
        if (nvenc_.ReconfigureBitrate(bitrate_kbps)) {
            return true;
        }
    }
    DestroyNvencExportLocked();
    if (!device_ || !pfn_get_mem_fd_ || !pfn_create_buf_ || !pfn_alloc_mem_ || !pfn_bind_buf_mem_) {
        if (!nv12_pitch) nvenc_disabled_ = true;
        return false;
    }

    const uint64_t buf_bytes = nv12_pitch ? uint64_t(nv12_pitch) * eye_h * 3ULL :
        uint64_t(eye_w) * eye_h * 8ULL;
    VkExternalMemoryBufferCreateInfo emb{};
    emb.sType = VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_BUFFER_CREATE_INFO;
    emb.handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT;

    VkBufferCreateInfo bci{};
    bci.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO;
    bci.pNext = &emb;
    bci.size = buf_bytes;
    bci.usage = VK_BUFFER_USAGE_TRANSFER_DST_BIT | (nv12_pitch ? VK_BUFFER_USAGE_STORAGE_BUFFER_BIT : 0u);
    bci.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
    if (pfn_create_buf_(device_, &bci, nullptr, &nvenc_export_buf_) != VK_SUCCESS) {
        if (!nv12_pitch) nvenc_disabled_ = true;
        return false;
    }

    VkMemoryRequirements req{};
    pfn_get_buf_mem_reqs_(device_, nvenc_export_buf_, &req);
    uint32_t mem_type = FindMemoryType(req.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
    if (mem_type == UINT32_MAX) {
        DestroyNvencExportLocked();
        if (!nv12_pitch) nvenc_disabled_ = true;
        return false;
    }

    VkMemoryDedicatedAllocateInfo ded{};
    ded.sType = VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO;
    ded.buffer = nvenc_export_buf_;

    VkExportMemoryAllocateInfo exp{};
    exp.sType = VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO;
    exp.pNext = &ded;
    exp.handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT;

    VkMemoryAllocateInfo mai{};
    mai.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
    mai.pNext = &exp;
    mai.allocationSize = req.size;
    mai.memoryTypeIndex = mem_type;
    if (pfn_alloc_mem_(device_, &mai, nullptr, &nvenc_export_mem_) != VK_SUCCESS ||
        pfn_bind_buf_mem_(device_, nvenc_export_buf_, nvenc_export_mem_, 0) != VK_SUCCESS) {
        DestroyNvencExportLocked();
        if (!nv12_pitch) nvenc_disabled_ = true;
        return false;
    }

    VkMemoryGetFdInfoKHR fg{};
    fg.sType = VK_STRUCTURE_TYPE_MEMORY_GET_FD_INFO_KHR;
    fg.memory = nvenc_export_mem_;
    fg.handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT;
    int fd = -1;
    if (pfn_get_mem_fd_(device_, &fg, &fd) != VK_SUCCESS || fd < 0) {
        DestroyNvencExportLocked();
        if (!nv12_pitch) nvenc_disabled_ = true;
        return false;
    }

    std::string err;
    if (!nvenc_.Init(vk_uuid_, has_uuid_, fd, req.size, buf_bytes,
                     eye_w, eye_h, fps, codec, bitrate_kbps, &err, 0, false, nv12_pitch,
                     NV_ENC_BUFFER_FORMAT_UNDEFINED, false, 0, -1, -1, -1,
                     perf_options_.cuda_sched)) {
        if (fd >= 0) ::close(fd);
        if (auto* log = vr::VRDriverLog()) {
            char msg[256];
            std::snprintf(msg, sizeof(msg),
                          "[pico_linux] Direct NVENC init failed (%s); falling back to SHM\n",
                          err.c_str());
            log->Log(msg);
        }
        DestroyNvencExportLocked();
        if (!nv12_pitch) nvenc_disabled_ = true;
        return false;
    }

    nvenc_export_pitch_ = nv12_pitch;
    // Keep the IPC serial alive across same-socket encoder recreation:
    // if the first IDR fails to encode, its retry must not look older
    // than the previous encoder's final pair.
    enc_sock_reconnected_ = true;
    const bool async_enabled=nv12_pitch && TryEnableAsyncNvencLocked(buf_bytes);
    if(nv12_pitch)TryEnableEncodeTimelineLocked(async_enabled?2u:1u);
    if (auto* log = vr::VRDriverLog()) {
        char msg[224];
        std::snprintf(msg, sizeof(msg),
                      "[pico_linux] Zero-copy Vulkan->CUDA->NVENC active: 2x %ux%u@%ufps codec=%u bitrate=%ukbps/eye fused_nv12=%d async_nvenc=%d\n",
                      eye_w, eye_h, fps, codec, bitrate_kbps, nv12_pitch ? 1 : 0, async_enabled ? 1 : 0);
        log->Log(msg);
    }
    return true;
}

void LinuxDirectModeVulkan::TryEnableEncodeTimelineLocked(unsigned count) {
    if(!perf_options_.external||!has_timeline_sem_||!pfn_get_sem_fd_)return;
    auto props=reinterpret_cast<PFN_vkGetPhysicalDeviceExternalSemaphoreProperties>(pfn_get_inst_(instance_,"vkGetPhysicalDeviceExternalSemaphoreProperties"));
    if(!props)return;
    VkSemaphoreTypeCreateInfo type{VK_STRUCTURE_TYPE_SEMAPHORE_TYPE_CREATE_INFO};type.semaphoreType=VK_SEMAPHORE_TYPE_TIMELINE;
    VkPhysicalDeviceExternalSemaphoreInfo query{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_SEMAPHORE_INFO};
    query.pNext=&type;query.handleType=VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD_BIT;
    VkExternalSemaphoreProperties support{VK_STRUCTURE_TYPE_EXTERNAL_SEMAPHORE_PROPERTIES};props(phys_,&query,&support);
    if(!(support.externalSemaphoreFeatures&VK_EXTERNAL_SEMAPHORE_FEATURE_EXPORTABLE_BIT))return;
    for(unsigned slot=0;slot<count;++slot){
        VkExportSemaphoreCreateInfo ext{VK_STRUCTURE_TYPE_EXPORT_SEMAPHORE_CREATE_INFO};
        ext.handleTypes=VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD_BIT;
        type.pNext=&ext;
        VkSemaphoreCreateInfo ci{VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO};ci.pNext=&type;
        VkSemaphore sem=VK_NULL_HANDLE;
        if(pfn_create_sem_(device_,&ci,nullptr,&sem)!=VK_SUCCESS)continue;
        VkSemaphoreGetFdInfoKHR get{VK_STRUCTURE_TYPE_SEMAPHORE_GET_FD_INFO_KHR};get.semaphore=sem;get.handleType=VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD_BIT;
        int fd=-1;
        if(pfn_get_sem_fd_(device_,&get,&fd)==VK_SUCCESS && fd>=0 && nvenc_.ImportStereoTimeline(slot,fd)) {
            encode_timeline_[slot]=sem;
        } else {
            if(fd>=0)::close(fd);
            pfn_destroy_sem_(device_,sem,nullptr);
        }
    }
    if(auto* log=vr::VRDriverLog()) {
        char msg[128];std::snprintf(msg,sizeof(msg),"[pico_linux] External encode timeline: slots=%d,%d\n",int(encode_timeline_[0]!=VK_NULL_HANDLE),int(encode_timeline_[1]!=VK_NULL_HANDLE));log->Log(msg);
    }
}

void LinuxDirectModeVulkan::DestroyNvencExportLocked() {
    DrainAsyncNvencLocked();
    InvalidateFusedDescriptorsLocked();
    nvenc_.Shutdown();
    for(unsigned slot=0;slot<2;++slot){
        if(device_&&encode_timeline_[slot])pfn_destroy_sem_(device_,encode_timeline_[slot],nullptr);
        encode_timeline_[slot]=VK_NULL_HANDLE;encode_timeline_state_[slot]={};
    }
    if (device_) {
        if (nvenc_export_buf_ && pfn_destroy_buf_)
            pfn_destroy_buf_(device_, nvenc_export_buf_, nullptr);
        if (nvenc_export_mem_ && pfn_free_mem_)
            pfn_free_mem_(device_, nvenc_export_mem_, nullptr);
    }
    if(device_ && nvenc_second_buf_) pfn_destroy_buf_(device_,nvenc_second_buf_,nullptr);
    if(device_ && nvenc_second_mem_) pfn_free_mem_(device_,nvenc_second_mem_,nullptr);
    nvenc_second_buf_=VK_NULL_HANDLE;nvenc_second_mem_=VK_NULL_HANDLE;
    next_nvenc_slot_=0;
    nvenc_export_buf_ = VK_NULL_HANDLE;
    nvenc_export_mem_ = VK_NULL_HANDLE;
    nvenc_export_pitch_ = 0;
    nvenc_external_owned_[0]=nvenc_external_owned_[1]=false;
}

void LinuxDirectModeVulkan::CloseEncodedSockLocked() {
    if (enc_sock_fd_ >= 0) {
        ::close(enc_sock_fd_);
        enc_sock_fd_ = -1;
    }
}

bool LinuxDirectModeVulkan::EnsureEncodedSockLocked() {
    if (enc_sock_fd_ >= 0) return true;
    auto now = std::chrono::steady_clock::now();
    if (now - last_enc_sock_try_ < std::chrono::milliseconds(200)) return false;
    last_enc_sock_try_ = now;

    int fd = ::socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    if (fd < 0) return false;
    sockaddr_un addr{};
    addr.sun_family = AF_UNIX;
    std::string path = GetEncodedSocketPath();
    if (path.size() >= sizeof(addr.sun_path)) {
        ::close(fd);
        return false;
    }
    std::strncpy(addr.sun_path, path.c_str(), sizeof(addr.sun_path) - 1);
    if (::connect(fd, reinterpret_cast<sockaddr*>(&addr), sizeof(addr)) != 0) {
        ::close(fd);
        return false;
    }
    int sndbuf = 4 * 1024 * 1024;
    ::setsockopt(fd, SOL_SOCKET, SO_SNDBUF, &sndbuf, sizeof(sndbuf));
    enc_sock_fd_ = fd;
    enc_sock_reconnected_ = true;
    return true;
}

bool LinuxDirectModeVulkan::SendEncodedStereoLocked(uint32_t frame_index,uint32_t codec,uint32_t width,uint32_t height,
                             bool idr_l,bool idr_r,const float rot[4],const float pos[3],
                             const float gaze_l[2],const float gaze_r[2],int64_t pose_ts_ns,
                             int64_t cap_ts_ns,int64_t enc_start_ms,int64_t enc_finish_ms,
                             std::span<const uint8_t> left,std::span<const uint8_t> right) {
    if(left.empty() || right.empty() || enc_sock_fd_<0)return false;
    EncodedEyePacketHeader headers[2]{};
    const std::span<const uint8_t> payloads[2]{left,right};
    const float* gazes[2]{gaze_l,gaze_r};
    const bool idrs[2]{idr_l,idr_r};
    iovec vec[4]{};
    for(uint32_t eye=0;eye<2;++eye){
        auto& hdr=headers[eye];
        hdr.magic=kEncodedMagic;hdr.eye=eye;hdr.frame_index=frame_index;hdr.codec=codec;
        hdr.width=width;hdr.height=height;hdr.payload_len=static_cast<uint32_t>(payloads[eye].size());
        hdr.flags=idrs[eye]?1u:0u;
        for(int i=0;i<4;++i)hdr.orientation[i]=rot[i];
        for(int i=0;i<3;++i)hdr.position[i]=pos[i];
        hdr.gaze[0]=gazes[eye][0];hdr.gaze[1]=gazes[eye][1];
        hdr.pose_ts_ns=pose_ts_ns;hdr.capture_ts_ns=cap_ts_ns;
        hdr.encode_start_ms=enc_start_ms;hdr.encode_finish_ms=enc_finish_ms;
        vec[eye*2]={&hdr,sizeof(hdr)};
        vec[eye*2+1]={const_cast<uint8_t*>(payloads[eye].data()),payloads[eye].size()};
    }
    // Same wire byte order, normally one syscall for both eyes.
    // A partial pair is fatal to framing: close and force IDR on reconnect.
    // Borrowed NVENC locks must not be held across a long blocked send.
    const int budget_ms=nvenc_second_buf_ ? 8 : 100;
    if(!pico_nv12::SendVectors(enc_sock_fd_,vec,4,budget_ms)){
        CloseEncodedSockLocked();
        enc_sock_reconnected_=true;
        return false;
    }
    return true;
}
