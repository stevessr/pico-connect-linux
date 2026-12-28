use std::collections::HashMap;

pub(crate) fn spawn_output_watch_rx(
    mut stop: tokio::sync::watch::Receiver<bool>,
) -> Option<tokio::sync::mpsc::Receiver<()>> {
    use std::os::fd::AsFd;
    use tokio::io::unix::AsyncFd;
    use wayland_client::{
        Connection, Dispatch, Proxy, QueueHandle,
        protocol::{wl_output, wl_registry},
    };

    #[derive(Default)]
    struct WatchState {
        output_globals: HashMap<u32, wl_output::WlOutput>,
        dirty: bool,
        initialized: bool,
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for WatchState {
        fn event(
            state: &mut Self,
            reg: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            _: &(),
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            match event {
                wl_registry::Event::Global {
                    name,
                    interface,
                    version,
                } if interface == "wl_output" => {
                    let ver = version.min(4);
                    let out = reg.bind::<wl_output::WlOutput, _, _>(name, ver, qh, ());
                    state.output_globals.insert(name, out);
                    if state.initialized {
                        state.dirty = true;
                    }
                }
                wl_registry::Event::GlobalRemove { name } => {
                    if let Some(out) = state.output_globals.remove(&name) {
                        if out.version() >= 3 {
                            out.release();
                        }
                        state.dirty = true;
                    }
                }
                _ => {}
            }
        }
    }

    impl Dispatch<wl_output::WlOutput, ()> for WatchState {
        fn event(
            state: &mut Self,
            _: &wl_output::WlOutput,
            event: wl_output::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if !state.initialized {
                return;
            }
            if matches!(
                event,
                wl_output::Event::Geometry { .. }
                    | wl_output::Event::Mode { .. }
                    | wl_output::Event::Scale { .. }
                    | wl_output::Event::Done
            ) {
                state.dirty = true;
            }
        }
    }

    let conn = Connection::connect_to_env().ok()?;
    let mut queue = conn.new_event_queue::<WatchState>();
    let qh = queue.handle();
    let _registry = conn.display().get_registry(&qh, ());
    let mut state = WatchState::default();
    queue.roundtrip(&mut state).ok()?;
    queue.roundtrip(&mut state).ok()?;
    state.initialized = true;
    state.dirty = false;

    let owned_fd = conn.as_fd().try_clone_to_owned().ok()?;
    // SAFETY: `owned_fd` is a duplicated fd owned exclusively by this `AsyncFd`
    // and is not closed independently while registered with tokio.
    let async_fd = unsafe { AsyncFd::register(owned_fd) }.ok()?;
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    tokio::spawn(async move {
        loop {
            if queue.dispatch_pending(&mut state).is_err() {
                break;
            }
            let _ = conn.flush();
            if state.dirty {
                state.dirty = false;
                let _ = tx.try_send(());
            }
            let Some(read_guard) = queue.prepare_read() else {
                continue;
            };
            tokio::select! {
                biased;
                res = stop.changed() => {
                    drop(read_guard);
                    if res.is_err() || *stop.borrow() {
                        break;
                    }
                }
                ready = async_fd.readable() => {
                    let Ok(mut guard) = ready else {
                        drop(read_guard);
                        break;
                    };
                    match read_guard.read() {
                        Ok(_) => {}
                        Err(wayland_client::backend::WaylandError::Io(e))
                            if e.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(_) => break,
                    }
                    guard.clear_ready();
                }
            }
        }
    });
    Some(rx)
}
