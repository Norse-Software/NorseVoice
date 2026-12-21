//! Read-only detection of devices on the USB bus, through sysfs.
//!
//! Only reads `idVendor`, `idProduct` and `bcdDevice` under `/sys/bus/usb/devices`; it never opens a
//! device, so it is safe while the hardware is unverified. Serial numbers are never read (CONTRIBUTING.md,
//! section 1).

use crate::models;
use nv_core::DeviceModel;
use std::fs;
use std::path::Path;

/// A device seen on the bus.
#[derive(Clone, Debug, PartialEq)]
pub struct Seen {
    /// The sysfs name (bus and port path, for example `3-2`).
    pub port: String,
    /// USB vendor id.
    pub vendor: u16,
    /// USB product id.
    pub product: u16,
    /// Firmware as `major.minor.patch`, from `bcdDevice`.
    pub firmware: String,
    /// The model, when it is one we know.
    pub model: Option<&'static DeviceModel>,
}

/// Scans the USB bus for devices from vendors we support.
pub fn scan() -> Vec<Seen> {
    scan_in(Path::new("/sys/bus/usb/devices"))
}

/// Scans a sysfs-like folder (tests use a fake one).
pub fn scan_in(root: &Path) -> Vec<Seen> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut seen: Vec<Seen> = entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let dir = e.path();
            let vendor = read_hex(&dir.join("idVendor"))?;
            if vendor != models::RODE_VENDOR {
                return None;
            }
            let product = read_hex(&dir.join("idProduct"))?;
            let bcd = read_hex(&dir.join("bcdDevice")).unwrap_or(0);
            Some(Seen {
                port: e.file_name().to_string_lossy().into_owned(),
                vendor,
                product,
                firmware: bcd_version(bcd),
                model: models::by_usb(vendor, product),
            })
        })
        .collect();
    seen.sort_by(|a, b| a.port.cmp(&b.port));
    seen
}

pub(crate) fn read_hex(path: &Path) -> Option<u16> {
    u16::from_str_radix(fs::read_to_string(path).ok()?.trim(), 16).ok()
}

/// `bcdDevice` as `major.minor.patch`: `0x0119` is `1.1.9`.
pub fn bcd_version(bcd: u16) -> String {
    format!("{}.{}.{}", bcd >> 8, (bcd >> 4) & 0xF, bcd & 0xF)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_a_podmic_and_ignores_other_vendors() {
        let root = std::env::temp_dir().join(format!("nv-detect-{}", std::process::id()));
        let dev = |name: &str, v: &str, p: &str, bcd: &str| {
            let d = root.join(name);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("idVendor"), v).unwrap();
            fs::write(d.join("idProduct"), p).unwrap();
            fs::write(d.join("bcdDevice"), bcd).unwrap();
        };
        dev("3-2", "19f7\n", "004a\n", "0119\n");
        dev("1-1", "046d\n", "c52b\n", "1200\n");
        let seen = scan_in(&root);
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].firmware, "1.1.9");
        assert_eq!(seen[0].model.map(|m| m.key), Some("podmic-usb"));
    }

    #[test]
    fn finds_an_nt_usb_plus_by_its_product_id() {
        let root = std::env::temp_dir().join(format!("nv-detect-nt-{}", std::process::id()));
        let d = root.join("3-4");
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("idVendor"), "19f7\n").unwrap();
        fs::write(d.join("idProduct"), "0035\n").unwrap();
        fs::write(d.join("bcdDevice"), "0100\n").unwrap();
        let seen = scan_in(&root);
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].firmware, "1.0.0");
        let model = seen[0].model.unwrap();
        assert_eq!((model.key, model.name), ("nt-usb-plus", "NT-USB+"));
        assert!(
            !model.verified_firmware.contains(&"1.0.0"),
            "1.0.0 is listed, never written"
        );
    }
}
