//! Audio streaming matching `ps_engine::AudioSenderDynamic` & `AudioReceiverDynamic`.
//!
//! Verified from `BuildAudioStreamParam` & `AudioSenderDynamic::SendAudioData`:
//! - Format: PCM (`kPcm = 1`), 48000 Hz, 16-bit signed little-endian (`s16le`), 2 channels (stereo).
//! - Wire framing: raw PCM chunks sent directly over the allocated audio channel.
//! - Linux integration:
//!   - PC -> HMD speaker: captures default sink monitor via `pw-cat --record`.
//!   - HMD mic -> PC virtual mic: routes into a dedicated virtual PipeWire/PulseAudio null-sink
//!     (`PICO_Headset_Mic`) so it exposes a real Linux mic source (`PICO_Headset_Mic.monitor`)
//!     WITHOUT ever playing out PC speakers (preventing acoustic feedback loops!).

use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use crate::transport::tcp::PeerSender;

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u32 = 2;
pub const AUDIO_SAMPLE_DEPTH: u32 = 16;
/// 10 ms frame = 480 samples * 2 ch * 2 bytes = 1920 bytes
pub const AUDIO_FRAME_BYTES: usize = 1920;

const AUDIO_RESPAWN_DELAY: Duration = Duration::from_millis(500);
const MIC_RESPAWN_COOLDOWN: Duration = Duration::from_secs(2);

/// Spawn desktop audio capture (PC -> HMD speaker) on `channel`.
/// Uses non-blocking `try_send_audio` with auto-respawn so PipeWire hiccups or
/// Wi-Fi congestion never block control traffic or permanently kill audio.
pub fn spawn_audio_sender(
    sender: PeerSender,
    channel: Arc<AtomicU8>,
    mut stop_rx: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let mut buf = BytesMut::with_capacity(AUDIO_FRAME_BYTES * 8);
        while !*stop_rx.borrow() && !sender.is_closed() {
            let child = Command::new("pw-cat")
                .args([
                    "--record",
                    "--raw",
                    "--format=s16",
                    "--rate=48000",
                    "--channels=2",
                    "--latency=10ms",
                    "-P",
                    "stream.capture.sink=true",
                    "-",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn();

            match child {
                Ok(mut proc) => {
                    info!(
                        channel = channel.load(Ordering::Relaxed),
                        "started PipeWire desktop audio capture (48kHz s16le 2ch)"
                    );
                    let mut stdout = proc.stdout.take().unwrap();
                    loop {
                        if buf.capacity() < AUDIO_FRAME_BYTES {
                            buf.reserve(AUDIO_FRAME_BYTES * 8);
                        }
                        buf.resize(AUDIO_FRAME_BYTES, 0);
                        tokio::select! {
                            res = stop_rx.changed() => {
                                if res.is_err() || *stop_rx.borrow() {
                                    let _ = proc.kill().await;
                                    return;
                                }
                            }
                            res = stdout.read_exact(&mut buf[..AUDIO_FRAME_BYTES]) => {
                                match res {
                                    Ok(_) => {
                                        if sender.is_closed() {
                                            let _ = proc.kill().await;
                                            return;
                                        }
                                        let ch = channel.load(Ordering::Relaxed);
                                        if ch != 0 {
                                            let chunk = buf.split().freeze();
                                            sender.try_send_audio(ch, chunk);
                                        } else {
                                            buf.clear();
                                        }
                                    }
                                    Err(e) => {
                                        buf.clear();
                                        warn!(
                                            channel = channel.load(Ordering::Relaxed),
                                            "PipeWire audio capture ended ({e}); respawning"
                                        );
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    let _ = proc.kill().await;
                }
                Err(e) => {
                    warn!(
                        channel = channel.load(Ordering::Relaxed),
                        "pw-cat unavailable ({e}); audio sender idle"
                    );
                    while !*stop_rx.borrow() {
                        if stop_rx.changed().await.is_err() {
                            return;
                        }
                    }
                    return;
                }
            }

            tokio::select! {
                res = stop_rx.changed() => {
                    if res.is_err() || *stop_rx.borrow() {
                        return;
                    }
                }
                _ = tokio::time::sleep(AUDIO_RESPAWN_DELAY) => {}
            }
        }
    });
}

/// Ensure a dedicated virtual microphone sink (`PICO_Headset_Mic`) exists in PipeWire-Pulse
/// so HMD microphone audio never routes to the physical speakers (preventing echo loops)
/// and expose a real microphone source (`PICO_Headset_Mic_Source`) to Linux apps & VRChat.
async fn ensure_virtual_mic_sink() -> Option<String> {
    let sink_name = "PICO_Headset_Mic";
    let mut sink_exists = false;
    if let Ok(out) = Command::new("pactl")
        .args(["list", "short", "sinks"])
        .output()
        .await
    {
        sink_exists = String::from_utf8_lossy(&out.stdout).contains(sink_name);
    }
    if !sink_exists {
        let out = Command::new("pactl")
            .args([
                "load-module",
                "module-null-sink",
                "sink_name=PICO_Headset_Mic",
                "sink_properties=device.description=PICO-Headset-Microphone",
                "rate=48000",
                "channels=2",
            ])
            .output()
            .await
            .ok()?;
        if !out.status.success() {
            return None;
        }
        info!("created PipeWire virtual mic sink PICO_Headset_Mic");
    }

    let source_name = "PICO_Headset_Mic_Source";
    let source_exists = Command::new("pactl")
        .args(["list", "short", "sources"])
        .output()
        .await
        .ok()
        .is_some_and(|out| String::from_utf8_lossy(&out.stdout).contains(source_name));
    if !source_exists {
        if let Ok(out) = Command::new("pactl")
            .args([
                "load-module",
                "module-remap-source",
                "master=PICO_Headset_Mic.monitor",
                "source_name=PICO_Headset_Mic_Source",
                "source_properties=device.description=PICO-Headset-Microphone",
                "rate=48000",
                "channels=2",
            ])
            .output()
            .await
        {
            if out.status.success() {
                info!("created PipeWire virtual mic source PICO_Headset_Mic_Source");
            }
        }
    }
    Some(sink_name.to_string())
}

fn mic_playback_args(target_sink: &str) -> Vec<String> {
    [
        "--playback",
        "--raw",
        "--format=s16",
        "--rate=48000",
        "--channels=2",
        "--latency=10ms",
        "--target",
        target_sink,
        "-P",
        "media.name=PICO-Headset-Mic",
        "-P",
        "node.dont-reconnect=true",
        "-",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

fn spawn_mic_playback(target_sink: &str) -> Option<(Child, tokio::process::ChildStdin)> {
    let args = mic_playback_args(target_sink);
    let child = Command::new("pw-cat")
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn();

    match child {
        Ok(mut p) => {
            if let Some(stderr) = p.stderr.take() {
                crate::media::encoder::spawn_stderr_drain(stderr, "pw-cat-mic");
            }
            let stdin = p.stdin.take()?;
            info!(target = %target_sink, "started isolated PipeWire virtual mic receiver");
            Some((p, stdin))
        }
        Err(e) => {
            debug!("pw-cat playback unavailable ({e}); discarding HMD mic PCM");
            None
        }
    }
}

/// Spawn headset microphone receiver (HMD mic -> isolated PipeWire virtual mic sink).
pub fn spawn_audio_receiver(
    mut rx: mpsc::Receiver<Bytes>,
    mut stop_rx: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        // Only play HMD mic audio into our isolated virtual mic sink (never default PC speakers!)
        let target_sink_opt = ensure_virtual_mic_sink().await;
        let mut playback = target_sink_opt
            .as_deref()
            .and_then(spawn_mic_playback);
        if target_sink_opt.is_none() {
            debug!("virtual mic sink unavailable; discarding HMD mic PCM to avoid speaker feedback");
        }
        let mut last_respawn_attempt = Instant::now() - MIC_RESPAWN_COOLDOWN;

        loop {
            tokio::select! {
                res = stop_rx.changed() => {
                    if res.is_err() || *stop_rx.borrow() {
                        break;
                    }
                }
                pkt = rx.recv() => {
                    match pkt {
                        Some(pcm) => {
                            if playback.is_none() && last_respawn_attempt.elapsed() >= MIC_RESPAWN_COOLDOWN {
                                last_respawn_attempt = Instant::now();
                                if let Some(sink) = target_sink_opt.as_deref() {
                                    playback = spawn_mic_playback(sink);
                                }
                            }
                            if let Some((ref mut proc, ref mut stdin)) = playback {
                                if stdin.write_all(&pcm).await.is_err() {
                                    warn!("PipeWire virtual mic playback write failed; will respawn");
                                    let _ = proc.kill().await;
                                    playback = None;
                                }
                            }
                        }
                        None => break,
                    }
                }
            }
        }
        if let Some((mut p, _)) = playback {
            let _ = p.kill().await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mic_playback_args_uses_valid_pw_cat_properties() {
        let args = mic_playback_args("PICO_Headset_Mic");
        assert!(!args.iter().any(|a| a.starts_with("--media-name")));
        assert!(args.windows(2).any(|w| w == ["-P", "media.name=PICO-Headset-Mic"]));
        assert!(args.windows(2).any(|w| w == ["-P", "node.dont-reconnect=true"]));
        assert!(args.windows(2).any(|w| w == ["--target", "PICO_Headset_Mic"]));
    }
}
