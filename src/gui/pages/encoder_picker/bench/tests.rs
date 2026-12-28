use pico_connect_linux::desktop::benchmark::{self, Missing, Report};
use pico_connect_linux::media::encoder_probe::EncoderChoice;
use tokio::sync::oneshot;

use super::dialog::detail_tooltip_rows;
use super::matrix::build_matrix;
use super::super::{DeviceChoices, EncoderBackend, Event, Format, Gui, VideoCodecType};
use super::{Bench, Job, can_sample, finish, is_svt_hevc, start, streaming};

#[test]
fn matrix_rows_pivot_hardware_vertically_and_formats_horizontally() {
    let s = Gui::new(true);
    let columns = Format::ALL.to_vec();
    let active = Job {
        routed: true,
        id: None,
        backend: EncoderBackend::Auto,
        format: Format::ALL[1],
        qsv_low_power: None,
    };
    let devices = vec![
        DeviceChoices {
            id: Some("intel".into()),
            label: "Intel UHD".into(),
            desktop_vulkan: None,
            encoders: vec![
                EncoderChoice {
                    backend: EncoderBackend::Qsv,
                    formats: Format::ALL.to_vec(),
                },
                EncoderChoice {
                    backend: EncoderBackend::Vpl,
                    formats: Format::ALL.to_vec(),
                },
                EncoderChoice {
                    backend: EncoderBackend::Vaapi,
                    formats: Format::ALL[..3].to_vec(),
                },
            ],
        },
        DeviceChoices {
            id: Some("nv".into()),
            label: "NVIDIA RTX".into(),
            desktop_vulkan: Some(true),
            encoders: vec![EncoderChoice {
                backend: EncoderBackend::Nvenc,
                formats: Format::ALL.to_vec(),
            }],
        },
        DeviceChoices {
            id: None,
            label: "CPU".into(),
            desktop_vulkan: None,
            encoders: vec![EncoderChoice {
                backend: EncoderBackend::Software,
                formats: Format::ALL.to_vec(),
            }],
        },
    ];
    let sections = build_matrix(&s, active, &devices, &columns);
    assert_eq!(sections.len(), 4);
    assert!(sections[0].0.is_none());
    assert_eq!(sections[0].1.len(), 1);
    assert!(sections[0].1[0].cells[0].is_none());
    assert!(sections[0].1[0].cells[1].as_ref().is_some_and(|j| j.routed));

    let intel_rows = &sections[1].1;
    assert_eq!(intel_rows.len(), 5);
    // QSV VDENC: H.264/HEVC/HEVC 10-bit = Some(true), AV1 = None
    assert_eq!(intel_rows[0].label, "Intel QSV · VDENC 高效能");
    assert!(intel_rows[0].accent_label);
    assert!(intel_rows[0].cells[0..3].iter().all(|c| c.as_ref().is_some_and(|j| j.qsv_low_power == Some(true))));
    assert!(intel_rows[0].cells[3].is_none());
    // QSV Standard: H.264/HEVC/HEVC 10-bit = Some(false), AV1 = None qsv_low_power
    assert_eq!(intel_rows[1].label, "Intel QSV · 标准管线");
    assert!(intel_rows[1].cells[0..3].iter().all(|c| c.as_ref().is_some_and(|j| j.qsv_low_power == Some(false))));
    assert!(intel_rows[1].cells[3].as_ref().is_some_and(|j| j.qsv_low_power.is_none()));
    // VPL split matches QSV
    assert_eq!(intel_rows[2].label, "Intel VPL · VDENC 高效能");
    assert_eq!(intel_rows[3].label, "Intel VPL · 标准管线");
    assert!(intel_rows[2].cells[3].is_none());
    assert!(intel_rows[3].cells[3].as_ref().is_some_and(|j| j.qsv_low_power.is_none()));
    // VA-API: 3 supported, AV1 empty
    assert_eq!(intel_rows[4].label, "VA-API");
    assert!(intel_rows[4].cells[0..3].iter().all(Option::is_some));
    assert!(intel_rows[4].cells[3].is_none());

    let nv_rows = &sections[2].1;
    assert_eq!(nv_rows.len(), 1);
    assert_eq!(nv_rows[0].label, "NVENC");
    assert!(nv_rows[0].cells.iter().all(Option::is_some));

    let cpu_rows = &sections[3].1;
    assert_eq!(cpu_rows.len(), 1);
    assert_eq!(cpu_rows[0].label, "软件编码");
    assert_eq!(cpu_rows[0].subtitle.as_deref(), Some("x264 · x265 · aom"));
    assert!(cpu_rows[0].cells.iter().all(Option::is_some));
}

#[test]
fn compare_all_excludes_svt_hevc_and_marks_warning() {
    let s = Gui::new(true);
    let columns = Format::ALL.to_vec();
    let active = Job {
        routed: true,
        id: None,
        backend: EncoderBackend::Auto,
        format: Format::ALL[0],
        qsv_low_power: None,
    };
    let devices = vec![DeviceChoices {
        id: None,
        label: "CPU".into(),
        desktop_vulkan: None,
        encoders: vec![
            EncoderChoice {
                backend: EncoderBackend::Software,
                formats: Format::ALL.to_vec(),
            },
            EncoderChoice {
                backend: EncoderBackend::Svt,
                formats: Format::ALL[1..4].to_vec(),
            },
        ],
    }];
    let sections = build_matrix(&s, active, &devices, &columns);
    let cpu_rows = &sections[1].1;
    assert_eq!(cpu_rows.len(), 2);
    assert_eq!(cpu_rows[0].label, "软件编码");
    assert_eq!(cpu_rows[0].subtitle.as_deref(), Some("x264 · x265 · aom"));
    assert_eq!(cpu_rows[1].label, "Intel SVT");
    assert!(cpu_rows[1].warn_subtitle);
    assert!(cpu_rows[1].subtitle.as_deref().unwrap().contains("2.3"));
    assert!(cpu_rows[1].subtitle.as_deref().unwrap().contains("SVT-AV1"));
    let all_jobs: Vec<_> = sections
        .into_iter()
        .flat_map(|(_, rows)| rows)
        .flat_map(|r| r.cells)
        .flatten()
        .filter(|j| !j.routed)
        .collect();
    let compare_all: Vec<_> = all_jobs.iter().filter(|j| !is_svt_hevc(j)).collect();
    assert!(all_jobs.iter().any(is_svt_hevc));
    assert!(compare_all.iter().all(|j| !is_svt_hevc(j)));
    assert!(
        compare_all
            .iter()
            .any(|j| j.backend == EncoderBackend::Svt && j.format.codec == VideoCodecType::KAv1)
    );
    assert_eq!(compare_all.len(), 5);
}

#[test]
fn detail_tooltip_rows_formats_header_and_per_display_samples() {
    let s = Gui::new(true);
    let job = Job {
        routed: false,
        id: Some("0000:00:02.0".into()),
        backend: EncoderBackend::Vpl,
        format: Format::ALL[1],
        qsv_low_power: Some(true),
    };
    let report = Report {
        seconds: 4.0,
        samples: vec![
            benchmark::Sample {
                output: "eDP-1".into(),
                route: "Vpl (VDENC) HEVC".into(),
                size: (2560, 1600),
                target: 60,
                frames: Ok(240),
            },
            benchmark::Sample {
                output: "DP-1".into(),
                route: "Vpl (VDENC) HEVC".into(),
                size: (1920, 1080),
                target: 60,
                frames: Err(Missing::NoFrames),
            },
        ],
    };
    let rows = detail_tooltip_rows(&s, &job, &report);
    assert_eq!(rows.len(), 3);
    assert!(rows[0].contains("Σ 60.0 FPS · 1/2"), "{rows:?}");
    assert!(rows[1].contains("eDP-1 (2560×1600 @ 60)") && rows[1].contains("60.0 FPS · 240 帧"), "{rows:?}");
    assert!(rows[2].contains("DP-1 (1920×1080 @ 60)") && rows[2].contains("未收到完整帧"), "{rows:?}");
}

#[test]
fn queued_benchmark_items_can_be_cancelled_individually() {
    let job = |format, lp| Job {
        routed: false,
        id: Some("intel".into()),
        backend: EncoderBackend::Qsv,
        format,
        qsv_low_power: lp,
    };
    let j1 = job(Format::ALL[0], Some(true));
    let j2 = job(Format::ALL[0], Some(false));
    let j3 = job(Format::ALL[1], Some(true));
    let mut b = Bench {
        current: Some(j1.clone()),
        queue: [j2.clone(), j3.clone()].into(),
        total: 3,
        ..Default::default()
    };
    assert!(!b.cancel_queued(&j1));
    assert_eq!(b.total, 3);
    assert!(b.cancel_queued(&j2));
    assert_eq!(b.total, 2);
    assert!(b.current.as_ref() == Some(&j1));
    assert!(b.queue.iter().collect::<Vec<_>>() == vec![&j3]);
    assert!(!b.cancel_queued(&j2));
    assert_eq!(b.total, 2);
}

#[test]
fn incoming_stream_cancels_current_and_pending_samples() {
    let mut s = Gui::new(true);
    crate::demo::fill(&mut s);
    s.open = Some("encoder-benchmark");
    let job = Job {
        routed: true,
        id: None,
        backend: EncoderBackend::Software,
        format: Format::ALL[0],
        qsv_low_power: None,
    };
    let (tx, mut rx) = oneshot::channel();
    let b = &mut s.encoder_picker.bench;
    b.current = Some(job.clone());
    b.queue.push_back(job);
    b.cancel = Some(tx);
    crate::pages::encoder_picker::stop_if_inactive(&mut s);
    assert!(rx.try_recv().is_ok());
    finish(&mut s, None);
    assert!(!s.encoder_picker.bench.busy());
    assert!(s.encoder_picker.bench.results.is_empty());
}

#[test]
fn late_result_cannot_advance_when_runtime_is_already_streaming() {
    let mut s = Gui::new(true);
    crate::demo::fill(&mut s);
    s.open = Some("encoder-benchmark");
    s.demo = false;
    *s.core.status.write().unwrap() = std::mem::take(&mut s.st);
    assert!(!streaming(&s.st)); // stale frame, live runtime is busy
    assert!(!can_sample(&s));
    let job = Job {
        routed: true,
        id: None,
        backend: EncoderBackend::Software,
        format: Format::ALL[0],
        qsv_low_power: None,
    };
    let (tx, mut rx) = oneshot::channel();
    let b = &mut s.encoder_picker.bench;
    b.current = Some(job.clone());
    b.queue.push_back(job);
    b.cancel = Some(tx);
    finish(
        &mut s,
        Some(Report {
            samples: vec![],
            seconds: 4.0,
        }),
    );
    assert!(rx.try_recv().is_ok());
    let b = &s.encoder_picker.bench;
    assert!(!b.busy() && b.queue.is_empty() && b.results.is_empty());
}

#[test]
#[ignore = "requires a consenting desktop session and FFmpeg with libx264 and libx265"]
fn live_serial_queue_and_stop() {
    let mut s = Gui::new(true);
    s.demo = false;
    s.open = Some("encoder-benchmark");
    let jobs: Vec<_> = Format::ALL[..2]
        .iter()
        .map(|&format| Job {
            routed: false,
            id: None,
            backend: EncoderBackend::Software,
            format,
            qsv_low_power: None,
        })
        .collect();
    let receive = |s: &mut Gui| {
        let Event::EncoderSpeed(result) = s
            .core
            .rx
            .recv_timeout(std::time::Duration::from_secs(25))
            .unwrap()
        else {
            panic!("unexpected event")
        };
        finish(s, result);
    };
    start(&mut s, jobs.clone());
    start(&mut s, jobs.clone());
    assert_eq!(s.encoder_picker.bench.queue.len(), 1);
    for job in &jobs {
        assert!(s.encoder_picker.bench.current.as_ref() == Some(job));
        receive(&mut s);
    }
    assert!(!s.encoder_picker.bench.busy());
    let results = s.encoder_picker.bench.results.clone();
    assert_eq!(results.len(), 2);
    assert!(
        results
            .iter()
            .all(|(_, report)| report.as_ref().is_some_and(|r| r.rates().1 > 0.))
    );
    start(&mut s, jobs);
    s.encoder_picker.bench.stop();
    receive(&mut s);
    assert!(!s.encoder_picker.bench.busy());
    assert!(s.encoder_picker.bench.results == results);
}
