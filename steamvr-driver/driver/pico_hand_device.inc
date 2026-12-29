// Included inside anonymous namespace in driver_pico_linux.cpp.
// Native SteamVR 2.19 Hand Tracking Device (`svl_hand_interaction_augmented`):
// Integrates directly with SteamVR Dashboard native hand tracking, laser pointer (`/pose/tip`),
// pinch/grip/point/system gestures, and full 31-bone OpenVR skeletal input (zero controller
// emulation and zero Xbox gamepad fallback!).
class PicoHandDevice : public vr::ITrackedDeviceServerDriver {
public:
    explicit PicoHandDevice(bool is_left) : is_left_(is_left) {
        pose_ = MakePose(false, nullptr, nullptr, nullptr, nullptr);
        pose_.deviceIsConnected = false;
        pose_.poseIsValid = false;
        pose_.result = vr::TrackingResult_Running_OutOfRange;
    }

    vr::EVRInitError Activate(uint32_t unObjectId) override {
        object_id_ = unObjectId;
        prop_container_ = vr::VRProperties()->TrackedDeviceToPropertyContainer(unObjectId);

        vr::VRProperties()->SetStringProperty(prop_container_, vr::Prop_ModelNumber_String,
                                              is_left_ ? "PICO Hand Left" : "PICO Hand Right");
        vr::VRProperties()->SetStringProperty(prop_container_, vr::Prop_ManufacturerName_String, "PICO");
        vr::VRProperties()->SetStringProperty(prop_container_, vr::Prop_ControllerType_String,
                                              "pico_hand");
        vr::VRProperties()->SetStringProperty(prop_container_, vr::Prop_InputProfilePath_String,
                                              "{pico_linux}/input/pico_hand_profile.json");
        vr::VRProperties()->SetStringProperty(prop_container_, vr::Prop_RenderModelName_String,
                                              "{vrlink}shuttlecock");
        vr::VRProperties()->SetInt32Property(prop_container_, vr::Prop_ControllerRoleHint_Int32,
                                             is_left_ ? vr::TrackedControllerRole_LeftHand
                                                      : vr::TrackedControllerRole_RightHand);
        vr::VRProperties()->SetInt32Property(prop_container_, vr::Prop_ControllerHandSelectionPriority_Int32, -1);
        // Critical for optical camera-tracked hands: disables aggressive IMU velocity extrapolation!
        vr::VRProperties()->SetBoolProperty(prop_container_, vr::Prop_DeviceHasNoIMU_Bool, true);
        vr::VRProperties()->SetUint64Property(prop_container_, vr::Prop_SupportedButtons_Uint64,
                                              0xFFFFFFFFFFFFFFFFULL);

        const char* side_str = is_left_ ? "left" : "right";
        auto set_icon = [&](vr::ETrackedDeviceProperty prop, const char* suffix) {
            char buf[128];
            std::snprintf(buf, sizeof(buf), "{vrlink}/icons/%s_handtracking_%s", side_str, suffix);
            vr::VRProperties()->SetStringProperty(prop_container_, prop, buf);
        };
        set_icon(vr::Prop_NamedIconPathDeviceOff_String, "off.png");
        set_icon(vr::Prop_NamedIconPathDeviceSearching_String, "searching.gif");
        set_icon(vr::Prop_NamedIconPathDeviceSearchingAlert_String, "searching.gif");
        set_icon(vr::Prop_NamedIconPathDeviceReady_String, "ready.png");
        set_icon(vr::Prop_NamedIconPathDeviceReadyAlert_String, "ready_info.png");
        set_icon(vr::Prop_NamedIconPathDeviceNotReady_String, "off.png");
        set_icon(vr::Prop_NamedIconPathDeviceStandby_String, "off.png");
        set_icon(vr::Prop_NamedIconPathDeviceAlertLow_String, "ready_info.png");

        auto* inp = vr::VRDriverInput();
        inp->CreateScalarComponent(prop_container_, "/input/trigger/value", &trigger_val_,
                                   vr::VRScalarType_Absolute, vr::VRScalarUnits_NormalizedOneSided);
        inp->CreateBooleanComponent(prop_container_, "/input/trigger/click", &trigger_click_);
        inp->CreateBooleanComponent(prop_container_, "/input/trigger/touch", &trigger_touch_);
        auto rc_val = inp->CreateScalarComponent(prop_container_, "/input/index_pinch/value", &index_pinch_,
                                                 vr::VRScalarType_Absolute, vr::VRScalarUnits_NormalizedOneSided);
        auto rc_clk = inp->CreateBooleanComponent(prop_container_, "/input/index_pinch/click", &index_pinch_click_);
        if (auto* log = vr::VRDriverLog()) {
            char msg[160];
            std::snprintf(msg, sizeof(msg),
                          "[pico_linux] PicoHandDevice(%s) Activate: index_pinch val_rc=%d clk_rc=%d\n",
                          is_left_ ? "L" : "R", static_cast<int>(rc_val), static_cast<int>(rc_clk));
            log->Log(msg);
        }
        inp->CreateScalarComponent(prop_container_, "/input/middle_pinch/value", &middle_pinch_,
                                   vr::VRScalarType_Absolute, vr::VRScalarUnits_NormalizedOneSided);
        inp->CreateBooleanComponent(prop_container_, "/input/middle_pinch/click", &middle_pinch_click_);
        inp->CreateScalarComponent(prop_container_, "/input/ring_pinch/value", &ring_pinch_,
                                   vr::VRScalarType_Absolute, vr::VRScalarUnits_NormalizedOneSided);
        inp->CreateBooleanComponent(prop_container_, "/input/ring_pinch/click", &ring_pinch_click_);
        inp->CreateScalarComponent(prop_container_, "/input/pinky_pinch/value", &pinky_pinch_,
                                   vr::VRScalarType_Absolute, vr::VRScalarUnits_NormalizedOneSided);
        inp->CreateBooleanComponent(prop_container_, "/input/pinky_pinch/click", &pinky_pinch_click_);
        inp->CreateScalarComponent(prop_container_, "/input/grip/value", &grip_val_,
                                   vr::VRScalarType_Absolute, vr::VRScalarUnits_NormalizedOneSided);
        inp->CreateBooleanComponent(prop_container_, "/input/grip/click", &grip_click_);
        inp->CreateBooleanComponent(prop_container_, "/input/index_point/touch", &index_point_);
        inp->CreateBooleanComponent(prop_container_, "/input/system/click", &system_click_);
        inp->CreatePoseComponent(prop_container_, "/pose/grip", &pose_grip_);
        inp->CreatePoseComponent(prop_container_, "/pose/handgrip", &pose_handgrip_);
        inp->CreatePoseComponent(prop_container_, "/pose/tip", &pose_tip_);
        inp->CreateHapticComponent(prop_container_, "/output/haptic", &haptic_);
        inp->CreateSkeletonComponent(
            prop_container_,
            is_left_ ? "/input/skeleton/left" : "/input/skeleton/right",
            is_left_ ? "/skeleton/hand/left" : "/skeleton/hand/right",
            "/pose/raw",
            vr::VRSkeletalTracking_Full,
            nullptr,
            0,
            &skeleton_);
        vr::VRServerDriverHost()->TrackedDevicePoseUpdated(object_id_, pose_, sizeof(vr::DriverPose_t));
        return vr::VRInitError_None;
    }

    void Deactivate() override {
        skeleton_ = vr::k_ulInvalidInputComponentHandle;
        system_click_ = vr::k_ulInvalidInputComponentHandle;
        pose_grip_ = vr::k_ulInvalidInputComponentHandle;
        pose_handgrip_ = vr::k_ulInvalidInputComponentHandle;
        pose_tip_ = vr::k_ulInvalidInputComponentHandle;
        object_id_ = vr::k_unTrackedDeviceIndexInvalid;
        hand_input_dedup_.Reset();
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

    void UpdateFromBridge(const BridgeHandData& hand) {
        if (object_id_ == vr::k_unTrackedDeviceIndexInvalid) return;

        // Live hand joints are only reported while the headset's active input device is hands, so
        // they alone decide whether this device is active; the controllers are muted by the bridge
        // loop instead (PICO 4 Ultra keeps their poses valid in hand mode).
        const bool want_active =
            (hand.active != 0) && ((hand.joint_valid_mask & ((1u << 1) | (1u << 0))) != 0);
        if (!want_active) {
            if (was_connected_) {
                vr::DriverPose_t p = MakePose(false, nullptr, nullptr, nullptr, nullptr);
                p.deviceIsConnected = false;
                p.poseIsValid = false;
                p.result = vr::TrackingResult_Running_OutOfRange;
                {
                    std::lock_guard<std::mutex> lk(mu_);
                    pose_ = p;
                }
                vr::VRServerDriverHost()->TrackedDevicePoseUpdated(object_id_, p, sizeof(vr::DriverPose_t));
                ReleaseGestures();
                ResetFilters();
                was_connected_ = false;
            }
            return;
        }

        // Hand samples arrive slower than the 180 Hz HMD pose packets that carry them; act only on
        // fresh ones so the filters and gesture timers advance once per measurement.
        if (was_connected_ && std::memcmp(&hand, &last_raw_hand_, sizeof(hand)) == 0) return;
        last_raw_hand_ = hand;
        const HandGestureConfig cfg = CurrentHandGestureConfig();
        if (cfg.smoothing != applied_smoothing_) {
            wrist_filter_.Reset();
            applied_smoothing_ = cfg.smoothing;
        }
        const uint64_t now = SteadyMs();
        auto joint_pose = [&](size_t j) {
            return hg::Pose{{hand.joint_pos[j][0], hand.joint_pos[j][1], hand.joint_pos[j][2]},
                            {hand.joint_rot[j][3], hand.joint_rot[j][0], hand.joint_rot[j][1], hand.joint_rot[j][2]}};
        };

        // Device pose = wrist (joint 1, palm as fallback), smoothed as a whole.
        const size_t root_j = ((hand.joint_valid_mask & (1u << 1)) != 0) ? 1u : 0u;
        hg::Pose raw_wrist = joint_pose(root_j);
        if (!hg::Usable(raw_wrist)) return;
        raw_wrist.rot = hg::Unit(raw_wrist.rot);
        hg::FilteredPose wrist{raw_wrist, {}, {}};
        if (cfg.smoothing) wrist = wrist_filter_.Update(raw_wrist, now);

        // Fingers keep their measured shape and move rigidly with the smoothed wrist.
        const hg::Q to_smoothed = hg::Product(wrist.pose.rot, hg::Conjugate(raw_wrist.rot));
        auto follow_wrist = [&](const hg::Pose& p) {
            return hg::Pose{wrist.pose.pos + hg::Rotate(to_smoothed, p.pos - raw_wrist.pos),
                            hg::Unit(hg::Product(to_smoothed, p.rot))};
        };
        BridgeHandData shaped = hand;
        for (size_t j = 0; j < kHandJointCount; ++j) {
            if ((hand.joint_valid_mask & (1u << j)) == 0) continue;
            hg::Pose jp = joint_pose(j);
            if (!hg::Usable(jp)) continue;
            hg::Pose out = follow_wrist(jp);
            shaped.joint_pos[j][0] = float(out.pos.x);
            shaped.joint_pos[j][1] = float(out.pos.y);
            shaped.joint_pos[j][2] = float(out.pos.z);
            shaped.joint_rot[j][0] = float(out.rot.x);
            shaped.joint_rot[j][1] = float(out.rot.y);
            shaped.joint_rot[j][2] = float(out.rot.z);
            shaped.joint_rot[j][3] = float(out.rot.w);
        }

        // Ray: rigid on the smoothed wrist, like the ray an app such as VRChat derives from the hand
        // pose itself. The headset's aim pose (computed from shoulder and hand, and noisy) only
        // calibrates the ray's offset from the wrist, averaged over ~8 s so it never moves the ray
        // on its own; a stack of extra ray filters only added lag and an acceleration-curve feel.
        bool aim_ok = (hand.aim_valid & 1u) != 0;
        if (aim_ok) {
            hg::Pose aim{{hand.aim_pos[0], hand.aim_pos[1], hand.aim_pos[2]},
                         {hand.aim_rot[3], hand.aim_rot[0], hand.aim_rot[1], hand.aim_rot[2]}};
            aim_ok = hg::Usable(aim) && hg::Length(aim.pos - raw_wrist.pos) < 0.6;
            if (aim_ok) {
                aim.rot = hg::Unit(aim.rot);
                last_aim_raw_ = aim;
                const hg::Q inv = hg::Conjugate(raw_wrist.rot);
                hg::Pose offset{hg::Rotate(inv, aim.pos - raw_wrist.pos), hg::Unit(hg::Product(inv, aim.rot))};
                if (!have_aim_offset_ || !cfg.smoothing) {
                    aim_offset_ = offset;
                } else {
                    const double dt = double(std::min<uint64_t>(now - aim_offset_time_, 100)) / 1000;
                    const double a = 1 - std::exp(-dt / kAimOffsetSeconds);
                    aim_offset_ = {aim_offset_.pos + (offset.pos - aim_offset_.pos) * a,
                                   hg::Slerp(aim_offset_.rot, offset.rot, a)};
                }
                aim_offset_time_ = now;
                have_aim_offset_ = true;
            }
        }
        if (have_aim_offset_) {
            tip_world_ = {wrist.pose.pos + hg::Rotate(wrist.pose.rot, aim_offset_.pos),
                          hg::Unit(hg::Product(wrist.pose.rot, aim_offset_.rot))};
            have_tip_ = true;
        } else if ((hand.joint_valid_mask & 1u) != 0) {
            // Neutral ray from the palm until the first valid aim pose arrives.
            tip_world_ = follow_wrist(joint_pose(0));
            have_tip_ = hg::Usable(tip_world_);
        }
        if (have_tip_) stab_.Record(tip_world_, now);

        // ---- Gestures from the measured (unsmoothed) joints ----
        hg::Joints joints{};
        constexpr uint32_t kFingerJoints = 0x3FFFFFEu;  // joints 1..25
        bool geo_ok = (hand.joint_valid_mask & kFingerJoints) == kFingerJoints;
        for (size_t j = 0; geo_ok && j < kHandJointCount; ++j) {
            joints[j] = {hand.joint_pos[j][0], hand.joint_pos[j][1], hand.joint_pos[j][2]};
            geo_ok = hg::Finite(joints[j]);
        }
        hg::PinchGeometry geo{};
        std::array<double, 4> curls{};
        geo_ok = geo_ok && hg::FingerCurls(joints, curls) && hg::IndexPinchGeometry(joints, curls, geo);

        // Left palm up + index pinch held 1 s -> system button (SteamVR Dashboard).
        bool palm_up = false;
        if (is_left_ && cfg.dashboard) {
            double dot_up = 0, dot_geo = 0;
            const bool geo_dot = geo_ok && hg::PalmUpDot(joints, true, dot_geo);
            bool valid = geo_ok && (hand.joint_valid_mask & 1u) != 0 &&
                         hg::PalmUpDotFromPalmJoint(joint_pose(0).rot, dot_up);
            if (!valid && geo_dot) {
                dot_up = dot_geo;
                valid = true;
            }
            const bool was_up = palm_gate_.up;
            palm_up = palm_gate_.Update(dot_up, valid);
            bool pulse = dash_pinch_.Update(geo, now, valid, palm_up ? kDashboardHoldMs : UINT64_MAX, true,
                                            hg::StrictIndex);
            if (!palm_up) {
                dash_pinch_.pressing = false;
                dash_pinch_.pulseUntil = 0;
                pulse = false;
            }
            if (was_up != palm_up) LogGesture("palm %s (palm_up_dot=%.2f)", palm_up ? "up" : "down", dot_up);
            // While the palm is roughly up, sample what the Dashboard gesture sees.
            if (valid && dot_up > 0.3 && now - last_palm_diag_ >= 300 && palm_diag_count_ < 120) {
                last_palm_diag_ = now;
                ++palm_diag_count_;
                char msg[260];
                std::snprintf(msg, sizeof(msg),
                              "[pico_hand] left palm: up_dot=%.2f geo_dot=%.2f gate=%d index=%.2f other=%.2f "
                              "fist=%d armed=%d holding=%d\n",
                              dot_up, geo_dot ? dot_geo : -9.0, palm_up, geo.indexDistance, geo.otherDistance,
                              geo.fist, dash_pinch_.armed, dash_pinch_.pressing);
                vr::VRDriverLog()->Log(msg);
            }
            SetSystem(pulse);
        } else {
            palm_gate_.Reset();
            dash_pinch_.Reset();
            SetSystem(false);
        }

        // Index pinch -> trigger and index_pinch click. The left hand's pinch is reserved for the
        // Dashboard while its palm faces up.
        float idx_v = 0.0f;
        bool idx_c = false;
        if (geo_ok) {
            if (geo.indexDistance >= hg::clickstab::OnsetDistance) stab_.onsetTime = now;
            // While the palm is up the pinch belongs to the Dashboard; turning the hand back over
            // with the fingers still closed must not click, so the trigger re-arms only after the
            // fingers open.
            if (palm_up) trig_pinch_.Reset();
            trig_pinch_.Update(geo, now, true, 0, false, hg::RelaxedIndex);
            idx_c = trig_pinch_.held && !palm_up;
            // Analog approach below the 0.65 click threshold, so "about to click" bindings
            // (e.g. laser mouse lock) still see the fingers closing.
            const double approach = std::clamp((0.55 - geo.indexDistance) / (0.55 - hg::PressDistance), 0.0, 1.0);
            idx_v = idx_c ? 1.0f : (palm_up ? 0.0f : float(approach * 0.5));
        } else {
            // Joints incomplete: fall back to the headset's own pinch strength.
            trig_pinch_.Reset();
            idx_v = std::clamp(std::max(hand.pinch_index, hand.click_strength), 0.0f, 1.0f);
            idx_c = Latch(idx_latched_, idx_v, 0.65f, 0.45f) && !palm_up;
            if (palm_up) idx_v = 0.0f;
        }
        if (idx_c && !trig_out_) {
            if (cfg.click_stabilize && have_tip_ && stab_.Press(now)) {
                LogGesture("pinch press, ray anchored %llu ms back", (unsigned long long)stab_.lastAnchorAgeMs);
            } else {
                LogGesture("pinch press");
            }
        } else if (!idx_c && trig_out_) {
            stab_.Release(now);
            LogGesture("pinch release");
        }
        trig_out_ = idx_c;

        // Four-finger fist -> grip.
        float grp_v = 0.0f;
        bool grp_c = false;
        if (cfg.fist_grip && geo_ok) {
            grp_c = fist_.Update(curls, now, true);
            grp_v = grp_c ? 1.0f : 0.0f;
            if (grp_c != grip_out_) {
                LogGesture("fist %s (curls %.2f %.2f %.2f %.2f)", grp_c ? "closed" : "open", curls[0], curls[1],
                           curls[2], curls[3]);
            }
        } else {
            fist_.Reset();
            grp_v = std::clamp(std::max(hand.grasp_value, hand.pinch_middle), 0.0f, 1.0f);
            grp_c = Latch(grp_latched_, grp_v, 0.65f, 0.45f);
        }
        grip_out_ = grp_c;

        // ---- Publish ----
        float dev_pos[3] = {float(wrist.pose.pos.x), float(wrist.pose.pos.y), float(wrist.pose.pos.z)};
        float dev_rot[4] = {float(wrist.pose.rot.x), float(wrist.pose.rot.y), float(wrist.pose.rot.z),
                            float(wrist.pose.rot.w)};
        // Linear velocity only: SteamVR's rotation prediction swings the ray (a child of this pose)
        // around the wrist with every bit of angular noise, which reads as a circling ray.
        float lin[3] = {float(wrist.velocity.x), float(wrist.velocity.y), float(wrist.velocity.z)};
        vr::DriverPose_t p = MakePose(true, dev_pos, dev_rot, lin, nullptr);
        {
            std::lock_guard<std::mutex> lk(mu_);
            pose_ = p;
        }
        vr::VRServerDriverHost()->TrackedDevicePoseUpdated(object_id_, p, sizeof(vr::DriverPose_t));
        was_connected_ = true;

        auto* inp = vr::VRDriverInput();
        auto to_device = [&](const hg::Pose& world, const hg::Pose& frame) {
            const hg::Q inv = hg::Conjugate(frame.rot);
            hg::V lp = hg::Rotate(inv, world.pos - frame.pos);
            hg::Q lr = hg::Unit(hg::Product(inv, world.rot));
            return PoseToHmdMatrix34(Vec3{float(lp.x), float(lp.y), float(lp.z)},
                                     Quat{float(lr.w), float(lr.x), float(lr.y), float(lr.z)});
        };

        // `/pose/grip` and `/pose/handgrip`: the palm as measured relative to the wrist.
        if ((pose_grip_ != vr::k_ulInvalidInputComponentHandle ||
             pose_handgrip_ != vr::k_ulInvalidInputComponentHandle) &&
            (hand.joint_valid_mask & 1u) != 0) {
            hg::Pose palm = joint_pose(0);
            if (hg::Usable(palm)) {
                vr::HmdMatrix34_t mg = to_device(palm, raw_wrist);
                if (pose_grip_ != vr::k_ulInvalidInputComponentHandle) {
                    inp->UpdatePoseComponent(pose_grip_, &mg, 0.0);
                }
                if (pose_handgrip_ != vr::k_ulInvalidInputComponentHandle) {
                    inp->UpdatePoseComponent(pose_handgrip_, &mg, 0.0);
                }
            }
        }
        // `/pose/tip`: the (anchored while clicking) ray, before the button so a press lands on it.
        if (pose_tip_ != vr::k_ulInvalidInputComponentHandle && have_tip_) {
            const hg::Pose tip_out = stab_.Apply(tip_world_, now);
            vr::HmdMatrix34_t mt = to_device(tip_out, wrist.pose);
            inp->UpdatePoseComponent(pose_tip_, &mt, 0.0);
            NoteRayJitter(aim_ok ? &last_aim_raw_ : nullptr, tip_out, now);
        }

        const float mid_v = std::clamp(hand.pinch_middle, 0.0f, 1.0f);
        const float rng_v = std::clamp(hand.pinch_ring, 0.0f, 1.0f);
        const float pnk_v = std::clamp(hand.pinch_little, 0.0f, 1.0f);
        const bool mid_c = Latch(mid_latched_, mid_v, 0.65f, 0.45f);
        const bool rng_c = Latch(rng_latched_, rng_v, 0.70f, 0.50f);
        const bool pnk_c = Latch(pnk_latched_, pnk_v, 0.70f, 0.50f);

        // Keep `/input/trigger/touch` active while aiming or pinching so overlays that move a
        // laser cursor on touch keep tracking it.
        const bool trig_touch = aim_ok || idx_v >= 0.10f;
        const bool idx_point = aim_ok && (idx_v < 0.25f) && (grp_v < 0.25f);
        const auto delta = hand_input_dedup_.Update(
            idx_v, idx_c, trig_touch, mid_v, mid_c, rng_v, rng_c, pnk_v, pnk_c, grp_v, grp_c, idx_point);
        if (delta.idx_val) {
            inp->UpdateScalarComponent(trigger_val_, idx_v, 0.0);
            inp->UpdateScalarComponent(index_pinch_, idx_v, 0.0);
        }
        if (delta.idx_click) {
            inp->UpdateBooleanComponent(trigger_click_, idx_c, 0.0);
            inp->UpdateBooleanComponent(index_pinch_click_, idx_c, 0.0);
        }
        if (delta.trig_touch) inp->UpdateBooleanComponent(trigger_touch_, trig_touch, 0.0);
        if (delta.mid_val) inp->UpdateScalarComponent(middle_pinch_, mid_v, 0.0);
        if (delta.mid_click) inp->UpdateBooleanComponent(middle_pinch_click_, mid_c, 0.0);
        if (delta.rng_val) inp->UpdateScalarComponent(ring_pinch_, rng_v, 0.0);
        if (delta.rng_click) inp->UpdateBooleanComponent(ring_pinch_click_, rng_c, 0.0);
        if (delta.pnk_val) inp->UpdateScalarComponent(pinky_pinch_, pnk_v, 0.0);
        if (delta.pnk_click) inp->UpdateBooleanComponent(pinky_pinch_click_, pnk_c, 0.0);
        if (delta.grp_val) inp->UpdateScalarComponent(grip_val_, grp_v, 0.0);
        if (delta.grp_click) inp->UpdateBooleanComponent(grip_click_, grp_c, 0.0);
        if (delta.idx_point) inp->UpdateBooleanComponent(index_point_, idx_point, 0.0);

        // Full 31-bone OpenVR skeleton, attached to the smoothed wrist.
        if (skeleton_ != vr::k_ulInvalidInputComponentHandle) {
            vr::VRBoneTransform_t bones[kOpenVrBoneCount]{};
            BuildOpenVrSkeleton(is_left_, dev_pos, dev_rot, shaped, bones);
            inp->UpdateSkeletonComponent(skeleton_, vr::VRSkeletalMotionRange_WithoutController,
                                         bones, kOpenVrBoneCount);
            inp->UpdateSkeletonComponent(skeleton_, vr::VRSkeletalMotionRange_WithController,
                                         bones, kOpenVrBoneCount);
        }
    }

private:
    static constexpr uint64_t kDashboardHoldMs = 1000;
    static constexpr double kAimOffsetSeconds = 8.0;

    static bool Latch(bool& st, float v, float hi, float lo) {
        if (st) {
            if (v < lo) st = false;
        } else if (v >= hi) {
            st = true;
        }
        return st;
    }

    void SetSystem(bool down) {
        if (sys_out_ == down || system_click_ == vr::k_ulInvalidInputComponentHandle) return;
        vr::VRDriverInput()->UpdateBooleanComponent(system_click_, down, 0.0);
        sys_out_ = down;
        if (down) LogGesture("palm-up pinch held: Dashboard");
    }

    // Lift every gesture output when the hand is lost, so nothing stays pressed.
    void ReleaseGestures() {
        SetSystem(false);
        if (trig_out_ || grip_out_) {
            auto* inp = vr::VRDriverInput();
            inp->UpdateScalarComponent(trigger_val_, 0.0f, 0.0);
            inp->UpdateBooleanComponent(trigger_click_, false, 0.0);
            inp->UpdateBooleanComponent(index_pinch_click_, false, 0.0);
            inp->UpdateScalarComponent(index_pinch_, 0.0f, 0.0);
            inp->UpdateScalarComponent(grip_val_, 0.0f, 0.0);
            inp->UpdateBooleanComponent(grip_click_, false, 0.0);
        }
        trig_out_ = grip_out_ = false;
        hand_input_dedup_.Reset();
    }

    // The first 200 gesture events per hand go to vrserver.txt (enough to check a session).
    __attribute__((format(printf, 2, 3))) void LogGesture(const char* fmt, ...) {
        if (gesture_log_count_ >= 200) return;
        ++gesture_log_count_;
        auto* log = vr::VRDriverLog();
        if (!log) return;
        char body[200];
        va_list ap;
        va_start(ap, fmt);
        std::vsnprintf(body, sizeof(body), fmt, ap);
        va_end(ap);
        char msg[240];
        std::snprintf(msg, sizeof(msg), "[pico_hand] %s: %s\n", is_left_ ? "left" : "right", body);
        log->Log(msg);
    }

    // Every 2 s (first 60 times): how far the ray direction moved per second, raw aim pose vs
    // what SteamVR gets. Raw much larger than output = the filter is working.
    void NoteRayJitter(const hg::Pose* raw, const hg::Pose& out, uint64_t now) {
        if (have_prev_ray_) {
            if (raw) raw_ray_deg_ += hg::AngleDegrees(raw->rot, prev_raw_ray_.rot);
            out_ray_deg_ += hg::AngleDegrees(out.rot, prev_out_ray_.rot);
        }
        if (raw) prev_raw_ray_ = *raw;
        prev_out_ray_ = out;
        have_prev_ray_ = true;
        if (!ray_window_start_) ray_window_start_ = now;
        if (now - ray_window_start_ < 2000) return;
        const double secs = double(now - ray_window_start_) / 1000;
        if (ray_diag_count_ < 60) {
            ++ray_diag_count_;
            char msg[200];
            std::snprintf(msg, sizeof(msg), "[pico_hand] %s ray: raw %.1f deg/s, output %.1f deg/s\n",
                          is_left_ ? "left" : "right", raw_ray_deg_ / secs, out_ray_deg_ / secs);
            vr::VRDriverLog()->Log(msg);
        }
        ray_window_start_ = now;
        raw_ray_deg_ = out_ray_deg_ = 0;
    }

    void ResetFilters() {
        wrist_filter_.Reset();
        stab_.Reset();
        trig_pinch_.Reset();
        dash_pinch_.Reset();
        palm_gate_.Reset();
        fist_.Reset();
        have_tip_ = false;
        have_aim_offset_ = false;
        have_prev_ray_ = false;
        ray_window_start_ = 0;
        raw_ray_deg_ = out_ray_deg_ = 0;
        last_raw_hand_ = {};
        idx_latched_ = mid_latched_ = rng_latched_ = pnk_latched_ = grp_latched_ = false;
        hand_input_dedup_.Reset();
    }

    bool is_left_;
    bool was_connected_ = false;
    uint32_t gesture_log_count_ = 0;
    uint32_t palm_diag_count_ = 0;
    uint64_t last_palm_diag_ = 0;
    bool idx_latched_ = false;
    bool mid_latched_ = false;
    bool rng_latched_ = false;
    bool pnk_latched_ = false;
    bool grp_latched_ = false;
    bool sys_out_ = false, trig_out_ = false, grip_out_ = false;
    bool applied_smoothing_ = true;
    BridgeHandData last_raw_hand_{};
    pico_bridge::HandInputDedup hand_input_dedup_;
    uint32_t object_id_ = vr::k_unTrackedDeviceIndexInvalid;
    vr::PropertyContainerHandle_t prop_container_ = vr::k_ulInvalidPropertyContainer;
    std::mutex mu_;
    vr::DriverPose_t pose_{};

    hg::PoseFilter wrist_filter_{};
    hg::ClickStabilizer stab_{};
    hg::IndexPinch trig_pinch_{}, dash_pinch_{};
    hg::PalmUpGate palm_gate_{};
    hg::FourFingerGrip fist_{};
    hg::Pose tip_world_{};
    hg::Pose aim_offset_{};
    uint64_t aim_offset_time_ = 0;
    bool have_aim_offset_ = false;
    hg::Pose last_aim_raw_{}, prev_raw_ray_{}, prev_out_ray_{};
    bool have_prev_ray_ = false;
    uint64_t ray_window_start_ = 0;
    double raw_ray_deg_ = 0, out_ray_deg_ = 0;
    uint32_t ray_diag_count_ = 0;
    bool have_tip_ = false;

    vr::VRInputComponentHandle_t trigger_val_{}, trigger_click_{}, trigger_touch_{};
    vr::VRInputComponentHandle_t index_pinch_{}, middle_pinch_{}, ring_pinch_{}, pinky_pinch_{};
    vr::VRInputComponentHandle_t index_pinch_click_{}, middle_pinch_click_{}, ring_pinch_click_{}, pinky_pinch_click_{};
    vr::VRInputComponentHandle_t grip_val_{}, grip_click_{}, index_point_{}, haptic_{};
    vr::VRInputComponentHandle_t system_click_ = vr::k_ulInvalidInputComponentHandle;
    vr::VRInputComponentHandle_t pose_grip_ = vr::k_ulInvalidInputComponentHandle;
    vr::VRInputComponentHandle_t pose_handgrip_ = vr::k_ulInvalidInputComponentHandle;
    vr::VRInputComponentHandle_t pose_tip_ = vr::k_ulInvalidInputComponentHandle;
    vr::VRInputComponentHandle_t skeleton_ = vr::k_ulInvalidInputComponentHandle;
};

