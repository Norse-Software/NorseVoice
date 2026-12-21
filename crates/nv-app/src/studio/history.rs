//! The edit history of the shown take (research 05, 6.4; phase S9; D17.17, D17.29): a drawer
//! over the right of the tracks like Clean up, at most `kit::DRAWER` wide, under the toolbar (`kit::drawer_rect`), opened with "History" in
//! the timeline bar or Ctrl+H, closed with its ✕ ("Close history") or Esc.
//!
//! The steps are listed newest first, each with its name, who made it and when: "You", "Assistant"
//! (marked as the mixer marks the assistant's changes) or a Clean up tool ("Tighten pauses"). The
//! service tells only "you" or "assistant", so a step of the person whose name is a Clean up
//! tool's is shown as that tool. The undo position is the step marked "Now"; the steps after it
//! are undone and shown faint. Click a step (or focus it and press Enter) to go back or forward
//! to it: one undo or redo at a time (`edit.rs`). "Revert" on an applied assistant step undoes
//! every assistant step from there on as one new step (`StudioEditRevertAgentSince`), and the
//! person's own steps stay.

use super::edit::{self, EditCmd};
use super::kit::{self, Head};
use super::state::{StudioAction, StudioView};
use crate::look::{self, Palette, RADIUS_SM};
use crate::look_pro::{self, Weight, size, space};
use crate::widgets;
use eframe::egui::{
    Align, Color32, CornerRadius, Id, Rect, Response, Role, ScrollArea, Sense, Ui, UiBuilder,
    WidgetInfo, pos2, vec2,
};
use nv_ipc::{StudioCaller, StudioEditStep};
use nv_look::ButtonRole;

/// One step's row.
const ROW: f32 = 44.0;

/// The Clean up tools whose steps carry their name (`nv-clean`'s undo labels).
pub const TOOLS: [&str; 7] = [
    "Tighten pauses",
    "Fill room tone",
    "Capture room tone",
    "Reduce breaths",
    "Fix pops",
    "Match voice",
    "Remove silences",
];

/// Who made a step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Author {
    /// The person.
    You,
    /// The assistant over MCP.
    Assistant,
    /// A Clean up tool the person ran.
    Tool(&'static str),
}

impl Author {
    /// As the drawer says it.
    pub fn text(self) -> &'static str {
        match self {
            Author::You => "You",
            Author::Assistant => "Assistant",
            Author::Tool(t) => t,
        }
    }
}

fn tool_from_id(id: &str) -> Option<Author> {
    Some(match id {
        "tighten-pauses" => Author::Tool("Tighten pauses"),
        "reduce-breaths" => Author::Tool("Reduce breaths"),
        "fix-pops" => Author::Tool("Fix pops"),
        "fill-room-tone" => Author::Tool("Capture room tone"),
        "remove-room-tone" => Author::Tool("Remove room tone"),
        "match-voice" => Author::Tool("Match voice"),
        "remove-silences" => Author::Tool("Remove silences"),
        _ => return None,
    })
}

/// Who made `step`.
pub fn author(step: &StudioEditStep) -> Author {
    match step.by {
        StudioCaller::Agent => Author::Assistant,
        StudioCaller::User => step
            .tool
            .as_deref()
            .and_then(tool_from_id)
            .or_else(|| {
                TOOLS
                    .iter()
                    .find(|t| step.label.starts_with(**t))
                    .map(|t| Author::Tool(t))
            })
            .unwrap_or(Author::You),
    }
}

/// `HH:MM` of a step's `YYYY-MM-DDTHH:MM:SS`.
pub fn time_of(step: &StudioEditStep) -> &str {
    step.time
        .split_once('T')
        .map_or(step.time.as_str(), |(_, t)| t.get(..5).unwrap_or(t))
}

/// Draws the drawer over the right of `region` (the tracks region).
pub fn drawer(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    region: Rect,
    actions: &mut Vec<StudioAction>,
) {
    let rect = kit::drawer_rect(region, 1);
    view.edit.drawer = Some(rect);
    // Clicks on the drawer stay on it (the lanes lie under it).
    ui.interact(
        rect,
        Id::unique("studio-history-under"),
        Sense::CLICK | Sense::DRAG,
    );
    let mut r = kit::region(ui, pal, rect, "Edit history", Head::Title);
    if let Some(h) = r.head.as_mut()
        && kit::close_button(h, pal, "Close history").clicked()
    {
        actions.push(StudioAction::EditCmd(EditCmd::History(false)));
    }
    let body = &mut r.body;
    let shown = view.shown_take().map(str::to_owned);
    let Some(h) = view
        .history
        .clone()
        .filter(|h| Some(h.take.as_str()) == shown.as_deref())
    else {
        kit::placeholder(body, pal, "Reading the history\u{2026}");
        return;
    };
    let off = edit::blocked(view);
    let line = match off {
        Some(why) => why,
        None if h.steps.is_empty() => "No edits yet. Cuts, splits and Clean up show here.",
        None => "Click a step to go back to it.",
    };
    let colour = if off.is_some() {
        pal.warning
    } else {
        pal.text_dim
    };
    body.label(
        eframe::egui::RichText::new(line)
            .font(look_pro::font(body.ctx(), Weight::Regular, size::SMALL))
            .color(colour),
    );
    body.add_space(space::XS);
    let enabled = off.is_none();
    ScrollArea::vertical()
        .id_salt("studio-edit-history")
        .auto_shrink(false)
        .show(body, |ui| {
            let w = (ui.available_width() - space::MD).max(160.0);
            ui.set_width(w);
            ui.spacing_mut().item_spacing = vec2(0.0, 2.0);
            ui.scope_builder(
                UiBuilder::new()
                    .accessibility_role(Role::List)
                    .accessibility_label("Edit steps"),
                |ui| {
                    for (i, s) in h.steps.iter().enumerate().rev() {
                        let n = i + 1;
                        let (row, revert) = step_row(ui, pal, s, n, h.cursor, enabled);
                        if revert.is_some_and(|r| r.clicked()) {
                            actions.push(StudioAction::EditCmd(EditCmd::RevertSince(s.id)));
                        } else if row.clicked() {
                            actions.push(StudioAction::EditCmd(EditCmd::GoTo(n)));
                        }
                    }
                    if base_row(ui, pal, h.cursor == 0, enabled).clicked() {
                        actions.push(StudioAction::EditCmd(EditCmd::GoTo(0)));
                    }
                },
            );
        });
}

/// One step: its name and time on top, who made it (and "Undone") under it, and Revert on an
/// applied assistant step.
fn step_row(
    ui: &mut Ui,
    pal: &Palette,
    s: &StudioEditStep,
    n: usize,
    cursor: usize,
    enabled: bool,
) -> (Response, Option<Response>) {
    let w = ui.available_width();
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(vec2(w, ROW), sense);
    let now = n == cursor;
    let undone = n > cursor;
    let who = author(s);
    let time = time_of(s);
    let revertable = enabled && !undone && !s.reverted && who == Author::Assistant;
    if ui.is_rect_visible(rect) {
        paint_row(ui, pal, rect, now, resp.hovered() && enabled);
        let small = look_pro::font(ui.ctx(), Weight::Regular, size::SMALL);
        let caption = look_pro::font(ui.ctx(), Weight::Regular, size::CAPTION);
        let inner = rect.shrink2(vec2(space::SM + 2.0, space::XS));
        let top = Rect::from_min_max(inner.min, pos2(inner.right(), inner.center().y));
        let bottom = Rect::from_min_max(pos2(inner.left(), inner.center().y), inner.max);
        // Time on the right of the top line.
        let tw = look_pro::paint_tabular(
            ui.painter(),
            pos2(top.right(), top.center().y),
            Align::Max,
            time,
            &caption,
            pal.text_faint,
        )
        .width();
        let name = Rect::from_min_max(top.min, pos2(top.right() - tw - space::SM, top.max.y));
        let label_font = look_pro::font(ui.ctx(), Weight::Medium, size::LABEL);
        edit::text_at(ui, name, &s.label, label_font, edit::quiet(pal, !undone));
        // Who, then "Undone" or "Now".
        let mut x = bottom.left();
        if who == Author::Assistant {
            let r = Rect::from_min_size(
                pos2(x, bottom.center().y - 8.0),
                vec2(chip_w(ui, "Assistant"), 16.0),
            );
            paint_chip(ui, pal, r, undone);
            x = r.right() + space::SM;
        } else {
            let g = ui
                .painter()
                .layout_no_wrap(who.text().to_owned(), small.clone(), pal.text_dim);
            let gw = g.size().x;
            ui.painter().galley(
                pos2(x, bottom.center().y - g.size().y / 2.0),
                g,
                if undone { pal.text_faint } else { pal.text_dim },
            );
            x += gw + space::SM;
        }
        let state = if undone {
            "Undone"
        } else if s.reverted {
            "Reverted"
        } else if now {
            "Now"
        } else {
            ""
        };
        if !state.is_empty() {
            let colour = if now { pal.accent } else { pal.text_faint };
            ui.painter().text(
                pos2(x, bottom.center().y),
                eframe::egui::Align2::LEFT_CENTER,
                state,
                small,
                colour,
            );
        }
    }
    widgets::focus_ring(ui, pal, rect, RADIUS_SM, &resp);
    let mut name = format!("Step {n}: {}, {}, {time}", s.label, who.text());
    if undone {
        name.push_str(", undone");
    } else if s.reverted {
        name.push_str(", reverted");
    } else if now {
        name.push_str(", now");
    }
    resp.widget_info(|| WidgetInfo::selected(Role::ListItem, enabled, now, &name));
    // Revert, on top of the row's right end.
    let revert = revertable.then(|| {
        let text = "Revert";
        let cw = chip_w(ui, text) + space::SM;
        let r = Rect::from_min_size(
            pos2(
                rect.right() - space::SM - cw,
                rect.bottom() - space::XS - 20.0,
            ),
            vec2(cw, 18.0),
        );
        let id = Id::unique(("studio-history-revert", s.id));
        let resp = ui.interact(r, id, Sense::click());
        if ui.is_rect_visible(r) {
            let bs = pal.button_style(ButtonRole::Tool);
            if resp.hovered() {
                ui.painter().rect_filled(
                    r,
                    CornerRadius::same(RADIUS_SM - 4),
                    look::color(bs.hover_fill),
                );
            }
            let text_colour = if resp.hovered() {
                look::color(bs.text_hover)
            } else {
                look::color(bs.text)
            };
            ui.painter().text(
                r.center(),
                eframe::egui::Align2::CENTER_CENTER,
                text,
                look_pro::font(ui.ctx(), Weight::Medium, size::CAPTION),
                text_colour,
            );
        }
        widgets::focus_ring(ui, pal, r, RADIUS_SM - 4, &resp);
        let label = format!("Revert assistant since step {n}");
        resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, &label));
        resp.on_hover_text(
            "Undo every assistant edit from this step on, as one new step. Your own edits stay.",
        )
    });
    (resp, revert)
}

/// The row under the oldest step: the take as recorded.
fn base_row(ui: &mut Ui, pal: &Palette, now: bool, enabled: bool) -> Response {
    let w = ui.available_width();
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(vec2(w, ROW - 12.0), sense);
    if ui.is_rect_visible(rect) {
        paint_row(ui, pal, rect, now, resp.hovered() && enabled);
        let inner = rect.shrink2(vec2(space::SM + 2.0, 0.0));
        let font = look_pro::font(ui.ctx(), Weight::Regular, size::SMALL);
        let text = if now {
            "Before any edits (now)"
        } else {
            "Before any edits"
        };
        edit::text_at(ui, inner, text, font, pal.text_dim);
    }
    widgets::focus_ring(ui, pal, rect, RADIUS_SM, &resp);
    resp.widget_info(|| WidgetInfo::selected(Role::ListItem, enabled, now, "Before any edits"));
    resp
}

fn paint_row(ui: &Ui, pal: &Palette, rect: Rect, now: bool, hovered: bool) {
    let p = ui.painter();
    if now {
        p.rect_filled(rect, CornerRadius::same(RADIUS_SM), pal.raised);
        let mark = Rect::from_min_size(
            pos2(rect.left() + 1.0, rect.top() + 6.0),
            vec2(2.0, rect.height() - 12.0),
        );
        p.rect_filled(mark, CornerRadius::same(1), pal.accent);
    } else if hovered {
        p.rect_filled(rect, CornerRadius::same(RADIUS_SM), pal.hover);
    }
}

/// The width of a small chip with `text`.
fn chip_w(ui: &Ui, text: &str) -> f32 {
    let font = look_pro::font(ui.ctx(), Weight::Medium, size::CAPTION);
    ui.painter()
        .layout_no_wrap(text.to_owned(), font, Color32::WHITE)
        .size()
        .x
        + 2.0 * space::XS
        + 2.0
}

/// The "Assistant" mark, painted (it is part of the row's name for a screen reader).
fn paint_chip(ui: &Ui, pal: &Palette, r: Rect, faint: bool) {
    let colour = if faint { pal.text_faint } else { pal.accent };
    ui.painter()
        .rect_filled(r, CornerRadius::same(RADIUS_SM - 4), pal.soft(colour));
    ui.painter().text(
        r.center(),
        eframe::egui::Align2::CENTER_CENTER,
        "Assistant",
        look_pro::font(ui.ctx(), Weight::Medium, size::CAPTION),
        colour,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(by: StudioCaller, label: &str) -> StudioEditStep {
        StudioEditStep {
            id: 1,
            by,
            label: label.into(),
            tool: None,
            time: "2026-12-13T11:24:05".into(),
            change_count: 1,
            reverted: false,
        }
    }

    #[test]
    fn authors_are_you_the_assistant_or_the_tool() {
        assert_eq!(author(&step(StudioCaller::User, "Cut 1:00.0")), Author::You);
        assert_eq!(
            author(&step(StudioCaller::Agent, "Tighten pauses")),
            Author::Assistant
        );
        assert_eq!(
            author(&step(StudioCaller::User, "Tighten pauses")),
            Author::Tool("Tighten pauses")
        );
        let mut with_tool = step(StudioCaller::User, "Custom label");
        with_tool.tool = Some("reduce-breaths".into());
        assert_eq!(author(&with_tool), Author::Tool("Reduce breaths"));
        assert_eq!(Author::Tool("Fix pops").text(), "Fix pops");
        assert_eq!(time_of(&step(StudioCaller::User, "x")), "11:24");
    }
}
