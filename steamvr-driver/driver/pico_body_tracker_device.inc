// Included inside anonymous namespace in driver_pico_linux.cpp.
class PicoBodyTrackerDevice : public vr::ITrackedDeviceServerDriver {
public:
    PicoBodyTrackerDevice(size_t slot, const char* serial, const char* controller_type)
        : slot_(slot), serial_(serial), controller_type_(controller_type) {
        pose_ = MakePose(false, nullptr, nullptr, nullptr, nullptr);
    }

    vr::EVRInitError Activate(vr::TrackedDeviceIndex_t unObjectId) override {
        object_id_ = unObjectId;
        prop_container_ = vr::VRProperties()->TrackedDeviceToPropertyContainer(unObjectId);

        vr::VRProperties()->SetStringProperty(prop_container_, vr::Prop_SerialNumber_String, serial_);
        vr::VRProperties()->SetStringProperty(prop_container_, vr::Prop_ModelNumber_String, "PICO Motion Tracker");
        vr::VRProperties()->SetStringProperty(prop_container_, vr::Prop_ManufacturerName_String, "PICO");
        vr::VRProperties()->SetStringProperty(prop_container_, vr::Prop_ControllerType_String, controller_type_);
        vr::VRProperties()->SetStringProperty(prop_container_, vr::Prop_InputProfilePath_String,
                                              "{htc}/input/vive_tracker_profile.json");
        vr::VRProperties()->SetInt32Property(prop_container_, vr::Prop_ControllerRoleHint_Int32,
                                             vr::TrackedControllerRole_OptOut);
        vr::VRProperties()->SetInt32Property(prop_container_, vr::Prop_DeviceClass_Int32,
                                             vr::TrackedDeviceClass_GenericTracker);
        vr::VRProperties()->SetBoolProperty(prop_container_, vr::Prop_NeverTracked_Bool, false);
        vr::VRServerDriverHost()->TrackedDevicePoseUpdated(object_id_, pose_, sizeof(vr::DriverPose_t));
        return vr::VRInitError_None;
    }

    void Deactivate() override {
        object_id_ = vr::k_unTrackedDeviceIndexInvalid;
        dedup_.Reset();
    }
    void EnterStandby() override {}
    void* GetComponent(const char*) override { return nullptr; }
    void DebugRequest(const char*, char* pchResponseBuffer, uint32_t unResponseBufferSize) override {
        if (unResponseBufferSize > 0) pchResponseBuffer[0] = '\0';
    }
    vr::DriverPose_t GetPose() override {
        std::lock_guard<std::mutex> lk(mu_);
        return pose_;
    }

    void UpdateFromBridge(const BridgeBodyTrackerData& t) {
        if (object_id_ == vr::k_unTrackedDeviceIndexInvalid) return;
        const bool active = t.active != 0;
        if (!dedup_.ShouldEmit(active, t)) return;
        vr::DriverPose_t p = MakePose(active, t.pos, t.rot, t.lin_vel, t.ang_vel);
        if (!active) {
            p.deviceIsConnected = false;
            p.poseIsValid = false;
            p.result = vr::TrackingResult_Running_OutOfRange;
        }
        {
            std::lock_guard<std::mutex> lk(mu_);
            pose_ = p;
        }
        vr::VRServerDriverHost()->TrackedDevicePoseUpdated(object_id_, p, sizeof(vr::DriverPose_t));
    }

    size_t slot() const { return slot_; }

private:
    size_t slot_;
    const char* serial_;
    const char* controller_type_;
    pico_bridge::BodyTrackerDedup<BridgeBodyTrackerData> dedup_;
    uint32_t object_id_ = vr::k_unTrackedDeviceIndexInvalid;
    vr::PropertyContainerHandle_t prop_container_ = vr::k_ulInvalidPropertyContainer;
    std::mutex mu_;
    vr::DriverPose_t pose_{};
};

