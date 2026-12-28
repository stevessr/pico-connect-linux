// PostPresent, swap epoch advance, adaptive KMS lead, and VsyncAnnouncerLoop (part 3/3 of present.inc).
// Included in order by ../present.inc inside the anonymous namespace.

void LinuxDirectModeVulkan::PostPresent(uint32_t throttle_frames) {
    const auto interval = GetVsyncInterval();

    // DP-VR hardware VBlank lock with running-start lead time:
    // Wait until the DisplayPort VBlank that scans out our presented frame, then sleep to
    // `lead_us` (default 3000us) BEFORE the *next* HW VBlank so `vrcompositor` renders with
    // the freshest HMD pose and `PresentDirect` (~1.8ms) completes BEFORE VBlank (cutting
    // 11.1ms of scanout queue delay while staying 1:1 locked at 90.0 Hz!).
    {
        std::unique_lock<std::mutex> dvlk(dp_vblank_mu_);
        if (dp_present_pending_ && dp_async_frame_ != 0 && dp_out_.IsKmsAsync()) {
            // Async KMS: wait (at most ~1 frame) until the previous frame is on screen, then
            // release the compositor at the next running-start point (`lead` before a real
            // vblank). Our own frame may still be rendering, which keeps the GPU fed and lets
            // the rate follow the GPU instead of falling to half the refresh rate.
            dp_present_pending_ = false;
            int64_t period_ns = dp_hw_vblank_period_ns_;
            if (period_ns < 5'000'000LL || period_ns > 25'000'000LL) {
                period_ns = std::chrono::duration_cast<std::chrono::nanoseconds>(interval).count();
            }
            const uint64_t frame = dp_async_frame_;
            const auto present_tp = dp_async_present_tp_;
            dvlk.unlock();
            dp_out_.WaitPipelineSlot(frame, present_tp + std::chrono::nanoseconds(period_ns) +
                                                std::chrono::milliseconds(1));
            std::chrono::steady_clock::time_point vb_tp;
            {
                std::lock_guard<std::mutex> plk(dp_vblank_mu_);
                vb_tp = dp_last_hw_vblank_tp_;
            }
            const int64_t lead_us = CurrentLeadUs();
            const auto per = std::chrono::nanoseconds(period_ns);
            const auto now = std::chrono::steady_clock::now();
            auto wake = vb_tp + per * (1u + throttle_frames) - std::chrono::microseconds(lead_us);
            while (wake <= now) wake += per;
            std::this_thread::sleep_until(wake);
            return;
        }
        if (dp_present_pending_ && dp_out_.IsKmsScanout()) {
            // KMS: release the compositor exactly when our own flip lands (1 frame in flight).
            dp_present_pending_ = false;
            dvlk.unlock();
            const auto max_wait = interval * 2u + std::chrono::milliseconds(5);
            const bool landed = dp_out_.WaitPresentedFlip(
                static_cast<uint64_t>(std::chrono::duration_cast<std::chrono::nanoseconds>(max_wait).count()));
            // Running start (experimental, off by default): hold the compositor until `lead` us
            // before the next vblank so its frame lands on that vblank instead of idling ~10 ms
            // in the queue. KMS flips can't tear; set via the `dp-lead-us` flag file.
            const int64_t kKmsLeadUs = CurrentLeadUs();
            if (landed && kKmsLeadUs > 0 && throttle_frames == 0) {
                int64_t period_ns = 0;
                {
                    std::lock_guard<std::mutex> plk(dp_vblank_mu_);
                    period_ns = dp_hw_vblank_period_ns_;
                }
                if (period_ns < 5'000'000LL || period_ns > 25'000'000LL) {
                    period_ns = std::chrono::duration_cast<std::chrono::nanoseconds>(interval).count();
                }
                const auto wake = dp_out_.LastFlipTime() +
                                  std::chrono::nanoseconds(period_ns - kKmsLeadUs * 1000LL);
                if (wake > std::chrono::steady_clock::now()) std::this_thread::sleep_until(wake);
            }
            if (throttle_frames > 0) {
                std::unique_lock<std::mutex> tlk(dp_vblank_mu_);
                const uint64_t wait_seq = dp_vblank_seq_ + static_cast<uint64_t>(throttle_frames);
                dp_vblank_cv_.wait_for(tlk, interval * throttle_frames + std::chrono::milliseconds(5),
                                       [this, wait_seq] {
                                           return dp_vblank_seq_ >= wait_seq ||
                                                  vsync_stop_.load(std::memory_order_acquire) || worker_stop_;
                                       });
            }
            return;
        }
        if (dp_present_pending_) {
            dp_present_pending_ = false;
            const uint64_t wait_seq = dp_target_vblank_seq_ + static_cast<uint64_t>(throttle_frames);
            const auto max_wait = interval * (1u + throttle_frames) + std::chrono::milliseconds(5);
            dp_vblank_cv_.wait_for(dvlk, max_wait, [this, wait_seq] {
                return dp_vblank_seq_ >= wait_seq || vsync_stop_.load(std::memory_order_acquire) ||
                       worker_stop_;
            });
            const bool has_vb_tp = dp_has_hw_vblank_tp_;
            const auto vb_tp = dp_last_hw_vblank_tp_;
            const int64_t period_ns = dp_hw_vblank_period_ns_;
            dvlk.unlock();

            // Keep default lead time at 0us so vrcompositor & scene apps (e.g. VRChat) get the
            // full 11.12ms frame budget and PresentDirect lands right after HW VBlank (avoiding
            // mid-scanout vertical tear lines on the 90 deg CW rotated panel and 45 FPS locks).
            static const int64_t kLeadUs = []() -> int64_t {
                if (const char* env = std::getenv("PICO_DP_LEAD_US")) {
                    long v = std::strtol(env, nullptr, 10);
                    if (v >= 0 && v <= 9000) return static_cast<int64_t>(v);
                }
                return 0;
            }();
            if (has_vb_tp && kLeadUs > 0 && period_ns > (kLeadUs + 1000) * 1000LL) {
                const auto wake_tp = vb_tp + std::chrono::nanoseconds(period_ns - kLeadUs * 1000LL);
                const auto now = std::chrono::steady_clock::now();
                if (wake_tp > now) {
                    std::this_thread::sleep_until(wake_tp);
                }
            }
            return;
        }
    }

    // ALVR PR #3425 Commit 5 (Wi-Fi / USB streaming path):
    // - While idle (`!queued`) or when SteamVR asks to throttle (`throttle_frames > 0`),
    //   keep upstream vsync-grid pacing so idle compositor doesn't spin or hit Xid 32.
    // - For `vrcompositor`'s own textures (`hold_until_read == true`, e.g. empty room / Home /
    //   Dashboard), hold PostPresent ONLY until EncodeWorker finishes the GPU read (~0.7-1.5ms,
    //   capped at 1 frame interval) so vrcompositor's right-eye write doesn't overlap our read.
    // - For scene application textures (e.g. VRChat!), return IMMEDIATELY (0 ms hold!) so
    //   holding SteamVR's submit thread never stalls the app or drops FPS!
    bool queued = false;
    bool hold_read = false;
    uint64_t wait_frame = 0;
    {
        std::lock_guard<std::mutex> rlk(read_mu_);
        queued = queued_this_present_;
        hold_read = hold_until_read_;
        wait_frame = last_queued_frame_;
    }

    if (queued && throttle_frames == 0) {
        if (hold_read && wait_frame != 0) {
            std::unique_lock<std::mutex> rlk(read_mu_);
            const auto complete=[this,wait_frame]{return read_tracker_.CompleteThrough(wait_frame)||worker_stop_;};
            if(strict_read_hold_)read_cv_.wait(rlk,complete);
            else if(!read_cv_.wait_for(rlk,interval,complete))++read_hold_timeouts_;
        }
        return;
    }

    std::chrono::steady_clock::time_point target{};
    bool has_tick = false;
    {
        std::lock_guard<std::mutex> vlk(vsync_mu_);
        if (vsync_has_last_tick_) {
            target = vsync_last_tick_ + interval * (1u + throttle_frames);
            has_tick = true;
        }
    }
    if (!has_tick) {
        std::this_thread::sleep_for(interval);
        return;
    }
    const auto now = std::chrono::steady_clock::now();
    if (target > now) {
        std::this_thread::sleep_until(target);
    }
}

void LinuxDirectModeVulkan::AdvanceSwapEpochAndDrainLocked() {
    uint64_t dropped = 0;
    {
        std::lock_guard<std::mutex> jlk(job_mu_);
        publication_.BeginEpoch(++swap_generation_);
        if (job_pending_) {
            CloseWaitFds(pending_job_.wait_fds);
            dropped = pending_job_.frame;
            job_pending_ = false;
        }
    }
    if (dropped != 0) MarkRead(dropped);
}

void LinuxDirectModeVulkan::UpdateAdaptiveLead(std::chrono::steady_clock::time_point done) {
    std::chrono::steady_clock::time_point ann{};
    {
        std::lock_guard<std::mutex> vlk(vsync_mu_);
        if (!vsync_has_last_tick_) return;
        ann = vsync_last_tick_;
    }
    int64_t period_us = 11119;
    {
        std::lock_guard<std::mutex> plk(dp_vblank_mu_);
        if (dp_hw_vblank_period_ns_ > 5'000'000LL && dp_hw_vblank_period_ns_ < 25'000'000LL) {
            period_us = dp_hw_vblank_period_ns_ / 1000LL;
        }
    }
    const int64_t work = std::chrono::duration_cast<std::chrono::microseconds>(done - ann).count();
    if (work < 0 || work > period_us) return;  // stale announcement / stalled frame
    const int64_t lead = dp_lead_us_.load(std::memory_order_acquire);
    constexpr int64_t kMin = 2500, kMargin = 1500;
    const int64_t kMax = LeadCapUs();
    auto set_lead = [&](int64_t nl, const char* why, int64_t ref) {
        nl = std::clamp<int64_t>(nl, kMin, kMax);
        if (nl == lead) return;
        dp_lead_us_.store(nl, std::memory_order_release);
        pico_dp::DpLog("[pico_dp] KMS lead %lld -> %lld us (%s, work=%lld us)\n", static_cast<long long>(lead),
                       static_cast<long long>(nl), why, static_cast<long long>(ref));
    };
    if (work > lead - 500) {  // about to miss the real vblank: back off right away
        set_lead(std::max(lead + kMargin, work + kMargin + 500), "near miss", work);
        lead_hist_n_ = 0;
        return;
    }
    lead_hist_[lead_hist_n_++] = work;
    if (lead_hist_n_ >= kLeadHist) {
        std::array<int64_t, kLeadHist> v = lead_hist_;
        std::sort(v.begin(), v.end());
        const int64_t p98 = v[(kLeadHist * 98) / 100];
        const int64_t target = p98 + kMargin;
        set_lead(target > lead ? target : std::max(target, lead - 250), "p98", p98);
        lead_hist_n_ = 0;
    }
}

void LinuxDirectModeVulkan::UpdateAdaptiveLeadAsync() {
    pico_dp::LinuxDpDirectOutput::LeadSample smp;
    while (dp_out_.PopLeadSample(&smp)) {
        const int64_t lead = dp_lead_us_.load(std::memory_order_acquire);
        constexpr int64_t kMin = 2500;
        const int64_t kMax = LeadCapUs();
        auto set_lead = [&](int64_t nl, const char* why) {
            nl = std::clamp<int64_t>(nl, kMin, kMax);
            if (nl == lead) return;
            dp_lead_us_.store(nl, std::memory_order_release);
            pico_dp::DpLog("[pico_dp] KMS lead %lld -> %lld us (%s, margin=%lld us)\n",
                           static_cast<long long>(lead), static_cast<long long>(nl), why,
                           static_cast<long long>(smp.margin_us));
        };
        if (smp.missed) {
            set_lead(lead + 1000, "missed vblank");
            lead_ok_frames_ = 0;
            lead_min_margin_ = INT64_MAX;
            continue;
        }
        if (smp.margin_us < 700) {
            set_lead(lead + (1500 - smp.margin_us), "tight");
            lead_ok_frames_ = 0;
            lead_min_margin_ = INT64_MAX;
            continue;
        }
        lead_min_margin_ = std::min(lead_min_margin_, smp.margin_us);
        if (++lead_ok_frames_ >= 180) {  // ~2 s without tight frames
            if (lead_min_margin_ > 2000) set_lead(lead - std::min<int64_t>(250, lead_min_margin_ - 1500), "slack");
            lead_ok_frames_ = 0;
            lead_min_margin_ = INT64_MAX;
        }
    }
}

void LinuxDirectModeVulkan::VsyncAnnouncerLoop() {
    ConfigureRealtimeMediaThread("vr-vsync");
    const auto running_start = GetVsyncRunningStart();
    std::fprintf(stderr, "[pico_linux] Vsync running-start lead: %lldus\n",
                 static_cast<long long>(running_start.count()));
    {
        std::lock_guard<std::mutex> vlk(vsync_mu_);
        vsync_next_ = std::chrono::steady_clock::now() + GetVsyncInterval();
        vsync_has_last_tick_ = false;
        vsync_skipped_ = 0;
    }
    uint32_t hw_vb_log_count = 0;
    bool has_prev_hw_vb = false;
    std::chrono::steady_clock::time_point prev_hw_vb{};

    while (!vsync_stop_.load(std::memory_order_acquire)) {
        const auto interval = GetVsyncInterval();

        // Hardware DisplayPort VBlank lock (exact Linux equivalent of official
        // `NvDirectModeModule::BeforeRender` waiting on the DisplayPort VSync event):
        if (dp_out_.HasHardwareVBlank()) {
            if (dp_out_.WaitForVBlank(25'000'000ULL)) {
                if (vsync_stop_.load(std::memory_order_acquire)) break;
                const auto now = std::chrono::steady_clock::now();
                if (hw_vb_log_count < 5u) {
                    const int64_t dt_us =
                        has_prev_hw_vb
                            ? std::chrono::duration_cast<std::chrono::microseconds>(now - prev_hw_vb)
                                  .count()
                            : 0;
                    ++hw_vb_log_count;
                    pico_dp::DpLog("[pico_dp] HW VBlank #%u: dt_us=%lld\n",
                                   hw_vb_log_count, static_cast<long long>(dt_us));
                }
                prev_hw_vb = now;
                has_prev_hw_vb = true;

                dp_hw_vblank_count_.fetch_add(1u, std::memory_order_relaxed);
                {
                    std::lock_guard<std::mutex> dvlk(dp_vblank_mu_);
                    if (dp_has_hw_vblank_tp_) {
                        const int64_t dt_ns =
                            std::chrono::duration_cast<std::chrono::nanoseconds>(
                                now - dp_last_hw_vblank_tp_)
                                .count();
                        if (dt_ns > 5'000'000LL && dt_ns < 25'000'000LL) {
                            dp_hw_vblank_period_ns_ =
                                (dp_hw_vblank_period_ns_ * 7LL + dt_ns) / 8LL;
                        }
                    }
                    dp_last_hw_vblank_tp_ = now;
                    dp_has_hw_vblank_tp_ = true;
                    ++dp_vblank_seq_;
                }
                dp_vblank_cv_.notify_all();

                // KMS running start: announce the vblank `lead` early (relative to the next one).
                auto announced = now;
                if (const int64_t lead_us = CurrentLeadUs(); lead_us > 0) {
                    int64_t period_ns = 0;
                    {
                        std::lock_guard<std::mutex> plk(dp_vblank_mu_);
                        period_ns = dp_hw_vblank_period_ns_;
                    }
                    announced = now + std::chrono::nanoseconds(period_ns - lead_us * 1000LL);
                    std::this_thread::sleep_until(announced);
                    if (vsync_stop_.load(std::memory_order_acquire)) break;
                }
                if (auto* host = vr::VRServerDriverHost()) {
                    host->VsyncEvent(0.0);
                }
                {
                    std::lock_guard<std::mutex> vlk(vsync_mu_);
                    vsync_last_tick_ = announced;
                    vsync_has_last_tick_ = true;
                    vsync_next_ = now + interval;
                }
                continue;
            }
            if (vsync_stop_.load(std::memory_order_acquire)) break;
            // Transient timeout or HW VBlank disabled: reset software grid to avoid catchup burst
            has_prev_hw_vb = false;
            {
                std::lock_guard<std::mutex> vlk(vsync_mu_);
                vsync_next_ = std::chrono::steady_clock::now() + interval;
            }
        } else {
            has_prev_hw_vb = false;
        }

        std::chrono::steady_clock::time_point next{};
        {
            std::lock_guard<std::mutex> vlk(vsync_mu_);
            next = vsync_next_;
        }
        const auto announce = next - GetVsyncRunningStart();
        const auto before = std::chrono::steady_clock::now();
        if (announce > before) {
            std::this_thread::sleep_until(announce);
        }
        if (vsync_stop_.load(std::memory_order_acquire)) break;

        // Signed offset (negative if wake overshot): absorbs OS timer jitter instead of drifting!
        const auto now = std::chrono::steady_clock::now();
        const double offset_s = std::chrono::duration<double>(announce - now).count();
        {
            std::lock_guard<std::mutex> dvlk(dp_vblank_mu_);
            ++dp_vblank_seq_;
        }
        dp_vblank_cv_.notify_all();
        if (auto* host = vr::VRServerDriverHost()) {
            host->VsyncEvent(offset_s);
        }

        {
            std::lock_guard<std::mutex> vlk(vsync_mu_);
            vsync_last_tick_ = next;
            vsync_has_last_tick_ = true;
            auto advance = next + interval;
            const auto after = std::chrono::steady_clock::now();
            while (advance <= after) {
                advance += interval;
                ++vsync_skipped_;
            }
            vsync_next_ = advance;
        }
    }
    dp_vblank_cv_.notify_all();
    std::lock_guard<std::mutex> vlk(vsync_mu_);
    vsync_has_last_tick_ = false;
}
