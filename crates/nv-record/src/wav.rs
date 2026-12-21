//! Streaming WAV/BWF writer with RF64 support.
//!
//! File layout (fixed, so the header can be rewritten in place and recovered):
//!
//! | Offset | Chunk |
//! |---|---|
//! | 0 | `RIFF` (or `RF64`), size, `WAVE` |
//! | 12 | `JUNK` of 28 bytes, turned into `ds64` when the file goes RF64 |
//! | 48 | `fmt ` (16 bytes) |
//! | 72 | `bext` (602 bytes) |
//! | 682 | `data`, size |
//! | 690 | audio, then (at finish) a pad byte, `cue ` and `LIST adtl` |

use crate::error::{Error, Result};
use crate::journal::Marker;
use crate::time::CivilTime;
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::FileExt;
use std::path::Path;

/// Where the audio starts in every file.
pub const HEADER_LEN: u64 = 690;

/// Audio bytes after which a file switches to RF64: 4 GiB minus the header and 1 MiB of room
/// for the tail chunks. Tests pass a much lower limit.
pub const DEFAULT_RF64_LIMIT: u64 = u32::MAX as u64 - HEADER_LEN - 1024 * 1024;

/// Pending bytes are written to the file when they pass this size.
const SPILL_BYTES: usize = 32 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SampleFormat {
    /// 24-bit integer PCM, for raw tracks.
    Pcm24,
    /// 32-bit float, for the mix.
    Float32,
}

impl SampleFormat {
    pub fn bytes_per_sample(self) -> u64 {
        match self {
            SampleFormat::Pcm24 => 3,
            SampleFormat::Float32 => 4,
        }
    }
}

/// The audio format of one file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub sample_format: SampleFormat,
    pub channels: u16,
    pub rate: u32,
}

impl Format {
    pub fn frame_bytes(&self) -> u64 {
        self.sample_format.bytes_per_sample() * u64::from(self.channels)
    }

    pub fn bytes_per_second(&self) -> u64 {
        self.frame_bytes() * u64::from(self.rate)
    }

    fn validate(&self) -> Result<()> {
        if self.channels == 0 || self.rate == 0 {
            return Err(Error::Invalid("channels and rate must be above 0".into()));
        }
        Ok(())
    }
}

/// Fields for the BWF `bext` chunk. No serial numbers and no host name (CONTRIBUTING.md).
#[derive(Clone, Debug)]
pub struct BextInfo {
    /// The take name (at most 256 bytes are kept).
    pub description: String,
    /// Wall-clock start.
    pub start: CivilTime,
    /// Sample number of the first frame, equal for all tracks.
    pub time_reference: u64,
}

fn put_u16(v: &mut Vec<u8>, x: u16) {
    v.extend_from_slice(&x.to_le_bytes());
}
fn put_u32(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_le_bytes());
}
fn put_u64(v: &mut Vec<u8>, x: u64) {
    v.extend_from_slice(&x.to_le_bytes());
}

fn put_fixed(v: &mut Vec<u8>, text: &str, len: usize) {
    let ascii: Vec<u8> = text
        .chars()
        .map(|c| {
            if c.is_ascii() && !c.is_control() {
                c as u8
            } else {
                b'?'
            }
        })
        .take(len)
        .collect();
    v.extend_from_slice(&ascii);
    v.resize(v.len() + (len - ascii.len()), 0);
}

/// Builds the 690-byte header. `data_bytes` is the audio size, `tail_bytes` what follows the
/// audio after the pad byte.
pub(crate) fn build_header(
    fmt: &Format,
    bext: &BextInfo,
    data_bytes: u64,
    tail_bytes: u64,
    rf64: bool,
) -> Vec<u8> {
    let file_len = HEADER_LEN + data_bytes + (data_bytes & 1) + tail_bytes;
    let rf64 = rf64 || file_len - 8 > u64::from(u32::MAX) - 1;
    let riff_size = file_len - 8;
    let frames = data_bytes / fmt.frame_bytes();
    let mut h = Vec::with_capacity(HEADER_LEN as usize);
    h.extend_from_slice(if rf64 { b"RF64" } else { b"RIFF" });
    put_u32(&mut h, if rf64 { u32::MAX } else { riff_size as u32 });
    h.extend_from_slice(b"WAVE");
    if rf64 {
        h.extend_from_slice(b"ds64");
        put_u32(&mut h, 28);
        put_u64(&mut h, riff_size);
        put_u64(&mut h, data_bytes);
        put_u64(&mut h, frames);
        put_u32(&mut h, 0);
    } else {
        h.extend_from_slice(b"JUNK");
        put_u32(&mut h, 28);
        h.extend_from_slice(&[0u8; 28]);
    }
    let (tag, bits) = match fmt.sample_format {
        SampleFormat::Pcm24 => (1u16, 24u16),
        SampleFormat::Float32 => (3u16, 32u16),
    };
    h.extend_from_slice(b"fmt ");
    put_u32(&mut h, 16);
    put_u16(&mut h, tag);
    put_u16(&mut h, fmt.channels);
    put_u32(&mut h, fmt.rate);
    put_u32(&mut h, fmt.bytes_per_second() as u32);
    put_u16(&mut h, fmt.frame_bytes() as u16);
    put_u16(&mut h, bits);
    // bext, 602 bytes (EBU Tech 3285 v1, no coding history).
    h.extend_from_slice(b"bext");
    put_u32(&mut h, 602);
    put_fixed(&mut h, &bext.description, 256);
    put_fixed(&mut h, "Norse Voice", 32);
    put_fixed(&mut h, "", 32);
    put_fixed(&mut h, &bext.start.date(), 10);
    put_fixed(&mut h, &bext.start.time(), 8);
    put_u32(&mut h, bext.time_reference as u32);
    put_u32(&mut h, (bext.time_reference >> 32) as u32);
    put_u16(&mut h, 1);
    h.extend_from_slice(&[0u8; 64]);
    h.extend_from_slice(&[0u8; 10]);
    h.extend_from_slice(&[0u8; 180]);
    h.extend_from_slice(b"data");
    put_u32(&mut h, if rf64 { u32::MAX } else { data_bytes as u32 });
    debug_assert_eq!(h.len() as u64, HEADER_LEN);
    h
}

/// `cue ` and `LIST adtl` chunks for the markers. Empty when there are none.
pub(crate) fn build_tail(markers: &[Marker]) -> Vec<u8> {
    if markers.is_empty() {
        return Vec::new();
    }
    let mut t = Vec::new();
    t.extend_from_slice(b"cue ");
    put_u32(&mut t, 4 + 24 * markers.len() as u32);
    put_u32(&mut t, markers.len() as u32);
    for (i, m) in markers.iter().enumerate() {
        put_u32(&mut t, i as u32 + 1);
        put_u32(&mut t, i as u32);
        t.extend_from_slice(b"data");
        put_u32(&mut t, 0);
        put_u32(&mut t, 0);
        put_u32(&mut t, m.frame.min(u64::from(u32::MAX)) as u32);
    }
    let mut labels = Vec::new();
    for (i, m) in markers.iter().enumerate() {
        let mut text: Vec<u8> = m.label.bytes().filter(|b| *b != 0).collect();
        text.push(0);
        labels.extend_from_slice(b"labl");
        put_u32(&mut labels, 4 + text.len() as u32);
        put_u32(&mut labels, i as u32 + 1);
        labels.extend_from_slice(&text);
        if text.len() & 1 == 1 {
            labels.push(0);
        }
    }
    t.extend_from_slice(b"LIST");
    put_u32(&mut t, 4 + labels.len() as u32);
    t.extend_from_slice(b"adtl");
    t.extend_from_slice(&labels);
    t
}

/// Cuts the file to `frames` whole frames, appends pad byte and marker chunks, and writes the
/// final header. Shared by [`WavWriter::finish`] and recovery.
pub(crate) fn finalize(
    file: &File,
    fmt: &Format,
    bext: &BextInfo,
    frames: u64,
    markers: &[Marker],
    rf64_limit: u64,
) -> io::Result<()> {
    let data_bytes = frames * fmt.frame_bytes();
    let tail = build_tail(markers);
    let mut end = Vec::with_capacity(tail.len() + 1);
    if data_bytes & 1 == 1 {
        end.push(0);
    }
    end.extend_from_slice(&tail);
    file.set_len(HEADER_LEN + data_bytes)?;
    file.write_all_at(&end, HEADER_LEN + data_bytes)?;
    let header = build_header(
        fmt,
        bext,
        data_bytes,
        tail.len() as u64,
        data_bytes > rf64_limit,
    );
    file.write_all_at(&header, 0)?;
    file.sync_data()
}

/// One WAV/BWF file written as a stream.
///
/// Dropping a writer without [`WavWriter::finish`] leaves a file that recovery can repair;
/// bytes still in the internal buffer are lost, as in a crash.
pub struct WavWriter {
    file: File,
    fmt: Format,
    bext: BextInfo,
    rf64_limit: u64,
    pending: Vec<u8>,
    /// Audio bytes on disk.
    on_disk: u64,
    rf64: bool,
}

impl WavWriter {
    /// Creates the file (it must not exist) and writes a header with length 0.
    pub fn create(path: &Path, fmt: Format, bext: BextInfo, rf64_limit: u64) -> Result<Self> {
        fmt.validate()?;
        let file = OpenOptions::new().write(true).create_new(true).open(path)?;
        let header = build_header(&fmt, &bext, 0, 0, false);
        file.write_all_at(&header, 0)?;
        // Move the cursor past the header; later audio is appended with `write_all`.
        let mut w = WavWriter {
            file,
            fmt,
            bext,
            rf64_limit,
            pending: Vec::with_capacity(SPILL_BYTES * 2),
            on_disk: 0,
            rf64: false,
        };
        io::Seek::seek(&mut w.file, io::SeekFrom::Start(HEADER_LEN))?;
        Ok(w)
    }

    /// Opens a finished file again for appending after `frames` frames. Marker chunks and the
    /// pad byte after the audio are cut off; they come back with [`WavWriter::finish`].
    pub(crate) fn reopen(
        path: &Path,
        fmt: Format,
        bext: BextInfo,
        rf64_limit: u64,
        frames: u64,
    ) -> Result<Self> {
        fmt.validate()?;
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let keep = frames * fmt.frame_bytes();
        if file.metadata()?.len() < HEADER_LEN + keep {
            return Err(Error::Invalid(format!(
                "{} is shorter than the journal says",
                path.display()
            )));
        }
        file.set_len(HEADER_LEN + keep)?;
        let mut w = WavWriter {
            file,
            fmt,
            bext,
            rf64_limit,
            pending: Vec::with_capacity(SPILL_BYTES * 2),
            on_disk: keep,
            rf64: keep > rf64_limit,
        };
        io::Seek::seek(&mut w.file, io::SeekFrom::Start(HEADER_LEN + keep))?;
        // The header must not claim the tail chunks that were just cut off.
        w.flush()?;
        Ok(w)
    }

    pub fn format(&self) -> Format {
        self.fmt
    }

    /// Frames written so far, including buffered ones.
    pub fn frames(&self) -> u64 {
        (self.on_disk + self.pending.len() as u64) / self.fmt.frame_bytes()
    }

    /// Frames on disk with an up-to-date header after the last [`WavWriter::flush`].
    pub fn frames_on_disk(&self) -> u64 {
        self.on_disk / self.fmt.frame_bytes()
    }

    /// True once the file has switched to RF64.
    pub fn is_rf64(&self) -> bool {
        self.rf64
    }

    /// Appends interleaved samples (`-1.0..=1.0`). The length must be a multiple of the channel
    /// count. Non-finite values are written as silence.
    pub fn write_f32(&mut self, samples: &[f32]) -> Result<()> {
        if !samples.len().is_multiple_of(usize::from(self.fmt.channels)) {
            return Err(Error::Invalid(
                "sample count is not a whole number of frames".into(),
            ));
        }
        match self.fmt.sample_format {
            SampleFormat::Pcm24 => {
                for &s in samples {
                    let s = if s.is_finite() {
                        s.clamp(-1.0, 1.0)
                    } else {
                        0.0
                    };
                    let v = (s * 8_388_607.0).round() as i32;
                    self.pending.extend_from_slice(&v.to_le_bytes()[..3]);
                }
            }
            SampleFormat::Float32 => {
                for &s in samples {
                    let s = if s.is_finite() { s } else { 0.0 };
                    self.pending.extend_from_slice(&s.to_le_bytes());
                }
            }
        }
        self.after_write()
    }

    /// Appends `frames` frames of digital silence (a missing transmitter, a dropout).
    pub fn write_silence(&mut self, mut frames: u64) -> Result<()> {
        let chunk = (SPILL_BYTES as u64 / self.fmt.frame_bytes()).max(1);
        while frames > 0 {
            let n = frames.min(chunk);
            let new_len = self.pending.len() + (n * self.fmt.frame_bytes()) as usize;
            self.pending.resize(new_len, 0);
            frames -= n;
            self.after_write()?;
        }
        Ok(())
    }

    fn after_write(&mut self) -> Result<()> {
        if self.pending.len() >= SPILL_BYTES {
            self.spill()?;
        }
        if !self.rf64 && self.on_disk + self.pending.len() as u64 > self.rf64_limit {
            // Switch now so the file is already RF64 if we die right after.
            self.flush()?;
        }
        Ok(())
    }

    fn spill(&mut self) -> io::Result<()> {
        self.file.write_all(&self.pending)?;
        self.on_disk += self.pending.len() as u64;
        self.pending.clear();
        Ok(())
    }

    /// Writes buffered audio and rewrites the header lengths (RF64 when past the limit).
    pub fn flush(&mut self) -> Result<()> {
        self.spill()?;
        self.rf64 = self.on_disk > self.rf64_limit;
        let header = build_header(&self.fmt, &self.bext, self.on_disk, 0, self.rf64);
        self.file.write_all_at(&header, 0)?;
        Ok(())
    }

    /// [`WavWriter::flush`] plus `fdatasync`. Returns the frames now safe on disk.
    pub fn sync(&mut self) -> Result<u64> {
        self.flush()?;
        self.file.sync_data()?;
        Ok(self.frames_on_disk())
    }

    /// Ends the file: pad byte, marker chunks, final header, `fdatasync`. Returns the frames.
    pub fn finish(mut self, markers: &[Marker]) -> Result<u64> {
        self.spill()?;
        let frames = self.on_disk / self.fmt.frame_bytes();
        self.finish_to(frames, markers)?;
        Ok(frames)
    }

    /// Like [`WavWriter::finish`] but cuts the file to `frames` frames first.
    pub(crate) fn finish_to(mut self, frames: u64, markers: &[Marker]) -> Result<()> {
        self.spill()?;
        let frames = frames.min(self.on_disk / self.fmt.frame_bytes());
        finalize(
            &self.file,
            &self.fmt,
            &self.bext,
            frames,
            markers,
            self.rf64_limit,
        )?;
        Ok(())
    }
}
