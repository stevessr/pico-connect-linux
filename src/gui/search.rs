//! The finder uses the same capability-filtered sections as the sidebar.
use rune::{El, Icon, Key, KeyEvent, ScrollSpec, TextEdit, Tx, col, row, spacer, text};
use rune_kit::{Dialog, Kit, TextInput};

use crate::pages::stream::StreamTab;
use crate::state::{Gui, Lang, Page};
use crate::{SECTION_INSET, navigate, page_content, page_icon, ui};

static SEARCH: Icon = Icon {
    name: "pc-search",
    view: 16.0,
    body: r#"<g fill="none" stroke="currentColor" stroke-width="1.45" stroke-linecap="round"><circle cx="6.8" cy="6.8" r="4.8"/><path d="M10.5 10.5 14 14"/></g>"#,
};

#[derive(Default)]
pub struct Finder {
    pub open: bool,
    query: TextEdit,
    selected: usize,
    entries: Vec<Entry>,
}

struct Entry {
    page: Page,
    tab: Option<StreamTab>,
    section: Option<&'static str>,
    target: Option<&'static str>,
    title: &'static str,
    keywords: String,
}

fn aliases(section: &str) -> &'static str {
    match section {
        "overview-status" => "连接状态 connection headset",
        "overview-peers" => "发现头显 discovered headsets",
        "overview-tracking" => "实时追踪 live tracking",
        "overview-telemetry" => "串流遥测 网络延迟 丢包 有线 以太网 速率 重传 RTT PC 供电方式 电池 直流电 电源 交流电 telemetry latency loss wired ethernet lan speed rtt retrans power battery",
        "overview-trackers" => "追踪器 trackers",
        "stream-vr" => "分辨率 刷新率 画面来源 帧率 resolution refresh fps frame source steamvr",
        "stream-encoding" => "编码器 编码测速 多屏并发 实屏采集 benchmark 编码显卡 编码 GPU 多显卡 就近 智能 分屏 独立显卡 VR显卡 封包 encoder codec av1 hevc avc h.264 h264 h265 10-bit nvenc nearest per-display routing packet intel quick sync qsv vpl oneVPL Intel VPL va-api vaapi vulkan video svt svt-hevc svt-av1 QSV 高效能旁路 VDENC low_power 色域图 CIE xy gamut 色彩矩阵 色彩空间 色彩范围 像素格式 全范围 BT.709 BT.601 NV12 P010 color matrix range pixel format",
        "stream-desktop" => {
            "桌面采集 动态分辨率 刷新率 帧率 desktop capture resolution fps pipewire"
        }
        "stream-picture" => {
            "画质 插帧 超分辨率 帧缓冲 性能面板 锐化 色彩 picture asw buffer sharpness gamma color"
        }
        "stream-desktop-budget" => "桌面总上限 多屏码率 每屏默认 跟随VR desktop total cap display budgets per display limits",
        "stream-desktop-picture" => "桌面锐化 desktop sharpening sharpness",
        "stream-audio" => "音频 声音 麦克风 audio speaker microphone",
        "stream-host" => "主机名 端口 网络优先级 host name port network usb",
        "desktop-environment" => "桌面环境 session wayland niri x11",
        "desktop-displays" => "显示器管理 布局 共享 坐标 剪贴板 display monitor layout clipboard",
        "desktop-virtual" => "虚拟屏幕 虚拟显示器 新建 自定义 分辨率 刷新率 virtual display monitor resolution refresh",
        "desktop-touch" => "多屏 触控 触摸 主屏 键鼠共享 displays touch primary pch",
        "desktop-input" => {
            "手柄 扩展键 隐藏键 媒体键 快捷键 屏幕亮度 键盘背光 摄像头 锁屏 睡眠 触控板 计算器 brightness backlight camera lock sleep touchpad calculator F13 F14 F15 F16 F17 F18 F19 F20 F21 F22 F23 F24 media 返回键 按键映射 改键 扳机 握把 controller binding mapping back trigger grip"
        }
        "desktop-mouse" => "鼠标 长按 右键 测量 mouse long press right click",
        "desktop-stick" => "摇杆 滚动 死区 响应曲线 joystick scroll deadzone curve",
        "desktop-edge" => "边缘穿越 edge crossing",
        "desktop-pad" => "触控板 touchpad",
        "tracking-devices" => "追踪开关 眼动 面部 手部 eye face hand tracking",
        "tracking-gestures" => "手势 gestures",
        "tracking-space" => "空间 校准 高度 原点 位置 space calibration origin height pose",
        "tracking-osc" => "面捕 眼动 osc vrcft",
        "tracking-face" => "追踪预览 tracking preview",
        "tracking-hands" => "手部状态 hand status",
        "tracking-body" => "体感追踪 动捕 body trackers",
        "vr-status" => "状态 status",
        "vr-driver" => "驱动 安装 注册 driver install vulkan",
        "vr-tools" => "重启工具 重启 SteamVR 重启 Steam restart tools steamvr steam",
        "vr-haptics" => "手柄振动 震动 controller haptics vibration",
        "vr-logs" => "日志 logs",
        "dp-compat" => "协议兼容性 协议版本 protocol compatibility",
        "dp-mode" => "连接模式 connection mode",
        "dp-clarity" => "清晰度 clarity",
        "dp-panel" => "面板 旋转 panel rotation",
        "tuning-preset" => "调优 预设 省电 均衡 性能 续航 power saving balanced performance preset tuning",
        "tuning-nvenc" => "nvidia nvenc cuda blocking spin yield auto io stream ada ptx vulkan dma-buf timeline fp16 p1 p2 aq multipass gdr intra refresh 渐进解码刷新 阻塞 自旋 调度 省电 性能 画质 速度",
        "tuning-adaptive" => "自适应 限帧 省电 动态刷新率 nvml adaptive gpu refresh power damage 脏区域 timerfd 精准定时 帧定时",
        "tuning-other" => "intel qsv vpl oneVPL vaapi va-api vdenc 低功耗 tiled 平铺 异步深度 队列深度 流水线 双线程 vulkan video vkraw async 异步 pipeline",
        "tuning-vr" => "SteamVR VR 性能 预设 legacy balanced latency 低延迟 均衡 兼容 vr-perf-profile",
        "tuning-system" => "P-Core 大核 绑核 混合架构 实时优先级 RT nice SCHED_RR TCP SO_BUSY_POLL busy poll 忙轮询 低缓冲 low buffer 队列 延迟",
        _ => "",
    }
}

pub fn open(s: &mut Gui) {
    if s.pad_active {
        s.set_pad_active(false);
    }
    s.open = None;
    // Build the index once per invocation, not in the per-frame rendering path.
    let mut entries = Vec::new();
    for page in s.visible_pages() {
        let names = format!("{} {}", page.label(Lang::Zh), page.label(Lang::En));
        if page == Page::Logs {
            entries.push(Entry {
                page,
                tab: None,
                section: None,
                target: None,
                title: page.label(s.lang),
                keywords: names.to_lowercase(),
            });
            continue;
        }
        let k = ui::kit(false);
        let sections: Vec<_> = if page == Page::Stream {
            StreamTab::ALL.into_iter().flat_map(|tab| {
                tab.panels(s, k, &mut Vec::new()).into_iter()
                    .map(move |(key, title, _)| (key, title, Some(tab)))
            }).collect()
        } else {
            page_content(s, k, page, &mut Vec::new()).sections.into_iter()
                .map(|(key, title)| (key, title, None)).collect()
        };
        for (key, title, tab) in sections {
            let scope = tab.map_or("", |t| t.label(s));
            let mut add = |title: &'static str, target: Option<&'static str>, words: &str| {
                entries.push(Entry {
                    page,
                    tab,
                    section: Some(key),
                    target,
                    title,
                    keywords: format!("{names} {scope} {title} {words}").to_lowercase(),
                });
            };
            add(title, None, aliases(key));
            match key {
                "desktop-mouse" => add(
                    s.t("光标策略", "Cursor policy"),
                    None,
                    "光标策略 鼠标 始终跟随 仅操控时 cursor policy pointer always follow on input",
                ),
                "stream-vr" => {
                    add(
                        s.t("双眼总码率上限", "Total stereo bitrate limit"),
                        Some("vr-bitrate"),
                        "双眼总码率上限 vr steamvr bitrate mbps",
                    );
                    if crate::pages::stream::show_wifi_cap(s) {
                        add(
                            s.t("无线 VR 初始总码率上限", "Wi-Fi VR initial bitrate limit"),
                            Some("p4u-wifi-cap"),
                            "无线 初始码率 起始码率 p4u wifi wi-fi vr initial bitrate mbps",
                        );
                    }
                }
                "stream-desktop" => add(
                    s.t("桌面码率", "Desktop bitrate"),
                    Some("desk-br"),
                    "桌面码率 desktop bitrate mbps",
                ),
                "stream-picture" => add(
                    s.t("无线 VR 动态码率", "Adaptive Wi-Fi VR bitrate"),
                    Some("adaptive-bitrate"),
                    "无线 自动码率 动态码率 自适应 弱网 wifi wi-fi steamvr adaptive bitrate",
                ),
                _ => {}
            }
        }
    }
    s.finder = Finder {
        open: true,
        entries,
        ..Default::default()
    };
}

impl Gui {
    fn search_results(&self) -> Vec<&Entry> {
        let query = self.finder.query.text.to_lowercase();
        self.finder
            .entries
            .iter()
            // The detected protocol can change while the finder is open.
            .filter(|entry| self.page_visible(entry.page))
            .filter(|entry| {
                query
                    .split_whitespace()
                    .all(|term| entry.keywords.contains(term))
            })
            .collect()
    }
}

fn choose(s: &mut Gui, tx: &mut Tx) {
    let Some(&entry) = s.search_results().get(s.finder.selected) else {
        return;
    };
    let (page, section, target) = (entry.page, entry.section, entry.target);
    if let Some(tab) = entry.tab {
        s.stream_tab = tab;
    }
    s.finder = Finder::default();
    navigate(s, page, tx);
    s.last_jump = section;
    if let Some(anchor) = target.or(section) {
        tx.scroll_key_to(
            anchor,
            if target.is_some() {
                88.0
            } else {
                SECTION_INSET
            },
        );
    }
}

fn step(s: &mut Gui, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if crate::page_shortcut(s, ev, tx) {
        return true;
    }
    if !matches!(ev.key, Key::Up | Key::Down) {
        return false;
    }
    let n = s.search_results().len();
    if n > 0 {
        let i = &mut s.finder.selected;
        *i = if ev.key == Key::Down {
            (*i + 1) % n
        } else {
            (*i + n - 1) % n
        };
        tx.scroll_into_view(format!("find-result-{i}"));
    }
    true
}

pub fn button(s: &Gui, k: &Kit, short: bool) -> El {
    let title = s.t("搜索设置", "Find settings");
    let hint = format!("{title}  Ctrl+K");
    let button = row()
        .h(30.0)
        .center_y()
        .gap(8.0)
        .radius(8.0)
        .hover_fill(k.c.hover)
        .focusable(true)
        .press_on_return()
        .on_press(open)
        .label(hint.clone())
        .help(hint)
        .key("find-settings")
        .child(ui::icon_el(&SEARCH, 15.0, k.c.icon_muted));
    if short {
        button.w(30.0).center()
    } else {
        button
            .w_full()
            .px(10.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_weak)
            .child(text(title).font(k.ty.ui).color(k.c.text_muted))
            .child(spacer())
            .child(ui::tag(k, "Ctrl K"))
    }
}

pub fn dialog(s: &Gui, k: &Kit, layer: &mut Vec<El>) {
    let f = &s.finder;
    if !f.open {
        return;
    }
    let title = s.t("搜索设置", "Find settings");
    let results = s.search_results();
    let page_keys = if s.page_visible(Page::DpVr) {
        "1–8"
    } else {
        "1–2, 4–8"
    };
    let input = TextInput::new(&f.query)
        .autofocus()
        .large()
        .width(None)
        .label(title)
        .leading_icon(&SEARCH)
        .placeholder(s.t("搜索光标、码率、手柄…", "Try cursor, bitrate, controller…"))
        .on_edit(|s: &mut Gui| &mut s.finder.query)
        .on_change(|s: &mut Gui, tx| {
            s.finder.selected = 0;
            tx.scroll_to_instant("find-results", 0.0, 0.0);
        })
        .on_key(step)
        .on_submit(choose)
        .active_descendant((!results.is_empty()).then(|| format!("find-result-{}", f.selected)))
        .build(k)
        .key("find-query");
    let mut list = col().w_full().h(252.0).key("find-results");
    if results.is_empty() {
        list = list.center().child(
            ui::muted(
                k,
                s.t(
                    "没有匹配的设置，试试其他关键词",
                    "No matches. Try another keyword.",
                ),
            )
            .role("status")
            .key("find-empty"),
        );
    } else {
        let rows = results.into_iter().enumerate().map(|(i, entry)| {
            let active = i == f.selected;
            let page = entry.page.label(s.lang);
            row()
                .w_full()
                .h(36.0)
                .center_y()
                .px(10.0)
                .gap(10.0)
                .radius(7.0)
                .fill(if active {
                    k.c.bg_accent.alpha(0.13)
                } else {
                    rune::Color::TRANSPARENT
                })
                .hover_fill(k.c.hover)
                .child(ui::icon_el(
                    page_icon(entry.page),
                    16.0,
                    if active {
                        k.c.icon_accent
                    } else {
                        k.c.icon_muted
                    },
                ))
                .child(text(entry.title).font(k.ty.ui_medium).color(if active {
                    k.c.text_accent
                } else {
                    k.c.text_strong
                }))
                .child(spacer())
                .child(ui::muted(k, page))
                .on_press_tx(move |s: &mut Gui, tx| {
                    s.finder.selected = i;
                    choose(s, tx);
                })
                .label(format!("{page} · {}", entry.title))
                .key(format!("find-result-{i}"))
        });
        list = list
            .scroll(ScrollSpec::default())
            .child(col().w_full().children(rows));
    }
    Dialog::new("finder", title)
        .open(true)
        .width(500.0)
        .fit()
        .close_label(s.t("关闭", "Close"))
        .on_close(|s: &mut Gui| s.finder = Finder::default())
        .child(
            col()
                .w_full()
                .px(16.0)
                .pb(16.0)
                .gap(12.0)
                .child(input)
                .child(list)
                .child(ui::muted(
                    k,
                    format!(
                        "{}     Ctrl+{page_keys} {}",
                        s.t(
                            "↑ ↓ 选择     Enter 跳转     Esc 关闭",
                            "↑ ↓ Select     Enter Open     Esc Close"
                        ),
                        s.t("切换页面", "Switch page"),
                    ),
                )),
        )
        .build(k, layer);
}
