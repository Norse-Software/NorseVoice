//! The Soundboard tab (SB6 in research 07; D17.33): short clips, jingles and stings on a grid of
//! pads, in banks, with "Pop out" to a window of its own.
//!
//! ```text
//! [ 1 Default ][ 2 Stream ][+]                      [Rename][Delete][Pop out][Stop all]
//! +- Pads ------------------------------------------+ +- Inspector ---------------------+
//! | [Test Tone] [Applause ] [Empty   ] [Empty   ]  | | Name, colour, plays, gain,      |
//! | ...four rows of four...                         | | loudness, trim, fade, cue only, |
//! +-------------------------------------------------+ | key, preview, replace, remove  |
//! +- Soundboard mix ---------------------------------+---------------------------------+
//! | Level [=====o===] 0.0 dB  [Mute] [Duck] [Headphones only]   On the recording        |
//! | (o) Allow the assistant to trigger soundboard clips  - one line why                 |
//! +-------------------------------------------------------------------------------------+
//! ```
//!
//! * [`state`]: [`SoundboardView`] (what the service said and what this window chose) and
//!   [`SbAction`] (what the tab asks for, turned into IPC v4 requests in one place).
//! * [`grid`]: the pads, shared with the own window; [`inspector`]: the selected pad;
//!   [`keys`]: the soundboard keys from the person's keymap; [`window`]: "Norse Voice
//!   Soundboard".
//!
//! Zero cost at rest (CONTRIBUTING.md, D17.13): nothing is drawn on a timer unless a pad plays, and
//! then only while the tab or the own window shows. While the tab or the window shows, the service
//! keeps a playback-only lease (no microphone), so the first pad plays at once (research 07, 4.2).
//! Like the studio's panels, nothing here sends a request: everything goes out as [`SbAction`]s.

pub mod generate;
pub mod keys;
pub mod library;
pub mod report;
pub mod state;
pub mod window;

pub(crate) mod grid;
mod inspector;

pub use state::{SbAction, SoundboardView};

use crate::icons::Icon;
use crate::look::{self, Palette, RADIUS_SM};
use crate::look_pro::{self, Weight, size, space};
use crate::studio::keymap::Keys;
use crate::studio::kit::{self, Head};
use crate::widgets::{self, Problem};
use eframe::egui::{
    self, Align, CornerRadius, Key, Layout, Modifiers, Rect, RichText, Role, Sense, TextEdit, Ui,
    UiBuilder, WidgetInfo, pos2, vec2,
};
use nv_ipc::StudioCaller;
use state::{BUS_GAIN, LevelChange, MAX_BANKS, Naming};

/// What the tab needs from the rest of the window.
pub struct Env<'a> {
    /// The person's keys (shown on the pads; "Change keys…" opens the editor).
    pub keys: &'a mut Keys,
    /// A take is open in the Recording studio (pads still work; the tab says they are recorded).
    pub recording: bool,
    /// Now, in egui time.
    pub now: f64,
}

/// The inspector's width beside the pads.
const INSPECTOR: f32 = 380.0;
/// The Library sheet's width in the same place: wider, it has a list and fields.
const LIBRARY: f32 = 480.0;
/// From this width the inspector stands beside the pads; below it opens over them.
const WIDE: f32 = 900.0;
/// The inspector's height when no pad is selected ("Add sounds" needs little).
const ADD_PANEL: f32 = 214.0;
/// The mix strip's height.
const MIX: f32 = space::CONTROL * 2.0 + space::SM + kit::PAD * 2.0;

/// Draws the whole tab into the rest of `ui`.
pub fn show(
    ui: &mut Ui,
    view: &mut SoundboardView,
    pal: &Palette,
    env: Env<'_>,
    out: &mut Vec<SbAction>,
) {
    let now = env.now;
    tab_keys(ui, view, out, now);
    if let Some(p) = &view.problem {
        let p = Problem {
            what: p.what.clone(),
            why: p.why.clone(),
            next: p.next.clone(),
        };
        if widgets::notice(ui, pal, &p, true) {
            view.problem = None;
        }
        ui.add_space(space::SM);
    }
    if let Some(n) = &view.note {
        let n = Problem {
            what: n.what.clone(),
            why: n.why.clone(),
            next: n.next.clone(),
        };
        if widgets::notice(ui, pal, &n, true) {
            view.note = None;
        }
        ui.add_space(space::SM);
    }
    report::show(ui, view, pal, out);
    let area = ui.available_rect_before_wrap();
    ui.advance_cursor_after_rect(area);
    if view.popout {
        let mut g = kit::region(ui, pal, area, "Soundboard", Head::None);
        kit::empty_state(
            &mut g.body,
            pal,
            "The soundboard is in its own window",
            "Close that window to bring it back here.",
        );
        let r =
            Rect::from_center_size(area.center() + vec2(0.0, 48.0), vec2(220.0, space::CONTROL));
        let mut b = ui.new_child(
            UiBuilder::new()
                .max_rect(r)
                .layout(Layout::top_down(Align::Center)),
        );
        if look::action_icon_button(
            &mut b,
            pal,
            Some(Icon::PopOut),
            Some("Bring the soundboard back"),
            "Bring the soundboard back",
            true,
        )
        .clicked()
        {
            view.popout = false;
        }
        return;
    }

    let bar = Rect::from_min_size(area.min, vec2(area.width(), space::CONTROL));
    let wide = area.width() >= WIDE;
    bank_bar(ui, bar, view, pal, !wide, true, out);
    let mix = Rect::from_min_max(pos2(area.left(), area.bottom() - MIX), area.max);
    let middle = Rect::from_min_max(
        pos2(area.left(), bar.bottom() + space::SM),
        pos2(area.right(), mix.top() - space::SM),
    );
    let generating = view.generate.open;
    let library = view.library.open || generating;
    let (pads, side) = if wide {
        let width = if library { LIBRARY } else { INSPECTOR };
        let mut side = Rect::from_min_max(pos2(middle.right() - width, middle.top()), middle.max);
        if view.selected.is_none() && !library {
            side.set_height(ADD_PANEL.min(middle.height()));
        }
        let pads = Rect::from_min_max(middle.min, pos2(side.left() - space::SM, middle.bottom()));
        (pads, Some(side))
    } else if view.inspector || library {
        (middle, Some(middle))
    } else {
        (middle, None)
    };

    if side != Some(pads) {
        let mut g = kit::region(ui, pal, pads, "Pads", Head::Title);
        if let Some(h) = g.head.as_mut()
            && !wide
            && kit::tool_button(h, pal, None, "Edit pad", true, Some(false))
                .on_hover_text("Opens the inspector for the selected pad")
                .clicked()
        {
            view.inspector = true;
        }
        if view.first_run() {
            kit::placeholder(
                &mut g.body,
                pal,
                "Drop sound files on a pad, or select an empty pad and choose Add sound. \
                 The test tone checks that you hear the soundboard.",
            );
            g.body.add_space(space::SM);
        }
        let rect = g.body.available_rect_before_wrap();
        grid::show(&mut g.body, rect, view, pal, env.keys, now, out);
    }
    if let Some(side) = side {
        let title = if generating {
            "Generate a sound"
        } else if library {
            "Library"
        } else if view.selected.is_none() {
            "Add sounds"
        } else {
            "Inspector"
        };
        let mut g = kit::region(ui, pal, side, title, Head::Title);
        if let Some(h) = g.head.as_mut() {
            let label = if generating && view.library.open {
                "Back to library"
            } else if wide {
                if generating { "Close" } else { "Close library" }
            } else {
                "Back to pads"
            };
            if generating && kit::tool_button(h, pal, None, label, true, None).clicked() {
                view.generate.open = false;
                if !view.library.open {
                    view.inspector = false;
                }
            } else if !generating
                && library
                && kit::tool_button(h, pal, None, label, true, None).clicked()
            {
                view.library.open = false;
                view.inspector = false;
            } else if !library
                && !wide
                && kit::tool_button(h, pal, None, "Back to pads", true, None).clicked()
            {
                view.inspector = false;
            }
        }
        if generating {
            generate::show(&mut g.body, view, pal, out);
        } else if library {
            library::show(&mut g.body, view, pal, out);
        } else {
            inspector::show(&mut g.body, view, pal, env.keys, now, out);
        }
    }
    let mut m = kit::region(ui, pal, mix, "Soundboard mix", Head::None);
    mix_strip(&mut m.body, view, pal, env.recording, now, out);
    browser(ui.ctx(), view, out);
}

/// Esc stops everything while something plays (never while a field or the file browser has the
/// keyboard; it never stops a recording).
fn tab_keys(ui: &mut Ui, view: &mut SoundboardView, out: &mut Vec<SbAction>, now: f64) {
    if ui.ctx().text_edit_focused() || view.browsing().is_some() || view.naming.is_some() {
        return;
    }
    if view.any_playing(now) && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
        out.push(SbAction::StopAll);
    }
}

/// "Add sound…", "Add a folder…" and "Replace clip…": the built-in file browser in a window of
/// its own. In the own window it is drawn there (`window::body`), since the tab is hidden then.
pub(crate) fn browser(ctx: &egui::Context, view: &mut SoundboardView, out: &mut Vec<SbAction>) {
    let (outcome, chosen) = match view.browser_mut() {
        Some(b) => {
            let o = b.show(ctx);
            (o, b.chosen_paths().to_vec())
        }
        None => return,
    };
    match outcome {
        crate::filebrowser::Outcome::Open => {}
        crate::filebrowser::Outcome::Cancelled => {
            view.close_browser(Vec::new());
        }
        crate::filebrowser::Outcome::Chosen(path) => {
            let chosen = if chosen.is_empty() {
                vec![path]
            } else {
                chosen
            };
            out.extend(view.close_browser(chosen));
        }
    }
}

/// The banks as tabs, "+" for a new one, and on the right: rename, delete, pop out, stop all.
/// `compact` leaves the words off the tool buttons; `edit` shows rename, delete and pop out (the
/// own window has none of them).
pub(crate) fn bank_bar(
    ui: &mut Ui,
    rect: Rect,
    view: &mut SoundboardView,
    pal: &Palette,
    compact: bool,
    edit: bool,
    out: &mut Vec<SbAction>,
) {
    let mut right = ui.new_child(
        UiBuilder::new()
            .id_salt("nv-soundboard-bar-right")
            .max_rect(rect)
            .layout(Layout::right_to_left(Align::Center)),
    );
    right.spacing_mut().item_spacing.x = space::XS;
    if kit::tool_button(&mut right, pal, Some(Icon::Stop), "Stop all", true, None)
        .on_hover_text(format!(
            "Stops every pad with a short fade ({} while a pad plays)",
            nv_keys::KeyCombo::plain(nv_keys::Key::Escape)
        ))
        .clicked()
    {
        out.push(SbAction::StopAll);
    }
    let shown = view.shown_bank().map(|b| (b.id.clone(), b.name.clone()));
    if edit {
        if kit::tool_button(
            &mut right,
            pal,
            Some(Icon::PopOut),
            "Pop out",
            !compact,
            None,
        )
        .on_hover_text("Opens the soundboard in a window of its own")
        .clicked()
        {
            view.popout = true;
        }
        let on = view.library.open;
        if kit::tool_button(
            &mut right,
            pal,
            Some(Icon::Folder),
            "Library",
            !compact,
            Some(on),
        )
        .on_hover_text("Every sound: search, hear, put on a pad, license and credits")
        .clicked()
        {
            view.library.open = !on;
            view.generate.open = false;
            if !on {
                out.push(SbAction::LibraryRefresh);
            }
        }
        if let Some((id, name)) = &shown {
            let confirming = view.confirm_delete.as_deref() == Some(id.as_str());
            let label = if confirming {
                "Delete now"
            } else {
                "Delete bank"
            };
            if kit::tool_button(
                &mut right,
                pal,
                Some(Icon::Delete),
                label,
                !compact || confirming,
                None,
            )
            .on_hover_text("Deletes the bank and its pads. The sound files stay on disk.")
            .clicked()
            {
                if confirming {
                    out.push(SbAction::DeleteBank(id.clone()));
                } else {
                    view.confirm_delete = Some(id.clone());
                }
            }
            if kit::tool_button(&mut right, pal, None, "Rename bank", !compact, None).clicked() {
                view.naming = Some(Naming::Rename {
                    bank_id: id.clone(),
                    text: name.clone(),
                });
            }
        }
    }
    let left_end = (right.min_rect().left() - space::MD).max(rect.left());
    let left_rect = Rect::from_min_max(rect.min, pos2(left_end, rect.bottom()));
    let mut left = ui.new_child(
        UiBuilder::new()
            .id_salt("nv-soundboard-bar-left")
            .max_rect(left_rect)
            .layout(Layout::left_to_right(Align::Center)),
    );
    left.set_clip_rect(left_rect.intersect(ui.clip_rect()));
    left.spacing_mut().item_spacing.x = space::XS;
    if let Some(n) = view.naming.clone() {
        naming(&mut left, view, pal, n, out);
        return;
    }
    let shown_id = shown.map(|s| s.0);
    for (i, b) in view.banks.clone().iter().enumerate() {
        let on = shown_id.as_deref() == Some(b.id.as_str());
        let text = if compact && !on {
            format!("{}", i + 1)
        } else {
            format!("{} {}", i + 1, b.name)
        };
        let name = format!("Bank {}, {}", i + 1, b.name);
        if bank_tab(&mut left, pal, &text, &name, on).clicked() && !on {
            out.push(SbAction::SelectBank(b.id.clone()));
        }
    }
    if edit {
        let full = view.banks.len() >= MAX_BANKS;
        let resp = left.add_enabled_ui(!full, |ui| {
            kit::tool_button(ui, pal, Some(Icon::Plus), "New bank", false, None)
        });
        let resp = resp
            .inner
            .on_disabled_hover_text("There are 8 banks, the most there can be");
        if resp.clicked() {
            view.naming = Some(Naming::New(String::new()));
        }
    }
}

/// A bank as a tab: its number and name, the accent line under the one shown.
pub(crate) fn bank_tab(
    ui: &mut Ui,
    pal: &Palette,
    text: &str,
    name: &str,
    on: bool,
) -> egui::Response {
    let font = look_pro::font(ui.ctx(), Weight::Medium, size::LABEL);
    let colour = if on { pal.text } else { pal.text_dim };
    let g = ui.painter().layout_no_wrap(text.to_owned(), font, colour);
    let (rect, resp) =
        ui.allocate_exact_size(vec2(g.size().x + 20.0, space::CONTROL), Sense::click());
    if ui.is_rect_visible(rect) {
        if on || resp.hovered() {
            ui.painter().rect_filled(
                rect,
                CornerRadius::same(RADIUS_SM),
                if on { pal.raised } else { pal.hover },
            );
        }
        ui.painter().galley(
            pos2(rect.left() + 10.0, rect.center().y - g.size().y / 2.0),
            g,
            colour,
        );
        if on {
            let line = Rect::from_min_max(
                pos2(rect.left() + 10.0, rect.bottom() - 2.0),
                pos2(rect.right() - 10.0, rect.bottom()),
            );
            ui.painter()
                .rect_filled(line, CornerRadius::same(1), pal.accent);
        }
    }
    widgets::focus_ring(ui, pal, rect, RADIUS_SM, &resp);
    resp.widget_info(|| WidgetInfo::selected(Role::Tab, true, on, name));
    resp
}

/// The bank name field for a new bank or a rename: Enter or "Save" sends it, Esc or "Cancel"
/// drops it.
fn naming(
    ui: &mut Ui,
    view: &mut SoundboardView,
    pal: &Palette,
    n: Naming,
    out: &mut Vec<SbAction>,
) {
    let mut text = match &n {
        Naming::New(t) => t.clone(),
        Naming::Rename { text, .. } => text.clone(),
    };
    let id = egui::Id::unique("nv-soundboard-bank-name");
    let te = ui.add(
        TextEdit::singleline(&mut text)
            .id(id)
            .hint_text("Bank name")
            .font(look_pro::font(ui.ctx(), Weight::Regular, size::LABEL))
            .desired_width(200.0),
    );
    ui.ctx()
        .accesskit_node_builder(te.id, |b| b.set_label("Bank name"));
    if !te.has_focus() && ui.memory(|m| m.focused().is_none()) {
        te.request_focus();
    }
    let enter = te.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
    let esc = ui.input(|i| i.key_pressed(Key::Escape));
    let save = kit::tool_button(ui, pal, None, "Save", true, None).clicked() || enter;
    let cancel = kit::tool_button(ui, pal, None, "Cancel", true, None).clicked() || esc;
    view.naming = Some(match &n {
        Naming::New(_) => Naming::New(text.clone()),
        Naming::Rename { bank_id, .. } => Naming::Rename {
            bank_id: bank_id.clone(),
            text: text.clone(),
        },
    });
    if cancel {
        view.naming = None;
    } else if save && !text.trim().is_empty() {
        view.naming = None;
        let name = text.trim().to_owned();
        out.push(match n {
            Naming::New(_) => SbAction::CreateBank(name),
            Naming::Rename { bank_id, .. } => SbAction::RenameBank { bank_id, name },
        });
    }
}

/// The soundboard's level, mute, duck and headphones only; whether it is on the recording; the
/// assistant switch with its line; what the assistant plays; why playback is off.
fn mix_strip(
    ui: &mut Ui,
    view: &mut SoundboardView,
    pal: &Palette,
    recording: bool,
    now: f64,
    out: &mut Vec<SbAction>,
) {
    ui.spacing_mut().item_spacing.y = space::SM;
    ui.horizontal(|ui| {
        ui.set_height(space::CONTROL);
        ui.spacing_mut().item_spacing.x = space::XS;
        level(ui, view, pal, 220.0, out);
        ui.add_space(space::SM);
        let st = &view.status;
        for (icon, name, on, change) in [
            (
                Icon::Mute,
                "Mute soundboard",
                st.mute,
                LevelChange {
                    mute: Some(!st.mute),
                    ..LevelChange::default()
                },
            ),
            (
                Icon::Loudness,
                "Duck",
                st.duck,
                LevelChange {
                    duck: Some(!st.duck),
                    ..LevelChange::default()
                },
            ),
            (
                Icon::Headphones,
                "Headphones only",
                st.cue_only,
                LevelChange {
                    cue_only: Some(!st.cue_only),
                    ..LevelChange::default()
                },
            ),
        ] {
            let tip = match name {
                "Duck" => "Lowers the whole soundboard by 12 dB. It does not follow your voice.",
                "Headphones only" => {
                    "Every pad plays in your headphones only, not on the recording"
                }
                _ => "Mutes the soundboard",
            };
            if kit::tool_button(
                ui,
                pal,
                Some(icon),
                name,
                ui.available_width() > 300.0,
                Some(on),
            )
            .on_hover_text(tip)
            .clicked()
            {
                out.push(SbAction::Level(change));
            }
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let st = &view.status;
            let small = look_pro::font(ui.ctx(), Weight::Regular, size::SMALL);
            if !st.available && view.loaded {
                let why = st.reason.clone().unwrap_or_else(|| "it failed".into());
                retry(ui, pal, &why, out);
            } else if recording && !st.recording_soundboard && !st.cue_only {
                ui.label(
                    RichText::new("This take has no soundboard track")
                        .font(small.clone())
                        .color(pal.text_dim),
                )
                .on_hover_text(
                    "Pads still go into the mix, but this take has no Soundboard.wav of its own. \
                     A take that starts while the soundboard is in use gets one.",
                );
            } else if st.recording_soundboard && !st.cue_only {
                ui.label(
                    RichText::new("On the recording")
                        .font(small.clone())
                        .color(pal.text_dim),
                )
                .on_hover_text(
                    "Pads go into the take as their own track (Soundboard.wav) and into the mix, \
                     with a marker for each.",
                );
            }
            let by_assistant: Vec<&str> = st
                .active_pads
                .iter()
                .filter(|v| v.by == StudioCaller::Agent && !view.ran_out(v, now))
                .map(|v| v.label.as_str())
                .collect();
            if !by_assistant.is_empty() {
                ui.label(
                    RichText::new(format!("Assistant plays {}", by_assistant.join(", ")))
                        .font(small)
                        .color(pal.text),
                );
            }
        });
    });
    ui.horizontal(|ui| {
        ui.set_height(space::CONTROL);
        let mut allow = view.status.allow_agent_soundboard;
        let (r, _) = ui.allocate_exact_size(widgets::SWITCH, Sense::hover());
        let id = ui.scope_id().with("nv-soundboard-allow-agent");
        let label = "Allow the assistant to trigger soundboard clips";
        if widgets::switch_at(ui, pal, r, id, label, &mut allow, view.loaded).changed() {
            out.push(SbAction::AllowAssistant(allow));
        }
        ui.label(
            RichText::new(label)
                .font(look_pro::font(ui.ctx(), Weight::Medium, size::LABEL))
                .color(pal.text),
        );
        let what = if allow {
            "On: it can play pads at any time; what it starts is marked Assistant."
        } else {
            "Off: it can't play pads while you record. It can always stop them."
        };
        ui.add(
            egui::Label::new(
                RichText::new(what)
                    .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                    .color(pal.text_dim),
            )
            .truncate(),
        )
        .on_hover_text(what);
    });
}

/// The soundboard level: a slider and its value. A drag shows here and goes out when it ends.
pub(crate) fn level(
    ui: &mut Ui,
    view: &mut SoundboardView,
    pal: &Palette,
    width: f32,
    out: &mut Vec<SbAction>,
) {
    let small = look_pro::font(ui.ctx(), Weight::Regular, size::SMALL);
    ui.label(RichText::new("Level").font(small).color(pal.text_dim));
    let mut g = view.status.gain_db;
    let range = widgets::Range {
        min: BUS_GAIN.0,
        max: BUS_GAIN.1,
        step: 0.5,
    };
    let resp = ui
        .allocate_ui(vec2(width, space::CONTROL), |ui| {
            widgets::well_slider(
                ui,
                pal,
                "Soundboard level",
                &mut g,
                range,
                !view.status.mute,
                view.loaded,
            )
        })
        .inner;
    if resp.changed() {
        view.status.gain_db = g;
    }
    if (resp.changed() && !resp.dragged()) || resp.drag_stopped() {
        out.push(SbAction::Level(LevelChange {
            gain_db: Some(view.status.gain_db),
            ..LevelChange::default()
        }));
    }
    look_pro::readout(
        ui,
        pal,
        f64::from(view.status.gain_db),
        look_pro::Unit::Db,
        size::LABEL,
        64.0,
    );
}

/// "Playback is off: why" and the "Try again" button (right to left: the button first).
pub(crate) fn retry(ui: &mut Ui, pal: &Palette, why: &str, out: &mut Vec<SbAction>) {
    if kit::tool_button(ui, pal, None, "Try again", true, None)
        .on_hover_text("Asks the service to switch the soundboard on again")
        .clicked()
    {
        out.push(SbAction::Retry);
    }
    ui.add(
        egui::Label::new(
            RichText::new(format!("Playback is off: {why}"))
                .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                .color(pal.warning),
        )
        .truncate(),
    )
    .on_hover_text(why);
}
