//! The Recording studio tab (D17.15, D17.21): the mixer on top (or the teleprompter in its place,
//! D17.29), a divider, the tracks, and the transport at the bottom; the lines panel beside the
//! tracks, Clean up as a drawer, the microphone test over the tracks and export as a dialog.
//!
//! How it is built, so each part can be filled on its own:
//!
//! * [`layout`]: where the regions go, a pure function of the window size and the
//!   [`layout::Arrangement`] (breakpoints, folding, the divider).
//! * [`state`]: [`StudioView`], everything the tab knows from the service (IPC v4) and what only
//!   this window knows; [`StudioAction`], what panels ask for, turned into requests in one place.
//! * One file per panel, all with the same signature ([`Panel`]): `mixer.rs`, `prompter.rs`,
//!   `timeline.rs`, `lines.rs`, `transport.rs`, `cleanup.rs`, `export.rs`, `tester.rs`. A panel
//!   draws into the body it is given, may change what only this window knows in the view, and
//!   pushes a [`StudioAction`] for everything the service must do. It never sends requests and
//!   never asks for repaints: the app draws on a timer only while a take is open (D17.13).
//! * `kit.rs`: the region frame, tool buttons, the divider, quiet text.
//!
//! The region frames and their header controls (fold, Simple or Advanced, show the teleprompter,
//! open a sheet) are drawn here.

// --- edit ---
pub mod edit;
pub mod keymap;
pub mod layout;
pub mod state;

// --- chapters ---
pub(crate) mod chapters;
mod cleanup;
pub(crate) mod export;
// --- new recording ---
pub(crate) mod apply_fx;
pub(crate) mod fresh;
// --- edit ---
mod history;
// --- soundboard --- the region chrome, shared with the Soundboard tab.
pub(crate) mod kit;
mod lines;
mod mixer;
// --- soundboard --- the pad row over the transport and the mixer's soundboard strip.
pub(crate) mod padrow;
mod prompter;
#[cfg(test)]
pub(crate) mod service_tests;
// --- takes ---
pub mod takes;
mod tester;
pub(crate) mod timeline;
// --- transcript ---
mod transcript;
mod transport;
// --- Norse Voice Mix --- (D17.54) the words, shared with the Live tab (D17.57).
pub(crate) mod voice_mix;
// --- enhance ---
pub(crate) mod versions;
pub(crate) mod waveform;

pub use state::{LIVE_INTERVAL, Sheet, StripFx, StudioAction, StudioView};
// --- live --- the transport's badge that opens the Live tab (D17.57).
#[cfg(test)]
pub use transport::LIVE_BADGE;

use crate::icons::Icon;
use crate::look::Palette;
use crate::look_pro::{self, space};
use crate::widgets;
use eframe::egui::{self, Id, Key, Modifiers, Rect, Role, Ui, UiBuilder, vec2};
use kit::Head;
use layout::{Breakpoint, Regions};

/// What every panel looks like: its body, the view, the palette, and where to put what it asks
/// for.
pub type Panel = fn(&mut Ui, &mut StudioView, &Palette, &mut Vec<StudioAction>);

/// The export dialog's width.
const DIALOG: f32 = 560.0;

/// Draws the whole tab into the rest of `ui`, without the soundboard's pad row and mixer strip.
#[cfg(test)]
pub fn show(ui: &mut Ui, view: &mut StudioView, pal: &Palette, actions: &mut Vec<StudioAction>) {
    show_with(ui, view, None, pal, actions);
}

/// Draws the whole tab into the rest of `ui`, with the soundboard's pad row over the transport
/// and its strip in the mixer when the app lends the soundboard (`padrow.rs`).
pub fn show_with(
    ui: &mut Ui,
    view: &mut StudioView,
    mut sb: Option<&mut padrow::Host<'_>>,
    pal: &Palette,
    actions: &mut Vec<StudioAction>,
) {
    let clock_now = ui.input(|i| i.time);
    view.transport.clock_now = clock_now;
    view.takes_ui.expire(clock_now);
    keys(ui, view, actions);
    let window = ui.ctx().content_rect().size();
    let area = ui.available_rect_before_wrap();
    ui.advance_cursor_after_rect(area);
    // --- lines --- (is there a lines panel: a script, takes per line, or a drawer to open)
    lines::sync(view, window);
    // --- transcript --- (transcript pane below the tracks when a take is shown)
    transcript::sync(view);
    view.layout.advanced = view.advanced;
    let mut arranged = view.layout;
    arranged.transport_rows = transport::banner_rows(view);
    let max_mixer_h = layout::max_mixer_height(area, window, &arranged);
    view.layout.mixer_content_h = mixer::content_height(view, area.width(), max_mixer_h);
    view.layout.mixer_height = view.layout.active_mixer_height();
    arranged.mixer_content_h = view.layout.mixer_content_h;
    arranged.mixer_height = view.layout.mixer_height;
    let r = layout::arrange(area, window, &arranged);
    view.breakpoint = Some(r.breakpoint);

    // The mixer, or its meter line.
    let head = if r.mixer_folded {
        Head::Inline
    } else {
        Head::Title
    };
    let mut m = kit::region(ui, pal, r.mixer, "Mixer", head);
    if let Some(h) = m.head.as_mut() {
        mixer_controls(h, view, pal, &r, actions);
    }
    if r.mixer_folded {
        mixer::show_line(&mut m.body, view, pal, actions);
    } else {
        mixer::show_with(&mut m.body, view, sb.as_deref_mut(), pal, actions);
    }

    if let Some(rect) = r.prompter {
        let mut p = kit::region(ui, pal, rect, "Prompter", Head::Title);
        if let Some(h) = p.head.as_mut() {
            h.spacing_mut().item_spacing.x = space::XS;
            if kit::tool_button(h, pal, None, "Hide prompter", true, None)
                .on_hover_text(format!(
                    "Hide the teleprompter{}",
                    keymap::hint_paren(view, nv_keys::Action::PrompterToggle)
                ))
                .clicked()
            {
                actions.push(StudioAction::ShowPrompter(false));
            }
            if r.breakpoint == Breakpoint::Compact {
                compact_prompter_switch(h, view, pal);
            }
        }
        prompter::show(&mut p.body, view, pal, actions);
    }

    if let (Some(rect), Some(band)) = (r.divider, r.band)
        && kit::divider(ui, pal, rect, &mut view.layout, band)
    {
        view.prefs_dirty = true;
    }

    // The tracks, or the microphone test in their place, or Transcript in compact mode.
    if view.sheet == Some(Sheet::Tester) {
        sheet(
            ui,
            view,
            pal,
            r.tracks,
            "Microphone test",
            tester::show,
            actions,
        );
    } else if r.tracks_shown {
        let mut t = kit::region(ui, pal, r.tracks, "Tracks", Head::Title);
        if let Some(h) = t.head.as_mut() {
            tracks_controls(h, view, pal, &r, actions);
        }
        timeline::show(&mut t.body, view, pal, actions);
        transport::count_in(&t.body, view, pal, r.tracks);
    }

    if let Some(rect) = r.transcript {
        let mut tr = kit::region(ui, pal, rect, "Transcript", Head::Title);
        if !r.tracks_shown
            && let Some(h) = tr.head.as_mut()
        {
            tracks_controls(h, view, pal, &r, actions);
        }
        transcript::show(&mut tr.body, view, pal, actions);
    }

    if let Some(rect) = r.lines {
        let mut l = kit::region(ui, pal, rect, "Lines", Head::Title);
        if r.lines_overlay
            && let Some(h) = l.head.as_mut()
            && kit::close_button(h, pal, "Close").clicked()
        {
            view.layout.lines_drawer = false;
        }
        lines::show(&mut l.body, view, pal, actions);
    }

    // The drawers start under the Tracks heading and toolbar (F6), one place for all four.
    if view.sheet == Some(Sheet::Cleanup) {
        let rect = kit::drawer_rect(r.tracks, 1);
        sheet(ui, view, pal, rect, "Clean up", cleanup::show, actions);
    } else if view.sheet == Some(Sheet::Takes) {
        let rect = kit::drawer_rect(r.tracks, 1);
        sheet(ui, view, pal, rect, "Takes", takes::show, actions);
    }

    if let Some(rect) = r.mixer_overlay {
        let mut o = kit::region(ui, pal, rect, "Mixer strips", Head::None);
        mixer::show_with(&mut o.body, view, sb.as_deref_mut(), pal, actions);
    }

    // --- soundboard --- (the pad row over the transport, `padrow.rs`)
    if let (Some(rect), Some(host)) = (r.pad_row, sb) {
        padrow::show(ui, rect, r.pad_row_slim, host, &view.keys, pal);
    }

    let mut t = kit::region(ui, pal, r.transport, "Transport", Head::None);
    transport::show(&mut t.body, view, pal, actions);

    if view.sheet == Some(Sheet::Export) {
        export_dialog(ui.ctx(), view, pal, actions);
    }
    if view.takes_ui.confirm.is_some() {
        takes::confirm_dialog(ui.ctx(), view, pal, actions);
    }
    if view.takes_ui.rename.is_some() {
        takes::rename_dialog(ui.ctx(), view, pal, actions);
    }
    if view.fresh.dialog.is_some() {
        fresh::dialog(ui.ctx(), view, pal, actions);
    }
    if view.apply_fx.open.is_some() {
        apply_fx::dialog(ui.ctx(), view, pal, actions);
    }
}

/// The tab's keys, from the person's keymap (S4, D17.27; `keymap.rs`): each press is judged in
/// the studio state (not recording, recording with or without the prompter, paused) and becomes
/// what the action does now. Ctrl+T stays the app's own. Nothing fires while a text field has the
/// keyboard or the key editor is open; a focused slider or list keeps the plain arrows; while the
/// export dialog is open only Esc (close) counts. Esc closes the microphone test and Clean up in
/// every state, and never stops a recording (D17.29).
fn keys(ui: &mut Ui, view: &mut StudioView, actions: &mut Vec<StudioAction>) {
    if view.keys.editor.is_open() || ui.ctx().text_edit_focused() {
        return;
    }
    if ui.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::T)) {
        actions.push(StudioAction::ShowPrompter(!view.layout.prompter));
    }
    let state = keymap::state_of(view);
    let focused = ui.ctx().memory(|m| m.focused().is_some());
    let divider_focused = ui.ctx().memory(|m| m.has_focus(kit::divider_id(ui)));
    let wants_kb = ui.ctx().egui_wants_keyboard_input();
    let dialog = view.sheet == Some(Sheet::Export)
        || view.takes_ui.confirm.is_some()
        || view.fresh.dialog.is_some()
        || view.apply_fx.open.is_some();
    // This dialog lies over Clean up: Esc closes the dialog, not the drawer under it.
    let over_sheet = view.apply_fx.open.is_some();
    let hits = ui.input_mut(|i| {
        view.keys.take(i, state, |a, combo| {
            // --- soundboard --- (the pad row's own key; not while a dialog is open)
            if a == nv_keys::Action::SoundboardPadRow {
                return !dialog;
            }
            let Some(e) = keymap::effect(a, state) else {
                return false;
            };
            let idle = state == nv_keys::StudioState::StudioIdle;
            !((focused || wants_kb)
                && (keymap::is_arrow(combo)
                    || (idle && keymap::is_activate(combo))
                    || (divider_focused
                        && combo.modifiers.is_empty()
                        && combo.key == nv_keys::Key::Home)))
                && (!dialog || (e == keymap::Effect::CloseSheet && !over_sheet))
                && !keymap::commands(e, view).is_empty()
        })
    });
    for a in hits {
        if a == nv_keys::Action::SoundboardPadRow {
            toggle_pad_row(view);
            continue;
        }
        let Some(e) = keymap::effect(a, state) else {
            continue;
        };
        for c in keymap::commands(e, view) {
            match c {
                keymap::Command::Studio(s) => actions.push(s),
                keymap::Command::Sheet(s) => view.sheet = s,
                keymap::Command::Advanced(on) => view.advanced = on,
                keymap::Command::Blade(on) => view.edit.blade = on,
            }
        }
    }
    if view.takes_ui.confirm.is_some() && ui.input(|i| i.key_pressed(Key::Escape)) {
        view.takes_ui.confirm = None;
    } else if view.apply_fx.open.is_none()
        && matches!(
            view.sheet,
            Some(Sheet::Tester | Sheet::Cleanup | Sheet::Takes)
        )
        && ui.input(|i| i.key_pressed(Key::Escape))
    {
        view.sheet = None;
    }
}

/// Shows or hides the soundboard's pad row, and remembers it.
fn toggle_pad_row(view: &mut StudioView) {
    view.layout.pad_row = !view.layout.pad_row;
    view.prefs_dirty = true;
}

/// Opens `which`, or closes it when it is open.
fn toggle_sheet(view: &mut StudioView, which: Sheet) {
    view.sheet = if view.sheet == Some(which) {
        None
    } else {
        Some(which)
    };
}

/// The mixer's controls, right to left: fold (or open), Simple or Advanced, the teleprompter and
/// the microphone test.
fn mixer_controls(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    r: &Regions,
    actions: &mut Vec<StudioAction>,
) {
    let compact = r.breakpoint == Breakpoint::Compact;
    let text = !compact;
    ui.spacing_mut().item_spacing.x = space::XS;
    if r.mixer_folded {
        let open = compact && view.layout.compact_open;
        let label = if open { "Close mixer" } else { "Open mixer" };
        if kit::tool_button(ui, pal, Some(Icon::Mixer), label, text, Some(open)).clicked() {
            if view.layout.prompter && !compact {
                actions.push(StudioAction::ShowPrompter(false));
                view.layout.mixer_folded = false;
            } else {
                view.layout.toggle_mixer(r.breakpoint);
            }
        }
    } else {
        if kit::tool_button(ui, pal, None, "Fold", true, None)
            .on_hover_text("Fold the mixer to one meter line")
            .clicked()
        {
            view.layout.toggle_mixer(r.breakpoint);
        }
        ui.add_space(space::SM);
        let mut sel = usize::from(view.advanced);
        if widgets::segmented(ui, pal, &mut sel, &["Simple", "Advanced"], true)
            .on_hover_text("Simple shows fewer controls. Advanced shows every stage with numbers.")
            .changed()
        {
            view.advanced = sel == 1;
        }
        ui.add_space(space::SM);
    }
    if !view.layout.prompter
        && kit::tool_button(
            ui,
            pal,
            Some(Icon::Teleprompter),
            "Show prompter",
            text,
            Some(false),
        )
        .on_hover_text(format!(
            "Show the teleprompter{}",
            keymap::hint_paren(view, nv_keys::Action::PrompterToggle)
        ))
        .clicked()
    {
        actions.push(StudioAction::ShowPrompter(true));
    }
    let testing = view.sheet == Some(Sheet::Tester);
    if kit::tool_button(ui, pal, Some(Icon::Mic), "Test mic", text, Some(testing)).clicked() {
        toggle_sheet(view, Sheet::Tester);
    }
    // --- Norse Voice Mix --- here while there is no Live tab (D17.58).
    if !view.voice_fx_on {
        voice_mix::menu(ui, view, pal, r.mixer_folded, compact, actions);
    }
}

/// The tracks' controls, right to left: export, Clean up, the lines drawer, and Transcript
/// (or the Tracks / Transcript switch in Compact mode).
fn tracks_controls(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    r: &Regions,
    actions: &mut Vec<StudioAction>,
) {
    let compact = r.breakpoint == Breakpoint::Compact;
    let text = !compact;
    ui.spacing_mut().item_spacing.x = space::XS;
    if kit::tool_button(ui, pal, Some(Icon::Export), "Export\u{2026}", text, None).clicked() {
        toggle_sheet(view, Sheet::Export);
    }
    let cleaning = view.sheet == Some(Sheet::Cleanup);
    if kit::tool_button(ui, pal, Some(Icon::Heal), "Clean up", text, Some(cleaning)).clicked() {
        toggle_sheet(view, Sheet::Cleanup);
    }
    let drawer = matches!(r.breakpoint, Breakpoint::Compact | Breakpoint::Medium);
    if drawer && view.layout.lines {
        let open = view.layout.lines_drawer;
        if kit::tool_button(ui, pal, None, "Lines", true, Some(open)).clicked() {
            view.layout.lines_drawer = !open;
        }
    }
    if view.layout.transcript {
        if compact {
            let mut sel = usize::from(view.layout.compact_transcript);
            let refocus_key = Id::unique("studio-compact-switch-refocus");
            let refocus: Option<usize> = ui.data_mut(|d| d.remove_temp(refocus_key));
            let seg = ui
                .scope_builder(
                    UiBuilder::new()
                        .accessibility_role(Role::RadioGroup)
                        .accessibility_label("Tracks or transcript"),
                    |ui| widgets::segmented(ui, pal, &mut sel, &["Tracks", "Transcript"], true),
                )
                .inner
                .on_hover_text("Switch between tracks and transcript");
            if let Some(idx) = refocus {
                ui.ctx().memory_mut(|m| m.request_focus(seg.id.with(idx)));
            }
            if seg.changed() {
                view.layout.compact_transcript = sel == 1;
                let had_focus = ui
                    .ctx()
                    .memory(|m| m.has_focus(seg.id.with(0)) || m.has_focus(seg.id.with(1)));
                if had_focus {
                    ui.data_mut(|d| d.insert_temp(refocus_key, sel));
                }
            }
        } else if r.transcript.is_none() || view.layout.transcript_drawer {
            let open = view.layout.transcript_drawer;
            if kit::tool_button(ui, pal, None, "Transcript", true, Some(open)).clicked() {
                view.layout.transcript_drawer = !open;
            }
        }
    }
    // --- soundboard --- (the pad row over the transport)
    let on = view.layout.pad_row;
    let tip = if on && r.pad_row_no_room {
        "The pad row needs room: fold the mixer, close the transcript or make the window taller"
            .to_owned()
    } else if on {
        format!(
            "Hide the soundboard's pads{}",
            keymap::hint_paren(view, nv_keys::Action::SoundboardPadRow)
        )
    } else {
        format!(
            "Show the soundboard's pads over the transport{}",
            keymap::hint_paren(view, nv_keys::Action::SoundboardPadRow)
        )
    };
    if kit::tool_button(ui, pal, None, "Pads", true, Some(on))
        .on_hover_text(tip)
        .clicked()
    {
        toggle_pad_row(view);
    }
    // --- new recording --- (New recording and Clear…, by the heading's name)
    fresh::heading(ui, view, pal, compact, actions);
}

/// In a compact window the teleprompter can take the tracks' place, as the transcript can
/// (night decision 20, ux.md F7): "Tracks" keeps both, "Prompter" gives it the whole middle.
fn compact_prompter_switch(ui: &mut Ui, view: &mut StudioView, pal: &Palette) {
    let mut sel = usize::from(view.layout.compact_prompter);
    let seg = ui
        .scope_builder(
            UiBuilder::new()
                .accessibility_role(Role::RadioGroup)
                .accessibility_label("Tracks or prompter"),
            |ui| {
                widgets::segmented_wide_named(
                    ui,
                    pal,
                    &mut sel,
                    &["Tracks", "Prompter"],
                    &["Tracks under the prompter", "Prompter in the tracks' place"],
                    true,
                    0.0,
                )
            },
        )
        .inner
        .on_hover_text("Show the tracks under the prompter, or the prompter in their place");
    if seg.changed() {
        view.layout.compact_prompter = sel == 1;
    }
}

/// A sheet over part of the tab: a region named `name` with Close, and its panel in the body.
fn sheet(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    rect: Rect,
    name: &str,
    panel: Panel,
    actions: &mut Vec<StudioAction>,
) {
    let mut s = kit::region(ui, pal, rect, name, Head::Title);
    if let Some(h) = s.head.as_mut()
        && kit::close_button(h, pal, "Close").clicked()
    {
        view.sheet = None;
    }
    panel(&mut s.body, view, pal, actions);
}

/// The export dialog: modal, closed with Cancel, Esc or a click beside it.
fn export_dialog(
    ctx: &egui::Context,
    view: &mut StudioView,
    pal: &Palette,
    actions: &mut Vec<StudioAction>,
) {
    let width = DIALOG.min((ctx.content_rect().width() - 48.0).max(240.0));
    let modal = egui::Modal::new(Id::unique("studio-export")).show(ctx, |ui| {
        ui.set_width(width);
        ui.scope_builder(
            UiBuilder::new()
                .accessibility_role(Role::Group)
                .accessibility_label("Export"),
            |ui| {
                look_pro::region_heading(ui, pal, "Export");
                ui.add_space(space::SM);
                export::show(ui, view, pal, actions);
                ui.add_space(space::LG);
                ui.allocate_space(vec2(width, 0.0));
            },
        );
    });
    if modal.should_close() {
        view.sheet = None;
    }
}
