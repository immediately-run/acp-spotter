//! What an ACP v2 client is sent from the journal ([SPT-11](../../../tickets/SPT-11.md); SPEC
//! R-SPT-16, R-SPT-25). ACP v2 says what a replay holds: the conversation's history, without
//! past states and settings, then each session's current ones. The current state is read from the
//! same records, so it is the state as of the replay's last record, and live updates follow it.

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use crate::acp_v2::{Entity, author_patch, patch, session_update};
use crate::journal::kind;
use crate::replay::frames_for;

/// What a client is to be sent, and for which session: the root, which the client opened.
#[derive(Debug, Clone)]
pub struct Wanted {
    pub root: String,
    pub what: What,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum What {
    /// The history, then the current state: a first `session/new`.
    History,
    /// The same with each session's `replay_complete` between: `session/resume` with
    /// `replayFrom`.
    Resume,
    /// The current state alone: `session/resume` without it.
    Current,
}

/// Updates that say what is so now. Past ones are not history (ACP v2 session setup, "Replay
/// contents"); the last of each is sent at the end, the state last of all.
const CURRENT: &[&str] = &[
    "config_option_update",
    "available_commands_update",
    "session_info_update",
    "usage_update",
    "state_update",
];
/// Those of them whose updates patch the last one field by field; the others replace it.
const PATCHES: &[&str] = &["session_info_update", "usage_update"];
/// The session's own lists. They are not replayed: the answer that opens the session carries
/// them as they are now, and an older update sent after it would replace them.
const IN_THE_ANSWER: &[&str] = &["config_option_update", "available_commands_update"];
/// Live-only updates, never replayed.
const LIVE_ONLY: &[&str] = &["notice", "replay_complete"];

/// An entity: its session, its kind (its whole update's name) and its id.
type EntityKey = (String, &'static str, String);

pub struct Replay {
    wanted: Wanted,
    seen: HashSet<EntityKey>,
    /// Each child session in the order announced, so a parent comes before its children: its
    /// parent, its id, and its `subagent_update`s merged.
    children: Vec<(String, String, Value)>,
    current: HashMap<(String, &'static str), Value>,
    /// The second pass of `What::Current`: the background work the current states name, which
    /// must be sent before the states that name it.
    listed: Option<HashSet<EntityKey>>,
}

impl Replay {
    pub fn new(wanted: Wanted) -> Self {
        Self {
            wanted,
            seen: HashSet::new(),
            children: Vec::new(),
            current: HashMap::new(),
            listed: None,
        }
    }

    /// The frames one record adds to the replay.
    pub fn frames(&mut self, record: &Value) -> Vec<Value> {
        let mut out = Vec::new();
        for frame in frames_of(record) {
            if frame["method"] != "session/update" {
                if self.wanted.what != What::Current {
                    out.push(frame);
                }
                continue;
            }
            if self.listed.is_none() && !self.note(&frame) {
                continue;
            }
            let entity = entity_key(&frame);
            let wanted = match &self.listed {
                Some(listed) => entity.as_ref().is_some_and(|key| listed.contains(key)),
                None => self.wanted.what != What::Current,
            };
            if !wanted {
                continue;
            }
            // A client may hold the entity already, from an earlier connection: it is emptied
            // before its chunks append to it again.
            let update = &frame["params"]["update"];
            if let Some(key) = entity
                && self.seen.insert(key)
                && let Some((entity, id)) = Entity::of(update)
            {
                let whole = update["sessionUpdate"] == entity.update
                    && update.get(entity.content).is_some();
                if !whole {
                    let session = frame["params"]["sessionId"].as_str().unwrap_or("");
                    out.push(session_update(session, entity.emptied(id)));
                }
            }
            out.push(frame);
        }
        out
    }

    /// Keep what an update says of the current state. Returns whether it is also history.
    fn note(&mut self, frame: &Value) -> bool {
        let session = frame["params"]["sessionId"].as_str().unwrap_or("");
        let update = &frame["params"]["update"];
        let kind = update["sessionUpdate"].as_str().unwrap_or("");
        if kind == "subagent_update"
            && let Some(child) = update["sessionId"].as_str()
        {
            match self.children.iter_mut().find(|(_, id, _)| id == child) {
                Some((_, _, merged)) => patch(merged, update),
                None => {
                    let mut merged = json!({});
                    patch(&mut merged, update);
                    self.children
                        .push((session.to_string(), child.to_string(), merged));
                }
            }
        }
        if let Some(kind) = CURRENT.iter().find(|k| **k == kind) {
            if session == self.wanted.root && IN_THE_ANSWER.contains(kind) {
                return false;
            }
            let key = (session.to_string(), *kind);
            if PATCHES.contains(kind) {
                patch(self.current.entry(key).or_insert_with(|| json!({})), update);
            } else {
                self.current.insert(key, update.clone());
            }
            return false;
        }
        !LIVE_ONLY.contains(&kind)
    }

    /// The frames after the last record, and whether the records are to be read once more.
    pub fn finish(&mut self) -> (Vec<Value>, bool) {
        if self.listed.is_some() {
            return (self.current_updates(), false);
        }
        let mut out = Vec::new();
        if self.wanted.what == What::Resume {
            for session in self.sessions() {
                out.push(session_update(
                    &session,
                    json!({"sessionUpdate": "replay_complete"}),
                ));
            }
        }
        for (parent, _, merged) in &self.children {
            out.push(session_update(parent, merged.clone()));
        }
        if self.wanted.what == What::Current {
            let listed = self.background();
            if !listed.is_empty() {
                self.listed = Some(listed);
                return (out, true);
            }
        }
        out.extend(self.current_updates());
        (out, false)
    }

    fn sessions(&self) -> Vec<String> {
        std::iter::once(self.wanted.root.clone())
            .chain(self.children.iter().map(|(_, id, _)| id.clone()))
            .collect()
    }

    fn current_updates(&self) -> Vec<Value> {
        let mut out = Vec::new();
        for session in self.sessions() {
            for kind in CURRENT {
                match self.current.get(&(session.clone(), *kind)) {
                    Some(update) => out.push(session_update(&session, update.clone())),
                    // A session that has reported no state is idle; every resume says so.
                    None if *kind == "state_update" && session == self.wanted.root => {
                        out.push(session_update(
                            &session,
                            json!({"sessionUpdate": "state_update", "state": "idle"}),
                        ));
                    }
                    None => {}
                }
            }
        }
        out
    }

    /// The terminals and tool calls the current states list as background work.
    fn background(&self) -> HashSet<EntityKey> {
        self.current
            .iter()
            .filter(|((_, kind), _)| *kind == "state_update")
            .flat_map(|((session, _), state)| {
                state["background"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|item| {
                        let (kind, id) = match item["type"].as_str()? {
                            "terminal" => ("terminal_update", &item["terminalId"]),
                            "tool_call" => ("tool_call_update", &item["toolCallId"]),
                            _ => return None,
                        };
                        Some((session.clone(), kind, id.as_str()?.to_string()))
                    })
            })
            .collect()
    }
}

fn entity_key(frame: &Value) -> Option<EntityKey> {
    let (entity, id) = Entity::of(&frame["params"]["update"])?;
    Some((
        frame["params"]["sessionId"].as_str()?.to_string(),
        entity.update,
        id.to_string(),
    ))
}

/// The frames a record stood for under ACP v2: the agent's own user message in place of the
/// server's echo, and its author when the prompt was inserted.
fn frames_of(record: &Value) -> Vec<Value> {
    let (m, by) = (&record["m"], &record["by"]);
    let method = m["method"].as_str().unwrap_or("");
    match record["k"].as_str().unwrap_or("") {
        kind::ACP_IN if method == "session/prompt" => Vec::new(),
        kind::ACP_IN
            if !by.is_null() && matches!(method, "tool_call/cancel" | "terminal/cancel") =>
        {
            vec![json!({"jsonrpc": "2.0", "method": "_spotter/input",
                "params": {"author": by, "method": method, "params": m["params"]}})]
        }
        kind::PROMPT_INSERTED => vec![author_patch(
            record["s"].as_str().unwrap_or(""),
            m["messageId"].as_str().unwrap_or(""),
            by,
        )],
        _ => {
            let mut frames = frames_for(record);
            frames.iter_mut().for_each(mend_cut_output);
            frames
        }
    }
}

/// The journal cuts a long string to its ends around `…` (SPEC R-SPT-17), which breaks a
/// terminal's base64: its two ends are decoded apart, and the `…` put between them as output.
fn mend_cut_output(frame: &mut Value) {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    for at in ["/params/update/data", "/params/update/output/data"] {
        let is_terminal =
            Entity::of(&frame["params"]["update"]).is_some_and(|(e, _)| e.is_terminal());
        if let Some(data) = frame.pointer_mut(at)
            && is_terminal
            && let Some((head, tail)) = data.as_str().and_then(|d| d.split_once('…'))
        {
            let mut bytes = STANDARD.decode(head).unwrap_or_default();
            bytes.extend("…".as_bytes());
            bytes.extend(STANDARD.decode(tail).unwrap_or_default());
            *data = Value::String(STANDARD.encode(bytes));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn out(session: &str, update: Value) -> Value {
        json!({"k": "acp.out", "by": null, "s": session, "m": session_update(session, update)})
    }

    fn replay(what: What, records: &[Value]) -> Vec<Value> {
        let mut replay = Replay::new(Wanted {
            root: "root".into(),
            what,
        });
        let mut got = Vec::new();
        loop {
            got.extend(records.iter().flat_map(|r| replay.frames(r)));
            let (frames, again) = replay.finish();
            got.extend(frames);
            if !again {
                return got.iter().map(|f| f["params"]["update"].clone()).collect();
            }
        }
    }

    /// The last of each current value, session metadata merged field by field, a cleared field
    /// gone; a session that never reported a state is idle.
    #[test]
    fn current_values_are_sent_once_as_they_are_now() {
        let info = |title: Value, at: Value| {
            let mut u = json!({"sessionUpdate": "session_info_update"});
            for (key, value) in [("title", title), ("updatedAt", at)] {
                if value != "omitted" {
                    u[key] = value;
                }
            }
            out("root", u)
        };
        let records = [
            info(json!("one"), json!("t1")),
            out(
                "root",
                json!({"sessionUpdate": "usage_update", "used": 1, "size": 9, "cost": {"amount": 1}}),
            ),
            out(
                "root",
                json!({"sessionUpdate": "notice", "message": "live only"}),
            ),
            info(json!("omitted"), json!("t2")),
            out(
                "root",
                json!({"sessionUpdate": "usage_update", "used": 2, "cost": null}),
            ),
        ];
        let want = [
            json!({"sessionUpdate": "session_info_update", "title": "one", "updatedAt": "t2"}),
            json!({"sessionUpdate": "usage_update", "used": 2, "size": 9}),
            json!({"sessionUpdate": "state_update", "state": "idle"}),
        ];
        assert_eq!(replay(What::History, &records), want);
        assert_eq!(replay(What::Current, &records), want);
    }

    /// The session's own lists come with the answer that opens it, so none is replayed over
    /// them; a child has no such answer, so its last ones are sent.
    #[test]
    fn the_sessions_own_lists_are_left_to_its_answer() {
        let lists = |session: &str, n: u64| {
            [
                out(
                    session,
                    json!({"sessionUpdate": "config_option_update", "configOptions": [n]}),
                ),
                out(
                    session,
                    json!({"sessionUpdate": "available_commands_update", "availableCommands": [n]}),
                ),
            ]
        };
        let child = out(
            "root",
            json!({"sessionUpdate": "subagent_update", "sessionId": "child"}),
        );
        let records: Vec<Value> = [vec![child], lists("root", 1).to_vec()]
            .into_iter()
            .chain([lists("child", 1).to_vec(), lists("child", 2).to_vec()])
            .flatten()
            .collect();
        for what in [What::History, What::Resume, What::Current] {
            let got: Vec<Value> = replay(what, &records)
                .into_iter()
                .filter(|u| {
                    u.get("configOptions").is_some() || u.get("availableCommands").is_some()
                })
                .collect();
            assert_eq!(
                got,
                [
                    json!({"sessionUpdate": "config_option_update", "configOptions": [2]}),
                    json!({"sessionUpdate": "available_commands_update", "availableCommands": [2]}),
                ],
                "{what:?}"
            );
        }
    }

    /// A terminal output the journal cut is still base64, its ends intact.
    #[test]
    fn a_cut_terminal_output_is_still_base64() {
        use base64::Engine;
        use base64::engine::general_purpose::STANDARD;
        let cut = format!("{}…{}", STANDARD.encode("abc"), STANDARD.encode("xyz"));
        let record = out(
            "root",
            json!({"sessionUpdate": "terminal_output_chunk", "terminalId": "t", "data": cut}),
        );
        let got = replay(What::History, &[record]);
        assert_eq!(
            got[0],
            json!({"sessionUpdate": "terminal_update", "terminalId": "t", "output": {"data": ""}})
        );
        let bytes = STANDARD.decode(got[1]["data"].as_str().unwrap()).unwrap();
        assert_eq!(String::from_utf8(bytes).unwrap(), "abc…xyz");
    }
}
