//! The harness the end-to-end tests share: a launcher-mode server, launches, joins and
//! WebSocket clients, with the real binaries.
#![allow(dead_code)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use futures::StreamExt;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

pub fn spotter() -> &'static str {
    env!("CARGO_BIN_EXE_acp-spotter")
}

pub fn mock() -> &'static str {
    env!("CARGO_BIN_EXE_mock_acp_core")
}

pub struct Server {
    pub dir: PathBuf,
    pub port: u16,
    pub child: Child,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Server {
    pub fn start(name: &str) -> Server {
        Self::start_with(name, "")
    }

    /// A server whose configuration also has `keys`, lines of TOML.
    pub fn start_with(name: &str, keys: &str) -> Server {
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
            "mode = \"launcher\"\nmux_id = \"leg-1\"\nnonce = \"{}\"\nissued_at = 1764583200\nboundary = false\nagent_uid = {uid}\nruntime_dir = \"{}\"\njournal_dir = \"{}\"\nlisten = \"127.0.0.1:{port}\"\n{keys}\n[join_keys]\nk1 = \"{}\"\n[masking]\nliterals = [\"configured-literal-0001\"]\n",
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

    pub fn local(&self) -> PathBuf {
        self.dir.join("run/local.sock")
    }

    pub fn operator(&self) -> PathBuf {
        self.dir.join("run/operator.sock")
    }

    pub fn open_launch_window(&self) {
        let answer = line_exchange(
            &self.operator(),
            &json!({"jsonrpc": "2.0", "id": 1, "method": "_spotter/expect_launch"}),
        );
        assert!(answer.get("result").is_some(), "operator refused: {answer}");
    }

    /// A plain launch (SPEC R-SPT-21) of `argv`, with `prompt` as its stdin.
    pub fn launch_plain(&self, prompt: &str, argv: &[&str], pty: bool) -> Command {
        let path = self.dir.join("prompt.txt");
        std::fs::write(&path, prompt).unwrap();
        let mut cmd = Command::new(spotter());
        cmd.arg("launch")
            .arg("--socket")
            .arg(self.local())
            .arg("--prompt-file")
            .arg(path)
            .arg("--plain");
        if pty {
            cmd.arg("--pty");
        }
        cmd.arg("--").args(argv);
        cmd
    }

    /// A launch of any agent command, in `cwd`.
    pub fn launch_agent(&self, prompt: &str, argv: &[&str], cwd: &Path) -> Command {
        let path = self.dir.join("prompt.txt");
        std::fs::write(&path, prompt).unwrap();
        let mut cmd = Command::new(spotter());
        cmd.arg("launch")
            .arg("--socket")
            .arg(self.local())
            .arg("--prompt-file")
            .arg(path)
            .arg("--")
            .args(argv)
            .current_dir(cwd);
        cmd
    }

    pub fn launch(&self, prompt: Option<&str>, env: &[(&str, &str)]) -> Command {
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
pub fn line_exchange(socket: &Path, msg: &Value) -> Value {
    let mut conn = UnixStream::connect(socket).unwrap();
    writeln!(conn, "{msg}").unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut line = String::new();
    BufReader::new(conn).read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

pub fn run(mut cmd: Command) -> Output {
    cmd.output().unwrap()
}

/// The test's join key: the server is configured with its public half.
pub fn join_key() -> ed25519_dalek::SigningKey {
    ed25519_dalek::SigningKey::from_bytes(&[42u8; 32])
}

pub fn join_key_public() -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(join_key().verifying_key().to_bytes())
}

pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

pub static JTI: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A join for `sub` in `mode`, valid for `ttl` seconds, with a fresh `jti`.
pub fn join(sub: &str, mode: &str, ttl: u64) -> String {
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

pub type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Connect and send `first` as the first frame (a join, or anything a test wants refused).
pub async fn connect_with(port: u16, query: &str, first: Option<String>) -> Option<Ws> {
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

pub fn join_frame(token: &str) -> String {
    json!({"_spotter/join": token}).to_string()
}

/// The close code a client gets, having joined as a steer person.
pub async fn close_code(port: u16, query: &str) -> Option<CloseCode> {
    let ws = connect_with(port, query, Some(join_frame(&join("alice", "steer", 600)))).await?;
    close_code_of(ws).await
}

pub async fn close_code_of(mut ws: Ws) -> Option<CloseCode> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while let Ok(Some(msg)) = tokio::time::timeout_at(deadline, ws.next()).await {
        if let Ok(Message::Close(frame)) = msg {
            return frame.map(|f| f.code);
        }
    }
    None
}

/// Read frames until one answers request `id`.
pub async fn answer_to(ws: &mut Ws, id: u64) -> Value {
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

/// Read frames until one answers request `id`, returning every frame before it and the answer.
pub async fn frames_to_answer(ws: &mut Ws, id: u64) -> (Vec<Value>, Value) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let mut before = Vec::new();
    while let Ok(Some(Ok(msg))) = tokio::time::timeout_at(deadline, ws.next()).await {
        if let Message::Text(text) = msg {
            let v: Value = serde_json::from_str(text.as_str()).unwrap();
            if v.get("id").and_then(Value::as_u64) == Some(id) && v.get("method").is_none() {
                return (before, v);
            }
            before.push(v);
        }
    }
    panic!("no answer to request {id}");
}

/// The first frame on `ws` that `want` accepts, within 15 seconds.
pub async fn frame_where(ws: &mut Ws, what: &str, want: impl Fn(&Value) -> bool) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while let Ok(Some(Ok(msg))) = tokio::time::timeout_at(deadline, ws.next()).await {
        if let Message::Text(t) = msg {
            let v: Value = serde_json::from_str(t.as_str()).unwrap();
            if want(&v) {
                return v;
            }
        }
    }
    panic!("never saw {what}");
}

/// Every frame `ws` gets within `quiet` of the last one.
pub async fn frames_until_quiet(ws: &mut Ws, quiet: Duration) -> Vec<Value> {
    let mut got = Vec::new();
    while let Ok(Some(Ok(msg))) = tokio::time::timeout(quiet, ws.next()).await {
        if let Message::Text(t) = msg {
            got.push(serde_json::from_str(t.as_str()).unwrap());
        }
    }
    got
}

/// What a stock ACP client does first: `initialize` (id 9001), then `session/new` (id 9002).
/// Returns every frame that arrived before the `session/new` answer, and the answer; the
/// connection's replay follows it ([SPT-21](../../../tickets/SPT-21.md)).
pub async fn open_session(ws: &mut Ws) -> (Vec<Value>, Value) {
    send(
        ws,
        json!({"jsonrpc": "2.0", "id": 9001, "method": "initialize",
        "params": {"protocolVersion": 1, "clientCapabilities": {}}}),
    )
    .await;
    let (mut before, _) = frames_to_answer(ws, 9001).await;
    send(
        ws,
        json!({"jsonrpc": "2.0", "id": 9002, "method": "session/new",
        "params": {"cwd": "/", "mcpServers": []}}),
    )
    .await;
    let (more, answer) = frames_to_answer(ws, 9002).await;
    before.extend(more);
    (before, answer)
}

pub async fn send(ws: &mut Ws, v: Value) {
    use futures::SinkExt;
    ws.send(Message::Text(v.to_string().into())).await.unwrap();
}

/// Every record of the server's journal, in order.
pub fn journal_records(server: &Server) -> Vec<Value> {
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

pub fn wait_for_exit(child: &mut Child, within: Duration, what: &str) -> std::process::ExitStatus {
    let deadline = Instant::now() + within;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(Instant::now() < deadline, "{what} did not exit");
        std::thread::sleep(Duration::from_millis(20));
    }
}
