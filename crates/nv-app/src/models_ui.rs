//! Settings › Models card: fixed-catalog models list, SHA-256 verification status, explicit
//! download consent, live progress & Cancel, assistant download indicator, built-in file browser
//! for "Import model file…", Verify, and Delete showing freed disk space (T1 UI, D17.28, D17.32).

use crate::filebrowser::{FileBrowser, Mode, Outcome};
use crate::look::{self, Palette, RADIUS_SM};
use crate::widgets::{self, Tone};
use eframe::egui::{
    self, Align, Context, CornerRadius, Frame, Layout, Margin, Rect, RichText, Role, Ui, UiBuilder,
    WidgetInfo, pos2,
};
use nv_ipc::{
    ModelDownloadState, ModelDownloadStatus, ModelInstallState, ModelSummary, ModelsResponse,
    ProcessingStatus, StudioCaller,
};
use std::path::PathBuf;

/// Feedback banner after Verify, Delete, Import, or Download errors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelNote {
    /// Message text.
    pub text: String,
    /// True when showing a failure or warning.
    pub warn: bool,
}

/// UI state for Settings › Models.
#[derive(Default)]
pub struct ModelsUiState {
    /// Whether `ModelsList` and `ProcessingStatus` have been loaded for the current connection.
    pub loaded: bool,
    /// Latest catalog from `models-list`.
    pub catalog: Option<ModelsResponse>,
    /// Model id awaiting explicit download consent confirmation.
    pub confirm_download: Option<String>,
    /// Last action feedback message (freed space, verify result, import result, error).
    pub note: Option<ModelNote>,
    /// Built-in file browser when `"Import model file…"` is open.
    browser: Option<Box<FileBrowser>>,
    /// Last directory visited in the model import browser.
    last_dir: Option<PathBuf>,
}

impl ModelsUiState {
    /// True while the built-in import file browser is open.
    #[cfg(test)]
    pub fn browsing(&self) -> bool {
        self.browser.is_some()
    }

    /// Opens the built-in file browser for `"Import model file…"`.
    pub fn open_browser(&mut self, pal: Palette) {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_dir());
        let dir = [self.last_dir.clone(), home]
            .into_iter()
            .flatten()
            .find(|p| p.is_dir())
            .unwrap_or_else(|| PathBuf::from("/"));
        let b = FileBrowser::new(Mode::Open, dir, pal).title("Import model file");
        self.browser = Some(Box::new(b));
    }

    /// Applies an incoming [`ModelDownloadStatus`] progress update in place.
    pub fn apply_download(&mut self, dl: ModelDownloadStatus) {
        let Some(cat) = &mut self.catalog else {
            return;
        };
        if let Some(m) = cat.models.iter_mut().find(|m| m.id == dl.id) {
            match dl.state {
                ModelDownloadState::Running => {
                    m.disk_bytes = dl.bytes;
                    m.download = Some(dl);
                }
                ModelDownloadState::Completed => {
                    m.disk_bytes = m.bytes;
                    m.state = ModelInstallState::Installed { verified: true };
                    m.download = None;
                }
                ModelDownloadState::Cancelled => {
                    m.disk_bytes = dl.bytes;
                    m.state = if dl.bytes > 0 {
                        ModelInstallState::Partial {
                            part_bytes: dl.bytes,
                        }
                    } else {
                        ModelInstallState::Missing
                    };
                    m.download = None;
                }
                ModelDownloadState::Failed => {
                    m.disk_bytes = dl.bytes;
                    m.download = Some(dl);
                }
            }
        }
    }

    /// Updates a single model entry in the cached catalog (after Import or Verify).
    pub fn upsert_model(&mut self, entry: ModelSummary) {
        let Some(cat) = &mut self.catalog else {
            return;
        };
        if let Some(existing) = cat.models.iter_mut().find(|m| m.id == entry.id) {
            *existing = entry;
        } else {
            cat.models.push(entry);
        }
    }

    /// Marks a model deleted in the cached catalog.
    pub fn mark_deleted(&mut self, id: &str, freed_bytes: u64) {
        let Some(cat) = &mut self.catalog else {
            return;
        };
        if let Some(free) = cat.free_bytes.as_mut() {
            *free = free.saturating_add(freed_bytes);
        }
        if let Some(m) = cat.models.iter_mut().find(|m| m.id == id) {
            m.state = ModelInstallState::Missing;
            m.disk_bytes = 0;
            m.download = None;
        }
    }

    /// Clears cached daemon state when the service disconnects.
    pub fn clear(&mut self) {
        self.loaded = false;
        self.catalog = None;
        self.confirm_download = None;
        self.browser = None;
    }
}

/// User actions emitted by Settings › Models.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelsAction {
    /// Open explicit download consent prompt for this model id.
    AskDownload(String),
    /// Dismiss the download consent prompt.
    CancelConsent,
    /// User confirmed consent: start downloading this model id.
    ConfirmDownload(String),
    /// Cancel an active download for this model id.
    CancelDownload(String),
    /// Open the built-in file browser for `"Import model file…"`.
    OpenImportBrowser,
    /// Chosen a file from `"Import model file…"`.
    ImportFile(PathBuf),
    /// Delete a model's files on disk.
    Delete(String),
    /// Verify a downloaded model's SHA-256.
    Verify(String),
    /// Dismiss the status note banner.
    DismissNote,
}

/// Formats byte counts concisely using decimal SI units (matching `nv-models`).
pub fn format_bytes(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        format!("{:.2} GB", bytes as f64 / 1_000_000_000.0)
    } else if bytes >= 1_000_000 {
        format!("{} MB", bytes.div_ceil(1_000_000))
    } else if bytes >= 1_000 {
        format!("{} KB", bytes.div_ceil(1_000))
    } else {
        format!("{bytes} B")
    }
}

/// `path` with the home folder written `~` (F24): shorter, and no user name in a screenshot.
fn home_short(path: &std::path::Path, home: Option<&std::path::Path>) -> String {
    match home.and_then(|h| path.strip_prefix(h).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

fn kind_label(kind: &str) -> &str {
    match kind {
        "enhance" => "Enhance",
        "speech" => "Speech",
        other => other,
    }
}

fn active_assistant_downloads<'a>(
    cat: &'a ModelsResponse,
    processing: Option<&'a ProcessingStatus>,
) -> Vec<&'a ModelDownloadStatus> {
    let mut out: Vec<&ModelDownloadStatus> = cat
        .models
        .iter()
        .filter_map(|m| m.download.as_ref())
        .filter(|d| d.state == ModelDownloadState::Running && d.by == StudioCaller::Agent)
        .collect();
    if let Some(proc) = processing {
        for dl in &proc.downloads {
            if dl.state == ModelDownloadState::Running
                && dl.by == StudioCaller::Agent
                && !out.iter().any(|existing| existing.id == dl.id)
            {
                out.push(dl);
            }
        }
    }
    out
}

/// A thin bar, read out as a progress indicator.
pub fn progress_bar(ui: &mut Ui, pal: &Palette, fraction: f32, label: &str) {
    let f = fraction.clamp(0.0, 1.0);
    let w = ui.available_width().max(60.0);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, 8.0), egui::Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::same(4), pal.well);
    if f > 0.0 {
        let filled = Rect::from_min_max(
            rect.left_top(),
            pos2(rect.left() + rect.width() * f, rect.bottom()),
        );
        ui.painter()
            .rect_filled(filled, CornerRadius::same(4), pal.accent);
    }
    resp.widget_info(|| {
        let mut info = WidgetInfo::labeled(Role::ProgressIndicator, true, label);
        info.value = Some(f64::from(f));
        info.current_text_value = Some(format!("{:.0}%", f * 100.0));
        info
    });
    ui.ctx().accesskit_node_builder(resp.id, |node| {
        node.set_min_numeric_value(0.0);
        node.set_max_numeric_value(1.0);
    });
}

fn download_metrics(dl: &ModelDownloadStatus) -> String {
    let pct = if dl.total > 0 {
        (dl.bytes as f64 / dl.total as f64 * 100.0).clamp(0.0, 100.0)
    } else {
        0.0
    };
    let mut text = format!(
        "{pct:.0}% \u{00b7} {} / {}",
        format_bytes(dl.bytes),
        format_bytes(dl.total)
    );
    if dl.bytes_per_s > 0.0 {
        text.push_str(&format!(
            " \u{00b7} {}/s",
            format_bytes(dl.bytes_per_s as u64)
        ));
    }
    if let Some(eta) = dl.eta_s.filter(|e| e.is_finite() && *e >= 0.0) {
        let secs = eta.ceil() as u64;
        if secs >= 60 {
            text.push_str(&format!(" \u{00b7} {}m {}s left", secs / 60, secs % 60));
        } else {
            text.push_str(&format!(" \u{00b7} {secs}s left"));
        }
    }
    text
}

/// Draws the built-in file browser modal while `"Import model file…"` is open.
pub fn show_browser(
    ctx: &Context,
    state: &mut ModelsUiState,
    pal: &Palette,
    actions: &mut Vec<ModelsAction>,
) {
    let Some(b) = state.browser.as_mut() else {
        return;
    };
    b.set_palette(*pal);
    match b.show(ctx) {
        Outcome::Open => {}
        Outcome::Chosen(path) => {
            state.last_dir = path.parent().map(PathBuf::from);
            state.browser = None;
            actions.push(ModelsAction::ImportFile(path));
        }
        Outcome::Cancelled => {
            state.browser = None;
        }
    }
}

/// Draws the Models card in Settings.
pub fn card(
    ui: &mut Ui,
    pal: &Palette,
    online: bool,
    state: &ModelsUiState,
    processing: Option<&ProcessingStatus>,
    actions: &mut Vec<ModelsAction>,
) {
    widgets::card(ui, pal, |ui| {
        ui.set_width(look::settings_card_inner_width(ui));
        ui.scope_builder(
            UiBuilder::new()
                .accessibility_role(Role::Group)
                .accessibility_label("Models"),
            |ui| {
                ui.horizontal(|ui| {
                    widgets::card_title(ui, pal, "Models", true);
                    if online {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if look::action_button(ui, pal, "Import model file\u{2026}").clicked() {
                                actions.push(ModelsAction::OpenImportBrowser);
                            }
                        });
                    }
                });

                if !online {
                    ui.label(
                        RichText::new(
                            "Start or connect to norse-voiced to view, download, or import \
                             models.",
                        )
                        .size(12.0)
                        .color(pal.text_dim),
                    );
                    widgets::group_bounds(ui, ui.min_rect());
                    return;
                }

                let Some(cat) = &state.catalog else {
                    ui.label(
                        RichText::new("Loading models\u{2026}")
                            .size(12.0)
                            .color(pal.text_dim),
                    );
                    widgets::group_bounds(ui, ui.min_rect());
                    return;
                };

                let free_text = cat
                    .free_bytes
                    .map(|b| format!(" \u{00b7} {} free", format_bytes(b)))
                    .unwrap_or_default();
                ui.label(
                    RichText::new(format!(
                        "Stored in {}{free_text}. Fixed catalog with SHA-256 verification; \
                         nothing leaves your computer except fetching a model you choose.",
                        home_short(
                            &cat.dir,
                            std::env::var_os("HOME").map(PathBuf::from).as_deref()
                        )
                    ))
                    .size(11.5)
                    .color(pal.text_dim),
                );

                // Assistant-initiated download banner(s).
                for dl in active_assistant_downloads(cat, processing) {
                    ui.add_space(8.0);
                    Frame::NONE
                        .fill(pal.raised)
                        .stroke(egui::Stroke::new(1.0, pal.accent))
                        .corner_radius(CornerRadius::same(RADIUS_SM))
                        .inner_margin(Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.scope_builder(
                                UiBuilder::new()
                                    .accessibility_role(Role::Group)
                                    .accessibility_label(format!(
                                        "Assistant download {}",
                                        dl.title
                                    )),
                                |ui| {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(
                                            RichText::new(format!(
                                                "The assistant is downloading {}.",
                                                dl.title
                                            ))
                                            .strong()
                                            .color(pal.text),
                                        );
                                        ui.with_layout(
                                            Layout::right_to_left(Align::Center),
                                            |ui| {
                                                if look::action_button_named(
                                                    ui,
                                                    pal,
                                                    "Cancel",
                                                    &format!(
                                                        "Cancel assistant download for {}",
                                                        dl.title
                                                    ),
                                                )
                                                .clicked()
                                                {
                                                    actions.push(ModelsAction::CancelDownload(
                                                        dl.id.clone(),
                                                    ));
                                                }
                                            },
                                        );
                                    });
                                    let frac = if dl.total > 0 {
                                        dl.bytes as f32 / dl.total as f32
                                    } else {
                                        0.0
                                    };
                                    progress_bar(
                                        ui,
                                        pal,
                                        frac,
                                        &format!("Assistant download progress for {}", dl.title),
                                    );
                                    ui.label(
                                        RichText::new(download_metrics(dl))
                                            .size(11.5)
                                            .color(pal.text_dim),
                                    );
                                    widgets::group_bounds(ui, ui.min_rect());
                                },
                            );
                        });
                }

                // Result / error feedback banner.
                if let Some(note) = &state.note {
                    ui.add_space(8.0);
                    Frame::NONE
                        .fill(pal.raised)
                        .corner_radius(CornerRadius::same(RADIUS_SM))
                        .inner_margin(Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new(&note.text).size(12.0).color(if note.warn {
                                        pal.warning
                                    } else {
                                        pal.text
                                    }),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if look::action_button_named(
                                        ui,
                                        pal,
                                        "Dismiss",
                                        "Dismiss model message",
                                    )
                                    .clicked()
                                    {
                                        actions.push(ModelsAction::DismissNote);
                                    }
                                });
                            });
                        });
                }

                ui.add_space(8.0);
                for m in &cat.models {
                    let confirming = state.confirm_download.as_deref() == Some(m.id.as_str());
                    model_row(ui, pal, m, confirming, actions);
                    ui.add_space(6.0);
                }
                widgets::group_bounds(ui, ui.min_rect());
            },
        );
    });
}

fn model_row(
    ui: &mut Ui,
    pal: &Palette,
    m: &ModelSummary,
    confirming: bool,
    actions: &mut Vec<ModelsAction>,
) {
    let dl_running = m
        .download
        .as_ref()
        .filter(|d| d.state == ModelDownloadState::Running);
    Frame::NONE
        .fill(pal.well)
        .corner_radius(CornerRadius::same(RADIUS_SM))
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.scope_builder(
                UiBuilder::new()
                    .accessibility_role(Role::Group)
                    .accessibility_label(&m.title),
                |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(&m.title).strong().color(pal.text));
                        widgets::badge(ui, pal, kind_label(&m.kind), Tone::Neutral);
                        ui.label(
                            RichText::new(format!(
                                "{} \u{00b7} {}",
                                format_bytes(m.bytes),
                                m.licence
                            ))
                            .size(11.5)
                            .color(pal.text_dim),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let (badge_text, tone) = match &m.state {
                                ModelInstallState::Installed { verified: true } => {
                                    ("Downloaded \u{00b7} Verified", Tone::Success)
                                }
                                ModelInstallState::Installed { verified: false } => {
                                    ("Downloaded \u{00b7} Unverified", Tone::Warning)
                                }
                                ModelInstallState::Partial { .. } => ("Partial", Tone::Neutral),
                                ModelInstallState::Corrupt { .. } => ("Corrupt", Tone::Warning),
                                ModelInstallState::Missing => ("Not downloaded", Tone::Neutral),
                            };
                            widgets::badge(ui, pal, badge_text, tone);
                        });
                    });

                    match &m.state {
                        ModelInstallState::Installed { verified: true } => {
                            ui.label(
                                RichText::new(format!(
                                    "SHA-256 verified \u{00b7} {} on disk",
                                    format_bytes(m.disk_bytes)
                                ))
                                .size(11.5)
                                .color(pal.text_dim),
                            );
                        }
                        ModelInstallState::Installed { verified: false } => {
                            ui.label(
                                RichText::new(format!(
                                    "SHA-256 not verified yet \u{00b7} {} on disk",
                                    format_bytes(m.disk_bytes)
                                ))
                                .size(11.5)
                                .color(pal.text_dim),
                            );
                        }
                        ModelInstallState::Partial { part_bytes } => {
                            ui.label(
                                RichText::new(format!(
                                    "{} of {} downloaded \u{00b7} resumes on next download",
                                    format_bytes(*part_bytes),
                                    format_bytes(m.bytes)
                                ))
                                .size(11.5)
                                .color(pal.text_dim),
                            );
                        }
                        ModelInstallState::Corrupt { reason } => {
                            ui.label(
                                RichText::new(format!("Corrupt: {reason}"))
                                    .size(11.5)
                                    .color(pal.warning),
                            );
                        }
                        ModelInstallState::Missing => {
                            ui.label(
                                RichText::new(format!("{} \u{00b7} {}", m.host, m.file_name))
                                    .size(11.5)
                                    .color(pal.text_dim),
                            );
                        }
                    }

                    if let Some(dl) = dl_running {
                        ui.add_space(4.0);
                        if dl.by == StudioCaller::Agent {
                            ui.label(
                                RichText::new(format!("The assistant is downloading {}.", m.title))
                                    .size(11.5)
                                    .color(pal.accent),
                            );
                        }
                        let frac = if dl.total > 0 {
                            dl.bytes as f32 / dl.total as f32
                        } else {
                            0.0
                        };
                        progress_bar(ui, pal, frac, &format!("Download progress for {}", m.title));
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(download_metrics(dl))
                                    .size(11.5)
                                    .color(pal.text_dim),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if look::action_button_named(
                                    ui,
                                    pal,
                                    "Cancel",
                                    &format!("Cancel download for {}", m.title),
                                )
                                .clicked()
                                {
                                    actions.push(ModelsAction::CancelDownload(m.id.clone()));
                                }
                            });
                        });
                    } else if confirming {
                        ui.add_space(6.0);
                        Frame::NONE
                            .fill(pal.raised)
                            .stroke(egui::Stroke::new(1.0, pal.accent))
                            .corner_radius(CornerRadius::same(RADIUS_SM))
                            .inner_margin(Margin::symmetric(10, 8))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.scope_builder(
                                    UiBuilder::new()
                                        .accessibility_role(Role::Group)
                                        .accessibility_label("Download confirmation"),
                                    |ui| {
                                        ui.label(
                                            RichText::new(&m.consent).strong().color(pal.text),
                                        );
                                        ui.label(
                                            RichText::new(
                                                "Models come from the pinned fixed catalog and \
                                                 are SHA-256 verified before use. Nothing leaves \
                                                 your computer besides fetching this file.",
                                            )
                                            .size(11.5)
                                            .color(pal.text_dim),
                                        );
                                        ui.add_space(4.0);
                                        ui.horizontal(|ui| {
                                            let confirm = ui
                                                .add(look::primary_button(pal, "Confirm download"));
                                            ui.ctx().accesskit_node_builder(confirm.id, |b| {
                                                b.set_label(format!(
                                                    "Confirm download for {}",
                                                    m.title
                                                ));
                                            });
                                            if confirm.clicked() {
                                                actions.push(ModelsAction::ConfirmDownload(
                                                    m.id.clone(),
                                                ));
                                            }
                                            if look::action_button_named(
                                                ui,
                                                pal,
                                                "Cancel",
                                                "Cancel download confirmation",
                                            )
                                            .clicked()
                                            {
                                                actions.push(ModelsAction::CancelConsent);
                                            }
                                        });
                                        widgets::group_bounds(ui, ui.min_rect());
                                    },
                                );
                            });
                    } else {
                        if let Some(dl) = &m.download
                            && dl.state == ModelDownloadState::Failed
                            && let Some(err) = &dl.error
                        {
                            ui.label(
                                RichText::new(format!("Download failed: {err}"))
                                    .size(11.5)
                                    .color(pal.warning),
                            );
                        }
                        ui.add_space(4.0);
                        ui.horizontal_wrapped(|ui| {
                            match &m.state {
                                ModelInstallState::Missing => {
                                    if look::action_button_named(
                                        ui,
                                        pal,
                                        "Download\u{2026}",
                                        &format!("Download {}", m.title),
                                    )
                                    .clicked()
                                    {
                                        actions.push(ModelsAction::AskDownload(m.id.clone()));
                                    }
                                }
                                ModelInstallState::Partial { .. } => {
                                    if look::action_button_named(
                                        ui,
                                        pal,
                                        "Resume\u{2026}",
                                        &format!("Resume {}", m.title),
                                    )
                                    .clicked()
                                    {
                                        actions.push(ModelsAction::AskDownload(m.id.clone()));
                                    }
                                }
                                ModelInstallState::Corrupt { .. } => {
                                    if look::action_button_named(
                                        ui,
                                        pal,
                                        "Download again\u{2026}",
                                        &format!("Download {}", m.title),
                                    )
                                    .clicked()
                                    {
                                        actions.push(ModelsAction::AskDownload(m.id.clone()));
                                    }
                                }
                                ModelInstallState::Installed { .. } => {}
                            }
                            if matches!(
                                m.state,
                                ModelInstallState::Installed { .. }
                                    | ModelInstallState::Corrupt { .. }
                            ) && look::action_button_named(
                                ui,
                                pal,
                                "Verify",
                                &format!("Verify {}", m.title),
                            )
                            .clicked()
                            {
                                actions.push(ModelsAction::Verify(m.id.clone()));
                            }
                            if (!matches!(m.state, ModelInstallState::Missing) || m.disk_bytes > 0)
                                && look::action_button_named(
                                    ui,
                                    pal,
                                    "Delete",
                                    &format!("Delete {}", m.title),
                                )
                                .clicked()
                            {
                                actions.push(ModelsAction::Delete(m.id.clone()));
                            }
                        });
                    }
                    widgets::group_bounds(ui, ui.min_rect());
                },
            );
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_format_human_readably() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1_500), "2 KB");
        assert_eq!(format_bytes(8_012_345), "9 MB");
        assert_eq!(format_bytes(488_000_000), "488 MB");
        assert_eq!(format_bytes(3_095_000_000), "3.10 GB");
    }

    #[test]
    fn the_models_folder_is_shown_from_home() {
        let home = std::path::Path::new("/srv/me");
        let dir = home.join(".local/share/norse-voice/models");
        assert_eq!(
            home_short(&dir, Some(home)),
            "~/.local/share/norse-voice/models"
        );
        assert_eq!(home_short(home, Some(home)), "~");
        // Not under home, or no home known: the whole path.
        let other = std::path::Path::new("/var/lib/models");
        assert_eq!(home_short(other, Some(home)), "/var/lib/models");
        assert_eq!(home_short(&dir, None), dir.display().to_string());
        // A folder that only starts with the same letters is not under home.
        let near = std::path::Path::new("/srv/me2/models");
        assert_eq!(home_short(near, Some(home)), "/srv/me2/models");
    }
}
