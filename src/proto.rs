//! Generated protobuf definitions extracted from PICO Connect v20.6.7.8.

pub mod ps_service {
    include!(concat!(env!("OUT_DIR"), "/ps_service.rs"));
}

pub mod ps_rpc {
    include!(concat!(env!("OUT_DIR"), "/ps_rpc.rs"));

    pub mod pico_connect {
        include!(concat!(env!("OUT_DIR"), "/ps_rpc.pico_connect.rs"));
    }

    pub mod openxr_runtime {
        include!(concat!(env!("OUT_DIR"), "/ps_rpc.openxr_runtime.rs"));
    }

    pub mod pdc {
        include!(concat!(env!("OUT_DIR"), "/ps_rpc.pdc.rs"));
    }
}

/// Exact protobuf `Descriptor::name()` (short message name, NO package prefix) used in
/// `ps_rpc.EventMessage.event_type` on the wire — verified against official
/// `PICO Streaming Service.exe` (`SwitchPicoConnectExternal`) and live PICO Space Pro (`swan`).
pub mod event_types {
    // Channel 0 service events
    pub const ALLOCATE_SWITCH_CHANNEL: &str = "AllocateSwitchChannelEvent";
    pub const RELEASE_SWITCH_CHANNEL: &str = "ReleaseSwitchChannelEvent";

    // Switch type string for PICO Connect (`SwitchPicoConnectExternal::GetSwitchType()`)
    pub const SWITCH_TYPE_PICO_CONNECT: &str = "PICOConnect";
    // Switch type string for the headset's PDC switch device. Tracking-state events
    // (`ChangeFaceTrackingStateEvent`, `ChangeEyeTrackingStateEvent`,
    // `ChangeHandTrackingStateEvent`, `ChangeBodyTrackingStateEvent`) are handled by
    // `SwitchPDCDevice` and must arrive on this connection.
    pub const SWITCH_TYPE_PDC: &str = "PDC";

    // PICO Connect handshake & session control
    pub const INITIALIZE_PICO_CONNECT_INFO: &str = "InitializePICOConnectInfoEvent";
    pub const APPLY_CONNECT_PERMISSION_REQ: &str = "ApplyConnectPermissionRequest";
    pub const APPLY_CONNECT_PERMISSION_RESP: &str = "ApplyConnectPermissionResponse";
    pub const RESET_CONNECT_PERMISSION: &str = "ResetConnectPermissionEvent";
    pub const UPDATE_DEVICE_STATE: &str = "UpdateDeviceStateEvent";
    pub const UPDATE_EXTERNAL_DEVICE_LIST: &str = "UpdateExternalDeviceListEvent";
    pub const CONNECT_TO_EXTERNAL_DEVICE_REQ: &str = "ConnectToExternalDeviceRequest";
    pub const CONNECT_TO_EXTERNAL_DEVICE_RESP: &str = "ConnectToExternalDeviceResponse";
    pub const CANCEL_WIFI_CONNECT_CONFIRM_REQ: &str = "CancelWifiConnectConfirmRequest";
    pub const DISCONNECT_FROM_PEER_DEVICE_REQ: &str = "DisconnectFromPeerDeviceRequest";
    pub const DISCONNECT_FROM_PEER_DEVICE_RESP: &str = "DisconnectFromPeerDeviceResponse";
    pub const SET_STREAMING_SESSION_PARAM_REQ: &str = "SetStreamingSessionParamRequest";
    pub const SET_STREAMING_SESSION_PARAM_RESP: &str = "SetStreamingSessionParamResponse";
    pub const CHANGE_AUDIO_STREAM_PARAM: &str = "ChangeAudioStreamParamEvent";
    pub const CHANGE_CONFIG: &str = "ChangeConfigEvent";
    pub const DYNAMIC_COMMAND: &str = "DynamicCommandEvent";
    pub const DESKTOP_STREAMING_HMD: &str = "DesktopStreamingHmdEvent";
    pub const UPDATE_STREAMING_STATISTICS: &str = "UpdateStreamingStatisticsEvent";
    pub const UPDATE_DESKTOP_STREAMING_STATISTICS: &str = "UpdateDesktopStreamingStatisticsEvent";
    pub const UPDATE_PERFORMANCE_PANEL_STATE: &str = "UpdatePerformancePanelStateEvent";
    pub const UPDATE_PERFORMANCE_PANEL_DATA: &str = "UpdatePerformancePanelDataEvent";
    pub const CLIPBOARD_UPDATE: &str = "ClipboardUpdateEvent";
    pub const UPDATE_ACCOUNT_LOGIN_INFO: &str = "UpdateAccountLoginInfoEvent";
    pub const UPDATE_PICO_CONNECT_APP_INFO: &str = "UpdatePICOConnectAppInfoEvent";

    // Desktop streaming events
    pub const START_DISPLAY_DETECT_REQ: &str = "StartDisplayDetectRequest";
    pub const START_DISPLAY_DETECT_RESP: &str = "StartDisplayDetectResponse";
    pub const STOP_DISPLAY_DETECT_REQ: &str = "StopDisplayDetectRequest";
    pub const STOP_DISPLAY_DETECT_RESP: &str = "StopDisplayDetectResponse";
    pub const UPDATE_DISPLAY: &str = "UpdateDisplayEvent";
    pub const LAUNCH_DISPLAY_REQ: &str = "LaunchDisplayRequest";
    pub const LAUNCH_DISPLAY_RESP: &str = "LaunchDisplayResponse";
    pub const ADD_VIRTUAL_DISPLAY_REQ: &str = "AddVirtualDisplayRequest";
    pub const ADD_VIRTUAL_DISPLAY_RESP: &str = "AddVirtualDisplayResponse";
    pub const CLOSE_DISPLAY_REQ: &str = "CloseDisplayRequest";
    pub const CLOSE_DISPLAY_RESP: &str = "CloseDisplayResponse";
    pub const START_DISPLAY_STREAMING_REQ: &str = "StartDisplayStreamingRequest";
    pub const START_DISPLAY_STREAMING_RESP: &str = "StartDisplayStreamingResponse";
    pub const CHANGE_DISPLAY_STREAMING_PARAM_REQ: &str = "ChangeDisplayStreamingParamRequest";
    pub const CHANGE_DISPLAY_STREAMING_PARAM_RESP: &str = "ChangeDisplayStreamingParamResponse";
    pub const STOP_DISPLAY_STREAMING_REQ: &str = "StopDisplayStreamingRequest";
    pub const STOP_DISPLAY_STREAMING_RESP: &str = "StopDisplayStreamingResponse";
    pub const SET_DISPLAY_RESOLUTION_REQ: &str = "SetDisplayResolutionRequest";
    pub const SET_DISPLAY_RESOLUTION_RESP: &str = "SetDisplayResolutionResponse";
    pub const CHANGE_DISPLAY_WINDOW_LAYOUT: &str = "ChangeDisplayWindowLayoutEvent";
    pub const UPDATE_DISPLAY_LAYOUT: &str = "UpdateDisplayLayoutEvent";
    pub const UPDATE_MAIN_DISPLAY: &str = "UpdateMainDisplayEvent";
    pub const UPDATE_DISPLAY_CONNECTED_STATE: &str = "UpdateDisplayConnectedStateEvent";
    pub const CHANGE_AUDIO_PAUSE_STATE: &str = "ChangeAudioPauseStateEvent";
    pub const MOTION_EVENT: &str = "MotionEvent";
    pub const MULTI_MOTION_EVENT: &str = "MultiMotionEvent";
    pub const MULTIPLE_TOUCH_EVENT: &str = "MultipleTouchEvent";
    pub const INPUT_DEVICE_EVENT: &str = "InputDeviceEvent";
    pub const XR_SHELL_INPUT_BUTTON: &str = "XRShellInputButtonEvent";
    pub const TOGGLE_VIRTUAL_KEYBOARD: &str = "ToggleVirtualKeyboardEvent";
    pub const MOUSE_CURSOR_STYLE: &str = "MouseCursorStyleEvent";
    pub const SET_PRIVACY_MODE_REQ: &str = "SetPrivacyModeRequest";
    pub const SET_PRIVACY_MODE_RESP: &str = "SetPrivacyModeResponse";

    // PC-to-HMD reverse keyboard/mouse sharing (PCH / 鼠标跨屏联动)
    pub const PCH_ENABLE: &str = "PCHEnableEvent";
    pub const PCH_ACTIVE: &str = "PCHActiveEvent";
    pub const PCH_REQUEST: &str = "PCHRequestEvent";
    pub const PCH_WINDOW_MAP: &str = "PCHWindowMapEvent";

    // SteamVR / OpenXR VR streaming events
    pub const GET_STEAMVR_STATE_REQ: &str = "GetSteamVRStateRequest";
    pub const GET_STEAMVR_STATE_RESP: &str = "GetSteamVRStateResponse";
    pub const UPDATE_STEAMVR_STATE: &str = "UpdateSteamVRStateEvent";
    pub const OPERATE_GAME_ENV_CHECK: &str = "OperateGameEnvCheckEvent";
    pub const UPDATE_GAME_ENV_STATE: &str = "UpdateGameEnvStateEvent";
    pub const LAUNCH_STEAMVR_REQ: &str = "LaunchSteamVRRequest";
    pub const LAUNCH_STEAMVR_RESP: &str = "LaunchSteamVRResponse";
    pub const INITIALIZE_STEAMVR_DRIVER_REQ: &str = "InitializeSteamVRDriverRequest";
    pub const INITIALIZE_STEAMVR_DRIVER_RESP: &str = "InitializeSteamVRDriverResponse";
    pub const START_STEAMVR_DRIVER_REQ: &str = "StartSteamVRDriverRequest";
    pub const START_STEAMVR_DRIVER_RESP: &str = "StartSteamVRDriverResponse";
    pub const STOP_STEAMVR_DRIVER_REQ: &str = "StopSteamVRDriverRequest";
    pub const STOP_STEAMVR_DRIVER_RESP: &str = "StopSteamVRDriverResponse";
    pub const START_STEAMVR_STREAMING_REQ: &str = "StartSteamVRStreamingRequest";
    pub const START_STEAMVR_STREAMING_RESP: &str = "StartSteamVRStreamingResponse";
    pub const STOP_STEAMVR_STREAMING_REQ: &str = "StopSteamVRStreamingRequest";
    pub const STOP_STEAMVR_STREAMING_RESP: &str = "StopSteamVRStreamingResponse";
    pub const CHANGE_FRAME_RATE: &str = "ChangeFrameRateEvent";
    pub const CHANGE_HALF_FRAME_RATE_FLAG: &str = "ChangeHalfFrameRateFlagEvent";
    pub const CHANGE_HAND_INTERACTIVE_FLAG: &str = "ChangeHandInteractiveFlagEvent";
    pub const DEVICE_POSE_ADJUSTMENT: &str = "DevicePoseAdjustmentEvent";
    pub const MOTION_TRACKER_ADJUSTMENT: &str = "MotionTrackerAdjustmentEvent";
    pub const START_OPENXR_STREAMING: &str = "StartOpenXRStreaming";
    pub const STOP_OPENXR_STREAMING: &str = "StopOpenXRStreaming";

    // High-frequency VR tracking & haptics events (sent over EventStream channel)
    pub const DEVICE_POSE: &str = "DevicePoseEvent";
    pub const VIEW_LOCATIONS: &str = "ViewLocationsEvent";
    pub const CONTROLLER_BUTTON: &str = "ControllerButtonEvent";
    pub const CONTROLLER_STATE: &str = "ControllerStateEvent";
    pub const MOTION_TRACKER_CONNECTION_STATE: &str = "MotionTrackerConnectionStateChangedEvent";
    pub const LOCATE_MOTION_TRACKER_DATA: &str = "LocateMotionTrackerData";
    pub const REQUEST_MOTION_TRACKER_COMPLETE: &str = "RequestMotionTrackerCompleteEvent";
    pub const MOTION_TRACKER_INVENTORY: &str = "MotionConnectState";
    pub const MOTION_TRACKER_POWER_KEY: &str = "MotionTrackerPowerKeyEvent";
    pub const CONTROLLER_VIBRATION: &str = "ControllerVibrationEvent";
    pub const FOV_CHANGED: &str = "FovChangedEvent";
    pub const IPD_CHANGED: &str = "IpdChangedEvent";
    pub const UPDATE_LOCAL_SPACE_HEIGHT: &str = "UpdateLocalSpaceHeightEvent";
    pub const DEVICE_TRACKING_ORIGIN: &str = "DeviceTrackingOriginEvent";
    pub const DEVICE_BATTERY_VOLUMES: &str = "DeviceBatteryVolumesEvent";
    pub const HAND_TRACKING_DATA: &str = "HandJointLocationsEvent";
    pub const CHANGE_HAND_TRACKING_STATE: &str = "ChangeHandTrackingStateEvent";
    pub const EYE_TRACKING_DATA: &str = "EyeTrackingDataEvent";
    pub const CHANGE_EYE_TRACKING_STATE: &str = "ChangeEyeTrackingStateEvent";
    pub const FACIAL_SIMULATION_DATA: &str = "FacialSimulationDataEvent";
    pub const CHANGE_FACE_TRACKING_STATE: &str = "ChangeFaceTrackingStateEvent";
    pub const BODY_JOINT_LOCATIONS: &str = "BodyJointLocationsEvent";
    pub const CHANGE_BODY_TRACKING_STATE: &str = "ChangeBodyTrackingStateEvent";
    pub const UPDATE_BODY_TRACKER_STATE: &str = "UpdateBodyTrackerStateEvent";
    pub const UPDATE_BODY_TRACKING_STATE: &str = "UpdateBodyTrackingStateEvent";
    pub const START_BODY_TRACKING_CALIB_APP: &str = "StartBodyTrackingCalibAppEvent";
    pub const CHANGE_BODY_TRACKER_CONFIG: &str = "ChangeBodyTrackerConfigEvent";
    pub const SYNC_MANAGER_STATS: &str = "SyncManagerStatsEvent";
}

/// Controller button bitmask (`ps_common::ControllerButton::KeyStateBitmask`).
pub mod controller_buttons {
    pub const AX_CLICK: u32 = 1 << 0;
    pub const AX_TOUCH: u32 = 1 << 1;
    pub const BY_CLICK: u32 = 1 << 2;
    pub const BY_TOUCH: u32 = 1 << 3;
    // Swapped in the pdb: the headset and PICO's own SteamVR driver use bit 4 for the click.
    pub const ROCKER_CLICK: u32 = 1 << 4;
    pub const ROCKER_TOUCH: u32 = 1 << 5;
    pub const TRIGGER_CLICK: u32 = 1 << 6;
    pub const TRIGGER_TOUCH: u32 = 1 << 7;
    pub const HOME_CLICK: u32 = 1 << 8;
    pub const GRIP_CLICK: u32 = 1 << 9;
    pub const RESERVED_1: u32 = 1 << 10;
    pub const RESERVED_2: u32 = 1 << 11;
    pub const MENU_CLICK: u32 = 1 << 12;
    pub const THUMBREST_TOUCH: u32 = 1 << 13;
}

/// Helper to construct an `EventMessage` from any prost `Message`.
pub fn make_event_message<M: prost::Message>(event_type: &str, msg: &M) -> ps_rpc::EventMessage {
    ps_rpc::EventMessage {
        event_id: 0,
        event_type: event_type.as_bytes().to_vec(),
        contents: msg.encode_to_vec(),
    }
}

/// Helper for an OK `ps_rpc::Result`.
pub fn ok_result() -> Option<ps_rpc::Result> {
    Some(ps_rpc::Result {
        result_code: 0,
        description: "Success".to_string(),
    })
}

/// Helper for an error `ps_rpc::Result`.
pub fn err_result(code: i32, desc: impl Into<String>) -> Option<ps_rpc::Result> {
    Some(ps_rpc::Result {
        result_code: code,
        description: desc.into(),
    })
}
