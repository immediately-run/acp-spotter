//! Masking before anything leaves the server: every string an agent's message carries to a
//! client, a replay or the journal ([SPT-5](../../../tickets/SPT-5.md); SPEC R-SPT-14, R-SPT-15).
//!
//! Masking catches accidents. It does not stop an agent that means to leak: an agent can encode a
//! value first. What it catches: the configured literals and their base64 and URL-encoded forms;
//! bearer tokens by their configured prefixes; private-key blocks. A match becomes `***`.
//!
//! The chunk updates of one kind in one session form one text stream, masked as a stream so a
//! secret split across chunks is still caught; every other string is masked whole. Under ACP v2
//! each entity's chunks form a stream of their own, a terminal's base64 output included
//! ([SPT-11](../../../tickets/SPT-11.md)).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use aho_corasick::{AhoCorasick, MatchKind};
use base64::Engine;
use base64::alphabet;
use base64::engine::DecodePaddingMode;
use base64::engine::general_purpose::{
    GeneralPurpose, GeneralPurposeConfig, STANDARD, URL_SAFE, URL_SAFE_NO_PAD,
};
use regex::Regex;
use serde_json::{Value, json};

use crate::acp_v2::Entity;
use crate::jsonrpc::{Incoming, IncomingNotification, JsonRpcVersion};

pub const MASK: &str = "***";
/// A bearer token is its prefix and at most this many token characters (SPEC R-SPT-14).
pub const BEARER_MAX: usize = 256;
/// An open private-key block is held at most this long before it is masked whole.
pub const KEY_HOLD: usize = 16 * 1024;
/// Held stream bytes are released at most this long after they arrived.
pub const RELEASE_AFTER: Duration = Duration::from_millis(250);

/// Keys whose values identify, and are never masked (SPEC R-SPT-14).
const ID_FIELDS: &[&str] = &["sessionId", "toolCallId", "messageId", "optionId"];
/// The chunk updates that form a text stream.
const STREAM_KINDS: &[&str] = &[
    "agent_message_chunk",
    "agent_thought_chunk",
    "user_message_chunk",
];

/// What is masked: the list and the patterns, fixed for a session.
pub struct MaskList {
    literals: Option<AhoCorasick>,
    longest_literal: usize,
    prefixes: Option<AhoCorasick>,
    longest_prefix: usize,
    key_begin: Regex,
    key_end: Regex,
}

/// Counts only: the list holds secrets, and a `Debug` print must never show one.
impl std::fmt::Debug for MaskList {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MaskList")
            .field(
                "literals",
                &self.literals.as_ref().map_or(0, |a| a.patterns_len()),
            )
            .field(
                "prefixes",
                &self.prefixes.as_ref().map_or(0, |a| a.patterns_len()),
            )
            .finish()
    }
}

impl Default for MaskList {
    fn default() -> Self {
        Self::new(&[], &[])
    }
}

impl MaskList {
    /// `literals` are secret values (each at least 8 bytes; shorter ones are refused upstream,
    /// by the configuration, and skipped here); `prefixes` bearer-token prefixes.
    pub fn new(literals: &[String], prefixes: &[String]) -> Self {
        let mut all: Vec<String> = Vec::new();
        for literal in literals
            .iter()
            .filter(|l| l.len() >= crate::config::MASK_LITERAL_MIN_BYTES)
        {
            all.push(literal.clone());
            for encoded in [
                STANDARD.encode(literal),
                URL_SAFE.encode(literal),
                URL_SAFE_NO_PAD.encode(literal),
                url_encode(literal),
            ] {
                if encoded != *literal {
                    all.push(encoded);
                }
            }
        }
        all.sort();
        all.dedup();
        let longest_literal = all.iter().map(String::len).max().unwrap_or(0);
        let literals = (!all.is_empty()).then(|| {
            AhoCorasick::builder()
                .match_kind(MatchKind::LeftmostLongest)
                .build(&all)
                .expect("literals build an automaton")
        });
        let prefixes_list: Vec<&String> = prefixes.iter().filter(|p| !p.is_empty()).collect();
        let longest_prefix = prefixes_list.iter().map(|p| p.len()).max().unwrap_or(0);
        let prefixes = (!prefixes_list.is_empty()).then(|| {
            AhoCorasick::builder()
                .match_kind(MatchKind::LeftmostLongest)
                .build(&prefixes_list)
                .expect("prefixes build an automaton")
        });
        Self {
            literals,
            longest_literal,
            prefixes,
            longest_prefix,
            key_begin: Regex::new(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----").expect("pattern"),
            key_end: Regex::new(r"-----END [A-Z0-9 ]*-----").expect("pattern"),
        }
    }

    /// How many bytes a stream must hold back so that a secret split across chunks is caught.
    fn hold(&self) -> usize {
        let literal = self.longest_literal.saturating_sub(1);
        let bearer = if self.prefixes.is_some() {
            self.longest_prefix + BEARER_MAX
        } else {
            0
        };
        literal.max(bearer)
    }

    /// The byte spans of literal and bearer-token matches in `text`, sorted and merged.
    fn spans(&self, text: &str) -> Vec<(usize, usize)> {
        let mut spans = Vec::new();
        if let Some(ac) = &self.literals {
            spans.extend(ac.find_iter(text).map(|m| (m.start(), m.end())));
        }
        if let Some(ac) = &self.prefixes {
            let bytes = text.as_bytes();
            for m in ac.find_iter(text) {
                let before_ok = m.start() == 0 || !is_word(bytes[m.start() - 1]);
                if !before_ok {
                    continue;
                }
                let mut end = m.end();
                while end < bytes.len() && end - m.end() < BEARER_MAX && is_token(bytes[end]) {
                    end += 1;
                }
                spans.push((m.start(), end));
            }
        }
        spans.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for (s, e) in spans {
            match merged.last_mut() {
                Some(last) if s <= last.1 => last.1 = last.1.max(e),
                _ => merged.push((s, e)),
            }
        }
        merged
    }

    /// `text` masked whole: key blocks line by line (as BATON_SPEC R-BTN-144 class 6 masks
    /// them), then literals and bearer tokens. Returns the text and the number of matches.
    pub fn mask_whole(&self, text: &str) -> (String, usize) {
        let (text, keys) = self.mask_keys(text);
        let spans = self.spans(&text);
        (replace_spans(&text, &spans), keys + spans.len())
    }

    fn mask_keys(&self, text: &str) -> (String, usize) {
        if !text.contains("-----BEGIN ") {
            return (text.to_string(), 0);
        }
        let mut held = false;
        let mut count = 0;
        let lines: Vec<String> = text
            .split('\n')
            .map(|line| {
                if !held {
                    if let Some(m) = self.key_begin.find(line) {
                        count += 1;
                        held = !self.key_end.is_match(&line[m.start()..]);
                        return format!("{}{MASK}", &line[..m.start()]);
                    }
                    line.to_string()
                } else {
                    if self.key_end.is_match(line) {
                        held = false;
                    }
                    MASK.to_string()
                }
            })
            .collect();
        (lines.join("\n"), count)
    }

    /// Every string leaf and object key of `value`, masked whole, except the id fields.
    pub(crate) fn mask_value(&self, value: &mut Value, count: &mut usize) {
        match value {
            Value::String(s) => {
                let (masked, n) = self.mask_whole(s);
                *count += n;
                *s = masked;
            }
            Value::Array(items) => items.iter_mut().for_each(|v| self.mask_value(v, count)),
            Value::Object(obj) => {
                let old = std::mem::take(obj);
                for (key, mut v) in old {
                    if !(ID_FIELDS.contains(&key.as_str()) && v.is_string()) {
                        self.mask_value(&mut v, count);
                    }
                    let (key, n) = self.mask_whole(&key);
                    *count += n;
                    obj.insert(key, v);
                }
            }
            _ => {}
        }
    }

    pub fn is_empty(&self) -> bool {
        self.literals.is_none() && self.prefixes.is_none()
    }
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_token(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn replace_spans(text: &str, spans: &[(usize, usize)]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for &(s, e) in spans {
        out.push_str(&text[at..s]);
        out.push_str(MASK);
        at = e;
    }
    out.push_str(&text[at..]);
    out
}

fn url_encode(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn floor_char_boundary(text: &str, mut at: usize) -> usize {
    at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// One text stream's state: what is held back, and whether a key block is open.
#[derive(Default)]
struct Stream {
    held: String,
    since: Option<Instant>,
    /// The `messageId` of the message the held text belongs to, when the agent names one (ACP's
    /// message ids; opencode sends one on every chunk, SPT-19).
    message_id: Option<String>,
}

/// What one text stream is made of: the chunks of one kind in one session, and under ACP v2 of
/// one entity (`entity` is empty under v1).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct StreamKey {
    session: String,
    kind: String,
    entity: String,
}

/// The masking stage for one session: the list, and the open streams.
pub struct Masker {
    list: std::sync::Arc<MaskList>,
    streams: HashMap<StreamKey, Stream>,
    /// The session negotiated ACP v2, whose chunks of different entities may interleave.
    v2: bool,
    /// Matches seen, for the journal's notes (SPT-6); logged meanwhile.
    pub matches: u64,
}

impl Masker {
    /// The list this masker masks with, for inputs echoed to clients (SPEC R-SPT-14).
    pub fn list(&self) -> &MaskList {
        &self.list
    }

    pub fn new(list: std::sync::Arc<MaskList>) -> Self {
        Self {
            list,
            streams: HashMap::new(),
            v2: false,
            matches: 0,
        }
    }

    /// The session negotiated ACP v2.
    pub fn use_v2(&mut self) {
        self.v2 = true;
    }

    /// Mask one message from the agent. Returns what goes on, in order: any held stream text
    /// this message releases, as chunks of their own, then the message itself, masked (or
    /// nothing, when a chunk is held whole).
    pub fn process(&mut self, frame: Incoming) -> Vec<Incoming> {
        if self.list.is_empty() {
            return vec![frame];
        }
        if self.v2 {
            return self.process_v2(frame);
        }
        let mut out = Vec::new();
        if let Some((session, kind, text, message_id)) = stream_chunk(&frame) {
            // A chunk of another kind in this session ends that session's other streams.
            out.extend(self.release_session(&session, Some(&kind)));
            // A chunk of another message ends this stream's held text, which leaves under its own
            // message's id.
            let key = StreamKey {
                session,
                kind,
                entity: String::new(),
            };
            if self
                .streams
                .get(&key)
                .is_some_and(|s| s.message_id != message_id)
            {
                out.extend(self.release(&key));
            }
            self.streams.entry(key.clone()).or_default().message_id = message_id;
            let emitted = self.push(&key, &text);
            if !emitted.is_empty() {
                out.push(with_chunk_text(frame, &emitted));
            }
            return out;
        }
        match session_of(&frame) {
            Some(session) => out.extend(self.release_session(&session, None)),
            // A response names no session: it may settle a prompt, whose text must leave first,
            // so it releases every held stream.
            None => out.extend(self.release_all()),
        }
        out.push(self.mask_frame(frame));
        out
    }

    /// `process` under ACP v2, where updates of different entities may interleave: each entity's
    /// chunks are a stream of their own, which another entity's updates do not end, so a secret
    /// split around them is still caught. Neither does an answer, which ACP v2 lets come in the
    /// middle of anything. An entity's place in the timeline is its first update's, so a first
    /// chunk that is held whole leaves at once, empty.
    fn process_v2(&mut self, frame: Incoming) -> Vec<Incoming> {
        if let Some((key, text)) = v2_stream_chunk(&frame) {
            let first = !self.streams.contains_key(&key);
            if first && self.streams.len() >= STREAMS_MAX {
                // A stream is one entity's, and a session may have any number of them.
                self.streams.retain(|_, s| !s.held.is_empty());
            }
            let emitted = self.push(&key, &text);
            return if first || !emitted.is_empty() {
                vec![self.v2_chunk(&key, &emitted)]
            } else {
                Vec::new()
            };
        }
        let mut out = Vec::new();
        match v2_effect(&frame) {
            Effect::Appends(key) => out.extend(self.release(&key)),
            Effect::Replaces(key) => {
                self.streams.remove(&key);
            }
            Effect::Ends(session) => {
                let ended = |key: &StreamKey| key.session == session && !v2_outlives_idle(key);
                let keys: Vec<StreamKey> =
                    self.streams.keys().filter(|k| ended(k)).cloned().collect();
                for key in keys {
                    out.extend(self.release(&key));
                    self.streams.remove(&key);
                }
            }
            Effect::None => {}
        }
        out.push(self.mask_frame(frame));
        out
    }

    /// A chunk of an ACP v2 entity carrying `text`, masked already.
    fn v2_chunk(&mut self, key: &StreamKey, text: &str) -> Incoming {
        let entity = crate::acp_v2::ENTITIES
            .iter()
            .find(|e| e.chunk == key.kind)
            .expect("a v2 stream is an entity's");
        let id = if ID_FIELDS.contains(&entity.id) {
            key.entity.clone()
        } else {
            // As the same id is masked everywhere else it appears.
            self.list.mask_whole(&key.entity).0
        };
        let update = if entity.is_terminal() {
            entity.chunk_of(&id, &encode_bytes(text))
        } else {
            entity.chunk_of(&id, text)
        };
        Incoming::Notification(IncomingNotification {
            jsonrpc: JsonRpcVersion,
            method: "session/update".into(),
            params: Some(json!({"sessionId": key.session, "update": update})),
        })
    }

    /// Release every stream held longer than `RELEASE_AFTER` (call when `next_deadline` passes).
    pub fn release_due(&mut self, now: Instant) -> Vec<Incoming> {
        let due: Vec<StreamKey> = self
            .streams
            .iter()
            .filter(|(_, s)| {
                s.since
                    .is_some_and(|t| now.duration_since(t) >= RELEASE_AFTER)
            })
            .map(|(k, _)| k.clone())
            .collect();
        due.iter().filter_map(|key| self.release(key)).collect()
    }

    /// The session ends: release what ACP v2's streams hold. Under v1 the answer that ends the
    /// turn has released it.
    pub fn finish(&mut self) -> Vec<Incoming> {
        if self.v2 {
            self.release_all()
        } else {
            Vec::new()
        }
    }

    /// When the next held stream is due for release.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.streams
            .values()
            .filter_map(|s| s.since)
            .min()
            .map(|t| t + RELEASE_AFTER)
    }

    fn mask_frame(&mut self, frame: Incoming) -> Incoming {
        let mut count = 0;
        let frame = match frame {
            Incoming::Request(mut r) => {
                if let Some(p) = r.params.as_mut() {
                    self.list.mask_value(p, &mut count);
                }
                Incoming::Request(r)
            }
            Incoming::Notification(mut n) => {
                if let Some(p) = n.params.as_mut() {
                    let output = if self.v2 {
                        self.take_terminal_output(p, &mut count)
                    } else {
                        Vec::new()
                    };
                    self.list.mask_value(p, &mut count);
                    for (at, data) in output {
                        *p.pointer_mut(at).expect("taken from there") = Value::String(data);
                    }
                }
                Incoming::Notification(n)
            }
            Incoming::Response(mut r) => {
                if let Some(v) = r.result.as_mut() {
                    self.list.mask_value(v, &mut count);
                }
                if let Some(err) = r.error.as_mut() {
                    let (m, n) = self.list.mask_whole(&err.message);
                    err.message = m;
                    count += n;
                    if let Some(d) = err.data.as_mut() {
                        self.list.mask_value(d, &mut count);
                    }
                }
                Incoming::Response(r)
            }
        };
        self.note(count);
        frame
    }

    /// A terminal update's output, masked, taken out of its base64 so that the rest can be
    /// masked as text: a secret in base64 would otherwise leave in it. Output that cannot be
    /// read cannot be masked, so it is replaced whole: a client may read what the server cannot.
    fn take_terminal_output(
        &self,
        params: &mut Value,
        count: &mut usize,
    ) -> Vec<(&'static str, String)> {
        let is_terminal = params
            .get("update")
            .and_then(Entity::of)
            .is_some_and(|(entity, _)| entity.is_terminal());
        let mut taken = Vec::new();
        for at in ["/update/data", "/update/output/data"] {
            let Some(data) = params
                .pointer_mut(at)
                .filter(|d| is_terminal && d.is_string())
            else {
                continue;
            };
            let (masked, n) = match data.as_str().and_then(decode_bytes) {
                Some(bytes) => self.list.mask_whole(&bytes),
                None => (MASK.to_string(), 1),
            };
            *count += n;
            *data = Value::Null;
            taken.push((at, encode_bytes(&masked)));
        }
        taken
    }

    fn note(&mut self, count: usize) {
        if count > 0 {
            self.matches += count as u64;
            tracing::info!(matches = count, "masked secrets in agent output");
        }
    }

    /// Add `text` to a stream; return what may leave now, masked.
    fn push(&mut self, key: &StreamKey, text: &str) -> String {
        let stream = self.streams.entry(key.clone()).or_default();
        let mut buf = std::mem::take(&mut stream.held);
        buf.push_str(text);
        let list = std::sync::Arc::clone(&self.list);

        // An open key block: hold from its BEGIN line until its END, or mask it whole at
        // KEY_HOLD bytes.
        let mut cut = buf.len().saturating_sub(list.hold());
        if let Some(begin) = list.key_begin.find(&buf) {
            let line_start = buf[..begin.start()].rfind('\n').map_or(0, |i| i + 1);
            let closed = list.key_end.is_match(&buf[begin.start()..]);
            if !closed {
                if buf.len() - line_start > KEY_HOLD {
                    // Never closed: the whole held run goes.
                    let (head, _) = list.mask_whole(&buf[..line_start]);
                    let emitted = format!("{head}{MASK}");
                    self.streams.get_mut(key).expect("stream").since = None;
                    self.note(1);
                    return emitted;
                }
                cut = cut.min(line_start);
            }
        }
        // Never cut through a match: one that crosses or touches the cut is held whole.
        for (s, e) in list.spans(&buf) {
            if s < cut && e >= cut {
                cut = s;
            }
        }
        let cut = floor_char_boundary(&buf, cut);
        let held = buf.split_off(cut);
        let (emitted, n) = list.mask_whole(&buf);
        self.note(n);
        let stream = self.streams.get_mut(key).expect("stream");
        stream.since = if held.is_empty() {
            None
        } else {
            stream.since.or(Some(Instant::now()))
        };
        stream.held = held;
        emitted
    }

    /// Release one stream's held text as a chunk of its own, masked whole.
    fn release(&mut self, key: &StreamKey) -> Option<Incoming> {
        let stream = self.streams.get_mut(key)?;
        stream.since = None;
        if stream.held.is_empty() {
            return None;
        }
        let held = std::mem::take(&mut stream.held);
        let message_id = stream.message_id.clone();
        let (text, n) = self.list.mask_whole(&held);
        self.note(n);
        if self.v2 {
            return Some(self.v2_chunk(key, &text));
        }
        let mut update =
            json!({"sessionUpdate": key.kind, "content": {"type": "text", "text": text}});
        if let Some(id) = message_id {
            update["messageId"] = json!(id);
        }
        Some(Incoming::Notification(IncomingNotification {
            jsonrpc: JsonRpcVersion,
            method: "session/update".into(),
            params: Some(json!({"sessionId": key.session, "update": update})),
        }))
    }

    fn release_all(&mut self) -> Vec<Incoming> {
        let keys: Vec<StreamKey> = self.streams.keys().cloned().collect();
        keys.iter().filter_map(|key| self.release(key)).collect()
    }

    fn release_session(&mut self, session: &str, except: Option<&str>) -> Vec<Incoming> {
        let keys: Vec<StreamKey> = self
            .streams
            .keys()
            .filter(|key| key.session == session && Some(key.kind.as_str()) != except)
            .cloned()
            .collect();
        keys.iter().filter_map(|key| self.release(key)).collect()
    }
}

/// The most a chunk's `messageId` may be and still form a stream.
const MESSAGE_ID_MAX: usize = 256;
/// At this many streams, ACP v2's emptied ones are forgotten before another is added.
const STREAMS_MAX: usize = 1024;

/// The byte views of the literals that are not ASCII. A terminal's output is bytes, whose
/// chunks may split a character, so it is masked with each byte read as one character
/// (`decode_bytes`): a literal in it is found by the same reading of its own bytes.
pub fn byte_views(literals: &[String]) -> Vec<String> {
    literals
        .iter()
        .filter(|l| !l.is_ascii())
        .map(|l| l.bytes().map(char::from).collect())
        .collect()
}

/// Base64 as any client may read it: in either alphabet, with or without its padding.
const LENIENT: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::Indifferent)
        .with_decode_allow_trailing_bits(true),
);

/// Base64 to its bytes, each as the character of that number; `None` if it is not base64.
fn decode_bytes(data: &str) -> Option<String> {
    let data: Vec<u8> = data
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .map(|b| match b {
            b'-' => b'+',
            b'_' => b'/',
            b => b,
        })
        .collect();
    let bytes = LENIENT.decode(data).ok()?;
    Some(bytes.into_iter().map(char::from).collect())
}

/// `decode_bytes` undone. Masking adds only `***`, so every character is still one byte.
fn encode_bytes(text: &str) -> String {
    let bytes: Vec<u8> = text
        .chars()
        .map(|c| u8::try_from(c).expect("one byte a character"))
        .collect();
    STANDARD.encode(bytes)
}

/// The ACP v2 entity a `session/update` creates or changes, as its stream's key.
fn v2_entity(frame: &Incoming) -> Option<StreamKey> {
    let Incoming::Notification(n) = frame else {
        return None;
    };
    if n.method != "session/update" {
        return None;
    }
    let params = n.params.as_ref()?;
    let (entity, id) = Entity::of(params.get("update")?)?;
    Some(StreamKey {
        session: params.get("sessionId")?.as_str()?.to_string(),
        kind: entity.chunk.to_string(),
        entity: id.to_string(),
    })
}

/// What an ACP v2 message that is no text chunk does to the held text.
enum Effect {
    /// It adds something else to this entity, so the text before it leaves first.
    Appends(StreamKey),
    /// It replaces all the entity's chunks added up to, the held text included.
    Replaces(StreamKey),
    /// The session's foreground work has ended, and with it the messages it wrote.
    Ends(String),
    None,
}

fn v2_effect(frame: &Incoming) -> Effect {
    let update = match frame {
        Incoming::Notification(n) if n.method == "session/update" => {
            n.params.as_ref().map_or(&Value::Null, |p| &p["update"])
        }
        _ => return Effect::None,
    };
    if let (Some(key), Some((entity, _))) = (v2_entity(frame), Entity::of(update)) {
        return if update["sessionUpdate"] == entity.chunk {
            Effect::Appends(key)
        } else if update.get(entity.content).is_some() {
            Effect::Replaces(key)
        } else {
            Effect::None
        };
    }
    let idle = update["sessionUpdate"] == "state_update" && update["state"] == "idle";
    match session_of(frame).filter(|_| idle) {
        Some(session) => Effect::Ends(session),
        None => Effect::None,
    }
}

/// Whether a stream may go on in the background while its session is idle.
fn v2_outlives_idle(key: &StreamKey) -> bool {
    matches!(
        key.kind.as_str(),
        "tool_call_content_chunk" | "terminal_output_chunk"
    )
}

/// The stream and the text of an ACP v2 chunk that carries nothing but text; any other is
/// masked whole.
fn v2_stream_chunk(frame: &Incoming) -> Option<(StreamKey, String)> {
    let key = v2_entity(frame)?;
    let Incoming::Notification(n) = frame else {
        return None;
    };
    let update = n.params.as_ref()?.get("update")?;
    let (entity, id) = Entity::of(update)?;
    let text = update.pointer(entity.text_path())?.as_str()?;
    if id.len() > MESSAGE_ID_MAX || *update != entity.chunk_of(id, text) {
        return None;
    }
    let text = if entity.is_terminal() {
        decode_bytes(text)?
    } else {
        text.to_string()
    };
    Some((key, text))
}

/// `(session, kind, text, message id)` for a text chunk update that forms a stream.
fn stream_chunk(frame: &Incoming) -> Option<(String, String, String, Option<String>)> {
    let Incoming::Notification(n) = frame else {
        return None;
    };
    if n.method != "session/update" {
        return None;
    }
    let params = n.params.as_ref()?;
    let update = params.get("update")?;
    let kind = update.get("sessionUpdate")?.as_str()?;
    if !STREAM_KINDS.contains(&kind) {
        return None;
    }
    let content = update.get("content")?;
    if content.get("type")?.as_str()? != "text" {
        return None;
    }
    // A chunk with anything but its text and its message's id to mask (annotations, _meta) is
    // masked whole instead.
    let message_id = match update.get("messageId") {
        None => None,
        Some(Value::String(id)) if id.len() <= MESSAGE_ID_MAX => Some(id.clone()),
        Some(_) => return None,
    };
    let only_text = content
        .as_object()?
        .keys()
        .all(|k| k == "type" || k == "text")
        && update
            .as_object()?
            .keys()
            .all(|k| k == "sessionUpdate" || k == "content" || k == "messageId");
    if !only_text {
        return None;
    }
    Some((
        params.get("sessionId")?.as_str()?.to_string(),
        kind.to_string(),
        content.get("text")?.as_str()?.to_string(),
        message_id,
    ))
}

fn with_chunk_text(frame: Incoming, text: &str) -> Incoming {
    match frame {
        Incoming::Notification(mut n) => {
            if let Some(content) = n
                .params
                .as_mut()
                .and_then(|p| p.get_mut("update"))
                .and_then(|u| u.get_mut("content"))
                .and_then(Value::as_object_mut)
            {
                content.insert("text".into(), Value::String(text.to_string()));
            }
            Incoming::Notification(n)
        }
        other => other,
    }
}

fn session_of(frame: &Incoming) -> Option<String> {
    let params = match frame {
        Incoming::Request(r) => r.params.as_ref(),
        Incoming::Notification(n) => n.params.as_ref(),
        Incoming::Response(_) => None,
    }?;
    params
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const SECRET: &str = "s3cr3t-value-ABCDEFG";

    fn list() -> Arc<MaskList> {
        Arc::new(MaskList::new(&[SECRET.to_string()], &["brt_".to_string()]))
    }

    fn chunk(text: &str) -> Incoming {
        Incoming::from_value(json!({"jsonrpc":"2.0","method":"session/update","params":{
            "sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}}}}))
        .unwrap()
    }

    fn chunk_in(message: &str, text: &str) -> Incoming {
        Incoming::from_value(json!({"jsonrpc":"2.0","method":"session/update","params":{
            "sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","messageId":message,
            "content":{"type":"text","text":text}}}}))
        .unwrap()
    }

    /// opencode names each chunk's message (SPT-19): a literal split across two chunks of one
    /// message is still caught, and held text leaves with its own message's id when the next
    /// message starts.
    #[test]
    fn chunks_with_a_message_id_form_one_stream_per_message() {
        let mut m = Masker::new(list());
        let mut out = m.process(chunk_in("m1", &format!("the key is {}", &SECRET[..8])));
        out.extend(m.process(chunk_in("m1", &format!("{} ok", &SECRET[8..]))));
        out.extend(m.release_due(Instant::now() + RELEASE_AFTER));
        let all = texts(&out);
        assert!(!all.contains(SECRET) && all.contains("***"), "{all}");

        let mut m = Masker::new(list());
        let mut out = m.process(chunk_in("m1", "first message, held tail"));
        out.extend(m.process(chunk_in("m2", "second")));
        out.extend(m.release_due(Instant::now() + RELEASE_AFTER));
        let ids: Vec<String> = out
            .iter()
            .filter_map(|f| match f {
                Incoming::Notification(n) => n.params.as_ref()?["update"]["messageId"]
                    .as_str()
                    .map(str::to_string),
                _ => None,
            })
            .collect();
        assert!(
            ids.iter().take_while(|i| *i == "m1").count() >= 1,
            "{ids:?}"
        );
        let first_m2 = ids.iter().position(|i| i == "m2").unwrap();
        assert!(ids[..first_m2].iter().all(|i| i == "m1"), "{ids:?}");
        assert!(texts(&out).starts_with("first message, held tail"));
    }

    fn texts(frames: &[Incoming]) -> String {
        frames
            .iter()
            .filter_map(|f| match f {
                Incoming::Notification(n) => n
                    .params
                    .as_ref()
                    .and_then(|p| p["update"]["content"]["text"].as_str().map(str::to_string)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_secret_split_across_three_chunks_never_leaves() {
        let mut m = Masker::new(list());
        let mut out = Vec::new();
        for part in ["token is s3cr", "3t-value-AB", "CDEFG, done"] {
            out.extend(m.process(chunk(part)));
        }
        out.extend(m.process(Incoming::from_value(json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"plan","entries":[]}}})).unwrap()));
        let all = texts(&out);
        assert!(!all.contains("s3cr"), "{all}");
        assert_eq!(all, "token is ***, done");
    }

    #[test]
    fn a_json_escaped_secret_is_masked_as_decoded_text() {
        let mut m = Masker::new(Arc::new(MaskList::new(
            &["quote\"and\\slash".to_string()],
            &[],
        )));
        let frame = Incoming::parse(br#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"tool_call","title":"x quote\"and\\slash y"}}}"#).unwrap();
        let out = m.process(frame);
        let Incoming::Notification(n) = &out[0] else {
            panic!()
        };
        assert_eq!(n.params.as_ref().unwrap()["update"]["title"], "x *** y");
    }

    #[test]
    fn encoded_forms_and_keys_are_masked_but_ids_are_not() {
        let mut m = Masker::new(list());
        let b64 = STANDARD.encode(SECRET);
        let frame = Incoming::from_value(json!({"jsonrpc":"2.0","method":"session/update","params":{
            "sessionId": SECRET,
            "update":{"sessionUpdate":"tool_call","toolCallId":"t1","rawInput":{"auth": format!("Basic {b64}"), SECRET: 1}}}})).unwrap();
        let out = m.process(frame);
        let Incoming::Notification(n) = &out[0] else {
            panic!()
        };
        let p = n.params.as_ref().unwrap();
        assert_eq!(p["sessionId"], SECRET, "an id field is never masked");
        assert_eq!(p["update"]["rawInput"]["auth"], "Basic ***");
        assert!(p["update"]["rawInput"].get("***").is_some(), "{p}");
    }

    #[test]
    fn a_key_block_across_chunks_is_held_then_masked_whole() {
        let mut m = Masker::new(list());
        let mut out = Vec::new();
        for part in [
            "key:\n-----BEGIN RSA PRIV",
            "ATE KEY-----\nMIIEow",
            "IBAAK\n-----END RSA PRIVATE KEY-----\nafter",
        ] {
            out.extend(m.process(chunk(part)));
        }
        out.extend(m.release_due(Instant::now() + RELEASE_AFTER));
        let all = texts(&out);
        assert!(!all.contains("MIIE"), "{all}");
        assert_eq!(all, "key:\n***\n***\n***\nafter");
    }

    #[test]
    fn a_bearer_token_at_a_chunks_end_waits_for_its_rest() {
        let mut m = Masker::new(list());
        let mut out = m.process(chunk("use brt_abc"));
        out.extend(m.process(chunk("def123 now")));
        out.extend(m.release_due(Instant::now() + RELEASE_AFTER));
        assert_eq!(texts(&out), "use *** now");
    }

    #[test]
    fn held_text_is_released_after_the_delay() {
        let mut m = Masker::new(list());
        // Shorter than the hold-back: held whole, then released after the delay.
        let out = m.process(chunk("hello"));
        assert!(out.is_empty(), "nothing leaves before the delay");
        let rest = m.release_due(Instant::now() + RELEASE_AFTER);
        assert_eq!(texts(&rest), "hello");
        assert!(m.next_deadline().is_none());
    }

    #[test]
    fn a_response_releases_held_text_before_it() {
        let mut m = Masker::new(list());
        assert!(m.process(chunk("the answer")).is_empty());
        let response = Incoming::from_value(
            json!({"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}),
        )
        .unwrap();
        let out = m.process(response);
        assert_eq!(out.len(), 2);
        assert_eq!(texts(&out[..1]), "the answer");
        assert!(matches!(out[1], Incoming::Response(_)));
    }

    #[test]
    fn short_literals_are_skipped_and_an_empty_list_passes_everything() {
        let short = MaskList::new(&["short".to_string()], &[]);
        assert!(short.is_empty());
        let mut m = Masker::new(Arc::new(MaskList::default()));
        let out = m.process(chunk("anything"));
        assert_eq!(texts(&out), "anything");
    }

    #[test]
    fn the_baton_fixtures_hold() {
        let fixture: Value =
            serde_json::from_str(include_str!("../tests/fixtures/baton-mask.json")).unwrap();
        let prefixes: Vec<String> = fixture["prefixes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p.as_str().unwrap().to_string())
            .collect();
        let list = MaskList::new(&[], &prefixes);
        for case in fixture["cases"].as_array().unwrap() {
            let (got, _) = list.mask_whole(case["in"].as_str().unwrap());
            assert_eq!(got, case["out"].as_str().unwrap(), "{}", case["in"]);
        }
    }

    fn v2_frame(update: Value) -> Incoming {
        Incoming::from_value(crate::acp_v2::session_update("s1", update)).unwrap()
    }

    fn v2_updates(frames: Vec<Incoming>) -> Vec<Value> {
        frames
            .iter()
            .map(|f| serde_json::from_slice::<Value>(&f.to_vec().unwrap()).unwrap())
            .map(|v| v["params"]["update"].clone())
            .collect()
    }

    fn v2_masker(literals: &[String]) -> Masker {
        let mut all = literals.to_vec();
        all.extend(byte_views(literals));
        let mut m = Masker::new(Arc::new(MaskList::new(&all, &[])));
        m.use_v2();
        m
    }

    /// SPT-11: under ACP v2 two entities' chunks interleave, and neither ends the other's
    /// stream; each keeps its place by a first chunk that leaves at once.
    #[test]
    fn a_secret_split_around_another_entitys_chunks_is_masked_under_v2() {
        let mut m = v2_masker(&[SECRET.to_string()]);
        let message = |id: &str, text: &str| {
            v2_frame(
                json!({"sessionUpdate": "agent_message_chunk", "messageId": id,
                "content": {"type": "text", "text": text}}),
            )
        };
        let tool = |text: &str| {
            v2_frame(
                json!({"sessionUpdate": "tool_call_content_chunk", "toolCallId": "t",
                "content": {"type": "content", "content": {"type": "text", "text": text}}}),
            )
        };
        let first = v2_updates(m.process(message("m1", &SECRET[..9])));
        assert_eq!(first[0]["content"]["text"], "", "{first:?}");
        let mut out = first;
        for frame in [
            tool(&SECRET[..5]),
            message("m2", "other"),
            tool(&SECRET[5..]),
            message("m1", &SECRET[9..]),
            v2_frame(json!({"sessionUpdate": "state_update", "state": "idle"})),
        ] {
            out.extend(v2_updates(m.process(frame)));
        }
        // Idle is the messages' end, but a tool call may go on in the background: it waits.
        assert_eq!(out.last().unwrap()["sessionUpdate"], "state_update");
        assert_eq!(m.streams.len(), 1, "the messages' streams are forgotten");
        out.extend(v2_updates(m.release_due(Instant::now() + RELEASE_AFTER)));
        let text = |field: &str, id: &str, at: &str| -> String {
            out.iter()
                .filter(|u| u[field] == id)
                .filter_map(|u| u.pointer(at).and_then(Value::as_str))
                .collect()
        };
        assert_eq!(text("messageId", "m1", "/content/text"), MASK);
        assert_eq!(text("messageId", "m2", "/content/text"), "other");
        assert_eq!(text("toolCallId", "t", "/content/content/text"), MASK);
    }

    /// SPT-11: what may come in the middle of a stream under ACP v2 does not end it: an answer to
    /// any request, an update of the same entity that leaves its content alone, another kind of
    /// update, a request, and for background work its session's idle state.
    #[test]
    fn nothing_in_the_middle_of_a_v2_stream_lets_a_split_secret_through() {
        let message = |text: &str| {
            json!({"sessionUpdate": "agent_message_chunk", "messageId": "m",
                "content": {"type": "text", "text": text}})
        };
        let tool = |text: &str| {
            json!({"sessionUpdate": "tool_call_content_chunk", "toolCallId": "t",
                "content": {"type": "content", "content": {"type": "text", "text": text}}})
        };
        let terminal = |text: &str| {
            json!({"sessionUpdate": "terminal_output_chunk", "terminalId": "x",
                "data": STANDARD.encode(text)})
        };
        let frame = |v: Value| Incoming::from_value(v).unwrap();
        let answer = frame(json!({"jsonrpc": "2.0", "id": 5, "result": {"messageId": "u"}}));
        let request = frame(
            json!({"jsonrpc": "2.0", "id": 9, "method": "session/request_permission",
                "params": {"sessionId": "s", "options": []}}),
        );
        let usage = v2_frame(json!({"sessionUpdate": "usage_update", "used": 1}));
        let running = v2_frame(json!({"sessionUpdate": "state_update", "state": "running"}));
        let idle = v2_frame(json!({"sessionUpdate": "state_update", "state": "idle"}));
        let status = v2_frame(
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "t",
            "status": "in_progress"}),
        );
        let exit = v2_frame(
            json!({"sessionUpdate": "terminal_update", "terminalId": "x",
            "exitStatus": {"exitCode": 0}}),
        );
        let (head, tail) = SECRET.split_at(9);
        for (chunk, between) in [
            (&message as &dyn Fn(&str) -> Value, answer.clone()),
            (&message, request),
            (&message, usage.clone()),
            (&message, running),
            (&tool, status),
            (&tool, idle.clone()),
            (&terminal, exit),
            (&terminal, idle),
            (&terminal, answer),
        ] {
            let mut m = v2_masker(&[SECRET.to_string()]);
            let mut out = m.process(v2_frame(chunk(head)));
            let passed = m.process(between.clone());
            assert_eq!(passed.len(), 1, "it passes on its own: {between:?}");
            out.extend(m.process(v2_frame(chunk(tail))));
            // What is still held at the end of the session leaves with it.
            out.extend(m.finish());
            let text: String = v2_updates(out)
                .iter()
                .map(|u| match u["data"].as_str() {
                    Some(data) => String::from_utf8(STANDARD.decode(data).unwrap()).unwrap(),
                    None => ["/content/text", "/content/content/text"]
                        .iter()
                        .find_map(|at| u.pointer(at).and_then(Value::as_str))
                        .unwrap()
                        .to_string(),
                })
                .collect();
            assert_eq!(text, MASK, "{between:?}");
        }
    }

    /// SPT-11: a whole update replaces what the chunks added up to, so the text still held of
    /// them is dropped; a chunk that is not text comes after the text before it.
    #[test]
    fn a_whole_v2_update_replaces_held_text_and_another_chunk_follows_it() {
        let chunk = |content: Value| {
            v2_frame(
                json!({"sessionUpdate": "agent_message_chunk", "messageId": "m",
                "content": content}),
            )
        };
        let mut m = v2_masker(&[SECRET.to_string()]);
        m.process(chunk(json!({"type": "text", "text": &SECRET[..9]})));
        let whole = json!({"sessionUpdate": "agent_message", "messageId": "m",
            "content": [{"type": "text", "text": SECRET}]});
        let out = v2_updates(m.process(v2_frame(whole)));
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!(out[0]["content"][0]["text"], MASK);
        assert!(m.finish().is_empty());

        m.process(chunk(json!({"type": "text", "text": "look: "})));
        let image = chunk(json!({"type": "image", "data": "aGk=", "mimeType": "image/png"}));
        let out = v2_updates(m.process(image));
        assert_eq!(out[0]["content"]["text"], "look: ");
        assert_eq!(out[1]["content"]["type"], "image");
    }

    /// SPEC R-SPT-29: entities that send nothing worth holding are not kept without end.
    #[test]
    fn emptied_v2_streams_are_bounded() {
        let mut m = v2_masker(&[SECRET.to_string()]);
        for n in 0..3 * STREAMS_MAX {
            m.process(v2_frame(json!({"sessionUpdate": "agent_message_chunk",
                "messageId": n.to_string(), "content": {"type": "text", "text": ""}})));
        }
        assert!(m.streams.len() <= STREAMS_MAX);
    }

    /// SPT-11: a terminal's bytes are masked inside their base64, a literal that is not ASCII
    /// and chunks that split its characters included; bytes that are no text are kept.
    #[test]
    fn a_terminals_base64_is_masked_as_the_bytes_it_is() {
        let secret = "pässwörd-0001";
        let mut m = v2_masker(&[secret.to_string()]);
        let mut bytes = vec![0xff, b' '];
        bytes.extend(secret.as_bytes());
        bytes.extend([b' ', 0xfe]);
        let mut got = Vec::new();
        let chunks = bytes.chunks(1).map(|b| {
            json!({"sessionUpdate": "terminal_output_chunk", "terminalId": "t",
                "data": STANDARD.encode(b)})
        });
        let end = json!({"sessionUpdate": "terminal_update", "terminalId": "t",
            "exitStatus": {"exitCode": 0}});
        let mut out: Vec<Incoming> = chunks
            .chain([end])
            .flat_map(|update| m.process(v2_frame(update)))
            .collect();
        out.extend(m.release_due(Instant::now() + RELEASE_AFTER));
        for u in v2_updates(out) {
            if let Some(data) = u["data"].as_str() {
                got.extend(STANDARD.decode(data).unwrap());
            }
        }
        assert_eq!(got, b"\xff *** \xfe");

        let snapshot = json!({"sessionUpdate": "terminal_update", "terminalId": "t",
            "command": format!("echo {secret}"), "output": {"data": STANDARD.encode(&bytes)}});
        let out = v2_updates(m.process(v2_frame(snapshot)));
        let data = out[0]["output"]["data"].as_str().unwrap();
        assert_eq!(STANDARD.decode(data).unwrap(), b"\xff *** \xfe");
        assert_eq!(out[0]["command"], "echo ***");
    }

    /// SPT-11: a client may read base64 that a strict decoder refuses, so the masker reads it
    /// too; what it cannot read it does not pass on.
    #[test]
    fn terminal_output_in_loose_base64_is_masked_and_in_none_is_replaced() {
        // The `>` and `?` give the two alphabets something to differ in.
        let text = format!("x TOKEN={SECRET} >>>???");
        let padded = STANDARD.encode(&text);
        assert!(padded.ends_with('=') && padded.contains(['+', '/']));
        let bare = padded.trim_end_matches('=').to_string();
        let (head, tail) = padded.split_at(10);
        let masked = "x TOKEN=*** >>>???";
        for (data, want) in [
            (padded.clone(), masked),
            (bare.clone(), masked),
            (URL_SAFE.encode(&text), masked),
            (URL_SAFE_NO_PAD.encode(&text), masked),
            (format!("{padded}\n"), masked),
            (format!("{head}\r\n {tail}"), masked),
            (format!("{padded}{padded}"), MASK),
            (format!("{bare}*"), MASK),
            (text.clone(), MASK),
        ] {
            let read = |v: &Value| {
                String::from_utf8(STANDARD.decode(v.as_str().unwrap()).unwrap()).unwrap()
            };
            let mut m = v2_masker(&[SECRET.to_string()]);
            let chunk = json!({"sessionUpdate": "terminal_output_chunk", "terminalId": "t",
                "data": data});
            let mut out = m.process(v2_frame(chunk));
            out.extend(m.finish());
            let got: String = v2_updates(out).iter().map(|u| read(&u["data"])).collect();
            assert_eq!(got, want, "a chunk of {data:?}");

            // Neither field hides the other.
            let before = m.matches;
            let whole = json!({"sessionUpdate": "terminal_update", "terminalId": "t",
                "data": data, "output": {"data": data}});
            let out = v2_updates(m.process(v2_frame(whole)));
            assert_eq!(read(&out[0]["data"]), want, "{data:?}");
            assert_eq!(read(&out[0]["output"]["data"]), want, "{data:?}");
            assert_eq!(m.matches - before, 2, "both are counted: {data:?}");
        }
    }
}
