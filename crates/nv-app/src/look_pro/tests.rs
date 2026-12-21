//! Tests of the pro look: how numbers are written and read, digit cells, the 4 Hz readout and the
//! number field (headless, with egui_kittest).

use super::*;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use nv_look::Pack;

fn pal() -> Palette {
    Palette::of(&Pack::Seidr.tokens())
}

#[test]
fn numbers_are_written_with_fixed_decimals_per_unit() {
    assert_eq!(format_value(-12.04, Unit::Db), "\u{2212}12.0 dB");
    assert_eq!(format_value(-12.06, Unit::Db), "\u{2212}12.1 dB");
    assert_eq!(format_value(-14.0, Unit::Lufs), "\u{2212}14.0 LUFS");
    assert_eq!(format_value(-1.0, Unit::Dbtp), "\u{2212}1.0 dBTP");
    assert_eq!(format_value(80.0, Unit::Hz), "80 Hz");
    assert_eq!(format_value(440.4, Unit::Hz), "440 Hz");
    assert_eq!(format_value(3500.0, Unit::Hz), "3.50 kHz");
    assert_eq!(format_value(999.7, Unit::Hz), "1.00 kHz", "never 1000 Hz");
    assert_eq!(format_value(65.0, Unit::Percent), "65%");
    assert_eq!(format_value(12.4, Unit::Ms), "12 ms");
    assert_eq!(format_value(3.0, Unit::Ratio), "3.0:1");
    assert_eq!(format_value(f64::NAN, Unit::Db), "\u{2013}");
}

#[test]
fn minus_zero_is_never_shown() {
    assert_eq!(format_value(-0.04, Unit::Db), "0.0 dB");
    assert_eq!(format_value(-0.0, Unit::Percent), "0%");
    assert_eq!(format_value(-0.4, Unit::Ms), "0 ms");
    assert_eq!(format_value(-0.06, Unit::Db), "\u{2212}0.1 dB");
}

#[test]
fn typed_text_is_read_back() {
    assert_eq!(parse_value("-6", Unit::Db), Some(-6.0));
    assert_eq!(parse_value("\u{2212}6,5 dB", Unit::Db), Some(-6.5));
    assert_eq!(parse_value("  12.5 ", Unit::Db), Some(12.5));
    assert_eq!(parse_value("3.5k", Unit::Hz), Some(3500.0));
    assert_eq!(parse_value("3.5 kHz", Unit::Hz), Some(3500.0));
    assert_eq!(parse_value("800 hz", Unit::Hz), Some(800.0));
    assert_eq!(parse_value("-14 LUFS", Unit::Lufs), Some(-14.0));
    assert_eq!(parse_value("-1 dBTP", Unit::Dbtp), Some(-1.0));
    assert_eq!(parse_value("65%", Unit::Percent), Some(65.0));
    assert_eq!(parse_value("3:1", Unit::Ratio), Some(3.0));
    for bad in ["", "abc", "1.2.3", "--4", "4-", "1e3", "inf", "NaN", "5 ms"] {
        assert_eq!(parse_value(bad, Unit::Db), None, "{bad:?}");
    }
    // What the editor shows is read back unchanged.
    for (v, u) in [(-12.5, Unit::Db), (3500.0, Unit::Hz), (65.0, Unit::Percent)] {
        assert_eq!(parse_value(&edit_text(v, u), u), Some(v));
    }
}

#[test]
fn spacing_is_on_the_four_pixel_grid_and_the_scale_is_in_order() {
    for v in [
        space::XS,
        space::SM,
        space::MD,
        space::LG,
        space::XL,
        space::CONTROL,
        space::CONTROL_COMPACT,
    ] {
        assert!(on_grid(v), "{v}");
    }
    assert!(!on_grid(6.0));
    let scale = [
        size::CAPTION,
        size::SMALL,
        size::LABEL,
        size::TITLE,
        size::HEADING,
        size::TIME,
        size::PROMPTER_MIN,
        size::PROMPTER_MAX,
    ];
    assert!(scale.windows(2).all(|w| w[0] < w[1]), "{scale:?}");
}

/// A context that has run one pass, so fonts exist.
fn ctx_with_inter() -> Context {
    let ctx = Context::default();
    install_fonts(&ctx);
    install_fonts(&ctx);
    for _ in 0..2 {
        let mut out = ctx.run_ui(egui::RawInput::default(), |_| {});
        out.textures_delta.clear();
    }
    ctx
}

#[test]
fn inter_is_registered_in_three_weights() {
    let ctx = ctx_with_inter();
    for w in Weight::ALL {
        let f = font(&ctx, w, 13.0);
        assert_eq!(f.family, FontFamily::Name(w.name().into()), "{w:?}");
        assert!(ctx.fonts_mut(|f2| f2.glyph_width(&f, '8')) > 0.0);
        // The Norwegian letters are in Inter.
        for c in ['\u{e6}', '\u{f8}', '\u{e5}', MINUS] {
            assert!(ctx.fonts_mut(|f2| f2.has_glyph(&f, c)), "{w:?} {c}");
        }
    }
}

#[test]
fn inter_is_the_default_proportional_font() {
    let ctx = ctx_with_inter();
    let families = ctx.fonts(|f| f.definitions().families.clone());
    let proportional = &families[&FontFamily::Proportional];
    assert_eq!(
        proportional.first().map(String::as_str),
        Some(Weight::Regular.name()),
        "Inter comes first: {proportional:?}"
    );
    // Egui's own fonts stay behind it, for glyphs Inter lacks.
    assert!(proportional.len() > 1);
    // So plain text is set in Inter: an 8 is as wide as in Inter Regular.
    let plain = FontId::proportional(13.0);
    let inter = font(&ctx, Weight::Regular, 13.0);
    let w = |f: &FontId| ctx.fonts_mut(|x| x.glyph_width(f, '8'));
    assert!((w(&plain) - w(&inter)).abs() < 1e-3);
}

#[test]
fn times_are_written_with_tenths_or_milliseconds() {
    assert_eq!(format_time(0.0, 1), "00:00:00.0");
    assert_eq!(format_time(2467.0, 1), "00:41:07.0");
    assert_eq!(format_time(751.2, 3), "00:12:31.200");
    assert_eq!(format_time(0.3, 1), "00:00:00.3");
    // Rounded down: 59.99 s is not yet a minute.
    assert_eq!(format_time(59.99, 1), "00:00:59.9");
    assert_eq!(format_time(3600.0 * 3.0 + 5.0, 0), "03:00:05");
    assert_eq!(format_time(-4.0, 1), "00:00:00.0");
    assert_eq!(format_time(f64::NAN, 1), "00:00:00.0");
}

#[test]
fn the_three_time_formats_keep_their_digits() {
    // clock: the transport and the playhead.
    assert_eq!(clock(734.56), "00:12:14.5");
    assert_eq!(clock(0.0), "00:00:00.0");
    // duration: lengths.
    assert_eq!(duration(52.9), "0:52");
    assert_eq!(duration(2450.0), "40:50");
    assert_eq!(duration(3723.0), "1:02:03");
    assert_eq!(duration(-1.0), "0:00");
    assert_eq!(duration(f64::INFINITY), "0:00");
    // precise: selections, chapters, the pointer.
    assert_eq!(precise(1.5), "0:01.500");
    assert_eq!(precise(751.2), "12:31.200");
    assert_eq!(precise(3723.004), "1:02:03.004");
    assert_eq!(precise(59.9999), "0:59.999");
    // The same number of characters for the same order of magnitude: no jumping.
    assert_eq!(clock(1.0).len(), clock(35_999.9).len());
    assert_eq!(precise(60.0).len(), precise(599.999).len());
}

#[test]
fn digits_sit_in_cells_of_equal_width() {
    let ctx = ctx_with_inter();
    let f = font(&ctx, Weight::Medium, size::TIME);
    let a = tabular_width(&ctx, &f, "\u{2212}88.8");
    let b = tabular_width(&ctx, &f, "-0.0");
    let c = tabular_width(&ctx, &f, "\u{2212}11.1");
    let d = tabular_width(&ctx, &f, "\u{2212}00.0");
    assert!((a - c).abs() < 1e-3 && (a - d).abs() < 1e-3, "{a} {c} {d}");
    // `-0.0` has one digit fewer than `-88.8`: three cells and a dot against four and a dot.
    let cell = digit_cell(&ctx, &f);
    let dot = ctx.fonts_mut(|f2| f2.glyph_width(&f, '.'));
    assert!((b - (3.0 * cell + dot)).abs() < 1e-3);
    assert!((a - (4.0 * cell + dot)).abs() < 1e-3);
    // Proportional digits would differ: a 1 is narrower than an 8 in Inter's default digits.
    let one = ctx.fonts_mut(|f2| f2.glyph_width(&f, '1'));
    let eight = ctx.fonts_mut(|f2| f2.glyph_width(&f, '8'));
    assert!(one <= eight);
}

#[test]
fn a_readout_changes_at_most_four_times_a_second() {
    let mut r = Readout::new();
    assert_eq!(r.feed(10.0, "a").text, "a", "the first value at once");
    // Nothing changed: shown, no wake-up (zero idle cost).
    assert_eq!(
        r.feed(10.01, "a"),
        Feed {
            text: "a",
            wake_in: None
        }
    );
    // A new value inside the interval waits, and says when to come back.
    let f = r.feed(10.10, "b");
    assert_eq!(f.text, "a");
    let wait = f.wake_in.expect("a wake-up is needed");
    assert!((wait - 0.15).abs() < 1e-9, "{wait}");
    // Still waiting; the newest value wins when its time comes.
    assert_eq!(r.feed(10.20, "c").text, "a");
    let f = r.feed(10.26, "c");
    assert_eq!((f.text, f.wake_in), ("c", None));
    // Going back to what is shown means nothing is waiting.
    assert_eq!(r.feed(10.30, "c").wake_in, None);
    // Many values in one second: at most four changes show.
    let mut shown = vec![];
    for i in 0..200 {
        let t = 20.0 + f64::from(i) * 0.005;
        let text = format!("v{i}");
        let s = r.feed(t, &text).text.to_owned();
        if shown.last() != Some(&s) {
            shown.push(s);
        }
    }
    assert!(shown.len() <= 5, "{shown:?}");
}

#[test]
fn a_readout_that_does_not_change_asks_for_no_repaint() {
    let mut r = Readout::new();
    let p = pal();
    let mut h = Harness::builder()
        .with_size(vec2(200.0, 60.0))
        .build_ui(move |ui| {
            install_fonts(ui.ctx());
            r.show(ui, &p, -12.0, Unit::Db, size::TIME, 160.0);
        });
    // Settles: a still value never keeps the harness running.
    h.run();
    h.run();
    assert!(h.run_ok().is_some());
}

struct Field {
    value: f64,
    spec: NumSpec,
    last: Option<NumResponse>,
}

fn field(value: f64, spec: NumSpec) -> Harness<'static, Field> {
    Harness::builder()
        .with_size(vec2(240.0, 80.0))
        .build_ui_state(
            |ui, s: &mut Field| {
                install_fonts(ui.ctx());
                let p = Palette::of(&Pack::Seidr.tokens());
                let r = num_field(ui, &p, "gain", "Gain", &mut s.value, &s.spec, 120.0);
                s.last = Some(r);
            },
            Field {
                value,
                spec,
                last: None,
            },
        )
}

fn db_spec() -> NumSpec {
    NumSpec::new(Unit::Db, -60.0, 0.0)
}

/// Opens the editor with a click, clears it and types `text` (no Enter).
fn type_into(h: &mut Harness<'_, Field>, text: &str) {
    h.get_by_label("Gain").click();
    h.run();
    let edit = h.get_by_role(egui::accesskit::Role::TextInput);
    edit.type_text(text);
    h.run();
}

#[test]
fn clicking_a_number_opens_an_editor_with_the_old_value_selected() {
    let mut h = field(-12.0, db_spec());
    h.run();
    h.get_by_label("Gain").click();
    h.run();
    let edit = h.get_by_role(egui::accesskit::Role::TextInput);
    assert_eq!(edit.value().as_deref(), Some("\u{2212}12.0"));
    // Typing replaces the selected text.
    edit.type_text("-6");
    h.run();
    assert_eq!(
        h.get_by_role(egui::accesskit::Role::TextInput)
            .value()
            .as_deref(),
        Some("-6")
    );
    assert_eq!(h.state().value, -12.0, "nothing changes before Enter");
}

#[test]
fn enter_accepts_the_typed_value() {
    let mut h = field(-12.0, db_spec());
    h.run();
    type_into(&mut h, "-6.5");
    h.key_press(Key::Enter);
    h.run();
    assert_eq!(h.state().value, -6.5);
    assert!(
        h.query_by_role(egui::accesskit::Role::TextInput).is_none(),
        "the editor closes"
    );
    // The field shows the new value with its decimals and unit.
    assert!(h.query_by_label("Gain").is_some());
}

#[test]
fn escape_leaves_the_old_value() {
    let mut h = field(-12.0, db_spec());
    h.run();
    type_into(&mut h, "-3");
    h.key_press(Key::Escape);
    h.run();
    assert_eq!(h.state().value, -12.0);
    assert!(h.query_by_role(egui::accesskit::Role::TextInput).is_none());
}

#[test]
fn a_value_outside_the_range_is_limited_and_says_so() {
    let mut h = field(-12.0, db_spec());
    h.run();
    type_into(&mut h, "-90");
    h.key_press(Key::Enter);
    h.run();
    assert_eq!(h.state().value, -60.0, "limited to the lowest value");
    type_into(&mut h, "+7.5");
    h.key_press(Key::Enter);
    h.run();
    assert_eq!(h.state().value, 0.0, "limited to the highest value");
    assert_eq!(db_spec().range_text(), "\u{2212}60.0 dB to 0.0 dB");
}

#[test]
fn text_that_is_not_a_number_keeps_the_editor_open() {
    let mut h = field(-12.0, db_spec());
    h.run();
    type_into(&mut h, "loud");
    h.key_press(Key::Enter);
    h.run();
    assert_eq!(h.state().value, -12.0);
    assert!(
        h.query_by_role(egui::accesskit::Role::TextInput).is_some(),
        "still open so it can be fixed"
    );
    h.key_press(Key::Escape);
    h.run();
    assert!(h.query_by_role(egui::accesskit::Role::TextInput).is_none());
}

#[test]
fn typed_hertz_accept_k() {
    let spec = NumSpec::new(Unit::Hz, 20.0, 20_000.0);
    let mut h = field(1000.0, spec);
    h.run();
    type_into(&mut h, "3.5k");
    h.key_press(Key::Enter);
    h.run();
    assert_eq!(h.state().value, 3500.0);
}

#[test]
fn dragging_changes_the_value_in_steps_of_the_unit() {
    let mut h = field(-30.0, db_spec());
    h.run();
    let r = h.get_by_label("Gain").rect();
    let from = r.center();
    h.event(egui::Event::PointerMoved(from));
    h.event(egui::Event::PointerButton {
        pos: from,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    });
    h.run();
    for dx in [10.0, 20.0, 30.0] {
        h.event(egui::Event::PointerMoved(from + vec2(dx, 0.0)));
        h.run();
    }
    h.event(egui::Event::PointerButton {
        pos: from + vec2(30.0, 0.0),
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    });
    h.run();
    let v = h.state().value;
    assert!(v > -30.0, "dragging right raises the value: {v}");
    assert!(v <= 0.0);
    // Every value on the way sits on the one-decimal grid.
    assert!(
        ((v * 10.0).round() - v * 10.0).abs() < 1e-6,
        "one decimal: {v}"
    );
    assert!(
        h.query_by_role(egui::accesskit::Role::TextInput).is_none(),
        "a drag is not a click"
    );
}

#[test]
fn arrow_keys_step_a_focused_field_and_clamp() {
    let mut h = field(-0.5, db_spec());
    h.run();
    h.get_by_label("Gain").focus();
    h.run();
    h.key_press(Key::ArrowUp);
    h.run();
    assert_eq!(h.state().value, -0.4);
    for _ in 0..3 {
        h.key_press(Key::ArrowUp);
        h.run();
    }
    assert_eq!(h.state().value, -0.1);
    h.key_press_modifiers(egui::Modifiers::SHIFT, Key::ArrowUp);
    h.run();
    assert_eq!(h.state().value, 0.0, "held at the top");
}

#[test]
fn snapping_and_limits() {
    let s = db_spec();
    assert_eq!(s.snap(-12.04), -12.0);
    assert_eq!(s.snap(-12.06), -12.1);
    assert_eq!(s.snap(-99.0), -60.0);
    assert_eq!(s.snap(5.0), 0.0);
    assert_eq!(s.clamp(-12.34), -12.34, "typed values keep their decimals");
    let hz = NumSpec::new(Unit::Hz, 20.0, 20_000.0);
    assert_eq!(hz.snap(80.4), 80.0);
    assert_eq!(hz.range_text(), "20 Hz to 20.00 kHz");
}
