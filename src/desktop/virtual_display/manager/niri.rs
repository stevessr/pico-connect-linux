use super::super::*;

impl VirtualDisplayManager {
    pub fn vkms_init(
        connector_count: usize,
        connect_first: bool,
        owner_uid: Option<u32>,
        group_name: Option<&str>,
        if_supported: bool,
    ) -> Result<()> {
        super::vkms::vkms_init(
            connector_count,
            connect_first,
            owner_uid,
            group_name,
            if_supported,
        )
    }

    pub fn vkms_set_connector(
        idx: usize,
        connected: bool,
        owner_uid: Option<u32>,
    ) -> Result<()> {
        super::vkms::vkms_set_connector(idx, connected, owner_uid)
    }

    pub fn vkms_disconnect_all() -> Result<usize> {
        super::vkms::vkms_disconnect_all()
    }

    pub fn vkms_teardown() -> Result<()> {
        super::vkms::vkms_teardown()
    }

    fn wait_for_virtual_output(exclude: &[String], before_virtuals: &[String]) -> Option<String> {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Some(chosen) = crate::desktop::niri::find_available_virtual_output(exclude) {
                // Niri may auto-enable newly connected Virtual-* outputs; disable any
                // extra ones that were not requested so they stay idle until needed.
                for (vname, is_enabled) in crate::desktop::niri::list_virtual_outputs() {
                    if is_enabled
                        && vname != chosen
                        && !before_virtuals.contains(&vname)
                        && !exclude.contains(&vname)
                    {
                        let _ = crate::desktop::niri::set_virtual_output_enabled(
                            &vname, false, 0, 0, 0, None,
                        );
                    }
                }
                return Some(chosen);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }

    fn ensure_niri_virtual_output_blocking(
        exclude: &[String],
        connector_count: usize,
    ) -> Result<String> {
        if let Some(name) = crate::desktop::niri::find_available_virtual_output(exclude) {
            return Ok(name);
        }
        let before_virtuals: Vec<String> = crate::desktop::niri::list_virtual_outputs()
            .into_iter()
            .map(|(n, _)| n)
            .collect();

        let count = connector_count.max(super::vkms::DEFAULT_VKMS_CONNECTORS).clamp(1, 31);
        let euid = unsafe { libc::geteuid() };
        let need_vkms_setup = !std::path::Path::new(super::vkms::VKMS_MODULE_DIR).exists()
            || !std::path::Path::new(super::vkms::VKMS_PICO_DIR).exists();
        if need_vkms_setup {
            let res = if euid == 0 {
                super::vkms::vkms_init(count, true, None, None, false)
            } else {
                super::vkms::run_privileged_cli(&[
                    "virtual-display".into(),
                    "vkms-init".into(),
                    "--connectors".into(),
                    count.to_string(),
                    "--connect-first".into(),
                    "--uid".into(),
                    euid.to_string(),
                ])
            };
            res?;
            if let Some(chosen) = Self::wait_for_virtual_output(exclude, &before_virtuals) {
                return Ok(chosen);
            }
        } else if std::path::Path::new(super::vkms::VKMS_CONNECTORS_DIR).exists()
            && let Some((idx, status_path)) =
                super::vkms::next_disconnected_connector(std::path::Path::new(
                    super::vkms::VKMS_CONNECTORS_DIR,
                ))
        {
            if std::fs::write(&status_path, "1\n").is_err() {
                if euid == 0 {
                    super::vkms::vkms_set_connector(idx, true, None)?;
                } else {
                    super::vkms::run_privileged_cli(&[
                        "virtual-display".into(),
                        "vkms-set".into(),
                        idx.to_string(),
                        "on".into(),
                        "--uid".into(),
                        euid.to_string(),
                    ])?;
                }
            }
            if let Some(chosen) = Self::wait_for_virtual_output(exclude, &before_virtuals) {
                return Ok(chosen);
            }
        }
        crate::desktop::niri::find_available_virtual_output(exclude).ok_or_else(|| {
            anyhow::anyhow!(
                "no Virtual-* output available in niri; load `vkms` and ensure /sys/kernel/config/vkms is available so niri can provide multiple virtual displays"
            )
        })
    }

    async fn enable_niri_virtual_output_right(
        output_name: &str,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<f32> {
        let out_for_pos = output_name.to_string();
        let existing = tokio::task::spawn_blocking(detect_displays)
            .await
            .unwrap_or_default();
        let origin_x = existing
            .iter()
            .filter(|d| d.display_name != out_for_pos)
            .filter_map(|d| {
                d.current_resolution
                    .as_ref()
                    .map(|r| d.origin_x + r.width)
            })
            .fold(0.0_f32, f32::max);

        let out_c = output_name.to_string();
        tokio::task::spawn_blocking(move || {
            let logical_right = crate::desktop::niri::Layout::query()
                .map(|l| {
                    l.rects()
                        .into_iter()
                        .filter(|(n, _)| n != &out_c)
                        .map(|(_, r)| r.x + r.width)
                        .max()
                        .unwrap_or(0)
                })
                .unwrap_or(0);
            crate::desktop::niri::set_virtual_output_enabled(
                &out_c,
                true,
                width,
                height,
                fps,
                Some((logical_right, 0)),
            )
        })
        .await
        .context("niri Virtual output task panicked")??;
        Ok(origin_x)
    }

    /// Create and enable a niri `Virtual-*` display from CLI without tying its lifetime to a session.
    pub async fn create_niri_virtual_display_standalone(
        width: u32,
        height: u32,
        fps: u32,
        max_displays: usize,
    ) -> Result<DisplayInfo> {
        anyhow::ensure!(
            crate::desktop::niri::active(),
            "CLI virtual display creation is only supported under niri"
        );
        let max = max_displays.clamp(1, 31);
        let virtuals = tokio::task::spawn_blocking(crate::desktop::niri::list_virtual_outputs)
            .await
            .context("listing niri virtual outputs panicked")?;
        let active_virtuals: Vec<String> = virtuals
            .into_iter()
            .filter_map(|(name, enabled)| enabled.then_some(name))
            .collect();
        anyhow::ensure!(
            active_virtuals.len() < max,
            "virtual display limit reached ({}/{}); raise with --max-virtual-displays",
            active_virtuals.len(),
            max
        );

        let output_name = tokio::task::spawn_blocking(move || {
            Self::ensure_niri_virtual_output_blocking(&active_virtuals, max.max(5))
        })
        .await
        .context("niri Virtual output lookup panicked")??;

        let origin_x =
            Self::enable_niri_virtual_output_right(&output_name, width, height, fps).await?;

        Ok(DisplayInfo {
            display_id: output_name.clone(),
            display_type: DisplayType::KDisplayTypePicoVirtual as i32,
            display_name: output_name,
            refresh_rate_khz: fps.max(60) as i32 * 1000,
            main_display: false,
            connected: true,
            capturable: Some(true),
            origin_x,
            origin_y: 0.0,
            current_resolution: Some(Resolution {
                width: width as f32,
                height: height as f32,
                scale: 1.0,
            }),
            resolution_list: crate::desktop::display::standard_resolutions(width as f32, height as f32),
            rotation_clockwise_degree: 0,
        })
    }

    /// List all niri `Virtual-*` outputs and their active geometry if enabled.
    pub fn list_niri_virtual_displays()
    -> Result<Vec<(String, Option<(u32, u32, i32, i32, i32)>)>> {
        anyhow::ensure!(
            crate::desktop::niri::active(),
            "CLI virtual display listing is only supported under niri"
        );
        crate::desktop::niri::virtual_output_summaries()
    }

    /// Disable a specific niri `Virtual-*` output, or all enabled `Virtual-*` outputs when `target` is `None`/empty.
    pub fn disable_niri_virtual_displays(target: Option<&str>) -> Result<Vec<String>> {
        anyhow::ensure!(
            crate::desktop::niri::active(),
            "CLI virtual display disable is only supported under niri"
        );
        let virtuals = crate::desktop::niri::list_virtual_outputs();
        let requested = target.map(str::trim).filter(|s| !s.is_empty());
        let to_disable: Vec<String> = match requested {
            None => virtuals
                .into_iter()
                .filter_map(|(name, enabled)| enabled.then_some(name))
                .collect(),
            Some(spec) => {
                let normalized = if spec.chars().all(|c| c.is_ascii_digit()) {
                    format!("Virtual-{spec}")
                } else {
                    spec.to_string()
                };
                let found = virtuals
                    .into_iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case(&normalized))
                    .map(|(name, _)| name)
                    .ok_or_else(|| anyhow::anyhow!("unknown niri virtual output: {spec}"))?;
                vec![found]
            }
        };

        for name in &to_disable {
            crate::desktop::niri::set_virtual_output_enabled(name, false, 0, 0, 0, None)?;
        }
        Ok(to_disable)
    }

    /// Delete a specific niri `Virtual-*` output (disconnecting its VKMS ConfigFS connector),
    /// or disconnect all virtual displays when `target` is `None`/empty.
    ///
    /// By default this leaves `/sys/kernel/config/vkms/pico` alive to avoid DRM hot-remove
    /// crashes in compositors such as niri; pass `unload = true` to tear down ConfigFS and
    /// unload the `vkms` kernel module.
    pub fn delete_niri_virtual_displays(target: Option<&str>, unload: bool) -> Result<Vec<String>> {
        anyhow::ensure!(
            crate::desktop::niri::active(),
            "CLI virtual display deletion is only supported under niri"
        );
        let virtuals = crate::desktop::niri::list_virtual_outputs();
        let requested = target.map(str::trim).filter(|s| !s.is_empty());

        let targets_to_delete: Vec<String> = match requested {
            None => virtuals.iter().map(|(name, _)| name.clone()).collect(),
            Some(spec) => {
                let normalized = if spec.chars().all(|c| c.is_ascii_digit()) {
                    format!("Virtual-{spec}")
                } else {
                    spec.to_string()
                };
                let found = virtuals
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case(&normalized))
                    .map(|(name, _)| name.clone())
                    .ok_or_else(|| anyhow::anyhow!("unknown niri virtual output: {spec}"))?;
                vec![found]
            }
        };

        for (name, enabled) in &virtuals {
            if *enabled && targets_to_delete.contains(name) {
                let _ = crate::desktop::niri::set_virtual_output_enabled(name, false, 0, 0, 0, None);
            }
        }

        let euid = unsafe { libc::geteuid() };

        if requested.is_none() {
            if unload {
                let has_configfs = std::path::Path::new(super::vkms::VKMS_PICO_DIR).exists();
                let has_vkms = std::path::Path::new(super::vkms::VKMS_MODULE_DIR).exists();
                if has_configfs || has_vkms {
                    if euid == 0 {
                        super::vkms::vkms_teardown()?;
                    } else {
                        super::vkms::run_privileged_cli(&[
                            "virtual-display".into(),
                            "vkms-teardown".into(),
                        ])?;
                    }
                }
            } else if std::path::Path::new(super::vkms::VKMS_CONNECTORS_DIR).exists()
                && super::vkms::vkms_disconnect_all().is_err()
                && euid != 0
            {
                super::vkms::run_privileged_cli(&[
                    "virtual-display".into(),
                    "vkms-disconnect-all".into(),
                ])?;
            }
            return Ok(targets_to_delete);
        }

        let target_name = &targets_to_delete[0];
        let mut conn_idx: Option<usize> = None;
        if let Ok(entries) = std::fs::read_dir("/sys/class/drm") {
            let mut pico_card: Option<String> = None;
            for entry in entries.flatten() {
                let fname = entry.file_name().to_string_lossy().to_string();
                if fname.ends_with(&format!("-{target_name}"))
                    && let Ok(link) = std::fs::read_link(entry.path())
                    && link.to_string_lossy().contains("/faux/pico/")
                {
                    pico_card = fname.split('-').next().map(str::to_string);
                    break;
                }
            }
            if let Some(card) = pico_card {
                let prefix = format!("{card}-Virtual-");
                let mut nums: Vec<u32> = std::fs::read_dir("/sys/class/drm")
                    .ok()
                    .into_iter()
                    .flatten()
                    .flatten()
                    .filter_map(|e| {
                        let s = e.file_name().to_string_lossy().to_string();
                        s.strip_prefix(&prefix)?.parse::<u32>().ok()
                    })
                    .collect();
                nums.sort_unstable();
                if let Some(target_num) = target_name
                    .strip_prefix("Virtual-")
                    .and_then(|s| s.parse::<u32>().ok())
                {
                    conn_idx = nums.iter().position(|&n| n == target_num);
                }
            }
        }

        if let Some(idx) = conn_idx {
            let conn_status = std::path::Path::new(super::vkms::VKMS_CONNECTORS_DIR)
                .join(format!("conn{idx}"))
                .join("status");
            if conn_status.exists() {
                if std::fs::write(&conn_status, "2\n").is_err() {
                    if euid == 0 {
                        super::vkms::vkms_set_connector(idx, false, None)?;
                    } else {
                        super::vkms::run_privileged_cli(&[
                            "virtual-display".into(),
                            "vkms-set".into(),
                            idx.to_string(),
                            "off".into(),
                        ])?;
                    }
                }
                return Ok(targets_to_delete);
            }
        }

        anyhow::bail!(
            "{target_name} belongs to the default vkms device and cannot be removed individually; use `virtual-display disable {target_name}` or `virtual-display delete --unload` to remove all"
        );
    }

    pub(super) async fn create_niri_virtual_display(
        &self,
        display_id: &str,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<(DisplayInfo, Option<u32>)> {
        let _create_guard = self.niri_create_lock.lock().await;
        let managed_outputs: Vec<String> = self
            .targets
            .read()
            .map(|t| t.values().map(|v| v.output_name.clone()).collect())
            .unwrap_or_default();

        let connector_count = self.max_displays().max(5);
        let managed_for_lookup = managed_outputs.clone();
        let output_name = tokio::task::spawn_blocking(move || {
            Self::ensure_niri_virtual_output_blocking(&managed_for_lookup, connector_count)
        })
        .await
        .context("niri Virtual output lookup panicked")??;

        let origin_x =
            Self::enable_niri_virtual_output_right(&output_name, width, height, fps).await?;

        let probe_name = output_name.clone();
        let actual = tokio::task::spawn_blocking(move || {
            for attempt in 0..5 {
                if let Ok(layout) = crate::desktop::niri::Layout::query()
                    && let Some(d) = layout
                        .displays()
                        .into_iter()
                        .find(|d| d.display_name == probe_name)
                    && d.current_resolution
                        .as_ref()
                        .is_some_and(|r| r.width as u32 == width && r.height as u32 == height)
                    && (attempt == 4 || (d.refresh_rate_khz - fps as i32 * 1000).abs() <= 1500)
                {
                    return Some(d);
                }
                if attempt < 4 {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            None
        })
        .await
        .ok()
        .flatten();

        let (origin_x, origin_y, current_resolution, refresh_rate_khz) = match actual {
            Some(d) => (
                d.origin_x,
                d.origin_y,
                d.current_resolution,
                d.refresh_rate_khz,
            ),
            None => (
                origin_x,
                0.0,
                Some(Resolution {
                    width: width as f32,
                    height: height as f32,
                    scale: 1.0,
                }),
                fps.max(60) as i32 * 1000,
            ),
        };

        let info = DisplayInfo {
            display_id: display_id.to_string(),
            display_type: DisplayType::KDisplayTypePicoVirtual as i32,
            display_name: output_name.clone(),
            refresh_rate_khz,
            main_display: false,
            connected: true,
            capturable: Some(true),
            origin_x,
            origin_y,
            current_resolution,
            resolution_list: crate::desktop::display::standard_resolutions(width as f32, height as f32),
            rotation_clockwise_degree: 0,
        };
        if let Ok(mut t) = self.targets.write() {
            t.insert(
                display_id.to_string(),
                VirtualCaptureTarget {
                    output_name: output_name.clone(),
                    width,
                    height,
                },
            );
        }
        self.inner.lock().await.insert(
            display_id.to_string(),
            ActiveVirtualDisplay {
                display_id: display_id.to_string(),
                pipewire_node_id: 0,
                info: info.clone(),
                backend: Some(ActiveVirtualBackend::NiriDrmVirtual {
                    output_name: output_name.clone(),
                }),
            },
        );
        info!(id = %display_id, output = %output_name, width, height, "{}", crate::i18n::tr("enabled niri-controlled Virtual DRM output", "已启用 niri 控制的虚拟 DRM 输出"));
        Ok((info, None))
    }
}
