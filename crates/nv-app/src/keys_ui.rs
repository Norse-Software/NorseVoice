//! The key editor (S4, D17.27, D17.29; research 05, 4.8): every Recording studio action with its
//! keys, grouped and searchable; "Press a key" (with modifiers, Esc cancels), conflicts per state
//! with the clashing action and a way to settle them, reserved keys refused with the reason, the
//! keymaps "Norse Voice" and "Like a DAW", "Reset all" with Undo, import and export of the key
//! file, and a hint for foot pedals.
//!
//! It is a dialog over the window, opened from Settings (and from the studio with
//! `StudioAction::OpenKeys`). Its state lives in [`crate::studio::keymap::Keys`] next to the
//! keymap. Every change is saved to `keys.toml` at once; the window uses the new keys from the
//! next key press. Nothing here asks for a repaint: the dialog sits still until the next input.
//!
//! Actions the command line can reach show their command, so a desktop shortcut can run it from
//! anywhere (Wayland lets no program read keys globally; D17.29).

use crate::filebrowser::{FileBrowser, Mode, Outcome};
use crate::icons::Icon;
use crate::look::{self, Palette, RADIUS_SM, RADIUS_XL};
use crate::look_pro::{self, Weight, size, space};
use crate::studio::keymap::{self, Keys};
use crate::widgets::focus_ring;
use eframe::egui::{
    self, Align, Align2, Context, CornerRadius, Event, Frame, Id, Key, Layout, Margin, Modal,
    Response, RichText, Role, ScrollArea, Sense, Stroke, StrokeKind, TextEdit, Ui, UiBuilder,
    WidgetInfo, pos2, vec2,
};
use nv_keys::{Action, ActionGroup, Collision, ImportResult, KeyCombo, KeyStore, Keymap, Preset};
use std::path::PathBuf;

/// The dialog's widest.
const WIDTH: f32 = 820.0;
/// Space between the dialog and the window's edge.
const EDGE: f32 = 16.0;
/// A key chip's height.
const CHIP: f32 = 24.0;
/// How many changes an import preview lists before "and N more".
const PREVIEW_LINES: usize = 6;

/// Waiting for a key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Capture {
    /// For this action.
    pub(crate) action: Action,
    /// The key it replaces ("Change"), or `None` to add one.
    pub(crate) replaces: Option<KeyCombo>,
    /// Why the last key pressed was refused.
    pub(crate) refused: Option<String>,
}

/// A key that already means something else in the same state, waiting for a decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Clash {
    /// The action that wants the key.
    pub(crate) action: Action,
    /// The key.
    pub(crate) key: KeyCombo,
    /// The key it replaces, for "Change".
    pub(crate) replaces: Option<KeyCombo>,
    /// The actions it clashes with, and in which states (twins that do the same are left out).
    pub(crate) conflicts: Vec<Collision>,
}

/// One line about what the last step did, or why it could not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Note {
    pub(crate) text: String,
    pub(crate) warn: bool,
}

/// What "Undo" brings back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Undo {
    /// What happened ("Keys reset.").
    pub(crate) text: String,
    /// The keys before.
    pub(crate) map: Keymap,
}

/// A key file read for import and not used yet: what it would change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Import {
    pub(crate) name: String,
    pub(crate) result: ImportResult,
}

/// What the file chooser is open for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum For {
    Import,
    Export,
}

/// The file chooser, while it is open. It holds threads and channels, so a copy of the editor
/// (the view is `Clone`) starts without one.
#[derive(Default)]
struct Browser(Option<(For, FileBrowser)>);

impl Clone for Browser {
    fn clone(&self) -> Self {
        Browser(None)
    }
}

impl std::fmt::Debug for Browser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self.0 {
            Some((For::Import, _)) => "Browser(import)",
            Some((For::Export, _)) => "Browser(export)",
            None => "Browser(closed)",
        })
    }
}

/// The editor's state: open or not, the search, and the one thing it is waiting for.
#[derive(Clone, Debug, Default)]
pub struct Editor {
    pub(crate) open: bool,
    pub(crate) search: String,
    pub(crate) capture: Option<Capture>,
    pub(crate) clash: Option<Clash>,
    /// The key chip that was clicked: Change and Remove show beside it.
    pub(crate) chip: Option<(Action, KeyCombo)>,
    pub(crate) note: Option<Note>,
    pub(crate) undo: Option<Undo>,
    pub(crate) import: Option<Import>,
    browser: Browser,
    /// Put the keyboard in the search field on the next frame (`/`).
    focus_search: bool,
}

impl Editor {
    /// The dialog is shown.
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Opens the dialog, fresh.
    pub fn open(&mut self) {
        *self = Editor {
            open: true,
            search: std::mem::take(&mut self.search),
            ..Editor::default()
        };
    }

    /// Closes it and drops whatever it was waiting for.
    pub fn close(&mut self) {
        *self = Editor {
            search: std::mem::take(&mut self.search),
            ..Editor::default()
        };
    }

    /// Nothing is waiting for a decision.
    fn calm(&self) -> bool {
        self.capture.is_none() && self.clash.is_none() && self.import.is_none()
    }
}

// ---- what the editor does (no drawing, so the tests can call it) ------------------------------

/// A key as it is shown: `Page Down`, `Esc`.
pub(crate) fn shown(combo: KeyCombo) -> String {
    combo
        .to_string()
        .replace("PageDown", "Page Down")
        .replace("PageUp", "Page Up")
        .replace("Escape", "Esc")
}

/// "Press a key" for `action` (to add a key, or to replace `replaces`).
pub(crate) fn start_capture(keys: &mut Keys, action: Action, replaces: Option<KeyCombo>) {
    let e = &mut keys.editor;
    e.clash = None;
    e.chip = None;
    e.note = None;
    e.capture = Some(Capture {
        action,
        replaces,
        refused: None,
    });
}

/// The key pressed while capturing: refused (and still waiting), a clash to decide, or bound.
pub(crate) fn press(keys: &mut Keys, combo: KeyCombo) {
    let Some(cap) = keys.editor.capture.clone() else {
        return;
    };
    if let Some(why) = keymap::refusal(cap.action, combo) {
        if let Some(c) = keys.editor.capture.as_mut() {
            c.refused = Some(format!("{why} Choose another key."));
        }
        return;
    }
    keys.editor.capture = None;
    if cap.replaces == Some(combo) {
        return;
    }
    let mut trial = keys.map.clone();
    if let Some(old) = cap.replaces {
        trial.remove_key(cap.action, old);
    }
    let conflicts: Vec<Collision> = trial
        .check_bind(cap.action, combo)
        .collisions
        .into_iter()
        .filter(|c| !keymap::same_effect(c.requested, c.existing, c.overlapping_states))
        .collect();
    if conflicts.is_empty() {
        bind(keys, cap.action, combo, cap.replaces);
    } else {
        keys.editor.clash = Some(Clash {
            action: cap.action,
            key: combo,
            replaces: cap.replaces,
            conflicts,
        });
    }
}

/// "Use it for … instead": the key moves here, and the other actions lose it.
pub(crate) fn settle_clash(keys: &mut Keys) {
    if let Some(c) = keys.editor.clash.take() {
        bind(keys, c.action, c.key, c.replaces);
    }
}

/// Binds `key` to `action` (in place of `replaces`), taking it from any action it clashed with.
fn bind(keys: &mut Keys, action: Action, key: KeyCombo, replaces: Option<KeyCombo>) {
    let mut map = keys.map.clone();
    if let Some(old) = replaces {
        map.remove_key(action, old);
    }
    let disjoint = map.check_bind(action, key).disjoint_uses;
    match map.bind_replacing(action, key) {
        Ok(removed) => {
            let mut text = format!("{} now means \"{}\".", shown(key), action.name());
            for a in &removed {
                text.push_str(&format!(" Removed from \"{}\".", a.name()));
            }
            for d in disjoint {
                text.push_str(&format!(
                    " Also: {} ({}).",
                    d.action.name(),
                    d.states.label()
                ));
            }
            keys.set_map(map);
            keys.editor.note = Some(Note { text, warn: false });
        }
        Err(e) => {
            keys.editor.note = Some(Note {
                text: format!("{e}."),
                warn: true,
            });
        }
    }
}

/// Takes `key` from `action`.
pub(crate) fn remove(keys: &mut Keys, action: Action, key: KeyCombo) {
    let mut map = keys.map.clone();
    if map.remove_key(action, key) {
        keys.set_map(map);
        keys.editor.note = Some(Note {
            text: format!("Removed {} from \"{}\".", shown(key), action.name()),
            warn: false,
        });
    }
    keys.editor.chip = None;
}

/// The keymap's own keys for one action again.
pub(crate) fn reset_action(keys: &mut Keys, action: Action) {
    let mut map = keys.map.clone();
    match map.reset_action(action) {
        Ok(()) => {
            keys.set_map(map);
            keys.editor.note = Some(Note {
                text: format!("\"{}\" has its usual keys again.", action.name()),
                warn: false,
            });
        }
        Err(e) => {
            keys.editor.note = Some(Note {
                text: format!("Couldn't reset \"{}\": {e}.", action.name()),
                warn: true,
            });
        }
    }
}

/// Replaces the whole table, with "Undo".
fn replace_all(keys: &mut Keys, map: Keymap, text: String) {
    let before = keys.map.clone();
    keys.set_map(map);
    let e = &mut keys.editor;
    e.capture = None;
    e.clash = None;
    e.chip = None;
    e.note = None;
    e.undo = Some(Undo { text, map: before });
}

/// "Reset all": the keymap's own keys for everything, at once, with "Undo" (research 03: undo
/// instead of asking first).
pub(crate) fn reset_all(keys: &mut Keys) {
    let map = Keymap::from_preset(keys.map.base());
    replace_all(keys, map, "Keys reset.".to_owned());
}

/// Switches to another keymap ("Norse Voice" or "Like a DAW"), with "Undo".
pub(crate) fn switch_preset(keys: &mut Keys, preset: Preset) {
    replace_all(
        keys,
        Keymap::from_preset(preset),
        format!("Keymap is now {}.", preset.name()),
    );
}

/// Brings back the keys from before the last reset, switch or import.
pub(crate) fn undo(keys: &mut Keys) {
    if let Some(u) = keys.editor.undo.take() {
        keys.set_map(u.map);
        keys.editor.note = Some(Note {
            text: "Undone.".to_owned(),
            warn: false,
        });
    }
}

/// Reads a key file and shows what importing it would change (nothing is used yet).
pub(crate) fn read_import(keys: &mut Keys, path: &std::path::Path) {
    let name = path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    match std::fs::read_to_string(path)
        .map_err(|e| e.to_string())
        .and_then(|text| {
            keys.map
                .import_toml_with(&text, keymap::fixed_refusal)
                .map_err(|e| e.to_string())
        }) {
        Ok(result) => keys.editor.import = Some(Import { name, result }),
        Err(e) => {
            keys.editor.note = Some(Note {
                text: format!("Couldn't import {name}: {e}."),
                warn: true,
            });
        }
    }
}

/// Uses the import that was read, with "Undo". Refused while its keys clash.
pub(crate) fn apply_import(keys: &mut Keys) {
    let Some(imp) = keys.editor.import.take() else {
        return;
    };
    if !imp.result.collisions.is_empty() {
        keys.editor.import = Some(imp);
        return;
    }
    let n = imp.result.changes.len();
    replace_all(
        keys,
        imp.result.keymap,
        format!(
            "Imported {} ({n} {}).",
            imp.name,
            if n == 1 { "change" } else { "changes" }
        ),
    );
}

/// Writes the keys to `path`.
pub(crate) fn export(keys: &mut Keys, path: &std::path::Path) {
    let result = KeyStore::new(path).save(&keys.map);
    keys.editor.note = Some(match result {
        Ok(()) => Note {
            text: format!("Exported to {}.", path.display()),
            warn: false,
        },
        Err(e) => Note {
            text: format!("Couldn't export to {}: {e}.", path.display()),
            warn: true,
        },
    });
}

// ---- drawing -----------------------------------------------------------------------------------

/// The Settings card that opens the editor. True when "Edit keys…" was pressed.
pub fn settings_card(ui: &mut Ui, keys: &Keys, pal: &Palette) -> bool {
    crate::widgets::card(ui, pal, |ui| {
        ui.set_width(look::settings_card_inner_width(ui));
        crate::widgets::card_title(ui, pal, "Keys", true);
        ui.label(
            RichText::new(format!(
                "Keys and foot pedals for the Recording studio. Keymap: {}.",
                keys.map.display_name()
            ))
            .size(11.5)
            .color(pal.text_dim),
        );
        ui.add_space(4.0);
        look::action_button(ui, pal, "Edit keys\u{2026}").clicked()
    })
    .inner
}

/// Draws the editor while it is open, over everything. Call before the window's shortcuts, so a
/// key pressed for "Press a key" is not also a shortcut.
pub fn show(ctx: &Context, keys: &mut Keys, pal: &Palette) {
    if !keys.editor.open {
        return;
    }
    if browse(ctx, keys) {
        return;
    }
    // A key for "Press a key" is taken before anything else sees it (Esc cancels, so the dialog
    // stays open).
    let mut esc_used = false;
    if keys.editor.capture.is_some() {
        if let Some((key, mods)) = ctx.input_mut(take_key) {
            if key == Key::Escape && mods.is_none() {
                keys.editor.capture = None;
                esc_used = true;
            } else if let Some(combo) = keymap::combo_of(key, mods) {
                press(keys, combo);
            }
        }
    } else if !keys.editor.calm()
        && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape))
    {
        // Esc answers the open question first ("Cancel").
        keys.editor.clash = None;
        keys.editor.import = None;
        esc_used = true;
    } else if !ctx.text_edit_focused()
        && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Slash))
    {
        keys.editor.focus_search = true;
    }

    let screen = ctx.content_rect();
    let width = (screen.width() - 2.0 * EDGE).min(WIDTH);
    let id = Id::unique("nv-keys-editor");
    let frame = Frame::NONE
        .fill(pal.card)
        .stroke(Stroke::new(1.0, pal.hairline))
        .corner_radius(CornerRadius::same(RADIUS_XL))
        .inner_margin(Margin::same(space::LG as i8));
    let modal = Modal::new(id)
        .area(Modal::default_area(id).anchor(Align2::CENTER_TOP, vec2(0.0, EDGE)))
        .frame(frame)
        .show(ctx, |ui| {
            let inner = width - 2.0 * space::LG;
            ui.set_width(inner);
            let bottom = screen.bottom() - EDGE - space::LG;
            let mut close = false;
            ui.scope_builder(
                UiBuilder::new()
                    .accessibility_role(Role::Group)
                    .accessibility_label("Keys"),
                |ui| close = body(ui, keys, pal, inner, bottom),
            );
            close
        });
    if modal.inner || (!esc_used && keys.editor.capture.is_none() && modal.should_close()) {
        keys.editor.close();
    }
}

/// Draws the file chooser instead of the editor while it is open. True while it is.
fn browse(ctx: &Context, keys: &mut Keys) -> bool {
    let Some((what, b)) = keys.editor.browser.0.as_mut() else {
        return false;
    };
    let what = *what;
    match b.show(ctx) {
        Outcome::Open => return true,
        Outcome::Chosen(path) => match what {
            For::Import => read_import(keys, &path),
            For::Export => export(keys, &path),
        },
        Outcome::Cancelled => {}
    }
    keys.editor.browser.0 = None;
    false
}

/// The first key press this frame that is not a modifier on its own, taken out of the input.
fn take_key(i: &mut egui::InputState) -> Option<(Key, egui::Modifiers)> {
    let pos = i.events.iter().position(|e| {
        matches!(e, Event::Key { key, pressed: true, modifiers, .. }
            if keymap::combo_of(*key, *modifiers).is_some())
    })?;
    match i.events.remove(pos) {
        Event::Key { key, modifiers, .. } => Some((key, modifiers)),
        _ => None,
    }
}

/// The dialog's content. True when it should close.
fn body(ui: &mut Ui, keys: &mut Keys, pal: &Palette, width: f32, bottom: f32) -> bool {
    ui.spacing_mut().item_spacing = vec2(space::SM, space::SM);
    let mut close = false;
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("Keys")
                .font(look_pro::font(ui.ctx(), Weight::SemiBold, size::TITLE))
                .color(pal.text),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            close = tool(ui, pal, None, "Close", "Close").clicked();
        });
    });
    toolbar(ui, keys, pal);
    search(ui, keys, pal, width);
    bars(ui, keys, pal);
    let footer = 2.0 * (size::SMALL + space::SM) + space::SM;
    let list_h = (bottom - ui.cursor().top() - footer).max(96.0);
    ScrollArea::vertical()
        .id_salt("nv-keys-list")
        .max_height(list_h)
        .auto_shrink([false, false])
        .show(ui, |ui| list(ui, keys, pal, width));
    footer_lines(ui, keys, pal);
    close
}

/// Keymap choice, Import…, Export… and Reset all.
fn toolbar(ui: &mut Ui, keys: &mut Keys, pal: &Palette) {
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new("Keymap").color(pal.text_dim));
        let names: Vec<&str> = Preset::ALL.iter().map(|p| p.name()).collect();
        let mut sel = Preset::ALL
            .iter()
            .position(|p| *p == keys.map.base())
            .unwrap_or(0);
        if crate::widgets::segmented(ui, pal, &mut sel, &names, true)
            .on_hover_text("Norse Voice: Space pauses, or gives the next line when the prompter shows. Like a DAW: Space stops, Ctrl+Space pauses. Numpad pads: Norse Voice, and the number keys 1 to 9 and 0 play soundboard pads 1 to 10.")
            .changed()
        {
            switch_preset(keys, Preset::ALL[sel]);
        }
        if keys.map.is_modified() {
            ui.label(
                RichText::new("changed")
                    .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                    .color(pal.text_dim),
            );
        }
        ui.add_space(space::SM);
        let home = || {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/"))
        };
        if tool(ui, pal, Some(Icon::FolderOpen), "Import\u{2026}", "Import keys").clicked() {
            let b = FileBrowser::new(Mode::Open, home(), *pal)
                .title("Import keys")
                .filter(&["toml"]);
            keys.editor.browser.0 = Some((For::Import, b));
        }
        if tool(ui, pal, Some(Icon::Export), "Export\u{2026}", "Export keys").clicked() {
            let b = FileBrowser::new(Mode::SaveAs, home(), *pal)
                .title("Export keys")
                .extension("toml")
                .file_name("norse-voice-keys.toml");
            keys.editor.browser.0 = Some((For::Export, b));
        }
        if tool(ui, pal, Some(Icon::Restore), "Reset all", "Reset all")
            .on_hover_text("Every action gets the keymap's usual keys. You can undo it.")
            .clicked()
        {
            reset_all(keys);
        }
    });
}

/// The search field (`/` puts the keyboard there).
fn search(ui: &mut Ui, keys: &mut Keys, pal: &Palette, width: f32) {
    let r = ui.add(
        TextEdit::singleline(&mut keys.editor.search)
            .hint_text("Search actions or keys  /")
            .desired_width(width)
            .text_color(pal.text),
    );
    ui.ctx()
        .accesskit_node_builder(r.id, |b| b.set_label("Search keys"));
    if std::mem::take(&mut keys.editor.focus_search) {
        r.request_focus();
    }
}

/// The lines above the list: what went wrong, what is waiting, what just happened.
fn bars(ui: &mut Ui, keys: &mut Keys, pal: &Palette) {
    if let Some(p) = &keys.problem {
        line(ui, pal, p, true);
    }
    for w in keys.map.warnings() {
        line(ui, pal, &w.message, true);
    }
    if let Some(c) = keys.editor.capture.clone() {
        bar(ui, pal, "Press a key", |ui| {
            ui.label(
                RichText::new(format!(
                    "Press a key for \"{}\". Esc cancels.",
                    c.action.name()
                ))
                .color(pal.text),
            );
            if let Some(why) = &c.refused {
                line(ui, pal, why, true);
            }
            small(ui, pal, "A foot pedal works too: press it now.");
            ui.horizontal(|ui| {
                if keymap::refusal(c.action, KeyCombo::plain(nv_keys::Key::Escape)).is_none()
                    && look::action_button(ui, pal, "Use Esc").clicked()
                {
                    press(keys, KeyCombo::plain(nv_keys::Key::Escape));
                }
                if look::action_button(ui, pal, "Cancel").clicked() {
                    keys.editor.capture = None;
                }
            });
        });
    }
    if let Some(c) = keys.editor.clash.clone() {
        bar(ui, pal, "Key already used", |ui| {
            for x in &c.conflicts {
                line(
                    ui,
                    pal,
                    &format!(
                        "{} already means \"{}\" in {}.",
                        shown(x.key),
                        x.existing.name(),
                        x.overlapping_states.label()
                    ),
                    true,
                );
            }
            ui.horizontal_wrapped(|ui| {
                let use_it = format!("Use it for \"{}\" instead", c.action.name());
                if ui.add(look::primary_button(pal, &use_it)).clicked() {
                    settle_clash(keys);
                }
                if look::action_button(ui, pal, "Cancel").clicked() {
                    keys.editor.clash = None;
                }
            });
        });
    }
    if let Some(imp) = keys.editor.import.clone() {
        import_bar(ui, keys, pal, &imp);
    }
    if let Some(u) = keys.editor.undo.clone() {
        ui.horizontal(|ui| {
            ui.label(RichText::new(&u.text).color(pal.text));
            if tool(ui, pal, Some(Icon::Undo), "Undo", "Undo").clicked() {
                undo(keys);
            }
        });
    }
    if let Some(n) = &keys.editor.note {
        line(ui, pal, &n.text, n.warn);
    }
}

/// What an import would change, with Apply and Cancel.
fn import_bar(ui: &mut Ui, keys: &mut Keys, pal: &Palette, imp: &Import) {
    let r = &imp.result;
    bar(ui, pal, "Import", |ui| {
        let n = r.changes.len();
        ui.label(
            RichText::new(format!(
                "{} changes {n} {}.",
                imp.name,
                if n == 1 { "action" } else { "actions" }
            ))
            .color(pal.text),
        );
        for c in r.changes.iter().take(PREVIEW_LINES) {
            let list = |k: &[KeyCombo]| {
                if k.is_empty() {
                    "no key".to_owned()
                } else {
                    k.iter().map(|k| shown(*k)).collect::<Vec<_>>().join(", ")
                }
            };
            small(
                ui,
                pal,
                &format!(
                    "{}: {} \u{2192} {}",
                    c.action.name(),
                    list(&c.before),
                    list(&c.after)
                ),
            );
        }
        if n > PREVIEW_LINES {
            small(ui, pal, &format!("and {} more", n - PREVIEW_LINES));
        }
        for a in &r.unknown_actions {
            line(ui, pal, &format!("Skipped the unknown action {a}."), true);
        }
        for s in &r.skipped_keys {
            line(
                ui,
                pal,
                &format!(
                    "Skipped {} for \"{}\": {}.",
                    s.raw_key,
                    s.action.name(),
                    s.reason
                ),
                true,
            );
        }
        for s in &r.rejected_reserved {
            line(
                ui,
                pal,
                &format!(
                    "Skipped {} for \"{}\": {}",
                    shown(s.key),
                    s.action.name(),
                    s.reason
                ),
                true,
            );
        }
        for c in &r.collisions {
            line(
                ui,
                pal,
                &format!(
                    "{} means both \"{}\" and \"{}\" in {}.",
                    shown(c.key),
                    c.existing.name(),
                    c.requested.name(),
                    c.overlapping_states.label()
                ),
                true,
            );
        }
        ui.horizontal_wrapped(|ui| {
            let clean = r.collisions.is_empty();
            if ui
                .add_enabled(clean, look::primary_button(pal, "Apply"))
                .on_disabled_hover_text("Some keys in the file mean two things at once. Fix the file and import it again.")
                .clicked()
            {
                apply_import(keys);
            }
            if look::action_button(ui, pal, "Cancel").clicked() {
                keys.editor.import = None;
            }
        });
    });
}

/// The actions, grouped, filtered by the search.
fn list(ui: &mut Ui, keys: &mut Keys, pal: &Palette, width: f32) {
    let shown_actions = keys.map.search(&keys.editor.search);
    if shown_actions.is_empty() {
        small(ui, pal, "No action or key matches the search.");
        return;
    }
    let cols = Columns::for_width(width);
    for group in ActionGroup::ALL {
        let in_group: Vec<Action> = shown_actions
            .iter()
            .copied()
            .filter(|a| a.group() == group)
            .collect();
        if in_group.is_empty() {
            continue;
        }
        ui.add_space(space::XS);
        look_pro::region_heading(ui, pal, group.label());
        if group == ActionGroup::Soundboard
            && let Some(tip) = crate::soundboard::keys::pad_key_tip(&keys.map)
        {
            small(ui, pal, &tip);
        }
        for a in in_group {
            row(ui, keys, pal, a, cols);
        }
    }
}

/// Column widths of a row.
#[derive(Clone, Copy)]
struct Columns {
    name: f32,
    states: f32,
}

impl Columns {
    fn for_width(width: f32) -> Columns {
        Columns {
            name: (width * 0.34).clamp(170.0, 270.0),
            states: (width * 0.22).clamp(110.0, 180.0),
        }
    }
}

/// One action: its name (and command, or why it does nothing yet), its states, its keys, Add key
/// and Reset.
fn row(ui: &mut Ui, keys: &mut Keys, pal: &Palette, action: Action, cols: Columns) {
    let fixed = keymap::fixed(action);
    let name = action.name();
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = space::SM;
        ui.allocate_ui_with_layout(vec2(cols.name, CHIP), Layout::top_down(Align::Min), |ui| {
            ui.set_width(cols.name);
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.add(
                egui::Label::new(
                    RichText::new(name)
                        .font(look_pro::font(ui.ctx(), Weight::Medium, size::LABEL))
                        .color(pal.text),
                )
                .wrap(),
            )
            .on_hover_text(action.info().description);
            if let Some((cmd, confirm)) = keymap::global_command(action) {
                let short = cmd.split(" [").next().unwrap_or(cmd);
                let text = if confirm {
                    format!("Global: {short} (asks here first)")
                } else {
                    format!("Global: {short}")
                };
                faint(ui, pal, &text).on_hover_text(format!(
                    "Give a desktop shortcut this command to use it from anywhere: {cmd}"
                ));
            }
            if let Some(n) = keymap::note(action) {
                faint(ui, pal, n);
            }
            if fixed {
                faint(ui, pal, "The app's own key");
            }
        });
        ui.allocate_ui_with_layout(
            vec2(cols.states, CHIP),
            Layout::top_down(Align::Min),
            |ui| {
                ui.set_width(cols.states);
                ui.add(
                    egui::Label::new(
                        RichText::new(action.states().label())
                            .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                            .color(pal.text_dim),
                    )
                    .wrap(),
                );
            },
        );
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(space::XS, space::XS);
            let bound: Vec<KeyCombo> = keys.map.keys_for(action).to_vec();
            if bound.is_empty() {
                faint(ui, pal, "No key");
            }
            for k in bound {
                let on = keys.editor.chip == Some((action, k));
                let label = format!("{} for {name}", shown(k));
                if chip(ui, pal, &shown(k), &label, on, !fixed).clicked() {
                    keys.editor.chip = if on { None } else { Some((action, k)) };
                }
                if on {
                    if tool(
                        ui,
                        pal,
                        None,
                        "Change",
                        &format!("Change {} for {name}", shown(k)),
                    )
                    .clicked()
                    {
                        start_capture(keys, action, Some(k));
                    }
                    if tool(
                        ui,
                        pal,
                        Some(Icon::Delete),
                        "Remove",
                        &format!("Remove {} from {name}", shown(k)),
                    )
                    .clicked()
                    {
                        remove(keys, action, k);
                    }
                }
            }
            if fixed {
                return;
            }
            let waiting = keys
                .editor
                .capture
                .as_ref()
                .is_some_and(|c| c.action == action && c.replaces.is_none());
            let add = tool_on(
                ui,
                pal,
                Some(Icon::Plus),
                None,
                &format!("Add key for {name}"),
                waiting,
            );
            if add.clicked() {
                start_capture(keys, action, None);
            }
            let base = keys.map.base().bindings_for(action);
            if keys.map.keys_for(action) != base.as_slice()
                && tool(ui, pal, None, "Reset", &format!("Reset {name}"))
                    .on_hover_text("The keymap's usual keys for this action")
                    .clicked()
            {
                reset_action(keys, action);
            }
        });
    });
    ui.add_space(space::XS);
}

/// The foot pedal hint, global keys, and where the file is.
fn footer_lines(ui: &mut Ui, keys: &Keys, pal: &Palette) {
    // One line each, so the list keeps its room in a small window; the rest is in the tooltip.
    let one_line = |ui: &mut Ui, text: &str, colour, size, more: &str| {
        ui.add(
            egui::Label::new(
                RichText::new(text)
                    .font(look_pro::font(ui.ctx(), Weight::Regular, size))
                    .color(colour),
            )
            .truncate(),
        )
        .on_hover_text(more);
    };
    one_line(
        ui,
        "Foot pedals that send keys work like a keyboard. Global commands run from desktop shortcuts.",
        pal.text_dim,
        size::SMALL,
        "Many pedals send F13 to F24, which play soundboard pads until you give them to something \
         else. A pedal that sends mouse buttons needs its maker's tool to send a key instead. Keys \
         work while Voice has the focus; for keys from anywhere, give a desktop shortcut the \
         Global command shown under an action.",
    );
    let saved = match keys.store() {
        Some(s) => format!("Saved in {}", s.path().display()),
        None => "Not saved: no config folder is known. The keys apply until you close the app."
            .to_owned(),
    };
    one_line(ui, &saved, pal.text_faint, size::CAPTION, &saved);
}

// ---- small widgets ----------------------------------------------------------------------------

/// A framed block for a question the editor is waiting on, named for a screen reader.
fn bar(ui: &mut Ui, pal: &Palette, name: &str, add: impl FnOnce(&mut Ui)) {
    Frame::NONE
        .fill(pal.raised)
        .corner_radius(CornerRadius::same(RADIUS_SM))
        .inner_margin(Margin::symmetric(space::MD as i8, space::SM as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.scope_builder(
                UiBuilder::new()
                    .accessibility_role(Role::Group)
                    .accessibility_label(name),
                |ui| {
                    ui.spacing_mut().item_spacing.y = space::XS;
                    add(ui);
                },
            );
        });
}

/// One line of text; `warn` in the warning colour.
fn line(ui: &mut Ui, pal: &Palette, text: &str, warn: bool) -> Response {
    let colour = if warn { pal.warning } else { pal.text };
    ui.add(egui::Label::new(RichText::new(text).color(colour)).wrap())
}

/// Secondary text.
fn small(ui: &mut Ui, pal: &Palette, text: &str) -> Response {
    ui.add(
        egui::Label::new(
            RichText::new(text)
                .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                .color(pal.text_dim),
        )
        .wrap(),
    )
}

/// The least important text.
fn faint(ui: &mut Ui, pal: &Palette, text: &str) -> Response {
    ui.add(
        egui::Label::new(
            RichText::new(text)
                .font(look_pro::font(ui.ctx(), Weight::Regular, size::CAPTION))
                .color(pal.text_faint),
        )
        .wrap(),
    )
}

/// A key chip: the key in a well; clicked for Change and Remove (not for the app's own keys).
fn chip(ui: &mut Ui, pal: &Palette, text: &str, label: &str, on: bool, enabled: bool) -> Response {
    let font = look_pro::font(ui.ctx(), Weight::Medium, size::SMALL);
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font, pal.text);
    let size = vec2(galley.size().x + 2.0 * space::SM, CHIP);
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    if ui.is_rect_visible(rect) {
        let fill = if enabled && resp.hovered() {
            pal.hover
        } else {
            pal.well
        };
        let stroke = if on {
            Stroke::new(1.0, pal.accent)
        } else {
            Stroke::new(1.0, pal.hairline)
        };
        ui.painter().rect(
            rect,
            CornerRadius::same(RADIUS_SM),
            fill,
            stroke,
            StrokeKind::Inside,
        );
        let colour = if enabled { pal.text } else { pal.text_dim };
        ui.painter().galley(
            pos2(
                rect.center().x - galley.size().x / 2.0,
                rect.center().y - galley.size().y / 2.0,
            ),
            galley,
            colour,
        );
    }
    focus_ring(ui, pal, rect, RADIUS_SM, &resp);
    resp.widget_info(|| {
        if enabled {
            WidgetInfo::selected(Role::Button, true, on, label)
        } else {
            WidgetInfo::labeled(Role::Button, false, label)
        }
    });
    resp
}

/// A ghost button: icon, text or both; `label` is its accessible name.
fn tool(ui: &mut Ui, pal: &Palette, icon: Option<Icon>, text: &str, label: &str) -> Response {
    tool_on(ui, pal, icon, Some(text), label, false)
}

/// [`tool`] that can show itself on (the accent), and may leave out the text.
fn tool_on(
    ui: &mut Ui,
    pal: &Palette,
    icon: Option<Icon>,
    text: Option<&str>,
    label: &str,
    on: bool,
) -> Response {
    look::tool_button_in(ui, pal, icon, text, label, on.then_some(true), true, CHIP)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_keys::Key;

    fn keys() -> Keys {
        let mut k = Keys::load(None);
        k.editor.open();
        k
    }

    #[test]
    fn a_free_key_binds_at_once_and_says_so() {
        let mut k = keys();
        start_capture(&mut k, Action::PrompterNext, None);
        press(&mut k, KeyCombo::plain(Key::F25));
        assert!(
            k.map
                .keys_for(Action::PrompterNext)
                .contains(&KeyCombo::plain(Key::F25))
        );
        assert!(k.editor.capture.is_none() && k.editor.clash.is_none());
        assert!(
            k.editor
                .note
                .as_ref()
                .is_some_and(|n| n.text.starts_with("F25 now means"))
        );
        // F13 plays a soundboard pad in the usual keymap: a clash to settle, then it is ours.
        start_capture(&mut k, Action::PrompterNext, None);
        press(&mut k, KeyCombo::plain(Key::F13));
        let clash = k.editor.clash.clone().expect("F13 is a soundboard pad");
        assert_eq!(clash.conflicts[0].existing, Action::SoundboardSlot1);
        settle_clash(&mut k);
        assert!(
            k.map
                .keys_for(Action::PrompterNext)
                .contains(&KeyCombo::plain(Key::F13))
        );
        assert!(k.map.keys_for(Action::SoundboardSlot1).is_empty());
    }

    #[test]
    fn a_reserved_key_is_refused_and_the_editor_keeps_waiting() {
        let mut k = keys();
        start_capture(&mut k, Action::MarkersAdd, None);
        press(&mut k, KeyCombo::plain(Key::Tab));
        let cap = k.editor.capture.as_ref().expect("still waiting");
        assert!(cap.refused.as_deref().is_some_and(|r| r.contains("focus")));
        assert_eq!(k.map, Keymap::default());
    }

    #[test]
    fn space_for_pause_clashes_only_with_the_prompter_line_and_can_move() {
        let mut k = keys();
        start_capture(&mut k, Action::TransportPauseResume, None);
        press(&mut k, KeyCombo::plain(Key::Space));
        let clash = k.editor.clash.clone().expect("a clash");
        assert_eq!(clash.conflicts.len(), 1, "{clash:?}");
        assert_eq!(clash.conflicts[0].existing, Action::PrompterNext);
        assert_eq!(
            clash.conflicts[0].overlapping_states,
            nv_keys::StateSet::RECORDING_WITH_PROMPTER
        );
        settle_clash(&mut k);
        let space = KeyCombo::plain(Key::Space);
        assert!(
            k.map
                .keys_for(Action::TransportPauseResume)
                .contains(&space)
        );
        assert!(!k.map.keys_for(Action::PrompterNext).contains(&space));
        assert!(k.map.all_collisions().is_empty());
        // Not recording, Space still plays.
        assert_eq!(
            k.map.resolve(nv_keys::StudioState::StudioIdle, space),
            Some(Action::TransportPlayStop)
        );
    }

    #[test]
    fn change_replaces_the_key_and_remove_takes_it_away() {
        let mut k = keys();
        let (s, f14) = (KeyCombo::plain(Key::S), KeyCombo::plain(Key::F26));
        start_capture(&mut k, Action::TransportStop, Some(s));
        press(&mut k, KeyCombo::plain(Key::Escape));
        assert!(
            k.editor
                .capture
                .as_ref()
                .is_some_and(|c| c.refused.is_some()),
            "Esc never stops a recording"
        );
        press(&mut k, f14);
        assert_eq!(k.map.keys_for(Action::TransportStop), &[f14]);
        remove(&mut k, Action::TransportStop, f14);
        assert!(k.map.keys_for(Action::TransportStop).is_empty());
        assert!(
            !k.map.warnings().is_empty(),
            "Stop without a key is warned about"
        );
        reset_action(&mut k, Action::TransportStop);
        assert_eq!(k.map.keys_for(Action::TransportStop), &[s]);
    }

    #[test]
    fn reset_all_and_switching_the_keymap_can_be_undone() {
        let mut k = keys();
        start_capture(&mut k, Action::PrompterNext, None);
        press(&mut k, KeyCombo::plain(Key::F25));
        let mine = k.map.clone();
        reset_all(&mut k);
        assert_eq!(k.map, Keymap::default());
        undo(&mut k);
        assert_eq!(k.map, mine);
        switch_preset(&mut k, Preset::LikeADaw);
        assert_eq!(k.map.base(), Preset::LikeADaw);
        undo(&mut k);
        assert_eq!(k.map, mine);
    }

    #[test]
    fn an_import_shows_what_changes_and_skips_what_it_does_not_know() {
        let dir = std::env::temp_dir().join(format!("nv-keys-import-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("mine.toml");
        std::fs::write(
            &file,
            "[[bind]]\naction = \"prompter.next\"\nkeys = [\"F25\"]\n\
             [[bind]]\naction = \"no.such\"\nkeys = [\"F14\"]\n",
        )
        .unwrap();
        let mut k = keys();
        read_import(&mut k, &file);
        let imp = k.editor.import.clone().expect("a preview");
        assert_eq!(imp.result.unknown_actions, vec!["no.such".to_owned()]);
        assert_eq!(imp.result.changes.len(), 1);
        assert_eq!(k.map, Keymap::default(), "nothing is used before Apply");
        apply_import(&mut k);
        assert_eq!(
            k.map.keys_for(Action::PrompterNext),
            &[KeyCombo::plain(Key::F25)]
        );
        // And back out to a file that reads in the same.
        let out = dir.join("out.toml");
        export(&mut k, &out);
        let back = Keymap::from_toml(&std::fs::read_to_string(&out).unwrap()).unwrap();
        assert_eq!(back, k.map);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
