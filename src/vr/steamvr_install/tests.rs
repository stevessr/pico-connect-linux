use std::fs;
use std::path::{Path, PathBuf};

use super::lifecycle::{
    disable_broken_home_app_in_settings_json, installed_driver_needs_update,
    legacy_steam_runtime_is_stubbed, unblock_driver_in_settings_json,
};

#[test]
fn unblock_driver_in_settings_json_clears_safe_mode_and_preserves_other_keys() {
    let mut root = serde_json::json!({
        "driver_pico_linux": {
            "blocked_by_safe_mode": true,
            "enable": false,
            "customSetting": 42
        },
        "steamvr": {
            "preferredRefreshRate": 90
        }
    });
    assert!(unblock_driver_in_settings_json(&mut root));
    assert_eq!(root["driver_pico_linux"]["blocked_by_safe_mode"], false);
    assert_eq!(root["driver_pico_linux"]["enable"], true);
    assert_eq!(root["driver_pico_linux"]["customSetting"], 42);
    assert_eq!(root["steamvr"]["preferredRefreshRate"], 90);
    // Idempotent once already unblocked/enabled
    assert!(!unblock_driver_in_settings_json(&mut root));
}

#[test]
fn disable_broken_home_app_sets_false_and_is_idempotent() {
    let mut root = serde_json::json!({
        "steamvr": {
            "enableHomeApp": true,
            "preferredRefreshRate": 90
        }
    });
    assert!(disable_broken_home_app_in_settings_json(&mut root));
    assert_eq!(root["steamvr"]["enableHomeApp"], false);
    assert_eq!(root["steamvr"]["preferredRefreshRate"], 90);
    assert!(!disable_broken_home_app_in_settings_json(&mut root));
}

#[test]
fn legacy_steam_runtime_is_stubbed_detects_symlink() {
    let base = std::env::temp_dir().join(format!(
        "pico-connect-stub-test-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&base);
    let rt_dir = base.join(".steam/bin/steam-runtime");
    fs::create_dir_all(&rt_dir).unwrap();
    let stub = base.join(".steam/bin/legacy-run-stub.sh");
    fs::write(&stub, "#!/bin/sh\n").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("../legacy-run-stub.sh", rt_dir.join("run.sh")).unwrap();

    assert!(legacy_steam_runtime_is_stubbed(&base));
    let _ = fs::remove_dir_all(&base);
    assert!(!legacy_steam_runtime_is_stubbed(&base));
}

/// Temp dir that cleans itself up; avoids adding a dependency on `tempfile`.
struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "pico-drv-{}-{}",
            tag,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
}

/// Build artifacts carry arbitrary mtimes (git checkout, archives, the Nix store). An
/// older build whose mtime happens to be later must NOT overwrite the installed driver.
#[test]
fn same_content_is_up_to_date_regardless_of_mtime() {
    let d = TempDir::new("same");
    let installed = d.path("installed.so");
    let built = d.path("built.so");
    write(&installed, b"driver-v2");
    write(&built, b"driver-v2");
    // Installed 1 day ago, "built" 1 day from now: identical bytes, so still up to date.
    let day = std::time::Duration::from_secs(86_400);
    set_mtime(&installed, std::time::SystemTime::now() - day).unwrap();
    set_mtime(&built, std::time::SystemTime::now() + day).unwrap();
    assert!(!installed_driver_needs_update(&installed, &built));
}

#[test]
fn different_content_needs_update_even_with_same_size_and_older_mtime() {
    let d = TempDir::new("diff");
    let installed = d.path("installed.so");
    let built = d.path("built.so");
    // Same length, different bytes: a timestamp check would call this "up to date".
    write(&installed, b"driver-v1");
    write(&built, b"driver-v2");
    assert!(installed_driver_needs_update(&installed, &built));
}

#[test]
fn missing_or_different_size_needs_update() {
    let d = TempDir::new("size");
    let installed = d.path("installed.so");
    let built = d.path("built.so");
    write(&built, b"12345678");
    assert!(installed_driver_needs_update(&installed, &built), "missing installed driver");
    write(&installed, b"1234");
    assert!(installed_driver_needs_update(&installed, &built), "different size");
}

#[test]
fn comparison_is_chunked_not_size_limited() {
    // Larger than one 64 KiB compare block, differing only in the last byte.
    let d = TempDir::new("big");
    let installed = d.path("installed.so");
    let built = d.path("built.so");
    let n = 200_000;
    let mut a = vec![7u8; n];
    let b = vec![7u8; n];
    write(&installed, &a);
    write(&built, &b);
    assert!(!installed_driver_needs_update(&installed, &built));
    a[n - 1] = 8;
    write(&installed, &a);
    assert!(installed_driver_needs_update(&installed, &built));
}

/// `File::set_times` needs no extra crate and works on every filesystem the tests use.
fn set_mtime(p: &Path, t: std::time::SystemTime) -> std::io::Result<()> {
    let f = fs::OpenOptions::new().write(true).open(p)?;
    f.set_times(fs::FileTimes::new().set_modified(t))
}
