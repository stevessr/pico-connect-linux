use super::*;

// No B frames: a returned AU must belong to the oldest outstanding input.
// Keep the original channel, IDR contract and capture time across EAGAIN.
// Rebinding or requesting recovery invalidates *older* delayed outputs.
#[derive(Clone, Copy, Debug)]
pub(super) struct Submission {
    pub(super) pts: i64,
    pub(super) channel: u8,
    pub(super) idr: bool,
    pub(super) captured_at: Instant,
}

#[derive(Default)]
pub(super) struct PacketOrder {
    pub(super) next: i64,
    pub(super) pending: std::collections::VecDeque<Submission>,
    pub(super) recovery: Option<(u8, i64)>,
}

impl PacketOrder {
    pub(super) fn submit(&mut self, channel: u8, idr: bool, captured_at: Instant) -> Result<()> {
        ensure!(self.pending.len() <= 8, "QSV exceeded eight buffered inputs");
        let pts = self.next;
        self.next += 1;
        // Repeated network feedback must not move the barrier indefinitely.
        if idr && self.recovery.is_none_or(|(ch, _)| ch != channel) {
            self.recovery = Some((channel, pts));
        }
        self.pending.push_back(Submission { pts, channel, idr, captured_at });
        Ok(())
    }

    pub(super) fn complete(&mut self, pts: i64, key: bool) -> Result<Option<Submission>> {
        let input = self.pending.pop_front().context("unexpected QSV packet")?;
        ensure!(pts == input.pts, "QSV packet PTS mismatch: expected {}, got {pts}", input.pts);
        if let Some((_, first)) = self.recovery {
            if pts < first {
                return Ok(None);
            }
            self.recovery = None;
        }
        ensure!(!input.idr || key, "QSV did not honor forced IDR at PTS {pts}");
        Ok(Some(input))
    }
}

pub(super) struct EncodeJob {
    pub(super) captured_at: Instant,
    pub(super) surface: Option<QsvSurface>,
    pub(super) channel: u8,
    pub(super) idr: bool,
    pub(super) fps: u32,
    pub(super) vpp_us: u64,
}

pub(super) struct EncodeDone {
    pub(super) submission: Option<Submission>,
    pub(super) channel: u8,
    pub(super) accepted: bool,
    pub(super) produced: bool,
    pub(super) stopped: bool,
    pub(super) encode_us: u64,
    pub(super) vpp_us: u64,
    pub(super) finished_at: Instant,
}

pub(super) struct Pipeline {
    pub(super) jobs: Option<std::sync::mpsc::SyncSender<EncodeJob>>,
    pub(super) done: std::sync::mpsc::Receiver<Result<EncodeDone>>,
    pub(super) thread: Option<std::thread::JoinHandle<u32>>,
    pub(super) fallback_index: u32,
}

impl Pipeline {
    pub(super) fn start(
        encoder: &Encoder,
        sender: PeerSender,
        channel: Arc<AtomicU8>,
        stop: watch::Receiver<bool>,
        package: VideoPacketFormat,
        codec: VideoCodecType,
        initial_index: u32,
    ) -> Result<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel::<EncodeJob>(1);
        let (done_tx, done) = std::sync::mpsc::channel();
        let raw_addr = encoder.raw as usize;
        let thread = std::thread::Builder::new()
            .name("pico-qsv-encode".into())
            .spawn(move || {
                crate::thread_sched::configure_realtime_media_thread("qsv-encode");
                let ptr = raw_addr as *mut c_void;
                let mut frame_index = initial_index;
                let mut order = PacketOrder::default();
                let mut pkt_slab = bytes::BytesMut::with_capacity(DESKTOP_AU_SLAB_BYTES);
                while let Ok(job) = rx.recv() {
                    let start = Instant::now();
                    let mut error = [0; 256];
                    let mut data = std::ptr::null();
                    if let Err(err) = order.submit(job.channel, job.idr, job.captured_at) {
                        let _ = done_tx.send(Err(err));
                        break;
                    }
                    let mut pts = -1;
                    let raw_surface = job.surface.map_or(std::ptr::null_mut(), QsvSurface::into_raw);
                    let n = unsafe {
                        pico_qsv_encode(
                            ptr,
                            raw_surface,
                            i32::from(job.idr),
                            &mut data,
                            &mut pts,
                            error.as_mut_ptr(),
                        )
                    };
                    let encode_us = start.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
                    if n < 0 {
                        let msg = unsafe { CStr::from_ptr(error.as_ptr()) }
                            .to_string_lossy()
                            .into_owned();
                        let _ = done_tx.send(Err(anyhow::anyhow!("{msg}")));
                        break;
                    }
                    let mut done = EncodeDone {
                        submission: None,
                        channel: job.channel,
                        accepted: false,
                        produced: false,
                        stopped: *stop.borrow() || stop.has_changed().is_err(),
                        encode_us,
                        vpp_us: job.vpp_us,
                        finished_at: Instant::now(),
                    };
                    if n > 0 && !done.stopped {
                        if data.is_null() || n > 16 * 1024 * 1024 {
                            let _ = done_tx.send(Err(anyhow::anyhow!("invalid QSV packet")));
                            break;
                        }
                        let au = unsafe { std::slice::from_raw_parts(data, n as usize) };
                        let keyframe = is_desktop_keyframe_au(codec, au);
                        match order.complete(pts, keyframe) {
                            Err(err) => {
                                let _ = done_tx.send(Err(err));
                                break;
                            }
                            Ok(None) => debug!(pts, "discarding pre-recovery QSV packet"),
                            Ok(Some(input)) => {
                                done.submission = Some(input);
                                done.channel = input.channel;
                                done.produced = true;
                                if channel.load(Ordering::Acquire) == input.channel {
                                    let pkt = package_desktop_au_slice_timed_into(
                                        &mut pkt_slab,
                                        package,
                                        frame_index,
                                        au,
                                        encode_us,
                                    );
                                    frame_index = frame_index.wrapping_add(1);
                                    sender.record_desktop_encode_us(input.channel, encode_us);
                                    done.accepted = sender.try_send_native_desktop_frame(
                                        input.channel, pkt, keyframe, job.fps,
                                    );
                                    tracing::trace!(target: "pico_connect_linux::wire_video",
                                        channel = input.channel, frame_index = frame_index.wrapping_sub(1),
                                        pts, accepted = done.accepted, encode_us,
                                        source_to_admission_us = input.captured_at.elapsed().as_micros() as u64,
                                        "QSV frame admission");
                                }
                            }
                        }
                    }
                    done.finished_at = Instant::now();
                    let stopped = done.stopped;
                    if done_tx.send(Ok(done)).is_err() || stopped {
                        break;
                    }
                }
                frame_index
            })?;
        Ok(Self {
            jobs: Some(tx),
            done,
            thread: Some(thread),
            fallback_index: initial_index,
        })
    }

    pub(super) fn submit(&self, job: EncodeJob) -> Result<()> {
        self.jobs
            .as_ref()
            .context("QSV encode pipeline closed")?
            .send(job)
            .map_err(|_| anyhow::anyhow!("QSV encode worker stopped"))
    }

    pub(super) fn poll(&self) -> Result<Option<EncodeDone>> {
        match self.done.try_recv() {
            Ok(res) => res.map(Some),
            Err(std::sync::mpsc::TryRecvError::Empty) => Ok(None),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                anyhow::bail!("QSV encode worker disconnected")
            }
        }
    }

    pub(super) fn wait_for(&self, budget: Duration) -> Result<Option<EncodeDone>> {
        match self.done.recv_timeout(budget) {
            Ok(res) => res.map(Some),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                anyhow::bail!("QSV encode worker disconnected")
            }
        }
    }

    pub(super) fn wait(&self) -> Result<EncodeDone> {
        self.done
            .recv()
            .map_err(|_| anyhow::anyhow!("QSV encode worker disconnected"))?
    }

    pub(super) fn finish(mut self) -> u32 {
        drop(self.jobs.take());
        if let Some(thread) = self.thread.take() {
            return thread.join().unwrap_or(self.fallback_index);
        }
        self.fallback_index
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        drop(self.jobs.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

