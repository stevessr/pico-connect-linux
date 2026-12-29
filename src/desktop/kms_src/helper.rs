use std::ffi::c_void;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::process::{Child, Command, Stdio};

use crate::desktop::kms_wire::{FRAME_LEN, Frame, REQUEST_FRAME};

// ---- The privileged helper ---------------------------------------------------------------------

const CTRL_SPACE: usize =
    unsafe { libc::CMSG_SPACE((2 * std::mem::size_of::<RawFd>()) as u32) } as usize;

#[repr(C, align(8))]
struct CtrlBuf([u8; CTRL_SPACE]);

/// Fixed-capacity stack container for the up to 2 DMA-BUFs (`primary`, `cursor`) per frame.
pub(super) struct FrameFds {
    slots: [Option<OwnedFd>; 2],
    len: usize,
}

impl FrameFds {
    pub(super) fn new() -> Self {
        Self {
            slots: [None, None],
            len: 0,
        }
    }

    pub(super) fn push(&mut self, fd: OwnedFd) -> bool {
        if self.len < self.slots.len() {
            self.slots[self.len] = Some(fd);
            self.len += 1;
            true
        } else {
            drop(fd);
            false
        }
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.len
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &OwnedFd> {
        self.slots[..self.len].iter().filter_map(|o| o.as_ref())
    }
}

pub(super) struct Helper {
    child: Child,
    sock: OwnedFd,
}

impl Helper {
    pub(super) fn spawn(path: &str, connector: &str) -> Result<Helper, String> {
        let mut fds = [0 as RawFd; 2];
        // SAFETY: socketpair writes two descriptors.
        if unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
                0,
                fds.as_mut_ptr(),
            )
        } != 0
        {
            return Err(format!("socketpair: {}", std::io::Error::last_os_error()));
        }
        // SAFETY: both descriptors are new and owned here.
        let (ours, theirs) =
            unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        let theirs_raw = theirs.as_raw_fd();
        let mut cmd = Command::new(path);
        cmd.args(["--connector", connector])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            std::os::unix::process::CommandExt::pre_exec(&mut cmd, move || {
                if libc::dup2(theirs_raw, 3) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
        let child = cmd.spawn().map_err(|e| format!("{path}: {e}"))?;
        drop(theirs);
        Ok(Helper { child, sock: ours })
    }

    /// The current planes and their DMA-BUFs.
    pub(super) fn frame(&self) -> Result<(Frame, FrameFds), String> {
        let sock = self.sock.as_raw_fd();
        // SAFETY: one byte from a live buffer.
        if unsafe {
            libc::send(
                sock,
                [REQUEST_FRAME].as_ptr() as *const c_void,
                1,
                libc::MSG_NOSIGNAL,
            )
        } != 1
        {
            return Err(format!("pico-kms-fd: {}", std::io::Error::last_os_error()));
        }
        let mut buf = [0u8; FRAME_LEN + 16];
        let mut iov = libc::iovec {
            iov_base: buf.as_mut_ptr() as *mut c_void,
            iov_len: buf.len(),
        };
        let mut control = CtrlBuf([0u8; CTRL_SPACE]);
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.0.as_mut_ptr() as *mut c_void;
        msg.msg_controllen = control.0.len() as _;
        // SAFETY: `msg` points at live buffers.
        let n = unsafe { libc::recvmsg(sock, &mut msg, libc::MSG_CMSG_CLOEXEC) };
        if n <= 0 {
            return Err("pico-kms-fd ended (is it allowed to read scanout buffers?)".into());
        }
        let mut fds = FrameFds::new();
        let mut total_fds = 0usize;
        // SAFETY: walking the control messages the kernel wrote.
        unsafe {
            let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                    let len = (*cmsg).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                    let data = libc::CMSG_DATA(cmsg) as *const RawFd;
                    for i in 0..len / std::mem::size_of::<RawFd>() {
                        let fd = OwnedFd::from_raw_fd(std::ptr::read_unaligned(data.add(i)));
                        fds.push(fd);
                        total_fds += 1;
                    }
                }
                cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
            }
        }
        let frame = Frame::decode(&buf[..n as usize]).ok_or("bad message from pico-kms-fd")?;
        if total_fds != frame.fd_count() {
            return Err(format!(
                "pico-kms-fd sent {total_fds} buffers for {}",
                frame.fd_count()
            ));
        }
        Ok((frame, fds))
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
