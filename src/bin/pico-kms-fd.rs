//! pico-kms-fd: export what a physical monitor is scanning out, for the HDR desktop capture.
//!
//! KWin's ScreenCast only gives 8-bit SDR frames. With HDR on, the monitor's primary plane holds
//! the composited desktop as a PQ / BT.2020 signal (FP16 or 10-bit), so the HDR desktop is read
//! from there. Getting another client's framebuffer handles needs CAP_SYS_ADMIN, so this helper
//! is the only part that runs with it (a file capability or the NixOS wrapper) and it stays
//! small: libdrm-style ioctls, a socket, nothing that loads plugins or reads the environment.
//! It never executes anything, and clears the ambient capabilities a wrapper may have raised.
//!
//!   pico-kms-fd --connector HDMI-A-1 --info    describe the output (key=value lines)
//!   pico-kms-fd --connector HDMI-A-1           serve frames on the SOCK_SEQPACKET socket at fd 3
//!
//! Each request byte is answered with the primary plane's and the cursor plane's current
//! buffers as read-only DMA-BUFs (`src/desktop/kms_wire.rs`).

#[path = "../desktop/kms_wire.rs"]
#[allow(dead_code)]
mod kms_wire;

use std::collections::HashMap;
use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::process::ExitCode;

use drm::Device as _;
use drm::control::{Device as ControlDevice, connector, crtc, framebuffer, plane, property};

use kms_wire::{Frame, Plane, REQUEST_FRAME};

const SOCKET_FD: RawFd = 3;
const PLANE_TYPE_PRIMARY: u64 = 1;
const PLANE_TYPE_CURSOR: u64 = 2;

struct Card(File);

impl AsFd for Card {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
impl drm::Device for Card {}
impl ControlDevice for Card {}

#[derive(Clone, Copy, Default)]
struct PlanePropIds {
    fb_id: Option<property::Handle>,
    crtc_id: Option<property::Handle>,
    src_x: Option<property::Handle>,
    src_y: Option<property::Handle>,
    src_w: Option<property::Handle>,
    src_h: Option<property::Handle>,
    crtc_x: Option<property::Handle>,
    crtc_y: Option<property::Handle>,
    crtc_w: Option<property::Handle>,
    crtc_h: Option<property::Handle>,
    blend: Option<property::Handle>,
}

#[derive(Clone, Copy)]
struct CachedPlane {
    handle: plane::Handle,
    props: PlanePropIds,
}

struct FrameFds {
    slots: [Option<OwnedFd>; 2],
    len: usize,
}

impl FrameFds {
    fn new() -> Self {
        Self {
            slots: [None, None],
            len: 0,
        }
    }

    fn push(&mut self, fd: OwnedFd) {
        if self.len < self.slots.len() {
            self.slots[self.len] = Some(fd);
            self.len += 1;
        }
    }

    fn raw_fds(&self) -> ([RawFd; 2], usize) {
        let mut raw = [0 as RawFd; 2];
        for i in 0..self.len {
            raw[i] = self.slots[i].as_ref().unwrap().as_raw_fd();
        }
        (raw, self.len)
    }
}

struct Output {
    card: Card,
    path: String,
    connector: connector::Handle,
    crtc: crtc::Handle,
    mode: (u32, u32, u32),
    primary: CachedPlane,
    /// Cursor planes that can show on this CRTC.
    cursors: Vec<CachedPlane>,
    names: HashMap<property::Handle, String>,
    /// The kernel hid the buffer handles: no CAP_SYS_ADMIN.
    no_permission: bool,
}

impl Output {
    fn prop_name(&mut self, id: property::Handle) -> Option<&str> {
        if !self.names.contains_key(&id)
            && let Ok(info) = self.card.get_property(id)
        {
            let name = info.name().to_string_lossy().into_owned();
            self.names.insert(id, name);
        }
        self.names.get(&id).map(String::as_str)
    }

    /// Cold-path helper (startup / `--info` / `--check`) returning a name->value map.
    fn props<H: drm::control::ResourceHandle>(&mut self, h: H) -> HashMap<String, u64> {
        let Ok(set) = self.card.get_properties(h) else {
            return HashMap::new();
        };
        let mut out = HashMap::new();
        for (&id, &val) in set.iter() {
            if let Some(name) = self.prop_name(id) {
                out.insert(name.to_owned(), val);
            }
        }
        out
    }

    /// Resolve a plane's hot-path property IDs and `type` once at startup.
    fn inspect_plane(&mut self, h: plane::Handle) -> (u64, PlanePropIds) {
        let Ok(set) = self.card.get_properties(h) else {
            return (u64::MAX, PlanePropIds::default());
        };
        let mut kind = u64::MAX;
        let mut ids = PlanePropIds::default();
        for (&id, &val) in set.iter() {
            match self.prop_name(id) {
                Some("type") => kind = val,
                Some("FB_ID") => ids.fb_id = Some(id),
                Some("CRTC_ID") => ids.crtc_id = Some(id),
                Some("SRC_X") => ids.src_x = Some(id),
                Some("SRC_Y") => ids.src_y = Some(id),
                Some("SRC_W") => ids.src_w = Some(id),
                Some("SRC_H") => ids.src_h = Some(id),
                Some("CRTC_X") => ids.crtc_x = Some(id),
                Some("CRTC_Y") => ids.crtc_y = Some(id),
                Some("CRTC_W") => ids.crtc_w = Some(id),
                Some("CRTC_H") => ids.crtc_h = Some(id),
                Some("pixel blend mode") => ids.blend = Some(id),
                _ => {}
            }
        }
        (kind, ids)
    }

    /// The plane's current buffer as a read-only DMA-BUF, with its layout and placement.
    fn export(&mut self, plane: CachedPlane) -> Option<(Plane, OwnedFd)> {
        let set = self.card.get_properties(plane.handle).ok()?;
        let p = plane.props;
        let mut fb_id = None;
        let mut crtc_id = 0u32;
        let mut src = [0u32; 4];
        let mut crtc = [0i32; 4];
        let mut blend = 0u32;
        for (&id, &val) in set.iter() {
            let opt = Some(id);
            if opt == p.fb_id {
                fb_id = Some(val as u32);
            } else if opt == p.crtc_id {
                crtc_id = val as u32;
            } else if opt == p.src_x {
                src[0] = val as u32;
            } else if opt == p.src_y {
                src[1] = val as u32;
            } else if opt == p.src_w {
                src[2] = val as u32;
            } else if opt == p.src_h {
                src[3] = val as u32;
            } else if opt == p.crtc_x {
                crtc[0] = val as i64 as i32;
            } else if opt == p.crtc_y {
                crtc[1] = val as i64 as i32;
            } else if opt == p.crtc_w {
                crtc[2] = val as u32 as i32;
            } else if opt == p.crtc_h {
                crtc[3] = val as u32 as i32;
            } else if opt == p.blend {
                blend = val as u32;
            }
        }
        let fb_id = fb_id?;
        if fb_id == 0 || crtc_id != u32::from(self.crtc) {
            return None;
        }
        let fb_handle = framebuffer::Handle::from(std::num::NonZeroU32::new(fb_id)?);
        let fb = self.card.get_planar_framebuffer(fb_handle).ok()?;
        let buffers = fb.buffers();
        let close = |card: &Card| {
            let mut seen = [None; 4];
            let mut seen_len = 0usize;
            for b in buffers.into_iter().flatten() {
                if !seen[..seen_len].contains(&Some(b)) {
                    let _ = card.close_buffer(b);
                    if seen_len < seen.len() {
                        seen[seen_len] = Some(b);
                        seen_len += 1;
                    }
                }
            }
        };
        let Some(handle) = buffers[0] else {
            self.no_permission = true;
            return None;
        };
        // Only single-buffer layouts (every RGB scanout format).
        if buffers[1..].iter().flatten().any(|&b| b != handle) {
            close(&self.card);
            return None;
        }
        let exported = self
            .card
            .buffer_to_prime_fd(handle, (libc::O_CLOEXEC | libc::O_RDONLY) as u32);
        close(&self.card);
        let fd = exported.ok()?;
        let inode = inode_of(fd.as_raw_fd());
        let (w, h) = fb.size();
        let info = Plane {
            fb_id,
            width: w,
            height: h,
            fourcc: fb.pixel_format() as u32,
            modifier: fb.modifier().map_or(0, u64::from),
            pitch: fb.pitches()[0],
            offset: fb.offsets()[0],
            src,
            crtc,
            blend,
            inode,
        };
        Some((info, fd))
    }

    fn frame(&mut self) -> (Frame, FrameFds) {
        let mut frame = Frame {
            mode_w: self.mode.0,
            mode_h: self.mode.1,
            ..Default::default()
        };
        let mut fds = FrameFds::new();
        if let Some((p, fd)) = self.export(self.primary) {
            frame.primary = Some(p);
            fds.push(fd);
        }
        for i in 0..self.cursors.len() {
            let c = self.cursors[i];
            if let Some((p, fd)) = self.export(c) {
                frame.cursor = Some(p);
                fds.push(fd);
                break;
            }
        }
        (frame, fds)
    }
}

fn inode_of(fd: RawFd) -> u64 {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fstat writes into `st` only.
    if unsafe { libc::fstat(fd, &mut st) } == 0 {
        st.st_ino
    } else {
        0
    }
}

/// The connector called `name` (kernel / KWin naming: HDMI-A-1, DP-2) that is lit, on any card.
fn find_output(name: &str) -> Result<Output, String> {
    for n in 0..16 {
        let path = format!("/dev/dri/card{n}");
        let Ok(file) = File::options().read(true).write(true).open(&path) else {
            continue;
        };
        let card = Card(file);
        let _ = card.set_client_capability(drm::ClientCapability::UniversalPlanes, true);
        let _ = card.set_client_capability(drm::ClientCapability::Atomic, true);
        let Ok(res) = card.resource_handles() else {
            continue;
        };
        for &c in res.connectors() {
            let Ok(info) = card.get_connector(c, false) else {
                continue;
            };
            if info.to_string() != name {
                continue;
            }
            let crtc = info
                .current_encoder()
                .and_then(|e| card.get_encoder(e).ok())
                .and_then(|e| e.crtc())
                .ok_or_else(|| format!("{name} is not lit"))?;
            let ci = card.get_crtc(crtc).map_err(|e| format!("crtc: {e}"))?;
            let mode = ci
                .mode()
                .map(|m| {
                    let (w, h) = m.size();
                    (u32::from(w), u32::from(h), m.vrefresh())
                })
                .unwrap_or_default();
            let mut out = Output {
                card,
                path: path.clone(),
                connector: c,
                crtc,
                mode,
                primary: CachedPlane {
                    handle: plane::Handle::from(std::num::NonZeroU32::new(1).unwrap()),
                    props: PlanePropIds::default(),
                },
                cursors: Vec::new(),
                names: HashMap::new(),
                no_permission: false,
            };
            let crtc_index = res.crtcs().iter().position(|&x| x == crtc);
            let planes = out
                .card
                .plane_handles()
                .map_err(|e| format!("planes: {e}"))?;
            let mut primary = None;
            for p in planes {
                let Ok(pi) = out.card.get_plane(p) else {
                    continue;
                };
                let (kind, props) = out.inspect_plane(p);
                let possible = crtc_index.is_some_and(|i| {
                    res.filter_crtcs(pi.possible_crtcs())
                        .contains(&res.crtcs()[i])
                });
                let cached = CachedPlane { handle: p, props };
                if kind == PLANE_TYPE_PRIMARY && pi.crtc() == Some(crtc) {
                    primary = Some(cached);
                } else if kind == PLANE_TYPE_CURSOR && possible {
                    // The one on this CRTC first.
                    if pi.crtc() == Some(crtc) {
                        out.cursors.insert(0, cached);
                    } else {
                        out.cursors.push(cached);
                    }
                }
            }
            out.primary = primary.ok_or_else(|| format!("no primary plane on {name}"))?;
            return Ok(out);
        }
    }
    Err(format!("connector {name} not found"))
}

/// Names of the connectors that are lit, on every card.
fn lit_connectors() -> Vec<String> {
    let mut names = Vec::new();
    for n in 0..16 {
        let Ok(file) = File::options()
            .read(true)
            .write(true)
            .open(format!("/dev/dri/card{n}"))
        else {
            continue;
        };
        let card = Card(file);
        let Ok(res) = card.resource_handles() else {
            continue;
        };
        for &c in res.connectors() {
            if let Ok(info) = card.get_connector(c, false)
                && info.state() == connector::State::Connected
                && info
                    .current_encoder()
                    .and_then(|e| card.get_encoder(e).ok())
                    .and_then(|e| e.crtc())
                    .is_some()
            {
                names.push(info.to_string());
            }
        }
    }
    names
}

/// The `hdr_eotf` the connector's HDR_OUTPUT_METADATA asks for (2 = PQ), 0 without one.
fn hdr_eotf(o: &mut Output) -> u8 {
    let connector = o.connector;
    let blob = o
        .props(connector)
        .get("HDR_OUTPUT_METADATA")
        .copied()
        .unwrap_or(0);
    if blob == 0 {
        return 0;
    }
    o.card
        .get_property_blob(blob)
        .ok()
        .filter(|d| d.len() >= 30)
        .map_or(0, |d| d[4])
}

/// `--check`: whether scanout buffers can be read at all, then one line per lit monitor.
/// Exit 3 when the helper lacks the capability.
fn check() -> ExitCode {
    let mut outputs = Vec::new();
    let mut any_ok = false;
    let mut no_permission = false;
    for name in lit_connectors() {
        let Ok(mut o) = find_output(&name) else {
            continue;
        };
        let primary = o.primary;
        let (capture, format) = match o.export(primary) {
            Some((p, _fd)) => {
                any_ok = true;
                ("ok", kms_wire::fourcc_name(p.fourcc))
            }
            None if o.no_permission => {
                no_permission = true;
                ("no-permission", String::new())
            }
            None => ("no-framebuffer", String::new()),
        };
        let eotf = hdr_eotf(&mut o);
        outputs.push(format!(
            "output={name} capture={capture} fb_format={format} hdr_eotf={eotf}"
        ));
    }
    let overall = if any_ok {
        "ok"
    } else if no_permission {
        "no-permission"
    } else {
        "no-framebuffer"
    };
    println!("capture={overall}");
    for line in outputs {
        println!("{line}");
    }
    if overall == "no-permission" {
        ExitCode::from(3)
    } else {
        ExitCode::SUCCESS
    }
}

fn print_info(o: &mut Output, name: &str) {
    println!("connector={name}");
    println!("card={}", o.path);
    println!("mode={}x{}@{}", o.mode.0, o.mode.1, o.mode.2);
    let primary = o.primary;
    match o.export(primary) {
        Some((p, _fd)) => {
            println!("fb_size={}x{}", p.width, p.height);
            println!("fb_format={}", kms_wire::fourcc_name(p.fourcc));
            println!("fb_modifier=0x{:016x}", p.modifier);
            println!("capture=ok");
        }
        None if o.no_permission => {
            // The layout is visible without the capability, only the handles are not.
            let fb = o
                .props(primary.handle)
                .get("FB_ID")
                .and_then(|&id| std::num::NonZeroU32::new(id as u32))
                .and_then(|id| {
                    o.card
                        .get_planar_framebuffer(framebuffer::Handle::from(id))
                        .ok()
                });
            if let Some(fb) = fb {
                println!(
                    "fb_format={}",
                    kms_wire::fourcc_name(fb.pixel_format() as u32)
                );
            }
            println!("capture=no-permission");
        }
        None => println!("capture=no-framebuffer"),
    }
    let cursors = o.cursors.clone();
    if let Some((c, _fd)) = cursors.into_iter().find_map(|c| o.export(c)) {
        println!("cursor_format={}", kms_wire::fourcc_name(c.fourcc));
    }
    let connector = o.connector;
    let props = o.props(connector);
    let blob = props.get("HDR_OUTPUT_METADATA").copied().unwrap_or(0);
    let data = if blob != 0 {
        o.card.get_property_blob(blob).unwrap_or_default()
    } else {
        Vec::new()
    };
    // struct hdr_output_metadata: u32 type, then hdr_metadata_infoframe { u8 eotf, u8 type,
    // u16 primaries[6], u16 white[2], u16 max_mastering, u16 min_mastering, u16 max_cll,
    // u16 max_fall }.
    if data.len() >= 30 {
        let u16_at = |i: usize| u16::from_le_bytes([data[i], data[i + 1]]);
        println!("hdr_eotf={}", data[4]);
        println!("hdr_max_mastering_nits={}", u16_at(22));
        println!("hdr_max_cll={}", u16_at(26));
        println!("hdr_max_fall={}", u16_at(28));
    } else {
        println!("hdr_eotf=0");
    }
}

const CTRL_SPACE: usize =
    unsafe { libc::CMSG_SPACE((2 * std::mem::size_of::<RawFd>()) as u32) } as usize;

#[repr(C, align(8))]
struct CtrlBuf([u8; CTRL_SPACE]);

/// Send `frame` with its file descriptors as one message.
fn send_frame(sock: RawFd, frame: &Frame, fds: &FrameFds) -> std::io::Result<()> {
    let bytes = frame.encode();
    let mut iov = libc::iovec {
        iov_base: bytes.as_ptr() as *mut libc::c_void,
        iov_len: bytes.len(),
    };
    let (raw, raw_len) = fds.raw_fds();
    let fd_bytes = raw_len * std::mem::size_of::<RawFd>();
    // SAFETY: CMSG_SPACE only computes a size.
    let space = unsafe { libc::CMSG_SPACE(fd_bytes as u32) } as usize;
    let mut control = CtrlBuf([0u8; CTRL_SPACE]);
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    if raw_len > 0 {
        debug_assert!(space <= control.0.len());
        msg.msg_control = control.0.as_mut_ptr() as *mut libc::c_void;
        msg.msg_controllen = space as _;
        // SAFETY: `control` is aligned and at least `space` bytes for `raw_len` descriptors.
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(fd_bytes as u32) as _;
            std::ptr::copy_nonoverlapping(
                raw.as_ptr() as *const u8,
                libc::CMSG_DATA(cmsg),
                fd_bytes,
            );
        }
    }
    // SAFETY: `msg` points at live buffers.
    if unsafe { libc::sendmsg(sock, &msg, libc::MSG_NOSIGNAL) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn serve(o: &mut Output) -> ExitCode {
    loop {
        let mut req = [0u8; 16];
        // SAFETY: reads into `req`.
        let n = unsafe {
            libc::recv(
                SOCKET_FD,
                req.as_mut_ptr() as *mut libc::c_void,
                req.len(),
                0,
            )
        };
        if n <= 0 {
            // The capture closed the socket.
            return ExitCode::SUCCESS;
        }
        if req[0] != REQUEST_FRAME {
            continue;
        }
        let (frame, fds) = o.frame();
        if o.no_permission {
            eprintln!("pico-kms-fd: no buffer handle (CAP_SYS_ADMIN is needed)");
            return ExitCode::from(3);
        }
        if let Err(e) = send_frame(SOCKET_FD, &frame, &fds) {
            eprintln!("pico-kms-fd: send: {e}");
            return ExitCode::FAILURE;
        }
    }
}

fn main() -> ExitCode {
    // SAFETY: plain prctl calls. Nothing this process starts may inherit the capability (it
    // starts nothing, but a wrapper raises it as ambient), and it ends with its parent.
    unsafe {
        libc::prctl(
            libc::PR_CAP_AMBIENT,
            libc::PR_CAP_AMBIENT_CLEAR_ALL,
            0,
            0,
            0,
        );
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    const USAGE: &str = "usage: pico-kms-fd --connector NAME [--info] | --check";
    let mut connector = None;
    let mut info = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--connector" => connector = it.next().cloned(),
            "--info" => info = true,
            "--check" => return check(),
            _ => {
                eprintln!("{USAGE}");
                return ExitCode::from(2);
            }
        }
    }
    let Some(name) = connector else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let mut out = match find_output(&name) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("pico-kms-fd: {e}");
            return ExitCode::FAILURE;
        }
    };
    if info {
        print_info(&mut out, &name);
        return ExitCode::SUCCESS;
    }
    serve(&mut out)
}
