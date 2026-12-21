//! The pad grid: four rows of four, the same in the tab and in the own window (research 07, 9.2).
//!
//! A pad is a raised card: a 3 px colour stripe on top when it has a colour, its name, the play
//! mode's icon and name, its length in tabular digits and its key. While it plays it gets a 2 px
//! accent edge and a thin progress bar at the bottom; nothing blinks, and nothing is drawn on a
//! timer while nothing plays. An empty slot is an outline with a faint "+" ("Drop a sound" shows
//! only while it is hovered or has the keyboard). A tall pad shows its waveform faintly; a pad
//! whose file is missing gets a warning edge and a "!".
//!
//! A "Voice effect" pad (VX8) is drawn the same way and plays nothing: its icon is the
//! microphone, its second line says Toggle or Hold and names the effect, and while its effect is
//! on (whoever switched it on: the pad, the Live tab, the tray or the command line) it has the
//! 2 px accent edge of a playing pad and "On" where a sound shows its length.
//!
//! Pointer: a click plays (or stops a toggle or loop that plays) and selects the pad; a Hold pad
//! plays while the button is held; a right click plays it in the headphones only (cue). Keyboard:
//! Tab reaches the pads, the arrows move between them, Space or Enter plays the focused one.
//! Files dropped from the desktop land on the pad under the pointer (a pad with a sound gets the
//! first file as its new clip), then fill the next empty slots.

use super::keys::slot_key_text;
use super::library::LibraryDrag;
use super::state::{COLUMNS, Held, SLOTS, SbAction, SoundboardView, length_text, mode_name};
use crate::icons::Icon;
use crate::look::{Palette, RADIUS_SM};
use crate::look_pro::{self, Weight, size, space};
use crate::studio::keymap::Keys;
use crate::widgets;
use eframe::egui::{
    self, Align, Color32, CornerRadius, EventFilter, Key, Modifiers, Rect, Response, Role, Sense,
    Stroke, StrokeKind, Ui, WidgetInfo, pos2, vec2,
};
use nv_ipc::{SoundboardPad, SoundboardPadTint, SoundboardPlayMode, StudioCaller};
use std::path::PathBuf;

/// Space between pads.
pub const GAP: f32 = space::SM;
/// A pad is never lower than this (the grid scrolls below it).
pub const MIN_PAD: f32 = 44.0;
/// A pad is never higher than this (the grid fills the height up to it).
pub const MAX_PAD: f32 = 260.0;
/// From this height a pad shows its waveform and its key on a line of its own.
const TALL: f32 = 84.0;
/// Below this height a pad shows one line.
const TWO_LINES: f32 = 64.0;

/// The colour of a tint, from the palette (`None` for a plain pad).
pub fn tint_colour(pal: &Palette, t: Option<SoundboardPadTint>) -> Option<Color32> {
    match t? {
        SoundboardPadTint::Neutral => None,
        SoundboardPadTint::Accent => Some(pal.accent),
        SoundboardPadTint::Success => Some(pal.success),
        SoundboardPadTint::Warning => Some(pal.warning),
        SoundboardPadTint::Danger => Some(pal.danger),
        SoundboardPadTint::Muted => Some(pal.text_faint),
    }
}

/// A play mode's icon.
pub fn mode_icon(m: SoundboardPlayMode) -> Icon {
    match m {
        SoundboardPlayMode::OneShot => Icon::Play,
        SoundboardPlayMode::Toggle => Icon::Power,
        SoundboardPlayMode::Hold => Icon::Pause,
        SoundboardPlayMode::Loop => Icon::Restore,
    }
}

/// The grid's height for `width` and the room there is (four rows).
pub fn pad_height(rect: Rect) -> f32 {
    let rows = (SLOTS as usize).div_ceil(COLUMNS) as f32;
    ((rect.height() - GAP * (rows - 1.0)) / rows).clamp(MIN_PAD, MAX_PAD)
}

/// A pad's accessible name: "Pad 3, Applause", or "Empty pad 3".
pub fn pad_name(slot: u8, pad: Option<&SoundboardPad>) -> String {
    match pad {
        Some(p) => format!("Pad {}, {}", slot + 1, p.label),
        None => format!("Empty pad {}", slot + 1),
    }
}

/// Draws the grid into `rect` and collects what it asks for.
pub fn show(
    ui: &mut Ui,
    rect: Rect,
    view: &mut SoundboardView,
    pal: &Palette,
    keys: &Keys,
    now: f64,
    actions: &mut Vec<SbAction>,
) {
    let h = pad_height(rect);
    let w = ((rect.width() - GAP * (COLUMNS as f32 - 1.0)) / COLUMNS as f32).max(40.0);
    let rows = (SLOTS as usize).div_ceil(COLUMNS);
    let total = vec2(rect.width(), h * rows as f32 + GAP * (rows as f32 - 1.0));
    let mut cells = Vec::with_capacity(SLOTS as usize);
    let draw = |ui: &mut Ui,
                view: &mut SoundboardView,
                actions: &mut Vec<SbAction>,
                cells: &mut Vec<(u8, Rect)>| {
        let (area, _) = ui.allocate_exact_size(total, Sense::hover());
        for slot in 0..SLOTS {
            let (r, c) = (usize::from(slot) / COLUMNS, usize::from(slot) % COLUMNS);
            let cell = Rect::from_min_size(
                area.min + vec2(c as f32 * (w + GAP), r as f32 * (h + GAP)),
                vec2(w, h),
            );
            cells.push((slot, cell));
            pad(ui, cell, slot, view, pal, keys, now, actions);
        }
    };
    if total.y > rect.height() + 1.0 {
        egui::ScrollArea::vertical()
            .id_salt("nv-soundboard-grid")
            .max_height(rect.height())
            .auto_shrink([false, true])
            .show(ui, |ui| draw(ui, view, actions, &mut cells));
    } else {
        draw(ui, view, actions, &mut cells);
    }
    drops(ui, view, &cells, actions);
}

/// One slot.
#[allow(clippy::too_many_arguments)]
fn pad(
    ui: &mut Ui,
    rect: Rect,
    slot: u8,
    view: &mut SoundboardView,
    pal: &Palette,
    keys: &Keys,
    now: f64,
    actions: &mut Vec<SbAction>,
) {
    let id = ui.scope_id().with(("nv-soundboard-pad", slot));
    let resp = ui.interact(rect, id, Sense::click());
    if view.focus_slot == Some(slot) {
        resp.request_focus();
        view.focus_slot = None;
    }
    arrows(ui, &resp, slot, view);
    let selected = view.selected == Some(slot);
    let dropping = (ui.input(|i| !i.raw.hovered_files.is_empty())
        && ui
            .input(|i| i.pointer.hover_pos())
            .is_some_and(|p| rect.contains(p)))
        || resp.dnd_hover_payload::<LibraryDrag>().is_some();
    // A sound dragged out of the library lands on this pad when it is empty, else on the next
    // empty one.
    if let Some(d) = resp.dnd_release_payload::<LibraryDrag>() {
        let slot = view.pad_at(slot).is_none().then_some(slot);
        actions.push(SbAction::LibraryPutOn {
            key: d.key.clone(),
            slot,
        });
    }
    let key = slot_key_text(keys, slot);
    let Some(p) = view.pad_at(slot).cloned() else {
        empty(ui, pal, rect, &resp, selected, dropping, slot);
        if resp.clicked() {
            view.selected = Some(slot);
        }
        if resp.double_clicked() {
            view.selected = Some(slot);
            view.open_browser(super::state::Browse::Add(slot), None, pal);
        }
        return;
    };
    let voice = view.voice(&p.id, now).cloned();
    let playing = voice.is_some();
    let progress = voice.as_ref().and_then(|v| view.progress(v, now));

    // What the pointer and the keyboard ask for.
    pad_input(ui, &resp, slot, &p, view, now, actions);
    let fx_name = p.voice_fx.as_ref().map(|f| view.fx.name_of(&f.effect));

    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let fill = if resp.hovered() || resp.is_pointer_button_down_on() {
            pal.hover
        } else {
            pal.raised
        };
        painter.rect_filled(rect, CornerRadius::same(RADIUS_SM), fill);
        if rect.height() >= TALL {
            wave(ui, pal, rect, &p, progress);
        }
        if let Some(c) = tint_colour(pal, p.tint) {
            let stripe = Rect::from_min_size(rect.min, vec2(rect.width(), 3.0));
            painter.rect_filled(
                stripe,
                CornerRadius {
                    nw: RADIUS_SM,
                    ne: RADIUS_SM,
                    sw: 0,
                    se: 0,
                },
                c,
            );
        }
        let edge = if playing {
            Some(Stroke::new(2.0, pal.accent))
        } else if dropping {
            Some(Stroke::new(2.0, pal.accent.gamma_multiply(0.6)))
        } else if selected {
            Some(Stroke::new(1.0, pal.text_dim))
        } else if p.unavailable_reason.is_some() {
            Some(Stroke::new(1.0, pal.warning.gamma_multiply(0.7)))
        } else {
            None
        };
        if let Some(s) = edge {
            painter.rect_stroke(rect, CornerRadius::same(RADIUS_SM), s, StrokeKind::Inside);
        }
        face(
            ui,
            pal,
            rect,
            &p,
            voice.as_ref(),
            key.as_deref(),
            view,
            now,
            fx_name.as_deref(),
        );
        if let Some(f) = progress {
            let bar = Rect::from_min_max(
                pos2(rect.left() + 6.0, rect.bottom() - 6.0),
                pos2(rect.right() - 6.0, rect.bottom() - 3.0),
            );
            let painter = ui.painter();
            painter.rect_filled(bar, CornerRadius::same(1), pal.well);
            painter.rect_filled(
                Rect::from_min_max(bar.min, pos2(bar.left() + bar.width() * f, bar.bottom())),
                CornerRadius::same(1),
                pal.accent,
            );
        }
    }
    widgets::focus_ring(ui, pal, rect, RADIUS_SM, &resp);
    pad_info(&resp, slot, &p, playing);
    let tip = pad_tip_with(&p, key.as_deref(), fx_name.as_deref());
    resp.on_hover_text(tip);
}

/// What the pointer and the keyboard ask of the pad `p` in `slot` (`resp` is its response): a
/// click plays it (or stops a toggle or loop that plays), a Hold pad plays while the button or
/// Space or Enter is held, a right click plays it in the headphones only. The pad row in the
/// Recording studio uses the same, so a pad does the same wherever it is pressed.
pub(crate) fn pad_input(
    ui: &Ui,
    resp: &Response,
    slot: u8,
    p: &SoundboardPad,
    view: &mut SoundboardView,
    now: f64,
    actions: &mut Vec<SbAction>,
) {
    let viewport = ui.ctx().viewport_id();
    if p.mode == SoundboardPlayMode::Hold {
        let down = resp.is_pointer_button_down_on() && ui.input(|i| i.pointer.primary_down());
        if down && view.held.is_none() {
            view.selected = Some(slot);
            view.held = Some(Held {
                pad_id: p.id.clone(),
                key: None,
                viewport,
            });
            actions.push(SbAction::Play {
                pad_id: p.id.clone(),
                cue_only: false,
            });
        } else if resp.clicked() && view.held.is_none() {
            // From the keyboard: plays while Space or Enter is down, else a short tap.
            view.selected = Some(slot);
            actions.push(SbAction::Play {
                pad_id: p.id.clone(),
                cue_only: false,
            });
            let held = [Key::Space, Key::Enter]
                .into_iter()
                .find(|k| ui.input(|i| i.key_down(*k)));
            match held {
                Some(k) => {
                    view.held = Some(Held {
                        pad_id: p.id.clone(),
                        key: Some(k),
                        viewport,
                    })
                }
                None => actions.push(SbAction::Stop(p.id.clone())),
            }
        }
    } else if resp.clicked() {
        view.selected = Some(slot);
        actions.push(view.trigger(p, now));
    }
    // A voice effect pad has no headphones-only way: it makes no sound.
    if resp.secondary_clicked() && p.voice_fx.is_none() {
        view.selected = Some(slot);
        actions.push(SbAction::Play {
            pad_id: p.id.clone(),
            cue_only: true,
        });
    }
}

/// A pad for a screen reader: a button named "Pad 3, Applause"; a toggle or loop says whether
/// it plays.
pub(crate) fn pad_info(resp: &Response, slot: u8, p: &SoundboardPad, playing: bool) {
    let name = pad_name(slot, Some(p));
    // A voice effect pad says whether its effect is on, in either mode.
    let toggles = p.voice_fx.is_some()
        || matches!(
            p.mode,
            SoundboardPlayMode::Toggle | SoundboardPlayMode::Loop
        );
    resp.widget_info(|| {
        if toggles {
            WidgetInfo::selected(Role::Button, true, playing, &name)
        } else {
            WidgetInfo::labeled(Role::Button, true, &name)
        }
    });
}

/// A pad's tip: name, mode, length, key, why it is unavailable, and the right click.
pub(crate) fn pad_tip(p: &SoundboardPad, key: Option<&str>) -> String {
    pad_tip_with(p, key, None)
}

/// [`pad_tip`] with the name of a voice effect pad's effect (its id when `None`).
pub(crate) fn pad_tip_with(p: &SoundboardPad, key: Option<&str>, fx_name: Option<&str>) -> String {
    if let Some(fx) = &p.voice_fx {
        let effect = fx_name.unwrap_or(&fx.effect);
        let how = match p.mode {
            SoundboardPlayMode::Hold => "on while you hold it, then back as it was",
            _ => "press to switch on, press again to switch off",
        };
        let mut tip = format!(
            "{}, voice effect {effect}, {}: {how}",
            p.label,
            mode_name(p.mode)
        );
        if let Some(k) = key {
            tip.push_str(&format!(", key {k}"));
        }
        if let Some(why) = &p.unavailable_reason {
            tip.push_str(&format!(". Unavailable: {why}"));
        }
        tip.push_str(". It makes no sound.");
        return tip;
    }
    let mut tip = format!("{}, {}", p.label, mode_name(p.mode));
    if let Some(ms) = super::state::played_ms(p) {
        tip.push_str(&format!(", {}", length_text(ms)));
    }
    if let Some(k) = key {
        tip.push_str(&format!(", key {k}"));
    }
    if let Some(why) = &p.unavailable_reason {
        tip.push_str(&format!(". Unavailable: {why}"));
    }
    tip.push_str(". Right-click to hear it in your headphones only.");
    tip
}

/// The pad's waveform, faint, between its two lines and the key; a hairline playhead while it
/// plays.
fn wave(ui: &Ui, pal: &Palette, rect: Rect, p: &SoundboardPad, progress: Option<f32>) {
    if p.waveform.is_empty() {
        return;
    }
    let area = Rect::from_min_max(
        pos2(rect.left() + 8.0, rect.top() + 46.0),
        pos2(rect.right() - 8.0, rect.bottom() - 22.0),
    );
    if area.height() < 12.0 || area.width() < 24.0 {
        return;
    }
    let painter = ui.painter().with_clip_rect(rect.shrink(1.0));
    let bars = ((area.width() / 3.0) as usize).clamp(8, p.waveform.len());
    let per = p.waveform.len() as f32 / bars as f32;
    let half = area.height() / 2.0;
    let colour = pal.text_faint.gamma_multiply(0.35);
    for i in 0..bars {
        let (a, b) = (
            (i as f32 * per) as usize,
            (((i + 1) as f32 * per) as usize).max(1),
        );
        let amp = p.waveform[a..b.min(p.waveform.len()).max(a + 1)]
            .iter()
            .map(|(lo, hi)| lo.abs().max(hi.abs()))
            .fold(0.0_f32, f32::max)
            .clamp(0.05, 1.0);
        let x = area.left() + (i as f32 + 0.5) * area.width() / bars as f32;
        let h = (amp * half).max(1.0);
        painter.line_segment(
            [pos2(x, area.center().y - h), pos2(x, area.center().y + h)],
            Stroke::new(1.6, colour),
        );
    }
    if let Some(f) = progress {
        let x = area.left() + area.width() * f;
        painter.vline(x, area.y_range(), Stroke::new(1.0, pal.accent));
    }
}

/// The text and marks on a pad.
#[allow(clippy::too_many_arguments)]
fn face(
    ui: &Ui,
    pal: &Palette,
    rect: Rect,
    p: &SoundboardPad,
    voice: Option<&nv_ipc::SoundboardActivePad>,
    key: Option<&str>,
    view: &SoundboardView,
    now: f64,
    fx_name: Option<&str>,
) {
    let painter = ui.painter().with_clip_rect(rect.shrink(1.0));
    let inner = rect.shrink2(vec2(space::SM + 2.0, space::SM));
    let name_font = look_pro::font(ui.ctx(), Weight::Medium, size::LABEL);
    let small = look_pro::font(ui.ctx(), Weight::Regular, size::SMALL);
    let caption = look_pro::font(ui.ctx(), Weight::Regular, size::CAPTION);
    let unavailable = p.unavailable_reason.is_some();
    // The length, or what is left of a one-shot while it plays (in quarter seconds, so the
    // number moves calmly).
    let length = match voice {
        Some(v) if v.remaining_ms.is_some() => {
            let left = v
                .duration_ms
                .unwrap_or(0)
                .saturating_sub(view.position_ms(v, now));
            let q = left.div_ceil(250) * 250;
            Some(format!("{}{}", look_pro::MINUS, length_text(q)))
        }
        _ => super::state::played_ms(p).map(length_text),
    };
    // A voice effect pad has no length: it says "On" while its effect is on.
    let is_fx = p.voice_fx.is_some();
    let length = if is_fx {
        voice.map(|_| "On".to_owned())
    } else {
        length
    };
    let kind_icon = if is_fx { Icon::Mic } else { mode_icon(p.mode) };
    let two = rect.height() >= TWO_LINES;
    let icon_size = 14.0;
    let name_colour = if unavailable { pal.text_dim } else { pal.text };
    let top = inner.top() + if two { 8.0 } else { inner.height() / 2.0 };
    let mut left = inner.left();
    if !two {
        let r = Rect::from_center_size(
            pos2(left + icon_size / 2.0, top),
            vec2(icon_size, icon_size),
        );
        kind_icon
            .image_as(icon_size, pal.text_dim, voice.is_some())
            .paint_at(ui, r);
        left += icon_size + space::XS + 2.0;
    }
    let length_w = if unavailable {
        14.0 + space::SM
    } else {
        length.as_ref().map_or(0.0, |t| {
            look_pro::tabular_width(ui.ctx(), &small, t) + space::SM
        })
    };
    let name_w = (inner.right() - left - length_w).max(10.0);
    let mut job = egui::text::LayoutJob::simple_singleline(p.label.clone(), name_font, name_colour);
    job.wrap = egui::text::TextWrapping::truncate_at_width(name_w);
    let g = painter.layout_job(job);
    painter.galley(pos2(left, top - g.size().y / 2.0), g, name_colour);
    if unavailable {
        let c = pos2(inner.right() - 7.0, top);
        painter.circle_filled(c, 7.0, pal.warning);
        painter.text(
            c,
            egui::Align2::CENTER_CENTER,
            "!",
            look_pro::font(ui.ctx(), Weight::SemiBold, size::SMALL),
            pal.card,
        );
    } else if let Some(t) = &length {
        look_pro::paint_tabular(
            &painter,
            pos2(inner.right(), top),
            Align::Max,
            t,
            &small,
            if is_fx { pal.accent } else { pal.text_dim },
        );
    }
    if !two {
        return;
    }
    // The second line: the mode, and what is special about the pad.
    let y = top + 20.0;
    let r = Rect::from_center_size(
        pos2(inner.left() + icon_size / 2.0, y),
        vec2(icon_size, icon_size),
    );
    kind_icon
        .image_as(icon_size, pal.text_dim, voice.is_some())
        .paint_at(ui, r);
    let mut x = r.right() + space::XS + 2.0;
    let mut mark = |text: &str, colour: Color32| {
        let g = painter.layout_no_wrap(text.to_owned(), small.clone(), colour);
        if x + g.size().x <= inner.right() {
            let w = g.size().x;
            painter.galley(pos2(x, y - g.size().y / 2.0), g, colour);
            x += w + space::SM;
        }
    };
    mark(mode_name(p.mode), pal.text_dim);
    if let (Some(fx), Some(name)) = (&p.voice_fx, fx_name) {
        mark(name, pal.text_dim);
        if let Some(c) = &fx.channel {
            mark(&view.fx.channel_label(c), pal.text_faint);
        }
    }
    if unavailable {
        mark("Unavailable", pal.warning);
    }
    if voice.is_some_and(|v| v.by == StudioCaller::Agent) {
        mark("Assistant", pal.text);
    }
    if p.cue_only || voice.is_some_and(|v| v.cue_only) {
        mark("Cue", pal.text_dim);
    }
    // The key, bottom right, when there is room for a third line.
    if let Some(k) = key
        && rect.height() >= TALL
    {
        look_pro::paint_tabular(
            &painter,
            pos2(inner.right(), inner.bottom() - 6.0),
            Align::Max,
            k,
            &caption,
            pal.text_faint,
        );
    }
}

/// An empty slot: an outline and "Empty".
fn empty(
    ui: &Ui,
    pal: &Palette,
    rect: Rect,
    resp: &Response,
    selected: bool,
    dropping: bool,
    slot: u8,
) {
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        if resp.hovered() {
            painter.rect_filled(rect, CornerRadius::same(RADIUS_SM), pal.card);
        }
        let stroke = if dropping {
            Stroke::new(2.0, pal.accent.gamma_multiply(0.6))
        } else if selected {
            Stroke::new(1.0, pal.text_dim)
        } else {
            Stroke::new(1.0, pal.hairline)
        };
        painter.rect_stroke(
            rect,
            CornerRadius::same(RADIUS_SM),
            stroke,
            StrokeKind::Inside,
        );
        let eager = dropping || resp.hovered() || resp.has_focus();
        let faint = pal.text_faint.gamma_multiply(if eager { 0.9 } else { 0.5 });
        let two = eager && rect.height() >= 56.0;
        let at = rect.center() - vec2(0.0, if two { 8.0 } else { 0.0 });
        let r = Rect::from_center_size(at, vec2(18.0, 18.0));
        Icon::Plus.image_as(18.0, faint, false).paint_at(ui, r);
        if eager {
            let text = if dropping {
                "Drop to add"
            } else {
                "Drop a sound"
            };
            let font = look_pro::font(ui.ctx(), Weight::Regular, size::SMALL);
            if two {
                painter.text(
                    rect.center() + vec2(0.0, 14.0),
                    egui::Align2::CENTER_CENTER,
                    text,
                    font,
                    pal.text_dim,
                );
            } else {
                painter.text(
                    pos2(rect.center().x + 14.0, rect.center().y),
                    egui::Align2::LEFT_CENTER,
                    text,
                    font,
                    pal.text_dim,
                );
            }
        }
    }
    widgets::focus_ring(ui, pal, rect, RADIUS_SM, resp);
    let name = pad_name(slot, None);
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, &name));
}

/// The arrows move the focus between pads while one has it.
fn arrows(ui: &Ui, resp: &Response, slot: u8, view: &mut SoundboardView) {
    if !resp.has_focus() {
        return;
    }
    ui.memory_mut(|m| {
        m.set_focus_lock_filter(
            resp.id,
            EventFilter {
                horizontal_arrows: true,
                vertical_arrows: true,
                ..Default::default()
            },
        );
    });
    let cols = COLUMNS as i32;
    let step = ui.input_mut(|i| {
        [
            (Key::ArrowLeft, -1),
            (Key::ArrowRight, 1),
            (Key::ArrowUp, -cols),
            (Key::ArrowDown, cols),
        ]
        .into_iter()
        .find(|(k, _)| i.consume_key(Modifiers::NONE, *k))
        .map(|(_, d)| d)
    });
    if let Some(d) = step {
        let to = i32::from(slot) + d;
        if (0..i32::from(SLOTS)).contains(&to) {
            view.focus_slot = Some(to as u8);
        }
    }
}

/// Files and folders dropped on the window: onto the pad under the pointer, else the selected
/// slot, else the first empty one; the rest fill the next empty slots, and a folder is listed
/// for its sound files (`SoundboardView::plan_import`).
fn drops(ui: &Ui, view: &mut SoundboardView, cells: &[(u8, Rect)], actions: &mut Vec<SbAction>) {
    let (files, at): (Vec<PathBuf>, _) = ui.input(|i| {
        (
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect(),
            i.pointer.hover_pos().or(i.pointer.latest_pos()),
        )
    });
    if files.is_empty() {
        return;
    }
    let under = at.and_then(|p| cells.iter().find(|(_, r)| r.contains(p)).map(|(s, _)| *s));
    actions.extend(view.plan_import(files, under, true));
}
