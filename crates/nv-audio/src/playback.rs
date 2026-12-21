//! Edited-time playback (`TrackPlan` / `PartPlan` auditioning) and pre-roll WAV streaming.
//!
//! # Design
//!
//! * [`TakeWavReader`] seeks and streams PCM (16/24/32-bit) and IEEE float (32/64-bit) RIFF/RF64
//!   WAV files in bounded chunks so multi-hour recordings never load into RAM.
//! * [`EditedAudioSource`] maps edited-time coordinates `[from_edited, to_edited)` through
//!   [`nv_record::edits::PartPlan`] / [`TrackPlan`], skipping cut segments, filling
//!   [`SilenceFill::Digital`] and [`SilenceFill::RoomTone`] spans (from `<take_dir>/room-tone.wav`
//!   with 50 ms crossfades), and applying 10 ms raised-cosine soft fades across cut boundaries.
//! * [`EnginePlayback`] runs a single on-demand `"nv-playback"` worker thread while audio is
//!   playing or paused and exits immediately when stopped or when playback reaches the end (**zero
//!   idle threads**). The audio output callback (`MonitorSink` / `FakeMonitorSink`) only pulls
//!   from a lock-free `rtrb` ringbuffer with zero heap allocations.

use crate::backend::{AudioError, MonitorSink};
use crate::monitor::{MAX_MONITOR_LEVEL_DB, MIN_MONITOR_LEVEL_DB, SoftStartRamp};
use crate::proto::{PlaybackStatus, RecordingTrackSpec, Report, TrackKind};
use nv_dsp::db_to_lin;
use nv_ipc::worker::{
    LISTEN_CHUNKS_DIR, LISTEN_DIR, LISTEN_LAG_WARNING, LISTEN_MANIFEST_FILE, ListenManifest,
    SCRATCH_DIR,
};
use nv_record::{EditList, EditState, Journal, PartPlan, Piece, SilenceFill, TrackPlan};
use std::collections::{HashMap, VecDeque};
use std::f64::consts::{FRAC_PI_2, PI};
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

/// Default soft-fade duration across edit cut boundaries (5 ms on each side = 10 ms total).
pub const DEFAULT_CUT_FADE_MS: f64 = 10.0;

/// Default crossfade duration when transitioning into/out of or looping room tone.
pub const DEFAULT_ROOM_TONE_FADE_MS: f64 = 50.0;

/// Audible scrubbing slice duration in milliseconds (research 05 §6.2).
pub const SCRUB_SLICE_MS: f64 = 40.0;

/// Raised-cosine crossfade / edge-fade duration for scrubbing slices in milliseconds.
const SCRUB_XFADE_MS: f64 = 8.0;

/// Frames pushed per scrub chunk (~5.3 ms at 48 kHz) so consecutive scrub updates crossfade promptly.
const SCRUB_CHUNK_FRAMES: usize = 256;

/// Room-tone WAV file name inside a take directory (matching `nv_export`).
pub const ROOM_TONE_FILE: &str = "room-tone.wav";

/// Edge soft fade applied to the start/end of an audition or pre-roll window to avoid clicks.
const WINDOW_EDGE_FADE_MS: f64 = 5.0;

/// Frames decoded and pushed per playback worker pass (~21.3 ms at 48 kHz).
const PLAYBACK_CHUNK_FRAMES: usize = 1024;

/// Maximum buffered audio kept ahead in the output ringbuffer (~200 ms at 48 kHz) so pause/stop
/// remain responsive while resisting thread scheduling jitter.
const TARGET_RING_BUFFER_FRAMES: usize = 9600;

fn err(msg: impl Into<String>) -> AudioError {
    AudioError(msg.into())
}

fn fade_frames(rate: u32, ms: f64) -> usize {
    if !ms.is_finite() || ms <= 0.0 || rate == 0 {
        return 0;
    }
    (f64::from(rate) * (ms / 1000.0)).round() as usize
}

// -----------------------------------------------------------------------------------------------
// Streaming WAV / RF64 reader
// -----------------------------------------------------------------------------------------------

/// Seekable streaming reader for WAV and RF64 files (`PCM` 16/24/32-bit, `IEEE float` 32/64-bit).
pub struct TakeWavReader {
    file: BufReader<File>,
    tag: u16,
    channels: u16,
    sample_rate: u32,
    bits: u16,
    data_offset: u64,
    frames: u64,
    cursor: u64,
    byte_buf: Vec<u8>,
}

impl TakeWavReader {
    /// Opens a WAV or RF64 file and parses its `fmt `, optional `ds64`, and `data` header.
    pub fn open(path: &Path) -> Result<Self, AudioError> {
        let mut file = BufReader::with_capacity(
            64 * 1024,
            File::open(path).map_err(|e| err(format!("cannot open {}: {e}", path.display())))?,
        );
        let hdr = parse_wav_header(&mut file, path)?;
        let frame_bytes = u64::from(hdr.channels) * u64::from(hdr.bits / 8);
        if frame_bytes == 0 {
            return Err(err(format!("{}: zero bytes per frame", path.display())));
        }
        let frames = hdr.data_bytes / frame_bytes;
        Ok(Self {
            file,
            tag: hdr.tag,
            channels: hdr.channels,
            sample_rate: hdr.sample_rate,
            bits: hdr.bits,
            data_offset: hdr.data_offset,
            frames,
            cursor: u64::MAX, // force initial seek on first read
            byte_buf: Vec::new(),
        })
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn channels(&self) -> u16 {
        self.channels
    }

    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// Decodes up to `frames` interleaved `f32` frames starting at `from` into `dst` (clearing
    /// `dst` first). Returns the number of whole frames decoded.
    pub fn read_frames_into(
        &mut self,
        from: u64,
        frames: u64,
        dst: &mut Vec<f32>,
    ) -> Result<u64, AudioError> {
        dst.clear();
        if from >= self.frames || frames == 0 {
            return Ok(0);
        }
        let avail = self.frames - from;
        let to_read = frames.min(avail);
        let bytes_per_sample = usize::from(self.bits / 8);
        let frame_bytes = usize::from(self.channels) * bytes_per_sample;
        let need_bytes = to_read as usize * frame_bytes;

        if self.cursor != from {
            self.file
                .seek(SeekFrom::Start(
                    self.data_offset + from * frame_bytes as u64,
                ))
                .map_err(|e| err(format!("WAV seek failed: {e}")))?;
        }
        self.byte_buf.resize(need_bytes, 0);
        self.file
            .read_exact(&mut self.byte_buf[..need_bytes])
            .map_err(|e| err(format!("WAV read failed: {e}")))?;
        self.cursor = from + to_read;

        dst.reserve(to_read as usize * usize::from(self.channels));
        decode_samples(self.tag, self.bits, &self.byte_buf[..need_bytes], dst)?;
        Ok(to_read)
    }
}

struct WavHeader {
    tag: u16,
    channels: u16,
    sample_rate: u32,
    bits: u16,
    data_offset: u64,
    data_bytes: u64,
}

fn u16le(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}

fn u32le(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

fn u64le(b: &[u8]) -> u64 {
    u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

const MAX_HEADER_CHUNK_BYTES: u64 = 1024 * 1024;

fn read_bytes<R: Read>(r: &mut R, n: usize, path: &Path) -> Result<Vec<u8>, AudioError> {
    if n as u64 > MAX_HEADER_CHUNK_BYTES {
        return Err(err(format!(
            "{}: WAV header chunk is unexpectedly large ({n} bytes)",
            path.display()
        )));
    }
    let mut v = vec![0u8; n];
    r.read_exact(&mut v).map_err(|e| {
        err(format!(
            "{}: unexpected EOF reading WAV: {e}",
            path.display()
        ))
    })?;
    Ok(v)
}

fn parse_wav_header<R: Read + Seek>(r: &mut R, path: &Path) -> Result<WavHeader, AudioError> {
    let head = read_bytes(r, 12, path)?;
    let rf64 = match &head[0..4] {
        b"RIFF" => false,
        b"RF64" => true,
        _ => return Err(err(format!("{}: not a RIFF/RF64 WAV file", path.display()))),
    };
    if &head[8..12] != b"WAVE" {
        return Err(err(format!("{}: not a WAVE file", path.display())));
    }
    let file_len = r
        .seek(SeekFrom::End(0))
        .map_err(|e| err(format!("{}: seek failed: {e}", path.display())))?;
    r.seek(SeekFrom::Start(12))
        .map_err(|e| err(format!("{}: seek failed: {e}", path.display())))?;

    let mut ds64_data: Option<u64> = None;
    let mut fmt: Option<(u16, u16, u32, u16)> = None;

    loop {
        let mut h = [0u8; 8];
        if r.read_exact(&mut h).is_err() {
            return Err(err(format!("{}: WAV has no data chunk", path.display())));
        }
        let id = [h[0], h[1], h[2], h[3]];
        let size = u64::from(u32le(&h[4..8]));
        match &id {
            b"ds64" if rf64 => {
                let b = read_bytes(r, size as usize, path)?;
                if b.len() >= 16 {
                    ds64_data = Some(u64le(&b[8..16]));
                }
                if size & 1 == 1 {
                    r.seek(SeekFrom::Current(1))
                        .map_err(|e| err(format!("{}: seek failed: {e}", path.display())))?;
                }
            }
            b"fmt " => {
                let b = read_bytes(r, size as usize, path)?;
                if b.len() < 16 {
                    return Err(err(format!("{}: short fmt chunk", path.display())));
                }
                let mut tag = u16le(&b[0..2]);
                if tag == 0xFFFE && b.len() >= 26 {
                    tag = u16le(&b[24..26]);
                }
                fmt = Some((tag, u16le(&b[2..4]), u32le(&b[4..8]), u16le(&b[14..16])));
                if size & 1 == 1 {
                    r.seek(SeekFrom::Current(1))
                        .map_err(|e| err(format!("{}: seek failed: {e}", path.display())))?;
                }
            }
            b"data" => {
                let (tag, channels, sample_rate, bits) =
                    fmt.ok_or_else(|| err(format!("{}: data chunk before fmt", path.display())))?;
                let ok = matches!((tag, bits), (1, 16 | 24 | 32) | (3, 32 | 64));
                if !ok || channels == 0 || sample_rate == 0 {
                    return Err(err(format!(
                        "{}: unsupported WAV format (tag={tag}, bits={bits}, ch={channels}, rate={sample_rate})",
                        path.display()
                    )));
                }
                let data_offset = r
                    .stream_position()
                    .map_err(|e| err(format!("{}: position failed: {e}", path.display())))?;
                let max_avail = file_len.saturating_sub(data_offset);
                let data_bytes = if size == u64::from(u32::MAX) {
                    ds64_data.unwrap_or(max_avail).min(max_avail)
                } else {
                    size.min(max_avail)
                };
                return Ok(WavHeader {
                    tag,
                    channels,
                    sample_rate,
                    bits,
                    data_offset,
                    data_bytes,
                });
            }
            _ => {
                let skip = size as i64 + (size & 1) as i64;
                r.seek(SeekFrom::Current(skip))
                    .map_err(|e| err(format!("{}: seek failed: {e}", path.display())))?;
            }
        }
    }
}

fn decode_samples(tag: u16, bits: u16, bytes: &[u8], out: &mut Vec<f32>) -> Result<(), AudioError> {
    match (tag, bits) {
        (1, 16) => {
            for &b in bytes.as_chunks::<2>().0 {
                out.push(f32::from(i16::from_le_bytes(b)) / 32768.0);
            }
        }
        (1, 24) => {
            for &b in bytes.as_chunks::<3>().0 {
                let v = i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8;
                out.push(v as f32 / 8_388_608.0);
            }
        }
        (1, 32) => {
            for &b in bytes.as_chunks::<4>().0 {
                let v = i32::from_le_bytes(b);
                out.push((f64::from(v) / 2_147_483_648.0) as f32);
            }
        }
        (3, 32) => {
            for &b in bytes.as_chunks::<4>().0 {
                let v = f32::from_le_bytes(b);
                out.push(if v.is_finite() { v } else { 0.0 });
            }
        }
        (3, 64) => {
            for &b in bytes.as_chunks::<8>().0 {
                let v = f64::from_le_bytes(b);
                out.push(if v.is_finite() { v as f32 } else { 0.0 });
            }
        }
        _ => {
            return Err(err(format!("unsupported WAV sample format ({tag}/{bits})")));
        }
    }
    Ok(())
}

// -----------------------------------------------------------------------------------------------
// Room-tone clip & crossfade helpers
// -----------------------------------------------------------------------------------------------

/// Stereo room-tone buffer prepared for looping at the playback sample rate.
#[derive(Clone)]
struct RoomToneClip {
    stereo: Vec<f32>,
    frames: usize,
    loop_xfade: usize,
}

impl RoomToneClip {
    fn load(path: &Path, target_rate: u32, fade_ms: f64) -> Result<Option<Self>, AudioError> {
        if !path.is_file() {
            return Ok(None);
        }
        let mut reader = TakeWavReader::open(path)?;
        let raw_frames = reader.frames();
        if raw_frames == 0 {
            return Ok(None);
        }
        let mut raw = Vec::new();
        reader.read_frames_into(0, raw_frames, &mut raw)?;
        let src_ch = usize::from(reader.channels());
        let mut stereo = Vec::with_capacity(raw_frames as usize * 2);
        for f in 0..raw_frames as usize {
            let (l, r) = to_stereo_frame(&raw[f * src_ch..(f + 1) * src_ch]);
            stereo.push(l);
            stereo.push(r);
        }
        if reader.sample_rate() != target_rate {
            stereo = linear_resample_stereo(&stereo, reader.sample_rate(), target_rate);
        }
        let frames = stereo.len() / 2;
        if frames == 0 {
            return Ok(None);
        }
        let loop_xfade = fade_frames(target_rate, fade_ms).min(frames / 4);
        Ok(Some(Self {
            stereo,
            frames,
            loop_xfade,
        }))
    }

    #[inline]
    fn sample_at(&self, offset_frames: u64) -> (f32, f32) {
        if self.frames == 0 {
            return (0.0, 0.0);
        }
        if self.loop_xfade == 0 || self.frames <= self.loop_xfade * 2 {
            let idx = (offset_frames as usize) % self.frames;
            return (self.stereo[idx * 2], self.stereo[idx * 2 + 1]);
        }
        let stride = self.frames - self.loop_xfade;
        let cycle = offset_frames as usize / stride;
        let pos = offset_frames as usize % stride;
        if cycle > 0 && pos < self.loop_xfade {
            let tail_idx = stride + pos;
            let t = (pos as f64 + 0.5) / self.loop_xfade as f64;
            let theta = t * FRAC_PI_2;
            let g_out = theta.cos() as f32;
            let g_in = theta.sin() as f32;
            let l = self.stereo[tail_idx * 2] * g_out + self.stereo[pos * 2] * g_in;
            let r = self.stereo[tail_idx * 2 + 1] * g_out + self.stereo[pos * 2 + 1] * g_in;
            (l, r)
        } else {
            (self.stereo[pos * 2], self.stereo[pos * 2 + 1])
        }
    }
}

fn linear_resample_stereo(src: &[f32], src_rate: u32, dst_rate: u32) -> Vec<f32> {
    let src_frames = src.len() / 2;
    if src_frames == 0 || src_rate == 0 || dst_rate == 0 {
        return Vec::new();
    }
    let dst_frames =
        ((src_frames as f64 * f64::from(dst_rate) / f64::from(src_rate)).round() as usize).max(1);
    let mut out = Vec::with_capacity(dst_frames * 2);
    for i in 0..dst_frames {
        let pos = i as f64 * f64::from(src_rate) / f64::from(dst_rate);
        let idx = (pos.floor() as usize).min(src_frames - 1);
        let next = (idx + 1).min(src_frames - 1);
        let frac = (pos - idx as f64) as f32;
        let l = src[idx * 2] * (1.0 - frac) + src[next * 2] * frac;
        let r = src[idx * 2 + 1] * (1.0 - frac) + src[next * 2 + 1] * frac;
        out.push(l);
        out.push(r);
    }
    out
}

#[inline]
fn to_stereo_frame(frame: &[f32]) -> (f32, f32) {
    match frame.len() {
        0 => (0.0, 0.0),
        1 => (frame[0], frame[0]),
        2 => (frame[0], frame[1]),
        n => {
            let (mut l, mut r, mut nl, mut nr) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            for (i, &s) in frame.iter().enumerate().take(n) {
                if i % 2 == 0 {
                    l += s;
                    nl += 1.0;
                } else {
                    r += s;
                    nr += 1.0;
                }
            }
            (l / nl.max(1.0), r / nr.max(1.0))
        }
    }
}

// -----------------------------------------------------------------------------------------------
// EditedAudioSource: streaming PartPlan / TrackPlan decoder with 10 ms soft fades
// -----------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct RoomToneXfade {
    /// Boundary frame `at` in edited time.
    at: u64,
    /// Crossfade span length in frames.
    span: usize,
    /// `true` = Source -> RoomTone (fading out Source over `[at - span .. at)` and fading in
    /// RoomTone); `false` = RoomTone -> Source (fading out RoomTone and fading in Source over
    /// `[at .. at + span)`).
    source_to_room_tone: bool,
    /// Offset into the room-tone clip at the start of the crossfade region.
    rt_start_offset: u64,
}

/// Live "Listen enhanced" overlay state inside [`EditedAudioSource`].
struct CachedListenChunk {
    chunk_index: u64,
    track_idx: usize,
    channels: usize,
    frames: usize,
    samples: Vec<f32>,
}

struct LiveListenOverlay {
    listen_dir: PathBuf,
    manifest_path: PathBuf,
    chunks_dir: PathBuf,
    manifest: Option<ListenManifest>,
    last_mtime: Option<(Option<SystemTime>, u64)>,
    last_check: Option<Instant>,
    enabled: bool,
    target_strength: f32,
    chunk_frames: u64,
    generation: u64,
    tracks: Vec<String>,
    cached_chunks: VecDeque<CachedListenChunk>,
    missing_chunks: HashMap<(u64, usize), Instant>,
    fade_frames: usize,
    enabled_at: Instant,
    ever_had_hit: bool,
    clean_since: Option<Instant>,
    had_miss_in_pass: bool,
    had_hit_in_pass: bool,
    last_chunk_seen: u64,
    lag_warning: Option<String>,
}

fn listen_dir_for_playback_dir(dir: &Path) -> Option<PathBuf> {
    let take_id = dir.file_name()?.to_str()?;
    let parent = dir.parent()?;
    let recordings = if parent.file_name().and_then(|n| n.to_str()) == Some("playback")
        && parent
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            == Some(SCRATCH_DIR)
    {
        parent.parent()?.parent()?
    } else {
        parent
    };
    Some(recordings.join(SCRATCH_DIR).join(LISTEN_DIR).join(take_id))
}

impl LiveListenOverlay {
    fn new(listen_dir: PathBuf, rate: u32) -> Self {
        let manifest_path = listen_dir.join(LISTEN_MANIFEST_FILE);
        let chunks_dir = listen_dir.join(LISTEN_CHUNKS_DIR);
        let mut s = Self {
            listen_dir,
            manifest_path,
            chunks_dir,
            manifest: None,
            last_mtime: None,
            last_check: None,
            enabled: false,
            target_strength: 0.0,
            chunk_frames: (u64::from(rate.max(1)) * nv_ipc::worker::LISTEN_CHUNK_SECS).max(1),
            generation: 0,
            tracks: Vec::new(),
            cached_chunks: VecDeque::new(),
            missing_chunks: HashMap::new(),
            fade_frames: fade_frames(rate, 8.0).max(1),
            enabled_at: Instant::now(),
            ever_had_hit: false,
            clean_since: None,
            had_miss_in_pass: false,
            had_hit_in_pass: false,
            last_chunk_seen: 0,
            lag_warning: None,
        };
        s.refresh(true);
        s
    }

    fn refresh(&mut self, force: bool) {
        if !force
            && self
                .last_check
                .is_some_and(|t| t.elapsed() < Duration::from_millis(15))
        {
            return;
        }
        self.last_check = Some(Instant::now());
        let Ok(meta) = fs::metadata(&self.manifest_path) else {
            if self.manifest.is_some() || self.enabled {
                self.manifest = None;
                self.last_mtime = None;
                self.enabled = false;
                self.target_strength = 0.0;
                self.lag_warning = None;
                self.ever_had_hit = false;
                self.clean_since = None;
            }
            return;
        };
        let stamp = (meta.modified().ok(), meta.len());
        if !force && self.last_mtime.as_ref() == Some(&stamp) {
            return;
        }
        let Ok(bytes) = fs::read(&self.manifest_path) else {
            return;
        };
        let Ok(m) = serde_json::from_slice::<ListenManifest>(&bytes) else {
            return;
        };
        self.last_mtime = Some(stamp);
        let was_enabled = self.enabled;
        if m.generation != self.generation {
            self.cached_chunks.clear();
            self.missing_chunks.clear();
            self.generation = m.generation;
        }
        self.enabled = m.enabled;
        self.target_strength = if m.strength.is_finite() {
            m.strength.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if m.chunk_frames > 0 {
            self.chunk_frames = m.chunk_frames;
        }
        self.tracks.clone_from(&m.tracks);
        if m.enabled && !was_enabled {
            self.enabled_at = Instant::now();
            self.ever_had_hit = false;
            self.clean_since = None;
            self.missing_chunks.clear();
        } else if !m.enabled {
            self.lag_warning = None;
            self.ever_had_hit = false;
            self.clean_since = None;
        }
        self.manifest = Some(m);
    }

    fn track_index(&self, track_file: &str) -> Option<usize> {
        self.tracks.iter().position(|t| t == track_file)
    }

    fn load_chunk(&mut self, chunk_index: u64, track_idx: usize) -> Option<&CachedListenChunk> {
        if let Some(pos) = self
            .cached_chunks
            .iter()
            .position(|c| c.chunk_index == chunk_index && c.track_idx == track_idx)
        {
            return self.cached_chunks.get(pos);
        }
        if self
            .missing_chunks
            .get(&(chunk_index, track_idx))
            .is_some_and(|t| t.elapsed() < Duration::from_millis(12))
        {
            return None;
        }
        let path = self
            .chunks_dir
            .join(format!("c{chunk_index}_t{track_idx}.wav"));
        let Ok(mut reader) = TakeWavReader::open(&path) else {
            self.missing_chunks
                .insert((chunk_index, track_idx), Instant::now());
            return None;
        };
        let frames = reader.frames() as usize;
        let channels = usize::from(reader.channels());
        let mut samples = Vec::with_capacity(frames * channels);
        if frames > 0
            && reader
                .read_frames_into(0, frames as u64, &mut samples)
                .is_err()
        {
            self.missing_chunks
                .insert((chunk_index, track_idx), Instant::now());
            return None;
        }
        self.missing_chunks.remove(&(chunk_index, track_idx));
        while self.cached_chunks.len() >= 6 {
            self.cached_chunks.pop_front();
        }
        self.cached_chunks.push_back(CachedListenChunk {
            chunk_index,
            track_idx,
            channels,
            frames,
            samples,
        });
        self.cached_chunks.back()
    }

    fn sample_and_next_ready(
        &mut self,
        track_file: &str,
        raw_frame: u64,
        track_frames: u64,
    ) -> (Option<(f32, f32)>, bool) {
        let Some(track_idx) = self.track_index(track_file) else {
            return (None, false);
        };
        let cf = self.chunk_frames.max(1);
        let chunk_index = raw_frame / cf;
        let offset = (raw_frame % cf) as usize;
        self.last_chunk_seen = chunk_index;

        let need_next = raw_frame.saturating_add(self.fade_frames as u64) < track_frames
            && offset.saturating_add(self.fade_frames) >= cf as usize;
        let next_ready = if need_next {
            self.load_chunk(chunk_index + 1, track_idx).is_some()
        } else {
            true
        };

        let sample = self.load_chunk(chunk_index, track_idx).and_then(|c| {
            if offset < c.frames && c.channels > 0 {
                let start = offset * c.channels;
                let end = (start + c.channels).min(c.samples.len());
                Some(to_stereo_frame(&c.samples[start..end]))
            } else {
                None
            }
        });
        (sample, next_ready)
    }

    fn begin_pass(&mut self) {
        self.had_miss_in_pass = false;
        self.had_hit_in_pass = false;
    }

    fn finish_pass(&mut self) {
        if !self.enabled {
            self.lag_warning = None;
            self.clean_since = None;
            return;
        }
        if self.had_miss_in_pass {
            self.clean_since = None;
            let grace_over = self.enabled_at.elapsed() >= Duration::from_millis(200);
            let mid_stream_miss = self.last_chunk_seen > 0 && self.ever_had_hit;
            if grace_over || mid_stream_miss {
                self.lag_warning = Some(LISTEN_LAG_WARNING.to_owned());
            }
        } else if self.had_hit_in_pass {
            self.ever_had_hit = true;
            if self.lag_warning.is_some() {
                let clean_for = self.clean_since.get_or_insert_with(Instant::now).elapsed();
                if clean_for >= Duration::from_millis(400) {
                    self.lag_warning = None;
                    self.clean_since = None;
                }
            }
        }
        if !self.listen_dir.exists() && !self.enabled {
            self.cached_chunks.clear();
        }
    }
}

struct TrackDecoder {
    file_name: String,
    plan: TrackPlan,
    reader: TakeWavReader,
    cut_boundaries: Vec<u64>,
    rt_xfades: Vec<RoomToneXfade>,
    scratch: Vec<f32>,
    /// Per-frame level factors from the take's gain edits for the current read (reused buffer).
    gain_buf: Vec<f32>,
    listen_blend: f32,
}

/// Streaming edited-time audio decoder backed by [`PartPlan`] / [`TrackPlan`] and seekable WAV
/// readers.
///
/// Decodes `[from_edited, to_edited)` into stereo `f32` chunks, skipping cut segments, playing
/// [`SilenceFill::Digital`] and [`SilenceFill::RoomTone`] spans, and applying 10 ms raised-cosine
/// soft fades across cut boundaries.
pub struct EditedAudioSource {
    dir: PathBuf,
    rate: u32,
    total_plan_frames: u64,
    from_edited: u64,
    to_edited: u64,
    cursor_edited: u64,
    cut_fade_half: usize,
    edge_fade_frames: usize,
    tracks: Vec<TrackDecoder>,
    room_tone: Option<RoomToneClip>,
    live_listen: Option<LiveListenOverlay>,
    /// The take's edit state when it has level changes (breaths, pops) that playback must
    /// apply. `None` for raw playback, pre-roll and takes without gain edits.
    gains: Option<EditState>,
}

impl EditedAudioSource {
    /// Opens a take directory for edited-time playback over `[from_edited, to_edited)`.
    ///
    /// * `track_names`: if non-empty, plays/sums those tracks; if empty, uses `"Mix"` when
    ///   present, otherwise sums all non-Mix tracks.
    /// * `cut_fade_ms`: total crossfade width across cut boundaries (default `10.0` ms = 5 ms on
    ///   each side).
    pub fn open_take(
        dir: &Path,
        track_names: &[String],
        from_edited: u64,
        to_edited: Option<u64>,
        cut_fade_ms: f64,
    ) -> Result<Self, AudioError> {
        Self::open_take_with_raw(dir, track_names, from_edited, to_edited, cut_fade_ms, false)
    }

    /// Opens a take directory for playback over `[from_edited, to_edited)` in either edited time
    /// (`raw == false`, applying `edits.toml`) or raw recording time (`raw == true`, ignoring cuts
    /// so rejected retakes can be auditioned).
    pub fn open_take_with_raw(
        dir: &Path,
        track_names: &[String],
        from_edited: u64,
        to_edited: Option<u64>,
        cut_fade_ms: f64,
        raw: bool,
    ) -> Result<Self, AudioError> {
        let journal = Journal::read(dir).map_err(|e| {
            err(format!(
                "cannot read take journal in {}: {e}",
                dir.display()
            ))
        })?;
        if journal.tracks.is_empty() {
            return Err(err("take has no tracks"));
        }

        let selected = select_take_tracks(&journal, dir, track_names)?;
        let total_frames = selected
            .iter()
            .filter_map(|name| journal.tracks.iter().find(|t| t.name == *name))
            .map(|t| t.final_frames.unwrap_or(t.frames_flushed))
            .min()
            .unwrap_or(0);

        let track_refs: Vec<&str> = selected.iter().map(String::as_str).collect();
        let (plan, gains) = if raw {
            (
                EditState::default().plan_take(total_frames, &track_refs),
                None,
            )
        } else {
            let edits = EditList::open(dir, journal.rate)
                .map_err(|e| err(format!("cannot read edits.toml: {e}")))?;
            let state = edits.state();
            let plan = state.plan_take(total_frames, &track_refs);
            (plan, (!state.gains.is_empty()).then(|| state.clone()))
        };

        let rt_path = dir.join(ROOM_TONE_FILE);
        let room_tone_opt = (!raw && rt_path.is_file()).then_some(rt_path.as_path());
        let mut src = Self::from_plan(
            dir,
            &journal,
            plan,
            from_edited,
            to_edited,
            cut_fade_ms,
            room_tone_opt,
        )?;
        src.gains = gains;
        Ok(src)
    }

    /// Applies the level changes (breaths, pops) of `state` during playback, the same way the
    /// export does. Plans built by hand with [`Self::from_plan`] play without them by default.
    pub fn with_gains(mut self, state: EditState) -> Self {
        self.gains = (!state.gains.is_empty()).then_some(state);
        self
    }

    /// Constructs a streaming playback source from a single [`TrackPlan`].
    pub fn from_track_plan(
        dir: &Path,
        journal: &Journal,
        plan: TrackPlan,
        from_edited: u64,
        to_edited: Option<u64>,
        cut_fade_ms: f64,
        room_tone_wav: Option<&Path>,
    ) -> Result<Self, AudioError> {
        let frames = plan.pieces.last().map_or(0, |p| p.out_at() + p.frames());
        let part = PartPlan {
            name: String::new(),
            src_from: 0,
            frames,
            tracks: vec![plan],
        };
        Self::from_plan(
            dir,
            journal,
            part,
            from_edited,
            to_edited,
            cut_fade_ms,
            room_tone_wav,
        )
    }

    /// Constructs a streaming playback source from an explicit [`PartPlan`] (or wrapped
    /// [`TrackPlan`]).
    pub fn from_plan(
        dir: &Path,
        journal: &Journal,
        plan: PartPlan,
        from_edited: u64,
        to_edited: Option<u64>,
        cut_fade_ms: f64,
        room_tone_wav: Option<&Path>,
    ) -> Result<Self, AudioError> {
        if !cut_fade_ms.is_finite() || cut_fade_ms < 0.0 {
            return Err(err("cut_fade_ms must be non-negative and finite"));
        }
        if plan.tracks.is_empty() {
            return Err(err("playback plan has no tracks"));
        }
        let rate = journal.rate.max(1);
        let room_tone = match room_tone_wav {
            Some(p) => RoomToneClip::load(p, rate, DEFAULT_ROOM_TONE_FADE_MS)?,
            None => None,
        };
        let has_rt = room_tone.is_some();
        let rt_xfade_target = fade_frames(rate, DEFAULT_ROOM_TONE_FADE_MS);

        let mut decoders = Vec::with_capacity(plan.tracks.len());
        for tp in plan.tracks {
            let jt = journal
                .tracks
                .iter()
                .find(|t| t.name == tp.track)
                .ok_or_else(|| err(format!("track {:?} not found in take.toml", tp.track)))?;
            let wav_path = dir.join(&jt.file);
            let reader = TakeWavReader::open(&wav_path)?;
            if reader.sample_rate() != rate {
                return Err(err(format!(
                    "track {:?} has sample rate {} Hz, expected {} Hz",
                    tp.track,
                    reader.sample_rate(),
                    rate
                )));
            }
            let (cut_boundaries, rt_xfades) =
                compute_track_boundaries(&tp, has_rt, rt_xfade_target);
            decoders.push(TrackDecoder {
                file_name: jt.file.clone(),
                plan: tp,
                reader,
                cut_boundaries,
                rt_xfades,
                scratch: Vec::new(),
                gain_buf: Vec::new(),
                listen_blend: 0.0,
            });
        }

        let total_plan_frames = plan.frames;
        let clamped_from = from_edited.min(total_plan_frames);
        let clamped_to = to_edited
            .unwrap_or(total_plan_frames)
            .min(total_plan_frames);
        if clamped_from > clamped_to {
            return Err(err(format!(
                "from_edited ({from_edited}) exceeds to_edited ({clamped_to})"
            )));
        }

        let cut_fade_half = fade_frames(rate, cut_fade_ms) / 2;
        let edge_fade_frames = fade_frames(rate, WINDOW_EDGE_FADE_MS);
        let live_listen = listen_dir_for_playback_dir(dir).map(|d| LiveListenOverlay::new(d, rate));

        Ok(Self {
            dir: dir.to_path_buf(),
            rate,
            total_plan_frames,
            from_edited: clamped_from,
            to_edited: clamped_to,
            cursor_edited: clamped_from,
            cut_fade_half,
            edge_fade_frames,
            tracks: decoders,
            room_tone,
            live_listen,
            gains: None,
        })
    }

    /// Opens a raw frame window `[from .. from + frames)` directly from an open or stopped take's
    /// WAV files (used for pre-roll during Pick up, Resume with pre-roll, or Continue this take).
    ///
    /// Selects `"Mix"` if present in `tracks`, otherwise sums all non-Mix tracks.
    pub fn open_raw_range(
        dir: &Path,
        tracks: &[RecordingTrackSpec],
        from: u64,
        frames: u64,
        edge_fade_ms: f64,
    ) -> Result<Self, AudioError> {
        if tracks.is_empty() {
            return Err(err("cannot open pre-roll: no tracks in take"));
        }
        let chosen: Vec<&RecordingTrackSpec> = if let Some(mix) = tracks
            .iter()
            .find(|t| matches!(t.kind, TrackKind::Mix) || t.name.eq_ignore_ascii_case("mix"))
        {
            vec![mix]
        } else {
            tracks.iter().collect()
        };

        let mut decoders = Vec::with_capacity(chosen.len());
        let mut rate = 0u32;
        let mut avail_frames = frames;
        for spec in chosen {
            let wav_path = dir.join(&spec.file_name);
            let reader = TakeWavReader::open(&wav_path)?;
            if rate == 0 {
                rate = reader.sample_rate();
            } else if reader.sample_rate() != rate {
                return Err(err(format!(
                    "pre-roll track {:?} rate mismatch ({} vs {rate})",
                    spec.name,
                    reader.sample_rate()
                )));
            }
            avail_frames = avail_frames.min(reader.frames().saturating_sub(from));
            let tp = TrackPlan {
                track: spec.name.clone(),
                pieces: if avail_frames > 0 {
                    vec![Piece::Source {
                        out_at: 0,
                        from,
                        frames: avail_frames,
                    }]
                } else {
                    Vec::new()
                },
            };
            decoders.push(TrackDecoder {
                file_name: spec.file_name.clone(),
                plan: tp,
                reader,
                cut_boundaries: Vec::new(),
                rt_xfades: Vec::new(),
                scratch: Vec::new(),
                gain_buf: Vec::new(),
                listen_blend: 0.0,
            });
        }
        for d in &mut decoders {
            if let Some(Piece::Source { frames: f, .. }) = d.plan.pieces.first_mut() {
                *f = avail_frames;
            }
        }
        let rate = rate.max(crate::SAMPLE_RATE);
        let edge_fade_frames = fade_frames(rate, edge_fade_ms).min(avail_frames as usize / 2);

        Ok(Self {
            dir: dir.to_path_buf(),
            rate,
            total_plan_frames: avail_frames,
            from_edited: 0,
            to_edited: avail_frames,
            cursor_edited: 0,
            cut_fade_half: 0,
            edge_fade_frames,
            tracks: decoders,
            room_tone: None,
            live_listen: None,
            gains: None,
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn total_plan_frames(&self) -> u64 {
        self.total_plan_frames
    }

    pub fn from_edited(&self) -> u64 {
        self.from_edited
    }

    pub fn to_edited(&self) -> u64 {
        self.to_edited
    }

    pub fn cursor_edited(&self) -> u64 {
        self.cursor_edited
    }

    /// Total frames in the `[from_edited, to_edited)` playback window.
    pub fn window_frames(&self) -> u64 {
        self.to_edited.saturating_sub(self.from_edited)
    }

    /// Seeks to `edited_frame` (clamped to `[from_edited, to_edited]`).
    pub fn seek_edited(&mut self, edited_frame: u64) {
        self.cursor_edited = edited_frame.clamp(self.from_edited, self.to_edited);
    }

    /// Short warning when live "Listen enhanced" falls back to original audio due to lag.
    pub fn listen_warning(&self) -> Option<&str> {
        self.live_listen
            .as_ref()
            .and_then(|l| l.lag_warning.as_deref())
    }

    /// Decodes up to `out_stereo.len() / 2` stereo frames into `out_stereo` and returns the
    /// number of stereo frames written (`0` at end of window).
    pub fn fill_stereo_chunk(&mut self, out_stereo: &mut [f32]) -> Result<usize, AudioError> {
        let req_frames = out_stereo.len() / 2;
        if req_frames == 0 || self.cursor_edited >= self.to_edited {
            return Ok(0);
        }
        let cur = self.cursor_edited;
        let n_frames = ((self.to_edited - cur) as usize).min(req_frames);
        let stereo_slice = &mut out_stereo[..n_frames * 2];
        stereo_slice.fill(0.0);

        let cut_half = self.cut_fade_half;
        let total_plan_frames = self.total_plan_frames;
        let rt_clip = self.room_tone.as_ref();
        if let Some(ll) = self.live_listen.as_mut() {
            ll.refresh(false);
            ll.begin_pass();
        }

        for dec in &mut self.tracks {
            render_track_chunk(
                dec,
                cur,
                n_frames,
                cut_half,
                total_plan_frames,
                rt_clip,
                self.live_listen.as_mut(),
                self.gains.as_ref(),
                self.rate,
                stereo_slice,
            )?;
        }
        if let Some(ll) = self.live_listen.as_mut() {
            ll.finish_pass();
        }

        // Apply gentle start/end edge fades on the audition/pre-roll window so start/stop never
        // clicks even when starting mid-waveform.
        if self.edge_fade_frames > 0 {
            let win_len = self.to_edited - self.from_edited;
            let fade_len = (self.edge_fade_frames as u64).min(win_len / 2);
            if fade_len > 0 {
                for i in 0..n_frames {
                    let f = cur + i as u64;
                    let rel = f - self.from_edited;
                    let rem = self.to_edited - 1 - f;
                    let mut g = 1.0f32;
                    if rel < fade_len {
                        let t = (rel as f64 + 0.5) / fade_len as f64;
                        g = g.min((0.5 * (1.0 - (PI * t).cos())) as f32);
                    }
                    if rem < fade_len {
                        let t = (rem as f64 + 0.5) / fade_len as f64;
                        g = g.min((0.5 * (1.0 - (PI * t).cos())) as f32);
                    }
                    if g < 1.0 {
                        stereo_slice[i * 2] *= g;
                        stereo_slice[i * 2 + 1] *= g;
                    }
                }
            }
        }

        // Clamp final stereo output against multi-track summation clipping.
        for s in stereo_slice.iter_mut() {
            *s = s.clamp(-1.0, 1.0);
        }

        self.cursor_edited = cur + n_frames as u64;
        Ok(n_frames)
    }

    /// Decodes up to `n_frames` starting at edited frame `from` into `out_stereo` (without window
    /// edge fades, keeping cut-boundary soft fades and room-tone crossfades).
    pub fn render_edited_range(
        &mut self,
        from: u64,
        n_frames: usize,
        out_stereo: &mut [f32],
    ) -> Result<usize, AudioError> {
        if n_frames == 0 || from >= self.total_plan_frames {
            return Ok(0);
        }
        let avail = ((self.total_plan_frames - from) as usize)
            .min(n_frames)
            .min(out_stereo.len() / 2);
        if avail == 0 {
            return Ok(0);
        }
        let stereo_slice = &mut out_stereo[..avail * 2];
        stereo_slice.fill(0.0);

        let cut_half = self.cut_fade_half;
        let total_plan_frames = self.total_plan_frames;
        let rt_clip = self.room_tone.as_ref();
        if let Some(ll) = self.live_listen.as_mut() {
            ll.refresh(false);
            ll.begin_pass();
        }

        for dec in &mut self.tracks {
            render_track_chunk(
                dec,
                from,
                avail,
                cut_half,
                total_plan_frames,
                rt_clip,
                self.live_listen.as_mut(),
                self.gains.as_ref(),
                self.rate,
                stereo_slice,
            )?;
        }
        if let Some(ll) = self.live_listen.as_mut() {
            ll.finish_pass();
        }

        for s in stereo_slice.iter_mut() {
            *s = s.clamp(-1.0, 1.0);
        }
        Ok(avail)
    }
}

/// Varispeed wrapper around [`EditedAudioSource`] supporting `-4.0..=4.0` playback speeds
/// (including `0.25` jog and reverse playback) and sample-rate conversion to the output sink's
/// rate with linear sample interpolation and edge fades.
pub struct VarispeedSource {
    source: EditedAudioSource,
    window_start: u64,
    window_end: u64,
    speed: f32,
    output_rate: u32,
    pos: f64,
    edge_fade_frames: usize,
    elapsed_out: u64,
    scratch: Vec<f32>,
}

impl VarispeedSource {
    /// Wraps `source` for varispeed playback at `speed` (clamped to `-4.0..=4.0`).
    pub fn new(source: EditedAudioSource, speed: f32) -> Self {
        let output_rate = source.rate().max(1);
        Self::with_output_rate(source, speed, output_rate)
    }

    /// Wraps `source` for varispeed + sample-rate converted playback at `output_rate` Hz.
    pub fn with_output_rate(source: EditedAudioSource, speed: f32, output_rate: u32) -> Self {
        let clamped_speed = if speed.is_finite() {
            speed.clamp(-4.0, 4.0)
        } else {
            1.0
        };
        let window_start = source.from_edited();
        let window_end = source.to_edited();
        let edge_fade_frames = source.edge_fade_frames;
        let pos = if clamped_speed < 0.0 {
            if window_end > window_start {
                (window_end - 1) as f64
            } else {
                window_start as f64
            }
        } else {
            window_start as f64
        };
        Self {
            source,
            window_start,
            window_end,
            speed: clamped_speed,
            output_rate: output_rate.max(1),
            pos,
            edge_fade_frames,
            elapsed_out: 0,
            scratch: Vec::new(),
        }
    }

    /// Updates the target output sink rate (e.g. if PipeWire negotiates a different graph rate).
    pub fn set_output_rate(&mut self, output_rate: u32) {
        let r = output_rate.max(1);
        if self.output_rate == r {
            return;
        }
        if self.is_identity() {
            self.pos = self.source.cursor_edited() as f64;
        }
        self.output_rate = r;
    }

    fn is_identity(&self) -> bool {
        (self.speed - 1.0).abs() < 1e-6 && self.output_rate == self.source.rate().max(1)
    }

    pub fn dir(&self) -> &Path {
        self.source.dir()
    }

    pub fn rate(&self) -> u32 {
        self.source.rate()
    }

    pub fn output_rate(&self) -> u32 {
        self.output_rate
    }

    pub fn speed(&self) -> f32 {
        self.speed
    }

    pub fn window_start(&self) -> u64 {
        self.window_start
    }

    pub fn to_edited(&self) -> u64 {
        self.window_end
    }

    /// Source edited frames advanced per single output frame at `output_rate`.
    pub fn source_frames_per_output_frame(&self) -> f64 {
        f64::from(self.speed) * (f64::from(self.source.rate().max(1)) / f64::from(self.output_rate))
    }

    pub fn current_pos(&self) -> f64 {
        if self.is_identity() {
            self.source.cursor_edited() as f64
        } else {
            self.pos
        }
    }

    pub fn current_frame(&self) -> u64 {
        self.current_pos()
            .round()
            .clamp(self.window_start as f64, self.window_end as f64) as u64
    }

    /// Short warning when live "Listen enhanced" falls back to original audio due to lag.
    pub fn listen_warning(&self) -> Option<&str> {
        self.source.listen_warning()
    }

    /// Decodes up to `out_stereo.len() / 2` varispeed stereo frames into `out_stereo`.
    pub fn fill_stereo_chunk(&mut self, out_stereo: &mut [f32]) -> Result<usize, AudioError> {
        if self.is_identity() {
            let n = self.source.fill_stereo_chunk(out_stereo)?;
            self.elapsed_out += n as u64;
            return Ok(n);
        }
        let req_frames = out_stereo.len() / 2;
        if req_frames == 0 || self.window_end <= self.window_start || self.speed.abs() < 1e-4 {
            return Ok(0);
        }
        let spd = self.source_frames_per_output_frame();
        let mut actual_out = 0usize;
        for i in 0..req_frames {
            let sp = self.pos + (i as f64) * spd;
            if spd > 0.0 && sp >= self.window_end as f64 {
                break;
            }
            if spd < 0.0 && sp < self.window_start as f64 {
                break;
            }
            actual_out += 1;
        }
        if actual_out == 0 {
            return Ok(0);
        }

        let p0 = self.pos;
        let p1 = self.pos + ((actual_out - 1) as f64) * spd;
        let min_f = (p0.min(p1).floor() as i64).max(self.window_start as i64) as u64;
        let max_f = ((p0.max(p1).floor() as i64 + 1)
            .min(self.window_end as i64 - 1)
            .max(self.window_start as i64)) as u64;
        let need_src = (max_f - min_f + 1) as usize;
        if self.scratch.len() < need_src * 2 {
            self.scratch.resize(need_src * 2, 0.0);
        }
        let decoded = self
            .source
            .render_edited_range(min_f, need_src, &mut self.scratch)?;
        if decoded == 0 {
            return Ok(0);
        }
        let max_avail_f = min_f + decoded as u64 - 1;

        let total_out_est =
            ((self.window_end as f64 - self.window_start as f64) / spd.abs()).ceil() as u64;
        let out_edge_fade = if self.edge_fade_frames > 0 {
            fade_frames(self.output_rate, WINDOW_EDGE_FADE_MS)
        } else {
            0
        };
        let fade_len = (out_edge_fade as u64).min(total_out_est / 2);

        for i in 0..actual_out {
            let sp = self.pos + (i as f64) * spd;
            let idx0 = (sp.floor() as i64).clamp(min_f as i64, max_avail_f as i64) as u64;
            let idx1 = (idx0 + 1).min(max_avail_f);
            let frac = (sp - idx0 as f64).clamp(0.0, 1.0) as f32;
            let rel0 = (idx0 - min_f) as usize;
            let rel1 = (idx1 - min_f) as usize;
            let mut l = self.scratch[rel0 * 2] * (1.0 - frac) + self.scratch[rel1 * 2] * frac;
            let mut r =
                self.scratch[rel0 * 2 + 1] * (1.0 - frac) + self.scratch[rel1 * 2 + 1] * frac;

            if fade_len > 0 {
                let out_idx = self.elapsed_out + i as u64;
                let mut g = 1.0f32;
                if out_idx < fade_len {
                    let t = (out_idx as f64 + 0.5) / fade_len as f64;
                    g = g.min((0.5 * (1.0 - (PI * t).cos())) as f32);
                }
                if total_out_est > out_idx && (total_out_est - 1 - out_idx) < fade_len {
                    let rem = total_out_est - 1 - out_idx;
                    let t = (rem as f64 + 0.5) / fade_len as f64;
                    g = g.min((0.5 * (1.0 - (PI * t).cos())) as f32);
                }
                if g < 1.0 {
                    l *= g;
                    r *= g;
                }
            }
            out_stereo[i * 2] = l.clamp(-1.0, 1.0);
            out_stereo[i * 2 + 1] = r.clamp(-1.0, 1.0);
        }

        self.pos += (actual_out as f64) * spd;
        self.elapsed_out += actual_out as u64;
        Ok(actual_out)
    }
}

fn select_take_tracks(
    journal: &Journal,
    dir: &Path,
    requested: &[String],
) -> Result<Vec<String>, AudioError> {
    let exists = |name: &str| {
        journal
            .tracks
            .iter()
            .find(|t| t.name == name)
            .is_some_and(|t| dir.join(&t.file).is_file())
    };
    if !requested.is_empty() {
        for name in requested {
            if !journal.tracks.iter().any(|t| t.name == *name) {
                return Err(err(format!("take has no track named {name:?}")));
            }
            if !exists(name) {
                return Err(err(format!("track WAV file for {name:?} is missing")));
            }
        }
        return Ok(requested.to_vec());
    }
    if let Some(mix) = journal
        .tracks
        .iter()
        .find(|t| t.name.eq_ignore_ascii_case("mix") && dir.join(&t.file).is_file())
    {
        return Ok(vec![mix.name.clone()]);
    }
    let all: Vec<String> = journal
        .tracks
        .iter()
        .filter(|t| dir.join(&t.file).is_file())
        .map(|t| t.name.clone())
        .collect();
    if all.is_empty() {
        return Err(err("take has no existing track WAV files"));
    }
    Ok(all)
}

fn compute_track_boundaries(
    tp: &TrackPlan,
    has_rt_clip: bool,
    rt_xfade_target: usize,
) -> (Vec<u64>, Vec<RoomToneXfade>) {
    let mut cut_boundaries = Vec::new();
    let mut rt_xfades = Vec::new();

    for (idx, pair) in tp.pieces.windows(2).enumerate() {
        let a = &pair[0];
        let b = &pair[1];
        let at = b.out_at();
        match (a, b) {
            (Piece::Source { .. }, Piece::Source { .. }) => {
                cut_boundaries.push(at);
            }
            (Piece::Source { .. }, Piece::Silence { fill, .. })
            | (Piece::Silence { fill, .. }, Piece::Source { .. })
                if *fill == SilenceFill::Digital || !has_rt_clip =>
            {
                cut_boundaries.push(at);
            }
            (
                Piece::Source {
                    frames: prev_len, ..
                },
                Piece::Silence {
                    fill: SilenceFill::RoomTone,
                    ..
                },
            ) if has_rt_clip => {
                let avail = if idx >= 1
                    && matches!(
                        tp.pieces.get(idx - 1),
                        Some(Piece::Silence {
                            fill: SilenceFill::RoomTone,
                            ..
                        })
                    ) {
                    *prev_len / 2
                } else {
                    *prev_len
                };
                let span = rt_xfade_target.min(avail as usize);
                if span > 0 {
                    rt_xfades.push(RoomToneXfade {
                        at,
                        span,
                        source_to_room_tone: true,
                        rt_start_offset: 0,
                    });
                }
            }
            (
                Piece::Silence {
                    frames: gap,
                    fill: SilenceFill::RoomTone,
                    ..
                },
                Piece::Source {
                    frames: next_len, ..
                },
            ) if has_rt_clip => {
                let avail = if matches!(
                    tp.pieces.get(idx + 2),
                    Some(Piece::Silence {
                        fill: SilenceFill::RoomTone,
                        ..
                    })
                ) {
                    *next_len / 2
                } else {
                    *next_len
                };
                let span = rt_xfade_target.min(avail as usize);
                if span > 0 {
                    rt_xfades.push(RoomToneXfade {
                        at,
                        span,
                        source_to_room_tone: false,
                        rt_start_offset: *gap,
                    });
                }
            }
            _ => {}
        }
    }

    cut_boundaries.sort_unstable();
    cut_boundaries.dedup();
    (cut_boundaries, rt_xfades)
}

#[allow(clippy::too_many_arguments)]
fn render_track_chunk(
    dec: &mut TrackDecoder,
    cur: u64,
    n_frames: usize,
    cut_half: usize,
    total_plan_frames: u64,
    rt_clip: Option<&RoomToneClip>,
    mut live_listen: Option<&mut LiveListenOverlay>,
    gains: Option<&EditState>,
    rate: u32,
    out_stereo: &mut [f32],
) -> Result<(), AudioError> {
    let chunk_end = cur + n_frames as u64;
    let start_idx = dec
        .plan
        .pieces
        .partition_point(|p| p.out_at() + p.frames() <= cur);
    let track_total_frames = dec.reader.frames();

    for piece in &dec.plan.pieces[start_idx..] {
        let p_start = piece.out_at();
        let p_end = p_start + piece.frames();
        if p_start >= chunk_end {
            break;
        }
        let o_lo = cur.max(p_start);
        let o_hi = chunk_end.min(p_end);
        if o_lo >= o_hi {
            continue;
        }
        let count = o_hi - o_lo;
        let out_off = (o_lo - cur) as usize;

        match *piece {
            Piece::Source { out_at, from, .. } => {
                let src_from = from + (o_lo - out_at);
                let decoded = dec
                    .reader
                    .read_frames_into(src_from, count, &mut dec.scratch)?;
                let ch = usize::from(dec.reader.channels());
                // Level changes (breaths, pops) as one factor per frame, applied after the
                // "Listen enhanced" blend so the enhanced overlay is lowered the same way.
                let use_gains = if let Some(st) = gains {
                    dec.gain_buf.clear();
                    dec.gain_buf.resize(decoded as usize, 1.0);
                    st.apply_gains(&dec.plan.track, src_from, &mut dec.gain_buf, 1, rate);
                    true
                } else {
                    false
                };
                for i in 0..decoded as usize {
                    let frame_ed = o_lo + i as u64;
                    let raw_f = src_from + i as u64;
                    let (mut l, mut r) = to_stereo_frame(&dec.scratch[i * ch..(i + 1) * ch]);

                    if let Some(ll) = live_listen.as_deref_mut()
                        && (ll.enabled || dec.listen_blend > 0.0)
                    {
                        let slew = 1.0 / ll.fade_frames.max(1) as f32;
                        let (enh_opt, next_ready) =
                            ll.sample_and_next_ready(&dec.file_name, raw_f, track_total_frames);
                        let target = if ll.enabled && enh_opt.is_some() && next_ready {
                            ll.target_strength
                        } else {
                            0.0
                        };
                        if ll.enabled {
                            if enh_opt.is_some() {
                                ll.had_hit_in_pass = true;
                            } else if ll.track_index(&dec.file_name).is_some() {
                                ll.had_miss_in_pass = true;
                            }
                        }
                        if enh_opt.is_none() {
                            dec.listen_blend = 0.0;
                        } else if (dec.listen_blend - target).abs() <= slew {
                            dec.listen_blend = target;
                        } else if dec.listen_blend < target {
                            dec.listen_blend += slew;
                        } else {
                            dec.listen_blend -= slew;
                        }
                        if let Some((el, er)) = enh_opt
                            && dec.listen_blend > 0.0
                        {
                            if (dec.listen_blend - 1.0).abs() < 1e-6 {
                                l = el;
                                r = er;
                            } else {
                                l += dec.listen_blend * (el - l);
                                r += dec.listen_blend * (er - r);
                            }
                        }
                    } else {
                        dec.listen_blend = 0.0;
                    }

                    if use_gains {
                        let g = dec.gain_buf[i];
                        l *= g;
                        r *= g;
                    }

                    // Apply 10 ms soft raised-cosine fade across cut / digital-silence boundaries.
                    if cut_half > 0 {
                        let g = cut_boundary_gain(
                            &dec.cut_boundaries,
                            frame_ed,
                            cut_half as u64,
                            total_plan_frames,
                        );
                        l *= g;
                        r *= g;
                    }

                    // Apply 50 ms equal-power crossfade across Source <-> RoomTone boundaries.
                    if let Some(rt) = rt_clip {
                        for xf in &dec.rt_xfades {
                            let span = xf.span as u64;
                            if xf.source_to_room_tone
                                && frame_ed >= xf.at.saturating_sub(span)
                                && frame_ed < xf.at
                            {
                                let pos = frame_ed - (xf.at - span);
                                let theta = ((pos as f64 + 0.5) / span as f64) * FRAC_PI_2;
                                let (rt_l, rt_r) = rt.sample_at(pos);
                                l = l * (theta.cos() as f32) + rt_l * (theta.sin() as f32);
                                r = r * (theta.cos() as f32) + rt_r * (theta.sin() as f32);
                            } else if !xf.source_to_room_tone
                                && frame_ed >= xf.at
                                && frame_ed < xf.at + span
                            {
                                let pos = frame_ed - xf.at;
                                let theta = ((pos as f64 + 0.5) / span as f64) * FRAC_PI_2;
                                let (rt_l, rt_r) = rt.sample_at(xf.rt_start_offset + pos);
                                l = rt_l * (theta.cos() as f32) + l * (theta.sin() as f32);
                                r = rt_r * (theta.cos() as f32) + r * (theta.sin() as f32);
                            }
                        }
                    }

                    let dst_idx = (out_off + i) * 2;
                    out_stereo[dst_idx] += l;
                    out_stereo[dst_idx + 1] += r;
                }
            }
            Piece::Silence { out_at, fill, .. } => {
                if fill == SilenceFill::RoomTone
                    && let Some(rt) = rt_clip
                {
                    for i in 0..count as usize {
                        let frame_ed = o_lo + i as u64;
                        let (rt_l, rt_r) = rt.sample_at(frame_ed - out_at);
                        let dst_idx = (out_off + i) * 2;
                        out_stereo[dst_idx] += rt_l;
                        out_stereo[dst_idx + 1] += rt_r;
                    }
                }
            }
        }
    }

    Ok(())
}

#[inline]
fn cut_boundary_gain(
    cut_boundaries: &[u64],
    frame_ed: u64,
    half: u64,
    total_plan_frames: u64,
) -> f32 {
    if cut_boundaries.is_empty() || half == 0 {
        return 1.0;
    }
    let mut gain = 1.0f32;
    let first = cut_boundaries.partition_point(|&k| k + half <= frame_ed);
    for &k in &cut_boundaries[first..] {
        if k.saturating_sub(half) > frame_ed {
            break;
        }
        if k > 0 && frame_ed >= k.saturating_sub(half) && frame_ed < k {
            let left_start = k.saturating_sub(half);
            let left_len = (k - left_start) as f64;
            let i = (frame_ed - left_start) as f64;
            let t = (i + 1.0) / left_len;
            gain *= (0.5 * (1.0 + (PI * t).cos())) as f32;
        } else if k < total_plan_frames
            && frame_ed >= k
            && frame_ed < (k + half).min(total_plan_frames)
        {
            let right_end = (k + half).min(total_plan_frames);
            let right_len = (right_end - k) as f64;
            let i = (frame_ed - k) as f64;
            let t = i / right_len;
            gain *= (0.5 * (1.0 - (PI * t).cos())) as f32;
        }
    }
    gain
}

// -----------------------------------------------------------------------------------------------
// EnginePlayback: on-demand "nv-playback" worker thread
// -----------------------------------------------------------------------------------------------

/// Configuration for starting [`EnginePlayback`].
#[derive(Clone, Debug)]
pub struct PlaybackConfig {
    /// Output gain in dB (`-60.0..=6.0`, `0.0` = unity).
    pub level_db: f32,
    /// Warnings associated with the output sink (e.g. Bluetooth latency).
    pub warnings: Vec<String>,
    /// Whether to emit [`Report::PlaybackState`] updates (`true` for `PlayEdited`, `false` for
    /// background pre-roll where recording state owns transport reports unless an error occurs).
    pub emit_state_reports: bool,
    /// Playback speed multiplier (`-4.0..=4.0`, `1.0` = normal forward speed).
    pub speed: f32,
    /// When true, all tracks are muted (plays digital silence while advancing playhead).
    pub muted: bool,
    /// True when playing in raw recording time (ignoring cuts).
    pub raw: bool,
}

impl Default for PlaybackConfig {
    fn default() -> Self {
        Self {
            level_db: 0.0,
            warnings: Vec::new(),
            emit_state_reports: true,
            speed: 1.0,
            muted: false,
            raw: false,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct ScrubKey {
    dir: PathBuf,
    tracks: Vec<String>,
    muted: bool,
    sink: Option<String>,
}

struct ScrubUpdate {
    frame_edited: u64,
    speed: f32,
    level_db: f32,
}

struct ActivePlayback {
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    scrub_key: Option<ScrubKey>,
    scrub_tx: Option<std::sync::mpsc::Sender<ScrubUpdate>>,
    thread: Option<JoinHandle<()>>,
}

/// Manages the on-demand `"nv-playback"` background thread for edited-time auditioning and
/// pre-roll playback.
///
/// When stopped or idle, **no thread exists** (**zero idle threads**).
pub struct EnginePlayback {
    active: Option<ActivePlayback>,
}

impl Default for EnginePlayback {
    fn default() -> Self {
        Self::new()
    }
}

impl EnginePlayback {
    /// Creates an idle [`EnginePlayback`] with zero background threads.
    pub fn new() -> Self {
        Self { active: None }
    }

    /// True while a playback worker is still running (playing or paused).
    pub fn is_active(&mut self) -> bool {
        self.reap_if_finished();
        self.active.is_some()
    }

    /// True when playback is currently paused.
    pub fn is_paused(&mut self) -> bool {
        self.reap_if_finished();
        self.active
            .as_ref()
            .is_some_and(|a| a.paused.load(Ordering::Acquire))
    }

    /// Joins the worker handle if it already exited on its own.
    pub fn reap_if_finished(&mut self) {
        let done = self
            .active
            .as_ref()
            .is_some_and(|a| a.finished.load(Ordering::Acquire));
        if done
            && let Some(mut a) = self.active.take()
            && let Some(h) = a.thread.take()
        {
            let _ = h.join();
        }
    }

    /// Starts playback of `source` into an owned [`MonitorSink`] via `ring_tx`.
    pub fn start_sink<F>(
        &mut self,
        source: EditedAudioSource,
        sink: Box<dyn MonitorSink>,
        ring_tx: rtrb::Producer<f32>,
        config: PlaybackConfig,
        emit: F,
    ) -> Result<(), AudioError>
    where
        F: FnMut(&Report) -> bool + Send + 'static,
    {
        self.start_inner(source, Some(sink), ring_tx, config, emit)
    }

    /// Starts playback of `source` into an external `ring_tx` (used when pre-roll streams into an
    /// active [`crate::monitor::MonitorBridge`]).
    pub fn start_to_ring<F>(
        &mut self,
        source: EditedAudioSource,
        ring_tx: rtrb::Producer<f32>,
        config: PlaybackConfig,
        emit: F,
    ) -> Result<(), AudioError>
    where
        F: FnMut(&Report) -> bool + Send + 'static,
    {
        self.start_inner(source, None, ring_tx, config, emit)
    }

    fn start_inner<F>(
        &mut self,
        source: EditedAudioSource,
        sink: Option<Box<dyn MonitorSink>>,
        ring_tx: rtrb::Producer<f32>,
        config: PlaybackConfig,
        emit: F,
    ) -> Result<(), AudioError>
    where
        F: FnMut(&Report) -> bool + Send + 'static,
    {
        self.stop();

        let stop = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));

        let (stop_w, paused_w, finished_w) = (
            Arc::clone(&stop),
            Arc::clone(&paused),
            Arc::clone(&finished),
        );
        let thread = std::thread::Builder::new()
            .name("nv-playback".into())
            .spawn(move || {
                playback_worker(
                    source, sink, ring_tx, config, stop_w, paused_w, finished_w, emit,
                );
            })
            .map_err(|e| err(format!("no thread for playback: {e}")))?;

        self.active = Some(ActivePlayback {
            stop,
            paused,
            finished,
            scrub_key: None,
            scrub_tx: None,
            thread: Some(thread),
        });
        Ok(())
    }

    /// Tries to update an already-running scrub worker with a new `(frame_edited, speed)` slice so
    /// consecutive scrub steps crossfade smoothly without reopening the output sink.
    #[allow(clippy::too_many_arguments)]
    pub fn try_update_scrub(
        &mut self,
        dir: &Path,
        tracks: &[String],
        muted: bool,
        sink: &Option<String>,
        frame_edited: u64,
        speed: f32,
        level_db: f32,
    ) -> bool {
        self.reap_if_finished();
        let Some(a) = self.active.as_ref() else {
            return false;
        };
        let Some(key) = a.scrub_key.as_ref() else {
            return false;
        };
        if key.dir != dir || key.tracks != tracks || key.muted != muted || key.sink != *sink {
            return false;
        }
        let Some(tx) = a.scrub_tx.as_ref() else {
            return false;
        };
        if tx
            .send(ScrubUpdate {
                frame_edited,
                speed,
                level_db,
            })
            .is_ok()
        {
            if let Some(h) = a.thread.as_ref() {
                h.thread().unpark();
            }
            true
        } else {
            false
        }
    }

    /// Starts a 40 ms crossfaded varispeed scrub playback worker into `sink`.
    #[allow(clippy::too_many_arguments)]
    pub fn start_scrub<F>(
        &mut self,
        source: EditedAudioSource,
        tracks: Vec<String>,
        sink_name: Option<String>,
        sink: Box<dyn MonitorSink>,
        ring_tx: rtrb::Producer<f32>,
        frame_edited: u64,
        config: PlaybackConfig,
        emit: F,
    ) -> Result<(), AudioError>
    where
        F: FnMut(&Report) -> bool + Send + 'static,
    {
        self.start_scrub_inner(
            source,
            tracks,
            sink_name,
            Some(sink),
            ring_tx,
            frame_edited,
            config,
            emit,
        )
    }

    /// Starts a 40 ms crossfaded varispeed scrub playback worker writing directly into `ring_tx`
    /// without owning a PipeWire sink (used by unit tests with `FakeMonitorSink`).
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn start_scrub_to_ring<F>(
        &mut self,
        source: EditedAudioSource,
        tracks: Vec<String>,
        sink_name: Option<String>,
        ring_tx: rtrb::Producer<f32>,
        frame_edited: u64,
        config: PlaybackConfig,
        emit: F,
    ) -> Result<(), AudioError>
    where
        F: FnMut(&Report) -> bool + Send + 'static,
    {
        self.start_scrub_inner(
            source,
            tracks,
            sink_name,
            None,
            ring_tx,
            frame_edited,
            config,
            emit,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_scrub_inner<F>(
        &mut self,
        source: EditedAudioSource,
        tracks: Vec<String>,
        sink_name: Option<String>,
        sink: Option<Box<dyn MonitorSink>>,
        ring_tx: rtrb::Producer<f32>,
        frame_edited: u64,
        config: PlaybackConfig,
        emit: F,
    ) -> Result<(), AudioError>
    where
        F: FnMut(&Report) -> bool + Send + 'static,
    {
        self.stop();

        let stop = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let (scrub_tx, scrub_rx) = std::sync::mpsc::channel();
        let key = ScrubKey {
            dir: source.dir().to_path_buf(),
            tracks,
            muted: config.muted,
            sink: sink_name,
        };

        let (stop_w, finished_w) = (Arc::clone(&stop), Arc::clone(&finished));
        let thread = std::thread::Builder::new()
            .name("nv-playback".into())
            .spawn(move || {
                scrub_worker(
                    source,
                    sink,
                    ring_tx,
                    frame_edited,
                    config,
                    scrub_rx,
                    stop_w,
                    finished_w,
                    emit,
                );
            })
            .map_err(|e| err(format!("no thread for scrub playback: {e}")))?;

        self.active = Some(ActivePlayback {
            stop,
            paused,
            finished,
            scrub_key: Some(key),
            scrub_tx: Some(scrub_tx),
            thread: Some(thread),
        });
        Ok(())
    }

    /// Pauses active playback (keeps position for [`Self::resume`]).
    pub fn pause(&mut self) -> Result<(), AudioError> {
        self.reap_if_finished();
        let Some(a) = self.active.as_ref() else {
            return Err(err("cannot pause playback: nothing is playing"));
        };
        a.paused.store(true, Ordering::Release);
        if let Some(h) = a.thread.as_ref() {
            h.thread().unpark();
        }
        Ok(())
    }

    /// Resumes paused playback.
    pub fn resume(&mut self) -> Result<(), AudioError> {
        self.reap_if_finished();
        let Some(a) = self.active.as_ref() else {
            return Err(err("cannot resume playback: nothing is playing"));
        };
        a.paused.store(false, Ordering::Release);
        if let Some(h) = a.thread.as_ref() {
            h.thread().unpark();
        }
        Ok(())
    }

    /// Stops playback immediately, closes the output sink, and joins the worker thread.
    pub fn stop(&mut self) {
        self.reap_if_finished();
        if let Some(mut a) = self.active.take() {
            a.stop.store(true, Ordering::Release);
            a.paused.store(false, Ordering::Release);
            if let Some(h) = a.thread.take() {
                h.thread().unpark();
                let _ = h.join();
            }
        }
    }
}

impl Drop for EnginePlayback {
    fn drop(&mut self) {
        self.stop();
    }
}

fn audible_frame(
    source: &VarispeedSource,
    sink: Option<&dyn MonitorSink>,
    ring_tx: &rtrb::Producer<f32>,
    ring_capacity_samples: usize,
    ever_drained: bool,
    sink_rate: u32,
) -> u64 {
    let queued_out_frames = if ever_drained {
        (ring_capacity_samples.saturating_sub(ring_tx.slots()) / 2) as f64
    } else {
        0.0
    };
    let sink_latency_ms = sink.and_then(|s| s.latency_ms()).unwrap_or(0.0).max(0.0);
    let sink_latency_out_frames = f64::from(sink_latency_ms) * 0.001 * f64::from(sink_rate.max(1));
    let delay_source_frames =
        (queued_out_frames + sink_latency_out_frames) * source.source_frames_per_output_frame();
    (source.current_pos() - delay_source_frames)
        .clamp(source.window_start() as f64, source.to_edited() as f64)
        .round() as u64
}

fn playback_warnings(base: &[String], listen: Option<&str>) -> Vec<String> {
    let mut out = base.to_vec();
    if let Some(lw) = listen
        && !out.iter().any(|x| x == lw)
    {
        out.push(lw.to_owned());
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn playback_worker<F: FnMut(&Report) -> bool>(
    source: EditedAudioSource,
    sink: Option<Box<dyn MonitorSink>>,
    mut ring_tx: rtrb::Producer<f32>,
    config: PlaybackConfig,
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    mut emit: F,
) {
    let range_from = Some(source.from_edited());
    let range_to = Some(source.to_edited());
    let rate = source.rate().max(1);
    let initial_sink_rate = sink.as_deref().map_or(rate, |s| s.format().rate.max(1));
    let mut source = VarispeedSource::with_output_rate(source, config.speed, initial_sink_rate);
    let total_frames = source.to_edited();
    let dir = source.dir().to_path_buf();
    let raw = config.raw;
    let clamped_db = if config.level_db.is_finite() {
        config
            .level_db
            .clamp(MIN_MONITOR_LEVEL_DB, MAX_MONITOR_LEVEL_DB)
    } else {
        0.0
    };
    let linear_gain = if config.muted {
        0.0
    } else {
        db_to_lin(clamped_db)
    };

    let mut ramp = SoftStartRamp::new(initial_sink_rate);
    ramp.set_level_db(0.0); // linear_gain applied cleanly via clamped_db
    ramp.enable();

    let mut chunk = vec![0.0f32; PLAYBACK_CHUNK_FRAMES * 2];
    let ring_capacity_samples = ring_tx.slots().max(PLAYBACK_CHUNK_FRAMES * 2);
    let target_ahead_samples = (TARGET_RING_BUFFER_FRAMES * 2).min(ring_capacity_samples);

    let mut last_slots = ring_tx.slots();
    let mut ever_drained = false;
    let mut was_paused = false;
    let mut error_msg: Option<String> = None;

    let mut last_listen_warning: Option<String> = source.listen_warning().map(str::to_owned);
    let initial_frame = source.current_frame();
    if config.emit_state_reports {
        let _ = emit(&Report::PlaybackState {
            state: PlaybackStatus::Playing,
            dir: Some(dir.clone()),
            frame: initial_frame,
            total_frames,
            rate,
            range_from,
            range_to,
            raw,
            error: None,
            warnings: playback_warnings(&config.warnings, last_listen_warning.as_deref()),
        });
    }

    let mut pace_deadline = Instant::now();
    let mut last_pos_report = Instant::now();
    let mut sent_startup_sync = false;
    let mut sent_first_advance = false;
    const POSITION_REPORT_INTERVAL: Duration = Duration::from_millis(220);
    const STARTUP_SYNC_INTERVAL: Duration = Duration::from_millis(45);

    'play: while !stop.load(Ordering::Acquire) {
        let cur_sink_rate = sink.as_deref().map_or(rate, |s| s.format().rate.max(1));
        source.set_output_rate(cur_sink_rate);

        let cur_slots = ring_tx.slots();
        if cur_slots > last_slots {
            ever_drained = true;
        }
        last_slots = cur_slots;

        let is_paused = paused.load(Ordering::Acquire);
        if is_paused && !was_paused {
            was_paused = true;
            ramp.disable();
            if config.emit_state_reports {
                let frame = audible_frame(
                    &source,
                    sink.as_deref(),
                    &ring_tx,
                    ring_capacity_samples,
                    ever_drained,
                    cur_sink_rate,
                );
                let _ = emit(&Report::PlaybackState {
                    state: PlaybackStatus::Paused,
                    dir: Some(dir.clone()),
                    frame,
                    total_frames,
                    rate,
                    range_from,
                    range_to,
                    raw,
                    error: None,
                    warnings: playback_warnings(&[], source.listen_warning()),
                });
            }
            std::thread::park_timeout(Duration::from_millis(50));
            continue;
        } else if !is_paused && was_paused {
            was_paused = false;
            ramp.reset();
            ramp.enable();
            pace_deadline = Instant::now();
            last_pos_report = Instant::now();
            sent_startup_sync = false;
            sent_first_advance = false;
            if config.emit_state_reports {
                let frame = audible_frame(
                    &source,
                    sink.as_deref(),
                    &ring_tx,
                    ring_capacity_samples,
                    ever_drained,
                    cur_sink_rate,
                );
                let _ = emit(&Report::PlaybackState {
                    state: PlaybackStatus::Playing,
                    dir: Some(dir.clone()),
                    frame,
                    total_frames,
                    rate,
                    range_from,
                    range_to,
                    raw,
                    error: None,
                    warnings: playback_warnings(&[], source.listen_warning()),
                });
            }
        } else if is_paused {
            std::thread::park_timeout(Duration::from_millis(50));
            continue;
        }

        if config.emit_state_reports {
            let cur_audible = audible_frame(
                &source,
                sink.as_deref(),
                &ring_tx,
                ring_capacity_samples,
                ever_drained,
                cur_sink_rate,
            );
            let elapsed = last_pos_report.elapsed();
            let first_advance_due =
                ever_drained && !sent_first_advance && cur_audible != initial_frame;
            let startup_due =
                ever_drained && !sent_startup_sync && elapsed >= STARTUP_SYNC_INTERVAL;
            let periodic_due = elapsed >= POSITION_REPORT_INTERVAL;
            let cur_listen_warning = source.listen_warning().map(str::to_owned);
            let warn_changed = cur_listen_warning != last_listen_warning;
            if first_advance_due || startup_due || periodic_due || warn_changed {
                last_listen_warning.clone_from(&cur_listen_warning);
                let _ = emit(&Report::PlaybackState {
                    state: PlaybackStatus::Playing,
                    dir: Some(dir.clone()),
                    frame: cur_audible,
                    total_frames,
                    rate,
                    range_from,
                    range_to,
                    raw,
                    error: None,
                    warnings: playback_warnings(&[], cur_listen_warning.as_deref()),
                });
                last_pos_report = Instant::now();
                if first_advance_due {
                    sent_first_advance = true;
                    sent_startup_sync = true;
                } else if startup_due {
                    sent_startup_sync = true;
                }
            }
        }

        if ring_tx.is_abandoned() {
            break 'play;
        }

        // Wait if enough audio is already queued in the ringbuffer.
        let queued = ring_capacity_samples.saturating_sub(ring_tx.slots());
        if queued >= target_ahead_samples {
            if ever_drained {
                std::thread::park_timeout(Duration::from_millis(10));
                continue;
            }
            // No consumer has drained yet (e.g., passive FakeMonitorSink or consumer warming up).
            // Pace at real-time cadence; if ring actually fills completely, avoid blocking forever.
            if ring_tx.slots() < PLAYBACK_CHUNK_FRAMES * 2 {
                let now = Instant::now();
                if pace_deadline > now {
                    std::thread::park_timeout(pace_deadline - now);
                }
                if stop.load(Ordering::Acquire) || paused.load(Ordering::Acquire) {
                    continue;
                }
                // Re-check after sleep: if still full and never drained, drop oldest pace wait so
                // passive FakeBackend finishes cleanly without hanging.
                if ring_tx.slots() < PLAYBACK_CHUNK_FRAMES * 2 && !ever_drained {
                    // Advance source cursor at real-time pace so state reports & completion stay accurate.
                    let n = match source.fill_stereo_chunk(&mut chunk) {
                        Ok(n) => n,
                        Err(e) => {
                            error_msg = Some(e.0);
                            break 'play;
                        }
                    };
                    if n == 0 {
                        break 'play;
                    }
                    pace_deadline = Instant::now()
                        + Duration::from_secs_f64(n as f64 / f64::from(cur_sink_rate));
                    continue;
                }
            } else {
                let now = Instant::now();
                if pace_deadline > now {
                    std::thread::park_timeout((pace_deadline - now).min(Duration::from_millis(20)));
                    continue;
                }
            }
        }

        let n = match source.fill_stereo_chunk(&mut chunk) {
            Ok(n) => n,
            Err(e) => {
                error_msg = Some(e.0);
                break 'play;
            }
        };
        if n == 0 {
            break 'play;
        }
        if config.emit_state_reports {
            let cur_listen_warning = source.listen_warning().map(str::to_owned);
            if cur_listen_warning != last_listen_warning {
                last_listen_warning.clone_from(&cur_listen_warning);
                let cur_audible = audible_frame(
                    &source,
                    sink.as_deref(),
                    &ring_tx,
                    ring_capacity_samples,
                    ever_drained,
                    cur_sink_rate,
                );
                let _ = emit(&Report::PlaybackState {
                    state: PlaybackStatus::Playing,
                    dir: Some(dir.clone()),
                    frame: cur_audible,
                    total_frames,
                    rate,
                    range_from,
                    range_to,
                    raw,
                    error: None,
                    warnings: playback_warnings(&[], cur_listen_warning.as_deref()),
                });
                last_pos_report = Instant::now();
            }
        }

        let samples = n * 2;
        for f in 0..n {
            let l = chunk[f * 2] * linear_gain;
            let r = chunk[f * 2 + 1] * linear_gain;
            let (rl, rr) = ramp.apply_stereo_frame(l, r);
            chunk[f * 2] = rl;
            chunk[f * 2 + 1] = rr;
        }

        // Wait briefly for ring space if an active consumer is draining.
        while ring_tx.slots() < samples {
            if stop.load(Ordering::Acquire)
                || paused.load(Ordering::Acquire)
                || ring_tx.is_abandoned()
            {
                continue 'play;
            }
            if !ever_drained {
                break;
            }
            std::thread::park_timeout(Duration::from_millis(5));
        }

        let writable = ring_tx.slots().min(samples);
        let whole_samples = (writable / 2) * 2;
        if whole_samples > 0
            && let Ok(mut wchunk) = ring_tx.write_chunk(whole_samples)
        {
            let (a, b) = wchunk.as_mut_slices();
            let split = a.len().min(whole_samples);
            a[..split].copy_from_slice(&chunk[..split]);
            if split < whole_samples {
                b[..whole_samples - split].copy_from_slice(&chunk[split..whole_samples]);
            }
            wchunk.commit_all();
        }
        last_slots = ring_tx.slots();

        let dur = Duration::from_secs_f64(n as f64 / f64::from(cur_sink_rate));
        pace_deadline = Instant::now() + dur;
        if !ever_drained {
            // Pace passively when no consumer is draining yet so Pause/Stop happen mid-stream.
            let rem = pace_deadline.saturating_duration_since(Instant::now());
            if !rem.is_zero() {
                std::thread::park_timeout(rem);
            }
        }
    }

    // If playback reached the natural end (not cancelled), allow an actively draining sink to finish
    // reading the queued tail without hanging a passive FakeMonitorSink.
    if !stop.load(Ordering::Acquire) && error_msg.is_none() && !ring_tx.is_abandoned() {
        let drain_deadline = Instant::now() + Duration::from_millis(400);
        let mut prev_slots = ring_tx.slots();
        let mut last_progress = Instant::now();
        while !stop.load(Ordering::Acquire)
            && ring_tx.slots() < ring_capacity_samples
            && Instant::now() < drain_deadline
        {
            let cur_sink_rate = sink.as_deref().map_or(rate, |s| s.format().rate.max(1));
            if config.emit_state_reports && last_pos_report.elapsed() >= POSITION_REPORT_INTERVAL {
                let frame = audible_frame(
                    &source,
                    sink.as_deref(),
                    &ring_tx,
                    ring_capacity_samples,
                    ever_drained,
                    cur_sink_rate,
                );
                let _ = emit(&Report::PlaybackState {
                    state: PlaybackStatus::Playing,
                    dir: Some(dir.clone()),
                    frame,
                    total_frames,
                    rate,
                    range_from,
                    range_to,
                    raw,
                    error: None,
                    warnings: playback_warnings(&[], source.listen_warning()),
                });
                last_pos_report = Instant::now();
            }
            let now_slots = ring_tx.slots();
            if now_slots > prev_slots {
                prev_slots = now_slots;
                last_progress = Instant::now();
            } else if !ever_drained
                || Instant::now().duration_since(last_progress) >= Duration::from_millis(80)
            {
                break;
            }
            std::thread::park_timeout(Duration::from_millis(5));
        }
    }

    let cur_sink_rate = sink.as_deref().map_or(rate, |s| s.format().rate.max(1));
    let final_frame = if stop.load(Ordering::Acquire) || error_msg.is_some() {
        audible_frame(
            &source,
            sink.as_deref(),
            &ring_tx,
            ring_capacity_samples,
            ever_drained,
            cur_sink_rate,
        )
    } else if source.speed() < 0.0 {
        source.window_start()
    } else {
        source.to_edited()
    };

    // Drop producer & sink before reporting Stopped so resources are released first.
    drop(ring_tx);
    drop(sink);

    if config.emit_state_reports || error_msg.is_some() {
        let _ = emit(&Report::PlaybackState {
            state: PlaybackStatus::Stopped,
            dir: Some(dir),
            frame: final_frame,
            total_frames,
            rate,
            range_from,
            range_to,
            raw,
            error: error_msg,
            warnings: Vec::new(),
        });
    }

    finished.store(true, Ordering::Release);
}

#[allow(clippy::too_many_arguments)]
fn render_scrub_slice(
    source: &mut EditedAudioSource,
    frame_edited: u64,
    speed: f32,
    sink_rate: u32,
    slice_frames: usize,
    xfade_frames: usize,
    fade_in_at_start: bool,
    out_stereo: &mut [f32],
    scratch: &mut Vec<f32>,
) -> Result<(), AudioError> {
    out_stereo[..slice_frames * 2].fill(0.0);
    let total = source.total_plan_frames();
    if total == 0 || slice_frames == 0 || !speed.is_finite() || speed.abs() < 1e-4 {
        return Ok(());
    }
    let rate_ratio = f64::from(source.rate().max(1)) / f64::from(sink_rate.max(1));
    let spd = f64::from(speed.clamp(-4.0, 4.0)) * rate_ratio;
    let start_pos = frame_edited.min(total.saturating_sub(1)) as f64;
    let end_pos = start_pos + (slice_frames.saturating_sub(1) as f64) * spd;
    let min_f = (start_pos.min(end_pos).floor() as i64).max(0) as u64;
    let max_f = ((start_pos.max(end_pos).floor() as i64 + 1)
        .min(total as i64 - 1)
        .max(0)) as u64;
    let need_src = (max_f - min_f + 1) as usize;
    if scratch.len() < need_src * 2 {
        scratch.resize(need_src * 2, 0.0);
    }
    let decoded = source.render_edited_range(min_f, need_src, scratch)?;
    if decoded == 0 {
        return Ok(());
    }
    let max_avail_f = min_f + decoded as u64 - 1;
    let fade = xfade_frames.min(slice_frames / 2);

    for i in 0..slice_frames {
        let sp = start_pos + (i as f64) * spd;
        if sp < 0.0 || sp >= total as f64 {
            continue;
        }
        let idx0 = (sp.floor() as i64).clamp(min_f as i64, max_avail_f as i64) as u64;
        let idx1 = (idx0 + 1).min(max_avail_f);
        let frac = (sp - idx0 as f64).clamp(0.0, 1.0) as f32;
        let rel0 = (idx0 - min_f) as usize;
        let rel1 = (idx1 - min_f) as usize;
        let mut l = scratch[rel0 * 2] * (1.0 - frac) + scratch[rel1 * 2] * frac;
        let mut r = scratch[rel0 * 2 + 1] * (1.0 - frac) + scratch[rel1 * 2 + 1] * frac;

        let mut g = 1.0f32;
        if fade > 0 {
            if fade_in_at_start && i < fade {
                let t = (i as f64 + 0.5) / fade as f64;
                g = g.min((0.5 * (1.0 - (PI * t).cos())) as f32);
            }
            let rem = slice_frames - 1 - i;
            if rem < fade {
                let t = (rem as f64 + 0.5) / fade as f64;
                g = g.min((0.5 * (1.0 - (PI * t).cos())) as f32);
            }
        }
        l *= g;
        r *= g;
        out_stereo[i * 2] = l.clamp(-1.0, 1.0);
        out_stereo[i * 2 + 1] = r.clamp(-1.0, 1.0);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn scrub_worker<F: FnMut(&Report) -> bool>(
    mut source: EditedAudioSource,
    sink: Option<Box<dyn MonitorSink>>,
    mut ring_tx: rtrb::Producer<f32>,
    initial_frame: u64,
    config: PlaybackConfig,
    scrub_rx: std::sync::mpsc::Receiver<ScrubUpdate>,
    stop: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    mut emit: F,
) {
    let rate = source.rate().max(1);
    let sink_rate = sink.as_deref().map_or(rate, |s| s.format().rate.max(1));
    let total_frames = source.total_plan_frames();
    let dir = source.dir().to_path_buf();
    let slice_frames = fade_frames(sink_rate, SCRUB_SLICE_MS).max(1);
    let xfade_frames = fade_frames(sink_rate, SCRUB_XFADE_MS).min(slice_frames / 2);

    let gain_for = |level_db: f32| -> f32 {
        if config.muted {
            return 0.0;
        }
        let db = if level_db.is_finite() {
            level_db.clamp(MIN_MONITOR_LEVEL_DB, MAX_MONITOR_LEVEL_DB)
        } else {
            0.0
        };
        db_to_lin(db)
    };

    let mut cur_gain = gain_for(config.level_db);
    let mut cur_buf = vec![0.0f32; slice_frames * 2];
    let mut xfade_buf = vec![0.0f32; xfade_frames * 2];
    let mut scratch = Vec::new();
    let mut error_msg: Option<String> = None;
    let mut cur_frame = initial_frame.min(total_frames);

    if let Err(e) = render_scrub_slice(
        &mut source,
        cur_frame,
        config.speed,
        sink_rate,
        slice_frames,
        xfade_frames,
        true,
        &mut cur_buf,
        &mut scratch,
    ) {
        error_msg = Some(e.0);
    }
    for s in &mut cur_buf {
        *s *= cur_gain;
    }

    if config.emit_state_reports && error_msg.is_none() {
        let _ = emit(&Report::PlaybackState {
            state: PlaybackStatus::Playing,
            dir: Some(dir.clone()),
            frame: cur_frame,
            total_frames,
            rate,
            range_from: None,
            range_to: None,
            raw: false,
            error: None,
            warnings: config.warnings.clone(),
        });
    }

    let ring_capacity_samples = ring_tx.slots().max(SCRUB_CHUNK_FRAMES * 2);
    let target_ahead_samples = (TARGET_RING_BUFFER_FRAMES * 2).min(ring_capacity_samples);
    let mut last_slots = ring_tx.slots();
    let mut ever_drained = false;
    let mut slice_pos = 0usize;
    let mut pace_deadline = Instant::now();

    'scrub: while !stop.load(Ordering::Acquire) && error_msg.is_none() {
        let cur_slots = ring_tx.slots();
        if cur_slots > last_slots {
            ever_drained = true;
        }
        last_slots = cur_slots;
        if ring_tx.is_abandoned() {
            break 'scrub;
        }

        // Check for newer scrub positions and crossfade smoothly into the next 40 ms slice.
        let mut latest_upd: Option<ScrubUpdate> = None;
        while let Ok(u) = scrub_rx.try_recv() {
            latest_upd = Some(u);
        }
        if let Some(upd) = latest_upd {
            let xfade_len = (slice_frames - slice_pos).min(xfade_frames);
            for i in 0..xfade_len * 2 {
                xfade_buf[i] = cur_buf[slice_pos * 2 + i];
            }
            cur_frame = upd.frame_edited.min(total_frames);
            cur_gain = gain_for(upd.level_db);
            if let Err(e) = render_scrub_slice(
                &mut source,
                cur_frame,
                upd.speed,
                sink_rate,
                slice_frames,
                xfade_frames,
                xfade_len == 0,
                &mut cur_buf,
                &mut scratch,
            ) {
                error_msg = Some(e.0);
                break 'scrub;
            }
            for s in &mut cur_buf {
                *s *= cur_gain;
            }
            if xfade_len > 0 {
                for i in 0..xfade_len {
                    let t = (i as f64 + 0.5) / xfade_len as f64;
                    let g_in = (0.5 * (1.0 - (PI * t).cos())) as f32;
                    let g_out = 1.0 - g_in;
                    cur_buf[i * 2] = xfade_buf[i * 2] * g_out + cur_buf[i * 2] * g_in;
                    cur_buf[i * 2 + 1] = xfade_buf[i * 2 + 1] * g_out + cur_buf[i * 2 + 1] * g_in;
                }
            }
            slice_pos = 0;
            if config.emit_state_reports {
                let _ = emit(&Report::PlaybackState {
                    state: PlaybackStatus::Playing,
                    dir: Some(dir.clone()),
                    frame: cur_frame,
                    total_frames,
                    rate,
                    range_from: None,
                    range_to: None,
                    raw: false,
                    error: None,
                    warnings: Vec::new(),
                });
            }
        }

        if slice_pos >= slice_frames {
            break 'scrub;
        }

        let queued = ring_capacity_samples.saturating_sub(ring_tx.slots());
        if queued >= target_ahead_samples {
            if ever_drained {
                std::thread::park_timeout(Duration::from_millis(5));
                continue;
            }
            let now = Instant::now();
            if pace_deadline > now {
                std::thread::park_timeout((pace_deadline - now).min(Duration::from_millis(5)));
                continue;
            }
        }

        let n = SCRUB_CHUNK_FRAMES.min(slice_frames - slice_pos);
        let samples = n * 2;
        if ring_tx.slots() >= samples
            && let Ok(mut wchunk) = ring_tx.write_chunk(samples)
        {
            let src = &cur_buf[slice_pos * 2..(slice_pos + n) * 2];
            let (a, b) = wchunk.as_mut_slices();
            let split = a.len().min(samples);
            a[..split].copy_from_slice(&src[..split]);
            if split < samples {
                b[..samples - split].copy_from_slice(&src[split..samples]);
            }
            wchunk.commit_all();
        }
        slice_pos += n;
        last_slots = ring_tx.slots();

        let dur = Duration::from_secs_f64(n as f64 / f64::from(sink_rate));
        pace_deadline = Instant::now() + dur;
        if !ever_drained {
            std::thread::park_timeout(dur);
        }
    }

    if !stop.load(Ordering::Acquire) && error_msg.is_none() && !ring_tx.is_abandoned() {
        let drain_deadline = Instant::now() + Duration::from_millis(120);
        let mut prev_slots = ring_tx.slots();
        let mut last_progress = Instant::now();
        while !stop.load(Ordering::Acquire)
            && ring_tx.slots() < ring_capacity_samples
            && Instant::now() < drain_deadline
        {
            let now_slots = ring_tx.slots();
            if now_slots > prev_slots {
                prev_slots = now_slots;
                last_progress = Instant::now();
            } else if !ever_drained
                || Instant::now().duration_since(last_progress) >= Duration::from_millis(40)
            {
                break;
            }
            std::thread::park_timeout(Duration::from_millis(5));
        }
    }

    drop(ring_tx);
    drop(sink);

    if config.emit_state_reports || error_msg.is_some() {
        let _ = emit(&Report::PlaybackState {
            state: PlaybackStatus::Stopped,
            dir: Some(dir),
            frame: cur_frame,
            total_frames,
            rate,
            range_from: None,
            range_to: None,
            raw: false,
            error: error_msg,
            warnings: Vec::new(),
        });
    }

    finished.store(true, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SAMPLE_RATE;
    use crate::fake::{FakeBackend, FakeMonitorSink};
    use nv_record::{
        BextInfo, Caller, CivilTime, EditList, Format as WavFormat, Journal, JournalTrack, Op,
        SampleFormat, TakeState, WavWriter,
    };
    use std::f64::consts::TAU;
    use std::fs;
    use std::sync::atomic::AtomicU64;

    struct TmpDir(PathBuf);
    impl TmpDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir()
                .join(format!("nv-audio-pb-test-{}-{n}-{tag}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TmpDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn civil() -> CivilTime {
        CivilTime {
            year: 2026,
            month: 12,
            day: 13,
            hour: 19,
            minute: 30,
            second: 0,
        }
    }

    fn write_wav(path: &Path, channels: u16, sample_format: SampleFormat, samples: &[f32]) {
        let fmt = WavFormat {
            sample_format,
            channels,
            rate: SAMPLE_RATE,
        };
        let bext = BextInfo {
            description: "Test".into(),
            start: civil(),
            time_reference: 0,
        };
        let mut w = WavWriter::create(path, fmt, bext, nv_record::DEFAULT_RF64_LIMIT).unwrap();
        w.write_f32(samples).unwrap();
        w.finish(&[]).unwrap();
    }

    fn make_take_with_cut_and_silences(dir: &Path) -> (Journal, u64) {
        fs::create_dir_all(dir).unwrap();
        let total = 48_000u64; // 1.0 s total raw
        // Region 1 [0..16_000): +0.4 DC (or 440 Hz sine)
        // Region 2 [16_000..32_000): CUT OUT (high-level 0.9 square wave that must NOT be heard)
        // Region 3 [32_000..48_000): -0.4 DC (opposite sign! hard cut would have 0.8 jump!)
        let mut mono = Vec::with_capacity(total as usize);
        for i in 0..total as usize {
            let s = if i < 16_000 {
                0.4
            } else if i < 32_000 {
                if (i / 10) % 2 == 0 { 0.9 } else { -0.9 }
            } else {
                -0.4
            };
            mono.push(s);
        }
        write_wav(&dir.join("01 Mic.wav"), 1, SampleFormat::Pcm24, &mono);

        // Room tone file: constant 0.05 amplitude so room-tone fill is clearly distinguishable
        // from digital silence (0.0).
        let rt = vec![0.05f32; 4_800];
        write_wav(&dir.join(ROOM_TONE_FILE), 1, SampleFormat::Float32, &rt);

        let journal = Journal {
            version: 1,
            name: "Edit Playback".into(),
            state: TakeState::Complete,
            rate: SAMPLE_RATE,
            started: civil().to_iso(),
            time_reference: 0,
            recovery: None,
            stopped: Some(civil().to_iso()),
            edits_version: None,
            tracks: vec![JournalTrack {
                name: "Mic".into(),
                file: "01 Mic.wav".into(),
                channels: 1,
                sample_format: SampleFormat::Pcm24,
                frames_written: total,
                frames_flushed: total,
                frames_synced: total,
                final_frames: Some(total),
            }],
            markers: Vec::new(),
            pauses: Vec::new(),
        };
        journal.write(dir).unwrap();

        let mut edits = EditList::new(dir, SAMPLE_RATE);
        edits
            .apply(
                Caller::User,
                "Cut middle + room tone",
                &[
                    Op::Cut {
                        from: 16_000,
                        to: 32_000,
                        why: "you".into(),
                    },
                    Op::Silence {
                        track: "Mic".into(),
                        from: 40_000,
                        to: 44_000,
                        fill: SilenceFill::RoomTone,
                    },
                ],
                None,
                civil(),
            )
            .unwrap();

        (journal, total)
    }

    #[test]
    fn edited_source_skips_cuts_applies_10ms_soft_fades_and_fills_room_tone() {
        let tmp = TmpDir::new("soft-fade");
        let dir = tmp.path().join("take");
        make_take_with_cut_and_silences(&dir);

        // Total edited frames = 48_000 - 16_000 = 32_000.
        // Cut boundary sits at edited frame 16_000 (where +0.4 meets -0.4!).
        let mut src =
            EditedAudioSource::open_take(&dir, &[], 0, None, DEFAULT_CUT_FADE_MS).unwrap();
        assert_eq!(src.total_plan_frames(), 32_000);

        let mut all = Vec::new();
        let mut buf = vec![0.0f32; 512 * 2];
        loop {
            let n = src.fill_stereo_chunk(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            all.extend_from_slice(&buf[..n * 2]);
        }
        assert_eq!(all.len(), 32_000 * 2);

        // 1. Cut segment (0.9 square wave) was skipped completely (max abs never exceeds 0.45).
        assert!(all.iter().all(|&s| s.abs() <= 0.45));

        // 2. Without soft fade, +0.4 -> -0.4 at frame 16_000 would be a 0.80 step discontinuity.
        // With 10 ms soft fade (240 frames each side), step between adjacent frames across the
        // entire cut region [15_700..16_300] is tiny!
        let mut max_step = 0.0f32;
        for f in 15_700..16_300 {
            let step = (all[(f + 1) * 2] - all[f * 2]).abs();
            max_step = max_step.max(step);
        }
        assert!(
            max_step < 0.01,
            "expected click-free 10 ms soft fade across cut boundary, got max step {max_step}"
        );
        // Right at the boundary frame 16_000, signal is smoothly faded to ~0.
        assert!(all[16_000 * 2].abs() < 0.01);

        // 3. Room tone span [24_000..28_000) in edited time (raw [40_000..44_000)) plays 0.05!
        let mid_rt = all[26_000 * 2];
        assert!(
            (mid_rt - 0.05).abs() < 0.01,
            "expected room tone (~0.05), got {mid_rt}"
        );
    }

    #[test]
    fn audition_around_cut_window_plays_exact_edited_slice_to_fake_monitor_sink() {
        let tmp = TmpDir::new("audition-window");
        let dir = tmp.path().join("take");
        make_take_with_cut_and_silences(&dir);

        // Audition around cut at edited frame 16_000: [12_000 .. 20_000) = 8_000 frames.
        let src =
            EditedAudioSource::open_take(&dir, &[], 12_000, Some(20_000), DEFAULT_CUT_FADE_MS)
                .unwrap();
        assert_eq!(src.window_frames(), 8_000);

        let (ring_tx, ring_rx) = rtrb::RingBuffer::<f32>::new(16_384 * 2);
        let mut sink =
            FakeMonitorSink::new(FakeBackend::default_headphones_output(), 5.33, ring_rx);

        let mut pb = EnginePlayback::new();
        pb.start_to_ring(
            src,
            ring_tx,
            PlaybackConfig {
                level_db: 0.0,
                speed: 1.0,
                muted: false,
                warnings: Vec::new(),
                emit_state_reports: false,
                raw: false,
            },
            |_| true,
        )
        .unwrap();

        let mut out = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut pull_buf = vec![0.0f32; 256 * 2];
        while out.len() < 8_000 * 2 && Instant::now() < deadline {
            let got = sink.pull_into(&mut pull_buf);
            if got > 0 {
                out.extend_from_slice(&pull_buf[..got]);
            } else {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        pb.stop();
        assert!(!pb.is_active());
        assert!(out.len() >= 8_000 * 2);
        // Verify positive before cut (around frame 2_000 = edited 14_000) and negative after cut
        // (around frame 6_000 = edited 18_000).
        assert!(out[2_000 * 2] > 0.2);
        assert!(out[6_000 * 2] < -0.2);
    }

    #[test]
    fn raw_range_preroll_reads_exact_segment_from_sine_wav() {
        let tmp = TmpDir::new("raw-preroll");
        let dir = tmp.path().join("take");
        fs::create_dir_all(&dir).unwrap();
        let frames = 48_000usize;
        let sine: Vec<f32> = (0..frames)
            .map(|n| (0.5 * (TAU * 1000.0 * n as f64 / f64::from(SAMPLE_RATE)).sin()) as f32)
            .collect();
        write_wav(&dir.join("01 Mic.wav"), 1, SampleFormat::Pcm24, &sine);

        let specs = vec![RecordingTrackSpec::raw_mono("Mic", "01 Mic.wav", "d", 0)];
        let mut src = EditedAudioSource::open_raw_range(&dir, &specs, 24_000, 12_000, 5.0).unwrap();
        assert_eq!(src.window_frames(), 12_000);

        let mut out = vec![0.0f32; 12_000 * 2];
        let n = src.fill_stereo_chunk(&mut out).unwrap();
        assert_eq!(n, 12_000);
        assert_eq!(src.fill_stereo_chunk(&mut out[..64]).unwrap(), 0);

        // Midpoint frame 6_000 corresponds to raw frame 30_000.
        let expected = sine[30_000];
        assert!((out[6_000 * 2] - expected).abs() < 1e-4);
        assert!((out[6_000 * 2 + 1] - expected).abs() < 1e-4);
    }

    #[test]
    fn oversized_wav_header_chunk_is_rejected_without_oom() {
        let tmp = TmpDir::new("bad-wav-chunk");
        let path = tmp.path().join("bad.wav");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&100u32.to_le_bytes());
        bytes.extend_from_slice(b"WAVE");
        bytes.extend_from_slice(b"fmt ");
        bytes.extend_from_slice(&u32::MAX.to_le_bytes());
        fs::write(&path, bytes).unwrap();

        let err = TakeWavReader::open(&path).err().unwrap();
        assert!(err.0.contains("unexpectedly large"), "{err}");
    }

    #[test]
    fn varispeed_playback_supports_jog_fast_forward_and_reverse() {
        let tmp = TmpDir::new("varispeed-playback");
        let dir = tmp.path().join("take");
        make_take_with_cut_and_silences(&dir);

        // Slow 0.25x jog over a 2_000-frame slice [10_000 .. 12_000) yields ~8_000 output frames.
        let slow_src =
            EditedAudioSource::open_take(&dir, &[], 10_000, Some(12_000), DEFAULT_CUT_FADE_MS)
                .unwrap();
        let mut slow = VarispeedSource::new(slow_src, 0.25);
        let mut slow_out = vec![0.0f32; 16_000 * 2];
        let mut slow_frames = 0usize;
        loop {
            let n = slow
                .fill_stereo_chunk(&mut slow_out[slow_frames * 2..])
                .unwrap();
            if n == 0 {
                break;
            }
            slow_frames += n;
        }
        assert!((7_900..=8_100).contains(&slow_frames), "got {slow_frames}");
        assert!(slow_out[2_000 * 2] > 0.2, "positive half before cut");

        // Negative speed (-2.0x) plays reverse across cut boundary: -0.4 first, then +0.4!
        let rev_src =
            EditedAudioSource::open_take(&dir, &[], 12_000, Some(20_000), DEFAULT_CUT_FADE_MS)
                .unwrap();
        let mut rev = VarispeedSource::new(rev_src, -2.0);
        let mut rev_out = vec![0.0f32; 8_000 * 2];
        let mut rev_frames = 0usize;
        loop {
            let n = rev
                .fill_stereo_chunk(&mut rev_out[rev_frames * 2..])
                .unwrap();
            if n == 0 {
                break;
            }
            rev_frames += n;
        }
        assert!((3_900..=4_100).contains(&rev_frames), "got {rev_frames}");
        assert!(
            rev_out[500 * 2] < -0.2,
            "reversed audio should start in negative region"
        );
        assert!(
            rev_out[(rev_frames - 500) * 2] > 0.2,
            "reversed audio should end in positive region"
        );
    }

    #[test]
    fn scrub_slices_crossfade_smoothly_across_40ms_updates() {
        let tmp = TmpDir::new("scrub-slices");
        let dir = tmp.path().join("take");
        make_take_with_cut_and_silences(&dir);

        let src = EditedAudioSource::open_take(&dir, &[], 0, None, DEFAULT_CUT_FADE_MS).unwrap();
        let (ring_tx, ring_rx) = rtrb::RingBuffer::<f32>::new(16_384 * 2);
        let mut sink =
            FakeMonitorSink::new(FakeBackend::default_headphones_output(), 5.33, ring_rx);

        let mut pb = EnginePlayback::new();
        pb.start_scrub_to_ring(
            src,
            Vec::new(),
            None,
            ring_tx,
            4_000,
            PlaybackConfig {
                level_db: 0.0,
                speed: 1.0,
                muted: false,
                warnings: Vec::new(),
                emit_state_reports: false,
                raw: false,
            },
            |_| true,
        )
        .unwrap();

        let mut out = Vec::new();
        let mut pull_buf = vec![0.0f32; 256 * 2];
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut updated = false;
        while Instant::now() < deadline {
            let got = sink.pull_into(&mut pull_buf);
            if got > 0 {
                out.extend_from_slice(&pull_buf[..got]);
                if !updated && out.len() >= 480 * 2 {
                    // Scrub onto negative region (~18_000) seamlessly via 8 ms crossfade.
                    let _ = pb.try_update_scrub(&dir, &[], false, &None, 18_000, -1.0, 0.0);
                    updated = true;
                }
            } else if !pb.is_active() {
                break;
            } else {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        pb.stop();
        assert!(updated);
        let slice_expected = fade_frames(SAMPLE_RATE, SCRUB_SLICE_MS);
        assert!(
            out.len() >= slice_expected * 2,
            "expected at least one 40 ms slice ({slice_expected} frames), got {}",
            out.len() / 2
        );
        // No huge click discontinuity anywhere across the crossfade into the negative region.
        let mut max_step = 0.0f32;
        for f in 10..(out.len() / 2 - 1) {
            max_step = max_step.max((out[(f + 1) * 2] - out[f * 2]).abs());
        }
        assert!(
            max_step < 0.25,
            "expected smooth crossfaded scrub, max step {max_step}"
        );
    }

    struct SimOutputSink {
        ring: Arc<std::sync::Mutex<Option<rtrb::Consumer<f32>>>>,
        output: crate::monitor::OutputInfo,
        sink_rate: u32,
        latency_ms: f32,
        underruns: AtomicU64,
    }

    impl MonitorSink for SimOutputSink {
        fn output_info(&self) -> crate::monitor::OutputInfo {
            self.output.clone()
        }

        fn format(&self) -> crate::backend::Format {
            crate::backend::Format {
                rate: self.sink_rate,
                channels: 2,
            }
        }

        fn latency_ms(&self) -> Option<f32> {
            Some(self.latency_ms)
        }

        fn underruns(&self) -> u64 {
            self.underruns.load(Ordering::Relaxed)
        }

        fn pull_into(&mut self, out: &mut [f32]) -> usize {
            let mut guard = self.ring.lock().unwrap_or_else(|p| p.into_inner());
            let Some(ring) = guard.as_mut() else {
                out.fill(0.0);
                return 0;
            };
            crate::monitor::pull_from_ring(ring, out, &self.underruns)
        }
    }

    fn write_click_take(
        dir: &Path,
        sample_rate: u32,
        total_frames: u64,
        click_frames: &[u64],
        cut: Option<(u64, u64)>,
    ) {
        fs::create_dir_all(dir).unwrap();
        let mut mono = vec![0.0f32; total_frames as usize];
        for &cf in click_frames {
            if (cf as usize) < mono.len() {
                mono[cf as usize] = 0.95;
            }
        }
        let fmt = WavFormat {
            sample_format: SampleFormat::Float32,
            channels: 1,
            rate: sample_rate,
        };
        let bext = BextInfo {
            description: "ClickTrack".into(),
            start: civil(),
            time_reference: 0,
        };
        let mut w = WavWriter::create(
            &dir.join("01 Mic.wav"),
            fmt,
            bext,
            nv_record::DEFAULT_RF64_LIMIT,
        )
        .unwrap();
        w.write_f32(&mono).unwrap();
        w.finish(&[]).unwrap();

        let journal = Journal {
            version: 1,
            name: "Click Track".into(),
            state: TakeState::Complete,
            rate: sample_rate,
            started: civil().to_iso(),
            time_reference: 0,
            recovery: None,
            stopped: Some(civil().to_iso()),
            edits_version: None,
            tracks: vec![JournalTrack {
                name: "Mic".into(),
                file: "01 Mic.wav".into(),
                channels: 1,
                sample_format: SampleFormat::Float32,
                frames_written: total_frames,
                frames_flushed: total_frames,
                frames_synced: total_frames,
                final_frames: Some(total_frames),
            }],
            markers: Vec::new(),
            pauses: Vec::new(),
        };
        journal.write(dir).unwrap();

        if let Some((from, to)) = cut {
            let mut edits = EditList::new(dir, sample_rate);
            edits
                .apply(
                    Caller::User,
                    "Cut segment",
                    &[Op::Cut {
                        from,
                        to,
                        why: "you".into(),
                    }],
                    None,
                    civil(),
                )
                .unwrap();
        }
    }

    #[derive(Clone, Debug)]
    struct TimedReport {
        at: Instant,
        state: PlaybackStatus,
        frame: u64,
        rate: u32,
    }

    fn measure_click_sync_scenario(
        label: &str,
        source_rate: u32,
        sink_rate: u32,
        sink_latency_ms: f32,
        cut: Option<(u64, u64)>,
        click_secs: &[f64],
    ) -> f64 {
        let tmp = TmpDir::new("click-sync");
        let dir = tmp.path().join("take");
        let total_frames = u64::from(source_rate) * 3;
        let click_raw: Vec<u64> = click_secs
            .iter()
            .map(|&s| (s * f64::from(source_rate)).round() as u64)
            .collect();
        write_click_take(&dir, source_rate, total_frames, &click_raw, cut);

        let src = EditedAudioSource::open_take(&dir, &[], 0, None, DEFAULT_CUT_FADE_MS).unwrap();
        let (ring_tx, ring_rx) =
            rtrb::RingBuffer::<f32>::new(crate::monitor::MONITOR_RING_FRAMES * 2);
        let ring_arc = Arc::new(std::sync::Mutex::new(Some(ring_rx)));
        let sink = Box::new(SimOutputSink {
            ring: Arc::clone(&ring_arc),
            output: FakeBackend::default_headphones_output(),
            sink_rate,
            latency_ms: sink_latency_ms,
            underruns: AtomicU64::new(0),
        });

        let reports: Arc<std::sync::Mutex<Vec<TimedReport>>> = Arc::default();
        let reports_w = Arc::clone(&reports);

        let mut pb = EnginePlayback::new();
        pb.start_sink(
            src,
            sink,
            ring_tx,
            PlaybackConfig {
                level_db: 0.0,
                speed: 1.0,
                muted: false,
                warnings: Vec::new(),
                emit_state_reports: true,
                raw: false,
            },
            move |rep| {
                if let Report::PlaybackState {
                    state, frame, rate, ..
                } = rep
                {
                    reports_w.lock().unwrap().push(TimedReport {
                        at: Instant::now(),
                        state: *state,
                        frame: *frame,
                        rate: *rate,
                    });
                }
                true
            },
        )
        .unwrap();

        // Simulate PipeWire output callback pulling 256 frames every 256 / sink_rate s,
        // passing through a FIFO delay line of `sink_latency_ms`.
        let quantum = 256usize;
        let quantum_dur = Duration::from_secs_f64(quantum as f64 / f64::from(sink_rate));
        let delay_frames =
            ((f64::from(sink_latency_ms) * 0.001) * f64::from(sink_rate)).round() as usize;
        let mut delay_line = vec![0.0f32; delay_frames];
        let mut delay_pos = 0usize;
        let mut pull_buf = vec![0.0f32; quantum * 2];
        let mut heard_clicks: Vec<(usize, Instant)> = Vec::new();
        let mut next_tick = Instant::now();
        let start = next_tick;
        let max_dur = Duration::from_secs(5);
        let mut out_frame_idx = 0usize;
        let mut last_click_out = 0usize;

        while pb.is_active() && start.elapsed() < max_dur {
            let now = Instant::now();
            if now < next_tick {
                std::thread::sleep((next_tick - now).min(Duration::from_millis(2)));
                continue;
            }
            next_tick += quantum_dur;
            let pull_at = Instant::now();
            let got = {
                let mut g = ring_arc.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(ring) = g.as_mut() {
                    let avail = (ring.slots() / 2) * 2;
                    let take = avail.min(pull_buf.len());
                    if take > 0
                        && let Ok(chunk) = ring.read_chunk(take)
                    {
                        let (a, b) = chunk.as_slices();
                        let s1 = a.len().min(take);
                        pull_buf[..s1].copy_from_slice(&a[..s1]);
                        if s1 < take {
                            pull_buf[s1..take].copy_from_slice(&b[..take - s1]);
                        }
                        chunk.commit_all();
                    }
                    pull_buf[take..].fill(0.0);
                    take / 2
                } else {
                    pull_buf.fill(0.0);
                    0
                }
            };
            if got == 0 {
                // Sink hasn't received audio yet; advance delay line with zeros.
            }
            for i in 0..quantum {
                let sample = pull_buf[i * 2];
                let out_sample = if delay_line.is_empty() {
                    sample
                } else {
                    let d = delay_line[delay_pos];
                    delay_line[delay_pos] = sample;
                    delay_pos = (delay_pos + 1) % delay_line.len();
                    d
                };
                if out_sample.abs() > 0.35 && out_frame_idx.saturating_sub(last_click_out) > 2000 {
                    last_click_out = out_frame_idx;
                    let frame_time =
                        pull_at + Duration::from_secs_f64(i as f64 / f64::from(sink_rate));
                    heard_clicks.push((out_frame_idx, frame_time));
                }
                out_frame_idx += 1;
            }
        }
        // Drain remaining delay line after playback worker exits.
        for _ in 0..(delay_frames / quantum + 2) {
            let pull_at = next_tick;
            next_tick += quantum_dur;
            for i in 0..quantum {
                let out_sample = if delay_line.is_empty() {
                    0.0
                } else {
                    let d = delay_line[delay_pos];
                    delay_line[delay_pos] = 0.0;
                    delay_pos = (delay_pos + 1) % delay_line.len();
                    d
                };
                if out_sample.abs() > 0.35 && out_frame_idx.saturating_sub(last_click_out) > 2000 {
                    last_click_out = out_frame_idx;
                    let frame_time =
                        pull_at + Duration::from_secs_f64(i as f64 / f64::from(sink_rate));
                    heard_clicks.push((out_frame_idx, frame_time));
                }
                out_frame_idx += 1;
            }
        }
        pb.stop();

        // Map raw click frames to expected edited frames.
        let expected_edited: Vec<u64> = click_raw
            .iter()
            .map(|&r| match cut {
                Some((a, _b)) if r > a => match cut {
                    Some((ca, cb)) if r >= cb => r - (cb - ca),
                    _ => a,
                },
                _ => r,
            })
            .collect();

        let reps = reports.lock().unwrap().clone();
        let mut max_abs_ms = 0.0f64;
        assert_eq!(
            heard_clicks.len(),
            expected_edited.len(),
            "{label}: expected {} clicks, heard {}",
            expected_edited.len(),
            heard_clicks.len()
        );
        for (idx, (_, heard_at)) in heard_clicks.iter().enumerate() {
            let exp_ed = expected_edited[idx];
            // Find the latest Playing report before or at `heard_at` (simulating edit.rs Play::frame).
            let ui_ed = reps
                .iter()
                .rev()
                .find(|r| r.state == PlaybackStatus::Playing && r.at <= *heard_at)
                .map(|r| {
                    let dt = heard_at.duration_since(r.at).as_secs_f64();
                    r.frame as f64 + dt * f64::from(r.rate)
                })
                .unwrap_or(0.0);
            let err_ms = (ui_ed - exp_ed as f64) * 1000.0 / f64::from(source_rate);
            max_abs_ms = max_abs_ms.max(err_ms.abs());
        }
        assert!(
            max_abs_ms <= 20.0,
            "{label}: max_abs_ms={max_abs_ms:.2} ms exceeds 20.0 ms"
        );
        // Verify wall-clock pacing between first and last click matches source duration (no 44.1->48 kHz speedup).
        if heard_clicks.len() >= 2 {
            let first_t = heard_clicks.first().unwrap().1;
            let last_t = heard_clicks.last().unwrap().1;
            let actual_span_s = last_t.duration_since(first_t).as_secs_f64();
            let expected_span_s = (expected_edited.last().unwrap()
                - expected_edited.first().unwrap()) as f64
                / f64::from(source_rate);
            assert!(
                (actual_span_s - expected_span_s).abs() <= 0.025,
                "{label}: playback span {actual_span_s:.4} s vs expected {expected_span_s:.4} s"
            );
        }
        max_abs_ms
    }

    #[test]
    fn playback_position_tracks_audible_click_track_within_20ms_across_rates_cuts_and_sink_delays()
    {
        for (label, source_rate, sink_rate, sink_latency_ms, cut, clicks) in [
            (
                "48kHz_wired_25ms",
                48_000u32,
                48_000u32,
                25.0f32,
                None,
                &[0.50f64, 1.00, 1.50, 2.00][..],
            ),
            (
                "48kHz_bt_180ms",
                48_000,
                48_000,
                180.0,
                None,
                &[0.50, 1.00, 1.50, 2.00],
            ),
            (
                "48kHz_cut_25ms",
                48_000,
                48_000,
                25.0,
                Some((12_000u64, 36_000u64)),
                &[0.15, 1.25, 1.75, 2.25],
            ),
            (
                "44.1kHz_on_48kHz_sink_25ms",
                44_100,
                48_000,
                25.0,
                None,
                &[0.50, 1.00, 1.50, 2.00],
            ),
        ] {
            let max_ms = measure_click_sync_scenario(
                label,
                source_rate,
                sink_rate,
                sink_latency_ms,
                cut,
                clicks,
            );
            assert!(max_ms <= 20.0, "{label}: {max_ms:.2} ms");
        }
    }

    #[test]
    fn varispeed_resamples_44100hz_take_to_48000hz_sink_without_speed_or_pitch_drift() {
        let tmp = TmpDir::new("resample-44k1");
        let dir = tmp.path().join("take");
        let rate = 44_100u32;
        let total = u64::from(rate) * 2;
        let click_at = u64::from(rate); // 1.000 s
        write_click_take(&dir, rate, total, &[click_at], None);

        let src = EditedAudioSource::open_take(&dir, &[], 0, None, DEFAULT_CUT_FADE_MS).unwrap();
        let mut vs = VarispeedSource::with_output_rate(src, 1.0, 48_000);
        let mut out = Vec::new();
        let mut buf = vec![0.0f32; 1024 * 2];
        loop {
            let n = vs.fill_stereo_chunk(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n * 2]);
        }
        let out_frames = out.len() / 2;
        // 2.000 s at 48_000 Hz = 96_000 frames; click at 1.000 s = frame 48_000.
        assert!(
            (95_990..=96_010).contains(&out_frames),
            "expected ~96_000 frames at 48 kHz, got {out_frames}"
        );
        let peak_frame = (0..out_frames)
            .max_by(|&a, &b| out[a * 2].abs().total_cmp(&out[b * 2].abs()))
            .unwrap();
        assert!(
            peak_frame.abs_diff(48_000) <= 2,
            "expected click at 48_000 (1.000 s @ 48 kHz), got {peak_frame}"
        );
    }

    #[test]
    fn live_listen_blends_strength_crossfades_and_falls_back_to_original_without_silence() {
        let dir = TmpDir::new("nv-live-listen");
        let rec_dir = dir.path().join("recordings");
        let take_dir = rec_dir.join("take-live");
        std::fs::create_dir_all(&take_dir).unwrap();

        let total_frames = 104_000usize; // ~2.17 s @ 48 kHz (crosses 96_000 boundary)
        let orig_samples = vec![0.20f32; total_frames * 2];
        write_wav(
            &take_dir.join("Mix.wav"),
            2,
            SampleFormat::Float32,
            &orig_samples,
        );
        let enh_chunk0 = vec![0.60f32; 96_000 * 2];
        let listen_dir = rec_dir
            .join(nv_ipc::worker::SCRATCH_DIR)
            .join(nv_ipc::worker::LISTEN_DIR)
            .join("take-live");
        let chunks_dir = listen_dir.join(nv_ipc::worker::LISTEN_CHUNKS_DIR);
        std::fs::create_dir_all(&chunks_dir).unwrap();
        write_wav(
            &chunks_dir.join("c0_t0.wav"),
            2,
            SampleFormat::Float32,
            &enh_chunk0,
        );

        let manifest_path = listen_dir.join(nv_ipc::worker::LISTEN_MANIFEST_FILE);
        let write_manifest = |enabled: bool, strength: f32, generation: u64| {
            let m = nv_ipc::worker::ListenManifest {
                enabled,
                strength,
                rate: SAMPLE_RATE,
                chunk_frames: 96_000,
                generation,
                tracks: vec!["Mix.wav".into()],
            };
            std::fs::write(&manifest_path, serde_json::to_vec(&m).unwrap()).unwrap();
        };

        let journal = Journal {
            version: 1,
            name: "Live Listen".into(),
            state: TakeState::Complete,
            rate: SAMPLE_RATE,
            started: civil().to_iso(),
            time_reference: 0,
            recovery: None,
            stopped: Some(civil().to_iso()),
            edits_version: None,
            tracks: vec![JournalTrack {
                name: "Mix".into(),
                file: "Mix.wav".into(),
                channels: 2,
                sample_format: SampleFormat::Float32,
                frames_written: total_frames as u64,
                frames_flushed: total_frames as u64,
                frames_synced: total_frames as u64,
                final_frames: Some(total_frames as u64),
            }],
            markers: Vec::new(),
            pauses: Vec::new(),
        };
        journal.write(&take_dir).unwrap();

        // 1. Live strength = 0.0 gives exact original.
        write_manifest(true, 0.0, 1);
        let mut src =
            EditedAudioSource::open_take(&take_dir, &[], 0, None, DEFAULT_CUT_FADE_MS).unwrap();

        let mut buf = vec![0.0f32; 4_096 * 2];
        let n0 = src.fill_stereo_chunk(&mut buf).unwrap();
        assert_eq!(n0, 4_096);
        assert!(
            buf[1_000..n0 * 2].iter().all(|&s| (s - 0.20).abs() < 1e-5),
            "strength 0.0 must output original audio (sample[1000]={})",
            buf[1_000]
        );
        assert!(src.listen_warning().is_none());

        // 2. Change strength live to 0.5 mid-stream: slews cleanly to 0.40 without stepping/clicks.
        std::thread::sleep(Duration::from_millis(20));
        write_manifest(true, 0.5, 1);
        let n1 = src.fill_stereo_chunk(&mut buf).unwrap();
        assert_eq!(n1, 4_096);
        let mut max_step = 0.0f32;
        for f in 1..n1 {
            max_step = max_step.max((buf[f * 2] - buf[(f - 1) * 2]).abs());
        }
        assert!(
            max_step < 0.005,
            "live strength change clicked: max_step={max_step}"
        );
        let tail_val = buf[(n1 - 1) * 2];
        assert!(
            (tail_val - 0.40).abs() < 1e-4,
            "expected blended 0.40 at strength 0.5, got {tail_val}"
        );

        // 3. Advance up to and across frame 96_000 where c1_t0.wav is MISSING:
        // must crossfade back to 0.20 before frame 96_000, NEVER output silence, and warn.
        let mut all_tail = Vec::new();
        loop {
            let n = src.fill_stereo_chunk(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            all_tail.extend_from_slice(&buf[..n * 2]);
        }
        let body_end = all_tail.len().saturating_sub(1_024);
        assert!(
            all_tail[..body_end]
                .iter()
                .all(|&s| (0.19..=0.61).contains(&s)),
            "fallback emitted silence or out-of-bounds sample!"
        );
        // After crossing into chunk 1 (offset past 96_000 - 8_192), samples must equal original 0.20.
        let after_boundary_idx = (96_000usize - 8_192 + 512) * 2;
        assert!(
            (all_tail[after_boundary_idx] - 0.20).abs() < 1e-5,
            "missing chunk 1 must fall back to original 0.20, got {}",
            all_tail[after_boundary_idx]
        );
        assert_eq!(
            src.listen_warning(),
            Some(nv_ipc::worker::LISTEN_LAG_WARNING)
        );
    }

    /// A mono DC take (0.5) with a cut at source [5_000, 10_000) and a -12 dB level change
    /// (breath) at source [20_000, 30_000) with 20 ms soft edges.
    fn make_take_with_gain(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        let total = 48_000u64;
        write_wav(
            &dir.join("01 Mic.wav"),
            1,
            SampleFormat::Pcm24,
            &vec![0.5f32; total as usize],
        );
        let journal = Journal {
            version: 1,
            name: "Gain Playback".into(),
            state: TakeState::Complete,
            rate: SAMPLE_RATE,
            started: civil().to_iso(),
            time_reference: 0,
            recovery: None,
            stopped: Some(civil().to_iso()),
            edits_version: None,
            tracks: vec![JournalTrack {
                name: "Mic".into(),
                file: "01 Mic.wav".into(),
                channels: 1,
                sample_format: SampleFormat::Pcm24,
                frames_written: total,
                frames_flushed: total,
                frames_synced: total,
                final_frames: Some(total),
            }],
            markers: Vec::new(),
            pauses: Vec::new(),
        };
        journal.write(dir).unwrap();
        let mut edits = EditList::new(dir, SAMPLE_RATE);
        edits
            .apply(
                Caller::User,
                "Cut + breath",
                &[
                    Op::Cut {
                        from: 5_000,
                        to: 10_000,
                        why: "you".into(),
                    },
                    Op::gain(None, 20_000, 30_000, -12.0, 20.0, "breath"),
                ],
                None,
                civil(),
            )
            .unwrap();
    }

    fn drain(src: &mut EditedAudioSource) -> Vec<f32> {
        let mut all = Vec::new();
        let mut buf = vec![0.0f32; 700 * 2];
        loop {
            let n = src.fill_stereo_chunk(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            all.extend_from_slice(&buf[..n * 2]);
        }
        all
    }

    #[test]
    fn edited_playback_applies_gain_edits_softly_and_only_inside_them() {
        let tmp = TmpDir::new("gain-playback");
        let dir = tmp.path().join("take");
        make_take_with_gain(&dir);

        let mut src =
            EditedAudioSource::open_take(&dir, &[], 0, None, DEFAULT_CUT_FADE_MS).unwrap();
        assert_eq!(src.total_plan_frames(), 43_000);
        let all = drain(&mut src);
        let left = |f: usize| all[f * 2];
        let target = 0.5 * 10f32.powf(-12.0 / 20.0);
        // The breath sits at edited [15_000, 25_000) (the cut moved it 5_000 frames earlier).
        for f in [16_000, 20_000, 23_900] {
            assert!(
                (left(f) - target).abs() < 2e-3,
                "frame {f} inside the breath is lowered: {} vs {target}",
                left(f)
            );
        }
        // Unchanged outside (away from the window edges and the cut fade at 5_000).
        for f in [2_000, 12_000, 14_000, 26_000, 40_000] {
            assert!(
                (left(f) - 0.5).abs() < 2e-3,
                "frame {f} outside the breath is untouched: {}",
                left(f)
            );
        }
        // No clicks: the level slides over the 20 ms edges, never jumps.
        let max_step = (14_500..25_500)
            .map(|f| (left(f + 1) - left(f)).abs())
            .fold(0.0f32, f32::max);
        assert!(max_step < 2e-3, "soft edges, largest step {max_step}");

        // Raw playback (rejected retakes) ignores edits, gains included.
        let mut raw =
            EditedAudioSource::open_take_with_raw(&dir, &[], 0, None, DEFAULT_CUT_FADE_MS, true)
                .unwrap();
        let all_raw = drain(&mut raw);
        assert!(
            (all_raw[25_000 * 2] - 0.5).abs() < 2e-3,
            "raw stays at full level"
        );
    }

    #[test]
    fn varispeed_playback_also_hears_the_gain() {
        let tmp = TmpDir::new("gain-varispeed");
        let dir = tmp.path().join("take");
        make_take_with_gain(&dir);
        let src = EditedAudioSource::open_take(&dir, &[], 0, None, DEFAULT_CUT_FADE_MS).unwrap();
        let mut vs = VarispeedSource::new(src, 1.0);
        let mut all = Vec::new();
        let mut buf = vec![0.0f32; 512 * 2];
        loop {
            let n = vs.fill_stereo_chunk(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            all.extend_from_slice(&buf[..n * 2]);
        }
        let target = 0.5 * 10f32.powf(-12.0 / 20.0);
        assert!(
            (all[20_000 * 2] - target).abs() < 5e-3,
            "{}",
            all[20_000 * 2]
        );
        assert!((all[40_000 * 2] - 0.5).abs() < 5e-3, "{}", all[40_000 * 2]);
    }
}
