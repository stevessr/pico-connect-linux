// Included inside anonymous namespace in driver_pico_linux.cpp.
struct Vec3 {
    float x, y, z;
};

struct Quat {
    float w, x, y, z;
};

struct WorldTransform {
    Vec3 pos;
    Quat rot;
};

inline Quat QNorm(Quat q) {
    float n2 = q.w * q.w + q.x * q.x + q.y * q.y + q.z * q.z;
    if (!std::isfinite(n2) || n2 < 1e-8f) return {1.0f, 0.0f, 0.0f, 0.0f};
    float inv = 1.0f / std::sqrt(n2);
    return {q.w * inv, q.x * inv, q.y * inv, q.z * inv};
}

inline Quat QConj(Quat q) { return {q.w, -q.x, -q.y, -q.z}; }

inline Quat QMul(Quat a, Quat b) {
    return {
        a.w * b.w - a.x * b.x - a.y * b.y - a.z * b.z,
        a.w * b.x + a.x * b.w + a.y * b.z - a.z * b.y,
        a.w * b.y - a.x * b.z + a.y * b.w + a.z * b.x,
        a.w * b.z + a.x * b.y - a.y * b.x + a.z * b.w,
    };
}

inline Vec3 QRot(Quat q, Vec3 v) {
    Quat vq{0.0f, v.x, v.y, v.z};
    Quat r = QMul(QMul(q, vq), QConj(q));
    return {r.x, r.y, r.z};
}

inline Quat QuatFromXyzw(const float r[4]) {
    if (!r) return {1.0f, 0.0f, 0.0f, 0.0f};
    return QNorm({r[3], r[0], r[1], r[2]});
}

inline Quat QSlerp(Quat a, Quat b, float t) {
    float dot = a.w * b.w + a.x * b.x + a.y * b.y + a.z * b.z;
    if (dot < 0.0f) {
        b = {-b.w, -b.x, -b.y, -b.z};
        dot = -dot;
    }
    if (dot > 0.9995f) {
        return QNorm({
            a.w + t * (b.w - a.w),
            a.x + t * (b.x - a.x),
            a.y + t * (b.y - a.y),
            a.z + t * (b.z - a.z),
        });
    }
    float theta = std::acos(std::clamp(dot, -1.0f, 1.0f));
    float sin_t = std::sin(theta);
    float w0 = std::sin((1.0f - t) * theta) / sin_t;
    float w1 = std::sin(t * theta) / sin_t;
    return QNorm({
        w0 * a.w + w1 * b.w,
        w0 * a.x + w1 * b.x,
        w0 * a.y + w1 * b.y,
        w0 * a.z + w1 * b.z,
    });
}

inline vr::HmdMatrix34_t PoseToHmdMatrix34(const Vec3& p, const Quat& q_in) {
    Quat q = QNorm(q_in);
    float xx = q.x * q.x, yy = q.y * q.y, zz = q.z * q.z;
    float xy = q.x * q.y, xz = q.x * q.z, yz = q.y * q.z;
    float wx = q.w * q.x, wy = q.w * q.y, wz = q.w * q.z;
    vr::HmdMatrix34_t m{};
    m.m[0][0] = 1.0f - 2.0f * (yy + zz);
    m.m[0][1] = 2.0f * (xy - wz);
    m.m[0][2] = 2.0f * (xz + wy);
    m.m[0][3] = p.x;
    m.m[1][0] = 2.0f * (xy + wz);
    m.m[1][1] = 1.0f - 2.0f * (xx + zz);
    m.m[1][2] = 2.0f * (yz - wx);
    m.m[1][3] = p.y;
    m.m[2][0] = 2.0f * (xz - wy);
    m.m[2][1] = 2.0f * (yz + wx);
    m.m[2][2] = 1.0f - 2.0f * (xx + yy);
    m.m[2][3] = p.z;
    return m;
}

// Hand gesture switches, set from the GUI/CLI through `hand-gestures.txt` (key=0|1 lines) and
// re-read within a second of a change, so they apply without restarting SteamVR.
struct HandGestureConfig {
    bool smoothing = true;        // whole-hand One Euro smoothing of the wrist and the ray
    bool dashboard = true;        // left palm up + index pinch held 1 s -> SteamVR Dashboard
    bool click_stabilize = true;  // hold the ray where it was while a pinch click closes
    bool fist_grip = true;        // four-finger fist -> grip
};

uint64_t SteadyMs() {
    return uint64_t(std::chrono::duration_cast<std::chrono::milliseconds>(
                        std::chrono::steady_clock::now().time_since_epoch())
                        .count());
}

HandGestureConfig CurrentHandGestureConfig() {
    static std::mutex mu;
    static HandGestureConfig cfg;
    static uint64_t last_check = 0;
    static struct timespec last_mtime {};
    static bool announced = false;
    std::lock_guard<std::mutex> lk(mu);
    const uint64_t now = SteadyMs();
    if (announced && now - last_check < 1000) return cfg;
    last_check = now;
    const std::string path = GetDataDir() + "/hand-gestures.txt";
    struct stat st {};
    if (::stat(path.c_str(), &st) != 0) {
        if (!announced) {
            announced = true;
            vr::VRDriverLog()->Log("[pico_hand] no hand-gestures.txt; all hand gestures and smoothing on\n");
        }
        return cfg;
    }
    if (announced && st.st_mtim.tv_sec == last_mtime.tv_sec && st.st_mtim.tv_nsec == last_mtime.tv_nsec) return cfg;
    last_mtime = st.st_mtim;
    HandGestureConfig next;
    if (FILE* f = std::fopen(path.c_str(), "r")) {
        char line[128]{};
        while (std::fgets(line, sizeof(line), f)) {
            int v = 0;
            if (std::sscanf(line, "smoothing=%d", &v) == 1) next.smoothing = v != 0;
            else if (std::sscanf(line, "dashboard=%d", &v) == 1) next.dashboard = v != 0;
            else if (std::sscanf(line, "click_stabilize=%d", &v) == 1) next.click_stabilize = v != 0;
            else if (std::sscanf(line, "fist_grip=%d", &v) == 1) next.fist_grip = v != 0;
        }
        std::fclose(f);
    }
    cfg = next;
    announced = true;
    char msg[200];
    std::snprintf(msg, sizeof(msg),
                  "[pico_hand] gestures: smoothing=%d dashboard=%d click_stabilize=%d fist_grip=%d\n",
                  cfg.smoothing, cfg.dashboard, cfg.click_stabilize, cfg.fist_grip);
    vr::VRDriverLog()->Log(msg);
    return cfg;
}

// Convert OpenXR XR_EXT_hand_tracking 26 world-space joints into SteamVR's 31-bone parent-relative
// skeleton (`vr::VRBoneTransform_t`), verified directly against Valve's `vr_glove_*_model_slim.glb`:
// - Left wrist:  X=+Y_xr, Y=+X_xr, Z=-Z_xr   -> q_wrist_L = {0, +s, +s, 0}
// - Left bone:   X=-Z_xr, Y=-Y_xr, Z=-X_xr   -> q_bone_L  = {0, +s,  0, -s}
// - Right wrist: X=-Y_xr, Y=-X_xr, Z=-Z_xr   -> q_wrist_R = {0, +s, -s, 0}
// - Right bone:  X=+Z_xr, Y=+Y_xr, Z=-X_xr   -> q_bone_R  = {+s, 0, -s, 0}
void BuildOpenVrSkeleton(bool is_left, const float dev_pos[3], const float dev_rot[4],
                         const BridgeHandData& hand, vr::VRBoneTransform_t out[kOpenVrBoneCount]) {
    constexpr float kInvSqrt2 = 0.7071067811865475f;
    const Quat q_wrist_basis = is_left ? Quat{0.0f, kInvSqrt2, kInvSqrt2, 0.0f}
                                       : Quat{0.0f, kInvSqrt2, -kInvSqrt2, 0.0f};
    const Quat q_bone_basis = is_left ? Quat{0.0f, kInvSqrt2, 0.0f, -kInvSqrt2}
                                      : Quat{kInvSqrt2, 0.0f, -kInvSqrt2, 0.0f};

    static constexpr int kParent[kOpenVrBoneCount] = {
        -1, // 0: Root
        0,  // 1: Wrist
        1, 2, 3, 4,         // 2..5:   Thumb 0..3
        1, 6, 7, 8, 9,      // 6..10:  Index 0..4
        1, 11, 12, 13, 14,  // 11..15: Middle 0..4
        1, 16, 17, 18, 19,  // 16..20: Ring 0..4
        1, 21, 22, 23, 24,  // 21..25: Pinky 0..4
        0, 0, 0, 0, 0,      // 26..30: Aux Thumb..Pinky (children of Root)
    };
    static constexpr int kAuxSrc[5] = {5, 10, 15, 20, 25};

    WorldTransform world[kOpenVrBoneCount]{};
    world[0].pos = {dev_pos[0], dev_pos[1], dev_pos[2]};
    world[0].rot = QuatFromXyzw(dev_rot);

    // Joints 1..25 map 1:1 between OpenXR XrHandJointEXT and OpenVR HandSkeletonBone!
    for (size_t b = 1; b <= 25; ++b) {
        const bool valid = ((hand.joint_valid_mask & (1u << b)) != 0);
        if (valid) {
            const float* jp = hand.joint_pos[b];
            world[b].pos = {
                std::isfinite(jp[0]) ? jp[0] : world[kParent[b]].pos.x,
                std::isfinite(jp[1]) ? jp[1] : world[kParent[b]].pos.y,
                std::isfinite(jp[2]) ? jp[2] : world[kParent[b]].pos.z,
            };
            Quat xr_q = QuatFromXyzw(hand.joint_rot[b]);
            world[b].rot = QNorm(QMul(xr_q, (b == 1) ? q_wrist_basis : q_bone_basis));
        } else {
            world[b] = world[kParent[b]];
        }
    }
    for (size_t a = 0; a < 5; ++a) {
        world[26 + a] = world[kAuxSrc[a]];
    }

    // Root bone (0) is identity in device space
    out[0].position = {{0.0f, 0.0f, 0.0f, 1.0f}};
    out[0].orientation = {1.0f, 0.0f, 0.0f, 0.0f};

    // Bones 1..30 are expressed in their immediate parent's local frame
    for (size_t b = 1; b < kOpenVrBoneCount; ++b) {
        const WorldTransform& par = world[kParent[b]];
        const WorldTransform& cur = world[b];
        Quat inv_p = QConj(par.rot);
        Vec3 diff{cur.pos.x - par.pos.x, cur.pos.y - par.pos.y, cur.pos.z - par.pos.z};
        Vec3 lpos = QRot(inv_p, diff);
        Quat lrot = QNorm(QMul(inv_p, cur.rot));
        out[b].position = {{lpos.x, lpos.y, lpos.z, 1.0f}};
        out[b].orientation = {lrot.w, lrot.x, lrot.y, lrot.z};
    }
}

// Build a valid 31-bone OpenVR controller hand skeleton driven by trigger, grip, and thumb touch.
// Uses Valve's OpenVR hand-skeleton bone axes (+X distal on left, -X distal on right, +Z curl)
// and the PICO controller wrist transform relative to /pose/raw from official driver_pico.dll.
void BuildControllerOpenVrSkeleton(bool is_left, float trig, float grip, bool thumb_touch,
                                   vr::VRBoneTransform_t out[kOpenVrBoneCount]) {
    auto rot_z = [](float rad) -> Quat {
        float h = rad * 0.5f;
        return {std::cos(h), 0.0f, 0.0f, std::sin(h)};
    };
    auto set_bone = [&](size_t idx, float px, float py, float pz, Quat q) {
        q = QNorm(q);
        out[idx].position = {{px, py, pz, 1.0f}};
        out[idx].orientation = {q.w, q.x, q.y, q.z};
    };

    const float dir = is_left ? 1.0f : -1.0f;
    const float idx_curl = 0.08f + 0.85f * std::clamp(trig, 0.0f, 1.0f);
    const float grp_curl = 0.08f + 0.90f * std::clamp(grip, 0.0f, 1.0f);
    const float thm_curl = thumb_touch ? 0.55f : 0.10f;

    // 0: Root (identity in /pose/raw controller space)
    set_bone(0, 0.0f, 0.0f, 0.0f, {1.0f, 0.0f, 0.0f, 0.0f});

    // 1: Wrist (PICO controller grip wrist pose relative to /pose/raw)
    if (is_left) {
        set_bone(1, -0.034038f, 0.036503f, 0.164722f,
                 {-0.055147f, -0.078608f, -0.920279f, 0.379296f});
    } else {
        set_bone(1, 0.034038f, 0.036503f, 0.164722f,
                 {-0.055147f, -0.078608f, 0.920279f, -0.379296f});
    }

    // 2..5: Thumb (base, proximal, distal, tip)
    const Quat thumb_meta_q = is_left ? Quat{0.27639f, 0.54119f, 0.18203f, 0.77304f}
                                      : Quat{0.54119f, -0.27639f, 0.77304f, -0.18203f};
    set_bone(2, -0.018f * dir, 0.029f, 0.025f, thumb_meta_q);
    set_bone(3, 0.040f * dir, 0.0f, 0.0f, rot_z(0.15f + thm_curl * 0.50f));
    set_bone(4, 0.033f * dir, 0.0f, 0.0f, rot_z(0.10f + thm_curl * 0.65f));
    set_bone(5, 0.030f * dir, 0.0f, 0.0f, {1.0f, 0.0f, 0.0f, 0.0f});

    // 6..25: Index, Middle, Ring, Pinky (metacarpal + 3 phalanges + tip)
    struct FingerSpec {
        size_t base;
        float mx, my, mz;
        Quat meta_l;
        Quat meta_r;
        float l0, l1, l2, l3;
        float curl;
    };
    const FingerSpec fingers[4] = {
        {6, -0.002f, 0.021f, 0.015f,
         {0.55075f, 0.53106f, -0.35143f, 0.53958f},
         {0.53106f, -0.55075f, 0.53958f, 0.35143f},
         0.074f, 0.043f, 0.028f, 0.023f, idx_curl},
        {11, 0.002f, 0.007f, 0.016f,
         {0.53342f, 0.56175f, -0.41974f, 0.47299f},
         {0.56175f, -0.53342f, 0.47299f, 0.41974f},
         0.071f, 0.043f, 0.033f, 0.026f, grp_curl},
        {16, 0.001f, -0.007f, 0.016f,
         {0.51669f, 0.55014f, -0.49555f, 0.42989f},
         {0.55014f, -0.51669f, 0.42989f, 0.49555f},
         0.066f, 0.040f, 0.028f, 0.022f, grp_curl},
        {21, -0.002f, -0.019f, 0.015f,
         {-0.48576f, -0.51533f, 0.61502f, -0.34675f},
         {0.51533f, -0.48576f, 0.34675f, 0.61502f},
         0.063f, 0.030f, 0.018f, 0.018f, grp_curl},
    };
    for (const auto& f : fingers) {
        set_bone(f.base, f.mx * dir, f.my, f.mz, is_left ? f.meta_l : f.meta_r);
        set_bone(f.base + 1, f.l0 * dir, 0.0f, 0.0f, rot_z(0.15f + f.curl * 0.90f));
        set_bone(f.base + 2, f.l1 * dir, 0.0f, 0.0f, rot_z(0.12f + f.curl * 1.15f));
        set_bone(f.base + 3, f.l2 * dir, 0.0f, 0.0f, rot_z(0.08f + f.curl * 0.80f));
        set_bone(f.base + 4, f.l3 * dir, 0.0f, 0.0f, {1.0f, 0.0f, 0.0f, 0.0f});
    }

    // 26..30: Aux bones (children of Root, matching fingertip transforms in Root space)
    static constexpr int kParent[26] = {
        -1, 0,
        1, 2, 3, 4,
        1, 6, 7, 8, 9,
        1, 11, 12, 13, 14,
        1, 16, 17, 18, 19,
        1, 21, 22, 23, 24,
    };
    static constexpr size_t kAuxSrc[5] = {5, 10, 15, 20, 25};
    WorldTransform fk[26]{};
    fk[0].pos = {0.0f, 0.0f, 0.0f};
    fk[0].rot = {1.0f, 0.0f, 0.0f, 0.0f};
    for (size_t b = 1; b < 26; ++b) {
        const WorldTransform& par = fk[kParent[b]];
        const Vec3 lp{out[b].position.v[0], out[b].position.v[1], out[b].position.v[2]};
        const Quat lq{out[b].orientation.w, out[b].orientation.x, out[b].orientation.y, out[b].orientation.z};
        const Vec3 rp = QRot(par.rot, lp);
        fk[b].pos = {par.pos.x + rp.x, par.pos.y + rp.y, par.pos.z + rp.z};
        fk[b].rot = QNorm(QMul(par.rot, lq));
    }
    for (size_t a = 0; a < 5; ++a) {
        const WorldTransform& tip = fk[kAuxSrc[a]];
        set_bone(26 + a, tip.pos.x, tip.pos.y, tip.pos.z, tip.rot);
    }
}

class PicoControllerDevice : public vr::ITrackedDeviceServerDriver {
public:
    explicit PicoControllerDevice(bool is_left) : is_left_(is_left) {
        pose_ = MakePose(false, nullptr, nullptr, nullptr, nullptr);
        // Physical controllers MUST start disconnected so SteamVR assigns /user/hand/left|right
        // to PicoHandDevice (priority -1) when using bare-hand tracking without controllers!
        pose_.deviceIsConnected = false;
        pose_.poseIsValid = false;
        pose_.result = vr::TrackingResult_Running_OutOfRange;
    }

    vr::EVRInitError Activate(uint32_t unObjectId) override {
        object_id_ = unObjectId;
        prop_container_ = vr::VRProperties()->TrackedDeviceToPropertyContainer(unObjectId);

        vr::VRProperties()->SetStringProperty(prop_container_, vr::Prop_ModelNumber_String,
                                              is_left_ ? "PICO Controller Left"
                                                       : "PICO Controller Right");
        vr::VRProperties()->SetStringProperty(prop_container_, vr::Prop_ManufacturerName_String, "PICO");
        vr::VRProperties()->SetStringProperty(prop_container_, vr::Prop_ControllerType_String, "pico_controller");
        vr::VRProperties()->SetStringProperty(prop_container_, vr::Prop_InputProfilePath_String,
                                              "{pico_linux}/input/pico_controller_profile.json");
        // Our own copy of the Steam Link model with the official PICO driver's tip (aim) pose,
        // made by the server from the local SteamVR install; else the Steam Link model itself.
        const char* own_model = is_left_ ? "pico_linux_controller_left" : "pico_linux_controller_right";
        const std::string own_json = GetDataDir() + "/driver/resources/rendermodels/" + own_model + "/" +
                                     own_model + ".json";
        const std::string render_model =
            ::access(own_json.c_str(), R_OK) == 0
                ? std::string("{pico_linux}") + own_model
                : std::string(is_left_ ? "{vrlink}pico_4_ultra_controller_left"
                                       : "{vrlink}pico_4_ultra_controller_right");
        vr::VRProperties()->SetStringProperty(prop_container_, vr::Prop_RenderModelName_String,
                                              render_model.c_str());
        vr::VRProperties()->SetInt32Property(prop_container_, vr::Prop_ControllerRoleHint_Int32,
                                             is_left_ ? vr::TrackedControllerRole_LeftHand
                                                      : vr::TrackedControllerRole_RightHand);
        // Physical controllers take priority (0) over optical hand tracking (-1) when active.
        vr::VRProperties()->SetInt32Property(prop_container_, vr::Prop_ControllerHandSelectionPriority_Int32, 0);
        vr::VRProperties()->SetUint64Property(prop_container_, vr::Prop_SupportedButtons_Uint64,
                                              0xFFFFFFFFFFFFFFFFULL);
        last_battery_ = -1.0f;
        vr::VRProperties()->SetBoolProperty(prop_container_, vr::Prop_DeviceProvidesBatteryStatus_Bool, false);

        const char* side_str = is_left_ ? "left" : "right";
        auto set_icon = [&](vr::ETrackedDeviceProperty prop, const char* suffix) {
            char buf[128];
            std::snprintf(buf, sizeof(buf), "{vrlink}/icons/%s_pico4u_%s", side_str, suffix);
            vr::VRProperties()->SetStringProperty(prop_container_, prop, buf);
        };
        set_icon(vr::Prop_NamedIconPathDeviceOff_String, "off.png");
        set_icon(vr::Prop_NamedIconPathDeviceSearching_String, "searching.gif");
        set_icon(vr::Prop_NamedIconPathDeviceSearchingAlert_String, "searching.gif");
        set_icon(vr::Prop_NamedIconPathDeviceReady_String, "ready.png");
        set_icon(vr::Prop_NamedIconPathDeviceReadyAlert_String, "info.png");
        set_icon(vr::Prop_NamedIconPathDeviceNotReady_String, "off.png");
        set_icon(vr::Prop_NamedIconPathDeviceStandby_String, "off.png");
        set_icon(vr::Prop_NamedIconPathDeviceAlertLow_String, "ready_low.png");

        auto* inp = vr::VRDriverInput();
        if (is_left_) {
            inp->CreateBooleanComponent(prop_container_, "/input/x/click", &ax_click_);
            inp->CreateBooleanComponent(prop_container_, "/input/x/touch", &ax_touch_);
            inp->CreateBooleanComponent(prop_container_, "/input/y/click", &by_click_);
            inp->CreateBooleanComponent(prop_container_, "/input/y/touch", &by_touch_);
            inp->CreateBooleanComponent(prop_container_, "/input/system/click", &menu_click_);
            inp->CreateBooleanComponent(prop_container_, "/input/system/touch", &menu_touch_);
        } else {
            inp->CreateBooleanComponent(prop_container_, "/input/a/click", &ax_click_);
            inp->CreateBooleanComponent(prop_container_, "/input/a/touch", &ax_touch_);
            inp->CreateBooleanComponent(prop_container_, "/input/b/click", &by_click_);
            inp->CreateBooleanComponent(prop_container_, "/input/b/touch", &by_touch_);
            inp->CreateBooleanComponent(prop_container_, "/input/system/click", &home_click_);
        }
        inp->CreateBooleanComponent(prop_container_, "/input/trigger/click", &trig_click_);
        inp->CreateBooleanComponent(prop_container_, "/input/trigger/touch", &trig_touch_);
        inp->CreateScalarComponent(prop_container_, "/input/trigger/value", &trig_val_,
                                   vr::VRScalarType_Absolute, vr::VRScalarUnits_NormalizedOneSided);
        inp->CreateBooleanComponent(prop_container_, "/input/grip/click", &grip_click_);
        inp->CreateBooleanComponent(prop_container_, "/input/grip/touch", &grip_touch_);
        inp->CreateScalarComponent(prop_container_, "/input/grip/value", &grip_val_,
                                   vr::VRScalarType_Absolute, vr::VRScalarUnits_NormalizedOneSided);
        inp->CreateBooleanComponent(prop_container_, "/input/joystick/click", &joy_click_);
        inp->CreateBooleanComponent(prop_container_, "/input/joystick/touch", &joy_touch_);
        inp->CreateScalarComponent(prop_container_, "/input/joystick/x", &joy_x_,
                                   vr::VRScalarType_Absolute, vr::VRScalarUnits_NormalizedTwoSided);
        inp->CreateScalarComponent(prop_container_, "/input/joystick/y", &joy_y_,
                                   vr::VRScalarType_Absolute, vr::VRScalarUnits_NormalizedTwoSided);
        inp->CreateBooleanComponent(prop_container_, "/input/thumbrest/touch", &thumbrest_touch_);
        inp->CreateHapticComponent(prop_container_, "/output/haptic", &haptic_);
        inp->CreateSkeletonComponent(
            prop_container_,
            is_left_ ? "/input/skeleton/left" : "/input/skeleton/right",
            is_left_ ? "/skeleton/hand/left" : "/skeleton/hand/right",
            "/pose/raw",
            vr::VRSkeletalTracking_Estimated,
            nullptr,
            0,
            &skeleton_);
        // Immediately notify SteamVR that physical controllers start disconnected until active.
        vr::VRServerDriverHost()->TrackedDevicePoseUpdated(object_id_, pose_, sizeof(vr::DriverPose_t));
        return vr::VRInitError_None;
    }

    void Deactivate() override {
        skeleton_ = vr::k_ulInvalidInputComponentHandle;
        object_id_ = vr::k_unTrackedDeviceIndexInvalid;
        was_connected_ = false;
        input_dedup_.Reset();
    }
    void EnterStandby() override {}
    void* GetComponent(const char*) override { return nullptr; }
    void DebugRequest(const char*, char* buf, uint32_t sz) override {
        if (sz > 0) buf[0] = 0;
    }

    vr::DriverPose_t GetPose() override {
        std::lock_guard<std::mutex> lk(mu_);
        return pose_;
    }

    vr::VRInputComponentHandle_t haptic_handle() const { return haptic_; }

    void UpdateFromBridge(bool ctrl_active, const float pos[3], const float rot[4],
                          const float lin[3], const float ang[3], uint32_t btns,
                          float jx, float jy, float trig, float grip, float battery, const float acc[3]) {
        if (object_id_ == vr::k_unTrackedDeviceIndexInvalid) return;

        const bool prev_connected = was_connected_;
        // Bridge packets also go out for head poses, buttons and hands, each carrying the last
        // controller pose. SteamVR takes every update as "the pose now" and extrapolates it with
        // the velocity, so re-sending a pose that is a few ms old makes a moving controller jump
        // back and forth. Only a new pose (or a connection change) is submitted, as the official
        // driver does.
        const bool same_pose = ctrl_active && prev_connected &&
                               std::memcmp(pos, last_pos_, sizeof(last_pos_)) == 0 &&
                               std::memcmp(rot, last_rot_, sizeof(last_rot_)) == 0;
        if ((ctrl_active || prev_connected) && !same_pose) {
            vr::DriverPose_t p = MakePose(ctrl_active, pos, rot, lin, ang);
            // Like the official driver: the headset's linear acceleration too (angular stays 0).
            if (ctrl_active && acc) {
                for (int i = 0; i < 3; ++i) p.vecAcceleration[i] = std::isfinite(acc[i]) ? acc[i] : 0.0;
            }
            if (!ctrl_active) {
                p.deviceIsConnected = false;
                p.poseIsValid = false;
                p.result = vr::TrackingResult_Running_OutOfRange;
            }
            {
                std::lock_guard<std::mutex> lk(mu_);
                pose_ = p;
            }
            vr::VRServerDriverHost()->TrackedDevicePoseUpdated(object_id_, p, sizeof(vr::DriverPose_t));
            was_connected_ = ctrl_active;
            if (ctrl_active) {
                std::memcpy(last_pos_, pos, sizeof(last_pos_));
                std::memcpy(last_rot_, rot, sizeof(last_rot_));
            }
        }

        const float bat = std::clamp(battery, 0.0f, 1.0f);
        if (std::isfinite(battery)) {
            if (last_battery_ < 0.0f)
                vr::VRProperties()->SetBoolProperty(prop_container_, vr::Prop_DeviceProvidesBatteryStatus_Bool, true);
            if (last_battery_ < 0.0f || std::fabs(bat - last_battery_) >= 0.01f) {
                last_battery_ = bat;
                vr::VRProperties()->SetFloatProperty(prop_container_, vr::Prop_DeviceBatteryPercentage_Float, bat);
            }
        } else if (last_battery_ >= 0.0f) {
            last_battery_ = -1.0f;
            vr::VRProperties()->SetBoolProperty(prop_container_, vr::Prop_DeviceProvidesBatteryStatus_Bool, false);
        }
        auto* inp = vr::VRDriverInput();
        if (ctrl_active) {
            const bool thumb_t = (btns & (kBtnThumbrestTouch | kBtnRockerTouch | kBtnAXTouch | kBtnBYTouch)) != 0;
            const auto delta = input_dedup_.Update(btns, jx, jy, trig, grip, thumb_t);
            if (delta.buttons) {
                inp->UpdateBooleanComponent(ax_click_, (btns & kBtnAXClick) != 0, 0.0);
                inp->UpdateBooleanComponent(ax_touch_, (btns & kBtnAXTouch) != 0, 0.0);
                inp->UpdateBooleanComponent(by_click_, (btns & kBtnBYClick) != 0, 0.0);
                inp->UpdateBooleanComponent(by_touch_, (btns & kBtnBYTouch) != 0, 0.0);
                inp->UpdateBooleanComponent(trig_click_, (btns & kBtnTriggerClick) != 0, 0.0);
                inp->UpdateBooleanComponent(trig_touch_, (btns & kBtnTriggerTouch) != 0, 0.0);
                inp->UpdateBooleanComponent(grip_click_, (btns & kBtnGripClick) != 0, 0.0);
                inp->UpdateBooleanComponent(joy_click_, (btns & kBtnRockerClick) != 0, 0.0);
                inp->UpdateBooleanComponent(joy_touch_, (btns & kBtnRockerTouch) != 0, 0.0);
                inp->UpdateBooleanComponent(thumbrest_touch_, (btns & kBtnThumbrestTouch) != 0, 0.0);
                if (is_left_) {
                    inp->UpdateBooleanComponent(menu_click_, (btns & kBtnMenuClick) != 0, 0.0);
                    inp->UpdateBooleanComponent(menu_touch_, (btns & kBtnMenuClick) != 0, 0.0);
                } else {
                    inp->UpdateBooleanComponent(home_click_, (btns & kBtnHomeClick) != 0, 0.0);
                }
            }
            if (delta.trig) {
                inp->UpdateScalarComponent(trig_val_, trig, 0.0);
            }
            if (delta.grip) {
                inp->UpdateBooleanComponent(grip_touch_, grip > 0.1f, 0.0);
                inp->UpdateScalarComponent(grip_val_, grip, 0.0);
            }
            if (delta.joy_x) {
                inp->UpdateScalarComponent(joy_x_, jx, 0.0);
            }
            if (delta.joy_y) {
                inp->UpdateScalarComponent(joy_y_, jy, 0.0);
            }
            if (delta.skeleton && skeleton_ != vr::k_ulInvalidInputComponentHandle) {
                vr::VRBoneTransform_t bones[kOpenVrBoneCount]{};
                BuildControllerOpenVrSkeleton(is_left_, trig, grip, thumb_t, bones);
                inp->UpdateSkeletonComponent(skeleton_, vr::VRSkeletalMotionRange_WithController,
                                             bones, kOpenVrBoneCount);
                inp->UpdateSkeletonComponent(skeleton_, vr::VRSkeletalMotionRange_WithoutController,
                                             bones, kOpenVrBoneCount);
            }
        } else if (prev_connected) {
            input_dedup_.Reset();
            inp->UpdateBooleanComponent(ax_click_, false, 0.0);
            inp->UpdateBooleanComponent(ax_touch_, false, 0.0);
            inp->UpdateBooleanComponent(by_click_, false, 0.0);
            inp->UpdateBooleanComponent(by_touch_, false, 0.0);
            inp->UpdateBooleanComponent(trig_click_, false, 0.0);
            inp->UpdateBooleanComponent(trig_touch_, false, 0.0);
            inp->UpdateScalarComponent(trig_val_, 0.0f, 0.0);
            inp->UpdateBooleanComponent(grip_click_, false, 0.0);
            inp->UpdateBooleanComponent(grip_touch_, false, 0.0);
            inp->UpdateScalarComponent(grip_val_, 0.0f, 0.0);
            inp->UpdateBooleanComponent(joy_click_, false, 0.0);
            inp->UpdateBooleanComponent(joy_touch_, false, 0.0);
            inp->UpdateScalarComponent(joy_x_, 0.0f, 0.0);
            inp->UpdateScalarComponent(joy_y_, 0.0f, 0.0);
            inp->UpdateBooleanComponent(thumbrest_touch_, false, 0.0);
            if (is_left_) {
                inp->UpdateBooleanComponent(menu_click_, false, 0.0);
                inp->UpdateBooleanComponent(menu_touch_, false, 0.0);
            } else {
                inp->UpdateBooleanComponent(home_click_, false, 0.0);
            }
        }
    }

private:
    bool is_left_;
    float last_battery_ = -1.0f;
    float last_pos_[3]{};
    float last_rot_[4]{};
    bool was_connected_ = false;
    pico_bridge::ControllerInputDedup input_dedup_;
    uint32_t object_id_ = vr::k_unTrackedDeviceIndexInvalid;
    vr::PropertyContainerHandle_t prop_container_ = vr::k_ulInvalidPropertyContainer;
    std::mutex mu_;
    vr::DriverPose_t pose_{};

    vr::VRInputComponentHandle_t ax_click_{}, ax_touch_{}, by_click_{}, by_touch_{};
    vr::VRInputComponentHandle_t trig_click_{}, trig_touch_{}, trig_val_{};
    vr::VRInputComponentHandle_t grip_click_{}, grip_touch_{}, grip_val_{};
    vr::VRInputComponentHandle_t joy_click_{}, joy_touch_{}, joy_x_{}, joy_y_{};
    vr::VRInputComponentHandle_t thumbrest_touch_{};
    vr::VRInputComponentHandle_t menu_click_{}, menu_touch_{}, home_click_{}, haptic_{};
    vr::VRInputComponentHandle_t skeleton_ = vr::k_ulInvalidInputComponentHandle;
};

