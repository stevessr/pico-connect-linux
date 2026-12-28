use std::path::PathBuf;
use std::sync::Arc;

use uuid::Uuid;

use pico_connect_linux::runtime::{RuntimeHandle, start_server_runtime};

use crate::state::{Event, Gui};

struct Started {
    service_id: String,
    handle: RuntimeHandle,
    settings: crate::settings::Settings,
}

type Outcome = anyhow::Result<Option<Box<Started>>>;

pub struct Completion {
    // None denotes shutdown; only starts are bound to a settings generation.
    generation: Option<u64>,
    result: Outcome,
}

impl Gui {
    // Serialize lifecycle operations. Only the callback can dispatch a queued
    // request. A failed operation consumes its intent, never schedules a retry.
    fn dispatch(
        &mut self,
        generation: Option<u64>,
        job: impl Future<Output = Outcome> + Send + 'static,
    ) {
        debug_assert!(!self.core.service_busy);
        self.core.service_busy = true;
        let tx = self.core.tx.clone();
        let task = self.core.rt.spawn(job);
        self.core.rt.spawn(async move {
            // JoinError includes panics and cancellation, not just I/O errors.
            let result = task.await.unwrap_or_else(|e| Err(e.into()));
            let _ = tx.send(Event::Service(Completion { generation, result }));
        });
    }

    pub fn start_service(&mut self) {
        if self.running() || self.pending_start.is_some() {
            return;
        }
        self.core.generation = self.core.generation.wrapping_add(1);
        self.pending_start = Some(self.core.generation);
        self.launch_pending();
    }

    fn launch_pending(&mut self) {
        let Some(id) = self.pending_start else { return; };
        if self.core.service_busy {
            self.toast(self.t("正在应用设置…", "Applying settings…"), true);
            return;
        }
        let settings = crate::settings::Settings::capture(self);
        if self.demo {
            self.st.running = true;
            self.started(settings);
            return;
        }
        let service_id = format!("xre_{}", &Uuid::new_v4().simple().to_string()[..8]);
        let mut cfg = self.cfg.clone();
        cfg.service_id.clone_from(&service_id);
        let ipc = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join("pico-connect-vr.sock");
        let (port, usb) = (self.bind_port, self.enable_usb);
        let hub = Arc::clone(&self.core.hub);
        let status = Arc::clone(&self.core.status);
        self.dispatch(Some(id), async move {
            let handle = start_server_runtime(cfg, port, usb, Some(ipc), true, hub, status).await?;
            Ok(Some(Box::new(Started { service_id, handle, settings })))
        });
        self.toast(self.t("正在启动…", "Starting…"), true);
    }

    fn started(&mut self, settings: crate::settings::Settings) {
        self.pending_start = None;
        self.service_settings = Some(settings);
        self.toast(self.t("服务已启动", "Service started"), true);
    }

    fn stop_handle(&mut self, handle: RuntimeHandle) {
        self.dispatch(None, async move {
            handle.shutdown().await?;
            Ok(None)
        });
    }

    pub(super) fn service_completed(&mut self, done: Completion) {
        self.core.service_busy = false;
        let obsolete = done.generation.is_some() && done.generation != self.pending_start;
        match done.result {
            Ok(None) => {
                if self.pending_start.is_some() {
                    self.launch_pending();
                } else {
                    self.toast(self.t("服务已停止", "Service stopped"), true);
                }
            }
            Ok(Some(started)) if !obsolete => {
                self.cfg.service_id = started.service_id;
                self.core.handle = Some(started.handle);
                self.started(started.settings);
            }
            Ok(Some(started)) => self.stop_handle(started.handle),
            Err(_) if obsolete => self.launch_pending(),
            Err(e) => {
                self.pending_start = None;
                self.service_settings = None;
                let label = if done.generation.is_some() {
                    self.t("启动服务失败", "Failed to start service")
                } else {
                    self.t("停止服务失败", "Failed to stop service")
                };
                let message = format!("{label}: {e:#}");
                if let Ok(mut st) = self.core.status.write() {
                    st.running = false;
                    st.push_log(message.clone());
                }
                self.toast(message, false);
            }
        }
    }

    pub fn stop_service(&mut self) {
        let cancelled = self.pending_start.take().is_some();
        self.pad_active = false;
        self.edge_armed = false;
        self.service_settings = None;
        if self.demo {
            self.st.running = false;
            self.st.connected_peer = None;
        } else if let Some(h) = self.core.handle.take() {
            self.stop_handle(h);
        }
        let msg = if cancelled {
            self.t("已取消启动", "Start cancelled")
        } else if self.core.service_busy {
            self.t("正在停止…", "Stopping…")
        } else {
            self.t("服务已停止", "Service stopped")
        };
        self.toast(msg, true);
    }

    pub fn restart_service(&mut self) {
        self.stop_service();
        self.start_service();
    }

    pub fn shutdown(&mut self) {
        self.persist_settings(true);
        // The event loop is exiting: signal the live service synchronously
        // rather than depending on another callback being delivered.
        if let Some(h) = self.core.handle.take() {
            let _g = self.core.rt.enter();
            h.stop();
        }
        self.stop_service();
        if !self.demo {
            self.core.rt.block_on(pico_connect_linux::media::audio::drain_audio());
        }
        self.core.hub.shutdown();
    }
}

#[cfg(test)]
mod restart_tests {
    use super::*;
    use crate::state::Lang;
    use std::net::TcpListener;

    fn complete(gui: &mut Gui) {
        let Event::Service(done) = gui.core.rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap()
            else { panic!("unexpected event") };
        gui.service_completed(done);
    }

    #[test]
    fn restart_shutdown_callback_uses_latest_apply_and_respects_stop() {
        for cancel in [false, true] {
            let mut g = Gui::new(true);
            let (tx, rx) = tokio::sync::oneshot::channel();
            g.dispatch(None, async move { rx.await?; Ok(None) });
            g.restart_service();
            g.bind_port = 4321;
            g.restart_service();
            if cancel {
                g.stop_service();
            }
            assert!(!g.running() && g.core.service_busy);
            tx.send(()).unwrap();
            complete(&mut g);
            assert_eq!(g.running(), !cancel);
            assert!(g.pending_start.is_none() && !g.core.service_busy);
            if !cancel {
                assert!(g.service_settings == Some(crate::settings::Settings::capture(&g)));
            }
        }
    }

    #[test]
    fn restart_dropped_shutdown_signal_surfaces_error_without_launching() {
        let mut g = Gui::new(true);
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        g.dispatch(None, async move { rx.await?; Ok(None) });
        g.restart_service();
        drop(tx);
        complete(&mut g);
        assert!(!g.running() && g.pending_start.is_none() && !g.toast.unwrap().ok);
    }

    #[test]
    fn restart_obsolete_failure_cannot_cancel_new_apply() {
        let mut g = Gui::new(true);
        g.pending_start = Some(0);
        g.dispatch(Some(0), async { anyhow::bail!("obsolete failure") });
        g.restart_service();
        complete(&mut g);
        assert!(g.running() && g.toast.unwrap().ok);
    }

    #[test]
    fn restart_shutdown_panic_reports_failure_and_disarms_start() {
        let mut g = Gui::new(true);
        g.dispatch(None, async { panic!("shutdown failed") });
        g.restart_service();
        complete(&mut g);
        assert!(!g.running() && g.pending_start.is_none() && !g.toast.unwrap().ok);
    }

    #[test]
    fn restart_busy_tcp_port_fails_once_until_manual_start() {
        let occupied = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut g = Gui::new(false);
        g.lang = Lang::En;
        g.bind_port = occupied.local_addr().unwrap().port();
        let id = g.cfg.service_id.clone();
        g.restart_service();
        complete(&mut g);
        let toast = g.toast.as_ref().unwrap();
        assert!(!toast.ok && toast.msg.contains(&format!("TCP :{}", g.bind_port)));
        assert!(g.pending_start.is_none() && !g.core.service_busy && !g.running());
        assert!(g.service_settings.is_none() && g.cfg.service_id == id);
        g.start_service();
        assert_eq!(g.core.generation, 2);
        complete(&mut g);
        assert!(!g.toast.as_ref().unwrap().ok && !g.core.service_busy);
        drop(occupied);
        g.demo = true; // Manual start uses demo, never touch host integration.
        g.tick(100.0);
        assert!(!g.running());
        g.start_service();
        assert!(g.running());
    }
}
