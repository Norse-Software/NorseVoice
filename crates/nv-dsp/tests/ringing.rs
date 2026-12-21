//! The ringing measurements find the faults they are made for, and the noise reduction by band
//! gains does what it says.

mod common;
#[path = "common/ringing.rs"]
mod ringing;

use common::*;
use nv_dsp::{Chain, NoiseMethod, NoiseSuppressor, Preset, Stage};
use ringing::{fixed_comb, measure, pitch_comb, voice};

const SR: u32 = 48_000;

fn lined_up(x: &[f32], latency: usize, mut f: impl FnMut(&mut [f32])) -> Vec<f32> {
    let mut y = x.to_vec();
    y.resize(x.len() + latency, 0.0);
    in_blocks(&mut y, 177, &mut f);
    y.drain(..latency);
    y
}

fn reduce(x: &[f32], amount: f32, method: NoiseMethod) -> Vec<f32> {
    let mut ns = NoiseSuppressor::new(SR, amount).unwrap();
    ns.set_method(method);
    lined_up(x, ns.latency(), |b| ns.process(b))
}

#[test]
fn the_measurements_find_known_combs_and_pass_a_clean_signal() {
    let x = voice(5.0);
    let clean = measure(&x, &x);
    assert_eq!(clean.lag, 0);
    assert!(clean.echo_db < -40.0, "{clean:?}");
    assert!(clean.ripple_db < 0.01 && clean.hnr_high.abs() < 0.01);

    let equal = measure(&x, &fixed_comb(&x, 1200, 1.0));
    assert!(equal.echo_db > -3.0, "{equal:?}");
    assert!((equal.echo_ms.abs() - 25.0).abs() < 0.1, "{equal:?}");
    let faint = measure(&x, &fixed_comb(&x, 1200, 0.1));
    assert!((faint.echo_db + 20.0).abs() < 3.0, "{faint:?}");
    assert!((faint.echo_ms - 25.0).abs() < 0.1, "{faint:?}");

    let pitched = measure(&x, &pitch_comb(&x, 1.0));
    assert!(pitched.hnr_high > 0.7, "{pitched:?}");
}

/// One chain is one voice. Added to the same voice without its delay, the sum is a comb.
#[test]
fn a_processed_channel_and_a_dry_one_comb_unless_they_are_lined_up() {
    nv_dsp::prepare_audio_thread();
    let x = voice(5.0);
    let mut chain = Chain::new(SR, &Preset::YoutubeNarration.settings());
    let latency = chain.latency();
    assert_eq!(latency, 1200);
    let y = lined_up(&x, latency, |b| chain.process(b));
    let sum = |late: usize| -> Vec<f32> {
        (0..x.len())
            .map(|i| x[i] + if i >= late { y[i - late] } else { 0.0 })
            .collect()
    };
    assert!(measure(&x, &y).echo_db < -20.0);
    assert!(measure(&x, &sum(0)).echo_db < -20.0);
    let late = measure(&x, &sum(latency));
    assert!(late.echo_db > -12.0, "{late:?}");
    assert!((late.echo_ms.abs() - 25.0).abs() < 0.5, "{late:?}");
}

#[test]
fn band_gains_are_off_unless_asked_for() {
    let mut chain = Chain::new(SR, &Preset::YoutubeNarration.settings());
    let ns = chain.noise_suppressor_mut().unwrap();
    assert_eq!(ns.method(), NoiseMethod::Blend);
}

#[test]
fn band_gains_keep_the_latency_and_reduce_noise() {
    nv_dsp::prepare_audio_thread();
    let x = voice(5.0);
    let y = reduce(&x, 100.0, NoiseMethod::BandGains);
    let c = measure(&x, &y);
    assert_eq!(c.lag, 0);
    assert!(c.pause_db < -10.0, "{c:?}");

    // White noise only: turned down as much as with its own output.
    let noise = white_noise(0.01, 3 * SR as usize, 3);
    let level = |m| rms_db(&reduce(&noise, 100.0, m)[SR as usize..]) - rms_db(&noise);
    let (gains, blend) = (level(NoiseMethod::BandGains), level(NoiseMethod::Blend));
    assert!(gains < blend + 3.0, "{gains} {blend}");
}

#[test]
fn band_gains_give_the_input_back_when_nothing_is_removed() {
    let x = voice(1.0);
    let y = reduce(&x, 0.0, NoiseMethod::BandGains);
    assert_eq!(x, y);

    // A change of method or amount does not click: no step larger than the signal's own.
    let mut ns = NoiseSuppressor::new(SR, 50.0).unwrap();
    let tone = sine(200.0, -12.0, SR, 2.0);
    let mut blocks = 0;
    let y = lined_up(&tone, ns.latency(), |b| {
        blocks += 1;
        match blocks {
            100 => ns.set_method(NoiseMethod::BandGains),
            200 => ns.set_amount_pct(0.0),
            300 => ns.set_amount_pct(100.0),
            400 => ns.set_method(NoiseMethod::Blend),
            _ => {}
        }
        ns.process(b);
    });
    let step = |v: &[f32]| {
        v.windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0, f32::max)
    };
    assert!(step(&y) < 1.5 * step(&tone), "{} {}", step(&y), step(&tone));
    assert_eq!(ns.fault(), None);
}
