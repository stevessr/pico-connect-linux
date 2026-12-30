use std::sync::Arc;

use pico_connect_linux::desktop::display::{apply_os_display_layout_async, detect_displays};
use pico_connect_linux::runtime::{PortalDialogGuard, TrackingControlCmd};

use crate::state::{Event, Gui};

impl Gui {
    // ---- Displays ----------------------------------------------------------------------

    pub fn poll_niri_virtuals(&mut self) {
        if self.demo
            || self.niri_virtuals_inflight
            || pico_connect_linux::desktop::backend::primary().name() != "niri"
        {
            return;
        }
        self.niri_virtuals_inflight = true;
        self.last_niri_virtuals_poll = self.now;
        let tx = self.core.tx.clone();
        self.core.rt.spawn_blocking(move || {
            let list = pico_connect_linux::desktop::virtual_display::VirtualDisplayManager::list_niri_virtual_displays()
                .unwrap_or_default();
            let _ = tx.send(Event::NiriVirtuals(list));
        });
    }

    pub fn rescan_displays(&self) {
        let tx = self.core.tx.clone();
        let mgr = self.core.handle.as_ref().map(|h| h.vdisp_mgr.clone());
        let done = self
            .t("显示器列表已刷新", "Display list refreshed")
            .to_owned();
        self.core.rt.spawn(async move {
            let mut displays = tokio::task::spawn_blocking(detect_displays)
                .await
                .unwrap_or_default();
            if let Some(mgr) = mgr {
                displays = mgr.merge_detected_displays(displays).await;
            }
            if pico_connect_linux::desktop::backend::primary().name() == "niri" {
                let list = tokio::task::spawn_blocking(
                    pico_connect_linux::desktop::virtual_display::VirtualDisplayManager::list_niri_virtual_displays,
                )
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();
                let _ = tx.send(Event::NiriVirtuals(list));
            }
            let _ = tx.send(Event::Displays(displays));
            let _ = tx.send(Event::Toast(done, true));
        });
    }

    /// Show the system dialog to choose which monitors the headset may stream.
    pub fn reselect_monitors(&mut self) {
        let Some(mgr) = self.core.handle.as_ref().map(|h| h.vdisp_mgr.clone()) else {
            let m = self.t("请先启动服务", "Start the service first").to_owned();
            self.toast(m, false);
            return;
        };
        let tx = self.core.tx.clone();
        let (ok_zh, ok_en) = ("已更新共享的显示器", "Shared monitors updated");
        let fail = self
            .t("未更改共享的显示器", "Shared monitors unchanged")
            .to_owned();
        let ok = self.t(ok_zh, ok_en).to_owned();
        self.core.rt.spawn(async move {
            let displays = tokio::task::spawn_blocking(detect_displays)
                .await
                .unwrap_or_default();
            let managed = mgr.managed_output_names();
            let displays = displays.into_iter().filter(|d| !managed.contains(&d.display_name)).collect();
            match mgr.reselect_physical_monitors(displays).await {
                Ok(ids) => {
                    let _ = tx.send(Event::Toast(format!("{ok}: {}", ids.join(", ")), true));
                }
                Err(e) => {
                    let _ = tx.send(Event::Toast(format!("{fail} ({e})"), false));
                }
            }
        });
    }

    pub fn sync_layout_to_hmd(&mut self) {
        if self.headset_ready() {
            self.send(TrackingControlCmd::UpdateDisplayLayout(
                self.displays_edit.clone(),
            ));
            let m = self
                .t(
                    "已请求同步显示器布局",
                    "Display layout sync requested",
                )
                .to_owned();
            self.toast(m, true);
        }
    }

    pub fn apply_layout_to_os(&self) {
        let tx = self.core.tx.clone();
        let displays = self.displays_edit.clone();
        self.core.rt.spawn(async move {
            let ev = match apply_os_display_layout_async(displays).await {
                Ok(msg) => Event::Toast(msg, true),
                Err(e) => Event::Toast(format!("{e}"), false),
            };
            let _ = tx.send(ev);
        });
    }

    pub fn create_virtual_display(&mut self) {
        self.create_virtual_display_with_mode(self.virtual_width, self.virtual_height, self.virtual_fps);
    }

    pub fn create_virtual_display_with_mode(&mut self, width: u32, height: u32, fps: u32) {
        let (width,height,fps) = match pico_connect_linux::desktop::virtual_display::validate_virtual_mode(width,height,fps) {
            Ok(mode) => mode,
            Err(e) => { self.toast(e.to_string(), false); return; }
        };
        let Some(h) = &self.core.handle else {
            self.toast(self.t("请先启动服务", "Start the service first").to_owned(), false);
            return;
        };
        let mgr = h.vdisp_mgr.clone();
        let status = Arc::clone(&self.core.status);
        let cmd_tx = h.tracking_cmd_tx.clone();
        let tx = self.core.tx.clone();
        self.core.rt.spawn(async move {
            let needs_dialog = mgr.needs_dialog();
            let portal_guard = needs_dialog.then(|| {
                let _ = cmd_tx.send(TrackingControlCmd::ReleasePchCapture { cursor_pos: None });
                PortalDialogGuard::new(Some(Arc::clone(&status)))
            });
            let res = mgr.create_virtual_display(width, height, fps).await;
            drop(portal_guard);
            if let Ok(mut g) = status.write() {
                match res {
                    Ok((info, node)) => {
                        g.displays = pico_connect_linux::desktop::virtual_display::merge_display_lists(std::mem::take(&mut g.displays), vec![info.clone()]);
                        g.displays_revision = g.displays_revision.wrapping_add(1);
                        g.push_log(pico_connect_linux::tr_fmt!(
                            "Created virtual display {} (PipeWire node={node:?})",
                            "已创建虚拟显示器 {} (PipeWire 节点={node:?})",
                            info.display_name
                        ));
                        let _ = cmd_tx
                            .send(TrackingControlCmd::RefreshDisplayList(g.displays.clone()));
                    }
                    Err(e) => {
                        g.push_log(pico_connect_linux::tr_fmt!(
                            "Failed to create virtual display: {e}",
                            "创建虚拟显示器失败: {e}"
                        ));
                        let _ = tx.send(Event::Toast(format!("{e:#}"), false));
                    }
                }
            }
            if pico_connect_linux::desktop::backend::primary().name() == "niri"
                && let Ok(list) = tokio::task::spawn_blocking(
                    pico_connect_linux::desktop::virtual_display::VirtualDisplayManager::list_niri_virtual_displays,
                )
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("task panicked")))
            {
                let _ = tx.send(Event::NiriVirtuals(list));
            }
        });
        let m = self
            .t("正在创建虚拟显示器", "Creating a virtual display")
            .to_owned();
        self.toast(m, true);
    }

    pub fn resize_virtual_display(&mut self, id: String, width: u32, height: u32) {
        self.resize_virtual_display_mode(id,width,height,None);
    }

    pub fn resize_virtual_display_mode(&mut self, id: String, width: u32, height: u32, fps: Option<u32>) {
        let Some(h) = &self.core.handle else {
            self.toast(self.t("请先启动服务", "Start the service first").to_owned(), false);
            return;
        };
        let resolution = pico_connect_linux::proto::ps_rpc::pico_connect::Resolution { width: width as f32, height: height as f32, scale: 1.0 };
        if let Some(peer) = self.st.desktop_peer().or(self.st.connected_peer.as_ref()) {
            if let Ok(mut st) = self.core.status.write() {
                if st.display_resize_result.take().is_some() {
                    st.mark_changed();
                }
            }
            h.send_tracking_cmd(TrackingControlCmd::ResizeVirtualDisplay { session_id: peer.session_id, display_id: id, resolution, fps });
            return;
        }
        let mgr = h.vdisp_mgr.clone();
        let tx = self.core.tx.clone();
        self.core.rt.spawn(async move {
            match mgr.resize_virtual_display_mode(&id, width, height, fps).await {
                Ok(actual) => {
                    let detected = tokio::task::spawn_blocking(detect_displays).await.unwrap_or_default();
                    let displays = mgr.merge_detected_displays(detected).await;
                    let _ = tx.send(Event::Displays(displays));
                    let _ = tx.send(Event::Toast(format!("{id}: {width}×{height} @ {:.1} Hz", actual.refresh_rate_khz as f32 / 1000.0), true));
                }
                Err(e) => { let _ = tx.send(Event::Toast(format!("{e:#}"), false)); }
            }
        });
    }

    pub fn enable_existing_virtual_display(&mut self, output_name: String) {
        let (width, height, fps) = match pico_connect_linux::desktop::virtual_display::validate_virtual_mode(
            self.virtual_width,
            self.virtual_height,
            self.virtual_fps,
        ) {
            Ok(mode) => mode,
            Err(e) => {
                self.toast(e.to_string(), false);
                return;
            }
        };
        let Some(h) = &self.core.handle else {
            self.toast(self.t("请先启动服务", "Start the service first").to_owned(), false);
            return;
        };
        let mgr = h.vdisp_mgr.clone();
        let status = Arc::clone(&self.core.status);
        let cmd_tx = h.tracking_cmd_tx.clone();
        let tx = self.core.tx.clone();
        self.core.rt.spawn(async move {
            let res = mgr
                .enable_niri_virtual_display(&output_name, width, height, fps)
                .await;
            if let Ok(mut g) = status.write() {
                match res {
                    Ok(info) => {
                        g.displays = pico_connect_linux::desktop::virtual_display::merge_display_lists(
                            std::mem::take(&mut g.displays),
                            vec![info.clone()],
                        );
                        g.displays_revision = g.displays_revision.wrapping_add(1);
                        g.push_log(pico_connect_linux::tr_fmt!(
                            "Enabled existing virtual display {}",
                            "已启用已有虚拟显示器 {}",
                            info.display_name
                        ));
                        let _ = cmd_tx
                            .send(TrackingControlCmd::RefreshDisplayList(g.displays.clone()));
                    }
                    Err(e) => {
                        let _ = tx.send(Event::Toast(format!("{e:#}"), false));
                    }
                }
            }
            if let Ok(list) = tokio::task::spawn_blocking(
                pico_connect_linux::desktop::virtual_display::VirtualDisplayManager::list_niri_virtual_displays,
            )
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("task panicked")))
            {
                let _ = tx.send(Event::NiriVirtuals(list));
            }
        });
    }

    pub fn restart_vkms(&mut self) {
        let count = self.cfg.max_virtual_displays.max(5);
        let mgr = self.core.handle.as_ref().map(|h| h.vdisp_mgr.clone());
        let status = Arc::clone(&self.core.status);
        let cmd_tx = self.core.handle.as_ref().map(|h| h.tracking_cmd_tx.clone());
        let tx = self.core.tx.clone();
        let ok_msg = self
            .t("已重启并重建 VKMS 虚拟显示器连接器", "VKMS restarted and connectors rebuilt")
            .to_owned();
        let fail_prefix = self.t("重启 VKMS 失败", "Failed to restart VKMS").to_owned();
        self.toast(
            self.t("正在重启 VKMS…", "Restarting VKMS…").to_owned(),
            true,
        );
        self.core.rt.spawn(async move {
            if let Some(mgr) = &mgr {
                let managed = mgr.list_virtual_displays().await;
                let mut closed_ids = Vec::new();
                for (info, _) in managed {
                    if info.display_name.starts_with("Virtual-")
                        && mgr.close_virtual_display(&info.display_id).await
                    {
                        closed_ids.push(info.display_id);
                    }
                }
                if !closed_ids.is_empty()
                    && let Ok(mut g) = status.write()
                {
                    g.displays.retain(|d| !closed_ids.contains(&d.display_id));
                    g.displays_revision = g.displays_revision.wrapping_add(1);
                    if let Some(cmd_tx) = &cmd_tx {
                        let _ = cmd_tx
                            .send(TrackingControlCmd::RefreshDisplayList(g.displays.clone()));
                    }
                }
            }
            let res = tokio::task::spawn_blocking(move || {
                pico_connect_linux::desktop::virtual_display::VirtualDisplayManager::restart_vkms_privileged(count)
            })
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("VKMS restart task panicked: {e}")));
            match res {
                Ok(()) => {
                    if let Ok(mut g) = status.write() {
                        g.push_log(pico_connect_linux::i18n::tr(
                            "Restarted VKMS virtual display connectors",
                            "已重启 VKMS 虚拟显示器连接器",
                        ));
                    }
                    let _ = tx.send(Event::Toast(ok_msg, true));
                }
                Err(e) => {
                    let msg = format!("{fail_prefix}: {e:#}");
                    if let Ok(mut g) = status.write() {
                        g.push_log(msg.clone());
                    }
                    let _ = tx.send(Event::Toast(msg, false));
                }
            }
            let mut displays = tokio::task::spawn_blocking(detect_displays)
                .await
                .unwrap_or_default();
            if let Some(mgr) = mgr {
                displays = mgr.merge_detected_displays(displays).await;
            }
            if pico_connect_linux::desktop::backend::primary().name() == "niri" {
                let list = tokio::task::spawn_blocking(
                    pico_connect_linux::desktop::virtual_display::VirtualDisplayManager::list_niri_virtual_displays,
                )
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();
                let _ = tx.send(Event::NiriVirtuals(list));
            }
            let _ = tx.send(Event::Displays(displays));
        });
    }

    pub fn close_virtual_display(&self, id: String) {
        let Some(h) = &self.core.handle else { return };
        let mgr = h.vdisp_mgr.clone();
        let status = Arc::clone(&self.core.status);
        let cmd_tx = h.tracking_cmd_tx.clone();
        let tx = self.core.tx.clone();
        self.core.rt.spawn(async move {
            if !mgr.close_virtual_display(&id).await { return; }
            if let Ok(mut g) = status.write() {
                g.displays.retain(|d| d.display_id != id);
                g.displays_revision = g.displays_revision.wrapping_add(1);
                g.push_log(pico_connect_linux::tr_fmt!(
                    "Closed virtual display {id}",
                    "已关闭虚拟显示器 {id}"
                ));
                let _ = cmd_tx.send(TrackingControlCmd::RefreshDisplayList(g.displays.clone()));
            }
            if pico_connect_linux::desktop::backend::primary().name() == "niri"
                && let Ok(list) = tokio::task::spawn_blocking(
                    pico_connect_linux::desktop::virtual_display::VirtualDisplayManager::list_niri_virtual_displays,
                )
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("task panicked")))
            {
                let _ = tx.send(Event::NiriVirtuals(list));
            }
        });
    }

    // ---- Desktop HDR -------------------------------------------------------------------

    /// Re-check in the background whether the HDR desktop can work (`kms_hdr::check_support`).
    pub fn poll_hdr_support(&mut self) {
        if self.demo || self.hdr_inflight {
            return;
        }
        self.hdr_inflight = true;
        self.last_hdr_poll = self.now;
        let tx = self.core.tx.clone();
        self.core.rt.spawn_blocking(move || {
            let _ = tx.send(Event::HdrSupport(
                pico_connect_linux::desktop::kms_hdr::check_support(),
            ));
        });
    }
}
