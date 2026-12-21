//! The pro look of the Recording studio (research 05, section 3.9, phase S2): Inter, a 4 px grid,
//! the type scale, digits in fixed cells, and a number field you can click to type into.
//!
//! Everything here draws with [`Palette`] roles only and never asks for a repaint on its own,
//! except [`Readout`], which asks for exactly one wake-up when a changed value is waiting for its
//! turn (and none when nothing changed).
//!
//! The studio's skeleton uses Inter, the readouts, the time and the region headings; the number
//! field and the rest come with the panels (wave C1 pulje 2 and later).
#![allow(dead_code)]

use crate::look::{Palette, RADIUS_SM};
use crate::widgets::focus_ring;
use eframe::egui::{
    self, Align, Align2, Color32, Context, FontData, FontFamily, FontId, Frame, Id, Key, Margin,
    Rect, Response, Role, Sense, Stroke, StrokeKind, TextEdit, Ui, WidgetInfo, pos2, text::CCursor,
    text::CCursorRange, text::LayoutJob, text::TextFormat, vec2,
};
use egui::epaint::text::{FontInsert, FontPriority, InsertFontFamily};
use std::hash::Hash;

// ---------------------------------------------------------------------------------------------
// Spacing and type scale
// ---------------------------------------------------------------------------------------------

/// Spacing on a 4 px grid (research 05, 3.9).
pub mod space {
    /// The grid itself.
    pub const GRID: f32 = 4.0;
    /// Tight: icon and label.
    pub const XS: f32 = 4.0;
    /// Between elements (`item_spacing`).
    pub const SM: f32 = 8.0;
    /// Inside a mixer strip, between cards (`cards::GAP`).
    pub const MD: f32 = 12.0;
    /// Inside a card (`cards::PAD`).
    pub const LG: f32 = 16.0;
    /// Between big regions.
    pub const XL: f32 = 24.0;
    /// Height of a control.
    pub const CONTROL: f32 = 28.0;
    /// Height of a control in the Advanced cards.
    pub const CONTROL_COMPACT: f32 = 24.0;
}

/// The type scale (points).
pub mod size {
    /// Scales, units, region headings.
    pub const CAPTION: f32 = 11.0;
    /// Secondary text.
    pub const SMALL: f32 = 12.0;
    /// Controls.
    pub const LABEL: f32 = 13.0;
    /// Running text.
    pub const BODY: f32 = 13.0;
    /// Strip and card names (semi-bold).
    pub const TITLE: f32 = 15.0;
    /// Empty states.
    pub const HEADING: f32 = 18.0;
    /// The time field (tabular digits).
    pub const TIME: f32 = 28.0;
    /// The teleprompter, smallest and largest.
    pub const PROMPTER_MIN: f32 = 36.0;
    /// The teleprompter, largest.
    pub const PROMPTER_MAX: f32 = 72.0;
}

/// True when `v` lies on the 4 px grid.
pub fn on_grid(v: f32) -> bool {
    (v / space::GRID).fract().abs() < f32::EPSILON
}

// ---------------------------------------------------------------------------------------------
// Inter
// ---------------------------------------------------------------------------------------------

/// The Inter weights we ship (OFL, `assets/fonts/`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Weight {
    /// 400.
    Regular,
    /// 500.
    Medium,
    /// 600.
    SemiBold,
}

impl Weight {
    const fn name(self) -> &'static str {
        match self {
            Weight::Regular => "Inter",
            Weight::Medium => "Inter Medium",
            Weight::SemiBold => "Inter SemiBold",
        }
    }

    fn data(self) -> FontData {
        FontData::from_static(match self {
            Weight::Regular => include_bytes!("../../../assets/fonts/Inter-Regular.ttf"),
            Weight::Medium => include_bytes!("../../../assets/fonts/Inter-Medium.ttf"),
            Weight::SemiBold => include_bytes!("../../../assets/fonts/Inter-SemiBold.ttf"),
        })
    }

    const ALL: [Weight; 3] = [Weight::Regular, Weight::Medium, Weight::SemiBold];
}

/// Registers Inter (three weights, as the font families `"Inter"`, `"Inter Medium"` and
/// `"Inter SemiBold"`) and makes Inter Regular the default proportional font of the whole app
/// (research 05, S2; D17.29). Egui's own fonts stay behind it for any glyph Inter lacks. Safe to
/// call again and again: the fonts are added once per context. Ask for a weight with [`font`].
pub fn install_fonts(ctx: &Context) {
    let flag = Id::unique("look_pro::fonts_installed");
    if ctx.data(|d| d.get_temp::<bool>(flag)).unwrap_or(false) {
        return;
    }
    ctx.data_mut(|d| d.insert_temp(flag, true));
    for w in Weight::ALL {
        let mut families = vec![InsertFontFamily {
            family: FontFamily::Name(w.name().into()),
            priority: FontPriority::Highest,
        }];
        if w == Weight::Regular {
            families.push(InsertFontFamily {
                family: FontFamily::Proportional,
                priority: FontPriority::Highest,
            });
        }
        ctx.add_font(FontInsert::new(w.name(), w.data(), families));
    }
}

/// An Inter font of `size`; egui's proportional font until Inter is loaded (the first frame),
/// so asking for Inter can never fail.
pub fn font(ctx: &Context, weight: Weight, size: f32) -> FontId {
    let family = FontFamily::Name(weight.name().into());
    let ready = ctx.fonts(|f| f.definitions().families.contains_key(&family));
    FontId::new(
        size,
        if ready {
            family
        } else {
            FontFamily::Proportional
        },
    )
}

// ---------------------------------------------------------------------------------------------
// Units and how numbers are written
// ---------------------------------------------------------------------------------------------

/// What a number measures. Decides decimals, the unit text and what a typed value may look like.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Unit {
    /// Decibels: one decimal.
    Db,
    /// Hertz: whole Hz below 1 kHz, kHz with two decimals above.
    Hz,
    /// Percent: whole numbers.
    Percent,
    /// Milliseconds: whole numbers.
    Ms,
    /// Loudness units: one decimal.
    Lufs,
    /// True peak in dB: one decimal.
    Dbtp,
    /// Compression ratio: one decimal, written `3.0:1`.
    Ratio,
    /// Semitones (pitch and formant of a voice effect, D17.56): one decimal, written `−4.0 st`.
    Semitones,
    /// Bit depth (a voice effect's Bits, D17.56): whole numbers.
    Bits,
}

/// The minus sign: U+2212, as wide as a digit in the tabular cells.
pub const MINUS: char = '\u{2212}';

impl Unit {
    /// Decimals of the number part (for Hz: below 1 kHz; see [`Unit::decimals_for`]).
    pub const fn decimals(self) -> usize {
        match self {
            Unit::Db | Unit::Lufs | Unit::Dbtp | Unit::Ratio | Unit::Semitones => 1,
            Unit::Hz | Unit::Percent | Unit::Ms | Unit::Bits => 0,
        }
    }

    /// Decimals for this value (Hz shows kHz with two decimals from 1000).
    pub fn decimals_for(self, v: f64) -> usize {
        if self == Unit::Hz && is_khz(v) {
            2
        } else {
            self.decimals()
        }
    }

    /// The text after the number for this value, with its leading space.
    pub fn suffix_for(self, v: f64) -> &'static str {
        match self {
            Unit::Db => " dB",
            Unit::Hz if is_khz(v) => " kHz",
            Unit::Hz => " Hz",
            Unit::Percent => "%",
            Unit::Ms => " ms",
            Unit::Lufs => " LUFS",
            Unit::Dbtp => " dBTP",
            Unit::Ratio => ":1",
            Unit::Semitones => " st",
            Unit::Bits => " bits",
        }
    }

    /// The smallest step of a typed or dragged value (one unit of the last decimal).
    pub fn step(self) -> f64 {
        10f64.powi(-(self.decimals() as i32))
    }
}

/// Whether a frequency is written in kHz: from 999.5 Hz up, so it never shows `1000 Hz`.
fn is_khz(v: f64) -> bool {
    v.abs() >= 999.5
}

/// The number and the unit apart: `("−12.0", " dB")`. Minus zero is never shown (`−0.04` rounds
/// to `0.0`). A value that is not a number gives `("–", "")`.
pub fn format_parts(v: f64, unit: Unit) -> (String, &'static str) {
    if !v.is_finite() {
        return ("\u{2013}".to_owned(), "");
    }
    let shown = if unit == Unit::Hz && is_khz(v) {
        v / 1000.0
    } else {
        v
    };
    let digits = format!("{:.*}", unit.decimals_for(v), shown.abs());
    let zero = digits.chars().all(|c| c == '0' || c == '.');
    let sign = if v < 0.0 && !zero {
        MINUS.to_string()
    } else {
        String::new()
    };
    (format!("{sign}{digits}"), unit.suffix_for(v))
}

/// `−12.0 dB`, `3.50 kHz`, `3.0:1`.
pub fn format_value(v: f64, unit: Unit) -> String {
    let (n, s) = format_parts(v, unit);
    format!("{n}{s}")
}

/// A time as `hh:mm:ss` with `decimals` places after the seconds: `00:41:07.0` while recording
/// (tenths), `00:12:31.200` in editing (milliseconds). Rounded down, so the clock never shows a
/// moment that has not come yet. Below zero or not a number counts as zero.
pub fn format_time(secs: f64, decimals: usize) -> String {
    let secs = if secs.is_finite() { secs.max(0.0) } else { 0.0 };
    let decimals = decimals.min(3);
    let scale = 10u64.pow(decimals as u32);
    // A hair over, so 0.3 s in tenths is 3 and not 2.9999.
    let total = (secs * scale as f64 + 1e-6).floor() as u64;
    let (whole, part) = (total / scale, total % scale);
    let (h, m, s) = (whole / 3600, (whole / 60) % 60, whole % 60);
    if decimals == 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{h:02}:{m:02}:{s:02}.{part:0decimals$}")
    }
}

/// Whole tenths, whole seconds or whole milliseconds of `secs` (rounded down, never below zero).
fn whole(secs: f64, scale: u64) -> u64 {
    let secs = if secs.is_finite() { secs.max(0.0) } else { 0.0 };
    (secs * scale as f64 + 1e-6).floor() as u64
}

/// The clock of the transport and the playhead (ux.md F13): `hh:mm:ss.t`, always the same digits,
/// so it never jumps: `00:12:14.5`.
pub fn clock(secs: f64) -> String {
    format_time(secs, 1)
}

/// A length (a take, a list, a dialog): `m:ss` under an hour, `h:mm:ss` from there: `0:52`,
/// `40:50`, `1:02:03`.
pub fn duration(secs: f64) -> String {
    let s = whole(secs, 1);
    let (h, m, s) = (s / 3600, (s / 60) % 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// A place or length to the millisecond (a selection, a chapter, the time under the pointer):
/// `m:ss.mmm`, with the hours in front from an hour: `0:01.500`, `12:31.200`, `1:02:03.004`.
pub fn precise(secs: f64) -> String {
    let ms = whole(secs, 1000);
    let (s, ms) = (ms / 1000, ms % 1000);
    let (h, m, s) = (s / 3600, (s / 60) % 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}.{ms:03}")
    } else {
        format!("{m}:{s:02}.{ms:03}")
    }
}

/// What the field holds while you type: the plain number without unit, in Hz for frequencies.
pub fn edit_text(v: f64, unit: Unit) -> String {
    if !v.is_finite() {
        return String::new();
    }
    let digits = format!("{:.*}", unit.decimals(), v.abs());
    let zero = digits.chars().all(|c| c == '0' || c == '.');
    if v < 0.0 && !zero {
        format!("{MINUS}{digits}")
    } else {
        digits
    }
}

/// Reads what was typed: an optional minus (`-` or `−`), a number with `.` or `,`, and an optional
/// unit that is the field's own. `k` or `kHz` means thousands for Hz. `None` for anything else.
pub fn parse_value(text: &str, unit: Unit) -> Option<f64> {
    let mut t = text.trim().to_lowercase().replace([MINUS, '\u{2013}'], "-");
    t = t.replace(',', ".");
    let suffixes: &[(&str, f64)] = match unit {
        Unit::Db => &[("db", 1.0)],
        Unit::Hz => &[("khz", 1000.0), ("hz", 1.0), ("k", 1000.0)],
        Unit::Percent => &[("%", 1.0)],
        Unit::Ms => &[("ms", 1.0)],
        Unit::Lufs => &[("lufs", 1.0), ("lu", 1.0)],
        Unit::Dbtp => &[("dbtp", 1.0), ("db", 1.0)],
        Unit::Ratio => &[(":1", 1.0), ("x", 1.0)],
        Unit::Semitones => &[("st", 1.0)],
        Unit::Bits => &[("bits", 1.0), ("bit", 1.0)],
    };
    let mut factor = 1.0;
    for (s, f) in suffixes {
        if let Some(rest) = t.strip_suffix(s) {
            t = rest.trim_end().to_owned();
            factor = *f;
            break;
        }
    }
    let ok = !t.is_empty()
        && t.chars()
            .enumerate()
            .all(|(i, c)| c.is_ascii_digit() || c == '.' || (i == 0 && (c == '-' || c == '+')))
        && t.chars().filter(|&c| c == '.').count() <= 1;
    if !ok {
        return None;
    }
    t.parse::<f64>()
        .ok()
        .map(|v| v * factor)
        .filter(|v| v.is_finite())
}

// ---------------------------------------------------------------------------------------------
// Digits in fixed cells
// ---------------------------------------------------------------------------------------------

/// Characters that get a digit-wide cell: digits and the signs.
fn in_cell(c: char) -> bool {
    c.is_ascii_digit() || matches!(c, MINUS | '-' | '+')
}

/// The width of one digit cell of `font`: the widest digit.
pub fn digit_cell(ctx: &Context, font: &FontId) -> f32 {
    ctx.fonts_mut(|f| {
        ('0'..='9')
            .map(|c| f.glyph_width(font, c))
            .fold(0.0, f32::max)
    })
}

/// The width of `text` set in digit cells (separators keep their own width).
pub fn tabular_width(ctx: &Context, font: &FontId, text: &str) -> f32 {
    let cell = digit_cell(ctx, font);
    ctx.fonts_mut(|f| {
        text.chars()
            .map(|c| {
                if in_cell(c) {
                    cell
                } else {
                    f.glyph_width(font, c)
                }
            })
            .sum()
    })
}

/// Draws `text` with every digit and sign centred in its own cell, so a number never changes
/// width when its digits change. `at` is the left or right edge (see `align`) at the vertical
/// middle of the line. Returns where it landed.
pub fn paint_tabular(
    painter: &egui::Painter,
    at: egui::Pos2,
    align: Align,
    text: &str,
    font: &FontId,
    colour: Color32,
) -> Rect {
    let ctx = painter.ctx();
    let cell = digit_cell(ctx, font);
    let width = tabular_width(ctx, font, text);
    let left = match align {
        Align::Min => at.x,
        Align::Center => at.x - width / 2.0,
        Align::Max => at.x - width,
    };
    let mut x = left;
    for c in text.chars() {
        let s = c.to_string();
        if in_cell(c) {
            painter.text(
                pos2(x + cell / 2.0, at.y),
                Align2::CENTER_CENTER,
                s,
                font.clone(),
                colour,
            );
            x += cell;
        } else {
            let w = ctx.fonts_mut(|f| f.glyph_width(font, c));
            if !c.is_whitespace() {
                painter.text(pos2(x, at.y), Align2::LEFT_CENTER, s, font.clone(), colour);
            }
            x += w;
        }
    }
    Rect::from_min_max(
        pos2(left, at.y - font.size * 0.6),
        pos2(left + width, at.y + font.size * 0.6),
    )
}

/// A read-only number in tabular digits, then its unit in `text_dim`, right-aligned in `width`.
pub fn readout(
    ui: &mut Ui,
    pal: &Palette,
    value: f64,
    unit: Unit,
    size: f32,
    width: f32,
) -> Response {
    let (number, suffix) = format_parts(value, unit);
    readout_text(ui, pal, &number, suffix, size, width, pal.text)
}

/// Like [`readout`], for text already written.
pub fn readout_text(
    ui: &mut Ui,
    pal: &Palette,
    number: &str,
    suffix: &str,
    size: f32,
    width: f32,
    colour: Color32,
) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(width, size * 1.4), Sense::hover());
    if ui.is_rect_visible(rect) {
        let big = font(ui.ctx(), Weight::Medium, size);
        let small = font(ui.ctx(), Weight::Regular, (size * 0.75).max(size::CAPTION));
        let mut right = rect.right();
        if !suffix.is_empty() {
            let w = tabular_width(ui.ctx(), &small, suffix);
            paint_tabular(
                ui.painter(),
                pos2(right, rect.center().y),
                Align::Max,
                suffix,
                &small,
                pal.text_dim,
            );
            right -= w;
        }
        paint_tabular(
            ui.painter(),
            pos2(right, rect.center().y),
            Align::Max,
            number,
            &big,
            colour,
        );
    }
    resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, format!("{number}{suffix}")));
    resp
}

// ---------------------------------------------------------------------------------------------
// Readouts at 4 Hz
// ---------------------------------------------------------------------------------------------

/// How often a number may change on screen (research 05, 3.9: the meters draw at 30 Hz, the
/// numbers beside them at 4 Hz so they can be read).
pub const READOUT_INTERVAL: f64 = 0.25;

/// Keeps what a number shows for at least [`READOUT_INTERVAL`] and says when to come back.
///
/// Zero idle cost: when the value did not change, [`Feed::wake_in`] is `None` and the caller asks
/// for no repaint at all.
#[derive(Clone, Debug, Default)]
pub struct Readout {
    shown: String,
    changed_at: f64,
    started: bool,
}

/// What [`Readout::feed`] decided.
#[derive(Clone, Debug, PartialEq)]
pub struct Feed<'a> {
    /// What to draw now.
    pub text: &'a str,
    /// Seconds until a waiting value may be shown. `None` when nothing is waiting.
    pub wake_in: Option<f64>,
}

impl Readout {
    /// A new readout that shows the first value at once.
    pub fn new() -> Self {
        Self::default()
    }

    /// `live` is the text of the newest value, `now` the time in seconds.
    pub fn feed(&mut self, now: f64, live: &str) -> Feed<'_> {
        if !self.started {
            self.started = true;
            self.shown = live.to_owned();
            self.changed_at = now;
            return Feed {
                text: &self.shown,
                wake_in: None,
            };
        }
        if live == self.shown {
            return Feed {
                text: &self.shown,
                wake_in: None,
            };
        }
        let waited = now - self.changed_at;
        if waited >= READOUT_INTERVAL {
            self.shown = live.to_owned();
            self.changed_at = now;
            Feed {
                text: &self.shown,
                wake_in: None,
            }
        } else {
            Feed {
                text: &self.shown,
                wake_in: Some(READOUT_INTERVAL - waited),
            }
        }
    }

    /// Draws the value, at most 4 times a second, and asks for one wake-up when a newer value is
    /// waiting. Returns the response of the drawn readout.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        pal: &Palette,
        value: f64,
        unit: Unit,
        size: f32,
        width: f32,
    ) -> Response {
        let (number, suffix) = format_parts(value, unit);
        // The unit is part of what is compared: 999 Hz to 1.00 kHz changes both.
        let key = format!("{number}\u{1}{suffix}");
        let now = ui.input(|i| i.time);
        let feed = self.feed(now, &key);
        if let Some(wait) = feed.wake_in {
            ui.ctx().request_repaint_after_secs(wait as f32);
        }
        let shown = feed.text.to_owned();
        let (n, s) = shown.split_once('\u{1}').unwrap_or((&shown, ""));
        readout_text(ui, pal, n, s, size, width, pal.text)
    }
}

// ---------------------------------------------------------------------------------------------
// The number field
// ---------------------------------------------------------------------------------------------

/// What a [`num_field`] may hold and how it moves.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NumSpec {
    /// The unit: decides decimals and the unit text.
    pub unit: Unit,
    /// Lowest value.
    pub min: f64,
    /// Highest value.
    pub max: f64,
    /// How far one pixel of dragging moves the value.
    pub per_pixel: f64,
    /// How far an arrow key moves the value (Shift: ten times).
    pub step: f64,
    /// Ctrl-click (Cmd on macOS) goes here.
    pub default: Option<f64>,
}

impl NumSpec {
    /// A field for `unit` between `min` and `max`: 400 px of dragging cover the range.
    pub fn new(unit: Unit, min: f64, max: f64) -> Self {
        Self {
            unit,
            min,
            max,
            per_pixel: (max - min) / 400.0,
            step: unit.step(),
            default: None,
        }
    }

    /// The value Ctrl-click resets to.
    pub fn with_default(mut self, v: f64) -> Self {
        self.default = Some(v);
        self
    }

    /// `v` held to the range and rounded to the field's step.
    pub fn snap(&self, v: f64) -> f64 {
        let stepped = if self.step > 0.0 {
            (v / self.step).round() * self.step
        } else {
            v
        };
        // Kill float dust like 0.30000000000000004.
        let stepped = (stepped * 1e9).round() / 1e9;
        stepped.clamp(self.min, self.max)
    }

    /// `v` held to the range only (typed values keep their own decimals).
    pub fn clamp(&self, v: f64) -> f64 {
        v.clamp(self.min, self.max)
    }

    /// "−60.0 to 0.0 dB", for the tooltip and the message when a value was limited.
    pub fn range_text(&self) -> String {
        format!(
            "{} to {}",
            format_value(self.min, self.unit),
            format_value(self.max, self.unit)
        )
    }
}

/// What happened in a field this frame.
#[derive(Clone, Debug)]
pub struct NumResponse {
    /// The field's response (hover, focus, drag).
    pub response: Response,
    /// The value changed (dragged, stepped, reset or typed).
    pub changed: bool,
    /// A typed value was outside the range and was limited to it.
    pub clamped: bool,
    /// A typed value was accepted with Enter (or by leaving the field).
    pub committed: bool,
}

#[derive(Clone, Debug, Default)]
struct FieldState {
    editing: bool,
    buffer: String,
    /// The text was not a number: the field stays open and says so.
    bad: bool,
    /// The last typed value was limited: the edge is `warning` until the next change.
    clamped: bool,
    /// The unrounded value while dragging.
    drag_value: Option<f64>,
    /// The editor was just opened: take focus and select everything.
    fresh: bool,
}

/// A number you can drag, step with the arrow keys, or click to type into. Enter accepts, Esc
/// leaves the old value, and a value outside the range is limited to it (the edge turns amber and
/// the tooltip says why). `label` is the accessible name. Draws in a well, `width` by
/// [`space::CONTROL`].
pub fn num_field(
    ui: &mut Ui,
    pal: &Palette,
    id_salt: impl Hash + std::fmt::Debug,
    label: &str,
    value: &mut f64,
    spec: &NumSpec,
    width: f32,
) -> NumResponse {
    let id = ui.make_persistent_id(id_salt);
    let ctx = ui.ctx().clone();
    let mut st: FieldState = ctx.data(|d| d.get_temp(id)).unwrap_or_default();
    let (rect, _) = ui.allocate_exact_size(vec2(width, space::CONTROL), Sense::hover());
    let mut out_changed = false;
    let mut out_clamped = false;
    let mut out_committed = false;

    let response = if st.editing {
        edit_mode(
            ui,
            pal,
            id,
            rect,
            &mut st,
            value,
            spec,
            &mut out_changed,
            &mut out_clamped,
            &mut out_committed,
        )
    } else {
        view_mode(
            ui,
            pal,
            id,
            rect,
            &mut st,
            value,
            spec,
            &mut out_changed,
            label,
        )
    };
    ctx.data_mut(|d| d.insert_temp(id, st));
    NumResponse {
        response,
        changed: out_changed,
        clamped: out_clamped,
        committed: out_committed,
    }
}

#[allow(clippy::too_many_arguments)]
fn view_mode(
    ui: &mut Ui,
    pal: &Palette,
    id: Id,
    rect: Rect,
    st: &mut FieldState,
    value: &mut f64,
    spec: &NumSpec,
    changed: &mut bool,
    label: &str,
) -> Response {
    let resp = ui.interact(rect, id, Sense::click_and_drag());
    let before = *value;

    // Drag: right or up raises, left or down lowers. Shift is ten times finer.
    if resp.drag_started() {
        st.drag_value = Some(*value);
        st.clamped = false;
    }
    if resp.dragged() {
        let d = resp.drag_delta();
        let fine = if ui.input(|i| i.modifiers.shift) {
            0.1
        } else {
            1.0
        };
        let acc = st.drag_value.get_or_insert(*value);
        *acc = spec.clamp(*acc + f64::from(d.x - d.y) * spec.per_pixel * fine);
        *value = spec.snap(*acc);
        ui.output_mut(|o| o.cursor_icon = egui::CursorIcon::ResizeHorizontal);
    } else {
        st.drag_value = None;
        if resp.hovered() {
            ui.output_mut(|o| o.cursor_icon = egui::CursorIcon::Text);
        }
    }

    // Keyboard on a focused field.
    if resp.has_focus() {
        let mut open = false;
        ui.input_mut(|i| {
            let big = if i.modifiers.shift { 10.0 } else { 1.0 };
            if i.consume_key(egui::Modifiers::NONE, Key::ArrowUp)
                || i.consume_key(egui::Modifiers::SHIFT, Key::ArrowUp)
            {
                *value = spec.snap(*value + spec.step * big);
            }
            if i.consume_key(egui::Modifiers::NONE, Key::ArrowDown)
                || i.consume_key(egui::Modifiers::SHIFT, Key::ArrowDown)
            {
                *value = spec.snap(*value - spec.step * big);
            }
            if i.consume_key(egui::Modifiers::NONE, Key::Enter) {
                open = true;
            }
        });
        if open {
            begin_edit(st, *value, spec);
        }
    }

    // A click opens the editor; Ctrl-click resets.
    if resp.clicked() {
        let reset = ui.input(|i| i.modifiers.command);
        match (reset, spec.default) {
            (true, Some(d)) => {
                *value = spec.snap(d);
                st.clamped = false;
            }
            _ => {
                begin_edit(st, *value, spec);
                resp.request_focus();
            }
        }
    }
    if *value != before {
        *changed = true;
        st.clamped = false;
    }

    // Draw.
    let edge = if st.clamped {
        pal.warning
    } else if resp.hovered() || resp.dragged() {
        pal.text_faint
    } else {
        pal.hairline
    };
    ui.painter().rect(
        rect,
        RADIUS_SM,
        pal.well,
        Stroke::new(1.0, edge),
        StrokeKind::Inside,
    );
    let (number, suffix) = format_parts(*value, spec.unit);
    let pad = space::SM;
    let main_font = font(ui.ctx(), Weight::Medium, size::LABEL);
    let small = font(ui.ctx(), Weight::Regular, size::CAPTION);
    let mut right = rect.right() - pad;
    if !suffix.is_empty() {
        let w = tabular_width(ui.ctx(), &small, suffix);
        paint_tabular(
            ui.painter(),
            pos2(right, rect.center().y),
            Align::Max,
            suffix,
            &small,
            pal.text_dim,
        );
        right -= w;
    }
    paint_tabular(
        ui.painter(),
        pos2(right, rect.center().y),
        Align::Max,
        &number,
        &main_font,
        pal.text,
    );
    focus_ring(ui, pal, rect, RADIUS_SM, &resp);

    let tip = if st.clamped {
        format!("Limited to {}", spec.range_text())
    } else {
        spec.range_text()
    };
    let resp = resp.on_hover_text(tip);
    resp.widget_info(|| WidgetInfo::slider(true, *value, label));
    resp
}

fn begin_edit(st: &mut FieldState, value: f64, spec: &NumSpec) {
    st.editing = true;
    st.fresh = true;
    st.bad = false;
    st.buffer = edit_text(value, spec.unit);
}

#[allow(clippy::too_many_arguments)]
fn edit_mode(
    ui: &mut Ui,
    pal: &Palette,
    id: Id,
    rect: Rect,
    st: &mut FieldState,
    value: &mut f64,
    spec: &NumSpec,
    changed: &mut bool,
    clamped: &mut bool,
    committed: &mut bool,
) -> Response {
    let edit_id = id.with("edit");
    let edge = if st.bad { pal.danger } else { pal.accent };
    ui.painter().rect(
        rect,
        RADIUS_SM,
        pal.well,
        Stroke::new(2.0, edge),
        StrokeKind::Inside,
    );
    let f = font(ui.ctx(), Weight::Medium, size::LABEL);
    let te = ui.put(
        rect.shrink2(vec2(space::SM, 0.0)),
        TextEdit::singleline(&mut st.buffer)
            .id(edit_id)
            .font(f)
            .text_color(pal.text)
            .align(Align2::RIGHT_CENTER)
            .frame(Frame::NONE)
            .margin(Margin::ZERO),
    );
    if st.fresh {
        st.fresh = false;
        te.request_focus();
        let mut s = TextEdit::load_state(ui.ctx(), edit_id).unwrap_or_default();
        s.cursor.set_char_range(Some(CCursorRange::two(
            CCursor::new(0),
            CCursor::new(st.buffer.chars().count()),
        )));
        s.store(ui.ctx(), edit_id);
    }
    let esc = ui.input(|i| i.key_pressed(Key::Escape));
    let enter = ui.input(|i| i.key_pressed(Key::Enter));
    if te.changed() {
        st.bad = false;
    }
    if esc {
        st.editing = false;
        st.bad = false;
        te.surrender_focus();
    } else if te.lost_focus() || (te.has_focus() && enter) {
        match parse_value(&st.buffer, spec.unit) {
            Some(v) => {
                let limited = spec.clamp(v);
                *clamped = limited != v;
                st.clamped = *clamped;
                if limited != *value {
                    *changed = true;
                }
                *value = limited;
                *committed = true;
                st.editing = false;
                te.surrender_focus();
            }
            None if enter => {
                // Enter on something that is not a number: stay and say so.
                st.bad = true;
                te.request_focus();
            }
            None => {
                // Clicked away: leave the old value.
                st.editing = false;
            }
        }
    }
    let resp = if st.bad {
        te.on_hover_text(format!("Not a number. {}", spec.range_text()))
    } else {
        te.on_hover_text(format!(
            "Enter to accept, Esc to cancel. {}",
            spec.range_text()
        ))
    };
    resp.widget_info(|| WidgetInfo::text_edit(true, String::new(), st.buffer.clone(), "Value"));
    resp
}

// ---------------------------------------------------------------------------------------------
// Region headings
// ---------------------------------------------------------------------------------------------

/// MIXER, TRACKS and so on: caption size, upper case, `text_dim`, 0.6 px extra letter spacing.
pub fn region_heading(ui: &mut Ui, pal: &Palette, text: &str) -> Response {
    let mut job = LayoutJob::default();
    job.append(
        &text.to_uppercase(),
        0.0,
        TextFormat {
            font_id: font(ui.ctx(), Weight::Medium, size::CAPTION),
            color: pal.text_dim,
            extra_letter_spacing: 0.6,
            ..Default::default()
        },
    );
    ui.label(job)
}

#[cfg(test)]
mod tests;
