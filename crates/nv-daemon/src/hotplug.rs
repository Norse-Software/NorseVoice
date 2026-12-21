//! Hotplug without polling: the service blocks on a kernel uevent socket (netlink,
//! `NETLINK_KOBJECT_UEVENT`, group 1) and wakes only when the kernel reports a USB device being
//! added or removed, or a hidraw node appearing or going below one. Nothing is read from or sent to
//! a device; on an event the sysfs entry is read again with `nv_drivers::detect`, and a hidraw
//! event lets the service bind (or unbind) the driver of a device it already lists (CONTRIBUTING.md,
//! section 3). Hidraw events of other devices change nothing: only ports in the list are looked at.
//!
//! The pieces are separate so they can be tested without a kernel: [`parse`] turns one datagram
//! into an [`Uevent`], and [`Service::usb_event`] updates the device list for it.

use crate::service::Service;
use norse_rustguard::Guard;
use rustix::net::RecvFlags;
use rustix::net::netlink::{KOBJECT_UEVENT, SocketAddrNetlink};
use rustix::net::{
    AddressFamily, SocketAddrAny, SocketFlags, SocketType, bind, recvfrom, socket_with,
};
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Duration;

/// Multicast group 1 carries the kernel's own events (group 2 is udev's re-broadcast).
const KERNEL_GROUP: u32 = 1;

/// The largest uevent we read; the kernel keeps them well below this.
const BUFFER: usize = 8192;

/// What happened to a device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// A device appeared.
    Add,
    /// A device went away.
    Remove,
}

/// What kind of device the event is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Subsystem {
    /// A whole USB device.
    Usb,
    /// A hidraw node of a USB device (it appears a moment after the device itself).
    Hidraw,
}

/// A USB device or hidraw event from the kernel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Uevent {
    /// Add or remove.
    pub action: Action,
    /// A whole USB device or one of its hidraw nodes.
    pub subsystem: Subsystem,
    /// The sysfs name of the USB device (bus and port path, for example `3-2`): the last part of
    /// `DEVPATH` for a USB device, the USB device above it for a hidraw node.
    pub port: String,
    /// Vendor id from `PRODUCT=vendor/product/bcd`, when present (never for hidraw).
    pub vendor: Option<u16>,
}

/// Parses one kernel uevent datagram (`add@/devices/...\0ACTION=add\0KEY=value\0...`). Returns
/// `None` for everything but the add or remove of a whole USB device or of a hidraw node below
/// one (not interfaces, not other subsystems, not udev's own messages).
pub fn parse(data: &[u8]) -> Option<Uevent> {
    let mut parts = data.split(|b| *b == 0);
    let header = std::str::from_utf8(parts.next()?).ok()?;
    // The kernel's header is "action@devpath"; udev's starts with "libudev" and has no '@'.
    if !header.contains('@') {
        return None;
    }
    let (mut action, mut devpath, mut subsystem, mut devtype, mut product) =
        (None, None, None, None, None);
    for kv in parts {
        let Ok(kv) = std::str::from_utf8(kv) else {
            continue;
        };
        match kv.split_once('=') {
            Some(("ACTION", v)) => action = Some(v),
            Some(("DEVPATH", v)) => devpath = Some(v),
            Some(("SUBSYSTEM", v)) => subsystem = Some(v),
            Some(("DEVTYPE", v)) => devtype = Some(v),
            Some(("PRODUCT", v)) => product = Some(v),
            _ => {}
        }
    }
    let kind = match (subsystem?, devtype) {
        ("usb", Some("usb_device")) => Subsystem::Usb,
        ("hidraw", _) => Subsystem::Hidraw,
        _ => return None,
    };
    let action = match action? {
        "add" => Action::Add,
        "remove" => Action::Remove,
        _ => return None,
    };
    let port = match kind {
        Subsystem::Usb => devpath?.rsplit('/').next().filter(|p| !p.is_empty())?,
        Subsystem::Hidraw => usb_port_above(devpath?)?,
    };
    // The name is later joined to the sysfs folder: refuse anything that is not a plain name.
    if port.starts_with('.') || port.contains(['/', '\\']) {
        return None;
    }
    let vendor = product
        .and_then(|p| p.split('/').next())
        .and_then(|v| u16::from_str_radix(v, 16).ok());
    Some(Uevent {
        action,
        subsystem: kind,
        port: port.to_owned(),
        vendor,
    })
}

/// The USB device a hidraw node's `DEVPATH` sits below: the interface folder is named
/// `<port>:<configuration>.<interface>` (`3-2:1.3`), and the port is the part before the colon.
fn usb_port_above(devpath: &str) -> Option<&str> {
    devpath.split('/').find_map(|part| {
        let (port, rest) = part.split_once(':')?;
        let (config, iface) = rest.split_once('.')?;
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        let port_ok = port.contains('-')
            && port
                .split(['-', '.'])
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
        (port_ok && digits(config) && digits(iface)).then_some(port)
    })
}

/// Asks the kernel for a larger receive buffer, so a burst of events (resume, a hub with many
/// devices) overflows less often. The kernel caps it at `net.core.rmem_max`; a refusal is fine.
const RECEIVE_BUFFER: usize = 1 << 20;

/// The first pause after a hard receive error; it doubles with each error in a row.
const FIRST_PAUSE: Duration = Duration::from_secs(1);

/// The longest pause between tries while the socket keeps failing.
const LONGEST_PAUSE: Duration = Duration::from_secs(300);

/// Opens the uevent socket.
fn open() -> io::Result<OwnedFd> {
    let fd = socket_with(
        AddressFamily::NETLINK,
        SocketType::DGRAM,
        SocketFlags::CLOEXEC,
        Some(KOBJECT_UEVENT),
    )?;
    let _ = rustix::net::sockopt::set_socket_recv_buffer_size(&fd, RECEIVE_BUFFER);
    bind(&fd, &SocketAddrNetlink::new(0, KERNEL_GROUP))?;
    Ok(fd)
}

/// What one receive gave.
#[derive(Debug)]
enum Received {
    /// A datagram of this many bytes from the kernel.
    Kernel(usize),
    /// A datagram from someone else (ignored).
    Other,
    /// No more datagrams will come (only a test source ends).
    #[cfg_attr(not(test), allow(dead_code))]
    Closed,
}

/// Where uevents come from: the kernel socket, or a script in the tests.
trait Source {
    /// Blocks until the next datagram (or error) arrives.
    fn recv(&mut self, buf: &mut [u8]) -> rustix::io::Result<Received>;
    /// Opens the socket again after a hard error.
    fn reopen(&mut self) -> io::Result<()>;
    /// Waits before trying again. Only ever called after an error, never while idle.
    fn pause(&mut self, wait: Duration);
}

/// The kernel's uevent socket.
struct KernelSocket {
    fd: OwnedFd,
}

impl Source for KernelSocket {
    fn recv(&mut self, buf: &mut [u8]) -> rustix::io::Result<Received> {
        let (n, _, from) = recvfrom(&self.fd, buf, RecvFlags::empty())?;
        // Only the kernel (port id 0) may tell us about devices.
        Ok(if from_kernel(from.as_ref()) {
            Received::Kernel(n)
        } else {
            Received::Other
        })
    }

    fn reopen(&mut self) -> io::Result<()> {
        self.fd = open()?;
        Ok(())
    }

    fn pause(&mut self, wait: Duration) {
        std::thread::sleep(wait);
    }
}

/// The pause after the `n`th hard error in a row (1 s, 2 s, 4 s, ... at most [`LONGEST_PAUSE`]).
fn backoff(errors_in_a_row: u32) -> Duration {
    let doublings = errors_in_a_row.saturating_sub(1).min(16);
    (FIRST_PAUSE * 2u32.pow(doublings)).min(LONGEST_PAUSE)
}

/// The listener loop. It blocks in `recv` and only wakes for a datagram or an error:
///
/// * `ENOBUFS`: the kernel dropped events because the buffer overflowed (a burst at resume, a hub).
///   Adds and removes may be lost, so the device list is read again from sysfs and reconciled
///   ([`Service::rescan`]), and listening goes on.
/// * `EINTR`: tried again.
/// * Any other error: a pause that doubles with each error in a row (no busy loop), then the
///   socket is opened again and the list reconciled. A datagram ends the run of errors.
///
/// Returns when the service is gone or the source is closed.
fn listen(
    source: &mut impl Source,
    service: &Weak<Service>,
    usb_root: Option<&Path>,
    guard: &Guard,
) {
    let mut buf = [0u8; BUFFER];
    let mut errors = 0u32;
    loop {
        match source.recv(&mut buf[..]) {
            Ok(Received::Kernel(n)) => {
                errors = 0;
                let Some(event) = parse(&buf[..n.min(BUFFER)]) else {
                    continue;
                };
                let Some(service) = service.upgrade() else {
                    return;
                };
                service.usb_event(&event, usb_root);
            }
            Ok(Received::Other) => errors = 0,
            Ok(Received::Closed) => return,
            Err(rustix::io::Errno::INTR) => {}
            Err(rustix::io::Errno::NOBUFS) => {
                guard.warn(
                    "hotplug.overflow",
                    "Too many USB events at once, some were lost; reading the device list again",
                );
                let Some(service) = service.upgrade() else {
                    return;
                };
                service.rescan(usb_root);
            }
            Err(e) => {
                errors = errors.saturating_add(1);
                let wait = backoff(errors);
                guard.warn(
                    "hotplug.error",
                    format!(
                        "The USB hotplug listener failed ({e}); trying again in {} s",
                        wait.as_secs()
                    ),
                );
                source.pause(wait);
                if let Err(e) = source.reopen() {
                    guard.warn(
                        "hotplug.error",
                        format!("Could not open the USB hotplug socket again: {e}"),
                    );
                }
                // Events may have been lost while the socket failed.
                let Some(service) = service.upgrade() else {
                    return;
                };
                service.rescan(usb_root);
            }
        }
    }
}

/// Starts the watcher thread, which blocks on the socket (no wakeups while nothing is plugged or
/// unplugged). If the socket cannot be opened (a container, a restricted sandbox) this is logged
/// once and the service runs without hotplug; the devices found at start stay listed. Errors
/// later on never end the thread (see [`listen`]).
/// `usb_root` is the sysfs folder to re-read (`None` for the real one).
pub fn start(service: &Arc<Service>, usb_root: Option<PathBuf>) {
    let guard: Guard = service.guard().clone();
    let fd = match open() {
        Ok(fd) => fd,
        Err(e) => {
            guard.warn(
                "hotplug.unavailable",
                format!(
                    "Could not listen for USB hotplug events ({e}); devices connected from now on \
                     will not show up until the service restarts"
                ),
            );
            return;
        }
    };
    let service = Arc::downgrade(service);
    let thread_guard = guard.clone();
    let spawned = std::thread::Builder::new()
        .name("nv-hotplug".into())
        .spawn(move || {
            let mut socket = KernelSocket { fd };
            listen(&mut socket, &service, usb_root.as_deref(), &thread_guard);
        });
    if let Err(e) = spawned {
        service_warn(&guard, &e);
    }
}

fn service_warn(guard: &Guard, e: &io::Error) {
    guard.warn(
        "hotplug.unavailable",
        format!("Could not start the USB hotplug listener: {e}"),
    );
}

fn from_kernel(from: Option<&SocketAddrAny>) -> bool {
    from.and_then(|a| SocketAddrNetlink::try_from(a.clone()).ok())
        .is_some_and(|a| a.pid() == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(parts: &[&str]) -> Vec<u8> {
        let mut v = Vec::new();
        for p in parts {
            v.extend_from_slice(p.as_bytes());
            v.push(0);
        }
        v
    }

    const ADD: &[&str] = &[
        "add@/devices/pci0000:00/0000:00:14.0/usb3/3-2",
        "ACTION=add",
        "DEVPATH=/devices/pci0000:00/0000:00:14.0/usb3/3-2",
        "SUBSYSTEM=usb",
        "DEVTYPE=usb_device",
        "PRODUCT=19f7/4a/119",
        "SEQNUM=4242",
    ];

    #[test]
    fn parses_the_add_of_a_usb_device() {
        let e = parse(&payload(ADD)).unwrap();
        assert_eq!(e.action, Action::Add);
        assert_eq!(e.port, "3-2");
        assert_eq!(e.vendor, Some(0x19f7));
    }

    #[test]
    fn parses_a_remove() {
        let e = parse(&payload(&[
            "remove@/devices/pci0000:00/usb3/3-2",
            "ACTION=remove",
            "DEVPATH=/devices/pci0000:00/usb3/3-2",
            "SUBSYSTEM=usb",
            "DEVTYPE=usb_device",
        ]))
        .unwrap();
        assert_eq!(e.action, Action::Remove);
        assert_eq!(e.port, "3-2");
        assert_eq!(e.vendor, None);
    }

    #[test]
    fn ignores_interfaces_other_subsystems_other_actions_and_udev() {
        let mut iface = ADD.to_vec();
        iface[4] = "DEVTYPE=usb_interface";
        assert_eq!(parse(&payload(&iface)), None);
        let mut sound = ADD.to_vec();
        sound[3] = "SUBSYSTEM=sound";
        assert_eq!(parse(&payload(&sound)), None);
        let mut bind = ADD.to_vec();
        bind[1] = "ACTION=bind";
        assert_eq!(parse(&payload(&bind)), None);
        assert_eq!(parse(b"libudev\0\xfe\xed\xca\xfe\x28\0\0\0"), None);
        assert_eq!(parse(b""), None);
        assert_eq!(parse(b"garbage"), None);
    }

    #[test]
    fn refuses_odd_device_names() {
        let mut dotted = ADD.to_vec();
        dotted[2] = "DEVPATH=/devices/..";
        assert_eq!(parse(&payload(&dotted)), None);
    }

    // ----- the entry update, against a fake sysfs folder ---------------------------------------

    use nv_ipc::{Event, Request, Response};
    use std::fs;
    use std::os::unix::net::UnixStream;

    fn service() -> Arc<Service> {
        let guard = norse_rustguard::GuardBuilder::new("nv-daemon-test").start_detached();
        Service::new(nv_guard::Sentinel::new(guard), None, None)
    }

    fn fake_device(root: &std::path::Path, port: &str, vendor: &str, product: &str) {
        let d = root.join(port);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("idVendor"), format!("{vendor}\n")).unwrap();
        fs::write(d.join("idProduct"), format!("{product}\n")).unwrap();
        // The Wireless Micro and the PodMic on the firmware we have tested; the NT-USB+ on its
        // factory firmware 1.0.0, which we have not.
        let bcd = match product {
            "006a" => "0231",
            "0035" => "0100",
            _ => "0119",
        };
        fs::write(d.join("bcdDevice"), format!("{bcd}\n")).unwrap();
    }

    fn ids(service: &Service) -> Vec<String> {
        match service.handle(Request::Devices) {
            Response::Devices { devices } => devices.into_iter().map(|d| d.id).collect(),
            other => panic!("{other:?}"),
        }
    }

    fn event(action: Action, port: &str) -> Uevent {
        Uevent {
            action,
            subsystem: Subsystem::Usb,
            port: port.into(),
            vendor: None,
        }
    }

    fn hidraw_event(action: Action, port: &str) -> Uevent {
        Uevent {
            subsystem: Subsystem::Hidraw,
            ..event(action, port)
        }
    }

    #[test]
    fn parses_hidraw_events_and_finds_their_usb_port() {
        let e = parse(&payload(&[
            "add@/devices/pci0000:00/usb3/3-2/3-2.4/3-2.4:1.3/0003:19F7:004A.0007/hidraw/hidraw3",
            "ACTION=add",
            "DEVPATH=/devices/pci0000:00/usb3/3-2/3-2.4/3-2.4:1.3/0003:19F7:004A.0007/hidraw/hidraw3",
            "SUBSYSTEM=hidraw",
            "DEVNAME=hidraw3",
        ]))
        .unwrap();
        assert_eq!(e.subsystem, Subsystem::Hidraw);
        assert_eq!(e.action, Action::Add);
        assert_eq!(e.port, "3-2.4");
        assert_eq!(e.vendor, None);
        // A hidraw node that is not below a USB interface (a virtual or Bluetooth device).
        assert_eq!(
            parse(&payload(&[
                "add@/devices/virtual/misc/uhid/0005:046D:B012.0001/hidraw/hidraw9",
                "ACTION=add",
                "DEVPATH=/devices/virtual/misc/uhid/0005:046D:B012.0001/hidraw/hidraw9",
                "SUBSYSTEM=hidraw",
            ])),
            None
        );
        assert_eq!(usb_port_above("/devices/usb3/3-2/3-2:1.0"), Some("3-2"));
        assert_eq!(usb_port_above("/devices/usb3/../x:1.0"), None);
    }

    #[test]
    fn add_and_remove_update_the_list_and_tell_subscribers() {
        let root = std::env::temp_dir().join(format!("nv-hotplug-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fake_device(&root, "3-2", "19f7", "004a");
        fake_device(&root, "1-1", "046d", "c52b");
        let svc = service();
        let (ours, theirs) = UnixStream::pair().unwrap();
        svc.subscribe(&theirs).unwrap();
        let mut reader = std::io::BufReader::new(ours);
        let _: Option<Response> = nv_ipc::recv(&mut reader).unwrap(); // Subscribed

        svc.usb_event(&event(Action::Add, "1-1"), Some(&root)); // not a RODE device
        assert!(ids(&svc).is_empty());
        svc.usb_event(&event(Action::Add, "3-2"), Some(&root));
        svc.usb_event(&event(Action::Add, "3-2"), Some(&root)); // a repeat changes nothing
        assert_eq!(ids(&svc), ["usb-3-2"]);
        let Some(Event::DeviceAdded { device }) = nv_ipc::recv(&mut reader).unwrap() else {
            panic!("expected DeviceAdded")
        };
        assert_eq!(device.model, "podmic-usb");
        assert!(!device.controllable);

        svc.usb_event(&event(Action::Remove, "3-2"), Some(&root));
        assert!(ids(&svc).is_empty());
        let Some(Event::DeviceRemoved { id }) = nv_ipc::recv(&mut reader).unwrap() else {
            panic!("expected DeviceRemoved")
        };
        assert_eq!(id, "usb-3-2");
        svc.usb_event(&event(Action::Remove, "3-2"), Some(&root)); // already gone
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_nt_usb_plus_is_found_on_plug_in_and_listed_but_not_controlled() {
        let root = std::env::temp_dir().join(format!("nv-hotplug-nt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fake_device(&root, "3-4", "19f7", "0035");
        let svc = service();
        let (ours, theirs) = UnixStream::pair().unwrap();
        svc.subscribe(&theirs).unwrap();
        let mut reader = std::io::BufReader::new(ours);
        let _: Option<Response> = nv_ipc::recv(&mut reader).unwrap(); // Subscribed

        svc.usb_event(&event(Action::Add, "3-4"), Some(&root));
        assert_eq!(ids(&svc), ["usb-3-4"]);
        let Some(Event::DeviceAdded { device }) = nv_ipc::recv(&mut reader).unwrap() else {
            panic!("expected DeviceAdded")
        };
        assert_eq!(device.model, "nt-usb-plus");
        assert_eq!(device.name, "NT-USB+");
        assert_eq!(device.firmware.as_deref(), Some("1.0.0"));
        assert!(!device.controllable);
        assert!(device.reason.is_some(), "it says why");

        svc.usb_event(&event(Action::Remove, "3-4"), Some(&root));
        assert!(ids(&svc).is_empty());
        fs::remove_dir_all(&root).unwrap();
    }

    /// A fake sysfs with a Wireless Micro (firmware 2.3.1) on `3-2` and its control interface as `hidraw3`; with
    /// `dev_node`, a plain file stands in for `/dev/hidraw3` (never a real device node).
    fn fake_hardware(dev_node: bool) -> (tempfile::TempDir, nv_drivers::hidraw::SysRoots) {
        let dir = tempfile::tempdir().unwrap();
        let usb = dir.path().join("usb");
        fake_device(&usb, "3-2", "19f7", "006a");
        // The real layout: the device folder, its interface, the HID device, the class link.
        let devices = dir.path().join("devices/usb3/3-2");
        fake_device(&dir.path().join("devices/usb3"), "3-2", "19f7", "006a");
        let hid = devices.join("3-2:1.3/0003:19F7:006A.0007");
        fs::create_dir_all(&hid).unwrap();
        // A made-up vendor-page descriptor (Usage Page 0xFF00, one 8-byte output report).
        fs::write(
            hid.join("report_descriptor"),
            [
                0x06, 0x00, 0xFF, 0x09, 0x01, 0xA1, 0x01, 0x75, 0x08, 0x95, 0x08, 0x91, 0x02, 0xC0,
            ],
        )
        .unwrap();
        let class = dir.path().join("class/hidraw3");
        fs::create_dir_all(&class).unwrap();
        std::os::unix::fs::symlink(&hid, class.join("device")).unwrap();
        fs::create_dir_all(dir.path().join("dev")).unwrap();
        if dev_node {
            fs::write(dir.path().join("dev/hidraw3"), b"").unwrap();
        }
        let roots = nv_drivers::hidraw::SysRoots {
            hidraw_class: dir.path().join("class"),
            dev: dir.path().join("dev"),
        };
        (dir, roots)
    }

    fn summary(svc: &Service, id: &str) -> nv_ipc::DeviceSummary {
        match svc.handle(Request::Devices) {
            Response::Devices { devices } => devices.into_iter().find(|d| d.id == id).unwrap(),
            other => panic!("{other:?}"),
        }
    }

    fn set_error(svc: &Service, id: &str) -> String {
        match svc.handle(Request::Set {
            device: id.into(),
            param: "input.mute".into(),
            value: nv_core::Value::Bool(true),
        }) {
            Response::Error { message } => message,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_device_is_driven_once_its_hidraw_node_appears_and_never_opens_a_wrong_node() {
        let (dir, roots) = fake_hardware(true);
        let usb = dir.path().join("usb");
        let svc = service();
        svc.enable_hardware(roots);
        // The node is there before the USB add here; in real life it comes a moment later.
        svc.usb_event(&event(Action::Add, "3-2"), Some(&usb));
        let dev = summary(&svc, "usb-3-2");
        assert!(dev.controllable && !dev.simulated);
        let Response::State { params, .. } = svc.handle(Request::State {
            device: "usb-3-2".into(),
        }) else {
            panic!("state")
        };
        // Verified, so writable; but the made-up descriptor declares no report 0x09 (and the
        // stand-in node is a plain file), so the transport refuses: nothing is read or written.
        assert!(params.iter().all(|p| p.writable && p.value.is_none()));
        match svc.handle(Request::Set {
            device: "usb-3-2".into(),
            param: "routing".into(),
            value: nv_core::Value::Choice(1),
        }) {
            Response::Error { message } => {
                assert!(message.contains("declares no output report"), "{message}")
            }
            other => panic!("{other:?}"),
        }

        // The node goes (driver unbound): listed again, not controllable, and says why.
        let link = dir.path().join("class/hidraw3/device");
        let target = fs::read_link(&link).unwrap();
        fs::remove_file(&link).unwrap();
        svc.usb_event(&hidraw_event(Action::Remove, "3-2"), Some(&usb));
        assert!(!summary(&svc, "usb-3-2").controllable);
        assert!(set_error(&svc, "usb-3-2").contains("went away"));
        // It comes back.
        std::os::unix::fs::symlink(&target, &link).unwrap();
        svc.usb_event(&hidraw_event(Action::Add, "3-2"), Some(&usb));
        assert!(summary(&svc, "usb-3-2").controllable);
        // Unplugged.
        svc.usb_event(&event(Action::Remove, "3-2"), Some(&usb));
        assert!(ids(&svc).is_empty());
        // Hidraw events of ports we do not list change nothing.
        svc.usb_event(&hidraw_event(Action::Add, "1-1"), Some(&usb));
        assert!(ids(&svc).is_empty());
    }

    #[test]
    fn without_access_to_the_node_the_reason_names_the_udev_rule() {
        let (dir, roots) = fake_hardware(true);
        let node = roots.dev.join("hidraw3");
        fs::set_permissions(&node, std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
        // root may open anything; the check means nothing then. (A plain temp file, never a real
        // device node.)
        if fs::OpenOptions::new().read(true).open(&node).is_ok() {
            return;
        }
        let svc = service();
        svc.enable_hardware(roots);
        svc.usb_event(&event(Action::Add, "3-2"), Some(&dir.path().join("usb")));
        assert!(!summary(&svc, "usb-3-2").controllable);
        let msg = set_error(&svc, "usb-3-2");
        assert!(msg.contains("udev rule"), "{msg}");
        assert_eq!(
            summary(&svc, "usb-3-2").blocker,
            Some(nv_ipc::Blocker::NeedsAccess)
        );
    }

    #[test]
    fn without_hardware_nothing_is_bound() {
        let (dir, _roots) = fake_hardware(true);
        let svc = service();
        svc.usb_event(&event(Action::Add, "3-2"), Some(&dir.path().join("usb")));
        assert!(!summary(&svc, "usb-3-2").controllable);
        assert!(set_error(&svc, "usb-3-2").contains("--no-hardware"));
    }

    #[test]
    fn a_tripped_driver_falls_back_to_detected_not_controllable() {
        let (dir, roots) = fake_hardware(true);
        let usb = dir.path().join("usb");
        let svc = service();
        svc.enable_hardware(roots);
        svc.usb_event(&event(Action::Add, "3-2"), Some(&usb));
        assert!(summary(&svc, "usb-3-2").controllable);
        let feature = svc
            .driver_feature("wireless-micro")
            .expect("the Wireless Micro has a driver")
            .clone();
        let err = std::io::Error::other("the device node failed: unplugged");
        for _ in 0..nv_drivers::hid::BREAKER_TRIPS {
            feature.fail(&err);
        }
        assert!(!feature.is_enabled());
        svc.refresh_allowed();
        let dev = summary(&svc, "usb-3-2");
        assert!(!dev.controllable && dev.allowed.is_empty());
        let msg = set_error(&svc, "usb-3-2");
        assert!(msg.contains("stopped"), "{msg}");

        // Plugged in again: the driver is reset and binds.
        svc.usb_event(&event(Action::Remove, "3-2"), Some(&usb));
        svc.usb_event(&event(Action::Add, "3-2"), Some(&usb));
        assert!(feature.is_enabled());
        assert!(summary(&svc, "usb-3-2").controllable);
    }

    fn trip(svc: &Service) -> Feature {
        let feature = svc.driver_feature("wireless-micro").unwrap().clone();
        let err = std::io::Error::other("the device node failed");
        for _ in 0..nv_drivers::hid::BREAKER_TRIPS {
            feature.fail(&err);
        }
        assert!(!feature.is_enabled());
        svc.refresh_allowed();
        feature
    }

    use norse_rustguard::Feature;

    #[test]
    fn only_a_usb_add_resets_a_tripped_driver_and_at_most_once_a_minute() {
        let (dir, roots) = fake_hardware(true);
        let usb = dir.path().join("usb");
        let svc = service();
        svc.enable_hardware(roots);
        svc.usb_event(&event(Action::Add, "3-2"), Some(&usb));
        let feature = trip(&svc);

        // The HID interface re-binds (the device crashed and came back): no new chance.
        svc.usb_event(&hidraw_event(Action::Remove, "3-2"), Some(&usb));
        svc.usb_event(&hidraw_event(Action::Add, "3-2"), Some(&usb));
        assert!(!feature.is_enabled());
        let dev = summary(&svc, "usb-3-2");
        assert!(!dev.controllable);
        assert!(dev.reason.unwrap().contains("switched off"));

        // A real plug-in resets it once.
        svc.usb_event(&event(Action::Remove, "3-2"), Some(&usb));
        svc.usb_event(&event(Action::Add, "3-2"), Some(&usb));
        assert!(feature.is_enabled());
        assert!(summary(&svc, "usb-3-2").controllable);

        // It trips again at once: another plug-in within the minute does not reset it.
        trip(&svc);
        svc.usb_event(&event(Action::Remove, "3-2"), Some(&usb));
        svc.usb_event(&event(Action::Add, "3-2"), Some(&usb));
        assert!(!feature.is_enabled());
        let dev = summary(&svc, "usb-3-2");
        assert!(!dev.controllable);
        assert!(dev.reason.unwrap().contains("wait a minute"));
    }

    #[test]
    fn with_rustguard_off_a_real_device_is_listed_but_not_controllable() {
        let (dir, roots) = fake_hardware(true);
        let fake = norse_rustguard::testkit::FakeSystem::new();
        fake.set_env("RUSTGUARD", "off");
        let guard = norse_rustguard::GuardBuilder::new("nv-daemon-test")
            .testkit(&fake)
            .start_detached();
        let svc = Service::new(nv_guard::Sentinel::new(guard), None, None);
        svc.enable_hardware(roots);
        svc.usb_event(&event(Action::Add, "3-2"), Some(&dir.path().join("usb")));
        let dev = summary(&svc, "usb-3-2");
        assert!(!dev.controllable);
        assert!(dev.reason.unwrap().contains("RustGuard is switched off"));
        assert!(set_error(&svc, "usb-3-2").contains("RUSTGUARD"));
        // A hidraw add does not bind it either.
        svc.usb_event(
            &hidraw_event(Action::Add, "3-2"),
            Some(&dir.path().join("usb")),
        );
        assert!(!summary(&svc, "usb-3-2").controllable);
    }

    /// The next `n` events, leaving out what the transmitter watch says (D16): it reads a bound
    /// Wireless Micro on its own, at its own pace.
    fn events(reader: &mut std::io::BufReader<UnixStream>, n: usize) -> Vec<Event> {
        let mut out = Vec::new();
        while out.len() < n {
            let ev: Event = nv_ipc::recv(reader).unwrap().expect("an event");
            let watched = match &ev {
                Event::ParamAbsent { .. } => true,
                Event::ParamChanged { param, .. } => param.starts_with("tx"),
                _ => false,
            };
            if !watched {
                out.push(ev);
            }
        }
        out
    }

    fn subscribed(svc: &Service) -> std::io::BufReader<UnixStream> {
        let (ours, theirs) = UnixStream::pair().unwrap();
        svc.subscribe(&theirs).unwrap();
        let mut reader = std::io::BufReader::new(ours);
        let _: Option<Response> = nv_ipc::recv(&mut reader).unwrap(); // Subscribed
        reader
    }

    fn set_product(usb: &std::path::Path, port: &str, product: &str, bcd: &str) {
        fs::write(usb.join(port).join("idProduct"), format!("{product}\n")).unwrap();
        fs::write(usb.join(port).join("bcdDevice"), format!("{bcd}\n")).unwrap();
    }

    #[test]
    fn a_usb_add_on_a_listed_port_with_another_device_replaces_the_entry() {
        let (dir, roots) = fake_hardware(true);
        let usb = dir.path().join("usb");
        let svc = service();
        svc.enable_hardware(roots);
        svc.usb_event(&event(Action::Add, "3-2"), Some(&usb));
        assert!(summary(&svc, "usb-3-2").controllable);
        let mut reader = subscribed(&svc);

        // Same vendor, product and firmware: nothing changes.
        svc.usb_event(&event(Action::Add, "3-2"), Some(&usb));
        assert!(summary(&svc, "usb-3-2").controllable);

        // Its remove was lost, and it came back in bootloader mode: never controllable.
        set_product(&usb, "3-2", "004b", "0100");
        svc.usb_event(&event(Action::Add, "3-2"), Some(&usb));
        let ev = events(&mut reader, 2);
        assert!(matches!(&ev[0], Event::DeviceRemoved { id } if id == "usb-3-2"));
        let Event::DeviceAdded { device } = &ev[1] else {
            panic!("{ev:?}")
        };
        assert!(!device.controllable);
        assert!(device.reason.as_deref().unwrap().contains("bootloader"));
        assert_eq!(ids(&svc), ["usb-3-2"]);
        // Its hidraw node appearing does not bind it.
        svc.usb_event(&hidraw_event(Action::Add, "3-2"), Some(&usb));
        assert!(!summary(&svc, "usb-3-2").controllable);

        // Back as a Wireless Micro, but with other firmware: replaced again, and only listed.
        set_product(&usb, "3-2", "006a", "0240");
        svc.usb_event(&event(Action::Add, "3-2"), Some(&usb));
        let ev = events(&mut reader, 2);
        assert!(matches!(&ev[0], Event::DeviceRemoved { .. }));
        let Event::DeviceAdded { device } = &ev[1] else {
            panic!("{ev:?}")
        };
        assert_eq!(device.firmware.as_deref(), Some("2.4.0"));
        assert!(!device.controllable);
        assert_eq!(device.blocker, Some(nv_ipc::Blocker::FirmwareNotVerified));
        assert!(device.reason.as_deref().unwrap().contains("2.3.1"));
        assert_eq!(ids(&svc), ["usb-3-2"]);
    }

    #[test]
    fn a_microphone_on_firmware_we_have_not_tested_is_listed_with_the_firmware_blocker() {
        // D17.50: the PodMic USB is controlled on 1.1.9 only, the NT-USB+ on 1.0.9 only.
        for (product, bcd, fw) in [("004a", "0118", "1.1.8"), ("0035", "0100", "1.0.0")] {
            let (dir, roots) = fake_hardware(true);
            let usb = dir.path().join("usb");
            set_product(&usb, "3-2", product, bcd);
            let svc = service();
            svc.enable_hardware(roots);
            svc.usb_event(&event(Action::Add, "3-2"), Some(&usb));
            let dev = summary(&svc, "usb-3-2");
            assert!(!dev.controllable, "{fw}");
            assert_eq!(dev.blocker, Some(nv_ipc::Blocker::FirmwareNotVerified));
            assert!(dev.reason.unwrap().contains(&format!("firmware {fw}")));
        }
    }

    #[test]
    fn a_rescan_binds_a_device_once_access_is_there() {
        let (dir, roots) = fake_hardware(true);
        let node = roots.dev.join("hidraw3");
        fs::set_permissions(&node, std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
        if fs::OpenOptions::new().read(true).open(&node).is_ok() {
            return; // root: the check means nothing
        }
        let usb = dir.path().join("usb");
        let svc = service();
        svc.enable_hardware(roots);
        svc.set_usb_root(Some(usb.clone()));
        svc.usb_event(&event(Action::Add, "3-2"), Some(&usb));
        assert_eq!(
            summary(&svc, "usb-3-2").blocker,
            Some(nv_ipc::Blocker::NeedsAccess)
        );
        // The rule is in place (here: the permission), and the app asks for a rescan.
        fs::set_permissions(&node, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        let Response::Devices { devices } = svc.handle(Request::Rescan) else {
            panic!("a rescan answers with the devices")
        };
        let dev = devices.into_iter().find(|d| d.id == "usb-3-2").unwrap();
        assert!(dev.controllable, "{:?}", dev.reason);
        assert_eq!(dev.blocker, None);
    }

    /// A scripted event source: hands out its steps in order, then closes. Never a real socket.
    struct Script {
        steps: std::collections::VecDeque<rustix::io::Result<Vec<u8>>>,
        pauses: Vec<Duration>,
        reopens: usize,
        recvs: usize,
    }

    impl Script {
        fn new(steps: Vec<rustix::io::Result<Vec<u8>>>) -> Self {
            Script {
                steps: steps.into(),
                pauses: Vec::new(),
                reopens: 0,
                recvs: 0,
            }
        }
    }

    impl Source for Script {
        fn recv(&mut self, buf: &mut [u8]) -> rustix::io::Result<Received> {
            self.recvs += 1;
            match self.steps.pop_front() {
                None => Ok(Received::Closed),
                Some(Err(e)) => Err(e),
                Some(Ok(data)) => {
                    buf[..data.len()].copy_from_slice(&data);
                    Ok(Received::Kernel(data.len()))
                }
            }
        }
        fn reopen(&mut self) -> io::Result<()> {
            self.reopens += 1;
            Ok(())
        }
        fn pause(&mut self, wait: Duration) {
            self.pauses.push(wait);
        }
    }

    use rustix::io::Errno;

    #[test]
    fn an_overflow_rescans_and_reconciles_the_list_and_keeps_listening() {
        let dir = tempfile::tempdir().unwrap();
        let usb = dir.path().join("usb");
        fake_device(&usb, "3-2", "19f7", "004a");
        fake_device(&usb, "3-4", "19f7", "004a");
        let svc = service();
        svc.usb_event(&event(Action::Add, "3-2"), Some(&usb));
        svc.usb_event(&event(Action::Add, "3-4"), Some(&usb));
        let mut reader = subscribed(&svc);

        // While events were lost: 3-2 was unplugged, 3-4 restarted with other firmware, and a
        // new PodMic came on 1-1.
        fs::remove_dir_all(usb.join("3-2")).unwrap();
        set_product(&usb, "3-4", "004a", "0120");
        fake_device(&usb, "1-1", "19f7", "004a");
        // An add that does arrive after the overflow is still handled.
        fake_device(&usb, "5-1", "19f7", "004a");
        let add_5_1 = payload(&[
            "add@/devices/usb5/5-1",
            "ACTION=add",
            "DEVPATH=/devices/usb5/5-1",
            "SUBSYSTEM=usb",
            "DEVTYPE=usb_device",
            "PRODUCT=19f7/4a/119",
        ]);
        let mut script = Script::new(vec![Err(Errno::NOBUFS), Ok(add_5_1)]);
        let weak = Arc::downgrade(&svc);
        listen(&mut script, &weak, Some(&usb), svc.guard());
        assert_eq!(script.recvs, 3, "it listened on after the overflow");
        assert!(script.pauses.is_empty() && script.reopens == 0);
        assert_eq!(ids(&svc), ["usb-1-1", "usb-3-4", "usb-5-1"]);
        let ev = events(&mut reader, 5);
        let removed: Vec<&str> = ev
            .iter()
            .filter_map(|e| match e {
                Event::DeviceRemoved { id } => Some(id.as_str()),
                _ => None,
            })
            .collect();
        let added: Vec<String> = ev
            .iter()
            .filter_map(|e| match e {
                Event::DeviceAdded { device } => Some(format!(
                    "{} {}",
                    device.id,
                    device.firmware.clone().unwrap()
                )),
                _ => None,
            })
            .collect();
        assert_eq!(removed, ["usb-3-2", "usb-3-4"]);
        assert_eq!(added, ["usb-1-1 1.1.9", "usb-3-4 1.2.0", "usb-5-1 1.1.9"]);
    }

    #[test]
    fn hard_errors_back_off_reopen_and_rescan_without_ending_the_listener() {
        let dir = tempfile::tempdir().unwrap();
        let usb = dir.path().join("usb");
        fake_device(&usb, "3-2", "19f7", "004a");
        let svc = service();
        let mut script = Script::new(vec![
            Err(Errno::INTR),
            Err(Errno::IO),
            Err(Errno::NOMEM),
            Err(Errno::IO),
            Ok(payload(&["libudev"])), // not an event; ends the run of errors
            Err(Errno::IO),
        ]);
        listen(&mut script, &Arc::downgrade(&svc), Some(&usb), svc.guard());
        assert_eq!(script.recvs, 7);
        let s = Duration::from_secs;
        assert_eq!(script.pauses, [s(1), s(2), s(4), s(1)]);
        assert_eq!(script.reopens, 4);
        // The rescan after an error found the device no event told us about.
        assert_eq!(ids(&svc), ["usb-3-2"]);
        // The pause never grows without bound.
        assert_eq!(backoff(40), LONGEST_PAUSE);
        assert_eq!(backoff(u32::MAX), LONGEST_PAUSE);
    }

    #[test]
    fn the_listener_ends_when_the_service_is_gone() {
        let svc = service();
        let weak = Arc::downgrade(&svc);
        drop(svc);
        let mut script = Script::new(vec![Err(Errno::NOBUFS), Ok(payload(ADD))]);
        listen(
            &mut script,
            &weak,
            None,
            &norse_rustguard::GuardBuilder::new("t").start_detached(),
        );
        assert_eq!(script.recvs, 1);
    }
}
