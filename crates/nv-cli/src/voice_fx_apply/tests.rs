use super::*;
use nv_ipc::{ProcessingJobResponse, ProcessingStatus, ProcessingStatusResponse, VERSION};
use std::io::{BufReader, BufWriter};
use std::os::unix::net::UnixListener;

fn args(a: &[&str]) -> Result<StudioCommand, String> {
    parse(
        a.iter().map(|s| (*s).to_owned()),
        &mut GlobalFlags::default(),
    )
}

#[test]
fn the_arguments_become_a_job() {
    let StudioCommand::ApplyEffect(ApplyFx::Apply { job, wait }) = args(&[
        "take-1",
        "robot",
        "--amount",
        "70%",
        "--track",
        "01 TX1.wav",
        "--track=TX2",
        "--plain",
        "--no-select",
        "--wait",
    ])
    .unwrap() else {
        panic!()
    };
    assert!(wait && !job.voice_settings && !job.select);
    assert_eq!(
        (job.take.as_str(), job.effect.as_str()),
        ("take-1", "robot")
    );
    assert_eq!(job.amount, Some(70.0));
    assert_eq!(job.tracks, ["01 TX1.wav", "TX2"]);

    let StudioCommand::ApplyEffect(ApplyFx::Apply { job, wait }) =
        args(&["take-1", "deeper"]).unwrap()
    else {
        panic!()
    };
    assert!(!wait && job.voice_settings && job.select && job.amount.is_none());

    assert_eq!(
        args(&["take-1", "off"]).unwrap(),
        StudioCommand::ApplyEffect(ApplyFx::Choose {
            take: "take-1".into(),
            on: false
        })
    );
    for bad in [
        &["take-1"][..],
        &[],
        &["take-1", "robot", "more"],
        &["take-1", "robot", "--amount", "101"],
        &["take-1", "robot", "--amount", "much"],
        &["take-1", "robot", "--loud"],
        &["take-1", "off", "--wait"],
    ] {
        let err = args(bad).unwrap_err();
        assert!(
            err.contains("apply-effect") || err.contains("--amount"),
            "{err}"
        );
    }
}

fn job_in(state: ProcessingState) -> ProcessingJobStatus {
    serde_json::from_value(serde_json::json!({
        "id": "job-1", "kind": "voice-fx", "take": "take-1", "tracks": ["01 TX1.wav", "Mix.wav"],
        "model": "voice-fx", "by": "user", "state": state, "progress": 0.0, "done_s": 0.0,
        "total_s": 1.0, "outputs": ["a.wav", "b.wav"], "note": "The mix was put together again."
    }))
    .unwrap()
}

/// Runs `cmd` against a socket that answers with a job that is done at the second status.
fn run_it(cmd: ApplyFx, end: ProcessingState) -> (io::Result<()>, String, Vec<Request>) {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("s");
    let listener = UnixListener::bind(&sock).unwrap();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = BufWriter::new(stream);
        let (mut seen, mut polls) = (Vec::new(), 0);
        while let Some(req) = nv_ipc::recv::<Request>(&mut reader).unwrap() {
            let resp = match &req {
                Request::Hello { .. } => Response::Hello {
                    version: VERSION,
                    experimental: Default::default(),
                },
                Request::ProcessingStart(_) => Response::ProcessingJob(ProcessingJobResponse {
                    job: job_in(ProcessingState::Queued),
                }),
                Request::ProcessingStatus(_) => {
                    polls += 1;
                    let state = if polls < 2 {
                        ProcessingState::Running
                    } else {
                        end
                    };
                    Response::Processing(ProcessingStatusResponse {
                        status: ProcessingStatus {
                            jobs: vec![job_in(state)],
                            ..ProcessingStatus::default()
                        },
                    })
                }
                other => panic!("unexpected request: {other:?}"),
            };
            seen.push(req);
            nv_ipc::send(&mut writer, &resp).unwrap();
        }
        seen
    });
    let mut client = Client::connect_to(&sock, "cli-test").unwrap();
    let mut out = Vec::new();
    let r = run(cmd, &mut client, false, &mut out);
    drop(client);
    (r, String::from_utf8(out).unwrap(), server.join().unwrap())
}

fn robot(wait: bool) -> ApplyFx {
    ApplyFx::Apply {
        job: VoiceFxApply {
            take: "take-1".into(),
            effect: "robot".into(),
            select: true,
            ..VoiceFxApply::default()
        },
        wait,
    }
}

#[test]
fn it_starts_the_job_as_the_person_and_can_wait_for_it() {
    let (r, text, seen) = run_it(robot(true), ProcessingState::Completed);
    r.unwrap();
    assert!(text.contains("The recording is unchanged"), "{text}");
    assert!(text.contains("The mix was put together again."), "{text}");
    assert!(text.contains("apply-effect take-1 off"), "{text}");
    assert!(seen.iter().any(|r| matches!(
        r,
        Request::ProcessingStart(ProcessingStartRequest {
            job: ProcessingJobSpec::VoiceFx(j),
            by: StudioCaller::User,
        }) if j.effect == "robot"
    )));

    let (r, text, seen) = run_it(robot(false), ProcessingState::Completed);
    r.unwrap();
    assert!(text.contains("--wait"), "{text}");
    assert_eq!(seen.len(), 2, "hello and start only");

    let (r, ..) = run_it(robot(true), ProcessingState::Cancelled);
    assert!(r.unwrap_err().to_string().contains("cancelled"));
}

#[test]
fn off_goes_back_to_the_original() {
    let (r, text, seen) = run_it(
        ApplyFx::Choose {
            take: "take-1".into(),
            on: false,
        },
        ProcessingState::Completed,
    );
    r.unwrap();
    assert!(text.contains("the original"), "{text}");
    assert!(seen.iter().any(|r| matches!(
        r,
        Request::ProcessingStart(ProcessingStartRequest {
            job: ProcessingJobSpec::ChooseVersion { version: Some(v), .. },
            ..
        }) if v == "original"
    )));
}
