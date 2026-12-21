use nv_core::{Capability, ParamKind, Unit, Value, Verification};
use nv_ipc::{
    AudioNode, AudioSource, AudioStatus, AutoPauseConfig, AutoPauseNote, Blocker, BluetoothProfile,
    Client, DeviceSummary, Event, ExportConflictPolicy, ExportFileOutcome, ExportFormatSpec,
    ExportFrameRange, ExportJobState, ExportJobStatus, ExportLoudnessReport, ExportPresetSummary,
    ExportStage, ExportTrackSelection, ExportWhat, LineTake, LineTakesGroup, MAX_REQUEST_LINE,
    MAX_RESPONSE_LINE, MeterPoint, MixerChannelMeters, MixerChannelState, MixerGainReduction,
    MixerParam, MixerParamValue, MixerScale, MixerSlot, MixerStage, MixerState, MixerUnit,
    MonitorMode, MonitorStatus, OutputInfo, OutputKind, ParamState, PauseOrigin, PendingAction,
    PendingConfirmation, PendingState, PlaybackState, PlaybackStatus, ProfileSummary, PrompterMode,
    PrompterState, Request, Response, ResumeMode, StudioAnalysisKind, StudioAnalysisResult,
    StudioCaller, StudioCut, StudioEarlySpeech, StudioEditApplied, StudioEditOp, StudioEditState,
    StudioEditStep, StudioFinding, StudioGain, StudioLoudnessStats, StudioLoudnessTarget,
    StudioMarker, StudioMarkerKind, StudioNewMarker, StudioPart, StudioPause, StudioRoomToneInfo,
    StudioScript, StudioScriptLine, StudioScriptSection, StudioScriptSegment, StudioSilenceEntry,
    StudioSilenceFill, StudioStatus, StudioTakeDetail, StudioTakeState, StudioTakeSummary,
    StudioTargetCheck, StudioTargetCheckItem, StudioTrackInfo, StudioTrackShift,
    StudioTransportState, TransmitterState, VERSION, VoicePresetSummary, WaveformBin,
    read_line_limited, recv, recv_limited, send,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::io::{self, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

// -----------------------------------------------------------------------------------------------
// Helpers & Deterministic PRNG
// -----------------------------------------------------------------------------------------------

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_socket_dir() -> TempDir {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "nv-ipc-robust-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    TempDir(dir)
}

/// Deterministic SplitMix64 PRNG for property-like generation without external dependencies.
#[derive(Clone)]
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn next_u32(&mut self) -> u32 {
        (self.next_u64() >> 32) as u32
    }

    fn next_u16(&mut self) -> u16 {
        (self.next_u64() >> 48) as u16
    }

    fn next_u8(&mut self) -> u8 {
        (self.next_u64() >> 56) as u8
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        if bound == 0 {
            0
        } else {
            (self.next_u64() as usize) % bound
        }
    }

    fn next_bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }

    fn pick<'a, T>(&mut self, slice: &'a [T]) -> &'a T {
        let idx = self.next_usize(slice.len());
        &slice[idx]
    }

    fn opt<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> Option<T> {
        if self.next_bool() {
            Some(f(self))
        } else {
            None
        }
    }

    fn finite_f32(&mut self) -> f32 {
        const EDGE_F32: &[f32] = &[
            0.0,
            -0.0,
            1.0,
            -1.0,
            0.5,
            -18.5,
            -120.0,
            48_000.0,
            f32::MIN_POSITIVE,
            -f32::MIN_POSITIVE,
            1e12,
            -1e12,
            f32::MAX,
            f32::MIN,
        ];
        if self.next_usize(4) == 0 {
            *self.pick(EDGE_F32)
        } else {
            // Exact binary fractions so PartialEq round-trips without 1-ULP parser drift.
            let num = (self.next_u32() % 200_000) as i32 - 100_000;
            (num as f32) / 16.0
        }
    }

    fn finite_f64(&mut self) -> f64 {
        const EDGE_F64: &[f64] = &[
            0.0,
            -0.0,
            1.0,
            -1.0,
            123.5,
            -60.25,
            f64::MIN_POSITIVE,
            -f64::MIN_POSITIVE,
            1e15,
            -1e15,
            f64::MAX,
            f64::MIN,
        ];
        if self.next_usize(4) == 0 {
            *self.pick(EDGE_F64)
        } else {
            let num = (self.next_u32() % 2_000_000) as i64 - 1_000_000;
            (num as f64) / 32.0
        }
    }

    fn edge_u64(&mut self) -> u64 {
        const EDGE: &[u64] = &[0, 1, 2, 48_000, 1_000_000, u32::MAX as u64, u64::MAX];
        if self.next_usize(3) == 0 {
            *self.pick(EDGE)
        } else {
            self.next_u64()
        }
    }

    fn edge_i64(&mut self) -> i64 {
        const EDGE: &[i64] = &[i64::MIN, -48_000, -1, 0, 1, 48_000, i64::MAX];
        if self.next_usize(3) == 0 {
            *self.pick(EDGE)
        } else {
            self.next_u64() as i64
        }
    }

    fn edge_string(&mut self) -> String {
        const SAMPLES: &[&str] = &[
            "",
            " ",
            "\t\r\n",
            "take-1",
            "pw:alsa_input.usb-mic",
            "voice-eq.presence",
            "Norse Voice / æøå ÆØÅ",
            "line with \"quotes\" and \\slashes\\",
            "ctrl-\u{0000}-\u{0007}-\u{001b}",
            "emoji-🎙️-🎧",
        ];
        if self.next_usize(5) == 0 {
            let len = self.next_usize(128) + 1;
            let mut s = String::with_capacity(len);
            for _ in 0..len {
                let c = match self.next_usize(4) {
                    0 => b'a' + (self.next_u8() % 26),
                    1 => b'0' + (self.next_u8() % 10),
                    2 => b'-',
                    _ => b'_',
                };
                s.push(c as char);
            }
            s
        } else {
            (*self.pick(SAMPLES)).to_owned()
        }
    }

    fn edge_path(&mut self) -> PathBuf {
        PathBuf::from(self.edge_string())
    }
}

fn assert_recv_err_no_panic<T: DeserializeOwned + std::fmt::Debug>(bytes: &[u8], context: &str) {
    let res = catch_unwind(AssertUnwindSafe(|| {
        let mut reader = BufReader::new(bytes);
        recv::<T>(&mut reader)
    }));
    match res {
        Ok(Err(_)) => {}
        Ok(Ok(val)) => panic!("{context}: expected Err, got Ok({val:?})"),
        Err(_) => panic!("{context}: panicked while decoding malformed input"),
    }
}

fn assert_recv_limited_err_no_panic<T: DeserializeOwned + std::fmt::Debug>(
    bytes: &[u8],
    max: usize,
    context: &str,
) {
    let res = catch_unwind(AssertUnwindSafe(|| {
        let mut reader = BufReader::new(bytes);
        recv_limited::<T>(&mut reader, max)
    }));
    match res {
        Ok(Err(_)) => {}
        Ok(Ok(val)) => panic!("{context}: expected Err, got Ok({val:?})"),
        Err(_) => panic!("{context}: panicked while decoding limited input"),
    }
}

fn assert_serde_err_no_panic<T: DeserializeOwned + std::fmt::Debug>(json: &str, context: &str) {
    let res = catch_unwind(AssertUnwindSafe(|| serde_json::from_str::<T>(json)));
    match res {
        Ok(Err(_)) => {}
        Ok(Ok(val)) => panic!("{context}: expected Err for {json:?}, got Ok({val:?})"),
        Err(_) => panic!("{context}: panicked on {json:?}"),
    }
}

// -----------------------------------------------------------------------------------------------
// 1. Framing, Byte-Level Corruption, Recursion Bombs & Size Limits
// -----------------------------------------------------------------------------------------------

#[test]
fn empty_and_whitespace_lines_never_panic_and_return_cleanly() {
    // True EOF returns Ok(None).
    assert_eq!(
        recv::<Request>(&mut BufReader::new(&b""[..])).unwrap(),
        None
    );
    assert_eq!(
        recv::<Response>(&mut BufReader::new(&b""[..])).unwrap(),
        None
    );
    assert_eq!(recv::<Event>(&mut BufReader::new(&b""[..])).unwrap(), None);

    // Empty / whitespace-only lines are invalid JSON lines, never Ok(None) or panics.
    for line in [&b"\n"[..], &b"\r\n"[..], &b"   \n"[..], &b"\t  \r\n"[..]] {
        assert_recv_err_no_panic::<Request>(line, "whitespace request");
        assert_recv_err_no_panic::<Response>(line, "whitespace response");
        assert_recv_err_no_panic::<Event>(line, "whitespace event");
    }
}

#[test]
fn truncated_json_at_every_byte_boundary_fails_cleanly() {
    let valid_lines = [
        serde_json::to_string(&Request::StudioStart {
            name: Some("Take 1".into()),
            sources: vec!["usb-3-2".into()],
            count_in_secs: Some(3.0),
            by: StudioCaller::Agent,
            confirm_token: None,
        })
        .unwrap(),
        serde_json::to_string(&Response::StudioEditApplied {
            take: "take-1".into(),
            applied: StudioEditApplied {
                version: 2,
                step: 1,
                by: StudioCaller::User,
                label: "Cut".into(),
                edited_frames: 48_000,
            },
        })
        .unwrap(),
        serde_json::to_string(&Event::StudioExportProgress {
            job_id: "job-1".into(),
            stage: ExportStage::Encoding,
            fraction: 0.25,
        })
        .unwrap(),
    ];

    // Every strict non-empty prefix (with and without newline) must fail cleanly without panic.
    for (idx, full) in valid_lines.iter().enumerate() {
        let bytes = full.as_bytes();
        for cut in 1..bytes.len() {
            let prefix = &bytes[..cut];
            let mut with_nl = prefix.to_vec();
            with_nl.push(b'\n');

            match idx {
                0 => {
                    assert_recv_err_no_panic::<Request>(prefix, "truncated request");
                    assert_recv_err_no_panic::<Request>(&with_nl, "truncated request + nl");
                }
                1 => {
                    assert_recv_err_no_panic::<Response>(prefix, "truncated response");
                    assert_recv_err_no_panic::<Response>(&with_nl, "truncated response + nl");
                }
                _ => {
                    assert_recv_err_no_panic::<Event>(prefix, "truncated event");
                    assert_recv_err_no_panic::<Event>(&with_nl, "truncated event + nl");
                }
            }
        }
    }
}

#[test]
fn trailing_garbage_and_concatenated_objects_on_one_line_are_rejected() {
    let req_cases = [
        b"{\"op\":\"studio-status\"} garbage\n".as_slice(),
        b"{\"op\":\"studio-status\"}{\"op\":\"studio-status\"}\n".as_slice(),
        b"{\"op\":\"studio-status\"},\n".as_slice(),
        b"{\"op\":\"studio-status\"} null\n".as_slice(),
        b"{\"op\":\"studio-status\"} 0\n".as_slice(),
    ];
    for case in req_cases {
        assert_recv_err_no_panic::<Request>(case, "trailing garbage request");
    }

    let resp_cases = [
        b"{\"ok\":\"subscribed\"} extra\n".as_slice(),
        b"{\"ok\":\"subscribed\"}{\"ok\":\"subscribed\"}\n".as_slice(),
    ];
    for case in resp_cases {
        assert_recv_err_no_panic::<Response>(case, "trailing garbage response");
    }

    let ev_cases = [
        b"{\"event\":\"profiles-changed\"} !\n".as_slice(),
        b"{\"event\":\"profiles-changed\"}{\"event\":\"profiles-changed\"}\n".as_slice(),
    ];
    for case in ev_cases {
        assert_recv_err_no_panic::<Event>(case, "trailing garbage event");
    }
}

#[test]
fn nul_bytes_control_chars_and_non_utf8_bytes_return_err_never_panic() {
    // Raw NUL bytes in framing or unescaped inside JSON strings must error.
    let nul_cases: &[&[u8]] = &[
        b"\0\n",
        b"{\"op\":\"studio-status\"}\0\n",
        b"{\"op\":\"studio-get-take\",\"take\":\"a\0b\"}\n",
        b"{\"op\":\"studio-get-take\",\"take\":\"a\x01b\"}\n",
        b"{\"op\":\"studio-get-take\",\"take\":\"a\x1fb\"}\n",
        b"{\"op\":\"studio-get-take\",\"take\":\"line\nbreak\"}\n",
    ];
    for case in nul_cases {
        assert_recv_err_no_panic::<Request>(case, "raw NUL / control byte request");
    }

    // Escaped \u0000 and control chars inside JSON string are valid JSON and round-trip cleanly.
    let req = Request::StudioGetTake {
        take: "a\0b\x07c\x1bd".into(),
    };
    let mut wire = Vec::new();
    send(&mut wire, &req).unwrap();
    let back: Request = recv(&mut BufReader::new(&wire[..])).unwrap().unwrap();
    assert_eq!(back, req);

    // Non-UTF8 byte sequences must fail with InvalidData, never panic.
    let bad_utf8: &[&[u8]] = &[
        b"\xff\n",
        b"\x80\x81\n",
        b"{\"op\":\"studio-get-take\",\"take\":\"\xff\xfe\"}\n",
        b"{\"op\":\"studio-status\"}\xf0\x9f\n",
        b"{\"ok\":\"subscribed\",\"x\":\"\xc3\x28\"}\n",
        b"{\"event\":\"profiles-changed\"}\xfe\n",
    ];
    for bytes in bad_utf8 {
        let err_req = recv::<Request>(&mut BufReader::new(*bytes)).unwrap_err();
        assert_eq!(err_req.kind(), io::ErrorKind::InvalidData);
        let err_resp = recv::<Response>(&mut BufReader::new(*bytes)).unwrap_err();
        assert_eq!(err_resp.kind(), io::ErrorKind::InvalidData);
        let err_ev = recv::<Event>(&mut BufReader::new(*bytes)).unwrap_err();
        assert_eq!(err_ev.kind(), io::ErrorKind::InvalidData);
    }
}

#[test]
fn deeply_nested_json_recursion_bombs_are_rejected_without_stack_overflow() {
    for depth in [150_usize, 500, 5_000, 30_000] {
        // Nested arrays: [[[...]]]
        let mut arr = Vec::with_capacity(depth * 2 + 2);
        arr.resize(depth, b'[');
        arr.resize(depth * 2, b']');
        arr.push(b'\n');
        assert_recv_err_no_panic::<Request>(&arr, "nested arrays request");
        assert_recv_err_no_panic::<Response>(&arr, "nested arrays response");
        assert_recv_err_no_panic::<Event>(&arr, "nested arrays event");

        // Nested objects inside a valid-looking Request envelope:
        // {"op":"set","device":"d","param":"p","value":{"a":{"a":...}}}
        let prefix = br#"{"op":"set","device":"d","param":"p","value":"#;
        let step = br#"{"a":"#;
        let mut obj = Vec::with_capacity(prefix.len() + depth * (step.len() + 1) + 4);
        obj.extend_from_slice(prefix);
        for _ in 0..depth {
            obj.extend_from_slice(step);
        }
        obj.extend_from_slice(b"1");
        obj.resize(obj.len() + depth, b'}');
        obj.extend_from_slice(b"}\n");

        // If within MAX_REQUEST_LINE, serde_json recursion limit catches it cleanly;
        // if larger than MAX_REQUEST_LINE, recv_limited rejects the line length cleanly.
        assert_recv_limited_err_no_panic::<Request>(
            &obj,
            MAX_REQUEST_LINE,
            "nested object in request",
        );
        assert_recv_err_no_panic::<Request>(&obj, "nested object in request default limit");
    }
}

#[test]
fn oversized_lines_and_huge_arrays_respect_limits_without_panicking() {
    // Exact boundary behavior for read_line_limited and recv_limited.
    let limit = 128;
    let exact_valid = serde_json::to_string(&Request::StudioStatus).unwrap();
    assert!(exact_valid.len() < limit);

    let mut padded_ok = br#"{"op":"studio-status","pad":""#.to_vec();
    let pad_len = limit - padded_ok.len() - 3; // `"` + `}` + `\n`
    padded_ok.extend(std::iter::repeat_n(b'a', pad_len));
    padded_ok.extend_from_slice(b"\"}\n");
    assert_eq!(padded_ok.len(), limit);
    let parsed: Request = recv_limited(&mut BufReader::new(&padded_ok[..]), limit)
        .unwrap()
        .unwrap();
    assert_eq!(parsed, Request::StudioStatus);

    // One byte over limit fails with InvalidData.
    let mut over_by_one = br#"{"op":"studio-status","pad":""#.to_vec();
    over_by_one.extend(std::iter::repeat_n(b'a', pad_len + 1));
    over_by_one.extend_from_slice(b"\"}\n");
    assert_eq!(over_by_one.len(), limit + 1);
    let err = recv_limited::<Request>(&mut BufReader::new(&over_by_one[..]), limit).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);

    // Exactly `limit` bytes WITHOUT newline fails with InvalidData (cannot distinguish truncated vs oversized).
    let no_nl = vec![b' '; limit];
    let mut scratch = String::new();
    let err = read_line_limited(&mut BufReader::new(&no_nl[..]), &mut scratch, limit).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(scratch.is_empty());

    // Oversized against MAX_REQUEST_LINE (64 KiB) and MAX_RESPONSE_LINE (4 MiB).
    let over_req = vec![b'x'; MAX_REQUEST_LINE + 1];
    let err =
        recv_limited::<Request>(&mut BufReader::new(&over_req[..]), MAX_REQUEST_LINE).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);

    let over_resp = vec![b'x'; MAX_RESPONSE_LINE + 1];
    let err = recv::<Response>(&mut BufReader::new(&over_resp[..])).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);

    // Huge valid JSON array within MAX_RESPONSE_LINE parses cleanly without panic.
    let huge_sources: Vec<String> = (0..10_000).map(|i| format!("pw:src-{i}")).collect();
    let big_req = Request::StudioStart {
        name: Some("Big".into()),
        sources: huge_sources,
        count_in_secs: None,
        by: StudioCaller::User,
        confirm_token: None,
    };
    let mut big_wire = Vec::new();
    send(&mut big_wire, &big_req).unwrap();
    assert!(big_wire.len() > MAX_REQUEST_LINE);
    assert!(big_wire.len() < MAX_RESPONSE_LINE);

    // Server limit rejects it cleanly; response limit accepts it cleanly.
    let err =
        recv_limited::<Request>(&mut BufReader::new(&big_wire[..]), MAX_REQUEST_LINE).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    let decoded: Request = recv(&mut BufReader::new(&big_wire[..])).unwrap().unwrap();
    assert_eq!(decoded, big_req);

    // Huge malformed array inside JSON fails cleanly.
    let mut bad_array = br#"{"op":"studio-start","sources":["#.to_vec();
    for i in 0..5_000 {
        if i > 0 {
            bad_array.push(b',');
        }
        bad_array.extend_from_slice(b"123");
    }
    bad_array.extend_from_slice(b"]}\n");
    assert_recv_err_no_panic::<Request>(&bad_array, "huge array of wrong element type");
}

#[test]
fn non_finite_floats_on_send_never_panic_and_wire_nulls_fail_required_fields() {
    // serde_json serializes non-finite floats as JSON `null`, never panicking; receiving into a
    // required f32/f64 field then cleanly fails with InvalidData.
    let non_finite_required = [
        Request::StudioMixerSet {
            channel: "c1".into(),
            param: "trim.gain".into(),
            value: f32::NAN,
            by: StudioCaller::User,
        },
        Request::StudioMixerSet {
            channel: "c1".into(),
            param: "trim.gain".into(),
            value: f32::INFINITY,
            by: StudioCaller::User,
        },
        Request::StudioMixerSet {
            channel: "c1".into(),
            param: "trim.gain".into(),
            value: f32::NEG_INFINITY,
            by: StudioCaller::User,
        },
    ];
    for req in &non_finite_required {
        let mut out = Vec::new();
        let res = catch_unwind(AssertUnwindSafe(|| send(&mut out, req)));
        assert!(res.unwrap().is_ok(), "send must not panic for {req:?}");
        assert_recv_err_no_panic::<Request>(&out, "null float from non-finite send");
    }

    let ev = Event::Meter {
        device: "d1".into(),
        t: f64::NAN,
        points: vec![],
    };
    let mut out = Vec::new();
    send(&mut out, &ev).unwrap();
    assert_recv_err_no_panic::<Event>(&out, "null f64 in Event::Meter");

    let mon_nan = Event::MonitorStatus {
        status: Box::new(MonitorStatus {
            device: "d1".into(),
            enabled: true,
            mode: MonitorMode::Direct,
            level_db: f32::NAN,
            headphones_confirmed: true,
            feedback_tripped: false,
            latency_ms: Some(f32::INFINITY),
            output: None,
            warnings: vec![],
            blocked_reason: None,
            requested_quantum: Some(256),
            actual_quantum: None,
            realtime_priority: Some(false),
            lower_delay_available: Some(false),
        }),
    };
    out.clear();
    send(&mut out, &mon_nan).unwrap();
    assert_recv_err_no_panic::<Event>(&out, "null f32 in Event::MonitorStatus");

    // Optional float field with NaN serializes as `null` -> decodes back as `None`, no panic.
    let opt_req = Request::StudioStart {
        name: None,
        sources: vec![],
        count_in_secs: Some(f32::NAN),
        by: StudioCaller::User,
        confirm_token: None,
    };
    out.clear();
    send(&mut out, &opt_req).unwrap();
    let decoded: Request = recv(&mut BufReader::new(&out[..])).unwrap().unwrap();
    assert!(matches!(
        decoded,
        Request::StudioStart {
            count_in_secs: None,
            ..
        }
    ));
}

// -----------------------------------------------------------------------------------------------
// 2. Unknown Tags, Unknown Enum Strings, Missing Fields & Wrong Field Types
// -----------------------------------------------------------------------------------------------

#[test]
fn unknown_and_invalid_enum_strings_are_rejected_for_all_studio_enums() {
    let bad_enum_values = [
        r#""""#,
        r#""bogus-variant""#,
        r#""YOU""#,
        r#""Assistant""#,
        r#""pick_up""#,
        r#""fixed_speed""#,
        r#""TRACKS""#,
        r#"null"#,
        r#"true"#,
        r#"0"#,
        r#"-1"#,
        r#"[]"#,
        r#"{}"#,
    ];

    for bad in bad_enum_values {
        assert_serde_err_no_panic::<StudioCaller>(bad, "StudioCaller");
        assert_serde_err_no_panic::<PauseOrigin>(bad, "PauseOrigin");
        assert_serde_err_no_panic::<ResumeMode>(bad, "ResumeMode");
        assert_serde_err_no_panic::<PrompterMode>(bad, "PrompterMode");
        assert_serde_err_no_panic::<ExportWhat>(bad, "ExportWhat");
        assert_serde_err_no_panic::<StudioTransportState>(bad, "StudioTransportState");
        assert_serde_err_no_panic::<StudioMarkerKind>(bad, "StudioMarkerKind");
        assert_serde_err_no_panic::<StudioTakeState>(bad, "StudioTakeState");
        assert_serde_err_no_panic::<PendingState>(bad, "PendingState");
        assert_serde_err_no_panic::<StudioSilenceFill>(bad, "StudioSilenceFill");
        assert_serde_err_no_panic::<MixerStage>(bad, "MixerStage");
        assert_serde_err_no_panic::<MixerUnit>(bad, "MixerUnit");
        assert_serde_err_no_panic::<MixerScale>(bad, "MixerScale");
        assert_serde_err_no_panic::<MixerSlot>(bad, "MixerSlot");
        assert_serde_err_no_panic::<ExportStage>(bad, "ExportStage");
        assert_serde_err_no_panic::<ExportJobState>(bad, "ExportJobState");
        assert_serde_err_no_panic::<Blocker>(bad, "Blocker");
        assert_serde_err_no_panic::<OutputKind>(bad, "OutputKind");
        assert_serde_err_no_panic::<MonitorMode>(bad, "MonitorMode");
        assert_serde_err_no_panic::<BluetoothProfile>(bad, "BluetoothProfile");
        assert_serde_err_no_panic::<PlaybackStatus>(bad, "PlaybackStatus");
    }

    // `"unknown"` is valid only for `OutputKind::Unknown` and `BluetoothProfile::Unknown`, never
    // for any other studio enum.
    assert_eq!(
        serde_json::from_str::<OutputKind>(r#""unknown""#).unwrap(),
        OutputKind::Unknown
    );
    assert_eq!(
        serde_json::from_str::<BluetoothProfile>(r#""unknown""#).unwrap(),
        BluetoothProfile::Unknown
    );
    assert_serde_err_no_panic::<MonitorMode>(r#""unknown""#, "MonitorMode unknown");
    assert_serde_err_no_panic::<PlaybackStatus>(r#""unknown""#, "PlaybackStatus unknown");
    assert_serde_err_no_panic::<StudioCaller>(r#""unknown""#, "StudioCaller unknown");
    assert_serde_err_no_panic::<PauseOrigin>(r#""unknown""#, "PauseOrigin unknown");
    assert_serde_err_no_panic::<ResumeMode>(r#""unknown""#, "ResumeMode unknown");
    assert_serde_err_no_panic::<PrompterMode>(r#""unknown""#, "PrompterMode unknown");
    assert_serde_err_no_panic::<ExportWhat>(r#""unknown""#, "ExportWhat unknown");

    // Also verify all valid aliases for StudioCaller and PauseOrigin still work.
    assert_eq!(
        serde_json::from_str::<StudioCaller>(r#""you""#).unwrap(),
        StudioCaller::User
    );
    assert_eq!(
        serde_json::from_str::<StudioCaller>(r#""user""#).unwrap(),
        StudioCaller::User
    );
    assert_eq!(
        serde_json::from_str::<StudioCaller>(r#""assistant""#).unwrap(),
        StudioCaller::Agent
    );
    assert_eq!(
        serde_json::from_str::<StudioCaller>(r#""agent""#).unwrap(),
        StudioCaller::Agent
    );

    assert_eq!(
        serde_json::from_str::<PauseOrigin>(r#""you""#).unwrap(),
        PauseOrigin::You
    );
    assert_eq!(
        serde_json::from_str::<PauseOrigin>(r#""user""#).unwrap(),
        PauseOrigin::You
    );
    assert_eq!(
        serde_json::from_str::<PauseOrigin>(r#""auto""#).unwrap(),
        PauseOrigin::Auto
    );
    assert_eq!(
        serde_json::from_str::<PauseOrigin>(r#""assistant""#).unwrap(),
        PauseOrigin::Assistant
    );
    assert_eq!(
        serde_json::from_str::<PauseOrigin>(r#""agent""#).unwrap(),
        PauseOrigin::Assistant
    );
}

#[test]
fn tagged_studio_enums_reject_unknown_tags_missing_fields_and_wrong_types() {
    // StudioAnalysisKind
    let bad_analysis = [
        r#"{}"#,
        r#"{"kind":""}"#,
        r#"{"kind":"unknown-analysis"}"#,
        r#"{"kind":123}"#,
        r#"{"kind":null}"#,
        r#"{"kind":"tighten-pauses"}"#,
        r#"{"kind":"tighten-pauses","longer_than_s":0.5}"#,
        r#"{"kind":"tighten-pauses","longer_than_s":"0.5","to_s":0.2}"#,
        r#"{"kind":"reduce-breaths"}"#,
        r#"{"kind":"reduce-breaths","db":"-6"}"#,
        r#"{"kind":"room-tone"}"#,
        r#"{"kind":"room-tone","on":"yes"}"#,
        r#"{"kind":"check-target"}"#,
        r#"{"kind":"check-target","target":42}"#,
        r#"{"kind":"match-voice"}"#,
        r#"{"kind":"match-voice","reference_take":null}"#,
        r#"{"kind":"breaths","from":-1}"#,
        r#"{"kind":"fix-pops","ids":"pop-1"}"#,
    ];
    for json in bad_analysis {
        assert_serde_err_no_panic::<StudioAnalysisKind>(json, "StudioAnalysisKind");
    }

    // StudioEditOp
    let bad_edit_ops = [
        r#"{}"#,
        r#"{"op":""}"#,
        r#"{"op":"delete-everything"}"#,
        r#"{"op":true}"#,
        r#"{"op":"cut"}"#,
        r#"{"op":"cut","from":0}"#,
        r#"{"op":"cut","from":-1,"to":10}"#,
        r#"{"op":"cut","from":0,"to":"10"}"#,
        r#"{"op":"restore"}"#,
        r#"{"op":"restore","id":1}"#,
        r#"{"op":"restore-range","from":0}"#,
        r#"{"op":"split","at":0}"#,
        r#"{"op":"split","name":"Part 1"}"#,
        r#"{"op":"remove-part"}"#,
        r#"{"op":"remove-part","at":-5}"#,
        r#"{"op":"rename-part","at":0}"#,
        r#"{"op":"silence","track":"t","from":0,"to":10}"#,
        r#"{"op":"silence","track":"t","from":0,"to":10,"fill":"white-noise"}"#,
        r#"{"op":"remove-silence"}"#,
        r#"{"op":"shift","track":"t"}"#,
        r#"{"op":"shift","track":"t","samples":18446744073709551615}"#,
        r#"{"op":"shift","track":"t","samples":1.5}"#,
    ];
    for json in bad_edit_ops {
        assert_serde_err_no_panic::<StudioEditOp>(json, "StudioEditOp");
    }

    // PendingAction
    let bad_pending_actions = [
        r#"{}"#,
        r#"{"kind":""}"#,
        r#"{"kind":"format-disk"}"#,
        r#"{"kind":99}"#,
        r#"{"kind":"start-recording","sources":"mic"}"#,
        r#"{"kind":"start-recording","count_in_secs":"3"}"#,
        r#"{"kind":"resume-recording","mode":"backward"}"#,
        r#"{"kind":"resume-recording","pick_up_from":-1}"#,
        r#"{"kind":"continue-take"}"#,
        r#"{"kind":"continue-take","take":123}"#,
        r#"{"kind":"overwrite-voice-preset","id":"a"}"#,
        r#"{"kind":"trash-take"}"#,
        r#"{"kind":"trash-take","take":null}"#,
    ];
    for json in bad_pending_actions {
        assert_serde_err_no_panic::<PendingAction>(json, "PendingAction");
    }

    // StudioLoudnessTarget & ExportFormatSpec
    let bad_targets = [
        r#"{}"#,
        r#"{"kind":"unknown"}"#,
        r#"{"kind":"lufs","integrated_lufs":-16.0}"#,
        r#"{"kind":"rms","rms_db":-20.0}"#,
    ];
    for json in bad_targets {
        assert_serde_err_no_panic::<StudioLoudnessTarget>(json, "StudioLoudnessTarget");
    }

    let bad_formats = [
        r#"{}"#,
        r#"{"format":"wma"}"#,
        r#"{"format":"wav"}"#,
        r#"{"format":"wav","bits":256}"#,
        r#"{"format":"wav","bits":-16}"#,
        r#"{"format":"mp3","kbps":70000}"#,
        r#"{"format":"mp3","kbps":"192"}"#,
    ];
    for json in bad_formats {
        assert_serde_err_no_panic::<ExportFormatSpec>(json, "ExportFormatSpec");
    }
}

#[test]
fn top_level_request_response_event_reject_unknown_tags_missing_fields_and_wrong_types() {
    let bad_requests = [
        r#"{}"#,
        r#"[]"#,
        r#"null"#,
        r#"123"#,
        r#""studio-status""#,
        r#"{"op":""}"#,
        r#"{"op":"studio-future-v9"}"#,
        r#"{"op":42}"#,
        r#"{"op":null}"#,
        // Missing required fields
        r#"{"op":"hello","version":4}"#,
        r#"{"op":"hello","client":"cli"}"#,
        r#"{"op":"state"}"#,
        r#"{"op":"set","device":"d","param":"p"}"#,
        r#"{"op":"studio-continue-take"}"#,
        r#"{"op":"studio-request-continue-take"}"#,
        r#"{"op":"studio-set-auto-pause"}"#,
        r#"{"op":"studio-get-take"}"#,
        r#"{"op":"studio-recover-take"}"#,
        r#"{"op":"studio-get-waveform","take":"t","track":"x","from_frame":0,"to_frame":10}"#,
        r#"{"op":"studio-add-take-marker","take":"t"}"#,
        r#"{"op":"studio-remove-take-marker","take":"t"}"#,
        r#"{"op":"studio-confirm-pending"}"#,
        r#"{"op":"studio-reject-pending"}"#,
        r#"{"op":"studio-edit-apply","take":"t","ops":[]}"#,
        r#"{"op":"studio-edit-undo"}"#,
        r#"{"op":"studio-edit-redo"}"#,
        r#"{"op":"studio-edit-history"}"#,
        r#"{"op":"studio-edit-revert-agent-since","take":"t"}"#,
        r#"{"op":"studio-mixer-set","channel":"c","param":"p"}"#,
        r#"{"op":"studio-mixer-set-stage","channel":"c","stage":"trim"}"#,
        r#"{"op":"studio-mixer-set-control"}"#,
        r#"{"op":"studio-mixer-select-ab","channel":"c"}"#,
        r#"{"op":"studio-set-agent-mixer-in-recording"}"#,
        r#"{"op":"studio-apply-voice-preset","channel":"c"}"#,
        r#"{"op":"studio-save-voice-preset","channel":"c"}"#,
        r#"{"op":"studio-rename-voice-preset","id":"x"}"#,
        r#"{"op":"studio-delete-voice-preset"}"#,
        r#"{"op":"studio-export-start"}"#,
        r#"{"op":"studio-export-status"}"#,
        r#"{"op":"studio-export-cancel"}"#,
        r#"{"op":"studio-export-allow-dir"}"#,
        r#"{"op":"studio-list-line-takes"}"#,
        r#"{"op":"studio-select-line-take","take":"t","line":"L-1"}"#,
        r#"{"op":"studio-analyse","take":"t"}"#,
        // Wrong field types
        r#"{"op":"studio-start","by":"unknown-caller"}"#,
        r#"{"op":"studio-resume","mode":"telepathic"}"#,
        r#"{"op":"studio-prompter-set","mode":"telepathic"}"#,
        r#"{"op":"studio-export-start","take":"t","what":"everything"}"#,
        r#"{"op":"studio-set-auto-pause","config":{"silence_secs":"30"}}"#,
        r#"{"op":"studio-mixer-set","channel":"c","param":"p","value":"loud"}"#,
        r#"{"op":"studio-mixer-set-stage","channel":"c","stage":"unknown-stage","enabled":true}"#,
        r#"{"op":"studio-mixer-select-ab","channel":"c","slot":"c"}"#,
        r#"{"op":"studio-prompter-set","wpm":"fast"}"#,
        r#"{"op":"studio-select-line-take","take":"t","line":"L-1","take_no":-1}"#,
    ];
    for json in bad_requests {
        assert_serde_err_no_panic::<Request>(json, "malformed Request");
    }

    let bad_responses = [
        r#"{}"#,
        r#"[]"#,
        r#"null"#,
        r#"{"ok":""}"#,
        r#"{"ok":"unknown-ok"}"#,
        r#"{"ok":1}"#,
        r#"{"ok":"hello"}"#,
        r#"{"ok":"hello","version":"4"}"#,
        r#"{"ok":"hello","version":-1}"#,
        r#"{"ok":"studio-status"}"#,
        r#"{"ok":"studio-status","status":"bad"}"#,
        r#"{"ok":"studio-status","status":{"state":"warp-speed"}}"#,
        r#"{"ok":"studio-transport"}"#,
        r#"{"ok":"studio-pending"}"#,
        r#"{"ok":"studio-pending-list","pending":"none"}"#,
        r#"{"ok":"studio-pending-resolved","pending":{}}"#,
        r#"{"ok":"studio-marker-added"}"#,
        r#"{"ok":"studio-takes","takes":123}"#,
        r#"{"ok":"studio-take"}"#,
        r#"{"ok":"studio-waveform","take":"t"}"#,
        r#"{"ok":"studio-edit-applied","take":"t"}"#,
        r#"{"ok":"studio-edit-history","take":"t"}"#,
        r#"{"ok":"studio-mixer-state","state":{"channels":"bad"}}"#,
        r#"{"ok":"studio-mixer-meters"}"#,
        r#"{"ok":"studio-mixer-param-set","channel":"c"}"#,
        r#"{"ok":"studio-mixer-ab-changed","channel":"c","slot":"z"}"#,
        r#"{"ok":"studio-voice-presets"}"#,
        r#"{"ok":"studio-voice-preset-saved"}"#,
        r#"{"ok":"studio-voice-preset-deleted"}"#,
        r#"{"ok":"studio-export-presets"}"#,
        r#"{"ok":"studio-export-job"}"#,
        r#"{"ok":"studio-export-dirs","dirs":42}"#,
        r#"{"ok":"studio-script"}"#,
        r#"{"ok":"studio-prompter"}"#,
        r#"{"ok":"studio-line-takes","take":"t"}"#,
        r#"{"ok":"studio-analysis"}"#,
        r#"{"ok":"error"}"#,
    ];
    for json in bad_responses {
        assert_serde_err_no_panic::<Response>(json, "malformed Response");
    }

    let bad_events = [
        r#"{}"#,
        r#"[]"#,
        r#"null"#,
        r#"{"event":""}"#,
        r#"{"event":"unknown-event"}"#,
        r#"{"event":false}"#,
        r#"{"event":"studio-status"}"#,
        r#"{"event":"studio-transport-changed"}"#,
        r#"{"event":"studio-pending-changed"}"#,
        r#"{"event":"studio-pending-resolved"}"#,
        r#"{"event":"studio-take-added"}"#,
        r#"{"event":"studio-take-changed"}"#,
        r#"{"event":"studio-marker-added","take":"t"}"#,
        r#"{"event":"studio-take-edited","take":"t"}"#,
        r#"{"event":"studio-mixer-changed"}"#,
        r#"{"event":"studio-mixer-param-changed","channel":"c"}"#,
        r#"{"event":"studio-export-progress","job_id":"j","stage":"encoding"}"#,
        r#"{"event":"studio-export-done"}"#,
        r#"{"event":"studio-script-loaded"}"#,
        r#"{"event":"studio-prompter-changed"}"#,
        r#"{"event":"monitor-status"}"#,
        r#"{"event":"monitor-status","status":{}}"#,
        r#"{"event":"monitor-status","status":{"device":"d1","enabled":"yes","mode":"direct","level_db":-20.0,"headphones_confirmed":true,"feedback_tripped":false}}"#,
        r#"{"event":"monitor-status","status":{"device":"d1","enabled":true,"mode":"surround","level_db":-20.0,"headphones_confirmed":true,"feedback_tripped":false}}"#,
        r#"{"event":"monitor-status","status":{"device":"d1","enabled":true,"mode":"direct","level_db":"NaN","headphones_confirmed":true,"feedback_tripped":false}}"#,
        r#"{"event":"monitor-status","status":{"device":"d1","enabled":true,"mode":"direct","level_db":-20.0,"headphones_confirmed":true,"feedback_tripped":false,"output":{"kind":"headphones","is_bluetooth":"maybe"}}}"#,
        r#"{"event":"monitor-status","status":{"device":"d1","enabled":true,"mode":"direct","level_db":-20.0,"headphones_confirmed":true,"feedback_tripped":false,"output":{"kind":"headphones","is_bluetooth":true,"bluetooth_profile":"ldac"}}}"#,
        r#"{"event":"playback-state"}"#,
        r#"{"event":"playback-state","state":{}}"#,
        r#"{"event":"playback-state","state":{"state":"rewinding","frame":0,"total_frames":0,"rate":48000}}"#,
        r#"{"event":"playback-state","state":{"state":"playing","frame":-1,"total_frames":10,"rate":48000}}"#,
        r#"{"event":"playback-state","state":{"state":"playing","frame":0,"total_frames":"ten","rate":48000}}"#,
        r#"{"event":"playback-state","state":{"state":"playing","frame":0,"total_frames":10,"rate":-48000}}"#,
        r#"{"event":"meter","device":"d","t":"now","points":[]}"#,
    ];
    for json in bad_events {
        assert_serde_err_no_panic::<Event>(json, "malformed Event");
    }
}

// -----------------------------------------------------------------------------------------------
// 3. Edge-Case Numbers, Non-Finite Strings & Boundary Values
// -----------------------------------------------------------------------------------------------

#[test]
fn numeric_boundaries_overflows_negatives_and_nan_infinity_strings() {
    // Maximum unsigned integers and signed extremes round-trip cleanly.
    let boundary_reqs = [
        Request::Hello {
            version: u32::MAX,
            client: String::new(),
        },
        Request::Hello {
            version: 0,
            client: " \t\n ".into(),
        },
        Request::StudioGetWaveform {
            take: "".into(),
            track: "".into(),
            from_frame: u64::MAX,
            to_frame: 0,
            points: u32::MAX,
        },
        Request::StudioEditApply {
            take: "t".into(),
            ops: vec![
                StudioEditOp::Cut {
                    from: 0,
                    to: u64::MAX,
                    why: "".into(),
                },
                StudioEditOp::Shift {
                    track: "TX1".into(),
                    samples: i64::MIN,
                },
                StudioEditOp::Shift {
                    track: "TX2".into(),
                    samples: i64::MAX,
                },
            ],
            by: StudioCaller::User,
            label: "".into(),
            expect_version: Some(u64::MAX),
        },
        Request::StudioPrompterSet {
            mode: Some(PrompterMode::Manual),
            wpm: Some(u16::MAX),
            line: Some(usize::MAX),
            visible: Some(false),
            missing_only: Some(true),
            take: Some("take-max".into()),
            by: StudioCaller::Agent,
        },
        Request::StudioMixerSet {
            channel: "c".into(),
            param: "trim.gain".into(),
            value: f32::MAX,
            by: StudioCaller::User,
        },
        Request::StudioMixerSetControl {
            channel: "mix".into(),
            fader_db: Some(f32::MIN),
            pan: Some(-0.0),
            mute: Some(true),
            solo: Some(false),
            by: StudioCaller::Agent,
        },
    ];

    for req in &boundary_reqs {
        let mut buf = Vec::new();
        send(&mut buf, req).unwrap();
        let back: Request = recv(&mut BufReader::new(&buf[..])).unwrap().unwrap();
        assert_eq!(&back, req);
    }

    // Negative numbers in unsigned fields must fail cleanly.
    let unsigned_negatives = [
        r#"{"op":"hello","version":-1,"client":"cli"}"#,
        r#"{"op":"studio-resume","pick_up_from":-1}"#,
        r#"{"op":"studio-get-waveform","take":"t","track":"x","from_frame":-1,"to_frame":10,"points":10}"#,
        r#"{"op":"studio-get-waveform","take":"t","track":"x","from_frame":0,"to_frame":-1,"points":10}"#,
        r#"{"op":"studio-get-waveform","take":"t","track":"x","from_frame":0,"to_frame":10,"points":-1}"#,
        r#"{"op":"studio-edit-revert-agent-since","take":"t","since_step":-1}"#,
        r#"{"op":"studio-mixer-meters","seconds":-5}"#,
        r#"{"op":"studio-prompter-set","wpm":-10}"#,
        r#"{"op":"studio-prompter-set","line":-1}"#,
        r#"{"op":"studio-select-line-take","take":"t","line":"L-1","take_no":-1}"#,
    ];
    for json in unsigned_negatives {
        assert_serde_err_no_panic::<Request>(json, "negative in unsigned field");
    }

    // Integer overflows beyond u8 / u16 / u32 / u64 / i64 bounds must fail cleanly.
    let integer_overflows = [
        r#"{"op":"hello","version":4294967296,"client":"cli"}"#,
        r#"{"op":"studio-prompter-set","wpm":65536}"#,
        r#"{"op":"studio-get-waveform","take":"t","track":"x","from_frame":18446744073709551616,"to_frame":1,"points":1}"#,
        r#"{"op":"studio-export-start","take":"t","format":{"format":"wav","bits":256}}"#,
        r#"{"op":"studio-edit-apply","take":"t","ops":[{"op":"shift","track":"x","samples":9223372036854775808}],"label":"x"}"#,
        r#"{"op":"studio-edit-apply","take":"t","ops":[{"op":"shift","track":"x","samples":-9223372036854775809}],"label":"x"}"#,
    ];
    for json in integer_overflows {
        assert_serde_err_no_panic::<Request>(json, "integer overflow");
    }

    // NaN / Infinity as JSON strings, bare JS tokens, and f64-overflowing literals must fail cleanly.
    let non_finite_inputs = [
        r#"{"op":"studio-mixer-set","channel":"c","param":"p","value":"NaN"}"#,
        r#"{"op":"studio-mixer-set","channel":"c","param":"p","value":"nan"}"#,
        r#"{"op":"studio-mixer-set","channel":"c","param":"p","value":"Infinity"}"#,
        r#"{"op":"studio-mixer-set","channel":"c","param":"p","value":"-Infinity"}"#,
        r#"{"op":"studio-mixer-set","channel":"c","param":"p","value":"inf"}"#,
        r#"{"op":"studio-mixer-set","channel":"c","param":"p","value":NaN}"#,
        r#"{"op":"studio-mixer-set","channel":"c","param":"p","value":Infinity}"#,
        r#"{"op":"studio-mixer-set","channel":"c","param":"p","value":-Infinity}"#,
        r#"{"op":"studio-mixer-set","channel":"c","param":"p","value":1e400}"#,
        r#"{"op":"studio-mixer-set","channel":"c","param":"p","value":-1e400}"#,
        r#"{"op":"studio-start","count_in_secs":"NaN"}"#,
        r#"{"op":"studio-resume","preroll_secs":"Infinity"}"#,
        r#"{"op":"studio-analyse","take":"t","kind":{"kind":"reduce-breaths","db":"NaN"}}"#,
    ];
    for json in non_finite_inputs {
        assert_serde_err_no_panic::<Request>(json, "non-finite float");
    }

    let non_finite_responses = [
        r#"{"ok":"studio-status","status":{"position_secs":"NaN"}}"#,
        r#"{"ok":"studio-status","status":{"position_secs":1e400}}"#,
        r#"{"ok":"studio-status","status":{"lufs_m":"-Infinity"}}"#,
        r#"{"ok":"studio-mixer-param-set","channel":"c","param":"p","value":"NaN"}"#,
    ];
    for json in non_finite_responses {
        assert_serde_err_no_panic::<Response>(json, "non-finite float in response");
    }
}

#[test]
fn transmitter_battery_pct_u8_boundaries() {
    let min_tx: TransmitterState =
        serde_json::from_str(r#"{"id":"tx1","connected":true,"battery_pct":0}"#).unwrap();
    assert_eq!(min_tx.battery_pct, Some(0));

    let max_tx: TransmitterState =
        serde_json::from_str(r#"{"id":"tx1","connected":true,"battery_pct":255}"#).unwrap();
    assert_eq!(max_tx.battery_pct, Some(255));

    assert_serde_err_no_panic::<TransmitterState>(
        r#"{"id":"tx1","connected":true,"battery_pct":256}"#,
        "battery_pct > u8::MAX",
    );
    assert_serde_err_no_panic::<TransmitterState>(
        r#"{"id":"tx1","connected":true,"battery_pct":-1}"#,
        "negative battery_pct",
    );
}

// -----------------------------------------------------------------------------------------------
// 4. Handshake Version Mismatches, Socket Mid-Frame EOF & Event Stream Faults
// -----------------------------------------------------------------------------------------------

#[test]
fn handshake_version_mismatches_and_malformed_server_replies_fail_cleanly() {
    let dir = temp_socket_dir();

    // Every version != VERSION (including 0 and 999) is rejected with Unsupported.
    for bad_version in [0_u32, 1, 2, 3, 5, 999, u32::MAX] {
        let sock = dir.0.join(format!("ver-{bad_version}.sock"));
        let listener = UnixListener::bind(&sock).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut w = stream.try_clone().unwrap();
            let mut r = BufReader::new(stream);
            let req: Request = recv(&mut r).unwrap().unwrap();
            assert!(matches!(
                req,
                Request::Hello {
                    version: VERSION,
                    ..
                }
            ));
            send(
                &mut w,
                &Response::Hello {
                    version: bad_version,
                    experimental: Default::default(),
                },
            )
            .unwrap();
        });

        let err = Client::connect_to(&sock, "test").err().unwrap();
        server.join().unwrap();
        assert_eq!(
            err.kind(),
            io::ErrorKind::Unsupported,
            "version {bad_version}"
        );
    }

    // Raw malformed handshake responses from server.
    let raw_server_replies: &[(&[u8], io::ErrorKind)] = &[
        // Immediate EOF during handshake
        (b"", io::ErrorKind::UnexpectedEof),
        // Truncated JSON / mid-frame EOF
        (b"{\"ok\":\"hello\",\"ver", io::ErrorKind::InvalidData),
        // Negative version on wire
        (
            b"{\"ok\":\"hello\",\"version\":-1}\n",
            io::ErrorKind::InvalidData,
        ),
        // String version on wire
        (
            b"{\"ok\":\"hello\",\"version\":\"4\"}\n",
            io::ErrorKind::InvalidData,
        ),
        // Missing version field
        (b"{\"ok\":\"hello\"}\n", io::ErrorKind::InvalidData),
        // Wrong response variant
        (
            b"{\"ok\":\"studio-status\",\"status\":{}}\n",
            io::ErrorKind::Other,
        ),
        // Non-UTF8 reply
        (b"\xff\xfe\n", io::ErrorKind::InvalidData),
    ];

    for (idx, (payload, expected_kind)) in raw_server_replies.iter().enumerate() {
        let sock = dir.0.join(format!("raw-hs-{idx}.sock"));
        let listener = UnixListener::bind(&sock).unwrap();
        let bytes = payload.to_vec();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut r = BufReader::new(stream.try_clone().unwrap());
            let _: Option<Request> = recv(&mut r).unwrap();
            if !bytes.is_empty() {
                stream.write_all(&bytes).unwrap();
                stream.flush().unwrap();
            }
            drop(stream);
        });

        let err = Client::connect_to(&sock, "test").err().unwrap();
        server.join().unwrap();
        assert_eq!(err.kind(), *expected_kind, "case {idx}");
    }
}

#[test]
fn server_side_hello_handles_mismatched_and_malformed_version_fields() {
    for v in [0_u32, 1, 2, 3, 999, u32::MAX] {
        let mut buf = Vec::new();
        send(
            &mut buf,
            &Request::Hello {
                version: v,
                client: "cli".into(),
            },
        )
        .unwrap();
        let decoded: Request = recv(&mut BufReader::new(&buf[..])).unwrap().unwrap();
        assert_eq!(
            decoded,
            Request::Hello {
                version: v,
                client: "cli".into()
            }
        );
        assert_ne!(v, VERSION);
    }

    for bad in [
        r#"{"op":"hello","version":-4,"client":"cli"}"#,
        r#"{"op":"hello","version":999999999999,"client":"cli"}"#,
        r#"{"op":"hello","version":"4","client":"cli"}"#,
        r#"{"op":"hello","version":null,"client":"cli"}"#,
        r#"{"op":"hello","client":"cli"}"#,
    ] {
        assert_serde_err_no_panic::<Request>(bad, "server hello malformed version");
    }
}

#[test]
fn client_call_mid_frame_eof_and_malformed_response_mark_connection_broken() {
    let dir = temp_socket_dir();

    // Case 1: server drops connection mid-frame after sending partial JSON.
    let sock1 = dir.0.join("mid-eof.sock");
    let listener1 = UnixListener::bind(&sock1).unwrap();
    let t1 = std::thread::spawn(move || {
        let (mut stream, _) = listener1.accept().unwrap();
        let mut r = BufReader::new(stream.try_clone().unwrap());
        let _: Request = recv(&mut r).unwrap().unwrap();
        send(
            &mut stream,
            &Response::Hello {
                version: VERSION,
                experimental: Default::default(),
            },
        )
        .unwrap();
        let _: Request = recv(&mut r).unwrap().unwrap();
        stream
            .write_all(br#"{"ok":"studio-status","status":"#)
            .unwrap();
        stream.flush().unwrap();
        drop(stream);
    });

    let mut client1 = Client::connect_to(&sock1, "mcp").unwrap();
    let err = client1.call(&Request::StudioStatus).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    let second = client1.call(&Request::StudioStatus).unwrap_err();
    assert_eq!(second.kind(), io::ErrorKind::NotConnected);
    t1.join().unwrap();

    // Case 2: server closes cleanly (EOF) instead of answering.
    let sock2 = dir.0.join("clean-eof.sock");
    let listener2 = UnixListener::bind(&sock2).unwrap();
    let t2 = std::thread::spawn(move || {
        let (mut stream, _) = listener2.accept().unwrap();
        let mut r = BufReader::new(stream.try_clone().unwrap());
        let _: Request = recv(&mut r).unwrap().unwrap();
        send(
            &mut stream,
            &Response::Hello {
                version: VERSION,
                experimental: Default::default(),
            },
        )
        .unwrap();
        let _: Request = recv(&mut r).unwrap().unwrap();
        drop(stream);
    });

    let mut client2 = Client::connect_to(&sock2, "mcp").unwrap();
    let err = client2.call(&Request::StudioStatus).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    let second = client2.call(&Request::StudioStatus).unwrap_err();
    assert_eq!(second.kind(), io::ErrorKind::NotConnected);
    t2.join().unwrap();
}

#[test]
fn events_stream_handles_mid_frame_eof_and_corrupt_event_lines() {
    let dir = temp_socket_dir();
    let sock = dir.0.join("events-eof.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut r = BufReader::new(stream.try_clone().unwrap());
        let _: Request = recv(&mut r).unwrap().unwrap();
        send(
            &mut stream,
            &Response::Hello {
                version: VERSION,
                experimental: Default::default(),
            },
        )
        .unwrap();
        let sub: Request = recv(&mut r).unwrap().unwrap();
        assert_eq!(sub, Request::Subscribe);
        send(&mut stream, &Response::Subscribed).unwrap();
        send(&mut stream, &Event::StudioVoicePresetsChanged).unwrap();
        stream
            .write_all(br#"{"event":"studio-export-progress","job_id":"#)
            .unwrap();
        stream.flush().unwrap();
        drop(stream);
    });

    let mut client = Client::connect_to(&sock, "gui").unwrap();
    client.set_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut events = client.into_events().unwrap();
    assert_eq!(
        events.next_event().unwrap(),
        Some(Event::StudioVoicePresetsChanged)
    );
    let err = events.next_event().unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    server.join().unwrap();
}

// -----------------------------------------------------------------------------------------------
// 5. Deterministic Property-Like Round-Trip Invariants
// -----------------------------------------------------------------------------------------------

fn gen_caller(rng: &mut Rng) -> StudioCaller {
    *rng.pick(&[StudioCaller::User, StudioCaller::Agent])
}

fn gen_pause_origin(rng: &mut Rng) -> PauseOrigin {
    *rng.pick(&[PauseOrigin::You, PauseOrigin::Auto, PauseOrigin::Assistant])
}

fn gen_transport_state(rng: &mut Rng) -> StudioTransportState {
    *rng.pick(&[
        StudioTransportState::Idle,
        StudioTransportState::CountIn,
        StudioTransportState::Recording,
        StudioTransportState::Paused,
        StudioTransportState::Stopped,
    ])
}

fn gen_resume_mode(rng: &mut Rng) -> ResumeMode {
    *rng.pick(&[ResumeMode::Here, ResumeMode::PickUp])
}

fn gen_marker_kind(rng: &mut Rng) -> StudioMarkerKind {
    *rng.pick(&[
        StudioMarkerKind::User,
        StudioMarkerKind::Mistake,
        StudioMarkerKind::TxDropped,
        StudioMarkerKind::TxBack,
        StudioMarkerKind::Dropout,
        StudioMarkerKind::Pause,
        StudioMarkerKind::Soundboard,
    ])
}

fn gen_take_state(rng: &mut Rng) -> StudioTakeState {
    *rng.pick(&[
        StudioTakeState::Recording,
        StudioTakeState::Complete,
        StudioTakeState::Recovered,
    ])
}

fn gen_pending_state(rng: &mut Rng) -> PendingState {
    *rng.pick(&[
        PendingState::Pending,
        PendingState::Confirmed,
        PendingState::Rejected,
        PendingState::Expired,
        PendingState::Cancelled,
    ])
}

fn gen_silence_fill(rng: &mut Rng) -> StudioSilenceFill {
    *rng.pick(&[StudioSilenceFill::RoomTone, StudioSilenceFill::Digital])
}

fn gen_mixer_stage(rng: &mut Rng) -> MixerStage {
    *rng.pick(&[
        MixerStage::Trim,
        MixerStage::HighPass,
        MixerStage::PopGuard,
        MixerStage::NoiseReduction,
        MixerStage::Gate,
        MixerStage::Compressor,
        MixerStage::DeEsser,
        MixerStage::VoiceEq,
        MixerStage::Body,
        MixerStage::Shine,
        MixerStage::MixLimiter,
    ])
}

fn gen_mixer_unit(rng: &mut Rng) -> MixerUnit {
    *rng.pick(&[
        MixerUnit::Db,
        MixerUnit::Dbfs,
        MixerUnit::Hz,
        MixerUnit::Ms,
        MixerUnit::Percent,
        MixerUnit::Ratio,
        MixerUnit::Q,
        MixerUnit::DbPerOctave,
        MixerUnit::Switch,
    ])
}

fn gen_mixer_scale(rng: &mut Rng) -> MixerScale {
    *rng.pick(&[MixerScale::Linear, MixerScale::Log])
}

fn gen_mixer_slot(rng: &mut Rng) -> MixerSlot {
    *rng.pick(&[MixerSlot::A, MixerSlot::B])
}

fn gen_export_what(rng: &mut Rng) -> ExportWhat {
    *rng.pick(&[ExportWhat::Mix, ExportWhat::Tracks, ExportWhat::Parts])
}

fn gen_export_stage(rng: &mut Rng) -> ExportStage {
    *rng.pick(&[
        ExportStage::Preparing,
        ExportStage::Normalising,
        ExportStage::Encoding,
        ExportStage::Finishing,
    ])
}

fn gen_export_job_state(rng: &mut Rng) -> ExportJobState {
    *rng.pick(&[
        ExportJobState::Queued,
        ExportJobState::Running,
        ExportJobState::Done,
        ExportJobState::Cancelled,
        ExportJobState::Failed,
    ])
}

fn gen_prompter_mode(rng: &mut Rng) -> PrompterMode {
    *rng.pick(&[
        PrompterMode::Manual,
        PrompterMode::FixedSpeed,
        PrompterMode::FollowVoice,
    ])
}

fn gen_monitor_mode(rng: &mut Rng) -> MonitorMode {
    *rng.pick(&[MonitorMode::Direct, MonitorMode::ProcessedLowLatency])
}

fn gen_bluetooth_profile(rng: &mut Rng) -> BluetoothProfile {
    *rng.pick(&[
        BluetoothProfile::A2dp,
        BluetoothProfile::Hfp,
        BluetoothProfile::Unknown,
    ])
}

fn gen_output_kind(rng: &mut Rng) -> OutputKind {
    *rng.pick(&[
        OutputKind::Headphones,
        OutputKind::Speaker,
        OutputKind::Unknown,
    ])
}

fn gen_output_info(rng: &mut Rng) -> OutputInfo {
    OutputInfo {
        sink_name: rng.opt(|r| r.edge_string()),
        description: rng.opt(|r| r.edge_string()),
        kind: gen_output_kind(rng),
        port_name: rng.opt(|r| r.edge_string()),
        is_bluetooth: rng.next_bool(),
        bluetooth_profile: rng.opt(gen_bluetooth_profile),
        is_default: rng.next_bool(),
        latency_ms: rng.opt(|r| r.next_u32()),
        warnings: (0..rng.next_usize(3)).map(|_| rng.edge_string()).collect(),
    }
}

fn gen_monitor_status(rng: &mut Rng) -> MonitorStatus {
    MonitorStatus {
        device: rng.edge_string(),
        enabled: rng.next_bool(),
        mode: gen_monitor_mode(rng),
        level_db: rng.finite_f32(),
        headphones_confirmed: rng.next_bool(),
        feedback_tripped: rng.next_bool(),
        latency_ms: rng.opt(|r| r.finite_f32()),
        output: rng.opt(gen_output_info),
        warnings: (0..rng.next_usize(3)).map(|_| rng.edge_string()).collect(),
        blocked_reason: rng.opt(|r| r.edge_string()),
        requested_quantum: rng.opt(|r| r.next_u32()),
        actual_quantum: rng.opt(|r| r.next_u32()),
        realtime_priority: rng.opt(|r| r.next_bool()),
        lower_delay_available: rng.opt(|r| r.next_bool()),
    }
}

fn gen_playback_status(rng: &mut Rng) -> PlaybackStatus {
    *rng.pick(&[
        PlaybackStatus::Playing,
        PlaybackStatus::Paused,
        PlaybackStatus::Stopped,
    ])
}

fn gen_playback_state(rng: &mut Rng) -> PlaybackState {
    PlaybackState {
        state: gen_playback_status(rng),
        dir: rng.opt(|r| r.edge_path()),
        frame: rng.edge_u64(),
        total_frames: rng.edge_u64(),
        rate: rng.next_u32(),
        range_from: rng.opt(|r| r.edge_u64()),
        range_to: rng.opt(|r| r.edge_u64()),
        raw: rng.next_bool(),
        error: rng.opt(|r| r.edge_string()),
        warnings: (0..rng.next_usize(3)).map(|_| rng.edge_string()).collect(),
    }
}

fn gen_export_format(rng: &mut Rng) -> ExportFormatSpec {
    match rng.next_usize(10) {
        0 => ExportFormatSpec::Wav {
            bits: rng.next_u8(),
        },
        1 => ExportFormatSpec::Bwf {
            bits: rng.next_u8(),
        },
        2 => ExportFormatSpec::Aiff {
            bits: rng.next_u8(),
        },
        3 => ExportFormatSpec::Caf {
            bits: rng.next_u8(),
        },
        4 => ExportFormatSpec::Flac {
            bits: rng.next_u8(),
        },
        5 => ExportFormatSpec::Alac,
        6 => ExportFormatSpec::Mp3 {
            kbps: rng.next_u16(),
        },
        7 => ExportFormatSpec::Opus {
            kbps: rng.next_u16(),
        },
        8 => ExportFormatSpec::Vorbis {
            kbps: rng.next_u16(),
        },
        _ => ExportFormatSpec::Aac {
            kbps: rng.next_u16(),
        },
    }
}

fn gen_pending_action(rng: &mut Rng) -> PendingAction {
    match rng.next_usize(5) {
        0 => PendingAction::StartRecording {
            name: rng.opt(|r| r.edge_string()),
            sources: (0..rng.next_usize(4)).map(|_| rng.edge_string()).collect(),
            count_in_secs: rng.opt(|r| r.finite_f32()),
        },
        1 => PendingAction::ResumeRecording {
            mode: gen_resume_mode(rng),
            pick_up_from: rng.opt(|r| r.edge_u64()),
            preroll_secs: rng.finite_f32(),
        },
        2 => PendingAction::ContinueTake {
            take: rng.edge_string(),
            allow_edited: rng.next_bool(),
        },
        3 => PendingAction::OverwriteVoicePreset {
            id: rng.edge_string(),
            name: rng.edge_string(),
        },
        _ => PendingAction::TrashTake {
            take: rng.edge_string(),
        },
    }
}

fn gen_pending_confirmation(rng: &mut Rng) -> PendingConfirmation {
    PendingConfirmation {
        id: rng.edge_string(),
        action: gen_pending_action(rng),
        requested_by: gen_caller(rng),
        client: rng.edge_string(),
        summary: rng.edge_string(),
        created_at: rng.edge_string(),
        expires_in_secs: rng.opt(|r| r.edge_u64()),
        state: gen_pending_state(rng),
    }
}

fn gen_edit_op(rng: &mut Rng) -> StudioEditOp {
    match rng.next_usize(9) {
        0 => StudioEditOp::Cut {
            from: rng.edge_u64(),
            to: rng.edge_u64(),
            why: rng.edge_string(),
        },
        1 => StudioEditOp::Restore {
            id: rng.edge_string(),
        },
        2 => StudioEditOp::RestoreRange {
            from: rng.edge_u64(),
            to: rng.edge_u64(),
        },
        3 => StudioEditOp::Split {
            at: rng.edge_u64(),
            name: rng.edge_string(),
        },
        4 => StudioEditOp::RemovePart { at: rng.edge_u64() },
        5 => StudioEditOp::RenamePart {
            at: rng.edge_u64(),
            name: rng.edge_string(),
        },
        6 => StudioEditOp::Silence {
            track: rng.edge_string(),
            from: rng.edge_u64(),
            to: rng.edge_u64(),
            fill: gen_silence_fill(rng),
        },
        7 => StudioEditOp::RemoveSilence {
            id: rng.edge_string(),
        },
        _ => StudioEditOp::Shift {
            track: rng.edge_string(),
            samples: rng.edge_i64(),
        },
    }
}

fn gen_analysis_kind(rng: &mut Rng) -> StudioAnalysisKind {
    match rng.next_usize(11) {
        0 => StudioAnalysisKind::Silences {
            min_s: rng.opt(|r| r.finite_f32()),
            threshold_db: rng.opt(|r| r.finite_f32()),
        },
        1 => StudioAnalysisKind::TightenPauses {
            longer_than_s: rng.finite_f32(),
            to_s: rng.finite_f32(),
            keep_breaths: rng.next_bool(),
            preview: rng.next_bool(),
        },
        2 => StudioAnalysisKind::Breaths {
            from: rng.opt(|r| r.edge_u64()),
            to: rng.opt(|r| r.edge_u64()),
        },
        3 => StudioAnalysisKind::ReduceBreaths {
            db: rng.finite_f32(),
            preview: rng.next_bool(),
            skip_ids: (0..rng.next_usize(3)).map(|_| rng.edge_string()).collect(),
        },
        4 => StudioAnalysisKind::Pops {
            from: rng.opt(|r| r.edge_u64()),
            to: rng.opt(|r| r.edge_u64()),
        },
        5 => StudioAnalysisKind::FixPops {
            ids: rng.opt(|r| (0..r.next_usize(3)).map(|_| r.edge_string()).collect()),
            preview: rng.next_bool(),
        },
        6 => StudioAnalysisKind::Clicks {
            from: rng.opt(|r| r.edge_u64()),
            to: rng.opt(|r| r.edge_u64()),
        },
        7 => StudioAnalysisKind::RoomTone {
            capture_from: rng.opt(|r| r.edge_u64()),
            on: rng.next_bool(),
            capture_only: rng.next_bool(),
        },
        8 => StudioAnalysisKind::Loudness {
            from: rng.opt(|r| r.edge_u64()),
            to: rng.opt(|r| r.edge_u64()),
            edited: rng.next_bool(),
        },
        9 => StudioAnalysisKind::CheckTarget {
            target: rng.edge_string(),
            edited: rng.next_bool(),
        },
        _ => StudioAnalysisKind::MatchVoice {
            reference_take: rng.edge_string(),
        },
    }
}

fn gen_studio_status(rng: &mut Rng) -> StudioStatus {
    StudioStatus {
        state: gen_transport_state(rng),
        take_id: rng.opt(|r| r.edge_string()),
        take_name: rng.opt(|r| r.edge_string()),
        take_dir: rng.opt(|r| r.edge_path()),
        rate: rng.next_u32(),
        position_frames: rng.edge_u64(),
        position_secs: rng.finite_f64(),
        paused_secs: rng.opt(|r| r.edge_u64()),
        paused_by: rng.opt(gen_pause_origin),
        stopped_by: rng.opt(gen_pause_origin),
        count_in_left_secs: rng.opt(|r| r.finite_f32()),
        auto_pause: rng.opt(|r| AutoPauseNote {
            reason: r.edge_string(),
            message: r.edge_string(),
        }),
        pause_count: rng.next_usize(100),
        disk_free_bytes: rng.opt(|r| r.edge_u64()),
        disk_left_secs: rng.opt(|r| r.edge_u64()),
        sound_lost_secs: rng.opt(|r| r.finite_f64()),
        sources: (0..rng.next_usize(4)).map(|_| rng.edge_string()).collect(),
        transmitters: (0..rng.next_usize(3))
            .map(|_| TransmitterState {
                id: rng.edge_string(),
                connected: rng.next_bool(),
                battery_pct: rng.opt(|r2| r2.next_u8()),
                muted: rng.opt(|r| r.next_bool()),
            })
            .collect(),
        lufs_m: rng.opt(|r| r.finite_f32()),
        lufs_s: rng.opt(|r| r.finite_f32()),
        lufs_i: rng.opt(|r| r.finite_f32()),
        auto_pause_config: AutoPauseConfig {
            tx_dropout: rng.next_bool(),
            silence_secs: rng.opt(|r| r.next_u32()),
            script_end: rng.next_bool(),
        },
        allow_agent_mixer_during_recording: rng.next_bool(),
        pending: (0..rng.next_usize(3))
            .map(|_| gen_pending_confirmation(rng))
            .collect(),
        last_trashed_take: rng.opt(|r| nv_ipc::TrashedTakeSummary {
            id: r.edge_string(),
            name: r.edge_string(),
            trash_path: r.edge_path(),
            trash_entry: r.edge_string(),
            deleted_at: r.edge_string(),
        }),
    }
}

fn gen_edit_state(rng: &mut Rng) -> StudioEditState {
    StudioEditState {
        version: rng.edge_u64(),
        edited_frames: rng.edge_u64(),
        cuts: (0..rng.next_usize(3))
            .map(|_| StudioCut {
                id: rng.edge_string(),
                from: rng.edge_u64(),
                to: rng.edge_u64(),
                why: rng.edge_string(),
                by: gen_caller(rng),
                step: rng.edge_u64(),
            })
            .collect(),
        silences: (0..rng.next_usize(3))
            .map(|_| StudioSilenceEntry {
                id: rng.edge_string(),
                track: rng.edge_string(),
                from: rng.edge_u64(),
                to: rng.edge_u64(),
                fill: gen_silence_fill(rng),
            })
            .collect(),
        shifts: (0..rng.next_usize(3))
            .map(|_| StudioTrackShift {
                track: rng.edge_string(),
                samples: rng.edge_i64(),
            })
            .collect(),
        parts: (0..rng.next_usize(3))
            .map(|_| StudioPart {
                at: rng.edge_u64(),
                name: rng.edge_string(),
                plays_at: None,
            })
            .collect(),
        gains: (0..rng.next_usize(3))
            .map(|_| StudioGain {
                id: rng.edge_string(),
                track: rng.opt(|r| r.edge_string()),
                from_frame: rng.edge_u64(),
                to_frame: rng.edge_u64(),
                gain_db: rng.finite_f32(),
                fade_ms: rng.edge_u64() as u32,
                why: rng.edge_string(),
            })
            .collect(),
    }
}

fn gen_mixer_param(rng: &mut Rng) -> MixerParam {
    MixerParam {
        id: rng.edge_string(),
        stage: gen_mixer_stage(rng),
        key: rng.edge_string(),
        label: rng.edge_string(),
        unit: gen_mixer_unit(rng),
        min: rng.finite_f32(),
        max: rng.finite_f32(),
        step: rng.finite_f32(),
        default: rng.finite_f32(),
        scale: gen_mixer_scale(rng),
        stepped: rng.next_bool(),
        simple: rng.next_bool(),
        value: rng.finite_f32(),
        writable: rng.next_bool(),
        max_step_per_call: rng.opt(|r| r.finite_f32()),
    }
}

fn gen_mixer_state(rng: &mut Rng) -> MixerState {
    MixerState {
        channels: (0..rng.next_usize(3))
            .map(|_| MixerChannelState {
                one_voice: false,
                channel: rng.edge_string(),
                label: rng.edge_string(),
                slot: gen_mixer_slot(rng),
                preset: rng.opt(|r| r.edge_string()),
                preset_edited: rng.next_bool(),
                fader_db: rng.finite_f32(),
                pan: rng.finite_f32(),
                mute: rng.next_bool(),
                solo: rng.next_bool(),
                software_processing_allowed: rng.next_bool(),
                latency_ms: rng.finite_f32(),
                compare: rng.next_bool(),
                listen_stage: None,
                params: (0..rng.next_usize(3))
                    .map(|_| gen_mixer_param(rng))
                    .collect(),
            })
            .collect(),
        mix_params: (0..rng.next_usize(3))
            .map(|_| gen_mixer_param(rng))
            .collect(),
        mix_fader_db: rng.finite_f32(),
        allow_agent_during_recording: rng.next_bool(),
        can_undo: rng.next_bool(),
        can_redo: rng.next_bool(),
        cpu_pct: rng.opt(|r| r.finite_f32()),
    }
}

fn gen_take_summary(rng: &mut Rng) -> StudioTakeSummary {
    StudioTakeSummary {
        id: rng.edge_string(),
        name: rng.edge_string(),
        path: rng.edge_path(),
        started_iso: rng.edge_string(),
        stopped_iso: rng.opt(|r| r.edge_string()),
        rate: rng.next_u32(),
        frames: rng.edge_u64(),
        duration_secs: rng.finite_f64(),
        edited_frames: rng.edge_u64(),
        edited_duration_secs: rng.finite_f64(),
        channels: rng.next_u16(),
        tracks: (0..rng.next_usize(3))
            .map(|_| StudioTrackInfo {
                name: rng.edge_string(),
                file: rng.edge_string(),
                channels: rng.next_u16(),
                sample_format: rng.edge_string(),
                frames: rng.edge_u64(),
                size_bytes: rng.edge_u64(),
                exists: rng.next_bool(),
            })
            .collect(),
        state: gen_take_state(rng),
        size_bytes: rng.edge_u64(),
        marker_count: rng.next_usize(1000),
        pause_count: rng.next_usize(100),
        has_edits: rng.next_bool(),
        edits_version: rng.opt(|r| r.edge_u64()),
    }
}

fn gen_export_job(rng: &mut Rng) -> ExportJobStatus {
    ExportJobStatus {
        job_id: rng.edge_string(),
        take: rng.edge_string(),
        preset: rng.opt(|r| r.edge_string()),
        format: rng.opt(gen_export_format),
        what: gen_export_what(rng),
        target_dir: rng.edge_path(),
        edited: rng.next_bool(),
        state: gen_export_job_state(rng),
        stage: rng.opt(gen_export_stage),
        fraction: rng.finite_f32(),
        files_planned: (0..rng.next_usize(3)).map(|_| rng.edge_path()).collect(),
        files: (0..rng.next_usize(3))
            .map(|_| ExportFileOutcome {
                path: rng.edge_path(),
                part_name: rng.opt(|r| r.edge_string()),
                bytes: rng.edge_u64(),
                sample_rate: rng.next_u32(),
                channels: rng.next_u16(),
                frames: rng.edge_u64(),
                loudness: rng.opt(|r| ExportLoudnessReport {
                    measured_lufs: r.finite_f64(),
                    measured_true_peak_dbtp: r.finite_f64(),
                    target_lufs: r.finite_f64(),
                    ceiling_dbtp: r.finite_f64(),
                    change_db: r.finite_f64(),
                    limited: r.next_bool(),
                    result_lufs: r.finite_f64(),
                    result_true_peak_dbtp: r.finite_f64(),
                    meets_target: r.next_bool(),
                }),
            })
            .collect(),
        chapter_timestamps_file: rng.opt(|r| r.edge_path()),
        error: rng.opt(|r| r.edge_string()),
    }
}

fn gen_script(rng: &mut Rng) -> StudioScript {
    StudioScript {
        title: rng.opt(|r| r.edge_string()),
        path: rng.opt(|r| r.edge_path()),
        sections: (0..rng.next_usize(3))
            .map(|i| StudioScriptSection {
                index: i,
                level: rng.next_u8(),
                title: rng.edge_string(),
                first_line: rng.opt(|r| r.next_usize(50)),
            })
            .collect(),
        lines: (0..rng.next_usize(3))
            .map(|i| StudioScriptLine {
                id: rng.edge_string(),
                index: i,
                section_index: rng.opt(|r| r.next_usize(10)),
                section: rng.opt(|r| r.edge_string()),
                speaker: rng.opt(|r| r.edge_string()),
                text: rng.edge_string(),
                word_count: rng.next_usize(100),
                notes: (0..rng.next_usize(3)).map(|_| rng.edge_string()).collect(),
                has_manual_pause: rng.next_bool(),
                segments: vec![
                    StudioScriptSegment::Text {
                        text: rng.edge_string(),
                    },
                    StudioScriptSegment::BreathPause,
                    StudioScriptSegment::TimedPause {
                        secs: rng.finite_f32(),
                    },
                    StudioScriptSegment::Emphasis {
                        text: rng.edge_string(),
                    },
                    StudioScriptSegment::Direction {
                        text: rng.edge_string(),
                    },
                ],
            })
            .collect(),
        total_words: rng.next_usize(10_000),
        estimated_secs: rng.finite_f64(),
    }
}

fn gen_prompter_state(rng: &mut Rng) -> PrompterState {
    PrompterState {
        loaded: rng.next_bool(),
        mode: gen_prompter_mode(rng),
        wpm: rng.next_u16(),
        learned_wpm: rng.opt(|r| r.next_u16()),
        line_index: rng.next_usize(1000),
        line_id: rng.opt(|r| r.edge_string()),
        word_index: rng.next_usize(100),
        current_take_no: rng.next_u32(),
        waiting_for_manual_pause: rng.next_bool(),
        voice_active: rng.next_bool(),
        follow_state: match rng.next_usize(3) {
            0 => nv_ipc::FollowState::VoiceOnly,
            1 => nv_ipc::FollowState::Following,
            _ => nv_ipc::FollowState::Lagging,
        },
        follow_on_cpu: rng.next_bool(),
        visible: rng.next_bool(),
        missing_only: rng.next_bool(),
        retake_chapter: None,
    }
}

fn gen_request(rng: &mut Rng, variant: usize) -> Request {
    match variant % 47 {
        0 => Request::Hello {
            version: rng.next_u32(),
            client: rng.edge_string(),
        },
        1 => Request::Devices,
        2 => Request::State {
            device: rng.edge_string(),
        },
        3 => Request::Set {
            device: rng.edge_string(),
            param: rng.edge_string(),
            value: match rng.next_usize(3) {
                0 => Value::Bool(rng.next_bool()),
                1 => Value::Choice(rng.next_u8()),
                _ => Value::Number(rng.finite_f32()),
            },
        },
        4 => Request::AudioSources,
        5 => Request::Meters {
            device: rng.edge_string(),
            points: (0..rng.next_usize(4)).map(|_| rng.edge_string()).collect(),
        },
        6 => Request::StudioStatus,
        7 => Request::StudioStart {
            name: rng.opt(|r| r.edge_string()),
            sources: (0..rng.next_usize(4)).map(|_| rng.edge_string()).collect(),
            count_in_secs: rng.opt(|r| r.finite_f32()),
            by: gen_caller(rng),
            confirm_token: rng.opt(|r| r.edge_string()),
        },
        8 => Request::StudioRequestStart {
            name: rng.opt(|r| r.edge_string()),
            sources: (0..rng.next_usize(4)).map(|_| rng.edge_string()).collect(),
            count_in_secs: rng.opt(|r| r.finite_f32()),
        },
        9 => Request::StudioPause {
            by: gen_caller(rng),
            reason: rng.opt(|r| r.edge_string()),
        },
        10 => Request::StudioResume {
            mode: gen_resume_mode(rng),
            pick_up_from: rng.opt(|r| r.edge_u64()),
            preroll_secs: rng.finite_f32(),
            by: gen_caller(rng),
            confirm_token: rng.opt(|r| r.edge_string()),
        },
        11 => Request::StudioRequestResume {
            mode: gen_resume_mode(rng),
            pick_up_from: rng.opt(|r| r.edge_u64()),
            preroll_secs: rng.finite_f32(),
        },
        12 => Request::StudioStop {
            by: gen_caller(rng),
        },
        13 => Request::StudioContinueTake {
            take: rng.edge_string(),
            allow_edited: rng.next_bool(),
            by: gen_caller(rng),
            confirm_token: rng.opt(|r| r.edge_string()),
        },
        14 => Request::StudioRequestContinueTake {
            take: rng.edge_string(),
            allow_edited: rng.next_bool(),
        },
        15 => Request::StudioRecordMarker {
            label: rng.opt(|r| r.edge_string()),
            kind: gen_marker_kind(rng),
            by: gen_caller(rng),
        },
        16 => Request::StudioSetAutoPause {
            config: AutoPauseConfig {
                tx_dropout: rng.next_bool(),
                silence_secs: rng.opt(|r| r.next_u32()),
                script_end: rng.next_bool(),
            },
        },
        17 => Request::StudioListTakes,
        18 => Request::StudioGetTake {
            take: rng.edge_string(),
        },
        19 => Request::StudioRecoverTake {
            take: rng.edge_string(),
        },
        20 => Request::StudioGetWaveform {
            take: rng.edge_string(),
            track: rng.edge_string(),
            from_frame: rng.edge_u64(),
            to_frame: rng.edge_u64(),
            points: rng.next_u32(),
        },
        21 => Request::StudioAddTakeMarker {
            take: rng.edge_string(),
            at_frame: rng.edge_u64(),
            label: rng.opt(|r| r.edge_string()),
            kind: gen_marker_kind(rng),
            by: gen_caller(rng),
        },
        22 => Request::StudioRemoveTakeMarker {
            take: rng.edge_string(),
            id: rng.edge_string(),
            by: gen_caller(rng),
        },
        23 => Request::StudioPendingList,
        24 => Request::StudioConfirmPending {
            id: rng.edge_string(),
            confirm_token: rng.opt(|r| r.edge_string()),
        },
        25 => Request::StudioRejectPending {
            id: rng.edge_string(),
            reason: rng.opt(|r| r.edge_string()),
        },
        26 => Request::StudioEditApply {
            take: rng.edge_string(),
            ops: (0..rng.next_usize(5)).map(|_| gen_edit_op(rng)).collect(),
            by: gen_caller(rng),
            label: rng.edge_string(),
            expect_version: rng.opt(|r| r.edge_u64()),
        },
        27 => Request::StudioEditUndo {
            take: rng.edge_string(),
            by: rng.opt(gen_caller),
            expect_version: rng.opt(|r| r.edge_u64()),
        },
        28 => Request::StudioEditRedo {
            take: rng.edge_string(),
            expect_version: rng.opt(|r| r.edge_u64()),
        },
        29 => Request::StudioEditHistory {
            take: rng.edge_string(),
        },
        30 => Request::StudioEditRevertAgentSince {
            take: rng.edge_string(),
            since_step: rng.edge_u64(),
            expect_version: rng.opt(|r| r.edge_u64()),
        },
        31 => Request::StudioMixerGet,
        32 => Request::StudioMixerMeters {
            seconds: rng.opt(|r| r.next_u32()),
        },
        33 => Request::StudioMixerSet {
            channel: rng.edge_string(),
            param: rng.edge_string(),
            value: rng.finite_f32(),
            by: gen_caller(rng),
        },
        34 => Request::StudioMixerSetStage {
            channel: rng.edge_string(),
            stage: gen_mixer_stage(rng),
            enabled: rng.next_bool(),
            by: gen_caller(rng),
        },
        35 => Request::StudioMixerSetControl {
            channel: rng.edge_string(),
            fader_db: rng.opt(|r| r.finite_f32()),
            pan: rng.opt(|r| r.finite_f32()),
            mute: rng.opt(|r| r.next_bool()),
            solo: rng.opt(|r| r.next_bool()),
            by: gen_caller(rng),
        },
        36 => Request::StudioMixerSelectAb {
            channel: rng.edge_string(),
            slot: gen_mixer_slot(rng),
            by: gen_caller(rng),
        },
        37 => Request::StudioMixerUndo {
            by: rng.opt(gen_caller),
        },
        38 => Request::StudioMixerRedo,
        39 => Request::StudioSetAgentMixerInRecording {
            allow: rng.next_bool(),
        },
        40 => Request::StudioVoicePresets,
        41 => Request::StudioApplyVoicePreset {
            channel: rng.edge_string(),
            preset: rng.edge_string(),
            by: gen_caller(rng),
        },
        42 => Request::StudioSaveVoicePreset {
            channel: rng.edge_string(),
            name: rng.edge_string(),
            create_only: rng.next_bool(),
            by: gen_caller(rng),
            values: None,
        },
        43 => Request::StudioRenameVoicePreset {
            id: rng.edge_string(),
            name: rng.edge_string(),
        },
        44 => Request::StudioDeleteVoicePreset {
            id: rng.edge_string(),
        },
        45 => Request::StudioExportStart {
            take: rng.edge_string(),
            preset: rng.opt(|r| r.edge_string()),
            format: rng.opt(gen_export_format),
            what: gen_export_what(rng),
            target_dir: rng.opt(|r| r.edge_path()),
            edited: rng.next_bool(),
            by: gen_caller(rng),
            base_name: rng.opt(|r| r.edge_string()),
            conflict: rng.opt(|r| {
                *r.pick(&[
                    ExportConflictPolicy::KeepBoth,
                    ExportConflictPolicy::Replace,
                ])
            }),
            tracks: rng.opt(|r| match r.next_usize(4) {
                0 => ExportTrackSelection::Mix,
                1 => ExportTrackSelection::Sum(vec![r.edge_string()]),
                2 => ExportTrackSelection::Track(r.edge_string()),
                _ => ExportTrackSelection::PerTrack(vec![r.edge_string()]),
            }),
            range: rng.opt(|r| ExportFrameRange {
                from_frame: r.edge_u64(),
                to_frame: r.edge_u64(),
            }),
            split_at_pauses: rng.next_bool(),
            loudness_override: rng.opt(|r| match r.next_usize(2) {
                0 => StudioLoudnessTarget::FollowExport,
                _ => StudioLoudnessTarget::Lufs {
                    integrated_lufs: r.finite_f32(),
                    mono_lufs: r.opt(|x| x.finite_f32()),
                    tolerance_lu: r.finite_f32(),
                    true_peak_max_db: r.finite_f32(),
                },
            }),
            chapter_timestamps: rng.next_bool(),
            enhanced: rng.next_bool(),
        },
        _ => match rng.next_usize(11) {
            0 => Request::StudioExportPresets,
            1 => Request::StudioExportStatus {
                job_id: rng.edge_string(),
            },
            2 => Request::StudioExportCancel {
                job_id: rng.edge_string(),
            },
            3 => Request::StudioExportKnownDirs,
            4 => Request::StudioExportAllowDir {
                dir: rng.edge_path(),
            },
            5 => Request::StudioLoadScript {
                text: rng.opt(|r| r.edge_string()),
                path: rng.opt(|r| r.edge_path()),
                one_line_per_row: rng.next_bool(),
                by: gen_caller(rng),
            },
            6 => Request::StudioGetScript,
            7 => Request::StudioPrompterStatus,
            8 => Request::StudioPrompterSet {
                mode: rng.opt(gen_prompter_mode),
                wpm: rng.opt(|r| r.next_u16()),
                line: rng.opt(|r| r.next_usize(500)),
                visible: rng.opt(|r| r.next_bool()),
                missing_only: rng.opt(|r| r.next_bool()),
                take: rng.opt(|r| r.edge_string()),
                by: gen_caller(rng),
            },
            9 => Request::StudioTrashTake {
                take: rng.edge_string(),
                permanent: rng.next_bool(),
            },
            _ => match rng.next_usize(10) {
                0 => Request::StudioNextLine {
                    by: gen_caller(rng),
                },
                1 => Request::StudioPrevLine {
                    by: gen_caller(rng),
                },
                2 => Request::StudioRetakeLine {
                    by: gen_caller(rng),
                },
                3 => Request::StudioListLineTakes {
                    take: rng.edge_string(),
                },
                4 => Request::StudioSelectLineTake {
                    take: rng.edge_string(),
                    line: rng.edge_string(),
                    take_no: rng.next_u32(),
                    by: gen_caller(rng),
                    expect_version: rng.opt(|r| r.edge_u64()),
                },
                5 => Request::StudioAnalyseStart {
                    take: rng.edge_string(),
                    kind: gen_analysis_kind(rng),
                    by: gen_caller(rng),
                },
                6 => Request::StudioAnalyseCancel {
                    job_id: rng.edge_string(),
                },
                7 => Request::StudioAddTakeMarkers {
                    take: rng.edge_string(),
                    markers: vec![StudioNewMarker {
                        at_frame: rng.edge_u64(),
                        label: rng.edge_string(),
                        kind: gen_marker_kind(rng),
                    }],
                    label: rng.opt(|r| r.edge_string()),
                    by: gen_caller(rng),
                },
                8 => Request::StudioMixerSetMany {
                    channel: rng.edge_string(),
                    params: vec![MixerParamValue {
                        id: rng.edge_string(),
                        value: rng.finite_f32(),
                    }],
                    label: rng.opt(|r| r.edge_string()),
                    by: gen_caller(rng),
                },
                9 => Request::StudioRestoreTake {
                    take: rng.edge_string(),
                    trash_entry: rng.opt(|r| r.edge_string()),
                },
                _ => Request::StudioAnalyse {
                    take: rng.edge_string(),
                    kind: gen_analysis_kind(rng),
                    by: gen_caller(rng),
                    expect_version: rng.opt(|r| r.edge_u64()),
                },
            },
        },
    }
}

fn gen_response(rng: &mut Rng, variant: usize) -> Response {
    match variant % 32 {
        0 => Response::Hello {
            version: rng.next_u32(),
            experimental: nv_ipc::Experimental {
                voice_fx: rng.next_u32() % 2 == 1,
            },
        },
        1 => Response::Devices {
            devices: vec![DeviceSummary {
                id: rng.edge_string(),
                model: rng.edge_string(),
                name: rng.edge_string(),
                firmware: rng.opt(|r| r.edge_string()),
                simulated: rng.next_bool(),
                controllable: rng.next_bool(),
                allowed: vec![*rng.pick(&Capability::ALL)],
                profile: rng.opt(|r| r.edge_string()),
                edited: rng.next_bool(),
                reason: rng.opt(|r| r.edge_string()),
                blocker: rng
                    .opt(|r| *r.pick(&[Blocker::NeedsAccess, Blocker::FirmwareNotVerified])),
                kept: None,
            }],
        },
        2 => Response::State {
            device: DeviceSummary {
                id: rng.edge_string(),
                model: rng.edge_string(),
                name: rng.edge_string(),
                firmware: None,
                simulated: true,
                controllable: true,
                allowed: vec![],
                profile: None,
                edited: false,
                reason: None,
                blocker: None,
                kept: None,
            },
            params: vec![ParamState {
                id: rng.edge_string(),
                capability: Capability::InputGain,
                label: rng.edge_string(),
                kind: ParamKind::Range {
                    min: 0.0,
                    max: 60.0,
                    step: 1.0,
                    unit: Unit::Db,
                },
                choices: vec![],
                verification: Verification::WriteVerified,
                value: Some(Value::Number(rng.finite_f32())),
                writable: rng.next_bool(),
                absent: rng.opt(|r| r.edge_string()),
            }],
        },
        3 => Response::Profiles {
            profiles: vec![ProfileSummary {
                name: rng.edge_string(),
                device: rng.edge_string(),
                default: rng.next_bool(),
            }],
        },
        4 => Response::AudioStatus {
            status: AudioStatus {
                running: rng.next_bool(),
                available: rng.next_bool(),
                reason: rng.opt(|r| r.edge_string()),
                backend: rng.opt(|r| r.edge_string()),
                pipewire_version: rng.opt(|r| r.edge_string()),
                rate: rng.opt(|r| r.next_u32()),
                nodes: vec![AudioNode {
                    device: rng.edge_string(),
                    node: rng.opt(|r| r.edge_string()),
                    channels: rng.opt(|r| r.next_u16()),
                    rate: rng.opt(|r| r.next_u32()),
                    error: rng.opt(|r| r.edge_string()),
                }],
                output: rng.opt(gen_output_kind),
                crashes: rng.next_u32(),
                monitors: (0..rng.next_usize(3))
                    .map(|_| gen_monitor_status(rng))
                    .collect(),
                playback: rng.opt(|r| Box::new(gen_playback_state(r))),
                loop_measure: rng.next_bool(),
            },
        },
        5 => Response::AudioSources {
            sources: vec![AudioSource {
                name: rng.edge_string(),
                serial: rng.opt(|r| r.edge_u64()),
                description: rng.edge_string(),
                channels: rng.opt(|r| r.next_u16()),
                device: rng.opt(|r| r.edge_string()),
            }],
        },
        6 => Response::StudioStatus {
            status: gen_studio_status(rng),
        },
        7 => Response::StudioTransport {
            status: gen_studio_status(rng),
        },
        8 => Response::StudioPending {
            pending: gen_pending_confirmation(rng),
        },
        9 => Response::StudioPendingList {
            pending: (0..rng.next_usize(3))
                .map(|_| gen_pending_confirmation(rng))
                .collect(),
        },
        10 => Response::StudioPendingResolved {
            pending: gen_pending_confirmation(rng),
            status: rng.opt(gen_studio_status),
        },
        11 => Response::StudioMarkerAdded {
            marker: StudioMarker {
                id: rng.edge_string(),
                frame: rng.edge_u64(),
                kind: gen_marker_kind(rng),
                label: rng.edge_string(),
                by: rng.opt(gen_caller),
            },
        },
        12 => Response::StudioTakes {
            takes: (0..rng.next_usize(3))
                .map(|_| gen_take_summary(rng))
                .collect(),
        },
        13 => Response::StudioTake {
            take: StudioTakeDetail {
                summary: gen_take_summary(rng),
                markers: vec![StudioMarker {
                    id: rng.edge_string(),
                    frame: rng.edge_u64(),
                    kind: gen_marker_kind(rng),
                    label: rng.edge_string(),
                    by: rng.opt(gen_caller),
                }],
                pauses: vec![StudioPause {
                    at_frame: rng.edge_u64(),
                    wall_start: rng.edge_string(),
                    wall_end: rng.opt(|r| r.edge_string()),
                    seconds: rng.opt(|r| r.edge_u64()),
                    by: gen_pause_origin(rng),
                    reason: rng.edge_string(),
                }],
                edits: gen_edit_state(rng),
                script_parts: Vec::new(),
                line_takes: vec![LineTakesGroup {
                    line_id: rng.edge_string(),
                    line_index: rng.next_usize(100),
                    text: rng.edge_string(),
                    takes: vec![LineTake {
                        take_no: rng.next_u32(),
                        from_frame: rng.edge_u64(),
                        to_frame: rng.edge_u64(),
                        duration_secs: rng.finite_f64(),
                        chosen: rng.next_bool(),
                    }],
                }],
                room_tone: rng.opt(|r| StudioRoomToneInfo {
                    captured: r.next_bool(),
                    from_frame: r.opt(|r2| r2.edge_u64()),
                    level_db: r.opt(|r2| r2.finite_f32()),
                    filled_spans: r.next_usize(10),
                }),
                early_speech: rng.opt(|r| StudioEarlySpeech {
                    cut_id: r.edge_string(),
                    from: r.edge_u64(),
                    to: r.edge_u64(),
                    speech_from: r.edge_u64(),
                    track: r.edge_string(),
                }),
            },
        },
        14 => Response::StudioWaveform {
            take: rng.edge_string(),
            track: rng.edge_string(),
            from_frame: rng.edge_u64(),
            to_frame: rng.edge_u64(),
            bins: (0..rng.next_usize(4))
                .map(|_| WaveformBin {
                    min: rng.finite_f32(),
                    max: rng.finite_f32(),
                    rms: rng.finite_f32(),
                })
                .collect(),
        },
        15 => Response::StudioEditApplied {
            take: rng.edge_string(),
            applied: StudioEditApplied {
                version: rng.edge_u64(),
                step: rng.edge_u64(),
                by: gen_caller(rng),
                label: rng.edge_string(),
                edited_frames: rng.edge_u64(),
            },
        },
        16 => Response::StudioEditHistory {
            take: rng.edge_string(),
            version: rng.edge_u64(),
            cursor: rng.next_usize(100),
            steps: vec![StudioEditStep {
                id: rng.edge_u64(),
                by: gen_caller(rng),
                label: rng.edge_string(),
                time: rng.edge_string(),
                change_count: rng.next_usize(100),
                tool: rng.opt(|r| r.edge_string()),
                reverted: rng.next_bool(),
            }],
            state: gen_edit_state(rng),
        },
        17 => Response::StudioMixerState {
            state: gen_mixer_state(rng),
        },
        18 => Response::StudioMixerMeters {
            channels: vec![MixerChannelMeters {
                channel: rng.edge_string(),
                peak_db: rng.finite_f32(),
                rms_db: rng.finite_f32(),
                lufs_m: rng.opt(|r| r.finite_f32()),
                lufs_s: rng.opt(|r| r.finite_f32()),
                lufs_i: rng.opt(|r| r.finite_f32()),
                noise_floor_db: rng.opt(|r| r.finite_f32()),
                voice_activity_pct: rng.opt(|r| r.finite_f32()),
                reduction: MixerGainReduction {
                    pop_guard_db: rng.finite_f32(),
                    gate_db: rng.finite_f32(),
                    compressor_db: rng.finite_f32(),
                    de_esser_db: rng.finite_f32(),
                    mix_limiter_db: rng.finite_f32(),
                },
            }],
        },
        19 => Response::StudioMixerParamSet {
            channel: rng.edge_string(),
            param: rng.edge_string(),
            value: rng.finite_f32(),
            step_id: rng.opt(|r| r.edge_u64()),
        },
        20 => Response::StudioMixerAbChanged {
            channel: rng.edge_string(),
            slot: gen_mixer_slot(rng),
        },
        21 => Response::StudioVoicePresets {
            presets: vec![VoicePresetSummary {
                id: rng.edge_string(),
                name: rng.edge_string(),
                style: rng.edge_string(),
                builtin: rng.next_bool(),
                target: match rng.next_usize(3) {
                    0 => StudioLoudnessTarget::FollowExport,
                    1 => StudioLoudnessTarget::Lufs {
                        integrated_lufs: rng.finite_f32(),
                        mono_lufs: rng.opt(|r| r.finite_f32()),
                        tolerance_lu: rng.finite_f32(),
                        true_peak_max_db: rng.finite_f32(),
                    },
                    _ => StudioLoudnessTarget::Rms {
                        rms_db: rng.finite_f32(),
                        rms_min_db: rng.finite_f32(),
                        rms_max_db: rng.finite_f32(),
                        peak_max_db: rng.finite_f32(),
                        noise_floor_max_db: rng.finite_f32(),
                    },
                },
                params: vec![MixerParamValue {
                    id: rng.edge_string(),
                    value: rng.finite_f32(),
                }],
            }],
        },
        22 => Response::StudioExportPresets {
            presets: vec![ExportPresetSummary {
                id: rng.edge_string(),
                name: rng.edge_string(),
                format: rng.edge_string(),
                extension: rng.edge_string(),
                lossy: rng.next_bool(),
                needs_ffmpeg: rng.next_bool(),
                available: rng.next_bool(),
                per_track: rng.next_bool(),
                target_lufs_stereo: rng.opt(|r| r.finite_f64()),
                target_lufs_mono: rng.opt(|r| r.finite_f64()),
                ceiling_dbtp: rng.opt(|r| r.finite_f64()),
                settings_summary: vec![(rng.edge_string(), rng.edge_string())],
            }],
        },
        23 => Response::StudioExportJob {
            job: gen_export_job(rng),
        },
        24 => Response::StudioExportDirs {
            dirs: (0..rng.next_usize(3)).map(|_| rng.edge_path()).collect(),
        },
        25 => Response::StudioScript {
            script: rng.opt(gen_script),
            prompter: gen_prompter_state(rng),
        },
        26 => Response::StudioPrompter {
            state: gen_prompter_state(rng),
        },
        27 => Response::StudioLineTakes {
            take: rng.edge_string(),
            lines: vec![LineTakesGroup {
                line_id: rng.edge_string(),
                line_index: rng.next_usize(100),
                text: rng.edge_string(),
                takes: vec![LineTake {
                    take_no: rng.next_u32(),
                    from_frame: rng.edge_u64(),
                    to_frame: rng.edge_u64(),
                    duration_secs: rng.finite_f64(),
                    chosen: rng.next_bool(),
                }],
            }],
        },
        28 => Response::StudioAnalysis {
            result: StudioAnalysisResult {
                take: rng.edge_string(),
                findings: vec![StudioFinding {
                    id: rng.edge_string(),
                    from_frame: rng.edge_u64(),
                    to_frame: rng.edge_u64(),
                    strength_db: rng.opt(|r| r.finite_f32()),
                    detail: rng.edge_string(),
                }],
                loudness: rng.opt(|r| StudioLoudnessStats {
                    lufs_i: r.finite_f64(),
                    lufs_s_max: r.finite_f64(),
                    lufs_m_max: r.finite_f64(),
                    lra: r.finite_f64(),
                    true_peak_dbtp: r.finite_f64(),
                    rms_db: r.finite_f64(),
                    noise_floor_db: r.finite_f64(),
                }),
                target_check: rng.opt(|r| StudioTargetCheck {
                    target: r.edge_string(),
                    passed: r.next_bool(),
                    items: vec![StudioTargetCheckItem {
                        name: r.edge_string(),
                        passed: r.next_bool(),
                        measured: r.edge_string(),
                        target: r.edge_string(),
                    }],
                }),
                suggested_params: vec![MixerParamValue {
                    id: rng.edge_string(),
                    value: rng.finite_f32(),
                }],
                applied: rng.opt(|r| StudioEditApplied {
                    version: r.edge_u64(),
                    step: r.edge_u64(),
                    by: gen_caller(r),
                    label: r.edge_string(),
                    edited_frames: r.edge_u64(),
                }),
            },
        },
        29 => Response::StudioTakeRemoved {
            take: rng.edge_string(),
            trash_path: rng.opt(|r| r.edge_path()),
            trash_entry: rng.opt(|r| r.edge_string()),
            permanent: rng.next_bool(),
        },
        30 => Response::StudioAnalysisJob {
            job_id: rng.edge_string(),
            fraction: rng.finite_f32(),
        },
        31 => Response::StudioTrashUnavailable {
            take: rng.edge_string(),
            reason: rng.edge_string(),
        },
        _ => Response::Error {
            message: rng.edge_string(),
        },
    }
}

fn gen_event(rng: &mut Rng, variant: usize) -> Event {
    match variant % 22 {
        0 => Event::ProfilesChanged,
        1 => Event::Meter {
            device: rng.edge_string(),
            t: rng.finite_f64(),
            points: vec![MeterPoint {
                id: rng.edge_string(),
                peak_db: rng.finite_f32(),
                true_peak_db: rng.opt(|r| r.finite_f32()),
                rms_db: rng.finite_f32(),
                lufs_m: rng.opt(|r| r.finite_f32()),
                lufs_s: rng.opt(|r| r.finite_f32()),
                clip: rng.next_bool(),
            }],
        },
        2 => Event::StudioTransportChanged {
            status: Box::new(gen_studio_status(rng)),
        },
        3 => Event::StudioPendingChanged {
            pending: (0..rng.next_usize(3))
                .map(|_| gen_pending_confirmation(rng))
                .collect(),
        },
        4 => Event::StudioPendingResolved {
            pending: Box::new(gen_pending_confirmation(rng)),
        },
        5 => Event::StudioTakeAdded {
            take: Box::new(gen_take_summary(rng)),
        },
        6 => Event::StudioTakeChanged {
            take: Box::new(gen_take_summary(rng)),
        },
        7 => Event::StudioMarkerAdded {
            take: rng.edge_string(),
            marker: Box::new(StudioMarker {
                id: rng.edge_string(),
                frame: rng.edge_u64(),
                kind: gen_marker_kind(rng),
                label: rng.edge_string(),
                by: rng.opt(gen_caller),
            }),
        },
        8 => Event::StudioTakeEdited {
            take: rng.edge_string(),
            version: rng.edge_u64(),
            step: Box::new(StudioEditStep {
                id: rng.edge_u64(),
                by: gen_caller(rng),
                label: rng.edge_string(),
                time: rng.edge_string(),
                change_count: rng.next_usize(50),
                tool: rng.opt(|r| r.edge_string()),
                reverted: rng.next_bool(),
            }),
            edited_frames: rng.edge_u64(),
        },
        9 => Event::StudioMixerChanged {
            state: Box::new(gen_mixer_state(rng)),
            by: rng.opt(gen_caller),
            step_id: rng.opt(|r| r.edge_u64()),
        },
        10 => Event::StudioMixerParamChanged {
            channel: rng.edge_string(),
            param: rng.edge_string(),
            value: rng.finite_f32(),
            by: rng.opt(gen_caller),
            step_id: rng.opt(|r| r.edge_u64()),
        },
        11 => Event::StudioVoicePresetsChanged,
        12 => Event::StudioExportProgress {
            job_id: rng.edge_string(),
            stage: gen_export_stage(rng),
            fraction: rng.finite_f32(),
        },
        13 => Event::StudioExportDone {
            job: Box::new(gen_export_job(rng)),
        },
        14 => Event::StudioScriptLoaded {
            script: Box::new(gen_script(rng)),
        },
        15 => Event::StudioPrompterChanged {
            state: Box::new(gen_prompter_state(rng)),
        },
        16 => Event::MonitorStatus {
            status: Box::new(gen_monitor_status(rng)),
        },
        17 => Event::PlaybackState {
            state: Box::new(gen_playback_state(rng)),
        },
        18 => Event::StudioTakeRemoved {
            take: rng.edge_string(),
        },
        19 => Event::StudioAnalysisProgress {
            job_id: rng.edge_string(),
            fraction: rng.finite_f32(),
        },
        20 => Event::StudioAnalysisDone {
            job_id: rng.edge_string(),
            take: rng.edge_string(),
            result: None,
            error: rng.opt(|r| r.edge_string()),
            cancelled: rng.next_bool(),
        },
        _ => Event::StudioMixerMeters {
            channels: vec![MixerChannelMeters {
                channel: rng.edge_string(),
                peak_db: rng.finite_f32(),
                rms_db: rng.finite_f32(),
                lufs_m: rng.opt(|r| r.finite_f32()),
                lufs_s: rng.opt(|r| r.finite_f32()),
                lufs_i: rng.opt(|r| r.finite_f32()),
                noise_floor_db: rng.opt(|r| r.finite_f32()),
                voice_activity_pct: rng.opt(|r| r.finite_f32()),
                reduction: MixerGainReduction {
                    pop_guard_db: rng.finite_f32(),
                    gate_db: rng.finite_f32(),
                    compressor_db: rng.finite_f32(),
                    de_esser_db: rng.finite_f32(),
                    mix_limiter_db: rng.finite_f32(),
                },
            }],
        },
    }
}

fn check_wire_round_trip<T>(msg: &T, tag_key: &str)
where
    T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let mut line = Vec::new();
    send(&mut line, msg).unwrap();
    assert_eq!(line.last(), Some(&b'\n'));
    assert_eq!(line.iter().filter(|b| **b == b'\n').count(), 1);
    let val: serde_json::Value = serde_json::from_slice(&line).unwrap();
    assert!(
        val[tag_key].is_string(),
        "missing string discriminator {tag_key} in {val}"
    );
    let mut reader = BufReader::new(&line[..]);
    let back: T = recv(&mut reader).unwrap().unwrap();
    assert_eq!(&back, msg);
    assert_eq!(recv::<T>(&mut reader).unwrap(), None);
}

#[test]
fn deterministic_property_round_trips_and_multi_frame_streams() {
    let mut rng = Rng::new(0x51a7_2026_1213_0001);

    let mut reqs = Vec::new();
    let mut resps = Vec::new();
    let mut evs = Vec::new();

    for i in 0..250 {
        let req = gen_request(&mut rng, i);
        check_wire_round_trip(&req, "op");
        reqs.push(req);

        let resp = gen_response(&mut rng, i);
        check_wire_round_trip(&resp, "ok");
        resps.push(resp);

        let ev = gen_event(&mut rng, i);
        check_wire_round_trip(&ev, "event");
        evs.push(ev);
    }

    // Multi-frame stream invariant: N messages sent back-to-back decode in exact order, then EOF.
    let mut stream = Vec::new();
    for req in &reqs {
        send(&mut stream, req).unwrap();
    }
    let mut reader = BufReader::new(&stream[..]);
    for expected in &reqs {
        assert_eq!(
            recv::<Request>(&mut reader).unwrap().as_ref(),
            Some(expected)
        );
    }
    assert_eq!(recv::<Request>(&mut reader).unwrap(), None);

    stream.clear();
    for resp in &resps {
        send(&mut stream, resp).unwrap();
    }
    let mut reader = BufReader::new(&stream[..]);
    for expected in &resps {
        assert_eq!(
            recv::<Response>(&mut reader).unwrap().as_ref(),
            Some(expected)
        );
    }
    assert_eq!(recv::<Response>(&mut reader).unwrap(), None);

    stream.clear();
    for ev in &evs {
        send(&mut stream, ev).unwrap();
    }
    let mut reader = BufReader::new(&stream[..]);
    for expected in &evs {
        assert_eq!(recv::<Event>(&mut reader).unwrap().as_ref(), Some(expected));
    }
    assert_eq!(recv::<Event>(&mut reader).unwrap(), None);
}

// -----------------------------------------------------------------------------------------------
// 6. Deterministic Mutation Fuzzing (No Panics on Arbitrary Corruptions)
// -----------------------------------------------------------------------------------------------

fn assert_never_panics_on_bytes<T: DeserializeOwned>(bytes: &[u8]) {
    let res = catch_unwind(AssertUnwindSafe(|| {
        let mut reader = BufReader::new(bytes);
        let _ = recv::<T>(&mut reader);
        let mut limited = BufReader::new(bytes);
        let _ = recv_limited::<T>(&mut limited, 256);
    }));
    assert!(res.is_ok(), "decoder panicked on {} bytes", bytes.len());
}

#[test]
fn mutated_wire_frames_never_panic() {
    let mut rng = Rng::new(0xbadc_0ffe_e123_4567);

    let mut seeds_req = Vec::new();
    let mut seeds_resp = Vec::new();
    let mut seeds_ev = Vec::new();
    for i in 0..40 {
        let mut buf = Vec::new();
        send(&mut buf, &gen_request(&mut rng, i)).unwrap();
        seeds_req.push(buf);

        let mut buf = Vec::new();
        send(&mut buf, &gen_response(&mut rng, i)).unwrap();
        seeds_resp.push(buf);

        let mut buf = Vec::new();
        send(&mut buf, &gen_event(&mut rng, i)).unwrap();
        seeds_ev.push(buf);
    }

    for iter in 0..1_000 {
        let kind = iter % 3;
        let base = match kind {
            0 => &seeds_req[rng.next_usize(seeds_req.len())],
            1 => &seeds_resp[rng.next_usize(seeds_resp.len())],
            _ => &seeds_ev[rng.next_usize(seeds_ev.len())],
        };
        let mut mutated = base.clone();

        match rng.next_usize(6) {
            // Byte flip / arbitrary byte (including non-UTF8, NUL, quotes, braces)
            0 => {
                if !mutated.is_empty() {
                    let pos = rng.next_usize(mutated.len());
                    mutated[pos] = rng.next_u8();
                }
            }
            // Random truncation
            1 => {
                let len = rng.next_usize(mutated.len());
                mutated.truncate(len);
            }
            // Insert random bytes
            2 => {
                let pos = rng.next_usize(mutated.len() + 1);
                let byte = rng.next_u8();
                mutated.insert(pos, byte);
            }
            // Append trailing garbage before newline
            3 => {
                if mutated.ends_with(b"\n") {
                    mutated.pop();
                }
                mutated.extend_from_slice(b" \x00\xffgarbage\n");
            }
            // Corrupt JSON key/value structure
            4 => {
                if let Ok(mut val) = serde_json::from_slice::<serde_json::Value>(&mutated) {
                    if let Some(obj) = val.as_object_mut() {
                        let keys: Vec<String> = obj.keys().cloned().collect();
                        if !keys.is_empty() {
                            let k = &keys[rng.next_usize(keys.len())];
                            if rng.next_bool() {
                                obj.remove(k);
                            } else {
                                let replacement = match rng.next_usize(5) {
                                    0 => serde_json::Value::Null,
                                    1 => serde_json::Value::Bool(true),
                                    2 => serde_json::json!(-999_999),
                                    3 => serde_json::json!("NaN"),
                                    _ => serde_json::json!({"nested": [1, 2, 3]}),
                                };
                                obj.insert(k.clone(), replacement);
                            }
                        }
                    }
                    mutated = serde_json::to_vec(&val).unwrap();
                    mutated.push(b'\n');
                }
            }
            // Pure random bytes
            _ => {
                let len = rng.next_usize(512);
                mutated = (0..len).map(|_| rng.next_u8()).collect();
                if rng.next_bool() {
                    mutated.push(b'\n');
                }
            }
        }

        match kind {
            0 => assert_never_panics_on_bytes::<Request>(&mutated),
            1 => assert_never_panics_on_bytes::<Response>(&mutated),
            _ => assert_never_panics_on_bytes::<Event>(&mutated),
        }
    }
}
