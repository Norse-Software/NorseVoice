//! Saved takes list drawer, `"Delete take…"` confirmation dialog, and `"Moved to Trash · Undo"`
//! state for Recording Studio (D17.39).
//!
//! * The `"Takes"` drawer lists all saved takes newest-first with name, duration, disk size, and
//!   `"Open"` / `"Delete take…"` actions.
//! * Clicking `"Delete take…"` (from the Tracks header for the open take, or from any item in the
//!   Takes list) opens a modal confirmation dialog showing the take's name, duration, and disk
//!   size, and disables deletion with a clear explanation while recording, paused, playing back,
//!   or exporting that take.
//! * Confirming moves the take folder to the freedesktop Trash (`StudioAction::TrashTake`) and
//!   surfaces `"Moved to Trash · Undo"` in the transport banner for [`UNDO_TRASH_SECS`] seconds
//!   (never requesting idle repaints).
//! * Only when the daemon reports Trash unavailable on that filesystem (`StudioTrashUnavailable`),
//!   the dialog clearly explains why and offers an explicit permanent-delete confirmation
//!   (`"Delete permanently"`, `StudioAction::TrashTakePermanent`).

use super::kit;
use super::state::{StudioAction, StudioView};
use crate::icons::Icon;
use crate::look::{self, Palette, RADIUS_CARD};
use crate::look_pro::{self, Weight, size, space};
use crate::models_ui::format_bytes;
use eframe::egui::{
    self, Align, Color32, CornerRadius, Frame, Id, Layout, Margin, RichText, Role, ScrollArea,
    Stroke, Ui, UiBuilder, vec2,
};
use nv_ipc::{ExportJobState, StudioTakeState, StudioTakeSummary};
use std::collections::HashMap;
use std::path::PathBuf;

/// How long `"Moved to Trash · Undo"` remains visible (checked on incoming frames; zero idle repaints).
pub const UNDO_TRASH_SECS: f64 = 10.0;

const MODAL_W: f32 = 440.0;

/// Transient state for the `"Delete take…"` modal dialog.
#[derive(Clone, Debug, PartialEq)]
pub struct DeleteTakeDialog {
    /// Take folder id.
    pub take_id: String,
    /// Display name.
    pub name: String,
    /// Duration in seconds.
    pub duration_secs: f64,
    /// Total size on disk in bytes.
    pub size_bytes: u64,
    /// Populated only when the service reports Trash is unavailable on this filesystem.
    pub trash_unavailable: Option<String>,
    /// Explicit user confirmation checkbox before enabling `"Delete permanently"`.
    pub confirm_permanent: bool,
    /// Error note if a delete attempt was refused while the dialog is open.
    pub error: Option<String>,
}

/// Notice displayed above the transport after a take is moved to Trash.
#[derive(Clone, Debug, PartialEq)]
pub struct TrashedBanner {
    /// Original take folder id.
    pub take_id: String,
    /// Human-readable take name.
    pub name: String,
    /// Path inside `<trash>/files/<entry>`, when known.
    pub trash_path: Option<PathBuf>,
    /// Trash entry name for exact restore.
    pub trash_entry: Option<String>,
    /// Egui frame time when the take was moved to Trash.
    pub at: f64,
}

/// Transient state for the `"Rename…"` dialog of the take menu.
#[derive(Clone, Debug, PartialEq)]
pub struct RenameTakeDialog {
    /// Take folder id (stays the same; only the display name changes).
    pub take_id: String,
    /// The name it has now.
    pub was: String,
    /// The name being typed.
    pub name: String,
}

/// The longest take name the service takes.
pub const MAX_TAKE_NAME: usize = 120;

impl RenameTakeDialog {
    /// Why the typed name cannot be used yet, or `None` when it can.
    pub fn problem(&self) -> Option<&'static str> {
        let n = self.name.trim();
        if n.is_empty() {
            Some("Type a name.")
        } else if n.chars().count() > MAX_TAKE_NAME {
            Some("A take name can be at most 120 characters.")
        } else if n.chars().any(char::is_control) {
            Some("A take name cannot hold tabs or line breaks.")
        } else {
            None
        }
    }
}

/// Window-local state for the Takes drawer, delete dialog, and Trash undo banner.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TakesUi {
    /// Active `"Delete take…"` confirmation dialog, if open.
    pub confirm: Option<DeleteTakeDialog>,
    /// Active `"Rename…"` dialog, if open.
    pub rename: Option<RenameTakeDialog>,
    /// Recently trashed take notice shown in the transport banner.
    pub trashed: Option<TrashedBanner>,
}

impl TakesUi {
    /// Opens the `"Delete take…"` confirmation modal for `summary`.
    pub fn open_confirm(&mut self, summary: &StudioTakeSummary) {
        self.confirm = Some(DeleteTakeDialog {
            take_id: summary.id.clone(),
            name: summary.name.clone(),
            duration_secs: summary.duration_secs,
            size_bytes: summary.size_bytes,
            trash_unavailable: None,
            confirm_permanent: false,
            error: None,
        });
    }

    /// Opens the `"Rename…"` dialog for `summary`, with its name ready to change.
    pub fn open_rename(&mut self, summary: &StudioTakeSummary) {
        self.rename = Some(RenameTakeDialog {
            take_id: summary.id.clone(),
            was: summary.name.clone(),
            name: summary.name.clone(),
        });
    }

    /// Expires `"Moved to Trash · Undo"` once [`UNDO_TRASH_SECS`] has elapsed (never requests
    /// repaints).
    pub fn expire(&mut self, now: f64) {
        if let Some(t) = &self.trashed
            && now - t.at >= UNDO_TRASH_SECS
        {
            self.trashed = None;
        }
    }
}

/// Returns a plain-English reason if `take_id` cannot be deleted right now, or `None` when safe.
pub fn block_reason(view: &StudioView, take_id: &str) -> Option<&'static str> {
    if view.is_live() {
        return Some("Stop recording first before deleting a take.");
    }
    if view.is_playing_take(take_id) {
        return Some("Stop playback first before deleting this take.");
    }
    if view.exports.iter().any(|j| {
        j.take == take_id && matches!(j.state, ExportJobState::Queued | ExportJobState::Running)
    }) {
        return Some("Wait for the running export on this take to finish before deleting it.");
    }
    None
}

/// Draws the `"Takes"` drawer body: saved takes newest-first, with name, length, disk size, and
/// `"Delete take…"` per item.
pub fn show(ui: &mut Ui, view: &mut StudioView, pal: &Palette, actions: &mut Vec<StudioAction>) {
    ui.horizontal(|ui| {
        let count_text = match view.takes.len() {
            0 => "No saved takes".to_owned(),
            1 => "1 saved take".to_owned(),
            n => format!("{n} saved takes"),
        };
        kit::placeholder(ui, pal, &count_text);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if look::tool_button_named(ui, pal, "Refresh", "Refresh takes list", true).clicked() {
                actions.push(StudioAction::Refresh);
            }
        });
    });
    ui.add_space(space::SM);

    if view.takes.is_empty() {
        kit::empty_state(
            ui,
            pal,
            "No takes yet",
            "Press Record at the bottom to capture your first take.",
        );
        return;
    }

    let takes = view.takes.clone();
    let shown_id = view.shown_take().map(str::to_owned);
    let live = view.is_live();
    let mut name_counts: HashMap<&str, usize> = HashMap::with_capacity(takes.len());
    for t in &takes {
        *name_counts.entry(t.name.as_str()).or_insert(0) += 1;
    }

    ScrollArea::vertical()
        .id_salt("studio-takes-list")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = space::SM;
            for t in &takes {
                let is_open = shown_id.as_deref() == Some(t.id.as_str());
                let dup_name = name_counts.get(t.name.as_str()).copied().unwrap_or(0) > 1;
                let suffix = if dup_name {
                    format!(" ({})", t.id)
                } else {
                    String::new()
                };
                let open_label = format!("Open take \u{201c}{}\u{201d}{suffix}", t.name);
                let recover_label = format!("Recover take \u{201c}{}\u{201d}{suffix}", t.name);
                let delete_label =
                    format!("Delete take \u{201c}{}\u{201d}{suffix}\u{2026}", t.name);

                let stroke = if is_open {
                    Stroke::new(1.0, pal.accent)
                } else {
                    Stroke::new(1.0, pal.hairline)
                };
                Frame::new()
                    .fill(pal.raised)
                    .stroke(stroke)
                    .corner_radius(CornerRadius::same(RADIUS_CARD))
                    .inner_margin(Margin::symmetric(10, 7))
                    .show(ui, |ui| {
                        ui.allocate_ui_with_layout(
                            vec2(ui.available_width(), space::CONTROL),
                            Layout::right_to_left(Align::Center),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = space::XS;
                                if is_open {
                                    badge(ui, "Open", pal.card, pal.accent, pal.accent);
                                } else if t.state == StudioTakeState::Recording {
                                    badge(ui, "Unfinished", pal.card, pal.warning, pal.warning);
                                } else if t.state == StudioTakeState::Recovered {
                                    badge(ui, "Recovered", pal.card, pal.hairline, pal.text_dim);
                                }
                                ui.label(
                                    RichText::new(started_display(&t.started_iso))
                                        .font(look_pro::font(
                                            ui.ctx(),
                                            Weight::Regular,
                                            size::SMALL,
                                        ))
                                        .color(pal.text_dim),
                                );
                                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&t.name)
                                                .font(look_pro::font(
                                                    ui.ctx(),
                                                    Weight::SemiBold,
                                                    size::LABEL,
                                                ))
                                                .color(pal.text),
                                        )
                                        .truncate(),
                                    );
                                });
                            },
                        );
                        ui.add_space(space::XS);
                        let meta = format!(
                            "{}  \u{00b7}  {}",
                            look_pro::duration(t.duration_secs),
                            format_bytes(t.size_bytes),
                        );
                        ui.allocate_ui_with_layout(
                            vec2(ui.available_width(), space::CONTROL),
                            Layout::right_to_left(Align::Center),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = space::XS;
                                let del_resp = look::action_icon_button(
                                    ui,
                                    pal,
                                    Some(Icon::Delete),
                                    Some("Delete\u{2026}"),
                                    &delete_label,
                                    true,
                                )
                                .on_hover_text("Delete take\u{2026}");
                                if del_resp.has_focus() {
                                    del_resp.scroll_to_me(None);
                                }
                                if del_resp.clicked() {
                                    view.takes_ui.open_confirm(t);
                                }
                                if t.state == StudioTakeState::Recording && !live {
                                    let rec_resp = look::action_button_named(
                                        ui,
                                        pal,
                                        "Recover",
                                        &recover_label,
                                    );
                                    if rec_resp.has_focus() {
                                        rec_resp.scroll_to_me(None);
                                    }
                                    if rec_resp.clicked() {
                                        actions.push(StudioAction::RecoverTake(t.id.clone()));
                                    }
                                }
                                if !is_open {
                                    let open_resp =
                                        look::action_button_named(ui, pal, "Open", &open_label);
                                    if open_resp.has_focus() {
                                        open_resp.scroll_to_me(None);
                                    }
                                    if open_resp.clicked() {
                                        actions.push(StudioAction::OpenTake(t.id.clone()));
                                    }
                                }
                                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(meta)
                                                .font(look_pro::font(
                                                    ui.ctx(),
                                                    Weight::Regular,
                                                    size::SMALL,
                                                ))
                                                .color(pal.text_dim),
                                        )
                                        .truncate(),
                                    );
                                });
                            },
                        );
                    });
            }
        });
}

/// Draws the `"Delete take…"` modal confirmation dialog when `view.takes_ui.confirm` is `Some`.
pub fn confirm_dialog(
    ctx: &egui::Context,
    view: &mut StudioView,
    pal: &Palette,
    actions: &mut Vec<StudioAction>,
) {
    let Some(mut dialog) = view.takes_ui.confirm.clone() else {
        return;
    };
    let blocked = block_reason(view, &dialog.take_id);
    let width = MODAL_W.min((ctx.content_rect().width() - 48.0).max(260.0));
    let mut close = false;

    let modal = egui::Modal::new(Id::unique("studio-delete-take")).show(ctx, |ui| {
        ui.set_width(width);
        ui.scope_builder(
            UiBuilder::new()
                .accessibility_role(Role::Group)
                .accessibility_label("Delete take"),
            |ui| {
                // Cancel and the main button only, nothing in the head (ux.md F15).
                look_pro::region_heading(ui, pal, "Delete take");
                ui.add_space(space::SM);

                // Take details card: name, length, size on disk.
                Frame::new()
                    .fill(pal.raised)
                    .stroke(Stroke::new(1.0, pal.hairline))
                    .corner_radius(CornerRadius::same(RADIUS_CARD))
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.label(
                            RichText::new(&dialog.name)
                                .font(look_pro::font(ui.ctx(), Weight::SemiBold, size::TITLE))
                                .color(pal.text),
                        );
                        ui.add_space(space::XS);
                        let details = format!(
                            "Length {}  \u{00b7}  Size on disk {}",
                            look_pro::duration(dialog.duration_secs),
                            format_bytes(dialog.size_bytes),
                        );
                        ui.label(
                            RichText::new(details)
                                .font(look_pro::font(ui.ctx(), Weight::Regular, size::LABEL))
                                .color(pal.text_dim),
                        );
                    });
                ui.add_space(space::MD);

                if let Some(why) = blocked {
                    notice_box(ui, pal, pal.warning, why);
                    ui.add_space(space::MD);
                } else if let Some(ref reason) = dialog.trash_unavailable {
                    notice_box(
                        ui,
                        pal,
                        pal.danger,
                        &format!(
                            "There is no Trash available on this filesystem, so this take cannot \
                             be moved to Trash or undone. ({reason})"
                        ),
                    );
                    ui.add_space(space::SM);
                    ui.checkbox(
                        &mut dialog.confirm_permanent,
                        "I understand this permanently deletes the take and cannot be undone.",
                    );
                    ui.add_space(space::MD);
                } else {
                    ui.label(
                        RichText::new(
                            "Moves this take folder to Trash. You can undo from the status bar \
                             for a few seconds afterwards.",
                        )
                        .font(look_pro::font(ui.ctx(), Weight::Regular, size::LABEL))
                        .color(pal.text_dim),
                    );
                    ui.add_space(space::MD);
                }

                if let Some(ref err) = dialog.error {
                    notice_box(ui, pal, pal.danger, err);
                    ui.add_space(space::MD);
                }

                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = space::SM;
                        if dialog.trash_unavailable.is_some() {
                            let can_perm = blocked.is_none() && dialog.confirm_permanent;
                            if ui
                                .add_enabled(
                                    can_perm,
                                    look::primary_button_with_fill(
                                        pal,
                                        "Delete permanently",
                                        pal.danger,
                                    ),
                                )
                                .clicked()
                            {
                                dialog.error = None;
                                actions
                                    .push(StudioAction::TrashTakePermanent(dialog.take_id.clone()));
                            }
                        } else if ui
                            .add_enabled(
                                blocked.is_none(),
                                look::primary_button(pal, "Move to Trash"),
                            )
                            .clicked()
                        {
                            dialog.error = None;
                            actions.push(StudioAction::TrashTake(dialog.take_id.clone()));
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
        view.takes_ui.confirm = None;
    } else {
        view.takes_ui.confirm = Some(dialog);
    }
}

/// Draws the take menu's `"Rename…"` dialog when `view.takes_ui.rename` is `Some`. Only the
/// take's display name changes; its folder, files and edits stay as they are.
pub fn rename_dialog(
    ctx: &egui::Context,
    view: &mut StudioView,
    pal: &Palette,
    actions: &mut Vec<StudioAction>,
) {
    let Some(mut dialog) = view.takes_ui.rename.clone() else {
        return;
    };
    let blocked = view.is_live() && view.status.take_id.as_deref() == Some(&dialog.take_id);
    let width = MODAL_W.min((ctx.content_rect().width() - 48.0).max(260.0));
    let mut close = false;
    let modal = egui::Modal::new(Id::unique("studio-rename-take")).show(ctx, |ui| {
        ui.set_width(width);
        ui.scope_builder(
            UiBuilder::new()
                .accessibility_role(Role::Group)
                .accessibility_label("Rename take"),
            |ui| {
                look_pro::region_heading(ui, pal, "Rename take");
                ui.add_space(space::SM);
                let label = ui.label(
                    RichText::new("Take name")
                        .font(look_pro::font(ui.ctx(), Weight::Medium, size::LABEL))
                        .color(pal.text_dim),
                );
                let field = ui
                    .add(
                        egui::TextEdit::singleline(&mut dialog.name)
                            .desired_width(f32::INFINITY)
                            .char_limit(MAX_TAKE_NAME)
                            .hint_text(dialog.was.as_str()),
                    )
                    .labelled_by(label.id);
                if !field.has_focus() && !field.lost_focus() && ui.memory(|m| m.focused().is_none())
                {
                    field.request_focus();
                }
                ui.add_space(space::XS);
                ui.label(
                    RichText::new(
                        "Only the name changes. The folder and the files stay as they are.",
                    )
                    .font(look_pro::font(ui.ctx(), Weight::Regular, size::LABEL))
                    .color(pal.text_dim),
                );
                ui.add_space(space::MD);
                let problem = if blocked {
                    Some("Stop the recording first.")
                } else {
                    dialog.problem()
                };
                if let Some(why) = problem.filter(|_| blocked || !dialog.name.trim().is_empty()) {
                    notice_box(ui, pal, pal.warning, why);
                    ui.add_space(space::MD);
                }
                let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = space::SM;
                        let unchanged = dialog.name.trim() == dialog.was.trim();
                        let ok = problem.is_none() && !unchanged;
                        let clicked = ui
                            .add_enabled(ok, look::primary_button(pal, "Rename"))
                            .clicked();
                        if ok && (clicked || enter) {
                            actions.push(StudioAction::EditCmd(super::edit::EditCmd::RenameTake {
                                take: dialog.take_id.clone(),
                                name: dialog.name.trim().to_owned(),
                            }));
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
        view.takes_ui.rename = None;
    } else {
        view.takes_ui.rename = Some(dialog);
    }
}

fn badge(ui: &mut Ui, label: &str, fill: Color32, border: Color32, text_color: Color32) {
    Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.label(
                RichText::new(label)
                    .font(look_pro::font(ui.ctx(), Weight::SemiBold, size::SMALL))
                    .color(text_color),
            );
        });
}

pub(super) fn notice_box(ui: &mut Ui, pal: &Palette, accent: Color32, text: &str) {
    Frame::new()
        .fill(pal.raised)
        .stroke(Stroke::new(1.0, accent))
        .corner_radius(CornerRadius::same(RADIUS_CARD))
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(
                RichText::new(text)
                    .font(look_pro::font(ui.ctx(), Weight::Regular, size::LABEL))
                    .color(pal.text),
            );
        });
}

fn started_display(iso: &str) -> &str {
    iso.split('T').next().unwrap_or(iso)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dialog(name: &str) -> RenameTakeDialog {
        RenameTakeDialog {
            take_id: "t1".into(),
            was: "Episode 1".into(),
            name: name.into(),
        }
    }

    #[test]
    fn a_new_take_name_is_checked_like_the_service_does() {
        assert_eq!(dialog("Episode 2").problem(), None);
        assert_eq!(dialog("   ").problem(), Some("Type a name."));
        assert!(dialog(&"x".repeat(121)).problem().is_some());
        assert!(dialog("a\tb").problem().is_some());
        assert_eq!(dialog(&"x".repeat(120)).problem(), None);
    }
}
