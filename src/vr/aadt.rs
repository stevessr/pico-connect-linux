//! Foveated warp of the VR stream: how large each eye is encoded and where the headset shows
//! each encoded pixel. The SteamVR driver warps on the GPU (`stream_aadt.frag`); this module
//! gives the same sizes to the stream negotiation and the same warp to the CPU test scene.
//!
//! - PICO Connect 20.x expands with ET-AADT around the gaze after Fixed-AADT Curve 1.
//! - PICO Connect 10.6 expands with Fixed-AADT only. From `ps_server.exe` of the official
//!   Windows client 10.6.7: below 3000 render pixels the encoded size is 2/3 and the curve is
//!   Curve 1, from 3000 it is 11/20 and Curve 2; the size is then rounded up to 64.

use crate::headset::PeerProtocol;
use crate::proto::ps_rpc::video_codec_config::VideoCodecType;

/// Render width from which both protocols use their stronger compression.
const LARGE_RENDER_WIDTH: u32 = 3000;

/// Per-eye render sizes the official clients offer. 10.6 ends at UHD+.
const OFFICIAL_RENDER_SIZES: [u32; 8] = [1728, 1920, 2208, 2592, 3120, 3480, 4320, 5184];
const CONNECT10_MAX_RENDER: u32 = 3480;
/// This server's own default; not worth a warning on 20.x.
const DEFAULT_RENDER_SIZE: u32 = 3840;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StreamWarp {
    #[default]
    EyeTracked,
    Fixed,
}

impl StreamWarp {
    pub fn of(protocol: PeerProtocol) -> Self {
        match protocol {
            PeerProtocol::Modern => Self::EyeTracked,
            PeerProtocol::Connect10 => Self::Fixed,
        }
    }

    /// `enc_aadt_mode` of the bridge packet.
    pub fn wire(self) -> u32 {
        match self {
            Self::EyeTracked => 0,
            Self::Fixed => 1,
        }
    }

    /// Encoded size of one eye. Must match `CalcStreamAadtDim` / `CalcFixedAadtDim` in
    /// `driver_pico_linux.cpp`. The width selects the curve of both axes and the 20.x size;
    /// the 10.6 size follows each axis on its own.
    pub fn encoded_size(self, render_w: u32, render_h: u32) -> (u32, u32) {
        let large = render_w >= LARGE_RENDER_WIDTH;
        let dim = |v: u32| {
            match self {
                Self::EyeTracked if large => (v * 5 / 12 + 31) & !63,
                Self::EyeTracked => (v / 2 + 31) & !63,
                Self::Fixed if v >= LARGE_RENDER_WIDTH => (v * 11 / 20).next_multiple_of(64),
                Self::Fixed => (v * 2 / 3).next_multiple_of(64),
            }
            .max(320)
        };
        (dim(render_w), dim(render_h))
    }

    /// Screen position (0..1) at which the headset shows each of `n` encoded pixels of one axis.
    pub fn screen_positions(self, n: usize, render_w: u32, gaze: f32) -> Vec<f32> {
        let large = render_w >= LARGE_RENDER_WIDTH;
        let gaze = if gaze.is_finite() { gaze } else { 0.5 }.clamp(0.375, 0.625);
        let nodes = self.mesh(large, gaze);
        (0..n)
            .map(|i| (i as f32 + 0.5) / n as f32)
            .map(|v| {
                let i = nodes[1..nodes.len() - 1].partition_point(|n| n.1 < v);
                let ((s0, v0), (s1, v1)) = (nodes[i], nodes[i + 1]);
                (s0 + (v - v0) / (v1 - v0).max(1e-6) * (s1 - s0)).clamp(0.0, 1.0)
            })
            .collect()
    }

    /// Vertices of the mesh the headset draws, one axis: (screen position, image position).
    /// They are at k/n, k = 0, 2, 3..n-2, n, and the picture is linear in between.
    /// n is the default of `MeshUtils` in the 20.x and the 10.6.7 service.
    fn mesh(self, large: bool, gaze: f32) -> Vec<(f32, f32)> {
        let n = match self {
            Self::EyeTracked => 32,
            Self::Fixed => 48,
        };
        (0..=n)
            .filter(|&k| k != 1 && k != n - 1)
            .map(|k| k as f32 / n as f32)
            .map(|s| {
                let v = match self {
                    Self::EyeTracked => et_aadt(fixed_curve1(s), gaze, large),
                    Self::Fixed if large => fixed_curve2(s),
                    Self::Fixed => fixed_curve1(s),
                };
                (s, v)
            })
            .collect()
    }
}

/// Settings of a Wi-Fi/USB VR stream the headset's official client does not offer, as
/// (English, Chinese) warnings. The settings are used as chosen; the warnings help to tell where
/// a fault comes from. The 10.6 limits are those of the 10.6.7 Windows client; for 20.x
/// only the render sizes are known.
pub fn unofficial_settings(
    protocol: PeerProtocol,
    (w, h): (u32, u32),
    fps: u32,
    codec: VideoCodecType,
    bitrate_kbps: u32,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let connect10 = protocol == PeerProtocol::Connect10;
    if connect10 && w.max(h) > CONNECT10_MAX_RENDER {
        out.push((
            format!("{w}×{h} per eye is above the 3480 maximum of this headset's official client; it may not display correctly"),
            format!("单眼 {w}×{h} 超过此头显官方客户端的上限 3480，画面可能异常"),
        ));
    } else if w != h
        || !(OFFICIAL_RENDER_SIZES.contains(&w) || (!connect10 && w == DEFAULT_RENDER_SIZE))
    {
        out.push((
            format!(
                "The official client does not offer {w}×{h} per eye; it may not display correctly"
            ),
            format!("官方客户端没有单眼 {w}×{h} 这一档，画面可能异常"),
        ));
    }
    if connect10 {
        if !matches!(fps, 72 | 90) {
            out.push((
                format!("The official client does not offer {fps} Hz for this headset"),
                format!("官方客户端没有为此头显提供 {fps} Hz"),
            ));
        }
        // H.264 above SD goes to 1000 Mbps, everything else to 150.
        let max = if codec == VideoCodecType::KH264 && w > 1920 {
            1000
        } else {
            150
        };
        let mbps = bitrate_kbps / 1000;
        if mbps > max {
            out.push((
                format!("{mbps} Mbps is above the {max} Mbps maximum of the official client for this codec and resolution"),
                format!("{mbps} Mbps 超过官方客户端在此编码和分辨率下的上限 {max} Mbps"),
            ));
        }
    }
    out
}

/// Fixed-AADT Curve 1 as the headset applies it: screen position to image position.
fn fixed_curve1(s: f32) -> f32 {
    if s < 0.25 {
        2.0 * s * s
    } else if s > 0.75 {
        1.0 - 2.0 * (1.0 - s) * (1.0 - s)
    } else {
        (s - 0.25) * 1.5 + 0.125
    }
}

/// Fixed-AADT Curve 2 of the 10.6 headset.
fn fixed_curve2(s: f32) -> f32 {
    const A: f32 = (2.0 / 11.0) / (0.325 * 0.325);
    if s < 0.325 {
        A * s * s
    } else if s > 0.675 {
        1.0 - A * (1.0 - s) * (1.0 - s)
    } else {
        (s - 0.325) / 0.55 + 2.0 / 11.0
    }
}

/// ET-AADT of the 20.x headset, one axis.
fn et_aadt(u: f32, gaze: f32, large: bool) -> f32 {
    let (outer, inner) = if large { (0.64, 1.6) } else { (0.8, 4.0 / 3.0) };
    let near = gaze - 0.1875;
    let far = near + 0.375;
    if u < near {
        u * outer
    } else if u < far {
        near * outer + (u - near) * inner
    } else {
        near * outer + 0.375 * inner + (u - far) * outer
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoded_sizes_follow_the_official_clients() {
        let fixed = |w| StreamWarp::Fixed.encoded_size(w, w).0;
        // Every render size the official 10.6 client offers.
        for (render, encoded) in [
            (1728, 1152),
            (1920, 1280),
            (2208, 1472),
            (2592, 1728),
            (3120, 1728),
            (3480, 1920),
        ] {
            assert_eq!(fixed(render), encoded, "{render}");
        }
        let modern = |w| StreamWarp::EyeTracked.encoded_size(w, w).0;
        assert_eq!(
            [modern(2592), modern(3840), modern(4320)],
            [1280, 1600, 1792]
        );
        assert_eq!(StreamWarp::Fixed.encoded_size(3000, 2700), (1664, 1856));
    }

    #[test]
    fn warp_undoes_the_headsets_expansion() {
        for (warp, render, gaze, cells) in [
            (StreamWarp::Fixed, 2592, 0.5, 48.0),
            (StreamWarp::Fixed, 3120, 0.5, 48.0),
            (StreamWarp::Fixed, 3480, 0.5, 48.0),
            (StreamWarp::EyeTracked, 2592, 0.5, 32.0),
            (StreamWarp::EyeTracked, 3840, 0.42, 32.0),
        ] {
            let large = render >= LARGE_RENDER_WIDTH;
            let vertex = |s: f32| match (warp, large) {
                (StreamWarp::Fixed, true) => fixed_curve2(s),
                (StreamWarp::Fixed, false) => fixed_curve1(s),
                _ => et_aadt(fixed_curve1(s), gaze, large),
            };
            // What the headset's GPU does: interpolate between the two vertices around s.
            let shown = |s: f32| {
                let cell = (s * cells).floor().min(cells - 1.0);
                let (a, b) = match cell {
                    c if c < 2.0 => (0.0, 2.0),
                    c if c >= cells - 2.0 => (cells - 2.0, cells),
                    c => (c, c + 1.0),
                };
                let (a, b) = (a / cells, b / cells);
                vertex(a) + (s - a) / (b - a) * (vertex(b) - vertex(a))
            };
            let n = warp.encoded_size(render, render).0 as usize;
            let pos = warp.screen_positions(n, render, gaze);
            assert!(pos.windows(2).all(|p| p[0] < p[1]), "{warp:?} {render}");
            for (i, &s) in pos.iter().enumerate() {
                let pixel = shown(s) * n as f32 - 0.5;
                assert!(
                    (pixel - i as f32).abs() < 0.02,
                    "{warp:?} {render}: pixel {i} is shown at {pixel}"
                );
            }
        }
    }

    #[test]
    fn settings_outside_the_official_client_are_reported() {
        use PeerProtocol::*;
        use VideoCodecType::{KH264, KH265};
        let count = |p, size, fps, codec, mbps: u32| {
            unofficial_settings(p, size, fps, codec, mbps * 1000).len()
        };
        for w in [1728, 1920, 2208, 2592, 3120, 3480] {
            assert_eq!(count(Connect10, (w, w), 90, KH265, 150), 0, "{w}");
        }
        assert_eq!(count(Connect10, (3840, 3840), 90, KH265, 150), 1);
        assert_eq!(count(Connect10, (2000, 2000), 120, KH265, 151), 3);
        assert_eq!(count(Connect10, (2208, 2208), 72, KH264, 1000), 0);
        assert_eq!(count(Connect10, (1920, 1920), 72, KH264, 300), 1);
        // 20.x: our default and the larger tiers are fine, odd sizes are not.
        assert_eq!(count(Modern, (3840, 3840), 120, KH265, 600), 0);
        assert_eq!(count(Modern, (5184, 5184), 90, KH265, 300), 0);
        assert_eq!(count(Modern, (3000, 2700), 90, KH265, 300), 1);
    }
}
