//! Interface icons: own work (MIT, see `assets/icons/LICENSES.md`), written by
//! `tools/icons/make_icons.py` into `assets/icons/glyphs/`, embedded in the binary and rasterised by
//! `egui_extras` (resvg) at the size they are shown, so they stay sharp on HiDPI.
//!
//! The style, the generator and the picking of the master are copied from Norse Software's other
//! program Norse Vecpixel (D35: a copy, not a dependency).
//!
//! Every icon has two masters: one drawn on a 16 grid (used when the icon covers 18 physical pixels
//! or fewer) and one on a 24 grid, plus an "active" form of the 24 master (bodies solid) for the
//! chosen tool or the switched-on stage. The master is picked by PHYSICAL pixels, so a 20 pt icon on
//! a 1.5x monitor (30 px) uses the 24 master and a 14 pt one on a 1x monitor the 16 master.
//!
//! Colour comes from the theme: the files use `currentColor`, the program makes it white and tints
//! the picture with a [`Palette`](crate::look::Palette) role (`text_dim` at rest, `text` on hover,
//! `accent` when chosen, `recording` or `warning` for the transport).
//!
//! Setup, once at start: `icons::install(ctx)` (registers the image loaders) and, once per frame,
//! `icons::set_pixels_per_point(ctx.pixels_per_point())`.
//!
//! The tray icons for recording and paused are plain files in `assets/icons/tray/`; they are not
//! used here.

// The studio screens that use the icons come in later phases.
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use eframe::egui::{Color32, Context, Image, Vec2};

/// Which drawing of an icon.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Master {
    /// The 16 grid master (stroke 1.5 on the half-pixel lattice).
    Small,
    /// The 24 grid master (stroke 2).
    Large,
    /// The 24 grid master with solid bodies: the chosen tool.
    Active,
}

impl Master {
    pub const ALL: [Master; 3] = [Master::Small, Master::Large, Master::Active];

    fn word(self) -> &'static str {
        match self {
            Master::Small => "16",
            Master::Large => "24",
            Master::Active => "active",
        }
    }
}

/// Icons covering this many physical pixels or fewer use the 16 grid master.
pub const SMALL_MASTER_UP_TO: f32 = 18.0;

macro_rules! icons {
    ($($v:ident => $f:literal,)*) => {
        /// One icon of the set. The names are the file names in `assets/icons/glyphs/`.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum Icon {
            $($v,)*
        }

        impl Icon {
            pub const ALL: &'static [Icon] = &[$(Icon::$v,)*];

            /// The file name (without `.svg`) in `assets/icons/glyphs/<master>/`.
            pub fn name(self) -> &'static str {
                match self {
                    $(Icon::$v => $f,)*
                }
            }

            /// The icon with this file name.
            pub fn from_name(name: &str) -> Option<Icon> {
                match name {
                    $($f => Some(Icon::$v),)*
                    _ => None,
                }
            }

            /// The SVG as written by `tools/icons/make_icons.py` (with `currentColor`).
            pub fn source(self, master: Master) -> &'static str {
                match (self, master) {
                    $(
                        (Icon::$v, Master::Small) => {
                            include_str!(concat!("../../../assets/icons/glyphs/16/", $f, ".svg"))
                        }
                        (Icon::$v, Master::Large) => {
                            include_str!(concat!("../../../assets/icons/glyphs/24/", $f, ".svg"))
                        }
                        (Icon::$v, Master::Active) => include_str!(concat!(
                            "../../../assets/icons/glyphs/24-active/",
                            $f,
                            ".svg"
                        )),
                    )*
                }
            }
        }
    };
}

icons! {
    Apply => "apply",
    Body => "body",
    Breath => "breath",
    Compare => "compare",
    Compressor => "compressor",
    CountIn => "count-in",
    DeEsser => "de-esser",
    Delete => "delete",
    Export => "export",
    EyeOff => "eye-off",
    Eye => "eye",
    Fit => "fit",
    FlipHorizontal => "flip-horizontal",
    FlipVertical => "flip-vertical",
    FolderOpen => "folder-open",
    Folder => "folder",
    Follow => "follow",
    Gate => "gate",
    GoEnd => "go-end",
    GoStart => "go-start",
    Headphones => "headphones",
    Heal => "heal",
    HighPass => "high-pass",
    Knife => "knife",
    Limiter => "limiter",
    Loudness => "loudness",
    Magnet => "magnet",
    Magnifier => "magnifier",
    MarkerAdd => "marker-add",
    Marker => "marker",
    Mic => "mic",
    Mixer => "mixer",
    Mute => "mute",
    Noise => "noise",
    Pause => "pause",
    Play => "play",
    Plus => "plus",
    PopOut => "pop-out",
    Pop => "pop",
    Power => "power",
    Record => "record",
    Redo => "redo",
    Restore => "restore",
    Retake => "retake",
    Ripple => "ripple",
    RoomTone => "room-tone",
    Save => "save",
    Scissors => "scissors",
    Shine => "shine",
    Star => "star",
    Stop => "stop",
    Teleprompter => "teleprompter",
    Tighten => "tighten",
    TransmitterOff => "transmitter-off",
    Transmitter => "transmitter",
    Undo => "undo",
    VoiceEq => "voice-eq",
    ZoomIn => "zoom-in",
    ZoomOut => "zoom-out",
}

/// Physical pixels per point of the window, as f32 bits (1.0 until the first frame sets it).
static PIXELS_PER_POINT: AtomicU32 = AtomicU32::new(0x3f80_0000);
/// True in the high-contrast look: the quieter parts are drawn at full strength.
static HIGH_CONTRAST: AtomicBool = AtomicBool::new(false);

/// Registers the image loaders the icons need (SVG, from bytes). Call once at start.
pub fn install(ctx: &Context) {
    egui_extras::install_image_loaders(ctx);
}

/// Tells the icons how many physical pixels a point covers (call once per frame), so they pick the
/// master that suits the real size on screen.
pub fn set_pixels_per_point(ppp: f32) {
    if ppp.is_finite() && ppp > 0.0 {
        PIXELS_PER_POINT.store(ppp.to_bits(), Ordering::Relaxed);
    }
}

/// Switches the high-contrast drawing (the quiet 50 % and 32 % parts at full strength).
pub fn set_high_contrast(on: bool) {
    HIGH_CONTRAST.store(on, Ordering::Relaxed);
}

pub(crate) fn pixels_per_point() -> f32 {
    f32::from_bits(PIXELS_PER_POINT.load(Ordering::Relaxed))
}

/// The master for an icon `size` points square at `ppp` physical pixels per point.
pub fn master_for(size: f32, ppp: f32, active: bool) -> Master {
    if active {
        Master::Active
    } else if size * ppp <= SMALL_MASTER_UP_TO {
        Master::Small
    } else {
        Master::Large
    }
}

/// The SVG text the program hands to the rasteriser: `currentColor` becomes white (so
/// `Image::tint` can colour it), and in the high-contrast look the quieter parts (50 % and 32 %)
/// are drawn at full strength.
pub fn prepared(source: &str, high_contrast: bool) -> String {
    let mut svg = source.replace("currentColor", "#ffffff");
    if high_contrast {
        for quiet in ["0.5", "0.32"] {
            for attr in ["stroke-opacity", "fill-opacity"] {
                svg = svg.replace(&format!("{attr}=\"{quiet}\""), &format!("{attr}=\"1\""));
            }
        }
    }
    svg
}

impl Icon {
    fn bytes(self, master: Master, high_contrast: bool) -> &'static [u8] {
        type Table = HashMap<(Icon, Master), Vec<u8>>;
        static NORMAL: OnceLock<Table> = OnceLock::new();
        static CONTRAST: OnceLock<Table> = OnceLock::new();
        let make = |hc: bool| -> Table {
            let mut t = HashMap::new();
            for &i in Icon::ALL {
                for m in Master::ALL {
                    t.insert((i, m), prepared(i.source(m), hc).into_bytes());
                }
            }
            t
        };
        let table = if high_contrast {
            CONTRAST.get_or_init(|| make(true))
        } else {
            NORMAL.get_or_init(|| make(false))
        };
        table.get(&(self, master)).map_or(&[], Vec::as_slice)
    }

    fn picture(self, size: f32, tint: Color32, active: bool) -> Image<'static> {
        let master = master_for(size, pixels_per_point(), active);
        let hc = HIGH_CONTRAST.load(Ordering::Relaxed);
        let uri = format!(
            "bytes://nv-icon/{}-{}{}.svg",
            self.name(),
            master.word(),
            if hc { "-hc" } else { "" }
        );
        Image::from_bytes(uri, self.bytes(master, hc))
            .fit_to_exact_size(Vec2::splat(size))
            .tint(tint)
    }

    /// An image of this icon, `size` points square, in `tint`.
    pub fn image(self, size: f32, tint: Color32) -> Image<'static> {
        self.picture(size, tint, false)
    }

    /// The active form (solid bodies): the chosen tool, the running state, the switched-on stage.
    pub fn image_active(self, size: f32, tint: Color32) -> Image<'static> {
        self.picture(size, tint, true)
    }

    /// The normal or the active form, as `active` says.
    pub fn image_as(self, size: f32, tint: Color32, active: bool) -> Image<'static> {
        self.picture(size, tint, active)
    }

    /// True when the active form differs from the outline form (the icon has solid bodies or
    /// knocked-out details). A line-only icon has an active form that is the same drawing, so a
    /// caller shows "on" for it with the accent colour only.
    pub fn has_solid_form(self) -> bool {
        self.source(Master::Active) != self.source(Master::Large)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Draws `svg` at `px` x `px` and returns the alpha of every pixel.
    fn draw(svg: &[u8], px: u32) -> Vec<u8> {
        let tree = resvg::usvg::Tree::from_data(svg, &resvg::usvg::Options::default())
            .expect("the icon parses");
        let mut map = resvg::tiny_skia::Pixmap::new(px, px).expect("pixmap");
        let s = tree.size();
        let t =
            resvg::tiny_skia::Transform::from_scale(px as f32 / s.width(), px as f32 / s.height());
        resvg::render(&tree, t, &mut map.as_mut());
        map.pixels().iter().map(|p| p.alpha()).collect()
    }

    fn ink(icon: Icon, master: Master, px: u32) -> u32 {
        draw(icon.bytes(master, false), px)
            .iter()
            .map(|&a| u32::from(a))
            .sum()
    }

    #[test]
    fn every_id_resolves_and_is_an_svg_without_currentcolor_left() {
        for &icon in Icon::ALL {
            assert_eq!(Icon::from_name(icon.name()), Some(icon));
            for m in Master::ALL {
                for hc in [false, true] {
                    let text = std::str::from_utf8(icon.bytes(m, hc)).expect("utf-8");
                    assert!(text.contains("<svg"), "{} {m:?} is not an svg", icon.name());
                    assert!(!text.contains("currentColor"), "{} {m:?}", icon.name());
                }
            }
        }
        assert_eq!(Icon::from_name("no-such-icon"), None);
    }

    #[test]
    fn every_icon_rasterises_at_16_20_24_and_32_px_in_every_master() {
        for &icon in Icon::ALL {
            for m in Master::ALL {
                for hc in [false, true] {
                    for px in [16, 20, 24, 32] {
                        let alpha = draw(icon.bytes(m, hc), px);
                        let inked = alpha.iter().filter(|&&a| a > 96).count();
                        let n = (px * px) as usize;
                        // Something clearly visible, and not a filled square either.
                        assert!(
                            inked >= n / 40,
                            "{} {m:?} hc={hc} at {px} px draws almost nothing ({inked})",
                            icon.name()
                        );
                        assert!(
                            inked <= n * 3 / 4,
                            "{} {m:?} hc={hc} at {px} px is a blob ({inked})",
                            icon.name()
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn the_master_is_chosen_by_physical_pixels() {
        assert_eq!(master_for(14.0, 1.0, false), Master::Small);
        assert_eq!(master_for(14.0, 1.5, false), Master::Large);
        assert_eq!(master_for(24.0, 1.0, false), Master::Large);
        assert_eq!(master_for(12.0, 1.5, false), Master::Small);
        assert_eq!(master_for(12.0, 1.5, true), Master::Active);
        assert!(
            prepared(Icon::Record.source(Master::Small), false).contains("stroke-width=\"1.5\"")
        );
        assert!(prepared(Icon::Record.source(Master::Large), false).contains("stroke-width=\"2\""));
    }

    #[test]
    fn the_masters_are_the_files_the_generator_writes() {
        for &icon in Icon::ALL {
            assert!(icon.source(Master::Small).contains("viewBox=\"0 0 16 16\""));
            assert!(icon.source(Master::Large).contains("viewBox=\"0 0 24 24\""));
            assert!(
                icon.source(Master::Active)
                    .contains("viewBox=\"0 0 24 24\"")
            );
        }
        // Every file in the folders has a variant (none left behind unused).
        for sub in ["24", "16", "24-active"] {
            let dir = format!(
                "{}/../../assets/icons/glyphs/{sub}",
                env!("CARGO_MANIFEST_DIR")
            );
            let mut files: Vec<String> = std::fs::read_dir(dir)
                .expect("glyph folder")
                .filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().to_str().map(str::to_string))
                .filter_map(|n| n.strip_suffix(".svg").map(str::to_string))
                .collect();
            files.sort();
            let mut names: Vec<String> = Icon::ALL.iter().map(|i| i.name().to_string()).collect();
            names.sort();
            assert_eq!(files, names, "{sub}");
        }
    }

    #[test]
    fn high_contrast_draws_the_quiet_parts_at_full_strength() {
        let src = Icon::Mixer.source(Master::Large);
        assert!(src.contains("stroke-opacity=\"0.5\""));
        let hc = prepared(src, true);
        assert!(!hc.contains("-opacity=\"0.5\"") && !hc.contains("-opacity=\"0.32\""));
        let ghost = prepared(Icon::Body.source(Master::Large), true);
        assert!(!ghost.contains("fill-opacity=\"0.32\""));
        assert!(prepared(src, false).contains("stroke-opacity=\"0.5\""));
    }

    /// The icons the studio shows in a chosen / running / switched-on state (research 05, 3.7).
    const TOOL_ICONS: &[Icon] = &[
        Icon::Record,
        Icon::Pause,
        Icon::Play,
        Icon::Stop,
        Icon::GoStart,
        Icon::GoEnd,
        Icon::Magnet,
        Icon::Ripple,
        Icon::Heal,
        Icon::Teleprompter,
        Icon::FlipHorizontal,
        Icon::FlipVertical,
        Icon::Follow,
        Icon::CountIn,
        Icon::Headphones,
        Icon::Mute,
        Icon::Compare,
        Icon::Star,
        Icon::Shine,
        Icon::Marker,
    ];

    #[test]
    fn the_active_form_exists_for_every_tool_icon_and_has_more_ink() {
        for &icon in TOOL_ICONS {
            assert!(!icon.source(Master::Active).is_empty(), "{icon:?}");
            assert!(icon.has_solid_form(), "{icon:?} has no solid form");
            let (outline, active) = (ink(icon, Master::Large, 48), ink(icon, Master::Active, 48));
            assert!(active > outline, "{icon:?}: {active} <= {outline}");
        }
    }

    #[test]
    fn every_icon_of_the_spec_exists() {
        for name in [
            "record",
            "pause",
            "play",
            "stop",
            "go-start",
            "go-end",
            "marker",
            "marker-add",
            "retake",
            "scissors",
            "knife",
            "magnet",
            "zoom-in",
            "zoom-out",
            "fit",
            "magnifier",
            "ripple",
            "undo",
            "redo",
            "restore",
            "eye",
            "eye-off",
            "heal",
            "tighten",
            "breath",
            "pop",
            "room-tone",
            "loudness",
            "teleprompter",
            "pop-out",
            "flip-horizontal",
            "flip-vertical",
            "follow",
            "count-in",
            "mic",
            "transmitter",
            "transmitter-off",
            "headphones",
            "mute",
            "compare",
            "power",
            "mixer",
            "high-pass",
            "gate",
            "compressor",
            "de-esser",
            "voice-eq",
            "body",
            "shine",
            "noise",
            "limiter",
            "star",
            "apply",
            "delete",
            "folder",
            "folder-open",
            "save",
            "plus",
            "export",
        ] {
            assert!(Icon::from_name(name).is_some(), "{name}");
        }
    }

    #[test]
    fn the_tray_icons_exist_and_draw() {
        for name in ["recording", "paused"] {
            let path = format!(
                "{}/../../assets/icons/tray/{name}.svg",
                env!("CARGO_MANIFEST_DIR")
            );
            let svg = std::fs::read(path).expect("tray icon");
            assert!(
                draw(&svg, 22).iter().any(|&a| a > 200),
                "{name} draws nothing"
            );
        }
    }

    #[test]
    fn the_generator_check_passes() {
        let root = format!("{}/../..", env!("CARGO_MANIFEST_DIR"));
        // No python3 on this machine: the check is a script, not a requirement of the build.
        if let Ok(out) = std::process::Command::new("python3")
            .args(["-I", "tools/icons/make_icons.py", "--check"])
            .current_dir(root)
            .output()
        {
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}
