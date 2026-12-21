//! Interleaved `f32` audio buffers, validation, and lightweight WAV I/O.

use crate::error::{CleanError, Result};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

/// Interleaved 32-bit float audio held in memory.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioBuf {
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Number of channels (`>= 1`).
    pub channels: u16,
    /// Interleaved samples, nominally in `-1.0..=1.0`.
    pub samples: Vec<f32>,
}

/// Validates sample rate, channel count, length alignment, and finiteness.
pub(crate) fn validate_interleaved(
    samples: &[f32],
    channels: u16,
    sample_rate: u32,
) -> Result<usize> {
    if sample_rate == 0 || channels == 0 {
        return Err(CleanError::InvalidInput(
            "sample_rate and channels must be non-zero".into(),
        ));
    }
    let ch = channels as usize;
    if !samples.len().is_multiple_of(ch) {
        return Err(CleanError::InvalidInput(
            "sample count is not a multiple of channel count".into(),
        ));
    }
    if !samples.iter().all(|s| s.is_finite()) {
        return Err(CleanError::InvalidInput(
            "audio contains NaN or infinite samples".into(),
        ));
    }
    Ok(samples.len() / ch)
}

/// Validates a set of equal-length mono tracks.
pub(crate) fn validate_tracks(tracks: &[&[f32]], sample_rate: u32) -> Result<usize> {
    if sample_rate == 0 {
        return Err(CleanError::InvalidInput(
            "sample_rate must be non-zero".into(),
        ));
    }
    if tracks.is_empty() {
        return Err(CleanError::InvalidInput(
            "at least one track is required".into(),
        ));
    }
    let frames = tracks[0].len();
    for (idx, t) in tracks.iter().enumerate() {
        if t.len() != frames {
            return Err(CleanError::InvalidInput(format!(
                "track {idx} length ({}) does not match track 0 ({frames})",
                t.len()
            )));
        }
        if !t.iter().all(|s| s.is_finite()) {
            return Err(CleanError::InvalidInput(format!(
                "track {idx} contains NaN or infinite samples"
            )));
        }
    }
    Ok(frames)
}

impl AudioBuf {
    /// Wraps interleaved samples after validating layout and finiteness.
    pub fn new(sample_rate: u32, channels: u16, samples: Vec<f32>) -> Result<Self> {
        validate_interleaved(&samples, channels, sample_rate)?;
        Ok(Self {
            sample_rate,
            channels,
            samples,
        })
    }

    /// Creates a mono buffer.
    pub fn mono(sample_rate: u32, samples: Vec<f32>) -> Result<Self> {
        Self::new(sample_rate, 1, samples)
    }

    /// Number of frames (samples per channel).
    pub fn frames(&self) -> usize {
        self.samples.len() / self.channels as usize
    }

    /// Duration in seconds.
    pub fn duration_s(&self) -> f64 {
        self.frames() as f64 / f64::from(self.sample_rate)
    }

    /// Overall RMS level in dBFS, floored at [`nv_dsp::SILENCE_DB`].
    pub fn rms_db(&self) -> f32 {
        slice_rms_db(&self.samples)
    }

    /// Sample peak level in dBFS, floored at [`nv_dsp::SILENCE_DB`].
    pub fn peak_db(&self) -> f32 {
        slice_peak_db(&self.samples)
    }

    /// Reads a WAV file (RIFF or RF64; PCM 8/16/24/32-bit or IEEE float 32/64-bit).
    pub fn read_wav(path: &Path) -> Result<Self> {
        let mut r = BufReader::new(File::open(path)?);
        read_wav(&mut r)
    }

    /// Writes a 32-bit IEEE float RIFF/WAVE file atomically via a temporary sibling file.
    pub fn write_wav_f32(&self, path: &Path) -> Result<()> {
        validate_interleaved(&self.samples, self.channels, self.sample_rate)?;
        let data_bytes = self
            .samples
            .len()
            .checked_mul(4)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| CleanError::InvalidInput("audio too large for RIFF WAV".into()))?;
        let riff_size = data_bytes
            .checked_add(36)
            .ok_or_else(|| CleanError::InvalidInput("audio too large for RIFF WAV".into()))?;

        let tmp = tmp_path(path);
        let result = (|| -> Result<()> {
            let file = File::create(&tmp)?;
            let mut w = BufWriter::new(file);
            w.write_all(b"RIFF")?;
            w.write_all(&riff_size.to_le_bytes())?;
            w.write_all(b"WAVE")?;
            // fmt chunk (16 bytes, tag 3 = IEEE float)
            w.write_all(b"fmt ")?;
            w.write_all(&16u32.to_le_bytes())?;
            w.write_all(&3u16.to_le_bytes())?;
            w.write_all(&self.channels.to_le_bytes())?;
            w.write_all(&self.sample_rate.to_le_bytes())?;
            let byte_rate = self.sample_rate * u32::from(self.channels) * 4;
            let block_align = self.channels * 4;
            w.write_all(&byte_rate.to_le_bytes())?;
            w.write_all(&block_align.to_le_bytes())?;
            w.write_all(&32u16.to_le_bytes())?;
            // data chunk
            w.write_all(b"data")?;
            w.write_all(&data_bytes.to_le_bytes())?;
            for &s in &self.samples {
                w.write_all(&s.to_le_bytes())?;
            }
            w.flush()?;
            let file = w.into_inner().map_err(|e| e.into_error())?;
            file.sync_data()?;
            Ok(())
        })();
        if let Err(err) = result {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}

fn tmp_path(path: &Path) -> std::path::PathBuf {
    let mut os = path.as_os_str().to_owned();
    os.push(".tmp");
    std::path::PathBuf::from(os)
}

pub(crate) fn slice_rms_db(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return nv_dsp::SILENCE_DB;
    }
    let sum_sq: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    let rms = (sum_sq / samples.len() as f64).sqrt() as f32;
    nv_dsp::lin_to_db(rms)
}

pub(crate) fn slice_peak_db(samples: &[f32]) -> f32 {
    let peak = samples.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
    nv_dsp::lin_to_db(peak)
}

fn rd<R: Read>(r: &mut R, n: usize) -> Result<Vec<u8>> {
    let mut v = vec![0u8; n];
    r.read_exact(&mut v)?;
    Ok(v)
}

fn u16le(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}

fn u32le(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

fn u64le(b: &[u8]) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[..8]);
    u64::from_le_bytes(a)
}

fn read_wav<R: Read + Seek>(r: &mut R) -> Result<AudioBuf> {
    let bad = |m: &str| CleanError::InvalidInput(format!("WAV: {m}"));
    let head = rd(r, 12)?;
    let rf64 = match &head[0..4] {
        b"RIFF" => false,
        b"RF64" => true,
        _ => return Err(bad("not a RIFF/RF64 file")),
    };
    if &head[8..12] != b"WAVE" {
        return Err(bad("not a WAVE file"));
    }
    let mut ds64_data: Option<u64> = None;
    let mut fmt: Option<(u16, u16, u32, u16)> = None;
    loop {
        let mut h = [0u8; 8];
        if r.read_exact(&mut h).is_err() {
            return Err(bad("no data chunk"));
        }
        let id = [h[0], h[1], h[2], h[3]];
        let mut size = u64::from(u32le(&h[4..8]));
        match &id {
            b"ds64" if rf64 => {
                let b = rd(r, size as usize)?;
                if b.len() >= 16 {
                    ds64_data = Some(u64le(&b[8..16]));
                }
                if size % 2 == 1 {
                    r.seek(SeekFrom::Current(1))?;
                }
            }
            b"fmt " => {
                let b = rd(r, size as usize)?;
                if b.len() < 16 {
                    return Err(bad("short fmt chunk"));
                }
                let mut tag = u16le(&b[0..2]);
                if tag == 0xFFFE && b.len() >= 26 {
                    tag = u16le(&b[24..26]);
                }
                fmt = Some((tag, u16le(&b[2..4]), u32le(&b[4..8]), u16le(&b[14..16])));
                if size % 2 == 1 {
                    r.seek(SeekFrom::Current(1))?;
                }
            }
            b"data" => {
                let (tag, ch, rate, bits) = fmt.ok_or_else(|| bad("data before fmt"))?;
                if size == 0xFFFF_FFFF
                    && let Some(d) = ds64_data
                {
                    size = d;
                }
                let pos = r.stream_position()?;
                let end = r.seek(SeekFrom::End(0))?;
                r.seek(SeekFrom::Start(pos))?;
                let avail = end.saturating_sub(pos);
                if size == 0 || size > avail {
                    size = avail;
                }
                let bytes = rd(r, size as usize)?;
                return decode_pcm(tag, ch, rate, bits, &bytes);
            }
            _ => {
                let skip = size + (size % 2);
                r.seek(SeekFrom::Current(skip as i64))?;
            }
        }
    }
}

#[allow(clippy::chunks_exact_to_as_chunks)]
fn decode_pcm(tag: u16, ch: u16, rate: u32, bits: u16, b: &[u8]) -> Result<AudioBuf> {
    let bps = (bits / 8) as usize;
    let mut out = Vec::with_capacity(b.len() / bps.max(1));
    match (tag, bits) {
        (1, 8) => out.extend(b.iter().map(|&x| (f32::from(x) - 128.0) / 128.0)),
        (1, 16) => out.extend(
            b.chunks_exact(2)
                .map(|c| f32::from(i16::from_le_bytes([c[0], c[1]])) / 32768.0),
        ),
        (1, 24) => out.extend(b.chunks_exact(3).map(|c| {
            let v = i32::from_le_bytes([0, c[0], c[1], c[2]]) >> 8;
            v as f32 / 8_388_608.0
        })),
        (1, 32) => out.extend(
            b.chunks_exact(4)
                .map(|c| i32::from_le_bytes([c[0], c[1], c[2], c[3]]) as f32 / 2_147_483_648.0),
        ),
        (3, 32) => out.extend(
            b.chunks_exact(4)
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])),
        ),
        (3, 64) => {
            out.extend(b.chunks_exact(8).map(|c| {
                f64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]) as f32
            }))
        }
        _ => {
            return Err(CleanError::InvalidInput(format!(
                "WAV: unsupported format tag {tag} with {bits} bits"
            )));
        }
    }
    let whole = out.len() - out.len() % ch.max(1) as usize;
    out.truncate(whole);
    AudioBuf::new(rate, ch, out)
}
