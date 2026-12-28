use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result};
use tracing::warn;

use super::config::{ensure_vr_perf_profile, home_dir, installed_driver_dir, openvr_paths_file};

/// Write/refresh OpenVR input profiles & SteamVR Dashboard bindings for both physical PICO
/// controllers and native PICO optical hand tracking (`pico_hand`).
pub fn ensure_driver_input_profiles() -> Result<()> {
    let _ = ensure_vr_perf_profile();
    let input_dir = installed_driver_dir().join("resources/input");
    fs::create_dir_all(&input_dir)?;
    fs::write(
        input_dir.join("pico_controller_profile.json"),
        PICO_CONTROLLER_PROFILE_JSON,
    )?;
    fs::write(
        input_dir.join("pico_controller_remapping.json"),
        PICO_CONTROLLER_REMAPPING_JSON,
    )?;
    fs::write(
        input_dir.join("vrcompositor_bindings_pico_controller.json"),
        PICO_CONTROLLER_VRCOMPOSITOR_BINDINGS_JSON,
    )?;
    fs::write(
        input_dir.join("legacy_bindings_pico_controller.json"),
        PICO_CONTROLLER_LEGACY_BINDINGS_JSON,
    )?;
    fs::write(
        input_dir.join("pico_hand_profile.json"),
        PICO_HAND_PROFILE_JSON,
    )?;
    fs::write(
        input_dir.join("vrcompositor_bindings_pico_hand.json"),
        PICO_HAND_VRCOMPOSITOR_BINDINGS_JSON,
    )?;
    fs::write(
        input_dir.join("pico_hand_remapping.json"),
        PICO_HAND_REMAPPING_JSON,
    )?;
    if let Err(e) = ensure_controller_render_models() {
        warn!("{}", crate::tr_fmt!("controller render models not set up (using the Steam Link ones): {e:#}", "未能配置手柄渲染模型，将使用 Steam Link 模型：{e:#}"));
    }
    Ok(())
}

/// The official PICO driver's `tip` (aim) component for its PICO 4S / 4 Ultra controller
/// models (`pico_4s_{left,right}controller.json`): origin and `rotate_xyz` in degrees. The Steam
/// Link models share the official geometry but aim ~12 degrees off in yaw.
const OFFICIAL_CONTROLLER_TIP: [(&str, [f64; 3], [f64; 3]); 2] = [
    ("left", [0.0, -0.022, 0.02], [-30.082, 3.8, 0.0]),
    ("right", [0.0, -0.025, 0.02], [-29.282, -4.0, 0.0]),
];

/// SteamVR's install directory (from `openvrpaths.vrpath`, else Steam's default library).
fn steamvr_runtime_dir() -> PathBuf {
    fs::read_to_string(openvr_paths_file())
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| {
            v.get("runtime")?
                .as_array()?
                .iter()
                .filter_map(|p| p.as_str().map(PathBuf::from))
                .find(|p| p.exists())
        })
        .unwrap_or_else(|| home_dir().join(".local/share/Steam/steamapps/common/SteamVR"))
}

/// `pico_linux_controller_{left,right}`: the Steam Link PICO 4 Ultra controller model (meshes
/// and textures symlinked from the local SteamVR install, nothing copied or shipped) with the
/// official driver's `tip` pose, so laser pointers and aim follow the official orientation.
pub fn ensure_controller_render_models() -> Result<()> {
    let src_root = steamvr_runtime_dir().join("drivers/vrlink/resources/rendermodels");
    let dst_root = installed_driver_dir().join("resources/rendermodels");
    for (side, origin, rotate) in OFFICIAL_CONTROLLER_TIP {
        let src = src_root.join(format!("pico_4_ultra_controller_{side}"));
        let src_json = src.join(format!("pico_4_ultra_controller_{side}.json"));
        let name = format!("pico_linux_controller_{side}");
        let dst = dst_root.join(&name);
        let raw = fs::read_to_string(&src_json)
            .with_context(|| format!("reading {}", src_json.display()))?;
        let mut model: serde_json::Value = serde_json::from_str(&raw)
            .with_context(|| format!("parsing {}", src_json.display()))?;
        let tip = model
            .pointer_mut("/components/tip")
            .and_then(|t| t.as_object_mut())
            .context("no tip component")?;
        tip.insert(
            "component_local".into(),
            serde_json::json!({ "origin": origin, "rotate_xyz": rotate }),
        );
        let _ = fs::remove_dir_all(&dst);
        fs::create_dir_all(&dst)?;
        for entry in fs::read_dir(&src)? {
            let path = entry?.path();
            if path == src_json {
                continue;
            }
            if let Some(file) = path.file_name() {
                std::os::unix::fs::symlink(&path, dst.join(file))?;
            }
        }
        fs::write(
            dst.join(format!("{name}.json")),
            serde_json::to_string_pretty(&model)?,
        )?;
    }
    Ok(())
}

pub(super) const PICO_CONTROLLER_PROFILE_JSON: &str = r#"{
  "jsonid": "input_profile",
  "controller_type": "pico_controller",
  "device_class": "TrackedDeviceClass_Controller",
  "resource_root": "pico_linux",
  "driver_name": "pico_linux",
  "legacy_binding": "{pico_linux}/input/legacy_bindings_pico_controller.json",
  "remapping": "{pico_linux}/input/pico_controller_remapping.json",
  "input_bindingui_mode": "controller_handed",
  "should_show_binding_errors": true,
  "input_bindingui_left": {
    "image": "{vrlink}/icons/pico4ultracontroller_left.svg"
  },
  "input_bindingui_right": {
    "image": "{vrlink}/icons/pico4ultracontroller_right.svg"
  },
  "input_source": {
    "/input/a": { "type": "button", "binding_image_point": [27, 35], "side": "right", "click": true, "touch": true, "order": 1 },
    "/input/b": { "type": "button", "binding_image_point": [20, 23], "side": "right", "click": true, "touch": true, "order": 2 },
    "/input/x": { "type": "button", "binding_image_point": [34, 33], "side": "left", "click": true, "touch": true, "order": 3 },
    "/input/y": { "type": "button", "binding_image_point": [25, 23], "side": "left", "click": true, "touch": true, "order": 4 },
    "/input/system": { "type": "button", "binding_image_point": [55, 33], "click": true, "touch": true, "order": 5 },
    "/input/trigger": { "type": "trigger", "binding_image_point": [37, 6], "value": true, "click": true, "touch": true, "order": 6 },
    "/input/grip": { "type": "trigger", "binding_image_point": [20, 53], "value": true, "click": true, "touch": true, "order": 7 },
    "/input/joystick": { "type": "joystick", "binding_image_point": [42, 18], "click": true, "touch": true, "order": 8 },
    "/input/thumbrest": { "type": "button", "binding_image_point": [35, 15], "touch": true, "order": 9 },
    "/input/skeleton/left": { "type": "skeleton", "binding_image_point": [25, 25], "skeleton": "/skeleton/hand/left", "side": "left", "order": 10 },
    "/input/skeleton/right": { "type": "skeleton", "binding_image_point": [25, 25], "skeleton": "/skeleton/hand/right", "side": "right", "order": 11 },
    "/pose/raw": { "type": "pose", "binding_image_point": [25, 25] },
    "/pose/base": { "type": "pose", "binding_image_point": [25, 25] },
    "/pose/handgrip": { "type": "pose", "binding_image_point": [25, 25] },
    "/pose/tip": { "type": "pose", "binding_image_point": [25, 25] },
    "/pose/openxr_aim": { "type": "pose", "binding_image_point": [25, 25] },
    "/output/haptic": { "type": "vibration", "binding_image_point": [25, 25] }
  },
  "default_bindings": [
    {
      "app_key": "openvr.component.vrcompositor",
      "binding_url": "vrcompositor_bindings_pico_controller.json"
    }
  ]
}
"#;

pub(super) const PICO_CONTROLLER_REMAPPING_JSON: &str = r#"{
  "to_controller_type": "pico_controller",
  "layouts": [
    {
      "priority": 100,
      "from_controller_type": "khr_generic_controller",
      "simulate_controller_type": false,
      "simulate_render_model": false,
      "simulate_HMD": false,
      "autoremappings": [
        { "from": "/user/hand/right/input/grip", "to": "/user/hand/right/input/grip" },
        { "from": "/user/hand/right/input/trigger", "to": "/user/hand/right/input/trigger" },
        { "from": "/user/hand/right/input/thumbstick", "to": "/user/hand/right/input/joystick" },
        { "from": "/user/hand/left/input/primary", "to": "/user/hand/left/input/x", "mirror": false },
        { "from": "/user/hand/left/input/secondary", "to": "/user/hand/left/input/y", "mirror": false },
        { "from": "/user/hand/right/input/primary", "to": "/user/hand/right/input/a", "mirror": false },
        { "from": "/user/hand/right/input/secondary", "to": "/user/hand/right/input/b", "mirror": false }
      ]
    },
    {
      "priority": 95,
      "from_controller_type": "oculus_touch",
      "simulate_controller_type": true,
      "simulate_render_model": true,
      "simulate_HMD": true,
      "autoremappings": [
        { "from": "/user/hand/right/input/grip", "to": "/user/hand/right/input/grip" },
        { "from": "/user/hand/right/input/trigger", "to": "/user/hand/right/input/trigger" },
        { "from": "/user/hand/right/input/joystick", "to": "/user/hand/right/input/joystick" },
        { "from": "/user/hand/right/input/thumbrest", "to": "/user/hand/right/input/thumbrest" },
        { "from": "/user/hand/left/input/x", "to": "/user/hand/left/input/x", "mirror": false },
        { "from": "/user/hand/left/input/y", "to": "/user/hand/left/input/y", "mirror": false },
        { "from": "/user/hand/right/input/a", "to": "/user/hand/right/input/a", "mirror": false },
        { "from": "/user/hand/right/input/b", "to": "/user/hand/right/input/b", "mirror": false }
      ]
    },
    {
      "priority": 90,
      "from_controller_type": "knuckles",
      "simulate_controller_type": true,
      "simulate_render_model": true,
      "simulate_HMD": true,
      "autoremappings": [
        {
          "from": "/user/hand/right/input/grip",
          "to": "/user/hand/right/input/grip",
          "parameters": {
            "click_activate_threshold": "0.7",
            "click_deactivate_threshold": "0.65",
            "touch_activate_threshold": "0.05",
            "touch_deactivate_threshold": "0.02"
          }
        },
        { "from": "/user/hand/right/input/thumbstick", "to": "/user/hand/right/input/joystick" },
        { "from": "/user/hand/right/input/pinch", "to": "/user/hand/right/input/trigger" },
        { "from": "/user/hand/left/input/a", "to": "/user/hand/left/input/x", "mirror": false },
        { "from": "/user/hand/left/input/b", "to": "/user/hand/left/input/y", "mirror": false }
      ]
    },
    {
      "priority": 70,
      "from_controller_type": "hand_interaction_ext",
      "simulate_controller_type": false,
      "simulate_render_model": false,
      "simulate_HMD": false,
      "autoremappings": [
        { "from": "/user/hand/right/input/grasp_ext", "to": "/user/hand/right/input/grip" },
        { "from": "/user/hand/right/input/pinch_ext", "to": "/user/hand/right/input/trigger" },
        { "from": "/user/hand/right/input/aim_activate_ext", "to": "/user/hand/right/input/trigger" }
      ]
    },
    {
      "priority": 20,
      "from_controller_type": "vive_controller",
      "simulate_controller_type": true,
      "simulate_render_model": true,
      "simulate_HMD": true,
      "autoremappings": [
        {
          "from": "/user/hand/right/input/grip",
          "to": "/user/hand/right/input/grip",
          "parameters": {
            "click_activate_threshold": "0.7",
            "click_deactivate_threshold": "0.65",
            "touch_activate_threshold": "0.05",
            "touch_deactivate_threshold": "0.02"
          }
        },
        { "from": "/user/hand/right/input/trackpad", "to": "/user/hand/right/input/joystick" },
        { "from": "/user/hand/right/input/application_menu", "to": "/user/hand/right/input/a", "mirror": false },
        { "from": "/user/hand/left/input/application_menu", "to": "/user/hand/left/input/x", "mirror": false }
      ]
    },
    {
      "priority": 10,
      "from_controller_type": "khr_simple_controller",
      "simulate_controller_type": false,
      "simulate_render_model": false,
      "simulate_HMD": false,
      "autoremappings": [
        { "from": "/user/hand/right/input/select", "to": "/user/hand/right/input/trigger" },
        { "from": "/user/hand/right/input/menu", "to": "/user/hand/right/input/a", "mirror": false },
        { "from": "/user/hand/left/input/menu", "to": "/user/hand/left/input/x", "mirror": false }
      ]
    }
  ]
}
"#;

pub(super) const PICO_CONTROLLER_VRCOMPOSITOR_BINDINGS_JSON: &str = r#"{
  "action_manifest_version": 0,
  "alias_info": {},
  "app_key": "openvr.component.vrcompositor",
  "bindings": {
    "/actions/dualanalog": {
      "sources": [
        { "inputs": { "click": { "output": "/actions/dualanalog/in/leftclick" } }, "mode": "button", "path": "/user/hand/left/input/trigger" },
        { "inputs": { "click": { "output": "/actions/dualanalog/in/leftclick" }, "position": { "output": "/actions/dualanalog/in/leftvalue" }, "touch": { "output": "/actions/dualanalog/in/lefttouch" } }, "mode": "joystick", "path": "/user/hand/left/input/joystick" },
        { "inputs": { "click": { "output": "/actions/dualanalog/in/modeswitch1" } }, "mode": "button", "path": "/user/hand/left/input/grip" },
        { "inputs": { "click": { "output": "/actions/dualanalog/in/rightclick" }, "position": { "output": "/actions/dualanalog/in/rightvalue" }, "touch": { "output": "/actions/dualanalog/in/righttouch" } }, "mode": "joystick", "path": "/user/hand/right/input/joystick" },
        { "inputs": { "click": { "output": "/actions/dualanalog/in/modeswitch2" } }, "mode": "button", "path": "/user/hand/right/input/grip" },
        { "inputs": { "click": { "output": "/actions/dualanalog/in/rightclick" } }, "mode": "button", "path": "/user/hand/right/input/trigger" }
      ]
    },
    "/actions/lasermouse": {
      "haptics": [
        { "output": "/actions/lasermouse/out/haptic", "path": "/user/hand/left/output/haptic" },
        { "output": "/actions/lasermouse/out/haptic", "path": "/user/hand/right/output/haptic" }
      ],
      "poses": [
        { "output": "/actions/lasermouse/in/Pointer", "path": "/user/hand/left/pose/tip" },
        { "output": "/actions/lasermouse/in/Pointer", "path": "/user/hand/right/pose/tip" }
      ],
      "sources": [
        { "inputs": { "click": { "output": "/actions/lasermouse/in/leftclick" } }, "mode": "button", "parameters": { "click_activate_threshold": "0.65", "click_deactivate_threshold": "0.6" }, "path": "/user/hand/left/input/trigger" },
        { "inputs": { "click": { "output": "/actions/lasermouse/in/LockMousePosition" } }, "mode": "button", "parameters": { "click_activate_threshold": "0.1", "click_deactivate_threshold": "0.05", "haptic_amplitude": "0" }, "path": "/user/hand/left/input/trigger" },
        { "inputs": { "click": { "output": "/actions/lasermouse/in/leftclick" } }, "mode": "button", "parameters": { "click_activate_threshold": "0.65", "click_deactivate_threshold": "0.6" }, "path": "/user/hand/right/input/trigger" },
        { "inputs": { "click": { "output": "/actions/lasermouse/in/LockMousePosition" } }, "mode": "button", "parameters": { "click_activate_threshold": "0.1", "click_deactivate_threshold": "0.05", "haptic_amplitude": "0" }, "path": "/user/hand/right/input/trigger" },
        { "inputs": { "click": { "output": "/actions/lasermouse/in/rightclick" } }, "mode": "button", "path": "/user/hand/left/input/x" },
        { "inputs": { "click": { "output": "/actions/lasermouse/in/home" } }, "mode": "button", "path": "/user/hand/left/input/y" },
        { "inputs": { "click": { "output": "/actions/lasermouse/in/rightclick" } }, "mode": "button", "path": "/user/hand/right/input/a" },
        { "inputs": { "click": { "output": "/actions/lasermouse/in/home" } }, "mode": "button", "path": "/user/hand/right/input/b" },
        { "inputs": { "position": { "output": "/actions/lasermouse/in/trackpadvalue" }, "touch": { "output": "/actions/lasermouse/in/trackpadtouch" } }, "mode": "joystick", "path": "/user/hand/left/input/joystick" }
      ]
    },
    "/actions/lasermouse_secondary": {
      "sources": [
        { "inputs": { "click": { "output": "/actions/lasermouse_secondary/in/switchlaserhand" } }, "mode": "button", "parameters": { "click_activate_threshold": "0.7", "click_deactivate_threshold": "0.65", "haptic_amplitude": "0" }, "path": "/user/hand/left/input/trigger" },
        { "inputs": { "click": { "output": "/actions/lasermouse_secondary/in/switchlaserhand" } }, "mode": "button", "parameters": { "click_activate_threshold": "0.7", "click_deactivate_threshold": "0.65", "haptic_amplitude": "0" }, "path": "/user/hand/right/input/trigger" }
      ]
    },
    "/actions/scroll_discrete": {
      "sources": [
        { "inputs": { "scroll": { "output": "/actions/scroll_discrete/in/scroll" } }, "mode": "scroll", "path": "/user/hand/left/input/joystick" },
        { "inputs": { "scroll": { "output": "/actions/scroll_discrete/in/scroll" } }, "mode": "scroll", "path": "/user/hand/right/input/joystick" }
      ]
    },
    "/actions/scroll_smooth": {
      "sources": [
        { "inputs": { "scroll": { "output": "/actions/scroll_smooth/in/scroll" } }, "mode": "scroll", "parameters": { "scroll_mode": "smooth" }, "path": "/user/hand/left/input/joystick" },
        { "inputs": { "scroll": { "output": "/actions/scroll_smooth/in/scroll" } }, "mode": "scroll", "parameters": { "scroll_mode": "smooth" }, "path": "/user/hand/right/input/joystick" }
      ]
    },
    "/actions/system": {
      "sources": [
        {
          "inputs": {
            "click": { "output": "/actions/system/in/ToggleDashboard" }
          },
          "mode": "button",
          "path": "/user/hand/left/input/system"
        },
        {
          "inputs": {
            "click": { "output": "/actions/system/in/ToggleDashboard" }
          },
          "mode": "button",
          "path": "/user/hand/right/input/system"
        }
      ]
    }
  },
  "category": "steamvr_input",
  "controller_type": "pico_controller",
  "description": "Default VR Dashboard bindings for PICO Connect Linux Controller",
  "name": "PICO Connect Linux Dashboard Bindings",
  "options": {},
  "simulated_actions": []
}
"#;

pub(super) const PICO_CONTROLLER_LEGACY_BINDINGS_JSON: &str = r#"{
  "bindings": {
    "/actions/legacy": {
      "haptics": [
        { "output": "/actions/legacy/out/left_haptic", "path": "/user/hand/left/output/haptic" },
        { "output": "/actions/legacy/out/right_haptic", "path": "/user/hand/right/output/haptic" }
      ],
      "poses": [
        { "output": "/actions/legacy/in/Left_Pose", "path": "/user/hand/left/pose/raw" },
        { "output": "/actions/legacy/in/Right_Pose", "path": "/user/hand/right/pose/raw" }
      ],
      "sources": [
        { "inputs": { "click": { "output": "/actions/legacy/in/left_axis1_press" }, "pull": { "output": "/actions/legacy/in/left_axis1_value" }, "touch": { "output": "/actions/legacy/in/left_axis1_touch" } }, "parameters": { "haptic_amplitude": "0" }, "mode": "trigger", "path": "/user/hand/left/input/trigger" },
        { "inputs": { "click": { "output": "/actions/legacy/in/left_axis0_press" }, "position": { "output": "/actions/legacy/in/left_axis0_value" }, "touch": { "output": "/actions/legacy/in/left_axis0_touch" } }, "mode": "joystick", "path": "/user/hand/left/input/joystick" },
        { "inputs": { "click": { "output": "/actions/legacy/in/left_axis2_press" }, "pull": { "output": "/actions/legacy/in/left_axis2_value1" }, "touch": { "output": "/actions/legacy/in/left_axis2_touch" } }, "parameters": { "haptic_amplitude": "0" }, "mode": "trigger", "path": "/user/hand/left/input/grip" },
        { "inputs": { "click": { "output": "/actions/legacy/in/left_grip_press" }, "touch": { "output": "/actions/legacy/in/left_grip_touch" } }, "parameters": { "haptic_amplitude": "0" }, "mode": "button", "path": "/user/hand/left/input/grip" },
        { "inputs": { "click": { "output": "/actions/legacy/in/left_a_press" }, "touch": { "output": "/actions/legacy/in/left_a_touch" } }, "mode": "button", "path": "/user/hand/left/input/x" },
        { "inputs": { "click": { "output": "/actions/legacy/in/left_applicationmenu_press" }, "touch": { "output": "/actions/legacy/in/left_applicationmenu_touch" } }, "mode": "button", "path": "/user/hand/left/input/y" },
        { "inputs": { "click": { "output": "/actions/legacy/in/right_axis1_press" }, "pull": { "output": "/actions/legacy/in/right_axis1_value" }, "touch": { "output": "/actions/legacy/in/right_axis1_touch" } }, "parameters": { "haptic_amplitude": "0" }, "mode": "trigger", "path": "/user/hand/right/input/trigger" },
        { "inputs": { "click": { "output": "/actions/legacy/in/right_axis0_press" }, "position": { "output": "/actions/legacy/in/right_axis0_value" }, "touch": { "output": "/actions/legacy/in/right_axis0_touch" } }, "mode": "joystick", "path": "/user/hand/right/input/joystick" },
        { "inputs": { "click": { "output": "/actions/legacy/in/right_axis2_press" }, "pull": { "output": "/actions/legacy/in/right_axis2_value1" }, "touch": { "output": "/actions/legacy/in/right_axis2_touch" } }, "parameters": { "haptic_amplitude": "0" }, "mode": "trigger", "path": "/user/hand/right/input/grip" },
        { "inputs": { "click": { "output": "/actions/legacy/in/right_grip_press" }, "touch": { "output": "/actions/legacy/in/right_grip_touch" } }, "parameters": { "haptic_amplitude": "0" }, "mode": "button", "path": "/user/hand/right/input/grip" },
        { "inputs": { "click": { "output": "/actions/legacy/in/right_a_press" }, "touch": { "output": "/actions/legacy/in/right_a_touch" } }, "mode": "button", "path": "/user/hand/right/input/a" },
        { "inputs": { "click": { "output": "/actions/legacy/in/right_applicationmenu_press" }, "touch": { "output": "/actions/legacy/in/right_applicationmenu_touch" } }, "mode": "button", "path": "/user/hand/right/input/b" }
      ]
    }
  },
  "controller_type": "pico_controller",
  "description": "Default mapping for PICO Connect Linux controllers into the legacy interface.",
  "name": "PICO Controller Legacy Bindings",
  "options": {
    "simulated_controller_type": "oculus_touch",
    "simulate_rendermodel": true
  }
}
"#;

pub(super) const PICO_HAND_PROFILE_JSON: &str = r#"{
  "jsonid": "input_profile",
  "controller_type": "pico_hand",
  "device_class": "TrackedDeviceClass_Controller",
  "resource_root": "pico_linux",
  "driver_name": "pico_linux",
  "hand_priority": -1,
  "legacy_binding": "{vrlink}/input/legacy_bindings_svl_hand_interaction_augmented.json",
  "remapping": "{pico_linux}/input/pico_hand_remapping.json",
  "input_bindingui_mode": "controller_handed",
  "should_show_binding_errors": true,
  "input_bindingui_left": {
    "image": "{vrlink}/icons/handtracking_left.svg"
  },
  "input_bindingui_right": {
    "image": "{vrlink}/icons/handtracking_right.svg"
  },
  "input_source": {
    "/input/trigger": { "type": "trigger", "binding_image_point": [15, 25], "value": true, "touch": true, "order": 0 },
    "/input/index_pinch": { "type": "trigger", "binding_image_point": [15, 25], "value": true, "click": true, "order": 1 },
    "/input/middle_pinch": { "type": "trigger", "binding_image_point": [35, 6], "value": true, "click": true, "order": 2 },
    "/input/ring_pinch": { "type": "trigger", "binding_image_point": [47, 8], "value": true, "click": true, "order": 3 },
    "/input/pinky_pinch": { "type": "trigger", "binding_image_point": [57, 15], "value": true, "click": true, "order": 4 },
    "/input/grip": { "type": "trigger", "binding_image_point": [45, 50], "value": true, "click": true, "order": 5 },
    "/input/index_point": { "type": "trigger", "binding_image_point": [25, 10], "touch": true, "order": 6 },
    "/input/system": { "type": "button", "binding_image_point": [72, 39], "click": true, "order": 7 },
    "/input/skeleton/left": { "type": "skeleton", "binding_image_point": [40, 50], "side": "left", "skeleton": "/skeleton/hand/left" },
    "/input/skeleton/right": { "type": "skeleton", "binding_image_point": [40, 50], "side": "right", "skeleton": "/skeleton/hand/right" },
    "/pose/raw": { "type": "pose", "binding_image_point": [14, 16] },
    "/pose/grip": { "type": "pose", "binding_image_point": [14, 16] },
    "/pose/tip": { "type": "pose", "binding_image_point": [14, 16] },
    "/output/haptic": { "type": "vibration", "binding_image_point": [5, 35] },
    "/pose/handgrip": { "type": "pose", "binding_image_point": [14, 16] }
  },
  "default_bindings": [
    {
      "app_key": "openvr.component.vrcompositor",
      "binding_url": "vrcompositor_bindings_pico_hand.json"
    },
    {
      "app_key": "steam.app.450390",
      "binding_url": "{vrlink}/input/steam_app_450390_bindings_svl_hand_interaction_augmented.json"
    }
  ]
}
"#;

pub(super) const PICO_HAND_VRCOMPOSITOR_BINDINGS_JSON: &str = r#"{
  "action_manifest_version": 0,
  "alias_info": {},
  "app_key": "openvr.component.vrcompositor",
  "bindings": {
    "/actions/system": {
      "sources": [
        {
          "inputs": { "click": { "output": "/actions/system/in/ToggleDashboard" } },
          "mode": "button",
          "path": "/user/hand/left/input/system"
        },
        {
          "inputs": { "click": { "output": "/actions/system/in/ToggleDashboard" } },
          "mode": "button",
          "path": "/user/hand/right/input/system"
        }
      ]
    },
    "/actions/dualanalog": {
      "sources": [
        {
          "inputs": { "click": { "output": "/actions/dualanalog/in/LeftClick" } },
          "mode": "button",
          "parameters": { "click_activate_threshold": "0.65", "click_deactivate_threshold": "0.50" },
          "path": "/user/hand/left/input/trigger"
        },
        {
          "inputs": { "click": { "output": "/actions/dualanalog/in/RightClick" } },
          "mode": "button",
          "parameters": { "click_activate_threshold": "0.65", "click_deactivate_threshold": "0.50" },
          "path": "/user/hand/right/input/trigger"
        }
      ]
    },
    "/actions/lasermouse": {
      "poses": [
        { "output": "/actions/lasermouse/in/Pointer", "path": "/user/hand/left/pose/tip" },
        { "output": "/actions/lasermouse/in/Pointer", "path": "/user/hand/right/pose/tip" }
      ],
      "sources": [
        {
          "inputs": { "click": { "output": "/actions/lasermouse/in/LeftClick" } },
          "mode": "button",
          "parameters": { "click_activate_threshold": "0.65", "click_deactivate_threshold": "0.50" },
          "path": "/user/hand/left/input/trigger"
        },
        {
          "inputs": { "click": { "output": "/actions/lasermouse/in/LeftClick" } },
          "mode": "button",
          "parameters": { "click_activate_threshold": "0.65", "click_deactivate_threshold": "0.50" },
          "path": "/user/hand/right/input/trigger"
        },
        {
          "inputs": { "click": { "output": "/actions/lasermouse/in/LeftClick" } },
          "mode": "button",
          "path": "/user/hand/left/input/index_pinch"
        },
        {
          "inputs": { "click": { "output": "/actions/lasermouse/in/LeftClick" } },
          "mode": "button",
          "path": "/user/hand/right/input/index_pinch"
        },
        {
          "inputs": { "click": { "output": "/actions/lasermouse/in/RightClick" } },
          "mode": "button",
          "path": "/user/hand/left/input/pinky_pinch"
        },
        {
          "inputs": { "click": { "output": "/actions/lasermouse/in/RightClick" } },
          "mode": "button",
          "path": "/user/hand/right/input/pinky_pinch"
        }
      ]
    },
    "/actions/lasermouse_secondary": {
      "sources": [
        {
          "inputs": { "click": { "output": "/actions/lasermouse_secondary/in/SwitchLaserHand" } },
          "mode": "button",
          "parameters": { "click_activate_threshold": "0.70", "click_deactivate_threshold": "0.55", "haptic_amplitude": "0" },
          "path": "/user/hand/left/input/trigger"
        },
        {
          "inputs": { "click": { "output": "/actions/lasermouse_secondary/in/SwitchLaserHand" } },
          "mode": "button",
          "parameters": { "click_activate_threshold": "0.70", "click_deactivate_threshold": "0.55", "haptic_amplitude": "0" },
          "path": "/user/hand/right/input/trigger"
        }
      ]
    }
  },
  "category": "steamvr_input",
  "controller_type": "pico_hand",
  "description": "Default VR Dashboard bindings for PICO Connect Linux Native Hand Tracking",
  "interaction_profile": "",
  "name": "PICO Native Hand Tracking Dashboard Bindings",
  "options": {},
  "simulated_actions": []
}
"#;

pub(super) const PICO_HAND_REMAPPING_JSON: &str = r#"{
  "to_controller_type": "pico_hand",
  "layouts": [
    {
      "priority": 95,
      "from_controller_type": "oculus_touch",
      "simulate_controller_type": true,
      "simulate_render_model": "full",
      "simulate_HMD": true,
      "autoremappings": [
        { "from": "/user/hand/right/input/trigger", "to": "/user/hand/right/input/trigger" },
        { "from": "/user/hand/right/input/grip", "to": "/user/hand/right/input/grip" },
        { "from": "/user/hand/right/input/a", "to": "/user/hand/right/input/middle_pinch", "mirror": false },
        { "from": "/user/hand/left/input/x", "to": "/user/hand/left/input/middle_pinch", "mirror": false },
        { "from": "/user/hand/right/input/b", "to": "/user/hand/right/input/pinky_pinch", "mirror": false },
        { "from": "/user/hand/left/input/y", "to": "/user/hand/left/input/pinky_pinch", "mirror": false }
      ]
    },
    {
      "priority": 90,
      "from_controller_type": "knuckles",
      "simulate_controller_type": true,
      "simulate_render_model": "full",
      "simulate_HMD": true,
      "autoremappings": [
        { "from": "/user/hand/right/input/trigger", "to": "/user/hand/right/input/trigger" },
        { "from": "/user/hand/right/input/grip", "to": "/user/hand/right/input/grip" },
        { "from": "/user/hand/right/input/a", "to": "/user/hand/right/input/middle_pinch", "mirror": false },
        { "from": "/user/hand/left/input/a", "to": "/user/hand/left/input/middle_pinch", "mirror": false },
        { "from": "/user/hand/right/input/b", "to": "/user/hand/right/input/pinky_pinch", "mirror": false },
        { "from": "/user/hand/left/input/b", "to": "/user/hand/left/input/pinky_pinch", "mirror": false }
      ]
    },
    {
      "priority": 80,
      "from_controller_type": "hand_interaction_ext",
      "simulate_controller_type": false,
      "simulate_render_model": false,
      "simulate_HMD": false,
      "autoremappings": [
        { "from": "/user/hand/right/input/pinch_ext", "to": "/user/hand/right/input/index_pinch" },
        { "from": "/user/hand/right/input/aim_activate_ext", "to": "/user/hand/right/input/index_point" },
        { "from": "/user/hand/right/input/grasp_ext", "to": "/user/hand/right/input/grip" }
      ]
    }
  ]
}
"#;
