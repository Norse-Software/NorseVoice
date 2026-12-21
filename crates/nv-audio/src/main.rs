//! `norse-voice-engine`: the Norse Voice audio engine. Started by `norse-voiced`, never on its
//! own (see the crate documentation of `nv_audio`).

use nv_audio::AudioBackend;
use nv_audio::fake::{FakeBackend, FakeSpec};
use nv_audio::proto::{Probe, ProbeNode, Report};

const HELP: &str = "norse-voice-engine: the Norse Voice audio engine.

norse-voiced starts it when a client asks for meters and stops it when no client needs them; it
is not meant to be started by hand. It reads commands on standard input and writes reports on
standard output, one JSON object per line, and stops when its input ends.

Usage: norse-voice-engine [options]

Options:
  --backend pipewire     Read from PipeWire (the default)
  --backend fake[:spec]  Synthetic signals, no audio device at all (tests and demos), for
                         example fake:signal=sine,level=-20,layout=left
  --probe                Print the backend and its audio inputs as JSON, then exit
  -h, --help             Show this help
  -V, --version          Show the version
";

enum Choice {
    PipeWire,
    Fake(FakeSpec),
}

fn backend(choice: Choice) -> Result<Box<dyn AudioBackend>, String> {
    match choice {
        Choice::Fake(spec) => Ok(Box::new(FakeBackend::new(spec))),
        #[cfg(feature = "pipewire")]
        Choice::PipeWire => nv_audio::PwBackend::new()
            .map(|b| Box::new(b) as Box<dyn AudioBackend>)
            .map_err(|e| e.0),
        #[cfg(not(feature = "pipewire"))]
        Choice::PipeWire => Err("this engine was built without PipeWire support".into()),
    }
}

fn main() {
    // A panic anywhere (also in a PipeWire callback) ends the process at once: the service sees
    // the end of our output and counts it as a crash. Unwinding through C is never attempted.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        default_hook(info);
        std::process::abort();
    }));

    let mut choice = Choice::PipeWire;
    let mut probe = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_owned(), Some(v.to_owned())),
            _ => (arg.clone(), None),
        };
        match flag.as_str() {
            "-h" | "--help" => {
                print!("{HELP}");
                return;
            }
            "-V" | "--version" => {
                println!("norse-voice-engine {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            "--probe" => probe = true,
            "--backend" => {
                let Some(value) = inline.or_else(|| args.next()) else {
                    fail(2, "--backend needs a value; see --help");
                };
                choice = match value.split_once(':') {
                    _ if value == "pipewire" => Choice::PipeWire,
                    _ if value == "fake" => Choice::Fake(FakeSpec::default()),
                    Some(("fake", spec)) => match FakeSpec::parse(spec) {
                        Ok(s) => Choice::Fake(s),
                        Err(e) => fail(2, &format!("--backend {value}: {e}")),
                    },
                    _ => fail(2, &format!("unknown backend {value}; see --help")),
                };
            }
            other => fail(2, &format!("unknown option {other}; see --help")),
        }
    }

    let mut backend = match backend(choice) {
        Ok(b) => b,
        Err(message) => {
            // Say it on the protocol too, so the service can show why.
            let _ = nv_ipc::send(
                &mut std::io::stdout().lock(),
                &Report::Failed {
                    message: message.clone(),
                },
            );
            fail(3, &message);
        }
    };
    if probe {
        std::process::exit(print_probe(backend.as_mut()));
    }
    let code = nv_audio::engine::run(backend, std::io::stdin().lock(), std::io::stdout());
    std::process::exit(code);
}

/// `--probe`: the backend and its source nodes, as JSON on standard output.
fn print_probe(backend: &mut dyn AudioBackend) -> i32 {
    let info = backend.info();
    let nodes = match backend.nodes() {
        Ok(n) => n,
        Err(e) => {
            let _ = nv_ipc::send(
                &mut std::io::stdout().lock(),
                &Report::Failed {
                    message: e.0.clone(),
                },
            );
            eprintln!("norse-voice-engine: {e}");
            return 1;
        }
    };
    let out = Probe {
        backend: info.name.to_owned(),
        version: info.version,
        nodes: nodes.iter().map(ProbeNode::from).collect(),
    };
    let mut stdout = std::io::stdout().lock();
    if let Err(e) = nv_ipc::send(&mut stdout, &out) {
        eprintln!("norse-voice-engine: could not write probe output: {e}");
        return 1;
    }
    0
}

fn fail(code: i32, message: &str) -> ! {
    eprintln!("norse-voice-engine: {message}");
    std::process::exit(code);
}
