use super::*;

mod tests {
    use super::*;

    #[test]
    fn managed_virtual_output_replaces_os_alias_without_hiding_other_outputs() {
        let physical = DisplayInfo { display_id: "1".into(), display_name: "Virtual-1".into(), origin_x: 2561.0, origin_y: -1067.0, display_type: DisplayType::KDisplayTypePhysical as i32, ..Default::default() };
        let other = DisplayInfo { display_id: "2".into(), display_name: "eDP-1".into(), ..Default::default() };
        let unmanaged = DisplayInfo { display_id: "3".into(), display_name: "Virtual-2".into(), ..Default::default() };
        let managed = DisplayInfo { display_id: "1003".into(), display_name: "Virtual-1".into(), display_type: DisplayType::KDisplayTypePicoVirtual as i32, ..Default::default() };
        let merged = merge_display_lists(vec![physical, other, unmanaged, managed.clone()], vec![managed]);
        assert_eq!(merged.len(), 3);
        let v = merged.iter().find(|d| d.display_id == "1003").unwrap();
        assert_eq!(v.display_type, DisplayType::KDisplayTypePicoVirtual as i32);
        assert_eq!((v.origin_x, v.origin_y), (2561.0, -1067.0));
        assert!(merged.iter().any(|d| d.display_name == "Virtual-2"));
        assert!(!merged.iter().any(|d| d.display_id == "1"));
        let canonical = v.clone();
        assert_eq!(merge_display_lists(merged.clone(), vec![canonical]), merged);
    }

    #[tokio::test]
    async fn virtual_display_limit_defaults_to_three_and_can_be_raised() {
        let mgr = VirtualDisplayManager::new();
        assert_eq!(mgr.max_displays(), 3);

        mgr.set_max_displays(5);
        assert_eq!(mgr.max_displays(), 5);

        let raised = VirtualDisplayManager::with_max_displays(8);
        assert_eq!(raised.max_displays(), 8);

        // Pre-fill 3 entries to verify create_virtual_display enforces the configured limit.
        {
            let mut inner = mgr.inner.lock().await;
            for i in 1..=5 {
                inner.insert(
                    format!("100{i}"),
                    ActiveVirtualDisplay {
                        display_id: format!("100{i}"),
                        pipewire_node_id: 0,
                        info: DisplayInfo::default(),
                        backend: None,
                    },
                );
            }
        }
        let err = mgr.create_virtual_display(1920, 1080, 60).await.unwrap_err();
        assert!(err.to_string().contains("5/5"));
    }

    #[tokio::test]
    async fn reconcile_niri_virtuals_adopts_enabled_and_prunes_disabled() {
        let mgr = VirtualDisplayManager::new();
        let detected = vec![
            DisplayInfo {
                display_id: "1".into(),
                display_name: "eDP-1".into(),
                display_type: DisplayType::KDisplayTypePhysical as i32,
                connected: true,
                current_resolution: Some(Resolution {
                    width: 2560.0,
                    height: 1600.0,
                    scale: 1.0,
                }),
                ..Default::default()
            },
            DisplayInfo {
                display_id: "2".into(),
                display_name: "Virtual-1".into(),
                display_type: DisplayType::KDisplayTypePhysical as i32,
                connected: true,
                origin_x: 2560.0,
                current_resolution: Some(Resolution {
                    width: 3440.0,
                    height: 1440.0,
                    scale: 1.0,
                }),
                ..Default::default()
            },
        ];
        mgr.reconcile_niri_virtuals(&detected, Some(&[("Virtual-1".into(), true)]))
            .await;
        assert_eq!(mgr.managed_output_names(), vec!["Virtual-1".to_string()]);
        let adopted = mgr.list_virtual_displays().await;
        assert_eq!(adopted.len(), 1);
        assert_eq!(adopted[0].0.display_name, "Virtual-1");
        assert_eq!(
            adopted[0].0.display_type,
            DisplayType::KDisplayTypePicoVirtual as i32
        );
        assert!(adopted[0].0.resolution_list.iter().any(|r| {
            (r.width - 3440.0).abs() < 1.0 && (r.height - 1440.0).abs() < 1.0
        }));

        // Query failure (None) must not prune managed outputs.
        mgr.reconcile_niri_virtuals(&detected[..1], None).await;
        assert_eq!(mgr.managed_output_names(), vec!["Virtual-1".to_string()]);

        // Confirming Virtual-1 is disabled removes it cleanly.
        mgr.reconcile_niri_virtuals(&detected[..1], Some(&[("Virtual-1".into(), false)]))
            .await;
        assert!(mgr.managed_output_names().is_empty());
        assert!(mgr.list_virtual_displays().await.is_empty());
    }
}

/// Validate before allocating a compositor resource, including encoder alignment.

#[test]
fn custom_virtual_mode_validation() {
    assert_eq!(validate_virtual_mode(1200,1920,90).unwrap(), (1200,1920,90));
    assert_eq!(validate_virtual_mode(2560,1600,165).unwrap(), (2560,1600,165));
    assert!(validate_virtual_mode(2560,1600,166).is_err());
    assert!(validate_virtual_mode(1201,1920,90).is_err());
    assert!(validate_virtual_mode(4098,1920,90).is_err());
    assert!(validate_virtual_mode(1920,1080,0).is_err());
}

/// The compositor's virtual outputs (name -> logical rect).

mod wayfire_monitor_tests {
    use super::*;

    #[tokio::test]
    async fn unreachable_wayfire_ipc_does_not_leave_a_virtual_display_on_reconnect() {
        let manager = VirtualDisplayManager::new();
        let display_id = "1001".to_string();
        let name = "HEADLESS-9";
        let info = DisplayInfo {
            display_id: display_id.clone(),
            display_name: name.into(),
            display_type: DisplayType::KDisplayTypePicoVirtual as i32,
            ..Default::default()
        };
        manager.inner.lock().await.insert(
            display_id.clone(),
            ActiveVirtualDisplay {
                display_id: display_id.clone(),
                pipewire_node_id: 0,
                info,
                backend: Some(ActiveVirtualBackend::WayfireMonitor {
                    output: wayfire::test_output(name),
                    proxy: None,
                    session: None,
                }),
            },
        );

        let discovered = manager
            .merge_detected_displays(vec![DisplayInfo {
                display_id: "2".into(),
                display_name: name.into(),
                ..Default::default()
            }])
            .await;
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].display_id, display_id);

        assert!(manager.close_virtual_display(&display_id).await);
        assert!(!manager.close_virtual_display(&display_id).await);
        assert!(manager.merge_detected_displays(Vec::new()).await.is_empty());
    }
}

#[test]
fn mode_matches_or_transposed_accepts_rotated_niri_outputs() {
    let normal = Resolution { width: 3840.0, height: 1600.0, scale: 1.0 };
    let rotated = Resolution { width: 1600.0, height: 3840.0, scale: 1.0 };
    let other = Resolution { width: 1920.0, height: 1080.0, scale: 1.0 };
    let invalid = Resolution { width: f32::NAN, height: 1600.0, scale: 1.0 };
    assert!(manager::mode_matches_or_transposed(&normal, 3840, 1600));
    assert!(manager::mode_matches_or_transposed(&rotated, 3840, 1600));
    assert!(!manager::mode_matches_or_transposed(&other, 3840, 1600));
    assert!(!manager::mode_matches_or_transposed(&invalid, 3840, 1600));
}

#[test]
fn rounded_refresh_hz_avoids_cvt_truncation_drift() {
    assert_eq!(manager::rounded_refresh_hz(89_950), 90);
    assert_eq!(manager::rounded_refresh_hz(88_974), 89);
    assert_eq!(manager::rounded_refresh_hz(59_960), 60);
    assert_eq!(manager::rounded_refresh_hz(119_998), 120);
    assert_eq!(manager::rounded_refresh_hz(0), 60);
}

mod vkms_tests {
    use super::manager::vkms;

    #[test]
    fn vkms_init_connect_first_activates_only_one_connector_and_teardown_cleans_up() {
        let base = tempfile::tempdir().unwrap();
        let vkms_root = base.path().join("vkms");
        let drm_dir = base.path().join("drm");
        std::fs::create_dir_all(&vkms_root).unwrap();
        std::fs::create_dir_all(&drm_dir).unwrap();

        vkms::init_vkms_device_at(&vkms_root, &drm_dir, 4, true, None, None).unwrap();
        let connectors = vkms_root.join("pico").join("connectors");
        assert_eq!(
            std::fs::read_to_string(connectors.join("conn0/status")).unwrap().trim(),
            "1"
        );
        for i in 1..4 {
            assert_eq!(
                std::fs::read_to_string(connectors.join(format!("conn{i}/status")))
                    .unwrap()
                    .trim(),
                "2"
            );
        }
        assert_eq!(
            std::fs::read_to_string(vkms_root.join("pico/enabled")).unwrap().trim(),
            "1"
        );

        assert_eq!(
            vkms::next_disconnected_connector(&connectors),
            Some((1, connectors.join("conn1/status")))
        );

        vkms::set_connector_status_at(&connectors, 1, true).unwrap();
        assert_eq!(
            std::fs::read_to_string(connectors.join("conn1/status")).unwrap().trim(),
            "1"
        );

        assert_eq!(vkms::disconnect_all_connectors_at(&connectors).unwrap(), 2);
        for i in 0..4 {
            assert_eq!(
                std::fs::read_to_string(connectors.join(format!("conn{i}/status")))
                    .unwrap()
                    .trim(),
                "2"
            );
        }

        vkms::teardown_vkms_at(&vkms_root).unwrap();
        assert_eq!(
            std::fs::read_to_string(vkms_root.join("pico/enabled")).unwrap().trim(),
            "0"
        );
        for i in 0..4 {
            assert!(
                std::fs::read_dir(vkms_root.join(format!("pico/planes/primary{i}/possible_crtcs")))
                    .unwrap()
                    .next()
                    .is_none()
            );
            assert!(
                std::fs::read_dir(vkms_root.join(format!("pico/planes/cursor{i}/possible_crtcs")))
                    .unwrap()
                    .next()
                    .is_none()
            );
            assert!(
                std::fs::read_dir(vkms_root.join(format!("pico/encoders/enc{i}/possible_crtcs")))
                    .unwrap()
                    .next()
                    .is_none()
            );
            assert!(
                std::fs::read_dir(
                    vkms_root.join(format!("pico/connectors/conn{i}/possible_encoders"))
                )
                .unwrap()
                .next()
                .is_none()
            );
        }
    }

    #[test]
    fn vkms_init_without_connect_first_leaves_all_disconnected() {
        let base = tempfile::tempdir().unwrap();
        let vkms_root = base.path().join("vkms");
        let drm_dir = base.path().join("drm");
        std::fs::create_dir_all(&vkms_root).unwrap();
        std::fs::create_dir_all(&drm_dir).unwrap();

        vkms::init_vkms_device_at(&vkms_root, &drm_dir, 3, false, None, None).unwrap();
        let connectors = vkms_root.join("pico").join("connectors");
        for i in 0..3 {
            assert_eq!(
                std::fs::read_to_string(connectors.join(format!("conn{i}/status")))
                    .unwrap()
                    .trim(),
                "2"
            );
        }
    }

    #[test]
    fn next_disconnected_connector_picks_smallest_numeric_index_with_status_2() {
        let base = tempfile::tempdir().unwrap();
        for (name, val) in [("conn0", "1\n"), ("conn1", "1"), ("conn2", "2\n"), ("conn10", "2")] {
            let dir = base.path().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("status"), val).unwrap();
        }
        let picked = vkms::next_disconnected_connector(base.path());
        assert_eq!(picked, Some((2, base.path().join("conn2/status"))));
    }

    #[test]
    fn virtual_edid_encodes_pico_visual_name_and_valid_checksum() {
        let edid = vkms::build_virtual_edid(1);
        assert_eq!(&edid[0..8], &[0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00]);
        assert_eq!(edid.iter().fold(0u8, |acc, &b| acc.wrapping_add(b)), 0);
        assert_eq!(&edid[90..95], &[0x00, 0x00, 0x00, 0xFC, 0x00]);
        assert_eq!(&edid[95..108], b"Pico Visual 1");
        assert_eq!(&edid[108..113], &[0x00, 0x00, 0x00, 0xFF, 0x00]);
        assert_eq!(&edid[113..118], b"PV-1\n");

        let edid12 = vkms::build_virtual_edid(12);
        assert_eq!(edid12.iter().fold(0u8, |acc, &b| acc.wrapping_add(b)), 0);
        assert_eq!(&edid12[95..108], b"PicoVisual 12");
    }

    #[test]
    fn apply_virtual_edids_writes_only_vkms_connectors() {
        let base = tempfile::tempdir().unwrap();
        let drm = base.path().join("drm");
        let debugfs = base.path().join("debugfs");
        let card2 = drm.join("card2");
        let card0 = drm.join("card0");
        std::fs::create_dir_all(&card2).unwrap();
        std::fs::create_dir_all(&card0).unwrap();
        std::fs::create_dir_all(drm.join("card2-Virtual-1")).unwrap();
        std::fs::create_dir_all(drm.join("card0-Virtual-1")).unwrap();
        std::os::unix::fs::symlink("/sys/devices/faux/pico", card2.join("device")).unwrap();
        std::os::unix::fs::symlink("/sys/devices/pci0000:00/0000:00:02.0", card0.join("device")).unwrap();
        let vkms_override = debugfs.join("2/Virtual-1/edid_override");
        let other_override = debugfs.join("0/Virtual-1/edid_override");
        std::fs::create_dir_all(vkms_override.parent().unwrap()).unwrap();
        std::fs::create_dir_all(other_override.parent().unwrap()).unwrap();
        std::fs::write(&vkms_override, b"").unwrap();
        std::fs::write(&other_override, b"untouched").unwrap();

        assert_eq!(vkms::apply_virtual_edids_at(&drm, &debugfs), 1);
        assert_eq!(std::fs::read(&vkms_override).unwrap(), vkms::build_virtual_edid(1));
        assert_eq!(std::fs::read(&other_override).unwrap(), b"untouched");
    }
}
