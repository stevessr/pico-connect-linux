//! Optional StatusNotifier tray. The ordinary window still exits on close.

use rune::{App, AppHandle, Tray, TrayError, TrayEvent, TrayIcon, TrayItem, TraySpec, Tx};

use crate::state::{Gui, Lang};

#[derive(Debug, PartialEq, Eq)]
enum Mode {
    Window,
    Tray,
    Background,
}

/// Leave Rune tooling and the plain demo independent of the live service. A demo
/// explicitly started with a tray gets its own instance for trying the tray safely.
fn launch<'a>(args: impl IntoIterator<Item = &'a str>, env: Option<&str>) -> Option<(Mode, bool)> {
    let mut mode = Mode::Window;
    let mut demo = false;
    for arg in args {
        match arg {
            "--tray" => mode = Mode::Tray,
            "--background" => mode = Mode::Background,
            "--demo" => demo = true,
            _ => return None,
        }
    }
    if mode == Mode::Window {
        if demo {
            return None;
        }
        if env == Some("1") {
            mode = Mode::Background;
        }
    }
    Some((mode, demo))
}

pub fn run(app: App<Gui>) {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args
        .iter()
        .any(|arg| matches!(arg.as_str(), "-h" | "--help"))
    {
        match Lang::detect() {
            Lang::Zh => eprintln!(
                "pico-connect-gui [--tray | --background] [--demo]\n\
                --tray        关闭窗口后继续在系统托盘中运行\n\
                --background  启动时直接驻留系统托盘（也可设置 PICO_TRAY=1）\n\
                --demo        使用示例数据运行，不启动后台服务"
            ),
            Lang::En => eprintln!(
                "pico-connect-gui [--tray | --background] [--demo]\n\
                --tray        Keep running in the tray when the window closes\n\
                --background  Start in the tray (also PICO_TRAY=1)\n\
                --demo        Use sample data without starting the service"
            ),
        }
        // Also print Rune's tooling options where they are available.
        #[cfg(debug_assertions)]
        app.run();
        return;
    }
    let env = std::env::var("PICO_TRAY").ok();
    let Some((mode, demo)) = launch(args.iter().map(String::as_str), env.as_deref()) else {
        return app.run();
    };
    let id = if demo {
        "org.pico.Connect.Demo"
    } else {
        "org.pico.Connect.Window"
    };
    if !rune::single_instance(id) {
        return;
    }
    if !demo && !rune::is_headless() {
        install_signal_quit(app.handle());
    }
    if mode == Mode::Window {
        return app.run();
    }
    let handle = app.handle();
    let tray = match create(handle.clone()) {
        Ok(tray) => tray,
        Err(err) => {
            tracing::warn!(target: "pico_connect_linux::gui", "Cannot create tray; using a normal window: {err}");
            return app.run();
        }
    };
    let start_hidden = mode == Mode::Background;
    let app = app
        .keep_running()
        .release_gpu_when_closed()
        .on_close(on_close)
        .init(move || {
            let mut gui = crate::init();
            tray.set_menu(menu(gui.lang));
            gui.tray = Some(tray);
            if start_hidden {
                gui.window_visible = false;
            }
            if !gui.running() {
                // Don't hide service startup errors behind a tray icon.
                gui.window_visible = true;
                handle.show();
            }
            gui
        });
    if mode == Mode::Background {
        app.windowless().run();
    } else {
        app.run();
    }
}

fn install_signal_quit(handle: AppHandle<Gui>) {
    let _ = std::thread::Builder::new()
        .name("pico-gui-signals".into())
        .spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            rt.block_on(async move {
                let mut sigterm =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
                let mut sigint =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok();
                let next_signal = async |term: &mut Option<tokio::signal::unix::Signal>,
                                         int: &mut Option<tokio::signal::unix::Signal>|
                       -> i32 {
                    tokio::select! {
                        _ = async {
                            if let Some(s) = term.as_mut() {
                                s.recv().await
                            } else {
                                std::future::pending::<Option<()>>().await
                            }
                        } => 143,
                        _ = async {
                            if let Some(s) = int.as_mut() {
                                s.recv().await
                            } else {
                                std::future::pending::<Option<()>>().await
                            }
                        } => 130,
                    }
                };
                next_signal(&mut sigterm, &mut sigint).await;
                tracing::info!(
                    target: "pico_connect_linux::gui",
                    "received termination signal; quitting cleanly"
                );
                handle.quit();
                let code = next_signal(&mut sigterm, &mut sigint).await;
                std::process::exit(code);
            });
        });
}

fn on_close(s: &mut Gui, tx: &mut Tx) {
    // A successfully constructed tray does not imply a visible icon. The probe
    // is asynchronous; never strand the service while it is pending or absent.
    if s.tray.as_ref().and_then(Tray::host_shown) != Some(true) {
        tx.quit();
        return;
    }
    s.window_visible = false;
    if s.pad_active {
        s.set_pad_active(false);
    }
    s.open = None;
    s.persist_settings(true);
}

pub fn menu(lang: Lang) -> Vec<TrayItem> {
    let (open, hide, quit) = match lang {
        Lang::Zh => ("打开 PICO Connect", "收起窗口", "退出 PICO Connect"),
        Lang::En => ("Open PICO Connect", "Hide window", "Quit PICO Connect"),
    };
    vec![
        TrayItem::action("open", open),
        TrayItem::action("hide", hide),
        TrayItem::Separator,
        TrayItem::action("quit", quit),
    ]
}

fn create(handle: AppHandle<Gui>) -> Result<Tray, TrayError> {
    let icon = TrayIcon::from_png(include_bytes!("../../packaging/linux/pico-tray.png"))?;
    let spec = TraySpec::new("pico-connect-gui", "PICO Connect", icon)
        .tooltip("PICO Connect")
        .menu(menu(Lang::detect()));
    Tray::new(spec, move |event| match event {
        TrayEvent::Activate { token: Some(token) } => handle.activate(token),
        TrayEvent::Activate { token: None } => handle.open(),
        TrayEvent::Menu(id) => match id.as_str() {
            "open" => handle.open(),
            "hide" => handle.close(),
            "quit" => handle.quit(),
            _ => {}
        },
        // Also covers the initial probe on desktops without a StatusNotifier host.
        TrayEvent::HostChanged(false) => {
            tracing::warn!(target: "pico_connect_linux::gui", "No tray host; showing the window. Closing it will exit");
            handle.show();
        }
        _ => {}
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_requires_opt_in() {
        for env in [None, Some("0"), Some(""), Some("false")] {
            assert_eq!(launch([], env), Some((Mode::Window, false)));
        }
        assert_eq!(launch([], Some("1")), Some((Mode::Background, false)));
        assert_eq!(launch(["--tray"], Some("1")), Some((Mode::Tray, false)));
        assert_eq!(
            launch(["--background"], None),
            Some((Mode::Background, false))
        );
    }

    #[test]
    fn demo_and_snap_never_activate_the_live_instance() {
        assert_eq!(launch(["--demo"], Some("1")), None);
        assert_eq!(
            launch(["--demo", "--background"], None),
            Some((Mode::Background, true))
        );
        assert_eq!(launch(["--tray", "--snap", "demo.png"], Some("1")), None);
        assert_eq!(launch(["--list-scenes"], Some("1")), None);
    }
}
