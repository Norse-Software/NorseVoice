//! Which cards the device view shows, built only from what the sentinel allows (D4).
//!
//! Pure functions over `nv_ipc` data, so the rule "a Wireless Micro never shows a compressor" is a
//! unit test, not a hope. A parameter whose capability is not in `allowed` is never placed on a
//! card, whatever the parameter list says.
//!
//! The geometry of the card grid lives here too, as pure numbers, so "cards side by side have the
//! same size" is decided before anything is drawn and can be tested without a window:
//!
//! * Columns come from the width: as many as fit at [`grid::MIN_CARD_WIDTH`] (at most
//!   [`grid::MAX_COLUMNS`], never more than there are cards), stretched to fill the row, but never
//!   wider than [`grid::MAX_CARD_WIDTH`]: in a wide window the grid stays a tidy block (centred by
//!   the view) instead of half-metre sliders.
//! * Every row of a card has a fixed height ([`grid::row_height`]). A card's natural height is its
//!   header plus its rows.
//! * Every card has one width. The cards of one grid row get one height: the tallest natural
//!   height in that row ([`grid::row_heights`]), so a row of short cards is not padded out to the
//!   tallest card of the view. When the rows do not all fit the grid's available vertical space,
//!   each row is capped at the per-row budget [`grid::budget_for`] (never below
//!   [`grid::min_budget`], a header, three slider rows and a "More" line); only then does a taller
//!   card (such as the five-slider compressor) show the rows that fit and a "More" line. "More"
//!   opens the card in place, and its grid row grows with it so the row stays aligned.

use nv_core::{Capability, ParamKind, Value};
use nv_ipc::{DeviceSummary, ParamState};
use std::collections::{HashMap, HashSet};

/// Where a card goes in the device view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    /// Gain and mute.
    Input,
    /// Headphones.
    Monitor,
    /// Basic mode: depth, sparkle, punch.
    Tone,
    /// Advanced mode: the processing chain, in signal order.
    Chain,
    /// A wireless receiver and its transmitters.
    Receiver,
}

/// Off, basic or advanced processing (the PodMic USB's `processing.mode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToneMode {
    /// No processing: neither the tone controls nor the chain.
    Off,
    /// Depth, sparkle and punch.
    Basic,
    /// The full chain.
    Advanced,
}

/// One card.
#[derive(Clone, Debug, PartialEq)]
pub struct Card {
    /// The capability it belongs to (the first, for merged cards).
    pub capability: Capability,
    /// Title.
    pub title: &'static str,
    /// Section.
    pub section: Section,
    /// Index of the on/off parameter shown as the card's switch.
    pub switch: Option<usize>,
    /// Indices of the parameters shown as rows.
    pub rows: Vec<usize>,
}

/// The device view.
#[derive(Clone, Debug, PartialEq)]
pub struct Layout {
    /// The Off/Basic/Advanced mode parameter and its value, when the device has one and it is allowed.
    pub mode: Option<(usize, ToneMode)>,
    /// Cards in display order.
    pub cards: Vec<Card>,
}

const CHAIN: [Capability; 5] = [
    Capability::HighPass,
    Capability::NoiseGate,
    Capability::Compressor,
    Capability::Exciter,
    Capability::BassEnhancer,
];

/// The section a capability belongs to and its card title. Capabilities sharing a title share a
/// card.
fn place(cap: Capability) -> (Section, &'static str) {
    match cap {
        Capability::InputGain | Capability::Mute => (Section::Input, "Input"),
        Capability::DirectMonitor | Capability::MonitorMix | Capability::HeadphoneLevel => {
            (Section::Monitor, "Monitor")
        }
        Capability::BasicTone => (Section::Tone, "Tone"),
        Capability::HighPass
        | Capability::NoiseGate
        | Capability::Compressor
        | Capability::Exciter
        | Capability::BassEnhancer => (Section::Chain, cap.label()),
        Capability::OutputGain | Capability::NoiseReduction | Capability::ChannelRouting => {
            (Section::Receiver, cap.label())
        }
    }
}

fn is_mode_param(p: &ParamState) -> bool {
    p.capability == Capability::BasicTone && p.kind == ParamKind::Choice
}

/// Builds the device view from the allowed capabilities and the parameters.
pub fn layout(allowed: &[Capability], params: &[ParamState]) -> Layout {
    let mode = params
        .iter()
        .position(|p| allowed.contains(&p.capability) && is_mode_param(p))
        .map(|i| {
            let p = &params[i];
            // By the choice's name, not its index.
            let name = match p.value {
                Some(Value::Choice(c)) => p.choices.get(usize::from(c)).map(String::as_str),
                _ => None,
            };
            let m = match name {
                Some("Off") => ToneMode::Off,
                Some("Basic") => ToneMode::Basic,
                // Advanced (or unknown): show every stage, so nothing is hidden by a guess.
                _ => ToneMode::Advanced,
            };
            (i, m)
        });
    let shown = mode.map_or(ToneMode::Advanced, |m| m.1);

    let mut cards: Vec<Card> = Vec::new();
    for cap in Capability::ALL {
        if !allowed.contains(&cap) {
            continue;
        }
        let (section, title) = place(cap);
        match section {
            Section::Tone if shown != ToneMode::Basic => continue,
            Section::Chain if shown != ToneMode::Advanced => continue,
            _ => {}
        }
        let mine: Vec<usize> = params
            .iter()
            .enumerate()
            .filter(|(_, p)| p.capability == cap && !is_mode_param(p))
            .map(|(i, _)| i)
            .collect();
        if mine.is_empty() {
            continue;
        }
        // A chain stage's own on/off toggle becomes the switch in the card's title.
        let switch = if CHAIN.contains(&cap) {
            mine.iter()
                .copied()
                .find(|&i| params[i].kind == ParamKind::Toggle)
        } else {
            None
        };
        let rows: Vec<usize> = mine.into_iter().filter(|i| Some(*i) != switch).collect();
        if let Some(card) = cards
            .iter_mut()
            .find(|c| c.title == title && c.section == section)
        {
            card.rows.extend(rows);
        } else {
            cards.push(Card {
                capability: cap,
                title,
                section,
                switch,
                rows,
            });
        }
    }
    Layout { mode, cards }
}

/// What a row on a card looks like, for its height.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RowKind {
    /// Label and value on one line, slider under it.
    Slider,
    /// Label left, switch right.
    Toggle,
    /// Segmented control, with a label line above it when `labelled`.
    Choice {
        /// A label line above the control.
        labelled: bool,
    },
    /// One quiet line of text (the level caption).
    Caption,
    /// A paragraph of the given height.
    Text(f32),
}

/// The grid of cards: sizes and the rule for equal heights (see the module docs).
pub mod grid {
    use super::RowKind;

    /// Inner padding of a card.
    pub const PAD: f32 = 16.0;
    /// Space between cards, both ways.
    pub const GAP: f32 = 12.0;
    /// A card is never narrower than this (unless the window is).
    pub const MIN_CARD_WIDTH: f32 = 260.0;
    /// A card is never wider than this: wider sliders and switches only look unfinished.
    pub const MAX_CARD_WIDTH: f32 = 440.0;
    /// At most this many cards side by side.
    pub const MAX_COLUMNS: usize = 4;
    /// The header line: title and switch.
    pub const HEADER: f32 = 24.0;
    /// Space between the header and the first row, and between rows.
    pub const ROW_GAP: f32 = 12.0;
    /// A line of text: a row's label and value.
    pub const LINE: f32 = 18.0;
    /// Space between a label line and its control.
    pub const LINE_GAP: f32 = 6.0;
    /// The slider itself.
    pub const SLIDER: f32 = 22.0;
    /// A switch row.
    pub const TOGGLE: f32 = 24.0;
    /// A segmented control.
    pub const SEGMENTED: f32 = 28.0;
    /// The "More" / "Less" line.
    pub const MORE: f32 = 24.0;
    /// Minimum slider rows kept visible when a card collapses behind "More" in compact windows.
    const MIN_COLLAPSED_SLIDERS: usize = 3;

    /// The height of one row.
    pub fn row_height(kind: RowKind) -> f32 {
        match kind {
            RowKind::Slider => LINE + LINE_GAP + SLIDER,
            RowKind::Toggle => TOGGLE,
            RowKind::Choice { labelled: true } => LINE + LINE_GAP + SEGMENTED,
            RowKind::Choice { labelled: false } => SEGMENTED,
            RowKind::Caption => LINE,
            RowKind::Text(h) => h,
        }
    }

    /// Rows stacked with gaps between them.
    pub fn stack(rows: &[f32]) -> f32 {
        rows.iter().sum::<f32>() + ROW_GAP * rows.len().saturating_sub(1) as f32
    }

    /// Content height (inside the padding) of a card with these rows, all shown.
    pub fn natural(rows: &[f32]) -> f32 {
        if rows.is_empty() {
            HEADER
        } else {
            HEADER + ROW_GAP + stack(rows)
        }
    }

    /// Minimum content height (inside the padding) of a collapsed card when vertical space is
    /// tight: a header, three slider rows and a "More" line so cards never collapse below usability.
    pub fn min_budget() -> f32 {
        let sliders = [row_height(RowKind::Slider); MIN_COLLAPSED_SLIDERS];
        natural(&sliders) + ROW_GAP + MORE
    }

    /// Content-height budget per grid row from the grid's `available_height` and `rows` count.
    /// When every grid row fits in `available_height`, cards expand so all sliders are shown
    /// directly without "More"; when height is insufficient, cards cap at the per-row space (at
    /// least [`min_budget`]).
    pub fn budget_for(available_height: f32, rows: usize) -> f32 {
        let rows = rows.max(1);
        let gaps = GAP * rows.saturating_sub(1) as f32;
        let per_row_outer = (available_height - gaps) / rows as f32;
        let per_row_content = per_row_outer - 2.0 * PAD;
        per_row_content.max(min_budget())
    }

    /// How a card fits the common height.
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct Fit {
        /// Rows shown while the card is closed.
        pub visible: usize,
        /// True when some rows wait behind "More".
        pub overflow: bool,
        /// Content height when open (all rows, and the "Less" line when there is one).
        pub open: f32,
    }

    /// Which rows of a card fit in `height` (content height, inside the padding).
    pub fn fit(rows: &[f32], height: f32) -> Fit {
        if natural(rows) <= height + 0.5 {
            return Fit {
                visible: rows.len(),
                overflow: false,
                open: natural(rows),
            };
        }
        let mut visible = 0;
        while visible < rows.len() && natural(&rows[..=visible]) + ROW_GAP + MORE <= height + 0.5 {
            visible += 1;
        }
        Fit {
            visible,
            overflow: true,
            open: natural(rows) + ROW_GAP + MORE,
        }
    }

    /// Content height of each grid row (inside the padding) for cards whose row heights are
    /// `cards`, laid out `cols` to a row, in `available_height`. Each grid row is as tall as its
    /// tallest card; when the rows together do not fit, each is capped at [`budget_for`].
    pub fn row_heights(cards: &[&[f32]], cols: usize, available_height: f32) -> Vec<f32> {
        let cols = cols.max(1);
        let natural_rows: Vec<f32> = cards
            .chunks(cols)
            .map(|row| row.iter().map(|c| natural(c)).fold(HEADER, f32::max))
            .collect();
        let n = natural_rows.len();
        let total = natural_rows.iter().map(|h| h + 2.0 * PAD).sum::<f32>()
            + GAP * n.saturating_sub(1) as f32;
        if total <= available_height + 0.5 {
            return natural_rows;
        }
        let budget = budget_for(available_height, n);
        natural_rows.into_iter().map(|h| h.min(budget)).collect()
    }

    /// Columns and card width for `cards` cards in `width`.
    pub fn columns(width: f32, cards: usize) -> (usize, f32) {
        let fit = ((width + GAP) / (MIN_CARD_WIDTH + GAP)).floor() as usize;
        let n = fit.clamp(1, MAX_COLUMNS).min(cards.max(1));
        let w = (width - GAP * (n - 1) as f32) / n as f32;
        (n, w.clamp(1.0, MAX_CARD_WIDTH.max(MIN_CARD_WIDTH)))
    }

    /// The width of a grid of `n` columns of cards `w` wide.
    pub fn block_width(n: usize, w: f32) -> f32 {
        w * n as f32 + GAP * n.saturating_sub(1) as f32
    }
}

/// The label of a parameter's row on a card, in plain English, or `None` when it would only repeat
/// the card's title ("Channels" on the "Channels" card).
pub fn row_label(card_title: &str, label: &str) -> Option<String> {
    if label.eq_ignore_ascii_case(card_title) {
        return None;
    }
    if let Some(rest) = label
        .strip_prefix(card_title)
        .map(str::trim_start)
        .filter(|r| !r.is_empty())
    {
        // "Noise reduction TX 1" on the "Noise reduction" card.
        return Some(plain(rest));
    }
    Some(plain(label))
}

/// Labels that appear on more than one card in a view, so AccessKit names can include the card
/// title while keeping visual labels short.
#[derive(Clone, Debug, Default)]
pub struct CardDupes {
    /// Row labels shared by more than one card.
    pub rows: HashSet<String>,
    /// Choice option captions shared by more than one choice control.
    pub choices: HashSet<String>,
}

impl CardDupes {
    /// Collects repeating row labels and choice option captions across `cards`.
    pub fn collect(cards: &[Card], params: &[ParamState]) -> Self {
        let mut row_counts: HashMap<String, usize> = HashMap::new();
        let mut choice_counts: HashMap<String, usize> = HashMap::new();
        for c in cards {
            for &i in &c.rows {
                let p = &params[i];
                let name = row_label(c.title, &p.label).unwrap_or_else(|| c.title.to_owned());
                *row_counts.entry(name).or_default() += 1;
                if matches!(p.kind, ParamKind::Choice) {
                    for opt in &p.choices {
                        *choice_counts.entry(opt.clone()).or_default() += 1;
                    }
                }
            }
        }
        Self {
            rows: row_counts
                .into_iter()
                .filter(|(_, n)| *n > 1)
                .map(|(k, _)| k)
                .collect(),
            choices: choice_counts
                .into_iter()
                .filter(|(_, n)| *n > 1)
                .map(|(k, _)| k)
                .collect(),
        }
    }
}

/// Short forms spelled out, first letter capitalised (sentence case).
fn plain(label: &str) -> String {
    if let Some(n) = label.strip_prefix("TX ") {
        return format!("Transmitter {n}");
    }
    if label == "Make-up" {
        return "Make-up gain".into();
    }
    let mut c = label.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

/// The badge next to the device name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Badge {
    /// A simulated device.
    Simulated,
    /// Seen on the bus, but no driver can talk to it yet.
    Detected,
    /// Real hardware, with settings we have verified.
    Verified,
    /// Real hardware with a driver, but nothing may be changed yet.
    ReadOnly,
}

impl Badge {
    /// Text on the badge.
    pub const fn text(self) -> &'static str {
        match self {
            Badge::Simulated => "Simulated",
            Badge::Detected => "Detected, not controllable yet",
            Badge::Verified => "Verified",
            Badge::ReadOnly => "Read only",
        }
    }
}

/// The badge for a device.
pub fn badge(device: &DeviceSummary, params: &[ParamState]) -> Badge {
    if device.simulated {
        Badge::Simulated
    } else if !device.controllable {
        Badge::Detected
    } else if params.iter().any(|p| p.writable) {
        Badge::Verified
    } else {
        Badge::ReadOnly
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_core::Verification;
    use nv_drivers::models::{PODMIC_USB, WIRELESS_MICRO};

    fn params_of(model: &nv_core::DeviceModel, mode: u8) -> Vec<ParamState> {
        model
            .params
            .iter()
            .map(|s| ParamState {
                id: s.id.into(),
                capability: s.capability,
                label: s.label.into(),
                kind: s.kind,
                choices: s.choices.iter().map(|c| (*c).into()).collect(),
                verification: s.verification,
                value: Some(if s.id == "processing.mode" {
                    Value::Choice(mode)
                } else {
                    s.default
                }),
                writable: true,
                absent: None,
            })
            .collect()
    }

    fn titles(l: &Layout) -> Vec<&'static str> {
        l.cards.iter().map(|c| c.title).collect()
    }

    #[test]
    fn podmic_advanced_shows_the_chain_in_signal_order() {
        let params = params_of(&PODMIC_USB, 2);
        let l = layout(&PODMIC_USB.capabilities(), &params);
        assert_eq!(l.mode.map(|m| m.1), Some(ToneMode::Advanced));
        assert_eq!(
            titles(&l),
            [
                "Input",
                "High-pass",
                "Noise gate",
                "Compressor",
                "Exciter",
                "Bass",
                "Monitor"
            ]
        );
        let comp = l.cards.iter().find(|c| c.title == "Compressor").unwrap();
        assert_eq!(params[comp.switch.unwrap()].id, "comp.enabled");
        assert!(
            comp.rows
                .iter()
                .all(|&i| params[i].capability == Capability::Compressor)
        );
        assert_eq!(comp.rows.len(), 5);
        let input = l.cards.iter().find(|c| c.title == "Input").unwrap();
        assert_eq!(input.rows.len(), 2, "gain and mute share the input card");
        assert!(input.switch.is_none());
    }

    #[test]
    fn podmic_basic_shows_tone_instead_of_the_chain() {
        let params = params_of(&PODMIC_USB, 1);
        let l = layout(&PODMIC_USB.capabilities(), &params);
        assert_eq!(l.mode.map(|m| m.1), Some(ToneMode::Basic));
        assert_eq!(titles(&l), ["Input", "Tone", "Monitor"]);
        let tone = &l.cards[1];
        let ids: Vec<&str> = tone.rows.iter().map(|&i| params[i].id.as_str()).collect();
        assert_eq!(
            ids,
            ["tone.depth", "tone.sparkle", "tone.punch"],
            "the mode is not a row"
        );
    }

    #[test]
    fn podmic_off_shows_neither_tone_nor_the_chain() {
        let params = params_of(&PODMIC_USB, 0);
        let l = layout(&PODMIC_USB.capabilities(), &params);
        assert_eq!(l.mode.map(|m| m.1), Some(ToneMode::Off));
        assert_eq!(titles(&l), ["Input", "Monitor"]);
        // An index past the choices is unknown: everything is shown.
        let params = params_of(&PODMIC_USB, 9);
        let l = layout(&PODMIC_USB.capabilities(), &params);
        assert_eq!(l.mode.map(|m| m.1), Some(ToneMode::Advanced));
    }

    #[test]
    fn wireless_micro_shows_only_its_own_controls() {
        let params = params_of(&WIRELESS_MICRO, 0);
        let l = layout(&WIRELESS_MICRO.capabilities(), &params);
        assert_eq!(titles(&l), ["Output level", "Noise reduction", "Channels"]);
        assert!(l.mode.is_none());
        assert!(l.cards.iter().all(|c| c.section == Section::Receiver));
    }

    #[test]
    fn parameters_of_capabilities_that_are_not_allowed_never_appear() {
        // A confused (or hostile) parameter list: PodMic parameters for a device whose sentinel
        // only allows receiver capabilities.
        let mut params = params_of(&WIRELESS_MICRO, 0);
        params.extend(params_of(&PODMIC_USB, 2));
        let l = layout(&WIRELESS_MICRO.capabilities(), &params);
        for c in &l.cards {
            for &i in c.rows.iter().chain(c.switch.iter()) {
                assert!(WIRELESS_MICRO.has(params[i].capability), "{}", params[i].id);
            }
        }
        assert!(!titles(&l).contains(&"Compressor"));
        // Nothing allowed: nothing shown.
        assert!(layout(&[], &params).cards.is_empty());
    }

    #[test]
    fn a_capability_switched_off_by_the_sentinel_disappears() {
        let params = params_of(&PODMIC_USB, 2);
        let allowed: Vec<_> = PODMIC_USB
            .capabilities()
            .into_iter()
            .filter(|c| *c != Capability::Compressor)
            .collect();
        assert!(!titles(&layout(&allowed, &params)).contains(&"Compressor"));
    }

    #[test]
    fn row_labels_never_repeat_the_card_title() {
        assert_eq!(row_label("Channels", "Channels"), None);
        assert_eq!(row_label("Output level", "Output level"), None);
        assert_eq!(
            row_label("Noise reduction", "Noise reduction TX 1").as_deref(),
            Some("Transmitter 1")
        );
        assert_eq!(
            row_label("Compressor", "Make-up").as_deref(),
            Some("Make-up gain")
        );
        assert_eq!(
            row_label("Noise gate", "Threshold").as_deref(),
            Some("Threshold")
        );
        assert_eq!(row_label("Monitor", "Monitor mix").as_deref(), Some("Mix"));
        // Every row of every model, on its own card.
        for model in [&PODMIC_USB, &WIRELESS_MICRO] {
            let params = params_of(model, 2);
            for c in layout(&model.capabilities(), &params).cards {
                for &i in &c.rows {
                    if let Some(l) = row_label(c.title, &params[i].label) {
                        assert!(!l.starts_with(c.title), "{l} repeats {}", c.title);
                    }
                }
            }
        }
    }

    #[test]
    fn columns_fill_the_width_and_respect_the_minimum() {
        let (n, w) = grid::columns(1700.0, 7);
        assert_eq!(n, 4);
        assert!((grid::block_width(n, w) - 1700.0).abs() < 0.01);
        // A wide window keeps cards at the maximum width: a block, not stretched sliders.
        let (n, w) = grid::columns(1750.0, 3);
        assert_eq!(n, 3);
        assert!((w - grid::MAX_CARD_WIDTH).abs() < 0.01);
        assert!(grid::block_width(n, w) < 1750.0);
        assert_eq!(
            grid::columns(1750.0, 3).0,
            3,
            "never more columns than cards"
        );
        assert_eq!(grid::columns(900.0, 7).0, 3);
        let (n, w) = grid::columns(200.0, 7);
        assert_eq!(n, 1);
        assert!(
            (w - 200.0).abs() < 0.01,
            "a narrow window gets one full-width column"
        );
    }

    #[test]
    fn tall_cards_close_behind_more_when_tight_and_expand_when_tall() {
        let slider = grid::row_height(RowKind::Slider);
        let compressor = [slider; 5];
        let tone = [slider; 3];

        // Compact height (e.g. 640x440 or 1280x720): budget floors at min_budget() and collapses
        // the five-slider compressor behind "More".
        let tight = grid::budget_for(164.0, 7);
        assert!((tight - grid::min_budget()).abs() < 0.01);
        let h_tight = grid::row_heights(&[&compressor[..], &tone[..]], 2, 164.0)[0];
        assert!((h_tight - grid::min_budget()).abs() < 0.01);
        let f = grid::fit(&compressor, h_tight);
        assert!(f.overflow);
        assert_eq!(f.visible, 3);
        assert!(f.open > h_tight);
        let f_tone = grid::fit(&tone, h_tight);
        assert!(!f_tone.overflow && f_tone.visible == 3);

        // Tall height (e.g. 1920x1080 with 2 grid rows): all five sliders fit directly without "More".
        let h_tall = grid::row_heights(&[&compressor[..], &tone[..]], 2, 804.0)[0];
        assert!((h_tall - grid::natural(&compressor)).abs() < 0.01);
        let f_tall = grid::fit(&compressor, h_tall);
        assert!(!f_tall.overflow);
        assert_eq!(f_tall.visible, 5);

        // A view of short cards is only as tall as its tallest card.
        let short = [grid::row_height(RowKind::Toggle)];
        assert!(
            (grid::row_heights(&[&short[..]], 2, 804.0)[0] - grid::natural(&short)).abs() < 0.01
        );
    }

    #[test]
    fn each_grid_row_is_as_tall_as_its_tallest_card() {
        let slider = grid::row_height(RowKind::Slider);
        let compressor = [slider; 5];
        let pair = [slider; 2];
        let one = [slider];
        let cards: [&[f32]; 7] = [&one, &one, &pair, &compressor, &pair, &pair, &one];
        // Room for everything: row 1 takes the compressor, row 2 only what it needs.
        let rows = grid::row_heights(&cards, 4, 2000.0);
        assert_eq!(rows.len(), 2);
        assert!((rows[0] - grid::natural(&compressor)).abs() < 0.01);
        assert!((rows[1] - grid::natural(&pair)).abs() < 0.01);
        // Tight: rows are capped at the budget, short rows keep their own height.
        let rows = grid::row_heights(&cards, 3, 300.0);
        assert_eq!(rows.len(), 3);
        let budget = grid::budget_for(300.0, 3);
        assert!((rows[1] - budget.min(grid::natural(&compressor))).abs() < 0.01);
        assert!((rows[2] - grid::natural(&one)).abs() < 0.01);
        assert!(grid::fit(&compressor, rows[1]).overflow);
    }

    #[test]
    fn badges() {
        let mut d = DeviceSummary {
            id: "x".into(),
            model: "podmic-usb".into(),
            name: "PodMic USB".into(),
            firmware: None,
            simulated: true,
            controllable: true,
            allowed: vec![],
            profile: None,
            edited: false,
            reason: None,
            blocker: None,
            kept: None,
        };
        let mut params = params_of(&PODMIC_USB, 2);
        assert_eq!(badge(&d, &params), Badge::Simulated);
        d.simulated = false;
        assert_eq!(badge(&d, &params), Badge::Verified);
        params.iter_mut().for_each(|p| {
            p.writable = false;
            p.verification = Verification::Unverified;
        });
        assert_eq!(badge(&d, &params), Badge::ReadOnly);
        d.controllable = false;
        assert_eq!(badge(&d, &[]), Badge::Detected);
    }
}
