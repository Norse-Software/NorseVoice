//! `norse-voice-mcp` over real stdio against a real `norse-voiced`: the handshake, the tool list,
//! one allowed set and one refused set (more than 6 dB in one call, D6).

mod common;

use common::{Daemon, Temp, binary};
use serde_json::{Value as J, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

struct Mcp {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    next_id: u64,
}

impl Mcp {
    fn start(bin: &std::path::Path, temp: &Temp) -> Mcp {
        let mut c = Command::new(bin);
        c.arg("--socket")
            .arg(temp.socket())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        temp.apply_env(&mut c);
        let mut child = c.spawn().expect("start norse-voice-mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Mcp {
            child,
            stdin,
            lines,
            next_id: 1,
        }
    }

    fn send(&mut self, msg: &J) {
        writeln!(self.stdin, "{msg}").unwrap();
        self.stdin.flush().unwrap();
    }

    /// A request and its response (other messages are skipped).
    fn request(&mut self, method: &str, params: J) -> J {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        loop {
            let line = self
                .lines
                .recv_timeout(Duration::from_secs(15))
                .unwrap_or_else(|_| panic!("no answer to {method}"));
            let msg: J = serde_json::from_str(&line).expect("stdout carries JSON only");
            if msg["id"] == json!(id) {
                return msg;
            }
        }
    }

    fn tool(&mut self, name: &str, arguments: J) -> (bool, String) {
        let r = self.request(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        );
        let result = &r["result"];
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        (result["isError"] != json!(true), text)
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn the_mcp_server_speaks_over_stdio_and_keeps_its_limits() {
    let (Some(daemon_bin), Some(bin)) = (binary("norse-voiced"), binary("norse-voice-mcp")) else {
        return;
    };
    let temp = Temp::new();
    let _daemon = Daemon::start(&daemon_bin, &temp);
    let mut mcp = Mcp::start(&bin, &temp);

    let init = mcp.request(
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "nv-it", "version": "0" }
        }),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "norse-voice-mcp");
    mcp.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));

    let tools = mcp.request("tools/list", json!({}));
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    for wanted in [
        "list_devices",
        "get_device_state",
        "set_setting",
        "apply_profile",
    ] {
        assert!(names.contains(&wanted), "{wanted} missing from {names:?}");
    }

    let (ok, text) = mcp.tool("list_devices", json!({}));
    assert!(ok && text.contains("sim-podmic-usb"), "{text}");

    // Allowed: a 6 dB step.
    let (ok, text) = mcp.tool(
        "set_setting",
        json!({ "device": "sim-podmic-usb", "param": "input.gain", "value": 46 }),
    );
    assert!(ok, "{text}");
    assert!(text.contains("46"), "{text}");

    // Refused: a jump of 15 dB. The text says what happened and what to do.
    let (ok, text) = mcp.tool(
        "set_setting",
        json!({ "device": "sim-podmic-usb", "param": "input.gain", "value": 61 }),
    );
    assert!(!ok, "a 15 dB jump must be refused: {text}");
    assert!(text.contains("at most 6 dB"), "{text}");
}
