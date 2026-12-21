//! The "Generate a sound…" sheet of the Soundboard tab (D17.44): a sound made by code in Norse
//! Voice from a recipe (censor beep, countdown, ding, swoosh and so on), with a few controls.
//! "Preview" plays it in the headphones only and stores nothing; "Add to pad" and "Add to library"
//! store it like an imported sound (CC0, generated with Norse Voice).
//!
//! The recipes and their limits come from the service, so the sheet and the service never
//! disagree. The service makes the sound; the window never waits for it (the request goes on a
//! thread of its own, `Backend::call_later`). Like the rest of the tab, nothing here sends a
//! request: it sets what the view shows and returns [`SbAction`]s.

use super::state::{SbAction, SoundboardView, length_text};
use crate::icons::Icon;
use crate::look::{self, Palette, RADIUS_SM};
use crate::look_pro::{self, Weight, size, space};
use crate::studio::kit;
use crate::widgets;
use eframe::egui::{
    self, CornerRadius, RichText, Role, ScrollArea, Sense, Ui, WidgetInfo, pos2, vec2,
};
use nv_ipc::{SoundboardRecipe, SoundboardSynthParams};

/// The height of a recipe tile.
const TILE: f32 = 32.0;
/// The width of the labels in front of the controls.
const LABEL_W: f32 = 76.0;
/// The width of the value after a slider.
const VALUE_W: f32 = 72.0;
/// Pitch range in semitones (the service checks it too).
pub const PITCH: (f32, f32) = (-12.0, 12.0);
/// Brightness range in percent.
pub const BRIGHTNESS: (f32, f32) = (0.0, 100.0);
/// The recipe's own brightness.
pub const DEFAULT_BRIGHTNESS: f32 = 50.0;

/// What "Generate a sound…" knows.
#[derive(Clone, Debug, PartialEq)]
pub struct GenerateView {
    /// The sheet is open (it takes the inspector's place).
    pub open: bool,
    /// The recipes from the service.
    pub recipes: Vec<SoundboardRecipe>,
    /// The recipes were asked for and came (or were refused).
    pub loaded: bool,
    /// Why the recipes could not be read, if they could not.
    pub unavailable: Option<String>,
    /// The chosen recipe's id.
    pub recipe: Option<String>,
    /// Length in milliseconds.
    pub length_ms: u32,
    /// Pitch in semitones.
    pub pitch: f32,
    /// Brightness in percent.
    pub brightness: f32,
    /// The empty pad it was opened from, if any: "Add to pad" puts the sound there.
    pub slot: Option<u8>,
    /// A sound is being made (or previewed); the buttons wait.
    pub busy: bool,
    /// What the last action did, in a line.
    pub status: Option<String>,
}

impl Default for GenerateView {
    fn default() -> Self {
        GenerateView {
            open: false,
            recipes: Vec::new(),
            loaded: false,
            unavailable: None,
            recipe: None,
            length_ms: 0,
            pitch: 0.0,
            brightness: DEFAULT_BRIGHTNESS,
            slot: None,
            busy: false,
            status: None,
        }
    }
}

impl GenerateView {
    /// Opens the sheet, for the empty pad `slot` when it was opened from one.
    pub fn open_for(&mut self, slot: Option<u8>) {
        self.open = true;
        self.slot = slot;
        self.status = None;
    }

    /// Takes the recipes; keeps the chosen one when it is still there, else picks the first.
    pub fn set_recipes(&mut self, recipes: Vec<SoundboardRecipe>) {
        self.recipes = recipes;
        self.loaded = true;
        self.unavailable = None;
        let keep = self
            .recipe
            .clone()
            .filter(|id| self.recipes.iter().any(|r| &r.id == id));
        match keep {
            Some(id) => {
                // Lengths stay within the (maybe changed) limits.
                if let Some(r) = self.chosen().cloned() {
                    self.length_ms = self.length_ms.clamp(r.min_length_ms, r.max_length_ms);
                }
                self.recipe = Some(id);
            }
            None => {
                if let Some(first) = self.recipes.first().map(|r| r.id.clone()) {
                    self.choose(&first);
                }
            }
        }
    }

    /// The chosen recipe.
    pub fn chosen(&self) -> Option<&SoundboardRecipe> {
        let id = self.recipe.as_deref()?;
        self.recipes.iter().find(|r| r.id == id)
    }

    /// Chooses a recipe and sets its own sound (default length, pitch 0, brightness 50).
    pub fn choose(&mut self, id: &str) {
        let Some(r) = self.recipes.iter().find(|r| r.id == id) else {
            return;
        };
        self.length_ms = r.default_length_ms;
        self.recipe = Some(r.id.clone());
        self.pitch = 0.0;
        self.brightness = DEFAULT_BRIGHTNESS;
    }

    /// Back to the chosen recipe's own sound.
    pub fn reset(&mut self) {
        if let Some(id) = self.recipe.clone() {
            self.choose(&id);
        }
    }

    /// True when the controls are the recipe's own sound.
    pub fn is_default(&self) -> bool {
        self.chosen().is_none_or(|r| {
            self.length_ms == r.default_length_ms
                && self.pitch == 0.0
                && self.brightness == DEFAULT_BRIGHTNESS
        })
    }

    /// The controls as the service takes them, within their limits.
    pub fn params(&self) -> SoundboardSynthParams {
        let (lo, hi) = self.chosen().map_or((self.length_ms, self.length_ms), |r| {
            (r.min_length_ms, r.max_length_ms)
        });
        SoundboardSynthParams {
            length_ms: Some(self.length_ms.clamp(lo, hi)),
            pitch: Some((self.pitch.clamp(PITCH.0, PITCH.1) * 10.0).round() / 10.0),
            brightness: Some(self.brightness.clamp(BRIGHTNESS.0, BRIGHTNESS.1).round()),
        }
    }

    /// "Preview": the sound in the headphones, nothing stored.
    pub fn preview_action(&self) -> Option<SbAction> {
        Some(SbAction::GeneratePreview {
            recipe: self.recipe.clone()?,
            params: self.params(),
        })
    }

    /// "Add to pad" (`slot`: the pad, else the first empty one) or "Add to library".
    pub fn add_action(&self, slot: Option<u8>, library_only: bool) -> Option<SbAction> {
        Some(SbAction::Generate {
            recipe: self.recipe.clone()?,
            params: self.params(),
            slot: if library_only { None } else { slot },
            library_only,
        })
    }
}

/// The pad "Add to pad" uses: the pad the sheet was opened from while it is still empty, else
/// the selected empty pad, else the first empty one.
pub fn target_slot(view: &SoundboardView) -> Option<u8> {
    view.generate
        .slot
        .filter(|s| view.pad_at(*s).is_none())
        .or_else(|| view.selected_empty_or_first())
}

/// "+3.5 st", "0 st", "−2 st".
pub fn pitch_text(st: f32) -> String {
    let v = (st * 10.0).round() / 10.0;
    let body = if v.fract() == 0.0 {
        format!("{}", v.abs() as i32)
    } else {
        format!("{:.1}", v.abs())
    };
    if v > 0.0 {
        format!("+{body} st")
    } else if v < 0.0 {
        format!("{}{body} st", look_pro::MINUS)
    } else {
        "0 st".to_owned()
    }
}

// ---------------------------------------------------------------------------------------------
// Drawing
// ---------------------------------------------------------------------------------------------

fn small(ui: &Ui, text: impl Into<String>, pal: &Palette) -> RichText {
    RichText::new(text)
        .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
        .color(pal.text_dim)
}

/// Draws the sheet's content into `ui`.
pub fn show(ui: &mut Ui, view: &mut SoundboardView, pal: &Palette, out: &mut Vec<SbAction>) {
    if !view.generate.loaded {
        if !view.generate.busy {
            view.generate.busy = true;
            out.push(SbAction::GenerateRecipes);
        }
        ui.label(small(ui, "Reading the recipes\u{2026}", pal));
        return;
    }
    if let Some(why) = view.generate.unavailable.clone() {
        kit::placeholder(
            ui,
            pal,
            &format!("The sound generator is not available: {why}"),
        );
        return;
    }
    let prev = ui.spacing().scroll;
    ui.spacing_mut().scroll = egui::style::ScrollStyle::solid();
    ScrollArea::vertical()
        .id_salt("nv-soundboard-generate")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = space::SM;
            let w = (ui.available_width() - space::MD).max(200.0);
            ui.set_width(w);
            ui.add(
                egui::Label::new(small(
                    ui,
                    "Sounds made by Voice itself, from a recipe: nothing is downloaded. \
                     They are yours to use anywhere (CC0).",
                    pal,
                ))
                .wrap(),
            );
            recipes(ui, view, pal, w);
            rule(ui, pal);
            controls(ui, view, pal);
            rule(ui, pal);
            buttons(ui, view, pal, out);
        });
    ui.spacing_mut().scroll = prev;
}

fn rule(ui: &mut Ui, pal: &Palette) {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter().rect_filled(r, 0.0, pal.hairline);
}

/// The recipes as a grid of tiles, two (or three, when there is room) to a row: all thirteen in
/// view without scrolling. The chosen one carries the accent line.
fn recipes(ui: &mut Ui, view: &mut SoundboardView, pal: &Palette, width: f32) {
    let list = view.generate.recipes.clone();
    let cols = if width >= 520.0 { 3 } else { 2 };
    let gap = space::XS;
    let tile_w = ((width - gap * (cols as f32 - 1.0)) / cols as f32).floor();
    for row in list.chunks(cols) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for r in row {
                recipe_tile(ui, view, pal, r, tile_w);
            }
        });
    }
}

fn recipe_tile(
    ui: &mut Ui,
    view: &mut SoundboardView,
    pal: &Palette,
    r: &SoundboardRecipe,
    width: f32,
) {
    let on = view.generate.recipe.as_deref() == Some(r.id.as_str());
    let (rect, resp) = ui.allocate_exact_size(vec2(width, TILE), Sense::click());
    if ui.is_rect_visible(rect) {
        let fill = if on {
            pal.raised
        } else if resp.hovered() {
            pal.hover
        } else {
            pal.well
        };
        ui.painter()
            .rect_filled(rect, CornerRadius::same(RADIUS_SM), fill);
        let clip = ui.painter().with_clip_rect(rect.shrink2(vec2(4.0, 0.0)));
        clip.text(
            pos2(rect.left() + 10.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            &r.name,
            look_pro::font(
                ui.ctx(),
                if on { Weight::Medium } else { Weight::Regular },
                size::LABEL,
            ),
            if on { pal.text } else { pal.text_dim },
        );
        if on {
            let line = egui::Rect::from_min_max(
                pos2(rect.left(), rect.top() + 6.0),
                pos2(rect.left() + 2.0, rect.bottom() - 6.0),
            );
            ui.painter()
                .rect_filled(line, CornerRadius::same(1), pal.accent);
        }
    }
    crate::widgets::focus_ring(ui, pal, rect, RADIUS_SM, &resp);
    let name = format!("Recipe {}", r.name);
    resp.widget_info(|| WidgetInfo::selected(Role::Button, true, on, &name));
    let line = r.description.clone();
    ui.ctx()
        .accesskit_node_builder(resp.id, |b| b.set_description(line));
    let resp = resp.on_hover_text(&r.description);
    if resp.clicked() && !on {
        view.generate.choose(&r.id);
        view.generate.status = None;
    }
}

/// A row: a quiet label, a slider, and the value.
fn slider_row(
    ui: &mut Ui,
    pal: &Palette,
    label: &str,
    name: &str,
    value: &mut f32,
    range: widgets::Range,
    shown: &str,
) -> egui::Response {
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
        let w = (ui.available_width() - VALUE_W - space::SM).max(80.0);
        let resp = ui
            .allocate_ui(vec2(w, space::CONTROL), |ui| {
                widgets::well_slider(ui, pal, name, value, range, true, true)
            })
            .inner;
        look_pro::readout_text(ui, pal, shown, "", size::LABEL, VALUE_W, pal.text);
        resp
    })
    .inner
}

fn controls(ui: &mut Ui, view: &mut SoundboardView, pal: &Palette) {
    let Some(r) = view.generate.chosen().cloned() else {
        ui.label(small(ui, "Choose a recipe.", pal));
        return;
    };
    ui.label(
        RichText::new(&r.name)
            .font(look_pro::font(ui.ctx(), Weight::Medium, size::TITLE))
            .color(pal.text),
    );
    ui.add(egui::Label::new(small(ui, r.description.clone(), pal)).wrap());
    let g = &mut view.generate;
    // Length: steps of 10 ms below 2 s, 50 ms above.
    let step = if r.max_length_ms > 2_000 { 50.0 } else { 10.0 };
    let mut len = g.length_ms as f32;
    let shown = length_text(u64::from(g.length_ms));
    if slider_row(
        ui,
        pal,
        "Length",
        "Length",
        &mut len,
        widgets::Range {
            min: r.min_length_ms as f32,
            max: r.max_length_ms as f32,
            step,
        },
        &shown,
    )
    .changed()
    {
        g.length_ms = (len.round() as u32).clamp(r.min_length_ms, r.max_length_ms);
        g.status = None;
    }
    let shown = pitch_text(g.pitch);
    if slider_row(
        ui,
        pal,
        "Pitch",
        "Pitch in semitones",
        &mut g.pitch,
        widgets::Range {
            min: PITCH.0,
            max: PITCH.1,
            step: 0.5,
        },
        &shown,
    )
    .changed()
    {
        g.status = None;
    }
    let shown = format!("{}%", g.brightness.round() as i32);
    if slider_row(
        ui,
        pal,
        "Brightness",
        "Brightness",
        &mut g.brightness,
        widgets::Range {
            min: BRIGHTNESS.0,
            max: BRIGHTNESS.1,
            step: 1.0,
        },
        &shown,
    )
    .changed()
    {
        g.status = None;
    }
    ui.horizontal_wrapped(|ui| {
        ui.label(small(ui, format!("Brightness {}.", r.brightness_does), pal));
        let reset = ui.add_enabled_ui(!g.is_default(), |ui| {
            kit::tool_button(ui, pal, Some(Icon::Restore), "Reset", true, None)
        });
        if reset
            .inner
            .on_hover_text("Back to the recipe's own length, pitch and brightness")
            .clicked()
        {
            g.reset();
        }
    });
}

fn buttons(ui: &mut Ui, view: &mut SoundboardView, pal: &Palette, out: &mut Vec<SbAction>) {
    let ready = view.generate.chosen().is_some() && !view.generate.busy;
    let can_play = ready && view.status.available;
    let target = target_slot(view);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = space::XS;
        let preview = ui.add_enabled_ui(can_play, |ui| {
            look::action_icon_button(
                ui,
                pal,
                Some(Icon::Headphones),
                Some("Preview"),
                "Preview",
                true,
            )
        });
        if preview
            .inner
            .on_hover_text("Plays it in your headphones only. Nothing is stored or recorded.")
            .on_disabled_hover_text(if view.generate.busy {
                "Making the sound\u{2026}"
            } else {
                "The soundboard can't play now"
            })
            .clicked()
            && let Some(a) = view.generate.preview_action()
        {
            view.generate.busy = true;
            view.generate.status = Some("Making the preview\u{2026}".into());
            out.push(a);
        }
        let pad_label = match target {
            Some(s) => format!("Add to pad {}", s + 1),
            None => "Add to pad".to_owned(),
        };
        let add = ui.add_enabled_ui(ready && target.is_some(), |ui| {
            look::action_icon_button(
                ui,
                pal,
                Some(Icon::Plus),
                Some(&pad_label),
                &pad_label,
                true,
            )
        });
        if add
            .inner
            .on_hover_text("Makes the sound, keeps it in the library and puts it on this empty pad")
            .on_disabled_hover_text(if target.is_none() {
                "Every pad in this bank has a sound. Add to library instead."
            } else {
                "Making the sound\u{2026}"
            })
            .clicked()
            && let Some(a) = view.generate.add_action(target, false)
        {
            view.generate.busy = true;
            view.generate.status = Some("Making the sound\u{2026}".into());
            out.push(a);
        }
        let lib = ui.add_enabled_ui(ready, |ui| {
            look::action_icon_button(
                ui,
                pal,
                Some(Icon::Folder),
                Some("Add to library"),
                "Add to library",
                true,
            )
        });
        if lib
            .inner
            .on_hover_text("Makes the sound and keeps it in the library, on no pad yet")
            .clicked()
            && let Some(a) = view.generate.add_action(None, true)
        {
            view.generate.busy = true;
            view.generate.status = Some("Making the sound\u{2026}".into());
            out.push(a);
        }
    });
    if let Some(s) = &view.generate.status {
        ui.add(egui::Label::new(small(ui, s.clone(), pal)).wrap());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recipe(id: &str, min: u32, def: u32, max: u32) -> SoundboardRecipe {
        SoundboardRecipe {
            id: id.into(),
            name: id.to_uppercase(),
            description: format!("The {id} sound."),
            default_length_ms: def,
            min_length_ms: min,
            max_length_ms: max,
            min_pitch: -12.0,
            max_pitch: 12.0,
            brightness_does: "adds harmonics".into(),
        }
    }

    fn loaded() -> GenerateView {
        let mut g = GenerateView::default();
        g.set_recipes(vec![
            recipe("censor-beep", 100, 1_000, 10_000),
            recipe("ding", 300, 1_500, 5_000),
        ]);
        g
    }

    #[test]
    fn the_first_recipe_is_chosen_with_its_own_sound() {
        let g = loaded();
        assert_eq!(g.recipe.as_deref(), Some("censor-beep"));
        assert_eq!(g.length_ms, 1_000);
        assert!(g.is_default());
        assert_eq!(
            g.params(),
            SoundboardSynthParams {
                length_ms: Some(1_000),
                pitch: Some(0.0),
                brightness: Some(50.0),
            }
        );
    }

    #[test]
    fn choosing_a_recipe_takes_its_length_and_reset_goes_back() {
        let mut g = loaded();
        g.pitch = 3.0;
        g.choose("ding");
        assert_eq!(g.length_ms, 1_500);
        assert_eq!(g.pitch, 0.0, "a new recipe starts from its own sound");
        g.brightness = 80.0;
        g.length_ms = 900;
        assert!(!g.is_default());
        g.reset();
        assert!(g.is_default());
        assert_eq!(g.length_ms, 1_500);
        g.choose("no-such-recipe");
        assert_eq!(
            g.recipe.as_deref(),
            Some("ding"),
            "unknown ids change nothing"
        );
    }

    #[test]
    fn the_params_stay_within_their_limits() {
        let mut g = loaded();
        g.choose("ding");
        g.length_ms = 60_000;
        g.pitch = 30.0;
        g.brightness = -4.0;
        let p = g.params();
        assert_eq!(p.length_ms, Some(5_000));
        assert_eq!(p.pitch, Some(12.0));
        assert_eq!(p.brightness, Some(0.0));
        g.pitch = 2.26;
        assert_eq!(g.params().pitch, Some(2.3));
    }

    #[test]
    fn new_recipes_keep_the_choice_and_clamp_its_length() {
        let mut g = loaded();
        g.choose("ding");
        g.length_ms = 4_000;
        g.set_recipes(vec![
            recipe("ding", 300, 1_500, 3_000),
            recipe("pop", 40, 120, 500),
        ]);
        assert_eq!(g.recipe.as_deref(), Some("ding"));
        assert_eq!(g.length_ms, 3_000);
        g.set_recipes(vec![recipe("pop", 40, 120, 500)]);
        assert_eq!(
            g.recipe.as_deref(),
            Some("pop"),
            "a recipe that is gone is replaced"
        );
        assert_eq!(g.length_ms, 120);
    }

    #[test]
    fn the_actions_carry_the_recipe_controls_and_target() {
        let g = loaded();
        let Some(SbAction::GeneratePreview { recipe, params }) = g.preview_action() else {
            panic!("preview");
        };
        assert_eq!(recipe, "censor-beep");
        assert_eq!(params, g.params());
        assert_eq!(
            g.add_action(Some(4), false),
            Some(SbAction::Generate {
                recipe: "censor-beep".into(),
                params: g.params(),
                slot: Some(4),
                library_only: false,
            })
        );
        assert!(matches!(
            g.add_action(Some(4), true),
            Some(SbAction::Generate {
                slot: None,
                library_only: true,
                ..
            })
        ));
        assert_eq!(
            GenerateView::default().preview_action(),
            None,
            "no recipe yet"
        );
    }

    #[test]
    fn pitch_reads_in_semitones() {
        assert_eq!(pitch_text(0.0), "0 st");
        assert_eq!(pitch_text(3.0), "+3 st");
        assert_eq!(pitch_text(2.5), "+2.5 st");
        assert_eq!(pitch_text(-12.0), "\u{2212}12 st");
    }
}
