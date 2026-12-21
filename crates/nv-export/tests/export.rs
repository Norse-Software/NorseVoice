//! Phase 10 and 11 criteria from our design notes.
//!
//! Test signals are generated here; nothing is read from fixtures.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use nv_export::loudness::measure;
use nv_export::*;
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;

/// A fresh scratch directory under the target dir.
fn scratch(name: &str) -> PathBuf {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("nv-export-{name}"));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0
    }
}

/// Pink noise (Paul Kellet's filter), independent per channel, set to -30 LUFS.
fn pink_at_minus_30(rate: u32, channels: u16, secs: f64) -> Audio {
    let frames = (rate as f64 * secs) as usize;
    let mut samples = vec![0f32; frames * channels as usize];
    for c in 0..channels as usize {
        let mut r = Rng(0x1234_5678_9abc_def0 + c as u64 * 7919);
        let (mut b0, mut b1, mut b2, mut b3, mut b4, mut b5, mut b6) =
            (0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
        for i in 0..frames {
            let w = r.next();
            b0 = 0.99886 * b0 + w * 0.0555179;
            b1 = 0.99332 * b1 + w * 0.0750759;
            b2 = 0.96900 * b2 + w * 0.1538520;
            b3 = 0.86650 * b3 + w * 0.3104856;
            b4 = 0.55000 * b4 + w * 0.5329522;
            b5 = -0.7616 * b5 - w * 0.0168980;
            let p = b0 + b1 + b2 + b3 + b4 + b5 + b6 + w * 0.5362;
            b6 = w * 0.115926;
            samples[i * channels as usize + c] = (p * 0.11) as f32;
        }
    }
    let mut a = Audio::new(rate, channels, samples).unwrap();
    let m = measure(&a).unwrap();
    let g = 10f64.powf((-30.0 - m.lufs) / 20.0) as f32;
    a.samples.iter_mut().for_each(|s| *s *= g);
    let m = measure(&a).unwrap();
    assert!((m.lufs + 30.0).abs() < 0.05, "source at {}", m.lufs);
    a
}

fn decode(path: &Path) -> Audio {
    let file = Box::new(File::open(path).unwrap());
    let mss = MediaSourceStream::new(file, Default::default());
    let mut hint = Hint::new();
    if let Some(e) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(e);
    }
    let mut format = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .unwrap_or_else(|e| panic!("probe {}: {e}", path.display()));
    let track = format.default_track(TrackType::Audio).unwrap();
    let id = track.id;
    let mut dec = symphonia::default::get_codecs()
        .make_audio_decoder(
            track.codec_params.as_ref().unwrap().audio().unwrap(),
            &AudioDecoderOptions::default(),
        )
        .unwrap();
    let mut out: Vec<f32> = Vec::new();
    let (mut rate, mut ch) = (0, 0);
    let mut tmp: Vec<f32> = Vec::new();
    while let Some(p) = format.next_packet().unwrap() {
        if p.track_id != id {
            continue;
        }
        match dec.decode(&p) {
            Ok(buf) => {
                rate = buf.spec().rate();
                ch = buf.spec().channels().count() as u16;
                tmp.resize(buf.samples_interleaved(), 0.0);
                buf.copy_to_slice_interleaved(&mut tmp);
                out.extend_from_slice(&tmp);
            }
            Err(SymError::DecodeError(_)) => {}
            Err(e) => panic!("decode {}: {e}", path.display()),
        }
    }
    Audio::new(rate, ch, out).unwrap()
}

/// Decode Ogg Opus with libopus: drops the pre-skip and trims to the final granule.
fn decode_opus(path: &Path) -> Audio {
    use ogg::reading::PacketReader;
    let mut r = PacketReader::new(File::open(path).unwrap());
    let head = r.read_packet_expected().unwrap();
    assert_eq!(&head.data[0..8], b"OpusHead");
    let ch = head.data[9] as usize;
    let pre_skip = u16::from_le_bytes([head.data[10], head.data[11]]) as usize;
    let tags = r.read_packet_expected().unwrap();
    assert_eq!(&tags.data[0..8], b"OpusTags");
    let mut dec = opus::Decoder::new(
        48_000,
        if ch == 1 {
            opus::Channels::Mono
        } else {
            opus::Channels::Stereo
        },
    )
    .unwrap();
    let mut all = Vec::new();
    let mut last_granule = 0u64;
    let mut buf = vec![0f32; 5760 * ch];
    while let Some(p) = r.read_packet().unwrap() {
        let n = dec.decode_float(&p.data, &mut buf, false).unwrap();
        all.extend_from_slice(&buf[..n * ch]);
        last_granule = p.absgp_page();
    }
    let total = last_granule as usize - pre_skip;
    let mut s = all.split_off(pre_skip * ch);
    s.truncate(total * ch);
    Audio::new(48_000, ch as u16, s).unwrap()
}

fn run(audio: &Audio, settings: &ExportSettings, out: &Path) -> ExportOutcome {
    export(
        audio,
        settings,
        out,
        &Capabilities::default(),
        true,
        &mut Control::none(),
    )
    .unwrap()
}

fn lossless(format: Format) -> ExportSettings {
    ExportSettings {
        format,
        sample_rate: None,
        channels: ChannelMode::AsSource,
        loudness: None,
    }
}

#[test]
fn pink_noise_normalises_to_podcast_target_with_headroom() {
    let dir = scratch("normalise");
    for (ch, target) in [(2u16, -16.0), (1, -19.0)] {
        let src = pink_at_minus_30(48_000, ch, 20.0);
        let s = ExportSettings {
            loudness: Some(LoudnessTarget::PODCAST),
            ..lossless(Format::Wav(PcmDepth::Float32))
        };
        let out = dir.join(format!("n{ch}.wav"));
        let o = run(&src, &s, &out);
        let rep = o.loudness.unwrap();
        assert!(rep.meets_target, "{rep:?}");
        assert!((rep.measured_lufs + 30.0).abs() < 0.1);
        assert!((rep.target_lufs - target).abs() < 1e-9);
        assert!((rep.change_db - (target + 30.0)).abs() < 0.2, "{rep:?}");
        // Check the file itself, not just the report.
        let back = Audio::read_wav(&out).unwrap();
        let m = measure(&back).unwrap();
        assert!((m.lufs - target).abs() <= 0.5, "got {} LUFS", m.lufs);
        assert!(
            m.true_peak_dbtp <= -1.0 + 0.01,
            "got {} dBTP",
            m.true_peak_dbtp
        );
    }
}

#[test]
fn peaky_signal_is_limited_to_the_ceiling() {
    // Quiet noise with sparse loud clicks: reaching -16 LUFS would clip without a limiter.
    let mut a = pink_at_minus_30(48_000, 1, 10.0);
    for i in (0..a.samples.len()).step_by(24_000) {
        a.samples[i] = 0.6;
    }
    let mut copy = a.clone();
    let rep = loudness::normalise(&mut copy, &LoudnessTarget::PODCAST, &mut |_| Ok(())).unwrap();
    let m = measure(&copy).unwrap();
    assert!(m.true_peak_dbtp <= -1.0 + 0.01, "{m:?} {rep:?}");
    assert!(rep.limited, "{rep:?}");
}

#[test]
fn flac_decodes_bit_identical() {
    let dir = scratch("flac");
    // Source is exactly 24-bit values so the round trip is exact.
    let mut src = pink_at_minus_30(48_000, 2, 10.0);
    for s in src.samples.iter_mut() {
        *s = (*s * 8_388_608.0).round() / 8_388_608.0;
    }
    let out = dir.join("a.flac");
    run(&src, &lossless(Format::Flac { bits: 24 }), &out);
    let back = decode(&out);
    assert_eq!(back.channels, 2);
    assert_eq!(back.sample_rate, 48_000);
    assert_eq!(back.samples.len(), src.samples.len());
    let bad = back
        .samples
        .iter()
        .zip(&src.samples)
        .position(|(a, b)| a != b);
    assert!(
        bad.is_none(),
        "FLAC output is not bit identical at {bad:?}: {:?} vs {:?}",
        bad.map(|i| back.samples[i]),
        bad.map(|i| src.samples[i])
    );
    // The embedded MD5 also checks out in the encoder's own decoder.
    let d = libflac_rs::decode(&std::fs::read(&out).unwrap()).unwrap();
    assert!(d.md5_ok);
    assert!(
        d.interleaved
            .iter()
            .zip(&src.samples)
            .all(|(i, f)| *i as f32 == f * 8_388_608.0)
    );
}

#[test]
fn aiff_caf_and_wav_read_back() {
    let dir = scratch("pcm");
    let src = pink_at_minus_30(44_100, 2, 5.0);
    for (name, fmt, tol) in [
        ("a.aiff", Format::Aiff(PcmDepth::Int24), 1.5 / 8_388_608.0),
        ("b.aiff", Format::Aiff(PcmDepth::Int16), 2.0 / 32768.0),
        ("c.caf", Format::Caf(PcmDepth::Int24), 1.5 / 8_388_608.0),
        ("d.caf", Format::Caf(PcmDepth::Float32), 0.0),
        ("e.wav", Format::Wav(PcmDepth::Int16), 2.0 / 32768.0),
        ("f.wav", Format::Bwf(PcmDepth::Int24), 1.5 / 8_388_608.0),
        ("g.wav", Format::Wav(PcmDepth::Float32), 0.0),
    ] {
        let out = dir.join(name);
        run(&src, &lossless(fmt), &out);
        let back = decode(&out);
        assert_eq!(back.channels, 2, "{name}");
        assert_eq!(back.sample_rate, 44_100, "{name}");
        assert_eq!(back.samples.len(), src.samples.len(), "{name}");
        let worst = back
            .samples
            .iter()
            .zip(&src.samples)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(worst <= tol as f32, "{name}: worst error {worst}");
        if name.ends_with(".wav") {
            // Our own reader agrees too (and skips the bext chunk).
            let ours = Audio::read_wav(&out).unwrap();
            assert_eq!(ours.samples.len(), src.samples.len(), "{name}");
        }
    }
}

#[test]
fn alac_in_caf_decodes_to_the_16_bit_source() {
    let dir = scratch("alac");
    let mut src = pink_at_minus_30(48_000, 2, 5.0);
    for s in src.samples.iter_mut() {
        *s = (*s * 32768.0).round() / 32768.0;
    }
    let out = dir.join("a.caf");
    run(&src, &lossless(Format::Alac), &out);
    let back = decode(&out);
    assert_eq!(back.channels, 2);
    assert_eq!(back.samples.len(), src.samples.len());
    assert!(
        back.samples
            .iter()
            .zip(&src.samples)
            .all(|(a, b)| (a - b).abs() < 1e-6),
        "ALAC round trip differs"
    );
}

/// Length within `frames` of the source, channel count and loudness within 1 LU.
fn check_lossy(
    name: &str,
    back: &Audio,
    src_frames_at_rate: usize,
    ch: u16,
    lufs: f64,
    tol: usize,
) {
    assert_eq!(back.channels, ch, "{name} channels");
    let d = back.frames() as i64 - src_frames_at_rate as i64;
    assert!(
        d.unsigned_abs() as usize <= tol,
        "{name}: {} frames, expected {} (+/-{tol})",
        back.frames(),
        src_frames_at_rate
    );
    let m = measure(back).unwrap();
    assert!(
        (m.lufs - lufs).abs() <= 1.0,
        "{name}: {} LUFS, wanted {lufs}",
        m.lufs
    );
}

#[test]
fn lossy_formats_keep_length_channels_and_loudness() {
    let dir = scratch("lossy");
    let secs = 12.0;
    let stereo = pink_at_minus_30(48_000, 2, secs);
    let frames = stereo.frames();
    let mk = |format, channels| ExportSettings {
        format,
        sample_rate: Some(48_000),
        channels,
        loudness: Some(LoudnessTarget::PODCAST),
    };

    // MP3 mono, the podcast preset.
    let p = preset_by_id("podcast-mp3-128-mono").unwrap();
    let out = dir.join("m.mp3");
    let o = run(&stereo, &p.settings, &out);
    assert!(o.loudness.unwrap().meets_target);
    check_lossy("mp3 mono", &decode(&out), frames, 1, -19.0, 1);

    // MP3 stereo.
    let out = dir.join("s.mp3");
    run(
        &stereo,
        &preset_by_id("podcast-mp3-192-stereo").unwrap().settings,
        &out,
    );
    check_lossy("mp3 stereo", &decode(&out), frames, 2, -16.0, 1);

    // Opus mono and stereo (decoded with libopus).
    let out = dir.join("m.opus");
    run(
        &stereo,
        &preset_by_id("podcast-opus-64").unwrap().settings,
        &out,
    );
    check_lossy("opus mono", &decode_opus(&out), frames, 1, -19.0, 1);
    let out = dir.join("s.opus");
    run(
        &stereo,
        &mk(Format::Opus { kbps: 96 }, ChannelMode::Stereo),
        &out,
    );
    check_lossy("opus stereo", &decode_opus(&out), frames, 2, -16.0, 1);

    // Vorbis mono and stereo.
    let out = dir.join("m.ogg");
    run(
        &stereo,
        &preset_by_id("podcast-vorbis-96").unwrap().settings,
        &out,
    );
    check_lossy("vorbis mono", &decode(&out), frames, 1, -19.0, 1);
    let out = dir.join("s.ogg");
    run(
        &stereo,
        &mk(Format::Vorbis { kbps: 128 }, ChannelMode::Stereo),
        &out,
    );
    check_lossy("vorbis stereo", &decode(&out), frames, 2, -16.0, 1);
}

#[test]
fn small_file_preset_makes_a_small_mono_opus_from_stereo() {
    let p = preset_by_id(SMALL_FILE_ID).expect("small file preset");
    assert_eq!(p.name, "Small file: Opus for speech");
    assert_eq!(p.settings.format, Format::Opus { kbps: 32 });
    assert_eq!(p.settings.channels, ChannelMode::Mono);
    assert_eq!(p.settings.loudness, Some(LoudnessTarget::PODCAST));
    assert!(!p.per_track && !p.needs_ffmpeg());
    // It is listed without ffmpeg, and its settings read as a speech preset.
    assert!(
        available_presets(&Capabilities::default())
            .iter()
            .any(|a| a.id == SMALL_FILE_ID)
    );
    let d = p.details();
    assert!(
        d.iter()
            .any(|s| s.label == "Bitrate" && s.value == "32 kbps")
    );
    assert!(d.iter().any(|s| s.label == "Channels" && s.value == "Mono"));

    let dir = scratch("small-file");
    let secs = 60.0;
    let src = pink_at_minus_30(44_100, 2, secs);
    let out = dir.join("small.opus");
    run(&src, &p.settings, &out);
    let back = decode_opus(&out);
    check_lossy("small file", &back, 60 * 48_000, 1, -19.0, 1);
    // About bitrate x length: 32 kbps for a minute is 240 kB. The encoder is variable-rate,
    // so allow a margin; a far larger file would mean the bitrate was not honoured.
    let size = std::fs::metadata(&out).unwrap().len() as f64;
    let expected = 32_000.0 * secs / 8.0;
    assert!(
        size > expected * 0.7 && size < expected * 1.3,
        "{size} bytes, expected about {expected}"
    );
    eprintln!("small file, 1 minute: {size} bytes");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn opus_from_44k1_resamples_and_keeps_duration() {
    let dir = scratch("opus44");
    let src = pink_at_minus_30(44_100, 1, 8.0);
    let out = dir.join("a.opus");
    let s = ExportSettings {
        format: Format::Opus { kbps: 64 },
        sample_rate: None,
        channels: ChannelMode::AsSource,
        loudness: Some(LoudnessTarget::PODCAST),
    };
    run(&src, &s, &out);
    let back = decode_opus(&out);
    check_lossy("opus 44.1k", &back, 8 * 48_000, 1, -19.0, 1);
}

#[test]
fn presets_have_stable_ids_names_and_settings() {
    let all = all_presets();
    let ids: Vec<_> = all.iter().map(|p| p.id).collect();
    for id in [
        "podcast-mp3-128-mono",
        "podcast-mp3-192-stereo",
        "podcast-opus-64",
        "small-opus-speech-32",
        "archive-flac",
        "broadcast-wav-r128",
        "editing-wav-per-track",
        "apple-alac",
        "apple-aac-128",
        "youtube-voice-wav",
        "youtube-finished-wav",
    ] {
        assert!(ids.contains(&id), "missing {id}");
    }
    let mut sorted = ids.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), ids.len(), "ids are unique");
    let p = preset_by_id("podcast-mp3-128-mono").unwrap();
    assert_eq!(p.name, "Podcast: MP3 128 kbps mono");
    let d = p.details();
    assert!(
        d.iter()
            .any(|s| s.label == "Bitrate" && s.value == "128 kbps")
    );
    assert!(d.iter().any(|s| s.label == "Channels" && s.value == "Mono"));
    assert!(
        d.iter()
            .any(|s| s.label == "Loudness" && s.value.starts_with("-19 LUFS"))
    );
    assert_eq!(
        preset_by_id("archive-flac").unwrap().settings.loudness,
        None
    );
}

#[test]
fn cancel_leaves_no_file_and_progress_is_rate_limited() {
    let dir = scratch("cancel");
    let src = pink_at_minus_30(48_000, 2, 30.0);
    let out = dir.join("c.mp3");
    let s = preset_by_id("podcast-mp3-192-stereo").unwrap().settings;

    // Cancel from inside the progress callback, as a UI thread would from elsewhere.
    let token = CancelToken::new();
    let t2 = token.clone();
    let seen: Arc<Mutex<Vec<Progress>>> = Arc::default();
    let s2 = seen.clone();
    let mut ctl = Control::new(
        token,
        Some(Box::new(move |p| {
            s2.lock().unwrap().push(p);
            if p.stage == Stage::Encoding && p.fraction > 0.5 {
                t2.cancel();
            }
        })),
    );
    let r = export(&src, &s, &out, &Capabilities::default(), false, &mut ctl);
    assert!(matches!(r, Err(ExportError::Cancelled)), "{r:?}");
    assert!(!out.exists());
    assert!(!dir.join("c.mp3.part").exists());

    // A normal run reports increasing progress and ends at 1.0.
    let seen: Arc<Mutex<Vec<Progress>>> = Arc::default();
    let s2 = seen.clone();
    let mut ctl = Control::new(
        CancelToken::new(),
        Some(Box::new(move |p| s2.lock().unwrap().push(p))),
    );
    let short = pink_at_minus_30(48_000, 1, 2.0);
    export(&short, &s, &out, &Capabilities::default(), false, &mut ctl).unwrap();
    let v = seen.lock().unwrap();
    assert!(v.len() >= 2);
    assert!(v.windows(2).all(|w| w[0].fraction <= w[1].fraction));
    assert_eq!(v.last().unwrap().fraction, 1.0);

    // Existing files are not overwritten unless asked.
    let r = export(
        &short,
        &s,
        &out,
        &Capabilities::default(),
        false,
        &mut Control::none(),
    );
    assert!(matches!(r, Err(ExportError::AlreadyExists(_))));
}

fn fake_ffmpeg(dir: &Path, lists_aac: bool) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let list = if lists_aac {
        " A....D aac                  AAC (Advanced Audio Coding)\n"
    } else {
        " A....D libmp3lame            libmp3lame MP3\n"
    };
    // With `-encoders` print the list; otherwise copy stdin to the last argument.
    let script = format!(
        "#!/bin/sh\nfor a; do last=$a; done\nfor a; do if [ \"$a\" = -encoders ]; then\ncat <<'EOF'\nEncoders:\n V..... = Video\n ------\n{list}EOF\nexit 0; fi; done\ncat > \"$last\"\n"
    );
    let p = bin.join("ffmpeg");
    std::fs::write(&p, script).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

#[test]
fn aac_preset_shows_or_hides_with_ffmpeg_in_path() {
    let dir = scratch("aac");
    let with = dir.join("with");
    let without = dir.join("without");
    let none = dir.join("none");
    std::fs::create_dir_all(&none).unwrap();
    let bin_with = fake_ffmpeg(&with, true);
    let bin_without = fake_ffmpeg(&without, false);

    let has_aac = |path: &Path| {
        let caps = Capabilities::detect_in(path.as_os_str());
        (
            caps.clone(),
            available_presets(&caps)
                .iter()
                .any(|p| p.id == "apple-aac-128"),
        )
    };
    let (caps, shown) = has_aac(&bin_with);
    assert!(shown && caps.aac());
    let (caps_no, shown) = has_aac(&bin_without);
    assert!(!shown && !caps_no.aac());
    let (_, shown) = has_aac(&none);
    assert!(!shown);
    // The other presets are still there.
    assert!(
        available_presets(&caps_no)
            .iter()
            .any(|p| p.id == "podcast-mp3-128-mono")
    );

    // Without ffmpeg, AAC refuses to run.
    let src = pink_at_minus_30(48_000, 1, 1.0);
    let aac = preset_by_id("apple-aac-128").unwrap();
    let r = export(
        &src,
        &aac.settings,
        &dir.join("x.m4a"),
        &caps_no,
        true,
        &mut Control::none(),
    );
    assert!(matches!(r, Err(ExportError::FfmpegMissing)));
    assert!(!dir.join("x.m4a").exists());

    // With the fake, the audio arrives on stdin as f32le and lands in the output file.
    let out = dir.join("y.m4a");
    let o = export(&src, &aac.settings, &out, &caps, true, &mut Control::none()).unwrap();
    assert_eq!(o.bytes as usize, src.samples.len() * 4);

    // The real ffmpeg, if this machine has one with AAC.
    if let Some(real) = Capabilities::detect().ffmpeg {
        let caps = Capabilities { ffmpeg: Some(real) };
        let src = pink_at_minus_30(48_000, 2, 8.0);
        let out = dir.join("real.m4a");
        export(&src, &aac.settings, &out, &caps, true, &mut Control::none()).unwrap();
        // AAC frames are 1024 samples; the decoder adds its priming frame.
        check_lossy("aac", &decode(&out), src.frames(), 2, -16.0, 2048);
    }
}

struct CleanDir {
    path: PathBuf,
    chmod_on_drop: Option<PathBuf>,
}

impl CleanDir {
    fn new(name: &str) -> Self {
        Self {
            path: scratch(name),
            chmod_on_drop: None,
        }
    }
}

impl Drop for CleanDir {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(p) = &self.chmod_on_drop {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755));
        }
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[test]
fn youtube_voice_presets_normalise_and_write_wav() {
    let dir = CleanDir::new("youtube-presets");

    let yt_edit = preset_by_id("youtube-voice-wav").unwrap();
    assert_eq!(yt_edit.name, "YouTube voice: WAV 24-bit mono (-16 LUFS)");
    assert_eq!(yt_edit.settings.format, Format::Wav(PcmDepth::Int24));
    assert_eq!(yt_edit.settings.sample_rate, Some(48_000));
    assert_eq!(yt_edit.settings.channels, ChannelMode::Mono);
    assert_eq!(
        yt_edit.settings.loudness,
        Some(LoudnessTarget::YOUTUBE_VOICE)
    );
    let edit_details = yt_edit.details();
    assert!(
        edit_details
            .iter()
            .any(|s| s.label == "Loudness" && s.value == "-16 LUFS, at most -1 dBTP")
    );

    let yt_fin = preset_by_id("youtube-finished-wav").unwrap();
    assert_eq!(yt_fin.name, "YouTube voice: finished audio (-14 LUFS)");
    assert_eq!(yt_fin.settings.format, Format::Wav(PcmDepth::Int24));
    assert_eq!(yt_fin.settings.sample_rate, Some(48_000));
    assert_eq!(yt_fin.settings.channels, ChannelMode::AsSource);
    assert_eq!(
        yt_fin.settings.loudness,
        Some(LoudnessTarget::YOUTUBE_FINISHED)
    );
    let fin_details = yt_fin.details();
    assert!(
        fin_details
            .iter()
            .any(|s| s.label == "Loudness" && s.value == "-14 LUFS, at most -1 dBTP")
    );

    // Export stereo 44.1 kHz input through both presets and verify output files.
    let src = pink_at_minus_30(44_100, 2, 10.0);

    let out_edit = dir.path.join("yt-edit.wav");
    let res_edit = run(&src, &yt_edit.settings, &out_edit);
    assert_eq!(res_edit.channels, 1);
    assert_eq!(res_edit.sample_rate, 48_000);
    let rep_edit = res_edit.loudness.unwrap();
    assert!(rep_edit.meets_target, "{rep_edit:?}");
    assert!((rep_edit.target_lufs + 16.0).abs() < 1e-9);
    let back_edit = Audio::read_wav(&out_edit).unwrap();
    let m_edit = measure(&back_edit).unwrap();
    assert!(
        (m_edit.lufs + 16.0).abs() <= 0.5,
        "got {} LUFS",
        m_edit.lufs
    );
    assert!(m_edit.true_peak_dbtp <= -1.0 + 0.01);

    let out_fin = dir.path.join("yt-finished.wav");
    let res_fin = run(&src, &yt_fin.settings, &out_fin);
    assert_eq!(res_fin.channels, 2);
    assert_eq!(res_fin.sample_rate, 48_000);
    let rep_fin = res_fin.loudness.unwrap();
    assert!(rep_fin.meets_target, "{rep_fin:?}");
    assert!((rep_fin.target_lufs + 14.0).abs() < 1e-9);
    let back_fin = Audio::read_wav(&out_fin).unwrap();
    let m_fin = measure(&back_fin).unwrap();
    assert!((m_fin.lufs + 14.0).abs() <= 0.5, "got {} LUFS", m_fin.lufs);
    assert!(m_fin.true_peak_dbtp <= -1.0 + 0.01);
}

#[test]
fn resolve_unique_path_numbers_collisions_cleanly() {
    let dir = CleanDir::new("collisions");

    // Non-existent path is kept as-is.
    let fresh = dir.path.join("episode.wav");
    assert_eq!(resolve_unique_path(&fresh), fresh);

    // Existing file gets " (2)" before extension.
    std::fs::write(&fresh, b"").unwrap();
    let second = dir.path.join("episode (2).wav");
    assert_eq!(resolve_unique_path(&fresh), second);

    // Existing "(2)" moves on to "(3)".
    std::fs::write(&second, b"").unwrap();
    let third = dir.path.join("episode (3).wav");
    assert_eq!(resolve_unique_path(&fresh), third);

    // A gap at "(2)" is reused first.
    std::fs::remove_file(&second).unwrap();
    assert_eq!(resolve_unique_path(&fresh), second);

    // Multiple dots in stem keep the final extension at the end.
    let multidot = dir.path.join("Take 1.5.wav");
    std::fs::write(&multidot, b"").unwrap();
    assert_eq!(
        resolve_unique_path(&multidot),
        dir.path.join("Take 1.5 (2).wav")
    );

    // File without an extension appends " (2)" at the end.
    let no_ext = dir.path.join("episode");
    std::fs::write(&no_ext, b"").unwrap();
    assert_eq!(resolve_unique_path(&no_ext), dir.path.join("episode (2)"));

    // Dotfiles with and without extension.
    let dot_only = dir.path.join(".hidden");
    std::fs::write(&dot_only, b"").unwrap();
    assert_eq!(resolve_unique_path(&dot_only), dir.path.join(".hidden (2)"));
    let dot_ext = dir.path.join(".hidden.wav");
    std::fs::write(&dot_ext, b"").unwrap();
    assert_eq!(
        resolve_unique_path(&dot_ext),
        dir.path.join(".hidden (2).wav")
    );

    // Broken symlink still counts as colliding so we do not clobber or fail later.
    #[cfg(unix)]
    {
        let link = dir.path.join("dangling.wav");
        std::os::unix::fs::symlink(dir.path.join("does-not-exist"), &link).unwrap();
        assert_eq!(
            resolve_unique_path(&link),
            dir.path.join("dangling (2).wav")
        );
    }
}

#[test]
fn check_dir_writable_and_export_reject_missing_or_unwritable_dirs() {
    let mut dir = CleanDir::new("writable");

    // Writable directory passes and leaves no probe files behind.
    check_dir_writable(&dir.path).unwrap();
    assert_eq!(std::fs::read_dir(&dir.path).unwrap().count(), 0);

    // Missing directory fails with NotWritable.
    let missing = dir.path.join("no-such-folder");
    let err = check_dir_writable(&missing).unwrap_err();
    assert!(matches!(err, ExportError::NotWritable { .. }), "{err:?}");
    assert!(err.to_string().contains("cannot write to"), "{err}");

    // Regular file passed as directory fails with NotWritable.
    let file_path = dir.path.join("not-a-dir");
    std::fs::write(&file_path, b"x").unwrap();
    let err = check_dir_writable(&file_path).unwrap_err();
    assert!(matches!(err, ExportError::NotWritable { .. }), "{err:?}");

    // Export into a missing directory fails immediately before encoding.
    let src = Audio::new(48_000, 1, vec![0.1; 4800]).unwrap();
    let s = lossless(Format::Wav(PcmDepth::Int24));
    let err = export(
        &src,
        &s,
        &missing.join("out.wav"),
        &Capabilities::default(),
        false,
        &mut Control::none(),
    )
    .unwrap_err();
    assert!(matches!(err, ExportError::NotWritable { .. }), "{err:?}");

    // Read-only directory (mode 0555) is rejected when not running as root.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let ro = dir.path.join("readonly");
        std::fs::create_dir(&ro).unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
        dir.chmod_on_drop = Some(ro.clone());
        // Probe whether the process actually lacks write permission (false when uid == 0).
        let can_bypass = std::fs::write(ro.join("root-check"), b"").is_ok();
        if !can_bypass {
            let err = check_dir_writable(&ro).unwrap_err();
            assert!(matches!(err, ExportError::NotWritable { .. }), "{err:?}");
            let err = export(
                &src,
                &s,
                &ro.join("out.wav"),
                &Capabilities::default(),
                false,
                &mut Control::none(),
            )
            .unwrap_err();
            assert!(matches!(err, ExportError::NotWritable { .. }), "{err:?}");
            assert!(!ro.join("out.wav.part").exists());
        }
    }
}

#[test]
fn crossfade_join_is_continuous_and_equal_power() {
    assert_eq!(crossfade_frames(48_000, DEFAULT_CUT_FADE_MS), 480);
    assert_eq!(crossfade_frames(44_100, 10.0), 441);
    assert_eq!(crossfade_frames(48_000, 0.0), 0);
    assert_eq!(crossfade_frames(48_000, -5.0), 0);

    // Join two stereo segments with an opposite-polarity step (+0.5 -> -0.5).
    // With 5 ms handles on each side (1240 + 1240 frames) and 10 ms crossfade (480 frames),
    // the output is 2000 frames and has no step/click anywhere.
    let left = Audio::new(48_000, 2, vec![0.5; 1240 * 2]).unwrap();
    let right = Audio::new(48_000, 2, vec![-0.5; 1240 * 2]).unwrap();
    let joined = crossfade_join(&[&left, &right], DEFAULT_CUT_FADE_MS).unwrap();
    assert_eq!(joined.frames(), 2000);
    assert_eq!(joined.channels, 2);

    // Check continuity per channel across the entire buffer (without fade, step would be 1.0).
    for c in 0..2 {
        let mut max_step = 0.0f32;
        for f in 1..joined.frames() {
            let step = (joined.samples[f * 2 + c] - joined.samples[(f - 1) * 2 + c]).abs();
            max_step = max_step.max(step);
        }
        assert!(max_step < 0.005, "channel {c} step too large: {max_step}");
    }
    assert!((joined.samples[0] - 0.5).abs() < 1e-6);
    assert!((joined.samples[joined.samples.len() - 1] + 0.5).abs() < 1e-6);

    // Verify equal-power property: two orthogonal unit-RMS signals maintain constant power.
    let f1: Vec<f32> = (0..1000)
        .map(|i| (2.0 * std::f64::consts::PI * 500.0 * i as f64 / 48_000.0).sin() as f32)
        .collect();
    let f2: Vec<f32> = (0..1000)
        .map(|i| (2.0 * std::f64::consts::PI * 2000.0 * i as f64 / 48_000.0).sin() as f32)
        .collect();
    let s1 = Audio::new(48_000, 1, f1).unwrap();
    let s2 = Audio::new(48_000, 1, f2).unwrap();
    let eq = crossfade_join(&[&s1, &s2], DEFAULT_CUT_FADE_MS).unwrap();
    assert_eq!(eq.frames(), 2000 - 480);
    let mid_rms = (eq.samples[520..1000]
        .iter()
        .map(|&x| (x as f64).powi(2))
        .sum::<f64>()
        / 480.0)
        .sqrt();
    assert!(
        (mid_rms - std::f64::consts::FRAC_1_SQRT_2).abs() < 0.03,
        "equal-power RMS at overlap was {mid_rms}"
    );

    // Format mismatch fails clearly; short segments clamp safely without panicking.
    let wrong_rate = Audio::new(44_100, 2, vec![0.0; 100]).unwrap();
    assert!(matches!(
        crossfade_join(&[&left, &wrong_rate], DEFAULT_CUT_FADE_MS),
        Err(ExportError::InvalidInput(_))
    ));
    let tiny_a = Audio::new(48_000, 1, vec![0.4; 50]).unwrap();
    let tiny_b = Audio::new(48_000, 1, vec![-0.4; 50]).unwrap();
    let tiny_joined = crossfade_join(&[&tiny_a, &tiny_b], DEFAULT_CUT_FADE_MS).unwrap();
    assert_eq!(tiny_joined.frames(), 50);
}

#[test]
fn fade_cut_boundaries_removes_steps_without_changing_length() {
    // Assembled mono 48 kHz buffer with a full-polarity step (+0.6 -> -0.6) at frame 24_000
    // and another closely spaced boundary at frame 24_100 (< 10 ms apart).
    let mut samples = vec![0.6f32; 48_000];
    for s in &mut samples[24_000..] {
        *s = -0.6;
    }
    let mut audio = Audio::new(48_000, 1, samples).unwrap();
    let orig_frames = audio.frames();

    fade_cut_boundaries(
        &mut audio,
        &[0, 24_000, 24_000, 48_000],
        DEFAULT_CUT_FADE_MS,
    );
    assert_eq!(audio.frames(), orig_frames);

    // At the cut boundary (23_999 -> 24_000), both sides meet smoothly at 0.0.
    assert!(audio.samples[23_999].abs() < 1e-6);
    assert!(audio.samples[24_000].abs() < 1e-6);
    let max_step = audio
        .samples
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0f32, f32::max);
    assert!(max_step < 0.01, "step at boundary too large: {max_step}");

    // Samples outside the +/- 5 ms (240 frame) window are untouched.
    assert_eq!(audio.samples[23_759], 0.6);
    assert_eq!(audio.samples[24_240], -0.6);

    // Closely spaced cuts do not panic or exceed +/-1.0.
    fade_cut_boundaries(&mut audio, &[24_050], DEFAULT_CUT_FADE_MS);
    assert!(
        audio
            .samples
            .iter()
            .all(|s| s.is_finite() && s.abs() <= 0.61)
    );
}

#[test]
fn resolve_batch_paths_handles_pure_disk_and_intra_batch_collisions() {
    use std::collections::BTreeSet;

    let empty_existing: BTreeSet<PathBuf> = BTreeSet::new();

    // Empty batch returns empty vec.
    let empty_in: Vec<PathBuf> = Vec::new();
    assert!(
        resolve_batch_paths(&empty_in, &empty_existing, ConflictPolicy::Unique)
            .unwrap()
            .is_empty()
    );

    // Duplicate part/track names within one batch resolve deterministically.
    let planned = vec![
        PathBuf::from("/out/Chorus.wav"),
        PathBuf::from("/out/Chorus.wav"),
        PathBuf::from("/out/Chorus (2).wav"),
        PathBuf::from("/out/Chorus.wav"),
        PathBuf::from("/out/Outro.wav"),
    ];
    let resolved = resolve_batch_paths(&planned, &empty_existing, ConflictPolicy::Unique).unwrap();
    assert_eq!(
        resolved,
        vec![
            PathBuf::from("/out/Chorus.wav"),
            PathBuf::from("/out/Chorus (2).wav"),
            PathBuf::from("/out/Chorus (2) (2).wav"),
            PathBuf::from("/out/Chorus (3).wav"),
            PathBuf::from("/out/Outro.wav"),
        ]
    );
    // Zero collisions in output.
    let unique_count = resolved.iter().collect::<BTreeSet<_>>().len();
    assert_eq!(unique_count, resolved.len());

    // Pre-existing files (including "(2)") are skipped cleanly.
    let existing: BTreeSet<PathBuf> = [
        PathBuf::from("/out/01 Intro.wav"),
        PathBuf::from("/out/01 Intro (2).wav"),
        PathBuf::from("/out/episode"),
        PathBuf::from("/out/.hidden"),
        PathBuf::from("/out/Take 1.5.wav"),
    ]
    .into_iter()
    .collect();
    let mixed = vec![
        PathBuf::from("/out/01 Intro.wav"),
        PathBuf::from("/out/01 Intro.wav"),
        PathBuf::from("/out/episode"),
        PathBuf::from("/out/.hidden"),
        PathBuf::from("/out/Take 1.5.wav"),
        PathBuf::from("/other/01 Intro.wav"),
    ];
    let resolved_mixed = resolve_batch_paths(&mixed, &existing, ConflictPolicy::Unique).unwrap();
    assert_eq!(
        resolved_mixed,
        vec![
            PathBuf::from("/out/01 Intro (3).wav"),
            PathBuf::from("/out/01 Intro (4).wav"),
            PathBuf::from("/out/episode (2)"),
            PathBuf::from("/out/.hidden (2)"),
            PathBuf::from("/out/Take 1.5 (2).wav"),
            PathBuf::from("/other/01 Intro.wav"),
        ]
    );
    assert_eq!(
        resolve_unique_path_against(Path::new("/out/01 Intro.wav"), &existing),
        PathBuf::from("/out/01 Intro (3).wav")
    );

    // ConflictPolicy::Fail rejects both disk collisions and intra-batch duplicates.
    let err_disk = resolve_batch_paths(
        &[PathBuf::from("/out/01 Intro.wav")],
        &existing,
        ConflictPolicy::Fail,
    )
    .unwrap_err();
    assert!(matches!(err_disk, ExportError::AlreadyExists(_)));

    let err_batch = resolve_batch_paths(
        &[
            PathBuf::from("/out/fresh.wav"),
            PathBuf::from("/out/fresh.wav"),
        ],
        &empty_existing,
        ConflictPolicy::Fail,
    )
    .unwrap_err();
    assert!(matches!(err_batch, ExportError::AlreadyExists(_)));

    // ConflictPolicy::Overwrite allows overwriting existing first occurrence,
    // while disambiguating duplicate names within the same batch against existing & batch.
    let overwrite_in = vec![
        PathBuf::from("/out/01 Intro.wav"),
        PathBuf::from("/out/01 Intro.wav"),
    ];
    let overwrite_out =
        resolve_batch_paths(&overwrite_in, &existing, ConflictPolicy::Overwrite).unwrap();
    assert_eq!(
        overwrite_out,
        vec![
            PathBuf::from("/out/01 Intro.wav"),
            PathBuf::from("/out/01 Intro (3).wav"),
        ]
    );

    // Empty / invalid path fails with InvalidInput.
    let bad = vec![PathBuf::from("")];
    assert!(matches!(
        resolve_batch_paths(&bad, &empty_existing, ConflictPolicy::Unique),
        Err(ExportError::InvalidInput(_))
    ));
}
