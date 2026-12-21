//! "Norse Voice Mix": the live mix as a PipeWire source other programs can record from (D17.54,
//! research 07 §2.1 point 3).
//!
//! While the switch is on, the engine publishes a stereo 48 kHz `Audio/Source` node named
//! [`VOICE_MIX_NODE`] ("Norse Voice Mix"). It carries what `Mix.wav` would record: every open
//! device's processed channels placed by their strips, the soundboard (pads not set to
//! Headphones only, and routed to the mix), the mix fader and the mix limiter, all through the
//! recorder's own [`MixBus`]. Without a microphone it carries silence, and the node stays.
//!
//! # Threads and rings
//!
//! * Each device's meter thread pushes its processed frames into a [`VoiceMixTap`] (a lock-free
//!   `rtrb` ring; whole frames, no allocation, no lock; a full ring drops and counts).
//! * The soundboard mixer pushes its mix into another ring, whoever owns the mixer.
//! * One `nv-voice-mix` thread, only while the switch is on, pulls a block from every ring, mixes
//!   it and pushes it to the node's ring. The node's real-time callback only copies from that
//!   ring (zero-padded when it runs dry).
//!
//! # Clocks
//!
//! Every device has its own clock, and the meter threads deliver in ticks of 1/30 s. Each input
//! waits until it holds [`PREFILL_FRAMES`] before it joins (a jitter buffer), gives silence and
//! waits again when it runs dry, and drops back to the prefill when it grows past
//! [`HIGH_FRAMES`] (a faster device, or nobody listening). Nothing ever waits on an audio thread.
//! When no program reads the node, PipeWire does not run it; the mixing then goes on at the wall
//! clock's pace and its output is thrown away, so the inputs stay fresh.

use crate::SAMPLE_RATE;
use crate::backend::{AudioBackend, AudioError, VirtualSource};
use crate::mix_bus::{MixBus, new_panners};
use crate::recorder::{Control, DeviceMix, MixLimiterControl};
use nv_dsp::GainPan;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The node's `node.name`. The engine never captures a node of this name (D17.54).
pub const VOICE_MIX_NODE: &str = "norse_voice.mix";

/// The node's `node.description`, what OBS, Discord and Audacity show.
pub const VOICE_MIX_DESCRIPTION: &str = "Norse Voice Mix";

/// Why the source is off when PipeWire took its node away.
pub(crate) const NODE_GONE: &str =
    "PipeWire took the Norse Voice Mix source away; switch it on again to bring it back";

/// Frames mixed per block.
pub const CHUNK_FRAMES: usize = 256;

/// Frames the mixer keeps queued for the node (about 21 ms).
const OUT_AHEAD_FRAMES: usize = 1024;

/// The node ring, in stereo frames.
const OUT_RING_FRAMES: usize = 8192;

/// The most channels a device tap carries.
const MAX_TAP_CHANNELS: usize = 8;

/// A device ring, in frames (at [`MAX_TAP_CHANNELS`]).
const DEVICE_RING_FRAMES: usize = 16_384;

/// One meter tick of frames at 48 kHz.
const TICK_FRAMES: usize = (SAMPLE_RATE / nv_ipc::MAX_METER_RATE) as usize;

/// What a device input holds before it joins the mix (two meter ticks, about 67 ms).
pub const PREFILL_FRAMES: usize = TICK_FRAMES * 2;

/// Above this a device input drops back to [`PREFILL_FRAMES`] (five meter ticks).
pub const HIGH_FRAMES: usize = TICK_FRAMES * 5;

/// The soundboard comes in blocks of 512 (or a recording's chunks): a smaller jitter buffer.
const SB_PREFILL_FRAMES: usize = 1024;

/// Above this the soundboard input drops back to [`SB_PREFILL_FRAMES`].
const SB_HIGH_FRAMES: usize = 8192;

/// The soundboard ring, in stereo frames.
const SB_RING_FRAMES: usize = 16_384;

/// How long the node may go unread before the mixer paces itself by the wall clock.
const IDLE_AFTER: Duration = Duration::from_millis(60);

/// How long the mixer sleeps between looks at the rings.
const POLL: Duration = Duration::from_millis(2);

/// What the meter thread and the mix thread share about one device tap.
#[derive(Debug, Default)]
struct TapShared {
    /// Interleaved channels of what is pushed; 0 until the device's format is known.
    channels: AtomicU16,
    /// Cleared when the mix lets go of the device; the meter thread then drops the tap.
    active: AtomicBool,
    /// Frames dropped because the ring was full.
    dropped: AtomicU64,
}

/// The meter thread's end of one device's ring into the live mix. Real-time safe.
pub struct VoiceMixTap {
    tx: rtrb::Producer<f32>,
    shared: Arc<TapShared>,
}

impl VoiceMixTap {
    /// True while the mix still reads it.
    pub fn is_active(&self) -> bool {
        self.shared.active.load(Ordering::Acquire) && !self.tx.is_abandoned()
    }

    /// Pushes processed interleaved frames (`channels` wide) without allocating or locking. A
    /// ring that is full drops the whole block and counts it.
    pub fn push(&mut self, samples: &[f32], channels: u16) {
        let ch = usize::from(channels);
        if ch == 0 || ch > MAX_TAP_CHANNELS || !self.is_active() {
            return;
        }
        if self.shared.channels.load(Ordering::Relaxed) != channels {
            self.shared.channels.store(channels, Ordering::Release);
        }
        let whole = samples.len() / ch * ch;
        if whole == 0 {
            return;
        }
        let Ok(mut chunk) = self.tx.write_chunk(whole) else {
            self.shared
                .dropped
                .fetch_add((whole / ch) as u64, Ordering::Relaxed);
            return;
        };
        let (a, b) = chunk.as_mut_slices();
        let split = a.len().min(whole);
        a[..split].copy_from_slice(&samples[..split]);
        b[..whole - split].copy_from_slice(&samples[split..whole]);
        chunk.commit_all();
    }
}

/// A new ring pair for one device: the tap for its meter thread, the input for the mixer.
fn device_ring(device: &str, mix: Arc<DeviceMix>) -> (VoiceMixTap, Input) {
    let (tx, rx) = rtrb::RingBuffer::new(DEVICE_RING_FRAMES * MAX_TAP_CHANNELS);
    let shared = Arc::new(TapShared {
        active: AtomicBool::new(true),
        ..TapShared::default()
    });
    let tap = VoiceMixTap {
        tx,
        shared: Arc::clone(&shared),
    };
    let input = Input {
        device: device.to_owned(),
        rx,
        shared,
        mix,
        channels: 0,
        panners: Vec::new(),
        buf: Vec::new(),
        primed: false,
    };
    (tap, input)
}

/// A tap and the ring behind it, for tests that read what a device gives the mix.
#[cfg(test)]
pub(crate) fn test_tap() -> (VoiceMixTap, rtrb::Consumer<f32>) {
    let (tap, input) = device_ring("test", Arc::default());
    (tap, input.rx)
}

/// The mixer's end of one device ring.
struct Input {
    device: String,
    rx: rtrb::Consumer<f32>,
    shared: Arc<TapShared>,
    mix: Arc<DeviceMix>,
    channels: usize,
    panners: Vec<GainPan>,
    buf: Vec<f32>,
    primed: bool,
}

/// Counters of the mixer, read for the status.
#[derive(Debug, Default)]
struct Stats {
    /// Times an input ran dry and gave silence.
    underruns: AtomicU64,
    /// Times an input grew too far ahead and was cut back.
    skips: AtomicU64,
}

/// Throws away `samples` samples from `rx`.
fn discard(rx: &mut rtrb::Consumer<f32>, samples: usize) {
    let n = samples.min(rx.slots());
    if n > 0
        && let Ok(chunk) = rx.read_chunk(n)
    {
        chunk.commit_all();
    }
}

/// Reads exactly `dst.len()` samples (the caller checked that they are there).
fn read_into(rx: &mut rtrb::Consumer<f32>, dst: &mut [f32]) {
    let n = dst.len();
    if n == 0 {
        return;
    }
    match rx.read_chunk(n) {
        Ok(chunk) => {
            let (a, b) = chunk.as_slices();
            let split = a.len().min(n);
            dst[..split].copy_from_slice(&a[..split]);
            dst[split..].copy_from_slice(&b[..n - split]);
            chunk.commit_all();
        }
        Err(_) => dst.fill(0.0),
    }
}

/// Fills `dst` (whole frames of `ch` channels) from a jitter-buffered ring: nothing until
/// `prefill` frames are there, then a block at a time; silence and a new prefill when it runs
/// dry; cut back to `prefill` when it holds more than `high`. Returns false when it gave only
/// silence.
#[allow(clippy::too_many_arguments)]
fn pull_buffered(
    rx: &mut rtrb::Consumer<f32>,
    ch: usize,
    primed: &mut bool,
    prefill: usize,
    high: usize,
    dst: &mut [f32],
    stats: &Stats,
) -> bool {
    let frames = dst.len() / ch;
    let mut avail = rx.slots() / ch;
    if !*primed {
        if avail < prefill.max(frames) {
            dst.fill(0.0);
            return false;
        }
        *primed = true;
    }
    if avail > high {
        discard(rx, (avail - prefill) * ch);
        avail = prefill;
        stats.skips.fetch_add(1, Ordering::Relaxed);
    }
    if avail >= frames {
        read_into(rx, dst);
    } else {
        read_into(rx, &mut dst[..avail * ch]);
        dst[avail * ch..].fill(0.0);
        *primed = false;
        stats.underruns.fetch_add(1, Ordering::Relaxed);
    }
    true
}

/// What the control thread tells the mix thread.
enum MixMsg {
    Add(Box<Input>),
    Remove(String),
}

struct Running {
    stop: Arc<AtomicBool>,
    ended: Arc<AtomicBool>,
    ctrl_tx: rtrb::Producer<MixMsg>,
    stats: Arc<Stats>,
    thread: Option<JoinHandle<()>>,
    node: String,
    devices: BTreeMap<String, Arc<TapShared>>,
}

/// The control thread's handle on the live mix. Zero threads and no node while it is off.
#[derive(Default)]
pub struct EngineVoiceMix {
    running: Option<Running>,
    error: Option<String>,
}

/// A snapshot for [`crate::proto::Report::VoiceMix`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VoiceMixSnapshot {
    /// The switch.
    pub on: bool,
    /// The node's name, while it exists.
    pub node: Option<String>,
    /// The devices in the mix.
    pub devices: Vec<String>,
    /// Why it could not start or stopped, in plain English.
    pub error: Option<String>,
    /// Times a device input ran dry since it was switched on.
    pub underruns: u64,
    /// Frames thrown away (inputs too far ahead, or full rings) since it was switched on.
    pub dropped: u64,
}

impl EngineVoiceMix {
    /// Off.
    pub fn new() -> Self {
        Self::default()
    }

    /// True while the node is published and the mix thread runs.
    pub fn is_on(&self) -> bool {
        self.running.is_some()
    }

    /// Publishes the node through `backend` and starts the mix thread. Returns the soundboard's
    /// ring end (its mix goes in there). Starting it twice changes nothing. `on_gone` runs on
    /// the mix thread when the node goes away by itself.
    pub fn start(
        &mut self,
        backend: &mut dyn AudioBackend,
        fader: Arc<Control>,
        limiter: Arc<MixLimiterControl>,
        on_gone: impl FnOnce() + Send + 'static,
    ) -> Result<Option<rtrb::Producer<f32>>, AudioError> {
        self.reap();
        if self.running.is_some() {
            return Ok(None);
        }
        self.error = None;
        let (out_tx, out_rx) = rtrb::RingBuffer::new(OUT_RING_FRAMES * 2);
        let source =
            match backend.open_virtual_source(VOICE_MIX_NODE, VOICE_MIX_DESCRIPTION, out_rx) {
                Ok(s) => s,
                Err(e) => {
                    self.error = Some(e.0.clone());
                    return Err(e);
                }
            };
        let node = source.node_name();
        let (sb_tx, sb_rx) = rtrb::RingBuffer::new(SB_RING_FRAMES * 2);
        let (ctrl_tx, ctrl_rx) = rtrb::RingBuffer::new(64);
        let stop = Arc::new(AtomicBool::new(false));
        let ended = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(Stats::default());
        let thread = {
            let (stop, ended, stats) = (Arc::clone(&stop), Arc::clone(&ended), Arc::clone(&stats));
            std::thread::Builder::new()
                .name("nv-voice-mix".into())
                .spawn(move || {
                    let mut mixer = LiveMixer::new(fader, limiter, stats);
                    mix_loop(&mut mixer, source, out_tx, sb_rx, ctrl_rx, &stop, &ended);
                    if ended.load(Ordering::Acquire) {
                        on_gone();
                    }
                })
                .map_err(|e| AudioError(format!("no thread for the Norse Voice Mix: {e}")))?
        };
        self.running = Some(Running {
            stop,
            ended,
            ctrl_tx,
            stats,
            thread: Some(thread),
            node,
            devices: BTreeMap::new(),
        });
        Ok(Some(sb_tx))
    }

    /// Stops the mix thread and takes the node away. Every tap goes inactive (the meter threads
    /// drop them on their next tick).
    pub fn stop(&mut self) {
        if let Some(mut r) = self.running.take() {
            for shared in r.devices.values() {
                shared.active.store(false, Ordering::Release);
            }
            r.stop.store(true, Ordering::Release);
            if let Some(t) = r.thread.take() {
                t.thread().unpark();
                let _ = t.join();
            }
        }
        self.error = None;
    }

    /// Takes in `device`: gives the tap to hand to its meter thread. `None` while off or when it
    /// is in already.
    pub fn add_device(&mut self, device: &str, mix: Arc<DeviceMix>) -> Option<VoiceMixTap> {
        self.reap();
        let r = self.running.as_mut()?;
        if r.devices.contains_key(device) {
            return None;
        }
        let (tap, input) = device_ring(device, mix);
        let shared = Arc::clone(&input.shared);
        if r.ctrl_tx.push(MixMsg::Add(Box::new(input))).is_err() {
            return None;
        }
        r.devices.insert(device.to_owned(), shared);
        Some(tap)
    }

    /// Lets go of `device` (closed or gone).
    pub fn remove_device(&mut self, device: &str) -> bool {
        let Some(r) = self.running.as_mut() else {
            return false;
        };
        let Some(shared) = r.devices.remove(device) else {
            return false;
        };
        shared.active.store(false, Ordering::Release);
        let _ = r.ctrl_tx.push(MixMsg::Remove(device.to_owned()));
        true
    }

    /// True when `device` is in the mix.
    pub fn has_device(&self, device: &str) -> bool {
        self.running
            .as_ref()
            .is_some_and(|r| r.devices.contains_key(device))
    }

    /// Notices a mix thread that ended by itself (PipeWire took the node away): the switch is
    /// then off, with the reason. True when that happened just now.
    pub fn reap(&mut self) -> bool {
        let ended = self
            .running
            .as_ref()
            .is_some_and(|r| r.ended.load(Ordering::Acquire));
        if ended {
            self.stop();
            self.error = Some(NODE_GONE.into());
        }
        ended
    }

    /// The state now.
    pub fn snapshot(&self) -> VoiceMixSnapshot {
        match &self.running {
            None => VoiceMixSnapshot {
                error: self.error.clone(),
                ..VoiceMixSnapshot::default()
            },
            Some(r) => VoiceMixSnapshot {
                on: true,
                node: Some(r.node.clone()),
                devices: r.devices.keys().cloned().collect(),
                error: self.error.clone(),
                underruns: r.stats.underruns.load(Ordering::Relaxed),
                dropped: r.stats.skips.load(Ordering::Relaxed)
                    + r.devices
                        .values()
                        .map(|s| s.dropped.load(Ordering::Relaxed))
                        .sum::<u64>(),
            },
        }
    }
}

impl Drop for EngineVoiceMix {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The mixing itself, separate from the thread so tests can drive it block by block.
pub(crate) struct LiveMixer {
    inputs: Vec<Input>,
    bus: MixBus,
    fader: Arc<Control>,
    limiter: Arc<MixLimiterControl>,
    stats: Arc<Stats>,
    sb_buf: Vec<f32>,
    sb_primed: bool,
}

impl LiveMixer {
    fn new(fader: Arc<Control>, limiter: Arc<MixLimiterControl>, stats: Arc<Stats>) -> Self {
        Self {
            inputs: Vec::new(),
            bus: MixBus::new(SAMPLE_RATE, CHUNK_FRAMES),
            fader,
            limiter,
            stats,
            sb_buf: vec![0.0; CHUNK_FRAMES * 2],
            sb_primed: false,
        }
    }

    fn apply(&mut self, msg: MixMsg) {
        match msg {
            MixMsg::Add(input) => {
                self.inputs.retain(|i| i.device != input.device);
                self.inputs.push(*input);
            }
            MixMsg::Remove(device) => self.inputs.retain(|i| i.device != device),
        }
    }

    /// Mixes one block of `out.len() / 2` stereo frames.
    fn mix(&mut self, sb_rx: &mut rtrb::Consumer<f32>, out: &mut [f32]) {
        let frames = out.len() / 2;
        out.fill(0.0);
        // A device whose meter thread ended (the device went away) leaves the mix.
        self.inputs
            .retain(|i| !(i.rx.is_abandoned() && i.rx.slots() == 0));
        for input in &mut self.inputs {
            let ch = usize::from(input.shared.channels.load(Ordering::Acquire));
            if ch == 0 || ch > MAX_TAP_CHANNELS {
                continue;
            }
            if ch != input.channels {
                // The format is known now, or it changed: then what is queued has the old
                // width and is thrown away.
                if input.channels != 0 {
                    discard(&mut input.rx, usize::MAX);
                }
                input.channels = ch;
                input.panners = new_panners(SAMPLE_RATE, &input.mix, ch);
                input.primed = false;
            }
            input.buf.resize(frames * ch, 0.0);
            if pull_buffered(
                &mut input.rx,
                ch,
                &mut input.primed,
                PREFILL_FRAMES,
                HIGH_FRAMES,
                &mut input.buf,
                &self.stats,
            ) {
                self.bus.add_device(
                    out,
                    frames,
                    &input.mix,
                    ch,
                    &input.buf,
                    &mut input.panners,
                    |_| false,
                );
            }
        }
        self.sb_buf.resize(frames * 2, 0.0);
        let sb = pull_buffered(
            sb_rx,
            2,
            &mut self.sb_primed,
            SB_PREFILL_FRAMES,
            SB_HIGH_FRAMES,
            &mut self.sb_buf,
            &Stats::default(),
        );
        self.bus.finish(
            out,
            frames,
            sb.then_some(&self.sb_buf[..]),
            self.fader.get(),
            self.limiter.effective(),
        );
    }
}

fn mix_loop(
    mixer: &mut LiveMixer,
    source: Box<dyn VirtualSource>,
    mut out_tx: rtrb::Producer<f32>,
    mut sb_rx: rtrb::Consumer<f32>,
    mut ctrl_rx: rtrb::Consumer<MixMsg>,
    stop: &AtomicBool,
    ended: &AtomicBool,
) {
    nv_dsp::prepare_audio_thread();
    let mut block = vec![0.0f32; CHUNK_FRAMES * 2];
    let chunk_dur = Duration::from_secs_f64(CHUNK_FRAMES as f64 / f64::from(SAMPLE_RATE));
    let ring_cap = out_tx.slots();
    let mut last_read = Instant::now();
    let mut last_slots = out_tx.slots();
    let mut idle_next = Instant::now();
    while !stop.load(Ordering::Acquire) {
        while let Ok(msg) = ctrl_rx.pop() {
            mixer.apply(msg);
        }
        if source.is_ended() || out_tx.is_abandoned() {
            ended.store(true, Ordering::Release);
            break;
        }
        let now = Instant::now();
        let slots = out_tx.slots();
        if slots > last_slots {
            last_read = now; // the node is being read
        }
        let queued = ring_cap.saturating_sub(slots);
        if queued < OUT_AHEAD_FRAMES * 2 && slots >= block.len() {
            mixer.mix(&mut sb_rx, &mut block);
            if let Ok(mut chunk) = out_tx.write_chunk(block.len()) {
                let (a, b) = chunk.as_mut_slices();
                let split = a.len().min(block.len());
                a[..split].copy_from_slice(&block[..split]);
                b[..block.len() - split].copy_from_slice(&block[split..]);
                chunk.commit_all();
            }
            last_slots = out_tx.slots();
            idle_next = now + chunk_dur;
            continue;
        }
        last_slots = slots;
        if now.duration_since(last_read) >= IDLE_AFTER {
            // Nobody reads the node: keep time by the wall clock so the inputs stay fresh.
            let mut caught_up = 0;
            while idle_next <= now && caught_up < 32 {
                mixer.mix(&mut sb_rx, &mut block);
                idle_next += chunk_dur;
                caught_up += 1;
            }
            if idle_next <= now {
                idle_next = now + chunk_dur;
            }
        }
        std::thread::park_timeout(POLL);
    }
    drop(out_tx);
    drop(source);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(frames: usize, ch: usize, level: f32) -> Vec<f32> {
        (0..frames)
            .flat_map(|f| {
                let x = level * (std::f32::consts::TAU * 1000.0 * f as f32 / 48_000.0).sin();
                std::iter::repeat_n(x, ch)
            })
            .collect()
    }

    fn peak(xs: &[f32]) -> f32 {
        xs.iter().fold(0.0f32, |m, x| m.max(x.abs()))
    }

    #[test]
    fn a_tap_waits_for_its_prefill_then_mixes_and_gives_silence_when_dry() {
        let stats = Arc::new(Stats::default());
        let mut mixer = LiveMixer::new(Arc::default(), Arc::default(), Arc::clone(&stats));
        let (mut tap, input) = device_ring("mic", Arc::default());
        mixer.apply(MixMsg::Add(Box::new(input)));
        let (_sb_tx, mut sb_rx) = rtrb::RingBuffer::new(1024);
        let mut out = vec![0.0; CHUNK_FRAMES * 2];
        // Less than the prefill: silence.
        tap.push(&tone(PREFILL_FRAMES - CHUNK_FRAMES, 1, 0.25), 1);
        mixer.mix(&mut sb_rx, &mut out);
        assert_eq!(peak(&out), 0.0);
        tap.push(&tone(CHUNK_FRAMES * 4, 1, 0.25), 1);
        mixer.mix(&mut sb_rx, &mut out);
        mixer.mix(&mut sb_rx, &mut out);
        assert!(peak(&out) > 0.1, "{}", peak(&out));
        // Drain it dry: silence and one underrun.
        for _ in 0..PREFILL_FRAMES / CHUNK_FRAMES + 4 {
            mixer.mix(&mut sb_rx, &mut out);
        }
        assert_eq!(peak(&out), 0.0);
        assert!(stats.underruns.load(Ordering::Relaxed) >= 1);
    }

    #[test]
    fn an_input_far_ahead_is_cut_back_to_the_prefill() {
        let stats = Arc::new(Stats::default());
        let mut mixer = LiveMixer::new(Arc::default(), Arc::default(), Arc::clone(&stats));
        let (mut tap, input) = device_ring("mic", Arc::default());
        mixer.apply(MixMsg::Add(Box::new(input)));
        let (_sb_tx, mut sb_rx) = rtrb::RingBuffer::new(1024);
        tap.push(&tone(HIGH_FRAMES + TICK_FRAMES, 2, 0.1), 2);
        let mut out = vec![0.0; CHUNK_FRAMES * 2];
        mixer.mix(&mut sb_rx, &mut out);
        assert_eq!(stats.skips.load(Ordering::Relaxed), 1);
        assert_eq!(
            mixer.inputs[0].rx.slots() / 2,
            PREFILL_FRAMES - CHUNK_FRAMES
        );
    }

    #[test]
    fn a_device_whose_meter_thread_ended_leaves_the_mix() {
        let mut mixer = LiveMixer::new(Arc::default(), Arc::default(), Arc::default());
        let (tap, input) = device_ring("mic", Arc::default());
        mixer.apply(MixMsg::Add(Box::new(input)));
        let (_sb_tx, mut sb_rx) = rtrb::RingBuffer::new(1024);
        let mut out = vec![0.0; CHUNK_FRAMES * 2];
        mixer.mix(&mut sb_rx, &mut out);
        assert_eq!(mixer.inputs.len(), 1);
        drop(tap);
        mixer.mix(&mut sb_rx, &mut out);
        assert!(mixer.inputs.is_empty());
    }
}
