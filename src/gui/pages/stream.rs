use rune::{El, col, el, row, text};
use rune_kit::{Button, ButtonVariant, Kit, NumberField, TextInput};

use pico_connect_linux::media::encoder::{CaptureSource, EncoderBackend};
use pico_connect_linux::proto::ps_rpc::package_config::PackageType;
use pico_connect_linux::proto::ps_rpc::video_codec_config::VideoCodecType;
use pico_connect_linux::runtime::NetworkPriority;
use pico_connect_linux::vr::session::VrFrameSource;

use crate::actions::VrChange;
use crate::state::Gui;
use crate::ui::{group, item, item_block, muted, explained, seg, select, select_owned, slider_item, switch, info};

/// Per-eye render presets: (preset id, name, width, height).
pub const VR_PRESETS: [(&str, &str, u32, u32); 10] = [
    ("smooth", "Smooth", 1728, 1728),
    ("sd", "SD", 1920, 1920),
    ("p4u", "P4U", 2160, 2160),
    ("hd", "HD", 2208, 2208),
    ("ultra", "Ultra", 2592, 2592),
    ("uhd", "UHD", 3120, 3120),
    ("uhdplus", "UHD+", 3480, 3480),
    ("legend", "Legend", 4320, 4320),
    ("legendplus", "Legend+", 5184, 5184),
    ("legendplus", "DP Max", 5600, 5176),
];
const REFRESH: [u32; 3] = [72, 90, 120];
const BITRATE_PICKS: [u32; 8] = [100, 150, 300, 500, 600, 800, 1000, 1200];
const COLOR_MODES: [(&str, &str, &str); 4] = [
    ("default", "默认", "Default"),
    ("vivid", "鲜艳", "Vivid"),
    ("bright", "明亮", "Bright"),
    ("natural", "自然", "Natural"),
];

pub fn show_wifi_cap(s: &Gui) -> bool {
    !s.modern_protocol() || s.cfg.uses_fixed_aadt(s.peer_name())
        || (s.cfg.app_version_name.is_none() && s.peer_name().is_none())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamTab {
    Vr,
    Desktop,
    Shared,
}

type Panel = (&'static str, &'static str, El);

impl StreamTab {
    pub const ALL: [Self; 3] = [Self::Vr, Self::Desktop, Self::Shared];

    pub fn label(self, s: &Gui) -> &'static str {
        match self {
            Self::Vr => "VR",
            Self::Desktop => s.t("桌面", "Desktop"),
            Self::Shared => s.t("配置", "Configuration"),
        }
    }

    pub fn panels(self, s: &Gui, k: &Kit, layer: &mut Vec<El>) -> Vec<Panel> {
        match self {
            Self::Vr => vr_panels(s, k, layer),
            Self::Desktop => desktop_panels(s, k, layer),
            Self::Shared => shared_panels(s, k, layer),
        }
    }
}

pub fn view(s: &Gui, k: &Kit, layer: &mut Vec<El>) -> crate::ui::PageContent {
    let actions = row()
        .gap(10.0)
        .child(Button::new(s.t("载入 P4U 推荐配置", "Load P4U baseline"))
            .variant(ButtonVariant::Outline)
            .on_press(|s: &mut Gui| s.request(crate::feedback::Action::Baseline))
            .build(k).key("load-profile"))
        .child(
            Button::new(s.t("同步画质到头显", "Send picture settings"))
                .variant(ButtonVariant::Outline)
                .on_press(|s: &mut Gui| s.push_config_with_toast())
                .build(k).key("push-picture"),
        );

    crate::ui::page(
        k,
        s.stream_tab.label(s),
        Some(actions),
        s.stream_tab.panels(s, k, layer),
    )
}

fn vr_panels(s: &Gui, k: &Kit, layer: &mut Vec<El>) -> Vec<Panel> {
    let c = &s.cfg;
    let live = info(k, s.t("实时生效", "Live"));
    // ---- VR ---------------------------------------------------------------------------
    let presets = {
        let tile = |i: usize| {
            let (id, name, w, h) = VR_PRESETS[i];
            let on = c.vr_width == w && c.vr_height == h;
            let res = if w == h {
                format!("{w}²")
            } else {
                format!("{w}×{h}")
            };
            col()
                .gap(2.0)
                .px(12.0)
                .py(10.0)
                .radius(9.0)
                .border(1.0, if on { k.c.bg_accent } else { k.c.border_weak })
                .fill(if on {
                    k.c.bg_accent.alpha(0.12)
                } else {
                    k.c.layer_02
                })
                .hover_fill(if on {
                    k.c.bg_accent.alpha(0.16)
                } else {
                    k.c.hover
                })
                .child(text(name).font(k.ty.ui_medium).color(if on {
                    k.c.text_strong
                } else {
                    k.c.text_base
                }))
                .child(text(res).font(k.ty.small).color(k.c.text_muted))
                .on_press(move |s: &mut Gui| s.set_vr_resolution(w, h, Some(id)))
                .key(format!("preset-{i}"))
        };
        let custom = row()
            .gap(8.0)
            .center_y()
            .child(
                NumberField::new(&s.vr_w_field)
                    .label(s.t("单眼宽度", "Per-eye width"))
                    .on_edit(|s: &mut Gui| &mut s.vr_w_field)
                    .integer()
                    .range(320.0..=8192.0)
                    .step(16.0)
                    .suffix(" W")
                    .on_commit(|s: &mut Gui, v| {
                        if let Some(v) = v {
                            let h = s.cfg.vr_height;
                            s.set_vr_resolution(v as u32, h, None);
                        }
                    })
                    .build(k)
                    .w(110.0)
                    .key("vr-w"),
            )
            .child(text("×").color(k.c.text_faint))
            .child(
                NumberField::new(&s.vr_h_field)
                    .label(s.t("单眼高度", "Per-eye height"))
                    .on_edit(|s: &mut Gui| &mut s.vr_h_field)
                    .integer()
                    .range(320.0..=8192.0)
                    .step(16.0)
                    .suffix(" H")
                    .on_commit(|s: &mut Gui, v| {
                        if let Some(v) = v {
                            let w = s.cfg.vr_width;
                            s.set_vr_resolution(w, v as u32, None);
                        }
                    })
                    .build(k)
                    .w(110.0)
                    .key("vr-h"),
            );
        col()
            .w_full()
            .gap(8.0)
            .child(
                el().w_full()
                    .equal_columns(5)
                    .gap(8.0)
                    .children((0..VR_PRESETS.len()).map(tile)),
            )
            .child(row().pt(4.0).child(custom))
    };
    let max_mbps = c.max_vr_bitrate_kbps() / 1000;
    let mbps = (c.vr_bitrate_kbps / 1000).clamp(20, max_mbps);
    let mut picks: Vec<_> = (20..=max_mbps).step_by(10).collect();
    if !picks.contains(&mbps) { picks.push(mbps); }
    // Common presets first, then retain the full range of the previous slider.
    picks.sort_by_key(|m| (!BITRATE_PICKS.contains(m), *m));
    let bitrate = select_owned(s, k, layer, "vr-bitrate",
        picks.into_iter().map(|m| (m.to_string(), format!("{m} Mbps"))).collect(),
        &mbps.to_string(), |s, id| {
            if let Ok(m) = id.parse::<u32>() {
                s.cfg.vr_bitrate_kbps = (m * 1000).min(s.cfg.max_vr_bitrate_kbps());
            }
        });
    let sources = [
        VrFrameSource::Auto,
        VrFrameSource::SteamVrOnly,
        VrFrameSource::TestScene,
    ];
    let wifi_label = s.t("无线 VR 初始总码率上限", "Wi-Fi VR initial total bitrate limit");
    let mut vr_rows = vec![
        explained(k, wifi_label, s.t("推荐从 120 Mbps 起步；1200 Mbps 为实验性上限，实际吞吐受 Wi-Fi 与编码器限制。USB 不使用此上限。", "Start at 120 Mbps; 1200 Mbps is experimental and actual throughput depends on Wi-Fi and the encoder. USB is not capped by this setting."),
            crate::ui::slider(k, wifi_label,
            "p4u-wifi-cap", (c.p4u_tcp_max_bitrate_kbps / 1000) as f32, 20.0..=1200.0, 5.0,
                format!("{} Mbps", c.p4u_tcp_max_bitrate_kbps / 1000),
                |s, v, _| s.cfg.p4u_tcp_max_bitrate_kbps = v as u32 * 1000)),
    ];
    if !show_wifi_cap(s) { vr_rows.clear(); }
    let vr = group(
        k,
        "VR",
        Some(info(k, s.t("码率和画面来源需重启服务", "Restart for bitrate and frame source"))),
        { let mut rows = vec![
            item_block(k, s.t("单眼分辨率", "Per-eye resolution"), None, presets),
            item(
                k,
                s.t("刷新率", "Refresh rate"),
                select_owned(s, k, layer, "vr-refresh",
                    REFRESH.iter().map(|f| (f.to_string(), format!("{f} Hz"))).collect(),
                    &c.vr_fps.to_string(), |s, id| {
                        if let Ok(fps) = id.parse::<u32>() {
                            if REFRESH.contains(&fps) { s.cfg.vr_fps = fps; s.apply_vr(VrChange::RefreshRate); }
                        }
                    }),
            ),
            explained(k, s.t("双眼总码率上限", "Total stereo bitrate limit"), s.t("1200 Mbps 为实验性配置上限，非 Wi-Fi 实际吞吐保证。", "1200 Mbps is experimental, not guaranteed Wi-Fi throughput."), bitrate).key("vr-bitrate"),
            item(
                k,
                s.t("画面来源", "Frame source"),
                seg(
                    k,
                    &[
                        s.t("自动", "Auto"),
                        "SteamVR",
                        s.t("测试场景", "Test scene"),
                    ],
                    sources.iter().position(|x| *x == c.vr_frame_source),
                    move |s, i| s.cfg.vr_frame_source = sources[i],
                ),
            ),
        ]; rows.append(&mut vr_rows); rows },
    );

    // ---- Picture (live) ---------------------------------------------------------------
    let live_switch = |on: bool, f: fn(&mut Gui)| {
        switch(k, on, move |s| {
            f(s);
            s.push_config();
        })
    };
    let picture = group(
        k,
        s.t("画质", "Picture"),
        Some(live),
        vec![
            item(
                k,
                s.t("补帧", "Frame interpolation"),
                switch(k, c.asw_enabled, |s| {
                    s.cfg.asw_enabled = !s.cfg.asw_enabled;
                    s.set_half_frame_rate();
                    s.push_config();
                }),
            ),
            item(
                k,
                s.t("注视点串流", "Foveated streaming"),
                if c.uses_fixed_aadt(s.peer_name()) || !c.supports_eye_tracking(s.peer_name()) {
                    crate::ui::muted(k, s.t("Fixed-AADT（无眼动）", "Fixed-AADT (no eye tracking)"))
                } else {
                    switch(k, c.stream_live_gaze, |s| {
                        s.cfg.stream_live_gaze = !s.cfg.stream_live_gaze;
                        s.apply_stream_live_gaze();
                    })
                },
            ),
            item(
                k,
                s.t("超分辨率", "Super resolution"),
                live_switch(c.super_resolution, |s| {
                    s.cfg.super_resolution = !s.cfg.super_resolution
                }),
            ),
            explained(
                k,
                s.t("无线 VR 动态码率", "Adaptive Wi-Fi VR bitrate"), s.t(
                "拥塞时自动降码率，双眼传输稳定后逐步升至总码率上限。关闭后固定在起始码率。USB 和 DP-VR 不受影响。",
                "Back off on congestion, then increase toward the stereo limit while both eyes stream smoothly. Off fixes the starting rate. Does not affect USB or DP-VR.",
            ),
                live_switch(c.auto_bitrate, |s| {
                    s.cfg.auto_bitrate = !s.cfg.auto_bitrate;
                    if let Some(h) = &s.core.handle {
                        h.set_live_config(&s.cfg);
                    }
                }),
            ).key("adaptive-bitrate"),
            item(
                k,
                s.t("帧缓冲", "Frame buffer"),
                live_switch(c.frame_buffer, |s| s.cfg.frame_buffer = !s.cfg.frame_buffer),
            ),
            item(
                k,
                s.t("性能面板", "Performance overlay"),
                live_switch(c.performance_panel, |s| {
                    s.cfg.performance_panel = !s.cfg.performance_panel
                }),
            ),
            item(k, s.t("头显性能面板状态", "Headset overlay status"), muted(k, match s.st.peer_performance_panel { Some(true) => s.t("头显报告已打开", "Peer reports open"), Some(false) => s.t("头显报告已关闭", "Peer reports closed"), None => s.t("尚无头显状态回传", "Awaiting peer state") })),
            slider_item(
                k,
                s.t("VR 锐化", "VR sharpening"),
                "sharpen",
                c.sharpen_rate as f32,
                0.0..=100.0,
                1.0,
                format!("{}%", c.sharpen_rate),
                |s, v, done| {
                    s.cfg.sharpen_rate = v as u32;
                    if done {
                        s.push_config();
                    }
                },
            ),
            slider_item(
                k,
                "Gamma",
                "gamma",
                c.gamma,
                0.5..=1.5,
                0.05,
                format!("{:.2}", c.gamma),
                |s, v, done| {
                    s.cfg.gamma = (v * 20.0).round() / 20.0;
                    if done {
                        s.push_config();
                    }
                },
            ),
            item(
                k,
                s.t("色彩", "Color"),
                seg(
                    k,
                    &COLOR_MODES.map(|(_, zh, en)| s.t(zh, en)),
                    COLOR_MODES.iter().position(|m| m.0 == c.color_mode),
                    |s, i| {
                        s.cfg.color_mode = COLOR_MODES[i].0.to_owned();
                        s.push_config();
                    },
                ),
            ),
        ],
    );

    vec![
        ("stream-vr", "VR", vr),
        ("stream-picture", s.t("VR 画质", "VR picture"), picture),
    ]
}

fn desktop_panels(s: &Gui, k: &Kit, layer: &mut Vec<El>) -> Vec<Panel> {
    let c = &s.cfg;
    let restart = info(k, s.t("重启服务后生效", "Applies on restart"));
    // ---- Desktop ----------------------------------------------------------------------
    let capture = [
        ("auto", CaptureSource::Auto, "Auto"),
        ("x11", CaptureSource::X11, "X11"),
        (
            "screencopy",
            CaptureSource::Screencopy,
            "Wayland screencopy",
        ),
        ("pipewire", CaptureSource::PipeWire, "PipeWire"),
        ("test", CaptureSource::TestPattern, ""),
    ];
    let cap_id = capture
        .iter()
        .find(|x| x.1 == c.capture_source)
        .map_or("auto", |x| x.0);
    let desktop = group(
        k,
        s.t("桌面", "Desktop"),
        Some(restart),
        vec![
            item(
                k,
                s.t("采集方式", "Capture"),
                select(
                    s,
                    k,
                    layer,
                    "capture",
                    capture
                        .iter()
                        .map(|(id, _, l)| {
                            (
                                *id,
                                if l.is_empty() {
                                    s.t("测试画面", "Test pattern").to_owned()
                                } else {
                                    (*l).to_owned()
                                },
                            )
                        })
                        .collect(),
                    cap_id,
                    move |s, v| {
                        if let Some(x) = capture.iter().find(|x| x.0 == v) {
                            s.cfg.capture_source = x.1;
                        }
                    },
                ),
            ),
            item(
                k,
                s.t("刷新率上限", "Refresh rate limit"),
                {
                    let mut options = vec![("0".to_owned(), s.t("自动（跟随屏幕）", "Auto (follow display)").to_owned())];
                    options.extend([30u32,45,60,72,90,120].into_iter().map(|f| (f.to_string(),format!("{f} Hz"))));
                    let current = c.desktop_fps.to_string();
                    if !options.iter().any(|(id,_)| id == &current) { options.push((current.clone(),format!("{} Hz",c.desktop_fps))); }
                    select_owned(s,k,layer,"desk-fps",options,&current,|s,id| {
                        if let Ok(fps)=id.parse::<u32>() { s.cfg.desktop_fps=if fps==0 {0} else {fps.clamp(30,120)}; }
                    })
                },
            ),
            explained(k,s.t("动态分辨率（实验性）","Dynamic resolution (experimental)"), s.t("仅原生 Niri/NVENC，使用支持的同宽高比模式；不改变系统显示模式，重启生效。","Native Niri/NVENC only; supported same-aspect modes, unchanged OS mode. Restart to apply."),
                switch(k,c.desktop_dynamic_resolution,|s|s.cfg.desktop_dynamic_resolution=!s.cfg.desktop_dynamic_resolution)),
            item(
                k,
                s.t("头显刷新率同步", "Headset refresh sync"),
                switch(k, c.auto_headset_refresh, |s| {
                    s.cfg.auto_headset_refresh = !s.cfg.auto_headset_refresh
                }),
            ),
            slider_item(
                k,
                s.t("码率", "Bitrate"),
                "desk-br",
                (c.desktop_bitrate_kbps / 1000) as f32,
                5.0..=100.0,
                1.0,
                format!("{} Mbps", c.desktop_bitrate_kbps / 1000),
                |s, v, _| s.cfg.desktop_bitrate_kbps = v as u32 * 1000,
            ),
        ],
    );

    let picture = group(
        k,
        s.t("画质", "Picture"),
        Some(info(k, s.t("实时生效", "Live"))),
        vec![
            slider_item(
                k,
                s.t("桌面锐化", "Desktop sharpening"),
                "dsharpen",
                c.desktop_sharpen_rate as f32,
                0.0..=100.0,
                1.0,
                format!("{}%", c.desktop_sharpen_rate),
                |s, v, done| {
                    s.cfg.desktop_sharpen_rate = v as u32;
                    if done {
                        s.push_config();
                    }
                },
            ),
        ],
    );
    vec![
        ("stream-desktop", s.t("桌面", "Desktop"), desktop),
        ("stream-desktop-picture", s.t("桌面画质", "Desktop picture"), picture),
    ]
}

fn shared_panels(s: &Gui, k: &Kit, layer: &mut Vec<El>) -> Vec<Panel> {
    let c = &s.cfg;
    let restart = info(k, s.t("重启服务后生效", "Applies on restart"));
    let modern = s.modern_protocol();
    let sdk1067 = c.protocol_profile(s.peer_name()) == pico_connect_linux::session::ProtocolProfile::Sdk1067;


    // ---- Encoding -------------------------------------------------------------------
    let codecs = [
        VideoCodecType::KH264,
        VideoCodecType::KH265,
        VideoCodecType::KAv1,
    ];
    let mut enc_rows = vec![item(
        k,
        s.t("视频编码", "Video codec"),
        seg(
            k,
            &["H.264 (AVC)", "HEVC", "AV1"],
            codecs.iter().position(|x| *x == c.codec),
            move |s, i| {
                s.cfg.codec = codecs[i];
                s.clamp_bitrate();
            },
        ),
    )];
    if modern && c.codec == VideoCodecType::KH265 {
        enc_rows.push(item(
            k,
            "10-bit",
            switch(k, c.bit_depth_10, |s| {
                s.cfg.bit_depth_10 = !s.cfg.bit_depth_10
            }),
        ));
    }
    let backends = [
        ("auto", s.t("自动", "Auto"), EncoderBackend::Auto),
        ("nvenc", "NVIDIA NVENC", EncoderBackend::Nvenc),
        ("qsv", "Intel Quick Sync (QSV)", EncoderBackend::Qsv),
        ("vaapi", "VA-API", EncoderBackend::Vaapi),
        ("cpu", s.t("软件编码 (CPU)", "Software (CPU)"), EncoderBackend::Software),
    ];
    let backend_id = backends.iter().find(|b| b.2 == c.encoder_backend).unwrap().0;
    enc_rows.push(item(
        k,
        s.t("编码器", "Encoder"),
        select(
            s, k, layer, "encoder-backend",
            backends.iter().map(|&(id, label, _)| (id, label.into())).collect(),
            backend_id,
            move |s, id| {
                let Some(&(_, _, backend)) = backends.iter().find(|b| b.0 == id) else { return };
                s.cfg.encoder_backend = backend;
                if let Some(id) = &s.cfg.encoder_gpu
                    && !s.encoder_gpus.iter().any(|g| g.id == *id && g.supports(backend))
                {
                    s.cfg.encoder_gpu = None;
                }
            },
        ),
    ));
    if c.encoder_backend != EncoderBackend::Software {
        let mut gpus = vec![("auto".to_owned(), s.t("自动", "Auto").to_owned())];
        for gpu in s.encoder_gpus.iter().filter(|g| g.supports(c.encoder_backend)) {
            gpus.push((gpu.id.clone(), gpu.label.clone()));
        }
        if let Some(id) = &c.encoder_gpu && !gpus.iter().any(|g| g.0 == *id) {
            gpus.push((id.clone(), format!("{} · {id}", s.t("不可用", "Unavailable"))));
        }
        enc_rows.push(explained(
            k,
            s.t("编码 GPU", "Encoding GPU"),
            s.t("仅选择编码显卡，不改变桌面采集设备。编码器自动时，指定 Intel 使用 QSV，NVIDIA 使用 NVENC，其余使用 VA-API。硬件支持取决于显卡、驱动和 FFmpeg。",
                "Selects the encoder, not the capture device. With Auto, a selected Intel GPU uses QSV, NVIDIA uses NVENC, others use VA-API. Codec support depends on the GPU, driver and FFmpeg."),
            select_owned(s, k, layer, "encoder-gpu", gpus, c.encoder_gpu.as_deref().unwrap_or("auto"),
                |s, id| s.cfg.encoder_gpu = (id != "auto").then(|| id.to_owned())),
        ));
    }
    let qsv = c.encoder_backend == EncoderBackend::Qsv
        || (c.encoder_backend == EncoderBackend::Auto && s.encoder_gpus.iter().any(|gpu| {
            Some(&gpu.id) == c.encoder_gpu.as_ref() && gpu.preferred() == EncoderBackend::Qsv
        }));
    if qsv && c.codec == VideoCodecType::KH265 {
        enc_rows.push(crate::ui::row_pad(muted(k, s.t(
            "部分 Intel 显卡仍会输出 HEVC B 帧。若头显卡顿，请改用 H.264 (AVC)。",
            "Some Intel GPUs emit HEVC B-frames. If playback stalls, try H.264 (AVC).",
        ))));
    }
    let packet = select(
        s,
        k,
        layer,
        "packet",
        if modern {
            vec![("ext", "DynamicExtension".into()), ("dyn", "Dynamic".into()), ("raw", "Raw Annex-B".into())]
        } else if sdk1067 {
            vec![("dyn", "Dynamic · 48 B".into()), ("ext1067", s.t("DynamicExtension · 实验", "DynamicExtension · experimental").into()), ("raw", "Raw Annex-B".into())]
        } else {
            vec![("dyn", "Dynamic · 48 B".into()), ("raw", "Raw Annex-B".into())]
        },
        match c.headset_package_type(s.peer_name()) {
            PackageType::KDynamicExtension if sdk1067 => "ext1067",
            PackageType::KDynamicExtension => "ext",
            PackageType::KDynamic => "dyn",
            _ => "raw",
        },
        |s, v| {
            s.cfg.experimental_1067_dynamic_extension = v == "ext1067";
            s.cfg.package_type = match v {
                "ext" | "ext1067" => PackageType::KDynamicExtension,
                "dyn" => PackageType::KDynamic,
                _ => PackageType::KRaw,
            }
        },
    );
    let label = s.t("封装格式", "Packet format");
    enc_rows.push(if sdk1067 {
        explained(k, label, if c.experimental_1067_dynamic_extension && c.package_type == PackageType::KDynamicExtension {
            s.t("10.6.7 原生扩展封包实验模式：8-bit、基础 TLV。若头显拒绝或黑屏，停止串流并切回 Dynamic 48 B，再重启服务。",
                "10.6.7 experimental extension framing: 8-bit, basic TLVs. If rejected or black-screened, stop streaming, select Dynamic 48 B and restart.")
        } else {
            s.t("10.6.7 兼容模式：8-bit，默认 Dynamic 48 B。可显式选择实验性 DynamicExtension。",
                "10.6.7 compatibility: 8-bit, default Dynamic 48 B. Experimental DynamicExtension is available by explicit selection.")
        }, packet)
    } else { item(k, label, packet) });
    let encoding = group(k, s.t("编码", "Encoding"), Some(restart.clone()), enc_rows);

    // ---- Audio ------------------------------------------------------------------------
    let audio = group(
        k,
        s.t("音频", "Audio"),
        None,
        vec![
            item(
                k,
                s.t("电脑扬声器同时播放", "Also play on PC speakers"),
                switch(k, c.audio_keep_pc_output, |s| {
                    s.cfg.audio_keep_pc_output = !s.cfg.audio_keep_pc_output;
                    s.push_audio_routing();
                }),
            ),
            item(
                k,
                s.t("保留电脑麦克风", "Keep PC microphone"),
                switch(k, c.audio_keep_pc_mic, |s| {
                    s.cfg.audio_keep_pc_mic = !s.cfg.audio_keep_pc_mic;
                    s.push_audio_routing();
                }),
            ),
            crate::ui::item_row(
                k,
                s.t(
                    "头显音频设备（断开后保留）",
                    "Headset audio devices (kept after disconnect)",
                ),
                Button::new(s.t("移除", "Remove"))
                    .variant(ButtonVariant::Ghost)
                    .on_press(|s: &mut Gui| s.remove_headset_audio_devices())
                    .build(k),
            ),
        ],
    );

    // ---- Host -------------------------------------------------------------------------
    let os = ["Windows", "macOS"];
    let host = group(
        k,
        s.t("主机", "Host"),
        Some(restart),
        vec![
            item(
                k,
                s.t("主机名称", "Host name"),
                TextInput::new(&s.host_name)
                    .label(s.t("主机名称", "Host name"))
                    .on_edit(|s: &mut Gui| &mut s.host_name)
                    .on_change(|s: &mut Gui, _| s.cfg.device_name = s.host_name.text.clone())
                    .width(Some(250.0))
                    .build(k)
                    .key("host-name"),
            ),
            item(
                k,
                s.t("系统类型", "Advertised OS"),
                seg(
                    k,
                    &os,
                    os.iter().position(|x| *x == c.device_os_type),
                    move |s, i| s.cfg.device_os_type = os[i].to_owned(),
                ),
            ),
            item(
                k,
                s.t("TCP 端口", "TCP port"),
                NumberField::new(&s.port_field)
                    .label(s.t("TCP 端口", "TCP port"))
                    .on_edit(|s: &mut Gui| &mut s.port_field)
                    .integer()
                    .range(0.0..=65535.0)
                    .placeholder(s.t("自动", "Auto"))
                    .on_change(|s: &mut Gui, v| s.bind_port = v.map_or(0, |v| v as u16))
                    .build(k)
                    .w(120.0)
                    .key("port"),
            ),
            item(
                k,
                s.t("网络优先策略", "Network priority"),
                seg(
                    k,
                    &[
                        s.t("有线优先 (LAN)", "Wired first (LAN)"),
                        s.t("无线优先", "Wireless first"),
                        s.t("仅限有线", "Wired only"),
                        s.t("仅限无线", "Wireless only"),
                    ],
                    Some(match c.network_priority {
                        NetworkPriority::WiredFirst => 0,
                        NetworkPriority::WirelessFirst => 1,
                        NetworkPriority::WiredOnly => 2,
                        NetworkPriority::WirelessOnly => 3,
                    }),
                    |s, i| {
                        let p = match i {
                            1 => NetworkPriority::WirelessFirst,
                            2 => NetworkPriority::WiredOnly,
                            3 => NetworkPriority::WirelessOnly,
                            _ => NetworkPriority::WiredFirst,
                        };
                        s.cfg.network_priority = p;
                        s.enable_usb = p != NetworkPriority::WirelessOnly;
                    },
                ),
            ),
            item(
                k,
                s.t("USB 连接", "USB connection"),
                switch(k, s.enable_usb, |s| {
                    s.enable_usb = !s.enable_usb;
                    if !s.enable_usb && s.cfg.network_priority != NetworkPriority::WiredFirst {
                        s.cfg.network_priority = NetworkPriority::WirelessOnly;
                    } else if s.cfg.network_priority == NetworkPriority::WirelessOnly {
                        s.cfg.network_priority = NetworkPriority::WiredFirst;
                    }
                }),
            ),
        ],
    );

    vec![
        ("stream-encoding", s.t("编码", "Encoding"), encoding),
        ("stream-audio", s.t("音频", "Audio"), audio),
        ("stream-host", s.t("主机", "Host"), host),
    ]
}

pub(crate) fn apply_profile(s: &mut Gui) {
    // Keep the user-selected protocol version; loading a tuning preset is independent.
    s.cfg.codec = VideoCodecType::KH265;
    s.cfg.bit_depth_10 = false;
    s.cfg.encoder_backend = EncoderBackend::Auto;
    s.cfg.encoder_gpu = None;
    s.cfg.package_type = PackageType::KDynamicExtension; // Automatically falls back on 10.6.6 / 10.6.7.
    s.cfg.experimental_1067_dynamic_extension = false;
    s.cfg.vr_width = pico_connect_linux::session::P4U_PER_EYE_RES;
    s.cfg.vr_height = pico_connect_linux::session::P4U_PER_EYE_RES;
    s.cfg.vr_resolution_preset = "p4u".into();
    s.cfg.vr_fps = 90;
    s.cfg.vr_bitrate_kbps = pico_connect_linux::session::P4U_TCP_DEFAULT_MAX_BITRATE_KBPS;
    s.cfg.p4u_tcp_max_bitrate_kbps = pico_connect_linux::session::P4U_TCP_DEFAULT_MAX_BITRATE_KBPS;
    s.cfg.dpvr_mode = false;
    s.cfg.asw_enabled = false;
    s.cfg.frame_buffer = false;
    s.cfg.stream_live_gaze = false;
    s.cfg.enable_eye_tracking = false;
    s.cfg.enable_face_tracking = false;
    s.cfg.enable_hand_tracking = true;
    s.cfg.desktop_fps = 90;
    s.cfg.desktop_bitrate_kbps = 30_000;
    s.clamp_bitrate();
    s.sync_fields();
}

