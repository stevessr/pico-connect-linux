use super::*;
use pico_connect_linux::session::MAX_DESKTOP_BITRATE_KBPS;
use pico_connect_linux::desktop::budget::{FLOOR, output_key};

pub(super) fn panel(s: &Gui, k: &Kit) -> El {
    let cfg = &s.cfg;
    let budget = &cfg.desktop_budget;
    let mut rows = vec![explained(
        k,
        s.t("跟随 VR 双眼总码率上限", "Follow VR stereo maximum"),
        s.t(
            "只读取双眼总上限，不使用无线初始值。修改后重启服务。",
            "Uses the stereo ceiling, not the Wi-Fi startup rate. Restart to apply.",
        ),
        switch(k, budget.follow_vr, |s| {
            s.cfg.desktop_budget.follow_vr = !s.cfg.desktop_budget.follow_vr;
        })
        .key("desktop-budget-follow"),
    )];
    let label = s.t("桌面总上限", "Desktop total cap");
    let cap = cfg.desktop_cap_kbps() as f64 / 1000.;
    if budget.follow_vr {
        rows.push(item(k, label, muted(k, &format!("{cap} Mbps"))));
    } else {
        rows.push(slider_item(
            k,
            label,
            "desktop-budget-cap",
            cap as f32,
            FLOOR as f32 / 1000.0..=MAX_DESKTOP_BITRATE_KBPS as f32 / 1000.0,
            1.,
            format!("{cap} Mbps"),
            |s, mbps, _| {
                s.cfg.desktop_budget.independent_kbps =
                    mbps_to_kbps(mbps as f64, FLOOR, MAX_DESKTOP_BITRATE_KBPS);
            },
        ));
    }
    let mut outputs = std::collections::BTreeMap::new();
    for d in &s.displays_edit {
        if let Some(key) = output_key(d) {
            let name = if key.starts_with("virtual:") {
                format!("{} · {}", d.display_name, d.display_id)
            } else {
                d.display_name.clone()
            };
            outputs.insert(key, name);
        }
    }
    for key in budget.targets.keys() {
        outputs
            .entry(key.clone())
            .or_insert_with(|| format!("{key} · {}", s.t("离线", "Offline")));
    }
    for (key, name) in outputs {
        let target = budget.targets.get(&key);
        let rate = target.copied().unwrap_or(cfg.desktop_bitrate_kbps) as f64 / 1000.;
        let toggle_key = key.clone();
        let toggle = switch(k, target.is_some(), move |s| {
            let cfg = &mut s.cfg;
            if cfg.desktop_budget.targets.remove(&toggle_key).is_none() {
                cfg.desktop_budget
                    .targets
                    .insert(toggle_key.clone(), cfg.desktop_bitrate_kbps);
            }
        })
        .key(format!("override-{key}"));
        let mut control = row().center_y().gap(8.);
        if target.is_some() {
            let slider_key = format!("target-{key}");
            control = control.child(
                rune_kit::Slider::new(slider_key.clone(), rate as f32)
                    .label(name.clone())
                    .hide_label()
                    .range(4.0..=1000.0)
                    .step(1.)
                    .value_text(format!("{rate} Mbps"))
                    .width(180.)
                    .on_change(move |s: &mut Gui, v, _| {
                        s.cfg.desktop_budget.targets.insert(
                            key.clone(),
                            mbps_to_kbps(v as f64, FLOOR, MAX_DESKTOP_BITRATE_KBPS),
                        );
                    })
                    .build(k)
                    .key(slider_key),
            );
        } else {
            control = control.child(muted(k, s.t("每屏默认", "Default")));
        }
        rows.push(item(
            k,
            &name,
            control
                .child(muted(k, &format!("{rate} Mbps")))
                .child(toggle),
        ));
    }
    group(k, s.t("多屏码率", "Display budgets"), Some(info(k, s.t(
        "重启生效。仅串流中的屏幕分配预算，超出总上限时按比例缩减。每屏至少 4 Mbps，不足时拒绝新增请求。限制编码目标，不限制网络瞬时峰值。",
        "Restart to apply. Active screens share the cap proportionally. A new request needs at least 4 Mbps per screen. Limits encoder targets, not network peaks."
    ))), rows)
}
