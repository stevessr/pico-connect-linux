use rune::El;
use rune_kit::Kit;

use pico_connect_linux::media::encoder::EncoderBackend;
use pico_connect_linux::media::gpu::EncoderSelection;
use pico_connect_linux::proto::ps_rpc::video_codec_config::VideoCodecType;

use crate::state::Gui;
use crate::ui::{explained, item, muted, seg};

use super::gamut;

pub(super) fn qsv_color_rows(s: &Gui, k: &Kit) -> [El; 4] {
    let c = &s.cfg;
    let format_hint = if !s.modern_protocol() {
        s.t("当前 10.x 协议仅用 NV12。P010 偏好会保留，需现代协议及 HEVC。",
            "10.x uses NV12. P010 is saved for modern HEVC sessions.")
    } else if c.codec != VideoCodecType::KH265 {
        s.t("当前编码使用 NV12。P010 需切换到 HEVC，不会开启 HDR。",
            "NV12 with the current codec. P010 requires HEVC and stays SDR.")
    } else {
        s.t("原生 QSV 桌面。P010 为 10 位 SDR，不会开启 HDR。",
            "Native QSV desktop. P010 is 10-bit SDR, not HDR.")
    };
    [
        item(k, s.t("QSV 色彩矩阵", "QSV color matrix"),
            seg(k, &["BT.709", "BT.601"], Some(usize::from(c.qsv_color.bt601)),
                |s, i| s.cfg.qsv_color.bt601 = i == 1)).key("qsv-matrix"),
        gamut::preview(s, k),
        item(k, s.t("QSV 色彩范围", "QSV range"),
            seg(k, &[s.t("有限", "Limited"), s.t("全范围", "Full")],
                Some(usize::from(c.qsv_color.full_range)), |s, i| s.cfg.qsv_color.full_range = i == 1)).key("qsv-range"),
        explained(k, if !s.modern_protocol() {
            s.t("QSV 像素格式（10.x 固定 NV12）", "QSV format (10.x: NV12 only)")
        } else if c.codec == VideoCodecType::KH264 {
            s.t("QSV 像素格式（H.264 固定 NV12）", "QSV format (H.264: NV12 only)")
        } else {
            s.t("QSV 像素格式", "QSV pixel format")
        },
            format_hint,
            if s.modern_protocol() {
                seg(k, &["NV12 · 8 bit", "P010 · 10 bit"], Some(usize::from(c.qsv_color.p010)),
                    |s, i| s.cfg.qsv_color.p010 = i == 1)
            } else {
                muted(k, "NV12")
            }).key("qsv-format"),
    ]
}

pub(super) fn selection_id(sel: Option<&EncoderSelection>) -> String {
    let Some(sel) = sel else {
        return "follow".to_owned();
    };
    let tag = match sel.backend {
        EncoderBackend::Auto => "auto",
        EncoderBackend::Nvenc => "nvenc",
        EncoderBackend::Qsv => "qsv",
        EncoderBackend::Vpl => "vpl",
        EncoderBackend::Vaapi => "vaapi",
        EncoderBackend::Vulkan => "vulkan",
        EncoderBackend::Svt => "svt",
        EncoderBackend::Software => "software",
    };
    match &sel.gpu {
        Some(gpu) if !gpu.is_empty() => format!("{tag}:{gpu}"),
        _ => tag.to_owned(),
    }
}

pub(super) fn parse_selection_id(id: &str) -> Option<EncoderSelection> {
    if id == "follow" {
        return None;
    }
    let (tag, gpu) = match id.split_once(':') {
        Some((b, g)) if !g.is_empty() => (b, Some(g.to_owned())),
        _ => (id, None),
    };
    let backend = match tag {
        "auto" => EncoderBackend::Auto,
        "nvenc" => EncoderBackend::Nvenc,
        "qsv" => EncoderBackend::Qsv,
        "vpl" => EncoderBackend::Vpl,
        "vaapi" => EncoderBackend::Vaapi,
        "vulkan" => EncoderBackend::Vulkan,
        "svt" | "svt_hevc" | "svt-hevc" => EncoderBackend::Svt,
        "software" => EncoderBackend::Software,
        _ => return None,
    };
    Some(EncoderSelection::new(backend, gpu))
}

fn selection_label(s: &Gui, sel: &EncoderSelection) -> String {
    let backend = match sel.backend {
        EncoderBackend::Auto => s.t("自动", "Auto"),
        EncoderBackend::Nvenc => "NVIDIA NVENC",
        EncoderBackend::Qsv => "Intel QSV",
        EncoderBackend::Vpl => "Intel VPL (oneVPL)",
        EncoderBackend::Vaapi => "VA-API",
        EncoderBackend::Vulkan => "Vulkan Video",
        EncoderBackend::Svt => "Intel SVT",
        EncoderBackend::Software => s.t("软件编码", "Software"),
    };
    match &sel.gpu {
        Some(gpu) if !gpu.is_empty() => {
            format!("{backend} · {}", gpu.strip_prefix("0000:").unwrap_or(gpu))
        }
        _ => backend.to_owned(),
    }
}

pub(super) fn encoder_choice_options(
    s: &Gui,
    follow_label: String,
    current: Option<&EncoderSelection>,
) -> Vec<(String, String)> {
    let mut opts = vec![
        ("follow".to_owned(), follow_label),
        ("auto".to_owned(), s.t("自动选择", "Auto").to_owned()),
    ];
    if let Some(devices) = &s.encoder_picker.devices {
        for dev in devices {
            for enc in &dev.encoders {
                let sel = EncoderSelection::new(enc.backend, dev.id.clone());
                let id = selection_id(Some(&sel));
                if !opts.iter().any(|(existing, _)| existing == &id) {
                    opts.push((id, selection_label(s, &sel)));
                }
            }
        }
    } else {
        for gpu in &s.encoder_gpus {
            for backend in [
                EncoderBackend::Nvenc,
                EncoderBackend::Qsv,
                EncoderBackend::Vpl,
                EncoderBackend::Vaapi,
                EncoderBackend::Vulkan,
            ] {
                if !gpu.supports(backend) {
                    continue;
                }
                let sel = EncoderSelection::new(backend, Some(gpu.id.clone()));
                let id = selection_id(Some(&sel));
                if !opts.iter().any(|(existing, _)| existing == &id) {
                    opts.push((id, selection_label(s, &sel)));
                }
            }
        }
        opts.push(("software".to_owned(), s.t("软件编码", "Software").to_owned()));
        opts.push(("svt".to_owned(), "Intel SVT".to_owned()));
    }
    if let Some(sel) = current {
        let id = selection_id(Some(sel));
        if !opts.iter().any(|(existing, _)| existing == &id) {
            opts.push((id, selection_label(s, sel)));
        }
    }
    opts
}
