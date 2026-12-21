//! Shared pieces of the studio: the region frame, tool buttons, the divider and the quiet text of
//! an empty region. Palette roles only, a focus ring for the keyboard, and no repaint of their own.

use super::layout::{Arrangement, Band, Sizing};
use crate::icons::Icon;
use crate::look::{self, Palette, RADIUS_SM};
use crate::look_pro::{self, Weight, size, space};
use crate::widgets;
use eframe::egui::{
    Align, CornerRadius, CursorIcon, EventFilter, Id, Key, Layout, Rect, Response, Role, Sense,
    Stroke, Ui, UiBuilder, WidgetInfo, pos2, vec2,
};

/// Space inside a region card (the dense mixer band, research 05, 3.9).
pub const PAD: f32 = 12.0;
/// The heading line of a region.
pub const HEADER: f32 = space::CONTROL;
/// Icons in the header controls.
pub const ICON: f32 = 16.0;
/// The widest a drawer over the tracks gets (Clean up, Takes, History, Chapters).
pub const DRAWER: f32 = 360.0;
/// The lowest a drawer gets before it may also cover the toolbar rows (never the Tracks heading).
pub const DRAWER_MIN_H: f32 = 200.0;
/// The two toolbar rows at the top of the tracks (`timeline.rs`): two control lines and the gap.
pub const TOOLBAR_H: f32 = HEADER * 2.0 + 2.0;

/// What a region shows at its top.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Head {
    /// Nothing: the body has the whole card (the transport).
    None,
    /// A heading line: the name in small capitals left, controls right.
    Title,
    /// Controls on the right of the one line the body draws (the folded mixer).
    Inline,
}

/// The two parts of a region the caller draws into.
pub struct RegionUi {
    /// The controls, right to left (for [`Head::Title`] and [`Head::Inline`]).
    pub head: Option<Ui>,
    /// The rest of the card.
    pub body: Ui,
}

/// A region card at `rect`: opaque, hairline edge, and a group named `name` for a screen reader
/// (and the tests). Draw the controls into `head` and the content into `body`.
pub fn region(ui: &mut Ui, pal: &Palette, rect: Rect, name: &str, head: Head) -> RegionUi {
    widgets::card_face(ui, pal, rect);
    let mut group = ui.new_child(
        UiBuilder::new()
            .id_salt(("studio-region", name))
            .max_rect(rect)
            .layout(Layout::top_down(Align::Min))
            .accessibility_role(Role::Group)
            .accessibility_label(name),
    );
    widgets::group_bounds(&group, rect);
    group.set_clip_rect(rect.intersect(ui.clip_rect()));
    let inner = rect.shrink(PAD);
    let child = |group: &mut Ui, r: Rect, layout: Layout, salt: &str| {
        group.new_child(UiBuilder::new().id_salt(salt).max_rect(r).layout(layout))
    };
    match head {
        Head::None => RegionUi {
            head: None,
            body: child(&mut group, inner, Layout::top_down(Align::Min), "body"),
        },
        Head::Title => {
            let line = Rect::from_min_size(inner.min, vec2(inner.width(), HEADER));
            let mut title = child(
                &mut group,
                line,
                Layout::left_to_right(Align::Center),
                "title",
            );
            look_pro::region_heading(&mut title, pal, name);
            let controls = child(
                &mut group,
                line,
                Layout::right_to_left(Align::Center),
                "head",
            );
            let body = Rect::from_min_max(pos2(inner.left(), line.bottom() + space::SM), inner.max);
            RegionUi {
                head: Some(controls),
                body: child(&mut group, body, Layout::top_down(Align::Min), "body"),
            }
        }
        Head::Inline => {
            let line = Rect::from_center_size(
                pos2(inner.center().x, rect.center().y),
                vec2(inner.width(), HEADER),
            );
            RegionUi {
                head: Some(child(
                    &mut group,
                    line,
                    Layout::right_to_left(Align::Center),
                    "head",
                )),
                body: child(
                    &mut group,
                    line,
                    Layout::left_to_right(Align::Center),
                    "body",
                ),
            }
        }
    }
}

/// A ghost button with an icon and, when `text` is set, its label beside it: 28 high, `hover`
/// under the pointer, the accent and the active icon form when `on`. `label` is the accessible
/// name (and the tooltip when the text is hidden). `on` is `Some` for a button that toggles.
pub fn tool_button(
    ui: &mut Ui,
    pal: &Palette,
    icon: Option<Icon>,
    label: &str,
    text: bool,
    on: Option<bool>,
) -> Response {
    look::tool_button_in(
        ui,
        pal,
        icon,
        text.then_some(label),
        label,
        on,
        true,
        HEADER,
    )
}

/// Where a drawer over the tracks goes (ux.md F6): on the right of `tracks` (the Tracks region
/// card), from under its heading and the first toolbar row to the bottom, so it never covers
/// Export, the heading's buttons, the take menu or Original | Edited. `rows` is how many toolbar
/// rows stay free: 1 for most, 2 for a drawer whose button sits in the second row (Chapters).
/// In a short window it may grow up over the toolbar to [`DRAWER_MIN_H`], never over the heading.
pub fn drawer_rect(tracks: Rect, rows: u8) -> Rect {
    let w = DRAWER.min(tracks.width());
    let heading = tracks.top() + PAD + HEADER + space::SM;
    let bars = match rows {
        0 => 0.0,
        1 => HEADER + 2.0,
        _ => TOOLBAR_H + 2.0,
    };
    let under_bars = heading + bars + space::XS;
    let top = if tracks.bottom() - under_bars >= DRAWER_MIN_H {
        under_bars
    } else {
        (tracks.bottom() - DRAWER_MIN_H).max(heading)
    };
    Rect::from_min_max(
        pos2(tracks.right() - w, top.min(tracks.bottom())),
        tracks.max,
    )
}

/// The one way to close a drawer (ux.md F15): an ✕ without a frame (D35), tip "Close (Esc)".
/// `label` is what a screen reader hears ("Close", "Close history").
pub fn close_button(ui: &mut Ui, pal: &Palette, label: &str) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(HEADER, HEADER), Sense::click());
    if ui.is_rect_visible(rect) {
        let lit = resp.hovered() || resp.has_focus();
        if resp.hovered() {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(RADIUS_SM), pal.hover);
        }
        let colour = if lit { pal.text } else { pal.text_dim };
        let c = rect.center();
        let r = 4.5;
        let stroke = Stroke::new(1.5, colour);
        ui.painter()
            .line_segment([c + vec2(-r, -r), c + vec2(r, r)], stroke);
        ui.painter()
            .line_segment([c + vec2(-r, r), c + vec2(r, -r)], stroke);
    }
    widgets::focus_ring(ui, pal, rect, RADIUS_SM, &resp);
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, label));
    resp.on_hover_text("Close (Esc)")
}

/// A hairline between groups of a toolbar (ux.md F8): 1 px, two thirds of a control high, with
/// a little room on both sides.
pub fn group_line(ui: &mut Ui, pal: &Palette) {
    let (rect, _) = ui.allocate_exact_size(vec2(1.0 + 2.0 * space::XS, HEADER), Sense::hover());
    if ui.is_rect_visible(rect) {
        let h = HEADER * 0.30;
        ui.painter().vline(
            rect.center().x.round() + 0.5,
            (rect.center().y - h)..=(rect.center().y + h),
            Stroke::new(1.0, pal.hairline),
        );
    }
}

/// The quiet line of a region whose content comes later, or of an empty state.
pub fn placeholder(ui: &mut Ui, pal: &Palette, text: &str) -> Response {
    ui.label(
        eframe::egui::RichText::new(text)
            .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
            .color(pal.text_dim),
    )
}

/// An empty state in the middle of `ui`: what to do now, and a second line.
pub fn empty_state(ui: &mut Ui, pal: &Palette, title: &str, line: &str) {
    let rect = ui.max_rect();
    let mut inner = ui.new_child(
        UiBuilder::new()
            .max_rect(rect)
            .layout(Layout::top_down(Align::Center).with_main_align(Align::Center)),
    );
    inner.label(
        eframe::egui::RichText::new(title)
            .font(look_pro::font(inner.ctx(), Weight::Medium, size::HEADING))
            .color(pal.text),
    );
    placeholder(&mut inner, pal, line);
}

/// How far an arrow key moves the divider (Shift: four times).
const DIVIDER_STEP: f32 = 8.0;

/// Widget ID of the studio band divider inside `ui`.
pub fn divider_id(ui: &Ui) -> Id {
    ui.scope_id().with("studio-divider")
}

/// The divider under the top band: drag it to size the mixer (or the teleprompter), double-click
/// or press Enter/Space/Home to fit to content, or move it with the arrow keys when it has focus.
/// Returns `true` when a resize or fit-to-content change was committed.
pub fn divider(
    ui: &mut Ui,
    pal: &Palette,
    rect: Rect,
    layout: &mut Arrangement,
    band: Sizing,
) -> bool {
    let id = divider_id(ui);
    let resp = ui.interact(rect, id, Sense::click_and_drag());
    let name = match band.band {
        Band::Mixer => "Mixer height",
        Band::Prompter => "Teleprompter height",
    };
    let mut committed = false;
    if resp.drag_started() {
        layout.begin_drag(band.now);
    }
    if resp.dragged() {
        layout.drag_by(resp.drag_delta().y, band);
    }
    if resp.drag_stopped() {
        layout.end_drag();
        committed = true;
    }
    if resp.double_clicked() {
        layout.fit_band_to_content(band);
        committed = true;
    }
    if resp.has_focus() {
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                id,
                EventFilter {
                    vertical_arrows: true,
                    ..Default::default()
                },
            );
        });
        let (up, down, shift, fit) = ui.input_mut(|i| {
            let mods_shift = i.modifiers.shift;
            (
                i.consume_key(eframe::egui::Modifiers::NONE, Key::ArrowUp)
                    || i.consume_key(eframe::egui::Modifiers::SHIFT, Key::ArrowUp),
                i.consume_key(eframe::egui::Modifiers::NONE, Key::ArrowDown)
                    || i.consume_key(eframe::egui::Modifiers::SHIFT, Key::ArrowDown),
                mods_shift,
                i.consume_key(eframe::egui::Modifiers::NONE, Key::Enter)
                    || i.consume_key(eframe::egui::Modifiers::NONE, Key::Space)
                    || i.consume_key(eframe::egui::Modifiers::NONE, Key::Home),
            )
        });
        let step = if shift {
            DIVIDER_STEP * 4.0
        } else {
            DIVIDER_STEP
        };
        for (hit, dy) in [(up, -step), (down, step)] {
            if hit {
                layout.begin_drag(band.now);
                layout.drag_by(dy, band);
                layout.end_drag();
                committed = true;
            }
        }
        if fit {
            layout.fit_band_to_content(band);
            committed = true;
        }
    }
    let active = resp.hovered() || resp.dragged() || resp.has_focus();
    if resp.hovered() || resp.dragged() {
        ui.ctx().set_cursor_icon(CursorIcon::ResizeVertical);
    }
    if ui.is_rect_visible(rect) {
        if active {
            ui.painter().hline(
                rect.x_range(),
                rect.center().y,
                Stroke::new(
                    1.0,
                    if layout.dragging() {
                        pal.accent
                    } else {
                        pal.hairline
                    },
                ),
            );
        }
        let grip = Rect::from_center_size(rect.center(), vec2(48.0, 4.0));
        let grip_colour = if layout.dragging() {
            pal.accent
        } else if active {
            pal.text_dim
        } else {
            pal.text_faint
        };
        ui.painter()
            .rect_filled(grip, CornerRadius::same(2), grip_colour);
    }
    widgets::focus_ring(ui, pal, rect, RADIUS_SM, &resp);
    resp.widget_info(|| {
        let mut info = WidgetInfo::labeled(Role::Splitter, true, name);
        info.value = Some(f64::from(band.now));
        info.current_text_value = Some(format!("{:.0} px", band.now));
        info
    });
    ui.ctx().accesskit_node_builder(resp.id, |node| {
        node.set_min_numeric_value(f64::from(band.min.min(band.now)));
        node.set_max_numeric_value(f64::from(band.max.max(band.now)));
        node.set_numeric_value_step(f64::from(DIVIDER_STEP));
    });
    let tip = match band.band {
        Band::Mixer => {
            "Drag to resize mixer and tracks. Double-click or press Enter, Space, or Home to fit to content."
        }
        Band::Prompter => {
            "Drag to resize prompter and tracks. Double-click or press Enter, Space, or Home to reset height."
        }
    };
    resp.on_hover_text(tip);
    committed
}
