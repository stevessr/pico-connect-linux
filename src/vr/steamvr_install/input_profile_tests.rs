use super::input_profiles::{
    PICO_CONTROLLER_LEGACY_BINDINGS_JSON, PICO_CONTROLLER_PROFILE_JSON,
    PICO_CONTROLLER_REMAPPING_JSON, PICO_CONTROLLER_VRCOMPOSITOR_BINDINGS_JSON,
    PICO_HAND_PROFILE_JSON, PICO_HAND_REMAPPING_JSON, PICO_HAND_VRCOMPOSITOR_BINDINGS_JSON,
};

#[test]
fn embedded_input_files_are_valid_json() {
    for (name, body) in [
        ("controller profile", PICO_CONTROLLER_PROFILE_JSON),
        ("controller remapping", PICO_CONTROLLER_REMAPPING_JSON),
        (
            "controller compositor bindings",
            PICO_CONTROLLER_VRCOMPOSITOR_BINDINGS_JSON,
        ),
        (
            "controller legacy bindings",
            PICO_CONTROLLER_LEGACY_BINDINGS_JSON,
        ),
        ("hand profile", PICO_HAND_PROFILE_JSON),
        (
            "hand compositor bindings",
            PICO_HAND_VRCOMPOSITOR_BINDINGS_JSON,
        ),
        ("hand remapping", PICO_HAND_REMAPPING_JSON),
    ] {
        assert!(
            serde_json::from_str::<serde_json::Value>(body).is_ok(),
            "{name}"
        );
    }
}

#[test]
fn every_input_source_has_a_binding_image_point() {
    // The SteamVR binding UI indexes `binding_image_point[0]` for every input source and
    // throws (blank page) when one is missing.
    for (name, body) in [
        ("controller", PICO_CONTROLLER_PROFILE_JSON),
        ("hand", PICO_HAND_PROFILE_JSON),
    ] {
        let profile: serde_json::Value = serde_json::from_str(body).unwrap();
        for (path, source) in profile["input_source"].as_object().unwrap() {
            let point = source["binding_image_point"].as_array();
            assert!(
                point.is_some_and(|p| p.len() == 2),
                "{name} {path} has no binding_image_point"
            );
        }
    }
}

#[test]
fn hand_system_button_opens_the_dashboard() {
    let profile: serde_json::Value = serde_json::from_str(PICO_HAND_PROFILE_JSON).unwrap();
    assert!(profile["input_source"]["/input/system"]["click"].as_bool() == Some(true));
    let bindings: serde_json::Value =
        serde_json::from_str(PICO_HAND_VRCOMPOSITOR_BINDINGS_JSON).unwrap();
    let sources = bindings["bindings"]["/actions/system"]["sources"]
        .as_array()
        .unwrap();
    assert!(sources.iter().any(|s| {
        s["path"] == "/user/hand/left/input/system"
            && s["inputs"]["click"]["output"] == "/actions/system/in/ToggleDashboard"
    }));
}

// A pinch drives the trigger straight to 1.0 and holds it there, so a "lock the mouse while
// the trigger is part-pressed" binding would keep the dashboard cursor frozen for the whole
// press and nothing could be dragged. The driver's click stabilisation does that job instead.
#[test]
fn hand_bindings_do_not_lock_the_laser_mouse() {
    assert!(!PICO_HAND_VRCOMPOSITOR_BINDINGS_JSON.contains("LockMousePosition"));
}
