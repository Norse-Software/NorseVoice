//! "Remove from mix": soundboard hits taken out of a take's mix after the recording.
//!
//! While a take is recorded, the soundboard is added to the mix bus before the mix fader and
//! the mix limiter (`nv-audio` `recorder.rs`), and the same samples go alone into
//! `Soundboard.wav`. The voices in the mix are the *processed* live signal with the strips'
//! fader, pan and mute, Merged/Split rules (D17.42/43) and the main fader as they were at that
//! moment; none of that is logged, and the voice tracks on disk are raw. So the mix cannot be
//! built again from the voice tracks without sounding different.
//!
//! What can be done exactly is to take the hit's own samples back out: in the hit's span,
//! `Mix = limit(fader * (voices + soundboard))`, so `Mix - fader * Soundboard` is the mix
//! without the hit wherever the limiter did not act. The fader is read from the audio itself
//! (least squares of `Mix` on `Soundboard` over the span, snapped to 0 dB when it is that
//! close). Everything outside the removed spans is copied as it is. Where the mix was near full
//! scale the limiter may have acted, and a faint trace can stay; the job says so.
//!
//! `Mix.wav` and `Soundboard.wav` are never changed (D17.28). The new versions are written to
//! `<take>/soundboard-mix/` (`Mix.v<n>.wav`, `Soundboard.v<n>.wav` with the removed spans
//! silent) and listed in `soundboard-mix/state.toml` with the sets of removed hits before, for
//! undo. Which hits are removed is also marked in `take.toml` (`removed = true` on the
//! `[[soundboard_hit]]`). Playback and the Edited and Enhanced exports use the new versions.

use super::{err, lock};
use crate::service::Service;
use nv_ipc::{Event, Response, StudioCaller};
use nv_record::{Journal, JournalTrack, SoundboardHit};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Folder inside the take with the versions of the mix without some hits.
pub(crate) const DIR: &str = "soundboard-mix";
/// The state of that folder.
const STATE_FILE: &str = "state.toml";
/// How many earlier versions undo can go back to.
const MAX_UNDO: usize = 32;
/// How far past where a hit stopped its sound may still ring (a fade or a tail).
const TAIL_SECS: f64 = 0.1;
/// A fader estimate this close to 0 dB is taken as 0 dB (the usual case, and then the
/// subtraction is exact).
const UNITY_SNAP: f32 = 0.01;
/// A mix sample at or above this level in a removed span may have been limited.
const LIMITER_NEAR: f32 = 0.85;
/// Frames per block when copying.
const BLOCK: u64 = 48_000;
/// At most this often a progress event.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);

/// Takes with a job running (by folder), so two jobs never write one take at once.
static RUNNING: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

/// `soundboard-mix/state.toml`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct State {
    /// Next version number.
    next: u64,
    /// The hits taken out now (place in `take.toml`, from 0).
    #[serde(default)]
    removed: Vec<u32>,
    /// The mix without them, relative to the take (none when nothing is removed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mix: Option<String>,
    /// The Soundboard track without them, relative to the take.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    soundboard: Option<String>,
    /// The track file the mix version stands in for (`Mix.wav`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mix_track: Option<String>,
    /// The track file the Soundboard version stands in for (`Soundboard.wav`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    soundboard_track: Option<String>,
    /// The sets removed before each change, newest last (undo).
    #[serde(default, rename = "undo")]
    history: Vec<UndoStep>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct UndoStep {
    removed: Vec<u32>,
}

impl State {
    fn load(take_dir: &Path) -> State {
        fs::read_to_string(take_dir.join(DIR).join(STATE_FILE))
            .ok()
            .and_then(|t| toml::from_str(&t).ok())
            .unwrap_or_default()
    }

    fn save(&self, take_dir: &Path) -> Result<(), String> {
        let dir = take_dir.join(DIR);
        fs::create_dir_all(&dir).map_err(|e| format!("create {DIR}: {e}"))?;
        let text = toml::to_string(self).map_err(|e| e.to_string())?;
        let tmp = dir.join(format!("{STATE_FILE}.tmp"));
        let res = (|| {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(text.as_bytes())?;
            f.sync_data()?;
            fs::rename(&tmp, dir.join(STATE_FILE))
        })();
        if res.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        res.map_err(|e| format!("save {DIR}/{STATE_FILE}: {e}"))
    }
}

/// The versions playback and export use instead of the recorded files.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Active {
    /// `(track file, version file)` pairs, absolute version paths.
    pub(crate) files: Vec<(String, PathBuf)>,
    /// Changes whenever the versions change (for the playback staging stamp).
    pub(crate) stamp: String,
}

impl Active {
    /// The version standing in for `track_file`, if any.
    pub(crate) fn for_track(&self, track_file: &str) -> Option<&Path> {
        self.files
            .iter()
            .find(|(t, _)| t == track_file)
            .map(|(_, p)| p.as_path())
    }
}

/// The versions without removed hits, when the take has any on disk.
pub(crate) fn active(take_dir: &Path) -> Option<Active> {
    let st = State::load(take_dir);
    if st.removed.is_empty() {
        return None;
    }
    let mut files = Vec::new();
    for (track, file) in [
        (&st.mix_track, &st.mix),
        (&st.soundboard_track, &st.soundboard),
    ] {
        if let (Some(t), Some(f)) = (track, file) {
            let p = take_dir.join(f);
            if p.is_file() {
                files.push((t.clone(), p));
            }
        }
    }
    if files.is_empty() {
        return None;
    }
    Some(Active {
        stamp: format!("{:?}|{:?}|{:?}", st.removed, st.mix, st.soundboard),
        files,
    })
}

/// True when the mix has an earlier version to go back to.
pub(crate) fn can_undo(take_dir: &Path) -> bool {
    !State::load(take_dir).history.is_empty()
}

fn is_mix(t: &JournalTrack) -> bool {
    t.name.eq_ignore_ascii_case("mix")
}

fn is_soundboard(t: &JournalTrack) -> bool {
    t.file == nv_record::SOUNDBOARD_TRACK_FILE || t.name == "Soundboard"
}

/// One span taken out of the mix.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Span {
    pub(crate) from: u64,
    pub(crate) to: u64,
    /// The hits it covers (from 0).
    pub(crate) hits: Vec<usize>,
}

/// The spans to take out for `removed`, merged where they touch, in frames of `total`.
pub(crate) fn spans(
    hits: &[SoundboardHit],
    removed: &BTreeSet<usize>,
    rate: u32,
    total: u64,
) -> Vec<Span> {
    let tail = (TAIL_SECS * f64::from(rate)) as u64;
    let mut out: Vec<Span> = Vec::new();
    let mut raw: Vec<(u64, u64, usize)> = removed
        .iter()
        .filter_map(|&i| hits.get(i).map(|h| (i, h)))
        .map(|(i, h)| {
            let next_start = |after: u64| {
                hits.iter()
                    .enumerate()
                    .filter(|(j, o)| *j != i && o.frame > after)
                    .map(|(_, o)| o.frame)
                    .min()
            };
            let end = match h.end_frame {
                Some(e) => {
                    let e = e.max(h.frame);
                    // A short tail, never into a hit that starts after this one stopped.
                    let ring = (e + tail).min(next_start(e.saturating_sub(1)).unwrap_or(u64::MAX));
                    ring.max(e)
                }
                None => next_start(h.frame).unwrap_or(total),
            };
            (h.frame.min(total), end.min(total), i)
        })
        .filter(|(f, t, _)| t > f)
        .collect();
    raw.sort_unstable();
    for (from, to, i) in raw {
        match out.last_mut() {
            Some(last) if from <= last.to => {
                last.to = last.to.max(to);
                last.hits.push(i);
            }
            _ => out.push(Span {
                from,
                to,
                hits: vec![i],
            }),
        }
    }
    out
}

/// How one span was taken out.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SpanResult {
    /// The fader the hit was mixed at, as read from the audio (linear).
    pub(crate) gain: f32,
    /// The soundboard was silent there (nothing to take out).
    pub(crate) silent: bool,
    /// The mix came near full scale there, so the limiter may have acted.
    pub(crate) near_limit: bool,
}

/// Least squares of the mix on the soundboard (`ms` = sum of mix * sb, `ss` = sum of sb * sb):
/// the gain the soundboard was mixed at, snapped to 0 dB when that close. `None` when the
/// soundboard is silent.
pub(crate) fn gain_of(ms: f64, ss: f64) -> Option<f32> {
    if ss < 1e-9 {
        return None;
    }
    let g = (ms / ss) as f32;
    let g = if (g - 1.0).abs() <= UNITY_SNAP {
        1.0
    } else {
        g
    };
    Some(g.clamp(0.0, 4.0))
}

fn read(r: &mut nv_export::WavReader, from: u64, n: u64, what: &str) -> Result<Vec<f32>, String> {
    r.read_frames(from, n, &mut |_| Ok(()))
        .map(|a| a.samples)
        .map_err(|e| format!("read {what}: {e}"))
}

fn writer(path: &Path, channels: u16, rate: u32) -> Result<nv_record::WavWriter, String> {
    nv_record::WavWriter::create(
        path,
        nv_record::Format {
            sample_format: nv_record::SampleFormat::Float32,
            channels,
            rate,
        },
        nv_record::BextInfo {
            description: String::new(),
            start: nv_record::CivilTime {
                year: 2026,
                month: 1,
                day: 1,
                hour: 0,
                minute: 0,
                second: 0,
            },
            time_reference: 0,
        },
        nv_record::DEFAULT_RF64_LIMIT,
    )
    .map_err(|e| format!("create {}: {e}", path.display()))
}

/// Writes `mix_out` (the mix without `spans`) and `sb_out` (the Soundboard track silent in
/// them). `progress` gets `0.0..=1.0`.
pub(crate) fn render(
    mix_in: &Path,
    sb_in: &Path,
    mix_out: &Path,
    sb_out: &Path,
    spans: &[Span],
    markers: &[nv_record::Marker],
    progress: &mut dyn FnMut(f32),
) -> Result<Vec<SpanResult>, String> {
    let mut mix = nv_export::WavReader::open(mix_in).map_err(|e| format!("open the mix: {e}"))?;
    let mut sb =
        nv_export::WavReader::open(sb_in).map_err(|e| format!("open the Soundboard track: {e}"))?;
    let (rate, ch, total) = (mix.sample_rate(), mix.channels(), mix.frames());
    if sb.sample_rate() != rate || sb.channels() != ch {
        return Err(format!(
            "the Soundboard track ({} Hz, {} ch) does not match the mix ({rate} Hz, {ch} ch)",
            sb.sample_rate(),
            sb.channels()
        ));
    }
    let sb_total = sb.frames();
    let chn = usize::from(ch);

    // Pass 1: the fader of each span, read from the audio, and whether it was near the limit.
    let mut results = Vec::with_capacity(spans.len());
    for s in spans {
        let to = s.to.min(total).min(sb_total);
        let (mut ms, mut ss, mut peak) = (0.0f64, 0.0f64, 0.0f32);
        let mut at = s.from.min(to);
        while at < to {
            let n = BLOCK.min(to - at);
            let m = read(&mut mix, at, n, "the mix")?;
            let b = read(&mut sb, at, n, "the Soundboard track")?;
            for (&x, &y) in m.iter().zip(&b) {
                ms += f64::from(x) * f64::from(y);
                ss += f64::from(y) * f64::from(y);
                if y != 0.0 {
                    peak = peak.max(x.abs());
                }
            }
            at += n;
        }
        let gain = gain_of(ms, ss);
        results.push(SpanResult {
            gain: gain.unwrap_or(1.0),
            silent: gain.is_none(),
            near_limit: peak >= LIMITER_NEAR,
        });
    }

    // Pass 2: copy both files, taking the spans out.
    let mut mw = writer(mix_out, ch, rate)?;
    let mut sw = writer(sb_out, ch, rate)?;
    let work = (total + sb_total).max(1) as f32;
    let mut done = 0u64;
    while done < total {
        let n = BLOCK.min(total - done);
        let mut m = read(&mut mix, done, n, "the mix")?;
        let end = done + n;
        for (s, r) in spans.iter().zip(&results) {
            let (a, b) = (s.from.max(done), s.to.min(end).min(sb_total));
            if a >= b || r.silent {
                continue;
            }
            let sbuf = read(&mut sb, a, b - a, "the Soundboard track")?;
            let off = (a - done) as usize * chn;
            for (dst, &y) in m[off..off + sbuf.len()].iter_mut().zip(&sbuf) {
                *dst -= r.gain * y;
            }
        }
        mw.write_f32(&m)
            .map_err(|e| format!("write the new mix: {e}"))?;
        done = end;
        progress(done as f32 / work);
    }
    mw.finish(markers)
        .map_err(|e| format!("finish the new mix: {e}"))?;
    let mut done = 0u64;
    while done < sb_total {
        let n = BLOCK.min(sb_total - done);
        let mut b = read(&mut sb, done, n, "the Soundboard track")?;
        let end = done + n;
        for s in spans {
            let (a, z) = (s.from.max(done), s.to.min(end));
            if a < z {
                let off = (a - done) as usize * chn;
                let len = (z - a) as usize * chn;
                b[off..off + len].fill(0.0);
            }
        }
        sw.write_f32(&b)
            .map_err(|e| format!("write the new Soundboard track: {e}"))?;
        done = end;
        progress((total + done) as f32 / work);
    }
    sw.finish(markers)
        .map_err(|e| format!("finish the new Soundboard track: {e}"))?;
    Ok(results)
}

/// What to do.
#[derive(Clone, Debug)]
pub(crate) enum Change {
    Set { remove: Vec<u32>, restore: Vec<u32> },
    Undo,
}

/// Checked inputs of one job.
struct Plan {
    take_dir: PathBuf,
    journal: Journal,
    hits: Vec<SoundboardHit>,
    mix_track: JournalTrack,
    sb_track: JournalTrack,
    /// The new set of removed hits.
    target: BTreeSet<usize>,
    undo: bool,
}

fn plan(take_dir: &Path, change: &Change) -> Result<Plan, String> {
    let journal = Journal::read(take_dir).map_err(|e| format!("Could not read the take: {e}"))?;
    let hits = nv_record::read_soundboard_hits(take_dir);
    if hits.is_empty() {
        return Err("This take has no soundboard sounds to remove.".into());
    }
    let mix_track = journal
        .tracks
        .iter()
        .find(|t| is_mix(t))
        .cloned()
        .ok_or("This take has no mix track (Mix.wav), so there is nothing to remove from.")?;
    let sb_track = journal
        .tracks
        .iter()
        .find(|t| is_soundboard(t))
        .cloned()
        .ok_or(
            "This take has no Soundboard track (Soundboard.wav), so the sound cannot be told apart \
         from the voices in the mix. Nothing was changed.",
        )?;
    let st = State::load(take_dir);
    let now: BTreeSet<usize> = hits
        .iter()
        .enumerate()
        .filter(|(_, h)| h.removed)
        .map(|(i, _)| i)
        .collect();
    let check = |list: &[u32]| -> Result<(), String> {
        match list.iter().find(|&&i| i as usize >= hits.len()) {
            Some(i) => Err(format!(
                "There is no soundboard hit {} in this take (it has {}). Nothing was changed.",
                i + 1,
                hits.len()
            )),
            None => Ok(()),
        }
    };
    let (target, undo) = match change {
        Change::Undo => {
            let Some(step) = st.history.last() else {
                return Err("There is no earlier version of the mix to go back to.".into());
            };
            (step.removed.iter().map(|&i| i as usize).collect(), true)
        }
        Change::Set { remove, restore } => {
            if remove.is_empty() && restore.is_empty() {
                return Err("Say which hits to remove or restore.".into());
            }
            check(remove)?;
            check(restore)?;
            if let Some(i) = remove.iter().find(|i| restore.contains(i)) {
                return Err(format!(
                    "Hit {} cannot be both removed and restored in one step.",
                    i + 1
                ));
            }
            let mut t = now.clone();
            t.extend(remove.iter().map(|&i| i as usize));
            for i in restore {
                t.remove(&(*i as usize));
            }
            (t, false)
        }
    };
    Ok(Plan {
        take_dir: take_dir.to_owned(),
        journal,
        hits,
        mix_track,
        sb_track,
        target,
        undo,
    })
}

fn hit_name(h: &SoundboardHit, i: usize) -> String {
    let name = if h.label.is_empty() { &h.pad } else { &h.label };
    format!("hit {} ({name})", i + 1)
}

/// Runs the job: renders the new versions and commits them. Returns the note.
fn run(p: &Plan, progress: &mut dyn FnMut(f32)) -> Result<String, String> {
    let mut st = State::load(&p.take_dir);
    let before: BTreeSet<usize> = st.removed.iter().map(|&i| i as usize).collect();
    let old_files: Vec<String> = [st.mix.clone(), st.soundboard.clone()]
        .into_iter()
        .flatten()
        .collect();
    let mut note = Vec::new();
    let (mix, soundboard) = if p.target.is_empty() {
        (None, None)
    } else {
        let n = st.next.max(1);
        st.next = n + 1;
        let dir = p.take_dir.join(DIR);
        fs::create_dir_all(&dir).map_err(|e| format!("create {DIR}: {e}"))?;
        let stem = |f: &str| {
            Path::new(f)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("track")
                .to_owned()
        };
        let mix_rel = format!("{DIR}/{}.v{n}.wav", stem(&p.mix_track.file));
        let sb_rel = format!("{DIR}/{}.v{n}.wav", stem(&p.sb_track.file));
        let rate = p.journal.rate;
        let total = p.journal.track_frames(&p.mix_track);
        let cut = spans(&p.hits, &p.target, rate, total);
        // Left over by a job that stopped before it was committed.
        let _ = fs::remove_file(p.take_dir.join(&mix_rel));
        let _ = fs::remove_file(p.take_dir.join(&sb_rel));
        let res = render(
            &p.take_dir.join(&p.mix_track.file),
            &p.take_dir.join(&p.sb_track.file),
            &p.take_dir.join(&mix_rel),
            &p.take_dir.join(&sb_rel),
            &cut,
            &p.journal.markers,
            progress,
        );
        let results = match res {
            Ok(r) => r,
            Err(e) => {
                let _ = fs::remove_file(p.take_dir.join(&mix_rel));
                let _ = fs::remove_file(p.take_dir.join(&sb_rel));
                return Err(e);
            }
        };
        for (s, r) in cut.iter().zip(&results) {
            let names: Vec<String> = s.hits.iter().map(|&i| hit_name(&p.hits[i], i)).collect();
            let names = names.join(" and ");
            // Hits that were not asked for but sound in the same span.
            let others: Vec<String> = p
                .hits
                .iter()
                .enumerate()
                .filter(|(i, _)| {
                    !p.target.contains(i)
                        && spans(&p.hits, &BTreeSet::from([*i]), rate, total)
                            .iter()
                            .any(|o| o.from < s.to && o.to > s.from)
                })
                .map(|(i, h)| hit_name(h, i))
                .collect();
            if r.silent {
                note.push(format!(
                    "{names}: the Soundboard track is silent there, so there was nothing to take \
                     out."
                ));
                continue;
            }
            let db = 20.0 * r.gain.max(1e-6).log10();
            let mut line = if r.gain == 1.0 {
                format!("{names}: taken out exactly (mix fader at 0 dB)")
            } else {
                format!("{names}: taken out at the level it was mixed at ({db:+.1} dB)")
            };
            if r.near_limit {
                line.push_str(
                    "; the mix was close to full scale there, so the limiter may have acted and \
                     a faint trace can remain",
                );
            }
            if !others.is_empty() {
                line.push_str(&format!(
                    "; {} played at the same time and is taken out there too (Soundboard.wav \
                     holds them together)",
                    others.join(" and ")
                ));
            }
            line.push('.');
            note.push(line);
        }
        (Some(mix_rel), Some(sb_rel))
    };

    // Commit: the state first (it says which files are the version), then take.toml, then the
    // files of the version before.
    if p.undo {
        st.history.pop();
    } else {
        st.history.push(UndoStep {
            removed: before.iter().map(|&i| i as u32).collect(),
        });
        if st.history.len() > MAX_UNDO {
            st.history.remove(0);
        }
    }
    st.removed = p.target.iter().map(|&i| i as u32).collect();
    st.mix = mix;
    st.soundboard = soundboard;
    st.mix_track = Some(p.mix_track.file.clone());
    st.soundboard_track = Some(p.sb_track.file.clone());
    st.save(&p.take_dir)?;
    nv_record::set_soundboard_hits_removed(&p.take_dir, &p.target)
        .map_err(|e| format!("mark the hits in take.toml: {e}"))?;
    for f in old_files {
        if Some(&f) != st.mix.as_ref() && Some(&f) != st.soundboard.as_ref() {
            let _ = fs::remove_file(p.take_dir.join(f));
        }
    }

    let head = if p.target.is_empty() {
        "The mix is back to the recording: no soundboard hits are removed.".to_owned()
    } else {
        format!(
            "A new version of the mix without {} soundboard hit(s) is used for playback and the \
             Edited and Enhanced exports; Mix.wav and Soundboard.wav are unchanged.",
            p.target.len()
        )
    };
    let mut text = head;
    if p.undo {
        text = format!("Went back to the version before. {text}");
    }
    for l in note {
        text.push(' ');
        text.push_str(&l);
    }
    if !p.target.is_empty() && mix_has_enhance(&p.take_dir, &p.mix_track.file) {
        text.push_str(
            " The mix's Enhance version was made from the mix with the hits, so it is not used \
             while hits are removed; run Enhance again to have one without them.",
        );
    }
    if mix_has(&p.take_dir, &p.mix_track.file, nv_ipc::VOICE_FX_VERSION) {
        text.push_str(
            " The mix with a voice effect was made before this change, so it is not used now; \
             apply the voice effect again to have one that fits.",
        );
    }
    Ok(text)
}

fn mix_has_enhance(take_dir: &Path, mix_file: &str) -> bool {
    mix_has(take_dir, mix_file, crate::processing::ENHANCED_VERSION)
}

fn mix_has(take_dir: &Path, mix_file: &str, version: &str) -> bool {
    crate::processing::VersionsFile::load(take_dir).is_ok_and(|v| {
        v.tracks
            .iter()
            .any(|t| t.file == mix_file && t.versions.iter().any(|e| e.id == version))
    })
}

struct RunningGuard(PathBuf);

impl Drop for RunningGuard {
    fn drop(&mut self) {
        lock(&RUNNING).remove(&self.0);
    }
}

impl Service {
    /// `StudioSoundboardHitsEdit`.
    pub(crate) fn studio_soundboard_hits_edit(
        &self,
        take: &str,
        change: Change,
        wait: bool,
        by: StudioCaller,
    ) -> Response {
        let dir = {
            let st = lock(&self.studio().state);
            let active = st
                .active_take_dir()
                .and_then(|d| d.file_name())
                .and_then(|n| n.to_str())
                == Some(take);
            if active && st.is_recording_or_paused() {
                return err(
                    "Stop the recording before changing this take's mix. Nothing was changed.",
                );
            }
            if by == StudioCaller::Agent && st.is_recording_or_paused() {
                return err(
                    "Nothing was changed: the assistant cannot change a take's mix while a \
                     recording is running or paused (D17.29).",
                );
            }
            match st.resolve_take_dir(take) {
                Ok(d) => d,
                Err(m) => return err(m),
            }
        };
        let plan = match plan(&dir, &change) {
            Ok(p) => p,
            Err(m) => return err(m),
        };
        if !lock(&RUNNING).insert(dir.clone()) {
            return err(
                "The mix of this take is already being changed; wait for that to finish. \
                 Nothing was changed.",
            );
        }
        let guard = RunningGuard(dir);
        let job_id = {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
            format!(
                "hits-{}",
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            )
        };
        let weak = self.me();
        let (take_t, job_t) = (take.to_owned(), job_id.clone());
        let spawned = std::thread::Builder::new()
            .name(format!("nv-{job_id}"))
            .spawn(move || {
                let _guard = guard;
                let mut last: Option<Instant> = None;
                let mut progress = |f: f32| {
                    if last.is_some_and(|t| t.elapsed() < PROGRESS_INTERVAL) {
                        return;
                    }
                    last = Some(Instant::now());
                    if let Some(svc) = weak.upgrade() {
                        svc.broadcast(&Event::StudioSoundboardHitsProgress {
                            job_id: job_t.clone(),
                            take: take_t.clone(),
                            fraction: f.clamp(0.0, 1.0),
                        });
                    }
                };
                let res = run(&plan, &mut progress);
                if let Some(svc) = weak.upgrade() {
                    let (error, note) = match &res {
                        Ok(n) => (None, Some(n.clone())),
                        Err(e) => (
                            Some(format!(
                                "Could not change the mix: {e}. Nothing was changed."
                            )),
                            None,
                        ),
                    };
                    svc.broadcast(&Event::StudioSoundboardHitsDone {
                        job_id: job_t,
                        take: take_t,
                        error,
                        note,
                    });
                }
                res
            });
        let handle = match spawned {
            Ok(h) => h,
            Err(e) => return err(format!("Could not start the job: {e}")),
        };
        if !wait {
            return Response::StudioSoundboardHitsJob {
                job_id,
                take: take.to_owned(),
                done: false,
                note: None,
            };
        }
        match handle.join() {
            Ok(Ok(note)) => Response::StudioSoundboardHitsJob {
                job_id,
                take: take.to_owned(),
                done: true,
                note: Some(note),
            },
            Ok(Err(e)) => err(format!(
                "Could not change the mix: {e}. Nothing was changed."
            )),
            Err(_) => err("The job stopped unexpectedly. Nothing was changed."),
        }
    }
}

#[cfg(test)]
mod tests;
