//! `norse-voice-re`: file-only analysis of USB captures. Never touches a USB device.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use nv_re::analysis::{self, Action, Filter, Sidecar};
use nv_re::capture::Capture;
use nv_re::coverage::{self, CoverageOpts};
use nv_re::pairs::{self, PairOpts};
use nv_re::values::{self, ValueOpts};

const USAGE: &str = "\
norse-voice-re: analyse USB captures (pcapng or pcap, USBPcap or Linux usbmon). Read-only.

usage:
  norse-voice-re summary <file>
  norse-voice-re list <file> [--device N] [--ep 0x81] [--hid] [--class] [--from T] [--to T]
  norse-voice-re diff <a> <b> [--device N]
  norse-voice-re sweep <file> --log <sidecar.toml> [--window S] [--device N]
  norse-voice-re pairs <file> [--device N] [--timeout S] [--from T] [--to T] [--echo-byte N|none]
                       [--group] [--csv]
  norse-voice-re values <file> [--device N] [--prefix N] [--answers] [--log <sidecar.toml>]
                        [--from T] [--to T] [--csv]
  norse-voice-re coverage <dir|file>... [--device podmicusb|ntusbplus] [--fw VERSION] [--window S]
                          [--vid 0x19f7]
  norse-voice-re export-fixture <file> --out <dir> [--device N] [--max-bytes N]
";

struct Args {
    pos: Vec<String>,
    opts: Vec<(String, Option<String>)>,
}

impl Args {
    fn parse(raw: &[String], flags: &[&str]) -> Result<Args, String> {
        let mut pos = Vec::new();
        let mut opts = Vec::new();
        let mut it = raw.iter();
        while let Some(a) = it.next() {
            if let Some(name) = a.strip_prefix("--") {
                if flags.contains(&name) {
                    opts.push((name.to_string(), None));
                } else {
                    let v = it.next().ok_or(format!("--{name} needs a value"))?;
                    opts.push((name.to_string(), Some(v.clone())));
                }
            } else {
                pos.push(a.clone());
            }
        }
        Ok(Args { pos, opts })
    }

    fn flag(&self, n: &str) -> bool {
        self.opts.iter().any(|(k, _)| k == n)
    }

    fn val(&self, n: &str) -> Option<&str> {
        self.opts
            .iter()
            .find(|(k, _)| k == n)
            .and_then(|(_, v)| v.as_deref())
    }

    fn num<T: std::str::FromStr>(&self, n: &str) -> Result<Option<T>, String> {
        self.val(n)
            .map(|v| v.parse().map_err(|_| format!("bad value for --{n}: {v}")))
            .transpose()
    }
}

fn parse_u8(s: &str) -> Result<u8, String> {
    let r = match s.strip_prefix("0x") {
        Some(h) => u8::from_str_radix(h, 16),
        None => s.parse(),
    };
    r.map_err(|_| format!("bad endpoint: {s}"))
}

fn open(p: &str) -> Result<Capture, String> {
    Capture::open(Path::new(p)).map_err(|e| format!("{p}: {e}"))
}

fn run(argv: Vec<String>) -> Result<(), String> {
    let Some(cmd) = argv.first() else {
        print!("{USAGE}");
        return Ok(());
    };
    let rest = &argv[1..];
    match cmd.as_str() {
        "summary" => {
            let a = Args::parse(rest, &[])?;
            let f = a.pos.first().ok_or("summary needs a file")?;
            print!("{}", analysis::summary(&open(f)?));
        }
        "list" => {
            let a = Args::parse(rest, &["hid", "class"])?;
            let f = a.pos.first().ok_or("list needs a file")?;
            let filter = Filter {
                device: a.num("device")?,
                ep: a.val("ep").map(parse_u8).transpose()?,
                hid: a.flag("hid"),
                class: a.flag("class"),
                from: a.num("from")?,
                to: a.num("to")?,
            };
            for l in analysis::list(&open(f)?, &filter) {
                println!("{l}");
            }
        }
        "diff" => {
            let a = Args::parse(rest, &[])?;
            if a.pos.len() < 2 {
                return Err("diff needs two files".into());
            }
            let r = analysis::diff(&open(&a.pos[0])?, &open(&a.pos[1])?, a.num("device")?);
            print!("{}", analysis::format_diff(&r));
        }
        "sweep" => {
            let a = Args::parse(rest, &[])?;
            let f = a.pos.first().ok_or("sweep needs a file")?;
            let log = a.val("log").ok_or("sweep needs --log <sidecar.toml>")?;
            let text = std::fs::read_to_string(log).map_err(|e| format!("{log}: {e}"))?;
            let side = Sidecar::parse(&text).map_err(|e| format!("{log}: {e}"))?;
            let cap = open(f)?;
            let window = a.num("window")?.or(side.window()).unwrap_or(1.5);
            let rows = analysis::sweep(
                &cap.transfers,
                &side.action,
                side.offset_for(&cap),
                window,
                a.num("device")?,
            );
            print!("{}", analysis::format_sweep(&rows));
        }
        "pairs" => {
            let a = Args::parse(rest, &["group", "csv"])?;
            let f = a.pos.first().ok_or("pairs needs a file")?;
            let echo_byte = match a.val("echo-byte") {
                None => Some(1),
                Some("none") => None,
                Some(v) => Some(v.parse().map_err(|_| format!("bad --echo-byte: {v}"))?),
            };
            let o = PairOpts {
                device: a.num("device")?,
                timeout: a.num("timeout")?.unwrap_or(0.25),
                from: a.num("from")?,
                to: a.num("to")?,
                echo_byte,
            };
            let rows = pairs::pairs(&open(f)?.transfers, &o);
            if a.flag("csv") {
                print!("{}", pairs::pairs_csv(&rows));
            } else if a.flag("group") {
                print!("{}", pairs::format_groups(&pairs::group(&rows), 8));
            } else {
                print!("{}", pairs::format_pairs(&rows));
            }
        }
        "values" => {
            let a = Args::parse(rest, &["answers", "csv"])?;
            let f = a.pos.first().ok_or("values needs a file")?;
            let cap = open(f)?;
            let actions: Vec<Action> = match a.val("log") {
                None => Vec::new(),
                Some(log) => {
                    let side = Sidecar::read(Path::new(log))?;
                    let off = side.offset_for(&cap);
                    side.action
                        .into_iter()
                        .map(|mut x| {
                            x.t += off;
                            x
                        })
                        .collect()
                }
            };
            let o = ValueOpts {
                device: a.num("device")?,
                prefix: a.num("prefix")?.unwrap_or(0),
                answers: a.flag("answers"),
                from: a.num("from")?,
                to: a.num("to")?,
            };
            let regs = values::values(&cap.transfers, &o, &actions);
            if a.flag("csv") {
                print!("{}", values::values_csv(&regs));
            } else {
                print!("{}", values::format_values(&regs));
            }
        }
        "coverage" => {
            let a = Args::parse(rest, &[])?;
            if a.pos.is_empty() {
                return Err("coverage needs at least one folder or file".into());
            }
            let paths: Vec<PathBuf> = a.pos.iter().map(PathBuf::from).collect();
            let recs = coverage::find(&paths)?;
            let vid = match a.val("vid") {
                None => nv_re::podmic::VID,
                Some(v) => {
                    let h = v.strip_prefix("0x").unwrap_or(v);
                    u16::from_str_radix(h, 16).map_err(|_| format!("bad --vid: {v}"))?
                }
            };
            let o = CoverageOpts {
                fw: a.val("fw").map(str::to_string),
                window: a.num("window")?,
                vid,
                device: a.val("device").map(str::to_string),
            };
            let rep = coverage::coverage(&recs, &o);
            print!("{}", coverage::format_report(&rep));
            if !rep.errors.is_empty() {
                return Err("see the errors above".into());
            }
        }
        "export-fixture" => {
            let a = Args::parse(rest, &[])?;
            let f = a.pos.first().ok_or("export-fixture needs a file")?;
            let out = PathBuf::from(a.val("out").ok_or("export-fixture needs --out <dir>")?);
            let max = a.num("max-bytes")?.unwrap_or(256usize);
            let fx = analysis::export_fixture(&open(f)?, a.num("device")?, max);
            std::fs::create_dir_all(&out).map_err(|e| e.to_string())?;
            let stem = Path::new(f)
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "capture".into());
            let path = out.join(format!("{stem}.json"));
            let json = serde_json::to_string_pretty(&fx).map_err(|e| e.to_string())?;
            std::fs::write(&path, json + "\n").map_err(|e| e.to_string())?;
            println!(
                "wrote {} ({} transfers)",
                path.display(),
                fx.transfers.len()
            );
            println!(
                "dropped: {} string descriptors, {} over {} bytes, {} not relevant",
                fx.dropped.string_descriptors, fx.dropped.too_large, max, fx.dropped.not_relevant
            );
            println!("review the file by hand before it goes under crates/*/tests/fixtures/");
        }
        "-h" | "--help" | "help" => print!("{USAGE}"),
        other => return Err(format!("unknown command: {other}\n\n{USAGE}")),
    }
    Ok(())
}

fn main() -> ExitCode {
    match run(std::env::args().skip(1).collect()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
