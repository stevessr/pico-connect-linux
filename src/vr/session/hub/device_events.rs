use std::sync::atomic::Ordering;
use std::time::Instant;

use tracing::{debug, trace};

use super::super::types::{FovSnapshot, MotionTrackerSnapshot, PoseSnapshot, battery_reading};
use super::VrTrackingHub;
use crate::proto::ps_rpc::{
    ControllerButtonEvent, ControllerStateEvent, DeviceBatteryVolumesEvent, DevicePoseEvent,
    DeviceType, FovChangedEvent, IpdChangedEvent, SideType, ViewLocationsEvent,
};

// PICO firmware reports IPD in metres; also accept an unambiguous
// millimetre representation, never arbitrary scaling.
pub(in crate::vr::session) fn normalize_ipd(raw:f32)->Option<f32>{
    if !raw.is_finite(){return None;}
    let m=if (40.0..=90.0).contains(&raw){raw*0.001}else{raw};
    (0.04..=0.09).contains(&m).then_some(m)
}
pub(in crate::vr::session) fn eye_pair_ipd(l:[f32;3],r:[f32;3])->Option<f32>{
    if !l.iter().chain(r.iter()).all(|v|v.is_finite() && v.abs()<=0.25) || l[0]>=r[0]{return None;}
    let d=(0..3).map(|i|(r[i]-l[i]).powi(2)).sum::<f32>().sqrt();
    (0.04..=0.09).contains(&d).then_some(d)
}
pub(in crate::vr::session) fn rescale_eye_pair(l:[f32;3],r:[f32;3],ipd:f32)->([f32;3],[f32;3]){
    if let Some(old)=eye_pair_ipd(l,r){
        let mut a=[0.;3];let mut b=[0.;3];
        for i in 0..3{
            let center=(l[i]+r[i])*0.5;
            let half=(r[i]-l[i])*0.5*ipd/old;
            a[i]=center-half;b[i]=center+half;
        }
        (a,b)
    }else{([-ipd*0.5,0.,0.],[ipd*0.5,0.,0.])}
}

impl VrTrackingHub {
    pub fn on_device_pose(&self, ev: &DevicePoseEvent) {
        use std::sync::atomic::{AtomicI64, AtomicU32};
        static MOTION_LOG_COUNT: AtomicU32 = AtomicU32::new(0);
        static LAST_LOG_TS_NS: AtomicI64 = AtomicI64::new(0);
        static PREV_HEAD_TS_NS: AtomicI64 = AtomicI64::new(0);
        static PREV_HEAD_QY_BITS: AtomicU32 = AtomicU32::new(0);
        type PoseLogSample = (i64, [f32; 4], Option<(i64, [f32; 4])>, u64);
        let mut log_sample: Option<PoseLogSample> = None;
        let mut primary_head_ts_ns = 0i64;
        let collect_pose_stats = tracing::enabled!(tracing::Level::DEBUG);
        let mut left_ctrl_pose: Option<PoseSnapshot> = None;
        let mut right_ctrl_pose: Option<PoseSnapshot> = None;
        let mut clock_offset_us = 0i64;
        let now = Instant::now();
        {
            let mut st = self.state.write().unwrap();
            self.mark_state_changed();
            // HMD `NotifyUpdateDevicePose` packs both `KDeviceTypeHead` (primary predicted
            // head pose) and `KDeviceTypeHeadBackup` (secondary backup prediction timestamp)
            // in the same `pose_arr`. Never let `HeadBackup` overwrite primary `Head`!
            let mut saw_primary_head = false;
            let mut primary_dt_us = 0i64;
            let mut primary_head: Option<PoseSnapshot> = None;
            let mut backup_head: Option<PoseSnapshot> = None;
            for p in &ev.pose_arr {
                let dev =
                    DeviceType::try_from(p.device_type).unwrap_or(DeviceType::KDeviceTypeUndef);
                let side = p
                    .hand_side
                    .and_then(|s| SideType::try_from(s).ok())
                    .unwrap_or(SideType::KSideUndef);
                match (dev, side) {
                    (DeviceType::KDeviceTypeHead, _) => {
                        let snap = PoseSnapshot::from_proto_at(p, now);
                        let q = snap.orientation;
                        let norm2 = q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3];
                        if p.active && norm2.is_finite() && norm2 >= 0.5 {
                            let prev_ts =
                                PREV_HEAD_TS_NS.swap(snap.timestamp_ns, Ordering::Relaxed);
                            primary_dt_us = if prev_ts > 0 {
                                (snap.timestamp_ns - prev_ts) / 1000
                            } else {
                                0
                            };
                            primary_head = Some(snap);
                            primary_head_ts_ns = snap.timestamp_ns;
                            st.hmd = snap;
                            saw_primary_head = true;
                            trace!(pos = ?st.hmd.position, rot = ?st.hmd.orientation, "{}", crate::i18n::tr("HMD 6DoF pose", "头显 6DoF 位姿"));
                        }
                    }
                    (DeviceType::KDeviceTypeHeadBackup, _) => {
                        let snap = PoseSnapshot::from_proto_at(p, now);
                        let q = snap.orientation;
                        let norm2 = q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3];
                        if p.active && norm2.is_finite() && norm2 >= 0.5 {
                            backup_head = Some(snap);
                        }
                    }
                    (DeviceType::KDeviceTypeHandController, SideType::KSideLeft) => {
                        let snap = PoseSnapshot::from_proto_at(p, now);
                        if collect_pose_stats {
                            left_ctrl_pose = Some(snap);
                            clock_offset_us = st.clock_offset_us;
                        }
                        st.left_controller_pose = snap;
                        if !p.active {
                            st.left_controller.clear_inputs();
                        }
                    }
                    (DeviceType::KDeviceTypeHandController, SideType::KSideRight) => {
                        let snap = PoseSnapshot::from_proto_at(p, now);
                        if collect_pose_stats {
                            right_ctrl_pose = Some(snap);
                            clock_offset_us = st.clock_offset_us;
                        }
                        st.right_controller_pose = snap;
                        if !p.active {
                            st.right_controller.clear_inputs();
                        }
                    }
                    _ => {}
                }
            }
            if let Some(ref ph) = primary_head {
                let prev_qy = f32::from_bits(
                    PREV_HEAD_QY_BITS.swap(ph.orientation[1].to_bits(), Ordering::Relaxed),
                );
                let dqy = (ph.orientation[1] - prev_qy).abs();
                let prev_log = LAST_LOG_TS_NS.load(Ordering::Relaxed);
                if dqy > 0.008
                    && MOTION_LOG_COUNT.load(Ordering::Relaxed) < 12
                    && (prev_log == 0 || ph.timestamp_ns - prev_log >= 25_000_000)
                {
                    LAST_LOG_TS_NS.store(ph.timestamp_ns, Ordering::Relaxed);
                    MOTION_LOG_COUNT.fetch_add(1, Ordering::Relaxed);
                    let bk = backup_head
                        .as_ref()
                        .map(|b| ((b.timestamp_ns - ph.timestamp_ns) / 1000, b.orientation));
                    log_sample = Some((primary_dt_us, ph.orientation, bk, ph.location_flags));
                }
            }
            if !saw_primary_head && let Some(bh) = backup_head {
                st.hmd = bh;
            }
        }
        if primary_head_ts_ns > 0 {
            self.record_pose_arrival_at(primary_head_ts_ns, now);
        }
        if collect_pose_stats
            && (left_ctrl_pose.is_some() || right_ctrl_pose.is_some())
            && let Ok(mut stats) = self.pose_stats.lock()
        {
            if let Some(ref lp) = left_ctrl_pose {
                stats[0].observe("left", lp, clock_offset_us);
            }
            if let Some(ref rp) = right_ctrl_pose {
                stats[1].observe("right", rp, clock_offset_us);
            }
        }
        if let Some((dt_us, rot, backup, flags)) = log_sample {
            debug!(
                dt_us,
                rot = ?rot,
                backup = ?backup,
                flags,
                "{}",
                crate::i18n::tr("HMD moving DevicePose sample", "头显移动 DevicePose 采样")
            );
        }
        self.bridge_notify.notify_one();
        self.broadcast_ipc();
    }

    pub fn on_view_locations(&self, ev: &ViewLocationsEvent) {
        if ev.pose_arr.len() < 2 {
            trace!(
                views = ev.pose_arr.len(),
                ts = ev.timestamp_ns,
                "{}", crate::i18n::tr("ViewLocationsEvent (< 2 views)", "ViewLocationsEvent（少于两个视图）")
            );
            return;
        }
        let now = Instant::now();
        let mut left_pose: Option<PoseSnapshot> = None;
        let mut right_pose: Option<PoseSnapshot> = None;
        for (idx, p) in ev.pose_arr.iter().enumerate() {
            let snap = PoseSnapshot::from_proto_at(p, now);
            let q = snap.orientation;
            let n2 = q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3];
            if !n2.is_finite() || n2 < 0.5 {
                continue;
            }
            let side = p
                .hand_side
                .and_then(|s| SideType::try_from(s).ok())
                .unwrap_or(SideType::KSideUndef);
            match side {
                SideType::KSideLeft => left_pose = Some(snap),
                SideType::KSideRight => right_pose = Some(snap),
                _ => {
                    if idx == 0 && left_pose.is_none() {
                        left_pose = Some(snap);
                    } else if idx == 1 && right_pose.is_none() {
                        right_pose = Some(snap);
                    }
                }
            }
        }
        let (Some(mut lp), Some(mut rp)) = (left_pose, right_pose) else {
            return;
        };
        // Eye locations must be local to the head, in metres, and form a
        // plausible stereo pair. Never forward world-space or empty poses.
        let Some(ipd)=eye_pair_ipd(lp.position,rp.position) else {
            debug!(left=?lp.position,right=?rp.position,"{}", crate::i18n::tr("Rejected invalid eye-to-head geometry", "已拒绝无效的眼睛到头部几何变换"));
            return;
        };
        for q in [&mut lp.orientation,&mut rp.orientation] {
            let len=q.iter().map(|v|v*v).sum::<f32>().sqrt();
            for v in q.iter_mut(){*v/=len;}
        }
        let mut changed = false;
        let mut first = false;
        {
            let mut st = self.state.write().unwrap();
            self.mark_state_changed();
            let diff = |a: &[f32], b: &[f32]| -> bool {
                a.iter().zip(b.iter()).any(|(x, y)| (x - y).abs() > 1e-4)
            };
            if !st.eye_to_head_valid
                || (st.ipd-ipd).abs()>1e-4
                || diff(&st.left_eye_pos, &lp.position)
                || diff(&st.left_eye_rot, &lp.orientation)
                || diff(&st.right_eye_pos, &rp.position)
                || diff(&st.right_eye_rot, &rp.orientation)
            {
                first = !st.eye_to_head_valid;
                st.eye_to_head_valid = true;
                st.ipd=ipd;
                st.left_eye_pos = lp.position;
                st.left_eye_rot = lp.orientation;
                st.right_eye_pos = rp.position;
                st.right_eye_rot = rp.orientation;
                changed = true;
            }
        }
        if first || changed {
            debug!(
                ipd_mm=ipd*1000.0,
                left_pos = ?lp.position,
                left_rot = ?lp.orientation,
                right_pos = ?rp.position,
                right_rot = ?rp.orientation,
                "{}",
                crate::i18n::tr("HMD ViewLocationsEvent (EyeToHead) updated", "头显 ViewLocationsEvent (EyeToHead) 已更新")
            );
            self.bridge_notify.notify_one();
            self.broadcast_ipc();
        }
    }

    pub fn on_controller_button(&self, ev: &ControllerButtonEvent) {
        {
            let mut guard = self.state.write().unwrap();
            self.mark_state_changed();
            let st = &mut *guard;
            let (target, pose) = match SideType::try_from(ev.hand_side).ok() {
                Some(SideType::KSideLeft) => {
                    (&mut st.left_controller, &mut st.left_controller_pose)
                }
                Some(SideType::KSideRight) => {
                    (&mut st.right_controller, &mut st.right_controller_pose)
                }
                _ => return,
            };
            if ev.active {
                // After VR -> desktop, a stale pose in the backing state would
                // otherwise clear every newer button sample in snapshot().
                pose.expire_if_stale(Instant::now());
                target.active = true;
                target.state_bitmask = ev.state;
                target.joystick_x = ev.joystick_x;
                target.joystick_y = ev.joystick_y;
                target.trigger = ev.trigger_value;
                target.grip = ev.grip_value;
            } else {
                target.clear_inputs();
                pose.active = false;
                pose.last_updated = None;
            }
        }
        self.bridge_notify.notify_one();
        self.broadcast_ipc();
    }

    pub fn on_controller_state(&self, ev: &ControllerStateEvent) {
        {
            let mut st = self.state.write().unwrap();
            self.mark_state_changed();
            for c in &ev.states {
                match SideType::try_from(c.side_type).ok() {
                    Some(SideType::KSideLeft) => {
                        st.left_controller.active = c.active;
                        st.left_controller.update_battery(c.active, c.battery_percent);
                        if !c.active {
                            st.left_controller_pose.active = false;
                            st.left_controller_pose.last_updated = None;
                            st.left_controller.clear_inputs();
                        }
                    }
                    Some(SideType::KSideRight) => {
                        st.right_controller.active = c.active;
                        st.right_controller.update_battery(c.active, c.battery_percent);
                        if !c.active {
                            st.right_controller_pose.active = false;
                            st.right_controller_pose.last_updated = None;
                            st.right_controller.clear_inputs();
                        }
                    }
                    _ => {}
                }
            }
        }
        self.bridge_notify.notify_one();
        self.broadcast_ipc();
    }

    pub fn on_fov_changed(&self, ev: &FovChangedEvent) {
        let mut st = self.state.write().unwrap();
        self.mark_state_changed();
        for f in &ev.fov_infos {
            let snap = FovSnapshot {
                left: f.left,
                right: f.right,
                up: f.up,
                down: f.down,
            };
            match SideType::try_from(f.eye_side).ok() {
                Some(SideType::KSideLeft) => st.left_fov = snap,
                Some(SideType::KSideRight) => st.right_fov = snap,
                Some(SideType::KSideBoth) => {
                    st.left_fov = snap;
                    st.right_fov = snap;
                }
                _ => {}
            }
        }
        debug!(left = ?st.left_fov, right = ?st.right_fov, "{}", crate::i18n::tr("HMD FOV updated", "头显 FOV 已更新"));
        drop(st);
        self.bridge_notify.notify_one();
    }

    pub fn on_ipd_changed(&self, ev: &IpdChangedEvent) {
        let Some(ipd)=normalize_ipd(ev.ipd) else {
            debug!(raw_ipd=ev.ipd,"{}", crate::i18n::tr("Rejected invalid HMD IPD", "已拒绝无效的头显瞳距"));
            return;
        };
        {
            let mut st=self.state.write().unwrap();
            self.mark_state_changed();
            if (st.ipd-ipd).abs()<=1e-4 && st.eye_to_head_valid{return;}
            // Preserve the measured midpoint and baseline direction if available.
            // An IPD-only event is sufficient to establish symmetric eye offsets.
            let (l,r)=rescale_eye_pair(st.left_eye_pos,st.right_eye_pos,ipd);
            if !st.eye_to_head_valid {
                st.left_eye_rot=[0.,0.,0.,1.];
                st.right_eye_rot=[0.,0.,0.,1.];
            }
            st.left_eye_pos=l;st.right_eye_pos=r;
            st.eye_to_head_valid=true;st.ipd=ipd;
        }
        debug!(ipd_mm = ipd * 1000.0, "{}", crate::i18n::tr("HMD IPD updated", "头显瞳距 IPD 已更新"));
        self.bridge_notify.notify_one();
        self.broadcast_ipc();
    }

    pub fn on_battery_volumes(&self, ev: &DeviceBatteryVolumesEvent) {
        {
            let mut guard = self.state.write().unwrap();
            self.mark_state_changed();
            let st = &mut *guard;
            for b in &ev.device_battery_volume {
                match DeviceType::try_from(b.device_type).ok() {
                    Some(DeviceType::KDeviceTypeHead) => {
                        st.hmd_battery_percent = battery_reading(true, b.battery_percent);
                    }
                    Some(DeviceType::KDeviceTypeHandController) => {
                        // APK SendBatteryInfo sets hand_side independently of list order.
                        let (ctrl, pose) = match b.hand_side.and_then(|v| SideType::try_from(v).ok()) {
                            Some(SideType::KSideLeft) => (&mut st.left_controller, &mut st.left_controller_pose),
                            Some(SideType::KSideRight) => (&mut st.right_controller, &mut st.right_controller_pose),
                            _ => continue,
                        };
                        ctrl.update_battery(b.active, b.battery_percent);
                        if !b.active {
                            ctrl.clear_inputs();
                            pose.active = false;
                            pose.last_updated = None;
                        }
                    }
                    _ => {}
                }
            }
        }
        self.bridge_notify.notify_one();
        self.broadcast_ipc();
    }

    /// A VR stop must not erase the battery data still arriving on the desktop switch.
    /// Only a full device disconnect clears the telemetry.
    pub fn reset_device_batteries(&self) {
        {
            let mut st = self.state.write().unwrap();
            self.mark_state_changed();
            st.motion_trackers = MotionTrackerSnapshot::default();
            st.body_tracking.connected_tracker_ids.clear();
            st.body_tracking.connected_tracker_sns.clear();
            st.body_tracking.calibrated = false;
            st.hmd_battery_percent = -1;
            st.left_controller.battery_percent = -1;
            st.right_controller.battery_percent = -1;
            st.left_controller.battery_active = None;
            st.right_controller.battery_active = None;
        }
        self.bridge_notify.notify_one();
        self.broadcast_ipc();
    }
}
