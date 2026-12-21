//! Drawing the mixer: the vertical strips (meter, gain reduction, fader with its dB scale, Mute,
//! Solo, Compare, the voice preset), the picked strip's pane (Simple: tone and presets;
//! Advanced: the chain as cards with numbers from the parameter metadata, Listen, A/B, the Voice
//! EQ curve and the delay line) and the folded meter line. State and sending live in
//! `mixer.rs`; everything here draws with palette roles, a focus ring for the keyboard, an
//! accessible name and value for every fader, meter and slider, and asks for no repaint.

use super::{Chan, Data, MIX, NameFor, Naming, Out, Phase, Target};
use super::{format_value, param_name, preset_text, stage_label};
use crate::icons::Icon;
use crate::look::{self, Palette, RADIUS_SM};
use crate::look_pro::{self, NumSpec, Unit, Weight, size, space};
use crate::studio::state::{StudioAction, recording_delay_ms};
use crate::widgets::{self, Range};
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, EventFilter, FontId, Id, Key, Layout, Modifiers,
    Rect, Response, RichText, Role, ScrollArea, Sense, Stroke, StrokeKind, TextEdit, Ui, UiBuilder,
    WidgetInfo, pos2, text::LayoutJob, vec2,
};
use nv_ipc::{
    MixerChannelMeters, MixerChannelState, MixerGainReduction, MixerParam, MixerParamValue,
    MixerScale, MixerSlot, MixerStage, MixerUnit, MonitorMode, StudioLoudnessTarget,
};
use nv_look::ButtonRole;

/// Space inside a strip.
const PAD: f32 = 8.0;
/// The name line of a strip.
const NAME_H: f32 = 20.0;
/// The button line at the foot of a strip and the lines of the pane.
pub(super) const ROW_H: f32 = 24.0;
/// The lowest level the meters show, in dBFS.
const METER_MIN: f32 = -60.0;
/// Above this the meter turns careful, and above [`CLIP_NEAR`] it turns to failed.
const HOT: f32 = -6.0;
const CLIP_NEAR: f32 = -3.0;
/// The gain reduction bar's full length, in dB.
const GR_RANGE: f32 = 24.0;
/// The fader's range and step (research 05, 5.1).
const FADER: Range = Range {
    min: -60.0,
    max: 12.0,
    step: 0.5,
};
/// The fader law: dB to position (0 bottom, 1 top), more room near 0 dB.
const LAW: [(f32, f32); 6] = [
    (-60.0, 0.0),
    (-40.0, 0.12),
    (-20.0, 0.35),
    (-10.0, 0.55),
    (0.0, 0.8),
    (12.0, 1.0),
];
/// A field in a stage card.
const FIELD_W: f32 = 86.0;
/// A stage card, and the Voice EQ card (wide enough for full titles and side-by-side curve).
pub(super) const CARD_W: f32 = 198.0;
pub(super) const EQ_CARD_W: f32 = 476.0;
/// Horizontal and vertical gap between Advanced stage cards.
const CARD_GAP: f32 = space::SM;
/// Card inner padding (horizontal and vertical; 4 px vertical lets Compressor fit within 1280x720).
const CARD_PAD_X: f32 = 6.0;
const CARD_PAD_Y: f32 = 4.0;
/// Sub-header row height for the Listen chip (separate from the title row).
const SUBHEAD_H: f32 = 18.0;
/// Vertical gap between parameter rows inside an Advanced stage card.
const CARD_ROW_GAP: f32 = 1.0;
/// Minimum Voice EQ frequency-response curve dimensions.
const EQ_CURVE_MIN_W: f32 = 140.0;
const EQ_CURVE_MIN_H: f32 = 76.0;
/// A tone column in Simple at least this wide.
pub(super) const TONE_COL: f32 = 232.0;
/// The widest a Simple tone slider grows.
const TONE_SLIDER_MAX: f32 = 180.0;

// ---------------------------------------------------------------------------------------------
// Small pieces
// ---------------------------------------------------------------------------------------------

fn font(ui: &Ui, w: Weight, s: f32) -> FontId {
    look_pro::font(ui.ctx(), w, s)
}

/// Text on one line in `rect`, cut short with an ellipsis, aligned left or right.
pub(super) fn text_in(
    ui: &Ui,
    rect: Rect,
    text: &str,
    f: FontId,
    colour: Color32,
    align: Align,
) -> Rect {
    let mut job = LayoutJob::simple_singleline(text.to_owned(), f, colour);
    job.wrap = egui::text::TextWrapping::truncate_at_width(rect.width().max(0.0));
    let g = ui.painter().layout_job(job);
    let x = match align {
        Align::Max => rect.right() - g.size().x,
        Align::Center => rect.center().x - g.size().x / 2.0,
        Align::Min => rect.left(),
    };
    let at = pos2(x, rect.center().y - g.size().y / 2.0);
    let r = Rect::from_min_size(at, g.size());
    ui.painter().galley(at, g, colour);
    r
}

/// A label the screen reader can read, drawn in `rect`.
fn label_in(ui: &mut Ui, rect: Rect, id: Id, text: &str, f: FontId, colour: Color32) -> Response {
    let r = text_in(ui, rect, text, f, colour, Align::Min);
    let resp = ui.interact(r, id, Sense::hover());
    resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, text));
    resp
}

/// How wide a chip with `text` is.
fn chip_w(ui: &Ui, text: &str) -> f32 {
    chip_w_sized(ui, text, size::SMALL, space::SM)
}

fn chip_w_sized(ui: &Ui, text: &str, font_size: f32, pad_x: f32) -> f32 {
    ui.painter()
        .layout_no_wrap(
            text.to_owned(),
            font(ui, Weight::Medium, font_size),
            Color32::WHITE,
        )
        .size()
        .x
        + 2.0 * pad_x
}

/// A borderless inline tool button in `rect` (`ButtonRole::Tool`, D17.35): `text` on it,
/// `name` for a screen reader, the accent when `on`. `on` is `Some` for one that toggles.
#[allow(clippy::too_many_arguments)]
pub(super) fn chip(
    ui: &mut Ui,
    pal: &Palette,
    rect: Rect,
    id: Id,
    text: &str,
    name: &str,
    on: Option<bool>,
    enabled: bool,
) -> Response {
    chip_in(
        ui,
        pal,
        rect,
        id,
        text,
        name,
        on,
        enabled,
        size::SMALL,
        false,
    )
}

/// A small pill badge in `rect` (for "Assistant" marks, keeping a subtle resting pill fill).
#[allow(clippy::too_many_arguments)]
fn badge_chip(
    ui: &mut Ui,
    pal: &Palette,
    rect: Rect,
    id: Id,
    text: &str,
    name: &str,
    on: Option<bool>,
    enabled: bool,
    font_size: f32,
) -> Response {
    chip_in(ui, pal, rect, id, text, name, on, enabled, font_size, true)
}

#[allow(clippy::too_many_arguments)]
fn chip_in(
    ui: &mut Ui,
    pal: &Palette,
    rect: Rect,
    id: Id,
    text: &str,
    name: &str,
    on: Option<bool>,
    enabled: bool,
    font_size: f32,
    badge: bool,
) -> Response {
    let resp = ui.interact(
        rect,
        id,
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    if ui.is_rect_visible(rect) {
        let bs = pal.button_style(ButtonRole::Tool);
        let lit = on == Some(true);
        let hovered = enabled && resp.hovered();
        let fill = if lit {
            Some(pal.accent)
        } else if hovered {
            Some(look::color(bs.hover_fill))
        } else if badge {
            Some(pal.raised)
        } else {
            bs.rest_fill.map(look::color)
        };
        let colour = if lit {
            pal.on_accent
        } else if !enabled {
            pal.text_faint
        } else if hovered {
            look::color(bs.text_hover)
        } else if badge {
            pal.text
        } else {
            look::color(bs.text)
        };
        if let Some(fill) = fill {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(RADIUS_SM - 2), fill);
        }
        text_in(
            ui,
            rect.shrink2(vec2(space::XS, 0.0)),
            text,
            font(ui, Weight::Medium, font_size),
            colour,
            Align::Center,
        );
    }
    widgets::focus_ring(ui, pal, rect, RADIUS_SM - 2, &resp);
    resp.widget_info(|| match on {
        Some(on) => WidgetInfo::selected(Role::Button, enabled, on, name),
        None => WidgetInfo::labeled(Role::Button, enabled, name),
    });
    resp
}

/// Chips laid right to left from the right edge of `line`; returns the left edge they reached.
struct RightToLeft {
    x: f32,
    line: Rect,
}

impl RightToLeft {
    fn new(line: Rect) -> Self {
        RightToLeft {
            x: line.right(),
            line,
        }
    }

    /// The next rect `w` wide, or `None` when it would pass `min_x`.
    fn take(&mut self, w: f32, h: f32, min_x: f32) -> Option<Rect> {
        let left = self.x - w;
        if left < min_x {
            return None;
        }
        self.x = left - space::XS;
        Some(Rect::from_min_size(
            pos2(left, self.line.center().y - h / 2.0),
            vec2(w, h),
        ))
    }
}

// ---------------------------------------------------------------------------------------------
// Meters
// ---------------------------------------------------------------------------------------------

/// A meter reading.
#[derive(Clone, Copy, Debug)]
struct Reading {
    peak: f32,
    rms: f32,
    hold: f32,
    lufs_s: Option<f32>,
}

fn db_text(db: f32) -> String {
    look_pro::format_parts(f64::from(db), Unit::Db).0
}

/// Where the mark for a loudness target goes on a dB meter, and its words.
fn target_mark(t: Option<StudioLoudnessTarget>) -> Option<(f32, String)> {
    match t? {
        StudioLoudnessTarget::Lufs {
            integrated_lufs, ..
        } => Some((
            integrated_lufs,
            format!("target {} LUFS", db_text(integrated_lufs)),
        )),
        StudioLoudnessTarget::Rms { rms_db, .. } => {
            Some((rms_db, format!("target {} dB RMS", db_text(rms_db))))
        }
        StudioLoudnessTarget::FollowExport => None,
    }
}

/// The target in words, as `nv-dsp` writes it ("−16 LUFS (−19 mono), ≤ −1 dBTP").
fn target_summary(t: StudioLoudnessTarget) -> String {
    use nv_dsp::LoudnessTarget as L;
    let t = match t {
        StudioLoudnessTarget::FollowExport => L::FollowExport,
        StudioLoudnessTarget::Lufs {
            integrated_lufs,
            mono_lufs,
            tolerance_lu,
            true_peak_max_db,
        } => L::Lufs {
            integrated_lufs,
            mono_lufs,
            tolerance_lu,
            true_peak_max_db,
        },
        StudioLoudnessTarget::Rms {
            rms_db,
            rms_min_db,
            rms_max_db,
            peak_max_db,
            noise_floor_max_db,
        } => L::Rms {
            rms_db,
            rms_min_db,
            rms_max_db,
            peak_max_db,
            noise_floor_max_db,
        },
    };
    t.summary()
}

/// The loudness target sentence shown in meter tooltips and screen-reader descriptions.
fn target_line(t: Option<StudioLoudnessTarget>) -> String {
    match t {
        Some(t) if !matches!(t, StudioLoudnessTarget::FollowExport) => {
            format!("Target {}", target_summary(t))
        }
        _ => "Target follows the export preset".to_owned(),
    }
}

/// Returns `(a11y_value, hover_tooltip)` for a level meter, including its loudness target.
fn meter_words(
    reading: Option<Reading>,
    target: Option<StudioLoudnessTarget>,
    mark_words: Option<&str>,
) -> (String, String) {
    let t_line = target_line(target);
    match reading {
        Some(m) => {
            let mut base = format!("{} dBFS peak, {} dBFS RMS", db_text(m.peak), db_text(m.rms));
            if let Some(l) = m.lufs_s {
                base.push_str(&format!(", {} LUFS short-term", db_text(l)));
            }
            let a11y = match mark_words {
                Some(words) => format!("{base}, {words}"),
                None => base.clone(),
            };
            let tip = format!("{base}\n{t_line}");
            (a11y, tip)
        }
        None => {
            let idle = "Not measuring. The meters run while a take is open.";
            (format!("{idle} {t_line}"), format!("{idle}\n{t_line}"))
        }
    }
}

/// The y of `db` on a vertical meter.
fn meter_y(db: f32, r: Rect) -> f32 {
    let f = (db.clamp(METER_MIN, 0.0) - METER_MIN) / -METER_MIN;
    r.bottom() - f * r.height()
}

/// A vertical meter: peak soft, RMS solid, in fine, careful and failed zones, the hold line and
/// the target mark. A `Meter` for a screen reader, with the numbers and target in words.
#[allow(clippy::too_many_arguments)]
fn vmeter(
    ui: &mut Ui,
    pal: &Palette,
    r: Rect,
    id: Id,
    name: &str,
    reading: Option<Reading>,
    target_full: Option<StudioLoudnessTarget>,
) {
    let target = target_mark(target_full);
    let resp = ui.interact(r, id, Sense::hover());
    if ui.is_rect_visible(r) {
        let p = ui.painter();
        p.rect_filled(r, CornerRadius::same(2), pal.well);
        if let Some(m) = reading {
            let zones = [
                (METER_MIN, HOT, pal.success),
                (HOT, CLIP_NEAR, pal.warning),
                (CLIP_NEAR, 0.0, pal.danger),
            ];
            for (lo, hi, colour) in zones {
                for (level, fill) in [(m.peak, colour.gamma_multiply(0.45)), (m.rms, colour)] {
                    let end = level.min(hi);
                    if end > lo {
                        let z =
                            Rect::from_x_y_ranges(r.x_range(), meter_y(end, r)..=meter_y(lo, r));
                        p.rect_filled(z, CornerRadius::ZERO, fill);
                    }
                }
            }
            if m.hold > METER_MIN {
                p.hline(r.x_range(), meter_y(m.hold, r), Stroke::new(2.0, pal.text));
            }
        }
        if let Some((db, _)) = &target {
            let y = meter_y(*db, r);
            p.hline(
                r.left() - 3.0..=r.right() + 3.0,
                y,
                Stroke::new(1.0, pal.text),
            );
        }
    }
    let (a11y_text, tip) = meter_words(
        reading,
        target_full,
        target.as_ref().map(|(_, w)| w.as_str()),
    );
    let resp = resp.on_hover_text(&tip);
    resp.widget_info(|| {
        let mut info = WidgetInfo::labeled(Role::Meter, true, name);
        info.value = reading.map(|m| f64::from(m.peak));
        info.current_text_value = Some(a11y_text.clone());
        info
    });
    ui.ctx().accesskit_node_builder(resp.id, |node| {
        node.set_min_numeric_value(f64::from(METER_MIN));
        node.set_max_numeric_value(0.0);
    });
}

/// The dB scale beside a vertical meter: labels that never touch.
fn vscale(ui: &Ui, pal: &Palette, r: Rect, meter: Rect) {
    let f = font(ui, Weight::Regular, size::CAPTION);
    let mut placed: Vec<f32> = Vec::new();
    for db in [0.0, -12.0, -24.0, -48.0, -6.0, -18.0, -36.0, -3.0] {
        let y = meter_y(db, meter);
        if placed.iter().any(|p| (p - y).abs() < size::CAPTION + 1.0) {
            continue;
        }
        placed.push(y);
        let t = db_text(db).trim_end_matches(".0").to_owned();
        look_pro::paint_tabular(
            ui.painter(),
            pos2(r.right(), y),
            Align::Max,
            &t,
            &f,
            pal.text_faint,
        );
    }
}

/// The gain reduction: a thin bar hanging from the top, in `text_dim` (not a fault, research 05,
/// 5.4). A `Meter` of its own.
fn grbar(
    ui: &mut Ui,
    pal: &Palette,
    r: Rect,
    id: Id,
    name: &str,
    gr: Option<f32>,
    whose: Option<&str>,
) {
    let resp = ui.interact(r, id, Sense::hover());
    if ui.is_rect_visible(r) {
        let p = ui.painter();
        p.rect_filled(r, CornerRadius::same(1), pal.well);
        if let Some(g) = gr {
            let len = (-g).clamp(0.0, GR_RANGE) / GR_RANGE * r.height();
            if len > 0.0 {
                let bar = Rect::from_min_max(r.min, pos2(r.right(), r.top() + len));
                p.rect_filled(bar, CornerRadius::same(1), pal.text_dim);
            }
        }
    }
    let text = match (gr, whose) {
        (Some(g), Some(w)) => format!("{} dB gain reduction. {w}", db_text(g)),
        (Some(g), None) => format!("{} dB gain reduction", db_text(g)),
        (None, _) => "Not measuring".to_owned(),
    };
    let resp = resp.on_hover_text(&text);
    resp.widget_info(|| {
        let mut info = WidgetInfo::labeled(Role::Meter, true, name);
        info.value = gr.map(f64::from);
        info.current_text_value = Some(text.clone());
        info
    });
    ui.ctx().accesskit_node_builder(resp.id, |node| {
        node.set_min_numeric_value(-f64::from(GR_RANGE));
        node.set_max_numeric_value(0.0);
    });
}

/// A small horizontal meter for the folded line.
fn hmeter(
    ui: &mut Ui,
    pal: &Palette,
    r: Rect,
    id: Id,
    name: &str,
    reading: Option<Reading>,
    target_full: Option<StudioLoudnessTarget>,
) {
    let target = target_mark(target_full);
    let resp = ui.interact(r, id, Sense::hover());
    if ui.is_rect_visible(r) {
        let p = ui.painter();
        p.rect_filled(r, CornerRadius::same(2), pal.well);
        if let Some(m) = reading {
            let x = |db: f32| {
                r.left() + (db.clamp(METER_MIN, 0.0) - METER_MIN) / -METER_MIN * r.width()
            };
            let colour = if m.peak > CLIP_NEAR {
                pal.danger
            } else if m.peak > HOT {
                pal.warning
            } else {
                pal.success
            };
            p.rect_filled(
                Rect::from_x_y_ranges(r.left()..=x(m.peak), r.y_range()),
                CornerRadius::same(2),
                colour.gamma_multiply(0.45),
            );
            p.rect_filled(
                Rect::from_x_y_ranges(r.left()..=x(m.rms), r.y_range()),
                CornerRadius::same(2),
                colour,
            );
        }
    }
    let (a11y_text, tip) = meter_words(
        reading,
        target_full,
        target.as_ref().map(|(_, w)| w.as_str()),
    );
    let resp = resp.on_hover_text(&tip);
    resp.widget_info(|| {
        let mut info = WidgetInfo::labeled(Role::Meter, true, name);
        info.value = reading.map(|m| f64::from(m.peak));
        info.current_text_value = Some(a11y_text.clone());
        info
    });
    ui.ctx().accesskit_node_builder(resp.id, |node| {
        node.set_min_numeric_value(f64::from(METER_MIN));
        node.set_max_numeric_value(0.0);
    });
}

// ---------------------------------------------------------------------------------------------
// The fader
// ---------------------------------------------------------------------------------------------

/// The fader's position (0 bottom, 1 top) for a level in dB.
pub(super) fn fader_pos(db: f32) -> f32 {
    let db = db.clamp(FADER.min, FADER.max);
    for w in LAW.windows(2) {
        let ((d0, p0), (d1, p1)) = (w[0], w[1]);
        if db <= d1 {
            return p0 + (db - d0) / (d1 - d0) * (p1 - p0);
        }
    }
    1.0
}

/// The level in dB for a fader position.
pub(super) fn fader_db(pos: f32) -> f32 {
    let pos = pos.clamp(0.0, 1.0);
    for w in LAW.windows(2) {
        let ((d0, p0), (d1, p1)) = (w[0], w[1]);
        if pos <= p1 {
            return d0 + (pos - p0) / (p1 - p0) * (d1 - d0);
        }
    }
    FADER.max
}

/// A vertical fader: drag the knob (relative, so a click never jumps), double-click for 0 dB,
/// arrows in 0.5 dB steps (Shift: 5 dB), Page Up/Down, Home and End. A `Slider` named `name`.
pub(super) fn vfader(
    ui: &mut Ui,
    pal: &Palette,
    r: Rect,
    id: Id,
    name: &str,
    value: &mut f32,
) -> Response {
    let mut resp = ui.interact(r, id, Sense::click_and_drag());
    let before = *value;
    let track = Rect::from_center_size(r.center(), vec2(4.0, r.height() - 10.0));
    let pos_key = id.with("pos");
    if resp.drag_started() {
        ui.data_mut(|d| d.insert_temp(pos_key, fader_pos(*value)));
    }
    if resp.dragged() {
        let dy = resp.drag_delta().y;
        let fine = if ui.input(|i| i.modifiers.shift) {
            0.2
        } else {
            1.0
        };
        let p: f32 = ui
            .data(|d| d.get_temp(pos_key))
            .unwrap_or(fader_pos(*value));
        let p = (p - dy / track.height().max(1.0) * fine).clamp(0.0, 1.0);
        ui.data_mut(|d| d.insert_temp(pos_key, p));
        *value = FADER.snap(fader_db(p));
    }
    if resp.double_clicked() {
        *value = 0.0;
    }
    if resp.has_focus() {
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                id,
                EventFilter {
                    vertical_arrows: true,
                    horizontal_arrows: true,
                    ..Default::default()
                },
            );
        });
        let shift = ui.input(|i| i.modifiers.shift);
        for key in [
            Key::ArrowUp,
            Key::ArrowDown,
            Key::ArrowLeft,
            Key::ArrowRight,
            Key::PageUp,
            Key::PageDown,
            Key::Home,
            Key::End,
        ] {
            if ui.input(|i| i.key_pressed(key))
                && let Some(v) = widgets::key_step(FADER, *value, key, shift)
            {
                *value = v;
            }
        }
    }
    if *value != before {
        resp.mark_changed();
    }
    if ui.is_rect_visible(r) {
        let p = ui.painter();
        let y = |db: f32| track.bottom() - fader_pos(db) * track.height();
        for db in [12.0, 6.0, 0.0, -6.0, -12.0, -24.0, -40.0, -60.0] {
            let w = if db == 0.0 { 7.0 } else { 4.0 };
            let yy = y(db);
            p.hline(
                track.left() - w..=track.left() - 2.0,
                yy,
                Stroke::new(1.0, pal.text_faint),
            );
            p.hline(
                track.right() + 2.0..=track.right() + w,
                yy,
                Stroke::new(1.0, pal.text_faint),
            );
        }
        p.rect_filled(track, CornerRadius::same(2), pal.well);
        let ky = y(*value);
        p.rect_filled(
            Rect::from_min_max(pos2(track.left(), ky), track.max),
            CornerRadius::same(2),
            pal.accent,
        );
        let knob =
            Rect::from_center_size(pos2(track.center().x, ky), vec2(r.width().min(22.0), 10.0));
        let fill = if resp.hovered() || resp.dragged() {
            pal.hover
        } else {
            pal.raised
        };
        p.rect(
            knob,
            CornerRadius::same(3),
            fill,
            Stroke::new(1.0, pal.hairline),
            StrokeKind::Inside,
        );
        p.hline(knob.x_range().shrink(4.0), ky, Stroke::new(1.0, pal.text));
    }
    widgets::focus_ring(ui, pal, r, RADIUS_SM, &resp);
    let text = format_value(MixerUnit::Db, *value);
    let resp = resp.on_hover_text(format!("{name}: {text}. Double-click for 0 dB."));
    resp.widget_info(|| {
        let mut info = WidgetInfo::slider(true, f64::from(*value), name);
        info.current_text_value = Some(text.clone());
        info
    });
    ui.ctx().accesskit_node_builder(resp.id, |node| {
        node.set_min_numeric_value(f64::from(FADER.min));
        node.set_max_numeric_value(f64::from(FADER.max));
        node.set_numeric_value_step(f64::from(FADER.step));
    });
    resp
}

// ---------------------------------------------------------------------------------------------
// The strips
// ---------------------------------------------------------------------------------------------

/// Draws every strip into `rect`, scrolling sideways when they do not fit. Returns the strip the
/// person picked, if any.
#[allow(clippy::too_many_arguments)]
pub(super) fn strips(
    ui: &mut Ui,
    pal: &Palette,
    rect: Rect,
    strip_w: f32,
    d: &Data<'_>,
    chans: &[Chan<'_>],
    selected: &str,
    out: &mut Out<'_>,
) -> Option<String> {
    let mut picked = None;
    let mut child = ui.new_child(
        UiBuilder::new()
            .id_salt("mixer-strips")
            .max_rect(rect)
            .layout(Layout::left_to_right(Align::Min)),
    );
    widgets::norse_scroll(
        &mut child,
        pal,
        ScrollArea::horizontal()
            .id_salt("mixer-strips-scroll")
            .auto_shrink([false, false]),
        |ui| {
            ui.spacing_mut().item_spacing.x = space::SM;
            let strip_h = ui.available_height().max(0.0);
            for c in chans {
                let (r, _) = ui.allocate_exact_size(vec2(strip_w, strip_h), Sense::hover());
                if strip(ui, pal, r, d, *c, c.id() == selected, out) {
                    picked = Some(c.id().to_owned());
                }
            }
        },
    );
    picked
}

/// One strip in `rect`. Returns true when its name was clicked (pick it).
fn strip(
    ui: &mut Ui,
    pal: &Palette,
    rect: Rect,
    d: &Data<'_>,
    c: Chan<'_>,
    selected: bool,
    out: &mut Out<'_>,
) -> bool {
    let id = c.id();
    let label = c.label();
    ui.painter().rect(
        rect,
        CornerRadius::same(RADIUS_SM),
        Color32::TRANSPARENT,
        Stroke::new(
            1.0,
            if selected {
                pal.text_faint
            } else {
                pal.hairline
            },
        ),
        StrokeKind::Inside,
    );
    let mut s = ui.new_child(
        UiBuilder::new()
            .id_salt(("strip", id))
            .max_rect(rect)
            .layout(Layout::top_down(Align::Min))
            .accessibility_role(Role::Group)
            .accessibility_label(format!("{label} strip")),
    );
    widgets::group_bounds(&s, rect);
    let s = &mut s;
    let inner = rect.shrink(PAD);
    let base = Id::unique(("mixer-strip", id));

    // The name: pick the strip. The accent mark shows which is picked.
    let name_r = Rect::from_min_size(inner.min, vec2(inner.width(), NAME_H));
    let mut right = RightToLeft::new(name_r);
    let mut picked = false;
    if let Some(mark) = out.ui.mark_of(id, out.now).cloned() {
        let can_undo = out.ui.last_by_agent
            && d.mixer.can_undo
            && (mark.step_id.is_none() || mark.step_id == out.ui.last_agent_step);
        let w = chip_w(s, "Assistant");
        if let Some(r) = right.take(w, 18.0, name_r.left() + 24.0) {
            let tip = if can_undo {
                format!("The assistant changed {}. Click to undo it.", mark.what)
            } else {
                format!(
                    "The assistant changed {}. Undo it from the history.",
                    mark.what
                )
            };
            let resp = badge_chip(
                s,
                pal,
                r,
                base.with("mark"),
                "Assistant",
                "Changed by the assistant",
                None,
                can_undo,
                size::SMALL,
            );
            let resp = if can_undo {
                resp.on_hover_text(&tip)
            } else {
                resp.on_disabled_hover_text(&tip)
            };
            if resp.clicked() {
                out.change(id, StudioAction::MixerUndo);
                out.ui.marks.retain(|m| m.channel != id);
            }
        }
    } else if d.connected(id) == Some(false) {
        let w = chip_w(s, "Not connected") - 2.0 * space::SM;
        if let Some(r) = right.take(w, NAME_H, name_r.left() + 24.0) {
            label_in(
                s,
                r,
                base.with("off"),
                "Not connected",
                font(s, Weight::Regular, size::SMALL),
                pal.warning,
            )
            .on_hover_text("The transmitter is off or out of range. Turn it on.");
        }
    }
    // The voice effect's badge (D17.57): only that one is on; the Live tab has the controls.
    if let Some(fx) = d.voice_fx.iter().find(|f| f.channel == id) {
        fx_badge(
            s,
            pal,
            &mut right,
            name_r.left() + 24.0,
            base,
            label,
            fx,
            out,
        );
    }
    let name_rect = Rect::from_min_max(name_r.min, pos2(right.x, name_r.bottom()));
    let resp = s.interact(name_rect, base.with("name"), Sense::click());
    if selected {
        let m = Rect::from_min_size(
            pos2(rect.left() + 1.0, name_r.center().y - 9.0),
            vec2(3.0, 18.0),
        );
        s.painter()
            .rect_filled(m, CornerRadius::same(1), pal.accent);
    }
    text_in(
        s,
        name_rect,
        label,
        font(s, Weight::SemiBold, size::LABEL),
        pal.text,
        Align::Min,
    );
    widgets::focus_ring(s, pal, name_rect, RADIUS_SM - 2, &resp);
    let resp = resp.on_hover_text(format!("Show the settings of {label}"));
    resp.widget_info(|| WidgetInfo::selected(Role::Button, true, selected, label));
    if resp.clicked() {
        picked = true;
    }

    // The voice, "In the mic", or the mix's loudness.
    let voice_r = Rect::from_min_size(
        pos2(inner.left(), name_r.bottom() + space::XS),
        vec2(inner.width(), space::CONTROL),
    );
    match c {
        Chan::Input(ch) if ch.software_processing_allowed => {
            voice_picker(s, pal, voice_r, d, ch, out)
        }
        Chan::Input(ch) => {
            let r = label_in(
                s,
                voice_r,
                base.with("in-mic"),
                "In the mic",
                font(s, Weight::Medium, size::SMALL),
                pal.text_dim,
            );
            r.on_hover_text(format!(
                "{} does its processing in the microphone, so Voice leaves its sound \
                 alone. Set it with a profile on the Device tab.",
                ch.label
            ));
        }
        Chan::Mix => mix_loudness(s, pal, voice_r, base, d, out),
    }

    // The foot: Mute, Solo and Compare, or the mix limiter.
    let foot = Rect::from_min_max(pos2(inner.left(), inner.bottom() - ROW_H), inner.max);
    match c {
        Chan::Input(ch) => strip_buttons(s, pal, foot, ch, d, out),
        Chan::Mix => limiter_switch(s, pal, foot, d, out),
    }

    // The meter, the gain reduction and the fader.
    let row = Rect::from_min_max(
        pos2(inner.left(), voice_r.bottom() + space::SM),
        pos2(inner.right(), foot.top() - space::SM),
    );
    if row.height() >= 32.0 {
        meter_row(s, pal, row, d, c, out);
    }
    picked
}

/// "FX", lit, while a voice effect is on, or "FX muted" when it failed and silenced the channel
/// ("FX" when there is no room): opens the Live tab.
#[allow(clippy::too_many_arguments)]
fn fx_badge(
    ui: &mut Ui,
    pal: &Palette,
    right: &mut RightToLeft,
    min_x: f32,
    base: Id,
    label: &str,
    fx: &crate::studio::StripFx,
    out: &mut Out<'_>,
) {
    let (texts, name, tip): (&[&str], _, _) = if fx.muted {
        (
            &["FX muted", "FX"],
            format!("{label} is muted: its voice effect stopped. Open the Live tab"),
            format!(
                "The voice effect {} stopped and {label} is muted. Click to choose what to do on \
                 the Live tab.",
                fx.effect
            ),
        )
    } else {
        (
            &["FX"],
            format!(
                "Voice effect {} is on for {label}. Open the Live tab",
                fx.effect
            ),
            format!(
                "The voice effect {} is on for {label}. Change it on the Live tab.",
                fx.effect
            ),
        )
    };
    for text in texts {
        let w = chip_w(ui, text);
        if let Some(r) = right.take(w, 18.0, min_x) {
            let on = (!fx.muted).then_some(true);
            let id = base.with("fx");
            let resp = badge_chip(ui, pal, r, id, text, &name, on, true, size::SMALL);
            if fx.muted {
                ui.painter().rect_stroke(
                    r,
                    CornerRadius::same(RADIUS_SM - 2),
                    Stroke::new(1.0, pal.warning),
                    StrokeKind::Inside,
                );
            }
            if resp.on_hover_text(tip).clicked() {
                out.ask(StudioAction::OpenLive);
            }
            return;
        }
    }
}

/// How the mix meter is measured now (`docs/mcp.md`, `mixer_meters`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MixMeasure {
    /// No reading: no take is open.
    Idle,
    /// While a take with a Mix track records, the engine measures what it writes to Mix.wav and
    /// sends the take's integrated loudness with it (`lufs_i`).
    MixWav,
    /// Otherwise the mix meter is an estimate from the loudest audible channel and the faders.
    Estimated,
}

impl MixMeasure {
    pub(super) fn of(m: Option<&MixerChannelMeters>) -> Self {
        match m {
            None => MixMeasure::Idle,
            Some(m) if m.lufs_i.is_some() => MixMeasure::MixWav,
            Some(_) => MixMeasure::Estimated,
        }
    }
}

/// What the mix strip says while its meter is an estimate.
pub(super) const ESTIMATED_TIP: &str = "Estimated from the loudest channel and the faders. \
                                         Measured only while a take with a Mix track records.";

/// The mix strip's loudness line: while Mix.wav is recorded the take's integrated loudness
/// ("Take −16.2 LUFS"), otherwise the short-term loudness, marked "Estimated" while it is one.
fn mix_loudness(ui: &mut Ui, pal: &Palette, r: Rect, base: Id, d: &Data<'_>, out: &mut Out<'_>) {
    let m = d.meter(MIX);
    let how = MixMeasure::of(m);
    let (caption, value, tip, name) = match how {
        MixMeasure::MixWav => {
            let l = m
                .and_then(|m| m.lufs_i)
                .map_or(f32::NAN, |v| out.slow("mix-lufs-i", v));
            let short = m.and_then(|m| m.lufs_s).map_or_else(
                || "\u{2013}".to_owned(),
                |v| look_pro::format_value(f64::from(v), Unit::Lufs),
            );
            let (n, suffix) = look_pro::format_parts(f64::from(l), Unit::Lufs);
            (
                "Take",
                format!("{n}{suffix}"),
                format!(
                    "The take's integrated loudness so far, measured on what is written to \
                     Mix.wav. Short-term: {short}."
                ),
                format!("Mix take {n}{suffix}"),
            )
        }
        MixMeasure::Estimated | MixMeasure::Idle => {
            let l = m
                .and_then(|m| m.lufs_s)
                .map_or(f32::NAN, |v| out.slow("mix-lufs", v));
            let (n, suffix) = look_pro::format_parts(f64::from(l), Unit::Lufs);
            if how == MixMeasure::Estimated {
                (
                    "Estimated",
                    format!("{n}{suffix}"),
                    format!("Short-term loudness. {ESTIMATED_TIP}"),
                    format!("Mix short-term {n}{suffix}, estimated"),
                )
            } else {
                (
                    "Short-term",
                    format!("{n}{suffix}"),
                    "The mix's short-term loudness. It is measured while a take is open."
                        .to_owned(),
                    format!("Mix short-term {n}{suffix}"),
                )
            }
        }
    };
    let value_font = font(ui, Weight::Medium, size::SMALL);
    let value_w = look_pro::tabular_width(ui.ctx(), &value_font, &value);
    let cap_r = Rect::from_min_max(r.min, pos2(r.right() - value_w - space::XS, r.bottom()));
    text_in(
        ui,
        cap_r,
        caption,
        font(ui, Weight::Regular, size::SMALL),
        if how == MixMeasure::Estimated {
            pal.text_faint
        } else {
            pal.text_dim
        },
        Align::Min,
    );
    let resp = ui.interact(r, base.with("lufs"), Sense::hover());
    look_pro::paint_tabular(
        ui.painter(),
        pos2(r.right(), r.center().y),
        Align::Max,
        &value,
        &value_font,
        pal.text,
    );
    resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, &name));
    resp.on_hover_text(tip);
}

/// The voice preset picker of a strip.
fn voice_picker(
    ui: &mut Ui,
    pal: &Palette,
    r: Rect,
    d: &Data<'_>,
    ch: &MixerChannelState,
    out: &mut Out<'_>,
) {
    let shown = preset_text(d, ch);
    let mut c = ui.new_child(
        UiBuilder::new()
            .max_rect(r)
            .layout(Layout::left_to_right(Align::Center)),
    );
    c.set_clip_rect(r.intersect(ui.clip_rect()));
    c.spacing_mut().button_padding.x = space::SM;
    let mut selected_job = LayoutJob::simple_singleline(
        shown.clone(),
        font(&c, Weight::Medium, size::SMALL),
        pal.text,
    );
    selected_job.wrap = egui::text::TextWrapping::truncate_at_width((r.width() - 32.0).max(24.0));
    let inner = egui::ComboBox::from_id_salt(("mixer-voice", &ch.channel))
        .selected_text(selected_job)
        .width(r.width())
        .show_ui(&mut c, |ui| {
            let mut own = false;
            for p in &d.presets {
                if !p.builtin && !own {
                    own = true;
                    ui.separator();
                    ui.label(
                        RichText::new("Your presets")
                            .font(font(ui, Weight::Medium, size::CAPTION))
                            .color(pal.text_dim),
                    );
                }
                let on = ch.preset.as_deref() == Some(p.id.as_str());
                let mut tip = p.style.clone();
                if !matches!(p.target, StudioLoudnessTarget::FollowExport) {
                    tip.push_str(&format!("\nTarget: {}", target_summary(p.target)));
                }
                if ui
                    .selectable_label(on && !ch.preset_edited, &p.name)
                    .on_hover_text(tip)
                    .clicked()
                {
                    out.change(
                        &ch.channel,
                        StudioAction::ApplyVoicePreset {
                            channel: ch.channel.clone(),
                            preset: p.id.clone(),
                        },
                    );
                }
            }
        });
    let name = format!("{} voice", ch.label);
    inner.response.widget_info(|| {
        let mut info = WidgetInfo::labeled(Role::ComboBox, true, &name);
        info.current_text_value = Some(shown.clone());
        info
    });
    let _ = pal;
}

/// Mute, Solo and (with software stages) Compare.
fn strip_buttons(
    ui: &mut Ui,
    pal: &Palette,
    foot: Rect,
    ch: &MixerChannelState,
    d: &Data<'_>,
    out: &mut Out<'_>,
) {
    let mute_hint = d.mute_hint.as_str();
    let base = Id::unique(("mixer-strip", &ch.channel));
    let mut x = foot.left();
    let h = ROW_H;
    let square = h + 4.0;
    let mut next = |w: f32| {
        let r = Rect::from_min_size(pos2(x, foot.top()), vec2(w, h));
        x += w + space::XS;
        r
    };
    let mute = chip(
        ui,
        pal,
        next(square),
        base.with("mute"),
        "M",
        &format!("Mute {}", ch.label),
        Some(ch.mute),
        true,
    )
    .on_hover_text(mute_hint);
    if mute.clicked() {
        out.change(
            &ch.channel,
            StudioAction::MixerControl {
                channel: ch.channel.clone(),
                fader_db: None,
                pan: None,
                mute: Some(!ch.mute),
                solo: None,
            },
        );
    }
    let solo = chip(
        ui,
        pal,
        next(square),
        base.with("solo"),
        "S",
        &format!("Solo {}", ch.label),
        Some(ch.solo),
        true,
    )
    .on_hover_text("Solo changes only what you hear, never the recording.");
    if solo.clicked() {
        out.change(
            &ch.channel,
            StudioAction::MixerControl {
                channel: ch.channel.clone(),
                fader_db: None,
                pan: None,
                mute: None,
                solo: Some(!ch.solo),
            },
        );
    }
    if ch.software_processing_allowed {
        let left = foot.right() - x;
        let text = if left >= chip_w(ui, "Compare") {
            "Compare"
        } else {
            "C"
        };
        let w = left.min(chip_w(ui, "Compare")).max(square);
        let r = Rect::from_min_size(pos2(x, foot.top()), vec2(w, h));
        if r.right() <= foot.right() + 0.5 {
            compare_button(ui, pal, r, ch, text, hearing_block(d, &ch.channel), out);
        }
    }
}

/// Why Compare and Listen cannot be heard for `channel` now, or `None` when they can: the
/// service plays them only on the "Processed, low delay" path of the microphone test (F4).
pub(super) fn hearing_block(d: &Data<'_>, channel: &str) -> Option<&'static str> {
    let device = channel
        .strip_suffix("/tx1")
        .or_else(|| channel.strip_suffix("/tx2"))
        .unwrap_or(channel);
    match d.monitors.iter().find(|m| m.device == device) {
        Some(m) if m.enabled && m.mode == MonitorMode::ProcessedLowLatency => None,
        Some(m) if m.enabled => Some(
            "you are listening Direct, which is the raw microphone. Choose \u{201c}Processed, \
             low delay\u{201d} in the microphone test.",
        ),
        _ => Some(
            "you are not listening to this microphone. Choose \u{201c}Processed, low \
             delay\u{201d} in the microphone test to hear it.",
        ),
    }
}

/// Compare: hold to hear the channel without its processing. Only what you hear.
fn compare_button(
    ui: &mut Ui,
    pal: &Palette,
    r: Rect,
    ch: &MixerChannelState,
    text: &str,
    blocked: Option<&'static str>,
    out: &mut Out<'_>,
) {
    let channel = &ch.channel;
    let is_on = ch.compare || out.ui.compare.as_deref() == Some(channel.as_str());
    // Compare is heard only in "Processed, low delay" (F4). A Compare that is already on can
    // still be switched off.
    let usable = blocked.is_none() || is_on;
    let was_held = out.ui.compare_held.as_deref() == Some(channel.as_str());
    let resp = chip(
        ui,
        pal,
        r,
        Id::unique(("mixer-compare", channel)),
        text,
        &format!("Compare {}", ch.label),
        Some(is_on),
        usable,
    )
    .on_hover_text(match blocked.filter(|_| !is_on) {
        Some(why) => format!("Compare is not available: {why}"),
        None => "Hold to hear this channel without its processing. Only what you hear changes; \
                 the recorded file never does."
            .to_owned(),
    });
    let held = usable
        && (resp.is_pointer_button_down_on()
            || (resp.has_focus()
                && ui.input(|i| i.key_down(Key::Space) || i.key_down(Key::Enter))));
    if held && !was_held && !is_on {
        if let Some(other) = out.ui.compare_held.take() {
            out.ask(StudioAction::MixerCompare {
                channel: other,
                on: false,
            });
        }
        out.ui.compare_held = Some(channel.clone());
        out.ui.compare = Some(channel.clone());
        out.ask(StudioAction::MixerCompare {
            channel: channel.clone(),
            on: true,
        });
    } else if !held && was_held {
        out.ui.compare_held = None;
        if out.ui.compare.as_deref() == Some(channel.as_str()) {
            out.ui.compare = None;
        }
        out.ask(StudioAction::MixerCompare {
            channel: channel.clone(),
            on: false,
        });
    } else if resp.clicked() && is_on && !was_held {
        if out.ui.compare.as_deref() == Some(channel.as_str()) {
            out.ui.compare = None;
        }
        out.ask(StudioAction::MixerCompare {
            channel: channel.clone(),
            on: false,
        });
    }
    if out.ui.compare_held.as_deref() == Some(channel.as_str()) {
        out.ui.compare_drawn = true;
    }
}

/// "Limit at −1.0 dB" on the mix strip (the only processing on a PodMic USB, D17.6).
fn limiter_switch(ui: &mut Ui, pal: &Palette, foot: Rect, d: &Data<'_>, out: &mut Out<'_>) {
    let (Some(on_p), ceiling) = (
        d.mix_param("mix-limiter.enabled"),
        d.mix_param("mix-limiter.ceiling"),
    ) else {
        return;
    };
    let mut on = on_p.value >= 0.5;
    let r = Rect::from_min_size(
        pos2(foot.left(), foot.center().y - widgets::SWITCH.y / 2.0),
        widgets::SWITCH,
    );
    let text = format!(
        "Limit at {}",
        format_value(MixerUnit::Db, ceiling.map_or(-1.0, |c| c.value))
    );
    let resp = widgets::switch_at(
        ui,
        pal,
        r,
        Id::unique("mixer-limiter"),
        &text,
        &mut on,
        on_p.writable,
    )
    .on_hover_text("Keeps the mix from clipping. It sits on the mix, not on each channel.");
    if resp.changed() {
        out.change(
            MIX,
            StudioAction::MixerSet {
                channel: MIX.into(),
                param: on_p.id.clone(),
                value: if on { 1.0 } else { 0.0 },
            },
        );
    }
    let t = Rect::from_min_max(pos2(r.right() + space::SM, foot.top()), foot.max);
    text_in(
        ui,
        t,
        &text,
        font(ui, Weight::Regular, size::SMALL),
        pal.text_dim,
        Align::Min,
    );
}

/// The meter with its scale, the gain reduction, the fader and the numbers beside them.
fn meter_row(ui: &mut Ui, pal: &Palette, row: Rect, d: &Data<'_>, c: Chan<'_>, out: &mut Out<'_>) {
    let id = c.id();
    let label = c.label();
    let base = Id::unique(("mixer-strip", id));
    let m = d.meter(id);
    let span = Rect::from_min_max(
        pos2(row.left(), row.top() + 6.0),
        pos2(row.right(), row.bottom() - 6.0),
    );
    let scale = Rect::from_min_max(span.min, pos2(span.left() + 22.0, span.bottom()));
    let meter = Rect::from_min_max(
        pos2(scale.right() + 3.0, span.top()),
        pos2(scale.right() + 13.0, span.bottom()),
    );
    let has_gr = c.software();
    let gr_r = Rect::from_min_max(
        pos2(meter.right() + 2.0, span.top()),
        pos2(meter.right() + 6.0, span.bottom()),
    );
    let fader_left = if has_gr { gr_r.right() } else { meter.right() } + 10.0;
    let fader = Rect::from_min_max(
        pos2(fader_left, row.top()),
        pos2(fader_left + 24.0, row.bottom()),
    );
    let nums = Rect::from_min_max(
        pos2(fader.right() + 8.0, span.top()),
        pos2(row.right(), span.bottom()),
    );

    let reading = m.map(|m| Reading {
        peak: m.peak_db,
        rms: m.rms_db,
        hold: out.hold(&format!("{id}|hold"), m.peak_db),
        lufs_s: m.lufs_s,
    });
    vscale(ui, pal, scale, meter);
    vmeter(
        ui,
        pal,
        meter,
        base.with("meter"),
        &format!("{label} meter"),
        reading,
        d.target(id),
    );
    let gr = m.map(|m| match c {
        Chan::Input(_) => simple_gr(&m.reduction),
        Chan::Mix => m.reduction.mix_limiter_db.min(0.0),
    });
    // Whose gain reduction the mix shows: the limiter on Mix.wav while it is recorded, else the
    // limiter on what you hear.
    let gr_whose = match (c, MixMeasure::of(m)) {
        (Chan::Mix, MixMeasure::MixWav) => Some("Limiter on Mix.wav"),
        (Chan::Mix, MixMeasure::Estimated) => {
            Some("Limiter on what you hear (estimated; measured on Mix.wav while it records)")
        }
        _ => None,
    };
    if has_gr {
        grbar(
            ui,
            pal,
            gr_r,
            base.with("gr"),
            &format!("{label} gain reduction"),
            gr,
            gr_whose,
        );
    }

    // The fader.
    let service = match c {
        Chan::Input(ch) => ch.fader_db,
        Chan::Mix => d.mixer.mix_fader_db,
    };
    let target = Target::Fader(id.to_owned());
    let mut v = out.shown(&target, service);
    let resp = vfader(
        ui,
        pal,
        fader,
        base.with("fader"),
        &format!("{label} level"),
        &mut v,
    );
    if let Some(phase) = Phase::of(&resp, resp.changed()) {
        out.send(&target, v, phase);
    }

    // The numbers, top to bottom: the peak and the gain reduction at 4 Hz, and the fader's
    // level. The gain reduction gives way when the row is low.
    if nums.width() >= 40.0 {
        let f = font(ui, Weight::Medium, size::SMALL);
        let small = font(ui, Weight::Regular, size::CAPTION);
        let line = size::SMALL + 2.0;
        let top = nums.top() + line / 2.0;
        let bottom = nums.bottom() - line / 2.0;
        let x = nums.right();
        let peak = m.map_or(f32::NAN, |m| out.slow(&format!("{id}|peak"), m.peak_db));
        let (n, _) = look_pro::format_parts(f64::from(peak), Unit::Db);
        look_pro::paint_tabular(ui.painter(), pos2(x, top), Align::Max, &n, &f, pal.text);
        if has_gr && bottom - top >= 2.0 * line {
            let g = gr.map_or(f32::NAN, |g| out.slow(&format!("{id}|gr"), g));
            let (gn, _) = look_pro::format_parts(f64::from(g), Unit::Db);
            let at = pos2(x, (top + bottom) / 2.0);
            let text = format!("GR {gn}");
            look_pro::paint_tabular(ui.painter(), at, Align::Max, &text, &small, pal.text_dim);
            if let Some(whose) = gr_whose {
                let w = look_pro::tabular_width(ui.ctx(), &small, &text);
                let hit =
                    Rect::from_min_max(pos2(x - w, at.y - line / 2.0), pos2(x, at.y + line / 2.0));
                ui.interact(hit, base.with("gr-text"), Sense::hover())
                    .on_hover_text(format!("{whose}: {gn} dB gain reduction"));
            }
        }
        let (fv, _) = look_pro::format_parts(f64::from(v), Unit::Db);
        look_pro::paint_tabular(
            ui.painter(),
            pos2(x, bottom),
            Align::Max,
            &format!("{fv} dB"),
            &f,
            pal.text,
        );
    }
}

/// The gain reduction a strip shows in Simple: compressor and de-esser together (the gate does
/// not count, research 05, 5.4).
fn simple_gr(r: &MixerGainReduction) -> f32 {
    (r.compressor_db + r.de_esser_db).min(0.0)
}

// ---------------------------------------------------------------------------------------------
// The folded meter line
// ---------------------------------------------------------------------------------------------

/// Where the region's own controls start on the folded line (they are drawn first, from the
/// right), so the meters stop short of them.
fn free_right(ui: &Ui) -> f32 {
    let line = ui.max_rect();
    let layer = ui.layer_id();
    ui.ctx().viewport(|v| {
        v.this_pass
            .widgets
            .get_layer(layer)
            .filter(|w| {
                w.sense.interactive()
                    && w.rect.width() < line.width() / 2.0
                    && (line.top()..=line.bottom()).contains(&w.rect.center().y)
                    && w.rect.left() > line.left()
                    && w.rect.right() <= line.right() + 1.0
            })
            .map(|w| w.rect.left())
            .fold(line.right(), f32::min)
    })
}

/// Each source's name, a small meter and Mute, and the mix's short-term loudness, in one line.
/// When the line is short the numbers go first, then the meters get narrower, then the sources
/// that do not fit are left out.
pub(super) fn meter_line(ui: &mut Ui, pal: &Palette, d: &Data<'_>, out: &mut Out<'_>) {
    ui.spacing_mut().item_spacing.x = space::SM;
    let room = free_right(ui) - space::MD - ui.cursor().left();
    let chans = d.chans();
    let name_font = font(ui, Weight::Medium, size::SMALL);
    let names: Vec<f32> = chans
        .iter()
        .map(|c| {
            ui.painter()
                .layout_no_wrap(c.label().to_owned(), name_font.clone(), pal.text)
                .size()
                .x
        })
        .collect();
    // The "FX" badge of a channel with a voice effect on, or muted by one that failed.
    let fx_of = |c: &Chan<'_>| d.voice_fx.iter().find(|f| f.channel == c.id());
    let fx_w = chip_w(ui, "FX");
    let fx_room = |c: &Chan<'_>| fx_of(c).map_or(0.0, |_| fx_w + space::SM);
    let width = |meter: f32, numbers: bool| -> f32 {
        chans
            .iter()
            .zip(&names)
            .map(|(c, w)| {
                let readout = if c.id() == MIX { 76.0 } else { 56.0 };
                let mute = if matches!(c, Chan::Input(_)) {
                    22.0 + space::SM
                } else {
                    0.0
                };
                w + space::SM
                    + meter
                    + space::SM
                    + if numbers { readout + space::SM } else { 0.0 }
                    + mute
                    + fx_room(c)
                    + space::SM
            })
            .sum()
    };
    let (meter_w, numbers) = if width(56.0, true) <= room {
        (56.0, true)
    } else if width(56.0, false) <= room {
        (56.0, false)
    } else {
        (32.0, false)
    };
    let mut used = 0.0;
    for (c, name_w) in chans.iter().zip(&names) {
        let id = c.id();
        let label = c.label();
        let item = name_w
            + 3.0 * space::SM
            + meter_w
            + if numbers { 76.0 + space::SM } else { 0.0 }
            + if matches!(c, Chan::Input(_)) {
                22.0 + space::SM
            } else {
                0.0
            }
            + fx_room(c);
        used += item;
        if used > room && !numbers && meter_w < 56.0 {
            break;
        }
        let base = Id::unique(("mixer-line", id));
        ui.label(
            RichText::new(label)
                .font(name_font.clone())
                .color(pal.text_dim),
        );
        let m = d.meter(id);
        let (r, _) = ui.allocate_exact_size(vec2(meter_w, 8.0), Sense::hover());
        let reading = m.map(|m| Reading {
            peak: m.peak_db,
            rms: m.rms_db,
            hold: m.peak_db,
            lufs_s: m.lufs_s,
        });
        hmeter(
            ui,
            pal,
            r,
            base.with("meter"),
            &format!("{label} meter"),
            reading,
            d.target(id),
        );
        if numbers {
            if id == MIX {
                let l = m
                    .and_then(|m| m.lufs_s)
                    .map_or(f32::NAN, |v| out.slow("line|mix", v));
                look_pro::readout(ui, pal, f64::from(l), Unit::Lufs, size::SMALL, 76.0);
            } else {
                let p = m.map_or(f32::NAN, |m| out.slow(&format!("line|{id}"), m.peak_db));
                look_pro::readout(ui, pal, f64::from(p), Unit::Db, size::SMALL, 56.0);
            }
        }
        if let Chan::Input(ch) = c {
            let (r, _) = ui.allocate_exact_size(vec2(22.0, 20.0), Sense::hover());
            if chip(
                ui,
                pal,
                r,
                base.with("mute"),
                "M",
                &format!("Mute {label}"),
                Some(ch.mute),
                true,
            )
            .clicked()
            {
                out.change(
                    id,
                    StudioAction::MixerControl {
                        channel: id.to_owned(),
                        fader_db: None,
                        pan: None,
                        mute: Some(!ch.mute),
                        solo: None,
                    },
                );
            }
        }
        if let Some(fx) = fx_of(c) {
            let (r, _) = ui.allocate_exact_size(vec2(fx_w, 20.0), Sense::hover());
            let mut right = RightToLeft::new(r);
            // Half a point of slack: the rect is rounded to whole pixels.
            fx_badge(ui, pal, &mut right, r.left() - 0.5, base, label, fx, out);
        }
        ui.add_space(space::SM);
    }
}

// ---------------------------------------------------------------------------------------------
// The pane beside the strips
// ---------------------------------------------------------------------------------------------

/// The picked strip's settings: its heading and controls, notes, the body for Simple or
/// Advanced, and a foot with the target or the delay, Undo and Redo and the assistant switch.
pub(super) fn pane(
    ui: &mut Ui,
    pal: &Palette,
    rect: Rect,
    d: &Data<'_>,
    c: Chan<'_>,
    out: &mut Out<'_>,
) {
    let id = c.id();
    let label = c.label();
    ui.painter().vline(
        rect.left() - space::MD / 2.0,
        rect.y_range(),
        Stroke::new(1.0, pal.hairline),
    );
    let mut p = ui.new_child(
        UiBuilder::new()
            .id_salt(("mixer-pane", id))
            .max_rect(rect)
            .layout(Layout::top_down(Align::Min))
            .accessibility_role(Role::Group)
            .accessibility_label(format!("{label} settings")),
    );
    widgets::group_bounds(&p, rect);
    let p = &mut p;
    let base = Id::unique(("mixer-pane", id));

    // Heading: the name and what it runs, and the controls on the right.
    let head = Rect::from_min_size(rect.min, vec2(rect.width(), space::CONTROL));
    let mut right = RightToLeft::new(head);
    let title_w = p
        .painter()
        .layout_no_wrap(
            label.to_owned(),
            font(p, Weight::SemiBold, size::TITLE),
            pal.text,
        )
        .size()
        .x;
    let min_x = head.left() + title_w + space::MD;
    if let Chan::Input(ch) = c
        && ch.software_processing_allowed
    {
        if d.advanced {
            ab_controls(p, pal, &mut right, min_x, ch, out);
        } else {
            preset_controls(p, pal, &mut right, min_x, d, ch, out);
        }
    }
    let t = text_in(
        p,
        Rect::from_min_max(head.min, pos2(right.x, head.bottom())),
        label,
        font(p, Weight::SemiBold, size::TITLE),
        pal.text,
        Align::Min,
    );
    let sub = match c {
        Chan::Input(ch) if ch.one_voice => {
            format!("{} · Merged: TX1 and TX2 as one voice", preset_text(d, ch))
        }
        Chan::Input(ch) if ch.software_processing_allowed => preset_text(d, ch),
        Chan::Input(_) => "In the mic".to_owned(),
        Chan::Mix => "The mix of every channel".to_owned(),
    };
    let sub_r = Rect::from_min_max(
        pos2(t.right() + space::SM, head.top()),
        pos2(right.x - space::SM, head.bottom()),
    );
    if sub_r.width() > 24.0 {
        label_in(
            p,
            sub_r,
            base.with("sub"),
            &sub,
            font(p, Weight::Regular, size::SMALL),
            pal.text_dim,
        );
    }

    // The foot.
    let foot = Rect::from_min_max(pos2(rect.left(), rect.bottom() - ROW_H), rect.max);
    pane_foot(p, pal, foot, d, c, out);

    // Notes under the heading, then the body.
    let mut y = head.bottom() + space::XS;
    y = notes(p, pal, rect, y, d, c, out);
    let body = Rect::from_min_max(
        pos2(rect.left(), y + space::XS),
        pos2(rect.right(), foot.top() - space::XS),
    );
    if body.height() < 20.0 {
        return;
    }
    match c {
        Chan::Input(ch) if !ch.software_processing_allowed => in_the_mic(p, pal, body, ch),
        Chan::Input(ch) if d.advanced => {
            let gr = d.meter(id).map(|m| m.reduction);
            cards(p, pal, body, d, id, &ch.params, gr, out);
        }
        Chan::Input(ch) => tone(p, pal, body, ch, out),
        Chan::Mix if d.advanced => {
            let gr = d.meter(MIX).map(|m| m.reduction);
            cards(p, pal, body, d, MIX, &d.mixer.mix_params, gr, out);
        }
        Chan::Mix => mix_simple(p, pal, body, d),
    }
}

/// Save as, Duplicate, Rename and Delete for the strip's presets (Simple).
fn preset_controls(
    ui: &mut Ui,
    pal: &Palette,
    right: &mut RightToLeft,
    min_x: f32,
    d: &Data<'_>,
    ch: &MixerChannelState,
    out: &mut Out<'_>,
) {
    let base = Id::unique(("mixer-presets", &ch.channel));
    let active = ch.preset.as_deref().and_then(|p| d.preset(p));
    let own = active.filter(|p| !p.builtin);
    let h = ROW_H;
    if let Some(p) = own {
        if let Some(r) = right.take(chip_w(ui, "Delete"), h, min_x) {
            let resp = chip(
                ui,
                pal,
                r,
                base.with("delete"),
                "Delete",
                "Delete preset",
                None,
                true,
            )
            .on_hover_text(format!(
                "Delete \"{}\". You can undo it for a few seconds.",
                p.name
            ));
            if resp.clicked() {
                out.ask(StudioAction::DeleteVoicePreset(p.id.clone()));
                out.ui.deleted = Some(super::Deleted {
                    preset: p.clone(),
                    at: out.now,
                });
            }
        }
        if let Some(r) = right.take(chip_w(ui, "Rename\u{2026}"), h, min_x)
            && chip(
                ui,
                pal,
                r,
                base.with("rename"),
                "Rename\u{2026}",
                "Rename preset",
                None,
                true,
            )
            .clicked()
        {
            out.ui.naming = Some(Naming {
                what: NameFor::Rename(p.id.clone()),
                channel: ch.channel.clone(),
                text: p.name.clone(),
                problem: None,
                replace: false,
            });
        }
    }
    if let Some(p) = active
        && let Some(r) = right.take(chip_w(ui, "Duplicate\u{2026}"), h, min_x)
    {
        let resp = chip(
            ui,
            pal,
            r,
            base.with("duplicate"),
            "Duplicate\u{2026}",
            "Duplicate preset",
            None,
            true,
        )
        .on_hover_text("Save a copy of the strip as it is now, under a new name.");
        if resp.clicked() {
            out.ui.naming = Some(Naming {
                what: NameFor::Save,
                channel: ch.channel.clone(),
                text: format!("{} copy", p.name),
                problem: None,
                replace: false,
            });
        }
    }
    if let Some(r) = right.take(chip_w(ui, "Save as\u{2026}"), h, min_x)
        && chip(
            ui,
            pal,
            r,
            base.with("save"),
            "Save as\u{2026}",
            "Save as preset",
            None,
            true,
        )
        .on_hover_text("Save the strip as a preset of your own.")
        .clicked()
    {
        out.ui.naming = Some(Naming {
            what: NameFor::Save,
            channel: ch.channel.clone(),
            text: String::new(),
            problem: None,
            replace: false,
        });
    }
}

/// A or B, and Copy to the other slot (Advanced).
fn ab_controls(
    ui: &mut Ui,
    pal: &Palette,
    right: &mut RightToLeft,
    min_x: f32,
    ch: &MixerChannelState,
    out: &mut Out<'_>,
) {
    let base = Id::unique(("mixer-ab", &ch.channel));
    let (this, copy) = match ch.slot {
        MixerSlot::A => (MixerSlot::A, "Copy A to B"),
        MixerSlot::B => (MixerSlot::B, "Copy B to A"),
    };
    if let Some(r) = right.take(chip_w(ui, copy), ROW_H, min_x) {
        let resp = chip(ui, pal, r, base.with("copy"), copy, copy, None, true)
            .on_hover_text("Makes the other slot the same as this one. You stay on this slot.");
        if resp.clicked() {
            out.change(
                &ch.channel,
                StudioAction::MixerCopyAb {
                    channel: ch.channel.clone(),
                    from: this,
                },
            );
        }
    }
    let seg_w = 2.0 * 40.0 + 4.0;
    if let Some(r) = right.take(seg_w, space::CONTROL, min_x) {
        let mut c = ui.new_child(
            UiBuilder::new()
                .max_rect(r)
                .layout(Layout::left_to_right(Align::Center)),
        );
        let mut sel = usize::from(ch.slot == MixerSlot::B);
        if widgets::segmented_wide(&mut c, pal, &mut sel, &["A", "B"], true, seg_w)
            .on_hover_text("Two sets of settings for this strip. Switching is one undo step.")
            .changed()
        {
            out.change(
                &ch.channel,
                StudioAction::MixerAb {
                    channel: ch.channel.clone(),
                    slot: if sel == 1 { MixerSlot::B } else { MixerSlot::A },
                },
            );
        }
    }
}

/// The lines under the pane's heading: naming a preset, a deletion to undo, a refused value,
/// and Listen. Returns the y under them.
fn notes(
    ui: &mut Ui,
    pal: &Palette,
    rect: Rect,
    mut y: f32,
    d: &Data<'_>,
    c: Chan<'_>,
    out: &mut Out<'_>,
) -> f32 {
    let line =
        |y: f32| Rect::from_min_size(pos2(rect.left(), y), vec2(rect.width(), space::CONTROL));
    if out.ui.naming.as_ref().is_some_and(|n| n.channel == c.id()) {
        naming_row(ui, pal, line(y), d, out);
        y += space::CONTROL + space::XS;
        if let Some(problem) = out.ui.naming.as_ref().and_then(|n| n.problem.clone()) {
            let r = Rect::from_min_size(pos2(rect.left(), y), vec2(rect.width(), 16.0));
            label_in(
                ui,
                r,
                Id::unique("mixer-name-problem"),
                &problem,
                font(ui, Weight::Regular, size::SMALL),
                pal.warning,
            );
            y += 16.0 + space::XS;
        }
    }
    if let Some(del) = out.ui.deleted.clone() {
        let r = line(y);
        let mut rl = RightToLeft::new(r);
        if let Some(b) = rl.take(chip_w(ui, "Undo"), ROW_H, r.left())
            && chip(
                ui,
                pal,
                b,
                Id::unique("mixer-undo-delete"),
                "Undo",
                "Undo delete",
                None,
                true,
            )
            .clicked()
        {
            out.ui.deleted = None;
            out.ask(StudioAction::RestoreVoicePreset(del.preset.id));
        }
        label_in(
            ui,
            Rect::from_min_max(r.min, pos2(rl.x, r.bottom())),
            Id::unique("mixer-deleted"),
            &format!(
                "Deleted \"{}\". Undo brings it back for a few seconds.",
                del.preset.name
            ),
            font(ui, Weight::Regular, size::SMALL),
            pal.text_dim,
        );
        y += space::CONTROL + space::XS;
    }
    if let Some(why) = out.ui.refusal.clone() {
        let r = Rect::from_min_size(pos2(rect.left(), y), vec2(rect.width(), 16.0));
        label_in(
            ui,
            r,
            Id::unique("mixer-refusal"),
            &why,
            font(ui, Weight::Regular, size::SMALL),
            pal.warning,
        );
        y += 16.0 + space::XS;
    }
    if let Some(warn) = d.dual_monitor_warning(c) {
        let r = Rect::from_min_size(pos2(rect.left(), y), vec2(rect.width(), 16.0));
        label_in(
            ui,
            r,
            Id::unique("mixer-dual-monitor-warning"),
            warn,
            font(ui, Weight::Regular, size::SMALL),
            pal.warning,
        );
        y += 16.0 + space::XS;
    }
    y
}

/// The name field for Save as, Duplicate and Rename.
fn naming_row(ui: &mut Ui, pal: &Palette, r: Rect, d: &Data<'_>, out: &mut Out<'_>) {
    let Some(mut n) = out.ui.naming.take() else {
        return;
    };
    let mut rl = RightToLeft::new(r);
    let cancel = rl
        .take(chip_w(ui, "Cancel"), ROW_H, r.left())
        .is_some_and(|b| {
            chip(
                ui,
                pal,
                b,
                Id::unique("mixer-name-cancel"),
                "Cancel",
                "Cancel",
                None,
                true,
            )
            .clicked()
        });
    let verb = match (&n.what, n.replace) {
        (NameFor::Rename(_), _) => "Rename",
        (NameFor::Save, true) => "Replace",
        (NameFor::Save, false) => "Save",
    };
    let save = rl.take(chip_w(ui, verb), ROW_H, r.left()).is_some_and(|b| {
        chip(
            ui,
            pal,
            b,
            Id::unique("mixer-name-save"),
            verb,
            verb,
            None,
            true,
        )
        .clicked()
    });
    let field = Rect::from_min_max(r.min, pos2((rl.x).min(r.left() + 280.0), r.bottom()));
    let te = ui.put(
        field,
        TextEdit::singleline(&mut n.text)
            .id(Id::unique("mixer-name"))
            .hint_text("Preset name")
            .font(font(ui, Weight::Regular, size::LABEL)),
    );
    ui.ctx()
        .accesskit_node_builder(te.id, |b| b.set_label("Preset name"));
    if te.changed() {
        n.problem = None;
        n.replace = false;
    }
    let enter = te.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
    let esc = ui.input(|i| i.key_pressed(Key::Escape));
    if cancel || esc {
        return;
    }
    if save || enter {
        if let Some(n) = submit_name(n, d, out) {
            out.ui.naming = Some(n);
        }
        return;
    }
    out.ui.naming = Some(n);
}

/// Checks a name and asks for the save or rename. Returns the naming back when the name cannot
/// be used yet (with the reason).
fn submit_name(mut n: Naming, d: &Data<'_>, out: &mut Out<'_>) -> Option<Naming> {
    let name = n.text.trim().to_owned();
    if name.is_empty() {
        n.problem = Some("Type a name for the preset.".into());
        return Some(n);
    }
    let same = |p: &nv_ipc::VoicePresetSummary| p.name.eq_ignore_ascii_case(&name);
    if d.presets.iter().any(|p| p.builtin && same(p)) {
        n.problem = Some(format!(
            "\"{name}\" is a built-in preset. Pick another name."
        ));
        return Some(n);
    }
    let own = d.presets.iter().copied().find(|p| !p.builtin && same(p));
    match &n.what {
        NameFor::Rename(id) => {
            if own.is_some_and(|p| &p.id != id) {
                n.problem = Some(format!(
                    "There is a preset called \"{name}\". Pick another name."
                ));
                return Some(n);
            }
            out.ask(StudioAction::RenameVoicePreset {
                id: id.clone(),
                name,
            });
        }
        NameFor::Save => {
            if own.is_some() && !n.replace {
                n.problem = Some(format!(
                    "There is a preset called \"{name}\". Press Replace to save over it, or \
                     pick another name."
                ));
                n.replace = true;
                return Some(n);
            }
            let channel = n.channel.clone();
            let values = d
                .mixer
                .channels
                .iter()
                .find(|c| c.channel == channel)
                .map(|c| {
                    c.params
                        .iter()
                        .map(|p| MixerParamValue {
                            id: p.id.clone(),
                            value: p.value,
                        })
                        .collect::<Vec<_>>()
                });
            let action = match values {
                Some(values) => StudioAction::SaveVoicePresetValues {
                    channel: channel.clone(),
                    name,
                    create_only: !n.replace,
                    values,
                },
                None => StudioAction::SaveVoicePreset {
                    channel: channel.clone(),
                    name,
                    create_only: !n.replace,
                },
            };
            out.change(&channel, action);
        }
    }
    None
}

/// The pane's foot: the delay (Advanced, Mix or PodMic), and on the right the compact
/// "Assistant while recording" badge when applicable, Undo and Redo.
fn pane_foot(ui: &mut Ui, pal: &Palette, foot: Rect, d: &Data<'_>, c: Chan<'_>, out: &mut Out<'_>) {
    let cpu = d
        .mixer
        .cpu_pct
        .map(|p| format!(" \u{b7} CPU {p:.1}%"))
        .unwrap_or_default();
    let text = if let Some(l) = out.ui.listen.as_ref().filter(|l| l.channel == c.id()) {
        let what = stage_label(l.stage).to_lowercase();
        Some(format!(
            "Listen: you hear only what the {what} removes, for 30 s."
        ))
    } else {
        match c {
            Chan::Input(ch) if !ch.software_processing_allowed => {
                Some("No delay: nothing runs in the app for this mic".to_owned())
            }
            Chan::Input(_) if d.advanced => Some(format!(
                "Recorded {} late, on every channel; low-delay listening skips it{cpu}",
                delay_text(recording_delay_ms())
            )),
            Chan::Input(_) => None,
            Chan::Mix => {
                let on = d
                    .mix_param("mix-limiter.enabled")
                    .is_some_and(|p| p.value >= 0.5);
                Some(if on {
                    format!(
                        "The mix limiter adds {}{cpu}",
                        delay_text(super::LIMITER_MS)
                    )
                } else {
                    format!("The mix limiter is off{cpu}")
                })
            }
        }
    };
    let mut rl = RightToLeft::new(foot);
    let min_x = if text.is_some() {
        foot.left() + 120.0
    } else {
        foot.left()
    };
    let mut asked = None;
    if let Some(r) = rl.take(chip_w(ui, "Redo"), ROW_H - 2.0, min_x)
        && chip(
            ui,
            pal,
            r,
            Id::unique("mixer-redo"),
            "Redo",
            "Redo mixer change",
            None,
            d.mixer.can_redo,
        )
        .clicked()
    {
        asked = Some(StudioAction::MixerRedo);
    }
    if let Some(r) = rl.take(chip_w(ui, "Undo"), ROW_H - 2.0, min_x)
        && chip(
            ui,
            pal,
            r,
            Id::unique("mixer-undo"),
            "Undo",
            "Undo mixer change",
            None,
            d.mixer.can_undo,
        )
        .clicked()
    {
        asked = Some(StudioAction::MixerUndo);
    }
    if let Some(a) = asked {
        out.change(MIX, a);
    }
    let live = !d.meters.is_empty() || d.mixer.cpu_pct.is_some();
    if d.mixer.allow_agent_during_recording || live {
        let words = "Assistant while recording";
        let bw = chip_w_sized(ui, words, size::CAPTION, space::SM);
        if let Some(r) = rl.take(bw, 20.0, min_x) {
            let on = d.mixer.allow_agent_during_recording;
            if badge_chip(
                ui,
                pal,
                r,
                Id::unique("mixer-agent"),
                words,
                words,
                Some(on),
                true,
                size::CAPTION,
            )
            .on_hover_text(
                "Lets the assistant change the mixer while a take is recorded. You can always \
                 change it yourself.",
            )
            .clicked()
            {
                out.ask(StudioAction::AllowAgentMixer(!on));
            }
        }
    }
    if let Some(text) = text {
        let left = Rect::from_min_max(foot.min, pos2(rl.x - space::SM, foot.bottom()));
        if left.width() > 40.0 {
            label_in(
                ui,
                left,
                Id::unique("mixer-foot"),
                &text,
                font(ui, Weight::Regular, size::SMALL),
                pal.text_dim,
            );
        }
    }
}

/// A delay in ms with one decimal: "26.5 ms".
pub(super) fn delay_text(ms: f32) -> String {
    format!("{ms:.1} ms")
}

/// PodMic USB: nothing to set here (D17.6).
fn in_the_mic(ui: &mut Ui, pal: &Palette, body: Rect, ch: &MixerChannelState) {
    let mut c = ui.new_child(
        UiBuilder::new()
            .max_rect(body)
            .layout(Layout::top_down(Align::Min)),
    );
    c.set_max_width(body.width().min(560.0));
    c.label(
        RichText::new("In the mic")
            .font(font(&c, Weight::Medium, size::LABEL))
            .color(pal.text),
    );
    c.label(
        RichText::new(format!(
            "{} does its processing in the microphone: its high-pass, noise gate, compressor and \
             tone are set with a profile on the Device tab. Voice leaves its sound alone; \
             only the mix limiter applies.",
            ch.label
        ))
        .font(font(&c, Weight::Regular, size::SMALL))
        .color(pal.text_dim),
    );
}

/// The mix in Simple: what the limiter does.
fn mix_simple(ui: &mut Ui, pal: &Palette, body: Rect, d: &Data<'_>) {
    let mut c = ui.new_child(
        UiBuilder::new()
            .max_rect(body)
            .layout(Layout::top_down(Align::Min)),
    );
    c.set_max_width(body.width().min(560.0));
    let ceiling = d.mix_param("mix-limiter.ceiling").map_or(-1.0, |p| p.value);
    let target = d
        .target(MIX)
        .map_or("the export preset's".to_owned(), target_summary);
    c.label(
        RichText::new(format!(
            "The mix limiter keeps peaks under {}. Loudness is set when you export; the mark on \
             the meter shows the target: {target}.",
            format_value(MixerUnit::Db, ceiling)
        ))
        .font(font(&c, Weight::Regular, size::SMALL))
        .color(pal.text_dim),
    );
}

// ---------------------------------------------------------------------------------------------
// Simple: tone
// ---------------------------------------------------------------------------------------------

/// A named tone slider: the parameter, its name, the stage switch it needs, and whether right means more cut (Mud cut).
struct Tone {
    id: &'static str,
    name: &'static str,
    stage: &'static str,
    invert: bool,
    /// The value reads as nothing while its stage is off (Body, Shine, noise reduction).
    off_is_none: bool,
}

const TONE: [Tone; 7] = [
    Tone {
        id: "voice-eq.warmth",
        name: "Warmth",
        stage: "voice-eq.enabled",
        invert: false,
        off_is_none: false,
    },
    Tone {
        id: "voice-eq.mud-cut",
        name: "Mud cut",
        stage: "voice-eq.enabled",
        invert: true,
        off_is_none: false,
    },
    Tone {
        id: "voice-eq.presence",
        name: "Presence",
        stage: "voice-eq.enabled",
        invert: false,
        off_is_none: false,
    },
    Tone {
        id: "voice-eq.air",
        name: "Air",
        stage: "voice-eq.enabled",
        invert: false,
        off_is_none: false,
    },
    Tone {
        id: "body.amount",
        name: "Body",
        stage: "body.enabled",
        invert: false,
        off_is_none: true,
    },
    Tone {
        id: "shine.amount",
        name: "Shine",
        stage: "shine.enabled",
        invert: false,
        off_is_none: true,
    },
    Tone {
        id: "noise-reduction.amount",
        name: "Noise reduction",
        stage: "noise-reduction.enabled",
        invert: false,
        off_is_none: true,
    },
];

/// The named sliders (research 05, 5.2): the name measured, the value faint at the right.
fn tone(ui: &mut Ui, pal: &Palette, body: Rect, ch: &MixerChannelState, out: &mut Out<'_>) {
    let items: Vec<(&Tone, &MixerParam, bool)> = TONE
        .iter()
        .filter_map(|t| {
            let p = ch.params.iter().find(|p| p.id == t.id)?;
            let on = ch
                .params
                .iter()
                .find(|p| p.id == t.stage)
                .is_none_or(|s| s.value >= 0.5);
            Some((t, p, on))
        })
        .collect();
    if items.is_empty() {
        return;
    }
    let cols = ((body.width() / TONE_COL).floor() as usize).clamp(1, 3);
    let rows = items.len().div_ceil(cols);
    let row_h = (body.height() / rows as f32).clamp(22.0, space::CONTROL);
    let col_w = body.width() / cols as f32;
    let f = font(ui, Weight::Regular, size::SMALL);
    let cap = font(ui, Weight::Regular, size::CAPTION);
    // The names set the name column; the values share one width (the widest, so the digits stay put).
    let width_of = |text: String, font: &FontId| {
        ui.painter()
            .layout_no_wrap(text, font.clone(), pal.text)
            .size()
            .x
    };
    let name_w = items
        .iter()
        .map(|(t, ..)| width_of(t.name.to_owned(), &f))
        .fold(0.0_f32, f32::max)
        + 8.0;
    let value_w = items
        .iter()
        .flat_map(|(_, p, _)| [p.min, p.max, p.value])
        .zip(items.iter().flat_map(|(_, p, _)| [p.unit; 3]))
        .map(|(v, unit)| width_of(format_value(unit, v), &cap))
        .fold(0.0_f32, f32::max)
        + 4.0;
    for (i, (t, p, on)) in items.into_iter().enumerate() {
        let (col, row) = (i / rows, i % rows);
        let r = Rect::from_min_size(
            pos2(
                body.left() + col as f32 * col_w,
                body.top() + row as f32 * row_h,
            ),
            vec2(col_w - space::MD, row_h),
        );
        if r.bottom() > body.bottom() + 0.5 {
            continue;
        }
        let name_r = Rect::from_min_size(r.min, vec2(name_w, r.height()));
        text_in(ui, name_r, t.name, f.clone(), pal.text, Align::Min);
        let value_r = Rect::from_min_max(pos2(r.right() - value_w, r.top()), r.max);
        let slider_r = Rect::from_min_max(
            pos2(name_r.right(), r.top()),
            pos2(
                (value_r.left() - space::XS).min(name_r.right() + TONE_SLIDER_MAX),
                r.bottom(),
            ),
        );
        if slider_r.width() < 40.0 {
            continue;
        }
        let target = Target::Param {
            channel: ch.channel.clone(),
            id: p.id.clone(),
        };
        let real = out.shown(&target, p.value);
        let shown = if t.off_is_none && !on { p.min } else { real };
        let (mut v, range) = if t.invert {
            (
                -shown,
                Range {
                    min: -p.max,
                    max: -p.min,
                    step: p.step,
                },
            )
        } else {
            (
                shown,
                Range {
                    min: p.min,
                    max: p.max,
                    step: p.step,
                },
            )
        };
        let mut c = ui.new_child(
            UiBuilder::new()
                .id_salt(("mixer-tone", &ch.channel, t.id))
                .max_rect(Rect::from_center_size(
                    slider_r.center(),
                    vec2(slider_r.width(), 22.0),
                ))
                .layout(Layout::left_to_right(Align::Center)),
        );
        let resp = widgets::well_slider(&mut c, pal, t.name, &mut v, range, on, p.writable);
        let value = if t.invert { -v } else { v };
        let faint = if on {
            pal.text_faint
        } else {
            pal.text_disabled
        };
        text_in(
            ui,
            value_r,
            &format_value(p.unit, value),
            cap.clone(),
            faint,
            Align::Max,
        );
        let resp = resp.on_hover_text(format!("{} {}", t.name, format_value(p.unit, value)));
        if let Some(phase) = Phase::of(&resp, resp.changed()) {
            if !on && value != p.min && phase != (Phase::Release { changed: false }) {
                let stage = p.stage;
                out.change(
                    &ch.channel,
                    StudioAction::MixerStage {
                        channel: ch.channel.clone(),
                        stage,
                        enabled: true,
                    },
                );
            }
            out.send(&target, value, phase);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Advanced: the chain as cards
// ---------------------------------------------------------------------------------------------

/// Stages you can hear alone (research 05, 5.5).
fn listenable(s: MixerStage) -> bool {
    matches!(
        s,
        // Not noise reduction: the low-delay branch you hear has none (F4).
        MixerStage::DeEsser | MixerStage::PopGuard
    )
}

fn stage_icon(s: MixerStage) -> Option<Icon> {
    Some(match s {
        MixerStage::Trim => return None,
        MixerStage::HighPass => Icon::HighPass,
        MixerStage::PopGuard => Icon::Pop,
        MixerStage::NoiseReduction => Icon::Noise,
        MixerStage::Gate => Icon::Gate,
        MixerStage::Compressor => Icon::Compressor,
        MixerStage::DeEsser => Icon::DeEsser,
        MixerStage::VoiceEq => Icon::VoiceEq,
        MixerStage::Body => Icon::Body,
        MixerStage::Shine => Icon::Shine,
        MixerStage::MixLimiter => Icon::Limiter,
    })
}

/// The gain reduction a dynamic stage reports, if it has one.
fn stage_gr(s: MixerStage, r: &MixerGainReduction) -> Option<f32> {
    match s {
        MixerStage::PopGuard => Some(r.pop_guard_db),
        MixerStage::Gate => Some(r.gate_db),
        MixerStage::Compressor => Some(r.compressor_db),
        MixerStage::DeEsser => Some(r.de_esser_db),
        MixerStage::MixLimiter => Some(r.mix_limiter_db),
        _ => None,
    }
}

/// Planned layout of one stage card inside a chain row.
struct ChainCard {
    stage: MixerStage,
    width: f32,
    height: f32,
    /// The columns of values.
    cols: usize,
}

/// One horizontal row of stage cards with equal card height.
struct ChainRow {
    cards: Vec<ChainCard>,
    height: f32,
}

/// Planned layout for the Advanced stage chain inside `(avail_w, max_h)`.
struct ChainLayout {
    rows: Vec<ChainRow>,
    /// The chain pages in whole cards (one row, a chip at the end).
    overflow_x: bool,
    needed_h: f32,
}

/// The mixer asks for two rows of cards only when they take at most this share of what it may
/// have; otherwise it asks for one row that pages and leaves the room to the tracks.
const WANT_SHARE: f32 = 0.8;
/// The width of the chip (`+3 ›`, `‹`) at an end of a paged chain.
const CHIP_W: f32 = 38.0;
/// The width of one column of values in a card, and the gap between columns.
const COL_W: f32 = CARD_W - 2.0 * CARD_PAD_X;
/// The narrowest a column gets when a card has to fit a page.
const COL_MIN: f32 = 146.0;
const COL_GAP: f32 = space::SM;
/// The text of a card or chain with no room for its values.
const TOO_LOW: &str = "Make the mixer taller to edit";
/// Below this height the whole chain gives way to that text.
const TOO_LOW_BELOW: f32 = 64.0;

/// Whether `s` is listenable in `channel` (`MIX` has no per-stage Listen).
fn card_has_listen(s: MixerStage, channel: &str) -> bool {
    listenable(s) && channel != MIX
}

/// Exact natural height of the parameter rows (or Voice EQ table + curve) inside a stage card,
/// with rows of `rh`.
fn card_rows_height(
    s: MixerStage,
    card_w: f32,
    params: &[&MixerParam],
    rh: f32,
    cols: usize,
) -> f32 {
    let values_count = params.iter().filter(|p| p.key != "enabled").count();
    if s == MixerStage::VoiceEq {
        let inner_w = (card_w - 2.0 * CARD_PAD_X).max(0.0);
        let table_w = 288.0_f32.min(inner_w);
        let table_h = eq_table_height(rh);
        if inner_w - table_w >= EQ_CURVE_MIN_W + space::MD {
            table_h
        } else {
            table_h + space::XS + EQ_CURVE_MIN_H
        }
    } else if values_count > 0 {
        let rows = values_count.div_ceil(cols);
        rows as f32 * rh + (rows - 1) as f32 * CARD_ROW_GAP
    } else {
        0.0
    }
}

/// The Voice EQ table: the column captions, then four bands.
fn eq_table_height(rh: f32) -> f32 {
    14.0 + space::XS + 4.0 * rh + 3.0 * space::XS
}

/// Exact natural height of one stage card (header + optional Listen sub-header + all rows).
fn card_natural_height(
    s: MixerStage,
    card_w: f32,
    params: &[&MixerParam],
    channel: &str,
    rh: f32,
    cols: usize,
) -> f32 {
    let subhead = if card_has_listen(s, channel) {
        SUBHEAD_H
    } else {
        0.0
    };
    let rows_h = card_rows_height(s, card_w, params, rh, cols);
    2.0 * CARD_PAD_Y + ROW_H + subhead + 2.0 + rows_h
}

/// The width of a card of `cols` columns: the natural one, or the widest `cap` allows.
fn card_width(s: MixerStage, cols: usize, cap: f32) -> f32 {
    if s == MixerStage::VoiceEq {
        EQ_CARD_W.min(cap)
    } else {
        let gaps = 2.0 * CARD_PAD_X + (cols - 1) as f32 * COL_GAP;
        (gaps + cols as f32 * COL_W)
            .min(cap)
            .max(gaps + cols as f32 * COL_MIN)
    }
}

/// The stages that get a card, in chain order. Trim has no card of its own: it is a row in the
/// High-pass card (when there is one).
fn chain_stages(params: &[MixerParam]) -> Vec<MixerStage> {
    let mut stages: Vec<MixerStage> = Vec::new();
    for p in params {
        if !stages.contains(&p.stage) {
            stages.push(p.stage);
        }
    }
    if stages.contains(&MixerStage::HighPass) {
        stages.retain(|s| *s != MixerStage::Trim);
    }
    stages
}

/// The values of one card: its stage's, and Trim's in the High-pass card.
fn card_params(params: &[MixerParam], s: MixerStage) -> Vec<&MixerParam> {
    let merges_trim = s == MixerStage::HighPass && params.iter().any(|p| p.stage == s);
    params
        .iter()
        .filter(|p| p.stage == s || (merges_trim && p.stage == MixerStage::Trim))
        .collect()
}

/// One row of cards with rows of `rh`, each card in as few columns as lets it fit `fit_h`, and
/// none wider than `cap`.
fn plan_row(
    params: &[MixerParam],
    channel: &str,
    rh: f32,
    fit_h: f32,
    cap: f32,
    max_cols: usize,
) -> ChainRow {
    let cards: Vec<ChainCard> = chain_stages(params)
        .into_iter()
        .map(|s| {
            let list = card_params(params, s);
            let mut cols = 1;
            let mut width = card_width(s, cols, cap);
            while cols < max_cols
                && s != MixerStage::VoiceEq
                && card_natural_height(s, width, &list, channel, rh, cols) > fit_h + 0.5
                && card_width(s, cols + 1, cap) <= cap + 0.5
            {
                cols += 1;
                width = card_width(s, cols, cap);
            }
            ChainCard {
                stage: s,
                width,
                height: card_natural_height(s, width, &list, channel, rh, cols),
                cols,
            }
        })
        .collect();
    let height = cards.iter().fold(0.0_f32, |h, c| h.max(c.height));
    ChainRow { cards, height }
}

/// Plans either wrapped equal-height rows (when `avail_w` overflows and `max_h` fits them), one
/// row when it fits, or one row that pages in whole cards.
fn plan_chain_layout(
    params: &[MixerParam],
    avail_w: f32,
    max_h: f32,
    channel: &str,
    share: f32,
) -> ChainLayout {
    let single = plan_row(params, channel, space::CONTROL, f32::MAX, f32::MAX, 1);
    if single.cards.is_empty() {
        return ChainLayout {
            rows: Vec::new(),
            overflow_x: false,
            needed_h: 0.0,
        };
    }
    let total_single_w: f32 = single.cards.iter().map(|c| c.width).sum::<f32>()
        + CARD_GAP * (single.cards.len() - 1) as f32;
    let single_row_h = single.height;

    if total_single_w <= avail_w + 0.5 {
        return ChainLayout {
            rows: vec![single],
            overflow_x: false,
            needed_h: single_row_h,
        };
    }

    let mut wrapped_rows: Vec<ChainRow> = Vec::new();
    let mut row_w = 0.0_f32;
    for card in single.cards {
        let add_w = if wrapped_rows
            .last()
            .is_none_or(|r: &ChainRow| r.cards.is_empty())
        {
            card.width
        } else {
            CARD_GAP + card.width
        };
        if wrapped_rows.is_empty() || row_w + add_w > avail_w + 0.5 {
            row_w = card.width;
            wrapped_rows.push(ChainRow {
                height: card.height,
                cards: vec![card],
            });
        } else if let Some(last) = wrapped_rows.last_mut() {
            row_w += add_w;
            last.height = last.height.max(card.height);
            last.cards.push(card);
        }
    }

    let wrapped_h: f32 = wrapped_rows.iter().map(|r| r.height).sum::<f32>()
        + CARD_GAP * wrapped_rows.len().saturating_sub(1) as f32;

    if wrapped_rows.len() > 1 && wrapped_h <= max_h * share + 0.5 {
        return ChainLayout {
            rows: wrapped_rows,
            overflow_x: false,
            needed_h: wrapped_h,
        };
    }

    // One row that pages: a card is never wider than what is left beside a chip.
    let cap = (avail_w - CHIP_W - CARD_GAP).max(CARD_W.min(avail_w));
    let paged = plan_row(params, channel, space::CONTROL, f32::MAX, cap, 1);
    ChainLayout {
        needed_h: paged.height,
        rows: vec![paged],
        overflow_x: true,
    }
}

/// Height needed for the settings pane body at `(pane_w, max_body_h)`.
pub(super) fn pane_body_height(view: &super::StudioView, pane_w: f32, max_body_h: f32) -> f32 {
    let selected = super::selected_channel(view);
    if !view.advanced {
        let is_software_input = selected
            .as_deref()
            .and_then(|id| view.mixer.channels.iter().find(|c| c.channel == id))
            .is_some_and(|c| c.software_processing_allowed);
        if is_software_input
            && let Some(ch) = selected
                .as_deref()
                .and_then(|id| view.mixer.channels.iter().find(|c| c.channel == id))
        {
            let count = TONE
                .iter()
                .filter(|t| ch.params.iter().any(|p| p.id == t.id))
                .count();
            if count > 0 {
                let cols = ((pane_w / TONE_COL).floor() as usize).clamp(1, 3);
                let rows = count.div_ceil(cols);
                return (rows as f32 * space::CONTROL).max(108.0);
            }
        }
        return 108.0;
    }

    let Some(id) = selected.as_deref() else {
        return 108.0;
    };
    if id == MIX {
        return plan_chain_layout(&view.mixer.mix_params, pane_w, max_body_h, MIX, WANT_SHARE)
            .needed_h
            .max(108.0);
    }
    let Some(ch) = view.mixer.channels.iter().find(|c| c.channel == id) else {
        return 108.0;
    };
    if !ch.software_processing_allowed {
        return 108.0;
    }
    plan_chain_layout(&ch.params, pane_w, max_body_h, id, WANT_SHARE)
        .needed_h
        .max(108.0)
}

/// How many whole cards of `widths` from `first` fit in `room` (at least one).
fn whole_cards(widths: &[f32], first: usize, room: f32) -> usize {
    let mut used = 0.0_f32;
    let mut n = 0;
    for w in &widths[first.min(widths.len())..] {
        let add = if n == 0 { *w } else { CARD_GAP + *w };
        if n > 0 && used + add > room + 0.5 {
            break;
        }
        used += add;
        n += 1;
    }
    n
}

/// A chip at an end of the chain: `+3 ›` or `‹`.
fn chain_chip(
    ui: &mut Ui,
    pal: &Palette,
    rect: Rect,
    id: Id,
    text: &str,
    tip: (&str, &str),
) -> bool {
    let (name, tip) = tip;
    let resp = ui.interact(rect, id, Sense::click());
    if resp.hovered() || resp.has_focus() {
        ui.painter().rect(
            rect,
            CornerRadius::same(RADIUS_SM),
            pal.card,
            Stroke::new(1.0, pal.hairline),
            StrokeKind::Inside,
        );
    }
    widgets::focus_ring(ui, pal, rect, RADIUS_SM, &resp);
    text_in(
        ui,
        rect,
        text,
        font(ui, Weight::Medium, size::SMALL),
        if resp.hovered() {
            pal.text
        } else {
            pal.text_dim
        },
        Align::Center,
    );
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, name));
    resp.on_hover_text(tip).clicked()
}

/// Every stage of `params` in chain order: wrapped into rows when the height permits, or one row
/// that pages in whole cards with a `+N ›` chip at the end. A card never shows half; in a low
/// mixer the values go in columns, and when even that is not enough the card says so instead of
/// showing half of itself.
#[allow(clippy::too_many_arguments)]
fn cards(
    ui: &mut Ui,
    pal: &Palette,
    body: Rect,
    d: &Data<'_>,
    channel: &str,
    params: &[MixerParam],
    gr: Option<MixerGainReduction>,
    out: &mut Out<'_>,
) {
    let layout = plan_chain_layout(params, body.width(), body.height(), channel, 1.0);
    if layout.rows.is_empty() {
        return;
    }
    if body.height() < TOO_LOW_BELOW {
        let r = text_in(
            ui,
            body,
            TOO_LOW,
            font(ui, Weight::Regular, size::SMALL),
            pal.text_dim,
            Align::Center,
        );
        let resp = ui.interact(r, Id::unique(("mixer-chain-low", channel)), Sense::hover());
        resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, TOO_LOW));
        return;
    }

    if !layout.overflow_x && body.height() + 0.5 >= layout.needed_h {
        let mut y = body.top();
        for row in &layout.rows {
            let row_h = row.height.min((body.bottom() - y).max(0.0));
            let mut x = body.left();
            for item in &row.cards {
                let r = Rect::from_min_size(pos2(x, y), vec2(item.width, row_h));
                let list = card_params(params, item.stage);
                card(
                    ui,
                    pal,
                    r,
                    d,
                    channel,
                    item.stage,
                    &list,
                    gr.as_ref(),
                    (space::CONTROL, item.cols),
                    out,
                );
                x += item.width + CARD_GAP;
            }
            y += row_h + CARD_GAP;
        }
        return;
    }

    // One row that pages. A low mixer gets its values in columns.
    let compact = body.height() + 0.5 < layout.needed_h;
    let cap = (body.width() - CHIP_W - CARD_GAP).max(CARD_W.min(body.width()));
    let rh = space::CONTROL;
    let row = if compact {
        // One column: more cards on a page, and a card that is too low shows its first
        // values and says so.
        plan_row(params, channel, rh, body.height(), cap, 1)
    } else {
        let mut layout = layout;
        layout.rows.swap_remove(0)
    };
    let card_h = row.height.min(body.height());
    let widths: Vec<f32> = row.cards.iter().map(|c| c.width).collect();
    let starts: Vec<f32> = {
        let mut x = 0.0;
        widths
            .iter()
            .map(|w| {
                let at = x;
                x += w + CARD_GAP;
                at
            })
            .collect()
    };
    let total = widths.len();
    let key = Id::unique(("mixer-chain-first", channel));
    let mut first: usize = ui
        .data(|d| d.get_temp::<usize>(key))
        .unwrap_or(0)
        .min(total - 1);

    // The wheel and the trackpad turn the chain a card at a time.
    if ui.rect_contains_pointer(body) {
        let delta = ui.input(|i| {
            let r = i.smooth_scroll_delta;
            if r.x != 0.0 { r.x } else { r.y }
        });
        let acc_key = key.with("wheel");
        let mut acc = ui.data(|d| d.get_temp::<f32>(acc_key)).unwrap_or(0.0) - delta;
        if acc.abs() >= 40.0 {
            if acc > 0.0 {
                first = (first + 1).min(total - 1);
            } else {
                first = first.saturating_sub(1);
            }
            acc = 0.0;
        }
        ui.data_mut(|d| d.insert_temp(acc_key, acc));
    }

    // The chips share one slot at the end: `‹` over `+N ›`.
    let all_n = whole_cards(&widths, first, body.width());
    let (n, more) = if first == 0 && all_n >= total {
        (all_n, 0)
    } else {
        let n = whole_cards(&widths, first, body.width() - CHIP_W - CARD_GAP);
        (n, total.saturating_sub(first + n))
    };
    let view_w = widths[first..first + n].iter().sum::<f32>() + CARD_GAP * (n - 1) as f32;
    let view = Rect::from_min_size(body.min, vec2(view_w, card_h));

    let mut c = ui.new_child(
        UiBuilder::new()
            .id_salt(("mixer-cards", channel))
            .max_rect(view)
            .layout(Layout::left_to_right(Align::Min)),
    );
    // The pages are set by the code, so nothing springs back.
    c.spacing_mut().scroll.kinetic.rubber_band = false;
    let scroll_out = ScrollArea::horizontal()
        .id_salt(("mixer-cards-scroll", channel))
        .auto_shrink([false, false])
        .scroll_source(egui::scroll_area::ScrollSource::NONE)
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
        .horizontal_scroll_offset(starts[first])
        .show(&mut c, |ui| {
            ui.spacing_mut().item_spacing.x = CARD_GAP;
            for item in &row.cards {
                let (r, _) = ui.allocate_exact_size(vec2(item.width, card_h), Sense::hover());
                let list = card_params(params, item.stage);
                card(
                    ui,
                    pal,
                    r,
                    d,
                    channel,
                    item.stage,
                    &list,
                    gr.as_ref(),
                    (rh, item.cols),
                    out,
                );
            }
        });

    // A control focused in a card that is out of view turns the chain to that card.
    // egui centres the control in the view, and holds the offset at the ends of the chain: at an
    // end the control is on the first or the last page.
    let at = scroll_out.state.unclamped_offset().x;
    let content_w = scroll_out.content_size.x;
    let seen = if at <= 0.5 {
        0
    } else if at + view_w >= content_w - 0.5 {
        let mut k = total - 1;
        let mut used = widths[k];
        while k > 0 && used + CARD_GAP + widths[k - 1] <= body.width() - CHIP_W - CARD_GAP + 0.5 {
            used += CARD_GAP + widths[k - 1];
            k -= 1;
        }
        k
    } else {
        let pos = at + view_w / 2.0;
        (0..total).rev().find(|k| starts[*k] <= pos).unwrap_or(0)
    };
    let mut next = if (at - starts[first]).abs() > 0.5 {
        seen
    } else {
        first
    };

    let slot = Rect::from_min_size(
        pos2(view.right() + CARD_GAP, body.top()),
        vec2(CHIP_W, card_h),
    );
    let half = (card_h / 2.0 - 2.0).clamp(0.0, 48.0);
    if first > 0 {
        let r = Rect::from_min_size(
            slot.min,
            vec2(CHIP_W, if more > 0 { half } else { 48.0_f32.min(card_h) }),
        );
        if chain_chip(
            ui,
            pal,
            r,
            Id::unique(("mixer-chain-back", channel)),
            "\u{2039}",
            ("Earlier stages", "Earlier stages"),
        ) {
            // The page that ends at this one.
            let room = body.width() - CHIP_W - CARD_GAP;
            let mut k = first;
            let mut used = 0.0;
            while k > 0 && used + widths[k - 1] <= room + 0.5 {
                used += widths[k - 1] + CARD_GAP;
                k -= 1;
            }
            next = k.min(first - 1);
        }
    }
    if more > 0 {
        let top = if first > 0 {
            slot.top() + half + 4.0
        } else {
            slot.top()
        };
        let r = Rect::from_min_size(
            pos2(slot.left(), top),
            vec2(
                CHIP_W,
                if first > 0 {
                    half
                } else {
                    48.0_f32.min(card_h)
                },
            ),
        );
        if chain_chip(
            ui,
            pal,
            r,
            Id::unique(("mixer-chain-more", channel)),
            &format!("+{more} \u{203a}"),
            ("More stages", &format!("{more} more stages")),
        ) {
            next = first + n;
        }
    }
    ui.data_mut(|d| d.insert_temp(key, next));
    if next != first {
        ui.ctx().request_repaint();
    }
}

/// One stage: its name, switch, optional Listen sub-header and gain reduction, then its values.
#[allow(clippy::too_many_arguments)]
fn card(
    ui: &mut Ui,
    pal: &Palette,
    rect: Rect,
    d: &Data<'_>,
    channel: &str,
    s: MixerStage,
    params: &[&MixerParam],
    gr: Option<&MixerGainReduction>,
    (rh, cols): (f32, usize),
    out: &mut Out<'_>,
) {
    let name = stage_label(s);
    ui.painter().rect(
        rect,
        CornerRadius::same(RADIUS_SM),
        Color32::TRANSPARENT,
        Stroke::new(1.0, pal.hairline),
        StrokeKind::Inside,
    );
    let mut g = ui.new_child(
        UiBuilder::new()
            .id_salt(("mixer-card", channel, name))
            .max_rect(rect)
            .layout(Layout::top_down(Align::Min))
            .accessibility_role(Role::Group)
            .accessibility_label(name),
    );
    g.set_clip_rect(rect.intersect(ui.clip_rect()));
    widgets::group_bounds(&g, rect);
    let g = &mut g;
    let pad_y = CARD_PAD_Y.min(((rect.height() - ROW_H).max(0.0)) * 0.5);
    let inner = rect.shrink2(vec2(CARD_PAD_X, pad_y));
    let base = Id::unique(("mixer-card", channel, name));
    let enabled = params.iter().find(|p| p.key == "enabled").copied();
    let on = enabled.is_none_or(|p| p.value >= 0.5);
    let has_listen = card_has_listen(s, channel);

    // Heading: icon + full title + optional GR (when no Listen sub-row) + switch.
    let head = Rect::from_min_size(inner.min, vec2(inner.width(), ROW_H));
    let mut rl = RightToLeft::new(head);
    if let Some(p) = enabled
        && let Some(r) = rl.take(widgets::SWITCH.x, widgets::SWITCH.y, head.left())
    {
        let mut v = on;
        if widgets::switch_at(
            g,
            pal,
            r,
            base.with("on"),
            &param_name(p),
            &mut v,
            p.writable,
        )
        .changed()
        {
            out.change(
                channel,
                if channel == MIX {
                    StudioAction::MixerSet {
                        channel: channel.to_owned(),
                        param: p.id.clone(),
                        value: if v { 1.0 } else { 0.0 },
                    }
                } else {
                    StudioAction::MixerStage {
                        channel: channel.to_owned(),
                        stage: s,
                        enabled: v,
                    }
                },
            );
        }
    }
    let gr_reading = gr.and_then(|r| stage_gr(s, r));
    if !has_listen && let Some(r) = gr_reading {
        let g_db = out.slow(&format!("{channel}|gr|{name}"), r);
        let t = format!("GR {}", db_text(g_db));
        // Only where the title keeps its room.
        let title_w = g
            .painter()
            .layout_no_wrap(
                name.to_owned(),
                font(g, Weight::SemiBold, size::LABEL),
                pal.text,
            )
            .size()
            .x;
        let icon_w = if stage_icon(s).is_some() {
            16.0 + space::XS + 2.0
        } else {
            0.0
        };
        if let Some(rr) = rl.take(46.0, ROW_H, head.left() + icon_w + title_w + space::SM) {
            paint_card_gr(g, pal, rr, base.with("gr"), name, g_db, &t);
        }
    }
    let mut x = head.left();
    if let Some(icon) = stage_icon(s) {
        let ir = Rect::from_min_size(pos2(x, head.center().y - 8.0), vec2(16.0, 16.0));
        icon.image_as(16.0, if on { pal.accent } else { pal.text_dim }, on)
            .paint_at(g, ir);
        x += 16.0 + space::XS + 2.0;
    }
    text_in(
        g,
        Rect::from_min_max(pos2(x, head.top()), pos2(rl.x, head.bottom())),
        name,
        font(g, Weight::SemiBold, size::LABEL),
        if on { pal.text } else { pal.text_dim },
        Align::Min,
    );

    // Optional dedicated sub-header row for Listen + GR so Listen never squeezes the title.
    let mut rows_top = head.bottom() + 2.0;
    if has_listen && inner.bottom() - head.bottom() >= SUBHEAD_H + 2.0 {
        let sub = Rect::from_min_size(
            pos2(inner.left(), head.bottom()),
            vec2(inner.width(), SUBHEAD_H),
        );
        let mut srl = RightToLeft::new(sub);
        let lit = out
            .ui
            .listen
            .as_ref()
            .is_some_and(|l| l.channel == channel && l.stage == s);
        if let Some(r) = srl.take(chip_w(g, "Listen"), SUBHEAD_H, sub.left()) {
            let blocked = hearing_block(d, channel);
            let tip = match blocked.filter(|_| !lit) {
                Some(why) => format!("Listen is not available: {why}"),
                None => "Hear only what this stage takes away, for 30 s. Only what you hear; the \
                         recording never changes. Heard in \u{201c}Processed, low delay\u{201d} \
                         listening, which adds no delay."
                    .to_owned(),
            };
            let resp = chip(
                g,
                pal,
                r,
                base.with("listen"),
                "Listen",
                &format!("Listen to what the {} removes", name.to_lowercase()),
                Some(lit),
                blocked.is_none() || lit,
            )
            .on_hover_text(tip);
            if resp.clicked() {
                if lit {
                    out.ui.listen = None;
                    out.ask(StudioAction::MixerListen {
                        channel: channel.to_owned(),
                        stage: None,
                    });
                } else {
                    if let Some(prev) = out.ui.listen.take()
                        && prev.channel != channel
                    {
                        out.ask(StudioAction::MixerListen {
                            channel: prev.channel,
                            stage: None,
                        });
                    }
                    out.ui.listen = Some(super::Listening {
                        channel: channel.to_owned(),
                        stage: s,
                        since: out.now,
                    });
                    out.ask(StudioAction::MixerListen {
                        channel: channel.to_owned(),
                        stage: Some(s),
                    });
                }
            }
            if out
                .ui
                .listen
                .as_ref()
                .is_some_and(|l| l.channel == channel && l.stage == s)
            {
                out.ui.listen_drawn = true;
            }
        }
        if let Some(r) = gr_reading {
            let g_db = out.slow(&format!("{channel}|gr|{name}"), r);
            let t = format!("GR {}", db_text(g_db));
            let gr_rect = Rect::from_min_max(sub.min, pos2(srl.x.max(sub.left()), sub.bottom()));
            if gr_rect.width() >= 36.0 {
                paint_card_gr(g, pal, gr_rect, base.with("gr"), name, g_db, &t);
            }
        }
        rows_top = sub.bottom() + 2.0;
    }

    // The values, scrolling down only when the band is short enough to need it (with a thin
    // Norse scrollbar), and skipped cleanly if there is not room for at least one control row.
    let rows = Rect::from_min_max(pos2(inner.left(), rows_top), inner.max);
    if rows.height() < 12.0 {
        return;
    }
    let mut c = g.new_child(
        UiBuilder::new()
            .id_salt("rows")
            .max_rect(rows)
            .layout(Layout::top_down(Align::Min)),
    );
    c.set_clip_rect(rows.intersect(g.clip_rect()));
    let rows_natural_h = card_rows_height(s, rect.width(), params, rh, cols);
    let mut draw_rows = |ui: &mut Ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        let values: Vec<&MixerParam> = params
            .iter()
            .copied()
            .filter(|p| p.key != "enabled")
            .collect();
        if s == MixerStage::VoiceEq {
            eq_table(ui, pal, d, channel, &values, on, out);
        } else {
            let per_col = values.len().div_ceil(cols).max(1);
            let col_w = (rows.width() - (cols - 1) as f32 * COL_GAP) / cols as f32;
            let top = ui.cursor().top();
            for (j, chunk) in values.chunks(per_col).enumerate() {
                let x = rows.left() + j as f32 * (col_w + COL_GAP);
                let col = Rect::from_min_size(pos2(x, top), vec2(col_w, rows.height()));
                let mut cu = ui.new_child(
                    UiBuilder::new()
                        .id_salt(("mixer-card-col", j))
                        .max_rect(col)
                        .layout(Layout::top_down(Align::Min)),
                );
                cu.spacing_mut().item_spacing.y = 0.0;
                let last = chunk.len() - 1;
                for (i, p) in chunk.iter().copied().enumerate() {
                    if p.stage == MixerStage::Trim && s != MixerStage::Trim {
                        // Trim sits in this card; it keeps its own name for a screen reader.
                        cu.scope_builder(
                            UiBuilder::new()
                                .accessibility_role(Role::Group)
                                .accessibility_label("Trim"),
                            |ui| {
                                param_row(ui, pal, channel, p, rh, out);
                                widgets::group_bounds(ui, ui.min_rect());
                            },
                        );
                    } else {
                        param_row(&mut cu, pal, channel, p, rh, out);
                    }
                    if i < last {
                        cu.add_space(CARD_ROW_GAP);
                    }
                }
            }
        }
    };
    if rows_natural_h <= rows.height() + 0.5 {
        draw_rows(&mut c);
    } else {
        // No half rows and no scrolling inside a card: say what is needed. The Voice EQ card
        // still shows its curve.
        let mut text_r = rows;
        if s == MixerStage::VoiceEq {
            let values: Vec<&MixerParam> = params
                .iter()
                .copied()
                .filter(|p| p.key != "enabled")
                .collect();
            let curve_h = (rows.height() - 14.0).max(0.0);
            let curve = Rect::from_min_size(rows.min, vec2(rows.width(), curve_h));
            if curve_h >= EQ_CURVE_MIN_H {
                eq_curve(&mut c, pal, curve, d, channel, &values, on);
                text_r = Rect::from_min_max(pos2(rows.left(), curve.bottom()), rows.max);
            }
        } else {
            // The first values that fit whole, then the text.
            let fit = (((rows.height() - 14.0 + CARD_ROW_GAP) / (rh + CARD_ROW_GAP)).floor()
                as usize)
                .min(params.len());
            let mut y = rows.top();
            for p in params
                .iter()
                .copied()
                .filter(|p| p.key != "enabled")
                .take(fit)
            {
                let r = Rect::from_min_size(pos2(rows.left(), y), vec2(rows.width(), rh));
                let mut ru = c.new_child(
                    UiBuilder::new()
                        .id_salt(("mixer-card-part", &p.id))
                        .max_rect(r)
                        .layout(Layout::top_down(Align::Min)),
                );
                param_row(&mut ru, pal, channel, p, rh, out);
                y += rh + CARD_ROW_GAP;
            }
            text_r = Rect::from_min_max(pos2(rows.left(), y.min(rows.bottom())), rows.max);
        }
        let low_font = font(&c, Weight::Regular, size::CAPTION);
        label_in(
            &mut c,
            text_r,
            base.with("low"),
            TOO_LOW,
            low_font,
            pal.text_faint,
        );
    }
}

fn paint_card_gr(
    ui: &mut Ui,
    pal: &Palette,
    rect: Rect,
    id: Id,
    stage_name: &str,
    g_db: f32,
    text: &str,
) {
    let resp = ui.interact(rect, id, Sense::hover());
    text_in(
        ui,
        rect,
        text,
        font(ui, Weight::Regular, size::CAPTION),
        pal.text_dim,
        Align::Max,
    );
    resp.widget_info(|| {
        let mut info =
            WidgetInfo::labeled(Role::Meter, true, format!("{stage_name} gain reduction"));
        info.value = Some(f64::from(g_db));
        info.current_text_value = Some(text.to_owned());
        info
    });
    ui.ctx().accesskit_node_builder(resp.id, |node| {
        node.set_min_numeric_value(-f64::from(GR_RANGE));
        node.set_max_numeric_value(0.0);
    });
}

/// One value: its name on the left, its control on the right.
fn param_row(
    ui: &mut Ui,
    pal: &Palette,
    channel: &str,
    p: &MixerParam,
    rh: f32,
    out: &mut Out<'_>,
) {
    let w = ui.available_width();
    let (r, _) = ui.allocate_exact_size(vec2(w, rh), Sense::hover());
    let field_w = FIELD_W.min(w * 0.55);
    let label_r = Rect::from_min_max(r.min, pos2(r.right() - field_w - space::XS, r.bottom()));
    text_in(
        ui,
        label_r,
        &p.label,
        font(ui, Weight::Regular, size::SMALL),
        pal.text_dim,
        Align::Min,
    );
    let field_r = Rect::from_min_max(pos2(r.right() - field_w, r.top()), r.max);
    field(ui, pal, field_r, channel, p, out);
}

/// The control for a value, from its metadata: a switch, a choice of a few steps, a number
/// field (with its unit, range, step and log scale), or a plain number for Q.
fn field(ui: &mut Ui, pal: &Palette, r: Rect, channel: &str, p: &MixerParam, out: &mut Out<'_>) {
    let name = param_name(p);
    let target = Target::Param {
        channel: channel.to_owned(),
        id: p.id.clone(),
    };
    let salt = ("mixer-field", channel.to_owned(), p.id.clone());
    let choices = if p.step > 0.0 {
        ((p.max - p.min) / p.step).round() as usize + 1
    } else {
        usize::MAX
    };
    match p.unit {
        MixerUnit::Switch => {
            let sw = Rect::from_min_size(
                pos2(
                    r.right() - widgets::SWITCH.x,
                    r.center().y - widgets::SWITCH.y / 2.0,
                ),
                widgets::SWITCH,
            );
            let mut on = p.value >= 0.5;
            if widgets::switch_at(ui, pal, sw, Id::unique(salt), &name, &mut on, p.writable)
                .changed()
            {
                out.send(&target, if on { 1.0 } else { 0.0 }, Phase::Now);
            }
        }
        _ if p.stepped && choices <= 4 => {
            let opts: Vec<String> = (0..choices)
                .map(|k| format!("{}", p.min + k as f32 * p.step))
                .collect();
            let refs: Vec<&str> = opts.iter().map(String::as_str).collect();
            let mut sel = (((p.value - p.min) / p.step).round().max(0.0) as usize).min(choices - 1);
            let mut c = ui.new_child(
                UiBuilder::new()
                    .id_salt(salt)
                    .max_rect(r)
                    .layout(Layout::right_to_left(Align::Center)),
            );
            let resp = c
                .scope_builder(
                    UiBuilder::new()
                        .accessibility_role(Role::RadioGroup)
                        .accessibility_label(name.clone()),
                    |ui| widgets::segmented_wide(ui, pal, &mut sel, &refs, p.writable, r.width()),
                )
                .inner;
            if resp.changed() {
                out.send(&target, p.min + sel as f32 * p.step, Phase::Now);
            }
        }
        MixerUnit::Q => {
            let mut v = out.shown(&target, p.value);
            let (resp, changed, refused) = q_field(ui, pal, r, Id::unique(salt), &name, &mut v, p);
            if let Some(why) = refused {
                out.ui.refusal = Some(why);
            } else if let Some(phase) = Phase::of(&resp, changed) {
                out.send(&target, v, phase);
            }
        }
        unit => {
            let u = match unit {
                MixerUnit::Hz => Unit::Hz,
                MixerUnit::Ms => Unit::Ms,
                MixerUnit::Percent => Unit::Percent,
                MixerUnit::Ratio => Unit::Ratio,
                _ => Unit::Db,
            };
            let mut v = f64::from(out.shown(&target, p.value));
            let (min, max) = (f64::from(p.min), f64::from(p.max));
            let per_pixel = if p.scale == MixerScale::Log && min > 0.0 {
                v.max(min) * (max / min).ln() / 400.0
            } else {
                (max - min) / 400.0
            };
            let spec = NumSpec {
                unit: u,
                min,
                max,
                per_pixel,
                step: f64::from(p.step),
                default: Some(f64::from(p.default)),
            };
            let mut c = ui.new_child(
                UiBuilder::new()
                    .max_rect(r)
                    .layout(Layout::left_to_right(Align::Center)),
            );
            if !p.writable {
                c.disable();
            }
            let res = look_pro::num_field(&mut c, pal, salt, &name, &mut v, &spec, r.width());
            if res.clamped {
                out.ui.refusal = Some(format!(
                    "{name} takes {}. Nothing was changed.",
                    spec.range_text()
                ));
            } else if let Some(phase) = Phase::of(&res.response, res.changed) {
                out.send(&target, v as f32, phase);
            }
        }
    }
}

/// The text a plain number field holds while you type.
#[derive(Clone, Debug, Default)]
struct QEdit {
    editing: bool,
    text: String,
    fresh: bool,
    acc: Option<f32>,
}

/// A plain number with two decimals (Q): drag, arrows, or click to type. A typed value outside
/// the range is refused with the reason (third value), never changed to fit.
fn q_field(
    ui: &mut Ui,
    pal: &Palette,
    r: Rect,
    id: Id,
    name: &str,
    value: &mut f32,
    p: &MixerParam,
) -> (Response, bool, Option<String>) {
    let mut st: QEdit = ui.data(|d| d.get_temp(id)).unwrap_or_default();
    let before = *value;
    let mut refused = None;
    let range = Range {
        min: p.min,
        max: p.max,
        step: p.step,
    };
    let range_text = format!("{:.2} to {:.2}", p.min, p.max);
    let resp = if st.editing {
        ui.painter().rect(
            r,
            RADIUS_SM,
            pal.well,
            Stroke::new(2.0, pal.accent),
            StrokeKind::Inside,
        );
        let te_id = id.with("edit");
        let te = ui.put(
            r.shrink2(vec2(space::SM, 0.0)),
            TextEdit::singleline(&mut st.text)
                .id(te_id)
                .font(font(ui, Weight::Medium, size::LABEL))
                .align(Align2::RIGHT_CENTER)
                .frame(egui::Frame::NONE),
        );
        ui.ctx()
            .accesskit_node_builder(te.id, |b| b.set_label(name));
        if st.fresh {
            // Open with the number selected, so typing replaces it.
            st.fresh = false;
            te.request_focus();
            let mut s = TextEdit::load_state(ui.ctx(), te_id).unwrap_or_default();
            s.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                egui::text::CCursor::new(0),
                egui::text::CCursor::new(st.text.chars().count()),
            )));
            s.store(ui.ctx(), te_id);
        }
        let esc = ui.input(|i| i.key_pressed(Key::Escape));
        let enter = ui.input(|i| i.key_pressed(Key::Enter));
        if esc {
            st.editing = false;
        } else if te.lost_focus() || (te.has_focus() && enter) {
            st.editing = false;
            match st.text.trim().replace(',', ".").parse::<f32>() {
                Ok(v) if v.is_finite() && (p.min..=p.max).contains(&v) => *value = v,
                Ok(_) => refused = Some(format!("{name} takes {range_text}. Nothing was changed.")),
                Err(_) => refused = Some(format!("{name} needs a number from {range_text}.")),
            }
        }
        te
    } else {
        let resp = ui.interact(r, id, Sense::click_and_drag());
        if resp.drag_started() {
            st.acc = Some(*value);
        }
        if resp.dragged() {
            let dlt = resp.drag_delta();
            let a = st.acc.get_or_insert(*value);
            *a = (*a + (dlt.x - dlt.y) * p.step / 4.0).clamp(p.min, p.max);
            *value = range.snap(*a);
        } else {
            st.acc = None;
        }
        if resp.has_focus() {
            ui.memory_mut(|m| {
                m.set_focus_lock_filter(
                    id,
                    EventFilter {
                        vertical_arrows: true,
                        ..Default::default()
                    },
                );
            });
            let shift = ui.input(|i| i.modifiers.shift);
            let mods = if shift {
                Modifiers::SHIFT
            } else {
                Modifiers::NONE
            };
            for key in [Key::ArrowUp, Key::ArrowDown] {
                if ui.input_mut(|i| i.consume_key(mods, key))
                    && let Some(v) = widgets::key_step(range, *value, key, shift)
                {
                    *value = v;
                }
            }
            if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
                st.editing = true;
                st.fresh = true;
                st.text = format!("{value:.2}");
            }
        }
        if resp.clicked() {
            st.editing = true;
            st.fresh = true;
            st.text = format!("{value:.2}");
        }
        let edge = if resp.hovered() || resp.dragged() {
            pal.text_faint
        } else {
            pal.hairline
        };
        ui.painter().rect(
            r,
            RADIUS_SM,
            pal.well,
            Stroke::new(1.0, edge),
            StrokeKind::Inside,
        );
        look_pro::paint_tabular(
            ui.painter(),
            pos2(r.right() - space::SM, r.center().y),
            Align::Max,
            &format!("{value:.2}"),
            &font(ui, Weight::Medium, size::LABEL),
            pal.text,
        );
        widgets::focus_ring(ui, pal, r, RADIUS_SM, &resp);
        let resp = resp.on_hover_text(&range_text);
        resp.widget_info(|| WidgetInfo::slider(true, f64::from(*value), name));
        ui.ctx().accesskit_node_builder(resp.id, |node| {
            node.set_min_numeric_value(f64::from(p.min));
            node.set_max_numeric_value(f64::from(p.max));
            if p.step > 0.0 {
                node.set_numeric_value_step(f64::from(p.step));
            }
        });
        resp
    };
    ui.data_mut(|d| d.insert_temp(id, st));
    let changed = *value != before;
    (resp, changed, refused)
}

/// The Voice EQ card: a table of the four bands (frequency, gain, width) and the curve they make
/// (research 05, 5.2). The curve is not for dragging: the numbers set it.
fn eq_table(
    ui: &mut Ui,
    pal: &Palette,
    d: &Data<'_>,
    channel: &str,
    values: &[&MixerParam],
    on: bool,
    out: &mut Out<'_>,
) {
    let rh = space::CONTROL;
    let get = |id: &str| values.iter().copied().find(|p| p.id == id);
    let bands: [(&str, &str, &str, Option<&str>); 4] = [
        ("Warmth", "voice-eq.warmth-freq", "voice-eq.warmth", None),
        (
            "Mud cut",
            "voice-eq.mud-cut-freq",
            "voice-eq.mud-cut",
            Some("voice-eq.mud-cut-q"),
        ),
        (
            "Presence",
            "voice-eq.presence-freq",
            "voice-eq.presence",
            Some("voice-eq.presence-q"),
        ),
        ("Air", "voice-eq.air-freq", "voice-eq.air", None),
    ];
    let w = ui.available_width();
    let table_w = 288.0_f32.min(w);
    let (name_w, freq_w, gain_w) = (56.0, 80.0, 76.0);
    let q_w = (table_w - name_w - freq_w - gain_w - 3.0 * space::XS).max(48.0);
    let top = ui.cursor().top();
    let left = ui.cursor().left();
    let cap = font(ui, Weight::Regular, size::CAPTION);
    let gap = space::XS;
    let header = Rect::from_min_size(pos2(left, top), vec2(table_w, 14.0));
    let mut x = left + name_w + space::XS;
    for (t, cw) in [("Frequency", freq_w), ("Gain", gain_w), ("Width (Q)", q_w)] {
        text_in(
            ui,
            Rect::from_min_size(pos2(x, header.top()), vec2(cw, 14.0)),
            t,
            cap.clone(),
            pal.text_faint,
            Align::Max,
        );
        x += cw + space::XS;
    }
    let mut y = header.bottom() + space::XS;
    let mut used: Vec<&str> = Vec::new();
    for (band, f_id, g_id, q_id) in bands {
        let row = Rect::from_min_size(pos2(left, y), vec2(table_w, rh));
        text_in(
            ui,
            Rect::from_min_size(row.min, vec2(name_w, row.height())),
            band,
            font(ui, Weight::Regular, size::SMALL),
            pal.text_dim,
            Align::Min,
        );
        let mut x = left + name_w + space::XS;
        for (pid, cw) in [(Some(f_id), freq_w), (Some(g_id), gain_w), (q_id, q_w)] {
            let cell = Rect::from_min_size(pos2(x, row.top()), vec2(cw, row.height()));
            match pid.and_then(get) {
                Some(p) => {
                    used.push(pid.unwrap_or_default());
                    field(ui, pal, cell, channel, p, out);
                }
                None if pid.is_none() => {
                    text_in(
                        ui,
                        cell.shrink2(vec2(space::SM, 0.0)),
                        "shelf",
                        font(ui, Weight::Regular, size::SMALL),
                        pal.text_faint,
                        Align::Max,
                    );
                }
                None => {}
            }
            x += cw + space::XS;
        }
        y += rh + gap;
    }
    // The curve beside the table, or under it when the card is narrow.
    let curve = if w - table_w >= EQ_CURVE_MIN_W + space::MD {
        Rect::from_min_max(
            pos2(left + table_w + space::MD, top),
            pos2(left + w, y - gap),
        )
    } else {
        Rect::from_min_size(
            pos2(left, y),
            vec2(table_w.max(EQ_CURVE_MIN_W).min(w), EQ_CURVE_MIN_H),
        )
    };
    let bottom = (y - gap).max(curve.bottom());
    ui.allocate_rect(
        Rect::from_min_max(pos2(left, top), pos2(left + w, bottom)),
        Sense::hover(),
    );
    eq_curve(ui, pal, curve, d, channel, values, on);
    // Anything the table does not know, as plain rows.
    for p in values.iter().filter(|p| !used.contains(&p.id.as_str())) {
        param_row(ui, pal, channel, p, rh, out);
    }
}

/// The curve of the four bands from `nv-dsp`'s own filters, 20 Hz to 20 kHz, ±12 dB.
fn eq_curve(
    ui: &mut Ui,
    pal: &Palette,
    r: Rect,
    _d: &Data<'_>,
    channel: &str,
    values: &[&MixerParam],
    on: bool,
) {
    let v = |id: &str, default: f32| {
        values
            .iter()
            .find(|p| p.id == id)
            .map_or(default, |p| p.value)
    };
    let eq = nv_dsp::VoiceEqParams {
        warmth_db: v("voice-eq.warmth", 0.0),
        warmth_hz: v("voice-eq.warmth-freq", 180.0),
        mud_cut_db: v("voice-eq.mud-cut", 0.0),
        mud_cut_hz: v("voice-eq.mud-cut-freq", 350.0),
        mud_cut_q: v("voice-eq.mud-cut-q", 1.2),
        presence_db: v("voice-eq.presence", 0.0),
        presence_hz: v("voice-eq.presence-freq", 3500.0),
        presence_q: v("voice-eq.presence-q", 1.0),
        air_db: v("voice-eq.air", 0.0),
        air_hz: v("voice-eq.air-freq", 11_000.0),
    };
    let resp = ui.interact(r, Id::unique(("mixer-eq-curve", channel)), Sense::hover());
    if ui.is_rect_visible(r) {
        let p = ui.painter();
        p.rect_filled(r, CornerRadius::same(4), pal.well);
        let (lo, hi) = (20.0f32.ln(), 20_000.0f32.ln());
        let x_of = |f: f32| r.left() + (f.ln() - lo) / (hi - lo) * r.width();
        let y_of = |db: f32| r.center().y - db.clamp(-12.0, 12.0) / 12.0 * (r.height() / 2.0 - 4.0);
        p.hline(r.x_range(), y_of(0.0), Stroke::new(1.0, pal.hairline));
        let cap = font(ui, Weight::Regular, size::CAPTION);
        for (f, t) in [(100.0, "100"), (1000.0, "1k"), (10_000.0, "10k")] {
            let x = x_of(f);
            p.vline(x, r.y_range(), Stroke::new(1.0, pal.hairline));
            let text_w = p
                .layout_no_wrap(t.to_owned(), cap.clone(), pal.text_faint)
                .size()
                .x;
            let (tx, align) = if x + 2.0 + text_w <= r.right() - 2.0 {
                (x + 2.0, Align2::LEFT_BOTTOM)
            } else {
                (x - 2.0, Align2::RIGHT_BOTTOM)
            };
            p.text(
                pos2(tx, r.bottom() - 2.0),
                align,
                t,
                cap.clone(),
                pal.text_faint,
            );
        }
        let n = 96;
        let pts: Vec<egui::Pos2> = (0..=n)
            .map(|i| {
                let f = (lo + (hi - lo) * i as f32 / n as f32).exp();
                let db = if on { eq.response_db(f, 48_000) } else { 0.0 };
                pos2(x_of(f), y_of(db))
            })
            .collect();
        p.line(
            pts,
            Stroke::new(1.5, if on { pal.accent } else { pal.text_faint }),
        );
    }
    let words = format!(
        "Warmth {}, Mud cut {}, Presence {}, Air {}{}",
        format_value(MixerUnit::Db, eq.warmth_db),
        format_value(MixerUnit::Db, eq.mud_cut_db),
        format_value(MixerUnit::Db, eq.presence_db),
        format_value(MixerUnit::Db, eq.air_db),
        if on { "" } else { " (off)" }
    );
    resp.widget_info(|| {
        let mut info = WidgetInfo::labeled(Role::Image, true, "Voice EQ curve");
        info.current_text_value = Some(words.clone());
        info
    });
}
