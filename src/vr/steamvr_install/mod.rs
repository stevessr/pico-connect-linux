//! SteamVR OpenVR Driver & Vulkan Capture Layer installer/manager for Linux (NixOS-friendly).
//!
//! Manages:
//! - `~/.local/share/pico-connect-linux/driver/` (`driver.vrdrivermanifest`, `driver_pico_linux.so`,
//!   `resources/input/pico_controller_profile.json`, `resources/settings/default.vrsettings`)
//! - `~/.config/openvr/openvrpaths.vrpath` (`external_drivers` registration with automatic backup)
//! - `~/.local/share/vulkan/implicit_layer.d/VkLayer_pico_connect.json` (ALVR-style Vulkan capture layer)

mod config;
mod input_profiles;
mod lifecycle;

pub use config::{
    HandGestures, SteamVrStatus, driver_config_path, ensure_vr_perf_profile, find_built_so,
    hand_gestures_path, headset_model_path, inspect_steamvr_status, installed_driver_dir,
    installed_vk_layer_json, installed_vk_layer_so, openvr_paths_file, vr_perf_profile_path,
    write_driver_display_config, write_driver_full_config, write_hand_gestures,
    write_headset_model, write_stream_live_gaze, write_vr_perf_profile,
};
pub use input_profiles::{ensure_controller_render_models, ensure_driver_input_profiles};
pub use lifecycle::{
    DriverRefresh, ensure_driver_enabled_in_steamvr_settings, ensure_steamvr_driver_ready,
    install_and_register_steamvr, launch_or_restart_steamvr_for_driver, launch_steamvr,
    refresh_installed_driver, refresh_installed_driver_logged, steamvr_settings_file,
    unregister_steamvr, vrserver_has_pico_driver_loaded,
};

#[cfg(test)]
mod input_profile_tests;
#[cfg(test)]
mod tests;
