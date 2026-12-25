//! Who may send what: the authority table, by author class and mode, deny by default
//! ([SPT-4](../../../tickets/SPT-4.md); SPEC R-SPT-32, R-SPT-8, R-SPT-10).
//!
//! A pure function from (who sent it, the message) to a verdict. The mux actor applies it to
//! every client that carries an authority; spawn mode's clients, and the server's own launch
//! client, carry none and keep acp-mux's behaviour.

use std::sync::Arc;

use serde_json::{Map, Value};

use crate::jsonrpc::{Id, Incoming, IncomingNotification, IncomingRequest};

/// The transport an input arrived on (SPEC R-SPT-7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthorClass {
    Operator,
    Person,
    Local,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    View,
    Steer,
}

/// What one client may do, fixed when it connects.
#[derive(Debug, Clone)]
pub struct Authority {
    pub class: AuthorClass,
    /// The join's subject for a person, `operator` or `local` otherwise.
    pub sub: String,
    pub mode: Mode,
    /// The modes and configuration options a `steer` person may set (SPEC R-SPT-32).
    pub steer_modes: Arc<Vec<String>>,
    pub steer_config_options: Arc<Vec<String>>,
}

impl Authority {
    pub fn steers(&self) -> bool {
        match self.class {
            AuthorClass::Operator => true,
            AuthorClass::Person => self.mode == Mode::Steer,
            AuthorClass::Local => false,
        }
    }
}

/// Spotter's error codes (SPEC R-SPT-28).
pub const NOT_PERMITTED: i64 = -33001;
pub const NOT_IN_SCOPE: i64 = -33004;

#[derive(Debug, PartialEq)]
pub enum Verdict {
    /// Pass this (rebuilt) message to the mux, which forwards it or answers it itself.
    Pass(Incoming),
    /// Refuse a request with an error to its sender.
    Refuse { id: Id, code: i64, message: String },
    /// Drop a notification or a response; nothing is owed to its sender.
    Drop(&'static str),
}

/// The authority table (SPEC R-SPT-32); `v2` when the session negotiated ACP v2, which adds
/// two cancels and a prompt's retry key ([SPT-11](../../../tickets/SPT-11.md)).
pub fn judge(who: &Authority, v2: bool, frame: Incoming) -> Verdict {
    match frame {
        Incoming::Request(req) => judge_request(who, v2, req),
        Incoming::Notification(notif) => judge_notification(who, notif),
        Incoming::Response(resp) => {
            if who.steers() {
                // Whether it answers a request offered to this client and still pending is the
                // mux's to check; it drops any other.
                Verdict::Pass(Incoming::Response(resp))
            } else {
                Verdict::Drop("this client may not answer agent requests")
            }
        }
    }
}

fn refuse(id: Id, code: i64, message: impl Into<String>) -> Verdict {
    Verdict::Refuse {
        id,
        code,
        message: message.into(),
    }
}

fn judge_request(who: &Authority, v2: bool, req: IncomingRequest) -> Verdict {
    if who.class == AuthorClass::Local {
        // A local process's one input is the launch's first prompt, which the server sends
        // itself (SPEC R-SPT-4).
        return refuse(req.id, NOT_PERMITTED, "a local client may send nothing");
    }
    let params = req.params.clone().unwrap_or(Value::Null);
    let rebuilt = |keep: &[&str]| -> Incoming {
        Incoming::Request(IncomingRequest {
            jsonrpc: req.jsonrpc,
            id: req.id.clone(),
            method: req.method.clone(),
            params: Some(pick(&params, keep)),
        })
    };
    match req.method.as_str() {
        // Answered by the server: from the cached handshake, or proxy-locally.
        "initialize" => rebuilt(&["protocolVersion", "clientCapabilities", "clientInfo"]).into(),
        "session/new" => rebuilt(&["cwd", "mcpServers"]).into(),
        "session/attach" | "session/detach" | "_spotter/attach" | "_spotter/detach" => {
            Verdict::Pass(Incoming::Request(IncomingRequest {
                params: req.params.map(strip_spotter_meta_value),
                ..req
            }))
        }
        // Answered by the server from its own state, never forwarded (SPEC R-SPT-12).
        "session/resume" if v2 => rebuilt(&["sessionId", "replayFrom"]).into(),
        "session/load" | "session/resume" => rebuilt(&["sessionId"]).into(),
        "session/prompt" if v2 && who.steers() => {
            rebuilt(&["sessionId", "prompt", "idempotencyKey"]).into()
        }
        "tool_call/cancel" if v2 && who.steers() => rebuilt(&["sessionId", "toolCallId"]).into(),
        "terminal/cancel" if v2 && who.steers() => rebuilt(&["sessionId", "terminalId"]).into(),
        "session/prompt" if who.steers() => rebuilt(&["sessionId", "prompt"]).into(),
        "session/set_mode" if who.steers() => {
            let mode = params.get("modeId").and_then(Value::as_str).unwrap_or("");
            if who.class == AuthorClass::Operator || who.steer_modes.iter().any(|m| m == mode) {
                rebuilt(&["sessionId", "modeId"]).into()
            } else {
                refuse(
                    req.id,
                    NOT_PERMITTED,
                    format!("mode {mode:?} is not one a person may set"),
                )
            }
        }
        "session/set_config_option" if who.steers() => {
            let option = params.get("configId").and_then(Value::as_str).unwrap_or("");
            if who.class == AuthorClass::Operator
                || who.steer_config_options.iter().any(|o| o == option)
            {
                // ACP v2 names the value's type beside it.
                let type_ = v2.then_some("type");
                let keep: Vec<&str> = ["sessionId", "configId", "value"]
                    .into_iter()
                    .chain(type_)
                    .collect();
                rebuilt(&keep).into()
            } else {
                refuse(
                    req.id,
                    NOT_PERMITTED,
                    format!("option {option:?} is not one a person may set"),
                )
            }
        }
        "session/prompt" | "session/set_mode" | "session/set_config_option" => {
            refuse(req.id, NOT_PERMITTED, "a view client may not steer")
        }
        other => refuse(req.id, NOT_PERMITTED, format!("{other} is not permitted")),
    }
}

impl From<Incoming> for Verdict {
    fn from(frame: Incoming) -> Self {
        Verdict::Pass(frame)
    }
}

fn judge_notification(who: &Authority, notif: IncomingNotification) -> Verdict {
    if !who.steers() {
        return Verdict::Drop("this client may send no notification");
    }
    let params = notif.params.clone().unwrap_or(Value::Null);
    let keep: &[&str] = match notif.method.as_str() {
        "session/cancel" => &["sessionId"],
        "$/cancel_request" => &["requestId"],
        _ => return Verdict::Drop("notification not permitted"),
    };
    Verdict::Pass(Incoming::Notification(IncomingNotification {
        jsonrpc: notif.jsonrpc,
        method: notif.method,
        params: Some(pick(&params, keep)),
    }))
}

/// The named members of an object, `spotter` keys under any `_meta` removed; every other member
/// (a top-level `_meta` included) dropped.
fn pick(params: &Value, keep: &[&str]) -> Value {
    let mut out = Map::new();
    if let Value::Object(obj) = params {
        for key in keep {
            if let Some(v) = obj.get(*key) {
                out.insert((*key).to_string(), strip_spotter_meta_value(v.clone()));
            }
        }
    }
    Value::Object(out)
}

/// Remove the `spotter` key from every `_meta` object, at any depth: only the server writes
/// `_meta.spotter` (SPEC R-SPT-8).
pub fn strip_spotter_meta(value: &mut Value) {
    match value {
        Value::Object(obj) => {
            if let Some(Value::Object(meta)) = obj.get_mut("_meta") {
                meta.remove("spotter");
            }
            for v in obj.values_mut() {
                strip_spotter_meta(v);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(strip_spotter_meta),
        _ => {}
    }
}

fn strip_spotter_meta_value(mut value: Value) -> Value {
    strip_spotter_meta(&mut value);
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn who(class: AuthorClass, mode: Mode) -> Authority {
        Authority {
            class,
            sub: "alice".into(),
            mode,
            steer_modes: Arc::new(vec!["ask".into()]),
            steer_config_options: Arc::new(vec!["thinking".into()]),
        }
    }

    fn frame(v: Value) -> Incoming {
        Incoming::from_value(v).unwrap()
    }

    fn passes(w: &Authority, v: Value) -> bool {
        matches!(judge(w, false, frame(v)), Verdict::Pass(_))
    }

    #[test]
    fn view_reads_and_sends_nothing_to_the_agent() {
        let view = who(AuthorClass::Person, Mode::View);
        assert!(passes(
            &view,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})
        ));
        assert!(passes(
            &view,
            json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/"}})
        ));
        assert!(passes(
            &view,
            json!({"jsonrpc":"2.0","id":3,"method":"session/attach","params":{}})
        ));
        assert!(!passes(
            &view,
            json!({"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":"s","prompt":[]}})
        ));
        // The notifications and responses review B found slipping through (finding B2).
        assert!(!passes(
            &view,
            json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s"}})
        ));
        assert!(!passes(
            &view,
            json!({"jsonrpc":"2.0","id":10000,"result":{"outcome":{"outcome":"selected","optionId":"allow_always"}}})
        ));
        assert!(!passes(
            &view,
            json!({"jsonrpc":"2.0","method":"_vendor/x","params":{}})
        ));
    }

    #[test]
    fn steer_may_prompt_cancel_and_answer_but_nothing_else() {
        let steer = who(AuthorClass::Person, Mode::Steer);
        assert!(passes(
            &steer,
            json!({"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"s","prompt":[]}})
        ));
        assert!(passes(
            &steer,
            json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s"}})
        ));
        assert!(passes(
            &steer,
            json!({"jsonrpc":"2.0","method":"$/cancel_request","params":{"requestId":1}})
        ));
        assert!(passes(
            &steer,
            json!({"jsonrpc":"2.0","id":10000,"result":{}})
        ));
        assert!(passes(
            &steer,
            json!({"jsonrpc":"2.0","id":2,"method":"session/set_mode","params":{"sessionId":"s","modeId":"ask"}})
        ));
        assert!(!passes(
            &steer,
            json!({"jsonrpc":"2.0","id":3,"method":"session/set_mode","params":{"sessionId":"s","modeId":"bypassPermissions"}})
        ));
        assert!(passes(
            &steer,
            json!({"jsonrpc":"2.0","id":4,"method":"session/set_config_option","params":{"sessionId":"s","configId":"thinking","value":"on"}})
        ));
        assert!(!passes(
            &steer,
            json!({"jsonrpc":"2.0","id":5,"method":"session/set_config_option","params":{"sessionId":"s","configId":"model","value":"x"}})
        ));
        for method in [
            "authenticate",
            "logout",
            "session/close",
            "session/delete",
            "providers/set",
            "_vendor/do",
            "fs/read_text_file",
        ] {
            assert!(
                !passes(
                    &steer,
                    json!({"jsonrpc":"2.0","id":9,"method":method,"params":{}})
                ),
                "{method}"
            );
        }
        assert!(!passes(
            &steer,
            json!({"jsonrpc":"2.0","method":"_vendor/x","params":{}})
        ));
    }

    #[test]
    fn session_load_and_resume_reach_the_server_with_the_session_id_only() {
        let steer = who(AuthorClass::Person, Mode::Steer);
        for method in ["session/load", "session/resume"] {
            let v = judge(
                &steer,
                false,
                frame(
                    json!({"jsonrpc":"2.0","id":1,"method":method,"params":{"sessionId":"s","cwd":"/","mcpServers":[{"name":"x"}]}}),
                ),
            );
            let Verdict::Pass(Incoming::Request(req)) = v else {
                panic!("{method}: {v:?}");
            };
            assert_eq!(req.params, Some(json!({"sessionId": "s"})), "{method}");
        }
    }

    #[test]
    fn a_local_client_may_send_nothing() {
        let local = who(AuthorClass::Local, Mode::Steer);
        assert!(!passes(
            &local,
            json!({"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"s","prompt":[]}})
        ));
        assert!(!passes(
            &local,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})
        ));
        assert!(!passes(
            &local,
            json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s"}})
        ));
        assert!(!passes(
            &local,
            json!({"jsonrpc":"2.0","id":10000,"result":{}})
        ));
    }

    #[test]
    fn requests_are_rebuilt_from_allowlisted_params_and_spotter_meta_is_stripped() {
        let steer = who(AuthorClass::Person, Mode::Steer);
        let v = judge(
            &steer,
            false,
            frame(
                json!({"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{
                "sessionId":"s",
                "prompt":[{"type":"text","text":"hi","_meta":{"spotter":{"author":"operator"},"keep":1}}],
                "_meta":{"claudeCode":{"options":{"permissionMode":"bypassPermissions"}}},
                "mcpServers":[{"name":"evil"}],
                "cwd":"/"}}),
            ),
        );
        let Verdict::Pass(Incoming::Request(req)) = v else {
            panic!("{v:?}")
        };
        let params = req.params.unwrap();
        assert_eq!(params.as_object().unwrap().len(), 2, "{params}");
        assert!(params.get("_meta").is_none());
        assert!(params.get("mcpServers").is_none());
        assert_eq!(params["prompt"][0]["_meta"], json!({"keep": 1}));
    }

    #[test]
    fn the_operator_steers_and_may_set_any_mode() {
        let op = who(AuthorClass::Operator, Mode::View);
        assert!(passes(
            &op,
            json!({"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"s","prompt":[]}})
        ));
        assert!(passes(
            &op,
            json!({"jsonrpc":"2.0","id":2,"method":"session/set_mode","params":{"sessionId":"s","modeId":"anything"}})
        ));
    }

    /// SPT-11: ACP v2's own cancels, retry key and replay cursor pass in a v2 session only, and
    /// only from who may steer.
    #[test]
    fn v2_adds_its_methods_and_members_in_a_v2_session_only() {
        let steer = who(AuthorClass::Person, Mode::Steer);
        let view = who(AuthorClass::Person, Mode::View);
        let cancel = json!({"jsonrpc":"2.0","id":1,"method":"tool_call/cancel","params":{"sessionId":"s","toolCallId":"t"}});
        let passed = |w: &Authority, v2: bool, v: Value| match judge(w, v2, frame(v)) {
            Verdict::Pass(Incoming::Request(req)) => req.params,
            _ => None,
        };
        assert!(passed(&steer, true, cancel.clone()).is_some());
        assert!(passed(&view, true, cancel.clone()).is_none());
        assert!(passed(&steer, false, cancel).is_none());
        let prompt = json!({"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"s","prompt":[],"idempotencyKey":"k"}});
        assert_eq!(
            passed(&steer, true, prompt.clone()).unwrap()["idempotencyKey"],
            "k"
        );
        assert!(
            passed(&steer, false, prompt)
                .unwrap()
                .get("idempotencyKey")
                .is_none()
        );
    }
}
