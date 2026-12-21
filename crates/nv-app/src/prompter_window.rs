//! The teleprompter's reading face, shared by the tab and its own window, and that window
//! (S12 and S13 display, S15; D17.19, D17.29; research 05, 3.5 and 7).
//!
//! * The reading face ([`paint_reading`]): the current sentence large and centred in the upper
//!   third, the previous line dimmed above and the next lines below, the line's notes small and
//!   slanted, and a `[pause]` after the line as an outlined mark. D17.19: while a take is
//!   recorded the sentence shows first, then its words are marked one by one: read words in
//!   `text_dim`, the current word half-bold with a 3 px accent underline (colour is never the only
//!   sign), the words to come in `text`.
//! * The word: the service does not send each word (`StudioPrompterChanged` is "not sent per
//!   word"), so in Manual and Fixed speed the window moves the word at the set pace from the time
//!   the line has been recorded ([`tick`]); in Follow voice it shows the word the service reports.
//!   Line transitions, `[pause]` waiting (`waiting_for_manual_pause`), and `voice_active` come
//!   from the service via `Event::StudioPrompterChanged`.
//! * A line change fades in over 120 ms, or at once with "Reduce motion".
//! * The own window ([`show`]): an egui viewport titled [`TITLE`], black and opaque, fullscreen
//!   (F11), mirrored horizontally and vertically for prompter glass, its own text size, and the
//!   same keys as the tab. Closing it returns the prompter to the tab. It draws on input and on the
//!   service's events, and on a timer only while a take is recorded (D17.13).
//!
//! Mirroring: egui transforms layers only by a uniform scale, so mirrored text is tessellated here
//! and its vertices flipped.

use crate::filebrowser::FileBrowser;
use crate::icons::Icon;
use crate::look::{self, Palette, RADIUS_SM};
use crate::look_pro::{self, Weight, size, space};
use crate::studio::keymap::{self, Command};
use crate::studio::{LIVE_INTERVAL, StudioAction, StudioView};
use crate::widgets;
use eframe::egui::epaint::{Mesh, Tessellator, TextShape};
use eframe::egui::text::{CCursor, LayoutJob, TextFormat};
use eframe::egui::{
    self, Align, Color32, Context, CornerRadius, Galley, Key, Layout, Pos2, Rect, Response, Role,
    Sense, Shape, Stroke, StrokeKind, Ui, UiBuilder, ViewportBuilder, ViewportClass,
    ViewportCommand, ViewportId, WidgetInfo, pos2, vec2,
};
use nv_ipc::{PrompterMode, StudioScriptLine, StudioScriptSegment, StudioTransportState};
use nv_keys::StudioState;
use nv_look::ButtonRole;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

/// The window's title; window rules match it (research 05, 3.5).
pub const TITLE: &str = "Voice Prompter";
/// The window's background: black, never see-through (research 05, 7.5).
pub const BACKGROUND: Color32 = Color32::BLACK;
/// The window's size when it opens.
const WINDOW_SIZE: [f32; 2] = [960.0, 540.0];
/// Its smallest size.
const WINDOW_MIN: [f32; 2] = [480.0, 270.0];
/// The size the window takes when it is drawn inside the main window (a backend without
/// viewports, and the tests).
const EMBEDDED: egui::Vec2 = vec2(880.0, 495.0);

/// The current line's text size in the tab: default and range, in points (research 05, 7.5).
pub const TAB_SIZE: (f32, f32, f32) = (36.0, 24.0, 96.0);
/// The same in the own window.
pub const WINDOW_TEXT: (f32, f32, f32) = (72.0, 24.0, 160.0);
/// One step of the text size.
const SIZE_STEP: f32 = 4.0;
/// The speed range and step the service takes, in words per minute (nv-script `MIN_WPM`,
/// `MAX_WPM`, `WPM_STEP`).
pub const WPM: (u16, u16, u16) = (90, 220, 10);
/// The pace before one is set.
const DEFAULT_WPM: u16 = 150;
/// The sentence shows on its own this long before its words are marked (D17.19), in seconds.
const LEAD_IN: f64 = 0.5;
/// The fade of a line change (research 05, 7.5), in seconds.
const FADE: f32 = 0.12;
/// Line spacing (research 05, 7.5).
const LINE_SPACING: f32 = 1.35;
/// The widest row in characters, in the tab and in the window (research 05, 7.5).
pub const MAX_CHARS_TAB: f32 = 70.0;
/// See [`MAX_CHARS_TAB`].
pub const MAX_CHARS_WINDOW: f32 = 40.0;

/// The teleprompter's state in this window only: text sizes, the own window, mirroring, motion,
/// the options and the file browser, and how far the current line has been read.
pub struct PrompterUi {
    /// The current line's text size in the tab, in points.
    pub tab_size: f32,
    /// The current line's text size in the own window, in points.
    pub window_size: f32,
    /// The own window is open (S15).
    pub window: bool,
    /// The own window fills its screen.
    pub fullscreen: bool,
    /// What the window was last told about fullscreen.
    sent_fullscreen: bool,
    /// Mirrored left to right, for prompter glass.
    pub mirror_h: bool,
    /// Mirrored top to bottom, for a screen that lies upside down.
    pub mirror_v: bool,
    /// Line changes at once, without the fade.
    pub reduce_motion: bool,
    /// The options take the reading area's place in the tab.
    pub options: bool,
    /// The next script loads with one line per row, without sentence splitting.
    pub one_line_per_row: bool,
    /// The tip about Follow voice under the text was closed (kept while the app runs).
    pub tip_closed: bool,
    /// "Load script…", while it is open.
    browser: Option<Box<FileBrowser>>,
    /// The folder the last script came from.
    last_dir: Option<PathBuf>,
    /// How far the current line has been recorded.
    progress: Progress,
    /// The line change fade.
    fade: Fade,
    /// The font atlas size mirrored text was last tessellated with.
    atlas: [usize; 2],
}

impl Default for PrompterUi {
    fn default() -> Self {
        PrompterUi {
            tab_size: TAB_SIZE.0,
            window_size: WINDOW_TEXT.0,
            window: false,
            fullscreen: false,
            sent_fullscreen: false,
            mirror_h: false,
            mirror_v: false,
            reduce_motion: false,
            options: false,
            one_line_per_row: false,
            tip_closed: false,
            browser: None,
            last_dir: None,
            progress: Progress::default(),
            fade: Fade::default(),
            atlas: [0, 0],
        }
    }
}

impl Clone for PrompterUi {
    /// Everything but an open file browser.
    fn clone(&self) -> Self {
        PrompterUi {
            browser: None,
            last_dir: self.last_dir.clone(),
            ..*self
        }
    }
}

impl fmt::Debug for PrompterUi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PrompterUi")
            .field("tab_size", &self.tab_size)
            .field("window_size", &self.window_size)
            .field("window", &self.window)
            .field("fullscreen", &self.fullscreen)
            .field("mirror", &(self.mirror_h, self.mirror_v))
            .field("reduce_motion", &self.reduce_motion)
            .field("options", &self.options)
            .field("browsing", &self.browser.is_some())
            .finish_non_exhaustive()
    }
}

impl PrompterUi {
    /// What is kept when the service goes away: the choices, not the window or the browser.
    pub fn after_loss(&mut self) -> PrompterUi {
        PrompterUi {
            window: false,
            fullscreen: false,
            browser: None,
            progress: Progress::default(),
            ..self.clone()
        }
    }

    /// "Load script…" is open.
    #[cfg(test)]
    pub fn browsing(&self) -> bool {
        self.browser.is_some()
    }

    /// Opens "Load script…" in `start` (the last folder, the script's folder or home when
    /// `None`).
    pub fn open_browser(
        &mut self,
        start: Option<PathBuf>,
        script: Option<&PathBuf>,
        pal: &Palette,
    ) {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|h| h.is_absolute());
        let start = [
            start,
            self.last_dir.clone(),
            script.and_then(|p| p.parent().map(PathBuf::from)),
            home,
        ]
        .into_iter()
        .flatten()
        .find(|d| d.is_absolute() && d.is_dir())
        .unwrap_or_else(|| PathBuf::from("/"));
        let b = FileBrowser::new(crate::filebrowser::Mode::Open, start, *pal)
            .title("Load script")
            .filter(&["txt", "md"]);
        self.browser = Some(Box::new(b));
    }

    /// The open file browser, for the tab to draw.
    pub fn browser_mut(&mut self) -> Option<&mut FileBrowser> {
        self.browser.as_deref_mut()
    }

    /// Closes the file browser; with a path, remembers its folder.
    pub fn close_browser(&mut self, chosen: Option<&std::path::Path>) {
        self.browser = None;
        if let Some(dir) = chosen.and_then(std::path::Path::parent) {
            self.last_dir = Some(dir.to_path_buf());
        }
    }
}

/// How long the current line (and take) has been recorded, in seconds of recording.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Progress {
    /// The line and take this counts for.
    key: Option<(usize, u32)>,
    /// Seconds recorded on it.
    secs: f64,
    /// The egui time of the last tick while recording.
    last: Option<f64>,
    /// A take was open at the last tick.
    live: bool,
}

/// The line change fade: which line it is for, and which way the animation runs.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Fade {
    key: Option<(usize, u32)>,
    target: bool,
}

// ---------------------------------------------------------------------------------------------
// What is shown
// ---------------------------------------------------------------------------------------------

/// The current line and take, when a line is current.
fn key(view: &StudioView) -> Option<(usize, u32)> {
    let s = view.script.as_ref()?;
    let i = view.prompter.line_index;
    (i < s.lines.len()).then_some((i, view.prompter.current_take_no))
}

/// The pace the words move at, in words per minute: the learned one in Follow voice, else the set
/// one.
pub fn pace(view: &StudioView) -> u16 {
    let p = &view.prompter;
    let set = if p.wpm == 0 { DEFAULT_WPM } else { p.wpm };
    match (p.mode, p.learned_wpm) {
        (PrompterMode::FollowVoice, Some(w)) if w > 0 => w,
        _ => set,
    }
}

/// Moves the word on while a take is recorded (`now` is egui time). Service-driven
/// `Event::StudioPrompterChanged` handles Fixed-speed line advancement, `waiting_for_manual_pause`,
/// and `voice_active`. Call once per frame from whoever draws the prompter (calling it twice in
/// a frame changes nothing).
pub fn tick(view: &mut StudioView, now: f64) {
    let key = key(view);
    let live = view.is_live();
    let recording = view.status.state == StudioTransportState::Recording
        && !view.prompter.waiting_for_manual_pause;
    let p = &mut view.prompter_ui.progress;
    if p.key != key || (live && !p.live) {
        p.key = key;
        p.secs = 0.0;
        p.last = None;
    }
    p.live = live;
    if recording {
        if let Some(last) = p.last {
            // A long gap (the window was hidden) does not jump the word.
            p.secs += (now - last).clamp(0.0, 1.0);
        }
        p.last = Some(now);
    } else {
        p.last = None;
    }
}

/// The word marked now: while a take is open, after the sentence has shown on its own; the
/// service's word in Follow voice. `None` shows the sentence without a marked word.
pub fn shown_word(view: &StudioView) -> Option<usize> {
    if view.prompter.waiting_for_manual_pause {
        return None;
    }
    let line = view.script.as_ref()?.lines.get(view.prompter.line_index)?;
    let n = words_of(&line.text).len();
    if n == 0
        || !matches!(
            view.status.state,
            StudioTransportState::Recording | StudioTransportState::Paused
        )
    {
        return None;
    }
    if view.prompter.mode == PrompterMode::FollowVoice {
        return Some(view.prompter.word_index.min(n - 1));
    }
    let p = &view.prompter_ui.progress;
    if p.key != key(view) {
        return None;
    }
    let t = p.secs - LEAD_IN;
    if t < 0.0 {
        return None;
    }
    let i = (t * f64::from(pace(view)) / 60.0).floor() as usize;
    Some(i.min(n - 1))
}

/// Seconds of reading left at the current pace, from the marked word on.
pub fn secs_left(view: &StudioView) -> Option<f64> {
    let s = view.script.as_ref()?;
    let i = view.prompter.line_index;
    let line = s.lines.get(i)?;
    let here = words_of(&line.text)
        .len()
        .saturating_sub(shown_word(view).unwrap_or(0));
    let later: usize = s.lines[i + 1..].iter().map(|l| l.word_count).sum();
    Some((here + later) as f64 * 60.0 / f64::from(pace(view).max(1)))
}

/// "About 4 min left" (research 05, 7.5).
pub fn left_text(secs: f64) -> String {
    if secs < 60.0 {
        "Under a minute left".to_owned()
    } else {
        format!("About {} min left", (secs / 60.0).round() as u64)
    }
}

/// "Intro, line 12 of 140, take 2": where the prompter is. `None` without a script.
pub fn position_text(view: &StudioView, with_section: bool) -> Option<String> {
    let s = view.script.as_ref()?;
    let n = s.lines.len();
    let i = view.prompter.line_index;
    let Some(line) = s.lines.get(i) else {
        return Some(if n == 0 {
            "The script has no lines".to_owned()
        } else {
            format!("End of script, {n} lines")
        });
    };
    let mut t = String::new();
    if with_section && let Some(sec) = line.section.as_deref() {
        t.push_str(sec);
        t.push_str(" \u{b7} ");
    }
    t.push_str(&format!("Line {} of {n}", i + 1));
    if view.is_live() {
        t.push_str(&format!(", take {}", view.prompter.current_take_no.max(1)));
    }
    Some(t)
}

/// The words of the current line.
fn words_of(text: &str) -> Vec<&str> {
    text.split_whitespace().collect()
}

/// What the mode does now, for the line under the reading area.
pub fn mode_text(view: &StudioView) -> String {
    let p = &view.prompter;
    if p.waiting_for_manual_pause {
        return if view.status.state == StudioTransportState::Paused {
            "Waiting at a pause. Resume or click Next line to go on.".to_owned()
        } else {
            "Waiting at a pause. Press Space or Next line to go on.".to_owned()
        };
    }
    let mut text = match p.mode {
        PrompterMode::Manual => format!("Manual, words at {} wpm", pace(view)),
        PrompterMode::FixedSpeed => format!("Fixed speed, {} wpm", pace(view)),
        PrompterMode::FollowVoice => {
            let mut base = match p.learned_wpm {
                Some(w) => {
                    format!("Follow voice comes with on-device speech. You read at {w} wpm.")
                }
                None => "Follow voice comes with on-device speech.".to_owned(),
            };
            if p.follow_on_cpu {
                base.push_str(" Runs on CPU, may lag.");
            }
            base
        }
    };
    if p.mode == PrompterMode::FollowVoice {
        match p.follow_state {
            nv_ipc::FollowState::Following => text.push_str(" \u{b7} Following"),
            nv_ipc::FollowState::Lagging => text.push_str(" \u{b7} Lagging"),
            nv_ipc::FollowState::VoiceOnly => {}
        }
    }
    if p.voice_active {
        text.push_str(" \u{b7} Voice active");
    }
    text
}

/// Status cue for `waiting_for_manual_pause`, Follow-voice status, and `voice_active` in the tab
/// head and window bar.
pub fn status_cue(ui: &mut Ui, pal: &Palette, view: &StudioView, compact: bool) {
    let paused = view.status.state == StudioTransportState::Paused;
    let font = look_pro::font(ui.ctx(), Weight::Medium, size::SMALL);
    if view.prompter.waiting_for_manual_pause {
        let shown = if paused {
            if compact {
                "Pause \u{b7} Next"
            } else {
                "Waiting at pause \u{b7} Resume / Next line"
            }
        } else if compact {
            "Pause \u{b7} Space"
        } else {
            "Waiting at pause \u{b7} Space / Next line"
        };
        let label = if paused {
            "Waiting at pause \u{b7} Resume / Next line"
        } else {
            "Waiting at pause \u{b7} Space / Next line"
        };
        status_pill(
            ui,
            pal.accent,
            pal.soft(pal.accent),
            pal.accent,
            false,
            shown,
            label,
            &font,
        );
    } else {
        if view.prompter.mode == PrompterMode::FollowVoice {
            match view.prompter.follow_state {
                nv_ipc::FollowState::Following => status_pill(
                    ui,
                    pal.text,
                    pal.soft(pal.success),
                    pal.success,
                    true,
                    "Following",
                    "Following voice on-device",
                    &font,
                ),
                nv_ipc::FollowState::Lagging => status_pill(
                    ui,
                    pal.warning,
                    pal.soft(pal.warning),
                    pal.warning,
                    true,
                    "Lagging",
                    "Lagging — runs on CPU, may lag",
                    &font,
                ),
                nv_ipc::FollowState::VoiceOnly => {}
            }
        }
        if view.prompter.voice_active {
            let shown = if compact { "Voice" } else { "Voice active" };
            status_pill(
                ui,
                pal.text,
                pal.soft(pal.success),
                pal.success,
                true,
                shown,
                "Voice active",
                &font,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn status_pill(
    ui: &mut Ui,
    fg: Color32,
    fill: Color32,
    accent: Color32,
    dot: bool,
    shown: &str,
    label: &str,
    font: &egui::FontId,
) {
    let galley = ui
        .painter()
        .layout_no_wrap(shown.to_owned(), font.clone(), fg);
    let dot_w = if dot { 10.0 } else { 0.0 };
    let pad_x = space::SM;
    let w = pad_x * 2.0 + dot_w + galley.size().x;
    let h = (galley.size().y + 6.0).max(22.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter().rect(
            rect,
            CornerRadius::same(RADIUS_SM),
            fill,
            Stroke::new(1.0, accent.gamma_multiply(0.65)),
            StrokeKind::Inside,
        );
        let mut x = rect.left() + pad_x;
        if dot {
            ui.painter()
                .circle_filled(pos2(x + 3.5, rect.center().y), 3.5, accent);
            x += dot_w;
        }
        ui.painter()
            .galley(pos2(x, rect.center().y - galley.size().y / 2.0), galley, fg);
    }
    resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, label));
}

// ---------------------------------------------------------------------------------------------
// The reading face
// ---------------------------------------------------------------------------------------------

/// How the reading face is drawn.
#[derive(Clone, Copy, Debug)]
pub struct Face {
    /// The current line's text size.
    pub size: f32,
    /// The previous and next lines' text size.
    pub side: f32,
    /// The widest row, in characters.
    pub max_chars: f32,
    /// Mirrored left to right.
    pub mirror_h: bool,
    /// Mirrored top to bottom.
    pub mirror_v: bool,
    /// Two thin lines mark the reading lane (the window).
    pub lane: bool,
}

/// What is painted, before it is placed on screen (or mirrored).
enum Ink {
    Text(Pos2, Arc<Galley>),
    Outline(Rect, Color32),
    Line(Rect, Color32),
}

/// One line's text in one font and colour, wrapped to `width`, centred.
fn plain(ui: &Ui, text: &str, font: egui::FontId, colour: Color32, width: f32) -> Arc<Galley> {
    let mut job = LayoutJob::default();
    let size = font.size;
    job.append(
        text,
        0.0,
        TextFormat {
            font_id: font,
            color: colour,
            line_height: Some(size * LINE_SPACING),
            ..TextFormat::default()
        },
    );
    job.wrap.max_width = width;
    job.halign = Align::Center;
    ui.painter().layout_job(job)
}

/// Formats a timed pause duration cleanly (`1.5s`, `2s`).
fn format_pause_secs(secs: f32) -> String {
    if (secs - secs.round()).abs() < 0.05 {
        format!("{}s", secs.round() as u32)
    } else {
        format!("{secs:.1}s")
    }
}

/// A leading space too small to see that keeps egui from merging neighbouring sections of the
/// same format. Merged sections are kerned across the join, unmerged ones are not, so a word that
/// changed colour (read, marked, upcoming) used to change the width of its row by a pixel or two,
/// and every word after it moved. With one section per word and space in every state the layout
/// is the same whatever is marked.
const NO_MERGE: f32 = 1e-6;

/// Laid-out current line plus char ranges of the marked word and inline pause badges.
pub(crate) struct CurrentGalley {
    pub(crate) galley: Arc<Galley>,
    pub(crate) marked: Option<(usize, usize, String)>,
    pub(crate) pause_badges: Vec<(usize, usize, String)>,
}

/// The current line with its words marked (`word`), inline segments (`Text`, `Emphasis`,
/// `BreathPause`, `TimedPause`), the char range of the marked word, and char ranges of inline
/// pause badges for screen readers.
pub(crate) fn current_galley(
    ui: &Ui,
    pal: &Palette,
    line: &StudioScriptLine,
    word: Option<usize>,
    size: f32,
    width: f32,
    alpha: f32,
) -> CurrentGalley {
    let ctx = ui.ctx();
    let regular = look_pro::font(ctx, Weight::Medium, size);
    let bold = look_pro::font(ctx, Weight::SemiBold, size);
    let badge_font = look_pro::font(ctx, Weight::SemiBold, (size * 0.62).max(size::SMALL));
    let fmt = |font: &egui::FontId, colour: Color32, italics: bool, underline: Stroke| TextFormat {
        font_id: font.clone(),
        color: colour.gamma_multiply(alpha),
        italics,
        line_height: Some(size * LINE_SPACING),
        underline,
        ..TextFormat::default()
    };
    let badge_fmt = |colour: Color32| TextFormat {
        font_id: badge_font.clone(),
        color: colour.gamma_multiply(alpha),
        background: pal.soft(pal.accent).gamma_multiply(alpha),
        valign: Align::Center,
        ..TextFormat::default()
    };
    let mut job = LayoutJob::default();
    let mut marked = None;
    let mut pause_badges = Vec::new();
    let mut chars = 0usize;
    let mut word_idx = 0usize;
    let mut has_token = false;
    let mut prev_was_emphasis = false;

    let has_inline_text = line.segments.iter().any(|s| {
        matches!(
            s,
            StudioScriptSegment::Text { .. } | StudioScriptSegment::Emphasis { .. }
        )
    });
    let fallback = (!has_inline_text && !line.text.is_empty()).then(|| StudioScriptSegment::Text {
        text: line.text.clone(),
    });
    let segments = fallback.iter().chain(line.segments.iter());

    for seg in segments {
        match seg {
            StudioScriptSegment::Text { text } | StudioScriptSegment::Emphasis { text } => {
                let emphasized = matches!(seg, StudioScriptSegment::Emphasis { .. });
                let attach_leading = !emphasized
                    && prev_was_emphasis
                    && text.starts_with([',', '.', '!', '?', ';', ':', ')', '\'', '\u{2019}']);
                for (wi, w) in words_of(text).into_iter().enumerate() {
                    if has_token && !(wi == 0 && attach_leading) {
                        job.append(" ", NO_MERGE, fmt(&regular, pal.text, false, Stroke::NONE));
                        chars += 1;
                    }
                    has_token = true;
                    let f = match word {
                        Some(at) if word_idx < at => {
                            let font = if emphasized { &bold } else { &regular };
                            fmt(font, pal.text_dim, emphasized, Stroke::NONE)
                        }
                        Some(at) if word_idx == at => {
                            marked = Some((chars, chars + w.chars().count(), w.to_owned()));
                            // The same font as before and after (only the colour and the
                            // underline say "now"): a heavier weight is wider, which moved
                            // the row and could wrap the line anew mid-read.
                            let font = if emphasized { &bold } else { &regular };
                            fmt(font, pal.text, emphasized, Stroke::new(3.0, pal.accent))
                        }
                        _ => {
                            if emphasized {
                                fmt(&bold, pal.accent, true, Stroke::NONE)
                            } else {
                                fmt(&regular, pal.text, false, Stroke::NONE)
                            }
                        }
                    };
                    job.append(w, NO_MERGE, f);
                    chars += w.chars().count();
                    word_idx += 1;
                }
                prev_was_emphasis = emphasized;
            }
            StudioScriptSegment::BreathPause => {
                prev_was_emphasis = false;
                if has_token {
                    job.append(" ", NO_MERGE, fmt(&regular, pal.text, false, Stroke::NONE));
                    chars += 1;
                }
                has_token = true;
                let badge = " // ";
                let start = chars;
                job.append(badge, 0.0, badge_fmt(pal.text_dim));
                chars += badge.chars().count();
                pause_badges.push((start, chars, "Breath pause //".to_owned()));
            }
            StudioScriptSegment::TimedPause { secs } => {
                prev_was_emphasis = false;
                if has_token {
                    job.append(" ", NO_MERGE, fmt(&regular, pal.text, false, Stroke::NONE));
                    chars += 1;
                }
                has_token = true;
                let dur = format_pause_secs(*secs);
                let badge = format!(" {dur} ");
                let start = chars;
                job.append(&badge, 0.0, badge_fmt(pal.accent));
                chars += badge.chars().count();
                pause_badges.push((start, chars, format!("Pause {dur}")));
            }
            StudioScriptSegment::Direction { .. } => {}
        }
    }
    job.wrap.max_width = width;
    job.halign = Align::Center;
    CurrentGalley {
        galley: ui.painter().layout_job(job),
        marked,
        pause_badges,
    }
}

/// The fade of the current line: 1 when it is fully there. Flips direction on each line change;
/// "Reduce motion" skips it (the line is there at once).
fn fade(ui: &Ui, view: &mut StudioView, salt: &str) -> f32 {
    let key = key(view);
    let f = &mut view.prompter_ui.fade;
    if f.key != key {
        if f.key.is_some() {
            f.target = !f.target;
        }
        f.key = key;
    }
    if view.prompter_ui.reduce_motion {
        return 1.0;
    }
    let target = f.target;
    let t =
        ui.ctx()
            .animate_bool_with_time(egui::Id::unique(("nv-prompter-fade", salt)), target, FADE);
    if target { t } else { 1.0 - t }
}

/// Paints the reading face into `rect`: the lines around the current one, its notes and pause,
/// and accessible nodes for the sentence and the marked word. `salt` keeps the tab's and the
/// window's nodes apart.
pub fn paint_reading(
    ui: &mut Ui,
    rect: Rect,
    view: &mut StudioView,
    pal: &Palette,
    face: &Face,
    salt: &str,
) {
    let alpha = fade(ui, view, salt);
    let word = shown_word(view);
    let Some(script) = view.script.as_ref() else {
        return;
    };
    let i = view.prompter.line_index;
    let pad = space::LG;
    let inner = rect.shrink2(vec2(pad, (rect.height() * 0.08).min(space::SM)));
    if inner.width() <= 0.0 || inner.height() <= 0.0 {
        return;
    }
    let width = |sz: f32| inner.width().min(face.max_chars * sz * 0.52);
    let cx = inner.center().x;
    let place = |g: &Arc<Galley>, top: f32| pos2(cx - g.rect.center().x, top - g.rect.top());
    let mut inks = Vec::new();

    let Some(line) = script.lines.get(i) else {
        // The end: the last line dimmed, and what now.
        let g = plain(
            ui,
            "End of script",
            look_pro::font(ui.ctx(), Weight::Medium, face.size),
            pal.text_dim,
            width(face.size),
        );
        let top = inner.top() + inner.height() * 0.36 - g.rect.height() / 2.0;
        let top = top.max(inner.top());
        let at = place(&g, top);
        let r = Rect::from_min_size(at + g.rect.min.to_vec2(), g.rect.size());
        inks.push(Ink::Text(at, g));
        emit(ui, rect, inks, face, &mut view.prompter_ui.atlas);
        let id = ui.scope_id().with((salt, "end"));
        ui.interact(r, id, Sense::hover())
            .widget_info(|| WidgetInfo::labeled(Role::Label, true, "End of script"));
        return;
    };

    let CurrentGalley {
        galley: cur,
        marked,
        pause_badges,
    } = current_galley(ui, pal, line, word, face.size, width(face.size), alpha);
    let side_font = look_pro::font(ui.ctx(), Weight::Regular, face.side);
    let gap = face.side * 0.5;
    let prev = i.checked_sub(1).and_then(|p| script.lines.get(p)).map(|l| {
        plain(
            ui,
            &l.text,
            side_font.clone(),
            pal.text_faint,
            width(face.side),
        )
    });

    // The current line's centre sits in the upper third (research 05, 7.5), with room for the
    // line before it when there is any.
    let mut top = inner.top() + inner.height() * 0.36 - cur.rect.height() / 2.0;
    let mut prev_at = None;
    if let Some(p) = &prev {
        let above = top - gap - p.rect.height();
        if above >= inner.top() {
            prev_at = Some(above);
        }
    }
    top = top.max(inner.top());
    if let (Some(p), Some(y)) = (prev, prev_at) {
        inks.push(Ink::Text(place(&p, y), p));
    }
    let cur_at = place(&cur, top);
    let cur_rect = Rect::from_min_size(cur_at + cur.rect.min.to_vec2(), cur.rect.size());
    let word_rect = marked.as_ref().map(|(a, b, _)| {
        let r0 = cur.pos_from_cursor(CCursor::new(*a));
        let r1 = cur.pos_from_cursor(CCursor::new(*b));
        Rect::from_two_pos(r0.left_top(), r1.right_bottom()).translate(cur_at.to_vec2())
    });
    if face.lane {
        let x = (inner.left(), inner.right());
        for y in [top - gap * 0.5, cur_rect.bottom() + gap * 0.5] {
            inks.push(Ink::Line(
                Rect::from_x_y_ranges(x.0..=x.1, y..=y + 1.0),
                pal.hairline,
            ));
        }
    }
    let mut y = cur_rect.bottom() + gap;
    inks.push(Ink::Text(cur_at, cur.clone()));
    // Notes, stage directions and pause marks, for a screen reader too.
    let mut marks: Vec<(Rect, String)> = Vec::new();
    for (a, b, label) in pause_badges {
        let r0 = cur.pos_from_cursor(CCursor::new(a));
        let r1 = cur.pos_from_cursor(CCursor::new(b));
        let r = Rect::from_two_pos(r0.left_top(), r1.right_bottom()).translate(cur_at.to_vec2());
        marks.push((r, label));
    }
    let on_screen =
        |g: &Arc<Galley>, at: Pos2| Rect::from_min_size(at + g.rect.min.to_vec2(), g.rect.size());

    // Stage directions (`> ...`) from segments, deduplicated against `line.notes`.
    let note_size = (face.side * 0.6).max(size::SMALL);
    for seg in &line.segments {
        let StudioScriptSegment::Direction { text: dir } = seg else {
            continue;
        };
        if line
            .notes
            .iter()
            .any(|n| n.trim().eq_ignore_ascii_case(dir.trim()))
        {
            continue;
        }
        let mut job = LayoutJob::default();
        job.append(
            "> ",
            0.0,
            TextFormat {
                font_id: look_pro::font(ui.ctx(), Weight::SemiBold, note_size),
                color: pal.accent,
                ..TextFormat::default()
            },
        );
        job.append(
            dir,
            0.0,
            TextFormat {
                font_id: look_pro::font(ui.ctx(), Weight::Regular, note_size),
                color: pal.text_dim,
                italics: true,
                ..TextFormat::default()
            },
        );
        job.wrap.max_width = width(note_size).max(inner.width() * 0.6);
        job.halign = Align::Center;
        let g = ui.painter().layout_job(job);
        if y + g.rect.height() > inner.bottom() {
            break;
        }
        let at = place(&g, y);
        marks.push((on_screen(&g, at), format!("> {dir}")));
        inks.push(Ink::Text(at, g.clone()));
        y += g.rect.height() + space::XS;
    }

    // Notes: small, slanted and dim; never read (research 05, 7.1).
    for n in &line.notes {
        let note = format!("Note: {n}");
        let mut job = LayoutJob::default();
        job.append(
            &note,
            0.0,
            TextFormat {
                font_id: look_pro::font(ui.ctx(), Weight::Regular, note_size),
                color: pal.text_dim,
                italics: true,
                ..TextFormat::default()
            },
        );
        job.wrap.max_width = width(note_size).max(inner.width() * 0.6);
        job.halign = Align::Center;
        let g = ui.painter().layout_job(job);
        if y + g.rect.height() > inner.bottom() {
            break;
        }
        let at = place(&g, y);
        marks.push((on_screen(&g, at), note));
        inks.push(Ink::Text(at, g.clone()));
        y += g.rect.height() + space::XS;
    }
    // A `[pause]` after the line: an outlined mark, not text to read.
    if line.has_manual_pause || view.prompter.waiting_for_manual_pause {
        let text = if view.prompter.waiting_for_manual_pause {
            if view.status.state == StudioTransportState::Paused {
                "Pause \u{b7} Resume or click Next line"
            } else {
                "Pause \u{b7} press Space to go on"
            }
        } else {
            "Pause after this line"
        };
        let g = plain(
            ui,
            text,
            look_pro::font(ui.ctx(), Weight::Medium, note_size),
            pal.accent,
            inner.width(),
        );
        let h = g.rect.height() + space::XS * 2.0;
        if y + h <= inner.bottom() {
            let at = place(&g, y + space::XS);
            let r = Rect::from_min_size(at + g.rect.min.to_vec2(), g.rect.size())
                .expand2(vec2(space::SM, space::XS));
            inks.push(Ink::Outline(r, pal.accent));
            marks.push((r, text.to_owned()));
            inks.push(Ink::Text(at, g));
            y += h + space::XS;
        }
    }
    // The next lines, as many as fit whole.
    for l in script.lines.iter().skip(i + 1).take(3) {
        let g = plain(
            ui,
            &l.text,
            side_font.clone(),
            pal.text_dim,
            width(face.side),
        );
        y += gap * 0.5;
        if y + g.rect.height() > inner.bottom() {
            break;
        }
        inks.push(Ink::Text(place(&g, y), g.clone()));
        y += g.rect.height();
    }

    let text = line.text.clone();
    emit(ui, rect, inks, face, &mut view.prompter_ui.atlas);

    // For a screen reader (and the tests): the sentence, and the word being read.
    let flip = flipper(rect, face.mirror_h, face.mirror_v);
    let flipped = |r: Rect| Rect::from_two_pos(flip(r.min), flip(r.max));
    let id = ui.scope_id().with((salt, "sentence"));
    ui.interact(flipped(cur_rect).intersect(rect), id, Sense::hover())
        .widget_info(|| WidgetInfo::labeled(Role::Label, true, &text));
    if let (Some(r), Some((_, _, w))) = (word_rect, marked) {
        let id = ui.scope_id().with((salt, "word"));
        ui.interact(flipped(r).intersect(rect), id, Sense::hover())
            .widget_info(|| WidgetInfo {
                current_text_value: Some(w.clone()),
                ..WidgetInfo::labeled(Role::Mark, true, "Current word")
            });
    }
    for (k, (r, t)) in marks.into_iter().enumerate() {
        let id = ui.scope_id().with((salt, "mark", k));
        ui.interact(flipped(r).intersect(rect), id, Sense::hover())
            .widget_info(|| WidgetInfo::labeled(Role::Label, true, &t));
    }
}

/// A point mirrored in `rect` as asked.
fn flipper(rect: Rect, h: bool, v: bool) -> impl Fn(Pos2) -> Pos2 {
    let c = rect.center();
    move |p: Pos2| {
        pos2(
            if h { 2.0 * c.x - p.x } else { p.x },
            if v { 2.0 * c.y - p.y } else { p.y },
        )
    }
}

/// Puts the inks on screen, mirrored as `face` says, clipped to `rect`.
fn emit(ui: &Ui, rect: Rect, inks: Vec<Ink>, face: &Face, atlas: &mut [usize; 2]) {
    let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
    let radius = CornerRadius::same(RADIUS_SM);
    let flip = flipper(rect, face.mirror_h, face.mirror_v);
    let mirrored = face.mirror_h || face.mirror_v;
    let ctx = ui.ctx();
    let mut tess = mirrored.then(|| {
        let size = ctx.fonts(|f| f.font_image_size());
        *atlas = size;
        Tessellator::new(
            ctx.pixels_per_point(),
            ctx.tessellation_options(|o| *o),
            size,
            Vec::new(),
        )
    });
    for ink in inks {
        match ink {
            Ink::Text(at, galley) => match tess.as_mut() {
                None => painter.galley(at, galley, Color32::WHITE),
                Some(t) => {
                    let mut mesh = Mesh::default();
                    t.tessellate_text(&TextShape::new(at, galley, Color32::WHITE), &mut mesh);
                    for v in &mut mesh.vertices {
                        v.pos = flip(v.pos);
                    }
                    painter.add(Shape::mesh(mesh));
                }
            },
            Ink::Outline(r, c) => {
                let r = Rect::from_two_pos(flip(r.min), flip(r.max));
                painter.rect_stroke(r, radius, Stroke::new(1.0, c), StrokeKind::Inside);
            }
            Ink::Line(r, c) => {
                let r = Rect::from_two_pos(flip(r.min), flip(r.max));
                painter.rect_filled(r, 0.0, c);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Small controls shared by the tab and the window
// ---------------------------------------------------------------------------------------------

/// A ghost button: icon and text (or the icon alone), the accessible name `label`, disabled with
/// a reason in its tooltip, and a toggled state when `on` is `Some`.
#[allow(clippy::too_many_arguments)]
pub fn button(
    ui: &mut Ui,
    pal: &Palette,
    icon: Option<Icon>,
    label: &str,
    text: bool,
    on: Option<bool>,
    enabled: bool,
    hint: Option<&str>,
) -> Response {
    let shown = (text || icon.is_none()).then_some(label);
    button_with(ui, pal, icon, shown, label, on, enabled, hint)
}

// ---------------------------------------------------------------------------------------------
// The big controls under the text (tab and window)
// ---------------------------------------------------------------------------------------------

/// The big buttons' height: easy to hit with a mouse from a reading distance.
pub const BIG: f32 = 44.0;
/// The row that holds them, with a little air above and below.
pub const CONTROLS_H: f32 = BIG + space::SM;
/// The gap between big buttons.
const BIG_GAP: f32 = space::SM;
/// Side padding inside a big button with text.
const BIG_PAD: f32 = space::MD + 2.0;
/// The drawn size of an icon or arrow in a big button.
const BIG_ICON: f32 = 18.0;

/// What a big button shows beside its text.
#[derive(Clone, Copy, PartialEq)]
enum Glyph {
    Icon(Icon),
    /// A triangle pointing left, before the text.
    Back,
    /// A triangle pointing right, after the text.
    Forward,
}

/// How loud a big button is: the one primary, the framed ones, and the quiet framed ones.
#[derive(Clone, Copy, PartialEq)]
enum Tone {
    Primary,
    Normal,
    Quiet,
}

/// One big button: where it stands is decided by its slot, not by what it says or can do now.
struct Big<'a> {
    slot: &'static str,
    glyph: Glyph,
    label: &'a str,
    /// The text is shown (otherwise the icon alone, named `label` and in the tooltip).
    text: bool,
    tone: Tone,
    /// Lit, as a toggle.
    on: bool,
    enabled: bool,
    /// The tooltip: the key, or why it does nothing now.
    hint: String,
}

/// The text of a big button.
fn big_font(ctx: &Context) -> egui::FontId {
    look_pro::font(ctx, Weight::Medium, size::TITLE)
}

/// The width of a big button with `text` (a `Glyph` and padding around it), or [`BIG`] when only
/// the icon shows.
fn big_width(ui: &Ui, text: Option<&str>) -> f32 {
    match text {
        None => BIG,
        Some(t) => {
            let w = ui
                .painter()
                .layout_no_wrap(t.to_owned(), big_font(ui.ctx()), Color32::PLACEHOLDER)
                .size()
                .x;
            BIG_PAD * 2.0 + BIG_ICON + space::SM + w
        }
    }
}

/// Draws `b` in `rect`.
fn big_button(ui: &mut Ui, pal: &Palette, rect: Rect, b: &Big<'_>) -> Response {
    let id = ui.scope_id().with(("nv-prompter-big", b.slot));
    let sense = if b.enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let resp = ui.interact(rect, id, sense);
    if ui.is_rect_visible(rect) {
        let hovered = b.enabled && resp.hovered();
        let down = b.enabled && resp.is_pointer_button_down_on();
        let (fill, stroke, ink) = if !b.enabled {
            (pal.raised, pal.hairline, pal.text_disabled)
        } else {
            match b.tone {
                Tone::Primary => {
                    let fill = if down {
                        pal.accent.gamma_multiply(0.8)
                    } else if hovered {
                        pal.accent.lerp_to_gamma(Color32::WHITE, 0.18)
                    } else {
                        pal.accent
                    };
                    (fill, fill, pal.on_accent)
                }
                Tone::Normal | Tone::Quiet => {
                    let fill = if down || b.on || hovered {
                        pal.hover
                    } else {
                        pal.raised
                    };
                    let ink = if b.on {
                        pal.accent
                    } else if b.tone == Tone::Quiet && !hovered {
                        pal.text_dim
                    } else {
                        pal.text
                    };
                    (fill, if b.on { pal.accent } else { pal.hairline }, ink)
                }
            }
        };
        ui.painter().rect(
            rect,
            CornerRadius::same(RADIUS_SM + 2),
            fill,
            Stroke::new(1.0, stroke),
            StrokeKind::Inside,
        );
        let galley = b.text.then(|| {
            ui.painter()
                .layout_no_wrap(b.label.to_owned(), big_font(ui.ctx()), ink)
        });
        let text_w = galley.as_ref().map_or(0.0, |g| g.size().x);
        let gap = if galley.is_some() { space::SM } else { 0.0 };
        let content = BIG_ICON + gap + text_w;
        let mut x = rect.center().x - content / 2.0;
        let cy = rect.center().y;
        let glyph_rect =
            |x: f32| Rect::from_min_size(pos2(x, cy - BIG_ICON / 2.0), vec2(BIG_ICON, BIG_ICON));
        let triangle = |x: f32, right: bool| {
            let (l, r) = (x + 4.0, x + BIG_ICON - 4.0);
            let pts = if right {
                vec![pos2(l, cy - 7.0), pos2(r, cy), pos2(l, cy + 7.0)]
            } else {
                vec![pos2(r, cy - 7.0), pos2(l, cy), pos2(r, cy + 7.0)]
            };
            ui.painter()
                .add(Shape::convex_polygon(pts, ink, Stroke::NONE));
        };
        match b.glyph {
            Glyph::Back => {
                triangle(x, false);
                x += BIG_ICON + gap;
            }
            Glyph::Icon(icon) => {
                icon.image_as(BIG_ICON, ink, b.on)
                    .paint_at(ui, glyph_rect(x));
                x += BIG_ICON + gap;
            }
            Glyph::Forward => {}
        }
        if let Some(g) = galley {
            ui.painter().galley(pos2(x, cy - g.size().y / 2.0), g, ink);
            x += text_w + gap;
        }
        if b.glyph == Glyph::Forward {
            triangle(x, true);
        }
    }
    widgets::focus_ring(ui, pal, rect, RADIUS_SM + 2, &resp);
    resp.widget_info(|| {
        if b.slot == "pause" {
            WidgetInfo::selected(Role::Button, b.enabled, b.on, b.label)
        } else {
            WidgetInfo::labeled(Role::Button, b.enabled, b.label)
        }
    });
    let tip = if b.text {
        b.hint.clone()
    } else if b.hint.is_empty() {
        b.label.to_owned()
    } else {
        format!("{}. {}", b.label, b.hint)
    };
    if tip.is_empty() {
        resp
    } else if b.enabled {
        resp.on_hover_text(tip)
    } else {
        resp.on_disabled_hover_text(tip)
    }
}

/// A key in a tooltip: "Space. Go to the next line", or just the sentence when there is no key.
fn keyed(key: &str, text: &str) -> String {
    if key.is_empty() {
        text.to_owned()
    } else {
        format!("{key}. {text}")
    }
}

/// The control row under the text, in the tab and in the own window, in `rect` (about
/// [`CONTROLS_H`] high).
///
/// Left to right: "Previous line" and "Pause take" / "Resume take" at the left; at the right
/// "Retake line", "Retake chapter" and the big accent "Next line", where the mouse rests. Every
/// button has a slot of its own whose place and width depend on the window's width only, never
/// on the state: a button that cannot be used now is grey and says why in its tooltip, and the
/// pointer can stay over "Next line" while the text is read. In between there is room for a quiet
/// note: `note`, or the tip that Follow voice turns lines without clicks (Manual mode, until it
/// is closed).
pub fn controls(
    ui: &mut Ui,
    rect: Rect,
    view: &mut StudioView,
    pal: &Palette,
    note: Option<&str>,
    actions: &mut Vec<StudioAction>,
) {
    use nv_ipc::StudioTransportState as T;
    use nv_keys::Action as A;
    let n = view.script.as_ref().map_or(0, |s| s.lines.len());
    let i = view.prompter.line_index;
    let state = view.status.state;
    let live = view.is_live();
    let recording = matches!(state, T::Recording | T::CountIn);
    let paused = state == T::Paused;
    let waiting = view.prompter.waiting_for_manual_pause;
    let key = |a: A| keymap::hint(view, a);

    // Previous line.
    let can_prev = n > 0 && (i > 0 || waiting);
    let prev_hint = if n == 0 {
        "No script loaded".to_owned()
    } else if !can_prev {
        "This is the first line".to_owned()
    } else if recording && waiting {
        keyed(
            &key(A::PrompterPrev),
            "Leave the pause and read this line again",
        )
    } else if recording {
        keyed(
            &key(A::PrompterPrev),
            "Go back and read that line again as a new take",
        )
    } else if waiting {
        keyed(
            &key(A::PrompterPrevPaused),
            "Leave the pause and return to this line",
        )
    } else {
        keyed(&key(A::PrompterPrevPaused), "Go back one line")
    };
    // Next line.
    let can_next = n > 0 && (i < n || waiting);
    let next_key = key(if recording {
        A::PrompterNext
    } else {
        A::PrompterNextPaused
    });
    let next_hint = if n == 0 {
        "No script loaded".to_owned()
    } else if !can_next {
        "This is the end of the script".to_owned()
    } else if waiting && paused {
        "Resume or click Next line to leave this pause".to_owned()
    } else if waiting {
        keyed(&next_key, "Go on past this pause")
    } else {
        keyed(&next_key, "Go to the next line")
    };
    // Pause take / Resume take.
    let (pause_label, pause_hint, pause_effect) = if paused {
        (
            "Resume take",
            keyed(
                &key(A::TransportPauseResume),
                "Record again from where you paused",
            ),
            keymap::Effect::ResumeHere,
        )
    } else {
        let hint = if state == T::Recording {
            keyed(
                &key(A::TransportPauseResume),
                "Nothing is recorded, and the text waits, until you resume",
            )
        } else {
            "Works while a take is recorded".to_owned()
        };
        ("Pause take", hint, keymap::Effect::Pause)
    };
    let can_pause = matches!(state, T::Recording | T::Paused);
    // Retake line and Retake chapter.
    let retake_hint = if live {
        keyed(
            &key(A::PrompterRetake),
            "Start the line again as a new take",
        )
    } else {
        "Works while a take is recorded".to_owned()
    };
    let chapter_blocked = if view.take.is_none() {
        Some("Open a recorded take to read one of its chapters again.")
    } else if live {
        Some("Stop the recording first.")
    } else {
        crate::studio::chapters::retake_blocked(view)
    };
    let chapter_hint = chapter_blocked
        .unwrap_or(
            "Read this line's chapter again. It stops after the chapter's last line, and the \
             new reading plays in its place.",
        )
        .to_owned();

    // The widths: by the room only. The pause slot keeps the wider of its two names.
    let widest = big_width(ui, Some("Resume take")).max(big_width(ui, Some("Pause take")));
    let full = [
        big_width(ui, Some("Previous line")),
        widest,
        big_width(ui, Some("Retake line")),
        big_width(ui, Some("Retake chapter")),
        big_width(ui, Some("Next line")),
    ];
    let total = |w: &[f32; 5]| w.iter().sum::<f32>() + BIG_GAP * 4.0 + space::LG;
    let mut widths = full;
    let mut texts = [true; 5];
    // Fewer words, in this order, until the row fits: the retakes, then pause, then previous.
    for step in [2usize, 3, 1, 0] {
        if total(&widths) <= rect.width() {
            break;
        }
        widths[step] = BIG;
        texts[step] = false;
    }
    let mut slots = [Rect::NOTHING; 5];
    let cy = rect.center().y;
    let slot = |x: f32, w: f32| Rect::from_min_size(pos2(x, cy - BIG / 2.0), vec2(w, BIG));
    slots[0] = slot(rect.left(), widths[0]);
    slots[1] = slot(slots[0].right() + BIG_GAP, widths[1]);
    slots[4] = slot(rect.right() - widths[4], widths[4]);
    slots[3] = slot(slots[4].left() - BIG_GAP - widths[3], widths[3]);
    slots[2] = slot(slots[3].left() - BIG_GAP - widths[2], widths[2]);

    let clicked = |idx: usize, b: Big<'_>, ui: &mut Ui| {
        let b = Big {
            text: texts[idx],
            ..b
        };
        big_button(ui, pal, slots[idx], &b).clicked()
    };
    if clicked(
        0,
        Big {
            slot: "prev",
            glyph: Glyph::Back,
            label: "Previous line",
            text: true,
            tone: Tone::Normal,
            on: false,
            enabled: can_prev,
            hint: prev_hint,
        },
        ui,
    ) {
        actions.push(StudioAction::PrevLine);
    }
    if clicked(
        1,
        Big {
            slot: "pause",
            glyph: Glyph::Icon(if paused { Icon::Play } else { Icon::Pause }),
            label: pause_label,
            text: true,
            tone: Tone::Normal,
            on: paused,
            enabled: can_pause,
            hint: pause_hint,
        },
        ui,
    ) {
        for c in keymap::commands(pause_effect, view) {
            if let Command::Studio(a) = c {
                actions.push(a);
            }
        }
    }
    if clicked(
        2,
        Big {
            slot: "retake-line",
            glyph: Glyph::Icon(Icon::Retake),
            label: "Retake line",
            text: true,
            tone: Tone::Quiet,
            on: false,
            enabled: n > 0 && live,
            hint: retake_hint,
        },
        ui,
    ) {
        actions.push(StudioAction::RetakeLine);
    }
    if clicked(
        3,
        Big {
            slot: "retake-chapter",
            glyph: Glyph::Icon(Icon::Retake),
            label: "Retake chapter",
            text: true,
            tone: Tone::Quiet,
            on: false,
            enabled: n > 0 && chapter_blocked.is_none(),
            hint: chapter_hint,
        },
        ui,
    ) {
        actions.push(StudioAction::Chapters(
            crate::studio::chapters::ChapterAction::RetakeAtLine,
        ));
    }
    if clicked(
        4,
        Big {
            slot: "next",
            glyph: Glyph::Forward,
            label: "Next line",
            text: true,
            tone: Tone::Primary,
            on: false,
            enabled: can_next,
            hint: next_hint,
        },
        ui,
    ) {
        actions.push(StudioAction::NextLine);
    }

    // The quiet note between the two groups, when there is room for all of it.
    let room = Rect::from_min_max(
        pos2(slots[1].right() + space::LG, rect.top()),
        pos2(slots[2].left() - space::LG, rect.bottom()),
    );
    let tip = view.prompter.mode == PrompterMode::Manual && !view.prompter_ui.tip_closed;
    let text = note
        .map(str::to_owned)
        .or_else(|| tip.then(|| "Tip: Follow voice turns lines without clicks".to_owned()));
    if let Some(text) = text {
        let font = look_pro::font(ui.ctx(), Weight::Regular, size::SMALL);
        let mut job = LayoutJob::default();
        job.append(
            &text,
            0.0,
            TextFormat {
                font_id: font,
                color: pal.text_dim,
                ..TextFormat::default()
            },
        );
        // A note is cut with an ellipsis; the tip is all there, or left out.
        if note.is_some() {
            job.wrap.max_width = room.width().max(1.0);
            job.wrap.max_rows = 1;
            job.wrap.break_anywhere = true;
        }
        let galley = ui.painter().layout_job(job);
        let close = if note.is_none() { 24.0 } else { 0.0 };
        if galley.size().x + close <= room.width() + 0.5 && room.width() > 40.0 {
            let at = pos2(room.left(), room.center().y - galley.size().y / 2.0);
            let w = galley.size().x;
            let text_rect = Rect::from_min_size(at, galley.size());
            ui.painter().galley(at, galley, pal.text_dim);
            // A screen reader (and the tests) read the note and the tip too.
            ui.interact(
                text_rect,
                ui.scope_id().with("nv-prompter-controls-note"),
                Sense::hover(),
            )
            .widget_info(|| WidgetInfo::labeled(Role::Label, true, &text));
            if note.is_none() {
                let x = Rect::from_center_size(
                    pos2(room.left() + w + 4.0 + 12.0, room.center().y),
                    vec2(24.0, 24.0),
                );
                let r = ui.interact(
                    x,
                    ui.scope_id().with("nv-prompter-tip-close"),
                    Sense::click(),
                );
                let ink = if r.hovered() {
                    pal.text
                } else {
                    pal.text_faint
                };
                let c = x.center();
                for (a, b) in [((-4.0, -4.0), (4.0, 4.0)), ((-4.0, 4.0), (4.0, -4.0))] {
                    ui.painter().line_segment(
                        [c + vec2(a.0, a.1), c + vec2(b.0, b.1)],
                        Stroke::new(1.5, ink),
                    );
                }
                widgets::focus_ring(ui, pal, x, RADIUS_SM, &r);
                r.widget_info(|| WidgetInfo::labeled(Role::Button, true, "Close tip"));
                if r.on_hover_text("Close this tip").clicked() {
                    view.prompter_ui.tip_closed = true;
                }
            }
        }
    }
}

/// [`button`] showing `shown` (a one-character text makes a square button) and named `label`.
#[allow(clippy::too_many_arguments)]
fn button_with(
    ui: &mut Ui,
    pal: &Palette,
    icon: Option<Icon>,
    shown: Option<&str>,
    label: &str,
    on: Option<bool>,
    enabled: bool,
    hint: Option<&str>,
) -> Response {
    let font = look_pro::font(ui.ctx(), Weight::Medium, size::LABEL);
    let bs = pal.button_style(ButtonRole::Tool);
    let rest_colour = if !enabled {
        pal.text_disabled
    } else if on == Some(true) {
        look::color(bs.text_hover)
    } else {
        look::color(bs.text)
    };
    // Uncoloured: the colour is chosen when painted (F2).
    let galley = shown.map(|t| {
        ui.painter()
            .layout_no_wrap(t.to_owned(), font.clone(), Color32::PLACEHOLDER)
    });
    let icon_w = if icon.is_some() { 16.0 } else { 0.0 };
    let gap = if icon.is_some() && shown.is_some() {
        space::XS + 2.0
    } else {
        0.0
    };
    let text_w = galley.as_ref().map_or(0.0, |g| g.size().x);
    let square = icon.is_none() && shown.is_some_and(|t| t.chars().count() == 1);
    let pad = if shown.is_some() {
        space::SM + 2.0
    } else {
        6.0
    };
    let width = if square {
        space::CONTROL
    } else {
        pad * 2.0 + icon_w + gap + text_w
    };
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(vec2(width, space::CONTROL), sense);
    if ui.is_rect_visible(rect) {
        let lit = on == Some(true);
        let hovered = enabled && resp.hovered();
        let fill = if lit {
            Some(look::color(bs.active_fill))
        } else if hovered {
            Some(look::color(bs.hover_fill))
        } else {
            bs.rest_fill.map(look::color)
        };
        if let Some(fill) = fill {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(RADIUS_SM), fill);
        }
        let content = icon_w + gap + text_w;
        let mut x = rect.center().x - content / 2.0;
        if let Some(icon) = icon {
            let tint = if !enabled {
                pal.text_disabled
            } else if lit {
                look::color(bs.text_active)
            } else if hovered {
                look::color(bs.text_hover)
            } else {
                look::color(bs.text)
            };
            let r = Rect::from_min_size(pos2(x, rect.center().y - 8.0), vec2(16.0, 16.0));
            icon.image_as(16.0, tint, lit).paint_at(ui, r);
            x += 16.0 + gap;
        }
        if let Some(g) = galley {
            let colour = if enabled && hovered {
                look::color(bs.text_hover)
            } else {
                rest_colour
            };
            ui.painter()
                .galley(pos2(x, rect.center().y - g.size().y / 2.0), g, colour);
        }
    }
    widgets::focus_ring(ui, pal, rect, RADIUS_SM, &resp);
    resp.widget_info(|| match on {
        Some(on) => WidgetInfo::selected(Role::Button, enabled, on, label),
        None => WidgetInfo::labeled(Role::Button, enabled, label),
    });
    let tip = match (shown == Some(label), hint) {
        (false, Some(h)) => Some(format!("{label}. {h}")),
        (false, None) => Some(label.to_owned()),
        (true, h) => h.map(str::to_owned),
    };
    match tip {
        Some(t) if enabled => resp.on_hover_text(t),
        Some(t) => resp.on_disabled_hover_text(t),
        None => resp,
    }
}

/// A whole number you step with − and +, or with the arrow keys when it has the focus: `label`
/// is its accessible name, the value its numeric value. Laid out left to right in any parent.
/// Returns the new value when it changed.
#[allow(clippy::too_many_arguments)]
pub fn stepper(
    ui: &mut Ui,
    pal: &Palette,
    label: &str,
    value: i64,
    range: (i64, i64),
    step: i64,
    suffix: &str,
    enabled: bool,
    hint: Option<&str>,
) -> Option<i64> {
    let font = look_pro::font(ui.ctx(), Weight::Medium, size::LABEL);
    let field =
        look_pro::tabular_width(ui.ctx(), &font, &format!("{}{suffix}", range.1)) + space::MD * 2.0;
    let total = space::CONTROL * 2.0 + field + space::XS * 2.0;
    ui.allocate_ui_with_layout(
        vec2(total, space::CONTROL),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = space::XS;
            let mut v = value;
            let id = ui.make_persistent_id(("nv-stepper", label));
            let lower = button_with(
                ui,
                pal,
                None,
                Some("\u{2212}"),
                &format!("Lower {}", label.to_lowercase()),
                None,
                enabled && v > range.0,
                hint,
            );
            let text = format!("{v}{suffix}");
            let (rect, _) = ui.allocate_exact_size(vec2(field, space::CONTROL), Sense::hover());
            let sense = if enabled {
                Sense::click()
            } else {
                Sense::hover()
            };
            let resp = ui.interact(rect, id, sense);
            if resp.clicked() {
                resp.request_focus();
            }
            if enabled && resp.has_focus() {
                ui.input_mut(|i| {
                    if i.consume_key(egui::Modifiers::NONE, Key::ArrowUp)
                        || i.consume_key(egui::Modifiers::NONE, Key::ArrowRight)
                    {
                        v += step;
                    }
                    if i.consume_key(egui::Modifiers::NONE, Key::ArrowDown)
                        || i.consume_key(egui::Modifiers::NONE, Key::ArrowLeft)
                    {
                        v -= step;
                    }
                });
            }
            if ui.is_rect_visible(rect) {
                ui.painter().rect(
                    rect,
                    RADIUS_SM,
                    pal.well,
                    Stroke::new(1.0, pal.hairline),
                    StrokeKind::Inside,
                );
                look_pro::paint_tabular(
                    ui.painter(),
                    rect.center(),
                    Align::Center,
                    &text,
                    &font,
                    if enabled { pal.text } else { pal.text_faint },
                );
            }
            widgets::focus_ring(ui, pal, rect, RADIUS_SM, &resp);
            resp.widget_info(|| WidgetInfo {
                value: Some(value as f64),
                current_text_value: Some(text.clone()),
                ..WidgetInfo::labeled(Role::SpinButton, enabled, label)
            });
            if let Some(h) = hint {
                if enabled {
                    resp.on_hover_text(h);
                } else {
                    resp.on_disabled_hover_text(h);
                }
            }
            let raise = button_with(
                ui,
                pal,
                None,
                Some("+"),
                &format!("Raise {}", label.to_lowercase()),
                None,
                enabled && v < range.1,
                hint,
            );
            if lower.clicked() {
                v -= step;
            }
            if raise.clicked() {
                v += step;
            }
            let v = v.clamp(range.0, range.1);
            (v != value).then_some(v)
        },
    )
    .inner
}

// ---------------------------------------------------------------------------------------------
// The own window
// ---------------------------------------------------------------------------------------------

/// The window's id.
pub fn viewport_id() -> ViewportId {
    ViewportId::from_hash_of("nv-prompter-window")
}

/// How the window opens: titled for window rules, black and never see-through.
pub fn builder() -> ViewportBuilder {
    ViewportBuilder::default()
        .with_app_id("norse-voice")
        .with_title(TITLE)
        .with_transparent(false)
        .with_inner_size(WINDOW_SIZE)
        .with_min_inner_size(WINDOW_MIN)
}

/// Draws the own window while it is open, and collects what it asks for. Closing it (the window
/// manager's close, or "Back to tab") returns the prompter to the tab. Hiding the prompter closes
/// it too. Draws on a timer only while a take is recorded (D17.13).
pub fn show(ctx: &Context, view: &mut StudioView, pal: &Palette, actions: &mut Vec<StudioAction>) {
    if !view.layout.prompter {
        view.prompter_ui.window = false;
    }
    if !view.prompter_ui.window {
        view.prompter_ui.fullscreen = false;
        view.prompter_ui.sent_fullscreen = false;
        return;
    }
    let now = ctx.input(|i| i.time);
    tick(view, now);
    let atlas = ctx.fonts(|f| f.font_image_size());
    let closed = ctx.show_viewport_immediate(viewport_id(), builder(), |ui, class| {
        body(ui, class, view, pal, actions)
    });
    if closed {
        view.prompter_ui.window = false;
        view.prompter_ui.fullscreen = false;
        view.prompter_ui.sent_fullscreen = false;
    }
    // The font atlas grew after mirrored text was tessellated: draw once more with the new size.
    let mirrored = view.prompter_ui.mirror_h || view.prompter_ui.mirror_v;
    if view.prompter_ui.window && mirrored && view.prompter_ui.atlas != atlas {
        ctx.request_repaint();
    }
    if view.prompter_ui.window
        && view.status.state == StudioTransportState::Recording
        && !view.prompter.waiting_for_manual_pause
    {
        ctx.request_repaint_after_secs(LIVE_INTERVAL as f32);
    }
}

/// The window's content. Returns true when the window was closed.
pub(crate) fn body(
    ui: &mut Ui,
    class: ViewportClass,
    view: &mut StudioView,
    pal: &Palette,
    actions: &mut Vec<StudioAction>,
) -> bool {
    let mut close = ui.input(|i| i.viewport().close_requested());
    let rect = if class == ViewportClass::EmbeddedWindow {
        ui.allocate_exact_size(EMBEDDED, Sense::hover()).0
    } else {
        ui.ctx().content_rect()
    };
    let mut ground = ui.painter().clone();
    ground.set_clip_rect(rect);
    ground.rect_filled(rect, 0.0, BACKGROUND);
    keys(ui, view, actions);
    let ui_state = &mut view.prompter_ui;
    if class != ViewportClass::EmbeddedWindow && ui_state.fullscreen != ui_state.sent_fullscreen {
        ui.ctx()
            .send_viewport_cmd(ViewportCommand::Fullscreen(ui_state.fullscreen));
        ui_state.sent_fullscreen = ui_state.fullscreen;
    }

    // The toolbar: hidden in fullscreen until the pointer comes to the top.
    let bar = Rect::from_min_size(
        rect.min,
        vec2(rect.width(), space::CONTROL + space::SM * 2.0),
    );
    let near_top = ui.input(|i| i.pointer.hover_pos().is_some_and(|p| bar.contains(p)));
    let show_bar = !view.prompter_ui.fullscreen || near_top;
    if show_bar {
        close |= toolbar(ui, bar.shrink2(vec2(space::LG, space::SM)), view, pal);
    }
    // The big buttons stay at the foot, in the fullscreen window too: the mouse needs them.
    let foot = Rect::from_min_max(
        pos2(
            rect.left() + space::LG,
            rect.bottom() - CONTROLS_H - space::SM,
        ),
        pos2(rect.right() - space::LG, rect.bottom() - space::SM),
    );
    let reading = Rect::from_min_max(
        pos2(rect.left(), bar.bottom()),
        pos2(rect.right(), foot.top() - space::XS),
    );
    let u = &view.prompter_ui;
    let face = Face {
        size: u.window_size,
        side: (u.window_size * 40.0 / 72.0).max(size::BODY),
        max_chars: MAX_CHARS_WINDOW,
        mirror_h: u.mirror_h,
        mirror_v: u.mirror_v,
        lane: true,
    };
    let mut group = ui.new_child(
        UiBuilder::new()
            .id_salt("nv-prompter-window-reading")
            .max_rect(reading)
            .layout(Layout::top_down(Align::Center))
            .accessibility_role(Role::Group)
            .accessibility_label("Prompter window"),
    );
    widgets::group_bounds(&group, reading);
    if view.script.as_ref().is_none_or(|s| s.lines.is_empty()) {
        group.label(
            egui::RichText::new("No script loaded. Load one in the Recording studio.")
                .font(look_pro::font(group.ctx(), Weight::Medium, size::HEADING))
                .color(pal.text_dim),
        );
    } else {
        paint_reading(&mut group, reading, view, pal, &face, "window");
    }
    controls(ui, foot, view, pal, None, actions);
    close
}

/// The window's toolbar, right to left: back to the tab, fullscreen, the mirrors and the text
/// size; where the prompter is on the left. Returns true for "Back to tab".
fn toolbar(ui: &mut Ui, rect: Rect, view: &mut StudioView, pal: &Palette) -> bool {
    let mut back = false;
    let mut right = ui.new_child(
        UiBuilder::new()
            .id_salt("nv-prompter-window-bar")
            .max_rect(rect)
            .layout(Layout::right_to_left(Align::Center)),
    );
    right.spacing_mut().item_spacing.x = space::XS;
    let wide = rect.width() >= 900.0;
    let u = &mut view.prompter_ui;
    if button(
        &mut right,
        pal,
        None,
        "Back to tab",
        true,
        None,
        true,
        Some("Close this window; the prompter stays in the tab"),
    )
    .clicked()
    {
        back = true;
    }
    if button(
        &mut right,
        pal,
        Some(Icon::Fit),
        "Fullscreen",
        wide,
        Some(u.fullscreen),
        true,
        Some("F11"),
    )
    .clicked()
    {
        u.fullscreen = !u.fullscreen;
    }
    if button(
        &mut right,
        pal,
        Some(Icon::FlipVertical),
        "Mirror vertically",
        wide,
        Some(u.mirror_v),
        true,
        Some("For a screen that lies upside down"),
    )
    .clicked()
    {
        u.mirror_v = !u.mirror_v;
    }
    if button(
        &mut right,
        pal,
        Some(Icon::FlipHorizontal),
        "Mirror horizontally",
        wide,
        Some(u.mirror_h),
        true,
        Some("For prompter glass"),
    )
    .clicked()
    {
        u.mirror_h = !u.mirror_h;
    }
    right.add_space(space::SM);
    if let Some(v) = stepper(
        &mut right,
        pal,
        "Text size",
        u.window_size as i64,
        (WINDOW_TEXT.1 as i64, WINDOW_TEXT.2 as i64),
        SIZE_STEP as i64,
        " pt",
        true,
        None,
    ) {
        u.window_size = v as f32;
    }
    let left_end = (right.min_rect().left() - space::MD).max(rect.left());
    let left_rect = Rect::from_min_max(rect.min, pos2(left_end, rect.bottom()));
    let mut left = ui.new_child(
        UiBuilder::new()
            .id_salt("nv-prompter-window-where")
            .max_rect(left_rect)
            .layout(Layout::left_to_right(Align::Center)),
    );
    left.spacing_mut().item_spacing.x = space::SM;
    left.set_clip_rect(left_rect.intersect(ui.clip_rect()));
    if let Some(t) = position_text(view, true) {
        left.label(
            egui::RichText::new(t)
                .font(look_pro::font(left.ctx(), Weight::Regular, size::SMALL))
                .color(pal.text_dim),
        );
    }
    status_cue(&mut left, pal, view, !wide);
    back
}

/// The window's keys, from the person's keymap: its own (F11) first, then the studio's in the
/// studio's state (Space, Backspace, the speed and line keys), so a pedal works whichever window
/// has the keyboard. Esc leaves fullscreen.
fn keys(ui: &mut Ui, view: &mut StudioView, actions: &mut Vec<StudioAction>) {
    if view.keys.editor.is_open() || ui.ctx().text_edit_focused() {
        return;
    }
    let focused = ui.ctx().memory(|m| m.focused().is_some());
    for state in [StudioState::PrompterWindow, keymap::state_of(view)] {
        let hits = ui.input_mut(|i| {
            view.keys.take(i, state, |a, combo| {
                let Some(e) = keymap::effect(a, state) else {
                    return false;
                };
                !(focused && keymap::is_arrow(combo))
                    && keymap::commands(e, view)
                        .iter()
                        .any(|c| matches!(c, Command::Studio(_)))
            })
        });
        for a in hits {
            let Some(e) = keymap::effect(a, state) else {
                continue;
            };
            for c in keymap::commands(e, view) {
                if let Command::Studio(s) = c {
                    actions.push(s);
                }
            }
        }
    }
    if view.prompter_ui.fullscreen && ui.input(|i| i.key_pressed(Key::Escape)) {
        view.prompter_ui.fullscreen = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_ipc::{PrompterState, StudioScript, StudioScriptLine};

    fn line(index: usize, text: &str) -> StudioScriptLine {
        StudioScriptLine {
            id: format!("L-{index}"),
            index,
            section_index: None,
            section: None,
            speaker: None,
            text: text.into(),
            word_count: text.split_whitespace().count(),
            notes: Vec::new(),
            has_manual_pause: false,
            segments: Vec::new(),
        }
    }

    fn view(mode: PrompterMode) -> StudioView {
        StudioView {
            script: Some(StudioScript {
                lines: vec![line(0, "one two three four"), line(1, "five six")],
                ..StudioScript::default()
            }),
            prompter: PrompterState {
                loaded: true,
                mode,
                wpm: 120,
                line_index: 0,
                current_take_no: 1,
                ..PrompterState::default()
            },
            ..StudioView::default()
        }
    }

    #[test]
    fn the_sentence_shows_first_and_then_each_word() {
        let mut v = view(PrompterMode::Manual);
        tick(&mut v, 0.0);
        assert_eq!(shown_word(&v), None, "not recording: the sentence only");
        v.status.state = StudioTransportState::Recording;
        tick(&mut v, 10.0);
        assert_eq!(shown_word(&v), None, "the sentence shows on its own first");
        tick(&mut v, 10.0 + LEAD_IN + 0.1);
        assert_eq!(shown_word(&v), Some(0));
        // 120 wpm: one word every half second.
        tick(&mut v, 10.0 + LEAD_IN + 1.1);
        assert_eq!(shown_word(&v), Some(2));
        // Manual stops on the last word and never leaves the line by itself.
        for t in 0..20 {
            tick(&mut v, 12.0 + f64::from(t));
        }
        assert_eq!(shown_word(&v), Some(3));
        // Paused: the word stays where it is.
        v.status.state = StudioTransportState::Paused;
        tick(&mut v, 100.0);
        assert_eq!(shown_word(&v), Some(3));
    }

    #[test]
    fn fixed_speed_relies_on_service_and_pause_cues_show_clearly() {
        let mut v = view(PrompterMode::FixedSpeed);
        v.status.state = StudioTransportState::Recording;
        for i in 0..40 {
            tick(&mut v, f64::from(i) * 0.1);
        }
        assert_eq!(
            v.prompter.line_index, 0,
            "service drives line transitions via Event::StudioPrompterChanged"
        );
        v.prompter.waiting_for_manual_pause = true;
        assert_eq!(
            shown_word(&v),
            None,
            "pause wait clears active word highlight"
        );
        assert!(mode_text(&v).contains("Waiting at a pause"));
        v.status.state = StudioTransportState::Paused;
        assert!(mode_text(&v).contains("Resume or click Next line"));
        v.prompter.waiting_for_manual_pause = false;
        v.prompter.voice_active = true;
        assert!(mode_text(&v).contains("Voice active"));
    }

    #[test]
    fn follow_voice_shows_the_services_word_and_the_learned_pace() {
        let mut v = view(PrompterMode::FollowVoice);
        v.status.state = StudioTransportState::Recording;
        v.prompter.word_index = 2;
        v.prompter.learned_wpm = Some(146);
        tick(&mut v, 0.0);
        assert_eq!(shown_word(&v), Some(2));
        assert_eq!(pace(&v), 146);
        assert!(mode_text(&v).contains("on-device speech"));
        assert!(mode_text(&v).contains("146 wpm"));
        for i in 0..100 {
            tick(&mut v, f64::from(i));
        }
        assert_eq!(shown_word(&v), Some(2), "the service moves it");
    }

    #[test]
    fn timed_pause_formatting_is_concise() {
        assert_eq!(format_pause_secs(2.0), "2s");
        assert_eq!(format_pause_secs(1.5), "1.5s");
        assert_eq!(format_pause_secs(0.2), "0.2s");
    }

    #[test]
    fn a_new_line_or_take_starts_the_words_again() {
        let mut v = view(PrompterMode::Manual);
        v.status.state = StudioTransportState::Recording;
        tick(&mut v, 0.0);
        tick(&mut v, 1.0);
        tick(&mut v, 2.0);
        assert!(shown_word(&v).is_some());
        v.prompter.current_take_no = 2;
        tick(&mut v, 2.1);
        assert_eq!(shown_word(&v), None, "Retake line starts on the first word");
    }

    #[test]
    fn time_left_and_where_read_plainly() {
        let mut v = view(PrompterMode::Manual);
        // Six words at 120 wpm.
        assert_eq!(secs_left(&v), Some(3.0));
        assert_eq!(left_text(3.0), "Under a minute left");
        assert_eq!(left_text(250.0), "About 4 min left");
        assert_eq!(position_text(&v, true).as_deref(), Some("Line 1 of 2"));
        v.status.state = StudioTransportState::Recording;
        v.prompter.current_take_no = 2;
        assert_eq!(
            position_text(&v, true).as_deref(),
            Some("Line 1 of 2, take 2")
        );
        v.prompter.line_index = 2;
        assert_eq!(
            position_text(&v, true).as_deref(),
            Some("End of script, 2 lines")
        );
    }

    #[test]
    fn the_window_is_titled_and_never_see_through() {
        let b = builder();
        assert_eq!(b.title.as_deref(), Some(TITLE));
        assert_eq!(b.transparent, Some(false));
        assert_eq!(BACKGROUND.a(), 255);
        assert_eq!(BACKGROUND, Color32::BLACK);
    }

    #[test]
    fn mirroring_flips_around_the_middle() {
        let r = Rect::from_min_max(pos2(0.0, 0.0), pos2(100.0, 50.0));
        let f = flipper(r, true, false);
        assert_eq!(f(pos2(10.0, 5.0)), pos2(90.0, 5.0));
        let f = flipper(r, false, true);
        assert_eq!(f(pos2(10.0, 5.0)), pos2(10.0, 45.0));
        let f = flipper(r, true, true);
        assert_eq!(f(pos2(10.0, 5.0)), pos2(90.0, 45.0));
    }
}
