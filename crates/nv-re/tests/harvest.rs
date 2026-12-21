//! Tests for the harvest tools (`pairs`, `values`, `coverage`) on synthetic captures, and a
//! check that the Windows capture script follows the plan in `podmic.rs`. No real captures.

mod common;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use common::*;
use nv_re::analysis::{Action, Sidecar};
use nv_re::capture::Capture;
use nv_re::coverage::{self, CoverageOpts};
use nv_re::model::hex_short;
use nv_re::pairs::{self, PairOpts, PairStatus};
use nv_re::podmic::{self, Plan, SettingKind};
use nv_re::values::{self, ValueOpts};

fn qa_capture(dir: &Path, fmt: Fmt) -> Capture {
    open_scenario(dir, fmt, "qa.pcapng", &qa_ops())
}

#[test]
fn pairs_match_questions_and_answers_in_order() {
    let dir = tempfile::tempdir().unwrap();
    for fmt in ALL {
        let cap = qa_capture(dir.path(), fmt);
        let rows = pairs::pairs(&cap.transfers, &PairOpts::default());
        let st: Vec<(f64, PairStatus)> = rows
            .iter()
            .map(|p| ((p.t() * 1000.0).round() / 1000.0, p.status))
            .collect();
        assert_eq!(
            st,
            vec![
                (1.0, PairStatus::Ok),
                (2.0, PairStatus::Ok),
                (2.001, PairStatus::Ok),
                (3.0, PairStatus::NoAnswer),
                (3.4, PairStatus::Late),
                (5.0, PairStatus::EchoDiffers),
                (7.0, PairStatus::Unsolicited),
                (8.0, PairStatus::Ok),
                (9.0, PairStatus::Control),
            ],
            "{fmt:?}"
        );
        // First in, first out: the second question gets the second answer.
        assert_eq!(
            rows[1].answer.as_ref().unwrap().data,
            vec![0x0a, 0x14, 0x41, 1]
        );
        assert_eq!(
            rows[2].answer.as_ref().unwrap().data,
            vec![0x0a, 0x3d, 0x41, 0]
        );
        let l = rows[0].latency().unwrap();
        assert!((l - 0.004).abs() < 1e-4, "{l}");
        // A late answer is never read as the answer to the next question (F6).
        assert!(rows[3].answer.is_none());
        assert_eq!(rows[5].answer.as_ref().unwrap().data[1], 0x14);
        // Interrupt OUT is a question too.
        assert!(rows[7].question.as_ref().unwrap().label.contains("OUT"));
        assert_eq!(rows[8].answer.as_ref().unwrap().data, vec![1, 0x42]);
        assert!(rows[8].latency().is_none());

        // A longer timeout turns the late answer into an answer.
        let long = pairs::pairs(
            &cap.transfers,
            &PairOpts {
                timeout: 1.0,
                ..Default::default()
            },
        );
        assert_eq!(long[3].status, PairStatus::Ok);
        // Without the echo check the mismatched command byte passes.
        let no_echo = pairs::pairs(
            &cap.transfers,
            &PairOpts {
                echo_byte: None,
                ..Default::default()
            },
        );
        assert!(no_echo.iter().all(|p| p.status != PairStatus::EchoDiffers));
    }
}

#[test]
fn pairs_window_device_text_csv_and_groups() {
    let dir = tempfile::tempdir().unwrap();
    let cap = qa_capture(dir.path(), Fmt::UsbPcap15);
    let win = pairs::pairs(
        &cap.transfers,
        &PairOpts {
            from: Some(1.5),
            to: Some(2.5),
            ..Default::default()
        },
    );
    assert_eq!(win.len(), 2);
    let other = pairs::pairs(
        &cap.transfers,
        &PairOpts {
            device: Some(99),
            ..Default::default()
        },
    );
    assert!(other.is_empty());

    let rows = pairs::pairs(&cap.transfers, &PairOpts::default());
    let text = pairs::format_pairs(&rows);
    assert!(
        text.contains("SET_REPORT id=0x09 [09 3e 01 00]  =>  ep0x82 IN [0a 3e 41 10]"),
        "{text}"
    );
    assert!(text.contains("no answer"));
    let csv = pairs::pairs_csv(&rows);
    assert_eq!(csv.lines().count(), rows.len() + 1);
    assert!(csv.starts_with("t,device,status,latency_ms,"));
    assert!(csv.contains(",echo differs,"));

    let g = pairs::group(&rows);
    let q = g
        .iter()
        .find(|g| g.question == "SET_REPORT id=0x09 [09 3e 01 00]")
        .unwrap();
    assert_eq!((q.count, q.answered, q.echo_differs), (3, 2, 1));
    assert!(q.latency.is_some());
    let gt = pairs::format_groups(&g, 8);
    assert!(gt.contains("3x, answered 2"), "{gt}");
    assert!(gt.contains("(unsolicited)"));
}

#[test]
fn hex_short_counts_trailing_zeros() {
    assert_eq!(hex_short(&[9, 0x14, 1, 0, 0, 0, 0]), "09 14 01 +4x00");
    assert_eq!(hex_short(&[9, 0, 0]), "09 00 00");
    assert_eq!(hex_short(&[0; 5]), "+5x00");
}

/// A drag: the same register goes 10, 20, 30, 20, 10; a second register once.
fn drag_ops() -> Vec<Op> {
    let w = |t: f64, v: u8| Op::Control {
        t,
        setup: setup(0x21, 9, 0x0209, 3, 4),
        data: vec![9, 0x50, 0, v],
    };
    let mut ops = vec![
        Op::Control {
            t: 0.0,
            setup: setup(0x80, 6, 0x0100, 0, 18),
            data: device_desc(),
        },
        Op::Control {
            t: 0.05,
            setup: setup(0x80, 6, 0x0200, 0, 255),
            data: config_desc(),
        },
    ];
    for (i, v) in [10u8, 20, 30, 20, 10].iter().enumerate() {
        ops.push(w(1.0 + i as f64 * 0.1, *v));
    }
    ops.push(Op::Control {
        t: 3.0,
        setup: setup(0x21, 9, 0x0209, 3, 4),
        data: vec![9, 0x51, 0, 1],
    });
    ops.push(Op::IntrIn {
        t: 3.01,
        ep: 0x81,
        data: vec![0x0a, 0x51, 0x41, 1],
    });
    ops
}

#[test]
fn values_lists_distinct_values_in_order() {
    let dir = tempfile::tempdir().unwrap();
    for fmt in ALL {
        let cap = open_scenario(dir.path(), fmt, "drag.pcapng", &drag_ops());
        let regs = values::values(&cap.transfers, &ValueOpts::default(), &[]);
        assert_eq!(regs.len(), 1, "{fmt:?}: one register without a prefix");
        let r = &regs[0];
        assert_eq!(r.total, 6);
        let data: Vec<Vec<u8>> = r.values.iter().map(|v| v.data.clone()).collect();
        assert_eq!(
            data,
            vec![
                vec![9, 0x50, 0, 10],
                vec![9, 0x50, 0, 20],
                vec![9, 0x50, 0, 30],
                vec![9, 0x51, 0, 1]
            ]
        );
        assert_eq!(r.values[0].count, 2);
        assert!((r.values[0].last_t - 1.4).abs() < 1e-6);
        assert_eq!(r.values[1].changed, vec![3]);
        assert_eq!(r.values[3].changed, vec![1, 3]);
        assert_eq!(r.varying(), vec![1, 3]);

        // With the command byte in the register, the two commands are apart.
        let regs = values::values(
            &cap.transfers,
            &ValueOpts {
                prefix: 2,
                ..Default::default()
            },
            &[],
        );
        assert_eq!(regs.len(), 2);
        assert!(regs[0].key.ends_with("[09 50]"), "{}", regs[0].key);
        assert_eq!(regs[0].values.len(), 3);

        // Answers are only listed when asked for.
        let with = values::values(
            &cap.transfers,
            &ValueOpts {
                answers: true,
                ..Default::default()
            },
            &[],
        );
        assert!(with.iter().any(|r| r.key.starts_with("D>H ep0x81")));
    }
}

#[test]
fn values_names_the_action_and_writes_csv() {
    let dir = tempfile::tempdir().unwrap();
    let cap = open_scenario(dir.path(), Fmt::UsbPcap, "drag.pcapng", &drag_ops());
    let acts = vec![
        Action {
            t: 0.95,
            what: "comp.threshold".into(),
            value: Some(toml::Value::Integer(-60)),
        },
        Action {
            t: 1.15,
            what: "comp.threshold".into(),
            value: Some(toml::Value::String("drag up start".into())),
        },
    ];
    let regs = values::values(&cap.transfers, &ValueOpts::default(), &acts);
    let v = &regs[0].values;
    assert_eq!(
        v[0].action,
        Some(("comp.threshold".to_string(), "-60".to_string()))
    );
    assert_eq!(v[2].action.as_ref().unwrap().1, "drag up start");
    let text = values::format_values(&regs);
    assert!(text.contains("comp.threshold=-60"), "{text}");
    assert!(text.contains("4 distinct values in 6 transfers"), "{text}");
    let csv = values::values_csv(&regs);
    assert!(csv.starts_with("register,n,first_t,"));
    assert_eq!(csv.lines().count(), 5);
    assert!(
        csv.contains(",09 50 00 1e,3,comp.threshold,drag up start"),
        "{csv}"
    );
}

#[test]
fn reads_classic_pcap_and_cut_off_pcapng() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("usbpcapcmd.pcap");
    write_pcap(&p, &qa_ops());
    let cap = Capture::open(&p).unwrap();
    assert_eq!(cap.link_types, vec![249]);
    assert_eq!(cap.devices[&(BUS, u16::from(DEV))].vid, Some(0x19f7));
    assert!((cap.first_epoch.unwrap() - BASE).abs() < 1e-3);
    let rows = pairs::pairs(&cap.transfers, &PairOpts::default());
    assert_eq!(rows.len(), 9);
    assert!(cap.truncated.is_none());

    // A capture tool that was killed leaves half a block at the end.
    let p = dir.path().join("cut.pcapng");
    write(&p, Fmt::UsbPcap, &qa_ops());
    let mut bytes = std::fs::read(&p).unwrap();
    bytes.truncate(bytes.len() - 10);
    std::fs::write(&p, &bytes).unwrap();
    let cap = Capture::open(&p).unwrap();
    assert!(cap.truncated.is_some());
    assert!(cap.packets > 10);
    assert!(nv_re::analysis::summary(&cap).contains("damaged block"));

    let p = dir.path().join("junk.pcapng");
    std::fs::write(&p, b"hello world").unwrap();
    assert!(Capture::open(&p).is_err());
}

#[test]
fn sidecar_bom_window_and_epoch_offset() {
    let text = "\u{feff}[meta]\nwindow = 6\nt0_epoch = 1700000001.5\nt_offset = 0.25\n\
                [[action]]\nt = 0.5\nwhat = \"a\"\n";
    let side = Sidecar::parse(text).unwrap();
    assert_eq!(side.window(), Some(6.0));
    assert_eq!(side.offset(), 0.25);
    let dir = tempfile::tempdir().unwrap();
    let cap = qa_capture(dir.path(), Fmt::UsbPcap);
    // The clock started 1.5 s after the first packet.
    assert!((side.offset_for(&cap) - 1.5).abs() < 1e-6);
    // A clock far off falls back to t_offset.
    let far = Sidecar::parse("[meta]\nt0_epoch = 1600000000.0\nt_offset = 0.25\n").unwrap();
    assert_eq!(far.offset_for(&cap), 0.25);
}

#[test]
fn names_and_firmware() {
    assert_eq!(
        coverage::parse_name("20270105-1930_podmicusb_fw1.1.9_central2.2.0_W10_comp-threshold"),
        (Some("W10".into()), Some("1.1.9".into()))
    );
    assert_eq!(
        coverage::parse_name("20270105-1930_podmicusb_fw1.1.9_linux_L1_plug"),
        (Some("L1".into()), Some("1.1.9".into()))
    );
    assert_eq!(coverage::parse_name("notes"), (None, None));
    assert_eq!(podmic::fw_from_bcd(0x0119), "1.1.9");
    assert_eq!(podmic::fw_from_bcd(0x0231), "2.3.1");
}

// ------------------------------------------------------------------ coverage

const PREFIX: &str = "20270105-1930_podmicusb_fw1.1.9_central2.2.0";

fn rec(dir: &Path, code_desc: &str, ops: &[Op], sidecar: Option<&str>) {
    let stem = format!("{PREFIX}_{code_desc}");
    write(&dir.join(format!("{stem}.pcapng")), Fmt::UsbPcap15, ops);
    if let Some(s) = sidecar {
        std::fs::write(dir.join(format!("{stem}.toml")), s).unwrap();
    }
}

fn descriptors() -> Vec<Op> {
    vec![
        Op::Control {
            t: 0.0,
            setup: setup(0x80, 6, 0x0100, 0, 18),
            data: device_desc(),
        },
        Op::Control {
            t: 0.05,
            setup: setup(0x80, 6, 0x0200, 0, 255),
            data: config_desc(),
        },
    ]
}

/// Descriptors, then one SET_REPORT per (t, value).
fn writes_at(points: &[(f64, u8)]) -> Vec<Op> {
    let mut ops = descriptors();
    for (t, v) in points {
        ops.push(Op::Control {
            t: *t,
            setup: setup(0x21, 9, 0x0209, 3, 4),
            data: vec![9, 0x60, 0, *v],
        });
    }
    ops
}

fn sidecar(session: &str, actions: &[(f64, &str, &str)]) -> String {
    let mut s = format!(
        "[meta]\ndevice = \"podmicusb\"\nfw = \"1.1.9\"\nsession = \"{session}\"\nt_offset = 0.0\n"
    );
    for (t, what, value) in actions {
        s.push_str(&format!(
            "\n[[action]]\nt = {t}\nwhat = \"{what}\"\nvalue = \"{value}\"\n"
        ));
    }
    s
}

fn harvest_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    rec(
        d,
        "W1_plug",
        &descriptors(),
        Some(&sidecar("W1", &[(1.0, "plug", "")])),
    );
    rec(
        d,
        "W2_central-open",
        &qa_ops(),
        Some(&sidecar("W2", &[(0.5, "central.open", "")])),
    );
    // High-pass: on and off, each with a write 0.5 s after it was logged.
    rec(
        d,
        "W4_hpf",
        &writes_at(&[(1.5, 1), (3.5, 0), (5.5, 1)]),
        Some(&sidecar(
            "W4",
            &[
                (1.0, "hpf.enabled", "on"),
                (3.0, "hpf.enabled", "off"),
                (5.0, "hpf.enabled", "on"),
            ],
        )),
    );
    // Gain: three fixed points with writes, one without, no drag.
    rec(
        d,
        "W5_gain",
        &writes_at(&[(1.5, 22), (3.5, 40), (5.5, 63)]),
        Some(&sidecar(
            "W5",
            &[
                (1.0, "input.gain", "22"),
                (3.0, "input.gain", "40"),
                (5.0, "input.gain", "63"),
                (20.0, "input.gain", "50"),
            ],
        )),
    );
    // Monitor mix is not in Central.
    rec(
        d,
        "W6_monitor",
        &writes_at(&[(1.5, 1), (3.5, 0)]),
        Some(&sidecar(
            "W6",
            &[
                (1.0, "input.mute", "on"),
                (3.0, "input.mute", "off"),
                (4.0, "monitor.mix", "n/a"),
                (4.5, "made.up", "1"),
            ],
        )),
    );
    // A threshold sweep: five points and a drag.
    let mut pts = Vec::new();
    let mut acts = Vec::new();
    for (i, v) in ["-60", "-45", "-30", "-15", "0"].iter().enumerate() {
        let t = 1.0 + 2.0 * i as f64;
        pts.push((t + 0.5, i as u8));
        acts.push((t, "comp.threshold", *v));
    }
    pts.push((12.5, 9));
    acts.push((12.0, "comp.threshold", "drag up start"));
    let leaked: Vec<(f64, &str, &str)> = acts;
    rec(
        d,
        "W10_comp-threshold",
        &writes_at(&pts),
        Some(&sidecar("W10", &leaked)),
    );
    // A recording that was thrown away is not counted.
    let gone = d.join("discarded");
    std::fs::create_dir(&gone).unwrap();
    rec(
        &gone,
        "W3_idle",
        &descriptors(),
        Some(&sidecar("W3", &[(1.0, "idle", "")])),
    );
    dir
}

fn row<'a>(rep: &'a coverage::Report, key: &str) -> &'a coverage::Row {
    rep.rows.iter().find(|r| r.setting.key == key).unwrap()
}

#[test]
fn coverage_finds_sets_and_gaps() {
    let dir = harvest_dir();
    let recs = coverage::find(&[dir.path().to_path_buf()]).unwrap();
    assert_eq!(recs.len(), 6, "discarded/ is skipped");
    let rep = coverage::coverage(&recs, &CoverageOpts::default());
    assert!(rep.errors.is_empty(), "{:?}", rep.errors);

    assert_eq!(row(&rep, "hpf.enabled").status, "set");
    let gain = row(&rep, "input.gain");
    assert_eq!(gain.status, "partial");
    assert_eq!(gain.points.len(), 3);
    assert_eq!(gain.logged_values.len(), 4);
    assert_eq!(row(&rep, "input.mute").status, "set");
    assert_eq!(row(&rep, "monitor.mix").status, "not in Central");
    let thr = row(&rep, "comp.threshold");
    assert_eq!((thr.status, thr.drag), ("set", true));
    assert_eq!(row(&rep, "comp.ratio").status, "missing");
    assert!(rep.unknown_keys.contains("made.up"));

    assert!(rep.missing.contains(&"W3"));
    assert!(rep.missing.contains(&"L1"));
    assert!(!rep.missing.contains(&"W4"));
    assert!(!rep.missing.contains(&"W23"), "part 6 is not required");

    let w1 = rep
        .recordings
        .iter()
        .find(|c| c.code.as_deref() == Some("W1"))
        .unwrap();
    assert!(w1.descriptors);
    assert_eq!(w1.capture_fw.as_deref(), Some("1.1.9"));
    assert!(w1.problems.is_empty(), "{:?}", w1.problems);
    let w2 = rep
        .recordings
        .iter()
        .find(|c| c.code.as_deref() == Some("W2"))
        .unwrap();
    assert!(w2.hid_writes > 0 && w2.answers > 0, "{w2:?}");
    assert!(w2.problems.is_empty(), "{:?}", w2.problems);

    let text = coverage::format_report(&rep);
    assert!(text.contains("Windows sessions missing: W3"), "{text}");
    assert!(
        text.contains("input.gain (W5): partial (3/5 points with writes, no drag)"),
        "{text}"
    );
    assert!(
        text.contains("keys that are not in the plan: made.up"),
        "{text}"
    );
}

#[test]
fn coverage_flags_failed_expectations_and_mixed_firmware() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    // W2 without answers or descriptors; W4 with no writes at all.
    let stem = format!("{PREFIX}_W2_central-open");
    write(&d.join(format!("{stem}.pcapng")), Fmt::UsbPcap, &[]);
    rec(
        d,
        "W4_hpf",
        &descriptors(),
        Some(&sidecar("W4", &[(1.0, "hpf.enabled", "on")])),
    );
    // A sidecar that disagrees with its file name.
    std::fs::write(
        d.join(format!("{PREFIX}_W5_gain.toml")),
        sidecar("W6", &[(1.0, "input.gain", "1")]),
    )
    .unwrap();
    let rep = coverage::coverage(
        &coverage::find(&[PathBuf::from(d)]).unwrap(),
        &CoverageOpts::default(),
    );
    let probs = |code: &str| -> Vec<String> {
        rep.recordings
            .iter()
            .filter(|c| c.code.as_deref() == Some(code))
            .flat_map(|c| c.problems.clone())
            .collect()
    };
    let w2 = probs("W2").join("|");
    assert!(w2.contains("no descriptors"), "{w2}");
    assert!(w2.contains("no HID writes"), "{w2}");
    assert!(w2.contains("no answers"), "{w2}");
    assert!(probs("W4").join("|").contains("no host writes"));
    let w6 = probs("W6").join("|");
    assert!(w6.contains("file name says W5, sidecar says W6"), "{w6}");
    assert!(w6.contains("no capture file"), "{w6}");
    assert_eq!(row(&rep, "hpf.enabled").status, "no writes");

    // A second firmware in the set is an error, unless one is picked.
    let other = d.join("fw2");
    std::fs::create_dir(&other).unwrap();
    write(
        &other.join("20270106-1000_podmicusb_fw1.2.0_central2.2.0_W1_plug.pcapng"),
        Fmt::UsbPcap,
        &descriptors(),
    );
    let recs = coverage::find(&[PathBuf::from(d)]).unwrap();
    let rep = coverage::coverage(&recs, &CoverageOpts::default());
    assert!(
        rep.errors
            .iter()
            .any(|e| e.contains("more than one firmware"))
    );
    let only = coverage::coverage(
        &recs,
        &CoverageOpts {
            fw: Some("1.2.0".into()),
            ..Default::default()
        },
    );
    assert!(only.errors.is_empty());
    assert_eq!(only.recordings.len(), 1);
    // bcdDevice 0x0119 reads 1.1.9, the name says 1.2.0.
    assert!(
        only.recordings[0]
            .problems
            .iter()
            .any(|p| p.contains("bcdDevice"))
    );
}

#[test]
fn coverage_uses_the_capture_clock_from_the_sidecar() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    // Writes at 3.5 s on the capture clock; the script's clock started 2 s after the first
    // packet, so the action is logged at 1.0.
    let side = format!(
        "[meta]\nsession = \"W4\"\nfw = \"1.1.9\"\nt0_epoch = {}\nwindow = 1.0\n\
         [[action]]\nt = 1.0\nwhat = \"hpf.enabled\"\nvalue = \"on\"\n\
         [[action]]\nt = 4.0\nwhat = \"hpf.enabled\"\nvalue = \"off\"\n",
        BASE + 2.0
    );
    rec(d, "W4_hpf", &writes_at(&[(3.5, 1), (6.5, 0)]), Some(&side));
    let rep = coverage::coverage(
        &coverage::find(&[PathBuf::from(d)]).unwrap(),
        &CoverageOpts::default(),
    );
    let c = &rep.recordings[0];
    assert_eq!(c.actions_with_writes, 2, "{c:?}");
    // Without the epoch the writes fall outside the 1 s window.
    let side = side.replace(&format!("t0_epoch = {}\n", BASE + 2.0), "");
    rec(d, "W4_hpf", &writes_at(&[(3.5, 1), (6.5, 0)]), Some(&side));
    let rep = coverage::coverage(
        &coverage::find(&[PathBuf::from(d)]).unwrap(),
        &CoverageOpts::default(),
    );
    assert_eq!(rep.recordings[0].actions_with_writes, 0);
}

#[test]
fn coverage_takes_the_nt_usb_plus_plan_from_the_file_names_and_never_mixes_microphones() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let nt = "20261220-1000_ntusbplus_fw1.0.0_central2.2.0";
    let side = "[meta]\ndevice = \"ntusbplus\"\nfw = \"1.0.0\"\nsession = \"W4\"\nt_offset = 0.0\n\
                \n[[action]]\nt = 1.0\nwhat = \"hpf.mode\"\nvalue = \"Off\"\n\
                \n[[action]]\nt = 3.0\nwhat = \"hpf.mode\"\nvalue = \"75 Hz\"\n\
                \n[[action]]\nt = 5.0\nwhat = \"hpf.mode\"\nvalue = \"100 Hz\"\n";
    write(
        &d.join(format!("{nt}_W4_hpf.pcapng")),
        Fmt::UsbPcap15,
        &writes_at(&[(1.5, 0), (3.5, 1), (5.5, 2)]),
    );
    std::fs::write(d.join(format!("{nt}_W4_hpf.toml")), side).unwrap();
    assert_eq!(
        coverage::parse_device(&format!("{nt}_W4_hpf")).as_deref(),
        Some("ntusbplus")
    );
    assert_eq!(
        coverage::parse_device(&format!("{PREFIX}_W4_hpf")).as_deref(),
        Some("podmicusb")
    );
    assert_eq!(coverage::parse_device("20261220-1000_other_fw1_x_W1"), None);

    let recs = coverage::find(&[PathBuf::from(d)]).unwrap();
    let rep = coverage::coverage(&recs, &CoverageOpts::default());
    assert!(rep.errors.is_empty(), "{:?}", rep.errors);
    assert_eq!(rep.plan.unwrap().device, "ntusbplus");
    assert_eq!(row(&rep, "hpf.mode").status, "set");
    assert_eq!(row(&rep, "input.gain").status, "missing");
    assert!(rep.rows.iter().all(|r| r.setting.key != "processing.mode"));
    assert!(rep.missing.contains(&"W1") && rep.missing.contains(&"L4"));
    assert!(!rep.missing.contains(&"W16"), "part 6 is not required");
    let text = coverage::format_report(&rep);
    assert!(text.contains("Coverage of the NT-USB+"), "{text}");
    assert!(text.contains("Read back (Lest) needs W12, W13"), "{text}");

    // A PodMic recording in the same set: never mixed, unless one microphone is picked.
    rec(
        d,
        "W1_plug",
        &descriptors(),
        Some(&sidecar("W1", &[(1.0, "plug", "")])),
    );
    let recs = coverage::find(&[PathBuf::from(d)]).unwrap();
    let rep = coverage::coverage(&recs, &CoverageOpts::default());
    assert!(
        rep.errors
            .iter()
            .any(|e| e.contains("more than one microphone")),
        "{:?}",
        rep.errors
    );
    let only = coverage::coverage(
        &recs,
        &CoverageOpts {
            device: Some("ntusbplus".into()),
            ..Default::default()
        },
    );
    assert!(only.errors.is_empty(), "{:?}", only.errors);
    assert_eq!(only.recordings.len(), 1);
    assert_eq!(only.recordings[0].code.as_deref(), Some("W4"));
    let pod = coverage::coverage(
        &recs,
        &CoverageOpts {
            device: Some("podmicusb".into()),
            ..Default::default()
        },
    );
    assert_eq!(pod.recordings.len(), 1);
    assert_eq!(pod.plan.unwrap().name, "PodMic USB");
    let bad = coverage::coverage(
        &recs,
        &CoverageOpts {
            device: Some("nope".into()),
            ..Default::default()
        },
    );
    assert!(
        bad.errors[0].contains("no plan for the device nope"),
        "{:?}",
        bad.errors
    );
}

// ------------------------------------------------------------------ the Windows script

fn script() -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/windows/podmic-capture.ps1");
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

/// The first single-quoted argument after each of the given function names in the script.
fn first_args(text: &str, functions: &[&str]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for f in functions {
        let pat = format!("{f} '");
        let mut rest = text;
        while let Some(p) = rest.find(&pat) {
            let after = &rest[p + pat.len()..];
            if let Some(end) = after.find('\'') {
                out.insert(after[..end].to_string());
            }
            rest = after;
        }
    }
    out
}

const STEP_FUNCTIONS: &[&str] = &[
    "StepLog",
    "StepsToggle",
    "StepsChoice",
    "StepsSlider",
    "StepsPoints",
    "StepsFixed",
    "StepsDrag",
    "UnplugSoon",
];

/// Functions that make one recording; the first argument is its session code.
const REC_FUNCTIONS: &[&str] = &[
    "Rec",
    "RecPlug",
    "RecCentralOpen",
    "RecIdle",
    "RecState",
    "RecReplug",
    "RecPresets",
];

/// The part of the script between `# ==== plan <device>` and `# ==== end plan <device>`.
fn plan_section<'a>(text: &'a str, device: &str) -> &'a str {
    let start = format!("# ==== plan {device}");
    let end = format!("# ==== end plan {device}");
    let a = text
        .find(&start)
        .unwrap_or_else(|| panic!("the script has no plan for {device}"));
    let b = text[a..]
        .find(&end)
        .unwrap_or_else(|| panic!("the plan for {device} has no end"));
    &text[a..a + b]
}

#[test]
fn windows_script_is_plain_ascii_and_never_writes_to_the_device() {
    let s = script();
    assert!(
        s.is_ascii(),
        "PowerShell 5.1 reads a script without BOM as ANSI"
    );
    // The script only captures. No HID or device access of its own.
    for bad in [
        "hidapi",
        "HidD_",
        "WriteFile",
        "DeviceIoControl",
        "Set-PnpDevice",
        "pnputil",
    ] {
        assert!(!s.contains(bad), "{bad}");
    }
    assert!(!s.contains("Invoke-WebRequest") && !s.contains("Install-Module"));
}

/// One plan against its own section of the script.
fn script_follows(s: &str, plan: &Plan) {
    let section = plan_section(s, plan.device);
    let codes = first_args(section, REC_FUNCTIONS);
    for sess in plan.sessions.iter().filter(|x| x.part > 0) {
        assert!(
            codes.contains(sess.code),
            "{}: session {} missing in the script",
            plan.device,
            sess.code
        );
    }
    for c in &codes {
        let sess = plan
            .session(c)
            .unwrap_or_else(|| panic!("{}: the script has session {c}", plan.device));
        assert!(sess.part > 0, "{c} is a Linux session");
    }
    let keys = first_args(section, STEP_FUNCTIONS);
    for st in plan.settings {
        if st.sessions.iter().any(|c| c.starts_with('W')) {
            assert!(
                keys.contains(st.key),
                "{}: key {} missing in the script",
                plan.device,
                st.key
            );
        }
    }
    let known = |k: &str| plan.setting(k).is_some() || podmic::EVENT_KEYS.contains(&k);
    for k in &keys {
        assert!(
            known(k),
            "{}: the script logs {k}, which coverage does not know",
            plan.device
        );
    }
    // The recordings both plans share log only what happens, never a setting.
    let shared = &s[..s.find("# ==== plan ").unwrap()];
    for k in first_args(shared, STEP_FUNCTIONS) {
        assert!(
            podmic::EVENT_KEYS.contains(&k.as_str()),
            "shared step logs {k}"
        );
    }
    // The points each setting needs are the same on both sides.
    for st in plan
        .settings
        .iter()
        .filter(|x| x.sessions.iter().any(|c| c.starts_with('W')))
    {
        let line = format!("'{}' = {}", st.key, st.kind.points_needed());
        assert!(
            section.contains(&line),
            "{}: the script should have {line} in its $Needs",
            plan.device
        );
    }
}

#[test]
fn windows_script_follows_the_plan() {
    let s = script();
    for plan in podmic::PLANS {
        script_follows(&s, plan);
    }
    // One script, both microphones: the device picks the plan and the folder.
    assert!(s.contains("[ValidateSet('podmicusb', 'ntusbplus', 'wirelessmicro')]"));
    assert!(s.contains("if ($Device -eq 'ntusbplus') {"));
    assert!(s.contains("Join-Path $rootDir ($Device + '-fw' + $Fw)"));
    // The NT-USB+ section has none of the PodMic's own controls.
    let nt = plan_section(&s, "ntusbplus");
    for k in ["processing.mode", "input.mute", "wheel.press", "tone.depth"] {
        assert!(!nt.contains(&format!("'{k}'")), "{k}");
    }
    // The values the script uses for markers are the ones coverage understands.
    assert!(s.contains(&format!("$NotInCentral = '{}'", podmic::NOT_IN_CENTRAL)));
    for m in [
        "'drag up start'",
        "'drag up end'",
        "'drag down start'",
        "'drag down end'",
    ] {
        assert!(s.contains(m), "{m}");
        assert!(podmic::is_drag_marker(m.trim_matches('\'')));
    }
    // Sliders get five fixed points.
    assert!(
        podmic::PLAN
            .settings
            .iter()
            .any(|x| x.kind == SettingKind::Slider)
    );
    for label in ["'min'", "'1/4'", "'mid'", "'3/4'", "'max'"] {
        assert!(s.contains(label), "{label}");
    }
}
