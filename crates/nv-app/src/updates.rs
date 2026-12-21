//! The "Updates" card in Settings, the question about automatic checks, and the quiet mark on the
//! Settings tab (D17.59). The work is in `nv-update`; here it is shown, and started only from what
//! the person presses, or once a day after they said yes.

pub mod restart;

use crate::look::{self, Palette};
use crate::soundboard::library::open_link;
use crate::{models_ui, widgets};
use eframe::egui::{self, RichText, Ui, UiBuilder, accesskit::Role};
use nv_update::job::{Plan, Stage, asked};
use nv_update::prefs::Prefs;
use nv_update::{
    Check, Config, Error, Install, Job, Phase, Version, detect, download, pkexec, plain_notes,
    recording, release_page,
};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

/// What a click asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdatesAction {
    /// Ask GitHub now.
    Check,
    /// Download and install the release that was found.
    Install,
    /// Stop the check or the download.
    Cancel,
    /// Restart the service, the tray and the window.
    Restart,
    /// The answer to "check automatically?".
    SetAuto(bool),
    /// Open a release's page in the browser.
    OpenPage(String),
}

/// What the view uses of the world, so tests can stand in for it.
#[derive(Clone)]
pub struct Parts {
    /// Repository, keys and running version.
    pub cfg: Config,
    /// The answer and what the last check found.
    pub prefs: Prefs,
    /// Finds out who owns this copy (runs package managers' queries: on a thread).
    pub install: fn() -> Install,
    /// Everything an install needs.
    pub plan: Arc<dyn Fn(Install) -> Plan + Send + Sync>,
    /// Says no while a recording is open.
    pub allowed: Arc<dyn Fn() -> nv_update::Result<()> + Send + Sync>,
    /// Starts the new version; the window closes after it.
    pub restart: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
}

impl Parts {
    fn standard() -> Parts {
        let cfg = Config::standard();
        Parts {
            prefs: Prefs::standard(),
            install: detect::this_copy,
            plan: Arc::new({
                let cfg = cfg.clone();
                move |install| Plan {
                    cfg: cfg.clone(),
                    install,
                    dir: download::cache_dir().unwrap_or_default(),
                    allowed: Arc::new(|| recording::refuse(None)),
                    installer: Arc::new(|files, installing| {
                        crate::access::start_agent_if_none();
                        pkexec::install(files, installing)
                    }),
                }
            }),
            allowed: Arc::new(|| recording::refuse(None)),
            restart: Arc::new(restart::start),
            cfg,
        }
    }
}

/// The window's view of updates. The default knows nothing, asks nothing and shows nothing (the
/// demo and most tests).
#[derive(Default)]
pub struct Updates {
    parts: Option<Parts>,
    job: Job,
    /// Known once a check or an install has run.
    install: Arc<OnceLock<Install>>,
    auto: Option<bool>,
    /// A version newer than the running one, from any program's last check.
    found: Option<Version>,
    /// When the next automatic check is due, while this window is open.
    next: Option<Instant>,
    /// Why the restart did not happen.
    restart_failed: Option<String>,
    /// The phase was busy in the last frame: read what it left when it no longer is.
    was_busy: bool,
}

impl Updates {
    /// The real thing.
    pub fn standard() -> Updates {
        Updates::with(Parts::standard())
    }

    /// With stand-ins.
    pub fn with(parts: Parts) -> Updates {
        let mut u = Updates {
            parts: Some(parts),
            ..Updates::default()
        };
        u.refresh();
        u
    }

    /// Reads the two small files again: at start, when Settings opens and after a check.
    pub fn refresh(&mut self) {
        let Some(p) = &self.parts else { return };
        self.auto = p.prefs.auto();
        self.found = p.prefs.found(&p.cfg.current);
        self.next = p
            .prefs
            .due_in(SystemTime::now())
            .map(|d| Instant::now() + d);
    }

    /// The version the quiet mark is about.
    pub fn found(&self) -> Option<&Version> {
        self.found
            .as_ref()
            .filter(|_| !matches!(self.job.phase(), Phase::Installed(_)))
    }

    /// The person has not answered the question yet.
    pub fn asks(&self) -> bool {
        self.parts.is_some() && self.auto.is_none()
    }

    /// Every frame: starts the daily check when it is due and picks up what a finished one left.
    /// With nothing due the window sleeps; the wake-up for a check is at most one a day.
    pub fn tick(&mut self, ctx: &egui::Context) {
        let Some(parts) = self.parts.clone() else {
            return;
        };
        let busy = self.job.phase().busy();
        if self.was_busy && !busy {
            self.refresh();
            // Still due (the time could not be written): not again at once.
            let later = Instant::now() + Duration::from_secs(3600);
            self.next = self.next.map(|n| n.max(later));
        }
        self.was_busy = busy;
        let Some(next) = self.next else { return };
        let left = next.saturating_duration_since(Instant::now());
        if !left.is_zero() {
            ctx.request_repaint_after(left + Duration::from_secs(1));
        } else if matches!(self.job.phase(), Phase::Idle | Phase::Checked(_)) {
            self.next = None;
            let (p, install, ctx) = (parts, self.install.clone(), ctx.clone());
            self.job.start_check(
                move || {
                    let r = p.prefs.daily_check(&p.cfg, SystemTime::now())?;
                    install.get_or_init(p.install);
                    // Nobody asked for this one: a failure is tried again tomorrow, in silence.
                    r.ok().map(Ok)
                },
                move || ctx.request_repaint(),
            );
            self.was_busy = true;
        }
    }

    /// Does what a click asked for.
    pub fn act(&mut self, ctx: &egui::Context, action: UpdatesAction) {
        let Some(parts) = self.parts.clone() else {
            return;
        };
        let install = self.install.clone();
        let wake = {
            let ctx = ctx.clone();
            move || ctx.request_repaint()
        };
        match action {
            UpdatesAction::Check => self.job.start_check(
                move || {
                    install.get_or_init(parts.install);
                    Some(asked(&parts.cfg, &parts.prefs))
                },
                wake,
            ),
            UpdatesAction::Install => {
                if let Some(c) = self.job.phase().available() {
                    self.job.start_install(
                        c.clone(),
                        move || (parts.plan)(*install.get_or_init(parts.install)),
                        wake,
                    );
                }
            }
            UpdatesAction::Cancel => self.job.cancel(),
            UpdatesAction::Restart => {
                self.restart_failed = (parts.allowed)()
                    .map_err(|e| e.kind.plain().to_owned())
                    .and_then(|()| (parts.restart)())
                    .err();
                if self.restart_failed.is_none() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
            UpdatesAction::SetAuto(on) => {
                // Not kept (a full disk): the question stays, and nothing is checked.
                let _ = parts.prefs.set_auto(on);
                self.refresh();
            }
            UpdatesAction::OpenPage(url) => open_link(&url),
        }
        if self.job.phase().busy() {
            self.was_busy = true;
        }
    }

    /// The question, asked once: a strip under the tabs with Yes and No.
    pub fn question(&self, ui: &mut Ui, pal: &Palette, out: &mut Vec<UpdatesAction>) {
        group(ui, "Automatic update checks", |ui| {
            widgets::card(ui, pal, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label("Should Voice look for new versions by itself, at most once a day?");
                    if look::action_button_named(ui, pal, "Yes", "Yes, look for new versions")
                        .clicked()
                    {
                        out.push(UpdatesAction::SetAuto(true));
                    }
                    if look::action_button_named(ui, pal, "No", "No, do not look for new versions")
                        .clicked()
                    {
                        out.push(UpdatesAction::SetAuto(false));
                    }
                });
                small(ui, pal, WHAT_IS_SENT);
            });
        });
    }

    /// The card in Settings.
    pub fn card(&self, ui: &mut Ui, pal: &Palette, out: &mut Vec<UpdatesAction>) {
        let Some(parts) = &self.parts else { return };
        group(ui, "Updates", |ui| {
            widgets::card(ui, pal, |ui| {
                ui.set_width(look::settings_card_inner_width(ui));
                widgets::card_title(ui, pal, "Updates", true);
                ui.label(format!("You have Voice {}.", parts.cfg.current));
                self.state(ui, pal, out);
                ui.add_space(6.0);
                let mut on = self.auto == Some(true);
                if ui
                    .checkbox(&mut on, "Look for new versions once a day")
                    .changed()
                {
                    out.push(UpdatesAction::SetAuto(on));
                }
                small(ui, pal, WHAT_IS_SENT);
            });
        });
        ui.add_space(8.0);
    }

    fn state(&self, ui: &mut Ui, pal: &Palette, out: &mut Vec<UpdatesAction>) {
        let phase = self.job.phase();
        match &phase {
            Phase::Idle => {
                if let Some(v) = &self.found {
                    ui.label(format!(
                        "Version {v} is available. Press Check for updates to read about it."
                    ));
                }
            }
            Phase::Checking => {
                ui.label("Asking GitHub…");
            }
            Phase::Checked(c) if c.update_available() => self.release(ui, pal, c, out),
            Phase::Checked(_) => {
                ui.label("This is the newest version.");
            }
            Phase::Working(c, stage) => working(ui, pal, c, *stage),
            Phase::Installed(v) => {
                ui.label(format!(
                    "Version {v} is installed. Restart Norse Voice to use it."
                ));
                small(
                    ui,
                    pal,
                    "The background service, the tray and this window are restarted.",
                );
                if let Some(why) = &self.restart_failed {
                    ui.colored_label(pal.warning, why);
                }
            }
            Phase::Failed(e, c) => {
                self.failed(ui, pal, e, c.as_deref(), out);
                if let Some(c) = c.as_deref().filter(|c| c.update_available()) {
                    self.release(ui, pal, c, out);
                }
            }
        }
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            if matches!(phase, Phase::Installed(_)) {
                if ui
                    .add(look::primary_button(pal, "Restart Norse Voice"))
                    .clicked()
                {
                    out.push(UpdatesAction::Restart);
                }
                return;
            }
            if phase.can_cancel() {
                if look::action_button_named(ui, pal, "Cancel", "Cancel the update").clicked() {
                    out.push(UpdatesAction::Cancel);
                }
                return;
            }
            if phase.busy() {
                return;
            }
            let can = self.install.get().is_some_and(|i| i.format().is_some());
            if phase.available().is_some()
                && can
                && ui
                    .add(look::primary_button(pal, "Download and install"))
                    .clicked()
            {
                out.push(UpdatesAction::Install);
            }
            if look::action_button(ui, pal, "Check for updates").clicked() {
                out.push(UpdatesAction::Check);
            }
        });
    }

    fn release(&self, ui: &mut Ui, pal: &Palette, c: &Check, out: &mut Vec<UpdatesAction>) {
        let v = &c.release.version;
        ui.label(RichText::new(format!("Version {v} is available.")).strong());
        let notes = plain_notes(&c.release.notes, 600);
        if !notes.is_empty() {
            small(ui, pal, &notes);
        }
        let page = release_page(v);
        if let Some(why) = self.install.get().and_then(|i| i.why_not()) {
            ui.label(why);
            small(ui, pal, &page);
        }
        if look::action_button_named(ui, pal, "Release notes", "Open the release notes")
            .on_hover_text(&page)
            .clicked()
        {
            out.push(UpdatesAction::OpenPage(page));
        }
    }

    fn failed(
        &self,
        ui: &mut Ui,
        pal: &Palette,
        e: &Error,
        check: Option<&Check>,
        out: &mut Vec<UpdatesAction>,
    ) {
        use nv_update::ErrorKind as K;
        let plain = e.kind.plain();
        if e.kind == K::Cancelled {
            ui.label(plain);
            return;
        }
        ui.colored_label(pal.warning, plain);
        // What the package manager said is the only way to know what to do about it.
        if matches!(
            e.kind,
            K::PackageManager | K::Refused | K::Io | K::NoPassword
        ) {
            small(ui, pal, &e.detail);
        }
        if check.is_none() && matches!(e.kind, K::RateLimited | K::Http | K::BadResponse) {
            let page = nv_update::releases_page();
            if look::action_button_named(ui, pal, "Release page", "Open the release page")
                .on_hover_text(&page)
                .clicked()
            {
                out.push(UpdatesAction::OpenPage(page));
            }
        }
    }
}

const WHAT_IS_SENT: &str = "This asks GitHub for the list of releases. Nothing about you, your \
     microphones or this computer is sent; GitHub sees your network address, as every website \
     does. Installing always needs a click and your password.";

fn working(ui: &mut Ui, pal: &Palette, c: &Check, stage: Stage) {
    let v = &c.release.version;
    match stage {
        Stage::Downloading(done, total) => {
            let part = done as f32 / total.max(1) as f32;
            ui.label(if total == 0 {
                format!("Downloading version {v}…")
            } else {
                format!(
                    "Downloading version {v}: {} of {}",
                    models_ui::format_bytes(done),
                    models_ui::format_bytes(total)
                )
            });
            models_ui::progress_bar(ui, pal, part, "Update download");
        }
        Stage::Asking => {
            ui.label("The package is checked. Waiting for your password…");
        }
        Stage::Installing => {
            ui.label(format!(
                "Installing version {v}. Leave the computer on until it is done."
            ));
        }
    }
}

fn small(ui: &mut Ui, pal: &Palette, text: &str) {
    ui.label(RichText::new(text).size(11.5).color(pal.text_dim));
}

fn group(ui: &mut Ui, label: &str, add: impl FnOnce(&mut Ui)) {
    let builder = UiBuilder::new()
        .accessibility_role(Role::Group)
        .accessibility_label(label);
    ui.scope_builder(builder, |ui| {
        add(ui);
        widgets::group_bounds(ui, ui.min_rect());
    });
}
