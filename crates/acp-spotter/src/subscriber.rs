//! Per-attached-client state.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use bytes::Bytes;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TryRecvError;

use crate::authority::Authority;

/// Per-subscriber outbound message. `Frame` is a JSON-RPC text payload
/// (forwarded as WS Text); `Close` instructs the WS-out task to send a
/// WebSocket close frame with the given application code and reason, then
/// exit. The actor uses `Close` for structured shutdown (e.g., agent
/// subprocess exited → code 1011).
#[derive(Debug, Clone)]
pub enum OutMsg {
    Frame(Bytes),
    Close {
        code: u16,
        reason: String,
    },
    /// Replay the journal in `dir` up to record `upto` before anything queued after this
    /// (SPEC R-SPT-16): the writer streams it from disk at the client's pace, so a long history
    /// never sits in the queue.
    Replay {
        dir: std::path::PathBuf,
        upto: u64,
        /// What an ACP v2 client is sent of it; `None` under v1.
        v2: Option<crate::replay_v2::Wanted>,
    },
}

impl From<Bytes> for OutMsg {
    fn from(b: Bytes) -> Self {
        OutMsg::Frame(b)
    }
}

impl From<Vec<u8>> for OutMsg {
    fn from(v: Vec<u8>) -> Self {
        OutMsg::Frame(Bytes::from(v))
    }
}

/// What may wait to be sent to one client before it is closed as too slow (SPEC R-SPT-29).
pub const QUEUE_MAX_FRAMES: usize = 1024;
pub const QUEUE_MAX_BYTES: usize = 16 * 1024 * 1024;
/// The close code for a client that does not read what it is sent.
pub const CLOSE_TOO_SLOW: u16 = 4429;

#[derive(Debug, Default)]
struct Load {
    frames: AtomicUsize,
    bytes: AtomicUsize,
    closed: AtomicBool,
}

/// The sending half of a client's queue: bounded by frames and bytes. Past either bound the
/// client is sent a close (4429) and nothing more; the server never waits on a slow client
/// (SPEC R-SPT-29).
#[derive(Debug, Clone)]
pub struct Outbound {
    tx: mpsc::UnboundedSender<OutMsg>,
    load: Arc<Load>,
    max_frames: usize,
    max_bytes: usize,
}

/// The receiving half: whatever takes a message off it frees its room.
#[derive(Debug)]
pub struct OutboundRx {
    rx: mpsc::UnboundedReceiver<OutMsg>,
    load: Arc<Load>,
}

/// A client's queue, with SPEC R-SPT-29's bounds.
pub fn outbound_channel() -> (Outbound, OutboundRx) {
    outbound_channel_with(QUEUE_MAX_FRAMES, QUEUE_MAX_BYTES)
}

pub fn outbound_channel_with(max_frames: usize, max_bytes: usize) -> (Outbound, OutboundRx) {
    let (tx, rx) = mpsc::unbounded_channel();
    let load = Arc::new(Load::default());
    (
        Outbound {
            tx,
            load: Arc::clone(&load),
            max_frames,
            max_bytes,
        },
        OutboundRx { rx, load },
    )
}

impl Outbound {
    /// Queue a message. `Err` hands it back when the client is gone or has been closed as too
    /// slow; a caller drops such a client.
    pub fn send(&self, msg: OutMsg) -> Result<(), OutMsg> {
        if self.load.closed.load(Ordering::Acquire) {
            return Err(msg);
        }
        if let OutMsg::Frame(bytes) = &msg {
            let frames = self.load.frames.fetch_add(1, Ordering::AcqRel) + 1;
            let size = self.load.bytes.fetch_add(bytes.len(), Ordering::AcqRel) + bytes.len();
            if frames > self.max_frames || size > self.max_bytes {
                self.load.frames.fetch_sub(1, Ordering::AcqRel);
                self.load.bytes.fetch_sub(bytes.len(), Ordering::AcqRel);
                if !self.load.closed.swap(true, Ordering::AcqRel) {
                    tracing::warn!(frames, size, "client not reading; closed");
                    let _ = self.tx.send(OutMsg::Close {
                        code: CLOSE_TOO_SLOW,
                        reason: "the client is not reading".into(),
                    });
                }
                return Err(msg);
            }
        }
        self.tx.send(msg).map_err(|e| e.0)
    }

    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

impl OutboundRx {
    fn taken(&self, msg: &OutMsg) {
        if let OutMsg::Frame(bytes) = msg {
            self.load.frames.fetch_sub(1, Ordering::AcqRel);
            self.load.bytes.fetch_sub(bytes.len(), Ordering::AcqRel);
        }
    }

    pub async fn recv(&mut self) -> Option<OutMsg> {
        let msg = self.rx.recv().await?;
        self.taken(&msg);
        Some(msg)
    }

    pub fn try_recv(&mut self) -> Result<OutMsg, TryRecvError> {
        let msg = self.rx.try_recv()?;
        self.taken(&msg);
        Ok(msg)
    }
}

/// A connected WebSocket subscriber. Owned by the session actor; cloned
/// metadata is fine but the `outbound` sender is move-only per subscriber
/// — drop it to signal the WS-out task to shut down.
#[derive(Debug)]
pub struct Subscriber {
    pub peer_id: String,
    pub peer_name: Option<String>,
    pub role: Option<String>,
    /// Suppress the legacy transport-level replay snapshot normally sent
    /// immediately after a late WebSocket attach. Attach-aware clients use
    /// this when `session/attach.result.history` is their bootstrap source.
    pub suppress_legacy_replay: bool,
    pub outbound: Outbound,
    /// What this client may send, in launcher mode ([SPT-4](../../../tickets/SPT-4.md); SPEC
    /// R-SPT-32). `None` keeps acp-mux's behaviour: spawn mode, and the server's own launch client.
    pub authority: Option<Arc<Authority>>,
    /// In launcher mode, a connection that has not yet had its first session answer: nothing
    /// from the session reaches it until then, when its replay is sent, once
    /// ([SPT-21](../../../tickets/SPT-21.md); SPEC R-SPT-16). Set by the actor at attach.
    pub(crate) awaiting_session: bool,
    /// How far the connection's own ACP v2 `initialize` has come; unused in a v1 session.
    pub(crate) negotiated: Negotiated,
}

/// A connection's version negotiation, in a session that speaks ACP v2 (SPEC R-SPT-25).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Negotiated {
    NotYet,
    /// `initialize` succeeded, and may be repeated until another request is made.
    Open,
    Fixed,
}

impl Subscriber {
    pub fn new(
        peer_id: String,
        peer_name: Option<String>,
        role: Option<String>,
        suppress_legacy_replay: bool,
        outbound: Outbound,
    ) -> Self {
        Self {
            peer_id,
            peer_name,
            role,
            suppress_legacy_replay,
            outbound,
            authority: None,
            awaiting_session: false,
            negotiated: Negotiated::NotYet,
        }
    }

    pub fn with_authority(mut self, authority: Arc<Authority>) -> Self {
        self.authority = Some(authority);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SPEC R-SPT-29: a client that never reads is closed once its queue is full, and nothing
    /// more is queued for it.
    #[test]
    fn a_client_that_never_reads_is_closed_at_the_bound() {
        let (tx, mut rx) = outbound_channel_with(3, 1024);
        for _ in 0..3 {
            assert!(tx.send(OutMsg::Frame(Bytes::from_static(b"x"))).is_ok());
        }
        assert!(tx.send(OutMsg::Frame(Bytes::from_static(b"x"))).is_err());
        assert!(tx.send(OutMsg::Frame(Bytes::from_static(b"x"))).is_err());
        let mut got = Vec::new();
        while let Ok(m) = rx.try_recv() {
            got.push(m);
        }
        assert_eq!(got.len(), 4);
        assert!(matches!(
            got[3],
            OutMsg::Close {
                code: CLOSE_TOO_SLOW,
                ..
            }
        ));

        let (tx, mut rx) = outbound_channel_with(100, 10);
        assert!(
            tx.send(OutMsg::Frame(Bytes::from_static(b"12345678")))
                .is_ok()
        );
        // Reading frees room.
        rx.try_recv().unwrap();
        assert!(
            tx.send(OutMsg::Frame(Bytes::from_static(b"12345678")))
                .is_ok()
        );
        assert!(
            tx.send(OutMsg::Frame(Bytes::from_static(b"12345678")))
                .is_err(),
            "bytes bound"
        );
    }
}
