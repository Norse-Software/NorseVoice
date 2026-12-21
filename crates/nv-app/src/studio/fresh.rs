//! "New recording" and "Clear…" in the Tracks heading (D17.47, D17.39).
//!
//! * **New recording** puts the shown take away and leaves an empty studio, ready for Record.
//!   With a take shown it asks first: keep it (and give it a name there and then, the same
//!   rename as the take menu), delete it (to Trash, with the transport's Undo), or cancel.
//!   Nothing is made on disk until Record is pressed: the service starts a new take then, as it
//!   always does. The script and the teleprompter stay as they are. Ctrl+N by default.
//! * **Clear…** is a menu over the existing cuts: the selection, everything before or after the
//!   playhead, or everything. All of it is a cut in the edit list: nothing is deleted from disk,
//!   and Undo, History or Original bring it back. Off while a take is open.

use super::edit::EditCmd;
use super::state::{StudioAction, StudioView};
use super::takes::{self, MAX_TAKE_NAME, RenameTakeDialog};
use super::{Sheet, keymap, kit};
use crate::icons::Icon;
use crate::look::{self, Palette, RADIUS_CARD};
use crate::look_pro::{self, Weight, size, space};
use crate::models_ui::format_bytes;
use eframe::egui::{
    self, Align, CornerRadius, Frame, Id, Layout, Margin, RichText, Role, Stroke, Ui, UiBuilder,
    vec2,
};
use nv_ipc::Request;
use nv_keys::Action as KeyAction;

const MODAL_W: f32 = 460.0;
/// A take name longer than this is shortened on the Keep button.
const KEEP_NAME_CHARS: usize = 28;

/// The "New recording" dialog: the take that is shown, and the name it keeps.
#[derive(Clone, Debug, PartialEq)]
pub struct NewRecordingDialog {
    /// Take id.
    pub take_id: String,
    /// The take's name now.
    pub was: String,
    /// The name it keeps (typed in the dialog).
    pub name: String,
    /// Length in seconds.
    pub duration_secs: f64,
    /// Size on disk in bytes.
    pub size_bytes: u64,
}

impl NewRecordingDialog {
    /// Why the typed name cannot be kept, or `None` (the rename dialog's own check).
    pub fn problem(&self) -> Option<&'static str> {
        RenameTakeDialog {
            take_id: self.take_id.clone(),
            was: self.was.clone(),
            name: self.name.clone(),
        }
        .problem()
    }

    /// The new name, when the person changed it.
    pub fn renamed(&self) -> Option<String> {
        let n = self.name.trim();
        (n != self.was.trim() && self.problem().is_none()).then(|| n.to_owned())
    }
}

/// What only this window knows about "New recording".
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FreshUi {
    /// The studio is empty on purpose ("New recording"): no take is shown or opened by itself
    /// until Record is pressed or a take is opened.
    pub blank: bool,
    /// The dialog, while it is open.
    pub dialog: Option<NewRecordingDialog>,
}

/// Why "New recording" cannot be used now, or `None`.
pub fn new_blocked(view: &StudioView) -> Option<&'static str> {
    view.is_live()
        .then_some("Stop the recording first. Then start a new one.")
}

/// "New recording" was pressed: ask about the shown take, or empty the studio when none is.
pub(super) fn ask(view: &mut StudioView) -> Vec<Request> {
    if new_blocked(view).is_some() {
        return Vec::new();
    }
    let Some(t) = view.take.as_ref() else {
        return view.close_take();
    };
    let s = &t.summary;
    view.fresh.dialog = Some(NewRecordingDialog {
        take_id: s.id.clone(),
        was: s.name.clone(),
        name: s.name.clone(),
        duration_secs: s.duration_secs,
        size_bytes: s.size_bytes,
    });
    Vec::new()
}

/// Why nothing can be cleared now, or `None`.
pub fn clear_blocked(view: &StudioView) -> Option<&'static str> {
    if view.is_live() {
        Some("Stop the recording first. Clear works on a stopped take.")
    } else if view.take.is_none() {
        Some("Nothing to clear. Record or open a take first.")
    } else {
        None
    }
}

/// The Tracks heading's own buttons, drawn right to left: "Clear…", then "New recording"
/// (so it reads New recording, Clear… from the left), and "Takes…" while the studio is empty.
pub fn heading(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    compact: bool,
    actions: &mut Vec<StudioAction>,
) {
    let text = !compact;
    clear_button(ui, view, pal, text, actions);

    let blocked = new_blocked(view);
    let tip = format!(
        "Put this take away and start an empty studio, ready for Record{}",
        keymap::hint_paren(view, KeyAction::TransportNewRecording)
    );
    let resp = look::tool_button_in(
        ui,
        pal,
        Some(Icon::Plus),
        text.then_some("New recording"),
        "New recording",
        None,
        blocked.is_none(),
        kit::HEADER,
    );
    let resp = match blocked {
        Some(why) => resp.on_disabled_hover_text(why),
        None => resp.on_hover_text(tip),
    };
    if resp.clicked() {
        actions.push(StudioAction::NewRecording);
    }

    // With no take shown the take menu is not there: the saved takes stay one click away.
    if view.take.is_none() && !view.takes.is_empty() {
        let open = view.sheet == Some(Sheet::Takes);
        if kit::tool_button(ui, pal, None, "Takes\u{2026}", true, Some(open))
            .on_hover_text("Browse and open saved takes")
            .clicked()
        {
            view.sheet = if open { None } else { Some(Sheet::Takes) };
        }
    }
}

/// "Clear…": a menu of the ways to clear, each with a line that says what it does (or why not).
fn clear_button(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    text: bool,
    actions: &mut Vec<StudioAction>,
) {
    let blocked = clear_blocked(view);
    let resp = look::tool_button_in(
        ui,
        pal,
        Some(Icon::Scissors),
        text.then_some("Clear\u{2026}"),
        "Clear\u{2026}",
        None,
        blocked.is_none(),
        kit::HEADER,
    );
    let resp = match blocked {
        Some(why) => resp.on_disabled_hover_text(why),
        None => resp.on_hover_text(
            "Clear the selection, before or after the playhead, or everything. It can be undone.",
        ),
    };
    if blocked.is_some() {
        return;
    }
    egui::Popup::menu(&resp).show(|ui| {
        ui.set_min_width(300.0);
        ui.set_max_width(340.0);
        let (none_before, none_after, none_at_all) = super::edit::heard_around_playhead(view);
        let keys = |a: KeyAction| keymap::hint_paren(view, a);
        let items = [
            (
                "Clear selection",
                Icon::Scissors,
                view.selection
                    .is_none()
                    .then_some("Drag across the tracks to select a stretch first."),
                format!(
                    "Cuts the selected stretch out of every track{}.",
                    keys(KeyAction::EditCut)
                ),
                EditCmd::CutAll,
            ),
            (
                "Clear before playhead",
                Icon::GoStart,
                none_before.then_some("Nothing is left before the playhead."),
                format!(
                    "Cuts everything from the start up to the playhead{}.",
                    keys(KeyAction::EditCutBeforePlayhead)
                ),
                EditCmd::CutBeforePlayhead,
            ),
            (
                "Clear after playhead",
                Icon::GoEnd,
                none_after.then_some("Nothing is left after the playhead."),
                format!(
                    "Cuts everything from the playhead to the end{}.",
                    keys(KeyAction::EditCutAfterPlayhead)
                ),
                EditCmd::CutAfterPlayhead,
            ),
            (
                "Clear everything",
                Icon::Delete,
                none_at_all.then_some("Everything is cleared already."),
                "Cuts the whole take, so Edited is empty. The take itself stays in Takes."
                    .to_owned(),
                EditCmd::ClearAll,
            ),
        ];
        for (label, icon, off, what, cmd) in items {
            let r = look::tool_button_in(
                ui,
                pal,
                Some(icon),
                Some(label),
                label,
                None,
                off.is_none(),
                kit::HEADER,
            );
            let r = match off {
                Some(why) => r.on_disabled_hover_text(why),
                None => r.on_hover_text(what.as_str()),
            };
            ui.add(
                egui::Label::new(
                    RichText::new(off.unwrap_or(what.as_str()))
                        .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                        .color(pal.text_dim),
                )
                .wrap(),
            );
            ui.add_space(space::XS);
            if r.clicked() {
                actions.push(StudioAction::EditCmd(cmd));
                ui.close();
            }
        }
        ui.separator();
        ui.add(
            egui::Label::new(
                RichText::new(format!(
                    "Nothing is deleted from disk. Undo{}, History or Original bring it back. \
                     To start over with an empty studio, use New recording.",
                    keys(KeyAction::EditUndo)
                ))
                .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                .color(pal.text_dim),
            )
            .wrap(),
        );
    });
}

/// The Keep button's words: `Keep "name"`, shortened when the name is long.
pub fn keep_label(name: &str) -> String {
    let name = name.trim();
    if name.chars().count() > KEEP_NAME_CHARS {
        let short: String = name.chars().take(KEEP_NAME_CHARS - 1).collect();
        format!("Keep \u{201c}{}\u{2026}\u{201d}", short.trim_end())
    } else {
        format!("Keep \u{201c}{name}\u{201d}")
    }
}

/// The "New recording" dialog, while `view.fresh.dialog` is `Some`.
pub fn dialog(
    ctx: &egui::Context,
    view: &mut StudioView,
    pal: &Palette,
    actions: &mut Vec<StudioAction>,
) {
    let Some(mut d) = view.fresh.dialog.clone() else {
        return;
    };
    let delete_blocked = takes::block_reason(view, &d.take_id);
    let width = MODAL_W.min((ctx.content_rect().width() - 48.0).max(260.0));
    let mut close = false;
    let modal = egui::Modal::new(Id::unique("studio-new-recording")).show(ctx, |ui| {
        ui.set_width(width);
        ui.scope_builder(
            UiBuilder::new()
                .accessibility_role(Role::Group)
                .accessibility_label("New recording"),
            |ui| {
                look_pro::region_heading(ui, pal, "New recording");
                ui.add_space(space::SM);
                ui.label(
                    RichText::new(
                        "The take that is open is saved. Keep it, or move it to Trash? \
                         The script and the teleprompter stay as they are.",
                    )
                    .font(look_pro::font(ui.ctx(), Weight::Regular, size::LABEL))
                    .color(pal.text_dim),
                );
                ui.add_space(space::SM);
                Frame::new()
                    .fill(pal.raised)
                    .stroke(Stroke::new(1.0, pal.hairline))
                    .corner_radius(CornerRadius::same(RADIUS_CARD))
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        let label = ui.label(
                            RichText::new("Keep it as")
                                .font(look_pro::font(ui.ctx(), Weight::Medium, size::LABEL))
                                .color(pal.text_dim),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut d.name)
                                .desired_width(f32::INFINITY)
                                .char_limit(MAX_TAKE_NAME)
                                .hint_text(d.was.as_str()),
                        )
                        .labelled_by(label.id);
                        ui.add_space(space::XS);
                        ui.label(
                            RichText::new(format!(
                                "Length {}  \u{00b7}  Size on disk {}",
                                look_pro::duration(d.duration_secs),
                                format_bytes(d.size_bytes),
                            ))
                            .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                            .color(pal.text_dim),
                        );
                    });
                ui.add_space(space::MD);
                let problem = d.problem().filter(|_| !d.name.trim().is_empty());
                if let Some(why) = problem {
                    takes::notice_box(ui, pal, pal.warning, why);
                    ui.add_space(space::MD);
                }
                let note = delete_blocked.unwrap_or(
                    "Delete it moves the take to Trash. Undo in the transport brings it back \
                     for a while.",
                );
                ui.label(
                    RichText::new(note)
                        .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                        .color(if delete_blocked.is_some() {
                            pal.warning
                        } else {
                            pal.text_dim
                        }),
                );
                ui.add_space(space::MD);
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = space::SM;
                        let keep_text = keep_label(if d.name.trim().is_empty() {
                            &d.was
                        } else {
                            &d.name
                        });
                        let can_keep = d.problem().is_none() || d.name.trim().is_empty();
                        if ui
                            .add_enabled(can_keep, look::primary_button(pal, &keep_text))
                            .clicked()
                        {
                            if let Some(name) = d.renamed() {
                                actions.push(StudioAction::EditCmd(EditCmd::RenameTake {
                                    take: d.take_id.clone(),
                                    name,
                                }));
                            }
                            actions.push(StudioAction::CloseTake);
                            close = true;
                        }
                        let del = look::action_button_enabled(
                            ui,
                            pal,
                            "Delete it",
                            "Delete it",
                            delete_blocked.is_none(),
                        );
                        let del = match delete_blocked {
                            Some(why) => del.on_disabled_hover_text(why),
                            None => {
                                del.on_hover_text("Move this take to Trash; Undo brings it back")
                            }
                        };
                        if del.clicked() {
                            actions.push(StudioAction::CloseTake);
                            actions.push(StudioAction::TrashTake(d.take_id.clone()));
                            close = true;
                        }
                        if look::action_button(ui, pal, "Cancel").clicked() {
                            close = true;
                        }
                    });
                });
                ui.allocate_space(vec2(width, 0.0));
            },
        );
    });
    if close || modal.should_close() {
        view.fresh.dialog = None;
    } else {
        view.fresh.dialog = Some(d);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dialog(name: &str) -> NewRecordingDialog {
        NewRecordingDialog {
            take_id: "t1".into(),
            was: "Episode 1".into(),
            name: name.into(),
            duration_secs: 1.0,
            size_bytes: 1,
        }
    }

    #[test]
    fn the_keep_button_names_the_take_and_shortens_long_names() {
        assert_eq!(keep_label("Episode 1"), "Keep \u{201c}Episode 1\u{201d}");
        let long = keep_label(&"x".repeat(60));
        assert!(long.ends_with("\u{2026}\u{201d}"), "{long}");
        assert!(long.chars().count() < 40, "{long}");
    }

    #[test]
    fn only_a_changed_valid_name_is_a_rename() {
        assert_eq!(dialog("Episode 1").renamed(), None);
        assert_eq!(dialog("  Episode 1 ").renamed(), None);
        assert_eq!(dialog("Intro").renamed().as_deref(), Some("Intro"));
        assert_eq!(dialog("a\tb").renamed(), None);
        assert!(dialog("a\tb").problem().is_some());
    }
}
