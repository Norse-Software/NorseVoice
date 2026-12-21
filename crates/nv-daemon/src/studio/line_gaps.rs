//! "Clean gaps between lines" (D17.47, 18 Dec 2026: the breath before a line and the click
//! of Next line are heard when listening back). The service reads the take's line takes (where
//! the teleprompter changed lines), finds the speech around each change in the primary track
//! ([`nv_clean::plan_line_gaps`]) and makes the stretch in between a pause of room tone:
//!
//! * a preview lists the gaps and what is left as is, and changes nothing;
//! * applying is one undo step: room tone silences on every track but the soundboard's, and cuts
//!   with `why = "line-gap"`. The raw files are never touched. Room tone is captured first when
//!   the take has none (`room-tone.wav`, like Fill room tone).
//!
//! A take without teleprompter lines is refused with a plain answer (Tighten pauses is the tool
//! for those).

use super::*;
use nv_clean::{LineGapConfig, LineGapPlan, LineSpan, plan_line_gaps};
use nv_ipc::{LINE_GAP_PAUSE_MS, LINE_GAPS_SUMMARY_ID};

/// What to call a line take: "line 3", or "line 3 (take 2)" when it was read more than once.
fn line_name(group: &LineTakesGroup, take: &LineTake) -> String {
    let n = group.line_index + 1;
    if group.takes.len() > 1 {
        format!("line {n} (take {})", take.take_no)
    } else {
        format!("line {n}")
    }
}

/// The line takes of a take as spans for the planner.
pub(super) fn line_spans(groups: &[LineTakesGroup]) -> Vec<LineSpan> {
    groups
        .iter()
        .flat_map(|g| {
            g.takes
                .iter()
                .filter(|t| t.from_frame < t.to_frame)
                .map(move |t| LineSpan {
                    from: t.from_frame,
                    to: t.to_frame,
                    name: line_name(g, t),
                })
        })
        .collect()
}

fn secs(frames: u64, rate: u32) -> f64 {
    frames as f64 / f64::from(rate.max(1))
}

/// The findings for a plan: `g1`.. per gap, `u1`.. per line change left, and the summary.
pub(super) fn plan_findings(plan: &LineGapPlan, skip: &[usize]) -> Vec<StudioFinding> {
    let rate = plan.sample_rate;
    let mut out: Vec<StudioFinding> = Vec::new();
    for (i, g) in plan.gaps.iter().enumerate() {
        let removed = g.removed_frames();
        let detail = if removed > 0 {
            format!(
                "{}: {:.2} s becomes {:.2} s of room tone (removes {:.2} s)",
                capitalize(&g.place()),
                secs(g.was_frames, rate),
                secs(g.kept_frames, rate),
                secs(removed, rate)
            )
        } else {
            format!(
                "{}: {:.2} s becomes room tone (short already)",
                capitalize(&g.place()),
                secs(g.was_frames, rate)
            )
        };
        let skipped = if skip.contains(&i) { " (skipped)" } else { "" };
        out.push(StudioFinding {
            id: format!("g{}", i + 1),
            from_frame: g.from,
            to_frame: g.to,
            strength_db: None,
            detail: format!("{detail}{skipped}"),
        });
    }
    for (i, u) in plan.unsure.iter().enumerate() {
        out.push(StudioFinding {
            id: format!("u{}", i + 1),
            from_frame: u.at,
            to_frame: u.at,
            strength_db: None,
            detail: u.reason.clone(),
        });
    }
    let n = plan.gaps.len() - skip.iter().filter(|&&i| i < plan.gaps.len()).count();
    let gaps = if n == 1 { "gap" } else { "gaps" };
    let mut summary = format!(
        "{n} {gaps}, {:.1} s removed (pause {:.2} s)",
        secs(plan.removed_frames(skip), rate),
        f64::from(plan.pause_ms) / 1000.0
    );
    match plan.unsure.len() {
        0 => {}
        1 => summary.push_str("; 1 line change left as is"),
        k => summary.push_str(&format!("; {k} line changes left as is")),
    }
    out.push(StudioFinding {
        id: LINE_GAPS_SUMMARY_ID.to_owned(),
        from_frame: 0,
        to_frame: 0,
        strength_db: None,
        detail: summary,
    });
    out
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// Gap indexes from `g1`-style ids (others are ignored).
fn skip_indexes(ids: &[String]) -> Vec<usize> {
    ids.iter()
        .filter_map(|id| id.strip_prefix('g')?.parse::<usize>().ok())
        .filter_map(|n| n.checked_sub(1))
        .collect()
}

/// Checks `pause_ms`.
pub(super) fn check_pause(pause_ms: u32) -> Result<(), String> {
    let (lo, hi) = LINE_GAP_PAUSE_MS;
    if (lo..=hi).contains(&pause_ms) {
        Ok(())
    } else {
        Err(format!("pause_ms must be {lo} to {hi} ms, not {pause_ms}."))
    }
}

impl Service {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn studio_clean_line_gaps(
        &self,
        take: &str,
        prep: &PreparedAnalysis,
        pause_ms: u32,
        preview: bool,
        skip_ids: &[String],
        by: StudioCaller,
        expect_version: Option<u64>,
        cancel: &CleanCancelToken,
        progress: Option<&Arc<AnalysisProgressSink>>,
    ) -> Result<StudioAnalysisResult, AnalysisFail> {
        check_pause(pause_ms).map_err(AnalysisFail::Error)?;
        let dir = &prep.dir;
        let summary = &prep.summary;
        let groups = load_line_takes_groups(dir).map_err(AnalysisFail::Error)?;
        let lines = line_spans(&groups);
        if lines.is_empty() {
            return Err(AnalysisFail::Error(
                "This take has no teleprompter lines, so there are no line changes to clean. \
                 Tighten pauses shortens long pauses in any recording."
                    .into(),
            ));
        }
        let report = |f: f32| {
            if let Some(p) = progress {
                p.report(f);
            }
        };
        report(0.05);
        let audio = AudioBuf::read_wav(&prep.wav_path)
            .map_err(|e| AnalysisFail::Error(format!("Could not read the take's audio: {e}")))?;
        if cancel.is_cancelled() {
            return Err(AnalysisFail::Cancelled);
        }
        report(0.25);
        let edits = EditList::open(dir, summary.rate)
            .map_err(|e| AnalysisFail::Error(format!("Could not open edit list: {e}")))?;
        let cuts: Vec<(u64, u64)> = edits.state().cuts.iter().map(|c| (c.from, c.to)).collect();
        let rate = summary.rate.max(1);
        let protected: Vec<(u64, u64)> = nv_record::read_soundboard_hits(dir)
            .iter()
            .filter(|h| !h.removed)
            .map(|h| {
                let end = h
                    .end_frame
                    .unwrap_or(h.frame + u64::from(rate) * 10)
                    .max(h.frame + 1);
                (h.frame, end)
            })
            .collect();
        let plan = plan_line_gaps(
            &audio.samples,
            audio.channels,
            audio.sample_rate,
            &lines,
            &cuts,
            &protected,
            &LineGapConfig { pause_ms },
            Some(cancel),
        )
        .map_err(|e| match e {
            nv_clean::CleanError::Cancelled => AnalysisFail::Cancelled,
            e => AnalysisFail::Error(e.to_string()),
        })?;
        drop(audio);
        report(0.8);
        if !plan.speech_found {
            return Err(AnalysisFail::Error(
                "Couldn't find speech in this take, so nothing was changed.".into(),
            ));
        }
        let skip = skip_indexes(skip_ids);
        let mut findings = plan_findings(&plan, &skip);

        let applied = if preview {
            None
        } else {
            if !dir.join(ROOM_TONE_FILE).is_file() {
                let captured = self.studio_analyse_room_tone(
                    take,
                    dir,
                    summary,
                    &prep.track_name,
                    &prep.wav_path,
                    None,
                    false,
                    true,
                    by,
                    None,
                    cancel,
                    None,
                )?;
                findings.extend(captured.findings);
            }
            let tracks: Vec<&str> = summary
                .tracks
                .iter()
                .filter(|t| t.exists)
                .filter(|t| t.file != nv_record::SOUNDBOARD_TRACK_FILE && t.name != "Soundboard")
                .map(|t| t.name.as_str())
                .collect();
            let existing: Vec<(String, u64, u64)> = edits
                .state()
                .silences
                .iter()
                .map(|s| (s.track.clone(), s.from, s.to))
                .collect();
            let ops = plan.ops(&tracks, &existing, &skip);
            if cancel.is_cancelled() {
                return Err(AnalysisFail::Cancelled);
            }
            if ops.is_empty() {
                None
            } else {
                let mut edits = EditList::open(dir, summary.rate)
                    .map_err(|e| AnalysisFail::Error(format!("Could not open edit list: {e}")))?;
                let now = lock(&self.studio().state).clock.now();
                match edits.apply_with_tool(
                    to_record_caller(by),
                    "Clean gaps between lines",
                    Some("clean-line-gaps"),
                    &ops,
                    expect_version,
                    now,
                ) {
                    Ok(app) => {
                        Some(self.finish_edit_applied(take, dir, &edits, summary.frames, app))
                    }
                    Err(e) => {
                        return Err(AnalysisFail::Response(Box::new(edit_error_response(e))));
                    }
                }
            }
        };
        report(1.0);
        Ok(StudioAnalysisResult {
            take: take.to_owned(),
            findings,
            loudness: None,
            target_check: None,
            suggested_params: Vec::new(),
            applied,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skip_ids_name_gaps_only() {
        let ids = ["g2", "u1", "g10", "gx", "g0"].map(String::from);
        assert_eq!(skip_indexes(&ids), vec![1, 9]);
    }

    #[test]
    fn line_names_say_the_take_when_read_twice() {
        let take = |no, from, to| LineTake {
            take_no: no,
            from_frame: from,
            to_frame: to,
            duration_secs: 0.0,
            chosen: no == 2,
        };
        let groups = vec![
            LineTakesGroup {
                line_id: "L-1".into(),
                line_index: 0,
                text: "One".into(),
                takes: vec![take(1, 0, 100)],
            },
            LineTakesGroup {
                line_id: "L-2".into(),
                line_index: 1,
                text: "Two".into(),
                takes: vec![take(1, 100, 200), take(2, 200, 300), take(3, 300, 300)],
            },
        ];
        let names: Vec<String> = line_spans(&groups).into_iter().map(|l| l.name).collect();
        assert_eq!(names, ["line 1", "line 2 (take 1)", "line 2 (take 2)"]);
    }

    #[test]
    fn pause_range_is_checked() {
        assert!(check_pause(500).is_ok());
        assert!(check_pause(100).is_err());
        assert!(check_pause(2000).is_err());
    }
}
