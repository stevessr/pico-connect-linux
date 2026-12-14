//! Real Wayland wire objects, SCM_RIGHTS transfer and SHM pixels over a
//! socket pair. This fixture advertises no outputs and no desktop portal.
use super::{Browser, PAGE, Spec};
use crate::vr::{
    home::Home,
    office::{Command, Wall},
    session::VrTrackingState,
};
use std::{
    collections::BTreeMap,
    fs::File,
    os::unix::{fs::FileExt, net::UnixStream},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use wayland_client::Connection;
use wayland_protocols::ext::{
    foreign_toplevel_list::v1::server::{
        ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1 as Handle,
        ext_foreign_toplevel_list_v1::ExtForeignToplevelListV1 as List,
    },
    image_capture_source::v1::server::{
        ext_foreign_toplevel_image_capture_source_manager_v1::{
            self as sources, ExtForeignToplevelImageCaptureSourceManagerV1 as Sources,
        },
        ext_image_capture_source_v1::ExtImageCaptureSourceV1 as Source,
    },
    image_copy_capture::v1::server::{
        ext_image_copy_capture_frame_v1::{self as frame, ExtImageCopyCaptureFrameV1 as Frame},
        ext_image_copy_capture_manager_v1::{
            self as manager, ExtImageCopyCaptureManagerV1 as Manager,
        },
        ext_image_copy_capture_session_v1::{
            self as session, ExtImageCopyCaptureSessionV1 as Session,
        },
    },
};
use wayland_server::{
    Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, New, Resource,
    protocol::{
        wl_buffer::WlBuffer,
        wl_output::Transform,
        wl_shm::{self, WlShm},
        wl_shm_pool::{self, WlShmPool},
    },
};

#[derive(Default)]
struct Server {
    list: Option<List>,
    handles: Vec<Handle>,
    sessions: BTreeMap<u32, Session>,
    opened: Vec<u32>,
    initial: usize,
}

impl Server {
    fn announce(&mut self, c: &Client, dh: &DisplayHandle) {
        let id = self.handles.len() as u32 + 1;
        let handle = c.create_resource::<Handle, _, Self>(dh, 1, id).unwrap();
        self.list.as_ref().unwrap().toplevel(&handle);
        handle.identifier(format!("window-{id}"));
        handle.app_id(format!("app-{id}"));
        handle.done();
        self.handles.push(handle);
    }
}

macro_rules! simple {
    ($ty:ty, $data:ty) => {
        impl Dispatch<$ty, $data> for Server {
            fn request(
                _: &mut Self,
                _: &Client,
                _: &$ty,
                _: <$ty as Resource>::Request,
                _: &$data,
                _: &DisplayHandle,
                _: &mut DataInit<Self>,
            ) {
            }
        }
    };
}
simple!(List, ());
simple!(Handle, u32);
simple!(Source, u32);
simple!(WlBuffer, Arc<File>);

macro_rules! global {
    ($ty:ty) => {
        impl GlobalDispatch<$ty, ()> for Server {
            fn bind(
                _: &mut Self,
                _: &DisplayHandle,
                _: &Client,
                obj: New<$ty>,
                _: &(),
                init: &mut DataInit<Self>,
            ) {
                init.init(obj, ());
            }
        }
    };
}
global!(WlShm);
global!(Sources);
global!(Manager);

impl GlobalDispatch<List, ()> for Server {
    fn bind(
        s: &mut Self,
        dh: &DisplayHandle,
        c: &Client,
        obj: New<List>,
        _: &(),
        init: &mut DataInit<Self>,
    ) {
        s.list = Some(init.init(obj, ()));
        for _ in 0..s.initial {
            s.announce(c, dh);
        }
    }
}

impl Dispatch<WlShm, ()> for Server {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &WlShm,
        req: wl_shm::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<Self>,
    ) {
        if let wl_shm::Request::CreatePool { id, fd, .. } = req {
            init.init(id, Arc::new(File::from(fd)));
        }
    }
}

impl Dispatch<WlShmPool, Arc<File>> for Server {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &WlShmPool,
        req: wl_shm_pool::Request,
        fd: &Arc<File>,
        _: &DisplayHandle,
        init: &mut DataInit<Self>,
    ) {
        if let wl_shm_pool::Request::CreateBuffer {
            id,
            width,
            height,
            stride,
            ..
        } = req
        {
            assert_eq!((width, height, stride), (8, 5, 32));
            init.init(id, fd.clone());
        }
    }
}

impl Dispatch<Sources, ()> for Server {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &Sources,
        req: sources::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<Self>,
    ) {
        if let sources::Request::CreateSource {
            source,
            toplevel_handle,
        } = req
        {
            init.init(source, *toplevel_handle.data::<u32>().unwrap());
        }
    }
}

impl Dispatch<Manager, ()> for Server {
    fn request(
        s: &mut Self,
        _: &Client,
        _: &Manager,
        req: manager::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<Self>,
    ) {
        if let manager::Request::CreateSession {
            session, source, ..
        } = req
        {
            let id = *source.data::<u32>().unwrap();
            let obj = init.init(session, id);
            s.opened.push(id);
            if id == 2 {
                obj.stopped();
            } else {
                obj.buffer_size(8, 5);
                obj.shm_format(wl_shm::Format::Xrgb8888);
                obj.done();
            }
            s.sessions.insert(id, obj);
        }
    }
}

struct Target(u32, Mutex<Option<WlBuffer>>);
impl Dispatch<Session, u32> for Server {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &Session,
        req: session::Request,
        id: &u32,
        _: &DisplayHandle,
        init: &mut DataInit<Self>,
    ) {
        if let session::Request::CreateFrame { frame } = req {
            init.init(frame, Target(*id, Mutex::new(None)));
        }
    }
}

impl Dispatch<Frame, Target> for Server {
    fn request(
        _: &mut Self,
        _: &Client,
        obj: &Frame,
        req: frame::Request,
        data: &Target,
        _: &DisplayHandle,
        _: &mut DataInit<Self>,
    ) {
        match req {
            frame::Request::AttachBuffer { buffer } => {
                *data.1.lock().unwrap() = Some(buffer);
            }
            frame::Request::Capture => {
                let buffer = data.1.lock().unwrap().take().unwrap();
                let fd = buffer.data::<Arc<File>>().unwrap();
                // #3 simulates privacy redaction, never re-render underlying content.
                let color: u32 = if data.0 == 3 { 0 } else { 0x00f31830 };
                fd.write_all_at(&color.to_ne_bytes().repeat(40), 0).unwrap();
                obj.transform(Transform::Normal);
                obj.damage(0, 0, 8, 5);
                obj.presentation_time(0, 1, 0);
                obj.ready();
            }
            _ => {}
        }
    }
}

struct Rig {
    server: Server,
    display: Display<Server>,
    client: Client,
    wall: Arc<Mutex<Wall>>,
}

impl Rig {
    fn new(follow: bool, count: usize, sources: bool) -> Self {
        let display = Display::new().unwrap();
        let mut dh = display.handle();
        dh.create_global::<Server, List, _>(1, ());
        dh.create_global::<Server, Manager, _>(1, ());
        if sources {
            dh.create_global::<Server, Sources, _>(1, ());
        }
        dh.create_global::<Server, WlShm, _>(1, ());
        let (host, viewer) = UnixStream::pair().unwrap();
        let client = dh.insert_client(host, Arc::new(())).unwrap();
        let wall = Arc::new(Mutex::new(Wall::default()));
        let mut guard = wall.lock().unwrap();
        guard.native = Some(
            Browser::launch(Arc::downgrade(&wall), follow, 1, move || {
                Connection::from_socket(viewer)
            })
            .unwrap(),
        );
        drop(guard);
        Self {
            server: Server {
                initial: count,
                ..Default::default()
            },
            display,
            client,
            wall,
        }
    }
    fn pump(&mut self, done: impl Fn(&Server, &Wall) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            self.display.dispatch_clients(&mut self.server).unwrap();
            self.display.flush_clients().unwrap();
            let guard = self.wall.lock().unwrap();
            if done(&self.server, &guard) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out: {:?} {:?}",
                self.server.opened,
                guard.native.as_ref().map(Browser::description)
            );
            drop(guard);
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    fn command(&self, c: Command) {
        self.wall.lock().unwrap().command(c).unwrap();
    }
    fn open(&mut self) {
        self.server.announce(&self.client, &self.display.handle());
    }
}

#[test]
fn native_home_wayland_granted_pixels_reach_both_eyes_and_revoke() {
    let mut rig = Rig::new(false, 3, true);
    rig.pump(|_, w| w.snapshot().len() == 2);
    let panels = rig.wall.lock().unwrap().snapshot();
    assert_eq!(&panels[0].pixels[..4], &[243, 24, 48, 255]);
    assert_eq!(&panels[1].pixels[..4], &[0, 0, 0, 255]);
    let mut tracking = VrTrackingState::default();
    tracking.hmd.active = true;
    tracking.hmd.timestamp_ns = 99;
    let pair = Home::default()
        .render(201, 173, &tracking, &panels)
        .unwrap();
    for eye in pair {
        assert!(eye.chunks_exact(4).any(|p| p == [243, 24, 48, 255]));
        assert!(eye.chunks_exact(4).any(|p| p == [0, 0, 0, 255]));
    }
    rig.open();
    rig.server.sessions[&1].stopped();
    rig.server.handles[2].closed();
    rig.pump(|_, w| w.snapshot().is_empty() && w.windows.len() == 2);
    assert_eq!(rig.server.opened, vec![1, 2, 3]);
    rig.command(Command::Clear);
    rig.pump(|s, w| w.native.is_none() && s.sessions.values().all(|v| !v.is_alive()));
}

#[test]
fn native_home_wayland_page_follow_and_clear() {
    let mut rig = Rig::new(true, PAGE, true);
    rig.pump(|s, w| s.opened.len() == PAGE && w.snapshot().len() == PAGE - 1);
    let (_, first_page) = rig.wall.lock().unwrap().render_inputs();
    rig.open();
    rig.pump(|_, w| w.native.as_ref().unwrap().pages() == 2);
    assert_eq!(rig.server.opened.len(), PAGE);
    rig.command(Command::Page { number: 2 });
    rig.pump(|s, w| s.opened.last() == Some(&7) && w.snapshot().len() == 1);
    rig.command(Command::Remove { id: 7 });
    rig.pump(|s, w| {
        w.native.as_ref().unwrap().page == 1
            && !s.sessions[&7].is_alive()
            && w.snapshot().len() == PAGE - 1
    });
    // Same IDs after switching back, different capture lifetimes.
    assert!(
        !rig.wall
            .lock()
            .unwrap()
            .admit(&first_page, || panic!("old page submitted"))
    );
    assert_eq!(rig.server.opened.iter().filter(|&&id| id == 2).count(), 1);
    rig.command(Command::Clear);
    rig.pump(|s, w| w.windows.is_empty() && s.sessions.values().all(|v| !v.is_alive()));
}

#[test]
fn native_home_wayland_missing_protocol_fails_closed() {
    let mut rig = Rig::new(false, 1, false);
    rig.pump(|_, w| w.native.as_ref().unwrap().message.contains("unavailable"));
    assert!(rig.server.opened.is_empty());
    assert!(
        Spec {
            width: 8192,
            height: 8192,
            format: None
        }
        .size()
        .is_err()
    );
}

#[test]
fn native_home_wayland_off_page_revoke_and_place_without_reopening() {
    let mut rig = Rig::new(false, PAGE + 1, true);
    rig.pump(|s, w| s.opened.len() == PAGE && w.snapshot().len() == PAGE - 1);
    rig.command(Command::Page { number: 2 });
    rig.pump(|s, w| !s.sessions[&1].is_alive() && w.snapshot().len() == 1);
    rig.command(Command::Place {
        id: 4,
        x: -0.6,
        y: 0.2,
        distance: 1.7,
        width: 1.0,
    });
    rig.command(Command::Remove { id: 1 });
    assert!(
        rig.wall
            .lock()
            .unwrap()
            .command(Command::Remove { id: 1 })
            .is_err()
    );
    rig.pump(|_, w| w.native.as_ref().unwrap().page == 1 && w.snapshot().len() == PAGE - 1);
    let guard = rig.wall.lock().unwrap();
    assert_eq!(guard.windows[&4].position.unwrap().distance, 1.7);
    assert!(guard.windows[&7].position.is_none());
    assert!(!guard.windows.contains_key(&1));
    assert_eq!(rig.server.opened.iter().filter(|&&id| id == 1).count(), 1);
}

#[test]
fn native_home_wayland_inspect_depth_reset_without_capture() {
    let mut rig = Rig::new(false, PAGE + 2, true);
    rig.pump(|s, w| s.opened.len() == PAGE && w.snapshot().len() == PAGE - 1);
    {
        let mut w = rig.wall.lock().unwrap();
        let inspect = |w: &mut Wall| {
            let reply = w.command(Command::Inspect { page: Some(2) }).unwrap();
            serde_json::from_str::<serde_json::Value>(reply.strip_prefix("OK ").unwrap()).unwrap()
        };
        let first = inspect(&mut w);
        assert_eq!(first["active_page"], 1);
        assert_eq!(first["panels"][0]["label"], "app-7");
        assert_eq!(first["panels"][0]["state"], "off-page");
        assert_eq!(first["panels"][1]["id"], 8);
        assert!(w.command(Command::Inspect { page: Some(0) }).is_err());
        assert!(w.command(Command::Inspect { page: Some(3) }).is_err());
        assert!(w.command(Command::Depth { id: 7, metres: 3.5 }).is_err());
        assert!(w.command(Command::Reset { id: 99 }).is_err());
        w.command(Command::Depth {
            id: 7,
            metres: 1.25,
        })
        .unwrap();
        let changed = inspect(&mut w);
        assert_eq!(changed["panels"][0]["manual"], true);
        assert_eq!(changed["panels"][0]["metres"]["distance"], 1.25);
        for name in ["x", "y", "width"] {
            assert_eq!(
                changed["panels"][0]["metres"][name],
                first["panels"][0]["metres"][name]
            );
        }
        assert_eq!(changed["panels"][1], first["panels"][1]);
        w.command(Command::Reset { id: 7 }).unwrap();
        assert_eq!(inspect(&mut w), first);
        w.command(Command::Depth {
            id: 8,
            metres: 2.25,
        })
        .unwrap();
    }
    assert_eq!(rig.server.opened.len(), PAGE);
    rig.command(Command::Page { number: 2 });
    rig.pump(|_, w| w.snapshot().len() == 2 && w.windows.contains_key(&8));
    assert_eq!(
        rig.wall.lock().unwrap().windows[&8]
            .position
            .unwrap()
            .distance,
        2.25
    );
}
