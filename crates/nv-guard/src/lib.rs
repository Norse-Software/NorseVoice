//! The sentinel of Norse Voice (D4).
//!
//! Every [`Capability`] is a Norse RustGuard feature that *requires* the fact `cap.<name>`. When a
//! device connects, the sentinel sets the facts for what the connected devices can do, and RustGuard
//! switches the matching features on; when it disconnects they go off again. A capability that fails
//! (a panic in a driver call) is switched off by RustGuard and logged, and the rest keeps running.
//!
//! On top of the global facts, [`Sentinel::check`] asks the one device in question: with a PodMic USB
//! and a Wireless Micro connected at the same time, the compressor is on as a feature, but the
//! Wireless Micro still has none.
//!
//! The audio engine (D17) is guarded the same way: [`AudioFeatures`] holds `audio.engine` (needs
//! the fact `pipewire.running`; a breaker switches it off after [`ENGINE_CRASHES`] crashes in
//! [`ENGINE_CRASH_WINDOW`] until the person asks to try again), `audio.meter` (needs the fact
//! `audio.engine`, which mirrors the engine feature, so the meters follow the engine), and
//! `audio.soundboard` (needs `audio.engine` and has its own independent manual-recovery breaker after
//! [`SOUNDBOARD_FAILURES`] engine faults in [`SOUNDBOARD_WINDOW`]; a missing or unreadable clip file
//! only marks that pad and is never counted, and nothing here affects recording or monitoring). Audio sends nothing to any device; these features only decide whether
//! the engine and soundboard may run.
//!
//! Recording Studio (D17) is guarded by [`StudioFeatures`] with independent features, facts, and
//! circuit breakers for recording (`studio.record`), export (`studio.export`, `studio.export.aac`),
//! Clean up (`studio.clean`), and script/teleprompter (`studio.script`).

mod processing;
mod studio;

use norse_rustguard::{Breaker, Fact, Failed, Feature, Guard, ReEnable, Require, Source, State};
use nv_core::{Capability, DeviceModel};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Mutex;
use std::time::Duration;

pub use processing::{
    ProcessingCapability, ProcessingFeatures, WORKER_CRASHES, WORKER_WINDOW,
    facts as processing_facts,
};
use studio::bool_fact;
pub use studio::{
    STUDIO_CLEAN_FAILURES, STUDIO_CLEAN_WINDOW, STUDIO_EXPORT_FAILURES, STUDIO_EXPORT_WINDOW,
    STUDIO_RECORD_FAILURES, STUDIO_RECORD_WINDOW, STUDIO_SCRIPT_FAILURES, STUDIO_SCRIPT_WINDOW,
    StudioCapability, StudioDenied, StudioFeatures, facts,
};

/// How many engine crashes switch the audio engine off ...
pub const ENGINE_CRASHES: u32 = 3;
/// ... within this time (research 04, section 2.4: three in ten minutes).
pub const ENGINE_CRASH_WINDOW: Duration = Duration::from_secs(10 * 60);

/// How many soundboard faults switch `audio.soundboard` off ...
pub const SOUNDBOARD_FAILURES: u32 = 3;
/// ... within this time (3 failures in 10 minutes -> manual re-enable).
pub const SOUNDBOARD_WINDOW: Duration = Duration::from_secs(10 * 60);

/// How many voice effect faults switch `audio.voice-fx` off ...
pub const VOICE_FX_FAILURES: u32 = 3;
/// ... within this time (until the person asks to try again).
pub const VOICE_FX_WINDOW: Duration = Duration::from_secs(10 * 60);

/// The RustGuard features of the audio engine.
pub struct AudioFeatures {
    /// `audio.engine`: the engine process may run.
    pub engine: Feature,
    /// `audio.meter`: live meters may be shown.
    pub meter: Feature,
    /// `audio.soundboard`: soundboard playback and bank actions may run.
    pub soundboard: Feature,
    /// `audio.voice-fx`: voice effects (D17.56) may be switched on. Each fault of an effect in
    /// the engine counts; after [`VOICE_FX_FAILURES`] in [`VOICE_FX_WINDOW`] they stay off until
    /// the person asks to try again. Switching an effect off is always allowed.
    pub voice_fx: Feature,
}

impl AudioFeatures {
    fn register(guard: &Guard) -> AudioFeatures {
        let engine = guard
            .feature(
                "audio.engine",
                "The audio engine (norse-voice-engine) that reads the microphones' sound for the \
                 meters",
            )
            .requires(
                Require::fact("pipewire.running").because(
                    "PipeWire is not running in this session, so there is no sound to read.",
                ),
            )
            .breaker(
                Breaker::off_for_session()
                    .trips_after(ENGINE_CRASHES, ENGINE_CRASH_WINDOW)
                    .reenable(ReEnable::Manual),
            )
            .register();
        let meter = guard
            .feature("audio.meter", "Live level meters for a microphone's sound")
            .requires(Require::fact("audio.engine").because("The audio engine is switched off."))
            .register();
        let soundboard = guard
            .feature(
                "audio.soundboard",
                "Soundboard banks, pad playback, and live soundboard output",
            )
            .requires(Require::fact("audio.engine").because("The audio engine is switched off."))
            .breaker(
                Breaker::off_for_session()
                    .trips_after(SOUNDBOARD_FAILURES, SOUNDBOARD_WINDOW)
                    .reenable(ReEnable::Manual),
            )
            .register();
        let voice_fx = guard
            .feature(
                "audio.voice-fx",
                "Voice effects (pitch, robot, radio, echo, ...) on a microphone's processed sound",
            )
            .breaker(
                Breaker::off_for_session()
                    .trips_after(VOICE_FX_FAILURES, VOICE_FX_WINDOW)
                    .reenable(ReEnable::Manual),
            )
            .register();
        let audio = AudioFeatures {
            engine,
            meter,
            soundboard,
            voice_fx,
        };
        audio.sync(guard);
        audio
    }

    /// Sets the fact `audio.engine` from the engine feature, so `audio.meter` follows it. Called
    /// after anything that may switch the engine on or off.
    fn sync(&self, guard: &Guard) {
        let on = if self.engine.is_enabled() {
            "yes"
        } else {
            "no"
        };
        guard.fact("audio.engine", on, Source::App);
    }
}

/// Why the sentinel said no.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Denied {
    /// The device does not have this capability.
    NotOnDevice {
        /// Device name.
        device: &'static str,
        /// The capability.
        capability: Capability,
    },
    /// RustGuard has switched the capability off (it failed, or it was switched off by
    /// `RUSTGUARD=cap.compressor=off`).
    SwitchedOff {
        /// The capability.
        capability: Capability,
        /// RustGuard's reason, when it has one.
        reason: Option<String>,
    },
    /// RustGuard itself is switched off (`RUSTGUARD=off`): no sentinel and no breaker watch the
    /// drivers, so real hardware is left alone. Simulated devices still work.
    GuardOff,
}

impl fmt::Display for Denied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Denied::NotOnDevice { device, capability } => {
                write!(f, "{device} has no {}", capability.label().to_lowercase())
            }
            Denied::SwitchedOff { capability, reason } => {
                write!(f, "{} is switched off", capability.label())?;
                if let Some(r) = reason {
                    write!(f, ": {r}")?;
                }
                Ok(())
            }
            Denied::GuardOff => f.write_str(
                "RustGuard is switched off (RUSTGUARD=off), so real devices are left alone; \
                 unset RUSTGUARD and restart the service",
            ),
        }
    }
}

impl std::error::Error for Denied {}

/// The sentinel: one per process (the service).
pub struct Sentinel {
    guard: Guard,
    caps: BTreeMap<Capability, Feature>,
    audio: AudioFeatures,
    studio: StudioFeatures,
    processing: ProcessingFeatures,
    /// How many connected devices have each capability.
    present: Mutex<BTreeMap<Capability, usize>>,
}

impl Sentinel {
    /// Registers one feature per capability on `guard`. Every capability starts off: no device is
    /// connected yet.
    pub fn new(guard: Guard) -> Self {
        let caps = Capability::ALL
            .into_iter()
            .map(|cap| {
                let feature = guard
                    .feature(cap.key(), cap.explain())
                    .requires(
                        Require::fact_from(cap.key(), &[Source::Probe, Source::App])
                            .because("No connected device has it."),
                    )
                    .register();
                (cap, feature)
            })
            .collect();
        let audio = AudioFeatures::register(&guard);
        let studio = StudioFeatures::register(&guard);
        let processing = ProcessingFeatures::register(&guard);
        Sentinel {
            guard,
            caps,
            audio,
            studio,
            processing,
            present: Mutex::new(BTreeMap::new()),
        }
    }

    /// The audio engine's features.
    pub fn audio(&self) -> &AudioFeatures {
        &self.audio
    }

    /// The Recording Studio features.
    pub fn studio(&self) -> &StudioFeatures {
        &self.studio
    }

    /// Tells the sentinel whether PipeWire is there: `source` is [`Source::Probe`] when its socket
    /// was looked at, [`Source::App`] for the fake backend (no PipeWire needed).
    pub fn pipewire(&self, running: bool, source: Source) {
        self.guard.fact(
            "pipewire.running",
            if running { "yes" } else { "no" },
            source,
        );
        self.audio.sync(&self.guard);
    }

    /// The engine crashed (or could not run): counts against its breaker. Returns true when the
    /// engine may still run (the breaker has not tripped).
    pub fn engine_failed(&self, why: &str) -> bool {
        self.audio
            .engine
            .fail(&std::io::Error::other(why.to_owned()));
        self.audio.sync(&self.guard);
        self.audio.engine.is_enabled()
    }

    /// The person asked to try the engine again: resets its breaker.
    pub fn engine_retry(&self) {
        self.audio.engine.reset();
        self.audio.sync(&self.guard);
    }

    /// Checks whether `audio.soundboard` may run right now.
    pub fn check_soundboard(&self) -> Result<(), String> {
        if self.audio.soundboard.is_enabled() {
            Ok(())
        } else {
            Err(self
                .audio
                .soundboard
                .reason()
                .unwrap_or_else(|| "Soundboard is switched off.".to_owned()))
        }
    }

    /// Current RustGuard [`State`] of `audio.soundboard`.
    pub fn soundboard_state(&self) -> State {
        self.audio.soundboard.state()
    }

    /// Runs `f` inside `audio.soundboard`: catches panics, logs them, and disables only
    /// `audio.soundboard` on panic without affecting recording, monitoring, or the engine.
    pub fn run_soundboard<R>(&self, f: impl FnOnce() -> R) -> Result<R, String> {
        self.check_soundboard()?;
        self.audio.soundboard.run(f).map_err(|_| {
            self.audio
                .soundboard
                .reason()
                .unwrap_or_else(|| "Soundboard is switched off.".to_owned())
        })
    }

    /// A soundboard playback fault (not a missing or unreadable clip file, which only marks its pad)
    /// counts against `audio.soundboard`'s breaker. Returns `true` while `audio.soundboard` remains enabled.
    pub fn soundboard_failed(&self, why: &str) -> bool {
        self.audio
            .soundboard
            .fail(&std::io::Error::other(why.to_owned()));
        self.audio.soundboard.is_enabled()
    }

    /// The person asked to try the soundboard again: resets `audio.soundboard`'s breaker.
    pub fn soundboard_retry(&self) {
        self.audio.soundboard.reset();
    }

    /// Checks whether a voice effect may be switched on right now (`audio.voice-fx`).
    pub fn check_voice_fx(&self) -> Result<(), String> {
        if self.audio.voice_fx.is_enabled() {
            return Ok(());
        }
        Err(self.audio.voice_fx.reason().unwrap_or_else(|| {
            "Voice effects are switched off because they failed repeatedly.".to_owned()
        }))
    }

    /// A voice effect failed in the engine (NaN or infinity): counts against `audio.voice-fx`'s
    /// breaker. Returns `true` while voice effects may still be switched on.
    pub fn voice_fx_failed(&self, why: &str) -> bool {
        self.audio
            .voice_fx
            .fail(&std::io::Error::other(why.to_owned()));
        self.audio.voice_fx.is_enabled()
    }

    /// The person asked to try voice effects again: resets `audio.voice-fx`'s breaker.
    pub fn voice_fx_retry(&self) {
        self.audio.voice_fx.reset();
    }

    /// Current RustGuard [`State`] of `audio.voice-fx`.
    pub fn voice_fx_state(&self) -> State {
        self.audio.voice_fx.state()
    }

    /// The RustGuard handle (for driver features and log records).
    pub fn guard(&self) -> &Guard {
        &self.guard
    }

    /// A device of `model` was connected.
    pub fn connected(&self, model: &DeviceModel) {
        self.adjust(model, true);
        self.guard
            .note("device.connected", format!("{} connected", model.name));
    }

    /// A device of `model` was disconnected.
    pub fn disconnected(&self, model: &DeviceModel) {
        self.adjust(model, false);
        self.guard.note(
            "device.disconnected",
            format!("{} disconnected", model.name),
        );
    }

    fn adjust(&self, model: &DeviceModel, add: bool) {
        let mut present = self.present.lock().unwrap_or_else(|e| e.into_inner());
        for cap in model.capabilities() {
            let n = present.entry(cap).or_insert(0);
            if add {
                *n += 1;
            } else if *n == 0 {
                // A disconnect without a connect is a bug in the caller; never go below zero.
                self.guard.warn(
                    "sentinel.count",
                    format!("{} disconnected more often than connected", model.name),
                );
            } else {
                *n -= 1;
            }
        }
        // All facts at once, so no feature goes off and on while they arrive.
        let facts: Vec<Fact> = Capability::ALL
            .into_iter()
            .map(|cap| Fact {
                key: cap.key(),
                value: if present.get(&cap).copied().unwrap_or(0) > 0 {
                    "yes"
                } else {
                    "no"
                }
                .into(),
                source: Source::Probe,
            })
            .collect();
        drop(present);
        self.guard.add_facts(facts);
    }

    /// May real hardware be touched at all? Not when RustGuard is switched off (`RUSTGUARD=off`):
    /// then every feature reads as on and no breaker counts failures, so nothing would switch a
    /// failing capability or driver off (D4). Simulated devices do not ask.
    pub fn check_hardware(&self) -> Result<(), Denied> {
        if self.guard.is_noop() {
            Err(Denied::GuardOff)
        } else {
            Ok(())
        }
    }

    /// May `model` use `cap` now? Both the device and RustGuard must say yes.
    pub fn check(&self, model: &DeviceModel, cap: Capability) -> Result<(), Denied> {
        if !model.has(cap) {
            return Err(Denied::NotOnDevice {
                device: model.name,
                capability: cap,
            });
        }
        let feature = &self.caps[&cap];
        if feature.is_enabled() {
            Ok(())
        } else {
            Err(Denied::SwitchedOff {
                capability: cap,
                reason: feature.reason(),
            })
        }
    }

    /// Runs `f` as part of `cap`'s feature: a panic inside is caught, logged and switches the
    /// capability off for the rest of the run, instead of taking the service down.
    pub fn run<R>(
        &self,
        model: &DeviceModel,
        cap: Capability,
        f: impl FnOnce() -> R,
    ) -> Result<R, Denied> {
        self.check(model, cap)?;
        self.caps[&cap].run(f).map_err(|_| Denied::SwitchedOff {
            capability: cap,
            reason: self.caps[&cap].reason(),
        })
    }

    /// The capabilities `model` may use now, in panel order. The panel is built from this list.
    pub fn allowed(&self, model: &DeviceModel) -> Vec<Capability> {
        model
            .capabilities()
            .into_iter()
            .filter(|c| self.check(model, *c).is_ok())
            .collect()
    }

    /// RustGuard's state of a capability.
    pub fn state(&self, cap: Capability) -> State {
        self.caps[&cap].state()
    }

    // ---- Recording Studio facts, checks, execution, and recovery (D4, D17) ----

    /// Tells the sentinel whether the recordings directory is writable and has sufficient free
    /// space (`studio.record.disk`).
    pub fn record_disk(&self, ok: bool, source: Source) {
        self.guard
            .add_facts([bool_fact(facts::RECORD_DISK, ok, source)]);
    }

    /// Tells the sentinel whether an active capture stream is available (`studio.record.stream`).
    pub fn record_stream(&self, active: bool, source: Source) {
        self.guard
            .add_facts([bool_fact(facts::RECORD_STREAM, active, source)]);
    }

    /// Tells the sentinel whether starting/resuming a recording has been confirmed in-app
    /// (`studio.record.confirmed`).
    pub fn record_confirmed(&self, confirmed: bool, source: Source) {
        self.guard
            .add_facts([bool_fact(facts::RECORD_CONFIRMED, confirmed, source)]);
    }

    /// Sets all three recording facts atomically.
    pub fn set_record_facts(
        &self,
        disk_ok: bool,
        stream_active: bool,
        confirmed: bool,
        source: Source,
    ) {
        self.guard.add_facts([
            bool_fact(facts::RECORD_DISK, disk_ok, source),
            bool_fact(facts::RECORD_STREAM, stream_active, source),
            bool_fact(facts::RECORD_CONFIRMED, confirmed, source),
        ]);
    }

    /// Tells the sentinel whether a supported export format is ready (`studio.export.format`).
    pub fn export_format(&self, ok: bool, source: Source) {
        self.guard
            .add_facts([bool_fact(facts::EXPORT_FORMAT, ok, source)]);
        self.studio.sync(&self.guard);
    }

    /// Tells the sentinel whether the export destination directory is writable
    /// (`studio.export.writable_dir`).
    pub fn export_writable_dir(&self, writable: bool, source: Source) {
        self.guard
            .add_facts([bool_fact(facts::EXPORT_WRITABLE_DIR, writable, source)]);
        self.studio.sync(&self.guard);
    }

    /// Tells the sentinel whether `ffmpeg` with `aac` encoder support is available
    /// (`studio.export.ffmpeg`).
    pub fn export_ffmpeg(&self, available: bool, source: Source) {
        self.guard
            .add_facts([bool_fact(facts::EXPORT_FFMPEG, available, source)]);
        self.studio.sync(&self.guard);
    }

    /// Sets all export facts atomically and syncs `studio.export.aac`.
    pub fn set_export_facts(
        &self,
        format_ok: bool,
        dir_writable: bool,
        ffmpeg_available: bool,
        source: Source,
    ) {
        self.guard.add_facts([
            bool_fact(facts::EXPORT_FORMAT, format_ok, source),
            bool_fact(facts::EXPORT_WRITABLE_DIR, dir_writable, source),
            bool_fact(facts::EXPORT_FFMPEG, ffmpeg_available, source),
        ]);
        self.studio.sync(&self.guard);
    }

    /// Tells the sentinel whether finalized take audio is ready for Clean up analysis
    /// (`studio.clean.analysis`).
    pub fn clean_analysis(&self, ready: bool, source: Source) {
        self.guard
            .add_facts([bool_fact(facts::CLEAN_ANALYSIS, ready, source)]);
    }

    /// Tells the sentinel whether a non-destructive edit list is ready (`studio.clean.edit_list`).
    pub fn clean_edit_list(&self, ready: bool, source: Source) {
        self.guard
            .add_facts([bool_fact(facts::CLEAN_EDIT_LIST, ready, source)]);
    }

    /// Sets both Clean up facts atomically.
    pub fn set_clean_facts(&self, analysis_ready: bool, edit_list_ready: bool, source: Source) {
        self.guard.add_facts([
            bool_fact(facts::CLEAN_ANALYSIS, analysis_ready, source),
            bool_fact(facts::CLEAN_EDIT_LIST, edit_list_ready, source),
        ]);
    }

    /// Tells the sentinel whether a teleprompter script is loaded (`studio.script.loaded`).
    pub fn script_loaded(&self, loaded: bool, source: Source) {
        self.guard
            .add_facts([bool_fact(facts::SCRIPT_LOADED, loaded, source)]);
    }

    /// Tells the sentinel whether the teleprompter is active/initialized (`studio.script.prompter`).
    pub fn script_prompter(&self, ready: bool, source: Source) {
        self.guard
            .add_facts([bool_fact(facts::SCRIPT_PROMPTER, ready, source)]);
    }

    /// Sets both script/teleprompter facts atomically.
    pub fn set_script_facts(&self, loaded: bool, prompter_ready: bool, source: Source) {
        self.guard.add_facts([
            bool_fact(facts::SCRIPT_LOADED, loaded, source),
            bool_fact(facts::SCRIPT_PROMPTER, prompter_ready, source),
        ]);
    }

    /// May `cap` run right now?
    pub fn check_studio(&self, cap: StudioCapability) -> Result<(), StudioDenied> {
        let feature = self.studio.feature(cap);
        if feature.is_enabled() {
            Ok(())
        } else {
            Err(StudioDenied::SwitchedOff {
                capability: cap,
                reason: feature.reason(),
            })
        }
    }

    /// Checks export readiness for either built-in codecs (`needs_ffmpeg = false`) or AAC via
    /// `ffmpeg` (`needs_ffmpeg = true`).
    pub fn check_studio_export(&self, needs_ffmpeg: bool) -> Result<(), StudioDenied> {
        self.check_studio(StudioCapability::Export)?;
        if needs_ffmpeg {
            self.check_studio(StudioCapability::ExportAac)?;
        }
        Ok(())
    }

    /// Runs `f` inside `cap`'s RustGuard feature: catches panics, logs them, and disables only
    /// `cap` on panic.
    pub fn run_studio<R>(
        &self,
        cap: StudioCapability,
        f: impl FnOnce() -> R,
    ) -> Result<R, StudioDenied> {
        self.check_studio(cap)?;
        let feature = self.studio.feature(cap);
        let res = feature.run(f).map_err(|_| StudioDenied::SwitchedOff {
            capability: cap,
            reason: feature.reason(),
        });
        if cap == StudioCapability::Export {
            self.studio.sync(&self.guard);
        }
        res
    }

    /// Runs fallible `f` inside `cap`'s RustGuard feature: counts returned `Err` values against
    /// `cap`'s circuit breaker and catches panics.
    pub fn try_run_studio<R, E: fmt::Display>(
        &self,
        cap: StudioCapability,
        f: impl FnOnce() -> Result<R, E>,
    ) -> Result<R, Failed<E>> {
        let res = self.studio.feature(cap).try_run(f);
        if cap == StudioCapability::Export {
            self.studio.sync(&self.guard);
        }
        res
    }

    /// Records an external failure for `cap` against its breaker. Returns `true` while `cap`
    /// remains enabled (the breaker has not tripped).
    pub fn studio_failed(&self, cap: StudioCapability, why: &str) -> bool {
        let feature = self.studio.feature(cap);
        feature.fail(&std::io::Error::other(why.to_owned()));
        if cap == StudioCapability::Export {
            self.studio.sync(&self.guard);
        }
        feature.is_enabled()
    }

    /// Resets `cap`'s circuit breaker (for manual recovery after the underlying issue is fixed).
    pub fn studio_retry(&self, cap: StudioCapability) {
        self.studio.feature(cap).reset();
        if cap == StudioCapability::Export {
            self.studio.sync(&self.guard);
        }
    }

    /// RustGuard's current [`State`] for `cap`.
    pub fn studio_state(&self, cap: StudioCapability) -> State {
        self.studio.state(cap)
    }

    /// Studio capabilities currently allowed by RustGuard.
    pub fn studio_allowed(&self) -> Vec<StudioCapability> {
        StudioCapability::ALL
            .into_iter()
            .filter(|c| self.check_studio(*c).is_ok())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use norse_rustguard::GuardBuilder;
    use norse_rustguard::testkit::FakeSystem;
    use nv_core::{ParamKind, ParamSpec, Unit, UsbMatch, Value, Verification};

    const fn p(id: &'static str, capability: Capability) -> ParamSpec {
        ParamSpec {
            id,
            capability,
            label: id,
            kind: ParamKind::Range {
                min: 0.0,
                max: 1.0,
                step: 0.1,
                unit: Unit::None,
            },
            default: Value::Number(0.0),
            choices: &[],
            verification: Verification::Unverified,
        }
    }

    static MIC: DeviceModel = DeviceModel {
        key: "mic",
        name: "Test mic",
        usb: UsbMatch {
            vendor: 1,
            product: Some(1),
        },
        verified_firmware: &[],
        memory: nv_core::Memory::Unknown,
        params: &[
            p("gain", Capability::InputGain),
            p("comp", Capability::Compressor),
        ],
    };
    static RX: DeviceModel = DeviceModel {
        key: "rx",
        name: "Test receiver",
        usb: UsbMatch {
            vendor: 1,
            product: Some(2),
        },
        verified_firmware: &[],
        memory: nv_core::Memory::Unknown,
        params: &[p("out", Capability::OutputGain)],
    };

    fn sentinel(fake: &FakeSystem) -> Sentinel {
        Sentinel::new(
            GuardBuilder::new("nv-guard-test")
                .testkit(fake)
                .start_detached(),
        )
    }

    #[test]
    fn nothing_is_allowed_before_a_device_connects() {
        let fake = FakeSystem::new();
        let s = sentinel(&fake);
        assert!(s.allowed(&MIC).is_empty());
        assert!(matches!(
            s.check(&MIC, Capability::Compressor),
            Err(Denied::SwitchedOff { .. })
        ));
    }

    #[test]
    fn a_device_only_gets_what_it_has() {
        let fake = FakeSystem::new();
        let s = sentinel(&fake);
        s.connected(&MIC);
        s.connected(&RX);
        assert_eq!(
            s.allowed(&MIC),
            vec![Capability::InputGain, Capability::Compressor]
        );
        assert_eq!(s.allowed(&RX), vec![Capability::OutputGain]);
        // The compressor feature is on (the mic has it), but the receiver still may not use it.
        assert!(matches!(
            s.check(&RX, Capability::Compressor),
            Err(Denied::NotOnDevice { .. })
        ));
    }

    #[test]
    fn capabilities_go_off_when_the_last_device_with_them_leaves() {
        let fake = FakeSystem::new();
        let s = sentinel(&fake);
        s.connected(&MIC);
        s.connected(&MIC);
        s.disconnected(&MIC);
        assert!(s.check(&MIC, Capability::Compressor).is_ok());
        s.disconnected(&MIC);
        assert!(s.check(&MIC, Capability::Compressor).is_err());
    }

    #[test]
    fn rustguard_off_leaves_real_hardware_alone() {
        let fake = FakeSystem::new();
        fake.set_env("RUSTGUARD", "off");
        let s = sentinel(&fake);
        assert!(s.guard().is_noop());
        assert_eq!(s.check_hardware(), Err(Denied::GuardOff));
        let fake = FakeSystem::new();
        assert_eq!(sentinel(&fake).check_hardware(), Ok(()));
    }

    #[test]
    fn a_disconnect_without_a_connect_does_not_hide_another_device() {
        let fake = FakeSystem::new();
        let s = sentinel(&fake);
        s.disconnected(&MIC); // a caller bug: must not let the count go below zero
        s.connected(&MIC);
        assert!(s.check(&MIC, Capability::Compressor).is_ok());
        s.disconnected(&MIC);
        assert!(s.check(&MIC, Capability::Compressor).is_err());
    }

    #[test]
    fn the_engine_needs_pipewire_and_three_crashes_switch_it_off_until_retried() {
        let fake = FakeSystem::new();
        let s = sentinel(&fake);
        let a = s.audio();
        assert!(!a.engine.is_enabled(), "no PipeWire known yet");
        assert!(!a.meter.is_enabled(), "the meters follow the engine");
        s.pipewire(true, Source::Probe);
        assert!(a.engine.is_enabled() && a.meter.is_enabled());
        assert!(s.engine_failed("crash 1"));
        assert!(s.engine_failed("crash 2"));
        assert!(!s.engine_failed("crash 3"));
        assert!(!a.engine.is_enabled() && !a.meter.is_enabled());
        s.engine_retry();
        assert!(a.engine.is_enabled() && a.meter.is_enabled());
        s.pipewire(false, Source::Probe);
        assert!(!a.engine.is_enabled() && !a.meter.is_enabled());
    }

    #[test]
    fn a_panic_switches_only_that_capability_off() {
        let fake = FakeSystem::new();
        let s = sentinel(&fake);
        s.connected(&MIC);
        let r: Result<(), _> = s.run(&MIC, Capability::Compressor, || panic!("driver bug"));
        assert!(r.is_err());
        assert!(s.check(&MIC, Capability::Compressor).is_err());
        assert!(s.check(&MIC, Capability::InputGain).is_ok());
    }
}
