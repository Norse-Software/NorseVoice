//! Progress and cancellation.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::error::ExportError;

/// Cheap, clonable cancel flag. Give one clone to the export and keep one for the UI.
#[derive(Debug, Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    /// A fresh, not-cancelled token.
    pub fn new() -> Self {
        Self::default()
    }
    /// Wrap an existing shared cancellation flag.
    pub fn from_atomic(flag: Arc<AtomicBool>) -> Self {
        Self(flag)
    }
    /// Access the underlying shared atomic flag.
    pub fn as_atomic(&self) -> &Arc<AtomicBool> {
        &self.0
    }
    /// Ask the export to stop. It returns [`ExportError::Cancelled`] soon after.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
    /// True once [`cancel`](Self::cancel) was called.
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// What the export is doing right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Reading, mixing and resampling.
    Preparing,
    /// Measuring and normalising loudness.
    Normalising,
    /// Running the encoder and writing the file.
    Encoding,
    /// Flushing and moving the file into place.
    Finishing,
}

/// One progress report.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Progress {
    /// Current stage.
    pub stage: Stage,
    /// Overall fraction, 0.0 to 1.0, never going backwards.
    pub fraction: f32,
}

/// Progress callback type. It runs on the export thread, so keep it short (send on a
/// channel, set an atomic) and never touch the UI from it directly.
pub type ProgressFn = Box<dyn FnMut(Progress) + Send>;

/// Cancel token plus optional progress callback for one export. Reports are limited
/// to four per second, except the first and the last.
pub struct Control {
    cancel: CancelToken,
    callback: Option<ProgressFn>,
    last_sent: Option<Instant>,
    stage: Stage,
    window_base: f32,
    window_span: f32,
    base: f32,
    span: f32,
    last_fraction: f32,
}

impl Control {
    /// Interval between progress reports.
    pub const INTERVAL: Duration = Duration::from_millis(250);

    /// No callback and a private token: the export runs to the end.
    pub fn none() -> Self {
        Self::new(CancelToken::new(), None)
    }

    /// Build with a cancel token and an optional progress callback.
    pub fn new(cancel: CancelToken, callback: Option<ProgressFn>) -> Self {
        Self {
            cancel,
            callback,
            last_sent: None,
            stage: Stage::Preparing,
            window_base: 0.0,
            window_span: 1.0,
            base: 0.0,
            span: 1.0,
            last_fraction: 0.0,
        }
    }

    /// Access the cancel token attached to this control handle.
    pub fn cancel_token(&self) -> &CancelToken {
        &self.cancel
    }

    /// Run `f` with progress mapped into `[base, base + span]` of the current window.
    pub(crate) fn with_window<R>(
        &mut self,
        base: f32,
        span: f32,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let prev_base = self.window_base;
        let prev_span = self.window_span;
        self.window_base = prev_base + prev_span * base;
        self.window_span = prev_span * span;
        let res = f(self);
        self.window_base = prev_base;
        self.window_span = prev_span;
        res
    }

    /// Enter a stage that covers `span` of the total, starting at `base`.
    pub(crate) fn stage(&mut self, stage: Stage, base: f32, span: f32) -> Result<(), ExportError> {
        self.stage = stage;
        self.base = self.window_base + self.window_span * base;
        self.span = self.window_span * span;
        self.step(0.0)
    }

    /// Check for cancel and report `local` (0.0 to 1.0 within the current stage).
    pub(crate) fn step(&mut self, local: f32) -> Result<(), ExportError> {
        if self.cancel.is_cancelled() {
            return Err(ExportError::Cancelled);
        }
        let f = (self.base + self.span * local.clamp(0.0, 1.0)).max(self.last_fraction);
        self.last_fraction = f;
        let due = self.last_sent.is_none_or(|t| t.elapsed() >= Self::INTERVAL);
        if due && let Some(cb) = self.callback.as_mut() {
            cb(Progress {
                stage: self.stage,
                fraction: f,
            });
            self.last_sent = Some(Instant::now());
        }
        Ok(())
    }

    /// Send the final 100 % report.
    pub(crate) fn done(&mut self) {
        if let Some(cb) = self.callback.as_mut() {
            cb(Progress {
                stage: Stage::Finishing,
                fraction: 1.0,
            });
        }
    }
}
