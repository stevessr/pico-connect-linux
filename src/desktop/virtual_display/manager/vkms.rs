//! Pure-Rust VKMS ConfigFS management and privileged CLI helper (zero `sh -c`).

use std::ffi::CString;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};

pub(super) const VKMS_MODULE_DIR: &str = "/sys/module/vkms";
pub(super) const VKMS_CONFIGFS_ROOT: &str = "/sys/kernel/config/vkms";
pub(super) const VKMS_PICO_DIR: &str = "/sys/kernel/config/vkms/pico";
pub(super) const VKMS_CONNECTORS_DIR: &str = "/sys/kernel/config/vkms/pico/connectors";
pub(super) const DRM_CLASS_DIR: &str = "/sys/class/drm";
pub(super) const DEBUGFS_DRI_DIR: &str = "/sys/kernel/debug/dri";
pub(in crate::desktop::virtual_display) const DEFAULT_VKMS_CONNECTORS: usize = 8;

/// EDID monitor descriptor (`0xFC`) holds at most 13 ASCII bytes.
pub(in crate::desktop::virtual_display) fn virtual_display_model_name(virtual_num: usize) -> String {
    let raw = if virtual_num < 10 {
        format!("Pico Visual {virtual_num}")
    } else {
        format!("PicoVisual {virtual_num}")
    };
    raw.chars().take(13).collect()
}

fn write_edid_text_descriptor(dst: &mut [u8], tag: u8, text: &str) {
    dst[0..5].copy_from_slice(&[0x00, 0x00, 0x00, tag, 0x00]);
    let bytes = text.as_bytes();
    let len = bytes.len().min(13);
    dst[5..5 + len].copy_from_slice(&bytes[..len]);
    if len < 13 {
        dst[5 + len] = 0x0A;
        dst[6 + len..18].fill(0x20);
    }
}

struct DetailedTiming {
    width: u16,
    height: u16,
    hfp: u16,
    hsync: u16,
    hbp: u16,
    vfp: u16,
    vsync: u16,
    vbp: u16,
    h_pos: bool,
    v_pos: bool,
    pclk_10khz: u32,
    did_aspect: u8,
    did_preferred: bool,
}

impl DetailedTiming {
    /// Compute strict CVT-RBv2 timing (`hblank=80`, `vsync=8`, `vbi>=460 us`) rounded to EDID's
    /// 10 kHz pixel clock step.
    const fn cvt_rbv2(width: u16, height: u16, fps: u32, did_aspect: u8) -> Self {
        let hfp = 8u16;
        let hsync = 32u16;
        let hbp = 40u16;
        let vfp = 3u16;
        let vsync = 8u16;
        let min_vbp = 6u16;
        let min_vblank_ps = 460_000_000u128;
        let frame_ps = 1_000_000_000_000u128 / fps as u128;
        let h_period_est_ps = (frame_ps - min_vblank_ps) / height as u128;
        let vbi = (min_vblank_ps / h_period_est_ps) as u16 + 1;
        let min_vblank = vfp + vsync + min_vbp;
        let mut vblank = if vbi > min_vblank { vbi } else { min_vblank };
        let h_total = width as u64 + (hfp + hsync + hbp) as u64;
        let mut pclk_10khz = {
            let v_total = height as u64 + vblank as u64;
            ((h_total * v_total * fps as u64 + 5_000) / 10_000) as u32
        };
        while (vblank as u128) * (h_total as u128) * 5u128 < 23u128 * (pclk_10khz as u128) {
            vblank += 1;
            let v_total = height as u64 + vblank as u64;
            pclk_10khz = ((h_total * v_total * fps as u64 + 5_000) / 10_000) as u32;
        }
        let vbp = vblank - vfp - vsync;
        Self {
            width,
            height,
            hfp,
            hsync,
            hbp,
            vfp,
            vsync,
            vbp,
            h_pos: true,
            v_pos: false,
            pclk_10khz,
            did_aspect,
            did_preferred: false,
        }
    }

    const fn with_did_preferred(mut self) -> Self {
        self.did_preferred = true;
        self
    }

    /// Physical image size fitting inside the base EDID 530x300 mm display bounds while matching
    /// the mode's pixel aspect ratio to the nearest millimeter.
    const fn dtd_image_size_mm(&self) -> (u16, u16) {
        let w = self.width as u32;
        let h = self.height as u32;
        if w * 300 >= h * 530 {
            let h_mm = (530 * h + w / 2) / w;
            (530, if h_mm > 0 { h_mm as u16 } else { 1 })
        } else {
            let w_mm = (300 * w + h / 2) / h;
            (if w_mm > 0 { w_mm as u16 } else { 1 }, 300)
        }
    }

    fn write_edid_dtd(&self, dst: &mut [u8]) {
        debug_assert!(self.pclk_10khz <= u16::MAX as u32);
        debug_assert!(self.width <= 4095 && self.height <= 4095);
        let pclk = (self.pclk_10khz as u16).to_le_bytes();
        dst[0] = pclk[0];
        dst[1] = pclk[1];
        let hblank = self.hfp + self.hsync + self.hbp;
        let vblank = self.vfp + self.vsync + self.vbp;
        dst[2] = (self.width & 0xFF) as u8;
        dst[3] = (hblank & 0xFF) as u8;
        dst[4] = (((self.width >> 8) & 0x0F) << 4 | ((hblank >> 8) & 0x0F)) as u8;
        dst[5] = (self.height & 0xFF) as u8;
        dst[6] = (vblank & 0xFF) as u8;
        dst[7] = (((self.height >> 8) & 0x0F) << 4 | ((vblank >> 8) & 0x0F)) as u8;
        dst[8] = (self.hfp & 0xFF) as u8;
        dst[9] = (self.hsync & 0xFF) as u8;
        dst[10] = (((self.vfp & 0x0F) << 4) | (self.vsync & 0x0F)) as u8;
        dst[11] = (((self.hfp >> 8) & 0x03) << 6
            | ((self.hsync >> 8) & 0x03) << 4
            | ((self.vfp >> 4) & 0x03) << 2
            | ((self.vsync >> 4) & 0x03)) as u8;
        let (w_mm, h_mm) = self.dtd_image_size_mm();
        dst[12] = (w_mm & 0xFF) as u8;
        dst[13] = (h_mm & 0xFF) as u8;
        dst[14] = ((((w_mm >> 8) & 0x0F) << 4) | ((h_mm >> 8) & 0x0F)) as u8;
        dst[15] = 0;
        dst[16] = 0;
        dst[17] = 0x18
            | if self.v_pos { 0x04 } else { 0x00 }
            | if self.h_pos { 0x02 } else { 0x00 };
    }

    fn write_displayid_type1(&self, dst: &mut [u8]) {
        let pclk = self.pclk_10khz.saturating_sub(1);
        dst[0] = (pclk & 0xFF) as u8;
        dst[1] = ((pclk >> 8) & 0xFF) as u8;
        dst[2] = ((pclk >> 16) & 0xFF) as u8;
        dst[3] = (self.did_aspect & 0x0F) | if self.did_preferred { 0x80 } else { 0x00 };
        let hblank = self.hfp + self.hsync + self.hbp;
        let vblank = self.vfp + self.vsync + self.vbp;
        dst[4..6].copy_from_slice(&(self.width - 1).to_le_bytes());
        dst[6..8].copy_from_slice(&(hblank - 1).to_le_bytes());
        let hfp_word = ((self.hfp - 1) & 0x7FFF) | if self.h_pos { 0x8000 } else { 0 };
        dst[8..10].copy_from_slice(&hfp_word.to_le_bytes());
        dst[10..12].copy_from_slice(&(self.hsync - 1).to_le_bytes());
        dst[12..14].copy_from_slice(&(self.height - 1).to_le_bytes());
        dst[14..16].copy_from_slice(&(vblank - 1).to_le_bytes());
        let vfp_word = ((self.vfp - 1) & 0x7FFF) | if self.v_pos { 0x8000 } else { 0 };
        dst[16..18].copy_from_slice(&vfp_word.to_le_bytes());
        dst[18..20].copy_from_slice(&(self.vsync - 1).to_le_bytes());
    }
}

fn finalize_edid_checksum(block: &mut [u8; 128]) {
    let sum: u8 = block[..127].iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    block[127] = 0u8.wrapping_sub(sum);
}

fn write_displayid_block(
    did: &mut [u8; 128],
    product_type: u8,
    ext_count: u8,
    include_params: bool,
    timings: &[DetailedTiming],
) {
    let mut cursor = 5usize;
    if include_params {
        // DisplayID 1.3 Display Parameters Data Block (tag 0x01, rev 0x00, len 12):
        // 530.0 x 300.0 mm, native 1920x1080, gamma 2.20, aspect 1.78, 8 bpc overall/native.
        did[cursor..cursor + 3].copy_from_slice(&[0x01, 0x00, 0x0C]);
        did[cursor + 3..cursor + 5].copy_from_slice(&5300u16.to_le_bytes());
        did[cursor + 5..cursor + 7].copy_from_slice(&3000u16.to_le_bytes());
        did[cursor + 7..cursor + 9].copy_from_slice(&1920u16.to_le_bytes());
        did[cursor + 9..cursor + 11].copy_from_slice(&1080u16.to_le_bytes());
        did[cursor + 11..cursor + 15].copy_from_slice(&[0x00, 120, 78, 0x77]);
        cursor += 15;
    }
    let payload_len = timings.len() * 20;
    debug_assert!(cursor + 3 + payload_len <= 126);
    did[cursor] = 0x03; // Type I Video Timing Modes - Detailed Timings
    did[cursor + 1] = 0x00;
    did[cursor + 2] = payload_len as u8;
    cursor += 3;
    for timing in timings {
        timing.write_displayid_type1(&mut did[cursor..cursor + 20]);
        cursor += 20;
    }
    did[0] = 0x70; // DisplayID extension tag
    did[1] = 0x12; // DisplayID v1.2/1.3 structure rev
    did[2] = (cursor - 5) as u8;
    did[3] = product_type;
    did[4] = ext_count;
    let did_sum: u8 = did[1..cursor].iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    did[cursor] = 0u8.wrapping_sub(did_sum);
    finalize_edid_checksum(did);
}

/// Build a valid 768-byte EDID 1.4 (base + CTA-861 v3 + 4x DisplayID 1.3) block naming
/// a VKMS virtual output `Pico Visual X` and advertising 21:9 (up to 5120x2160@90/60),
/// 16:9, 16:10, 4:3, 5:4, and 1:1 modes with 90 Hz defaults and 60/75 Hz fallbacks.
pub(in crate::desktop::virtual_display) fn build_virtual_edid(virtual_num: usize) -> [u8; 768] {
    let mut edid = [0u8; 768];
    let (base, rest) = edid.split_at_mut(128);
    let (cta, did_rest) = rest.split_at_mut(128);
    let (did1, did_rest) = did_rest.split_at_mut(128);
    let (did2, did_rest) = did_rest.split_at_mut(128);
    let (did3, did4) = did_rest.split_at_mut(128);
    let base: &mut [u8; 128] = base.try_into().unwrap();
    let cta: &mut [u8; 128] = cta.try_into().unwrap();
    let did1: &mut [u8; 128] = did1.try_into().unwrap();
    let did2: &mut [u8; 128] = did2.try_into().unwrap();
    let did3: &mut [u8; 128] = did3.try_into().unwrap();
    let did4: &mut [u8; 128] = did4.try_into().unwrap();

    base[0..8].copy_from_slice(&[0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00]);
    // Leave PNP manufacturer ID unset (0x0000) so compositors do not report an
    // unrelated vendor or "Invalid Vendor Codename - ...".
    let prod = (virtual_num.min(u16::MAX as usize) as u16).to_le_bytes();
    base[10..12].copy_from_slice(&prod);
    // Keep binary serial 0 because descriptor 0xFF carries the string serial (`PV-X`).
    base[16] = 1; // week 1
    base[17] = 36; // 1990 + 36 = 2026
    base[18] = 1; // EDID 1.4
    base[19] = 4;
    // Digital 8bpc DisplayPort, 53x30 cm, gamma 2.2, RGB444 + preferred + continuous freq.
    base[20..25].copy_from_slice(&[0xA5, 53, 30, 120, 0x07]);
    // Standard sRGB chromaticity coordinates.
    base[25..35].copy_from_slice(&[0xEE, 0x91, 0xA3, 0x54, 0x4C, 0x99, 0x26, 0x0F, 0x50, 0x54]);
    // Established timings: 640x480@60/75, 800x600@60/75, 1024x768@60/75, 1280x1024@75.
    base[35..38].copy_from_slice(&[0x25, 0x4B, 0x00]);
    // Standard timings (@60 Hz): 1600x900, 1680x1050, 1440x900, 1280x1024,
    // 1280x800, 1280x960, 1400x1050, 1600x1200. (1920x1080 & 1280x720 live in CTA VDB.)
    base[38..54].copy_from_slice(&[
        0xA9, 0xC0, 0xB3, 0x00, 0x95, 0x00, 0x81, 0x80, 0x81, 0x00, 0x81, 0x40, 0x90, 0x40, 0xA9,
        0x40,
    ]);
    // DTD 1 (preferred): 1920x1080 @ 90.00 Hz (CVT-RBv2).
    DetailedTiming::cvt_rbv2(1920, 1080, 90, 4).write_edid_dtd(&mut base[54..72]);
    // Descriptor 2: Display Range Limits (24-165 Hz, 15-255 kHz, 1200 MHz max clock, Range Limits Only).
    base[72..90].copy_from_slice(&[
        0x00, 0x00, 0x00, 0xFD, 0x00, 24, 165, 15, 255, 120, 0x01, 0x0A, 0x20, 0x20, 0x20, 0x20,
        0x20, 0x20,
    ]);
    // Descriptor 3: Monitor Name (`Pico Visual X`).
    write_edid_text_descriptor(&mut base[90..108], 0xFC, &virtual_display_model_name(virtual_num));
    // Descriptor 4: Monitor Serial (`PV-X`).
    write_edid_text_descriptor(&mut base[108..126], 0xFF, &format!("PV-{virtual_num}"));
    base[126] = 5; // CTA-861 + 4 DisplayID extension blocks
    finalize_edid_checksum(base);

    // Block 1: CTA-861 v3 with 60 Hz VICs, VCDB (selectable RGB quantization + underscan),
    // and 6 DTDs (<= 4095px, <= 655.35 MHz).
    cta[0] = 0x02;
    cta[1] = 0x03;
    let cta_data_blocks = [
        // VDB: VIC 16 (1080p60), 4 (720p60), 90 (2560x1080@60), 97 (4K60), 102 (4096x2160@60).
        0x45, 16, 4, 90, 97, 102,
        // VCDB: QS=1 (selectable RGB quantization), IT & CE always underscanned, S_PT=0.
        0xE2, 0x00, 0x4A,
    ];
    cta[2] = (4 + cta_data_blocks.len()) as u8;
    cta[3] = 0x80; // Underscan IT video formats by default.
    cta[4..4 + cta_data_blocks.len()].copy_from_slice(&cta_data_blocks);
    let cta_dtds = [
        DetailedTiming::cvt_rbv2(2560, 1440, 90, 4),
        DetailedTiming::cvt_rbv2(2560, 1600, 90, 5),
        DetailedTiming::cvt_rbv2(3440, 1440, 90, 8),
        DetailedTiming::cvt_rbv2(3840, 1600, 90, 8),
        DetailedTiming::cvt_rbv2(2560, 1080, 90, 6),
        DetailedTiming::cvt_rbv2(2560, 1440, 60, 4),
    ];
    for (idx, timing) in cta_dtds.iter().enumerate() {
        let start = cta[2] as usize + idx * 18;
        timing.write_edid_dtd(&mut cta[start..start + 18]);
    }
    finalize_edid_checksum(cta);

    // Block 2: DisplayID 1.3 base block (chained to 3 extension blocks) for >=4096px and
    // >655 MHz modes. Repeat 1920x1080@90 as DisplayID preferred so drm_mode_sort preserves it
    // as the single preferred default mode.
    write_displayid_block(
        did1,
        0x03,
        3,
        true,
        &[
            DetailedTiming::cvt_rbv2(1920, 1080, 90, 4).with_did_preferred(),
            DetailedTiming::cvt_rbv2(5120, 2160, 90, 6),
            DetailedTiming::cvt_rbv2(5120, 2160, 60, 6),
            DetailedTiming::cvt_rbv2(4096, 2160, 90, 7),
        ],
    );
    // Block 3: 4K90 plus 21:9 / 16:10 fallbacks and high-refresh modes.
    write_displayid_block(
        did2,
        0x00,
        0,
        false,
        &[
            DetailedTiming::cvt_rbv2(3840, 2160, 90, 4),
            DetailedTiming::cvt_rbv2(3440, 1440, 60, 8),
            DetailedTiming::cvt_rbv2(3840, 1600, 60, 8),
            DetailedTiming::cvt_rbv2(2560, 1600, 60, 5),
            DetailedTiming::cvt_rbv2(1920, 1200, 90, 5),
        ],
    );
    // Block 4: additional common 16:10 and 16:9 tiers.
    write_displayid_block(
        did3,
        0x00,
        0,
        false,
        &[
            DetailedTiming::cvt_rbv2(1920, 1200, 60, 5),
            DetailedTiming::cvt_rbv2(2048, 1152, 60, 4),
            DetailedTiming::cvt_rbv2(1600, 900, 90, 4),
            DetailedTiming::cvt_rbv2(1366, 768, 60, 4),
            DetailedTiming::cvt_rbv2(1280, 720, 90, 4),
        ],
    );
    // Block 5: additional 4:3 tiers (60/90 Hz) and 1:1 (2160x2160@90).
    write_displayid_block(
        did4,
        0x00,
        0,
        false,
        &[
            DetailedTiming::cvt_rbv2(2048, 1536, 60, 2),
            DetailedTiming::cvt_rbv2(1920, 1440, 60, 2),
            DetailedTiming::cvt_rbv2(1600, 1200, 90, 2),
            DetailedTiming::cvt_rbv2(1280, 960, 90, 2),
            DetailedTiming::cvt_rbv2(2160, 2160, 90, 0),
        ],
    );

    edid
}

fn is_vkms_drm_card(card_dir: &Path) -> bool {
    if let Ok(target) = std::fs::read_link(card_dir.join("device")) {
        let s = target.to_string_lossy();
        if s.ends_with("/faux/pico") || s.contains("/vkms") {
            return true;
        }
    }
    std::fs::read_to_string(card_dir.join("device").join("uevent")).is_ok_and(|uevent| {
        uevent.lines().any(|line| {
            line == "DRIVER=vkms" || line == "MODALIAS=platform:vkms"
        })
    })
}

pub(in crate::desktop::virtual_display) fn apply_virtual_edids_at(
    drm_dir: &Path,
    debugfs_dri_dir: &Path,
) -> usize {
    let Ok(entries) = std::fs::read_dir(drm_dir) else {
        return 0;
    };
    let mut updated = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some((card_name, conn_name)) = name.split_once("-Virtual-") else {
            continue;
        };
        let Some(card_num) = card_name.strip_prefix("card") else {
            continue;
        };
        let Ok(vnum) = conn_name.parse::<usize>() else {
            continue;
        };
        if vnum == 0 || !is_vkms_drm_card(&drm_dir.join(card_name)) {
            continue;
        }
        let override_path = debugfs_dri_dir
            .join(card_num)
            .join(format!("Virtual-{vnum}"))
            .join("edid_override");
        if override_path.exists() {
            let edid = build_virtual_edid(vnum);
            if std::fs::write(&override_path, edid).is_ok() {
                updated += 1;
            }
        }
    }
    updated
}

fn apply_virtual_edids() {
    if unsafe { libc::geteuid() } != 0 {
        return;
    }
    let _ = apply_virtual_edids_at(Path::new(DRM_CLASS_DIR), Path::new(DEBUGFS_DRI_DIR));
}

fn pkexec_uid_from_env() -> Option<u32> {
    std::env::var("PKEXEC_UID")
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
}

fn lookup_group_gid(name: &str) -> Option<u32> {
    let c_name = CString::new(name).ok()?;
    let grp = unsafe { libc::getgrnam(c_name.as_ptr()) };
    if grp.is_null() {
        None
    } else {
        Some(unsafe { (*grp).gr_gid })
    }
}

pub(super) fn load_vkms_module() -> Result<()> {
    if Path::new(VKMS_MODULE_DIR).exists() {
        return Ok(());
    }
    let first = Command::new("modprobe")
        .args(["vkms", "create_default_dev=0"])
        .status();
    if !matches!(first, Ok(st) if st.success()) {
        let fallback = Command::new("modprobe")
            .arg("vkms")
            .status()
            .context("running modprobe vkms")?;
        ensure!(fallback.success(), "modprobe vkms failed ({fallback})");
    }
    for _ in 0..20 {
        if Path::new(VKMS_CONFIGFS_ROOT).exists() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

pub(in crate::desktop::virtual_display) fn next_disconnected_connector(
    connectors_dir: &Path,
) -> Option<(usize, PathBuf)> {
    let mut candidates: Vec<(usize, PathBuf)> = std::fs::read_dir(connectors_dir)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            let idx = name.strip_prefix("conn")?.parse::<usize>().ok()?;
            Some((idx, entry.path().join("status")))
        })
        .collect();
    candidates.sort_by_key(|(idx, _)| *idx);
    candidates.into_iter().find_map(|(idx, status_path)| {
        let status = std::fs::read_to_string(&status_path).ok()?;
        (status.trim() == "2").then_some((idx, status_path))
    })
}

pub(super) fn next_disconnected_connector_needs_privilege() -> bool {
    let Some((_, path)) = next_disconnected_connector(Path::new(VKMS_CONNECTORS_DIR)) else {
        return false;
    };
    let Ok(cstr) = CString::new(path.as_os_str().as_encoded_bytes()) else {
        return true;
    };
    unsafe { libc::access(cstr.as_ptr(), libc::W_OK) != 0 }
}

pub(in crate::desktop::virtual_display) fn apply_connector_permissions(
    connectors_dir: &Path,
    owner_uid: Option<u32>,
    group_name: Option<&str>,
) -> Result<()> {
    let gid = group_name.and_then(lookup_group_gid);
    let mode = if gid.is_some() { 0o664 } else { 0o644 };
    let is_root = unsafe { libc::geteuid() } == 0;
    let Ok(entries) = std::fs::read_dir(connectors_dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.starts_with("conn") {
            continue;
        }
        let status_path = entry.path().join("status");
        if !status_path.exists() {
            continue;
        }
        if owner_uid.is_some() || gid.is_some() {
            let Ok(c_path) = CString::new(status_path.as_os_str().as_encoded_bytes()) else {
                continue;
            };
            let uid = owner_uid.unwrap_or(u32::MAX);
            let target_gid = gid.unwrap_or(u32::MAX);
            let rc = unsafe { libc::chown(c_path.as_ptr(), uid, target_gid) };
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                if is_root {
                    return Err(err).with_context(|| {
                        format!("chown {} failed", status_path.display())
                    });
                }
            }
        }
        let perms = std::fs::Permissions::from_mode(mode);
        if let Err(err) = std::fs::set_permissions(&status_path, perms)
            && is_root
        {
            return Err(err)
                .with_context(|| format!("chmod {mode:o} {} failed", status_path.display()));
        }
    }
    Ok(())
}

fn any_drm_virtual_present(drm_dir: &Path, virtual_num: usize) -> bool {
    let suffix = format!("-Virtual-{virtual_num}");
    let Ok(entries) = std::fs::read_dir(drm_dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let fname = entry.file_name();
        fname
            .to_str()
            .is_some_and(|s| s.ends_with(&suffix) && entry.path().join("status").exists())
    })
}

fn any_connector_connected(connectors_dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(connectors_dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else {
            return false;
        };
        if !name.starts_with("conn") {
            return false;
        }
        std::fs::read_to_string(entry.path().join("status"))
            .is_ok_and(|s| s.trim() == "1")
    })
}

fn link_configfs(target: &Path, link_dir: &Path, name: &str) -> Result<()> {
    std::fs::create_dir_all(link_dir)
        .with_context(|| format!("creating {}", link_dir.display()))?;
    let link_path = link_dir.join(name);
    if !link_path.exists() {
        symlink(target, &link_path).with_context(|| {
            format!("symlinking {} -> {}", link_path.display(), target.display())
        })?;
    }
    Ok(())
}

pub(in crate::desktop::virtual_display) fn init_vkms_device_at(
    vkms_root: &Path,
    drm_dir: &Path,
    connector_count: usize,
    connect_first: bool,
    owner_uid: Option<u32>,
    group_name: Option<&str>,
) -> Result<()> {
    let count = connector_count.clamp(1, 31);
    let dev = vkms_root.join("pico");
    let connectors_dir = dev.join("connectors");
    if dev.exists() {
        apply_connector_permissions(&connectors_dir, owner_uid, group_name)?;
        if connect_first
            && !any_connector_connected(&connectors_dir)
            && let Some((_, status_path)) = next_disconnected_connector(&connectors_dir)
        {
            std::fs::write(&status_path, "1\n")
                .with_context(|| format!("writing {}", status_path.display()))?;
        }
        return Ok(());
    }

    std::fs::create_dir_all(&dev).with_context(|| format!("creating {}", dev.display()))?;
    let mut activated = false;
    for i in 0..count {
        let n = i + 1;
        let status = if connect_first && !activated && !any_drm_virtual_present(drm_dir, n) {
            activated = true;
            "1\n"
        } else {
            "2\n"
        };

        let crtc_name = format!("crtc{i}");
        let crtc_dir = dev.join("crtcs").join(&crtc_name);
        std::fs::create_dir_all(&crtc_dir)
            .with_context(|| format!("creating {}", crtc_dir.display()))?;

        let primary_dir = dev.join("planes").join(format!("primary{i}"));
        std::fs::create_dir_all(&primary_dir)
            .with_context(|| format!("creating {}", primary_dir.display()))?;
        std::fs::write(primary_dir.join("type"), "1\n")
            .with_context(|| format!("writing primary{i}/type"))?;
        link_configfs(&crtc_dir, &primary_dir.join("possible_crtcs"), &crtc_name)?;

        let cursor_dir = dev.join("planes").join(format!("cursor{i}"));
        std::fs::create_dir_all(&cursor_dir)
            .with_context(|| format!("creating {}", cursor_dir.display()))?;
        std::fs::write(cursor_dir.join("type"), "2\n")
            .with_context(|| format!("writing cursor{i}/type"))?;
        link_configfs(&crtc_dir, &cursor_dir.join("possible_crtcs"), &crtc_name)?;

        let enc_name = format!("enc{i}");
        let enc_dir = dev.join("encoders").join(&enc_name);
        std::fs::create_dir_all(&enc_dir)
            .with_context(|| format!("creating {}", enc_dir.display()))?;
        link_configfs(&crtc_dir, &enc_dir.join("possible_crtcs"), &crtc_name)?;

        let conn_dir = connectors_dir.join(format!("conn{i}"));
        std::fs::create_dir_all(&conn_dir)
            .with_context(|| format!("creating {}", conn_dir.display()))?;
        std::fs::write(conn_dir.join("status"), status)
            .with_context(|| format!("writing conn{i}/status"))?;
        link_configfs(&enc_dir, &conn_dir.join("possible_encoders"), &enc_name)?;
    }

    apply_connector_permissions(&connectors_dir, owner_uid, group_name)?;
    std::fs::write(dev.join("enabled"), "1\n").with_context(|| "enabling VKMS device pico")?;
    Ok(())
}

pub(in crate::desktop::virtual_display) fn set_connector_status_at(
    connectors_dir: &Path,
    idx: usize,
    connected: bool,
) -> Result<()> {
    ensure!(idx < 31, "invalid VKMS connector index: {idx}");
    let status_path = connectors_dir.join(format!("conn{idx}")).join("status");
    let val = if connected { "1\n" } else { "2\n" };
    std::fs::write(&status_path, val)
        .with_context(|| format!("writing {} to {}", val.trim(), status_path.display()))?;
    Ok(())
}

pub(in crate::desktop::virtual_display) fn disconnect_all_connectors_at(
    connectors_dir: &Path,
) -> Result<usize> {
    let mut entries: Vec<(usize, PathBuf)> = match std::fs::read_dir(connectors_dir) {
        Ok(rd) => rd
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name();
                let name = name.to_str()?;
                let idx = name.strip_prefix("conn")?.parse::<usize>().ok()?;
                Some((idx, entry.path().join("status")))
            })
            .collect(),
        Err(_) => return Ok(0),
    };
    entries.sort_by_key(|(idx, _)| *idx);
    let mut disconnected = 0usize;
    for (_, status_path) in entries {
        let cur = std::fs::read_to_string(&status_path).unwrap_or_default();
        if cur.trim() != "2" {
            std::fs::write(&status_path, "2\n")
                .with_context(|| format!("disconnecting {}", status_path.display()))?;
            disconnected += 1;
        }
    }
    Ok(disconnected)
}

fn remove_children_in(dir: &Path, is_file_like: bool) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let res = if is_file_like {
            std::fs::remove_file(&path)
        } else {
            std::fs::remove_dir(&path)
        };
        let _ = res;
    }
}

fn clear_links_in_group(group_dir: &Path, link_subdir: &str) {
    let Ok(entries) = std::fs::read_dir(group_dir) else {
        return;
    };
    for entry in entries.flatten() {
        remove_children_in(&entry.path().join(link_subdir), true);
    }
}

pub(in crate::desktop::virtual_display) fn teardown_vkms_at(vkms_root: &Path) -> Result<()> {
    let Ok(entries) = std::fs::read_dir(vkms_root) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let dev = entry.path();
        if !dev.is_dir() {
            continue;
        }
        let enabled = dev.join("enabled");
        if enabled.exists() {
            let _ = std::fs::write(&enabled, "0\n");
        }
        clear_links_in_group(&dev.join("planes"), "possible_crtcs");
        clear_links_in_group(&dev.join("encoders"), "possible_crtcs");
        clear_links_in_group(&dev.join("connectors"), "possible_encoders");
        remove_children_in(&dev.join("connectors"), false);
        remove_children_in(&dev.join("encoders"), false);
        remove_children_in(&dev.join("planes"), false);
        remove_children_in(&dev.join("crtcs"), false);
        let _ = std::fs::remove_dir(&dev);
    }
    Ok(())
}

fn find_cli_binary() -> Result<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if exe.file_name().and_then(|s| s.to_str()) == Some("pico-connect-linux") {
            return Ok(exe);
        }
        if let Some(parent) = exe.parent() {
            let sibling = parent.join("pico-connect-linux");
            if sibling.is_file() {
                return Ok(sibling);
            }
        }
    }
    for candidate in ["/usr/bin/pico-connect-linux", "/usr/local/bin/pico-connect-linux"] {
        let path = Path::new(candidate);
        if path.is_file() {
            return Ok(path.to_path_buf());
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join("pico-connect-linux");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    bail!(
        "could not locate pico-connect-linux binary for privileged VKMS setup"
    )
}

pub(super) fn run_privileged_cli(args: &[String]) -> Result<()> {
    let cli = find_cli_binary()?;
    let status = Command::new("pkexec")
        .arg(&cli)
        .args(args)
        .status()
        .with_context(|| format!("running pkexec {} {}", cli.display(), args.join(" ")))?;
    ensure!(
        status.success(),
        "privileged VKMS command failed ({status}): {} {}",
        cli.display(),
        args.join(" ")
    );
    Ok(())
}

pub(super) fn vkms_init(
    connector_count: usize,
    connect_first: bool,
    owner_uid: Option<u32>,
    group_name: Option<&str>,
    if_supported: bool,
) -> Result<()> {
    load_vkms_module()?;
    if !Path::new(VKMS_CONFIGFS_ROOT).exists() {
        if if_supported {
            return Ok(());
        }
        bail!("/sys/kernel/config/vkms is unavailable (kernel lacks VKMS ConfigFS support)");
    }
    let effective_uid = owner_uid.or_else(pkexec_uid_from_env);
    init_vkms_device_at(
        Path::new(VKMS_CONFIGFS_ROOT),
        Path::new(DRM_CLASS_DIR),
        connector_count,
        connect_first,
        effective_uid,
        group_name,
    )?;
    apply_virtual_edids();
    Ok(())
}

pub(super) fn vkms_set_connector(
    idx: usize,
    connected: bool,
    owner_uid: Option<u32>,
) -> Result<()> {
    let connectors_dir = Path::new(VKMS_CONNECTORS_DIR);
    if connected {
        apply_virtual_edids();
    }
    set_connector_status_at(connectors_dir, idx, connected)?;
    if let Some(uid) = owner_uid.or_else(pkexec_uid_from_env) {
        let _ = apply_connector_permissions(connectors_dir, Some(uid), None);
    }
    Ok(())
}

pub(super) fn vkms_disconnect_all() -> Result<usize> {
    disconnect_all_connectors_at(Path::new(VKMS_CONNECTORS_DIR))
}

pub(super) fn vkms_teardown() -> Result<()> {
    teardown_vkms_at(Path::new(VKMS_CONFIGFS_ROOT))?;
    let _ = Command::new("modprobe").args(["-r", "vkms"]).status();
    Ok(())
}

pub(super) fn vkms_restart(
    connector_count: usize,
    owner_uid: Option<u32>,
    group_name: Option<&str>,
    if_supported: bool,
) -> Result<()> {
    let _ = disconnect_all_connectors_at(Path::new(VKMS_CONNECTORS_DIR));
    std::thread::sleep(Duration::from_millis(100));
    vkms_teardown()?;
    std::thread::sleep(Duration::from_millis(150));
    vkms_init(connector_count, false, owner_uid, group_name, if_supported)
}

pub(super) fn restart_vkms_privileged(connector_count: usize) -> Result<()> {
    let count = connector_count
        .max(DEFAULT_VKMS_CONNECTORS)
        .clamp(1, 31);
    for (name, enabled) in crate::desktop::niri::list_virtual_outputs() {
        if enabled {
            let _ = crate::desktop::niri::set_virtual_output_enabled(&name, false, 0, 0, 0, None);
        }
    }
    let euid = unsafe { libc::geteuid() };
    if euid == 0 {
        vkms_restart(count, None, None, false)
    } else {
        run_privileged_cli(&[
            "virtual-display".into(),
            "vkms-restart".into(),
            "--connectors".into(),
            count.to_string(),
            "--uid".into(),
            euid.to_string(),
        ])
    }
}
