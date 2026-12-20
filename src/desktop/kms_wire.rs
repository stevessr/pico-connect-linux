//! Messages between `pico-kms-fd` (the small privileged helper that exports scanout buffers)
//! and the KMS capture element. Standard library only: the helper includes this file directly
//! so it links nothing else.
//!
//! The capture element sends one byte (`REQUEST_FRAME`) on a `SOCK_SEQPACKET` socket; the
//! helper answers with one `FRAME_LEN`-byte message carrying the DMA-BUF of the primary plane
//! and, when the cursor plane shows something, the cursor's, in that order (SCM_RIGHTS).

pub const REQUEST_FRAME: u8 = b'f';
const MAGIC: u32 = 0x3153_4d4b; // "KMS1"

const PLANE_LEN: usize = 76;
pub const FRAME_LEN: usize = 16 + 2 * PLANE_LEN;

/// One plane on the output's CRTC, as the kernel reports it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Plane {
    pub fb_id: u32,
    pub width: u32,
    pub height: u32,
    /// DRM fourcc.
    pub fourcc: u32,
    pub modifier: u64,
    pub pitch: u32,
    pub offset: u32,
    /// Source rectangle in the buffer, 16.16 fixed point (x, y, w, h).
    pub src: [u32; 4],
    /// Destination on the CRTC (x, y, w, h).
    pub crtc: [i32; 4],
    /// "pixel blend mode": 0 pre-multiplied, 1 coverage, 2 none.
    pub blend: u32,
    /// Inode of the exported DMA-BUF: the same buffer under a new or reused FB id.
    pub inode: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Frame {
    pub mode_w: u32,
    pub mode_h: u32,
    pub primary: Option<Plane>,
    pub cursor: Option<Plane>,
}

impl Plane {
    fn put(&self, out: &mut Vec<u8>) {
        for v in [self.fb_id, self.width, self.height, self.fourcc] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&self.modifier.to_le_bytes());
        out.extend_from_slice(&self.pitch.to_le_bytes());
        out.extend_from_slice(&self.offset.to_le_bytes());
        for v in self.src {
            out.extend_from_slice(&v.to_le_bytes());
        }
        for v in self.crtc {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&self.blend.to_le_bytes());
        out.extend_from_slice(&self.inode.to_le_bytes());
    }

    fn get(b: &[u8]) -> Plane {
        let u = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
        let q = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
        Plane {
            fb_id: u(0),
            width: u(4),
            height: u(8),
            fourcc: u(12),
            modifier: q(16),
            pitch: u(24),
            offset: u(28),
            src: [u(32), u(36), u(40), u(44)],
            crtc: [u(48), u(52), u(56), u(60)].map(|v| v as i32),
            blend: u(64),
            inode: q(68),
        }
    }
}

impl Frame {
    pub fn encode(&self) -> Vec<u8> {
        let flags = u32::from(self.primary.is_some()) | (u32::from(self.cursor.is_some()) << 1);
        let mut out = Vec::with_capacity(FRAME_LEN);
        for v in [MAGIC, flags, self.mode_w, self.mode_h] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        self.primary.unwrap_or_default().put(&mut out);
        self.cursor.unwrap_or_default().put(&mut out);
        debug_assert_eq!(out.len(), FRAME_LEN);
        out
    }

    pub fn decode(b: &[u8]) -> Option<Frame> {
        if b.len() != FRAME_LEN {
            return None;
        }
        let u = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
        if u(0) != MAGIC {
            return None;
        }
        let flags = u(4);
        Some(Frame {
            mode_w: u(8),
            mode_h: u(12),
            primary: (flags & 1 != 0).then(|| Plane::get(&b[16..16 + PLANE_LEN])),
            cursor: (flags & 2 != 0).then(|| Plane::get(&b[16 + PLANE_LEN..])),
        })
    }

    /// File descriptors that come with this frame.
    pub fn fd_count(&self) -> usize {
        usize::from(self.primary.is_some()) + usize::from(self.cursor.is_some())
    }
}

/// DRM fourcc as text, e.g. "AB4H".
pub fn fourcc_name(fourcc: u32) -> String {
    fourcc
        .to_le_bytes()
        .iter()
        .map(|&b| if b.is_ascii_graphic() { b as char } else { '?' })
        .collect()
}

pub fn fourcc(name: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_round_trips() {
        let f = Frame {
            mode_w: 3840,
            mode_h: 2160,
            primary: Some(Plane {
                fb_id: 795,
                width: 3840,
                height: 2160,
                fourcc: fourcc(b"AB4H"),
                modifier: 0x0300_0000_0060_6014,
                pitch: 30720,
                offset: 0,
                src: [0, 0, 3840 << 16, 2160 << 16],
                crtc: [0, 0, 3840, 2160],
                blend: 0,
                inode: 42,
            }),
            cursor: Some(Plane {
                fb_id: 796,
                width: 256,
                height: 256,
                fourcc: fourcc(b"AR24"),
                crtc: [-12, 1661, 256, 256],
                ..Default::default()
            }),
        };
        let bytes = f.encode();
        assert_eq!(bytes.len(), FRAME_LEN);
        assert_eq!(Frame::decode(&bytes), Some(f));
        assert_eq!(f.fd_count(), 2);
        assert_eq!(fourcc_name(fourcc(b"AB4H")), "AB4H");
        let none = Frame::default();
        assert_eq!(Frame::decode(&none.encode()), Some(none));
        assert_eq!(Frame::decode(&bytes[1..]), None);
    }
}
