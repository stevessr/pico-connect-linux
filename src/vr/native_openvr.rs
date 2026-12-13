//! Opt-in compositor-to-encoder hand-off. No SteamVR SHM or synthetic frames.
use std::{
    io,
    os::unix::fs::MetadataExt,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use tokio::{
    io::AsyncReadExt,
    net::UnixListener,
    sync::{mpsc, watch},
};

use crate::media::dynamic_packet::PoseHeader;

use super::{
    home::{FPS, Home},
    session::{FramePoseMeta, VrTrackingHub},
    steamvr_bridge::pico_data_dir,
};

const HEADER: usize = 64;
pub fn tracking_path() -> PathBuf {
    pico_data_dir().join("native-openvr-tracking.sock")
}
pub fn encoded_path() -> PathBuf {
    pico_data_dir().join("native-openvr-encoded.sock")
}

fn frames_path() -> PathBuf {
    pico_data_dir().join("native-openvr-frames.sock")
}

fn decode(h: &[u8; HEADER], width: u32, height: u32) -> Option<FramePoseMeta> {
    let u32_at = |i| u32::from_le_bytes(h[i..i + 4].try_into().unwrap());
    let i64_at = |i| i64::from_le_bytes(h[i..i + 8].try_into().unwrap());
    let float_at = |i| f32::from_bits(u32_at(i));
    if &h[..4] != b"PNV1"
        || u32_at(4) != width
        || u32_at(8) != height
        || u32_at(12) != 0
        || u32_at(60) != 0
    {
        return None;
    }
    let pose = PoseHeader {
        orientation: std::array::from_fn(|i| float_at(32 + i * 4)),
        position: std::array::from_fn(|i| float_at(48 + i * 4)),
    };
    let capture_ns = i64_at(24);
    let pose_ts = i64_at(16);
    let norm = pose.orientation.iter().map(|x| x * x).sum::<f32>();
    if !(0.8..=1.2).contains(&norm)
        || !pose.position.iter().all(|x| x.is_finite())
        || capture_ns <= 0
        || pose_ts <= 0
    {
        return None;
    }
    Some(FramePoseMeta {
        frame_index: 0,
        pose,
        pose_ts,
        capture_ns,
        gaze: [0.5; 2],
    })
}

pub async fn bind_local(path: &std::path::Path) -> io::Result<UnixListener> {
    // Do not unlink a socket owned by another live server.
    match UnixListener::bind(path) {
        Ok(l) => Ok(l),
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
            let metadata = std::fs::symlink_metadata(&path)?;
            if !std::os::unix::fs::FileTypeExt::is_socket(&metadata.file_type())
                || metadata.uid() != unsafe { libc::geteuid() }
            {
                return Err(e);
            }
            match tokio::net::UnixStream::connect(path).await {
                Err(err) if err.kind() == io::ErrorKind::ConnectionRefused => {
                    let current = std::fs::symlink_metadata(&path)?;
                    if (metadata.dev(), metadata.ino()) != (current.dev(), current.ino()) {
                        return Err(e);
                    }
                    std::fs::remove_file(&path)?;
                    UnixListener::bind(path)
                }
                _ => return Err(e),
            }
        }
        Err(e) => Err(e),
    }
}

const GAME_IDLE: Duration = Duration::from_millis(750);

fn show_home(last_game: Option<Instant>, now: Instant) -> bool {
    last_game.is_none_or(|last| now.saturating_duration_since(last) >= GAME_IDLE)
}

fn enqueue_pair(
    left: &mpsc::Sender<(Vec<u8>, FramePoseMeta)>,
    right: &mpsc::Sender<(Vec<u8>, FramePoseMeta)>,
    pair: [Vec<u8>; 2],
    mut meta: FramePoseMeta,
    index: &mut u32,
) -> bool {
    let (Ok(lp), Ok(rp)) = (left.try_reserve(), right.try_reserve()) else {
        return false;
    };
    let [a, b] = pair;
    meta.frame_index = *index;
    *index = index.wrapping_add(1).max(1);
    lp.send((a, meta));
    rp.send((b, meta));
    true
}

pub(super) async fn receive(
    width: u32,
    height: u32,
    left: mpsc::Sender<(Vec<u8>, FramePoseMeta)>,
    right: mpsc::Sender<(Vec<u8>, FramePoseMeta)>,
    hub: Arc<VrTrackingHub>,
    mut stop: watch::Receiver<bool>,
) -> io::Result<()> {
    if !(1..=4096).contains(&width) || !(1..=4096).contains(&height) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "native OpenVR eye size exceeds 4096",
        ));
    }
    let path = frames_path();
    let listener = bind_local(&path).await?;
    let bound = std::fs::symlink_metadata(&path)?;
    let bytes = width as usize * height as usize * 4;
    let mut index = 1u32;
    let mut last_game = None;
    let mut displaying_home = false;
    let enabled = std::env::var("PICO_NATIVE_HOME").as_deref() != Ok("0");
    let mut home = Home::default();
    let office = if std::env::var("PICO_NATIVE_HOME").as_deref() == Ok("office") {
        match super::office::Office::start().await {
            Ok(office) => Some(office),
            Err(error) => {
                tracing::warn!(%error, "VR Office control unavailable; using normal Home");
                None
            }
        }
    } else {
        None
    };
    let mut tick = tokio::time::interval(Duration::from_nanos(1_000_000_000 / u64::from(FPS)));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tracing::info!(?path, width, height, "native OpenVR frames ready");
    while !*stop.borrow() {
        let (mut peer, _) = tokio::select! {
            biased;
            _ = stop.changed() => break,
            accepted = listener.accept() => match accepted { Ok(x) => x, Err(e) => {
                tracing::warn!(%e, "native OpenVR accept failed"); break;
            } },
            _ = tick.tick(), if enabled => {
                if !show_home(last_game, Instant::now()) || left.capacity() == 0 || right.capacity() == 0 {
                    continue;
                }
                let state = hub.snapshot();
                let meta = FramePoseMeta {
                    frame_index: 0,
                    pose: PoseHeader { orientation: state.hmd.orientation, position: state.hmd.position },
                    pose_ts: state.hmd.timestamp_ns,
                    capture_ns: super::session::now_ns(),
                    gaze: [0.5, 0.5],
                };
                let (panels, grants) = office.as_ref().map(|o| o.render_inputs()).unwrap_or_default();
                let Ok((next_home, pair)) = tokio::task::spawn_blocking(move || {
                    let pair = home.render(width as usize, height as usize, &state, &panels);
                    (home, pair)
                }).await else { break };
                home = next_home;
                let Some(pair) = pair else { continue };
                let submit = || !*stop.borrow() && enqueue_pair(&left, &right, pair, meta, &mut index);
                let sent = match &office {
                    Some(o) => o.admit(&grants, submit),
                    None => submit(),
                };
                if sent && !displaying_home {
                    displaying_home = true;
                    tracing::info!("native VR Home active");
                }
                continue;
            },
        };
        if !peer
            .peer_cred()
            .is_ok_and(|c| c.uid() == unsafe { libc::geteuid() })
        {
            continue;
        }
        let frame = tokio::select! {
            _ = stop.changed() => break,
            f = tokio::time::timeout(Duration::from_millis(150), async {
                let mut h = [0; HEADER];
                peer.read_exact(&mut h).await.ok()?;
                let meta = decode(&h,width,height)?;
                let mut a = vec![0;bytes]; let mut b = vec![0;bytes];
                peer.read_exact(&mut a).await.ok()?;
                peer.read_exact(&mut b).await.ok()?;
                Some((a,b,meta))
            }) => f.ok().flatten(),
        };
        let Some((a, b, meta)) = frame else {
            continue;
        };
        let capture_age = super::session::now_ns().saturating_sub(meta.capture_ns);
        if !(0..=150_000_000).contains(&capture_age) {
            continue;
        }
        last_game = Some(Instant::now());
        if enqueue_pair(&left, &right, [a, b], meta, &mut index) && displaying_home {
            displaying_home = false;
            tracing::info!("native OpenVR game took over VR Home");
        }
    }
    if std::fs::symlink_metadata(&path)
        .is_ok_and(|m| (m.dev(), m.ino()) == (bound.dev(), bound.ino()))
    {
        let _ = std::fs::remove_file(path);
    }
    Ok(())
}

#[cfg(test)]
mod home_tests {
    use super::*;

    #[test]
    fn native_home_and_game_share_atomic_eye_admission() {
        let (left, mut lrx) = mpsc::channel(1);
        let (right, mut rrx) = mpsc::channel(1);
        let frame = FramePoseMeta {
            frame_index: 0,
            pose: PoseHeader {
                orientation: [0., 0., 0., 1.],
                position: [0.; 3],
            },
            pose_ts: 1,
            capture_ns: 2,
            gaze: [0.5; 2],
        };
        let mut next = 1;
        assert!(enqueue_pair(
            &left,
            &right,
            [vec![1], vec![2]],
            frame,
            &mut next
        ));
        assert_eq!(lrx.try_recv().unwrap().1.frame_index, 1);
        assert!(!enqueue_pair(
            &left,
            &right,
            [vec![3], vec![4]],
            frame,
            &mut next
        ));
        assert!(lrx.try_recv().is_err());
        assert_eq!(rrx.try_recv().unwrap().1.frame_index, 1);
        assert!(enqueue_pair(
            &left,
            &right,
            [vec![3], vec![4]],
            frame,
            &mut next
        ));
        assert_eq!(rrx.try_recv().unwrap().1.frame_index, 2);
        // Mirror the full-right case: a full left eye cannot orphan a right.
        assert!(!enqueue_pair(
            &left,
            &right,
            [vec![5], vec![6]],
            frame,
            &mut next
        ));
        assert!(rrx.try_recv().is_err());
        assert_eq!(lrx.try_recv().unwrap().1.frame_index, 2);
        assert_eq!(next, 3);
    }

    #[test]
    fn native_home_yields_to_game_until_idle() {
        let now = Instant::now();
        assert!(show_home(None, now));
        assert!(!show_home(Some(now), now));
        assert!(!show_home(
            Some(now),
            now + GAME_IDLE - Duration::from_millis(1)
        ));
        assert!(show_home(Some(now), now + GAME_IDLE));
    }
}
