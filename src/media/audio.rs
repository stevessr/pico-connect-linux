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
use std::time::Duration;

use bytes::Bytes;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use crate::transport::tcp::PeerSender;

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u32 = 2;
pub const AUDIO_SAMPLE_DEPTH: u32 = 16;
/// 10 ms frame = 480 samples * 2 ch * 2 bytes = 1920 bytes
pub const AUDIO_FRAME_BYTES: usize = 1920;

/// Spawn desktop audio capture (PC -> HMD speaker) on `channel`.
pub fn spawn_audio_sender(
    sender: PeerSender,
    channel: Arc<AtomicU8>,
    mut stop_rx: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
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
                let mut buf = vec![0u8; AUDIO_FRAME_BYTES];
                loop {
                    tokio::select! {
                        res = stop_rx.changed() => {
                            if res.is_err() || *stop_rx.borrow() {
                                break;
                            }
                        }
                        res = stdout.read_exact(&mut buf) => {
                            match res {
                                Ok(_) => {
                                    let ch = channel.load(Ordering::Relaxed);
                                    if sender
                                        .try_send_audio(ch, Bytes::copy_from_slice(&buf))
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                                Err(e) => {
                                    debug!(
                                        channel = channel.load(Ordering::Relaxed),
                                        "PipeWire audio capture ended: {e}"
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
                        break;
                    }
                }
            }
        }
    });
}

/// Ensure a dedicated virtual microphone sink (`PICO_Headset_Mic`) exists in PipeWire-Pulse
/// so HMD microphone audio never routes to the physical speakers (preventing echo loops)
/// and appears as an input source (`PICO_Headset_Mic.monitor`) to Linux apps & VRChat.
async fn ensure_virtual_mic_sink() -> Option<String> {
    let sink_name = "PICO_Headset_Mic";
    // Check if already loaded
    if let Ok(out) = Command::new("pactl")
        .args(["list", "short", "sinks"])
        .output()
        .await
    {
        if String::from_utf8_lossy(&out.stdout).contains(sink_name) {
            return Some(sink_name.to_string());
        }
    }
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
    if out.status.success() {
        info!("created PipeWire virtual mic sink PICO_Headset_Mic");
        Some(sink_name.to_string())
    } else {
        None
    }
}

/// Spawn headset microphone receiver (HMD mic -> isolated PipeWire virtual mic sink).
pub fn spawn_audio_receiver(
    mut rx: mpsc::Receiver<Bytes>,
    mut stop_rx: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        // Only play HMD mic audio into our isolated virtual mic sink (never default PC speakers!)
        let mut proc_opt = if let Some(target_sink) = ensure_virtual_mic_sink().await {
            let child = Command::new("pw-cat")
                .args([
                    "--playback",
                    "--raw",
                    "--format=s16",
                    "--rate=48000",
                    "--channels=2",
                    "--latency=10ms",
                    "--media-name=PICO-Headset-Mic",
                    "--target",
                    &target_sink,
                    "-P",
                    "node.dont-reconnect=true",
                    "-",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn();

            match child {
                Ok(p) => {
                    info!(target = %target_sink, "started isolated PipeWire virtual mic receiver");
                    Some(p)
                }
                Err(e) => {
                    debug!("pw-cat playback unavailable ({e}); discarding HMD mic PCM");
                    None
                }
            }
        } else {
            debug!("virtual mic sink unavailable; discarding HMD mic PCM to avoid speaker feedback");
            None
        };
        let mut stdin_opt = proc_opt.as_mut().and_then(|p| p.stdin.take());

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
                            if let Some(stdin) = stdin_opt.as_mut() {
                                if stdin.write_all(&pcm).await.is_err() {
                                    stdin_opt = None;
                                }
                            }
                        }
                        None => break,
                    }
                }
                _ = tokio::time::sleep(Duration::from_secs(30)) => {}
            }
        }
        if let Some(mut p) = proc_opt {
            let _ = p.kill().await;
        }
    });
}
