//! In-memory keymap table, lookup, search, warnings, and per-state collision detection.

use crate::action::{Action, ActionGroup, StateSet, StudioState};
use crate::key::{KeyCombo, is_reserved};
use crate::preset::Preset;
use std::collections::BTreeMap;
use std::fmt;

/// A conflict between two actions bound to the same [`KeyCombo`] in overlapping [`StudioState`]s.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Collision {
    pub key: KeyCombo,
    pub requested: Action,
    pub existing: Action,
    pub overlapping_states: StateSet,
}

impl fmt::Display for Collision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} already means {:?} ({}) and conflicts with {:?} in: {}",
            self.key,
            self.existing.name(),
            self.existing.id(),
            self.requested.name(),
            self.overlapping_states.label()
        )
    }
}

/// Informational note when the same key is already bound to another action in a *disjoint* state
/// (for example `Space` is `Play or stop` when not recording).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisjointUse {
    pub key: KeyCombo,
    pub action: Action,
    pub states: StateSet,
}

impl fmt::Display for DisjointUse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Also: {} ({})", self.action.name(), self.states.label())
    }
}

/// Result of checking whether `key` can be bound to `action` without modifying the keymap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BindCheck {
    pub action: Action,
    pub key: KeyCombo,
    pub reserved: Option<&'static str>,
    pub collisions: Vec<Collision>,
    pub disjoint_uses: Vec<DisjointUse>,
}

impl BindCheck {
    /// Returns `true` when `key` is neither reserved nor colliding in any overlapping state.
    pub fn is_clean(&self) -> bool {
        self.reserved.is_none() && self.collisions.is_empty()
    }
}

/// Why binding a key failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BindError {
    /// Key is reserved for focus or quitting the app.
    Reserved { key: KeyCombo, reason: &'static str },
    /// Key conflicts with one or more existing bindings in overlapping states.
    Collision(Vec<Collision>),
}

impl fmt::Display for BindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Reserved { key, reason } => write!(f, "{key} is reserved: {reason}"),
            Self::Collision(list) => {
                let msgs: Vec<String> = list.iter().map(ToString::to_string).collect();
                f.write_str(&msgs.join("; "))
            }
        }
    }
}

impl std::error::Error for BindError {}

/// Non-blocking warning about important actions left without a shortcut.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeymapWarning {
    pub action: Action,
    pub message: String,
}

/// Complete, mutable keymap table mapping every [`Action`] to zero or more [`KeyCombo`]s.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Keymap {
    base: Preset,
    bindings: BTreeMap<Action, Vec<KeyCombo>>,
}

impl Default for Keymap {
    fn default() -> Self {
        Self::from_preset(Preset::NorseVoice)
    }
}

impl Keymap {
    /// Builds a keymap initialized from a built-in [`Preset`].
    pub fn from_preset(preset: Preset) -> Self {
        let mut bindings = BTreeMap::new();
        for action in Action::ALL {
            bindings.insert(action, preset.bindings_for(action));
        }
        Self {
            base: preset,
            bindings,
        }
    }

    /// The built-in preset this keymap is based on.
    pub const fn base(&self) -> Preset {
        self.base
    }

    /// Returns `true` if any action's bindings differ from [`Self::base`].
    pub fn is_modified(&self) -> bool {
        Action::ALL
            .into_iter()
            .any(|action| self.keys_for(action) != self.base.bindings_for(action).as_slice())
    }

    /// Display name for the preset dropdown (appends `" (changed)"` when modified).
    pub fn display_name(&self) -> String {
        if self.is_modified() {
            format!("{} (changed)", self.base.name())
        } else {
            self.base.name().to_owned()
        }
    }

    /// Keys bound to `action` in order.
    pub fn keys_for(&self, action: Action) -> &[KeyCombo] {
        self.bindings.get(&action).map_or(&[], Vec::as_slice)
    }

    /// Looks up which action triggers when `key` is pressed in `state`.
    pub fn resolve(&self, state: StudioState, key: KeyCombo) -> Option<Action> {
        Action::ALL
            .into_iter()
            .find(|&action| action.states().contains(state) && self.keys_for(action).contains(&key))
    }

    /// Checks reserved status, same-state collisions, and disjoint-state uses for binding `key`
    /// to `action`.
    pub fn check_bind(&self, action: Action, key: KeyCombo) -> BindCheck {
        let reserved = is_reserved(key);
        let mut collisions = Vec::new();
        let mut disjoint_uses = Vec::new();
        let target_states = action.states();

        for other in Action::ALL {
            if other == action {
                continue;
            }
            if !self.keys_for(other).contains(&key) {
                continue;
            }
            let overlap = target_states.intersection(other.states());
            if overlap.is_empty() {
                disjoint_uses.push(DisjointUse {
                    key,
                    action: other,
                    states: other.states(),
                });
            } else {
                collisions.push(Collision {
                    key,
                    requested: action,
                    existing: other,
                    overlapping_states: overlap,
                });
            }
        }

        BindCheck {
            action,
            key,
            reserved,
            collisions,
            disjoint_uses,
        }
    }

    /// Adds `key` to `action` if it is neither reserved nor colliding in any overlapping state.
    pub fn add_key(&mut self, action: Action, key: KeyCombo) -> Result<(), BindError> {
        let check = self.check_bind(action, key);
        if let Some(reason) = check.reserved {
            return Err(BindError::Reserved { key, reason });
        }
        if !check.collisions.is_empty() {
            return Err(BindError::Collision(check.collisions));
        }
        let list = self.bindings.entry(action).or_default();
        if !list.contains(&key) {
            list.push(key);
        }
        Ok(())
    }

    /// Binds `key` to `action`, removing `key` from any colliding actions in overlapping states.
    ///
    /// Returns the actions from which `key` was removed. Reserved keys are still rejected.
    pub fn bind_replacing(
        &mut self,
        action: Action,
        key: KeyCombo,
    ) -> Result<Vec<Action>, BindError> {
        let check = self.check_bind(action, key);
        if let Some(reason) = check.reserved {
            return Err(BindError::Reserved { key, reason });
        }
        let mut removed_from = Vec::new();
        for collision in check.collisions {
            if self.remove_key(collision.existing, key) {
                removed_from.push(collision.existing);
            }
        }
        let list = self.bindings.entry(action).or_default();
        if !list.contains(&key) {
            list.push(key);
        }
        Ok(removed_from)
    }

    /// Removes `key` from `action`. Returns `true` if `key` was present.
    pub fn remove_key(&mut self, action: Action, key: KeyCombo) -> bool {
        let Some(list) = self.bindings.get_mut(&action) else {
            return false;
        };
        let before = list.len();
        list.retain(|&k| k != key);
        list.len() != before
    }

    /// Replaces the full key list for `action`, validating reserved keys and collisions.
    pub fn set_keys(&mut self, action: Action, keys: Vec<KeyCombo>) -> Result<(), BindError> {
        let mut deduped = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(reason) = is_reserved(key) {
                return Err(BindError::Reserved { key, reason });
            }
            let check = self.check_bind(action, key);
            if !check.collisions.is_empty() {
                return Err(BindError::Collision(check.collisions));
            }
            if !deduped.contains(&key) {
                deduped.push(key);
            }
        }
        self.bindings.insert(action, deduped);
        Ok(())
    }

    /// Restores a single action's bindings to its [`Self::base`] preset defaults.
    ///
    /// Note: if another action has since taken one of the default keys in an overlapping state,
    /// that collision is returned and the keymap is left unchanged.
    pub fn reset_action(&mut self, action: Action) -> Result<(), BindError> {
        let defaults = self.base.bindings_for(action);
        self.set_keys(action, defaults)
    }

    /// Restores all actions to `preset` (or [`Self::base`] when `None`).
    pub fn reset_all(&mut self, preset: Option<Preset>) {
        let target = preset.unwrap_or(self.base);
        *self = Self::from_preset(target);
    }

    /// Scans the entire keymap for any same-state key collisions.
    pub fn all_collisions(&self) -> Vec<Collision> {
        let mut out = Vec::new();
        for (idx, &a) in Action::ALL.iter().enumerate() {
            let keys_a = self.keys_for(a);
            for &b in &Action::ALL[idx + 1..] {
                let overlap = a.states().intersection(b.states());
                if overlap.is_empty() {
                    continue;
                }
                for &key in keys_a {
                    if self.keys_for(b).contains(&key) {
                        out.push(Collision {
                            key,
                            requested: b,
                            existing: a,
                            overlapping_states: overlap,
                        });
                    }
                }
            }
        }
        out
    }

    /// Non-blocking warnings for important transport actions that have no key bound.
    pub fn warnings(&self) -> Vec<KeymapWarning> {
        const IMPORTANT: [Action; 2] = [Action::TransportStop, Action::TransportPauseResume];
        IMPORTANT
            .into_iter()
            .filter(|&a| self.keys_for(a).is_empty())
            .map(|action| KeymapWarning {
                action,
                message: format!(
                    "{} has no key. You can still use the button and the tray.",
                    action.name()
                ),
            })
            .collect()
    }

    /// Searches actions by case-insensitive substring against action name, id, group, or bound keys.
    pub fn search(&self, query: &str) -> Vec<Action> {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return Action::ALL.to_vec();
        }
        Action::ALL
            .into_iter()
            .filter(|&action| {
                let info = action.info();
                info.name.to_ascii_lowercase().contains(&q)
                    || info.id.to_ascii_lowercase().contains(&q)
                    || info.group.label().to_ascii_lowercase().contains(&q)
                    || self
                        .keys_for(action)
                        .iter()
                        .any(|k| k.to_string().to_ascii_lowercase().contains(&q))
            })
            .collect()
    }

    /// Returns every action belonging to `group` in display order.
    pub fn actions_in_group(group: ActionGroup) -> Vec<Action> {
        Action::ALL
            .into_iter()
            .filter(|a| a.group() == group)
            .collect()
    }

    /// Direct mutable insertion used only during lenient import where collisions are reported.
    pub(crate) fn set_keys_unchecked(&mut self, action: Action, keys: Vec<KeyCombo>) {
        let mut deduped = Vec::with_capacity(keys.len());
        for key in keys {
            if !deduped.contains(&key) {
                deduped.push(key);
            }
        }
        self.bindings.insert(action, deduped);
    }
}
