//! Tests on synthetic captures written with pcap-file into a temp dir. No real captures are
//! used or committed.

mod common;

use common::*;
use nv_re::analysis::{self, Action, Filter, Sidecar};
use nv_re::capture::Capture;
use nv_re::model::{Dir, Kind};
use pcap_file::DataLink;
use pcap_file::pcapng::PcapNgWriter;
use pcap_file::pcapng::blocks::interface_description::InterfaceDescriptionBlock;

#[test]
fn decodes_setup_descriptors_and_classes_for_all_link_types() {
    let dir = tempfile::tempdir().unwrap();
    for fmt in ALL {
        let cap = open_scenario(dir.path(), fmt, "a.pcapng", &scenario(0x20));
        let dev = cap
            .devices
            .get(&(BUS, u16::from(DEV)))
            .expect("device seen");
        assert_eq!(dev.vid, Some(0x19f7));
        assert_eq!(dev.pid, Some(0x004a));
        assert_eq!(dev.bcd_device, Some(0x0119));
        assert_eq!(dev.interfaces.len(), 2);
        assert_eq!(dev.interfaces[1].class, 3);
        assert_eq!(dev.interfaces[1].hid_report_len, Some(0x40));
        assert_eq!(dev.interfaces[1].endpoints[0].0, 0x81);

        let sr: Vec<_> = cap
            .transfers
            .iter()
            .filter(|t| t.req_name().as_deref() == Some("SET_REPORT"))
            .collect();
        assert_eq!(sr.len(), 2, "{:?}", cap.transfers.len());
        let s = sr[0].setup.unwrap();
        assert_eq!(
            (
                s.bm_request_type,
                s.b_request,
                s.w_value,
                s.w_index,
                s.w_length
            ),
            (0x21, 9, 0x0301, 3, 3)
        );
        assert_eq!(sr[0].data, vec![1, 0x10, 0x20]);
        assert_eq!(sr[0].dir, Dir::Out);
        assert!((sr[0].t - 1.0).abs() < 1e-6, "t = {}", sr[0].t);

        // Request 1 on the audio interface is SET_CUR, not GET_REPORT.
        let cur = cap
            .transfers
            .iter()
            .find(|t| t.req_name().as_deref() == Some("SET_CUR"))
            .expect("SET_CUR");
        assert_eq!(cur.data, vec![0x10, 0]);

        let intr = cap
            .transfers
            .iter()
            .find(|t| t.kind == Kind::Interrupt)
            .expect("interrupt");
        assert_eq!(
            (intr.ep, intr.dir, intr.data.clone()),
            (0x81, Dir::In, vec![1, 0xaa])
        );

        let gd = cap
            .transfers
            .iter()
            .find(|t| t.req_name().as_deref() == Some("GET_DESCRIPTOR"))
            .unwrap();
        assert_eq!(gd.dir, Dir::In);
        assert_eq!(gd.data.len(), 18);
    }
}

#[test]
fn list_filters() {
    let dir = tempfile::tempdir().unwrap();
    let cap = open_scenario(dir.path(), Fmt::UsbPcap, "a.pcapng", &scenario(0x20));
    let hid = analysis::list(
        &cap,
        &Filter {
            hid: true,
            ..Default::default()
        },
    );
    assert!(
        hid.iter()
            .any(|l| l.contains("SET_REPORT") && l.contains("report_type=feature"))
    );
    assert!(hid.iter().any(|l| l.contains("interrupt")));
    assert!(!hid.iter().any(|l| l.contains("SET_CUR")));
    let class = analysis::list(
        &cap,
        &Filter {
            class: true,
            ..Default::default()
        },
    );
    assert!(class.iter().any(|l| l.contains("SET_CUR")));
    assert!(class.iter().all(|l| l.contains("control")));
    let ep = analysis::list(
        &cap,
        &Filter {
            ep: Some(0x81),
            ..Default::default()
        },
    );
    assert_eq!(ep.len(), 1);
    let win = analysis::list(
        &cap,
        &Filter {
            from: Some(1.9),
            to: Some(2.1),
            ..Default::default()
        },
    );
    assert_eq!(win.len(), 1);
    assert!(win[0].contains("[01 10 20]") || win[0].contains("[01 10 21]"));
    let none = analysis::list(
        &cap,
        &Filter {
            device: Some(9),
            ..Default::default()
        },
    );
    assert!(none.is_empty());
}

#[test]
fn summary_names_device_and_endpoints() {
    let dir = tempfile::tempdir().unwrap();
    let cap = open_scenario(dir.path(), Fmt::Usbmon220, "a.pcapng", &scenario(0x20));
    let s = analysis::summary(&cap);
    assert!(s.contains("19f7:004a"), "{s}");
    assert!(s.contains("bcdDevice=1.19"), "{s}");
    assert!(s.contains("interface 3 alt 0 class 0x03"), "{s}");
    assert!(s.contains("0x81"), "{s}");
}

#[test]
fn diff_reports_payloads_only_in_one_session() {
    let dir = tempfile::tempdir().unwrap();
    for fmt in ALL {
        let a = open_scenario(dir.path(), fmt, "a.pcapng", &scenario(0x30));
        let b = open_scenario(dir.path(), fmt, "b.pcapng", &scenario(0x40));
        let d = analysis::diff(&a, &b, None);
        // a sent 01 10 20 and 01 10 30 to the same register, b sent 01 10 20 and 01 10 40.
        assert_eq!(d.only_a.len(), 1);
        assert_eq!(d.only_b.len(), 1);
        assert_eq!(d.only_a[0].1, vec![1, 0x10, 0x30]);
        assert_eq!(d.only_b[0].1, vec![1, 0x10, 0x40]);
        assert!(d.only_a[0].0.contains("SET_REPORT"));
        assert!(d.common > 0);
        let same = analysis::diff(&a, &a, None);
        assert!(same.only_a.is_empty() && same.only_b.is_empty());
        assert!(analysis::format_diff(&d).contains("[01 10 40]"));
    }
}

#[test]
fn sweep_finds_changed_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let cap = open_scenario(dir.path(), Fmt::UsbPcap, "a.pcapng", &scenario(0x30));
    let side = Sidecar::parse(
        r#"
[meta]
device = "test"
t_offset = 0

[[action]]
t = 1
what = "comp.threshold"
value = -30

[[action]]
t = 2.0
what = "comp.threshold"
value = -20

[[action]]
t = 3.5
what = "nothing"
value = "x"
"#,
    )
    .unwrap();
    assert_eq!(side.action.len(), 3);
    let rows = analysis::sweep(&cap.transfers, &side.action, side.offset(), 1.5, None);
    let reg: Vec<_> = rows
        .iter()
        .filter(|r| r.key.as_deref().is_some_and(|k| k.contains("SET_REPORT")))
        .collect();
    assert_eq!(reg.len(), 2);
    assert_eq!(reg[0].prev, None);
    assert_eq!(reg[0].new, vec![1, 0x10, 0x20]);
    assert_eq!(reg[0].value, "-30");
    assert_eq!(reg[1].prev, Some(vec![1, 0x10, 0x20]));
    assert_eq!(reg[1].changed, vec![(2, Some(0x20), 0x30)]);
    // The window of the first action ends at the second action: the SET_CUR at 3.0 is not in it.
    assert!(rows[0].key.as_deref().unwrap().contains("SET_REPORT"));
    // Action at 3.5 has window [3.5, 5.0): only the vendor blob lands there.
    let last = rows.last().unwrap();
    assert!(last.key.as_deref().unwrap().contains("VENDOR"));
    let text = analysis::format_sweep(&rows);
    assert!(text.contains("[2] 20->30"), "{text}");
    // An action with no writes in the window.
    let empty = analysis::sweep(
        &cap.transfers,
        &[Action {
            t: 10.0,
            what: "late".into(),
            value: None,
        }],
        0.0,
        1.0,
        None,
    );
    assert_eq!(empty.len(), 1);
    assert!(empty[0].key.is_none());
}

#[test]
fn sidecar_offset_shifts_actions() {
    let side =
        Sidecar::parse("[meta]\nt_offset = 0.5\n[[action]]\nt = 0.5\nwhat = \"a\"\n").unwrap();
    assert_eq!(side.offset(), 0.5);
    let dir = tempfile::tempdir().unwrap();
    let cap = open_scenario(dir.path(), Fmt::Usbmon189, "a.pcapng", &scenario(0x30));
    let rows = analysis::sweep(&cap.transfers, &side.action, side.offset(), 1.0, None);
    // Window starts at 1.0, so the first SET_REPORT is aligned to the action.
    assert!(rows[0].key.as_deref().unwrap().contains("SET_REPORT"));
}

#[test]
fn export_fixture_drops_strings_and_large_payloads() {
    let dir = tempfile::tempdir().unwrap();
    for fmt in ALL {
        let cap = open_scenario(dir.path(), fmt, "a.pcapng", &scenario(0x30));
        let fx = analysis::export_fixture(&cap, None, 256);
        assert_eq!(fx.dropped.string_descriptors, 1);
        assert_eq!(fx.dropped.too_large, 1);
        let json = serde_json::to_string(&fx).unwrap();
        // "SN123" in UTF-16LE hex, and the blob bytes, must be gone.
        assert!(!json.contains("53 00 4e 00"), "{json}");
        assert!(!json.contains("ee ee ee"));
        // Device, config, SET_REPORT, interrupt, SET_CUR are kept.
        assert!(json.contains("\"SET_REPORT\""));
        assert!(json.contains("\"interrupt\""));
        assert!(json.contains("19 4a") || json.contains("f7 19 4a 00"));
        assert_eq!(fx.transfers.len(), 6);
    }
}

#[test]
fn rejects_files_without_usb_link_type() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("eth.pcapng");
    let mut w = PcapNgWriter::new(std::fs::File::create(&p).unwrap()).unwrap();
    w.write_pcapng_block(InterfaceDescriptionBlock::new(DataLink::ETHERNET, 1500))
        .unwrap();
    drop(w);
    assert!(Capture::open(&p).is_err());
}
