//! "Retake chapter" (D17.37, 18 Dec 2026: "go back to retake single chapters ... it must be
//! easy"). A chapter of a stopped take is read again at the end of the same take:
//!
//! * the take is continued (D17.29 rules: the assistant must be confirmed in the app), with an
//!   optional count-in that becomes a `handle` cut, like a new take's (D17.41);
//! * the teleprompter holds only the chapter's lines, from its first, and the recording stops by
//!   itself after the last of them;
//! * the new reading is a part that plays in the chapter's place ([`nv_record::Part::plays_at`]),
//!   so Edited and "One file per chapter" keep the chapter order although the audio is last in the
//!   files;
//! * when every line was read again, the new reading is chosen and the old one is cut as
//!   `chapter-retake` (one undo step); "Use previous reading" chooses it back. Stopped before the
//!   end, the previous reading stays in use and the new one waits in the Chapters list.
//!
//! The raw files and the originals are never touched.

use super::*;
use nv_ipc::{StudioChapter, StudioChapterReading};
use nv_record::{CHAPTER_RETAKE_WHY, ChapterSpan, EditState};
use std::ops::Range;

/// A chapter that is being read again.
#[derive(Clone, Debug)]
pub(super) struct ChapterRetake {
    pub dir: PathBuf,
    /// 1-based chapter number in play order.
    pub chapter: u32,
    /// The chapter's key (raw start of its first reading).
    pub key: u64,
    /// Raw start of the new reading.
    pub at: u64,
    /// The count-in recorded before the first line, in frames.
    pub count_in_frames: u64,
    /// 0-based script line indices of the chapter.
    pub lines: Vec<usize>,
}

/// The edit state with the script's headings as chapters when the take has no chapters of its
/// own, and the boundaries that were added (to be written with the first change).
pub(super) fn with_script_parts(
    state: &EditState,
    sidecar: Option<&ScriptSidecar>,
) -> (EditState, Vec<(u64, String)>) {
    let mut out = state.clone();
    if !state.parts.is_empty() {
        return (out, Vec::new());
    }
    let added = sidecar.map_or_else(Vec::new, ScriptSidecar::section_starts);
    out.parts = added
        .iter()
        .map(|(at, name)| nv_record::Part {
            at: *at,
            name: name.clone(),
            plays_at: None,
        })
        .collect();
    (out, added)
}

/// The script lines of chapter `c` (0-based indices, in script order): the lines under the
/// heading with the chapter's name, or else the lines that were read inside its readings.
pub(super) fn chapter_lines(sidecar: &ScriptSidecar, c: &ChapterSpan) -> Vec<usize> {
    let lines = &sidecar.script.lines;
    let name = c.name.trim();
    let read_inside = |l: &nv_script::ScriptLine| {
        sidecar.take_store.get(&l.id).is_some_and(|g| {
            g.takes
                .iter()
                .any(|t| t.is_usable() && c.readings.iter().any(|r| r.contains(&t.from)))
        })
    };
    if !name.is_empty() {
        // Headings can repeat: take the section that was read in this chapter, else the first.
        let sections: Vec<usize> = sidecar
            .script
            .sections
            .iter()
            .filter(|s| s.title.trim() == name)
            .map(|s| s.index)
            .collect();
        let of = |s: usize| -> Vec<usize> {
            lines
                .iter()
                .filter(|l| l.section_index == Some(s))
                .map(|l| l.index)
                .collect()
        };
        let read = sections.iter().copied().find(|&s| {
            lines
                .iter()
                .any(|l| l.section_index == Some(s) && read_inside(l))
        });
        if let Some(s) = read.or_else(|| sections.first().copied()) {
            let v = of(s);
            if !v.is_empty() {
                return v;
            }
        }
    }
    lines
        .iter()
        .filter(|l| read_inside(l))
        .map(|l| l.index)
        .collect()
}

/// Frames of `r` that are not cut.
fn kept_len(state: &EditState, r: &Range<u64>) -> u64 {
    state.out(r.end) - state.out(r.start)
}

/// What choosing reading `k` of chapter `c` does: the edit ops (one step) and the take chosen
/// for each line read in it.
pub(super) struct ChapterChoice {
    pub ops: Vec<RecordOp>,
    pub picks: Vec<(LineId, u32)>,
}

/// Chooses reading `k` of `c`: the `chapter-retake` and `retake` cuts inside it come back, in it
/// the latest usable take of each line is used and its other takes there are cut as `retake`, and
/// every other reading is cut whole as `chapter-retake`. Other cuts (yours, count-in, pauses) are
/// left as they are.
pub(super) fn chapter_choice(
    state: &EditState,
    store: Option<&TakeStore>,
    c: &ChapterSpan,
    k: usize,
) -> ChapterChoice {
    let mut ops = Vec::new();
    let mut picks = Vec::new();
    let Some(chosen) = c.readings.get(k).cloned() else {
        return ChapterChoice { ops, picks };
    };
    for cut in &state.cuts {
        let ours = cut.why == CHAPTER_RETAKE_WHY || cut.why == nv_script::RETAKE_CUT_WHY;
        if ours && cut.from >= chosen.start && cut.to <= chosen.end {
            ops.push(RecordOp::Restore { id: cut.id.clone() });
        }
    }
    if let Some(store) = store {
        for (id, group) in store.iter() {
            let inside: Vec<&nv_script::LineTake> = group
                .takes
                .iter()
                .filter(|t| t.is_usable() && chosen.contains(&t.from))
                .collect();
            let Some(latest) = inside.iter().max_by_key(|t| t.from) else {
                continue;
            };
            picks.push((id.clone(), latest.take_number));
            for t in &inside {
                let (from, to) = (t.from, t.to.min(chosen.end));
                // A take that overlaps the chosen one (only by a few frames) keeps it whole.
                let to = if from < latest.from {
                    to.min(latest.from)
                } else {
                    to
                };
                if t.take_number != latest.take_number && from < to {
                    ops.push(RecordOp::Cut {
                        from,
                        to,
                        why: nv_script::RETAKE_CUT_WHY.into(),
                    });
                }
            }
        }
    }
    for (j, r) in c.readings.iter().enumerate() {
        if j == k {
            continue;
        }
        let covered = state
            .cuts
            .iter()
            .any(|x| x.why == CHAPTER_RETAKE_WHY && x.from <= r.start && x.to >= r.end);
        if !covered && kept_len(state, r) > 0 {
            ops.push(RecordOp::Cut {
                from: r.start,
                to: r.end,
                why: CHAPTER_RETAKE_WHY.into(),
            });
        }
    }
    ChapterChoice { ops, picks }
}

/// The chapters of a take in play order, for the app, the CLI and MCP.
pub(super) fn list_chapters(
    state: &EditState,
    sidecar: Option<&ScriptSidecar>,
    total: u64,
    rate: u32,
) -> Vec<StudioChapter> {
    let rate_f = f64::from(rate.max(1));
    let mut at = 0;
    state
        .chapters(total)
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let len: u64 = c.readings.iter().map(|r| kept_len(state, r)).sum();
            let from = at;
            at += len;
            let name = c.name.trim();
            StudioChapter {
                number: i as u32 + 1,
                name: if name.is_empty() {
                    format!("Chapter {}", i + 1)
                } else {
                    name.to_owned()
                },
                from_frame: from,
                to_frame: at,
                duration_secs: len as f64 / rate_f,
                readings: c
                    .readings
                    .iter()
                    .enumerate()
                    .map(|(j, r)| StudioChapterReading {
                        number: j as u32 + 1,
                        from_frame: r.start,
                        to_frame: r.end,
                        duration_secs: (r.end - r.start) as f64 / rate_f,
                        in_use: kept_len(state, r) > 0,
                    })
                    .collect(),
                lines: sidecar.map_or_else(Vec::new, |s| {
                    chapter_lines(s, c).into_iter().map(|i| i + 1).collect()
                }),
            }
        })
        .collect()
}

impl StudioState {
    /// After a chapter retake stops: the count-in becomes a `handle` cut, and the new reading is
    /// chosen when every line of the chapter was read in it. Returns `false` when no chapter
    /// retake was running for `dir` (the caller then cuts the unused line takes as usual).
    pub(super) fn finish_chapter_retake(&mut self, dir: &Path, total: u64) -> bool {
        let Some(r) = self.chapter_retake.take() else {
            return false;
        };
        if r.dir != dir {
            return false;
        }
        if let Some(p) = self.prompter.as_mut() {
            let all: Vec<usize> = (0..p.script().lines.len()).collect();
            p.set_line_queue(all, true);
        }
        if let Err(e) = self.finish_chapter_retake_edits(&r, total) {
            self.notes.push(format!(
                "The new reading of chapter {} was kept, but it could not be chosen ({e}). Choose \
                 it in Chapters.",
                r.chapter
            ));
        }
        true
    }

    fn finish_chapter_retake_edits(&mut self, r: &ChapterRetake, total: u64) -> Result<(), String> {
        let dir = r.dir.as_path();
        let mut journal = Journal::read(dir).map_err(|e| e.to_string())?;
        let mut edits = EditList::open(dir, journal.rate).map_err(|e| e.to_string())?;
        let before = edits.version();
        let now = self.clock.now();
        let by = RecordCaller::User;
        if total <= r.at {
            // Nothing was recorded: the empty boundary goes again.
            if edits.state().parts.iter().any(|p| p.at == r.at) {
                edits
                    .apply(
                        by,
                        &format!("Retake chapter {}: nothing recorded", r.chapter),
                        &[RecordOp::RemovePart { at: r.at }],
                        None,
                        now,
                    )
                    .map_err(|e| e.to_string())?;
            }
        } else {
            if r.count_in_frames > 0 {
                let to = (r.at + r.count_in_frames).min(total);
                edits
                    .apply_with_tool(
                        by,
                        "Count-in",
                        Some("count-in"),
                        &[RecordOp::Cut {
                            from: r.at,
                            to,
                            why: "handle".into(),
                        }],
                        None,
                        now,
                    )
                    .map_err(|e| e.to_string())?;
            }
            let store = self.script_sidecar.as_ref().map(|s| &s.take_store);
            let complete = store.is_some_and(|store| {
                let script = &self.script_sidecar.as_ref().expect("store").script;
                r.lines.iter().all(|&i| {
                    script.lines.get(i).is_some_and(|l| {
                        store.get(&l.id).is_some_and(|g| {
                            g.takes.iter().any(|t| t.is_usable() && t.from >= r.at)
                        })
                    })
                })
            });
            let chapters = edits.state().chapters(total);
            let found = chapters.iter().find(|c| c.key == r.key).and_then(|c| {
                let new = c.readings.iter().position(|x| x.start == r.at)?;
                Some((c, new))
            });
            if let Some((c, new)) = found {
                // Stopped before the end: the previous reading stays, the new one waits.
                let k = if complete {
                    new
                } else {
                    c.readings
                        .iter()
                        .enumerate()
                        .filter(|(j, x)| *j != new && kept_len(edits.state(), x) > 0)
                        .map(|(j, _)| j)
                        .next_back()
                        .unwrap_or(new)
                };
                let choice = chapter_choice(edits.state(), store, c, k);
                let label = if k == new {
                    format!("Use the new reading of chapter {}", r.chapter)
                } else {
                    format!("Keep the previous reading of chapter {}", r.chapter)
                };
                if !choice.ops.is_empty() {
                    edits
                        .apply_with_tool(by, &label, Some("retake-chapter"), &choice.ops, None, now)
                        .map_err(|e| e.to_string())?;
                }
                if let Some(sidecar) = self.script_sidecar.as_mut() {
                    for (id, n) in &choice.picks {
                        let _ = sidecar.take_store.select_take(id, *n);
                    }
                    let saved = sidecar.save_takes_to_take_dir(dir);
                    note_line_takes_saved(&mut self.notes, saved);
                }
                if !complete {
                    self.notes.push(format!(
                        "The retake of chapter {} stopped before its last line, so the previous \
                         reading is still used. Choose the new one in Chapters if you want it.",
                        r.chapter
                    ));
                }
            }
        }
        // The take was stopped with these edits: it can be continued as before.
        if journal.edits_version == Some(before) {
            journal.edits_version = Some(edits.version());
            journal.write(dir).map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

impl Service {
    pub(super) fn studio_list_chapters(&self, take: &str) -> Response {
        let dir = match lock(&self.studio().state).resolve_take_dir(take) {
            Ok(d) => d,
            Err(msg) => return err(msg),
        };
        let summary = match inspect_take(&dir) {
            Ok(s) => s,
            Err(e) => return err(format!("Could not read take {take:?}: {e}")),
        };
        let edits = match EditList::open(&dir, summary.rate) {
            Ok(e) => e,
            Err(e) => return err(format!("Could not open edit list: {e}")),
        };
        let sidecar = load_take_script(&dir).ok().flatten();
        let (state, _) = with_script_parts(edits.state(), sidecar.as_ref());
        Response::StudioChapters {
            take: take.to_owned(),
            chapters: list_chapters(&state, sidecar.as_ref(), summary.frames, summary.rate),
        }
    }

    pub(super) fn studio_choose_chapter_reading(
        &self,
        take: &str,
        chapter: u32,
        reading: u32,
        by: StudioCaller,
        expect_version: Option<u64>,
    ) -> Response {
        let (dir, rate, total) = match self.editable_take(take) {
            Ok(v) => v,
            Err(msg) => return err(msg),
        };
        let mut edits = match EditList::open(&dir, rate) {
            Ok(e) => e,
            Err(e) => return err(format!("Could not open edit list: {e}")),
        };
        if let Some(expected) = expect_version
            && edits.version() != expected
        {
            return edit_error_response(nv_record::Error::VersionMismatch {
                expected,
                actual: edits.version(),
            });
        }
        let mut sidecar = load_take_script(&dir).ok().flatten();
        let chapters = edits.state().chapters(total);
        let Some(c) = chapter
            .checked_sub(1)
            .and_then(|i| chapters.get(i as usize))
        else {
            return err(format!(
                "There is no chapter {chapter}; the take has {} chapters.",
                chapters.len()
            ));
        };
        let Some(k) = reading
            .checked_sub(1)
            .map(|k| k as usize)
            .filter(|&k| k < c.readings.len())
        else {
            return err(format!(
                "Chapter {chapter} has {} readings; there is no reading {reading}.",
                c.readings.len()
            ));
        };
        let choice = chapter_choice(edits.state(), sidecar.as_ref().map(|s| &s.take_store), c, k);
        let label = format!("Use reading {reading} of chapter {chapter}");
        if choice.ops.is_empty() {
            let step = edits.history().last().map_or(0, |s| s.id);
            return Response::StudioEditApplied {
                take: take.to_owned(),
                applied: StudioEditApplied {
                    version: edits.version(),
                    step,
                    by,
                    label,
                    edited_frames: edits.edited_len(total),
                },
            };
        }
        let now = lock(&self.studio().state).clock.now();
        let applied = match edits.apply_with_tool(
            to_record_caller(by),
            &label,
            Some("choose-chapter-reading"),
            &choice.ops,
            expect_version,
            now,
        ) {
            Ok(a) => a,
            Err(e) => return edit_error_response(e),
        };
        if let Some(s) = sidecar.as_mut() {
            for (id, n) in &choice.picks {
                let _ = s.take_store.select_take(id, *n);
            }
            if let Err(e) = s.save_takes_to_take_dir(&dir) {
                return err(format!("Could not save script sidecar: {e}"));
            }
        }
        self.finish_edit_response(take, &dir, &edits, total, applied)
    }

    pub(super) fn studio_retake_chapter(
        &self,
        take: String,
        chapter: u32,
        count_in_secs: Option<f32>,
        by: StudioCaller,
        confirm_token: Option<String>,
    ) -> Response {
        let expected = PendingAction::RetakeChapter {
            take: take.clone(),
            chapter,
            count_in_secs,
        };
        let auth = lock(&self.studio().state).authorize_caller_action(
            by,
            confirm_token.as_deref(),
            &expected,
            "retake a chapter",
        );
        if let Err(msg) = auth {
            self.sentinel().record_confirmed(false, Source::App);
            return err(msg);
        }
        match self.execute_retake_chapter(&take, chapter, count_in_secs) {
            Ok((status, summary)) => {
                if let Some(summary) = summary {
                    self.broadcast(&Event::StudioTakeChanged {
                        take: Box::new(summary),
                    });
                }
                self.broadcast(&Event::StudioTransportChanged {
                    status: Box::new(status.clone()),
                });
                Response::StudioTransport { status }
            }
            Err(msg) => err(msg),
        }
    }

    pub(super) fn studio_request_retake_chapter(
        &self,
        take: String,
        chapter: u32,
        count_in_secs: Option<f32>,
        client: &str,
    ) -> Response {
        let (pending, all_pending, expired) = {
            let mut st = lock(&self.studio().state);
            let expired = st.prune_expired_pending();
            if st.pending.len() >= MAX_PENDING_CONFIRMATIONS {
                let remaining = st.active_pending();
                drop(st);
                self.emit_expired_pending(expired, &remaining);
                return err(format!(
                    "Too many pending confirmation requests ({MAX_PENDING_CONFIRMATIONS} active); \
                     confirm or reject existing requests in the app first."
                ));
            }
            if !matches!(
                st.active_transport_state(),
                TransportState::Idle | TransportState::Stopped
            ) {
                drop(st);
                self.emit_expired_pending(expired, &[]);
                return err("Cannot retake a chapter while a recording is open.");
            }
            let dir = match st.resolve_take_dir(&take) {
                Ok(d) => d,
                Err(msg) => return err(msg),
            };
            let name = match prepare_retake(&dir, chapter) {
                Ok(p) => p.name,
                Err(msg) => return err(msg),
            };
            let summary =
                format!("The assistant asks to read chapter {chapter} (\"{name}\") again.");
            let entry = Self::push_pending(
                &mut st,
                PendingAction::RetakeChapter {
                    take,
                    chapter,
                    count_in_secs,
                },
                StudioCaller::Agent,
                client,
                summary,
            );
            (entry, st.active_pending(), expired)
        };
        self.sync_pending_timer();
        self.emit_expired_pending(expired, &all_pending);
        self.broadcast(&Event::StudioPendingChanged {
            pending: all_pending,
        });
        Response::StudioPending { pending }
    }

    /// Continues `take` to read `chapter` again (see the module docs).
    pub(super) fn execute_retake_chapter(
        &self,
        take: &str,
        chapter: u32,
        count_in_secs: Option<f32>,
    ) -> Result<(StudioStatus, Option<StudioTakeSummary>), String> {
        let dir = {
            let st = lock(&self.studio().state);
            if !matches!(
                st.active_transport_state(),
                TransportState::Idle | TransportState::Stopped
            ) {
                return Err("Stop the recording before retaking a chapter.".into());
            }
            st.resolve_take_dir(take)?
        };
        let prep = prepare_retake(&dir, chapter)?;
        let count_in = count_in_secs.unwrap_or(0.0);
        let count_in = if count_in.is_finite() {
            count_in.clamp(0.0, 10.0)
        } else {
            0.0
        };
        let mut edits = EditList::open(&dir, prep.rate).map_err(|e| e.to_string())?;
        let now = lock(&self.studio().state).clock.now();
        let label = format!("Retake chapter {chapter} \"{}\"", prep.name);
        edits
            .apply_with_tool(
                RecordCaller::User,
                &label,
                Some("retake-chapter"),
                &prep.ops,
                None,
                now,
            )
            .map_err(|e| format!("Could not mark the retake: {e}"))?;
        {
            let mut st = lock(&self.studio().state);
            let cfg = PrompterConfig::default()
                .with_mode(st.prompter_mode)
                .with_fixed_wpm(st.prompter_wpm)
                .with_pause_at_end_of_script(true);
            let prompter =
                Prompter::with_line_queue(prep.sidecar.script.clone(), prep.lines.clone(), cfg);
            st.line_take_counters.clear();
            for (id, group) in prep.sidecar.take_store.iter() {
                st.line_take_counters
                    .insert(id.clone(), group.takes.len() as u32);
            }
            st.script_sidecar = Some(prep.sidecar);
            st.prompter = Some(prompter);
            st.script_source_path = None;
            st.prompter_missing_only = false;
            st.prompter_visible = true;
            st.chapter_retake = Some(ChapterRetake {
                dir: dir.clone(),
                chapter,
                key: prep.key,
                at: prep.at,
                count_in_frames: (f64::from(count_in) * f64::from(prep.rate)) as u64,
                lines: prep.lines,
            });
        }
        match self.execute_continue_take(take, true) {
            Ok(res) => {
                if count_in > 0.0 {
                    let mut st = lock(&self.studio().state);
                    st.count_in_until = Some(Instant::now() + Duration::from_secs_f32(count_in));
                    st.prompter_last_tick = None;
                }
                self.sync_count_in_timer();
                let state = lock(&self.studio().state).prompter_state();
                self.broadcast(&Event::StudioPrompterChanged {
                    state: Box::new(state),
                });
                let status = match self.studio_status() {
                    Response::StudioStatus { status } => status,
                    _ => res.0,
                };
                Ok((status, res.1))
            }
            Err(msg) => {
                {
                    let mut st = lock(&self.studio().state);
                    st.chapter_retake = None;
                    if let Some(p) = st.prompter.as_mut() {
                        let all: Vec<usize> = (0..p.script().lines.len()).collect();
                        p.set_line_queue(all, true);
                    }
                }
                // The boundary goes again, so the take is as it was.
                if let Ok(mut e) = EditList::open(&dir, prep.rate) {
                    let _ = e.undo(None);
                }
                Err(msg)
            }
        }
    }
}

/// What a chapter retake needs, read before anything changes.
pub(super) struct RetakePrep {
    pub rate: u32,
    pub name: String,
    pub key: u64,
    pub at: u64,
    pub lines: Vec<usize>,
    pub ops: Vec<RecordOp>,
    pub sidecar: ScriptSidecar,
}

pub(super) fn prepare_retake(dir: &Path, chapter: u32) -> Result<RetakePrep, String> {
    let journal = Journal::read(dir).map_err(|e| format!("Could not read the take: {e}"))?;
    if !matches!(journal.state, TakeState::Complete | TakeState::Recovered) {
        return Err("Only a stopped or recovered take can have a chapter read again.".into());
    }
    let sidecar = load_take_script(dir)?.ok_or_else(|| {
        "This take has no teleprompter script, so there are no chapter lines to read again."
            .to_owned()
    })?;
    let edits = EditList::open(dir, journal.rate).map_err(|e| e.to_string())?;
    let at = nv_script::journal_total_frames(&journal);
    if at == 0 {
        return Err("The take is empty.".into());
    }
    let (state, added) = with_script_parts(edits.state(), Some(&sidecar));
    let chapters = state.chapters(at);
    if chapters.len() < 2 && state.parts.is_empty() {
        return Err(
            "The take has no chapters. Add them with \"Add chapters from script\" or headings in \
             the script."
                .into(),
        );
    }
    let c = chapter
        .checked_sub(1)
        .and_then(|i| chapters.get(i as usize))
        .ok_or_else(|| {
            format!(
                "There is no chapter {chapter}; the take has {} chapters.",
                chapters.len()
            )
        })?;
    let lines = chapter_lines(&sidecar, c);
    if lines.is_empty() {
        return Err(format!("Chapter {chapter} has no script lines to read."));
    }
    let mut ops: Vec<RecordOp> = added
        .iter()
        .map(|(at, name)| RecordOp::Split {
            at: *at,
            name: name.clone(),
        })
        .collect();
    if let Some(p) = state.parts.iter().find(|p| p.at == at) {
        if p.plays_at.is_some() && added.is_empty() {
            // An earlier retake that recorded nothing.
            ops.push(RecordOp::RemovePart { at });
        } else {
            return Err("A chapter starts at the very end of the take; remove it first.".into());
        }
    }
    let name = c.name.trim();
    let name = if name.is_empty() {
        format!("Chapter {chapter}")
    } else {
        name.to_owned()
    };
    ops.push(RecordOp::SplitRetake {
        at,
        name: c.name.clone(),
        plays_at: c.key,
    });
    Ok(RetakePrep {
        rate: journal.rate,
        name,
        key: c.key,
        at,
        lines,
        ops,
        sidecar,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cut(id: &str, from: u64, to: u64, why: &str) -> nv_record::Cut {
        nv_record::Cut {
            id: id.into(),
            from,
            to,
            why: why.into(),
            by: RecordCaller::User,
            step: 1,
        }
    }

    fn part(at: u64, name: &str, plays_at: Option<u64>) -> nv_record::Part {
        nv_record::Part {
            at,
            name: name.into(),
            plays_at,
        }
    }

    /// One, Two at 1000, Three at 2000; Two read again at 3000.
    fn state() -> EditState {
        EditState {
            parts: vec![
                part(0, "One", None),
                part(1000, "Two", None),
                part(2000, "Three", None),
                part(3000, "Two", Some(1000)),
            ],
            ..EditState::default()
        }
    }

    #[test]
    fn choosing_a_reading_cuts_the_others_and_brings_it_back() {
        let s = state();
        let c = &s.chapters(4000)[1];
        assert_eq!(c.readings, vec![1000..2000, 3000..4000]);
        let new = chapter_choice(&s, None, c, 1);
        assert_eq!(
            new.ops,
            vec![RecordOp::Cut {
                from: 1000,
                to: 2000,
                why: CHAPTER_RETAKE_WHY.into()
            }]
        );
        // Back to the first reading: its chapter cut is restored, the new one is cut.
        let mut s2 = s.clone();
        s2.cuts = vec![
            cut("c1", 1000, 2000, CHAPTER_RETAKE_WHY),
            cut("c2", 3000, 3100, "handle"),
        ];
        let old = chapter_choice(&s2, None, &s2.chapters(4000)[1], 0);
        assert_eq!(
            old.ops,
            vec![
                RecordOp::Restore { id: "c1".into() },
                RecordOp::Cut {
                    from: 3000,
                    to: 4000,
                    why: CHAPTER_RETAKE_WHY.into()
                }
            ],
            "the count-in cut stays"
        );
    }

    #[test]
    fn the_list_is_in_play_order_with_edited_times() {
        let mut s = state();
        s.cuts = vec![cut("c1", 1000, 2000, CHAPTER_RETAKE_WHY)];
        let list = list_chapters(&s, None, 4000, 1000);
        let names: Vec<&str> = list.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["One", "Two", "Three"]);
        assert_eq!((list[1].from_frame, list[1].to_frame), (1000, 2000));
        assert_eq!((list[2].from_frame, list[2].to_frame), (2000, 3000));
        let in_use: Vec<bool> = list[1].readings.iter().map(|r| r.in_use).collect();
        assert_eq!(in_use, [false, true]);
    }
}
