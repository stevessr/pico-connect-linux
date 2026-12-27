use std::fs::{self, File, Metadata};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::sync::{Mutex, MutexGuard};

use crate::proto::ps_rpc::pico_connect::{DisplayInfo, DisplayType, Resolution};

#[derive(Clone, Debug)]
pub(super) struct HeadlessOutput {
    registry: Arc<OutputRegistry>,
    id: u64,
    name: String,
}

/// A lease and recovery directory for one live Wayfire compositor.
#[derive(Debug)]
pub(super) struct OutputRegistry {
    socket: IpcSocket,
    directory: PathBuf,
    layout: Mutex<()>,
    _lease: File,
}

#[derive(Debug)]
struct IpcSocket {
    path: PathBuf,
    identity: (u64, u64, i64, i64),
}

impl IpcSocket {
    fn read(path: PathBuf) -> Result<Self> {
        let metadata = fs::metadata(&path).context("reading Wayfire IPC socket")?;
        ensure!(
            metadata.file_type().is_socket(),
            "Wayfire IPC socket is unavailable"
        );
        Ok(Self {
            identity: Self::identity(&metadata),
            path,
        })
    }

    fn identity(metadata: &Metadata) -> (u64, u64, i64, i64) {
        (
            metadata.dev(),
            metadata.ino(),
            metadata.mtime(),
            metadata.mtime_nsec(),
        )
    }

    fn ensure_current(&self) -> Result<()> {
        let metadata = fs::metadata(&self.path).context("reading Wayfire IPC socket")?;
        ensure!(
            metadata.file_type().is_socket() && Self::identity(&metadata) == self.identity,
            "Wayfire IPC socket has changed"
        );
        Ok(())
    }
}

#[derive(Deserialize)]
struct Output {
    id: u64,
    name: String,
    geometry: Geometry,
}

#[derive(Deserialize)]
struct Geometry {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

pub(super) fn is_wayfire() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|desktop| {
        desktop
            .split(':')
            .any(|part| part.eq_ignore_ascii_case("wayfire"))
    }) && ipc_socket().is_ok()
}

pub(super) const CHOOSER_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) async fn apply_layout(displays: &[DisplayInfo]) -> Result<String> {
    let mut command = Command::new("wlr-randr");
    let mut count = 0;
    for display in displays.iter().filter(|display| display.connected) {
        let name = &display.display_name;
        let x = f64::from(display.origin_x).round();
        let y = f64::from(display.origin_y).round();
        let valid_range = f64::from(i32::MIN)..=f64::from(i32::MAX);
        ensure!(
            valid_range.contains(&x) && valid_range.contains(&y),
            "invalid Wayfire output position for {name}"
        );
        let position = format!("{},{}", x as i32, y as i32);
        command.args(["--output", name, "--pos", &position]);
        count += 1;
    }
    if count == 0 {
        return Ok(crate::i18n::tr(
            "No connected Wayfire displays to apply layout",
            "没有可用于应用布局的已连接 Wayfire 显示器",
        ).into());
    }
    // One output-management transaction keeps the two screen positions in sync.
    let output = tokio::time::timeout(Duration::from_secs(3), command.kill_on_drop(true).output())
        .await
        .context("timed out applying Wayfire layout with wlr-randr")?
        .context("running wlr-randr for Wayfire")?;
    ensure!(
        output.status.success(),
        "wlr-randr failed to apply Wayfire layout: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(crate::tr_fmt!(
        "Synced {count} display(s) via Wayfire",
        "已通过 Wayfire 同步 {count} 台显示器"
    ))
}

async fn matches_selected_output(
    socket: &IpcSocket,
    name: &str,
    portal_position: Option<(i32, i32)>,
) -> Result<bool> {
    let Some(position) = portal_position else {
        return Ok(false);
    };
    let outputs = output_layout(socket).await?;
    let mut matching = outputs.iter().filter(|output| {
        (
            output.geometry.x.round() as i32,
            output.geometry.y.round() as i32,
        ) == position
    });
    // Some portals only identify the selected output by logical position. Reject mirrored
    // outputs or failed layout updates that leave the position ambiguous.
    Ok(matching.next().is_some_and(|output| output.name == name) && matching.next().is_none())
}

fn ipc_socket() -> Result<IpcSocket> {
    let socket = if let Some(socket) = std::env::var_os("WAYFIRE_SOCKET") {
        PathBuf::from(socket)
    } else {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is unset")?;
        let display = std::env::var_os("WAYLAND_DISPLAY").context("WAYLAND_DISPLAY is unset")?;
        let display = Path::new(&display)
            .file_name()
            .context("invalid WAYLAND_DISPLAY")?;
        PathBuf::from(runtime).join(format!("wayfire-{}-.socket", display.to_string_lossy()))
    };
    IpcSocket::read(socket)
}

impl OutputRegistry {
    pub(super) async fn open() -> Result<Arc<Self>> {
        let socket = ipc_socket()?;
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is unset")?;
        Self::open_at(socket, Path::new(&runtime)).await
    }

    async fn open_at(socket: IpcSocket, runtime: &Path) -> Result<Arc<Self>> {
        static REGISTRIES: Mutex<Vec<Weak<OutputRegistry>>> = Mutex::const_new(Vec::new());
        let mut registries = REGISTRIES.lock().await;
        registries.retain(|entry| entry.strong_count() > 0);
        if let Some(registry) = registries
            .iter()
            .filter_map(Weak::upgrade)
            .find(|registry| {
                registry.socket.identity == socket.identity
                    && registry.socket.ensure_current().is_ok()
            })
        {
            return Ok(registry);
        }
        // Scope recycled Wayfire output IDs to the compositor that created them.
        let (device, inode, mtime, mtime_nsec) = socket.identity;
        let directory = runtime
            .join("pico-connect-linux")
            .join(format!("wayfire-{device}-{inode}-{mtime}-{mtime_nsec}"));
        fs::create_dir_all(&directory).context("creating Wayfire virtual output registry")?;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
        let lease = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(directory.join("lock"))?;
        lease
            .try_lock()
            .context("another PICO Connect instance owns the Wayfire outputs")?;
        let registry = Arc::new(Self {
            socket,
            directory,
            layout: Mutex::new(()),
            _lease: lease,
        });
        registry.clean_up().await?;
        registries.push(Arc::downgrade(&registry));
        Ok(registry)
    }

    pub(super) async fn lock_layout(&self) -> MutexGuard<'_, ()> {
        self.layout.lock().await
    }

    pub(super) fn was_replaced(&self) -> bool {
        IpcSocket::read(self.socket.path.clone())
            .is_ok_and(|socket| socket.identity != self.socket.identity)
    }

    fn marker(&self, id: u64) -> PathBuf {
        self.directory.join(format!("{id}.output"))
    }

    pub(super) fn recorded_outputs(&self) -> Result<Vec<(u64, String)>> {
        self.socket.ensure_current()?;
        let mut stale = Vec::new();
        for entry in fs::read_dir(&self.directory)? {
            let path = entry?.path();
            if let Some(id) = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_suffix(".output"))
                .and_then(|id| id.parse::<u64>().ok())
            {
                stale.push((id, fs::read_to_string(&path)?));
            }
        }
        Ok(stale)
    }

    async fn clean_up(&self) -> Result<()> {
        let stale = self.recorded_outputs()?;
        if stale.is_empty() {
            return Ok(());
        }
        let current = output_layout(&self.socket).await?;
        for (id, name) in stale {
            if let Err(error) = self.destroy(id, &name, &current).await {
                tracing::warn!(%name, %error, "could not clean up a stale Wayfire virtual output");
            }
        }
        if let Ok(new_layout) = output_layout(&self.socket).await {
            let changes = layout_changes(&current, &new_layout);
            if let Err(error) = apply_layout(&changes).await {
                tracing::warn!(%error, "could not restore Wayfire output positions after cleanup");
            }
        }
        Ok(())
    }

    async fn destroy(&self, id: u64, name: &str, outputs: &[Output]) -> Result<()> {
        if outputs
            .iter()
            .any(|output| output.id == id && output.name == name)
        {
            let result = call(
                &self.socket,
                "wayfire/destroy-headless-output",
                json!({"output-id": id}),
            )
            .await;
            if let Err(error) = result
                && output_layout(&self.socket)
                    .await?
                    .iter()
                    .any(|output| output.id == id && output.name == name)
            {
                return Err(error);
            }
        }
        match fs::remove_file(self.marker(id)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

/// Original output positions, captured while holding the registry's layout lock.
pub(super) struct PortalLayout {
    outputs: Vec<Output>,
}

impl PortalLayout {
    pub(super) async fn capture(registry: &OutputRegistry) -> Result<Self> {
        Ok(Self {
            outputs: output_layout(&registry.socket).await?,
        })
    }

    pub(super) async fn identify_portal_output(
        &self,
        registry: &Arc<OutputRegistry>,
        name: &str,
    ) -> Result<Option<HeadlessOutput>> {
        let current = output_layout(&registry.socket).await?;
        Ok(current
            .into_iter()
            .find(|output| {
                output.name == name && !self.outputs.iter().any(|old| old.id == output.id)
            })
            .map(|output| HeadlessOutput {
                registry: registry.clone(),
                id: output.id,
                name: output.name,
            }))
    }

    pub(super) async fn place_portal_output(
        &self,
        output: &HeadlessOutput,
        display: &mut DisplayInfo,
    ) -> Result<()> {
        let current = output_layout(&output.registry.socket).await?;
        let found = current
            .iter()
            .find(|found| found.id == output.id && found.name == output.name)
            .context("Wayfire portal output disappeared before placement")?;
        place_output(display, found, &self.outputs, &current).await
    }

    pub(super) async fn restore(&self, registry: &OutputRegistry) -> Result<()> {
        let outputs = output_layout(&registry.socket).await?;
        apply_layout(&layout_changes(&self.outputs, &outputs)).await?;
        Ok(())
    }
}

impl HeadlessOutput {
    pub(super) async fn create(
        registry: Arc<OutputRegistry>,
        display_id: String,
        width: u32,
        height: u32,
    ) -> Result<(Self, DisplayInfo)> {
        let _layout = registry.layout.lock().await;
        let socket = &registry.socket;
        let previous_layout = output_layout(socket).await;
        let response = call(
            socket,
            "wayfire/create-headless-output",
            json!({"width": width, "height": height}),
        )
        .await?;
        let output: Output =
            serde_json::from_value(response["output"].clone()).context("invalid Wayfire output")?;
        let handle = Self {
            registry: registry.clone(),
            id: output.id,
            name: output.name.clone(),
        };
        if let Err(error) = handle.record() {
            if let Err(close_error) = handle.close_locked().await {
                tracing::warn!(%close_error, "could not undo untracked Wayfire output creation");
            }
            return Err(error);
        }
        let resolution = Resolution {
            width: output.geometry.width,
            height: output.geometry.height,
            scale: 1.0,
        };
        let mut info = DisplayInfo {
            display_id,
            display_type: DisplayType::KDisplayTypePicoVirtual as i32,
            display_name: output.name,
            // Wayfire's headless-output IPC only accepts size and uses a 60 Hz mode.
            refresh_rate_khz: 60_000,
            connected: true,
            capturable: Some(true),
            origin_x: output.geometry.x,
            origin_y: output.geometry.y,
            current_resolution: Some(resolution.clone()),
            resolution_list: vec![resolution],
            ..Default::default()
        };
        match previous_layout {
            Ok(outputs) => {
                if let Err(e) = handle.restore_and_place(&mut info, &outputs).await {
                    tracing::warn!("could not set initial Wayfire virtual display position: {e:#}");
                }
            }
            Err(e) => tracing::warn!("could not read the previous Wayfire output layout: {e:#}"),
        }
        Ok((handle, info))
    }

    pub(super) fn ensure_current(&self) -> Result<()> {
        self.registry.socket.ensure_current()
    }

    pub(super) fn name(&self) -> &str {
        &self.name
    }

    pub(super) fn registry(&self) -> &Arc<OutputRegistry> {
        &self.registry
    }

    pub(super) fn record(&self) -> Result<()> {
        fs::write(self.registry.marker(self.id), &self.name)
            .context("recording Wayfire virtual output")
    }

    pub(super) async fn matches_selected(&self, position: Option<(i32, i32)>) -> Result<bool> {
        matches_selected_output(&self.registry.socket, &self.name, position).await
    }

    async fn restore_and_place(
        &self,
        display: &mut DisplayInfo,
        previous: &[Output],
    ) -> Result<()> {
        let current = output_layout(&self.registry.socket).await?;
        let new_output = current
            .iter()
            .find(|output| output.id == self.id)
            .context("new Wayfire virtual output is missing from the layout")?;

        place_output(display, new_output, previous, &current).await
    }

    /// Remove an output known to belong to this session. The caller holds the layout lock.
    pub(super) async fn remove_portal_output(&self, wait: bool) -> Result<()> {
        let socket = &self.registry.socket;
        let current = if wait {
            match tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let outputs = output_layout(socket).await?;
                    if !outputs
                        .iter()
                        .any(|o| o.id == self.id && o.name == self.name)
                    {
                        return Ok::<_, anyhow::Error>(outputs);
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            {
                Ok(result) => result?,
                Err(_) => output_layout(socket).await?,
            }
        } else {
            output_layout(socket).await?
        };
        self.registry.destroy(self.id, &self.name, &current).await
    }

    pub(super) async fn close(&self) -> Result<()> {
        let _layout = self.registry.layout.lock().await;
        self.close_locked().await
    }

    async fn close_locked(&self) -> Result<()> {
        let socket = &self.registry.socket;
        let previous = output_layout(socket).await?;
        self.registry
            .destroy(self.id, &self.name, &previous)
            .await?;
        if let Ok(current) = output_layout(socket).await {
            let changes = layout_changes(&previous, &current);
            if let Err(error) = apply_layout(&changes).await {
                tracing::warn!(%error, "could not restore the Wayfire output layout");
            }
        }
        Ok(())
    }
}

async fn place_output(
    display: &mut DisplayInfo,
    new_output: &Output,
    previous: &[Output],
    current: &[Output],
) -> Result<()> {
    // Creating a headless output can reset existing positions. Restore those positions in
    // the same transaction that moves the new output into the first free slot.
    let mut changes = layout_changes(previous, current);
    // Preserve a non-overlapping compositor placement. If restoring the old
    // positions would cover the new output, extend the desktop to the right.
    let rect = &new_output.geometry;
    let (x, y) = placement(previous, rect);
    if (x, y) != (rect.x, rect.y) {
        changes.push(DisplayInfo {
            origin_x: x,
            origin_y: y,
            ..display.clone()
        });
    }
    if !changes.is_empty() {
        apply_layout(&changes).await?;
    }
    display.origin_x = x;
    display.origin_y = y;
    Ok(())
}

async fn output_layout(socket: &IpcSocket) -> Result<Vec<Output>> {
    serde_json::from_value(call(socket, "window-rules/list-outputs", json!({})).await?)
        .context("invalid Wayfire output layout")
}

fn layout_changes(previous: &[Output], current: &[Output]) -> Vec<DisplayInfo> {
    previous
        .iter()
        .filter_map(|old| {
            let new = current
                .iter()
                .find(|output| output.id == old.id && output.name == old.name)?;
            let pos = &old.geometry;
            (pos.x != new.geometry.x || pos.y != new.geometry.y).then(|| DisplayInfo {
                display_name: old.name.clone(),
                origin_x: pos.x,
                origin_y: pos.y,
                connected: true,
                ..Default::default()
            })
        })
        .collect()
}

async fn call(socket: &IpcSocket, method: &str, data: Value) -> Result<Value> {
    tokio::time::timeout(Duration::from_secs(2), async {
        let mut stream = UnixStream::connect(&socket.path)
            .await
            .context("connecting to Wayfire IPC (enable the ipc and ipc-rules plugins)")?;
        // Validate after connect so a socket replaced between lookup and connect receives no request.
        socket.ensure_current()?;
        let request = serde_json::to_vec(&json!({"method": method, "data": data}))?;
        stream.write_u32_le(request.len() as u32).await?;
        stream.write_all(&request).await?;
        let len = stream.read_u32_le().await? as usize;
        ensure!(len <= 1024 * 1024, "oversized Wayfire IPC response");
        let mut reply = vec![0; len];
        stream.read_exact(&mut reply).await?;
        let reply: Value = serde_json::from_slice(&reply)?;
        ensure!(
            reply["result"] == "ok" || (method == "window-rules/list-outputs" && reply.is_array()),
            "Wayfire {method} failed: {}",
            reply["error"]
        );
        Ok(reply)
    })
    .await
    .context("Wayfire IPC request timed out")?
}

fn placement(previous: &[Output], rect: &Geometry) -> (f32, f32) {
    let overlaps = previous.iter().any(|output| {
        let old = &output.geometry;
        rect.x < old.x + old.width
            && rect.x + rect.width > old.x
            && rect.y < old.y + old.height
            && rect.y + rect.height > old.y
    });
    let x = if overlaps {
        previous
            .iter()
            .map(|o| o.geometry.x + o.geometry.width)
            .fold(rect.x, f32::max)
    } else {
        rect.x
    };
    (x, rect.y)
}

#[cfg(test)]
pub(super) fn test_output(name: &str) -> HeadlessOutput {
    let missing = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    HeadlessOutput {
        registry: Arc::new(OutputRegistry {
            socket: IpcSocket {
                path: missing.clone(),
                identity: (0, 0, 0, 0),
            },
            directory: missing,
            layout: Mutex::new(()),
            _lease: File::open("/dev/null").unwrap(),
        }),
        id: 0,
        name: name.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixListener;

    #[tokio::test]
    async fn reopening_the_registry_reuses_its_lease_without_recovering_live_outputs() {
        let directory = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&directory).unwrap();
        let path = directory.join("ipc");
        let _listener = UnixListener::bind(&path).unwrap();
        let registry = OutputRegistry::open_at(IpcSocket::read(path.clone()).unwrap(), &directory)
            .await
            .unwrap();
        fs::write(registry.marker(4), "HEADLESS-4").unwrap();

        let next = OutputRegistry::open_at(IpcSocket::read(path).unwrap(), &directory)
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&registry, &next));
        assert!(registry.marker(4).exists());
        fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn closing_an_old_output_does_not_send_ipc_to_the_replacement_socket() {
        let directory = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&directory).unwrap();
        let path = directory.join("ipc");
        let listener = UnixListener::bind(&path).unwrap();
        let registry = OutputRegistry::open_at(IpcSocket::read(path.clone()).unwrap(), &directory)
            .await
            .unwrap();
        let output = HeadlessOutput {
            registry,
            id: 4,
            name: "HEADLESS-4".into(),
        };

        // Keep the first socket's inode alive while binding a new socket at its old path.
        fs::rename(&path, directory.join("old-ipc")).unwrap();
        let replacement = UnixListener::bind(&path).unwrap();
        let next = OutputRegistry::open_at(IpcSocket::read(path).unwrap(), &directory)
            .await
            .unwrap();
        assert!(!Arc::ptr_eq(&output.registry, &next));
        assert_eq!(
            output.close().await.unwrap_err().to_string(),
            "Wayfire IPC socket has changed"
        );
        let (mut connection, _) = replacement.accept().await.unwrap();
        assert_eq!(connection.read(&mut [0]).await.unwrap(), 0);
        drop(listener);
        fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn recovery_destroys_only_outputs_whose_recorded_id_and_name_match() {
        let directory = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&directory).unwrap();
        let socket = directory.join("ipc");
        let listener = UnixListener::bind(&socket).unwrap();
        let registry = OutputRegistry {
            socket: IpcSocket::read(socket).unwrap(),
            layout: Mutex::new(()),
            _lease: File::open("/dev/null").unwrap(),
            directory: directory.clone(),
        };
        fs::write(registry.marker(4), "HEADLESS-4").unwrap();
        fs::write(registry.marker(5), "HEADLESS-5").unwrap();
        let output = |id, name| {
            json!({
                "id": id, "name": name,
                "geometry": {"x": 0, "y": 0, "width": 1920, "height": 1080},
            })
        };
        let fake_server = tokio::spawn(async move {
            for (expected, reply) in [
                (
                    "window-rules/list-outputs",
                    json!([output(4, "HEADLESS-4"), output(5, "HDMI-1")]),
                ),
                ("wayfire/destroy-headless-output", json!({"result": "ok"})),
                ("window-rules/list-outputs", json!([output(5, "HDMI-1")])),
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let len = stream.read_u32_le().await.unwrap() as usize;
                let mut request = vec![0; len];
                stream.read_exact(&mut request).await.unwrap();
                let request: Value = serde_json::from_slice(&request).unwrap();
                assert_eq!(request["method"], expected);
                if expected == "wayfire/destroy-headless-output" {
                    assert_eq!(request["data"]["output-id"], 4);
                }
                let payload = serde_json::to_vec(&reply).unwrap();
                stream.write_u32_le(payload.len() as u32).await.unwrap();
                stream.write_all(&payload).await.unwrap();
            }
        });

        registry.clean_up().await.unwrap();
        fake_server.await.unwrap();
        assert!(registry.recorded_outputs().unwrap().is_empty());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn respect_free_positions_and_avoid_existing_outputs() {
        let rect = |x| Geometry {
            x,
            y: 0.0,
            width: 100.0,
            height: 100.0,
        };
        let old = [Output {
            id: 1,
            name: "monitor".into(),
            geometry: rect(0.0),
        }];
        assert_eq!(placement(&old, &rect(-100.0)), (-100.0, 0.0));
        assert_eq!(placement(&old, &rect(20.0)), (100.0, 0.0));
    }
}
