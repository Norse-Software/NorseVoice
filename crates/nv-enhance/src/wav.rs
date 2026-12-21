//! WAV reading (a small copy of the reader in `nv-export`, which we do not depend on because it
//! links the codecs) and a 32-bit float writer that can be checkpointed and reopened, so an
//! interrupted job can be resumed.

use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
use std::path::Path;

use crate::error::{Error, Result};

/// Streaming, seekable reader for WAV and RF64 (PCM 8/16/24/32-bit, float 32/64-bit).
pub(crate) struct WavReader {
    file: BufReader<File>,
    tag: u16,
    channels: u16,
    sample_rate: u32,
    bits: u16,
    data_offset: u64,
    frames: u64,
    buf: Vec<u8>,
}

impl WavReader {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let mut file = BufReader::new(File::open(path)?);
        let hdr = parse_wav_header(&mut file)?;
        let frame_bytes = u64::from(hdr.channels) * u64::from(hdr.bits / 8);
        Ok(Self {
            file,
            tag: hdr.tag,
            channels: hdr.channels,
            sample_rate: hdr.sample_rate,
            bits: hdr.bits,
            data_offset: hdr.data_offset,
            frames: hdr.data_bytes / frame_bytes,
            buf: Vec::new(),
        })
    }

    pub(crate) fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub(crate) fn channels(&self) -> u16 {
        self.channels
    }

    pub(crate) fn frames(&self) -> u64 {
        self.frames
    }

    /// Appends `frames` interleaved frames starting at frame `from` to `out`.
    pub(crate) fn read_into(&mut self, from: u64, frames: u64, out: &mut Vec<f32>) -> Result<()> {
        if from.saturating_add(frames) > self.frames {
            return Err(Error::Invalid(format!(
                "WAV read [{from}..{}) is past the end ({} frames)",
                from.saturating_add(frames),
                self.frames
            )));
        }
        let frame_bytes = u64::from(self.channels) * u64::from(self.bits / 8);
        self.file
            .seek(SeekFrom::Start(self.data_offset + from * frame_bytes))?;
        const CHUNK_FRAMES: u64 = 16_384;
        let mut done = 0u64;
        while done < frames {
            let take = CHUNK_FRAMES.min(frames - done);
            self.buf.resize((take * frame_bytes) as usize, 0);
            self.file.read_exact(&mut self.buf)?;
            decode_pcm_into(self.tag, self.bits, &self.buf, out)?;
            done += take;
        }
        Ok(())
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

fn parse_wav_header<R: Read + Seek>(r: &mut R) -> Result<WavHeader> {
    let bad = |m: &str| Error::InvalidAudio(format!("WAV: {m}"));
    let head = rd(r, 12).map_err(|_| bad("too short"))?;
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
        let mut size = u64::from(u32le(&h[4..8]));
        match &id {
            b"ds64" if rf64 => {
                if size > 4096 {
                    return Err(bad("ds64 chunk too large"));
                }
                let b = rd(r, size as usize)?;
                if b.len() >= 16 {
                    ds64_data = Some(u64le(&b[8..16]));
                }
                if size % 2 == 1 {
                    r.seek(SeekFrom::Current(1))?;
                }
            }
            b"fmt " => {
                if size > 4096 {
                    return Err(bad("fmt chunk too large"));
                }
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
                    return Err(Error::InvalidAudio(format!(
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

#[allow(clippy::chunks_exact_to_as_chunks)]
fn decode_pcm_into(tag: u16, bits: u16, b: &[u8], out: &mut Vec<f32>) -> Result<()> {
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
            return Err(Error::InvalidAudio(format!(
                "WAV: unsupported format tag {tag} with {bits} bits"
            )));
        }
    }
    Ok(())
}

/// Where the audio starts in files from [`F32Writer`].
const HEADER_LEN: u64 = 120;
/// Our own chunk with the job fingerprint, so a resume only continues the same job.
const JOB_CHUNK: &[u8; 4] = b"nvEh";

/// A 32-bit float WAV writer with a fixed header:
///
/// | Offset | Chunk |
/// |---|---|
/// | 0 | `RIFF` (or `RF64`), size, `WAVE` |
/// | 12 | `JUNK` of 28 bytes, turned into `ds64` when the file passes 4 GiB |
/// | 48 | `fmt ` (16 bytes, IEEE float) |
/// | 72 | `nvEh` (32 bytes: the job fingerprint) |
/// | 112 | `data`, size |
/// | 120 | audio |
///
/// [`F32Writer::checkpoint`] syncs the audio and then records its length in the header, so after a
/// crash the header never claims more audio than is safely on disk.
pub(crate) struct F32Writer {
    file: File,
    channels: u16,
    rate: u32,
    fingerprint: [u8; 32],
    /// Audio bytes on disk.
    on_disk: u64,
    pending: Vec<u8>,
}

impl F32Writer {
    /// Creates (or truncates) `path`.
    pub(crate) fn create(
        path: &Path,
        channels: u16,
        rate: u32,
        fingerprint: [u8; 32],
    ) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        let mut w = F32Writer {
            file,
            channels,
            rate,
            fingerprint,
            on_disk: 0,
            pending: Vec::with_capacity(1 << 16),
        };
        w.write_header()?;
        w.file.seek(SeekFrom::Start(HEADER_LEN))?;
        Ok(w)
    }

    /// Opens a file that an earlier, interrupted job left. Returns `None` if it is not ours, is
    /// for another job, or has another format. Otherwise the writer is positioned at the end of
    /// the audio that the header vouches for, and that frame count is returned.
    pub(crate) fn reopen(
        path: &Path,
        channels: u16,
        rate: u32,
        fingerprint: [u8; 32],
    ) -> Result<Option<(Self, u64)>> {
        let file = match OpenOptions::new().read(true).write(true).open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let len = file.metadata()?.len();
        if len < HEADER_LEN {
            return Ok(None);
        }
        let mut h = [0u8; HEADER_LEN as usize];
        file.read_exact_at(&mut h, 0)?;
        let rf64 = &h[0..4] == b"RF64";
        let ours = (&h[0..4] == b"RIFF" || rf64)
            && &h[8..12] == b"WAVE"
            && &h[48..52] == b"fmt "
            && u16le(&h[56..58]) == 3
            && u16le(&h[58..60]) == channels
            && u32le(&h[60..64]) == rate
            && u16le(&h[70..72]) == 32
            && &h[72..76] == JOB_CHUNK
            && h[80..112] == fingerprint
            && &h[112..116] == b"data";
        if !ours {
            return Ok(None);
        }
        let claimed = if rf64 {
            u64le(&h[28..36])
        } else {
            u64::from(u32le(&h[116..120]))
        };
        let frame_bytes = 4 * u64::from(channels);
        let on_disk = claimed.min(len - HEADER_LEN) / frame_bytes * frame_bytes;
        let w = F32Writer {
            file,
            channels,
            rate,
            fingerprint,
            on_disk,
            pending: Vec::with_capacity(1 << 16),
        };
        let frames = on_disk / frame_bytes;
        Ok(Some((w.truncated(frames)?, frames)))
    }

    /// Cuts the audio to `frames` frames and positions the writer there.
    pub(crate) fn truncated(mut self, frames: u64) -> Result<Self> {
        self.pending.clear();
        self.on_disk = self.on_disk.min(frames * 4 * u64::from(self.channels));
        self.file.set_len(HEADER_LEN + self.on_disk)?;
        self.file.seek(SeekFrom::Start(HEADER_LEN + self.on_disk))?;
        self.write_header()?;
        Ok(self)
    }

    /// Appends interleaved samples.
    pub(crate) fn write(&mut self, samples: &[f32]) -> Result<()> {
        for s in samples {
            self.pending.extend_from_slice(&s.to_le_bytes());
        }
        if self.pending.len() >= 1 << 16 {
            self.spill()?;
        }
        Ok(())
    }

    fn spill(&mut self) -> Result<()> {
        self.file.write_all(&self.pending)?;
        self.on_disk += self.pending.len() as u64;
        self.pending.clear();
        Ok(())
    }

    /// Writes buffered audio, syncs it, then records the new length in the header.
    pub(crate) fn checkpoint(&mut self) -> Result<()> {
        self.spill()?;
        self.file.sync_data()?;
        self.write_header()
    }

    /// Final header and `fsync`.
    pub(crate) fn finish(mut self) -> Result<u64> {
        self.spill()?;
        self.write_header()?;
        self.file.sync_all()?;
        Ok(self.on_disk / (4 * u64::from(self.channels)))
    }

    fn write_header(&mut self) -> Result<()> {
        let data = self.on_disk;
        let riff = HEADER_LEN - 8 + data;
        let rf64 = riff > u64::from(u32::MAX);
        let ch = u32::from(self.channels);
        let mut h = Vec::with_capacity(HEADER_LEN as usize);
        h.extend_from_slice(if rf64 { b"RF64" } else { b"RIFF" });
        h.extend_from_slice(&(if rf64 { u32::MAX } else { riff as u32 }).to_le_bytes());
        h.extend_from_slice(b"WAVE");
        if rf64 {
            h.extend_from_slice(b"ds64");
            h.extend_from_slice(&28u32.to_le_bytes());
            h.extend_from_slice(&riff.to_le_bytes());
            h.extend_from_slice(&data.to_le_bytes());
            h.extend_from_slice(&(data / (4 * u64::from(ch))).to_le_bytes());
            h.extend_from_slice(&0u32.to_le_bytes());
        } else {
            h.extend_from_slice(b"JUNK");
            h.extend_from_slice(&28u32.to_le_bytes());
            h.extend_from_slice(&[0u8; 28]);
        }
        h.extend_from_slice(b"fmt ");
        h.extend_from_slice(&16u32.to_le_bytes());
        h.extend_from_slice(&3u16.to_le_bytes()); // IEEE float
        h.extend_from_slice(&self.channels.to_le_bytes());
        h.extend_from_slice(&self.rate.to_le_bytes());
        h.extend_from_slice(&(self.rate * 4 * ch).to_le_bytes());
        h.extend_from_slice(&((4 * ch) as u16).to_le_bytes());
        h.extend_from_slice(&32u16.to_le_bytes());
        h.extend_from_slice(JOB_CHUNK);
        h.extend_from_slice(&32u32.to_le_bytes());
        h.extend_from_slice(&self.fingerprint);
        h.extend_from_slice(b"data");
        h.extend_from_slice(&(if rf64 { u32::MAX } else { data as u32 }).to_le_bytes());
        debug_assert_eq!(h.len() as u64, HEADER_LEN);
        self.file.write_all_at(&h, 0)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("nv-enhance-wav-{}-{name}", std::process::id()));
        let _ = std::fs::remove_file(&d);
        d
    }

    #[test]
    fn writes_reads_and_resumes() {
        let p = tmp("rw.wav");
        let fp = [7u8; 32];
        let mut w = F32Writer::create(&p, 2, 44_100, fp).unwrap();
        w.write(&[0.5, -0.5, 0.25, -0.25]).unwrap();
        w.checkpoint().unwrap();
        w.write(&[1.0, 1.0]).unwrap();
        // Dropped without checkpoint: the header only vouches for 2 frames.
        drop(w);
        assert!(
            F32Writer::reopen(&p, 2, 44_100, [8u8; 32])
                .unwrap()
                .is_none()
        );
        assert!(F32Writer::reopen(&p, 1, 44_100, fp).unwrap().is_none());
        let (mut w, frames) = F32Writer::reopen(&p, 2, 44_100, fp).unwrap().unwrap();
        assert_eq!(frames, 2);
        w.write(&[0.125, 0.0625]).unwrap();
        assert_eq!(w.finish().unwrap(), 3);

        let mut r = WavReader::open(&p).unwrap();
        assert_eq!((r.channels(), r.sample_rate(), r.frames()), (2, 44_100, 3));
        let mut v = Vec::new();
        r.read_into(0, 3, &mut v).unwrap();
        assert_eq!(v, vec![0.5, -0.5, 0.25, -0.25, 0.125, 0.0625]);
        let mut v = Vec::new();
        r.read_into(2, 1, &mut v).unwrap();
        assert_eq!(v, vec![0.125, 0.0625]);
        assert!(r.read_into(2, 2, &mut v).is_err());
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn garbage_is_an_error() {
        let p = tmp("bad.wav");
        std::fs::write(&p, b"RIFF\0\0\0\0WAVEjunk").unwrap();
        assert!(WavReader::open(&p).is_err());
        std::fs::write(&p, b"hello").unwrap();
        assert!(WavReader::open(&p).is_err());
        let mut huge_ds64 = Vec::new();
        huge_ds64.extend_from_slice(b"RF64\xff\xff\xff\xffWAVEds64");
        huge_ds64.extend_from_slice(&u32::MAX.to_le_bytes());
        std::fs::write(&p, &huge_ds64).unwrap();
        assert!(WavReader::open(&p).is_err());
        std::fs::remove_file(&p).unwrap();
    }
}
