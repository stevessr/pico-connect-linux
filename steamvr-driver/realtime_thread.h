#pragma once

#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <dirent.h>
#include <pthread.h>
#include <sched.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <vector>

namespace pico_rt {

// Best-effort P-core affinity, RT priority, and 1 ns timer slack for media/present threads.
inline void ConfigureRealtimeMediaThread(const char* /*role*/) {
#ifdef PR_SET_TIMERSLACK
    // Unprivileged: shrink Linux timer slack from the 50 us default to 1 ns so sleep_until/poll
    // wakeups stay tight even without CAP_SYS_NICE.
    (void)::prctl(PR_SET_TIMERSLACK, 1UL, 0UL, 0UL, 0UL);
#endif
    const char* pin_env = std::getenv("PICO_PIN_PCORES");
    if (!pin_env || std::strcmp(pin_env, "0") != 0) {
        static const std::vector<int> pcores = []() {
            std::vector<int> out;
            DIR* d = ::opendir("/sys/devices/system/cpu");
            if (!d) return out;
            struct CpuFreq { int id; uint64_t khz; };
            std::vector<CpuFreq> freqs;
            uint64_t max_f = 0, min_f = UINT64_MAX;
            while (struct dirent* e = ::readdir(d)) {
                if (std::strncmp(e->d_name, "cpu", 3) != 0) continue;
                char* end = nullptr;
                long id = std::strtol(e->d_name + 3, &end, 10);
                if (!end || *end != '\0' || id < 0 || id >= CPU_SETSIZE) continue;
                char path[128];
                std::snprintf(path, sizeof(path), "/sys/devices/system/cpu/cpu%ld/cpufreq/cpuinfo_max_freq", id);
                FILE* fp = std::fopen(path, "r");
                if (!fp) continue;
                unsigned long long khz = 0;
                if (std::fscanf(fp, "%llu", &khz) == 1 && khz > 0) {
                    freqs.push_back({static_cast<int>(id), static_cast<uint64_t>(khz)});
                    if (khz > max_f) max_f = static_cast<uint64_t>(khz);
                    if (khz < min_f) min_f = static_cast<uint64_t>(khz);
                }
                std::fclose(fp);
            }
            ::closedir(d);
            if (max_f > 0 && min_f < max_f && min_f * 100u < max_f * 85u) {
                for (const auto& cf : freqs) {
                    if (cf.khz * 100u >= max_f * 85u) out.push_back(cf.id);
                }
            }
            return out;
        }();
        if (!pcores.empty()) {
            cpu_set_t set;
            CPU_ZERO(&set);
            for (int cpu : pcores) CPU_SET(cpu, &set);
            (void)::pthread_setaffinity_np(::pthread_self(), sizeof(set), &set);
        }
    }
    const char* rt_env = std::getenv("PICO_RT_PRIORITY");
    if (!rt_env || std::strcmp(rt_env, "0") != 0) {
        struct sched_param sp{};
        sp.sched_priority = 10;
        if (::pthread_setschedparam(::pthread_self(), SCHED_RR, &sp) != 0) {
            (void)::setpriority(PRIO_PROCESS, 0, -5);
        }
    }
}

} // namespace pico_rt
