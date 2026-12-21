//! The Library sheet of the Soundboard tab (decision 24): every sound Norse Voice holds, with its
//! license, author, source link and tags. Search and tags narrow the list; a sound can be heard in
//! the headphones (when a pad has it), put on a pad ("Put on pad", or drag it onto a pad), and its
//! info edited. "Copy credits" puts the credit text for a video description on the clipboard.
//! "Export bank…" and "Import bank…" share a bank as a folder. "Where to find sounds" is a short,
//! dated list of places with free sounds; a link opens in the browser only when it is clicked,
//! and nothing is downloaded by Norse Voice. "Generate a sound…" opens the generator sheet
//! (`generate.rs`, D17.44).
//!
//! Like the rest of the tab, nothing here sends a request: it sets what the view shows and
//! returns [`SbAction`]s.

use super::state::{Browse, MAX_BANKS, SbAction, SoundboardView, length_text};
use crate::icons::Icon;
use crate::look::{self, Palette, RADIUS_SM};
use crate::look_pro::{self, Weight, size, space};
use crate::studio::kit;
use eframe::egui::{
    self, Align, CornerRadius, Id, Order, RichText, Role, ScrollArea, Sense, TextEdit, Ui,
    WidgetInfo, pos2, vec2,
};
use nv_ipc::{
    Request, SoundboardClipInfo, SoundboardClipInfoPatch, SoundboardClipStorage,
    SoundboardCreditsInfo, SoundboardLibraryClip, StudioCaller,
};
use std::path::PathBuf;

/// The height of a row in the list.
const ROW: f32 = 44.0;
/// The least and the most the list takes before it scrolls (a third of the window between).
const LIST_MIN: f32 = 176.0;
const LIST_MAX: f32 = 420.0;
/// The width of the labels in front of the info fields.
const LABEL_W: f32 = 64.0;

/// When the list of sources below was checked against the sites themselves.
pub const SOURCES_CHECKED: &str = "18 December 2026";

/// A place with free sounds.
#[derive(Clone, Copy, Debug)]
pub struct Source {
    /// The name.
    pub name: &'static str,
    /// What the license is, in a few words.
    pub license: &'static str,
    /// What to know before using the sounds.
    pub note: &'static str,
    /// Where it opens (always `https`).
    pub url: &'static str,
}

/// Where to find free sounds. Short and chosen on purpose; each entry was read on
/// [`SOURCES_CHECKED`]. Nothing here is downloaded by Norse Voice, and a link opens only when it
/// is clicked.
pub const SOURCES: &[Source] = &[
    Source {
        name: "Freesound",
        license: "CC0, CC BY or CC BY-NC, chosen by each uploader",
        note: "Needs a free account to download. CC BY asks for credit; NC means no commercial use.",
        url: "https://freesound.org/",
    },
    Source {
        name: "Openverse",
        license: "Creative Commons and public domain sounds from several sites",
        note: "A search engine; it does not check the license of each sound, so read it on the source page.",
        url: "https://openverse.org/search/audio",
    },
    Source {
        name: "OpenGameArt",
        license: "CC0, CC BY, CC BY-SA, GPL and others, per entry",
        note: "Sound effects and music made for games. Read the license of each entry.",
        url: "https://opengameart.org/",
    },
    Source {
        name: "Pixabay Sound Effects",
        license: "Pixabay Content License, no credit needed",
        note: "You can't sell or hand out the sounds on their own, and brands or people in them have limits.",
        url: "https://pixabay.com/sound-effects/",
    },
    Source {
        name: "Sonniss GDC Game Audio",
        license: "Royalty free, no credit needed",
        note: "Free yearly bundles for media projects. You can't resell the sounds as sounds or use them to train AI.",
        url: "https://sonniss.com/gameaudiogdc/",
    },
];

/// The line that goes with the list.
pub const SOURCES_ADVICE: &str = "Always read the license on the page of each sound: it decides whether you must give credit and \
     where you can use it. Voice downloads nothing; save a sound yourself, then add it \
     from a folder.";

/// What a dragged library row carries to a pad.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LibraryDrag {
    /// [`clip_key`] of the sound.
    pub key: String,
}

/// The key of a clip: its SHA-256, else its file.
pub fn clip_key(c: &SoundboardLibraryClip) -> String {
    c.sha256
        .clone()
        .unwrap_or_else(|| format!("file:{}", c.file))
}

/// What the person is typing into the info fields of the selected sound.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Draft {
    /// The sound it is for ([`clip_key`]).
    pub key: String,
    /// License.
    pub license: String,
    /// Author.
    pub author: String,
    /// Source link.
    pub source: String,
    /// Tags, separated by commas.
    pub tags: String,
}

impl Draft {
    fn of(c: &SoundboardLibraryClip) -> Self {
        Draft {
            key: clip_key(c),
            license: c.info.license.clone().unwrap_or_default(),
            author: c.info.author.clone().unwrap_or_default(),
            source: c.info.source_url.clone().unwrap_or_default(),
            tags: c.info.tags.join(", "),
        }
    }

    /// The tags as the service keeps them: lowercase, no empties, no repeats.
    pub fn tag_list(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for t in self.tags.split([',', ';']) {
            let t = t.trim().to_lowercase();
            if !t.is_empty() && !out.contains(&t) {
                out.push(t);
            }
        }
        out
    }

    /// The change to send: every field, so an emptied field clears it.
    pub fn patch(&self) -> SoundboardClipInfoPatch {
        SoundboardClipInfoPatch {
            license: Some(self.license.trim().to_owned()),
            author: Some(self.author.trim().to_owned()),
            source_url: Some(self.source.trim().to_owned()),
            tags: Some(self.tag_list()),
        }
    }

    /// The draft says what the clip already has.
    fn same_as(&self, c: &SoundboardLibraryClip) -> bool {
        self.patch() == info_patch(&c.info)
    }
}

/// The patch that sets exactly `info`.
pub fn info_patch(info: &SoundboardClipInfo) -> SoundboardClipInfoPatch {
    SoundboardClipInfoPatch {
        license: Some(info.license.clone().unwrap_or_default()),
        author: Some(info.author.clone().unwrap_or_default()),
        source_url: Some(info.source_url.clone().unwrap_or_default()),
        tags: Some(info.tags.clone()),
    }
}

/// What the Library sheet knows.
#[derive(Clone, Debug, Default)]
pub struct LibraryView {
    /// The sheet is open (it takes the inspector's place).
    pub open: bool,
    /// What is typed in the search field.
    pub query: String,
    /// The tag the list is narrowed to.
    pub tag: Option<String>,
    /// The list the service gave for `query` and `tag`.
    pub clips: Vec<SoundboardLibraryClip>,
    /// Every tag there is, from the list when it was not narrowed.
    pub tags: Vec<String>,
    /// The list was read at least once.
    pub loaded: bool,
    /// The selected sound ([`clip_key`]).
    pub selected: Option<String>,
    /// The info fields of the selected sound.
    pub draft: Draft,
    /// "Where to find sounds" is open.
    pub sources: bool,
    /// What the last "Copy credits" did, in a line.
    pub status: Option<String>,
    /// The list may be out of date: read it again when the sheet shows.
    pub stale: bool,
    /// Text for the clipboard, taken by the window.
    pub(crate) clipboard: Option<String>,
}

impl LibraryView {
    /// The request that reads the list for what is typed and chosen.
    pub fn list_request(&self) -> Request {
        let query = self.query.trim();
        Request::SoundboardLibraryList {
            query: (!query.is_empty()).then(|| query.to_owned()),
            tag: self.tag.clone(),
        }
    }

    /// Takes the list the service gave.
    pub fn set_clips(&mut self, clips: Vec<SoundboardLibraryClip>) {
        if self.query.trim().is_empty() && self.tag.is_none() {
            let mut tags: Vec<String> = clips
                .iter()
                .flat_map(|c| c.info.tags.iter().cloned())
                .collect();
            tags.sort();
            tags.dedup();
            self.tags = tags;
        }
        self.clips = clips;
        self.loaded = true;
        self.stale = false;
        // The selected sound may be gone, or changed by someone else.
        match self.selected.clone() {
            Some(k) if self.clips.iter().any(|c| clip_key(c) == k) => {
                if let Some(c) = self.clips.iter().find(|c| clip_key(c) == k)
                    && self.draft.key != k
                {
                    self.draft = Draft::of(c);
                }
            }
            Some(_) => {
                self.selected = None;
                self.draft = Draft::default();
            }
            None => {}
        }
    }

    /// Selects a sound and fills the fields from it.
    pub fn select(&mut self, key: &str) {
        self.selected = Some(key.to_owned());
        if let Some(c) = self.clips.iter().find(|c| clip_key(c) == key) {
            self.draft = Draft::of(c);
        }
    }

    /// The selected sound.
    pub fn selected_clip(&self) -> Option<&SoundboardLibraryClip> {
        let k = self.selected.as_deref()?;
        self.clips.iter().find(|c| clip_key(c) == k)
    }

    /// The sound with `key`.
    pub fn clip(&self, key: &str) -> Option<&SoundboardLibraryClip> {
        self.clips.iter().find(|c| clip_key(c) == key)
    }

    /// Takes the credit text: on the clipboard when there is one, and a line for the sheet.
    pub fn credits(&mut self, c: SoundboardCreditsInfo) {
        let mut line = if c.credited == 0 {
            "No sound here needs credit.".to_owned()
        } else {
            self.clipboard = Some(c.text);
            format!(
                "Copied the credits for {} sound{}.",
                c.credited,
                if c.credited == 1 { "" } else { "s" }
            )
        };
        if c.no_credit_needed > 0 {
            line.push_str(&format!(" {} need none.", c.no_credit_needed));
        }
        if c.unknown_license > 0 {
            line.push_str(&format!(
                " {} {} no license info: check where {} came from.",
                c.unknown_license,
                if c.unknown_license == 1 {
                    "has"
                } else {
                    "have"
                },
                if c.unknown_license == 1 { "it" } else { "they" },
            ));
        }
        self.status = Some(line);
    }

    /// What to send when a sound is put on a pad. The service finds the sound by its SHA-256 in
    /// its own library and puts it, with its info, on the empty `slot` (one undo step), so the
    /// app never guesses where the file is. Only a linked sound with no SHA-256 (it cannot be
    /// asked for by key) goes the old way, by its path, and then its info is set on it.
    pub fn put_on_requests(
        &self,
        key: &str,
        bank_id: &str,
        slot: u8,
        by: StudioCaller,
    ) -> Vec<Request> {
        let Some(c) = self.clip(key) else {
            return Vec::new();
        };
        if let Some(sha) = &c.sha256 {
            return vec![Request::SoundboardPutLibraryClip {
                sha256: sha.clone(),
                bank_id: Some(bank_id.to_owned()),
                slot: Some(slot),
                by,
            }];
        }
        if c.storage != SoundboardClipStorage::Linked {
            return Vec::new();
        }
        vec![Request::SoundboardImportClip {
            bank_id: bank_id.to_owned(),
            source_path: PathBuf::from(&c.file),
            pad_id: None,
            slot: Some(slot),
            label: None,
            link_only: true,
            normalize: None,
            by,
        }]
    }
}

// ---------------------------------------------------------------------------------------------
// Opening a link
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
thread_local! {
    /// The links tests asked to open (nothing is opened in a test).
    pub static OPENED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Opens `url` in the browser: `xdg-open` with the link as its one argument, no shell, nothing
/// sent from here. Only an `https` link. Called only from a click on "Open …". In tests the link
/// is only written down.
pub fn open_link(url: &str) {
    if !url.starts_with("https://") {
        return;
    }
    #[cfg(test)]
    OPENED.with(|o| o.borrow_mut().push(url.to_owned()));
    #[cfg(not(test))]
    {
        use std::process::{Command, Stdio};
        if let Ok(mut child) = Command::new("xdg-open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Drawing
// ---------------------------------------------------------------------------------------------

/// Draws the sheet's content into `ui`.
pub fn show(ui: &mut Ui, view: &mut SoundboardView, pal: &Palette, out: &mut Vec<SbAction>) {
    let prev = ui.spacing().scroll;
    ui.spacing_mut().scroll = egui::style::ScrollStyle::solid();
    ScrollArea::vertical()
        .id_salt("nv-soundboard-library")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = space::SM;
            // Room for the scroll bar, so nothing on the right sits under it.
            let w = (ui.available_width() - space::MD).max(200.0);
            ui.set_width(w);
            search(ui, view, pal, out);
            tags(ui, view, pal, out);
            list(ui, view, pal, w, out);
            detail(ui, view, pal, out);
            rule(ui, pal);
            footer(ui, view, pal, out);
            rule(ui, pal);
            sources(ui, view, pal);
        });
    ui.spacing_mut().scroll = prev;
}

fn rule(ui: &mut Ui, pal: &Palette) {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter().rect_filled(r, 0.0, pal.hairline);
}

fn small(ui: &Ui, text: impl Into<String>, pal: &Palette) -> RichText {
    RichText::new(text)
        .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
        .color(pal.text_dim)
}

fn search(ui: &mut Ui, view: &mut SoundboardView, pal: &Palette, out: &mut Vec<SbAction>) {
    let lib = &mut view.library;
    let te = ui.add(
        TextEdit::singleline(&mut lib.query)
            .hint_text("Search sounds, authors, licenses, tags")
            .font(look_pro::font(ui.ctx(), Weight::Regular, size::LABEL))
            .desired_width(ui.available_width()),
    );
    ui.ctx()
        .accesskit_node_builder(te.id, |b| b.set_label("Search the library"));
    if te.changed() {
        out.push(SbAction::LibraryRefresh);
    }
    let _ = pal;
}

fn tags(ui: &mut Ui, view: &mut SoundboardView, pal: &Palette, out: &mut Vec<SbAction>) {
    if view.library.tags.is_empty() {
        return;
    }
    let all = view.library.tags.clone();
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(space::XS, space::XS);
        let none = view.library.tag.is_none();
        if kit::tool_button(ui, pal, None, "All tags", true, Some(none)).clicked() && !none {
            view.library.tag = None;
            out.push(SbAction::LibraryRefresh);
        }
        for t in &all {
            let on = view.library.tag.as_deref() == Some(t.as_str());
            if kit::tool_button(ui, pal, None, &format!("Tag {t}"), true, Some(on)).clicked() {
                view.library.tag = (!on).then(|| t.clone());
                out.push(SbAction::LibraryRefresh);
            }
        }
    });
}

/// "1.5 s, CC0, on Applause".
fn row_line(c: &SoundboardLibraryClip) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(ms) = c.duration_ms {
        parts.push(length_text(ms));
    }
    parts.push(
        c.info
            .license
            .clone()
            .unwrap_or_else(|| "no license info".into()),
    );
    if !c.present {
        parts.push("file missing".into());
    } else if c.used_by.is_empty() {
        parts.push("not on a pad".into());
    } else {
        let names: Vec<&str> = c.used_by.iter().map(|u| u.label.as_str()).collect();
        parts.push(format!("on {}", names.join(", ")));
    }
    parts.join("  \u{b7}  ")
}

fn list(
    ui: &mut Ui,
    view: &mut SoundboardView,
    pal: &Palette,
    width: f32,
    out: &mut Vec<SbAction>,
) {
    let n = view.library.clips.len();
    if n == 0 {
        let text = if !view.library.loaded {
            "Reading the library\u{2026}"
        } else if view.library.query.trim().is_empty() && view.library.tag.is_none() {
            "No sounds yet. Add files or a folder to the pads and they show here."
        } else {
            "Nothing matches. Try other words, or choose All tags."
        };
        ui.label(small(ui, text, pal));
        return;
    }
    let max = (ui.ctx().content_rect().height() * 0.3).clamp(LIST_MIN, LIST_MAX);
    ScrollArea::vertical()
        .id_salt("nv-soundboard-library-list")
        .max_height(max)
        .auto_shrink([false, true])
        .show_rows(ui, ROW, n, |ui, range| {
            for i in range {
                let c = view.library.clips[i].clone();
                row(ui, view, pal, &c, width, out);
            }
        });
}

fn row(
    ui: &mut Ui,
    view: &mut SoundboardView,
    pal: &Palette,
    c: &SoundboardLibraryClip,
    width: f32,
    _out: &mut Vec<SbAction>,
) {
    let key = clip_key(c);
    let on = view.library.selected.as_deref() == Some(key.as_str());
    let (rect, resp) =
        ui.allocate_exact_size(vec2(width - space::MD, ROW), Sense::click_and_drag());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        if on || resp.hovered() {
            p.rect_filled(
                rect,
                CornerRadius::same(RADIUS_SM),
                if on { pal.raised } else { pal.hover },
            );
        }
        let clip = ui.painter().with_clip_rect(rect.shrink2(vec2(2.0, 0.0)));
        clip.text(
            pos2(rect.left() + 10.0, rect.top() + 14.0),
            egui::Align2::LEFT_CENTER,
            &c.title,
            look_pro::font(ui.ctx(), Weight::Medium, size::LABEL),
            pal.text,
        );
        clip.text(
            pos2(rect.left() + 10.0, rect.top() + 31.0),
            egui::Align2::LEFT_CENTER,
            row_line(c),
            look_pro::font(ui.ctx(), Weight::Regular, size::SMALL),
            if c.present { pal.text_dim } else { pal.warning },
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
    let name = format!("Clip {}", c.title);
    resp.widget_info(|| WidgetInfo::selected(Role::Button, true, on, &name));
    let line = row_line(c);
    ui.ctx()
        .accesskit_node_builder(resp.id, |b| b.set_description(line));
    if resp.clicked() {
        view.library.select(&key);
    }
    if resp.drag_started() {
        view.library.select(&key);
        egui::DragAndDrop::set_payload(ui.ctx(), LibraryDrag { key: key.clone() });
    }
    if resp.dragged() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
        if let Some(at) = ui.ctx().pointer_latest_pos() {
            let layer = egui::LayerId::new(Order::Tooltip, Id::unique("nv-library-ghost"));
            let painter = ui.ctx().layer_painter(layer);
            let text = format!("Drop on a pad: {}", c.title);
            let galley = painter.layout_no_wrap(
                text,
                look_pro::font(ui.ctx(), Weight::Medium, size::LABEL),
                pal.text,
            );
            let r =
                egui::Rect::from_min_size(at + vec2(14.0, 10.0), galley.size() + vec2(16.0, 8.0));
            painter.rect_filled(r, CornerRadius::same(RADIUS_SM), pal.raised);
            painter.rect_stroke(
                r,
                CornerRadius::same(RADIUS_SM),
                egui::Stroke::new(1.0, pal.accent),
                egui::StrokeKind::Inside,
            );
            painter.galley(r.min + vec2(8.0, 4.0), galley, pal.text);
        }
    }
}

fn field(
    ui: &mut Ui,
    pal: &Palette,
    label: &str,
    name: &str,
    hint: &str,
    text: &mut String,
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
        let te = ui.add(
            TextEdit::singleline(text)
                .hint_text(hint)
                .font(look_pro::font(ui.ctx(), Weight::Regular, size::LABEL))
                .desired_width(ui.available_width()),
        );
        ui.ctx()
            .accesskit_node_builder(te.id, |b| b.set_label(name));
        te
    })
    .inner
}

fn detail(ui: &mut Ui, view: &mut SoundboardView, pal: &Palette, out: &mut Vec<SbAction>) {
    let Some(c) = view.library.selected_clip().cloned() else {
        if !view.library.clips.is_empty() {
            ui.label(small(
                ui,
                "Select a sound to hear it, put it on a pad, or fill in where it came from. \
                 You can also drag it onto a pad.",
                pal,
            ));
        }
        return;
    };
    rule(ui, pal);
    ui.label(
        RichText::new(&c.title)
            .font(look_pro::font(ui.ctx(), Weight::Medium, size::TITLE))
            .color(pal.text),
    );
    let first_pad = c.used_by.first().cloned();
    let free = view.selected_empty_or_first();
    let listening = c.present && first_pad.is_some() && view.status.available;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = space::XS;
        let listen = ui.add_enabled_ui(listening, |ui| {
            look::action_icon_button(
                ui,
                pal,
                Some(Icon::Headphones),
                Some("Listen"),
                "Listen to the sound",
                true,
            )
        });
        if listen
            .inner
            .on_hover_text("Plays it in your headphones only, never on the recording")
            .on_disabled_hover_text(if first_pad.is_none() {
                "Put the sound on a pad first, then you can hear it"
            } else {
                "The sound can't be played now"
            })
            .clicked()
            && let Some(u) = &first_pad
        {
            out.push(SbAction::LibraryListen {
                bank_id: u.bank_id.clone(),
                pad_id: u.pad_id.clone(),
            });
        }
        let can_put = c.present && free.is_some();
        let put = ui.add_enabled_ui(can_put, |ui| {
            look::action_icon_button(
                ui,
                pal,
                Some(Icon::Plus),
                Some("Put on pad"),
                "Put on pad",
                true,
            )
        });
        if put
            .inner
            .on_hover_text("Puts the sound on the selected empty pad, or the first empty one")
            .on_disabled_hover_text(if c.present {
                "Every pad in this bank has a sound"
            } else {
                "The sound's file is missing"
            })
            .clicked()
        {
            out.push(SbAction::LibraryPutOn {
                key: clip_key(&c),
                slot: None,
            });
        }
    });
    let used = if c.used_by.is_empty() {
        "Not on a pad.".to_owned()
    } else {
        let names: Vec<&str> = c.used_by.iter().map(|u| u.label.as_str()).collect();
        format!("On: {}.", names.join(", "))
    };
    ui.label(small(ui, used, pal));

    let editable = c.sha256.is_some();
    let mut d = view.library.draft.clone();
    ui.add_enabled_ui(editable, |ui| {
        field(
            ui,
            pal,
            "License",
            "License",
            "CC0, CC BY 4.0\u{2026}",
            &mut d.license,
        );
        field(ui, pal, "Author", "Author", "Who made it", &mut d.author);
        field(
            ui,
            pal,
            "Source",
            "Source link",
            "https://\u{2026}",
            &mut d.source,
        );
        field(
            ui,
            pal,
            "Tags",
            "Tags",
            "applause, crowd (commas)",
            &mut d.tags,
        );
    });
    let dirty = editable && !d.same_as(&c);
    view.library.draft = d;
    ui.horizontal(|ui| {
        let save = ui.add_enabled_ui(dirty, |ui| {
            look::action_icon_button(
                ui,
                pal,
                Some(Icon::Save),
                Some("Save info"),
                "Save info",
                true,
            )
        });
        if save
            .inner
            .on_hover_text(
                "Saves the license, author, source and tags for every pad with this sound",
            )
            .clicked()
            && let Some(sha) = &c.sha256
        {
            out.push(SbAction::SetClipInfo {
                sha256: sha.clone(),
                info: view.library.draft.patch(),
            });
        }
        if !editable {
            ui.label(small(
                ui,
                "This sound has no checksum yet, so its info can't be saved.",
                pal,
            ));
        }
    });
}

fn footer(ui: &mut Ui, view: &mut SoundboardView, pal: &Palette, out: &mut Vec<SbAction>) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = space::XS;
        if look::action_icon_button(
            ui,
            pal,
            Some(Icon::Export),
            Some("Copy credits"),
            "Copy credits",
            true,
        )
        .on_hover_text(
            "Copies a text for your video description: one line for each sound whose license \
             asks for credit, with author and link",
        )
        .clicked()
        {
            out.push(SbAction::CopyCredits);
        }
        let bank = view.shown_bank().map(|b| b.id.clone());
        let export = ui.add_enabled_ui(bank.is_some(), |ui| {
            look::action_icon_button(
                ui,
                pal,
                Some(Icon::FolderOpen),
                Some("Export bank\u{2026}"),
                "Export bank\u{2026}",
                true,
            )
        });
        if export
            .inner
            .on_hover_text("Writes this bank as a folder you can share: choose a new, empty folder")
            .clicked()
            && let Some(id) = bank
        {
            view.open_browser(Browse::ExportBank(id), None, pal);
        }
        let full = view.banks.len() >= MAX_BANKS;
        let import = ui.add_enabled_ui(!full, |ui| {
            look::action_icon_button(
                ui,
                pal,
                Some(Icon::FolderOpen),
                Some("Import bank\u{2026}"),
                "Import bank\u{2026}",
                true,
            )
        });
        if import
            .inner
            .on_hover_text("Adds a bank from a folder made by Export bank, checking every file")
            .on_disabled_hover_text("There are 8 banks, the most there can be")
            .clicked()
        {
            view.open_browser(Browse::ImportBank, None, pal);
        }
    });
    if let Some(s) = &view.library.status {
        ui.add(egui::Label::new(small(ui, s.clone(), pal)).wrap());
    }
}

fn sources(ui: &mut Ui, view: &mut SoundboardView, pal: &Palette) {
    let open = view.library.sources;
    let label = "Where to find sounds";
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = space::XS;
        if kit::tool_button(ui, pal, Some(Icon::Folder), label, true, Some(open)).clicked() {
            view.library.sources = !open;
        }
        if kit::tool_button(
            ui,
            pal,
            Some(Icon::Shine),
            "Generate a sound\u{2026}",
            true,
            None,
        )
        .on_hover_text(
            "Makes a censor beep, ding, swoosh, countdown and more by code: no download, CC0",
        )
        .clicked()
        {
            view.generate.open_for(None);
        }
    });
    if !view.library.sources {
        return;
    }
    ui.add(egui::Label::new(small(ui, SOURCES_ADVICE, pal)).wrap());
    for s in SOURCES {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.set_width((ui.available_width() - 120.0).max(120.0));
                ui.label(
                    RichText::new(s.name)
                        .font(look_pro::font(ui.ctx(), Weight::Medium, size::LABEL))
                        .color(pal.text),
                );
                ui.add(egui::Label::new(small(ui, s.license, pal)).wrap());
                ui.add(egui::Label::new(small(ui, s.note, pal)).wrap());
            });
            ui.with_layout(egui::Layout::right_to_left(Align::TOP), |ui| {
                let name = format!("Open {}", s.name);
                if look::action_icon_button(ui, pal, None, Some("Open"), &name, true)
                    .on_hover_text(format!("Opens {} in your browser", s.url))
                    .clicked()
                {
                    open_link(s.url);
                }
            });
        });
    }
    ui.add(egui::Label::new(small(ui, format!("List checked {SOURCES_CHECKED}."), pal)).wrap());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn every_source_is_a_plain_https_link_with_a_license_line() {
        assert!(
            !SOURCES.is_empty() && SOURCES.len() <= 8,
            "small and chosen"
        );
        for s in SOURCES {
            assert!(s.url.starts_with("https://"), "{}", s.url);
            assert!(!s.url.contains(char::is_whitespace), "{}", s.url);
            assert!(!s.license.is_empty() && !s.note.is_empty(), "{}", s.name);
        }
    }

    #[test]
    fn only_https_links_open() {
        OPENED.with(|o| o.borrow_mut().clear());
        open_link("http://example.com/");
        open_link("file:///etc/passwd");
        open_link("-oProxyCommand=x");
        assert!(OPENED.with(|o| o.borrow().is_empty()));
        open_link("https://freesound.org/");
        assert_eq!(
            OPENED.with(|o| o.borrow().clone()),
            ["https://freesound.org/"]
        );
    }

    #[test]
    fn tags_are_lowercase_without_empties_or_repeats() {
        let d = Draft {
            tags: " Applause, crowd ;; applause,  ".into(),
            ..Draft::default()
        };
        assert_eq!(d.tag_list(), ["applause", "crowd"]);
        let p = d.patch();
        assert_eq!(p.license.as_deref(), Some(""), "an emptied field clears it");
    }

    fn clip_of(
        sha: Option<&str>,
        storage: SoundboardClipStorage,
        file: &str,
    ) -> SoundboardLibraryClip {
        SoundboardLibraryClip {
            sha256: sha.map(str::to_owned),
            file: file.into(),
            storage,
            title: file.into(),
            duration_ms: None,
            info: SoundboardClipInfo::default(),
            used_by: Vec::new(),
            present: true,
        }
    }

    #[test]
    fn put_on_pad_asks_the_service_by_sha256_and_never_guesses_a_path() {
        let sha = "b".repeat(64);
        let view = LibraryView {
            clips: vec![clip_of(Some(&sha), SoundboardClipStorage::Copied, "x.wav")],
            ..LibraryView::default()
        };
        let reqs = view.put_on_requests(&sha, "bank-1", 4, StudioCaller::User);
        assert_eq!(
            reqs,
            vec![Request::SoundboardPutLibraryClip {
                sha256: sha.clone(),
                bank_id: Some("bank-1".into()),
                slot: Some(4),
                by: StudioCaller::User,
            }]
        );
        // A linked sound with a checksum goes the same way.
        let view = LibraryView {
            clips: vec![clip_of(
                Some(&sha),
                SoundboardClipStorage::Linked,
                "/s/x.wav",
            )],
            ..LibraryView::default()
        };
        assert!(matches!(
            view.put_on_requests(&sha, "b", 0, StudioCaller::User)[..],
            [Request::SoundboardPutLibraryClip { .. }]
        ));
    }

    #[test]
    fn only_a_linked_sound_without_a_checksum_goes_by_its_path() {
        let linked = clip_of(None, SoundboardClipStorage::Linked, "/s/x.wav");
        let key = clip_key(&linked);
        let view = LibraryView {
            clips: vec![
                linked,
                clip_of(None, SoundboardClipStorage::Copied, "y.wav"),
            ],
            ..LibraryView::default()
        };
        let reqs = view.put_on_requests(&key, "b", 2, StudioCaller::User);
        assert!(
            matches!(
                &reqs[..],
                [Request::SoundboardImportClip { source_path, link_only: true, slot: Some(2), .. }]
                    if source_path == Path::new("/s/x.wav")
            ),
            "{reqs:?}"
        );
        // A copied sound with no checksum cannot be asked for, and no path is guessed.
        assert!(
            view.put_on_requests("file:y.wav", "b", 2, StudioCaller::User)
                .is_empty()
        );
    }
}
