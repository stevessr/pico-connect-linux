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

mod vkms_tests {
    use super::VirtualDisplayManager;

    #[test]
    fn vkms_setup_script_connects_at_most_one_connector_and_chowns_status() {
        let script = VirtualDisplayManager::vkms_setup_script(5);
        assert!(script.contains("activated=0"));
        assert!(script.contains("st=2"));
        assert!(script.contains("st=1"));
        assert!(script.contains("activated=1"));
        assert!(script.contains(r#"chown "$PKEXEC_UID" "$DEV"/connectors/conn*/status"#));
        assert!(script.contains(r#"[ "$i" -le 4 ]"#));
    }

    #[test]
    fn next_disconnected_vkms_connector_picks_smallest_numeric_index_with_status_2() {
        let base = std::env::temp_dir().join(format!(
            "pico-vkms-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        for (name, val) in [("conn0", "1\n"), ("conn1", "1"), ("conn2", "2\n"), ("conn10", "2")] {
            let dir = base.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("status"), val).unwrap();
        }
        let picked = VirtualDisplayManager::next_disconnected_vkms_connector(&base);
        assert_eq!(picked, Some(base.join("conn2").join("status")));
        let _ = std::fs::remove_dir_all(&base);
    }
}
