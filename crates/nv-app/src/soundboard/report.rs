//! What an import says afterwards (decision 24): "12 of 20 added", why the rest was left out, and,
//! when the bank had no room, the offer "Add a bank?" that imports the same folder again with
//! new banks (what was added is skipped the second time, so only the rest is placed).
//!
//! The words are made by [`describe`] (plain data, tested without a window); [`show`] draws them.

use super::state::{MAX_BANKS, SbAction, SoundboardView};
use crate::look::{self, Palette, RADIUS_CARD};
use eframe::egui::{self, CornerRadius, Frame, Margin, Rect, RichText, Stroke, Ui, pos2, vec2};
use nv_ipc::{SoundboardImportReport, SoundboardSkipReason};
use std::path::PathBuf;

/// How many left-out names the card lists before "and N more".
const NAMES: usize = 6;

/// An import's report with what is needed to offer "Add a bank?".
#[derive(Clone, Debug, PartialEq)]
pub struct ReportCard {
    /// What the service said.
    pub report: SoundboardImportReport,
    /// The folder that was imported; `None` for a bank folder ("Import bank…").
    pub folder: Option<PathBuf>,
    /// The import was allowed to make new banks.
    pub new_banks: bool,
}

/// The card's words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Words {
    /// "12 of 20 added."
    pub what: String,
    /// One line per reason the rest was left out.
    pub why: Vec<String>,
    /// "Left out: a.wav, b.wav and 3 more".
    pub names: Option<String>,
    /// What "Add a bank?" is about: how many had no room and whether a bank can be made.
    pub offer: Offer,
}

/// Whether to offer another bank.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Offer {
    /// Nothing to offer.
    None,
    /// Some sounds had no room; a new bank can take them.
    AddBank(u32),
    /// Some sounds had no room and there are 8 banks already.
    BanksFull(u32),
}

fn count(report: &SoundboardImportReport, reason: SoundboardSkipReason) -> u32 {
    report.skipped.iter().filter(|s| s.reason == reason).count() as u32
}

fn was(n: u32) -> &'static str {
    if n == 1 { "was" } else { "were" }
}

/// What an import's report says in words. `banks` is how many banks there are now.
pub fn describe(card: &ReportCard, banks: usize) -> Words {
    let r = &card.report;
    let bank_import = card.folder.is_none();
    let what = if r.found == 0 {
        "Nothing to add.".to_owned()
    } else {
        format!("{} of {} added.", r.added, r.found)
    };
    let mut why = Vec::new();
    if r.found == 0 {
        why.push(if bank_import {
            "That bank folder has no pads.".to_owned()
        } else {
            "That folder has no sound files Voice can read.".to_owned()
        });
    }
    let n = count(r, SoundboardSkipReason::NoRoom);
    if n > 0 {
        why.push(format!("{n} had no free pad."));
    }
    let n = count(r, SoundboardSkipReason::AlreadyOnBoard);
    if n > 0 {
        why.push(format!("{n} {} already on a pad.", was(n)));
    }
    let n = count(r, SoundboardSkipReason::Duplicate);
    if n > 0 {
        why.push(format!("{n} repeated a sound from the same folder."));
    }
    let n = count(r, SoundboardSkipReason::TooLarge);
    if n > 0 {
        why.push(format!("{n} {} too large.", was(n)));
    }
    let n = count(r, SoundboardSkipReason::Unreadable);
    if n > 0 {
        why.push(format!("{n} could not be read."));
    }
    let n = count(r, SoundboardSkipReason::ChecksumMismatch);
    if n > 0 {
        why.push(format!("{n} did not match their checksum."));
    }
    if r.over_limit > 0 {
        why.push(format!(
            "{} more sound files were past the limit of 256 and were not looked at.",
            r.over_limit
        ));
    }
    if !r.banks_created.is_empty() {
        let n = r.banks_created.len();
        why.push(format!(
            "Made {n} new bank{}.",
            if n == 1 { "" } else { "s" }
        ));
    }
    if !r.routed_to_virtual_source.is_empty() {
        let n = r.routed_to_virtual_source.len();
        why.push(if n == 1 {
            "1 pad sends to the Norse Voice Mix source.".to_owned()
        } else {
            format!("{n} pads send to the Norse Voice Mix source.")
        });
    }
    let names = (!r.skipped.is_empty()).then(|| {
        let shown: Vec<&str> = r
            .skipped
            .iter()
            .take(NAMES)
            .map(|s| s.name.as_str())
            .collect();
        let more = r.skipped.len().saturating_sub(NAMES);
        if more > 0 {
            format!("Left out: {} and {more} more", shown.join(", "))
        } else {
            format!("Left out: {}", shown.join(", "))
        }
    });
    let no_room = count(r, SoundboardSkipReason::NoRoom);
    let offer = if bank_import || no_room == 0 {
        Offer::None
    } else if card.new_banks || banks >= MAX_BANKS {
        Offer::BanksFull(no_room)
    } else {
        Offer::AddBank(no_room)
    };
    Words {
        what,
        why,
        names,
        offer,
    }
}

/// Draws the card above the tab's content: the words, "Add a bank?" when it applies, and
/// "Dismiss". Does nothing when there is no report.
pub fn show(ui: &mut Ui, view: &mut SoundboardView, pal: &Palette, out: &mut Vec<SbAction>) {
    let Some(card) = view.report.clone() else {
        return;
    };
    let words = describe(&card, view.banks.len());
    let mut dismiss = false;
    let mut add_bank = false;
    let r = Frame::NONE
        .fill(pal.card)
        .stroke(Stroke::new(1.0, pal.hairline))
        .corner_radius(CornerRadius::same(RADIUS_CARD))
        .inner_margin(Margin {
            left: 20,
            right: 16,
            top: 12,
            bottom: 12,
        })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(RichText::new(&words.what).strong().color(pal.text));
                    for line in &words.why {
                        ui.label(RichText::new(line).color(pal.text_dim));
                    }
                    if let Some(n) = &words.names {
                        ui.add(egui::Label::new(RichText::new(n).color(pal.text_dim)).truncate());
                    }
                    match words.offer {
                        Offer::AddBank(_) => {
                            ui.label(RichText::new("Add a bank?").color(pal.text));
                            ui.horizontal(|ui| {
                                add_bank = look::action_button(ui, pal, "Add a bank").clicked();
                                dismiss |= look::action_button(ui, pal, "Not now").clicked();
                            });
                        }
                        Offer::BanksFull(_) => {
                            ui.label(
                                RichText::new(format!(
                                    "The {MAX_BANKS} banks are full. Remove pads or delete a bank \
                                     to make room."
                                ))
                                .color(pal.text),
                            );
                        }
                        Offer::None => {}
                    }
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                    if !matches!(words.offer, Offer::AddBank(_)) {
                        dismiss |= look::action_button(ui, pal, "Dismiss").clicked();
                    }
                });
            });
        });
    let edge = Rect::from_min_max(
        r.response.rect.left_top() + vec2(0.0, 10.0),
        pos2(
            r.response.rect.left() + 4.0,
            r.response.rect.bottom() - 10.0,
        ),
    );
    let colour = if card.report.added > 0 && words.offer == Offer::None {
        pal.success
    } else {
        pal.warning
    };
    ui.painter()
        .rect_filled(edge, CornerRadius::same(2), colour);
    ui.add_space(crate::look_pro::space::SM);
    if add_bank && let Some(folder) = card.folder {
        view.report = None;
        out.push(SbAction::ImportFolder {
            folder,
            new_banks: true,
        });
    } else if dismiss {
        view.report = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_ipc::SoundboardImportSkip;

    fn skip(name: &str, reason: SoundboardSkipReason) -> SoundboardImportSkip {
        SoundboardImportSkip {
            name: name.into(),
            reason,
            detail: None,
        }
    }

    #[test]
    fn the_card_says_x_of_y_and_why_the_rest_was_left_out() {
        let card = ReportCard {
            report: SoundboardImportReport {
                found: 20,
                added: 12,
                skipped: vec![
                    skip("a.wav", SoundboardSkipReason::NoRoom),
                    skip("b.wav", SoundboardSkipReason::NoRoom),
                    skip("c.wav", SoundboardSkipReason::AlreadyOnBoard),
                    skip("d.wav", SoundboardSkipReason::Duplicate),
                    skip("e.wav", SoundboardSkipReason::Unreadable),
                    skip("f.wav", SoundboardSkipReason::TooLarge),
                    skip("g.wav", SoundboardSkipReason::NoRoom),
                    skip("h.wav", SoundboardSkipReason::NoRoom),
                ],
                over_limit: 3,
                ..SoundboardImportReport::default()
            },
            folder: Some("/x".into()),
            new_banks: false,
        };
        let w = describe(&card, 2);
        assert_eq!(w.what, "12 of 20 added.");
        assert!(w.why.contains(&"4 had no free pad.".to_owned()));
        assert!(w.why.contains(&"1 was already on a pad.".to_owned()));
        assert!(w.why.contains(&"1 was too large.".to_owned()));
        assert!(w.why.iter().any(|l| l.starts_with("3 more sound files")));
        assert_eq!(
            w.names.as_deref(),
            Some("Left out: a.wav, b.wav, c.wav, d.wav, e.wav, f.wav and 2 more")
        );
        assert_eq!(w.offer, Offer::AddBank(4));
    }

    #[test]
    fn no_bank_is_offered_when_it_was_tried_or_the_banks_are_full_or_it_was_a_bank() {
        let mut card = ReportCard {
            report: SoundboardImportReport {
                found: 2,
                added: 1,
                skipped: vec![skip("a.wav", SoundboardSkipReason::NoRoom)],
                ..SoundboardImportReport::default()
            },
            folder: Some("/x".into()),
            new_banks: true,
        };
        assert_eq!(describe(&card, 3).offer, Offer::BanksFull(1));
        card.new_banks = false;
        assert_eq!(describe(&card, MAX_BANKS).offer, Offer::BanksFull(1));
        card.folder = None;
        assert_eq!(describe(&card, 2).offer, Offer::None);
    }

    #[test]
    fn an_empty_folder_says_nothing_to_add() {
        let card = ReportCard {
            report: SoundboardImportReport::default(),
            folder: Some("/x".into()),
            new_banks: false,
        };
        let w = describe(&card, 1);
        assert_eq!(w.what, "Nothing to add.");
        assert!(w.why[0].contains("no sound files"));
        assert_eq!(w.offer, Offer::None);
    }

    #[test]
    fn pads_that_send_to_the_virtual_source_get_one_line_after_a_bank_import() {
        let mut card = ReportCard {
            report: SoundboardImportReport {
                found: 3,
                added: 3,
                routed_to_virtual_source: vec!["a".into(), "b".into()],
                ..SoundboardImportReport::default()
            },
            folder: None,
            new_banks: false,
        };
        let w = describe(&card, 2);
        assert!(
            w.why
                .contains(&"2 pads send to the Norse Voice Mix source.".to_owned()),
            "{:?}",
            w.why
        );
        card.report.routed_to_virtual_source.truncate(1);
        assert!(
            describe(&card, 2)
                .why
                .contains(&"1 pad sends to the Norse Voice Mix source.".to_owned())
        );
        card.report.routed_to_virtual_source.clear();
        assert!(
            describe(&card, 2)
                .why
                .iter()
                .all(|l| !l.contains("Norse Voice Mix")),
            "no line when none send"
        );
    }
}
