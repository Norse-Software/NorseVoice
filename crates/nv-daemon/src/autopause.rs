//! Automatic pause rules (D17.29, D16) and logind sleep inhibition for Recording Studio.
//!
//! # Rules
//!
//! * **Single wireless transmitter dropout:** when a recording uses a single wireless transmitter
//!   and that transmitter drops out, a dropout marker is emitted and the recording pauses cleanly
//!   with `PauseOrigin::Auto`. When two or more sources or transmitters are active, a dropout
//!   only records the marker (and silences the affected track in the engine) without interrupting
//!   the other speaker.
//! * **End of script:** when the teleprompter signals end of script and `script_end` is enabled,
//!   the recording pauses cleanly with `PauseOrigin::Auto`.
//! * **System sleep / suspend:** always enabled. A `delay` sleep inhibitor lock is acquired from
//!   `org.freedesktop.login1.Manager` *only* while recording is actively running (`Recording`), and
//!   released immediately on pause, stop, or `PrepareForSleep(true)`. Zero inhibitors, zero
//!   timers, and zero background D-Bus listeners exist when idle or paused.

use crate::studio::StudioDeviceInfo;
use nv_ipc::AutoPauseNote;
use nv_record::AutoPauseEvent;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{JoinHandle, ThreadId};

pub(crate) const LOGIND_SERVICE: &str = "org.freedesktop.login1";
pub(crate) const LOGIND_PATH: &str = "/org/freedesktop/login1";
pub(crate) const LOGIND_INTERFACE: &str = "org.freedesktop.login1.Manager";

/// Where to connect to `org.freedesktop.login1.Manager`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum LogindTarget {
    /// System D-Bus (`org.freedesktop.login1`), honoring `DBUS_SYSTEM_BUS_ADDRESS`.
    System,
    /// Explicit D-Bus address (for private `dbus-daemon` tests).
    Address(String),
    /// Disabled (for unit tests that must not touch system `logind`).
    #[default]
    Disabled,
}

impl LogindTarget {
    /// Selects the logind target from `NV_LOGIND_BUS` (or `System` when unset).
    pub fn from_env() -> Self {
        match std::env::var("NV_LOGIND_BUS") {
            Ok(v) => {
                let trimmed = v.trim();
                if trimmed.is_empty() {
                    Self::System
                } else if matches!(trimmed, "off" | "disabled" | "none") {
                    Self::Disabled
                } else {
                    Self::Address(trimmed.to_owned())
                }
            }
            Err(_) => Self::System,
        }
    }
}

/// Active `org.freedesktop.login1` sleep inhibitor + `PrepareForSleep` listener.
///
/// Exists *only* while recording is actively running (`Recording`). Dropping or calling
/// [`SleepInhibitor::release`] immediately closes the D-Bus connection, releases the inhibitor FD,
/// and joins the watcher thread.
pub struct SleepInhibitor {
    stop: Arc<AtomicBool>,
    conn: Option<zbus::blocking::Connection>,
    thread_id: Option<ThreadId>,
    handle: Option<JoinHandle<()>>,
}

impl SleepInhibitor {
    /// An inactive inhibitor (nothing held, no thread running).
    pub fn inactive() -> Self {
        Self {
            stop: Arc::new(AtomicBool::new(true)),
            conn: None,
            thread_id: None,
            handle: None,
        }
    }

    /// True while a D-Bus inhibitor lock is held on an active watcher thread.
    pub fn is_active(&self) -> bool {
        self.conn.is_some() && self.handle.is_some()
    }

    /// Acquires a `delay` sleep inhibitor (`Inhibit("sleep", ...)`) and listens for
    /// `PrepareForSleep(true)`. If `target` is [`LogindTarget::Disabled`] or logind is
    /// unavailable, logs a note/warning via `on_log` and returns an inactive inhibitor so
    /// recording can still proceed.
    pub fn acquire(
        target: &LogindTarget,
        on_prepare_sleep: Arc<dyn Fn() + Send + Sync>,
        on_log: &dyn Fn(&'static str, &str),
    ) -> Self {
        if *target == LogindTarget::Disabled {
            return Self::inactive();
        }
        let target = target.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let (ready_tx, ready_rx) =
            mpsc::sync_channel::<Result<(zbus::blocking::Connection, ThreadId), String>>(1);

        let spawned = std::thread::Builder::new()
            .name("nv-sleep".into())
            .spawn(move || {
                run_sleep_watcher(target, stop_thread, ready_tx, on_prepare_sleep);
            });

        let handle = match spawned {
            Ok(h) => h,
            Err(e) => {
                on_log(
                    "autopause.sleep-thread",
                    &format!("Could not start sleep inhibitor watcher thread: {e}"),
                );
                return Self::inactive();
            }
        };

        match ready_rx.recv() {
            Ok(Ok((conn, thread_id))) => Self {
                stop,
                conn: Some(conn),
                thread_id: Some(thread_id),
                handle: Some(handle),
            },
            Ok(Err(why)) => {
                let _ = handle.join();
                on_log("autopause.sleep-inhibit", &why);
                Self::inactive()
            }
            Err(_) => {
                let _ = handle.join();
                on_log(
                    "autopause.sleep-inhibit",
                    "Sleep inhibitor watcher exited before acquiring lock",
                );
                Self::inactive()
            }
        }
    }

    /// Releases the sleep inhibitor FD and stops the `PrepareForSleep` listener thread.
    pub fn release(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(conn) = self.conn.take() {
            let _ = conn.close();
        }
        if let Some(handle) = self.handle.take() {
            let is_self = self.thread_id == Some(std::thread::current().id());
            if !is_self {
                let _ = handle.join();
            }
        }
        self.thread_id = None;
    }
}

impl Drop for SleepInhibitor {
    fn drop(&mut self) {
        self.release();
    }
}

pub(crate) fn connect_logind(target: &LogindTarget) -> Result<zbus::blocking::Connection, String> {
    match target {
        LogindTarget::System => zbus::blocking::Connection::system()
            .map_err(|e| format!("system D-Bus unavailable: {e}")),
        LogindTarget::Address(addr) => zbus::blocking::connection::Builder::address(addr.as_str())
            .map_err(|e| format!("invalid D-Bus address {addr:?}: {e}"))?
            .build()
            .map_err(|e| format!("D-Bus connection to {addr:?} failed: {e}")),
        LogindTarget::Disabled => Err("logind sleep inhibitor is disabled".to_owned()),
    }
}

fn run_sleep_watcher(
    target: LogindTarget,
    stop: Arc<AtomicBool>,
    ready_tx: mpsc::SyncSender<Result<(zbus::blocking::Connection, ThreadId), String>>,
    on_prepare_sleep: Arc<dyn Fn() + Send + Sync>,
) {
    let conn = match connect_logind(&target) {
        Ok(c) => c,
        Err(why) => {
            let _ = ready_tx.send(Err(why));
            return;
        }
    };

    let proxy =
        match zbus::blocking::Proxy::new(&conn, LOGIND_SERVICE, LOGIND_PATH, LOGIND_INTERFACE) {
            Ok(p) => p,
            Err(e) => {
                let _ = ready_tx.send(Err(format!("logind proxy creation failed: {e}")));
                let _ = conn.close();
                return;
            }
        };

    // Subscribe to PrepareForSleep before acquiring the inhibitor so no transition can be missed.
    let signals = match proxy.receive_signal("PrepareForSleep") {
        Ok(s) => s,
        Err(e) => {
            let _ = ready_tx.send(Err(format!(
                "could not subscribe to logind PrepareForSleep: {e}"
            )));
            let _ = conn.close();
            return;
        }
    };

    let fd: zbus::zvariant::OwnedFd = match proxy.call(
        "Inhibit",
        &("sleep", "Voice", "Recording in progress", "delay"),
    ) {
        Ok(fd) => fd,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("logind Inhibit(\"sleep\") failed: {e}")));
            drop(signals);
            let _ = conn.close();
            return;
        }
    };

    let mut held_fd = Some(fd);
    if ready_tx
        .send(Ok((conn.clone(), std::thread::current().id())))
        .is_err()
    {
        drop(held_fd.take());
        drop(signals);
        let _ = conn.close();
        return;
    }

    for msg in signals {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let Ok(going_to_sleep) = msg.body().deserialize::<bool>() else {
            continue;
        };
        if going_to_sleep {
            on_prepare_sleep();
            // Drop the inhibitor FD immediately after pausing & syncing so suspend proceeds.
            drop(held_fd.take());
            break;
        }
    }

    drop(held_fd.take());
    let _ = conn.close();
}

/// Returns `true` when `sources` consists of a single wireless receiver with at most one
/// connected transmitter (default rule for `tx_dropout`, D17.29).
///
/// Specifically:
/// * Exactly one source in `sources`, matching a `wireless-micro` device in `devices`.
/// * Exactly one transmitter (`tx1` or `tx2`) is currently connected on that receiver.
pub(crate) fn is_single_wireless_tx(sources: &[String], devices: &[StudioDeviceInfo]) -> bool {
    if sources.len() != 1 {
        return false;
    }
    let Some(dev) = devices.iter().find(|d| d.id == sources[0]) else {
        return false;
    };
    if dev.model != "wireless-micro" {
        return false;
    }
    dev.transmitters.iter().filter(|t| t.connected).count() == 1
}

/// Maps a D16 watched parameter id (`"tx1.noise"`, `"tx2.noise"`) to `(tx_id, tx_label)`.
pub(crate) fn tx_info_from_param(param: &str) -> Option<(&'static str, &'static str)> {
    match param {
        "tx1.noise" => Some(("tx1", "TX1")),
        "tx2.noise" => Some(("tx2", "TX2")),
        _ => None,
    }
}

/// Resolves the 0-based track index in `build_track_specs` for a wireless transmitter on
/// `device_id` (`"TX1"` -> 0, `"TX2"` -> 1 relative to the device's tracks).
pub(crate) fn wireless_tx_track_index(
    sources: &[String],
    devices: &[StudioDeviceInfo],
    device_id: &str,
    tx_label: &str,
) -> Option<usize> {
    let mut track_offset = 0usize;
    for src in sources {
        if let Some(dev) = devices.iter().find(|d| d.id == *src) {
            if dev.model == "wireless-micro" {
                if dev.id == device_id {
                    return match tx_label {
                        "TX1" | "tx1" | "tx1.noise" => Some(track_offset),
                        "TX2" | "tx2" | "tx2.noise" => Some(track_offset + 1),
                        _ => None,
                    };
                }
                track_offset += 2;
            } else {
                track_offset += 1;
            }
        } else if nv_ipc::pipewire_source_name(src).is_some() {
            track_offset += 1;
        }
    }
    None
}

/// Formats `frames` at `rate` Hz as `HH:MM:SS` (matching `nv_record::transport::hms`).
pub(crate) fn format_hms(frames: u64, rate: u32) -> String {
    let s = frames / u64::from(rate.max(1));
    format!("{:02}:{:02}:{:02}", s / 3600, s % 3600 / 60, s % 60)
}

/// Builds the plain-English [`AutoPauseNote`] matching `nv_record::Transport::auto_pause`.
pub(crate) fn auto_pause_note(event: &AutoPauseEvent, frames: u64, rate: u32) -> AutoPauseNote {
    let at = format_hms(frames, rate);
    match event {
        AutoPauseEvent::TransmitterDropout { tx } => AutoPauseNote {
            reason: "transmitter_dropout".to_owned(),
            message: format!("{tx} dropped out at {at}. Press P to resume."),
        },
        AutoPauseEvent::Silence { silent_secs } => AutoPauseNote {
            reason: "silence".to_owned(),
            message: format!("No sound for {silent_secs} s at {at}. Press P to resume."),
        },
        AutoPauseEvent::ScriptEnd => AutoPauseNote {
            reason: "script_end".to_owned(),
            message: format!("The script ended at {at}. Press P to resume."),
        },
        AutoPauseEvent::BeforeSleep => AutoPauseNote {
            reason: "before_sleep".to_owned(),
            message: format!("The computer is going to sleep. Paused at {at}. Press P to resume."),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_ipc::TransmitterState;

    fn wireless_dev(id: &str, tx1: bool, tx2: bool) -> StudioDeviceInfo {
        StudioDeviceInfo {
            channel_use: nv_audio::proto::ChannelUse::default(),
            id: id.to_owned(),
            model: "wireless-micro".to_owned(),
            name: "Wireless Micro".to_owned(),
            transmitters: vec![
                TransmitterState {
                    id: "tx1".to_owned(),
                    connected: tx1,
                    battery_pct: None,
                    muted: None,
                },
                TransmitterState {
                    id: "tx2".to_owned(),
                    connected: tx2,
                    battery_pct: None,
                    muted: None,
                },
            ],
        }
    }

    fn podmic_dev(id: &str) -> StudioDeviceInfo {
        StudioDeviceInfo {
            channel_use: nv_audio::proto::ChannelUse::default(),
            id: id.to_owned(),
            model: "podmic-usb".to_owned(),
            name: "PodMic USB".to_owned(),
            transmitters: Vec::new(),
        }
    }

    #[test]
    fn single_wireless_tx_detection_and_track_indexing() {
        let one_tx = vec![wireless_dev("usb-1", true, false)];
        assert!(is_single_wireless_tx(&["usb-1".into()], &one_tx));

        let two_tx = vec![wireless_dev("usb-1", true, true)];
        assert!(!is_single_wireless_tx(&["usb-1".into()], &two_tx));

        let none_tx = vec![wireless_dev("usb-1", false, false)];
        assert!(!is_single_wireless_tx(&["usb-1".into()], &none_tx));

        let mixed = vec![podmic_dev("usb-2"), wireless_dev("usb-1", true, false)];
        assert!(!is_single_wireless_tx(
            &["usb-2".into(), "usb-1".into()],
            &mixed
        ));
        assert!(!is_single_wireless_tx(&["usb-2".into()], &mixed));
        assert!(!is_single_wireless_tx(&["pw:laptop-mic".into()], &mixed));

        assert_eq!(
            wireless_tx_track_index(&["usb-2".into(), "usb-1".into()], &mixed, "usb-1", "TX1"),
            Some(1)
        );
        assert_eq!(
            wireless_tx_track_index(&["usb-2".into(), "usb-1".into()], &mixed, "usb-1", "TX2"),
            Some(2)
        );
        assert_eq!(
            wireless_tx_track_index(&["usb-2".into(), "usb-1".into()], &mixed, "usb-2", "TX1"),
            None
        );
    }

    #[test]
    fn auto_pause_notes_match_transport_wording() {
        let n = auto_pause_note(
            &AutoPauseEvent::TransmitterDropout { tx: "TX1".into() },
            48_000 * 65,
            48_000,
        );
        assert_eq!(n.reason, "transmitter_dropout");
        assert_eq!(n.message, "TX1 dropped out at 00:01:05. Press P to resume.");

        let n = auto_pause_note(&AutoPauseEvent::ScriptEnd, 48_000 * 10, 48_000);
        assert_eq!(n.reason, "script_end");
        assert_eq!(
            n.message,
            "The script ended at 00:00:10. Press P to resume."
        );

        let n = auto_pause_note(&AutoPauseEvent::BeforeSleep, 48_000 * 2, 48_000);
        assert_eq!(n.reason, "before_sleep");
        assert_eq!(
            n.message,
            "The computer is going to sleep. Paused at 00:00:02. Press P to resume."
        );
    }

    // ----- Private D-Bus + Fake logind + Service tests -------------------------------------------

    use crate::audio::EngineConfig;
    use crate::service::Service;
    use crate::studio::StudioConfig;
    use nv_core::{DeviceModel, ParamSpec, Value};
    use nv_drivers::{Device, Driver, DriverError};
    use nv_guard::Sentinel;
    use nv_ipc::{
        AutoPauseConfig, Event, PauseOrigin, Request, Response, ResumeMode, StudioCaller,
        StudioMarkerKind, StudioTransportState,
    };
    use nv_record::{CivilTime, Journal, ManualClock, PauseBy};
    use std::collections::HashMap;
    use std::fs;
    use std::io::BufReader;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    #[derive(Clone, Debug)]
    struct InhibitRecord {
        what: String,
        who: String,
        why: String,
        mode: String,
        /// Read end of pipe; becomes EOF as soon as client closes the returned inhibitor FD.
        peer_read: Arc<Mutex<Option<std::io::PipeReader>>>,
    }

    impl InhibitRecord {
        fn is_held(&self) -> bool {
            let mut guard = self.peer_read.lock().unwrap();
            let Some(reader) = guard.as_mut() else {
                return false;
            };
            // Non-blocking peek via poll to see if the write end is still open (no POLLHUP).
            let mut pfd = [rustix::event::PollFd::new(
                &*reader,
                rustix::event::PollFlags::IN,
            )];
            match rustix::event::poll(&mut pfd, Some(&rustix::time::Timespec::default())) {
                Ok(_) => !pfd[0].revents().contains(rustix::event::PollFlags::HUP),
                Err(_) => false,
            }
        }
    }

    struct FakeLogind {
        inhibits: Arc<Mutex<Vec<InhibitRecord>>>,
    }

    #[zbus::interface(name = "org.freedesktop.login1.Manager")]
    impl FakeLogind {
        fn inhibit(
            &mut self,
            what: String,
            who: String,
            why: String,
            mode: String,
        ) -> zbus::fdo::Result<zbus::zvariant::OwnedFd> {
            let (reader, writer) = std::io::pipe()
                .map_err(|e| zbus::fdo::Error::Failed(format!("pipe failed: {e}")))?;
            self.inhibits.lock().unwrap().push(InhibitRecord {
                what,
                who,
                why,
                mode,
                peer_read: Arc::new(Mutex::new(Some(reader))),
            });
            Ok(zbus::zvariant::OwnedFd::from(OwnedFd::from(writer)))
        }

        #[zbus(signal)]
        async fn prepare_for_sleep(
            emitter: &zbus::object_server::SignalEmitter<'_>,
            start: bool,
        ) -> zbus::Result<()>;
    }

    struct PrivateBus {
        child: Child,
        address: String,
    }

    impl PrivateBus {
        fn start(dir: &Path) -> Option<Self> {
            let address = format!("unix:path={}", dir.join("dbus.sock").display());
            let child = Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--nopidfile", "--address"])
                .arg(&address)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .ok()?;
            let mut bus = Self { child, address };
            let deadline = Instant::now() + Duration::from_secs(10);
            while !dir.join("dbus.sock").exists() {
                assert!(
                    Instant::now() < deadline,
                    "private dbus-daemon did not start"
                );
                if bus.child.try_wait().unwrap().is_some() {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Some(bus)
        }
    }

    impl Drop for PrivateBus {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn count_threads_named(name: &str) -> usize {
        fs::read_dir("/proc/self/task")
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| fs::read_to_string(e.path().join("comm")).is_ok_and(|c| c.trim() == name))
            .count()
    }

    fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if pred() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        pred()
    }

    fn make_service(rec_dir: &Path, logind: LogindTarget) -> Arc<Service> {
        let guard = norse_rustguard::GuardBuilder::new("nv-daemon-autopause-test").start_detached();
        let cfg = StudioConfig {
            recordings_dir: Some(rec_dir.to_path_buf()),
            voice_presets_dir: None,
            export_dirs_path: None,
            logind,
        };
        let svc = Service::with_studio(
            Sentinel::new(guard),
            None,
            None,
            EngineConfig::default(),
            cfg,
        );
        let clock = Arc::new(ManualClock::new(CivilTime {
            year: 2026,
            month: 12,
            day: 13,
            hour: 12,
            minute: 0,
            second: 0,
        }));
        svc.set_studio_clock(clock);
        svc
    }

    fn subscribe_events(svc: &Service) -> BufReader<UnixStream> {
        let (ours, theirs) = UnixStream::pair().unwrap();
        theirs
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        svc.subscribe(&ours).unwrap();
        let mut r = BufReader::new(theirs);
        assert_eq!(
            nv_ipc::recv::<Response>(&mut r).unwrap().unwrap(),
            Response::Subscribed
        );
        r
    }

    fn drain_events(r: &mut BufReader<UnixStream>) -> Vec<Event> {
        let _ = r
            .get_ref()
            .set_read_timeout(Some(Duration::from_millis(100)));
        let mut out = Vec::new();
        while let Ok(Some(ev)) = nv_ipc::recv::<Event>(r) {
            out.push(ev);
        }
        out
    }

    #[test]
    fn logind_inhibitor_lifecycle_and_prepare_for_sleep_on_private_bus() {
        let tmp = tempfile::tempdir().unwrap();
        let Some(bus) = PrivateBus::start(tmp.path()) else {
            assert!(
                std::env::var_os("NV_IT_REQUIRE").is_none(),
                "dbus-daemon is required when NV_IT_REQUIRE=1"
            );
            eprintln!("SKIPPED: dbus-daemon not installed");
            return;
        };

        let inhibits: Arc<Mutex<Vec<InhibitRecord>>> = Arc::default();
        let conn = zbus::blocking::connection::Builder::address(bus.address.as_str())
            .unwrap()
            .name("org.freedesktop.login1")
            .unwrap()
            .serve_at(
                "/org/freedesktop/login1",
                FakeLogind {
                    inhibits: Arc::clone(&inhibits),
                },
            )
            .unwrap()
            .build()
            .unwrap();

        let rec_dir = tmp.path().join("recordings");
        fs::create_dir_all(&rec_dir).unwrap();
        let svc = make_service(&rec_dir, LogindTarget::Address(bus.address.clone()));
        let dev_id = svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        let mut events = subscribe_events(&svc);

        // Idle: zero inhibitors, zero watcher threads.
        assert!(inhibits.lock().unwrap().is_empty());
        assert_eq!(count_threads_named("nv-sleep"), 0);

        // Start recording -> acquires sleep inhibitor FD.
        let Response::StudioTransport { status } = svc.handle(Request::StudioStart {
            name: Some("Sleep Test".into()),
            sources: vec![dev_id.clone()],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("expected StudioTransport");
        };
        assert_eq!(status.state, StudioTransportState::Recording);
        let take_dir = status.take_dir.clone().unwrap();
        assert_eq!(inhibits.lock().unwrap().len(), 1);
        {
            let lock = inhibits.lock().unwrap();
            let rec = &lock[0];
            assert_eq!(rec.what, "sleep");
            assert_eq!(rec.who, "Voice");
            assert!(!rec.why.is_empty());
            assert_eq!(rec.mode, "delay");
            assert!(rec.is_held(), "inhibitor FD must be held while Recording");
        }
        assert_eq!(count_threads_named("nv-sleep"), 1);

        // Write 1 second of audio.
        let samples = vec![0.2f32; 48_000];
        svc.studio_write_frames(0, &samples).unwrap();
        svc.studio_write_frames(1, &vec![0.2f32; 96_000]).unwrap();

        // Pause -> releases inhibitor FD and exits watcher thread immediately.
        let Response::StudioTransport { status: paused } = svc.handle(Request::StudioPause {
            by: StudioCaller::User,
            reason: None,
        }) else {
            panic!("expected pause");
        };
        assert_eq!(paused.state, StudioTransportState::Paused);
        assert!(
            wait_until(Duration::from_secs(2), || {
                !inhibits.lock().unwrap()[0].is_held() && count_threads_named("nv-sleep") == 0
            }),
            "inhibitor FD and nv-sleep thread must be released on Pause"
        );

        // Resume -> acquires a fresh sleep inhibitor FD.
        let Response::StudioTransport { status: resumed } = svc.handle(Request::StudioResume {
            mode: ResumeMode::Here,
            pick_up_from: None,
            preroll_secs: 0.0,
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("expected resume");
        };
        assert_eq!(resumed.state, StudioTransportState::Recording);
        assert_eq!(inhibits.lock().unwrap().len(), 2);
        assert!(inhibits.lock().unwrap()[1].is_held());
        assert_eq!(count_threads_named("nv-sleep"), 1);
        let _ = drain_events(&mut events);

        // Emit PrepareForSleep(true) on the fake logind bus.
        let iface_ref = conn
            .object_server()
            .interface::<_, FakeLogind>("/org/freedesktop/login1")
            .unwrap();
        zbus::block_on(FakeLogind::prepare_for_sleep(
            iface_ref.signal_emitter(),
            true,
        ))
        .unwrap();

        // Studio must auto-pause with PauseOrigin::Auto + before_sleep, sync take.toml, emit event,
        // and drop the inhibitor FD so suspend proceeds.
        assert!(
            wait_until(Duration::from_secs(3), || {
                let Response::StudioStatus { status } = svc.handle(Request::StudioStatus) else {
                    return false;
                };
                status.state == StudioTransportState::Paused
                    && status.paused_by == Some(PauseOrigin::Auto)
                    && status
                        .auto_pause
                        .as_ref()
                        .is_some_and(|n| n.reason == "before_sleep")
            }),
            "recording did not auto-pause on PrepareForSleep(true)"
        );
        assert!(
            wait_until(Duration::from_secs(2), || !inhibits.lock().unwrap()[1]
                .is_held()),
            "inhibitor FD must be dropped after PrepareForSleep(true)"
        );
        assert!(
            wait_until(Duration::from_secs(2), || count_threads_named("nv-sleep")
                == 0),
            "nv-sleep thread must exit after PrepareForSleep(true)"
        );

        let j = Journal::read(&take_dir).unwrap();
        assert_eq!(j.pauses.last().unwrap().by, PauseBy::Auto);
        assert_eq!(j.pauses.last().unwrap().reason, "before_sleep");
        assert!(j.tracks[0].frames_synced >= 48_000);

        let evs = drain_events(&mut events);
        assert!(
            evs.iter().any(|e| matches!(
                e,
                Event::StudioTransportChanged { status }
                    if status.state == StudioTransportState::Paused
                        && status.paused_by == Some(PauseOrigin::Auto)
                        && status.auto_pause.as_ref().is_some_and(|n| n.reason == "before_sleep")
            )),
            "expected StudioTransportChanged auto-pause event, got {evs:?}"
        );

        // PrepareForSleep(false) after wake must NEVER auto-resume.
        zbus::block_on(FakeLogind::prepare_for_sleep(
            iface_ref.signal_emitter(),
            false,
        ))
        .unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let Response::StudioStatus { status: after_wake } = svc.handle(Request::StudioStatus)
        else {
            panic!("expected status");
        };
        assert_eq!(after_wake.state, StudioTransportState::Paused);

        // Stop recording cleanly.
        let Response::StudioTransport { status: stopped } = svc.handle(Request::StudioStop {
            by: StudioCaller::User,
        }) else {
            panic!("expected stop");
        };
        assert_eq!(stopped.state, StudioTransportState::Stopped);
        assert_eq!(count_threads_named("nv-sleep"), 0);
        drop(conn);
    }

    struct ConfigurableWireless {
        tx1: Arc<Mutex<bool>>,
        tx2: Arc<Mutex<bool>>,
    }

    impl Driver for ConfigurableWireless {
        fn model(&self) -> &'static DeviceModel {
            &nv_drivers::models::WIRELESS_MICRO
        }
        fn firmware(&self) -> Option<String> {
            Some("2.3.1".into())
        }
        fn is_simulated(&self) -> bool {
            true
        }
        fn read(&mut self, p: &ParamSpec) -> Result<Value, DriverError> {
            match p.id {
                "tx1.noise" if !*self.tx1.lock().unwrap() => {
                    Err(DriverError("TX1 not connected".into()))
                }
                "tx2.noise" if !*self.tx2.lock().unwrap() => {
                    Err(DriverError("TX2 not connected".into()))
                }
                _ => Ok(p.default),
            }
        }
        fn write(&mut self, _: &ParamSpec, _: Value) -> Result<(), DriverError> {
            Ok(())
        }
        fn watched(&self) -> &'static [&'static str] {
            &["tx1.noise", "tx2.noise"]
        }
    }

    #[test]
    fn single_wireless_tx_dropout_auto_pauses_while_dual_tx_only_emits_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let rec_dir = tmp.path().join("recordings");
        fs::create_dir_all(&rec_dir).unwrap();
        let svc = make_service(&rec_dir, LogindTarget::Disabled);

        let tx1 = Arc::new(Mutex::new(true));
        let tx2 = Arc::new(Mutex::new(false));
        let dev_id = svc.add_device(Device::new(Box::new(ConfigurableWireless {
            tx1: Arc::clone(&tx1),
            tx2: Arc::clone(&tx2),
        })));
        let mut events = subscribe_events(&svc);
        let mut last = HashMap::new();
        svc.watch_once(&mut last); // baseline: TX1 connected, TX2 absent
        let _ = drain_events(&mut events);

        // 1. Single wireless TX active -> tx_dropout defaults to true.
        let Response::StudioTransport { status } = svc.handle(Request::StudioStart {
            name: Some("Single TX".into()),
            sources: vec![dev_id.clone()],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("expected start");
        };
        assert!(status.auto_pause_config.tx_dropout);
        let _ = drain_events(&mut events);

        // TX1 drops out -> emits TxDropped marker AND auto-pauses cleanly.
        *tx1.lock().unwrap() = false;
        svc.watch_once(&mut last);

        let evs = drain_events(&mut events);
        assert!(
            evs.iter().any(|e| matches!(
                e,
                Event::StudioMarkerAdded { marker, .. }
                    if marker.kind == StudioMarkerKind::TxDropped && marker.label == "TX1 dropped"
            )),
            "expected TxDropped marker event, got {evs:?}"
        );
        assert!(
            evs.iter().any(|e| matches!(
                e,
                Event::StudioTransportChanged { status }
                    if status.state == StudioTransportState::Paused
                        && status.paused_by == Some(PauseOrigin::Auto)
                        && status.auto_pause.as_ref().is_some_and(|n| n.reason == "transmitter_dropout")
            )),
            "expected auto-pause StudioTransportChanged, got {evs:?}"
        );

        let _ = svc.handle(Request::StudioStop {
            by: StudioCaller::User,
        });

        // 2. Dual wireless TX active -> tx_dropout defaults to false; dropout only emits marker.
        *tx1.lock().unwrap() = true;
        *tx2.lock().unwrap() = true;
        svc.watch_once(&mut last);
        let _ = drain_events(&mut events);

        let Response::StudioTransport { status } = svc.handle(Request::StudioStart {
            name: Some("Dual TX".into()),
            sources: vec![dev_id],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("expected start");
        };
        assert!(!status.auto_pause_config.tx_dropout);
        let _ = drain_events(&mut events);

        *tx1.lock().unwrap() = false;
        svc.watch_once(&mut last);
        let evs = drain_events(&mut events);
        assert!(
            evs.iter().any(|e| matches!(
                e,
                Event::StudioMarkerAdded { marker, .. }
                    if marker.kind == StudioMarkerKind::TxDropped && marker.label == "TX1 dropped"
            )),
            "expected TxDropped marker event in dual TX mode, got {evs:?}"
        );
        let Response::StudioStatus { status: still_rec } = svc.handle(Request::StudioStatus) else {
            panic!("expected status");
        };
        assert_eq!(still_rec.state, StudioTransportState::Recording);

        let _ = svc.handle(Request::StudioStop {
            by: StudioCaller::User,
        });
    }

    #[test]
    fn script_end_auto_pauses_only_when_enabled() {
        let tmp = tempfile::tempdir().unwrap();
        let rec_dir = tmp.path().join("recordings");
        fs::create_dir_all(&rec_dir).unwrap();
        let svc = make_service(&rec_dir, LogindTarget::Disabled);
        let dev_id = svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        let mut events = subscribe_events(&svc);

        svc.handle(Request::StudioStart {
            name: Some("Script End".into()),
            sources: vec![dev_id],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        });
        let _ = drain_events(&mut events);

        // Disabled by default: does not pause.
        assert_eq!(svc.studio_on_script_end().unwrap(), None);

        // Enable script_end: pauses cleanly with PauseOrigin::Auto.
        svc.handle(Request::StudioSetAutoPause {
            config: AutoPauseConfig {
                tx_dropout: false,
                silence_secs: None,
                script_end: true,
            },
        });
        let _ = drain_events(&mut events);

        let paused = svc
            .studio_on_script_end()
            .unwrap()
            .expect("must auto-pause");
        assert_eq!(paused.state, StudioTransportState::Paused);
        assert_eq!(paused.paused_by, Some(PauseOrigin::Auto));
        assert_eq!(
            paused.auto_pause.as_ref().map(|n| n.reason.as_str()),
            Some("script_end")
        );

        let evs = drain_events(&mut events);
        assert!(
            evs.iter().any(|e| matches!(
                e,
                Event::StudioTransportChanged { status }
                    if status.state == StudioTransportState::Paused
                        && status.paused_by == Some(PauseOrigin::Auto)
                        && status.auto_pause.as_ref().is_some_and(|n| n.reason == "script_end")
            )),
            "{evs:?}"
        );

        let _ = svc.handle(Request::StudioStop {
            by: StudioCaller::User,
        });
    }

    #[test]
    fn engine_backed_d16_tx_dropout_emits_marker_and_auto_pauses() {
        let engine_bin = std::env::current_exe().ok().and_then(|exe| {
            exe.ancestors().skip(1).find_map(|dir| {
                [
                    dir.join(nv_audio::ENGINE_BINARY),
                    dir.join("debug").join(nv_audio::ENGINE_BINARY),
                ]
                .into_iter()
                .find(|p| p.is_file())
            })
        });
        let Some(engine_bin) = engine_bin else {
            assert!(
                std::env::var_os("NV_IT_REQUIRE").is_none(),
                "norse-voice-engine binary missing"
            );
            eprintln!("SKIPPED: norse-voice-engine binary not found");
            return;
        };

        let tmp = tempfile::tempdir().unwrap();
        let rec_dir = tmp.path().join("recordings");
        fs::create_dir_all(&rec_dir).unwrap();
        let guard = norse_rustguard::GuardBuilder::new("nv-daemon-engine-tx-test").start_detached();
        let cfg = StudioConfig {
            recordings_dir: Some(rec_dir),
            voice_presets_dir: None,
            export_dirs_path: None,
            logind: LogindTarget::Disabled,
        };
        let svc = Service::with_studio(
            Sentinel::new(guard),
            None,
            None,
            EngineConfig {
                program: Some(engine_bin),
                fake: Some("signal=sine,level=-20,channels=2,layout=merged".into()),
            },
            cfg,
        );

        let tx1 = Arc::new(Mutex::new(true));
        let tx2 = Arc::new(Mutex::new(false));
        let dev_id = svc.add_device(Device::new(Box::new(ConfigurableWireless {
            tx1: Arc::clone(&tx1),
            tx2: Arc::clone(&tx2),
        })));
        let mut events = subscribe_events(&svc);
        let mut last = HashMap::new();
        svc.watch_once(&mut last);
        let _ = drain_events(&mut events);

        let Response::StudioTransport { status } = svc.handle(Request::StudioStart {
            name: Some("Engine TX Dropout".into()),
            sources: vec![dev_id],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("expected start");
        };
        assert!(status.auto_pause_config.tx_dropout);
        assert!(svc.engine_running());
        let take_dir = status.take_dir.clone().unwrap();
        let _ = drain_events(&mut events);

        std::thread::sleep(Duration::from_millis(200));
        *tx1.lock().unwrap() = false;
        svc.watch_once(&mut last);

        assert!(
            wait_until(Duration::from_secs(3), || {
                let Response::StudioStatus { status } = svc.handle(Request::StudioStatus) else {
                    return false;
                };
                status.state == StudioTransportState::Paused
                    && status.paused_by == Some(PauseOrigin::Auto)
                    && status
                        .auto_pause
                        .as_ref()
                        .is_some_and(|n| n.reason == "transmitter_dropout")
            }),
            "engine recording must auto-pause on single wireless TX dropout"
        );

        let evs = drain_events(&mut events);
        assert!(
            evs.iter().any(|e| matches!(
                e,
                Event::StudioMarkerAdded { marker, .. }
                    if marker.kind == StudioMarkerKind::TxDropped && marker.label == "TX1 dropped"
            )),
            "{evs:?}"
        );

        let Response::StudioTransport { status: stopped } = svc.handle(Request::StudioStop {
            by: StudioCaller::User,
        }) else {
            panic!("expected stop");
        };
        assert_eq!(stopped.state, StudioTransportState::Stopped);
        assert!(!svc.engine_running());

        let j = Journal::read(&take_dir).unwrap();
        assert_eq!(j.state, nv_record::TakeState::Complete);
        assert!(j.markers.iter().any(|m| m.label == "TX1 dropped"));
    }
}
