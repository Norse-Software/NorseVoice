use nv_export::{
    Audio, Capabilities, ChannelMode, Control, ExportSettings, Format, PcmDepth, export,
};
use nv_soundboard::{
    Bank, BankStore, CHANNELS, ClipImportOptions, ClipStorage, DEFAULT_CEILING_DBTP,
    DEFAULT_TARGET_LUFS, DEFAULT_THUMB_POINTS, DecodeLimits, LoudnessBasis, MAX_THUMB_POINTS,
    SAMPLE_RATE, SoundboardError, WaveformThumb, create_default_board_with_test_tone, decode_bytes,
    decode_file, decode_file_with_limits, downmix_to_stereo, import_clip, resample,
    resample_to_48k, resolve_clip_path, sha256_bytes, sha256_file,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

static TEST_DIR_SEQ: AtomicU32 = AtomicU32::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let n = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "nv-soundboard-sb2-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn synth_sine_interleaved(
    sample_rate: u32,
    channels: u16,
    duration_ms: u64,
    freq_hz: f32,
    amp: f32,
) -> Vec<f32> {
    let frames = ((u128::from(sample_rate) * u128::from(duration_ms)) / 1_000) as usize;
    let mut out = Vec::with_capacity(frames * usize::from(channels));
    for i in 0..frames {
        let t = i as f32 / sample_rate as f32;
        let s = (2.0 * std::f32::consts::PI * freq_hz * t).sin() * amp;
        for _ in 0..channels {
            out.push(s);
        }
    }
    out
}

fn synth_pink_noise_stereo(sample_rate: u32, duration_ms: u64, amp: f32) -> Vec<f32> {
    let frames = ((u128::from(sample_rate) * u128::from(duration_ms)) / 1_000) as usize;
    let mut out = Vec::with_capacity(frames * 2);
    let mut state: u64 = 0x1234_5678_9abc_def0;
    let (mut b0, mut b1, mut b2) = (0.0f64, 0.0f64, 0.0f64);
    for _ in 0..frames {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        let u = ((state >> 32) as f64 / f64::from(u32::MAX)) * 2.0 - 1.0;
        b0 = 0.99765 * b0 + u * 0.0990460;
        b1 = 0.96300 * b1 + u * 0.2965164;
        b2 = 0.57000 * b2 + u * 1.0526913;
        let pink = ((b0 + b1 + b2 + u * 0.1848) * 0.18) as f32 * amp;
        let s = pink.clamp(-1.0, 1.0);
        out.push(s);
        out.push(s);
    }
    out
}

fn write_pcm16_wav(path: &Path, sample_rate: u32, channels: u16, samples: &[f32]) {
    let data_bytes = (samples.len() * 2) as u32;
    let riff_size = data_bytes + 36;
    let byte_rate = sample_rate * u32::from(channels) * 2;
    let block_align = channels * 2;
    let mut bytes = Vec::with_capacity(44 + samples.len() * 2);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&riff_size.to_le_bytes());
    bytes.extend_from_slice(b"WAVE");
    bytes.extend_from_slice(b"fmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&channels.to_le_bytes());
    bytes.extend_from_slice(&sample_rate.to_le_bytes());
    bytes.extend_from_slice(&byte_rate.to_le_bytes());
    bytes.extend_from_slice(&block_align.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples {
        let q = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        bytes.extend_from_slice(&q.to_le_bytes());
    }
    std::fs::write(path, bytes).unwrap();
}

fn write_float32_wav(path: &Path, sample_rate: u32, channels: u16, samples: &[f32]) {
    let data_bytes = (samples.len() * 4) as u32;
    let riff_size = data_bytes + 36;
    let byte_rate = sample_rate * u32::from(channels) * 4;
    let block_align = channels * 4;
    let mut bytes = Vec::with_capacity(44 + samples.len() * 4);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&riff_size.to_le_bytes());
    bytes.extend_from_slice(b"WAVE");
    bytes.extend_from_slice(b"fmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&3u16.to_le_bytes()); // IEEE float
    bytes.extend_from_slice(&channels.to_le_bytes());
    bytes.extend_from_slice(&sample_rate.to_le_bytes());
    bytes.extend_from_slice(&byte_rate.to_le_bytes());
    bytes.extend_from_slice(&block_align.to_le_bytes());
    bytes.extend_from_slice(&32u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples {
        bytes.extend_from_slice(&s.to_le_bytes());
    }
    std::fs::write(path, bytes).unwrap();
}

fn rms(samples: &[f32]) -> f64 {
    (samples.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / samples.len() as f64).sqrt()
}

#[test]
fn decodes_wav_flac_mp3_vorbis_opus_aiff_caf_alac_and_mono_downmix() {
    let tmp = TempDir::new("formats");
    let stereo_48k = synth_sine_interleaved(48_000, 2, 1_000, 440.0, 0.35);
    let audio_stereo = Audio::new(48_000, 2, stereo_48k.clone()).unwrap();
    let mono_48k = synth_sine_interleaved(48_000, 1, 1_000, 440.0, 0.35);
    let audio_mono = Audio::new(48_000, 1, mono_48k).unwrap();
    let caps = Capabilities::default();

    let formats = [
        (
            "stereo.wav",
            Format::Wav(PcmDepth::Int16),
            ChannelMode::Stereo,
        ),
        (
            "stereo.flac",
            Format::Flac { bits: 16 },
            ChannelMode::Stereo,
        ),
        ("stereo.mp3", Format::Mp3 { kbps: 192 }, ChannelMode::Stereo),
        (
            "stereo.ogg",
            Format::Vorbis { kbps: 160 },
            ChannelMode::Stereo,
        ),
        (
            "stereo.opus",
            Format::Opus { kbps: 128 },
            ChannelMode::Stereo,
        ),
        (
            "stereo.aiff",
            Format::Aiff(PcmDepth::Int16),
            ChannelMode::Stereo,
        ),
        (
            "stereo.caf",
            Format::Caf(PcmDepth::Int16),
            ChannelMode::Stereo,
        ),
        ("alac.caf", Format::Alac, ChannelMode::Stereo),
        ("mono.wav", Format::Wav(PcmDepth::Int16), ChannelMode::Mono),
        ("mono.opus", Format::Opus { kbps: 96 }, ChannelMode::Mono),
        ("mono.flac", Format::Flac { bits: 16 }, ChannelMode::Mono),
    ];

    let expected_rms = 0.35 / 2.0f64.sqrt();

    for (name, fmt, ch_mode) in formats {
        let out_path = tmp.0.join(name);
        let src = match ch_mode {
            ChannelMode::Mono => &audio_mono,
            _ => &audio_stereo,
        };
        let settings = ExportSettings {
            format: fmt,
            sample_rate: None,
            channels: ch_mode,
            loudness: None,
        };
        export(src, &settings, &out_path, &caps, true, &mut Control::none())
            .unwrap_or_else(|e| panic!("export {name} failed: {e}"));

        let decoded =
            decode_file(&out_path).unwrap_or_else(|e| panic!("decode {name} failed: {e}"));
        assert_eq!(decoded.sample_rate, SAMPLE_RATE, "{name}");
        assert_eq!(decoded.channels, CHANNELS, "{name}");
        let expected_src_ch = if matches!(ch_mode, ChannelMode::Mono) {
            1
        } else {
            2
        };
        assert_eq!(decoded.source_channels, expected_src_ch, "{name}");

        // Lossy codecs may introduce small codec padding frames at start/end; compare steady-state middle.
        assert!(
            (46_000..=50_000).contains(&decoded.frames()),
            "{name} frames={}",
            decoded.frames()
        );
        let mid = &decoded.samples[8_000 * 2..40_000 * 2];
        let measured_rms = rms(mid);
        assert!(
            (measured_rms - expected_rms).abs() < 0.02,
            "{name}: expected rms ~{expected_rms:.4}, got {measured_rms:.4}"
        );

        if expected_src_ch == 1 {
            for pair in decoded.samples.as_chunks::<2>().0 {
                assert!(
                    (pair[0] - pair[1]).abs() < 1e-6,
                    "{name}: mono->stereo must duplicate L/R cleanly"
                );
            }
        }
    }

    // If ffmpeg is present on the host, also verify AAC-LC in .m4a decoding end-to-end.
    let host_caps = Capabilities::detect();
    if host_caps.ffmpeg.is_some() {
        let m4a_path = tmp.0.join("stereo.m4a");
        let settings = ExportSettings {
            format: Format::Aac { kbps: 160 },
            sample_rate: None,
            channels: ChannelMode::Stereo,
            loudness: None,
        };
        export(
            &audio_stereo,
            &settings,
            &m4a_path,
            &host_caps,
            true,
            &mut Control::none(),
        )
        .unwrap();
        let decoded = decode_file(&m4a_path).unwrap();
        assert_eq!(decoded.sample_rate, SAMPLE_RATE);
        assert_eq!(decoded.channels, CHANNELS);
        let mid = &decoded.samples[8_000 * 2..40_000 * 2];
        assert!((rms(mid) - expected_rms).abs() < 0.03);
    }

    // Verify >2 channel (4-ch) WAV downmixes cleanly to stereo.
    let quad_path = tmp.0.join("quad.wav");
    let quad_frames = 24_000;
    let mut quad = Vec::with_capacity(quad_frames * 4);
    for _ in 0..quad_frames {
        quad.extend_from_slice(&[0.4, 0.2, 0.6, 0.8]); // L avg = 0.5, R avg = 0.5
    }
    write_pcm16_wav(&quad_path, 48_000, 4, &quad);
    let decoded_quad = decode_file(&quad_path).unwrap();
    assert_eq!(decoded_quad.source_channels, 4);
    assert_eq!(decoded_quad.channels, 2);
    assert_eq!(decoded_quad.frames(), quad_frames);
    assert!((decoded_quad.samples[100] - 0.5).abs() < 1e-3);
    assert!((decoded_quad.samples[101] - 0.5).abs() < 1e-3);
}

#[test]
fn resamples_44100_96000_and_nonstandard_rates_to_48k() {
    let tmp = TempDir::new("resample");

    for (rate, name) in [
        (44_100u32, "tone_44k1.wav"),
        (96_000u32, "tone_96k.wav"),
        (31_999u32, "tone_31999.wav"),
    ] {
        let path = tmp.0.join(name);
        let src = synth_sine_interleaved(rate, 2, 1_000, 1_000.0, 0.5);
        write_pcm16_wav(&path, rate, 2, &src);

        let decoded = decode_file(&path).unwrap();
        assert_eq!(decoded.sample_rate, 48_000);
        assert_eq!(decoded.source_sample_rate, rate);
        assert_eq!(decoded.channels, 2);
        assert!(
            decoded.frames().abs_diff(48_000) <= 1,
            "{name}: expected ~48000 frames, got {}",
            decoded.frames()
        );

        let steady = &decoded.samples[4_000 * 2..44_000 * 2];
        let expected_rms = 0.5 / 2.0f64.sqrt();
        let measured = rms(steady);
        assert!(
            (measured - expected_rms).abs() < 0.005,
            "{name}: rms {measured} vs expected {expected_rms}"
        );
    }

    // Direct helper smoke check (identity + upsample + downmix).
    let mono = synth_sine_interleaved(22_050, 1, 200, 440.0, 0.25);
    let up = resample_to_48k(&mono, 1, 22_050).unwrap();
    let stereo = downmix_to_stereo(&up, 1).unwrap();
    assert_eq!(stereo.len(), up.len() * 2);
    assert_eq!(resample(&mono, 1, 22_050, 22_050).unwrap(), mono);
}

#[test]
fn corrupt_truncated_non_finite_and_oversized_files_fail_without_panicking() {
    let tmp = TempDir::new("corrupt");

    // 1. Empty file
    let empty = tmp.0.join("empty.wav");
    std::fs::write(&empty, b"").unwrap();
    assert!(matches!(
        decode_file(&empty),
        Err(SoundboardError::Decode(_))
    ));

    // 2. Directory passed as file
    assert!(matches!(
        decode_file(&tmp.0),
        Err(SoundboardError::Decode(_))
    ));

    // 3. Random garbage with all supported extensions
    for ext in [
        "wav", "flac", "mp3", "ogg", "opus", "aiff", "caf", "m4a", "aac",
    ] {
        let bad = tmp.0.join(format!("garbage.{ext}"));
        std::fs::write(&bad, b"NOT_REAL_AUDIO_BYTES_1234567890_GARBAGE").unwrap();
        let err = decode_file(&bad).unwrap_err();
        assert!(
            matches!(err, SoundboardError::Decode(_)),
            "expected Decode error for {ext}, got {err:?}"
        );
    }

    // 4. Truncated Ogg Opus (only first 64 bytes of a valid Opus file, and corrupted header)
    let valid_opus = tmp.0.join("valid.opus");
    let src = Audio::new(
        48_000,
        2,
        synth_sine_interleaved(48_000, 2, 500, 440.0, 0.3),
    )
    .unwrap();
    export(
        &src,
        &ExportSettings {
            format: Format::Opus { kbps: 96 },
            sample_rate: None,
            channels: ChannelMode::Stereo,
            loudness: None,
        },
        &valid_opus,
        &Capabilities::default(),
        true,
        &mut Control::none(),
    )
    .unwrap();
    let opus_bytes = std::fs::read(&valid_opus).unwrap();
    assert!(matches!(
        decode_bytes(
            &opus_bytes[..opus_bytes.len() / 2],
            Some("opus"),
            DecodeLimits::default()
        ),
        Err(SoundboardError::Decode(_))
    ));
    assert!(matches!(
        decode_bytes(&opus_bytes[..32], Some("opus"), DecodeLimits::default()),
        Err(SoundboardError::Decode(_))
    ));

    // 5. Truncated FLAC & MP3
    let valid_flac = tmp.0.join("valid.flac");
    export(
        &src,
        &ExportSettings {
            format: Format::Flac { bits: 16 },
            sample_rate: None,
            channels: ChannelMode::Stereo,
            loudness: None,
        },
        &valid_flac,
        &Capabilities::default(),
        true,
        &mut Control::none(),
    )
    .unwrap();
    let flac_bytes = std::fs::read(&valid_flac).unwrap();
    assert!(matches!(
        decode_bytes(&flac_bytes[..64], Some("flac"), DecodeLimits::default()),
        Err(SoundboardError::Decode(_))
    ));

    // 6. Corrupt WAV header claiming huge sample rate / 0 channels / NaN samples
    let mut bad_wav = vec![0u8; 44];
    bad_wav[0..4].copy_from_slice(b"RIFF");
    bad_wav[4..8].copy_from_slice(&100u32.to_le_bytes());
    bad_wav[8..12].copy_from_slice(b"WAVE");
    bad_wav[12..16].copy_from_slice(b"fmt ");
    bad_wav[16..20].copy_from_slice(&16u32.to_le_bytes());
    bad_wav[20..22].copy_from_slice(&1u16.to_le_bytes());
    bad_wav[22..24].copy_from_slice(&0u16.to_le_bytes()); // 0 channels!
    bad_wav[24..28].copy_from_slice(&48_000u32.to_le_bytes());
    bad_wav[36..40].copy_from_slice(b"data");
    assert!(matches!(
        decode_bytes(&bad_wav, Some("wav"), DecodeLimits::default()),
        Err(SoundboardError::Decode(_))
    ));

    let nan_wav = tmp.0.join("nan.wav");
    write_float32_wav(&nan_wav, 48_000, 2, &[0.1, f32::NAN, -0.2, 0.3]);
    assert!(matches!(
        decode_file(&nan_wav),
        Err(SoundboardError::Decode(_))
    ));

    // 7. File size & duration limits prevent OOM
    let long_wav = tmp.0.join("two_sec.wav");
    write_pcm16_wav(
        &long_wav,
        48_000,
        2,
        &synth_sine_interleaved(48_000, 2, 2_000, 440.0, 0.2),
    );
    let tight_bytes = DecodeLimits {
        max_file_bytes: 1_024,
        max_duration_ms: 10_000,
    };
    assert!(matches!(
        decode_file_with_limits(&long_wav, tight_bytes),
        Err(SoundboardError::Decode(_))
    ));

    let tight_dur = DecodeLimits {
        max_file_bytes: 1024 * 1024,
        max_duration_ms: 500,
    };
    assert!(matches!(
        decode_file_with_limits(&long_wav, tight_dur),
        Err(SoundboardError::Decode(_))
    ));
}

#[test]
fn import_clip_copy_vs_link_collision_safety_and_lufs() {
    let tmp = TempDir::new("import");
    let src_dir_a = tmp.0.join("src_a");
    let src_dir_b = tmp.0.join("src_b");
    let clips_dir = tmp.0.join("clips");
    let banks_dir = tmp.0.join("banks");
    std::fs::create_dir_all(&src_dir_a).unwrap();
    std::fs::create_dir_all(&src_dir_b).unwrap();

    // Two DIFFERENT clips with the exact same basename "sting.wav", one at 44.1 kHz quiet pink noise.
    let raw_pink = synth_pink_noise_stereo(44_100, 1_500, 0.05);
    let clip_a = src_dir_a.join("sting.wav");
    write_pcm16_wav(&clip_a, 44_100, 2, &raw_pink);

    let clip_b = src_dir_b.join("sting.wav");
    write_pcm16_wav(
        &clip_b,
        48_000,
        2,
        &synth_sine_interleaved(48_000, 2, 600, 660.0, 0.3),
    );

    // 1. Copy mode import of clip_a
    let imported_a = import_clip(&clip_a, &clips_dir, &ClipImportOptions::default()).unwrap();
    assert_eq!(imported_a.clip.storage, ClipStorage::Copied);
    assert_eq!(imported_a.clip.original_name.as_deref(), Some("sting.wav"));
    let hash_a = imported_a.clip.sha256.as_ref().unwrap();
    assert_eq!(hash_a.len(), 64);
    assert_eq!(hash_a, &sha256_file(&clip_a, 1024 * 1024).unwrap());
    assert_eq!(imported_a.audio.sample_rate, SAMPLE_RATE);
    assert_eq!(imported_a.audio.channels, CHANNELS);
    assert_eq!(imported_a.clip.duration_ms, Some(1_500));
    assert_eq!(imported_a.loudness.basis, LoudnessBasis::Integrated);
    assert_eq!(imported_a.loudness.target_lufs, DEFAULT_TARGET_LUFS);
    assert_eq!(imported_a.loudness.ceiling_dbtp, DEFAULT_CEILING_DBTP);
    assert_eq!(imported_a.thumbnail.bins.len(), DEFAULT_THUMB_POINTS);

    let stored_a = resolve_clip_path(&clips_dir, &imported_a.clip).unwrap();
    assert!(stored_a.starts_with(&clips_dir));
    assert!(stored_a.is_file());

    // 2. Copy mode import of clip_b with same basename "sting.wav" MUST NOT overwrite clip_a!
    let imported_b = import_clip(&clip_b, &clips_dir, &ClipImportOptions::default()).unwrap();
    let stored_b = resolve_clip_path(&clips_dir, &imported_b.clip).unwrap();
    assert_ne!(stored_a, stored_b);
    assert!(stored_a.is_file());
    assert!(stored_b.is_file());
    assert_eq!(
        std::fs::read(&stored_a).unwrap(),
        std::fs::read(&clip_a).unwrap()
    );
    assert_eq!(
        std::fs::read(&stored_b).unwrap(),
        std::fs::read(&clip_b).unwrap()
    );

    // 3. Re-importing identical clip_a deduplicates cleanly without error.
    let reimported_a = import_clip(&clip_a, &clips_dir, &ClipImportOptions::default()).unwrap();
    assert_eq!(reimported_a.clip, imported_a.clip);

    // 4. Persist pads built from ImportedClip through BankStore
    let mut bank = Bank::new("podcast", "Podcast", 0).unwrap();
    let mut pad_a = imported_a.to_pad("sting-a", "Sting A").unwrap();
    pad_a.slot = Some(0);
    let mut pad_b = imported_b.to_pad("sting-b", "Sting B").unwrap();
    pad_b.slot = Some(1);
    bank.pads.push(pad_a);
    bank.pads.push(pad_b);
    let store = BankStore::new(&banks_dir);
    store.save(&bank).unwrap();
    let loaded = store.load("podcast").unwrap();
    assert_eq!(loaded, bank);

    // 5. Link-only mode must NOT copy anything into clips_dir_unused
    let clips_dir_unused = tmp.0.join("unused_clips");
    let link_opts = ClipImportOptions {
        storage: ClipStorage::Linked,
        thumbnail_points: 64,
        ..Default::default()
    };
    let linked = import_clip(&clip_a, &clips_dir_unused, &link_opts).unwrap();
    assert!(!clips_dir_unused.exists());
    assert_eq!(linked.clip.storage, ClipStorage::Linked);
    assert_eq!(linked.clip.sha256.as_deref(), Some(hash_a.as_str()));
    assert_eq!(linked.thumbnail.bins.len(), 64);
    assert_eq!(
        resolve_clip_path(&clips_dir_unused, &linked.clip).unwrap(),
        std::fs::canonicalize(&clip_a).unwrap()
    );
}

#[test]
fn waveform_thumbnail_matches_brute_force_peaks_and_validates() {
    let mut samples = Vec::new();
    // First half: 1000 frames at +/- 0.2
    for i in 0..1_000 {
        let v = if i % 2 == 0 { 0.2 } else { -0.2 };
        samples.extend_from_slice(&[v, v * 0.5]);
    }
    // Second half: 1000 frames at +/- 0.8
    for i in 0..1_000 {
        let v = if i % 2 == 0 { 0.8 } else { -0.8 };
        samples.extend_from_slice(&[v * 0.5, v]);
    }

    let thumb = WaveformThumb::compute(&samples, 2, 48_000, 100).unwrap();
    assert_eq!(thumb.bins.len(), 100);
    assert_eq!(thumb.total_frames, 2_000);
    assert_eq!(thumb.sample_rate, 48_000);

    for bin in &thumb.bins[..50] {
        assert!((bin.min - (-0.2)).abs() < 1e-6);
        assert!((bin.max - 0.2).abs() < 1e-6);
    }
    for bin in &thumb.bins[50..] {
        assert!((bin.min - (-0.8)).abs() < 1e-6);
        assert!((bin.max - 0.8).abs() < 1e-6);
    }

    // Ultra-short clip (frames < points) clamps bins to total_frames.
    let tiny = WaveformThumb::compute(&[0.1, -0.1, 0.3, -0.4], 2, 48_000, 128).unwrap();
    assert_eq!(tiny.bins.len(), 2);

    // Invalid parameters fail cleanly.
    assert!(matches!(
        WaveformThumb::compute(&samples, 2, 48_000, 0),
        Err(SoundboardError::InvalidAudio(_))
    ));
    assert!(matches!(
        WaveformThumb::compute(&samples, 2, 48_000, MAX_THUMB_POINTS + 1),
        Err(SoundboardError::InvalidAudio(_))
    ));
    assert!(matches!(
        WaveformThumb::compute(&[], 2, 48_000, 128),
        Err(SoundboardError::InvalidAudio(_))
    ));
}

#[test]
fn default_board_creates_bank_1_with_single_local_test_tone_only() {
    let tmp = TempDir::new("default-board");
    let banks_dir = tmp.0.join("banks");
    let clips_dir = tmp.0.join("clips");

    let bank = create_default_board_with_test_tone(&banks_dir, &clips_dir).unwrap();
    assert_eq!(bank.id, "bank-1");
    assert_eq!(bank.name, "Bank 1");
    assert_eq!(bank.index, 0);
    assert_eq!(
        bank.pads.len(),
        1,
        "D17.33: default board must have ONLY 1 local test tone and zero bundled packs"
    );

    let pad = &bank.pads[0];
    assert_eq!(pad.id, "test-tone");
    assert_eq!(pad.label, "Test Tone");
    assert_eq!(pad.clip.storage, ClipStorage::Copied);

    let wav_path = resolve_clip_path(&clips_dir, &pad.clip).unwrap();
    assert!(wav_path.is_file());
    let clip_entries: Vec<_> = std::fs::read_dir(&clips_dir).unwrap().collect();
    assert_eq!(clip_entries.len(), 1);

    let wav_bytes = std::fs::read(&wav_path).unwrap();
    assert_eq!(
        pad.clip.sha256.as_deref(),
        Some(sha256_bytes(&wav_bytes).as_str())
    );

    let decoded = decode_file(&wav_path).unwrap();
    assert_eq!(decoded.sample_rate, SAMPLE_RATE);
    assert_eq!(decoded.channels, CHANNELS);
    assert_eq!(decoded.duration_ms(), 250);
    assert!(
        decoded
            .samples
            .iter()
            .all(|s| s.is_finite() && s.abs() <= 0.5)
    );

    // Persisted bank.toml loads back identically.
    let store = BankStore::new(&banks_dir);
    let listed = store.list().unwrap();
    assert_eq!(listed, vec![bank.clone()]);

    // Calling again is idempotent and preserves existing user modifications.
    let mut customized = bank;
    customized.name = "My Studio Board".to_owned();
    store.save(&customized).unwrap();

    let after = create_default_board_with_test_tone(&banks_dir, &clips_dir).unwrap();
    assert_eq!(after.name, "My Studio Board");
}
