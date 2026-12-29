//! Audio streaming matching `ps_engine::AudioSenderDynamic` & `AudioReceiverDynamic`.
//!
//! Verified from `BuildAudioStreamParam` & `AudioSenderDynamic::SendAudioData`:
//! - Format: PCM (`kPcm = 1`), 48000 Hz, 16-bit signed little-endian (`s16le`), 2 channels (stereo).
//! - Wire framing: raw PCM chunks sent directly over the allocated audio channel.
//! - Linux integration:
//!   - PC -> HMD speaker: by default a null sink ("PICO Headset" with
//!     `monitor.channel-volumes=true`) is made the default output while streaming and its monitor
//!     is captured natively via PipeWire (`src/media/native_audio.c`, falling back to `pw-cat`
//!     without native PipeWire), so audio plays only in the headset. With `keep_pc_output` it
//!     instead captures the current default sink's monitor (audio plays on both). Native capture
//!     subscribes to the upstream sink's `SPA_PARAM_Props` and applies any unapplied residual
//!     channel volume/mute smoothly so OS volume and mute work in both modes without double-scaling.
//! - HMD mic -> PC: a virtual `module-null-sink` with `media.class=Audio/Source/Virtual`
//!   ("PICO Headset Microphone"), fed directly by a native PipeWire `pw_stream`
//!   (`src/media/native_audio.c`) backed by a low-latency adaptive jitter buffer.
//!   Earlier `module-pipe-source` devices are automatically migrated in place.
//!   Both devices are pipewire-pulse modules (`pactl`) that are never removed at runtime: they
//!   are created on first use, reused afterwards (also by a restarted server), and only removed
//!   by hand (`manage_devices`). Apps whose device disappears (VRChat under Proton) hang.
//!   Sessions only switch the defaults; previous defaults are restored on stop (and on the next
//!   start if the server died while streaming).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use bytes::Bytes;
use tokio::process::Command;
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::vr::steamvr_bridge::pico_data_dir;

mod devices;
pub use devices::{DeviceAction, DeviceStatus, drain_audio, manage_devices};

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u32 = 2;
pub const AUDIO_SAMPLE_DEPTH: u32 = 16;
/// 10 ms frame = 480 samples * 2 ch * 2 bytes = 1920 bytes
pub const AUDIO_FRAME_BYTES: usize = 1920;

/// PipeWire node names of the virtual headset devices.
pub const HEADSET_SPEAKER_NODE: &str = "pico_headset_speaker";
pub const HEADSET_MIC_NODE: &str = "pico_headset_mic";

// ---- default device switching (refcounted, crash-safe) -------------------------------------

mod mic;
mod native_pw;
mod routing;
mod stream;
#[cfg(test)]
mod tests;

pub(crate) use mic::MIC_INBOX_PACKETS;
pub use routing::recover_audio_routing;
pub use stream::{spawn_audio_receiver, spawn_audio_sender};
use mic::*;
use routing::*;
#[cfg(all(test, native_desktop))]
use stream::forward_speaker;
#[cfg(test)]
use stream::{SpeakerGain, write_mic_pcm};
#[cfg(test)]
use tokio::io::AsyncReadExt;

