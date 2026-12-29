//! Global protocol selector, independent of the active settings page.
use rune::{El, col, text};
use rune_kit::Kit;
use crate::state::Gui;
use crate::ui::select_owned_width;

pub fn selector(s: &Gui, k: &Kit, layer: &mut Vec<El>) -> El {
    let version = s.cfg.reported_app_version(s.peer_name());
    let current = s.cfg.app_version_name.as_deref().unwrap_or("auto");
    let mut options = vec![
        ("auto".to_owned(), s.t("自动识别", "Auto detect").to_owned()),
        ("10.6.6".to_owned(), s.t("10.6.6 · 旧版", "10.6.6 · Legacy").to_owned()),
        ("10.6.7".to_owned(), "10.6.7 · SDK".into()),
        ("20.6.7.8".to_owned(), s.t("20.6.7.8 · 新版", "20.6.7.8 · Modern").to_owned()),
    ];
    if !options.iter().any(|(id, _)| id == current) {
        options.push((current.to_owned(), format!("{current} · {}", s.t("自定义", "Custom"))));
    }

    let active = s.st.connected_peer.as_ref().map(|p| p.protocol_version.as_str());
    let detail = match (active, s.cfg.app_version_name.as_deref(), s.cfg.protocol) {
        (Some(v), _, _) if v != version => format!("{}: {v} · {}", s.t("运行中", "Active"), s.t("需重启", "Restart required")),
        (_, None, pico_connect_linux::headset::ProtocolMode::Connect10) => {
            format!("{}: {version}", s.t("强制 10.6", "Forced 10.6"))
        }
        (_, None, pico_connect_linux::headset::ProtocolMode::Modern) => {
            format!("{}: {version}", s.t("强制 20.x", "Forced 20.x"))
        }
        (_, None, pico_connect_linux::headset::ProtocolMode::Auto) => {
            format!("{}: {version}", s.t("自动目标", "Auto target"))
        }
        (_, Some("10.6.7"), _) => s.t("SDK 已核验 · 兼容封包", "SDK verified · safe packets").into(),
        _ => s.t("重启服务后生效", "Applies on restart").into(),
    };
    col().w_full().gap(4.0)
        .child(rune::row().gap(4.0).center_y().child(text(s.t("协议版本", "Protocol version")).font(k.ty.small).color(k.c.text_muted)).child(crate::ui::info(k, &detail)))
        .child(select_owned_width(s, k, layer, "global-protocol-version", options, current, 204.0, |s, id| s.select_protocol_version(id)).label(s.t("协议版本", "Protocol version")))
}
