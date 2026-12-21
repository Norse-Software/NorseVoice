//! The timeline's waveform (research 05, 6.3 and 6.5): the time axis in original or edited time,
//! the peak cache, and the mesh that draws it.
//!
//! * [`Axis`]: raw frames (the WAV files' own time, where every marker, cut and selection lives)
//!   to the frames on screen and back. In the Original view they are the same; in the Edited view
//!   the cut time is taken out, `out(t) = t - (cut time before t)` as in `nv-record`'s edit list,
//!   and [`Axis::source_at`] is its inverse on kept time.
//! * [`PeakCache`]: waveform bins from the service (`StudioGetWaveform`, which reads the peak
//!   pyramid of `nv-record::peaks`), kept per take, track, level and chunk. A level is a power of
//!   four of frames per bin, the largest that is not more than the frames per column, so a column
//!   merges one to four bins and the service never merges more than 8 pyramid buckets for one
//!   (`peaks::select`); steps of 4× (not 2×) halve the level changes while zooming. A chunk is
//!   [`CHUNK_BINS`] bins on fixed boundaries, so scrolling asks only for the chunks that come into
//!   view, and nothing is asked while nothing moves. The answers come later (the window never
//!   waits for them, ytelse.md F2); an answer for an earlier take or connection is dropped by
//!   [`PeakCache::generation`]. The cache holds at most [`MAX_BYTES`] of bins: the least recently
//!   used chunks go first, the overview's never.
//! * [`column_mesh`] and [`sample_mesh`]: one `Mesh` per track, at most
//!   [`MAX_VERTICES_PER_COLUMN`] vertices per column (a min/max bar and an RMS bar; below one
//!   frame per column a line through the samples and a dot per sample).

use eframe::egui::{Color32, Mesh, Pos2, Rect, pos2, vec2};
use nv_ipc::{StudioCut, StudioGain, WaveformBin};
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

/// Bins in one cached chunk; the service gives at most 2000 per answer.
pub const CHUNK_BINS: u64 = 1024;
/// The most vertices one column of one track adds to the mesh.
pub const MAX_VERTICES_PER_COLUMN: usize = 8;
/// The coarsest level: 2^24 frames per bin (almost six minutes at 48 kHz).
const MAX_LEVEL: u8 = 24;
/// More bins than this (in bytes) and the least recently used chunks go, down to
/// [`KEEP_BYTES`]; the overview's chunks stay (ytelse.md F8). About 2000 chunks.
pub const MAX_BYTES: usize = 24 << 20;
/// What is left after dropping chunks.
const KEEP_BYTES: usize = 18 << 20;

// ---- the time axis ---------------------------------------------------------------------------

/// The union of `cuts` inside `[0, total)`: sorted, not overlapping, half-open.
pub fn merge_cuts(cuts: &[StudioCut], total: u64) -> Vec<(u64, u64)> {
    let mut spans: Vec<(u64, u64)> = cuts
        .iter()
        .map(|c| (c.from.min(total), c.to.min(total)))
        .filter(|(a, b)| a < b)
        .collect();
    spans.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(spans.len());
    for (a, b) in spans {
        match out.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// Raw frames to the frames on screen, and back.
///
/// The cuts are kept with prefix sums and ready-made seam positions, so the conversions are binary
/// searches and a walk over the columns costs the columns plus the cuts, not their product.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Axis {
    /// The Edited view: cut time is taken out.
    pub edited: bool,
    /// The take's raw length in frames.
    pub total_raw: u64,
    cuts: Vec<(u64, u64)>,
    /// `cum[i]`: the cut frames before cut `i` (`cum[n]` is all of them).
    cum: Vec<u64>,
    /// `seam[i]`: the axis position of cut `i` (strictly increasing).
    seam: Vec<f64>,
    /// Edited view of a take where a chapter was read again later ("Retake chapter"): the
    /// stretches between part boundaries, sorted by raw start, each with its place on the axis.
    /// Empty when the take plays in raw order (the usual case).
    blocks: Vec<Block>,
    /// Indices into `blocks` in axis order.
    order: Vec<usize>,
    /// The seams on the axis when `blocks` is set: cuts and block joins, sorted.
    block_seams: Vec<f64>,
}

/// One stretch between two part boundaries in a reordered Edited axis.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Block {
    /// Raw `[lo, hi)`.
    lo: u64,
    hi: u64,
    /// Where it starts on the axis.
    at: f64,
    /// The flat (raw-order) axis position of `lo`.
    base: f64,
    /// Its kept length.
    len: f64,
}

#[cfg(test)]
thread_local! {
    /// Steps taken walking cuts in [`Axis`] (for the tests that count work, not time).
    pub(crate) static AXIS_STEPS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[inline]
fn step() {
    #[cfg(test)]
    AXIS_STEPS.with(|c| c.set(c.get() + 1));
}

impl Axis {
    /// The axis of a take `total_raw` frames long with `cuts`, in the Edited view or not.
    pub fn new(cuts: &[StudioCut], total_raw: u64, edited: bool) -> Self {
        let cuts = merge_cuts(cuts, total_raw);
        let mut cum = Vec::with_capacity(cuts.len() + 1);
        let mut seam = Vec::with_capacity(cuts.len());
        let mut sum = 0u64;
        for &(a, b) in &cuts {
            cum.push(sum);
            seam.push((a - sum) as f64);
            sum += b - a;
        }
        cum.push(sum);
        Axis {
            edited,
            total_raw,
            cuts,
            cum,
            seam,
            blocks: Vec::new(),
            order: Vec::new(),
            block_seams: Vec::new(),
        }
    }

    /// The axis of a take with its edit state: in the Edited view a chapter read again later
    /// ("Retake chapter", [`nv_ipc::StudioPart::plays_at`]) sits in its chapter's place.
    pub fn for_take(edits: &nv_ipc::StudioEditState, total_raw: u64, edited: bool) -> Self {
        Self::new(&edits.cuts, total_raw, edited).with_parts(&edits.parts)
    }

    /// This axis in play order for `parts` (Edited view only; a take in raw order is unchanged).
    pub fn with_parts(mut self, parts: &[nv_ipc::StudioPart]) -> Self {
        if !self.edited || !parts.iter().any(|p| p.plays_at.is_some()) {
            return self;
        }
        let windows = nv_ipc::part_windows(parts, self.total_raw);
        let mut at = 0.0;
        let mut blocks: Vec<Block> = windows
            .iter()
            .map(|w| {
                let base = self.flat_to_axis(w.from as f64);
                let len = self.flat_to_axis(w.to as f64) - base;
                let b = Block {
                    lo: w.from,
                    hi: w.to,
                    at,
                    base,
                    len,
                };
                at += len;
                b
            })
            .collect();
        blocks.sort_by_key(|b| b.lo);
        let mut order: Vec<usize> = (0..blocks.len()).collect();
        order.sort_by(|&a, &b| blocks[a].at.total_cmp(&blocks[b].at));
        let mut seams: Vec<f64> = Vec::new();
        for b in &blocks {
            if b.at > 0.0 {
                seams.push(b.at);
            }
            for &(a, _) in self.cuts_in(b.lo.saturating_sub(1), b.hi) {
                if a >= b.lo && a < b.hi {
                    seams.push(b.at + self.flat_to_axis(a as f64) - b.base);
                }
            }
        }
        seams.sort_by(f64::total_cmp);
        seams.dedup();
        self.blocks = blocks;
        self.order = order;
        self.block_seams = seams;
        self
    }

    /// `at`, kept inside the stretch between part boundaries that holds `anchor` (a reordered
    /// axis only; otherwise `at` as it is).
    pub fn within_block(&self, anchor: u64, at: u64) -> u64 {
        match self.block_of(anchor as f64) {
            Some(b) if !self.blocks.is_empty() => at.clamp(b.lo, b.hi),
            _ => at,
        }
    }

    /// True when the Edited view plays a chapter retake in its chapter's place.
    pub fn reordered(&self) -> bool {
        !self.blocks.is_empty()
    }

    /// The block holding raw frame `raw` (the last one for the end of the take).
    fn block_of(&self, raw: f64) -> Option<&Block> {
        let k = self.blocks.partition_point(|b| (b.hi as f64) <= raw);
        self.blocks.get(k.min(self.blocks.len().saturating_sub(1)))
    }

    /// The span `[from, to)` of raw stretch on the axis, as one piece: the place of the stretch
    /// that holds `from` (a stretch between part boundaries is never split on the axis).
    pub fn span(&self, from: u64, to: u64) -> (f64, f64) {
        if self.blocks.is_empty() {
            return (self.to_axis(from as f64), self.to_axis(to as f64));
        }
        let Some(b) = self.block_of(from as f64) else {
            return (0.0, 0.0);
        };
        let a = b.at + self.flat_to_axis(from as f64) - b.base;
        let e = b.at + self.flat_to_axis(to.min(b.hi) as f64) - b.base;
        (a, e.max(a))
    }

    /// The merged cuts in raw frames.
    pub fn cuts(&self) -> &[(u64, u64)] {
        &self.cuts
    }

    /// The cut frames before cut `k` (all of them for `k == cuts.len()`).
    fn cum_at(&self, k: usize) -> u64 {
        self.cum.get(k).copied().unwrap_or(0)
    }

    /// The axis length in frames: the raw length, or the edited length.
    pub fn len(&self) -> u64 {
        if self.edited {
            self.total_raw - self.cum_at(self.cuts.len())
        } else {
            self.total_raw
        }
    }

    /// Edited time of raw frame `t` (a frame inside a cut is at the seam).
    #[cfg(test)]
    pub fn out(&self, t: u64) -> u64 {
        let mut cut = 0;
        for &(a, b) in &self.cuts {
            if b <= t {
                cut += b - a;
            } else if a < t {
                cut += t - a;
            } else {
                break;
            }
        }
        t - cut
    }

    /// The first kept raw frame whose edited time is `o`. Inverse of [`Axis::out`] on kept time.
    #[cfg(test)]
    pub fn source_at(&self, o: u64) -> u64 {
        let mut t = o;
        for &(a, b) in &self.cuts {
            if a <= t {
                t += b - a;
            } else {
                break;
            }
        }
        t
    }

    /// Raw frame (fractional) to the axis.
    pub fn to_axis(&self, raw: f64) -> f64 {
        if !self.edited {
            return raw;
        }
        if !self.blocks.is_empty() {
            if raw >= self.total_raw as f64 {
                return self.len() as f64;
            }
            return match self.block_of(raw) {
                Some(b) => b.at + self.flat_to_axis(raw) - b.base,
                None => self.flat_to_axis(raw),
            };
        }
        self.flat_to_axis(raw)
    }

    /// Raw frame to the axis in raw order (cut time taken out, nothing moved).
    fn flat_to_axis(&self, raw: f64) -> f64 {
        if !self.edited {
            return raw;
        }
        // Cuts that end at or before `raw` count whole; the next may count in part.
        let k = self.cuts.partition_point(|&(_, b)| b as f64 <= raw);
        let mut cut = self.cum_at(k) as f64;
        if let Some(&(a, _)) = self.cuts.get(k)
            && (a as f64) < raw
        {
            cut += raw - a as f64;
        }
        raw - cut
    }

    /// The axis (fractional) to a raw frame; a seam goes to the kept frame after the cut.
    pub fn to_raw(&self, axis: f64) -> f64 {
        if !self.edited {
            return axis;
        }
        if !self.blocks.is_empty() {
            for &i in &self.order {
                let b = &self.blocks[i];
                if b.len > 0.0 && axis >= b.at && axis < b.at + b.len {
                    let raw = self.flat_to_raw(axis - b.at + b.base);
                    return raw.clamp(b.lo as f64, b.hi as f64);
                }
            }
            return self.total_raw as f64;
        }
        self.flat_to_raw(axis)
    }

    fn flat_to_raw(&self, axis: f64) -> f64 {
        axis + self.cum_at(self.seam.partition_point(|&s| s <= axis)) as f64
    }

    /// The raw frame heard at axis position `axis`. Rounded on the axis first: a spot just before
    /// a seam is the last kept frame before it, never a frame of the cut.
    pub fn frame_at(&self, axis: f64) -> u64 {
        let a = axis.round().clamp(0.0, self.len() as f64);
        (self.to_raw(a) as u64).min(self.total_raw)
    }

    /// The frames of `[from, to)` on the axis: in Edited, what is heard of it.
    pub fn frames(&self, from: u64, to: u64) -> u64 {
        (self.flat_to_axis(to as f64) - self.flat_to_axis(from as f64))
            .round()
            .max(0.0) as u64
    }

    /// `[from, to)` without cut time at its ends, so a stretch that ends at a seam does not take
    /// the hidden time with it. Empty (`from >= to`) when all of it is cut. Unchanged in Original.
    pub fn kept(&self, from: u64, to: u64) -> (u64, u64) {
        if !self.edited {
            return (from, to);
        }
        // The only cut that can hold `from` is the first one ending after it, and likewise `to`.
        let k = self.cuts.partition_point(|&(_, b)| b <= from);
        let from = match self.cuts.get(k) {
            Some(&(a, b)) if a <= from => b,
            _ => from,
        };
        let k = self.cuts.partition_point(|&(_, b)| b < to);
        let to = match self.cuts.get(k) {
            Some(&(a, _)) if a < to => a,
            _ => to,
        };
        (from, to)
    }

    /// The axis position of each seam (Edited view only; empty in Original). A copy; use
    /// [`Self::seam_positions`] or [`Self::seams_in`] to borrow (the drawing does).
    #[cfg(test)]
    pub fn seams(&self) -> Vec<f64> {
        self.seam_positions().to_vec()
    }

    /// The axis position of each seam, borrowed (Edited view only; empty in Original).
    pub fn seam_positions(&self) -> &[f64] {
        if !self.edited {
            &[]
        } else if self.blocks.is_empty() {
            &self.seam
        } else {
            &self.block_seams
        }
    }

    /// The seams at axis positions in `[a0, a1]`, borrowed: for drawing only what is in view.
    pub fn seams_in(&self, a0: f64, a1: f64) -> &[f64] {
        let all = self.seam_positions();
        let lo = all.partition_point(|&s| s < a0);
        let hi = all.partition_point(|&s| s <= a1);
        &all[lo..hi.max(lo)]
    }

    /// The merged cuts that overlap raw `(r0, r1)` (a cut touching only an end is left out), for
    /// drawing only what is in view.
    pub fn cuts_in(&self, r0: u64, r1: u64) -> &[(u64, u64)] {
        let lo = self.cuts.partition_point(|&(_, b)| b <= r0);
        let hi = self.cuts.partition_point(|&(a, _)| a < r1);
        &self.cuts[lo..hi.max(lo)]
    }

    /// Whether raw frame `m` lies strictly inside a cut (hidden in Edited).
    pub fn hidden(&self, m: u64) -> bool {
        let k = self.cuts.partition_point(|&(_, b)| b <= m);
        matches!(self.cuts.get(k), Some(&(a, _)) if a < m)
    }

    /// The kept raw stretches shown in `[a0, a1)` of the axis, into `out` (cleared first).
    pub fn raw_segments(&self, a0: f64, a1: f64, out: &mut Vec<(f64, f64)>) {
        out.clear();
        if a1 <= a0 {
            return;
        }
        if !self.edited {
            out.push((a0, a1));
            return;
        }
        if !self.blocks.is_empty() {
            self.block_segments(a0, a1, out);
            return;
        }
        let k = self.seam.partition_point(|&s| s <= a0);
        self.segments_from(k, a0, a1, out);
    }

    /// [`Self::raw_segments`] for a reordered axis: block by block in axis order.
    fn block_segments(&self, a0: f64, a1: f64, out: &mut Vec<(f64, f64)>) {
        let mut part = Vec::new();
        for &i in &self.order {
            let b = &self.blocks[i];
            let (lo, hi) = (a0.max(b.at), a1.min(b.at + b.len));
            if lo >= hi {
                continue;
            }
            let (f0, f1) = (lo - b.at + b.base, hi - b.at + b.base);
            let k = self.seam.partition_point(|&s| s <= f0);
            part.clear();
            self.segments_from(k, f0, f1, &mut part);
            out.extend(
                part.iter()
                    .map(|&(r0, r1)| (r0.max(b.lo as f64), r1.min(b.hi as f64)))
                    .filter(|(r0, r1)| r0 < r1),
            );
        }
    }

    /// [`Self::raw_segments`] for a walk over increasing `a0`: `cursor` only moves forward, so a
    /// walk over all columns costs the columns plus the cuts.
    pub fn raw_segments_walk(
        &self,
        cursor: &mut usize,
        a0: f64,
        a1: f64,
        out: &mut Vec<(f64, f64)>,
    ) {
        out.clear();
        if a1 <= a0 {
            return;
        }
        if !self.edited {
            out.push((a0, a1));
            return;
        }
        if !self.blocks.is_empty() {
            self.block_segments(a0, a1, out);
            return;
        }
        // A cursor ahead of `a0` (the walk went back) starts over.
        if *cursor > self.seam.len() || (*cursor > 0 && self.seam[*cursor - 1] > a0) {
            *cursor = self.seam.partition_point(|&s| s <= a0);
        }
        while *cursor < self.seam.len() && self.seam[*cursor] <= a0 {
            step();
            *cursor += 1;
        }
        self.segments_from(*cursor, a0, a1, out);
    }

    /// The segments of `[a0, a1)` given `k`, the number of seams at or before `a0`: the cuts
    /// before `k` are behind the start, so the walk begins at cut `k`.
    fn segments_from(&self, k: usize, a0: f64, a1: f64, out: &mut Vec<(f64, f64)>) {
        let mut r = a0 + self.cum_at(k) as f64;
        let mut left = a1 - a0;
        for &(a, b) in self.cuts.get(k..).unwrap_or(&[]) {
            step();
            let (a, b) = (a as f64, b as f64);
            if b <= r {
                continue;
            }
            if a > r {
                let take = (a - r).min(left);
                out.push((r, r + take));
                left -= take;
                if left <= 0.0 {
                    return;
                }
            }
            r = r.max(b);
        }
        if left > 0.0 {
            out.push((r, r + left));
        }
    }
}

// ---- the peak cache --------------------------------------------------------------------------

/// The level (log2 of frames per bin) for `spp` raw frames per column: the largest power of four
/// that is not more than `spp`, so a column merges one to four bins (ytelse.md F3: half the level
/// changes of powers of two, and merging a few more bins costs nothing).
pub fn level_for(spp: f64) -> u8 {
    if !spp.is_finite() || spp < 4.0 {
        return 0;
    }
    (spp.log2().floor() as u8).min(MAX_LEVEL) & !1
}

/// The level after `level` when zooming in (`finer`) or out, as [`level_for`] steps.
pub fn next_level(level: u8, finer: bool) -> Option<u8> {
    if finer {
        level.checked_sub(2)
    } else {
        Some(level + 2).filter(|&l| l <= MAX_LEVEL)
    }
}

/// Frames per bin on `level`.
pub fn bin_frames(level: u8) -> u64 {
    1u64 << level
}

/// The raw range of chunk `chunk` on `level`.
pub fn chunk_range(level: u8, chunk: u64) -> (u64, u64) {
    let span = CHUNK_BINS * bin_frames(level);
    (chunk * span, (chunk + 1) * span)
}

/// Raw frames in one chunk on `level`.
pub fn chunk_span(level: u8) -> u64 {
    CHUNK_BINS * bin_frames(level)
}

/// One cache slot: what the cache holds for a take, track, level and chunk.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PeakKey {
    /// Take id.
    pub take: String,
    /// Track name.
    pub track: String,
    /// Level (log2 of frames per bin).
    pub level: u8,
    /// Chunk index on that level.
    pub chunk: u64,
}

/// Bins the service sent for one chunk.
#[derive(Clone, Debug, PartialEq)]
pub struct Chunk {
    /// First raw frame.
    pub from: u64,
    /// End raw frame (exclusive); short of the chunk's end at the end of the take.
    pub to: u64,
    /// The bins, evenly over `from..to`.
    pub bins: Vec<WaveformBin>,
}

impl Chunk {
    fn bytes(&self) -> usize {
        self.bins.len() * std::mem::size_of::<WaveformBin>()
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Slot {
    /// Asked for, no answer yet.
    Asked,
    /// Here; `stale` is set when `Event::StudioPeaksGrew` reports more frames in a partial chunk.
    Ready { chunk: Chunk, stale: bool },
    /// No bins yet: the service is still building this overview (it answered an empty range for
    /// frames that exist), or the request failed. Asked again (`again`) when
    /// `Event::StudioPeaksGrew` comes for the take, never by itself.
    Waiting { again: bool },
}

/// A slot and when it was last used (for dropping the least recently used).
#[derive(Clone, Debug)]
struct Entry {
    slot: Slot,
    used: Cell<u64>,
}

impl Entry {
    fn bytes(&self) -> usize {
        match &self.slot {
            Slot::Ready { chunk, .. } => chunk.bytes(),
            _ => 0,
        }
    }
}

/// One request the cache wants sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeakAsk {
    /// Track name.
    pub track: String,
    /// First frame.
    pub from: u64,
    /// End frame.
    pub to: u64,
    /// How many bins.
    pub points: u32,
}

/// Every cache gets its own generation, also one made anew after a reconnect.
static GENERATIONS: AtomicU64 = AtomicU64::new(1);

fn next_generation() -> u64 {
    GENERATIONS.fetch_add(1, Ordering::Relaxed)
}

/// The waveform bins of the shown take, per (take, track, level, chunk).
#[derive(Clone, Debug)]
pub struct PeakCache {
    slots: HashMap<PeakKey, Entry>,
    /// Requests out, by what the answer will echo: (take, track, from, to) to the slot.
    asked: HashMap<(String, String, u64, u64), PeakKey>,
    /// Total peak frames known per take from `StudioPeaksGrew` or the take summary.
    peaks_frames: HashMap<String, u64>,
    /// Answers for another generation are dropped (bumped by [`Self::clear`]).
    generation: u64,
    /// Counts lookups, for "least recently used".
    clock: Cell<u64>,
    /// Bytes of bins held.
    bytes: usize,
    /// Slots in [`Slot::Waiting`].
    waiting: usize,
    /// The overview's track and level: its chunks are never dropped.
    pinned: Option<(String, u8)>,
    /// Requests sent since the cache was made (for the tests: none while idle).
    pub sent: u64,
    /// Answers dropped because they were for an earlier generation (for the tests).
    pub dropped: u64,
}

impl Default for PeakCache {
    fn default() -> Self {
        PeakCache {
            slots: HashMap::new(),
            asked: HashMap::new(),
            peaks_frames: HashMap::new(),
            generation: next_generation(),
            clock: Cell::new(0),
            bytes: 0,
            waiting: 0,
            pinned: None,
            sent: 0,
            dropped: 0,
        }
    }
}

impl PeakCache {
    /// Forgets everything (another take is shown); answers still on their way are dropped.
    pub fn clear(&mut self) {
        self.slots.clear();
        self.asked.clear();
        self.peaks_frames.clear();
        self.bytes = 0;
        self.waiting = 0;
        self.pinned = None;
        self.generation = next_generation();
    }

    /// This cache's generation: requests carry it, and answers for another are dropped.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Chunks held (ready, asked or waiting).
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    /// Bytes of bins held.
    #[cfg(test)]
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Whether the chunk of `track` on `level` holding raw frame `f` has its bins (tests).
    #[cfg(test)]
    pub fn holds(&self, take: &str, track: &str, level: u8, f: u64) -> bool {
        self.chunk(take, track, level, f).is_some()
    }

    /// Peak frames known for `take`, or `0` if none yet.
    pub fn known_frames(&self, take: &str) -> u64 {
        self.peaks_frames.get(take).copied().unwrap_or(0)
    }

    /// Whether some chunk of `track` has no bins because the service is still building its
    /// overview (the lane says so).
    pub fn building(&self, take: &str, track: &str) -> bool {
        self.waiting > 0
            && self.slots.iter().any(|(k, e)| {
                matches!(e.slot, Slot::Waiting { .. }) && k.take == take && k.track == track
            })
    }

    /// Keeps the chunks of `track` on `level` (the overview) whatever else goes.
    pub fn pin(&mut self, track: &str, level: u8) {
        if self
            .pinned
            .as_ref()
            .is_none_or(|(t, l)| t != track || *l != level)
        {
            self.pinned = Some((track.to_owned(), level));
        }
    }

    fn tick(&self) -> u64 {
        let t = self.clock.get() + 1;
        self.clock.set(t);
        t
    }

    /// `Event::StudioPeaksGrew`: `take` now has peaks up to `frames`. Partial chunks that grew
    /// are marked stale, and the chunks that got no bins while the service built the overview
    /// are asked again, also when `frames` is no news (a finished take's overview was rebuilt).
    pub fn peaks_grew(&mut self, take: &str, frames: u64) {
        for (key, e) in &mut self.slots {
            if let Slot::Waiting { again } = &mut e.slot
                && key.take == take
            {
                *again = true;
            }
        }
        self.know_frames(take, frames);
    }

    /// Records that `take` has peaks up to `frames` (the take summary), marking partial cached
    /// chunks that grew as stale.
    pub fn know_frames(&mut self, take: &str, frames: u64) {
        let entry = self.peaks_frames.entry(take.to_owned()).or_insert(0);
        if frames <= *entry {
            return;
        }
        *entry = frames;
        for (key, e) in &mut self.slots {
            if key.take != take {
                continue;
            }
            let (_, b) = chunk_range(key.level, key.chunk);
            if let Slot::Ready { chunk, stale } = &mut e.slot
                && chunk.to < b.min(frames)
            {
                *stale = true;
            }
        }
    }

    /// What to ask for so `track` has bins on `level` over raw `[from, to)` of a take
    /// `total` frames long; each ask is marked as out at once, so nothing is asked twice.
    /// A partial chunk at the end of a growing take is refreshed only when [`Self::peaks_grew`]
    /// marks it stale.
    pub fn want(
        &mut self,
        take: &str,
        track: &str,
        level: u8,
        (from, to): (u64, u64),
        total: u64,
    ) -> Vec<PeakAsk> {
        let to = to.min(total);
        if from >= to {
            return Vec::new();
        }
        let span = chunk_span(level);
        let mut out = Vec::new();
        for chunk in from / span..to.div_ceil(span) {
            let key = PeakKey {
                take: take.to_owned(),
                track: track.to_owned(),
                level,
                chunk,
            };
            let (a, b) = chunk_range(level, chunk);
            let end = b.min(total);
            let now = self.tick();
            let again = match self.slots.get(&key) {
                None => true,
                Some(e) => {
                    e.used.set(now);
                    match e.slot {
                        Slot::Asked => false,
                        Slot::Ready { stale, .. } => stale,
                        Slot::Waiting { again } => again,
                    }
                }
            };
            if !again {
                continue;
            }
            let points = (end - a).div_ceil(bin_frames(level)).max(1) as u32;
            self.asked
                .insert((take.to_owned(), track.to_owned(), a, end), key.clone());
            match self.slots.get_mut(&key) {
                // Keep showing the old bins until the new ones come.
                Some(Entry {
                    slot: Slot::Ready { stale, .. },
                    ..
                }) => *stale = false,
                Some(e) => {
                    if matches!(e.slot, Slot::Waiting { .. }) {
                        self.waiting -= 1;
                    }
                    e.slot = Slot::Asked;
                }
                None => {
                    self.slots.insert(
                        key,
                        Entry {
                            slot: Slot::Asked,
                            used: Cell::new(now),
                        },
                    );
                }
            }
            self.sent += 1;
            out.push(PeakAsk {
                track: track.to_owned(),
                from: a,
                to: end,
                points,
            });
        }
        out
    }

    /// The slot an answer for `(take, track, from, to)` is for, with the end it asked up to.
    fn take_asked(
        &mut self,
        take: &str,
        track: &str,
        from: u64,
        to: u64,
    ) -> Option<(u64, PeakKey)> {
        self.asked
            .remove(&(take.to_owned(), track.to_owned(), from, to))
            .map(|key| (to, key))
            .or_else(|| {
                let match_k = self
                    .asked
                    .keys()
                    .find(|(t, tr, a, b)| t == take && tr == track && from >= *a && to <= *b)
                    .cloned()?;
                let asked_to = match_k.3;
                self.asked.remove(&match_k).map(|key| (asked_to, key))
            })
    }

    /// An answer that came later, for the cache of `generation`: dropped when that is not this
    /// one (another take was shown since, or the cache started over), else [`Self::arrived`].
    pub fn answered(
        &mut self,
        generation: u64,
        take: &str,
        track: &str,
        from: u64,
        to: u64,
        bins: &[WaveformBin],
    ) {
        if generation != self.generation {
            self.dropped += 1;
            return;
        }
        self.arrived(take, track, from, to, bins);
    }

    /// A request of `generation` got no bins (the service refused, or the connection broke):
    /// its slot waits for the next `StudioPeaksGrew`, so nothing is asked again in a loop.
    pub fn failed(&mut self, ask: &crate::backend::WaveformAsk) {
        if ask.generation != self.generation {
            self.dropped += 1;
            return;
        }
        let Some((_, key)) = self.take_asked(&ask.take, &ask.track, ask.from_frame, ask.to_frame)
        else {
            return;
        };
        self.set_waiting(&key);
    }

    fn set_waiting(&mut self, key: &PeakKey) {
        if let Some(e) = self.slots.get_mut(key)
            && matches!(e.slot, Slot::Asked)
        {
            e.slot = Slot::Waiting { again: false };
            self.waiting += 1;
        }
    }

    /// The service answered (possibly clamped at EOF). Answers nobody here asked for are left
    /// alone. No bins for a range with frames means the overview is still being built: the slot
    /// waits for `StudioPeaksGrew` (ytelse.md F5).
    pub fn arrived(&mut self, take: &str, track: &str, from: u64, to: u64, bins: &[WaveformBin]) {
        let Some((asked_to, key)) = self.take_asked(take, track, from, to) else {
            return;
        };
        if !self.slots.contains_key(&key) {
            return;
        }
        if bins.is_empty() {
            // A chunk already shown keeps its bins.
            self.set_waiting(&key);
            return;
        }
        let level = key.level;
        let known = self.known_frames(take);
        let (_, b) = chunk_range(level, key.chunk);
        let target = b.min(known);
        let stale = target > asked_to && to < target;
        let chunk = Chunk {
            from,
            to,
            bins: bins.to_vec(),
        };
        self.bytes += chunk.bytes();
        let now = self.tick();
        if let Some(old) = self.slots.insert(
            key,
            Entry {
                slot: Slot::Ready { chunk, stale },
                used: Cell::new(now),
            },
        ) {
            self.bytes -= old.bytes();
        }
        if self.bytes > MAX_BYTES {
            self.drop_least_used();
        }
    }

    /// Drops the least recently used chunks with bins down to [`KEEP_BYTES`], never the
    /// overview's (ytelse.md F8).
    fn drop_least_used(&mut self) {
        let pinned = |k: &PeakKey| {
            self.pinned
                .as_ref()
                .is_some_and(|(t, l)| k.track == *t && k.level == *l)
        };
        let mut order: Vec<(u64, PeakKey)> = self
            .slots
            .iter()
            .filter(|(k, e)| e.bytes() > 0 && !pinned(k))
            .map(|(k, e)| (e.used.get(), k.clone()))
            .collect();
        order.sort_unstable_by_key(|(used, _)| *used);
        for (_, key) in order {
            if self.bytes <= KEEP_BYTES {
                break;
            }
            if let Some(e) = self.slots.remove(&key) {
                self.bytes -= e.bytes();
            }
        }
    }

    /// The chunk of `track` on `level` that holds raw frame `f`, when it is here.
    fn chunk(&self, take: &str, track: &str, level: u8, f: u64) -> Option<&Chunk> {
        let key = PeakKey {
            take: take.to_owned(),
            track: track.to_owned(),
            level,
            chunk: f / chunk_span(level),
        };
        let e = self.slots.get(&key)?;
        e.used.set(self.tick());
        match &e.slot {
            Slot::Ready { chunk, .. } => Some(chunk),
            Slot::Asked | Slot::Waiting { .. } => None,
        }
    }
}

/// One column on screen: the loudest and quietest sample and the RMS, all in `-1..=1`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColumnPeak {
    /// Lowest sample.
    pub min: f32,
    /// Highest sample.
    pub max: f32,
    /// RMS.
    pub rms: f32,
}

impl ColumnPeak {
    fn add(this: &mut Option<ColumnPeak>, b: &WaveformBin) {
        let c = this.get_or_insert(ColumnPeak {
            min: b.min,
            max: b.max,
            rms: b.rms,
        });
        c.min = c.min.min(b.min);
        c.max = c.max.max(b.max);
        c.rms = c.rms.max(b.rms);
    }
}

/// Which waveform to read: a take's track, on a level, nudged by `shift` frames.
#[derive(Clone, Copy, Debug)]
pub struct Source<'a> {
    /// Take id.
    pub take: &'a str,
    /// Track name.
    pub track: &'a str,
    /// Level (log2 of frames per bin).
    pub level: u8,
    /// The track's nudge in frames (positive: later).
    pub shift: i64,
}

/// Finds chunks for one source, remembering the last one (a column rarely leaves it).
struct Finder<'a> {
    cache: &'a PeakCache,
    last: Option<(u64, Option<&'a Chunk>)>,
}

impl<'a> Finder<'a> {
    fn new(cache: &'a PeakCache) -> Self {
        Finder { cache, last: None }
    }

    fn chunk(&mut self, src: &Source, f: u64) -> Option<&'a Chunk> {
        let idx = f / (CHUNK_BINS * bin_frames(src.level));
        match self.last {
            Some((i, c)) if i == idx => c,
            _ => {
                let c = self.cache.chunk(src.take, src.track, src.level, f);
                self.last = Some((idx, c));
                c
            }
        }
    }
}

/// Adds the bins over raw `[r0, r1)` to `acc`. False when some chunk is not here yet.
fn gather(
    finder: &mut Finder,
    src: &Source,
    r0: f64,
    r1: f64,
    acc: &mut Option<ColumnPeak>,
) -> bool {
    let (r0, r1) = (r0 - src.shift as f64, r1 - src.shift as f64);
    if r1 <= 0.0 {
        return true;
    }
    let (r0, r1) = (r0.max(0.0) as u64, r1.ceil() as u64);
    let mut f = r0;
    let mut complete = true;
    while f < r1 {
        let Some(c) = finder.chunk(src, f) else {
            complete = false;
            let span = CHUNK_BINS * bin_frames(src.level);
            f = (f / span + 1) * span;
            continue;
        };
        if c.bins.is_empty() || c.to <= c.from || f >= c.to {
            // Past the end of what the service has (the take is still growing).
            let span = CHUNK_BINS * bin_frames(src.level);
            f = (f / span + 1) * span;
            continue;
        }
        let n = c.bins.len() as u64;
        let span = c.to - c.from;
        let first = ((f - c.from) * n / span).min(n - 1);
        let end = r1.min(c.to);
        let last = ((end - c.from) * n).div_ceil(span).clamp(first + 1, n);
        for b in &c.bins[first as usize..last as usize] {
            ColumnPeak::add(acc, b);
        }
        f = c.to.max(f + 1);
    }
    complete
}

/// How many levels finer than the wanted one the reserve tries (coarser ones go on to the top).
const FINER_RESERVE: u8 = 4;

/// The levels to try for a bin on `level`, in order: the level itself, the finer ones one by one
/// (exact, a few more bins to merge), then the coarser ones (blocky, but not empty).
fn reserve_levels(level: u8) -> impl Iterator<Item = u8> {
    std::iter::once(level)
        .chain((level.saturating_sub(FINER_RESERVE)..level).rev())
        .chain(level + 1..=MAX_LEVEL)
}

/// One finder per level, made when first used.
struct Finders<'a> {
    cache: &'a PeakCache,
    by_level: Vec<Option<Finder<'a>>>,
}

impl<'a> Finders<'a> {
    fn new(cache: &'a PeakCache) -> Self {
        Finders {
            cache,
            by_level: (0..=MAX_LEVEL).map(|_| None).collect(),
        }
    }

    fn at(&mut self, level: u8) -> &mut Finder<'a> {
        let cache = self.cache;
        self.by_level[level as usize].get_or_insert_with(|| Finder::new(cache))
    }
}

/// [`gather`] over `[f, r1)` (source frames) with a reserve: where the chunk on `levels[0]` is not
/// here, the same stretch is read from the next level of `levels` that has it. False when some
/// stretch is on no level.
fn gather_reserve(
    finders: &mut Finders,
    src: &Source,
    levels: &[u8],
    (f0, r1): (u64, u64),
    acc: &mut Option<ColumnPeak>,
) -> bool {
    let Some((&level, rest)) = levels.split_first() else {
        return false;
    };
    let src = Source { level, ..*src };
    let span = CHUNK_BINS * bin_frames(level);
    let mut f = f0;
    let mut complete = true;
    while f < r1 {
        let next = (f / span + 1) * span;
        let Some(c) = finders.at(level).chunk(&src, f) else {
            // Not here: the same stretch from the next level.
            let end = next.min(r1);
            complete &= gather_reserve(finders, &src, rest, (f, end), acc);
            f = end;
            continue;
        };
        if c.bins.is_empty() || c.to <= c.from || f >= c.to {
            f = next;
            continue;
        }
        let n = c.bins.len() as u64;
        let len = c.to - c.from;
        let first = ((f - c.from) * n / len).min(n - 1);
        let end = r1.min(c.to);
        let last = ((end - c.from) * n).div_ceil(len).clamp(first + 1, n);
        for b in &c.bins[first as usize..last as usize] {
            ColumnPeak::add(acc, b);
        }
        f = c.to.max(f + 1);
    }
    complete
}

/// The columns of one track: `n` columns from axis frame `start`, `spp` axis frames each.
/// `None` where nothing is known (past the end, or on no level of the cache). Where the chunk of
/// the source's level is not loaded yet, the columns come from the nearest level that has it:
/// finer first, then coarser, so a level change never blanks the wave.
pub fn columns(
    cache: &PeakCache,
    src: &Source,
    axis: &Axis,
    start: f64,
    spp: f64,
    n: usize,
) -> Vec<Option<ColumnPeak>> {
    let len = axis.len() as f64;
    let levels: Vec<u8> = reserve_levels(src.level).collect();
    let mut segs = Vec::new();
    let mut finders = Finders::new(cache);
    let mut cursor = 0usize;
    (0..n)
        .map(|i| {
            let a0 = start + i as f64 * spp;
            let a1 = (a0 + spp).min(len);
            if a0 >= len || a0 < 0.0 {
                return None;
            }
            axis.raw_segments_walk(&mut cursor, a0, a1, &mut segs);
            let mut acc = None;
            for &(r0, r1) in &segs {
                let (r0, r1) = (r0 - src.shift as f64, r1 - src.shift as f64);
                if r1 <= 0.0 {
                    continue;
                }
                let range = (r0.max(0.0) as u64, r1.ceil() as u64);
                gather_reserve(&mut finders, src, &levels, range, &mut acc);
            }
            acc
        })
        .collect()
}

// ---- level changes ("Reduce breaths", "Fix pops") ------------------------------------------

/// The level changes of `gains` that apply to `track` and touch raw `[r0, r1)`.
pub fn gains_in<'a>(gains: &'a [StudioGain], track: &str, r0: u64, r1: u64) -> Vec<&'a StudioGain> {
    gains
        .iter()
        .filter(|g| g.applies_to(track) && g.to_frame > r0 && g.from_frame < r1)
        .collect()
}

/// The combined linear factor of `gains` at raw frame `t`.
pub fn gain_factor(gains: &[&StudioGain], t: u64, rate: u32) -> f32 {
    gains.iter().map(|g| g.factor_at(t, rate)).product()
}

/// Lowers (or raises) the columns under level changes by the factor at each column's middle, so
/// the wave shows what playback and export give (the files are never touched). `cols` start at
/// axis frame `start`, `spp` axis frames each.
pub fn apply_gains(
    cols: &mut [Option<ColumnPeak>],
    gains: &[&StudioGain],
    axis: &Axis,
    (start, spp): (f64, f64),
    rate: u32,
) {
    if gains.is_empty() {
        return;
    }
    for (i, c) in cols.iter_mut().enumerate() {
        let Some(c) = c else { continue };
        let raw = axis.to_raw(start + (i as f64 + 0.5) * spp).max(0.0) as u64;
        let f = gain_factor(gains, raw, rate);
        if (f - 1.0).abs() > f32::EPSILON {
            c.min *= f;
            c.max *= f;
            c.rms *= f;
        }
    }
}

/// The samples shown when a column is narrower than a frame: `(axis frame, value)` for every kept
/// frame in `[a0, a1)` that is loaded (level 0 only).
pub fn samples(cache: &PeakCache, src: &Source, axis: &Axis, a0: f64, a1: f64) -> Vec<(f64, f32)> {
    let mut segs = Vec::new();
    axis.raw_segments(a0.max(0.0), a1.min(axis.len() as f64), &mut segs);
    let mut finder = Finder::new(cache);
    let mut out = Vec::new();
    for (r0, r1) in segs {
        let first = r0.floor().max(0.0) as u64;
        let last = r1.ceil() as u64;
        for f in first..last {
            let g = f as i64 - src.shift;
            if g < 0 {
                continue;
            }
            let Some(c) = finder.chunk(src, g as u64) else {
                continue;
            };
            let g = g as u64;
            if g < c.from || g >= c.to || c.bins.is_empty() {
                continue;
            }
            let i = ((g - c.from) * c.bins.len() as u64 / (c.to - c.from)) as usize;
            let b = c.bins[i.min(c.bins.len() - 1)];
            out.push((axis.to_axis(f as f64), (b.min + b.max) * 0.5));
        }
    }
    out
}

// ---- the quiet spot near a frame ------------------------------------------------------------

/// The quietest spot within `reach` axis frames of `at`, for a cut there, or `None` to stay: when
/// nothing near is clearly quieter, when `at` is quiet already, or when the waveform around it is
/// not here yet. `win` is how much sound a spot is judged by. With several sources (a cut on every
/// track) the loudest of them counts.
pub fn quiet_near(
    cache: &PeakCache,
    sources: &[Source],
    axis: &Axis,
    at: f64,
    reach: f64,
    win: f64,
) -> Option<f64> {
    /// Quieter than this (about -60 dBFS) is as quiet as it needs to be.
    const SILENT: f32 = 0.001;
    let step = win * 0.5;
    let n = (reach / step).floor() as i64;
    if sources.is_empty() || n < 1 {
        return None;
    }
    let len = axis.len() as f64;
    let mut segs = Vec::new();
    let mut spots = Vec::new();
    for i in -n..=n {
        let p = at + i as f64 * step;
        if p < 0.0 || p > len {
            continue;
        }
        axis.raw_segments((p - step).max(0.0), (p + step).min(len), &mut segs);
        let mut acc = None;
        for src in sources {
            let mut finder = Finder::new(cache);
            for &(r0, r1) in &segs {
                if !gather(&mut finder, src, r0, r1, &mut acc) {
                    return None;
                }
            }
        }
        spots.push((p, acc.map_or(0.0, |c| c.rms)));
    }
    let min = spots.iter().map(|s| s.1).reduce(f32::min)?;
    let max = spots.iter().map(|s| s.1).reduce(f32::max)?;
    let own = spots.iter().find(|s| s.0 == at)?.1;
    if min > 0.35 * max || own <= (1.4 * min).max(SILENT) {
        return None;
    }
    let quiet = (1.25 * min).max(SILENT);
    spots
        .into_iter()
        .filter(|s| s.1 <= quiet)
        .map(|s| s.0)
        .min_by(|a, b| (a - at).abs().total_cmp(&(b - at).abs()))
}

// ---- the mesh --------------------------------------------------------------------------------

/// Colours of a waveform.
#[derive(Clone, Copy, Debug)]
pub struct Ink {
    /// The min/max bar (and the sample line).
    pub peak: Color32,
    /// The RMS bar; `None` when columns are too narrow for an RMS to mean anything (then it
    /// would only mirror the samples).
    pub rms: Option<Color32>,
}

/// One mesh for one track: per column a min/max bar and an RMS bar (8 vertices at most), in
/// `lane`, columns `col_w` wide from `x0`. Silence still shows a hairline, and a bar reaches its
/// neighbour where the wave is steep (zoomed in), so the line never breaks up.
pub fn column_mesh(cols: &[Option<ColumnPeak>], lane: Rect, x0: f32, col_w: f32, ink: Ink) -> Mesh {
    let mut mesh = Mesh::default();
    let mid = lane.center().y;
    let half = (lane.height() * 0.5 - 1.0).max(1.0);
    let mut before: Option<(f32, f32)> = None;
    for (i, c) in cols.iter().enumerate() {
        let Some(c) = c else {
            before = None;
            continue;
        };
        let x = x0 + i as f32 * col_w;
        if x + col_w < lane.left() || x > lane.right() {
            continue;
        }
        let top = mid - c.max.clamp(-1.0, 1.0) * half;
        let bottom = mid - c.min.clamp(-1.0, 1.0) * half;
        let (top, bottom) = if bottom - top < 1.0 {
            let m = (top + bottom) * 0.5;
            (m - 0.5, m + 0.5)
        } else {
            (top, bottom)
        };
        let own = (top, bottom);
        let (top, bottom) = match before {
            Some((t, b)) => (top.min(b), bottom.max(t)),
            None => own,
        };
        before = Some(own);
        mesh.add_colored_rect(
            Rect::from_min_max(pos2(x, top), pos2(x + col_w, bottom)),
            ink.peak,
        );
        let r = c.rms.clamp(0.0, 1.0) * half;
        if let Some(rms) = ink.rms
            && r >= 0.5
        {
            mesh.add_colored_rect(
                Rect::from_min_max(pos2(x, mid - r), pos2(x + col_w, mid + r)),
                rms,
            );
        }
    }
    debug_assert!(mesh.vertices.len() <= MAX_VERTICES_PER_COLUMN * cols.len());
    mesh
}

/// One mesh for one track when frames are wider than a column: a line through the samples (a
/// thin quad per step) and, when they are far enough apart to see, a dot per sample. `points`
/// are on screen, left to right; at most one per column, so at most 8 vertices per column.
pub fn sample_mesh(points: &[Pos2], width: f32, dots: bool, colour: Color32) -> Mesh {
    let mut mesh = Mesh::default();
    let w = width * 0.5;
    for pair in points.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        let d = b - a;
        let len = d.length();
        if len <= f32::EPSILON {
            continue;
        }
        let n = vec2(-d.y, d.x) / len * w;
        let base = mesh.vertices.len() as u32;
        for p in [a + n, b + n, b - n, a - n] {
            mesh.colored_vertex(p, colour);
        }
        mesh.add_triangle(base, base + 1, base + 2);
        mesh.add_triangle(base, base + 2, base + 3);
    }
    if dots {
        for &p in points {
            mesh.add_colored_rect(Rect::from_center_size(p, vec2(3.0, 3.0)), colour);
        }
    }
    mesh
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_ipc::StudioCaller;

    #[test]
    fn a_chapter_retake_sits_in_its_chapter_on_the_edited_axis() {
        let part = |at: u64, plays_at: Option<u64>| nv_ipc::StudioPart {
            at,
            name: String::new(),
            plays_at,
        };
        let parts = [
            part(0, None),
            part(1000, None),
            part(2000, None),
            part(3000, Some(1000)),
        ];
        // The first reading of chapter two (1000..2000) is cut; its retake is last in the file.
        let ax = Axis::new(&[cut(1000, 2000)], 4000, true).with_parts(&parts);
        assert!(ax.reordered());
        assert_eq!(ax.len(), 3000);
        assert_eq!(ax.to_axis(500.0), 500.0);
        assert_eq!(ax.to_axis(3000.0), 1000.0);
        assert_eq!(ax.to_axis(3500.0), 1500.0);
        assert_eq!(ax.to_axis(2500.0), 2500.0);
        assert_eq!(ax.to_raw(1500.0), 3500.0);
        assert_eq!(ax.to_raw(2500.0), 2500.0);
        assert_eq!(ax.span(3000, 4000), (1000.0, 2000.0));
        // A selection stays inside one stretch.
        assert_eq!(ax.within_block(3200, 2500), 3000);
        // Original is the file as recorded.
        let raw = Axis::new(&[cut(1000, 2000)], 4000, false).with_parts(&parts);
        assert!(!raw.reordered());
        assert_eq!(raw.to_axis(3000.0), 3000.0);
    }

    fn cut(from: u64, to: u64) -> StudioCut {
        StudioCut {
            id: String::new(),
            from,
            to,
            why: String::new(),
            by: StudioCaller::User,
            step: 0,
        }
    }

    fn flat(n: usize, v: f32) -> Vec<WaveformBin> {
        vec![
            WaveformBin {
                min: -v,
                max: v,
                rms: v / 2.0,
            };
            n
        ]
    }

    fn gain(from: u64, to: u64, db: f32, track: Option<&str>) -> StudioGain {
        StudioGain {
            id: "g1".into(),
            track: track.map(Into::into),
            from_frame: from,
            to_frame: to,
            gain_db: db,
            fade_ms: 0,
            why: "breath".into(),
        }
    }

    #[test]
    fn a_level_change_lowers_only_the_columns_it_covers() {
        let axis = Axis::new(&[], 1_000, false);
        let full = ColumnPeak {
            min: -0.5,
            max: 0.5,
            rms: 0.25,
        };
        let mut cols = vec![Some(full); 10];
        let all = [gain(300, 600, -20.0, None)];
        let gs = gains_in(&all, "Mix", 0, 1_000);
        apply_gains(&mut cols, &gs, &axis, (0.0, 100.0), 48_000);
        assert_eq!(cols[2], Some(full));
        let low = cols[4].unwrap();
        assert!((low.max - 0.05).abs() < 1e-4 && (low.rms - 0.025).abs() < 1e-4);
        assert_eq!(cols[6], Some(full));
        // A change on another track leaves this one alone.
        let other = [gain(0, 1_000, -20.0, Some("TX1"))];
        assert!(gains_in(&other, "Mix", 0, 1_000).is_empty());
        assert_eq!(gains_in(&other, "TX1", 0, 1_000).len(), 1);
    }

    #[test]
    fn out_and_source_at_match_the_edit_list() {
        // Cuts [10, 20) and [15, 30) merge to [10, 30); [50, 60) stays.
        let ax = Axis::new(&[cut(15, 30), cut(10, 20), cut(50, 60)], 100, true);
        assert_eq!(ax.cuts(), &[(10, 30), (50, 60)]);
        assert_eq!(ax.len(), 70);
        assert_eq!(ax.out(5), 5);
        assert_eq!(ax.out(10), 10);
        assert_eq!(ax.out(25), 10, "inside a cut is at the seam");
        assert_eq!(ax.out(30), 10);
        assert_eq!(ax.out(55), 30);
        assert_eq!(ax.out(100), 70);
        for o in 0..70 {
            let t = ax.source_at(o);
            assert_eq!(ax.out(t), o);
            assert!(!ax.cuts().iter().any(|&(a, b)| a <= t && t < b), "{t} kept");
            assert_eq!(ax.to_raw(o as f64), t as f64);
            assert_eq!(ax.to_axis(t as f64), o as f64);
        }
        assert_eq!(ax.seams(), vec![10.0, 30.0]);
        // The Original view is the raw time.
        let orig = Axis::new(&[cut(10, 20)], 100, false);
        assert_eq!(
            (orig.len(), orig.to_axis(15.0), orig.to_raw(15.0)),
            (100, 15.0, 15.0)
        );
        assert!(orig.seams().is_empty());
    }

    #[test]
    fn edited_columns_skip_the_cut_time() {
        let ax = Axis::new(&[cut(10, 30)], 100, true);
        let mut segs = Vec::new();
        ax.raw_segments(5.0, 15.0, &mut segs);
        assert_eq!(segs, vec![(5.0, 10.0), (30.0, 35.0)], "across the seam");
        ax.raw_segments(10.0, 20.0, &mut segs);
        assert_eq!(segs, vec![(30.0, 40.0)], "starting at the seam");
        let orig = Axis::new(&[cut(10, 30)], 100, false);
        orig.raw_segments(5.0, 15.0, &mut segs);
        assert_eq!(segs, vec![(5.0, 15.0)]);
    }

    #[test]
    fn levels_go_in_steps_of_four_and_never_put_more_than_four_bins_in_a_column() {
        for spp in [
            0.25, 1.0, 1.9, 2.0, 3.9, 4.0, 63.0, 64.0, 100.0, 4096.0, 1e5, 1e9,
        ] {
            let l = level_for(spp);
            let bins = spp / bin_frames(l) as f64;
            assert_eq!(l % 2, 0, "{spp}: powers of four");
            assert!(bin_frames(l) as f64 <= spp.max(1.0), "{spp}");
            assert!(
                bins < 4.0 || l == MAX_LEVEL,
                "{spp}: {bins} bins per column"
            );
        }
        assert_eq!(next_level(4, true), Some(2));
        assert_eq!(next_level(0, true), None);
        assert_eq!(next_level(4, false), Some(6));
        assert_eq!(next_level(MAX_LEVEL, false), None);
    }

    /// Answers one ask with flat bins.
    fn answer(c: &mut PeakCache, take: &str, a: &PeakAsk) {
        c.arrived(take, &a.track, a.from, a.to, &flat(a.points as usize, 0.5));
    }

    #[test]
    fn the_cache_keeps_to_its_size_dropping_the_least_used_but_never_the_overview() {
        let mut c = PeakCache::default();
        let total = 1 << 40;
        c.pin("Mix", 20);
        for a in c.want("t", "Mix", 20, (0, total), total) {
            answer(&mut c, "t", &a);
        }
        let overview = c.len();
        // Scroll at a fine level through far more than the cache holds.
        let span = chunk_span(6);
        let chunks = (MAX_BYTES / (CHUNK_BINS as usize * 12)) as u64 * 2;
        for i in 0..chunks {
            for a in c.want("t", "TX1", 6, (i * span, (i + 1) * span), total) {
                answer(&mut c, "t", &a);
            }
            assert!(c.bytes() <= MAX_BYTES, "{} bytes after {i}", c.bytes());
        }
        // The overview is all there, and so is what was used last.
        for f in [0, total / 2, total - 1] {
            assert!(c.holds("t", "Mix", 20, f.min(total - 1)), "overview at {f}");
        }
        assert!(c.holds("t", "TX1", 6, (chunks - 1) * span));
        assert!(!c.holds("t", "TX1", 6, 0), "the oldest went");
        assert!(c.len() > overview);
        // A chunk looked at again counts as used: it stays when more come.
        let early = (chunks - 1000) * span;
        assert!(c.holds("t", "TX1", 6, early));
        for i in chunks..chunks + 600 {
            assert!(c.holds("t", "TX1", 6, early), "kept while in use ({i})");
            for a in c.want("t", "TX1", 6, (i * span, (i + 1) * span), total) {
                answer(&mut c, "t", &a);
            }
        }
    }

    #[test]
    fn answers_for_an_earlier_generation_are_dropped() {
        let mut c = PeakCache::default();
        let old = c.generation();
        let a = c.want("t", "Mix", 0, (0, 1024), 1024).remove(0);
        c.clear();
        assert_ne!(c.generation(), old, "another take shown");
        assert_ne!(PeakCache::default().generation(), c.generation(), "unique");
        let b = c.want("t", "Mix", 0, (0, 1024), 1024).remove(0);
        assert_eq!(a, b, "the same request again");
        c.answered(old, "t", "Mix", 0, 1024, &flat(1024, 0.5));
        assert_eq!(c.dropped, 1);
        assert!(!c.holds("t", "Mix", 0, 0), "not taken for the new one");
        c.answered(c.generation(), "t", "Mix", 0, 1024, &flat(1024, 0.5));
        assert!(c.holds("t", "Mix", 0, 0));
    }

    #[test]
    fn no_bins_yet_waits_for_peaks_grew_even_without_new_frames() {
        let mut c = PeakCache::default();
        c.know_frames("t", 5000);
        let a = c.want("t", "Mix", 0, (0, 2048), 5000);
        assert_eq!(a.len(), 2);
        // The service is still building the overview: empty ranges.
        c.arrived("t", "Mix", 0, 0, &[]);
        assert!(c.building("t", "Mix"));
        assert!(!c.building("t", "TX1"));
        assert!(!c.holds("t", "Mix", 0, 0));
        assert!(
            c.want("t", "Mix", 0, (0, 2048), 5000).is_empty(),
            "not again by itself"
        );
        // A request that failed waits the same way.
        c.failed(&crate::backend::WaveformAsk {
            generation: c.generation(),
            take: "t".into(),
            track: "Mix".into(),
            from_frame: a[1].from,
            to_frame: a[1].to,
            points: a[1].points,
            wake: true,
        });
        assert!(c.want("t", "Mix", 0, (0, 2048), 5000).is_empty());
        // Ready now: the take is finished, so the frames are no news, but both are asked again.
        c.peaks_grew("t", 5000);
        let again = c.want("t", "Mix", 0, (0, 2048), 5000);
        assert_eq!(again, a);
        for x in &again {
            answer(&mut c, "t", x);
        }
        assert!(!c.building("t", "Mix"));
        assert!(c.holds("t", "Mix", 0, 0) && c.holds("t", "Mix", 0, 1500));
        // Another grew event asks nothing that is here.
        c.peaks_grew("t", 5000);
        assert!(c.want("t", "Mix", 0, (0, 2048), 5000).is_empty());
    }

    #[test]
    fn the_cache_asks_each_chunk_once_and_only_for_what_shows() {
        let mut c = PeakCache::default();
        let level = 4; // 16 frames per bin, 16384 frames per chunk
        let asks = c.want("t", "Mix", level, (0, 40_000), 1_000_000);
        assert_eq!(asks.len(), 3);
        assert_eq!(
            asks[0],
            PeakAsk {
                track: "Mix".into(),
                from: 0,
                to: 16_384,
                points: 1024
            }
        );
        assert!(
            c.want("t", "Mix", level, (0, 40_000), 1_000_000).is_empty(),
            "out"
        );
        for a in &asks {
            c.arrived("t", "Mix", a.from, a.to, &flat(a.points as usize, 0.5));
        }
        assert!(
            c.want("t", "Mix", level, (0, 40_000), 1_000_000).is_empty(),
            "here"
        );
        assert_eq!(c.sent, 3);
        // Another track, level or take is another slot; an answer nobody asked for is ignored.
        assert_eq!(c.want("t", "TX1", level, (0, 10), 1_000_000).len(), 1);
        assert_eq!(c.want("t", "Mix", 5, (0, 10), 1_000_000).len(), 1);
        c.arrived("t", "Mix", 7, 9, &flat(2, 0.1));
        assert_eq!(c.len(), 5);
    }

    #[test]
    fn the_tail_of_a_growing_take_refreshes_on_peaks_grew_without_polling() {
        let mut c = PeakCache::default();
        c.peaks_grew("t", 600);
        let asks = c.want("t", "Mix", 0, (0, 2000), 600);
        assert_eq!((asks[0].to, asks[0].points), (600, 600), "only what exists");
        c.arrived("t", "Mix", 0, 600, &flat(600, 0.2));
        // Without StudioPeaksGrew, even a larger total does not poll.
        assert!(c.want("t", "Mix", 0, (0, 2000), 900).is_empty());
        // StudioPeaksGrew marks the partial tail chunk stale so it refreshes once.
        c.peaks_grew("t", 900);
        let again = c.want("t", "Mix", 0, (0, 2000), 900);
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].to, 900);
        // The old bins still show while the new ones are out.
        let src = Source {
            take: "t",
            track: "Mix",
            level: 0,
            shift: 0,
        };
        let ax = Axis::new(&[], 900, false);
        assert!(columns(&c, &src, &ax, 0.0, 10.0, 10)[0].is_some());
        c.arrived("t", "Mix", 0, 900, &flat(900, 0.2));
        assert!(c.want("t", "Mix", 0, (0, 2000), 900).is_empty(), "complete");
        // Server-clamped EOF response matches the in-flight request without looping.
        let clamped_ask = c.want("t", "TX1", 0, (0, 1024), 1024);
        assert_eq!(clamped_ask.len(), 1);
        c.arrived("t", "TX1", 0, 750, &flat(750, 0.3));
        assert!(c.want("t", "TX1", 0, (0, 1024), 1024).is_empty());
    }

    #[test]
    fn columns_merge_the_bins_they_cover_and_the_edited_view_hides_a_cut() {
        let mut c = PeakCache::default();
        let level = 0;
        let a = c.want("t", "Mix", level, (0, 1024), 1024).remove(0);
        // Loud in [100, 200), quiet elsewhere.
        let bins: Vec<WaveformBin> = (0..a.points)
            .map(|i| {
                let v = if (100..200).contains(&i) { 0.9 } else { 0.05 };
                WaveformBin {
                    min: -v,
                    max: v,
                    rms: v / 3.0,
                }
            })
            .collect();
        c.arrived("t", "Mix", a.from, a.to, &bins);
        let src = Source {
            take: "t",
            track: "Mix",
            level,
            shift: 0,
        };
        let orig = Axis::new(&[cut(100, 200)], 1024, false);
        let cols = columns(&c, &src, &orig, 0.0, 50.0, 20);
        assert!(
            cols[2].unwrap().max > 0.8,
            "the loud part shows in Original"
        );
        let edited = Axis::new(&[cut(100, 200)], 1024, true);
        let cols = columns(&c, &src, &edited, 0.0, 50.0, 20);
        assert!(
            cols.iter().flatten().all(|c| c.max < 0.1),
            "the cut part is gone in Edited"
        );
        assert_eq!(
            cols.iter().flatten().count(),
            19,
            "924 frames over 50 a column"
        );
    }

    #[test]
    fn the_meshes_stay_within_eight_vertices_per_column() {
        let cols: Vec<Option<ColumnPeak>> = (0..500)
            .map(|i| {
                (i % 7 != 0).then_some(ColumnPeak {
                    min: -0.5,
                    max: 0.6,
                    rms: 0.2,
                })
            })
            .collect();
        let lane = Rect::from_min_size(pos2(0.0, 0.0), vec2(500.0, 80.0));
        let ink = Ink {
            peak: Color32::GRAY,
            rms: Some(Color32::WHITE),
        };
        let m = column_mesh(&cols, lane, 0.0, 1.0, ink);
        assert!(m.vertices.len() <= MAX_VERTICES_PER_COLUMN * cols.len());
        assert!(!m.vertices.is_empty());
        let pts: Vec<Pos2> = (0..60).map(|i| pos2(i as f32 * 8.0, 40.0)).collect();
        let m = sample_mesh(&pts, 1.5, true, Color32::WHITE);
        assert!(m.vertices.len() <= MAX_VERTICES_PER_COLUMN * pts.len());
    }

    /// 10 s of level-5 bins (32 frames each) where `level(frame)` is the loudness.
    fn cache_of(level: impl Fn(u64) -> f32) -> PeakCache {
        let mut cache = PeakCache::default();
        let total = 480_000;
        for ask in cache.want("t", "Mic", 5, (0, total), total) {
            let bins: Vec<WaveformBin> = (0..u64::from(ask.points))
                .map(|i| {
                    let v = level(ask.from + i * 32);
                    WaveformBin {
                        min: -v,
                        max: v,
                        rms: v * 0.7,
                    }
                })
                .collect();
            cache.arrived("t", "Mic", ask.from, ask.to, &bins);
        }
        cache
    }

    const MIC: Source = Source {
        take: "t",
        track: "Mic",
        level: 5,
        shift: 0,
    };

    #[test]
    fn a_cut_goes_to_the_quiet_next_to_it_and_only_there() {
        // Words with a pause from 100 000 to 110 000.
        let cache = cache_of(|f| {
            if (100_000..110_000).contains(&f) {
                0.002
            } else {
                0.3
            }
        });
        let axis = Axis::new(&[], 480_000, true);
        let near = |at: f64, reach: f64| quiet_near(&cache, &[MIC], &axis, at, reach, 480.0);
        let q = near(98_000.0, 4_000.0).expect("the pause is near");
        assert!((100_000.0..=101_000.0).contains(&q), "its near edge: {q}");
        let q = near(112_000.0, 4_000.0).expect("from the other side");
        assert!((109_000.0..=110_000.0).contains(&q), "{q}");
        assert_eq!(near(105_000.0, 4_000.0), None, "already in the pause");
        assert_eq!(near(98_000.0, 1_000.0), None, "the pause is out of reach");
        assert_eq!(near(300_000.0, 4_000.0), None, "nothing quiet near");
        assert_eq!(
            near(98_000.0, 100.0),
            None,
            "zoomed in: the pointer decides"
        );
        // Not loaded: no guess.
        assert_eq!(
            quiet_near(
                &PeakCache::default(),
                &[MIC],
                &axis,
                98_000.0,
                4_000.0,
                480.0
            ),
            None
        );
        // A pause on this track only is no pause for a cut on every track.
        let other = Source {
            track: "Other",
            ..MIC
        };
        assert_eq!(
            quiet_near(&cache, &[MIC, other], &axis, 98_000.0, 4_000.0, 480.0),
            None
        );
    }

    #[test]
    fn a_steep_wave_is_one_line_without_gaps() {
        let bar = |min: f32, max: f32| Some(ColumnPeak { min, max, rms: 0.0 });
        let lane = Rect::from_min_max(pos2(0.0, 0.0), pos2(4.0, 102.0));
        let ink = Ink {
            peak: Color32::WHITE,
            rms: None,
        };
        let mesh = column_mesh(
            &[bar(0.6, 0.8), bar(-0.1, 0.1), bar(-0.9, -0.7)],
            lane,
            0.0,
            1.0,
            ink,
        );
        let y = |i: usize| {
            let v = &mesh.vertices[i * 4..i * 4 + 4];
            let top = v.iter().map(|v| v.pos.y).fold(f32::MAX, f32::min);
            let bottom = v.iter().map(|v| v.pos.y).fold(f32::MIN, f32::max);
            (top, bottom)
        };
        for i in 1..3 {
            assert!(y(i).0 <= y(i - 1).1, "bar {i} reaches its neighbour");
        }
    }

    // ---- the fast axis against the plain one -----------------------------------------------

    /// The plain, linear-time axis the fast one replaced; the tests hold the two to the same answers.
    mod plain {
        pub fn to_axis(cuts: &[(u64, u64)], raw: f64) -> f64 {
            let mut cut = 0.0;
            for &(a, b) in cuts {
                let (a, b) = (a as f64, b as f64);
                if b <= raw {
                    cut += b - a;
                } else if a < raw {
                    cut += raw - a;
                } else {
                    break;
                }
            }
            raw - cut
        }

        pub fn to_raw(cuts: &[(u64, u64)], axis: f64) -> f64 {
            let mut t = axis;
            for &(a, b) in cuts {
                if a as f64 <= t {
                    t += (b - a) as f64;
                } else {
                    break;
                }
            }
            t
        }

        pub fn seams(cuts: &[(u64, u64)]) -> Vec<f64> {
            cuts.iter().map(|&(a, _)| to_axis(cuts, a as f64)).collect()
        }

        pub fn raw_segments(cuts: &[(u64, u64)], a0: f64, a1: f64) -> Vec<(f64, f64)> {
            let mut out = Vec::new();
            if a1 <= a0 {
                return out;
            }
            let mut r = to_raw(cuts, a0);
            let mut left = a1 - a0;
            for &(a, b) in cuts {
                let (a, b) = (a as f64, b as f64);
                if b <= r {
                    continue;
                }
                if a > r {
                    let take = (a - r).min(left);
                    out.push((r, r + take));
                    left -= take;
                    if left <= 0.0 {
                        return out;
                    }
                }
                r = r.max(b);
            }
            if left > 0.0 {
                out.push((r, r + left));
            }
            out
        }

        pub fn kept(cuts: &[(u64, u64)], from: u64, to: u64) -> (u64, u64) {
            let from = cuts
                .iter()
                .find(|&&(a, b)| a <= from && from < b)
                .map_or(from, |&(_, b)| b);
            let to = cuts
                .iter()
                .find(|&&(a, b)| a < to && to <= b)
                .map_or(to, |&(a, _)| a);
            (from, to)
        }
    }

    /// A small deterministic generator (no extra dependency).
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self, n: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 33) % n.max(1)
        }
    }

    fn random_cuts(rng: &mut Lcg, count: usize, total: u64) -> Vec<StudioCut> {
        (0..count)
            .map(|_| {
                let a = rng.next(total);
                let len = 1 + rng.next(total / 8 + 1);
                cut(a, a + len)
            })
            .collect()
    }

    fn near(a: f64, b: f64) -> bool {
        (a - b).abs() <= 1e-6 * (1.0 + a.abs())
    }

    #[test]
    fn the_fast_axis_answers_like_the_plain_one() {
        let mut rng = Lcg(7);
        for round in 0..300 {
            let total = 1 + rng.next(100_000);
            let count = rng.next(if round % 10 == 0 { 400 } else { 12 }) as usize;
            let cuts = random_cuts(&mut rng, count, total);
            let ax = Axis::new(&cuts, total, true);
            let m = ax.cuts().to_vec();
            assert_eq!(ax.seams(), plain::seams(&m), "seams, round {round}");
            assert_eq!(ax.seam_positions(), ax.seams().as_slice());
            assert_eq!(ax.len(), total - m.iter().map(|(a, b)| b - a).sum::<u64>());
            // The ends of every cut and the frames around them are the sharp cases.
            let mut probes: Vec<u64> = (0..40).map(|_| rng.next(total + 5)).collect();
            for &(a, b) in &m {
                probes.extend([a.saturating_sub(1), a, a + 1, b.saturating_sub(1), b, b + 1]);
            }
            for &t in &probes {
                assert_eq!(
                    ax.to_axis(t as f64),
                    plain::to_axis(&m, t as f64),
                    "to_axis {t}"
                );
                assert_eq!(
                    ax.to_raw(t as f64),
                    plain::to_raw(&m, t as f64),
                    "to_raw {t}"
                );
                let h = t as f64 + 0.37;
                assert!(near(ax.to_axis(h), plain::to_axis(&m, h)), "to_axis {h}");
                assert!(near(ax.to_raw(h), plain::to_raw(&m, h)), "to_raw {h}");
                assert_eq!(ax.out(t) as f64, plain::to_axis(&m, t as f64), "out {t}");
                let u = t + rng.next(500);
                assert_eq!(ax.kept(t, u), plain::kept(&m, t, u), "kept {t}..{u}");
                assert_eq!(
                    ax.hidden(t),
                    m.iter().any(|&(a, b)| a < t && t < b),
                    "hidden {t}"
                );
            }
            // Segments, one by one and walked with a cursor over rising starts.
            let len = ax.len() as f64;
            let spp = 0.5 + rng.next(2000) as f64 / 3.0;
            let mut cursor = 0;
            let (mut got, mut walked) = (Vec::new(), Vec::new());
            let mut a0 = -spp;
            while a0 < len + spp {
                let a1 = a0 + spp;
                ax.raw_segments(a0, a1, &mut got);
                ax.raw_segments_walk(&mut cursor, a0, a1, &mut walked);
                let want = plain::raw_segments(&m, a0, a1);
                assert_eq!(got.len(), want.len(), "segments {a0}..{a1}");
                assert_eq!(walked.len(), want.len(), "walked {a0}..{a1}");
                for ((g, w), k) in got.iter().zip(&want).zip(&walked) {
                    assert!(near(g.0, w.0) && near(g.1, w.1), "{g:?} vs {w:?}");
                    assert!(near(k.0, w.0) && near(k.1, w.1), "{k:?} vs {w:?}");
                }
                a0 += spp;
            }
            // The visible slices are the filter of the whole.
            let (v0, v1) = (len * 0.3, len * 0.6);
            let want: Vec<f64> = ax
                .seams()
                .into_iter()
                .filter(|s| (v0..=v1).contains(s))
                .collect();
            assert_eq!(ax.seams_in(v0, v1), want.as_slice());
            let (r0, r1) = ((total as f64 * 0.3) as u64, (total as f64 * 0.6) as u64);
            let want: Vec<(u64, u64)> = m
                .iter()
                .copied()
                .filter(|&(a, b)| b > r0 && a < r1)
                .collect();
            assert_eq!(ax.cuts_in(r0, r1), want.as_slice());
        }
    }

    #[test]
    fn the_original_view_and_a_default_axis_have_no_seams() {
        let ax = Axis::new(&[cut(10, 20)], 100, false);
        assert!(ax.seams().is_empty() && ax.seams_in(0.0, 100.0).is_empty());
        assert_eq!(ax.to_axis(50.0), 50.0);
        let ax = Axis {
            edited: true,
            ..Axis::default()
        };
        assert_eq!((ax.to_axis(5.0), ax.to_raw(5.0), ax.len()), (5.0, 5.0, 0));
    }

    // ---- the reserve levels ----------------------------------------------------------------

    /// Fills the cache with `level` bins over `total` frames, `v(frame)` loud.
    fn fill(cache: &mut PeakCache, level: u8, total: u64, v: impl Fn(u64) -> f32) {
        for ask in cache.want("t", "Mic", level, (0, total), total) {
            let bins: Vec<WaveformBin> = (0..u64::from(ask.points))
                .map(|i| {
                    let v = v(ask.from + i * bin_frames(level));
                    WaveformBin {
                        min: -v,
                        max: v,
                        rms: v * 0.5,
                    }
                })
                .collect();
            cache.arrived("t", "Mic", ask.from, ask.to, &bins);
        }
    }

    #[test]
    fn a_missing_level_is_read_from_a_finer_then_a_coarser_one() {
        let total = 300_000;
        let axis = Axis::new(&[], total, false);
        let src = Source { level: 6, ..MIC };
        let spp = 100.0; // wants level 6
        let cols = |c: &PeakCache| columns(c, &src, &axis, 0.0, spp, 3000);
        // Nothing loaded: nothing to show.
        assert!(cols(&PeakCache::default()).iter().all(Option::is_none));
        // Only a coarser level (8): blocky, but there.
        let mut coarse = PeakCache::default();
        fill(&mut coarse, 8, total, |_| 0.4);
        let got = cols(&coarse);
        assert!(
            got.iter().all(Option::is_some),
            "no hole on a coarser level"
        );
        assert_eq!(got[10].map(|c| c.max), Some(0.4));
        // Only a finer level (4): exact, here a step at frame 150 000.
        let mut fine = PeakCache::default();
        fill(&mut fine, 4, total, |f| if f < 150_000 { 0.1 } else { 0.9 });
        let got = cols(&fine);
        assert_eq!(got[100].map(|c| c.max), Some(0.1));
        assert_eq!(got[2000].map(|c| c.max), Some(0.9));
        // The finer one wins over the coarser, and the wanted level over both.
        fill(&mut fine, 8, total, |_| 0.4);
        assert_eq!(cols(&fine)[100].map(|c| c.max), Some(0.1));
        fill(&mut fine, 6, total, |_| 0.7);
        assert_eq!(cols(&fine)[100].map(|c| c.max), Some(0.7));
        // A partly loaded level is filled from the others only where it is missing.
        let mut part = PeakCache::default();
        fill(&mut part, 8, total, |_| 0.4);
        let want = part.want("t", "Mic", 6, (0, 65_536), total);
        assert_eq!(want.len(), 1);
        let bins = flat(want[0].points as usize, 0.8);
        part.arrived("t", "Mic", want[0].from, want[0].to, &bins);
        let got = cols(&part);
        assert_eq!(got[100].map(|c| c.max), Some(0.8), "the level itself");
        assert_eq!(got[2000].map(|c| c.max), Some(0.4), "the reserve beyond it");
    }

    #[test]
    fn the_reserve_follows_cuts_and_a_nudge() {
        let total = 300_000;
        let axis = Axis::new(&[cut(100_000, 200_000)], total, true);
        let mut cache = PeakCache::default();
        fill(
            &mut cache,
            7,
            total,
            |f| if f < 100_000 { 0.2 } else { 0.6 },
        );
        let src = Source { level: 5, ..MIC };
        let got = columns(&cache, &src, &axis, 0.0, 100.0, 2000);
        assert_eq!(got.iter().filter(|c| c.is_some()).count(), 2000);
        assert!(got[10].is_some_and(|c| c.max <= 0.2 + 1e-6));
        assert!(got[1900].is_some_and(|c| c.max >= 0.6 - 1e-6));
    }

    // ---- the cost of the columns -----------------------------------------------------------

    #[test]
    fn the_columns_cost_the_columns_plus_the_cuts() {
        let total = 60 * 60 * 48_000u64;
        // 2000 cuts of 1 s, each 1.5 s apart.
        let cuts: Vec<StudioCut> = (0..2000u64)
            .map(|i| cut(i * 72_000 + 10_000, i * 72_000 + 58_000))
            .collect();
        let ax = Axis::new(&cuts, total, true);
        assert_eq!(ax.cuts().len(), 2000);
        let mut cache = PeakCache::default();
        fill(&mut cache, 12, 500_000, |_| 0.3);
        let src = Source { level: 12, ..MIC };
        let (n, spp) = (1600usize, ax.len() as f64 / 1600.0);
        AXIS_STEPS.with(|c| c.set(0));
        let _ = columns(&cache, &src, &ax, 0.0, spp, n);
        let steps = AXIS_STEPS.with(|c| c.get());
        // Each column crosses about 2000/1600 cuts; the plain walk was columns x cuts = 3.2 million.
        let bound = 4 * (n + ax.cuts().len()) as u64;
        assert!(steps <= bound, "{steps} steps, bound {bound}");
        // One conversion is a binary search: no walk over the cuts at all.
        AXIS_STEPS.with(|c| c.set(0));
        for i in 0..1000 {
            let _ = ax.to_raw(i as f64 * 1000.0);
            let _ = ax.to_axis(i as f64 * 1000.0);
        }
        assert_eq!(AXIS_STEPS.with(|c| c.get()), 0);
    }
}
