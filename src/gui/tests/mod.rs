use super::*;
use rune::{Env, Runtime};

mod desktop_input;
mod encoding;
mod navigation_and_layout;
mod overview_and_service;
mod stream;

fn scene(name: &str) -> Runtime<Gui> {
    let mut gui = Gui::new(true);
    demo::fill(&mut gui);
    let &(_, setup) = demo::SCENES.iter().find(|(id, _)| *id == name).unwrap();
    setup(&mut gui);
    gui.lang = Lang::En;
    let mut rt = Runtime::new(gui, view, (900.0, 600.0), Env::new(true, 1.0));
    // Inspect the final scroll position, not a frame partway through a glide.
    rt.set_system_reduced_motion(true);
    rt
}

fn settle(rt: &mut Runtime<Gui>) {
    rt.settle_all();
    rt.frame(1.0 / 60.0);
}

fn element(rt: &Runtime<Gui>, key: &str) -> rune::ElementInfo {
    rt.elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some(key) && !e.exiting)
        .unwrap_or_else(|| panic!("missing {key}"))
}

fn press(rt: &mut Runtime<Gui>, key: rune::Key) {
    rt.key(KeyEvent {
        key,
        mods: Default::default(),
    });
    settle(rt);
}
