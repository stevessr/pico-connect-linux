//! Which PICO headset is connected, from the device name it reports (`DeviceInfo.device_name`:
//! a codename such as "swan", a product code such as "A9210", or a product name).
//!
//! Per-headset behaviour (controller pose offsets, what SteamVR is told, future quirks) hangs
//! off [`HeadsetModel`] so that supporting another headset is one match arm.

use crate::vr::controller_offset::ControllerModel;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HeadsetModel {
    /// PICO Space Pro ("swan", product code B3110).
    PicoSpacePro,
    /// PICO 4 Ultra (product code A9210; "P4U").
    Pico4Ultra,
    /// PICO 4 Pro / PICO 4 Enterprise (eye and face tracking).
    Pico4Pro,
    /// PICO 4.
    Pico4,
    PicoNeo3,
    PicoNeo2,
    /// Not recognised: behave like the official PC driver does for unknown names.
    #[default]
    Unknown,
}

impl HeadsetModel {
    pub fn from_device_name(name: &str) -> Self {
        let lower = name.trim().to_ascii_lowercase();
        let has = |s: &str| lower.contains(s);
        // Product codes and codenames first: "B3110" contains a '3' that the official driver's
        // digit matching would take for a Neo 3.
        if has("swan") || has("b3110") || has("space pro") {
            Self::PicoSpacePro
        } else if has("4 ultra") || has("a9210") || has("sparrow") || lower == "p4u" {
            Self::Pico4Ultra
        } else if has("neo3") || has("neo 3") {
            Self::PicoNeo3
        } else if has("neo2") || has("neo 2") {
            Self::PicoNeo2
        } else if has("4 pro") || has("4 enterprise") || has("a8150") {
            Self::Pico4Pro
        } else if has("pico 4") || has("a8110") {
            Self::Pico4
        } else {
            Self::Unknown
        }
    }

    /// The name SteamVR shows and reports (`Prop_ModelNumber_String`).
    pub fn display_name(self) -> &'static str {
        match self {
            Self::PicoSpacePro => "PICO Space Pro",
            Self::Pico4Ultra => "PICO 4 Ultra",
            Self::Pico4Pro => "PICO 4 Pro",
            Self::Pico4 => "PICO 4",
            Self::PicoNeo3 => "PICO Neo 3",
            Self::PicoNeo2 => "PICO Neo 2",
            Self::Unknown => "PICO",
        }
    }

    /// Controller family for the official pose offsets. Unknown headsets use the official
    /// driver's own name matching.
    pub fn controller_model(self, device_name: &str) -> ControllerModel {
        match self {
            Self::PicoSpacePro | Self::Pico4Ultra => ControllerModel::Pico4S,
            Self::Pico4 | Self::Pico4Pro => ControllerModel::Pico4,
            Self::PicoNeo3 => ControllerModel::Neo3,
            Self::PicoNeo2 => ControllerModel::Neo2,
            Self::Unknown => ControllerModel::from_device_name(device_name),
        }
    }
}

/// Hardware features of one headset model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeadsetCaps {
    pub eye_tracking: bool,
    pub face_tracking: bool,
    pub av1: bool,
    /// DisplayPort input for DP-VR.
    pub dp_input: bool,
}

/// What can be used with one headset, from its hardware and the protocol it speaks. The
/// session switches the rest off and the GUI hides their settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Features {
    /// Mouse/keyboard sharing (PCH) and edge crossing.
    pub pch: bool,
    pub clipboard: bool,
    pub dpvr: bool,
    pub ten_bit: bool,
    /// Foveated (ET-AADT) streaming that follows the gaze.
    pub live_gaze: bool,
    pub eye_tracking: bool,
    pub face_tracking: bool,
    /// Camera-based full body tracking streamed to the PC (PICO Connect 20.x).
    pub body_tracking: bool,
    pub av1: bool,
}

impl Features {
    /// Everything: no headset connected yet, or one that is not restricted.
    pub const ALL: Self = Self {
        pch: true,
        clipboard: true,
        dpvr: true,
        ten_bit: true,
        live_gaze: true,
        eye_tracking: true,
        face_tracking: true,
        body_tracking: true,
        av1: true,
    };

    /// PICO Connect 10.6 carries no PCH, clipboard, DP-VR, 10-bit or live gaze (stevessr fork,
    /// `restrict_protocol_features`); the hardware limits the rest.
    pub fn of(model: HeadsetModel, protocol: PeerProtocol) -> Self {
        let caps = model.caps();
        let modern = protocol == PeerProtocol::Modern;
        Self {
            pch: modern,
            clipboard: modern,
            dpvr: modern && caps.dp_input,
            ten_bit: modern,
            live_gaze: modern && caps.eye_tracking,
            eye_tracking: caps.eye_tracking,
            face_tracking: caps.face_tracking,
            // The body skeleton event rides the PICO Connect 20.x VR event stream; headsets
            // whose firmware lacks it simply never send it (trackers stay inactive).
            body_tracking: modern,
            av1: caps.av1,
        }
    }
}

/// Which PICO Connect protocol a headset speaks.
///
/// The headset's own PICO Connect version (`PICOConnectAppInfo`) only arrives in
/// `ConnectToExternalDeviceRequest`, after it has already checked ours, so the protocol is
/// inferred from the model and from how the TCP connection was established.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PeerProtocol {
    /// PICO Connect 20.x (PICO Space Pro): `PRC1` reconnect hello, 60-byte video header,
    /// clock sync.
    #[default]
    Modern,
    /// PICO Connect 10.6.x (PICO 4, PICO 4 Ultra): no `PRC1`, 48-byte video header, no
    /// outbound clock sync, and it only accepts a host whose version starts with `10.6`.
    Connect10,
}

impl PeerProtocol {
    /// The default version we report in `PICOConnectAppInfo`.
    /// 10.6.x and 20.x compare the first two dot-separated components (`major.minor`) against
    /// their own version (`PSSDeviceContainer.Companion` in the headset app).
    pub fn app_version_name(self) -> &'static str {
        match self {
            Self::Modern => "20.6.7.8",
            Self::Connect10 => "10.6.7",
        }
    }

    /// Infer protocol family from Channel 0 `ServiceInfo.service_version` (sent before
    /// `ApplyConnectPermissionRequest`). Official 10.6.6 `libstreaming_server.so` embeds
    /// `2.2.4.4`; 20.x headsets embed `2.5.<minor>.<patch>` (`minor >= 6`).
    pub fn from_service_version(hmd_service_version: &str) -> Option<Self> {
        let s = hmd_service_version.trim();
        if s == "2.5.6.7" || s == "2.5.7.5" {
            return Some(Self::Modern);
        }
        if s == "2.2.4.4" {
            return Some(Self::Connect10);
        }
        let mut parts = s.split('.');
        let major = parts.next()?.parse::<u32>().ok()?;
        let sub = parts.next()?.parse::<u32>().ok()?;
        let minor = parts.next()?.parse::<u32>().ok()?;
        match (major, sub) {
            (2, 5) if minor >= 6 => Some(Self::Modern),
            (2, 2) => Some(Self::Connect10),
            _ => None,
        }
    }

    /// The `PICOConnectAppInfo.app_version_name` to advertise to a headset whose Channel 0
    /// `ServiceInfo.service_version` (sent in `ConnectPeerServiceReq`/`Resp` before
    /// `ApplyConnectPermissionRequest`) was observed.
    ///
    /// Official PICO Connect 20.x headsets embed `2.5.<minor>.<patch>` as their `service_version`
    /// (`2.5.6.7` for 20.6.7, `2.5.7.5` for 20.7.5). Matching `20.<minor>.<patch>.<build>` keeps
    /// both 20.6.x and 20.7.x (and future 20.x) headsets free of version-mismatch dialogs.
    pub fn app_version_name_for_service(self, hmd_service_version: Option<&str>) -> String {
        if self == Self::Modern
            && let Some(ver) = hmd_service_version
        {
            let mut parts = ver.trim().split('.');
            let major = parts.next().and_then(|s| s.parse::<u32>().ok());
            let sub = parts.next().and_then(|s| s.parse::<u32>().ok());
            let minor = parts.next().and_then(|s| s.parse::<u32>().ok());
            let patch = parts.next().and_then(|s| s.parse::<u32>().ok());
            if let (Some(2), Some(5), Some(minor), Some(patch)) = (major, sub, minor, patch)
                && minor >= 6
            {
                return match (minor, patch) {
                    (6, 7) => "20.6.7.8".to_string(),
                    (7, 5) => "20.7.5.1".to_string(),
                    _ => format!("20.{minor}.{patch}.1"),
                };
            }
        }
        self.app_version_name().to_string()
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Modern => "PICO Connect 20",
            Self::Connect10 => "PICO Connect 10.6",
        }
    }
}

/// The user's protocol choice. `Auto` picks per headset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtocolMode {
    #[default]
    Auto,
    Modern,
    Connect10,
}

impl ProtocolMode {
    /// Resolve the protocol for one headset. `prc1_rejected` is set when the headset dropped
    /// a connection that started with the `PRC1` hello, which only 20.x understands.
    pub fn resolve(self, model: HeadsetModel, prc1_rejected: bool) -> PeerProtocol {
        match self {
            Self::Modern => PeerProtocol::Modern,
            Self::Connect10 => PeerProtocol::Connect10,
            Self::Auto => model.protocol().unwrap_or(if prc1_rejected {
                PeerProtocol::Connect10
            } else {
                PeerProtocol::Modern
            }),
        }
    }
}

impl HeadsetModel {
    /// What this model can do (as the official client and the stevessr fork restrict it).
    /// Unknown headsets are assumed to be capable of everything but DP-VR.
    pub fn caps(self) -> HeadsetCaps {
        let (eye_tracking, face_tracking, av1, dp_input) = match self {
            Self::PicoSpacePro => (true, true, true, true),
            // DP-VR only once the headset is recognised as a PICO Space Pro.
            Self::Unknown => (true, true, true, false),
            // AV1 decode needs PICO 4 Ultra (`PICO4S_SERIES`) or newer.
            Self::Pico4Ultra => (false, false, true, false),
            Self::Pico4Pro => (true, true, false, false),
            Self::Pico4 | Self::PicoNeo3 | Self::PicoNeo2 => (false, false, false, false),
        };
        HeadsetCaps {
            eye_tracking,
            face_tracking,
            av1,
            dp_input,
        }
    }

    /// The protocol this model's PICO Connect speaks, where that is known: the PICO 4 was
    /// tested on 10.6.6 (upstream PR #9) and the PICO 4 Ultra on 10.6.6 (stevessr fork). The
    /// official 10.6 client also lists the PICO Neo 3.
    pub fn protocol(self) -> Option<PeerProtocol> {
        match self {
            Self::PicoSpacePro => Some(PeerProtocol::Modern),
            Self::Pico4 | Self::Pico4Pro | Self::Pico4Ultra | Self::PicoNeo3 => {
                Some(PeerProtocol::Connect10)
            }
            Self::PicoNeo2 | Self::Unknown => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_requires_the_modern_protocol() {
        for model in [
            HeadsetModel::Pico4,
            HeadsetModel::PicoSpacePro,
            HeadsetModel::Unknown,
        ] {
            assert!(!Features::of(model, PeerProtocol::Connect10).clipboard);
            assert!(Features::of(model, PeerProtocol::Modern).clipboard);
        }
    }

    #[test]
    fn older_headsets_lose_the_features_they_lack() {
        let caps = |n: &str| HeadsetModel::from_device_name(n).caps();
        assert!(!caps("PICO 4 Ultra").eye_tracking && caps("PICO 4 Ultra").av1);
        assert!(caps("PICO 4 Pro").face_tracking && !caps("PICO 4 Pro").av1);
        assert!(!caps("PICO 4").eye_tracking && !caps("PICO 4").av1);
        assert!(!HeadsetModel::Unknown.caps().dp_input);
        assert!(caps("swan").dp_input && !caps("PICO 4 Ultra").dp_input);
        assert!(caps("something new").eye_tracking);
    }

    #[test]
    fn connect10_and_missing_hardware_turn_features_off() {
        use PeerProtocol::*;
        let p4u = Features::of(HeadsetModel::Pico4Ultra, Connect10);
        assert!(!p4u.pch && !p4u.dpvr && !p4u.ten_bit && !p4u.eye_tracking && p4u.av1);
        let p4pro = Features::of(HeadsetModel::Pico4Pro, Connect10);
        assert!(p4pro.eye_tracking && !p4pro.live_gaze && !p4pro.av1);
        assert_eq!(
            Features::of(HeadsetModel::PicoSpacePro, Modern),
            Features::ALL
        );
        let all_but_dpvr = Features {
            dpvr: false,
            ..Features::ALL
        };
        assert_eq!(Features::of(HeadsetModel::Unknown, Modern), all_but_dpvr);
        assert!(!Features::of(HeadsetModel::Unknown, Connect10).pch);
    }

    #[test]
    fn protocol_follows_the_model_then_the_prc1_outcome() {
        use PeerProtocol::*;
        let auto = ProtocolMode::Auto;
        assert_eq!(
            auto.resolve(HeadsetModel::from_device_name("swan"), true),
            Modern
        );
        assert_eq!(
            auto.resolve(HeadsetModel::from_device_name("PICO 4"), false),
            Connect10
        );
        assert_eq!(
            auto.resolve(HeadsetModel::from_device_name("A9210"), false),
            Connect10
        );
        assert_eq!(auto.resolve(HeadsetModel::PicoNeo3, false), Connect10);
        assert_eq!(auto.resolve(HeadsetModel::Unknown, false), Modern);
        assert_eq!(auto.resolve(HeadsetModel::Unknown, true), Connect10);
        assert_eq!(
            ProtocolMode::Modern.resolve(HeadsetModel::Pico4, true),
            Modern
        );
        assert_eq!(
            ProtocolMode::Connect10.resolve(HeadsetModel::PicoSpacePro, false),
            Connect10
        );
        assert!(Connect10.app_version_name().starts_with("10.6."));
        assert!(Modern.app_version_name().starts_with("20.6."));
    }

    #[test]
    fn service_version_distinguishes_connect10_and_modern() {
        use PeerProtocol::*;
        assert_eq!(PeerProtocol::from_service_version("2.2.4.4"), Some(Connect10));
        assert_eq!(PeerProtocol::from_service_version(" 2.5.6.7 "), Some(Modern));
        assert_eq!(PeerProtocol::from_service_version("2.5.7.5"), Some(Modern));
        assert_eq!(PeerProtocol::from_service_version("2.5.5.0"), None);
        assert_eq!(PeerProtocol::from_service_version("2.3.0.0"), None);
        assert_eq!(PeerProtocol::from_service_version("invalid"), None);
    }

    #[test]
    fn modern_version_matches_hmd_service_version() {
        use PeerProtocol::*;
        assert_eq!(Modern.app_version_name_for_service(None), "20.6.7.8");
        assert_eq!(
            Modern.app_version_name_for_service(Some("2.5.7.5")),
            "20.7.5.1"
        );
        assert_eq!(
            Modern.app_version_name_for_service(Some("2.5.6.7")),
            "20.6.7.8"
        );
        assert_eq!(
            Modern.app_version_name_for_service(Some("2.5.8.2")),
            "20.8.2.1"
        );
        assert_eq!(
            Connect10.app_version_name_for_service(Some("2.5.7.5")),
            "10.6.7"
        );
    }

    #[test]
    fn recognises_headsets_by_codename_code_and_name() {
        assert_eq!(
            HeadsetModel::from_device_name("swan"),
            HeadsetModel::PicoSpacePro
        );
        assert_eq!(
            HeadsetModel::from_device_name("B3110"),
            HeadsetModel::PicoSpacePro
        );
        assert_eq!(
            HeadsetModel::from_device_name("PICO 4 Ultra"),
            HeadsetModel::Pico4Ultra
        );
        assert_eq!(
            HeadsetModel::from_device_name("A9210"),
            HeadsetModel::Pico4Ultra
        );
        assert_eq!(
            HeadsetModel::from_device_name("P4U"),
            HeadsetModel::Pico4Ultra
        );
        assert_eq!(
            HeadsetModel::from_device_name("Sparrow"),
            HeadsetModel::Pico4Ultra
        );
        assert_eq!(
            HeadsetModel::from_device_name("PICO 4"),
            HeadsetModel::Pico4
        );
        assert_eq!(
            HeadsetModel::from_device_name("PICO 4 Pro"),
            HeadsetModel::Pico4Pro
        );
        assert_eq!(
            HeadsetModel::from_device_name("A8150"),
            HeadsetModel::Pico4Pro
        );
        assert_eq!(HeadsetModel::from_device_name("A8110"), HeadsetModel::Pico4);
        assert_eq!(
            HeadsetModel::from_device_name("Pico Neo3 Link"),
            HeadsetModel::PicoNeo3
        );
        assert_eq!(
            HeadsetModel::from_device_name("something new"),
            HeadsetModel::Unknown
        );
    }

    #[test]
    fn space_pro_uses_the_4_ultra_controller_offsets() {
        // Not the Neo 3 ones its product code's '3' would pick in the official driver.
        assert_eq!(
            HeadsetModel::from_device_name("B3110").controller_model("B3110"),
            ControllerModel::Pico4S
        );
        assert_eq!(
            ControllerModel::from_device_name("B3110"),
            ControllerModel::Neo3
        );
    }
}
