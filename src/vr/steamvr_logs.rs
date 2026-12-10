//! Bounded, read-only SteamVR diagnostics for the GUI: the tail of SteamVR's own log files
//! (the driver's `[pico_linux]` lines land in vrserver.txt) and a ring of this process's
//! `pico_connect_linux::vr` tracing events. Never reads a whole log file.
use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

const MAX_LINES: usize = 160;
const MAX_LINE_BYTES: usize = 4096;
const MAX_TAIL_BYTES: u64 = 64 * 1024;

static GUI_CAPTURE: AtomicBool = AtomicBool::new(false);
static PICO: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());

#[derive(Debug, Clone, Default)]
pub struct SteamVrLogSource {
    pub name: &'static str,
    pub path: Option<PathBuf>,
    pub lines: Vec<String>,
}

/// Start keeping VR tracing events for the GUI (the CLI never shows them).
pub fn enable_gui_capture() {
    GUI_CAPTURE.store(true, Ordering::Release);
}

/// One line, at most MAX_LINE_BYTES, without line endings or control characters.
fn clean(bytes: &[u8]) -> String {
    // Cut on a UTF-8 character boundary so a long line does not end in U+FFFD.
    let mut end = bytes.len().min(MAX_LINE_BYTES);
    while end > 0 && end < bytes.len() && (bytes[end] & 0xC0) == 0x80 {
        end -= 1;
    }
    String::from_utf8_lossy(&bytes[..end])
        .trim_end_matches(['\r', '\n'])
        .chars()
        .filter(|c| !c.is_control() || *c == '\t')
        .collect()
}

pub fn record_pico_vr_log(line: &str) {
    if !GUI_CAPTURE.load(Ordering::Acquire) {
        return;
    }
    let line = clean(line.as_bytes());
    if line.is_empty() {
        return;
    }
    if let Ok(mut q) = PICO.lock() {
        if q.len() >= MAX_LINES {
            q.pop_front();
        }
        q.push_back(line);
    }
}

/// The last MAX_LINES non-empty lines within the last MAX_TAIL_BYTES of `path`.
fn tail(path: &Path) -> std::io::Result<Vec<String>> {
    let mut f = File::open(path)?;
    let meta = f.metadata()?;
    if !meta.is_file() {
        return Ok(vec![]);
    }
    let start = meta.len().saturating_sub(MAX_TAIL_BYTES);
    f.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    f.take(MAX_TAIL_BYTES).read_to_end(&mut bytes)?;
    let mut lines = bytes.split(|&b| b == b'\n');
    if start > 0 {
        lines.next(); // probably a partial line
    }
    let mut result = VecDeque::new();
    for line in lines {
        let line = clean(line);
        if line.is_empty() {
            continue;
        }
        if result.len() >= MAX_LINES {
            result.pop_front();
        }
        result.push_back(line);
    }
    Ok(result.into())
}

/// SteamVR's log directory from openvrpaths.vrpath, then the usual Steam locations.
fn log_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(raw) = std::fs::read_to_string(super::steamvr_install::openvr_paths_file())
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw)
        && let Some(logs) = v.get("log").and_then(|v| v.as_array())
    {
        dirs.extend(
            logs.iter()
                .filter_map(|p| p.as_str())
                .filter(|p| !p.is_empty())
                .map(PathBuf::from),
        );
    }
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        dirs.push(home.join(".local/share/Steam/logs"));
        dirs.push(home.join(".steam/steam/logs"));
        dirs.push(home.join(".var/app/com.valvesoftware.Steam/.local/share/Steam/logs"));
    }
    dirs
}

pub fn read_steamvr_logs() -> Vec<SteamVrLogSource> {
    let dirs = log_dirs();
    let pico = PICO
        .lock()
        .map(|q| q.iter().cloned().collect())
        .unwrap_or_default();
    let mut sources = vec![SteamVrLogSource {
        name: "PICO VR",
        path: None,
        lines: pico,
    }];
    for (name, file) in [
        ("VR Server", "vrserver.txt"),
        ("Compositor", "vrcompositor.txt"),
        ("Monitor", "vrmonitor.txt"),
        ("VR Startup", "vrstartup.txt"),
        ("Steam Console", "console_log.txt"),
    ] {
        let mut source = SteamVrLogSource {
            name,
            ..Default::default()
        };
        for dir in &dirs {
            let path = dir.join(file);
            if let Ok(lines) = tail(&path) {
                source.path = Some(path);
                source.lines = lines;
                break;
            }
        }
        sources.push(source);
    }
    sources
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_tail_is_bounded_and_keeps_the_last_lines() {
        let path = std::env::temp_dir().join(format!(
            "pico-vr-log-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let mut data = String::new();
        for i in 0..1000 {
            data.push_str(&format!("{i}: {}\n", "a".repeat(128)));
        }
        data.push_str("last line\n");
        std::fs::write(&path, data).unwrap();
        let lines = tail(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(lines.len(), MAX_LINES);
        assert_eq!(lines.last().map(String::as_str), Some("last line"));
    }

    #[test]
    fn log_lines_are_bounded_and_drop_control_bytes() {
        assert_eq!(clean(b"abc\r\n"), "abc");
        assert_eq!(clean(b"a\0b"), "ab");
        assert_eq!(
            clean(&vec![b'a'; MAX_LINE_BYTES + 100]).len(),
            MAX_LINE_BYTES
        );
        // A multi-byte character straddling the limit is dropped whole.
        let mut long = vec![b'a'; MAX_LINE_BYTES - 1];
        long.extend_from_slice("é tail".as_bytes());
        assert_eq!(clean(&long), "a".repeat(MAX_LINE_BYTES - 1));
    }
}
