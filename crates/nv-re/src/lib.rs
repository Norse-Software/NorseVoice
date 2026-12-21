//! Offline analysis of USB captures (USBPcap and Linux usbmon in pcapng) for protocol research.
//!
//! This crate only reads files. It never talks to a USB device.

pub mod analysis;
pub mod capture;
pub mod coverage;
pub mod model;
pub mod ntusbplus;
pub mod pairs;
pub mod podmic;
pub mod values;
