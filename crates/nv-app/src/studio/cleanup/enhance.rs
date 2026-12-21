//! Enhance voice inside Clean up (research 06 §7.1–7.2, phase E3):
//! one-click `"Enhance take"`, `"Preview 10 s"` around the playhead with `"Loudness-matched A/B"`
//! audition toggle, `0%`–`100%` strength slider, live progress bar + `"Cancel"`, CPU/GPU active
//! device line, and per-track `"Original"` | `"Enhanced"` selectors (`versions.rs`).
//!
//! Pure panel signature `fn(&mut Ui, &mut StudioView, &Palette, &mut Vec<StudioAction>)`, zero
//! service calls, zero idle repaints, zero `"AI"` wording, globally unique AccessKit names.

use super::super::state::{StudioAction, StudioView};
use super::super::versions::{
    EnhanceAction, ab_match_gain_db, active_device_line, enhance_blocked, preview_blocked,
    versions_section,
};
use crate::look::{self, Palette, RADIUS_SM};
use crate::look_pro::{self, Weight, size, space};
use crate::widgets;
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, Label, Layout, Rect, RichText, Role, Sense, Ui,
    UiBuilder, WidgetInfo, pos2, vec2,
};
use nv_ipc::ProcessingState;

/// Draws the Enhance voice section at the bottom of the Clean up drawer.
pub fn show(ui: &mut Ui, view: &mut StudioView, pal: &Palette, actions: &mut Vec<StudioAction>) {
    view.enhance.settle();
    let shown = view.shown_take().map(str::to_owned);
    if view.enhance.needs_status(shown.as_deref()) {
        actions.push(StudioAction::Enhance(EnhanceAction::RefreshStatus));
    }

    ui.add_space(space::MD);
    let w = ui.available_width();
    let (rule, _) = ui.allocate_exact_size(vec2(w, 1.0), Sense::hover());
    ui.painter().rect_filled(rule, 0.0, pal.hairline);
    ui.add_space(space::SM);

    ui.scope_builder(
        UiBuilder::new()
            .accessibility_role(Role::Group)
            .accessibility_label("Enhance voice"),
        |ui| {
            ui.with_layout(Layout::top_down(Align::Min), |ui| {
                ui.spacing_mut().item_spacing = vec2(space::SM, space::SM);
                look_pro::region_heading(ui, pal, "Enhance voice");

                strength_row(ui, view, pal, actions);
                listen_enhanced_row(ui, view, pal, shown.as_deref(), actions);
                preview_and_ab_row(ui, view, pal, shown.as_deref(), actions);
                enhance_action_or_progress(ui, view, pal, shown.as_deref(), actions);

                let device_line = active_device_line(view);
                let is_wait = view
                    .enhance
                    .active_job_for(shown.as_deref())
                    .is_some_and(|j| j.state == ProcessingState::WaitingForRecording);
                note(
                    ui,
                    &device_line,
                    if is_wait { pal.warning } else { pal.text_dim },
                );

                if let Some((text, ok)) = &view.enhance.note {
                    note(ui, text, if *ok { pal.success } else { pal.text_dim });
                }

                versions_section(ui, view, pal, actions);
            });
        },
    );
    ui.add_space(space::SM);
}

fn strength_row(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    actions: &mut Vec<StudioAction>,
) {
    let mut pct = (view.enhance.strength.clamp(0.0, 1.0) * 100.0).round() as i32;
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(vec2(68.0, space::CONTROL), Sense::hover());
        ui.painter().text(
            pos2(rect.left(), rect.center().y),
            Align2::LEFT_CENTER,
            "Strength",
            look_pro::font(ui.ctx(), Weight::Regular, size::SMALL),
            pal.text_dim,
        );
        let slider = egui::Slider::new(&mut pct, 0..=100)
            .suffix(" %")
            .step_by(1.0);
        let resp = ui.add(slider).accessible_name("Enhance strength");
        if resp.changed() {
            view.enhance.strength = (pct as f32 / 100.0).clamp(0.0, 1.0);
            if view.listen_enhanced {
                actions.push(StudioAction::ListenEnhancedStrength(view.enhance.strength));
            } else if !resp.dragged() {
                actions.push(StudioAction::Enhance(EnhanceAction::SetStrength(
                    view.enhance.strength,
                )));
            }
        }
        // While "Listen enhanced" is on nothing is written; "Keep enhanced version" saves it (F8).
        if resp.drag_stopped() && !view.listen_enhanced {
            actions.push(StudioAction::Enhance(EnhanceAction::SetStrength(
                (pct as f32 / 100.0).clamp(0.0, 1.0),
            )));
        }
    });
}

fn listen_enhanced_row(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    shown: Option<&str>,
    actions: &mut Vec<StudioAction>,
) {
    let mut listen_on =
        view.listen_enhanced && shown.is_some() && view.listen_enhanced_take.as_deref() == shown;
    let listen_blocked = view.is_live() || shown.is_none();
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = space::XS;
        let chk = ui
            .add_enabled(
                !listen_blocked,
                egui::Checkbox::new(&mut listen_on, "Listen enhanced while playing"),
            )
            .on_hover_text(
                "Audition voice enhancement live during playback without writing to take files",
            );
        if chk.changed() {
            actions.push(StudioAction::ListenEnhanced(listen_on));
        }

        let keep_blocked = enhance_blocked(view);
        let keep_resp = look::action_button_enabled(
            ui,
            pal,
            "Keep enhanced version",
            "Keep enhanced version",
            keep_blocked.is_none(),
        );
        let keep_resp = match &keep_blocked {
            Some(why) => keep_resp.on_disabled_hover_text(why),
            None => keep_resp.on_hover_text(
                "Save a permanent non-destructive enhanced version (originals stay untouched)",
            ),
        };
        if keep_resp.clicked() {
            actions.push(StudioAction::KeepEnhancedVersion);
        }
    });
    if let Some(warn) = view
        .listen_enhanced_warning
        .as_deref()
        .filter(|_| listen_on)
    {
        note(ui, warn, pal.warning);
    }
}

fn preview_and_ab_row(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    shown: Option<&str>,
    actions: &mut Vec<StudioAction>,
) {
    let playing = view.enhance.is_preview_playing(shown);
    let p_blocked = preview_blocked(view);
    let can_ab = view.enhance.preview_for(shown).is_some() || view.enhance.has_any_enhanced(shown);

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = space::XS;
        let label = if playing {
            "Stop preview"
        } else {
            "Preview 10 s"
        };
        let r = look::action_button_enabled(ui, pal, label, label, p_blocked.is_none());
        let r = match &p_blocked {
            Some(why) => r.on_disabled_hover_text(why),
            None => r,
        };
        if r.clicked() {
            actions.push(StudioAction::Enhance(if playing {
                EnhanceAction::StopPreview
            } else {
                EnhanceAction::Preview10s
            }));
        }

        let mut ab_idx = usize::from(view.enhance.ab_enhanced);
        if ab_segmented(ui, pal, &mut ab_idx, can_ab) {
            actions.push(StudioAction::Enhance(EnhanceAction::SetAbEnhanced(
                ab_idx == 1,
            )));
        }
    });

    // Only an audition that is matched can say so: after Enhance take the switch between A and B
    // is not matched (D35), so the choice is not shown then.
    if view.enhance.preview_for(shown).is_none() {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        let mut matched = view.enhance.loudness_matched;
        if ui.checkbox(&mut matched, "Loudness-matched A/B").changed() {
            actions.push(StudioAction::Enhance(EnhanceAction::SetLoudnessMatched(
                matched,
            )));
        }
        if matched
            && let Some((orig, enh)) = view.enhance.preview_for(shown).and_then(|p| p.lufs_pair)
            && orig.is_finite()
            && enh.is_finite()
            && orig > -70.0
            && enh > -70.0
        {
            // What the service applies: scaled with Strength, on the side that is heard.
            let cut = ab_match_gain_db(orig, enh, view.enhance.strength, view.enhance.ab_enhanced);
            let text = if cut < -0.05 {
                format!("Loudness matched ({cut:.1} dB)")
            } else {
                "Loudness matched".into()
            };
            ui.label(
                RichText::new(text)
                    .font(look_pro::font(ui.ctx(), Weight::Regular, size::CAPTION))
                    .color(pal.text_dim),
            );
        }
    });
}

fn ab_segmented(ui: &mut Ui, pal: &Palette, selected: &mut usize, enabled: bool) -> bool {
    let options = [("A", "A: Original"), ("B", "B: Enhanced")];
    let font = look_pro::font(ui.ctx(), Weight::Medium, size::SMALL);
    let w_each = 28.0;
    let total = vec2(w_each * 2.0 + 4.0, space::CONTROL);
    let (outer, resp) = ui.allocate_exact_size(total, Sense::hover());
    ui.painter()
        .rect_filled(outer, CornerRadius::same(RADIUS_SM), pal.well);
    let mut x = outer.left() + 2.0;
    let mut changed = false;
    for (i, (short, a11y)) in options.iter().enumerate() {
        let r = Rect::from_min_size(
            pos2(x, outer.top() + 2.0),
            vec2(w_each, outer.height() - 4.0),
        );
        x += w_each;
        let seg = ui.interact(
            r,
            resp.id.with(i),
            if enabled {
                Sense::click()
            } else {
                Sense::hover()
            },
        );
        if enabled && seg.clicked() && *selected != i {
            *selected = i;
            changed = true;
        }
        let on = *selected == i;
        let (bg, fg) = if on && enabled {
            (pal.accent, pal.on_accent)
        } else if on {
            (pal.raised, pal.text_dim)
        } else if seg.hovered() && enabled {
            (pal.hover, pal.text)
        } else {
            (
                Color32::TRANSPARENT,
                if enabled {
                    pal.text_dim
                } else {
                    pal.text_faint
                },
            )
        };
        ui.painter()
            .rect_filled(r, CornerRadius::same(RADIUS_SM - 2), bg);
        ui.painter()
            .text(r.center(), Align2::CENTER_CENTER, *short, font.clone(), fg);
        widgets::focus_ring(ui, pal, r, RADIUS_SM - 2, &seg);
        seg.widget_info(|| WidgetInfo::selected(Role::RadioButton, enabled, on, *a11y));
        if !enabled {
            let _ = seg.on_hover_text("Run Preview 10 s or Enhance take first.");
        }
    }
    changed
}

fn enhance_action_or_progress(
    ui: &mut Ui,
    view: &StudioView,
    pal: &Palette,
    shown: Option<&str>,
    actions: &mut Vec<StudioAction>,
) {
    if let Some(job) = view.enhance.active_job_for(shown) {
        let heading = match job.state {
            ProcessingState::WaitingForRecording => "Waiting for the recording to finish",
            _ if job.preview => "Enhancing preview",
            _ => "Enhancing take",
        };
        note(ui, &format!("{heading}\u{2026}"), pal.text);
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
                let mut info = WidgetInfo::labeled(Role::ProgressIndicator, true, heading);
                info.value = job.fraction.map(f64::from);
                info.current_text_value = Some(format!("{:.0}%", f * 100.0));
                info
            });
            ui.ctx().accesskit_node_builder(bar.id, |node| {
                node.set_min_numeric_value(0.0);
                node.set_max_numeric_value(1.0);
            });
            if look::action_button(ui, pal, "Cancel").clicked() {
                actions.push(StudioAction::Enhance(EnhanceAction::Cancel));
            }
        });
        return;
    }

    let blocked = enhance_blocked(view);
    let r = ui.add_enabled(
        blocked.is_none(),
        look::primary_button(pal, "Enhance take").min_size(vec2(0.0, space::CONTROL)),
    );
    let r = match &blocked {
        Some(why) => r.on_disabled_hover_text(why),
        None => r,
    };
    if r.clicked() {
        actions.push(StudioAction::Enhance(EnhanceAction::EnhanceTake));
    }
}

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
