//! Spotter in front of a real `opencode acp` ([SPT-19](../../../tickets/SPT-19.md)): the agent
//! Fieldhouse moves first (FLDH-82). Runs when `OPENCODE_BIN` names an opencode binary, and is
//! skipped, saying so, otherwise. The model is a stub on loopback, so the test needs no account;
//! opencode fetches its OpenAI-compatible provider package once into its cache, which the test
//! leaves where it is, so later runs need no network either. What differs from the mock agent is
//! in `docs/agents/opencode.md`.

mod common;
use common::*;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use futures::StreamExt;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

/// The literal the server's configuration masks (see `Server::start`), which the stub's final
/// answer carries split across two chunks.
const LITERAL: &str = "configured-literal-0001";

/// The opencode this test pins: the version Fieldhouse's template carries (FLDH-82). A different
/// binary fails the test rather than passing for one it did not check.
const OPENCODE_VERSION: &str = "1.19.6";

fn opencode() -> Option<String> {
    std::env::var("OPENCODE_BIN").ok().filter(|p| !p.is_empty())
}

/// One OpenAI-compatible streamed answer: text chunks, or a tool call.
fn stream(conn: &mut TcpStream, chunks: &[Value], finish: &str) {
    let mut out = String::from(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
    );
    let base = json!({"id": "c1", "object": "chat.completion.chunk", "created": 0, "model": "m"});
    let event = |delta: Value, finish: Option<&str>| {
        let mut e = base.clone();
        e["choices"] = json!([{"index": 0, "delta": delta, "finish_reason": finish}]);
        format!("data: {e}\n\n")
    };
    out.push_str(&event(json!({"role": "assistant", "content": ""}), None));
    let _ = conn.write_all(out.as_bytes());
    for c in chunks {
        let _ = conn.write_all(event(c.clone(), None).as_bytes());
        let _ = conn.flush();
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut end = event(json!({}), Some(finish));
    end.push_str("data: [DONE]\n\n");
    let _ = conn.write_all(end.as_bytes());
}

fn text(t: &str) -> Value {
    json!({"content": t})
}

/// The model: a title for opencode's title request; a bash call that needs permission for the
/// first prompt; an answer carrying the literal once the tool has run; and, for a prompt that
/// says "slow", one chunk and then nothing until the client goes away.
fn serve_stub(listener: TcpListener) {
    for conn in listener.incoming() {
        let Ok(mut conn) = conn else { continue };
        std::thread::spawn(move || {
            let mut reader = BufReader::new(conn.try_clone().unwrap());
            let mut len = 0usize;
            let mut first = String::new();
            reader.read_line(&mut first).unwrap_or(0);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0u8; len];
            let _ = reader.read_exact(&mut body);
            if !first.starts_with("POST") {
                let _ = conn.write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n");
                return;
            }
            let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let all = req.to_string();
            let messages = req["messages"].as_array().cloned().unwrap_or_default();
            let last = messages.last().cloned().unwrap_or(Value::Null);
            if all.contains("title generator") {
                stream(&mut conn, &[text("Stub title")], "stop");
            } else if last["role"] == "tool" {
                stream(
                    &mut conn,
                    &[
                        text("Done. The code is configured-lit"),
                        text("eral-0001 and that is all."),
                    ],
                    "stop",
                );
            } else if last.to_string().contains("slow") {
                stream(&mut conn, &[text("working")], "stop_never");
            } else {
                stream(
                    &mut conn,
                    &[
                        json!({"tool_calls": [{"index": 0, "id": "call_1", "type": "function",
                        "function": {"name": "bash", "arguments": "{\"command\":\"echo hi\",\"description\":\"Says hi\"}"}}]}),
                    ],
                    "tool_calls",
                );
            }
        });
    }
}

fn workdir(server: &Server, model_port: u16) -> PathBuf {
    let work = server.dir.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let config = json!({
        "$schema": "https://opencode.ai/config.json",
        "provider": {"stub": {"npm": "@ai-sdk/openai-compatible", "name": "Stub",
            "options": {"baseURL": format!("http://127.0.0.1:{model_port}/v1"), "apiKey": "stub"},
            "models": {"m": {"name": "m"}}}},
        "model": "stub/m", "small_model": "stub/m",
        "permission": {"bash": "ask"},
        "share": "disabled", "autoupdate": false
    });
    std::fs::write(work.join("opencode.json"), config.to_string()).unwrap();
    work
}

/// opencode's home and state go under the test's directory, so nothing of the user's (their
/// skills, their sessions) reaches it; its download cache stays the user's.
fn isolate(cmd: &mut std::process::Command, home: &Path) {
    let cache = std::env::var("XDG_CACHE_HOME")
        .unwrap_or_else(|_| format!("{}/.cache", std::env::var("HOME").unwrap_or_default()));
    std::fs::create_dir_all(home).unwrap();
    cmd.env("HOME", home).env("XDG_CACHE_HOME", cache);
    for (var, sub) in [
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_DATA_HOME", "data"),
        ("XDG_STATE_HOME", "state"),
    ] {
        let dir = home.join(sub);
        std::fs::create_dir_all(&dir).unwrap();
        cmd.env(var, dir);
    }
}

async fn next_frame(ws: &mut Ws, what: &str, want: impl Fn(&Value) -> bool) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while let Ok(Some(Ok(msg))) = tokio::time::timeout_at(deadline, ws.next()).await {
        if let Message::Text(t) = msg {
            let v: Value = serde_json::from_str(t.as_str()).unwrap();
            assert!(
                !t.as_str().contains(LITERAL),
                "the literal reached a client: {t}"
            );
            if want(&v) {
                return v;
            }
        }
    }
    panic!("never saw {what}");
}

#[tokio::test(flavor = "multi_thread")]
async fn opencode_acp_runs_through_spotter() {
    let Some(opencode) = opencode() else {
        eprintln!("skipped: set OPENCODE_BIN to an opencode binary to run this test");
        return;
    };
    let model = TcpListener::bind("127.0.0.1:0").unwrap();
    let model_port = model.local_addr().unwrap().port();
    std::thread::spawn(move || serve_stub(model));

    let mut server = Server::start("opencode");
    server.open_launch_window();
    let work = workdir(&server, model_port);
    let mut launch =
        server.launch_agent("run the tool", &[&opencode, "acp", "--print-logs"], &work);
    isolate(&mut launch, &server.dir.join("home"));
    let mut launch = launch
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // Once the launch's first prompt is in, a person joins, attaches to the live session, and
    // answers the permission request.
    let deadline = Instant::now() + Duration::from_secs(60);
    while !journal_records(&server)
        .iter()
        .any(|r| r["k"] == "acp.in" && r["m"]["method"] == "session/prompt")
    {
        if let Some(status) = launch.try_wait().unwrap() {
            let mut err = String::new();
            launch
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut err)
                .unwrap();
            panic!("the launch ended first ({status}): {err}");
        }
        assert!(Instant::now() < deadline, "the first prompt never went in");
        std::thread::sleep(Duration::from_millis(100));
    }
    let port = server.port;
    let mut ws = connect_with(
        port,
        "mux=leg-1",
        Some(join_frame(&join("sam", "steer", 600))),
    )
    .await
    .unwrap();
    send(
        &mut ws,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": 1, "clientCapabilities": {}}}),
    )
    .await;
    let init = answer_to(&mut ws, 1).await;
    assert_eq!(init["result"]["protocolVersion"], 1);
    assert_eq!(
        init["result"]["agentInfo"]["version"], OPENCODE_VERSION,
        "OPENCODE_BIN is not the pinned opencode"
    );
    let request = next_frame(&mut ws, "a permission request", |v| {
        v["method"] == "session/request_permission"
    })
    .await;
    let session = request["params"]["sessionId"].as_str().unwrap().to_string();
    let allow = request["params"]["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["kind"] == "allow_once")
        .expect("an allow_once option")["optionId"]
        .clone();
    send(
        &mut ws,
        json!({"jsonrpc": "2.0", "id": request["id"],
        "result": {"outcome": {"outcome": "selected", "optionId": allow}}}),
    )
    .await;

    // The first prompt settles: the launch prints its text, masked, and exits 0.
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(s) = launch.try_wait().unwrap() {
            break s;
        }
        assert!(Instant::now() < deadline, "the launch never settled");
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut printed = String::new();
    launch
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut printed)
        .unwrap();
    assert_eq!(status.code(), Some(0), "printed: {printed}");
    assert!(printed.contains("Done. The code is"), "printed: {printed}");
    assert!(
        printed.contains("***") && !printed.contains(LITERAL),
        "printed: {printed}"
    );

    // A second prompt, from the person, is cancelled while the model stalls.
    send(
        &mut ws,
        json!({"jsonrpc": "2.0", "id": 2, "method": "session/prompt",
        "params": {"sessionId": session, "prompt": [{"type": "text", "text": "be slow"}]}}),
    )
    .await;
    next_frame(&mut ws, "the slow chunk", |v| {
        v["params"]["update"]["content"]["text"]
            .as_str()
            .is_some_and(|t| t.contains("working"))
    })
    .await;
    send(
        &mut ws,
        json!({"jsonrpc": "2.0", "method": "session/cancel",
        "params": {"sessionId": session}}),
    )
    .await;
    assert_eq!(
        answer_to(&mut ws, 2).await["result"]["stopReason"],
        "cancelled"
    );

    // Drain, and read the journal.
    let answer = line_exchange(
        &server.operator(),
        &json!({"jsonrpc": "2.0", "id": 1, "method": "_spotter/drain", "params": {"within": 5}}),
    );
    assert!(answer["result"]["seq"].is_u64(), "{answer}");
    wait_for_exit(&mut server.child, Duration::from_secs(10), "the server");
    let records = journal_records(&server);
    for r in &records {
        assert!(
            !r.to_string().contains(LITERAL),
            "the literal reached the journal: {r}"
        );
        assert!(r["t"].is_string() && r["from"]["source"].is_string(), "{r}");
    }
    let outs: Vec<&Value> = records.iter().filter(|r| r["k"] == "acp.out").collect();
    assert!(!outs.is_empty());
    for r in &outs {
        assert_eq!(r["from"]["source"], "agent");
        assert_eq!(r["from"]["stream"], "stdout");
    }
    let stderr: Vec<&Value> = records
        .iter()
        .filter(|r| r["k"] == "agent.stderr")
        .collect();
    assert!(
        !stderr.is_empty(),
        "opencode's logs (--print-logs) are on its stderr"
    );
    for r in &stderr {
        assert_eq!(r["from"]["stream"], "stderr");
    }
    let answered = records
        .iter()
        .find(|r| r["k"] == "perm.resolved")
        .expect("the permission answer is recorded");
    assert_eq!(answered["by"]["sub"], "sam");
    assert_eq!(records.last().unwrap()["m"]["reason"], "drained");
}
