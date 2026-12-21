//! Safe audio decoding (`symphonia` 0.6 + `opus`/`ogg`), stereo conversion, and 48 kHz Kaiser resampling.

use crate::error::{Result, SoundboardError};
use crate::waveform::WaveformThumb;
use ogg::reading::PacketReader;
use std::fs::{self, File};
use std::io::{BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::Path;
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;

/// Target sample rate in Hz for all decoded soundboard clips (`07-soundboard.md` §3.2).
pub const SAMPLE_RATE: u32 = 48_000;

/// Target channel count for all decoded soundboard clips (interleaved stereo).
pub const CHANNELS: u16 = 2;

/// Default maximum encoded file size accepted for decoding/import (256 MiB).
pub const DEFAULT_MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// Default maximum decoded clip duration (15 minutes).
pub const DEFAULT_MAX_DURATION_MS: u64 = 15 * 60 * 1_000;

/// Minimum supported source sample rate in Hz.
pub const MIN_SAMPLE_RATE: u32 = 1_000;

/// Maximum supported source sample rate in Hz.
pub const MAX_SAMPLE_RATE: u32 = 384_000;

/// Maximum supported source channel count.
pub const MAX_CHANNELS: u16 = 16;

/// Safety limits bounding file size and decoded duration to prevent OOM on corrupt or huge files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodeLimits {
    /// Maximum encoded input size in bytes.
    pub max_file_bytes: u64,
    /// Maximum decoded duration in milliseconds.
    pub max_duration_ms: u64,
}

impl Default for DecodeLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            max_duration_ms: DEFAULT_MAX_DURATION_MS,
        }
    }
}

impl DecodeLimits {
    /// Validates that limits are non-zero.
    pub fn validate(&self) -> Result<()> {
        if self.max_file_bytes == 0 {
            return Err(SoundboardError::Decode(
                "max_file_bytes limit must be > 0".to_owned(),
            ));
        }
        if self.max_duration_ms == 0 {
            return Err(SoundboardError::Decode(
                "max_duration_ms limit must be > 0".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Decoded interleaved stereo `f32` audio resampled to [`SAMPLE_RATE`] (`48_000` Hz).
#[derive(Clone, Debug, PartialEq)]
pub struct DecodedAudio {
    /// Output sample rate in Hz (always [`SAMPLE_RATE`] from `decode_*`).
    pub sample_rate: u32,
    /// Output channel count (always [`CHANNELS`] = 2 stereo from `decode_*`).
    pub channels: u16,
    /// Original source sample rate in Hz before resampling.
    pub source_sample_rate: u32,
    /// Original source channel count before stereo conversion.
    pub source_channels: u16,
    /// Interleaved `f32` samples (`frames() * channels as usize`).
    pub samples: Vec<f32>,
}

impl DecodedAudio {
    /// Number of audio frames (samples per channel).
    pub fn frames(&self) -> usize {
        let ch = usize::from(self.channels.max(1));
        self.samples.len() / ch
    }

    /// Clip duration in milliseconds (rounded up, minimum 1 ms for non-empty audio).
    pub fn duration_ms(&self) -> u64 {
        let frames = self.frames();
        if frames == 0 || self.sample_rate == 0 {
            return 0;
        }
        (frames as u64)
            .saturating_mul(1_000)
            .div_ceil(u64::from(self.sample_rate))
            .max(1)
    }

    /// Computes a [`WaveformThumb`] with `points` min/max bins from this decoded buffer.
    pub fn waveform_thumb(&self, points: usize) -> Result<WaveformThumb> {
        WaveformThumb::compute(&self.samples, self.channels, self.sample_rate, points)
    }
}

/// Decodes an audio file at `path` into 48 kHz interleaved stereo `f32` using [`DecodeLimits::default`].
///
/// Supports WAV, FLAC, MP3, Ogg Vorbis, Ogg Opus, AIFF, CAF, ALAC, and AAC-LC.
pub fn decode_file(path: &Path) -> Result<DecodedAudio> {
    decode_file_with_limits(path, DecodeLimits::default())
}

/// Decodes an audio file at `path` into 48 kHz interleaved stereo `f32`, enforcing `limits`.
pub fn decode_file_with_limits(path: &Path, limits: DecodeLimits) -> Result<DecodedAudio> {
    limits.validate()?;
    let meta = fs::metadata(path).map_err(SoundboardError::io)?;
    if !meta.is_file() {
        return Err(SoundboardError::Decode(format!(
            "clip path {} is not a regular file",
            path.display()
        )));
    }
    let file_len = meta.len();
    if file_len == 0 {
        return Err(SoundboardError::Decode("audio file is empty".to_owned()));
    }
    if file_len > limits.max_file_bytes {
        return Err(SoundboardError::Decode(format!(
            "audio file size ({file_len} bytes) exceeds limit ({} bytes)",
            limits.max_file_bytes
        )));
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    let is_opus_ext = ext.as_deref() == Some("opus");

    let mut file = File::open(path).map_err(SoundboardError::io)?;
    let mut magic = [0u8; 4];
    let n_read = file.read(&mut magic).map_err(SoundboardError::io)?;
    file.seek(SeekFrom::Start(0)).map_err(SoundboardError::io)?;

    if n_read == 4 && &magic == b"OggS" {
        if peek_is_ogg_opus(BufReader::new(&file))? {
            file.seek(SeekFrom::Start(0)).map_err(SoundboardError::io)?;
            let (src_rate, src_ch, samples) = decode_ogg_opus(BufReader::new(file), limits)?;
            return finalize_to_48k_stereo(src_rate, src_ch, samples, limits);
        }
        if is_opus_ext {
            return Err(SoundboardError::Decode(
                "file has .opus extension but does not contain an OpusHead stream".to_owned(),
            ));
        }
        file.seek(SeekFrom::Start(0)).map_err(SoundboardError::io)?;
    } else if is_opus_ext {
        return Err(SoundboardError::Decode(
            "file has .opus extension but is not a valid Ogg container".to_owned(),
        ));
    }

    let source: Box<dyn MediaSource> = Box::new(file);
    let (src_rate, src_ch, samples) = decode_symphonia(source, ext.as_deref(), limits)?;
    finalize_to_48k_stereo(src_rate, src_ch, samples, limits)
}

/// Decodes in-memory audio bytes into 48 kHz interleaved stereo `f32`, enforcing `limits`.
pub fn decode_bytes(
    bytes: &[u8],
    extension_hint: Option<&str>,
    limits: DecodeLimits,
) -> Result<DecodedAudio> {
    limits.validate()?;
    if bytes.is_empty() {
        return Err(SoundboardError::Decode("audio buffer is empty".to_owned()));
    }
    if bytes.len() as u64 > limits.max_file_bytes {
        return Err(SoundboardError::Decode(format!(
            "audio size ({} bytes) exceeds limit ({} bytes)",
            bytes.len(),
            limits.max_file_bytes
        )));
    }

    let ext = extension_hint.map(|s| s.trim_start_matches('.').to_ascii_lowercase());
    let is_opus_ext = ext.as_deref() == Some("opus");

    if bytes.starts_with(b"OggS") {
        if peek_is_ogg_opus(Cursor::new(bytes))? {
            let (src_rate, src_ch, samples) = decode_ogg_opus(Cursor::new(bytes), limits)?;
            return finalize_to_48k_stereo(src_rate, src_ch, samples, limits);
        }
        if is_opus_ext {
            return Err(SoundboardError::Decode(
                "input has .opus hint but does not contain an OpusHead stream".to_owned(),
            ));
        }
    } else if is_opus_ext {
        return Err(SoundboardError::Decode(
            "input has .opus hint but is not a valid Ogg container".to_owned(),
        ));
    }

    let owned = bytes.to_vec();
    let source: Box<dyn MediaSource> = Box::new(Cursor::new(owned));
    let (src_rate, src_ch, samples) = decode_symphonia(source, ext.as_deref(), limits)?;
    finalize_to_48k_stereo(src_rate, src_ch, samples, limits)
}

fn peek_is_ogg_opus<R: Read + Seek>(reader: R) -> Result<bool> {
    let mut pr = PacketReader::new(reader);
    match pr.read_packet() {
        Ok(Some(pkt)) => Ok(pkt.data.starts_with(b"OpusHead")),
        Ok(None) => Ok(false),
        Err(_) => Ok(false),
    }
}

fn decode_ogg_opus<R: Read + Seek>(
    reader: R,
    limits: DecodeLimits,
) -> Result<(u32, u16, Vec<f32>)> {
    let mut r = PacketReader::new(reader);
    let head = r
        .read_packet()
        .map_err(|e| SoundboardError::Decode(format!("corrupt Ogg Opus header: {e}")))?
        .ok_or_else(|| {
            SoundboardError::Decode("truncated Ogg Opus stream: missing OpusHead".to_owned())
        })?;

    if head.data.len() < 19 || &head.data[0..8] != b"OpusHead" {
        return Err(SoundboardError::Decode(
            "invalid Ogg Opus stream: malformed OpusHead".to_owned(),
        ));
    }
    let version = head.data[8];
    if version == 0 || (version & 0xF0) != 0 {
        return Err(SoundboardError::Decode(format!(
            "unsupported Ogg Opus header version {version}"
        )));
    }
    let ch = usize::from(head.data[9]);
    let opus_channels = match ch {
        1 => opus::Channels::Mono,
        2 => opus::Channels::Stereo,
        _ => {
            return Err(SoundboardError::Decode(format!(
                "unsupported Ogg Opus channel count {ch} (only mono and stereo are supported)"
            )));
        }
    };
    let pre_skip = usize::from(u16::from_le_bytes([head.data[10], head.data[11]]));
    let output_gain_q78 = i16::from_le_bytes([head.data[16], head.data[17]]);
    let gain_lin = if output_gain_q78 != 0 {
        10f32.powf(f32::from(output_gain_q78) / (256.0 * 20.0))
    } else {
        1.0
    };

    let tags = r
        .read_packet()
        .map_err(|e| SoundboardError::Decode(format!("corrupt Ogg Opus tags: {e}")))?
        .ok_or_else(|| {
            SoundboardError::Decode("truncated Ogg Opus stream: missing OpusTags".to_owned())
        })?;
    if tags.data.len() < 8 || &tags.data[0..8] != b"OpusTags" {
        return Err(SoundboardError::Decode(
            "invalid Ogg Opus stream: malformed OpusTags".to_owned(),
        ));
    }

    let mut dec = opus::Decoder::new(SAMPLE_RATE, opus_channels)
        .map_err(|e| SoundboardError::Decode(format!("failed to create Opus decoder: {e}")))?;

    let max_frames = ms_to_max_frames(limits.max_duration_ms, SAMPLE_RATE);
    let max_raw_frames = max_frames.saturating_add(pre_skip);

    let mut all = Vec::new();
    let mut decoded_frames = 0usize;
    let mut last_granule: Option<u64> = None;
    let mut buf = vec![0.0f32; 5760 * ch];

    loop {
        let pkt = match r.read_packet() {
            Ok(Some(p)) => p,
            Ok(None) => break,
            Err(e) => {
                return Err(SoundboardError::Decode(format!(
                    "corrupt or truncated Ogg Opus stream: {e}"
                )));
            }
        };
        if pkt.data.is_empty() {
            return Err(SoundboardError::Decode(
                "corrupt Ogg Opus stream: empty audio packet".to_owned(),
            ));
        }
        let n = dec
            .decode_float(&pkt.data, &mut buf, false)
            .map_err(|e| SoundboardError::Decode(format!("Opus decode error: {e}")))?;
        let new_frames = decoded_frames.saturating_add(n);
        if new_frames > max_raw_frames {
            return Err(SoundboardError::Decode(format!(
                "Ogg Opus clip exceeds max duration limit ({} ms)",
                limits.max_duration_ms
            )));
        }
        let slice = &buf[..n * ch];
        if slice.iter().any(|s| !s.is_finite()) {
            return Err(SoundboardError::Decode(
                "Opus decoder produced non-finite samples".to_owned(),
            ));
        }
        all.extend_from_slice(slice);
        decoded_frames = new_frames;

        if pkt.absgp_page() != u64::MAX {
            last_granule = Some(pkt.absgp_page());
        }
        if pkt.last_in_stream() {
            break;
        }
    }

    let total_frames = all.len() / ch;
    if total_frames == 0 {
        return Err(SoundboardError::Decode(
            "Ogg Opus file contains no audio frames".to_owned(),
        ));
    }
    let skip = pre_skip.min(total_frames);
    let end = match last_granule {
        Some(g) => usize::try_from(g).unwrap_or(total_frames).min(total_frames),
        None => total_frames,
    };
    if end <= skip {
        return Err(SoundboardError::Decode(
            "Ogg Opus file contains no playable audio after pre-skip".to_owned(),
        ));
    }

    let mut trimmed = all[skip * ch..end * ch].to_vec();
    if (gain_lin - 1.0).abs() > 1e-6 {
        for s in &mut trimmed {
            *s *= gain_lin;
        }
    }

    Ok((SAMPLE_RATE, ch as u16, trimmed))
}

fn decode_symphonia(
    source: Box<dyn MediaSource>,
    ext_hint: Option<&str>,
    limits: DecodeLimits,
) -> Result<(u32, u16, Vec<f32>)> {
    let mss = MediaSourceStream::new(source, Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = ext_hint
        && !ext.is_empty()
    {
        hint.with_extension(ext);
    }

    let mut format = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|e| SoundboardError::Decode(format!("unsupported or corrupt audio file: {e}")))?;

    let track = format
        .default_track(TrackType::Audio)
        .ok_or_else(|| SoundboardError::Decode("audio file has no audio track".to_owned()))?;
    let track_id = track.id;

    let audio_params = track
        .codec_params
        .as_ref()
        .and_then(|p| p.audio())
        .ok_or_else(|| {
            SoundboardError::Decode("audio track is missing codec parameters".to_owned())
        })?;

    if let Some(r) = audio_params.sample_rate
        && !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&r)
    {
        return Err(SoundboardError::Decode(format!(
            "unsupported sample rate {r} Hz (allowed {MIN_SAMPLE_RATE}..={MAX_SAMPLE_RATE} Hz)"
        )));
    }
    if let Some(c) = audio_params.channels.as_ref().map(|c| c.count())
        && (c == 0 || c > usize::from(MAX_CHANNELS))
    {
        return Err(SoundboardError::Decode(format!(
            "unsupported channel count {c} (allowed 1..={MAX_CHANNELS})"
        )));
    }

    let mut dec = symphonia::default::get_codecs()
        .make_audio_decoder(audio_params, &AudioDecoderOptions::default())
        .map_err(|e| SoundboardError::Decode(format!("unsupported audio codec: {e}")))?;

    let mut out = Vec::new();
    let mut tmp: Vec<f32> = Vec::new();
    let mut rate = 0u32;
    let mut ch = 0u16;
    let mut decoded_frames = 0usize;
    let mut max_frames_for_rate = 0usize;

    loop {
        let packet = match format.next_packet() {
            Ok(Some(p)) => p,
            Ok(None) => break,
            Err(e) => {
                return Err(SoundboardError::Decode(format!(
                    "corrupt or truncated audio stream: {e}"
                )));
            }
        };
        if packet.track_id != track_id {
            continue;
        }

        let buf = dec
            .decode(&packet)
            .map_err(|e| SoundboardError::Decode(format!("corrupt audio packet: {e}")))?;

        let pkt_rate = buf.spec().rate();
        let pkt_ch = buf.spec().channels().count();
        if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&pkt_rate) {
            return Err(SoundboardError::Decode(format!(
                "invalid decoded sample rate {pkt_rate} Hz"
            )));
        }
        if pkt_ch == 0 || pkt_ch > usize::from(MAX_CHANNELS) {
            return Err(SoundboardError::Decode(format!(
                "invalid decoded channel count {pkt_ch}"
            )));
        }
        if rate == 0 {
            rate = pkt_rate;
            ch = pkt_ch as u16;
            max_frames_for_rate = ms_to_max_frames(limits.max_duration_ms, rate);
        } else if pkt_rate != rate || pkt_ch != usize::from(ch) {
            return Err(SoundboardError::Decode(
                "audio stream changed sample rate or channel layout mid-stream".to_owned(),
            ));
        }

        let frames = buf.frames();
        let new_frames = decoded_frames
            .checked_add(frames)
            .ok_or_else(|| SoundboardError::Decode("decoded frame count overflowed".to_owned()))?;
        if new_frames > max_frames_for_rate {
            return Err(SoundboardError::Decode(format!(
                "audio clip exceeds max duration limit ({} ms)",
                limits.max_duration_ms
            )));
        }

        let needed = buf.samples_interleaved();
        if needed > 0 {
            tmp.resize(needed, 0.0);
            buf.copy_to_slice_interleaved(&mut tmp);
            if tmp.iter().any(|s| !s.is_finite()) {
                return Err(SoundboardError::Decode(
                    "decoded audio contains non-finite (NaN/Inf) samples".to_owned(),
                ));
            }
            out.extend_from_slice(&tmp);
        }
        decoded_frames = new_frames;
    }

    if out.is_empty() || rate == 0 || ch == 0 {
        return Err(SoundboardError::Decode(
            "audio file contains no decodable audio frames".to_owned(),
        ));
    }

    Ok((rate, ch, out))
}

fn finalize_to_48k_stereo(
    src_rate: u32,
    src_ch: u16,
    samples: Vec<f32>,
    limits: DecodeLimits,
) -> Result<DecodedAudio> {
    let max_out_frames = ms_to_max_frames(limits.max_duration_ms, SAMPLE_RATE);

    let (work_samples, work_ch) = if src_ch > 2 {
        (downmix_to_stereo(&samples, src_ch)?, CHANNELS)
    } else {
        (samples, src_ch)
    };

    let resampled = if src_rate != SAMPLE_RATE {
        resample_bounded(
            &work_samples,
            work_ch,
            src_rate,
            SAMPLE_RATE,
            Some(max_out_frames),
        )?
    } else {
        work_samples
    };

    let stereo = if work_ch != CHANNELS {
        downmix_to_stereo(&resampled, work_ch)?
    } else {
        resampled
    };

    let out_frames = stereo.len() / usize::from(CHANNELS);
    if out_frames == 0 {
        return Err(SoundboardError::Decode(
            "decoded clip contains zero frames after resampling".to_owned(),
        ));
    }
    if out_frames > max_out_frames {
        return Err(SoundboardError::Decode(format!(
            "resampled clip exceeds max duration limit ({} ms)",
            limits.max_duration_ms
        )));
    }

    Ok(DecodedAudio {
        sample_rate: SAMPLE_RATE,
        channels: CHANNELS,
        source_sample_rate: src_rate,
        source_channels: src_ch,
        samples: stereo,
    })
}

/// Converts interleaved `f32` audio from `channels` (`1..=MAX_CHANNELS`) to stereo (`2` channels).
///
/// - `1 -> 2`: duplicates each mono sample to Left and Right.
/// - `2 -> 2`: returns a clone.
/// - `N > 2 -> 2`: averages even-indexed channels to Left and odd-indexed channels to Right.
pub fn downmix_to_stereo(samples: &[f32], channels: u16) -> Result<Vec<f32>> {
    if channels == 0 || channels > MAX_CHANNELS {
        return Err(SoundboardError::Decode(format!(
            "cannot convert {channels} channels to stereo (supported 1..={MAX_CHANNELS})"
        )));
    }
    let ch = usize::from(channels);
    if !samples.len().is_multiple_of(ch) {
        return Err(SoundboardError::Decode(format!(
            "interleaved sample count {} is not divisible by {ch} channels",
            samples.len()
        )));
    }
    let frames = samples.len() / ch;
    match channels {
        2 => Ok(samples.to_vec()),
        1 => {
            let mut out = Vec::with_capacity(frames * 2);
            for &s in samples {
                out.push(s);
                out.push(s);
            }
            Ok(out)
        }
        _ => {
            let mut out = Vec::with_capacity(frames * 2);
            for frame in samples.chunks_exact(ch) {
                let (mut l, mut r, mut nl, mut nr) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
                for (idx, &s) in frame.iter().enumerate() {
                    if idx % 2 == 0 {
                        l += s;
                        nl += 1.0;
                    } else {
                        r += s;
                        nr += 1.0;
                    }
                }
                out.push(if nl > 0.0 { l / nl } else { 0.0 });
                out.push(if nr > 0.0 { r / nr } else { 0.0 });
            }
            Ok(out)
        }
    }
}

/// Resamples interleaved `f32` audio from `from_rate` Hz to [`SAMPLE_RATE`] (`48_000` Hz)
/// using a Kaiser windowed-sinc interpolator.
pub fn resample_to_48k(samples: &[f32], channels: u16, from_rate: u32) -> Result<Vec<f32>> {
    resample(samples, channels, from_rate, SAMPLE_RATE)
}

/// Resamples interleaved `f32` audio from `from_rate` Hz to `to_rate` Hz
/// using a Kaiser windowed-sinc interpolator.
pub fn resample(samples: &[f32], channels: u16, from_rate: u32, to_rate: u32) -> Result<Vec<f32>> {
    resample_bounded(samples, channels, from_rate, to_rate, None)
}

fn resample_bounded(
    samples: &[f32],
    channels: u16,
    from_rate: u32,
    to_rate: u32,
    max_out_frames: Option<usize>,
) -> Result<Vec<f32>> {
    if channels == 0 || channels > MAX_CHANNELS {
        return Err(SoundboardError::Decode(format!(
            "invalid channel count {channels} for resampling"
        )));
    }
    if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&from_rate)
        || !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&to_rate)
    {
        return Err(SoundboardError::Decode(format!(
            "sample rates ({from_rate} -> {to_rate} Hz) must be within {MIN_SAMPLE_RATE}..={MAX_SAMPLE_RATE} Hz"
        )));
    }
    let ch = usize::from(channels);
    if !samples.len().is_multiple_of(ch) {
        return Err(SoundboardError::Decode(format!(
            "interleaved sample count {} is not divisible by {ch} channels",
            samples.len()
        )));
    }
    if samples.is_empty() {
        return Err(SoundboardError::Decode(
            "cannot resample empty audio buffer".to_owned(),
        ));
    }
    if samples.iter().any(|s| !s.is_finite()) {
        return Err(SoundboardError::Decode(
            "cannot resample non-finite (NaN/Inf) samples".to_owned(),
        ));
    }
    if from_rate == to_rate {
        return Ok(samples.to_vec());
    }

    const HALF: f64 = 32.0;
    const BETA: f64 = 9.0;
    const MAX_EXACT_PHASES: u64 = 2048;

    let in_frames = samples.len() / ch;
    let g = gcd(u64::from(from_rate), u64::from(to_rate));
    let in_g = u64::from(from_rate) / g;
    let out_g = u64::from(to_rate) / g;

    let out_frames_u128 = u128::from(in_frames as u64) * u128::from(out_g) / u128::from(in_g);
    let out_frames = usize::try_from(out_frames_u128)
        .map_err(|_| SoundboardError::Decode("resampled frame count overflow".to_owned()))?
        .max(1);
    if let Some(max_f) = max_out_frames
        && out_frames > max_f
    {
        return Err(SoundboardError::Decode(format!(
            "resampled clip ({out_frames} frames) exceeds max frame limit ({max_f})"
        )));
    }

    let ratio = f64::from(to_rate) / f64::from(from_rate);
    let scale = ratio.min(1.0);
    let fc = 0.5 * scale * 0.97;
    let half_in = (HALF / scale).ceil() as i64;
    let taps = (2 * half_in) as usize;

    let exact_phases = out_g <= MAX_EXACT_PHASES;
    let table_phases: usize = if exact_phases { out_g as usize } else { 1024 };

    let i0 = bessel_i0(BETA);
    let mut table = vec![0.0f32; table_phases * taps];
    let mut tmp = vec![0.0f64; taps];
    for ph in 0..table_phases {
        let frac = ph as f64 / table_phases as f64;
        let row = &mut table[ph * taps..(ph + 1) * taps];
        let mut sum = 0.0;
        for (j, t) in tmp.iter_mut().enumerate() {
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

    let total_out_samples = out_frames
        .checked_mul(ch)
        .ok_or_else(|| SoundboardError::Decode("resampled buffer size overflow".to_owned()))?;
    let mut out = vec![0.0f32; total_out_samples];

    for o in 0..out_frames {
        let (centre, ph) = if exact_phases {
            let num = (o as u128) * u128::from(in_g);
            let c = (num / u128::from(out_g)) as i64;
            let p = (num % u128::from(out_g)) as usize;
            (c, p)
        } else {
            let pos = (o as f64) * (f64::from(from_rate) / f64::from(to_rate));
            let c = pos.floor() as i64;
            let frac = pos - (c as f64);
            let p = ((frac * table_phases as f64).round() as usize).min(table_phases - 1);
            (c, p)
        };
        let row = &table[ph * taps..(ph + 1) * taps];
        let first = centre - half_in + 1;
        for c in 0..ch {
            let mut acc = 0.0f32;
            for (j, &wt) in row.iter().enumerate() {
                let k = first + j as i64;
                if k >= 0 && (k as usize) < in_frames {
                    acc += samples[k as usize * ch + c] * wt;
                }
            }
            out[o * ch + c] = acc;
        }
    }

    Ok(out)
}

/// Encodes interleaved `f32` audio into a standard 16-bit PCM RIFF/WAVE byte buffer.
pub(crate) fn encode_wav_pcm16(
    samples: &[f32],
    channels: u16,
    sample_rate: u32,
) -> Result<Vec<u8>> {
    let ch = usize::from(channels);
    if channels == 0 || sample_rate == 0 || !samples.len().is_multiple_of(ch) {
        return Err(SoundboardError::InvalidAudio(
            "invalid WAV encoding parameters".to_owned(),
        ));
    }
    let data_bytes = u32::try_from(samples.len() * 2)
        .map_err(|_| SoundboardError::InvalidAudio("WAV data exceeds 4 GiB RIFF limit".into()))?;
    let riff_size = data_bytes
        .checked_add(36)
        .ok_or_else(|| SoundboardError::InvalidAudio("WAV RIFF chunk overflow".into()))?;
    let byte_rate = sample_rate
        .saturating_mul(u32::from(channels))
        .saturating_mul(2);
    let block_align = channels.saturating_mul(2);

    let mut out = Vec::with_capacity(44 + samples.len() * 2);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());

    for &s in samples {
        let clamped = if s.is_finite() {
            s.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        let q = (clamped * 32767.0).round() as i16;
        out.extend_from_slice(&q.to_le_bytes());
    }
    Ok(out)
}

fn ms_to_max_frames(duration_ms: u64, sample_rate: u32) -> usize {
    let frames = (u128::from(duration_ms) * u128::from(sample_rate)).div_ceil(1_000);
    usize::try_from(frames).unwrap_or(usize::MAX)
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
