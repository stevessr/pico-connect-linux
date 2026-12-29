// InitKmsAsync, StopKmsAsync, AcquireKmsBuffer, QueueKmsFlip, KmsWatchLoop, and KmsFlipLoop (part 3/3 of drm_lease_submit.inc).
// Included in order by ../drm_lease_submit.inc inside namespace pico_dp.

inline bool LinuxDpDirectOutput::InitKmsAsync() {
    kms_async_ = false;
    if (!kms_.HasInFence() || !pfn_get_sem_fd_ || !pfn_create_cmd_pool_ || !pfn_alloc_cmd_bufs_ ||
        !pfn_create_fence_ || !pfn_get_fence_status_ || !pfn_wait_fences_) {
        DpLog("[pico_dp] KMS: async present unavailable (in_fence=%d sem_fd=%d)\n", kms_.HasInFence() ? 1 : 0,
              pfn_get_sem_fd_ ? 1 : 0);
        return false;
    }
    VkCommandPoolCreateInfo cpci{};
    cpci.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO;
    cpci.flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT;
    cpci.queueFamilyIndex = queue_family_;
    if (pfn_create_cmd_pool_(device_, &cpci, nullptr, &kms_cmd_pool_) != VK_SUCCESS) return false;
    for (auto& kb : kms_bufs_) {
        VkCommandBufferAllocateInfo cai{};
        cai.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO;
        cai.commandPool = kms_cmd_pool_;
        cai.level = VK_COMMAND_BUFFER_LEVEL_PRIMARY;
        cai.commandBufferCount = 1;
        if (pfn_alloc_cmd_bufs_(device_, &cai, &kb.cmd) != VK_SUCCESS) return false;
        VkFenceCreateInfo fci{};
        fci.sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO;
        fci.flags = VK_FENCE_CREATE_SIGNALED_BIT;
        if (pfn_create_fence_(device_, &fci, nullptr, &kb.fence) != VK_SUCCESS) return false;
        VkExportSemaphoreCreateInfo esci{};
        esci.sType = VK_STRUCTURE_TYPE_EXPORT_SEMAPHORE_CREATE_INFO;
        esci.handleTypes = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT;
        VkSemaphoreCreateInfo sci{};
        sci.sType = VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO;
        sci.pNext = &esci;
        if (pfn_create_sem_(device_, &sci, nullptr, &kb.done_sem) != VK_SUCCESS) return false;
    }
    {
        std::lock_guard<std::mutex> lk(kq_mu_);
        kq_stop_ = false;
        kms_flip_fails_ = 0;
        kms_lost_.store(false, std::memory_order_release);
        kq_on_screen_ = -1;
        kq_queued_ = -1;
        kq_pending_ = KqPending{};
        kq_late_run_ = 0;
        kq_watch_.clear();
        lead_samples_.clear();
    }
    kq_flip_thread_ = std::thread([this] { KmsFlipLoop(); });
    kq_watch_thread_ = std::thread([this] { KmsWatchLoop(); });
    kms_async_ = true;
    DpLog("[pico_dp] KMS: async present enabled (GPU waits SteamVR timelines, IN_FENCE_FD flips)\n");
    return true;
}

inline void LinuxDpDirectOutput::StopKmsAsync() {
    {
        std::lock_guard<std::mutex> lk(kq_mu_);
        kq_stop_ = true;
    }
    kq_cv_.notify_all();
    if (kq_flip_thread_.joinable()) kq_flip_thread_.join();
    if (kq_watch_thread_.joinable()) kq_watch_thread_.join();
    std::lock_guard<std::mutex> lk(kq_mu_);
    if (kq_pending_.fd >= 0) ::close(kq_pending_.fd);
    kq_pending_ = KqPending{};
    kms_async_ = false;
}

inline int LinuxDpDirectOutput::AcquireKmsBuffer() {
    std::unique_lock<std::mutex> lk(kq_mu_);
    const int n = static_cast<int>(kms_bufs_.size());
    const auto deadline = std::chrono::steady_clock::now() + std::chrono::milliseconds(2);
    for (;;) {
        int pick = -1;
        for (int k = 0; k < n; ++k) {
            const int i = static_cast<int>((kms_next_ + static_cast<uint32_t>(k)) % static_cast<uint32_t>(n));
            if (i != kq_on_screen_ && i != kq_queued_ && i != kq_pending_.buf && !kms_bufs_[i].watch_pending) {
                pick = i;
                break;
            }
        }
        if (pick < 0 && kq_pending_.buf >= 0 && !kms_bufs_[kq_pending_.buf].watch_pending) {
            pick = kq_pending_.buf;  // drop the stale, never-committed frame
            if (kq_pending_.fd >= 0) ::close(kq_pending_.fd);
            kq_pending_ = KqPending{};
            ++kq_dropped_;
        }
        if (pick >= 0) {
            kms_next_ = static_cast<uint32_t>((pick + 1) % n);
            lk.unlock();
            // Normally already signaled (the watcher saw it); never block long here.
            if (pfn_get_fence_status_(device_, kms_bufs_[pick].fence) != VK_SUCCESS) {
                pfn_wait_fences_(device_, 1, &kms_bufs_[pick].fence, VK_TRUE, 50'000'000ULL);
            }
            return pick;
        }
        if (kq_cv_.wait_until(lk, deadline) == std::cv_status::timeout) {
            if ((++kq_busy_drops_ % 90u) == 1u) {
                DpLog("[pico_dp] KMS: GPU behind, all scanout buffers busy; dropping frame "
                      "(on_screen=%d queued=%d pending=%d drops=%llu)\n",
                      kq_on_screen_, kq_queued_, kq_pending_.buf,
                      static_cast<unsigned long long>(kq_busy_drops_));
            }
            return -1;
        }
    }
}

inline void LinuxDpDirectOutput::QueueKmsFlip(int buf, int sync_fd, uint64_t frame, std::chrono::steady_clock::time_point present_tp) {
    {
        std::lock_guard<std::mutex> lk(kq_mu_);
        if (kq_pending_.fd >= 0) ::close(kq_pending_.fd);
        if (kq_pending_.buf >= 0) ++kq_dropped_;
        kq_pending_ = KqPending{buf, sync_fd, frame, present_tp};
        kms_bufs_[buf].watch_pending = true;
        kq_watch_.push_back(buf);
    }
    kq_cv_.notify_all();
}

inline void LinuxDpDirectOutput::KmsWatchLoop() {
    pico_rt::ConfigureRealtimeMediaThread("dp-kms-watch");
    std::unique_lock<std::mutex> lk(kq_mu_);
    while (!kq_stop_) {
        if (kq_watch_.empty()) {
            kq_cv_.wait_for(lk, std::chrono::milliseconds(100));
            continue;
        }
        const int b = kq_watch_.front();
        VkFence f = kms_bufs_[b].fence;
        lk.unlock();
        VkResult r = VK_TIMEOUT;
        while (r == VK_TIMEOUT) {
            r = pfn_wait_fences_(device_, 1, &f, VK_TRUE, 100'000'000ULL);
            if (r == VK_TIMEOUT) {
                std::lock_guard<std::mutex> g(kq_mu_);
                if (kq_stop_) return;
            }
        }
        const auto done = std::chrono::steady_clock::now();
        lk.lock();
        kms_bufs_[b].gpu_done = done;
        kms_bufs_[b].watch_pending = false;
        kq_watch_.erase(kq_watch_.begin());
        kq_cv_.notify_all();
    }
}

inline void LinuxDpDirectOutput::KmsFlipLoop() {
    pico_rt::ConfigureRealtimeMediaThread("dp-kms-flip");
    const int64_t period_ns = kms_.ModePeriodNs();
    std::unique_lock<std::mutex> lk(kq_mu_);
    while (!kq_stop_) {
        if (kq_queued_ >= 0) {
            lk.unlock();
            const bool landed = kms_.WaitFlipDone(100);
            lk.lock();
            if (!landed) continue;
            const auto when = kms_.LastFlipTime();
            KmsBuf& kb = kms_bufs_[kq_queued_];
            // Rendered more than a full refresh before it landed: not late, but held up by the
            // flip in front of it. More lead would not help, WaitPipelineSlot() drains it.
            const bool held_up = period_ns > 0 && !kb.watch_pending &&
                                 (when - kb.gpu_done) > std::chrono::nanoseconds(period_ns);
            kq_late_run_ = held_up ? kq_late_run_ + 1u : 0u;
            kq_latency_sum_us_ +=
                std::chrono::duration_cast<std::chrono::microseconds>(when - kq_queued_present_).count();
            ++kq_latency_n_;
            LeadSample smp;
            smp.missed = period_ns > 0 && !held_up &&
                         (when - kq_queued_present_) > std::chrono::nanoseconds(period_ns + 500'000);
            smp.margin_us = (kb.gpu_done.time_since_epoch().count() != 0)
                                ? std::chrono::duration_cast<std::chrono::microseconds>(when - kb.gpu_done).count()
                                : 0;
            if (lead_samples_.size() < 512) lead_samples_.push_back(smp);
            kq_on_screen_ = kq_queued_;
            kq_landed_frame_ = kq_queued_frame_;
            kq_queued_ = -1;
            kq_cv_.notify_all();
            continue;
        }
        if (kq_pending_.buf < 0) {
            kq_cv_.wait_for(lk, std::chrono::milliseconds(100));
            continue;
        }
        const KqPending p = kq_pending_;
        kq_pending_ = KqPending{};
        const uint32_t fb = kms_bufs_[p.buf].fb_id;
        lk.unlock();
        const bool ok = kms_.Flip(fb, p.frame, p.fd);
        const int err = errno;
        if (p.fd >= 0) ::close(p.fd);
        lk.lock();
        if (ok) {
            kq_queued_ = p.buf;
            kq_queued_present_ = p.present_tp;
            kq_queued_frame_ = p.frame;
            kms_flip_fails_ = 0;
            ++kms_flips_;
        } else {
            if (++kms_flip_fails_ <= 3u || (kms_flip_fails_ % 100u) == 0u) {
                DpLog("[pico_dp] KMS: async page flip failed errno=%d (fails=%u)\n", err, kms_flip_fails_);
            }
            // ~1 s of failed flips: the compositor revoked the lease (e.g. KWin re-enabled the
            // output). Let the present thread tear down and lease the connector again; this
            // thread cannot do it because Shutdown() joins it.
            if (kms_flip_fails_ == 90u) kms_lost_.store(true, std::memory_order_release);
        }
        kq_cv_.notify_all();
    }
}
