//! One selection binds the format to a detected device and encoder.
use pico_connect_linux::media::encoder::EncoderBackend;
use pico_connect_linux::media::encoder_probe::{self, DeviceChoices, Format};
use pico_connect_linux::media::gpu::EncoderRouting;
use pico_connect_linux::proto::ps_rpc::video_codec_config::VideoCodecType;
use rune::{El, ScrollSpec, col, row, spacer, text};
use rune_kit::{Button, ButtonVariant, Dialog, Kit};

use crate::state::{Event, Gui};
use crate::ui;

mod bench;

pub fn finish_benchmark(s: &mut Gui, report: Option<pico_connect_linux::desktop::benchmark::Report>) {
    bench::finish(s, report);
}

pub fn stop_if_inactive(s: &mut Gui) {
    if s.encoder_picker.bench.busy() && !bench::can_sample(s) {
        s.encoder_picker.bench.stop();
    }
}

fn close(s: &mut Gui) {
    s.encoder_picker.bench.stop();
    s.open = None;
}

#[derive(Default)]
pub struct Picker {
    pub devices: Option<Vec<DeviceChoices>>,
    pub scanning: bool,
    bench: bench::Bench,
}

fn refresh(s: &mut Gui) {
    if s.encoder_picker.scanning || s.encoder_picker.bench.busy() || s.demo {
        return;
    }
    s.encoder_picker.bench = Default::default();
    s.encoder_picker.scanning = true;
    let tx = s.core.tx.clone();
    s.core.rt.spawn(async move {
        let _ = tx.send(Event::Encoders(encoder_probe::detect().await));
    });
}

fn backend_name(s: &Gui, backend: EncoderBackend) -> &'static str {
    match backend {
        EncoderBackend::Auto => s.t("自动", "Auto"),
        EncoderBackend::Qsv => "Intel QSV",
        EncoderBackend::Vpl => "Intel VPL",
        EncoderBackend::Vaapi => "VA-API",
        EncoderBackend::Vulkan => "Vulkan Video",
        EncoderBackend::Nvenc => "NVENC",
        EncoderBackend::Svt => "Intel SVT",
        EncoderBackend::Software => s.t("软件编码", "Software"),
    }
}

fn format_name(format: Format) -> &'static str {
    match format.codec {
        VideoCodecType::KH265 if format.ten_bit => "HEVC 10-bit",
        VideoCodecType::KH265 => "HEVC",
        VideoCodecType::KAv1 => "AV1",
        _ => "H.264 (AVC)",
    }
}

fn current(s: &Gui) -> Format {
    Format {
        codec: s.cfg.codec,
        ten_bit: s.modern_protocol() && s.cfg.effective_bit_depth() == 10,
    }
}

fn allowed(s: &Gui, format: Format) -> bool {
    (!format.ten_bit || s.modern_protocol())
        && (format.codec != VideoCodecType::KAv1
            || pico_connect_linux::session::device_supports_av1(s.peer_name()))
}

fn pick(s: &mut Gui, id: Option<String>, backend: EncoderBackend, format: Format) {
    let pinned = backend != EncoderBackend::Auto || id.is_some();
    s.cfg.encoder_gpu = id;
    s.cfg.encoder_backend = backend;
    if pinned {
        s.cfg.encoder_routing = EncoderRouting::Global;
        s.cfg.vr_encoder = None;
        s.cfg.display_encoders.clear();
    }
    s.cfg.codec = format.codec;
    s.clamp_bitrate();
    s.open = None;
}

pub fn control(s: &Gui, k: &Kit, layer: &mut Vec<El>) -> El {
    if s.open == Some("encoder-picker") {
        dialog(s, k, layer);
    } else if s.open == Some("encoder-benchmark") {
        bench::dialog(s, k, layer);
    }
    let gpu = s
        .cfg
        .encoder_gpu
        .as_deref()
        .map(|id| format!("{} · ", id.strip_prefix("0000:").unwrap_or(id)))
        .unwrap_or_default();
    let label = format!(
        "{gpu}{} · {}   ▾",
        backend_name(s, s.cfg.encoder_backend),
        format_name(current(s))
    );
    ui::item_row(
        k,
        s.t("编码 GPU 与格式", "GPU & encoding"),
        Button::new(label)
            .variant(ButtonVariant::Outline)
            .on_press(|s: &mut Gui| {
                s.open = Some("encoder-picker");
                if s.encoder_picker.devices.is_none() {
                    refresh(s);
                }
            })
            .build(k)
            .key("encoder-picker-trigger"),
    )
}

fn software_subtitle(formats: &[Format]) -> Option<String> {
    let mut names = Vec::new();
    if formats.iter().any(|f| f.codec == VideoCodecType::KH264) {
        names.push("x264");
    }
    if formats.iter().any(|f| f.codec == VideoCodecType::KH265) {
        names.push("x265");
    }
    if formats.iter().any(|f| f.codec == VideoCodecType::KAv1) {
        names.push("aom");
    }
    (!names.is_empty()).then(|| names.join(" · "))
}

fn svt_subtitle(formats: &[Format]) -> Option<String> {
    let mut names = Vec::new();
    if formats.iter().any(|f| f.codec == VideoCodecType::KH265) {
        names.push("SVT-HEVC");
    }
    if formats.iter().any(|f| f.codec == VideoCodecType::KAv1) {
        names.push("SVT-AV1");
    }
    (!names.is_empty()).then(|| names.join(" · "))
}

fn choices(
    s: &Gui,
    k: &Kit,
    id: Option<&String>,
    backend: EncoderBackend,
    formats: &[Format],
) -> El {
    let sub = match backend {
        EncoderBackend::Software => software_subtitle(formats),
        EncoderBackend::Svt => svt_subtitle(formats),
        _ => None,
    };
    let title = if let Some(sub) = sub {
        col()
            .gap(1.0)
            .child(
                text(backend_name(s, backend))
                    .font(k.ty.ui_medium)
                    .color(k.c.text_base),
            )
            .child(text(sub).font(ui::EYEBROW).color(k.c.text_muted))
    } else {
        col().child(
            text(backend_name(s, backend))
                .font(k.ty.ui_medium)
                .color(k.c.text_base),
        )
    };
    let mut line = row()
        .w_full()
        .center_y()
        .gap(8.0)
        .px(12.0)
        .py(8.0)
        .child(title)
        .child(spacer());
    for (index, format) in Format::ALL.into_iter().enumerate() {
        if format.ten_bit || !formats.contains(&format) || !allowed(s, format) {
            continue;
        }
        let selected = s.cfg.encoder_backend == backend
            && s.cfg.encoder_gpu.as_ref() == id
            && current(s).codec == format.codec;
        let key = format!(
            "encode-{}-{backend:?}-{index}",
            id.map_or("default", String::as_str)
        );
        let gpu = id.cloned();
        line = line.child(
            Button::new(format_name(format))
                .variant(if selected {
                    ButtonVariant::Submit
                } else {
                    ButtonVariant::Outline
                })
                .on_press(move |s: &mut Gui| pick(s, gpu.clone(), backend, format))
                .build(k)
                .key(key),
        );
    }
    line
}

fn dialog(s: &Gui, k: &Kit, layer: &mut Vec<El>) {
    let picker = &s.encoder_picker;
    let devices = picker.devices.as_deref().unwrap_or_default();
    let mut list = col().w_full().px(16.0).pb(12.0).gap(14.0);
    let formats: Vec<_> = Format::ALL
        .into_iter()
        .filter(|f| {
            !f.ten_bit
                && allowed(s, *f)
                && devices
                    .iter()
                    .flat_map(|d| &d.encoders)
                    .any(|e| e.formats.contains(f))
        })
        .collect();
    if formats.is_empty() {
        list = list.child(
            Button::new(s.t("自动选择 GPU 和编码器", "Automatic GPU and encoder"))
                .on_press(|s: &mut Gui| {
                    s.cfg.encoder_gpu = None;
                    s.cfg.encoder_backend = EncoderBackend::Auto;
                    s.open = None;
                })
                .build(k)
                .key("encode-auto"),
        );
        if !picker.scanning {
            list = list.child(
                ui::muted(
                    k,
                    s.t(
                        "未检测到可用格式，请检查驱动和编码库后重新检测。",
                        "No formats detected. Check drivers and codec libraries, then rescan.",
                    ),
                )
                .wrap(),
            );
        }
    } else {
        list = list.child(ui::group(
            k,
            "",
            None,
            vec![choices(s, k, None, EncoderBackend::Auto, &formats)],
        ));
        for device in devices {
            let rows: Vec<_> = device
                .encoders
                .iter()
                .filter(|e| e.formats.iter().any(|&f| allowed(s, f)))
                .map(|e| {
                    let line = choices(s, k, device.id.as_ref(), e.backend, &e.formats);
                    if e.backend == EncoderBackend::Svt
                        && e.formats
                            .iter()
                            .any(|f| f.codec == VideoCodecType::KH265 && allowed(s, *f))
                    {
                        return col().w_full().child(line).child(
                            col().w_full().px(12.0).pb(10.0).child(
                                text(s.t(
                                    "⚠ 高内存警告：SVT-HEVC（HEVC / HEVC 10-bit）每路约占 2.3–3.3 GB 物理内存与 96 线程（双屏或双目 VR 约 4.6–6.6 GB），16 GB 内存设备慎用；SVT-AV1 仅约 47 MB。",
                                    "⚠ High memory warning: SVT-HEVC (HEVC / 10-bit) uses ~2.3–3.3 GB RAM and 96 threads per stream (~4.6–6.6 GB for dual displays / stereo VR); SVT-AV1 uses ~47 MB.",
                                ))
                                .font(ui::EYEBROW)
                                .color(k.c.danger.icon)
                                .w_full()
                                .wrap()
                                .key("svt-hevc-warning"),
                            ),
                        );
                    }
                    let Some(ready) = device.desktop_vulkan else { return line };
                    if e.backend != EncoderBackend::Nvenc || !e.formats.iter().any(|f| {
                        !f.ten_bit && matches!(f.codec, VideoCodecType::KH264 | VideoCodecType::KH265)
                            && allowed(s, *f)
                    }) {
                        return line;
                    }
                    let (caption, hint) = if ready {
                        (s.t("桌面 · Vulkan NV12 → NVENC", "Desktop · Vulkan NV12 → NVENC"),
                         s.t("仅适用于兼容的采集方式和 8 位 AVC / HEVC，实际路径取决于采集源。",
                             "Requires compatible capture and 8-bit AVC/HEVC. The active path depends on the source."))
                    } else {
                        (s.t("桌面 · Vulkan NV12 转换未确认", "Desktop · Vulkan NV12 conversion unverified"),
                         s.t("仍可选择 NVENC。", "NVENC remains selectable."))
                    };
                    // Keep the caption inside the NVENC row, not across a group divider.
                    col().w_full().child(line).child(
                        col().w_full().px(12.0).pb(10.0).child(
                            ui::muted(k, caption).w_full().wrap().help(hint)
                                .key(format!("desktop-vulkan-{}", device.id.as_deref().unwrap_or_default())),
                        ),
                    )
                })
                .collect();
            if !rows.is_empty() {
                list = list.child(ui::group(k, &device.label, None, rows).key(format!(
                    "encoder-device-{}",
                    device.id.as_deref().unwrap_or("cpu")
                )));
            }
        }
    }
    let mut footer = row().w_full().center_y().gap(12.0);
    if picker.scanning {
        footer = footer
            .child(ui::muted(k, s.t("正在查询编码能力…", "Querying encoder capabilities…")).role("status"));
    } else {
        footer = footer.child(
            Button::new(s.t("重新检测", "Rescan"))
                .variant(ButtonVariant::Ghost)
                .on_press(refresh)
                .build(k)
                .key("encoder-rescan"),
        );
    }
    if !picker.scanning {
        footer = footer.child(Button::new(s.t("编码测速", "Benchmark"))
            .variant(ButtonVariant::Outline)
            .on_press(|s: &mut Gui| s.open = Some("encoder-benchmark"))
            .build(k).key("encoder-benchmark"));
    }
    footer = footer.child(spacer()).child(
        Button::new(s.t("取消", "Cancel"))
            .variant(ButtonVariant::Outline)
            .on_press(|s: &mut Gui| s.open = None)
            .build(k)
            .key("encoder-cancel"),
    );
    Dialog::new("encoder-picker", s.t("选择 GPU、编码器与视频格式", "Choose GPU, encoder and video format"))
        .description(s.t("仅显示本机报告且符合当前协议的格式。点击选择，重启服务后生效。",
            "Select a detected format compatible with the current protocol. Restart the service to apply."))
        .open(true).width(720.0).height(520.0)
        .on_close(|s: &mut Gui| s.open = None).close_label(s.t("关闭", "Close"))
        .child(col().w_full().grow(1.0).shrink().min_h(0.0).scroll(ScrollSpec::default()).child(list).key("encoder-list"))
        .footer(footer).build(k,layer);
}
