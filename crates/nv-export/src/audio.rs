//! Audio buffers, WAV reading, channel mixing and resampling.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use crate::error::ExportError;

/// Interleaved 32-bit float audio held in memory.
#[derive(Debug, Clone, PartialEq)]
pub struct Audio {
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Number of channels (1 or more).
    pub channels: u16,
    /// Interleaved samples, nominally in -1.0..=1.0.
    pub samples: Vec<f32>,
}

impl Audio {
    /// Wrap interleaved samples. Fails if the layout is not usable.
    pub fn new(sample_rate: u32, channels: u16, samples: Vec<f32>) -> Result<Self, ExportError> {
        if sample_rate == 0 || channels == 0 {
            return Err(ExportError::InvalidInput(
                "sample rate and channel count must be non-zero".into(),
            ));
        }
        if !samples.len().is_multiple_of(channels as usize) {
            return Err(ExportError::InvalidInput(
                "sample count is not a multiple of the channel count".into(),
            ));
        }
        Ok(Self {
            sample_rate,
            channels,
            samples,
        })
    }

    /// Number of frames (samples per channel).
    pub fn frames(&self) -> usize {
        self.samples.len() / self.channels as usize
    }

    /// Duration in seconds.
    pub fn seconds(&self) -> f64 {
        self.frames() as f64 / self.sample_rate as f64
    }

    /// Read a WAV file (PCM 8/16/24/32-bit or 32/64-bit float; RIFF or RF64;
    /// plain or extensible `fmt `). Extra chunks such as `bext` are skipped.
    pub fn read_wav(path: &Path) -> Result<Self, ExportError> {
        let mut f = BufReader::new(File::open(path)?);
        read_wav(&mut f)
    }

    /// Mix down or up to `channels` channels. Mono is the average of all
    /// channels; stereo from mono duplicates. Other conversions fail.
    pub fn with_channels(&self, channels: u16) -> Result<Audio, ExportError> {
        if channels == self.channels {
            return Ok(self.clone());
        }
        let n = self.channels as usize;
        let frames = self.frames();
        let out = match (n, channels) {
            (_, 1) => {
                let mut v = Vec::with_capacity(frames);
                for fr in self.samples.chunks_exact(n) {
                    v.push(fr.iter().sum::<f32>() / n as f32);
                }
                v
            }
            (1, 2) => {
                let mut v = Vec::with_capacity(frames * 2);
                for &s in &self.samples {
                    v.push(s);
                    v.push(s);
                }
                v
            }
            (1, k) if k > 2 => {
                let k = k as usize;
                let mut v = Vec::with_capacity(frames * k);
                for &s in &self.samples {
                    for _ in 0..k {
                        v.push(s);
                    }
                }
                v
            }
            (n, 2) if n > 2 => {
                // Odd channels left, even channels right.
                let mut v = Vec::with_capacity(frames * 2);
                for fr in self.samples.chunks_exact(n) {
                    let (mut l, mut r, mut nl, mut nr) = (0.0, 0.0, 0.0f32, 0.0f32);
                    for (i, s) in fr.iter().enumerate() {
                        if i % 2 == 0 {
                            l += s;
                            nl += 1.0;
                        } else {
                            r += s;
                            nr += 1.0;
                        }
                    }
                    v.push(l / nl);
                    v.push(r / nr);
                }
                v
            }
            _ => {
                return Err(ExportError::InvalidInput(format!(
                    "cannot convert {} channels to {}",
                    self.channels, channels
                )));
            }
        };
        Audio::new(self.sample_rate, channels, out)
    }

    /// Resample to `rate` with a windowed-sinc (Kaiser) interpolator.
    /// `check` is called regularly and may abort with an error.
    pub fn resampled(
        &self,
        rate: u32,
        check: &mut dyn FnMut(f32) -> Result<(), ExportError>,
    ) -> Result<Audio, ExportError> {
        if rate == self.sample_rate {
            return Ok(self.clone());
        }
        resample(self, rate, check)
    }
}

/// Streaming, seekable reader for WAV and RF64 audio files.
pub struct WavReader {
    file: BufReader<File>,
    tag: u16,
    channels: u16,
    sample_rate: u32,
    bits: u16,
    data_offset: u64,
    frames: u64,
}

impl WavReader {
    /// Open a WAV or RF64 file and parse its header (`fmt `, `ds64`, `data` offset).
    pub fn open(path: &Path) -> Result<Self, ExportError> {
        let mut file = BufReader::new(File::open(path)?);
        let hdr = parse_wav_header(&mut file)?;
        let frame_bytes = u64::from(hdr.channels) * u64::from(hdr.bits / 8);
        if frame_bytes == 0 {
            return Err(ExportError::InvalidInput(
                "WAV: zero bytes per frame".into(),
            ));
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
        })
    }

    /// Sample rate in Hz.
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Number of channels.
    pub fn channels(&self) -> u16 {
        self.channels
    }

    /// Total whole frames available in the `data` chunk.
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// Read `frames` frames starting at frame `from`, invoking `check` between chunks.
    pub fn read_frames(
        &mut self,
        from: u64,
        frames: u64,
        check: &mut dyn FnMut(f32) -> Result<(), ExportError>,
    ) -> Result<Audio, ExportError> {
        if from.saturating_add(frames) > self.frames {
            return Err(ExportError::InvalidInput(format!(
                "WAV read [{from}..{}) exceeds available {} frames",
                from.saturating_add(frames),
                self.frames
            )));
        }
        if frames == 0 {
            return Audio::new(self.sample_rate, self.channels, Vec::new());
        }
        let frame_bytes = u64::from(self.channels) * u64::from(self.bits / 8);
        let total_frames = usize::try_from(frames)
            .map_err(|_| ExportError::InvalidInput("WAV span too large for memory".into()))?;
        let mut out = Vec::with_capacity(
            total_frames
                .checked_mul(self.channels as usize)
                .ok_or_else(|| ExportError::InvalidInput("WAV span too large for memory".into()))?,
        );
        self.file
            .seek(SeekFrom::Start(self.data_offset + from * frame_bytes))?;

        const CHUNK_FRAMES: u64 = 16_384;
        let mut buf = Vec::new();
        let mut done = 0u64;
        while done < frames {
            check(done as f32 / frames as f32)?;
            let take = CHUNK_FRAMES.min(frames - done);
            let need = (take * frame_bytes) as usize;
            buf.resize(need, 0);
            self.file.read_exact(&mut buf)?;
            decode_pcm_into(self.tag, self.bits, &buf, &mut out)?;
            done += take;
        }
        Audio::new(self.sample_rate, self.channels, out)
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

fn rd<R: Read>(r: &mut R, n: usize) -> Result<Vec<u8>, ExportError> {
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

fn parse_wav_header<R: Read + Seek>(r: &mut R) -> Result<WavHeader, ExportError> {
    let bad = |m: &str| ExportError::InvalidInput(format!("WAV: {m}"));
    let head = rd(r, 12)?;
    let rf64 = match &head[0..4] {
        b"RIFF" => false,
        b"RF64" => true,
        _ => return Err(bad("not a RIFF file")),
    };
    if &head[8..12] != b"WAVE" {
        return Err(bad("not a WAVE file"));
    }
    let mut ds64_data: Option<u64> = None;
    // (format tag, channels, rate, bits)
    let mut fmt: Option<(u16, u16, u32, u16)> = None;
    loop {
        let mut h = [0u8; 8];
        if r.read_exact(&mut h).is_err() {
            return Err(bad("no data chunk"));
        }
        let id = [h[0], h[1], h[2], h[3]];
        let mut size = u32le(&h[4..8]) as u64;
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
                if ch == 0 || rate == 0 {
                    return Err(bad("zero sample rate or channel count"));
                }
                if !matches!((tag, bits), (1, 8 | 16 | 24 | 32) | (3, 32 | 64)) {
                    return Err(ExportError::InvalidInput(format!(
                        "WAV: unsupported format tag {tag} with {bits} bits"
                    )));
                }
                if size == 0xFFFF_FFFF
                    && let Some(d) = ds64_data
                {
                    size = d;
                }
                // Truncated or open-ended files: read to the end.
                let pos = r.stream_position()?;
                let end = r.seek(SeekFrom::End(0))?;
                r.seek(SeekFrom::Start(pos))?;
                let avail = end.saturating_sub(pos);
                if size == 0 || size > avail {
                    size = avail;
                }
                return Ok(WavHeader {
                    tag,
                    channels: ch,
                    sample_rate: rate,
                    bits,
                    data_offset: pos,
                    data_bytes: size,
                });
            }
            _ => {
                let skip = size + (size % 2);
                r.seek(SeekFrom::Current(skip as i64))?;
            }
        }
    }
}

fn read_wav<R: Read + Seek>(r: &mut R) -> Result<Audio, ExportError> {
    let hdr = parse_wav_header(r)?;
    let bytes = rd(r, hdr.data_bytes as usize)?;
    decode_pcm(hdr.tag, hdr.channels, hdr.sample_rate, hdr.bits, &bytes)
}

#[allow(clippy::chunks_exact_to_as_chunks)]
fn decode_pcm_into(tag: u16, bits: u16, b: &[u8], out: &mut Vec<f32>) -> Result<(), ExportError> {
    match (tag, bits) {
        (1, 8) => out.extend(b.iter().map(|&x| (x as f32 - 128.0) / 128.0)),
        (1, 16) => out.extend(
            b.chunks_exact(2)
                .map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0),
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
            return Err(ExportError::InvalidInput(format!(
                "WAV: unsupported format tag {tag} with {bits} bits"
            )));
        }
    }
    Ok(())
}

fn decode_pcm(tag: u16, ch: u16, rate: u32, bits: u16, b: &[u8]) -> Result<Audio, ExportError> {
    let bps = (bits / 8) as usize;
    let mut out = Vec::with_capacity(b.len() / bps.max(1));
    decode_pcm_into(tag, bits, b, &mut out)?;
    let whole = out.len() - out.len() % ch.max(1) as usize;
    out.truncate(whole);
    Audio::new(rate, ch, out)
}

/// Windowed-sinc resampler with a precomputed polyphase table (the table has
/// one row per distinct fractional position, `out/gcd` rows). The cutoff sits
/// just below the lower of the two Nyquist frequencies.
fn resample(
    a: &Audio,
    rate: u32,
    check: &mut dyn FnMut(f32) -> Result<(), ExportError>,
) -> Result<Audio, ExportError> {
    const HALF: f64 = 32.0; // zero crossings on each side at the lower rate
    const BETA: f64 = 9.0;
    let ch = a.channels as usize;
    let in_frames = a.frames();
    let g = gcd(a.sample_rate as u64, rate as u64);
    let in_g = a.sample_rate as u64 / g;
    let out_g = rate as u64 / g;
    let ratio = rate as f64 / a.sample_rate as f64;
    let out_frames = (in_frames as u64 * out_g / in_g) as usize;
    let scale = ratio.min(1.0);
    let fc = 0.5 * scale * 0.97;
    let half_in = (HALF / scale).ceil() as i64;
    let taps = (2 * half_in) as usize;

    let i0 = bessel_i0(BETA);
    let mut table = vec![0f32; out_g as usize * taps];
    for ph in 0..out_g as usize {
        let frac = ph as f64 / out_g as f64;
        let row = &mut table[ph * taps..(ph + 1) * taps];
        let mut sum = 0.0;
        let mut tmp = vec![0f64; taps];
        for (j, t) in tmp.iter_mut().enumerate() {
            // Tap j sits at input index centre - half_in + 1 + j.
            let d = (1 - half_in + j as i64) as f64 - frac;
            let x = d / half_in as f64;
            let w = if x.abs() >= 1.0 {
                0.0
            } else {
                bessel_i0(BETA * (1.0 - x * x).sqrt()) / i0
            };
            let s = if d == 0.0 {
                2.0 * fc
            } else {
                (2.0 * std::f64::consts::PI * fc * d).sin() / (std::f64::consts::PI * d)
            };
            *t = s * w;
            sum += *t;
        }
        for (r, t) in row.iter_mut().zip(&tmp) {
            *r = (t / sum) as f32;
        }
    }

    let mut out = vec![0f32; out_frames * ch];
    for o in 0..out_frames {
        if o % 16384 == 0 {
            check(o as f32 / out_frames.max(1) as f32)?;
        }
        let num = o as u64 * in_g;
        let centre = (num / out_g) as i64;
        let ph = (num % out_g) as usize;
        let row = &table[ph * taps..(ph + 1) * taps];
        let first = centre - half_in + 1;
        for c in 0..ch {
            let mut acc = 0.0f32;
            for (j, wt) in row.iter().enumerate() {
                let k = first + j as i64;
                if k >= 0 && (k as usize) < in_frames {
                    acc += a.samples[k as usize * ch + c] * wt;
                }
            }
            out[o * ch + c] = acc;
        }
    }
    Audio::new(rate, a.channels, out)
}

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 { a } else { gcd(b, a % b) }
}

fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let q = x * x / 4.0;
    for k in 1..60 {
        term *= q / (k as f64 * k as f64);
        sum += term;
        if term < 1e-14 * sum {
            break;
        }
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mono_mix_averages() {
        let a = Audio::new(48000, 2, vec![1.0, 0.0, 0.5, 0.5]).unwrap();
        let m = a.with_channels(1).unwrap();
        assert_eq!(m.samples, vec![0.5, 0.5]);
    }

    #[test]
    fn resample_keeps_duration_and_tone() {
        let n = 44100;
        let s: Vec<f32> = (0..n)
            .map(|i| (2.0 * std::f64::consts::PI * 1000.0 * i as f64 / 44100.0).sin() as f32 * 0.5)
            .collect();
        let a = Audio::new(44100, 1, s).unwrap();
        let r = a.resampled(48000, &mut |_| Ok(())).unwrap();
        assert_eq!(r.frames(), 48000);
        let rms = (r.samples[2000..46000]
            .iter()
            .map(|x| (*x as f64).powi(2))
            .sum::<f64>()
            / 44000.0)
            .sqrt();
        assert!((rms - 0.5 / 2f64.sqrt()).abs() < 0.005, "rms {rms}");
    }
}
