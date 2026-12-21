//! The microphone test: pick a source (a Norse Voice device or any PipeWire source, D17.30),
//! see its level per channel with a plain verdict (including true peak when reported), see and
//! switch how you hear yourself (Off, Direct, "Processed, low delay", "Lower delay"; D17.32
//! point 7) and reset the feedback guard via `MonitorSet` / `MonitorResetFeedback`, see the
//! engine's quantum and real-time priority from `MonitorStatus`, and measure mouth-to-ear delay
//! via `LoopMeasure` (L3). Research 04 §3, research 06 §1.4–1.6.
//!
//! Shown over the tracks while `view.sheet == Some(Sheet::Tester)`. The meter stream runs only
//! then: [`StudioView::sync_meters`] opens it for the chosen source and closes it with the sheet,
//! and the window draws at the meter rate only while readings come (CONTRIBUTING.md). The meters keep
//! their ballistics against the readings' audio clock ([`super::state::TesterMeter`]), so nothing
//! here asks for a repaint except the 4 Hz numbers, once, while a newer value waits. Testing never
//! changes the system's default source or its volume (D17.9).

use super::state::{Listen, LoopState, SourceEntry, StudioAction, StudioView, TesterMeter};
use crate::icons::Icon;
use crate::look::{self, Palette};
use crate::look_pro::{self, Unit, Weight, size, space};
use crate::widgets;
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, Label, Layout, Rect, RichText, Role, ScrollArea,
    Sense, Stroke, StrokeKind, Ui, UiBuilder, WidgetInfo, pos2, vec2,
};
use nv_ipc::{MonitorMode, MonitorStatus, OutputKind};

/// The level to aim for when speaking normally, in dBFS.
pub const TARGET_DB: f32 = -18.0;
/// Below this the source is taken as silent: nobody is speaking yet.
pub const SILENT_BELOW_DB: f32 = -50.0;
/// Speech peaks below this are too low (research 04, 3.1).
pub const LOW_BELOW_DB: f32 = -24.0;
/// Speech peaks above this are too hot (research 04, 3.1).
pub const HOT_ABOVE_DB: f32 = -6.0;
/// Above this the bar turns from careful to failed ("Near clipping", research 04, 3.1).
const NEAR_CLIP_DB: f32 = -3.0;
/// The lowest level the bar shows.
const SCALE_MIN: f32 = -60.0;

/// From this width the sources sit in a column beside the rest.
const TWO_COLUMNS: f32 = 720.0;
/// The source column's width.
const SOURCE_COLUMN: f32 = 248.0;
/// The widest the level, listening and delay column gets, so lines stay readable.
const CONTENT_MAX: f32 = 960.0;
/// A source row's height.
const ROW: f32 = 40.0;
/// The bar's height.
const BAR: f32 = 10.0;
/// The clip box beside the bar.
const CLIP_BOX: f32 = 34.0;
/// The PodMic USB's model key: it has direct monitoring of its own (research 04, 3.4).
const PODMIC: &str = "podmic-usb";
/// The Wireless Micro's model key: in Split, TX1 is left and TX2 right.
const WIRELESS: &str = "wireless-micro";

/// What the level of one channel means while speaking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Nothing that sounds like speech.
    Silent,
    /// Speech peaks below [`LOW_BELOW_DB`].
    TooLow,
    /// Between [`LOW_BELOW_DB`] and [`HOT_ABOVE_DB`].
    Good,
    /// Speech peaks above [`HOT_ABOVE_DB`].
    TooHot,
    /// A sample clipped in the last few seconds.
    Clipping,
}

impl Verdict {
    /// The word on screen.
    pub fn text(self) -> &'static str {
        match self {
            Verdict::Silent => "No speech yet",
            Verdict::TooLow => "Too low",
            Verdict::Good => "Good",
            Verdict::TooHot => "Too hot",
            Verdict::Clipping => "Clipping",
        }
    }

    /// What to do about it.
    pub fn advice(self) -> &'static str {
        match self {
            Verdict::Silent => "Speak normally, about a hand's width from the microphone.",
            Verdict::TooLow => "Turn the gain up or move closer.",
            Verdict::Good => "Keep this distance and level.",
            Verdict::TooHot => "Turn the gain down or move back a little.",
            Verdict::Clipping => "The sound is distorted. Turn the gain down.",
        }
    }

    fn colour(self, pal: &Palette) -> Color32 {
        match self {
            Verdict::Silent => pal.text_dim,
            Verdict::TooLow | Verdict::TooHot => pal.warning,
            Verdict::Good => pal.success,
            Verdict::Clipping => pal.danger,
        }
    }
}

/// The verdict for the loudest peak of the last seconds, in dBFS, and whether a sample clipped
/// then. Clipping wins; then the thresholds, each bound belonging to the better side.
pub fn verdict(loudest_db: f32, clipped: bool) -> Verdict {
    if clipped {
        Verdict::Clipping
    } else if loudest_db < SILENT_BELOW_DB {
        Verdict::Silent
    } else if loudest_db < LOW_BELOW_DB {
        Verdict::TooLow
    } else if loudest_db <= HOT_ABOVE_DB {
        Verdict::Good
    } else {
        Verdict::TooHot
    }
}

/// Draws the microphone test into its body.
pub fn show(ui: &mut Ui, view: &mut StudioView, pal: &Palette, actions: &mut Vec<StudioAction>) {
    if !view.tester.loaded {
        // Read as the test opens; closing it forgets this, so it is read again next time.
        view.tester.loaded = true;
        actions.push(StudioAction::TesterSources);
    }
    ScrollArea::vertical()
        .id_salt("tester")
        .auto_shrink(false)
        .show(ui, |ui| {
            let w = ui.available_width();
            ui.spacing_mut().item_spacing.y = space::XS;
            // Room for the scroll bar, so nothing on the right sits under it.
            let w = w - space::LG;
            if w >= TWO_COLUMNS {
                ui.horizontal_top(|ui| {
                    ui.vertical(|ui| {
                        ui.set_width(SOURCE_COLUMN);
                        sources(ui, view, pal, actions);
                    });
                    ui.add_space(space::XL);
                    ui.vertical(|ui| {
                        ui.set_width((w - SOURCE_COLUMN - space::XL).min(CONTENT_MAX));
                        rest(ui, view, pal, actions);
                    });
                });
            } else {
                // A small window: the level first, then the sources.
                ui.set_width(w);
                let entry = view.tester.selected_entry();
                level(ui, view, pal, entry.as_ref(), actions);
                sources(ui, view, pal, actions);
                if let Some(e) = &entry {
                    listening(ui, view, pal, e, actions);
                    delay(ui, view, pal, e, actions);
                }
            }
        });
}

/// Level, listening and delay for the chosen source.
fn rest(ui: &mut Ui, view: &mut StudioView, pal: &Palette, actions: &mut Vec<StudioAction>) {
    let entry = view.tester.selected_entry();
    level(ui, view, pal, entry.as_ref(), actions);
    if let Some(e) = &entry {
        listening(ui, view, pal, e, actions);
        delay(ui, view, pal, e, actions);
    }
}

/// A named group with its heading in small capitals.
fn section(ui: &mut Ui, pal: &Palette, name: &str, add: impl FnOnce(&mut Ui)) {
    ui.scope_builder(
        UiBuilder::new()
            .accessibility_role(Role::Group)
            .accessibility_label(name),
        |ui| {
            look_pro::region_heading(ui, pal, name);
            ui.add_space(space::XS);
            add(ui);
        },
    );
    ui.add_space(space::LG);
}

/// A line of small text that wraps, in `colour`.
fn note(ui: &mut Ui, pal: &Palette, text: &str, colour: Option<Color32>) {
    ui.add(
        Label::new(
            RichText::new(text)
                .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                .color(colour.unwrap_or(pal.text_dim)),
        )
        .wrap(),
    );
}

// ---- sources ------------------------------------------------------------------------------

fn sources(ui: &mut Ui, view: &StudioView, pal: &Palette, actions: &mut Vec<StudioAction>) {
    section(ui, pal, "Source", |ui| {
        let entries = view.tester.entries();
        if entries.is_empty() {
            note(
                ui,
                pal,
                "No microphone found. Connect one, then press Look again.",
                None,
            );
        }
        for e in &entries {
            let on = view.tester.selected.as_deref() == Some(e.id.as_str());
            if source_row(ui, pal, e, on).clicked() && !on {
                actions.push(StudioAction::TesterSource(e.id.clone()));
            }
        }
        ui.add_space(space::XS);
        if look::action_button(ui, pal, "Look again")
            .on_hover_text("Read the list of microphones again")
            .clicked()
        {
            actions.push(StudioAction::TesterSources);
        }
        note(
            ui,
            pal,
            "Testing never changes your system's default microphone or its volume.",
            Some(pal.text_faint),
        );
    });
}

/// One source: its name and a quiet detail line, chosen like a radio button.
fn source_row(ui: &mut Ui, pal: &Palette, e: &SourceEntry, on: bool) -> egui::Response {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(vec2(w, ROW), Sense::click());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let fill = if on {
            pal.raised
        } else if resp.hovered() {
            pal.hover
        } else {
            Color32::TRANSPARENT
        };
        p.rect_filled(rect, CornerRadius::same(crate::look::RADIUS_SM), fill);
        if on {
            let mark = Rect::from_min_size(
                pos2(rect.left() + 2.0, rect.top() + 10.0),
                vec2(3.0, ROW - 20.0),
            );
            p.rect_filled(mark, CornerRadius::same(1), pal.accent);
        }
        let x = rect.left() + space::MD;
        let room = rect.width() - space::MD - space::SM;
        let name = look_pro::font(ui.ctx(), Weight::Medium, size::LABEL);
        let small = look_pro::font(ui.ctx(), Weight::Regular, size::CAPTION);
        let line = |text: &str, font: egui::FontId, colour: Color32| {
            let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, colour);
            job.wrap = egui::text::TextWrapping::truncate_at_width(room);
            ui.painter().layout_job(job)
        };
        let top = line(&e.name, name, if on { pal.text } else { pal.text_dim });
        let bottom = line(&e.detail, small, pal.text_faint);
        let h = top.size().y + 2.0 + bottom.size().y;
        let y = rect.center().y - h / 2.0;
        p.galley(pos2(x, y), top.clone(), pal.text);
        p.galley(pos2(x, y + top.size().y + 2.0), bottom, pal.text_faint);
    }
    widgets::focus_ring(ui, pal, rect, crate::look::RADIUS_SM, &resp);
    resp.widget_info(|| WidgetInfo::selected(Role::RadioButton, true, on, &e.name));
    resp
}

// ---- level --------------------------------------------------------------------------------

fn level(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    entry: Option<&SourceEntry>,
    actions: &mut Vec<StudioAction>,
) {
    section(ui, pal, "Level", |ui| {
        let t = &mut view.tester;
        note(
            ui,
            pal,
            &format!(
                "Aim for about {} dBFS when you speak normally.",
                db_text(TARGET_DB).trim_end_matches(".0")
            ),
            Some(pal.text),
        );
        if let Some(a) = t.audio.as_ref().filter(|a| !a.available) {
            let why = a.reason.as_deref().unwrap_or("It was switched off.");
            note(
                ui,
                pal,
                &format!("The audio engine is off. {why}"),
                Some(pal.warning),
            );
        }
        if let Some(why) = t.ended.clone() {
            note(
                ui,
                pal,
                &format!("The meter stopped. {why}"),
                Some(pal.warning),
            );
            if look::action_button(ui, pal, "Try again").clicked() {
                actions.push(StudioAction::TesterRetry);
            }
            return;
        }
        if entry.is_none() {
            note(ui, pal, "Pick a source to see its level.", None);
            return;
        }
        if t.meters.is_empty() {
            note(ui, pal, "Starting the meter\u{2026}", None);
            return;
        }
        ui.add_space(space::XS);
        let count = t.meters.len();
        for m in &mut t.meters {
            let name = channel_name(entry, &m.id, count);
            meter(ui, pal, &name, m);
            ui.add_space(space::SM);
        }
        let worst = t
            .meters
            .iter()
            .map(|m| verdict(m.loudest_db, m.clipped()))
            .max_by_key(|v| match v {
                Verdict::Good => 0,
                Verdict::Silent => 1,
                Verdict::TooLow => 2,
                Verdict::TooHot => 3,
                Verdict::Clipping => 4,
            });
        if let Some(v) = worst {
            note(ui, pal, v.advice(), None);
        }
    });
}

/// What a channel is called: TX1 and TX2 for a Wireless Micro in Split, left and right for
/// other stereo sources.
fn channel_name(entry: Option<&SourceEntry>, id: &str, count: usize) -> String {
    let n: usize = id
        .strip_prefix("in.")
        .and_then(|n| n.parse().ok())
        .unwrap_or(0);
    let wireless = entry.and_then(|e| e.model.as_deref()) == Some(WIRELESS);
    match (count, n) {
        (1, _) => "Input".into(),
        (2, 1) if wireless => "TX1 (left)".into(),
        (2, 2) if wireless => "TX2 (right)".into(),
        (2, 1) => "Left".into(),
        (2, 2) => "Right".into(),
        _ => format!("Channel {n}"),
    }
}

/// One channel: its name and verdict, the bar with the clip box, the scale, and the numbers.
fn meter(ui: &mut Ui, pal: &Palette, name: &str, m: &mut TesterMeter) {
    let v = verdict(m.loudest_db, m.clipped());
    let w = ui.available_width();
    ui.allocate_ui_with_layout(
        vec2(w, size::SMALL * 1.5),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.label(
                RichText::new(name)
                    .font(look_pro::font(ui.ctx(), Weight::Medium, size::SMALL))
                    .color(pal.text),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new(v.text())
                        .font(look_pro::font(ui.ctx(), Weight::SemiBold, size::SMALL))
                        .color(v.colour(pal)),
                );
            });
        },
    );
    let (row, _) = ui.allocate_exact_size(vec2(w, BAR), Sense::hover());
    let bar = Rect::from_min_max(
        row.min,
        pos2(row.right() - CLIP_BOX - space::SM, row.bottom()),
    );
    let clip = Rect::from_min_max(pos2(bar.right() + space::SM, row.top()), row.max);
    let resp = ui.interact(
        bar,
        ui.make_persistent_id(("tester-meter", name)),
        Sense::hover(),
    );
    if ui.is_rect_visible(row) {
        paint_bar(ui, pal, bar, m);
        paint_clip(ui, pal, clip, m.clipped());
    }
    let mut text = format!(
        "{} dBFS peak, {} dBFS RMS",
        db_text(m.peak_db),
        db_text(m.rms_db)
    );
    if let Some(l) = m.lufs_s {
        text.push_str(&format!(", {} LUFS short-term", db_text(l)));
    }
    if let Some(tp) = m.true_peak_db {
        text.push_str(&format!(", {} dBTP true peak", db_text(tp)));
    }
    text.push_str(&format!(", {}", v.text()));
    let label = format!("{name} level");
    resp.widget_info(|| {
        let mut info = WidgetInfo::labeled(Role::Meter, true, &label);
        info.value = Some(f64::from(m.peak_db));
        info.current_text_value = Some(text.clone());
        info
    });
    ui.ctx().accesskit_node_builder(resp.id, |node| {
        node.set_min_numeric_value(f64::from(SCALE_MIN));
        node.set_max_numeric_value(0.0);
    });
    let (scale_row, _) = ui.allocate_exact_size(vec2(w, size::CAPTION * 1.3), Sense::hover());
    if ui.is_rect_visible(scale_row) {
        paint_scale(ui, pal, bar.x_range(), scale_row);
    }
    numbers(ui, pal, m);
}

/// A level as the meter writes it: one decimal and a real minus.
fn db_text(db: f32) -> String {
    look_pro::format_parts(f64::from(db), Unit::Db).0
}

/// Where `db` lands on a bar from `left` to `right`.
fn x_of(db: f32, left: f32, right: f32) -> f32 {
    let f = (db.clamp(SCALE_MIN, 0.0) - SCALE_MIN) / -SCALE_MIN;
    left + (right - left) * f
}

/// The bar: the falling peak soft, the RMS solid, in fine, careful and failed zones, the hold
/// line, and the target mark at −18 dBFS.
fn paint_bar(ui: &Ui, pal: &Palette, bar: Rect, m: &TesterMeter) {
    let p = ui.painter();
    p.rect_filled(bar, CornerRadius::same(2), pal.well);
    let x = |db: f32| x_of(db, bar.left(), bar.right());
    let zones = [
        (SCALE_MIN, HOT_ABOVE_DB, pal.success),
        (HOT_ABOVE_DB, NEAR_CLIP_DB, pal.warning),
        (NEAR_CLIP_DB, 0.0, pal.danger),
    ];
    for (lo, hi, colour) in zones {
        for (level, fill) in [(m.bar_db, colour.gamma_multiply(0.45)), (m.rms_db, colour)] {
            let end = level.min(hi);
            if end > lo {
                let r = Rect::from_x_y_ranges(x(lo)..=x(end), bar.y_range());
                p.rect_filled(r, CornerRadius::ZERO, fill);
            }
        }
    }
    // The good range as a hairline under the bar, and the target as a tick through it.
    let good = Rect::from_x_y_ranges(
        x(LOW_BELOW_DB)..=x(HOT_ABOVE_DB),
        bar.bottom() - 1.0..=bar.bottom(),
    );
    p.rect_filled(good, CornerRadius::ZERO, pal.text_faint);
    let target = x(TARGET_DB);
    p.vline(
        target,
        bar.top() - 2.0..=bar.bottom() + 2.0,
        Stroke::new(1.0, pal.text_dim),
    );
    if m.hold_db > SCALE_MIN {
        let hx = x(m.hold_db).min(bar.right() - 1.0);
        p.vline(hx, bar.y_range(), Stroke::new(2.0, pal.text));
    }
}

/// The clip box: lit for a few seconds after the last clipped sample, never blinking.
fn paint_clip(ui: &Ui, pal: &Palette, r: Rect, on: bool) {
    let p = ui.painter();
    let font = look_pro::font(ui.ctx(), Weight::SemiBold, 8.0);
    if on {
        p.rect_filled(r, CornerRadius::same(2), pal.danger);
        p.text(r.center(), Align2::CENTER_CENTER, "CLIP", font, pal.card);
    } else {
        p.rect_stroke(
            r,
            CornerRadius::same(2),
            Stroke::new(1.0, pal.hairline),
            StrokeKind::Inside,
        );
        p.text(
            r.center(),
            Align2::CENTER_CENTER,
            "CLIP",
            font,
            pal.text_faint,
        );
    }
}

/// The scale under the bar, labels picked so they never touch: 0, the target, the hot line and
/// the floor first.
fn paint_scale(ui: &Ui, pal: &Palette, xs: egui::Rangef, row: Rect) {
    let font = look_pro::font(ui.ctx(), Weight::Regular, size::CAPTION);
    let mut placed: Vec<f32> = Vec::new();
    for db in [
        0.0,
        TARGET_DB,
        HOT_ABOVE_DB,
        SCALE_MIN,
        -12.0,
        LOW_BELOW_DB,
        -40.0,
        -3.0,
    ] {
        let x = x_of(db, xs.min, xs.max);
        if placed.iter().any(|p| (p - x).abs() < 26.0) {
            continue;
        }
        placed.push(x);
        let text = db_text(db).trim_end_matches(".0").to_owned();
        let colour = if db == TARGET_DB {
            pal.text
        } else {
            pal.text_faint
        };
        let align = if db == SCALE_MIN {
            Align::Min
        } else if db == 0.0 {
            Align::Max
        } else {
            Align::Center
        };
        look_pro::paint_tabular(
            ui.painter(),
            pos2(x, row.center().y),
            align,
            &text,
            &font,
            colour,
        );
    }
}

/// Peak, RMS, short-term loudness and true peak (when sent), at 4 Hz.
fn numbers(ui: &mut Ui, pal: &Palette, m: &mut TesterMeter) {
    let values = [
        ("Peak", Some(m.peak_db), Unit::Db),
        ("RMS", Some(m.rms_db), Unit::Db),
        ("Short-term", m.lufs_s, Unit::Lufs),
        ("True peak", m.true_peak_db, Unit::Dbtp),
    ];
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = space::XS;
        for ((label, value, unit), readout) in values.into_iter().zip(m.readouts.iter_mut()) {
            let Some(v) = value else { continue };
            ui.label(
                RichText::new(label)
                    .font(look_pro::font(ui.ctx(), Weight::Regular, size::CAPTION))
                    .color(pal.text_dim),
            );
            let width = if unit == Unit::Db { 64.0 } else { 84.0 };
            readout.show(ui, pal, f64::from(v), unit, size::SMALL, width);
            ui.add_space(space::MD);
        }
    });
}

// ---- listening ----------------------------------------------------------------------------

/// What is on now for `m`.
fn listen_of(m: Option<&MonitorStatus>) -> Listen {
    match m {
        Some(m) if m.enabled => match m.mode {
            MonitorMode::Direct => Listen::Direct,
            MonitorMode::ProcessedLowLatency => Listen::ProcessedLowDelay,
        },
        _ => Listen::Off,
    }
}

fn listening(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    e: &SourceEntry,
    actions: &mut Vec<StudioAction>,
) {
    let mon = view.tester.monitor(&e.id).cloned();
    let can_listen = view.tester.can_listen;
    let audio_off = view.tester.audio.as_ref().is_some_and(|a| !a.available);
    let audio_output = view.tester.audio.as_ref().and_then(|a| a.output);
    let actual_q = mon
        .as_ref()
        .and_then(|m| m.actual_quantum)
        .or(view.tester.timing.quantum);
    let requested_q = mon.as_ref().and_then(|m| m.requested_quantum);
    let realtime = mon
        .as_ref()
        .and_then(|m| m.realtime_priority)
        .or(view.tester.timing.realtime);
    let lower_avail = mon
        .as_ref()
        .and_then(|m| m.lower_delay_available)
        .or(realtime);
    section(ui, pal, "Listening", |ui| {
        let now = listen_of(mon.as_ref());
        let options = [Listen::Off, Listen::Direct, Listen::ProcessedLowDelay];
        let mut sel = options.iter().position(|l| *l == now).unwrap_or(0);
        let lower_now = requested_q.or(actual_q) == Some(128);
        let resp = widgets::segmented(
            ui,
            pal,
            &mut sel,
            &["Off", "Direct", "Processed, low delay"],
            can_listen,
        );
        if resp.changed() {
            actions.push(StudioAction::TesterListen {
                listen: options[sel],
                lower_delay: lower_now,
            });
        }
        // Lower delay asks for 128 samples, only when real-time / lower delay is available.
        if lower_avail == Some(true) {
            let (row, _) = ui.allocate_exact_size(
                vec2(ui.available_width(), widgets::SWITCH.y + 4.0),
                Sense::hover(),
            );
            let sw = Rect::from_min_size(
                pos2(row.left(), row.center().y - widgets::SWITCH.y / 2.0),
                widgets::SWITCH,
            );
            let mut on = lower_now;
            let label = "Lower delay";
            let id = ui.make_persistent_id("tester-lower-delay");
            if widgets::switch_at(ui, pal, sw, id, label, &mut on, can_listen).changed() {
                actions.push(StudioAction::TesterListen {
                    listen: options[sel],
                    lower_delay: on,
                });
            }
            ui.painter().text(
                pos2(sw.right() + space::SM, row.center().y),
                Align2::LEFT_CENTER,
                "Lower delay (128 samples instead of 256)",
                look_pro::font(ui.ctx(), Weight::Regular, size::SMALL),
                if can_listen {
                    pal.text_dim
                } else {
                    pal.text_faint
                },
            );
            if lower_now && let Some(actual) = actual_q.filter(|&q| q != 128) {
                note(
                    ui,
                    pal,
                    &format!(
                        "Lower delay (128 samples) was requested, but the graph is running at \
                         {actual} samples."
                    ),
                    Some(pal.warning),
                );
            }
        }
        if !can_listen {
            let why = if audio_off {
                "Listening is off while the audio engine is unavailable."
            } else {
                "Reading the audio engine\u{2026}"
            };
            note(ui, pal, why, Some(pal.text_faint));
        }
        let kind = mon
            .as_ref()
            .and_then(|m| m.output.as_ref().map(|o| o.kind))
            .or(audio_output);
        let need_hp_confirm = matches!(kind, Some(OutputKind::Speaker | OutputKind::Unknown))
            && !mon.as_ref().is_some_and(|m| m.headphones_confirmed);
        if need_hp_confirm {
            ui.checkbox(
                &mut view.tester.headphones_confirmed,
                "I am wearing headphones",
            );
        }
        if now == Listen::ProcessedLowDelay {
            note(
                ui,
                pal,
                "You hear the processing without noise reduction. The recording keeps it.",
                None,
            );
        }
        let dual_warn = mon.as_ref().is_some_and(|m| {
            m.enabled
                && (view.tester.direct_monitor(&e.id) == Some(true)
                    || m.warnings.iter().any(|w| is_dual_monitor_warning(w)))
        });
        if dual_warn {
            note(
                ui,
                pal,
                "Direct monitoring is on in the microphone, so listening here plays your voice \
                 twice. Turn off Direct monitoring on the Device tab, or set Listening to Off.",
                Some(pal.warning),
            );
        } else if e.model.as_deref() == Some(PODMIC)
            && !mon
                .as_ref()
                .is_some_and(|m| m.enabled && view.tester.direct_monitor(&e.id) == Some(false))
        {
            note(
                ui,
                pal,
                "Use the PodMic USB's own direct monitoring: it has no delay. Turn it on under \
                 Monitor on the Device tab. Listening here as well, you hear yourself twice.",
                Some(pal.text),
            );
        }
        if let Some(m) = &mon {
            monitor_notes(ui, pal, m, audio_output, dual_warn, actions);
        }
        note(
            ui,
            pal,
            "If it starts to howl, listening stops by itself.",
            Some(pal.text_faint),
        );
    });
}

/// True when `w` is a service dual-monitoring warning already rendered by [`listening`].
pub(super) fn is_dual_monitor_warning(w: &str) -> bool {
    w.contains("Direct monitoring is on in the microphone")
}

/// Bluetooth, speakers, a feedback stop (with Reset feedback), a refusal, and the service's
/// other warnings.
fn monitor_notes(
    ui: &mut Ui,
    pal: &Palette,
    m: &MonitorStatus,
    output: Option<OutputKind>,
    dual_warn: bool,
    actions: &mut Vec<StudioAction>,
) {
    let out = m.output.as_ref();
    let bluetooth = out.is_some_and(|o| o.is_bluetooth);
    if bluetooth {
        // Not blocked, but the delay is shown (D17.32 point 12).
        let ms = m
            .latency_ms
            .or_else(|| out.and_then(|o| o.latency_ms).map(|v| v as f32));
        let delay = ms.map_or(String::new(), |ms| format!("Delay about {ms:.0} ms. "));
        note(
            ui,
            pal,
            &format!(
                "{delay}Bluetooth adds about 150\u{2013}300 ms. Use wired headphones to hear \
                 yourself."
            ),
            Some(pal.warning),
        );
    }
    let kind = out.map(|o| o.kind).or(output);
    if matches!(kind, Some(OutputKind::Speaker | OutputKind::Unknown)) && !m.headphones_confirmed {
        note(
            ui,
            pal,
            "This output may be speakers. Use headphones, or the sound may feed back.",
            Some(pal.warning),
        );
    }
    if m.feedback_tripped {
        note(
            ui,
            pal,
            "Listening stopped: it sounded like feedback.",
            Some(pal.danger),
        );
        if look::action_button(ui, pal, "Reset feedback")
            .on_hover_text("Clear the feedback guard so listening can be turned back on")
            .clicked()
        {
            actions.push(StudioAction::TesterResetFeedback);
        }
    }
    if let Some(why) = &m.blocked_reason {
        let already_shown = m.feedback_tripped && why.to_lowercase().contains("feedback");
        if !already_shown {
            note(ui, pal, why, Some(pal.warning));
        }
    }
    for w in &m.warnings {
        let shown = (bluetooth && w.contains("Bluetooth"))
            || (m.feedback_tripped && w.contains("feedback"))
            || (dual_warn && is_dual_monitor_warning(w));
        if !shown {
            note(ui, pal, w, Some(pal.warning));
        }
    }
}

// ---- delay --------------------------------------------------------------------------------

fn delay(
    ui: &mut Ui,
    view: &StudioView,
    pal: &Palette,
    e: &SourceEntry,
    actions: &mut Vec<StudioAction>,
) {
    let t = &view.tester;
    let rate = t.audio.as_ref().and_then(|a| a.rate).unwrap_or(48_000);
    let mon = t.monitor(&e.id);
    let actual_q = mon.and_then(|m| m.actual_quantum).or(t.timing.quantum);
    let requested_q = mon.and_then(|m| m.requested_quantum);
    let realtime_priority = mon.and_then(|m| m.realtime_priority).or(t.timing.realtime);
    let chain = view.chain_latency(&e.id);
    let processing = match chain {
        None => "No channel strip for this source".to_owned(),
        Some((_, false)) => "None: it is processed in the microphone".to_owned(),
        Some((_, true)) => format!(
            "{:.1} ms later in the recording, not when you listen",
            super::state::recording_delay_ms()
        ),
    };
    let buffer = match (actual_q, requested_q) {
        (Some(actual), Some(req)) if req != actual => format!(
            "{actual} samples ({:.1} ms; requested {req})",
            f64::from(actual) * 1000.0 / f64::from(rate)
        ),
        (Some(q), _) => format!(
            "{q} samples ({:.1} ms)",
            f64::from(q) * 1000.0 / f64::from(rate)
        ),
        (None, Some(req)) => format!("{req} samples requested"),
        (None, None) => "Not reported yet".to_owned(),
    };
    let realtime = match realtime_priority {
        Some(true) => "Yes",
        Some(false) => "No: audio may crackle under load",
        None => "Not reported yet",
    };
    let hearing = match (listen_of(mon), mon.and_then(|m| m.latency_ms)) {
        (Listen::Off, _) => "Listening is off".to_owned(),
        (_, Some(ms)) => format!("About {ms:.0} ms"),
        (_, None) => "Not measured".to_owned(),
    };
    section(ui, pal, "Delay", |ui| {
        let rows = [
            ("Processing", processing.as_str()),
            ("Buffer", buffer.as_str()),
            ("Real-time priority", realtime),
            ("You hear yourself", hearing.as_str()),
        ];
        egui::Grid::new("tester-delay")
            .num_columns(2)
            .spacing(vec2(space::LG, space::XS))
            .min_row_height(size::SMALL * 1.4)
            .show(ui, |ui| {
                for (label, value) in rows {
                    ui.label(
                        RichText::new(label)
                            .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                            .color(pal.text_dim),
                    );
                    ui.label(
                        RichText::new(value)
                            .font(look_pro::font(ui.ctx(), Weight::Medium, size::SMALL))
                            .color(pal.text),
                    );
                    ui.end_row();
                }
            });
        if realtime_priority == Some(true)
            && mon.and_then(|m| m.lower_delay_available) == Some(false)
        {
            note(
                ui,
                pal,
                "Lower delay (128 samples) is not available on this audio backend.",
                None,
            );
        }
        if let Some((ms, true)) = chain
            && ms > 0.0
        {
            note(
                ui,
                pal,
                "\u{201c}Processed, low delay\u{201d} leaves out the stages that add delay, so \
                 you hear yourself sooner.",
                None,
            );
        }
        if t.can_measure {
            ui.add_space(space::SM);
            measure(ui, pal, &t.loop_state, actions);
        }
    });
}

/// The loop measurement (L3): the button and its result.
fn measure(ui: &mut Ui, pal: &Palette, state: &LoopState, actions: &mut Vec<StudioAction>) {
    let busy = *state == LoopState::Measuring;
    if look::action_icon_button(
        ui,
        pal,
        Some(Icon::Headphones),
        Some("Measure delay"),
        "Measure delay",
        !busy,
    )
    .on_hover_text("A short sweep plays in your headphones and the microphone hears it")
    .clicked()
        && !busy
    {
        actions.push(StudioAction::TesterMeasureDelay);
    }
    match state {
        LoopState::Idle => note(
            ui,
            pal,
            "Hold your headphones to the microphone, then press Measure delay.",
            None,
        ),
        LoopState::Measuring => note(ui, pal, "Measuring\u{2026}", None),
        LoopState::Done(r) => {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("Mouth to ear")
                        .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                        .color(pal.text_dim),
                );
                look_pro::readout_text(
                    ui,
                    pal,
                    &format!("{:.1}", r.latency_ms),
                    " ms",
                    size::TITLE,
                    72.0,
                    pal.text,
                );
                let rate = if r.sample_rate % 1000 == 0 {
                    format!("{} kHz", r.sample_rate / 1000)
                } else {
                    format!("{:.1} kHz", f64::from(r.sample_rate) / 1000.0)
                };
                let details = match r.quantum {
                    Some(q) => format!("at {q} samples \u{b7} {rate}"),
                    None => format!("at {rate}"),
                };
                ui.label(
                    RichText::new(details)
                        .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                        .color(pal.text_dim),
                );
            });
            note(
                ui,
                pal,
                &format!(
                    "Confidence {:.0}% \u{b7} Peak SNR {:.1} dB",
                    (r.confidence * 100.0).clamp(0.0, 100.0),
                    r.peak_snr_db
                ),
                None,
            );
            if r.confidence < 0.3 {
                note(
                    ui,
                    pal,
                    "The sweep was faint. Measure again with the headphones closer.",
                    Some(pal.warning),
                );
            }
            for w in &r.warnings {
                note(ui, pal, w, Some(pal.warning));
            }
        }
        LoopState::Failed(why) => note(ui, pal, why, Some(pal.warning)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_verdict_follows_the_thresholds() {
        let cases = [
            (-120.0, false, Verdict::Silent),
            (-50.1, false, Verdict::Silent),
            (-50.0, false, Verdict::TooLow),
            (-24.1, false, Verdict::TooLow),
            (-24.0, false, Verdict::Good),
            (TARGET_DB, false, Verdict::Good),
            (-6.0, false, Verdict::Good),
            (-5.9, false, Verdict::TooHot),
            (-0.1, false, Verdict::TooHot),
            (-30.0, true, Verdict::Clipping),
            (-120.0, true, Verdict::Clipping),
        ];
        for (db, clipped, want) in cases {
            assert_eq!(verdict(db, clipped), want, "{db} dBFS, clipped {clipped}");
        }
    }

    #[test]
    fn the_target_is_good_and_every_verdict_has_words() {
        assert_eq!(verdict(TARGET_DB, false), Verdict::Good);
        for v in [
            Verdict::Silent,
            Verdict::TooLow,
            Verdict::Good,
            Verdict::TooHot,
            Verdict::Clipping,
        ] {
            assert!(!v.text().is_empty() && v.advice().ends_with('.'));
        }
    }

    #[test]
    fn channels_are_named_for_what_they_carry() {
        let entry = |model: &str| SourceEntry {
            id: "x".into(),
            name: "x".into(),
            detail: String::new(),
            model: Some(model.into()),
        };
        let w = entry(WIRELESS);
        assert_eq!(channel_name(Some(&w), "in.1", 2), "TX1 (left)");
        assert_eq!(channel_name(Some(&w), "in.2", 2), "TX2 (right)");
        assert_eq!(channel_name(None, "in.2", 2), "Right");
        assert_eq!(channel_name(Some(&entry(PODMIC)), "in.1", 1), "Input");
        assert_eq!(channel_name(None, "in.3", 4), "Channel 3");
    }

    #[test]
    fn the_scale_maps_the_floor_and_full_scale_to_the_ends() {
        assert_eq!(x_of(SCALE_MIN, 0.0, 600.0), 0.0);
        assert_eq!(x_of(-120.0, 0.0, 600.0), 0.0);
        assert_eq!(x_of(0.0, 0.0, 600.0), 600.0);
        assert_eq!(x_of(-30.0, 0.0, 600.0), 300.0);
    }
}
