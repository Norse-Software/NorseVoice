//! The app's own widgets: well slider, switch, segmented control, card, badge, notice, the rows of
//! a device card and the level caption. They draw with [`Palette`] roles only, show a visible focus
//! ring for keyboard use and never ask for a repaint on their own.
//!
//! The card rows ([`text_line`], [`switch_at`], [`level_caption`], [`more_line`]) draw into a rect
//! the caller has already reserved, so text never runs into a control: a label is cut short with an
//! ellipsis before it can reach the value beside it.

use crate::look::{self, Palette, RADIUS_CARD, RADIUS_SM};
use eframe::egui::{
    self, Align2, Color32, CornerRadius, EventFilter, FontId, Frame, Id, Key, Margin, Modifiers,
    Rect, Response, RichText, Role, Sense, Stroke, StrokeKind, Ui, WidgetInfo, pos2,
    text::LayoutJob, vec2,
};

/// A focus ring: 2 px accent, 2 px away from the widget.
pub fn focus_ring(ui: &Ui, pal: &Palette, rect: Rect, radius: u8, resp: &Response) {
    if resp.has_focus() {
        ui.painter().rect_stroke(
            rect.expand(3.0),
            CornerRadius::same(radius.saturating_add(3)),
            Stroke::new(2.0, pal.accent),
            StrokeKind::Middle,
        );
    }
}

/// A card: opaque, hairline edge, radius 10 (D5: cards are never see-through).
pub fn card<R>(
    ui: &mut Ui,
    pal: &Palette,
    add: impl FnOnce(&mut Ui) -> R,
) -> egui::InnerResponse<R> {
    Frame::NONE
        .fill(pal.card)
        .stroke(Stroke::new(1.0, pal.hairline))
        .corner_radius(CornerRadius::same(RADIUS_CARD))
        .inner_margin(Margin::same(16))
        .show(ui, add)
}

/// Card title.
pub fn card_title(ui: &mut Ui, pal: &Palette, title: &str, on: bool) -> Response {
    let colour = if on { pal.text } else { pal.text_dim };
    ui.label(RichText::new(title).size(14.0).strong().color(colour))
}

/// Section caption above a group of cards.
pub fn caption(ui: &mut Ui, pal: &Palette, text: &str) -> Response {
    ui.label(
        RichText::new(text.to_uppercase())
            .size(11.0)
            .color(pal.text_dim),
    )
}

/// How a badge is coloured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    /// Neutral.
    Neutral,
    /// Fine.
    Success,
    /// Careful.
    Warning,
}

/// A status badge: 20 high, 17 % status fill, text in the status colour.
pub fn badge(ui: &mut Ui, pal: &Palette, text: &str, tone: Tone) -> Response {
    let (fg, bg) = match tone {
        Tone::Neutral => (pal.text_dim, pal.raised),
        Tone::Success => (pal.success, pal.soft(pal.success)),
        Tone::Warning => (pal.warning, pal.soft(pal.warning)),
    };
    let font = FontId::proportional(12.0);
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font, fg);
    let size = vec2(galley.size().x + 16.0, 20.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter().rect_filled(rect, CornerRadius::same(6), bg);
    ui.painter().galley(
        pos2(rect.left() + 8.0, rect.center().y - galley.size().y / 2.0),
        galley,
        fg,
    );
    resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, text));
    resp
}

/// Range of a slider.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Range {
    /// Lowest value.
    pub min: f32,
    /// Highest value.
    pub max: f32,
    /// Smallest change.
    pub step: f32,
}

impl Range {
    /// Snaps to the step grid and keeps the value in range.
    pub fn snap(self, v: f32) -> f32 {
        let v = v.clamp(self.min, self.max);
        if self.step > 0.0 {
            let n = ((v - self.min) / self.step).round();
            (self.min + n * self.step).clamp(self.min, self.max)
        } else {
            v
        }
    }

    fn fraction(self, v: f32) -> f32 {
        if self.max > self.min {
            ((v - self.min) / (self.max - self.min)).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }
}

/// The value after one key press on a focused slider, or `None` for other keys. Arrows move one
/// step (Shift: ten), Page Up/Down a tenth of the range, Home/End to the ends.
pub fn key_step(range: Range, v: f32, key: Key, shift: bool) -> Option<f32> {
    let step = if range.step > 0.0 {
        range.step
    } else {
        (range.max - range.min) / 100.0
    };
    let n = if shift { 10.0 } else { 1.0 };
    let page = ((range.max - range.min) / 10.0).max(step);
    let out = match key {
        Key::ArrowRight | Key::ArrowUp => v + step * n,
        Key::ArrowLeft | Key::ArrowDown => v - step * n,
        Key::PageUp => v + page,
        Key::PageDown => v - page,
        Key::Home => range.min,
        Key::End => range.max,
        _ => return None,
    };
    Some(range.snap(out))
}

/// A slider with its track in a well and its fill in the accent (or faint when the stage is off).
/// `changed()` is set when the value moved; `dragged()` / `drag_stopped()` tell a drag apart from a
/// key press or a click, so the caller can throttle.
pub fn well_slider(
    ui: &mut Ui,
    pal: &Palette,
    label: &str,
    value: &mut f32,
    range: Range,
    lit: bool,
    enabled: bool,
) -> Response {
    let width = ui.available_width().max(80.0);
    let (rect, mut resp) = ui.allocate_exact_size(
        vec2(width, 22.0),
        if enabled {
            Sense::click_and_drag()
        } else {
            Sense::hover()
        },
    );
    let before = *value;
    if enabled {
        if resp.is_pointer_button_down_on()
            && let Some(pos) = resp.interact_pointer_pos()
        {
            let f = ((pos.x - rect.left() - 8.0) / (rect.width() - 16.0)).clamp(0.0, 1.0);
            *value = range.snap(range.min + f * (range.max - range.min));
        }
        if resp.has_focus() {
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
            let keys = [
                Key::ArrowRight,
                Key::ArrowUp,
                Key::ArrowLeft,
                Key::ArrowDown,
                Key::PageUp,
                Key::PageDown,
                Key::Home,
                Key::End,
            ];
            let shift = ui.input(|i| i.modifiers.shift);
            let mods = if shift {
                Modifiers::SHIFT
            } else {
                Modifiers::NONE
            };
            for key in keys {
                if ui.input_mut(|i| i.consume_key(mods, key))
                    && let Some(v) = key_step(range, *value, key, shift)
                {
                    *value = v;
                }
            }
        }
    }
    if *value != before {
        resp.mark_changed();
    }

    let painter = ui.painter();
    let track = Rect::from_center_size(rect.center(), vec2(rect.width() - 16.0, 4.0));
    painter.rect_filled(track, CornerRadius::same(2), pal.well);
    let f = range.fraction(*value);
    let x = track.left() + f * track.width();
    let fill = if !enabled {
        pal.text_faint.gamma_multiply(0.5)
    } else if lit {
        pal.accent
    } else {
        pal.text_faint
    };
    painter.rect_filled(
        Rect::from_min_max(track.left_top(), pos2(x, track.bottom())),
        CornerRadius::same(2),
        fill,
    );
    let knob_fill = if resp.hovered() || resp.dragged() {
        pal.hover
    } else {
        pal.raised
    };
    painter.circle(
        pos2(x, rect.center().y),
        8.0,
        knob_fill,
        Stroke::new(1.0, pal.hairline),
    );
    focus_ring(ui, pal, rect, RADIUS_SM, &resp);
    resp.widget_info(|| WidgetInfo::slider(enabled, f64::from(*value), label));
    ui.ctx().accesskit_node_builder(resp.id, |node| {
        node.set_min_numeric_value(f64::from(range.min));
        node.set_max_numeric_value(f64::from(range.max));
        if range.step > 0.0 {
            node.set_numeric_value_step(f64::from(range.step));
        }
    });
    resp
}

/// Size of a switch.
pub const SWITCH: egui::Vec2 = vec2(36.0, 20.0);

/// An on/off switch, 36 by 20, in a rect the caller reserved (`rect` is [`SWITCH`] big): on is the
/// accent, off is a well with an edge.
pub fn switch_at(
    ui: &mut Ui,
    pal: &Palette,
    rect: Rect,
    id: Id,
    label: &str,
    on: &mut bool,
    enabled: bool,
) -> Response {
    let resp = ui.interact(rect, id, click_if(enabled));
    draw_switch(ui, pal, rect, resp, label, on, enabled)
}

fn click_if(enabled: bool) -> Sense {
    if enabled {
        Sense::click()
    } else {
        Sense::hover()
    }
}

fn draw_switch(
    ui: &mut Ui,
    pal: &Palette,
    rect: Rect,
    mut resp: Response,
    label: &str,
    on: &mut bool,
    enabled: bool,
) -> Response {
    if enabled && resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let painter = ui.painter();
    let r = CornerRadius::same(10);
    let alpha = if enabled { 1.0 } else { 0.45 };
    if *on {
        painter.rect_filled(rect, r, pal.accent.gamma_multiply(alpha));
        painter.circle_filled(
            pos2(rect.right() - 10.0, rect.center().y),
            7.0,
            pal.on_accent,
        );
    } else {
        painter.rect(
            rect,
            r,
            pal.well,
            Stroke::new(1.0, pal.hairline),
            StrokeKind::Inside,
        );
        painter.circle_filled(
            pos2(rect.left() + 10.0, rect.center().y),
            7.0,
            pal.text_dim.gamma_multiply(alpha),
        );
    }
    focus_ring(ui, pal, rect, 10, &resp);
    resp.widget_info(|| WidgetInfo::selected(Role::Switch, enabled, *on, label));
    resp
}

/// A segmented control in a well, as wide as its options. `changed()` is set when the selection
/// moved.
pub fn segmented(
    ui: &mut Ui,
    pal: &Palette,
    selected: &mut usize,
    options: &[&str],
    enabled: bool,
) -> Response {
    segmented_in(ui, pal, selected, options, None, enabled, None)
}

/// A segmented control `width` wide, options sharing it equally (never narrower than their text).
pub fn segmented_wide(
    ui: &mut Ui,
    pal: &Palette,
    selected: &mut usize,
    options: &[&str],
    enabled: bool,
    width: f32,
) -> Response {
    segmented_in(ui, pal, selected, options, None, enabled, Some(width))
}

/// Like [`segmented_wide`], with distinct AccessKit labels when short button text repeats across cards.
pub fn segmented_wide_named(
    ui: &mut Ui,
    pal: &Palette,
    selected: &mut usize,
    options: &[&str],
    a11y_labels: &[&str],
    enabled: bool,
    width: f32,
) -> Response {
    segmented_in(
        ui,
        pal,
        selected,
        options,
        Some(a11y_labels),
        enabled,
        Some(width),
    )
}

fn segmented_in(
    ui: &mut Ui,
    pal: &Palette,
    selected: &mut usize,
    options: &[&str],
    a11y_labels: Option<&[&str]>,
    enabled: bool,
    width: Option<f32>,
) -> Response {
    let font = FontId::proportional(13.0);
    let mut widths: Vec<f32> = options
        .iter()
        .map(|o| {
            ui.painter()
                .layout_no_wrap((*o).to_owned(), font.clone(), pal.text)
                .size()
                .x
                + 24.0
        })
        .collect();
    if let Some(w) = width
        && !options.is_empty()
    {
        let share = (w - 4.0) / options.len() as f32;
        let widest = widths.iter().copied().fold(0.0, f32::max);
        widths.fill(share.max(widest));
    }
    let total = vec2(widths.iter().sum::<f32>() + 4.0, 28.0);
    let (outer, mut resp) = ui.allocate_exact_size(total, Sense::hover());
    ui.painter()
        .rect_filled(outer, CornerRadius::same(RADIUS_SM), pal.well);
    let mut x = outer.left() + 2.0;
    for (i, (opt, w)) in options.iter().zip(&widths).enumerate() {
        let r = Rect::from_min_size(pos2(x, outer.top() + 2.0), vec2(*w, outer.height() - 4.0));
        x += w;
        let id = resp.id.with(i);
        let seg = ui.interact(
            r,
            id,
            if enabled {
                Sense::click()
            } else {
                Sense::hover()
            },
        );
        if enabled && seg.clicked() && *selected != i {
            *selected = i;
            resp.mark_changed();
        }
        if enabled && seg.has_focus() && options.len() > 1 {
            ui.memory_mut(|m| {
                m.set_focus_lock_filter(
                    seg.id,
                    EventFilter {
                        horizontal_arrows: true,
                        ..Default::default()
                    },
                );
            });
            let next = ui.input_mut(|inp| {
                if inp.consume_key(Modifiers::NONE, Key::ArrowLeft) {
                    Some((i + options.len() - 1) % options.len())
                } else if inp.consume_key(Modifiers::NONE, Key::ArrowRight) {
                    Some((i + 1) % options.len())
                } else if inp.consume_key(Modifiers::NONE, Key::Home) {
                    Some(0)
                } else if inp.consume_key(Modifiers::NONE, Key::End) {
                    Some(options.len() - 1)
                } else {
                    None
                }
            });
            if let Some(target) = next {
                if *selected != target {
                    *selected = target;
                    resp.mark_changed();
                }
                ui.ctx()
                    .memory_mut(|m| m.request_focus(resp.id.with(target)));
            }
        }
        let on = *selected == i;
        let (bg, fg) = if on {
            (pal.accent, pal.on_accent)
        } else if seg.hovered() && enabled {
            (pal.hover, pal.text)
        } else {
            (
                Color32::TRANSPARENT,
                if enabled {
                    pal.text_dim
                } else {
                    pal.text_faint
                },
            )
        };
        ui.painter()
            .rect_filled(r, CornerRadius::same(RADIUS_SM - 2), bg);
        ui.painter()
            .text(r.center(), Align2::CENTER_CENTER, *opt, font.clone(), fg);
        focus_ring(ui, pal, r, RADIUS_SM - 2, &seg);
        let a11y_label = a11y_labels.and_then(|l| l.get(i).copied()).unwrap_or(*opt);
        seg.widget_info(|| WidgetInfo::selected(Role::RadioButton, enabled, on, a11y_label));
    }
    resp
}

/// A piece of text on a card row.
#[derive(Clone, Copy, Debug)]
pub struct Text<'a> {
    /// The words.
    pub text: &'a str,
    /// Font size.
    pub size: f32,
    /// Colour.
    pub colour: Color32,
}

impl<'a> Text<'a> {
    /// Body text, 13.
    pub fn body(text: &'a str, colour: Color32) -> Self {
        Text {
            text,
            size: 13.0,
            colour,
        }
    }
}

const HINT_GAP: f32 = 8.0;

/// One line of a card row in a reserved rect: `left` at the left edge, `right` at the right edge
/// (never more than 60 % of the width) and, when `read_only`, the words "Read only" just before it.
/// The left text is cut short with an ellipsis rather than run into the rest. Each piece is its own
/// label in the accessibility tree, with the bounds of the text as drawn. Returns the left label.
pub fn text_line(
    ui: &mut Ui,
    pal: &Palette,
    rect: Rect,
    id: Id,
    left: Option<Text<'_>>,
    right: Option<Text<'_>>,
    read_only: bool,
) -> Option<Response> {
    let mut end = rect.right();
    if let Some(r) = right {
        let g = galley(ui, r, rect.width() * 0.6);
        let at = pos2(end - g.size().x, rect.center().y - g.size().y / 2.0);
        let resp = ui.interact(
            Rect::from_min_size(at, g.size()),
            id.with("right"),
            Sense::hover(),
        );
        ui.painter().galley(at, g.clone(), r.colour);
        resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, g.text()));
        end = at.x - HINT_GAP;
    }
    if read_only {
        let hint = Text {
            text: "Read only",
            size: 11.0,
            colour: pal.warning,
        };
        let g = galley(ui, hint, (end - rect.left()) * 0.5);
        let at = pos2(end - g.size().x, rect.center().y - g.size().y / 2.0);
        let resp = ui.interact(
            Rect::from_min_size(at, g.size()),
            id.with("hint"),
            Sense::hover(),
        );
        ui.painter().galley(at, g.clone(), hint.colour);
        resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, "Read only"));
        resp.on_hover_text(
            "Not tested on this microphone yet, so Voice shows it but leaves it alone.",
        );
        end = at.x - HINT_GAP;
    }
    let l = left?;
    let g = galley(ui, l, (end - rect.left()).max(0.0));
    let at = pos2(rect.left(), rect.center().y - g.size().y / 2.0);
    let resp = ui.interact(
        Rect::from_min_size(at, g.size()),
        id.with("left"),
        Sense::hover(),
    );
    ui.painter().galley(at, g, l.colour);
    resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, l.text));
    Some(resp)
}

/// Text laid out on one line, cut short with an ellipsis past `max_width`.
fn galley(ui: &Ui, t: Text<'_>, max_width: f32) -> std::sync::Arc<egui::Galley> {
    let font = FontId::proportional(t.size);
    let mut job = LayoutJob::simple_singleline(t.text.to_owned(), font, t.colour);
    job.wrap = egui::text::TextWrapping::truncate_at_width(max_width);
    ui.painter().layout_job(job)
}

/// The level caption on the input card: "Level" and "Not measured yet", quiet and on one line.
/// There is no audio yet, so nothing moves and nothing asks for a repaint (zero idle cost). The
/// whole line is the meter in the accessibility tree.
pub fn level_caption(ui: &mut Ui, pal: &Palette, rect: Rect, id: Id) {
    let meter = ui.interact(rect, id, Sense::hover());
    meter.widget_info(|| {
        let mut info = WidgetInfo::labeled(Role::Meter, true, "Input level (not measured yet)");
        info.current_text_value = Some("Not measured yet".to_owned());
        info
    });
    meter.on_hover_text(
        "The level meter arrives with audio support. Measuring needs an audio stream, so it will \
         only run while this window is open.",
    );
    text_line(
        ui,
        pal,
        rect,
        id,
        Some(Text::body("Level", pal.text_dim)),
        Some(Text {
            text: "Not measured yet",
            size: 12.0,
            colour: pal.text_faint,
        }),
        false,
    );
}

/// The "More" / "Less" line at the foot of a card with rows behind it: a ghost button with a
/// drawn chevron (no font symbols). `name` is what a screen reader says.
pub fn more_line(
    ui: &mut Ui,
    pal: &Palette,
    rect: Rect,
    id: Id,
    open: bool,
    name: &str,
) -> Response {
    let text = if open { "Less" } else { "More" };
    let g = galley(ui, Text::body(text, pal.text_dim), rect.width());
    let w = g.size().x + 8.0 + 10.0 + 16.0;
    let button = Rect::from_min_size(rect.left_top(), vec2(w.min(rect.width()), rect.height()));
    let resp = ui.interact(button, id, Sense::click());
    if resp.hovered() {
        ui.painter()
            .rect_filled(button, CornerRadius::same(RADIUS_SM - 2), pal.hover);
    }
    let colour = if resp.hovered() {
        pal.text
    } else {
        pal.text_dim
    };
    let at = pos2(button.left() + 8.0, button.center().y - g.size().y / 2.0);
    let chev_x = at.x + g.size().x + 9.0;
    ui.painter().galley(at, g, colour);
    let c = pos2(chev_x, button.center().y);
    let (dy, s) = (if open { -2.0 } else { 2.0 }, 4.0);
    ui.painter().line(
        vec![
            pos2(c.x - s, c.y - dy),
            pos2(c.x, c.y + dy),
            pos2(c.x + s, c.y - dy),
        ],
        Stroke::new(1.5, colour),
    );
    focus_ring(ui, pal, button, RADIUS_SM - 2, &resp);
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, name));
    resp
}

/// Gives a group `Ui` (made with an accessibility role) the bounds of `rect`, so a screen reader
/// (and the UI tests) know where the card is. egui only sets bounds on focusable nodes itself.
pub fn group_bounds(ui: &Ui, rect: Rect) {
    ui.ctx().accesskit_node_builder(ui.unique_id(), |node| {
        node.set_bounds(egui::accesskit::Rect {
            x0: rect.min.x.into(),
            y0: rect.min.y.into(),
            x1: rect.max.x.into(),
            y1: rect.max.y.into(),
        });
    });
}

/// Paints a card's face (opaque, hairline edge, radius 10) into `rect`.
pub fn card_face(ui: &Ui, pal: &Palette, rect: Rect) {
    ui.painter().rect(
        rect,
        CornerRadius::same(RADIUS_CARD),
        pal.card,
        Stroke::new(1.0, pal.hairline),
        StrokeKind::Inside,
    );
}

/// Shows `area` with thin non-floating Norse scrollbar styling (`nv_look::ScrollbarStyle`),
/// visible only when content overflows, while restoring normal widget visuals inside `add_contents`.
pub fn norse_scroll<R>(
    ui: &mut Ui,
    pal: &Palette,
    area: egui::ScrollArea,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> egui::scroll_area::ScrollAreaOutput<R> {
    norse_scroll_with(
        ui,
        pal,
        area.scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded),
        add_contents,
    )
}

/// Like [`norse_scroll`], keeping the caller's `ScrollBarVisibility` (e.g. `AlwaysHidden` when a
/// nested scroll area's scrollbar edge is clipped offscreen by an outer horizontal scroll).
pub fn norse_scroll_with<R>(
    ui: &mut Ui,
    pal: &Palette,
    area: egui::ScrollArea,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> egui::scroll_area::ScrollAreaOutput<R> {
    let prev_style = ui.style().as_ref().clone();
    look::apply_scrollbar_style(ui.style_mut(), pal);
    let out = area.show(ui, |inner| {
        *inner.style_mut() = prev_style.clone();
        inner.spacing_mut().scroll = look::norse_scroll_style();
        add_contents(inner)
    });
    *ui.style_mut() = prev_style;
    out
}

/// A problem in plain English: what happened, why, and what to do next.
#[derive(Clone, Debug, PartialEq)]
pub struct Problem {
    /// What happened.
    pub what: String,
    /// Why.
    pub why: String,
    /// What next.
    pub next: String,
}

/// A notice card with a warning edge. Returns true when "Dismiss" was pressed.
pub fn notice(ui: &mut Ui, pal: &Palette, p: &Problem, dismissable: bool) -> bool {
    let mut dismissed = false;
    let r = Frame::NONE
        .fill(pal.card)
        .stroke(Stroke::new(1.0, pal.hairline))
        .corner_radius(CornerRadius::same(RADIUS_CARD))
        .inner_margin(Margin {
            left: 20,
            right: 16,
            top: 12,
            bottom: 12,
        })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(RichText::new(&p.what).strong().color(pal.text));
                    if !p.why.is_empty() {
                        ui.label(RichText::new(&p.why).color(pal.text_dim));
                    }
                    if !p.next.is_empty() {
                        ui.label(RichText::new(&p.next).color(pal.text));
                    }
                });
                if dismissable {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                        dismissed = look::action_button(ui, pal, "Dismiss").clicked();
                    });
                }
            });
        });
    let edge = Rect::from_min_max(
        r.response.rect.left_top() + vec2(0.0, 10.0),
        pos2(
            r.response.rect.left() + 4.0,
            r.response.rect.bottom() - 10.0,
        ),
    );
    ui.painter()
        .rect_filled(edge, CornerRadius::same(2), pal.warning);
    dismissed
}

#[cfg(test)]
mod tests {
    use super::*;

    const GAIN: Range = Range {
        min: 22.0,
        max: 63.0,
        step: 0.5,
    };

    #[test]
    fn keys_move_in_steps_and_stay_in_range() {
        assert_eq!(key_step(GAIN, 40.0, Key::ArrowRight, false), Some(40.5));
        assert_eq!(key_step(GAIN, 40.0, Key::ArrowDown, true), Some(35.0));
        assert_eq!(key_step(GAIN, 62.8, Key::ArrowUp, true), Some(63.0));
        assert_eq!(key_step(GAIN, 40.0, Key::Home, false), Some(22.0));
        assert_eq!(key_step(GAIN, 40.0, Key::End, false), Some(63.0));
        assert_eq!(key_step(GAIN, 40.0, Key::PageUp, false), Some(44.0));
        assert_eq!(key_step(GAIN, 40.0, Key::A, false), None);
    }

    #[test]
    fn snapping_follows_the_step_grid() {
        assert_eq!(GAIN.snap(40.26), 40.5);
        assert_eq!(GAIN.snap(10.0), 22.0);
        let ratio = Range {
            min: 1.5,
            max: 4.5,
            step: 0.1,
        };
        assert!((ratio.snap(2.04) - 2.0).abs() < 1e-5);
    }
}
