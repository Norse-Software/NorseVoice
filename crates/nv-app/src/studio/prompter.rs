//! The teleprompter, in the mixer's place when shown (D17.19, D17.29; research 05, 3.5 and 7).
//!
//! Top to bottom in the region's body:
//!
//! * where the prompter is ("Intro · Line 12 of 140, take 2 · About 4 min left") and, on the
//!   right, "Load script…" (the built-in file browser, `.txt` and `.md`), "Options" and "Open in
//!   window" (the own window, `crate::prompter_window`);
//! * the reading face (`prompter_window::paint_reading`): the current sentence large and centred,
//!   then word by word while a take is recorded, the previous line dimmed above and the next lines
//!   below, notes and `[pause]` marks drawn apart from the text; or the options in its place:
//!   Manual, Fixed speed (words per minute) or Follow voice, text size, "Reduce motion" and "One
//!   line per row";
//! * Previous line, Next line, Retake line and the line field, and what the mode does now.
//!
//! Space, Backspace and the other keys come from the person's keymap (`keymap.rs`): with the
//! prompter shown during a recording Space is the next line, otherwise it pauses (D17.29).
//! The service takes a new mode or line when idle, stopped or paused, and accepts speed
//! changes (`wpm`) while recording too; "Previous line" goes back one line at any time,
//! "Next line" works in every state, and "Retake line" works in an open take.
//!
//! Data: `view.script`, `view.prompter`, `view.prompter_ui`. Asks with `StudioAction::LoadScript`,
//! `PrompterSet`, `PrevLine`, `NextLine`, `RetakeLine`, `PrompterWindow`.

use super::kit;
use super::state::{StudioAction, StudioView};
use crate::filebrowser::Outcome;
use crate::icons::Icon;
use crate::look::Palette;
use crate::look_pro::{self, Weight, size, space};
use crate::prompter_window::{self as face, Face, button, stepper};
use crate::widgets;
use eframe::egui::{
    Align, Context, Id, Layout, Rect, RichText, Role, ScrollArea, Ui, UiBuilder, pos2, vec2,
};
use nv_ipc::{PrompterMode, StudioTransportState};

/// Below this body height the big buttons are left out (the head goes first); the keys still work.
const WITH_BUTTONS: f32 = face::CONTROLS_H + 1.5 * size::HEADING + space::XS;
/// From this body height the quiet row (line field, what the mode does) shows under the buttons.
const WITH_STATUS: f32 = 260.0;
/// Below this width the buttons show their icon only and the section name is left out.
const NARROW: f32 = 620.0;
/// The width of the option names.
const OPTION_NAME: f32 = 120.0;

/// Draws the teleprompter into its region body.
pub fn show(ui: &mut Ui, view: &mut StudioView, pal: &Palette, actions: &mut Vec<StudioAction>) {
    let now = ui.ctx().input(|i| i.time);
    face::tick(view, now);
    browser(ui.ctx(), view, pal, actions);

    let area = ui.max_rect();
    let narrow = area.width() < NARROW;
    let row = space::CONTROL;
    // Too low for the head and one line of text: the sentence goes first (ux.md F7), the
    // head's buttons wait for room (their keys still work).
    let tight = !view.prompter_ui.options
        && area.height() - row - space::XS - face::CONTROLS_H < 1.5 * size::HEADING
        && view.script.as_ref().is_some_and(|s| !s.lines.is_empty());
    let top = if tight {
        Rect::from_min_size(area.min, vec2(area.width(), 0.0))
    } else {
        Rect::from_min_size(area.min, vec2(area.width(), row))
    };
    if !tight {
        head(
            ui,
            top,
            view,
            pal,
            narrow,
            area.height() < WITH_STATUS,
            actions,
        );
    }

    let buttons = area.height() >= WITH_BUTTONS;
    let with_status = area.height() >= WITH_STATUS;
    let foot_h = if with_status {
        face::CONTROLS_H + row
    } else {
        face::CONTROLS_H
    };
    let bottom =
        buttons.then(|| Rect::from_min_max(pos2(area.left(), area.bottom() - foot_h), area.max));
    let middle = Rect::from_min_max(
        pos2(
            area.left(),
            top.bottom() + if tight { 0.0 } else { space::XS },
        ),
        pos2(
            area.right(),
            bottom.map_or(area.bottom(), |b| b.top() - space::XS),
        ),
    );
    if view.prompter_ui.options {
        options(ui, middle, view, pal, actions);
    } else if view.script.as_ref().is_none_or(|s| s.lines.is_empty()) {
        let mut empty = ui.new_child(UiBuilder::new().max_rect(middle));
        kit::empty_state(
            &mut empty,
            pal,
            "No script loaded.",
            "Load a text or Markdown file to read it here.",
        );
    } else {
        // About a sixth of the region (research 05, 7.5), and never taller than the room.
        let fit = (middle.height() / 3.2).max(size::HEADING);
        let room = (middle.height() * 0.84 / 1.35).max(size::BODY);
        // Never under 18 pt: the current sentence is what a small window must still show.
        let size = view
            .prompter_ui
            .tab_size
            .min(fit)
            .min(room)
            .max(size::HEADING);
        let face = Face {
            size,
            side: (size * 2.0 / 3.0).max(size::BODY),
            max_chars: face::MAX_CHARS_TAB,
            mirror_h: false,
            mirror_v: false,
            lane: false,
        };
        let mut reading = ui.new_child(
            UiBuilder::new()
                .id_salt("nv-prompter-reading")
                .max_rect(middle)
                .layout(Layout::top_down(Align::Center))
                .accessibility_role(Role::Group)
                .accessibility_label("Script"),
        );
        widgets::group_bounds(&reading, middle);
        face::paint_reading(&mut reading, middle, view, pal, &face, "tab");
    }
    if let Some(b) = bottom {
        let buttons = Rect::from_min_size(b.min, vec2(b.width(), face::CONTROLS_H));
        // Without the quiet row, what the mode does (or the chapter retake) goes between the
        // buttons; in Manual the tip takes that place.
        let note = (!with_status).then(|| gap_note(view)).flatten();
        face::controls(ui, buttons, view, pal, note.as_deref(), actions);
        if with_status {
            let r = Rect::from_min_max(pos2(b.left(), buttons.bottom()), b.max);
            status(ui, r, view, pal, narrow, actions);
        }
    }
}

/// A child of `ui` in `rect`, laid out `layout`.
fn child(ui: &mut Ui, rect: Rect, salt: &str, layout: Layout) -> Ui {
    let mut c = ui.new_child(
        UiBuilder::new()
            .id_salt(("nv-prompter", salt))
            .max_rect(rect)
            .layout(layout),
    );
    c.spacing_mut().item_spacing.x = space::XS;
    c
}

/// Quiet small text.
fn quiet(ui: &mut Ui, pal: &Palette, text: impl Into<String>) {
    ui.label(
        RichText::new(text.into())
            .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
            .color(pal.text_dim),
    );
}

/// Where the prompter is on the left; "Load script…", "Options" and "Open in window" on the right.
fn head(
    ui: &mut Ui,
    rect: Rect,
    view: &mut StudioView,
    pal: &Palette,
    narrow: bool,
    with_line: bool,
    actions: &mut Vec<StudioAction>,
) {
    let mut right = child(ui, rect, "head-right", Layout::right_to_left(Align::Center));
    let window = view.prompter_ui.window;
    let (label, hint) = if window {
        ("Close window", "Return the prompter to this tab")
    } else {
        (
            "Open in window",
            "A black window you can mirror for prompter glass",
        )
    };
    if button(
        &mut right,
        pal,
        Some(Icon::PopOut),
        label,
        !narrow,
        Some(window),
        true,
        Some(hint),
    )
    .clicked()
    {
        actions.push(StudioAction::PrompterWindow(!window));
    }
    let open = view.prompter_ui.options;
    if button(
        &mut right,
        pal,
        None,
        "Options",
        true,
        Some(open),
        true,
        Some("Mode, speed and text size"),
    )
    .clicked()
    {
        view.prompter_ui.options = !open;
    }
    if button(
        &mut right,
        pal,
        Some(Icon::FolderOpen),
        "Load script\u{2026}",
        !narrow,
        None,
        true,
        Some("A text or Markdown file"),
    )
    .clicked()
    {
        let script = view.script.as_ref().and_then(|s| s.path.clone());
        view.prompter_ui.open_browser(None, script.as_ref(), pal);
    }
    // Too low for the quiet row: the line field sits in the head instead.
    if with_line && !narrow && view.script.as_ref().is_some_and(|s| !s.lines.is_empty()) {
        right.add_space(space::SM);
        line_field(&mut right, pal, view, true, actions);
    }
    let used = rect.right() - right.min_rect().left() + space::SM;
    let left_rect = Rect::from_min_max(
        rect.min,
        pos2((rect.right() - used).max(rect.left()), rect.bottom()),
    );
    let mut left = child(
        ui,
        left_rect,
        "head-left",
        Layout::left_to_right(Align::Center),
    );
    left.set_clip_rect(left_rect.intersect(ui.clip_rect()));
    if let Some(mut t) = face::position_text(view, !narrow) {
        if !narrow
            && view.prompter.line_index < view.script.as_ref().map_or(0, |s| s.lines.len())
            && let Some(secs) = face::secs_left(view)
        {
            t.push_str(" \u{b7} ");
            t.push_str(&face::left_text(secs));
        }
        quiet(&mut left, pal, t);
    }
    face::status_cue(&mut left, pal, view, narrow);
}

/// The line field and "Start over" on the left, what the mode does now (or the offers after a
/// chapter was read again) on the right. The big buttons are above it ([`face::controls`]).
fn status(
    ui: &mut Ui,
    rect: Rect,
    view: &mut StudioView,
    pal: &Palette,
    narrow: bool,
    actions: &mut Vec<StudioAction>,
) {
    let n = view.script.as_ref().map_or(0, |s| s.lines.len());
    let mut left = child(ui, rect, "foot-left", Layout::left_to_right(Align::Center));
    if !narrow && n > 0 {
        line_field(&mut left, pal, view, false, actions);
    }
    let used = left.min_rect().right() + space::MD;
    if used < rect.right() {
        let r = Rect::from_min_max(pos2(used, rect.top()), rect.max);
        let mut right = child(ui, r, "foot-right", Layout::right_to_left(Align::Center));
        right.set_clip_rect(r.intersect(ui.clip_rect()));
        if let Some(text) = retaking_text(view) {
            quiet(&mut right, pal, text);
        } else if let Some(c) = retake_offer(view) {
            // After a chapter retake: on to the next chapter, or back to the old reading.
            if button(
                &mut right,
                pal,
                None,
                "Use previous reading",
                true,
                None,
                true,
                Some("Hear the chapter as it was read before (undoable)"),
            )
            .clicked()
            {
                actions.push(StudioAction::Chapters(
                    super::chapters::ChapterAction::UsePrevious { chapter: c },
                ));
            }
            let next = c + 1;
            let has_next = view
                .take
                .as_ref()
                .is_some_and(|t| super::chapters::items(t, t.summary.frames).len() as u32 >= next);
            if has_next
                && button(
                    &mut right,
                    pal,
                    Some(Icon::Retake),
                    &format!("Retake chapter {next}"),
                    true,
                    None,
                    super::chapters::retake_blocked(view).is_none(),
                    Some("Read the next chapter again"),
                )
                .clicked()
            {
                actions.push(StudioAction::Chapters(
                    super::chapters::ChapterAction::Retake { chapter: next },
                ));
            }
            quiet(&mut right, pal, format!("Chapter {c} read again"));
        } else {
            quiet(&mut right, pal, face::mode_text(view));
        }
    }
}

/// "Line [-] 3 [+] of 12" and "Start over" at the end: in the quiet row under the buttons, or
/// (`right_to_left`) in the head when the body is too low for that row.
fn line_field(
    ui: &mut Ui,
    pal: &Palette,
    view: &StudioView,
    right_to_left: bool,
    actions: &mut Vec<StudioAction>,
) {
    let n = view.script.as_ref().map_or(0, |s| s.lines.len());
    let i = view.prompter.line_index;
    let recording = matches!(
        view.status.state,
        nv_ipc::StudioTransportState::Recording | nv_ipc::StudioTransportState::CountIn
    );
    let of = |ui: &mut Ui| quiet(ui, pal, format!("of {n}"));
    let name = |ui: &mut Ui| quiet(ui, pal, "Line");
    let start_over = |ui: &mut Ui, actions: &mut Vec<StudioAction>| {
        if i >= n && button(ui, pal, None, "Start over", true, None, !recording, None).clicked() {
            actions.push(StudioAction::PrompterSet {
                mode: None,
                wpm: None,
                line: Some(0),
            });
        }
    };
    let field = |ui: &mut Ui, actions: &mut Vec<StudioAction>| {
        let hint = recording.then_some("Pause or stop the recording to jump to a line");
        if let Some(v) = stepper(
            ui,
            pal,
            "Line",
            (i.min(n.saturating_sub(1)) + 1) as i64,
            (1, n as i64),
            1,
            "",
            !recording,
            hint,
        ) {
            actions.push(StudioAction::PrompterSet {
                mode: None,
                wpm: None,
                line: Some(v as usize - 1),
            });
        }
    };
    if right_to_left {
        start_over(ui, actions);
        of(ui);
        field(ui, actions);
        name(ui);
    } else {
        name(ui);
        field(ui, actions);
        of(ui);
        start_over(ui, actions);
    }
}

/// What goes between the buttons when the quiet row has no room: a chapter retake, a wait at a
/// pause, or what the mode does (Manual shows the tip instead).
fn gap_note(view: &StudioView) -> Option<String> {
    if let Some(t) = retaking_text(view) {
        return Some(t);
    }
    let manual = view.prompter.mode == PrompterMode::Manual
        && !view.prompter.waiting_for_manual_pause
        && !view.prompter_ui.tip_closed;
    (!manual).then(|| face::mode_text(view))
}

/// "Retaking chapter 2 · stops after its last line" while a chapter is read again.
fn retaking_text(view: &StudioView) -> Option<String> {
    view.prompter
        .retake_chapter
        .map(|c| format!("Retaking chapter {c} \u{b7} stops after its last line"))
}

/// The chapter this window just read again, while its take is shown and stopped.
fn retake_offer(view: &StudioView) -> Option<u32> {
    let (take, c) = view.chapters.last_retake.as_ref()?;
    let shown = view.take.as_ref()?;
    (!view.is_live() && shown.summary.id == *take && view.prompter.retake_chapter.is_none())
        .then_some(*c)
}

/// The options in the reading area's place: mode, speed, text size, motion and how the next
/// script is split.
fn options(
    ui: &mut Ui,
    rect: Rect,
    view: &mut StudioView,
    pal: &Palette,
    actions: &mut Vec<StudioAction>,
) {
    let recording = matches!(
        view.status.state,
        nv_ipc::StudioTransportState::Recording | nv_ipc::StudioTransportState::CountIn
    );
    let wait = "Pause or stop the recording to change this";
    let mut group = ui.new_child(
        UiBuilder::new()
            .id_salt("nv-prompter-options")
            .max_rect(rect)
            .layout(Layout::top_down(Align::Min))
            .accessibility_role(Role::Group)
            .accessibility_label("Prompter options"),
    );
    widgets::group_bounds(&group, rect);
    ScrollArea::vertical()
        .id_salt("nv-prompter-options-scroll")
        .auto_shrink(false)
        .show(&mut group, |ui| {
            ui.spacing_mut().item_spacing = vec2(space::XS, space::SM);
            let name = |ui: &mut Ui, text: &str| {
                let (r, _) =
                    ui.allocate_exact_size(vec2(OPTION_NAME, space::CONTROL), egui_hover());
                ui.painter().text(
                    pos2(r.left(), r.center().y),
                    eframe::egui::Align2::LEFT_CENTER,
                    text,
                    look_pro::font(ui.ctx(), Weight::Medium, size::LABEL),
                    pal.text,
                );
            };
            ui.horizontal(|ui| {
                name(ui, "Mode");
                let modes = [
                    PrompterMode::Manual,
                    PrompterMode::FixedSpeed,
                    PrompterMode::FollowVoice,
                ];
                let mut sel = modes
                    .iter()
                    .position(|m| *m == view.prompter.mode)
                    .unwrap_or(0);
                let r = widgets::segmented(
                    ui,
                    pal,
                    &mut sel,
                    &["Manual", "Fixed speed", "Follow voice"],
                    !recording,
                );
                let r = if recording { r.on_hover_text(wait) } else { r };
                if r.changed() {
                    actions.push(StudioAction::PrompterSet {
                        mode: Some(modes[sel]),
                        wpm: None,
                        line: None,
                    });
                }
            });
            if view.prompter.mode == PrompterMode::FollowVoice {
                ui.horizontal(|ui| {
                    ui.add_space(OPTION_NAME + space::XS);
                    let note = if view.prompter.follow_on_cpu {
                        "Follow voice comes with on-device speech. Runs on CPU, may lag."
                    } else {
                        "Follow voice comes with on-device speech."
                    };
                    quiet(ui, pal, note);
                });
            }
            ui.horizontal(|ui| {
                name(ui, "Speed");
                let (lo, hi, step) = face::WPM;
                let wpm = i64::from(face::pace(view).clamp(lo, hi));
                if let Some(v) = stepper(
                    ui,
                    pal,
                    "Speed",
                    wpm,
                    (i64::from(lo), i64::from(hi)),
                    i64::from(step),
                    " wpm",
                    view.prompter.mode != PrompterMode::FollowVoice,
                    Some(if view.prompter.mode == PrompterMode::FollowVoice {
                        "Follow voice learns yours."
                    } else {
                        "Words per minute"
                    }),
                ) {
                    actions.push(StudioAction::PrompterSet {
                        mode: None,
                        wpm: Some(v as u16),
                        line: None,
                    });
                }
            });
            ui.horizontal(|ui| {
                name(ui, "Text size");
                let (_, lo, hi) = face::TAB_SIZE;
                if let Some(v) = stepper(
                    ui,
                    pal,
                    "Text size",
                    view.prompter_ui.tab_size as i64,
                    (lo as i64, hi as i64),
                    4,
                    " pt",
                    true,
                    None,
                ) {
                    view.prompter_ui.tab_size = v as f32;
                }
            });
            switch_row(
                ui,
                pal,
                "Reduce motion",
                "Lines change at once, without the fade",
                &mut view.prompter_ui.reduce_motion,
            );
            switch_row(
                ui,
                pal,
                "One line per row",
                "For the next script you load: each row is one line, not split into sentences",
                &mut view.prompter_ui.one_line_per_row,
            );
            let mut missing_only = view.prompter.missing_only;
            let live = matches!(
                view.status.state,
                StudioTransportState::Recording | StudioTransportState::CountIn
            );
            ui.add_enabled_ui(!live && view.script.is_some(), |ui| {
                switch_row(
                    ui,
                    pal,
                    "Missing lines only",
                    "Skip script lines that already have a usable take",
                    &mut missing_only,
                );
            });
            if missing_only != view.prompter.missing_only {
                actions.push(StudioAction::PrompterMissingOnly {
                    missing_only,
                    line: None,
                    take: view.shown_take().map(str::to_owned),
                });
            }
        });
}

/// Hover only.
fn egui_hover() -> eframe::egui::Sense {
    eframe::egui::Sense::hover()
}

/// A named switch with a quiet line after it.
fn switch_row(ui: &mut Ui, pal: &Palette, label: &str, line: &str, on: &mut bool) {
    ui.horizontal(|ui| {
        let (r, _) = ui.allocate_exact_size(vec2(OPTION_NAME, space::CONTROL), egui_hover());
        ui.painter().text(
            pos2(r.left(), r.center().y),
            eframe::egui::Align2::LEFT_CENTER,
            label,
            look_pro::font(ui.ctx(), Weight::Medium, size::LABEL),
            pal.text,
        );
        let (sw, _) = ui.allocate_exact_size(vec2(widgets::SWITCH.x, space::CONTROL), egui_hover());
        let rect = Rect::from_center_size(sw.center(), widgets::SWITCH);
        widgets::switch_at(
            ui,
            pal,
            rect,
            Id::unique(("nv-prompter-switch", label)),
            label,
            on,
            true,
        );
        quiet(ui, pal, line);
    });
}

/// "Load script…": the built-in file browser in a window of its own, until a file is chosen.
fn browser(ctx: &Context, view: &mut StudioView, pal: &Palette, actions: &mut Vec<StudioAction>) {
    let outcome = match view.prompter_ui.browser_mut() {
        Some(b) => {
            b.set_palette(*pal);
            b.show(ctx)
        }
        None => return,
    };
    match outcome {
        Outcome::Open => {}
        Outcome::Cancelled => view.prompter_ui.close_browser(None),
        Outcome::Chosen(path) => {
            view.prompter_ui.close_browser(Some(&path));
            actions.push(StudioAction::LoadScript {
                text: None,
                path: Some(path),
                one_line_per_row: view.prompter_ui.one_line_per_row,
            });
        }
    }
}
