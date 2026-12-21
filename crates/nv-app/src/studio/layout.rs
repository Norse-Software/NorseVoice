//! Where the regions of the Recording studio go (research 05, 3.1 to 3.5; D17.21, D17.29).
//!
//! Top to bottom: the mixer (or the teleprompter in its place), a divider you can drag, the tracks,
//! and the transport. Everything here is a pure function of the window size and the
//! [`Arrangement`] the person chose, so the breakpoints are tested without a screen.

use crate::look_pro::space;
use eframe::egui::{Rect, Vec2, pos2, vec2};

/// Space between regions (the 4 px grid, research 05, 3.9). The divider lives in the gap under
/// the top band.
pub const GAP: f32 = 8.0;
/// The transport line.
pub const TRANSPORT: f32 = 56.0;
/// The transport line in a compact window.
pub const TRANSPORT_COMPACT: f32 = 44.0;
/// The soundboard's pad row over the transport (soundboard.md F3).
pub const PAD_ROW: f32 = 52.0;
/// The pad row when there is little room (a compact window, or tracks that would lose their
/// last whole track): icon and name only.
pub const PAD_ROW_SLIM: f32 = 34.0;
/// The folded mixer: one meter line.
pub const METER_LINE: f32 = 40.0;
/// The mixer's smallest height when open.
pub const MIXER_MIN: f32 = 160.0;
/// The mixer's height until the divider is dragged (Simple mode).
pub const MIXER_DEFAULT: f32 = 232.0;
/// Fallback content-measured height for the mixer in Advanced mode.
pub const MIXER_ADVANCED_DEFAULT: f32 = 360.0;
/// The open mixer takes at most this share of the height in Simple mode.
pub const MIXER_SHARE: f32 = 0.35;
/// The open mixer takes at most this share of the height in Advanced mode (D17.38).
pub const MIXER_ADVANCED_SHARE: f32 = 0.60;
/// The teleprompter's smallest height.
pub const PROMPTER_MIN: f32 = 164.0;
/// The teleprompter's height until the divider is dragged.
pub const PROMPTER_DEFAULT: f32 = 340.0;
/// The teleprompter takes at most this share of the height.
pub const PROMPTER_SHARE: f32 = 0.5;
/// What the Tracks region draws around its rows, from its top edge to the first track: the card's
/// padding, the heading line and the gap under it ([`super::kit::region`]), then the bar, the
/// tool row, the overview and the ruler, each with a 2 px gap (`timeline::frame`). `timeline.rs`
/// is the source of these numbers; they are repeated here, and a test that draws the studio checks
/// that the first track starts exactly here.
pub const TRACKS_CHROME_TOP: f32 = super::kit::PAD
    + super::kit::HEADER
    + space::SM
    + (super::kit::HEADER + TIMELINE_GAP) * 2.0
    + (OVERVIEW + TIMELINE_GAP)
    + (RULER + TIMELINE_GAP);
/// [`TRACKS_CHROME_TOP`] in a compact window (the overview is lower).
pub const TRACKS_CHROME_TOP_COMPACT: f32 = TRACKS_CHROME_TOP - (OVERVIEW - OVERVIEW_COMPACT);
/// Under the last track: the horizontal scrollbar and the card's padding.
pub const TRACKS_CHROME_BOTTOM: f32 = SCROLLBAR + super::kit::PAD;
/// All the Tracks region draws besides its rows.
pub const CHROME_H: f32 = TRACKS_CHROME_TOP + TRACKS_CHROME_BOTTOM;
/// The tracks always keep room for their chrome and one whole track at the default row height
/// (F1, decision 17 of the night; D38 gives way: Advanced meters get shorter instead).
pub const TRACKS_MIN: f32 = CHROME_H + super::timeline::TRACK_ROW_DEFAULT;
/// [`TRACKS_MIN`] in a compact window.
pub const TRACKS_MIN_COMPACT: f32 =
    TRACKS_CHROME_TOP_COMPACT + TRACKS_CHROME_BOTTOM + super::timeline::TRACK_ROW_DEFAULT;
/// Height the tracks keep before the transcript docks below them without being toggled open:
/// two whole tracks.
pub const TRACKS_AUTO_TRANSCRIPT: f32 = TRACKS_MIN + super::timeline::TRACK_ROW_DEFAULT;
/// The teleprompter's smallest height in a compact window, when the tracks have to give way.
pub const PROMPTER_COMPACT_MIN: f32 = 120.0;

/// How far under its minimum the band may go to make room for a transcript the person opened.
const TRANSCRIPT_BAND_SHARE: f32 = 0.75;

// The parts of `timeline::frame` (copied, see [`TRACKS_CHROME_TOP`]).
const TIMELINE_GAP: f32 = 2.0;
const OVERVIEW: f32 = 20.0;
const OVERVIEW_COMPACT: f32 = 16.0;
const RULER: f32 = 36.0;
const SCROLLBAR: f32 = 14.0;

/// The least the tracks keep when the pad row is on: one whole track (night decision 17). A
/// compact window has no room for a track at its default height anyway, so there one whole
/// track at its folded height is enough.
pub fn pad_row_keep(bp: Breakpoint) -> f32 {
    if bp == Breakpoint::Compact {
        CHROME_H - (OVERVIEW - OVERVIEW_COMPACT) + super::timeline::TRACK_MIN_H
    } else {
        TRACKS_MIN
    }
}

/// The least height the tracks keep in a window of class `bp`.
pub fn tracks_min(bp: Breakpoint) -> f32 {
    if bp == Breakpoint::Compact {
        TRACKS_MIN_COMPACT
    } else {
        TRACKS_MIN
    }
}
/// The lines panel beside the tracks.
pub const LINES: f32 = 320.0;
/// The lines drawer in a compact window, at most.
pub const LINES_COMPACT: f32 = 280.0;
/// The transcript panel's smallest height.
pub const TRANSCRIPT_MIN: f32 = 96.0;
/// The transcript panel's default height below the tracks.
pub const TRANSCRIPT_DEFAULT: f32 = 148.0;
/// Dragging the divider this far above the mixer's smallest height folds the mixer.
pub const FOLD_SLACK: f32 = 48.0;

/// The window classes of research 05, 3.2. Sizes are in points, so the scale is included.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Breakpoint {
    /// Under 900 wide or under 600 high: the mixer is a meter line, buttons are icons.
    Compact,
    /// 900 to 1599 wide: strips side by side, the lines panel is a drawer.
    Medium,
    /// 1600 to 2399 wide: the lines panel is open beside the tracks.
    Wide,
    /// 2400 and wider: the teleprompter can stand beside the mixer.
    Large,
}

impl Breakpoint {
    /// The class of a window `size` points big.
    pub fn of(size: Vec2) -> Breakpoint {
        if size.x < 900.0 || size.y < 600.0 {
            Breakpoint::Compact
        } else if size.x < 1600.0 {
            Breakpoint::Medium
        } else if size.x < 2400.0 {
            Breakpoint::Wide
        } else {
            Breakpoint::Large
        }
    }
}

/// What the person chose: folded or open, heights, the teleprompter and the lines panel. Kept per
/// person, not per take (research 05, 3.4).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Arrangement {
    /// The mixer is folded to its meter line (not in a compact window, which is always folded).
    pub mixer_folded: bool,
    /// The open mixer's height, as the divider left it (active mode fallback).
    pub mixer_height: f32,
    /// Remembered open mixer height in Simple mode (`None` = [`MIXER_DEFAULT`]).
    pub mixer_simple_h: Option<f32>,
    /// Remembered open mixer height in Advanced mode (`None` = `mixer_content_h`).
    pub mixer_advanced_h: Option<f32>,
    /// Height the Advanced mixer's cards need, measured from content.
    pub mixer_content_h: f32,
    /// Whether the mixer is in Advanced mode (switches remembered height and max share).
    pub advanced: bool,
    /// A compact window has the strips open as a layer over the tracks.
    pub compact_open: bool,
    /// The teleprompter is shown in the mixer's place (D17.29).
    pub prompter: bool,
    /// The teleprompter's height, as the divider left it.
    pub prompter_height: f32,
    /// There is a lines panel (a script is loaded). Wide windows show it beside the tracks.
    pub lines: bool,
    /// The lines drawer is opened over the tracks (medium and compact windows).
    pub lines_drawer: bool,
    /// Show the transcript region below the tracks when there is room.
    pub transcript: bool,
    /// The person explicitly opened the transcript pane in a tighter window.
    pub transcript_drawer: bool,
    /// In a compact window, show Transcript instead of Tracks (Tracks is default).
    pub compact_transcript: bool,
    /// In a compact window, the teleprompter takes the tracks' place (night decision 20).
    pub compact_prompter: bool,
    /// Rows stacked above the transport card (Paused, assistant requests, notes).
    pub transport_rows: usize,
    /// The soundboard's pad row is on (Ctrl+B, the Pads button). It takes its height from the
    /// tracks, never from the mixer (D17.38), and stays away when the tracks would lose their
    /// last whole track.
    pub pad_row: bool,
    /// The height under a drag, before it is limited. `None` when no drag is on.
    drag: Option<f32>,
}

impl Default for Arrangement {
    fn default() -> Self {
        Arrangement {
            mixer_folded: false,
            mixer_height: MIXER_DEFAULT,
            mixer_simple_h: None,
            mixer_advanced_h: None,
            mixer_content_h: MIXER_ADVANCED_DEFAULT,
            advanced: false,
            compact_open: false,
            prompter: false,
            prompter_height: PROMPTER_DEFAULT,
            lines: false,
            lines_drawer: false,
            transcript: false,
            transcript_drawer: false,
            compact_transcript: false,
            compact_prompter: false,
            transport_rows: 0,
            pad_row: false,
            drag: None,
        }
    }
}

/// What the divider sizes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Band {
    /// The mixer (dragging far up folds it, dragging down opens it).
    Mixer,
    /// The teleprompter.
    Prompter,
}

/// What the divider sizes now: the band, its height and the range it may take.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sizing {
    /// The band under the divider's control.
    pub band: Band,
    /// Its height now.
    pub now: f32,
    /// The least it may take.
    pub min: f32,
    /// The most it may take.
    pub max: f32,
}

/// Where everything goes this frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Regions {
    /// The window class.
    pub breakpoint: Breakpoint,
    /// The mixer: its strips, or its meter line when folded.
    pub mixer: Rect,
    /// The mixer shows its meter line only.
    pub mixer_folded: bool,
    /// A compact window's strips, opened as a layer over the tracks.
    pub mixer_overlay: Option<Rect>,
    /// The teleprompter, when shown.
    pub prompter: Option<Rect>,
    /// The divider under the top band, when it can be dragged.
    pub divider: Option<Rect>,
    /// What the divider sizes (none in a compact window).
    pub band: Option<Sizing>,
    /// The tracks (timeline).
    pub tracks: Rect,
    /// Whether Tracks is shown in the middle region (`false` in compact when Transcript replaces it).
    pub tracks_shown: bool,
    /// The lines panel, when open.
    pub lines: Option<Rect>,
    /// The lines panel is a drawer over the tracks, not beside them.
    pub lines_overlay: bool,
    /// The transcript panel below the tracks, when shown and there is room.
    pub transcript: Option<Rect>,
    /// Rows drawn above the transport card, when any are shown.
    pub transport_banners: Option<Rect>,
    /// The soundboard's pad row over the transport (and its rows), when it is on and fits.
    pub pad_row: Option<Rect>,
    /// The pad row is the slim one: icon and name on each pad.
    pub pad_row_slim: bool,
    /// The pad row is on but there was no room for it (the tracks keep one whole track).
    pub pad_row_no_room: bool,
    /// The transport line.
    pub transport: Rect,
}

/// The regions for a window `size` points big that the studio fills completely, with the
/// arrangement a person starts with.
// The tab itself calls `arrange` with its area and the arrangement; this is the pure entry for the
// tests (and for a tool that wants the plan of a size).
#[cfg_attr(not(test), allow(dead_code))]
pub fn regions(size: Vec2) -> Regions {
    arrange(
        Rect::from_min_size(pos2(0.0, 0.0), size),
        size,
        &Arrangement::default(),
    )
}

/// Rounds down to the 4 px grid.
fn grid(v: f32) -> f32 {
    (v / 4.0).floor() * 4.0
}

/// The range a band may take: at least `min`, at most `share` of the height and never so much
/// that the tracks get less than `keep`. `room` is the height for the band and the tracks. In a
/// window too low for both, the band gives way (down to nothing), not the tracks (F1): the
/// range is then `(max, max)`.
fn band_range(min: f32, share: f32, height: f32, room: f32, keep: f32) -> (f32, f32) {
    let by_room = room - GAP - keep;
    let max = grid((height * share).min(by_room)).max(0.0);
    (min.min(max), max)
}

/// The band's range for the arrangement, and whether an opened transcript has to take the tracks'
/// place because the band cannot give it room without going under its own minimum. The
/// transcript gives way first, then the band (prompter or mixer); the tracks keep one whole
/// track (F1).
fn band_and_transcript(
    bp: Breakpoint,
    a: &Arrangement,
    min: f32,
    share: f32,
    height: f32,
    room: f32,
) -> ((f32, f32), bool) {
    let keep = tracks_min(bp);
    let wants_transcript = a.transcript && a.transcript_drawer && bp != Breakpoint::Compact;
    if wants_transcript {
        // For a transcript the person opened, the band may go a quarter under its minimum.
        let with = band_range(min, share, height, room, keep + TRANSCRIPT_MIN + GAP);
        if with.1 >= grid(min * TRANSCRIPT_BAND_SHARE) {
            return (with, false);
        }
        return (band_range(min, share, height, room, keep), true);
    }
    (band_range(min, share, height, room, keep), false)
}

/// Space above the transport bar (and any status banners) available to the mixer and tracks.
fn band_room(area: Rect, compact: bool, transport_rows: usize) -> (Rect, Option<Rect>, f32) {
    let left = area.left();
    let right = area.right();
    let t_h = if compact {
        TRANSPORT_COMPACT
    } else {
        TRANSPORT
    };
    let transport = Rect::from_min_max(pos2(left, (area.bottom() - t_h).max(area.top())), area.max);
    let banner_h = if transport_rows > 0 {
        transport_rows as f32 * (super::transport::ROW + crate::look_pro::space::XS)
    } else {
        0.0
    };
    let transport_banners = (banner_h > 0.0).then(|| {
        Rect::from_min_max(
            pos2(left, (transport.top() - banner_h).max(area.top())),
            pos2(right, transport.top()),
        )
    });
    let bottom = (transport.top() - banner_h - GAP).max(area.top());
    (transport, transport_banners, bottom - area.top())
}

/// The maximum open mixer height permitted for `area`, `window`, and `a` (used when measuring
/// whether Advanced cards wrap into multiple rows or stay on one scrollable row).
pub fn max_mixer_height(area: Rect, window: Vec2, a: &Arrangement) -> f32 {
    let bp = Breakpoint::of(window);
    let (_, _, room) = band_room(area, bp == Breakpoint::Compact, a.transport_rows);
    let share = if a.advanced {
        MIXER_ADVANCED_SHARE
    } else {
        MIXER_SHARE
    };
    let ((_, max), _) = band_and_transcript(bp, a, MIXER_MIN, share, area.height(), room);
    if bp == Breakpoint::Compact {
        // The strips open as a layer over the tracks there, at least their smallest height.
        max.max(MIXER_MIN)
    } else {
        max
    }
}

/// The regions inside `area` for a window `window` points big (which decides the breakpoint).
pub fn arrange(area: Rect, window: Vec2, a: &Arrangement) -> Regions {
    let bp = Breakpoint::of(window);
    let compact = bp == Breakpoint::Compact;
    let left = area.left();
    let right = area.right();
    let width = area.width();
    let height = area.height();
    let row = |top: f32, h: f32| Rect::from_min_size(pos2(left, top), vec2(width, h.max(0.0)));

    let (transport, transport_banners, room) = band_room(area, compact, a.transport_rows);
    let bottom = area.top() + room;
    let mut top = area.top();

    let mut mixer_overlay = None;
    let mut prompter = None;
    let mut divider = None;
    let mut band = None;
    let mut transcript_swaps = false;
    let mixer;
    let mixer_folded;

    if compact {
        // Always the meter line; the teleprompter takes half of what is left (research 05, 3.2).
        mixer_folded = true;
        mixer = row(top, METER_LINE);
        top += METER_LINE + GAP;
        if a.prompter && a.compact_prompter {
            // In the tracks' place, as the transcript can be: the whole middle.
            let h = grid((bottom - top).max(0.0));
            prompter = Some(row(top, h));
            top = bottom;
        } else if a.prompter {
            // At most half; less when the tracks need it for one whole track, but never under
            // its own small minimum, which it was opened for.
            let avail = (bottom - top - GAP).max(0.0);
            let half = avail / 2.0;
            let h = grid(
                half.min(avail - TRACKS_MIN_COMPACT)
                    .max(PROMPTER_COMPACT_MIN.min(half))
                    .max(0.0),
            );
            prompter = Some(row(top, h));
            top += h + GAP;
        } else if a.compact_open {
            // A layer over the tracks: it takes nothing from them.
            let min = MIXER_MIN;
            let wanted = a.active_mixer_height();
            let h = grid(wanted.max(min).min((bottom - top) * 0.75).max(0.0));
            mixer_overlay = Some(row(top, h));
        }
    } else {
        let side_by_side = a.prompter && bp == Breakpoint::Large && !a.mixer_folded;
        let (kind, wanted, min, share) = if a.prompter {
            (
                Band::Prompter,
                a.prompter_height,
                PROMPTER_MIN,
                PROMPTER_SHARE,
            )
        } else {
            let share = if a.advanced {
                MIXER_ADVANCED_SHARE
            } else {
                MIXER_SHARE
            };
            (Band::Mixer, a.active_mixer_height(), MIXER_MIN, share)
        };
        let line = if a.prompter && !side_by_side {
            METER_LINE + GAP
        } else {
            0.0
        };
        let ((min, max), swap) = band_and_transcript(bp, a, min, share, height, room - line);
        transcript_swaps = swap;
        let open = grid(wanted.clamp(min, max));
        if side_by_side {
            // The teleprompter beside the mixer, 50/50, so both are seen (research 05, 3.2).
            mixer_folded = false;
            let half = grid((width - GAP) / 2.0);
            mixer = Rect::from_min_size(pos2(left, top), vec2(half, open));
            prompter = Some(Rect::from_min_max(
                pos2(right - half, top),
                pos2(right, top + open),
            ));
            band = Some(Sizing {
                band: kind,
                now: open,
                min,
                max,
            });
            top += open;
        } else if a.prompter {
            // The teleprompter takes the mixer's place; the mixer folds to its meter line.
            mixer_folded = true;
            mixer = row(top, METER_LINE);
            top += METER_LINE + GAP;
            prompter = Some(row(top, open));
            band = Some(Sizing {
                band: kind,
                now: open,
                min,
                max,
            });
            top += open;
        } else if a.mixer_folded || open < METER_LINE {
            // Folded, or a window so low that not even the meter line fits open.
            mixer_folded = true;
            mixer = row(top, METER_LINE);
            band = Some(Sizing {
                band: kind,
                now: METER_LINE,
                min,
                max,
            });
            top += METER_LINE;
        } else {
            mixer_folded = false;
            mixer = row(top, open);
            band = Some(Sizing {
                band: kind,
                now: open,
                min,
                max,
            });
            top += open;
        }
        divider = Some(row(top, GAP));
        top += GAP;
    }

    // The pad row: from the tracks only (the band above was sized without it), never under the
    // tracks' one whole track. Full height when that leaves room, else slim, else not at all.
    let mut pad_row = None;
    let mut pad_row_slim = false;
    let mut pad_row_no_room = false;
    let mut bottom = bottom;
    if a.pad_row {
        let keep = pad_row_keep(bp);
        let sizes: &[(f32, bool)] = if compact {
            &[(PAD_ROW_SLIM, true)]
        } else {
            &[(PAD_ROW, false), (PAD_ROW_SLIM, true)]
        };
        let left_over = bottom - top;
        match sizes
            .iter()
            .find(|(h, _)| left_over - h - GAP >= keep - 0.5)
        {
            Some(&(h, slim)) => {
                pad_row = Some(row(bottom - h, h));
                pad_row_slim = slim;
                bottom -= h + GAP;
            }
            None => pad_row_no_room = true,
        }
    }

    let mut tracks = Rect::from_min_max(pos2(left, top), pos2(right, bottom.max(top)));
    let mut lines = None;
    let mut lines_overlay = false;
    if a.lines {
        match bp {
            Breakpoint::Wide | Breakpoint::Large => {
                let w = LINES.min(tracks.width() / 2.0);
                lines = Some(Rect::from_min_max(
                    pos2(right - w, tracks.top()),
                    tracks.max,
                ));
                tracks.max.x = right - w - GAP;
            }
            Breakpoint::Medium | Breakpoint::Compact if a.lines_drawer => {
                let w = if compact { LINES_COMPACT } else { LINES }.min(tracks.width());
                lines = Some(Rect::from_min_max(
                    pos2(right - w, tracks.top()),
                    tracks.max,
                ));
                lines_overlay = true;
            }
            Breakpoint::Medium | Breakpoint::Compact => {}
        }
    }

    let mut transcript = None;
    let mut tracks_shown = true;
    if compact && a.prompter && a.compact_prompter {
        tracks_shown = false;
    } else if a.transcript {
        if compact {
            if a.compact_transcript {
                transcript = Some(tracks);
                tracks_shown = false;
            }
        } else if transcript_swaps {
            // Opened, but no room below the tracks without losing them: it takes their place,
            // as in a compact window. Closing it brings the tracks back.
            transcript = Some(tracks);
            tracks_shown = false;
        } else {
            let wanted = TRANSCRIPT_DEFAULT;
            let tracks_min = if a.transcript_drawer {
                TRACKS_MIN
            } else {
                TRACKS_AUTO_TRANSCRIPT
            };
            let max_h = tracks.height() - tracks_min - GAP;
            if max_h >= TRANSCRIPT_MIN {
                let h = grid(wanted.min(max_h));
                if h >= TRANSCRIPT_MIN && tracks.height() - GAP - h >= tracks_min - 0.5 {
                    let tr_top = tracks.bottom() - h;
                    transcript = Some(Rect::from_min_max(
                        pos2(tracks.left(), tr_top),
                        pos2(tracks.right(), tracks.bottom()),
                    ));
                    tracks.max.y = (tr_top - GAP).max(tracks.top());
                }
            }
        }
    }

    Regions {
        breakpoint: bp,
        mixer,
        mixer_folded,
        mixer_overlay,
        prompter,
        divider,
        band,
        tracks,
        tracks_shown,
        lines,
        lines_overlay,
        transcript,
        transport_banners,
        pad_row,
        pad_row_slim,
        pad_row_no_room,
        transport,
    }
}

impl Arrangement {
    /// The wanted open mixer height for the active mode (Simple or Advanced).
    pub fn active_mixer_height(&self) -> f32 {
        if self.advanced {
            self.mixer_advanced_h.unwrap_or(self.mixer_content_h)
        } else {
            self.mixer_simple_h.unwrap_or(self.mixer_height)
        }
    }

    /// A drag on the divider starts; `now` is the band's height now (from [`Regions::band`]).
    pub fn begin_drag(&mut self, now: f32) {
        self.drag = Some(now);
    }

    /// The divider moved `dy` points (down is positive). `band` is what [`Regions::band`] says.
    /// Dragging the mixer far up folds it, and dragging the meter line down opens it again.
    pub fn drag_by(&mut self, dy: f32, band: Sizing) {
        let Sizing {
            band: kind,
            now,
            min,
            max,
        } = band;
        let raw = self.drag.unwrap_or(now) + dy;
        let raw = raw.clamp(METER_LINE, max);
        self.drag = Some(raw);
        match kind {
            Band::Prompter => self.prompter_height = raw.max(min),
            Band::Mixer => {
                if raw < min - FOLD_SLACK {
                    self.mixer_folded = true;
                } else {
                    self.mixer_folded = false;
                    let h = raw.max(min);
                    self.mixer_height = h;
                    if self.advanced {
                        self.mixer_advanced_h = Some(h);
                    } else {
                        self.mixer_simple_h = Some(h);
                    }
                }
            }
        }
    }

    /// Fits the active band (mixer or prompter) to its natural/content height and remembers it.
    pub fn fit_band_to_content(&mut self, band: Sizing) {
        match band.band {
            Band::Prompter => {
                self.prompter_height = grid(PROMPTER_DEFAULT.clamp(band.min, band.max));
            }
            Band::Mixer => {
                self.mixer_folded = false;
                let wanted = if self.advanced {
                    self.mixer_content_h
                } else {
                    MIXER_DEFAULT
                };
                let fitted = grid(wanted.clamp(band.min, band.max));
                self.mixer_height = fitted;
                if self.advanced {
                    self.mixer_advanced_h = Some(fitted);
                } else {
                    self.mixer_simple_h = Some(fitted);
                }
            }
        }
    }

    /// The drag ended.
    pub fn end_drag(&mut self) {
        self.drag = None;
    }

    /// True while the divider is being dragged.
    pub fn dragging(&self) -> bool {
        self.drag.is_some()
    }

    /// Folds or opens the mixer. In a compact window that opens or closes the strips over the
    /// tracks instead.
    pub fn toggle_mixer(&mut self, bp: Breakpoint) {
        if bp == Breakpoint::Compact {
            self.compact_open = !self.compact_open;
        } else {
            self.mixer_folded = !self.mixer_folded;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZES: [(f32, f32, Breakpoint); 4] = [
        (640.0, 440.0, Breakpoint::Compact),
        (1280.0, 720.0, Breakpoint::Medium),
        (1920.0, 1080.0, Breakpoint::Wide),
        (2560.0, 1440.0, Breakpoint::Large),
    ];

    fn inside(outer: Rect, r: Rect) -> bool {
        outer.expand(0.01).contains_rect(r)
    }

    /// The agreed order (D17.21) and nothing out of the window or on top of another.
    fn tidy(size: Vec2, r: &Regions) {
        let area = Rect::from_min_size(pos2(0.0, 0.0), size);
        assert!(
            r.mixer.top() < r.tracks.top(),
            "{size:?}: mixer over tracks"
        );
        assert!(
            r.tracks.top() < r.transport.top(),
            "{size:?}: tracks over transport"
        );
        assert!(r.mixer.bottom() <= r.tracks.top());
        assert!(r.tracks.bottom() <= r.transport.top());
        for (name, rect) in [
            ("mixer", Some(r.mixer)),
            ("prompter", r.prompter),
            ("tracks", Some(r.tracks)),
            ("transcript", r.transcript),
            ("lines", r.lines),
            ("transport", Some(r.transport)),
            ("divider", r.divider),
        ] {
            if let Some(rect) = rect {
                assert!(inside(area, rect), "{size:?}: {name} {rect:?} sticks out");
                assert!(
                    rect.height() >= 0.0 && rect.width() > 0.0,
                    "{name} {rect:?}"
                );
            }
        }
        if let Some(p) = r.prompter {
            assert!(!p.shrink(0.5).intersects(r.tracks), "prompter over tracks");
            assert!(!p.shrink(0.5).intersects(r.mixer), "prompter over mixer");
            assert!(p.top() < r.tracks.top());
        }
        if let (Some(l), false) = (r.lines, r.lines_overlay) {
            assert!(!l.shrink(0.5).intersects(r.tracks), "lines beside tracks");
        }
        if let Some(b) = r.transport_banners {
            assert!(
                inside(area, b),
                "{size:?}: transport_banners {b:?} sticks out"
            );
            assert!(b.bottom() <= r.transport.top() + 0.5);
            for (name, rect) in [
                ("mixer", Some(r.mixer)),
                ("prompter", r.prompter),
                ("tracks", Some(r.tracks)),
                ("transcript", r.transcript),
                ("lines", r.lines),
                ("divider", r.divider),
            ] {
                if let Some(rect) = rect {
                    assert!(
                        !rect.shrink(0.5).intersects(b),
                        "{size:?}: {name} {rect:?} overlaps transport_banners {b:?}"
                    );
                }
            }
        }
        if r.breakpoint != Breakpoint::Compact {
            assert!(
                !r.tracks_shown || r.tracks.height() >= TRACKS_MIN - 0.5,
                "{size:?}: tracks too small: {}",
                r.tracks.height()
            );
        } else if let Some(p) = r.prompter {
            // Only the prompter can give way in a compact window, down to its small minimum.
            assert!(
                r.tracks.height() >= TRACKS_MIN_COMPACT - 0.5
                    || p.height() <= PROMPTER_COMPACT_MIN + 0.5,
                "{size:?}: compact prompter {p:?} squeezes the tracks {:?}",
                r.tracks
            );
        }
    }

    #[test]
    fn each_window_size_gets_its_breakpoint_and_keeps_the_order() {
        for (w, h, bp) in SIZES {
            let size = vec2(w, h);
            let r = regions(size);
            assert_eq!(r.breakpoint, bp, "{size:?}");
            tidy(size, &r);
            // The transport is the bottom line, its height by class.
            let t = if bp == Breakpoint::Compact {
                TRANSPORT_COMPACT
            } else {
                TRANSPORT
            };
            assert_eq!(r.transport.height(), t);
            assert_eq!(r.transport.bottom(), h);
            assert_eq!(r.mixer.top(), 0.0, "the mixer is on top");
        }
    }

    #[test]
    fn a_compact_window_folds_the_mixer_to_a_meter_line() {
        let r = regions(vec2(640.0, 440.0));
        assert!(r.mixer_folded);
        assert_eq!(r.mixer.height(), METER_LINE);
        assert!(r.divider.is_none(), "nothing to drag in a compact window");
        // Also short and wide is compact.
        assert_eq!(regions(vec2(1600.0, 560.0)).breakpoint, Breakpoint::Compact);
        // Opening the strips lays them over the tracks, under the meter line.
        let mut a = Arrangement::default();
        a.toggle_mixer(Breakpoint::Compact);
        let size = vec2(640.0, 440.0);
        let r = arrange(Rect::from_min_size(pos2(0.0, 0.0), size), size, &a);
        let o = r.mixer_overlay.expect("strips over the tracks");
        assert!(o.top() >= r.mixer.bottom());
        assert!(o.intersects(r.tracks));
        assert!(
            !a.mixer_folded,
            "folding in a compact window is its own switch"
        );
    }

    #[test]
    fn the_open_mixer_keeps_to_its_share_of_the_height() {
        for (w, h, bp) in SIZES.into_iter().skip(1) {
            let r = regions(vec2(w, h));
            assert!(!r.mixer_folded, "{bp:?}");
            assert!(r.mixer.height() >= MIXER_MIN);
            assert!(r.mixer.height() <= h * MIXER_SHARE + 0.5, "{bp:?}");
            assert_eq!(r.mixer.height() % 4.0, 0.0, "on the grid");
            let d = r.divider.expect("a divider");
            assert_eq!(d.top(), r.mixer.bottom(), "{bp:?}: under the mixer");
            assert_eq!(d.bottom(), r.tracks.top(), "{bp:?}: over the tracks");
        }
        // 720 high: 35 % is 252, so the default height of 232 stands.
        assert_eq!(regions(vec2(1280.0, 720.0)).mixer.height(), MIXER_DEFAULT);
    }

    #[test]
    fn the_teleprompter_takes_the_mixers_place() {
        let a = Arrangement {
            prompter: true,
            ..Arrangement::default()
        };
        for (w, h, bp) in SIZES {
            let size = vec2(w, h);
            let r = arrange(Rect::from_min_size(pos2(0.0, 0.0), size), size, &a);
            tidy(size, &r);
            let p = r.prompter.expect("the prompter is shown");
            if bp == Breakpoint::Large {
                // Beside the mixer, half and half, and the mixer stays open.
                assert!(!r.mixer_folded);
                assert_eq!(p.top(), r.mixer.top());
                assert!((p.width() - r.mixer.width()).abs() < 0.5);
                assert!(p.left() > r.mixer.right());
            } else {
                // The mixer folds to its meter line and the prompter sits under it.
                assert!(r.mixer_folded, "{bp:?}");
                assert_eq!(r.mixer.height(), METER_LINE);
                assert!(p.top() > r.mixer.bottom());
                assert!(p.height() > r.mixer.height());
            }
            if bp != Breakpoint::Compact {
                assert_eq!(r.band.map(|b| b.band), Some(Band::Prompter));
            }
        }
    }

    #[test]
    fn the_lines_panel_is_beside_the_tracks_when_wide_and_a_drawer_otherwise() {
        let closed = Arrangement {
            lines: true,
            ..Arrangement::default()
        };
        let opened = Arrangement {
            lines_drawer: true,
            ..closed
        };
        for (w, h, bp) in SIZES {
            let size = vec2(w, h);
            let area = Rect::from_min_size(pos2(0.0, 0.0), size);
            let beside = matches!(bp, Breakpoint::Wide | Breakpoint::Large);
            // The drawer stays shut until it is opened; beside the tracks it is always there.
            assert_eq!(
                arrange(area, size, &closed).lines.is_some(),
                beside,
                "{bp:?}"
            );
            let r = arrange(area, size, &opened);
            tidy(size, &r);
            let l = r.lines.expect("open");
            assert_eq!(r.lines_overlay, !beside, "{bp:?}");
            if beside {
                assert_eq!(l.width(), LINES);
                assert_eq!(l.left(), r.tracks.right() + GAP);
            }
            assert_eq!(l.top(), r.tracks.top());
            assert_eq!(l.right(), w);
        }
    }

    #[test]
    fn dragging_the_divider_resizes_folds_and_opens_the_mixer() {
        let size = vec2(1920.0, 1080.0);
        let area = Rect::from_min_size(pos2(0.0, 0.0), size);
        let mut a = Arrangement::default();
        let band = |a: &Arrangement| arrange(area, size, a).band.unwrap();

        a.begin_drag(band(&a).now);
        a.drag_by(40.0, band(&a));
        a.end_drag();
        assert_eq!(arrange(area, size, &a).mixer.height(), MIXER_DEFAULT + 40.0);

        // Never past its share of the height, and no dead zone when dragging back.
        a.begin_drag(band(&a).now);
        a.drag_by(2000.0, band(&a));
        let max = band(&a).max;
        assert_eq!(arrange(area, size, &a).mixer.height(), max);
        a.drag_by(-20.0, band(&a));
        assert_eq!(arrange(area, size, &a).mixer.height(), grid(max - 20.0));
        a.end_drag();

        // Far up folds it to the meter line; down again opens it.
        a.begin_drag(band(&a).now);
        a.drag_by(-1000.0, band(&a));
        a.end_drag();
        let r = arrange(area, size, &a);
        assert!(r.mixer_folded && r.mixer.height() == METER_LINE);
        a.begin_drag(band(&a).now);
        a.drag_by(MIXER_MIN, band(&a));
        a.end_drag();
        let r = arrange(area, size, &a);
        assert!(!r.mixer_folded);
        assert!(r.mixer.height() >= MIXER_MIN);
        assert!(!a.dragging());
    }

    #[test]
    fn a_tiny_area_still_gives_sane_rects() {
        let a = Arrangement {
            prompter: true,
            lines: true,
            ..Arrangement::default()
        };
        for size in [vec2(320.0, 200.0), vec2(1000.0, 300.0), vec2(1.0, 1.0)] {
            let r = arrange(Rect::from_min_size(pos2(0.0, 0.0), size), size, &a);
            for rect in [Some(r.mixer), r.prompter, Some(r.tracks), Some(r.transport)]
                .into_iter()
                .flatten()
            {
                assert!(
                    rect.height() >= 0.0 && rect.width() >= 0.0,
                    "{size:?} {rect:?}"
                );
            }
        }
    }

    /// The studio's area in a window: the app's header and status line and the margins around the
    /// tab take 100 points (`studio_prompter_tests` measures the real one).
    fn studio_area(window: Vec2) -> Rect {
        Rect::from_min_size(pos2(16.0, 54.0), vec2(window.x - 32.0, window.y - 100.0))
    }

    /// Windows people use, at scale 1 and 1.25 (a 1280x720 at 1.25 is 1024x576 points).
    fn windows() -> Vec<Vec2> {
        let mut out = Vec::new();
        for (w, h) in [
            (640.0, 440.0),
            (900.0, 600.0),
            (1280.0, 720.0),
            (1366.0, 768.0),
            (1440.0, 900.0),
            (1920.0, 1080.0),
            (2000.0, 1020.0),
            (2560.0, 1440.0),
        ] {
            for scale in [1.0, 1.25] {
                out.push(vec2(w, h) / scale);
            }
        }
        out
    }

    #[test]
    fn the_chrome_is_what_the_tracks_region_draws() {
        // Card padding 12, heading 28, gap 8; bar 28, tools 28, overview 20, ruler 36, each + 2.
        assert_eq!(TRACKS_CHROME_TOP, 168.0);
        assert_eq!(TRACKS_CHROME_TOP_COMPACT, 164.0);
        // Scrollbar 14 and padding 12.
        assert_eq!(TRACKS_CHROME_BOTTOM, 26.0);
        assert_eq!(
            TRACKS_MIN,
            CHROME_H + super::super::timeline::TRACK_ROW_DEFAULT
        );
        const { assert!(TRACKS_AUTO_TRANSCRIPT > TRACKS_MIN) };
    }

    #[test]
    fn one_whole_track_shows_with_advanced_the_prompter_or_the_transcript() {
        let advanced = |content: f32| Arrangement {
            advanced: true,
            mixer_content_h: content,
            ..Arrangement::default()
        };
        let cases = [
            ("Advanced", advanced(384.0)),
            ("Advanced, tall cards", advanced(900.0)),
            ("Advanced, dragged tall", {
                let mut a = advanced(384.0);
                a.mixer_advanced_h = Some(2000.0);
                a
            }),
            (
                "prompter",
                Arrangement {
                    prompter: true,
                    ..Arrangement::default()
                },
            ),
            (
                "prompter, dragged tall",
                Arrangement {
                    prompter: true,
                    prompter_height: 2000.0,
                    ..Arrangement::default()
                },
            ),
            (
                "prompter in Advanced",
                Arrangement {
                    prompter: true,
                    ..advanced(900.0)
                },
            ),
            (
                "transcript",
                Arrangement {
                    transcript: true,
                    transcript_drawer: true,
                    ..Arrangement::default()
                },
            ),
            (
                "transcript in Advanced",
                Arrangement {
                    transcript: true,
                    transcript_drawer: true,
                    ..advanced(900.0)
                },
            ),
            (
                "transcript with paused banners",
                Arrangement {
                    transcript: true,
                    transcript_drawer: true,
                    transport_rows: 1,
                    ..advanced(384.0)
                },
            ),
        ];
        for window in windows() {
            let area = studio_area(window);
            let bp = Breakpoint::of(window);
            for (name, a) in &cases {
                let r = arrange(area, window, a);
                let at = format!("{window:?} {bp:?} {name}");
                assert!(area.expand(0.01).contains_rect(r.tracks), "{at}");
                if bp == Breakpoint::Compact {
                    // The mixer is a meter line; only the prompter can give way.
                    let (_, _, room) = band_room(area, true, a.transport_rows);
                    let below_line = room - METER_LINE - GAP;
                    if let Some(p) = r.prompter {
                        assert!(
                            r.tracks.height() >= TRACKS_MIN_COMPACT - 0.5
                                || p.height() <= PROMPTER_COMPACT_MIN + 0.5,
                            "{at}: {p:?} {:?}",
                            r.tracks
                        );
                    } else {
                        assert!(r.tracks.height() >= below_line - 0.5, "{at}");
                    }
                    continue;
                }
                if a.transcript && !r.tracks_shown {
                    // No room below: the transcript took the tracks' place, it did not squeeze
                    // them away. Not in a window of 1280x720 points or more.
                    assert_eq!(r.transcript, Some(r.tracks), "{at}");
                    assert!(
                        window.y < 720.0 || window.x < 1280.0 || a.transport_rows > 0,
                        "{at}: swapped"
                    );
                    continue;
                }
                assert!(r.tracks_shown, "{at}");
                assert!(
                    r.tracks.height() >= TRACKS_MIN - 0.5,
                    "{at}: tracks {} < {TRACKS_MIN}",
                    r.tracks.height()
                );
                if let Some(p) = r.prompter {
                    assert!(p.height() > 0.0, "{at}: prompter");
                }
                if a.transcript && a.transport_rows == 0 && window.y >= 720.0 && window.x >= 1280.0
                {
                    let tr = r.transcript.expect("docked below the tracks");
                    assert!(tr.height() >= TRANSCRIPT_MIN - 0.5, "{at}");
                    assert!(tr.top() >= r.tracks.bottom() + GAP - 0.5, "{at}");
                }
            }
        }
        // In 1280x720 the transcript docks below one whole track, with the mixer open.
        let window = vec2(1280.0, 720.0);
        let r = arrange(studio_area(window), window, &cases[6].1);
        assert!(r.tracks_shown && r.transcript.is_some() && !r.mixer_folded);
    }

    #[test]
    fn the_transcript_sits_below_the_tracks_when_there_is_room() {
        let auto = Arrangement {
            transcript: true,
            ..Arrangement::default()
        };
        for (w, h, bp) in SIZES {
            let size = vec2(w, h);
            let area = Rect::from_min_size(pos2(0.0, 0.0), size);
            let r = arrange(area, size, &auto);
            tidy(size, &r);
            if matches!(bp, Breakpoint::Wide | Breakpoint::Large) {
                let tr = r.transcript.expect("transcript auto-docks on wide screens");
                assert!(tr.top() >= r.tracks.bottom() + GAP - 0.5);
                assert!(tr.bottom() <= r.transport.top() - GAP + 0.5);
                assert_eq!(tr.left(), r.tracks.left());
                assert_eq!(tr.right(), r.tracks.right());
            } else if bp == Breakpoint::Compact {
                assert!(
                    r.transcript.is_none(),
                    "{w}x{h} leaves full tracks height until toggled"
                );
            }
        }
        let toggled = Arrangement {
            transcript: true,
            transcript_drawer: true,
            ..Arrangement::default()
        };
        for (w, h, bp) in SIZES {
            let size = vec2(w, h);
            let area = Rect::from_min_size(pos2(0.0, 0.0), size);
            let r = arrange(area, size, &toggled);
            tidy(size, &r);
            if bp == Breakpoint::Compact {
                assert!(
                    r.transcript.is_none() && r.tracks_shown,
                    "compact stays on Tracks by default until switched"
                );
            } else {
                let tr = r.transcript.expect("toggled transcript fits below tracks");
                assert!(tr.top() >= r.tracks.bottom() + GAP - 0.5);
                assert!(tr.bottom() <= r.transport.top() - GAP + 0.5);
                assert_eq!(tr.left(), r.tracks.left());
                assert_eq!(tr.right(), r.tracks.right());
            }
        }
        // Compact replaces Tracks with Transcript rather than splitting vertical height.
        let compact_switched = Arrangement {
            transcript: true,
            compact_transcript: true,
            ..Arrangement::default()
        };
        let size = vec2(640.0, 440.0);
        let r = arrange(
            Rect::from_min_size(pos2(0.0, 0.0), size),
            size,
            &compact_switched,
        );
        tidy(size, &r);
        assert!(!r.tracks_shown);
        assert_eq!(r.transcript, Some(r.tracks));
        // Compact with prompter open keeps TRACKS_MIN without squeezing below it.
        let compact_prompter = Arrangement {
            transcript: true,
            compact_transcript: true,
            prompter: true,
            ..Arrangement::default()
        };
        let r = arrange(
            Rect::from_min_size(pos2(0.0, 0.0), size),
            size,
            &compact_prompter,
        );
        tidy(size, &r);
        assert!(!r.tracks_shown);
        assert_eq!(r.transcript, Some(r.tracks));
    }

    #[test]
    fn transport_banner_rows_reserve_space_above_transport_without_overlap() {
        for (w, h, _) in SIZES {
            let size = vec2(w, h);
            let area = Rect::from_min_size(pos2(0.0, 0.0), size);
            for rows in [1, 2] {
                let a = Arrangement {
                    lines: true,
                    lines_drawer: true,
                    transcript: true,
                    transport_rows: rows,
                    ..Arrangement::default()
                };
                let r = arrange(area, size, &a);
                tidy(size, &r);
                let b = r.transport_banners.expect("banner rect reserved");
                assert!(r.tracks.bottom() <= b.top() - GAP + 0.5);
                if let Some(tr) = r.transcript {
                    assert!(tr.bottom() <= b.top() - GAP + 0.5);
                }
                if let Some(l) = r.lines {
                    assert!(l.bottom() <= b.top() - GAP + 0.5);
                }
            }
        }
    }

    #[test]
    fn advanced_mode_uses_content_height_up_to_sixty_percent_and_remembers_separately() {
        let windows = [
            vec2(1280.0, 720.0),
            vec2(1920.0, 1080.0),
            vec2(2000.0, 1020.0),
            vec2(2560.0, 1440.0),
        ];
        for size in windows {
            let area = Rect::from_min_size(pos2(0.0, 0.0), size);
            let simple = Arrangement {
                advanced: false,
                mixer_content_h: 384.0,
                ..Arrangement::default()
            };
            let r_simple = arrange(area, size, &simple);
            tidy(size, &r_simple);
            assert_eq!(r_simple.mixer.height(), MIXER_DEFAULT, "{size:?} Simple");

            let adv = Arrangement {
                advanced: true,
                mixer_content_h: 384.0,
                ..Arrangement::default()
            };
            let r_adv = arrange(area, size, &adv);
            tidy(size, &r_adv);
            // The content height, unless one whole track would not fit then (F1).
            let (_, _, room) = band_room(area, false, 0);
            let by_room = grid(room - GAP - TRACKS_MIN);
            assert!(
                r_adv.mixer.height() >= 384.0_f32.min(by_room),
                "{size:?}: Advanced got {}",
                r_adv.mixer.height()
            );
            assert!(
                r_adv.mixer.height() <= size.y * MIXER_ADVANCED_SHARE + 0.5,
                "{size:?}: Advanced exceeded 60%: {}",
                r_adv.mixer.height()
            );
            assert!(
                r_adv.tracks.height() >= TRACKS_MIN - 0.5,
                "{size:?}: tracks kept min height"
            );

            // Huge content height is capped at 60 % while tracks still keep TRACKS_MIN.
            let huge = Arrangement {
                advanced: true,
                mixer_content_h: 900.0,
                ..Arrangement::default()
            };
            let r_huge = arrange(area, size, &huge);
            tidy(size, &r_huge);
            assert!(
                r_huge.mixer.height() <= size.y * MIXER_ADVANCED_SHARE + 0.5,
                "{size:?}: capped at 60%"
            );
        }

        // Dragging in Simple and Advanced remembers each height independently, and fit resets only
        // the active mode.
        let size = vec2(2000.0, 1020.0);
        let area = Rect::from_min_size(pos2(0.0, 0.0), size);
        let mut a = Arrangement {
            advanced: false,
            mixer_content_h: 384.0,
            ..Arrangement::default()
        };
        let b = arrange(area, size, &a).band.unwrap();
        a.begin_drag(b.now);
        a.drag_by(-32.0, b);
        a.end_drag();
        assert_eq!(arrange(area, size, &a).mixer.height(), MIXER_DEFAULT - 32.0);

        a.advanced = true;
        assert_eq!(
            arrange(area, size, &a).mixer.height(),
            384.0,
            "switching to Advanced uses content height until dragged"
        );
        let b_adv = arrange(area, size, &a).band.unwrap();
        a.begin_drag(b_adv.now);
        a.drag_by(80.0, b_adv);
        a.end_drag();
        assert_eq!(arrange(area, size, &a).mixer.height(), 464.0);

        a.advanced = false;
        assert_eq!(
            arrange(area, size, &a).mixer.height(),
            MIXER_DEFAULT - 32.0,
            "Simple kept its own height"
        );
        a.advanced = true;
        assert_eq!(
            arrange(area, size, &a).mixer.height(),
            464.0,
            "Advanced kept its own height"
        );

        let b_fit = arrange(area, size, &a).band.unwrap();
        a.fit_band_to_content(b_fit);
        assert_eq!(arrange(area, size, &a).mixer.height(), 384.0);
        a.advanced = false;
        assert_eq!(
            arrange(area, size, &a).mixer.height(),
            MIXER_DEFAULT - 32.0,
            "fitting Advanced did not overwrite Simple"
        );
    }

    /// The pad row (soundboard.md F3, D17.38): right over the transport (and its rows), its
    /// height from the tracks and never from the mixer or the prompter, slim in a compact window,
    /// and away when the tracks would lose their last whole track.
    #[test]
    fn the_pad_row_takes_from_the_tracks_never_from_the_mixer() {
        for (w, h, bp) in SIZES {
            let size = vec2(w, h);
            let area = Rect::from_min_size(pos2(0.0, 0.0), size);
            for advanced in [false, true] {
                for prompter in [false, true] {
                    for rows in [0, 1] {
                        let off = Arrangement {
                            advanced,
                            prompter,
                            transport_rows: rows,
                            mixer_content_h: 384.0,
                            ..Arrangement::default()
                        };
                        let on = Arrangement {
                            pad_row: true,
                            ..off
                        };
                        let (a, b) = (arrange(area, size, &off), arrange(area, size, &on));
                        let what = format!("{size:?} advanced {advanced} prompter {prompter}");
                        assert_eq!(a.pad_row, None, "{what}: off is off");
                        assert_eq!(a.mixer, b.mixer, "{what}: the mixer keeps its height");
                        assert_eq!(a.prompter, b.prompter, "{what}: so does the prompter");
                        assert_eq!(a.transport, b.transport, "{what}");
                        tidy(size, &b);
                        let Some(p) = b.pad_row else {
                            assert!(b.pad_row_no_room, "{what}: no row and no reason");
                            assert_eq!(a.tracks, b.tracks, "{what}: no room, nothing taken");
                            continue;
                        };
                        assert!(!b.pad_row_no_room);
                        assert_eq!(
                            b.pad_row_slim,
                            bp == Breakpoint::Compact || p.height() < PAD_ROW
                        );
                        let above = b.transport_banners.unwrap_or(b.transport).top();
                        assert_eq!(p.bottom(), above - GAP, "{what}: right over the transport");
                        assert_eq!(p.width(), area.width());
                        let lowest = [Some(b.tracks), b.transcript, b.lines]
                            .into_iter()
                            .flatten()
                            .map(|r| r.bottom())
                            .fold(0.0, f32::max);
                        assert!(lowest <= p.top() - GAP + 0.5, "{what}: under the tracks");
                        if b.tracks_shown {
                            assert!(
                                b.tracks.height() >= pad_row_keep(bp) - 0.5,
                                "{what}: one whole track stays ({})",
                                b.tracks.height()
                            );
                        }
                    }
                }
            }
        }
        // The usual windows have room for it in Simple; a compact one as soon as it is a little
        // higher than the smallest.
        for (w, h, _) in [
            (640.0, 520.0, ()),
            (1280.0, 720.0, ()),
            (1920.0, 1080.0, ()),
        ] {
            let a = Arrangement {
                pad_row: true,
                ..Arrangement::default()
            };
            let r = regions_with(vec2(w, h), &a);
            assert!(r.pad_row.is_some(), "{w}x{h}");
        }
    }

    fn regions_with(size: Vec2, a: &Arrangement) -> Regions {
        arrange(Rect::from_min_size(pos2(0.0, 0.0), size), size, a)
    }
}
