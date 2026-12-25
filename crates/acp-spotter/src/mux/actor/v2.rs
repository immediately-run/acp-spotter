//! The mux actor's ACP v2 side ([SPT-11](../../../../../tickets/SPT-11.md); SPEC R-SPT-25,
//! R-SPT-31): negotiation with each client, v2's prompt lifecycle, and child sessions. A session
//! speaks v2 only when the configuration allows it and its agent chose it; every client must
//! then choose it too, since the server translates nothing between versions.

use std::collections::{HashMap, VecDeque};

use serde_json::{Value, json};

use super::{
    Id, Incoming, IncomingRequest, MuxCore, OutMsg, QUEUE_PER_AUTHOR, QUEUE_PER_SESSION,
    SESSION_BUSY_ERROR_CODE, build_cancel_request, cancelled_outcome, reserialize,
};
use crate::acp_v2::{
    ERR_CANCELLED, ERR_INVALID_REQUEST, ERR_UNKNOWN_SESSION, ERR_UNSUPPORTED_VERSION, VERSION,
    author_patch, may_cancel,
};
use crate::extension::MuxExtension;
use crate::journal::{By, kind};
use crate::replay_v2::{Wanted, What};
use crate::subscriber::Negotiated;
use crate::wire::{ERR_INVALID_PARAMS, ERR_METHOD_NOT_FOUND};

/// Child sessions one session may announce, and the most a child's id may be (SPEC R-SPT-29).
const CHILDREN_MAX: usize = 4096;
const CHILD_ID_MAX: usize = 256;
/// The most a user message's id may be and still be matched to its prompt's answer.
const MESSAGE_ID_MAX: usize = 256;

/// A session that negotiated v2.
#[derive(Debug, Default)]
pub(super) struct V2 {
    /// Whether foreground work is under way: any state but `idle`, one the server does not know
    /// included. A new session is idle until it says otherwise.
    working: bool,
    /// A prompt was inserted, and the session has not reported a state since: its work is about
    /// to start.
    starting: bool,
    /// The last user messages the agent reported, and whether it has reported a state after
    /// each. A prompt's answer may come later than all of its work.
    messages: VecDeque<(String, bool)>,
    /// The child sessions announced, and whether a client may cancel each now.
    children: HashMap<String, bool>,
}

impl V2 {
    fn message_reported(&mut self, id: &str) {
        if id.len() <= MESSAGE_ID_MAX && !self.messages.iter().any(|(m, _)| m == id) {
            // No more prompts than this await an answer that a message could be matched to.
            if self.messages.len() >= QUEUE_PER_SESSION {
                self.messages.pop_front();
            }
            self.messages.push_back((id.to_string(), false));
        }
    }

    fn state_reported(&mut self, state: &Value) {
        self.working = state != "idle";
        self.starting = false;
        self.messages
            .iter_mut()
            .for_each(|(_, followed)| *followed = true);
    }

    fn prompt_inserted(&mut self, message: &str) {
        let started = self
            .messages
            .iter()
            .any(|(m, followed)| m == message && *followed);
        self.starting |= !started;
    }
}

/// A client's request whose answer the server reads, under v2.
#[derive(Debug)]
pub(super) enum Asked {
    /// A prompt, and who sent it: they may have left by the time it is answered.
    Prompt(Option<By>),
    SetConfigOption,
}

impl MuxCore {
    /// The agent answered `initialize`: the session speaks v2 if the configuration allows it and
    /// the agent chose it.
    pub(super) fn negotiate(&mut self, answer: &Value) {
        if self.acp_v2 && answer["protocolVersion"] == VERSION {
            tracing::info!(mux = %self.mux_id, "the session speaks ACP v2");
            self.v2 = Some(V2::default());
            self.masker.use_v2();
        }
    }

    /// Where v2 is allowed, a client's request waits until the launch has opened the session:
    /// the version is not known before, and a client's own `initialize` must not reach the agent
    /// and change it. Returns whether the request was taken.
    pub(super) fn hold_until_open(&mut self, peer_id: &str, frame: &Incoming) -> bool {
        if !self.acp_v2 || self.session_new_cache.is_some() {
            return false;
        }
        let req = match frame {
            Incoming::Request(req) => req,
            Incoming::Notification(n) => {
                if n.method == "$/cancel_request" {
                    self.withdraw_held(peer_id, n.params.as_ref());
                }
                return true;
            }
            Incoming::Response(_) => return true,
        };
        let mine = self.held.iter().filter(|(peer, _)| peer == peer_id).count();
        if mine >= QUEUE_PER_AUTHOR || self.held.len() >= QUEUE_PER_SESSION {
            self.send_error_response(
                peer_id,
                req.id.clone(),
                SESSION_BUSY_ERROR_CODE,
                "the session is not open yet",
            );
        } else {
            self.held.push((peer_id.to_string(), req.clone()));
        }
        true
    }

    /// A client no longer wants a request that is held.
    fn withdraw_held(&mut self, peer_id: &str, params: Option<&Value>) {
        let named = params.and_then(|p| p.get("requestId"));
        let at = self.held.iter().position(|(peer, req)| {
            peer == peer_id && serde_json::to_value(&req.id).ok().as_ref() == named
        });
        if let Some(at) = at {
            let (_, req) = self.held.remove(at);
            self.send_error_response(peer_id, req.id, ERR_CANCELLED, "request cancelled");
        }
    }

    /// The session is open: take the requests held for it.
    pub(super) fn take_held(&mut self, ext: &mut dyn MuxExtension) {
        for (peer_id, req) in std::mem::take(&mut self.held) {
            if self.subscribers.contains_key(&peer_id) {
                let bytes = reserialize(&Incoming::Request(req)).to_vec();
                self.handle_inbound(ext, &peer_id, bytes);
            }
        }
    }

    /// Whether the session has work a drain waits for: a prompt in flight, or under v2 any
    /// foreground work, prompt whose work is about to start, or unanswered prompt.
    pub(super) fn working(&self) -> bool {
        match &self.v2 {
            None => self.prompt_in_flight.is_some(),
            Some(v2) => v2.working || v2.starting || self.unanswered_prompts(None) > 0,
        }
    }

    fn unanswered_prompts(&self, of: Option<&str>) -> usize {
        self.pending
            .values()
            .filter(|p| matches!(p.v2, Some(Asked::Prompt(_))))
            .filter(|p| of.is_none_or(|peer| p.peer_id == peer))
            .count()
    }

    /// A client's message in a v2 session, after the authority table. Returns whether it goes on
    /// to v1's handling; if not, it has been answered or dropped here.
    pub(super) fn gate_v2(&mut self, peer_id: &str, frame: &Incoming) -> bool {
        let Some(negotiated) = self.subscribers.get(peer_id).map(|s| s.negotiated) else {
            return false;
        };
        match frame {
            Incoming::Request(req) if req.method == "initialize" => {
                self.answer_initialize(peer_id, req, negotiated);
                false
            }
            Incoming::Request(req) if negotiated == Negotiated::NotYet => {
                self.send_error_response(
                    peer_id,
                    req.id.clone(),
                    ERR_INVALID_REQUEST,
                    "initialize the connection first",
                );
                false
            }
            Incoming::Request(req) => {
                if let Some(sub) = self.subscribers.get_mut(peer_id) {
                    sub.negotiated = Negotiated::Fixed;
                }
                self.gate_v2_request(peer_id, req)
            }
            _ if negotiated == Negotiated::NotYet => false,
            Incoming::Notification(n) if n.method == "session/cancel" => {
                // The agent ignores a cancel for a child that does not offer it; so it is not
                // announced as one either.
                let session = param(n.params.as_ref(), "sessionId");
                let may = session.is_some_and(|s| self.is_root(s) || self.child(s) == Some(true));
                if !may {
                    tracing::info!(mux = %self.mux_id, %peer_id, "session/cancel for a session that takes none; dropped");
                }
                may
            }
            _ => true,
        }
    }

    fn gate_v2_request(&mut self, peer_id: &str, req: &IncomingRequest) -> bool {
        let method = req.method.as_str();
        match method {
            "session/load" | "session/set_mode" => {
                self.send_error_response(
                    peer_id,
                    req.id.clone(),
                    ERR_METHOD_NOT_FOUND,
                    "not a method of ACP v2",
                );
                false
            }
            "session/resume" => {
                if self.names_the_root(peer_id, req) {
                    self.answer_resume(peer_id, req);
                }
                false
            }
            "session/prompt" => {
                if !self.names_the_root(peer_id, req) {
                    return false;
                }
                // The agent holds what it cannot take yet; the server bounds how much.
                let room = self.unanswered_prompts(Some(peer_id)) < QUEUE_PER_AUTHOR
                    && self.unanswered_prompts(None) < QUEUE_PER_SESSION;
                if !room {
                    self.send_error_response(
                        peer_id,
                        req.id.clone(),
                        SESSION_BUSY_ERROR_CODE,
                        "too many prompts are waiting",
                    );
                }
                room
            }
            "session/set_config_option" => self.names_the_root(peer_id, req),
            // An item's own cancel works in a child too; whether the item offers it is the
            // agent's to check.
            "tool_call/cancel" | "terminal/cancel" => {
                let session = param(req.params.as_ref(), "sessionId");
                session.is_some_and(|s| self.child(s).is_some())
                    || self.names_the_root(peer_id, req)
            }
            _ => true,
        }
    }

    fn is_root(&self, session: &str) -> bool {
        self.canonical_session_id.as_deref() == Some(session)
    }

    /// Whether `session` is an announced child, and if so whether it may be cancelled.
    fn child(&self, session: &str) -> Option<bool> {
        self.v2.as_ref()?.children.get(session).copied()
    }

    /// Whether a request names the live session; if not, it is refused: a child takes no such
    /// request, and any other session is unknown.
    fn names_the_root(&self, peer_id: &str, req: &IncomingRequest) -> bool {
        let session = param(req.params.as_ref(), "sessionId");
        match session {
            Some(s) if self.is_root(s) => true,
            Some(s) if self.child(s).is_none() => {
                self.send_error(
                    peer_id,
                    req.id.clone(),
                    ERR_UNKNOWN_SESSION,
                    "session not found",
                    Some(json!({"sessionId": s})),
                );
                false
            }
            _ => {
                self.send_error_response(
                    peer_id,
                    req.id.clone(),
                    ERR_INVALID_PARAMS,
                    "not a request a child session takes",
                );
                false
            }
        }
    }

    fn answer_initialize(&mut self, peer_id: &str, req: &IncomingRequest, negotiated: Negotiated) {
        let id = req.id.clone();
        if negotiated == Negotiated::Fixed {
            self.send_error_response(
                peer_id,
                id,
                ERR_INVALID_REQUEST,
                "initialize after another request",
            );
            return;
        }
        let requested = req
            .params
            .as_ref()
            .and_then(|p| p.get("protocolVersion"))
            .and_then(Value::as_u64)
            .filter(|v| *v <= u64::from(u16::MAX));
        match requested {
            None => self.send_error_response(
                peer_id,
                id,
                ERR_INVALID_PARAMS,
                "protocolVersion must be an integer from 0 to 65535",
            ),
            // Nothing is translated between versions, so this session has only v2 to offer.
            Some(v) if v < VERSION => self.send_error(
                peer_id,
                id,
                ERR_UNSUPPORTED_VERSION,
                "Unsupported protocol version",
                Some(json!({"requested": v, "supported": [VERSION]})),
            ),
            Some(_) => {
                if let Some(sub) = self.subscribers.get_mut(peer_id) {
                    sub.negotiated = Negotiated::Open;
                }
                let result = self.initialize_cache.clone().unwrap_or(Value::Null);
                self.send_result_response(peer_id, id, result);
            }
        }
    }

    /// `session/resume`, from the journal: the history if `replayFrom` asks for it, then the
    /// current state, then the answer. A client may resume a session it already has, and is
    /// then brought up to date again.
    fn answer_resume(&mut self, peer_id: &str, req: &IncomingRequest) {
        let what = match req.params.as_ref().and_then(|p| p.get("replayFrom")) {
            None | Some(Value::Null) => What::Current,
            Some(from) if from["type"] == "start" => What::Resume,
            Some(_) => {
                self.send_error_response(
                    peer_id,
                    req.id.clone(),
                    ERR_INVALID_PARAMS,
                    "replayFrom of this type is not supported",
                );
                return;
            }
        };
        let marker = self.v2_marker(what);
        let Some(sub) = self.subscribers.get_mut(peer_id) else {
            return;
        };
        let first = std::mem::take(&mut sub.awaiting_session);
        if let Some(marker) = marker {
            let _ = sub.outbound.send(marker);
        }
        let mut result = self.session_new_cache.clone().unwrap_or_else(|| json!({}));
        if let Some(obj) = result.as_object_mut() {
            obj.remove("sessionId");
        }
        self.send_result_response(peer_id, req.id.clone(), result);
        if first {
            self.offer_pending(peer_id);
        }
    }

    /// What a v2 client is sent from the journal, up to its last record.
    pub(super) fn v2_marker(&self, what: What) -> Option<OutMsg> {
        let journal = self.journal.as_ref()?;
        Some(OutMsg::Replay {
            dir: journal.dir(),
            upto: journal.seq(),
            v2: Some(Wanted {
                root: self.canonical_session_id.clone()?,
                what,
            }),
        })
    }

    /// What the server is to read of a request's answer, when it forwards one.
    pub(super) fn asked(&self, peer_id: &str, method: &str) -> Option<Asked> {
        self.v2.as_ref()?;
        match method {
            "session/prompt" => Some(Asked::Prompt(self.by_for(Some(peer_id)))),
            "session/set_config_option" => Some(Asked::SetConfigOption),
            _ => None,
        }
    }

    /// The agent answered one: an inserted prompt's message is given its author, and a changed
    /// configuration is what later clients are told.
    pub(super) fn answered(&mut self, asked: Asked, result: Option<&Value>) {
        match asked {
            Asked::Prompt(by) => {
                let message = result
                    .and_then(|r| r.get("messageId"))
                    .and_then(Value::as_str);
                let (Some(message), Some(session)) = (message, self.canonical_session_id.clone())
                else {
                    return;
                };
                if let Some(v2) = self.v2.as_mut() {
                    v2.prompt_inserted(message);
                }
                self.journal(
                    kind::PROMPT_INSERTED,
                    Some(&session),
                    by.as_ref(),
                    json!({"messageId": message}),
                    true,
                );
                let author = by.map_or(Value::Null, |b| b.to_value());
                self.send_to_others("", &author_patch(&session, message, &author));
            }
            Asked::SetConfigOption => {
                if let Some(options) = result.and_then(|r| r.get("configOptions")) {
                    self.now_set("configOptions", options);
                }
            }
        }
    }

    /// An author has left: ask the agent to drop its prompts that are not inserted yet, as v1's
    /// queue does (SPEC R-SPT-13). The agent answers as it can.
    pub(super) fn withdraw_prompts_of(&mut self, peer_id: &str) {
        let ids: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, p)| p.peer_id == peer_id && matches!(p.v2, Some(Asked::Prompt(_))))
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.send_to_agent(build_cancel_request(Id::Number(id as i64)), None);
        }
    }

    /// The agent stopped waiting for a permission: ACP v2 wants the request answered all the
    /// same, so the server answers it for the clients it offered it to.
    pub(super) fn answer_withdrawn(&mut self, id: &Id) {
        if self.v2.is_some() && self.pending_permissions.iter().any(|(p, _)| p == id) {
            self.settle_permission(id, cancelled_outcome(), "cancelled");
        }
    }

    /// Keep a list of the `session/new` answer current: a later client's answer carries it.
    fn now_set(&mut self, field: &str, list: &Value) {
        if let Some(cache) = self
            .session_new_cache
            .as_mut()
            .and_then(Value::as_object_mut)
        {
            cache.insert(field.to_string(), list.clone());
        }
    }

    /// An agent's message in a v2 session, before it is journalled or sent on: an update or a
    /// permission request must be for the session or a child it announced. Returns whether it is.
    pub(super) fn admit_v2(&mut self, frame: &Incoming, len: usize) -> bool {
        let (method, params) = match frame {
            Incoming::Notification(n) => (n.method.as_str(), n.params.as_ref()),
            Incoming::Request(r) => (r.method.as_str(), r.params.as_ref()),
            Incoming::Response(_) => return true,
        };
        if !matches!(method, "session/update" | "session/request_permission") {
            return true;
        }
        // Before `session/new` is answered no session is known, and updates may come first.
        let session = param(params, "sessionId");
        let known = session.is_some_and(|s| {
            self.canonical_session_id.is_none() || self.is_root(s) || self.child(s).is_some()
        });
        let refusal = match (known, session, frame) {
            (true, Some(session), Incoming::Notification(_)) => {
                let update = params.map_or(Value::Null, |p| p["update"].clone());
                self.read_update(session, &update).err()
            }
            (true, _, _) => None,
            (false, _, _) => Some("a message for a session that was not announced"),
        };
        let Some(reason) = refusal else {
            return true;
        };
        self.refuse_agent_line(len, reason);
        if let Incoming::Request(req) = frame {
            let answer = json!({"jsonrpc": "2.0", "id": req.id,
                "error": {"code": ERR_UNKNOWN_SESSION, "message": reason}});
            self.send_to_agent(answer.to_string().into_bytes(), None);
        }
        false
    }

    /// The updates the server itself reads: a child's announcement, the session's state and the
    /// user's messages, and the lists a later client is answered with. The rest it passes on unread.
    fn read_update(&mut self, session: &str, update: &Value) -> Result<(), &'static str> {
        let is_root = self.is_root(session);
        match update["sessionUpdate"].as_str() {
            Some("subagent_update") => {
                let child = update["sessionId"]
                    .as_str()
                    .filter(|id| id.len() <= CHILD_ID_MAX)
                    .ok_or("a child session with no usable id")?;
                if child == session || self.is_root(child) {
                    return Err("a session announced as its own child");
                }
                let Some(v2) = self.v2.as_mut() else {
                    return Ok(());
                };
                if v2.children.len() >= CHILDREN_MAX && !v2.children.contains_key(child) {
                    return Err("too many child sessions");
                }
                let cancel = v2.children.entry(child.to_string()).or_default();
                if let Some(capabilities) = update.get("capabilities") {
                    *cancel = may_cancel(capabilities);
                }
            }
            Some("state_update") if is_root => {
                if let Some(v2) = self.v2.as_mut() {
                    v2.state_reported(&update["state"]);
                }
            }
            Some("user_message" | "user_message_chunk") if is_root => {
                if let (Some(v2), Some(id)) = (self.v2.as_mut(), update["messageId"].as_str()) {
                    v2.message_reported(id);
                }
            }
            Some("config_option_update") if is_root => {
                self.now_set("configOptions", &update["configOptions"]);
            }
            Some("available_commands_update") if is_root => {
                self.now_set("availableCommands", &update["availableCommands"]);
            }
            _ => {}
        }
        Ok(())
    }
}

fn param<'a>(params: Option<&'a Value>, name: &str) -> Option<&'a str> {
    params?.get(name)?.as_str()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::tests::{recv_json, test_core, test_subscriber};
    use super::*;
    use crate::authority::{AuthorClass, Authority, Mode};
    use crate::launcher::LAUNCH_PEER_ID;

    /// A client that connects before the launch has opened the session: its `initialize` waits
    /// and never reaches the agent, which it could otherwise turn back to v1.
    #[test]
    fn a_client_waits_until_the_launch_has_opened_the_session() {
        let (mut core, mut ext) = test_core();
        core.acp_v2 = true;
        let (launch, _launch_rx) = test_subscriber(LAUNCH_PEER_ID);
        core.attach(&mut *ext, launch).unwrap();
        let mut ann_rx = person(&mut core, "ann#0");
        let mut from = |core: &mut MuxCore, peer: &str, m: Value| {
            core.handle_inbound(&mut *ext, peer, m.to_string().into_bytes());
        };
        let initialize = |id: u64, version: u64| {
            json!({"jsonrpc": "2.0", "id": id, "method": "initialize",
                "params": {"protocolVersion": version}})
        };
        from(&mut core, LAUNCH_PEER_ID, initialize(1, 2));
        from(&mut core, "ann#0", initialize(1, 1));
        from(&mut core, "ann#0", initialize(2, 2));
        assert_eq!(core.agent_outbox.len(), 1, "the launch's alone");
        assert!(ann_rx.try_recv().is_err());

        let (_, mut ext) = test_core();
        let answers = [
            json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 2}}),
            json!({"jsonrpc": "2.0", "id": 2, "result": {"sessionId": "root"}}),
        ];
        core.handle_agent_line(&mut *ext, answers[0].to_string().into_bytes());
        let new = json!({"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {}});
        core.handle_inbound(&mut *ext, LAUNCH_PEER_ID, new.to_string().into_bytes());
        core.handle_agent_line(&mut *ext, answers[1].to_string().into_bytes());
        assert_eq!(core.agent_outbox.len(), 2, "nothing of the client's");
        let refused = recv_json(&mut ann_rx);
        assert_eq!(
            (&refused["id"], &refused["error"]["code"]),
            (&json!(1), &json!(ERR_UNSUPPORTED_VERSION))
        );
        let answered = recv_json(&mut ann_rx);
        assert_eq!(answered["result"]["protocolVersion"], 2);
    }

    fn person(core: &mut MuxCore, peer: &str) -> crate::subscriber::OutboundRx {
        let (sub, rx) = test_subscriber(peer);
        let sub = sub.with_authority(Arc::new(Authority {
            class: AuthorClass::Person,
            sub: peer.into(),
            mode: Mode::Steer,
            steer_modes: Default::default(),
            steer_config_options: Default::default(),
        }));
        core.attach(&mut *test_core().1, sub).unwrap();
        rx
    }

    fn v2_core() -> MuxCore {
        let (mut core, _) = test_core();
        core.v2 = Some(V2::default());
        core.canonical_session_id = Some("root".into());
        core
    }

    fn request(id: usize, method: &str) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "method": method,
            "params": {"sessionId": "root", "prompt": []}})
    }

    /// A request held until the session opens may be withdrawn, and is not sent on once its
    /// client has left or the session drains.
    #[test]
    fn a_held_request_is_withdrawn_with_its_client_or_by_it() {
        let (mut core, mut ext) = test_core();
        core.acp_v2 = true;
        let mut ann = person(&mut core, "ann#0");
        let mut bob = person(&mut core, "bob#0");
        let cancel = |id: usize| json!({"jsonrpc": "2.0", "method": "$/cancel_request", "params": {"requestId": id}});
        for (peer, message) in [
            ("ann#0", request(1, "initialize")),
            ("ann#0", request(2, "session/new")),
            ("bob#0", request(1, "session/prompt")),
            ("bob#0", cancel(2)),
            ("ann#0", cancel(1)),
        ] {
            let frame = Incoming::from_value(message).unwrap();
            assert!(core.hold_until_open(peer, &frame));
        }
        let refused = recv_json(&mut ann);
        assert_eq!(
            (&refused["id"], &refused["error"]["code"]),
            (&json!(1), &json!(ERR_CANCELLED))
        );
        let held: Vec<(&str, Value)> = core
            .held
            .iter()
            .map(|(peer, req)| (peer.as_str(), json!(req.id)))
            .collect();
        assert_eq!(held, [("ann#0", json!(2)), ("bob#0", json!(1))]);

        core.detach(&mut *ext, "bob#0");
        core.v2 = Some(V2::default());
        core.session_new_cache = Some(json!({"sessionId": "root"}));
        core.canonical_session_id = Some("root".into());
        let held = core.held.clone();
        core.take_held(&mut *ext);
        assert!(bob.try_recv().is_err(), "it left");
        // Its `initialize` withdrawn, its `session/new` came first.
        assert_eq!(recv_json(&mut ann)["error"]["code"], ERR_INVALID_REQUEST);
        assert!(core.agent_outbox.is_empty());

        core.held = held;
        core.begin_drain();
        assert_eq!(recv_json(&mut ann)["id"], 2, "answered at the drain");
        assert!(core.held.is_empty());
    }

    /// What a drain waits for (SPEC R-SPT-23): a prompt from its arrival until its work's end,
    /// in whichever order ACP v2 lets its answer, its message and the states come.
    #[test]
    fn a_prompt_is_work_from_its_arrival_to_its_works_end() {
        let state = |state: &str| json!({"sessionUpdate": "state_update", "state": state});
        let message = json!({"sessionUpdate": "user_message", "messageId": "m"});
        let (running, idle) = (state("running"), state("idle"));
        let answer = &Value::Null;
        for order in [
            [answer, &message, &running, &idle],
            [&message, answer, &running, &idle],
            [&message, &running, answer, &idle],
            [&message, &running, &idle, answer],
        ] {
            let (mut core, mut ext) = (v2_core(), test_core().1);
            let _rx = person(&mut core, "ann#0");
            assert!(!core.working());
            let Incoming::Request(req) =
                Incoming::from_value(request(1, "session/prompt")).unwrap()
            else {
                unreachable!()
            };
            core.forward_request(&mut *ext, "ann#0", req);
            for step in order {
                assert!(core.working(), "before {step} of {order:?}");
                if step.is_null() {
                    let id = *core.pending.keys().next().unwrap();
                    let line = json!({"jsonrpc": "2.0", "id": id, "result": {"messageId": "m"}});
                    core.handle_agent_line(&mut *ext, line.to_string().into_bytes());
                } else {
                    core.read_update("root", step).unwrap();
                }
            }
            assert!(!core.working(), "after {order:?}");
        }
    }

    /// Many clients together have no more prompts waiting than the session may (SPEC R-SPT-29).
    #[test]
    fn the_sessions_waiting_prompts_are_bounded() {
        let mut core = v2_core();
        let mut ext = test_core().1;
        let peers = QUEUE_PER_SESSION / QUEUE_PER_AUTHOR + 1;
        for n in 0..peers {
            let peer = format!("p{n}#0");
            let _rx = person(&mut core, &peer);
            core.subscribers.get_mut(&peer).unwrap().negotiated = Negotiated::Open;
            for id in 0..QUEUE_PER_AUTHOR {
                let frame = Incoming::from_value(request(id, "session/prompt")).unwrap();
                if core.gate_v2(&peer, &frame) {
                    let Incoming::Request(req) = frame else {
                        unreachable!()
                    };
                    core.forward_request(&mut *ext, &peer, req);
                }
            }
        }
        assert_eq!(core.agent_outbox.len(), QUEUE_PER_SESSION);
    }

    /// The agent holds prompts under v2, but not any number of them (SPEC R-SPT-29), nor of
    /// child sessions with any id.
    #[test]
    fn what_the_agent_holds_and_announces_is_bounded() {
        let (mut core, mut ext) = test_core();
        core.v2 = Some(V2::default());
        core.canonical_session_id = Some("root".into());
        let (mut ann, mut rx) = test_subscriber("ann#0");
        ann.negotiated = Negotiated::Open;
        core.attach(&mut *ext, ann).unwrap();
        for id in 0..=QUEUE_PER_AUTHOR {
            let prompt = json!({"jsonrpc": "2.0", "id": id, "method": "session/prompt",
                "params": {"sessionId": "root", "prompt": []}});
            let frame = Incoming::from_value(prompt).unwrap();
            if core.gate_v2("ann#0", &frame) {
                let Incoming::Request(req) = frame else {
                    unreachable!()
                };
                core.forward_request(&mut *ext, "ann#0", req);
            }
        }
        assert_eq!(core.agent_outbox.len(), QUEUE_PER_AUTHOR);
        assert_eq!(recv_json(&mut rx)["error"]["code"], SESSION_BUSY_ERROR_CODE);
        // Its author gone, the agent is asked to drop them.
        core.detach(&mut *ext, "ann#0");
        assert_eq!(core.agent_outbox.len(), 2 * QUEUE_PER_AUTHOR);

        let announce = |id: &str| json!({"sessionUpdate": "subagent_update", "sessionId": id});
        assert!(core.read_update("root", &announce("root")).is_err());
        let long = "x".repeat(CHILD_ID_MAX + 1);
        assert!(core.read_update("root", &announce(&long)).is_err());
        for n in 0..CHILDREN_MAX {
            core.read_update("root", &announce(&format!("c{n}")))
                .unwrap();
        }
        assert!(core.read_update("root", &announce("one more")).is_err());
        assert!(core.read_update("root", &announce("c0")).is_ok());
    }
}
