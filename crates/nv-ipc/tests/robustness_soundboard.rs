use nv_ipc::{
    Client, Event, LoopbackResult, LoopbackState, MAX_REQUEST_LINE, MAX_RESPONSE_LINE, Request,
    Response, SoundboardActivePad, SoundboardBank, SoundboardClipRef, SoundboardClipStorage,
    SoundboardLoudness, SoundboardLoudnessBasis, SoundboardPad, SoundboardPadTint,
    SoundboardPlayMode, SoundboardStatus, StudioCaller, VERSION, read_line_limited, recv,
    recv_limited, send,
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
        "nv-ipc-sb-robust-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    TempDir(dir)
}

/// Deterministic SplitMix64 PRNG for property-based generation without external dependencies.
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
            -24.0,
            12.0,
            f32::MIN_POSITIVE,
            -f32::MIN_POSITIVE,
            f32::MIN_POSITIVE / 2.0,
            -f32::MIN_POSITIVE / 2.0,
            f32::MAX,
            f32::MIN,
        ];
        if self.next_usize(4) == 0 {
            *self.pick(EDGE_F32)
        } else {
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
            -18.0,
            -1.0,
            12.0,
            f64::MIN_POSITIVE,
            -f64::MIN_POSITIVE,
            f64::MIN_POSITIVE / 2.0,
            -f64::MIN_POSITIVE / 2.0,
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
        const EDGE: &[u64] = &[0, 1, 2, 150, 48_000, u32::MAX as u64, u64::MAX];
        if self.next_usize(3) == 0 {
            *self.pick(EDGE)
        } else {
            self.next_u64()
        }
    }

    fn edge_u8(&mut self) -> u8 {
        const EDGE: &[u8] = &[0, 1, 7, 15, 16, 127, u8::MAX];
        if self.next_usize(3) == 0 {
            *self.pick(EDGE)
        } else {
            self.next_u8()
        }
    }

    fn edge_string(&mut self) -> String {
        const SAMPLES: &[&str] = &[
            "",
            " ",
            "\t\r\n",
            "intro",
            "bank-1",
            "pw:alsa_output.headphones",
            "Norse Soundboard / æøå ÆØÅ",
            "label with \"quotes\" and \\slashes\\",
            "ctrl-\u{0000}-\u{0007}-\u{001b}",
            "stinger-🔔-🎧",
        ];
        if self.next_usize(4) == 0 {
            let len = self.next_usize(256) + 1;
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
// Generators for All Soundboard & Loopback Types and Variants
// -----------------------------------------------------------------------------------------------

fn gen_caller(rng: &mut Rng) -> StudioCaller {
    *rng.pick(&[StudioCaller::User, StudioCaller::Agent])
}

fn gen_pad_tint(rng: &mut Rng) -> SoundboardPadTint {
    *rng.pick(&[
        SoundboardPadTint::Neutral,
        SoundboardPadTint::Accent,
        SoundboardPadTint::Success,
        SoundboardPadTint::Warning,
        SoundboardPadTint::Danger,
        SoundboardPadTint::Muted,
    ])
}

fn gen_play_mode(rng: &mut Rng) -> SoundboardPlayMode {
    *rng.pick(&[
        SoundboardPlayMode::OneShot,
        SoundboardPlayMode::Toggle,
        SoundboardPlayMode::Hold,
        SoundboardPlayMode::Loop,
    ])
}

fn gen_clip_storage(rng: &mut Rng) -> SoundboardClipStorage {
    *rng.pick(&[SoundboardClipStorage::Copied, SoundboardClipStorage::Linked])
}

fn gen_loudness_basis(rng: &mut Rng) -> SoundboardLoudnessBasis {
    *rng.pick(&[
        SoundboardLoudnessBasis::Integrated,
        SoundboardLoudnessBasis::Momentary,
        SoundboardLoudnessBasis::RmsFallback,
        SoundboardLoudnessBasis::Silence,
    ])
}

fn gen_loopback_state(rng: &mut Rng) -> LoopbackState {
    *rng.pick(&[
        LoopbackState::Measuring,
        LoopbackState::Completed,
        LoopbackState::Cancelled,
        LoopbackState::Failed,
    ])
}

fn gen_clip_ref(rng: &mut Rng) -> SoundboardClipRef {
    SoundboardClipRef {
        path: rng.edge_string(),
        storage: gen_clip_storage(rng),
        original_name: rng.opt(|r| r.edge_string()),
        sha256: rng.opt(|r| r.edge_string()),
        duration_ms: rng.opt(|r| r.edge_u64()),
    }
}

fn gen_loudness(rng: &mut Rng) -> SoundboardLoudness {
    SoundboardLoudness {
        duration_ms: rng.edge_u64(),
        integrated_lufs: rng.opt(|r| r.finite_f64()),
        max_momentary_lufs: rng.opt(|r| r.finite_f64()),
        true_peak_dbtp: rng.opt(|r| r.finite_f64()),
        basis: gen_loudness_basis(rng),
        target_lufs: rng.finite_f64(),
        ceiling_dbtp: rng.finite_f64(),
        computed_gain_db: rng.finite_f64(),
        gain_capped: rng.next_bool(),
        ceiling_limited: rng.next_bool(),
    }
}

fn gen_pad(rng: &mut Rng) -> SoundboardPad {
    SoundboardPad {
        id: rng.edge_string(),
        label: rng.edge_string(),
        slot: rng.opt(|r| r.edge_u8()),
        tint: rng.opt(gen_pad_tint),
        mode: gen_play_mode(rng),
        trim_start_ms: rng.edge_u64(),
        trim_end_ms: rng.opt(|r| r.edge_u64()),
        fade_in_ms: rng.edge_u64(),
        fade_out_ms: rng.edge_u64(),
        normalize: rng.next_bool(),
        gain_db: rng.finite_f32(),
        send_to_virtual_source: rng.next_bool(),
        cue_only: rng.next_bool(),
        clip: gen_clip_ref(rng),
        loudness: rng.opt(gen_loudness),
        playing: rng.next_bool(),
        voice_fx: None,
        unavailable_reason: rng.opt(|r| r.edge_string()),
        waveform: (0..rng.next_usize(8))
            .map(|_| (rng.finite_f32(), rng.finite_f32()))
            .collect(),
    }
}

fn gen_bank(rng: &mut Rng) -> SoundboardBank {
    SoundboardBank {
        id: rng.edge_string(),
        name: rng.edge_string(),
        index: rng.edge_u8(),
        pads: (0..rng.next_usize(4)).map(|_| gen_pad(rng)).collect(),
    }
}

fn gen_active_pad(rng: &mut Rng) -> SoundboardActivePad {
    SoundboardActivePad {
        bank_id: rng.edge_string(),
        pad_id: rng.edge_string(),
        label: rng.edge_string(),
        cue_only: rng.next_bool(),
        position_ms: rng.edge_u64(),
        duration_ms: rng.opt(|r| r.edge_u64()),
        remaining_ms: rng.opt(|r| r.edge_u64()),
        by: gen_caller(rng),
    }
}

fn gen_soundboard_status(rng: &mut Rng) -> SoundboardStatus {
    SoundboardStatus {
        gain_db: rng.finite_f32(),
        mute: rng.next_bool(),
        duck: rng.next_bool(),
        cue_only: rng.next_bool(),
        send_to_virtual_source: rng.next_bool(),
        virtual_source_active: rng.next_bool(),
        allow_agent_soundboard: rng.next_bool(),
        surface_open: rng.next_bool(),
        lease_active: rng.next_bool(),
        available: rng.next_bool(),
        reason: rng.opt(|r| r.edge_string()),
        active_bank_id: rng.opt(|r| r.edge_string()),
        active_pads: (0..rng.next_usize(4))
            .map(|_| gen_active_pad(rng))
            .collect(),
        recording_soundboard: rng.next_bool(),
    }
}

fn gen_loopback_result(rng: &mut Rng) -> LoopbackResult {
    LoopbackResult {
        latency_samples: rng.finite_f64(),
        latency_ms: rng.finite_f64(),
        sample_rate: rng.next_u32(),
        snr_db: rng.finite_f64(),
        peak_snr_db: rng.finite_f64(),
        confidence: rng.finite_f64(),
        actual_quantum: rng.opt(|r| r.next_u32()),
        warnings: (0..rng.next_usize(4)).map(|_| rng.edge_string()).collect(),
    }
}

const SB_LOOPBACK_REQUEST_COUNT: usize = 18;
const SB_LOOPBACK_RESPONSE_COUNT: usize = 6;
const SB_LOOPBACK_EVENT_COUNT: usize = 4;

fn gen_sb_loopback_request(rng: &mut Rng, variant: usize) -> Request {
    match variant % SB_LOOPBACK_REQUEST_COUNT {
        0 => Request::SoundboardList {
            bank_id: rng.opt(|r| r.edge_string()),
        },
        1 => Request::SoundboardCreateBank {
            name: rng.edge_string(),
            id: rng.opt(|r| r.edge_string()),
            by: gen_caller(rng),
        },
        2 => Request::SoundboardRenameBank {
            bank_id: rng.edge_string(),
            name: rng.edge_string(),
        },
        3 => Request::SoundboardDeleteBank {
            bank_id: rng.edge_string(),
        },
        4 => Request::SoundboardConfigurePad {
            bank_id: rng.edge_string(),
            pad_id: rng.edge_string(),
            slot: rng.opt(|r| r.edge_u8()),
            label: rng.opt(|r| r.edge_string()),
            tint: rng.opt(gen_pad_tint),
            mode: rng.opt(gen_play_mode),
            trim_start_ms: rng.opt(|r| r.edge_u64()),
            trim_end_ms: rng.opt(|r| r.edge_u64()),
            fade_in_ms: rng.opt(|r| r.edge_u64()),
            fade_out_ms: rng.opt(|r| r.edge_u64()),
            normalize: rng.opt(|r| r.next_bool()),
            gain_db: rng.opt(|r| r.finite_f32()),
            send_to_virtual_source: rng.opt(|r| r.next_bool()),
            cue_only: rng.opt(|r| r.next_bool()),
            audio_path: rng.opt(|r| r.edge_path()),
            link_only: rng.next_bool(),
            by: gen_caller(rng),
        },
        5 => Request::SoundboardImportClip {
            bank_id: rng.edge_string(),
            source_path: rng.edge_path(),
            pad_id: rng.opt(|r| r.edge_string()),
            slot: rng.opt(|r| r.edge_u8()),
            label: rng.opt(|r| r.edge_string()),
            link_only: rng.next_bool(),
            normalize: rng.opt(|r| r.next_bool()),
            by: gen_caller(rng),
        },
        6 => Request::SoundboardClearPad {
            bank_id: rng.edge_string(),
            pad_id: rng.edge_string(),
            by: gen_caller(rng),
        },
        7 => Request::SoundboardPlay {
            bank_id: rng.opt(|r| r.edge_string()),
            pad_id: rng.edge_string(),
            cue_only: rng.next_bool(),
            by: gen_caller(rng),
        },
        8 => Request::SoundboardStop {
            pad_id: rng.edge_string(),
            fade_ms: rng.opt(|r| r.edge_u64()),
            by: gen_caller(rng),
        },
        9 => Request::SoundboardStopAll {
            fade_ms: rng.opt(|r| r.edge_u64()),
            by: gen_caller(rng),
        },
        10 => Request::SoundboardSetLevel {
            gain_db: rng.opt(|r| r.finite_f32()),
            mute: rng.opt(|r| r.next_bool()),
            duck: rng.opt(|r| r.next_bool()),
            cue_only: rng.opt(|r| r.next_bool()),
            send_to_virtual_source: rng.opt(|r| r.next_bool()),
        },
        11 => Request::SoundboardStatus,
        12 => Request::SoundboardOpenSurface {
            open: rng.next_bool(),
            surface: rng.opt(|r| r.edge_string()),
        },
        13 => Request::SoundboardLease {
            active: rng.next_bool(),
        },
        14 => Request::SoundboardSetAllowAgent {
            allow: rng.next_bool(),
        },
        15 => Request::SoundboardRetry,
        16 => Request::StudioMeasureLoopback {
            device: rng.edge_string(),
            headphones_confirmed: rng.next_bool(),
            sink: rng.opt(|r| r.edge_string()),
        },
        _ => Request::StudioCancelLoopback,
    }
}

fn gen_sb_loopback_response(rng: &mut Rng, variant: usize) -> Response {
    match variant % SB_LOOPBACK_RESPONSE_COUNT {
        0 => Response::SoundboardList {
            banks: (0..rng.next_usize(4)).map(|_| gen_bank(rng)).collect(),
            status: gen_soundboard_status(rng),
        },
        1 => Response::SoundboardBank {
            bank: gen_bank(rng),
        },
        2 => Response::SoundboardBankDeleted {
            bank_id: rng.edge_string(),
        },
        3 => Response::SoundboardPad {
            bank_id: rng.edge_string(),
            pad: gen_pad(rng),
        },
        4 => Response::SoundboardStatus {
            status: gen_soundboard_status(rng),
        },
        _ => Response::StudioLoopback {
            device: rng.opt(|r| r.edge_string()),
            state: gen_loopback_state(rng),
            result: rng.opt(gen_loopback_result),
            error: rng.opt(|r| r.edge_string()),
        },
    }
}

fn gen_sb_loopback_event(rng: &mut Rng, variant: usize) -> Event {
    match variant % SB_LOOPBACK_EVENT_COUNT {
        0 => Event::SoundboardChanged {
            banks: (0..rng.next_usize(4)).map(|_| gen_bank(rng)).collect(),
            status: Box::new(gen_soundboard_status(rng)),
        },
        1 => Event::SoundboardState {
            status: Box::new(gen_soundboard_status(rng)),
        },
        2 => Event::SoundboardPadFinished {
            bank_id: rng.edge_string(),
            pad_id: rng.edge_string(),
            status: Box::new(gen_soundboard_status(rng)),
        },
        _ => Event::LoopbackResult {
            device: rng.edge_string(),
            state: gen_loopback_state(rng),
            result: rng.opt(|r| Box::new(gen_loopback_result(r))),
            error: rng.opt(|r| r.edge_string()),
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

// -----------------------------------------------------------------------------------------------
// 1. Property-Based Round-Trips (serde_json + Unix Socket send/recv + Client/Events)
// -----------------------------------------------------------------------------------------------

#[test]
fn property_round_trips_serde_json_and_multi_frame_streams() {
    let mut rng = Rng::new(0x5b04_2026_1213_0001);

    let mut reqs = Vec::new();
    let mut resps = Vec::new();
    let mut evs = Vec::new();

    for i in 0..360 {
        let req = gen_sb_loopback_request(&mut rng, i);
        check_wire_round_trip(&req, "op");
        reqs.push(req);

        let resp = gen_sb_loopback_response(&mut rng, i);
        check_wire_round_trip(&resp, "ok");
        resps.push(resp);

        let ev = gen_sb_loopback_event(&mut rng, i);
        check_wire_round_trip(&ev, "event");
        evs.push(ev);
    }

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

#[test]
fn unix_socket_property_round_trips_for_requests_responses_and_events() {
    let dir = temp_socket_dir();
    let sock = dir.0.join("sb-roundtrip.sock");
    let listener = UnixListener::bind(&sock).unwrap();

    let mut rng = Rng::new(0x5b04_2026_1213_0002);
    let pairs: Vec<(Request, Response)> = (0..(SB_LOOPBACK_REQUEST_COUNT * 4))
        .map(|i| {
            (
                gen_sb_loopback_request(&mut rng, i),
                gen_sb_loopback_response(&mut rng, i),
            )
        })
        .collect();
    let events: Vec<Event> = (0..(SB_LOOPBACK_EVENT_COUNT * 12))
        .map(|i| gen_sb_loopback_event(&mut rng, i))
        .collect();

    let server_pairs = pairs.clone();
    let server_events = events.clone();

    let server = std::thread::spawn(move || {
        // Connection 1: request/response stream via Client::call
        let (stream, _) = listener.accept().unwrap();
        let mut w = stream.try_clone().unwrap();
        let mut r = BufReader::new(stream);
        let hello: Request = recv(&mut r).unwrap().unwrap();
        assert!(matches!(
            hello,
            Request::Hello {
                version: VERSION,
                ..
            }
        ));
        send(
            &mut w,
            &Response::Hello {
                version: VERSION,
                experimental: Default::default(),
            },
        )
        .unwrap();
        for (expected_req, resp) in &server_pairs {
            let got: Request = recv(&mut r).unwrap().unwrap();
            assert_eq!(&got, expected_req);
            send(&mut w, resp).unwrap();
        }
        assert_eq!(recv::<Request>(&mut r).unwrap(), None);

        // Connection 2: event stream via Client::into_events
        let (ev_stream, _) = listener.accept().unwrap();
        let mut ew = ev_stream.try_clone().unwrap();
        let mut er = BufReader::new(ev_stream);
        let hello2: Request = recv(&mut er).unwrap().unwrap();
        assert!(matches!(
            hello2,
            Request::Hello {
                version: VERSION,
                ..
            }
        ));
        send(
            &mut ew,
            &Response::Hello {
                version: VERSION,
                experimental: Default::default(),
            },
        )
        .unwrap();
        let sub: Request = recv(&mut er).unwrap().unwrap();
        assert_eq!(sub, Request::Subscribe);
        send(&mut ew, &Response::Subscribed).unwrap();
        for ev in &server_events {
            send(&mut ew, ev).unwrap();
        }
        drop(ew);
    });

    let mut client = Client::connect_to(&sock, "test").unwrap();
    client.set_timeout(Some(Duration::from_secs(5))).unwrap();
    for (req, expected_resp) in &pairs {
        let got = client.call(req).unwrap();
        assert_eq!(&got, expected_resp);
    }
    drop(client);

    let ev_client = Client::connect_to(&sock, "gui").unwrap();
    let mut ev_stream = ev_client.into_events().unwrap();
    for expected_ev in &events {
        let got = ev_stream.next_event().unwrap();
        assert_eq!(got.as_ref(), Some(expected_ev));
    }
    assert_eq!(ev_stream.next_event().unwrap(), None);

    server.join().unwrap();
}

// -----------------------------------------------------------------------------------------------
// 2. Backward/Forward Compatibility & #[serde(default)] Omission Tests
// -----------------------------------------------------------------------------------------------

#[test]
fn serde_defaults_and_minimal_objects_decode_cleanly() {
    // SoundboardPad minimal JSON (defaults: normalize=true, send_to_virtual_source=true, mode=OneShot, etc.)
    let min_pad: SoundboardPad =
        serde_json::from_str(r#"{"id":"intro","label":"Intro","clip":{"path":"clips/intro.wav"}}"#)
            .unwrap();
    assert_eq!(
        min_pad,
        SoundboardPad {
            id: "intro".into(),
            label: "Intro".into(),
            slot: None,
            tint: None,
            mode: SoundboardPlayMode::OneShot,
            trim_start_ms: 0,
            trim_end_ms: None,
            fade_in_ms: 0,
            fade_out_ms: 0,
            normalize: true,
            gain_db: 0.0,
            send_to_virtual_source: true,
            cue_only: false,
            clip: SoundboardClipRef {
                path: "clips/intro.wav".into(),
                storage: SoundboardClipStorage::Copied,
                original_name: None,
                sha256: None,
                duration_ms: None,
            },
            loudness: None,
            playing: false,
            voice_fx: None,
            unavailable_reason: None,
            waveform: Vec::new(),
        }
    );

    // SoundboardLoudness minimal JSON
    let min_loudness: SoundboardLoudness = serde_json::from_str(
        r#"{"duration_ms":1200,"basis":"momentary","target_lufs":-18.0,"ceiling_dbtp":-1.0,"computed_gain_db":2.5}"#,
    )
    .unwrap();
    assert_eq!(
        min_loudness,
        SoundboardLoudness {
            duration_ms: 1200,
            integrated_lufs: None,
            max_momentary_lufs: None,
            true_peak_dbtp: None,
            basis: SoundboardLoudnessBasis::Momentary,
            target_lufs: -18.0,
            ceiling_dbtp: -1.0,
            computed_gain_db: 2.5,
            gain_capped: false,
            ceiling_limited: false,
        }
    );

    // SoundboardBank minimal JSON
    let min_bank: SoundboardBank =
        serde_json::from_str(r#"{"id":"b1","name":"Bank 1","index":0}"#).unwrap();
    assert_eq!(
        min_bank,
        SoundboardBank {
            id: "b1".into(),
            name: "Bank 1".into(),
            index: 0,
            pads: Vec::new(),
        }
    );

    // SoundboardStatus empty JSON object (struct-level #[serde(default)])
    let min_status: SoundboardStatus = serde_json::from_str(r#"{}"#).unwrap();
    assert_eq!(min_status, SoundboardStatus::default());

    // Partial SoundboardStatus overrides only specified fields
    let partial_status: SoundboardStatus =
        serde_json::from_str(r#"{"allow_agent_soundboard":true,"gain_db":-6.0}"#).unwrap();
    assert_eq!(
        partial_status,
        SoundboardStatus {
            gain_db: -6.0,
            allow_agent_soundboard: true,
            ..SoundboardStatus::default()
        }
    );

    // SoundboardActivePad minimal JSON
    let min_active: SoundboardActivePad =
        serde_json::from_str(r#"{"bank_id":"b1","pad_id":"p1","label":"Horn"}"#).unwrap();
    assert_eq!(
        min_active,
        SoundboardActivePad {
            bank_id: "b1".into(),
            pad_id: "p1".into(),
            label: "Horn".into(),
            cue_only: false,
            position_ms: 0,
            duration_ms: None,
            remaining_ms: None,
            by: StudioCaller::User,
        }
    );

    // LoopbackResult minimal JSON
    let min_loopback: LoopbackResult = serde_json::from_str(
        r#"{"latency_samples":480.5,"latency_ms":10.01,"sample_rate":48000,"snr_db":20.0,"peak_snr_db":30.0,"confidence":0.95}"#,
    )
    .unwrap();
    assert_eq!(
        min_loopback,
        LoopbackResult {
            latency_samples: 480.5,
            latency_ms: 10.01,
            sample_rate: 48_000,
            snr_db: 20.0,
            peak_snr_db: 30.0,
            confidence: 0.95,
            actual_quantum: None,
            warnings: Vec::new(),
        }
    );
}

#[test]
fn requests_responses_events_with_omitted_optionals_and_unknown_fields_decode_cleanly() {
    let minimal_and_forward_requests = [
        (
            r#"{"op":"soundboard-list","future_flag":true}"#,
            Request::SoundboardList { bank_id: None },
        ),
        (
            r#"{"op":"soundboard-create-bank","name":"Main","extra":[1,2,3]}"#,
            Request::SoundboardCreateBank {
                name: "Main".into(),
                id: None,
                by: StudioCaller::User,
            },
        ),
        (
            r#"{"op":"soundboard-rename-bank","bank_id":"b1","name":"New","v":5}"#,
            Request::SoundboardRenameBank {
                bank_id: "b1".into(),
                name: "New".into(),
            },
        ),
        (
            r#"{"op":"soundboard-delete-bank","bank_id":"b1","force":false}"#,
            Request::SoundboardDeleteBank {
                bank_id: "b1".into(),
            },
        ),
        (
            r#"{"op":"soundboard-configure-pad","bank_id":"b1","pad_id":"p1","unknown_nested":{"a":1}}"#,
            Request::SoundboardConfigurePad {
                bank_id: "b1".into(),
                pad_id: "p1".into(),
                slot: None,
                label: None,
                tint: None,
                mode: None,
                trim_start_ms: None,
                trim_end_ms: None,
                fade_in_ms: None,
                fade_out_ms: None,
                normalize: None,
                gain_db: None,
                send_to_virtual_source: None,
                cue_only: None,
                audio_path: None,
                link_only: false,
                by: StudioCaller::User,
            },
        ),
        (
            r#"{"op":"soundboard-import-clip","bank_id":"b1","source_path":"clips/a.wav","unknown":42}"#,
            Request::SoundboardImportClip {
                bank_id: "b1".into(),
                source_path: PathBuf::from("clips/a.wav"),
                pad_id: None,
                slot: None,
                label: None,
                link_only: false,
                normalize: None,
                by: StudioCaller::User,
            },
        ),
        (
            r#"{"op":"soundboard-clear-pad","bank_id":"b1","pad_id":"p1","extra":"ignored"}"#,
            Request::SoundboardClearPad {
                bank_id: "b1".into(),
                pad_id: "p1".into(),
                by: StudioCaller::User,
            },
        ),
        (
            r#"{"op":"soundboard-play","pad_id":"p1","extra":null}"#,
            Request::SoundboardPlay {
                bank_id: None,
                pad_id: "p1".into(),
                cue_only: false,
                by: StudioCaller::User,
            },
        ),
        (
            r#"{"op":"soundboard-stop","pad_id":"p1","extra":123}"#,
            Request::SoundboardStop {
                pad_id: "p1".into(),
                fade_ms: None,
                by: StudioCaller::User,
            },
        ),
        (
            r#"{"op":"soundboard-stop-all","extra":true}"#,
            Request::SoundboardStopAll {
                fade_ms: None,
                by: StudioCaller::User,
            },
        ),
        (
            r#"{"op":"soundboard-set-level","extra":"x"}"#,
            Request::SoundboardSetLevel {
                gain_db: None,
                mute: None,
                duck: None,
                cue_only: None,
                send_to_virtual_source: None,
            },
        ),
        (
            r#"{"op":"soundboard-status","extra":1}"#,
            Request::SoundboardStatus,
        ),
        (
            r#"{"op":"soundboard-open-surface","open":false,"extra":"tab"}"#,
            Request::SoundboardOpenSurface {
                open: false,
                surface: None,
            },
        ),
        (
            r#"{"op":"soundboard-lease","active":true,"extra":"v4"}"#,
            Request::SoundboardLease { active: true },
        ),
        (
            r#"{"op":"soundboard-set-allow-agent","allow":false,"extra":[]}"#,
            Request::SoundboardSetAllowAgent { allow: false },
        ),
        (
            r#"{"op":"soundboard-retry","extra":{}}"#,
            Request::SoundboardRetry,
        ),
        (
            r#"{"op":"studio-measure-loopback","device":"usb-3-2","extra":"future"}"#,
            Request::StudioMeasureLoopback {
                device: "usb-3-2".into(),
                headphones_confirmed: false,
                sink: None,
            },
        ),
        (
            r#"{"op":"studio-cancel-loopback","extra":99}"#,
            Request::StudioCancelLoopback,
        ),
    ];
    for (json, expected) in minimal_and_forward_requests {
        let got: Request = serde_json::from_str(json).expect(json);
        assert_eq!(got, expected, "json={json}");
    }

    let minimal_and_forward_responses = [
        (
            r#"{"ok":"soundboard-list","banks":[{"id":"b","name":"B","index":0,"future":1,"pads":[{"id":"p","label":"P","clip":{"path":"a.wav","future_clip":true},"future_pad":2}]}],"status":{"future_status":true,"active_pads":[{"bank_id":"b","pad_id":"p","label":"P","future_active":3}]},"future_top":4}"#,
            Response::SoundboardList {
                banks: vec![SoundboardBank {
                    id: "b".into(),
                    name: "B".into(),
                    index: 0,
                    pads: vec![SoundboardPad {
                        id: "p".into(),
                        label: "P".into(),
                        slot: None,
                        tint: None,
                        mode: SoundboardPlayMode::OneShot,
                        trim_start_ms: 0,
                        trim_end_ms: None,
                        fade_in_ms: 0,
                        fade_out_ms: 0,
                        normalize: true,
                        gain_db: 0.0,
                        send_to_virtual_source: true,
                        cue_only: false,
                        clip: SoundboardClipRef {
                            path: "a.wav".into(),
                            storage: SoundboardClipStorage::Copied,
                            original_name: None,
                            sha256: None,
                            duration_ms: None,
                        },
                        loudness: None,
                        playing: false,
                        voice_fx: None,
                        unavailable_reason: None,
                        waveform: Vec::new(),
                    }],
                }],
                status: SoundboardStatus {
                    active_pads: vec![SoundboardActivePad {
                        bank_id: "b".into(),
                        pad_id: "p".into(),
                        label: "P".into(),
                        cue_only: false,
                        position_ms: 0,
                        duration_ms: None,
                        remaining_ms: None,
                        by: StudioCaller::User,
                    }],
                    ..SoundboardStatus::default()
                },
            },
        ),
        (
            r#"{"ok":"studio-loopback","state":"completed","result":{"latency_samples":100.0,"latency_ms":2.0,"sample_rate":48000,"snr_db":15.0,"peak_snr_db":25.0,"confidence":0.9,"future_metric":42},"future_top":"x"}"#,
            Response::StudioLoopback {
                device: None,
                state: LoopbackState::Completed,
                result: Some(LoopbackResult {
                    latency_samples: 100.0,
                    latency_ms: 2.0,
                    sample_rate: 48_000,
                    snr_db: 15.0,
                    peak_snr_db: 25.0,
                    confidence: 0.9,
                    actual_quantum: None,
                    warnings: Vec::new(),
                }),
                error: None,
            },
        ),
        (
            r#"{"ok":"soundboard-status","status":{},"extra":"v5"}"#,
            Response::SoundboardStatus {
                status: SoundboardStatus::default(),
            },
        ),
    ];
    for (json, expected) in minimal_and_forward_responses {
        let got: Response = serde_json::from_str(json).expect(json);
        assert_eq!(got, expected, "json={json}");
    }

    let minimal_and_forward_events = [
        (
            r#"{"event":"soundboard-changed","banks":[],"status":{},"future":true}"#,
            Event::SoundboardChanged {
                banks: Vec::new(),
                status: Box::new(SoundboardStatus::default()),
            },
        ),
        (
            r#"{"event":"soundboard-state","status":{},"future":"x"}"#,
            Event::SoundboardState {
                status: Box::new(SoundboardStatus::default()),
            },
        ),
        (
            r#"{"event":"loopback-result","device":"sim-podmic-usb","state":"cancelled","future":[1]}"#,
            Event::LoopbackResult {
                device: "sim-podmic-usb".into(),
                state: LoopbackState::Cancelled,
                result: None,
                error: None,
            },
        ),
    ];
    for (json, expected) in minimal_and_forward_events {
        let got: Event = serde_json::from_str(json).expect(json);
        assert_eq!(got, expected, "json={json}");
    }
}

#[test]
fn skip_serializing_if_none_omits_optional_fields_on_wire() {
    let req = Request::SoundboardConfigurePad {
        bank_id: "b1".into(),
        pad_id: "p1".into(),
        slot: None,
        label: None,
        tint: None,
        mode: None,
        trim_start_ms: None,
        trim_end_ms: None,
        fade_in_ms: None,
        fade_out_ms: None,
        normalize: None,
        gain_db: None,
        send_to_virtual_source: None,
        cue_only: None,
        audio_path: None,
        link_only: false,
        by: StudioCaller::User,
    };
    let wire = serde_json::to_string(&req).unwrap();
    for omitted in [
        "slot",
        "label",
        "tint",
        "mode",
        "trim_start_ms",
        "trim_end_ms",
        "fade_in_ms",
        "fade_out_ms",
        "normalize",
        "gain_db",
        "send_to_virtual_source",
        "cue_only",
        "audio_path",
    ] {
        assert!(
            !wire.contains(&format!("\"{omitted}\"")),
            "expected {omitted} omitted in {wire}"
        );
    }

    let status_wire = serde_json::to_string(&SoundboardStatus::default()).unwrap();
    assert!(!status_wire.contains("\"reason\""), "{status_wire}");
    assert!(!status_wire.contains("\"active_bank_id\""), "{status_wire}");
}

#[test]
fn invalid_enum_strings_missing_fields_and_wrong_types_rejected_cleanly() {
    let bad_enum_values = [
        r#""""#,
        r#""unknown""#,
        r#""NEUTRAL""#,
        r#""OneShot""#,
        r#""one_shot""#,
        r#""COPIED""#,
        r#""rms_fallback""#,
        r#""COMPLETED""#,
        r#"null"#,
        r#"true"#,
        r#"0"#,
        r#"[]"#,
        r#"{}"#,
    ];
    for bad in bad_enum_values {
        assert_serde_err_no_panic::<SoundboardPadTint>(bad, "SoundboardPadTint");
        assert_serde_err_no_panic::<SoundboardPlayMode>(bad, "SoundboardPlayMode");
        assert_serde_err_no_panic::<SoundboardClipStorage>(bad, "SoundboardClipStorage");
        assert_serde_err_no_panic::<SoundboardLoudnessBasis>(bad, "SoundboardLoudnessBasis");
        assert_serde_err_no_panic::<LoopbackState>(bad, "LoopbackState");
    }

    let bad_requests = [
        r#"{"op":"soundboard-create-bank"}"#,
        r#"{"op":"soundboard-rename-bank","bank_id":"b"}"#,
        r#"{"op":"soundboard-delete-bank"}"#,
        r#"{"op":"soundboard-configure-pad","bank_id":"b"}"#,
        r#"{"op":"soundboard-configure-pad","bank_id":"b","pad_id":"p","slot":256}"#,
        r#"{"op":"soundboard-configure-pad","bank_id":"b","pad_id":"p","slot":-1}"#,
        r#"{"op":"soundboard-configure-pad","bank_id":"b","pad_id":"p","tint":"purple"}"#,
        r#"{"op":"soundboard-configure-pad","bank_id":"b","pad_id":"p","mode":"repeat"}"#,
        r#"{"op":"soundboard-import-clip","bank_id":"b"}"#,
        r#"{"op":"soundboard-clear-pad","bank_id":"b"}"#,
        r#"{"op":"soundboard-play"}"#,
        r#"{"op":"soundboard-stop"}"#,
        r#"{"op":"soundboard-stop","pad_id":"p","fade_ms":-1}"#,
        r#"{"op":"soundboard-stop-all","fade_ms":"fast"}"#,
        r#"{"op":"soundboard-open-surface"}"#,
        r#"{"op":"soundboard-lease"}"#,
        r#"{"op":"soundboard-set-allow-agent"}"#,
        r#"{"op":"studio-measure-loopback"}"#,
        r#"{"op":"studio-measure-loopback","device":"d","headphones_confirmed":"yes"}"#,
    ];
    for json in bad_requests {
        assert_serde_err_no_panic::<Request>(json, "malformed soundboard/loopback Request");
    }

    let bad_responses = [
        r#"{"ok":"soundboard-list"}"#,
        r#"{"ok":"soundboard-list","banks":[]}"#,
        r#"{"ok":"soundboard-bank"}"#,
        r#"{"ok":"soundboard-bank","bank":{"id":"b","name":"B","index":256}}"#,
        r#"{"ok":"soundboard-bank-deleted"}"#,
        r#"{"ok":"soundboard-pad","bank_id":"b"}"#,
        r#"{"ok":"soundboard-status"}"#,
        r#"{"ok":"studio-loopback"}"#,
        r#"{"ok":"studio-loopback","state":"pending"}"#,
    ];
    for json in bad_responses {
        assert_serde_err_no_panic::<Response>(json, "malformed soundboard/loopback Response");
    }

    let bad_events = [
        r#"{"event":"soundboard-changed"}"#,
        r#"{"event":"soundboard-changed","banks":[]}"#,
        r#"{"event":"soundboard-state"}"#,
        r#"{"event":"loopback-result"}"#,
        r#"{"event":"loopback-result","device":"d","state":"idle"}"#,
    ];
    for json in bad_events {
        assert_serde_err_no_panic::<Event>(json, "malformed soundboard/loopback Event");
    }
}

// -----------------------------------------------------------------------------------------------
// 3. Edge Floats, Extreme Durations/Slots, Long Strings, Control Bytes, UTF-8 & Size Limits
// -----------------------------------------------------------------------------------------------

#[test]
fn edge_floats_extremes_durations_and_slots_round_trip_or_fail_cleanly() {
    // Subnormals, -0.0, MAX/MIN finite floats, u64::MAX/0 durations, u8::MAX/0 slots.
    let subnormal_f32 = f32::MIN_POSITIVE / 2.0;
    let subnormal_f64 = f64::MIN_POSITIVE / 2.0;
    assert!(subnormal_f32.is_subnormal() && subnormal_f64.is_subnormal());

    let edge_pad = SoundboardPad {
        id: "edge-pad".into(),
        label: "Edge".into(),
        slot: Some(u8::MAX),
        tint: Some(SoundboardPadTint::Danger),
        mode: SoundboardPlayMode::Loop,
        trim_start_ms: u64::MAX,
        trim_end_ms: Some(0),
        fade_in_ms: 0,
        fade_out_ms: u64::MAX,
        normalize: false,
        gain_db: subnormal_f32,
        send_to_virtual_source: false,
        cue_only: true,
        clip: SoundboardClipRef {
            path: "clips/edge.wav".into(),
            storage: SoundboardClipStorage::Linked,
            original_name: None,
            sha256: None,
            duration_ms: Some(u64::MAX),
        },
        loudness: Some(SoundboardLoudness {
            duration_ms: 0,
            integrated_lufs: Some(subnormal_f64),
            max_momentary_lufs: Some(-0.0),
            true_peak_dbtp: Some(-subnormal_f64),
            basis: SoundboardLoudnessBasis::Silence,
            target_lufs: f64::MIN,
            ceiling_dbtp: f64::MAX,
            computed_gain_db: -0.0,
            gain_capped: true,
            ceiling_limited: true,
        }),
        playing: true,
        voice_fx: None,
        unavailable_reason: Some(String::new()),
        waveform: vec![(-1.0, 1.0), (-subnormal_f32, subnormal_f32)],
    };

    let edge_bank = SoundboardBank {
        id: "b-max".into(),
        name: "Max".into(),
        index: u8::MAX,
        pads: vec![
            edge_pad.clone(),
            SoundboardPad {
                slot: Some(0),
                gain_db: -0.0,
                ..edge_pad
            },
        ],
    };

    let edge_status = SoundboardStatus {
        gain_db: -subnormal_f32,
        mute: true,
        duck: true,
        cue_only: true,
        send_to_virtual_source: false,
        virtual_source_active: true,
        allow_agent_soundboard: true,
        surface_open: true,
        lease_active: true,
        available: false,
        reason: Some("breaker open".into()),
        active_bank_id: Some("b-max".into()),
        active_pads: vec![SoundboardActivePad {
            bank_id: "b-max".into(),
            pad_id: "edge-pad".into(),
            label: "Edge".into(),
            cue_only: true,
            position_ms: u64::MAX,
            duration_ms: Some(u64::MAX),
            remaining_ms: Some(0),
            by: StudioCaller::Agent,
        }],
        recording_soundboard: true,
    };

    let edge_loopback = LoopbackResult {
        latency_samples: subnormal_f64,
        latency_ms: -0.0,
        sample_rate: u32::MAX,
        snr_db: f64::MIN,
        peak_snr_db: f64::MAX,
        confidence: -subnormal_f64,
        actual_quantum: Some(0),
        warnings: vec![],
    };

    check_wire_round_trip(
        &Response::SoundboardList {
            banks: vec![edge_bank],
            status: edge_status.clone(),
        },
        "ok",
    );
    check_wire_round_trip(
        &Response::StudioLoopback {
            device: Some("d".into()),
            state: LoopbackState::Completed,
            result: Some(edge_loopback.clone()),
            error: None,
        },
        "ok",
    );
    check_wire_round_trip(
        &Event::LoopbackResult {
            device: "d".into(),
            state: LoopbackState::Completed,
            result: Some(Box::new(edge_loopback)),
            error: None,
        },
        "event",
    );
    check_wire_round_trip(
        &Request::SoundboardConfigurePad {
            bank_id: "b".into(),
            pad_id: "p".into(),
            slot: Some(0),
            label: None,
            tint: None,
            mode: None,
            trim_start_ms: Some(0),
            trim_end_ms: Some(u64::MAX),
            fade_in_ms: Some(u64::MAX),
            fade_out_ms: Some(0),
            normalize: Some(false),
            gain_db: Some(-subnormal_f32),
            send_to_virtual_source: None,
            cue_only: None,
            audio_path: None,
            link_only: false,
            by: StudioCaller::User,
        },
        "op",
    );

    // Non-finite floats on required float fields: send never panics (emits JSON null), recv rejects cleanly.
    for bad_f32 in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let resp = Response::SoundboardStatus {
            status: SoundboardStatus {
                gain_db: bad_f32,
                ..SoundboardStatus::default()
            },
        };
        let mut wire = Vec::new();
        assert!(catch_unwind(AssertUnwindSafe(|| send(&mut wire, &resp))).is_ok());
        assert_recv_err_no_panic::<Response>(&wire, "non-finite f32 in SoundboardStatus");
    }

    for bad_f64 in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let ev = Event::LoopbackResult {
            device: "d".into(),
            state: LoopbackState::Completed,
            result: Some(Box::new(LoopbackResult {
                latency_samples: bad_f64,
                latency_ms: 1.0,
                sample_rate: 48_000,
                snr_db: 10.0,
                peak_snr_db: 20.0,
                confidence: 0.9,
                actual_quantum: None,
                warnings: vec![],
            })),
            error: None,
        };
        let mut wire = Vec::new();
        assert!(catch_unwind(AssertUnwindSafe(|| send(&mut wire, &ev))).is_ok());
        assert_recv_err_no_panic::<Event>(&wire, "non-finite f64 in LoopbackResult");
    }

    // Non-finite floats on optional float fields serialize as JSON `null` and decode back as `None`.
    for bad_f32 in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let req = Request::SoundboardSetLevel {
            gain_db: Some(bad_f32),
            mute: Some(false),
            duck: None,
            cue_only: None,
            send_to_virtual_source: None,
        };
        let mut wire = Vec::new();
        send(&mut wire, &req).unwrap();
        let decoded: Request = recv(&mut BufReader::new(&wire[..])).unwrap().unwrap();
        assert_eq!(
            decoded,
            Request::SoundboardSetLevel {
                gain_db: None,
                mute: Some(false),
                duck: None,
                cue_only: None,
                send_to_virtual_source: None,
            }
        );
    }

    // Bare JS non-finite tokens, quoted strings, and overflow literals are rejected cleanly.
    let bad_float_json = [
        r#"{"op":"soundboard-set-level","gain_db":"NaN"}"#,
        r#"{"op":"soundboard-set-level","gain_db":"Infinity"}"#,
        r#"{"op":"soundboard-set-level","gain_db":"-Infinity"}"#,
        r#"{"op":"soundboard-set-level","gain_db":NaN}"#,
        r#"{"op":"soundboard-set-level","gain_db":Infinity}"#,
        r#"{"op":"soundboard-set-level","gain_db":-Infinity}"#,
        r#"{"op":"soundboard-set-level","gain_db":1e400}"#,
        r#"{"op":"soundboard-set-level","gain_db":-1e400}"#,
    ];
    for json in bad_float_json {
        assert_serde_err_no_panic::<Request>(json, "non-finite float token");
    }
}

#[test]
fn long_strings_control_bytes_invalid_utf8_truncated_and_oversized_lines() {
    // Long strings + escaped NUL/control bytes round-trip cleanly.
    let long_label = "x".repeat(16 * 1024);
    let ctrl_label = "a\0b\x01c\x07d\x1be\tf\rg\nh";
    let req = Request::SoundboardConfigurePad {
        bank_id: "b1".into(),
        pad_id: "p1".into(),
        slot: Some(15),
        label: Some(format!("{long_label}-{ctrl_label}")),
        tint: Some(SoundboardPadTint::Muted),
        mode: Some(SoundboardPlayMode::Hold),
        trim_start_ms: Some(10),
        trim_end_ms: Some(500),
        fade_in_ms: Some(5),
        fade_out_ms: Some(25),
        normalize: Some(true),
        gain_db: Some(-3.5),
        send_to_virtual_source: Some(true),
        cue_only: Some(false),
        audio_path: Some(PathBuf::from(ctrl_label)),
        link_only: true,
        by: StudioCaller::Agent,
    };
    check_wire_round_trip(&req, "op");

    // Raw unescaped NUL / control bytes and invalid UTF-8 fail cleanly without panic.
    let bad_frames: &[&[u8]] = &[
        b"\0\n",
        b"{\"op\":\"soundboard-status\"}\0\n",
        b"{\"op\":\"soundboard-play\",\"pad_id\":\"a\0b\"}\n",
        b"{\"op\":\"soundboard-play\",\"pad_id\":\"a\x01b\"}\n",
        b"{\"op\":\"soundboard-play\",\"pad_id\":\"a\x1fb\"}\n",
        b"{\"op\":\"soundboard-play\",\"pad_id\":\"line\nbreak\"}\n",
        b"\xff\xfe\n",
        b"{\"op\":\"soundboard-play\",\"pad_id\":\"\xff\x80\"}\n",
        b"{\"op\":\"studio-measure-loopback\",\"device\":\"\xc3\x28\"}\n",
    ];
    for frame in bad_frames {
        assert_recv_err_no_panic::<Request>(frame, "control/non-UTF8 Request");
        assert_recv_err_no_panic::<Response>(frame, "control/non-UTF8 Response");
        assert_recv_err_no_panic::<Event>(frame, "control/non-UTF8 Event");
    }

    // Truncated JSON at every byte boundary for representative soundboard & loopback lines.
    let valid_req = serde_json::to_string(&Request::SoundboardPlay {
        bank_id: Some("podcast".into()),
        pad_id: "intro".into(),
        cue_only: true,
        by: StudioCaller::Agent,
    })
    .unwrap();
    let valid_resp = serde_json::to_string(&Response::StudioLoopback {
        device: Some("sim-podmic-usb".into()),
        state: LoopbackState::Completed,
        result: Some(LoopbackResult {
            latency_samples: 512.0,
            latency_ms: 10.666_666_666_666_666,
            sample_rate: 48_000,
            snr_db: 22.0,
            peak_snr_db: 31.0,
            confidence: 0.99,
            actual_quantum: Some(256),
            warnings: vec![],
        }),
        error: None,
    })
    .unwrap();
    let valid_ev = serde_json::to_string(&Event::SoundboardState {
        status: Box::new(SoundboardStatus::default()),
    })
    .unwrap();

    for (kind, full) in [(0, valid_req), (1, valid_resp), (2, valid_ev)] {
        let bytes = full.as_bytes();
        for cut in 1..bytes.len() {
            let prefix = &bytes[..cut];
            let mut with_nl = prefix.to_vec();
            with_nl.push(b'\n');
            match kind {
                0 => {
                    assert_recv_err_no_panic::<Request>(prefix, "truncated soundboard Request");
                    assert_recv_err_no_panic::<Request>(
                        &with_nl,
                        "truncated soundboard Request+nl",
                    );
                }
                1 => {
                    assert_recv_err_no_panic::<Response>(prefix, "truncated loopback Response");
                    assert_recv_err_no_panic::<Response>(
                        &with_nl,
                        "truncated loopback Response+nl",
                    );
                }
                _ => {
                    assert_recv_err_no_panic::<Event>(prefix, "truncated soundboard Event");
                    assert_recv_err_no_panic::<Event>(&with_nl, "truncated soundboard Event+nl");
                }
            }
        }
    }

    // Oversized lines (> MAX_REQUEST_LINE and > MAX_RESPONSE_LINE).
    let huge_req = Request::SoundboardCreateBank {
        name: "B".repeat(MAX_REQUEST_LINE + 128),
        id: None,
        by: StudioCaller::User,
    };
    let mut huge_req_wire = Vec::new();
    send(&mut huge_req_wire, &huge_req).unwrap();
    assert!(huge_req_wire.len() > MAX_REQUEST_LINE);
    assert!(huge_req_wire.len() < MAX_RESPONSE_LINE);

    assert_recv_limited_err_no_panic::<Request>(
        &huge_req_wire,
        MAX_REQUEST_LINE,
        "oversized soundboard request line",
    );
    let err = recv_limited::<Request>(&mut BufReader::new(&huge_req_wire[..]), MAX_REQUEST_LINE)
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    // Still decodes under MAX_RESPONSE_LINE.
    let decoded: Request = recv(&mut BufReader::new(&huge_req_wire[..]))
        .unwrap()
        .unwrap();
    assert_eq!(decoded, huge_req);

    // > MAX_RESPONSE_LINE rejected cleanly without holding the line.
    let mut over_resp = Vec::with_capacity(MAX_RESPONSE_LINE + 64);
    over_resp.extend_from_slice(br#"{"ok":"soundboard-bank-deleted","bank_id":""#);
    over_resp.resize(MAX_RESPONSE_LINE + 16, b'a');
    over_resp.extend_from_slice(br#""}"#);
    over_resp.push(b'\n');
    let err = recv::<Response>(&mut BufReader::new(&over_resp[..])).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);

    let mut scratch = String::new();
    let err = read_line_limited(
        &mut BufReader::new(&over_resp[..]),
        &mut scratch,
        MAX_RESPONSE_LINE,
    )
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(scratch.is_empty());
}

// -----------------------------------------------------------------------------------------------
// 4. Concurrent Clients & Broken Socket Disconnects
// -----------------------------------------------------------------------------------------------

#[test]
fn concurrent_clients_and_broken_socket_disconnects_never_panic_or_hang() {
    let dir = temp_socket_dir();

    // Part A: 6 concurrent request clients + 1 event subscriber running in parallel.
    let sock = dir.0.join("concurrent.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let total_conns = 7usize;

    let server = std::thread::spawn(move || {
        let mut workers = Vec::new();
        for _ in 0..total_conns {
            let (stream, _) = listener.accept().unwrap();
            workers.push(std::thread::spawn(move || {
                let mut w = stream.try_clone().unwrap();
                let mut r = BufReader::new(stream);
                let hello: Request = recv(&mut r).unwrap().unwrap();
                assert!(matches!(
                    hello,
                    Request::Hello {
                        version: VERSION,
                        ..
                    }
                ));
                send(
                    &mut w,
                    &Response::Hello {
                        version: VERSION,
                        experimental: Default::default(),
                    },
                )
                .unwrap();

                let mut rng = Rng::new(0x1234_5678_9abc_def0);
                while let Some(req) = recv::<Request>(&mut r).unwrap() {
                    match req {
                        Request::Subscribe => {
                            send(&mut w, &Response::Subscribed).unwrap();
                            for i in 0..15 {
                                let ev = gen_sb_loopback_event(&mut rng, i);
                                if send(&mut w, &ev).is_err() {
                                    break;
                                }
                            }
                            break;
                        }
                        Request::StudioMeasureLoopback { device, .. } => {
                            let resp = Response::StudioLoopback {
                                device: Some(device),
                                state: LoopbackState::Measuring,
                                result: None,
                                error: None,
                            };
                            send(&mut w, &resp).unwrap();
                        }
                        _ => {
                            let resp = Response::SoundboardStatus {
                                status: gen_soundboard_status(&mut rng),
                            };
                            send(&mut w, &resp).unwrap();
                        }
                    }
                }
            }));
        }
        for w in workers {
            w.join().unwrap();
        }
    });

    let mut handles = Vec::new();
    for tid in 0..6usize {
        let p = sock.clone();
        handles.push(std::thread::spawn(move || {
            let mut client = Client::connect_to(&p, &format!("worker-{tid}")).unwrap();
            client.set_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut rng = Rng::new(0x9999_0000_0000_0000 + tid as u64);
            for i in 0..30 {
                let req = gen_sb_loopback_request(&mut rng, i + tid);
                let resp = client.call(&req).unwrap();
                assert!(matches!(
                    resp,
                    Response::SoundboardStatus { .. } | Response::StudioLoopback { .. }
                ));
            }
        }));
    }

    let ev_client = Client::connect_to(&sock, "sub").unwrap();
    let mut events = ev_client.into_events().unwrap();
    let mut ev_count = 0usize;
    while let Some(ev) = events.next_event().unwrap() {
        assert!(matches!(
            ev,
            Event::SoundboardChanged { .. }
                | Event::SoundboardState { .. }
                | Event::SoundboardPadFinished { .. }
                | Event::LoopbackResult { .. }
        ));
        ev_count += 1;
    }
    assert_eq!(ev_count, 15);

    for h in handles {
        h.join().unwrap();
    }
    server.join().unwrap();

    // Part B: Broken socket disconnects (mid-frame EOF, immediate EOF, timeout, oversized reply).
    // 1. Mid-frame EOF on SoundboardStatus reply
    let sock_mid = dir.0.join("mid.sock");
    let l_mid = UnixListener::bind(&sock_mid).unwrap();
    let t_mid = std::thread::spawn(move || {
        let (mut s, _) = l_mid.accept().unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let _: Request = recv(&mut r).unwrap().unwrap();
        send(
            &mut s,
            &Response::Hello {
                version: VERSION,
                experimental: Default::default(),
            },
        )
        .unwrap();
        let _: Request = recv(&mut r).unwrap().unwrap();
        s.write_all(br#"{"ok":"soundboard-status","status":{"gain_db":"#)
            .unwrap();
        s.flush().unwrap();
        drop(s);
    });
    let mut c_mid = Client::connect_to(&sock_mid, "cli").unwrap();
    let err = c_mid.call(&Request::SoundboardStatus).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert_eq!(
        c_mid.call(&Request::SoundboardStatus).unwrap_err().kind(),
        io::ErrorKind::NotConnected
    );
    t_mid.join().unwrap();

    // 2. Client drops mid-session while server tries to write events -> server exits cleanly without panic.
    let sock_drop = dir.0.join("drop.sock");
    let l_drop = UnixListener::bind(&sock_drop).unwrap();
    let t_drop = std::thread::spawn(move || {
        let (mut s, _) = l_drop.accept().unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let _: Request = recv(&mut r).unwrap().unwrap();
        send(
            &mut s,
            &Response::Hello {
                version: VERSION,
                experimental: Default::default(),
            },
        )
        .unwrap();
        let _: Request = recv(&mut r).unwrap().unwrap();
        send(&mut s, &Response::Subscribed).unwrap();
        for _ in 0..200 {
            if send(
                &mut s,
                &Event::SoundboardState {
                    status: Box::new(SoundboardStatus::default()),
                },
            )
            .is_err()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    });
    let c_drop = Client::connect_to(&sock_drop, "gui").unwrap();
    let mut ev_drop = c_drop.into_events().unwrap();
    let stopper = ev_drop.stopper().unwrap();
    let waiter = std::thread::spawn(move || ev_drop.next_event());
    stopper.stop();
    let _ = waiter.join().unwrap();
    t_drop.join().unwrap();

    // 3. Stalled server triggers timeout cleanly and permanently marks connection broken.
    let sock_stall = dir.0.join("stall.sock");
    let l_stall = UnixListener::bind(&sock_stall).unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let t_stall = std::thread::spawn(move || {
        let (mut s, _) = l_stall.accept().unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let _: Request = recv(&mut r).unwrap().unwrap();
        send(
            &mut s,
            &Response::Hello {
                version: VERSION,
                experimental: Default::default(),
            },
        )
        .unwrap();
        let _: Option<Request> = recv(&mut r).unwrap();
        let _ = done_rx.recv();
    });
    let mut c_stall = Client::connect_to(&sock_stall, "mcp").unwrap();
    c_stall
        .set_timeout(Some(Duration::from_millis(80)))
        .unwrap();
    let err = c_stall
        .call(&Request::StudioMeasureLoopback {
            device: "usb-3-2".into(),
            headphones_confirmed: true,
            sink: None,
        })
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    assert_eq!(
        c_stall
            .call(&Request::StudioCancelLoopback)
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotConnected
    );
    done_tx.send(()).unwrap();
    t_stall.join().unwrap();
}

// -----------------------------------------------------------------------------------------------
// 5. Deterministic Mutation Fuzzing on Soundboard & Loopback Frames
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
fn mutated_soundboard_and_loopback_frames_never_panic() {
    let mut rng = Rng::new(0xdead_beef_5b04_2026);

    let mut seeds_req = Vec::new();
    let mut seeds_resp = Vec::new();
    let mut seeds_ev = Vec::new();
    for i in 0..36 {
        let mut buf = Vec::new();
        send(&mut buf, &gen_sb_loopback_request(&mut rng, i)).unwrap();
        seeds_req.push(buf);

        let mut buf = Vec::new();
        send(&mut buf, &gen_sb_loopback_response(&mut rng, i)).unwrap();
        seeds_resp.push(buf);

        let mut buf = Vec::new();
        send(&mut buf, &gen_sb_loopback_event(&mut rng, i)).unwrap();
        seeds_ev.push(buf);
    }

    for iter in 0..900 {
        let kind = iter % 3;
        let base = match kind {
            0 => &seeds_req[rng.next_usize(seeds_req.len())],
            1 => &seeds_resp[rng.next_usize(seeds_resp.len())],
            _ => &seeds_ev[rng.next_usize(seeds_ev.len())],
        };
        let mut mutated = base.clone();

        match rng.next_usize(6) {
            0 => {
                if !mutated.is_empty() {
                    let pos = rng.next_usize(mutated.len());
                    mutated[pos] = rng.next_u8();
                }
            }
            1 => {
                let len = rng.next_usize(mutated.len());
                mutated.truncate(len);
            }
            2 => {
                let pos = rng.next_usize(mutated.len() + 1);
                let byte = rng.next_u8();
                mutated.insert(pos, byte);
            }
            3 => {
                if mutated.ends_with(b"\n") {
                    mutated.pop();
                }
                mutated.extend_from_slice(b" \x00\xffgarbage\n");
            }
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
                                    2 => serde_json::json!(-1),
                                    3 => serde_json::json!("Infinity"),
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
