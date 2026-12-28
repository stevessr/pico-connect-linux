use std::fs::OpenOptions;

use super::*;

#[test]
fn bridge_abi_struct_sizes_match_cpp() {
    assert_eq!(std::mem::size_of::<BridgeHandData>(), 792);
    assert_eq!(std::mem::size_of::<BridgeBodyTrackerData>(), 64);
    assert_eq!(std::mem::size_of::<BridgeTrackingPacket>(), 2536);
    assert_eq!(BRIDGE_VERSION, 10);
    assert_eq!(std::mem::offset_of!(BridgeTrackingPacket, dp_relink_seq), 1980);
    assert_eq!(BridgeTrackingPacket::default().dp_relink_seq, 0);
    assert_eq!(std::mem::size_of::<EncodedEyePacketHeader>(), 104);
    assert_eq!(std::mem::size_of::<BridgeHapticPacket>(), 20);
    assert_eq!(std::mem::size_of::<ShmFrameHeader>(), 128);
    assert_eq!(std::mem::offset_of!(ShmFrameHeader, pose_rot), 56);
    assert_eq!(std::mem::offset_of!(ShmFrameHeader, pose_pos), 72);
    assert_eq!(std::mem::offset_of!(ShmFrameHeader, pose_flags), 84);
    assert_eq!(std::mem::offset_of!(ShmFrameHeader, pose_ts_ns), 88);
    assert_eq!(std::mem::size_of::<DmabufInitPacket>(), 56);
    assert_eq!(std::mem::offset_of!(DmabufInitPacket, modifier), 32);
    assert_eq!(std::mem::offset_of!(DmabufInitPacket, strides), 40);
    assert_eq!(std::mem::offset_of!(DmabufInitPacket, sizes), 48);
    assert_eq!(std::mem::size_of::<DmabufFramePacket>(), 96);
    assert_eq!(std::mem::offset_of!(DmabufFramePacket, pose_rot), 32);
    assert_eq!(std::mem::offset_of!(DmabufFramePacket, pose_pos), 48);
    assert_eq!(std::mem::offset_of!(DmabufFramePacket, left_gaze), 64);
    assert_eq!(std::mem::offset_of!(DmabufFramePacket, right_gaze), 72);
    assert_eq!(std::mem::offset_of!(DmabufFramePacket, pose_ts_ns), 80);
    assert_eq!(std::mem::offset_of!(DmabufFramePacket, capture_ts_ns), 88);
    assert_eq!(std::mem::size_of::<DmabufAckPacket>(), 16);
}

#[test]
fn dmabuf_seqpacket_init_frame_and_lease_ack_roundtrip() {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    let path = std::env::temp_dir().join(format!(
        "pico-dmabuf-test-{}.sock",
        uuid::Uuid::new_v4()
    ));
    let mut rx = SteamVrDmabufReceiver::bind(path.clone()).unwrap();
    assert!(path.exists());

    let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
    let client_raw = unsafe {
        libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0)
    };
    assert!(client_raw >= 0);
    let client = unsafe { OwnedFd::from_raw_fd(client_raw) };
    let mut sun: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    sun.sun_family = libc::AF_UNIX as libc::sa_family_t;
    unsafe {
        std::ptr::copy_nonoverlapping(
            c_path.as_ptr(),
            sun.sun_path.as_mut_ptr(),
            c_path.as_bytes_with_nul().len(),
        );
        assert_eq!(
            libc::connect(
                client.as_raw_fd(),
                (&sun as *const libc::sockaddr_un).cast(),
                std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
            ),
            0
        );
    }

    // Create two memfds simulating DMA-BUF slot fds
    let fds = [0, 1].map(|_| {
        let fd = unsafe { libc::memfd_create(c"pico-dmabuf-test".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0);
        unsafe { OwnedFd::from_raw_fd(fd) }
    });
    let raw_fds = [fds[0].as_raw_fd(), fds[1].as_raw_fd()];
    let init = DmabufInitPacket {
        magic: DMABUF_INIT_MAGIC,
        version: DMABUF_PROTOCOL_VERSION,
        generation: 7,
        slot_count: 2,
        width: 16,
        height: 8,
        drm_fourcc: u32::from_le_bytes(*b"AB24"),
        pad: 0,
        modifier: 0,
        strides: [64, 64],
        sizes: [512, 512],
    };
    let mut iov = libc::iovec {
        iov_base: (&init as *const DmabufInitPacket).cast_mut().cast(),
        iov_len: std::mem::size_of::<DmabufInitPacket>(),
    };
    const CTRL_LEN: usize = unsafe {
        libc::CMSG_SPACE((2 * std::mem::size_of::<libc::c_int>()) as u32)
    } as usize;
    #[repr(C, align(8))]
    struct Ctrl([u8; CTRL_LEN]);
    let mut ctrl = Ctrl([0u8; CTRL_LEN]);
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = ctrl.0.as_mut_ptr().cast();
    msg.msg_controllen = ctrl.0.len();
    unsafe {
        let chdr = libc::CMSG_FIRSTHDR(&msg);
        (*chdr).cmsg_level = libc::SOL_SOCKET;
        (*chdr).cmsg_type = libc::SCM_RIGHTS;
        (*chdr).cmsg_len = libc::CMSG_LEN((2 * std::mem::size_of::<libc::c_int>()) as u32) as usize;
        std::ptr::copy_nonoverlapping(
            raw_fds.as_ptr().cast::<u8>(),
            libc::CMSG_DATA(chdr),
            2 * std::mem::size_of::<libc::c_int>(),
        );
        assert_eq!(
            libc::sendmsg(client.as_raw_fd(), &msg, libc::MSG_NOSIGNAL),
            std::mem::size_of::<DmabufInitPacket>() as isize
        );
    }

    let rot = [0.0, 0.70710677, 0.0, 0.70710677];
    let pos = [0.2, 1.5, -0.3];
    let send_frame = |slot: u32, idx: u32| {
        let frame = DmabufFramePacket {
            magic: DMABUF_FRAME_MAGIC,
            generation: 7,
            slot,
            frame_index: idx,
            width: 16,
            height: 8,
            pose_flags: SHM_POSE_VALID,
            pad: 0,
            pose_rot: rot,
            pose_pos: pos,
            pad2: 0.0,
            left_gaze: [0.4, 0.6],
            right_gaze: [0.5, 0.5],
            pose_ts_ns: 123_456,
            capture_ts_ns: 789_012,
        };
        let rc = unsafe {
            libc::send(
                client.as_raw_fd(),
                (&frame as *const DmabufFramePacket).cast(),
                std::mem::size_of::<DmabufFramePacket>(),
                libc::MSG_NOSIGNAL,
            )
        };
        assert_eq!(rc, std::mem::size_of::<DmabufFramePacket>() as isize);
    };
    let recv_ack = || {
        let mut ack = DmabufAckPacket::default();
        let rc = unsafe {
            libc::recv(
                client.as_raw_fd(),
                (&mut ack as *mut DmabufAckPacket).cast(),
                std::mem::size_of::<DmabufAckPacket>(),
                0,
            )
        };
        assert_eq!(rc, std::mem::size_of::<DmabufAckPacket>() as isize);
        ack
    };

    // Frame 0: normal drop sends status = 0
    send_frame(0, 10);
    let f0 = rx.poll_next(500).expect("expected DMA-BUF frame 0");
    assert_eq!(f0.slot, 0);
    assert_eq!(f0.frame_index, 10);
    assert_eq!(f0.timestamp_ns, 789_012);
    assert_eq!(f0.left_gaze, [0.4, 0.6]);
    assert_eq!(
        f0.pose,
        Some(ShmFramePose {
            orientation: rot,
            position: pos,
            timestamp_ns: 123_456,
        })
    );
    drop(f0);
    let a0 = recv_ack();
    assert_eq!((a0.magic, a0.generation, a0.slot, a0.status), (DMABUF_ACK_MAGIC, 7, 0, 0));

    // Frame 1: mark_failed() sends status = 1 and marks receiver rejected
    send_frame(1, 11);
    let f1 = rx.poll_next(500).expect("expected DMA-BUF frame 1");
    f1.lease.mark_failed();
    drop(f1);
    let a1 = recv_ack();
    assert_eq!((a1.magic, a1.generation, a1.slot, a1.status), (DMABUF_ACK_MAGIC, 7, 1, 1));
    assert!(rx.poll_next(50).is_none());
    assert!(rx.was_rejected());

    drop(rx);
    assert!(!path.exists());
}

#[test]
fn dmabuf_seqpacket_stacked_nv12_and_sync_fd_roundtrip() {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let path = std::env::temp_dir().join(format!(
        "pico-dmabuf-nv12-test-{}.sock",
        uuid::Uuid::new_v4()
    ));
    let mut rx = SteamVrDmabufReceiver::bind(path.clone()).unwrap();
    let client_raw = unsafe {
        libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0)
    };
    assert!(client_raw >= 0);
    let client = unsafe { OwnedFd::from_raw_fd(client_raw) };
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as u16;
    let bytes = path.as_os_str().as_encoded_bytes();
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), addr.sun_path.as_mut_ptr().cast(), bytes.len());
        assert_eq!(
            libc::connect(
                client.as_raw_fd(),
                (&addr as *const libc::sockaddr_un).cast(),
                std::mem::size_of::<libc::sockaddr_un>() as u32
            ),
            0
        );
    }
    let slot_fds = [0, 1].map(|_| unsafe {
        OwnedFd::from_raw_fd(libc::memfd_create(c"pico-nv12-slot".as_ptr(), libc::MFD_CLOEXEC))
    });
    let init = DmabufInitPacket {
        magic: DMABUF_INIT_MAGIC,
        version: DMABUF_PROTOCOL_VERSION,
        generation: 9,
        slot_count: 2,
        width: 256,
        height: 64,
        drm_fourcc: DRM_FORMAT_NV12,
        pad: DMABUF_INIT_FLAG_STACKED_NV12 | DMABUF_INIT_FLAG_SYNC_FD,
        modifier: 0,
        strides: [128, 128],
        sizes: [128 * 64 * 3, 128 * 64 * 3],
    };
    let send_with_fds = |ptr: *const u8, len: usize, fds: &[i32]| {
        let mut iov = libc::iovec { iov_base: ptr.cast_mut().cast(), iov_len: len };
        let cmsg_len = unsafe { libc::CMSG_SPACE((fds.len() * std::mem::size_of::<libc::c_int>()) as u32) } as usize;
        let mut ctrl = vec![0u8; cmsg_len];
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = ctrl.as_mut_ptr().cast();
        msg.msg_controllen = ctrl.len();
        unsafe {
            let chdr = libc::CMSG_FIRSTHDR(&msg);
            (*chdr).cmsg_level = libc::SOL_SOCKET;
            (*chdr).cmsg_type = libc::SCM_RIGHTS;
            (*chdr).cmsg_len = libc::CMSG_LEN((fds.len() * std::mem::size_of::<libc::c_int>()) as u32) as usize;
            std::ptr::copy_nonoverlapping(
                fds.as_ptr().cast::<u8>(),
                libc::CMSG_DATA(chdr),
                fds.len() * std::mem::size_of::<libc::c_int>(),
            );
            assert_eq!(libc::sendmsg(client.as_raw_fd(), &msg, libc::MSG_NOSIGNAL), len as isize);
        }
    };
    send_with_fds(
        (&init as *const DmabufInitPacket).cast(),
        std::mem::size_of::<DmabufInitPacket>(),
        &[slot_fds[0].as_raw_fd(), slot_fds[1].as_raw_fd()],
    );
    let fake_sync = unsafe {
        OwnedFd::from_raw_fd(libc::memfd_create(c"pico-sync-fd".as_ptr(), libc::MFD_CLOEXEC))
    };
    let frame = DmabufFramePacket {
        magic: DMABUF_FRAME_MAGIC,
        generation: 9,
        slot: 1,
        frame_index: 42,
        width: 256,
        height: 64,
        ..Default::default()
    };
    send_with_fds(
        (&frame as *const DmabufFramePacket).cast(),
        std::mem::size_of::<DmabufFramePacket>(),
        &[fake_sync.as_raw_fd()],
    );
    let got = rx.poll_next(500).expect("expected NV12 DMA-BUF frame");
    assert_eq!(got.set.drm_fourcc, DRM_FORMAT_NV12);
    assert_eq!(got.set.flags, DMABUF_INIT_FLAG_STACKED_NV12 | DMABUF_INIT_FLAG_SYNC_FD);
    assert!(got.sync_fd.is_some());
    drop(got);
    drop(rx);
    assert!(!path.exists());
}

#[test]
fn shm_reader_extracts_render_time_pose_and_falls_back_on_v1() {
    use std::os::unix::fs::FileExt;
    let path = std::env::temp_dir().join(format!(
        "pico-shm-pose-test-{}.bin",
        uuid::Uuid::new_v4()
    ));
    let mut reader = SteamVrShmReader::open_path(&path).unwrap();
    let writer = OpenOptions::new().write(true).open(&path).unwrap();

    let write_header = |seq: u64, version: u32, rot: [f32; 4], pos: [f32; 3], flags: u32, ts: i64| {
        writer.write_all_at(&SHM_MAGIC.to_ne_bytes(), 0).unwrap();
        writer.write_all_at(&version.to_ne_bytes(), 4).unwrap();
        writer.write_all_at(&8u32.to_ne_bytes(), 16).unwrap(); // width
        writer.write_all_at(&4u32.to_ne_bytes(), 20).unwrap(); // height
        writer.write_all_at(&32u32.to_ne_bytes(), 24).unwrap(); // stride
        writer.write_all_at(&1u32.to_ne_bytes(), 28).unwrap(); // RGBA8
        for (i, v) in rot.iter().enumerate() {
            writer.write_all_at(&v.to_ne_bytes(), 56 + (i as u64) * 4).unwrap();
        }
        for (i, v) in pos.iter().enumerate() {
            writer.write_all_at(&v.to_ne_bytes(), 72 + (i as u64) * 4).unwrap();
        }
        writer.write_all_at(&flags.to_ne_bytes(), 84).unwrap();
        writer.write_all_at(&ts.to_ne_bytes(), 88).unwrap();
        writer.write_all_at(&seq.to_ne_bytes(), 8).unwrap();
    };

    // v2 valid pose
    let rot = [0.0, 0.70710677, 0.0, 0.70710677];
    let pos = [0.1, 1.65, -0.25];
    write_header(2, 2, rot, pos, SHM_POSE_VALID, 987_654_321);
    let (_, _, _, _, _, pose) = reader.try_read_stereo_rgba(4, 4).unwrap();
    assert_eq!(
        pose,
        Some(ShmFramePose {
            orientation: rot,
            position: pos,
            timestamp_ns: 987_654_321,
        })
    );

    // v2 with flag cleared -> None
    write_header(4, 2, rot, pos, 0, 987_654_321);
    assert_eq!(reader.try_read_stereo_rgba(4, 4).unwrap().5, None);

    // v2 with invalid quaternion norm -> None
    write_header(6, 2, [0.0; 4], pos, SHM_POSE_VALID, 987_654_321);
    assert_eq!(reader.try_read_stereo_rgba(4, 4).unwrap().5, None);

    // v1 legacy header -> None
    write_header(8, 1, rot, pos, SHM_POSE_VALID, 987_654_321);
    assert_eq!(reader.try_read_stereo_rgba(4, 4).unwrap().5, None);

    // Reuse the same two allocations across exact-size RGBA and scaled BGRA,
    // and ensure an unconsumed/duplicate sequence does not modify them.
    let mut left = vec![0xaau8; 64];
    let mut right = vec![0xbbu8; 64];
    let (lp, rp) = (left.as_ptr(), right.as_ptr());
    let mut pixels = Vec::new();
    for y in 0..4u8 {
        for x in 0..8u8 { pixels.extend_from_slice(&[x, y, 50, 90]); }
    }
    writer.write_all_at(&pixels, SHM_HEADER_SIZE as u64).unwrap();
    write_header(10, 2, rot, pos, SHM_POSE_VALID, 987_654_321);
    assert!(reader.try_read_stereo_rgba_into(4, 4, &mut left, &mut right).is_some());
    for y in 0..4usize {
        assert_eq!(&left[y*16..(y+1)*16], &pixels[y*32..y*32+16]);
        assert_eq!(&right[y*16..(y+1)*16], &pixels[y*32+16..(y+1)*32]);
    }
    assert_eq!((lp, rp), (left.as_ptr(), right.as_ptr()));
    let last = left.clone();
    assert!(reader.try_read_stereo_rgba_into(4, 4, &mut left, &mut right).is_none());
    assert_eq!(left, last);
    write_header(12, 2, rot, pos, SHM_POSE_VALID, 987_654_321);
    writer.write_all_at(&2u32.to_ne_bytes(), 28).unwrap(); // BGRA8
    assert!(reader.try_read_stereo_rgba_into(2, 2, &mut left, &mut right).is_some());
    assert_eq!(left, [50,0,0,255, 50,0,2,255, 50,2,0,255, 50,2,2,255]);
    assert_eq!(right, [50,0,4,255, 50,0,6,255, 50,2,4,255, 50,2,6,255]);
    assert_eq!((lp, rp), (left.as_ptr(), right.as_ptr()));

    drop(writer);
    drop(reader);
    let _ = std::fs::remove_file(&path);
}
