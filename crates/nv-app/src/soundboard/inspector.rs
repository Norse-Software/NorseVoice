//! The inspector for the selected pad (research 07, 9.2): name, gain and play mode always;
//! file, colour, loudness, trim, fades, "Cue only", key, preview, replace and remove under
//! "More" (remembered per session). Each change goes to the service as one
//! `SoundboardConfigurePad`; a dragged number goes when the drag ends, so one drag is one undo step
//! there.
//!
//! The trim is drawn on a bar of the clip's length. When no waveform is present yet, a flat centre
//! line is drawn.

use super::keys::slot_key_text;
use super::state::{
    Browse, FX_MODES, FxChange, MAX_FADE_MS, MODES, PAD_GAIN, PadChange, SbAction, SoundboardView,
    TINTS, length_text, mode_name, played_ms, tint_name,
};
use crate::look::{self, Palette, RADIUS_SM};
use crate::look_pro::{self, NumSpec, Unit, Weight, size, space};
use crate::studio::keymap::Keys;
use crate::studio::kit;
use crate::widgets;
use eframe::egui::{
    self, Align, CornerRadius, CursorIcon, EventFilter, Id, Key, Layout, Modifiers, Rect, RichText,
    Role, Sense, Stroke, StrokeKind, TextEdit, Ui, UiBuilder, WidgetInfo, pos2, vec2,
};
use nv_ipc::{SoundboardLoudnessBasis, SoundboardPad, SoundboardVoiceFx};

/// The width of a number field.
const FIELD: f32 = 96.0;
/// The width of the labels in front of the controls.
const LABEL_W: f32 = 64.0;

/// Draws the inspector for the selected slot.
pub fn show(
    ui: &mut Ui,
    view: &mut SoundboardView,
    pal: &Palette,
    keys: &mut Keys,
    now: f64,
    actions: &mut Vec<SbAction>,
) {
    let Some(slot) = view.selected else {
        add_sounds(ui, view, pal, actions);
        return;
    };
    let prev_scroll = ui.spacing().scroll;
    ui.spacing_mut().scroll = egui::style::ScrollStyle::solid();
    egui::ScrollArea::vertical()
        .id_salt("nv-soundboard-inspector")
        .auto_shrink([false, false])
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
        .show(ui, |ui| {
            let Some(pad) = view.pad_at(slot).cloned() else {
                heading(ui, pal, &format!("Pad {} is empty", slot + 1));
                ui.add_space(space::SM);
                kit::placeholder(
                    ui,
                    pal,
                    "Add a sound file, or drop one on the pad from your desktop.",
                );
                ui.add_space(space::SM);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = space::XS;
                    if look::action_icon_button(
                        ui,
                        pal,
                        Some(crate::icons::Icon::Plus),
                        Some("Add sound\u{2026}"),
                        "Add sound\u{2026}",
                        true,
                    )
                    .clicked()
                    {
                        view.open_browser(Browse::Add(slot), None, pal);
                    }
                    if look::action_icon_button(
                        ui,
                        pal,
                        Some(crate::icons::Icon::Shine),
                        Some("Generate a sound\u{2026}"),
                        "Generate a sound\u{2026}",
                        true,
                    )
                    .on_hover_text(
                        "Makes a censor beep, ding, swoosh and more by code for this pad: no \
                         download, CC0",
                    )
                    .clicked()
                    {
                        view.generate.open_for(Some(slot));
                    }
                    ui.end_row();
                    add_voice_effect(ui, view, pal, Some(slot), actions);
                });
                key_row(ui, pal, keys, slot);
                return;
            };
            body(ui, view, pal, keys, slot, &pad, now, actions);
        });
    ui.spacing_mut().scroll = prev_scroll;
}

/// What shows when no pad is selected: the ways to bring sounds in.
fn add_sounds(ui: &mut Ui, view: &mut SoundboardView, pal: &Palette, out: &mut Vec<SbAction>) {
    kit::placeholder(
        ui,
        pal,
        "Add sound files, or select a pad to change its sound, name and how it plays. \
         You can also drop files or a folder on the pads.",
    );
    ui.add_space(space::SM);
    let free = view.first_empty();
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = space::XS;
        let files = ui.add_enabled_ui(free.is_some(), |ui| {
            look::action_icon_button(
                ui,
                pal,
                Some(crate::icons::Icon::Plus),
                Some("Add files\u{2026}"),
                "Add files\u{2026}",
                true,
            )
        });
        if files
            .inner
            .on_hover_text("Choose one or more sound files; they fill the empty pads")
            .on_disabled_hover_text("Every pad in this bank has a sound")
            .clicked()
            && let Some(slot) = free
        {
            view.open_browser(Browse::Add(slot), None, pal);
        }
        let folder = ui.add_enabled_ui(true, |ui| {
            look::action_icon_button(
                ui,
                pal,
                Some(crate::icons::Icon::FolderOpen),
                Some("Add a folder\u{2026}"),
                "Add a folder\u{2026}",
                true,
            )
        });
        if folder
            .inner
            .on_hover_text(
                "Adds the sound files in a folder and its folders, as many as there is room for",
            )
            .clicked()
        {
            view.open_browser(Browse::Folder, None, pal);
        }
        if look::action_icon_button(
            ui,
            pal,
            Some(crate::icons::Icon::Folder),
            Some("Find more sounds\u{2026}"),
            "Find more sounds\u{2026}",
            true,
        )
        .on_hover_text("Opens the library, with a list of places that have free sounds")
        .clicked()
        {
            view.library.open = true;
            view.library.sources = true;
            out.push(SbAction::LibraryRefresh);
        }
        if look::action_icon_button(
            ui,
            pal,
            Some(crate::icons::Icon::Shine),
            Some("Generate a sound\u{2026}"),
            "Generate a sound\u{2026}",
            true,
        )
        .on_hover_text(
            "Makes a censor beep, ding, swoosh, countdown and more by code: no download, CC0",
        )
        .clicked()
        {
            view.generate.open_for(None);
        }
        ui.end_row();
        add_voice_effect(ui, view, pal, free, out);
    });
}

/// "Add voice effect": a pad that switches a voice effect on and off and makes no sound (VX8).
/// It starts as a Toggle with the first effect in the list; the editor changes the rest. Nothing
/// is there while voice effects are switched off (D17.58).
fn add_voice_effect(
    ui: &mut Ui,
    view: &mut SoundboardView,
    pal: &Palette,
    slot: Option<u8>,
    out: &mut Vec<SbAction>,
) {
    if !view.fx.enabled {
        return;
    }
    if view.fx.stale {
        out.push(SbAction::FxRefresh);
    }
    let first = view.fx.effects.first().map(|e| e.id.clone());
    let ready = slot.is_some() && first.is_some();
    let r = ui.add_enabled_ui(ready, |ui| {
        look::action_icon_button(
            ui,
            pal,
            Some(crate::icons::Icon::Mic),
            Some("Add voice effect"),
            "Add voice effect",
            true,
        )
    });
    let r = r
        .inner
        .on_hover_text(
            "A pad that switches a voice effect on and off. It makes no sound. Choose the \
             effect, how much and which microphone next.",
        )
        .on_disabled_hover_text(if slot.is_none() {
            "Every pad in this bank is in use"
        } else {
            "The voice effects have not been read yet"
        });
    if r.clicked()
        && let (Some(slot), Some(effect)) = (slot, first)
    {
        let label = view.fx.name_of(&effect);
        out.push(SbAction::VoiceFx(FxChange {
            pad_id: None,
            slot: Some(slot),
            label: Some(label),
            mode: nv_ipc::SoundboardPlayMode::Toggle,
            voice_fx: SoundboardVoiceFx {
                effect,
                amount: 50.0,
                channel: None,
            },
        }));
    }
}

fn heading(ui: &mut Ui, pal: &Palette, text: &str) {
    ui.label(
        RichText::new(text)
            .font(look_pro::font(ui.ctx(), Weight::Medium, size::TITLE))
            .color(pal.text),
    );
}

/// A row: a quiet label `LABEL_W` wide, then the control.
fn row<R>(ui: &mut Ui, pal: &Palette, label: &str, add: impl FnOnce(&mut Ui) -> R) -> R {
    ui.horizontal(|ui| {
        ui.set_min_height(space::CONTROL);
        let (r, _) = ui.allocate_exact_size(vec2(LABEL_W, space::CONTROL), Sense::hover());
        ui.painter().text(
            pos2(r.left(), r.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            look_pro::font(ui.ctx(), Weight::Regular, size::SMALL),
            pal.text_dim,
        );
        add(ui)
    })
    .inner
}

#[allow(clippy::too_many_arguments)]
fn body(
    ui: &mut Ui,
    view: &mut SoundboardView,
    pal: &Palette,
    keys: &mut Keys,
    slot: u8,
    pad: &SoundboardPad,
    now: f64,
    actions: &mut Vec<SbAction>,
) {
    ui.spacing_mut().item_spacing.y = space::SM;
    let change = || PadChange::of(&pad.id);
    if pad.voice_fx.is_some() {
        fx_body(ui, view, pal, keys, slot, pad, actions);
        return;
    }

    name_row(ui, pal, pad, actions);

    // Gain.
    row(ui, pal, "Gain", |ui| {
        let spec =
            NumSpec::new(Unit::Db, f64::from(PAD_GAIN.0), f64::from(PAD_GAIN.1)).with_default(0.0);
        let mut g = f64::from(pad.gain_db);
        let r = look_pro::num_field(
            ui,
            pal,
            ("nv-sb-gain", &pad.id),
            "Pad gain",
            &mut g,
            &spec,
            FIELD,
        );
        number_done(view, actions, &pad.id, &r, || PadChange {
            gain_db: Some(g as f32),
            ..change()
        });
    });

    // Play mode.
    row(ui, pal, "Plays", |ui| {
        let mut sel = MODES.iter().position(|m| *m == pad.mode).unwrap_or(0);
        let names: Vec<&str> = MODES.iter().map(|m| mode_name(*m)).collect();
        let seg = ui
            .scope_builder(
                UiBuilder::new()
                    .accessibility_role(Role::RadioGroup)
                    .accessibility_label("Play mode"),
                |ui| widgets::segmented(ui, pal, &mut sel, &names, true),
            )
            .inner;
        if seg
            .on_hover_text(
                "One-shot plays to the end. Toggle starts and stops. Hold plays while held. \
                 Loop repeats until stopped.",
            )
            .changed()
        {
            actions.push(SbAction::Configure(PadChange {
                mode: Some(MODES[sel]),
                ..change()
            }));
        }
    });

    if let Some(why) = &pad.unavailable_reason {
        ui.label(
            RichText::new(format!("Unavailable: {why}"))
                .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                .color(pal.warning),
        );
    }

    // "More" collapsible (remembered for this session).
    ui.add_space(space::XS);
    let open = view.inspector_more;
    let (id, r) = ui.allocate_space(vec2(ui.available_width(), 24.0));
    let more_label = if open { "Less" } else { "More" };
    if widgets::more_line(ui, pal, r, id, open, more_label).clicked() {
        view.inspector_more = !open;
    }
    if !view.inspector_more {
        return;
    }

    // The file and its length.
    let file = pad
        .clip
        .original_name
        .clone()
        .unwrap_or_else(|| pad.clip.path.clone());
    let mut about = file;
    if let Some(ms) = pad.clip.duration_ms {
        about.push_str(&format!(" \u{00b7} {}", length_text(ms)));
    }
    row(ui, pal, "File", |ui| {
        ui.label(
            RichText::new(about)
                .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                .color(pal.text_dim),
        );
    });

    tint_row(ui, pal, pad, actions);

    // Loudness.
    row(ui, pal, "Loudness", |ui| {
        let mut on = pad.normalize;
        let (r, _) = ui.allocate_exact_size(widgets::SWITCH, Sense::hover());
        let id = ui.scope_id().with(("nv-sb-normalize", &pad.id));
        if widgets::switch_at(ui, pal, r, id, "Normalise loudness", &mut on, true).changed() {
            actions.push(SbAction::Configure(PadChange {
                normalize: Some(on),
                ..change()
            }));
        }
        ui.add(
            egui::Label::new(
                RichText::new(loudness_text(pad))
                    .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                    .color(pal.text_dim),
            )
            .wrap(),
        );
    });

    // Trim on the clip's length.
    if let Some(len) = pad.clip.duration_ms.filter(|l| *l > 0) {
        trim(ui, view, pal, pad, len, now, actions);
    }

    // Fades.
    row(ui, pal, "Fade", |ui| {
        let spec = NumSpec::new(Unit::Ms, 0.0, MAX_FADE_MS as f64);
        let mut fin = pad.fade_in_ms as f64;
        let r = look_pro::num_field(
            ui,
            pal,
            ("nv-sb-fade-in", &pad.id),
            "Fade in",
            &mut fin,
            &spec,
            FIELD,
        );
        number_done(view, actions, &pad.id, &r, || PadChange {
            fade_in_ms: Some(fin.round() as u64),
            ..change()
        });
        let mut fout = pad.fade_out_ms as f64;
        let r = look_pro::num_field(
            ui,
            pal,
            ("nv-sb-fade-out", &pad.id),
            "Fade out",
            &mut fout,
            &spec,
            FIELD,
        );
        number_done(view, actions, &pad.id, &r, || PadChange {
            fade_out_ms: Some(fout.round() as u64),
            ..change()
        });
    });

    // Cue only.
    row(ui, pal, "Cue only", |ui| {
        let mut on = pad.cue_only;
        let (r, _) = ui.allocate_exact_size(widgets::SWITCH, Sense::hover());
        let id = ui.scope_id().with(("nv-sb-cue", &pad.id));
        if widgets::switch_at(ui, pal, r, id, "Cue only", &mut on, true).changed() {
            actions.push(SbAction::Configure(PadChange {
                cue_only: Some(on),
                ..change()
            }));
        }
        ui.add(
            egui::Label::new(
                RichText::new("You hear it; the recording doesn't.")
                    .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                    .color(pal.text_dim),
            )
            .wrap(),
        );
    });

    key_row(ui, pal, keys, slot);

    // Preview, replace, remove.
    ui.add_space(space::SM);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = space::XS;
        if look::action_icon_button(
            ui,
            pal,
            Some(crate::icons::Icon::Headphones),
            Some("Preview in headphones"),
            "Preview in headphones",
            true,
        )
        .on_hover_text("Plays the pad in your headphones only, not on the recording")
        .clicked()
        {
            actions.push(SbAction::Play {
                pad_id: pad.id.clone(),
                cue_only: true,
            });
        }
        if look::action_icon_button(
            ui,
            pal,
            Some(crate::icons::Icon::FolderOpen),
            Some("Replace clip\u{2026}"),
            "Replace clip\u{2026}",
            true,
        )
        .clicked()
        {
            view.open_browser(Browse::Replace(pad.id.clone()), None, pal);
        }
        remove_button(ui, view, pal, pad, actions);
    });
}

/// "Remove pad": two presses (the first asks).
fn remove_button(
    ui: &mut Ui,
    view: &mut SoundboardView,
    pal: &Palette,
    pad: &SoundboardPad,
    actions: &mut Vec<SbAction>,
) {
    let confirming = view.confirm_delete.as_deref() == Some(remove_key(&pad.id).as_str());
    let label = if confirming {
        "Remove now"
    } else {
        "Remove pad"
    };
    if look::action_icon_button(
        ui,
        pal,
        Some(crate::icons::Icon::Delete),
        Some(label),
        label,
        true,
    )
    .on_hover_text("Removes the pad from this bank. The sound file stays on disk.")
    .clicked()
    {
        if confirming {
            view.confirm_delete = None;
            actions.push(SbAction::Remove(pad.id.clone()));
        } else {
            view.confirm_delete = Some(remove_key(&pad.id));
        }
    }
}

/// The pad's colour from the fixed palette.
fn tint_row(ui: &mut Ui, pal: &Palette, pad: &SoundboardPad, actions: &mut Vec<SbAction>) {
    let change = || PadChange::of(&pad.id);
    row(ui, pal, "Colour", |ui| {
        ui.scope_builder(
            UiBuilder::new()
                .accessibility_role(Role::RadioGroup)
                .accessibility_label("Pad colour"),
            |ui| {
                ui.spacing_mut().item_spacing.x = space::XS;
                let now_tint = pad.tint.unwrap_or_default();
                for t in TINTS {
                    let (r, resp) = ui.allocate_exact_size(vec2(22.0, 22.0), Sense::click());
                    let fill = super::grid::tint_colour(pal, Some(t)).unwrap_or(pal.raised);
                    ui.painter()
                        .rect_filled(r.shrink(3.0), CornerRadius::same(4), fill);
                    if t == now_tint {
                        ui.painter().rect_stroke(
                            r,
                            CornerRadius::same(6),
                            Stroke::new(2.0, pal.text),
                            StrokeKind::Inside,
                        );
                    } else if t == nv_ipc::SoundboardPadTint::Neutral {
                        ui.painter().rect_stroke(
                            r.shrink(3.0),
                            CornerRadius::same(4),
                            Stroke::new(1.0, pal.hairline),
                            StrokeKind::Inside,
                        );
                    }
                    widgets::focus_ring(ui, pal, r, 6, &resp);
                    let name = format!("Colour {}", tint_name(t));
                    resp.widget_info(|| {
                        WidgetInfo::selected(Role::RadioButton, true, t == now_tint, &name)
                    });
                    if resp.clicked() && t != now_tint {
                        actions.push(SbAction::Configure(PadChange {
                            tint: Some(t),
                            ..change()
                        }));
                    }
                }
            },
        );
    });
}

/// The pad's name: sent when the field is left or Enter is pressed.
fn name_row(ui: &mut Ui, pal: &Palette, pad: &SoundboardPad, actions: &mut Vec<SbAction>) {
    let change = || PadChange::of(&pad.id);
    row(ui, pal, "Name", |ui| {
        let id = Id::unique(("nv-soundboard-name", &pad.id));
        let mut text: String = ui
            .data(|d| d.get_temp(id))
            .unwrap_or_else(|| pad.label.clone());
        let te = ui.add(
            TextEdit::singleline(&mut text)
                .id(id.with("field"))
                .font(look_pro::font(ui.ctx(), Weight::Regular, size::LABEL))
                .desired_width(ui.available_width().min(240.0)),
        );
        ui.ctx()
            .accesskit_node_builder(te.id, |b| b.set_label("Pad name"));
        if te.has_focus() {
            ui.data_mut(|d| d.insert_temp(id, text.clone()));
        } else {
            ui.data_mut(|d| d.remove::<String>(id));
        }
        if te.lost_focus() {
            let name = text.trim();
            if !name.is_empty() && name != pad.label {
                actions.push(SbAction::Configure(PadChange {
                    label: Some(name.to_owned()),
                    ..change()
                }));
            }
        }
    });
}

/// The editor of a voice effect pad (VX8): its kind, name, effect (with what it does), amount,
/// channel, mode and colour, and the pad's key. Each change is one `SoundboardConfigureVoiceFx`.
#[allow(clippy::too_many_arguments)]
fn fx_body(
    ui: &mut Ui,
    view: &mut SoundboardView,
    pal: &Palette,
    keys: &mut Keys,
    slot: u8,
    pad: &SoundboardPad,
    actions: &mut Vec<SbAction>,
) {
    let Some(fx) = pad.voice_fx.clone() else {
        return;
    };
    if view.fx.stale && view.fx.enabled {
        actions.push(SbAction::FxRefresh);
    }
    let send = |mode, voice_fx: SoundboardVoiceFx| {
        SbAction::VoiceFx(FxChange {
            pad_id: Some(pad.id.clone()),
            slot: None,
            label: None,
            mode,
            voice_fx,
        })
    };

    row(ui, pal, "Kind", |ui| {
        ui.label(
            RichText::new("Voice effect")
                .font(look_pro::font(ui.ctx(), Weight::Medium, size::LABEL))
                .color(pal.text),
        );
        ui.label(
            RichText::new("Makes no sound")
                .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                .color(pal.text_dim),
        );
    });
    name_row(ui, pal, pad, actions);
    if !view.fx.enabled {
        // A pad made while voice effects were switched on (D17.58): it stays in the bank.
        ui.label(
            RichText::new(
                pad.unavailable_reason
                    .as_deref()
                    .unwrap_or(nv_ipc::VOICE_FX_PAD_OFF),
            )
            .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
            .color(pal.warning),
        );
        return;
    }

    // The effect, from the service's list, with what it does.
    row(ui, pal, "Effect", |ui| {
        let shown = view.fx.name_of(&fx.effect);
        let known = view.fx.effect(&fx.effect).is_some() || !view.fx.loaded;
        egui::ComboBox::from_id_salt(("nv-sb-fx-effect", &pad.id))
            .selected_text(if known {
                shown
            } else {
                format!("{shown} (not found)")
            })
            .width(ui.available_width().min(240.0))
            .show_ui(ui, |ui| {
                for e in &view.fx.effects {
                    let r = ui
                        .add(egui::Button::selectable(e.id == fx.effect, e.name.clone()))
                        .on_hover_text(e.description.clone());
                    if r.clicked() && e.id != fx.effect {
                        let mut next = fx.clone();
                        next.effect = e.id.clone();
                        actions.push(send(pad.mode, next));
                    }
                }
            })
            .response
            .accessible_name("Voice effect");
    });
    if let Some(info) = view.fx.effect(&fx.effect) {
        ui.label(
            RichText::new(info.description.clone())
                .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                .color(pal.text_dim),
        );
    } else if view.fx.loaded {
        ui.label(
            RichText::new("This effect is not in the list now. Choose another, or save it again.")
                .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                .color(pal.warning),
        );
    }

    // Amount: the effect's one slider, 0 to 100 (50 is the effect's own setting).
    let amount_label = view
        .fx
        .effect(&fx.effect)
        .and_then(|e| e.amount_label.clone())
        .unwrap_or_else(|| "Amount".to_owned());
    row(ui, pal, &amount_label, |ui| {
        let id = Id::unique(("nv-sb-fx-amount", &pad.id));
        let mut v: f32 = ui.data(|d| d.get_temp(id)).unwrap_or(fx.amount);
        let range = widgets::Range {
            min: 0.0,
            max: 100.0,
            step: 1.0,
        };
        let label = format!("{amount_label} of the voice effect");
        let width = (ui.available_width() - 36.0).max(80.0);
        let r = ui
            .scope(|ui| {
                ui.set_max_width(width);
                widgets::well_slider(ui, pal, &label, &mut v, range, true, true)
            })
            .inner;
        if r.dragged() {
            ui.data_mut(|d| d.insert_temp(id, v));
        } else if r.drag_stopped() || r.changed() {
            ui.data_mut(|d| d.remove::<f32>(id));
            if (v - fx.amount).abs() > f32::EPSILON {
                let mut next = fx.clone();
                next.amount = v;
                actions.push(send(pad.mode, next));
            }
        }
        ui.label(
            RichText::new(format!("{v:.0}"))
                .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                .color(pal.text_dim),
        );
    });

    // Channel: every microphone, or one.
    row(ui, pal, "Channel", |ui| {
        let shown = match &fx.channel {
            None => "Every microphone".to_owned(),
            Some(c) if view.fx.channels.iter().any(|(id, _)| id == c) => view.fx.channel_label(c),
            Some(c) => format!("{c} (not connected)"),
        };
        egui::ComboBox::from_id_salt(("nv-sb-fx-channel", &pad.id))
            .selected_text(shown)
            .width(ui.available_width().min(240.0))
            .show_ui(ui, |ui| {
                if ui
                    .add(egui::Button::selectable(
                        fx.channel.is_none(),
                        "Every microphone",
                    ))
                    .clicked()
                    && fx.channel.is_some()
                {
                    let mut next = fx.clone();
                    next.channel = None;
                    actions.push(send(pad.mode, next));
                }
                for (id, label) in &view.fx.channels {
                    let on = fx.channel.as_deref() == Some(id.as_str());
                    if ui
                        .add(egui::Button::selectable(on, label.clone()))
                        .clicked()
                        && !on
                    {
                        let mut next = fx.clone();
                        next.channel = Some(id.clone());
                        actions.push(send(pad.mode, next));
                    }
                }
            })
            .response
            .accessible_name("Voice effect channel");
    });

    // Mode: Toggle or Hold.
    row(ui, pal, "Plays", |ui| {
        let mut sel = FX_MODES.iter().position(|m| *m == pad.mode).unwrap_or(0);
        let names: Vec<&str> = FX_MODES.iter().map(|m| mode_name(*m)).collect();
        let seg = ui
            .scope_builder(
                UiBuilder::new()
                    .accessibility_role(Role::RadioGroup)
                    .accessibility_label("Voice effect mode"),
                |ui| widgets::segmented(ui, pal, &mut sel, &names, true),
            )
            .inner;
        if seg
            .on_hover_text(
                "Toggle: press to switch the effect on, press again to switch it off. Hold: on \
                 while you hold the pad, then back as it was. If the window loses the \
                 keyboard while you hold it, it is let go.",
            )
            .changed()
        {
            actions.push(send(FX_MODES[sel], fx.clone()));
        }
    });

    tint_row(ui, pal, pad, actions);
    key_row(ui, pal, keys, slot);

    if let Some(why) = &pad.unavailable_reason {
        ui.label(
            RichText::new(format!("Unavailable: {why}"))
                .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                .color(pal.warning),
        );
    }

    ui.add_space(space::SM);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = space::XS;
        remove_button(ui, view, pal, pad, actions);
    });
}

/// What "Remove pad" remembers between the two presses.
fn remove_key(pad_id: &str) -> String {
    format!("pad:{pad_id}")
}

/// A number field's change goes to the service when it is not being dragged (typed, stepped or
/// the drag ended); while dragging the pad shows the value here only.
fn number_done(
    view: &mut SoundboardView,
    actions: &mut Vec<SbAction>,
    pad_id: &str,
    r: &look_pro::NumResponse,
    change: impl FnOnce() -> PadChange,
) {
    let dragging = r.response.dragged();
    if r.changed && dragging {
        let c = change();
        if let Some(p) = pad_mut(view, pad_id) {
            apply_local(p, &c);
        }
    } else if r.changed || r.response.drag_stopped() {
        actions.push(SbAction::Configure(change()));
    }
}

/// The pad `id` of the shown bank, to show a value while it is dragged.
fn pad_mut<'a>(view: &'a mut SoundboardView, id: &str) -> Option<&'a mut SoundboardPad> {
    let bank = view.shown_bank()?.id.clone();
    view.banks
        .iter_mut()
        .find(|b| b.id == bank)?
        .pads
        .iter_mut()
        .find(|p| p.id == id)
}

fn apply_local(p: &mut SoundboardPad, c: &PadChange) {
    if let Some(g) = c.gain_db {
        p.gain_db = g;
    }
    if let Some(v) = c.fade_in_ms {
        p.fade_in_ms = v;
    }
    if let Some(v) = c.fade_out_ms {
        p.fade_out_ms = v;
    }
    if let Some(v) = c.trim_start_ms {
        p.trim_start_ms = v;
    }
    if let Some(v) = c.trim_end_ms {
        p.trim_end_ms = Some(v);
    }
}

/// What the loudness analysis found and what the pad plays at.
fn loudness_text(p: &SoundboardPad) -> String {
    let Some(l) = &p.loudness else {
        return "Not measured yet".into();
    };
    if l.basis == SoundboardLoudnessBasis::Silence {
        return "The clip is silent".into();
    }
    let measured = match l.basis {
        SoundboardLoudnessBasis::Integrated => l.integrated_lufs,
        _ => l.max_momentary_lufs,
    };
    let gain = look_pro::format_value(l.computed_gain_db, Unit::Db);
    match (p.normalize, measured) {
        (true, Some(m)) => {
            let mut text = format!(
                "{} to {} ({})",
                look_pro::format_value(m, Unit::Lufs),
                look_pro::format_value(l.target_lufs, Unit::Lufs),
                gain
            );
            if l.ceiling_limited {
                text.push_str(&format!(
                    ", held back by the {:.1} dBTP peak ceiling",
                    l.ceiling_dbtp
                ));
            } else if l.gain_capped {
                text.push_str(", held back by the +12 dB limit");
            }
            if l.basis == SoundboardLoudnessBasis::RmsFallback {
                text.push_str(". Very short clip: measured roughly");
            }
            text
        }
        (false, Some(m)) => format!("{} as recorded", look_pro::format_value(m, Unit::Lufs)),
        _ => "Not measured yet".into(),
    }
}

/// The pad's key from the keymap, and the way to change it.
fn key_row(ui: &mut Ui, pal: &Palette, keys: &mut Keys, slot: u8) {
    let text = match (
        super::keys::SLOT_KEYS.get(usize::from(slot)),
        slot_key_text(keys, slot),
    ) {
        (Some(_), Some(k)) => k,
        (Some(_), None) => "No key set".to_owned(),
        (None, _) => "Pads 1 to 12 can have keys".to_owned(),
    };
    row(ui, pal, "Key", |ui| {
        ui.label(
            RichText::new(text)
                .font(look_pro::font(ui.ctx(), Weight::Medium, size::LABEL))
                .color(pal.text),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if look::action_button(ui, pal, "Change keys\u{2026}")
                .on_hover_text("Opens the key editor; the pads are under Soundboard")
                .clicked()
            {
                keys.editor.open();
            }
        });
    });
}

/// The trim: a bar of the clip's length with a handle at each end, and the two times as numbers.
#[allow(clippy::too_many_arguments)]
fn trim(
    ui: &mut Ui,
    view: &mut SoundboardView,
    pal: &Palette,
    pad: &SoundboardPad,
    len: u64,
    now: f64,
    actions: &mut Vec<SbAction>,
) {
    let change = || PadChange::of(&pad.id);
    let start = pad.trim_start_ms.min(len);
    let end = pad.trim_end_ms.unwrap_or(len).clamp(start, len);
    let width = ui.available_width().max(120.0);
    let (bar, _) = ui.allocate_exact_size(vec2(width, 36.0), Sense::hover());
    let x_of = |ms: u64| bar.left() + bar.width() * (ms as f32 / len as f32);
    let ms_of = |x: f32| (((x - bar.left()) / bar.width()).clamp(0.0, 1.0) * len as f32) as u64;
    let painter = ui.painter();
    painter.rect_filled(bar, CornerRadius::same(RADIUS_SM), pal.well);
    let kept = Rect::from_min_max(pos2(x_of(start), bar.top()), pos2(x_of(end), bar.bottom()));
    painter.rect_filled(kept, CornerRadius::same(2), pal.accent.gamma_multiply(0.25));
    if pad.waveform.is_empty() {
        painter.hline(
            bar.x_range(),
            bar.center().y,
            Stroke::new(1.0, pal.text_faint.gamma_multiply(0.35)),
        );
    } else {
        let count = pad.waveform.len() as f32;
        let stroke_w = (bar.width() / count * 0.72).clamp(1.2, 3.0);
        let half_max = (bar.height() * 0.44).max(2.0);
        for (idx, &(min_v, max_v)) in pad.waveform.iter().enumerate() {
            let x = bar.left() + (idx as f32 + 0.5) * bar.width() / count;
            let amp = min_v.abs().max(max_v.abs()).clamp(0.04, 1.0);
            let half_h = (amp * half_max).max(1.5);
            let col = if x >= kept.left() && x <= kept.right() {
                pal.accent
            } else {
                pal.text_faint.gamma_multiply(0.5)
            };
            painter.line_segment(
                [
                    pos2(x, bar.center().y - half_h),
                    pos2(x, bar.center().y + half_h),
                ],
                Stroke::new(stroke_w, col),
            );
        }
    }
    // Where it plays now.
    if let Some(v) = view.voice(&pad.id, now) {
        let x = x_of(start + view.position_ms(v, now));
        painter.vline(x, bar.y_range(), Stroke::new(1.0, pal.text));
    }
    for (name, at, is_start) in [
        ("Trim start handle", start, true),
        ("Trim end handle", end, false),
    ] {
        let x = x_of(at);
        let r = Rect::from_center_size(pos2(x, bar.center().y), vec2(10.0, bar.height()));
        let id = ui.scope_id().with(("nv-sb-trim", &pad.id, is_start));
        let resp = ui.interact(r, id, Sense::click_and_drag());
        if resp.hovered() || resp.dragged() {
            ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
        }
        let colour = if resp.dragged() || resp.hovered() {
            pal.accent
        } else {
            pal.text_dim
        };
        ui.painter().rect_filled(
            Rect::from_center_size(pos2(x, bar.center().y), vec2(3.0, bar.height())),
            CornerRadius::same(1),
            colour,
        );
        widgets::focus_ring(ui, pal, r, 2, &resp);
        if resp.has_focus() {
            ui.memory_mut(|m| {
                m.set_focus_lock_filter(
                    id,
                    EventFilter {
                        horizontal_arrows: true,
                        ..Default::default()
                    },
                );
            });
            let shift = ui.input(|i| i.modifiers.shift);
            let mods = if shift {
                Modifiers::SHIFT
            } else {
                Modifiers::NONE
            };
            let step = if shift {
                (len / 20).max(500)
            } else {
                (len / 100).clamp(25, 250)
            };
            let next_ms = ui.input_mut(|i| {
                if i.consume_key(mods, Key::ArrowLeft) {
                    Some(at.saturating_sub(step))
                } else if i.consume_key(mods, Key::ArrowRight) {
                    Some(at.saturating_add(step).min(len))
                } else if i.consume_key(Modifiers::NONE, Key::Home) {
                    Some(if is_start { 0 } else { start })
                } else if i.consume_key(Modifiers::NONE, Key::End) {
                    Some(if is_start { end } else { len })
                } else {
                    None
                }
            });
            if let Some(ms) = next_ms {
                let c = if is_start {
                    PadChange {
                        trim_start_ms: Some(ms.min(end)),
                        ..change()
                    }
                } else {
                    PadChange {
                        trim_end_ms: Some(ms.max(start).min(len)),
                        ..change()
                    }
                };
                if let Some(p) = pad_mut(view, &pad.id) {
                    apply_local(p, &c);
                }
                actions.push(SbAction::Configure(c));
            }
        }
        if let Some(p) = resp.interact_pointer_pos().filter(|_| resp.dragged()) {
            let ms = ms_of(p.x);
            let c = if is_start {
                PadChange {
                    trim_start_ms: Some(ms.min(end)),
                    ..change()
                }
            } else {
                PadChange {
                    trim_end_ms: Some(ms.max(start)),
                    ..change()
                }
            };
            if let Some(p) = pad_mut(view, &pad.id) {
                apply_local(p, &c);
            }
        }
        if resp.drag_stopped() {
            let p = view.pad(&pad.id);
            let c = if is_start {
                PadChange {
                    trim_start_ms: p.map(|p| p.trim_start_ms),
                    ..change()
                }
            } else {
                PadChange {
                    trim_end_ms: p.and_then(|p| p.trim_end_ms),
                    ..change()
                }
            };
            actions.push(SbAction::Configure(c));
        }
        resp.widget_info(|| {
            let mut info = WidgetInfo::labeled(Role::Slider, true, name);
            info.value = Some(at as f64);
            info.current_text_value = Some(length_text(at));
            info
        });
        ui.ctx().accesskit_node_builder(resp.id, |node| {
            node.set_min_numeric_value(0.0);
            node.set_max_numeric_value(len as f64);
        });
    }
    row(ui, pal, "Trim", |ui| {
        let spec = NumSpec::new(Unit::Ms, 0.0, len as f64);
        let mut s = start as f64;
        let r = look_pro::num_field(
            ui,
            pal,
            ("nv-sb-trim-start", &pad.id),
            "Trim start",
            &mut s,
            &spec,
            FIELD,
        );
        number_done(view, actions, &pad.id, &r, || PadChange {
            trim_start_ms: Some((s.round() as u64).min(end)),
            ..change()
        });
        let mut e = end as f64;
        let r = look_pro::num_field(
            ui,
            pal,
            ("nv-sb-trim-end", &pad.id),
            "Trim end",
            &mut e,
            &spec,
            FIELD,
        );
        number_done(view, actions, &pad.id, &r, || PadChange {
            trim_end_ms: Some((e.round() as u64).max(start)),
            ..change()
        });
    });
    if let Some(ms) = played_ms(pad) {
        ui.label(
            RichText::new(format!("Plays {}", length_text(ms)))
                .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                .color(pal.text_dim),
        );
    }
}
