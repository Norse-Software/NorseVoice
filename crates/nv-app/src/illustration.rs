//! Pictures of the devices for the top of the device view, keyed by model key.
//!
//! The known models get our own vector illustrations from `assets/illustrations/` (no pictures
//! from the maker, no logos, no brand text, no `<text>`). They are 4:3 with a transparent
//! background and are rasterised by `egui_extras` (resvg) at the size shown, so they stay sharp on
//! HiDPI. Any other device gets a plain line drawing in the pack's colours ([`Palette`]). Nothing
//! here animates or asks for a repaint.

use crate::look::Palette;
use eframe::egui::{CornerRadius, Image, Painter, Pos2, Rect, Stroke, StrokeKind, Ui, vec2};
use std::sync::OnceLock;

/// Width over height of the illustrations (`viewBox="0 0 800 600"`).
pub const ASPECT: f32 = 4.0 / 3.0;

const BROADCAST_MIC_SVG: &[u8] = include_bytes!("../../../assets/illustrations/broadcast-mic.svg");
const WIRELESS_KIT_SVG: &[u8] =
    include_bytes!("../../../assets/illustrations/wireless-micro-kit.svg");
/// A placeholder until a drawing from our own photos replaces it.
const CONDENSER_SVG: &[u8] = include_bytes!("../../../assets/illustrations/studio-condenser.svg");

/// The full drawing is `0 0 800 600` with a wide studio glow round the subject. The device view
/// shows the middle 80 % (still 4:3), so the device is drawn larger in the small hero picture.
const FULL_VIEW_BOX: &str = r#"viewBox="0 0 800 600" width="800" height="600""#;
const HERO_VIEW_BOX: &str = r#"viewBox="80 60 640 480" width="640" height="480""#;

/// The SVG as shown: the hero crop of `source`.
fn cropped(source: &[u8]) -> Vec<u8> {
    let text = std::str::from_utf8(source).unwrap_or_default();
    text.replacen(FULL_VIEW_BOX, HERO_VIEW_BOX, 1).into_bytes()
}

/// The illustration for a known model, as `(uri, svg bytes)`, cropped for the device view.
fn svg_for(model: &str) -> Option<(&'static str, &'static [u8])> {
    static MIC: OnceLock<Vec<u8>> = OnceLock::new();
    static KIT: OnceLock<Vec<u8>> = OnceLock::new();
    static CONDENSER: OnceLock<Vec<u8>> = OnceLock::new();
    match model {
        "podmic-usb" => Some((
            "bytes://nv-illustration/broadcast-mic.svg",
            MIC.get_or_init(|| cropped(BROADCAST_MIC_SVG)).as_slice(),
        )),
        "wireless-micro" => Some((
            "bytes://nv-illustration/wireless-micro-kit.svg",
            KIT.get_or_init(|| cropped(WIRELESS_KIT_SVG)).as_slice(),
        )),
        "nt-usb-plus" => Some((
            "bytes://nv-illustration/studio-condenser.svg",
            CONDENSER.get_or_init(|| cropped(CONDENSER_SVG)).as_slice(),
        )),
        _ => None,
    }
}

/// Shows the model's picture in `rect`, kept at its own shape and centred. Needs the image
/// loaders (`icons::install`).
pub fn show(ui: &Ui, rect: Rect, model: &str, pal: &Palette) {
    match svg_for(model) {
        Some((uri, bytes)) => {
            let w = rect.width().min(rect.height() * ASPECT);
            let area = Rect::from_center_size(rect.center(), vec2(w, w / ASPECT));
            Image::from_bytes(uri, bytes).paint_at(ui, area);
        }
        None => draw(ui.painter(), rect, pal),
    }
}

/// A one-line plain description of a model, for the device view.
pub fn description(model: &str) -> &'static str {
    match model {
        "podmic-usb" => "Dynamic USB and XLR microphone",
        "wireless-micro" => "Wireless transmitter and receiver",
        "nt-usb-plus" => "Condenser USB microphone with headphone output",
        _ => "USB audio device",
    }
}

/// What a screen reader says for the drawing.
pub fn alt_text(model: &str) -> &'static str {
    match model {
        "podmic-usb" => {
            "Illustration of a dynamic microphone with a foam front in a yoke mount, with a control wheel and a green status light at the back"
        }
        "wireless-micro" => {
            "Illustration of an open charging case, two clip-on transmitters and a USB-C receiver"
        }
        "nt-usb-plus" => {
            "Illustration of a condenser microphone with a mesh head in a wrap-around frame, two side dials and a headphone socket, on a small tripod"
        }
        _ => "Drawing of an audio device",
    }
}

/// Draws the plain line drawing for a device we have no illustration for into `rect` (best square).
fn draw(painter: &Painter, rect: Rect, pal: &Palette) {
    let side = rect.width().min(rect.height());
    let area = Rect::from_center_size(rect.center(), vec2(side, side));
    let pen = Pen {
        area,
        s: side / 120.0,
        pal,
    };
    generic(painter, &pen);
}

/// Maps a 0..1 drawing grid into the area, and holds the stroke weights.
struct Pen<'a> {
    area: Rect,
    s: f32,
    pal: &'a Palette,
}

impl Pen<'_> {
    fn p(&self, x: f32, y: f32) -> Pos2 {
        self.area.lerp_inside(vec2(x, y))
    }

    fn r(&self, x0: f32, y0: f32, x1: f32, y1: f32) -> Rect {
        Rect::from_min_max(self.p(x0, y0), self.p(x1, y1))
    }

    fn outline(&self) -> Stroke {
        Stroke::new(1.75 * self.s, self.pal.text_dim)
    }

    fn fine(&self) -> Stroke {
        Stroke::new(1.0 * self.s, self.pal.text_faint)
    }

    fn radius(&self, r: f32) -> CornerRadius {
        CornerRadius::same((r * self.s).round().clamp(0.0, 255.0) as u8)
    }

    fn body(&self, painter: &Painter, rect: Rect, r: f32) {
        painter.rect(
            rect,
            self.radius(r),
            self.pal.raised,
            self.outline(),
            StrokeKind::Middle,
        );
    }
}

/// An end-address dynamic microphone: grille head with lines, an accent band, the body, a yoke
/// with two knobs and a stand stub.
/// Anything else: a rounded box with a round grille and a cable.
fn generic(painter: &Painter, pen: &Pen<'_>) {
    let pal = pen.pal;
    painter.line(
        vec![
            pen.p(0.5, 0.72),
            pen.p(0.5, 0.82),
            pen.p(0.62, 0.88),
            pen.p(0.80, 0.88),
        ],
        Stroke::new(2.0 * pen.s, pal.text_dim),
    );
    pen.body(painter, pen.r(0.28, 0.20, 0.72, 0.72), 10.0);
    painter.circle(pen.p(0.5, 0.42), 11.0 * pen.s, pal.well, pen.outline());
    painter.circle_stroke(pen.p(0.5, 0.42), 5.0 * pen.s, pen.fine());
    painter.circle_filled(pen.p(0.5, 0.63), 2.0 * pen.s, pal.accent);
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_drivers::models;

    #[test]
    fn every_known_model_has_its_own_words() {
        for m in models::ALL {
            assert_ne!(description(m.key), description("unknown"), "{}", m.key);
            assert_ne!(alt_text(m.key), alt_text("unknown"), "{}", m.key);
        }
        // Plain words, no brand names.
        for key in ["podmic-usb", "wireless-micro", "nt-usb-plus", "x"] {
            for t in [description(key), alt_text(key)] {
                assert!(!t.contains("RØDE") && !t.contains("Rode"), "{t}");
            }
        }
    }

    /// All illustrations parse with the renderer egui_extras uses, are 4:3, draw something,
    /// and hold no text, scripts or links (nothing to leak a brand or reach out).
    #[test]
    fn illustrations_are_plain_4_3_vectors_that_draw() {
        for m in models::ALL {
            let (uri, svg) = svg_for(m.key).expect("every known model has an illustration");
            assert!(uri.ends_with(".svg"), "{uri}");
            let text = std::str::from_utf8(svg).expect("utf-8");
            assert!(
                text.contains(HERO_VIEW_BOX),
                "{} is cropped for the hero",
                m.key
            );
            for bad in [
                "<text",
                "<script",
                "href=\"http",
                "<image",
                "@import",
                "RØDE",
                "Rode",
            ] {
                assert!(!text.contains(bad), "{} holds {bad}", m.key);
            }
            let tree = resvg::usvg::Tree::from_data(svg, &resvg::usvg::Options::default())
                .expect("the illustration parses");
            let size = tree.size();
            assert!(
                (size.width() / size.height() - ASPECT).abs() < 1e-3,
                "{}",
                m.key
            );
            let mut map = resvg::tiny_skia::Pixmap::new(160, 120).expect("pixmap");
            let t = resvg::tiny_skia::Transform::from_scale(
                160.0 / size.width(),
                120.0 / size.height(),
            );
            resvg::render(&tree, t, &mut map.as_mut());
            let ink = map.pixels().iter().filter(|p| p.alpha() > 128).count();
            assert!(ink > 160 * 120 / 20, "{} draws too little: {ink}", m.key);
        }
        assert!(svg_for("unknown").is_none());
    }
}
