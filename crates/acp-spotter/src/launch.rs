//! `acp-spotter launch`: start an agent with the server holding its stdio
//! ([SPT-3](../../../tickets/SPT-3.md); SPEC R-SPT-4, R-SPT-5, R-SPT-6).
//!
//! Runs as the agent's user, in its caller's process tree and environment. It opens three
//! connections to the server's local socket from one process — the control connection and the
//! two agent streams — then forks:
//!
//! - the **foreground** prints the launch's first prompt's message text and exits with R-SPT-6's
//!   status, so a caller (a leg script) goes on as if it had run the agent headless;
//! - the **keeper** starts the agent on the two streams and stays its parent: it forwards SIGINT
//!   and SIGTERM, stops it on `_spotter/stop`, and reports its pid and exit status.
//!
//! The two share the control connection and never write it at once: the keeper uses it only
//! after the foreground has exited, which a pipe between them signals. The process is
//! single-threaded until the fork, so the fork is safe. No async runtime runs here.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use nix::fcntl::OFlag;
use nix::sys::signal::{self, SigHandler, Signal};
use nix::unistd::{ForkResult, Pid, fork, pipe2};
use serde_json::{Value, json};

use crate::wire;

/// The variables whose values are secret by name (SPEC R-SPT-14, BATON_SPEC R-BTN-144 class 7).
const SECRET_SUFFIXES: &[&str] = &["_KEY", "_TOKEN", "_SECRET", "_PASSWORD", "_PAT"];
/// What the foreground writes to the keeper, before the handover: stop the agent; start a plain
/// program (SPEC R-SPT-21); interrupt it (a cancelled prompt).
const HANDOVER_STOP: u8 = b'S';
const HANDOVER_START: u8 = b'G';
const HANDOVER_INTERRUPT: u8 = b'I';

pub struct LaunchArgs {
    pub socket: PathBuf,
    pub prompt: Option<String>,
    pub mask_env: Vec<String>,
    /// A plain program, presented as a session by the server (SPEC R-SPT-21).
    pub plain: bool,
    /// With `plain`: on a pseudo-terminal (SPEC R-SPT-22).
    pub pty: bool,
    pub argv: Vec<String>,
}

/// Run the launch; returns the foreground's exit status (the keeper never returns).
pub fn run(args: LaunchArgs) -> Result<i32> {
    if args.argv.is_empty() {
        bail!("no agent command given after `--`");
    }
    let cwd = std::env::current_dir().context("current directory")?;
    let mut control = UnixStream::connect(&args.socket)
        .with_context(|| format!("connect {}", args.socket.display()))?;
    let launch = wire::request(
        1,
        wire::LAUNCH,
        json!({
            "argv": args.argv,
            "cwd": cwd.to_string_lossy(),
            "env": secret_env(&args.mask_env),
            "prompt": args.prompt,
            "plain": args.plain,
        }),
    );
    writeln!(control, "{launch}")?;
    let answer = read_line_unbuffered(&mut control)?;
    let answer: Value = serde_json::from_slice(&answer).context("launch answer is not JSON")?;
    if let Some(err) = answer.get("error") {
        bail!("the server refused the launch: {err}");
    }
    let launch_id = answer["result"]["launchId"]
        .as_str()
        .ok_or_else(|| anyhow!("launch answer without a launchId"))?
        .to_string();

    let stdio = bind_stream(&args.socket, &launch_id, wire::STREAM_STDIO)?;
    let stderr = bind_stream(&args.socket, &launch_id, wire::STREAM_STDERR)?;

    // Close-on-exec, so the agent does not inherit it.
    let (handover_read, handover_write) = pipe2(OFlag::O_CLOEXEC).context("pipe")?;
    // SAFETY: the process is single-threaded here (no runtime, no threads were started), so the
    // child may run any code after the fork.
    match unsafe { fork() }.context("fork")? {
        ForkResult::Child => {
            drop(handover_write);
            let code = keeper(
                control,
                stdio,
                stderr,
                handover_read,
                &args.argv,
                Mode {
                    plain: args.plain,
                    pty: args.pty,
                },
            );
            std::process::exit(code);
        }
        ForkResult::Parent { .. } => {
            drop(handover_read);
            drop(stdio);
            drop(stderr);
            foreground(control, handover_write)
        }
    }
}

/// The environment entries whose names mark them secret: the only ones sent to the server, for
/// its masking list, never recorded (SPEC R-SPT-5).
fn secret_env(extra: &[String]) -> Value {
    let map: serde_json::Map<String, Value> = std::env::vars()
        .filter(|(name, _)| {
            name == "PGPASSWORD"
                || SECRET_SUFFIXES.iter().any(|s| name.ends_with(s))
                || extra.iter().any(|e| e == name)
        })
        .map(|(name, value)| (name, Value::String(value)))
        .collect();
    Value::Object(map)
}

/// Open one agent stream: connect, send the hello, read the server's one-line answer without
/// buffering past it (what follows belongs to the agent).
fn bind_stream(socket: &PathBuf, launch_id: &str, stream: &str) -> Result<UnixStream> {
    let mut conn =
        UnixStream::connect(socket).with_context(|| format!("connect {}", socket.display()))?;
    let hello = wire::notification(
        wire::HELLO,
        json!({"launchId": launch_id, "stream": stream}),
    );
    writeln!(conn, "{hello}")?;
    let answer = read_line_unbuffered(&mut conn)?;
    let answer: Value = serde_json::from_slice(&answer).context("hello answer is not JSON")?;
    match answer.get("method").and_then(Value::as_str) {
        Some(wire::BOUND) => Ok(conn),
        _ => bail!(
            "the server refused the {stream} stream: {}",
            answer["params"]
        ),
    }
}

fn read_line_unbuffered(conn: &mut UnixStream) -> Result<Vec<u8>> {
    conn.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let n = conn.read(&mut byte).context("read from the server")?;
        if n == 0 {
            bail!("the server closed the connection");
        }
        if byte[0] == b'\n' {
            break;
        }
        line.push(byte[0]);
        if line.len() > wire::FIRST_LINE_MAX {
            bail!("the server's line is too long");
        }
    }
    conn.set_read_timeout(None)?;
    Ok(line)
}

/// Print the first prompt's message text; exit with its R-SPT-6 status.
fn foreground(control: UnixStream, handover: OwnedFd) -> Result<i32> {
    let mut handover = std::fs::File::from(handover);
    let reader = BufReader::new(control.try_clone()?);
    let mut stdout = std::io::stdout().lock();
    for line in reader.lines() {
        let line = line?;
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let params = &msg["params"];
        match msg.get("method").and_then(Value::as_str) {
            Some(wire::OUTPUT) => {
                if let Some(text) = params["text"].as_str() {
                    stdout.write_all(text.as_bytes())?;
                    stdout.flush()?;
                }
            }
            Some(wire::SETTLED) => {
                let Some(stop) = params["stopReason"].as_str() else {
                    return Ok(0); // no prompt was given: the session is open, nothing to wait for
                };
                return Ok(wire::exit_status(stop, params["exit"].as_i64()));
            }
            Some(wire::FAILED) => {
                eprintln!("acp-spotter launch: {}", params["reason"]);
                return Ok(1);
            }
            Some(wire::STOP) => {
                let _ = handover.write_all(&[HANDOVER_STOP]);
                return Ok(1);
            }
            Some(wire::START) => {
                let _ = handover.write_all(&[HANDOVER_START]);
            }
            Some(wire::INTERRUPT) => {
                let _ = handover.write_all(&[HANDOVER_INTERRUPT]);
            }
            _ => {}
        }
    }
    eprintln!("acp-spotter launch: the server closed the control connection");
    Ok(1)
}

/// Ask the server on its operator socket to drain (SPEC R-SPT-23); returns the journal's last
/// sequence number once `spotter.end` is written.
pub fn drain(socket: &std::path::Path, within: f64) -> Result<u64> {
    let mut stream =
        UnixStream::connect(socket).with_context(|| format!("connect {}", socket.display()))?;
    // The server answers within the bound; allow it a margin before giving up.
    stream.set_read_timeout(Some(std::time::Duration::from_secs_f64(
        within.clamp(0.1, 60.0) + 5.0,
    )))?;
    writeln!(
        stream,
        "{}",
        wire::request(1, wire::DRAIN, json!({"within": within}))
    )?;
    let mut line = String::new();
    BufReader::new(&stream)
        .read_line(&mut line)
        .context("read the server's answer")?;
    let reply: Value = serde_json::from_str(&line).context("the server's answer is not JSON")?;
    if let Some(err) = reply.get("error") {
        bail!("the server refused: {}", err["message"]);
    }
    reply["result"]["seq"]
        .as_u64()
        .context("the server's answer has no seq")
}

/// The agent's pid, for the signal handlers.
static AGENT_PID: AtomicI32 = AtomicI32::new(0);

extern "C" fn forward_signal(sig: i32) {
    let pid = AGENT_PID.load(Ordering::SeqCst);
    if pid > 0 {
        // SAFETY: kill(2) is async-signal-safe.
        unsafe {
            nix::libc::kill(pid, sig);
        }
    }
}

/// Start the agent on the two streams and stay its parent. Returns the keeper's exit code: the
/// agent's.
/// How the keeper runs its program.
#[derive(Clone, Copy)]
struct Mode {
    plain: bool,
    pty: bool,
}

fn keeper(
    control: UnixStream,
    stdio: UnixStream,
    stderr: UnixStream,
    handover: OwnedFd,
    argv: &[String],
    mode: Mode,
) -> i32 {
    let mut handover = std::fs::File::from(handover);
    // A plain program starts only when the server says the first prompt has arrived (SPEC
    // R-SPT-21).
    if mode.plain {
        let mut byte = [0u8; 1];
        loop {
            match handover.read(&mut byte) {
                Ok(1) if byte[0] == HANDOVER_START => break,
                Ok(1) if byte[0] == HANDOVER_INTERRUPT => continue,
                _ => return 1,
            }
        }
    }
    let child = if mode.pty {
        spawn_on_pty(argv, stdio, stderr)
    } else {
        let stdio_out = match stdio.try_clone() {
            Ok(s) => s,
            Err(_) => return 1,
        };
        Command::new(&argv[0])
            .args(&argv[1..])
            .stdin(Stdio::from(OwnedFd::from(stdio)))
            .stdout(Stdio::from(OwnedFd::from(stdio_out)))
            .stderr(Stdio::from(OwnedFd::from(stderr)))
            .spawn()
    };
    let mut child = match child {
        Ok(c) => c,
        Err(err) => {
            eprintln!("acp-spotter launch: cannot start {:?}: {err}", argv[0]);
            return 127;
        }
    };
    let pid = child.id() as i32;
    AGENT_PID.store(pid, Ordering::SeqCst);
    // The keeper outlives the foreground: it must not hold the caller's stdin, stdout or stderr
    // open, or a caller waiting for the launch's output (`$(acp-spotter launch …)`) waits for the
    // agent's whole life. The agent has its own stdio, the two streams.
    detach_stdio();
    for sig in [Signal::SIGINT, Signal::SIGTERM] {
        // SAFETY: the handler only reads an atomic and calls kill(2).
        let _ = unsafe { signal::signal(sig, SigHandler::Handler(forward_signal)) };
    }

    // After the foreground hands the control connection over, report the pid and listen for
    // `_spotter/stop`, from a thread: the main thread waits for the agent.
    let control_for_thread = control.try_clone();
    std::thread::spawn(move || {
        let mut byte = [0u8; 1];
        // Until the foreground hands over (closing the pipe), its messages come this way.
        loop {
            match handover.read(&mut byte) {
                Ok(1) if byte[0] == HANDOVER_STOP => {
                    stop_agent(pid);
                    return;
                }
                Ok(1) if byte[0] == HANDOVER_INTERRUPT => interrupt_agent(pid),
                Ok(1) => continue,
                _ => break,
            }
        }
        let Ok(mut control) = control_for_thread else {
            return;
        };
        let _ = writeln!(
            control,
            "{}",
            wire::notification(wire::PID, json!({"pid": pid}))
        );
        let Ok(read) = control.try_clone() else {
            return;
        };
        for line in BufReader::new(read).lines().map_while(Result::ok) {
            let method = serde_json::from_str::<Value>(&line)
                .ok()
                .and_then(|m| m.get("method").and_then(Value::as_str).map(str::to_string));
            match method.as_deref() {
                Some(wire::STOP) => {
                    stop_agent(pid);
                    return;
                }
                Some(wire::INTERRUPT) => interrupt_agent(pid),
                _ => {}
            }
        }
    });

    let status = child.wait();
    use std::os::unix::process::ExitStatusExt;
    let (code, signal) = match &status {
        Ok(s) => (s.code(), s.signal()),
        Err(_) => (None, None),
    };
    let mut control = control;
    let _ = writeln!(
        control,
        "{}",
        wire::notification(
            wire::EXIT,
            json!({"pid": pid, "code": code, "signal": signal})
        )
    );
    code.unwrap_or(1)
}

/// Point the keeper's own stdin, stdout and stderr at /dev/null.
fn detach_stdio() {
    if let Ok(null) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/null")
    {
        use std::os::fd::AsRawFd;
        for fd in 0..=2 {
            // SAFETY: dup2 onto the standard descriptors; the old ones are closed by dup2.
            unsafe {
                nix::libc::dup2(null.as_raw_fd(), fd);
            }
        }
    }
}

/// A cancelled plain prompt: SIGINT, then SIGTERM after 5 seconds if the program still runs
/// (SPEC R-SPT-21).
fn interrupt_agent(pid: i32) {
    let pid = Pid::from_raw(pid);
    let _ = signal::kill(pid, Signal::SIGINT);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(5));
        if signal::kill(pid, None).is_ok() {
            let _ = signal::kill(pid, Signal::SIGTERM);
        }
    });
}

/// Start `argv` on a pseudo-terminal and relay its master side over the `stdio` connection
/// (SPEC R-SPT-22): stdout and stderr arrive merged; the `stderr` connection carries nothing.
/// The terminal does not echo, so the prompt's text is not shown back as output; the end of the
/// server's input becomes the terminal's end-of-file.
fn spawn_on_pty(
    argv: &[String],
    stdio: UnixStream,
    stderr: UnixStream,
) -> std::io::Result<std::process::Child> {
    use nix::sys::termios::{LocalFlags, SetArg, tcgetattr, tcsetattr};
    drop(stderr);
    let pty = nix::pty::openpty(None, None).map_err(std::io::Error::from)?;
    let mut attrs = tcgetattr(&pty.slave).map_err(std::io::Error::from)?;
    attrs.local_flags.remove(LocalFlags::ECHO);
    tcsetattr(&pty.slave, SetArg::TCSANOW, &attrs).map_err(std::io::Error::from)?;
    let slave_out = pty.slave.try_clone()?;
    let slave_err = pty.slave.try_clone()?;
    let child = {
        use std::os::unix::process::CommandExt;
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .stdin(Stdio::from(pty.slave))
            .stdout(Stdio::from(slave_out))
            .stderr(Stdio::from(slave_err));
        // SAFETY: setsid and the controlling-terminal ioctl are async-signal-safe.
        unsafe {
            cmd.pre_exec(|| {
                nix::libc::setsid();
                nix::libc::ioctl(0, nix::libc::TIOCSCTTY, 0);
                Ok(())
            });
        }
        cmd.spawn()?
    };
    // The slave's descriptors are the child's now; the keeper keeps none, so the master reads
    // end-of-file (EIO) when the program and its children close it.
    let master_in = std::fs::File::from(pty.master);
    let master_out = master_in.try_clone()?;
    let socket_in = stdio.try_clone()?;
    let socket_out = stdio;
    std::thread::spawn(move || {
        let mut from = master_out;
        let mut to = socket_out;
        let mut buf = [0u8; 8192];
        while let Ok(n) = from.read(&mut buf) {
            if n == 0 || to.write_all(&buf[..n]).is_err() {
                break;
            }
        }
        let _ = to.shutdown(std::net::Shutdown::Write);
    });
    std::thread::spawn(move || {
        let mut from = socket_in;
        let mut to = master_in;
        let mut buf = [0u8; 8192];
        let mut last = b'\n';
        while let Ok(n) = from.read(&mut buf) {
            if n == 0 {
                break;
            }
            last = buf[n - 1];
            if to.write_all(&buf[..n]).is_err() {
                return;
            }
        }
        // End of input: the terminal's end-of-file, twice if a partial line is pending.
        let eof: &[u8] = if last == b'\n' { b"\x04" } else { b"\x04\x04" };
        let _ = to.write_all(eof);
    });
    Ok(child)
}

/// SIGTERM, then SIGKILL after 5 seconds (SPEC R-SPT-4, R-SPT-21).
fn stop_agent(pid: i32) {
    let pid = Pid::from_raw(pid);
    let _ = signal::kill(pid, Signal::SIGTERM);
    std::thread::sleep(Duration::from_secs(5));
    let _ = signal::kill(pid, Signal::SIGKILL);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_secret_named_entries_are_sent() {
        // SAFETY: tests in this module do not read these variables concurrently.
        unsafe {
            std::env::set_var("SPOTTER_TEST_API_KEY", "value-of-the-key");
            std::env::set_var("SPOTTER_TEST_PLAIN", "not secret");
            std::env::set_var("SPOTTER_TEST_NAMED", "named secret");
        }
        let env = secret_env(&["SPOTTER_TEST_NAMED".to_string()]);
        assert_eq!(env["SPOTTER_TEST_API_KEY"], "value-of-the-key");
        assert_eq!(env["SPOTTER_TEST_NAMED"], "named secret");
        assert!(env.get("SPOTTER_TEST_PLAIN").is_none());
    }
}
