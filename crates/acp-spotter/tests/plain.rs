//! Plain command-line tools as sessions (SPEC R-SPT-21, R-SPT-22; [SPT-8](../../../tickets/SPT-8.md)):
//! the server presents a program that does not speak ACP as a session, its stdout and stderr
//! streamed as the session's message, its exit settling the one prompt.

mod common;
use common::*;

use std::process::Stdio;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// The text of each chunk of the session's message, with the stream the journal says it came on.
fn chunks(records: &[Value]) -> Vec<(String, String, String)> {
    records
        .iter()
        .filter(|r| {
            r["k"] == "acp.out"
                && r["m"]["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
        })
        .map(|r| {
            (
                r["m"]["params"]["update"]["content"]["text"]
                    .as_str()
                    .unwrap()
                    .to_string(),
                r["from"]["stream"].as_str().unwrap().to_string(),
                r["t"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[test]
fn a_tool_prints_to_both_streams_and_its_exit_code_is_the_launchs() {
    let server = Server::start("plain-streams");
    server.open_launch_window();
    let out = run(server.launch_plain(
        "hello",
        &[
            "sh",
            "-c",
            "read x; echo \"out:$x\"; echo; echo err-line >&2; exit 3",
        ],
        false,
    ));
    let printed = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(3), "printed: {printed}");
    assert!(printed.contains("out:hello"), "{printed}");
    assert!(printed.contains("err-line"), "{printed}");
    let records = journal_records(&server);
    let got = chunks(&records);
    assert!(
        got.iter()
            .any(|(t, s, _)| t == "out:hello\n" && s == "stdout"),
        "{got:?}"
    );
    assert!(
        got.iter()
            .any(|(t, s, _)| t == "err-line\n" && s == "stderr"),
        "{got:?}"
    );
    assert!(
        got.iter().any(|(t, _, _)| t == "\n"),
        "a blank line is kept: {got:?}"
    );
    let exit = records
        .iter()
        .find(|r| r["k"] == "agent.exit")
        .expect("the exit is recorded");
    assert_eq!(exit["m"]["code"], 3);
    assert_eq!(records.last().unwrap()["k"], "spotter.end");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_tool_is_interrupted() {
    let server = Server::start("plain-cancel");
    server.open_launch_window();
    let mut launch = server
        .launch_plain(
            "",
            &[
                "sh",
                "-c",
                "trap 'echo interrupted; exit 130' INT; echo started; while :; do sleep 0.1; done",
            ],
            false,
        )
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // Wait for the program to start, then cancel as a steering person.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !chunks(&journal_records(&server))
        .iter()
        .any(|(t, _, _)| t == "started\n")
    {
        assert!(Instant::now() < deadline, "the program never started");
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut ws = connect_with(
        server.port,
        "mux=leg-1",
        Some(join_frame(&join("sam", "steer", 600))),
    )
    .await
    .unwrap();
    send(
        &mut ws,
        json!({"jsonrpc": "2.0", "id": 1, "method": "session/new",
        "params": {"cwd": "/", "mcpServers": []}}),
    )
    .await;
    let session = answer_to(&mut ws, 1).await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(session.starts_with("plain-"), "{session}");
    send(
        &mut ws,
        json!({"jsonrpc": "2.0", "method": "session/cancel",
        "params": {"sessionId": session}}),
    )
    .await;
    let status = wait_for_exit(&mut launch, Duration::from_secs(10), "the launch");
    assert_eq!(status.code(), Some(130));
    let records = journal_records(&server);
    assert!(
        chunks(&records)
            .iter()
            .any(|(t, _, _)| t == "interrupted\n")
    );
    let settled = records
        .iter()
        .find(|r| r["k"] == "note" && r["m"]["stopReason"].is_string())
        .unwrap();
    assert_eq!(settled["m"]["stopReason"], "cancelled");
}

/// A program that buffers its output unless on a terminal: without `--pty` its first line
/// arrives only with its last; with it, as it is printed (SPEC R-SPT-22).
#[test]
fn a_buffering_tool_streams_only_on_a_pty() {
    let script = "import time; print('first'); time.sleep(1.5); print('second')";
    let gap = |pty: bool| -> f64 {
        let server = Server::start(if pty { "plain-pty" } else { "plain-nopty" });
        server.open_launch_window();
        let mut launch = server.launch_plain("", &["python3", "-c", script], pty);
        // Python's own buffering, as a tool gets it by default.
        launch.env_remove("PYTHONUNBUFFERED");
        let out = run(launch);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let got = chunks(&journal_records(&server));
        let at = |want: &str| {
            let (_, stream, t) = got
                .iter()
                .find(|(text, _, _)| text.trim_end() == want)
                .unwrap_or_else(|| panic!("no {want} in {got:?}"));
            assert_eq!(stream, "stdout");
            // 2026-12-01T09:30:00.123Z, as seconds into the day.
            let hours: f64 = t[11..13].parse().unwrap();
            let mins: f64 = t[14..16].parse().unwrap();
            let secs: f64 = t[17..23].parse().unwrap();
            hours * 3600.0 + mins * 60.0 + secs
        };
        at("second") - at("first")
    };
    let without = gap(false);
    let with = gap(true);
    assert!(
        without < 0.5,
        "without a pty the first line came {without}s early"
    );
    assert!(
        with > 1.0,
        "with a pty the first line came only {with}s early"
    );
}

/// The prompt settles only once stderr has ended too: a burst of stderr right before the exit is
/// all shown, none lost to a race between the two streams.
#[test]
fn every_stderr_line_is_shown_before_the_prompt_settles() {
    let server = Server::start("plain-stderr-burst");
    server.open_launch_window();
    let out = run(server.launch_plain(
        "",
        &[
            "sh",
            "-c",
            "echo done; i=0; while [ $i -lt 2000 ]; do echo err$i >&2; i=$((i+1)); done",
        ],
        false,
    ));
    let printed = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0));
    let shown = printed.lines().filter(|l| l.starts_with("err")).count();
    assert_eq!(shown, 2000, "only {shown} of 2000 stderr lines were shown");
    assert!(printed.contains("err1999"));
}
