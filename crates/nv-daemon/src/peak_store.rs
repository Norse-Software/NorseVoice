//! The service's cache of waveform overviews (peak pyramids, `.nvpk`).
//!
//! Every `StudioGetWaveform` used to read and decode the whole peak file (18 to 37 MB for an
//! hour) and the take journal, to then pick out 1024 points. The store keeps the pyramids in
//! memory instead:
//!
//! * One [`Pyramid`] per peak file, checked against the file's size, modification time and inode
//!   on every lookup (one `stat`). A file that only grew (a take being recorded) is read on from
//!   where the last read stopped: only the new records, never the whole file again.
//! * Least recently used pyramids go first when the store would hold more than its limit
//!   ([`STORE_LIMIT_BYTES`], 128 MB: about five hours of mono tracks).
//! * The track list of each take journal (track name to file), checked against `take.toml`.
//! * A missing overview, one a crash cut off, or one shorter than its audio is built again in
//!   the background ([`PeakRebuild`]), at most once per track at a time. The thread ends when
//!   the file is in place (no thread waits at idle), and the caller is told so it can tell the
//!   clients (`StudioPeaksGrew`).
//!
//! Nothing here runs at idle: no timers, no polling. The store is emptied for a take when it is
//! moved to the Trash, deleted, recovered or continued, and on shutdown.

use nv_record::JOURNAL_FILE;
use nv_record::Journal;
use nv_record::peaks::{PeakLog, PeakRebuild, Pyramid};
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

/// How much memory the pyramids may take together (decision 11 of the night of 19 Dec 2026).
pub(crate) const STORE_LIMIT_BYTES: usize = 128 << 20;

/// Take journals remembered (track lists only, a few hundred bytes each).
const JOURNALS_KEPT: usize = 64;

/// Called once when a background rebuild has put a whole overview in place, with its frames.
pub(crate) type PeaksReady = Box<dyn FnOnce(u64) + Send>;

/// What the file looked like when it was read: a change in any of these means read again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    len: u64,
    mtime: (i64, i64),
    ino: u64,
}

fn stamp(path: &Path) -> Option<Stamp> {
    let m = fs::metadata(path).ok().filter(fs::Metadata::is_file)?;
    Some(Stamp {
        len: m.len(),
        mtime: (m.mtime(), m.mtime_nsec()),
        ino: m.ino(),
    })
}

struct Entry {
    pyr: Arc<Pyramid>,
    stamp: Stamp,
    log: PeakLog,
    bytes: usize,
    used: u64,
}

struct JournalEntry {
    stamp: Stamp,
    /// `(track name, file name)`.
    tracks: Arc<Vec<(String, String)>>,
    used: u64,
}

struct Job {
    /// The take folder (to cancel the job when the take goes away).
    dir: PathBuf,
    rebuild: PeakRebuild,
}

/// Counters for the tests (and for a look in a debugger).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct StoreStats {
    /// Lookups answered from memory without reading the file.
    pub hits: u64,
    /// Whole peak files read.
    pub full_reads: u64,
    /// Grown peak files read on from where the last read stopped.
    pub more_reads: u64,
    /// Bytes read from peak files.
    pub bytes_read: u64,
    /// Pyramids dropped to stay under the limit.
    pub evictions: u64,
    /// Background rebuilds started.
    pub rebuilds: u64,
    /// Take journals read (not answered from memory).
    pub journal_reads: u64,
}

/// Where a background rebuild of an overview stands.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Rebuild {
    /// Running (or just started), with its progress in `0.0..=1.0`.
    Running(f32),
    /// It failed for this audio file; it is not tried again until the file changes.
    Failed(String),
    /// It was already built again from this very audio file: use what there is.
    Done,
    /// The service is shutting down.
    Closed,
}

#[derive(Default)]
struct State {
    entries: HashMap<PathBuf, Entry>,
    journals: HashMap<PathBuf, JournalEntry>,
    bytes: usize,
    tick: u64,
    /// Running rebuilds, by peak file.
    jobs: HashMap<PathBuf, Job>,
    /// Rebuilds that failed, by peak file, with the audio file they failed for.
    failed: HashMap<PathBuf, (Stamp, String)>,
    /// Rebuilds that ended well, by peak file, with the audio file they were built from (so a
    /// file that still looks short is never rebuilt over and over).
    built: HashMap<PathBuf, Stamp>,
    closed: bool,
    stats: StoreStats,
}

struct Inner {
    state: Mutex<State>,
    limit: usize,
}

/// The cache (cheap to clone: all clones share it).
#[derive(Clone)]
pub(crate) struct PeakStore {
    inner: Arc<Inner>,
}

impl Default for PeakStore {
    fn default() -> Self {
        Self::with_limit(STORE_LIMIT_BYTES)
    }
}

fn lock(m: &Mutex<State>) -> MutexGuard<'_, State> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl PeakStore {
    /// A store that holds at most `limit` bytes of pyramids.
    pub(crate) fn with_limit(limit: usize) -> Self {
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(State::default()),
                limit,
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn stats(&self) -> StoreStats {
        lock(&self.inner.state).stats
    }

    /// Bytes of pyramids held now.
    #[cfg(test)]
    pub(crate) fn bytes(&self) -> usize {
        lock(&self.inner.state).bytes
    }

    /// Rebuilds running now.
    #[cfg(test)]
    pub(crate) fn running(&self) -> usize {
        lock(&self.inner.state).jobs.len()
    }

    /// The file of track `track` in the take in `dir` (`Ok(None)`: no such track).
    pub(crate) fn track_file(&self, dir: &Path, track: &str) -> Result<Option<String>, String> {
        let journal = dir.join(JOURNAL_FILE);
        let now = stamp(&journal);
        let mut st = lock(&self.inner.state);
        st.tick += 1;
        let tick = st.tick;
        let cached = match (now, st.journals.get_mut(dir)) {
            (Some(now), Some(j)) if j.stamp == now => {
                j.used = tick;
                Some(Arc::clone(&j.tracks))
            }
            _ => None,
        };
        let tracks = match cached {
            Some(t) => t,
            None => {
                st.stats.journal_reads += 1;
                let j = Journal::read(dir).map_err(|e| e.to_string())?;
                let tracks: Arc<Vec<(String, String)>> =
                    Arc::new(j.tracks.into_iter().map(|t| (t.name, t.file)).collect());
                if let Some(now) = now {
                    if st.journals.len() >= JOURNALS_KEPT
                        && !st.journals.contains_key(dir)
                        && let Some(old) = st
                            .journals
                            .iter()
                            .min_by_key(|(_, j)| j.used)
                            .map(|(k, _)| k.clone())
                    {
                        st.journals.remove(&old);
                    }
                    st.journals.insert(
                        dir.to_path_buf(),
                        JournalEntry {
                            stamp: now,
                            tracks: Arc::clone(&tracks),
                            used: tick,
                        },
                    );
                }
                tracks
            }
        };
        Ok(tracks
            .iter()
            .find(|(name, _)| name == track)
            .map(|(_, file)| file.clone()))
    }

    /// The pyramid in `path`, from memory when the file has not changed, read on when it only
    /// grew, read whole otherwise. `None` when there is no (readable) peak file.
    pub(crate) fn pyramid(&self, path: &Path) -> Option<Arc<Pyramid>> {
        let Some(now) = stamp(path) else {
            self.drop_entry(path);
            return None;
        };
        let mut guard = lock(&self.inner.state);
        let st = &mut *guard;
        st.tick += 1;
        let tick = st.tick;
        if let Some(e) = st.entries.get_mut(path) {
            if e.stamp == now {
                e.used = tick;
                st.stats.hits += 1;
                return Some(Arc::clone(&e.pyr));
            }
            // Grown: read only what was added (a take being recorded).
            if !e.log.tail && e.stamp.ino == now.ino && now.len >= e.log.offset {
                let before = e.log.bytes_read;
                let mut log = e.log;
                if Arc::make_mut(&mut e.pyr).read_more(path, &mut log).is_ok() {
                    e.log = log;
                    e.stamp = now;
                    e.used = tick;
                    st.stats.more_reads += 1;
                    st.stats.bytes_read += log.bytes_read - before;
                    let bytes = e.pyr.heap_bytes();
                    st.bytes = st.bytes - e.bytes + bytes;
                    e.bytes = bytes;
                    let pyr = Arc::clone(&e.pyr);
                    Self::evict(st, self.inner.limit, Some(path));
                    return Some(pyr);
                }
            }
        }
        if let Some(old) = st.entries.remove(path) {
            st.bytes -= old.bytes;
        }
        let (pyr, log) = Pyramid::read_log(path).ok()?;
        st.stats.full_reads += 1;
        st.stats.bytes_read += log.bytes_read;
        let pyr = Arc::new(pyr);
        Self::insert(st, self.inner.limit, path, &pyr, now, log, tick);
        Some(pyr)
    }

    fn insert(
        st: &mut State,
        limit: usize,
        path: &Path,
        pyr: &Arc<Pyramid>,
        stamp: Stamp,
        log: PeakLog,
        tick: u64,
    ) {
        let bytes = pyr.heap_bytes();
        if bytes > limit {
            return; // used once, never kept
        }
        if let Some(old) = st.entries.remove(path) {
            st.bytes -= old.bytes;
        }
        st.bytes += bytes;
        st.entries.insert(
            path.to_path_buf(),
            Entry {
                pyr: Arc::clone(pyr),
                stamp,
                log,
                bytes,
                used: tick,
            },
        );
        Self::evict(st, limit, Some(path));
    }

    /// Drops the least recently used pyramids (never `keep`) until the store is under `limit`.
    fn evict(st: &mut State, limit: usize, keep: Option<&Path>) {
        while st.bytes > limit {
            let Some(victim) = st
                .entries
                .iter()
                .filter(|(k, _)| Some(k.as_path()) != keep)
                .min_by_key(|(_, e)| e.used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(e) = st.entries.remove(&victim) {
                st.bytes -= e.bytes;
                st.stats.evictions += 1;
            }
        }
    }

    fn drop_entry(&self, path: &Path) {
        let mut st = lock(&self.inner.state);
        if let Some(e) = st.entries.remove(path) {
            st.bytes -= e.bytes;
        }
    }

    /// Makes sure the overview `pk` of the take in `dir` is being built again from `wav`, and
    /// says how far it is. Starts at most one rebuild per peak file; `ready` is called (on the
    /// rebuild's thread) when the new file is in place. A rebuild that failed is not tried again
    /// until the audio file changes.
    pub(crate) fn rebuild(&self, dir: &Path, wav: &Path, pk: &Path, ready: PeaksReady) -> Rebuild {
        let wav_stamp = stamp(wav);
        let mut st = lock(&self.inner.state);
        if st.closed {
            return Rebuild::Closed;
        }
        if let Some(job) = st.jobs.get(pk) {
            if !job.rebuild.is_finished() {
                return Rebuild::Running(job.rebuild.progress());
            }
            // Ended without reaching `on_done` (it panicked): forget it and start over.
            st.jobs.remove(pk);
        }
        if wav_stamp.is_some() && st.built.get(pk) == wav_stamp.as_ref() {
            return Rebuild::Done;
        }
        if let Some((s, msg)) = st.failed.get(pk) {
            if Some(*s) == wav_stamp {
                return Rebuild::Failed(msg.clone());
            }
            st.failed.remove(pk);
        }
        let weak: Weak<Inner> = Arc::downgrade(&self.inner);
        let key = pk.to_path_buf();
        let done = Box::new(move |res: &nv_record::Result<Option<Pyramid>>| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let mut frames = None;
            let job = {
                let mut st = lock(&inner.state);
                let job = st.jobs.remove(&key);
                match res {
                    Ok(Some(pyr)) => {
                        if let Some(now) = stamp(&key) {
                            st.tick += 1;
                            let tick = st.tick;
                            let log = PeakLog {
                                offset: now.len,
                                tail: true,
                                bytes_read: 0,
                            };
                            let pyr = Arc::new(pyr.clone());
                            Self::insert(&mut st, inner.limit, &key, &pyr, now, log, tick);
                        }
                        if let Some(s) = wav_stamp {
                            st.built.insert(key.clone(), s);
                        }
                        frames = Some(pyr.frames);
                    }
                    Ok(None) => {} // cancelled
                    Err(e) => {
                        if let Some(s) = wav_stamp {
                            st.failed.insert(key.clone(), (s, e.to_string()));
                        }
                    }
                }
                job
            };
            // This is the rebuild's own thread: dropping its handle here leaves it to end.
            drop(job);
            drop(inner);
            if let Some(frames) = frames {
                ready(frames);
            }
        });
        let cancel = Arc::new(AtomicBool::new(false));
        match PeakRebuild::spawn_then(wav, Some(pk.to_path_buf()), cancel, None, Some(done)) {
            Ok(rebuild) => {
                st.stats.rebuilds += 1;
                st.jobs.insert(
                    pk.to_path_buf(),
                    Job {
                        dir: dir.to_path_buf(),
                        rebuild,
                    },
                );
                Rebuild::Running(0.0)
            }
            Err(e) => Rebuild::Failed(e.to_string()),
        }
    }

    /// Forgets everything about the take in `dir` and stops its rebuilds (it is moved to the
    /// Trash, deleted, recovered or continued). Waits for the stopped threads to end.
    pub(crate) fn forget_dir(&self, dir: &Path) {
        let jobs: Vec<Job> = {
            let mut st = lock(&self.inner.state);
            let gone: Vec<PathBuf> = st
                .entries
                .keys()
                .filter(|k| k.starts_with(dir))
                .cloned()
                .collect();
            for k in gone {
                if let Some(e) = st.entries.remove(&k) {
                    st.bytes -= e.bytes;
                }
            }
            st.journals.remove(dir);
            st.failed.retain(|k, _| !k.starts_with(dir));
            st.built.retain(|k, _| !k.starts_with(dir));
            let keys: Vec<PathBuf> = st
                .jobs
                .iter()
                .filter(|(_, j)| j.dir == dir)
                .map(|(k, _)| k.clone())
                .collect();
            keys.iter().filter_map(|k| st.jobs.remove(k)).collect()
        };
        // Outside the lock: a rebuild that is finishing takes it in `on_done`.
        drop(jobs);
    }

    /// Stops every rebuild, waits for the threads and empties the store; nothing new starts.
    pub(crate) fn shutdown(&self) {
        let jobs: Vec<Job> = {
            let mut st = lock(&self.inner.state);
            st.closed = true;
            st.entries.clear();
            st.journals.clear();
            st.bytes = 0;
            st.jobs.drain().map(|(_, j)| j).collect()
        };
        drop(jobs);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_record::peaks::{PeakWriter, peaks_path};
    use nv_record::{CivilTime, SampleFormat, Take, TakeOptions, TrackSpec};
    use std::sync::mpsc;
    use std::time::Duration;

    fn tmp(tag: &str) -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix(&format!("nv-peak-store-{tag}-"))
            .tempdir()
            .unwrap()
    }

    fn signal(frames: usize, seed: u32) -> Vec<f32> {
        let mut x = seed | 1;
        (0..frames)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                (x % 20_000) as f32 / 10_000.0 - 1.0
            })
            .collect()
    }

    #[test]
    fn a_hit_reads_nothing_and_answers_the_same() {
        let t = tmp("hit");
        let pk = t.path().join("a.nvpk");
        let mut w = PeakWriter::create(&pk, 1, 48_000).unwrap();
        w.push(&signal(300_000, 3));
        w.finish().unwrap();
        let store = PeakStore::default();
        let a = store.pyramid(&pk).unwrap();
        let b = store.pyramid(&pk).unwrap();
        assert_eq!(*a, Pyramid::read(&pk).unwrap());
        assert_eq!(a, b);
        let s = store.stats();
        assert_eq!((s.full_reads, s.hits, s.more_reads), (1, 1, 0));
        // Gone: forgotten.
        fs::remove_file(&pk).unwrap();
        assert!(store.pyramid(&pk).is_none());
        assert_eq!(store.bytes(), 0);
    }

    #[test]
    fn a_growing_file_is_read_on_not_again() {
        let t = tmp("grow");
        let pk = t.path().join("rec.nvpk");
        let s = signal(48_000 * 20, 7);
        let mut w = PeakWriter::create(&pk, 1, 48_000).unwrap();
        let store = PeakStore::default();
        let mut last_len = 0;
        for (i, block) in s.chunks(48_000).enumerate() {
            w.push(block);
            w.flush().unwrap();
            let before = store.stats().bytes_read;
            let got = store.pyramid(&pk).unwrap();
            assert_eq!(*got, Pyramid::read(&pk).unwrap(), "after second {i}");
            let len = fs::metadata(&pk).unwrap().len();
            let read = store.stats().bytes_read - before;
            if i > 0 {
                // Only the new records and the header, never the whole file again.
                assert!(read <= len - last_len + 32, "read {read} of {len}");
            }
            last_len = len;
        }
        let fin = w.finish().unwrap();
        assert_eq!(*store.pyramid(&pk).unwrap(), fin);
        let st = store.stats();
        assert_eq!(st.full_reads, 1);
        assert_eq!(st.more_reads, 20);
        // Written over from the start (a new file in the same place): read whole again.
        let mut w = PeakWriter::create(&pk, 1, 48_000).unwrap();
        w.push(&s[..1000]);
        let small = w.finish().unwrap();
        assert_eq!(*store.pyramid(&pk).unwrap(), small);
        assert_eq!(store.stats().full_reads, 2);
    }

    #[test]
    fn the_limit_holds_and_the_least_recently_used_goes_first() {
        let t = tmp("limit");
        let mut paths = Vec::new();
        for i in 0..4 {
            let pk = t.path().join(format!("{i}.nvpk"));
            let mut w = PeakWriter::create(&pk, 1, 48_000).unwrap();
            w.push(&signal(640_000, i + 1));
            w.finish().unwrap();
            paths.push(pk);
        }
        let one = Pyramid::read(&paths[0]).unwrap().heap_bytes();
        let store = PeakStore::with_limit(one * 2 + one / 2);
        store.pyramid(&paths[0]).unwrap();
        store.pyramid(&paths[1]).unwrap();
        store.pyramid(&paths[0]).unwrap(); // 1 is now the oldest
        store.pyramid(&paths[2]).unwrap();
        assert!(store.bytes() <= one * 2 + one / 2);
        assert_eq!(store.stats().evictions, 1);
        let reads = store.stats().full_reads;
        store.pyramid(&paths[0]).unwrap();
        store.pyramid(&paths[2]).unwrap();
        assert_eq!(store.stats().full_reads, reads, "0 and 2 were kept");
        store.pyramid(&paths[1]).unwrap();
        assert_eq!(store.stats().full_reads, reads + 1, "1 was dropped");
        assert!(store.bytes() <= one * 2 + one / 2);
        // A pyramid bigger than the whole limit is used, never kept.
        let tiny = PeakStore::with_limit(one / 2);
        assert!(tiny.pyramid(&paths[3]).is_some());
        assert_eq!(tiny.bytes(), 0);
    }

    #[test]
    fn the_journal_is_read_once_until_it_changes() {
        let t = tmp("journal");
        let dir = t.path().join("take");
        let mut take = Take::create(TakeOptions::new(
            dir.clone(),
            "J",
            48_000,
            CivilTime::from_unix_utc(1_800_000_000),
            vec![TrackSpec {
                name: "TX1".into(),
                file_name: "01 TX1.wav".into(),
                sample_format: SampleFormat::Pcm24,
                channels: 1,
            }],
        ))
        .unwrap();
        take.write(0, &signal(4800, 1)).unwrap();
        take.finish().unwrap();
        let store = PeakStore::default();
        assert_eq!(
            store.track_file(&dir, "TX1").unwrap().as_deref(),
            Some("01 TX1.wav")
        );
        assert_eq!(store.track_file(&dir, "TX2").unwrap(), None);
        assert_eq!(store.stats().journal_reads, 1);
        store.forget_dir(&dir);
        store.track_file(&dir, "TX1").unwrap();
        assert_eq!(store.stats().journal_reads, 2);
    }

    #[test]
    fn a_missing_overview_is_built_once_in_the_background_and_reported() {
        let t = tmp("rebuild");
        let dir = t.path().join("take");
        let mut take = Take::create(TakeOptions::new(
            dir.clone(),
            "R",
            48_000,
            CivilTime::from_unix_utc(1_800_000_000),
            vec![TrackSpec {
                name: "Mix".into(),
                file_name: "Mix.wav".into(),
                sample_format: SampleFormat::Float32,
                channels: 2,
            }],
        ))
        .unwrap();
        take.write(0, &signal(400_000, 5)).unwrap();
        take.finish().unwrap();
        let wav = dir.join("Mix.wav");
        let pk = peaks_path(&dir, "Mix.wav");
        let _ = fs::remove_file(&pk);
        let store = PeakStore::default();
        let (tx, rx) = mpsc::channel();
        let tx2 = tx.clone();
        let first = store.rebuild(&dir, &wav, &pk, Box::new(move |f| tx.send(f).unwrap()));
        let second = store.rebuild(&dir, &wav, &pk, Box::new(move |f| tx2.send(f).unwrap()));
        assert!(matches!(first, Rebuild::Running(_)));
        assert!(matches!(second, Rebuild::Running(_)), "{second:?}");
        assert_eq!(store.stats().rebuilds, 1, "one rebuild per track");
        let frames = rx.recv_timeout(Duration::from_secs(30)).unwrap();
        assert_eq!(frames, 200_000);
        // In place, held in memory, and the thread is gone.
        let reads = store.stats().full_reads;
        let pyr = store.pyramid(&pk).unwrap();
        assert!(pyr.complete);
        assert_eq!(pyr.frames, 200_000);
        assert_eq!(store.stats().full_reads, reads);
        // Built from this audio already: not again.
        assert_eq!(
            store.rebuild(&dir, &wav, &pk, Box::new(|_| {})),
            Rebuild::Done
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while store.running() > 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(store.running(), 0);
        // A broken audio file fails once and is not tried again until it changes.
        let bad = dir.join("bad.wav");
        fs::write(&bad, b"not audio").unwrap();
        let bad_pk = peaks_path(&dir, "bad.wav");
        let r = store.rebuild(&dir, &bad, &bad_pk, Box::new(|_| {}));
        assert!(matches!(r, Rebuild::Running(_)));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let r = store.rebuild(&dir, &bad, &bad_pk, Box::new(|_| {}));
            if let Rebuild::Failed(msg) = r {
                assert!(!msg.is_empty());
                break;
            }
            assert!(std::time::Instant::now() < deadline, "{r:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(store.stats().rebuilds, 2);
        store.shutdown();
        assert_eq!(
            store.rebuild(&dir, &wav, &pk, Box::new(|_| {})),
            Rebuild::Closed
        );
    }

    #[test]
    fn forgetting_a_take_stops_its_rebuild_and_leaves_no_file() {
        let t = tmp("forget");
        let dir = t.path().join("take");
        let mut take = Take::create(TakeOptions::new(
            dir.clone(),
            "F",
            48_000,
            CivilTime::from_unix_utc(1_800_000_000),
            vec![TrackSpec {
                name: "Mix".into(),
                file_name: "Mix.wav".into(),
                sample_format: SampleFormat::Float32,
                channels: 2,
            }],
        ))
        .unwrap();
        for _ in 0..10 {
            take.write(0, &signal(400_000, 9)).unwrap();
        }
        take.finish().unwrap();
        let wav = dir.join("Mix.wav");
        let pk = peaks_path(&dir, "Mix.wav");
        let _ = fs::remove_file(&pk);
        let store = PeakStore::default();
        let (tx, rx) = mpsc::channel();
        assert!(matches!(
            store.rebuild(&dir, &wav, &pk, Box::new(move |f| tx.send(f).unwrap())),
            Rebuild::Running(_)
        ));
        store.forget_dir(&dir);
        // Stopped and joined: nothing runs and no temporary file is left. Unless it had already
        // ended (a fast machine), nothing is announced and no file is written.
        assert_eq!(store.running(), 0);
        match rx.try_recv() {
            Ok(_) => assert!(Pyramid::read(&pk).unwrap().complete),
            Err(_) => {
                assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
                assert!(!pk.exists());
            }
        }
        let tmp_left = fs::read_dir(dir.join("peaks"))
            .map(|d| {
                d.flatten()
                    .any(|e| e.file_name().to_string_lossy().contains(".tmp."))
            })
            .unwrap_or(false);
        assert!(!tmp_left);
    }

    /// Before/after for one waveform lookup of an hour-long track (run with `--release
    /// --ignored --nocapture`): reading the whole peak file per request, as before, against the
    /// store (a hit, and a file that grew by one second).
    #[test]
    #[ignore = "timing, by hand"]
    fn bench_one_hour() {
        use std::time::Instant;
        let t = tmp("bench");
        for (ch, name) in [(1u16, "mono"), (2, "stereo")] {
            let pk = t.path().join(format!("{name}.nvpk"));
            let mut w = PeakWriter::create(&pk, ch, 48_000).unwrap();
            let sec = signal(48_000 * usize::from(ch), 11);
            for _ in 0..3600 {
                w.push(&sec);
                w.flush().unwrap();
            }
            let median = |mut v: Vec<f64>| {
                v.sort_by(f64::total_cmp);
                v[v.len() / 2]
            };
            let spp = 48_000.0 * 3600.0 / 1024.0;
            let before = median(
                (0..9)
                    .map(|_| {
                        let a = Instant::now();
                        let p = Pyramid::read(&pk).unwrap();
                        std::hint::black_box(p.columns(0, 0, spp, 1024));
                        a.elapsed().as_secs_f64() * 1e3
                    })
                    .collect(),
            );
            let store = PeakStore::default();
            store.pyramid(&pk).unwrap();
            let hit = median(
                (0..99)
                    .map(|_| {
                        let a = Instant::now();
                        let p = store.pyramid(&pk).unwrap();
                        std::hint::black_box(p.columns(0, 0, spp, 1024));
                        a.elapsed().as_secs_f64() * 1e3
                    })
                    .collect(),
            );
            let grew = median(
                (0..9)
                    .map(|_| {
                        w.push(&sec);
                        w.flush().unwrap();
                        let a = Instant::now();
                        let p = store.pyramid(&pk).unwrap();
                        std::hint::black_box(p.columns(0, 0, spp, 1024));
                        a.elapsed().as_secs_f64() * 1e3
                    })
                    .collect(),
            );
            let mb = fs::metadata(&pk).unwrap().len() as f64 / 1e6;
            println!(
                "60 min {name} ({mb:.1} MB): whole file per request {before:.3} ms, \
                 store hit {hit:.4} ms, grown by 1 s {grew:.3} ms, held {:.1} MB",
                store.bytes() as f64 / 1e6
            );
        }
    }
}
