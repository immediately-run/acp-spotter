//! Launcher mode end to end, with the real binaries: `acp-spotter serve --config`, `acp-spotter
//! launch` (which forks into a foreground and a keeper) and the mock agent
//! ([SPT-3](../../../tickets/SPT-3.md); SPEC R-SPT-4, R-SPT-7, R-SPT-26, R-SPT-27, R-SPT-31).
//!
//! Every test runs with the boundary off (`boundary = false`): the server, the launcher and the
//! agent are one user, as when a person shares their own session. The uid checks of the boundary
//! are unit-tested in `src/config.rs`.

mod common;
use common::*;

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

#[test]
fn a_launch_runs_its_first_prompt_with_the_callers_environment() {
    let server = Server::start("env");
    server.open_launch_window();
    // The agent is the launcher's descendant, so it inherits what the leg script set (the
    // regression Fieldhouse found on 2026-11-17, when a server started the agent instead).
    let out = run(server.launch(
        Some("say hello"),
        &[
            ("LEG_VALUE", "from-the-leg-script"),
            ("MOCK_ACP_ECHO_ENV", "LEG_VALUE"),
        ],
    ));
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "from-the-leg-script");
}

#[test]
fn a_launch_without_the_operators_window_is_refused() {
    let server = Server::start("nowindow");
    let out = run(server.launch(Some("hi"), &[]));
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("-33001"));
}

#[test]
fn one_launch_holds_the_session() {
    let server = Server::start("one");
    server.open_launch_window();
    assert_eq!(run(server.launch(Some("hi"), &[])).status.code(), Some(0));
    server.open_launch_window_expect_refused();
    let out = run(server.launch(None, &[]));
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("-33"));
}

impl Server {
    fn open_launch_window_expect_refused(&self) {
        let answer = line_exchange(
            &self.operator(),
            &json!({"jsonrpc": "2.0", "id": 1, "method": "_spotter/expect_launch"}),
        );
        assert_eq!(answer["error"]["code"], -33001, "{answer}");
    }
}

/// Send a launch from this process and return its id and the open control connection.
fn raw_launch(server: &Server) -> (String, UnixStream) {
    let mut conn = UnixStream::connect(server.local()).unwrap();
    let msg = json!({"jsonrpc": "2.0", "id": 1, "method": "_spotter/launch",
        "params": {"argv": [mock()], "cwd": "/", "env": {}}});
    writeln!(conn, "{msg}").unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    while conn.read(&mut byte).unwrap() == 1 && byte[0] != b'\n' {
        line.push(byte[0]);
    }
    let answer: Value = serde_json::from_slice(&line).unwrap();
    let id = answer["result"]["launchId"]
        .as_str()
        .expect("a launch id")
        .to_string();
    (id, conn)
}

fn hello_answer(server: &Server, launch_id: &str) -> Value {
    line_exchange(
        &server.local(),
        &json!({"jsonrpc": "2.0", "method": "_spotter/hello", "params": {"launchId": launch_id, "stream": "stdio"}}),
    )
}

#[test]
fn a_late_hello_is_refused() {
    let server = Server::start("late");
    server.open_launch_window();
    let (id, _control) = raw_launch(&server);
    std::thread::sleep(Duration::from_millis(5300));
    let answer = hello_answer(&server, &id);
    assert_eq!(answer["method"], "_spotter/refused", "{answer}");
}

#[test]
fn a_hello_for_an_unknown_launch_is_refused() {
    let server = Server::start("unknown");
    server.open_launch_window();
    let (_id, _control) = raw_launch(&server);
    let answer = hello_answer(&server, "not-the-launch-id");
    assert_eq!(answer["method"], "_spotter/refused", "{answer}");
}

#[test]
fn a_hello_from_another_process_is_refused() {
    let server = Server::start("otherpid");
    server.open_launch_window();
    let (id, _control) = raw_launch(&server);
    // Another process: a hello must come from the launching process (SPEC R-SPT-4).
    let hello = json!({"jsonrpc": "2.0", "method": "_spotter/hello", "params": {"launchId": id, "stream": "stdio"}});
    let script = "import socket,sys\ns=socket.socket(socket.AF_UNIX)\ns.connect(sys.argv[1])\ns.sendall(sys.argv[2].encode()+b'\\n')\nsys.stdout.write(s.makefile().readline())";
    let Ok(out) = Command::new("python3")
        .args(["-I", "-c", script])
        .arg(server.local())
        .arg(hello.to_string())
        .output()
    else {
        eprintln!("skipped: python3 is not available to play another process");
        return;
    };
    let answer: Value = serde_json::from_slice(&out.stdout).expect("an answer");
    assert_eq!(answer["method"], "_spotter/refused", "{answer}");
    assert!(
        answer["params"]["reason"]
            .as_str()
            .unwrap()
            .contains("launching process")
    );
}

#[test]
fn launcher_mode_serves_only_acp_and_healthz() {
    let server = Server::start("http");
    let get = |path: &str| {
        let mut conn = std::net::TcpStream::connect(("127.0.0.1", server.port)).unwrap();
        write!(
            conn,
            "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut response = String::new();
        conn.read_to_string(&mut response).unwrap();
        response.lines().next().unwrap_or_default().to_string()
    };
    assert!(get("/healthz").contains("200"));
    assert!(get("/debug/sessions").contains("404"));
    assert!(get("/acp/sessions").contains("404"));
}

#[tokio::test]
async fn clients_wait_for_the_launch_one_mux_id_and_see_its_end() {
    let server = Server::start("clients");
    // Before the launch: the session is not running.
    assert_eq!(
        close_code(server.port, "mux=leg-1&peer_id=early").await,
        Some(CloseCode::Again)
    );
    // Another mux id is never served (SPEC R-SPT-31).
    assert_eq!(
        close_code(server.port, "mux=other&peer_id=x").await,
        Some(CloseCode::Library(4400))
    );

    server.open_launch_window();
    // The agent answers its first prompt after a second, then exits.
    let mut launch = server
        .launch(
            Some("hi"),
            &[
                ("MOCK_ACP_PROMPT_DELAY_MS", "1000"),
                ("MOCK_ACP_EXIT_AFTER_PROMPT", "1"),
            ],
        )
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    // During the session a client joins; when the agent exits, the server sees its stdio close
    // and ends every client with 1011.
    assert_eq!(
        close_code(server.port, "mux=leg-1&peer_id=viewer").await,
        Some(CloseCode::Error)
    );
    let _ = launch.wait();
    // After the session ended, nothing is served again.
    assert_eq!(
        close_code(server.port, "mux=leg-1&peer_id=late").await,
        Some(CloseCode::Again)
    );
}

#[test]
fn a_peer_with_another_uid_is_refused() {
    // Needs two uids: root plays the server and `nobody` the intruder. Skipped otherwise.
    if !nix::unistd::geteuid().is_root()
        || Command::new("setpriv").arg("--version").output().is_err()
    {
        eprintln!("skipped: needs root and setpriv to play a second uid");
        return;
    }
    let server = Server::start("uid");
    server.open_launch_window();
    // Open the file permissions, so that only the server's uid check can refuse.
    std::fs::set_permissions(&server.dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(
        server.dir.join("run"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    std::fs::set_permissions(server.local(), std::fs::Permissions::from_mode(0o666)).unwrap();
    let launch = json!({"jsonrpc": "2.0", "id": 1, "method": "_spotter/launch",
        "params": {"argv": ["x"], "cwd": "/", "env": {}}});
    let script = "import socket,sys\ns=socket.socket(socket.AF_UNIX)\ns.connect(sys.argv[1])\ntry:\n    s.sendall(sys.argv[2].encode()+b'\\n')\n    data=s.recv(4096)\nexcept (ConnectionResetError, BrokenPipeError):\n    data=b''\nsys.stdout.write(repr(data))";
    let out = Command::new("setpriv")
        .args([
            "--reuid=65534",
            "--regid=65534",
            "--clear-groups",
            "python3",
            "-I",
            "-c",
            script,
        ])
        .arg(server.local())
        .arg(launch.to_string())
        .output()
        .unwrap();
    // Connected, then closed with no answer (an EOF, or a reset or broken pipe on either side of
    // the line, since the server drops the connection unread): it never reads a byte from
    // another uid.
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "b''",
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test]
async fn a_join_is_required_and_checked() {
    let server = Server::start("joins");
    server.open_launch_window();
    assert_eq!(run(server.launch(None, &[])).status.code(), Some(0));
    let port = server.port;
    // No join: the first frame is not one.
    let ws = connect_with(port, "mux=leg-1", Some("{}".into()))
        .await
        .unwrap();
    assert_eq!(close_code_of(ws).await, Some(CloseCode::Library(4401)));
    // A join in the URL is refused, even a valid one.
    let token = join("alice", "steer", 600);
    let ws = connect_with(
        port,
        &format!("mux=leg-1&join={token}"),
        Some(join_frame(&token)),
    )
    .await
    .unwrap();
    assert_eq!(close_code_of(ws).await, Some(CloseCode::Library(4401)));
    // A replayed join: its jti is spent by the first connection.
    let token = join("alice", "steer", 600);
    let mut first = connect_with(port, "mux=leg-1", Some(join_frame(&token)))
        .await
        .unwrap();
    // The first connection is admitted (it gets an answer) before the replay is sent.
    send(&mut first, json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 1}})).await;
    assert!(answer_to(&mut first, 1).await.get("result").is_some());
    let second = connect_with(port, "mux=leg-1", Some(join_frame(&token)))
        .await
        .unwrap();
    assert_eq!(close_code_of(second).await, Some(CloseCode::Library(4401)));
    drop(first);
    // A join signed by another key.
    let other = ed25519_dalek::SigningKey::from_bytes(&[1u8; 32]);
    let now = unix_now();
    let forged = acp_spotter::join::sign(
        &other,
        "k1",
        &json!({"sub": "mallory", "mux": "leg-1", "aud": "ab".repeat(32), "mode": "steer", "iat": now, "exp": now + 600, "jti": "forged"}),
    );
    let ws = connect_with(port, "mux=leg-1", Some(join_frame(&forged)))
        .await
        .unwrap();
    assert_eq!(close_code_of(ws).await, Some(CloseCode::Library(4401)));
    // A connection ends with its join.
    let ws = connect_with(
        port,
        "mux=leg-1",
        Some(join_frame(&join("alice", "view", 2))),
    )
    .await
    .unwrap();
    assert_eq!(close_code_of(ws).await, Some(CloseCode::Library(4408)));
}

#[tokio::test]
async fn a_view_person_is_refused_where_a_steer_person_prompts() {
    let server = Server::start("modes");
    server.open_launch_window();
    // A session with no first prompt: open, waiting for people.
    assert_eq!(run(server.launch(None, &[])).status.code(), Some(0));
    let port = server.port;
    let prompt = |id: u64| {
        json!({"jsonrpc": "2.0", "id": id, "method": "session/prompt",
        "params": {"sessionId": "sess-mock", "prompt": [{"type": "text", "text": "hi"}]}})
    };

    let mut viewer = connect_with(
        port,
        "mux=leg-1",
        Some(join_frame(&join("vera", "view", 600))),
    )
    .await
    .unwrap();
    send(&mut viewer, prompt(1)).await;
    assert_eq!(answer_to(&mut viewer, 1).await["error"]["code"], -33001);

    let mut steer = connect_with(
        port,
        "mux=leg-1",
        Some(join_frame(&join("sam", "steer", 600))),
    )
    .await
    .unwrap();
    send(&mut steer, prompt(2)).await;
    assert_eq!(
        answer_to(&mut steer, 2).await["result"]["stopReason"],
        "end_turn"
    );

    // A shared session's history is never replayed by forwarding session/load: the server
    // answers it (SPEC R-SPT-12), and the agent never sees it.
    send(&mut steer, json!({"jsonrpc": "2.0", "id": 3, "method": "session/load", "params": {"sessionId": "sess-mock", "cwd": "/", "mcpServers": []}})).await;
    assert!(answer_to(&mut steer, 3).await.get("result").is_some());
    assert!(
        !journal_records(&server)
            .iter()
            .any(|r| r["k"] == "acp.in" && r["m"]["method"] == "session/load"),
        "session/load reached the agent"
    );
}

#[test]
fn what_the_agent_says_is_masked_before_it_leaves() {
    let server = Server::start("mask");
    server.open_launch_window();
    // A secret-named variable in the launch's own environment: its value joins the masking list.
    let out = run(server.launch(
        Some("echo it"),
        &[
            ("DEPLOY_TOKEN", "value-of-the-deploy-token"),
            ("MOCK_ACP_ECHO_ENV", "DEPLOY_TOKEN"),
        ],
    ));
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "***");
}

#[test]
fn a_configured_literal_is_masked_whatever_variable_holds_it() {
    let server = Server::start("maskcfg");
    server.open_launch_window();
    let out = run(server.launch(
        Some("echo it"),
        &[
            ("ORDINARY_NAME", "before configured-literal-0001 after"),
            ("MOCK_ACP_ECHO_ENV", "ORDINARY_NAME"),
        ],
    ));
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "before *** after");
}

#[test]
fn the_journal_records_the_session_and_a_follower_reads_it_live() {
    let server = Server::start("journal");
    let journal = server.dir.join("journal");
    // A host's follower, started before the launch: it waits for records, then streams them.
    let follower = Command::new(spotter())
        .args(["follow", "--dir"])
        .arg(&journal)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    server.open_launch_window();
    let out = run(server.launch(
        Some("echo it"),
        &[
            ("DEPLOY_TOKEN", "value-of-the-deploy-token"),
            ("MOCK_ACP_ECHO_ENV", "DEPLOY_TOKEN"),
            ("MOCK_ACP_EXIT_AFTER_PROMPT", "1"),
        ],
    ));
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // The agent exits after its prompt: the session ends, `spotter.end` is written, and the
    // follower exits with everything it read.
    let mut follower = follower;
    let deadline = Instant::now() + Duration::from_secs(15);
    while follower.try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "the follower did not see the session end"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let followed = follower.wait_with_output().unwrap();
    assert!(
        followed.status.success(),
        "{}",
        String::from_utf8_lossy(&followed.stderr)
    );
    let text = String::from_utf8(followed.stdout).unwrap();
    assert!(
        !text.contains("value-of-the-deploy-token"),
        "a secret reached the journal"
    );
    let records: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let kinds: Vec<&str> = records.iter().map(|r| r["k"].as_str().unwrap()).collect();
    assert_eq!(kinds.first(), Some(&"spotter.start"));
    assert_eq!(kinds.last(), Some(&"spotter.end"));
    for want in ["launch", "conn.open", "acp.in", "acp.out", "agent.eof"] {
        assert!(kinds.contains(&want), "no {want} in {kinds:?}");
    }
    // The first prompt is the launch's, attributed `local`, a claim.
    let prompt = records
        .iter()
        .find(|r| r["k"] == "acp.in" && r["m"]["method"] == "session/prompt")
        .expect("the first prompt is recorded");
    assert_eq!(prompt["by"]["class"], "local");
    assert_eq!(prompt["by"]["sub"], "leg-script");
    // The agent's answer is recorded masked.
    assert!(
        records
            .iter()
            .any(|r| r["k"] == "acp.out" && r.to_string().contains("***"))
    );

    // Every record names its origin and its time (SPT-18): the agent's output by stream and
    // launch, the launch's prompt as a client's, the keeper's reports as claims.
    let launch = records
        .iter()
        .find(|r| r["k"] == "launch")
        .expect("the launch is recorded");
    let launch_id = launch["from"]["launch"]
        .as_str()
        .expect("the launch names its id");
    assert_eq!(launch["from"]["source"], "launcher");
    assert!(launch["from"]["pid"].is_i64());
    assert_eq!(prompt["from"], json!({"source": "client"}));
    for r in &records {
        assert!(r["from"]["source"].is_string(), "no origin: {r}");
        assert!(
            r["t"].as_str().is_some_and(|t| t.ends_with('Z')),
            "no time: {r}"
        );
    }
    for r in records.iter().filter(|r| r["k"] == "acp.out") {
        assert_eq!(
            r["from"],
            json!({"source": "agent", "stream": "stdout", "launch": launch_id})
        );
    }
    let stderr = records
        .iter()
        .find(|r| r["k"] == "agent.stderr")
        .expect("the agent's stderr is recorded");
    assert_eq!(
        stderr["from"],
        json!({"source": "agent", "stream": "stderr", "launch": launch_id})
    );
    assert!(stderr["m"]["text"].as_str().unwrap().contains("mock_acp"));

    // The host's own check: h_0 from the run's mux id and nonce, which the host knows.
    let h0 = acp_spotter::journal::hex(&acp_spotter::journal::h0("leg-1", &[0xab; 32]));
    let verified = Command::new(spotter())
        .args(["journal-verify", "--dir"])
        .arg(&journal)
        .args(["--h0", &h0])
        .output()
        .unwrap();
    assert!(
        verified.status.success(),
        "{}",
        String::from_utf8_lossy(&verified.stderr)
    );
    assert!(String::from_utf8_lossy(&verified.stdout).contains("chain intact, ended"));
    let wrong = Command::new(spotter())
        .args(["journal-verify", "--dir"])
        .arg(&journal)
        .args(["--h0", &"00".repeat(32)])
        .output()
        .unwrap();
    assert!(!wrong.status.success(), "another run's h_0 must not verify");
}

/// SPEC R-SPT-23: a drain with a prompt in flight, a permission request pending and an agent
/// that never answers still ends the journal within its bound, and the server exits.
#[test]
fn a_drain_ends_a_stuck_session_within_its_bound() {
    let mut server = Server::start("drain");
    server.open_launch_window();
    let mut launch = server
        .launch(
            Some("hold on"),
            &[
                ("MOCK_ACP_EMIT_PERMISSION", "1"),
                ("MOCK_ACP_PROMPT_DELAY_MS", "60000"),
            ],
        )
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // Wait until the agent has asked for permission: the prompt is in flight.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !journal_records(&server)
        .iter()
        .any(|r| r["k"] == "acp.out" && r["m"]["method"] == "session/request_permission")
    {
        assert!(Instant::now() < deadline, "the agent never asked");
        std::thread::sleep(Duration::from_millis(50));
    }

    let started = Instant::now();
    let drained = Command::new(spotter())
        .args(["drain", "--within", "2", "--socket"])
        .arg(server.operator())
        .output()
        .unwrap();
    assert!(
        drained.status.success(),
        "{}",
        String::from_utf8_lossy(&drained.stderr)
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "the drain took {:?}",
        started.elapsed()
    );
    wait_for_exit(&mut server.child, Duration::from_secs(5), "the server");
    wait_for_exit(&mut launch, Duration::from_secs(5), "the launch");

    let records = journal_records(&server);
    let last = records.last().unwrap();
    assert_eq!(last["k"], "spotter.end");
    assert_eq!(last["m"]["reason"], "drained");
    let said = String::from_utf8_lossy(&drained.stdout).to_string();
    assert!(said.contains(&last["seq"].to_string()), "{said}");
    assert!(
        records
            .iter()
            .any(|r| r["k"] == "perm.resolved" && r["m"]["drain"] == true),
        "the pending permission request is answered cancelled"
    );
    let cancel = records
        .iter()
        .find(|r| r["k"] == "acp.in" && r["m"]["method"] == "session/cancel")
        .expect("the prompt in flight is cancelled");
    assert_eq!(cancel["from"]["source"], "spotter");
    let verified = Command::new(spotter())
        .args(["journal-verify", "--dir"])
        .arg(server.dir.join("journal"))
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&verified.stdout).contains("chain intact, ended"));
}

/// A drain before any launch ends the journal and the server; nothing launches after it.
#[test]
fn a_drain_before_a_launch_ends_the_server() {
    let mut server = Server::start("drain-early");
    let answer = line_exchange(
        &server.operator(),
        &json!({"jsonrpc": "2.0", "id": 1, "method": "_spotter/drain", "params": {"within": 1}}),
    );
    assert!(answer["result"]["seq"].as_u64().is_some(), "{answer}");
    wait_for_exit(&mut server.child, Duration::from_secs(5), "the server");
    let records = journal_records(&server);
    let kinds: Vec<&str> = records.iter().map(|r| r["k"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["spotter.start", "spotter.end"]);
    // A bound out of range is refused, not taken.
    let server = Server::start("drain-bad");
    let answer = line_exchange(
        &server.operator(),
        &json!({"jsonrpc": "2.0", "id": 1, "method": "_spotter/drain", "params": {"within": 600}}),
    );
    assert_eq!(answer["error"]["code"], -32602);
}

/// Run a server that is expected not to come up: its exit code and what it said on stderr.
fn serve_to_exit(config: &Path) -> (Option<i32>, String) {
    let mut child = Command::new(spotter())
        .args(["serve", "--config"])
        .arg(config)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let status = wait_for_exit(&mut child, Duration::from_secs(10), "the server");
    let mut said = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut said)
        .unwrap();
    (status.code(), said)
}

/// SPEC R-SPT-26 ([SPT-20](../../../tickets/SPT-20.md)): the configuration is refused, so the
/// server never gets as far as a journal.
#[test]
fn a_runtime_dir_too_long_for_a_unix_socket_starts_no_journal() {
    let (dir, _, config) = configure("longdir", &"r".repeat(120));
    let (code, said) = serve_to_exit(&config);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("runtime_dir is too long"), "{said}");
    assert!(journal_records_in(&dir).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_server_that_cannot_listen_starts_no_journal() {
    // The port is taken.
    let (dir, port, config) = configure("porttaken", "run");
    let taken = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    let (code, said) = serve_to_exit(&config);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains(&format!("bind 127.0.0.1:{port}")), "{said}");
    assert!(journal_records_in(&dir).is_empty());
    // The server holding the port may be using these sockets: they are not touched.
    assert!(!dir.join("run/operator.sock").exists());
    drop(taken);
    let _ = std::fs::remove_dir_all(&dir);

    // Either socket's path is taken by something that is not a socket.
    for socket in ["operator.sock", "local.sock"] {
        let (dir, _, config) = configure("sockettaken", "run");
        std::fs::write(dir.join("run").join(socket), "").unwrap();
        let (code, said) = serve_to_exit(&config);
        assert_eq!(code, Some(1), "{said}");
        assert!(said.contains("is not a socket"), "{said}");
        assert!(journal_records_in(&dir).is_empty(), "{socket}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// A server that fails once its journal has started ends it, saying why (SPEC R-SPT-19). Here it
/// runs out of file descriptors, so a socket's `accept` fails.
#[test]
fn a_server_that_fails_while_serving_ends_its_journal() {
    let mut limited = Command::new("sh");
    limited
        .args(["-c", "ulimit -n 32; exec \"$@\"", "sh"])
        .arg(spotter());
    let mut server = Server::start_by("nofiles", limited);
    // Idle HTTP connections take the descriptors that are left.
    let _idle: Vec<_> = (0..64)
        .map(|_| std::net::TcpStream::connect(("127.0.0.1", server.port)).unwrap())
        .collect();
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = server.child.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "the server did not fail");
        let _ = UnixStream::connect(server.operator());
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.code(), Some(1));
    let records = journal_records(&server);
    let kinds: Vec<&str> = records.iter().map(|r| r["k"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["spotter.start", "note", "spotter.end"]);
    let note = records[1]["m"]["note"].as_str().unwrap();
    assert!(note.starts_with("the server failed: "), "{note}");
    let (count, ended) = acp_spotter::journal::verify(&server.dir.join("journal"), None).unwrap();
    assert_eq!((count, ended), (3, true));
}

/// The first frame on `ws` that `want` accepts, within 15 seconds.
async fn frame_where(ws: &mut Ws, what: &str, want: impl Fn(&Value) -> bool) -> Value {
    use futures::StreamExt;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while let Ok(Some(Ok(msg))) = tokio::time::timeout_at(deadline, ws.next()).await {
        if let tokio_tungstenite::tungstenite::Message::Text(t) = msg {
            let v: Value = serde_json::from_str(t.as_str()).unwrap();
            if want(&v) {
                return v;
            }
        }
    }
    panic!("never saw {what}");
}

/// SPEC R-SPT-13 and R-SPT-8: two people prompt at once; the second waits its turn and is told
/// so, the agent gets them one at a time in arrival order, and each sees the other's prompt
/// echoed with its author.
#[tokio::test(flavor = "multi_thread")]
async fn two_people_prompting_at_once_take_turns_and_see_each_other() {
    let server = Server::start("queue");
    server.open_launch_window();
    assert_eq!(
        run(server.launch(None, &[("MOCK_ACP_PROMPT_DELAY_MS", "400")]))
            .status
            .code(),
        Some(0)
    );
    let port = server.port;
    let prompt = |id: u64, text: &str| {
        json!({"jsonrpc": "2.0", "id": id, "method": "session/prompt",
        "params": {"sessionId": "sess-mock", "prompt": [{"type": "text", "text": text}]}})
    };
    let mut alice = connect_with(
        port,
        "mux=leg-1",
        Some(join_frame(&join("alice", "steer", 600))),
    )
    .await
    .unwrap();
    let mut bob = connect_with(
        port,
        "mux=leg-1",
        Some(join_frame(&join("bob", "steer", 600))),
    )
    .await
    .unwrap();
    // Both have their session before either prompts.
    for ws in [&mut alice, &mut bob] {
        open_session(ws).await;
    }

    send(&mut alice, prompt(1, "alpha")).await;
    let echo = frame_where(&mut bob, "alice's echo", |v| {
        v["params"]["update"]["sessionUpdate"] == "user_message_chunk"
    })
    .await;
    assert_eq!(echo["params"]["update"]["content"]["text"], "alpha");
    assert_eq!(
        echo["params"]["update"]["_meta"]["spotter"]["author"]["sub"],
        "alice"
    );

    send(&mut bob, prompt(2, "beta")).await;
    let queued = frame_where(&mut bob, "queued", |v| v["method"] == "_spotter/queued").await;
    assert_eq!(queued["params"], json!({"id": 2, "place": 1}));

    assert_eq!(
        answer_to(&mut alice, 1).await["result"]["stopReason"],
        "end_turn"
    );
    let echo = frame_where(&mut alice, "bob's echo", |v| {
        v["params"]["update"]["sessionUpdate"] == "user_message_chunk"
    })
    .await;
    assert_eq!(echo["params"]["update"]["content"]["text"], "beta");
    assert_eq!(
        echo["params"]["update"]["_meta"]["spotter"]["author"]["sub"],
        "bob"
    );
    assert_eq!(
        answer_to(&mut bob, 2).await["result"]["stopReason"],
        "end_turn"
    );

    // The agent got them one at a time, in arrival order, each from its author.
    let prompts: Vec<(String, String)> = journal_records(&server)
        .iter()
        .filter(|r| r["k"] == "acp.in" && r["m"]["method"] == "session/prompt")
        .map(|r| {
            (
                r["by"]["sub"].as_str().unwrap().to_string(),
                r["m"]["params"]["prompt"][0]["text"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            )
        })
        .collect();
    assert_eq!(
        prompts,
        [
            ("alice".to_string(), "alpha".to_string()),
            ("bob".to_string(), "beta".to_string())
        ]
    );
}

/// SPEC R-SPT-29: an agent line over 8 MiB is discarded up to its newline, journalled by its
/// length only, and the session goes on.
#[test]
fn an_agent_line_over_the_bound_is_discarded_and_the_session_goes_on() {
    let server = Server::start("huge-line");
    server.open_launch_window();
    let out = run(server.launch(Some("hi"), &[("MOCK_ACP_HUGE_LINE_MB", "40")]));
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let refused = journal_records(&server)
        .into_iter()
        .find(|r| {
            r["k"] == "note"
                && r["m"]["refused"]
                    .as_str()
                    .is_some_and(|w| w.contains("8 MiB"))
        })
        .expect("the discarded line is noted");
    assert_eq!(refused["m"]["bytes"], 40 * 1024 * 1024 + 1);
}

/// SPEC R-SPT-29: a client frame over 1 MiB closes that client with 4413.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_frame_over_the_bound_closes_the_client() {
    let server = Server::start("big-frame");
    server.open_launch_window();
    assert_eq!(run(server.launch(None, &[])).status.code(), Some(0));
    let mut ws = connect_with(
        server.port,
        "mux=leg-1",
        Some(join_frame(&join("sam", "steer", 600))),
    )
    .await
    .unwrap();
    let big = json!({"jsonrpc": "2.0", "id": 1, "method": "session/prompt",
        "params": {"sessionId": "sess-mock", "prompt": [{"type": "text", "text": "x".repeat(1_100_000)}]}});
    send(&mut ws, big).await;
    assert_eq!(close_code_of(ws).await, Some(CloseCode::Library(4413)));
}

/// SPEC R-SPT-29: peers holding their join window count against the person cap, a person past
/// it is turned away, and the operator still gets in.
#[tokio::test(flavor = "multi_thread")]
async fn person_slots_are_capped_and_the_operator_still_gets_in() {
    let server = Server::start("caps");
    let mut idle = Vec::new();
    for _ in 0..32 {
        idle.push(connect_with(server.port, "mux=leg-1", None).await.unwrap());
    }
    let late = connect_with(
        server.port,
        "mux=leg-1",
        Some(join_frame(&join("sam", "steer", 600))),
    )
    .await
    .unwrap();
    assert_eq!(close_code_of(late).await, Some(CloseCode::Library(4429)));
    server.open_launch_window();
    drop(idle);
}

/// Every frame `ws` gets within `quiet` of the last one.
async fn frames_until_quiet(ws: &mut Ws, quiet: Duration) -> Vec<Value> {
    use futures::StreamExt;
    let mut got = Vec::new();
    while let Ok(Some(Ok(msg))) = tokio::time::timeout(quiet, ws.next()).await {
        if let tokio_tungstenite::tungstenite::Message::Text(t) = msg {
            got.push(serde_json::from_str(t.as_str()).unwrap());
        }
    }
    got
}

fn chunk_texts(frames: &[Value], kind: &str) -> Vec<String> {
    frames
        .iter()
        .filter(|f| f["params"]["update"]["sessionUpdate"] == kind)
        .map(|f| {
            f["params"]["update"]["content"]["text"]
                .as_str()
                .unwrap_or("")
                .to_string()
        })
        .collect()
}

/// SPEC R-SPT-16: a client joining after a turn sees it, read from the journal: the launch's
/// prompt echoed with its author, and the agent's answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_joining_after_a_turn_sees_it_from_the_journal() {
    let server = Server::start("replay-after");
    server.open_launch_window();
    assert_eq!(
        run(server.launch(Some("first words"), &[])).status.code(),
        Some(0)
    );
    let mut ws = connect_with(
        server.port,
        "mux=leg-1",
        Some(join_frame(&join("vera", "view", 600))),
    )
    .await
    .unwrap();
    let (early, _) = open_session(&mut ws).await;
    assert!(
        early.is_empty(),
        "nothing before the session answer: {early:?}"
    );
    let got = frames_until_quiet(&mut ws, Duration::from_millis(800)).await;
    assert_eq!(chunk_texts(&got, "user_message_chunk"), ["first words"]);
    let echo = got
        .iter()
        .find(|f| f["params"]["update"]["sessionUpdate"] == "user_message_chunk")
        .unwrap();
    assert_eq!(
        echo["params"]["update"]["_meta"]["spotter"]["author"]["sub"],
        "leg-script"
    );
    assert_eq!(chunk_texts(&got, "agent_message_chunk").len(), 1, "{got:?}");
}

/// SPEC R-SPT-16: a client joining mid-turn sees the start from the journal and what follows
/// live, each once.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_joining_mid_turn_sees_every_update_once() {
    let server = Server::start("replay-mid");
    server.open_launch_window();
    assert_eq!(
        run(server.launch(None, &[("MOCK_ACP_PROMPT_DELAY_MS", "700")]))
            .status
            .code(),
        Some(0)
    );
    let port = server.port;
    let prompt = |id: u64, text: &str| {
        json!({"jsonrpc": "2.0", "id": id, "method": "session/prompt",
        "params": {"sessionId": "sess-mock", "prompt": [{"type": "text", "text": text}]}})
    };
    let mut sam = connect_with(
        port,
        "mux=leg-1",
        Some(join_frame(&join("sam", "steer", 600))),
    )
    .await
    .unwrap();
    open_session(&mut sam).await;
    send(&mut sam, prompt(1, "one")).await;
    // Vera joins while the first turn is still running.
    tokio::time::sleep(Duration::from_millis(250)).await;
    let mut vera = connect_with(
        port,
        "mux=leg-1",
        Some(join_frame(&join("vera", "view", 600))),
    )
    .await
    .unwrap();
    let (early, _) = open_session(&mut vera).await;
    assert!(
        early.is_empty(),
        "nothing before the session answer: {early:?}"
    );
    assert_eq!(
        answer_to(&mut sam, 1).await["result"]["stopReason"],
        "end_turn"
    );
    send(&mut sam, prompt(2, "two")).await;
    assert_eq!(
        answer_to(&mut sam, 2).await["result"]["stopReason"],
        "end_turn"
    );
    let got = frames_until_quiet(&mut vera, Duration::from_millis(800)).await;
    assert_eq!(
        chunk_texts(&got, "user_message_chunk"),
        ["one", "two"],
        "{got:?}"
    );
    assert_eq!(chunk_texts(&got, "agent_message_chunk").len(), 2, "{got:?}");
}

/// SPT-16: a connection on the operator socket whose first message is ACP is a client of the
/// session as the operator: it prompts, is answered, and is journalled as `operator`.
#[test]
fn the_operator_prompts_on_its_own_socket() {
    use std::io::BufRead;
    let server = Server::start("operator-acp");
    server.open_launch_window();
    assert_eq!(run(server.launch(None, &[])).status.code(), Some(0));
    let conn = UnixStream::connect(server.operator()).unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut write = conn.try_clone().unwrap();
    let mut lines = std::io::BufReader::new(conn).lines();
    let mut answer = |id: u64| -> Value {
        loop {
            let v: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
            if v["id"] == id && v.get("method").is_none() {
                return v;
            }
        }
    };
    writeln!(
        write,
        "{}",
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": 1, "clientCapabilities": {}}})
    )
    .unwrap();
    assert_eq!(answer(1)["result"]["protocolVersion"], 1);
    writeln!(
        write,
        "{}",
        json!({"jsonrpc": "2.0", "id": 2, "method": "session/prompt",
        "params": {"sessionId": "sess-mock", "prompt": [{"type": "text", "text": "from ops"}]}})
    )
    .unwrap();
    assert_eq!(answer(2)["result"]["stopReason"], "end_turn");
    let prompt = journal_records(&server)
        .into_iter()
        .find(|r| r["k"] == "acp.in" && r["m"]["method"] == "session/prompt")
        .unwrap();
    assert_eq!(prompt["by"]["class"], "operator");
    assert_eq!(prompt["by"]["conn"], "operator#0");
    // A control connection beside it still works.
    server.open_launch_window_expect_refused();
}

/// [SPT-21](../../../tickets/SPT-21.md), SPEC R-SPT-16: a stock client's resume, `initialize`
/// then `session/load`, gets the history once, before the load's answer, and nothing before it
/// asks; a later `session/load` or `session/new` on the same connection replays nothing again.
#[tokio::test(flavor = "multi_thread")]
async fn session_load_replays_the_history_once_before_its_answer() {
    let server = Server::start("replay-load");
    server.open_launch_window();
    assert_eq!(
        run(server.launch(Some("first words"), &[])).status.code(),
        Some(0)
    );
    let mut ws = connect_with(
        server.port,
        "mux=leg-1",
        Some(join_frame(&join("vera", "view", 600))),
    )
    .await
    .unwrap();
    send(
        &mut ws,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": 1, "clientCapabilities": {}}}),
    )
    .await;
    let (early, _) = frames_to_answer(&mut ws, 1).await;
    assert!(
        early.is_empty(),
        "nothing before a session answer: {early:?}"
    );
    let load = |id: u64| {
        json!({"jsonrpc": "2.0", "id": id, "method": "session/load",
        "params": {"sessionId": "sess-mock", "cwd": "/", "mcpServers": []}})
    };
    send(&mut ws, load(2)).await;
    let (history, answer) = frames_to_answer(&mut ws, 2).await;
    assert!(answer.get("result").is_some(), "{answer}");
    assert_eq!(chunk_texts(&history, "user_message_chunk"), ["first words"]);
    assert_eq!(
        chunk_texts(&history, "agent_message_chunk").len(),
        1,
        "{history:?}"
    );
    let after = frames_until_quiet(&mut ws, Duration::from_millis(500)).await;
    assert!(after.is_empty(), "the history is not sent again: {after:?}");

    send(&mut ws, load(3)).await;
    let (again, _) = frames_to_answer(&mut ws, 3).await;
    assert!(again.is_empty(), "a second load replays nothing: {again:?}");
    send(
        &mut ws,
        json!({"jsonrpc": "2.0", "id": 4, "method": "session/new",
        "params": {"cwd": "/", "mcpServers": []}}),
    )
    .await;
    frames_to_answer(&mut ws, 4).await;
    let after = frames_until_quiet(&mut ws, Duration::from_millis(500)).await;
    assert!(after.is_empty(), "nor does a later session/new: {after:?}");
}

/// [SPT-21](../../../tickets/SPT-21.md), SPEC R-SPT-12: a permission request pending when a
/// steer client joins is offered to it after its session answer, never before.
#[tokio::test(flavor = "multi_thread")]
async fn a_pending_permission_is_offered_after_the_session_answer() {
    let server = Server::start("replay-pending");
    server.open_launch_window();
    // The launch's turn stays open, its permission request pending, while the client joins.
    let mut launch = server.launch(
        Some("first words"),
        &[
            ("MOCK_ACP_EMIT_PERMISSION", "1"),
            ("MOCK_ACP_PROMPT_DELAY_MS", "3000"),
        ],
    );
    let mut launch = launch.spawn().unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    let mut ws = connect_with(
        server.port,
        "mux=leg-1",
        Some(join_frame(&join("sam", "steer", 600))),
    )
    .await
    .unwrap();
    let (early, answer) = open_session(&mut ws).await;
    assert!(
        early.is_empty(),
        "nothing before the session answer: {early:?}"
    );
    assert_eq!(answer["result"]["sessionId"], "sess-mock");
    let offered = frame_where(&mut ws, "the pending request", |v| {
        v["method"] == "session/request_permission"
    })
    .await;
    assert_eq!(offered["params"]["toolCall"]["title"], "demo_tool");
    let _ = launch.kill();
    let _ = launch.wait();
}
