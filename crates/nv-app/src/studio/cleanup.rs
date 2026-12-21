//! Clean up: the drawer over the right of the tracks with Tighten pauses, Clean gaps between
//! lines (D17.47), Room tone, Reduce breaths, Fix pops, Match voice, Mouth clicks and Loudness
//! check (research 05, 5.6; phases S16 and S19). Every tool shows first, lets you go through what it found, and applies it all as one
//! undo step; the recording files are never changed. Mouth clicks only become markers (D17.29).
//! A quiet slot at the bottom is kept for Enhance (wave C4).
//!
//! One tool is open at a time. Its Find runs as a background preview ([`CleanupAction::Find`]);
//! what it found is listed here and handed to the tracks as outlines ([`CleanupUi::marks`], with
//! the frame to bring into view in [`CleanupUi::focus`]). Apply waits while a take is open (the
//! service edits stopped takes only); Find still works while paused. Play previews around the
//! picked finding through `StudioPlay` / `StudioPlayStop`.
//!
//! The state and the requests are in [`model`]; the drawer is at most 360 wide and scrolls.

mod enhance;
mod model;
#[cfg(test)]
mod tests;

pub use model::{CleanupAction, CleanupUi, Found, Target, Tool, requests};

use super::kit;
use super::state::{StudioAction, StudioView};
use crate::look::{self, Palette, RADIUS_SM};
use crate::look_pro::{self, NumSpec, Unit, Weight, size, space};
use crate::widgets;
use eframe::egui::{
    self, Align, Button, Color32, CornerRadius, Label, Rect, RichText, Role, ScrollArea, Sense,
    Stroke, Ui, UiBuilder, WidgetInfo, pos2, vec2,
};
use model::{
    BREATH_DB, LONGER_MS, MATCH_SHOWN, TO_MS, apply_blocked, capture_blocked, find_blocked,
    match_values, play_blocked, reference, room_tone_fills, strip,
};
pub use model::{GAP_MS, NO_LINES, has_lines};
use nv_ipc::StudioTransportState;

/// A tool's heading row.
const TOOL_ROW: f32 = 32.0;
/// A finding's row in a list.
const ROW: f32 = 24.0;
/// The most rows a list shows before it scrolls.
const LIST_ROWS: f32 = 6.0;
/// The labels in front of a tool's settings.
const LABEL_W: f32 = 96.0;
/// A number field.
const FIELD_W: f32 = 96.0;

/// Draws Clean up into the drawer's body.
pub fn show(ui: &mut Ui, view: &mut StudioView, pal: &Palette, actions: &mut Vec<StudioAction>) {
    view.cleanup.settle();
    if view.take.is_none() {
        kit::empty_state(
            ui,
            pal,
            "Nothing to clean up yet.",
            "Record or open a take first.",
        );
        view.cleanup.marks.clear();
        return;
    }
    ScrollArea::vertical()
        .id_salt("studio-cleanup")
        .auto_shrink(false)
        .show(ui, |ui| {
            // Room for the scroll bar, so nothing sits under it.
            let w = (ui.available_width() - space::MD).max(200.0);
            ui.set_width(w);
            ui.spacing_mut().item_spacing = vec2(space::SM, space::XS);
            state_line(ui, view, pal);
            for tool in Tool::ALL {
                let open = view.cleanup.open == Some(tool);
                let r = tool_row(ui, view, pal, tool, open);
                if r.clicked() {
                    view.cleanup.open = if open { None } else { Some(tool) };
                    if !open {
                        // The tool opens under its heading: bring that to the top.
                        r.scroll_to_me(Some(Align::Min));
                    }
                }
                if open {
                    ui.add_space(space::XS);
                    tool_body(ui, view, pal, tool, actions);
                    ui.add_space(space::MD);
                }
            }
            enhance_slot(ui, view, pal, actions);
        });
    let shown = view.shown_take().map(str::to_owned);
    view.cleanup.refresh_marks(shown.as_deref());
}

/// What works now, when a take is open: nothing while recording, Find only while paused.
fn state_line(ui: &mut Ui, view: &StudioView, pal: &Palette) {
    let text = match view.status.state {
        StudioTransportState::Recording | StudioTransportState::CountIn => {
            "Clean up works after recording. Pause or stop first."
        }
        StudioTransportState::Paused => "Paused: Find works, Apply waits until you stop.",
        _ => return,
    };
    note(ui, text, pal.warning);
    ui.add_space(space::XS);
}

/// A tool's heading: icon, name and what it found, a button that opens or closes the tool.
fn tool_row(
    ui: &mut Ui,
    view: &StudioView,
    pal: &Palette,
    tool: Tool,
    open: bool,
) -> egui::Response {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(vec2(w, TOOL_ROW), Sense::click());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let fill = if open {
            pal.raised
        } else if resp.hovered() {
            pal.hover
        } else {
            Color32::TRANSPARENT
        };
        p.rect_filled(rect, CornerRadius::same(RADIUS_SM), fill);
        let mut x = rect.left() + space::SM;
        let colour = if open { pal.accent } else { pal.text_dim };
        let icon = Rect::from_min_size(
            pos2(x, rect.center().y - kit::ICON / 2.0),
            vec2(kit::ICON, kit::ICON),
        );
        tool.icon()
            .image_as(kit::ICON, colour, open)
            .paint_at(ui, icon);
        x += kit::ICON + space::SM;
        let name = look_pro::font(ui.ctx(), Weight::Medium, size::LABEL);
        let g = p.layout_no_wrap(tool.name().to_owned(), name, pal.text);
        let name_w = g.size().x;
        p.galley(pos2(x, rect.center().y - g.size().y / 2.0), g, pal.text);
        let (summary, colour) = summary(view, pal, tool);
        if !summary.is_empty() {
            let room = rect.right() - space::SM - (x + name_w + space::MD);
            let font = look_pro::font(ui.ctx(), Weight::Regular, size::SMALL);
            let mut job = egui::text::LayoutJob::simple_singleline(summary, font, colour);
            job.wrap = egui::text::TextWrapping::truncate_at_width(room.max(0.0));
            let g = ui.painter().layout_job(job);
            let at = pos2(
                rect.right() - space::SM - g.size().x,
                rect.center().y - g.size().y / 2.0,
            );
            ui.painter().galley(at, g, colour);
        }
    }
    widgets::focus_ring(ui, pal, rect, RADIUS_SM, &resp);
    resp.widget_info(|| WidgetInfo::selected(Role::Button, true, open, tool.name()));
    resp
}

/// The few words beside a tool's name: running, what it found, or the check's verdict.
fn summary(view: &StudioView, pal: &Palette, tool: Tool) -> (String, Color32) {
    let c = &view.cleanup;
    if let Some(j) = c.job.as_ref().filter(|j| j.tool == tool) {
        let label = if j.capturing {
            "Capturing\u{2026}"
        } else {
            "Running\u{2026}"
        };
        return (label.into(), pal.text_dim);
    }
    let Some(f) = c.found_on(tool, view.shown_take()) else {
        return (String::new(), pal.text_dim);
    };
    match tool {
        Tool::Loudness => match &f.check {
            Some(ch) if ch.passed => ("Meets target".into(), pal.success),
            Some(_) => ("Misses target".into(), pal.danger),
            None => (String::new(), pal.text_dim),
        },
        Tool::MatchVoice => ("Suggestion ready".into(), pal.text_dim),
        Tool::Gaps => {
            let n = f.findings.len()
                - f.findings
                    .iter()
                    .filter(|x| model::is_left_id(&x.id))
                    .count();
            (format!("{n} {}", tool.noun(n)), pal.text_dim)
        }
        _ => (format!("{} found", f.findings.len()), pal.text_dim),
    }
}

/// The open tool: its settings, Find (or the running job), what it found, and Apply.
fn tool_body(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    tool: Tool,
    actions: &mut Vec<StudioAction>,
) {
    ui.scope_builder(
        UiBuilder::new()
            .accessibility_role(Role::Group)
            .accessibility_label(tool.name()),
        |ui| {
            ui.spacing_mut().item_spacing = vec2(space::SM, space::SM);
            settings(ui, view, pal, tool, actions);
            find_row(ui, view, pal, tool, actions);
            results(ui, view, pal, tool, actions);
            apply_row(ui, view, pal, tool, actions);
        },
    );
}

// ---- settings -------------------------------------------------------------------------------

fn settings(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    tool: Tool,
    actions: &mut Vec<StudioAction>,
) {
    match tool {
        Tool::Tighten => {
            let c = &mut view.cleanup;
            row(ui, pal, "Longer than", |ui| {
                let spec = NumSpec::new(Unit::Ms, LONGER_MS.0, LONGER_MS.1).with_default(700.0);
                let mut spec = spec;
                spec.step = 50.0;
                look_pro::num_field(
                    ui,
                    pal,
                    "cleanup-longer",
                    "Pauses longer than",
                    &mut c.longer_ms,
                    &spec,
                    FIELD_W,
                );
            });
            row(ui, pal, "Shorten to", |ui| {
                let mut spec = NumSpec::new(Unit::Ms, TO_MS.0, TO_MS.1).with_default(400.0);
                spec.step = 50.0;
                look_pro::num_field(
                    ui,
                    pal,
                    "cleanup-to",
                    "Shorten pauses to",
                    &mut c.to_ms,
                    &spec,
                    FIELD_W,
                );
            });
            ui.checkbox(&mut c.keep_breaths, "Keep breaths at the edges");
        }
        Tool::Gaps => {
            row(ui, pal, "Pause", |ui| {
                let mut spec = NumSpec::new(Unit::Ms, GAP_MS.0, GAP_MS.1).with_default(500.0);
                spec.step = 50.0;
                look_pro::num_field(
                    ui,
                    pal,
                    "cleanup-gap",
                    "Pause between lines",
                    &mut view.cleanup.gap_ms,
                    &spec,
                    FIELD_W,
                );
            });
            let text = if has_lines(view) {
                "Between teleprompter lines, the breath and the click of Next line become a \
                 pause of room tone, from the last word to the next. Half of it is left before \
                 the first line and after the last. Speech is never cut; unsure line changes are \
                 left as they are."
            } else {
                NO_LINES
            };
            note(ui, text, pal.text_dim);
        }
        Tool::RoomTone => {
            let rt = view.take.as_ref().and_then(|t| t.room_tone.as_ref());
            let fills = rt.map_or_else(|| room_tone_fills(view), |r| r.filled_spans);
            let line = match fills {
                0 => "Cuts and silences are digital silence now.".to_owned(),
                1 => "1 stretch is filled with room tone.".to_owned(),
                n => format!("{n} stretches are filled with room tone."),
            };
            note(ui, &line, pal.text_dim);
            let status = match rt.filter(|r| r.captured) {
                Some(r) => {
                    let time = r
                        .from_frame
                        .map(|f| look_pro::format_time(frames_secs(view, f), 1));
                    let level = r
                        .level_db
                        .map(|db| look_pro::format_value(f64::from(db), Unit::Db));
                    match (time, level) {
                        (Some(t), Some(l)) => format!("Captured room tone: {t} ({l})."),
                        (None, Some(l)) => format!("Captured room tone ({l})."),
                        (Some(t), None) => format!("Captured room tone at {t}."),
                        (None, None) => "Room tone captured.".to_owned(),
                    }
                }
                None => "No room tone captured yet.".to_owned(),
            };
            note(ui, &status, pal.text_dim);
            let from = match view.cleanup.capture_from {
                Some(f) => format!(
                    "Captures 10 s from {} (your selection).",
                    look_pro::format_time(frames_secs(view, f), 1)
                ),
                None => "Uses room tone you recorded first, or the quietest part of the take."
                    .to_owned(),
            };
            note(ui, &from, pal.text_dim);
            let blocked = capture_blocked(view);
            let r = look::action_button_enabled(
                ui,
                pal,
                "Capture room tone",
                "Capture room tone",
                blocked.is_none(),
            );
            let r = match &blocked {
                Some(why) => r.on_disabled_hover_text(why),
                None => r,
            };
            if r.clicked() {
                actions.push(StudioAction::Cleanup(CleanupAction::CaptureRoomTone));
            }
        }
        Tool::Breaths => {
            row(ui, pal, "Lower by", |ui| {
                let spec = NumSpec::new(Unit::Db, BREATH_DB.0, BREATH_DB.1).with_default(10.0);
                look_pro::num_field(
                    ui,
                    pal,
                    "cleanup-breath-db",
                    "Lower breaths by",
                    &mut view.cleanup.breath_db,
                    &spec,
                    FIELD_W,
                );
            });
            note(
                ui,
                "Breaths are made quieter, never removed. Without them a voice sounds unnatural.",
                pal.text_dim,
            );
        }
        Tool::Pops => note(
            ui,
            "Finds pops in the take. Fix makes each one 10 dB quieter with soft edges; the \
             recording is not changed. Pop guard in the strip catches them while you record.",
            pal.text_dim,
        ),
        Tool::MatchVoice => match_settings(ui, view, pal),
        Tool::Clicks => note(
            ui,
            "Mouth clicks are only marked, never cut. Listen to each one and fix it by hand.",
            pal.text_dim,
        ),
        Tool::Loudness => {
            let c = &mut view.cleanup;
            row(ui, pal, "Target", |ui| {
                egui::ComboBox::from_id_salt("studio-cleanup-target")
                    .selected_text(c.target.name())
                    .width(ui.available_width())
                    .show_ui(ui, |ui| {
                        for t in Target::ALL {
                            let text = format!("{} ({})", t.name(), t.rule());
                            if ui.add(Button::selectable(c.target == t, text)).clicked() {
                                c.target = t;
                            }
                        }
                    })
                    .response
                    .accessible_name("Loudness target")
            });
            note(ui, c.target.rule(), pal.text_dim);
        }
    }
}

fn match_settings(ui: &mut Ui, view: &mut StudioView, pal: &Palette) {
    let shown = view.shown_take().map(str::to_owned);
    let others: Vec<(String, String)> = view
        .takes
        .iter()
        .filter(|t| Some(t.id.as_str()) != shown.as_deref())
        .map(|t| (t.id.clone(), t.name.clone()))
        .collect();
    let picked = reference(view).map(str::to_owned);
    let picked_name = picked
        .as_deref()
        .and_then(|id| others.iter().find(|(i, _)| i == id))
        .map_or("Pick a take", |(_, n)| n.as_str())
        .to_owned();
    row(ui, pal, "Sound like", |ui| {
        egui::ComboBox::from_id_salt("studio-cleanup-reference")
            .selected_text(picked_name)
            .width(ui.available_width())
            .show_ui(ui, |ui| {
                for (id, name) in &others {
                    let on = picked.as_deref() == Some(id.as_str());
                    if ui.add(Button::selectable(on, name)).clicked() {
                        view.cleanup.reference = Some(id.clone());
                    }
                }
            })
            .response
            .accessible_name("Take to sound like")
    });
    let strips: Vec<(String, String)> = view
        .mixer
        .channels
        .iter()
        .filter(|c| c.software_processing_allowed)
        .map(|c| (c.channel.clone(), c.label.clone()))
        .collect();
    if strips.is_empty() {
        note(
            ui,
            "No strip here takes software EQ. A PodMic USB keeps its sound in the mic.",
            pal.text_dim,
        );
        return;
    }
    let current = strip(view).map(|c| (c.channel.clone(), c.label.clone()));
    row(ui, pal, "Strip", |ui| {
        egui::ComboBox::from_id_salt("studio-cleanup-strip")
            .selected_text(current.as_ref().map_or("", |(_, l)| l.as_str()))
            .width(ui.available_width())
            .show_ui(ui, |ui| {
                for (id, label) in &strips {
                    let on = current.as_ref().is_some_and(|(c, _)| c == id);
                    if ui.add(Button::selectable(on, label)).clicked() {
                        view.cleanup.strip = Some(id.clone());
                    }
                }
            })
            .response
            .accessible_name("Strip to set")
    });
}

// ---- find -----------------------------------------------------------------------------------

/// Find, or the running job with its progress and Cancel.
fn find_row(
    ui: &mut Ui,
    view: &StudioView,
    pal: &Palette,
    tool: Tool,
    actions: &mut Vec<StudioAction>,
) {
    if let Some(job) = view.cleanup.job.as_ref().filter(|j| j.tool == tool) {
        let name = job.running();
        note(ui, &format!("{name}\u{2026}"), pal.text);
        ui.horizontal(|ui| {
            let f = job.fraction.unwrap_or(0.0).clamp(0.0, 1.0);
            let bar_w = (ui.available_width() - 80.0).max(80.0);
            let bar = ui.add(
                egui::ProgressBar::new(f)
                    .desired_width(bar_w)
                    .desired_height(6.0)
                    .fill(pal.accent),
            );
            bar.widget_info(|| {
                let mut info = WidgetInfo::labeled(Role::ProgressIndicator, true, name);
                info.value = job.fraction.map(f64::from);
                info.current_text_value = Some(format!("{:.0}%", f * 100.0));
                info
            });
            ui.ctx().accesskit_node_builder(bar.id, |node| {
                node.set_min_numeric_value(0.0);
                node.set_max_numeric_value(1.0);
            });
            if look::action_button(ui, pal, "Cancel").clicked() {
                actions.push(StudioAction::Cleanup(CleanupAction::Cancel));
            }
        });
        return;
    }
    let blocked = find_blocked(view, tool);
    let label = tool.find_label();
    let r = look::action_button_enabled(ui, pal, label, label, blocked.is_none());
    let r = match &blocked {
        Some(why) => r.on_disabled_hover_text(why),
        None => r,
    };
    if r.clicked() {
        actions.push(StudioAction::Cleanup(CleanupAction::Find(tool)));
    }
    if let Some(n) = view.cleanup.note.as_ref().filter(|n| n.tool == tool) {
        let colour = if n.done { pal.success } else { pal.text_dim };
        note(ui, &n.text, colour);
    }
}

// ---- results --------------------------------------------------------------------------------

fn results(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    tool: Tool,
    actions: &mut Vec<StudioAction>,
) {
    let shown = view.shown_take().map(str::to_owned);
    let rate = view.take.as_ref().map_or(48_000, |t| t.summary.rate);
    let Some(found) = view.cleanup.found_on(tool, shown.as_deref()) else {
        return;
    };
    match tool {
        Tool::Loudness => loudness(ui, pal, found),
        Tool::MatchVoice => suggestion(ui, view, pal, found),
        _ => {
            let n = found.findings.len();
            let mut head = match n {
                0 => format!("No {} found.", tool.noun(0)),
                n => format!("{n} {}", tool.noun(n)),
            };
            if tool == Tool::Tighten && n > 0 {
                head.push_str(&format!(", saves {}", span_text(found.kept_secs(rate))));
            }
            if let Some(summary) = found.summary.as_ref().filter(|_| tool == Tool::Gaps) {
                head = format!("{}.", pretty(summary));
            }
            let skipped = found
                .skipped
                .iter()
                .filter(|id| !model::is_left_id(id))
                .count();
            if skipped > 0 {
                head.push_str(&format!(", {skipped} skipped"));
            }
            note(ui, &head, pal.text);
            if n > 0 {
                list(ui, view, pal, tool, rate);
                navigation(ui, view, pal, tool, actions);
            }
        }
    }
}

/// The findings as a list: time and what it is; click one to look at it.
fn list(ui: &mut Ui, view: &mut StudioView, pal: &Palette, tool: Tool, rate: u32) {
    let Some(found) = view.cleanup.found(tool) else {
        return;
    };
    let n = found.findings.len();
    let mut picked = None;
    let label = format!("Found {}", tool.noun(n));
    ui.scope_builder(
        UiBuilder::new()
            .accessibility_role(Role::List)
            .accessibility_label(&label),
        |ui| {
            let w = ui.available_width();
            let frame =
                Rect::from_min_size(ui.cursor().min, vec2(w, ROW * (n as f32).min(LIST_ROWS)));
            ui.painter()
                .rect_filled(frame, CornerRadius::same(RADIUS_SM), pal.well);
            ScrollArea::vertical()
                .id_salt(("studio-cleanup-list", tool))
                .max_height(ROW * LIST_ROWS)
                .auto_shrink([false, true])
                .show_rows(ui, ROW, n, |ui, range| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    for i in range {
                        let f = &found.findings[i];
                        let on = found.current == Some(i);
                        let skipped = found.is_skipped(i);
                        let left = found.is_left(i);
                        if finding_row(ui, pal, tool, f, rate, on, skipped, left).clicked() {
                            picked = Some(i);
                        }
                    }
                });
        },
    );
    if let Some(i) = picked {
        view.cleanup.pick(tool, i);
    }
}

/// One finding: its time, what it is, and "Skipped" when left out ("Left as is" when the tool
/// left it on purpose).
#[allow(clippy::too_many_arguments)]
fn finding_row(
    ui: &mut Ui,
    pal: &Palette,
    tool: Tool,
    f: &nv_ipc::StudioFinding,
    rate: u32,
    on: bool,
    skipped: bool,
    left_as_is: bool,
) -> egui::Response {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(vec2(w, ROW), Sense::click());
    let at = look_pro::format_time(f.from_frame as f64 / f64::from(rate.max(1)), 1);
    let len = span_text(f.to_frame.saturating_sub(f.from_frame) as f64 / f64::from(rate.max(1)));
    // Short in the narrow drawer; the service's whole text is the tooltip.
    let what = match tool {
        Tool::Tighten => format!("Cut {len}"),
        _ if f.detail.is_empty() => len,
        _ => pretty(&f.detail),
    };
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        if on {
            p.rect_filled(rect, CornerRadius::same(RADIUS_SM), pal.raised);
            let mark = Rect::from_min_size(
                pos2(rect.left() + 1.0, rect.top() + 5.0),
                vec2(2.0, ROW - 10.0),
            );
            p.rect_filled(mark, CornerRadius::same(1), pal.accent);
        } else if resp.hovered() {
            p.rect_filled(rect, CornerRadius::same(RADIUS_SM), pal.hover);
        }
        let colour = if skipped { pal.text_faint } else { pal.text };
        let small = look_pro::font(ui.ctx(), Weight::Regular, size::SMALL);
        let x = rect.left() + space::SM;
        let time_w = look_pro::paint_tabular(
            p,
            pos2(x, rect.center().y),
            Align::Min,
            &at,
            &small,
            if skipped {
                pal.text_faint
            } else {
                pal.text_dim
            },
        )
        .width();
        let tail = match (left_as_is, skipped) {
            (true, _) => "Left as is",
            (false, true) => "Skipped",
            _ => "",
        };
        let tail_g = p.layout_no_wrap(tail.to_owned(), small.clone(), pal.text_faint);
        let tail_w = tail_g.size().x;
        if skipped {
            p.galley(
                pos2(
                    rect.right() - space::SM - tail_w,
                    rect.center().y - tail_g.size().y / 2.0,
                ),
                tail_g,
                pal.text_faint,
            );
        }
        let left = x + time_w + space::MD;
        let room = rect.right() - space::SM - tail_w - space::SM - left;
        let mut job = egui::text::LayoutJob::simple_singleline(what.clone(), small, colour);
        job.wrap = egui::text::TextWrapping::truncate_at_width(room.max(0.0));
        let g = ui.painter().layout_job(job);
        ui.painter()
            .galley(pos2(left, rect.center().y - g.size().y / 2.0), g, colour);
    }
    widgets::focus_ring(ui, pal, rect, RADIUS_SM, &resp);
    let mut name = format!("{at}, {what}");
    if left_as_is {
        name.push_str(", left as is");
    } else if skipped {
        name.push_str(", skipped");
    }
    resp.widget_info(|| WidgetInfo::selected(Role::ListItem, true, on, &name));
    if f.detail.is_empty() {
        resp
    } else {
        resp.on_hover_text(pretty(&f.detail))
    }
}

/// Previous, Play/Stop, Next, and Skip for the current finding.
fn navigation(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    tool: Tool,
    actions: &mut Vec<StudioAction>,
) {
    let playing = view.cleanup.is_playing(tool, view.shown_take());
    let play_why = play_blocked(view, tool);
    let Some(found) = view.cleanup.found(tool) else {
        return;
    };
    let n = found.findings.len();
    let current = found.current;
    let skipped = current.is_some_and(|i| found.is_skipped(i));
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = space::XS;
        if look::action_button_enabled(ui, pal, "Previous", "Previous", current != Some(0))
            .clicked()
        {
            view.cleanup.step(tool, -1);
        }
        if look::action_button_enabled(ui, pal, "Next", "Next", current.is_none_or(|i| i + 1 < n))
            .clicked()
        {
            view.cleanup.step(tool, 1);
        }
        let play_label = if playing { "Stop" } else { "Play" };
        let r = look::action_button_enabled(ui, pal, play_label, play_label, play_why.is_none());
        let r = match &play_why {
            Some(why) => r.on_disabled_hover_text(why),
            None => r,
        };
        if r.clicked() {
            actions.push(StudioAction::Cleanup(if playing {
                CleanupAction::StopPlay
            } else {
                CleanupAction::Play(tool)
            }));
        }
        if tool.can_skip() {
            let label = if skipped {
                "Keep this one"
            } else {
                "Skip this one"
            };
            let r = look::action_button_enabled(ui, pal, label, label, current.is_some());
            if r.on_disabled_hover_text("Pick one in the list first.")
                .clicked()
            {
                view.cleanup.toggle_skip(tool);
            }
        }
    });
    let _ = pal;
}

/// Pass or fail per rule with the measured numbers, then all the numbers.
fn loudness(ui: &mut Ui, pal: &Palette, found: &Found) {
    if let Some(check) = &found.check {
        let name = match Target::from_id(&check.target) {
            Some(t) => t.name(),
            None => check.target.as_str(),
        };
        let (text, colour) = if check.passed {
            (format!("Meets {name}."), pal.success)
        } else {
            (format!("Does not meet {name}."), pal.danger)
        };
        ui.label(
            RichText::new(text)
                .font(look_pro::font(ui.ctx(), Weight::SemiBold, size::LABEL))
                .color(colour),
        );
        ui.scope_builder(
            UiBuilder::new()
                .accessibility_role(Role::List)
                .accessibility_label("Loudness rules"),
            |ui| {
                ui.spacing_mut().item_spacing.y = space::XS;
                for item in &check.items {
                    rule_row(ui, pal, item);
                }
            },
        );
    }
    if let Some(l) = &found.loudness {
        ui.add_space(space::XS);
        let rows = [
            ("Integrated", look_pro::format_value(l.lufs_i, Unit::Lufs)),
            (
                "True peak",
                look_pro::format_value(l.true_peak_dbtp, Unit::Dbtp),
            ),
            (
                "Short-term max",
                look_pro::format_value(l.lufs_s_max, Unit::Lufs),
            ),
            (
                "Loudness range",
                format!("{} LU", look_pro::format_parts(l.lra, Unit::Lufs).0),
            ),
            ("RMS", look_pro::format_value(l.rms_db, Unit::Db)),
            (
                "Noise floor",
                look_pro::format_value(l.noise_floor_db, Unit::Db),
            ),
        ];
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            for (k, v) in rows {
                stat_row(ui, pal, k, &v);
            }
        });
    }
    note(
        ui,
        "Export brings the loudness to the target. The recording is not changed.",
        pal.text_faint,
    );
}

/// A measured number: its name at the left, the value after the label column.
fn stat_row(ui: &mut Ui, pal: &Palette, name: &str, value: &str) {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(vec2(w, size::SMALL * 1.5), Sense::hover());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let y = rect.center().y;
        p.text(
            pos2(rect.left() + 22.0, y),
            egui::Align2::LEFT_CENTER,
            name,
            look_pro::font(ui.ctx(), Weight::Regular, size::SMALL),
            pal.text_dim,
        );
        look_pro::paint_tabular(
            p,
            pos2(rect.left() + 22.0 + LABEL_W + space::LG, y),
            Align::Min,
            value,
            &look_pro::font(ui.ctx(), Weight::Medium, size::SMALL),
            pal.text,
        );
    }
    let label = format!("{name}: {value}");
    resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, &label));
}

/// One rule: a tick or a cross, its name, what was measured and what it needs.
fn rule_row(ui: &mut Ui, pal: &Palette, item: &nv_ipc::StudioTargetCheckItem) {
    let w = ui.available_width();
    let small = look_pro::font(ui.ctx(), Weight::Regular, size::SMALL);
    let strong = look_pro::font(ui.ctx(), Weight::Medium, size::SMALL);
    let measured = pretty(&item.measured);
    let needs = format!("needs {}", pretty(&item.target));
    let verdict = if item.passed { "Pass" } else { "Fail" };
    let colour = if item.passed { pal.success } else { pal.danger };
    let h = ROW + size::SMALL;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let mark =
            Rect::from_center_size(pos2(rect.left() + 8.0, rect.top() + 10.0), vec2(10.0, 10.0));
        if item.passed {
            let pts = [
                pos2(mark.left(), mark.center().y),
                pos2(mark.left() + 3.5, mark.bottom() - 1.0),
                pos2(mark.right(), mark.top() + 1.0),
            ];
            p.line(pts.to_vec(), Stroke::new(1.6, colour));
        } else {
            let s = Stroke::new(1.6, colour);
            p.line_segment([mark.left_top(), mark.right_bottom()], s);
            p.line_segment([mark.right_top(), mark.left_bottom()], s);
        }
        let x = rect.left() + 22.0;
        let name = p.layout_no_wrap(item.name.clone(), strong.clone(), pal.text);
        p.galley(pos2(x, rect.top() + 2.0), name, pal.text);
        let v = p.layout_no_wrap(verdict.to_owned(), strong, colour);
        p.galley(pos2(rect.right() - v.size().x, rect.top() + 2.0), v, colour);
        let mut job = egui::text::LayoutJob::simple_singleline(
            format!("{measured}, {needs}"),
            small,
            pal.text_dim,
        );
        job.wrap = egui::text::TextWrapping::truncate_at_width(rect.right() - x);
        let g = p.layout_job(job);
        p.galley(
            pos2(x, rect.top() + 2.0 + size::SMALL * 1.35),
            g,
            pal.text_dim,
        );
    }
    let label = format!(
        "{}: {measured}, {needs}, {}",
        item.name,
        verdict.to_lowercase()
    );
    resp.widget_info(|| WidgetInfo::labeled(Role::ListItem, true, &label));
}

/// Match voice's suggestion: the named values it would set.
fn suggestion(ui: &mut Ui, view: &StudioView, pal: &Palette, found: &Found) {
    if found.suggested.is_empty() {
        note(
            ui,
            "No change suggested: the takes already sound alike.",
            pal.text,
        );
        return;
    }
    let ch = strip(view);
    let label_of = |id: &str| -> String {
        ch.and_then(|c| c.params.iter().find(|p| p.id == id))
            .map(|p| p.label.clone())
            .unwrap_or_else(|| match id {
                "trim.gain" => "Level".into(),
                other => other.rsplit('.').next().unwrap_or(other).to_owned(),
            })
    };
    let mut parts = Vec::new();
    for id in MATCH_SHOWN {
        if let Some(s) = found.suggested.iter().find(|s| s.id == id) {
            let (n, unit) = look_pro::format_parts(f64::from(s.value), Unit::Db);
            let sign = if s.value > 0.05 { "+" } else { "" };
            parts.push(format!("{} {sign}{n}{unit}", label_of(id)));
        }
    }
    note(ui, "Suggested for this take:", pal.text);
    for p in &parts {
        ui.horizontal(|ui| {
            ui.add_space(space::SM);
            ui.label(
                RichText::new(p)
                    .font(look_pro::font(ui.ctx(), Weight::Medium, size::SMALL))
                    .color(pal.text),
            );
        });
    }
    let n = match_values(view, found).len();
    if let Some(c) = ch {
        note(
            ui,
            &format!(
                "Apply sets {n} values on {}. Nothing is hidden: these are the strip's own controls.",
                c.label
            ),
            pal.text_dim,
        );
    }
}

// ---- apply ----------------------------------------------------------------------------------

fn apply_row(
    ui: &mut Ui,
    view: &StudioView,
    pal: &Palette,
    tool: Tool,
    actions: &mut Vec<StudioAction>,
) {
    let Some(label) = tool.apply_label() else {
        return;
    };
    let blocked = apply_blocked(view, tool);
    let r = ui.add_enabled(
        blocked.is_none(),
        look::primary_button(pal, label).min_size(vec2(0.0, space::CONTROL)),
    );
    let r = match &blocked {
        Some(why) => r.on_disabled_hover_text(why),
        None => r,
    };
    if r.clicked() {
        actions.push(StudioAction::Cleanup(CleanupAction::Apply(tool)));
    }
    let shown = view.shown_take();
    let line = match (&blocked, view.cleanup.found_on(tool, shown)) {
        // Say why only when there is something to apply; "Press Find first" is the hover.
        (Some(why), Some(_)) => Some((why.clone(), pal.warning)),
        (None, _) => Some((
            match tool {
                Tool::MatchVoice => "Changes the strip, not the recording.".to_owned(),
                Tool::Clicks => "Adds markers only. Nothing is cut.".to_owned(),
                _ => "One undo step. The recording files are not changed.".to_owned(),
            },
            pal.text_faint,
        )),
        _ => None,
    };
    if let Some((text, colour)) = line {
        note(ui, &text, colour);
    }
}

// ---- enhance --------------------------------------------------------------------------------

/// The Enhance voice section inside Clean up (phase E3).
fn enhance_slot(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    actions: &mut Vec<StudioAction>,
) {
    enhance::show(ui, view, pal, actions);
    if view.voice_fx_on {
        super::apply_fx::section(ui, view, pal, actions);
    }
}

// ---- small pieces -----------------------------------------------------------------------------

/// A settings row: the label at the left, then the control.
fn row<R>(ui: &mut Ui, pal: &Palette, label: &str, add: impl FnOnce(&mut Ui) -> R) -> R {
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(vec2(LABEL_W, space::CONTROL), Sense::hover());
        ui.painter().text(
            pos2(rect.left(), rect.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            look_pro::font(ui.ctx(), Weight::Regular, size::SMALL),
            pal.text_dim,
        );
        add(ui)
    })
    .inner
}

/// A line of small text that wraps.
fn note(ui: &mut Ui, text: &str, colour: Color32) {
    ui.add(
        Label::new(
            RichText::new(text)
                .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                .color(colour),
        )
        .wrap(),
    );
}

/// Seconds at the shown take's rate.
fn frames_secs(view: &StudioView, frames: u64) -> f64 {
    let rate = view.take.as_ref().map_or(48_000, |t| t.summary.rate);
    frames as f64 / f64::from(rate.max(1))
}

/// A length in plain words: `0.4 s`, `12.4 s`, `1 min 12 s`.
pub fn span_text(secs: f64) -> String {
    let secs = if secs.is_finite() { secs.max(0.0) } else { 0.0 };
    if secs < 60.0 {
        format!("{secs:.1} s")
    } else {
        let whole = secs.round() as u64;
        format!("{} min {} s", whole / 60, whole % 60)
    }
}

/// The service's text with a real minus before numbers and `≤`/`≥` for `<=`/`>=`.
pub fn pretty(text: &str) -> String {
    let t = text.replace("<=", "\u{2264}").replace(">=", "\u{2265}");
    let mut out = String::with_capacity(t.len());
    let mut chars = t.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '-' && chars.peek().is_some_and(|n| n.is_ascii_digit()) {
            out.push(look_pro::MINUS);
        } else {
            out.push(c);
        }
    }
    out
}
