//! Acoustic loopback latency measurement using a logarithmic chirp stimulus and FFT
//! cross-correlation (research 06, section 1.6 & section 8 L3).
//!
//! # Design
//!
//! * [`generate_log_chirp`] synthesizes a raised-cosine-windowed exponential frequency sweep
//!   (default 200 Hz → 6 kHz, 500 ms at −12 dBFS).
//! * [`analyze_loopback`] computes normalized FFT cross-correlation between the reference chirp
//!   and captured microphone signal, locates the peak lag with parabolic sub-sample interpolation,
//!   and reports `latency_samples`, `latency_ms`, estimated input `snr_db`, `peak_snr_db`, and
//!   normalized `confidence`.
//! * [`EngineLoopback`] runs an on-demand `"nv-loopback"` worker thread only while a measurement is
//!   active and exits immediately upon completion or cancellation (**zero idle threads**).
//! * [`LoopbackTap`] allows an open [`crate::engine::Pump`] session to feed capture frames into
//!   a preallocated buffer without heap allocations on the audio/meter path.

use crate::backend::{AudioBackend, AudioError, Capture, MonitorSink};
use crate::monitor::{
    DEFAULT_MONITOR_QUANTUM, LOWER_DELAY_QUANTUM, MONITOR_RING_FRAMES, quantum_warning,
};
use crate::proto::Target;
use nv_dsp::db_to_lin;
use serde::{Deserialize, Serialize};
use std::f64::consts::PI;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Default chirp start frequency in Hz.
pub const DEFAULT_CHIRP_F0_HZ: f64 = 200.0;
/// Default chirp end frequency in Hz.
pub const DEFAULT_CHIRP_F1_HZ: f64 = 6000.0;
/// Default chirp stimulus duration in milliseconds.
pub const DEFAULT_CHIRP_DURATION_MS: f64 = 500.0;
/// Default chirp stimulus peak level in dBFS (safely below the −3 dBFS feedback guard).
pub const DEFAULT_CHIRP_LEVEL_DB: f32 = -12.0;
/// Default maximum round-trip latency search window in milliseconds.
pub const DEFAULT_MAX_LATENCY_MS: f64 = 600.0;

/// Minimum matched-filter correlation peak-to-noise-floor SNR (dB) required for valid detection.
pub const MIN_PEAK_SNR_DB: f64 = 12.0;
/// Minimum normalized cross-correlation peak magnitude required for valid detection.
pub const MIN_CORRELATION_CONFIDENCE: f64 = 0.05;

/// Raised-cosine edge fade duration applied to both ends of the chirp (ms).
const CHIRP_FADE_MS: f64 = 10.0;
/// Maximum time a live/fake loopback capture may wait before aborting.
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(5);

/// Configuration for a loopback latency measurement.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LoopbackConfig {
    /// Capture source target (used by [`measure_loopback`] / standalone runs).
    pub target: Target,
    /// Optional PipeWire output sink `node.name` (`None` = default output sink).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sink: Option<String>,
    /// User confirmation ("I am wearing headphones") required for speaker/unknown outputs.
    #[serde(default)]
    pub headphones_confirmed: bool,
    /// Requested output buffer quantum (`256` default, or `128` when RT priority is active).
    #[serde(default = "default_quantum")]
    pub quantum: u32,
    /// Chirp start frequency in Hz.
    #[serde(default = "default_f0")]
    pub f0_hz: f64,
    /// Chirp end frequency in Hz.
    #[serde(default = "default_f1")]
    pub f1_hz: f64,
    /// Chirp duration in milliseconds.
    #[serde(default = "default_duration_ms")]
    pub duration_ms: f64,
    /// Chirp peak level in dBFS.
    #[serde(default = "default_level_db")]
    pub level_db: f32,
    /// Maximum round-trip latency window to capture/search in milliseconds.
    #[serde(default = "default_max_latency_ms")]
    pub max_latency_ms: f64,
}

fn default_quantum() -> u32 {
    DEFAULT_MONITOR_QUANTUM
}
fn default_f0() -> f64 {
    DEFAULT_CHIRP_F0_HZ
}
fn default_f1() -> f64 {
    DEFAULT_CHIRP_F1_HZ
}
fn default_duration_ms() -> f64 {
    DEFAULT_CHIRP_DURATION_MS
}
fn default_level_db() -> f32 {
    DEFAULT_CHIRP_LEVEL_DB
}
fn default_max_latency_ms() -> f64 {
    DEFAULT_MAX_LATENCY_MS
}

impl Default for LoopbackConfig {
    fn default() -> Self {
        Self {
            target: Target::Synthetic,
            sink: None,
            headphones_confirmed: false,
            quantum: DEFAULT_MONITOR_QUANTUM,
            f0_hz: DEFAULT_CHIRP_F0_HZ,
            f1_hz: DEFAULT_CHIRP_F1_HZ,
            duration_ms: DEFAULT_CHIRP_DURATION_MS,
            level_db: DEFAULT_CHIRP_LEVEL_DB,
            max_latency_ms: DEFAULT_MAX_LATENCY_MS,
        }
    }
}

/// Measured round-trip loopback latency and signal quality metrics.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LoopbackResult {
    /// Measured round-trip delay in samples (sub-sample accurate via parabolic interpolation).
    pub latency_samples: f64,
    /// Measured round-trip delay in milliseconds (`latency_samples * 1000.0 / sample_rate`).
    pub latency_ms: f64,
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Estimated input signal-to-noise ratio in dB (derived from normalized correlation).
    pub snr_db: f64,
    /// Matched-filter correlation peak-to-noise-floor ratio in dB.
    pub peak_snr_db: f64,
    /// Normalized cross-correlation peak magnitude in `[0.0, 1.0]`.
    pub confidence: f64,
    /// Actual graph buffer quantum observed during the measurement, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_quantum: Option<u32>,
    /// Plain-English output warnings (e.g. Bluetooth latency or higher graph quantum).
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Generates a raised-cosine-windowed logarithmic (exponential) chirp from `f0_hz` to `f1_hz`.
pub fn generate_log_chirp(
    sample_rate: u32,
    f0_hz: f64,
    f1_hz: f64,
    duration_ms: f64,
    level_db: f32,
) -> Vec<f32> {
    let sr = f64::from(sample_rate.max(1));
    let dur_ms = if duration_ms.is_finite() && duration_ms > 0.0 {
        duration_ms
    } else {
        DEFAULT_CHIRP_DURATION_MS
    };
    let n = ((dur_ms * 0.001 * sr).round() as usize).max(2);
    let t_total = n as f64 / sr;
    let f0 = f0_hz.clamp(1.0, sr * 0.45);
    let f1 = f1_hz.clamp(f0 + 1.0, sr * 0.48);
    let ratio = f1 / f0;
    let ln_ratio = ratio.ln();
    let amp = if level_db.is_finite() {
        f64::from(db_to_lin(level_db.clamp(-60.0, -0.1)))
    } else {
        f64::from(db_to_lin(DEFAULT_CHIRP_LEVEL_DB))
    };
    let fade = ((CHIRP_FADE_MS * 0.001 * sr).round() as usize).min(n / 4);

    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let u = i as f64 / n as f64;
        let phase = 2.0 * PI * f0 * t_total * (ratio.powf(u) - 1.0) / ln_ratio;
        let w = if fade > 0 && i < fade {
            0.5 * (1.0 - (PI * i as f64 / fade as f64).cos())
        } else if fade > 0 && (n - 1 - i) < fade {
            let k = n - 1 - i;
            0.5 * (1.0 - (PI * k as f64 / fade as f64).cos())
        } else {
            1.0
        };
        out.push((amp * w * phase.sin()) as f32);
    }
    out
}

#[derive(Clone, Copy)]
struct Complex {
    re: f64,
    im: f64,
}

impl Complex {
    const ZERO: Self = Self { re: 0.0, im: 0.0 };

    #[inline]
    fn mul(self, rhs: Self) -> Self {
        Self {
            re: self.re * rhs.re - self.im * rhs.im,
            im: self.re * rhs.im + self.im * rhs.re,
        }
    }

    #[inline]
    fn conj(self) -> Self {
        Self {
            re: self.re,
            im: -self.im,
        }
    }
}

/// Iterative in-place radix-2 Cooley-Tukey FFT (`buf.len()` must be a power of two).
fn fft_inplace(buf: &mut [Complex], inverse: bool) {
    let n = buf.len();
    debug_assert!(n.is_power_of_two());
    if n <= 1 {
        return;
    }

    // Bit-reversal permutation.
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            buf.swap(i, j);
        }
    }

    // Butterfly stages.
    let sign = if inverse { 1.0 } else { -1.0 };
    let mut len = 2usize;
    while len <= n {
        let half = len >> 1;
        let angle = sign * (2.0 * PI / len as f64);
        let w_step = Complex {
            re: angle.cos(),
            im: angle.sin(),
        };
        for start in (0..n).step_by(len) {
            let mut w = Complex { re: 1.0, im: 0.0 };
            for k in 0..half {
                let u = buf[start + k];
                let t = w.mul(buf[start + k + half]);
                buf[start + k] = Complex {
                    re: u.re + t.re,
                    im: u.im + t.im,
                };
                buf[start + k + half] = Complex {
                    re: u.re - t.re,
                    im: u.im - t.im,
                };
                w = w.mul(w_step);
            }
        }
        len <<= 1;
    }

    if inverse {
        let inv_n = 1.0 / n as f64;
        for c in buf {
            c.re *= inv_n;
            c.im *= inv_n;
        }
    }
}

/// Computes normalized cross-correlation between `chirp` and `captured`, finds the peak delay
/// with parabolic sub-sample interpolation, and validates SNR/confidence.
pub fn analyze_loopback(
    chirp: &[f32],
    captured: &[f32],
    sample_rate: u32,
) -> Result<LoopbackResult, AudioError> {
    if chirp.len() < 8 {
        return Err(AudioError("Loopback reference chirp is too short.".into()));
    }
    if sample_rate == 0 {
        return Err(AudioError("Sample rate must be non-zero.".into()));
    }
    if captured.len() < chirp.len() {
        return Err(AudioError(
            "Captured audio is shorter than the loopback test chirp.".into(),
        ));
    }

    let m = chirp.len();
    let l = captured.len();
    let max_lag = l - m;

    let mut e_ref = 0.0f64;
    for &s in chirp {
        if !s.is_finite() {
            return Err(AudioError(
                "Reference chirp contains non-finite samples.".into(),
            ));
        }
        let v = f64::from(s);
        e_ref += v * v;
    }
    if e_ref <= 1e-18 {
        return Err(AudioError("Reference chirp has zero energy.".into()));
    }

    let mut prefix_sq = Vec::with_capacity(l + 1);
    prefix_sq.push(0.0f64);
    let mut acc = 0.0f64;
    for &s in captured {
        let v = if s.is_finite() { f64::from(s) } else { 0.0 };
        acc += v * v;
        prefix_sq.push(acc);
    }

    let n_fft = (l + m).next_power_of_two().max(2);
    let mut r_buf = vec![Complex::ZERO; n_fft];
    let mut y_buf = vec![Complex::ZERO; n_fft];
    for (i, &s) in chirp.iter().enumerate() {
        r_buf[i].re = f64::from(s);
    }
    for (i, &s) in captured.iter().enumerate() {
        y_buf[i].re = if s.is_finite() { f64::from(s) } else { 0.0 };
    }

    fft_inplace(&mut r_buf, false);
    fft_inplace(&mut y_buf, false);
    for (y, r) in y_buf.iter_mut().zip(r_buf.iter()) {
        *y = y.mul(r.conj());
    }
    fft_inplace(&mut y_buf, true);

    let energy_floor = 1e-12 * e_ref;
    let mut best_lag = 0usize;
    let mut best_rho_abs = -1.0f64;

    for d in 0..=max_lag {
        let e_win = (prefix_sq[d + m] - prefix_sq[d]).max(0.0);
        if e_win <= energy_floor {
            continue;
        }
        let cc = y_buf[d].re;
        let rho_abs = (cc.abs() / (e_ref * e_win).sqrt()).min(1.0);
        if rho_abs > best_rho_abs {
            best_rho_abs = rho_abs;
            best_lag = d;
        }
    }

    if best_rho_abs < 0.0 {
        return Err(AudioError(
            "No loopback chirp detected: captured audio was silent.".into(),
        ));
    }

    // Sub-sample parabolic interpolation on |cc[d]| around `best_lag`.
    let delta = if best_lag > 0 && best_lag < max_lag {
        let y_m1 = y_buf[best_lag - 1].re.abs();
        let y_0 = y_buf[best_lag].re.abs();
        let y_p1 = y_buf[best_lag + 1].re.abs();
        let denom = 2.0 * (y_m1 - 2.0 * y_0 + y_p1);
        if denom.abs() > 1e-18 {
            ((y_m1 - y_p1) / denom).clamp(-0.5, 0.5)
        } else {
            0.0
        }
    } else {
        0.0
    };

    let peak_cc = y_buf[best_lag].re.abs();
    let excl = (sample_rate / 50).max(16) as isize;
    let mut bg_sum_sq = 0.0f64;
    let mut bg_count = 0usize;
    for (d, c) in y_buf.iter().take(max_lag + 1).enumerate() {
        if (d as isize - best_lag as isize).abs() > excl {
            bg_sum_sq += c.re * c.re;
            bg_count += 1;
        }
    }
    let sigma_bg = if bg_count > 0 {
        (bg_sum_sq / bg_count as f64).sqrt()
    } else {
        0.0
    };
    let peak_snr_db = if sigma_bg > 1e-18 {
        20.0 * (peak_cc / sigma_bg).log10()
    } else {
        120.0
    };

    if best_rho_abs < MIN_CORRELATION_CONFIDENCE || peak_snr_db < MIN_PEAK_SNR_DB {
        return Err(AudioError(
            "No loopback chirp detected in the captured audio (check headphone placement and volume)."
                .into(),
        ));
    }

    let rho_sq = (best_rho_abs * best_rho_abs).clamp(0.0, 1.0 - 1e-12);
    let snr_db = if best_rho_abs >= 0.9999 {
        60.0
    } else {
        10.0 * (rho_sq / (1.0 - rho_sq)).log10()
    };

    let latency_samples = (best_lag as f64 + delta).max(0.0);
    let latency_ms = latency_samples * 1000.0 / f64::from(sample_rate);

    Ok(LoopbackResult {
        latency_samples,
        latency_ms,
        sample_rate,
        snr_db,
        peak_snr_db,
        confidence: best_rho_abs,
        actual_quantum: None,
        warnings: Vec::new(),
    })
}

/// Completion handle notified once [`LoopbackTap`] finishes collecting `target_frames`.
pub type LoopbackDone = Arc<(Mutex<Option<Vec<f32>>>, Condvar)>;

/// Zero-allocation loopback capture tap handed to an open [`crate::engine::Pump`] session.
///
/// The tap preallocates its capture buffer on the control thread; `Pump` drains one initial tick
/// before pushing the stimulus chirp and copying mono frames into `captured`, signaling completion
/// via `done` without allocating on the audio/meter thread.
pub struct LoopbackTap {
    chirp_stereo: Vec<f32>,
    ring_tx: Option<rtrb::Producer<f32>>,
    captured: Vec<f32>,
    target_frames: usize,
    armed: bool,
    done: LoopbackDone,
}

impl LoopbackTap {
    /// Creates a preallocated tap for `chirp_mono` and `target_frames` total capture frames.
    pub fn new(
        chirp_mono: &[f32],
        target_frames: usize,
        ring_tx: rtrb::Producer<f32>,
    ) -> (Self, LoopbackDone) {
        let mut chirp_stereo = Vec::with_capacity(chirp_mono.len() * 2);
        for &s in chirp_mono {
            chirp_stereo.push(s);
            chirp_stereo.push(s);
        }
        let done = Arc::new((Mutex::new(None), Condvar::new()));
        let tap = Self {
            chirp_stereo,
            ring_tx: Some(ring_tx),
            captured: Vec::with_capacity(target_frames),
            target_frames,
            armed: false,
            done: Arc::clone(&done),
        };
        (tap, done)
    }

    /// Arms or feeds one block of interleaved capture samples without heap allocation.
    /// Returns `true` once all `target_frames` have been collected.
    pub fn on_tick(&mut self, interleaved: &[f32], channels: usize) -> bool {
        if !self.armed {
            // Drain tick happened on `capture.read()` just before this call; now enqueue the
            // entire chirp into the empty output ring so capture tick +1 sees `t = 0`.
            if let Some(tx) = self.ring_tx.as_mut() {
                let n = tx.slots().min(self.chirp_stereo.len());
                if n > 0
                    && let Ok(mut chunk) = tx.write_chunk(n)
                {
                    let (a, b) = chunk.as_mut_slices();
                    a.copy_from_slice(&self.chirp_stereo[..a.len()]);
                    if !b.is_empty() {
                        b.copy_from_slice(&self.chirp_stereo[a.len()..a.len() + b.len()]);
                    }
                    chunk.commit_all();
                }
            }
            self.armed = true;
            return false;
        }

        let n_ch = channels.max(1);
        let frames = interleaved.len() / n_ch;
        let take = frames.min(self.target_frames.saturating_sub(self.captured.len()));
        for i in 0..take {
            self.captured.push(interleaved[i * n_ch]);
        }
        if self.captured.len() >= self.target_frames {
            let finished = std::mem::take(&mut self.captured);
            self.ring_tx = None;
            let (lock, cv) = &*self.done;
            *lock.lock().unwrap_or_else(|p| p.into_inner()) = Some(finished);
            cv.notify_all();
            return true;
        }
        false
    }
}

/// On-demand loopback measurement worker (spawns one `"nv-loopback"` thread only while active,
/// cleans up sinks and exits immediately when finished or cancelled — zero idle threads).
pub struct EngineLoopback {
    cancel: Arc<AtomicBool>,
    result: Arc<Mutex<Option<Result<LoopbackResult, AudioError>>>>,
    worker: Option<JoinHandle<()>>,
}

impl EngineLoopback {
    /// Starts a standalone loopback measurement owning both `capture` and `sink`, returning an
    /// active [`EngineLoopback`] handle. Fails cleanly before spawning any thread if headphone
    /// safety checks fail.
    pub fn start(
        backend: &mut dyn AudioBackend,
        config: &LoopbackConfig,
    ) -> Result<Self, AudioError> {
        Self::start_with_callback(backend, config, |_| {})
    }

    /// Like [`Self::start`], invoking `on_done` on the worker thread as soon as the measurement
    /// finishes or is cancelled.
    pub fn start_with_callback(
        backend: &mut dyn AudioBackend,
        config: &LoopbackConfig,
        on_done: impl FnOnce(Result<LoopbackResult, AudioError>) + Send + 'static,
    ) -> Result<Self, AudioError> {
        let output_info = backend
            .inspect_output(config.sink.as_deref())?
            .unwrap_or_default();
        if let Err(reason) = output_info.can_enable_monitoring(config.headphones_confirmed) {
            return Err(AudioError(reason));
        }

        let requested_q = if config.quantum == LOWER_DELAY_QUANTUM && backend.realtime_available() {
            LOWER_DELAY_QUANTUM
        } else {
            DEFAULT_MONITOR_QUANTUM
        };

        let capture = backend.open(&config.target)?;
        let (ring_tx, ring_rx) = rtrb::RingBuffer::<f32>::new(MONITOR_RING_FRAMES * 2);
        let sink =
            backend.open_monitor_with_quantum(config.sink.as_deref(), ring_rx, requested_q)?;

        let cancel = Arc::new(AtomicBool::new(false));
        let result = Arc::new(Mutex::new(None));
        let cfg = config.clone();
        let cancel_w = Arc::clone(&cancel);
        let result_w = Arc::clone(&result);

        let worker = std::thread::Builder::new()
            .name("nv-loopback".into())
            .spawn(move || {
                let res =
                    run_standalone_worker(capture, sink, ring_tx, &cfg, requested_q, &cancel_w);
                *result_w.lock().unwrap_or_else(|p| p.into_inner()) = Some(res.clone());
                on_done(res);
            })
            .map_err(|e| AudioError(format!("Could not start loopback worker thread: {e}")))?;

        Ok(Self {
            cancel,
            result,
            worker: Some(worker),
        })
    }

    /// Starts a loopback measurement attached to an existing [`crate::engine::Pump`] session via a
    /// [`LoopbackTap`]. Returns `(EngineLoopback, LoopbackTap)` so the caller pushes the tap to
    /// the session's `Pump` and drops the worker cleanly when finished.
    pub fn start_with_tap(
        backend: &mut dyn AudioBackend,
        config: &LoopbackConfig,
        sample_rate: u32,
        on_done: impl FnOnce(Result<LoopbackResult, AudioError>) + Send + 'static,
    ) -> Result<(Self, LoopbackTap), AudioError> {
        let output_info = backend
            .inspect_output(config.sink.as_deref())?
            .unwrap_or_default();
        if let Err(reason) = output_info.can_enable_monitoring(config.headphones_confirmed) {
            return Err(AudioError(reason));
        }

        let requested_q = if config.quantum == LOWER_DELAY_QUANTUM && backend.realtime_available() {
            LOWER_DELAY_QUANTUM
        } else {
            DEFAULT_MONITOR_QUANTUM
        };
        let chirp = generate_log_chirp(
            sample_rate,
            config.f0_hz,
            config.f1_hz,
            config.duration_ms,
            config.level_db,
        );
        let max_lag_frames = ((config.max_latency_ms.max(50.0) * 0.001 * f64::from(sample_rate))
            .round() as usize)
            .max(1);
        let target_frames = chirp.len() + max_lag_frames;

        let ring_capacity = (target_frames * 2).max(MONITOR_RING_FRAMES * 2);
        let (ring_tx, ring_rx) = rtrb::RingBuffer::<f32>::new(ring_capacity);
        let sink =
            backend.open_monitor_with_quantum(config.sink.as_deref(), ring_rx, requested_q)?;

        let (tap, done) = LoopbackTap::new(&chirp, target_frames, ring_tx);
        let cancel = Arc::new(AtomicBool::new(false));
        let result = Arc::new(Mutex::new(None));
        let cancel_w = Arc::clone(&cancel);
        let result_w = Arc::clone(&result);

        let worker = std::thread::Builder::new()
            .name("nv-loopback".into())
            .spawn(move || {
                let res = run_tap_worker(sink, done, chirp, sample_rate, requested_q, &cancel_w);
                *result_w.lock().unwrap_or_else(|p| p.into_inner()) = Some(res.clone());
                on_done(res);
            })
            .map_err(|e| AudioError(format!("Could not start loopback worker thread: {e}")))?;

        Ok((
            Self {
                cancel,
                result,
                worker: Some(worker),
            },
            tap,
        ))
    }

    /// True while the measurement worker thread is still running.
    pub fn is_running(&self) -> bool {
        self.worker.as_ref().is_some_and(|w| !w.is_finished())
    }

    /// Reaps the finished worker thread and returns its outcome, if complete.
    pub fn reap_if_finished(&mut self) -> Option<Result<LoopbackResult, AudioError>> {
        let finished = self.worker.as_ref().is_some_and(JoinHandle::is_finished);
        if !finished {
            return None;
        }
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
        self.result.lock().unwrap_or_else(|p| p.into_inner()).take()
    }

    /// Waits for the measurement to finish, joins the worker thread, and returns the result.
    pub fn wait(mut self) -> Result<LoopbackResult, AudioError> {
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
        self.result
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
            .unwrap_or_else(|| {
                Err(AudioError(
                    "Loopback measurement ended without a result.".into(),
                ))
            })
    }

    /// Cancels an active measurement and joins the worker thread so zero idle threads remain.
    pub fn cancel_and_join(&mut self) {
        self.cancel.store(true, Ordering::Release);
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

impl Drop for EngineLoopback {
    fn drop(&mut self) {
        self.cancel_and_join();
    }
}

/// Runs a complete synchronous loopback latency measurement against `backend` and cleans up all
/// streams and threads before returning.
pub fn measure_loopback(
    backend: &mut dyn AudioBackend,
    config: &LoopbackConfig,
) -> Result<LoopbackResult, AudioError> {
    EngineLoopback::start(backend, config)?.wait()
}

fn run_standalone_worker(
    mut capture: Box<dyn Capture>,
    sink: Box<dyn MonitorSink>,
    mut ring_tx: rtrb::Producer<f32>,
    config: &LoopbackConfig,
    requested_q: u32,
    cancel: &AtomicBool,
) -> Result<LoopbackResult, AudioError> {
    let deadline = Instant::now() + CAPTURE_TIMEOUT;
    let format = loop {
        if cancel.load(Ordering::Acquire) {
            return Err(AudioError("Loopback measurement cancelled.".into()));
        }
        if let Some(f) = capture.format() {
            break f;
        }
        if Instant::now() >= deadline {
            return Err(AudioError(
                "Timed out waiting for capture stream format.".into(),
            ));
        }
        std::thread::sleep(Duration::from_millis(5));
    };

    let rate = format.rate.max(1);
    let ch = usize::from(format.channels.max(1));
    let chirp = generate_log_chirp(
        rate,
        config.f0_hz,
        config.f1_hz,
        config.duration_ms,
        config.level_db,
    );
    let max_lag_frames =
        ((config.max_latency_ms.max(50.0) * 0.001 * f64::from(rate)).round() as usize).max(1);
    let target_frames = chirp.len() + max_lag_frames;

    // Drain any pre-existing capture buffer before enqueueing the stimulus.
    let mut tmp = Vec::with_capacity(4096 * ch);
    capture.read(&mut tmp)?;
    tmp.clear();

    // Push stereo chirp into monitor output ring.
    let mut stereo = Vec::with_capacity(chirp.len() * 2);
    for &s in &chirp {
        stereo.push(s);
        stereo.push(s);
    }
    let writable = ring_tx.slots().min(stereo.len());
    if writable < stereo.len() {
        return Err(AudioError(
            "Monitor output ringbuffer too small for chirp stimulus.".into(),
        ));
    }
    if let Ok(mut chunk) = ring_tx.write_chunk(writable) {
        let (a, b) = chunk.as_mut_slices();
        a.copy_from_slice(&stereo[..a.len()]);
        if !b.is_empty() {
            b.copy_from_slice(&stereo[a.len()..a.len() + b.len()]);
        }
        chunk.commit_all();
    }

    let mut captured = Vec::with_capacity(target_frames);
    let tick_sleep = Duration::from_millis(5);
    while captured.len() < target_frames {
        if cancel.load(Ordering::Acquire) {
            return Err(AudioError("Loopback measurement cancelled.".into()));
        }
        if Instant::now() >= deadline {
            return Err(AudioError(
                "Timed out waiting for loopback capture samples.".into(),
            ));
        }
        tmp.clear();
        capture.read(&mut tmp)?;
        let frames = tmp.len() / ch;
        let take = frames.min(target_frames - captured.len());
        for i in 0..take {
            captured.push(tmp[i * ch]);
        }
        if frames == 0 {
            std::thread::sleep(tick_sleep);
        }
    }

    let actual_quantum = sink.actual_quantum().or_else(|| capture.actual_quantum());
    let mut warnings = sink.output_info().warnings;
    if let Some(aq) = actual_quantum
        && let Some(w) = quantum_warning(requested_q, aq, rate)
    {
        warnings.push(w);
    }
    drop(ring_tx);
    drop(sink);
    drop(capture);

    let mut res = analyze_loopback(&chirp, &captured, rate)?;
    res.actual_quantum = actual_quantum;
    res.warnings = warnings;
    Ok(res)
}

fn run_tap_worker(
    sink: Box<dyn MonitorSink>,
    done: LoopbackDone,
    chirp: Vec<f32>,
    sample_rate: u32,
    requested_q: u32,
    cancel: &AtomicBool,
) -> Result<LoopbackResult, AudioError> {
    let deadline = Instant::now() + CAPTURE_TIMEOUT;
    let (lock, cv) = &*done;
    let captured = loop {
        if cancel.load(Ordering::Acquire) {
            return Err(AudioError("Loopback measurement cancelled.".into()));
        }
        let guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        if guard.is_some() {
            break guard;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(AudioError(
                "Timed out waiting for loopback capture samples.".into(),
            ));
        }
        let wait_for = remaining.min(Duration::from_millis(50));
        let (guard, _) = cv
            .wait_timeout(guard, wait_for)
            .unwrap_or_else(|p| p.into_inner());
        if guard.is_some() {
            break guard;
        }
    }
    .take()
    .unwrap_or_default();

    let actual_quantum = sink.actual_quantum();
    let mut warnings = sink.output_info().warnings;
    if let Some(aq) = actual_quantum
        && let Some(w) = quantum_warning(requested_q, aq, sample_rate)
    {
        warnings.push(w);
    }
    drop(sink);

    let mut res = analyze_loopback(&chirp, &captured, sample_rate)?;
    res.actual_quantum = actual_quantum;
    res.warnings = warnings;
    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SAMPLE_RATE;
    use crate::fake::{FakeBackend, FakeSpec, LoopbackSimConfig};

    fn add_white_noise(signal: &[f32], snr_db: f64, seed: u64) -> Vec<f32> {
        let sig_energy: f64 = signal.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        let sig_rms = (sig_energy / signal.len().max(1) as f64).sqrt();
        let noise_rms = sig_rms * 10f64.powf(-snr_db / 20.0);
        let mut rng = seed.max(1);
        let mut next_u01 = || -> f64 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            ((rng >> 40) as f64) / ((1u32 << 24) as f64)
        };
        signal
            .iter()
            .map(|&s| {
                let mut sum = -6.0;
                for _ in 0..12 {
                    sum += next_u01();
                }
                s + (sum * noise_rms) as f32
            })
            .collect()
    }

    #[test]
    fn analyzes_exact_937_sample_delay_and_minus_10_db_snr() {
        let chirp = generate_log_chirp(
            SAMPLE_RATE,
            DEFAULT_CHIRP_F0_HZ,
            DEFAULT_CHIRP_F1_HZ,
            DEFAULT_CHIRP_DURATION_MS,
            DEFAULT_CHIRP_LEVEL_DB,
        );
        let delay = 937usize;
        let total = delay + chirp.len() + 4800;
        let mut clean = vec![0.0f32; total];
        clean[delay..delay + chirp.len()].copy_from_slice(&chirp);

        let res_clean = analyze_loopback(&chirp, &clean, SAMPLE_RATE).unwrap();
        let expected_ms = 937.0 / 48.0; // 19.520833 ms
        assert!(
            (res_clean.latency_samples - 937.0).abs() < 0.05,
            "clean samples: {:?}",
            res_clean
        );
        assert!(
            (res_clean.latency_ms - expected_ms).abs() < 0.1,
            "clean ms: {:?}",
            res_clean
        );
        assert!(res_clean.confidence > 0.99);

        // Bury the chirp in -10 dB SNR noise across the entire buffer (scaled to chirp RMS).
        let chirp_rms = {
            let e: f64 = chirp.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
            (e / chirp.len() as f64).sqrt()
        };
        let noise_rms = chirp_rms * 10f64.powf(10.0 / 20.0); // +10 dB noise = -10 dB SNR
        let mut rng = 0xDEAD_BEEF_1234_5678u64;
        let mut noisy = clean.clone();
        for s in &mut noisy {
            let mut sum = -6.0;
            for _ in 0..12 {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                sum += ((rng >> 40) as f64) / ((1u32 << 24) as f64);
            }
            *s += (sum * noise_rms) as f32;
        }
        let res_noisy = analyze_loopback(&chirp, &noisy, SAMPLE_RATE).unwrap();
        assert!(
            (res_noisy.latency_samples - 937.0).abs() < 1.0,
            "noisy -10 dB samples: {:?}",
            res_noisy
        );
        assert!(
            (res_noisy.latency_ms - 19.5).abs() <= 0.1,
            "noisy -10 dB ms (expected 19.5 ± 0.1): {:?}",
            res_noisy
        );
        assert!(res_noisy.peak_snr_db >= MIN_PEAK_SNR_DB, "{:?}", res_noisy);
        assert!(
            res_noisy.snr_db < -6.0 && res_noisy.snr_db > -14.0,
            "estimated snr_db should be near -10 dB: {:?}",
            res_noisy
        );

        // Pure noise without a chirp must be rejected cleanly.
        let only_noise = add_white_noise(&vec![0.1f32; total], -60.0, 42);
        assert!(analyze_loopback(&chirp, &only_noise, SAMPLE_RATE).is_err());
    }

    static LOOPBACK_THREAD_LOCK: Mutex<()> = Mutex::new(());

    /// How many are left. The system can list a thread for a moment after it was joined.
    fn loopback_threads_left() -> usize {
        for _ in 0..500 {
            if count_loopback_threads() == 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        count_loopback_threads()
    }

    fn count_loopback_threads() -> usize {
        let Ok(entries) = std::fs::read_dir("/proc/self/task") else {
            return 0;
        };
        entries
            .flatten()
            .filter(|e| {
                std::fs::read_to_string(e.path().join("comm"))
                    .is_ok_and(|c| c.trim() == "nv-loopback")
            })
            .count()
    }

    #[test]
    fn fake_backend_937_samples_and_minus_10_db_snr_measure_19_5_ms_and_leave_zero_threads() {
        let _guard = LOOPBACK_THREAD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert_eq!(loopback_threads_left(), 0);
        // 1. Clean 937-sample delay through FakeBackend -> 19.5 ms ± 0.1 ms.
        let mut backend = FakeBackend::new(FakeSpec::parse("signal=silence,channels=1").unwrap());
        backend.loopback_sim = Some(LoopbackSimConfig::new(937));
        let cfg = LoopbackConfig {
            target: Target::Synthetic,
            headphones_confirmed: false,
            ..LoopbackConfig::default()
        };
        let res = measure_loopback(&mut backend, &cfg).unwrap();
        assert!(
            (res.latency_ms - 19.5).abs() <= 0.1,
            "expected 19.5 ms ± 0.1 ms, got {:.4} ms ({:.2} samples)",
            res.latency_ms,
            res.latency_samples
        );
        assert!((res.latency_samples - 937.0).abs() <= 1.0);

        // 2. Same 937-sample delay buried in -10 dB SNR noise through FakeBackend!
        let mut noisy_backend =
            FakeBackend::new(FakeSpec::parse("signal=silence,channels=1").unwrap());
        noisy_backend.loopback_sim = Some(LoopbackSimConfig::new(937).with_snr_db(-10.0));
        let res_noisy = measure_loopback(&mut noisy_backend, &cfg).unwrap();
        assert!(
            (res_noisy.latency_ms - 19.5).abs() <= 0.1,
            "expected 19.5 ms ± 0.1 ms at -10 dB SNR, got {:.4} ms ({:.2} samples)",
            res_noisy.latency_ms,
            res_noisy.latency_samples
        );
        assert!(
            res_noisy.snr_db < -6.0 && res_noisy.snr_db > -14.0,
            "expected ~ -10 dB SNR, got {:?}",
            res_noisy
        );

        // 3. Speakers without headphone confirmation are blocked cleanly with zero threads left.
        let mut spk_backend = FakeBackend::with_outputs(
            FakeSpec::parse("signal=silence,channels=1").unwrap(),
            vec![FakeBackend::default_node(1)],
            vec![FakeBackend::speaker_output()],
        );
        spk_backend.loopback_sim = Some(LoopbackSimConfig::new(937));
        let err = measure_loopback(&mut spk_backend, &cfg).unwrap_err();
        assert!(err.0.contains("speakers"), "{err}");
        assert_eq!(loopback_threads_left(), 0);
    }

    #[test]
    fn tap_loopback_with_pump_measures_937_samples_at_minus_10_db_snr_and_cleans_up() {
        use crate::engine::Pump;
        use std::sync::mpsc;

        let _guard = LOOPBACK_THREAD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert_eq!(loopback_threads_left(), 0);

        let mut backend = FakeBackend::new(FakeSpec::parse("signal=silence,channels=1").unwrap());
        backend.loopback_sim = Some(LoopbackSimConfig::new(937).with_snr_db(-10.0));
        let mut cap = backend.open(&Target::Synthetic).unwrap();
        let mut pump = Pump::new("d".into());

        // Settle initial format tick before starting loopback measurement.
        let _ = pump.tick(cap.as_mut());

        let (res_tx, res_rx) = mpsc::channel();
        let cfg = LoopbackConfig {
            target: Target::Synthetic,
            headphones_confirmed: false,
            ..LoopbackConfig::default()
        };
        let (mut lb, tap) =
            EngineLoopback::start_with_tap(&mut backend, &cfg, SAMPLE_RATE, move |r| {
                let _ = res_tx.send(r);
            })
            .unwrap();
        pump.set_loopback_tap(Some(tap));

        for _ in 0..80 {
            let _ = pump.tick(cap.as_mut());
            if let Some(res) = lb.reap_if_finished() {
                let res = res.unwrap();
                assert!(
                    (res.latency_ms - 19.5).abs() <= 0.1,
                    "tap expected 19.5 ± 0.1 ms, got {:?}",
                    res
                );
                assert!((res.latency_samples - 937.0).abs() <= 1.0);
                assert!(!lb.is_running());
                let sent = res_rx
                    .recv_timeout(Duration::from_secs(1))
                    .unwrap()
                    .unwrap();
                assert_eq!(sent.latency_samples, res.latency_samples);
                assert_eq!(loopback_threads_left(), 0);
                return;
            }
        }
        panic!("tap loopback did not finish within 80 ticks");
    }
}
