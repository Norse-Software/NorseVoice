//! A/B: two sets of strip settings and a click-free switch between them (research 05, 5.5).
//!
//! [`AbChain`] keeps one [`Chain`] per slot. Normally only the audible one runs. When you switch:
//!
//! 1. the other chain is reset and starts running beside the audible one, so its filters,
//!    envelopes and noise reduction settle on the real input ([`AB_WARMUP_MS`] plus the chain's
//!    latency); you still hear the old slot;
//! 2. then the output crossfades linearly from the old slot to the new one over
//!    [`AB_FADE_MS`]; the two chains get the same input, so a linear fade keeps the level;
//! 3. then the old chain stops.
//!
//! Both slots are delayed to the same latency (the larger of the two), so the switch never jumps
//! in time even when only one slot has noise reduction on. A sample-to-sample step during the
//! fade is at most the larger step of the two slots plus `|a - b| / fade length`; a test checks
//! that bound.
//!
//! The switch is a change to what is recorded (unlike Compare and Listen): the engine records the
//! output of `process` as usual, and the app makes the switch an undo step.

use crate::{Chain, ChainSettings, Fault, ListenStage, StageId};

/// How long the incoming slot runs unheard before the fade, in ms (plus its latency).
pub const AB_WARMUP_MS: f32 = 60.0;
/// Length of the crossfade, in ms.
pub const AB_FADE_MS: f32 = 30.0;
/// Sub-block size for the internal scratch buffers (any block size works).
const SUB: usize = 256;

/// One of the two A/B slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Slot {
    A,
    B,
}

impl Slot {
    fn index(self) -> usize {
        match self {
            Slot::A => 0,
            Slot::B => 1,
        }
    }

    fn from_index(i: usize) -> Slot {
        if i == 0 { Slot::A } else { Slot::B }
    }

    pub fn other(self) -> Slot {
        match self {
            Slot::A => Slot::B,
            Slot::B => Slot::A,
        }
    }
}

/// A delay line of a variable length up to a fixed capacity (no allocation after `new`).
#[derive(Debug)]
pub struct Delay {
    buf: Vec<f32>,
    pos: usize,
    len: usize,
}

impl Delay {
    /// Silence, for delays of up to `capacity - 1` samples; the delay itself starts at 0.
    pub fn new(capacity: usize) -> Self {
        Self {
            buf: vec![0.0; capacity.max(1)],
            pos: 0,
            len: 0,
        }
    }

    /// The delay in samples (at most the capacity less one).
    pub fn set_len(&mut self, len: usize) {
        self.len = len.min(self.buf.len().saturating_sub(1));
    }

    pub(crate) fn reset(&mut self) {
        self.buf.fill(0.0);
    }

    /// Always writes the input, so a new length has the right history at once. A length of 0
    /// passes the input bit for bit.
    pub fn run(&mut self, x: &mut [f32]) {
        let cap = self.buf.len();
        for v in x {
            self.buf[self.pos] = *v;
            if self.len > 0 {
                *v = self.buf[(self.pos + cap - self.len) % cap];
            }
            self.pos += 1;
            if self.pos == cap {
                self.pos = 0;
            }
        }
    }

    /// [`Self::run`] on channel `c` of `n_ch` interleaved channels.
    pub fn run_interleaved(&mut self, x: &mut [f32], c: usize, n_ch: usize) {
        for v in x.iter_mut().skip(c).step_by(n_ch.max(1)) {
            self.run(std::slice::from_mut(v));
        }
    }

    /// Writes `x` into the delay history without modifying `x`.
    pub(crate) fn feed_only(&mut self, x: &[f32]) {
        let cap = self.buf.len();
        for &v in x {
            self.buf[self.pos] = v;
            self.pos += 1;
            if self.pos == cap {
                self.pos = 0;
            }
        }
    }
}

/// Two strip settings and a click-free switch between them.
#[derive(Debug)]
pub struct AbChain {
    slots: [ChainSettings; 2],
    chains: [Chain; 2],
    comp: [Delay; 2],
    comp_listen: [Delay; 2],
    compare: bool,
    compare_delay: Delay,
    /// The slot heard when `mix` is 0.
    active: usize,
    /// The slot you asked for.
    wanted: usize,
    /// Whether the other chain runs (warming up or fading).
    other_running: bool,
    warm_left: usize,
    warmup: usize,
    /// 0 = only `active`, 1 = only the other.
    mix: f32,
    fade_step: f32,
    scratch_in: [f32; SUB],
    scratch_out: [f32; SUB],
    scratch_listen: [f32; SUB],
}

impl AbChain {
    /// Slot A is heard first.
    pub fn new(sample_rate: u32, a: &ChainSettings, b: &ChainSettings) -> Self {
        Self::from_chains(
            sample_rate,
            a,
            b,
            [Chain::new(sample_rate, a), Chain::new(sample_rate, b)],
        )
    }

    /// Low-delay monitor A/B pair (`latency() == 0`): uses [`Chain::new_low_delay`] for both
    /// slots, preserving click-free A/B switching on the low-delay monitor path.
    pub fn new_low_delay(sample_rate: u32, a: &ChainSettings, b: &ChainSettings) -> Self {
        Self::from_chains(
            sample_rate,
            a,
            b,
            [
                Chain::new_low_delay(sample_rate, a),
                Chain::new_low_delay(sample_rate, b),
            ],
        )
    }

    fn from_chains(
        sample_rate: u32,
        a: &ChainSettings,
        b: &ChainSettings,
        chains: [Chain; 2],
    ) -> Self {
        let cap = chains[0].max_latency() + 1;
        let sr = sample_rate as f32;
        let mut ab = Self {
            slots: [*a, *b],
            chains,
            comp: [Delay::new(cap), Delay::new(cap)],
            comp_listen: [Delay::new(cap), Delay::new(cap)],
            compare: false,
            compare_delay: Delay::new(cap),
            active: 0,
            wanted: 0,
            other_running: false,
            warm_left: 0,
            warmup: (AB_WARMUP_MS * 0.001 * sr) as usize,
            mix: 0.0,
            fade_step: 1.0 / (AB_FADE_MS * 0.001 * sr).max(1.0),
            scratch_in: [0.0; SUB],
            scratch_out: [0.0; SUB],
            scratch_listen: [0.0; SUB],
        };
        ab.compensate();
        ab
    }

    /// True when constructed with [`AbChain::new_low_delay`].
    pub fn is_low_delay(&self) -> bool {
        self.chains[0].is_low_delay()
    }

    /// The settings of a slot.
    pub fn slot(&self, slot: Slot) -> &ChainSettings {
        &self.slots[slot.index()]
    }

    /// Changes the settings of a slot (the audible one changes at once, as [`Chain::apply`]).
    pub fn set_slot(&mut self, slot: Slot, settings: &ChainSettings) {
        let i = slot.index();
        self.slots[i] = *settings;
        self.chains[i].apply(settings);
        self.compensate();
    }

    /// "Copy A to B" (or B to A).
    pub fn copy(&mut self, from: Slot, to: Slot) {
        let s = self.slots[from.index()];
        self.set_slot(to, &s);
    }

    /// The slot you hear, or will hear when a switch is under way.
    pub fn selected(&self) -> Slot {
        Slot::from_index(self.wanted)
    }

    /// The settings of the selected slot.
    pub fn settings(&self) -> &ChainSettings {
        &self.slots[self.wanted]
    }

    /// Whether a switch is still under way.
    pub fn is_switching(&self) -> bool {
        self.other_running
    }

    /// Switches to a slot (click-free, see the module docs). Never allocates.
    pub fn select(&mut self, slot: Slot) {
        let i = slot.index();
        self.wanted = i;
        if i != self.active && !self.other_running {
            let other = self.other();
            self.chains[other].reset();
            self.comp[other].reset();
            self.comp_listen[other].reset();
            self.other_running = true;
            self.warm_left = self.warmup + self.total_latency();
            self.mix = 0.0;
        }
    }

    /// Listen on both chains (see [`Chain::set_listen`]).
    pub fn set_listen(&mut self, stage: Option<ListenStage>) {
        for c in &mut self.chains {
            c.set_listen(stage);
        }
    }

    /// Current Listen stage on the active chain, if any.
    pub fn listen(&self) -> Option<ListenStage> {
        self.chains[self.active].listen()
    }

    /// Compare (monitor unprocessed, latency-aligned) on both chains. Never changes what
    /// [`AbChain::process`] or the main buffer of [`AbChain::process_listen`] outputs.
    pub fn set_compare(&mut self, on: bool) {
        self.compare = on;
        for c in &mut self.chains {
            c.set_compare(on);
        }
    }

    /// Whether Compare is active.
    pub fn compare(&self) -> bool {
        self.compare
    }

    /// Latency of the A/B chain in samples: the larger of the two slots.
    pub fn latency(&self) -> usize {
        self.total_latency()
    }

    /// The first fault of the audible chain.
    pub fn first_fault(&self) -> Option<(StageId, Fault)> {
        self.chains[self.active].first_fault()
    }

    /// The chain of a slot (for meters and faults).
    pub fn chain(&self, slot: Slot) -> &Chain {
        &self.chains[slot.index()]
    }

    pub fn chain_mut(&mut self, slot: Slot) -> &mut Chain {
        &mut self.chains[slot.index()]
    }

    /// Processes one mono block in place.
    pub fn process(&mut self, buf: &mut [f32]) {
        for chunk in buf.chunks_mut(SUB) {
            self.run(chunk, None);
        }
    }

    /// Like [`AbChain::process`], with Listen output (see [`Chain::process_listen`]).
    pub fn process_listen(&mut self, buf: &mut [f32], listen: &mut [f32]) {
        let n = buf.len().min(listen.len());
        let (buf, rest) = buf.split_at_mut(n);
        for (chunk, l) in buf.chunks_mut(SUB).zip(listen[..n].chunks_mut(SUB)) {
            self.run(chunk, Some(l));
        }
        self.process(rest);
    }

    fn other(&self) -> usize {
        1 - self.active
    }

    fn total_latency(&self) -> usize {
        self.chains[0].latency().max(self.chains[1].latency())
    }

    fn compensate(&mut self) {
        let total = self.total_latency();
        self.compare_delay.set_len(total);
        for ((d, dl), c) in self
            .comp
            .iter_mut()
            .zip(&mut self.comp_listen)
            .zip(&self.chains)
        {
            let diff = total - c.latency();
            d.set_len(diff);
            dl.set_len(diff);
        }
    }

    fn run(&mut self, x: &mut [f32], mut listen: Option<&mut [f32]>) {
        let n = x.len();
        let a = self.active;
        if !crate::all_finite(x) {
            self.compare_delay.reset();
            self.comp_listen[a].reset();
            if let Some(l) = listen.as_deref_mut() {
                l.fill(0.0);
            }
        } else if self.compare {
            match listen.as_deref_mut() {
                Some(l) => {
                    l.copy_from_slice(x);
                    self.compare_delay.run(l);
                }
                None => self.compare_delay.feed_only(x),
            }
        } else {
            self.compare_delay.feed_only(x);
        }

        if !self.other_running {
            match listen {
                Some(l) if !self.compare => {
                    self.chains[a].process_listen(x, l);
                    self.comp_listen[a].run(l);
                }
                Some(_) => {
                    // Compare fills `l`; run `process_listen` into scratch so the Listen timeout
                    // keeps advancing without overwriting `l`.
                    self.chains[a].process_listen(x, &mut self.scratch_listen[..n]);
                }
                None => self.chains[a].process(x),
            }
            self.comp[a].run(x);
            return;
        }
        let b = self.other();
        self.scratch_in[..n].copy_from_slice(x);
        match listen {
            Some(l) if !self.compare => {
                self.chains[a].process_listen(x, l);
                self.comp_listen[a].run(l);
            }
            Some(_) => {
                self.chains[a].process_listen(x, &mut self.scratch_listen[..n]);
            }
            None => self.chains[a].process(x),
        }
        self.comp[a].run(x);
        let y = &mut self.scratch_out[..n];
        y.copy_from_slice(&self.scratch_in[..n]);
        // The other chain's Listen output is not heard; it only keeps its timer in step.
        self.chains[b].process_listen(y, &mut self.scratch_listen[..n]);
        self.comp_listen[b].feed_only(&self.scratch_listen[..n]);
        self.comp[b].run(y);

        if self.warm_left > 0 && self.wanted != a {
            self.warm_left = self.warm_left.saturating_sub(n);
            return;
        }
        let toward = if self.wanted != a { 1.0 } else { -1.0 };
        for (out, other) in x.iter_mut().zip(y.iter()) {
            self.mix = (self.mix + toward * self.fade_step).clamp(0.0, 1.0);
            if self.mix > 0.0 {
                *out += self.mix * (*other - *out);
            }
        }
        if self.mix >= 1.0 {
            // The fade is done: the other slot is now the audible one.
            self.active = b;
            self.mix = 0.0;
            self.other_running = false;
        } else if self.mix <= 0.0 && self.wanted == a {
            // Switched back before the fade was done.
            self.other_running = false;
        }
    }
}
