//! The hidraw transport: finding a device's HID control node through sysfs, and sending and
//! receiving reports on it with plain `write()` and `read()` (no ioctl, no unsafe code).
//!
//! # Finding the node
//!
//! Each `/sys/class/hidraw/hidrawN/device` links to a HID device folder that sits below the USB
//! interface and the USB device it belongs to. [`find`] follows that link, walks up to the USB
//! device folder named after the port (`3-2`) and reads the HID report descriptor from sysfs. The
//! control node is the one whose descriptor names a vendor-defined usage page. Interface numbers are
//! never used: Windows and Linux can see different descriptors from the same device (see
//! our design notes, section 2.1.3).
//!
//! Finding a node reads sysfs only. [`accessible`] asks the kernel with `access(2)` whether we
//! may open the node; nothing is opened. [`Hidraw`] opens the node on its first send or read.
//!
//! # Operations
//!
//! | Operation | System call | Here |
//! |---|---|---|
//! | Output report | `write()` | [`Hidraw`] ([`HidTransport::send_output`]) |
//! | Input report | `poll()` + `read()` | [`Hidraw`] ([`HidTransport::read_input`]) |
//! | Report descriptor | sysfs file `report_descriptor` | [`find`] |
//! | Feature report set/get | `HIDIOCSFEATURE`/`HIDIOCGFEATURE` ioctl | not implemented, see [`FeatureReports`](crate::transport::FeatureReports) |
//! | Raw info, names | `HIDIOCGRAWINFO`/`HIDIOCGRAWNAME` ioctl | not needed: sysfs has them |

use crate::descriptor::{ReportDescriptor, ReportKind};
use crate::detect::read_hex;
use crate::models;
use crate::transport::{CheckedReport, HidTransport, TransportError};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{Access, Mode, OFlags};
use std::fmt;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The largest report we ever read (a full-speed interrupt packet is at most 64 bytes; a hidraw
/// read returns one report).
const READ_BUFFER: usize = 4096;

/// Where to look: the real system, or a fake tree in tests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SysRoots {
    /// `/sys/class/hidraw`.
    pub hidraw_class: PathBuf,
    /// `/dev`.
    pub dev: PathBuf,
}

impl Default for SysRoots {
    fn default() -> Self {
        SysRoots {
            hidraw_class: PathBuf::from("/sys/class/hidraw"),
            dev: PathBuf::from("/dev"),
        }
    }
}

/// One hidraw node that belongs to a USB device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HidrawNode {
    /// The node name (`hidraw3`).
    pub name: String,
    /// The device node (`/dev/hidraw3`).
    pub dev_path: PathBuf,
    /// What its report descriptor declares.
    pub descriptor: ReportDescriptor,
    /// The USB port (sysfs name) it was found below.
    pub port: String,
    /// Its class folder (`/sys/class/hidraw/hidraw3`): the binding is checked there again right
    /// before the node is opened, because a node name can belong to another device by then.
    pub class_dir: PathBuf,
    /// The USB product id of the device above it, when sysfs showed one.
    pub usb_product: Option<u16>,
}

/// True for `hidraw` followed by digits only (the kernel's names); anything else is never joined
/// to `/dev`.
fn node_name_ok(name: &str) -> bool {
    name.strip_prefix("hidraw")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The USB device folder a HID device folder sits below: the nearest ancestor with an `idVendor`
/// file (the interface folder between them has none). Never a hub further up.
fn usb_device_above(hid_dir: &Path) -> Option<&Path> {
    hid_dir
        .ancestors()
        .skip(1)
        .find(|a| a.join("idVendor").is_file())
}

/// What sysfs says about the USB device above `class_dir/device`, when it is the device in `port`
/// and from RØDE: the HID device folder and the product id (`None` when sysfs has none). Any
/// product id it has must be one of our models (so never a bootloader).
fn resolve(class_dir: &Path, port: &str) -> Option<(PathBuf, Option<u16>)> {
    let hid_dir = fs::canonicalize(class_dir.join("device")).ok()?;
    let usb = usb_device_above(&hid_dir)?;
    if usb.file_name()? != port {
        return None;
    }
    let vendor = read_hex(&usb.join("idVendor"))?;
    if vendor != models::RODE_VENDOR {
        return None;
    }
    let product = read_hex(&usb.join("idProduct"));
    if product.is_some_and(|p| models::by_usb(vendor, p).is_none()) {
        return None;
    }
    Some((hid_dir, product))
}

/// The USB device folder above `node` in sysfs and its product id, when it is still the RØDE device
/// in the node's port (the same check as [`find`]). Reads sysfs only. The sound card of the same
/// device is found below this folder ([`uac`](crate::uac)).
pub(crate) fn usb_device_dir(node: &HidrawNode) -> Option<(PathBuf, Option<u16>)> {
    let (hid_dir, product) = resolve(&node.class_dir, &node.port)?;
    Some((usb_device_above(&hid_dir)?.to_path_buf(), product))
}

/// `major:minor` from a sysfs `dev` file.
fn read_dev_number(path: &Path) -> Option<(u32, u32)> {
    let text = fs::read_to_string(path).ok()?;
    let (major, minor) = text.trim().split_once(':')?;
    Some((major.parse().ok()?, minor.parse().ok()?))
}

/// Why a device has no usable control node. The text is for people.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unavailable {
    /// No hidraw node belongs to the device (yet: the kernel creates it a moment after the device).
    NoHidInterface,
    /// HID nodes exist, but none has a vendor-defined usage page.
    NoControlInterface,
    /// More than one node looks like a control interface; we do not guess.
    Ambiguous(Vec<String>),
    /// The node is not in `/dev`.
    NoDeviceNode(PathBuf),
    /// The node exists, but this user may not open it.
    NoPermission(PathBuf),
}

impl Unavailable {
    /// True when trying again a moment later may help (the kernel or udev is still busy).
    pub fn may_settle(&self) -> bool {
        matches!(
            self,
            Unavailable::NoHidInterface
                | Unavailable::NoDeviceNode(_)
                | Unavailable::NoPermission(_)
        )
    }
}

impl fmt::Display for Unavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Unavailable::NoHidInterface => {
                f.write_str("the device has no HID control interface on this system")
            }
            Unavailable::NoControlInterface => {
                f.write_str("none of the device's HID interfaces is a control interface")
            }
            Unavailable::Ambiguous(names) => write!(
                f,
                "more than one HID interface looks like a control interface ({}), so none is used",
                names.join(", ")
            ),
            Unavailable::NoDeviceNode(p) => {
                write!(f, "the device node {} does not exist", p.display())
            }
            Unavailable::NoPermission(p) => write!(
                f,
                "this user may not open {}; install the udev rule 70-norse-voice.rules \
                 (it comes with the Norse Voice package), then unplug the microphone and plug it \
                 in again",
                p.display()
            ),
        }
    }
}

/// Every hidraw node that belongs to the USB device in port `port` (the sysfs name, `3-2`), sorted
/// by name. Reads sysfs only. A node is left out when its report descriptor cannot be read, when
/// the USB device directly above it is not the one in `port` (a device behind a hub in that port
/// does not count), or when that device is not a RØDE model we know (never a bootloader).
pub fn find(roots: &SysRoots, port: &str) -> Vec<HidrawNode> {
    let Ok(entries) = fs::read_dir(&roots.hidraw_class) else {
        return Vec::new();
    };
    let mut nodes: Vec<HidrawNode> = entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_owned();
            if !node_name_ok(&name) {
                return None;
            }
            let class_dir = e.path();
            let (hid_dir, usb_product) = resolve(&class_dir, port)?;
            let descriptor =
                ReportDescriptor::parse(&fs::read(hid_dir.join("report_descriptor")).ok()?)?;
            Some(HidrawNode {
                dev_path: roots.dev.join(&name),
                name,
                descriptor,
                port: port.to_owned(),
                class_dir,
                usb_product,
            })
        })
        .collect();
    nodes.sort_by(|a, b| a.name.cmp(&b.name));
    nodes
}

/// The control node of the USB device in `port`: the one hidraw node with a vendor-defined usage
/// page. Reads sysfs only.
pub fn control_node(roots: &SysRoots, port: &str) -> Result<HidrawNode, Unavailable> {
    let nodes = find(roots, port);
    if nodes.is_empty() {
        return Err(Unavailable::NoHidInterface);
    }
    let mut vendor: Vec<HidrawNode> = nodes
        .into_iter()
        .filter(|n| n.descriptor.has_vendor_page())
        .collect();
    match vendor.len() {
        0 => Err(Unavailable::NoControlInterface),
        1 => Ok(vendor.remove(0)),
        _ => Err(Unavailable::Ambiguous(
            vendor.into_iter().map(|n| n.name).collect(),
        )),
    }
}

/// May this process open `node` for reading and writing? Asks the kernel with `access(2)`, which
/// also honours the ACL that udev's `uaccess` tag sets. Opens nothing.
pub fn accessible(node: &HidrawNode) -> Result<(), Unavailable> {
    if !node.dev_path.exists() {
        return Err(Unavailable::NoDeviceNode(node.dev_path.clone()));
    }
    rustix::fs::access(&node.dev_path, Access::READ_OK | Access::WRITE_OK)
        .map_err(|_| Unavailable::NoPermission(node.dev_path.clone()))
}

/// A hidraw node as a [`HidTransport`]. Opened on the first send or read, never before, and only
/// after [`Hidraw::verify`] has found the node still bound to the same device.
pub struct Hidraw {
    node: HidrawNode,
    file: Option<File>,
}

impl Hidraw {
    /// A transport for `node`. Opens nothing yet.
    pub fn new(node: &HidrawNode) -> Self {
        Hidraw {
            node: node.clone(),
            file: None,
        }
    }

    /// A transport over an already open file (tests use one end of a datagram socket pair).
    #[cfg(test)]
    fn from_file(file: File, descriptor: ReportDescriptor) -> Self {
        Hidraw {
            node: HidrawNode {
                name: "hidraw0".into(),
                dev_path: PathBuf::from("(test)"),
                descriptor,
                port: "(test)".into(),
                class_dir: PathBuf::from("(test)"),
                usb_product: None,
            },
            file: Some(file),
        }
    }

    /// Checks in sysfs, right before opening, that the node still belongs to the device it was
    /// found on: the same port, a RØDE model we know (with a product id, never a bootloader), the
    /// product id seen before, and the same report descriptor. Node names are reused: between
    /// finding a node and opening it (hours, for a node opened at the first verified read), the
    /// device may have been unplugged and the name given to another device, perhaps a keyboard
    /// or the microphone's own bootloader. Returns the node's device number from sysfs.
    fn verify(&self) -> Result<(u32, u32), TransportError> {
        let n = &self.node;
        let refused = |why: &str| {
            TransportError::Refused(format!(
                "{} is no longer the control node it was ({why}); unplug the microphone and plug \
                 it in again",
                n.dev_path.display()
            ))
        };
        let (hid_dir, product) =
            resolve(&n.class_dir, &n.port).ok_or_else(|| refused("another device or port"))?;
        match (product, n.usb_product) {
            (None, _) => return Err(refused("sysfs shows no product id")),
            (Some(now), Some(then)) if now != then => {
                return Err(refused("another product id"));
            }
            _ => {}
        }
        let descriptor = fs::read(hid_dir.join("report_descriptor"))
            .ok()
            .and_then(|d| ReportDescriptor::parse(&d));
        if descriptor.as_ref() != Some(&n.descriptor) {
            return Err(refused("another report descriptor"));
        }
        read_dev_number(&n.class_dir.join("dev")).ok_or_else(|| refused("no device number"))
    }

    fn file(&mut self) -> Result<&mut File, TransportError> {
        if self.file.is_none() {
            let (major, minor) = self.verify()?;
            let path = &self.node.dev_path;
            let io = |e: std::io::Error| TransportError::Io(format!("{}: {e}", path.display()));
            // Never through a symlink, never as a controlling terminal.
            let fd = rustix::fs::open(
                path,
                OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NOCTTY | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|e| io(e.into()))?;
            let f = File::from(fd);
            // The node must be the character device sysfs names, not a file or another device.
            let meta = f.metadata().map_err(io)?;
            let rdev = meta.rdev();
            if !meta.file_type().is_char_device()
                || rustix::fs::major(rdev) != major
                || rustix::fs::minor(rdev) != minor
            {
                return Err(TransportError::Refused(format!(
                    "{} is not the device node {major}:{minor} that sysfs names, so it is not used",
                    path.display()
                )));
            }
            self.file = Some(f);
        }
        Ok(self.file.as_mut().expect("opened above"))
    }

    /// Refuses a report the device's own descriptor does not declare as an Output report, or one
    /// longer than declared.
    fn fits(&self, report: &CheckedReport) -> Result<(), TransportError> {
        let (id, payload) = (report.id(), report.as_bytes().len() - 1);
        let Some(len) = self.node.descriptor.len(ReportKind::Output, id) else {
            return Err(TransportError::Refused(format!(
                "the device declares no output report {id:#04x}"
            )));
        };
        if payload > len {
            return Err(TransportError::Refused(format!(
                "output report {id:#04x} is {len} bytes long, not {payload}"
            )));
        }
        Ok(())
    }
}

impl HidTransport for Hidraw {
    fn check(&mut self, report: &CheckedReport) -> Result<(), TransportError> {
        self.fits(report)
    }

    fn send_output(&mut self, report: &CheckedReport) -> Result<(), TransportError> {
        self.fits(report)?;
        let bytes = report.as_bytes();
        let file = self.file()?;
        // One write() is one report; a short write is an error, never retried in pieces.
        match file.write(bytes) {
            Ok(n) if n == bytes.len() => Ok(()),
            Ok(n) => Err(TransportError::Io(format!(
                "only {n} of {} bytes were sent",
                bytes.len()
            ))),
            Err(e) => {
                self.file = None;
                Err(TransportError::Io(e.to_string()))
            }
        }
    }

    fn read_input(&mut self, timeout: Duration) -> Result<Vec<u8>, TransportError> {
        let deadline = Instant::now() + timeout;
        let file = self.file()?;
        // A zero timeout still asks once (poll without waiting): that is how the driver empties
        // the queue before a question.
        let mut first = true;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() && !first {
                return Err(TransportError::Timeout);
            }
            first = false;
            let ts = Timespec::try_from(left).map_err(|e| TransportError::Io(e.to_string()))?;
            let mut fds = [PollFd::new(&*file, PollFlags::IN)];
            match poll(&mut fds, Some(&ts)) {
                Ok(0) => return Err(TransportError::Timeout),
                Ok(_) => {}
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => return Err(TransportError::Io(e.to_string())),
            }
            let revents = fds[0].revents();
            if revents.intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL)
                && !revents.contains(PollFlags::IN)
            {
                self.file = None;
                return Err(TransportError::Io("the device went away".into()));
            }
            let mut buf = vec![0u8; READ_BUFFER];
            return match file.read(&mut buf) {
                Ok(0) => {
                    self.file = None;
                    Err(TransportError::Io("the device went away".into()))
                }
                Ok(n) => {
                    buf.truncate(n);
                    Ok(buf)
                }
                Err(e) => {
                    self.file = None;
                    Err(TransportError::Io(e.to_string()))
                }
            };
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::descriptor::tests::{KEYBOARD, VENDOR};
    use std::os::unix::fs::symlink;
    use std::os::unix::net::UnixDatagram;

    /// A fake sysfs and /dev: `sys/devices/.../<port>/<port>:1.<iface>/0003:...` with a
    /// `report_descriptor`, and `sys/class/hidraw/<node>/device` linking to it, as the kernel does.
    pub(crate) struct FakeSys {
        pub dir: tempfile::TempDir,
    }

    impl FakeSys {
        pub(crate) fn new() -> FakeSys {
            let dir = tempfile::tempdir().unwrap();
            fs::create_dir_all(dir.path().join("sys/class/hidraw")).unwrap();
            fs::create_dir_all(dir.path().join("dev")).unwrap();
            FakeSys { dir }
        }

        pub(crate) fn roots(&self) -> SysRoots {
            SysRoots {
                hidraw_class: self.dir.path().join("sys/class/hidraw"),
                dev: self.dir.path().join("dev"),
            }
        }

        /// Adds a USB device folder for `port`.
        pub(crate) fn usb(&self, port: &str) -> PathBuf {
            let d = self
                .dir
                .path()
                .join("sys/devices/pci0000:00/usb3")
                .join(port);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("idVendor"), "19f7\n").unwrap();
            fs::write(d.join("idProduct"), "004a\n").unwrap();
            d
        }

        /// Sets the product id of the USB device in `port`.
        pub(crate) fn product(&self, port: &str, product: u16) {
            fs::write(self.usb(port).join("idProduct"), format!("{product:04x}\n")).unwrap();
        }

        /// Adds sound card `card` on interface `iface` of `port`, as `snd-usb-audio` does
        /// (`<port>:1.<iface>/sound/card<N>`). A folder only: nothing can be opened through it.
        pub(crate) fn sound_card(&self, port: &str, iface: u8, card: u32) -> PathBuf {
            let d = self
                .usb(port)
                .join(format!("{port}:1.{iface}"))
                .join("sound")
                .join(format!("card{card}"));
            fs::create_dir_all(&d).unwrap();
            d
        }

        /// Adds hidraw node `node` on interface `iface` of `port` with `descriptor`; with
        /// `dev_node`, also a plain file standing in for `/dev/<node>`.
        pub(crate) fn hidraw(
            &self,
            port: &str,
            iface: u8,
            node: &str,
            descriptor: &[u8],
            dev_node: bool,
        ) {
            let usb = self.usb(port);
            let hid = usb
                .join(format!("{port}:1.{iface}"))
                .join(format!("0003:19F7:004A.{iface:04X}"));
            fs::create_dir_all(hid.join("hidraw").join(node)).unwrap();
            fs::write(hid.join("report_descriptor"), descriptor).unwrap();
            let class = self.dir.path().join("sys/class/hidraw").join(node);
            fs::create_dir_all(&class).unwrap();
            symlink(&hid, class.join("device")).unwrap();
            let minor: u32 = node.trim_start_matches("hidraw").parse().unwrap_or(0);
            fs::write(class.join("dev"), format!("240:{minor}\n")).unwrap();
            if dev_node {
                fs::write(self.dir.path().join("dev").join(node), b"").unwrap();
            }
        }
    }

    #[test]
    fn finds_the_vendor_node_of_the_right_port_whatever_its_interface_number() {
        let sys = FakeSys::new();
        // The control interface on an interface number that differs from any Windows capture.
        sys.hidraw("3-2", 5, "hidraw7", VENDOR, true);
        sys.hidraw("3-2", 0, "hidraw2", KEYBOARD, true);
        sys.hidraw("1-4", 3, "hidraw0", VENDOR, true); // another device's node
        let found = find(&sys.roots(), "3-2");
        assert_eq!(
            found.iter().map(|n| n.name.as_str()).collect::<Vec<_>>(),
            ["hidraw2", "hidraw7"]
        );
        let node = control_node(&sys.roots(), "3-2").unwrap();
        assert_eq!(node.name, "hidraw7");
        assert_eq!(node.dev_path, sys.roots().dev.join("hidraw7"));
        assert_eq!(accessible(&node), Ok(()));
    }

    #[test]
    fn says_why_there_is_no_control_node() {
        let sys = FakeSys::new();
        assert_eq!(
            control_node(&sys.roots(), "3-2"),
            Err(Unavailable::NoHidInterface)
        );
        sys.hidraw("3-2", 0, "hidraw2", KEYBOARD, true);
        assert_eq!(
            control_node(&sys.roots(), "3-2"),
            Err(Unavailable::NoControlInterface)
        );
        sys.hidraw("3-2", 3, "hidraw3", VENDOR, true);
        sys.hidraw("3-2", 4, "hidraw4", VENDOR, true);
        assert!(matches!(
            control_node(&sys.roots(), "3-2"),
            Err(Unavailable::Ambiguous(_))
        ));

        let other = FakeSys::new();
        other.hidraw("3-2", 3, "hidraw3", VENDOR, false);
        let node = control_node(&other.roots(), "3-2").unwrap();
        let err = accessible(&node).unwrap_err();
        assert!(matches!(err, Unavailable::NoDeviceNode(_)));
        assert!(err.may_settle());
        let text = Unavailable::NoPermission(node.dev_path).to_string();
        assert!(text.contains("udev rule"), "{text}");
    }

    #[test]
    fn only_the_device_itself_counts_never_one_behind_it_or_another_product() {
        let sys = FakeSys::new();
        // A device behind a hub in port 3-2 (3-2.1): its node is not 3-2's, even if 3-2 says RØDE.
        let usb = sys.usb("3-2");
        let child = usb.join("3-2.1");
        let hid = child.join("3-2.1:1.3/0003:19F7:004A.0009");
        fs::create_dir_all(&hid).unwrap();
        fs::write(child.join("idVendor"), "19f7\n").unwrap();
        fs::write(child.join("idProduct"), "004a\n").unwrap();
        fs::write(hid.join("report_descriptor"), VENDOR).unwrap();
        let class = sys.dir.path().join("sys/class/hidraw/hidraw9");
        fs::create_dir_all(&class).unwrap();
        symlink(&hid, class.join("device")).unwrap();
        assert!(find(&sys.roots(), "3-2").is_empty());
        assert_eq!(find(&sys.roots(), "3-2.1").len(), 1);

        // The bootloader and other vendors are never found.
        for (port, node, vendor, product) in [
            ("1-1", "hidraw11", "19f7", "004b"),
            ("1-2", "hidraw12", "046d", "c52b"),
        ] {
            sys.hidraw(port, 3, node, VENDOR, true);
            let d = sys.usb(port);
            fs::write(d.join("idVendor"), vendor).unwrap();
            fs::write(d.join("idProduct"), product).unwrap();
            assert!(find(&sys.roots(), port).is_empty(), "{vendor}:{product}");
        }

        // Only kernel-style node names are joined to /dev.
        for bad in ["hidraw", "hidrawx", "hidraw1x", "Hidraw1"] {
            assert!(!node_name_ok(bad), "{bad}");
        }
        assert!(node_name_ok("hidraw12"));
    }

    /// The control node of a fresh fake PodMic on 3-2 (`hidraw3`), and its transport.
    fn bound(sys: &FakeSys) -> (HidrawNode, Hidraw) {
        sys.hidraw("3-2", 3, "hidraw3", VENDOR, true);
        let node = control_node(&sys.roots(), "3-2").unwrap();
        assert_eq!(node.usb_product, Some(0x004A));
        let hid = Hidraw::new(&node);
        (node, hid)
    }

    fn send(hid: &mut Hidraw) -> Result<(), TransportError> {
        hid.send_output(&CheckedReport::new(vec![0x10, 1]).unwrap())
    }

    #[test]
    fn a_node_that_is_not_the_character_device_sysfs_names_is_never_written() {
        let sys = FakeSys::new();
        let (node, mut hid) = bound(&sys);
        // A plain file stands in for the node: opened, found not to be a device, closed.
        assert!(matches!(send(&mut hid), Err(TransportError::Refused(_))));
        assert_eq!(fs::read(&node.dev_path).unwrap(), b"");
        // A symlink in its place is not even followed.
        let target = sys.dir.path().join("elsewhere");
        fs::write(&target, b"").unwrap();
        fs::remove_file(&node.dev_path).unwrap();
        symlink(&target, &node.dev_path).unwrap();
        assert!(send(&mut hid).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"");
    }

    #[test]
    fn a_node_given_to_another_device_since_it_was_found_is_never_opened() {
        type Change = fn(&FakeSys, &HidrawNode);
        let changes: [(&str, Change); 6] = [
            ("another port", |sys, node| {
                let other = sys.usb("3-9");
                let hid = other.join("3-9:1.3/0003:19F7:004A.0003");
                fs::create_dir_all(&hid).unwrap();
                fs::write(hid.join("report_descriptor"), VENDOR).unwrap();
                fs::remove_file(node.class_dir.join("device")).unwrap();
                symlink(&hid, node.class_dir.join("device")).unwrap();
            }),
            ("the bootloader", |sys, _| {
                fs::write(sys.usb("3-2").join("idProduct"), "004b\n").unwrap();
            }),
            ("another product", |sys, _| {
                fs::write(sys.usb("3-2").join("idProduct"), "0099\n").unwrap();
            }),
            ("no product id", |sys, _| {
                fs::remove_file(sys.usb("3-2").join("idProduct")).unwrap();
            }),
            ("another descriptor", |_, node| {
                let hid = fs::canonicalize(node.class_dir.join("device")).unwrap();
                fs::write(hid.join("report_descriptor"), KEYBOARD).unwrap();
            }),
            ("no device number", |_, node| {
                fs::remove_file(node.class_dir.join("dev")).unwrap();
            }),
        ];
        for (what, change) in changes {
            let sys = FakeSys::new();
            let (node, mut hid) = bound(&sys);
            change(&sys, &node);
            match send(&mut hid) {
                Err(TransportError::Refused(e)) => {
                    assert!(e.contains("no longer the control node"), "{what}: {e}")
                }
                other => panic!("{what}: {other:?}"),
            }
            assert_eq!(fs::read(&node.dev_path).unwrap(), b"", "{what}");
        }
    }

    #[test]
    fn a_missing_class_folder_finds_nothing() {
        let roots = SysRoots {
            hidraw_class: PathBuf::from("/nonexistent/norse-voice/hidraw"),
            dev: PathBuf::from("/nonexistent/norse-voice/dev"),
        };
        assert!(find(&roots, "3-2").is_empty());
    }

    fn pair() -> (Hidraw, UnixDatagram) {
        let (ours, theirs) = UnixDatagram::pair().unwrap();
        let file = File::from(std::os::fd::OwnedFd::from(ours));
        let descriptor = ReportDescriptor::parse(VENDOR).unwrap();
        (Hidraw::from_file(file, descriptor), theirs)
    }

    #[test]
    fn sends_one_report_per_write_and_reads_one_per_read() {
        let (mut hid, device) = pair();
        let report = CheckedReport::new(vec![0x10, 1, 2, 3]).unwrap();
        hid.send_output(&report).unwrap();
        let mut buf = [0u8; 64];
        let n = device.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], [0x10, 1, 2, 3]);

        device.send(&[0x11, 9, 8]).unwrap();
        assert_eq!(
            hid.read_input(Duration::from_secs(1)).unwrap(),
            [0x11, 9, 8]
        );
        assert_eq!(
            hid.read_input(Duration::from_millis(20)),
            Err(TransportError::Timeout)
        );
    }

    #[test]
    fn refuses_reports_the_device_does_not_declare() {
        let (mut hid, device) = pair();
        device.set_nonblocking(true).unwrap();
        // Report 0x11 is an input report only; 0x10 is six bytes long.
        let wrong_way = CheckedReport::new(vec![0x11, 0]).unwrap();
        let too_long = CheckedReport::new(vec![0x10, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        assert!(matches!(
            hid.send_output(&wrong_way),
            Err(TransportError::Refused(_))
        ));
        assert!(matches!(
            hid.send_output(&too_long),
            Err(TransportError::Refused(_))
        ));
        let mut buf = [0u8; 64];
        assert!(device.recv(&mut buf).is_err(), "nothing reached the device");
    }
}
