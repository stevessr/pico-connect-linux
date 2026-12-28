use rune::{El, col, row, text};
use rune_kit::{Button, ButtonVariant, Kit, NumberField, TextInput};

use pico_connect_linux::media::encoder::EncoderBackend;
use pico_connect_linux::media::gpu::EncoderRouting;
use pico_connect_linux::proto::ps_rpc::package_config::PackageType;
use pico_connect_linux::proto::ps_rpc::pico_connect::DisplayType;
use pico_connect_linux::proto::ps_rpc::video_codec_config::VideoCodecType;
use pico_connect_linux::runtime::NetworkPriority;

use crate::state::Gui;
use crate::ui::{
    explained, group, info, item, muted, seg, select, select_dynamic, select_owned, switch,
};

use super::Panel;
use super::encoding::{encoder_choice_options, parse_selection_id, qsv_color_rows, selection_id};

fn audio_device_manager(s: &Gui, k: &Kit) -> El {
    use pico_connect_linux::media::audio::DeviceAction;
    let current = s.audio_status;
    let state = match (s.audio_pending, current) {
        (Some(DeviceAction::Install), _) => s.t("安装中…", "Installing…"),
        (Some(DeviceAction::Uninstall), _) => s.t("卸载中…", "Uninstalling…"),
        (Some(DeviceAction::Auto(_)), _) => s.t("保存中…", "Saving…"),
        (_, Some(d)) => match (d.speaker, d.mic) {
            (true, true) if d.busy => s.t("串流使用中", "In use"),
            (true, true) => s.t("已安装", "Installed"),
            (false, false) => s.t("未安装", "Not installed"),
            (true, false) => s.t("仅扬声器", "Speaker only"),
            (false, true) => s.t("仅麦克风", "Microphone only"),
        },
        (_, None) if s.audio_error.is_some() => s.t("检测失败", "Check failed"),
        _ => s.t("检测中…", "Checking…"),
    };
    let busy = s.audio_pending.is_some() || current.is_some_and(|d| d.busy) || s.demo;
    let automatic = current.is_some_and(|d| d.automatic);
    let actions = row().center_y().gap(8.0)
        .child(muted(k, state))
        .child(Button::new(s.t("安装", "Install"))
            .variant(ButtonVariant::Outline)
            .disabled(busy || current.is_none_or(|d| d.speaker && d.mic))
            .on_press(|s: &mut Gui| s.audio_devices(DeviceAction::Install))
            .build(k).key("audio-install"))
        .child(Button::new(s.t("卸载", "Uninstall"))
            .variant(ButtonVariant::Outline)
            .disabled(busy || current.is_none_or(|d| !d.speaker && !d.mic))
            .on_press(|s: &mut Gui| s.audio_devices(DeviceAction::Uninstall))
            .build(k).key("audio-uninstall"));
    let mut rows = col().w_full().child(explained(k, s.t("头显音频设备", "Headset audio devices"),
        s.t("停止串流后恢复系统播放，保留虚拟设备。手动卸载会关闭自动安装。", "Restore system playback when streaming stops. Keep devices installed. Uninstall disables automatic installation."), actions));
    if current.is_some() {
        rows = rows.child(item(k, s.t("串流时自动安装", "Auto-install on demand"),
            switch(k, automatic, move |s| s.audio_devices(DeviceAction::Auto(!automatic))).key("audio-auto")));
    }
    if let Some(error) = &s.audio_error {
        rows = rows.child(crate::ui::row_pad(muted(k, error.clone())));
    }
    rows
}

pub(super) fn shared_panels(s: &Gui, k: &Kit, layer: &mut Vec<El>) -> Vec<Panel> {
    let c = &s.cfg;
    let restart = info(k, s.t("重启服务后生效", "Applies on restart"));
    let modern = s.modern_protocol();
    let sdk1067 = c.protocol_profile(s.peer_name()) == pico_connect_linux::session::ProtocolProfile::Sdk1067;

    // ---- Encoding -------------------------------------------------------------------
    let mut enc_rows = vec![
        crate::pages::encoder_picker::control(s, k, layer),
        explained(
            k,
            s.t("HEVC 10-bit (P010)", "HEVC 10-bit (P010)"),
            s.t(
                "仅在现代协议且编码格式为 HEVC 时生效，提升渐变与暗部色深（保持 SDR）。重启生效。",
                "Active only on modern protocols with HEVC selected; improves gradients and dark detail (stays SDR). Restart to apply.",
            ),
            if !modern {
                muted(k, s.t("需现代协议", "Modern protocol required"))
            } else if c.codec != VideoCodecType::KH265 {
                muted(k, s.t("需切换到 HEVC", "Requires HEVC"))
            } else {
                switch(k, c.bit_depth_10, |s| {
                    s.cfg.bit_depth_10 = !s.cfg.bit_depth_10;
                    s.clamp_bitrate();
                })
                .key("hevc-10bit-switch")
            },
        )
        .key("hevc-10bit-row"),
    ];
    let uses_svt_hevc = (c.encoder_backend == EncoderBackend::Svt && c.codec == VideoCodecType::KH265)
        || c.vr_encoder
            .as_ref()
            .is_some_and(|e| e.backend == EncoderBackend::Svt && c.codec == VideoCodecType::KH265)
        || c.display_encoders
            .values()
            .any(|e| e.backend == EncoderBackend::Svt && c.codec == VideoCodecType::KH265);
    if uses_svt_hevc {
        enc_rows.push(crate::ui::row_pad(
            text(s.t(
                "⚠ 高内存警告：当前已选择 Intel SVT-HEVC，每路约占 2.3–3.3 GB 物理内存与 96 线程（双屏或双目 VR 约 4.6–6.6 GB）；SVT-AV1 仅约 47 MB。",
                "⚠ High memory warning: Intel SVT-HEVC uses ~2.3–3.3 GB RAM and 96 threads per stream (~4.6–6.6 GB for dual displays / stereo VR); SVT-AV1 uses ~47 MB.",
            ))
            .font(k.ty.ui)
            .color(k.c.danger.icon)
            .wrap(),
        ));
    }
    let show_routing = c.encoder_backend == EncoderBackend::Auto && c.encoder_gpu.is_none();
    let show_qsv = matches!(c.encoder_backend, EncoderBackend::Qsv | EncoderBackend::Vpl) || show_routing;
    if show_routing || c.encoder_backend == EncoderBackend::Nvenc {
        enc_rows.push(explained(k,
            s.t("NVENC 桌面 · 允许 Vulkan 转换", "NVENC desktop · Allow Vulkan conversion"),
            s.t("默认保留 DMA-BUF，已在共享内存的兼容 RGB 可直接上传。关闭则仅尝试共享内存 RGB，失败仍可用外部编码器。重启生效。",
                "Keep DMA-BUF; upload compatible shared-memory RGB directly. Off tries SHM RGB only, then external encoding. Restart to apply."),
            switch(k, c.nvenc_vulkan_fallback, |s| s.cfg.nvenc_vulkan_fallback = !s.cfg.nvenc_vulkan_fallback)
                .key("nvenc-vulkan-fallback")));
    }
    if show_qsv {
        enc_rows.extend(qsv_color_rows(s, k));
        enc_rows.push(
            explained(
                k,
                s.t("QSV 高效能旁路（VDENC）", "QSV high-efficiency bypass (VDENC)"),
                s.t(
                    "优先走 Intel 独立固定功能编码管线（VDENC），编码速度可快 2~3 倍且不占 3D/EU 算力；同时作用于桌面与 VR，硬件不支持或异常时自动回退标准管线。重启生效。",
                    "Prefer Intel's dedicated fixed-function VDENC pipeline (2-3x faster without using 3D/EU shaders) for desktop and VR. Automatically falls back to standard QSV if unsupported or on fault. Restart to apply.",
                ),
                switch(k, c.qsv_low_power, |s| s.cfg.qsv_low_power = !s.cfg.qsv_low_power)
                    .key("qsv-low-power"),
            ),
        );
    }
    if (matches!(c.encoder_backend, EncoderBackend::Qsv | EncoderBackend::Vpl)
        || (show_routing && c.encoder_routing == EncoderRouting::Nearest))
        && c.codec == VideoCodecType::KH265
    {
        enc_rows.push(crate::ui::row_pad(muted(k, s.t(
            "部分 Intel 显卡仍会输出 HEVC B 帧。若头显卡顿，请改用 H.264 (AVC)。",
            "Some Intel GPUs emit HEVC B-frames. If playback stalls, try H.264 (AVC).",
        ))));
    }
    if show_routing {
        enc_rows.push(
            explained(
                k,
                s.t("多显卡调度策略", "GPU routing policy"),
                s.t(
                    "全局统一使用上方 GPU；按屏就近则按物理接口自动分配（如直连独显口走 NVENC，内屏走 Intel QSV），VR 独立走渲染卡。",
                    "Global uses the GPU above for everything; Nearest routes each physical display to its connected DRM GPU while VR uses its render GPU.",
                ),
                seg(
                    k,
                    &[s.t("全局统一", "Global"), s.t("按屏就近（智能）", "Nearest GPU")],
                    Some(usize::from(c.encoder_routing == EncoderRouting::Nearest)),
                    |s, i| {
                        s.cfg.encoder_routing = if i == 1 {
                            EncoderRouting::Nearest
                        } else {
                            EncoderRouting::Global
                        };
                    },
                ),
            )
            .key("encoder-routing"),
        );
        let vr_follow = if c.encoder_routing == EncoderRouting::Nearest {
            s.t("跟随策略（独立走渲染卡 NVENC）", "Follow policy (auto render GPU)")
        } else {
            s.t("跟随全局", "Follow global")
        };
        let vr_current = selection_id(c.vr_encoder.as_ref());
        enc_rows.push(item(
            k,
            s.t("VR 编码显卡", "VR encoding GPU"),
            select_owned(
                s,
                k,
                layer,
                "vr-encoder",
                encoder_choice_options(s, vr_follow.to_owned(), c.vr_encoder.as_ref()),
                &vr_current,
                |s, id| {
                    s.cfg.vr_encoder = parse_selection_id(id);
                },
            ),
        ));

        let mut per_display_outputs: Vec<String> = s
            .displays_edit
            .iter()
            .filter(|d| d.display_type == DisplayType::KDisplayTypePhysical as i32)
            .map(|d| d.display_name.clone())
            .collect();
        for out in c.display_encoders.keys() {
            if !per_display_outputs.contains(out) {
                per_display_outputs.push(out.clone());
            }
        }
        for output_name in per_display_outputs {
            let connected = s.display_gpus.get(&output_name).and_then(Clone::clone);
            let follow_label = match (c.encoder_routing, &connected) {
                (EncoderRouting::Nearest, Some(g)) => {
                    let backend = match g.preferred() {
                        EncoderBackend::Nvenc => "NVIDIA NVENC",
                        EncoderBackend::Qsv => "Intel QSV",
                        EncoderBackend::Vpl => "Intel VPL",
                        _ => "VA-API",
                    };
                    format!(
                        "{} ({backend})",
                        s.t("跟随就近", "Follow nearest")
                    )
                }
                (EncoderRouting::Nearest, None) => {
                    s.t("跟随策略（全局回退）", "Follow policy (global fallback)").to_owned()
                }
                (EncoderRouting::Global, _) => s.t("跟随全局", "Follow global").to_owned(),
            };
            let hint = match connected {
                Some(g) => format!(
                    "{} {}",
                    s.t("物理接口连接在", "Physically wired to"),
                    g.label
                ),
                None => s.t(
                    "未检测到直连 DRM 显卡接口，默认回退全局编码器",
                    "No direct DRM GPU connector detected; falls back to global encoder",
                )
                .to_owned(),
            };
            let selected_sel = c.display_encoders.get(&output_name);
            let current = selection_id(selected_sel);
            let opts = encoder_choice_options(s, follow_label, selected_sel);
            let out_key = output_name.clone();
            let title = format!("{} · {output_name}", s.t("屏幕编码卡", "Display GPU"));
            enc_rows.push(explained(
                k,
                &title,
                &hint,
                select_dynamic(
                    s,
                    k,
                    layer,
                    format!("display-encoder-{output_name}"),
                    opts,
                    &current,
                    move |s, id| {
                        if let Some(sel) = parse_selection_id(id) {
                            s.cfg.display_encoders.insert(out_key.clone(), sel);
                        } else {
                            s.cfg.display_encoders.remove(&out_key);
                        }
                    },
                ),
            ));
        }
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
            audio_device_manager(s, k),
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
