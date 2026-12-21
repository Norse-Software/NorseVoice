//! Reads a take's WAV file in blocks and turns it into 16 kHz mono for the recogniser.
//!
//! RIFF and RF64 (the recorder switches to RF64 past 4 GB), PCM 16/24/32-bit and IEEE float
//! 32/64-bit, `WAVE_FORMAT_EXTENSIBLE`. Several channels are averaged to mono. The whole take is
//! never held at 48 kHz: one hour of 16 kHz mono is about 230 MB.

use crate::error::{Result, SpeechError};
use crate::resample::Resampler;
use crate::transcriber::CancelToken;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

/// The rate whisper.cpp wants.
pub const WHISPER_RATE: u32 = 16_000;

/// Frames read per block.
const BLOCK_FRAMES: usize = 1 << 15;

/// The layout of a WAV file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WavInfo {
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Channels per frame.
    pub channels: u16,
    /// Frames in the data chunk (what is really in the file when the header is stale).
    pub frames: u64,
    /// 1 = integer PCM, 3 = IEEE float.
    pub format_tag: u16,
    /// Bits per sample.
    pub bits: u16,
}

impl WavInfo {
    /// Length in seconds.
    pub fn duration_s(&self) -> f64 {
        self.frames as f64 / f64::from(self.sample_rate.max(1))
    }

    fn bytes_per_frame(&self) -> usize {
        usize::from(self.bits / 8) * usize::from(self.channels)
    }
}

fn bad(m: &str) -> SpeechError {
    SpeechError::InvalidInput(format!("WAV: {m}"))
}

fn u16le(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}

fn u32le(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

/// Parses the header and leaves `r` at the start of the audio data.
fn open_data<R: Read + Seek>(r: &mut R) -> Result<WavInfo> {
    let mut head = [0u8; 12];
    r.read_exact(&mut head).map_err(|_| bad("too short"))?;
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
        r.read_exact(&mut h).map_err(|_| bad("no data chunk"))?;
        let mut size = u64::from(u32le(&h[4..8]));
        match &h[0..4] {
            b"ds64" if rf64 => {
                if size > 4096 {
                    return Err(bad("ds64 chunk too large"));
                }
                let mut b = vec![0u8; size as usize];
                r.read_exact(&mut b)?;
                if b.len() >= 16 {
                    let mut a = [0u8; 8];
                    a.copy_from_slice(&b[8..16]);
                    ds64_data = Some(u64::from_le_bytes(a));
                }
                if size % 2 == 1 {
                    r.seek(SeekFrom::Current(1))?;
                }
            }
            b"fmt " => {
                if size > 4096 {
                    return Err(bad("fmt chunk too large"));
                }
                let mut b = vec![0u8; size as usize];
                r.read_exact(&mut b)?;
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
                let (tag, channels, rate, bits) = fmt.ok_or_else(|| bad("data before fmt"))?;
                let supported =
                    matches!((tag, bits), (1, 16) | (1, 24) | (1, 32) | (3, 32) | (3, 64));
                if !supported {
                    return Err(bad(&format!("unsupported format {tag} with {bits} bits")));
                }
                if channels == 0 || rate == 0 {
                    return Err(bad("no channels or no sample rate"));
                }
                if size == 0xFFFF_FFFF
                    && let Some(d) = ds64_data
                {
                    size = d;
                }
                // A recorder that crashed may have left a stale size: trust the file length.
                let pos = r.stream_position()?;
                let end = r.seek(SeekFrom::End(0))?;
                r.seek(SeekFrom::Start(pos))?;
                let avail = end.saturating_sub(pos);
                if size == 0 || size > avail {
                    size = avail;
                }
                let mut info = WavInfo {
                    sample_rate: rate,
                    channels,
                    frames: 0,
                    format_tag: tag,
                    bits,
                };
                info.frames = size / info.bytes_per_frame() as u64;
                return Ok(info);
            }
            _ => {
                let skip = size + (size % 2);
                r.seek(SeekFrom::Current(skip as i64))?;
            }
        }
    }
}

/// Reads only the header of a WAV file.
pub fn wav_info(path: &Path) -> Result<WavInfo> {
    let mut r = BufReader::new(File::open(path)?);
    open_data(&mut r)
}

fn decode_mono(info: &WavInfo, bytes: &[u8], out: &mut Vec<f32>) {
    let ch = usize::from(info.channels);
    let bps = usize::from(info.bits / 8);
    let scale = 1.0 / ch as f32;
    for frame in bytes.chunks_exact(bps * ch) {
        let mut acc = 0.0f32;
        for c in frame.chunks_exact(bps) {
            acc += match (info.format_tag, info.bits) {
                (1, 16) => f32::from(i16::from_le_bytes([c[0], c[1]])) / 32_768.0,
                (1, 24) => (i32::from_le_bytes([0, c[0], c[1], c[2]]) >> 8) as f32 / 8_388_608.0,
                (1, 32) => i32::from_le_bytes([c[0], c[1], c[2], c[3]]) as f32 / 2_147_483_648.0,
                (3, 32) => f32::from_le_bytes([c[0], c[1], c[2], c[3]]),
                (3, 64) => {
                    f64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]) as f32
                }
                _ => 0.0,
            };
        }
        let v = acc * scale;
        out.push(if v.is_finite() { v } else { 0.0 });
    }
}

/// Reads `path` as 16 kHz mono. `progress` gets the fraction read (0..=1); `cancel` is checked
/// between blocks.
pub fn read_mono_16k(
    path: &Path,
    progress: &mut dyn FnMut(f64),
    cancel: &CancelToken,
) -> Result<(Vec<f32>, WavInfo)> {
    let mut r = BufReader::with_capacity(1 << 20, File::open(path)?);
    let info = open_data(&mut r)?;
    let mut rs = Resampler::new(info.sample_rate, WHISPER_RATE);
    let mut out = Vec::with_capacity(rs.output_len(info.frames) as usize);
    let bpf = info.bytes_per_frame();
    let mut bytes = vec![0u8; BLOCK_FRAMES * bpf];
    let mut mono = Vec::with_capacity(BLOCK_FRAMES);
    let mut left = info.frames;
    while left > 0 {
        if cancel.is_cancelled() {
            return Err(SpeechError::Cancelled);
        }
        let n = (left as usize).min(BLOCK_FRAMES);
        let buf = &mut bytes[..n * bpf];
        r.read_exact(buf)?;
        mono.clear();
        decode_mono(&info, buf, &mut mono);
        rs.process(&mono, &mut out);
        left -= n as u64;
        progress(1.0 - left as f64 / info.frames as f64);
    }
    rs.finish(&mut out);
    Ok((out, info))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn oversized_header_chunks_are_rejected_without_allocation() {
        let mut huge_ds64 = Vec::new();
        huge_ds64.extend_from_slice(b"RF64\xff\xff\xff\xffWAVEds64");
        huge_ds64.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(open_data(&mut Cursor::new(huge_ds64)).is_err());

        let mut huge_fmt = Vec::new();
        huge_fmt.extend_from_slice(b"RIFF\x24\0\0\0WAVEfmt ");
        huge_fmt.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(open_data(&mut Cursor::new(huge_fmt)).is_err());
    }
}
