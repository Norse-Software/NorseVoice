//! End-to-end Recording Studio edit + per-part export test exercising:
//! `nv-ipc` -> `norse-voiced` -> `norse-voice-engine --audio-fake` (`FakeBackend`) ->
//! `nv-record` (`edits.toml`) -> `nv-export` (per-part WAV normalisation) -> `nv-clean` (EBU R128).
//!
//! No real audio hardware, PipeWire session, or system logind D-Bus is touched.

mod common;

use common::{Temp, binary};
use hound::{SampleFormat as HoundSampleFormat, WavReader};
use nv_clean::{PlatformTarget, evaluate_target, measure_loudness};
use nv_export::preset_by_id;
use nv_ipc::{
    AudioStatus, Client, Event, ExportJobState, ExportJobStatus, ExportWhat, Request, Response,
    StudioCaller, StudioEditOp, StudioStatus, StudioTakeState, StudioTransportState,
};
use nv_record::{EditList, Journal};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const FAKE_SINE_SPEC: &str = "signal=sine,level=-20,channels=2,layout=merged";
const SAMPLE_RATE: u32 = 48_000;
const EXPORT_PRESET: &str = "youtube-voice-wav";

/// Child processes of `pid` (including zombies, so unreaped processes are still caught).
fn children(pid: u32) -> Vec<(u32, String)> {
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc").unwrap().flatten() {
        let Some(child) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some((head, rest)) = stat.rsplit_once(')') else {
            continue;
        };
        let comm = head.split_once('(').map(|x| x.1).unwrap_or("").to_owned();
        let ppid = rest
            .split_whitespace()
            .nth(1)
            .and_then(|p| p.parse::<u32>().ok());
        if ppid == Some(pid) {
            found.push((child, comm));
        }
    }
    found
}

/// Thread names of `pid`, sorted for stable comparison.
fn threads(pid: u32) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(format!("/proc/{pid}/task"))
        .unwrap()
        .flatten()
        .filter_map(|t| fs::read_to_string(t.path().join("comm")).ok())
        .map(|c| c.trim().to_owned())
        .collect();
    names.sort();
    names
}

/// Polls `ok` until it returns `true` or `limit` elapses.
fn eventually(limit: Duration, mut ok: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    ok()
}

struct StudioEnv {
    temp: Temp,
    data_dir: PathBuf,
    music_dir: PathBuf,
}

impl StudioEnv {
    fn new() -> Self {
        let temp = Temp::new();
        let data_dir = temp.0.join("data");
        let music_dir = temp.0.join("music");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(music_dir.join("Norse Voice")).unwrap();
        Self {
            temp,
            data_dir,
            music_dir,
        }
    }

    fn socket(&self) -> PathBuf {
        self.temp.socket()
    }

    fn apply_env(&self, cmd: &mut Command) {
        self.temp.apply_env(cmd);
        cmd.env("XDG_DATA_HOME", &self.data_dir)
            .env("XDG_MUSIC_DIR", &self.music_dir)
            .env("NV_LOGIND_BUS", "off");
    }
}

struct RunningDaemon {
    child: Child,
    socket: PathBuf,
}

impl RunningDaemon {
    fn start(env: &StudioEnv, sim: &str) -> Option<Self> {
        let daemon_bin = binary("norse-voiced")?;
        let engine_bin = binary("norse-voice-engine")?;

        let mut cmd = Command::new(&daemon_bin);
        cmd.args(["--sim", sim, "--no-hardware", "--socket"])
            .arg(env.socket())
            .arg("--usb-root")
            .arg(env.temp.0.join("usb"))
            .arg("--engine")
            .arg(&engine_bin)
            .arg("--audio-fake")
            .arg(FAKE_SINE_SPEC)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        env.apply_env(&mut cmd);

        let child = cmd.spawn().expect("start norse-voiced");
        let mut daemon = Self {
            child,
            socket: env.socket(),
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if UnixStream::connect(&daemon.socket).is_ok() {
                return Some(daemon);
            }
            if let Some(status) = daemon.child.try_wait().unwrap() {
                panic!("norse-voiced exited early: {status}");
            }
            assert!(
                Instant::now() < deadline,
                "norse-voiced did not start listening"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for RunningDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn studio_status_ipc(socket: &Path) -> StudioStatus {
    let mut client = Client::connect_to(socket, "nv-it-studio-status").unwrap();
    match client.call(&Request::StudioStatus).unwrap() {
        Response::StudioStatus { status } => status,
        other => panic!("expected StudioStatus, got {other:?}"),
    }
}

fn audio_status_ipc(socket: &Path) -> AudioStatus {
    let mut client = Client::connect_to(socket, "nv-it-audio-status").unwrap();
    match client.call(&Request::AudioStatus).unwrap() {
        Response::AudioStatus { status } => status,
        other => panic!("expected AudioStatus, got {other:?}"),
    }
}

fn assert_idle(pid: u32, socket: &Path, at_rest: &[String]) {
    assert!(
        eventually(Duration::from_secs(5), || children(pid).is_empty()),
        "expected zero child processes at idle, found {:?}",
        children(pid)
    );
    assert!(
        eventually(Duration::from_secs(5), || threads(pid) == at_rest),
        "expected idle threads {at_rest:?}, found {:?}",
        threads(pid)
    );
    assert!(
        !threads(pid).iter().any(|t| {
            matches!(t.as_str(), "nv-engine" | "nv-record" | "nv-sleep")
                || t.starts_with("nv-export")
        }),
        "recording/engine/export thread still present at idle: {:?}",
        threads(pid)
    );
    let st = audio_status_ipc(socket);
    assert!(!st.running, "engine still marked running: {st:?}");
    assert!(st.nodes.is_empty(), "active nodes remain at idle: {st:?}");
    assert!(
        eventually(Duration::from_secs(2), || threads(pid) == at_rest),
        "status connection thread did not exit: {:?}",
        threads(pid)
    );
}

fn read_pcm24_wav(path: &Path, expected_channels: u16) -> (u32, u64, Vec<f32>) {
    let mut reader = WavReader::open(path).unwrap();
    let spec = reader.spec();
    assert_eq!(
        spec.sample_rate,
        SAMPLE_RATE,
        "unexpected sample rate in {}",
        path.display()
    );
    assert_eq!(
        spec.channels,
        expected_channels,
        "unexpected channel count in {}",
        path.display()
    );
    assert_eq!(
        spec.sample_format,
        HoundSampleFormat::Int,
        "expected PCM int in {}",
        path.display()
    );
    assert_eq!(
        spec.bits_per_sample,
        24,
        "expected 24-bit WAV in {}",
        path.display()
    );
    let frames = u64::from(reader.duration());
    let samples: Vec<f32> = reader
        .samples::<i32>()
        .map(|s| s.unwrap() as f32 / 8_388_607.0)
        .collect();
    assert_eq!(
        samples.len(),
        frames as usize * usize::from(expected_channels),
        "sample count mismatch in {}",
        path.display()
    );
    (spec.sample_rate, frames, samples)
}

#[test]
fn record_cut_split_and_per_part_export_end_to_end() {
    let env = StudioEnv::new();
    let Some(daemon) = RunningDaemon::start(&env, "podmic-usb") else {
        return;
    };
    let pid = daemon.pid();

    // Baseline idle state before any recording or export.
    std::thread::sleep(Duration::from_millis(250));
    let at_rest = threads(pid);
    assert_idle(pid, &daemon.socket, &at_rest);

    // 1. Start a recording via IPC and capture >= 2.5 seconds (120,000 frames @ 48 kHz)
    //    of fake sine audio so cuts, splits, and EBU R128 gating have plenty of frames.
    let mut client = Client::connect_to(&daemon.socket, "nv-it-edit-export").unwrap();
    let Response::StudioTransport { status: started } = client
        .call(&Request::StudioStart {
            name: Some("Edit Export E2E".into()),
            sources: vec!["sim-podmic-usb".into()],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap()
    else {
        panic!("expected StudioTransport from StudioStart");
    };
    assert_eq!(started.state, StudioTransportState::Recording);
    let take_id = started.take_id.expect("take_id");
    let take_dir = started.take_dir.expect("take_dir");

    assert!(
        eventually(Duration::from_secs(3), || {
            children(pid)
                .iter()
                .any(|(_, comm)| comm.starts_with("norse-voice-eng"))
        }),
        "norse-voice-engine did not spawn"
    );
    assert!(
        eventually(Duration::from_secs(8), || {
            let st = studio_status_ipc(&daemon.socket);
            st.state == StudioTransportState::Recording && st.position_frames >= 120_000
        }),
        "recording did not reach 2.5 s (120,000 frames)"
    );

    // 2. Stop recording and verify zero idle engine processes/threads.
    let Response::StudioTransport { status: stopped } = client
        .call(&Request::StudioStop {
            by: StudioCaller::User,
        })
        .unwrap()
    else {
        panic!("expected StudioTransport from StudioStop");
    };
    assert_eq!(stopped.state, StudioTransportState::Stopped);
    drop(client);
    assert_idle(pid, &daemon.socket, &at_rest);

    let journal = Journal::read(&take_dir).unwrap();
    assert_eq!(journal.state, nv_record::TakeState::Complete);
    assert_eq!(journal.rate, SAMPLE_RATE);
    let raw_frames = journal.tracks[0].frames_written;
    assert!(
        raw_frames >= 120_000,
        "expected >= 120,000 raw frames, got {raw_frames}"
    );
    for t in &journal.tracks {
        assert_eq!(t.frames_written, raw_frames);
    }

    // Snapshot raw WAV files and take.toml bytes before any non-destructive edit or export.
    let mut raw_snapshots: BTreeMap<PathBuf, Vec<u8>> = BTreeMap::new();
    for t in &journal.tracks {
        let p = take_dir.join(&t.file);
        raw_snapshots.insert(p.clone(), fs::read(&p).unwrap());
    }
    let raw_journal_bytes = fs::read(take_dir.join("take.toml")).unwrap();

    // 3. Apply non-destructive edits via IPC:
    //    - Cut a middle 0.5 s range [36_000, 60_000) (24_000 frames)
    //    - Split the remaining timeline into two named parts: "Intro" (at 0) and "Body" (at 72_000)
    //      so "Intro" spans [0..36_000] + [60_000..72_000] = 48_000 frames (1.0 s across the cut)
    //      and "Body" spans [72_000..raw_frames] >= 48_000 frames (>= 1.0 s).
    let cut_from = 36_000u64;
    let cut_to = 60_000u64;
    let cut_len = cut_to - cut_from;
    let split_at = 72_000u64;
    let expected_edited_frames = raw_frames - cut_len;

    let mut client = Client::connect_to(&daemon.socket, "nv-it-edit-export").unwrap();
    let Response::StudioEditApplied {
        take: applied_take,
        applied,
    } = client
        .call(&Request::StudioEditApply {
            take: take_id.clone(),
            ops: vec![
                StudioEditOp::Cut {
                    from: cut_from,
                    to: cut_to,
                    why: "you".into(),
                },
                StudioEditOp::Split {
                    at: 0,
                    name: "Intro".into(),
                },
                StudioEditOp::Split {
                    at: split_at,
                    name: "Body".into(),
                },
            ],
            by: StudioCaller::User,
            label: "Cut middle and split into Intro + Body".into(),
            expect_version: Some(0),
        })
        .unwrap()
    else {
        panic!("expected StudioEditApplied");
    };
    assert_eq!(applied_take, take_id);
    assert_eq!(applied.version, 1);
    assert_eq!(applied.edited_frames, expected_edited_frames);

    // Verify StudioGetTake reflects the exact edited frame count and 2 parts.
    let Response::StudioTake { take: detail } = client
        .call(&Request::StudioGetTake {
            take: take_id.clone(),
        })
        .unwrap()
    else {
        panic!("expected StudioTake");
    };
    assert_eq!(detail.summary.state, StudioTakeState::Complete);
    assert_eq!(detail.summary.frames, raw_frames);
    assert_eq!(detail.summary.edited_frames, expected_edited_frames);
    assert!(detail.summary.has_edits);
    assert_eq!(detail.summary.edits_version, Some(1));
    assert_eq!(detail.edits.edited_frames, expected_edited_frames);
    assert_eq!(detail.edits.cuts.len(), 1);
    assert_eq!(detail.edits.cuts[0].from, cut_from);
    assert_eq!(detail.edits.cuts[0].to, cut_to);
    assert_eq!(detail.edits.parts.len(), 2);
    assert_eq!(detail.edits.parts[0].at, 0);
    assert_eq!(detail.edits.parts[0].name, "Intro");
    assert_eq!(detail.edits.parts[1].at, split_at);
    assert_eq!(detail.edits.parts[1].name, "Body");

    // Verify edits.toml persisted on disk and compute PartPlan expectations from nv-record.
    let edits_path = take_dir.join("edits.toml");
    assert!(
        edits_path.is_file(),
        "edits.toml not written at {}",
        edits_path.display()
    );
    let edits = EditList::open(&take_dir, SAMPLE_RATE).unwrap();
    let part_plans = edits.plan_parts(raw_frames, &["Mix"]);
    assert_eq!(part_plans.len(), 2);
    assert_eq!(part_plans[0].name, "Intro");
    assert_eq!(part_plans[0].frames, split_at - cut_len);
    assert_eq!(part_plans[1].name, "Body");
    assert_eq!(part_plans[1].frames, raw_frames - split_at);
    assert_eq!(
        part_plans.iter().map(|p| p.frames).sum::<u64>(),
        expected_edited_frames
    );

    // 4. Subscribe to events, start per-part export via Request::StudioExportStart, and wait
    //    for Event::StudioExportDone + verify StudioExportStatus.
    let mut events = Client::connect_to(&daemon.socket, "nv-it-export-events")
        .unwrap()
        .into_events()
        .unwrap();
    let stopper = events.stopper().unwrap();
    let (tx, rx) = mpsc::channel::<ExportJobStatus>();
    let listener = std::thread::spawn(move || {
        while let Ok(Some(ev)) = events.next_event() {
            if let Event::StudioExportDone { job } = ev {
                let _ = tx.send(*job);
                break;
            }
        }
    });

    let Response::StudioExportJob { job: started_job } = client
        .call(&Request::StudioExportStart {
            take: take_id.clone(),
            preset: Some(EXPORT_PRESET.into()),
            format: None,
            what: ExportWhat::Parts,
            target_dir: None,
            edited: true,
            by: StudioCaller::User,
            base_name: None,
            conflict: None,
            tracks: None,
            range: None,
            split_at_pauses: false,
            loudness_override: None,
            chapter_timestamps: false,
            enhanced: false,
        })
        .unwrap()
    else {
        panic!("expected StudioExportJob from StudioExportStart");
    };
    let job_id = started_job.job_id.clone();

    let done_event = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("timed out waiting for Event::StudioExportDone");
    assert_eq!(done_event.job_id, job_id);
    assert_eq!(done_event.state, ExportJobState::Done);
    assert_eq!(done_event.files.len(), 2);

    let Response::StudioExportJob { job: status_job } = client
        .call(&Request::StudioExportStatus { job_id })
        .unwrap()
    else {
        panic!("expected StudioExportJob from StudioExportStatus");
    };
    assert_eq!(status_job.state, ExportJobState::Done);
    assert_eq!(status_job.files, done_event.files);

    // Close IPC connections before checking zero idle processes/threads.
    stopper.stop();
    let _ = listener.join();
    drop(client);
    assert_idle(pid, &daemon.socket, &at_rest);

    // 5. Verify raw WAV files and take.toml are completely untouched.
    for (path, before) in &raw_snapshots {
        let after = fs::read(path).unwrap();
        assert_eq!(
            &after,
            before,
            "raw WAV file {} was modified by edit/export",
            path.display()
        );
    }
    assert_eq!(
        fs::read(take_dir.join("take.toml")).unwrap(),
        raw_journal_bytes,
        "take.toml was modified by edit/export"
    );

    // Verify exported per-part WAV files on disk: exact frame count, duration, and loudness.
    let preset = preset_by_id(EXPORT_PRESET).expect("youtube-voice-wav preset");
    let target_lufs = preset.settings.loudness.expect("loudness target").lufs_mono;
    let ceiling_dbtp = preset
        .settings
        .loudness
        .expect("loudness target")
        .ceiling_dbtp;
    assert!((target_lufs - (-16.0)).abs() < 1e-6);
    assert!((ceiling_dbtp - (-1.0)).abs() < 1e-6);

    for (idx, (plan, file_out)) in part_plans.iter().zip(status_job.files.iter()).enumerate() {
        assert_eq!(
            file_out.part_name.as_deref(),
            Some(plan.name.as_str()),
            "part {idx} name mismatch"
        );
        assert_eq!(
            file_out.frames, plan.frames,
            "part {} reported frame mismatch",
            plan.name
        );
        assert!(
            file_out.path.is_file(),
            "missing exported file {}",
            file_out.path.display()
        );
        let expected_name = format!("Edit Export E2E - {:02} {}.wav", idx + 1, plan.name);
        assert_eq!(
            file_out.path.file_name().and_then(|n| n.to_str()),
            Some(expected_name.as_str())
        );

        let (rate, wav_frames, samples) = read_pcm24_wav(&file_out.path, 1);
        assert_eq!(
            wav_frames,
            plan.frames,
            "WAV frame count mismatch in {}",
            file_out.path.display()
        );

        let expected_dur_s = plan.frames as f64 / f64::from(SAMPLE_RATE);
        let m = measure_loudness(&samples, 1, rate).unwrap();
        assert!(
            (m.duration_s - expected_dur_s).abs() < 1e-6,
            "duration mismatch for {}: {} vs {}",
            plan.name,
            m.duration_s,
            expected_dur_s
        );
        assert!(
            (m.integrated_lufs - target_lufs).abs() <= 1.0,
            "part {} LUFS {:.2} out of tolerance for {target_lufs:.1} LUFS",
            plan.name,
            m.integrated_lufs
        );
        assert!(
            m.true_peak_dbtp <= ceiling_dbtp,
            "part {} true peak {:.2} dBTP exceeds {ceiling_dbtp:.1} dBTP",
            plan.name,
            m.true_peak_dbtp
        );

        let eval = evaluate_target(&m, PlatformTarget::YoutubeVoice);
        assert!(
            eval.passed,
            "PlatformTarget::YoutubeVoice failed for {}: {:?}",
            plan.name, eval.checks
        );
        assert!(
            m.rms_db > -30.0 && m.sample_peak_db > -25.0,
            "part {} has unexpectedly quiet audio: rms={:.2} dBFS, peak={:.2} dBFS",
            plan.name,
            m.rms_db,
            m.sample_peak_db
        );
        let report = file_out.loudness.expect("export loudness report");
        assert!(report.meets_target, "export report did not meet target");
        eprintln!(
            "verified {} ({}): {} frames ({:.3} s), {:.2} LUFS, {:.2} dBTP",
            plan.name, EXPORT_PRESET, wav_frames, m.duration_s, m.integrated_lufs, m.true_peak_dbtp
        );
    }

    // 6. Also verify per-part export with "youtube-finished-wav" (-14 LUFS, stereo AsSource)
    //    into an explicit directory, confirming worker cleanup again.
    let finished_dir = env.temp.0.join("finished-export");
    fs::create_dir_all(&finished_dir).unwrap();
    let mut client = Client::connect_to(&daemon.socket, "nv-it-edit-export-14").unwrap();
    let mut events = Client::connect_to(&daemon.socket, "nv-it-export-events-14")
        .unwrap()
        .into_events()
        .unwrap();
    let stopper = events.stopper().unwrap();
    let (tx, rx) = mpsc::channel::<ExportJobStatus>();
    let listener = std::thread::spawn(move || {
        while let Ok(Some(ev)) = events.next_event() {
            if let Event::StudioExportDone { job } = ev {
                let _ = tx.send(*job);
                break;
            }
        }
    });

    let Response::StudioExportJob { job: started_14 } = client
        .call(&Request::StudioExportStart {
            take: take_id,
            preset: Some("youtube-finished-wav".into()),
            format: None,
            what: ExportWhat::Parts,
            target_dir: Some(finished_dir),
            edited: true,
            by: StudioCaller::User,
            base_name: None,
            conflict: None,
            tracks: None,
            range: None,
            split_at_pauses: false,
            loudness_override: None,
            chapter_timestamps: false,
            enhanced: false,
        })
        .unwrap()
    else {
        panic!("expected StudioExportJob for youtube-finished-wav");
    };
    let done_14 = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("timed out waiting for youtube-finished-wav StudioExportDone");
    assert_eq!(done_14.job_id, started_14.job_id);
    assert_eq!(done_14.state, ExportJobState::Done);
    assert_eq!(done_14.files.len(), 2);

    stopper.stop();
    let _ = listener.join();
    drop(client);
    assert_idle(pid, &daemon.socket, &at_rest);

    let preset_14 = preset_by_id("youtube-finished-wav").expect("youtube-finished-wav preset");
    let target_14 = preset_14.settings.loudness.expect("loudness");
    for (plan, file_out) in part_plans.iter().zip(done_14.files.iter()) {
        assert_eq!(file_out.frames, plan.frames);
        let (rate, wav_frames, samples) = read_pcm24_wav(&file_out.path, 2);
        assert_eq!(wav_frames, plan.frames);
        let m = measure_loudness(&samples, 2, rate).unwrap();
        assert!(
            (m.integrated_lufs - target_14.lufs_stereo).abs() <= 1.0,
            "part {} LUFS {:.2} out of tolerance for {:.1} LUFS",
            plan.name,
            m.integrated_lufs,
            target_14.lufs_stereo
        );
        assert!(m.true_peak_dbtp <= target_14.ceiling_dbtp);
        let eval = evaluate_target(&m, PlatformTarget::Youtube);
        assert!(eval.passed, "Youtube target failed: {:?}", eval.checks);
        eprintln!(
            "verified {} (youtube-finished-wav): {} frames ({:.3} s), {:.2} LUFS, {:.2} dBTP",
            plan.name, wav_frames, m.duration_s, m.integrated_lufs, m.true_peak_dbtp
        );
    }
}
