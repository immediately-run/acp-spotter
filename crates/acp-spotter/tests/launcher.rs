//! Launcher mode end to end, with the real binaries: `acp-spotter serve --config`, `acp-spotter
//! launch` (which forks into a foreground and a keeper) and the mock agent
//! ([SPT-3](../../../tickets/SPT-3.md); SPEC R-SPT-4, R-SPT-7, R-SPT-26, R-SPT-27, R-SPT-31).
//!
//! Every test runs with the boundary off (`boundary = false`): the server, the launcher and the
//! agent are one user, as when a person shares their own session. The uid checks of the boundary
//! are unit-tested in `src/config.rs`.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use futures::StreamExt;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

fn spotter() -> &'static str {
    env!("CARGO_BIN_EXE_acp-spotter")
}

fn mock() -> &'static str {
    env!("CARGO_BIN_EXE_mock_acp_core")
}

struct Server {
    dir: PathBuf,
    port: u16,
    child: Child,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Server {
    fn start(name: &str) -> Server {
        let dir =
            std::env::temp_dir().join(format!("spotter-launcher-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("run")).unwrap();
        std::fs::create_dir_all(dir.join("journal")).unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let uid = nix::unistd::geteuid().as_raw();
        let config = format!(
            "mode = \"launcher\"\nmux_id = \"leg-1\"\nnonce = \"{}\"\nissued_at = 1764583200\nboundary = false\nagent_uid = {uid}\nruntime_dir = \"{}\"\njournal_dir = \"{}\"\nlisten = \"127.0.0.1:{port}\"\n[join_keys]\nk1 = \"{}\"\n[masking]\nliterals = [\"configured-literal-0001\"]\n",
            "ab".repeat(32),
            dir.join("run").display(),
            dir.join("journal").display(),
            join_key_public(),
        );
        let path = dir.join("spotter.toml");
        std::fs::write(&path, config).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let child = Command::new(spotter())
            .args(["serve", "--config"])
            .arg(&path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let server = Server { dir, port, child };
        let deadline = Instant::now() + Duration::from_secs(10);
        while !server.local().exists() || !server.operator().exists() {
            assert!(
                Instant::now() < deadline,
                "the server did not bind its sockets"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        server
    }

    fn local(&self) -> PathBuf {
        self.dir.join("run/local.sock")
    }

    fn operator(&self) -> PathBuf {
        self.dir.join("run/operator.sock")
    }

    fn open_launch_window(&self) {
        let answer = line_exchange(
            &self.operator(),
            &json!({"jsonrpc": "2.0", "id": 1, "method": "_spotter/expect_launch"}),
        );
        assert!(answer.get("result").is_some(), "operator refused: {answer}");
    }

    fn launch(&self, prompt: Option<&str>, env: &[(&str, &str)]) -> Command {
        let mut cmd = Command::new(spotter());
        cmd.arg("launch").arg("--socket").arg(self.local());
        if let Some(prompt) = prompt {
            let path = self.dir.join("prompt.txt");
            std::fs::write(&path, prompt).unwrap();
            cmd.arg("--prompt-file").arg(path);
        }
        cmd.arg("--").arg(mock());
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd
    }
}

/// Send one JSON line on a fresh connection and read one line back.
fn line_exchange(socket: &Path, msg: &Value) -> Value {
    let mut conn = UnixStream::connect(socket).unwrap();
    writeln!(conn, "{msg}").unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut line = String::new();
    BufReader::new(conn).read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

fn run(mut cmd: Command) -> Output {
    cmd.output().unwrap()
}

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

/// The test's join key: the server is configured with its public half.
fn join_key() -> ed25519_dalek::SigningKey {
    ed25519_dalek::SigningKey::from_bytes(&[42u8; 32])
}

fn join_key_public() -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(join_key().verifying_key().to_bytes())
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

static JTI: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A join for `sub` in `mode`, valid for `ttl` seconds, with a fresh `jti`.
fn join(sub: &str, mode: &str, ttl: u64) -> String {
    let now = unix_now();
    let jti = format!(
        "jti-{}-{}",
        std::process::id(),
        JTI.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    acp_spotter::join::sign(
        &join_key(),
        "k1",
        &json!({"sub": sub, "mux": "leg-1", "aud": "ab".repeat(32), "mode": mode, "iat": now, "exp": now + ttl, "jti": jti}),
    )
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Connect and send `first` as the first frame (a join, or anything a test wants refused).
async fn connect_with(port: u16, query: &str, first: Option<String>) -> Option<Ws> {
    use futures::SinkExt;
    let (mut ws, _) =
        tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/acp?{query}"))
            .await
            .ok()?;
    if let Some(first) = first {
        ws.send(Message::Text(first.into())).await.ok()?;
    }
    Some(ws)
}

fn join_frame(token: &str) -> String {
    json!({"_spotter/join": token}).to_string()
}

/// The close code a client gets, having joined as a steer person.
async fn close_code(port: u16, query: &str) -> Option<CloseCode> {
    let ws = connect_with(port, query, Some(join_frame(&join("alice", "steer", 600)))).await?;
    close_code_of(ws).await
}

async fn close_code_of(mut ws: Ws) -> Option<CloseCode> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while let Ok(Some(msg)) = tokio::time::timeout_at(deadline, ws.next()).await {
        if let Ok(Message::Close(frame)) = msg {
            return frame.map(|f| f.code);
        }
    }
    None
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

/// Read frames until one answers request `id`.
async fn answer_to(ws: &mut Ws, id: u64) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while let Ok(Some(Ok(msg))) = tokio::time::timeout_at(deadline, ws.next()).await {
        if let Message::Text(text) = msg {
            let v: Value = serde_json::from_str(text.as_str()).unwrap();
            if v.get("id").and_then(Value::as_u64) == Some(id) && v.get("method").is_none() {
                return v;
            }
        }
    }
    panic!("no answer to request {id}");
}

async fn send(ws: &mut Ws, v: Value) {
    use futures::SinkExt;
    ws.send(Message::Text(v.to_string().into())).await.unwrap();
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

    // A shared session's history is never replayed by forwarding session/load.
    send(&mut steer, json!({"jsonrpc": "2.0", "id": 3, "method": "session/load", "params": {"sessionId": "sess-mock", "cwd": "/", "mcpServers": []}})).await;
    assert_eq!(answer_to(&mut steer, 3).await["error"]["code"], -33004);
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

/// Every record of the server's journal, in order.
fn journal_records(server: &Server) -> Vec<Value> {
    let mut segments: Vec<PathBuf> = std::fs::read_dir(server.dir.join("journal"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    segments.sort();
    segments
        .iter()
        .flat_map(|p| {
            std::fs::read_to_string(p)
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect::<Vec<Value>>()
        })
        .collect()
}

fn wait_for_exit(child: &mut Child, within: Duration, what: &str) -> std::process::ExitStatus {
    let deadline = Instant::now() + within;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(Instant::now() < deadline, "{what} did not exit");
        std::thread::sleep(Duration::from_millis(20));
    }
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
