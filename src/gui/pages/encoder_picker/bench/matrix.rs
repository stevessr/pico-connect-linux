use super::Job;
use super::super::{
    DeviceChoices, El, EncoderBackend, Format, Gui, Kit, VideoCodecType, allowed, backend_name,
    software_subtitle,
};

pub(super) const COL_HW: f32 = 204.0;
pub(super) const COL_FMT_MIN: f32 = 116.0;

pub(super) struct MatrixRow {
    pub(super) label: String,
    pub(super) subtitle: Option<String>,
    pub(super) accent_label: bool,
    pub(super) warn_subtitle: bool,
    /// Parallel to the active format columns: `Some(job)` when supported.
    pub(super) cells: Vec<Option<Job>>,
}

pub(super) fn h_divider(k: &Kit) -> El {
    rune::el().w_full().h(1.0).fill(k.c.border_weak)
}

pub(super) fn build_columns(s: &Gui, active_format: Format) -> Vec<Format> {
    let mut columns: Vec<_> = Format::ALL
        .into_iter()
        .filter(|&f| allowed(s, f))
        .collect();
    if columns.is_empty() {
        columns = Format::ALL.to_vec();
    } else if !columns.contains(&active_format) {
        columns.push(active_format);
    }
    columns
}

pub(super) fn build_matrix(
    s: &Gui,
    active: Job,
    devices: &[DeviceChoices],
    columns: &[Format],
) -> Vec<(Option<String>, Vec<MatrixRow>)> {
    let mut sections = Vec::new();
    let routed_cells = columns
        .iter()
        .map(|&col_fmt| (col_fmt == active.format).then(|| active.clone()))
        .collect();
    sections.push((
        None,
        vec![MatrixRow {
            label: s.t("当前分屏路由", "Current routes").to_owned(),
            subtitle: Some(s.t("当前配置", "Active").to_owned()),
            accent_label: false,
            warn_subtitle: false,
            cells: routed_cells,
        }],
    ));
    for device in devices {
        let mut device_rows = Vec::new();
        for enc in &device.encoders {
            let split_intel = matches!(enc.backend, EncoderBackend::Qsv | EncoderBackend::Vpl)
                && enc.formats.iter().any(|&f| {
                    columns.contains(&f)
                        && matches!(f.codec, VideoCodecType::KH264 | VideoCodecType::KH265)
                });
            if split_intel {
                let vdenc_cells = columns
                    .iter()
                    .map(|&col_fmt| {
                        (enc.formats.contains(&col_fmt)
                            && matches!(col_fmt.codec, VideoCodecType::KH264 | VideoCodecType::KH265))
                        .then(|| Job {
                            routed: false,
                            id: device.id.clone(),
                            backend: enc.backend,
                            format: col_fmt,
                            qsv_low_power: Some(true),
                        })
                    })
                    .collect();
                device_rows.push(MatrixRow {
                    label: format!(
                        "{} · {}",
                        backend_name(s, enc.backend),
                        s.t("VDENC 高效能", "VDENC")
                    ),
                    subtitle: None,
                    accent_label: true,
                    warn_subtitle: false,
                    cells: vdenc_cells,
                });
                let std_cells = columns
                    .iter()
                    .map(|&col_fmt| {
                        enc.formats.contains(&col_fmt).then(|| {
                            let qsv_low_power = if matches!(
                                col_fmt.codec,
                                VideoCodecType::KH264 | VideoCodecType::KH265
                            ) {
                                Some(false)
                            } else {
                                None
                            };
                            Job {
                                routed: false,
                                id: device.id.clone(),
                                backend: enc.backend,
                                format: col_fmt,
                                qsv_low_power,
                            }
                        })
                    })
                    .collect();
                device_rows.push(MatrixRow {
                    label: format!(
                        "{} · {}",
                        backend_name(s, enc.backend),
                        s.t("标准管线", "Standard")
                    ),
                    subtitle: None,
                    accent_label: false,
                    warn_subtitle: false,
                    cells: std_cells,
                });
            } else {
                let cells: Vec<_> = columns
                    .iter()
                    .map(|&col_fmt| {
                        enc.formats.contains(&col_fmt).then(|| Job {
                            routed: false,
                            id: device.id.clone(),
                            backend: enc.backend,
                            format: col_fmt,
                            qsv_low_power: None,
                        })
                    })
                    .collect();
                if cells.iter().all(Option::is_none) {
                    continue;
                }
                let (subtitle, warn_subtitle) = match enc.backend {
                    EncoderBackend::Software => (software_subtitle(&enc.formats), false),
                    EncoderBackend::Svt => {
                        let has_hevc = enc.formats.iter().any(|f| f.codec == VideoCodecType::KH265);
                        let has_av1 = enc.formats.iter().any(|f| f.codec == VideoCodecType::KAv1);
                        if has_hevc && has_av1 {
                            (
                                Some(
                                    s.t(
                                        "SVT-HEVC ⚠ 高内存 (~2.3–3.3 GB/路) · SVT-AV1",
                                        "SVT-HEVC ⚠ High RAM (~2.3–3.3 GB/stream) · SVT-AV1",
                                    )
                                    .to_owned(),
                                ),
                                true,
                            )
                        } else if has_hevc {
                            (
                                Some(
                                    s.t(
                                        "SVT-HEVC ⚠ 高内存 (~2.3–3.3 GB/路)",
                                        "SVT-HEVC ⚠ High RAM (~2.3–3.3 GB/stream)",
                                    )
                                    .to_owned(),
                                ),
                                true,
                            )
                        } else {
                            (Some("SVT-AV1".to_owned()), false)
                        }
                    }
                    _ => (None, false),
                };
                device_rows.push(MatrixRow {
                    label: backend_name(s, enc.backend).to_owned(),
                    subtitle,
                    accent_label: false,
                    warn_subtitle,
                    cells,
                });
            }
        }
        if !device_rows.is_empty() {
            sections.push((Some(device.label.clone()), device_rows));
        }
    }
    sections
}

pub(super) fn job_label(s: &Gui, job: &Job) -> String {
    if job.routed {
        return s.t("当前分屏路由", "Current routes").to_owned();
    }
    match job.qsv_low_power {
        Some(true) => format!(
            "{} · {}",
            backend_name(s, job.backend),
            s.t("VDENC 高效能", "VDENC")
        ),
        Some(false) => format!(
            "{} · {}",
            backend_name(s, job.backend),
            s.t("标准管线", "Standard")
        ),
        None => backend_name(s, job.backend).to_owned(),
    }
}
