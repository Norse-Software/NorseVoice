//! The NT-USB+ harvest plan as data (D17.49): the coverage table and the sessions, in the same
//! form as the PodMic USB's ([`crate::podmic`]) so `coverage` and the Windows capture script
//! (`tools/windows/podmic-capture.ps1 -Device ntusbplus`) serve both microphones.
//!
//! What the table holds is what RØDE's companion apps offer for this microphone (gain, a
//! high-pass filter at two corner frequencies, noise gate, compressor and the two APHEX
//! processors), plus the two dials on its body and the headphone level, which on Linux is a sound
//! card control. If Central shows more for a processor than on and off, the operator notes it
//! and takes screenshots; the table grows from what the captures show, never from a guess.
//!
//! The captures of 20 Dec 2026 (firmware 1.0.9, our NT-USB+ protocol notes) gave the
//! high-pass filter as Off, 75 Hz and 100 Hz, showed that Central has no monitor mix (W10), and
//! that Central does not poll this microphone: it reads once when it opens, then is silent.

use crate::podmic::{DESC, Expect, NONE, Plan, READS, Session, Setting, SettingKind, WRITES, s, w};
use SettingKind::{Audio, Choice, Event, Slider, Toggle};

/// The coverage table, in the order the sessions take it. Keys are the model's parameter ids
/// (`nv_drivers::models::NT_USB_PLUS`) and event ids; `monitor.mix` stays so W10's logs still
/// count, though the model no longer has it (Central has none).
pub const SETTINGS: &[Setting] = &[
    s("Gain", "input.gain", Slider, &["W5"]),
    s(
        "High-pass Off/75 Hz/100 Hz",
        "hpf.mode",
        Choice,
        &["W4", "W11"],
    ),
    s("Noise gate on/off", "gate.enabled", Toggle, &["W6", "W11"]),
    s("Compressor on/off", "comp.enabled", Toggle, &["W7", "W11"]),
    s(
        "Aural Exciter on/off",
        "exciter.enabled",
        Toggle,
        &["W8", "W11"],
    ),
    s("Big Bottom on/off", "bass.enabled", Toggle, &["W9", "W11"]),
    s("Monitor mix", "monitor.mix", Slider, &["W10"]),
    s("Top dial", "dial.top", Event, &["L4", "W10"]),
    s("Bottom dial", "dial.bottom", Event, &["L4", "W10"]),
    s("Headphone level", "headphone.level", Audio, &["L2"]),
];

/// All sessions in plan order. The Linux session L comes first, on the factory firmware (D17.49).
pub const SESSIONS: &[Session] = &[
    w("L1", 0, "plug in on Linux, descriptors", DESC),
    w("L2", 0, "sound card controls, system volume", WRITES),
    w("L3", 0, "formats, silence and voice sample", NONE),
    w(
        "L4",
        0,
        "listen on the HID node, both dials",
        Expect {
            no_hid_writes: true,
            ..NONE
        },
    ),
    w(
        "L5",
        0,
        "norse-voiced starts: zero HID writes",
        Expect {
            no_hid_writes: true,
            ..NONE
        },
    ),
    w("L6", 0, "30 min of sound in and out", NONE),
    w("W1", 1, "plug in, Central closed", DESC),
    w(
        "W2",
        1,
        "open Central",
        Expect {
            descriptors: true,
            ..READS
        },
    ),
    // No HID traffic: Central reads once when it opens (W2) and never polls the NT-USB+.
    w("W3", 1, "idle 60 s, close Central", NONE),
    w("W4", 1, "high-pass Off, 75 Hz, 100 Hz", WRITES),
    w("W5", 1, "gain sweep", WRITES),
    w("W6", 2, "noise gate on/off", WRITES),
    w("W7", 2, "compressor on/off", WRITES),
    w("W8", 2, "Aural Exciter on/off", WRITES),
    w("W9", 2, "Big Bottom on/off", WRITES),
    w("W10", 2, "monitor mix and both dials", NONE),
    w("W11", 3, "control: W4 and W6-W9 again", WRITES),
    w("W12", 4, "read back state A", READS),
    w("W13", 4, "read back state B", READS),
    w("W14", 5, "unplug and plug in from state B", READS),
    w("W15", 5, "change a value, unplug after 3 s", WRITES),
    w("W16", 6, "RODE Connect or UNIFY, dials", NONE),
    w("W17", 6, "Central presets", WRITES),
];

/// The NT-USB+'s plan.
pub static PLAN: Plan = Plan {
    device: "ntusbplus",
    name: "NT-USB+",
    doc: "D17.49; the NT-USB+ coverage table",
    settings: SETTINGS,
    sessions: SESSIONS,
    read_back: &["W12", "W13"],
    memory: &["W14", "W15"],
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_setting_names_sessions_of_its_own_plan() {
        for st in SETTINGS {
            assert!(!st.sessions.is_empty(), "{}", st.key);
            for c in st.sessions {
                assert!(PLAN.session(c).is_some(), "{} names {c}", st.key);
            }
        }
        let mut codes: Vec<_> = SESSIONS.iter().map(|s| s.code).collect();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), SESSIONS.len(), "codes are unique");
        // The PodMic's processing modes and tone controls are not this microphone's.
        for k in ["processing.mode", "tone.depth", "input.mute", "wheel.press"] {
            assert!(PLAN.setting(k).is_none(), "{k}");
        }
        assert_eq!(crate::podmic::plan("ntusbplus").unwrap().name, "NT-USB+");
        assert_eq!(crate::podmic::plan("podmicusb").unwrap().name, "PodMic USB");
        assert!(crate::podmic::plan("ntusb").is_none());
    }

    #[test]
    fn the_plan_says_what_the_captures_showed() {
        let hpf = PLAN.setting("hpf.mode").unwrap();
        assert_eq!(hpf.name, "High-pass Off/75 Hz/100 Hz");
        // The PodMic USB polls while Central is open; the NT-USB+ does not.
        let w3 = PLAN.session("W3").unwrap();
        assert!(
            !w3.expect.hid_writes && !w3.expect.answers,
            "{:?}",
            w3.expect
        );
        let podmic_w3 = crate::podmic::plan("podmicusb")
            .unwrap()
            .session("W3")
            .unwrap();
        assert!(podmic_w3.expect.hid_writes);
    }
}
