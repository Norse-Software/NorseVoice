//! The soundboard in the Recording studio (soundboard.md F3 and F4, D17.33): the pad row right
//! over the transport, and the soundboard's strip in the mixer.
//!
//! ```text
//! +- Pad row -----------------------------------------------------------------------------+
//! | [1 Default][2] | [> Applause   F13][> Drum roll  F14][o Rain loop  F15] ... | [Stop all] |
//! +---------------------------------------------------------------------------------------+
//! ```
//!
//! **The same soundboard as the tab.** Everything here reads the one [`SoundboardView`] and asks
//! with the same [`SbAction`]s as the Soundboard tab and its own window: a pad is pressed as on
//! the tab (`grid::pad_input`: a click plays or stops a toggle or loop, a Hold pad plays while
//! held, a right click plays it in the headphones only), the banks switch the shown bank of the
//! tab too, and the level and Mute are the soundboard bus's. Nothing is kept twice.
//!
//! **Who draws what.** The studio draws both in its own layout: [`show`] in the place
//! `layout.rs` leaves over the transport, and [`strip`] in the mixer (`mixer::show_with`). The app
//! lends the studio the soundboard for the frame ([`Host`]); what the row and the strip ask for
//! goes back to the app with the soundboard's other asks, and "Open Soundboard tab" is a request
//! to the app ([`Host::open_tab`]), not a key press. Without a host (some tests) neither is drawn.
//!
//! **Room.** The row takes its height from the tracks, never from the mixer or the teleprompter
//! (D17.38), and stays away when the tracks would lose their last whole track (`layout.rs`). In
//! a compact window, or when the full row does not fit, each pad shows its icon and name only.
//! More pads than fit scroll sideways. Only pads with a sound are shown; empty slots are filled
//! on the Soundboard tab.
//!
//! **Cost.** The row is drawn when the window draws anyway; while a pad plays it asks for a frame
//! every [`PROGRESS_INTERVAL`] for its progress stripe, and for nothing at all at rest (CONTRIBUTING.md
//! §5). Playing a pad needs no lease of its own: the service starts the playback engine for the
//! sound and lets it go a few seconds after it ends.

use super::kit;
use crate::icons::Icon;
use crate::look::{Palette, RADIUS_SM};
use crate::look_pro::{self, Weight, size, space};
use crate::soundboard::grid::{mode_icon, pad_info, pad_input, pad_tip, tint_colour};
use crate::soundboard::keys::slot_key_text;
use crate::soundboard::state::PROGRESS_INTERVAL;
use crate::soundboard::{self, SbAction, SoundboardView};
use crate::studio::keymap::Keys;
use crate::widgets;
use eframe::egui::{
    self, Align, CornerRadius, Layout, Rect, Role, ScrollArea, Sense, Stroke, StrokeKind, Ui,
    UiBuilder, pos2, vec2,
};
use nv_ipc::SoundboardPad;

/// Space inside the row's card.
const INSET: f32 = 6.0;
/// Space inside the slim row's card: room for one control line.
const INSET_SLIM: f32 = 3.0;
/// A pad in the row is at least this wide (slim: icon and name).
const CELL_MIN: f32 = 112.0;
/// A slim pad is at least this wide.
const CELL_MIN_SLIM: f32 = 92.0;
/// A pad in the row is at most this wide.
const CELL_MAX: f32 = 200.0;
/// The row has room for eight pads across (1 × 8); more share it, then scroll.
const ACROSS: f32 = 8.0;
/// The text of the row when the board has no sounds yet.
pub const EMPTY: &str = "No sounds yet \u{2014} add them in the Soundboard tab";

/// The soundboard, lent to the studio for one frame by the app: what the pad row and the
/// mixer's strip read and change, and what they ask for.
pub struct Host<'a> {
    /// The one soundboard of the window (the tab's, the own window's).
    pub view: &'a mut SoundboardView,
    /// What the row and the strip ask for; the app carries it out with the soundboard's other
    /// asks after the frame (`soundboard_frame`).
    pub asked: &'a mut Vec<SbAction>,
    /// "Open Soundboard tab" was clicked: the app goes to the tab.
    pub open_tab: bool,
}

impl<'a> Host<'a> {
    /// The soundboard for this frame, nothing asked yet.
    pub fn new(view: &'a mut SoundboardView, asked: &'a mut Vec<SbAction>) -> Self {
        Host {
            view,
            asked,
            open_tab: false,
        }
    }

    /// The studio shows the soundboard before its tab was ever opened: read it once.
    fn load(&mut self) {
        if !self.view.loaded && !self.asked.iter().any(|a| matches!(a, SbAction::Load)) {
            self.asked.push(SbAction::Load);
        }
    }
}

/// The pad row in `rect` (`slim`: icon and name only), drawn in the studio's own layout. While a
/// pad plays it asks for a frame every [`PROGRESS_INTERVAL`] for the progress stripes, and for
/// nothing at rest.
pub(crate) fn show(
    ui: &mut Ui,
    rect: Rect,
    slim: bool,
    host: &mut Host<'_>,
    keys: &Keys,
    pal: &Palette,
) {
    host.load();
    let now = ui.input(|i| i.time);
    let mut c = ui.new_child(
        UiBuilder::new()
            .id_salt("nv-studio-pad-row")
            .max_rect(rect)
            .layout(Layout::left_to_right(Align::Center)),
    );
    c.set_clip_rect(rect.intersect(ui.clip_rect()));
    row(&mut c, rect, slim, host, keys, pal, now);
    if host.view.any_playing(now) {
        ui.ctx()
            .request_repaint_after_secs(PROGRESS_INTERVAL as f32);
    }
}

/// The mixer's soundboard strip in `rect`, drawn by the mixer (`mixer::show_with`).
pub(crate) fn strip(ui: &mut Ui, rect: Rect, host: &mut Host<'_>, pal: &Palette) {
    host.load();
    super::mixer::soundboard_strip(ui, pal, rect, host.view, host.asked);
}

/// The pads of the shown bank that have a sound, in slot order.
fn pads(view: &SoundboardView) -> Vec<SoundboardPad> {
    let mut v: Vec<SoundboardPad> = view
        .shown_bank()
        .map(|b| {
            b.pads
                .iter()
                .filter(|p| p.slot.is_some())
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    v.sort_by_key(|p| p.slot);
    v
}

/// The row in `rect`: the banks on the left, Stop all on the right, the pads between.
fn row(
    ui: &mut Ui,
    rect: Rect,
    slim: bool,
    host: &mut Host<'_>,
    keys: &Keys,
    pal: &Palette,
    now: f64,
) {
    let view = &mut *host.view;
    let out = &mut *host.asked;
    let open_tab = &mut host.open_tab;
    widgets::card_face(ui, pal, rect);
    let mut group = ui.new_child(
        UiBuilder::new()
            .id_salt("nv-pad-row")
            .max_rect(rect)
            .layout(Layout::left_to_right(Align::Center))
            .accessibility_role(Role::Group)
            .accessibility_label("Pad row"),
    );
    widgets::group_bounds(&group, rect);
    let inner = rect.shrink(if slim { INSET_SLIM } else { INSET });
    let line = Rect::from_center_size(inner.center(), vec2(inner.width(), space::CONTROL));

    if !view.loaded {
        quiet(&mut group, pal, line, "Reading the soundboard\u{2026}");
        return;
    }
    if !view.status.available {
        let why = view
            .status
            .reason
            .clone()
            .unwrap_or_else(|| "it failed".into());
        let mut r = group.new_child(
            UiBuilder::new()
                .max_rect(line)
                .layout(Layout::right_to_left(Align::Center)),
        );
        soundboard::retry(&mut r, pal, &why, out);
        return;
    }
    if view.first_run() {
        if empty(&mut group, pal, line) {
            *open_tab = true;
        }
        return;
    }

    // Stop all on the right.
    let mut right = group.new_child(
        UiBuilder::new()
            .id_salt("nv-pad-row-right")
            .max_rect(line)
            .layout(Layout::right_to_left(Align::Center)),
    );
    if kit::tool_button(&mut right, pal, Some(Icon::Stop), "Stop all", !slim, None)
        .on_hover_text(
            match keys.map.keys_for(nv_keys::Action::SoundboardStopAll) {
                [k, ..] => format!("Stops every pad with a short fade ({k})"),
                [] => "Stops every pad with a short fade".to_owned(),
            },
        )
        .clicked()
    {
        out.push(SbAction::StopAll);
    }
    let right_edge = right.min_rect().left() - space::SM;

    // The banks on the left: the shown one with its name, the others by number.
    let mut left = group.new_child(
        UiBuilder::new()
            .id_salt("nv-pad-row-banks")
            .max_rect(Rect::from_min_max(
                line.min,
                pos2(right_edge, line.bottom()),
            ))
            .layout(Layout::left_to_right(Align::Center)),
    );
    left.spacing_mut().item_spacing.x = 2.0;
    let shown = view.shown_bank().map(|b| b.id.clone());
    let many = view.banks.len() > 1;
    for (i, b) in view.banks.clone().iter().enumerate() {
        let on = shown.as_deref() == Some(b.id.as_str());
        if !many && slim {
            break;
        }
        let text = if on && !slim {
            format!("{} {}", i + 1, b.name)
        } else {
            format!("{}", i + 1)
        };
        let name = format!("Bank {}, {}", i + 1, b.name);
        let resp = soundboard::bank_tab(&mut left, pal, &text, &name, on).on_hover_text(&name);
        if resp.clicked() && !on {
            out.push(SbAction::SelectBank(b.id.clone()));
        }
    }
    let banks_edge = if view.banks.is_empty() || (!many && slim) {
        line.left()
    } else {
        left.min_rect().right() + space::SM
    };

    // The pads between.
    let area = Rect::from_min_max(
        pos2(banks_edge, inner.top()),
        pos2(right_edge, inner.bottom()),
    );
    if area.width() < 40.0 {
        return;
    }
    let list = pads(view);
    if list.is_empty() {
        quiet(
            &mut group,
            pal,
            Rect::from_min_max(
                pos2(area.left(), line.top()),
                pos2(area.right(), line.bottom()),
            ),
            "This bank has no sounds. Pick another bank, or add sounds in the Soundboard tab.",
        );
        return;
    }
    let gap = space::XS;
    let min = if slim { CELL_MIN_SLIM } else { CELL_MIN };
    // Eight across (1 × 8); more pads share the width down to the smallest pad, then scroll.
    let across = (list.len() as f32).max(ACROSS);
    let cell_w = ((area.width() - gap * (across - 1.0)) / across).clamp(min, CELL_MAX);
    let total = list.len() as f32 * (cell_w + gap) - gap;
    let mut strip = group.new_child(
        UiBuilder::new()
            .id_salt("nv-pad-row-pads")
            .max_rect(area)
            .layout(Layout::left_to_right(Align::Center)),
    );
    strip.set_clip_rect(area.intersect(rect));
    // A scrollbar over the pads, not under them: the row keeps its height.
    strip.style_mut().spacing.scroll = egui::style::ScrollStyle::floating();
    let draw = |ui: &mut Ui, view: &mut SoundboardView, out: &mut Vec<SbAction>| {
        ui.spacing_mut().item_spacing.x = gap;
        for p in &list {
            let (r, _) = ui.allocate_exact_size(vec2(cell_w, area.height()), Sense::hover());
            cell(ui, r, p, slim, view, pal, keys, now, out);
        }
    };
    if total > area.width() + 0.5 {
        ScrollArea::horizontal()
            .id_salt("nv-pad-row-scroll")
            .auto_shrink([false, false])
            .show(&mut strip, |ui| draw(ui, view, out));
    } else {
        draw(&mut strip, view, out);
    }
}

/// One pad in the row: its colour as a stripe on the left, the play mode's icon and its name, its
/// key on the right (not in the slim row), and while it plays an accent edge and a progress
/// stripe at the bottom.
#[allow(clippy::too_many_arguments)]
fn cell(
    ui: &mut Ui,
    rect: Rect,
    p: &SoundboardPad,
    slim: bool,
    view: &mut SoundboardView,
    pal: &Palette,
    keys: &Keys,
    now: f64,
    out: &mut Vec<SbAction>,
) {
    let Some(slot) = p.slot else {
        return;
    };
    let id = ui.scope_id().with(("nv-pad-row-pad", &p.id));
    let resp = ui.interact(rect, id, Sense::click());
    pad_input(ui, &resp, slot, p, view, now, out);
    let voice = view.voice(&p.id, now).cloned();
    let playing = voice.is_some();
    let progress = voice.as_ref().and_then(|v| view.progress(v, now));
    let key = slot_key_text(keys, slot);
    if ui.is_rect_visible(rect) {
        let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
        let fill = if resp.hovered() || resp.is_pointer_button_down_on() {
            pal.hover
        } else {
            pal.raised
        };
        painter.rect_filled(rect, CornerRadius::same(RADIUS_SM), fill);
        if let Some(c) = tint_colour(pal, p.tint) {
            let stripe = Rect::from_min_size(rect.min, vec2(3.0, rect.height()));
            painter.rect_filled(
                stripe,
                CornerRadius {
                    nw: RADIUS_SM,
                    sw: RADIUS_SM,
                    ne: 0,
                    se: 0,
                },
                c,
            );
        }
        let edge = if playing {
            Some(Stroke::new(2.0, pal.accent))
        } else if p.unavailable_reason.is_some() {
            Some(Stroke::new(1.0, pal.warning.gamma_multiply(0.7)))
        } else {
            None
        };
        if let Some(s) = edge {
            painter.rect_stroke(rect, CornerRadius::same(RADIUS_SM), s, StrokeKind::Inside);
        }
        let inner = rect.shrink2(vec2(space::SM + 2.0, 0.0));
        let cy = rect.center().y;
        let icon = 14.0;
        let r = Rect::from_center_size(pos2(inner.left() + icon / 2.0, cy), vec2(icon, icon));
        let tone = if p.unavailable_reason.is_some() {
            pal.warning
        } else {
            pal.text_dim
        };
        mode_icon(p.mode)
            .image_as(icon, tone, playing)
            .paint_at(ui, r);
        let mut right = inner.right();
        if !slim && let Some(k) = &key {
            let caption = look_pro::font(ui.ctx(), Weight::Regular, size::CAPTION);
            let w = look_pro::tabular_width(ui.ctx(), &caption, k);
            if inner.width() - icon - w > 56.0 {
                look_pro::paint_tabular(
                    &painter,
                    pos2(right, cy),
                    Align::Max,
                    k,
                    &caption,
                    pal.text_faint,
                );
                right -= w + space::SM;
            }
        }
        let left = r.right() + space::XS + 2.0;
        let colour = if p.unavailable_reason.is_some() {
            pal.text_dim
        } else {
            pal.text
        };
        let font = look_pro::font(ui.ctx(), Weight::Medium, size::LABEL);
        let mut job = egui::text::LayoutJob::simple_singleline(p.label.clone(), font, colour);
        job.wrap = egui::text::TextWrapping::truncate_at_width((right - left).max(8.0));
        let g = painter.layout_job(job);
        painter.galley(pos2(left, cy - g.size().y / 2.0), g, colour);
        if let Some(f) = progress {
            let bar = Rect::from_min_max(
                pos2(rect.left() + 5.0, rect.bottom() - 5.0),
                pos2(rect.right() - 5.0, rect.bottom() - 3.0),
            );
            painter.rect_filled(bar, CornerRadius::same(1), pal.well);
            painter.rect_filled(
                Rect::from_min_max(bar.min, pos2(bar.left() + bar.width() * f, bar.bottom())),
                CornerRadius::same(1),
                pal.accent,
            );
        }
    }
    widgets::focus_ring(ui, pal, rect, RADIUS_SM, &resp);
    pad_info(&resp, slot, p, playing);
    resp.on_hover_text(pad_tip(p, key.as_deref()));
}

/// A quiet line in `rect`.
fn quiet(ui: &mut Ui, pal: &Palette, rect: Rect, text: &str) {
    let mut c = ui.new_child(
        UiBuilder::new()
            .max_rect(rect)
            .layout(Layout::left_to_right(Align::Center)),
    );
    c.add_space(space::XS);
    c.add(
        egui::Label::new(
            egui::RichText::new(text)
                .font(look_pro::font(c.ctx(), Weight::Regular, size::SMALL))
                .color(pal.text_dim),
        )
        .truncate(),
    );
}

/// The empty board: what to do, and a button that goes to the Soundboard tab. Returns true when
/// the button was clicked.
fn empty(ui: &mut Ui, pal: &Palette, line: Rect) -> bool {
    let mut c = ui.new_child(
        UiBuilder::new()
            .max_rect(line)
            .layout(Layout::left_to_right(Align::Center)),
    );
    c.spacing_mut().item_spacing.x = space::SM;
    c.add_space(space::XS);
    let button_w = 170.0;
    let room = (line.width() - button_w - space::MD).max(40.0);
    c.scope(|c| {
        c.set_max_width(room);
        c.add(
            egui::Label::new(
                egui::RichText::new(EMPTY)
                    .font(look_pro::font(c.ctx(), Weight::Regular, size::SMALL))
                    .color(pal.text_dim),
            )
            .truncate(),
        )
        .on_hover_text(EMPTY);
    });
    kit::tool_button(&mut c, pal, None, "Open Soundboard tab", true, None)
        .on_hover_text("Go to the Soundboard tab (Ctrl+3)")
        .clicked()
}
