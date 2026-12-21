//! `norse-voiced`: the Norse Voice service (D3).
//!
//! The service owns the devices and the profiles. The app, the tray, `norse-voice-ctl` and the MCP
//! server are clients over a Unix socket in `$XDG_RUNTIME_DIR/norse-voice/daemon.sock` (folder 0700,
//! socket 0600), speaking the JSON-lines protocol of `nv-ipc`. A client says `hello` with its
//! protocol version first; a client with another version is answered with ours and disconnected.
//! Only one service runs per socket: a lock file next to it (`daemon.sock.lock`) is held for the life
//! of the process, and a socket left over from a crash is removed at start.
//!
//! # Devices
//!
//! * `--sim podmic-usb,wireless-micro` adds simulated devices (`nv-sim`) with ids `sim-<model>`.
//!   They go through the safety layer (`nv_drivers::Device`) and the sentinel (`nv_guard`), like a
//!   real device will.
//! * Real devices are found at start by reading sysfs (`nv_drivers::detect`), never by opening
//!   them, and afterwards when the kernel reports a USB add or remove (a netlink uevent socket the
//!   service blocks on: no polling). Without that socket (containers) the list stays as at start.
//!   They are listed with ids `usb-<port>`.
//! * A real device whose model has a driver (`nv_drivers::DRIVERS`) is bound to its HID control
//!   node (found through sysfs by its vendor usage page, never by interface number) when this user
//!   may open the node; then it is `controllable: true`. Binding opens and sends nothing, the audio
//!   interface is never touched, and no default profile is applied to it when it connects (the
//!   person applies a profile). A setting is read or written only when it is verified for the
//!   device's firmware (the Wireless Micro's on 2.3.1); the rest stay read-only in the clients.
//!   Writes to a real device are collected (the last value after 200 ms per parameter) and spaced
//!   at most five a second per device, whichever client sends them. The assistant (MCP) cannot
//!   write to a device while a recording runs. When the node is missing or not accessible (no
//!   udev rule), the device stays listed
//!   as `controllable: false` and requests about it say why. The kernel creates the hidraw node a
//!   moment after the USB device, so a hidraw add event binds a listed device (retried briefly
//!   while udev sets the permissions).
//! * Each driver is a RustGuard feature `driver.<model>` with a breaker: repeated I/O errors
//!   switch it off, and its devices fall back to "detected, not controllable" with the reason.
//!   Plugging the device in again (a USB add, not the HID interface coming back) resets the
//!   driver, at most once a minute per model; the breaker belongs to the model, not the port.
//! * With RustGuard off (`RUSTGUARD=off`) nothing would switch a failing driver off, so real
//!   devices are only listed, with that reason.
//! * A USB add on a port that is already listed, with another vendor, product or firmware (a lost
//!   remove, or the device restarting in bootloader mode), replaces the entry; a device in
//!   bootloader mode is never controllable. If the kernel's event buffer overflows, sysfs is read
//!   again and the list reconciled; the listener never stops on an error.
//! * A setting the device already has (within half a step) is not written again; the request
//!   still succeeds with the device's value.
//! * A device that forgets its settings when unplugged (the NT-USB+, D17.50) gets the person's
//!   settings back when it is bound, when the service starts and after the computer wakes up
//!   (logind's `PrepareForSleep`, listened to only once such a device is bound): the service
//!   keeps them in `$XDG_CONFIG_HOME/norse-voice/device-settings/`, reads the device first and
//!   writes only what differs. With nothing kept it writes nothing. When the device was changed
//!   elsewhere, it writes nothing and the person chooses (`resolve-settings`).
//! * The PodMic USB's mute (changed with its wheel, never written) is read once a second while one
//!   is bound (D17.50), like the Wireless Micro's transmitters (D16).
//! * `--no-hardware` never binds a real device (the behaviour before drivers existed). A fake
//!   `--usb-root` without `--hidraw-root` implies it.
//!
//! # Settings file
//!
//! `$XDG_CONFIG_HOME/norse-voice/config.toml` (else `~/.config/norse-voice/config.toml`). Optional;
//! read each time a device appears, so an edit applies to the next device without a restart.
//!
//! ```toml
//! # The profile applied when a device of this model appears (model key = profile name).
//! [default-profile]
//! "podmic-usb" = "Podcast voice"
//! "wireless-micro" = "Interview"
//!
//! # Unfinished parts, hidden everywhere unless switched on here (D17.58). Read when the service
//! # starts, so restart it after a change. The service tells its clients (`nv_ipc::Experimental`).
//! [experimental]
//! voice_fx = true
//! ```
//!
//! Unknown keys are ignored. A file that does not parse is logged and treated as empty. Profiles
//! themselves are TOML files in `$XDG_CONFIG_HOME/norse-voice/profiles/` (`nv-profile`, D9).
//! `set-default-profile` changes only its key in this file (comments and other keys stay; the
//! file is replaced atomically), and never touches a file it cannot parse. `delete-profile`
//! removes the profile's file and a default entry that names it.
//!
//! # Limits
//!
//! At most `server::MAX_CLIENTS` connections and `service::MAX_SUBSCRIBERS` event streams; request
//! lines of at most `nv_ipc::MAX_REQUEST_LINE` bytes (a longer one closes that connection). Events
//! are written without waiting: a subscriber that stops reading is dropped, never waited for. The
//! socket folder must be a real folder owned by this user and not writable by others.
//!
//! # Events
//!
//! A `subscribe` connection gets one `nv_ipc::Event` per line when something changes: a device is
//! added or removed, a setting changes (from any client or a profile), the sentinel switches a
//! capability on or off, or a profile is saved. Nothing is sent, and nothing runs, while nothing
//! changes: no timers, no polling.
//!
//! # Audio (D17)
//!
//! A `meters` request starts the audio engine `norse-voice-engine` (crate `nv-audio`) as a child
//! process, and the engine stops when the last meter stream closes: no engine process and no
//! engine thread exist while nothing is metered. The engine is found next to `norse-voiced`, then
//! in `/usr/libexec/norse-voice` and `/usr/lib/norse-voice` (`--engine <path>` overrides).
//! `--audio-fake <recipe>` makes it use synthetic signals instead of PipeWire (tests and demos;
//! then simulated devices have meters too). Crashes are counted by the RustGuard feature
//! `audio.engine`; see the `audio` module.
//!
//! # Safety
//!
//! Every read and write goes through `nv_drivers::Device`. A profile is applied one setting at a time;
//! a setting the device or the sentinel refuses is skipped and reported in plain English. Norse
//! RustGuard guards the process (`--rustguard-*` options); a panic while answering one client is
//! caught, logged, and answered with an error, and the service keeps running.

pub mod args;
pub mod audio;
pub mod autopause;
pub mod config;
mod early_speech;
pub mod hotplug;
pub(crate) mod peak_store;
pub mod processing;
pub mod server;
pub mod service;
pub mod soundboard;
pub mod studio;

use args::Options;
use norse_rustguard::Guard;
use nv_guard::Sentinel;
use service::Service;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Runs the service until SIGTERM or SIGINT. Returns the exit code.
pub fn run(sentinel: Sentinel, opts: Options) -> i32 {
    let guard: Guard = sentinel.guard().clone();
    let default_socket = nv_ipc::socket_path();
    let (socket, own_dir) = match (&opts.socket, &default_socket) {
        (Some(p), _) => (p.clone(), false),
        (None, Some(p)) => (p.clone(), true),
        (None, None) => {
            eprintln!(
                "norse-voiced: XDG_RUNTIME_DIR is not set, so there is no place for the socket. \
                 Start the service from your desktop session, or give --socket <path>."
            );
            return 1;
        }
    };
    let listener = match server::Listener::bind(&socket, own_dir) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("norse-voiced: {e}");
            guard.warn("socket.bind", e);
            return 1;
        }
    };

    let stop = Arc::new(AtomicBool::new(false));
    let mut signals = match signal_hook::iterator::Signals::new([
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGINT,
    ]) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("norse-voiced: could not listen for SIGTERM and SIGINT: {e}");
            return 1;
        }
    };
    {
        let stop = Arc::clone(&stop);
        let path = listener.path().to_owned();
        let spawned = std::thread::Builder::new()
            .name("nv-signals".into())
            .spawn(move || {
                if signals.forever().next().is_some() {
                    stop.store(true, Ordering::SeqCst);
                    // Wake the blocking accept so the main thread sees the flag. If the socket
                    // file is gone (its folder was removed under us), nothing can wake the
                    // accept, so leave right here: profiles are written atomically, nothing is
                    // half-done, and the kernel drops the instance lock with the process.
                    if UnixStream::connect(&path).is_err() {
                        eprintln!(
                            "norse-voiced: stopped by a signal; the socket {} was already gone",
                            path.display()
                        );
                        std::process::exit(0);
                    }
                }
            });
        if let Err(e) = spawned {
            eprintln!("norse-voiced: could not start the signal thread: {e}");
            return 1;
        }
    }

    let store = nv_profile::default_dir().map(nv_profile::Store::new);
    let engine = audio::EngineConfig {
        program: opts.engine.clone(),
        fake: opts.audio_fake.clone(),
    };
    let service = Service::with_studio(
        sentinel,
        store,
        config::default_path(),
        engine,
        studio::StudioConfig::from_env(),
    );
    service.configure_soundboard(soundboard::SoundboardConfig::from_env());
    match opts.hardware() {
        Some(roots) => {
            service.enable_hardware(roots);
            // A device that forgets its settings gets them back after a wake-up (D17.50).
            service.listen_for_resume(autopause::LogindTarget::from_env());
        }
        None => guard.note(
            "hardware.off",
            "Real devices are only listed, never opened (--no-hardware or a fake --usb-root)",
        ),
    }
    for model in &opts.sim {
        service.add_simulated(model);
    }
    service.set_usb_root(opts.usb_root.clone());
    // Listen before scanning, so a device plugged in between is not missed (a repeat is ignored).
    hotplug::start(&service, opts.usb_root.clone());
    let seen = match &opts.usb_root {
        Some(root) => nv_drivers::detect::scan_in(root),
        None => nv_drivers::detect::scan(),
    };
    for s in seen {
        service.add_seen(s);
    }
    // "Make the mix available to other programs" comes back on when it was on (D17.54).
    service.restore_voice_mix();

    guard.note(
        "service.started",
        format!("Listening on {}", listener.path().display()),
    );
    eprintln!("norse-voiced: listening on {}", listener.path().display());
    listener.serve(&service, &stop);

    service.stop_processing();
    service.stop_soundboard();
    service.stop_studio();
    service.stop_audio();
    service.remove_all();
    drop(listener); // removes the socket and the lock file
    guard.note("service.stopped", "Stopped by a signal");
    eprintln!("norse-voiced: stopped");
    0
}
