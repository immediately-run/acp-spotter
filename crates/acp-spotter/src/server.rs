//! HTTP + WebSocket surface for the standalone ACP multiplexer.

use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{
        Query, State, WebSocketUpgrade,
        ws::{CloseFrame, Message, Utf8Bytes, WebSocket},
    },
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use futures::stream::{SplitSink, SplitStream};
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use serde::Serialize;
use tokio::sync::mpsc;

use crate::authority::{AuthorClass, Authority, Mode};
use crate::join::JoinVerifier;
use crate::mux::registry::{ControlPlaneSessionListError, MuxRegistry, RegistryError};
use crate::mux::{MuxMsg, MuxSnapshot};
use crate::subscriber::{OutMsg, Subscriber};

const MUX_ID_MAX_LEN: usize = 128;

pub const CLOSE_CODE_BAD_QUERY: u16 = 4400;
pub const CLOSE_CODE_PEER_CONFLICT: u16 = 4409;
pub const CLOSE_CODE_INTERNAL: u16 = 1011;
/// The session is not running yet (launcher mode, before the launch): try again later.
pub const CLOSE_CODE_TRY_AGAIN: u16 = 1013;

/// WebSocket close codes for joins (SPEC R-SPT-28).
pub const CLOSE_CODE_JOIN_REFUSED: u16 = 4401;
pub const CLOSE_CODE_JOIN_EXPIRED: u16 = 4408;
/// The largest frame a client may send (SPEC R-SPT-29), and the close for one that is larger.
pub const CLIENT_FRAME_MAX: usize = 1024 * 1024;
pub const CLOSE_CODE_TOO_BIG: u16 = 4413;
/// Past this the WebSocket layer itself refuses a message, so none is ever held whole.
const WS_MESSAGE_MAX: usize = 16 * 1024 * 1024;
/// Person connections at once, joined or still in their join window (SPEC R-SPT-29).
pub const PERSON_CONNECTIONS_MAX: usize = 32;

/// A counted connection slot, given back when dropped.
pub struct Slot(Arc<std::sync::atomic::AtomicUsize>);

impl Slot {
    /// Take a slot of `max`, or `None` when they are all taken.
    pub fn take(count: &Arc<std::sync::atomic::AtomicUsize>, max: usize) -> Option<Slot> {
        use std::sync::atomic::Ordering;
        let mut now = count.load(Ordering::Acquire);
        loop {
            if now >= max {
                return None;
            }
            match count.compare_exchange(now, now + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return Some(Slot(Arc::clone(count))),
                Err(seen) => now = seen,
            }
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// How long a client has to send its join (SPEC R-SPT-9).
pub const JOIN_WINDOW: std::time::Duration = std::time::Duration::from_secs(5);

/// Launcher mode's people: who may join, and as what ([SPT-4](../../../tickets/SPT-4.md); SPEC
/// R-SPT-9, R-SPT-10).
pub struct PersonJoins {
    pub verifier: JoinVerifier,
    pub view_only: bool,
    pub steer_modes: Arc<Vec<String>>,
    pub steer_config_options: Arc<Vec<String>>,
    pub connections: std::sync::atomic::AtomicU64,
    /// Person connections open now, for R-SPT-29's cap.
    pub open: Arc<std::sync::atomic::AtomicUsize>,
}

#[derive(Clone)]
pub struct AppState {
    pub registry: Arc<MuxRegistry>,
    /// Launcher mode: every WebSocket client presents a join. `None` keeps acp-mux's open attach
    /// (spawn mode, for local use).
    pub joins: Option<Arc<PersonJoins>>,
}

impl AppState {
    pub fn new(registry: Arc<MuxRegistry>) -> Self {
        Self {
            registry,
            joins: None,
        }
    }

    pub fn launcher(registry: Arc<MuxRegistry>, joins: Arc<PersonJoins>) -> Self {
        Self {
            registry,
            joins: Some(joins),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct AttachQuery {
    pub mux: Option<String>,
    /// A join in the URL is refused (SPEC R-SPT-9): it would land in logs.
    pub join: Option<String>,
    pub token: Option<String>,
    pub peer_id: Option<String>,
    pub peer_name: Option<String>,
    pub role: Option<String>,
    pub replay: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SessionDiscoveryQuery {
    pub cwd: Option<String>,
}

/// Launcher mode's HTTP surface: exactly `/acp` and `/healthz` (SPEC R-SPT-7;
/// [SPT-3](../../../tickets/SPT-3.md)). No route spawns an agent or lists sessions.
pub fn launcher_router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/acp", get(acp_attach))
        .with_state(state)
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/acp", get(acp_attach))
        .route("/acp/sessions", get(acp_sessions))
        .route("/debug/sessions", get(debug_sessions))
        .with_state(state)
}

async fn healthz() -> &'static str {
    "ok\n"
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DebugSessionsResponse {
    muxes: Vec<MuxSnapshot>,
    mux_count: usize,
}

async fn debug_sessions(State(state): State<AppState>) -> impl IntoResponse {
    let muxes = state.registry.snapshot().await;
    let count = muxes.len();
    Json(DebugSessionsResponse {
        muxes,
        mux_count: count,
    })
}

#[derive(Serialize)]
struct ErrorResponse {
    error: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    details: Option<String>,
}

async fn acp_sessions(
    State(state): State<AppState>,
    Query(q): Query<SessionDiscoveryQuery>,
) -> Response {
    match state.registry.list_sessions_control_plane(q.cwd).await {
        Ok(result) => (StatusCode::OK, Json(result)).into_response(),
        Err(err) => control_plane_error_response(err),
    }
}

fn control_plane_error_response(err: ControlPlaneSessionListError) -> Response {
    let (status, error, details) = match err {
        ControlPlaneSessionListError::AgentCmdMissing => (
            StatusCode::SERVICE_UNAVAILABLE,
            "agent command not configured",
            None,
        ),
        other => (
            StatusCode::BAD_GATEWAY,
            "agent session/list failed",
            Some(other.to_string()),
        ),
    };
    (status, Json(ErrorResponse { error, details })).into_response()
}

async fn acp_attach(
    State(state): State<AppState>,
    Query(q): Query<AttachQuery>,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    ws.max_message_size(WS_MESSAGE_MAX)
        .max_frame_size(WS_MESSAGE_MAX)
        .on_upgrade(move |socket| handle_attach(state, q, socket))
}

async fn handle_attach(state: AppState, q: AttachQuery, mut socket: WebSocket) {
    if let Some(joins) = state.joins.clone() {
        return handle_join(state, joins, q, socket).await;
    }
    let validated = match validate(&q) {
        Ok(v) => v,
        Err(reason) => {
            tracing::warn!(reason, "rejecting WS upgrade: bad query");
            close_with(&mut socket, CLOSE_CODE_BAD_QUERY, reason).await;
            return;
        }
    };
    let ValidatedAttach {
        mux,
        peer_id,
        peer_name,
        role,
        skip_legacy_replay,
    } = validated;

    let (outbound_tx, outbound_rx) = crate::subscriber::outbound_channel();
    let subscriber = Subscriber::new(
        peer_id.clone(),
        peer_name,
        role,
        skip_legacy_replay,
        outbound_tx,
    );

    let Some(handle) = attach_or_close(&state, &mux, &peer_id, subscriber, &mut socket).await
    else {
        return;
    };
    tracing::info!(%mux, %peer_id, "subscriber attached");
    run_connection(handle, socket, outbound_rx, peer_id, mux).await;
}

/// A launcher-mode client: its first frame is its join, and nothing reaches it, nor changes the
/// roster, until the join verifies (SPEC R-SPT-9; [SPT-4](../../../tickets/SPT-4.md)).
async fn handle_join(
    state: AppState,
    joins: Arc<PersonJoins>,
    q: AttachQuery,
    mut socket: WebSocket,
) {
    // A person's slot is taken before the join is read, so peers holding their join window
    // count too, and is held for the connection's life (SPEC R-SPT-29).
    let Some(_slot) = Slot::take(&joins.open, PERSON_CONNECTIONS_MAX) else {
        close_with(&mut socket, CLOSE_CODE_TRY_AGAIN, "too many connections").await;
        return;
    };
    if q.join.is_some() || q.token.is_some() {
        close_with(
            &mut socket,
            CLOSE_CODE_JOIN_REFUSED,
            "a join in the URL is refused",
        )
        .await;
        return;
    }
    let Some(mux) = q.mux.clone().filter(|m| is_valid_mux_id(m)) else {
        close_with(&mut socket, CLOSE_CODE_BAD_QUERY, "missing or invalid ?mux").await;
        return;
    };
    let token = match tokio::time::timeout(JOIN_WINDOW, socket.recv()).await {
        Ok(Some(Ok(Message::Text(text)))) if text.len() <= crate::join::MAX_FRAME_BYTES => {
            serde_json::from_str::<serde_json::Value>(text.as_str())
                .ok()
                .and_then(|v| {
                    v.get("_spotter/join")
                        .and_then(|t| t.as_str())
                        .map(str::to_string)
                })
        }
        _ => None,
    };
    let Some(token) = token else {
        close_with(
            &mut socket,
            CLOSE_CODE_JOIN_REFUSED,
            "no join in the first frame",
        )
        .await;
        return;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let join = match joins.verifier.verify(&token, now) {
        Ok(join) => join,
        Err(err) => {
            tracing::warn!(error = %err, "join refused");
            close_with(&mut socket, CLOSE_CODE_JOIN_REFUSED, "join refused").await;
            return;
        }
    };
    let mode = if joins.view_only {
        Mode::View
    } else {
        join.mode
    };
    let n = joins
        .connections
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // The label is the server's, from the join's subject (SPEC R-SPT-8); the query's are ignored.
    let peer_id = format!("{}#{n}", join.sub);
    let authority = Arc::new(Authority {
        class: AuthorClass::Person,
        sub: join.sub.clone(),
        mode,
        steer_modes: Arc::clone(&joins.steer_modes),
        steer_config_options: Arc::clone(&joins.steer_config_options),
    });
    let (outbound_tx, outbound_rx) = crate::subscriber::outbound_channel();
    let expire_tx = outbound_tx.clone();
    let subscriber = Subscriber::new(
        peer_id.clone(),
        Some(join.sub.clone()),
        Some(match mode {
            Mode::View => "view".to_string(),
            Mode::Steer => "steer".to_string(),
        }),
        q.replay.as_deref() == Some("skip"),
        outbound_tx,
    )
    .with_authority(authority);
    let Some(handle) = attach_or_close(&state, &mux, &peer_id, subscriber, &mut socket).await
    else {
        return;
    };
    tracing::info!(%mux, %peer_id, ?mode, "person joined");
    // A connection ends with its join (SPEC R-SPT-9).
    let until_exp = join.exp.saturating_sub(now);
    let expiry = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(until_exp)).await;
        let _ = expire_tx.send(OutMsg::Close {
            code: CLOSE_CODE_JOIN_EXPIRED,
            reason: "join expired".to_string(),
        });
    });
    run_connection(handle, socket, outbound_rx, peer_id, mux).await;
    expiry.abort();
}

/// Attach to the registry, or close the socket with the code the failure calls for.
async fn attach_or_close(
    state: &AppState,
    mux: &str,
    peer_id: &str,
    subscriber: Subscriber,
    socket: &mut WebSocket,
) -> Option<crate::mux::MuxHandle> {
    let (code, reason) = match state.registry.attach(mux, subscriber).await {
        Ok(h) => return Some(h),
        Err(RegistryError::PeerIdInUse) => {
            tracing::warn!(%mux, %peer_id, "peer_id collision");
            (
                CLOSE_CODE_PEER_CONFLICT,
                "peer_id already attached to this mux",
            )
        }
        Err(RegistryError::AgentCmdMissing) => {
            tracing::error!("attach refused: --agent-cmd not configured");
            (CLOSE_CODE_INTERNAL, "server has no --agent-cmd configured")
        }
        Err(RegistryError::AgentSpawn(err)) => {
            tracing::error!(error = %err, "agent spawn failed");
            (CLOSE_CODE_INTERNAL, "agent spawn failed")
        }
        Err(RegistryError::ActorUnreachable) => {
            tracing::error!("mux actor unreachable mid-attach");
            (CLOSE_CODE_INTERNAL, "mux unreachable")
        }
        Err(RegistryError::UnknownMux) => (CLOSE_CODE_BAD_QUERY, "unknown mux id"),
        Err(RegistryError::NotReady | RegistryError::AlreadyLaunched) => {
            (CLOSE_CODE_TRY_AGAIN, "session not running")
        }
    };
    close_with(socket, code, reason).await;
    None
}

async fn run_connection(
    handle: crate::mux::MuxHandle,
    socket: WebSocket,
    outbound_rx: crate::subscriber::OutboundRx,
    peer_id: String,
    mux: String,
) {
    let (ws_sink, ws_stream) = socket.split();
    let in_mux_tx = handle.tx.clone();
    let in_closer = handle.clone();
    let in_peer_id = peer_id.clone();
    let out_peer_id = peer_id.clone();
    let in_mux = mux.clone();
    let out_mux = mux.clone();

    tokio::select! {
        _ = ws_in_task(ws_stream, in_peer_id, in_mux_tx, in_mux, in_closer) => {},
        _ = ws_out_task(ws_sink, outbound_rx, out_peer_id, out_mux) => {},
    }

    let _ = handle
        .tx
        .send(MuxMsg::Detach {
            peer_id: peer_id.clone(),
        })
        .await;
    tracing::debug!(%mux, %peer_id, "ws handler exiting");
}

async fn ws_in_task(
    mut ws_stream: SplitStream<WebSocket>,
    peer_id: String,
    mux_tx: mpsc::Sender<MuxMsg>,
    mux: String,
    handle: crate::mux::MuxHandle,
) {
    while let Some(msg) = ws_stream.next().await {
        // A frame over the bound closes the client (SPEC R-SPT-29): the close goes out through
        // its own queue, and this side waits for the writer to send it.
        let size = match &msg {
            Ok(Message::Text(t)) => t.len(),
            Ok(Message::Binary(b)) => b.len(),
            _ => 0,
        };
        if size > CLIENT_FRAME_MAX {
            tracing::warn!(%mux, %peer_id, size, "client frame over 1 MiB; closing");
            let _ = handle
                .tx
                .send(MuxMsg::CloseClient {
                    peer_id: peer_id.clone(),
                    code: CLOSE_CODE_TOO_BIG,
                    reason: "a frame over 1 MiB".into(),
                })
                .await;
            std::future::pending::<()>().await;
        }
        match msg {
            Ok(Message::Text(t)) => {
                let bytes = strip_trailing_newline(t.as_bytes());
                if mux_tx
                    .send(MuxMsg::InboundFromSubscriber {
                        peer_id: peer_id.clone(),
                        bytes,
                    })
                    .await
                    .is_err()
                {
                    tracing::debug!(%mux, %peer_id, "mux actor gone; ws_in exiting");
                    return;
                }
            }
            Ok(Message::Binary(b)) => {
                let bytes = strip_trailing_newline(&b);
                if mux_tx
                    .send(MuxMsg::InboundFromSubscriber {
                        peer_id: peer_id.clone(),
                        bytes,
                    })
                    .await
                    .is_err()
                {
                    return;
                }
            }
            Ok(Message::Close(_)) => {
                tracing::debug!(%mux, %peer_id, "ws_in: client close");
                return;
            }
            Ok(Message::Ping(_)) | Ok(Message::Pong(_)) => {}
            Err(err) => {
                tracing::debug!(%mux, %peer_id, error = %err, "ws recv error");
                return;
            }
        }
    }
}

async fn ws_out_task(
    mut ws_sink: SplitSink<WebSocket, Message>,
    mut outbound_rx: crate::subscriber::OutboundRx,
    peer_id: String,
    mux: String,
) {
    while let Some(msg) = outbound_rx.recv().await {
        match msg {
            OutMsg::Frame(bytes) => match Utf8Bytes::try_from(bytes) {
                Ok(text) => {
                    if ws_sink.send(Message::Text(text)).await.is_err() {
                        tracing::debug!(%mux, %peer_id, "ws_out: peer dropped");
                        return;
                    }
                }
                Err(err) => {
                    tracing::warn!(%mux, %peer_id, error = %err, "non-UTF8 agent stdout line; dropped");
                }
            },
            OutMsg::Replay { dir, upto } => {
                if let Err(err) = replay_from_journal(&mut ws_sink, &dir, upto).await {
                    tracing::debug!(%mux, %peer_id, error = %err, "ws_out: replay ended");
                    return;
                }
            }
            OutMsg::Close { code, reason } => {
                tracing::info!(%mux, %peer_id, code, %reason, "ws_out: structured close");
                let _ = ws_sink
                    .send(Message::Close(Some(CloseFrame {
                        code,
                        reason: reason.into(),
                    })))
                    .await;
                return;
            }
        }
    }
    tracing::debug!(%mux, %peer_id, "ws_out: outbound channel closed");
    let _ = ws_sink.close().await;
}

/// Stream the journal's records up to `upto` to a client, as the live session showed them
/// (SPEC R-SPT-16), at the pace the client reads.
async fn replay_from_journal(
    ws_sink: &mut SplitSink<WebSocket, Message>,
    dir: &std::path::Path,
    upto: u64,
) -> anyhow::Result<()> {
    use tokio::io::AsyncBufReadExt;
    for seg in crate::replay::segments(dir)? {
        let file = tokio::fs::File::open(&seg).await?;
        let mut lines = tokio::io::BufReader::new(file).lines();
        while let Some(line) = lines.next_line().await? {
            let Ok(record) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };
            if record["seq"].as_u64().is_none_or(|seq| seq > upto) {
                return Ok(());
            }
            for frame in crate::replay::frames_for(&record) {
                ws_sink
                    .send(Message::Text(frame.to_string().into()))
                    .await?;
            }
        }
    }
    Ok(())
}

struct ValidatedAttach {
    mux: String,
    peer_id: String,
    peer_name: Option<String>,
    role: Option<String>,
    skip_legacy_replay: bool,
}

fn validate(q: &AttachQuery) -> Result<ValidatedAttach, &'static str> {
    let mux = q.mux.as_deref().ok_or("missing ?mux")?;
    if !is_valid_mux_id(mux) {
        return Err("invalid ?mux (expect ^[A-Za-z0-9_-]{1,128}$)");
    }
    let peer_id = q.peer_id.as_deref().ok_or("missing ?peer_id")?;
    if peer_id.is_empty() {
        return Err("empty ?peer_id");
    }
    let skip_legacy_replay = match q.replay.as_deref() {
        None => false,
        Some("skip") => true,
        Some(_) => return Err("invalid ?replay (expected 'skip')"),
    };
    Ok(ValidatedAttach {
        mux: mux.to_string(),
        peer_id: peer_id.to_string(),
        peer_name: q.peer_name.clone(),
        role: q.role.clone(),
        skip_legacy_replay,
    })
}

fn strip_trailing_newline(bytes: &[u8]) -> Vec<u8> {
    let mut out = bytes.to_vec();
    if out.ends_with(b"\n") {
        out.pop();
        if out.ends_with(b"\r") {
            out.pop();
        }
    }
    out
}

pub fn is_valid_mux_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MUX_ID_MAX_LEN
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

async fn close_with(socket: &mut WebSocket, code: u16, reason: &str) {
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.to_string().into(),
        })))
        .await;
}
