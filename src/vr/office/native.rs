//! Session-scoped foreign toplevel capture; never bind an output or bypass
//! compositor policy. One event queue services all panels on the visible page.
use super::{HEIGHT, Image, Layout, Status, WIDTH, Wall, Window};
use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    os::{
        fd::{AsFd, AsRawFd, FromRawFd},
        unix::fs::FileExt,
    },
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};
use tokio::sync::watch;
use wayland_client::{
    Connection, Dispatch, QueueHandle, WEnum, delegate_noop,
    protocol::{wl_buffer, wl_callback, wl_output, wl_registry, wl_shm, wl_shm_pool},
};
use wayland_protocols::ext::{
    foreign_toplevel_list::v1::client::{
        ext_foreign_toplevel_handle_v1::{self as handle, ExtForeignToplevelHandleV1 as Handle},
        ext_foreign_toplevel_list_v1::{self as list, ExtForeignToplevelListV1 as List},
    },
    image_capture_source::v1::client::{
        ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1 as Sources,
        ext_image_capture_source_v1::ExtImageCaptureSourceV1 as Source,
    },
    image_copy_capture::v1::client::{
        ext_image_copy_capture_frame_v1::{self as frame, ExtImageCopyCaptureFrameV1 as Frame},
        ext_image_copy_capture_manager_v1::{
            self as manager, ExtImageCopyCaptureManagerV1 as Manager,
        },
        ext_image_copy_capture_session_v1::{
            self as session, ExtImageCopyCaptureSessionV1 as Session,
        },
    },
};

pub(super) const PAGE: usize = 6;
const INTERVAL: Duration = Duration::from_millis(50);
type Owner = Weak<Mutex<Wall>>;

pub(super) struct Browser {
    generation: Arc<()>,
    follow: bool,
    pub page: usize,
    pub listed: BTreeMap<u32, (String, Option<&'static str>)>,
    message: String,
    pub removed: BTreeSet<u32>,
    pub positions: BTreeMap<u32, Layout>,
}

impl Browser {
    pub fn pages(&self) -> usize {
        self.listed.len().div_ceil(PAGE).max(1)
    }

    pub fn description(&self) -> String {
        format!(
            "native {} | page {}/{} | {} toplevels | follow={}\n",
            self.message,
            self.page,
            self.pages(),
            self.listed.len(),
            self.follow
        )
    }

    pub fn start(owner: Owner, follow: bool, first: u32) -> Result<Self> {
        Self::launch(owner, follow, first, Connection::connect_to_env)
    }

    fn launch<E: std::error::Error + Send + Sync + 'static>(
        owner: Owner,
        follow: bool,
        first: u32,
        connect: impl FnOnce() -> std::result::Result<Connection, E> + Send + 'static,
    ) -> Result<Self> {
        let generation = Arc::new(());
        let token = Arc::downgrade(&generation);
        std::thread::Builder::new()
            .name("pico-office-windows".into())
            .spawn(move || {
                let result = connect()
                    .map_err(anyhow::Error::from)
                    .and_then(|conn| run(conn, &owner, &token, follow, first));
                if let Err(e) = result {
                    tracing::warn!(error = %e, "VR Office native capture stopped");
                    if let Some(wall) = owner.upgrade() {
                        let mut wall = wall.lock().unwrap();
                        if let Some(b) = wall
                            .native
                            .as_mut()
                            .filter(|b| token.ptr_eq(&Arc::downgrade(&b.generation)))
                        {
                            b.message =
                                format!("unavailable: {e}; use office clear, then office add");
                            b.listed.clear();
                            b.page = 1;
                            wall.windows.clear();
                        }
                    }
                }
            })?;
        Ok(Self {
            generation,
            follow,
            page: 1,
            listed: BTreeMap::new(),
            message: "connecting".into(),
            removed: BTreeSet::new(),
            positions: BTreeMap::new(),
        })
    }
}

#[derive(Default)]
struct State {
    shm: Option<wl_shm::WlShm>,
    sources: Option<Sources>,
    manager: Option<Manager>,
    list: Option<List>,
    globals: BTreeSet<u32>,
    initialized: bool,
    finished: bool,
    follow: bool,
    next: u32,
    entries: BTreeMap<u32, Entry>,
    dirty: bool,
}

struct Entry {
    handle: Handle,
    app: String,
    listed: bool,
    disabled: Option<&'static str>,
    capture: Option<Capture>,
}

impl Drop for Entry {
    fn drop(&mut self) {
        self.capture.take();
        self.handle.destroy();
    }
}

fn run(conn: Connection, owner: &Owner, token: &Weak<()>, follow: bool, first: u32) -> Result<()> {
    let mut queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    let mut state = State {
        follow,
        next: first,
        ..Default::default()
    };
    let _registry = conn.display().get_registry(&qh, ());
    conn.display().sync(&qh, false);
    let start = Instant::now();
    let mut page = 0;
    while token.strong_count() > 0 {
        queue.dispatch_pending(&mut state)?;
        ensure!(!state.finished, "compositor ended the toplevel list");
        if state.initialized {
            ensure!(
                state.list.is_some()
                    && state.manager.is_some()
                    && state.sources.is_some()
                    && state.shm.is_some(),
                "Wayland compositor lacks window-copy or SHM protocols"
            );
            let Some(wall) = owner.upgrade() else {
                break;
            };
            {
                let mut wall = wall.lock().unwrap();
                let Some(browser) = &mut wall.native else {
                    break;
                };
                if !token.ptr_eq(&Arc::downgrade(&browser.generation)) {
                    break;
                }
                if state.dirty
                    || browser.page != page
                    || !browser.removed.is_empty()
                    || (wall.windows.is_empty() && !state.entries.is_empty())
                {
                    page = state.reconcile(&mut wall, &qh);
                    state.dirty = false;
                }
            }
            for (_, entry) in state
                .entries
                .iter_mut()
                .filter(|(_, e)| e.capture.is_some())
            {
                let cap = entry.capture.as_mut().unwrap();
                if let Err(err) = cap.request(state.shm.as_ref().unwrap(), &qh) {
                    tracing::warn!(%err, "native office window buffer unavailable");
                    entry.stop("unsupported window buffer");
                }
            }
        } else {
            ensure!(
                start.elapsed() < Duration::from_secs(5),
                "Wayland discovery timed out"
            );
        }
        conn.flush()?;
        if let Some(guard) = queue.prepare_read() {
            let mut fd = libc::pollfd {
                fd: guard.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // A damaged window may be completely static. Never block shutdown on a new frame.
            let n = unsafe { libc::poll(&mut fd, 1, 15) };
            if n < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e.into());
            }
            if n > 0 {
                ensure!(fd.revents & libc::POLLIN != 0, "compositor disconnected");
                guard.read()?;
            }
        }
    }
    Ok(())
}

impl State {
    fn reconcile(&mut self, wall: &mut Wall, qh: &QueueHandle<Self>) -> usize {
        let browser = wall.native.as_mut().unwrap();
        for id in std::mem::take(&mut browser.removed) {
            self.entries.remove(&id);
        }
        browser
            .positions
            .retain(|id, _| self.entries.contains_key(id));
        browser.listed = self
            .entries
            .iter()
            .filter(|(_, e)| e.listed)
            .map(|(&id, e)| (id, (e.app.clone(), e.disabled)))
            .collect();
        browser.message = "active".into();
        browser.page = browser.page.min(browser.pages());
        wall.next_id = self.next;
        let mut ids = browser
            .listed
            .keys()
            .copied()
            .skip((browser.page - 1) * PAGE)
            .take(PAGE)
            .collect::<BTreeSet<_>>();
        wall.windows.retain(|id, _| ids.contains(id));
        for (&id, e) in &mut self.entries {
            if !ids.remove(&id) {
                e.capture.take();
                continue;
            }
            if let Some(window) = wall.windows.get_mut(&id) {
                window.label = e.app.clone();
                continue;
            }
            // A page can change twice before the next event-loop turn.
            // A control-side clear invalidates the old frame receiver too.
            e.capture.take();
            let (tx, capture) = watch::channel(Status::Picking);
            if let Some(reason) = e.disabled {
                tx.send_replace(Status::Closed(reason.into()));
            } else {
                let src = self
                    .sources
                    .as_ref()
                    .unwrap()
                    .create_source(&e.handle, qh, ());
                let session = self.manager.as_ref().unwrap().create_session(
                    &src,
                    manager::Options::empty(),
                    qh,
                    id,
                );
                src.destroy();
                e.capture = Some(Capture::new(id, session, tx));
            }
            wall.windows.insert(
                id,
                Window {
                    generation: Arc::new(()),
                    label: e.app.clone(),
                    position: browser.positions.get(&id).copied(),
                    capture,
                },
            );
        }
        browser.page
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        s: &mut Self,
        registry: &wl_registry::WlRegistry,
        ev: wl_registry::Event,
        _: &(),
        _: &Connection,
        q: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::GlobalRemove { name } = ev {
            if s.globals.contains(&name) {
                s.finished = true;
            }
            return;
        }
        if let wl_registry::Event::Global {
            name, interface, ..
        } = ev
        {
            match interface.as_str() {
                "wl_shm" => s.shm = Some(registry.bind(name, 1, q, ())),
                "ext_foreign_toplevel_list_v1" => s.list = Some(registry.bind(name, 1, q, ())),
                "ext_foreign_toplevel_image_capture_source_manager_v1" => {
                    s.sources = Some(registry.bind(name, 1, q, ()))
                }
                "ext_image_copy_capture_manager_v1" => {
                    s.manager = Some(registry.bind(name, 1, q, ()))
                }
                _ => return,
            }
            s.globals.insert(name);
        }
    }
}

impl Dispatch<wl_callback::WlCallback, bool> for State {
    fn event(
        s: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        second: &bool,
        conn: &Connection,
        q: &QueueHandle<Self>,
    ) {
        // First barrier covers registry globals, second the initial list emitted on bind.
        if *second {
            s.initialized = true;
        } else {
            conn.display().sync(q, true);
        }
    }
}

impl Dispatch<List, ()> for State {
    fn event(
        s: &mut Self,
        _: &List,
        ev: list::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match ev {
            list::Event::Toplevel { toplevel }
                if (!s.initialized || s.follow) && s.next < u32::MAX =>
            {
                s.entries.insert(
                    s.next,
                    Entry {
                        handle: toplevel,
                        app: String::new(),
                        listed: false,
                        disabled: None,
                        capture: None,
                    },
                );
                s.next += 1;
            }
            list::Event::Toplevel { toplevel } => toplevel.destroy(),
            list::Event::Finished => s.finished = true,
            _ => {}
        }
    }
    wayland_client::event_created_child!(State, List, [list::EVT_TOPLEVEL_OPCODE => (Handle, ())]);
}

impl Dispatch<Handle, ()> for State {
    fn event(
        s: &mut Self,
        handle: &Handle,
        ev: handle::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some((&id, e)) = s.entries.iter_mut().find(|(_, e)| &e.handle == handle) else {
            return;
        };
        match ev {
            handle::Event::Closed => {
                e.stop("closed");
                s.entries.remove(&id);
                s.dirty = true;
            }
            handle::Event::AppId { app_id } => {
                e.app = app_id
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(64)
                    .collect()
            }
            handle::Event::Done => {
                e.listed = true;
                s.dirty = true;
            }
            _ => {} // Do not store or log titles.
        }
    }
}

delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore wl_buffer::WlBuffer);
delegate_noop!(State: ignore Sources);
delegate_noop!(State: ignore Source);
delegate_noop!(State: ignore Manager);

#[derive(Default, Clone, Copy, PartialEq)]
struct Spec {
    width: u32,
    height: u32,
    format: Option<wl_shm::Format>,
}

impl Spec {
    fn size(&self) -> Result<usize> {
        ensure!(
            (1..=8192).contains(&self.width) && (1..=8192).contains(&self.height),
            "invalid extent"
        );
        let size = self.width as usize * self.height as usize * 4;
        ensure!(size <= 40 * 1024 * 1024, "exceeds 40 MiB per panel");
        Ok(size)
    }
}

struct Buffer {
    file: File,
    wl: wl_buffer::WlBuffer,
    spec: Spec,
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.wl.destroy();
    }
}

impl Buffer {
    fn allocate(spec: Spec, shm: &wl_shm::WlShm, q: &QueueHandle<State>) -> Result<Self> {
        let len = spec.size()?;
        let fmt = spec.format.context("no usable SHM format")?;
        let raw = unsafe {
            libc::memfd_create(
                c"pico-office".as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        };
        if raw < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // The descriptor was just created and has exactly this owner.
        let file = unsafe { File::from_raw_fd(raw) };
        file.set_len(len as u64)?;
        if unsafe {
            libc::fcntl(
                raw,
                libc::F_ADD_SEALS,
                libc::F_SEAL_SHRINK | libc::F_SEAL_GROW,
            )
        } < 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        let pool = shm.create_pool(file.as_fd(), len as i32, q, ());
        let wl = pool.create_buffer(
            0,
            spec.width as i32,
            spec.height as i32,
            spec.width as i32 * 4,
            fmt,
            q,
            (),
        );
        pool.destroy();
        Ok(Self { file, wl, spec })
    }

    // Read only completed rows. Never map a writable external buffer into a
    // long-lived Rust slice; the compositor can reuse it after the next capture.
    fn texture(&self) -> Result<Image> {
        let (w, h) = (self.spec.width as usize, self.spec.height as usize);
        let (dw, dh) = if w * HEIGHT >= h * WIDTH {
            (WIDTH, (WIDTH * h / w).max(1))
        } else {
            ((HEIGHT * w / h).max(1), HEIGHT)
        };
        let swap = matches!(
            self.spec.format,
            Some(wl_shm::Format::Xrgb8888 | wl_shm::Format::Argb8888)
        );
        let x0 = (WIDTH - dw) / 2;
        let y0 = (HEIGHT - dh) / 2;
        let mut pixels = vec![0; WIDTH * HEIGHT * 4];
        let mut row = vec![0; w * 4];
        let mut last = None;
        for y in 0..dh {
            let sy = y * h / dh;
            if last != Some(sy) {
                self.file.read_exact_at(&mut row, (sy * w * 4) as u64)?;
                last = Some(sy);
            }
            let start = ((y0 + y) * WIDTH + x0) * 4;
            for (x, dst) in pixels[start..start + dw * 4]
                .chunks_exact_mut(4)
                .enumerate()
            {
                let src = (x * w / dw) * 4;
                let [a, b, c, _] =
                    u32::from_ne_bytes(row[src..src + 4].try_into().unwrap()).to_le_bytes();
                dst.copy_from_slice(&if swap { [c, b, a, 255] } else { [a, b, c, 255] });
            }
        }
        Ok(Arc::new(pixels))
    }
}

struct Capture {
    id: u32,
    session: Session,
    tx: watch::Sender<Status>,
    next: Spec,
    spec: Option<Spec>,
    buffer: Option<Buffer>,
    frame: Option<Frame>,
    next_at: Instant,
    normal: bool,
}

impl Entry {
    fn stop(&mut self, why: &'static str) {
        self.disabled = Some(why);
        if let Some(cap) = self.capture.take() {
            cap.tx.send_replace(Status::Closed(why.into()));
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Some(frame) = self.frame.take() {
            frame.destroy();
        }
        self.session.destroy();
    }
}

impl Capture {
    fn new(id: u32, session: Session, tx: watch::Sender<Status>) -> Self {
        Self {
            id,
            session,
            tx,
            next: Spec::default(),
            spec: None,
            buffer: None,
            frame: None,
            next_at: Instant::now(),
            normal: false,
        }
    }

    fn request(&mut self, shm: &wl_shm::WlShm, q: &QueueHandle<State>) -> Result<()> {
        let Some(spec) = self.spec else {
            return Ok(());
        };
        if self.frame.is_some() || self.tx.is_closed() || Instant::now() < self.next_at {
            return Ok(());
        }
        if self.buffer.as_ref().is_none_or(|b| b.spec != spec) {
            self.buffer = Some(Buffer::allocate(spec, shm, q)?);
        }
        let frame = self.session.create_frame(q, self.id);
        frame.attach_buffer(&self.buffer.as_ref().unwrap().wl);
        frame.damage_buffer(0, 0, spec.width as i32, spec.height as i32);
        self.normal = false;
        frame.capture();
        self.frame = Some(frame);
        self.next_at = Instant::now() + INTERVAL;
        Ok(())
    }
}

impl Dispatch<Session, u32> for State {
    fn event(
        s: &mut Self,
        obj: &Session,
        ev: session::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(e) = s.entries.get_mut(id) else {
            return;
        };
        let Some(cap) = e.capture.as_mut().filter(|cap| &cap.session == obj) else {
            return;
        };
        match ev {
            session::Event::Stopped => e.stop("stopped"),
            session::Event::BufferSize { width, height } => {
                cap.next.width = width;
                cap.next.height = height;
            }
            session::Event::ShmFormat {
                format: WEnum::Value(fmt),
            } if matches!(
                fmt,
                wl_shm::Format::Argb8888
                    | wl_shm::Format::Xrgb8888
                    | wl_shm::Format::Abgr8888
                    | wl_shm::Format::Xbgr8888
            ) =>
            {
                cap.next.format = Some(fmt)
            }
            session::Event::Done => {
                let spec = std::mem::take(&mut cap.next);
                if cap.spec != Some(spec) {
                    cap.tx.send_replace(Status::Picking);
                    cap.spec = Some(spec);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<Frame, u32> for State {
    fn event(
        s: &mut Self,
        obj: &Frame,
        ev: frame::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(e) = s.entries.get_mut(id) else {
            return;
        };
        let Some(cap) = e
            .capture
            .as_mut()
            .filter(|cap| cap.frame.as_ref() == Some(obj))
        else {
            return;
        };
        match ev {
            frame::Event::Transform { transform } => {
                cap.normal = transform == WEnum::Value(wl_output::Transform::Normal)
            }
            frame::Event::Ready => {
                cap.frame.take().unwrap().destroy();
                let buffer = cap.buffer.as_ref().unwrap();
                if cap.spec != Some(buffer.spec) {
                    return;
                }
                if !cap.normal {
                    e.stop("unsupported transform");
                    return;
                }
                match buffer.texture() {
                    Ok(image) => {
                        cap.tx.send_replace(Status::Streaming(image));
                    }
                    Err(_) => e.stop("read failed"),
                }
            }
            frame::Event::Failed {
                reason: WEnum::Value(frame::FailureReason::BufferConstraints),
            } => {
                cap.frame.take().unwrap().destroy();
                let previous = cap.buffer.take().map(|b| b.spec);
                // Wait for fresh constraints, never retry a denied/stopped session.
                if cap.spec == previous {
                    cap.spec = None;
                }
                cap.tx.send_replace(Status::Picking);
            }
            frame::Event::Failed { .. } => e.stop("capture refused"),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests;
