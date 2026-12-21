//! Lossless writers: WAV, AIFF, CAF (PCM), FLAC and ALAC (in CAF).

use std::io::Write;

use crate::audio::Audio;
use crate::control::Control;
use crate::error::ExportError;

/// Sample format for the PCM containers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PcmDepth {
    /// 16-bit integer (TPDF dither when reducing from float).
    Int16,
    /// 24-bit integer.
    Int24,
    /// 32-bit float (WAV and CAF only).
    Float32,
}

impl PcmDepth {
    /// Bits per sample.
    pub fn bits(self) -> u32 {
        match self {
            Self::Int16 => 16,
            Self::Int24 => 24,
            Self::Float32 => 32,
        }
    }
}

/// Size of a `bext` chunk without coding history.
const BEXT_SIZE: usize = 602;

const BLOCK_FRAMES: usize = 16_384;

/// Small deterministic TPDF dither (xorshift), used only when going down to 16 bits.
pub(crate) struct Dither(u64);

impl Dither {
    fn next(&mut self) -> f32 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        // 0..1
        ((x >> 40) as f32) / (1u64 << 24) as f32
    }
    fn tpdf(&mut self) -> f32 {
        self.next() - self.next()
    }
}

/// Quantise one sample to a signed integer of `bits` bits.
pub(crate) fn quantise(x: f32, bits: u32, dither: Option<&mut Dither>) -> i32 {
    let scale = (1i64 << (bits - 1)) as f32;
    let mut v = x * scale;
    if let Some(d) = dither {
        v += d.tpdf();
    }
    let max = scale - 1.0;
    v.round().clamp(-scale, max) as i32
}

/// Quantise a whole buffer; 16-bit output gets dither.
pub(crate) fn quantise_all(
    audio: &Audio,
    bits: u32,
    ctl: &mut Control,
) -> Result<Vec<i32>, ExportError> {
    let mut out = Vec::with_capacity(audio.samples.len());
    let mut d = Dither(0x9E37_79B9_7F4A_7C15);
    for (i, block) in audio.samples.chunks(BLOCK_FRAMES * 8).enumerate() {
        ctl.step((i * BLOCK_FRAMES * 8) as f32 / audio.samples.len().max(1) as f32)?;
        for &s in block {
            out.push(quantise(
                s,
                bits,
                if bits == 16 { Some(&mut d) } else { None },
            ));
        }
    }
    Ok(out)
}

/// Write interleaved samples in the given byte order and depth, block by block.
fn write_samples<W: Write>(
    w: &mut W,
    audio: &Audio,
    depth: PcmDepth,
    big_endian: bool,
    ctl: &mut Control,
) -> Result<(), ExportError> {
    let ch = audio.channels as usize;
    let total = audio.samples.len().max(1);
    let mut d = Dither(0x9E37_79B9_7F4A_7C15);
    let mut buf: Vec<u8> = Vec::with_capacity(BLOCK_FRAMES * ch * 4);
    let mut done = 0usize;
    for block in audio.samples.chunks(BLOCK_FRAMES * ch) {
        buf.clear();
        for &s in block {
            match depth {
                PcmDepth::Int16 => {
                    let v = quantise(s, 16, Some(&mut d)) as i16;
                    buf.extend_from_slice(&if big_endian {
                        v.to_be_bytes()
                    } else {
                        v.to_le_bytes()
                    });
                }
                PcmDepth::Int24 => {
                    let v = quantise(s, 24, None);
                    let b = v.to_be_bytes();
                    if big_endian {
                        buf.extend_from_slice(&b[1..4]);
                    } else {
                        buf.extend_from_slice(&[b[3], b[2], b[1]]);
                    }
                }
                PcmDepth::Float32 => {
                    buf.extend_from_slice(&if big_endian {
                        s.to_be_bytes()
                    } else {
                        s.to_le_bytes()
                    });
                }
            }
        }
        w.write_all(&buf)?;
        done += block.len();
        ctl.step(done as f32 / total as f32)?;
    }
    Ok(())
}

fn data_bytes(audio: &Audio, depth: PcmDepth) -> u64 {
    audio.samples.len() as u64 * (depth.bits() / 8) as u64
}

/// Write a WAV file (RIFF). Files over 4 GB are refused; use FLAC or CAF.
///
/// With `bwf` set, a `bext` chunk (version 1, originator "Norse Voice") is added so
/// the file is a Broadcast Wave file.
pub fn write_wav<W: Write>(
    w: &mut W,
    audio: &Audio,
    depth: PcmDepth,
    bwf: bool,
    ctl: &mut Control,
) -> Result<(), ExportError> {
    let bytes = data_bytes(audio, depth);
    let float = depth == PcmDepth::Float32;
    let fact = if float { 12u64 } else { 0 };
    let bext = if bwf { 8 + BEXT_SIZE as u64 } else { 0 };
    let riff = 4 + 8 + 16 + fact + bext + 8 + bytes + (bytes % 2);
    if riff > u32::MAX as u64 {
        return Err(ExportError::Unsupported(
            "WAV is limited to 4 GB; use FLAC or CAF".into(),
        ));
    }
    let ch = audio.channels;
    let bits = depth.bits() as u16;
    let block_align = ch * bits / 8;
    w.write_all(b"RIFF")?;
    w.write_all(&(riff as u32).to_le_bytes())?;
    w.write_all(b"WAVEfmt ")?;
    w.write_all(&16u32.to_le_bytes())?;
    w.write_all(&(if float { 3u16 } else { 1u16 }).to_le_bytes())?;
    w.write_all(&ch.to_le_bytes())?;
    w.write_all(&audio.sample_rate.to_le_bytes())?;
    w.write_all(&(audio.sample_rate * block_align as u32).to_le_bytes())?;
    w.write_all(&block_align.to_le_bytes())?;
    w.write_all(&bits.to_le_bytes())?;
    if bwf {
        let mut b = vec![0u8; BEXT_SIZE];
        let name = b"Norse Voice";
        b[256..256 + name.len()].copy_from_slice(name);
        b[256 + 32 + 32 + 10 + 8 + 8..][..2].copy_from_slice(&1u16.to_le_bytes());
        w.write_all(b"bext")?;
        w.write_all(&(BEXT_SIZE as u32).to_le_bytes())?;
        w.write_all(&b)?;
    }
    if float {
        w.write_all(b"fact")?;
        w.write_all(&4u32.to_le_bytes())?;
        w.write_all(&(audio.frames() as u32).to_le_bytes())?;
    }
    w.write_all(b"data")?;
    w.write_all(&(bytes as u32).to_le_bytes())?;
    write_samples(w, audio, depth, false, ctl)?;
    if bytes % 2 == 1 {
        w.write_all(&[0])?;
    }
    Ok(())
}

/// 80-bit IEEE extended float, big endian, for the AIFF sample rate.
fn extended(rate: f64) -> [u8; 10] {
    let mut out = [0u8; 10];
    if rate <= 0.0 {
        return out;
    }
    let exp = rate.log2().floor() as i32;
    let mant = (rate / 2f64.powi(exp) * 2f64.powi(63)) as u64;
    let e = (16383 + exp) as u16;
    out[0..2].copy_from_slice(&e.to_be_bytes());
    out[2..10].copy_from_slice(&mant.to_be_bytes());
    out
}

/// Write an AIFF file (16 or 24-bit integer).
pub fn write_aiff<W: Write>(
    w: &mut W,
    audio: &Audio,
    depth: PcmDepth,
    ctl: &mut Control,
) -> Result<(), ExportError> {
    if depth == PcmDepth::Float32 {
        return Err(ExportError::Unsupported(
            "AIFF export is 16 or 24-bit integer".into(),
        ));
    }
    let bytes = data_bytes(audio, depth);
    let form = 4 + 8 + 18 + 8 + 8 + bytes + (bytes % 2);
    if form > u32::MAX as u64 {
        return Err(ExportError::Unsupported(
            "AIFF is limited to 4 GB; use FLAC or CAF".into(),
        ));
    }
    w.write_all(b"FORM")?;
    w.write_all(&(form as u32).to_be_bytes())?;
    w.write_all(b"AIFFCOMM")?;
    w.write_all(&18u32.to_be_bytes())?;
    w.write_all(&audio.channels.to_be_bytes())?;
    w.write_all(&(audio.frames() as u32).to_be_bytes())?;
    w.write_all(&(depth.bits() as u16).to_be_bytes())?;
    w.write_all(&extended(audio.sample_rate as f64))?;
    w.write_all(b"SSND")?;
    w.write_all(&((bytes + 8) as u32).to_be_bytes())?;
    w.write_all(&0u32.to_be_bytes())?; // offset
    w.write_all(&0u32.to_be_bytes())?; // block size
    write_samples(w, audio, depth, true, ctl)?;
    if bytes % 2 == 1 {
        w.write_all(&[0])?;
    }
    Ok(())
}

fn caf_header<W: Write>(w: &mut W) -> Result<(), ExportError> {
    w.write_all(b"caff")?;
    w.write_all(&1u16.to_be_bytes())?; // version
    w.write_all(&0u16.to_be_bytes())?; // flags
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn caf_desc<W: Write>(
    w: &mut W,
    rate: u32,
    fmt: &[u8; 4],
    flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    channels: u32,
    bits: u32,
) -> Result<(), ExportError> {
    w.write_all(b"desc")?;
    w.write_all(&32i64.to_be_bytes())?;
    w.write_all(&(rate as f64).to_be_bytes())?;
    w.write_all(fmt)?;
    w.write_all(&flags.to_be_bytes())?;
    w.write_all(&bytes_per_packet.to_be_bytes())?;
    w.write_all(&frames_per_packet.to_be_bytes())?;
    w.write_all(&channels.to_be_bytes())?;
    w.write_all(&bits.to_be_bytes())?;
    Ok(())
}

/// Write a CAF file with little-endian linear PCM.
pub fn write_caf<W: Write>(
    w: &mut W,
    audio: &Audio,
    depth: PcmDepth,
    ctl: &mut Control,
) -> Result<(), ExportError> {
    caf_header(w)?;
    let bits = depth.bits();
    // Flags: bit 0 = float, bit 1 = little endian.
    let flags = 2 | u32::from(depth == PcmDepth::Float32);
    caf_desc(
        w,
        audio.sample_rate,
        b"lpcm",
        flags,
        audio.channels as u32 * bits / 8,
        1,
        audio.channels as u32,
        bits,
    )?;
    w.write_all(b"data")?;
    let bytes = data_bytes(audio, depth);
    w.write_all(&((bytes + 4) as i64).to_be_bytes())?;
    w.write_all(&0u32.to_be_bytes())?; // edit count
    write_samples(w, audio, depth, false, ctl)
}

/// Build a complete FLAC file. `bits` is 16 or 24.
pub fn flac_bytes(audio: &Audio, bits: u32, ctl: &mut Control) -> Result<Vec<u8>, ExportError> {
    if audio.channels > 8 {
        return Err(ExportError::Unsupported(
            "FLAC supports up to 8 channels".into(),
        ));
    }
    ctl.step(0.0)?;
    let ints = quantise_all(audio, bits, ctl)?;
    ctl.step(1.0)?;
    let enc = libflac_rs::Encoder::new(libflac_rs::EncoderConfig::new(
        audio.channels as u32,
        bits,
        audio.sample_rate,
    ));
    Ok(enc.encode(&ints))
}

/// Write ALAC in a CAF container (16-bit, up to 8 channels).
pub fn write_alac_caf<W: Write>(
    w: &mut W,
    audio: &Audio,
    bits: u32,
    ctl: &mut Control,
) -> Result<(), ExportError> {
    use alac_encoder::{AlacEncoder, DEFAULT_FRAMES_PER_PACKET, FormatDescription};
    if audio.channels > 8 {
        return Err(ExportError::Unsupported(
            "ALAC supports up to 8 channels".into(),
        ));
    }
    let ch = audio.channels as u32;
    let rate = audio.sample_rate as f64;
    // The alac-encoder crate only builds 16-bit ALAC (its `alac()` constructor fixes
    // the depth), so this is the only depth offered.
    if bits != 16 {
        return Err(ExportError::Unsupported(
            "ALAC export is 16-bit with the built-in encoder".into(),
        ));
    }
    let bytes_per_sample = 2usize;
    let input_fmt = FormatDescription::pcm::<i16>(rate, ch);
    let output_fmt = FormatDescription::alac(rate, DEFAULT_FRAMES_PER_PACKET, ch);
    let mut enc = AlacEncoder::new(&output_fmt);
    let frames_per_packet = DEFAULT_FRAMES_PER_PACKET as usize;
    let frames = audio.frames();
    let chn = audio.channels as usize;

    let mut packets: Vec<Vec<u8>> = Vec::new();
    let mut out = vec![0u8; output_fmt.max_packet_size()];
    let mut start = 0usize;
    while start < frames {
        ctl.step(start as f32 / frames as f32)?;
        let n = frames_per_packet.min(frames - start);
        let mut input = Vec::with_capacity(n * chn * bytes_per_sample);
        for &s in &audio.samples[start * chn..(start + n) * chn] {
            let v = quantise(s, bits, None);
            input.extend_from_slice(&(v as i16).to_le_bytes());
        }
        let size = enc.encode(&input_fmt, &input, &mut out);
        packets.push(out[..size].to_vec());
        start += n;
    }

    let cookie = enc.magic_cookie();
    caf_header(w)?;
    let flag = 1u32; // source was 16-bit
    caf_desc(
        w,
        audio.sample_rate,
        b"alac",
        flag,
        0,
        DEFAULT_FRAMES_PER_PACKET,
        ch,
        0,
    )?;
    w.write_all(b"kuki")?;
    w.write_all(&(cookie.len() as i64).to_be_bytes())?;
    w.write_all(&cookie)?;

    // Packet table: variable-length sizes, 7 bits per byte, high bit = more follows.
    let mut table = Vec::new();
    for p in &packets {
        let mut n = p.len();
        let mut parts = vec![(n & 0x7F) as u8];
        n >>= 7;
        while n > 0 {
            parts.push((n & 0x7F) as u8 | 0x80);
            n >>= 7;
        }
        parts.reverse();
        table.extend_from_slice(&parts);
    }
    let full = packets.len() as i64 * frames_per_packet as i64;
    let remainder = if packets.is_empty() {
        0
    } else {
        (full - frames as i64) as i32
    };
    w.write_all(b"pakt")?;
    w.write_all(&((24 + table.len()) as i64).to_be_bytes())?;
    w.write_all(&(packets.len() as i64).to_be_bytes())?;
    w.write_all(&(frames as i64).to_be_bytes())?;
    w.write_all(&0i32.to_be_bytes())?; // priming frames
    w.write_all(&remainder.to_be_bytes())?;
    w.write_all(&table)?;

    let total: usize = packets.iter().map(Vec::len).sum();
    w.write_all(b"data")?;
    w.write_all(&((total + 4) as i64).to_be_bytes())?;
    w.write_all(&0u32.to_be_bytes())?;
    for p in &packets {
        w.write_all(p)?;
    }
    Ok(())
}
