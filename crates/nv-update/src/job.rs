//! A check or an install on a background thread, for a window: it reads [`Job::phase`] each frame
//! and never waits. `on_change` is called from the thread whenever the phase changes.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use crate::error::{Error, ErrorKind, Result};
use crate::{Check, Config, Downloaded, Install, Version, check, download};

/// How far an install has come.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// Bytes so far and in all.
    Downloading(u64, u64),
    /// The system's password dialog is up.
    Asking,
    /// The package manager runs. It cannot be stopped.
    Installing,
}

/// Asks for the password and installs the files; calls the second argument when the package
/// manager starts. In the programs: [`crate::pkexec::install`].
pub type Installer = Arc<dyn Fn(&Downloaded, &dyn Fn()) -> Result<()> + Send + Sync>;

/// Everything an install needs to know.
#[derive(Clone)]
pub struct Plan {
    /// Repository, keys and running version.
    pub cfg: Config,
    /// What this copy is.
    pub install: Install,
    /// Where the download goes ([`crate::download::cache_dir`]).
    pub dir: PathBuf,
    /// Says no while a recording is open ([`crate::recording::refuse`]).
    pub allowed: Arc<dyn Fn() -> Result<()> + Send + Sync>,
    /// Installs as root.
    pub installer: Installer,
}

impl Plan {
    /// Downloads, checks and installs the release of `check`. `go_on` is told every step and
    /// answers whether to go on; from [`Stage::Installing`] on its answer means nothing.
    pub fn run(&self, check: &Check, go_on: &dyn Fn(Stage) -> bool) -> Result<()> {
        (self.allowed)()?;
        let files = download(
            &self.cfg,
            &check.release,
            self.install,
            &self.dir,
            &|done, total| go_on(Stage::Downloading(done, total)),
        )?;
        // A recording may have been started during the download.
        (self.allowed)()?;
        if !go_on(Stage::Asking) {
            return Err(Error::new(
                ErrorKind::Cancelled,
                "stopped before installing",
            ));
        }
        (self.installer)(&files, &|| {
            go_on(Stage::Installing);
        })
    }
}

/// Where an update stands.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum Phase {
    /// Nothing asked yet.
    #[default]
    Idle,
    /// Asking GitHub.
    Checking,
    /// The answer: up to date, or a newer release.
    Checked(Box<Check>),
    /// Installing the release.
    Working(Box<Check>, Stage),
    /// The new version is in place; the programs should be restarted.
    Installed(Version),
    /// It did not work. The check is kept when there is one, so the person can try again.
    Failed(Error, Option<Box<Check>>),
}

impl Phase {
    /// Something runs.
    pub fn busy(&self) -> bool {
        matches!(self, Phase::Checking | Phase::Working(..))
    }

    /// Something runs that Cancel can stop: not once the password dialog is up (it has a Cancel
    /// of its own) or the package manager runs.
    pub fn can_cancel(&self) -> bool {
        matches!(
            self,
            Phase::Checking | Phase::Working(_, Stage::Downloading(..))
        )
    }

    /// The newer release that can be installed now.
    pub fn available(&self) -> Option<&Check> {
        match self {
            Phase::Checked(c) | Phase::Failed(_, Some(c)) if c.update_available() => Some(c),
            _ => None,
        }
    }
}

/// One update job (a window keeps one for its life).
#[derive(Clone, Default)]
pub struct Job {
    phase: Arc<Mutex<Phase>>,
    /// Bumped by every start and by [`Job::cancel`]: a thread that finds another number stops and
    /// says nothing more.
    generation: Arc<AtomicU64>,
}

impl Job {
    /// Where it stands.
    pub fn phase(&self) -> Phase {
        self.phase
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn begin(&self, p: Phase) -> u64 {
        let mut cur = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
        *cur = p;
        self.generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Puts `p` in place unless the job was cancelled or started again since `g`.
    fn put(&self, g: u64, p: Phase) -> bool {
        let mut cur = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
        let mine = self.generation.load(Ordering::Acquire) == g;
        if mine {
            *cur = p;
        }
        mine
    }

    fn spawn(&self, work: impl FnOnce() + Send + 'static) {
        if let Err(e) = std::thread::Builder::new()
            .name("nv-update".into())
            .spawn(work)
        {
            self.begin(Phase::Failed(Error::io("starting a thread", &e), None));
        }
    }

    /// Runs `ask` (usually [`check`]) unless something already runs. `None` from it (no check was
    /// due) puts the phase back to [`Phase::Idle`].
    pub fn start_check(
        &self,
        ask: impl FnOnce() -> Option<Result<Check>> + Send + 'static,
        on_change: impl Fn() + Send + 'static,
    ) {
        if self.phase().busy() {
            return;
        }
        let g = self.begin(Phase::Checking);
        let job = self.clone();
        self.spawn(move || {
            let p = match ask() {
                Some(Ok(c)) => Phase::Checked(Box::new(c)),
                Some(Err(e)) => Phase::Failed(e, None),
                None => Phase::Idle,
            };
            if job.put(g, p) {
                on_change();
            }
        });
    }

    /// Downloads and installs the release of `check` unless something already runs. `plan` is
    /// made on the thread (finding out who owns the program takes a moment).
    pub fn start_install(
        &self,
        check: Check,
        plan: impl FnOnce() -> Plan + Send + 'static,
        on_change: impl Fn() + Send + 'static,
    ) {
        if self.phase().busy() {
            return;
        }
        let check = Box::new(check);
        let g = self.begin(Phase::Working(check.clone(), Stage::Downloading(0, 0)));
        let job = self.clone();
        self.spawn(move || {
            let shown = std::cell::Cell::new(0);
            let go_on = |stage: Stage| {
                if let Stage::Downloading(done, total) = stage {
                    // At most a hundred redraws for the whole download.
                    if done < shown.get() + total / 100 && done != 0 && done != total {
                        return job.generation.load(Ordering::Acquire) == g;
                    }
                    shown.set(done);
                }
                let mine = job.put(g, Phase::Working(check.clone(), stage));
                if mine {
                    on_change();
                }
                mine
            };
            let p = match plan().run(&check, &go_on) {
                Ok(()) => Phase::Installed(check.release.version.clone()),
                Err(e) => Phase::Failed(e, Some(check.clone())),
            };
            if job.put(g, p) {
                on_change();
            }
        });
    }

    /// Stops a check or a download. Does nothing once the password dialog is up.
    pub fn cancel(&self) {
        let mut cur = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
        if !cur.can_cancel() {
            return;
        }
        self.generation.fetch_add(1, Ordering::AcqRel);
        let check = match std::mem::take(&mut *cur) {
            Phase::Working(c, _) => Some(c),
            _ => None,
        };
        *cur = Phase::Failed(Error::new(ErrorKind::Cancelled, "stopped"), check);
    }
}

/// The ordinary question of [`Job::start_check`]: the person pressed the button. Remembers the
/// answer.
pub fn asked(cfg: &Config, prefs: &crate::prefs::Prefs) -> Result<Check> {
    let c = check(cfg)?;
    prefs.record(&c, std::time::SystemTime::now());
    Ok(c)
}
