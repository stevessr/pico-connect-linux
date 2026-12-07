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
    /// PICO 4 / PICO 4 Pro.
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
        } else if has("4 ultra") || has("a9210") || lower == "p4u" {
            Self::Pico4Ultra
        } else if has("neo3") || has("neo 3") {
            Self::PicoNeo3
        } else if has("neo2") || has("neo 2") {
            Self::PicoNeo2
        } else if has("pico 4") || has("a8150") || has("a8110") {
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
            Self::Pico4 => ControllerModel::Pico4,
            Self::PicoNeo3 => ControllerModel::Neo3,
            Self::PicoNeo2 => ControllerModel::Neo2,
            Self::Unknown => ControllerModel::from_device_name(device_name),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            HeadsetModel::from_device_name("PICO 4"),
            HeadsetModel::Pico4
        );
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
