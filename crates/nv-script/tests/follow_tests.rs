//! Follow voice with recognised words (phase T5), fully synthetic: a simulated speaker reads the
//! script (with skipped words, fillers, restarts and silence), a simulated recogniser returns
//! rolling 3 s windows every 0.5 s with a decode lag, wrong and dropped words, and the prompter is
//! stepped every 10 ms with the matching voice-activity envelope. No model is needed.

use nv_script::{
    AdvanceReason, FollowConfig, FollowState, PauseKind, Prompter, PrompterConfig, PrompterEvent,
    PrompterMode, PrompterWaitState, RecognizedWindow, RecognizedWord, Script,
    SpeechEnvelopeSample, parse_markdown, parse_text,
};

const STEP_MS: u64 = 10;
const HOP_MS: u64 = 500;
const WINDOW_MS: u64 = 3000;
/// Gap after each spoken word (shorter than the 250 ms VAD hangover, so the voice stays on).
const WORD_GAP_MS: u64 = 60;

const GARBAGE: &[&str] = &[
    "banana", "window", "river", "someone", "purple", "basket", "quickly", "thunder", "marble",
    "the", "it", "kanskje", "huset",
];

fn english_script() -> Script {
    parse_text(
        "Welcome back to the studio, where we test a small microphone on Linux today.\n\
         First we plug the cable into a free port and open the mixer window.\n\
         Then we speak a few sentences and listen carefully to the recorded voice.\n\
         Finally we compare the levels and save a profile for the next session.\n",
    )
}

/// splitmix64.
fn mix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn unit(h: u64) -> f64 {
    (h >> 11) as f64 / (1u64 << 53) as f64
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> f64 {
        self.0 = mix(self.0);
        unit(self.0)
    }

    fn range(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * self.next()
    }
}

#[derive(Clone, Debug)]
struct Spoken {
    text: String,
    start: u64,
    end: u64,
    /// `(line, word)` for script words; `None` for fillers.
    truth: Option<(usize, usize)>,
}

/// What the simulated speaker says, in time order.
struct Speech {
    tokens: Vec<Spoken>,
    t: u64,
}

impl Speech {
    fn new(start_ms: u64) -> Self {
        Self {
            tokens: Vec::new(),
            t: start_ms,
        }
    }

    fn say(&mut self, text: &str, dur_ms: u64, truth: Option<(usize, usize)>) {
        let dur = dur_ms.max(WORD_GAP_MS + 80);
        self.tokens.push(Spoken {
            text: text.to_owned(),
            start: self.t,
            end: self.t + dur - WORD_GAP_MS,
            truth,
        });
        self.t += dur;
    }

    fn silence(&mut self, ms: u64) {
        self.t += ms;
    }

    /// Reads words `from..to` of `line` at `wpm`, skipping words and adding fillers at the given
    /// rates (the first and last word of a stretch are always read).
    #[allow(clippy::too_many_arguments)]
    fn read(
        &mut self,
        script: &Script,
        line: usize,
        from: usize,
        to: usize,
        wpm: f64,
        rng: &mut Rng,
        skip_rate: f64,
        filler_rate: f64,
    ) {
        let words: Vec<&str> = script.lines[line].words().collect();
        let to = to.min(words.len());
        let base = 60_000.0 / wpm;
        for (i, word) in words.iter().enumerate().take(to).skip(from) {
            if i != from && i + 1 != to && rng.next() < skip_rate {
                continue;
            }
            if rng.next() < filler_rate {
                let f = if rng.next() < 0.5 { "eh" } else { "um" };
                self.say(f, (base * 0.6) as u64, None);
            }
            let dur = (base * rng.range(0.8, 1.2)) as u64;
            self.say(word, dur, Some((line, i)));
        }
    }

    fn token_at(&self, t: u64) -> Option<&Spoken> {
        self.tokens.iter().find(|s| s.start <= t && t < s.end)
    }

    fn speaking_at(&self, t: u64) -> bool {
        self.token_at(t).is_some()
    }

    fn truth_at(&self, t: u64) -> Option<(usize, usize)> {
        self.token_at(t).and_then(|s| s.truth)
    }

    fn end(&self) -> u64 {
        self.t
    }
}

/// Simulated rolling-window recogniser.
#[derive(Clone)]
struct Recogniser {
    seed: u64,
    /// Decode lag: a window delivered at `T` covers audio up to `T - lag`.
    lag_ms: u64,
    wrong_rate: f64,
    drop_rate: f64,
    /// Words "read" from the prompt into silent stretches (a hallucinating recogniser).
    hallucinate: Vec<String>,
    /// Fixed substitutions (recognised spelling of a script word).
    substitute: Vec<(String, String)>,
    /// No windows are delivered from this time on (a recogniser that died).
    stop_at: Option<u64>,
    /// Lag from this time on (a recogniser that recovers or falls behind).
    lag_change: Option<(u64, u64)>,
}

impl Recogniser {
    fn new(seed: u64) -> Self {
        Self {
            seed,
            lag_ms: 700,
            wrong_rate: 0.2,
            drop_rate: 0.05,
            hallucinate: Vec::new(),
            substitute: Vec::new(),
            stop_at: None,
            lag_change: None,
        }
    }

    fn h(&self, a: u64, b: u64, c: u64) -> u64 {
        mix(self.seed ^ mix(a.wrapping_mul(0x1000_0001) ^ mix(b ^ (c << 48))))
    }

    fn window(&self, speech: &Speech, deliver_at: u64) -> Option<RecognizedWindow> {
        if self.stop_at.is_some_and(|s| deliver_at >= s) {
            return None;
        }
        let lag = match self.lag_change {
            Some((at, lag)) if deliver_at >= at => lag,
            _ => self.lag_ms,
        };
        let end = deliver_at.checked_sub(lag)?;
        if end == 0 {
            return None;
        }
        let start = end.saturating_sub(WINDOW_MS);
        let k = deliver_at / HOP_MS;
        let mut words = Vec::new();
        for (i, tok) in speech.tokens.iter().enumerate() {
            if tok.start < start || tok.start >= end {
                continue;
            }
            let i = i as u64;
            let mut text = tok.text.clone();
            let mut tok_end = tok.end;
            if tok.end > end {
                // A word still being spoken at the window edge comes out cut.
                let n = text.chars().count().div_ceil(2);
                text = text.chars().take(n).collect();
                tok_end = end;
            }
            if let Some((_, to)) = self.substitute.iter().find(|(from, _)| *from == tok.text) {
                text = to.clone();
            }
            let roll = unit(self.h(i, k, 1));
            if roll < self.drop_rate {
                continue;
            }
            if roll < self.drop_rate + self.wrong_rate {
                text = GARBAGE[(self.h(i, k, 2) % GARBAGE.len() as u64) as usize].to_owned();
            } else if unit(self.h(i, k, 3)) < 0.3 {
                text = text.to_lowercase();
            }
            let jitter = |salt: u64| (unit(self.h(i, k, salt)) - 0.5) * 80.0;
            let s = (tok.start as f64 + jitter(4)).max(start as f64);
            let e = (tok_end as f64 + jitter(5)).max(s + 20.0);
            let p = 0.5 + 0.5 * unit(self.h(i, k, 6)) as f32;
            words.push(RecognizedWord::new(text, s / 1000.0, e / 1000.0, p));
        }
        if !self.hallucinate.is_empty() {
            let mut slot = start;
            let mut n = 0;
            while slot + 400 <= end {
                if !speech.speaking_at(slot)
                    && !speech.speaking_at(slot + 300)
                    && !speech
                        .tokens
                        .iter()
                        .any(|t| t.start < slot + 400 && t.end + 300 > slot)
                {
                    let text = self.hallucinate[n % self.hallucinate.len()].clone();
                    words.push(RecognizedWord::new(
                        text,
                        slot as f64 / 1000.0,
                        (slot + 300) as f64 / 1000.0,
                        0.6,
                    ));
                    n += 1;
                }
                slot += 400;
            }
            words.sort_by(|a, b| a.start_s.total_cmp(&b.start_s));
        }
        Some(RecognizedWindow::new(
            start as f64 / 1000.0,
            end as f64 / 1000.0,
            words,
        ))
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Sample {
    t: u64,
    line: Option<usize>,
    word: usize,
    truth: Option<(usize, usize)>,
    speaking: bool,
    follow: FollowState,
    wait: PrompterWaitState,
    confirmed: Option<usize>,
}

struct Run {
    samples: Vec<Sample>,
    events: Vec<(u64, PrompterEvent)>,
    prompter: Prompter,
}

fn follow_prompter(script: &Script) -> Prompter {
    Prompter::new(
        script.clone(),
        PrompterConfig::default().with_mode(PrompterMode::FollowVoice),
    )
}

/// Steps `prompter` every 10 ms until `end_ms`, feeding each recogniser window `repeat` times.
fn run_with(
    mut prompter: Prompter,
    speech: &Speech,
    rec: Option<&Recogniser>,
    end_ms: u64,
    repeat: usize,
) -> Run {
    let mut samples = Vec::new();
    let mut events = Vec::new();
    let mut t = 0;
    while t < end_ms {
        let speaking = speech.speaking_at(t);
        let env = if speaking {
            SpeechEnvelopeSample::speaking()
        } else {
            SpeechEnvelopeSample::silent()
        };
        let truth = speech.truth_at(t);
        for e in prompter.step(env, STEP_MS) {
            events.push((t + STEP_MS, e));
        }
        t += STEP_MS;
        assert_eq!(prompter.clock_ms(), t);
        if t % HOP_MS == 0
            && let Some(rec) = rec
            && let Some(w) = rec.window(speech, t)
        {
            for _ in 0..repeat {
                for e in prompter.feed_words(&w) {
                    events.push((t, e));
                }
            }
        }
        let snap = prompter.snapshot();
        samples.push(Sample {
            t,
            line: snap.line_index,
            word: snap.word_index,
            truth,
            speaking,
            follow: snap.follow.state,
            wait: snap.wait_state,
            confirmed: snap.follow.confirmed_word,
        });
    }
    Run {
        samples,
        events,
        prompter,
    }
}

fn run(script: &Script, speech: &Speech, rec: Option<&Recogniser>, end_ms: u64) -> Run {
    run_with(follow_prompter(script), speech, rec, end_ms, 1)
}

fn global(script: &Script, line: usize, word: usize) -> usize {
    script.lines[..line]
        .iter()
        .map(|l| l.word_count)
        .sum::<usize>()
        + word
}

/// Largest distance in words between the prompter and the speaker while a script word is being
/// spoken, for `from_ms <= t < to_ms`. Returns `(error, t)`.
fn max_error(script: &Script, run: &Run, from_ms: u64, to_ms: u64) -> (usize, u64) {
    let mut worst = (0, 0);
    for s in &run.samples {
        if s.t < from_ms || s.t >= to_ms || !s.speaking {
            continue;
        }
        let (Some((tl, tw)), Some(pl)) = (s.truth, s.line) else {
            continue;
        };
        let err = global(script, pl, s.word).abs_diff(global(script, tl, tw));
        if err > worst.0 {
            worst = (err, s.t);
        }
    }
    worst
}

/// Prints the run every 100 ms when `NV_FOLLOW_DEBUG` is set (for tuning).
fn dump(script: &Script, run: &Run) {
    if std::env::var_os("NV_FOLLOW_DEBUG").is_none() {
        return;
    }
    for s in run.samples.iter().filter(|s| s.t % 100 == 0) {
        let truth = s.truth.map(|(l, w)| global(script, l, w));
        let me = s.line.map(|l| global(script, l, s.word));
        eprintln!(
            "{:>6} spk={} truth={:?} me={:?} line={:?} w={} {:?} conf={:?}",
            s.t, s.speaking as u8, truth, me, s.line, s.word, s.follow, s.confirmed
        );
        for (t, e) in &run.events {
            if *t > s.t - 100 && *t <= s.t && !matches!(e, PrompterEvent::WordAdvanced { .. }) {
                eprintln!("        {t} {e:?}");
            }
        }
    }
}

fn line_advances(run: &Run) -> Vec<(u64, usize, usize, AdvanceReason)> {
    let script = run.prompter.script();
    run.events
        .iter()
        .filter_map(|(t, e)| match e {
            PrompterEvent::LineAdvanced { from, to, reason } => Some((
                *t,
                script.line_index(from).unwrap(),
                script.line_index(to).unwrap(),
                *reason,
            )),
            _ => None,
        })
        .collect()
}

/// Every line change follows §7.3 rule 3 (silence after >= 80 %) or rule 4 (voice continues more
/// than 1.5 s after all words): never a voice-silence change while speaking, never an overrun in
/// silence.
fn assert_rules_3_and_4(speech: &Speech, run: &Run) {
    for (t, from, _, reason) in line_advances(run) {
        match reason {
            AdvanceReason::VoiceSilence => {
                // At least 450 ms without speech before the change.
                for back in (0..450).step_by(10) {
                    assert!(
                        !speech.speaking_at(t - STEP_MS - back),
                        "silence advance from line {from} at {t} ms while speaking"
                    );
                }
            }
            AdvanceReason::VoiceOverrun => {
                assert!(speech.speaking_at(t - STEP_MS) || speech.speaking_at(t - 260));
            }
            other => panic!("unexpected advance reason {other:?} at {t} ms"),
        }
    }
}

/// Reads every line of `script` with pauses between lines.
fn read_script(
    script: &Script,
    rng: &mut Rng,
    wpm: f64,
    pause_ms: u64,
    skip: f64,
    filler: f64,
) -> Speech {
    let mut speech = Speech::new(500);
    for line in 0..script.lines.len() {
        speech.read(script, line, 0, usize::MAX, wpm, rng, skip, filler);
        speech.silence(pause_ms);
    }
    speech
}

#[test]
fn cursor_is_within_3_words_after_2s_with_20pct_wrong_and_omitted_words() {
    let script = english_script();
    let mut rng = Rng(7);
    let speech = read_script(&script, &mut rng, 140.0, 900, 0.06, 0.05);
    let rec = Recogniser::new(11);
    let end = speech.end() + 1000;
    let r = run(&script, &speech, Some(&rec), end);
    dump(&script, &r);

    let (err, at) = max_error(&script, &r, 500 + 2000, end);
    assert!(err <= 3, "cursor {err} words off at {at} ms");
    assert!(
        r.samples
            .iter()
            .filter(|s| s.t > 1500)
            .all(|s| s.follow == FollowState::Following)
    );
    assert!(
        r.events
            .iter()
            .any(|(_, e)| matches!(e, PrompterEvent::WordCorrected { .. }))
    );
    let advances = line_advances(&r);
    assert_eq!(
        advances.iter().map(|a| (a.1, a.2)).collect::<Vec<_>>(),
        [(0, 1), (1, 2), (2, 3)]
    );
    assert_rules_3_and_4(&speech, &r);
    assert!(r.prompter.is_end_of_script());
}

#[test]
fn words_keep_a_fast_reader_on_track_where_voice_activity_alone_drifts() {
    let script = parse_text(
        "We read this long sentence quickly to see whether the prompter keeps up with a fast \
         speaker who never slows down for anything at all today.\n",
    );
    assert_eq!(script.lines[0].word_count, 26);
    let mut rng = Rng(3);
    let speech = read_script(&script, &mut rng, 205.0, 1500, 0.0, 0.0);
    let end = speech.end();
    let rec = Recogniser::new(5);

    let with_words = run(&script, &speech, Some(&rec), end);
    let (err, at) = max_error(&script, &with_words, 2500, end);
    assert!(err <= 3, "with words: {err} words off at {at} ms");

    let voice_only = run(&script, &speech, None, end);
    let (err_vad, _) = max_error(&script, &voice_only, 2500, end);
    assert!(
        err_vad > 3,
        "the voice-activity rules alone should drift here (got {err_vad})"
    );
}

#[test]
fn restart_moves_the_cursor_back_but_never_the_line_or_the_take() {
    let script = english_script();
    let mut rng = Rng(21);
    let mut speech = Speech::new(500);
    // Read 9 of 14 words, then start the line over without a pause.
    speech.read(&script, 0, 0, 9, 150.0, &mut rng, 0.0, 0.0);
    speech.silence(150);
    let restart_at = speech.end();
    speech.read(&script, 0, 0, usize::MAX, 150.0, &mut rng, 0.05, 0.05);
    let line0_done = speech.end();
    speech.silence(900);
    speech.read(&script, 1, 0, usize::MAX, 150.0, &mut rng, 0.05, 0.05);
    speech.silence(900);
    let end = speech.end();
    let rec = Recogniser::new(99);
    let r = run(&script, &speech, Some(&rec), end);
    dump(&script, &r);

    // The cursor went back within 2.5 s of the restart (two or three words plus the decode lag),
    // to where the speaker is by then: near the start of the line, not where it was (9+).
    let back = r.events.iter().find(|(t, e)| {
        *t >= restart_at
            && matches!(e, PrompterEvent::WordCorrected { word_index, .. } if *word_index <= 6)
    });
    let (back_t, _) = back.expect("a correction back towards the start of the line");
    assert!(*back_t <= restart_at + 2500, "went back at {back_t} ms");

    // Never a new line (or a take event) during the restart: only word and voice events.
    for (t, e) in &r.events {
        if *t < line0_done {
            assert!(
                matches!(
                    e,
                    PrompterEvent::WordAdvanced { .. }
                        | PrompterEvent::WordCorrected { .. }
                        | PrompterEvent::VadChanged { .. }
                        | PrompterEvent::LearnedWpmUpdated { .. }
                        | PrompterEvent::FollowStateChanged { .. }
                ),
                "unexpected {e:?} at {t} ms"
            );
        }
    }
    let line0_id = script.lines[0].id.clone();
    for (t, e) in &r.events {
        if let PrompterEvent::WordCorrected { line_id, .. } = e
            && *t < line0_done
        {
            assert_eq!(line_id, &line0_id);
        }
    }
    assert!(
        r.samples
            .iter()
            .filter(|s| s.t < line0_done)
            .all(|s| s.line == Some(0))
    );

    // On track again 2 s after the restart, and before it.
    let (err, at) = max_error(&script, &r, restart_at + 2000, end);
    assert!(err <= 3, "after restart: {err} words off at {at} ms");
    let (err, at) = max_error(&script, &r, 2500, restart_at);
    assert!(err <= 3, "before restart: {err} words off at {at} ms");

    let advances = line_advances(&r);
    let lines: Vec<_> = advances.iter().map(|a| (a.1, a.2, a.3)).collect();
    assert_eq!(
        lines,
        [
            (0, 1, AdvanceReason::VoiceSilence),
            (1, 2, AdvanceReason::VoiceSilence)
        ]
    );
    assert!(advances[0].0 >= line0_done - WORD_GAP_MS + 450);
    assert_rules_3_and_4(&speech, &r);
}

#[test]
fn silence_never_moves_the_cursor_even_with_repeated_and_hallucinated_windows() {
    let script = english_script();
    let mut rng = Rng(5);
    let mut speech = Speech::new(500);
    // Half the line (7 of 14 words), then 6 s of silence.
    speech.read(&script, 0, 0, 7, 150.0, &mut rng, 0.0, 0.0);
    let spoke_until = speech.end();
    let stopped = spoke_until - WORD_GAP_MS;
    speech.silence(6000);
    let end = speech.end();
    let mut rec = Recogniser::new(17);
    // The recogniser "reads" the prompt in silence.
    rec.hallucinate = script.lines[0]
        .words()
        .skip(7)
        .chain(script.lines[1].words())
        .map(str::to_owned)
        .collect();
    let r = run_with(follow_prompter(&script), &speech, Some(&rec), end, 3);

    // After the last window that covers speech has arrived, nothing moves.
    let settle = spoke_until + rec.lag_ms + HOP_MS + 100;
    let after: Vec<&Sample> = r.samples.iter().filter(|s| s.t >= settle).collect();
    let first = after[0];
    assert_eq!(first.line, Some(0));
    assert!(
        (5..=8).contains(&first.word),
        "cursor at word {} when speech stopped",
        first.word
    );
    for s in &after {
        assert_eq!(
            (s.line, s.word),
            (first.line, first.word),
            "moved at {} ms",
            s.t
        );
    }
    assert!(
        !r.events
            .iter()
            .any(|(t, e)| *t >= settle && matches!(e, PrompterEvent::WordCorrected { .. })),
    );
    // Rule 5: waiting at 50 % after 3 s, hint at 4 s, never a new line.
    assert!(line_advances(&r).is_empty());
    let hint_at = r
        .events
        .iter()
        .find(|(_, e)| *e == PrompterEvent::PressSpaceHintShown)
        .map(|(t, _)| *t)
        .expect("press-space hint");
    assert!(
        hint_at >= stopped + 4000 && hint_at <= stopped + 4100,
        "hint at {hint_at} ms, speech stopped at {stopped} ms"
    );
}

#[test]
fn repeated_window_words_never_double_advance() {
    let script = english_script();
    let mut rng = Rng(8);
    let speech = read_script(&script, &mut rng, 150.0, 900, 0.05, 0.05);
    let end = speech.end() + 500;
    let rec = Recogniser::new(31);
    let once = run_with(follow_prompter(&script), &speech, Some(&rec), end, 1);
    let thrice = run_with(follow_prompter(&script), &speech, Some(&rec), end, 3);
    assert_eq!(once.samples, thrice.samples);
}

#[test]
fn line_changes_only_by_rule_4_when_reading_on_without_a_pause() {
    let script = english_script();
    let mut rng = Rng(12);
    let mut speech = Speech::new(500);
    speech.read(&script, 0, 0, usize::MAX, 150.0, &mut rng, 0.0, 0.0);
    let line0_end = speech.end() - WORD_GAP_MS;
    speech.silence(120); // shorter than the VAD hangover: the voice never stops
    let next_starts = speech.end();
    speech.read(&script, 1, 0, usize::MAX, 150.0, &mut rng, 0.0, 0.0);
    speech.silence(1000);
    let end = speech.end();
    let rec = Recogniser::new(41);
    let r = run(&script, &speech, Some(&rec), end);
    dump(&script, &r);

    let advances = line_advances(&r);
    assert_eq!(advances[0].1, 0);
    assert_eq!(advances[0].3, AdvanceReason::VoiceOverrun);
    // Rule 4: all words reached and the voice went on for more than 1.5 s, and not much later
    // (the recogniser confirms the end of the line about one lag after it was spoken).
    assert!(
        // 50 ms slack: the line end comes from the recogniser's word times.
        advances[0].0 + 50 > line0_end + 1500 && advances[0].0 < next_starts + 1500 + 1500,
        "advanced at {} ms, line 0 ended at {line0_end} ms, line 1 started at {next_starts} ms",
        advances[0].0
    );
    assert_rules_3_and_4(&speech, &r);
}

#[test]
fn line_changes_by_rule_3_after_450ms_of_silence_at_80_percent() {
    let script = english_script();
    let mut rng = Rng(13);
    let mut speech = Speech::new(500);
    // 12 of 14 words (86 %), then silence.
    speech.read(&script, 0, 0, 12, 150.0, &mut rng, 0.0, 0.0);
    let stopped = speech.end() - WORD_GAP_MS;
    speech.silence(2000);
    let end = speech.end();
    let rec = Recogniser::new(43);
    let r = run(&script, &speech, Some(&rec), end);
    dump(&script, &r);
    let advances = line_advances(&r);
    assert_eq!(advances.len(), 1, "{advances:?}");
    assert_eq!(advances[0].3, AdvanceReason::VoiceSilence);
    assert!(advances[0].0 >= stopped + 450 && advances[0].0 <= stopped + 1300);
}

#[test]
fn pause_marker_waits_for_space_even_when_the_next_line_is_heard() {
    let script = parse_markdown(
        "Welcome back to the studio, where we test a small microphone on Linux today.\n\
         [pause]\n\
         First we plug the cable into a free port and open the mixer window.\n",
    );
    let mut rng = Rng(2);
    let mut speech = Speech::new(500);
    speech.read(&script, 0, 0, usize::MAX, 150.0, &mut rng, 0.0, 0.0);
    speech.silence(1000);
    speech.read(&script, 1, 0, usize::MAX, 150.0, &mut rng, 0.0, 0.0);
    speech.silence(1000);
    let end = speech.end();
    let rec = Recogniser::new(3);
    let mut r = run(&script, &speech, Some(&rec), end);
    assert!(line_advances(&r).is_empty());
    assert_eq!(
        r.prompter.wait_state(),
        PrompterWaitState::ManualPauseMarker {
            kind: PauseKind::Manual
        }
    );
    assert_eq!(r.prompter.current_line().unwrap().index, 0);
    let events = r.prompter.confirm_pause();
    assert!(events.iter().any(|e| matches!(
        e,
        PrompterEvent::LineAdvanced {
            reason: AdvanceReason::Manual,
            ..
        }
    )));
    assert_eq!(r.prompter.current_line().unwrap().index, 1);
}

#[test]
fn norwegian_text_with_letters_and_numbers_is_followed() {
    let script = parse_text(
        "Først kobler vi mikrofonen til en ledig port på maskinen og venter i 2 sekunder.\n\
         Så åpner vi Norse Voice og trykker på opptaksknappen 3 ganger før vi snakker.\n",
    );
    let mut rng = Rng(4);
    let speech = read_script(&script, &mut rng, 140.0, 900, 0.05, 0.05);
    let end = speech.end();
    let mut rec = Recogniser::new(6);
    rec.wrong_rate = 0.15;
    // How a recogniser may spell the words: numbers as words, letters lost or changed.
    rec.substitute = [
        ("Først", "Forst"),
        ("2", "to"),
        ("3", "tre"),
        ("på", "PÅ"),
        ("åpner", "öppner"),
        ("maskinen", "maskinen,"),
        ("sekunder.", "sekunder"),
        ("før", "för"),
        ("ganger", "gonger"),
    ]
    .iter()
    .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
    .collect();
    let r = run(&script, &speech, Some(&rec), end);
    dump(&script, &r);
    let (err, at) = max_error(&script, &r, 2500, end);
    assert!(err <= 3, "{err} words off at {at} ms");
    assert_eq!(
        line_advances(&r).iter().map(|a| a.3).collect::<Vec<_>>(),
        [AdvanceReason::VoiceSilence]
    );

    // The numbers line up as written and as spoken.
    let mut aligner = nv_script::FollowAligner::new(&script, FollowConfig::default());
    aligner.set_line(Some(0), Some(1), 0, 0);
    let words: Vec<RecognizedWord> = ["og", "venter", "i", "to"]
        .iter()
        .enumerate()
        .map(|(i, w)| RecognizedWord::new(*w, i as f64 * 0.4, i as f64 * 0.4 + 0.3, 0.9))
        .collect();
    let up = aligner
        .feed(&RecognizedWindow::new(0.0, 2.0, words), 2000, 12.0, 150.0)
        .update
        .expect("update");
    assert_eq!(up.anchor_word, 13, "\"2\" is word 13");
}

#[test]
fn lagging_recogniser_gives_the_lagging_state_and_voice_activity_rules() {
    let script = english_script();
    let mut rng = Rng(9);
    let speech = read_script(&script, &mut rng, 165.0, 900, 0.0, 0.0);
    let end = speech.end();
    let mut rec = Recogniser::new(10);
    rec.lag_ms = 3500;
    let lagging = run(&script, &speech, Some(&rec), end);
    let voice_only = run(&script, &speech, None, end);

    assert!(lagging.events.iter().any(|(_, e)| *e
        == PrompterEvent::FollowStateChanged {
            state: FollowState::Lagging
        }));
    assert_eq!(lagging.prompter.follow_state(), FollowState::Lagging);
    assert!(lagging.prompter.snapshot().follow.lag_ms >= 3500);
    // Exactly the voice-activity rules: same lines and words at every step.
    let key = |s: &Sample| (s.t, s.line, s.word, s.wait);
    assert_eq!(
        lagging.samples.iter().map(key).collect::<Vec<_>>(),
        voice_only.samples.iter().map(key).collect::<Vec<_>>()
    );

    // Catching up switches back to following.
    rec.lag_change = Some((6000, 700));
    let recovered = run(&script, &speech, Some(&rec), end);
    let states: Vec<FollowState> = recovered
        .events
        .iter()
        .filter_map(|(_, e)| match e {
            PrompterEvent::FollowStateChanged { state } => Some(*state),
            _ => None,
        })
        .collect();
    assert_eq!(states, [FollowState::Lagging, FollowState::Following]);
}

#[test]
fn recogniser_that_stops_while_speaking_falls_back_to_voice_activity() {
    let script = english_script();
    let mut rng = Rng(14);
    let speech = read_script(&script, &mut rng, 150.0, 900, 0.0, 0.0);
    let end = speech.end();
    let mut rec = Recogniser::new(15);
    rec.stop_at = Some(5000);
    let r = run(&script, &speech, Some(&rec), end);
    dump(&script, &r);
    let lag_t = r
        .events
        .iter()
        .find(|(_, e)| {
            *e == PrompterEvent::FollowStateChanged {
                state: FollowState::Lagging,
            }
        })
        .map(|(t, _)| *t)
        .expect("lagging");
    // Stale after 3 s of voice without a window.
    assert!(
        lag_t > 5000 + 3000 && lag_t < 5000 + 5000,
        "lagging at {lag_t}"
    );
    // The prompter still reads on by voice activity.
    assert!(line_advances(&r).len() >= 2);
}

#[test]
fn without_word_data_follow_voice_is_unchanged() {
    let script = english_script();
    let mut rng = Rng(16);
    let speech = read_script(&script, &mut rng, 150.0, 900, 0.0, 0.0);
    let end = speech.end();
    let rec = Recogniser::new(18);
    let plain = run(&script, &speech, None, end);
    let disabled = run_with(
        Prompter::new(
            script.clone(),
            PrompterConfig::default()
                .with_mode(PrompterMode::FollowVoice)
                .with_follow(FollowConfig {
                    enabled: false,
                    ..FollowConfig::default()
                }),
        ),
        &speech,
        Some(&rec),
        end,
        1,
    );
    assert_eq!(plain.samples, disabled.samples);
    assert!(
        plain
            .samples
            .iter()
            .all(|s| s.follow == FollowState::VoiceOnly)
    );
}

#[test]
fn initial_prompt_follows_the_cursor() {
    let script = english_script();
    let mut p = follow_prompter(&script);
    let prompt = p.initial_prompt();
    assert_eq!(prompt.split_whitespace().count(), 30);
    assert!(prompt.starts_with("Welcome back to the studio,"));
    p.next_line();
    p.next_line();
    p.next_line();
    assert_eq!(
        p.initial_prompt(),
        "Finally we compare the levels and save a profile for the next session."
    );
    p.next_line();
    assert_eq!(p.initial_prompt(), "");
}

/// Seeds per property test: 24, or `NV_FOLLOW_SEEDS` for a longer sweep (tuning). With
/// `NV_FOLLOW_COUNT` set the design-point test prints its outliers instead of failing, and
/// `NV_FOLLOW_SEED=<n>` dumps that run.
fn seeds() -> u64 {
    std::env::var("NV_FOLLOW_SEEDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(24)
}

/// One seeded reading of the English script with random speed and decode lag, 20 % wrong and 5 %
/// dropped recognised words, 5 % skipped script words and 5 % fillers.
fn seeded_run(
    seed: u64,
    wpm: (f64, f64),
    lag: (f64, f64),
) -> (Script, Speech, Recogniser, Run, f64) {
    let script = english_script();
    let mut rng = Rng(seed * 1_000_003);
    let wpm = rng.range(wpm.0, wpm.1);
    let pause = rng.range(700.0, 1300.0) as u64;
    let speech = read_script(&script, &mut rng, wpm, pause, 0.05, 0.05);
    let mut rec = Recogniser::new(seed);
    rec.lag_ms = rng.range(lag.0, lag.1) as u64;
    let end = speech.end() + 500;
    let r = run(&script, &speech, Some(&rec), end);
    if std::env::var("NV_FOLLOW_SEED").ok() == Some(seed.to_string()) {
        dump(&script, &r);
    }
    (script, speech, rec, r, wpm)
}

/// Time (ms) measured and time more than 3 words off, while a script word is being spoken.
fn time_over_3(script: &Script, run: &Run, from_ms: u64) -> (u64, u64) {
    let (mut all, mut over) = (0, 0);
    for s in &run.samples {
        if s.t < from_ms || !s.speaking {
            continue;
        }
        let (Some((tl, tw)), Some(pl)) = (s.truth, s.line) else {
            continue;
        };
        all += STEP_MS;
        if global(script, pl, s.word).abs_diff(global(script, tl, tw)) > 3 {
            over += STEP_MS;
        }
    }
    (all, over)
}

/// Longest stretch (ms) in which the cursor stays more than 3 words off, while a script word is
/// being spoken. Returns `(duration, start)`.
fn longest_over_3(script: &Script, run: &Run, from_ms: u64) -> (u64, u64) {
    let (mut best, mut best_at, mut since) = (0, 0, None::<u64>);
    for s in &run.samples {
        if s.t < from_ms || !s.speaking {
            continue;
        }
        let (Some((tl, tw)), Some(pl)) = (s.truth, s.line) else {
            continue;
        };
        if global(script, pl, s.word).abs_diff(global(script, tl, tw)) > 3 {
            let start = *since.get_or_insert(s.t);
            if s.t + STEP_MS - start > best {
                (best, best_at) = (s.t + STEP_MS - start, start);
            }
        } else {
            since = None;
        }
    }
    (best, best_at)
}

/// Property test at the design point (research 06 §4.6: 0.7–1.5 s lag is expected on a GPU,
/// tiny/base on the CPU about the same): readers at 120–170 wpm, decode lag 0.4–1.0 s. After the
/// first 2 s the cursor is within 3 words, and when the reader jumps (skips two or three script
/// words in a row, which no recogniser can see before its next window) it is back within 3 words
/// in under 2 s and never more than 5 words off meanwhile.
#[test]
fn property_cursor_stays_within_3_words_under_seeded_corruption() {
    for seed in 1..=seeds() {
        let (script, speech, rec, r, wpm) = seeded_run(seed, (120.0, 170.0), (400.0, 1000.0));
        let (err, at) = max_error(&script, &r, 500 + 2000, u64::MAX);
        let (over, over_at) = longest_over_3(&script, &r, 500 + 2000);
        if std::env::var_os("NV_FOLLOW_COUNT").is_some() {
            if err > 3 {
                eprintln!(
                    "OVER seed {seed} wpm {wpm:.0} lag {} err {err} at {at}, {over} ms from {over_at}",
                    rec.lag_ms
                );
            }
            continue;
        }
        assert!(
            err <= 5,
            "seed {seed} (wpm {wpm:.0}, lag {} ms): {err} words off at {at} ms",
            rec.lag_ms
        );
        assert!(
            over < 2000,
            "seed {seed} (wpm {wpm:.0}, lag {} ms): more than 3 words off for {over} ms from {over_at} ms",
            rec.lag_ms
        );
        assert_eq!(line_advances(&r).len(), 3, "seed {seed}");
        assert_rules_3_and_4(&speech, &r);
    }
}

/// Wider sweep: up to 190 wpm and 1.4 s decode lag. A fast reader with a long lag can get 4 or 5
/// words ahead at the start of a line, before the first window shows it, for a short moment.
/// Never more than 5 words, and more than 3 words off at most 2 % of the time.
#[test]
fn property_wide_sweep_stays_close() {
    let (mut all, mut over) = (0, 0);
    for seed in 1..=seeds() {
        let (script, speech, rec, r, wpm) = seeded_run(seed + 500, (120.0, 190.0), (400.0, 1400.0));
        let (err, at) = max_error(&script, &r, 500 + 2000, u64::MAX);
        assert!(
            err <= 5,
            "seed {seed} (wpm {wpm:.0}, lag {} ms): {err} words off at {at} ms",
            rec.lag_ms
        );
        let (a, o) = time_over_3(&script, &r, 500 + 2000);
        all += a;
        over += o;
        assert_eq!(line_advances(&r).len(), 3, "seed {seed}");
        assert_rules_3_and_4(&speech, &r);
    }
    let share = over as f64 / all as f64;
    if std::env::var_os("NV_FOLLOW_COUNT").is_some() {
        eprintln!(
            "wide sweep: {over} of {all} ms more than 3 words off ({:.2} %)",
            share * 100.0
        );
    }
    assert!(
        share <= 0.02,
        "{:.2} % of the time more than 3 words off",
        share * 100.0
    );
}
