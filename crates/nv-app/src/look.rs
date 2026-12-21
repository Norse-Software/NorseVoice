//! The look of the app: `nv_look` tokens mapped to egui once (on start and when the pack changes,
//! never per frame), the canvas colour, the D17.35 button helpers ([`tool_button`],
//! [`action_button`], [`primary_button`]), and the settings file `look.toml`.
//!
//! This is the only file that turns colour values into `Color32` (research 03, section 3.0): the rest
//! of the app asks [`Palette`] for roles.

use crate::icons::Icon;
use crate::look_pro::{self, Weight, size, space};
use eframe::egui::{
    self, Color32, CornerRadius, Margin, RichText, Role, Sense, Shadow, Stroke, Style, Ui, Visuals,
    WidgetInfo, pos2, vec2,
};
use nv_look::{ButtonRole, ButtonStyle, CHARCOAL, Look, Pack, Rgb, ScrollbarStyle, Tokens};
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};

/// Small radius: buttons, wells, badges.
pub const RADIUS_SM: u8 = 8;
/// Card radius.
pub const RADIUS_CARD: u8 = 10;
/// Floating surfaces: dialogs, popups.
pub const RADIUS_XL: u8 = 14;

/// Maximum outer width of a single-column Settings card (D17.35).
pub const SETTINGS_CARD_MAX_WIDTH: f32 = 560.0;
/// Inner horizontal padding of [`crate::widgets::card`] (`Margin::same(16)`).
pub const CARD_INNER_MARGIN: f32 = 16.0;
/// Maximum content width inside a 560 px Settings card.
pub const SETTINGS_CARD_INNER_MAX: f32 = SETTINGS_CARD_MAX_WIDTH - 2.0 * CARD_INNER_MARGIN;

/// Inner width for a Settings card inside [`crate::widgets::card`], keeping outer width at most
/// [`SETTINGS_CARD_MAX_WIDTH`] (560 px) while shrinking cleanly on narrow windows.
pub fn settings_card_inner_width(ui: &Ui) -> f32 {
    ui.available_width().clamp(200.0, SETTINGS_CARD_INNER_MAX)
}

/// The app colour, used only for "Voice" in the wordmark (research 03, section 2.3).
pub const APP_COLOUR: Color32 = Color32::from_rgb(0xB4, 0x9B, 0xFF);

/// An `nv_look` colour as egui's.
pub const fn color(c: Rgb) -> Color32 {
    Color32::from_rgb(c.0, c.1, c.2)
}

/// The colour roles of the active pack, as egui colours. Cheap to copy; built when the pack
/// changes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Palette {
    /// Cards (opaque).
    pub card: Color32,
    /// Raised controls on a card.
    pub raised: Color32,
    /// Hover over raised controls.
    pub hover: Color32,
    /// Wells: slider tracks, meters, fields, segmented backgrounds.
    pub well: Color32,
    /// Hairlines.
    pub hairline: Color32,
    /// Normal text.
    pub text: Color32,
    /// Secondary text.
    pub text_dim: Color32,
    /// Least important text, and slider fill when a stage is off.
    pub text_faint: Color32,
    /// Text and icons of a control that does nothing now (F3): clearly quieter than resting
    /// tool text.
    pub text_disabled: Color32,
    /// On, focus, selected. Nothing else.
    pub accent: Color32,
    /// Text on the accent.
    pub on_accent: Color32,
    /// Status: fine.
    pub success: Color32,
    /// Status: careful.
    pub warning: Color32,
    /// Status: failed.
    pub danger: Color32,
    /// Recording: Record, the time field and the recording head while a take is recorded
    /// (research 05, 4.1). Nothing else.
    pub recording: Color32,
}

impl Palette {
    /// The palette of a pack.
    pub fn of(t: &Tokens) -> Palette {
        Palette {
            card: color(t.card),
            raised: color(t.raised),
            hover: color(t.hover),
            well: color(t.well),
            hairline: color(t.hairline),
            text: color(t.text),
            text_dim: color(t.text_dim),
            text_faint: color(t.text_faint),
            text_disabled: color(t.text_disabled),
            accent: color(t.accent),
            on_accent: color(t.on_accent),
            success: color(t.success),
            warning: color(t.warning),
            danger: color(t.danger),
            recording: color(t.recording),
        }
    }

    /// A status colour at 17 % over the card, for badge fills.
    pub fn soft(self, status: Color32) -> Color32 {
        status.gamma_multiply(0.17)
    }

    /// Reconstructs pure-data `nv_look` [`Tokens`] from this palette.
    pub fn tokens(self) -> Tokens {
        let rgb = |c: Color32| Rgb(c.r(), c.g(), c.b());
        Tokens {
            canvas: CHARCOAL,
            card: rgb(self.card),
            raised: rgb(self.raised),
            hover: rgb(self.hover),
            well: rgb(self.well),
            hairline: rgb(self.hairline),
            text: rgb(self.text),
            text_dim: rgb(self.text_dim),
            text_faint: rgb(self.text_faint),
            text_disabled: rgb(self.text_disabled),
            accent: rgb(self.accent),
            on_accent: rgb(self.on_accent),
            success: rgb(self.success),
            warning: rgb(self.warning),
            danger: rgb(self.danger),
            recording: rgb(self.recording),
        }
    }

    /// Pure-data button styling from `nv_look` for `role` (D17.35).
    pub fn button_style(self, role: ButtonRole) -> ButtonStyle {
        self.tokens().button_style(role)
    }

    /// Pure-data Norse scrollbar styling from `nv_look` (D17.38).
    pub fn scrollbar_style(self) -> ScrollbarStyle {
        self.tokens().scrollbar_style()
    }
}

/// Non-floating thin Norse scroll metrics (`ScrollStyle`) from `nv_look` (D17.38).
pub fn norse_scroll_style() -> egui::style::ScrollStyle {
    let mut scroll = egui::style::ScrollStyle::solid();
    scroll.floating = false;
    scroll.bar_width = nv_look::SCROLLBAR_THICKNESS;
    scroll.bar_inner_margin = nv_look::SCROLLBAR_INNER_MARGIN;
    scroll.bar_outer_margin = nv_look::SCROLLBAR_OUTER_MARGIN;
    scroll.handle_min_length = nv_look::SCROLLBAR_HANDLE_MIN_LENGTH;
    scroll.foreground_color = false;
    scroll.fade = egui::style::ScrollFadeStyle {
        strength: 0.0,
        size: 0.0,
    };
    scroll
}

/// Applies the thin Norse scrollbar tokens from `nv_look` onto `style` (D17.38).
pub fn apply_scrollbar_style(style: &mut Style, pal: &Palette) {
    let sb = pal.scrollbar_style();
    style.spacing.scroll = norse_scroll_style();
    let radius = (sb.thickness * 0.5).ceil().clamp(1.0, 255.0) as u8;
    style.visuals.extreme_bg_color = sb.trough_rest.map_or(Color32::TRANSPARENT, color);
    let w = &mut style.visuals.widgets;
    w.inactive = widget(
        color(sb.thumb_rest),
        Stroke::NONE,
        color(sb.thumb_rest),
        radius,
    );
    w.hovered = widget(
        color(sb.thumb_hover),
        Stroke::NONE,
        color(sb.thumb_hover),
        radius,
    );
    w.active = widget(
        color(sb.thumb_active),
        Stroke::NONE,
        color(sb.thumb_active),
        radius,
    );
}

/// Applies `role`'s [`ButtonStyle`] onto `style.visuals.widgets` (D17.35).
pub fn apply_button_role(style: &mut Style, pal: &Palette, role: ButtonRole) {
    let bs = pal.button_style(role);
    let rest_fill = bs.rest_fill.map_or(Color32::TRANSPARENT, color);
    let rest_stroke = bs
        .stroke
        .map_or(Stroke::NONE, |c| Stroke::new(bs.stroke_width, color(c)));
    let hover_fill = color(bs.hover_fill);
    let active_fill = color(bs.active_fill);
    let active_stroke = if bs.framed {
        Stroke::new(2.0, pal.accent)
    } else {
        Stroke::NONE
    };
    let v = &mut style.visuals.widgets;
    v.noninteractive = widget(pal.card, rest_stroke, color(bs.text), RADIUS_SM);
    v.inactive = widget(rest_fill, rest_stroke, color(bs.text), RADIUS_SM);
    v.hovered = widget(hover_fill, rest_stroke, color(bs.text_hover), RADIUS_SM);
    v.active = widget(active_fill, active_stroke, color(bs.text_active), RADIUS_SM);
    v.open = widget(hover_fill, rest_stroke, color(bs.text_hover), RADIUS_SM);
}

/// A framed action button inside a card or dialog (`ButtonRole::Action`, D17.35).
pub fn action_button(ui: &mut Ui, pal: &Palette, text: &str) -> egui::Response {
    action_button_named(ui, pal, text, text)
}

/// [`action_button`] with a distinct AccessKit label when visible text is abbreviated.
pub fn action_button_named(
    ui: &mut Ui,
    pal: &Palette,
    text: &str,
    access_label: &str,
) -> egui::Response {
    action_button_enabled(ui, pal, text, access_label, true)
}

/// [`action_button_named`] with explicit `enabled` state.
pub fn action_button_enabled(
    ui: &mut Ui,
    pal: &Palette,
    text: &str,
    access_label: &str,
    enabled: bool,
) -> egui::Response {
    let prev = ui.style().visuals.widgets.clone();
    apply_button_role(ui.style_mut(), pal, ButtonRole::Action);
    let resp = ui.add_enabled(enabled, egui::Button::new(text));
    ui.style_mut().visuals.widgets = prev;
    if access_label != text {
        let label = access_label.to_owned();
        ui.ctx()
            .accesskit_node_builder(resp.id, |b| b.set_label(label));
    }
    resp
}

/// The primary framed action button inside a card or dialog: accent fill, strong text, and the
/// action border stroke from `nv_look`. Added with `ui.add_enabled(false, ..)` it is drawn as a
/// quiet raised button with disabled text instead of a dimmed accent (F22).
pub fn primary_button<'a>(pal: &Palette, text: &'a str) -> PrimaryButton<'a> {
    primary_button_with_fill(pal, text, pal.accent)
}

/// Like [`primary_button`], with an explicit background fill (for example `pal.warning` on an
/// armed destructive action).
pub fn primary_button_with_fill<'a>(
    pal: &Palette,
    text: &'a str,
    fill: Color32,
) -> PrimaryButton<'a> {
    PrimaryButton {
        pal: *pal,
        text,
        fill,
        min_size: egui::Vec2::ZERO,
    }
}

/// The widget [`primary_button`] makes: an accent button when enabled, a quiet raised one with
/// [`Palette::text_disabled`] when not.
#[must_use = "add it with `ui.add` or `ui.add_enabled`"]
pub struct PrimaryButton<'a> {
    pal: Palette,
    text: &'a str,
    fill: Color32,
    min_size: egui::Vec2,
}

impl PrimaryButton<'_> {
    /// The least size of the button.
    pub fn min_size(mut self, size: egui::Vec2) -> Self {
        self.min_size = size;
        self
    }
}

impl egui::Widget for PrimaryButton<'_> {
    fn ui(self, ui: &mut Ui) -> egui::Response {
        let pal = self.pal;
        let bs = pal.button_style(ButtonRole::Action);
        let stroke = bs
            .stroke
            .map_or(Stroke::NONE, |c| Stroke::new(bs.stroke_width, color(c)));
        if ui.is_enabled() {
            return ui.add(
                egui::Button::new(RichText::new(self.text).color(pal.on_accent).strong())
                    .fill(self.fill)
                    .stroke(stroke)
                    .min_size(self.min_size),
            );
        }
        // egui fades a disabled Ui to half its opacity, which turns the accent into a muddy
        // grey-violet (F22). Draw the disabled face at full strength instead: the colours already
        // say "off".
        // Set back right after, on the same Ui: no child Ui, so no ids move when the button turns
        // on or off.
        let alpha = ui.visuals().disabled_alpha().max(0.01);
        let before = ui.opacity();
        ui.set_opacity((before / alpha).min(1.0));
        let resp = ui.add(
            egui::Button::new(RichText::new(self.text).color(pal.text_disabled).strong())
                .fill(pal.raised)
                .stroke(stroke)
                .min_size(self.min_size),
        );
        ui.set_opacity(before);
        resp
    }
}

/// A framed action button inside a card, sheet, or dialog with an optional icon, optional text,
/// and explicit `enabled` state (`ButtonRole::Action`, D17.35).
pub fn action_icon_button(
    ui: &mut Ui,
    pal: &Palette,
    icon: Option<Icon>,
    text: Option<&str>,
    access_label: &str,
    enabled: bool,
) -> egui::Response {
    let height = ui.spacing().interact_size.y;
    role_button_in(
        ui,
        pal,
        ButtonRole::Action,
        icon,
        text,
        access_label,
        None,
        enabled,
        height,
        None,
    )
}

/// A borderless text tool button in a row, header, or toolbar (`ButtonRole::Tool`, D17.35).
#[allow(dead_code)]
pub fn tool_button(ui: &mut Ui, pal: &Palette, text: &str) -> egui::Response {
    tool_button_named(ui, pal, text, text, true)
}

/// [`tool_button`] with a distinct AccessKit label and explicit `enabled` state.
pub fn tool_button_named(
    ui: &mut Ui,
    pal: &Palette,
    text: &str,
    access_label: &str,
    enabled: bool,
) -> egui::Response {
    let height = ui.spacing().interact_size.y;
    tool_button_in(
        ui,
        pal,
        None,
        Some(text),
        access_label,
        None,
        enabled,
        height,
    )
}

/// A borderless tool button with an optional icon, optional text, optional toggle state `on`,
/// and explicit `enabled` state (`ButtonRole::Tool`, D17.35).
#[allow(dead_code)]
pub fn tool_icon_button(
    ui: &mut Ui,
    pal: &Palette,
    icon: Option<Icon>,
    text: Option<&str>,
    access_label: &str,
    on: Option<bool>,
    enabled: bool,
) -> egui::Response {
    let height = ui.spacing().interact_size.y;
    tool_button_in(ui, pal, icon, text, access_label, on, enabled, height)
}

/// Like [`tool_icon_button`], with an explicit control `height` (e.g. `24.0` in dense rows).
#[allow(clippy::too_many_arguments)]
pub fn tool_button_in(
    ui: &mut Ui,
    pal: &Palette,
    icon: Option<Icon>,
    text: Option<&str>,
    access_label: &str,
    on: Option<bool>,
    enabled: bool,
    height: f32,
) -> egui::Response {
    role_button_in(
        ui,
        pal,
        ButtonRole::Tool,
        icon,
        text,
        access_label,
        on,
        enabled,
        height,
        None,
    )
}

/// Like [`tool_button_in`], with an explicit tooltip override `tip` (when `None`, icon-only
/// buttons fall back to `access_label` when enabled).
#[allow(clippy::too_many_arguments)]
pub fn tool_button_tipped(
    ui: &mut Ui,
    pal: &Palette,
    icon: Option<Icon>,
    text: Option<&str>,
    access_label: &str,
    on: Option<bool>,
    enabled: bool,
    height: f32,
    tip: Option<&str>,
) -> egui::Response {
    role_button_in(
        ui,
        pal,
        ButtonRole::Tool,
        icon,
        text,
        access_label,
        on,
        enabled,
        height,
        tip,
    )
}

#[allow(clippy::too_many_arguments)]
fn role_button_in(
    ui: &mut Ui,
    pal: &Palette,
    role: ButtonRole,
    icon: Option<Icon>,
    text: Option<&str>,
    access_label: &str,
    on: Option<bool>,
    enabled: bool,
    height: f32,
    tip: Option<&str>,
) -> egui::Response {
    const ICON_SIZE: f32 = 16.0;
    let enabled = enabled && ui.is_enabled();
    let bs = pal.button_style(role);
    let shown = match (text, icon) {
        (Some(t), _) => Some(t),
        (None, None) => Some(access_label),
        (None, Some(_)) => None,
    };
    let font = look_pro::font(ui.ctx(), Weight::Medium, size::LABEL);
    // Laid out uncoloured: the colour is chosen when it is painted (enabled, hovered, lit), and
    // `painter.galley` only colours the placeholder parts of a galley (F2).
    let galley = shown.map(|t| {
        ui.painter()
            .layout_no_wrap(t.to_owned(), font.clone(), Color32::PLACEHOLDER)
    });
    let icon_w = if icon.is_some() { ICON_SIZE } else { 0.0 };
    let gap = if icon.is_some() && galley.is_some() {
        space::XS + 2.0
    } else {
        0.0
    };
    let text_w = galley.as_ref().map_or(0.0, |g| g.size().x);
    let pad = if galley.is_some() {
        space::SM + 2.0
    } else if height <= 24.0 {
        4.0
    } else {
        6.0
    };
    let size = vec2(pad * 2.0 + icon_w + gap + text_w, height);
    let (rect, resp) = if enabled {
        ui.allocate_exact_size(size, Sense::click())
    } else {
        // Reserve space in the parent first so wrapping layouts (`horizontal_wrapped`) wrap before
        // entering the disabled child Ui, while keeping `Response::enabled() == false`.
        let (_, rect) = ui.allocate_space(size);
        let resp = ui
            .scope_builder(egui::UiBuilder::new().max_rect(rect).disabled(), |ui| {
                ui.allocate_rect(rect, Sense::hover())
            })
            .inner;
        (rect, resp)
    };
    if ui.is_rect_visible(rect) {
        let lit = on == Some(true);
        let hovered = enabled && resp.hovered();
        let fill = if lit {
            Some(color(bs.active_fill))
        } else if hovered {
            Some(color(bs.hover_fill))
        } else {
            bs.rest_fill.map(color)
        };
        if let Some(fill) = fill {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(RADIUS_SM), fill);
        }
        if bs.framed
            && bs.stroke_width > 0.0
            && let Some(stroke_rgb) = bs.stroke
        {
            ui.painter().rect_stroke(
                rect,
                CornerRadius::same(RADIUS_SM),
                Stroke::new(bs.stroke_width, color(stroke_rgb)),
                egui::StrokeKind::Inside,
            );
        }
        let icon_colour = if !enabled {
            pal.text_disabled
        } else if lit {
            color(bs.text_active)
        } else if hovered {
            color(bs.text_hover)
        } else {
            color(bs.text)
        };
        let mut x = rect.left() + pad;
        if let Some(icon) = icon {
            let r = egui::Rect::from_min_size(
                pos2(x, rect.center().y - ICON_SIZE / 2.0),
                vec2(ICON_SIZE, ICON_SIZE),
            );
            icon.image_as(ICON_SIZE, icon_colour, lit).paint_at(ui, r);
            x += ICON_SIZE + gap;
        }
        if let Some(g) = galley {
            let text_colour = if !enabled {
                pal.text_disabled
            } else if lit || hovered {
                color(bs.text_hover)
            } else {
                color(bs.text)
            };
            ui.painter()
                .galley(pos2(x, rect.center().y - g.size().y / 2.0), g, text_colour);
        }
    }
    crate::widgets::focus_ring(ui, pal, rect, RADIUS_SM, &resp);
    resp.widget_info(|| match on {
        Some(on) => WidgetInfo::selected(Role::Button, enabled, on, access_label),
        None => WidgetInfo::labeled(Role::Button, enabled, access_label),
    });
    match tip {
        Some(t) if enabled => resp.on_hover_text(t),
        Some(t) => resp.on_disabled_hover_text(t),
        None if shown.is_none() => resp.on_hover_text(access_label),
        None => resp,
    }
}

fn widget(fill: Color32, stroke: Stroke, text: Color32, radius: u8) -> egui::style::WidgetVisuals {
    egui::style::WidgetVisuals {
        bg_fill: fill,
        weak_bg_fill: fill,
        bg_stroke: stroke,
        corner_radius: CornerRadius::same(radius),
        fg_stroke: Stroke::new(1.0, text),
        expansion: 0.0,
    }
}

/// The egui style for a pack. Pure, so it can be tested and is only built when the pack changes.
pub fn style_for(t: &Tokens) -> Style {
    let p = Palette::of(t);
    let action = t.button_style(ButtonRole::Action);
    let hair = Stroke::new(action.stroke_width, action.stroke.map_or(p.hairline, color));
    let rest_fill = action.rest_fill.map_or(p.raised, color);
    let hover_fill = color(action.hover_fill);
    let mut v = Visuals::dark();
    v.dark_mode = true;
    v.override_text_color = None;
    v.weak_text_color = Some(p.text_dim);
    v.widgets.noninteractive = widget(p.card, hair, p.text, RADIUS_SM);
    v.widgets.inactive = widget(rest_fill, hair, color(action.text), RADIUS_SM);
    v.widgets.hovered = widget(hover_fill, hair, color(action.text_hover), RADIUS_SM);
    // Active is also how egui shows keyboard focus on its own widgets: a clear accent ring.
    v.widgets.active = widget(
        color(action.active_fill),
        Stroke::new(2.0, p.accent),
        color(action.text_active),
        RADIUS_SM,
    );
    v.widgets.open = widget(rest_fill, hair, color(action.text), RADIUS_SM);
    v.selection.bg_fill = p.accent.gamma_multiply(0.35);
    v.selection.stroke = Stroke::new(1.0, p.text);
    v.hyperlink_color = p.accent;
    v.faint_bg_color = p.raised;
    v.extreme_bg_color = p.well;
    v.text_edit_bg_color = Some(p.well);
    v.code_bg_color = p.well;
    v.warn_fg_color = p.warning;
    v.error_fg_color = p.danger;
    // The canvas is drawn by `clear_color`; panels stay see-through so it shows (D5).
    v.panel_fill = Color32::TRANSPARENT;
    // Popups, menus and dialogs are cards: opaque.
    v.window_fill = p.card;
    v.window_stroke = hair;
    v.window_corner_radius = CornerRadius::same(RADIUS_XL);
    v.menu_corner_radius = CornerRadius::same(RADIUS_CARD);
    v.window_shadow = Shadow {
        offset: [0, 6],
        blur: 18,
        spread: 0,
        color: Color32::from_black_alpha(110),
    };
    v.popup_shadow = Shadow {
        offset: [0, 4],
        blur: 12,
        spread: 0,
        color: Color32::from_black_alpha(90),
    };
    v.slider_trailing_fill = true;
    v.interact_cursor = None;

    let mut s = Style {
        visuals: v,
        ..Style::default()
    };
    s.spacing.item_spacing = vec2(8.0, 8.0);
    s.spacing.button_padding = vec2(12.0, 5.0);
    s.spacing.interact_size.y = 28.0;
    s.spacing.window_margin = Margin::same(16);
    s.spacing.menu_margin = Margin::same(8);
    s.spacing.scroll = norse_scroll_style();
    s.animation_time = 0.16;
    s.explanation_tooltips = false;
    s.url_in_tooltip = false;
    s
}

/// Puts a pack's style on the context. Call on start and when the pack changes.
pub fn apply(ctx: &egui::Context, pack: Pack) {
    let style = style_for(&pack.tokens());
    ctx.set_theme(egui::Theme::Dark);
    ctx.set_style_of(egui::Theme::Dark, style);
    // Inter, for the pro look (research 05, S2). Added once; asking for it is opt-in.
    crate::look_pro::install_fonts(ctx);
}

/// The canvas colour for `clear_color`, premultiplied, in gamma space.
pub fn clear_color(look: &Look) -> [f32; 4] {
    let c = look.pack.tokens().canvas;
    let a = (look.canvas_alpha.clamp(Look::MIN_ALPHA, 1.0) * 255.0).round() as u8;
    Color32::from_rgba_unmultiplied(c.0, c.1, c.2, a).to_normalized_gamma_f32()
}

/// `look.toml` (our own format):
///
/// ```toml
/// pack = "seidr"
/// canvas_opacity = 0.86
/// ```
#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct LookFile {
    pack: String,
    canvas_opacity: f32,
}

/// `$XDG_CONFIG_HOME/norse-voice/look.toml`, else `~/.config/norse-voice/look.toml`.
pub fn default_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("norse-voice").join("look.toml"))
}

/// Reads the look. A missing or damaged file gives the default look: the look is never a reason
/// not to start.
pub fn load(path: &Path) -> Look {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Look::default();
    };
    let Ok(file) = toml::from_str::<LookFile>(&text) else {
        return Look::default();
    };
    let pack = Pack::from_key(&file.pack).unwrap_or(Look::default().pack);
    let alpha = if file.canvas_opacity.is_finite() {
        file.canvas_opacity
    } else {
        Look::default().canvas_alpha
    };
    Look::new(pack, alpha)
}

/// Writes the look (to a temporary file first, then renamed).
pub fn save(path: &Path, look: &Look) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = LookFile {
        pack: look.pack.key().to_owned(),
        canvas_opacity: (look.canvas_alpha * 100.0).round() / 100.0,
    };
    let text = toml::to_string(&file).map_err(io::Error::other)?;
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_map_to_roles_in_egui() {
        for pack in Pack::ALL {
            let t = pack.tokens();
            let s = style_for(&t);
            let v = &s.visuals;
            assert_eq!(
                v.extreme_bg_color,
                color(t.well),
                "{pack:?}: fields are wells"
            );
            assert_eq!(v.text_edit_bg_color, Some(color(t.well)));
            assert_eq!(
                v.widgets.inactive.bg_fill,
                color(t.raised),
                "{pack:?}: buttons are raised"
            );
            assert_eq!(v.widgets.hovered.bg_fill, color(t.hover));
            assert_eq!(v.widgets.noninteractive.fg_stroke.color, color(t.text));
            assert_eq!(v.weak_text_color, Some(color(t.text_dim)));
            assert_eq!(
                v.widgets.active.bg_stroke.color,
                color(t.accent),
                "{pack:?}: focus is accent"
            );
            assert_eq!(v.hyperlink_color, color(t.accent));
            assert_eq!(v.error_fg_color, color(t.danger));
            assert_eq!(v.warn_fg_color, color(t.warning));
        }
    }

    #[test]
    fn canvas_shows_through_but_cards_and_popups_are_opaque() {
        let v = style_for(&Pack::Seidr.tokens()).visuals;
        assert_eq!(v.panel_fill, Color32::TRANSPARENT);
        assert_eq!(v.window_fill.a(), 255);
        assert_eq!(v.widgets.inactive.bg_fill.a(), 255);
        assert_eq!(Palette::of(&Pack::Rose.tokens()).card.a(), 255);
    }

    #[test]
    fn radii_follow_the_scale() {
        let v = style_for(&Pack::Frost.tokens()).visuals;
        assert_eq!(
            v.widgets.inactive.corner_radius,
            CornerRadius::same(RADIUS_SM)
        );
        assert_eq!(v.window_corner_radius, CornerRadius::same(RADIUS_XL));
        assert_eq!(v.menu_corner_radius, CornerRadius::same(RADIUS_CARD));
        assert_eq!((RADIUS_SM, RADIUS_CARD, RADIUS_XL), (8, 10, 14));
    }

    #[test]
    fn packs_give_different_styles() {
        let a = style_for(&Pack::Seidr.tokens()).visuals;
        let b = style_for(&Pack::Navy.tokens()).visuals;
        assert_ne!(a.widgets.inactive.bg_fill, b.widgets.inactive.bg_fill);
    }

    #[test]
    fn clear_colour_carries_the_canvas_opacity() {
        let opaque = clear_color(&Look::new(Pack::Seidr, 1.0));
        assert!((opaque[3] - 1.0).abs() < 1e-6);
        let half = clear_color(&Look::new(Pack::Seidr, 0.5));
        assert!((half[3] - 0.5).abs() < 0.01);
        // Premultiplied: no channel above alpha.
        assert!(half[..3].iter().all(|c| *c <= half[3] + 1e-6));
        // Below the minimum is raised to it, so text on the canvas stays readable.
        let low = clear_color(&Look {
            pack: Pack::Seidr,
            canvas_alpha: 0.1,
        });
        assert!((low[3] - Look::MIN_ALPHA).abs() < 0.01);
    }

    #[test]
    fn look_file_round_trips_and_damage_falls_back() {
        let dir = std::env::temp_dir().join(format!("nv-app-look-{}", std::process::id()));
        let path = dir.join("look.toml");
        assert_eq!(load(&path), Look::default(), "missing file");
        save(&path, &Look::new(Pack::Navy, 0.7)).unwrap();
        let back = load(&path);
        assert_eq!(back.pack, Pack::Navy);
        assert!((back.canvas_alpha - 0.7).abs() < 1e-6);
        std::fs::write(&path, "pack = 3\n").unwrap();
        assert_eq!(load(&path), Look::default(), "damaged file");
        std::fs::write(&path, "pack = \"plaid\"\ncanvas_opacity = 0.2\n").unwrap();
        assert_eq!(
            load(&path),
            Look::new(Look::default().pack, Look::MIN_ALPHA)
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn button_helpers_apply_nv_look_roles() {
        let pal = Palette::of(&Pack::Seidr.tokens());
        assert!(!pal.button_style(ButtonRole::Tool).framed);
        assert!(pal.button_style(ButtonRole::Action).framed);

        let mut style = style_for(&Pack::Seidr.tokens());
        apply_button_role(&mut style, &pal, ButtonRole::Tool);
        assert_eq!(style.visuals.widgets.inactive.bg_fill, Color32::TRANSPARENT);
        assert_eq!(style.visuals.widgets.inactive.bg_stroke, Stroke::NONE);

        apply_button_role(&mut style, &pal, ButtonRole::Action);
        assert_eq!(style.visuals.widgets.inactive.bg_fill, pal.raised);
        assert_eq!(
            style.visuals.widgets.inactive.bg_stroke,
            Stroke::new(1.0, pal.hairline)
        );
    }

    /// Every text shape drawn in a frame, with the colour each of its glyphs ends up in (the
    /// galley's own colour, or the painter's colour where the galley left a placeholder) and the
    /// opacity it is drawn at.
    fn texts(out: &egui::FullOutput) -> Vec<(String, Vec<Color32>, f32)> {
        fn walk(s: &egui::Shape, found: &mut Vec<(String, Vec<Color32>, f32)>) {
            match s {
                egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, found)),
                egui::Shape::Text(t) => {
                    let colours = t
                        .galley
                        .job
                        .sections
                        .iter()
                        .map(|sec| {
                            let c = sec.format.color;
                            let c = if c == Color32::PLACEHOLDER {
                                t.fallback_color
                            } else {
                                c
                            };
                            t.override_text_color.unwrap_or(c)
                        })
                        .collect();
                    found.push((t.galley.text().to_owned(), colours, t.opacity_factor));
                }
                _ => {}
            }
        }
        let mut found = Vec::new();
        for c in &out.shapes {
            walk(&c.shape, &mut found);
        }
        found
    }

    /// Fills of the rectangles drawn in a frame.
    fn fills(out: &egui::FullOutput) -> Vec<Color32> {
        out.shapes
            .iter()
            .filter_map(|c| match &c.shape {
                egui::Shape::Rect(r) => Some(r.fill),
                _ => None,
            })
            .collect()
    }

    fn frame(ctx: &egui::Context, add: impl FnMut(&mut Ui)) -> egui::FullOutput {
        let mut add = add;
        // Two frames: the first one installs the fonts.
        let input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                pos2(0.0, 0.0),
                vec2(800.0, 400.0),
            )),
            ..Default::default()
        };
        ctx.run_ui(input(), |ui| add(ui)).textures_delta.clear();
        let mut out = ctx.run_ui(input(), |ui| add(ui));
        out.textures_delta.clear();
        out
    }

    #[test]
    fn disabled_buttons_paint_their_text_in_the_disabled_colour() {
        for pack in Pack::ALL {
            let ctx = egui::Context::default();
            apply(&ctx, pack);
            let pal = Palette::of(&pack.tokens());
            let out = frame(&ctx, |ui| {
                ui.horizontal(|ui| {
                    tool_button_named(ui, &pal, "Cut on", "Cut on", true);
                    tool_button_named(ui, &pal, "Cut off", "Cut off", false);
                    action_icon_button(ui, &pal, Some(Icon::Undo), Some("Undo off"), "Undo", false);
                });
            });
            let texts = texts(&out);
            let colour_of = |label: &str| {
                let (_, c, _) = texts
                    .iter()
                    .find(|(t, _, _)| t == label)
                    .unwrap_or_else(|| panic!("{pack:?}: {label} drawn"));
                assert!(c.iter().all(|x| *x == c[0]), "one colour");
                c[0]
            };
            let tool = pal.button_style(ButtonRole::Tool);
            assert_eq!(colour_of("Cut on"), color(tool.text), "{pack:?} at rest");
            assert_eq!(colour_of("Cut off"), pal.text_disabled, "{pack:?} off");
            assert_eq!(
                colour_of("Undo off"),
                pal.text_disabled,
                "{pack:?} action off"
            );
            assert_ne!(colour_of("Cut on"), colour_of("Cut off"));
        }
    }

    #[test]
    fn a_disabled_primary_button_is_raised_with_disabled_text_not_a_dimmed_accent() {
        let ctx = egui::Context::default();
        apply(&ctx, Pack::Seidr);
        let pal = Palette::of(&Pack::Seidr.tokens());
        let out = frame(&ctx, |ui| {
            ui.add_enabled(false, primary_button(&pal, "Apply"));
            ui.add_enabled(true, primary_button(&pal, "Save profile"));
        });
        let texts = texts(&out);
        let (_, c, opacity) = texts.iter().find(|(t, _, _)| t == "Apply").unwrap();
        assert!(c.iter().all(|x| *x == pal.text_disabled), "{c:?}");
        assert!((opacity - 1.0).abs() < 1e-3, "not faded: {opacity}");
        let (_, c, _) = texts.iter().find(|(t, _, _)| t == "Save profile").unwrap();
        assert!(c.iter().all(|x| *x == pal.on_accent));
        let fills = fills(&out);
        assert!(fills.contains(&pal.raised), "disabled face is raised");
        assert!(fills.contains(&pal.accent), "enabled face is the accent");
    }
}
