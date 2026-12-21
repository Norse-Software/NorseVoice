//! The soundboard's keys, from the person's keymap (SB5, D17.27; `nv-keys` group `SOUNDBOARD`):
//! play pads 1 to 16 of the shown bank, stop all, mute, duck, headphones only, and the banks.
//! Every soundboard action is global in `nv-keys`, so the app asks here on every tab after the tab
//! has taken its own keys (the studio first), in the state of that tab; the own window asks in
//! [`StudioState::Soundboard`]. A Hold pad started by a key plays until that key is let go.

use super::state::{Held, LevelChange, SbAction, SoundboardView};
use crate::studio::keymap::{self, Keys};
use eframe::egui::{self, Event, InputState};
use nv_ipc::SoundboardPlayMode;
use nv_keys::{Action, KeyCombo, StudioState};

/// The keys "Play soundboard pad 1" to 16, by slot.
pub const SLOT_KEYS: [Action; 16] = [
    Action::SoundboardSlot1,
    Action::SoundboardSlot2,
    Action::SoundboardSlot3,
    Action::SoundboardSlot4,
    Action::SoundboardSlot5,
    Action::SoundboardSlot6,
    Action::SoundboardSlot7,
    Action::SoundboardSlot8,
    Action::SoundboardSlot9,
    Action::SoundboardSlot10,
    Action::SoundboardSlot11,
    Action::SoundboardSlot12,
    Action::SoundboardSlot13,
    Action::SoundboardSlot14,
    Action::SoundboardSlot15,
    Action::SoundboardSlot16,
];

/// The keys "Select soundboard bank 1" to 8, by position.
pub const BANK_KEYS: [Action; 8] = [
    Action::SoundboardBank1,
    Action::SoundboardBank2,
    Action::SoundboardBank3,
    Action::SoundboardBank4,
    Action::SoundboardBank5,
    Action::SoundboardBank6,
    Action::SoundboardBank7,
    Action::SoundboardBank8,
];

/// Whether `action` is one of the soundboard's (the ones this tab makes work, and the pad row's
/// on/off, which the studio makes work: `crate::studio::padrow`; here it has no effect).
pub fn is_soundboard(action: Action) -> bool {
    SLOT_KEYS.contains(&action)
        || BANK_KEYS.contains(&action)
        || matches!(
            action,
            Action::SoundboardStopAll
                | Action::SoundboardToggleMute
                | Action::SoundboardDuck
                | Action::SoundboardCueOnly
                | Action::SoundboardBankPrev
                | Action::SoundboardBankNext
                | Action::SoundboardPadRow
        )
}

/// The keys of pad `slot` (0-based) as the person set them: "F13", or `None` when the slot has
/// no key action or no key.
pub fn slot_key_text(keys: &Keys, slot: u8) -> Option<String> {
    let action = *SLOT_KEYS.get(usize::from(slot))?;
    let combos = keys.map.keys_for(action);
    (!combos.is_empty()).then(|| {
        combos
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" or ")
    })
}

/// A tip for the Keys tab about pads that cannot be played from the keyboard, or `None` when
/// every pad has a key and the keys are ones most keyboards have. F13 to F24 are the default
/// keys (D29) and few keyboards have them.
pub fn pad_key_tip(map: &nv_keys::Keymap) -> Option<String> {
    let far = |c: &KeyCombo| {
        matches!(
            c.key,
            nv_keys::Key::F13
                | nv_keys::Key::F14
                | nv_keys::Key::F15
                | nv_keys::Key::F16
                | nv_keys::Key::F17
                | nv_keys::Key::F18
                | nv_keys::Key::F19
                | nv_keys::Key::F20
                | nv_keys::Key::F21
                | nv_keys::Key::F22
                | nv_keys::Key::F23
                | nv_keys::Key::F24
        )
    };
    let mut unkeyed = Vec::new();
    let mut reachable = 0;
    for (i, a) in SLOT_KEYS.iter().enumerate() {
        let keys = map.keys_for(*a);
        if keys.is_empty() {
            unkeyed.push(i + 1);
        } else if keys.iter().any(|c| !far(c)) {
            reachable += 1;
        }
    }
    if unkeyed.is_empty() && reachable == SLOT_KEYS.len() {
        return None;
    }
    let mut parts = Vec::new();
    if !unkeyed.is_empty() {
        parts.push(format!(
            "{} {} {} no key.",
            if unkeyed.len() == 1 { "Pad" } else { "Pads" },
            ranges(&unkeyed),
            if unkeyed.len() == 1 { "has" } else { "have" }
        ));
    }
    if reachable < SLOT_KEYS.len() - unkeyed.len() {
        parts.push("Most keyboards have no F13 to F24.".to_owned());
    }
    parts.push(
        "Choose the \"Numpad pads\" keymap above for the number keys, or give a pad any key here. You can always click a pad."
            .to_owned(),
    );
    Some(parts.join(" "))
}

/// `1, 2, 3, 5` as "1 to 3 and 5".
fn ranges(slots: &[usize]) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < slots.len() {
        let mut j = i;
        while j + 1 < slots.len() && slots[j + 1] == slots[j] + 1 {
            j += 1;
        }
        out.push(if j > i + 1 {
            format!("{} to {}", slots[i], slots[j])
        } else if j == i + 1 {
            format!("{} and {}", slots[i], slots[j])
        } else {
            slots[i].to_string()
        });
        i = j + 1;
    }
    out.join(", ")
}

/// What `action` does on the view now: empty when there is nothing to do (no pad in that slot,
/// no such bank), and then the key is left to the rest of the window.
pub fn effect(action: Action, view: &SoundboardView, now: f64) -> Vec<SbAction> {
    if let Some(slot) = SLOT_KEYS.iter().position(|a| *a == action) {
        return view
            .pad_at(slot as u8)
            .map(|p| vec![view.trigger(p, now)])
            .unwrap_or_default();
    }
    let level = |l: LevelChange| vec![SbAction::Level(l)];
    let st = &view.status;
    let banks = &view.banks;
    let shown = view
        .shown_bank()
        .and_then(|b| banks.iter().position(|x| x.id == b.id));
    let select = |i: usize| {
        banks
            .get(i)
            .filter(|_| Some(i) != shown)
            .map(|b| vec![SbAction::SelectBank(b.id.clone())])
            .unwrap_or_default()
    };
    if let Some(i) = BANK_KEYS.iter().position(|a| *a == action) {
        return select(i);
    }
    match action {
        // A held voice effect pad is put back by Stop all too.
        Action::SoundboardStopAll if view.any_playing(now) || view.held.is_some() => {
            vec![SbAction::StopAll]
        }
        Action::SoundboardToggleMute => level(LevelChange {
            mute: Some(!st.mute),
            ..LevelChange::default()
        }),
        Action::SoundboardDuck => level(LevelChange {
            duck: Some(!st.duck),
            ..LevelChange::default()
        }),
        Action::SoundboardCueOnly => level(LevelChange {
            cue_only: Some(!st.cue_only),
            ..LevelChange::default()
        }),
        Action::SoundboardBankPrev | Action::SoundboardBankNext if banks.len() > 1 => {
            let n = banks.len();
            let at = shown.unwrap_or(0);
            let to = if action == Action::SoundboardBankNext {
                (at + 1) % n
            } else {
                (at + n - 1) % n
            };
            vec![SbAction::SelectBank(banks[to].id.clone())]
        }
        _ => Vec::new(),
    }
}

/// A soundboard key is pressed this frame (to read the banks before [`take`] on a tab that has
/// not read them).
pub fn pressed(input: &InputState, keys: &Keys, state: StudioState) -> bool {
    !keys.editor.is_open()
        && input.events.iter().any(|ev| match ev {
            Event::Key {
                key,
                pressed: true,
                repeat: false,
                modifiers,
                ..
            } => keymap::combo_of(*key, *modifiers)
                .and_then(|c| keys.map.resolve(state, c))
                .is_some_and(is_soundboard),
            _ => false,
        })
}

/// Takes the soundboard's keys from this frame's input in `state` and returns what they ask for.
/// With a widget focused, the arrows and Space or Enter stay with it. A Hold pad started by a key
/// is remembered in `view.held` with that key.
pub fn take(
    input: &mut InputState,
    view: &mut SoundboardView,
    keys: &Keys,
    state: StudioState,
    focused: bool,
    now: f64,
) -> Vec<SbAction> {
    // The egui key of each press, so a Hold pad knows which key holds it.
    let presses: Vec<(KeyCombo, egui::Key)> = input
        .events
        .iter()
        .filter_map(|ev| match ev {
            Event::Key {
                key,
                pressed: true,
                repeat: false,
                modifiers,
                ..
            } => keymap::combo_of(*key, *modifiers).map(|c| (c, *key)),
            _ => None,
        })
        .collect();
    let hits = keys.take(input, state, |a, combo| {
        is_soundboard(a)
            && !(focused && (keymap::is_arrow(combo) || keymap::is_activate(combo)))
            && !effect(a, view, now).is_empty()
    });
    let mut out = Vec::new();
    for a in hits {
        for e in effect(a, view, now) {
            if let SbAction::Play { pad_id, .. } = &e
                && view
                    .pad(pad_id)
                    .is_some_and(|p| p.mode == SoundboardPlayMode::Hold)
            {
                let key = presses
                    .iter()
                    .find(|(c, _)| keys.map.keys_for(a).contains(c))
                    .map(|(_, k)| *k);
                view.held = key.map(|k| Held {
                    pad_id: pad_id.clone(),
                    key: Some(k),
                    viewport: input.raw.viewport_id,
                });
            }
            out.push(e);
        }
    }
    // A Hold pad stops when its key or the pointer is let go (in the window it is held in), and
    // when the window loses the keyboard: a key-up or a button-up that happens while another
    // window has the focus is never seen here, and a voice effect would stay on.
    if let Some(h) = &view.held
        && h.viewport == input.raw.viewport_id
    {
        let let_go = !input.focused
            || match h.key {
                Some(k) => !input.key_down(k),
                None => !input.pointer.any_down(),
            };
        if let_go {
            out.push(SbAction::Stop(h.pad_id.clone()));
            view.held = None;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_keys::{Key, Keymap, Preset};

    #[test]
    fn there_is_a_key_action_for_every_pad_of_the_grid() {
        assert_eq!(SLOT_KEYS.len(), 16);
        assert!(SLOT_KEYS.iter().all(|a| is_soundboard(*a)));
        let mut keys = Keys::default();
        keys.set_map(Keymap::from_preset(Preset::NumpadPads));
        assert_eq!(slot_key_text(&keys, 0).as_deref(), Some("1"));
        assert_eq!(slot_key_text(&keys, 9).as_deref(), Some("0"));
        assert_eq!(slot_key_text(&keys, 15), None);
    }

    #[test]
    fn the_tip_names_pads_without_a_key_and_points_to_numpad_pads() {
        // Default keys: F13 to F24 on pads 1 to 12, nothing on 13 to 16.
        let tip = pad_key_tip(&Keymap::default()).unwrap();
        assert!(tip.contains("Pads 13 to 16 have no key."), "{tip}");
        assert!(tip.contains("no F13 to F24"), "{tip}");
        assert!(tip.contains("Numpad pads"), "{tip}");
        // Numpad pads: ten pads on the number keys, 11 and 12 on F23/F24, 13 to 16 without.
        let tip = pad_key_tip(&Keymap::from_preset(Preset::NumpadPads)).unwrap();
        assert!(tip.contains("Pads 13 to 16 have no key."), "{tip}");
        // Every pad keyed with a key most keyboards have: no tip.
        let mut map = Keymap::from_preset(Preset::NumpadPads);
        let keys = [
            Key::A,
            Key::B,
            Key::C,
            Key::D,
            Key::E,
            Key::F,
            Key::G,
            Key::H,
            Key::I,
            Key::J,
            Key::K,
            Key::L,
            Key::N,
            Key::O,
            Key::Q,
            Key::U,
        ];
        for (a, k) in SLOT_KEYS.iter().zip(keys) {
            map.set_keys(*a, vec![KeyCombo::ctrl_alt(k)]).unwrap();
        }
        assert_eq!(pad_key_tip(&map), None);
    }

    #[test]
    fn one_pad_without_a_key_reads_in_the_singular() {
        let mut map = Keymap::from_preset(Preset::NumpadPads);
        let letters = [
            Key::A,
            Key::B,
            Key::C,
            Key::D,
            Key::E,
            Key::F,
            Key::G,
            Key::H,
            Key::I,
            Key::J,
            Key::K,
            Key::L,
            Key::N,
            Key::O,
            Key::Q,
            Key::U,
        ];
        for (a, k) in SLOT_KEYS.iter().zip(letters) {
            map.set_keys(*a, vec![KeyCombo::ctrl_alt(k)]).unwrap();
        }
        map.set_keys(SLOT_KEYS[12], vec![]).unwrap();
        let tip = pad_key_tip(&map).unwrap();
        assert!(tip.contains("Pad 13 has no key."), "{tip}");
        assert!(!tip.contains("F13 to F24"), "{tip}");
    }

    #[test]
    fn ranges_are_written_short() {
        assert_eq!(ranges(&[13, 14, 15, 16]), "13 to 16");
        assert_eq!(ranges(&[1, 2]), "1 and 2");
        assert_eq!(ranges(&[1, 3, 4, 5, 9]), "1, 3 to 5, 9");
    }
}
