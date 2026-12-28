use pico_connect_linux::proto::ps_rpc::SideType;
use pico_connect_linux::vr::steam_control::{self, Stopped};
use pico_connect_linux::vr::steamvr_install::{
    inspect_steamvr_status, install_and_register_steamvr, launch_steamvr, unregister_steamvr,
    write_driver_full_config,
};

use crate::state::{Event, Gui};

/// How long a first press of "Restart Steam" waits for the confirming second one.
pub const STEAM_RESTART_CONFIRM_SECS: f64 = 4.0;

fn restart_message(zh: bool, what: &str, st: Stopped) -> String {
    match (zh, st.found, st.killed) {
        (true, 0, _) => format!("{what} 未在运行，已启动"),
        (true, _, 0) => format!("{what} 已重启"),
        (true, _, k) => format!("{what} 已重启（强制结束了 {k} 个卡住的进程）"),
        (false, 0, _) => format!("{what} was not running; started it"),
        (false, _, 0) => format!("{what} restarted"),
        (false, _, k) => format!("{what} restarted ({k} stuck processes killed)"),
    }
}

impl Gui {
    // ---- SteamVR -----------------------------------------------------------------------

    pub fn poll_steamvr(&mut self) {
        if self.demo {
            return;
        }
        if self.steamvr_inflight {
            self.steamvr_repoll = true;
            return;
        }
        self.steamvr_inflight = true;
        self.last_steamvr_poll = self.now;
        let tx = self.core.tx.clone();
        self.core.rt.spawn_blocking(move || {
            let _ = tx.send(Event::SteamVrLogs(
                pico_connect_linux::vr::steamvr_logs::read_steamvr_logs(),
            ));
            let _ = tx.send(Event::SteamVr(inspect_steamvr_status()));
        });
    }

    pub fn install_steamvr(&mut self, vk_layer: bool) {
        let (w, h) = self.cfg.effective_vr_resolution();
        let (fps, dm, rot) = (
            self.cfg.effective_vr_fps(),
            self.cfg.effective_dp_mode(),
            self.cfg.dpvr_rotation,
        );
        let tx = self.core.tx.clone();
        self.core.rt.spawn_blocking(move || {
            let _ = write_driver_full_config(w, h, fps, dm, rot);
            let ev = match install_and_register_steamvr(vk_layer) {
                Ok(msg) => Event::Toast(msg, true),
                Err(e) => Event::Toast(format!("{e}"), false),
            };
            let _ = tx.send(ev);
            let _ = tx.send(Event::SteamVr(inspect_steamvr_status()));
        });
    }

    pub fn unregister_steamvr(&self) {
        let tx = self.core.tx.clone();
        self.core.rt.spawn_blocking(move || {
            let ev = match unregister_steamvr() {
                Ok(msg) => Event::Toast(msg, true),
                Err(e) => Event::Toast(format!("{e}"), false),
            };
            let _ = tx.send(ev);
            let _ = tx.send(Event::SteamVr(inspect_steamvr_status()));
        });
    }

    pub fn launch_steamvr(&self) {
        let tx = self.core.tx.clone();
        let ok = self.t("SteamVR 正在启动", "Launching SteamVR").to_owned();
        self.core.rt.spawn_blocking(move || {
            let ev = match launch_steamvr() {
                Ok(()) => Event::Toast(ok, true),
                Err(e) => Event::Toast(format!("{e}"), false),
            };
            let _ = tx.send(ev);
        });
    }

    /// Whether "Restart Steam" is waiting for its confirming second press.
    pub fn steam_restart_armed(&self) -> bool {
        self.steam_restart_armed_at
            .is_some_and(|t| self.now - t < STEAM_RESTART_CONFIRM_SECS)
    }

    pub fn restart_steamvr(&mut self) {
        if self.steam_restarting {
            return;
        }
        self.steam_restarting = true;
        self.toast(
            self.t("正在重启 SteamVR…", "Restarting SteamVR…")
                .to_owned(),
            true,
        );
        let tx = self.core.tx.clone();
        let zh = self.lang == crate::state::Lang::Zh;
        self.core.rt.spawn_blocking(move || {
            let ev = match steam_control::restart_steamvr() {
                Ok(st) => Event::SteamRestarted(restart_message(zh, "SteamVR", st), true),
                Err(e) => Event::SteamRestarted(format!("{e:#}"), false),
            };
            let _ = tx.send(ev);
        });
    }

    /// First press arms, a second press within a few seconds restarts Steam (it closes games).
    pub fn restart_steam(&mut self) {
        if self.steam_restarting {
            return;
        }
        if !self.steam_restart_armed() {
            self.steam_restart_armed_at = Some(self.now);
            return;
        }
        self.steam_restart_armed_at = None;
        self.steam_restarting = true;
        self.toast(
            self.t(
                "正在重启 Steam，卡死时最多等 20 秒再强制结束…",
                "Restarting Steam; a hung Steam is killed after 20 s…",
            )
            .to_owned(),
            true,
        );
        let tx = self.core.tx.clone();
        let zh = self.lang == crate::state::Lang::Zh;
        self.core.rt.spawn_blocking(move || {
            let ev = match steam_control::restart_steam() {
                Ok(st) => Event::SteamRestarted(restart_message(zh, "Steam", st), true),
                Err(e) => Event::SteamRestarted(format!("{e:#}"), false),
            };
            let _ = tx.send(ev);
        });
    }

    pub fn test_haptic(&mut self, left: bool) {
        if !self.headset_ready() { return; }
        let Some(h) = &self.core.handle else { return };
        let side = if left {
            SideType::KSideLeft
        } else {
            SideType::KSideRight
        };
        h.trigger_test_haptic(side as i32, 0.7, 0.25);
        let m = if left {
            self.t("已请求左手柄振动", "Left controller vibration requested")
        } else {
            self.t("已请求右手柄振动", "Right controller vibration requested")
        };
        let m = m.to_owned();
        self.toast(m, true);
    }
}
