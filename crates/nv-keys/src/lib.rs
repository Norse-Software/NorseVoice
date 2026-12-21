//! Data-driven keymap table, presets, XDG storage, and per-state collision checks (S4).
//!
//! This crate owns the keyboard and foot-pedal shortcut model for Norse Voice without any UI
//! dependency:
//!
//! - [`Action`] defines all studio, transport, editing, teleprompter, mixer, soundboard, and
//!   navigation actions with stable identifiers, groups, and active [`StateSet`]s.
//! - [`KeyCombo`] represents keyboard shortcuts and foot-pedal keys (`F13`–`F35`, `PageDown`,
//!   `PageUp`, `Space`, etc.) identically.
//! - [`Preset`] provides `"Norse Voice"` (default) and `"Like a DAW"`.
//! - [`Keymap`] validates reserved keys (`Tab`, `Shift+Tab`, `F6`, `Shift+F6`, `Ctrl+Q`), checks
//!   per-state collisions while allowing disjoint states to share keys, supports search, and
//!   resets individual actions or the full table.
//! - [`KeyStore`] persists `keys.toml` atomically under `$XDG_CONFIG_HOME/norse-voice/keys.toml`
//!   (falling back to `$HOME/.config/norse-voice/keys.toml`) and supports import/export.

pub mod action;
pub mod export;
pub mod key;
pub mod keymap;
pub mod preset;
pub mod storage;
pub mod surface;

pub use action::{Action, ActionGroup, ActionInfo, StateSet, StudioState};
pub use key::{Key, KeyCombo, KeyParseError, Modifiers, is_reserved};
pub use keymap::{BindCheck, BindError, Collision, DisjointUse, Keymap, KeymapWarning};
pub use preset::Preset;
pub use storage::{
    APP_DIR, ImportChange, ImportResult, KEYS_FILE, KeyStore, KeysError, RejectedReserved, SCHEMA,
    SkippedKey, default_path, path_from_config_home, path_from_env_vars,
};
pub use surface::{
    ActionSurfaces, CliReachability, McpReachability, ReachableSurface, TrayReachability,
    actions_for_cli, actions_for_mcp, actions_for_tray,
};
