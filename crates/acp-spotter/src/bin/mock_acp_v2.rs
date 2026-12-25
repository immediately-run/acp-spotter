//! A mock ACP v2 agent for the end-to-end tests ([SPT-11](../../../../tickets/SPT-11.md)).
//!
//! It chooses v2 for a client that asks for v2 or later, and v1's error for one that asks for
//! less (`-32022`). It has one session, `root`. The first word of a prompt says what it does:
//!
//! - `quick`: insert it, work, answer `ok` and go idle.
//! - `late`: the same, but the prompt's answer comes last, after the idle state.
//! - `work`: insert it and stay working until a cancel or `finish`.
//! - `print`: the same, and when cancelled print `last words` in a terminal first.
//! - `quit`: print `last words` in a terminal, and exit.
//! - `finish`: end the work in progress. `steer`: insert it into the work in progress.
//! - `delegate`: announce the child session `child`, which asks for a permission and works
//!   until it is answered; the session itself goes idle with the child in the background. The
//!   child offers a cancel, unless the rest of the prompt is `locked`.
//! - `detached`: go idle while background work still waits for a permission; no cancel withdraws
//!   its request.
//! - `lists`: change the config option to `code` and the commands to `second`.
//! - `terminal`: print the rest of the prompt in a terminal, as base64 split between chunks with
//!   another entity's updates between them.
//! - `stranger`: send an update and a permission request for a session never announced.
//! - `custom`: send updates, a state and a notification ACP does not define.
//! - `fail`: insert it and fail.
//!
//! Any other prompt sent while it works is held, and inserted when the work ends.
//!
//! Started with the argument `three` it chooses the protocol version 3; with `early`, it sends
//! its commands (`first`) before it answers `session/new`, whose answer has others (`second`).

use std::collections::VecDeque;
use std::io::{BufRead, Write};

use serde_json::{Value, json};

const ROOT: &str = "root";
const CHILD: &str = "child";

#[derive(Default)]
struct Agent {
    working: bool,
    printing: bool,
    background: Vec<Value>,
    held: VecDeque<(Value, Value)>,
    messages: u64,
    asked: Vec<(u64, &'static str)>,
    config: String,
    /// The argument it was started with.
    arg: String,
}

fn send(v: Value) {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{v}").ok();
    out.flush().ok();
}

fn update(session: &str, update: Value) {
    send(json!({"jsonrpc": "2.0", "method": "session/update",
        "params": {"sessionId": session, "update": update}}));
}

fn answer(id: &Value, result: Value) {
    send(json!({"jsonrpc": "2.0", "id": id, "result": result}));
}

fn refuse(id: &Value, code: i64, message: &str, data: Value) {
    send(json!({"jsonrpc": "2.0", "id": id,
        "error": {"code": code, "message": message, "data": data}}));
}

fn text(kind: &str, message: &str, text: &str) -> Value {
    json!({"sessionUpdate": kind, "messageId": message, "content": {"type": "text", "text": text}})
}

fn last_words() {
    use base64::Engine;
    let data = base64::engine::general_purpose::STANDARD.encode("last words");
    update(
        ROOT,
        json!({"sessionUpdate": "terminal_output_chunk", "terminalId": "term-1", "data": data}),
    );
}

fn commands(name: &str) -> Value {
    json!([{"name": name, "description": "A command"}])
}

impl Agent {
    fn options(&self) -> Value {
        json!([{"configId": "mode", "name": "Mode", "type": "select",
            "currentValue": self.config, "options": [{"value": "ask", "name": "Ask"},
                {"value": "code", "name": "Code"}]}])
    }

    fn state(&self, state: &str, stop: Option<&str>) {
        let mut u = json!({"sessionUpdate": "state_update", "state": state,
            "background": self.background});
        if let Some(stop) = stop {
            u["stopReason"] = json!(stop);
        }
        update(ROOT, u);
    }

    fn run(&mut self) {
        self.working = true;
        self.state("running", None);
    }

    fn idle(&mut self, stop: &str) {
        self.working = false;
        self.state("idle", Some(stop));
        while !self.working
            && let Some((id, params)) = self.held.pop_front()
        {
            self.prompt(&id, &params);
        }
    }

    /// Insert a prompt: its answer (unless it is to come later), then the user's message.
    fn insert(&mut self, id: &Value, params: &Value, answer_now: bool) -> String {
        self.messages += 1;
        let message = format!("user-{}", self.messages);
        if answer_now {
            answer(id, json!({"messageId": message}));
        }
        update(
            ROOT,
            json!({"sessionUpdate": "user_message", "messageId": message,
                "content": params["prompt"], "_meta": {"mock": {"key": params["idempotencyKey"]}}}),
        );
        message
    }

    fn ask(&mut self, id: u64, session: &'static str) {
        self.asked.push((id, session));
        send(
            json!({"jsonrpc": "2.0", "id": id, "method": "session/request_permission",
            "params": {"sessionId": session, "title": "Run it?",
                "subject": {"type": "tool_call", "toolCall": {"toolCallId": "call-1"}},
                "options": [{"optionId": "yes", "name": "Yes", "kind": "allow_once"},
                    {"optionId": "no", "name": "No", "kind": "reject_once"}]}}),
        );
    }

    fn child_state(&self, state: Value) {
        let mut own = state.clone();
        own["sessionUpdate"] = json!("state_update");
        update(CHILD, own);
        update(
            ROOT,
            json!({"sessionUpdate": "subagent_update", "sessionId": CHILD, "state": state}),
        );
    }

    fn prompt(&mut self, id: &Value, params: &Value) {
        let said = params["prompt"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let (word, rest) = said.split_once(' ').unwrap_or((&said, ""));
        if self.working && !matches!(word, "steer" | "finish") {
            self.held.push_back((id.clone(), params.clone()));
            return;
        }
        let message = self.insert(id, params, word != "late");
        let reply = format!("reply-{}", self.messages);
        match word {
            "steer" => {}
            "finish" => self.idle("end_turn"),
            "work" => {
                self.run();
                self.ask(700 + self.messages, ROOT);
            }
            "print" => {
                self.printing = true;
                self.run();
            }
            "quit" => {
                self.run();
                last_words();
                std::process::exit(0);
            }
            "fail" => {
                self.run();
                self.idle("error");
            }
            "delegate" => {
                self.run();
                update(
                    ROOT,
                    json!({"sessionUpdate": "subagent_update", "sessionId": CHILD,
                        "title": "Helper",
                        "capabilities": if rest == "locked" { json!({}) } else { json!({"cancel": {}}) }}),
                );
                update(
                    CHILD,
                    json!({"sessionUpdate": "session_message", "messageId": "from-parent",
                        "senderSessionId": ROOT, "content": [{"type": "text", "text": "look"}]}),
                );
                self.child_state(json!({"state": "running"}));
                update(
                    CHILD,
                    text("agent_message_chunk", "child-1", "from the child"),
                );
                self.ask(500, CHILD);
                self.background = vec![json!({"type": "subagent", "sessionId": CHILD})];
                update(ROOT, text("agent_message_chunk", &reply, "delegated"));
                self.idle("end_turn");
            }
            "detached" => {
                self.run();
                self.ask(800, ROOT);
                // Not the foreground work's, so no cancel of that withdraws it.
                self.asked.last_mut().expect("just asked").1 = "background";
                self.background = vec![json!({"type": "tool_call", "toolCallId": "call-1"})];
                self.idle("end_turn");
            }
            "lists" => {
                self.run();
                self.config = "code".into();
                update(
                    ROOT,
                    json!({"sessionUpdate": "config_option_update",
                        "configOptions": self.options()}),
                );
                update(
                    ROOT,
                    json!({"sessionUpdate": "available_commands_update",
                        "availableCommands": commands("second")}),
                );
                self.idle("end_turn");
            }
            "terminal" => {
                use base64::Engine;
                use base64::engine::general_purpose::STANDARD;
                self.run();
                update(
                    ROOT,
                    json!({"sessionUpdate": "terminal_update", "terminalId": "term-1",
                        "command": "env"}),
                );
                for piece in rest.as_bytes().chunks(7) {
                    update(
                        ROOT,
                        json!({"sessionUpdate": "terminal_output_chunk", "terminalId": "term-1",
                            "data": STANDARD.encode(piece)}),
                    );
                    update(
                        ROOT,
                        json!({"sessionUpdate": "tool_call_update", "toolCallId": "call-9",
                            "status": "in_progress"}),
                    );
                }
                self.background = vec![json!({"type": "terminal", "terminalId": "term-1"})];
                self.idle("end_turn");
            }
            "stranger" => {
                self.run();
                update("nobody", text("agent_message_chunk", "x-1", "from nobody"));
                self.ask(600, "nobody");
                self.idle("end_turn");
            }
            "custom" => {
                self.run();
                update(
                    ROOT,
                    json!({"sessionUpdate": "_mock.dev/mood", "mood": {"value": 3}}),
                );
                send(json!({"jsonrpc": "2.0", "method": "_mock.dev/note", "params": {}}));
                self.state("_mock.dev/pondering", None);
                self.idle("end_turn");
            }
            _ => {
                self.run();
                update(ROOT, text("agent_message_chunk", &reply, "o"));
                update(ROOT, text("agent_message_chunk", &reply, "k"));
                self.idle("end_turn");
            }
        }
        if word == "late" {
            answer(id, json!({"messageId": message}));
        }
    }

    fn cancel(&mut self, session: &str) {
        for (id, _) in self.asked.iter().filter(|(_, s)| *s == session) {
            send(json!({"jsonrpc": "2.0", "method": "$/cancel_request",
                "params": {"requestId": id}}));
        }
        if session == CHILD {
            self.child_state(json!({"state": "idle", "stopReason": "cancelled"}));
            return;
        }
        for (id, _) in std::mem::take(&mut self.held) {
            refuse(&id, -32800, "Request cancelled", Value::Null);
        }
        if self.working {
            if std::mem::take(&mut self.printing) {
                last_words();
            }
            self.idle("cancelled");
        }
    }

    fn request(&mut self, id: &Value, method: &str, params: &Value) {
        match method {
            "initialize" => match params["protocolVersion"].as_u64() {
                Some(v) if v >= 2 => answer(
                    id,
                    json!({"protocolVersion": if self.arg == "three" { 3 } else { 2 },
                        "capabilities": {"session": {}},
                        "info": {"name": "mock-acp-v2", "version": "0.0.1"}}),
                ),
                v => refuse(
                    id,
                    -32022,
                    "Unsupported protocol version",
                    json!({"requested": v, "supported": [2]}),
                ),
            },
            "session/new" => {
                let mut result = json!({"sessionId": ROOT, "configOptions": self.options()});
                if self.arg == "early" {
                    update(
                        ROOT,
                        json!({"sessionUpdate": "available_commands_update",
                            "availableCommands": commands("first")}),
                    );
                    result["availableCommands"] = commands("second");
                }
                answer(id, result);
            }
            "session/prompt" => self.prompt(id, params),
            "session/set_config_option" => {
                self.config = params["value"].as_str().unwrap_or("").to_string();
                answer(id, json!({"configOptions": self.options()}));
            }
            "tool_call/cancel" => answer(id, json!({})),
            _ => refuse(id, -32601, "Method not found", Value::Null),
        }
    }
}

fn main() {
    let mut agent = Agent {
        config: "ask".into(),
        arg: std::env::args().nth(1).unwrap_or_default(),
        ..Agent::default()
    };
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { return };
        let Ok(frame) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let (id, params) = (&frame["id"], &frame["params"]);
        match frame["method"].as_str() {
            Some("session/cancel") => agent.cancel(params["sessionId"].as_str().unwrap_or("")),
            Some("$/cancel_request") => {
                if let Some(at) = agent
                    .held
                    .iter()
                    .position(|(h, _)| *h == params["requestId"])
                {
                    let (id, _) = agent.held.remove(at).expect("found above");
                    refuse(&id, -32800, "Request cancelled", Value::Null);
                }
            }
            Some(method) => agent.request(id, method, params),
            // An answer to a permission request: a second one would be a fault of the server's.
            None => match agent.asked.iter().position(|(asked, _)| id == *asked) {
                Some(at) => {
                    let (_, session) = agent.asked.remove(at);
                    let outcome = frame["result"]["outcome"]["outcome"].as_str();
                    if session == CHILD && outcome == Some("selected") {
                        agent.child_state(json!({"state": "idle", "stopReason": "end_turn"}));
                    }
                }
                None => eprintln!("mock_acp_v2: an answer to no request: {frame}"),
            },
        }
    }
}
