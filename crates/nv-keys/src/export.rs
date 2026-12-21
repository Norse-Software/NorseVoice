//! Documentation-ready Markdown and plain-text exports for [`Keymap`] and [`Preset`].

use crate::action::{Action, ActionGroup};
use crate::key::KeyCombo;
use crate::keymap::Keymap;
use crate::preset::Preset;
use std::fmt::Write;

impl Keymap {
    /// Exports this keymap as a Markdown document grouped by [`ActionGroup`].
    ///
    /// Shows each action's name, stable id, bound (and base default, when modified) keys, active
    /// studio state(s), and Tray / CLI / MCP availability, plus safety and confirmation notes.
    pub fn export_markdown(&self) -> String {
        let mut out = String::new();
        let modified = self.is_modified();
        let _ = writeln!(out, "# Norse Voice Shortcuts — {}\n", self.display_name());
        let _ = writeln!(
            out,
            "- **Base preset:** `{}` ({})",
            self.base().id(),
            self.base().name()
        );
        let _ = writeln!(
            out,
            "- **Status:** {}",
            if modified {
                "Modified from base preset"
            } else {
                "Unmodified preset"
            }
        );
        let _ = writeln!(
            out,
            "- **Foot pedals:** USB foot pedals that send keyboard keys (`F13`–`F35`, `PageDown`, `PageUp`, `Space`) bind identically to keyboard shortcuts."
        );
        let _ = writeln!(
            out,
            "- **Reserved keys (cannot be bound):** `Tab`, `Shift+Tab`, `F6`, `Shift+F6`, `Ctrl+Q`.\n"
        );

        for group in ActionGroup::ALL {
            let _ = writeln!(out, "## {}\n", group.label());
            let _ = writeln!(
                out,
                "| Action | ID | Key(s) | When active | Tray | CLI | MCP |"
            );
            let _ = writeln!(out, "|---|---|---|---|---|---|---|");

            for action in Self::actions_in_group(group) {
                let bound = self.keys_for(action);
                let defaults = self.base().bindings_for(action);
                let keys_col = format_keys_md(bound, &defaults, modified);
                let states_col = md_cell(&action.states().label());
                let tray_col = match action.tray() {
                    Some(t) => md_cell(t.label),
                    None => "—".to_owned(),
                };
                let cli_col = match action.cli() {
                    Some(c) => {
                        let cmd = md_code(&format!("norse-voice-ctl {}", c.command));
                        if c.requires_confirmation {
                            format!("{cmd} (confirm in app)")
                        } else {
                            cmd
                        }
                    }
                    None => "—".to_owned(),
                };
                let mcp_col = match action.mcp() {
                    Some(m) => {
                        let tool = md_code(m.tool);
                        if m.requires_confirmation {
                            format!("{tool} (confirm in app)")
                        } else {
                            tool
                        }
                    }
                    None => "—".to_owned(),
                };

                let _ = writeln!(
                    out,
                    "| {} | {} | {} | {} | {} | {} | {} |",
                    md_cell(action.name()),
                    md_code(action.id()),
                    keys_col,
                    states_col,
                    tray_col,
                    cli_col,
                    mcp_col,
                );
            }
            out.push('\n');
        }

        append_surface_notes_md(&mut out);
        out
    }

    /// Exports this keymap as structured plain text grouped by [`ActionGroup`].
    ///
    /// Shows each action's name, stable id, bound (and base default, when modified) keys, active
    /// studio state(s), and Tray / CLI / MCP availability.
    pub fn export_text(&self) -> String {
        let mut out = String::new();
        let modified = self.is_modified();
        let title = format!("Norse Voice Shortcuts — {}", self.display_name());
        let _ = writeln!(out, "{title}");
        let _ = writeln!(out, "{}", "=".repeat(title.len()));
        let _ = writeln!(
            out,
            "Base preset: {} ({}){}",
            self.base().name(),
            self.base().id(),
            if modified { " [modified]" } else { "" }
        );
        let _ = writeln!(
            out,
            "Foot pedals: pedals sending F13-F35, PageDown, PageUp, Space, etc. bind as normal keys."
        );
        let _ = writeln!(out, "Reserved keys: Tab, Shift+Tab, F6, Shift+F6, Ctrl+Q\n");

        for group in ActionGroup::ALL {
            let heading = group.label();
            let _ = writeln!(out, "{heading}");
            let _ = writeln!(out, "{}", "-".repeat(heading.len()));

            for action in Self::actions_in_group(group) {
                let bound = self.keys_for(action);
                let defaults = self.base().bindings_for(action);
                let keys_text = format_keys_text(bound, &defaults, modified);
                let surfaces = format_surfaces_text(action);
                let _ = writeln!(out, "  {} [{}]", action.name(), action.id());
                let _ = writeln!(
                    out,
                    "    Keys: {keys_text} | Active: {} | Surfaces: {surfaces}",
                    action.states().label()
                );
            }
            out.push('\n');
        }

        out
    }
}

impl Preset {
    /// Exports this built-in preset as a Markdown shortcut reference grouped by [`ActionGroup`].
    pub fn export_markdown(self) -> String {
        Keymap::from_preset(self).export_markdown()
    }

    /// Exports this built-in preset as a plain-text shortcut reference grouped by [`ActionGroup`].
    pub fn export_text(self) -> String {
        Keymap::from_preset(self).export_text()
    }
}

fn append_surface_notes_md(out: &mut String) {
    let _ = writeln!(out, "## Surface Reachability & Safety Notes\n");
    let _ = writeln!(
        out,
        "- **Tray:** Recording can never be started from the tray menu (privacy rule, D17.29). Pause, resume, stop, marker, and device mute are available when applicable."
    );
    let _ = writeln!(
        out,
        "- **CLI (`norse-voice-ctl`):** Global desktop shortcuts under Wayland invoke `norse-voice-ctl studio ...` and `norse-voice-ctl soundboard ...`. `studio record` and `studio resume` always create a pending confirmation in the app."
    );
    let _ = writeln!(
        out,
        "- **MCP (`norse-voice-mcp`):** `record_request_start` and `record_request_resume` require in-app confirmation (60 s expiry). `soundboard_stop_all` is always allowed; `soundboard_play` during recording or virtual-source streaming requires enabling the assistant trigger setting in the app (or `cue_only: true`). Edits are non-destructive and undoable via `undo_assistant_edit`.\n"
    );

    let _ = writeln!(
        out,
        "| Action | Tray | CLI | MCP | Safety / Confirmation Note |"
    );
    let _ = writeln!(out, "|---|---|---|---|---|");
    for action in Action::ALL {
        let s = action.surfaces();
        if s.is_ui_only() {
            continue;
        }
        let tray = s.tray.map_or_else(|| "—".to_owned(), |t| md_cell(t.label));
        let cli = s
            .cli
            .map_or_else(|| "—".to_owned(), |c| md_code(c.invocation));
        let mcp = s.mcp.map_or_else(|| "—".to_owned(), |m| md_code(m.tool));
        let note = surface_safety_note(action);
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {} |",
            md_cell(action.name()),
            tray,
            cli,
            mcp,
            md_cell(&note)
        );
    }
}

fn surface_safety_note(action: Action) -> String {
    let s = action.surfaces();
    if let Some(m) = s.mcp {
        return m.safety_note.to_owned();
    }
    if let Some(c) = s.cli
        && let Some(note) = c.note
    {
        return note.to_owned();
    }
    if let Some(t) = s.tray
        && let Some(note) = t.note
    {
        return note.to_owned();
    }
    "Available on listed surface(s)".to_owned()
}

fn format_keys_md(bound: &[KeyCombo], defaults: &[KeyCombo], show_default_diff: bool) -> String {
    let bound_str = if bound.is_empty() {
        "—".to_owned()
    } else {
        bound
            .iter()
            .map(|k| md_code(&k.to_string()))
            .collect::<Vec<_>>()
            .join(", ")
    };

    if show_default_diff && bound != defaults {
        let def_str = if defaults.is_empty() {
            "unbound".to_owned()
        } else {
            defaults
                .iter()
                .map(|k| md_code(&k.to_string()))
                .collect::<Vec<_>>()
                .join(", ")
        };
        format!("{bound_str} (default: {def_str})")
    } else {
        bound_str
    }
}

fn format_keys_text(bound: &[KeyCombo], defaults: &[KeyCombo], show_default_diff: bool) -> String {
    let bound_str = if bound.is_empty() {
        "(unbound)".to_owned()
    } else {
        bound
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    };

    if show_default_diff && bound != defaults {
        let def_str = if defaults.is_empty() {
            "(unbound)".to_owned()
        } else {
            defaults
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        };
        format!("{bound_str} (default: {def_str})")
    } else {
        bound_str
    }
}

fn format_surfaces_text(action: Action) -> String {
    let s = action.surfaces();
    if s.is_ui_only() {
        return "Keyboard / UI only".to_owned();
    }
    let mut parts = vec!["Keyboard".to_owned()];
    if let Some(t) = s.tray {
        parts.push(format!("Tray: {}", t.label));
    }
    if let Some(c) = s.cli {
        let suffix = if c.requires_confirmation {
            " (confirm in app)"
        } else {
            ""
        };
        parts.push(format!("CLI: norse-voice-ctl {}{suffix}", c.command));
    }
    if let Some(m) = s.mcp {
        let suffix = if m.requires_confirmation {
            " (confirm in app)"
        } else {
            ""
        };
        parts.push(format!("MCP: {}{suffix}", m.tool));
    }
    parts.join("; ")
}

fn md_cell(text: &str) -> String {
    text.replace('|', "\\|")
}

fn md_code(text: &str) -> String {
    let escaped = md_cell(text);
    if escaped.contains('`') {
        format!("`` {escaped} ``")
    } else {
        format!("`{escaped}`")
    }
}
