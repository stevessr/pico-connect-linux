use super::*;

pub(super) enum ChannelRole {
    PicoConnectSwitch,
    VideoKeyframeFeedback { keyframe_tx: mpsc::Sender<()> },
    AudioSpeaker,
    AudioMicReceiver { mic_tx: mpsc::Sender<Bytes> },
    VrEventStream,
}

pub(super) struct PortalDialogGuard {
    pub(super) _inner: crate::runtime::PortalDialogGuard,
}

impl PortalDialogGuard {
    pub(super) fn new(status: Option<Arc<RwLock<RuntimeState>>>) -> Self {
        Self {
            _inner: crate::runtime::PortalDialogGuard::new(status),
        }
    }
}

pub(super) struct PendingDesktopStream {
    pub(super) display_id: String,
    pub(super) stream_id: Vec<u8>,
    pub(super) vch: u8,
    pub(super) tx_ch: Arc<AtomicU8>,
    pub(super) kf_tx: mpsc::Sender<()>,
    pub(super) enc_cfg: VideoEncoderConfig,
    pub(super) pad_right: u32,
    pub(super) input_pad: u32,
    pub(super) kf_rx: mpsc::Receiver<()>,
}

pub(super) struct DeferredStart {
    pub(super) req: StartDisplayStreamingRequest,
    pub(super) reply_req_id: Option<u32>,
    pub(super) channel: u8,
}

pub(super) struct PendingDesktop {
    pub(super) queued: std::collections::VecDeque<DeferredStart>,
    pub(super) request_id: Vec<u8>,
    pub(super) proposal: SessionParam,
    pub(super) deadline: tokio::time::Instant,
    pub(super) demands: Rates,
    pub(super) rates: Rates,
    pub(super) streams: Vec<(String, VideoStream)>,
    pub(super) videos: Vec<PendingDesktopStream>,
    pub(super) audio: Option<PendingAudioStreams>,
    pub(super) event_ch: Option<u8>,
    pub(super) changes: Vec<(String, u32, u32, u32)>,
}

impl PendingDesktop {
    pub(super) fn missing_videos(&self, sp: &SessionParam) -> usize {
        self.videos.iter().filter(|new| !sp.video_streams.iter().any(|v| v.stream_id == new.stream_id)).count()
    }

    // PICO 4 Ultra can return Undef without a Result, but echo BOTH
    // transaction IDs and the desktop descriptor. Fixed-AADT detection is
    // device based; the configured app version need not be "10.6.6".
    pub(super) fn compact_ack(&self, peer: &PeerSession, ack: &SetStreamingSessionParamResponse) -> bool {
        let Some(sp) = &ack.session_param else { return false; };
        if self.videos.is_empty() || self.missing_videos(sp) != 0 {
            return false;
        }
        let correlated = ack.content_type == StreamingContentType::KStreamingContentUndef as i32
            && sp.description == b"desktop"
            && !ack.request_id.is_empty() && ack.request_id == self.request_id
            && !sp.session_id.is_empty() && sp.session_id == self.proposal.session_id;
        let legacy = peer.uses_legacy_protocol()
            && (sp.description.is_empty() || sp.description == b"desktop")
            && (ack.request_id.is_empty() || ack.request_id == self.request_id)
            && (sp.session_id.is_empty() || sp.session_id == self.proposal.session_id);
        correlated || legacy
    }

    pub(super) fn channels(&self, peer: &PeerSession, ack: &SetStreamingSessionParamResponse, extension: bool)
        -> anyhow::Result<HashMap<Vec<u8>, u8>>
    {
        use anyhow::ensure;
        ensure!(tokio::time::Instant::now() < self.deadline, "expired");
        let compact = self.compact_ack(peer, ack);
        let sp = ack.session_param.as_ref().ok_or_else(|| anyhow::anyhow!("missing session"))?;
        let implicit_ok_desktop = ack.result.is_none()
            && ack.content_type == StreamingContentType::KStreamingContentDesktop as i32
            && !ack.request_id.is_empty()
            && ack.request_id == self.request_id
            && !sp.session_id.is_empty()
            && sp.session_id == self.proposal.session_id
            && !self.videos.is_empty()
            && self.missing_videos(sp) == 0;
        ensure!(
            ack.result.as_ref().map_or(compact || implicit_ok_desktop, |r| r.result_code == 0),
            "negative or missing result"
        );
        ensure!(compact || sp.session_id == self.proposal.session_id, "stale session");
        ensure!(compact || sp.video_streams.len() == self.proposal.video_streams.len(), "incomplete video set");
        // The peer may omit unchanged routes. They remain in use. Reserve
        // receive-side control lanes and other content before desktop channels.
        let mut used = std::collections::HashSet::from([CHANNEL_RPC_MAIN]);
        used.extend(peer.remote_switch_channel.or(peer.local_switch_channel));
        used.extend(peer.remote_pdc_channel);
        for (id, (channel, _)) in &peer.video_tx_channels {
            if !peer.desktop_video_streams.values().any(|v| &v.stream_id == id)
                || (compact && self.proposal.video_streams.iter().any(|v| &v.stream_id == id)
                    && !sp.video_streams.iter().any(|v| &v.stream_id == id))
            {
                used.insert(channel.load(Ordering::Relaxed));
            }
        }
        if sp.event_streams.is_empty() {
            used.extend(peer.remote_event_channel);
            used.extend(peer.vr_event_channel);
        } else if let Some(vr) = peer.vr_event_channel {
            if peer.remote_event_channel == Some(vr) {
                // The VR haptics writer still owns this route. Desktop may
                // repeat its shared binding, but cannot move it unilaterally.
                ensure!(sp.event_streams[0].connection_config.as_ref()
                    .is_some_and(|cc| cc.channel == u32::from(vr)), "shared VR event channel moved");
            } else {
                used.insert(vr);
            }
        }
        for (id, tx) in &peer.audio_tx_channels {
            if !sp.audio_streams.iter().any(|a| &a.stream_id == id) {
                used.insert(tx.load(Ordering::Relaxed));
            }
        }
        if let Some((id, ch)) = &peer.remote_mic_channel
            && !sp.audio_streams.iter().any(|a| &a.stream_id == id)
        {
            used.insert(*ch);
        }
        let mut channels = HashMap::new();
        for stream in &sp.video_streams {
            ensure!(self.proposal.video_streams.iter().any(|v| v.stream_id == stream.stream_id),
                "unexpected video ID");
            ensure!(!extension || stream.package_config.as_ref().is_none_or(|pc|
                pc.packet_type == PackageType::KDynamicExtension as i32), "packet format mismatch");
            let cc = stream.connection_config.as_ref().ok_or_else(|| anyhow::anyhow!("missing video binding"))?;
            ensure!(cc.direction == Direction::KReceive as i32 || (compact && cc.direction == 0), "wrong video direction");
            let ch = u8::try_from(cc.channel)?;
            ensure!(ch != 0 && used.insert(ch), "invalid or duplicate channel");
            ensure!(channels.insert(stream.stream_id.clone(), ch).is_none(), "duplicate video ID");
        }
        let mut audio_ids = std::collections::HashSet::new();
        for stream in &sp.audio_streams {
            let local = self.proposal.audio_streams.iter().find(|a| a.stream_id == stream.stream_id)
                .and_then(|a| a.connection_config.as_ref()).ok_or_else(|| anyhow::anyhow!("unknown audio"))?;
            let cc = stream.connection_config.as_ref().ok_or_else(|| anyhow::anyhow!("missing audio binding"))?;
            ensure!(audio_ids.insert(&stream.stream_id), "duplicate audio ID");
            let expected = if local.direction == Direction::KSend as i32 { Direction::KReceive } else { Direction::KSend };
            ensure!(cc.direction == expected as i32 || (compact && cc.direction == 0), "wrong audio direction");
            let ch = u8::try_from(cc.channel)?;
            ensure!(ch != 0 && used.insert(ch), "invalid audio channel");
        }
        if self.audio.is_some() && !compact {
            ensure!(sp.audio_streams.len() == self.proposal.audio_streams.len(), "missing audio streams");
        }
        ensure!(sp.event_streams.len() <= 1, "duplicate event channel");
        if let Some(event) = sp.event_streams.first() {
            ensure!(self.proposal.event_streams.iter().any(|e| e.stream_id == event.stream_id), "unknown event stream");
            let cc = event.connection_config.as_ref().ok_or_else(|| anyhow::anyhow!("missing event binding"))?;
            let ch = u8::try_from(cc.channel)?;
            ensure!((cc.direction == Direction::KSendAndReceive as i32 || (compact && cc.direction == 0)) && ch != 0 && used.insert(ch),
                "invalid event channel");
        } else {
            ensure!(compact || self.event_ch.is_none(), "missing new event channel");
        }
        Ok(channels)
    }
}

pub(super) struct ActiveStreamGroup {
    pub(super) stop_tx: watch::Sender<bool>,
    pub(super) channels: Vec<u8>,
    pub(super) desktop_encoder: Option<crate::transport::tcp::DesktopEncoderObservation>,
}

impl ActiveStreamGroup {
    pub(super) fn stop_desktop(&self) {
        if let Some(encoder) = &self.desktop_encoder {
            encoder.retire();
        }
        let _ = self.stop_tx.send(true);
    }
}

pub(super) struct VrBitrate {
    pub(super) control: AdaptiveBitrate,
    pub(super) initial: u32,
    pub(super) channels: [Arc<AtomicU8>; 2],
    pub(super) bound: [u8; 2],
}

pub(super) struct UsbVrBitrate {
    pub(super) control: UsbBitrateGuard,
    pub(super) channels: [Arc<AtomicU8>; 2],
    pub(super) bound: [u8; 2],
}

pub(super) struct AddVirtualDisplayDone {
    pub(super) request_id: String,
    pub(super) reply_req_id: Option<u32>,
    pub(super) channel: u8,
    pub(super) res: Result<(DisplayInfo, Option<u32>), String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Control {
    Desktop,
    SteamVr,
}

pub(super) struct PendingPchActivation {
    pub(super) display_id: u64,
    pub(super) deadline: tokio::time::Instant,
}
