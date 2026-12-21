//! The Norse Voice text logo drawn inside the app (header and About).
//!
//! "Norse" in Germania One and "Voice" in Manrope SemiBold, outlined, made with the Norse logo
//! generator (`make-logo2.py Voice --ratio 0.85 --gap 0.2`, the settings of the Norse Software
//! logo; see `assets/brand/README.md`). The PNG is cropped from the dark variant, built in, and
//! decoded once per egui context; a failed decode falls back to plain text. Copied from Norse
//! Charts' `brand.rs` (D35), not shared with it.

use eframe::egui::{self, Color32, Context, Id, RichText, TextureHandle, TextureOptions, Ui, Vec2};

/// The text logo for dark backgrounds, cropped, 96 px high. Every colour pack is dark.
const LOGO_DARK_PNG: &[u8] = include_bytes!("../../../assets/brand/norse-voice-logo-dark.png");

/// "Norse" on dark backgrounds (brand rule), for the text fallback.
const NORSE_CREAM: Color32 = Color32::from_rgb(0xF2, 0xEF, 0xE6);

fn decode(bytes: &[u8]) -> Option<egui::ColorImage> {
    let rgba = image::load_from_memory_with_format(bytes, image::ImageFormat::Png)
        .ok()?
        .into_rgba8();
    Some(egui::ColorImage::from_rgba_unmultiplied(
        [rgba.width() as usize, rgba.height() as usize],
        rgba.as_raw(),
    ))
}

/// The texture, decoded on first use and kept (also when decoding failed).
fn cached(ctx: &Context) -> Option<TextureHandle> {
    let id = Id::NULL.with("norse_voice_brand_logo");
    if let Some(found) = ctx.data(|d| d.get_temp::<Option<TextureHandle>>(id)) {
        return found;
    }
    let tex = decode(LOGO_DARK_PNG)
        .map(|img| ctx.load_texture("norse-voice-logo", img, TextureOptions::LINEAR));
    ctx.data_mut(|d| d.insert_temp(id, tex.clone()));
    tex
}

/// Draws the text logo `height` points high, named "Norse Voice" for assistive technology.
pub fn logo(ui: &mut Ui, height: f32) {
    let Some(tex) = cached(ui.ctx()) else {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.label(
                RichText::new("Norse")
                    .size(height)
                    .strong()
                    .color(NORSE_CREAM),
            );
            ui.label(
                RichText::new("Voice")
                    .size(height)
                    .strong()
                    .color(crate::look::APP_COLOUR),
            );
        });
        return;
    };
    let [w, h] = tex.size();
    let size = Vec2::new(height * w as f32 / h as f32, height);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::hover());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Image, true, "Norse Voice"));
    if ui.is_rect_visible(rect) {
        egui::Image::new((tex.id(), size)).paint_at(ui, rect);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_built_in_logo_decodes_and_is_wide() {
        let img = decode(LOGO_DARK_PNG).expect("decodes");
        let [w, h] = img.size;
        assert_eq!(h, 96);
        assert!(w > 5 * h && w < 7 * h, "{w}x{h}");
    }
}
