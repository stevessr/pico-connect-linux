//! Validate the syntax we actually request (one 8-bit High 4:2:0 slice,
//! parameter set IDs 0). This is a wire-boundary check, not a decoder.
use anyhow::{Context, Result, bail, ensure};

struct Bits {
    bytes: [u8; 64],
    pos: usize,
    end: usize,
}
impl Bits {
    fn new(ebsp: &[u8]) -> Result<Self> {
        let mut bytes = [0; 64];
        let mut n = 0;
        let mut zeros = 0;
        for (i, &b) in ebsp.iter().enumerate() {
            if n == bytes.len() {
                break;
            }
            if zeros == 2 && b == 3 {
                ensure!(
                    ebsp.get(i + 1).is_some_and(|&v| v <= 3),
                    "bad emulation prevention byte"
                );
                zeros = 0;
                continue;
            }
            bytes[n] = b;
            n += 1;
            zeros = if b == 0 { zeros + 1 } else { 0 };
        }
        Ok(Self {
            bytes,
            pos: 0,
            end: 8 * n,
        })
    }
    fn read(&mut self, n: usize) -> Result<u32> {
        ensure!(self.pos + n <= self.end, "truncated AVC syntax");
        let mut value = 0;
        for _ in 0..n {
            value = (value << 1) | u32::from(self.bytes[self.pos / 8] >> (7 - self.pos % 8) & 1);
            self.pos += 1;
        }
        Ok(value)
    }
    fn ue(&mut self) -> Result<u32> {
        let mut n = 0;
        while self.read(1)? == 0 {
            n += 1;
            ensure!(n <= 30, "invalid Exp-Golomb prefix");
        }
        Ok((1 << n) - 1 + self.read(n)?)
    }
}

fn sps(payload: &[u8], width: u32, height: u32, fps: u32) -> Result<()> {
    let mut b = Bits::new(payload)?;
    ensure!(
        b.read(8)? == 100 && b.read(8)? & 3 == 0 && b.read(8)? > 0 && b.ue()? == 0,
        "expected High SPS 0"
    );
    ensure!(
        b.ue()? == 1 && b.ue()? == 0 && b.ue()? == 0 && b.read(2)? == 0,
        "expected 8-bit 4:2:0 SPS"
    );
    ensure!(b.ue()? <= 12, "bad frame_num size");
    match b.ue()? {
        0 => ensure!(b.ue()? <= 12, "bad POC size"),
        2 => {}
        _ => bail!("unsupported POC type"),
    }
    ensure!((1..=16).contains(&b.ue()?), "invalid reference count");
    b.read(1)?;
    let w = (u64::from(b.ue()?) + 1) * 16;
    let h = (u64::from(b.ue()?) + 1) * 16;
    ensure!(b.read(1)? == 1, "interlaced SPS");
    b.read(1)?;
    let (right, bottom) = if b.read(1)? == 1 {
        let (l, r, t, d) = (b.ue()?, b.ue()?, b.ue()?, b.ue()?);
        ensure!(l == 0 && t == 0, "unexpected crop origin");
        (u64::from(r) * 2, u64::from(d) * 2)
    } else {
        (0, 0)
    };
    ensure!(
        w == u64::from(width) + right && h == u64::from(height) + bottom,
        "SPS crop mismatch"
    );
    ensure!(b.read(1)? == 1, "missing SPS VUI");
    if b.read(1)? == 1 && b.read(8)? == 255 {
        b.read(32)?;
    }
    if b.read(1)? == 1 {
        b.read(1)?;
    }
    ensure!(b.read(1)? == 1, "missing VUI video signal");
    b.read(3)?;
    ensure!(
        b.read(1)? == 0 && b.read(1)? == 1 && b.read(24)? == 0x010101,
        "expected limited BT.709"
    );
    if b.read(1)? == 1 {
        ensure!(b.ue()? <= 5 && b.ue()? <= 5, "invalid chroma location");
    }
    ensure!(b.read(1)? == 1, "driver omitted SPS timing");
    let tick = u64::from(b.read(32)?);
    let scale = u64::from(b.read(32)?);
    b.read(1)?; // fixed_frame_rate_flag; wire delivery may skip pictures.
    ensure!(
        tick != 0 && scale != 0 && scale == 2 * tick * u64::from(fps),
        "driver returned SPS timebase {scale}/{tick}, expected {fps} fps"
    );
    Ok(())
}

fn pps(payload: &[u8]) -> Result<()> {
    let mut b = Bits::new(payload)?;
    ensure!(b.ue()? == 0 && b.ue()? == 0, "mismatched PPS or SPS id");
    b.read(2)?;
    ensure!(
        b.ue()? == 0 && b.ue()? <= 31 && b.ue()? <= 31,
        "unsupported PPS references"
    );
    b.read(3)?;
    for _ in 0..3 {
        b.ue()?;
    }
    b.read(3)?;
    Ok(())
}

pub(super) fn validate(
    mut au: &[u8],
    force: bool,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<bool> {
    let mut stage = 0;
    loop {
        let start = au
            .iter()
            .position(|b| *b != 0)
            .context("missing Annex B start code")?;
        ensure!(start >= 2 && au[start] == 1, "bad Annex B prefix");
        let (&header, rest) = au[start + 1..]
            .split_first()
            .context("missing NAL header")?;
        ensure!(header & 0x80 == 0, "forbidden_zero_bit set");
        let kind = header & 31;
        if matches!(kind, 1 | 5) {
            ensure!(
                header & 0x60 != 0 && rest.len() >= 4,
                "invalid reference picture"
            );
            let idr = kind == 5;
            ensure!(
                if idr {
                    stage == 2
                } else {
                    stage == 0 && !force
                },
                "missing sync picture or headers"
            );
            let mut bits = Bits::new(rest)?;
            ensure!(bits.ue()? == 0, "unexpected first macroblock");
            let slice = bits.ue()?;
            ensure!(
                slice <= 9 && slice % 5 == if idr { 2 } else { 0 },
                "wrong slice type"
            );
            ensure!(bits.ue()? == 0, "unknown PPS");
            return Ok(idr);
        }
        let n = rest
            .windows(3)
            .position(|s| s == [0, 0, 1])
            .context("missing picture")?;
        let payload = &rest[..n];
        ensure!(!payload.is_empty(), "empty NAL");
        match kind {
            7 if stage == 0 && header & 0x60 != 0 => {
                sps(payload, width, height, fps)?;
                stage = 1;
            }
            8 if stage == 1 && header & 0x60 != 0 => {
                pps(payload)?;
                stage = 2;
            }
            6 | 9 | 12 => {}
            _ => bail!("unexpected H.264 NAL type {kind}"),
        }
        au = &rest[n..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // High-profile 640x358, limited BT.709, generated with libx264 and explicit BT.709 VUI.
    const PREFIX: &[u8] = &[
        0, 0, 0, 1, 0x67, 0x64, 0, 0x1f, 0xac, 0xb4, 5, 1, 0x7f, 0xcd, 0x80, 0xb5, 1, 1, 1, 0x40,
        0, 0, 3, 0, 0x40, 0, 0, 0x1e, 3, 0xc6, 0x0c, 0xa8, 0, 0, 1, 0x68, 0xef, 0x32, 0xc8, 0xb0,
        0, 0, 1, 0x65, 0x88, 0x84, 4, 0x3f, 0xfe,
    ];
    #[test]
    fn sps_timebase_must_follow_the_negotiated_rate() {
        let mut au = PREFIX.to_vec();
        for fps in [60, 90, 120, 165, 240] {
            // Fixture starts time_scale after the first two bits of fixture byte 24.
            // Only the last ten bits vary. Preserve fixed_frame_rate_flag.
            au[27] = (fps / 2) as u8;
            au[28] = (au[28] & 0x3f) | ((fps % 2) as u8) << 7;
            assert!(validate(&au, true, 640, 358, fps).unwrap());
            assert!(validate(&au, true, 640, 358, fps + 1).is_err());
        }
        au[19] = 0x20; // timing_info_present_flag cleared
        assert!(validate(&au, true, 640, 358, 240).is_err());
    }

    #[test]
    fn sync_headers_match_expected_crop_and_slice() {
        assert!(validate(PREFIX, true, 640, 358, 60).unwrap());
        assert!(validate(PREFIX, true, 640, 360, 60).is_err());
        for n in 0..PREFIX.len() - 1 {
            assert!(validate(&PREFIX[..n], true, 640, 358, 60).is_err(), "{n}");
        }
        let p = [0, 0, 1, 0x41, 0x9a, 0x26, 0x21, 0xff];
        assert!(!validate(&p, false, 640, 358, 60).unwrap());
        assert!(validate(&p, true, 640, 358, 60).is_err());
        for i in [4, 5, 16, 35, 36, 43, 44] {
            let mut bad = PREFIX.to_vec();
            bad[i] = if i == 36 { 1 } else { 0xff };
            assert!(validate(&bad, true, 640, 358, 60).is_err(), "byte {i}");
        }
    }
}
