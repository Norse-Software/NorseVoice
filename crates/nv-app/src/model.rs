//! Small pure rules shared by the window, the mini window and the tray: which parameter is "the
//! gain", gain steps, which profile to show, and how a value reads.

use crate::widgets::Range;
use nv_core::{Capability, ParamKind, Value};
use nv_ipc::{DeviceSummary, ParamState};

/// The device to show first: the first controllable one, else the first one.
pub fn first_device(devices: &[DeviceSummary]) -> Option<String> {
    devices
        .iter()
        .find(|d| d.controllable)
        .or_else(|| devices.first())
        .map(|d| d.id.clone())
}

/// The gain a quick control moves: input gain, or the output gain on a receiver that has no input
/// gain. Only when the sentinel allows it on this device.
pub fn gain_param<'a>(dev: &DeviceSummary, params: &'a [ParamState]) -> Option<&'a ParamState> {
    [Capability::InputGain, Capability::OutputGain]
        .into_iter()
        .filter(|c| dev.allowed.contains(c))
        .find_map(|c| {
            params
                .iter()
                .find(|p| p.capability == c && matches!(p.kind, ParamKind::Range { .. }))
        })
}

/// The mute switch, when the sentinel allows it on this device.
pub fn mute_param<'a>(dev: &DeviceSummary, params: &'a [ParamState]) -> Option<&'a ParamState> {
    if !dev.allowed.contains(&Capability::Mute) {
        return None;
    }
    params
        .iter()
        .find(|p| p.capability == Capability::Mute && p.kind == ParamKind::Toggle)
}

/// True when a [`nv_ipc::Event::DeviceChanged`] about the shown device means its settings must be
/// fetched again: it became controllable or stopped being so (for example a receiver whose HID
/// interface showed up a moment after the USB device, and was bound then), or its allowed list
/// changed. Otherwise the settings shown are still right.
pub fn changed_needs_reload(old: Option<&DeviceSummary>, new: &DeviceSummary) -> bool {
    old.is_none_or(|o| o.controllable != new.controllable || o.allowed != new.allowed)
}

/// True when the device is muted now.
pub fn is_muted(p: Option<&ParamState>) -> bool {
    p.is_some_and(|p| p.value == Some(Value::Bool(true)))
}

/// True when the user may change `p` now.
pub fn can_change(p: &ParamState) -> bool {
    p.writable && p.value.is_some()
}

/// The value `delta` away from the current one, kept in range and on the step grid. `None` when the
/// setting may not be changed, its value is unknown, or the step would not change anything (at the
/// end of the range).
pub fn gain_step(p: &ParamState, delta: f32) -> Option<f32> {
    let ParamKind::Range { min, max, step, .. } = p.kind else {
        return None;
    };
    let Some(Value::Number(v)) = p.value else {
        return None;
    };
    if !p.writable {
        return None;
    }
    let next = Range { min, max, step }.snap(v + delta);
    ((next - v).abs() > f32::EPSILON).then_some(next)
}

/// Which profile to show for a device, and whether it was edited since. The service's answer wins;
/// `local` (what this program applied or saved in this session, and whether it changed something
/// since) is only used when the service does not say.
pub fn shown_profile(dev: &DeviceSummary, local: Option<(&str, bool)>) -> (Option<String>, bool) {
    match (&dev.profile, local) {
        (Some(p), _) => (Some(p.clone()), dev.edited),
        (None, Some((name, edited))) => (Some(name.to_owned()), edited),
        (None, None) => (None, false),
    }
}

/// A value as words: choice names (never their index), "On"/"Off", or the number with its unit.
pub fn value_text(p: &ParamState) -> String {
    match (p.value, p.kind) {
        (None, _) if p.absent.is_some() => "Not available".into(),
        (None, _) => "Unknown".into(),
        (Some(Value::Bool(true)), _) => "On".into(),
        (Some(Value::Bool(false)), _) => "Off".into(),
        (Some(Value::Choice(i)), _) => p
            .choices
            .get(usize::from(i))
            .cloned()
            .unwrap_or_else(|| "Unknown".into()),
        (Some(Value::Number(n)), ParamKind::Range { step, unit, .. }) => {
            format_number(n, step, unit.suffix())
        }
        (Some(Value::Number(n)), _) => format_number(n, 1.0, ""),
    }
}

/// A number with as many decimals as the step needs, and its unit.
pub fn format_number(n: f32, step: f32, suffix: &str) -> String {
    let decimals = if step >= 1.0 || step <= 0.0 {
        0
    } else if step >= 0.1 {
        1
    } else {
        2
    };
    format!("{n:.decimals$}{suffix}")
}

#[cfg(test)]
mod reload_tests {
    use super::fixtures::device;
    use super::*;
    use nv_drivers::models::WIRELESS_MICRO;

    #[test]
    fn a_late_bind_reloads_the_settings_and_a_profile_change_does_not() {
        let mut seen = device(&WIRELESS_MICRO);
        seen.controllable = false;
        let bound = device(&WIRELESS_MICRO);
        assert!(
            changed_needs_reload(Some(&seen), &bound),
            "seen, then bound"
        );
        assert!(
            changed_needs_reload(Some(&bound), &seen),
            "bound, then lost"
        );
        assert!(changed_needs_reload(None, &bound));
        let mut edited = bound.clone();
        edited.profile = Some("Interview".into());
        edited.edited = true;
        assert!(
            !changed_needs_reload(Some(&bound), &edited),
            "only the profile changed"
        );
    }
}

#[cfg(test)]
pub mod fixtures {
    //! Devices and parameters for tests, built from the real models.

    use super::*;
    use nv_core::{DeviceModel, Verification};

    /// A summary of a simulated device of `model` with everything allowed.
    pub fn device(model: &DeviceModel) -> DeviceSummary {
        DeviceSummary {
            id: format!("sim-{}", model.key),
            model: model.key.into(),
            name: model.name.into(),
            firmware: None,
            simulated: true,
            controllable: true,
            allowed: model.params.iter().map(|p| p.capability).collect(),
            profile: None,
            edited: false,
            reason: None,
            blocker: None,
            kept: None,
        }
    }

    /// The parameters of `model` at their defaults, all writable.
    pub fn params(model: &DeviceModel) -> Vec<ParamState> {
        model
            .params
            .iter()
            .map(|s| ParamState {
                id: s.id.into(),
                capability: s.capability,
                label: s.label.into(),
                kind: s.kind,
                choices: s.choices.iter().map(|c| (*c).to_owned()).collect(),
                verification: Verification::Unverified,
                value: Some(s.default),
                writable: true,
                absent: None,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::{device, params};
    use super::*;
    use nv_drivers::models::{PODMIC_USB, WIRELESS_MICRO};

    fn set(params: &mut [ParamState], id: &str, v: Value) {
        params.iter_mut().find(|p| p.id == id).unwrap().value = Some(v);
    }

    #[test]
    fn gain_steps_stay_in_range_and_on_the_grid() {
        let dev = device(&PODMIC_USB);
        let mut ps = params(&PODMIC_USB);
        set(&mut ps, "input.gain", Value::Number(40.0));
        let g = gain_param(&dev, &ps).unwrap();
        assert_eq!(g.id, "input.gain");
        assert_eq!(gain_step(g, 3.0), Some(43.0));
        assert_eq!(gain_step(g, -3.0), Some(37.0));
        // Near the top: clamped to the maximum (63 dB), then nothing more.
        set(&mut ps, "input.gain", Value::Number(62.0));
        let g = gain_param(&dev, &ps).unwrap();
        assert_eq!(gain_step(g, 3.0), Some(63.0));
        set(&mut ps, "input.gain", Value::Number(63.0));
        let g = gain_param(&dev, &ps).unwrap();
        assert_eq!(gain_step(g, 3.0), None);
        assert_eq!(gain_step(g, -1.0), Some(62.0));
        // At the bottom (22 dB).
        set(&mut ps, "input.gain", Value::Number(22.0));
        let g = gain_param(&dev, &ps).unwrap();
        assert_eq!(gain_step(g, -3.0), None);
        // Off the 0.5 grid: snapped.
        set(&mut ps, "input.gain", Value::Number(40.2));
        let g = gain_param(&dev, &ps).unwrap();
        assert_eq!(gain_step(g, 1.0), Some(41.0));
    }

    #[test]
    fn no_gain_step_when_it_may_not_be_changed() {
        let dev = device(&PODMIC_USB);
        let mut ps = params(&PODMIC_USB);
        ps.iter_mut().for_each(|p| p.writable = false);
        assert_eq!(gain_step(gain_param(&dev, &ps).unwrap(), 1.0), None);
        let mut ps = params(&PODMIC_USB);
        ps.iter_mut().for_each(|p| p.value = None);
        assert_eq!(gain_step(gain_param(&dev, &ps).unwrap(), 1.0), None);
        // Not allowed by the sentinel: no gain control at all.
        let mut dev = device(&PODMIC_USB);
        dev.allowed.retain(|c| *c != Capability::InputGain);
        assert!(gain_param(&dev, &params(&PODMIC_USB)).is_none());
    }

    #[test]
    fn the_receiver_uses_its_output_gain_and_has_no_mute() {
        let dev = device(&WIRELESS_MICRO);
        let ps = params(&WIRELESS_MICRO);
        if let Some(g) = gain_param(&dev, &ps) {
            assert_eq!(g.capability, Capability::OutputGain);
        }
        if !WIRELESS_MICRO
            .params
            .iter()
            .any(|p| p.capability == Capability::Mute)
        {
            assert!(mute_param(&dev, &ps).is_none());
        }
    }

    #[test]
    fn the_service_profile_wins_over_local_tracking() {
        let mut dev = device(&PODMIC_USB);
        assert_eq!(shown_profile(&dev, None), (None, false));
        assert_eq!(
            shown_profile(&dev, Some(("Mine", true))),
            (Some("Mine".into()), true)
        );
        dev.profile = Some("Podcast voice".into());
        assert_eq!(
            shown_profile(&dev, Some(("Mine", true))),
            (Some("Podcast voice".into()), false)
        );
        dev.edited = true;
        assert_eq!(
            shown_profile(&dev, None),
            (Some("Podcast voice".into()), true)
        );
    }

    #[test]
    fn choices_read_as_names_never_numbers() {
        let mut ps = params(&PODMIC_USB);
        set(&mut ps, "processing.mode", Value::Choice(2));
        let p = ps.iter().find(|p| p.id == "processing.mode").unwrap();
        assert_eq!(value_text(p), "Advanced");
        let mut odd = p.clone();
        odd.value = Some(Value::Choice(9));
        assert_eq!(value_text(&odd), "Unknown");
        let g = ps.iter().find(|p| p.id == "input.gain").unwrap();
        assert_eq!(value_text(g), "40 dB", "whole dB steps");
        let m = ps.iter().find(|p| p.id == "input.mute").unwrap();
        assert_eq!(value_text(m), "Off");
    }

    #[test]
    fn numbers_show_the_decimals_their_step_needs() {
        assert_eq!(format_number(40.0, 0.5, " dB"), "40.0 dB");
        assert_eq!(format_number(2500.0, 10.0, " Hz"), "2500 Hz");
        assert_eq!(format_number(2.5, 0.1, ":1"), "2.5:1");
    }
}
