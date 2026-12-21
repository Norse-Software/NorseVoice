//! Demo takes per script line: choosing
//! one. Choosing a take cuts the other takes of the line as `retake` and brings the chosen one
//! back, as the service does (`TakeStore::select_take_and_plan`); the step itself is made by the
//! takes area, which this one passes the request on to.
//!
//! For the tests and snapshots there is a long read ([`DemoBackend::with_lines_demo`]): a
//! 140-line script, with Episode 13 holding takes for most lines, some lines read two or three
//! times and some not yet.

use super::studio::{Handled, StudioDemo};
use nv_ipc::{Request, StudioCaller, StudioCut};

/// Passes everything on, after setting the cuts for a line take choice. Playback is answered by
/// the takes area (`studio_takes.rs`), as the service does.
pub(super) fn handle(s: &mut StudioDemo, req: Request) -> Handled {
    if let Request::StudioSelectLineTake {
        take,
        line,
        take_no,
        expect_version,
        ..
    } = &req
        && let Err(e) = recut(s, take, line, *take_no, *expect_version)
    {
        return Handled::Done(Err(e));
    }
    Handled::Pass(req)
}

/// Cuts the other takes of `line` as retakes and brings `take_no` back, before the takes area
/// makes the step. Nothing changes when the request will be refused.
fn recut(
    s: &mut StudioDemo,
    take: &str,
    line: &str,
    take_no: u32,
    expect: Option<u64>,
) -> Result<(), String> {
    let t = s.takes.get_mut(take)?;
    if expect.is_some_and(|v| v != t.detail.edits.version) {
        // The takes area refuses it with the right words.
        return Ok(());
    }
    let Some(group) = t.detail.line_takes.iter().find(|g| g.line_id == line) else {
        return Ok(());
    };
    if !group.takes.iter().any(|x| x.take_no == take_no) {
        return Ok(());
    }
    let spans: Vec<(u64, u64, bool)> = group
        .takes
        .iter()
        .map(|x| (x.from_frame, x.to_frame, x.take_no == take_no))
        .collect();
    let edits = &mut t.detail.edits;
    edits
        .cuts
        .retain(|c| c.why != "retake" || !spans.iter().any(|&(a, b, _)| c.from < b && a < c.to));
    for (a, b, chosen) in spans {
        if !chosen {
            edits.cuts.push(retake_cut(a, b));
        }
    }
    Ok(())
}

/// A retake cut over `[from, to)`, named after where it starts.
fn retake_cut(from: u64, to: u64) -> StudioCut {
    StudioCut {
        id: format!("r{from}"),
        from,
        to,
        why: "retake".into(),
        by: StudioCaller::User,
        step: 0,
    }
}

// ---- the long read -------------------------------------------------------------------------

/// The long read, for the tests and snapshots.
#[cfg(test)]
pub(crate) mod long_read {
    use super::retake_cut;
    use crate::demo::DemoBackend;
    use crate::demo::studio::{RATE, StudioDemo, frames};
    use crate::demo::studio_takes::cut_frames;
    use nv_ipc::{LineTake, LineTakesGroup, Request, StudioCaller, StudioCut};

    /// Lines in the long read.
    pub(crate) const LONG_LINES: usize = 140;

    const SUBJECTS: [&str; 14] = [
        "The mic",
        "Your voice",
        "The room",
        "This take",
        "The mixer",
        "Each line",
        "The prompter",
        "A short pause",
        "The timeline",
        "Your script",
        "The headphones",
        "A quiet room",
        "The meter",
        "Every word",
    ];

    const ENDINGS: [&str; 10] = [
        "sounds warmer when you lean in a little",
        "needs a little more air at the top",
        "stays calm when you breathe between phrases",
        "keeps the pace steady through the whole part",
        "shows where the loud peaks are",
        "waits for you before it moves on",
        "marks every retake so the edit stays easy",
        "holds the level near minus sixteen",
        "lets you hear the room tone underneath",
        "makes the next sentence easier to read",
    ];

    /// Line `i` of the long read: every one different.
    pub(crate) fn long_line(i: usize) -> String {
        let a = i % SUBJECTS.len();
        let b = (i / SUBJECTS.len() + 3 * a) % ENDINGS.len();
        format!("{} {}.", SUBJECTS[a], ENDINGS[b])
    }

    /// The long read: seven parts of twenty lines, one line per row.
    fn long_script() -> String {
        let mut text = String::new();
        for i in 0..LONG_LINES {
            if i % 20 == 0 {
                text.push_str(&format!("# Part {}\n", i / 20 + 1));
            }
            text.push_str(&long_line(i));
            text.push('\n');
        }
        text
    }

    /// How many takes line `i` has in the long read: none for some, two or three for a few.
    pub(crate) fn long_takes(i: usize) -> usize {
        if i % 13 == 9 || i >= 132 {
            0
        } else if i % 17 == 5 {
            3
        } else if i % 7 == 3 {
            2
        } else {
            1
        }
    }

    /// The take chosen for line `i` (1-based): the last, except where the person chose the first.
    pub(crate) fn long_chosen(i: usize) -> usize {
        let n = long_takes(i);
        if n >= 2 && i % 14 == 3 { 1 } else { n }
    }

    impl StudioDemo {
        /// Loads the long read and gives Episode 13 its takes per line, with the takes not chosen cut
        /// as retakes. The take's history is left as it was, so Undo there goes back past this.
        pub(crate) fn lines_demo(&mut self) {
            // The demo's own loader parses it, as a script the person loaded.
            let loaded = self.handle(Request::StudioLoadScript {
                text: Some(long_script()),
                path: None,
                one_line_per_row: true,
                by: StudioCaller::User,
            });
            debug_assert!(loaded.is_ok(), "{loaded:?}");
            let Some(t) = self.takes.takes.first_mut() else {
                return;
            };
            let mut groups = Vec::new();
            let mut cuts: Vec<StudioCut> = t
                .detail
                .edits
                .cuts
                .iter()
                .filter(|c| c.why != "retake")
                .cloned()
                .collect();
            let mut at = 20.0;
            for i in 0..LONG_LINES {
                let n = long_takes(i);
                let words = long_line(i).split_whitespace().count() as f64;
                let len = 1.2 + words * 0.33;
                let mut takes = Vec::new();
                for k in 1..=n {
                    // Retakes come out a little shorter.
                    let d = len - 0.2 * (k as f64 - 1.0);
                    let (from, to) = (frames(at), frames(at + d));
                    let chosen = k == long_chosen(i);
                    if !chosen {
                        cuts.push(retake_cut(from, to));
                    }
                    takes.push(LineTake {
                        take_no: k as u32,
                        from_frame: from,
                        to_frame: to,
                        duration_secs: (to - from) as f64 / f64::from(RATE),
                        chosen,
                    });
                    at += d + 0.6;
                }
                groups.push(LineTakesGroup {
                    line_id: format!("L-{i:03}"),
                    line_index: i,
                    text: long_line(i),
                    takes,
                });
            }
            let d = &mut t.detail;
            d.line_takes = groups;
            d.edits.edited_frames = d.summary.frames.saturating_sub(cut_frames(&cuts));
            d.edits.cuts = cuts;
            d.summary.edited_frames = d.edits.edited_frames;
            d.summary.edited_duration_secs = d.edits.edited_frames as f64 / f64::from(RATE);
        }
    }

    impl DemoBackend {
        /// The demo with the long read loaded and Episode 13 read from it (tests and snapshots).
        pub fn with_lines_demo(mut self) -> Self {
            self.studio.lines_demo();
            let _ = self.studio.take_events();
            self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::long_read::{LONG_LINES, long_line, long_takes};
    use super::*;
    use nv_ipc::{PlaybackStatus, Response};

    #[test]
    fn the_long_read_has_140_different_lines_some_missing_and_some_retaken() {
        let mut lines: Vec<String> = (0..LONG_LINES).map(long_line).collect();
        lines.sort();
        lines.dedup();
        assert_eq!(lines.len(), LONG_LINES);
        let missing = (0..LONG_LINES).filter(|&i| long_takes(i) == 0).count();
        let several = (0..LONG_LINES).filter(|&i| long_takes(i) >= 2).count();
        assert!(
            missing >= 10 && several >= 10,
            "{missing} missing, {several} retaken"
        );

        let mut s = StudioDemo::new();
        s.lines_demo();
        let script = match s.handle(Request::StudioGetScript) {
            Ok(Response::StudioScript { script, .. }) => script.unwrap(),
            other => panic!("{other:?}"),
        };
        assert_eq!(script.lines.len(), LONG_LINES);
        assert_eq!(script.lines[7].id, "L-007");
        let t = &s.takes.takes[0].detail;
        assert_eq!(t.line_takes.len(), LONG_LINES);
        let retakes = t.edits.cuts.iter().filter(|c| c.why == "retake").count();
        let others: usize = (0..LONG_LINES)
            .map(|i| long_takes(i).saturating_sub(1))
            .sum();
        assert_eq!(retakes, others, "every take not chosen is cut");
    }

    #[test]
    fn choosing_a_take_cuts_the_others_and_brings_it_back_in_one_step() {
        let mut s = StudioDemo::new();
        s.lines_demo();
        let id = s.takes.takes[0].id().to_owned();
        let line = (0..LONG_LINES).find(|&i| long_takes(i) == 3).unwrap();
        let group = s.takes.takes[0].detail.line_takes[line].clone();
        let version = s.takes.takes[0].detail.edits.version;
        let first = &group.takes[0];
        let cut = |s: &StudioDemo, a: u64| {
            s.takes.takes[0]
                .detail
                .edits
                .cuts
                .iter()
                .any(|c| c.why == "retake" && c.from <= a && a < c.to)
        };
        assert!(cut(&s, first.from_frame), "take 1 is cut before");
        let answer = s.handle(Request::StudioSelectLineTake {
            take: id.clone(),
            line: group.line_id.clone(),
            take_no: 1,
            by: StudioCaller::User,
            expect_version: Some(version),
        });
        assert!(
            matches!(answer, Ok(Response::StudioEditApplied { .. })),
            "{answer:?}"
        );
        assert!(!cut(&s, first.from_frame), "take 1 is back");
        assert!(cut(&s, group.takes[2].from_frame), "take 3 is cut now");
        assert_eq!(
            s.takes.takes[0].detail.edits.version,
            version + 1,
            "one step"
        );
        assert!(s.takes.takes[0].detail.line_takes[line].takes[0].chosen);

        // Playback (answered by the takes area) starts at the range, and stops.
        let played = s.handle(Request::StudioPlay {
            take: id,
            from_frame: Some(48_000),
            to_frame: Some(96_000),
            speed: None,
            raw: false,
        });
        match played {
            Ok(Response::PlaybackState { state }) => {
                assert_eq!(state.state, PlaybackStatus::Playing);
                assert_eq!(state.frame, 48_000);
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            s.handle(Request::StudioPlayStop),
            Ok(Response::PlaybackState { state }) if state.state == PlaybackStatus::Stopped
        ));
    }
}
