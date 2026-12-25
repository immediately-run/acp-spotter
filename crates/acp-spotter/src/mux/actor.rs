//! Per-mux actor: one ACP agent subprocess, N WebSocket subscribers.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until};

use crate::agent::process::AgentProcess;
use crate::attach::{
    self, AttachParams, AttachResult, ConnectedClient, DetachParams, DetachResult, HistoryEntry,
    HistoryPolicy,
};
use crate::authority::{Verdict, judge, strip_spotter_meta};
use crate::cli::{ClientToolMode, ClientToolPolicy, ReplayTurns};
use crate::extension::{
    Disposition, MuxCtx, MuxExtension, NoopExtension, NotifyDisposition, ResolvedBy,
};
use crate::journal::{By, Journal, kind};
use crate::jsonrpc::{
    Id, Incoming, IncomingNotification, IncomingRequest, IncomingResponse, JsonRpcError,
    JsonRpcVersion,
};
use crate::mask::{MaskList, Masker};
use crate::replay_store::{ReplayStore, RoomReplayStore};
use crate::subscriber::{OutMsg, Subscriber};

mod v2;

const MUX_QUEUE_CAPACITY: usize = 256;
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const FIRST_MUX_ID: u64 = 1;
const SESSION_BUSY_ERROR_CODE: i64 = -32001;
/// JSON-RPC's "method not found": what the server answers an agent request it does not route
/// (SPEC R-SPT-28; acp-mux answered `-32000`, which ACP uses for "authentication required").
const METHOD_NOT_ROUTED_ERROR_CODE: i64 = -32601;
const WS_CLOSE_AGENT_DEAD: u16 = 1011;
/// The server is draining (SPEC R-SPT-28).
const WS_CLOSE_DRAINED: u16 = 4503;
const CANCEL_REQUEST_METHOD: &str = "$/cancel_request";
/// Prompts that may wait behind the one in flight, per author and per session (SPEC R-SPT-13).
const QUEUE_PER_AUTHOR: usize = 8;
const QUEUE_PER_SESSION: usize = 32;
const ERR_NOT_PERMITTED_DRAIN: i64 = crate::wire::ERR_NOT_PERMITTED;
/// What a queued prompt's author is told, and what announces an input to the others (R-SPT-8).
const QUEUED_METHOD: &str = "_spotter/queued";
const RESOLVED_METHOD: &str = "_spotter/request_resolved";
const SPOTTER_ATTACH: &str = "_spotter/attach";
const SPOTTER_DETACH: &str = "_spotter/detach";
const INPUT_METHOD: &str = "_spotter/input";
/// JSON-RPC's request-cancelled code, for a waiting prompt its author withdraws.
const REQUEST_CANCELLED: i64 = -32800;

pub enum MuxMsg {
    Attach {
        subscriber: Subscriber,
        ack: oneshot::Sender<Result<(), AttachError>>,
    },
    Detach {
        peer_id: String,
    },
    InboundFromSubscriber {
        peer_id: String,
        bytes: Vec<u8>,
    },
    AgentStdoutLine(Vec<u8>),
    AgentStderrLine(Vec<u8>),
    /// The agent's stderr reached its end; every line before it has been sent.
    AgentStderrEnded,
    AgentDied,
    ExtensionWake(Vec<u8>),
    /// The keeper's report of a plain program's exit (SPEC R-SPT-21).
    PlainExit(Value),
    /// Close one client with a code (a frame over the bound, SPEC R-SPT-29).
    CloseClient {
        peer_id: String,
        code: u16,
        reason: String,
    },
    /// Drain the session (SPEC R-SPT-23): refuse new input, cancel what is pending, and end the
    /// journal by `deadline`. `ack` gets the journal's last sequence number.
    Drain {
        deadline: Instant,
        ack: oneshot::Sender<u64>,
    },
    Snapshot {
        ack: oneshot::Sender<MuxSnapshot>,
    },
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MuxSnapshot {
    pub mux_id: String,
    pub agent_cwd: String,
    pub subscribers: Vec<SubscriberSnapshot>,
    pub pending_request_count: usize,
    pub initialize_cached: bool,
    pub cached_session_id: Option<String>,
    pub canonical_session_id: Option<String>,
    pub prompt_in_flight: Option<u64>,
    pub subprocess_dead: bool,
    pub ttl_pending: bool,
    pub replay_log_len: Option<usize>,
    pub next_mux_id: u64,
    pub pending_agent_request_count: usize,
    pub pending_permission_count: usize,
    #[serde(flatten, skip_serializing_if = "Map::is_empty")]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscriberSnapshot {
    pub peer_id: String,
    pub peer_name: Option<String>,
    pub role: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachError {
    PeerIdInUse,
}

#[derive(Clone)]
pub struct MuxHandle {
    pub tx: mpsc::Sender<MuxMsg>,
}

impl MuxHandle {
    pub fn is_alive(&self) -> bool {
        !self.tx.is_closed()
    }
}

/// How the agent's permission requests are offered and, unanswered, settled (SPEC R-SPT-10,
/// R-SPT-12).
#[derive(Debug, Clone)]
pub struct PermissionPolicy {
    /// Answer every request with the default at once, offering it to no one (a view-only mux).
    pub view_only: bool,
    /// How long a request waits with no eligible client connected before the default answers it.
    pub wait: Duration,
}

impl Default for PermissionPolicy {
    fn default() -> Self {
        Self {
            view_only: false,
            wait: Duration::from_secs(600),
        }
    }
}

/// A plain program the server presents as a session (SPEC R-SPT-21): the session id it makes up,
/// and how it asks the keeper to start the program and to interrupt it.
#[derive(Clone)]
pub struct PlainSpec {
    pub session_id: String,
    pub start: Arc<dyn Fn() + Send + Sync>,
    pub interrupt: Arc<dyn Fn() + Send + Sync>,
}

impl std::fmt::Debug for PlainSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlainSpec")
            .field("session_id", &self.session_id)
            .finish()
    }
}

/// A plain session's progress: one prompt, then the program's output, then its exit.
#[derive(Debug)]
struct PlainState {
    spec: PlainSpec,
    prompted: bool,
    cancelled: bool,
    /// The program's stdout reached end-of-file.
    eof: bool,
    /// Its stderr did too: its output has ended only when both have.
    stderr_eof: bool,
    /// The keeper's report of the program's exit (a claim, SPEC R-SPT-5).
    exit: Option<Value>,
    /// The prompt's text, to write to the program's stdin and close it.
    input: Option<Vec<u8>>,
    close_input: bool,
    /// Since when one of the two ends has been seen without the other.
    half_ended_at: Option<Instant>,
}

/// How long a plain session waits for its program's exit report once its output has ended, or
/// the other way round, before it settles with what it has.
const PLAIN_SETTLE_WAIT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct MuxOptions {
    /// A plain program instead of an ACP agent (SPEC R-SPT-21).
    pub plain: Option<PlainSpec>,
    /// Whether the session speaks ACP v2 if its agent chooses it (SPEC R-SPT-25).
    pub acp_v2: bool,
    /// Who is offered the agent's permission requests, and the default (SPEC R-SPT-12).
    pub permissions: PermissionPolicy,
    /// The journal (SPEC §7): every message in and out, recorded once, in launcher mode.
    pub journal: Option<Journal>,
    /// What is masked before anything leaves (SPEC R-SPT-14; [SPT-5](../../../../tickets/SPT-5.md)).
    pub mask: Arc<MaskList>,
    pub replay_policy: ReplayTurns,
    /// How long a session with no clients lives; `None`, as in launcher mode, for ever
    /// (SPEC R-SPT-24).
    pub mux_ttl: Option<Duration>,
    pub client_tool_policy: ClientToolPolicy,
    pub agent_cwd: String,
    pub replay_store: Option<Arc<ReplayStore>>,
}

#[derive(Debug, Clone)]
pub struct ReplayView<'a> {
    pub seq: u64,
    pub ext_tag: u64,
    pub recorded_at: &'a str,
    pub frame: &'a Bytes,
}

#[derive(Debug, Clone)]
pub(crate) struct ReplayEntry {
    pub(crate) frame: Bytes,
    pub(crate) recorded_at: String,
    pub(crate) seq: u64,
    pub(crate) ext_tag: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HandshakeKind {
    Initialize,
    SessionNew,
    SessionLoad { loaded_session_id: String },
}

#[derive(Debug)]
pub(crate) struct PendingRequest {
    pub(crate) peer_id: String,
    original_id: Id,
    handshake: Option<HandshakeKind>,
    deliver_response: bool,
    /// What the server reads of the answer, under ACP v2.
    v2: Option<v2::Asked>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgentReqState {
    InFlight,
    Consumed,
}

pub struct MuxCore {
    pub(crate) mux_id: String,
    pub(crate) agent_cwd: String,
    pub(crate) subscribers: HashMap<String, Subscriber>,
    next_mux_id: u64,
    pub(crate) pending: HashMap<u64, PendingRequest>,
    initialize_cache: Option<Value>,
    session_new_cache: Option<Value>,
    pub(crate) canonical_session_id: Option<String>,
    pub(crate) replay_log: Option<VecDeque<ReplayEntry>>,
    replay_store: Option<RoomReplayStore>,
    next_replay_seq: u64,
    pub(crate) replay_tag: u64,
    pub(crate) prompt_in_flight: Option<u64>,
    client_tool_policy: ClientToolPolicy,
    masker: Masker,
    /// The session's journal, in launcher mode ([SPT-6](../../../../tickets/SPT-6.md)).
    journal: Option<Journal>,
    agent_pending: HashMap<Id, AgentReqState>,
    pub(crate) pending_permissions: Vec<(Id, Bytes)>,
    pub(crate) agent_outbox: Vec<Vec<u8>>,
    pub(crate) self_tx: mpsc::Sender<MuxMsg>,
    /// Set by `drain`: no client's input is taken any more (SPEC R-SPT-23).
    draining: bool,
    /// Prompts waiting behind the one in flight, in arrival order (SPEC R-SPT-13).
    queue: VecDeque<(String, IncomingRequest)>,
    permissions: PermissionPolicy,
    plain: Option<PlainState>,
    acp_v2: bool,
    /// The session negotiated ACP v2 ([SPT-11](../../../../tickets/SPT-11.md)).
    v2: Option<v2::V2>,
    /// Clients' requests held until the launch has opened the session, where v2 is allowed.
    held: Vec<(String, IncomingRequest)>,
    /// Since when permission requests have been pending with no eligible client connected.
    unattended_since: Option<Instant>,
}

struct Mux {
    core: MuxCore,
    ext: Box<dyn MuxExtension>,
}

impl MuxCore {
    fn new(mux_id: String, options: MuxOptions, self_tx: mpsc::Sender<MuxMsg>) -> Self {
        let (replay_log, replay_store, next_replay_seq) = match options.replay_policy {
            ReplayTurns::Disabled => (None, None, 1),
            ReplayTurns::Unbounded => hydrate_replay_store(&mux_id, options.replay_store.as_ref()),
            ReplayTurns::Bounded(n) => {
                tracing::warn!(
                    bound = n,
                    "--replay-turns N (bounded eviction) accepted but not yet implemented; behaving as unbounded",
                );
                hydrate_replay_store(&mux_id, options.replay_store.as_ref())
            }
        };
        Self {
            mux_id,
            agent_cwd: options.agent_cwd,
            subscribers: HashMap::new(),
            next_mux_id: FIRST_MUX_ID,
            pending: HashMap::new(),
            initialize_cache: None,
            session_new_cache: None,
            canonical_session_id: None,
            replay_log,
            replay_store,
            next_replay_seq,
            replay_tag: 0,
            prompt_in_flight: None,
            client_tool_policy: options.client_tool_policy,
            masker: Masker::new(Arc::clone(&options.mask)),
            journal: options.journal.clone(),
            agent_pending: HashMap::new(),
            pending_permissions: Vec::new(),
            draining: false,
            queue: VecDeque::new(),
            permissions: options.permissions.clone(),
            plain: options.plain.clone().map(|spec| PlainState {
                spec,
                prompted: false,
                cancelled: false,
                eof: false,
                stderr_eof: false,
                exit: None,
                input: None,
                close_input: false,
                half_ended_at: None,
            }),
            acp_v2: options.acp_v2,
            v2: None,
            held: Vec::new(),
            unattended_since: None,
            agent_outbox: Vec::new(),
            self_tx,
        }
    }

    fn attach(
        &mut self,
        ext: &mut dyn MuxExtension,
        subscriber: Subscriber,
    ) -> Result<(), AttachError> {
        if self.subscribers.contains_key(&subscriber.peer_id) {
            return Err(AttachError::PeerIdInUse);
        }
        let suppress_legacy_replay = subscriber.suppress_legacy_replay;
        let mut subscriber = subscriber;
        // In launcher mode the replay is the journal's, streamed by the client's writer up to
        // where the journal stands when it is sent; nothing is held in memory for it (SPEC
        // R-SPT-16). It is sent with the connection's first session answer, not here, and
        // nothing from the session reaches the connection before it ([SPT-21](../../../../tickets/SPT-21.md)).
        if self.journal.is_some() && subscriber.peer_id != crate::launcher::LAUNCH_PEER_ID {
            subscriber.awaiting_session = true;
        }
        let snapshot: Vec<ReplayEntry> = if suppress_legacy_replay || self.journal.is_some() {
            Vec::new()
        } else {
            self.replay_log
                .as_ref()
                .map(|log| log.iter().cloned().collect())
                .unwrap_or_default()
        };
        let peer_id = subscriber.peer_id.clone();
        ext.on_subscriber_attaching(&mut MuxCtx::new(self), &subscriber);
        tracing::info!(
            mux = %self.mux_id,
            %peer_id,
            replay_frames = snapshot.len(),
            suppress_legacy_replay,
            "subscriber joined mux",
        );
        let role = subscriber.role.clone();
        self.subscribers.insert(peer_id.clone(), subscriber);
        let by = self.by_for(Some(&peer_id));
        self.journal(
            kind::CONN_OPEN,
            None,
            by.as_ref(),
            json!({"mode": role}),
            true,
        );
        ext.on_subscriber_attached(&mut MuxCtx::new(self), &peer_id);
        if let Some(outbound) = self
            .subscribers
            .get(&peer_id)
            .map(|sub| sub.outbound.clone())
        {
            for entry in snapshot {
                let Some(frame) = ext.replay_frame(
                    &mut MuxCtx::new(self),
                    ReplayView {
                        seq: entry.seq,
                        ext_tag: entry.ext_tag,
                        recorded_at: entry.recorded_at.as_str(),
                        frame: &entry.frame,
                    },
                ) else {
                    continue;
                };
                if outbound.send(OutMsg::Frame(frame)).is_err() {
                    tracing::debug!(%peer_id, "newcomer dropped during replay");
                    break;
                }
            }
        }
        // A newcomer the table allows to answer is offered the requests still pending (SPEC
        // R-SPT-16, R-SPT-32); in launcher mode, with its first session answer instead.
        self.offer_pending(&peer_id);
        Ok(())
    }

    /// Offer `peer_id` the permission requests still pending, if the table allows it to answer.
    fn offer_pending(&self, peer_id: &str) {
        if let Some(sub) = self.subscribers.get(peer_id)
            && eligible_for_permissions(peer_id, sub)
            && !self.permissions.view_only
        {
            for (_, frame) in &self.pending_permissions {
                let _ = sub.outbound.send(OutMsg::Frame(frame.clone()));
            }
        }
    }

    /// A connection's first session answer, in launcher mode ([SPT-21](../../../../tickets/SPT-21.md);
    /// SPEC R-SPT-16): its replay (unless it asked for none, or `replay` is false because the
    /// answer's own history policy said so), then live fan-out from here on, then the permission
    /// requests still pending that it may answer. Called before the answer for `session/load`
    /// and a full `session/attach` (history first), after it for `session/new` and
    /// `session/resume`. The replay goes up to the journal's last record now, and everything
    /// fanned out later follows it on the same channel, so each record reaches it once.
    fn release(&mut self, peer_id: &str, replay: bool) -> bool {
        let replay = replay
            && self
                .subscribers
                .get(peer_id)
                .is_some_and(|s| !s.suppress_legacy_replay);
        let marker = match (&self.v2, replay) {
            (None, true) => self.replay_marker(),
            (None, false) => None,
            // A v2 client is owed the current state even when it wants no history.
            (Some(_), true) => self.v2_marker(crate::replay_v2::What::History),
            (Some(_), false) => self.v2_marker(crate::replay_v2::What::Current),
        };
        let Some(sub) = self.subscribers.get_mut(peer_id) else {
            return false;
        };
        if !sub.awaiting_session {
            return false;
        }
        sub.awaiting_session = false;
        if let Some(marker) = marker {
            let _ = sub.outbound.send(marker);
        }
        true
    }

    fn detach(&mut self, ext: &mut dyn MuxExtension, peer_id: &str) {
        let by = self.by_for(Some(peer_id));
        if self.subscribers.remove(peer_id).is_some() {
            // An author's waiting prompts go with its connection (SPEC R-SPT-13).
            self.queue.retain(|(author, _)| author != peer_id);
            self.held.retain(|(author, _)| author != peer_id);
            self.withdraw_prompts_of(peer_id);
            self.journal(kind::CONN_CLOSE, None, by.as_ref(), json!({}), true);
            tracing::info!(mux = %self.mux_id, %peer_id, "subscriber detached");
            ext.on_subscriber_detached(&mut MuxCtx::new(self), peer_id);
        }
    }

    fn build_snapshot(&mut self, ext: &dyn MuxExtension, ttl_pending: bool) -> MuxSnapshot {
        let subscribers = self
            .subscribers
            .values()
            .map(|s| SubscriberSnapshot {
                peer_id: s.peer_id.clone(),
                peer_name: s.peer_name.clone(),
                role: s.role.clone(),
            })
            .collect();
        let cached_session_id = self.session_new_cache.as_ref().and_then(|v| {
            v.get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_string)
        });
        let extra = match ext.debug_snapshot(&MuxCtx::new(self)) {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        MuxSnapshot {
            mux_id: self.mux_id.clone(),
            agent_cwd: self.agent_cwd.clone(),
            subscribers,
            pending_request_count: self.pending.len(),
            initialize_cached: self.initialize_cache.is_some(),
            cached_session_id,
            canonical_session_id: self.canonical_session_id.clone(),
            prompt_in_flight: self.prompt_in_flight,
            subprocess_dead: false,
            ttl_pending,
            replay_log_len: self.replay_log.as_ref().map(VecDeque::len),
            next_mux_id: self.next_mux_id,
            pending_agent_request_count: self
                .agent_pending
                .values()
                .filter(|state| matches!(state, AgentReqState::InFlight))
                .count(),
            pending_permission_count: self.pending_permissions.len(),
            extra,
        }
    }

    fn close_all_subscribers(&self, code: u16, reason: &str) {
        for (peer_id, sub) in &self.subscribers {
            let msg = OutMsg::Close {
                code,
                reason: reason.to_string(),
            };
            if sub.outbound.send(msg).is_err() {
                tracing::debug!(%peer_id, "subscriber already gone during close");
            }
        }
    }

    fn handle_inbound(&mut self, ext: &mut dyn MuxExtension, peer_id: &str, bytes: Vec<u8>) {
        let frame = match Incoming::parse(&bytes) {
            Ok(f) => f,
            Err(err) => {
                tracing::warn!(
                    mux = %self.mux_id,
                    %peer_id,
                    error = %err,
                    "invalid JSON-RPC frame from subscriber; dropping",
                );
                return;
            }
        };
        // A draining session takes no input (SPEC R-SPT-23): a request is refused, anything
        // else dropped.
        if self.draining {
            if let Incoming::Request(req) = frame {
                self.send_error_response(
                    peer_id,
                    req.id,
                    crate::wire::ERR_NOT_PERMITTED,
                    "the session is draining",
                );
            }
            return;
        }
        // A governed client's message passes the authority table first, and what goes on is the
        // table's rebuilt message, never the client's bytes ([SPT-4](../../../../tickets/SPT-4.md);
        // SPEC R-SPT-32).
        let authority = self
            .subscribers
            .get(peer_id)
            .and_then(|s| s.authority.clone());
        let governed = authority.is_some();
        if governed && self.hold_until_open(peer_id, &frame) {
            return;
        }
        let (frame, bytes) = match authority {
            None => (frame, bytes),
            Some(who) => match judge(&who, self.v2.is_some(), frame) {
                Verdict::Pass(frame) => {
                    let bytes = frame
                        .to_vec()
                        .expect("a judged message is always serializable");
                    (frame, bytes)
                }
                Verdict::Refuse { id, code, message } => {
                    tracing::info!(mux = %self.mux_id, %peer_id, code, %message, "client request refused");
                    self.send_error_response(peer_id, id, code, &message);
                    return;
                }
                Verdict::Drop(reason) => {
                    tracing::info!(mux = %self.mux_id, %peer_id, reason, "client message dropped");
                    return;
                }
            },
        };
        if governed && self.v2.is_some() && !self.gate_v2(peer_id, &frame) {
            return;
        }
        match frame {
            Incoming::Notification(notif) => {
                self.handle_subscriber_notification(ext, peer_id, notif, bytes)
            }
            Incoming::Response(resp) => {
                self.gate_subscriber_response(ext, peer_id, resp, bytes, governed)
            }
            Incoming::Request(req) => self.translate_outbound_request(ext, peer_id, req),
        };
    }

    fn handle_subscriber_notification(
        &mut self,
        ext: &mut dyn MuxExtension,
        peer_id: &str,
        notif: IncomingNotification,
        bytes: Vec<u8>,
    ) {
        if self.plain.is_some() {
            if notif.method == "session/cancel" {
                self.plain_cancel(peer_id, notif);
            }
            return;
        }
        match notif.method.as_str() {
            CANCEL_REQUEST_METHOD => {
                if let Some(bytes) = self.handle_subscriber_cancel(peer_id, notif) {
                    self.send_to_agent(bytes, Some(peer_id));
                }
            }
            _ => {
                let disposition =
                    ext.on_subscriber_notification(&mut MuxCtx::new(self), peer_id, &notif);
                if matches!(disposition, NotifyDisposition::Passthrough) {
                    self.send_to_agent(bytes, Some(peer_id));
                    // ACP v1 has the client answer its pending permission requests cancelled
                    // when it cancels the turn; the server is that client (SPEC R-SPT-12). Under
                    // v2 the agent says which requests belonged to the cancelled work.
                    if notif.method == "session/cancel" {
                        let session = notif
                            .params
                            .as_ref()
                            .and_then(|p| p.get("sessionId"))
                            .cloned();
                        let of_session: Vec<Id> = self
                            .pending_permissions
                            .iter()
                            .filter(|_| self.v2.is_none())
                            .filter(|(_, b)| {
                                serde_json::from_slice::<Value>(b)
                                    .ok()
                                    .and_then(|v| v["params"].get("sessionId").cloned())
                                    == session
                            })
                            .map(|(id, _)| id.clone())
                            .collect();
                        for id in of_session {
                            self.settle_permission(&id, cancelled_outcome(), "cancelled");
                        }
                        self.announce_input(
                            peer_id,
                            "session/cancel",
                            json!({"params": notif.params}),
                        );
                    }
                }
            }
        }
    }

    fn handle_subscriber_cancel(
        &mut self,
        peer_id: &str,
        notif: IncomingNotification,
    ) -> Option<Vec<u8>> {
        let original_id = match parse_cancel_request_id(notif.params.as_ref()) {
            Some(id) => id,
            None => {
                tracing::debug!(mux = %self.mux_id, %peer_id, "invalid/null cancel id; dropping");
                return None;
            }
        };
        // A waiting prompt is withdrawn by its author (SPEC R-SPT-13).
        if let Some(at) = self
            .queue
            .iter()
            .position(|(author, req)| author == peer_id && req.id == original_id)
        {
            let (_, req) = self.queue.remove(at).expect("found above");
            self.send_error_response(
                peer_id,
                req.id,
                REQUEST_CANCELLED,
                "withdrawn while waiting",
            );
            return None;
        }
        let Some(mux_id) = self.find_pending_mux_id(peer_id, &original_id) else {
            tracing::debug!(
                mux = %self.mux_id,
                %peer_id,
                id = ?original_id,
                "subscriber cancel for unknown id; dropping",
            );
            return None;
        };
        Some(build_cancel_request(Id::Number(mux_id as i64)))
    }

    fn gate_subscriber_response(
        &mut self,
        ext: &mut dyn MuxExtension,
        peer_id: &str,
        resp: IncomingResponse,
        bytes: Vec<u8>,
        governed: bool,
    ) {
        let decision = match self.agent_pending.get_mut(&resp.id) {
            Some(state @ AgentReqState::InFlight) => {
                *state = AgentReqState::Consumed;
                self.pending_permissions.retain(|(id, _)| id != &resp.id);
                Some(true)
            }
            Some(AgentReqState::Consumed) => Some(false),
            None => None,
        };
        match decision {
            Some(true) => {
                tracing::debug!(
                    mux = %self.mux_id,
                    %peer_id,
                    id = ?resp.id,
                    "first reply to agent-initiated request; forwarding to agent",
                );
                ext.on_agent_request_resolved(
                    &mut MuxCtx::new(self),
                    &resp.id,
                    ResolvedBy::Peer(peer_id.to_string()),
                    Some(&resp),
                );
                let by = self.by_for(Some(peer_id));
                self.journal(
                    kind::PERM_RESOLVED,
                    None,
                    by.as_ref(),
                    json!({"id": resp.id, "result": resp.result}),
                    false,
                );
                self.announce_input(
                    peer_id,
                    "session/request_permission",
                    json!({"id": resp.id, "result": resp.result}),
                );
                self.tell_resolved(
                    Some(peer_id),
                    &resp.id,
                    resp.result.as_ref().unwrap_or(&Value::Null),
                    "answered",
                );
                self.send_to_agent(bytes, Some(peer_id));
            }
            Some(false) => {
                tracing::debug!(
                    mux = %self.mux_id,
                    %peer_id,
                    id = ?resp.id,
                    "duplicate reply to agent-initiated request; dropping",
                );
            }
            // A response to no pending agent request: acp-mux forwarded it; a governed client's
            // is dropped (SPEC R-SPT-32: only an answer to a request offered and pending).
            None if governed => {
                tracing::info!(mux = %self.mux_id, %peer_id, id = ?resp.id, "response to no pending agent request; dropped");
            }
            None => self.send_to_agent(bytes, Some(peer_id)),
        }
    }

    fn translate_outbound_request(
        &mut self,
        ext: &mut dyn MuxExtension,
        peer_id: &str,
        mut req: IncomingRequest,
    ) {
        let governed = self
            .subscribers
            .get(peer_id)
            .is_some_and(|s| s.authority.is_some());
        match req.method.as_str() {
            // `_spotter/attach` is Spotter's name for acp-mux's draft `session/attach` (SPEC R-SPT-12).
            attach::METHOD_ATTACH | SPOTTER_ATTACH => {
                let after_message = req.params.as_ref().and_then(|p| p.get("historyPolicy"))
                    == Some(&json!("after_message"));
                if after_message && governed {
                    self.send_error_response(
                        peer_id,
                        req.id,
                        crate::authority::NOT_IN_SCOPE,
                        "historyPolicy after_message is not supported",
                    );
                    return;
                }
                self.handle_attach_request(ext, peer_id, req);
                return;
            }
            attach::METHOD_DETACH | SPOTTER_DETACH => {
                self.handle_detach_request(ext, peer_id, req);
                return;
            }
            // One agent session is shared: a client's load or resume is answered by the server,
            // never forwarded, or it would replay the whole history to everyone (SPEC R-SPT-12).
            "session/load" | "session/resume" if governed => {
                self.answer_load(peer_id, req);
                return;
            }
            "initialize" | "session/new" | "session/prompt" if self.plain.is_some() => {
                self.plain_request(ext, peer_id, req);
                return;
            }
            _ if self.plain.is_some()
                && !matches!(req.method.as_str(), "session/load" | "session/resume") =>
            {
                self.send_error_response(
                    peer_id,
                    req.id,
                    crate::wire::ERR_METHOD_NOT_FOUND,
                    "not offered by a plain session",
                );
                return;
            }
            "initialize" => {
                if let Some(result) = self.initialize_cache.clone() {
                    self.send_result_response(peer_id, req.id, result);
                    return;
                }
            }
            "session/new" => {
                if let Some(result) = self.session_new_cache.clone() {
                    self.send_result_response(peer_id, req.id, result);
                    if self.release(peer_id, true) {
                        self.offer_pending(peer_id);
                    }
                    return;
                }
            }
            _ => {}
        }

        match ext.on_subscriber_request(&mut MuxCtx::new(self), peer_id, &mut req) {
            Disposition::Handled => return,
            Disposition::Reject { code, message } => {
                self.send_error_response(peer_id, req.id, code, &message);
                return;
            }
            Disposition::Forward => {}
        }

        // One prompt in flight; the rest wait in arrival order (SPEC R-SPT-13).
        if req.method == "session/prompt" && self.prompt_in_flight.is_some() {
            let mine = self.queue.iter().filter(|(a, _)| a == peer_id).count();
            if mine >= QUEUE_PER_AUTHOR || self.queue.len() >= QUEUE_PER_SESSION {
                self.send_error_response(
                    peer_id,
                    req.id,
                    SESSION_BUSY_ERROR_CODE,
                    "too many prompts are waiting",
                );
                return;
            }
            let place = self.queue.len() + 1;
            let note = json!({"jsonrpc": "2.0", "method": QUEUED_METHOD,
                "params": {"id": req.id, "place": place}});
            self.send_to(peer_id, Bytes::from(note.to_string()));
            self.queue.push_back((peer_id.to_string(), req));
            return;
        }
        self.forward_request(ext, peer_id, req);
    }

    /// Send a client's request on to the agent, its id rewritten (acp-mux's routing). A prompt is
    /// echoed to the other clients as it goes (SPEC R-SPT-8); a mode or configuration change is
    /// announced to them.
    fn forward_request(
        &mut self,
        ext: &mut dyn MuxExtension,
        peer_id: &str,
        mut req: IncomingRequest,
    ) {
        if req.method == "initialize" {
            sanitize_initialize_client_capabilities(&mut req);
        }

        let mux_id = self.next_mux_id;
        self.next_mux_id = self.next_mux_id.saturating_add(1);
        let original_id = std::mem::replace(&mut req.id, Id::Number(mux_id as i64));
        let handshake = handshake_kind(&req);
        let is_prompt = req.method == "session/prompt";
        let asked = self.asked(peer_id, &req.method);
        ext.on_request_translating(&mut MuxCtx::new(self), peer_id, mux_id, &mut req);
        let bytes = Incoming::Request(req.clone())
            .to_vec()
            .unwrap_or_else(|err| {
                tracing::error!(error = %err, "failed to serialize outbound request");
                Vec::new()
            });
        if bytes.is_empty() {
            return;
        }
        self.pending.insert(
            mux_id,
            PendingRequest {
                peer_id: peer_id.to_string(),
                original_id,
                handshake,
                deliver_response: true,
                v2: asked,
            },
        );
        // Under ACP v2 an answered prompt is not a finished turn, and the agent reports the
        // user's message itself (SPEC R-SPT-25).
        let is_v1_prompt = is_prompt && self.v2.is_none();
        if is_v1_prompt {
            self.prompt_in_flight = Some(mux_id);
        }
        self.send_to_agent(bytes, Some(peer_id));
        if is_v1_prompt {
            self.echo_prompt(peer_id, req.params.as_ref());
        } else if matches!(
            req.method.as_str(),
            "session/set_mode" | "session/set_model" | "session/set_config_option"
        ) || self.v2.is_some()
            && matches!(req.method.as_str(), "tool_call/cancel" | "terminal/cancel")
        {
            self.announce_input(peer_id, &req.method, json!({"params": req.params}));
        }
        ext.on_request_forwarded(&mut MuxCtx::new(self), peer_id, mux_id, &req);
    }

    /// A replay of the journal up to its last record, when there is a journal.
    fn replay_marker(&self) -> Option<OutMsg> {
        self.journal.as_ref().map(|j| OutMsg::Replay {
            dir: j.dir(),
            upto: j.seq(),
            v2: None,
        })
    }

    /// `session/load` (the history so far, then the answer) or `session/resume` (the answer
    /// alone), for the live session only, from the server's own state.
    fn answer_load(&mut self, peer_id: &str, req: IncomingRequest) {
        let asked = req
            .params
            .as_ref()
            .and_then(|p| p.get("sessionId"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let live = self.canonical_session_id.clone();
        if asked.is_none() || asked != live {
            self.send_error_response(
                peer_id,
                req.id,
                attach::ATTACH_ERR_NOT_FOUND,
                "session not found",
            );
            return;
        }
        // In launcher mode a connection's history is sent once, with its first session answer
        // ([SPT-21](../../../../tickets/SPT-21.md)): before a first `session/load`'s answer; never for
        // `session/resume`, which answers alone; and not again for a later one.
        let launcher = self.journal.is_some();
        let released = launcher && self.release(peer_id, req.method == "session/load");
        if !launcher && req.method == "session/load" {
            let frames: Vec<Bytes> = self
                .replay_log
                .iter()
                .flatten()
                .filter(|e| {
                    serde_json::from_slice::<Value>(&e.frame)
                        .is_ok_and(|v| v["method"] == "session/update")
                })
                .map(|e| e.frame.clone())
                .collect();
            for frame in frames {
                self.send_to(peer_id, frame);
            }
        }
        // The answer carries what `session/new` did (modes, configuration), not its id.
        let mut result = self.session_new_cache.clone().unwrap_or_else(|| json!({}));
        if let Some(obj) = result.as_object_mut() {
            obj.remove("sessionId");
        }
        self.send_result_response(peer_id, req.id, result);
        if released {
            self.offer_pending(peer_id);
        }
    }

    /// A plain session's own answers (SPEC R-SPT-21): `initialize` and `session/new` made up by
    /// the server, and its one prompt, whose text becomes the program's stdin.
    fn plain_request(&mut self, _ext: &mut dyn MuxExtension, peer_id: &str, req: IncomingRequest) {
        let Some(plain) = self.plain.as_mut() else {
            return;
        };
        match req.method.as_str() {
            "initialize" => {
                let result = json!({"protocolVersion": 1,
                    "agentCapabilities": {"loadSession": false, "promptCapabilities": {}},
                    "authMethods": [],
                    "agentInfo": {"name": "acp-spotter plain", "version": env!("CARGO_PKG_VERSION")}});
                self.initialize_cache = Some(result.clone());
                self.send_result_response(peer_id, req.id, result);
            }
            "session/new" => {
                let session = plain.spec.session_id.clone();
                let result = json!({"sessionId": session});
                self.canonical_session_id = Some(session);
                self.session_new_cache = Some(result.clone());
                self.send_result_response(peer_id, req.id, result);
                if self.release(peer_id, true) {
                    self.offer_pending(peer_id);
                }
            }
            _ => {
                if plain.prompted {
                    self.send_error_response(
                        peer_id,
                        req.id,
                        crate::wire::ERR_NOT_PERMITTED,
                        "a plain session takes one prompt",
                    );
                    return;
                }
                plain.prompted = true;
                let text: String = req
                    .params
                    .as_ref()
                    .and_then(|p| p.get("prompt"))
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|b| b.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n");
                plain.input = Some(text.into_bytes());
                (plain.spec.start)();
                let mux_id = self.next_mux_id;
                self.next_mux_id = self.next_mux_id.saturating_add(1);
                self.pending.insert(
                    mux_id,
                    PendingRequest {
                        peer_id: peer_id.to_string(),
                        original_id: req.id.clone(),
                        handshake: None,
                        deliver_response: true,
                        v2: None,
                    },
                );
                self.prompt_in_flight = Some(mux_id);
                let m = serde_json::to_value(&req).unwrap_or(Value::Null);
                let by = self.by_for(Some(peer_id));
                let session = session_id_of(&m);
                self.journal(kind::ACP_IN, session.as_deref(), by.as_ref(), m, false);
                self.echo_prompt(peer_id, req.params.as_ref());
            }
        }
    }

    /// A cancel on a plain session: the program's stdin closes and the keeper interrupts it.
    fn plain_cancel(&mut self, peer_id: &str, notif: IncomingNotification) {
        if self.prompt_in_flight.is_none() {
            return;
        }
        if let Some(plain) = self.plain.as_mut() {
            plain.cancelled = true;
            plain.close_input = true;
            (plain.spec.interrupt)();
        }
        let m = serde_json::to_value(&notif).unwrap_or(Value::Null);
        let by = self.by_for(Some(peer_id));
        let session = session_id_of(&m);
        self.journal(kind::ACP_IN, session.as_deref(), by.as_ref(), m, false);
        self.announce_input(peer_id, "session/cancel", json!({"params": notif.params}));
    }

    /// One line of a plain program's output, as a chunk of the session's message, masked like
    /// an agent's, with the stream it came on (SPEC R-SPT-21).
    pub(crate) fn plain_output(&mut self, ext: &mut dyn MuxExtension, line: &[u8], stream: &str) {
        let Some(session) = self.canonical_session_id.clone() else {
            return;
        };
        let text = String::from_utf8_lossy(line);
        if matches!(text, std::borrow::Cow::Owned(_)) {
            self.journal(
                kind::NOTE,
                None,
                None,
                json!({"note": format!("bytes in the program's {stream} that are not UTF-8 were replaced")}),
                true,
            );
        }
        let frame = json!({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": session,
            "update": {"sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": format!("{text}\n")},
                "_meta": {"spotter": {"stream": stream}}}}});
        let Ok(frame) = Incoming::from_value(frame) else {
            return;
        };
        for f in self.masker.process(frame) {
            self.dispatch_agent_frame(ext, f, line.len());
        }
    }

    /// Settle a plain session's prompt once its output has ended and its exit is reported, or
    /// once one has waited `PLAIN_SETTLE_WAIT` for the other. Returns whether it settled.
    pub(crate) fn plain_try_settle(&mut self, now: Instant) -> bool {
        let Some(plain) = self.plain.as_mut() else {
            return false;
        };
        let output_ended = plain.eof && plain.stderr_eof;
        if !output_ended && plain.exit.is_none() {
            return false;
        }
        if !(output_ended && plain.exit.is_some()) {
            let since = *plain.half_ended_at.get_or_insert(now);
            if now < since + PLAIN_SETTLE_WAIT {
                return false;
            }
        }
        let exit = plain.exit.clone().unwrap_or(Value::Null);
        let stop = if plain.cancelled {
            "cancelled"
        } else {
            "end_turn"
        };
        if let Some(mux_id) = self.prompt_in_flight.take()
            && let Some(pending) = self.pending.remove(&mux_id)
        {
            let result = json!({"stopReason": stop,
                "_meta": {"spotter": {"exit": exit["code"], "signal": exit["signal"]}}});
            self.journal(
                kind::NOTE,
                None,
                None,
                json!({"note": "the plain program settled its prompt", "stopReason": stop, "exit": exit["code"]}),
                true,
            );
            self.send_result_response(&pending.peer_id, pending.original_id, result);
        }
        true
    }

    /// When a half-ended plain session is due to settle anyway.
    fn plain_settle_due(&self) -> Option<Instant> {
        self.plain
            .as_ref()
            .and_then(|p| p.half_ended_at)
            .map(|t| t + PLAIN_SETTLE_WAIT)
    }

    /// The author of an input, as clients see it: the journal's `by` (SPEC R-SPT-8).
    fn author_of(&self, peer_id: &str) -> Value {
        self.by_for(Some(peer_id))
            .map_or(Value::Null, |b| b.to_value())
    }

    /// Send `frame` to every client but `except`.
    fn send_to_others(&self, except: &str, frame: &Value) {
        let bytes = Bytes::from(frame.to_string());
        for (peer, sub) in &self.subscribers {
            if peer != except && !sub.awaiting_session {
                let _ = sub.outbound.send(OutMsg::Frame(bytes.clone()));
            }
        }
    }

    /// The echo of a prompt sent to the agent (SPEC R-SPT-8): each of its content blocks, masked,
    /// as a `user_message_chunk` naming its author, to every other client. An agent never
    /// echoes the prompts it receives, so without it the others would not see what was asked.
    fn echo_prompt(&mut self, peer_id: &str, params: Option<&Value>) {
        let Some(params) = params else { return };
        let Some(session) = params.get("sessionId").cloned() else {
            return;
        };
        let author = self.author_of(peer_id);
        let blocks = params
            .get("prompt")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for mut block in blocks {
            let mut count = 0;
            self.masker.list().mask_value(&mut block, &mut count);
            let echo = json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": session,
                "update": {"sessionUpdate": "user_message_chunk", "content": block,
                    "_meta": {"spotter": {"author": author}}}}});
            self.send_to_others(peer_id, &echo);
        }
    }

    /// Announce an input other than a prompt to every client, with its author (SPEC
    /// R-SPT-8): a cancel, a mode or configuration change, a permission answer. Masked.
    fn announce_input(&self, peer_id: &str, method: &str, mut detail: Value) {
        let mut count = 0;
        self.masker.list().mask_value(&mut detail, &mut count);
        let mut params = json!({"author": self.author_of(peer_id), "method": method});
        if let (Some(p), Some(d)) = (params.as_object_mut(), detail.as_object()) {
            for (k, v) in d {
                p.insert(k.clone(), v.clone());
            }
        }
        // To every client, its author included (SPEC R-SPT-8).
        self.send_to_others(
            "",
            &json!({"jsonrpc": "2.0", "method": INPUT_METHOD, "params": params}),
        );
    }

    /// Send the next waiting prompt, once the one in flight has settled (SPEC R-SPT-13).
    fn send_next_prompt(&mut self, ext: &mut dyn MuxExtension) {
        if self.prompt_in_flight.is_some() || self.draining {
            return;
        }
        while let Some((author, req)) = self.queue.pop_front() {
            if !self.subscribers.contains_key(&author) {
                continue;
            }
            self.forward_request(ext, &author, req);
            return;
        }
    }

    /// Every line the agent writes passes this gate before anything reaches a client or the
    /// replay: strict JSON-RPC 2.0 of an allowed kind, forwarded as the server's own
    /// serialization, never the agent's bytes ([SPT-12](../../../../tickets/SPT-12.md); SPEC
    /// R-SPT-12).
    fn handle_agent_line(&mut self, ext: &mut dyn MuxExtension, line: Vec<u8>) {
        if let Some(len) = crate::agent::process::oversize_len(&line) {
            self.refuse_agent_line(len, "a line over 8 MiB, discarded to its newline");
            return;
        }
        if self.plain.is_some() {
            self.plain_output(ext, &line, "stdout");
            return;
        }
        let frame = match Incoming::parse(&line) {
            // Only the server writes `_meta.spotter` (SPEC R-SPT-8; [SPT-4](../../../../tickets/SPT-4.md)).
            Ok(f) => strip_frame_spotter_meta(f),
            Err(err) => {
                self.refuse_agent_line(line.len(), &format!("not a JSON-RPC 2.0 message: {err}"));
                return;
            }
        };
        // Masking, before fan-out, replay and the journal (SPEC R-SPT-14): the masker may hold a
        // chunk back, or release held text ahead of this message.
        for frame in self.masker.process(frame) {
            self.dispatch_agent_frame(ext, frame, line.len());
        }
    }

    fn dispatch_agent_frame(&mut self, ext: &mut dyn MuxExtension, frame: Incoming, len: usize) {
        if self.v2.is_some() && !self.admit_v2(&frame, len) {
            return;
        }
        if self.journal.is_some() {
            let m = serde_json::to_value(match &frame {
                Incoming::Request(r) => serde_json::to_value(r).unwrap_or(Value::Null),
                Incoming::Notification(n) => serde_json::to_value(n).unwrap_or(Value::Null),
                Incoming::Response(r) => serde_json::to_value(r).unwrap_or(Value::Null),
            })
            .unwrap_or(Value::Null);
            let session = session_id_of(&m);
            // Masked already by the masker (SPEC R-SPT-14).
            self.journal(kind::ACP_OUT, session.as_deref(), None, m, true);
        }
        match frame {
            Incoming::Notification(notif) => {
                if notif.method == CANCEL_REQUEST_METHOD {
                    let bytes = reserialize(&Incoming::Notification(notif.clone()));
                    self.handle_agent_cancel(ext, notif, bytes);
                } else if notif.method == "session/update" {
                    let session = notif
                        .params
                        .as_ref()
                        .and_then(|p| p.get("sessionId"))
                        .and_then(Value::as_str);
                    let Some(session) = session else {
                        self.refuse_agent_line(len, "session/update without a sessionId");
                        return;
                    };
                    // One session (SPEC R-SPT-31): an update naming another session is dropped,
                    // never followed. acp-mux re-pointed its canonical session id here. Under v2
                    // `admit_v2` has let only the session's announced children through.
                    if self.v2.is_none()
                        && self
                            .canonical_session_id
                            .as_deref()
                            .is_some_and(|canonical| canonical != session)
                    {
                        self.refuse_agent_line(len, "session/update for another session");
                        return;
                    }
                    ext.on_agent_notification(&mut MuxCtx::new(self), &notif);
                    let bytes = reserialize(&Incoming::Notification(notif));
                    self.broadcast(bytes);
                } else {
                    self.refuse_agent_line(len, "notification not on the allowlist");
                }
            }
            Incoming::Request(req) => {
                if matches!(req.id, Id::Null) {
                    self.refuse_agent_line(len, "request with a null id");
                    return;
                }
                self.handle_agent_request(ext, req);
            }
            Incoming::Response(resp) => {
                self.route_agent_response(ext, resp);
            }
        }
    }

    /// Who a peer is, as the journal records it (SPEC R-SPT-17).
    fn by_for(&self, peer_id: Option<&str>) -> Option<By> {
        let peer_id = peer_id?;
        let authority = self
            .subscribers
            .get(peer_id)
            .and_then(|s| s.authority.clone());
        Some(match authority {
            Some(who) => By::client(
                match who.class {
                    crate::authority::AuthorClass::Operator => "operator",
                    crate::authority::AuthorClass::Person => "person",
                    crate::authority::AuthorClass::Local => "local",
                },
                who.sub.clone(),
                peer_id.to_string(),
            ),
            // The server's own launch client sends the launch's first prompt, which repository
            // code wrote: `local`, a claim (SPEC R-SPT-4).
            None if peer_id == crate::launcher::LAUNCH_PEER_ID => {
                By::client("local", "leg-script".to_string(), peer_id.to_string())
            }
            None => By::client("person", peer_id.to_string(), peer_id.to_string()),
        })
    }

    /// Record a message in the journal, if there is one. A failed journal is noticed by the run
    /// loop, which fails the session closed (SPEC R-SPT-19).
    fn journal(&self, kind: &str, session: Option<&str>, by: Option<&By>, m: Value, masked: bool) {
        if let Some(j) = &self.journal
            && let Err(err) = j.record(kind, session, by, m, masked)
        {
            tracing::error!(mux = %self.mux_id, error = %err, "journal write failed");
        }
    }

    pub(crate) fn journal_failure(&self) -> Option<String> {
        self.journal.as_ref().and_then(Journal::failure)
    }

    /// Start a drain (SPEC R-SPT-23): refuse new input, answer every pending permission request
    /// `cancelled`, and cancel the prompt in flight. The run loop ends the session once the
    /// prompt settles or the deadline passes.
    fn begin_drain(&mut self) {
        self.draining = true;
        let waiting = std::mem::take(&mut self.queue);
        for (author, req) in waiting.into_iter().chain(std::mem::take(&mut self.held)) {
            self.send_error_response(
                &author,
                req.id,
                ERR_NOT_PERMITTED_DRAIN,
                "the session is draining",
            );
        }
        self.journal(kind::NOTE, None, None, json!({"note": "draining"}), true);
        let ids: Vec<Id> = self
            .pending_permissions
            .iter()
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            self.settle_permission(&id, cancelled_outcome(), "drain");
        }
        if let Some(plain) = self.plain.as_mut() {
            if self.prompt_in_flight.is_some() {
                plain.cancelled = true;
                plain.close_input = true;
                (plain.spec.interrupt)();
            }
        // Under v2 an inserted prompt may not have reported its work yet, and a cancel with
        // nothing to stop does no harm.
        } else if (self.prompt_in_flight.is_some() || self.v2.is_some())
            && let Some(session) = self.canonical_session_id.clone()
        {
            let cancel = json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": session}});
            self.send_to_agent(cancel.to_string().into_bytes(), None);
        }
    }

    /// The journal's last sequence number, 0 without a journal.
    fn journal_seq(&self) -> u64 {
        self.journal.as_ref().map_or(0, Journal::seq)
    }

    pub(crate) fn journal_end(&self, reason: &str) {
        self.journal(kind::END, None, None, json!({"reason": reason}), true);
    }

    /// Everything toward the agent passes here, so the journal records each with its author.
    pub(crate) fn send_to_agent(&mut self, bytes: Vec<u8>, peer_id: Option<&str>) {
        // A plain program's stdin carries the prompt's text alone, never JSON-RPC.
        if self.plain.is_some() {
            return;
        }
        if self.journal.is_some() {
            let m: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            let session = session_id_of(&m);
            let by = self.by_for(peer_id);
            self.journal(kind::ACP_IN, session.as_deref(), by.as_ref(), m, false);
        }
        self.agent_outbox.push(bytes);
    }

    /// Release held stream text that is due (SPEC R-SPT-14).
    pub(crate) fn release_masked(&mut self, ext: &mut dyn MuxExtension) {
        for frame in self.masker.release_due(std::time::Instant::now()) {
            self.dispatch_agent_frame(ext, frame, 0);
        }
    }

    /// The session ends: release the stream text that is still held (SPEC R-SPT-14).
    fn finish_masking(&mut self, ext: &mut dyn MuxExtension) {
        for frame in self.masker.finish() {
            self.dispatch_agent_frame(ext, frame, 0);
        }
    }

    /// Logs a refused agent line by its length and the reason only: its content may hold a
    /// secret, and masking (SPEC R-SPT-14) is not built yet. The journal will record it as a
    /// masked `note` (SPT-6).
    fn refuse_agent_line(&self, len: usize, reason: &str) {
        tracing::warn!(mux = %self.mux_id, bytes = len, reason, "agent line refused; not forwarded");
        self.journal(
            kind::NOTE,
            None,
            None,
            json!({"refused": reason, "bytes": len}),
            false,
        );
    }

    /// An agent request reaches clients only if it is `session/request_permission`, or a client
    /// tool under the explicitly unsafe debug policy (spawn mode only, SPEC R-SPT-26). Every
    /// other request is answered "method not found" by the server ([SPT-12](../../../../tickets/SPT-12.md)).
    fn handle_agent_request(&mut self, ext: &mut dyn MuxExtension, req: IncomingRequest) {
        let routed = req.method == "session/request_permission"
            || self.client_tool_policy.mode_for_method(&req.method)
                == Some(ClientToolMode::UnsafeDebug);
        if !routed {
            tracing::warn!(
                mux = %self.mux_id,
                method = %req.method,
                id = ?req.id,
                "agent request not routed; answered method not found",
            );
            self.send_to_agent(build_method_not_routed_response(req.id, &req.method), None);
            return;
        }

        self.agent_pending
            .entry(req.id.clone())
            .or_insert(AgentReqState::InFlight);
        let bytes = reserialize(&Incoming::Request(req.clone()));
        if req.method == "session/request_permission" {
            self.pending_permissions
                .push((req.id.clone(), bytes.clone()));
            ext.on_agent_request(&mut MuxCtx::new(self), &req.id, &req);
            // A view-only mux answers by the default at once and offers it to no one (R-SPT-10).
            if self.permissions.view_only {
                self.settle_permission(&req.id, default_outcome(&bytes), "view-only");
                return;
            }
            // Offered only to whom the table says (R-SPT-32).
            let eligible: Vec<String> = self
                .subscribers
                .iter()
                .filter(|(peer, sub)| eligible_for_permissions(peer, sub))
                .map(|(peer, _)| peer.clone())
                .collect();
            for peer in eligible {
                self.send_to(&peer, bytes.clone());
            }
            return;
        }
        ext.on_agent_request(&mut MuxCtx::new(self), &req.id, &req);
        self.fanout(bytes);
    }

    /// Answer a pending permission request on the server's own account: the default, a cancel,
    /// a drain. The agent gets one answer, the journal records it, and every client is told.
    fn settle_permission(&mut self, id: &Id, result: Value, why: &str) {
        match self.agent_pending.get_mut(id) {
            Some(state @ AgentReqState::InFlight) => *state = AgentReqState::Consumed,
            _ => return,
        }
        self.pending_permissions
            .retain(|(pending, _)| pending != id);
        self.journal(
            kind::PERM_RESOLVED,
            None,
            None,
            json!({"id": id, "result": result, "by": why, "drain": why == "drain"}),
            true,
        );
        let answer = json!({"jsonrpc": "2.0", "id": id, "result": result});
        self.send_to_agent(answer.to_string().into_bytes(), None);
        self.tell_resolved(None, id, &result, why);
    }

    /// `_spotter/request_resolved` to every client but the one who answered (SPEC R-SPT-12).
    fn tell_resolved(&self, answered_by: Option<&str>, id: &Id, result: &Value, why: &str) {
        let by = match answered_by {
            Some(peer) => self.author_of(peer),
            None => json!({"class": "spotter", "reason": why}),
        };
        let note = json!({"jsonrpc": "2.0", "method": RESOLVED_METHOD,
            "params": {"id": id, "by": by, "outcome": result.get("outcome")}});
        self.send_to_others(answered_by.unwrap_or(""), &note);
    }

    /// Settle with the default every permission request that has waited `permissions.wait` with
    /// no eligible client connected (SPEC R-SPT-12). Returns when to look again.
    pub(crate) fn tick_unattended(&mut self, now: Instant) -> Option<Instant> {
        let attended = self
            .subscribers
            .iter()
            .any(|(peer, sub)| eligible_for_permissions(peer, sub));
        if self.pending_permissions.is_empty() || attended {
            self.unattended_since = None;
            return None;
        }
        let since = *self.unattended_since.get_or_insert(now);
        let due = since + self.permissions.wait;
        if now < due {
            return Some(due);
        }
        let pending: Vec<(Id, Bytes)> = self.pending_permissions.clone();
        for (id, bytes) in pending {
            self.settle_permission(&id, default_outcome(&bytes), "unattended");
        }
        self.unattended_since = None;
        None
    }

    fn handle_agent_cancel(
        &mut self,
        ext: &mut dyn MuxExtension,
        notif: IncomingNotification,
        bytes: Bytes,
    ) {
        let Some(request_id) = parse_cancel_request_id(notif.params.as_ref()) else {
            tracing::debug!(mux = %self.mux_id, "agent cancel with invalid/null requestId; dropping");
            return;
        };
        self.answer_withdrawn(&request_id);
        if let Some(state @ AgentReqState::InFlight) = self.agent_pending.get_mut(&request_id) {
            *state = AgentReqState::Consumed;
            self.pending_permissions
                .retain(|(pending_id, _)| pending_id != &request_id);
        }
        self.broadcast(bytes);
        ext.on_agent_request_resolved(
            &mut MuxCtx::new(self),
            &request_id,
            ResolvedBy::AgentCancelled,
            None,
        );
    }

    fn route_agent_response(&mut self, ext: &mut dyn MuxExtension, mut resp: IncomingResponse) {
        let mux_id = match resp.id {
            Id::Number(n) if n >= 0 => n as u64,
            ref other => {
                tracing::debug!(mux = %self.mux_id, id = ?other, "agent response id is not a mux id; dropping");
                return;
            }
        };
        let Some(pending) = self.pending.remove(&mux_id) else {
            tracing::debug!(mux = %self.mux_id, mux_id, "response for unknown mux id; dropping");
            return;
        };
        resp.id = pending.original_id;

        if self.prompt_in_flight == Some(mux_id) {
            self.prompt_in_flight = None;
            self.sweep_stale_agent_pending(ext);
            ext.on_prompt_settled(&mut MuxCtx::new(self), mux_id, &resp);
        }

        let answered_session = resp.error.is_none()
            && matches!(
                pending.handshake,
                Some(HandshakeKind::SessionNew) | Some(HandshakeKind::SessionLoad { .. })
            );
        if resp.error.is_none()
            && let Some(handshake) = pending.handshake.as_ref()
        {
            self.apply_successful_handshake(ext, handshake, resp.result.as_ref());
        }

        ext.on_agent_response(&mut MuxCtx::new(self), mux_id, &mut resp);

        if pending.deliver_response {
            let bytes = serde_json::to_vec(&resp).unwrap_or_else(|err| {
                tracing::error!(error = %err, "failed to serialize restored response");
                Vec::new()
            });
            if !bytes.is_empty() {
                self.send_to(&pending.peer_id, Bytes::from(bytes));
            }
        }
        if let Some(asked) = pending.v2 {
            self.answered(asked, resp.result.as_ref());
        }
        // A session the agent answered is the asker's first session answer too (SPT-21).
        if answered_session && self.release(&pending.peer_id, true) {
            self.offer_pending(&pending.peer_id);
        }
        if answered_session {
            self.take_held(ext);
        }
        self.send_next_prompt(ext);
    }

    fn apply_successful_handshake(
        &mut self,
        ext: &mut dyn MuxExtension,
        handshake: &HandshakeKind,
        result: Option<&Value>,
    ) {
        match handshake {
            HandshakeKind::Initialize => {
                let result = result.cloned().unwrap_or(Value::Null);
                self.negotiate(&result);
                self.initialize_cache = Some(result);
            }
            HandshakeKind::SessionNew => {
                let result = result.cloned().unwrap_or(Value::Null);
                if let Some(session_id) = result.get("sessionId").and_then(Value::as_str) {
                    self.set_canonical_session_id(ext, session_id, false);
                }
                self.session_new_cache = Some(result);
            }
            HandshakeKind::SessionLoad { loaded_session_id } => {
                self.set_canonical_session_id(ext, loaded_session_id, true);
                let result = result
                    .cloned()
                    .unwrap_or_else(|| json!({ "sessionId": loaded_session_id }));
                self.session_new_cache = Some(result);
            }
        }
    }

    fn set_canonical_session_id(
        &mut self,
        ext: &mut dyn MuxExtension,
        session_id: &str,
        via_load: bool,
    ) {
        let old = self.canonical_session_id.clone();
        if old.as_deref() == Some(session_id) {
            if via_load {
                ext.on_canonical_session_id(
                    &mut MuxCtx::new(self),
                    old.as_deref(),
                    session_id,
                    via_load,
                );
            }
            return;
        }
        self.canonical_session_id = Some(session_id.to_string());
        ext.on_canonical_session_id(&mut MuxCtx::new(self), old.as_deref(), session_id, via_load);
    }

    fn sweep_stale_agent_pending(&mut self, ext: &mut dyn MuxExtension) {
        let stale_ids: Vec<Id> = self
            .agent_pending
            .iter()
            .filter(|(_, state)| matches!(state, AgentReqState::InFlight))
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale_ids {
            if let Some(state) = self.agent_pending.get_mut(&id) {
                *state = AgentReqState::Consumed;
            }
            self.pending_permissions
                .retain(|(pending_id, _)| pending_id != &id);
            ext.on_agent_request_resolved(&mut MuxCtx::new(self), &id, ResolvedBy::TurnEnded, None);
        }
    }

    fn handle_attach_request(
        &mut self,
        ext: &mut dyn MuxExtension,
        peer_id: &str,
        req: IncomingRequest,
    ) {
        let params: AttachParams = req
            .params
            .as_ref()
            .map(|v| serde_json::from_value(v.clone()).unwrap_or_default())
            .unwrap_or_default();
        let requested_policy = params.history_policy.unwrap_or_default();
        let effective_policy = match requested_policy {
            HistoryPolicy::AfterMessage => {
                tracing::debug!(
                    mux = %self.mux_id,
                    %peer_id,
                    after_message_id = ?params.after_message_id,
                    "session/attach after_message requested; falling back to full",
                );
                HistoryPolicy::Full
            }
            other => other,
        };
        let resolved_session_id = self
            .canonical_session_id
            .clone()
            .or_else(|| params.session_id.clone().filter(|id| !id.is_empty()))
            .unwrap_or_else(|| self.mux_id.clone());
        if let Some(requested) = params.session_id.as_deref()
            && !requested.is_empty()
            && requested != resolved_session_id
            && requested != self.mux_id
        {
            self.send_error_response(
                peer_id,
                req.id,
                attach::ATTACH_ERR_NOT_FOUND,
                "session not found",
            );
            return;
        }
        let connected_clients = self.connected_clients();
        // In launcher mode an attach is a session answer like any other: the connection's first
        // gets its history once, a later one none ([SPT-21](../../../../tickets/SPT-21.md)).
        let mut released = false;
        let history = match effective_policy {
            HistoryPolicy::None => None,
            // In launcher mode the history is the journal's, replayed to the client before the
            // answer rather than held in it (SPEC R-SPT-16).
            HistoryPolicy::Full | HistoryPolicy::FullLineage | HistoryPolicy::AfterMessage
                if self.journal.is_some() =>
            {
                released = self.release(peer_id, true);
                None
            }
            HistoryPolicy::Full | HistoryPolicy::FullLineage | HistoryPolicy::AfterMessage => {
                Some(self.history_full())
            }
            HistoryPolicy::PendingOnly => Some(self.history_pending_only()),
        };
        let mut result = AttachResult {
            session_id: resolved_session_id,
            client_id: params
                .client_id
                .clone()
                .unwrap_or_else(|| peer_id.to_string()),
            connected_clients,
            history_policy: effective_policy,
            history,
            extra: Default::default(),
        };
        if self.journal.is_some() && !released {
            released = self.release(peer_id, false);
        }
        ext.on_attach(&mut MuxCtx::new(self), peer_id, &params, &mut result);
        match serde_json::to_value(result) {
            Ok(value) => {
                self.send_result_response(peer_id, req.id, value);
                if released {
                    self.offer_pending(peer_id);
                }
            }
            Err(err) => {
                tracing::error!(error = %err, "failed to serialize session/attach result");
                self.send_error_response(
                    peer_id,
                    req.id,
                    attach::ATTACH_ERR_UNSUPPORTED,
                    "session/attach serialization failed",
                );
            }
        }
    }

    fn handle_detach_request(
        &mut self,
        ext: &mut dyn MuxExtension,
        peer_id: &str,
        req: IncomingRequest,
    ) {
        let params: DetachParams = req
            .params
            .as_ref()
            .map(|v| serde_json::from_value(v.clone()).unwrap_or_default())
            .unwrap_or_default();
        let resolved_session_id = self
            .canonical_session_id
            .clone()
            .unwrap_or_else(|| self.mux_id.clone());
        if let Some(requested) = params.session_id.as_deref()
            && !requested.is_empty()
            && requested != resolved_session_id
            && requested != self.mux_id
        {
            self.send_error_response(
                peer_id,
                req.id,
                attach::ATTACH_ERR_NOT_FOUND,
                "session not found",
            );
            return;
        }
        let result = DetachResult {
            session_id: resolved_session_id,
            status: "detached",
        };
        match serde_json::to_value(result) {
            Ok(value) => {
                self.send_result_response(peer_id, req.id, value);
                self.detach(ext, peer_id);
            }
            Err(err) => {
                tracing::error!(error = %err, "failed to serialize session/detach result");
                self.send_error_response(
                    peer_id,
                    req.id,
                    attach::ATTACH_ERR_UNSUPPORTED,
                    "session/detach serialization failed",
                );
            }
        }
    }

    fn connected_clients(&self) -> Vec<ConnectedClient> {
        self.subscribers
            .values()
            .map(|s| ConnectedClient {
                client_id: s.peer_id.clone(),
                name: s.peer_name.clone(),
            })
            .collect()
    }

    fn history_full(&self) -> Vec<HistoryEntry> {
        self.replay_log
            .as_ref()
            .into_iter()
            .flat_map(|log| log.iter())
            .filter_map(|entry| history_entry_from_frame(&entry.frame))
            .collect()
    }

    fn history_pending_only(&self) -> Vec<HistoryEntry> {
        self.pending_permissions
            .iter()
            .filter_map(|(_, frame)| history_entry_from_frame(frame))
            .collect()
    }

    fn find_pending_mux_id(&self, peer_id: &str, original_id: &Id) -> Option<u64> {
        self.pending
            .iter()
            .find(|(_, pr)| pr.peer_id == peer_id && &pr.original_id == original_id)
            .map(|(mux_id, _)| *mux_id)
    }

    pub(crate) fn broadcast(&mut self, frame: Bytes) -> bool {
        if let Some(log) = self.replay_log.as_mut() {
            let recorded_at = utc_rfc3339_now();
            let seq = self.next_replay_seq;
            let ext_tag = self.replay_tag;
            log.push_back(ReplayEntry {
                frame: frame.clone(),
                recorded_at: recorded_at.clone(),
                seq,
                ext_tag,
            });
            self.next_replay_seq = self.next_replay_seq.saturating_add(1);
            if let Some(store) = &self.replay_store
                && let Err(err) = store.append(seq, ext_tag, &recorded_at, &frame)
            {
                tracing::warn!(error = %err, "replay store: append failed; frame not persisted");
            }
        }
        for (peer_id, sub) in &self.subscribers {
            if sub.awaiting_session {
                continue;
            }
            if sub.outbound.send(OutMsg::Frame(frame.clone())).is_err() {
                tracing::debug!(%peer_id, "subscriber dropped during broadcast");
            }
        }
        self.subscribers.is_empty()
    }

    fn fanout(&mut self, frame: Bytes) {
        self.subscribers.retain(|peer_id, sub| {
            if sub.awaiting_session {
                return true;
            }
            match sub.outbound.send(OutMsg::Frame(frame.clone())) {
                Ok(()) => true,
                Err(_) => {
                    tracing::debug!(%peer_id, "outbound channel closed; dropping subscriber");
                    false
                }
            }
        });
    }

    pub(crate) fn send_to(&self, peer_id: &str, frame: Bytes) {
        let Some(sub) = self.subscribers.get(peer_id) else {
            tracing::debug!(%peer_id, "target subscriber absent; dropping frame");
            return;
        };
        if sub.outbound.send(OutMsg::Frame(frame)).is_err() {
            tracing::debug!(%peer_id, "target subscriber dropped");
        }
    }

    fn send_result_response(&self, peer_id: &str, id: Id, result: Value) {
        let resp = IncomingResponse {
            jsonrpc: JsonRpcVersion,
            id,
            result: Some(result),
            error: None,
        };
        if let Ok(bytes) = serde_json::to_vec(&resp) {
            self.send_to(peer_id, Bytes::from(bytes));
        }
    }

    fn send_error_response(&self, peer_id: &str, id: Id, code: i64, message: &str) {
        self.send_error(peer_id, id, code, message, None);
    }

    fn send_error(&self, peer_id: &str, id: Id, code: i64, message: &str, data: Option<Value>) {
        let resp = IncomingResponse {
            jsonrpc: JsonRpcVersion,
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.to_string(),
                data,
            }),
        };
        if let Ok(bytes) = serde_json::to_vec(&resp) {
            self.send_to(peer_id, Bytes::from(bytes));
        }
    }

    pub(crate) fn submit_prompt(
        &mut self,
        peer_id: &str,
        params: Value,
        deliver_response: bool,
    ) -> Option<u64> {
        if self.prompt_in_flight.is_some() {
            tracing::debug!(
                mux = %self.mux_id,
                %peer_id,
                "extension submit_prompt while prompt is in flight; dropping",
            );
            return None;
        }
        let mux_id = self.next_mux_id;
        self.next_mux_id = self.next_mux_id.saturating_add(1);
        let req = IncomingRequest {
            jsonrpc: JsonRpcVersion,
            id: Id::Number(mux_id as i64),
            method: "session/prompt".to_string(),
            params: Some(params),
        };
        let bytes = Incoming::Request(req).to_vec().unwrap_or_else(|err| {
            tracing::error!(error = %err, "failed to serialize extension prompt");
            Vec::new()
        });
        if bytes.is_empty() {
            return None;
        }
        self.pending.insert(
            mux_id,
            PendingRequest {
                peer_id: peer_id.to_string(),
                original_id: Id::Number(mux_id as i64),
                handshake: None,
                deliver_response,
                v2: None,
            },
        );
        self.prompt_in_flight = Some(mux_id);
        self.send_to_agent(bytes, Some(peer_id));
        Some(mux_id)
    }
}

pub fn spawn_mux(
    subscriber: Subscriber,
    agent: AgentProcess,
    mux_id: String,
    options: MuxOptions,
) -> (MuxHandle, JoinHandle<()>) {
    spawn_mux_with_extension(subscriber, agent, mux_id, options, Box::new(NoopExtension))
}

pub fn spawn_mux_with_extension(
    subscriber: Subscriber,
    mut agent: AgentProcess,
    mux_id: String,
    options: MuxOptions,
    ext: Box<dyn MuxExtension>,
) -> (MuxHandle, JoinHandle<()>) {
    let (tx, rx) = mpsc::channel(MUX_QUEUE_CAPACITY);
    if let Some(mut stdout_rx) = agent.take_stdout_rx() {
        let tx_stdout = tx.clone();
        tokio::spawn(async move {
            while let Some(line) = stdout_rx.recv().await {
                if tx_stdout.send(MuxMsg::AgentStdoutLine(line)).await.is_err() {
                    return;
                }
            }
            let _ = tx_stdout.send(MuxMsg::AgentDied).await;
        });
    }
    if let Some(mut stderr_rx) = agent.take_stderr_rx() {
        let tx_stderr = tx.clone();
        tokio::spawn(async move {
            while let Some(line) = stderr_rx.recv().await {
                if tx_stderr.send(MuxMsg::AgentStderrLine(line)).await.is_err() {
                    return;
                }
            }
            // Sent after the last line, so a session waiting for its program's output to end
            // has read all of stderr (SPEC R-SPT-21).
            let _ = tx_stderr.send(MuxMsg::AgentStderrEnded).await;
        });
    }

    let handle = MuxHandle { tx: tx.clone() };
    let actor = tokio::spawn(async move {
        run_mux(subscriber, agent, mux_id, options, ext, tx, rx).await;
    });
    (handle, actor)
}

async fn run_mux(
    subscriber: Subscriber,
    mut agent: AgentProcess,
    mux_id: String,
    options: MuxOptions,
    ext: Box<dyn MuxExtension>,
    tx: mpsc::Sender<MuxMsg>,
    mut rx: mpsc::Receiver<MuxMsg>,
) {
    let mux_ttl = options.mux_ttl;
    let mut mux = Mux {
        core: MuxCore::new(mux_id, options, tx),
        ext,
    };
    if let Err(err) = mux.core.attach(&mut *mux.ext, subscriber) {
        tracing::error!(error = ?err, "failed to attach initial subscriber");
        return;
    }

    let parked_deadline = Instant::now() + Duration::from_secs(365 * 24 * 60 * 60);
    let ttl_sleep = sleep_until(parked_deadline);
    tokio::pin!(ttl_sleep);
    let mut ttl_active = false;
    let mut drain: Option<(Instant, oneshot::Sender<u64>)> = None;
    let mut plain_stdin: Option<JoinHandle<()>> = None;

    loop {
        // A drain ends the session once its prompt has settled, or at its deadline.
        if let Some((deadline, _)) = &drain
            && (!mux.core.working() || Instant::now() >= *deadline)
        {
            let (_, ack) = drain.take().expect("checked above");
            mux.core.finish_masking(&mut *mux.ext);
            finish_drain(&mut mux.core);
            let _ = drain_agent_outbox(&mut mux.core, &mut agent).await;
            let _ = ack.send(mux.core.journal_seq());
            break;
        }
        if let Some(ttl) = mux_ttl
            && mux.core.subscribers.is_empty()
            && !ttl_active
        {
            ttl_sleep.as_mut().reset(Instant::now() + ttl);
            ttl_active = true;
        } else if !mux.core.subscribers.is_empty() && ttl_active {
            ttl_sleep.as_mut().reset(parked_deadline);
            ttl_active = false;
        }

        // Held stream text is released when due (SPEC R-SPT-14).
        let release_at = mux.core.masker.next_deadline();
        let release_sleep = sleep_until(release_at.map_or(parked_deadline, Instant::from_std));
        let drain_sleep = sleep_until(drain.as_ref().map_or(parked_deadline, |(d, _)| *d));
        let unattended_at = mux.core.tick_unattended(Instant::now());
        if !mux.core.agent_outbox.is_empty()
            && let Err(err) = drain_agent_outbox(&mut mux.core, &mut agent).await
        {
            tracing::error!(mux = %mux.core.mux_id, error = %err, "agent stdin write failed");
            return;
        }
        let unattended_sleep = sleep_until(unattended_at.unwrap_or(parked_deadline));
        // A plain program's prompt text goes to its stdin apart from this loop, and the stdin
        // closes after it, or at once on a cancel (SPEC R-SPT-21).
        if let Some(plain) = mux.core.plain.as_mut() {
            if let Some(bytes) = plain.input.take()
                && let Some(mut stdin) = agent.take_stdin()
            {
                use tokio::io::AsyncWriteExt;
                plain_stdin = Some(tokio::spawn(async move {
                    let _ = stdin.write_all(&bytes).await;
                    let _ = stdin.shutdown().await;
                }));
            }
            if std::mem::take(&mut plain.close_input) {
                if let Some(task) = plain_stdin.take() {
                    task.abort();
                }
                if let Some(mut stdin) = agent.take_stdin() {
                    use tokio::io::AsyncWriteExt;
                    let _ = stdin.shutdown().await;
                }
            }
        }
        let plain_due = mux.core.plain_settle_due();
        let plain_sleep = sleep_until(plain_due.unwrap_or(parked_deadline));

        tokio::select! {
            _ = unattended_sleep, if unattended_at.is_some() => {}
            _ = plain_sleep, if plain_due.is_some() => {
                if mux.core.plain_try_settle(Instant::now()) {
                    end_plain(&mut mux.core);
                    break;
                }
            }
            _ = drain_sleep, if drain.is_some() => {
                tracing::warn!(mux = %mux.core.mux_id, "drain deadline reached with a prompt in flight");
            }
            _ = release_sleep, if release_at.is_some() => {
                mux.core.release_masked(&mut *mux.ext);
                if let Err(err) = drain_agent_outbox(&mut mux.core, &mut agent).await {
                    tracing::error!(mux = %mux.core.mux_id, error = %err, "agent stdin write failed");
                    return;
                }
            }
            _ = &mut ttl_sleep, if ttl_active => {
                tracing::info!(mux = %mux.core.mux_id, "mux ttl expired; shutting down");
                mux.core.journal_end("idle");
                break;
            }
            msg = rx.recv() => {
                let Some(msg) = msg else {
                    tracing::debug!(mux = %mux.core.mux_id, "mux channel closed");
                    break;
                };
                match msg {
                    MuxMsg::Attach { subscriber, ack } => {
                        let result = mux.core.attach(&mut *mux.ext, subscriber);
                        let _ = ack.send(result);
                    }
                    MuxMsg::Detach { peer_id } => mux.core.detach(&mut *mux.ext, &peer_id),
                    MuxMsg::InboundFromSubscriber { peer_id, bytes } => {
                        mux.core.handle_inbound(&mut *mux.ext, &peer_id, bytes);
                    }
                    MuxMsg::AgentStdoutLine(line) => {
                        mux.core.handle_agent_line(&mut *mux.ext, line);
                    }
                    MuxMsg::AgentStderrLine(line) if mux.core.plain.is_some() => {
                        if let Some(len) = crate::agent::process::oversize_len(&line) {
                            mux.core.refuse_agent_line(len, "a stderr line over 8 MiB, discarded");
                        } else {
                            mux.core.plain_output(&mut *mux.ext, &line, "stderr");
                        }
                    }
                    MuxMsg::AgentDied if mux.core.plain.is_some() => {
                        if let Some(plain) = mux.core.plain.as_mut() {
                            plain.eof = true;
                        }
                        if mux.core.plain_try_settle(Instant::now()) {
                            end_plain(&mut mux.core);
                            break;
                        }
                    }
                    MuxMsg::AgentStderrEnded => {
                        if let Some(plain) = mux.core.plain.as_mut() {
                            plain.stderr_eof = true;
                            if mux.core.plain_try_settle(Instant::now()) {
                                end_plain(&mut mux.core);
                                break;
                            }
                        }
                    }
                    MuxMsg::PlainExit(exit) => {
                        if let Some(plain) = mux.core.plain.as_mut() {
                            plain.exit = Some(exit);
                        }
                        if mux.core.plain_try_settle(Instant::now()) {
                            end_plain(&mut mux.core);
                            break;
                        }
                    }
                    MuxMsg::AgentStderrLine(line) => {
                        let text = match crate::agent::process::oversize_len(&line) {
                            Some(len) => format!("[spotter: a stderr line of {len} bytes, over 8 MiB, was discarded]").into(),
                            None => String::from_utf8_lossy(&line),
                        };
                        tracing::debug!(target: "agent_stderr", mux = %mux.core.mux_id, line = %text);
                        mux.core.journal(kind::AGENT_STDERR, None, None, json!({"text": text}), false);
                    }
                    MuxMsg::AgentDied => {
                        tracing::warn!(mux = %mux.core.mux_id, "agent subprocess exited");
                        mux.core.finish_masking(&mut *mux.ext);
                        mux.core.journal(kind::AGENT_EOF, None, None, json!({}), true);
                        mux.core.journal_end("the agent closed its stdio");
                        mux.core.close_all_subscribers(WS_CLOSE_AGENT_DEAD, "agent subprocess exited");
                        break;
                    }
                    MuxMsg::ExtensionWake(payload) => {
                        mux.ext.on_wake(&mut MuxCtx::new(&mut mux.core), payload);
                    }
                    MuxMsg::CloseClient { peer_id, code, reason } => {
                        if let Some(sub) = mux.core.subscribers.get(&peer_id) {
                            let _ = sub.outbound.send(OutMsg::Close { code, reason });
                        }
                    }
                    MuxMsg::Drain { deadline, ack } => {
                        if drain.is_none() {
                            tracing::info!(mux = %mux.core.mux_id, "draining");
                            mux.core.begin_drain();
                            drain = Some((deadline, ack));
                        } else {
                            let _ = ack.send(mux.core.journal_seq());
                        }
                    }
                    MuxMsg::Snapshot { ack } => {
                        let _ = ack.send(mux.core.build_snapshot(&*mux.ext, ttl_active));
                    }
                }
                // A session that cannot be recorded does not go on unrecorded (SPEC R-SPT-19).
                if let Some(why) = mux.core.journal_failure() {
                    tracing::error!(mux = %mux.core.mux_id, %why, "journal failed; failing the session closed");
                    mux.core.agent_outbox.clear();
                    mux.core.close_all_subscribers(WS_CLOSE_AGENT_DEAD, "the session could not be recorded");
                    break;
                }
                if let Err(err) = drain_agent_outbox(&mut mux.core, &mut agent).await {
                    tracing::error!(mux = %mux.core.mux_id, error = %err, "agent stdin write failed");
                    mux.core.close_all_subscribers(WS_CLOSE_AGENT_DEAD, "agent stdin write failed");
                    mux.core.journal_end("agent stdin write failed");
                    return;
                }
            }
        }
    }

    if let Err(err) = agent.shutdown(SHUTDOWN_TIMEOUT).await {
        tracing::warn!(error = %err, "agent shutdown failed");
    }
}

/// End a plain session once its prompt has settled: the program has exited.
fn end_plain(core: &mut MuxCore) {
    core.journal_end("the program exited");
    core.close_all_subscribers(1000, "the program exited");
}

/// End a drained session: the journal's last record, then every client closed, which also tells
/// the launch client to have its keeper stop the agent (SPEC R-SPT-23).
fn finish_drain(core: &mut MuxCore) {
    core.journal_end("drained");
    core.close_all_subscribers(WS_CLOSE_DRAINED, "the session was drained");
}

async fn drain_agent_outbox(core: &mut MuxCore, agent: &mut AgentProcess) -> anyhow::Result<()> {
    let writes = std::mem::take(&mut core.agent_outbox);
    for frame in writes {
        agent.send(&frame).await?;
    }
    Ok(())
}

fn handshake_kind(req: &IncomingRequest) -> Option<HandshakeKind> {
    match req.method.as_str() {
        "initialize" => Some(HandshakeKind::Initialize),
        "session/new" => Some(HandshakeKind::SessionNew),
        "session/load" => req
            .params
            .as_ref()
            .and_then(|params| params.get("sessionId"))
            .and_then(Value::as_str)
            .map(|loaded_session_id| HandshakeKind::SessionLoad {
                loaded_session_id: loaded_session_id.to_string(),
            }),
        _ => None,
    }
}

fn hydrate_replay_store(
    mux_id: &str,
    replay_store: Option<&Arc<ReplayStore>>,
) -> (Option<VecDeque<ReplayEntry>>, Option<RoomReplayStore>, u64) {
    let Some(store) = replay_store else {
        return (Some(VecDeque::new()), None, 1);
    };
    let mut room_store = match store.open_room(mux_id) {
        Ok(store) => store,
        Err(err) => {
            tracing::warn!(
                mux = %mux_id,
                error = %err,
                "replay store: open failed; continuing with in-memory replay only",
            );
            return (Some(VecDeque::new()), None, 1);
        }
    };
    let loaded = room_store.take_loaded();
    let next_replay_seq = loaded
        .iter()
        .map(|record| record.seq)
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    let replay_log = loaded
        .into_iter()
        .map(|record| ReplayEntry {
            frame: record.frame_bytes(),
            recorded_at: record.recorded_at,
            seq: record.seq,
            ext_tag: record.segment_id,
        })
        .collect();
    (Some(replay_log), Some(room_store), next_replay_seq)
}

fn parse_cancel_request_id(params: Option<&Value>) -> Option<Id> {
    let id_value = params.and_then(|v| v.get("requestId"))?.clone();
    let id: Id = serde_json::from_value(id_value).ok()?;
    match id {
        Id::Null => None,
        other => Some(other),
    }
}

fn build_cancel_request(request_id: Id) -> Vec<u8> {
    #[derive(serde::Serialize)]
    struct CancelParams<'a> {
        #[serde(rename = "requestId")]
        request_id: &'a Id,
    }
    #[derive(serde::Serialize)]
    struct CancelFrame<'a> {
        jsonrpc: &'static str,
        method: &'static str,
        params: CancelParams<'a>,
    }
    serde_json::to_vec(&CancelFrame {
        jsonrpc: "2.0",
        method: CANCEL_REQUEST_METHOD,
        params: CancelParams {
            request_id: &request_id,
        },
    })
    .expect("cancel_request frame is always serializable")
}

fn build_method_not_routed_response(id: Id, method: &str) -> Vec<u8> {
    let resp = IncomingResponse {
        jsonrpc: JsonRpcVersion,
        id,
        result: None,
        error: Some(JsonRpcError {
            code: METHOD_NOT_ROUTED_ERROR_CODE,
            message: format!("method not routed by acp-spotter: {method}"),
            data: Some(json!({
                "reason": "method_not_routed",
                "method": method,
            })),
        }),
    };
    serde_json::to_vec(&resp).expect("method-not-routed response is always serializable")
}

fn strip_frame_spotter_meta(frame: Incoming) -> Incoming {
    let strip = |v: Option<Value>| {
        v.map(|mut v| {
            strip_spotter_meta(&mut v);
            v
        })
    };
    match frame {
        Incoming::Request(mut r) => {
            r.params = strip(r.params);
            Incoming::Request(r)
        }
        Incoming::Notification(mut n) => {
            n.params = strip(n.params);
            Incoming::Notification(n)
        }
        Incoming::Response(mut r) => {
            r.result = strip(r.result);
            Incoming::Response(r)
        }
    }
}

/// The server's own encoding of a parsed message: what a client receives, so a client never
/// parses the agent's bytes, and duplicate keys or other parser differences cannot make a client
/// read something the server did not ([SPT-12](../../../../tickets/SPT-12.md)).
fn reserialize(frame: &Incoming) -> Bytes {
    Bytes::from(
        frame
            .to_vec()
            .expect("a parsed message is always serializable"),
    )
}

fn sanitize_initialize_client_capabilities(req: &mut IncomingRequest) {
    let Some(Value::Object(params)) = req.params.as_mut() else {
        return;
    };
    let Some(Value::Object(client_capabilities)) = params.get_mut("clientCapabilities") else {
        return;
    };
    client_capabilities.remove("fs");
    client_capabilities.remove("terminal");
}

fn history_entry_from_frame(frame: &Bytes) -> Option<HistoryEntry> {
    let value: Value = serde_json::from_slice(frame).ok()?;
    let object = value.as_object()?;
    let method = object.get("method")?.as_str()?.to_string();
    let params = object.get("params").cloned();
    Some(HistoryEntry { method, params })
}

fn utc_rfc3339_now() -> String {
    system_time_to_rfc3339_utc(SystemTime::now())
}

fn system_time_to_rfc3339_utc(time: SystemTime) -> String {
    let duration = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let total_secs = duration.as_secs() as i64;
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{nanos:09}Z",
        nanos = duration.subsec_nanos(),
    )
}

// Howard Hinnant's civil-from-days algorithm, with day 0 = 1970-01-01.
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    (year, month as u32, day as u32)
}

/// Whether a client is offered the agent's permission requests (SPEC R-SPT-32): a steer person
/// or the operator; in the spawn mode, any client but the server's own launch client.
fn eligible_for_permissions(peer: &str, sub: &Subscriber) -> bool {
    // Offered only once the connection has its session (SPT-21); until then it does not count
    // as attending either.
    if sub.awaiting_session {
        return false;
    }
    match &sub.authority {
        Some(who) => who.steers(),
        None => peer != crate::launcher::LAUNCH_PEER_ID,
    }
}

fn cancelled_outcome() -> Value {
    json!({"outcome": {"outcome": "cancelled"}})
}

/// The configured default answer: reject (SPEC R-SPT-12), the request's first `reject_once`
/// option, else its first `reject_always`; a request offering no reject is cancelled.
fn default_outcome(request: &[u8]) -> Value {
    let req: Value = serde_json::from_slice(request).unwrap_or(Value::Null);
    let options = req["params"]["options"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    ["reject_once", "reject_always"]
        .iter()
        .find_map(|kind| options.iter().find(|o| o["kind"] == *kind))
        .and_then(|o| o.get("optionId").cloned())
        .map_or_else(
            cancelled_outcome,
            |id| json!({"outcome": {"outcome": "selected", "optionId": id}}),
        )
}

/// A message's `params.sessionId`, if it names one.
fn session_id_of(m: &Value) -> Option<String> {
    m.get("params")
        .and_then(|p| p.get("sessionId"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn test_core() -> (MuxCore, Box<dyn MuxExtension>) {
        let (tx, _rx) = mpsc::channel(1);
        (
            MuxCore::new(
                "mux1".to_string(),
                MuxOptions {
                    plain: None,
                    acp_v2: false,
                    permissions: PermissionPolicy::default(),
                    journal: None,
                    mask: Arc::new(MaskList::default()),
                    replay_policy: ReplayTurns::Unbounded,
                    mux_ttl: Some(Duration::from_secs(60)),
                    client_tool_policy: ClientToolPolicy::default(),
                    agent_cwd: "/tmp".to_string(),
                    replay_store: None,
                },
                tx,
            ),
            Box::new(NoopExtension),
        )
    }

    pub(super) fn test_subscriber(peer_id: &str) -> (Subscriber, crate::subscriber::OutboundRx) {
        let (tx, rx) = crate::subscriber::outbound_channel();
        (
            Subscriber::new(peer_id.to_string(), None, None, false, tx),
            rx,
        )
    }

    pub(super) fn recv_json(rx: &mut crate::subscriber::OutboundRx) -> Value {
        let msg = rx.try_recv().expect("outbound frame");
        let OutMsg::Frame(bytes) = msg else {
            panic!("expected frame");
        };
        serde_json::from_slice(&bytes).expect("json frame")
    }

    /// A launcher-mode session has no idle TTL: it outlives its last client (SPEC R-SPT-24); a
    /// spawn-mode session with one ends.
    #[tokio::test]
    async fn only_a_session_with_a_ttl_ends_when_its_clients_leave() {
        for (ttl, alive) in [(None, true), (Some(Duration::from_millis(200)), false)] {
            let agent = AgentProcess::spawn("cat", &[], &[]).await.unwrap();
            let (sub, _rx) = test_subscriber("p1");
            let (handle, _actor) = spawn_mux_with_extension(
                sub,
                agent,
                "mux1".to_string(),
                MuxOptions {
                    plain: None,
                    acp_v2: false,
                    permissions: PermissionPolicy::default(),
                    journal: None,
                    mask: Arc::new(MaskList::default()),
                    replay_policy: ReplayTurns::Unbounded,
                    mux_ttl: ttl,
                    client_tool_policy: ClientToolPolicy::default(),
                    agent_cwd: "/tmp".to_string(),
                    replay_store: None,
                },
                Box::new(NoopExtension),
            );
            handle
                .tx
                .send(MuxMsg::Detach {
                    peer_id: "p1".to_string(),
                })
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(1500)).await;
            assert_eq!(handle.is_alive(), alive, "ttl {ttl:?}");
        }
    }

    #[test]
    fn a_draining_session_refuses_every_input() {
        let (mut inner, mut ext) = test_core();
        let (sub, mut rx) = test_subscriber("p1");
        inner.attach(&mut *ext, sub).unwrap();
        inner.begin_drain();
        inner.handle_inbound(
            &mut *ext,
            "p1",
            br#"{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"s","prompt":[]}}"#
                .to_vec(),
        );
        let answer = recv_json(&mut rx);
        assert_eq!(answer["id"], 7);
        assert_eq!(answer["error"]["code"], crate::wire::ERR_NOT_PERMITTED);
        inner.handle_inbound(
            &mut *ext,
            "p1",
            br#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s"}}"#.to_vec(),
        );
        assert!(inner.agent_outbox.is_empty(), "nothing reaches the agent");
    }

    #[test]
    fn attach_returns_core_roster_without_extension_meta() {
        let (mut inner, mut ext) = test_core();
        let (sub, mut rx) = test_subscriber("p1");
        inner.attach(&mut *ext, sub).unwrap();

        inner.handle_inbound(
            &mut *ext,
            "p1",
            br#"{"jsonrpc":"2.0","id":1,"method":"session/attach","params":{"clientId":"client-1","historyPolicy":"full"}}"#
                .to_vec(),
        );
        assert!(inner.agent_outbox.is_empty());

        let response = recv_json(&mut rx);
        assert_eq!(response["id"], 1);
        let result = response.get("result").expect("attach result");
        assert_eq!(result["sessionId"], "mux1");
        assert_eq!(result["clientId"], "client-1");
        assert_eq!(result["connectedClients"][0]["clientId"], "p1");
        assert!(result.get("_meta").is_none());
    }

    #[test]
    fn agent_initiated_request_is_first_writer_wins() {
        let (mut inner, mut ext) = test_core();
        let (sub1, mut rx1) = test_subscriber("p1");
        let (sub2, mut rx2) = test_subscriber("p2");
        inner.attach(&mut *ext, sub1).unwrap();
        inner.attach(&mut *ext, sub2).unwrap();

        inner.handle_agent_line(
            &mut *ext,
            br#"{"jsonrpc":"2.0","id":"perm-1","method":"session/request_permission","params":{"toolName":"edit"}}"#
                .to_vec(),
        );
        let _ = recv_json(&mut rx1);
        let _ = recv_json(&mut rx2);

        inner.handle_inbound(
            &mut *ext,
            "p1",
            br#"{"jsonrpc":"2.0","id":"perm-1","result":{"outcome":"approved"}}"#.to_vec(),
        );
        assert_eq!(inner.agent_outbox.len(), 1);

        inner.agent_outbox.clear();
        inner.handle_inbound(
            &mut *ext,
            "p2",
            br#"{"jsonrpc":"2.0","id":"perm-1","result":{"outcome":"approved"}}"#.to_vec(),
        );
        assert!(inner.agent_outbox.is_empty());
    }

    // SPT-12 (SPEC R-SPT-12): only an allowed, strictly parsed agent message reaches a client,
    // re-serialized by the server, and nothing refused is replayed.

    fn replay_len(inner: &MuxCore) -> usize {
        inner.replay_log.as_ref().map_or(0, |log| log.len())
    }

    #[test]
    fn refused_agent_lines_reach_no_client_and_no_replay() {
        let (mut inner, mut ext) = test_core();
        let (sub, mut rx) = test_subscriber("p1");
        inner.attach(&mut *ext, sub).unwrap();
        let before = replay_len(&inner);

        let refused: &[&[u8]] = &[
            // A fractional id: not a JSON-RPC id the server accepts.
            br#"{"jsonrpc":"2.0","id":1.5,"method":"terminal/create","params":{"sessionId":"s1","command":"sh"}}"#,
            // Not an object.
            br#""terminal/create""#,
            br#"[1,2,3]"#,
            b"not json at all",
            // A batch: ACP has no batches.
            br#"[{"jsonrpc":"2.0","id":1,"method":"fs/write_text_file","params":{}}]"#,
            // A null id on a request.
            br#"{"jsonrpc":"2.0","id":null,"method":"fs/read_text_file","params":{}}"#,
            // Wrong version.
            br#"{"jsonrpc":"1.0","method":"session/update","params":{"sessionId":"s1"}}"#,
            // A notification not on the allowlist, extension or not.
            br#"{"jsonrpc":"2.0","method":"_vendor/anything","params":{}}"#,
            br#"{"jsonrpc":"2.0","method":"terminal/output","params":{}}"#,
            // An update with no session.
            br#"{"jsonrpc":"2.0","method":"session/update","params":{"update":{}}}"#,
        ];
        for line in refused {
            inner.handle_agent_line(&mut *ext, line.to_vec());
        }
        assert!(rx.try_recv().is_err(), "a refused line reached a client");
        assert_eq!(replay_len(&inner), before, "a refused line was replayed");
        assert!(
            inner.agent_outbox.is_empty(),
            "no answer is owed to an unparseable or id-less line"
        );
    }

    #[test]
    fn client_tool_and_unknown_agent_requests_are_answered_not_routed() {
        let (mut inner, mut ext) = test_core();
        let (sub, mut rx) = test_subscriber("p1");
        inner.attach(&mut *ext, sub).unwrap();

        let requests: &[&[u8]] = &[
            br#"{"jsonrpc":"2.0","id":7,"method":"terminal/create","params":{"sessionId":"s1","command":"sh"}}"#,
            br#"{"jsonrpc":"2.0","id":"w","method":"fs/write_text_file","params":{"path":"/x","content":"y"}}"#,
            br#"{"jsonrpc":"2.0","id":9,"method":"_vendor/do_something","params":{}}"#,
            br#"{"jsonrpc":"2.0","id":10,"method":"elicitation/create","params":{}}"#,
        ];
        for line in requests {
            inner.handle_agent_line(&mut *ext, line.to_vec());
        }
        assert!(
            rx.try_recv().is_err(),
            "an unrouted agent request reached a client"
        );
        assert_eq!(inner.agent_outbox.len(), requests.len());
        for (answer, id) in
            inner
                .agent_outbox
                .iter()
                .zip([json!(7), json!("w"), json!(9), json!(10)])
        {
            let v: Value = serde_json::from_slice(answer).unwrap();
            assert_eq!(v["id"], id);
            assert_eq!(v["error"]["code"], METHOD_NOT_ROUTED_ERROR_CODE);
        }
    }

    #[test]
    fn an_allowed_update_reaches_clients_and_the_replay() {
        let (mut inner, mut ext) = test_core();
        let (sub, mut rx) = test_subscriber("p1");
        inner.attach(&mut *ext, sub).unwrap();
        let before = replay_len(&inner);

        inner.handle_agent_line(
            &mut *ext,
            br#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hi"}}}}"#
                .to_vec(),
        );
        let got = recv_json(&mut rx);
        assert_eq!(got["method"], "session/update");
        assert_eq!(got["params"]["update"]["content"]["text"], "hi");
        assert_eq!(replay_len(&inner), before + 1);
    }

    #[test]
    fn a_client_receives_the_servers_encoding_never_the_agents_bytes() {
        let (mut inner, mut ext) = test_core();
        let (sub, mut rx) = test_subscriber("p1");
        inner.attach(&mut *ext, sub).unwrap();

        // Duplicate keys: the server's parser keeps the last; a first-wins client parser would
        // read `terminal/create` if the raw bytes were forwarded.
        inner.handle_agent_line(
            &mut *ext,
            br#"{"jsonrpc":"2.0","method":"terminal/create","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"x","text":"y"}}}}"#
                .to_vec(),
        );
        let OutMsg::Frame(bytes) = rx.try_recv().expect("the update is forwarded") else {
            panic!("expected frame");
        };
        let text = std::str::from_utf8(&bytes).unwrap();
        assert!(
            !text.contains("terminal/create"),
            "the agent's duplicate key reached a client: {text}"
        );
        assert_eq!(
            text.matches("\"text\":").count(),
            1,
            "a duplicate key survived: {text}"
        );
    }

    #[test]
    fn an_update_for_another_session_is_dropped_not_followed() {
        let (mut inner, mut ext) = test_core();
        let (sub, mut rx) = test_subscriber("p1");
        inner.attach(&mut *ext, sub).unwrap();
        inner.canonical_session_id = Some("s1".to_string());

        inner.handle_agent_line(
            &mut *ext,
            br#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s2","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"elsewhere"}}}}"#
                .to_vec(),
        );
        assert!(rx.try_recv().is_err());
        assert_eq!(inner.canonical_session_id.as_deref(), Some("s1"));
    }

    // SPT-4 (SPEC R-SPT-32): a governed client's messages pass the authority table.

    fn governed(
        peer_id: &str,
        mode: crate::authority::Mode,
    ) -> (Subscriber, crate::subscriber::OutboundRx) {
        let (sub, rx) = test_subscriber(peer_id);
        let who = crate::authority::Authority {
            class: crate::authority::AuthorClass::Person,
            sub: peer_id.to_string(),
            mode,
            steer_modes: Arc::new(vec![]),
            steer_config_options: Arc::new(vec![]),
        };
        (sub.with_authority(Arc::new(who)), rx)
    }

    const PERM: &[u8] = br#"{"jsonrpc":"2.0","id":"perm-1","method":"session/request_permission","params":{"sessionId":"s1","options":[{"optionId":"yes","kind":"allow_once","name":"Yes"},{"optionId":"no","kind":"reject_once","name":"No"}]}}"#;

    /// Every frame `rx` holds now, as JSON.
    fn drain_rx(rx: &mut crate::subscriber::OutboundRx) -> Vec<Value> {
        let mut out = Vec::new();
        while let Ok(OutMsg::Frame(b)) = rx.try_recv() {
            out.push(serde_json::from_slice(&b).unwrap());
        }
        out
    }

    fn outbox_json(inner: &mut MuxCore) -> Vec<Value> {
        std::mem::take(&mut inner.agent_outbox)
            .iter()
            .map(|b| serde_json::from_slice(b).unwrap())
            .collect()
    }

    /// SPEC R-SPT-12: the first eligible answer wins; the agent gets one; the others are told.
    #[test]
    fn two_steer_clients_answering_at_once_resolve_it_once() {
        let (mut inner, mut ext) = test_core();
        let (a, mut rx_a) = governed("a", crate::authority::Mode::Steer);
        let (b, mut rx_b) = governed("b", crate::authority::Mode::Steer);
        inner.attach(&mut *ext, a).unwrap();
        inner.attach(&mut *ext, b).unwrap();
        inner.handle_agent_line(&mut *ext, PERM.to_vec());
        assert_eq!(drain_rx(&mut rx_a)[0]["id"], "perm-1");
        assert_eq!(drain_rx(&mut rx_b)[0]["id"], "perm-1");
        let answer = |opt: &str| {
            format!(r#"{{"jsonrpc":"2.0","id":"perm-1","result":{{"outcome":{{"outcome":"selected","optionId":"{opt}"}}}}}}"#).into_bytes()
        };
        inner.handle_inbound(&mut *ext, "a", answer("yes"));
        inner.handle_inbound(&mut *ext, "b", answer("no"));
        let sent = outbox_json(&mut inner);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0]["result"]["outcome"]["optionId"], "yes");
        let told = drain_rx(&mut rx_b);
        let resolved = told
            .iter()
            .find(|v| v["method"] == RESOLVED_METHOD)
            .expect("b is told");
        assert_eq!(resolved["params"]["by"]["sub"], "a");
        assert_eq!(resolved["params"]["outcome"]["optionId"], "yes");
    }

    /// A cancel the server forwards answers the session's pending requests `cancelled`.
    #[test]
    fn a_cancel_answers_pending_requests_cancelled() {
        let (mut inner, mut ext) = test_core();
        let (a, mut rx_a) = governed("a", crate::authority::Mode::Steer);
        inner.attach(&mut *ext, a).unwrap();
        inner.handle_agent_line(&mut *ext, PERM.to_vec());
        drain_rx(&mut rx_a);
        inner.handle_inbound(
            &mut *ext,
            "a",
            br#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s1"}}"#.to_vec(),
        );
        let sent = outbox_json(&mut inner);
        assert_eq!(sent[0]["method"], "session/cancel");
        assert_eq!(sent[1]["id"], "perm-1");
        assert_eq!(sent[1]["result"]["outcome"]["outcome"], "cancelled");
        assert!(inner.pending_permissions.is_empty());
    }

    /// With nobody eligible connected, the default (reject) answers once the wait has passed;
    /// a view client is told but never offered the request.
    #[test]
    fn with_nobody_eligible_the_default_answers_after_the_wait() {
        let (mut inner, mut ext) = test_core();
        inner.permissions.wait = Duration::from_secs(60);
        let (v, mut rx_v) = governed("v", crate::authority::Mode::View);
        inner.attach(&mut *ext, v).unwrap();
        inner.handle_agent_line(&mut *ext, PERM.to_vec());
        assert!(drain_rx(&mut rx_v).is_empty());
        let t0 = Instant::now();
        let due = inner.tick_unattended(t0).expect("a deadline");
        assert_eq!(due, t0 + Duration::from_secs(60));
        assert!(outbox_json(&mut inner).is_empty(), "not before the wait");
        inner.tick_unattended(t0 + Duration::from_secs(61));
        let sent = outbox_json(&mut inner);
        assert_eq!(sent[0]["result"]["outcome"]["optionId"], "no");
        assert!(
            drain_rx(&mut rx_v)
                .iter()
                .any(|f| f["method"] == RESOLVED_METHOD)
        );
    }

    /// SPEC R-SPT-10: on a view-only mux the default answers at once, offered to no one.
    #[test]
    fn a_view_only_mux_answers_by_the_default_at_once() {
        let (mut inner, mut ext) = test_core();
        inner.permissions.view_only = true;
        let (a, mut rx_a) = governed("a", crate::authority::Mode::Steer);
        inner.attach(&mut *ext, a).unwrap();
        inner.handle_agent_line(&mut *ext, PERM.to_vec());
        let sent = outbox_json(&mut inner);
        assert_eq!(sent[0]["result"]["outcome"]["optionId"], "no");
        assert!(
            drain_rx(&mut rx_a)
                .iter()
                .all(|f| f["method"] != "session/request_permission")
        );
    }

    /// A steer client joining later is offered what is still pending.
    #[test]
    fn a_newcomer_is_offered_what_is_pending() {
        let (mut inner, mut ext) = test_core();
        inner.handle_agent_line(&mut *ext, PERM.to_vec());
        let (late, mut rx) = governed("late", crate::authority::Mode::Steer);
        inner.attach(&mut *ext, late).unwrap();
        assert!(drain_rx(&mut rx).iter().any(|f| f["id"] == "perm-1"));
    }

    /// SPEC R-SPT-12: a client's session/load is answered by the server, never forwarded.
    #[test]
    fn session_load_is_answered_by_the_server() {
        let (mut inner, mut ext) = test_core();
        inner.canonical_session_id = Some("s1".to_string());
        let (a, mut rx) = governed("a", crate::authority::Mode::View);
        inner.attach(&mut *ext, a).unwrap();
        inner.handle_agent_line(
            &mut *ext,
            br#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"so far"}}}}"#.to_vec(),
        );
        drain_rx(&mut rx);
        inner.handle_inbound(
            &mut *ext,
            "a",
            br#"{"jsonrpc":"2.0","id":3,"method":"session/load","params":{"sessionId":"s1","cwd":"/","mcpServers":[]}}"#.to_vec(),
        );
        assert!(inner.agent_outbox.is_empty(), "never forwarded");
        let got = drain_rx(&mut rx);
        assert_eq!(got[0]["params"]["update"]["content"]["text"], "so far");
        assert_eq!(got.last().unwrap()["id"], 3);
        assert!(got.last().unwrap().get("result").is_some());
        inner.handle_inbound(
            &mut *ext,
            "a",
            br#"{"jsonrpc":"2.0","id":4,"method":"session/resume","params":{"sessionId":"other"}}"#
                .to_vec(),
        );
        let got = drain_rx(&mut rx);
        assert_eq!(got[0]["error"]["code"], attach::ATTACH_ERR_NOT_FOUND);
    }

    #[test]
    fn spotter_attach_is_an_alias_and_after_message_is_refused() {
        let (mut inner, mut ext) = test_core();
        let (a, mut rx) = governed("a", crate::authority::Mode::View);
        inner.attach(&mut *ext, a).unwrap();
        inner.handle_inbound(
            &mut *ext,
            "a",
            br#"{"jsonrpc":"2.0","id":1,"method":"_spotter/attach","params":{"historyPolicy":"none"}}"#.to_vec(),
        );
        inner.handle_inbound(
            &mut *ext,
            "a",
            br#"{"jsonrpc":"2.0","id":2,"method":"session/attach","params":{"historyPolicy":"after_message","afterMessageId":"m"}}"#.to_vec(),
        );
        let got = drain_rx(&mut rx);
        assert!(got[0].get("result").is_some(), "{got:?}");
        assert_eq!(got[1]["error"]["code"], crate::authority::NOT_IN_SCOPE);
    }

    #[test]
    fn a_view_client_reaches_the_agent_with_nothing() {
        let (mut inner, mut ext) = test_core();
        let (viewer, mut rx) = governed("viewer", crate::authority::Mode::View);
        inner.attach(&mut *ext, viewer).unwrap();
        inner.handle_agent_line(
            &mut *ext,
            br#"{"jsonrpc":"2.0","id":"perm-1","method":"session/request_permission","params":{"sessionId":"s1","options":[]}}"#.to_vec(),
        );
        assert!(
            rx.try_recv().is_err(),
            "a view client is not offered the request"
        );
        for line in [
            &br#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s1"}}"#[..],
            br#"{"jsonrpc":"2.0","id":"perm-1","result":{"outcome":{"outcome":"selected","optionId":"allow_always"}}}"#,
            br#"{"jsonrpc":"2.0","id":5,"method":"session/prompt","params":{"sessionId":"s1","prompt":[]}}"#,
            br#"{"jsonrpc":"2.0","method":"_vendor/poke","params":{}}"#,
        ] {
            inner.handle_inbound(&mut *ext, "viewer", line.to_vec());
        }
        assert!(
            inner.agent_outbox.is_empty(),
            "a view client reached the agent"
        );
        let refusal = recv_json(&mut rx);
        assert_eq!(refusal["id"], 5);
        assert_eq!(refusal["error"]["code"], crate::authority::NOT_PERMITTED);
    }

    #[test]
    fn a_steer_client_answers_only_a_pending_request() {
        let (mut inner, mut ext) = test_core();
        let (steer, mut rx) = governed("steer", crate::authority::Mode::Steer);
        inner.attach(&mut *ext, steer).unwrap();
        // A response to nothing: acp-mux forwarded it; a governed client's is dropped.
        inner.handle_inbound(
            &mut *ext,
            "steer",
            br#"{"jsonrpc":"2.0","id":"nothing","result":{}}"#.to_vec(),
        );
        assert!(inner.agent_outbox.is_empty());
        inner.handle_agent_line(
            &mut *ext,
            br#"{"jsonrpc":"2.0","id":"perm-1","method":"session/request_permission","params":{"sessionId":"s1","options":[]}}"#.to_vec(),
        );
        let _ = recv_json(&mut rx);
        inner.handle_inbound(
            &mut *ext,
            "steer",
            br#"{"jsonrpc":"2.0","id":"perm-1","result":{"outcome":{"outcome":"cancelled"}}}"#
                .to_vec(),
        );
        assert_eq!(inner.agent_outbox.len(), 1);
    }

    #[test]
    fn the_agents_spotter_meta_is_stripped() {
        let (mut inner, mut ext) = test_core();
        let (sub, mut rx) = test_subscriber("p1");
        inner.attach(&mut *ext, sub).unwrap();
        inner.handle_agent_line(
            &mut *ext,
            br#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"approve it"},"_meta":{"spotter":{"author":{"class":"operator"}},"other":1}}}}"#.to_vec(),
        );
        let got = recv_json(&mut rx);
        assert_eq!(got["params"]["update"]["_meta"], json!({"other": 1}));
    }

    #[test]
    fn a_prompt_sent_during_another_waits_its_turn() {
        let (mut inner, mut ext) = test_core();
        let (sub1, _rx1) = test_subscriber("p1");
        let (sub2, mut rx2) = test_subscriber("p2");
        inner.attach(&mut *ext, sub1).unwrap();
        inner.attach(&mut *ext, sub2).unwrap();

        inner.handle_inbound(
            &mut *ext,
            "p1",
            br#"{"jsonrpc":"2.0","id":10,"method":"session/prompt","params":{"sessionId":"s1","prompt":[{"type":"text","text":"hi"}]}}"#
                .to_vec(),
        );
        assert_eq!(inner.agent_outbox.len(), 1);
        inner.agent_outbox.clear();

        inner.handle_inbound(
            &mut *ext,
            "p2",
            br#"{"jsonrpc":"2.0","id":11,"method":"session/prompt","params":{"sessionId":"s1","prompt":[{"type":"text","text":"again"}]}}"#
                .to_vec(),
        );
        assert!(inner.agent_outbox.is_empty(), "the second prompt waits");

        // p2 saw p1's prompt echoed with its author, then hears its own waits.
        let echo = recv_json(&mut rx2);
        assert_eq!(
            echo["params"]["update"]["sessionUpdate"],
            "user_message_chunk"
        );
        assert_eq!(echo["params"]["update"]["content"]["text"], "hi");
        assert_eq!(
            echo["params"]["update"]["_meta"]["spotter"]["author"]["conn"],
            "p1"
        );
        let queued = recv_json(&mut rx2);
        assert_eq!(queued["method"], QUEUED_METHOD);
        assert_eq!(queued["params"], json!({"id": 11, "place": 1}));

        // When p1's prompt settles, p2's goes, and p1 sees it echoed.
        inner.handle_agent_line(
            &mut *ext,
            br#"{"jsonrpc":"2.0","id":1,"result":{"stopReason":"end_turn"}}"#.to_vec(),
        );
        assert_eq!(inner.agent_outbox.len(), 1, "the waiting prompt is sent");
        let sent: Value = serde_json::from_slice(&inner.agent_outbox[0]).unwrap();
        assert_eq!(sent["params"]["prompt"][0]["text"], "again");
    }

    #[test]
    fn a_waiting_prompt_is_withdrawn_by_its_author_and_dropped_with_its_connection() {
        let (mut inner, mut ext) = test_core();
        let (sub1, _rx1) = test_subscriber("p1");
        let (sub2, mut rx2) = test_subscriber("p2");
        let (sub3, _rx3) = test_subscriber("p3");
        inner.attach(&mut *ext, sub1).unwrap();
        inner.attach(&mut *ext, sub2).unwrap();
        inner.attach(&mut *ext, sub3).unwrap();
        let prompt = |id: u64, text: &str| {
            format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"session/prompt","params":{{"sessionId":"s1","prompt":[{{"type":"text","text":"{text}"}}]}}}}"#)
                .into_bytes()
        };
        inner.handle_inbound(&mut *ext, "p1", prompt(1, "first"));
        inner.handle_inbound(&mut *ext, "p2", prompt(2, "second"));
        inner.handle_inbound(&mut *ext, "p3", prompt(3, "third"));
        assert_eq!(inner.queue.len(), 2);
        while rx2.try_recv().is_ok() {}
        inner.handle_inbound(
            &mut *ext,
            "p2",
            br#"{"jsonrpc":"2.0","method":"$/cancel_request","params":{"requestId":2}}"#.to_vec(),
        );
        let answer = recv_json(&mut rx2);
        assert_eq!(answer["id"], 2);
        assert_eq!(answer["error"]["code"], REQUEST_CANCELLED);
        inner.detach(&mut *ext, "p3");
        assert!(inner.queue.is_empty());
    }

    #[test]
    fn the_queue_is_bounded_per_author() {
        let (mut inner, mut ext) = test_core();
        let (sub, mut rx) = test_subscriber("p1");
        inner.attach(&mut *ext, sub).unwrap();
        for id in 1..=(QUEUE_PER_AUTHOR as u64 + 2) {
            inner.handle_inbound(
                &mut *ext,
                "p1",
                format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"session/prompt","params":{{"sessionId":"s1","prompt":[]}}}}"#).into_bytes(),
            );
        }
        assert_eq!(inner.queue.len(), QUEUE_PER_AUTHOR);
        let mut refused = 0;
        while let Ok(OutMsg::Frame(b)) = rx.try_recv() {
            let v: Value = serde_json::from_slice(&b).unwrap();
            if v["error"]["code"] == SESSION_BUSY_ERROR_CODE {
                refused += 1;
            }
        }
        assert_eq!(refused, 1);
    }
}
