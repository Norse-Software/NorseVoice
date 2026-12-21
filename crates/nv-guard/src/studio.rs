//! RustGuard capabilities, facts, and circuit breakers for Recording Studio (D4, D17).
//!
//! Each studio domain is registered as an independent RustGuard feature with its own required
//! facts and its own manual-recovery circuit breaker, so a failure or missing prerequisite in one
//! domain never disables the others:
//!
//! * `studio.record` — requires writable disk space (`studio.record.disk`), an active capture
//!   stream (`studio.record.stream`), and in-app confirmation (`studio.record.confirmed`).
//! * `studio.export` — requires a supported export format (`studio.export.format`) and a writable
//!   target directory (`studio.export.writable_dir`).
//! * `studio.export.aac` — requires `studio.export` (mirrored as fact `"studio.export"`) and an
//!   available `ffmpeg` binary with `aac` encoder support (`studio.export.ffmpeg`).
//! * `studio.clean` — requires finalized take audio (`studio.clean.analysis`) and a ready
//!   non-destructive edit list (`studio.clean.edit_list`).
//! * `studio.script` — requires a loaded script (`studio.script.loaded`) and an active
//!   teleprompter (`studio.script.prompter`).

use norse_rustguard::{Breaker, Fact, Feature, Guard, ReEnable, Require, Source, State};
use std::fmt;
use std::time::Duration;

/// Failures within [`STUDIO_RECORD_WINDOW`] that trip `studio.record`.
pub const STUDIO_RECORD_FAILURES: u32 = 3;
/// Time window for [`STUDIO_RECORD_FAILURES`].
pub const STUDIO_RECORD_WINDOW: Duration = Duration::from_secs(10 * 60);

/// Failures within [`STUDIO_EXPORT_WINDOW`] that trip `studio.export` or `studio.export.aac`.
pub const STUDIO_EXPORT_FAILURES: u32 = 3;
/// Time window for [`STUDIO_EXPORT_FAILURES`].
pub const STUDIO_EXPORT_WINDOW: Duration = Duration::from_secs(10 * 60);

/// Failures within [`STUDIO_CLEAN_WINDOW`] that trip `studio.clean`.
pub const STUDIO_CLEAN_FAILURES: u32 = 3;
/// Time window for [`STUDIO_CLEAN_FAILURES`].
pub const STUDIO_CLEAN_WINDOW: Duration = Duration::from_secs(10 * 60);

/// Failures within [`STUDIO_SCRIPT_WINDOW`] that trip `studio.script`.
pub const STUDIO_SCRIPT_FAILURES: u32 = 3;
/// Time window for [`STUDIO_SCRIPT_WINDOW`].
pub const STUDIO_SCRIPT_WINDOW: Duration = Duration::from_secs(10 * 60);

/// Fact keys used by the Recording Studio RustGuard features.
pub mod facts {
    /// Recordings directory is writable and has sufficient free disk space.
    pub const RECORD_DISK: &str = "studio.record.disk";
    /// An active audio capture stream is ready for recording.
    pub const RECORD_STREAM: &str = "studio.record.stream";
    /// Starting or resuming a recording has been confirmed in the app (D17.10, D17.17, D17.29).
    pub const RECORD_CONFIRMED: &str = "studio.record.confirmed";

    /// Mirror fact set from `studio.export.is_enabled()` so `studio.export.aac` follows it.
    pub const EXPORT_ENABLED: &str = "studio.export";
    /// A supported export format is available or selected.
    pub const EXPORT_FORMAT: &str = "studio.export.format";
    /// The export destination directory is writable.
    pub const EXPORT_WRITABLE_DIR: &str = "studio.export.writable_dir";
    /// The user's `ffmpeg` binary with `aac` encoder support is available (D17.11).
    pub const EXPORT_FFMPEG: &str = "studio.export.ffmpeg";

    /// Take audio is finalized/readable for offline Clean up analysis.
    pub const CLEAN_ANALYSIS: &str = "studio.clean.analysis";
    /// A non-destructive edit list is loaded and writable for Clean up edits (D17.16).
    pub const CLEAN_EDIT_LIST: &str = "studio.clean.edit_list";

    /// A valid teleprompter script is loaded.
    pub const SCRIPT_LOADED: &str = "studio.script.loaded";
    /// The teleprompter session/state is ready.
    pub const SCRIPT_PROMPTER: &str = "studio.script.prompter";
}

/// Studio capabilities guarded by RustGuard (D4, D17).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StudioCapability {
    /// Recording audio tracks and the live mix (`studio.record`).
    Record,
    /// Exporting audio using built-in codecs (`studio.export`).
    Export,
    /// Exporting AAC audio via the user's `ffmpeg` (`studio.export.aac`).
    ExportAac,
    /// Offline Clean up analysis and non-destructive edit planning (`studio.clean`).
    Clean,
    /// Teleprompter script loading and playback (`studio.script`).
    Script,
}

impl StudioCapability {
    /// Every studio capability in registration order.
    pub const ALL: [StudioCapability; 5] = [
        StudioCapability::Record,
        StudioCapability::Export,
        StudioCapability::ExportAac,
        StudioCapability::Clean,
        StudioCapability::Script,
    ];

    /// RustGuard feature ID for this studio capability.
    pub const fn key(self) -> &'static str {
        match self {
            StudioCapability::Record => "studio.record",
            StudioCapability::Export => "studio.export",
            StudioCapability::ExportAac => "studio.export.aac",
            StudioCapability::Clean => "studio.clean",
            StudioCapability::Script => "studio.script",
        }
    }

    /// Human-readable label for user-facing denial messages.
    pub const fn label(self) -> &'static str {
        match self {
            StudioCapability::Record => "Studio recording",
            StudioCapability::Export => "Studio export",
            StudioCapability::ExportAac => "Studio AAC export",
            StudioCapability::Clean => "Studio Clean up",
            StudioCapability::Script => "Studio teleprompter",
        }
    }

    /// One-sentence explanation registered with RustGuard.
    pub const fn explain(self) -> &'static str {
        match self {
            StudioCapability::Record => {
                "Records audio tracks and the live mix to a take folder in Recording Studio"
            }
            StudioCapability::Export => {
                "Exports recorded takes and edited parts with built-in codecs"
            }
            StudioCapability::ExportAac => {
                "Exports recorded takes to AAC via the user's ffmpeg binary"
            }
            StudioCapability::Clean => {
                "Runs offline Clean up analysis and writes non-destructive edit list operations"
            }
            StudioCapability::Script => {
                "Loads scripts and drives teleprompter progress and line markers"
            }
        }
    }
}

/// Why the sentinel denied a studio operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StudioDenied {
    /// RustGuard switched the capability off (missing required facts, breaker tripped, panic
    /// caught, or `RUSTGUARD=studio.<name>=off`).
    SwitchedOff {
        /// The studio capability that was denied.
        capability: StudioCapability,
        /// RustGuard's reason, when it has one.
        reason: Option<String>,
    },
}

impl fmt::Display for StudioDenied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StudioDenied::SwitchedOff { capability, reason } => {
                write!(f, "{} is switched off", capability.label())?;
                if let Some(r) = reason {
                    write!(f, ": {r}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for StudioDenied {}

/// The RustGuard features of Recording Studio (D17).
pub struct StudioFeatures {
    /// `studio.record`: recording tracks and mix to disk.
    pub record: Feature,
    /// `studio.export`: exporting audio with built-in formats.
    pub export: Feature,
    /// `studio.export.aac`: exporting AAC audio via the user's `ffmpeg`.
    pub export_aac: Feature,
    /// `studio.clean`: offline Clean up analysis and non-destructive edits.
    pub clean: Feature,
    /// `studio.script`: teleprompter script and line tracking.
    pub script: Feature,
}

fn trusted_fact(key: &'static str, because: &'static str) -> Require {
    Require::fact_from(key, &[Source::Probe, Source::App]).because(because)
}

fn studio_breaker(failures: u32, window: Duration) -> Breaker {
    Breaker::off_for_session()
        .trips_after(failures, window)
        .reenable(ReEnable::Manual)
}

pub(crate) fn bool_fact(key: &'static str, value: bool, source: Source) -> Fact {
    Fact {
        key,
        value: if value { "yes" } else { "no" }.into(),
        source,
    }
}

impl StudioFeatures {
    pub(crate) fn register(guard: &Guard) -> Self {
        let record = guard
            .feature(
                StudioCapability::Record.key(),
                StudioCapability::Record.explain(),
            )
            .requires(trusted_fact(
                facts::RECORD_DISK,
                "Recording directory is missing or disk space is too low.",
            ))
            .requires(trusted_fact(
                facts::RECORD_STREAM,
                "No active audio stream is available for recording.",
            ))
            .requires(trusted_fact(
                facts::RECORD_CONFIRMED,
                "Starting or resuming a recording requires in-app confirmation.",
            ))
            .breaker(studio_breaker(STUDIO_RECORD_FAILURES, STUDIO_RECORD_WINDOW))
            .register();

        let export = guard
            .feature(
                StudioCapability::Export.key(),
                StudioCapability::Export.explain(),
            )
            .requires(trusted_fact(
                facts::EXPORT_FORMAT,
                "No supported export format is available or selected.",
            ))
            .requires(trusted_fact(
                facts::EXPORT_WRITABLE_DIR,
                "The export directory is missing or not writable.",
            ))
            .breaker(studio_breaker(STUDIO_EXPORT_FAILURES, STUDIO_EXPORT_WINDOW))
            .register();

        let export_aac = guard
            .feature(
                StudioCapability::ExportAac.key(),
                StudioCapability::ExportAac.explain(),
            )
            .requires(
                Require::fact(facts::EXPORT_ENABLED).because("Studio export is switched off."),
            )
            .requires(trusted_fact(
                facts::EXPORT_FFMPEG,
                "ffmpeg with the aac encoder was not found on PATH.",
            ))
            .breaker(studio_breaker(STUDIO_EXPORT_FAILURES, STUDIO_EXPORT_WINDOW))
            .register();

        let clean = guard
            .feature(
                StudioCapability::Clean.key(),
                StudioCapability::Clean.explain(),
            )
            .requires(trusted_fact(
                facts::CLEAN_ANALYSIS,
                "No finalized take audio is ready for offline analysis.",
            ))
            .requires(trusted_fact(
                facts::CLEAN_EDIT_LIST,
                "No non-destructive edit list is ready for Clean up edits.",
            ))
            .breaker(studio_breaker(STUDIO_CLEAN_FAILURES, STUDIO_CLEAN_WINDOW))
            .register();

        let script = guard
            .feature(
                StudioCapability::Script.key(),
                StudioCapability::Script.explain(),
            )
            .requires(trusted_fact(
                facts::SCRIPT_LOADED,
                "No teleprompter script is loaded.",
            ))
            .requires(trusted_fact(
                facts::SCRIPT_PROMPTER,
                "The teleprompter is not initialized or active.",
            ))
            .breaker(studio_breaker(STUDIO_SCRIPT_FAILURES, STUDIO_SCRIPT_WINDOW))
            .register();

        let studio = StudioFeatures {
            record,
            export,
            export_aac,
            clean,
            script,
        };
        studio.sync(guard);
        studio
    }

    /// Returns the RustGuard [`Feature`] for `cap`.
    pub fn feature(&self, cap: StudioCapability) -> &Feature {
        match cap {
            StudioCapability::Record => &self.record,
            StudioCapability::Export => &self.export,
            StudioCapability::ExportAac => &self.export_aac,
            StudioCapability::Clean => &self.clean,
            StudioCapability::Script => &self.script,
        }
    }

    /// True when `cap` is currently enabled (`On` or `Reduced`).
    pub fn is_enabled(&self, cap: StudioCapability) -> bool {
        self.feature(cap).is_enabled()
    }

    /// Current RustGuard [`State`] of `cap`.
    pub fn state(&self, cap: StudioCapability) -> State {
        self.feature(cap).state()
    }

    /// Why `cap` is switched off (`None` when enabled).
    pub fn reason(&self, cap: StudioCapability) -> Option<String> {
        self.feature(cap).reason()
    }

    /// Mirrors `studio.export` into the `"studio.export"` fact so `studio.export.aac` follows it.
    pub fn sync(&self, guard: &Guard) {
        let on = if self.export.is_enabled() {
            "yes"
        } else {
            "no"
        };
        guard.fact(facts::EXPORT_ENABLED, on, Source::App);
    }
}
