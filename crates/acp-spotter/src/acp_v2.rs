//! ACP v2's wire facts, shared by the masker, the replay and the mux actor
//! ([SPT-11](../../../tickets/SPT-11.md); SPEC R-SPT-25). Used only in a session that negotiated
//! v2: with `acp_v2` off in the configuration, nothing here runs.
//!
//! Spotter reads only what it must to route: which session a message is for, which entity an
//! update belongs to, and the few updates that say what the session's current state is. Every
//! other update, a `_`-prefixed variant included, is passed on as it came.

use serde_json::{Value, json};

pub const VERSION: u64 = 2;
/// ACP v2's error codes the server answers with or reads itself.
/// A request cancelled before it was done; for a prompt, before it was inserted.
pub const ERR_CANCELLED: i64 = -32800;
pub const ERR_INVALID_REQUEST: i64 = -32600;
pub const ERR_UNKNOWN_SESSION: i64 = -32002;
pub const ERR_UNSUPPORTED_VERSION: i64 = -32022;

/// A kind of entity the agent creates and then updates by id: its whole update, the chunk that
/// appends to it, the field that names it, and the field its chunks append to.
#[derive(Debug, PartialEq, Eq)]
pub struct Entity {
    pub update: &'static str,
    pub chunk: &'static str,
    pub id: &'static str,
    pub content: &'static str,
}

pub const ENTITIES: &[Entity] = &[
    entity("user_message", "user_message_chunk", "messageId", "content"),
    entity(
        "agent_message",
        "agent_message_chunk",
        "messageId",
        "content",
    ),
    entity(
        "agent_thought",
        "agent_thought_chunk",
        "messageId",
        "content",
    ),
    entity(
        "session_message",
        "session_message_chunk",
        "messageId",
        "content",
    ),
    entity(
        "tool_call_update",
        "tool_call_content_chunk",
        "toolCallId",
        "content",
    ),
    entity(
        "terminal_update",
        "terminal_output_chunk",
        "terminalId",
        "output",
    ),
    entity(
        "compaction_update",
        "compaction_summary_chunk",
        "compactionId",
        "summary",
    ),
];

const fn entity(
    update: &'static str,
    chunk: &'static str,
    id: &'static str,
    content: &'static str,
) -> Entity {
    Entity {
        update,
        chunk,
        id,
        content,
    }
}

impl Entity {
    /// The entity an update creates or changes, and its id.
    pub fn of(update: &Value) -> Option<(&'static Entity, &str)> {
        let kind = update.get("sessionUpdate")?.as_str()?;
        let entity = ENTITIES
            .iter()
            .find(|e| e.update == kind || e.chunk == kind)?;
        Some((entity, update.get(entity.id)?.as_str()?))
    }

    /// Where a chunk's text is: a terminal's is base64, a tool call's is inside a content item.
    pub fn text_path(&self) -> &'static str {
        match self.chunk {
            "terminal_output_chunk" => "/data",
            "tool_call_content_chunk" => "/content/content/text",
            _ => "/content/text",
        }
    }

    pub fn is_terminal(&self) -> bool {
        self.update == "terminal_update"
    }

    /// A chunk of this entity carrying `text` (a terminal's already encoded) and nothing else.
    pub fn chunk_of(&self, id: &str, text: &str) -> Value {
        let mut update = match self.chunk {
            "terminal_output_chunk" => json!({"data": text}),
            "tool_call_content_chunk" => json!({
                "content": {"type": "content", "content": {"type": "text", "text": text}}}),
            _ => json!({"content": {"type": "text", "text": text}}),
        };
        update["sessionUpdate"] = json!(self.chunk);
        update[self.id] = json!(id);
        update
    }

    /// The update that empties this entity, which a replay sends before its first chunk.
    pub fn emptied(&self, id: &str) -> Value {
        let mut update = json!({"sessionUpdate": self.update});
        update[self.id] = json!(id);
        update[self.content] = if self.is_terminal() {
            json!({"data": ""})
        } else {
            json!([])
        };
        update
    }
}

/// A `session/update` notification.
pub fn session_update(session: &str, update: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": "session/update",
        "params": {"sessionId": session, "update": update}})
}

/// Apply an update that patches by top-level field: `null` clears a field, a value replaces it,
/// and `_meta` is patched the same way by its own keys.
pub fn patch(stored: &mut Value, update: &Value) {
    if let (Some(stored), Some(update)) = (stored.as_object_mut(), update.as_object()) {
        for (key, value) in update {
            if value.is_null() {
                stored.remove(key);
            } else if key == "_meta" && stored.get(key).is_some_and(Value::is_object) {
                patch(&mut stored[key], value);
            } else {
                stored.insert(key.clone(), value.clone());
            }
        }
    }
}

/// Whether a `capabilities` value lets the client cancel: `{}` does, omitted and `null` do not.
pub fn may_cancel(capabilities: &Value) -> bool {
    capabilities["cancel"].is_object()
}

/// The author of an inserted user message, as a patch of that message's metadata: ACP v2 lets
/// it arrive before or after the agent's own `user_message` (SPEC R-SPT-8, R-SPT-25).
pub fn author_patch(session: &str, message: &str, author: &Value) -> Value {
    session_update(
        session,
        json!({"sessionUpdate": "user_message", "messageId": message,
            "_meta": {"spotter": {"author": author}}}),
    )
}
