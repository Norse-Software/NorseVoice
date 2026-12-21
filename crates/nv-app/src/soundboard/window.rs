//! "Pop out": the soundboard in a compact window of its own, titled [`TITLE`] so window rules can
//! float or pin it (research 07, 9.1 and 9.2; `docs/hyprland.md`). It has the banks, Stop all, the
//! pads and the level, and no editing; opaque like the prompter's window. Closing it (the window
//! manager's close or "Back to tab") brings the soundboard back to its tab. It has the soundboard's
//! keys while it has the keyboard, and draws on a timer only while a pad plays. (The studio's pad
//! row and mixer strip are drawn by the studio itself, `crate::studio::padrow`.)

use super::state::{SbAction, SoundboardView};
use super::{Env, bank_bar, grid, keys, level};
use crate::look::Palette;
use crate::look_pro::space;
use crate::studio::kit;
use eframe::egui::{
    self, Align, Context, Key, Layout, Modifiers, Rect, Role, Sense, Ui, UiBuilder,
    ViewportBuilder, ViewportClass, ViewportId, pos2, vec2,
};
use nv_keys::StudioState;

/// The window's title; window rules match it.
pub const TITLE: &str = "Voice Soundboard";
/// Its size when it opens: compact, 360 to 440 wide in research 07 plus room for four columns.
const WINDOW_SIZE: [f32; 2] = [520.0, 460.0];
/// Its smallest size.
const WINDOW_MIN: [f32; 2] = [360.0, 300.0];
/// Its size when drawn inside the main window (a backend without viewports, and the tests).
pub const EMBEDDED: egui::Vec2 = vec2(520.0, 460.0);

/// The window's id.
pub fn viewport_id() -> ViewportId {
    ViewportId::from_hash_of("nv-soundboard-window")
}

/// How the window opens: titled for window rules and never see-through.
pub fn builder() -> ViewportBuilder {
    ViewportBuilder::default()
        .with_app_id("norse-voice")
        .with_title(TITLE)
        .with_transparent(false)
        .with_inner_size(WINDOW_SIZE)
        .with_min_inner_size(WINDOW_MIN)
}

/// Draws the window while it is open and collects what it asks for.
pub fn show(
    ctx: &Context,
    view: &mut SoundboardView,
    pal: &Palette,
    env: Env<'_>,
    out: &mut Vec<SbAction>,
) {
    if !view.popout {
        return;
    }
    let closed = ctx.show_viewport_immediate(viewport_id(), builder(), |ui, class| {
        body(ui, class, view, pal, &env, out)
    });
    if closed {
        view.popout = false;
        // A pad held in the window that just closed can no longer be let go there.
        if let Some(h) = view.held.take_if(|h| h.viewport == viewport_id()) {
            out.push(SbAction::Stop(h.pad_id));
        }
    }
}

/// The window's content. Returns true when it was closed.
pub(crate) fn body(
    ui: &mut Ui,
    class: ViewportClass,
    view: &mut SoundboardView,
    pal: &Palette,
    env: &Env<'_>,
    out: &mut Vec<SbAction>,
) -> bool {
    let now = env.now;
    let mut close = ui.input(|i| i.viewport().close_requested());
    let rect = if class == ViewportClass::EmbeddedWindow {
        ui.allocate_exact_size(EMBEDDED, Sense::hover()).0
    } else {
        ui.ctx().content_rect()
    };
    // Opaque: the card colour over the whole window, before anything else of it.
    let mut ground = ui.painter().clone();
    ground.set_clip_rect(rect);
    ground.rect_filled(rect, 0.0, pal.card);

    // The keys: the soundboard's own, and Esc stops what plays.
    if !env.keys.editor.is_open() && !ui.ctx().text_edit_focused() {
        let focused = ui.ctx().memory(|m| m.focused().is_some());
        let hits =
            ui.input_mut(|i| keys::take(i, view, env.keys, StudioState::Soundboard, focused, now));
        out.extend(hits);
        if view.any_playing(now) && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            out.push(SbAction::StopAll);
        }
    }

    let inner = rect.shrink(space::MD);
    let mut group = ui.new_child(
        UiBuilder::new()
            .id_salt("nv-soundboard-window")
            .max_rect(inner)
            .layout(Layout::top_down(Align::Min))
            .accessibility_role(Role::Group)
            .accessibility_label("Soundboard window"),
    );
    crate::widgets::group_bounds(&group, inner);

    // The bar: back to the tab on the right, then the banks and Stop all.
    let bar = Rect::from_min_size(inner.min, vec2(inner.width(), space::CONTROL));
    let back_w = 112.0;
    let back = Rect::from_min_max(pos2(bar.right() - back_w, bar.top()), bar.max);
    let mut b = group.new_child(
        UiBuilder::new()
            .max_rect(back)
            .layout(Layout::right_to_left(Align::Center)),
    );
    if kit::tool_button(&mut b, pal, None, "Back to tab", true, None)
        .on_hover_text("Close this window; the soundboard goes back to its tab")
        .clicked()
    {
        close = true;
    }
    let rest = Rect::from_min_max(bar.min, pos2(back.left() - space::SM, bar.bottom()));
    bank_bar(&mut group, rest, view, pal, true, false, out);

    // The level at the bottom, the pads between.
    let foot = Rect::from_min_max(
        pos2(inner.left(), inner.bottom() - space::CONTROL),
        inner.max,
    );
    let mut f = group.new_child(
        UiBuilder::new()
            .max_rect(foot)
            .layout(Layout::left_to_right(Align::Center)),
    );
    f.spacing_mut().item_spacing.x = space::XS;
    level(&mut f, view, pal, (foot.width() * 0.45).max(120.0), out);
    let mute = view.status.mute;
    if kit::tool_button(
        &mut f,
        pal,
        Some(crate::icons::Icon::Mute),
        "Mute soundboard",
        false,
        Some(mute),
    )
    .clicked()
    {
        out.push(SbAction::Level(super::state::LevelChange {
            mute: Some(!mute),
            ..Default::default()
        }));
    }
    if !view.status.available && view.loaded {
        let why = view
            .status
            .reason
            .clone()
            .unwrap_or_else(|| "it failed".into());
        let warn = Rect::from_min_max(
            pos2(inner.left(), foot.top() - space::CONTROL - space::XS),
            pos2(inner.right(), foot.top() - space::XS),
        );
        let mut w = group.new_child(
            UiBuilder::new()
                .max_rect(warn)
                .layout(Layout::right_to_left(Align::Center)),
        );
        super::retry(&mut w, pal, &why, out);
    }
    let pads_bottom = if !view.status.available && view.loaded {
        foot.top() - space::CONTROL - space::XS * 2.0
    } else {
        foot.top() - space::SM
    };
    let pads = Rect::from_min_max(
        pos2(inner.left(), bar.bottom() + space::SM),
        pos2(inner.right(), pads_bottom),
    );
    let mut p = group.new_child(
        UiBuilder::new()
            .id_salt("nv-soundboard-window-pads")
            .max_rect(pads)
            .layout(Layout::top_down(Align::Min)),
    );
    p.set_clip_rect(pads.intersect(ui.clip_rect()));
    grid::show(&mut p, pads, view, pal, env.keys, now, out);
    // "Add sound…" opened from a pad here: the browser belongs in this window.
    super::browser(ui.ctx(), view, out);
    close
}
