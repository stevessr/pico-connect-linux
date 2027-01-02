use pico_connect_linux::headset::PeerProtocol;
use rune::{El, col, row, spacer, text};
use rune_kit::{Button, ButtonVariant, Kit};

use super::controllers::Hand;
use crate::state::Gui;
use crate::ui::{self, DISPLAY, Tone, group, metric, muted, page, pill, row_pad, tag};

pub fn view(s: &Gui, k: &Kit) -> crate::ui::PageContent {
    let st = &s.st;
    let vr = &s.vr;

    let (status, tone) = status_line(s);
    let hero = {
        let mut card = col()
            .w_full()
            .padding(26.0)
            .gap(22.0)
            .radius(16.0)
            .clip_rounded(16.0)
            .border(1.0, k.c.border_weak)
            .linear_gradient(
                160.0,
                [
                    (0.0, k.c.bg_accent.alpha(0.16)),
                    (0.55, k.c.layer_01),
                    (1.0, k.c.layer_01),
                ],
            );
        let head = col()
            .gap(8.0)
            .child(pill(k, &status, tone))
            .child(text(hero_title(s)).font(DISPLAY).color(k.c.text_strong).w_full().wrap());
        card = card.child(head);
        if let Some(peer) = &st.connected_peer {
            let mode = match (peer.desktop_streaming, peer.vr_streaming) {
                (true, true) => s.t("桌面 + VR", "Desktop + VR"),
                (true, false) => s.t("桌面串流", "Desktop"),
                (false, true) => s.t("VR 串流", "VR"),
                (false, false) => s.t("待机", "Idle"),
            };
            let link = if peer.is_usb {
                "USB"
            } else if peer.is_lan() {
                s.t("有线 LAN", "Ethernet")
            } else {
                "Wi-Fi"
            };
            let connect10 = peer.protocol == PeerProtocol::Connect10;
            // 10.6.x does not take part in clock sync.
            let clock_offset = if connect10 || vr.clock_offset_us.abs() > 10_000_000 {
                "—".to_owned()
            } else {
                format!("{:.2} ms", vr.clock_offset_us as f64 / 1000.0)
            };
            card = card.child(
                row()
                    .w_full()
                    .flex_wrap()
                    .gap(24.0)
                    .child(metric(
                        k,
                        battery_label(vr.hmd_battery_percent),
                        s.t("电量", "Battery"),
                    ))
                    .child(metric(k, mode.to_owned(), s.t("模式", "Mode")))
                    .child(metric(k, link.to_owned(), s.t("连接方式", "Link")))
                    .child(metric(
                        k,
                        if connect10 { "10.6" } else { "20" }.to_owned(),
                        s.t("互联协议", "Protocol"),
                    ))
                    .child(metric(k, clock_offset, s.t("时钟偏移", "Clock offset"))),
            );
            let subtitle = if let Some(lan) = &peer.lan_link {
                let speed = format_lan_speed_short(lan);
                if speed.is_empty() {
                    format!("{} · {} · {}", peer.hmd_name, peer.peer_addr, lan.interface)
                } else {
                    format!("{} · {} · {} ({speed})", peer.hmd_name, peer.peer_addr, lan.interface)
                }
            } else {
                format!("{} · {}", peer.hmd_name, peer.peer_addr)
            };
            card = card.child(muted(k, subtitle).w_full().wrap());
        } else if s.pending_start.is_some() {
            card = card.child(muted(k, s.t("正在应用设置…", "Applying settings…")));
        } else if s.running() {
            card = card.child(muted(
                k,
                s.t(
                    "在头显中打开 PICO 互联并选择本机",
                    "Open PICO Connect on the headset and choose this PC",
                ),
            ));
        } else {
            card = card.child(
                row().child(
                    Button::new(s.t("启动服务", "Start service"))
                        .variant(ButtonVariant::Submit)
                        .icon(&ui::I_POWER)
                        .on_press(|s: &mut Gui| s.start_service())
                        .build(k),
                ),
            );
        }
        card
    };

    // Two Android packages can advertise the same IP with different TCP ports.
    let mut found = Vec::new();
    for peer in &st.discovered_peers {
        let app = st
            .connected_peers
            .values()
            .chain(st.connected_peer.iter())
            .find(|p| !p.is_usb && p.peer_addr.parse().ok() == Some(peer.addr));
        let here = app.is_some();
        let mut r = row()
            .w_full()
            .gap(12.0)
            .center_y()
            .child(ui::dot(
                if here {
                    k.c.success.icon
                } else {
                    k.c.text_faint
                },
                7.0,
            ))
            .child(
                text(peer.addr.to_string())
                    .font(k.ty.mono)
                    .color(k.c.text_base),
            )
            .child(muted(k, peer.service_id.clone()).grow(1.0).shrink().min_w(0.0).wrap())
            .child(spacer());
        if let Some(app) = app {
            if app.desktop_streaming {
                r = r.child(pill(k, s.t("桌面", "Desktop"), Tone::Good));
            }
            if app.vr_streaming {
                r = r.child(pill(k, "SteamVR", Tone::Good));
            }
            if !app.desktop_streaming && !app.vr_streaming {
                r = r.child(pill(k, s.t("已连接", "Connected"), Tone::Good));
            }
        } else if st.wifi_links.contains(&peer.addr) {
            r = r.child(pill(k, s.t("待连接", "Standby"), Tone::Good));
        }
        r = r.child(tag(k, peer.method));
        found.push(row_pad(r).key(format!("peer-{}", peer.addr)));
    }
    if found.is_empty() && s.running() {
        found.push(row_pad(muted(k, s.t("暂未发现", "None yet"))));
    }
    let discovered = (!found.is_empty())
        .then(|| group(k, s.t("已发现的头显", "Discovered headsets"), None, found));

    // Live tracking.
    let [x, y, z] = vr.hmd.position;
    let position = if st.connected_peer.is_some() && vr.hmd.active {
        format!("{x:+.2}  {y:+.2}  {z:+.2}")
    } else {
        "—".into()
    };
    let hmd = ui::panel(k).w_full().py(12.).child(
        row().w_full().center_y().gap(12.).flex_wrap()
            .child(text(s.t("头显", "HMD")).font(k.ty.ui_medium).color(k.c.text_strong))
            .child(muted(k, s.t("位置 (m)", "Position (m)")))
            .child(ui::mono(k, position))
            .child(spacer())
            .child(muted(k, s.t("瞳距", "IPD")))
            .child(ui::mono(k, format!("{:.1} mm", vr.ipd * 1000.))),
    );
    let tracking = col()
        .w_full()
        .gap(8.0)
        .child(
            text(s.t("实时追踪", "Live tracking").to_uppercase())
                .font(ui::EYEBROW)
                .color(k.c.text_faint)
                .px(4.0),
        )
        .child(hmd)
        .child(
            row()
                .w_full()
                .flex_wrap()
                .gap(12.0)
                .child(controller_card(s, k, Hand::Left))
                .child(controller_card(s, k, Hand::Right)),
        );

    let mut body = vec![("overview-status", s.t("连接状态", "Connection"), hero)];
    if let Some(found) = discovered {
        body.push(("overview-peers", s.t("已发现的头显", "Discovered headsets"), found));
    }
    body.push(("overview-tracking", s.t("实时追踪", "Live tracking"), tracking));
    if st.connected_peer.is_some() {
        body.push(("overview-telemetry", s.t("串流与连接遥测", "Streaming telemetry"), telemetry(s, k)));
        if !st.motion_tracker_connections.is_empty() {
            let title = s.t("体感追踪器", "Motion trackers");
            body.push(("overview-trackers", title, group(k, title, None, st.motion_tracker_connections.iter().map(|(id, connected)| {
                ui::item(k, &format!("{} {id}", s.t("追踪器", "Tracker")), muted(k, if *connected { s.t("在线 · 电量未知", "Connected · battery unknown") } else { s.t("离线", "Disconnected") }))
            }).collect())));
        }
    }
    page(k, s.t("概览", "Overview"), None, body)
}

fn controller_card(s: &Gui, k: &Kit, hand: Hand) -> El {
    let (id, title) = match hand {
        Hand::Left => ("left", s.t("左手柄", "Left controller")),
        Hand::Right => ("right", s.t("右手柄", "Right controller")),
    };
    let c = hand.live(s);
    let connected = s.st.connected_peer.is_some();
    let orientation = hand.orientation(s);
    let (status, tone) = if orientation.is_some() {
        (s.t("追踪中", "Tracking"), Tone::Good)
    } else if !connected || c.battery_active == Some(false) {
        (s.t("离线", "Offline"), Tone::Idle)
    } else {
        (s.t("固定视角", "Fixed view"), Tone::Idle)
    };
    let preview = row().w_full().h(164.).center().radius(9.).fill(k.c.layer_02);
    let preview = if orientation.is_some() {
        preview.child(hand.preview(s, orientation).key(format!("live-model-{id}")))
    } else {
        preview
            .help(s.t("未收到有效姿态，使用固定视角。", "No valid pose. Showing a fixed view."))
            .child(hand.preview(s, None).key(format!("fixed-model-{id}")))
    };
    let input = connected && c.active;
    let meter = |label: &str, value: f32| {
        let value = (input && value.is_finite()).then(|| value.clamp(0., 1.));
        let reading = value.map_or_else(|| "—".into(), |v| format!("{:.0}%", v * 100.));
        row().w_full().gap(10.).center_y()
            .child(muted(k, label).w(52.))
            .child(rune::el().grow(1.).h(5.).radius(2.5).fill(k.c.layer_03)
                .child(rune::el().w_frac(value.unwrap_or_default()).h_full().radius(2.5).fill(k.c.bg_accent)))
            .child(muted(k, reading).w(38.).align(rune::Align::End))
    };
    let device = match (connected, c.battery_active) {
        (false, _) | (_, Some(false)) => s.t("离线", "Disconnected"),
        (_, Some(true)) => s.t("在线", "Connected"),
        _ => s.t("未知", "Unknown"),
    };
    let battery = if connected { battery_label(c.battery_percent) } else { "—".into() };
    let stick = if input && c.joystick_x.is_finite() && c.joystick_y.is_finite() {
        format!("{:+.2}  {:+.2}", c.joystick_x, c.joystick_y)
    } else {
        "—".into()
    };
    ui::panel(k).grow(1.).min_w(210.0).gap(9.)
        .key(format!("live-controller-{id}"))
        .child(row().w_full().center_y()
            .child(text(title).font(k.ty.ui_medium).color(k.c.text_strong))
            .child(spacer()).child(pill(k, status, tone)))
        .child(preview)
        .child(meter(s.t("扳机", "Trigger"), c.trigger))
        .child(meter(s.t("握把", "Grip"), c.grip))
        .child(row().w_full().center_y()
            .child(muted(k, s.t("摇杆", "Stick"))).child(spacer()).child(ui::mono(k, stick)))
        .child(row().w_full().center_y()
            .child(muted(k, device)).child(spacer())
            .child(muted(k, format!("{}  {battery}", s.t("电量", "Battery")))))
}

pub fn status_line(s: &Gui) -> (String, Tone) {
    if s.pending_start.is_some() {
        return (s.t("正在启动", "Starting").to_owned(), Tone::Busy);
    }
    if s.core.service_busy {
        return (s.t("正在停止", "Stopping").to_owned(), Tone::Busy);
    }
    if s.st.connected_peer.is_some() {
        (s.t("已连接", "Connected").to_owned(), Tone::Good)
    } else if s.st.running {
        (
            s.t("等待头显", "Waiting for headset").to_owned(),
            Tone::Busy,
        )
    } else {
        (s.t("服务未运行", "Service stopped").to_owned(), Tone::Bad)
    }
}

/// Name of the connected headset: its model, or what it calls itself if we do not know it.
pub fn headset_name(s: &Gui) -> Option<String> {
    s.st.connected_peer.as_ref().map(|p| {
        if p.hmd_model == pico_connect_linux::headset::HeadsetModel::Unknown {
            p.hmd_name.clone()
        } else {
            p.hmd_model.display_name().to_owned()
        }
    })
}

fn hero_title(s: &Gui) -> String {
    match headset_name(s) {
        Some(name) => name,
        None if s.st.running => format!("TCP {}", s.st.listening_port),
        None => "PICO Connect".to_owned(),
    }
}

fn battery_label(percent: i32) -> String {
    if (0..=100).contains(&percent) { format!("{percent}%") } else { "—".into() }
}

fn format_lan_speed_short(lan: &pico_connect_linux::transport::lan::LanLinkInfo) -> String {
    let Some(mbps) = lan.speed_mbps else {
        return String::new();
    };
    if mbps >= 1000 && mbps % 1000 == 0 {
        format!("{} Gbps", mbps / 1000)
    } else if mbps >= 1000 {
        format!("{:.1} Gbps", mbps as f64 / 1000.0)
    } else {
        format!("{mbps} Mbps")
    }
}

fn format_rtt_ms(rtt_us: u32) -> String {
    if rtt_us == 0 {
        "—".into()
    } else if rtt_us < 10_000 {
        format!("{:.2} ms", rtt_us as f64 / 1000.0)
    } else {
        format!("{:.1} ms", rtt_us as f64 / 1000.0)
    }
}

fn telemetry(s: &Gui, k: &Kit) -> El {
    let st = &s.st;
    let mut rows = Vec::new();
    let fresh = |t: &std::time::Instant| t.elapsed().as_secs() < 10;
    let number = |n: i64, suffix: &str| if n > 0 { format!("{n} {suffix}") } else { "—".into() };
    let rate = |n: i64| if n > 0 { format!("{:.1} Mbps", n as f64 / 1000.0) } else { "—".into() };
    let line = |label: &str, value: String| ui::item(k, label, muted(k, value));
    let active_peer = st.connected_peer.as_ref();
    let is_lan = active_peer.is_some_and(|p| p.is_lan());
    let is_usb = active_peer.is_some_and(|p| p.is_usb);
    if let Some(lan) = active_peer.and_then(|p| p.lan_link.as_ref()) {
        let speed = format_lan_speed_short(lan);
        let speed_label = match (speed.is_empty(), lan.duplex.as_deref()) {
            (true, _) => "—".to_owned(),
            (false, Some("full")) => format!("{speed} · {}", s.t("全双工", "Full duplex")),
            (false, Some("half")) => format!("{speed} · {}", s.t("半双工", "Half duplex")),
            (false, _) => speed,
        };
        rows.push(row_pad(muted(k, s.t("有线网络 · 本机接口", "Wired Ethernet · local interface"))));
        rows.extend([
            line(s.t("连接类型", "Connection type"), s.t("有线以太网 (LAN)", "Wired Ethernet (LAN)").to_owned()),
            line(s.t("网卡接口", "Interface"), lan.interface.clone()),
            line(s.t("本机地址", "Local address"), lan.local_addr.to_string()),
            line(s.t("有线链路速率", "Ethernet link speed"), speed_label),
        ]);
    }
    if let Some(tcp) = &st.host_tcp_link && fresh(&tcp.sampled_at) {
        rows.extend([
            line(s.t("TCP 往返延迟 (RTT)", "TCP round-trip (RTT)"), format_rtt_ms(tcp.rtt_us)),
            line(s.t("TCP 发送缓冲积压", "TCP unsent queue"), format!("{:.1} KiB", tcp.unsent_bytes as f64 / 1024.0)),
            line(s.t("TCP 累计重传", "TCP retransmits"), tcp.retrans.to_string()),
        ]);
    }
    if let Some((t, v)) = &st.link_telemetry && fresh(t) {
        let val = |x: &str| if x.is_empty() { "—".into() } else { x.to_owned() };
        if !is_lan && !is_usb {
            rows.extend([
                line(s.t("无线信道", "Wi-Fi channel"), val(&v.wireless_channel)),
                line(s.t("无线信号", "Wi-Fi signal"), val(&v.wireless_rssi)),
                line(s.t("无线链路速率", "Wi-Fi link speed"), val(&v.wireless_speed)),
                line(s.t("无线频率", "Wi-Fi frequency"), val(&v.wireless_frequency)),
            ]);
        }
        if is_usb || (!is_lan && (!v.usb_type.is_empty() || !v.usb_speed.is_empty())) {
            rows.extend([
                line(s.t("USB 类型", "USB type"), val(&v.usb_type)),
                line(s.t("USB 速率", "USB speed"), val(&v.usb_speed)),
            ]);
        }
    }
    if let Some((t, v)) = &st.desktop_telemetry && fresh(t) {
        rows.push(row_pad(muted(k, s.t("桌面串流 · 头显回传", "Desktop stream · peer telemetry"))));
        rows.extend([
            line(s.t("实际码率", "Reported bitrate"), rate(v.bitrate_kbps)),
            line(s.t("实际帧率", "Reported frame rate"), number(v.frame_rate, "fps")),
            line(s.t("总延迟", "Total latency"), number(v.total_delay, "ms")),
            line(s.t("渲染 / 编码 / 解码 / 传输", "Render / encode / decode / transport"),
                [v.game_render_time_cost, v.encode_time_cost, v.decode_time_cost, v.transport_delay].map(|x| number(x, "ms")).join(" / ")),
        ]);
    }
    if !st.host_desktop_encoders.is_empty() {
        use pico_connect_linux::media::encoder::EncoderBackend;
        rows.push(row_pad(muted(k, s.t("桌面实际编码设备", "Active desktop encoders"))));
        for route in &st.host_desktop_encoders {
            let d = &route.device;
            let cached = d.pci_id.as_deref().and_then(|id| {
                s.encoder_picker.devices.as_ref()?.iter().find(|g| g.id.as_deref() == Some(id))
            }).map(|g| g.label.as_str());
            let name = cached.or(d.label.as_deref()).unwrap_or(s.t("GPU 未识别", "Unknown GPU"));
            let label = match d.backend {
                EncoderBackend::Qsv => format!("{name} · Intel QSV"),
                EncoderBackend::Vpl => format!("{name} · Intel VPL"),
                EncoderBackend::Vaapi => format!("{name} · VA-API"),
                EncoderBackend::Vulkan => format!("{name} · Vulkan Video"),
                EncoderBackend::Nvenc => format!("{name} · NVENC"),
                EncoderBackend::Svt => "CPU · Intel SVT".to_owned(),
                EncoderBackend::Software => s.t("CPU · 软件编码", "CPU · Software encoding").to_owned(),
                EncoderBackend::Auto => s.t("编码器未确认", "Encoder not confirmed").to_owned(),
            };
            rows.push(line(&route.output, label));
        }
    } else if st.desktop_peer().is_some() {
        rows.push(row_pad(muted(k, s.t("桌面编码设备：等待首帧", "Desktop encoder: waiting for a first frame"))));
    }
    let exclusively_non_nvidia_desktop = !st.host_desktop_encoders.is_empty()
        && st.host_desktop_encoders.iter().all(|e| !e.device.is_nvidia())
        && !st.connected_peers.values().any(|p| p.vr_streaming);
    if !exclusively_non_nvidia_desktop
        && let Some(gpu) = &st.host_gpu_telemetry && gpu.sampled_at.elapsed().as_secs() < 3
    {
        let percent = |v: Option<u32>| v.map(|n| format!("{n}%")).unwrap_or_else(|| "—".into());
        rows.push(row_pad(muted(k, s.t("NVIDIA NVML · 主机 GPU 实测", "NVIDIA NVML · measured host GPU"))));
        if !gpu.name.is_empty() { rows.push(line(s.t("传感器设备（非编码选择）", "Sensor device (not encoder selection)"), gpu.name.clone())); }
        rows.extend([
            line(s.t("GPU 利用率", "GPU utilization"), percent(gpu.gpu_percent)),
            line(s.t("NVENC 利用率", "NVENC utilization"), percent(gpu.encoder_percent)),
            line(s.t("显存控制器", "Memory controller"), percent(gpu.memory_controller_percent)),
            line(s.t("显存占用", "VRAM occupancy"), percent(gpu.vram_percent)),
            line(s.t("温度", "Temperature"), gpu.temperature_c.map(|v| format!("{v} °C")).unwrap_or_else(|| "—".into())),
            line(s.t("GPU 功耗", "GPU power"), gpu.power_mw.map(|v| format!("{:.1} W", f64::from(v) / 1000.0)).unwrap_or_else(|| "—".into())),
            line(s.t("桌面共享帧率预算", "Shared desktop FPS budget"), format!("{}%", gpu.desktop_budget_percent)),
        ]);
    }
    if let Some((t, v)) = &st.host_stream_telemetry && fresh(t) {
        let power = if v.power_cable_plug_flag {
            s.t("电源(交流电)", "Power supply (AC)")
        } else {
            s.t("电池(直流电)", "Battery (DC)")
        };
        rows.push(line(s.t("PC 供电方式", "PC power source"), power.to_owned()));
        let network_flag = if v.use_wire_network_flag {
            s.t("有线", "Wired")
        } else {
            s.t("无线", "Wireless")
        };
        rows.push(line(s.t("网络类型标志", "Network type flag"), network_flag.to_owned()));
        rows.push(row_pad(muted(k, s.t("主机编码队列 · 实测，不等于头显解码 FPS", "Host video queue · measured, not headset decode FPS"))));
        for stream in &v.video_stream_stats {
            let name = String::from_utf8_lossy(&stream.description);
            let value = if stream.encode_time_cost > 0 || stream.transport_delay > 0 {
                format!(
                    "{} fps / {:.1} Mbps · {} {} ms / {} {} ms",
                    stream.frame_rate,
                    stream.bitrate_kbps as f64 / 1000.0,
                    s.t("编码", "enc"),
                    stream.encode_time_cost,
                    s.t("传输", "tx"),
                    stream.transport_delay
                )
            } else {
                format!("{} fps / {:.1} Mbps", stream.frame_rate, stream.bitrate_kbps as f64 / 1000.0)
            };
            rows.push(line(&name, value));
        }
    }
    if let Some((t, v)) = &st.stream_telemetry && fresh(t) {
        rows.push(row_pad(muted(k, s.t("串流统计 · 对端报告", "Streaming statistics · peer report"))));
        if !v.gpu_device_type.is_empty() { rows.push(line(s.t("对端报告 GPU", "Peer-reported GPU"), v.gpu_device_type.clone())); }
        for (i, stream) in v.video_stream_stats.iter().enumerate() {
            let name = String::from_utf8_lossy(&stream.description);
            rows.push(row_pad(muted(k, format!("{} {} · {}", s.t("视频流", "Video stream"), i+1, name))));
            rows.extend([
                line(s.t("分辨率", "Resolution"), if stream.width > 0 && stream.height > 0 { format!("{} × {}", stream.width, stream.height) } else { "—".into() }),
                line(s.t("码率 / 帧率", "Bitrate / FPS"), format!("{} / {}", rate(stream.bitrate_kbps), number(stream.frame_rate, "fps"))),
                line(s.t("总延迟", "Total latency"), number(stream.total_delay, "ms")),
                line(s.t("渲染 / 编码 / 解码 / 传输", "Render / encode / decode / transport"), [stream.game_render_time_cost, stream.encode_time_cost, stream.decode_time_cost, stream.transport_delay].map(|x| number(x, "ms")).join(" / ")),
            ]);
        }
    }
    if rows.is_empty() { rows.push(row_pad(muted(k, s.t("尚未收到有效遥测，或最近数据已过期。", "No fresh peer telemetry received.")))); }
    group(k, s.t("串流与连接遥测", "Streaming & link telemetry"), None, rows)
}
