//! The agent connection: an ACP agent over NDJSON, either a subprocess the mux spawned (acp-mux's
//! spawn mode, for local use) or an agent a launcher started, whose stdio arrives as two Unix
//! sockets ([SPT-3](../../../../tickets/SPT-3.md); SPEC R-SPT-1, R-SPT-4). The mux actor sees
//! one interface either way.

use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use tokio::io::AsyncWrite;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::timeout;

/// Bound on the stdout channel. Each item is one NDJSON line.
const STDOUT_CAPACITY: usize = 1024;
/// Bound on the stderr channel. The pump is *lossy*: if the consumer
/// falls behind (or never drains the receiver — e.g. the transient
/// agent spawned for `/acp/sessions`), new lines are dropped with a
/// debug log rather than backpressured. That keeps the child's OS
/// stderr pipe drained, so a chatty agent can never wedge itself on
/// the mux's internal channel. Stderr is diagnostic-only; JSON-RPC
/// protocol traffic must stay on stdout.
const STDERR_CAPACITY: usize = 1024;

/// What the agent's stdin is written through.
pub type AgentStdin = Box<dyn AsyncWrite + Send + Unpin>;

/// How a launched agent is stopped: the server cannot signal it (SPEC R-SPT-1), so it asks the
/// agent's keeper over the launch's control connection.
pub type StopKeeper = Box<dyn FnOnce() + Send>;

enum Owner {
    /// A subprocess the mux spawned and may kill.
    Spawned(Child),
    /// An agent a launcher started: the server holds its stdio sockets, never the process.
    Launched {
        stdout_closed: Option<tokio::sync::oneshot::Receiver<()>>,
        stop_keeper: Option<StopKeeper>,
    },
}

pub struct AgentProcess {
    owner: Owner,
    stdin: Option<AgentStdin>,
    stdout_rx: Option<mpsc::Receiver<Vec<u8>>>,
    stdout_pump: Option<JoinHandle<()>>,
    stderr_rx: Option<mpsc::Receiver<Vec<u8>>>,
    stderr_pump: Option<JoinHandle<()>>,
}

impl AgentProcess {
    pub async fn spawn(program: &str, args: &[String], env: &[(String, String)]) -> Result<Self> {
        let mut child = Command::new(program)
            .args(args)
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("spawn agent {program:?}"))?;

        let stdin = child.stdin.take().ok_or_else(|| anyhow!("no stdin pipe"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("no stdout pipe"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow!("no stderr pipe"))?;
        let (stdout_tx, stdout_rx) = mpsc::channel(STDOUT_CAPACITY);
        let (stderr_tx, stderr_rx) = mpsc::channel(STDERR_CAPACITY);

        let stdout_pump = tokio::spawn(pump_lines(
            stdout,
            stdout_tx,
            "stdout",
            PumpMode::Blocking,
            false,
        ));
        let stderr_pump = tokio::spawn(pump_lines(
            stderr,
            stderr_tx,
            "stderr",
            PumpMode::Lossy,
            false,
        ));

        Ok(AgentProcess {
            owner: Owner::Spawned(child),
            stdin: Some(Box::new(stdin)),
            stdout_rx: Some(stdout_rx),
            stdout_pump: Some(stdout_pump),
            stderr_rx: Some(stderr_rx),
            stderr_pump: Some(stderr_pump),
        })
    }

    /// An agent a launcher started: `stdio` is its stdin and stdout, `stderr` its stderr, both
    /// already bound to the launch (SPEC R-SPT-4). `stop_keeper` asks its keeper to stop it.
    ///
    /// For a plain program (`plain`, SPEC R-SPT-21) blank lines are kept and stderr is read like
    /// stdout, never dropped: they are the program's output, not an agent's log.
    pub fn launched(
        stdio: UnixStream,
        stderr: UnixStream,
        stop_keeper: StopKeeper,
        plain: bool,
    ) -> Self {
        let (stdout, stdin) = stdio.into_split();
        let (stdout_tx, stdout_rx) = mpsc::channel(STDOUT_CAPACITY);
        let (stderr_tx, stderr_rx) = mpsc::channel(STDERR_CAPACITY);
        let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
        let stdout_pump = tokio::spawn(async move {
            pump_lines(stdout, stdout_tx, "stdout", PumpMode::Blocking, plain).await;
            let _ = closed_tx.send(());
        });
        let stderr_mode = if plain {
            PumpMode::Blocking
        } else {
            PumpMode::Lossy
        };
        let stderr_pump = tokio::spawn(pump_lines(stderr, stderr_tx, "stderr", stderr_mode, plain));
        AgentProcess {
            owner: Owner::Launched {
                stdout_closed: Some(closed_rx),
                stop_keeper: Some(stop_keeper),
            },
            stdin: Some(Box::new(stdin)),
            stdout_rx: Some(stdout_rx),
            stdout_pump: Some(stdout_pump),
            stderr_rx: Some(stderr_rx),
            stderr_pump: Some(stderr_pump),
        }
    }

    /// Take the agent's stdin, to write a plain program's input apart from the session's loop
    /// and close it (SPEC R-SPT-21). The session writes nothing more to the agent after this.
    pub fn take_stdin(&mut self) -> Option<AgentStdin> {
        self.stdin.take()
    }

    /// Take ownership of the stdout NDJSON channel. After this returns,
    /// `recv_line` will yield `None`. Used by the session actor task so it
    /// can own the receiver in its own loop while still calling `send` and
    /// `shutdown` on the AgentProcess handle.
    pub fn take_stdout_rx(&mut self) -> Option<mpsc::Receiver<Vec<u8>>> {
        self.stdout_rx.take()
    }

    /// Take ownership of the stderr line channel. Each item is one
    /// stderr line with the trailing newline stripped. The session
    /// actor consumes these to mirror diagnostics into mux logs.
    pub fn take_stderr_rx(&mut self) -> Option<mpsc::Receiver<Vec<u8>>> {
        self.stderr_rx.take()
    }

    /// Write one NDJSON frame to the agent. Caller passes the payload
    /// without the trailing newline.
    pub async fn send(&mut self, line: &[u8]) -> Result<()> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| anyhow!("agent stdin already closed"))?;
        stdin.write_all(line).await?;
        stdin.write_all(b"\n").await?;
        stdin.flush().await?;
        Ok(())
    }

    /// Receive the next stdout line. Returns `None` once the subprocess
    /// closes its stdout (EOF, pump aborted, or after `take_stdout_rx`).
    pub async fn recv_line(&mut self) -> Option<Vec<u8>> {
        self.stdout_rx.as_mut()?.recv().await
    }

    /// Graceful stop: close stdin, wait up to `wait` for the agent to end, then kill a spawned
    /// child, or ask a launched agent's keeper to stop it.
    pub async fn shutdown(mut self, wait: Duration) -> Result<()> {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.shutdown().await;
        }
        match &mut self.owner {
            Owner::Spawned(child) => match timeout(wait, child.wait()).await {
                Ok(Ok(_status)) => {}
                Ok(Err(err)) => return Err(err.into()),
                Err(_) => {
                    tracing::warn!("agent did not exit within {:?}; sending kill", wait);
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                }
            },
            Owner::Launched {
                stdout_closed,
                stop_keeper,
            } => {
                let closed = match stdout_closed.take() {
                    Some(rx) => timeout(wait, rx).await.is_ok(),
                    None => true,
                };
                if !closed {
                    tracing::warn!("launched agent did not close its stdout within {:?}", wait);
                }
                // Whether or not it closed, the keeper is told to stop it: the server never
                // signals the agent itself.
                if let Some(stop) = stop_keeper.take() {
                    stop();
                }
            }
        }
        if let Some(handle) = self.stdout_pump.take() {
            handle.abort();
        }
        if let Some(handle) = self.stderr_pump.take() {
            handle.abort();
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
enum PumpMode {
    /// Awaited `send`. Backpressures when the channel is full — the
    /// only acceptable mode for stdout (NDJSON protocol: dropping a
    /// line corrupts the stream).
    Blocking,
    /// `try_send` with drop-on-full. Acceptable mode for stderr (line
    /// logs only, no protocol invariant). Keeps the child's OS pipe
    /// drained even when the receiver is undrained, e.g. for a
    /// transient subprocess used by `list_sessions_control_plane`.
    Lossy,
}

/// The longest line the server takes from an agent (SPEC R-SPT-29).
pub const AGENT_LINE_MAX: usize = 8 * 1024 * 1024;
/// What stands for a line over the bound: not JSON, so it is refused and journalled with its
/// length, never its content.
pub const OVERSIZE_PREFIX: &[u8] = b"\0spotter:oversized:";

pub fn oversize_marker(len: usize) -> Vec<u8> {
    let mut m = OVERSIZE_PREFIX.to_vec();
    m.extend_from_slice(len.to_string().as_bytes());
    m
}

/// The length of a discarded line, if `line` is the marker for one.
pub fn oversize_len(line: &[u8]) -> Option<usize> {
    std::str::from_utf8(line.strip_prefix(OVERSIZE_PREFIX)?)
        .ok()?
        .parse()
        .ok()
}

#[derive(Debug, PartialEq, Eq)]
pub enum Line {
    /// The line, its newline included, is in the buffer.
    Whole,
    /// The line was longer than the bound and was read and discarded; its length.
    Over(usize),
}

/// Read one line into `buf`, holding at most `max` bytes of it: a longer line is read through to
/// its newline and discarded, never held. `None` at the end of the stream.
pub async fn read_line_bounded<R>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max: usize,
) -> std::io::Result<Option<Line>>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    use tokio::io::AsyncBufReadExt;
    let mut total = 0usize;
    let mut over = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(match (total, over) {
                (0, _) => None,
                (n, true) => Some(Line::Over(n)),
                (_, false) => Some(Line::Whole),
            });
        }
        let (take, done) = match available.iter().position(|b| *b == b'\n') {
            Some(i) => (i + 1, true),
            None => (available.len(), false),
        };
        if !over {
            if buf.len() + take <= max {
                buf.extend_from_slice(&available[..take]);
            } else {
                over = true;
                buf.clear();
                buf.shrink_to(4096);
            }
        }
        total += take;
        reader.consume(take);
        if done {
            return Ok(Some(if over { Line::Over(total) } else { Line::Whole }));
        }
    }
}

async fn pump_lines<R>(
    reader: R,
    tx: mpsc::Sender<Vec<u8>>,
    stream: &'static str,
    mode: PumpMode,
    keep_empty: bool,
) where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::with_capacity(4096);
    let mut dropped: u64 = 0;
    loop {
        buf.clear();
        match read_line_bounded(&mut reader, &mut buf, AGENT_LINE_MAX).await {
            Ok(None) => break,
            Ok(Some(Line::Over(len))) => {
                // Discarded up to its newline; the actor journals that it was (SPEC R-SPT-29).
                let marker = oversize_marker(len);
                let sent = match mode {
                    PumpMode::Blocking => tx.send(marker).await.is_ok(),
                    PumpMode::Lossy => !matches!(
                        tx.try_send(marker),
                        Err(mpsc::error::TrySendError::Closed(_))
                    ),
                };
                if !sent {
                    break;
                }
            }
            Ok(Some(Line::Whole)) => {
                let mut line = std::mem::take(&mut buf);
                if line.ends_with(b"\n") {
                    line.pop();
                    if line.ends_with(b"\r") {
                        line.pop();
                    }
                }
                if line.is_empty() && !keep_empty {
                    continue;
                }
                match mode {
                    PumpMode::Blocking => {
                        if tx.send(line).await.is_err() {
                            break;
                        }
                    }
                    PumpMode::Lossy => match tx.try_send(line) {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Full(_)) => {
                            dropped = dropped.saturating_add(1);
                            // Throttle the log so a sustained burst doesn't
                            // spam the operator: log on the first drop and
                            // then every 256th drop.
                            if dropped == 1 || dropped.is_multiple_of(256) {
                                tracing::debug!(
                                    %stream,
                                    dropped,
                                    "agent line dropped: receiver not draining fast enough",
                                );
                            }
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => break,
                    },
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, %stream, "agent read error");
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// `cat` echoes stdin to stdout — a deterministic NDJSON loopback.
    #[tokio::test]
    async fn cat_loopback_roundtrip() {
        let mut proc = AgentProcess::spawn("cat", &[], &[])
            .await
            .expect("spawn cat");

        proc.send(br#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#)
            .await
            .unwrap();
        let line = timeout(Duration::from_secs(2), proc.recv_line())
            .await
            .expect("recv timed out")
            .expect("eof before line");
        assert_eq!(line, br#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#);

        proc.send(br#"{"jsonrpc":"2.0","method":"session/update"}"#)
            .await
            .unwrap();
        let line = timeout(Duration::from_secs(2), proc.recv_line())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(line, br#"{"jsonrpc":"2.0","method":"session/update"}"#);

        proc.shutdown(Duration::from_secs(2)).await.unwrap();
    }

    #[tokio::test]
    async fn stderr_burst_does_not_wedge_stdout_when_stderr_undrained() {
        // Regression guard for the deadlock: a transient agent
        // (e.g. spawned by `list_sessions_control_plane`) never drains
        // the stderr receiver. If the pump backpressured on a chatty
        // child, the OS stderr pipe would fill and the child would
        // block, never reading stdin or producing stdout.
        //
        // The shell script bursts way more than STDERR_CAPACITY lines
        // before executing `cat`. With a lossy stderr pump, lines are
        // dropped, the OS pipe stays drained, the child proceeds to
        // `cat`, and our loopback completes.
        let burst = format!(
            "for i in $(seq 1 {}); do echo noise $i >&2; done; exec cat",
            STDERR_CAPACITY * 4,
        );
        let mut proc = AgentProcess::spawn("sh", &["-c".into(), burst], &[])
            .await
            .expect("spawn sh");

        // We intentionally do NOT call take_stderr_rx — leaving the
        // receiver to sit at capacity is the whole point of the test.
        proc.send(b"hello").await.unwrap();
        let line = timeout(Duration::from_secs(5), proc.recv_line())
            .await
            .expect("recv timed out — stderr backpressure wedged stdout")
            .expect("eof before stdout line");
        assert_eq!(line, b"hello");

        proc.shutdown(Duration::from_secs(2)).await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_kills_unresponsive_child() {
        // `sleep 30` never exits on its own within our timeout.
        let proc = AgentProcess::spawn("sleep", &["30".into()], &[])
            .await
            .expect("spawn sleep");
        proc.shutdown(Duration::from_millis(200)).await.unwrap();
    }
}

#[cfg(test)]
mod bounded_tests {
    use super::*;

    /// SPEC R-SPT-29: a line over the bound is discarded up to its newline, never held, and the
    /// next line reads whole.
    #[tokio::test]
    async fn a_line_over_the_bound_is_discarded_to_its_newline() {
        let mut input: Vec<u8> = vec![b'a'; 1000];
        input.push(b'\n');
        input.extend_from_slice(b"{\"ok\":1}\n");
        let mut reader = tokio::io::BufReader::with_capacity(64, &input[..]);
        let mut buf = Vec::new();
        assert_eq!(
            read_line_bounded(&mut reader, &mut buf, 100).await.unwrap(),
            Some(Line::Over(1001))
        );
        assert!(buf.len() <= 100);
        buf.clear();
        assert_eq!(
            read_line_bounded(&mut reader, &mut buf, 100).await.unwrap(),
            Some(Line::Whole)
        );
        assert_eq!(buf, b"{\"ok\":1}\n");
        buf.clear();
        assert_eq!(
            read_line_bounded(&mut reader, &mut buf, 100).await.unwrap(),
            None
        );
        assert_eq!(oversize_len(&oversize_marker(1001)), Some(1001));
    }
}
