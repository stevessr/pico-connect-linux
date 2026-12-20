//! Stand-in for `pico-kms-fd` to test the HDR capture without CAP_SYS_ADMIN: allocates its own
//! DRM dumb buffer (AB30, PQ / BT.2020), paints known patches into it and serves it on fd 3 with
//! the same protocol. A buffer the process created itself can be exported unprivileged.
//!
//!   PICO_KMS_FAKE_CARD=/dev/dri/card0 picokmssrc helper=target/debug/examples/kms_fake_helper ...
//!
//! `PICO_KMS_FAKE_CURSOR=1` adds a cursor plane (left half opaque white, right half clear).
//! With `--patches [MIN MAX [sdr]]` it prints the patch grid instead: `row col x y r g b` (linear
//! BT.2020 nits), mapped for the headset with that calibration when given.

use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};

use drm::buffer::DrmFourcc;
use drm::control::Device as ControlDevice;
use pico_connect_linux::desktop::capture::pq_encode;
use pico_connect_linux::desktop::hdr::{DesktopHdr, map_for_headset, sdr_for_headset};
use pico_connect_linux::desktop::kms_wire::{Frame, Plane, REQUEST_FRAME, fourcc};

struct Card(File);
impl AsFd for Card {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
impl drm::Device for Card {}
impl ControlDevice for Card {}

const W: u32 = 1920;
const H: u32 = 1080;
const COLS: u32 = 12;
const ROWS: u32 = 3;
const LEVELS: [f64; 12] = [
    0.0, 5.0, 50.0, 100.0, 203.0, 300.0, 400.0, 600.0, 1000.0, 2000.0, 4000.0, 10000.0,
];

/// The cursor: 64x64 ARGB8888 at (CURSOR_X, CURSOR_Y) on the black patch, its left half opaque
/// white and its right half transparent.
pub const CURSOR_X: i32 = 8;
pub const CURSOR_Y: i32 = 40;
const CURSOR: u32 = 64;

/// Linear BT.2020 RGB (nits) of patch (row, col): greys, a muted orange at the same
/// luminances, then pure primaries at 203 and 1000 nits.
pub fn patch(row: u32, col: u32) -> [f64; 3] {
    let n = LEVELS[col as usize];
    match row {
        0 => [n; 3],
        1 => {
            let c = [1.0, 0.6, 0.35];
            let k = n / (0.2627 * c[0] + 0.6780 * c[1] + 0.0593 * c[2]);
            // PQ stops at 10000 nits: brighter is not the same colour any more.
            c.map(|v| (v * k).min(10000.0))
        }
        _ => {
            let n = if col < 6 { 203.0 } else { 1000.0 };
            let mut v = [0.0; 3];
            v[(col % 3) as usize] = n;
            v
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--patches") {
        // Optional calibration: `--patches MIN MAX [sdr]` prints what the capture should send:
        // linear nits for HDR10, sRGB code values (0..=255) for the SDR output.
        let cal = args.get(i + 2).map(|max| DesktopHdr {
            min_nits: args[i + 1].parse().unwrap(),
            max_nits: max.parse().unwrap(),
            ..Default::default()
        });
        let sdr = args.get(i + 3).is_some_and(|a| a == "sdr");
        for row in 0..ROWS {
            for col in 0..COLS {
                let (x, y) = (col * W / COLS + W / COLS / 2, row * H / ROWS + H / ROWS / 2);
                let mut v = patch(row, col);
                match cal {
                    Some(cal) if sdr => v = sdr_for_headset(v, cal).map(|c| c * 255.0),
                    Some(cal) => v = map_for_headset(v, cal),
                    None => {}
                }
                println!("{row} {col} {x} {y} {} {} {}", v[0], v[1], v[2]);
            }
        }
        return;
    }
    let path = std::env::var("PICO_KMS_FAKE_CARD").unwrap_or_else(|_| "/dev/dri/card0".into());
    let card = Card(
        File::options()
            .read(true)
            .write(true)
            .open(&path)
            .expect("open card"),
    );
    let mut db = card
        .create_dumb_buffer((W, H), DrmFourcc::Abgr2101010, 32)
        .expect("dumb buffer");
    let pitch = drm::buffer::Buffer::pitch(&db);
    {
        let mut map = card.map_dumb_buffer(&mut db).expect("map");
        for y in 0..H {
            for x in 0..W {
                let (row, col) = (y * ROWS / H, x * COLS / W);
                let [r, g, b] = patch(row, col).map(|n| (pq_encode(n) * 1023.0).round() as u32);
                let px = r | (g << 10) | (b << 20) | (3 << 30);
                let i = (y * pitch + x * 4) as usize;
                map[i..i + 4].copy_from_slice(&px.to_le_bytes());
            }
        }
    }
    let handle = drm::buffer::Buffer::handle(&db);
    let mut cursor_db = card
        .create_dumb_buffer((CURSOR, CURSOR), DrmFourcc::Argb8888, 32)
        .expect("cursor buffer");
    let cursor_pitch = drm::buffer::Buffer::pitch(&cursor_db);
    {
        let mut map = card.map_dumb_buffer(&mut cursor_db).expect("map cursor");
        for y in 0..CURSOR {
            for x in 0..CURSOR {
                let px: u32 = if x < CURSOR / 2 { 0xffff_ffff } else { 0 };
                let i = (y * cursor_pitch + x * 4) as usize;
                map[i..i + 4].copy_from_slice(&px.to_le_bytes());
            }
        }
    }
    let cursor_handle = drm::buffer::Buffer::handle(&cursor_db);
    let cursor = Plane {
        fb_id: 2,
        width: CURSOR,
        height: CURSOR,
        fourcc: fourcc(b"AR24"),
        modifier: 0,
        pitch: cursor_pitch,
        offset: 0,
        src: [0, 0, CURSOR << 16, CURSOR << 16],
        crtc: [CURSOR_X, CURSOR_Y, CURSOR as i32, CURSOR as i32],
        blend: 0,
        inode: 2,
    };
    let with_cursor = std::env::var_os("PICO_KMS_FAKE_CURSOR").is_some();
    let plane = Plane {
        fb_id: 1,
        width: W,
        height: H,
        fourcc: fourcc(b"AB30"),
        modifier: 0,
        pitch,
        offset: 0,
        src: [0, 0, W << 16, H << 16],
        crtc: [0, 0, W as i32, H as i32],
        blend: 0,
        inode: 1,
    };
    let frame = Frame {
        mode_w: W,
        mode_h: H,
        primary: Some(plane),
        cursor: with_cursor.then_some(cursor),
    };
    let bytes = frame.encode();
    loop {
        let mut req = [0u8; 16];
        let n = unsafe { libc::recv(3, req.as_mut_ptr() as *mut libc::c_void, 16, 0) };
        if n <= 0 {
            return;
        }
        if req[0] != REQUEST_FRAME {
            continue;
        }
        let flags = (libc::O_CLOEXEC | libc::O_RDWR) as u32;
        let mut fds: Vec<OwnedFd> = vec![card.buffer_to_prime_fd(handle, flags).expect("export")];
        if with_cursor {
            fds.push(
                card.buffer_to_prime_fd(cursor_handle, flags)
                    .expect("export cursor"),
            );
        }
        send(
            3,
            &bytes,
            &fds.iter().map(|f| f.as_raw_fd()).collect::<Vec<_>>(),
        );
    }
}

fn send(sock: RawFd, bytes: &[u8], fds: &[RawFd]) {
    let n = (fds.len() * 4) as u32;
    let mut iov = libc::iovec {
        iov_base: bytes.as_ptr() as *mut libc::c_void,
        iov_len: bytes.len(),
    };
    let space = unsafe { libc::CMSG_SPACE(n) } as usize;
    let mut control = vec![0u8; space];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = space as _;
    unsafe {
        let c = libc::CMSG_FIRSTHDR(&msg);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(n) as _;
        std::ptr::copy_nonoverlapping(fds.as_ptr() as *const u8, libc::CMSG_DATA(c), n as usize);
        libc::sendmsg(sock, &msg, libc::MSG_NOSIGNAL);
    }
}
