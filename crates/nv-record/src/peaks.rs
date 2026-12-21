//! The peak pyramid for the timeline waveform (research 05, 6.5, S6).
//!
//! A pyramid has [`LEVELS`] levels. Level `i` has one bucket per `64 * 8^i` frames (64, 512, 4096,
//! ... up to 16.8 M); a bucket holds the min and max sample (as `i16`) and the RMS (as `u16`),
//! per channel. Because every level is 8 times coarser than the one below, [`select`] never needs
//! more than 8 buckets per pixel (9 when a pixel straddles a bucket edge).
//!
//! * [`PeakBuilder`] builds the pyramid incrementally from the same blocks the meters get.
//! * [`PeakWriter`] adds an append-only file next to the take (`*.nvpk`, version
//!   [`PEAKS_VERSION`]), so the overview survives a crash and can be read while recording.
//! * [`rebuild_from_wav`] builds a pyramid from a WAV/RF64 file, for older takes, with a
//!   progress callback that can cancel (run it on a background thread).
//! * Below 64 frames per pixel the pyramid is not used: the caller reads raw samples.
//!
//! The file is a cache: delete it and it is rebuilt from the WAV files.

use crate::edits::{EditList, EditState, Piece, SilenceFill, TrackPlan};
use crate::error::{Error, Result};
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};

/// Version of the `.nvpk` format.
pub const PEAKS_VERSION: u16 = 1;
/// Number of levels.
pub const LEVELS: usize = 7;
/// Frames per bucket on level 0.
pub const BASE_FRAMES: u64 = 64;
const MAGIC: &[u8; 4] = b"NVPK";
const FILE_HEADER: u64 = 32;
const FLAG_COMPLETE: u32 = 1;
const TAIL: u8 = 0x80;

/// Frames per bucket on level `level` (0-based).
pub fn bucket_frames(level: usize) -> u64 {
    BASE_FRAMES << (3 * level)
}

/// Where a track's overview is kept: `<take dir>/peaks/<track file>.nvpk`.
pub fn peaks_path(take_dir: &Path, track_file: &str) -> PathBuf {
    take_dir.join("peaks").join(format!("{track_file}.nvpk"))
}

/// One bucket for one channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Peak {
    pub min: i16,
    pub max: i16,
    /// RMS scaled to `0..=65535` for full scale.
    pub rms: u16,
}

/// A sample as stored in a peak: the same rounding for live input and for rebuilds.
pub fn quantize(s: f32) -> i16 {
    if s.is_finite() {
        (s.clamp(-1.0, 1.0) * 32767.0).round() as i16
    } else {
        0
    }
}

/// One merged column on screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Column {
    pub min: i16,
    pub max: i16,
    pub rms: u16,
}

/// What to draw at a given zoom (research 05, 6.5, "Valg per bilde").
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Detail {
    /// Fewer than 1 frame per pixel: draw each sample as a point and line (raw samples).
    Samples,
    /// 1 to 63 frames per pixel: read the raw samples and take min/max per column.
    Raw,
    /// Use this pyramid level, merging at most `per_pixel` buckets per column.
    Level {
        level: usize,
        bucket_frames: u64,
        per_pixel: u32,
    },
}

/// Picks the detail for `spp` frames per pixel: the coarsest level whose bucket is at most `spp`.
pub fn select(spp: f64) -> Detail {
    if spp.is_nan() || spp < 1.0 {
        return Detail::Samples;
    }
    if spp < BASE_FRAMES as f64 {
        return Detail::Raw;
    }
    let mut level = 0;
    while level + 1 < LEVELS && bucket_frames(level + 1) as f64 <= spp {
        level += 1;
    }
    let bucket = bucket_frames(level);
    Detail::Level {
        level,
        bucket_frames: bucket,
        per_pixel: (spp / bucket as f64).ceil() as u32,
    }
}

#[derive(Clone, Copy)]
struct Acc {
    min: f32,
    max: f32,
    sumsq: f64,
}

impl Acc {
    const EMPTY: Acc = Acc {
        min: f32::INFINITY,
        max: f32::NEG_INFINITY,
        sumsq: 0.0,
    };
    fn merge(&mut self, o: &Acc) {
        self.min = self.min.min(o.min);
        self.max = self.max.max(o.max);
        self.sumsq += o.sumsq;
    }
    fn peak(&self, frames: u64) -> Peak {
        let rms = (self.sumsq / frames.max(1) as f64).sqrt() * 65535.0;
        Peak {
            min: quantize(self.min),
            max: quantize(self.max),
            rms: rms.round().clamp(0.0, 65535.0) as u16,
        }
    }
}

/// A finished or running pyramid in memory (loaded from a `.nvpk` peak file).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pyramid {
    pub channels: u16,
    pub rate: u32,
    /// Frames the pyramid covers.
    pub frames: u64,
    /// `levels[i][bucket * channels + channel]`.
    pub levels: Vec<Vec<Peak>>,
    /// False for a file that was not closed (a crash): the end of it may be missing.
    pub complete: bool,
}

/// Alias for [`Pyramid`], representing a loaded `.nvpk` peak file.
pub type PeakFile = Pyramid;

/// The merged columns for one view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Columns {
    pub level: usize,
    /// Largest number of buckets merged into one column (at most 9).
    pub max_buckets_per_pixel: u32,
    /// `None` where there is no data (past the end).
    pub columns: Vec<Option<Column>>,
}

/// Silence / gap status of an edited-time column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColumnKind {
    /// Covered entirely by audio from the source track.
    Audio,
    /// Contains both source audio and inserted silence or a nudge gap.
    Mixed,
    /// Covered entirely by digital silence or a nudge gap.
    DigitalSilence,
    /// Covered entirely by room-tone silence fill.
    RoomToneSilence,
}

/// One merged column in edited output time, with silence/gap awareness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EditedColumn {
    pub min: i16,
    pub max: i16,
    pub rms: u16,
    pub kind: ColumnKind,
}

impl EditedColumn {
    /// True when the entire column is silence or a nudge gap (no source audio).
    pub fn is_silence(&self) -> bool {
        matches!(
            self.kind,
            ColumnKind::DigitalSilence | ColumnKind::RoomToneSilence
        )
    }

    /// True when the column contains any silence or nudge gap.
    pub fn has_silence(&self) -> bool {
        self.kind != ColumnKind::Audio
    }

    /// Converts to a plain [`Column`].
    pub fn as_column(&self) -> Column {
        Column {
            min: self.min,
            max: self.max,
            rms: self.rms,
        }
    }
}

/// Merged columns across an edited timeline window `[from_edited, to_edited)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditedColumns {
    /// Base pyramid level used for the window resolution (`0` when finer than 64 frames/column).
    pub level: usize,
    /// Largest number of pyramid buckets merged into any single column.
    pub max_buckets_per_pixel: u32,
    /// `None` where a column falls past the end of the edited track.
    pub columns: Vec<Option<EditedColumn>>,
}

impl Pyramid {
    /// Buckets on a level.
    pub fn bucket_count(&self, level: usize) -> usize {
        self.levels[level].len() / usize::from(self.channels.max(1))
    }

    /// One bucket.
    pub fn peak(&self, level: usize, bucket: usize, channel: u16) -> Peak {
        self.levels[level][bucket * usize::from(self.channels) + usize::from(channel)]
    }

    /// The columns for `pixels` columns starting at frame `start`, `spp` frames per pixel, for a
    /// pyramid level (`spp >= 64`). Returns `None` for [`Detail::Samples`] and [`Detail::Raw`]:
    /// read the raw samples then. Never merges more than 9 buckets per column.
    pub fn columns(&self, channel: u16, start: u64, spp: f64, pixels: usize) -> Option<Columns> {
        let Detail::Level {
            level,
            bucket_frames: bf,
            ..
        } = select(spp)
        else {
            return None;
        };
        let count = self.bucket_count(level) as u64;
        let mut max_per = 0u32;
        let mut cols = Vec::with_capacity(pixels);
        for p in 0..pixels {
            let lo = start as f64 + p as f64 * spp;
            let hi = lo + spp;
            if lo >= self.frames as f64 {
                cols.push(None);
                continue;
            }
            let b0 = (lo / bf as f64).floor() as u64;
            let b1 = ((hi / bf as f64).ceil() as u64).min(count);
            if b0 >= b1 {
                cols.push(None);
                continue;
            }
            max_per = max_per.max((b1 - b0) as u32);
            let (mut min, mut max, mut sq) = (i16::MAX, i16::MIN, 0f64);
            for b in b0..b1 {
                let pk = self.peak(level, b as usize, channel);
                min = min.min(pk.min);
                max = max.max(pk.max);
                sq += f64::from(pk.rms) * f64::from(pk.rms);
            }
            cols.push(Some(Column {
                min,
                max,
                rms: (sq / (b1 - b0) as f64).sqrt().round() as u16,
            }));
        }
        Some(Columns {
            level,
            max_buckets_per_pixel: max_per,
            columns: cols,
        })
    }

    /// Computes peak columns across an edited timeline window `[from_edited, to_edited)` at
    /// `columns` resolution, mapping edited time back through `plan` (cuts skipped, silences and
    /// nudge gaps marked and zeroed).
    ///
    /// Uses the pyramid's coarsest suitable level (or level 0 when `spp < 64`). Returns an error if
    /// `channel` is out of range or `from_edited > to_edited`.
    pub fn edited_columns(
        &self,
        channel: u16,
        plan: &TrackPlan,
        from_edited: u64,
        to_edited: u64,
        columns: usize,
    ) -> Result<EditedColumns> {
        self.edited_columns_with_wav(None, channel, plan, from_edited, to_edited, columns)
    }

    /// Computes edited-time peak columns for `track` using an [`EditState`].
    pub fn edited_columns_for_state(
        &self,
        channel: u16,
        track: &str,
        state: &EditState,
        from_edited: u64,
        to_edited: u64,
        columns: usize,
    ) -> Result<EditedColumns> {
        let plan = state.plan_track(track, self.frames);
        self.edited_columns(channel, &plan, from_edited, to_edited, columns)
    }

    /// Computes edited-time peak columns for `track` using an [`EditList`].
    pub fn edited_columns_for_edits(
        &self,
        channel: u16,
        track: &str,
        edits: &EditList,
        from_edited: u64,
        to_edited: u64,
        columns: usize,
    ) -> Result<EditedColumns> {
        self.edited_columns_for_state(
            channel,
            track,
            edits.state(),
            from_edited,
            to_edited,
            columns,
        )
    }

    /// Like [`Pyramid::edited_columns`], but when `wav` is `Some` and the resolution is finer
    /// than [`BASE_FRAMES`] (64 frames per column), reads raw samples from the WAV/RF64 file for
    /// sample-exact min/max/RMS across cut and silence boundaries.
    pub fn edited_columns_with_wav(
        &self,
        wav: Option<&Path>,
        channel: u16,
        plan: &TrackPlan,
        from_edited: u64,
        to_edited: u64,
        columns: usize,
    ) -> Result<EditedColumns> {
        if channel >= self.channels {
            return Err(Error::Invalid(format!(
                "channel {channel} out of range (track has {})",
                self.channels
            )));
        }
        if from_edited > to_edited {
            return Err(Error::Invalid(
                "from_edited must not exceed to_edited".into(),
            ));
        }
        if columns == 0 {
            return Ok(EditedColumns {
                level: 0,
                max_buckets_per_pixel: 0,
                columns: Vec::new(),
            });
        }
        if from_edited == to_edited {
            return Ok(EditedColumns {
                level: 0,
                max_buckets_per_pixel: 0,
                columns: vec![None; columns],
            });
        }

        let window = to_edited - from_edited;
        let spp = window as f64 / columns as f64;
        let base_level = match select(spp) {
            Detail::Level { level, .. } => level,
            Detail::Raw | Detail::Samples => 0,
        };

        let mut raw_reader = if spp < BASE_FRAMES as f64 {
            match wav {
                Some(path) => {
                    let r = parse_wav(path)?;
                    if r.channels != self.channels {
                        return Err(Error::Invalid(format!(
                            "WAV has {} channels, pyramid has {}",
                            r.channels, self.channels
                        )));
                    }
                    Some(r)
                }
                None => None,
            }
        } else {
            None
        };

        let track_end = plan.pieces.last().map_or(0, |p| p.out_at() + p.frames());
        let mut piece_cursor = plan
            .pieces
            .partition_point(|p| p.out_at() + p.frames() <= from_edited);
        let mut max_per = 0u32;
        let mut cols = Vec::with_capacity(columns);
        let mut scratch = Vec::new();

        for p in 0..columns {
            let col_lo_f = from_edited as f64 + p as f64 * spp;
            let col_hi_f = if p + 1 == columns {
                to_edited as f64
            } else {
                from_edited as f64 + (p + 1) as f64 * spp
            };
            let ef_lo = (col_lo_f.floor() as u64).max(from_edited);
            let ef_hi = (col_hi_f.ceil() as u64).max(ef_lo + 1).min(to_edited);

            if ef_lo >= track_end || ef_lo >= to_edited {
                cols.push(None);
                continue;
            }
            let covered_hi = ef_hi.min(track_end);

            while piece_cursor < plan.pieces.len()
                && plan.pieces[piece_cursor].out_at() + plan.pieces[piece_cursor].frames() <= ef_lo
            {
                piece_cursor += 1;
            }

            let mut acc = ColAccum::default();
            let mut cursor_out = ef_lo;
            let mut idx = piece_cursor;

            while idx < plan.pieces.len() {
                let piece = &plan.pieces[idx];
                let p_start = piece.out_at();
                let p_end = p_start + piece.frames();
                if p_start >= covered_hi {
                    break;
                }
                if p_end <= cursor_out {
                    idx += 1;
                    continue;
                }
                if p_start > cursor_out {
                    acc.push_silence(p_start - cursor_out, SilenceFill::Digital);
                    cursor_out = p_start;
                }
                let o_lo = cursor_out;
                let o_hi = covered_hi.min(p_end);
                if o_lo < o_hi {
                    let span = o_hi - o_lo;
                    match *piece {
                        Piece::Source { out_at, from, .. } => {
                            let raw_lo = from + (o_lo - out_at);
                            let raw_hi = (from + (o_hi - out_at)).min(self.frames);
                            if raw_lo < raw_hi {
                                let avail = raw_hi - raw_lo;
                                if let Some(reader) = raw_reader.as_mut() {
                                    let wav_hi = raw_hi.min(reader.frames);
                                    if raw_lo < wav_hi {
                                        let (mn, mx, sq) = reader.range_stats(
                                            raw_lo,
                                            wav_hi,
                                            channel,
                                            &mut scratch,
                                        )?;
                                        acc.push_raw(mn, mx, sq, (wav_hi - raw_lo) as f64);
                                    }
                                    if wav_hi < raw_hi {
                                        acc.push_silence(raw_hi - wav_hi, SilenceFill::Digital);
                                    }
                                } else {
                                    let seg_level = level_for_span(avail).min(base_level);
                                    let bf = bucket_frames(seg_level);
                                    let count = self.bucket_count(seg_level) as u64;
                                    let b0 = raw_lo / bf;
                                    let b1 = raw_hi.div_ceil(bf).min(count);
                                    if b0 < b1 {
                                        let (mut mn, mut mx, mut sq) = (i16::MAX, i16::MIN, 0f64);
                                        for b in b0..b1 {
                                            let pk = self.peak(seg_level, b as usize, channel);
                                            mn = mn.min(pk.min);
                                            mx = mx.max(pk.max);
                                            sq += f64::from(pk.rms) * f64::from(pk.rms);
                                        }
                                        let mean_sq = sq / (b1 - b0) as f64;
                                        acc.push_buckets(mn, mx, mean_sq, avail as f64);
                                        acc.buckets += (b1 - b0) as u32;
                                    } else {
                                        acc.push_silence(avail, SilenceFill::Digital);
                                    }
                                }
                                if avail < span {
                                    acc.push_silence(span - avail, SilenceFill::Digital);
                                }
                            } else {
                                acc.push_silence(span, SilenceFill::Digital);
                            }
                        }
                        Piece::Silence { fill, .. } => {
                            acc.push_silence(span, fill);
                        }
                    }
                    cursor_out = o_hi;
                }
                idx += 1;
            }

            if cursor_out < covered_hi {
                acc.push_silence(covered_hi - cursor_out, SilenceFill::Digital);
            }

            max_per = max_per.max(acc.buckets);
            cols.push(acc.finish());
        }

        Ok(EditedColumns {
            level: base_level,
            max_buckets_per_pixel: max_per,
            columns: cols,
        })
    }

    /// Reads a pyramid from a `.nvpk` file. A cut-off last record (a crash) is ignored.
    pub fn read(path: &Path) -> Result<Pyramid> {
        Ok(Self::read_log(path)?.0)
    }

    /// Like [`Pyramid::read`], and also says how far the whole records reached, so a file that
    /// is still growing (a take being recorded) can be read on with [`Pyramid::read_more`].
    pub fn read_log(path: &Path) -> Result<(Pyramid, PeakLog)> {
        let mut f = BufReader::new(File::open(path)?);
        let mut h = [0u8; FILE_HEADER as usize];
        f.read_exact(&mut h)
            .map_err(|_| Error::Invalid("peak file too short".into()))?;
        let head = Header::parse(&h)?;
        let mut pyr = Pyramid {
            channels: head.channels,
            rate: head.rate,
            frames: head.frames,
            levels: vec![Vec::new(); LEVELS],
            complete: head.complete,
        };
        let mut log = PeakLog {
            offset: FILE_HEADER,
            tail: false,
            bytes_read: FILE_HEADER,
        };
        read_records(&mut f, &mut pyr.levels, &mut log);
        Ok((pyr, log))
    }

    /// Reads on in a peak file read before with [`Pyramid::read_log`]: the header again (frame
    /// count, complete) and only the records added after `log.offset`. Fails, and leaves `self`
    /// alone, when the file can not simply have grown (it is shorter, it is another stream, or
    /// its partial last buckets were already read): read the whole file then.
    pub fn read_more(&mut self, path: &Path, log: &mut PeakLog) -> Result<()> {
        if log.tail {
            return Err(Error::Invalid("peak file was already finished".into()));
        }
        let mut file = File::open(path)?;
        if file.metadata()?.len() < log.offset {
            return Err(Error::Invalid("peak file got shorter".into()));
        }
        let mut h = [0u8; FILE_HEADER as usize];
        file.read_exact(&mut h)
            .map_err(|_| Error::Invalid("peak file too short".into()))?;
        let head = Header::parse(&h)?;
        if head.channels != self.channels || head.rate != self.rate {
            return Err(Error::Invalid("peak file was replaced".into()));
        }
        file.seek(SeekFrom::Start(log.offset))?;
        let mut f = BufReader::new(file);
        let mut levels = std::mem::take(&mut self.levels);
        log.bytes_read += FILE_HEADER;
        read_records(&mut f, &mut levels, log);
        self.levels = levels;
        self.frames = head.frames;
        self.complete = head.complete;
        Ok(())
    }

    /// Bytes this pyramid takes in memory (for a cache with a limit).
    pub fn heap_bytes(&self) -> usize {
        self.levels
            .iter()
            .map(|l| l.capacity() * std::mem::size_of::<Peak>())
            .sum::<usize>()
            + std::mem::size_of::<Pyramid>()
    }
}

/// How far [`Pyramid::read_log`] / [`Pyramid::read_more`] got in a `.nvpk` file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PeakLog {
    /// Byte offset just after the last whole record.
    pub offset: u64,
    /// The partial last buckets (written when the file is finished) were read: nothing more can
    /// be added to this pyramid from the same file.
    pub tail: bool,
    /// Bytes read from the file so far, over all reads (for the tests and the cache).
    pub bytes_read: u64,
}

struct Header {
    channels: u16,
    rate: u32,
    frames: u64,
    complete: bool,
}

impl Header {
    fn parse(h: &[u8; FILE_HEADER as usize]) -> Result<Header> {
        if &h[..4] != MAGIC {
            return Err(Error::Invalid("not a peak file".into()));
        }
        let version = u16::from_le_bytes([h[4], h[5]]);
        if version != PEAKS_VERSION {
            return Err(Error::Invalid(format!(
                "peak file version {version}, this version reads {PEAKS_VERSION}"
            )));
        }
        let channels = u16::from_le_bytes([h[6], h[7]]);
        if channels == 0 {
            return Err(Error::Invalid("peak file with 0 channels".into()));
        }
        let flags = u32::from_le_bytes(h[20..24].try_into().expect("4 bytes"));
        Ok(Header {
            channels,
            rate: u32::from_le_bytes(h[8..12].try_into().expect("4 bytes")),
            frames: u64::from_le_bytes(h[12..20].try_into().expect("8 bytes")),
            complete: flags & FLAG_COMPLETE != 0,
        })
    }
}

/// Reads whole records from `f` (positioned at `log.offset`) into `levels`, and moves
/// `log.offset` past them. A record that is cut off (a crash, or a writer halfway through an
/// append) is left for the next read.
fn read_records(f: &mut impl Read, levels: &mut [Vec<Peak>], log: &mut PeakLog) {
    let mut buf = Vec::new();
    loop {
        let mut rec = [0u8; 5];
        if f.read_exact(&mut rec).is_err() {
            break;
        }
        let level = usize::from(rec[0] & !TAIL);
        let n = u32::from_le_bytes(rec[1..5].try_into().expect("4 bytes")) as usize;
        if level >= LEVELS {
            break;
        }
        buf.resize(n * 6, 0);
        if f.read_exact(&mut buf).is_err() {
            break; // cut off by a crash
        }
        let (chunks, _) = buf.as_chunks::<6>();
        levels[level].extend(chunks.iter().map(|c| Peak {
            min: i16::from_le_bytes([c[0], c[1]]),
            max: i16::from_le_bytes([c[2], c[3]]),
            rms: u16::from_le_bytes([c[4], c[5]]),
        }));
        let len = 5 + (n as u64) * 6;
        log.offset += len;
        log.bytes_read += len;
        if rec[0] & TAIL != 0 {
            log.tail = true;
        }
    }
}

/// Builds the pyramid from interleaved `f32` blocks, as they arrive.
pub struct PeakBuilder {
    channels: u16,
    rate: u32,
    frames: u64,
    /// Finished buckets, `[level][bucket * channels + channel]`.
    done: Vec<Vec<Peak>>,
    /// The bucket in progress on each level: frames in it, and one accumulator per channel.
    acc: Vec<(u64, Vec<Acc>)>,
    /// How many `done` entries per level a [`PeakWriter`] already wrote.
    written: Vec<usize>,
}

impl PeakBuilder {
    pub fn new(channels: u16, rate: u32) -> PeakBuilder {
        let ch = usize::from(channels.max(1));
        PeakBuilder {
            channels: channels.max(1),
            rate,
            frames: 0,
            done: vec![Vec::new(); LEVELS],
            acc: (0..LEVELS).map(|_| (0, vec![Acc::EMPTY; ch])).collect(),
            written: vec![0; LEVELS],
        }
    }

    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// Channels per frame.
    pub fn channels(&self) -> u16 {
        self.channels
    }

    /// Sample rate in Hz.
    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// Adds interleaved samples (a whole number of frames; extra samples are ignored).
    pub fn push(&mut self, samples: &[f32]) {
        let ch = usize::from(self.channels);
        for frame in samples.chunks_exact(ch) {
            for (a, &s) in self.acc[0].1.iter_mut().zip(frame) {
                let s = if s.is_finite() {
                    s.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                a.min = a.min.min(s);
                a.max = a.max.max(s);
                a.sumsq += f64::from(s) * f64::from(s);
            }
            self.acc[0].0 += 1;
            self.frames += 1;
            if self.acc[0].0 == BASE_FRAMES {
                self.complete(0);
            }
        }
    }

    /// Adds `frames` frames of silence.
    pub fn push_silence(&mut self, frames: u64) {
        let block = vec![0.0f32; usize::from(self.channels) * 4096];
        let mut left = frames;
        while left > 0 {
            let n = left.min(4096) as usize;
            self.push(&block[..n * usize::from(self.channels)]);
            left -= n as u64;
        }
    }

    fn complete(&mut self, level: usize) {
        let n = self.acc[level].0;
        let accs = std::mem::replace(
            &mut self.acc[level].1,
            vec![Acc::EMPTY; usize::from(self.channels)],
        );
        self.acc[level].0 = 0;
        for a in &accs {
            self.done[level].push(a.peak(n));
        }
        if level + 1 < LEVELS {
            for (up, a) in self.acc[level + 1].1.iter_mut().zip(&accs) {
                up.merge(a);
            }
            self.acc[level + 1].0 += n;
            if self.acc[level + 1].0 == bucket_frames(level + 1) {
                self.complete(level + 1);
            }
        }
    }

    /// The partial bucket at the end of each level: the frames not yet in a full bucket.
    fn tails(&self) -> Vec<Option<Vec<Peak>>> {
        let ch = usize::from(self.channels);
        let mut carry = vec![Acc::EMPTY; ch];
        let mut n = 0u64;
        let mut out = Vec::with_capacity(LEVELS);
        for (level_n, accs) in &self.acc {
            for (c, a) in carry.iter_mut().zip(accs) {
                c.merge(a);
            }
            n += level_n;
            out.push((n > 0).then(|| carry.iter().map(|a| a.peak(n)).collect()));
        }
        out
    }

    /// The pyramid so far, with the partial last bucket of each level included.
    pub fn pyramid(&self) -> Pyramid {
        let mut levels = self.done.clone();
        for (l, t) in self.tails().into_iter().enumerate() {
            if let Some(t) = t {
                levels[l].extend(t);
            }
        }
        Pyramid {
            channels: self.channels,
            rate: self.rate,
            frames: self.frames,
            levels,
            complete: true,
        }
    }
}

/// A [`PeakBuilder`] that also appends to a `.nvpk` file.
///
/// The file is a log: records of finished buckets are appended on [`PeakWriter::flush`], and the
/// partial buckets at the ends of the levels on [`PeakWriter::finish`]. A crash loses at most the
/// buckets after the last flush; the rest is readable.
pub struct PeakWriter {
    builder: PeakBuilder,
    file: File,
}

impl PeakWriter {
    /// Creates the file (and the `peaks` folder). An old file is replaced.
    pub fn create(path: &Path, channels: u16, rate: u32) -> Result<PeakWriter> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            fs::create_dir_all(dir)?;
        }
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        let w = PeakWriter {
            builder: PeakBuilder::new(channels, rate),
            file,
        };
        w.write_header(false)?;
        Ok(w)
    }

    fn write_header(&self, complete: bool) -> Result<()> {
        let mut h = Vec::with_capacity(FILE_HEADER as usize);
        h.extend_from_slice(MAGIC);
        h.extend_from_slice(&PEAKS_VERSION.to_le_bytes());
        h.extend_from_slice(&self.builder.channels.to_le_bytes());
        h.extend_from_slice(&self.builder.rate.to_le_bytes());
        h.extend_from_slice(&self.builder.frames.to_le_bytes());
        h.extend_from_slice(&(if complete { FLAG_COMPLETE } else { 0 }).to_le_bytes());
        h.resize(FILE_HEADER as usize, 0);
        self.file.write_all_at(&h, 0)?;
        Ok(())
    }

    /// Adds interleaved samples.
    pub fn push(&mut self, samples: &[f32]) {
        self.builder.push(samples);
    }

    pub fn push_silence(&mut self, frames: u64) {
        self.builder.push_silence(frames);
    }

    pub fn builder(&self) -> &PeakBuilder {
        &self.builder
    }

    fn record(buf: &mut Vec<u8>, tag: u8, peaks: &[Peak]) {
        buf.push(tag);
        buf.extend_from_slice(&((peaks.len()) as u32).to_le_bytes());
        for p in peaks {
            buf.extend_from_slice(&p.min.to_le_bytes());
            buf.extend_from_slice(&p.max.to_le_bytes());
            buf.extend_from_slice(&p.rms.to_le_bytes());
        }
    }

    /// Appends the buckets finished since the last call and updates the frame count in the header
    /// (call it with the take's header flush, about once a second).
    pub fn flush(&mut self) -> Result<()> {
        let mut buf = Vec::new();
        for l in 0..LEVELS {
            let from = self.builder.written[l];
            let done = &self.builder.done[l];
            if done.len() > from {
                Self::record(&mut buf, l as u8, &done[from..]);
                self.builder.written[l] = done.len();
            }
        }
        self.file.seek(SeekFrom::End(0))?;
        self.file.write_all(&buf)?;
        self.write_header(false)
    }

    /// Writes the partial buckets, marks the file complete and returns the pyramid.
    pub fn finish(mut self) -> Result<Pyramid> {
        self.flush()?;
        let mut buf = Vec::new();
        for (l, t) in self.builder.tails().into_iter().enumerate() {
            if let Some(t) = t {
                Self::record(&mut buf, l as u8 | TAIL, &t);
            }
        }
        self.file.seek(SeekFrom::End(0))?;
        self.file.write_all(&buf)?;
        self.write_header(true)?;
        self.file.sync_data()?;
        Ok(self.builder.pyramid())
    }

    /// Starts the peak file of a take that is continued ("Continue this take") at `frames`:
    /// everything up to the last whole bucket of the top level is taken from `old` (the take's
    /// pyramid from before, read before this file is replaced), and only the frames after that
    /// (at most [`bucket_frames`]`(LEVELS - 1)`, about 6 minutes at 48 kHz) are read again from
    /// `wav`. Without a usable `old` the whole of `wav` is read. The result is the same as
    /// reading all of `wav`. Returns the writer and how many frames were read from `wav`.
    pub fn resume(
        path: &Path,
        wav: &Path,
        channels: u16,
        rate: u32,
        old: Option<&Pyramid>,
        frames: u64,
    ) -> Result<(PeakWriter, u64)> {
        let mut w = PeakWriter::create(path, channels, rate)?;
        let ch = usize::from(w.builder.channels);
        let top = bucket_frames(LEVELS - 1);
        let keep = (frames / top) * top;
        let usable = old.is_some_and(|p| {
            p.channels == w.builder.channels
                && p.rate == rate
                && p.frames >= keep
                && (0..LEVELS).all(|l| p.bucket_count(l) as u64 >= keep / bucket_frames(l))
        });
        let start = match old {
            Some(p) if usable && keep > 0 => {
                for (l, done) in w.builder.done.iter_mut().enumerate() {
                    let n = (keep / bucket_frames(l)) as usize * ch;
                    done.extend_from_slice(&p.levels[l][..n]);
                }
                w.builder.frames = keep;
                keep
            }
            _ => 0,
        };
        let mut read = 0u64;
        if frames > start {
            let mut r = parse_wav(wav)?;
            if r.channels != w.builder.channels {
                return Err(Error::Invalid(format!(
                    "WAV has {} channels, peak file has {}",
                    r.channels, w.builder.channels
                )));
            }
            let end = frames.min(r.frames);
            let frame_bytes = ch * r.bytes_per_sample;
            r.file
                .seek(SeekFrom::Start(r.data_start + start * frame_bytes as u64))?;
            let block = 1usize << 16;
            let mut bytes = vec![0u8; block * frame_bytes];
            let mut samples = vec![0f32; block * ch];
            let mut pos = start;
            while pos < end {
                let n = (end - pos).min(block as u64) as usize;
                let nb = n * frame_bytes;
                r.file.read_exact(&mut bytes[..nb])?;
                for (s, b) in samples[..n * ch]
                    .iter_mut()
                    .zip(bytes[..nb].chunks_exact(r.bytes_per_sample))
                {
                    *s = decode_sample(r.float, r.bytes_per_sample, b);
                }
                w.builder.push(&samples[..n * ch]);
                pos += n as u64;
            }
            read = pos - start;
        }
        w.flush()?;
        Ok((w, read))
    }
}

/// Picks the coarsest level whose bucket size is at most `span` frames (`0` when `< 64`).
fn level_for_span(span: u64) -> usize {
    let mut level = 0;
    while level + 1 < LEVELS && bucket_frames(level + 1) <= span {
        level += 1;
    }
    level
}

struct ColAccum {
    min: i16,
    max: i16,
    weighted_sq: f64,
    frames: f64,
    has_audio: bool,
    has_digital: bool,
    has_room_tone: bool,
    buckets: u32,
}

impl Default for ColAccum {
    fn default() -> Self {
        Self {
            min: i16::MAX,
            max: i16::MIN,
            weighted_sq: 0.0,
            frames: 0.0,
            has_audio: false,
            has_digital: false,
            has_room_tone: false,
            buckets: 0,
        }
    }
}

impl ColAccum {
    fn push_buckets(&mut self, mn: i16, mx: i16, mean_sq: f64, frames: f64) {
        self.min = self.min.min(mn);
        self.max = self.max.max(mx);
        self.weighted_sq += mean_sq * frames;
        self.frames += frames;
        self.has_audio = true;
    }

    fn push_raw(&mut self, mn: i16, mx: i16, sum_norm_sq: f64, frames: f64) {
        self.min = self.min.min(mn);
        self.max = self.max.max(mx);
        // Peak RMS is scaled to 0..=65535 for full scale.
        self.weighted_sq += sum_norm_sq * (65535.0 * 65535.0);
        self.frames += frames;
        self.has_audio = true;
    }

    fn push_silence(&mut self, frames: u64, fill: SilenceFill) {
        if frames == 0 {
            return;
        }
        self.min = self.min.min(0);
        self.max = self.max.max(0);
        self.frames += frames as f64;
        match fill {
            SilenceFill::Digital => self.has_digital = true,
            SilenceFill::RoomTone => self.has_room_tone = true,
        }
    }

    fn finish(self) -> Option<EditedColumn> {
        if self.frames <= 0.0 {
            return None;
        }
        let kind = match (self.has_audio, self.has_digital, self.has_room_tone) {
            (true, false, false) => ColumnKind::Audio,
            (true, _, _) => ColumnKind::Mixed,
            (false, _, true) => ColumnKind::RoomToneSilence,
            (false, true, false) => ColumnKind::DigitalSilence,
            (false, false, false) => return None,
        };
        let rms = (self.weighted_sq / self.frames)
            .sqrt()
            .round()
            .clamp(0.0, 65535.0) as u16;
        Some(EditedColumn {
            min: self.min,
            max: self.max,
            rms,
            kind,
        })
    }
}

/// Reads the audio of a WAV or RF64 file in blocks.
struct WavReader {
    file: BufReader<File>,
    channels: u16,
    rate: u32,
    bytes_per_sample: usize,
    float: bool,
    frames: u64,
    data_start: u64,
}

fn decode_sample(float: bool, bytes_per_sample: usize, b: &[u8]) -> f32 {
    match (float, bytes_per_sample) {
        (true, _) => f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        (false, 2) => f32::from(i16::from_le_bytes([b[0], b[1]])) / 32768.0,
        _ => {
            let v = i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8;
            v as f32 / 8_388_608.0
        }
    }
}

impl WavReader {
    fn range_stats(
        &mut self,
        from: u64,
        to: u64,
        channel: u16,
        scratch: &mut Vec<u8>,
    ) -> Result<(i16, i16, f64)> {
        let ch = usize::from(self.channels);
        let frame_bytes = ch * self.bytes_per_sample;
        let offset = self.data_start + from * frame_bytes as u64;
        self.file.seek(SeekFrom::Start(offset))?;
        let mut left = to.saturating_sub(from);
        let mut mn = f32::INFINITY;
        let mut mx = f32::NEG_INFINITY;
        let mut sumsq = 0.0f64;
        let max_chunk_frames = 4096u64;
        while left > 0 {
            let n = left.min(max_chunk_frames) as usize;
            let nb = n * frame_bytes;
            scratch.resize(nb, 0);
            self.file.read_exact(&mut scratch[..nb])?;
            for frame_bytes_slice in scratch[..nb].chunks_exact(frame_bytes) {
                let start = usize::from(channel) * self.bytes_per_sample;
                let s = decode_sample(
                    self.float,
                    self.bytes_per_sample,
                    &frame_bytes_slice[start..start + self.bytes_per_sample],
                );
                let s = if s.is_finite() {
                    s.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                mn = mn.min(s);
                mx = mx.max(s);
                sumsq += f64::from(s) * f64::from(s);
            }
            left -= n as u64;
        }
        Ok((quantize(mn), quantize(mx), sumsq))
    }
}

fn parse_wav(path: &Path) -> Result<WavReader> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    let mut riff = [0u8; 12];
    f.read_exact(&mut riff)
        .map_err(|_| Error::Invalid("not a WAV file".into()))?;
    if (&riff[..4] != b"RIFF" && &riff[..4] != b"RF64") || &riff[8..12] != b"WAVE" {
        return Err(Error::Invalid("not a WAV file".into()));
    }
    let mut pos = 12u64;
    let mut ds64_data: Option<u64> = None;
    let mut fmt: Option<(u16, u16, u32, u16)> = None;
    while pos + 8 <= len {
        let mut ch = [0u8; 8];
        f.seek(SeekFrom::Start(pos))?;
        f.read_exact(&mut ch)?;
        let size = u64::from(u32::from_le_bytes(ch[4..8].try_into().expect("4 bytes")));
        let body = pos + 8;
        match &ch[..4] {
            b"ds64" if size >= 16 => {
                let mut b = [0u8; 16];
                f.read_exact(&mut b)?;
                ds64_data = Some(u64::from_le_bytes(b[8..16].try_into().expect("8 bytes")));
            }
            b"fmt " if size >= 16 => {
                let mut b = [0u8; 16];
                f.read_exact(&mut b)?;
                fmt = Some((
                    u16::from_le_bytes([b[0], b[1]]),
                    u16::from_le_bytes([b[2], b[3]]),
                    u32::from_le_bytes(b[4..8].try_into().expect("4 bytes")),
                    u16::from_le_bytes([b[14], b[15]]),
                ));
            }
            b"data" => {
                let (tag, channels, rate, bits) =
                    fmt.ok_or_else(|| Error::Invalid("WAV data before fmt".into()))?;
                let bytes = (bits / 8) as usize;
                let float = tag == 3;
                let ok = matches!((tag, bits), (1, 16 | 24) | (3, 32));
                if !ok || channels == 0 {
                    return Err(Error::Invalid(format!(
                        "WAV format {tag}/{bits} bit is not supported for peaks"
                    )));
                }
                let mut data = if size == u64::from(u32::MAX) {
                    ds64_data.unwrap_or(len - body)
                } else {
                    size
                };
                data = data.min(len - body);
                let frames = data / (bytes as u64 * u64::from(channels));
                f.seek(SeekFrom::Start(body))?;
                return Ok(WavReader {
                    file: BufReader::with_capacity(1 << 16, f),
                    channels,
                    rate,
                    bytes_per_sample: bytes,
                    float,
                    frames,
                    data_start: body,
                });
            }
            _ => {}
        }
        pos = body + size + (size & 1);
    }
    Err(Error::Invalid("WAV file without audio".into()))
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
static ACTIVE_REBUILDS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Number of background peak rebuild threads currently running.
pub fn active_rebuilds() -> usize {
    ACTIVE_REBUILDS.load(Ordering::Acquire)
}

struct ActiveRebuildGuard;

impl ActiveRebuildGuard {
    fn enter() -> Self {
        ACTIVE_REBUILDS.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for ActiveRebuildGuard {
    fn drop(&mut self) {
        ACTIVE_REBUILDS.fetch_sub(1, Ordering::AcqRel);
    }
}

fn temp_peaks_path(dest: &Path) -> PathBuf {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("peaks.nvpk");
    let tmp_name = format!(".{name}.tmp.{pid}.{seq}");
    match dest.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    }
}

struct TempFileGuard(Option<PathBuf>);

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Builds a pyramid from a WAV/RF64 file (16/24-bit PCM or 32-bit float), in blocks.
/// `progress(done_frames, total_frames)` is called about every 64 k frames; return `false` to
/// cancel (the result is then `Ok(None)`). With `out`, the `.nvpk` file is written atomically via
/// a temporary file and rename so cancelling or failing never corrupts an existing file.
pub fn rebuild_from_wav(
    wav: &Path,
    out: Option<&Path>,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<Option<Pyramid>> {
    let mut r = parse_wav(wav)?;
    let (mut guard, tmp_path, mut writer) = match out {
        Some(dest) => {
            let tmp = temp_peaks_path(dest);
            let guard = TempFileGuard::new(tmp.clone());
            let w = PeakWriter::create(&tmp, r.channels, r.rate)?;
            (Some(guard), Some(tmp), Some(w))
        }
        None => (None, None, None),
    };
    let mut builder = PeakBuilder::new(r.channels, r.rate);
    let ch = usize::from(r.channels);
    let block_frames = 1 << 16;
    let mut bytes = vec![0u8; block_frames * ch * r.bytes_per_sample];
    let mut samples = vec![0f32; block_frames * ch];
    let mut done = 0u64;
    while done < r.frames {
        let n = (r.frames - done).min(block_frames as u64) as usize;
        let nb = n * ch * r.bytes_per_sample;
        r.file.read_exact(&mut bytes[..nb])?;
        for (s, b) in samples[..n * ch]
            .iter_mut()
            .zip(bytes[..nb].chunks_exact(r.bytes_per_sample))
        {
            *s = decode_sample(r.float, r.bytes_per_sample, b);
        }
        match writer.as_mut() {
            Some(w) => {
                w.push(&samples[..n * ch]);
                w.flush()?;
            }
            None => builder.push(&samples[..n * ch]),
        }
        done += n as u64;
        if !progress(done, r.frames) {
            drop(writer);
            drop(guard);
            return Ok(None);
        }
    }
    let pyramid = match writer {
        Some(w) => {
            let p = w.finish()?;
            if let (Some(tmp), Some(dest)) = (tmp_path.as_ref(), out) {
                fs::rename(tmp, dest)?;
            }
            if let Some(g) = guard.as_mut() {
                g.disarm();
            }
            p
        }
        None => builder.pyramid(),
    };
    Ok(Some(pyramid))
}

/// Called on the rebuild thread when a [`PeakRebuild`] ends (`Ok(None)` when cancelled).
pub type RebuildDone = Box<dyn FnOnce(&Result<Option<Pyramid>>) + Send>;

/// Background worker handle for rebuilding a peak pyramid from a WAV/RF64 file.
///
/// Runs on a dedicated OS thread that exits as soon as the rebuild finishes, fails, or is
/// cancelled (zero idle threads). When `out` is `Some`, writes atomically via temp file + rename.
/// Dropping this handle cancels and joins the worker thread.
pub struct PeakRebuild {
    cancel: Arc<AtomicBool>,
    progress_bits: Arc<AtomicU32>,
    join: Option<JoinHandle<Result<Option<Pyramid>>>>,
}

impl PeakRebuild {
    /// Spawns a background rebuild thread for `wav`, optionally writing `.nvpk` atomically to
    /// `out`.
    pub fn spawn(wav: impl Into<PathBuf>, out: Option<PathBuf>) -> Result<Self> {
        Self::spawn_with(wav, out, Arc::new(AtomicBool::new(false)), None)
    }

    /// Spawns a background rebuild thread with an explicit cancellation flag and optional progress
    /// callback receiving values in `0.0..=1.0`.
    pub fn spawn_with(
        wav: impl Into<PathBuf>,
        out: Option<PathBuf>,
        cancel: Arc<AtomicBool>,
        on_progress: Option<Box<dyn FnMut(f32) + Send>>,
    ) -> Result<Self> {
        Self::spawn_then(wav, out, cancel, on_progress, None)
    }

    /// Like [`PeakRebuild::spawn_with`], and calls `on_done` on the worker thread with the
    /// result once the file is in place (after the rename), just before the thread ends. The
    /// handle may be dropped from inside `on_done`: the thread is then left to end on its own.
    pub fn spawn_then(
        wav: impl Into<PathBuf>,
        out: Option<PathBuf>,
        cancel: Arc<AtomicBool>,
        mut on_progress: Option<Box<dyn FnMut(f32) + Send>>,
        on_done: Option<RebuildDone>,
    ) -> Result<Self> {
        let wav = wav.into();
        let progress_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        let cancel_worker = Arc::clone(&cancel);
        let progress_worker = Arc::clone(&progress_bits);

        let active = ActiveRebuildGuard::enter();
        let join = thread::Builder::new()
            .name("nv-peaks-rebuild".into())
            .spawn(move || {
                let _active = active;
                if cancel_worker.load(Ordering::Acquire) {
                    return Ok(None);
                }
                let mut last_reported = -1.0f32;
                let res = rebuild_from_wav(&wav, out.as_deref(), &mut |done, total| {
                    let frac = if total == 0 {
                        1.0
                    } else {
                        (done as f64 / total as f64).clamp(0.0, 1.0) as f32
                    };
                    progress_worker.store(frac.to_bits(), Ordering::Release);
                    last_reported = frac;
                    if let Some(cb) = on_progress.as_mut() {
                        cb(frac);
                    }
                    !cancel_worker.load(Ordering::Acquire)
                });
                if matches!(res, Ok(Some(_))) {
                    progress_worker.store(1.0f32.to_bits(), Ordering::Release);
                    if last_reported < 1.0
                        && let Some(cb) = on_progress.as_mut()
                    {
                        cb(1.0);
                    }
                }
                if let Some(done) = on_done {
                    done(&res);
                }
                res
            })?;

        Ok(Self {
            cancel,
            progress_bits,
            join: Some(join),
        })
    }

    /// Requests cancellation of the background rebuild.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
    }

    /// Returns the shared cancellation flag so callers can cancel from another thread.
    pub fn cancel_flag(&self) -> &Arc<AtomicBool> {
        &self.cancel
    }

    /// True once cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    /// Latest progress fraction in `0.0..=1.0`.
    pub fn progress(&self) -> f32 {
        f32::from_bits(self.progress_bits.load(Ordering::Acquire))
    }

    /// True once the worker thread has terminated.
    pub fn is_finished(&self) -> bool {
        self.join.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Waits for the worker thread to exit and returns the result (`Ok(None)` if cancelled).
    pub fn join(mut self) -> Result<Option<Pyramid>> {
        let Some(handle) = self.join.take() else {
            return Ok(None);
        };
        handle
            .join()
            .map_err(|_| Error::Invalid("peak rebuild thread panicked".into()))?
    }
}

impl Drop for PeakRebuild {
    fn drop(&mut self) {
        if let Some(handle) = self.join.take() {
            self.cancel.store(true, Ordering::Release);
            // Dropped on its own thread (from `on_done`): it ends right after, never join it.
            if handle.thread().id() != thread::current().id() {
                let _ = handle.join();
            }
        }
    }
}
