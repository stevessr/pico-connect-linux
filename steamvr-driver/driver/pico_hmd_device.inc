// Included inside anonymous namespace in driver_pico_linux.cpp.
class PicoHmdDevice : public vr::ITrackedDeviceServerDriver,
                      public vr::IVRDisplayComponent,
                      public vr::IVRDriverDirectModeComponent {
public:
    PicoHmdDevice(uint32_t eye_w, uint32_t eye_h, float fps, uint32_t dp_mode, uint32_t dp_rotation)
        : eye_w_(eye_w), eye_h_(eye_h), fps_(fps), last_dp_mode_(dp_mode) {
        pose_ = MakePose(false, nullptr, nullptr, nullptr, nullptr);
        direct_vk_.SetTargetEyeSize(eye_w, eye_h);
        direct_vk_.SetRefreshRate(fps);
        pico_dp::DpEyeMetadata init_meta{};
        direct_vk_.SetDpState(dp_mode, dp_rotation, init_meta, init_meta);
    }

    uint32_t DpStatus() const { return direct_vk_.DpStatus(); }
    uint32_t DpModesets() const { return direct_vk_.DpModesets(); }

    vr::EVRInitError Activate(uint32_t unObjectId) override {
        object_id_ = unObjectId;
        prop_container_ = vr::VRProperties()->TrackedDeviceToPropertyContainer(unObjectId);
        if(auto* log=vr::VRDriverLog()){
            log->Log("[pico_linux] driver build: stereo-swap-overlay-diagnostics-v2\n");
        }

        // Initialize our Vulkan Direct Mode importer here, but do NOT call vr::VRIPCResourceManager()
        // inside Activate()! On SteamVR 2.19+, GetGenericInterface(IVRIPCResourceManagerClient)
        // immediately tries to connect to VR_CompositorPipe_<pid>, which does not exist until after
        // Activate() finishes and vrcompositor launches — causing a 5s timeout, nullptr return,
        // direct_mode_enabled_=false, and VRInitError_Compositor_CannotDRMLeaseDisplay.
        // VRIPCResourceManager() is acquired lazily inside CreateSwapTextureSet() once vrcompositor is up.
        direct_mode_enabled_ = direct_vk_.Init();
        if (auto* log = vr::VRDriverLog()) {
            uint64_t dbg_luid = 0;
            bool has_dbg_luid = direct_vk_.HasAdapterLuid(&dbg_luid);
            char msg[256];
            std::snprintf(msg, sizeof(msg),
                          "[pico_linux] Activate: direct_mode_enabled=%d gpu='%s' has_luid=%d luid=0x%llx\n",
                          direct_mode_enabled_ ? 1 : 0, direct_vk_.GpuName(),
                          has_dbg_luid ? 1 : 0,
                          static_cast<unsigned long long>(dbg_luid));
            log->Log(msg);
        }

        const std::string model = LoadHeadsetModelName();
        vr::VRProperties()->SetStringProperty(prop_container_, vr::Prop_ModelNumber_String, model.c_str());
        vr::VRDriverLog()->Log(("[pico_linux] headset model: " + model + "\n").c_str());
        vr::VRProperties()->SetStringProperty(prop_container_, vr::Prop_ManufacturerName_String, "PICO");
        vr::VRProperties()->SetStringProperty(prop_container_, vr::Prop_RenderModelName_String, "generic_hmd");
        auto set_hmd_icon = [&](vr::ETrackedDeviceProperty prop, const char* suffix) {
            char buf[128];
            std::snprintf(buf, sizeof(buf), "{vrlink}/icons/headset_pico4_%s", suffix);
            vr::VRProperties()->SetStringProperty(prop_container_, prop, buf);
        };
        set_hmd_icon(vr::Prop_NamedIconPathDeviceOff_String, "off.png");
        set_hmd_icon(vr::Prop_NamedIconPathDeviceSearching_String, "searching.gif");
        set_hmd_icon(vr::Prop_NamedIconPathDeviceSearchingAlert_String, "searching.gif");
        set_hmd_icon(vr::Prop_NamedIconPathDeviceReady_String, "ready.png");
        set_hmd_icon(vr::Prop_NamedIconPathDeviceReadyAlert_String, "info.png");
        set_hmd_icon(vr::Prop_NamedIconPathDeviceNotReady_String, "off.png");
        set_hmd_icon(vr::Prop_NamedIconPathDeviceStandby_String, "off.png");
        set_hmd_icon(vr::Prop_NamedIconPathDeviceAlertLow_String, "ready_low.png");
        // Eye gaze for apps (OpenXR XR_EXT_eye_gaze_interaction, eye-tracked foveated rendering),
        // declared like Valve's Steam Link driver does: the property plus an `/eyetracking`
        // component on the HMD.
        if (SteamVrEyeTrackingEnabled() && model != "PICO 4 Ultra") {
            if (auto* inp = vr::VRDriverInput()) {
                const vr::EVRInputError err =
                    inp->CreateEyeTrackingComponent(prop_container_, "/eyetracking", &eye_tracking_);
                char msg[128];
                std::snprintf(msg, sizeof(msg), "[pico_linux] /eyetracking component: err=%d\n",
                              static_cast<int>(err));
                vr::VRDriverLog()->Log(msg);
                if (err != vr::VRInputError_None) eye_tracking_ = vr::k_ulInvalidInputComponentHandle;
                else vr::VRProperties()->SetBoolProperty(prop_container_, vr::Prop_SupportsXrEyeGazeInteraction_Bool, true);
            }
        }
        vr::VRProperties()->SetFloatProperty(prop_container_, vr::Prop_UserIpdMeters_Float, last_ipd_);
        vr::VRProperties()->SetFloatProperty(prop_container_, vr::Prop_UserHeadToEyeDepthMeters_Float, 0.0f);
        vr::VRProperties()->SetFloatProperty(prop_container_, vr::Prop_DisplayFrequency_Float, fps_);
        // Official `driver_pico.dll::PicoHmd::Activate` (`0x180020308`) sets
        // `Prop_SecondsFromVsyncToPhotons_Float = 0.0f` for direct DP-VR (HMD ATW handles scanout);
        // keep `1/fps` for Wi-Fi/USB streamed mode.
        const float vsync_to_photons =
            (last_dp_mode_ > 0) ? static_cast<float>(direct_vk_.CurrentLeadUs()) * 1e-6f
                                : ((fps_ > 0.0f) ? (1.0f / fps_) : (1.0f / 90.0f));
        vr::VRProperties()->SetFloatProperty(prop_container_, vr::Prop_SecondsFromVsyncToPhotons_Float,
                                             vsync_to_photons);
        vr::VRProperties()->SetUint64Property(prop_container_, vr::Prop_CurrentUniverseId_Uint64, 2);
        vr::VRProperties()->SetBoolProperty(prop_container_, vr::Prop_ReportsTimeSinceVSync_Bool, true);
        vr::VRProperties()->SetBoolProperty(prop_container_, vr::Prop_IsOnDesktop_Bool, false);
        vr::VRProperties()->SetBoolProperty(prop_container_, vr::Prop_DisplayDebugMode_Bool, false);
        vr::VRProperties()->SetBoolProperty(prop_container_, vr::Prop_HasDriverDirectModeComponent_Bool,
                                            direct_mode_enabled_);
        vr::VRProperties()->SetBoolProperty(prop_container_, vr::Prop_DriverDirectModeSendsVsyncEvents_Bool,
                                            direct_mode_enabled_);
        vr::VRProperties()->SetBoolProperty(prop_container_, vr::Prop_Hmd_AllowsClientToControlTextureIndex, true);
        vr::VRProperties()->SetBoolProperty(prop_container_, vr::Prop_Hmd_SupportsAppThrottling_Bool, true);
        vr::VRProperties()->SetBoolProperty(prop_container_, vr::Prop_SupportsXrTextureSets_Bool, true);
        last_battery_ = -1.0f;
        vr::VRProperties()->SetBoolProperty(prop_container_, vr::Prop_DeviceProvidesBatteryStatus_Bool, false);

        uint64_t luid = 0;
        if (direct_mode_enabled_ && direct_vk_.HasAdapterLuid(&luid)) {
            vr::VRProperties()->SetUint64Property(prop_container_, vr::Prop_GraphicsAdapterLuid_Uint64, luid);
        }
        return vr::VRInitError_None;
    }

    void Deactivate() override {
        direct_vk_.Shutdown();
        direct_mode_enabled_ = false;
        object_id_ = vr::k_unTrackedDeviceIndexInvalid;
        eye_dedup_.Reset();
        bridge_state_dedup_.Reset();
    }

    void EnterStandby() override {}

    void* GetComponent(const char* pchComponentNameAndVersion) override {
        if (std::strcmp(pchComponentNameAndVersion, vr::IVRDisplayComponent_Version) == 0) {
            return static_cast<vr::IVRDisplayComponent*>(this);
        }
        if (direct_mode_enabled_ &&
            std::strcmp(pchComponentNameAndVersion, vr::IVRDriverDirectModeComponent_Version) == 0) {
            return static_cast<vr::IVRDriverDirectModeComponent*>(this);
        }
        return nullptr;
    }

    void DebugRequest(const char*, char* pchResponseBuffer, uint32_t unResponseBufferSize) override {
        if (unResponseBufferSize > 0) pchResponseBuffer[0] = 0;
    }

    vr::DriverPose_t GetPose() override {
        std::lock_guard<std::mutex> lk(mu_);
        return pose_;
    }

    // Same shape as Valve's Steam Link driver: origin at the head, target along the gaze
    // direction; all flags off (target straight ahead) while the eyes are not tracked.
    void UpdateEyeTracking(const BridgeTrackingPacket& pkt) {
        if (eye_tracking_ == vr::k_ulInvalidInputComponentHandle) return;
        vr::VREyeTrackingData_t d{};
        d.vGazeTarget = {0.0f, 0.0f, -1.0f};
        const float n2 = pkt.gaze_dir[0] * pkt.gaze_dir[0] + pkt.gaze_dir[1] * pkt.gaze_dir[1] +
                         pkt.gaze_dir[2] * pkt.gaze_dir[2];
        const bool valid = pkt.gaze_valid != 0 && std::isfinite(n2) && n2 > 0.25f;
        if (valid) {
            const float inv = 1.0f / std::sqrt(n2);
            d.bActive = d.bValid = d.bTracked = true;
            d.vGazeTarget = {pkt.gaze_dir[0] * inv, pkt.gaze_dir[1] * inv, pkt.gaze_dir[2] * inv};
        }
        const float target[3]{d.vGazeTarget.v[0], d.vGazeTarget.v[1], d.vGazeTarget.v[2]};
        if (!eye_dedup_.ShouldEmit(valid, target)) return;
        vr::VRDriverInput()->UpdateEyeTrackingComponent(eye_tracking_, &d, 0.0);
    }

    // Report the headset's PipeWire audio devices, which SteamVR plays its own sounds (dashboard,
    // UI) to and makes the default while it runs. Re-read once a second: the GUI recreates them
    // when the audio streams restart.
    void UpdateAudioDevices() {
        const auto now = std::chrono::steady_clock::now();
        if (now < next_audio_check_) return;
        next_audio_check_ = now + std::chrono::seconds(1);
        const AudioNodes n = ReadAudioNodes();
        if (n == audio_nodes_) return;
        audio_nodes_ = n;
        auto* props = vr::VRProperties();
        props->SetInt32Property(prop_container_, vr::Prop_Audio_PipewirePlaybackNode_Int32, n.playback);
        props->SetInt32Property(prop_container_, vr::Prop_Audio_PipewireRecordingNode_Int32, n.recording);
        props->SetStringProperty(prop_container_, vr::Prop_Audio_DefaultPlaybackDeviceId_String,
                                 n.playback_name.c_str());
        props->SetStringProperty(prop_container_, vr::Prop_Audio_DefaultRecordingDeviceId_String,
                                 n.recording_name.c_str());
        char msg[256];
        std::snprintf(msg, sizeof(msg), "[pico_linux] HMD audio devices: playback=%d %s recording=%d %s\n",
                      n.playback, n.playback_name.c_str(), n.recording, n.recording_name.c_str());
        vr::VRDriverLog()->Log(msg);
    }

    void UpdateFromBridge(const BridgeTrackingPacket& pkt) {
        if (object_id_ == vr::k_unTrackedDeviceIndexInvalid) return;
        UpdateEyeTracking(pkt);
        UpdateAudioDevices();
        const float pkt_qn2 = pkt.hmd_rot[0] * pkt.hmd_rot[0] + pkt.hmd_rot[1] * pkt.hmd_rot[1] +
                              pkt.hmd_rot[2] * pkt.hmd_rot[2] + pkt.hmd_rot[3] * pkt.hmd_rot[3];
        const bool valid_hmd_quat = (pkt.hmd_active != 0) && std::isfinite(pkt_qn2) && (pkt_qn2 >= 0.5f);
        // Keep velocity extrapolation off by default (`PICO_DP_USE_VEL=0`) so asynchronous 90.00Hz
        // USB poses vs 89.939Hz DP VBlank never overshoot and snap backwards on the next USB packet,
        // and `SubmitLayer` matches exact verbatim HMD quaternions in `pose_ring_`. Set
        // `PICO_DP_USE_VEL=1` to A/B test SteamVR velocity extrapolation.
        static const bool kDpUseVel = []() -> bool {
            const char* env = std::getenv("PICO_DP_USE_VEL");
            return env && env[0] == '1';
        }();
        const bool is_dup_pose = has_hmd_pose_ && valid_hmd_quat && pkt.timestamp_ns != 0 &&
                                 pkt.timestamp_ns == last_hmd_ts_ns_;
        vr::DriverPose_t p{};
        if (!is_dup_pose) {
            const float* hmd_lin = (pkt.dp_mode > 0 && kDpUseVel) ? pkt.hmd_lin_vel : nullptr;
            const float* hmd_ang = (pkt.dp_mode > 0 && kDpUseVel) ? pkt.hmd_ang_vel : nullptr;
            p = MakePose(valid_hmd_quat, pkt.hmd_pos, pkt.hmd_rot, hmd_lin, hmd_ang);
        }
        bool ipd_changed = false;
        float new_ipd = last_ipd_;
        bool fps_changed = false;
        float new_fps = fps_;
        bool dp_mode_changed = false;
        bool fov_changed = false;
        float new_left_fov[4]{};
        float new_right_fov[4]{};
        bool eye_to_head_changed = false;
        vr::HmdMatrix34_t new_eye_l{};
        vr::HmdMatrix34_t new_eye_r{};
        auto valid_fov = [](const float f[4]) {
            return std::isfinite(f[0]) && std::isfinite(f[1]) && std::isfinite(f[2]) &&
                   std::isfinite(f[3]) && f[0] < -0.1f && f[1] > 0.1f && f[2] > 0.1f &&
                   f[3] < -0.1f;
        };
        auto build_eye_mat = [](const float pos[3], const float rot[4], vr::HmdMatrix34_t& out) {
            float r[3][3]{};
            QuatXyzwToMat33(rot, r);
            for (int row = 0; row < 3; ++row) {
                for (int col = 0; col < 3; ++col) {
                    out.m[row][col] = r[row][col];
                }
                out.m[row][3] = pos[row];
            }
        };
        {
            std::lock_guard<std::mutex> lk(mu_);
            if (!is_dup_pose) {
                pose_ = p;
            }
            if (pkt.dp_mode != last_dp_mode_) {
                last_dp_mode_ = pkt.dp_mode;
                dp_mode_changed = true;
            }
            if (pkt.ipd > 0.04f && pkt.ipd < 0.09f && std::fabs(pkt.ipd - last_ipd_) > 1e-4f) {
                last_ipd_ = pkt.ipd;
                new_ipd = pkt.ipd;
                ipd_changed = true;
            }
            if (pkt.refresh_rate >= 60.0f && pkt.refresh_rate <= 144.0f &&
                std::fabs(pkt.refresh_rate - fps_) > 0.5f) {
                fps_ = pkt.refresh_rate;
                new_fps = pkt.refresh_rate;
                fps_changed = true;
            }
            if (pkt.eye_width >= 320 && pkt.eye_width <= 8192 &&
                pkt.eye_height >= 320 && pkt.eye_height <= 8192) {
                const uint32_t next_w = pkt.eye_width & ~1u;
                const uint32_t next_h = pkt.eye_height & ~1u;
                if (next_w != eye_w_ || next_h != eye_h_) {
                    eye_w_ = next_w;
                    eye_h_ = next_h;
                    direct_vk_.SetTargetEyeSize(eye_w_, eye_h_);
                }
            }
            if (valid_fov(pkt.left_fov) && valid_fov(pkt.right_fov)) {
                for (int i = 0; i < 4; ++i) {
                    if (std::fabs(pkt.left_fov[i] - left_fov_[i]) > 1e-4f ||
                        std::fabs(pkt.right_fov[i] - right_fov_[i]) > 1e-4f) {
                        fov_changed = true;
                    }
                    left_fov_[i] = pkt.left_fov[i];
                    right_fov_[i] = pkt.right_fov[i];
                    new_left_fov[i] = left_fov_[i];
                    new_right_fov[i] = right_fov_[i];
                }
            }
            if (pkt.eye_to_head_valid != 0) {
                bool diff = !has_eye_to_head_ || ipd_changed;
                for (int i = 0; i < 3 && !diff; ++i) {
                    if (std::fabs(pkt.left_eye_pos[i] - last_left_eye_pos_[i]) > 1e-4f ||
                        std::fabs(pkt.right_eye_pos[i] - last_right_eye_pos_[i]) > 1e-4f) {
                        diff = true;
                    }
                }
                for (int i = 0; i < 4 && !diff; ++i) {
                    if (std::fabs(pkt.left_eye_rot[i] - last_left_eye_rot_[i]) > 1e-4f ||
                        std::fabs(pkt.right_eye_rot[i] - last_right_eye_rot_[i]) > 1e-4f) {
                        diff = true;
                    }
                }
                if (diff) {
                    has_eye_to_head_ = true;
                    for (int i = 0; i < 3; ++i) {
                        last_left_eye_pos_[i] = pkt.left_eye_pos[i];
                        last_right_eye_pos_[i] = pkt.right_eye_pos[i];
                    }
                    for (int i = 0; i < 4; ++i) {
                        last_left_eye_rot_[i] = pkt.left_eye_rot[i];
                        last_right_eye_rot_[i] = pkt.right_eye_rot[i];
                    }
                    build_eye_mat(pkt.left_eye_pos, pkt.left_eye_rot, new_eye_l);
                    build_eye_mat(pkt.right_eye_pos, pkt.right_eye_rot, new_eye_r);
                    eye_to_head_changed = true;
                }
            } else if (!has_eye_to_head_ || ipd_changed) {
                // Older peers may send IPD without explicit eye poses.
                last_left_eye_pos_[0]=-last_ipd_*0.5f;
                last_right_eye_pos_[0]=last_ipd_*0.5f;
                build_eye_mat(last_left_eye_pos_,last_left_eye_rot_,new_eye_l);
                build_eye_mat(last_right_eye_pos_,last_right_eye_rot_,new_eye_r);
                eye_to_head_changed=true;
                has_eye_to_head_=true;
            }
        }
        {
            direct_vk_.SetDpRelinkSeq(pkt.dp_relink_seq);
            const uint32_t fps_u = static_cast<uint32_t>(std::lround(new_fps));
            pico_bridge::BridgeStateSnapshot snap{};
            snap.timestamp_ns = pkt.timestamp_ns;
            snap.dp_mode = pkt.dp_mode;
            snap.dp_rotation = pkt.dp_rotation;
            snap.enc_codec = pkt.enc_codec;
            snap.enc_bitrate_kbps = pkt.enc_bitrate_kbps;
            snap.fps = fps_u;
            snap.enc_force_idr_seq = pkt.enc_force_idr_seq;
            snap.enc_aadt_mode = pkt.enc_aadt_mode;
            snap.valid_hmd_quat = valid_hmd_quat ? 1u : 0u;
            std::memcpy(snap.left_fov, pkt.left_fov, sizeof(snap.left_fov));
            std::memcpy(snap.right_fov, pkt.right_fov, sizeof(snap.right_fov));
            std::memcpy(snap.left_gaze, pkt.left_gaze, sizeof(snap.left_gaze));
            std::memcpy(snap.right_gaze, pkt.right_gaze, sizeof(snap.right_gaze));
            std::memcpy(snap.hmd_rot, pkt.hmd_rot, sizeof(snap.hmd_rot));
            std::memcpy(snap.hmd_pos, pkt.hmd_pos, sizeof(snap.hmd_pos));
            std::memcpy(snap.hmd_ang_vel, pkt.hmd_ang_vel, sizeof(snap.hmd_ang_vel));
            if (bridge_state_dedup_.ShouldEmit(snap)) {
                pico_dp::DpEyeMetadata ml{};
                pico_dp::DpEyeMetadata mr{};
                for (int i = 0; i < 4; ++i) {
                    ml.fov[i] = pkt.left_fov[i];
                    mr.fov[i] = pkt.right_fov[i];
                    if (valid_hmd_quat) {
                        ml.orientation[i] = pkt.hmd_rot[i];
                        mr.orientation[i] = pkt.hmd_rot[i];
                    }
                }
                if (valid_hmd_quat) {
                    for (int i = 0; i < 3; ++i) {
                        ml.position[i] = pkt.hmd_pos[i];
                        mr.position[i] = pkt.hmd_pos[i];
                    }
                }
                ml.gaze[0] = pkt.left_gaze[0];
                ml.gaze[1] = pkt.left_gaze[1];
                mr.gaze[0] = pkt.right_gaze[0];
                mr.gaze[1] = pkt.right_gaze[1];
                direct_vk_.SetBridgeState(
                    pkt.dp_mode,
                    pkt.dp_rotation,
                    ml,
                    mr,
                    pkt.enc_codec,
                    pkt.enc_bitrate_kbps,
                    fps_u,
                    pkt.enc_force_idr_seq,
                    pkt.hmd_rot,
                    pkt.hmd_pos,
                    pkt.hmd_ang_vel,
                    pkt.timestamp_ns,
                    pkt.enc_aadt_mode);
            }
        }
        if (ipd_changed) {
            vr::VRProperties()->SetFloatProperty(prop_container_, vr::Prop_UserIpdMeters_Float, new_ipd);
        }
        const float hmd_bat = std::clamp(pkt.hmd_battery, 0.0f, 1.0f);
        if (std::isfinite(pkt.hmd_battery)) {
            if (last_battery_ < 0.0f)
                vr::VRProperties()->SetBoolProperty(prop_container_, vr::Prop_DeviceProvidesBatteryStatus_Bool, true);
            if (last_battery_ < 0.0f || std::fabs(hmd_bat - last_battery_) >= 0.01f) {
                last_battery_ = hmd_bat;
                vr::VRProperties()->SetFloatProperty(prop_container_, vr::Prop_DeviceBatteryPercentage_Float, hmd_bat);
            }
        } else if (last_battery_ >= 0.0f) {
            last_battery_ = -1.0f;
            vr::VRProperties()->SetBoolProperty(prop_container_, vr::Prop_DeviceProvidesBatteryStatus_Bool, false);
        }
        if (eye_to_head_changed) {
            vr::VRServerDriverHost()->SetDisplayEyeToHead(object_id_, new_eye_l, new_eye_r);
            if (ipd_changed) {
                vr::VREvent_Data_t ev{};
                ev.ipd.ipdMeters=new_ipd;
                vr::VRServerDriverHost()->VendorSpecificEvent(object_id_,vr::VREvent_IpdChanged,ev,0.0);
            }
            if (auto* log = vr::VRDriverLog()) {
                char msg[256];
                std::snprintf(
                    msg, sizeof(msg),
                    "[pico_linux] SetDisplayEyeToHead: ipd=%.2fmm explicit=%u L_pos=[%.4f,%.4f,%.4f] R_pos=[%.4f,%.4f,%.4f]\n",
                    last_ipd_*1000.0f,pkt.eye_to_head_valid,
                    new_eye_l.m[0][3],new_eye_l.m[1][3],new_eye_l.m[2][3],
                    new_eye_r.m[0][3],new_eye_r.m[1][3],new_eye_r.m[2][3]);
                log->Log(msg);
            }
        }
        const bool now_streaming = (pkt.enc_codec != 0 || pkt.dp_mode != 0);
        const bool streaming_started = now_streaming && !streaming_active_;
        streaming_active_ = now_streaming;
        if (fps_changed || dp_mode_changed || streaming_started) {
            direct_vk_.SetRefreshRate(new_fps);
            vr::VRProperties()->SetFloatProperty(prop_container_, vr::Prop_DisplayFrequency_Float, new_fps);
            const float v2p =
                (pkt.dp_mode > 0) ? static_cast<float>(direct_vk_.CurrentLeadUs()) * 1e-6f
                                  : ((new_fps > 0.0f) ? (1.0f / new_fps) : (1.0f / 90.0f));
            vr::VRProperties()->SetFloatProperty(prop_container_, vr::Prop_SecondsFromVsyncToPhotons_Float, v2p);
            last_v2p_lead_us_ = (pkt.dp_mode > 0) ? direct_vk_.CurrentLeadUs() : -1;
        } else if (pkt.dp_mode > 0) {
            // Keep SteamVR's vsync->photons in step with the adaptive running-start lead.
            const int64_t lead = direct_vk_.CurrentLeadUs();
            if (last_v2p_lead_us_ < 0 || std::llabs(lead - last_v2p_lead_us_) >= 500) {
                vr::VRProperties()->SetFloatProperty(prop_container_, vr::Prop_SecondsFromVsyncToPhotons_Float,
                                                     static_cast<float>(lead) * 1e-6f);
                last_v2p_lead_us_ = lead;
            }
        }
        if (fov_changed) {
            vr::HmdRect2_t rect_l{};
            // FOV arrives as half-angles in radians; HmdRect2_t (and GetProjectionRaw) use
            // tangents, so the conversion is mandatory here.
            rect_l.vTopLeft.v[0] = std::tan(new_left_fov[0]);
            rect_l.vTopLeft.v[1] = std::tan(-new_left_fov[2]);
            rect_l.vBottomRight.v[0] = std::tan(new_left_fov[1]);
            rect_l.vBottomRight.v[1] = std::tan(-new_left_fov[3]);
            vr::HmdRect2_t rect_r{};
            rect_r.vTopLeft.v[0] = std::tan(new_right_fov[0]);
            rect_r.vTopLeft.v[1] = std::tan(-new_right_fov[2]);
            rect_r.vBottomRight.v[0] = std::tan(new_right_fov[1]);
            rect_r.vBottomRight.v[1] = std::tan(-new_right_fov[3]);
            vr::VRServerDriverHost()->SetDisplayProjectionRaw(object_id_, rect_l, rect_r);
            vr::VREvent_Data_t ev{};
            vr::VRServerDriverHost()->VendorSpecificEvent(
                object_id_, vr::VREvent_LensDistortionChanged, ev, 0.0);
            if (auto* log = vr::VRDriverLog()) {
                char msg[256];
                std::snprintf(
                    msg, sizeof(msg),
                    "[pico_linux] FOV updated -> SetDisplayProjectionRaw L=[%.4f,%.4f,%.4f,%.4f] R=[%.4f,%.4f,%.4f,%.4f]\n",
                    new_left_fov[0], new_left_fov[1], new_left_fov[2], new_left_fov[3],
                    new_right_fov[0], new_right_fov[1], new_right_fov[2], new_right_fov[3]);
                log->Log(msg);
            }
        }
        // Only push TrackedDevicePoseUpdated when a genuinely new HMD pose timestamp arrives;
        // asynchronous hand/controller/keepalive bridge packets carry the previous HMD pose and
        // re-submitting a duplicate pose at a later wall-clock time causes stop-go HMD micro-jitter!
        if (!has_hmd_pose_ || (valid_hmd_quat && (pkt.timestamp_ns != last_hmd_ts_ns_ || pkt.timestamp_ns == 0))) {
            has_hmd_pose_ = true;
            last_hmd_ts_ns_ = pkt.timestamp_ns;
            vr::VRServerDriverHost()->TrackedDevicePoseUpdated(object_id_, p, sizeof(vr::DriverPose_t));
        }
    }

    // IVRDisplayComponent
    void GetWindowBounds(int32_t* pnX, int32_t* pnY, uint32_t* pnWidth, uint32_t* pnHeight) override {
        std::lock_guard<std::mutex> lk(mu_);
        *pnX = 0;
        *pnY = 0;
        *pnWidth = eye_w_ * 2;
        *pnHeight = eye_h_;
    }

    bool IsDisplayOnDesktop() override { return false; }
    bool IsDisplayRealDisplay() override { return false; }

    void GetRecommendedRenderTargetSize(uint32_t* pnWidth, uint32_t* pnHeight) override {
        std::lock_guard<std::mutex> lk(mu_);
        *pnWidth = eye_w_;
        *pnHeight = eye_h_;
    }

    void GetEyeOutputViewport(vr::EVREye eEye, uint32_t* pnX, uint32_t* pnY,
                              uint32_t* pnWidth, uint32_t* pnHeight) override {
        std::lock_guard<std::mutex> lk(mu_);
        *pnY = 0;
        *pnWidth = eye_w_;
        *pnHeight = eye_h_;
        *pnX = (eEye == vr::Eye_Left) ? 0 : eye_w_;
    }

    void GetProjectionRaw(vr::EVREye eEye, float* pfLeft, float* pfRight, float* pfTop, float* pfBottom) override {
        std::lock_guard<std::mutex> lk(mu_);
        // FovChangedEvent::FovInfo carries half-angles in radians; SteamVR wants tangents
        // (PICO 4 Ultra reports 0.9075 rad = 52 deg half-FOV, i.e. the ~105 deg panel spec).
        // Passing the radians through unconverted made SteamVR render an 85 deg FOV and the
        // headset magnify it, which showed up as stretched picture towards the edges.
        auto to_tan = [](float v) { return std::tan(v); };
        const float* f = (eEye == vr::Eye_Left) ? left_fov_ : right_fov_;
        *pfLeft = std::min(to_tan(f[0]), -1e-4f);
        *pfRight = std::max(to_tan(f[1]), 1e-4f);
        *pfTop = std::min(to_tan(-f[2]), -1e-4f);
        *pfBottom = std::max(to_tan(-f[3]), 1e-4f);
    }

    vr::DistortionCoordinates_t ComputeDistortion(vr::EVREye, float fU, float fV) override {
        vr::DistortionCoordinates_t c{};
        c.rfRed[0] = fU;   c.rfRed[1] = fV;
        c.rfGreen[0] = fU; c.rfGreen[1] = fV;
        c.rfBlue[0] = fU;  c.rfBlue[1] = fV;
        return c;
    }

    bool ComputeInverseDistortion(vr::HmdVector2_t* pResult, vr::EVREye, uint32_t, float fU, float fV) override {
        if (pResult) {
            pResult->v[0] = fU;
            pResult->v[1] = fV;
        }
        return true;
    }

    // IVRDriverDirectModeComponent_009 (New SteamVR Linux Direct-Mode Capture API)
    void CreateSwapTextureSet(uint32_t unPid, const SwapTextureSetDesc_t* pSwapTextureSetDesc,
                              SwapTextureSet_t* pOutSwapTextureSet) override {
        direct_vk_.CreateSwapTextureSet(unPid, pSwapTextureSetDesc, pOutSwapTextureSet);
    }

    void DestroySwapTextureSet(vr::SharedTextureHandle_t sharedTextureHandle) override {
        direct_vk_.DestroySwapTextureSet(sharedTextureHandle);
    }

    void DestroyAllSwapTextureSets(uint32_t unPid) override {
        direct_vk_.DestroyAllSwapTextureSets(unPid);
    }

    void GetNextSwapTextureSetIndex(vr::SharedTextureHandle_t sharedTextureHandles[2],
                                    uint32_t (*pIndices)[2]) override {
        direct_vk_.GetNextSwapTextureSetIndex(sharedTextureHandles, pIndices);
    }

    void SubmitLayer(const SubmitLayerPerEye_t (&perEye)[2]) override {
        direct_vk_.SubmitLayer(perEye);
    }

    void Present(vr::SharedTextureHandle_t syncTexture) override {
        if (present_log_count_ < 5 || (syncTexture != 0 && !logged_nonzero_sync_)) {
            if (syncTexture != 0) logged_nonzero_sync_ = true;
            ++present_log_count_;
            if (auto* log = vr::VRDriverLog()) {
                char msg[128];
                std::snprintf(msg, sizeof(msg),
                              "[pico_linux] Present #%u: syncTexture=0x%llx\n",
                              present_log_count_,
                              static_cast<unsigned long long>(syncTexture));
                log->Log(msg);
            }
        }
        direct_vk_.Present();
    }

    void PostPresent(const Throttling_t* pThrottling) override {
        uint32_t throttle_frames = 0;
        if (pThrottling != nullptr) {
            throttle_frames = pThrottling->nFramesToThrottle;
            if (pThrottling->nFramesToThrottle != last_throttle_frames_ ||
                pThrottling->nAdditionalFramesToPredict != last_predict_frames_) {
                last_throttle_frames_ = pThrottling->nFramesToThrottle;
                last_predict_frames_ = pThrottling->nAdditionalFramesToPredict;
                if (auto* log = vr::VRDriverLog()) {
                    char msg[160];
                    std::snprintf(
                        msg, sizeof(msg),
                        "[pico_linux] Throttling: framesToThrottle=%u additionalFramesToPredict=%u\n",
                        last_throttle_frames_, last_predict_frames_);
                    log->Log(msg);
                }
            }
        }
        direct_vk_.PostPresent(throttle_frames);
    }

    void GetFrameTiming(vr::DriverDirectMode_FrameTiming* pFrameTiming) override {
        if (!pFrameTiming || pFrameTiming->m_nSize < sizeof(vr::DriverDirectMode_FrameTiming)) {
            return;
        }
        // ALVR Linux pattern: consume skipped ticks without reporting dropped frames (which
        // would push vrcompositor into a half-rate interleaved reprojection spiral).
        (void)direct_vk_.TakeSkippedVsyncs();
        pFrameTiming->m_nNumFramePresents = 1;
        pFrameTiming->m_nNumMisPresented = 0;
        pFrameTiming->m_nNumDroppedFrames = 0;
        pFrameTiming->m_nReprojectionFlags = 0;
    }

private:
    uint32_t object_id_ = vr::k_unTrackedDeviceIndexInvalid;
    vr::PropertyContainerHandle_t prop_container_ = vr::k_ulInvalidPropertyContainer;
    uint32_t eye_w_;
    uint32_t eye_h_;
    float fps_;
    uint32_t last_dp_mode_ = 0;
    float last_ipd_ = 0.064f;
    vr::VRInputComponentHandle_t eye_tracking_ = vr::k_ulInvalidInputComponentHandle;
    pico_bridge::EyeTrackingDedup eye_dedup_;
    pico_bridge::BridgeStateDedup bridge_state_dedup_;
    AudioNodes audio_nodes_;
    std::chrono::steady_clock::time_point next_audio_check_{};
    bool has_eye_to_head_ = false;
    float last_left_eye_pos_[3] = {-0.032f, 0.0f, 0.0f};
    float last_left_eye_rot_[4] = {0.0f, 0.0f, 0.0f, 1.0f};
    float last_right_eye_pos_[3] = {0.032f, 0.0f, 0.0f};
    float last_right_eye_rot_[4] = {0.0f, 0.0f, 0.0f, 1.0f};
    // Default to PICO Space Pro (swan) asymmetric optical FOV so even frame 1 has
    // exact stereo convergence; updated dynamically via VREvent_LensDistortionChanged.
    float left_fov_[4] = {-0.9162734f, 0.7417405f, 0.7523713f, -0.7523713f};
    float right_fov_[4] = {-0.7417405f, 0.9162734f, 0.7523713f, -0.7523713f};
    std::mutex mu_;
    vr::DriverPose_t pose_{};
    bool direct_mode_enabled_ = false;
    bool has_hmd_pose_ = false;
    bool streaming_active_ = false;
    int64_t last_hmd_ts_ns_ = 0;
    uint32_t present_log_count_ = 0;
    bool logged_nonzero_sync_ = false;
    uint32_t last_throttle_frames_ = 0;
    uint32_t last_predict_frames_ = 0;
    LinuxDirectModeVulkan direct_vk_;
    int64_t last_v2p_lead_us_ = -1;
    float last_battery_ = -1.0f;
};

