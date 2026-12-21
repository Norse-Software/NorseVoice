//! Per-file and batch export reports with human-readable table formatting.

use std::fmt;
use std::path::{Path, PathBuf};

use crate::export::ExportOutcome;
use crate::lossless::PcmDepth;
use crate::presets::Format;
use crate::take::ExportedItem;

/// Per-file export report with path, part/track label, audio metadata, and loudness summary.
#[derive(Debug, Clone, PartialEq)]
pub struct ExportFileReport {
    /// Destination file path.
    pub path: PathBuf,
    /// Human-readable part/track label (for example `"01 Intro"`, `"01 Intro - TX1"`, or `"Mix"`).
    pub label: String,
    /// Part name (empty for whole take or an unnamed first part).
    pub part_name: String,
    /// Track name (empty for a summed mix).
    pub track_name: String,
    /// 1-based part index (`Some` in per-part exports, `None` for whole take).
    pub part_index: Option<usize>,
    /// Exported duration in seconds.
    pub duration_secs: f64,
    /// Output sample rate in Hz.
    pub sample_rate: u32,
    /// Output channel count.
    pub channels: u16,
    /// Exported frame count (before any codec delay).
    pub frames: usize,
    /// Written file size in bytes.
    pub bytes: u64,
    /// Output codec/container format.
    pub format: Format,
    /// Measured integrated loudness before normalisation (or of the exported audio
    /// when normalisation is disabled), in LUFS.
    pub measured_lufs: Option<f64>,
    /// Measured true peak before normalisation (or of the exported audio when
    /// normalisation is disabled), in dBTP.
    pub measured_true_peak_dbtp: Option<f64>,
    /// Target integrated loudness in LUFS, when normalised.
    pub target_lufs: Option<f64>,
    /// Target true-peak ceiling in dBTP, when normalised.
    pub target_ceiling_dbtp: Option<f64>,
    /// Gain change applied in dB (`target - measured`), when normalised.
    pub change_db: Option<f64>,
    /// True if the look-ahead peak limiter engaged during normalisation.
    pub limited: bool,
    /// Resulting integrated loudness after normalisation, in LUFS.
    pub result_lufs: Option<f64>,
    /// Resulting true peak after normalisation, in dBTP.
    pub result_true_peak_dbtp: Option<f64>,
    /// Whether the result met the loudness target and ceiling, when normalised.
    pub meets_target: Option<bool>,
}

impl ExportFileReport {
    /// Build a report from a take [`ExportedItem`].
    pub fn from_item(item: &ExportedItem) -> Self {
        Self::from_outcome(
            item.part_index,
            &item.part_name,
            &item.track_name,
            &item.outcome,
        )
    }

    /// Build a report from explicit part/track context and an [`ExportOutcome`].
    pub fn from_outcome(
        part_index: Option<usize>,
        part_name: &str,
        track_name: &str,
        outcome: &ExportOutcome,
    ) -> Self {
        let label = build_label(part_index, part_name, track_name, &outcome.path);
        Self::from_parts(
            label,
            part_name.to_owned(),
            track_name.to_owned(),
            part_index,
            outcome,
        )
    }

    /// Build a report from a single-file [`ExportOutcome`] and a caller-provided label.
    ///
    /// When `label` is blank, the file stem (or `"Mix"`) is used.
    pub fn from_single_outcome(label: &str, outcome: &ExportOutcome) -> Self {
        let resolved = if label.trim().is_empty() {
            fallback_label(&outcome.path)
        } else {
            label.trim().to_owned()
        };
        Self::from_parts(resolved, String::new(), String::new(), None, outcome)
    }

    fn from_parts(
        label: String,
        part_name: String,
        track_name: String,
        part_index: Option<usize>,
        outcome: &ExportOutcome,
    ) -> Self {
        let (
            measured_lufs,
            measured_true_peak_dbtp,
            target_lufs,
            target_ceiling_dbtp,
            change_db,
            limited,
            result_lufs,
            result_true_peak_dbtp,
            meets_target,
        ) = match outcome.loudness {
            Some(rep) => (
                Some(rep.measured_lufs),
                Some(rep.measured_true_peak_dbtp),
                Some(rep.target_lufs),
                Some(rep.ceiling_dbtp),
                Some(rep.change_db),
                rep.limited,
                Some(rep.result_lufs),
                Some(rep.result_true_peak_dbtp),
                Some(rep.meets_target),
            ),
            None => (
                outcome.measured.map(|m| m.lufs),
                outcome.measured.map(|m| m.true_peak_dbtp),
                None,
                None,
                None,
                false,
                outcome.measured.map(|m| m.lufs),
                outcome.measured.map(|m| m.true_peak_dbtp),
                None,
            ),
        };

        Self {
            path: outcome.path.clone(),
            label,
            part_name,
            track_name,
            part_index,
            duration_secs: outcome.duration_secs(),
            sample_rate: outcome.sample_rate,
            channels: outcome.channels,
            frames: outcome.frames,
            bytes: outcome.bytes,
            format: outcome.format,
            measured_lufs,
            measured_true_peak_dbtp,
            target_lufs,
            target_ceiling_dbtp,
            change_db,
            limited,
            result_lufs,
            result_true_peak_dbtp,
            meets_target,
        }
    }

    /// Format this single-file report as a readable multi-line summary.
    pub fn format_report(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("{}: {}\n", self.label, self.path.display()));
        out.push_str(&format!(
            "  Format:   {} ({} Hz, {} ch, {}, {})\n",
            format_codec(self.format),
            self.sample_rate,
            self.channels,
            format_duration(self.duration_secs),
            format_bytes(self.bytes)
        ));
        out.push_str(&format!(
            "  Measured: {}\n",
            format_loudness_pair(self.measured_lufs, self.measured_true_peak_dbtp)
        ));
        out.push_str(&format!(
            "  Target:   {}\n",
            format_loudness_pair(self.target_lufs, self.target_ceiling_dbtp)
        ));
        out.push_str(&format!(
            "  Change:   {}\n",
            format_change(self.change_db, self.limited)
        ));
        if self.target_lufs.is_some() {
            let status = match self.meets_target {
                Some(true) => "meets target",
                Some(false) => "off target",
                None => "—",
            };
            out.push_str(&format!(
                "  Result:   {} ({status})\n",
                format_loudness_pair(self.result_lufs, self.result_true_peak_dbtp)
            ));
        }
        out
    }
}

impl fmt::Display for ExportFileReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.format_report())
    }
}

/// Aggregated export report across all files produced by a take export batch.
#[derive(Debug, Clone, PartialEq)]
pub struct ExportBatchReport {
    /// Per-file reports in export order.
    pub files: Vec<ExportFileReport>,
    /// Total exported audio duration across all files, in seconds.
    pub total_duration_secs: f64,
    /// Total bytes written across all files.
    pub total_bytes: u64,
}

impl ExportBatchReport {
    /// Construct a batch report from exported take items.
    pub fn from_items(items: &[ExportedItem]) -> Self {
        let files: Vec<ExportFileReport> = items.iter().map(ExportFileReport::from_item).collect();
        Self::from_files(files)
    }

    /// Construct a batch report from pre-built [`ExportFileReport`] entries.
    pub fn from_files(files: Vec<ExportFileReport>) -> Self {
        let total_duration_secs = files.iter().map(|f| f.duration_secs).sum();
        let total_bytes = files.iter().map(|f| f.bytes).sum();
        Self {
            files,
            total_duration_secs,
            total_bytes,
        }
    }

    /// Format a human-readable summary and aligned table covering every exported file.
    pub fn format_report(&self) -> String {
        if self.files.is_empty() {
            return "Exported 0 files.\n".to_owned();
        }

        let file_word = if self.files.len() == 1 {
            "file"
        } else {
            "files"
        };
        let mut out = format!(
            "Exported {} {file_word} ({}, {}):\n",
            self.files.len(),
            format_duration(self.total_duration_secs),
            format_bytes(self.total_bytes),
        );

        let headers = [
            "Label", "Duration", "Rate", "Format", "Measured", "Target", "Change", "Path",
        ];
        let rows: Vec<[String; 8]> = self
            .files
            .iter()
            .map(|f| {
                [
                    f.label.clone(),
                    format_duration(f.duration_secs),
                    format!("{} Hz", f.sample_rate),
                    format_codec(f.format),
                    format_loudness_pair(f.measured_lufs, f.measured_true_peak_dbtp),
                    format_loudness_pair(f.target_lufs, f.target_ceiling_dbtp),
                    format_change(f.change_db, f.limited),
                    f.path.display().to_string(),
                ]
            })
            .collect();

        let mut widths = [0usize; 8];
        for (col, h) in headers.iter().enumerate() {
            widths[col] = h.chars().count();
        }
        for row in &rows {
            for (col, cell) in row.iter().enumerate() {
                widths[col] = widths[col].max(cell.chars().count());
            }
        }

        write_table_row(&mut out, &headers.map(str::to_owned), &widths);
        let dividers = widths.map(|w| "-".repeat(w));
        write_table_row(&mut out, &dividers, &widths);
        for row in &rows {
            write_table_row(&mut out, row, &widths);
        }
        out
    }
}

impl fmt::Display for ExportBatchReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.format_report())
    }
}

fn write_table_row(out: &mut String, cells: &[String; 8], widths: &[usize; 8]) {
    for (idx, (cell, &width)) in cells.iter().zip(widths.iter()).enumerate() {
        if idx > 0 {
            out.push_str("  ");
        }
        if idx + 1 == cells.len() {
            // Leave the final path column unpadded to avoid trailing whitespace.
            out.push_str(cell);
        } else {
            let len = cell.chars().count();
            out.push_str(cell);
            for _ in len..width {
                out.push(' ');
            }
        }
    }
    out.push('\n');
}

fn build_label(
    part_index: Option<usize>,
    part_name: &str,
    track_name: &str,
    path: &Path,
) -> String {
    let part_clean = part_name.trim();
    let track_clean = track_name.trim();
    match (part_index, part_clean.is_empty(), track_clean.is_empty()) {
        (Some(n), false, false) => format!("{n:02} {part_clean} - {track_clean}"),
        (Some(n), true, false) => format!("{n:02} Part {n} - {track_clean}"),
        (Some(n), false, true) => format!("{n:02} {part_clean}"),
        (Some(n), true, true) => format!("{n:02} Part {n}"),
        (None, false, false) => format!("{part_clean} - {track_clean}"),
        (None, true, false) => track_clean.to_owned(),
        (None, false, true) => part_clean.to_owned(),
        (None, true, true) => fallback_label(path),
    }
}

fn fallback_label(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Mix")
        .to_owned()
}

fn format_codec(format: Format) -> String {
    match format {
        Format::Wav(d) => format!("WAV {}", format_depth(d)),
        Format::Bwf(d) => format!("BWF {}", format_depth(d)),
        Format::Aiff(d) => format!("AIFF {}", format_depth(d)),
        Format::Caf(d) => format!("CAF {}", format_depth(d)),
        Format::Flac { bits } => format!("FLAC {bits}-bit"),
        Format::Alac => "ALAC 16-bit".to_owned(),
        Format::Mp3 { kbps } => format!("MP3 {kbps}k"),
        Format::Opus { kbps } => format!("Opus {kbps}k"),
        Format::Vorbis { kbps } => format!("Vorbis {kbps}k"),
        Format::Aac { kbps } => format!("AAC {kbps}k"),
    }
}

fn format_depth(depth: PcmDepth) -> &'static str {
    match depth {
        PcmDepth::Int16 => "16-bit",
        PcmDepth::Int24 => "24-bit",
        PcmDepth::Float32 => "32f",
    }
}

fn format_duration(secs: f64) -> String {
    let total_cs = if secs.is_finite() && secs > 0.0 {
        (secs * 100.0).round() as u64
    } else {
        0
    };
    let cs = total_cs % 100;
    let total_s = total_cs / 100;
    let s = total_s % 60;
    let total_m = total_s / 60;
    let m = total_m % 60;
    let h = total_m / 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}.{cs:02}")
    } else {
        format!("{m}:{s:02}.{cs:02}")
    }
}

fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GiB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

fn normalize_zero(v: f64) -> f64 {
    if v == 0.0 { 0.0 } else { v }
}

fn format_lufs(v: f64) -> String {
    if v.is_finite() {
        format!("{:.1} LUFS", normalize_zero(v))
    } else {
        "-inf LUFS".to_owned()
    }
}

fn format_dbtp(v: f64) -> String {
    if v.is_finite() {
        format!("{:.1} dBTP", normalize_zero(v))
    } else {
        "-inf dBTP".to_owned()
    }
}

fn format_loudness_pair(lufs: Option<f64>, dbtp: Option<f64>) -> String {
    match (lufs, dbtp) {
        (Some(l), Some(tp)) => format!("{} / {}", format_lufs(l), format_dbtp(tp)),
        (Some(l), None) => format_lufs(l),
        (None, Some(tp)) => format_dbtp(tp),
        (None, None) => "—".to_owned(),
    }
}

fn format_change(change_db: Option<f64>, limited: bool) -> String {
    let Some(db) = change_db else {
        return "—".to_owned();
    };
    let clean = normalize_zero(db);
    let base = if !clean.is_finite() {
        "0.0 dB".to_owned()
    } else if clean > 0.0 {
        format!("+{clean:.1} dB")
    } else {
        format!("{clean:.1} dB")
    };
    if limited {
        format!("{base} (limited)")
    } else {
        base
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loudness::{LoudnessReport, Measurement};

    fn sample_outcome(path: &str, normalised: bool, limited: bool) -> ExportOutcome {
        ExportOutcome {
            path: PathBuf::from(path),
            bytes: 192_044,
            sample_rate: 48_000,
            channels: 1,
            frames: 96_000,
            format: Format::Wav(PcmDepth::Int24),
            measured: Some(Measurement {
                lufs: -26.0,
                true_peak_dbtp: -5.5,
            }),
            loudness: if normalised {
                Some(LoudnessReport {
                    measured_lufs: -26.0,
                    measured_true_peak_dbtp: -5.5,
                    target_lufs: -16.0,
                    ceiling_dbtp: -1.0,
                    change_db: 10.0,
                    limited,
                    result_lufs: -16.0,
                    result_true_peak_dbtp: -1.0,
                    meets_target: true,
                })
            } else {
                None
            },
        }
    }

    #[test]
    fn format_report_includes_all_fields_for_normalised_and_raw_files() {
        let f1 = ExportFileReport::from_outcome(
            Some(1),
            "Intro",
            "TX1",
            &sample_outcome("/out/01 Intro - TX1.wav", true, true),
        );
        let f2 = ExportFileReport::from_outcome(
            Some(2),
            "Outro",
            "",
            &sample_outcome("/out/02 Outro.wav", false, false),
        );
        let batch = ExportBatchReport::from_files(vec![f1, f2]);
        assert!((batch.total_duration_secs - 4.0).abs() < 1e-9);
        assert_eq!(batch.total_bytes, 384_088);

        let text = batch.format_report();
        assert!(
            text.contains("Exported 2 files (0:04.00, 375.1 KiB):"),
            "{text}"
        );
        assert!(text.contains("01 Intro - TX1"), "{text}");
        assert!(text.contains("02 Outro"), "{text}");
        assert!(text.contains("48000 Hz"), "{text}");
        assert!(text.contains("WAV 24-bit"), "{text}");
        assert!(text.contains("-26.0 LUFS / -5.5 dBTP"), "{text}");
        assert!(text.contains("-16.0 LUFS / -1.0 dBTP"), "{text}");
        assert!(text.contains("+10.0 dB (limited)"), "{text}");
        assert!(text.contains("/out/01 Intro - TX1.wav"), "{text}");
        assert!(text.contains("/out/02 Outro.wav"), "{text}");
        assert!(text.contains("—"), "{text}");
    }

    #[test]
    fn format_report_handles_silence_and_empty_batch() {
        let empty = ExportBatchReport::from_files(Vec::new());
        assert_eq!(empty.format_report(), "Exported 0 files.\n");

        let silent = ExportOutcome {
            path: PathBuf::from("/out/silent.wav"),
            bytes: 44,
            sample_rate: 48_000,
            channels: 1,
            frames: 48_000,
            format: Format::Wav(PcmDepth::Int16),
            measured: Some(Measurement {
                lufs: f64::NEG_INFINITY,
                true_peak_dbtp: f64::NEG_INFINITY,
            }),
            loudness: Some(LoudnessReport {
                measured_lufs: f64::NEG_INFINITY,
                measured_true_peak_dbtp: f64::NEG_INFINITY,
                target_lufs: -14.0,
                ceiling_dbtp: -1.0,
                change_db: 0.0,
                limited: false,
                result_lufs: f64::NEG_INFINITY,
                result_true_peak_dbtp: f64::NEG_INFINITY,
                meets_target: false,
            }),
        };
        let rep = silent.to_report("");
        assert_eq!(rep.label, "silent");
        let single_text = rep.format_report();
        assert!(
            single_text.contains("-inf LUFS / -inf dBTP"),
            "{single_text}"
        );
        assert!(
            single_text.contains("-14.0 LUFS / -1.0 dBTP"),
            "{single_text}"
        );
        assert!(single_text.contains("0.0 dB"), "{single_text}");
        assert!(single_text.contains("off target"), "{single_text}");
    }
}
