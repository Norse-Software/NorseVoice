//! Lossy encoders built in: MP3 (LAME), Opus in Ogg (libopus), Vorbis in Ogg.

use std::num::{NonZeroU8, NonZeroU32};

use crate::audio::Audio;
use crate::chapters::{ChapterMark, build_id3v2_chapters_tag};
use crate::control::Control;
use crate::error::ExportError;

fn codec<E: std::fmt::Debug>(what: &str, e: E) -> ExportError {
    ExportError::Codec(format!("{what}: {e:?}"))
}

/// Sample rates MP3 (MPEG 1, 2 and 2.5) can carry.
pub const MP3_RATES: [u32; 9] = [8000, 11025, 12000, 16000, 22050, 24000, 32000, 44100, 48000];

/// Sample rates libopus accepts.
pub const OPUS_RATES: [u32; 5] = [8000, 12000, 16000, 24000, 48000];

fn mp3_bitrate(kbps: u16) -> Result<mp3lame_encoder::Bitrate, ExportError> {
    use mp3lame_encoder::Bitrate as B;
    Ok(match kbps {
        8 => B::Kbps8,
        16 => B::Kbps16,
        24 => B::Kbps24,
        32 => B::Kbps32,
        40 => B::Kbps40,
        48 => B::Kbps48,
        64 => B::Kbps64,
        80 => B::Kbps80,
        96 => B::Kbps96,
        112 => B::Kbps112,
        128 => B::Kbps128,
        160 => B::Kbps160,
        192 => B::Kbps192,
        224 => B::Kbps224,
        256 => B::Kbps256,
        320 => B::Kbps320,
        _ => {
            return Err(ExportError::Unsupported(format!(
                "MP3 bitrate {kbps} kbps (use 8 to 320 in the standard steps)"
            )));
        }
    })
}

/// Encode to a complete MP3 file (CBR, with a LAME/Info tag so players can trim the
/// encoder delay). Input must be mono or stereo at one of [`MP3_RATES`].
pub fn encode_mp3(audio: &Audio, kbps: u16, ctl: &mut Control) -> Result<Vec<u8>, ExportError> {
    use mp3lame_encoder::{Builder, DualPcm, FlushNoGap, MonoPcm};
    if !MP3_RATES.contains(&audio.sample_rate) {
        return Err(ExportError::Unsupported(format!(
            "MP3 cannot use {} Hz",
            audio.sample_rate
        )));
    }
    if audio.channels > 2 {
        return Err(ExportError::Unsupported("MP3 is mono or stereo".into()));
    }
    let mut b = Builder::new().ok_or_else(|| ExportError::Codec("LAME did not start".into()))?;
    b.set_num_channels(audio.channels as u8)
        .map_err(|e| codec("lame channels", e))?;
    b.set_sample_rate(audio.sample_rate)
        .map_err(|e| codec("lame rate", e))?;
    b.set_brate(mp3_bitrate(kbps)?)
        .map_err(|e| codec("lame bitrate", e))?;
    b.set_mode(if audio.channels == 1 {
        mp3lame_encoder::Mode::Mono
    } else {
        mp3lame_encoder::Mode::JointStereo
    })
    .map_err(|e| codec("lame mode", e))?;
    b.set_quality(mp3lame_encoder::Quality::NearBest)
        .map_err(|e| codec("lame quality", e))?;
    b.set_to_write_vbr_tag(true)
        .map_err(|e| codec("lame tag", e))?;
    let mut enc = b.build().map_err(|e| codec("lame build", e))?;

    let frames = audio.frames();
    let chunk = 8192usize;
    let mut out: Vec<u8> = Vec::new();
    let mut start = 0;
    while start < frames {
        ctl.step(start as f32 / frames as f32)?;
        let n = chunk.min(frames - start);
        out.reserve(mp3lame_encoder::max_required_buffer_size(n));
        if audio.channels == 1 {
            let s = &audio.samples[start..start + n];
            enc.encode_to_vec(MonoPcm(s), &mut out)
                .map_err(|e| codec("lame encode", e))?;
        } else {
            let (mut l, mut r) = (Vec::with_capacity(n), Vec::with_capacity(n));
            for fr in audio.samples[start * 2..(start + n) * 2].as_chunks::<2>().0 {
                l.push(fr[0]);
                r.push(fr[1]);
            }
            enc.encode_to_vec(
                DualPcm {
                    left: &l,
                    right: &r,
                },
                &mut out,
            )
            .map_err(|e| codec("lame encode", e))?;
        }
        start += n;
    }
    out.reserve(7200);
    enc.flush_to_vec::<FlushNoGap>(&mut out)
        .map_err(|e| codec("lame flush", e))?;

    // LAME reserves the first frame for its tag; write the finished tag over it.
    let tag_size = enc.lame_tag_size();
    if tag_size > 0 {
        let mut tag = Vec::new();
        if enc.lame_tag_encode_to_vec(&mut tag).is_some() && tag.len() <= out.len() {
            let at = enc.id3v2_tag_size();
            if at + tag.len() <= out.len() {
                out[at..at + tag.len()].copy_from_slice(&tag);
            }
        }
    }
    Ok(out)
}

/// Encode to an MP3 file with an optional ID3v2.4 chapter tag (`CTOC` + `CHAP`) prepended.
pub fn encode_mp3_with_chapters(
    audio: &Audio,
    kbps: u16,
    chapters: &[ChapterMark],
    ctl: &mut Control,
) -> Result<Vec<u8>, ExportError> {
    let mp3 = encode_mp3(audio, kbps, ctl)?;
    if chapters.is_empty() {
        return Ok(mp3);
    }
    let tag = build_id3v2_chapters_tag(chapters);
    let mut out = Vec::with_capacity(tag.len() + mp3.len());
    out.extend_from_slice(&tag);
    out.extend_from_slice(&mp3);
    Ok(out)
}

/// Encode to an Ogg Opus file. Input must be mono or stereo at 48 kHz (the caller
/// resamples); the header still records the original rate if you pass it.
pub fn encode_opus(
    audio: &Audio,
    kbps: u16,
    original_rate: u32,
    ctl: &mut Control,
) -> Result<Vec<u8>, ExportError> {
    use ogg::writing::{PacketWriteEndInfo, PacketWriter};
    if audio.sample_rate != 48_000 {
        return Err(ExportError::Unsupported("Opus input must be 48 kHz".into()));
    }
    let channels = match audio.channels {
        1 => opus::Channels::Mono,
        2 => opus::Channels::Stereo,
        _ => {
            return Err(ExportError::Unsupported(
                "Opus here is mono or stereo".into(),
            ));
        }
    };
    let mut enc = opus::Encoder::new(48_000, channels, opus::Application::Audio)
        .map_err(|e| codec("opus", e))?;
    enc.set_bitrate(opus::Bitrate::Bits(kbps as i32 * 1000))
        .map_err(|e| codec("opus bitrate", e))?;
    let pre_skip = enc
        .get_lookahead()
        .map_err(|e| codec("opus lookahead", e))? as usize;

    const FRAME: usize = 960; // 20 ms
    let ch = audio.channels as usize;
    let frames = audio.frames();
    let total = frames + pre_skip;
    let packets = total.div_ceil(FRAME).max(1);

    let mut buf: Vec<u8> = Vec::new();
    let serial = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() ^ (d.as_secs() as u32))
        .unwrap_or(1);
    {
        let mut w = PacketWriter::new(&mut buf);
        let mut head = Vec::with_capacity(19);
        head.extend_from_slice(b"OpusHead");
        head.push(1);
        head.push(audio.channels as u8);
        head.extend_from_slice(&(pre_skip as u16).to_le_bytes());
        head.extend_from_slice(&original_rate.to_le_bytes());
        head.extend_from_slice(&0i16.to_le_bytes());
        head.push(0);
        w.write_packet(head, serial, PacketWriteEndInfo::EndPage, 0)
            .map_err(ExportError::Io)?;
        let vendor = b"Norse Voice (libopus)";
        let mut tags = Vec::new();
        tags.extend_from_slice(b"OpusTags");
        tags.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
        tags.extend_from_slice(vendor);
        tags.extend_from_slice(&0u32.to_le_bytes());
        w.write_packet(tags, serial, PacketWriteEndInfo::EndPage, 0)
            .map_err(ExportError::Io)?;

        let mut block = vec![0f32; FRAME * ch];
        for p in 0..packets {
            ctl.step(p as f32 / packets as f32)?;
            // The signal is delayed by pre_skip: the first pre_skip frames are zeros
            // and the tail is zero-padded.
            block.iter_mut().for_each(|s| *s = 0.0);
            for i in 0..FRAME {
                let pos = p * FRAME + i;
                if pos >= pre_skip && pos - pre_skip < frames {
                    let src = (pos - pre_skip) * ch;
                    block[i * ch..(i + 1) * ch].copy_from_slice(&audio.samples[src..src + ch]);
                }
            }
            let data = enc
                .encode_vec_float(&block, 4000)
                .map_err(|e| codec("opus encode", e))?;
            let last = p + 1 == packets;
            let granule = if last { total } else { (p + 1) * FRAME } as u64;
            let info = if last {
                PacketWriteEndInfo::EndStream
            } else {
                PacketWriteEndInfo::NormalPacket
            };
            w.write_packet(data, serial, info, granule)
                .map_err(ExportError::Io)?;
        }
    }
    Ok(buf)
}

/// Encode to an Ogg Vorbis file at an average bitrate.
pub fn encode_vorbis(audio: &Audio, kbps: u16, ctl: &mut Control) -> Result<Vec<u8>, ExportError> {
    use vorbis_rs::{VorbisBitrateManagementStrategy, VorbisEncoderBuilder};
    let rate = NonZeroU32::new(audio.sample_rate).expect("checked in Audio::new");
    let ch = NonZeroU8::new(audio.channels as u8)
        .ok_or_else(|| ExportError::InvalidInput("no channels".into()))?;
    if audio.channels > 8 {
        return Err(ExportError::Unsupported(
            "Vorbis export is up to 8 channels".into(),
        ));
    }
    let serial = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| (d.subsec_nanos() ^ (d.as_secs() as u32)) as i32 & 0x7fff_ffff)
        .unwrap_or(1);
    let mut sink: Vec<u8> = Vec::new();
    let mut builder = VorbisEncoderBuilder::new_with_serial(rate, ch, &mut sink, serial);
    builder.bitrate_management_strategy(VorbisBitrateManagementStrategy::Abr {
        average_bitrate: NonZeroU32::new(kbps as u32 * 1000)
            .ok_or_else(|| ExportError::InvalidInput("bitrate is zero".into()))?,
    });
    let mut enc = builder.build().map_err(|e| codec("vorbis", e))?;

    let n = audio.channels as usize;
    let frames = audio.frames();
    let block = 4096usize;
    let mut start = 0;
    while start < frames {
        ctl.step(start as f32 / frames as f32)?;
        let len = block.min(frames - start);
        let mut planar: Vec<Vec<f32>> = (0..n).map(|_| Vec::with_capacity(len)).collect();
        for fr in audio.samples[start * n..(start + len) * n].chunks_exact(n) {
            for (c, s) in fr.iter().enumerate() {
                planar[c].push(*s);
            }
        }
        enc.encode_audio_block(&planar)
            .map_err(|e| codec("vorbis encode", e))?;
        start += len;
    }
    enc.finish().map_err(|e| codec("vorbis finish", e))?;
    Ok(sink)
}
