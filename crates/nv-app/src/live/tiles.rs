//! The voice effects as tiles, and the chosen effect's one slider: the same drawing on the Live
//! tab and in "Apply voice effect…", so the list looks and reads the same in both places.
//!
//! The tiles are drawn like the soundboard's pads: raised, `hover` under the pointer. The chosen
//! one has a 2 px edge (the accent, or grey for Off). One that is remembered but off has no edge,
//! only its second line in the accent: "Turn on again". A group of tiles is one stop for Tab; the
//! arrows move inside it, Space or Enter chooses.

use super::fx::{self, OFF, Tile};
use crate::look::{Palette, RADIUS_SM};
use crate::look_pro::{self, Unit, Weight, size, space};
use crate::widgets;
use eframe::egui::{
    CornerRadius, EventFilter, Id, Key, Modifiers, Rect, Response, RichText, Role, Sense, Stroke,
    StrokeKind, Ui, WidgetInfo, pos2, vec2,
};
use std::{fmt::Debug, hash::Hash};

/// A tile's height (two lines, like a short pad).
const TILE_H: f32 = 56.0;
/// A tile is never narrower than this.
pub const TILE_MIN_W: f32 = 104.0;
/// The room on each side of a tile's text.
const TILE_PAD: f32 = space::SM + 2.0;
/// The slider's name ("Amount", "Quality"): as wide for every effect, so the sliders line up.
const LABEL_W: f32 = 52.0;
/// The width of the slider.
const SLIDER_W: f32 = 260.0;
/// The width of the slider's number.
const VALUE_W: f32 = 40.0;

/// How a tile stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    /// Not chosen.
    Plain,
    /// The effect that is on, or Off when none is.
    Chosen,
    /// Chosen before, off now: one click turns it on.
    Remembered,
}

/// One tile of a [`grid`].
pub struct Face {
    /// What it says.
    pub tile: Tile,
    /// Its accessible name.
    pub name: String,
    /// How it stands.
    pub mark: Mark,
    /// It takes clicks.
    pub enabled: bool,
}

/// How many tile columns fit in `width`: as many as fit, then evened out over the rows.
pub fn columns(width: f32, n: usize) -> usize {
    let n = n.max(1);
    let fit = (((width + space::SM) / (TILE_MIN_W + space::SM)).floor() as usize).clamp(1, n);
    let rows = n.div_ceil(fit);
    n.div_ceil(rows)
}

/// Draws the tiles over the whole width; returns the one that was clicked. The caller puts them
/// in a named radio group.
pub fn grid(ui: &mut Ui, pal: &Palette, salt: impl Hash + Debug, faces: &[Face]) -> Option<usize> {
    let w = ui.available_width();
    let n = faces.len();
    let cols = columns(w, n);
    let rows = n.div_ceil(cols);
    let tw = (w - space::SM * (cols as f32 - 1.0)) / cols as f32;
    let total = vec2(w, TILE_H * rows as f32 + space::SM * (rows as f32 - 1.0));
    let (area, _) = ui.allocate_exact_size(total, Sense::hover());
    let group = ui.make_persistent_id(salt);
    let ids: Vec<Id> = faces.iter().map(|f| group.with(&f.tile.id)).collect();
    let stop = tab_stop(ui, faces, &ids, cols);
    let mut clicked = None;
    for (k, f) in faces.iter().enumerate() {
        let (row, col) = (k / cols, k % cols);
        let at = vec2(
            col as f32 * (tw + space::SM),
            row as f32 * (TILE_H + space::SM),
        );
        let rect = Rect::from_min_size(area.min + at, vec2(tw, TILE_H));
        let sense = match (f.enabled, Some(k) == stop) {
            (true, true) => Sense::click(),
            (true, false) => Sense::CLICK,
            (false, _) => Sense::hover(),
        };
        let resp = ui.interact(rect, ids[k], sense);
        if resp.gained_focus() {
            resp.scroll_to_me(None);
        }
        paint(ui, pal, rect, &resp, f);
        let chosen = f.mark == Mark::Chosen;
        resp.widget_info(|| WidgetInfo::selected(Role::RadioButton, f.enabled, chosen, &f.name));
        if f.mark == Mark::Remembered {
            ui.ctx()
                .accesskit_node_builder(resp.id, |b| b.set_description("Remembered, off now"));
        }
        if f.enabled && resp.clicked() {
            clicked = Some(k);
        }
        resp.on_hover_text(&f.tile.about);
    }
    clicked
}

/// The one tile Tab stops at: the focused one (after an arrow moved it), else the chosen or
/// remembered one, else the first that takes clicks.
fn tab_stop(ui: &Ui, faces: &[Face], ids: &[Id], cols: usize) -> Option<usize> {
    let resting = || {
        let first = |mark| faces.iter().position(|f| f.enabled && f.mark == mark);
        first(Mark::Chosen)
            .or_else(|| first(Mark::Remembered))
            .or_else(|| faces.iter().position(|f| f.enabled))
    };
    let Some(k) = ids.iter().position(|id| ui.memory(|m| m.has_focus(*id))) else {
        return resting();
    };
    ui.memory_mut(|m| {
        m.set_focus_lock_filter(
            ids[k],
            EventFilter {
                horizontal_arrows: true,
                vertical_arrows: true,
                ..Default::default()
            },
        );
    });
    let cols = cols as i32;
    let step = ui.input_mut(|inp| {
        [
            (Key::ArrowLeft, -1),
            (Key::ArrowRight, 1),
            (Key::ArrowUp, -cols),
            (Key::ArrowDown, cols),
        ]
        .into_iter()
        .find(|(key, _)| inp.consume_key(Modifiers::NONE, *key))
        .map(|(_, d)| d)
    });
    let to = step
        .and_then(|d| usize::try_from(k as i32 + d).ok())
        .filter(|to| faces.get(*to).is_some_and(|f| f.enabled));
    match to {
        Some(to) => {
            ui.memory_mut(|m| m.request_focus(ids[to]));
            Some(to)
        }
        None => Some(k),
    }
}

fn paint(ui: &Ui, pal: &Palette, rect: Rect, resp: &Response, f: &Face) {
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let fill = if f.enabled && (resp.hovered() || resp.is_pointer_button_down_on()) {
            pal.hover
        } else {
            pal.raised
        };
        painter.rect_filled(rect, CornerRadius::same(RADIUS_SM), fill);
        if f.mark == Mark::Chosen {
            let edge = if f.tile.id == OFF {
                pal.text_dim
            } else {
                pal.accent
            };
            painter.rect_stroke(
                rect,
                CornerRadius::same(RADIUS_SM),
                Stroke::new(2.0, edge),
                StrokeKind::Inside,
            );
        }
        let painter = painter.with_clip_rect(rect.shrink(1.0));
        let inner = rect.shrink2(vec2(TILE_PAD, space::SM));
        let remembered = f.mark == Mark::Remembered;
        let (name_c, line_c) = match f.enabled {
            false => (pal.text_disabled, pal.text_disabled),
            true if remembered => (pal.text, pal.accent),
            true => (pal.text, pal.text_dim),
        };
        let line = |text: &str, weight, size, colour| {
            let mut job = eframe::egui::text::LayoutJob::simple_singleline(
                text.to_owned(),
                look_pro::font(ui.ctx(), weight, size),
                colour,
            );
            job.wrap = eframe::egui::text::TextWrapping::truncate_at_width(inner.width());
            painter.layout_job(job)
        };
        let g = line(&f.tile.name, Weight::Medium, size::LABEL, name_c);
        painter.galley(pos2(inner.left(), inner.top() + 1.0), g, name_c);
        let second = if remembered {
            fx::TURN_ON_AGAIN
        } else {
            &f.tile.line
        };
        let g = line(second, Weight::Regular, size::SMALL, line_c);
        let y = inner.bottom() - g.size().y;
        painter.galley(pos2(inner.left(), y), g, line_c);
    }
    widgets::focus_ring(ui, pal, rect, RADIUS_SM, resp);
}

/// The chosen effect's one slider: its name ("Tone"), the track and the number. `name` is the
/// slider's accessible name; `lit` while the effect is on.
pub fn amount(
    ui: &mut Ui,
    pal: &Palette,
    (label, name): (&str, &str),
    value: &mut f32,
    lit: bool,
    active: bool,
) -> Response {
    ui.horizontal(|ui| {
        ui.set_height(space::CONTROL);
        ui.spacing_mut().item_spacing.x = space::XS;
        let (label_c, value_c) = if active {
            (pal.text_dim, pal.text)
        } else {
            (pal.text_disabled, pal.text_disabled)
        };
        ui.allocate_ui_with_layout(
            vec2(LABEL_W, space::CONTROL),
            eframe::egui::Layout::left_to_right(eframe::egui::Align::Center),
            |ui| {
                ui.set_min_width(LABEL_W);
                ui.label(
                    RichText::new(label)
                        .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                        .color(label_c),
                );
            },
        );
        let range = widgets::Range {
            min: fx::AMOUNT.0,
            max: fx::AMOUNT.1,
            step: 1.0,
        };
        let resp = ui
            .allocate_ui(vec2(SLIDER_W, space::CONTROL), |ui| {
                widgets::well_slider(ui, pal, name, value, range, lit, active)
            })
            .inner;
        let (number, unit) = look_pro::format_parts(f64::from(*value), Unit::Percent);
        look_pro::readout_text(ui, pal, &number, unit, size::LABEL, VALUE_W, value_c);
        resp
    })
    .inner
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::Harness;

    #[test]
    fn the_tiles_fit_the_width_in_even_rows() {
        assert_eq!(columns(1864.0, 13), 13, "a wide window: one row");
        assert_eq!(columns(1224.0, 13), 7, "two rows of 7 and 6");
        assert_eq!(columns(560.0, 13), 5, "three rows");
        assert_eq!(columns(50.0, 13), 1);
    }

    /// Nothing on a ready-made tile is cut, not even on the narrowest one.
    #[test]
    fn every_text_fits_the_narrowest_tile() {
        let effects: Vec<_> = nv_dsp::VoiceEffect::READY
            .into_iter()
            .map(|e| nv_ipc::VoiceFxEffectInfo {
                id: e.id().into(),
                name: e.name().into(),
                description: e.description().into(),
                builtin: true,
                ..Default::default()
            })
            .collect();
        let tiles = fx::tiles_of(&effects);
        let mut h = Harness::builder().build_ui_state(
            move |ui, wide: &mut Vec<(String, f32)>| {
                look_pro::install_fonts(ui.ctx());
                let width = |ui: &Ui, text: &str, w, s| {
                    let font = look_pro::font(ui.ctx(), w, s);
                    ui.painter()
                        .layout_no_wrap(text.into(), font, Default::default())
                        .size()
                        .x
                };
                wide.clear();
                for t in &tiles {
                    let name = width(ui, &t.name, Weight::Medium, size::LABEL);
                    wide.push((t.name.clone(), name));
                    let line = width(ui, &t.line, Weight::Regular, size::SMALL);
                    wide.push((t.line.clone(), line));
                }
                for text in [fx::TURN_ON_AGAIN, fx::SAVED_LINE] {
                    let line = width(ui, text, Weight::Regular, size::SMALL);
                    wide.push((text.to_owned(), line));
                }
            },
            Vec::new(),
        );
        h.run();
        let room = TILE_MIN_W - 2.0 * TILE_PAD;
        for (text, w) in h.state() {
            assert!(*w <= room, "{text:?} is {w} wide, room for {room}");
        }
    }
}
