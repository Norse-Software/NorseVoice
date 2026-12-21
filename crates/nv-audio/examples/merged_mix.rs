//! What a recording's mix sounds like when a receiver in Merged mode sends one voice on two
//! channels and only the first has a preset: the real [`AudioProcessor`], then the recorder's mix
//! recipe (pan, sum, limiter). Offline; opens no audio device.
//!
//! `cargo run --release -p nv-audio --example merged_mix -- in.wav out.wav`
//!
//! `in.wav` is 48 kHz (its first channel is used). `out.wav` is the left channel of the mix, lined
//! up with the input, for `NV_VOICE_PROCESSED` of nv-dsp's `voice_ringing`.

use nv_audio::dsp::{AudioProcessor, DspUpdate};
use nv_dsp::{GainPan, Limiter, LimiterParams, Preset, Stage};

const RATE: u32 = 48_000;

fn main() {
    let mut args = std::env::args().skip(1);
    let (Some(input), Some(output)) = (args.next(), args.next()) else {
        eprintln!("usage: merged_mix in.wav out.wav");
        std::process::exit(2);
    };
    let mut wav = hound::WavReader::open(input).expect("input WAV");
    let spec = wav.spec();
    assert_eq!(spec.sample_rate, RATE, "needs 48 kHz");
    let step = usize::from(spec.channels);
    let voice: Vec<f32> = if spec.sample_format == hound::SampleFormat::Float {
        let all = wav.samples::<f32>().step_by(step);
        all.map(|s| s.expect("sample")).collect()
    } else {
        let full = 2f32.powi(i32::from(spec.bits_per_sample) - 1);
        let all = wav.samples::<i32>().step_by(step);
        all.map(|s| s.expect("sample") as f32 / full).collect()
    };

    nv_dsp::prepare_audio_thread();
    let mut proc = AudioProcessor::new(RATE, 2).expect("processor");
    proc.apply_update(DspUpdate::SetChain {
        channel: 0,
        settings: Preset::YoutubeNarration.settings(),
        slot: None,
    });
    let mut pans = [GainPan::new(RATE, 0.0, 0.0), GainPan::new(RATE, 0.0, 0.0)];
    let mut limiter = Limiter::new(RATE, 2, LimiterParams::default());
    let late = proc.recording_latency() + limiter.latency();

    let mut both: Vec<f32> = voice.iter().flat_map(|v| [*v, *v]).collect();
    both.resize(both.len() + 2 * late, 0.0);
    let mut left: Vec<f32> = Vec::with_capacity(voice.len() + late);
    for block in both.chunks(2 * 256) {
        proc.process_and_meter_with_monitor(block, |processed, _| {
            let mut mix = vec![0.0; processed.len()];
            for (c, pan) in pans.iter_mut().enumerate() {
                let one: Vec<f32> = processed.iter().skip(c).step_by(2).copied().collect();
                pan.mix_into(&one, &mut mix);
            }
            limiter.process(&mut mix);
            left.extend(mix.iter().step_by(2));
        });
    }

    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: RATE,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut out = hound::WavWriter::create(output, spec).expect("output WAV");
    for s in &left[late..] {
        out.write_sample(*s).expect("sample");
    }
    out.finalize().expect("output WAV");
}
