//! Bounded, read-only SteamVR diagnostics for the GUI. Launch pipes are
//! drained independently of rendering; file snapshots never read entire logs.
use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read,Seek,SeekFrom};
use std::path::{Path,PathBuf};
use std::process::{Command,Stdio};
use std::sync::{Mutex,OnceLock};
use std::sync::atomic::{AtomicBool,Ordering};

const MAX_LINES:usize=160;
const MAX_LINE_BYTES:usize=4096;
const MAX_TAIL_BYTES:u64=64*1024;
static GUI_CAPTURE:AtomicBool=AtomicBool::new(false);
static LAUNCH:OnceLock<Mutex<VecDeque<String>>>=OnceLock::new();
static PICO:OnceLock<Mutex<VecDeque<String>>>=OnceLock::new();

#[derive(Debug,Clone,Default)]
pub struct SteamVrLogSource {
    pub name:&'static str,
    pub path:Option<PathBuf>,
    pub lines:Vec<String>,
}

pub fn enable_gui_capture(){GUI_CAPTURE.store(true,Ordering::Release);}
fn clean(bytes:&[u8])->String{
    let mut end = bytes.len().min(MAX_LINE_BYTES);
    while end > 0 && end < bytes.len() && (bytes[end] & 0xc0) == 0x80 { end -= 1; }
    String::from_utf8_lossy(&bytes[..end])
        .trim_end_matches(['\r','\n'])
        .chars().filter(|c|!c.is_control()||*c=='\t').collect()
}
fn push(ring:&OnceLock<Mutex<VecDeque<String>>>,line:String){
    if line.is_empty(){return;}
    if let Ok(mut q)=ring.get_or_init(||Mutex::new(VecDeque::new())).lock(){
        if q.len()>=MAX_LINES{q.pop_front();}
        q.push_back(line);
    }
}
fn snapshot(ring:&OnceLock<Mutex<VecDeque<String>>>)->Vec<String>{
    ring.get().and_then(|q|q.lock().ok()).map(|q|q.iter().cloned().collect()).unwrap_or_default()
}
pub fn record_pico_vr_log(line:&str){
    if GUI_CAPTURE.load(Ordering::Acquire){push(&PICO,clean(line.as_bytes()));}
}

fn drain(mut reader:impl Read,source:&str){
    let mut chunk=[0u8;4096];let mut line=Vec::new();let mut clipped=false;
    loop{
        let n=match reader.read(&mut chunk){Ok(0)=>break,Ok(n)=>n,Err(e) if e.kind()==std::io::ErrorKind::Interrupted=>continue,Err(_)=>break};
        for &b in &chunk[..n] {
            if b==b'\n' {
                let value=clean(&line);
                if !value.is_empty(){push(&LAUNCH,format!("[{source}] {value}{}",if clipped{" …"}else{""}));}
                line.clear();clipped=false;
            }else if line.len()<MAX_LINE_BYTES{line.push(b);}else{clipped=true;}
        }
    }
    if !line.is_empty(){push(&LAUNCH,format!("[{source}] {}{}",clean(&line),if clipped{" …"}else{""}));}
}

/// Preserve CLI behaviour. GUI launches retain stdout/stderr in a bounded
/// ring and reap the launcher without waiting on the UI thread. An already
/// running Steam client may not forward its children's output to these pipes;
/// its native log files are separately available below.
pub(crate) fn launch(program:&str,quiet:bool)->std::io::Result<()>{
    launch_with_args(program, &["steam://rungameid/250820"], quiet)
}

pub(crate) fn launch_with_args(program:&str,args:&[&str],quiet:bool)->std::io::Result<()>{
    let capture=GUI_CAPTURE.load(Ordering::Acquire);
    let mut cmd=Command::new(program);
    cmd.args(args);
    if capture || quiet {cmd.stdin(Stdio::null());}
    if capture {cmd.stdout(Stdio::piped()).stderr(Stdio::piped());}
    else if quiet {cmd.stdout(Stdio::null()).stderr(Stdio::null());}
    let mut child=cmd.spawn()?;
    if capture{
        push(&LAUNCH,format!("--- {program} {}: SteamVR launch requested ---", args.join(" ")));
        if let Some(out)=child.stdout.take(){std::thread::spawn(move||drain(out,"stdout"));}
        if let Some(err)=child.stderr.take(){std::thread::spawn(move||drain(err,"stderr"));}
        std::thread::spawn(move||{
            if let Ok(status)=child.wait(){push(&LAUNCH,format!("--- launcher exited: {status} ---"));}
        });
    }else{std::thread::spawn(move||{let _=child.wait();});}
    Ok(())
}

fn tail(path:&Path)->std::io::Result<Vec<String>>{
    let mut f=File::open(path)?;
    let meta=f.metadata()?;
    if !meta.is_file(){return Ok(vec![]);}
    let start=meta.len().saturating_sub(MAX_TAIL_BYTES);
    f.seek(SeekFrom::Start(start))?;
    let mut bytes=Vec::new();
    f.take(MAX_TAIL_BYTES).read_to_end(&mut bytes)?;
    let mut lines=bytes.split(|&b|b==b'\n');
    if start>0 {lines.next();} // discard the potentially partial first line
    let mut result=VecDeque::new();
    for line in lines {
        let line=clean(line);
        if line.is_empty(){continue;}
        if result.len()>=MAX_LINES{result.pop_front();}
        result.push_back(line);
    }
    Ok(result.into_iter().collect())
}

fn log_dirs()->Vec<PathBuf>{
    let mut dirs=Vec::new();
    if let Ok(raw)=std::fs::read_to_string(super::steamvr_install::openvr_paths_file())
        && let Ok(v)=serde_json::from_str::<serde_json::Value>(&raw)
        && let Some(logs)=v.get("log").and_then(|v|v.as_array()){
        dirs.extend(logs.iter().filter_map(|p|p.as_str()).filter(|p|!p.is_empty()).map(PathBuf::from));
    }
    if let Some(home)=std::env::var_os("HOME"){
        let home=PathBuf::from(home);
        dirs.push(home.join(".local/share/Steam/logs"));
        dirs.push(home.join(".steam/steam/logs"));
        dirs.push(home.join(".var/app/com.valvesoftware.Steam/.local/share/Steam/logs"));
    }
    dirs
}

pub fn read_steamvr_logs()->Vec<SteamVrLogSource>{
    let dirs=log_dirs();
    let mut sources=vec![
        SteamVrLogSource{name:"Launcher",path:None,lines:snapshot(&LAUNCH)},
        SteamVrLogSource{name:"PICO VR",path:None,lines:snapshot(&PICO)},
    ];
    for (name,file) in [("VR Server","vrserver.txt"),("Compositor","vrcompositor.txt"),("Monitor","vrmonitor.txt"),("VR Startup","vrstartup.txt"),("Steam Console","console_log.txt")]{
        let mut source=SteamVrLogSource{name,..Default::default()};
        for dir in &dirs{
            let path=dir.join(file);
            if let Ok(lines)=tail(&path){source.path=Some(path);source.lines=lines;break;}
        }
        sources.push(source);
    }
    sources
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn log_tail_is_bounded_and_uses_last_lines(){
        let path=std::env::temp_dir().join(format!("pico-vr-log-test-{}-{}",std::process::id(),uuid::Uuid::new_v4()));
        let mut data=String::new();
        for i in 0..1000{data.push_str(&format!("{i}: {}\n","a".repeat(128)));}
        data.push_str("last line\n");
        std::fs::write(&path,data).unwrap();
        let lines=tail(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(lines.len(),MAX_LINES);
        assert_eq!(lines.last().map(String::as_str),Some("last line"));
    }
    #[test]
    fn log_line_bounds_and_control_bytes(){
        assert_eq!(clean(b"abc\r\n"),"abc");
        assert_eq!(clean(b"a\0b"),"ab");
        assert_eq!(clean(&vec![b'a';MAX_LINE_BYTES+100]).len(),MAX_LINE_BYTES);
    }
}
