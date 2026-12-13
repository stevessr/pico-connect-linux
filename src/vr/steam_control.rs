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

#[derive(Debug)]
struct Proc {
    ppid: u32,
    argv: Vec<String>,
}

fn processes() -> HashMap<u32, Proc> {
    let uid = unsafe { libc::getuid() };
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
        use std::os::unix::fs::MetadataExt;
        if entry.metadata().map(|m| m.uid()).ok() != Some(uid) {
            continue;
        }
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        // `pid (comm) state ppid …`; comm may contain spaces and parentheses.
        let Some(ppid) = stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().nth(1))
            .and_then(|s| s.parse().ok())
        else {
            continue;
        };
        let argv = std::fs::read(format!("/proc/{pid}/cmdline"))
            .unwrap_or_default()
            .split(|&b| b == 0)
            .filter(|a| !a.is_empty())
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect();
        out.insert(pid, Proc { ppid, argv });
    }
    out
}

/// `roots` and everything below them, minus this process and its ancestors.
fn with_descendants(procs: &HashMap<u32, Proc>, roots: HashSet<u32>) -> HashSet<u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (&pid, p) in procs {
        children.entry(p.ppid).or_default().push(pid);
    }
    let mut out = HashSet::new();
    let mut stack: Vec<u32> = roots.into_iter().collect();
    while let Some(pid) = stack.pop() {
        if out.insert(pid) {
            stack.extend(children.get(&pid).into_iter().flatten());
        }
    }
    let mut pid = std::process::id();
    while pid > 1 {
        out.remove(&pid);
        match procs.get(&pid) {
            Some(p) => pid = p.ppid,
            None => break,
        }
    }
    out
}

fn basename(arg: &str) -> &str {
    arg.rsplit('/').next().unwrap_or(arg)
}

fn steamvr_roots(procs: &HashMap<u32, Proc>) -> HashSet<u32> {
    let reaper_tag = format!("AppId={STEAMVR_APP_ID}");
    procs
        .iter()
        .filter(|(_, p)| {
            let Some(arg0) = p.argv.first() else {
                return false;
            };
            STEAMVR_BINARIES.contains(&basename(arg0))
                || arg0.contains("/steamapps/common/SteamVR/")
                || (basename(arg0) == "reaper" && p.argv.iter().any(|a| a == &reaper_tag))
        })
        .map(|(&pid, _)| pid)
        .collect()
}

/// Steam's install directories (`~/.steam/steam` and friends usually point at one of these).
fn steam_dirs() -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = [
        ".local/share/Steam",
        ".steam/steam",
        ".steam/root",
        ".var/app/com.valvesoftware.Steam/data/Steam",
    ]
    .iter()
    .filter_map(|d| home.join(d).canonicalize().ok())
    .collect();
    dirs.sort();
    dirs.dedup();
    dirs
}

fn steam_roots(procs: &HashMap<u32, Proc>, dirs: &[PathBuf]) -> HashSet<u32> {
    let under = |arg: &str| dirs.iter().any(|d| Path::new(arg).starts_with(d));
    procs
        .iter()
        .filter(|(_, p)| match p.argv.as_slice() {
            [arg0, ..] if under(arg0) => true,
            // `bash …/steam.sh`, which would otherwise start Steam again.
            [shell, script, ..] => matches!(basename(shell), "sh" | "bash") && under(script),
            _ => false,
        })
        .map(|(&pid, _)| pid)
        .collect()
}

fn alive(pids: &HashSet<u32>) -> HashSet<u32> {
    pids.iter()
        .copied()
        .filter(|&pid| unsafe { libc::kill(pid as i32, 0) } == 0)
        .collect()
}

fn signal(pids: &HashSet<u32>, sig: i32) {
    for &pid in pids {
        unsafe {
            libc::kill(pid as i32, sig);
        }
    }
}

/// Wait up to `limit` for `pids` to exit; the ones still running.
fn wait_exit(pids: &HashSet<u32>, limit: Duration) -> HashSet<u32> {
    let start = Instant::now();
    loop {
        let left = alive(pids);
        if left.is_empty() || start.elapsed() >= limit {
            return left;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// `pids` after `grace` to exit on their own: SIGTERM, 5 s, SIGKILL.
fn stop(pids: HashSet<u32>, grace: Duration, what: &str) -> Stopped {
    let found = pids.len();
    let mut left = wait_exit(&pids, grace);
    if !left.is_empty() {
        info!("{what}: sending SIGTERM to {} processes", left.len());
        signal(&left, libc::SIGTERM);
        left = wait_exit(&left, Duration::from_secs(5));
    }
    let killed = left.len();
    if killed > 0 {
        warn!("{what}: {killed} processes ignored SIGTERM, killing them");
        signal(&left, libc::SIGKILL);
        let stuck = wait_exit(&left, Duration::from_secs(3));
        if !stuck.is_empty() {
            warn!("{what}: still running after SIGKILL: {stuck:?}");
        }
    }
    Stopped { found, killed }
}

fn steam_command() -> String {
    std::env::var("PICO_STEAM_COMMAND")
        .ok()
        .filter(|c| !c.trim().is_empty())
        .unwrap_or_else(|| "steam".into())
}

fn have(program: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|d| d.join(program).is_file()))
}

/// Start `steam <args>` outside this process tree.
fn spawn_steam(args: &[&str]) -> Result<()> {
    let steam = steam_command();
    let mut cmd = if have("systemd-run") {
        let mut c = Command::new("systemd-run");
        c.args(["--user", "--collect", "--quiet"]);
        // Usually in the user manager already; copy them in case they are not.
        for var in ["DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY"] {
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
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    info!("starting {steam} {}", args.join(" "));
    let mut child = cmd.spawn().with_context(|| format!("starting {steam}"))?;
    if have("systemd-run") {
        let status = child.wait()?;
        if !status.success() {
            bail!("systemd-run {steam} failed ({status})");
        }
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
    let pids = with_descendants(&procs, steamvr_roots(&procs));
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
    let pids = with_descendants(&procs, steam_roots(&procs, &dirs));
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
            unsafe {
                libc::kill(-(child.id() as i32), libc::SIGKILL);
            }
            let _ = child.wait();
        }
        let procs = processes();
        let late = with_descendants(&procs, steam_roots(&procs, &dirs));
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
            (23, p(1, &["/x/vrcompositor"])),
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
        assert_eq!(got, HashSet::from([5, 6, 7, 8]));
    }

    #[test]
    fn never_includes_this_process_or_its_ancestors() {
        let me = std::process::id();
        let procs = HashMap::from([
            (1_000_000, p(1, &["vrserver"])),
            (me, p(1_000_000, &["pico-connect-gui"])),
            (1_000_001, p(1, &["vrmonitor"])),
        ]);
        let got = with_descendants(&procs, steamvr_roots(&procs));
        assert_eq!(got, HashSet::from([1_000_001]));
    }
}
