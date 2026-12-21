//! Which step of a voice preset gives the voice a metallic ring? Runs the real chain with each
//! step alone and each step left out, and measures the colour against the dry signal.
//!
//! ```text
//! cargo run --release -p nv-dsp --example voice_ringing
//! ```
//!
//! With no setup it uses a synthetic voice. Real speech is given by environment variables:
//!
//! * `NV_VOICE_WAV`: one or more 48 kHz WAV files (`:` between them; the first channel is used).
//! * `NV_VOICE_MIX`: a mix recorded from the first of them. Prints which preset was on and
//!   whether the mix holds the voice twice.
//! * `NV_VOICE_PROCESSED`: the first of them as processed somewhere else (nv-audio's example
//!   `merged_mix`). Adds it to the table and to the listening files.
//! * `NV_VOICE_OUT`: a folder for listening files, level-matched, cut to `NV_VOICE_FROM` seconds
//!   and `NV_VOICE_SECONDS` long.

#[path = "../tests/common/mod.rs"]
mod common;
#[path = "../tests/common/ringing.rs"]
mod ringing;

use common::white_noise;
use nv_dsp::{Chain, ChainSettings, NoiseMethod, Preset, StageId};
use ringing::{Colour, fixed_comb, measure, phase_loss, pitch_comb, voice};
use std::path::Path;

const STEPS: [StageId; 9] = [
    StageId::HighPass,
    StageId::PopGuard,
    StageId::NoiseReduction,
    StageId::Gate,
    StageId::Compressor,
    StageId::DeEsser,
    StageId::VoiceEq,
    StageId::Body,
    StageId::Shine,
];

/// The chain's output, lined up with the input.
fn run(x: &[f32], s: &ChainSettings, method: NoiseMethod) -> Vec<f32> {
    let mut chain = Chain::new(48_000, s);
    if let Some(n) = chain.noise_suppressor_mut() {
        n.set_method(method);
    }
    let lat = chain.latency();
    let mut y = x.to_vec();
    y.resize(x.len() + lat, 0.0);
    y.chunks_mut(256).for_each(|b| chain.process(b));
    y.drain(..lat);
    y
}

fn latency(s: &ChainSettings) -> usize {
    Chain::new(48_000, s).latency()
}

fn with_noise_reduction(mut s: ChainSettings, pct: f32) -> ChainSettings {
    s.noise_reduction.enabled = pct > 0.0;
    s.noise_reduction.params.amount_pct = pct;
    s
}

fn sum(a: &[f32], b: &[f32]) -> Vec<f32> {
    a.iter().zip(b).map(|(a, b)| 0.5 * (a + b)).collect()
}

/// What a two-channel receiver gives when both channels carry the same voice and only one has
/// the preset: the dry channel and the processed one, `late` samples behind it.
fn two_channels(x: &[f32], processed: &[f32], late: usize) -> Vec<f32> {
    let mut d = vec![0.0; late];
    d.extend_from_slice(processed);
    sum(x, &d)
}

fn row(name: &str, c: Colour) {
    println!(
        "{name:<34}{:>5}{:>8.1}{:>8.1}{:>8.2}{:>8.2}{:>8.2}{:>8.2}{:>8.2}{:>8.1}",
        c.lag,
        c.echo_db,
        c.echo_ms,
        c.ripple_db,
        c.hnr_low,
        c.hnr_high,
        c.valley_db,
        c.flutter_db,
        c.pause_db
    );
}

fn table(name: &str, x: &[f32], processed: Option<&[f32]>) {
    use NoiseMethod::{BandGains, Blend};
    println!("\n== {name} ({:.1} s)", x.len() as f64 / 48_000.0);
    println!(
        "{:<34}{:>5}{:>8}{:>8}{:>8}{:>8}{:>8}{:>8}{:>8}{:>8}",
        "", "lag", "echo dB", "echo ms", "ripple", "hnr lo", "hnr hi", "valley", "flutter", "pause"
    );
    let show = |name: &str, y: &[f32]| row(name, measure(x, y));
    let off = ChainSettings::bypass_all();
    show("control: bypass", &run(x, &off, Blend));
    show("fault: copy 25 ms, 0 dB", &fixed_comb(x, 1200, 1.0));
    show("fault: copy 25 ms, -20 dB", &fixed_comb(x, 1200, 0.1));
    show("fault: pitch comb, 100 %", &pitch_comb(x, 1.0));
    show("fault: pitch comb, 30 %", &pitch_comb(x, 0.3));
    for p in [
        Preset::Natural,
        Preset::PodcastHost,
        Preset::YoutubeNarration,
    ] {
        let s = p.settings();
        let y = run(x, &s, Blend);
        show(p.name(), &y);
        show(
            &format!("{} + dry channel", p.name()),
            &two_channels(x, &y, latency(&s)),
        );
        show("  the same, lined up", &two_channels(x, &y, 0));
    }
    let full = Preset::YoutubeNarration.settings();
    let quiet = run(x, &with_noise_reduction(full, 0.0), Blend);
    show(
        "YouTube, no NR + dry, lined up",
        &two_channels(x, &quiet, 0),
    );
    if let Some(y) = processed {
        show("NV_VOICE_PROCESSED", y);
    }
    print!("YouTube + dry, lost to phase:");
    for (f, loss) in phase_loss(x, &run(x, &full, Blend)) {
        if loss < -0.2 {
            print!(" {f:.0} Hz {loss:.1} dB,");
        }
    }
    println!(" the rest under 0.2 dB");
    for id in STEPS {
        let mut only = full;
        for other in STEPS {
            only.set_enabled(other, other == id);
        }
        show(
            &format!("YouTube only {}", id.name()),
            &run(x, &only, Blend),
        );
    }
    for id in STEPS {
        let mut less = full;
        less.set_enabled(id, false);
        show(
            &format!("YouTube without {}", id.name()),
            &run(x, &less, Blend),
        );
    }
    for (label, method) in [("blend", Blend), ("band gains", BandGains)] {
        for pct in [15.0, 30.0, 60.0, 100.0] {
            let s = with_noise_reduction(off, pct);
            show(&format!("only NR {pct} %, {label}"), &run(x, &s, method));
        }
    }
    show(
        "YouTube, NR 15 %",
        &run(x, &with_noise_reduction(full, 15.0), Blend),
    );
    show("YouTube, band gains 30 %", &run(x, &full, BandGains));
    show(
        "YouTube, band gains 60 %",
        &run(x, &with_noise_reduction(full, 60.0), BandGains),
    );
}

/// Finds the preset that explains a mix: `mix = a * dry + b * chain(dry)`, by least squares.
fn explain(x: &[f32], mix: &[f32]) {
    // The mix limiter's look-ahead.
    const LIMITER: usize = 72;
    println!("\nWhat explains the mix (residual, dry part, processed part, its delay)");
    let mut rows = Vec::new();
    for p in Preset::VOICES {
        let s = p.settings();
        let mut y = vec![0.0; latency(&s)];
        y.extend(run(x, &s, NoiseMethod::Blend));
        let (mut aa, mut ab, mut bb, mut am, mut bm, mut mm) = (0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
        for ((a, b), m) in x.iter().zip(&y).zip(&mix[LIMITER.min(mix.len())..]) {
            let (a, b, m) = (f64::from(*a), f64::from(*b), f64::from(*m));
            aa += a * a;
            ab += a * b;
            bb += b * b;
            am += a * m;
            bm += b * m;
            mm += m * m;
        }
        let det = aa * bb - ab * ab;
        let (a, b) = ((am * bb - bm * ab) / det, (bm * aa - am * ab) / det);
        let rest = (mm - a * am - b * bm).max(0.0) / mm;
        rows.push((10.0 * rest.max(1e-12).log10(), p, a, b, latency(&s)));
    }
    rows.sort_by(|a, b| a.0.total_cmp(&b.0));
    for (rest, p, a, b, lat) in rows {
        println!(
            "{:<20}{rest:>8.1} dB{a:>8.3}{b:>8.3}{:>8.1} ms",
            p.name(),
            lat as f64 / 48.0
        );
    }
}

fn render(x: &[f32], processed: Option<Vec<f32>>, dir: &Path) {
    let number = |name: &str, or: f64| {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(or)
    };
    let from = (number("NV_VOICE_FROM", 0.0) * 48_000.0) as usize;
    let len = (number("NV_VOICE_SECONDS", 12.0) * 48_000.0) as usize;
    let s = Preset::YoutubeNarration.settings();
    let now = run(x, &s, NoiseMethod::Blend);
    let mut files = vec![
        ("A-original", x.to_vec()),
        ("B-youtube-now", two_channels(x, &now, latency(&s))),
        ("C-youtube-one-voice", now),
        (
            "D-youtube-less-noise-reduction",
            run(x, &with_noise_reduction(s, 15.0), NoiseMethod::Blend),
        ),
        ("E-youtube-band-gains", run(x, &s, NoiseMethod::BandGains)),
        (
            "F-youtube-no-noise-reduction",
            run(x, &with_noise_reduction(s, 0.0), NoiseMethod::Blend),
        ),
    ];
    files.extend(processed.map(|y| ("G-app-after-fix", y)));
    let cut: Vec<(&str, Vec<f32>)> = files
        .into_iter()
        .map(|(n, y)| (n, y[from.min(y.len())..(from + len).min(y.len())].to_vec()))
        .collect();
    let loudness = |y: &[f32]| {
        let mut m = ebur128::EbuR128::new(1, 48_000, ebur128::Mode::I | ebur128::Mode::TRUE_PEAK)
            .expect("meter");
        m.add_frames_f32(y).expect("frames");
        let peak = 20.0 * m.true_peak(0).expect("peak").log10();
        (m.loudness_global().expect("loudness"), peak)
    };
    // One loudness for all, low enough that none needs a limiter.
    let target = cut
        .iter()
        .map(|(_, y)| loudness(y))
        .map(|(l, p)| l - 1.0 - p)
        .fold(-19.0, f64::min);
    std::fs::create_dir_all(dir).expect("output folder");
    for (name, y) in &cut {
        let gain = 10f64.powf((target - loudness(y).0) / 20.0) as f32;
        let fade = 480.0;
        let y: Vec<f32> = y
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let edge = i.min(y.len() - 1 - i) as f32;
                v * gain * (edge / fade).min(1.0)
            })
            .collect();
        write_wav(&dir.join(format!("{name}.wav")), &y);
        let (l, p) = loudness(&y);
        println!("{name:<32}{l:>7.2} LUFS{p:>7.2} dBTP");
    }
}

fn read_wav(path: &Path) -> Vec<f32> {
    let b = std::fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let u16_at = |i: usize| usize::from(u16::from_le_bytes([b[i], b[i + 1]]));
    let u32_at = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]) as usize;
    assert_eq!(&b[..4], b"RIFF", "not a WAV file");
    let (mut at, mut channels, mut width) = (12, 1, 2);
    while at + 8 <= b.len() {
        let (id, size) = (&b[at..at + 4], u32_at(at + 4));
        let body = at + 8;
        if id == b"fmt " {
            channels = u16_at(body + 2);
            assert_eq!(u32_at(body + 4), 48_000, "needs 48 kHz");
            width = u16_at(body + 14) / 8;
            let float = u16_at(body) == 3 || (u16_at(body) == 0xfffe && u16_at(body + 24) == 3);
            width = if float { 0 } else { width };
        } else if id == b"data" {
            let data = &b[body..(body + size).min(b.len())];
            let step = channels * if width == 0 { 4 } else { width };
            return data
                .chunks_exact(step)
                .map(|f| match width {
                    0 => f32::from_le_bytes([f[0], f[1], f[2], f[3]]),
                    2 => f32::from(i16::from_le_bytes([f[0], f[1]])) / 32_768.0,
                    3 => i32::from_le_bytes([0, f[0], f[1], f[2]]) as f32 / 2_147_483_648.0,
                    4 => i32::from_le_bytes([f[0], f[1], f[2], f[3]]) as f32 / 2_147_483_648.0,
                    w => panic!("{w} bytes per sample is not supported"),
                })
                .collect();
        }
        at = body + size + size % 2;
    }
    panic!("no audio in {}", path.display());
}

/// 48 kHz 24-bit mono.
fn write_wav(path: &Path, x: &[f32]) {
    let size = x.len() as u32 * 3;
    let mut b = Vec::with_capacity(44 + x.len() * 3);
    b.extend(b"RIFF");
    b.extend((36 + size).to_le_bytes());
    b.extend(b"WAVEfmt ");
    b.extend(16u32.to_le_bytes());
    b.extend(1u16.to_le_bytes());
    b.extend(1u16.to_le_bytes());
    b.extend(48_000u32.to_le_bytes());
    b.extend(144_000u32.to_le_bytes());
    b.extend(3u16.to_le_bytes());
    b.extend(24u16.to_le_bytes());
    b.extend(b"data");
    b.extend(size.to_le_bytes());
    for v in x {
        let s = (f64::from(*v) * 8_388_607.0).round() as i32;
        b.extend(&s.clamp(-8_388_608, 8_388_607).to_le_bytes()[..3]);
    }
    std::fs::write(path, b).expect("write WAV");
}

fn main() {
    nv_dsp::prepare_audio_thread();
    let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    let Some(paths) = var("NV_VOICE_WAV") else {
        table("synthetic voice", &voice(8.0), None);
        return;
    };
    let paths: Vec<&Path> = paths.split(':').map(Path::new).collect();
    if let Some(mix) = var("NV_VOICE_MIX") {
        explain(&read_wav(paths[0]), &read_wav(Path::new(&mix)));
        return;
    }
    let processed = var("NV_VOICE_PROCESSED").map(|p| read_wav(Path::new(&p)));
    if let Some(dir) = var("NV_VOICE_OUT") {
        render(&read_wav(paths[0]), processed, Path::new(&dir));
        return;
    }
    for (i, p) in paths.into_iter().enumerate() {
        let processed = processed.as_deref().filter(|_| i == 0);
        table(&p.display().to_string(), &read_wav(p), processed);
    }
}
