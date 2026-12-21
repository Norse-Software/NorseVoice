//! Key combinations, parsing, formatting, and reserved desktop/app keys.
//!
//! Foot pedals that send keyboard events (such as `F13`–`F24`, `PageDown`, `PageUp`, or `Space`)
//! are represented identically to ordinary keyboard keys using [`KeyCombo`].

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::fmt;
use std::str::FromStr;

/// Modifier keys held alongside a [`Key`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Modifiers {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub super_key: bool,
}

impl Modifiers {
    /// No modifiers pressed.
    pub const NONE: Self = Self {
        ctrl: false,
        shift: false,
        alt: false,
        super_key: false,
    };

    /// Only `Ctrl` pressed.
    pub const CTRL: Self = Self {
        ctrl: true,
        ..Self::NONE
    };

    /// Only `Shift` pressed.
    pub const SHIFT: Self = Self {
        shift: true,
        ..Self::NONE
    };

    /// Only `Alt` pressed.
    pub const ALT: Self = Self {
        alt: true,
        ..Self::NONE
    };

    /// `Ctrl+Shift` pressed.
    pub const CTRL_SHIFT: Self = Self {
        ctrl: true,
        shift: true,
        ..Self::NONE
    };

    /// `Ctrl+Alt` pressed.
    pub const CTRL_ALT: Self = Self {
        ctrl: true,
        alt: true,
        ..Self::NONE
    };

    /// Returns `true` when no modifier flags are set.
    pub const fn is_empty(self) -> bool {
        !self.ctrl && !self.shift && !self.alt && !self.super_key
    }
}

/// Physical/logical key codes supported by Norse Voice keybindings.
///
/// Function keys `F1` through `F35` are included so USB foot pedals and macro pads mapped to
/// high function keys (`F13`–`F24`) bind as normal keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Key {
    A,
    B,
    C,
    D,
    E,
    F,
    G,
    H,
    I,
    J,
    K,
    L,
    M,
    N,
    O,
    P,
    Q,
    R,
    S,
    T,
    U,
    V,
    W,
    X,
    Y,
    Z,
    Num0,
    Num1,
    Num2,
    Num3,
    Num4,
    Num5,
    Num6,
    Num7,
    Num8,
    Num9,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    F13,
    F14,
    F15,
    F16,
    F17,
    F18,
    F19,
    F20,
    F21,
    F22,
    F23,
    F24,
    F25,
    F26,
    F27,
    F28,
    F29,
    F30,
    F31,
    F32,
    F33,
    F34,
    F35,
    Space,
    Enter,
    Escape,
    Backspace,
    Tab,
    Delete,
    Insert,
    Home,
    End,
    PageUp,
    PageDown,
    Left,
    Right,
    Up,
    Down,
    Comma,
    Period,
    Equal,
    Minus,
    Plus,
    Slash,
    Backslash,
    Semicolon,
    Apostrophe,
    OpenBracket,
    CloseBracket,
    Backtick,
}

const FUNCTION_KEYS: [Key; 35] = [
    Key::F1,
    Key::F2,
    Key::F3,
    Key::F4,
    Key::F5,
    Key::F6,
    Key::F7,
    Key::F8,
    Key::F9,
    Key::F10,
    Key::F11,
    Key::F12,
    Key::F13,
    Key::F14,
    Key::F15,
    Key::F16,
    Key::F17,
    Key::F18,
    Key::F19,
    Key::F20,
    Key::F21,
    Key::F22,
    Key::F23,
    Key::F24,
    Key::F25,
    Key::F26,
    Key::F27,
    Key::F28,
    Key::F29,
    Key::F30,
    Key::F31,
    Key::F32,
    Key::F33,
    Key::F34,
    Key::F35,
];

impl Key {
    /// Canonical TOML / UI string name for this key.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::A => "A",
            Self::B => "B",
            Self::C => "C",
            Self::D => "D",
            Self::E => "E",
            Self::F => "F",
            Self::G => "G",
            Self::H => "H",
            Self::I => "I",
            Self::J => "J",
            Self::K => "K",
            Self::L => "L",
            Self::M => "M",
            Self::N => "N",
            Self::O => "O",
            Self::P => "P",
            Self::Q => "Q",
            Self::R => "R",
            Self::S => "S",
            Self::T => "T",
            Self::U => "U",
            Self::V => "V",
            Self::W => "W",
            Self::X => "X",
            Self::Y => "Y",
            Self::Z => "Z",
            Self::Num0 => "0",
            Self::Num1 => "1",
            Self::Num2 => "2",
            Self::Num3 => "3",
            Self::Num4 => "4",
            Self::Num5 => "5",
            Self::Num6 => "6",
            Self::Num7 => "7",
            Self::Num8 => "8",
            Self::Num9 => "9",
            Self::F1 => "F1",
            Self::F2 => "F2",
            Self::F3 => "F3",
            Self::F4 => "F4",
            Self::F5 => "F5",
            Self::F6 => "F6",
            Self::F7 => "F7",
            Self::F8 => "F8",
            Self::F9 => "F9",
            Self::F10 => "F10",
            Self::F11 => "F11",
            Self::F12 => "F12",
            Self::F13 => "F13",
            Self::F14 => "F14",
            Self::F15 => "F15",
            Self::F16 => "F16",
            Self::F17 => "F17",
            Self::F18 => "F18",
            Self::F19 => "F19",
            Self::F20 => "F20",
            Self::F21 => "F21",
            Self::F22 => "F22",
            Self::F23 => "F23",
            Self::F24 => "F24",
            Self::F25 => "F25",
            Self::F26 => "F26",
            Self::F27 => "F27",
            Self::F28 => "F28",
            Self::F29 => "F29",
            Self::F30 => "F30",
            Self::F31 => "F31",
            Self::F32 => "F32",
            Self::F33 => "F33",
            Self::F34 => "F34",
            Self::F35 => "F35",
            Self::Space => "Space",
            Self::Enter => "Enter",
            Self::Escape => "Escape",
            Self::Backspace => "Backspace",
            Self::Tab => "Tab",
            Self::Delete => "Delete",
            Self::Insert => "Insert",
            Self::Home => "Home",
            Self::End => "End",
            Self::PageUp => "PageUp",
            Self::PageDown => "PageDown",
            Self::Left => "Left",
            Self::Right => "Right",
            Self::Up => "Up",
            Self::Down => "Down",
            Self::Comma => ",",
            Self::Period => ".",
            Self::Equal => "=",
            Self::Minus => "-",
            Self::Plus => "Plus",
            Self::Slash => "/",
            Self::Backslash => "\\",
            Self::Semicolon => ";",
            Self::Apostrophe => "'",
            Self::OpenBracket => "[",
            Self::CloseBracket => "]",
            Self::Backtick => "`",
        }
    }

    /// Parses a key name case-insensitively, accepting common aliases (`"Esc"`, `"Page Down"`,
    /// `"ArrowLeft"`, `"Num1"`, etc.).
    pub fn parse(token: &str) -> Result<Self, KeyParseError> {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            return Err(KeyParseError::Empty);
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.len() == 1 {
            let b = lower.as_bytes()[0];
            return match b {
                b'a'..=b'z' => Ok(letter_key(b)),
                b'0'..=b'9' => Ok(digit_key(b)),
                b',' => Ok(Self::Comma),
                b'.' => Ok(Self::Period),
                b'=' => Ok(Self::Equal),
                b'-' => Ok(Self::Minus),
                b'+' => Ok(Self::Plus),
                b'/' => Ok(Self::Slash),
                b'\\' => Ok(Self::Backslash),
                b';' => Ok(Self::Semicolon),
                b'\'' => Ok(Self::Apostrophe),
                b'[' => Ok(Self::OpenBracket),
                b']' => Ok(Self::CloseBracket),
                b'`' => Ok(Self::Backtick),
                _ => Err(KeyParseError::UnknownKey(trimmed.to_owned())),
            };
        }
        if let Some(rest) = lower.strip_prefix('f')
            && let Ok(n) = rest.parse::<usize>()
            && (1..=35).contains(&n)
        {
            return Ok(FUNCTION_KEYS[n - 1]);
        }
        if let Some(rest) = lower.strip_prefix("num")
            && rest.len() == 1
            && rest.as_bytes()[0].is_ascii_digit()
        {
            return Ok(digit_key(rest.as_bytes()[0]));
        }
        let compact: String = lower
            .chars()
            .filter(|c| !matches!(c, ' ' | '_' | '-'))
            .collect();
        match compact.as_str() {
            "space" | "spacebar" => Ok(Self::Space),
            "enter" | "return" => Ok(Self::Enter),
            "esc" | "escape" => Ok(Self::Escape),
            "backspace" => Ok(Self::Backspace),
            "tab" => Ok(Self::Tab),
            "del" | "delete" => Ok(Self::Delete),
            "ins" | "insert" => Ok(Self::Insert),
            "home" => Ok(Self::Home),
            "end" => Ok(Self::End),
            "pageup" | "pgup" => Ok(Self::PageUp),
            "pagedown" | "pgdn" | "pgdown" => Ok(Self::PageDown),
            "left" | "arrowleft" | "leftarrow" => Ok(Self::Left),
            "right" | "arrowright" | "rightarrow" => Ok(Self::Right),
            "up" | "arrowup" | "uparrow" => Ok(Self::Up),
            "down" | "arrowdown" | "downarrow" => Ok(Self::Down),
            "comma" => Ok(Self::Comma),
            "period" | "dot" => Ok(Self::Period),
            "equal" | "equals" => Ok(Self::Equal),
            "minus" => Ok(Self::Minus),
            "plus" => Ok(Self::Plus),
            "slash" => Ok(Self::Slash),
            "backslash" => Ok(Self::Backslash),
            "semicolon" => Ok(Self::Semicolon),
            "apostrophe" | "quote" => Ok(Self::Apostrophe),
            "openbracket" | "leftbracket" => Ok(Self::OpenBracket),
            "closebracket" | "rightbracket" => Ok(Self::CloseBracket),
            "backtick" | "grave" => Ok(Self::Backtick),
            _ => Err(KeyParseError::UnknownKey(trimmed.to_owned())),
        }
    }
}

fn letter_key(b: u8) -> Key {
    const LETTERS: [Key; 26] = [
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
        Key::M,
        Key::N,
        Key::O,
        Key::P,
        Key::Q,
        Key::R,
        Key::S,
        Key::T,
        Key::U,
        Key::V,
        Key::W,
        Key::X,
        Key::Y,
        Key::Z,
    ];
    LETTERS[(b - b'a') as usize]
}

fn digit_key(b: u8) -> Key {
    const DIGITS: [Key; 10] = [
        Key::Num0,
        Key::Num1,
        Key::Num2,
        Key::Num3,
        Key::Num4,
        Key::Num5,
        Key::Num6,
        Key::Num7,
        Key::Num8,
        Key::Num9,
    ];
    DIGITS[(b - b'0') as usize]
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A key with optional modifier keys, e.g. `Ctrl+Shift+E` or `F13`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct KeyCombo {
    pub modifiers: Modifiers,
    pub key: Key,
}

impl KeyCombo {
    /// Creates a key combination with no modifiers.
    pub const fn plain(key: Key) -> Self {
        Self {
            modifiers: Modifiers::NONE,
            key,
        }
    }

    /// Creates a key combination with explicit modifiers and key.
    pub const fn new(modifiers: Modifiers, key: Key) -> Self {
        Self { modifiers, key }
    }

    /// Creates a `Ctrl+<key>` combination.
    pub const fn ctrl(key: Key) -> Self {
        Self::new(Modifiers::CTRL, key)
    }

    /// Creates a `Shift+<key>` combination.
    pub const fn shift(key: Key) -> Self {
        Self::new(Modifiers::SHIFT, key)
    }

    /// Creates an `Alt+<key>` combination.
    pub const fn alt(key: Key) -> Self {
        Self::new(Modifiers::ALT, key)
    }

    /// Creates a `Ctrl+Shift+<key>` combination.
    pub const fn ctrl_shift(key: Key) -> Self {
        Self::new(Modifiers::CTRL_SHIFT, key)
    }

    /// Creates a `Ctrl+Alt+<key>` combination.
    pub const fn ctrl_alt(key: Key) -> Self {
        Self::new(Modifiers::CTRL_ALT, key)
    }

    /// Parses strings like `"Space"`, `"Ctrl+Shift+E"`, `"Ctrl+="`, `"F13"`, or `"Page Down"`.
    pub fn parse(input: &str) -> Result<Self, KeyParseError> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(KeyParseError::Empty);
        }
        if trimmed == "+" {
            return Ok(Self::plain(Key::Plus));
        }

        // Handle trailing `++` (e.g. `Ctrl++`) so `+` can still be parsed as the key.
        let (mod_part, key_token) = if let Some(prefix) = trimmed.strip_suffix("++") {
            (prefix, "+")
        } else if let Some((prefix, last)) = trimmed.rsplit_once('+') {
            (prefix, last)
        } else {
            return Ok(Self::plain(Key::parse(trimmed)?));
        };

        let mut modifiers = Modifiers::NONE;
        if !mod_part.is_empty() {
            for part in mod_part.split('+') {
                let m = part.trim().to_ascii_lowercase();
                match m.as_str() {
                    "ctrl" | "control" | "cmd" | "command" => modifiers.ctrl = true,
                    "shift" => modifiers.shift = true,
                    "alt" | "option" => modifiers.alt = true,
                    "super" | "meta" | "win" => modifiers.super_key = true,
                    "" => return Err(KeyParseError::Malformed(trimmed.to_owned())),
                    _ => return Err(KeyParseError::UnknownModifier(part.trim().to_owned())),
                }
            }
        }
        let key = Key::parse(key_token)?;
        Ok(Self { modifiers, key })
    }
}

impl From<Key> for KeyCombo {
    fn from(key: Key) -> Self {
        Self::plain(key)
    }
}

impl FromStr for KeyCombo {
    type Err = KeyParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for KeyCombo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.modifiers.ctrl {
            f.write_str("Ctrl+")?;
        }
        if self.modifiers.shift {
            f.write_str("Shift+")?;
        }
        if self.modifiers.alt {
            f.write_str("Alt+")?;
        }
        if self.modifiers.super_key {
            f.write_str("Super+")?;
        }
        f.write_str(self.key.as_str())
    }
}

impl Serialize for KeyCombo {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for KeyCombo {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        KeyCombo::parse(&s).map_err(de::Error::custom)
    }
}

/// Reason a [`KeyCombo`] could not be parsed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyParseError {
    Empty,
    Malformed(String),
    UnknownModifier(String),
    UnknownKey(String),
}

impl fmt::Display for KeyParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("the key combination is empty"),
            Self::Malformed(s) => write!(f, "the key combination {s:?} is malformed"),
            Self::UnknownModifier(m) => write!(f, "unknown modifier {m:?}"),
            Self::UnknownKey(k) => write!(f, "unknown key {k:?}"),
        }
    }
}

impl std::error::Error for KeyParseError {}

/// Returns a plain-English reason if `combo` is reserved by the window or accessibility focus
/// rules and cannot be bound to user actions (research 05, section 4.8).
pub const fn is_reserved(combo: KeyCombo) -> Option<&'static str> {
    let m = combo.modifiers;
    match (m.ctrl, m.shift, m.alt, m.super_key, combo.key) {
        (false, false, false, false, Key::Tab) => {
            Some("Tab moves keyboard focus to the next control.")
        }
        (false, true, false, false, Key::Tab) => {
            Some("Shift+Tab moves keyboard focus to the previous control.")
        }
        (false, false, false, false, Key::F6) => {
            Some("F6 is kept free for moving focus between the parts of the window.")
        }
        (false, true, false, false, Key::F6) => {
            Some("Shift+F6 is kept free for moving focus back between the parts of the window.")
        }
        (true, false, false, false, Key::Q) => {
            Some("Ctrl+Q is kept free: the desktop uses it to quit.")
        }
        _ => None,
    }
}
