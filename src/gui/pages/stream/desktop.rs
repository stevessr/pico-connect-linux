use rune::El;
use rune_kit::Kit;

use pico_connect_linux::media::encoder::CaptureSource;

use crate::state::Gui;
use crate::ui::{explained, group, info, item, select, select_owned, slider_item, switch};

use super::{Bitrate, Panel, budget};

pub(super) fn desktop_panels(s: &Gui, k: &Kit, layer: &mut Vec<El>) -> Vec<Panel> {
    let c = &s.cfg;
    let restart = info(k, s.t("重启服务后生效", "Applies on restart"));
    // ---- Desktop ----------------------------------------------------------------------
    let capture = [
        ("auto", CaptureSource::Auto, s.t("自动", "Auto")),
        ("x11", CaptureSource::X11, "X11"),
        (
            "screencopy",
            CaptureSource::Screencopy,
            s.t("Wayland 截屏", "Wayland screencopy"),
        ),
        ("pipewire", CaptureSource::PipeWire, "PipeWire"),
        ("test", CaptureSource::TestPattern, s.t("测试画面", "Test pattern")),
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
                        .map(|(id, _, l)| (*id, (*l).to_owned()))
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
                    options.extend([30u32,45,60,72,90,120,144,165,180,200,240].into_iter().map(|f| (f.to_string(),format!("{f} Hz"))));
                    let current = c.desktop_fps.to_string();
                    if !options.iter().any(|(id,_)| id == &current) { options.push((current.clone(),format!("{} Hz",c.desktop_fps))); }
                    select_owned(s,k,layer,"desk-fps",options,&current,|s,id| {
                        if let Ok(fps)=id.parse::<u32>() { s.cfg.desktop_fps=if fps==0 {0} else {fps.clamp(30,pico_connect_linux::refresh_rate::MAX_DESKTOP_FPS)}; }
                    })
                },
            ),
            explained(k,s.t("动态分辨率（实验性）","Dynamic resolution (experimental)"), s.t("仅原生 Niri/NVENC，使用支持的同宽高比模式；不改变系统显示模式，重启生效。","Native Niri/NVENC only; supported same-aspect modes, unchanged OS mode. Restart to apply."),
                switch(k,c.desktop_dynamic_resolution,|s|s.cfg.desktop_dynamic_resolution=!s.cfg.desktop_dynamic_resolution)),
            explained(
                k, s.t("每屏默认目标", "Default per display"),
                s.t("TCP 实验性上限 1000 Mbps，实际吞吐取决于网络和编码器。USB 上限不变。", "Experimental TCP ceiling: 1000 Mbps. Actual throughput depends on the encoder and network. USB is unchanged."),
                Bitrate::Desktop.control(s, k),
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
        ("stream-desktop-budget", s.t("多屏码率", "Display budgets"), budget::panel(s, k)),
        ("stream-desktop-picture", s.t("桌面画质", "Desktop picture"), picture),
    ]
}
