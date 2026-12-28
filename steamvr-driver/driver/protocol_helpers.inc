// Included inside anonymous namespace in driver_pico_linux.cpp.
constexpr uint32_t kBridgeMagic = 0x5049434Fu; // "PICO"
constexpr uint32_t kBridgeVersion = 10u;
constexpr uint32_t kShmMagic = 0x50564B46u;    // "PVKF"
constexpr uint32_t kEncodedMagic = 0x50454E43u; // "PENC"
constexpr uint32_t kDmabufInitMagic = 0x50444D49u;  // "PDMI"
constexpr uint32_t kDmabufFrameMagic = 0x50444D46u; // "PDMF"
constexpr uint32_t kDmabufAckMagic = 0x50444D41u;   // "PDMA"
constexpr uint32_t kDmabufProtocolVersion = 1u;
constexpr uint32_t kDmabufSlots = 2u;
constexpr uint32_t kDmabufInitFlagStackedNv12 = 1u << 0;
constexpr uint32_t kDmabufInitFlagSyncFd = 1u << 1;
constexpr uint32_t kDrmFormatNv12 = 0x3231564Eu; // "NV12"
constexpr size_t kShmHeaderSize = 128;
// 256 MiB stereo RGBA8 SHM slot (supports up to 5792x5792 per eye raw, plus GPU blit-downscale
// for even higher 6xxx/8xxx SteamVR supersampled swapchains without ever dropping frames).
constexpr size_t kShmSlotCapacity = 256u * 1024u * 1024u;
constexpr size_t kShmTotalSize = kShmHeaderSize + kShmSlotCapacity;
constexpr size_t kHandJointCount = 26;
constexpr size_t kOpenVrBoneCount = 31;
constexpr size_t kBodyTrackerCount = 8;

// Must match `BridgeBodyTrackerData` in `src/vr/steamvr_bridge.rs` (64 bytes).
struct BridgeBodyTrackerData {
    uint32_t active;
    uint32_t joint_type;
    float pos[3];
    float rot[4]; // x, y, z, w
    float lin_vel[3];
    float ang_vel[3];
    uint32_t pad;
};
static_assert(sizeof(BridgeBodyTrackerData) == 64, "BridgeBodyTrackerData must be 64 bytes");

// Must match `BridgeHandData` in `src/vr/steamvr_bridge.rs` (792 bytes).
struct BridgeHandData {
    uint32_t active;
    uint32_t aim_valid;
    float aim_pos[3];
    float aim_rot[4]; // x, y, z, w
    float pinch_index;
    float pinch_middle;
    float pinch_ring;
    float pinch_little;
    float grasp_value;
    float click_strength;
    uint32_t joint_valid_mask;
    float joint_pos[kHandJointCount][3];
    float joint_rot[kHandJointCount][4]; // x, y, z, w
};
static_assert(sizeof(BridgeHandData) == 792, "BridgeHandData must be 792 bytes");

// The headset only reports live hand joints while its active input device is hands, so a valid
// wrist/palm joint is the input-mode signal (not "controllers inactive", see `hg::HandPriority`).
inline bool HandDataLive(const BridgeHandData& hand) {
    return hand.active != 0 && (hand.joint_valid_mask & ((1u << 0) | (1u << 1))) != 0;
}

// Must match `BridgeTrackingPacket` in `src/vr/steamvr_bridge.rs` (2536 bytes).
struct BridgeTrackingPacket {
    uint32_t magic;
    uint32_t version;
    int64_t timestamp_ns;
    uint32_t hmd_active;
    float hmd_pos[3];
    float hmd_rot[4]; // x, y, z, w
    float hmd_lin_vel[3];
    float hmd_ang_vel[3];
    float ipd;
    float refresh_rate;
    uint32_t eye_width;
    uint32_t eye_height;
    uint32_t dp_mode;
    uint32_t dp_rotation;
    uint32_t enc_codec;        // 0 = SHM fallback, 1 = H264, 2 = H265, 3 = AV1
    uint32_t enc_bitrate_kbps; // per-eye bitrate in kbps
    uint32_t enc_force_idr_seq;
    uint32_t enc_aadt_mode;    // 0 = ET-AADT + Fixed-AADT Curve 1, 1 = Fixed-AADT only (10.6.6 Curve 1/2), 2 = plain copy
    float left_gaze[2];
    float right_gaze[2];
    float left_fov[4];
    float right_fov[4];
    uint32_t left_active;
    float left_pos[3];
    float left_rot[4];
    float left_lin_vel[3];
    float left_ang_vel[3];
    uint32_t left_buttons;
    float left_joy_x;
    float left_joy_y;
    float left_trigger;
    float left_grip;
    uint32_t right_active;
    float right_pos[3];
    float right_rot[4];
    float right_lin_vel[3];
    float right_ang_vel[3];
    uint32_t right_buttons;
    float right_joy_x;
    float right_joy_y;
    float right_trigger;
    float right_grip;
    BridgeHandData left_hand;
    BridgeHandData right_hand;
    uint32_t eye_to_head_valid;
    uint32_t eye_to_head_pad;
    float left_eye_pos[3];
    float left_eye_rot[4]; // x, y, z, w
    float right_eye_pos[3];
    float right_eye_rot[4]; // x, y, z, w
    uint32_t tracking_origin;
    float local_space_height;
    float hmd_battery;
    float left_battery;
    float right_battery;
    uint32_t dp_relink_seq;  // optional DP relink; v10 drivers treated this word as padding
    float left_lin_acc[3];
    float right_lin_acc[3];
    uint32_t gaze_valid;
    float gaze_dir[3];
    BridgeBodyTrackerData body_trackers[kBodyTrackerCount];
};
static_assert(sizeof(BridgeTrackingPacket) == 2536, "BridgeTrackingPacket must be 2536 bytes");
static_assert(offsetof(BridgeTrackingPacket, dp_relink_seq) == 1980, "v10 DP relink must occupy the former battery padding");

// Wire header sent over `vr-encoded.sock` (followed immediately by `payload_len` NAL/OBU bytes).
// Must match `EncodedEyePacketHeader` in `src/vr/steamvr_bridge.rs` (104 bytes).
struct EncodedEyePacketHeader {
    uint32_t magic;
    uint32_t eye;           // 0 = left_eye, 1 = right_eye
    uint32_t frame_index;   // strictly paired left/right frame index
    uint32_t codec;         // 1 = H264, 2 = H265, 3 = AV1
    uint32_t width;
    uint32_t height;
    uint32_t payload_len;
    uint32_t flags;         // bit 0 = IDR
    float orientation[4];   // x, y, z, w
    float position[3];      // x, y, z
    float gaze[2];          // normalized 0..1
    uint32_t pad;
    int64_t pose_ts_ns;
    int64_t capture_ts_ns;
    int64_t encode_start_ms;
    int64_t encode_finish_ms;
};
static_assert(sizeof(EncodedEyePacketHeader) == 104, "EncodedEyePacketHeader must be 104 bytes");

struct BridgeHapticPacket {
    uint32_t magic;
    uint32_t side; // 1 = Left, 2 = Right
    float amplitude;
    float duration;
    float frequency;
};

// Driver -> GUI, same size as BridgeHapticPacket (the GUI reads fixed 20-byte records).
constexpr uint32_t kDpStatusMagic = 0x50445354u; // "PDST"
struct BridgeDpStatusPacket {
    uint32_t magic;
    uint32_t status;    // pico_dp::DpDirectOutput::kStatus*
    uint32_t modesets;  // full modesets so far
    uint32_t reserved[2];
};
static_assert(sizeof(BridgeDpStatusPacket) == sizeof(BridgeHapticPacket), "bridge records are 20 bytes");

struct ShmFrameHeader {
    uint32_t magic;
    uint32_t version;
    std::atomic<uint64_t> seq;
    uint32_t width;
    uint32_t height;
    uint32_t stride;
    uint32_t format; // 1 = RGBA8, 2 = BGRA8
    int64_t timestamp_ns;
    float left_gaze[2];
    float right_gaze[2];
    float pose_rot[4];
    float pose_pos[3];
    uint32_t pose_flags; // bit 0 = render-time pose valid
    int64_t pose_ts_ns;
    uint8_t reserved[32];
};
static_assert(sizeof(ShmFrameHeader) == kShmHeaderSize, "ShmFrameHeader must be 128 bytes");
static_assert(offsetof(ShmFrameHeader, pose_rot) == 56, "ShmFrameHeader pose_rot offset");
static_assert(offsetof(ShmFrameHeader, pose_pos) == 72, "ShmFrameHeader pose_pos offset");
static_assert(offsetof(ShmFrameHeader, pose_flags) == 84, "ShmFrameHeader pose_flags offset");
static_assert(offsetof(ShmFrameHeader, pose_ts_ns) == 88, "ShmFrameHeader pose_ts_ns offset");

// Must match `DmabufInitPacket`, `DmabufFramePacket`, `DmabufAckPacket` in `src/vr/steamvr_bridge.rs`.
struct DmabufInitPacket {
    uint32_t magic;
    uint32_t version;
    uint32_t generation;
    uint32_t slot_count;
    uint32_t width;
    uint32_t height;
    uint32_t drm_fourcc;
    uint32_t pad;
    uint64_t modifier;
    uint32_t strides[2];
    uint32_t sizes[2];
};
static_assert(sizeof(DmabufInitPacket) == 56, "DmabufInitPacket must be 56 bytes");
static_assert(offsetof(DmabufInitPacket, modifier) == 32, "DmabufInitPacket modifier offset");
static_assert(offsetof(DmabufInitPacket, strides) == 40, "DmabufInitPacket strides offset");
static_assert(offsetof(DmabufInitPacket, sizes) == 48, "DmabufInitPacket sizes offset");

struct DmabufFramePacket {
    uint32_t magic;
    uint32_t generation;
    uint32_t slot;
    uint32_t frame_index;
    uint32_t width;
    uint32_t height;
    uint32_t pose_flags;
    uint32_t pad;
    float pose_rot[4];
    float pose_pos[3];
    float pad2;
    float left_gaze[2];
    float right_gaze[2];
    int64_t pose_ts_ns;
    int64_t capture_ts_ns;
};
static_assert(sizeof(DmabufFramePacket) == 96, "DmabufFramePacket must be 96 bytes");
static_assert(offsetof(DmabufFramePacket, pose_rot) == 32, "DmabufFramePacket pose_rot offset");
static_assert(offsetof(DmabufFramePacket, pose_pos) == 48, "DmabufFramePacket pose_pos offset");
static_assert(offsetof(DmabufFramePacket, left_gaze) == 64, "DmabufFramePacket left_gaze offset");
static_assert(offsetof(DmabufFramePacket, right_gaze) == 72, "DmabufFramePacket right_gaze offset");
static_assert(offsetof(DmabufFramePacket, pose_ts_ns) == 80, "DmabufFramePacket pose_ts_ns offset");
static_assert(offsetof(DmabufFramePacket, capture_ts_ns) == 88, "DmabufFramePacket capture_ts_ns offset");

struct DmabufAckPacket {
    uint32_t magic;
    uint32_t generation;
    uint32_t slot;
    uint32_t status;
};
static_assert(sizeof(DmabufAckPacket) == 16, "DmabufAckPacket must be 16 bytes");

constexpr uint32_t kAadtHighResThreshold = 3000u;

inline uint32_t Align64(uint32_t v) {
    return std::max<uint32_t>(320u, (v + 31u) & ~63u);
}

inline uint32_t AlignUp64(uint32_t v) {
    return std::max<uint32_t>(320u, (v + 63u) & ~63u);
}

inline uint32_t CalcStreamAadtDim(uint32_t render_dim, bool large_size) {
    uint32_t raw = large_size ? (render_dim * 5u) / 12u : (render_dim / 2u);
    return Align64(raw);
}

inline uint32_t CalcFixedAadtDim(uint32_t render_dim, bool large_size) {
    uint32_t raw = large_size ? ((render_dim * 11u) / 20u) : ((render_dim * 2u) / 3u);
    return AlignUp64(raw);
}

struct StreamAadtPush {
    float bounds[4];     // uMin, uMax, vMin, vMax
    float gaze[2];       // normalized 0..1
    int32_t large_size;  // 1 if render_w >= 3000 else 0
    int32_t decode_srgb; // 1 if source is UNORM holding sRGB values
    int32_t aadt_mode;   // 0 = ET+Fixed, 1 = Fixed only (10.6.6 Curve 1/2), 2 = plain copy
    int32_t overlay;  // weight minified taps by alpha only for blended layers
};
static_assert(sizeof(StreamAadtPush) == 40, "StreamAadtPush must be 40 bytes");
constexpr uint32_t kFusedNv12Layers = 4;
struct StreamNv12Push {
    float bounds[kFusedNv12Layers][4];
    int32_t decode_srgb[kFusedNv12Layers];
    float gaze[2];
    int32_t large_size, aadt_mode;
    uint32_t width, height, pitch, base_words, layer_count, sample_quality, use_lut, anisotropic;
};
static_assert(sizeof(StreamNv12Push) == 128, "StreamNv12Push ABI");
static_assert(offsetof(StreamNv12Push, gaze)==80 && offsetof(StreamNv12Push, width)==96 &&
              offsetof(StreamNv12Push, layer_count)==112 && offsetof(StreamNv12Push,sample_quality)==116 && offsetof(StreamNv12Push,use_lut)==120 &&
              offsetof(StreamNv12Push,anisotropic)==124, "StreamNv12Push offsets");


// KeyStateBitmask from ps_common.pdb
constexpr uint32_t kBtnAXClick = 1u << 0;
constexpr uint32_t kBtnAXTouch = 1u << 1;
constexpr uint32_t kBtnBYClick = 1u << 2;
constexpr uint32_t kBtnBYTouch = 1u << 3;
// The pdb names these two the other way round, but the headset sends click in bit 4 and touch in
// bit 5, and PICO's own driver_pico.dll reads them so.
constexpr uint32_t kBtnRockerClick = 1u << 4;
constexpr uint32_t kBtnRockerTouch = 1u << 5;
constexpr uint32_t kBtnTriggerClick = 1u << 6;
constexpr uint32_t kBtnTriggerTouch = 1u << 7;
constexpr uint32_t kBtnHomeClick = 1u << 8;
constexpr uint32_t kBtnGripClick = 1u << 9;
constexpr uint32_t kBtnMenuClick = 1u << 12;
constexpr uint32_t kBtnThumbrestTouch = 1u << 13;

std::string GetDataDir() {
    const char* home = std::getenv("HOME");
    if (!home) home = "/tmp";
    std::string base = std::string(home) + "/.local/share/pico-connect-linux";
    ::mkdir((std::string(home) + "/.local").c_str(), 0755);
    ::mkdir((std::string(home) + "/.local/share").c_str(), 0755);
    ::mkdir(base.c_str(), 0755);
    return base;
}

std::string GetBridgeSocketPath() { return GetDataDir() + "/vr-bridge.sock"; }
std::string GetShmFramePath() { return GetDataDir() + "/vr-frames.shm"; }
std::string GetEncodedSocketPath() { return GetDataDir() + "/vr-encoded.sock"; }
std::string GetDmabufSocketPath() { return GetDataDir() + "/vr-dmabuf.sock"; }
std::string GetDriverConfigPath() { return GetDataDir() + "/driver-config.txt"; }

// Best-effort P-core affinity + RT priority for hybrid CPUs (e.g. Alder Lake-HX).
void ConfigureRealtimeMediaThread(const char* /*role*/) {
    const char* pin_env = std::getenv("PICO_PIN_PCORES");
    if (!pin_env || std::strcmp(pin_env, "0") != 0) {
        static std::vector<int> pcores = []() {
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

// Eye gaze is offered to SteamVR apps unless `PICO_STEAMVR_EYE_TRACKING=0` (read once, at HMD
// activation).
bool SteamVrEyeTrackingEnabled() {
    const char* env = std::getenv("PICO_STEAMVR_EYE_TRACKING");
    return !(env && env[0] == '0');
}

// Wi-Fi streaming ET-AADT follows the eye-tracking gaze unless `PICO_STREAM_LIVE_GAZE=0` or the
// `stream-live-gaze` file (written by the GUI / CLI) holds 0. The file is re-read at most once a
// second, so switching it needs no SteamVR restart.
bool StreamLiveGazeEnabled() {
    if (const char* env = std::getenv("PICO_STREAM_LIVE_GAZE")) return env[0] != '0';
    static std::atomic<int64_t> next_check_ns{0};
    static std::atomic<bool> enabled{true};
    const int64_t now = std::chrono::duration_cast<std::chrono::nanoseconds>(
                            std::chrono::steady_clock::now().time_since_epoch())
                            .count();
    if (now >= next_check_ns.load(std::memory_order_relaxed)) {
        next_check_ns.store(now + 1000000000LL, std::memory_order_relaxed);
        int v = 1;
        if (FILE* fp = std::fopen((GetDataDir() + "/stream-live-gaze").c_str(), "r")) {
            if (std::fscanf(fp, "%d", &v) != 1) v = 1;
            std::fclose(fp);
        }
        enabled.store(v != 0, std::memory_order_relaxed);
    }
    return enabled.load(std::memory_order_relaxed);
}

// Keep the previous streaming gaze until the new one moves more than the deadband.
// With `PICO_STREAM_GAZE_TRACE=1`: one vrserver.txt line per move of the streaming foveation
// centre (at most 10 a second), with the direction relative to straight ahead, to check that the
// sharp region follows the eyes.
void LogStreamGazeMove(const float used_l[2], const float used_r[2], const float raw_l[2],
                       const float raw_r[2]) {
    static const bool trace = [] {
        const char* env = std::getenv("PICO_STREAM_GAZE_TRACE");
        return env && env[0] == '1';
    }();
    if (!trace) return;
    static std::chrono::steady_clock::time_point last{};
    const auto now = std::chrono::steady_clock::now();
    if (now - last < std::chrono::milliseconds(100)) return;
    last = now;
    auto* log = vr::VRDriverLog();
    if (!log) return;
    // Straight ahead is about (0.5986, 0.5) / (0.4014, 0.5) per eye, so the mean is ~(0.5, 0.5);
    // y grows downwards.
    const float dx = (raw_l[0] + raw_r[0]) * 0.5f - 0.5f;
    const float dy = (raw_l[1] + raw_r[1]) * 0.5f - 0.5f;
    const char* dir = "centre";
    if (std::max(std::fabs(dx), std::fabs(dy)) > 0.04f) {
        dir = std::fabs(dx) >= std::fabs(dy) ? (dx > 0 ? "right" : "left") : (dy > 0 ? "down" : "up");
    }
    char msg[256];
    std::snprintf(msg, sizeof(msg),
                  "[pico_linux] Gaze move: dir=%s used L=[%.3f,%.3f] R=[%.3f,%.3f] raw L=[%.3f,%.3f] "
                  "R=[%.3f,%.3f]\n",
                  dir, used_l[0], used_l[1], used_r[0], used_r[1], raw_l[0], raw_l[1], raw_r[0],
                  raw_r[1]);
    log->Log(msg);
}

// Returns whether the held gaze moved.
bool HoldStreamGaze(float held[2], float gaze[2]) {
    constexpr float kDeadband = 0.02f;
    if (std::fabs(gaze[0] - held[0]) > kDeadband || std::fabs(gaze[1] - held[1]) > kDeadband) {
        held[0] = gaze[0];
        held[1] = gaze[1];
        return true;
    }
    gaze[0] = held[0];
    gaze[1] = held[1];
    return false;
}

// PipeWire node ids and names of the headset audio devices, published by the GUI in
// `audio-nodes.txt` while audio streams ("playback=<id> <name>", "recording=<id> <name>"; absent or
// 0 when not streaming).
struct AudioNodes {
    int32_t playback = 0;
    int32_t recording = 0;
    std::string playback_name;
    std::string recording_name;
    bool operator==(const AudioNodes&) const = default;
};

AudioNodes ReadAudioNodes() {
    AudioNodes n;
    if (FILE* fp = std::fopen((GetDataDir() + "/audio-nodes.txt").c_str(), "r")) {
        char line[256];
        while (std::fgets(line, sizeof(line), fp)) {
            int id = 0;
            char name[200] = {};
            if (std::sscanf(line, "playback=%d %199s", &id, name) >= 1) {
                n.playback = id;
                n.playback_name = name;
            } else if (std::sscanf(line, "recording=%d %199s", &id, name) >= 1) {
                n.recording = id;
                n.recording_name = name;
            }
        }
        std::fclose(fp);
    }
    if (n.playback <= 0) n.playback_name.clear();
    if (n.recording <= 0) n.recording_name.clear();
    return n;
}

// Live gaze for the streaming ET-AADT warp: the centre without eye data (0, 0 / NaN), else
// clamped to [0.375, 0.625] like the official PICO Connect, which keeps the warp borders
// inside the image.
void SanitizeStreamGaze(const float in[2], float out[2]) {
    if (!std::isfinite(in[0]) || !std::isfinite(in[1]) || (in[0] == 0.0f && in[1] == 0.0f)) {
        out[0] = out[1] = 0.5f;
        return;
    }
    out[0] = std::clamp(in[0], 0.375f, 0.625f);
    out[1] = std::clamp(in[1], 0.375f, 0.625f);
}

// The headset model the server recognised (`headset-model.txt`, first line), e.g. "PICO Space Pro".
std::string LoadHeadsetModelName() {
    std::string name = "PICO";
    FILE* f = std::fopen((GetDataDir() + "/headset-model.txt").c_str(), "r");
    if (!f) return name;
    char line[128]{};
    if (std::fgets(line, sizeof(line), f)) {
        std::string s(line);
        while (!s.empty() && (s.back() == '\n' || s.back() == '\r' || s.back() == ' ')) s.pop_back();
        if (!s.empty()) name = s;
    }
    std::fclose(f);
    return name;
}

int64_t NowEpochMs() {
    auto now = std::chrono::system_clock::now().time_since_epoch();
    return std::chrono::duration_cast<std::chrono::milliseconds>(now).count();
}

void LoadDriverDisplayConfig(uint32_t& eye_w, uint32_t& eye_h, float& fps,
                             uint32_t& dp_mode, uint32_t& dp_rotation) {
    FILE* f = std::fopen(GetDriverConfigPath().c_str(), "r");
    if (!f) return;
    char line[128]{};
    while (std::fgets(line, sizeof(line), f)) {
        uint32_t val_u = 0;
        float val_f = 0.0f;
        if (std::sscanf(line, "width=%u", &val_u) == 1 && val_u >= 320 && val_u <= 8192) {
            eye_w = val_u & ~1u;
        } else if (std::sscanf(line, "height=%u", &val_u) == 1 && val_u >= 320 && val_u <= 8192) {
            eye_h = val_u & ~1u;
        } else if (std::sscanf(line, "fps=%f", &val_f) == 1 && val_f >= 30.0f && val_f <= 144.0f) {
            fps = val_f;
        } else if (std::sscanf(line, "dp_mode=%u", &val_u) == 1 && val_u <= 3) {
            dp_mode = val_u;
        } else if (std::sscanf(line, "dp_rotation=%u", &val_u) == 1 && val_u <= 3) {
            dp_rotation = val_u;
        }
    }
    std::fclose(f);
}

int64_t NowNs() {
    auto now = std::chrono::steady_clock::now().time_since_epoch();
    return std::chrono::duration_cast<std::chrono::nanoseconds>(now).count();
}

// Convert OpenVR SwapTextureSetDesc_t::nFormat (either VkFormat on Linux or legacy DXGI_FORMAT)
// into a valid VkFormat.
VkFormat ResolveVkFormat(uint32_t fmt) {
    switch (fmt) {
        // Legacy DXGI_FORMAT values (do not collide with VK_FORMAT_R8G8B8A8_* / B8G8R8A8_*)
        case 28: return VK_FORMAT_R8G8B8A8_UNORM;       // DXGI_FORMAT_R8G8B8A8_UNORM
        case 29: return VK_FORMAT_R8G8B8A8_SRGB;        // DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
        case 87: return VK_FORMAT_B8G8R8A8_UNORM;       // DXGI_FORMAT_B8G8R8A8_UNORM
        case 91: return VK_FORMAT_B8G8R8A8_SRGB;        // DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
        case 10: return VK_FORMAT_R16G16B16A16_SFLOAT;  // DXGI_FORMAT_R16G16B16A16_FLOAT
        // Native VkFormat values passed by SteamVR Linux vrcompositor
        case VK_FORMAT_R8G8B8A8_UNORM:
        case VK_FORMAT_R8G8B8A8_SRGB:
        case VK_FORMAT_B8G8R8A8_UNORM:
        case VK_FORMAT_B8G8R8A8_SRGB:
        case VK_FORMAT_A8B8G8R8_UNORM_PACK32:
        case VK_FORMAT_A8B8G8R8_SRGB_PACK32:
        case VK_FORMAT_R16G16B16A16_SFLOAT:
            return static_cast<VkFormat>(fmt);
        default:
            return VK_FORMAT_R8G8B8A8_SRGB;
    }
}

bool Is4BppFormat(VkFormat f) {
    return f == VK_FORMAT_R8G8B8A8_UNORM || f == VK_FORMAT_R8G8B8A8_SRGB ||
           f == VK_FORMAT_B8G8R8A8_UNORM || f == VK_FORMAT_B8G8R8A8_SRGB ||
           f == VK_FORMAT_A8B8G8R8_UNORM_PACK32 || f == VK_FORMAT_A8B8G8R8_SRGB_PACK32;
}

bool IsBgraFormat(VkFormat f) {
    return f == VK_FORMAT_B8G8R8A8_UNORM || f == VK_FORMAT_B8G8R8A8_SRGB;
}

int32_t ClampCoord(float norm, uint32_t dim) {
    float c = std::clamp(norm, 0.0f, 1.0f);
    return static_cast<int32_t>(std::lround(c * static_cast<float>(dim)));
}

// Extract rigid pose (orientation [x,y,z,w] + position [x,y,z]) from SteamVR's
// `SubmitLayerPerEye_t::mHmdPose` (row-major 3x4 `WorldFromHmd` matrix).
bool ExtractRigidPoseFromHmdMatrix34(const vr::HmdMatrix34_t& m, float out_rot[4], float out_pos[3]) {
    for (int r = 0; r < 3; ++r) {
        for (int c = 0; c < 4; ++c) {
            if (!std::isfinite(m.m[r][c])) return false;
        }
    }
    const float r00 = m.m[0][0], r01 = m.m[0][1], r02 = m.m[0][2];
    const float r10 = m.m[1][0], r11 = m.m[1][1], r12 = m.m[1][2];
    const float r20 = m.m[2][0], r21 = m.m[2][1], r22 = m.m[2][2];

    const float c0 = r00 * r00 + r10 * r10 + r20 * r20;
    const float c1 = r01 * r01 + r11 * r11 + r21 * r21;
    const float c2 = r02 * r02 + r12 * r12 + r22 * r22;
    if (c0 < 0.8f || c0 > 1.2f || c1 < 0.8f || c1 > 1.2f || c2 < 0.8f || c2 > 1.2f) {
        return false;
    }
    const float det = r00 * (r11 * r22 - r12 * r21) - r01 * (r10 * r22 - r12 * r20) +
                      r02 * (r10 * r21 - r11 * r20);
    if (det < 0.5f || det > 1.5f) return false;

    float w, x, y, z;
    const float tr = r00 + r11 + r22;
    if (tr > 0.0f) {
        float s = std::sqrt(tr + 1.0f) * 2.0f;
        w = 0.25f * s;
        x = (r21 - r12) / s;
        y = (r02 - r20) / s;
        z = (r10 - r01) / s;
    } else if (r00 > r11 && r00 > r22) {
        float s = std::sqrt(1.0f + r00 - r11 - r22) * 2.0f;
        w = (r21 - r12) / s;
        x = 0.25f * s;
        y = (r01 + r10) / s;
        z = (r02 + r20) / s;
    } else if (r11 > r22) {
        float s = std::sqrt(1.0f + r11 - r00 - r22) * 2.0f;
        w = (r02 - r20) / s;
        x = (r01 + r10) / s;
        y = 0.25f * s;
        z = (r12 + r21) / s;
    } else {
        float s = std::sqrt(1.0f + r22 - r00 - r11) * 2.0f;
        w = (r10 - r01) / s;
        x = (r02 + r20) / s;
        y = (r12 + r21) / s;
        z = 0.25f * s;
    }
    const float n2 = x * x + y * y + z * z + w * w;
    if (!std::isfinite(n2) || n2 < 1e-6f) return false;
    const float inv = 1.0f / std::sqrt(n2);
    out_rot[0] = x * inv;
    out_rot[1] = y * inv;
    out_rot[2] = z * inv;
    out_rot[3] = w * inv;
    out_pos[0] = m.m[0][3];
    out_pos[1] = m.m[1][3];
    out_pos[2] = m.m[2][3];
    return true;
}

// DP-VR KMS "running start": SteamVR is told vsync happens `lead` before the real vblank (and
// photons `lead` after it), so the compositor finishes just before the real vblank instead of
// idling ~10 ms in the flip queue. The lead adapts to the measured compositor + present time.
// `~/.local/share/pico-connect-linux/dp-lead-us`: absent/"auto" = adaptive, "0" = off,
// 1000..10000 = fixed microseconds.
int64_t KmsLeadMode() {
    static const int64_t v = []() -> int64_t {
        const char* home = std::getenv("HOME");
        if (!home) return -1;
        std::string f = std::string(home) + "/.local/share/pico-connect-linux/dp-lead-us";
        FILE* fp = std::fopen(f.c_str(), "r");
        if (!fp) return -1;
        long x = -1;
        if (std::fscanf(fp, "%ld", &x) != 1) x = -1;
        std::fclose(fp);
        if (x == 0) return 0;
        return (x >= 1000 && x <= 10000) ? x : -1;
    }();
    return v;
}

vr::DriverPose_t MakePose(bool active, const float pos[3], const float rot[4],
                          const float lin[3], const float ang[3]) {
    vr::DriverPose_t pose{};
    pose.poseIsValid = true;
    pose.result = vr::TrackingResult_Running_OK;
    pose.deviceIsConnected = true;
    pose.willDriftInYaw = false;
    pose.shouldApplyHeadModel = false;

    pose.qWorldFromDriverRotation = {1.0, 0.0, 0.0, 0.0};
    pose.qDriverFromHeadRotation = {1.0, 0.0, 0.0, 0.0};

    if (active) {
        pose.vecPosition[0] = pos[0];
        pose.vecPosition[1] = pos[1];
        pose.vecPosition[2] = pos[2];
        // OpenVR HmdQuaternion_t is {w, x, y, z}, PICO protobuf is [x, y, z, w]
        pose.qRotation.w = rot[3];
        pose.qRotation.x = rot[0];
        pose.qRotation.y = rot[1];
        pose.qRotation.z = rot[2];
        if (lin) {
            pose.vecVelocity[0] = lin[0];
            pose.vecVelocity[1] = lin[1];
            pose.vecVelocity[2] = lin[2];
        }
        if (ang) {
            pose.vecAngularVelocity[0] = ang[0];
            pose.vecAngularVelocity[1] = ang[1];
            pose.vecAngularVelocity[2] = ang[2];
        }
    } else {
        pose.vecPosition[1] = 1.6;
        pose.qRotation = {1.0, 0.0, 0.0, 0.0};
    }
    return pose;
}

inline void CloseWaitFds(int fds[2]) {
    for (int e = 0; e < 2; ++e) {
        if (fds[e] >= 0) {
            ::close(fds[e]);
            fds[e] = -1;
        }
    }
}

