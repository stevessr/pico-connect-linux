use super::*;

#[test]
fn controller_rotation_reveals_trigger_and_keyboard_maps_it() {
    let mut rt = scene("p4u-input");
    settle(&mut rt);
    rt.click("jump-desktop-input");
    settle(&mut rt);
    let [x, y, w, h] = rt.presented("model-0").unwrap().0;
    let (x, y) = (x + w * 0.25, y + h * 0.65);
    rt.pointer_down(x, y);
    rt.pointer_move(x + 174.0, y);
    rt.pointer_up(x + 174.0, y);
    settle(&mut rt);
    assert!(rt.find("hit-map-l-x").is_none());
    assert!(rt.find("hit-map-r-a").is_some());
    rt.click("hit-map-l-trigger");
    settle(&mut rt);
    rt.click("map-l-trigger-option-30");
    settle(&mut rt);
    assert!(rt.state.open.is_some());
    rt.click("binding-confirm");
    settle(&mut rt);
    assert_eq!(rt.state.cfg.desktop_input_tuning.as_ref().unwrap().left_buttons[3], 30);
    assert!(rt.state.open.is_none());
}

#[test]
fn curve_clicks_insert_drag_delete_and_reset_knots() {
    let mut rt = scene("p4u-input");
    settle(&mut rt);
    rt.click("jump-desktop-stick");
    settle(&mut rt);
    let [x, y, w, h] = rt.presented("stick-plot").unwrap().0;
    let click = |rt: &mut Runtime<Gui>, u: f32, v: f32| {
        rt.pointer_down(x + u*w, y + v*h);
        rt.pointer_up(x + u*w, y + v*h);
        settle(rt);
    };
    let points = |rt: &Runtime<Gui>| rt.state.cfg.desktop_input_tuning.as_ref().unwrap().shared.stick_points.clone();
    click(&mut rt, 0.1, 0.4);
    assert!(points(&rt).is_empty());
    click(&mut rt, 0.8, 0.25);
    click(&mut rt, 0.4, 0.8);
    let p = points(&rt);
    assert_eq!(p.len(), 2);
    assert!((p[0][0] - 0.25).abs() < 0.01 && (p[1][0] - 0.75).abs() < 0.01);
    rt.pointer_down(x+0.8*w, y+0.25*h);
    rt.pointer_move(x+0.7*w, y+0.5*h);
    rt.pointer_up(x+0.7*w, y+0.5*h);
    settle(&mut rt);
    assert!((points(&rt)[1][1]-0.5).abs()<0.01);
    click(&mut rt, 0.4, 0.8);
    click(&mut rt, 0.4, 0.8);
    assert_eq!(points(&rt).len(), 1);
    rt.click("curve-reset");
    assert!(points(&rt).is_empty());
}

#[test]
fn dragging_plot_updates_only_the_exponent() {
    let mut rt = scene("p4u-input");
    settle(&mut rt);
    rt.click("jump-desktop-stick");
    settle(&mut rt);
    let [x, y, w, h] = rt.presented("stick-plot").unwrap().0;
    let mut expected = rt.state.cfg.desktop_input_tuning.clone().unwrap();
    let x = x + w * (1.0 + expected.shared.stick_deadzone as f32) / 2.0;
    rt.pointer_down(x, y + h * 0.6);
    rt.pointer_move(x, y + h * 0.75);
    rt.pointer_up(x, y + h * 0.75);
    settle(&mut rt);
    expected.shared.stick_curve = 2.0;
    assert_eq!(rt.state.cfg.desktop_input_tuning.as_ref(), Some(&expected));
}

#[test]
fn extended_keys_fit_and_reopen_as_a_controller_chord() {
    let mut rt = scene("p4u-input");
    rt.state.cfg.desktop_input_tuning = None;
    settle(&mut rt);
    rt.click("jump-desktop-input");
    settle(&mut rt);
    rt.click("hit-map-r-a");
    settle(&mut rt);
    let footer = rt.presented("binding-confirm").unwrap().0;
    for code in (183..=194).chain([
        165, 164, 163, 166, 113, 114, 115, 248, 224, 225, 244, 245, 227, 228, 229, 230,
        0x24b, 0x24c, 0x24d, 0x212, 152, 142, 140, 217,
    ]) {
        let key = format!("map-r-a-option-{code}");
        let [x, y, w, h] = rt.presented(&key).unwrap().0;
        assert!(x >= 0. && x + w <= 900. && y > 0. && y + h <= footer[1], "{key}");
    }
    for code in [183, 194, 29, 164, 0x24d] {
        rt.click(&format!("map-r-a-option-{code}"));
        settle(&mut rt);
    }
    rt.click("binding-confirm");
    settle(&mut rt);
    rt.click("hit-map-r-a");
    settle(&mut rt);
    assert_eq!(rt.state.binding_draft, [29, 183, 194, 164, 0x24d]);
}

#[test]
fn stick_flick_measure_and_cancel_from_stick_panel() {
    let mut rt = scene("p4u-input");
    rt.state.cfg.desktop_input_tuning.as_mut().unwrap().stick_flick = [true, false];
    settle(&mut rt);
    rt.click("jump-desktop-stick");
    settle(&mut rt);
    rt.click("measure-left");
    settle(&mut rt);
    assert_eq!(rt.state.flick_calibration.as_ref().unwrap().side, 0);
    rt.click("measure-left");
    settle(&mut rt);
    assert!(rt.state.flick_calibration.is_none());
    assert_eq!(rt.state.cfg.desktop_input_tuning.as_ref().unwrap().stick_flick_limits_ms, [220, 280]);
    for (stage, key) in ["flick-out-ms", "flick-back-ms"].into_iter().enumerate() {
        let limits = |rt: &Runtime<Gui>| rt.state.cfg.desktop_input_tuning.as_ref().unwrap().stick_flick_limits_ms;
        let before = limits(&rt);
        let [x, y, w, h] = rt.presented(key).unwrap().0;
        rt.pointer_down(x + w * 0.35, y + h * 0.5);
        rt.pointer_move(x + w * 0.55, y + h * 0.5);
        rt.pointer_up(x + w * 0.55, y + h * 0.5);
        settle(&mut rt);
        assert_ne!(limits(&rt)[stage], before[stage]);
        assert_eq!(limits(&rt)[1-stage], before[1-stage]);
    }
    rt.click("legacy-flick-axes");
    assert!(rt.state.cfg.desktop_input_tuning.as_ref().unwrap().stick_flick_legacy_axes);
}

#[test]
fn stick_flick_editor_keeps_click_and_directions_independent() {
    use pico_connect_linux::desktop::input::STICK_FIRST;
    let mut rt = scene("p4u-input");
    rt.state.cfg.desktop_input_tuning = None;
    settle(&mut rt);
    rt.click("jump-desktop-input");
    settle(&mut rt);
    rt.wheel(480., 350., -420.);
    settle(&mut rt);
    rt.click("map-l-flick");
    settle(&mut rt);
    assert_eq!(rt.state.cfg.desktop_input_tuning.as_ref().unwrap().stick_flick, [true, false]);
    assert!(rt.find("map-r-stick-up-trigger").is_none());
    for (key, code) in [("map-l-stick-up", 30), ("map-l-stick", 28)] {
        rt.click(&format!("{key}-trigger"));
        settle(&mut rt);
        if key == "map-l-stick-up" {
            assert_eq!(rt.state.binding_draft, [103]);
            rt.click("binding-clear");
            settle(&mut rt);
        }
        rt.click(&format!("{key}-option-{code}"));
        settle(&mut rt);
        rt.click("binding-confirm");
        settle(&mut rt);
    }
    let tuning = rt.state.cfg.desktop_input_tuning.as_ref().unwrap();
    assert_eq!(tuning.binding(0, STICK_FIRST), [30]);
    assert_eq!(tuning.binding(0, 2), [28]);
    assert_eq!(tuning.binding(1, STICK_FIRST), [103]);
}

#[test]
fn chord_picker_only_applies_on_confirmation() {
    let mut rt = scene("p4u-input");
    rt.state.cfg.desktop_input_tuning = None;
    settle(&mut rt);
    rt.click("jump-desktop-input");
    settle(&mut rt);
    rt.click("hit-map-r-a");
    settle(&mut rt);
    rt.click("map-r-a-option-96");
    settle(&mut rt);
    rt.click("binding-cancel");
    settle(&mut rt);
    assert!(rt.state.cfg.desktop_input_tuning.is_none());
    rt.click("hit-map-r-a");
    settle(&mut rt);
    for code in [274, 46, 29, 42, 42] {
        rt.click(&format!("map-r-a-option-{code}"));
        settle(&mut rt);
    }
    assert_eq!(rt.state.binding_draft, [29, 46, 274]);
    assert!(rt.state.cfg.desktop_input_tuning.is_none());
    rt.click("binding-confirm");
    settle(&mut rt);
    let t = rt.state.cfg.desktop_input_tuning.as_ref().unwrap();
    assert_eq!(t.binding(1, 0), [29, 46, 274]);
    rt.click("hit-map-r-a");
    settle(&mut rt);
    assert_eq!(rt.state.binding_draft, [29, 46, 274]);
    rt.click("map-r-a-option-0");
    settle(&mut rt);
    assert_eq!(rt.state.binding_draft, [0]);
    press(&mut rt, rune::Key::Escape);
    assert!(rt.state.open.is_none());
    assert_eq!(rt.state.cfg.desktop_input_tuning.as_ref().unwrap().binding(1, 0), [29, 46, 274]);
}

#[test]
fn controller_diagram_opens_the_correct_binding_without_editing_other_buttons() {
    let mut rt = scene("p4u-input");
    settle(&mut rt);
    rt.click("jump-desktop-input");
    settle(&mut rt);
    let original = rt.state.cfg.desktop_input_tuning.clone().unwrap();
    assert!(rt.find("hit-map-r-menu").is_none());
    rt.click("hit-map-r-a");
    settle(&mut rt);
    assert_eq!(rt.state.open, Some("map-r-a"));
    assert!(rt.state.pending_groups().is_empty());
    let r = rt.presented("map-r-a-trigger").unwrap().0;
    assert!(r[1] >= 0.0 && r[1] + r[3] < 600.0);
    rt.click("map-r-a-option-273");
    settle(&mut rt);
    assert!(rt.state.open.is_some());
    rt.click("binding-confirm");
    settle(&mut rt);
    let mut expected = original;
    expected.right_buttons[0] = 273;
    assert_eq!(rt.state.cfg.desktop_input_tuning.as_ref(), Some(&expected));
    assert!(rt.state.pending_groups().is_empty());
}

#[test]
fn p4u_controller_jump_aligns_cards_and_keeps_bindings_independent() {
    let mut rt = scene("p4u-input");
    rt.state.cfg.desktop_input_tuning = None;
    settle(&mut rt);
    assert!(rt.find("jump-desktop-edge").is_none());
    assert!(rt.find("jump-desktop-stick").is_none());
    rt.click("jump-desktop-input");
    settle(&mut rt);
    let input = rt.presented("desktop-input").unwrap().0;
    assert!((input[1] - 16.0).abs() < 2.0, "{input:?}");
    let left = rt.presented("controller-left").unwrap().0;
    let right = rt.presented("controller-right").unwrap().0;
    assert_eq!(left[1..], right[1..]);
    assert!(left[0] + left[2] < right[0] && right[0] + right[2] <= 900.0);
    rt.click("map-l-trigger-trigger");
    assert_eq!(rt.state.open, Some("map-l-trigger"));
    rt.click("map-l-trigger-option-272");
    settle(&mut rt);
    assert!(rt.state.open.is_some());
    rt.click("binding-confirm");
    settle(&mut rt);
    let tuning = rt.state.cfg.desktop_input_tuning.as_ref().unwrap();
    assert_eq!(tuning.left_buttons[3], 272);
    assert_eq!(
        tuning.right_buttons[3],
        pico_connect_linux::desktop::input::BUTTON_NATIVE
    );
    assert!(rt.find("jump-desktop-stick").is_some());
    assert!(rt.find("map-r-menu-trigger").is_some());
    rt.click("nav-Desktop");
    settle(&mut rt);
    assert!(rt.presented("page-content").unwrap().0[1].abs() < 1.0);
    assert!(rt.state.last_jump.is_none());
}

#[test]
fn split_stick_controls_edit_only_selected_hand() {
    let mut rt = scene("p4u-input");
    settle(&mut rt);
    rt.click("jump-desktop-stick");
    settle(&mut rt);
    assert!(rt.find("stick-side").is_none());
    rt.click("share-response");
    settle(&mut rt);
    let [x,y,w,h] = rt.presented("stick-side").unwrap().0;
    rt.pointer_down(x+w*0.75, y+h/2.);
    rt.pointer_up(x+w*0.75, y+h/2.);
    settle(&mut rt);
    assert_eq!(rt.state.stick_side, 1);
    let [x,y,w,h] = rt.presented("stick-plot").unwrap().0;
    rt.pointer_down(x+w*0.6, y+h*0.4);
    rt.pointer_up(x+w*0.6, y+h*0.4);
    settle(&mut rt);
    let t = rt.state.cfg.desktop_input_tuning.as_ref().unwrap();
    assert_eq!(t.profile(0), &t.shared);
    assert_ne!(t.profile(1), &t.shared);
}

#[test]
fn measure_press_updates_mouse_and_cancels_outside() {
    let mut rt = scene("desktop");
    rt.state.cfg.desktop_input_tuning = None;
    settle(&mut rt);
    rt.click("jump-desktop-mouse");
    settle(&mut rt);
    let [x, y, w, h] = rt.presented("measure-press").unwrap().0;
    for cancel in [true, false] {
        rt.pointer_down(x+w/2., y+h/2.);
        rt.frame(1.0/60.0);
        assert!(rt.state.measure_press.is_some(), "cancel={cancel} rect={x},{y},{w},{h}");
        rt.state.measure_press.as_mut().unwrap().0 -= std::time::Duration::from_millis(612);
        if cancel { rt.pointer_move(x-10., y); }
        rt.pointer_up(x+w/2., y+h/2.);
        settle(&mut rt);
        assert!(rt.state.measure_press.is_none());
        assert_eq!(rt.state.cfg.desktop_input_tuning.is_none(), cancel);
    }
    assert!((612..=800).contains(&rt.state.cfg.desktop_input_tuning.as_ref().unwrap().long_press_ms));
}

#[test]
fn measure_press_owns_one_source_and_cancels_on_focus_loss() {
    use rune::Key;
    let mut rt = scene("desktop");
    rt.state.cfg.desktop_input_tuning = None;
    settle(&mut rt);
    rt.click("jump-desktop-mouse");
    settle(&mut rt);
    let [x, y, w, h] = rt.presented("measure-press").unwrap().0;
    let (x, y) = (x + w/2., y + h/2.);
    let key = |key| KeyEvent { key, mods: Default::default() };
    rt.pointer_down(x, y);
    settle(&mut rt);
    rt.key(key(Key::Enter));
    settle(&mut rt);
    rt.key_up(key(Key::Enter));
    settle(&mut rt);
    assert!(matches!(rt.state.measure_press, Some((_, None))));
    rt.state.measure_press.as_mut().unwrap().0 -= std::time::Duration::from_millis(330);
    rt.window_focus(false);
    settle(&mut rt);
    assert!(rt.state.measure_press.is_none());
    rt.window_focus(true);
    rt.pointer_up(x, y);
    settle(&mut rt);
    rt.update(|_, tx| tx.focus("measure-press", true));
    settle(&mut rt);
    rt.key(key(Key::Enter));
    settle(&mut rt);
    let started = rt.state.measure_press.clone().unwrap();
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.repeat_key(key(Key::Escape));
    settle(&mut rt);
    assert_eq!(rt.state.measure_press.as_ref(), Some(&started));
    rt.key(key(Key::Escape));
    rt.repeat_key(key(Key::Enter));
    settle(&mut rt);
    assert!(rt.state.measure_press.is_none());
    rt.key_up(key(Key::Enter));
    settle(&mut rt);
    assert!(rt.state.cfg.desktop_input_tuning.is_none());
    let space = Key::Text(" ".into());
    rt.key(key(space.clone()));
    settle(&mut rt);
    rt.state.measure_press.as_mut().unwrap().0 -= std::time::Duration::from_millis(2300);
    rt.key_up(key(space));
    settle(&mut rt);
    assert_eq!(rt.state.cfg.desktop_input_tuning.as_ref().unwrap().long_press_ms, 2000);
    rt.key(key(Key::Enter));
    settle(&mut rt);
    assert!(rt.state.measure_press.is_some());
    rt.state.set_page(Page::Overview);
    assert!(rt.state.measure_press.is_none());
}

#[test]
fn cursor_policy_is_independent_of_bindings_and_survives_settings_reload() {
    use pico_connect_linux::desktop::input::CursorPolicy;

    let mut rt = scene("p4u");
    rt.state.cfg.desktop_input_tuning = None;
    rt.state.cfg.cursor_policy = Some(CursorPolicy::OnInput);
    settle(&mut rt);
    rt.click("jump-desktop-mouse");
    settle(&mut rt);
    rt.click("cursor-policy/segment0");
    assert_eq!(rt.state.cfg.cursor_policy, Some(CursorPolicy::Always));
    let saved = settings::Settings::capture(&rt.state);
    rt.click("cursor-policy/segment1");
    assert_eq!(rt.state.cfg.cursor_policy, Some(CursorPolicy::OnInput));
    assert!(rt.state.cfg.desktop_input_tuning.is_none());
    saved.apply(&mut rt.state);
    assert_eq!(rt.state.cfg.cursor_policy, Some(CursorPolicy::Always));
    assert!(rt.state.cfg.desktop_input_tuning.is_none());
}
