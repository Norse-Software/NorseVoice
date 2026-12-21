//! Colour packs (D5) and button styling rules (D17.35): a charcoal canvas that can be
//! see-through (and blurred by the compositor), with opaque cards on top in the pack's colour and
//! one accent.
//!
//! ## Canvas and button rule (D5, D17.35)
//!
//! * **Canvas:** stays charcoal (`CHARCOAL`) with configurable opacity (`Look::canvas_alpha`,
//!   default `0.86`, D5) so the compositor can blur behind the window while cards remain opaque.
//! * **Buttons (D17.35):**
//!   - **Tool buttons (`ButtonRole::Tool`):** buttons in rows, headers, and toolbars have **no
//!     resting frame** (`framed = false`, transparent background, zero border stroke). On hover or
//!     when toggled on they show a subtle surface fill, still without a border stroke.
//!   - **Action buttons (`ButtonRole::Action`):** buttons that do something inside a card, sheet,
//!     or dialog **have a resting frame** (`framed = true`, `raised` background fill and a `1 px`
//!     `hairline` border stroke).
//!
//! Frost has a cyan accent, Navy and Rose from Norse Vecpixel's surfaces (Navy with
//! a Tahoe blue accent instead of Vecpixel's green), Seidr, in the app colour, is the default (D5).
//! Values are copied, never read from another repository (gjenbruk = kopi).

/// An sRGB colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl Rgb {
    /// From `0xRRGGBB`.
    pub const fn hex(v: u32) -> Rgb {
        Rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
    }

    /// Relative luminance (WCAG 2).
    pub fn luminance(self) -> f64 {
        fn lin(c: u8) -> f64 {
            let c = f64::from(c) / 255.0;
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * lin(self.0) + 0.7152 * lin(self.1) + 0.0722 * lin(self.2)
    }

    /// WCAG contrast ratio between two colours.
    pub fn contrast(self, other: Rgb) -> f64 {
        let (a, b) = (self.luminance(), other.luminance());
        let (hi, lo) = if a > b { (a, b) } else { (b, a) };
        (hi + 0.05) / (lo + 0.05)
    }
}

/// The colour roles of one pack. Code asks for roles, never values.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tokens {
    /// The charcoal canvas behind everything (drawn with [`Look::canvas_alpha`]).
    pub canvas: Rgb,
    /// Cards: opaque, never blurred.
    pub card: Rgb,
    /// Buttons and raised controls on a card.
    pub raised: Rgb,
    /// Hover over raised controls.
    pub hover: Rgb,
    /// Wells: slider tracks, fields, meters (darker than the card).
    pub well: Rgb,
    /// Hairlines and card edges.
    pub hairline: Rgb,
    /// Normal text.
    pub text: Rgb,
    /// Secondary text.
    pub text_dim: Rgb,
    /// Placeholders and the least important text (still readable: at least 4.5:1 on a card).
    pub text_faint: Rgb,
    /// Text and icons of a control that does nothing now. Clearly quieter than [`Tokens::text_dim`]
    /// (about 2.5:1 on a card; WCAG exempts disabled controls), so off never looks like on.
    pub text_disabled: Rgb,
    /// On, focus, selected. Nothing else.
    pub accent: Rgb,
    /// Text and icons on the accent.
    pub on_accent: Rgb,
    /// Status: fine.
    pub success: Rgb,
    /// Status: careful.
    pub warning: Rgb,
    /// Status: failed.
    pub danger: Rgb,
    /// The clip dot only.
    pub recording: Rgb,
}

/// Visual role of a button under the D17.35 button rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ButtonRole {
    /// Tool buttons in rows, headers, and toolbars: borderless at rest (no frame or stroke).
    Tool,
    /// Action buttons that do something inside a card: framed at rest (`raised` fill and `1 px`
    /// `hairline` border).
    Action,
}

/// Pure-data colours and border specification for a [`ButtonRole`], derived from [`Tokens`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ButtonStyle {
    /// Whether the button draws a resting frame (`false` for [`ButtonRole::Tool`], `true` for
    /// [`ButtonRole::Action`]).
    pub framed: bool,
    /// Resting background fill (`None` = transparent for borderless tool buttons).
    pub rest_fill: Option<Rgb>,
    /// Background fill when hovered.
    pub hover_fill: Rgb,
    /// Background fill when active or toggled on.
    pub active_fill: Rgb,
    /// Resting border stroke colour (`None` = no border stroke).
    pub stroke: Option<Rgb>,
    /// Border stroke width in logical pixels (`0.0` when unframed, `1.0` when framed).
    pub stroke_width: f32,
    /// Foreground (text/icon) colour at rest.
    pub text: Rgb,
    /// Foreground colour when hovered.
    pub text_hover: Rgb,
    /// Foreground colour when active or toggled on.
    pub text_active: Rgb,
}

/// Thickness of a thin Norse scrollbar thumb in logical pixels (D17.38).
pub const SCROLLBAR_THICKNESS: f32 = 6.0;
/// Gap between scrollable content and the dedicated scrollbar slot in logical pixels.
pub const SCROLLBAR_INNER_MARGIN: f32 = 4.0;
/// Outer margin past the scrollbar slot in logical pixels.
pub const SCROLLBAR_OUTER_MARGIN: f32 = 2.0;
/// Total dedicated space reserved for a non-floating scrollbar when content overflows.
pub const SCROLLBAR_RESERVE: f32 =
    SCROLLBAR_THICKNESS + SCROLLBAR_INNER_MARGIN + SCROLLBAR_OUTER_MARGIN;
/// Minimum length of the scrollbar thumb in logical pixels.
pub const SCROLLBAR_HANDLE_MIN_LENGTH: f32 = 24.0;

/// Pure-data styling for thin Norse scrollbars, derived from [`Tokens`] (D17.38).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollbarStyle {
    /// Thickness of the thumb in logical pixels ([`SCROLLBAR_THICKNESS`]).
    pub thickness: f32,
    /// Gap between content and the scrollbar slot ([`SCROLLBAR_INNER_MARGIN`]).
    pub inner_margin: f32,
    /// Outer margin past the scrollbar slot ([`SCROLLBAR_OUTER_MARGIN`]).
    pub outer_margin: f32,
    /// Minimum thumb length in logical pixels ([`SCROLLBAR_HANDLE_MIN_LENGTH`]).
    pub handle_min_length: f32,
    /// Track trough fill at rest (`None` = transparent/trackless trough).
    pub trough_rest: Option<Rgb>,
    /// Track trough fill while hovered or active (`None` = transparent/trackless trough).
    pub trough_active: Option<Rgb>,
    /// Subtle resting thumb colour (`hairline`).
    pub thumb_rest: Rgb,
    /// Hovered thumb colour (`text_faint`).
    pub thumb_hover: Rgb,
    /// Active / dragged thumb colour (`accent`).
    pub thumb_active: Rgb,
}

impl ButtonRole {
    /// Pure-data style for this role in `tokens`.
    pub const fn style(self, tokens: &Tokens) -> ButtonStyle {
        tokens.button_style(self)
    }
}

impl Tokens {
    /// Pure-data button styling for `role` under the D17.35 button rule.
    pub const fn button_style(&self, role: ButtonRole) -> ButtonStyle {
        match role {
            ButtonRole::Tool => ButtonStyle {
                framed: false,
                rest_fill: None,
                hover_fill: self.hover,
                active_fill: self.raised,
                stroke: None,
                stroke_width: 0.0,
                text: self.text_dim,
                text_hover: self.text,
                text_active: self.accent,
            },
            ButtonRole::Action => ButtonStyle {
                framed: true,
                rest_fill: Some(self.raised),
                hover_fill: self.hover,
                active_fill: self.hover,
                stroke: Some(self.hairline),
                stroke_width: 1.0,
                text: self.text,
                text_hover: self.text,
                text_active: self.text,
            },
        }
    }

    /// Pure-data Norse scrollbar styling for this pack (D17.38).
    pub const fn scrollbar_style(&self) -> ScrollbarStyle {
        ScrollbarStyle {
            thickness: SCROLLBAR_THICKNESS,
            inner_margin: SCROLLBAR_INNER_MARGIN,
            outer_margin: SCROLLBAR_OUTER_MARGIN,
            handle_min_length: SCROLLBAR_HANDLE_MIN_LENGTH,
            trough_rest: None,
            trough_active: None,
            thumb_rest: self.hairline,
            thumb_hover: self.text_faint,
            thumb_active: self.accent,
        }
    }
}

/// The charcoal canvas colour shared by every pack (D5).
pub const CHARCOAL: Rgb = Rgb::hex(0x16171A);
const SUCCESS: Rgb = Rgb::hex(0x34D399);
const WARNING: Rgb = Rgb::hex(0xF59E0B);
const DANGER: Rgb = Rgb::hex(0xFF7882);
const RECORDING: Rgb = Rgb::hex(0xFF4D5E);

/// A colour pack.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Pack {
    /// Violet cards and accent in the app colour (proposed default, D5).
    Seidr,
    /// Cool grey cards, Frost cyan accent.
    Frost,
    /// Navy cards, Tahoe blue accent.
    Navy,
    /// Plum cards, rose accent (Norse Vecpixel).
    Rose,
}

impl Pack {
    /// Every pack, in the order Preferences shows them.
    pub const ALL: [Pack; 4] = [Pack::Seidr, Pack::Frost, Pack::Navy, Pack::Rose];

    /// Name in Preferences.
    pub const fn name(self) -> &'static str {
        match self {
            Pack::Seidr => "Seidr",
            Pack::Frost => "Frost",
            Pack::Navy => "Navy",
            Pack::Rose => "Rose",
        }
    }

    /// Word in the settings file.
    pub const fn key(self) -> &'static str {
        match self {
            Pack::Seidr => "seidr",
            Pack::Frost => "frost",
            Pack::Navy => "navy",
            Pack::Rose => "rose",
        }
    }

    /// The pack with this key.
    pub fn from_key(key: &str) -> Option<Pack> {
        Pack::ALL.into_iter().find(|p| p.key() == key)
    }

    /// The tokens of this pack.
    pub const fn tokens(self) -> Tokens {
        let (card, raised, hover, well, hairline, text, text_dim, text_faint, accent, on_accent) =
            match self {
                Pack::Seidr => (
                    0x24212E, 0x2E2A3B, 0x373248, 0x0E0C13, 0x3A3449, 0xEEEAF7, 0xB0A7C8, 0x958CAE,
                    0xB49BFF, 0x140F22,
                ),
                Pack::Frost => (
                    0x1D222D, 0x252B38, 0x2E3442, 0x0A0C11, 0x343B49, 0xEBF0FA, 0x94A3B8, 0x8492A8,
                    0x3DD6FF, 0x0A0C11,
                ),
                Pack::Navy => (
                    0x16203A, 0x1C2846, 0x243252, 0x060A13, 0x2E3B5C, 0xEEF1F7, 0x9CA8C0, 0x8794AE,
                    0x0A84FF, 0x04101F,
                ),
                Pack::Rose => (
                    0x36222F, 0x402B3B, 0x4A3444, 0x0F080D, 0x4E3647, 0xF8EEF4, 0xC3A8B9, 0xB096A8,
                    0xF07CB4, 0x1B1219,
                ),
            };
        // Disabled text: the faint text mixed towards the card to about 2.5:1 on it.
        let text_disabled = match self {
            Pack::Seidr => 0x625C74,
            Pack::Frost => 0x566071,
            Pack::Navy => 0x525D77,
            Pack::Rose => 0x745D6D,
        };
        Tokens {
            canvas: CHARCOAL,
            card: Rgb::hex(card),
            raised: Rgb::hex(raised),
            hover: Rgb::hex(hover),
            well: Rgb::hex(well),
            hairline: Rgb::hex(hairline),
            text: Rgb::hex(text),
            text_dim: Rgb::hex(text_dim),
            text_faint: Rgb::hex(text_faint),
            text_disabled: Rgb::hex(text_disabled),
            accent: Rgb::hex(accent),
            on_accent: Rgb::hex(on_accent),
            success: SUCCESS,
            warning: WARNING,
            danger: DANGER,
            recording: RECORDING,
        }
    }

    /// The pure-data button style of this pack for `role` (D17.35).
    pub const fn button_style(self, role: ButtonRole) -> ButtonStyle {
        self.tokens().button_style(role)
    }

    /// The pure-data Norse scrollbar style of this pack (D17.38).
    pub const fn scrollbar_style(self) -> ScrollbarStyle {
        self.tokens().scrollbar_style()
    }
}

/// The look in use: a pack and how see-through the canvas is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Look {
    /// The colour pack.
    pub pack: Pack,
    /// Canvas opacity, 0.5 (much of the desktop shows through) to 1.0 (opaque). Cards are always
    /// opaque.
    pub canvas_alpha: f32,
}

impl Default for Look {
    fn default() -> Self {
        Look {
            pack: Pack::Seidr,
            canvas_alpha: 0.86,
        }
    }
}

impl Look {
    /// Lowest allowed canvas opacity: below this, text on the canvas gets hard to read.
    pub const MIN_ALPHA: f32 = 0.5;

    /// A look with the opacity kept in range.
    pub fn new(pack: Pack, canvas_alpha: f32) -> Look {
        Look {
            pack,
            canvas_alpha: canvas_alpha.clamp(Self::MIN_ALPHA, 1.0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_pack_meets_the_contrast_rules() {
        for pack in Pack::ALL {
            let t = pack.tokens();
            for (bg, name) in [(t.card, "card"), (t.raised, "raised")] {
                assert!(t.text.contrast(bg) >= 7.0, "{pack:?} text on {name}");
                assert!(
                    t.text_dim.contrast(bg) >= 4.5,
                    "{pack:?} dim text on {name}"
                );
            }
            assert!(
                t.on_accent.contrast(t.accent) >= 4.5,
                "{pack:?} text on accent"
            );
            assert!(
                t.accent.contrast(t.card) >= 3.0,
                "{pack:?} accent against card"
            );
            assert!(
                t.well.luminance() < t.card.luminance(),
                "{pack:?} wells are darker than cards"
            );
            assert!(
                t.card.luminance() > t.canvas.luminance(),
                "{pack:?} cards come forward"
            );
        }
    }

    #[test]
    fn disabled_text_is_quiet_but_still_there() {
        for pack in Pack::ALL {
            let t = pack.tokens();
            let on_card = t.text_disabled.contrast(t.card);
            assert!(
                (2.2..=3.0).contains(&on_card),
                "{pack:?}: disabled on card is {on_card:.2}:1"
            );
            assert!(
                t.text_disabled.contrast(t.raised) >= 2.0,
                "{pack:?}: disabled on raised (a disabled primary button)"
            );
            // Off must not look like on: resting tool text is clearly brighter.
            let tool = pack.button_style(ButtonRole::Tool);
            assert!(
                tool.text.contrast(t.text_disabled) >= 2.0,
                "{pack:?}: resting tool text against disabled"
            );
            assert!(t.text_disabled.luminance() < t.text_faint.luminance());
            // Faint stays a readable helper text.
            assert!(t.text_faint.contrast(t.card) >= 4.5, "{pack:?} faint");
        }
    }

    #[test]
    fn opacity_stays_readable() {
        assert_eq!(Look::new(Pack::Frost, 0.1).canvas_alpha, Look::MIN_ALPHA);
        assert_eq!(Look::new(Pack::Frost, 2.0).canvas_alpha, 1.0);
        assert!((Look::default().canvas_alpha - 0.86).abs() < 1e-6);
    }

    #[test]
    fn button_rule_separates_borderless_tools_from_framed_actions() {
        for pack in Pack::ALL {
            let t = pack.tokens();
            let tool = pack.button_style(ButtonRole::Tool);
            assert!(!tool.framed, "{pack:?}: tool buttons have no frame");
            assert_eq!(tool.rest_fill, None);
            assert_eq!(tool.stroke, None);
            assert_eq!(tool.stroke_width, 0.0);
            assert!(tool.text_hover.contrast(tool.hover_fill) >= 7.0);
            assert!(tool.text.contrast(t.card) >= 4.5);

            let action = ButtonRole::Action.style(&t);
            assert!(action.framed, "{pack:?}: action buttons have a frame");
            assert_eq!(action.rest_fill, Some(t.raised));
            assert_eq!(action.stroke, Some(t.hairline));
            assert!((action.stroke_width - 1.0).abs() < 1e-6);
            assert!(action.text.contrast(action.rest_fill.unwrap()) >= 7.0);
            assert!(action.text_hover.contrast(action.hover_fill) >= 7.0);
        }
    }

    #[test]
    fn scrollbar_tokens_are_thin_and_trackless_at_rest() {
        assert!((5.0..=6.0).contains(&SCROLLBAR_THICKNESS));
        assert!(
            (SCROLLBAR_RESERVE
                - (SCROLLBAR_THICKNESS + SCROLLBAR_INNER_MARGIN + SCROLLBAR_OUTER_MARGIN))
                .abs()
                < 1e-6
        );
        for pack in Pack::ALL {
            let t = pack.tokens();
            let sb = pack.scrollbar_style();
            assert_eq!(sb.thickness, SCROLLBAR_THICKNESS);
            assert_eq!(sb.trough_rest, None);
            assert_eq!(sb.thumb_rest, t.hairline);
            assert_eq!(sb.thumb_hover, t.text_faint);
            assert_eq!(sb.thumb_active, t.accent);
        }
    }
}
