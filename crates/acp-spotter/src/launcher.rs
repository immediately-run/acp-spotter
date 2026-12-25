//! The launcher mode's server side: the operator and local sockets, the launch, its two agent
//! streams, and the server's own launch client, which initializes the agent, opens the session
//! and sends the launch's first prompt ([SPT-3](../../../tickets/SPT-3.md); SPEC R-SPT-4,
//! R-SPT-7, R-SPT-27, R-SPT-30, R-SPT-31).
//!
//! The server starts no process: a launcher, running as the agent's user, starts the agent with
//! two connections to the local socket as its stdio, and the server attaches to them.

use std::io::Read;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Mutex, mpsc};
use tokio::time::{Instant, timeout};

use crate::agent::process::AgentProcess;
use crate::config::LauncherConfig;
use crate::journal::{By, Journal, kind as jkind};
use crate::mask::MaskList;
use crate::mux::{MuxHandle, MuxMsg, MuxRegistry};
use crate::subscriber::{OutMsg, Subscriber};
use crate::wire;

/// How long a launch has to bind both agent streams, and a connection to send its first line.
pub const HELLO_WINDOW: Duration = Duration::from_secs(5);
/// The server's own client of the mux: the launch, attributed `local` (SPEC R-SPT-4).
pub const LAUNCH_PEER_ID: &str = "spotter:launch";
/// `drain`'s bound when the operator names none, and the most it may name (SPEC R-SPT-23).
pub const DRAIN_DEFAULT: Duration = Duration::from_secs(5);
pub const DRAIN_MAX: Duration = Duration::from_secs(60);

pub struct Launcher {
    config: Arc<LauncherConfig>,
    registry: Arc<MuxRegistry>,
    state: Mutex<LaunchState>,
    /// The session's journal ([SPT-6](../../../tickets/SPT-6.md)): the launch and the keeper's
    /// reports are recorded here, as claims (SPEC R-SPT-5).
    journal: Journal,
    /// Told once a drain has ended the journal: the server then exits (SPEC R-SPT-23).
    shutdown: tokio::sync::Notify,
    /// Connections open on each socket, for R-SPT-29's caps.
    operator_open: Arc<std::sync::atomic::AtomicUsize>,
    local_open: Arc<std::sync::atomic::AtomicUsize>,
    /// Operator ACP clients open now, and the next one's number (SPT-16).
    operator_clients: Arc<std::sync::atomic::AtomicUsize>,
    operator_seq: std::sync::atomic::AtomicU64,
}

/// Operator connections at once (SPEC R-SPT-29). Requests on it are short; one slot of the four
/// stays free for `drain` once the operator's long-lived ACP connection exists (SPT-16).
pub const OPERATOR_CONNECTIONS_MAX: usize = 4;
/// Local connections in their first-line window at once: a launch, its two streams, and room.
pub const LOCAL_CONNECTIONS_MAX: usize = 16;

#[derive(Default)]
struct LaunchState {
    /// Opened by the operator (`_spotter/expect_launch`), closed by a launch or the operator.
    window_open: bool,
    /// A launch has bound its streams and holds the session (SPEC R-SPT-31).
    session_started: bool,
    pending: Option<Pending>,
    /// The installed session, and its launch's control connection, for `drain`.
    session: Option<(MuxHandle, mpsc::UnboundedSender<String>)>,
    /// A drain has begun: no launch is accepted any more.
    drained: bool,
}

struct Pending {
    id: String,
    pid: i32,
    answered_at: Instant,
    stdio: Option<UnixStream>,
    stderr: Option<UnixStream>,
    control: mpsc::UnboundedSender<String>,
    cwd: String,
    prompt: Option<Vec<Value>>,
    /// The launch's secret-named environment values, for the masking list (SPEC R-SPT-5).
    secrets: Vec<String>,
    /// A plain program, presented as a session by the server (SPEC R-SPT-21).
    plain: bool,
    /// The keeper's exit reports, for a plain session to settle its prompt with.
    exits: Option<mpsc::UnboundedReceiver<Value>>,
}

impl Launcher {
    pub fn new(
        config: Arc<LauncherConfig>,
        registry: Arc<MuxRegistry>,
        journal: Journal,
    ) -> Arc<Self> {
        Arc::new(Self {
            config,
            registry,
            state: Mutex::new(LaunchState::default()),
            journal,
            shutdown: tokio::sync::Notify::new(),
            operator_open: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            local_open: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            operator_clients: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            operator_seq: std::sync::atomic::AtomicU64::new(0),
        })
    }

    fn record(&self, kind: &str, pid: Option<i32>, m: Value) {
        let by = By::launcher(pid);
        if let Err(err) = self.journal.record(kind, None, Some(&by), m, false) {
            tracing::error!(error = %err, "journal write failed");
        }
    }

    /// Bind both sockets and serve them until the process ends.
    pub async fn serve(self: Arc<Self>) -> Result<()> {
        let operator = bind_socket(&self.config.operator_socket())?;
        let local = bind_socket(&self.config.local_socket())?;
        tracing::info!(
            operator = %self.config.operator_socket().display(),
            local = %self.config.local_socket().display(),
            "launcher sockets listening"
        );
        let op = Arc::clone(&self);
        let operator_task = tokio::spawn(async move { op.accept_operator(operator).await });
        let me = Arc::clone(&self);
        let local_task = tokio::spawn(async move { me.accept_local(local).await });
        tokio::select! {
            _ = self.shutdown.notified() => {
                // Let the keeper's stop leave on its control connection before the process ends.
                tokio::time::sleep(Duration::from_millis(200)).await;
                tracing::info!("drained; exiting");
                Ok(())
            }
            r = operator_task => r.context("operator socket task")?,
            r = local_task => r.context("local socket task")?,
        }
    }

    async fn accept_operator(self: Arc<Self>, listener: UnixListener) -> Result<()> {
        loop {
            let (stream, _) = listener.accept().await?;
            let uid = match stream.peer_cred() {
                Ok(cred) => cred.uid(),
                Err(err) => {
                    tracing::warn!(error = %err, "operator connection without credentials; closed");
                    continue;
                }
            };
            if !self.config.is_operator(uid) {
                tracing::warn!(uid, "operator socket: uid not an operator; closed");
                continue;
            }
            let Some(slot) =
                crate::server::Slot::take(&self.operator_open, OPERATOR_CONNECTIONS_MAX)
            else {
                tracing::warn!("operator socket: too many connections; closed");
                continue;
            };
            let me = Arc::clone(&self);
            tokio::spawn(async move {
                let _slot = slot;
                if let Err(err) = me.serve_operator(stream).await {
                    tracing::debug!(error = %err, "operator connection ended");
                }
            });
        }
    }

    /// The operator's requests (SPEC R-SPT-27).
    async fn serve_operator(&self, stream: UnixStream) -> Result<()> {
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read);
        let mut first = true;
        loop {
            let Some(line) = read_line(&mut reader, None).await? else {
                return Ok(());
            };
            // A connection whose first message is not Spotter's own is an ACP client of the
            // session, as the operator (SPEC R-SPT-27; [SPT-16](../../../tickets/SPT-16.md)).
            if std::mem::take(&mut first) {
                let method = serde_json::from_slice::<Value>(&line)
                    .ok()
                    .and_then(|v| v.get("method").and_then(Value::as_str).map(str::to_string));
                if method.is_some_and(|m| !m.starts_with("_spotter/")) {
                    return self.serve_operator_client(line, reader, write).await;
                }
            }
            let msg: Value = match serde_json::from_slice(&line) {
                Ok(v) => v,
                Err(_) => bail!("operator sent a line that is not JSON"),
            };
            let id = msg.get("id").cloned().unwrap_or(Value::Null);
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            let reply = match method {
                wire::DRAIN => {
                    let within = match msg.get("params").and_then(|p| p.get("within")) {
                        None | Some(Value::Null) => Some(DRAIN_DEFAULT),
                        Some(v) => v
                            .as_f64()
                            .filter(|s| *s > 0.0 && *s <= DRAIN_MAX.as_secs_f64())
                            .map(Duration::from_secs_f64),
                    };
                    let Some(within) = within else {
                        let reply = wire::error(
                            &id,
                            wire::ERR_INVALID_PARAMS,
                            "within must be seconds, more than 0 and at most 60",
                        );
                        write_line(&mut write, &reply).await?;
                        continue;
                    };
                    let seq = self.drain(within).await;
                    write_line(&mut write, &wire::result(&id, json!({"seq": seq}))).await?;
                    self.shutdown.notify_one();
                    return Ok(());
                }
                wire::EXPECT_LAUNCH => {
                    let mut state = self.state.lock().await;
                    if state.drained {
                        wire::error(&id, wire::ERR_NOT_PERMITTED, "the server is draining")
                    } else if state.session_started {
                        wire::error(
                            &id,
                            wire::ERR_NOT_PERMITTED,
                            "a launch already holds the session",
                        )
                    } else {
                        state.window_open = true;
                        tracing::info!("operator opened the launch window");
                        wire::result(&id, json!({}))
                    }
                }
                wire::CLOSE_LAUNCH => {
                    self.state.lock().await.window_open = false;
                    wire::result(&id, json!({}))
                }
                _ => wire::error(&id, wire::ERR_METHOD_NOT_FOUND, "method not found"),
            };
            write_line(&mut write, &reply).await?;
        }
    }

    /// The operator as an ACP client of the session (SPEC R-SPT-32's operator column): attached
    /// like a person, labelled `operator#<n>`, its lines bounded as a person's frames are.
    async fn serve_operator_client(
        &self,
        first: Vec<u8>,
        mut reader: BufReader<tokio::net::unix::OwnedReadHalf>,
        mut write: OwnedWriteHalf,
    ) -> Result<()> {
        let id = serde_json::from_slice::<Value>(&first)
            .ok()
            .and_then(|v| v.get("id").cloned())
            .unwrap_or(Value::Null);
        // One operator slot stays free for `drain` (SPEC R-SPT-29).
        let Some(_slot) =
            crate::server::Slot::take(&self.operator_clients, OPERATOR_CONNECTIONS_MAX - 1)
        else {
            let reply = wire::error(&id, wire::ERR_BUSY, "too many operator clients");
            return write_line(&mut write, &reply).await;
        };
        let n = self
            .operator_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let peer_id = format!("operator#{n}");
        let authority = Arc::new(crate::authority::Authority {
            class: crate::authority::AuthorClass::Operator,
            sub: "operator".to_string(),
            mode: crate::authority::Mode::Steer,
            steer_modes: Arc::new(Vec::new()),
            steer_config_options: Arc::new(Vec::new()),
        });
        let (out_tx, mut out_rx) = crate::subscriber::outbound_channel();
        let subscriber = Subscriber::new(
            peer_id.clone(),
            Some("operator".to_string()),
            Some("operator".to_string()),
            false,
            out_tx,
        )
        .with_authority(authority);
        let handle = match self.registry.attach(&self.config.mux_id, subscriber).await {
            Ok(h) => h,
            Err(err) => {
                let reply = wire::error(&id, wire::ERR_BUSY, &format!("no session: {err}"));
                return write_line(&mut write, &reply).await;
            }
        };
        tracing::info!(%peer_id, "operator client attached");
        let writer = tokio::spawn(async move {
            while let Some(msg) = out_rx.recv().await {
                match msg {
                    OutMsg::Frame(bytes) => {
                        let Ok(text) = std::str::from_utf8(&bytes) else {
                            continue;
                        };
                        if write_line(&mut write, text).await.is_err() {
                            return;
                        }
                    }
                    OutMsg::Replay { dir, upto, v2 } => {
                        let Ok(mut journal) = crate::replay::Reader::new(&dir, upto, v2) else {
                            continue;
                        };
                        while let Ok(Some(frame)) = journal.next().await {
                            if write_line(&mut write, &frame.to_string()).await.is_err() {
                                return;
                            }
                        }
                    }
                    OutMsg::Close { .. } => return,
                }
            }
        });
        let mut line = Some(first);
        loop {
            let Some(bytes) = line.take() else {
                match read_client_line(&mut reader).await {
                    Ok(Some(next)) => {
                        line = Some(next);
                        continue;
                    }
                    Ok(None) => break,
                    Err(err) => {
                        tracing::warn!(%peer_id, error = %err, "operator client line refused; closing");
                        break;
                    }
                }
            };
            let msg = MuxMsg::InboundFromSubscriber {
                peer_id: peer_id.clone(),
                bytes,
            };
            if handle.tx.send(msg).await.is_err() {
                break;
            }
        }
        let _ = handle
            .tx
            .send(MuxMsg::Detach {
                peer_id: peer_id.clone(),
            })
            .await;
        writer.abort();
        Ok(())
    }

    /// Drain the session within `within` (SPEC R-SPT-23): the mux refuses new input, answers
    /// pending permission requests `cancelled` and cancels the prompt in flight, then ends the
    /// journal; the keeper is asked to stop the agent. Returns the journal's last sequence number,
    /// once `spotter.end` is written.
    async fn drain(&self, within: Duration) -> u64 {
        let started = Instant::now();
        let session = {
            let mut state = self.state.lock().await;
            state.drained = true;
            state.window_open = false;
            state.session.clone()
        };
        tracing::info!(?within, "drain requested");
        if let Some((mux, control)) = session {
            // The mux ends the session a little before the bound, so the reply makes it.
            let margin = (within / 4).min(Duration::from_millis(500));
            let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
            let msg = MuxMsg::Drain {
                deadline: started + within - margin,
                ack: ack_tx,
            };
            let left = within.saturating_sub(started.elapsed());
            if let Ok(Ok(())) = timeout(left, mux.tx.send(msg)).await {
                let left = within.saturating_sub(started.elapsed());
                if timeout(left, ack_rx).await.is_err() {
                    tracing::warn!("the session did not drain in time; ending the journal here");
                }
            }
            let _ = control.send(wire::notification(wire::STOP, json!({})));
        }
        // Whatever happened above, the journal ends here at the latest.
        if !self.journal.ended()
            && let Err(err) =
                self.journal
                    .record(jkind::END, None, None, json!({"reason": "drained"}), true)
        {
            tracing::error!(error = %err, "could not end the journal");
        }
        self.journal.seq()
    }

    async fn accept_local(self: Arc<Self>, listener: UnixListener) -> Result<()> {
        loop {
            let (stream, _) = listener.accept().await?;
            let cred = match stream.peer_cred() {
                Ok(cred) => cred,
                Err(err) => {
                    tracing::warn!(error = %err, "local connection without credentials; closed");
                    continue;
                }
            };
            if cred.uid() != self.config.agent_uid {
                tracing::warn!(
                    uid = cred.uid(),
                    "local socket: uid is not the agent's; closed"
                );
                continue;
            }
            let Some(pid) = cred.pid() else {
                tracing::warn!("local connection without a pid; closed");
                continue;
            };
            // Counted until its first line is answered (a launch, a hello): a peer holding the
            // window holds a slot (SPEC R-SPT-29).
            let Some(slot) = crate::server::Slot::take(&self.local_open, LOCAL_CONNECTIONS_MAX)
            else {
                tracing::warn!("local socket: too many connections; closed");
                continue;
            };
            let me = Arc::clone(&self);
            tokio::spawn(async move {
                let _slot = slot;
                if let Err(err) = me.serve_local(stream, pid).await {
                    tracing::warn!(error = %err, pid, "local connection refused");
                }
            });
        }
    }

    /// A local connection's first line decides what it is: a launch's control connection, or one
    /// of its agent streams (SPEC R-SPT-27).
    async fn serve_local(self: Arc<Self>, stream: UnixStream, pid: i32) -> Result<()> {
        let mut reader = BufReader::new(stream);
        let Some(line) = read_line(&mut reader, Some(HELLO_WINDOW)).await? else {
            return Ok(());
        };
        // Nothing may follow the first line until the server answers it: what the client sent
        // after it would otherwise be lost, or reach the agent.
        if !reader.buffer().is_empty() {
            bail!("bytes after the first line, before the server answered");
        }
        let stream = reader.into_inner();
        let msg: Value = serde_json::from_slice(&line).context("first line is not JSON")?;
        match msg.get("method").and_then(Value::as_str) {
            Some(wire::LAUNCH) => self.handle_launch(stream, pid, msg).await,
            Some(wire::HELLO) => self.handle_hello(stream, pid, msg).await,
            _ => bail!("first line is neither a launch nor a hello"),
        }
    }

    async fn handle_launch(
        self: Arc<Self>,
        stream: UnixStream,
        pid: i32,
        msg: Value,
    ) -> Result<()> {
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        let (read, mut write) = stream.into_split();
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let parsed = match parse_launch(&params) {
            Ok(p) => p,
            Err(reason) => {
                write_line(
                    &mut write,
                    &wire::error(&id, wire::ERR_INVALID_LAUNCH, &reason),
                )
                .await?;
                bail!("invalid launch: {reason}");
            }
        };
        let launch_id = random_hex(16)?;
        let (control_tx, control_rx) = mpsc::unbounded_channel::<String>();
        let (exit_tx, exit_rx) = mpsc::unbounded_channel::<Value>();
        {
            let mut state = self.state.lock().await;
            let refusal = if state.session_started || state.pending.is_some() {
                Some((wire::ERR_BUSY, "a launch already holds the session"))
            } else if !state.window_open {
                Some((
                    wire::ERR_NOT_PERMITTED,
                    "the operator has not opened the launch window",
                ))
            } else {
                None
            };
            if let Some((code, reason)) = refusal {
                drop(state);
                write_line(&mut write, &wire::error(&id, code, reason)).await?;
                bail!("launch refused: {reason}");
            }
            state.window_open = false;
            state.pending = Some(Pending {
                id: launch_id.clone(),
                pid,
                answered_at: Instant::now(),
                stdio: None,
                stderr: None,
                control: control_tx,
                cwd: parsed.cwd,
                prompt: parsed.prompt,
                secrets: parsed.secrets,
                plain: parsed.plain,
                exits: Some(exit_rx),
            });
        }
        write_line(
            &mut write,
            &wire::result(
                &id,
                json!({"launchId": launch_id, "muxId": self.config.mux_id}),
            ),
        )
        .await?;
        tracing::info!(pid, argv = ?parsed.argv, "launch accepted; waiting for its streams");
        self.journal.set_launch(&launch_id);
        self.record(
            jkind::LAUNCH,
            Some(pid),
            json!({"argv": parsed.argv, "cwd": parsed.cwd_for_record, "claimed": true}),
        );

        // The control connection: the server's lines out; the keeper's reports in.
        tokio::spawn(write_control(write, control_rx));
        tokio::spawn(read_control(read, self.journal.clone(), pid, exit_tx));

        // A launch that does not bind both streams in time is void.
        let me = Arc::clone(&self);
        tokio::spawn(async move {
            tokio::time::sleep(HELLO_WINDOW).await;
            let mut state = me.state.lock().await;
            if state.pending.as_ref().is_some_and(|p| p.id == launch_id) {
                let pending = state.pending.take().expect("checked above");
                let _ = pending.control.send(wire::notification(
                    wire::FAILED,
                    json!({"reason": "the agent streams were not bound within 5 seconds"}),
                ));
                tracing::warn!("launch void: its streams were not bound in time");
                me.record(
                    jkind::NOTE,
                    Some(pending.pid),
                    json!({"note": "launch void: its streams were not bound in time"}),
                );
            }
        });
        Ok(())
    }

    async fn handle_hello(
        self: Arc<Self>,
        mut stream: UnixStream,
        pid: i32,
        msg: Value,
    ) -> Result<()> {
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let launch_id = params.get("launchId").and_then(Value::as_str).unwrap_or("");
        let which = params.get("stream").and_then(Value::as_str).unwrap_or("");
        let mut state = self.state.lock().await;
        let refusal = match state.pending.as_ref() {
            None => Some("no launch is waiting for its streams"),
            Some(p) if p.id != launch_id => Some("unknown launch id"),
            Some(p) if p.pid != pid => Some("a hello must come from the launching process"),
            Some(p) if p.answered_at.elapsed() > HELLO_WINDOW => Some("the hello came too late"),
            Some(p) if which == wire::STREAM_STDIO && p.stdio.is_some() => {
                Some("stdio already bound")
            }
            Some(p) if which == wire::STREAM_STDERR && p.stderr.is_some() => {
                Some("stderr already bound")
            }
            Some(_) if which != wire::STREAM_STDIO && which != wire::STREAM_STDERR => {
                Some("unknown stream")
            }
            Some(_) => None,
        };
        if let Some(reason) = refusal {
            drop(state);
            let line = wire::notification(wire::REFUSED, json!({"reason": reason}));
            let _ = stream.write_all(format!("{line}\n").as_bytes()).await;
            bail!("hello refused: {reason}");
        }
        let bound = wire::notification(wire::BOUND, json!({"stream": which}));
        stream.write_all(format!("{bound}\n").as_bytes()).await?;
        let pending = state.pending.as_mut().expect("checked above");
        if which == wire::STREAM_STDIO {
            pending.stdio = Some(stream);
        } else {
            pending.stderr = Some(stream);
        }
        if pending.stdio.is_none() || pending.stderr.is_none() {
            return Ok(());
        }
        let pending = state.pending.take().expect("checked above");
        state.session_started = true;
        drop(state);
        self.start_session(pending).await
    }

    /// Both streams are bound: install the session and run the server's launch client in it.
    async fn start_session(self: Arc<Self>, mut pending: Pending) -> Result<()> {
        let control = pending.control.clone();
        let plain = pending.plain.then(|| {
            let start = control.clone();
            let interrupt = control.clone();
            crate::mux::PlainSpec {
                session_id: format!("plain-{}", pending.id),
                start: Arc::new(move || {
                    let _ = start.send(wire::notification(wire::START, json!({})));
                }),
                interrupt: Arc::new(move || {
                    let _ = interrupt.send(wire::notification(wire::INTERRUPT, json!({})));
                }),
            }
        });
        let exits = pending.exits.take();
        let agent = AgentProcess::launched(
            pending.stdio.expect("bound"),
            pending.stderr.expect("bound"),
            // The keeper is told to stop by the launch client, when its ordered channel reports
            // the session closed, so a settled prompt always reaches the launcher before the stop
            // does. Asking from here, the actor's shutdown, could overtake the settlement.
            Box::new(|| {}),
            plain.is_some(),
        );
        let (out_tx, out_rx) = crate::subscriber::outbound_channel();
        let subscriber = Subscriber::new(
            LAUNCH_PEER_ID.to_string(),
            Some("launch".to_string()),
            Some("local".to_string()),
            true,
            out_tx,
        );
        // The masking list: the configuration's, and the launch's secret-named values; nothing
        // else adds to it (SPEC R-SPT-14). Bounded as the configuration is.
        let mut literals = self.config.masking.literals.clone();
        literals.extend(
            pending
                .secrets
                .iter()
                .filter(|v| v.len() <= crate::config::MASK_LITERAL_MAX_BYTES)
                .cloned(),
        );
        literals.truncate(crate::config::MASK_LITERALS_MAX);
        // A plain program speaks no ACP; an agent is asked for v2 only where it is allowed.
        let acp_v2 = self.config.acp_v2 && plain.is_none();
        if acp_v2 {
            // ACP v2's terminal output is bytes ([SPT-11](../../../tickets/SPT-11.md)).
            literals.extend(crate::mask::byte_views(&literals));
        }
        let mask = Arc::new(MaskList::new(
            &literals,
            &self.config.masking.bearer_prefixes,
        ));
        self.journal.set_mask(Arc::clone(&mask));
        let handle = match self
            .registry
            .install_launched(crate::mux::registry::Launched {
                agent,
                subscriber,
                agent_cwd: pending.cwd.clone(),
                mask,
                journal: Some(self.journal.clone()),
                permissions: crate::mux::PermissionPolicy {
                    view_only: self.config.view_only,
                    wait: Duration::from_secs(self.config.permission_wait_s),
                },
                plain: plain.clone(),
                acp_v2,
            })
            .await
        {
            Ok(h) => h,
            Err(err) => {
                let _ = control.send(wire::notification(
                    wire::FAILED,
                    json!({"reason": err.to_string()}),
                ));
                bail!("could not install the session: {err}");
            }
        };
        self.state.lock().await.session = Some((handle.clone(), control.clone()));
        // A plain session settles its prompt with the program's exit, as the keeper reports it.
        if plain.is_some()
            && let Some(mut exits) = exits
        {
            let tx = handle.tx.clone();
            tokio::spawn(async move {
                while let Some(exit) = exits.recv().await {
                    if tx.send(MuxMsg::PlainExit(exit)).await.is_err() {
                        return;
                    }
                }
            });
        }
        tokio::spawn(run_launch_client(
            handle,
            out_rx,
            control,
            pending.cwd,
            pending.prompt,
            acp_v2,
        ));
        Ok(())
    }
}

struct ParsedLaunch {
    plain: bool,
    argv: Vec<String>,
    cwd: String,
    cwd_for_record: String,
    prompt: Option<Vec<Value>>,
    secrets: Vec<String>,
}

fn parse_launch(params: &Value) -> Result<ParsedLaunch, String> {
    let argv: Vec<String> = params
        .get("argv")
        .and_then(Value::as_array)
        .ok_or("argv is missing")?
        .iter()
        .map(|v| {
            v.as_str()
                .map(str::to_string)
                .ok_or("argv holds a non-string")
        })
        .collect::<Result<_, _>>()?;
    if argv.is_empty() {
        return Err("argv is empty".into());
    }
    let cwd = params
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|c| c.starts_with('/'))
        .ok_or("cwd must be an absolute path")?
        .to_string();
    let secrets: Vec<String> = match params.get("env") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Object(m)) if m.values().all(Value::is_string) => m
            .values()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        Some(_) => return Err("env must map names to strings".into()),
    };
    let prompt = match params.get("prompt") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(vec![json!({"type": "text", "text": text})]),
        Some(Value::Array(blocks)) => Some(blocks.clone()),
        Some(_) => return Err("prompt must be text or an array of content blocks".into()),
    };
    Ok(ParsedLaunch {
        plain: params
            .get("plain")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        argv,
        cwd_for_record: cwd.clone(),
        cwd,
        prompt,
        secrets,
    })
}

/// The server's own ACP client of the launched agent (SPEC R-SPT-30): `initialize` advertising
/// nothing the server does not route, `session/new` in the launch's cwd, then the launch's first
/// prompt, whose message text is streamed back to the launcher (SPEC R-SPT-4, R-SPT-6).
async fn run_launch_client(
    handle: MuxHandle,
    mut out_rx: crate::subscriber::OutboundRx,
    control: mpsc::UnboundedSender<String>,
    cwd: String,
    prompt: Option<Vec<Value>>,
    acp_v2: bool,
) {
    // A launch that cannot open its session ends it: the launcher hears why, then its keeper is
    // told to stop the agent.
    let fail = |reason: String| {
        tracing::warn!(%reason, "launch client failed");
        let _ = control.send(wire::notification(wire::FAILED, json!({"reason": reason})));
        let _ = control.send(wire::notification(wire::STOP, json!({})));
    };
    let send = |line: String| {
        let handle = handle.clone();
        async move {
            handle
                .tx
                .send(MuxMsg::InboundFromSubscriber {
                    peer_id: LAUNCH_PEER_ID.to_string(),
                    bytes: line.into_bytes(),
                })
                .await
                .is_ok()
        }
    };

    let mut params = json!({
        "protocolVersion": 1,
        "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false},
        "clientInfo": {"name": "acp-spotter", "version": env!("CARGO_PKG_VERSION")},
    });
    if acp_v2 {
        // The newest version first, in its own shape; an agent that knows only v1 answers with
        // it and reads the v1 members, which a v2 agent ignores (SPEC R-SPT-25).
        params["protocolVersion"] = json!(crate::acp_v2::VERSION);
        params["capabilities"] = json!({});
        params["info"] = params["clientInfo"].clone();
    }
    if !send(wire::request(1, "initialize", params)).await {
        return fail("the session ended before initialize".into());
    }
    let v2 = match await_response(&mut out_rx, 1, None).await {
        Err(reason) => return fail(format!("initialize: {reason}")),
        Ok(_) if !acp_v2 => false,
        Ok(answer) => match answer["protocolVersion"].as_u64() {
            Some(1) => false,
            Some(crate::acp_v2::VERSION) => true,
            _ => {
                return fail(format!(
                    "initialize: the agent chose ACP version {}, not 1 or 2",
                    answer["protocolVersion"]
                ));
            }
        },
    };
    if !send(wire::request(
        2,
        "session/new",
        json!({"cwd": cwd, "mcpServers": []}),
    ))
    .await
    {
        return fail("the session ended before session/new".into());
    }
    let session_id = match await_response(&mut out_rx, 2, None).await {
        Ok(result) => match result.get("sessionId").and_then(Value::as_str) {
            Some(id) => id.to_string(),
            None => return fail("session/new answered without a sessionId".into()),
        },
        Err(reason) => return fail(format!("session/new: {reason}")),
    };
    tracing::info!(%session_id, "launched agent's session is open");

    if let Some(prompt) = prompt {
        let line = wire::request(
            3,
            "session/prompt",
            json!({"sessionId": session_id, "prompt": prompt}),
        );
        if !send(line).await {
            return fail("the session ended before the first prompt".into());
        }
        let settled = if v2 {
            await_v2_turn(&mut out_rx, 3, session_id, &control).await
        } else {
            await_response(&mut out_rx, 3, Some(&control)).await
        };
        match settled {
            Ok(result) => {
                let stop = result
                    .get("stopReason")
                    .and_then(Value::as_str)
                    .unwrap_or("end_turn")
                    .to_string();
                let tool_exit = result
                    .get("_meta")
                    .and_then(|m| m.get("spotter"))
                    .and_then(|s| s.get("exit"))
                    .and_then(Value::as_i64);
                let _ = control.send(wire::notification(
                    wire::SETTLED,
                    json!({"stopReason": stop, "exit": tool_exit}),
                ));
            }
            Err(reason) => return fail(format!("first prompt: {reason}")),
        }
    } else {
        let _ = control.send(wire::notification(
            wire::SETTLED,
            json!({"stopReason": null}),
        ));
    }
    // The launch client stays attached for the session's life, so the session has no idle
    // timeout (SPEC R-SPT-24); what it receives from here on is not its to act on.
    // The session ends with a close (or the channel's end); everything before it has been passed
    // on, so the keeper is told to stop only now (SPEC R-SPT-4).
    while let Some(msg) = out_rx.recv().await {
        if matches!(msg, OutMsg::Close { .. }) {
            break;
        }
    }
    let _ = control.send(wire::notification(wire::STOP, json!({})));
}

/// Wait for the response to request `id`, streaming agent message text to `output` meanwhile.
async fn await_response(
    out_rx: &mut crate::subscriber::OutboundRx,
    id: u64,
    output: Option<&mpsc::UnboundedSender<String>>,
) -> Result<Value, String> {
    while let Some(msg) = out_rx.recv().await {
        let bytes = match msg {
            OutMsg::Frame(bytes) => bytes,
            OutMsg::Replay { .. } => continue,
            OutMsg::Close { .. } => return Err("the session closed".into()),
        };
        let Ok(frame) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        if frame.get("id").and_then(Value::as_u64) == Some(id) && frame.get("method").is_none() {
            if let Some(err) = frame.get("error") {
                return Err(err.to_string());
            }
            return Ok(frame.get("result").cloned().unwrap_or(Value::Null));
        }
        if let Some(output) = output
            && frame.get("method").and_then(Value::as_str) == Some("session/update")
        {
            let update = &frame["params"]["update"];
            if update.get("sessionUpdate").and_then(Value::as_str) == Some("agent_message_chunk")
                && let Some(text) = update["content"].get("text").and_then(Value::as_str)
            {
                let _ = output.send(wire::notification(wire::OUTPUT, json!({"text": text})));
            }
        }
    }
    Err("the session ended".into())
}

/// Under ACP v2 a prompt's answer says only that it was inserted: wait for the end of the work it
/// started, streaming the session's message text to `output` meanwhile. The result is shaped as
/// v1's, `{"stopReason": …}`.
async fn await_v2_turn(
    out_rx: &mut crate::subscriber::OutboundRx,
    id: u64,
    session: String,
    output: &mpsc::UnboundedSender<String>,
) -> Result<Value, String> {
    let mut turn = V2Turn::new(id, session);
    while let Some(msg) = out_rx.recv().await {
        let bytes = match msg {
            OutMsg::Frame(bytes) => bytes,
            OutMsg::Replay { .. } => continue,
            OutMsg::Close { .. } => return Err("the session closed".into()),
        };
        let Ok(frame) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        if let Some(text) = turn.text_of(&frame).filter(|text| !text.is_empty()) {
            let _ = output.send(wire::notification(wire::OUTPUT, json!({"text": text})));
        }
        if let Some(stop) = turn.end_of(&frame)? {
            return Ok(json!({"stopReason": stop}));
        }
    }
    Err("the session ended".into())
}

/// The first prompt under ACP v2, from its request to the end of the work it started. The
/// answer, the inserted message and the session's states may arrive in any order, so an `idle`
/// ends this prompt's work only if the prompt is known to have been inserted before it.
struct V2Turn {
    id: u64,
    session: String,
    inserted: bool,
    /// Work has been reported since the last `idle`.
    working: bool,
    /// The last `idle`'s stop reason, until work is reported again: a repeated `idle` may carry
    /// it, and ends nothing.
    stopped: Option<String>,
    /// User messages seen while the answer is awaited, and how the work of those that ended did.
    seen: Vec<String>,
    ended: std::collections::HashMap<String, String>,
    /// How much text was printed of each message, and its hash: a later whole update may repeat
    /// or extend it.
    printed: std::collections::HashMap<String, (usize, Sha256)>,
}

impl V2Turn {
    fn new(id: u64, session: String) -> Self {
        Self {
            id,
            session,
            inserted: false,
            working: false,
            stopped: None,
            seen: Vec::new(),
            ended: Default::default(),
            printed: Default::default(),
        }
    }

    /// The session's own update a frame carries: a child's messages are not the launch's output.
    fn update<'a>(&self, frame: &'a Value) -> Option<&'a Value> {
        (frame["method"] == "session/update" && frame["params"]["sessionId"] == *self.session)
            .then(|| &frame["params"]["update"])
    }

    /// The text to print for a frame: a chunk's, or what a whole message adds to its chunks. A
    /// message rewritten after it was printed cannot be taken back, and prints nothing more.
    fn text_of(&mut self, frame: &Value) -> Option<String> {
        let update = self.update(frame)?;
        let message = update["messageId"].as_str()?;
        let text = match update["sessionUpdate"].as_str()? {
            "agent_message_chunk" => update["content"]["text"].as_str()?.to_string(),
            "agent_message" => {
                let whole: String = update["content"]
                    .as_array()?
                    .iter()
                    .filter_map(|block| block["text"].as_str())
                    .collect();
                match self.printed.get(message) {
                    None => whole,
                    Some((len, hash)) => {
                        let (before, added) = whole.split_at_checked(*len)?;
                        if Sha256::digest(before) != hash.clone().finalize() {
                            return None;
                        }
                        added.to_string()
                    }
                }
            }
            _ => return None,
        };
        let (len, hash) = self.printed.entry(message.to_string()).or_default();
        *len += text.len();
        hash.update(&text);
        Some(text)
    }

    /// The stop reason, once a frame shows the prompt's work has ended.
    fn end_of(&mut self, frame: &Value) -> Result<Option<String>, String> {
        if frame["id"] == self.id && frame.get("method").is_none() {
            if let Some(err) = frame.get("error") {
                // Cancelled before it was inserted, which the session outlives, as v1's
                // `cancelled` answer does.
                if err["code"] == crate::acp_v2::ERR_CANCELLED {
                    return Ok(Some("cancelled".into()));
                }
                return Err(err.to_string());
            }
            let message = frame["result"]["messageId"]
                .as_str()
                .ok_or("answered without a messageId")?;
            self.inserted = true;
            return Ok(self.ended.remove(message));
        }
        let Some(update) = self.update(frame) else {
            return Ok(None);
        };
        match update["sessionUpdate"].as_str() {
            Some("user_message" | "user_message_chunk") if !self.inserted => {
                if let Some(message) = update["messageId"].as_str()
                    && !self.seen.iter().any(|seen| seen == message)
                {
                    self.seen.push(message.to_string());
                }
            }
            Some("state_update") if update["state"] == "idle" => {
                let stop = update["stopReason"].as_str();
                // An idle that neither follows work nor says why it stopped, or that says what
                // the one before it said, is a snapshot.
                let news = stop.is_some() && stop != self.stopped.as_deref();
                if std::mem::take(&mut self.working) || news {
                    // Without a reason nobody can say it went well: exit status 1 (R-SPT-6).
                    self.stopped = stop.map(str::to_string);
                    let stop = stop.unwrap_or("unknown").to_string();
                    if self.inserted {
                        return Ok(Some(stop));
                    }
                    for message in self.seen.drain(..) {
                        self.ended.insert(message, stop.clone());
                    }
                }
            }
            Some("state_update") => {
                self.working = true;
                self.stopped = None;
            }
            _ => {}
        }
        Ok(None)
    }
}

async fn write_control(mut write: OwnedWriteHalf, mut rx: mpsc::UnboundedReceiver<String>) {
    while let Some(line) = rx.recv().await {
        if write_line(&mut write, &line).await.is_err() {
            return;
        }
    }
}

/// The keeper's reports: claims, recorded as such (SPEC R-SPT-5).
async fn read_control(
    read: tokio::net::unix::OwnedReadHalf,
    journal: Journal,
    pid: i32,
    exits: mpsc::UnboundedSender<Value>,
) {
    let by = By::keeper(pid);
    let mut reader = BufReader::new(read);
    loop {
        match read_line(&mut reader, None).await {
            Ok(Some(line)) => {
                let Ok(msg) = serde_json::from_slice::<Value>(&line) else {
                    continue;
                };
                let (kind, what) = match msg.get("method").and_then(Value::as_str) {
                    Some(wire::PID) => {
                        (jkind::NOTE, "the keeper reports the agent's pid (claimed)")
                    }
                    Some(wire::EXIT) => (
                        jkind::AGENT_EXIT,
                        "the keeper reports the agent's exit (claimed)",
                    ),
                    _ => {
                        tracing::debug!("unexpected line on the control connection");
                        continue;
                    }
                };
                tracing::info!(params = %msg["params"], "{what}");
                if kind == jkind::AGENT_EXIT {
                    let _ = exits.send(msg["params"].clone());
                }
                let mut m = msg["params"].clone();
                m["claimed"] = json!(true);
                if let Err(err) = journal.record(kind, None, Some(&by), m, false) {
                    tracing::debug!(error = %err, "keeper report not journalled");
                }
            }
            _ => return,
        }
    }
}

/// One line, at most `wire::FIRST_LINE_MAX` bytes, within `deadline` if given. `None` at EOF.
async fn read_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    deadline: Option<Duration>,
) -> Result<Option<Vec<u8>>> {
    let mut buf = Vec::new();
    let mut limited = (&mut *reader).take(wire::FIRST_LINE_MAX as u64 + 1);
    let read = limited.read_until(b'\n', &mut buf);
    let n = match deadline {
        Some(d) => timeout(d, read)
            .await
            .context("no line within the window")??,
        None => read.await?,
    };
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > wire::FIRST_LINE_MAX {
        bail!("a line over {} bytes", wire::FIRST_LINE_MAX);
    }
    if buf.ends_with(b"\n") {
        buf.pop();
    } else {
        bail!("a line with no newline");
    }
    Ok(Some(buf))
}

/// One line from an ACP client on a socket, at most a client frame's bound (SPEC R-SPT-29).
async fn read_client_line<R: AsyncBufRead + Unpin>(reader: &mut R) -> Result<Option<Vec<u8>>> {
    let mut buf = Vec::new();
    let max = crate::server::CLIENT_FRAME_MAX;
    let n = (&mut *reader)
        .take(max as u64 + 1)
        .read_until(b'\n', &mut buf)
        .await?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > max {
        bail!("a line over {max} bytes");
    }
    if buf.ends_with(b"\n") {
        buf.pop();
    }
    Ok(Some(buf))
}

async fn write_line(write: &mut OwnedWriteHalf, line: &str) -> Result<()> {
    write.write_all(line.as_bytes()).await?;
    write.write_all(b"\n").await?;
    Ok(())
}

/// Bind a socket in the runtime directory, replacing a stale socket file (never another kind of
/// file), at mode 0660: the directory's group decides who else may connect (SPEC R-SPT-7).
fn bind_socket(path: &Path) -> Result<UnixListener> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if !meta.file_type().is_socket() {
            bail!("{} exists and is not a socket", path.display());
        }
        std::fs::remove_file(path).with_context(|| format!("remove stale {}", path.display()))?;
    }
    let listener = UnixListener::bind(path).with_context(|| format!("bind {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660))?;
    Ok(listener)
}

fn random_hex(bytes: usize) -> Result<String> {
    let mut buf = vec![0u8; bytes];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .context("read /dev/urandom")?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(session: &str, update: Value) -> Value {
        crate::acp_v2::session_update(session, update)
    }

    fn state(state: &str, stop: Option<&str>) -> Value {
        update(
            "s",
            json!({"sessionUpdate": "state_update", "state": state, "stopReason": stop}),
        )
    }

    fn end(frames: &[Value]) -> Option<String> {
        let mut turn = V2Turn::new(3, "s".into());
        frames.iter().find_map(|f| turn.end_of(f).unwrap())
    }

    /// ACP v2 fixes no order between a prompt's answer, the inserted message and the states.
    #[test]
    fn a_v2_turn_ends_with_its_own_work_in_any_order() {
        let answer = json!({"jsonrpc": "2.0", "id": 3, "result": {"messageId": "m"}});
        let message = update(
            "s",
            json!({"sessionUpdate": "user_message", "messageId": "m"}),
        );
        let (run, done) = (state("running", None), state("idle", Some("end_turn")));
        let refused = state("idle", Some("refusal"));
        let ended = Some("end_turn".to_string());
        for frames in [
            [&answer, &message, &run, &done],
            [&run, &answer, &message, &done],
            [&run, &message, &done, &answer],
            [&message, &run, &done, &answer],
        ] {
            assert_eq!(end(&frames.map(Clone::clone)), ended, "{frames:?}");
        }
        // Work that ended before the prompt was inserted was not this prompt's.
        let held = [&run, &refused, &answer, &message, &run, &done];
        assert_eq!(end(&held.map(Clone::clone)), ended);
        // Nor does an idle that repeats the last one's reason end it.
        let repeated = [&run, &refused, &answer, &refused];
        assert_eq!(end(&repeated.map(Clone::clone)), None);
        let repeated = [&run, &refused, &answer, &refused, &run, &refused];
        assert_eq!(end(&repeated.map(Clone::clone)).as_deref(), Some("refusal"));
        // A prompt cancelled before it was inserted ends as v1's does; another error fails.
        let failed =
            |code: i64| json!({"jsonrpc": "2.0", "id": 3, "error": {"code": code, "message": "x"}});
        assert_eq!(end(&[failed(-32800)]).as_deref(), Some("cancelled"));
        assert!(V2Turn::new(3, "s".into()).end_of(&failed(-32603)).is_err());
        // An idle snapshot before the work starts, or a child's end, ends nothing.
        let snapshot = state("idle", None);
        let child = update(
            "child",
            json!({"sessionUpdate": "state_update", "state": "idle", "stopReason": "end_turn"}),
        );
        assert_eq!(end(&[answer.clone(), snapshot, child]), None);
        // An unknown state is work; an end without a reason is not called a success.
        let silent = end(&[answer, state("_x", None), state("idle", None)]).unwrap();
        assert_eq!(wire::exit_status(&silent, None), 1);
    }

    #[test]
    fn a_whole_v2_message_prints_only_what_its_chunks_did_not() {
        let mut turn = V2Turn::new(3, "s".into());
        let chunk = |text: &str| {
            update(
                "s",
                json!({"sessionUpdate": "agent_message_chunk", "messageId": "m",
                    "content": {"type": "text", "text": text}}),
            )
        };
        let whole = |text: &str| {
            update(
                "s",
                json!({"sessionUpdate": "agent_message", "messageId": "m",
                    "content": [{"type": "text", "text": text}]}),
            )
        };
        assert_eq!(turn.text_of(&chunk("Hel")).as_deref(), Some("Hel"));
        assert_eq!(turn.text_of(&whole("Hello")).as_deref(), Some("lo"));
        assert_eq!(turn.text_of(&whole("Goodbye")), None);
        assert_eq!(turn.text_of(&whole("Hell")), None);
        assert_eq!(
            turn.text_of(&whole("Hellö")),
            None,
            "cut inside a character"
        );
        assert_eq!(turn.text_of(&whole("Hello you")).as_deref(), Some(" you"));
    }
}
