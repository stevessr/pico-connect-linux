//! `<exe> --gst-pipeline [options] <pipeline>`: runs a pipeline described like
//! `gst-launch-1.0`'s, in its own process as before, with a control channel on stdin: each `k`
//! byte sends the encoder a force-key-unit event, so the next frame is an IDR. A keyframe the
//! headset asks for (its decoder dropped a frame and skips everything up to the next keyframe)
//! then costs one frame instead of restarting the pipeline and the PipeWire stream (~300 ms).
//! A line `h<min>,<max>` sets the HDR calibration of the `picokmssrc` named `kms`
//! (`super::kms_src`, registered here) while it runs.

use std::io::Read;

use anyhow::{Context, Result, anyhow};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_video as gst_video;

pub const ARG: &str = "--gst-pipeline";

/// Run the pipeline and exit if this process was started as the helper. Call first in `main`.
pub fn run_if_requested() {
    let mut args = std::env::args();
    if args.nth(1).as_deref() != Some(ARG) {
        return;
    }
    let code = match run(args.collect()) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("gst-pipeline: {e:#}");
            1
        }
    };
    std::process::exit(code);
}

// PipeWire can block during teardown of a failed source. Report the error
// while the parent is still listening, before attempting the NULL transition.
fn report_pipeline_error(e: &gst::message::Error) {
    let detail = format!(
        "{} from {:?} ({:?})",
        e.error(),
        e.src().map(|s| s.path_string()),
        e.debug()
    );
    eprintln!("gst-pipeline: {detail}");
    if super::capture::missing_pipewire_target(&detail) {
        // This is a dedicated subprocess. The OS closes its PipeWire remote.
        std::process::exit(1);
    }
}

fn run(args: Vec<String>) -> Result<()> {
    gst::init().context("gst_init")?;
    super::kms_src::register().context("register picokmssrc")?;
    // gst-launch options (`-q`) come first; the description is the rest.
    let desc: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .skip_while(|a| a.starts_with('-'))
        .collect();
    let pipeline = gst::parse::launchv(&desc).context("parse pipeline")?;
    let bus = pipeline.bus().context("pipeline has no bus")?;
    // A missing PipeWire node can fail synchronously during preroll: report its source and
    // error. Exit without the NULL transition, which can block on a failed PipeWire source.
    if let Err(error) = pipeline.set_state(gst::State::Playing) {
        if let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error])
            && let gst::MessageView::Error(e) = msg.view()
        {
            report_pipeline_error(e);
        }
        return Err(error).context("set pipeline to PLAYING");
    }

    let weak = pipeline.downgrade();
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buf = [0u8; 64];
        let mut control = Control::default();
        while let Ok(n @ 1..) = stdin.read(&mut buf) {
            let (keyframe, hdr) = control.push(&buf[..n]);
            let Some(pipeline) = weak.upgrade() else {
                break;
            };
            if let Some((min, max)) = hdr
                && let Some(bin) = pipeline.downcast_ref::<gst::Bin>()
                && let Some(src) = bin.by_name("kms")
            {
                src.set_property("min-nits", min);
                src.set_property("max-nits", max);
            }
            if !keyframe {
                continue;
            }
            // Upstream events sent to a bin go to its sinks and travel up to the encoder.
            let event = gst_video::UpstreamForceKeyUnitEvent::builder()
                .all_headers(true)
                .build();
            if !pipeline.send_event(event) {
                eprintln!("gst-pipeline: force-key-unit event not handled");
            }
        }
    });

    let result = loop {
        let Some(msg) = bus.timed_pop(gst::ClockTime::NONE) else {
            continue;
        };
        match msg.view() {
            gst::MessageView::Eos(_) => break Ok(()),
            gst::MessageView::Error(e) => {
                report_pipeline_error(e);
                break Err(anyhow!("pipeline failed"));
            }
            _ => {}
        }
    };
    let _ = pipeline.set_state(gst::State::Null);
    result
}

/// Commands on the helper's stdin: `k` alone asks for a keyframe, a line `h<min>,<max>` sets
/// the HDR calibration.
#[derive(Default)]
struct Control {
    line: Option<String>,
}

impl Control {
    /// Whether a keyframe was asked for, and the last calibration in `bytes`.
    fn push(&mut self, bytes: &[u8]) -> (bool, Option<(f32, f32)>) {
        let (mut keyframe, mut hdr) = (false, None);
        for &b in bytes {
            match (&mut self.line, b) {
                (Some(line), b'\n') => {
                    if let Some((lo, hi)) = line.split_once(',')
                        && let (Ok(lo), Ok(hi)) = (lo.trim().parse(), hi.trim().parse())
                    {
                        hdr = Some((lo, hi));
                    }
                    self.line = None;
                }
                (Some(line), b) if line.len() < 64 => line.push(b as char),
                (Some(_), _) => self.line = None,
                (None, b'h') => self.line = Some(String::new()),
                (None, b'k') => keyframe = true,
                (None, _) => {}
            }
        }
        (keyframe, hdr)
    }
}

/// The stdin line that sets the HDR calibration.
pub fn hdr_command(min_nits: f32, max_nits: f32) -> String {
    format!("h{min_nits},{max_nits}\n")
}

/// A command running `args` (gst-launch-1.0 arguments) in the helper.
pub fn command(args: &[String]) -> tokio::process::Command {
    let exe = std::env::current_exe().unwrap_or_else(|_| "pico-connect-linux".into());
    let mut cmd = tokio::process::Command::new(exe);
    cmd.arg(ARG).args(args);
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_reads_keyframes_and_calibration() {
        let mut c = Control::default();
        assert_eq!(c.push(b"k"), (true, None));
        assert_eq!(
            c.push(hdr_command(0.0, 300.0).as_bytes()),
            (false, Some((0.0, 300.0)))
        );
        // Split over reads, with a keyframe in between lines.
        assert_eq!(c.push(b"h5,2"), (false, None));
        assert_eq!(c.push(b"10\nk"), (true, Some((5.0, 210.0))));
        assert_eq!(c.push(b"hjunk\n"), (false, None));
    }
}
