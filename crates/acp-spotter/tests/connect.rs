//! `acp-spotter connect`, the desktop bridge (SPEC R-SPT-11; [SPT-10](../../../tickets/SPT-10.md)):
//! a stdio ACP agent that joins a shared session with a join from its token command.

mod common;
use common::*;

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};

fn bridge(server: &Server, token: &str) -> std::process::Child {
    let token_file = server.dir.join("join.txt");
    std::fs::write(&token_file, token).unwrap();
    Command::new(spotter())
        .arg("connect")
        .arg(format!("ws://127.0.0.1:{}/acp?mux=leg-1", server.port))
        .arg("--token-command")
        .arg(format!("cat {}", token_file.display()))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

#[test]
fn a_desktop_client_prompts_through_the_bridge() {
    let server = Server::start("bridge");
    server.open_launch_window();
    assert_eq!(run(server.launch(None, &[])).status.code(), Some(0));
    let token = join("dana", "steer", 600);
    let mut child = bridge(&server, &token);
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut answer = |id: u64| -> Value {
        loop {
            let v: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
            if v["id"] == id && v.get("method").is_none() {
                return v;
            }
        }
    };
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": 1,
            "clientCapabilities": {"fs": {"readTextFile": true}, "terminal": true}}})
    )
    .unwrap();
    assert_eq!(answer(1)["result"]["protocolVersion"], 1);
    writeln!(stdin, "{}", json!({"jsonrpc": "2.0", "id": 2, "method": "session/prompt",
        "params": {"sessionId": "sess-mock", "prompt": [{"type": "text", "text": "via the bridge"}]}})).unwrap();
    assert_eq!(answer(2)["result"]["stopReason"], "end_turn");

    // The join is in neither the bridge's argv nor its log.
    let argv = std::fs::read(format!("/proc/{}/cmdline", child.id())).unwrap();
    assert!(!String::from_utf8_lossy(&argv).contains(&token));
    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success());
    let mut log = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut log)
        .unwrap();
    assert!(!log.contains(&token), "{log}");

    let prompt = journal_records(&server)
        .into_iter()
        .find(|r| r["k"] == "acp.in" && r["m"]["method"] == "session/prompt")
        .unwrap();
    assert_eq!(prompt["by"]["sub"], "dana");
}

#[test]
fn an_expired_join_ends_the_bridge() {
    let server = Server::start("bridge-expired");
    server.open_launch_window();
    assert_eq!(run(server.launch(None, &[])).status.code(), Some(0));
    let mut child = bridge(&server, &join("dana", "steer", 0));
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the bridge did not end"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(status.code(), Some(1));
    let mut log = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut log)
        .unwrap();
    assert!(log.contains("4401"), "{log}");
}

/// The bridge under a real ACP client: the official TypeScript SDK's (`tests/clients/acp-sdk.mjs`),
/// run when `ACP_SDK_DIR` names a directory where `@agentclientprotocol/sdk` is installed.
#[test]
fn the_acp_typescript_sdk_client_works_through_the_bridge() {
    let Ok(sdk) = std::env::var("ACP_SDK_DIR") else {
        eprintln!(
            "skipped: set ACP_SDK_DIR to a directory with @agentclientprotocol/sdk installed"
        );
        return;
    };
    let server = Server::start("bridge-sdk");
    server.open_launch_window();
    assert_eq!(run(server.launch(None, &[])).status.code(), Some(0));
    let token_file = server.dir.join("join.txt");
    std::fs::write(&token_file, join("sam", "steer", 600)).unwrap();
    let out = Command::new("node")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/clients/acp-sdk.mjs"
        ))
        .arg(spotter())
        .arg(format!("ws://127.0.0.1:{}/acp?mux=leg-1", server.port))
        .arg(format!("cat {}", token_file.display()))
        .env("ACP_SDK_DIR", sdk)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{said}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_str(said.lines().last().unwrap()).unwrap();
    assert_eq!(v["protocolVersion"], 1);
    assert_eq!(v["sessionId"], "sess-mock");
    assert_eq!(v["stopReason"], "end_turn");
    eprintln!("ACP TypeScript SDK client through the bridge: {v}");
}
