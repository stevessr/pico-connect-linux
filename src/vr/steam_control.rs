//! Restart a stuck SteamVR or Steam: ask nicely, then SIGTERM, then SIGKILL, then start it again.
//!
//! Processes are found in `/proc` (this user's only): SteamVR by its binaries and Steam's
//! `AppId=250820` reaper, Steam by executables under its install directory. Every descendant
//! goes with them, so games and Proton inside Steam's containers are included.
//!
//! Steam is started again through `systemd-run --user`, like a desktop launcher does: the NixOS
//! Steam wrapper uses bwrap `--die-with-parent`, so a Steam started as our child would die
//! with the GUI. `PICO_STEAM_COMMAND` replaces `steam` (e.g. a wrapper that starts Steam in a
//! network namespace).

use std::collections::{HashMap, HashSet};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tracing::{info, warn};

const STEAMVR_APP_ID: &str = "250820";
/// SteamVR's own processes (the driver runs inside `vrserver`).
const STEAMVR_BINARIES: &[&str] = &[
    "vrserver",
    "vrmonitor",
    "vrcompositor",
    "vrdashboard",
    "vrwebhelper",
    "vrstartup",
    "vrurlhandler",
    "vrprismhost",
];

/// What a restart did, for the GUI.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Stopped {
    /// Processes that were running.
    pub found: usize,
    /// Of those, still alive after the grace period and SIGTERM, so killed.
    pub killed: usize,
}

#[derive(Debug, PartialEq, Eq)]
struct Identity {
    start: u64,
    exe: PathBuf,
    uid: u32,
}

fn identity(pid: u32) -> Option<(u32, Identity)> {
    if pid <= 1 {
        return None;
    }
    let dir = PathBuf::from(format!("/proc/{pid}"));
    let uid = dir.metadata().ok()?.uid();
    if uid != unsafe { libc::getuid() } {
        return None;
    }
    let stat = std::fs::read_to_string(dir.join("stat")).ok()?;
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    let ppid = fields.nth(1)?.parse().ok()?; // stat field 4
    let start = fields.nth(17)?.parse().ok()?; // stat field 22
    let exe = std::fs::read_link(dir.join("exe")).ok()?;
    Some((ppid, Identity { start, exe, uid }))
}

#[derive(Debug)]
struct Proc {
    identity: Identity,
    ppid: u32,
    argv: Vec<String>,
}

fn processes() -> HashMap<u32, Proc> {
    let mut out = HashMap::new();
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return out;
    };
    for entry in dir.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let Some((ppid, before)) = identity(pid) else {
            continue;
        };
        let argv = std::fs::read(format!("/proc/{pid}/cmdline"))
            .unwrap_or_default()
            .split(|&b| b == 0)
            .filter(|a| !a.is_empty())
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect();
        if identity(pid)
            .as_ref()
            .is_some_and(|(parent, after)| ppid == *parent && before == *after)
        {
            out.insert(
                pid,
                Proc {
                    ppid,
                    argv,
                    identity: before,
                },
            );
        }
    }
    out
}

/// `roots` and everything below them, minus this process and its ancestors.
fn with_descendants(procs: &HashMap<u32, Proc>, roots: HashSet<u32>) -> HashSet<u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (&pid, p) in procs {
        if procs
            .get(&p.ppid)
            .is_some_and(|parent| parent.identity.start <= p.identity.start)
        {
            children.entry(p.ppid).or_default().push(pid);
        }
    }
    let mut out = HashSet::new();
    let mut stack: Vec<u32> = roots.into_iter().collect();
    while let Some(pid) = stack.pop() {
        if out.insert(pid) {
            stack.extend(children.get(&pid).into_iter().flatten());
        }
    }
    let mut pid = std::process::id();
    let mut seen = HashSet::new();
    while pid > 1 && seen.insert(pid) {
        out.remove(&pid);
        match procs.get(&pid) {
            Some(p) => pid = p.ppid,
            None => break,
        }
    }
    out
}

fn steamvr_roots(procs: &HashMap<u32, Proc>) -> HashSet<u32> {
    let reaper_tag = format!("AppId={STEAMVR_APP_ID}");
    procs
        .iter()
        .filter(|(_, p)| {
            let exe = &p.identity.exe;
            let name = exe.file_name().and_then(|s| s.to_str()).unwrap_or_default();
            let vr_bin = exe.parent().is_some_and(|d| {
                d.ends_with("steamapps/common/SteamVR/bin/linux64")
                    || d.ends_with("steamapps/common/SteamVR/bin/linux32")
            });
            (vr_bin && STEAMVR_BINARIES.contains(&name))
                || (exe.ends_with("ubuntu12_32/reaper")
                    && p.argv.iter().any(|a| a == &reaper_tag)
                    && p.argv.iter().any(|a| a == "SteamLaunch"))
        })
        .map(|(&pid, _)| pid)
        .collect()
}

/// Steam's install directories (`~/.steam/steam` and friends usually point at one of these).
fn steam_dirs() -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    steam_dirs_under(&home)
}

fn steam_dirs_under(home: &Path) -> Vec<PathBuf> {
    let Ok(home) = home.canonicalize() else {
        return Vec::new();
    };
    if home.parent().is_none() {
        return Vec::new();
    }
    let mut dirs: Vec<PathBuf> = [
        ".local/share/Steam",
        ".steam/steam",
        ".steam/root",
        ".var/app/com.valvesoftware.Steam/data/Steam",
    ]
    .iter()
    .filter_map(|d| home.join(d).canonicalize().ok())
    .filter(|dir| {
        !home.starts_with(dir)
            && dir.components().count() >= 3
            && dir.join("steam.sh").is_file()
            && ["ubuntu12_32/steam", "ubuntu12_64/steam", "steamrt64/steam"]
                .iter()
                .any(|bin| dir.join(bin).is_file())
    })
    .collect();
    dirs.sort();
    dirs.dedup();
    dirs
}

fn steam_roots(procs: &HashMap<u32, Proc>, dirs: &[PathBuf]) -> HashSet<u32> {
    const CLIENTS: &[&str] = &[
        "ubuntu12_32/steam",
        "ubuntu12_64/steam",
        "steamrt64/steam",
        "ubuntu12_32/reaper",
        "ubuntu12_64/steamwebhelper",
        "steamrt64/srt-logger",
        "steamrt64/steamwebhelper",
    ];
    procs
        .iter()
        .filter(|(_, p)| {
            let exe = &p.identity.exe;
            dirs.iter().any(|dir| {
                if let Ok(rel) = exe.strip_prefix(dir)
                    && CLIENTS.iter().any(|name| rel == Path::new(name))
                {
                    return true;
                }
                // The wrapper's interpreter is outside Steam. Require the actual
                // shell executable and an exact, canonical script path.
                matches!(
                    exe.file_name().and_then(|s| s.to_str()),
                    Some("sh" | "bash" | "dash")
                ) && p.argv.get(1).is_some_and(|script| {
                    let path = Path::new(script);
                    path.is_absolute()
                        && path.canonicalize().is_ok_and(|s| s == dir.join("steam.sh"))
                })
            })
        })
        .map(|(&pid, _)| pid)
        .collect()
}

// Keep the kernel's handle through every wait and signal. A PID recycled
// during the grace period must never identify the replacement process.
#[derive(Debug)]
struct Target {
    fd: OwnedFd,
    identity: Identity,
}
type Targets = HashMap<u32, Target>;

fn pin(procs: &HashMap<u32, Proc>, ids: HashSet<u32>) -> Result<Targets> {
    let mut targets = HashMap::new();
    for pid in ids {
        let Some(proc) = procs.get(&pid) else {
            continue;
        };
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) };
        if raw < 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::ESRCH) {
                continue;
            }
            return Err(e).context("cannot safely pin Steam process");
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw as i32) };
        if let Some((_, now)) = identity(pid)
            && now == proc.identity
        {
            targets.insert(pid, Target { fd, identity: now });
        }
    }
    Ok(targets)
}

fn send(pid: u32, target: &Target, sig: i32) -> bool {
    if !identity(pid).is_some_and(|(_, now)| now == target.identity) {
        return false;
    }
    unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            target.fd.as_raw_fd(),
            sig,
            std::ptr::null::<libc::siginfo_t>(),
            0u32,
        ) == 0
    }
}

fn signal(pids: &Targets, sig: i32) {
    for (&pid, target) in pids {
        send(pid, target, sig);
    }
}

fn wait_exit(pids: &mut Targets, limit: Duration) {
    let start = Instant::now();
    loop {
        pids.retain(|&pid, target| send(pid, target, 0));
        if pids.is_empty() || start.elapsed() >= limit {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn stop(mut left: Targets, grace: Duration, what: &str) -> Stopped {
    let found = left.len();
    wait_exit(&mut left, grace);
    if !left.is_empty() {
        info!("{what}: sending SIGTERM to {} processes", left.len());
        signal(&left, libc::SIGTERM);
        wait_exit(&mut left, Duration::from_secs(5));
    }
    let killed = left.len();
    if killed > 0 {
        warn!("{what}: {killed} processes ignored SIGTERM, killing them");
        signal(&left, libc::SIGKILL);
        wait_exit(&mut left, Duration::from_secs(3));
        if !left.is_empty() {
            warn!("{what}: still running after SIGKILL: {:?}", left.keys());
        }
    }
    Stopped { found, killed }
}

pub(crate) fn steam_command() -> String {
    std::env::var("PICO_STEAM_COMMAND")
        .ok()
        .filter(|c| !c.trim().is_empty())
        .unwrap_or_else(|| "steam".into())
}

fn adaptive_steam_args_for(
    wayland_display: Option<&str>,
    xdg_session_type: Option<&str>,
    pipewire_override: Option<&str>,
    steam_no_pipewire: Option<&str>,
    args: &[&str],
) -> Vec<&'static str> {
    if args
        .iter()
        .any(|a| matches!(*a, "-pipewire" | "-pipewire-dmabuf" | "-shutdown"))
    {
        return Vec::new();
    }
    let override_val = pipewire_override
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    match override_val.as_deref() {
        Some("0" | "off" | "false") => return Vec::new(),
        Some("1" | "on" | "true") => return vec!["-pipewire"],
        Some("dmabuf") => return vec!["-pipewire-dmabuf"],
        _ => {}
    }
    if steam_no_pipewire.is_some_and(|v| v.trim() == "1") {
        return Vec::new();
    }
    let is_wayland = wayland_display.is_some_and(|v| !v.trim().is_empty())
        || xdg_session_type.is_some_and(|v| v.trim().eq_ignore_ascii_case("wayland"));
    if is_wayland {
        vec!["-pipewire"]
    } else {
        Vec::new()
    }
}

/// Adaptive Steam launch flags for the current host session (e.g. `-pipewire` on Wayland so
/// SteamVR Desktop View can capture via `org.freedesktop.portal.ScreenCast`).
///
/// Controlled by `PICO_STEAM_PIPEWIRE` (`auto` | `1`/`on`/`true` | `0`/`off`/`false` | `dmabuf`)
/// and honors `STEAM_NO_PIPEWIRE=1`.
pub(crate) fn adaptive_steam_args(args: &[&str]) -> Vec<&'static str> {
    let wayland_display = std::env::var("WAYLAND_DISPLAY").ok();
    let xdg_session_type = std::env::var("XDG_SESSION_TYPE").ok();
    let pipewire_override = std::env::var("PICO_STEAM_PIPEWIRE").ok();
    let steam_no_pipewire = std::env::var("STEAM_NO_PIPEWIRE").ok();
    adaptive_steam_args_for(
        wayland_display.as_deref(),
        xdg_session_type.as_deref(),
        pipewire_override.as_deref(),
        steam_no_pipewire.as_deref(),
        args,
    )
}

fn have(program: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|d| d.join(program).is_file()))
}

/// Start `steam <args>` outside this process tree.
fn spawn_steam(args: &[&str]) -> Result<()> {
    let steam = steam_command();
    let systemd = have("systemd-run");
    let mut full_args = adaptive_steam_args(args);
    full_args.extend_from_slice(args);
    let mut cmd = if systemd {
        let mut c = Command::new("systemd-run");
        c.args(["--user", "--collect", "--quiet"]);
        // Usually in the user manager already; copy them in case they are not.
        for var in ["DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY", "XDG_SESSION_TYPE"] {
            if std::env::var_os(var).is_some() {
                c.arg(format!("--setenv={var}"));
            }
        }
        c.arg("--").arg(&steam);
        c
    } else {
        let mut c = Command::new(&steam);
        // Not our libraries (the GUI wrapper prefixes LD_LIBRARY_PATH).
        c.env_remove("LD_LIBRARY_PATH");
        std::os::unix::process::CommandExt::process_group(&mut c, 0);
        c
    };
    cmd.args(&full_args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    info!("starting {steam} {}", full_args.join(" "));
    let mut child = cmd.spawn().with_context(|| format!("starting {steam}"))?;
    if systemd {
        let status = child.wait()?;
        if !status.success() {
            bail!("systemd-run {steam} failed ({status})");
        }
    } else {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
    Ok(())
}

fn launch_steamvr() -> Result<()> {
    let _ = super::steamvr_install::refresh_installed_driver_logged();
    let _ = super::steamvr_install::ensure_driver_input_profiles();
    spawn_steam(&[&format!("steam://rungameid/{STEAMVR_APP_ID}")])
}

/// Stop SteamVR (including Steam's launch of it) and start it again; Steam keeps running.
pub fn restart_steamvr() -> Result<Stopped> {
    let procs = processes();
    let pids = pin(&procs, with_descendants(&procs, steamvr_roots(&procs)))?;
    info!("restarting SteamVR ({} processes)", pids.len());
    if !pids.is_empty() {
        signal(&pids, libc::SIGTERM);
    }
    let stopped = stop(pids, Duration::from_secs(8), "SteamVR");
    // Let Steam see the app exit, or it ignores the launch as "already running".
    std::thread::sleep(Duration::from_secs(2));
    launch_steamvr()?;
    Ok(stopped)
}

/// End every Steam process (SteamVR and games included) and start Steam again, without
/// SteamVR.
pub fn restart_steam() -> Result<Stopped> {
    let dirs = steam_dirs();
    if dirs.is_empty() {
        bail!("Steam's install directory was not found");
    }
    let procs = processes();
    let pids = pin(&procs, with_descendants(&procs, steam_roots(&procs, &dirs)))?;
    info!("restarting Steam ({} processes)", pids.len());
    let stopped = if pids.is_empty() {
        Stopped::default()
    } else {
        // A responsive Steam quits by itself; a hung one is killed after the grace period.
        let mut shutdown = Command::new(steam_command());
        shutdown
            .arg("-shutdown")
            .env_remove("LD_LIBRARY_PATH")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        std::os::unix::process::CommandExt::process_group(&mut shutdown, 0);
        let shutdown = shutdown.spawn().ok();
        let stopped = stop(pids, Duration::from_secs(20), "Steam");
        // With no Steam left to talk to, the `-shutdown` client may start a new Steam as our
        // child: end it and anything it started.
        if let Some(mut child) = shutdown {
            // Only the unreaped child is guaranteed to belong to us. The
            // next pinned scan handles any newly launched Steam processes.
            let _ = child.kill();
            let _ = child.wait();
        }
        let procs = processes();
        let late = pin(&procs, with_descendants(&procs, steam_roots(&procs, &dirs)))?;
        if !late.is_empty() {
            stop(late, Duration::ZERO, "Steam");
        }
        stopped
    };
    std::thread::sleep(Duration::from_secs(1));
    spawn_steam(&[])?;
    Ok(stopped)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(ppid: u32, argv: &[&str]) -> Proc {
        Proc {
            ppid,
            identity: Identity {
                start: 10,
                uid: 1000,
                exe: argv[0].into(),
            },
            argv: argv.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn finds_steamvr_and_its_children() {
        let procs = HashMap::from([
            (10, p(1, &["/s/ubuntu12_32/steam"])),
            (
                20,
                p(
                    10,
                    &["/s/ubuntu12_32/reaper", "SteamLaunch", "AppId=250820", "--"],
                ),
            ),
            (21, p(20, &["pv-adverb"])),
            (
                22,
                p(21, &["/s/steamapps/common/SteamVR/bin/linux64/vrserver"]),
            ),
            (
                23,
                p(1, &["/x/steamapps/common/SteamVR/bin/linux64/vrcompositor"]),
            ),
            (24, p(1, &["/x/vrserver"])),
            (
                30,
                p(
                    10,
                    &["/s/ubuntu12_32/reaper", "SteamLaunch", "AppId=620", "--"],
                ),
            ),
            (31, p(30, &["game"])),
        ]);
        let got = with_descendants(&procs, steamvr_roots(&procs));
        assert_eq!(got, HashSet::from([20, 21, 22, 23]));
    }

    #[test]
    fn finds_steam_by_install_dir_but_not_files_opened_there() {
        let dirs = [PathBuf::from("/home/u/.local/share/Steam")];
        let procs = HashMap::from([
            (
                5,
                p(
                    1,
                    &["bash", "/home/u/.local/share/Steam/steam.sh", "-pipewire"],
                ),
            ),
            (6, p(5, &["/home/u/.local/share/Steam/steamrt64/steam"])),
            (7, p(6, &["./steamwebhelper"])),
            (
                8,
                p(1, &["/home/u/.local/share/Steam/steamrt64/srt-logger"]),
            ),
            (
                9,
                p(1, &["nvim", "/home/u/.local/share/Steam/config/config.vdf"]),
            ),
            (11, p(1, &["/home/u/.local/share/SteamOther/x"])),
        ]);
        let got = with_descendants(&procs, steam_roots(&procs, &dirs));
        assert_eq!(got, HashSet::from([6, 7, 8]));
    }

    #[test]
    fn never_includes_this_process_or_its_ancestors() {
        let me = std::process::id();
        let procs = HashMap::from([
            (
                1_000_000,
                p(1, &["/s/steamapps/common/SteamVR/bin/linux64/vrserver"]),
            ),
            (me, p(1_000_000, &["pico-connect-gui"])),
            (
                1_000_001,
                p(1, &["/s/steamapps/common/SteamVR/bin/linux64/vrmonitor"]),
            ),
        ]);
        let got = with_descendants(&procs, steamvr_roots(&procs));
        assert_eq!(got, HashSet::from([1_000_001]));
    }

    #[test]
    fn aliases_must_resolve_to_a_narrow_install_and_exact_steam_process() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let dir = home.join("games/Steam");
        std::fs::create_dir_all(home.join(".steam")).unwrap();
        for root in [&home, tmp.path(), dir.as_path()] {
            std::fs::create_dir_all(root.join("ubuntu12_32")).unwrap();
            std::fs::write(root.join("steam.sh"), []).unwrap();
            std::fs::write(root.join("ubuntu12_32/steam"), []).unwrap();
        }
        symlink("/", home.join(".steam/root")).unwrap();
        symlink(&home, home.join(".steam/steam")).unwrap();
        std::fs::create_dir_all(home.join(".local/share")).unwrap();
        symlink(tmp.path(), home.join(".local/share/Steam")).unwrap();
        assert!(steam_dirs_under(&home).is_empty());
        std::fs::remove_file(home.join(".steam/steam")).unwrap();
        symlink(&dir, home.join(".steam/steam")).unwrap();
        let dirs = steam_dirs_under(&home);
        assert_eq!(dirs, vec![dir.clone()]);
        let mut spoof = p(1, &[dir.join("ubuntu12_32/steam").to_str().unwrap()]);
        spoof.identity.exe = "/usr/bin/other".into();
        let procs = HashMap::from([
            (
                101,
                p(
                    1,
                    &[
                        "/bin/bash",
                        home.join(".steam/steam/steam.sh").to_str().unwrap(),
                    ],
                ),
            ),
            (102, p(1, &[dir.join("unrelated").to_str().unwrap()])),
            (
                103,
                p(1, &["/bin/bash", dir.join("other.sh").to_str().unwrap()]),
            ),
            (104, spoof),
        ]);
        assert_eq!(steam_roots(&procs, &dirs), HashSet::from([101]));
    }

    #[test]
    fn stale_pid_changed_executable_or_foreign_owner_do_not_match() {
        // Pin only our own test process, never deliver a signal.
        let me = std::process::id();
        let (ppid, actual) = identity(me).unwrap();
        let mut procs = HashMap::from([(
            me,
            Proc {
                ppid,
                identity: actual,
                argv: vec![],
            },
        )]);
        let check =
            |procs: &HashMap<u32, Proc>| pin(procs, HashSet::from([me])).unwrap().contains_key(&me);
        assert!(check(&procs));
        procs.get_mut(&me).unwrap().identity.start += 1;
        assert!(!check(&procs));
        procs.get_mut(&me).unwrap().identity = identity(me).unwrap().1;
        procs.get_mut(&me).unwrap().identity.uid ^= 1;
        assert!(!check(&procs));
        procs.get_mut(&me).unwrap().identity = identity(me).unwrap().1;
        procs.get_mut(&me).unwrap().identity.exe = "/unrelated/editor".into();
        assert!(!check(&procs));
        assert!(identity(1).is_none());
    }

    #[test]
    fn adaptive_steam_args_detects_wayland_and_respects_overrides() {
        let uri = ["steam://rungameid/250820"];
        assert_eq!(
            adaptive_steam_args_for(Some("wayland-1"), None, None, None, &uri),
            vec!["-pipewire"]
        );
        assert_eq!(
            adaptive_steam_args_for(None, Some("Wayland"), None, None, &[]),
            vec!["-pipewire"]
        );
        assert!(adaptive_steam_args_for(None, Some("x11"), None, None, &uri).is_empty());
        assert!(adaptive_steam_args_for(Some("  "), None, None, None, &uri).is_empty());
        assert!(
            adaptive_steam_args_for(Some("wayland-1"), None, None, None, &["-pipewire"]).is_empty()
        );
        assert!(
            adaptive_steam_args_for(Some("wayland-1"), None, None, None, &["-pipewire-dmabuf"])
                .is_empty()
        );
        assert!(
            adaptive_steam_args_for(Some("wayland-1"), None, None, None, &["-shutdown"]).is_empty()
        );
        assert!(
            adaptive_steam_args_for(Some("wayland-1"), None, None, Some("1"), &uri).is_empty()
        );
        assert!(
            adaptive_steam_args_for(Some("wayland-1"), None, Some("0"), None, &uri).is_empty()
        );
        assert!(
            adaptive_steam_args_for(Some("wayland-1"), None, Some("off"), None, &uri).is_empty()
        );
        assert!(
            adaptive_steam_args_for(Some("wayland-1"), None, Some("false"), None, &uri).is_empty()
        );
        assert_eq!(
            adaptive_steam_args_for(None, Some("x11"), Some("on"), None, &uri),
            vec!["-pipewire"]
        );
        assert_eq!(
            adaptive_steam_args_for(Some("wayland-1"), None, Some("dmabuf"), None, &uri),
            vec!["-pipewire-dmabuf"]
        );
        assert_eq!(
            adaptive_steam_args_for(Some("wayland-1"), None, Some("auto"), None, &uri),
            vec!["-pipewire"]
        );
    }
}
