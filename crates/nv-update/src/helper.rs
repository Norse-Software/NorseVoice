//! What runs as root: `norse-voice-update-helper`, started by `pkexec` after the system's password
//! dialog (policy `no.norsesoftware.norse-voice.update`, `auth_admin`, asked every time).
//!
//! The caller is treated as hostile. Someone who talks a person into typing the password must
//! still get nothing but a newer Norse Voice, signed by Norse Software. So:
//!
//! * **No arguments, no paths, no environment.** The files come as bytes on standard input. Root
//!   never opens a file the caller names, so there is no link to follow, no file to swap between
//!   the check and the use, and no way to make root read something. It also works when root cannot
//!   read the person's home (encrypted or network homes).
//! * **Everything is checked on root's own copy**, in a folder only root can enter: the signature
//!   of `SHA256SUMS` by a key built into this program, then the exact file names, then the version
//!   named by them (newer than this program, which is itself part of the installed package), then
//!   the checksum of the file as it lies on the disk.
//! * **The caller chooses nothing.** Which package manager to run, and whether
//!   `norse-voice-enhance` belongs in the update, is found out here, by asking who owns this
//!   program. Exactly one fixed command is run ([`Format::command`]), without a shell.
//! * **The caller cannot disturb the package manager once it runs.** It has its own process group,
//!   environment and log file, so Ctrl+C, a closed pipe or odd limits do not stop it half way.
//!
//! The answer goes to standard output, one line each: `started`, `installing`, and last
//! `installed <version>` or `error <code> <text>`.

use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{BufRead, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::detect::{self, Install};
use crate::error::{Error, ErrorKind, Result};
use crate::net::MAX_PACKAGE;
use crate::release::{SIG_NAME, SUMS_NAME};
use crate::version::Version;
use crate::{CLEAN_PATH, MAX_SIG, MAX_SUMS, TrustedKeys, sums};

/// The first line of the stream. A change of the format gets a new number.
pub const HELLO: &str = "norse-voice-update 1";
/// The last line.
pub const END: &str = "end";
/// The program's file name.
pub const NAME: &str = "norse-voice-update-helper";
/// The folders the packages put it in (the second is Arch's). The polkit policy names the same.
pub const DIRS: [&str; 2] = ["/usr/libexec/norse-voice", "/usr/lib/norse-voice"];

/// The longest header line.
const MAX_LINE: u64 = 300;
/// Root's own folder. `/run` belongs to root and is emptied at every start of the computer.
const WORK_DIR: &str = "/run/norse-voice-update";
/// How much of the package manager's output is passed on when it fails.
const LOG_TAIL: usize = 800;

/// What the helper found out by itself, before reading a byte from the caller.
pub struct Setup {
    /// Root's own folder.
    pub work_dir: PathBuf,
    /// The keys built into the program.
    pub keys: TrustedKeys,
    /// The installed version: this program's own.
    pub current: String,
    /// Who owns this program.
    pub install: Install,
    /// The package manager's program (from [`Format::command`](crate::package::Format::command)).
    pub manager: PathBuf,
    /// A file every version of the package replaces: this program.
    pub marker: PathBuf,
}

impl Setup {
    /// This system.
    fn system() -> Result<Setup> {
        let refused = |why: String| Error::new(ErrorKind::Refused, why);
        #[cfg(debug_assertions)]
        if let Some(s) = Setup::from_hooks() {
            return Ok(s);
        }
        if !rustix::process::geteuid().is_root() {
            return Err(refused("this program is started by pkexec, as root".into()));
        }
        let me = std::env::current_exe().map_err(|e| Error::io("this program", &e))?;
        // Only from where a package puts it. A name with " (deleted)" fails here too: the package
        // was updated since this program started.
        if !DIRS.iter().any(|d| me == Path::new(d).join(NAME)) {
            return Err(refused(format!(
                "{} is not where a package installs it",
                me.display()
            )));
        }
        let install = detect::detect(&detect::system(), &me, detect::usr_is_read_only());
        let format = install.format().ok_or_else(|| {
            Error::new(
                ErrorKind::NotPackaged,
                install.why_not().unwrap_or_default(),
            )
        })?;
        #[allow(unused_mut)]
        let mut keys = TrustedKeys::embedded().clone();
        // Lets a debug build be tried with a real package manager and a throwaway key, in a
        // container.
        #[cfg(debug_assertions)]
        if let Some(k) = crate::hooks::var(crate::hooks::KEYS) {
            keys = TrustedKeys::parse(&k).unwrap_or_default();
        }
        Ok(Setup {
            work_dir: PathBuf::from(WORK_DIR),
            keys,
            current: env!("CARGO_PKG_VERSION").to_owned(),
            install,
            manager: PathBuf::from(format.command().0),
            marker: me,
        })
    }

    /// A made-up system for the tests of the whole path, without root.
    #[cfg(debug_assertions)]
    fn from_hooks() -> Option<Setup> {
        use crate::hooks;
        Some(Setup {
            work_dir: hooks::path(hooks::WORK_DIR)?,
            keys: TrustedKeys::parse(&hooks::var(hooks::KEYS)?).ok()?,
            current: env!("CARGO_PKG_VERSION").to_owned(),
            install: hooks::install()?,
            manager: hooks::path(hooks::MANAGER)?,
            marker: hooks::path(hooks::MARKER)?,
        })
    }
}

/// The program: 0 when the new version is installed, 1 when not (the last line says why).
pub fn main() -> u8 {
    let mut out = std::io::stdout();
    let result = if std::env::args_os().len() > 1 {
        Err(Error::new(
            ErrorKind::Refused,
            "this program takes no arguments",
        ))
    } else {
        harden();
        Setup::system().and_then(|s| run(&s, &mut std::io::stdin().lock(), &mut out))
    };
    // Nobody may be listening any more; that changes nothing.
    match result {
        Ok(v) => {
            let _ = writeln!(out, "installed {v}");
            0
        }
        Err(e) => {
            let _ = writeln!(out, "error {} {}", e.kind.code(), one_line(&e.detail));
            1
        }
    }
}

/// Text as one line without control characters.
fn one_line(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// Puts back what a process inherits from whoever started it: the file mode mask, the limits, the
/// folder, and the terminal (whose Ctrl+C would reach the package manager). Best effort: without
/// root, or with nothing to change, the rest goes on.
fn harden() {
    use rustix::process::{Resource, Rlimit, setrlimit, setsid, umask};
    umask(rustix::fs::Mode::from_raw_mode(0o022));
    let _ = std::env::set_current_dir("/");
    let _ = setsid();
    // `pkexec` may have asked to be stopped when the app that started it ends.
    let _ = rustix::process::set_parent_process_death_signal(None);
    for r in [Resource::Cpu, Resource::Fsize, Resource::Data, Resource::As] {
        let _ = setrlimit(
            r,
            Rlimit {
                current: None,
                maximum: None,
            },
        );
    }
}

/// Reads the stream, checks it and installs it. Public for the tests, which give a made-up
/// [`Setup`]; the program itself always uses the system's.
pub fn run(setup: &Setup, input: &mut impl BufRead, out: &mut impl Write) -> Result<Version> {
    let format = setup
        .install
        .format()
        .ok_or_else(|| Error::new(ErrorKind::NotPackaged, "no package manager"))?;
    let current = crate::parse_current(&setup.current)?;
    let work = WorkDir::open(&setup.work_dir)?;
    let _ = writeln!(out, "started");
    let _ = out.flush();

    if line(input)? != HELLO {
        return Err(Error::new(
            ErrorKind::Refused,
            "not an update from Norse Voice",
        ));
    }
    // The signature comes before anything it does not cover is looked at.
    let list = small_file(input, SUMS_NAME, MAX_SUMS)?;
    let sig = small_file(input, SIG_NAME, MAX_SIG)?;
    let sig = String::from_utf8(sig)
        .map_err(|_| Error::new(ErrorKind::BadSignature, "SHA256SUMS.sig is not text"))?;
    setup.keys.verify(&list, &sig)?;
    let list = String::from_utf8(list)
        .map_err(|_| Error::new(ErrorKind::Checksum, "SHA256SUMS is not text"))?;

    let mut version: Option<Version> = None;
    let mut files = Vec::new();
    for part in setup.install.parts() {
        let (name, size) = header(input)?;
        let v = format.version_of(*part, &name).ok_or_else(|| {
            Error::new(
                ErrorKind::Refused,
                format!("{name} is not {} for this system", part.package()),
            )
        })?;
        if v <= current {
            return Err(Error::new(
                ErrorKind::NotNewer,
                format!("{v} is not newer than {current}"),
            ));
        }
        if version.as_ref().is_some_and(|first| *first != v) {
            return Err(Error::new(
                ErrorKind::Refused,
                "the packages are not the same version",
            ));
        }
        let expected = sums::expected(&list, &name)?;
        if size == 0 || size > MAX_PACKAGE {
            return Err(Error::new(
                ErrorKind::Refused,
                format!("{name}: {size} bytes"),
            ));
        }
        // The name is one we built ourselves (`version_of` compares it with ours), so it holds no
        // `/` and no `..`.
        let path = work.job.join(&name);
        let got = copy_and_hash(input, &path, size)?;
        if got != expected {
            return Err(Error::new(
                ErrorKind::Checksum,
                format!("{name} does not match SHA256SUMS"),
            ));
        }
        version = Some(v);
        files.push(path);
    }
    // One file too many, or one missing, and nothing is installed.
    if line(input)? != END {
        return Err(Error::new(
            ErrorKind::Refused,
            "more files than this update holds",
        ));
    }
    let version = version.ok_or_else(|| Error::new(ErrorKind::Refused, "no package"))?;

    let _ = writeln!(out, "installing");
    let _ = out.flush();
    let before = identity(&setup.marker);
    let log = work.job.join("log");
    let mut cmd = Command::new(&setup.manager);
    cmd.args(format.command().1)
        .args(&files)
        .env_clear()
        .env("PATH", CLEAN_PATH)
        .env("HOME", "/root")
        .env("LC_ALL", "C.UTF-8")
        .env("DEBIAN_FRONTEND", "noninteractive")
        // Ubuntu's needrestart would restart services that have nothing to do with this.
        .env("NEEDRESTART_SUSPEND", "1")
        .current_dir("/")
        .process_group(0)
        .stdin(Stdio::null());
    let log_file = new_file(&log)?;
    let log_too = log_file.try_clone().map_err(|e| Error::io("log", &e))?;
    let mut child = cmd.stdout(log_file).stderr(log_too).spawn().map_err(|e| {
        Error::new(
            ErrorKind::PackageManager,
            format!("{}: {e}", setup.manager.display()),
        )
    })?;
    let status = match child.wait() {
        Ok(s) => s,
        Err(e) => {
            // It may still be reading the files, so they stay (until the next update or restart).
            std::mem::forget(work);
            return Err(Error::io("waiting for the package manager", &e));
        }
    };
    let done = status.code().is_some_and(|c| format.succeeded(c));
    if !done || identity(&setup.marker) == before {
        let said = std::fs::read(&log).unwrap_or_default();
        let tail = String::from_utf8_lossy(&said[said.len().saturating_sub(LOG_TAIL)..]);
        return Err(Error::new(
            ErrorKind::PackageManager,
            format!(
                "{} {}: {}",
                setup.manager.display(),
                if done {
                    "changed nothing".to_owned()
                } else {
                    status.to_string()
                },
                tail.trim()
            ),
        ));
    }
    Ok(version)
}

/// Which file is at a path now: a package manager puts a new one there.
fn identity(p: &Path) -> Option<(u64, u64, i64, i64)> {
    let m = std::fs::symlink_metadata(p).ok()?;
    Some((m.dev(), m.ino(), m.ctime(), m.ctime_nsec()))
}

/// Root's own folder, locked, with an empty `job` folder in it that is removed when done.
struct WorkDir {
    job: PathBuf,
    _lock: File,
}

impl WorkDir {
    fn open(dir: &Path) -> Result<WorkDir> {
        let io = |e: std::io::Error| Error::io(&dir.display().to_string(), &e);
        match DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                // Ours from last time, or something put there: only a real folder that nobody
                // else can enter is used.
                let m = std::fs::symlink_metadata(dir).map_err(io)?;
                let mine = m.uid() == rustix::process::geteuid().as_raw();
                if !m.is_dir() || !mine || m.mode() & 0o077 != 0 {
                    return Err(Error::new(
                        ErrorKind::Refused,
                        format!("{} is not a private folder", dir.display()),
                    ));
                }
            }
            Err(e) => return Err(io(e)),
        }
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(dir.join("lock"))
            .map_err(io)?;
        if lock.try_lock().is_err() {
            return Err(Error::new(ErrorKind::Busy, "another update is running"));
        }
        let job = dir.join("job");
        if job.symlink_metadata().is_ok() {
            std::fs::remove_dir_all(&job).map_err(io)?;
        }
        DirBuilder::new().mode(0o700).create(&job).map_err(io)?;
        Ok(WorkDir { job, _lock: lock })
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.job);
    }
}

fn new_file(path: &Path) -> Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| Error::io(&path.display().to_string(), &e))
}

fn cut_short() -> Error {
    Error::new(ErrorKind::Refused, "the files stopped coming")
}

/// One header line, at most [`MAX_LINE`] bytes.
fn line(r: &mut impl BufRead) -> Result<String> {
    let mut b = Vec::new();
    r.take(MAX_LINE)
        .read_until(b'\n', &mut b)
        .map_err(|e| Error::io("standard input", &e))?;
    if b.pop() != Some(b'\n') {
        return Err(cut_short());
    }
    String::from_utf8(b).map_err(|_| Error::new(ErrorKind::Refused, "a line is not text"))
}

/// `file <size> <name>`
fn header(r: &mut impl BufRead) -> Result<(String, u64)> {
    let l = line(r)?;
    l.strip_prefix("file ")
        .and_then(|rest| rest.split_once(' '))
        .and_then(|(size, name)| Some((name.to_owned(), size.parse().ok()?)))
        .ok_or_else(|| Error::new(ErrorKind::Refused, "a package is missing"))
}

fn small_file(r: &mut impl BufRead, want: &str, max: u64) -> Result<Vec<u8>> {
    let (name, size) = header(r)?;
    if name != want || size > max {
        return Err(Error::new(
            ErrorKind::Refused,
            format!("expected {want}, got {name} ({size} bytes)"),
        ));
    }
    let mut b = Vec::new();
    r.take(size)
        .read_to_end(&mut b)
        .map_err(|e| Error::io("standard input", &e))?;
    if b.len() as u64 != size {
        return Err(cut_short());
    }
    Ok(b)
}

/// Copies `size` bytes into the new file `path` and gives the SHA-256 of what is then on disk.
fn copy_and_hash(r: &mut impl BufRead, path: &Path, size: u64) -> Result<String> {
    let mut f = new_file(path)?;
    let n = std::io::copy(&mut r.take(size), &mut f)
        .and_then(|n| f.sync_all().map(|()| n))
        .map_err(|e| Error::io("copying the package", &e))?;
    if n != size {
        return Err(cut_short());
    }
    File::open(path)
        .and_then(|mut f| sums::sha256(&mut f))
        .map_err(|e| Error::io("reading the package", &e))
}

/// Writes the stream [`run`] reads: `SHA256SUMS`, its signature, then the packages.
pub fn send(
    w: &mut impl Write,
    list: &[u8],
    sig: &[u8],
    packages: &[(String, PathBuf, u64)],
) -> std::io::Result<()> {
    writeln!(w, "{HELLO}")?;
    for (name, bytes) in [(SUMS_NAME, list), (SIG_NAME, sig)] {
        writeln!(w, "file {} {name}", bytes.len())?;
        w.write_all(bytes)?;
    }
    for (name, path, size) in packages {
        writeln!(w, "file {size} {name}")?;
        std::io::copy(&mut File::open(path)?.take(*size), w)?;
    }
    writeln!(w, "{END}")?;
    w.flush()
}
