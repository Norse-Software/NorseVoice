//! "Apply voice effect…" (VX7): a voice effect on the raw tracks of a finished take, and the mix
//! put together again from the voices.
//!
//! Each voice goes through the same pieces as while recording: the voice chain
//! ([`nv_dsp::Chain`]), the voice effect ([`nv_dsp::VoiceFx`]), the fader and pan
//! ([`nv_dsp::GainPan`]), then the Soundboard track, the mix fader and the mix limiter
//! ([`nv_dsp::Limiter`]). Two things differ from the live path, both because the whole recording
//! is at hand:
//!
//! * **No delay.** The effect is 25 ms late (and the chain and the limiter a little), so that
//!   much is read ahead and thrown away: every file has the length of its raw track and lines up
//!   with it.
//! * **No fade-in.** The effect is warmed up on silence first, so it is fully on from the first
//!   sample.

use crate::Control;
use crate::jobs::{
    Fail, JobDone, JobResult, SeekWavReader, State, Throttle, check_inside, restrict,
};
use crate::sandbox::{Net, Policy};
use crate::{CANCEL, Out, SUSPEND};
use nv_dsp::{
    Chain, ChainSettings, GainPan, Limiter, LimiterParams, Stage, VoiceFx, VoiceFxParams,
    VoiceFxSettings, db_to_lin,
};
use nv_ipc::worker::{FailKind, FromWorker, VoiceFxJob, VoiceFxVoice};
use nv_record::{BextInfo, CivilTime, DEFAULT_RF64_LIMIT, Format, SampleFormat, WavWriter};
use std::path::{Path, PathBuf};

/// Frames per block.
const BLOCK: usize = 4096;
/// Silence run through the effect before the audio: longer than its warm-up (75 ms) and fade
/// (30 ms).
const WARM_UP_S: f64 = 0.25;
/// Audio before a preview that is run through and thrown away, so the compressor, an echo and a
/// room sound as they do in the whole take.
const LEAD_IN_S: f64 = 3.0;
/// Two tracks are the same voice (a receiver in Merged mode records it twice) when their
/// difference is this much quieter than they are (-40 dB).
const SAME_VOICE: f64 = 1e-4;

fn audio(e: String) -> Fail {
    Fail(FailKind::Audio, e)
}

fn value<T: serde::de::DeserializeOwned>(v: &serde_json::Value, what: &str) -> Result<T, Fail> {
    serde_json::from_value(v.clone()).map_err(|e| Fail::invalid(format!("bad {what}: {e}")))
}

fn stopped(control: &Control) -> Result<(), Fail> {
    match control.get() {
        CANCEL => Err(Fail(FailKind::Cancelled, "cancelled".into())),
        SUSPEND => Err(Fail(FailKind::Suspended, "suspended".into())),
        _ => Ok(()),
    }
}

fn writer(path: &Path, channels: u16, rate: u32) -> Result<WavWriter, Fail> {
    // Left over when a job starts over (it was stopped by a recording). It is in the scratch
    // folder (`check_inside`), and the writer refuses to overwrite.
    let _ = std::fs::remove_file(path);
    WavWriter::create(
        path,
        Format {
            sample_format: SampleFormat::Float32,
            channels,
            rate,
        },
        BextInfo {
            description: String::new(),
            start: CivilTime {
                year: 1970,
                month: 1,
                day: 1,
                hour: 0,
                minute: 0,
                second: 0,
            },
            time_reference: 0,
        },
        DEFAULT_RF64_LIMIT,
    )
    .map_err(|e| Fail(FailKind::Io, format!("create {}: {e}", path.display())))
}

fn write(w: &mut WavWriter, samples: &[f32]) -> Result<(), Fail> {
    w.write_f32(samples)
        .map_err(|e| Fail(FailKind::Io, format!("write the version: {e}")))
}

/// One file channel's processing.
struct Strip {
    chain: Option<Chain>,
    fx: Option<VoiceFx>,
}

impl Strip {
    fn process(&mut self, mono: &mut [f32]) {
        if let Some(c) = &mut self.chain {
            c.process(mono);
        }
        if let Some(fx) = &mut self.fx {
            fx.process(mono);
        }
    }

    fn latency(&self) -> usize {
        self.chain.as_ref().map_or(0, Chain::latency) + self.fx.as_ref().map_or(0, Stage::latency)
    }
}

/// One voice, read in order: each block comes out in time with the raw track.
struct Voice {
    reader: SeekWavReader,
    channels: usize,
    strips: Vec<Strip>,
    /// The next frame to read (past the end is silence).
    next: u64,
    read: Vec<f32>,
    mono: Vec<f32>,
    /// The last block, interleaved.
    out: Vec<f32>,
    writer: Option<WavWriter>,
    output: Option<PathBuf>,
    /// Frames of `out` files still to write.
    left: u64,
    /// Its place in the mix; `None` when the same voice is in the mix already.
    pan: Option<GainPan>,
}

impl Voice {
    /// Opens a voice ready to give the frame `from`.
    fn open(v: &VoiceFxVoice, params: VoiceFxParams, from: u64, to: u64) -> Result<Voice, Fail> {
        let reader = SeekWavReader::open(&v.input).map_err(audio)?;
        let (rate, channels) = (reader.sample_rate, usize::from(reader.channels));
        let chain: Option<ChainSettings> = v
            .chain
            .as_ref()
            .map(|c| value(c, "voice settings"))
            .transpose()?;
        let strips: Vec<Strip> = (0..channels)
            .map(|_| Strip {
                chain: chain.as_ref().map(|c| Chain::new(rate, c)),
                fx: v
                    .output
                    .is_some()
                    .then(|| VoiceFx::new(rate, VoiceFxSettings::custom(params))),
            })
            .collect();
        let latency = strips.iter().map(Strip::latency).max().unwrap_or(0);
        let writer = match &v.output {
            Some(p) => Some(writer(p, reader.channels, rate)?),
            None => None,
        };
        let left = to.min(reader.frames).saturating_sub(from);
        let lead = ((LEAD_IN_S * f64::from(rate)) as u64).min(from);
        let mut voice = Voice {
            channels,
            strips,
            next: from - lead,
            read: Vec::new(),
            mono: vec![0.0; BLOCK],
            out: Vec::new(),
            writer,
            output: v.output.clone(),
            left,
            pan: Some(GainPan::new(rate, v.gain_db, v.pan)),
            reader,
        };
        let mut silence = (WARM_UP_S * f64::from(rate)) as usize;
        while silence > 0 {
            let n = silence.min(BLOCK);
            voice.run(n, true)?;
            silence -= n;
        }
        let mut skip = lead as usize + latency;
        while skip > 0 {
            let n = skip.min(BLOCK);
            voice.run(n, false)?;
            skip -= n;
        }
        Ok(voice)
    }

    /// Processes `n` more frames (at most [`BLOCK`]) into `out`: of the file, or of silence.
    fn run(&mut self, n: usize, silence: bool) -> Result<(), Fail> {
        let need = n * self.channels;
        if silence {
            self.read.clear();
        } else {
            self.reader
                .read_frames_into(self.next, n as u64, &mut self.read)
                .map_err(audio)?;
            self.next += n as u64;
        }
        self.read.resize(need, 0.0);
        self.out.resize(need, 0.0);
        for (c, strip) in self.strips.iter_mut().enumerate() {
            let mono = &mut self.mono[..n];
            for (dst, frame) in mono.iter_mut().zip(self.read.chunks_exact(self.channels)) {
                *dst = frame[c];
            }
            strip.process(mono);
            for (frame, src) in self.out.chunks_exact_mut(self.channels).zip(mono.iter()) {
                frame[c] = *src;
            }
        }
        Ok(())
    }

    fn write_block(&mut self, n: usize) -> Result<(), Fail> {
        let keep = (n as u64).min(self.left) as usize;
        self.left -= keep as u64;
        match &mut self.writer {
            Some(w) if keep > 0 => write(w, &self.out[..keep * self.channels]),
            _ => Ok(()),
        }
    }

    /// Adds the last block to the stereo `bus`: the average of its channels, placed by its strip.
    fn mix_into(&mut self, n: usize, bus: &mut [f32]) {
        let Some(pan) = &mut self.pan else { return };
        let mono = &mut self.mono[..n];
        for (dst, frame) in mono.iter_mut().zip(self.out.chunks_exact(self.channels)) {
            *dst = frame.iter().sum::<f32>() / self.channels as f32;
        }
        pan.mix_into(mono, &mut bus[..n * 2]);
    }

    fn faulty(&self) -> bool {
        self.strips.iter().any(|s| {
            s.chain.as_ref().is_some_and(|c| c.first_fault().is_some())
                || s.fx.as_ref().is_some_and(|f| Stage::fault(f).is_some())
        })
    }
}

/// Whether two raw tracks hold the same voice between `from` and `to`.
fn same_voice(a: &Path, b: &Path, from: u64, to: u64, control: &Control) -> Result<bool, Fail> {
    let mut ra = SeekWavReader::open(a).map_err(audio)?;
    let mut rb = SeekWavReader::open(b).map_err(audio)?;
    if (ra.channels, ra.sample_rate, ra.frames) != (rb.channels, rb.sample_rate, rb.frames) {
        return Ok(false);
    }
    let (mut xa, mut xb) = (Vec::new(), Vec::new());
    let (mut energy, mut diff) = (0.0f64, 0.0f64);
    let mut at = from;
    let to = to.min(ra.frames);
    while at < to {
        stopped(control)?;
        let n = (48_000).min(to - at);
        ra.read_frames_into(at, n, &mut xa).map_err(audio)?;
        rb.read_frames_into(at, n, &mut xb).map_err(audio)?;
        let (mut e, mut d) = (0.0f64, 0.0f64);
        for (x, y) in xa.iter().zip(&xb) {
            let (x, y) = (f64::from(*x), f64::from(*y));
            e += x.mul_add(x, y * y) / 2.0;
            d += (x - y) * (x - y);
        }
        // Clearly two voices: no need to read on.
        if e / xa.len().max(1) as f64 > 1e-6 && d > 0.1 * e {
            return Ok(false);
        }
        energy += e;
        diff += d;
        at += n;
    }
    Ok(energy > 0.0 && diff <= SAME_VOICE * energy)
}

/// Runs the job.
pub(crate) fn apply(state: &State, j: &VoiceFxJob, control: &Control, out: &Out) -> JobResult {
    restrict(
        state,
        Policy {
            read: vec![j.take_dir.clone()],
            write: vec![j.scratch.clone()],
            gpu: Vec::new(),
            net: Net::Nothing,
        },
    );
    if !j.voices.iter().any(|v| v.output.is_some()) {
        return Err(Fail::invalid("no track to apply the voice effect to"));
    }
    for v in &j.voices {
        check_inside(&v.raw, &j.take_dir, "track")?;
        check_inside(&v.input, &j.take_dir, "track")?;
        if let Some(o) = &v.output {
            check_inside(o, &j.scratch, "output")?;
        }
    }
    if let Some(m) = &j.mix {
        check_inside(&m.recorded, &j.take_dir, "mix")?;
        check_inside(&m.output, &j.scratch, "output")?;
        if let Some(s) = &m.soundboard {
            check_inside(s, &j.take_dir, "Soundboard track")?;
        }
    }
    let params: VoiceFxParams = value(&j.params, "voice effect")?;
    let (from, to) = j
        .preview
        .map_or((0, u64::MAX), |p| (p.from_frame, p.to_frame));

    let mut voices = Vec::with_capacity(j.voices.len());
    for v in &j.voices {
        stopped(control)?;
        voices.push(Voice::open(v, params, from, to)?);
    }
    let rate = voices[0].reader.sample_rate;
    if voices.iter().any(|v| v.reader.sample_rate != rate) {
        return Err(audio("the tracks have different sample rates".into()));
    }

    // A receiver in Merged mode records one voice on two tracks: it is in the mix once, with the
    // effect when either track has it.
    if j.mix.is_some() {
        let has_fx =
            |i: usize| j.voices[i].output.is_some() || j.voices[i].input != j.voices[i].raw;
        for b in 1..voices.len() {
            for a in 0..b {
                if voices[a].pan.is_some()
                    && voices[b].pan.is_some()
                    && same_voice(&j.voices[a].raw, &j.voices[b].raw, from, to, control)?
                {
                    let drop = if has_fx(b) && !has_fx(a) { a } else { b };
                    voices[drop].pan = None;
                }
            }
        }
    }

    struct Mix {
        writer: WavWriter,
        soundboard: Option<SeekWavReader>,
        fader: f32,
        limiter: Option<Limiter>,
        /// Frames to throw away: the limiter's look-ahead.
        skip: usize,
        left: u64,
    }
    let mut mix = match &j.mix {
        None => None,
        Some(m) => {
            let recorded = SeekWavReader::open(&m.recorded).map_err(audio)?;
            let soundboard = m
                .soundboard
                .as_ref()
                .map(|p| SeekWavReader::open(p).map_err(audio))
                .transpose()?;
            if recorded.sample_rate != rate
                || recorded.channels != 2
                || soundboard
                    .as_ref()
                    .is_some_and(|s| s.sample_rate != rate || s.channels != 2)
            {
                return Err(audio("the mix does not match the voice tracks".into()));
            }
            let limiter: Option<LimiterParams> = m
                .limiter
                .as_ref()
                .map(|l| value(l, "mix limiter"))
                .transpose()?;
            let limiter = limiter.map(|l| Limiter::new(rate, 2, l));
            Some(Mix {
                writer: writer(&m.output, 2, rate)?,
                soundboard,
                fader: db_to_lin(m.fader_db),
                skip: limiter.as_ref().map_or(0, Stage::latency),
                limiter,
                left: to.min(recorded.frames).saturating_sub(from),
            })
        }
    };

    let total = voices
        .iter()
        .map(|v| v.left)
        .chain(mix.as_ref().map(|m| m.left + m.skip as u64))
        .max()
        .unwrap_or(0);
    if total == 0 {
        return Err(audio("there is no audio in that part of the take".into()));
    }
    let total_s = total as f64 / f64::from(rate);
    let mut throttle = Throttle::new();
    let mut bus = vec![0.0f32; BLOCK * 2];
    let mut sb = Vec::new();
    let mut done = 0u64;
    while done < total {
        stopped(control)?;
        let n = (BLOCK as u64).min(total - done) as usize;
        bus[..n * 2].fill(0.0);
        for v in &mut voices {
            v.run(n, false)?;
            if v.faulty() {
                return Err(audio(
                    "the voice effect could not be worked out for this recording".into(),
                ));
            }
            v.write_block(n)?;
            v.mix_into(n, &mut bus);
        }
        if let Some(m) = &mut mix {
            let bus = &mut bus[..n * 2];
            if let Some(r) = &mut m.soundboard {
                r.read_frames_into(from + done, n as u64, &mut sb)
                    .map_err(audio)?;
                for (dst, src) in bus.iter_mut().zip(&sb) {
                    *dst += src;
                }
            }
            for x in bus.iter_mut() {
                *x *= m.fader;
            }
            if let Some(l) = &mut m.limiter {
                l.process(bus);
            }
            let skip = m.skip.min(n);
            m.skip -= skip;
            let keep = ((n - skip) as u64).min(m.left) as usize;
            m.left -= keep as u64;
            write(&mut m.writer, &bus[skip * 2..(skip + keep) * 2])?;
        }
        done += n as u64;
        if throttle.ready(done == total) {
            out.send(&FromWorker::Progress {
                job: j.job,
                fraction: (done as f64 / total as f64) as f32,
                done_s: done as f64 / f64::from(rate),
                total_s,
            });
        }
    }

    let mut outputs = Vec::new();
    let finish = |w: WavWriter| {
        w.finish(&[])
            .map_err(|e| Fail(FailKind::Io, format!("finish the version: {e}")))
    };
    for v in voices {
        if let (Some(w), Some(p)) = (v.writer, v.output) {
            finish(w)?;
            outputs.push(p);
        }
    }
    if let (Some(m), Some(j)) = (mix, &j.mix) {
        finish(m.writer)?;
        outputs.push(j.output.clone());
    }
    Ok(JobDone::cpu(outputs, total_s, Some(1)))
}
