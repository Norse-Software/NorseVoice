//! "Make the mix available to other programs" (D17.54): the service side of the Norse Voice Mix
//! source.
//!
//! * **The switch** is off at first and remembered in `config.toml` (`voice-mix = true`). When
//!   the service starts with it on, it waits for PipeWire (at most [`RESTORE_WAIT`]) and turns
//!   the source on.
//! * **A lease of its own.** While on, the engine runs even with no window open, and every
//!   connected microphone the service can open is held open (the same devices a recording
//!   uses). The engine publishes `norse_voice.mix`; the studio's strips, fader and limiter shape
//!   it as they shape `Mix.wav`.
//! * **Microphones come and go.** A device plugged in later joins (once PipeWire lists its
//!   audio; a few tries a couple of seconds apart, and only after a plug event), one unplugged
//!   leaves. With none, the source gives silence and stays.
//! * **Never more than that.** The system's default microphone is never changed (D17.9), and
//!   no PipeWire or WirePlumber file is written: the node lives as long as the engine does.

use super::{AudioNode, State};
use crate::service::{Service, lock};
use nv_audio::proto::{Command, Target};
use nv_ipc::{Event, Response, VoiceMixStatus};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// How long the service waits for PipeWire at start before it turns a saved switch on.
pub(crate) const RESTORE_WAIT: Duration = Duration::from_secs(30);

/// How long after a plug event the devices are looked at again (PipeWire lists a new
/// microphone's audio a moment after the USB device appears).
const HOTPLUG_SETTLE: Duration = Duration::from_millis(1500);

/// Tries to open a microphone whose audio PipeWire did not list yet.
const HOTPLUG_RETRIES: u32 = 4;

/// Between those tries.
const HOTPLUG_RETRY_EVERY: Duration = Duration::from_secs(2);

/// What the engine last said about the source ([`nv_audio::proto::Report::VoiceMix`]).
#[derive(Clone, Debug, Default)]
pub(super) struct EngineMix {
    pub(super) on: bool,
    pub(super) node: Option<String>,
    pub(super) devices: Vec<String>,
    pub(super) error: Option<String>,
    pub(super) underruns: u64,
    pub(super) dropped: u64,
}

/// The source as the service holds it.
#[derive(Debug, Default)]
pub(super) struct VoiceMixState {
    /// The switch (for this run of the service).
    pub(super) on: bool,
    /// The devices the source holds open in the engine.
    pub(super) sources: Vec<String>,
    /// The engine's last word on it, while the engine runs.
    pub(super) engine: Option<EngineMix>,
    /// Why it cannot be on, from the service's side (the engine is off, ...).
    pub(super) error: Option<String>,
}

impl VoiceMixState {
    /// True when the source holds `device` open.
    pub(super) fn holds(&self, device: &str) -> bool {
        self.sources.iter().any(|s| s == device)
    }
}

impl Service {
    /// The source's state now (call with the audio state locked).
    pub(super) fn voice_mix_status_now(&self, st: &State) -> VoiceMixStatus {
        let vm = &st.voice_mix;
        let engine = vm.engine.as_ref().filter(|_| vm.on && st.engine.is_some());
        VoiceMixStatus {
            on: vm.on,
            active: engine.is_some_and(|e| e.on),
            node: engine.and_then(|e| e.node.clone()),
            description: nv_ipc::VOICE_MIX_DESCRIPTION.to_owned(),
            devices: engine.map(|e| e.devices.clone()).unwrap_or_default(),
            error: vm
                .error
                .clone()
                .or_else(|| engine.and_then(|e| e.error.clone())),
            underruns: engine.map_or(0, |e| e.underruns),
            dropped: engine.map_or(0, |e| e.dropped),
        }
    }

    /// Answers `voice-mix-status`. Starts nothing.
    pub(crate) fn voice_mix_status(&self) -> Response {
        let st = lock(&self.audio().state);
        Response::VoiceMix {
            status: self.voice_mix_status_now(&st),
        }
    }

    /// True while the switch is on (for this run).
    pub(crate) fn voice_mix_on(&self) -> bool {
        self.audio().voice_mix_on.load(Ordering::Acquire)
    }

    /// Answers `voice-mix-set`: saves the switch, then turns the source on or off.
    pub(crate) fn voice_mix_set(&self, on: bool) -> Response {
        if let Some(path) = self.config_path()
            && let Err(e) = crate::config::set_voice_mix(path, on)
        {
            self.guard().warn(
                "audio.voice-mix-save",
                format!("The Norse Voice Mix switch could not be saved: {e}"),
            );
        }
        self.voice_mix_apply(on);
        self.voice_mix_status()
    }

    /// Turns the source on with the saved switch, at service start: waits (in its own thread, at
    /// most [`RESTORE_WAIT`]) until PipeWire is there, so a login where the service starts
    /// first does not count against the engine's breaker.
    pub fn restore_voice_mix(&self) {
        let saved = self
            .config_path()
            .and_then(|p| crate::config::load(p).ok())
            .is_some_and(|c| c.voice_mix);
        if !saved {
            return;
        }
        if self.audio().config.fake.is_some() {
            self.voice_mix_apply(true);
            return;
        }
        let weak = self.me();
        let spawned = std::thread::Builder::new()
            .name("nv-voice-mix-restore".into())
            .spawn(move || {
                let deadline = Instant::now() + RESTORE_WAIT;
                while !nv_audio::pipewire_present() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(500));
                }
                if let Some(svc) = weak.upgrade() {
                    svc.voice_mix_apply(true);
                }
            });
        if let Err(e) = spawned {
            eprintln!("norse-voiced: could not start nv-voice-mix-restore ({e})");
        }
    }

    /// Turns the source on or off for this run (the saved switch is not touched).
    pub(crate) fn voice_mix_apply(&self, on: bool) {
        if on {
            {
                let mut st = lock(&self.audio().state);
                st.voice_mix.on = true;
                self.audio().voice_mix_on.store(true, Ordering::Release);
            }
            self.set_virtual_source_active(true);
            self.voice_mix_sync();
        } else {
            let (stopped, status) = {
                let mut st = lock(&self.audio().state);
                if !st.voice_mix.on {
                    return;
                }
                st.voice_mix.on = false;
                st.voice_mix.error = None;
                st.voice_mix.engine = None;
                self.audio().voice_mix_on.store(false, Ordering::Release);
                self.engine_command(&mut st, &Command::SetVoiceMix { on: false });
                let prev = std::mem::take(&mut st.voice_mix.sources);
                let stopped = if st.has_any_leases() {
                    for src in prev {
                        if !st.device_in_use(&src) {
                            st.status.nodes.retain(|n| n.device != src);
                            st.status.monitors.retain(|m| m.device != src);
                            st.remove_device_telemetry(&src);
                            self.engine_command(&mut st, &Command::Close { device: src });
                        }
                    }
                    None
                } else {
                    Some(self.take_engine_on_idle(&mut st))
                };
                (stopped, self.voice_mix_status_now(&st))
            };
            if let Some((running, audio)) = stopped
                && running.is_some()
            {
                self.stop_engine(running);
                self.broadcast(&Event::AudioChanged { status: audio });
            }
            self.set_virtual_source_active(false);
            self.broadcast(&Event::VoiceMixChanged { status });
        }
    }

    /// The devices the source should hold: every connected one whose audio the engine can open
    /// (a simulated one only with the fake backend).
    fn voice_mix_wanted(&self) -> Vec<(String, Target)> {
        let fake = self.audio().config.fake.is_some();
        self.device_ids()
            .into_iter()
            .filter_map(|id| {
                let target = self.audio_target(&id).ok()?;
                (target != Target::Synthetic || fake).then_some((id, target))
            })
            .collect()
    }

    /// Brings the engine, the open devices and the source in line with the switch: starts the
    /// engine when needed, opens devices that came, closes those that went, opens again one
    /// whose audio could not be opened, and publishes the source. Then sends the studio's strips
    /// for them. Does nothing while the switch is off.
    pub(crate) fn voice_mix_sync(&self) {
        if !self.voice_mix_on() {
            return;
        }
        let wanted = self.voice_mix_wanted();
        let sources = {
            let mut st = lock(&self.audio().state);
            if !st.voice_mix.on {
                return;
            }
            let mut started = false;
            if st.engine.is_none() {
                self.probe_pipewire();
                let engine = &self.sentinel().audio().engine;
                if !engine.is_enabled() {
                    let why = engine
                        .reason()
                        .unwrap_or_else(|| "it is switched off".into());
                    st.voice_mix.error = Some(format!(
                        "Norse Voice Mix is not available: the audio engine is off ({why}). Use \
                         \"Try again\" once the cause is fixed."
                    ));
                    let status = self.voice_mix_status_now(&st);
                    drop(st);
                    self.broadcast(&Event::VoiceMixChanged { status });
                    return;
                }
                match self.spawn_engine(&mut st) {
                    Ok(()) => started = true,
                    Err(e) => {
                        st.voice_mix.error = Some(format!("Norse Voice Mix is not available: {e}"));
                        let status = self.voice_mix_status_now(&st);
                        drop(st);
                        self.broadcast(&Event::VoiceMixChanged { status });
                        return;
                    }
                }
            }
            st.voice_mix.error = None;
            // Devices that went away leave.
            let gone: Vec<String> = st
                .voice_mix
                .sources
                .iter()
                .filter(|s| !wanted.iter().any(|(id, _)| id == *s))
                .cloned()
                .collect();
            st.voice_mix.sources.retain(|s| !gone.contains(s));
            for src in gone {
                if !st.device_in_use(&src) {
                    st.status.nodes.retain(|n| n.device != src);
                    st.status.monitors.retain(|m| m.device != src);
                    st.remove_device_telemetry(&src);
                    self.engine_command(&mut st, &Command::Close { device: src });
                }
            }
            for (id, target) in wanted {
                let failed = st
                    .status
                    .nodes
                    .iter()
                    .any(|n| n.device == id && n.error.is_some());
                if !st.device_in_use(&id) {
                    st.status.nodes.push(AudioNode {
                        device: id.clone(),
                        node: None,
                        channels: None,
                        rate: None,
                        error: None,
                    });
                    self.open_in_engine(&mut st, &id, target);
                } else if failed && st.voice_mix.holds(&id) {
                    // Its audio could not be opened (or ended): try again.
                    self.engine_command(&mut st, &Command::Close { device: id.clone() });
                    if let Some(n) = st.status.nodes.iter_mut().find(|n| n.device == id) {
                        n.error = None;
                    }
                    self.open_in_engine(&mut st, &id, target);
                }
                if !st.voice_mix.holds(&id) {
                    st.voice_mix.sources.push(id);
                }
            }
            self.engine_command(&mut st, &Command::SetVoiceMix { on: true });
            if started {
                let status = self.audio_status_now(&st);
                self.tell_audio(&st, &status);
            }
            st.voice_mix.sources.clone()
        };
        self.voice_mix_sync_mixer(&sources);
    }

    /// True while a device of the source could not be opened (its audio is not listed yet).
    fn voice_mix_waits_for_audio(&self) -> bool {
        let st = lock(&self.audio().state);
        st.voice_mix.on
            && st
                .status
                .nodes
                .iter()
                .any(|n| n.error.is_some() && st.voice_mix.sources.contains(&n.device))
    }

    /// After a device was plugged in or out while the switch is on: looks again once PipeWire
    /// had a moment, and a few more times while a device's audio cannot be opened yet. Runs in
    /// its own short-lived thread (it may be called under the device list's lock).
    pub(crate) fn voice_mix_after_hotplug(&self) {
        if !self.voice_mix_on() {
            return;
        }
        let weak = self.me();
        let spawned = std::thread::Builder::new()
            .name("nv-voice-mix-sync".into())
            .spawn(move || {
                std::thread::sleep(HOTPLUG_SETTLE);
                for attempt in 0..=HOTPLUG_RETRIES {
                    let Some(svc) = weak.upgrade() else {
                        return;
                    };
                    if attempt > 0 && !svc.voice_mix_waits_for_audio() {
                        return;
                    }
                    svc.voice_mix_sync();
                    drop(svc);
                    std::thread::sleep(HOTPLUG_RETRY_EVERY);
                }
            });
        if let Err(e) = spawned {
            eprintln!("norse-voiced: could not start nv-voice-mix-sync ({e})");
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::audio::EngineConfig;
    use crate::service::Service;
    use nv_guard::Sentinel;
    use nv_ipc::{Request, Response, VoiceMixStatus};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    fn engine_bin() -> Option<PathBuf> {
        let found = std::env::current_exe().ok().and_then(|exe| {
            exe.ancestors().skip(1).find_map(|dir| {
                [
                    dir.join(nv_audio::ENGINE_BINARY),
                    dir.join("debug").join(nv_audio::ENGINE_BINARY),
                ]
                .into_iter()
                .find(|p| p.is_file())
            })
        });
        if found.is_none() {
            assert!(
                std::env::var_os("NV_IT_REQUIRE").is_none(),
                "norse-voice-engine binary missing"
            );
            eprintln!("SKIPPED: norse-voice-engine binary not found");
        }
        found
    }

    fn service(engine: Option<PathBuf>, config: &Path) -> Arc<Service> {
        let guard = norse_rustguard::GuardBuilder::new("nv-daemon-voice-mix-test").start_detached();
        Service::with_engine(
            Sentinel::new(guard),
            None,
            Some(config.to_path_buf()),
            EngineConfig {
                program: engine,
                fake: Some(String::new()),
            },
        )
    }

    fn status(svc: &Service) -> VoiceMixStatus {
        let Response::VoiceMix { status } = svc.handle(Request::VoiceMixStatus) else {
            panic!("expected VoiceMix");
        };
        status
    }

    /// Waits until `ok` holds for the source's status, and returns that status.
    fn wait(svc: &Service, what: &str, ok: impl Fn(&VoiceMixStatus) -> bool) -> VoiceMixStatus {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let s = status(svc);
            if ok(&s) {
                return s;
            }
            assert!(Instant::now() < deadline, "{what}: {s:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn the_switch_keeps_the_engine_up_is_remembered_and_takes_in_devices() {
        let Some(bin) = engine_bin() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("norse-voice/config.toml");

        let svc = service(Some(bin.clone()), &config);
        let off = status(&svc);
        assert!(!off.on && !off.active, "off at first: {off:?}");
        assert_eq!(off.description, "Norse Voice Mix");
        assert!(!svc.engine_running(), "nothing runs while it is off");

        // On with no microphone: the engine runs only for the source, which gives silence.
        let Response::VoiceMix { status: set } = svc.handle(Request::VoiceMixSet { on: true })
        else {
            panic!("expected VoiceMix");
        };
        assert!(set.on);
        let s = wait(&svc, "the node is published", |s| s.active);
        assert_eq!(s.node.as_deref(), Some(nv_ipc::VOICE_MIX_NODE));
        assert!(s.devices.is_empty(), "{s:?}");
        assert!(svc.engine_running(), "the source holds a lease of its own");
        assert!(
            crate::config::load(&config).unwrap().voice_mix,
            "the switch is saved"
        );

        // A microphone plugged in joins the mix.
        let dev = svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        let s = wait(&svc, "the device joins", |s| s.devices.contains(&dev));
        assert!(s.active && s.error.is_none(), "{s:?}");
        let Response::AudioStatus { status: audio } = svc.handle(Request::AudioStatus) else {
            panic!("expected AudioStatus");
        };
        assert!(
            audio.nodes.iter().any(|n| n.device == dev),
            "the device is open: {audio:?}"
        );

        // The service stops and starts again: the saved switch brings the source back.
        svc.stop_audio();
        assert!(!svc.engine_running());
        drop(svc);
        let svc = service(Some(bin), &config);
        let dev = svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        svc.restore_voice_mix();
        let s = wait(&svc, "the saved switch restores it", |s| {
            s.active && s.devices.contains(&dev)
        });
        assert!(s.on);

        // Off: the node goes, nothing else holds the engine, so it stops; the switch is saved.
        let Response::VoiceMix { status: off } = svc.handle(Request::VoiceMixSet { on: false })
        else {
            panic!("expected VoiceMix");
        };
        assert!(!off.on && !off.active && off.devices.is_empty(), "{off:?}");
        let deadline = Instant::now() + Duration::from_secs(5);
        while svc.engine_running() {
            assert!(
                Instant::now() < deadline,
                "the engine stops with the switch"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!crate::config::load(&config).unwrap().voice_mix);
        svc.stop_audio();
    }

    #[test]
    fn the_switch_turns_the_soundboard_gate_on_and_says_why_without_an_engine() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        // An engine program that does not exist: the switch is kept, the error is plain.
        let svc = service(Some(dir.path().join("no-such-engine")), &config);
        let Response::VoiceMix { status } = svc.handle(Request::VoiceMixSet { on: true }) else {
            panic!("expected VoiceMix");
        };
        assert!(status.on && !status.active, "{status:?}");
        let why = status.error.expect("an error says why");
        assert!(why.contains("Norse Voice Mix is not available"), "{why}");
        let Response::SoundboardStatus { status: sb } = svc.handle(Request::SoundboardStatus)
        else {
            panic!("expected SoundboardStatus");
        };
        assert!(
            sb.virtual_source_active,
            "soundboard_play from the assistant now needs the D17.33 switch"
        );
        svc.handle(Request::VoiceMixSet { on: false });
        let Response::SoundboardStatus { status: sb } = svc.handle(Request::SoundboardStatus)
        else {
            panic!("expected SoundboardStatus");
        };
        assert!(!sb.virtual_source_active);
        assert!(!svc.engine_running());
    }
}
