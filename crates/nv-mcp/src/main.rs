//! `norse-voice-mcp`: see the crate documentation of `nv_mcp`.
//!
//! Stdout belongs to the MCP protocol. Only `--help` and `--version`, which never start the server,
//! print there; everything else goes to stderr.

use nv_mcp::NorseVoiceMcp;
use rmcp::ServiceExt;
use std::path::PathBuf;

fn help() -> String {
    format!(
        "norse-voice-mcp {version}: an MCP server over stdio for Norse Voice. An AI assistant starts
it and speaks MCP on stdin and stdout; it talks to the service norse-voiced, with extra limits
for AI clients (small steps, at most 5 changes per second, no overwriting of profiles).

Usage: norse-voice-mcp [options]

Options:
  --socket <path>   Talk to the service at this socket instead of
                    $XDG_RUNTIME_DIR/norse-voice/daemon.sock
  -h, --help        Show this help
  -V, --version     Show the version

Claude Code: claude mcp add norse-voice -- norse-voice-mcp
",
        version = env!("CARGO_PKG_VERSION")
    )
}

enum Command {
    Run(Option<PathBuf>),
    Help,
    Version,
}

fn parse(args: &[String]) -> Result<Command, String> {
    let mut socket = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "-V" | "--version" => return Ok(Command::Version),
            "--socket" => {
                let v = it
                    .next()
                    .ok_or_else(|| "The --socket option needs a path. Run norse-voice-mcp --help for the options.".to_owned())?;
                socket = Some(PathBuf::from(v));
            }
            other => match other.strip_prefix("--socket=") {
                Some(v) if !v.is_empty() => socket = Some(PathBuf::from(v)),
                _ => {
                    return Err(format!(
                        "Unknown option {other}. Run norse-voice-mcp --help for the options."
                    ));
                }
            },
        }
    }
    Ok(Command::Run(socket))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let socket = match parse(&args) {
        Ok(Command::Help) => {
            print!("{}", help());
            return;
        }
        Ok(Command::Version) => {
            println!("norse-voice-mcp {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        Ok(Command::Run(socket)) => socket,
        Err(e) => {
            eprintln!("norse-voice-mcp: {e}");
            std::process::exit(2);
        }
    };

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!(
                "norse-voice-mcp: Could not start: {e}. Check that the system allows this program to run, then try again."
            );
            std::process::exit(1);
        }
    };
    let code = runtime.block_on(async move {
        let server = NorseVoiceMcp::new(socket);
        let running = match server.serve(rmcp::transport::stdio_pipes()).await {
            Ok(r) => r,
            Err(e) => {
                eprintln!("norse-voice-mcp: The MCP handshake failed: {e}. The client may be using a different MCP version.");
                return 1;
            }
        };
        match running.waiting().await {
            Ok(_) => 0,
            Err(e) => {
                eprintln!("norse-voice-mcp: Stopped with an error: {e}. Restart the MCP client to start it again.");
                1
            }
        }
    });
    std::process::exit(code);
}
