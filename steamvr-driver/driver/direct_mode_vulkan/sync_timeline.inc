// Out-of-line LinuxDirectModeVulkan method definitions (sync_timeline.inc).
// Included at the bottom of direct_mode_vulkan.inc inside the anonymous namespace.

void LinuxDirectModeVulkan::CollectCaptureProfileLocked(const pico_nv12::AxisKey* axis_pending,const bool* axis_generated,
                                bool use_fused,bool tuning,bool adapt_frame,unsigned variant_mask,
                                bool sample_ts) {
    for(unsigned eye=0;eye<2;++eye)if(axis_generated[eye])fused_axis_keys_[eye]=axis_pending[eye];
    if(sample_ts && timestamp_pool_) {
        uint64_t ticks[4]{};
        const uint32_t count=use_fused?4u:2u;
        if(pfn_get_query_results_(device_,timestamp_pool_,0,count,count*sizeof(uint64_t),ticks,sizeof(uint64_t),
                VK_QUERY_RESULT_64_BIT)==VK_SUCCESS) {
            const double gpu_us=pico_nv12::TimestampMicros(ticks[0],ticks[1],timestamp_bits_,timestamp_period_ns_);
            if(gpu_us>=0 && gpu_us<1e7) {
                ++gpu_samples_;
                gpu_us_sum_+=static_cast<uint64_t>(gpu_us+0.5);
                double fused_us=-1;
                if(use_fused) {
                    fused_us=pico_nv12::TimestampMicros(ticks[2],ticks[3],timestamp_bits_,timestamp_period_ns_);
                    if(fused_us>0 && fused_us<1e7){++fused_gpu_samples_;fused_gpu_us_sum_+=static_cast<uint64_t>(fused_us+.5);}
                }
                if(tuning) {
                    if(tile_tuner_.Observe(fused_us)) {
                        tile_cache_.Store({tile_record_key_,tile_tuner_.Median(0),tile_tuner_.BestAlternate(),tile_tuner_.Choice(),0});
                        if(auto* log=vr::VRDriverLog()) {
                            char msg[224];
                            const unsigned winner=tile_tuner_.Choice();
                            std::snprintf(msg,sizeof(msg),"[pico_linux] Variant autotune: mask=%x medians=[%.1f,%.1f,%.1f,%.1f]us selected=%u tile=%s warp=%d\n",
                                variant_mask,tile_tuner_.Median(0),tile_tuner_.Median(1),tile_tuner_.Median(2),tile_tuner_.Median(3),
                                winner,(fused_primary_wide_!=bool(winner&1u))?"64x8":"32x16",
                                int(fused_warp_active_!=bool(winner&2u)));
                            log->Log(msg);
                        }
                    }
                } else if(adapt_frame) sampling_quality_.Observe(gpu_us,GetVsyncInterval().count()/1000.0);
            }
        }
    }

}

bool LinuxDirectModeVulkan::RetireCaptureFenceLocked(uint64_t timeout) {
    if(!fence_in_flight_)return !capture_device_lost_;
    if(!device_||!fence_||!pfn_wait_fences_)return false;
    VkResult result=VK_NOT_READY;
    if(deferred_retire_outstanding_) {
        pico_nv12::CaptureCompletion::Result completed{};
        if(!capture_completion_.Get(completed,timeout!=0))return false;
        deferred_retire_outstanding_=false;
        result=static_cast<VkResult>(completed.status);
        deferred_retire_time_=completed.time;
    }
    if(result!=VK_SUCCESS && result!=VK_ERROR_DEVICE_LOST) {
        result=pfn_wait_fences_(device_,1,&fence_,VK_TRUE,timeout);
        if(result==VK_SUCCESS)deferred_retire_time_=std::chrono::steady_clock::now();
    }
    if(result!=VK_SUCCESS && result!=VK_ERROR_DEVICE_LOST)return false;
    fence_in_flight_=false;
    const auto frame=capture_fence_frame_;capture_fence_frame_=0;
    MarkRead(frame);
    if(deferred_profile_pending_) {
        if(result==VK_SUCCESS) {
            const auto& p=deferred_capture_profile_;
            ++deferred_capture_samples_;
            deferred_capture_us_sum_+=static_cast<uint64_t>(std::max<int64_t>(0,
                std::chrono::duration_cast<std::chrono::microseconds>(deferred_retire_time_-p.submitted).count()));
            CollectCaptureProfileLocked(p.axis,p.generated,true,p.tuning,p.adapt,p.mask,p.sample_ts);
        }
        deferred_profile_pending_=false;
    }
    if(result==VK_ERROR_DEVICE_LOST)capture_device_lost_=true;
    return result==VK_SUCCESS;
}

VkSemaphore LinuxDirectModeVulkan::ImportTimelineLocked(uint64_t sem_handle) {
    if(!has_timeline_sem_ || !device_ || !pfn_create_sem_ || !pfn_import_sem_fd_ || !pfn_wait_sems_)
        return VK_NULL_HANDLE;
    auto it = timeline_sems_.find(sem_handle);
    if (it == timeline_sems_.end()) {
        int fd = steamvr_sync_.DupFd(sem_handle);
        if (fd < 0) return VK_NULL_HANDLE;
        VkSemaphoreTypeCreateInfo stci{};
        stci.sType = VK_STRUCTURE_TYPE_SEMAPHORE_TYPE_CREATE_INFO;
        stci.semaphoreType = VK_SEMAPHORE_TYPE_TIMELINE;
        stci.initialValue = 0;
        VkSemaphoreCreateInfo sci{};
        sci.sType = VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO;
        sci.pNext = &stci;
        VkSemaphore sem = VK_NULL_HANDLE;
        if (pfn_create_sem_(device_, &sci, nullptr, &sem) != VK_SUCCESS || sem == VK_NULL_HANDLE) {
            ::close(fd);
            return VK_NULL_HANDLE;
        }
        VkImportSemaphoreFdInfoKHR isi{};
        isi.sType = VK_STRUCTURE_TYPE_IMPORT_SEMAPHORE_FD_INFO_KHR;
        isi.semaphore = sem;
        isi.flags = 0;
        isi.handleType = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD_BIT;
        isi.fd = fd;
        if (pfn_import_sem_fd_(device_, &isi) != VK_SUCCESS) {
            ::close(fd);
            if (pfn_destroy_sem_) pfn_destroy_sem_(device_, sem, nullptr);
            return VK_NULL_HANDLE;
        }
        // Vulkan now owns `fd` on successful import.
        it = timeline_sems_.emplace(sem_handle, sem).first;
    }
    return it->second;
}

bool LinuxDirectModeVulkan::WaitEncodeTimeline(VkSemaphore sem,uint64_t value,uint64_t timeout) const {
    if(!sem||!device_||!pfn_wait_sems_)return false;
    VkSemaphoreWaitInfo wi{VK_STRUCTURE_TYPE_SEMAPHORE_WAIT_INFO};
    wi.semaphoreCount=1;wi.pSemaphores=&sem;wi.pValues=&value;
    return pfn_wait_sems_(device_,&wi,timeout)==VK_SUCCESS;
}

void LinuxDirectModeVulkan::CollectWriterTimelinePair(const SubmittedLayer& layer, WriterTimelineBatch& targets) {
    if (!has_timeline_sem_) return;
    const uint64_t handles[]{layer.left, layer.right};
    for (const auto handle : handles) {
        const uint64_t semaphore = steamvr_sync_.SemaphoreOf(handle);
        uint64_t value = 0;
        const bool usable = semaphore != 0 && steamvr_sync_.Value(semaphore, &value);
        targets.Add(usable ? semaphore : 0, value);
    }
}

LinuxDirectModeVulkan::VulkanWriterTimelineBatch LinuxDirectModeVulkan::ImportWriterTimelineTargetsLocked(const WriterTimelineBatch& targets) {
    VulkanWriterTimelineBatch imported{};
    imported.missing = targets.missing;
    for (uint32_t i = 0; i < targets.count; ++i) {
        imported.Add(ImportTimelineLocked(targets.handles[i]), targets.values[i]);
    }
    return imported;
}

LinuxDirectModeVulkan::TimelineWaitResult LinuxDirectModeVulkan::WaitWriterTimelinesLocked(
    const WriterTimelineBatch& targets, std::chrono::steady_clock::time_point deadline) {
    const auto imported = ImportWriterTimelineTargetsLocked(targets);
    // Keep the streaming rule: failure to import any known target rejects the frame.
    if (imported.missing != targets.missing) return TimelineWaitResult::NotImportable;
    return WaitImportedWritersLocked(imported, deadline);
}

LinuxDirectModeVulkan::TimelineWaitResult LinuxDirectModeVulkan::WaitImportedWritersLocked(
    const VulkanWriterTimelineBatch& imported, std::chrono::steady_clock::time_point deadline) {
    if (!imported.count) return TimelineWaitResult::NotImportable;
    const auto remaining = std::chrono::duration_cast<std::chrono::nanoseconds>(
        deadline - std::chrono::steady_clock::now()).count();
    if (remaining <= 0) return TimelineWaitResult::TimedOut;

    VkSemaphoreWaitInfo wait{VK_STRUCTURE_TYPE_SEMAPHORE_WAIT_INFO};
    wait.semaphoreCount = imported.count;
    wait.pSemaphores = imported.handles;
    wait.pValues = imported.values;
    return pfn_wait_sems_(device_, &wait, static_cast<uint64_t>(remaining)) == VK_SUCCESS
        ? TimelineWaitResult::Reached : TimelineWaitResult::TimedOut;
}

void LinuxDirectModeVulkan::DestroyTimelineSemLocked(uint64_t sem_handle) {
    if (sem_handle == 0) return;
    auto it = timeline_sems_.find(sem_handle);
    if (it != timeline_sems_.end()) {
        if (device_ && it->second && pfn_destroy_sem_) {
            pfn_destroy_sem_(device_, it->second, nullptr);
        }
        timeline_sems_.erase(it);
    }
}

void LinuxDirectModeVulkan::DestroyAllTimelineSemsLocked() {
    if (device_ && pfn_destroy_sem_) {
        for (auto& [h, sem] : timeline_sems_) {
            if (sem) pfn_destroy_sem_(device_, sem, nullptr);
        }
    }
    timeline_sems_.clear();
    steamvr_sync_.ForgetAll();
}
