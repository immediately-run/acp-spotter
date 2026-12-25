//! ACP v2 behind `acp_v2` in the configuration ([SPT-11](../../../tickets/SPT-11.md); SPEC
//! R-SPT-25), with the real binaries and a mock v2 agent (`src/bin/mock_acp_v2.rs`).

mod common;

use std::path::Path;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::*;
use serde_json::{Value, json};

const QUIET: Duration = Duration::from_millis(500);

fn mock_v2() -> &'static str {
    env!("CARGO_BIN_EXE_mock_acp_v2")
}

/// A server with v2 allowed, its agent launched with `prompt`, and the launch's output.
fn launched(name: &str, prompt: &str) -> (Server, std::process::Output) {
    launched_with(name, prompt, None, &[])
}

/// The same, the agent started with `arg` and the launch with `env`.
fn launched_with(
    name: &str,
    prompt: &str,
    arg: Option<&str>,
    env: &[(&str, &str)],
) -> (Server, std::process::Output) {
    let keys = "acp_v2 = true\nsteer_config_options = [\"mode\"]";
    let server = Server::start_with(name, keys);
    server.open_launch_window();
    let argv: Vec<&str> = std::iter::once(mock_v2()).chain(arg).collect();
    let mut launch = server.launch_agent(prompt, &argv, Path::new("/"));
    launch.envs(env.iter().copied());
    (server, run(launch))
}

async fn joined(server: &Server, sub: &str) -> Ws {
    let token = join_frame(&join(sub, "steer", 600));
    connect_with(server.port, "mux=leg-1", Some(token))
        .await
        .unwrap()
}

fn request(id: u64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

fn prompt(id: u64, text: &str) -> Value {
    request(
        id,
        "session/prompt",
        json!({"sessionId": "root", "prompt": [{"type": "text", "text": text}]}),
    )
}

async fn call(ws: &mut Ws, id: u64, method: &str, params: Value) -> Value {
    send(ws, request(id, method, params)).await;
    answer_to(ws, id).await
}

async fn initialize(ws: &mut Ws, id: u64, version: u64) -> Value {
    call(
        ws,
        id,
        "initialize",
        json!({"protocolVersion": version, "capabilities": {}, "info": {"name": "t", "version": "0"}}),
    )
    .await
}

/// A person with the session open under v2, its replay read.
async fn person(server: &Server, sub: &str) -> Ws {
    let mut ws = joined(server, sub).await;
    let answer = initialize(&mut ws, 9001, 2).await;
    assert_eq!(answer["result"]["protocolVersion"], 2, "{answer}");
    let answer = call(
        &mut ws,
        9002,
        "session/new",
        json!({"cwd": "/", "mcpServers": []}),
    )
    .await;
    assert_eq!(answer["result"]["sessionId"], "root");
    frames_until_quiet(&mut ws, QUIET).await;
    ws
}

fn kind_of(v: &Value) -> &str {
    v["params"]["update"]["sessionUpdate"]
        .as_str()
        .unwrap_or("")
}

fn is_update(v: &Value, session: &str, kind: &str) -> bool {
    v["params"]["sessionId"] == session && kind_of(v) == kind
}

/// Everything the agent wrote to stderr: the mock says there when the server broke a rule.
fn agent_complaints(server: &Server) -> Vec<Value> {
    journal_records(server)
        .into_iter()
        .filter(|r| r["k"] == "agent.stderr")
        .collect()
}

/// The launch prints the first prompt's text and exits by how its work ended, whichever of the
/// prompt's answer and the idle state comes first.
#[test]
fn a_launch_waits_for_the_work_and_not_for_the_prompts_answer() {
    for (word, stdout, status) in [("quick", "ok", 0), ("late", "ok", 0), ("fail", "", 1)] {
        let (_server, out) = launched(&format!("v2-launch-{word}"), word);
        assert_eq!(String::from_utf8_lossy(&out.stdout), stdout, "{word}");
        assert_eq!(out.status.code(), Some(status), "{word}: {out:?}");
    }
}

/// SPEC R-SPT-25: a version the server does not speak ends the launch.
#[test]
fn an_agent_that_chooses_a_later_version_is_refused() {
    let (_server, out) = launched_with("v2-three", "quick", Some("three"), &[]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("ACP version 3"), "{said}");
}

/// A child's messages are not the launch's output.
#[test]
fn a_launch_prints_its_own_sessions_text_only() {
    let (_server, out) = launched("v2-launch-child", "delegate");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "delegated");
    assert_eq!(out.status.code(), Some(0));
}

/// With the flag off the agent is asked for v1 in v1's own words, and nothing of v2 is known.
#[test]
fn with_the_flag_off_the_agent_is_asked_for_v1_alone() {
    let server = Server::start("v2-off");
    server.open_launch_window();
    let out = run(server.launch_agent("quick", &[mock_v2()], Path::new("/")));
    assert_eq!(
        out.status.code(),
        Some(1),
        "a v2-only agent cannot be used: {out:?}"
    );
    let asked = journal_records(&server)
        .into_iter()
        .find(|r| r["m"]["method"] == "initialize")
        .unwrap();
    assert_eq!(
        asked["m"]["params"],
        json!({"protocolVersion": 1,
            "clientCapabilities": {},
            "clientInfo": {"name": "acp-spotter", "version": env!("CARGO_PKG_VERSION")}})
    );
}

/// With the flag on, an agent that knows only v1 is used as before: a client that asks for v2
/// is answered with v1, and one prompt runs at a time.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_that_chooses_v1_gets_a_v1_session() {
    let server = Server::start_with("v2-fallback", "acp_v2 = true");
    server.open_launch_window();
    let out = run(server.launch(Some("hi"), &[("MOCK_ACP_PROMPT_DELAY_MS", "300")]));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "hello world");
    let mut ann = joined(&server, "ann").await;
    let answer = initialize(&mut ann, 1, 2).await;
    assert_eq!(answer["result"]["protocolVersion"], 1);
    open_session(&mut ann).await;
    for id in [2, 3] {
        let mut p = prompt(id, "again");
        p["params"]["sessionId"] = json!("sess-mock");
        send(&mut ann, p).await;
    }
    let queued = frame_where(&mut ann, "queued", |v| v["method"] == "_spotter/queued").await;
    assert_eq!(queued["params"]["id"], 3);
    assert_eq!(
        answer_to(&mut ann, 3).await["result"]["stopReason"],
        "end_turn"
    );
}

/// SPEC R-SPT-25: a v1 client and a v2 client do not mix on one session. The v1 client is told
/// which version there is, and nothing of the session reaches it.
#[tokio::test(flavor = "multi_thread")]
async fn a_v1_client_is_refused_by_a_v2_session() {
    let (server, _) = launched("v2-mix", "quick");
    let mut old = joined(&server, "old").await;
    let answer = call(&mut old, 1, "session/new", json!({"cwd": "/"})).await;
    assert_eq!(
        answer["error"]["code"], -32600,
        "nothing before initialize: {answer}"
    );
    let answer = initialize(&mut old, 2, 1).await;
    assert_eq!(answer["error"]["code"], -32022);
    assert_eq!(
        answer["error"]["data"],
        json!({"requested": 1, "supported": [2]})
    );
    let answer = call(&mut old, 3, "session/new", json!({"cwd": "/"})).await;
    assert_eq!(answer["error"]["code"], -32600);
    let answer = call(&mut old, 4, "initialize", json!({"protocolVersion": "two"})).await;
    assert_eq!(answer["error"]["code"], -32602);

    let mut new = person(&server, "new").await;
    send(&mut new, prompt(5, "quick")).await;
    assert!(answer_to(&mut new, 5).await["result"]["messageId"].is_string());
    assert!(frames_until_quiet(&mut old, QUIET).await.is_empty());

    // A later version is answered with v2, and `initialize` is not repeated after other requests.
    let answer = initialize(&mut old, 6, 7).await;
    assert_eq!(answer["result"]["protocolVersion"], 2);
    let answer = initialize(&mut new, 7, 2).await;
    assert_eq!(answer["error"]["code"], -32600);
}

/// v2's prompt lifecycle: the agent gets every prompt at once and holds what it must, a prompt
/// is answered when it is inserted, and everyone learns each message's author by its id.
#[tokio::test(flavor = "multi_thread")]
async fn prompts_go_to_the_agent_at_once_and_keep_their_authors() {
    let (server, _) = launched("v2-prompts", "quick");
    let mut ann = person(&server, "ann").await;
    let mut bob = person(&server, "bob").await;
    send(&mut ann, prompt(1, "work")).await;
    let first = answer_to(&mut ann, 1).await["result"]["messageId"].clone();
    let mut held = prompt(2, "quick two");
    held["params"]["idempotencyKey"] = json!("key-two");
    send(&mut bob, held).await;
    // Its author may withdraw a prompt the agent holds: the agent answers it.
    send(&mut bob, prompt(8, "quick withdrawn")).await;
    let withdraw =
        json!({"jsonrpc": "2.0", "method": "$/cancel_request", "params": {"requestId": 8}});
    send(&mut bob, withdraw).await;
    assert_eq!(answer_to(&mut bob, 8).await["error"]["code"], -32800);
    send(&mut ann, prompt(3, "steer")).await;
    let steered = answer_to(&mut ann, 3).await["result"]["messageId"].clone();
    send(&mut ann, prompt(4, "finish")).await;
    let second = answer_to(&mut bob, 2).await["result"]["messageId"].clone();
    assert!(first.is_string() && steered.is_string() && second.is_string());

    let mut vera = joined(&server, "vera").await;
    initialize(&mut vera, 1, 2).await;
    send(&mut vera, request(2, "session/new", json!({"cwd": "/"}))).await;
    let live = frames_until_quiet(&mut ann, QUIET).await;
    let replayed = frames_until_quiet(&mut vera, QUIET).await;
    let author = |frames: &[Value], message: &Value| -> Vec<String> {
        frames
            .iter()
            .filter(|v| {
                is_update(v, "root", "user_message")
                    && v["params"]["update"]["messageId"] == *message
            })
            .filter_map(|v| {
                v["params"]["update"]["_meta"]["spotter"]["author"]["sub"]
                    .as_str()
                    .map(str::to_string)
            })
            .collect()
    };
    assert_eq!(author(&live, &second), ["bob"], "{live:#?}");
    assert_eq!(author(&replayed, &first), ["ann"]);
    assert_eq!(author(&replayed, &steered), ["ann"]);
    assert_eq!(author(&replayed, &second), ["bob"]);

    // The user's message is the agent's alone, the server queues nothing, and the retry key
    // reached the agent unchanged.
    for frames in [&live, &replayed] {
        assert!(!frames.iter().any(|v| v["method"] == "_spotter/queued"));
        assert!(
            !frames
                .iter()
                .any(|v| is_update(v, "root", "user_message_chunk"))
        );
    }
    let key = live
        .iter()
        .find(|v| v["params"]["update"]["_meta"]["mock"]["key"] == "key-two");
    assert!(key.is_some(), "{live:#?}");
}

/// A cancel stops the work and the prompts the agent holds; the permission the work waited for
/// is answered once, by the server, when the agent withdraws it.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_is_settled_by_the_agent() {
    let (server, _) = launched("v2-cancel", "quick");
    let mut ann = person(&server, "ann").await;
    let mut bob = person(&server, "bob").await;
    send(&mut ann, prompt(1, "work")).await;
    let asked = frame_where(&mut bob, "the permission request", |v| {
        v["method"] == "session/request_permission"
    })
    .await;
    send(&mut bob, prompt(2, "quick")).await;
    // The held prompt is at the agent before the cancel is sent, from another connection.
    let at_agent = || {
        journal_records(&server)
            .iter()
            .filter(|r| r["k"] == "acp.in" && r["m"]["method"] == "session/prompt")
            .count()
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while at_agent() < 3 {
        assert!(
            std::time::Instant::now() < deadline,
            "the agent never got the prompt"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    send(&mut ann, cancel_of("root")).await;
    assert_eq!(answer_to(&mut bob, 2).await["error"]["code"], -32800);
    let seen = frames_until_quiet(&mut ann, QUIET).await;
    let resolved = seen
        .iter()
        .find(|v| v["method"] == "_spotter/request_resolved")
        .unwrap();
    assert_eq!(resolved["params"]["id"], asked["id"]);
    assert_eq!(resolved["params"]["by"]["reason"], "cancelled");
    assert!(seen.iter().any(|v| is_update(v, "root", "state_update")
        && v["params"]["update"]["stopReason"] == "cancelled"));
    // A client that answers the withdrawn request too is not passed on.
    send(
        &mut bob,
        json!({"jsonrpc": "2.0", "id": asked["id"], "result": {"outcome": {"outcome": "cancelled"}}}),
    )
    .await;
    frames_until_quiet(&mut bob, QUIET).await;
    assert_eq!(agent_complaints(&server), Vec::<Value>::new());
}

fn cancel_of(session: &str) -> Value {
    json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": session}})
}

fn is_permission(v: &Value) -> bool {
    v["method"] == "session/request_permission"
}

/// Under v2 the agent says which requests its cancelled work was waiting for: one it leaves
/// pending is not settled by the server. A client that resumes is offered it, and answers it.
#[tokio::test(flavor = "multi_thread")]
async fn a_permission_the_agent_does_not_withdraw_outlives_a_cancel() {
    let (server, _) = launched("v2-detached", "quick");
    let mut ann = person(&server, "ann").await;
    send(&mut ann, prompt(1, "detached")).await;
    let asked = frame_where(&mut ann, "the permission request", is_permission).await;
    send(&mut ann, cancel_of("root")).await;
    let seen = frames_until_quiet(&mut ann, QUIET).await;
    assert!(
        !seen
            .iter()
            .any(|v| v["method"] == "_spotter/request_resolved"),
        "{seen:#?}"
    );

    let mut vera = joined(&server, "vera").await;
    initialize(&mut vera, 1, 2).await;
    let resume = request(2, "session/resume", json!({"sessionId": "root"}));
    send(&mut vera, resume.clone()).await;
    let (_, answer) = frames_to_answer(&mut vera, 2).await;
    assert!(answer.get("result").is_some(), "{answer}");
    let offered = frame_where(&mut vera, "the pending permission", is_permission).await;
    assert_eq!(offered["id"], asked["id"]);
    let selected = json!({"outcome": {"outcome": "selected", "optionId": "yes"}});
    let answer = json!({"jsonrpc": "2.0", "id": asked["id"], "result": selected});
    send(&mut vera, answer).await;
    let resolved = frame_where(&mut ann, "its end", |v| {
        v["method"] == "_spotter/request_resolved"
    })
    .await;
    assert_eq!(resolved["params"]["by"]["sub"], "vera", "{resolved}");
    let answers: Vec<Value> = journal_records(&server)
        .into_iter()
        .filter(|r| r["k"] == "acp.in" && r["m"]["id"] == 800)
        .map(|r| r["m"]["result"].clone())
        .collect();
    assert_eq!(answers, [selected]);
    assert_eq!(agent_complaints(&server), Vec::<Value>::new());
}

/// A child that offers no cancel is sent none, and no one is told of one. An item's own cancel
/// is told to everyone, live and in the replay.
#[tokio::test(flavor = "multi_thread")]
async fn cancels_reach_a_child_only_as_it_offers_them() {
    let (server, _) = launched("v2-locked", "quick");
    let mut ann = person(&server, "ann").await;
    let mut bob = person(&server, "bob").await;
    send(&mut ann, prompt(1, "delegate locked")).await;
    frame_where(&mut ann, "the child's request", is_permission).await;
    send(&mut ann, cancel_of("child")).await;
    let item = json!({"sessionId": "child", "toolCallId": "call-1"});
    call(&mut ann, 2, "tool_call/cancel", item.clone()).await;
    let item = json!({"sessionId": "root", "terminalId": "term-1"});
    call(&mut ann, 3, "terminal/cancel", item).await;

    let live = frames_until_quiet(&mut bob, QUIET).await;
    let mut vera = joined(&server, "vera").await;
    initialize(&mut vera, 1, 2).await;
    send(&mut vera, request(2, "session/new", json!({"cwd": "/"}))).await;
    let replayed = frames_until_quiet(&mut vera, QUIET).await;
    for frames in [&live, &replayed] {
        let told: Vec<(&str, &str)> = frames
            .iter()
            .filter(|v| v["method"] == "_spotter/input")
            .map(|v| &v["params"])
            .map(|p| {
                assert_eq!(p["author"]["sub"], "ann", "{p}");
                let session = p["params"]["sessionId"].as_str().unwrap();
                (p["method"].as_str().unwrap(), session)
            })
            .collect();
        assert_eq!(
            told,
            [("tool_call/cancel", "child"), ("terminal/cancel", "root")]
        );
    }
    let sent = journal_records(&server);
    assert!(
        !sent
            .iter()
            .any(|r| r["k"] == "acp.in" && r["m"]["method"] == "session/cancel"),
        "the child's cancel did not reach the agent"
    );
}

/// What a `session/new` answered from the cache says of the two lists, and which list updates
/// are sent with it.
async fn lists_of_a_newcomer(server: &Server, sub: &str) -> (Value, Vec<Value>) {
    let mut ws = joined(server, sub).await;
    initialize(&mut ws, 1, 2).await;
    send(&mut ws, request(2, "session/new", json!({"cwd": "/"}))).await;
    let (mut frames, answer) = frames_to_answer(&mut ws, 2).await;
    frames.extend(frames_until_quiet(&mut ws, QUIET).await);
    assert!(frames.iter().any(|v| kind_of(v) == "state_update"));
    frames.retain(|v| {
        matches!(
            kind_of(v),
            "config_option_update" | "available_commands_update"
        )
    });
    (answer["result"].clone(), frames)
}

/// A client that joins with `session/new` gets the session's two lists as they are now, in the
/// answer, and no older update after it, which would replace them.
#[tokio::test(flavor = "multi_thread")]
async fn a_newcomers_lists_are_the_current_ones() {
    let (server, _) = launched_with("v2-lists", "quick", Some("early"), &[]);
    // The agent's commands came before its answer, which has the later ones.
    let (answer, updates) = lists_of_a_newcomer(&server, "ann").await;
    assert_eq!(answer["availableCommands"][0]["name"], "second");
    assert_eq!(answer["configOptions"][0]["currentValue"], "ask");
    assert_eq!(updates, Vec::<Value>::new());
}

/// The same after the agent has changed both, and after a client then changed the option: only
/// the answer to that client says so.
#[tokio::test(flavor = "multi_thread")]
async fn a_newcomers_lists_follow_every_change() {
    let (server, _) = launched("v2-changes", "quick");
    let mut ann = person(&server, "ann").await;
    send(&mut ann, prompt(1, "lists")).await;
    frame_where(&mut ann, "the end", |v| {
        v["params"]["update"]["stopReason"] == "end_turn"
    })
    .await;
    let (answer, updates) = lists_of_a_newcomer(&server, "bob").await;
    assert_eq!(answer["configOptions"][0]["currentValue"], "code");
    assert_eq!(answer["availableCommands"][0]["name"], "second");
    assert_eq!(updates, Vec::<Value>::new());

    let set = json!({"sessionId": "root", "configId": "mode", "type": "id", "value": "ask"});
    call(&mut ann, 2, "session/set_config_option", set.clone()).await;
    let asked = journal_records(&server)
        .into_iter()
        .find(|r| r["k"] == "acp.in" && r["m"]["method"] == "session/set_config_option")
        .unwrap();
    assert_eq!(asked["m"]["params"], set, "the agent gets the value's type");
    let (answer, updates) = lists_of_a_newcomer(&server, "vera").await;
    assert_eq!(answer["configOptions"][0]["currentValue"], "ask");
    assert_eq!(updates, Vec::<Value>::new());
}

/// `?replay=skip` leaves the history out. ACP v2 owes every client the current state.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_skips_the_replay_gets_the_current_state() {
    let (server, _) = launched("v2-skip", "delegate");
    // The masker may hold the child's last text a moment longer; it would arrive live.
    tokio::time::sleep(QUIET).await;
    let token = join_frame(&join("ann", "steer", 600));
    let mut ann = connect_with(server.port, "mux=leg-1&replay=skip", Some(token))
        .await
        .unwrap();
    initialize(&mut ann, 1, 2).await;
    send(&mut ann, request(2, "session/new", json!({"cwd": "/"}))).await;
    let kinds: Vec<String> = frames_until_quiet(&mut ann, QUIET)
        .await
        .iter()
        .map(|v| kind_of(v).to_string())
        .filter(|k| !k.is_empty())
        .collect();
    assert_eq!(kinds, ["subagent_update", "state_update", "state_update"]);
}

/// Child sessions pass through under their own ids, are journalled under them, and take only
/// what ACP v2 lets a client send for a child.
#[tokio::test(flavor = "multi_thread")]
async fn a_child_session_passes_through_under_its_own_id() {
    let (server, _) = launched("v2-child", "quick");
    let mut ann = person(&server, "ann").await;
    // Not announced yet: an unknown session.
    let ask_child = |id: u64| {
        request(
            id,
            "session/prompt",
            json!({"sessionId": "child", "prompt": [{"type": "text", "text": "quick"}]}),
        )
    };
    send(&mut ann, ask_child(1)).await;
    let answer = answer_to(&mut ann, 1).await;
    assert_eq!(answer["error"]["code"], -32002);
    assert_eq!(answer["error"]["data"]["sessionId"], "child");

    send(&mut ann, prompt(2, "delegate")).await;
    let seen = frames_until_quiet(&mut ann, QUIET).await;
    let at = |what: &str, want: &dyn Fn(&Value) -> bool| {
        seen.iter()
            .position(want)
            .unwrap_or_else(|| panic!("no {what} in {seen:#?}"))
    };
    let announced = at("announcement", &|v| is_update(v, "root", "subagent_update"));
    let said = at("child's text", &|v| {
        is_update(v, "child", "agent_message_chunk")
    });
    let asked = at("child's request", &|v| {
        v["method"] == "session/request_permission" && v["params"]["sessionId"] == "child"
    });
    assert!(announced < said && announced < asked);

    // A child takes no prompt and is not resumed.
    send(&mut ann, ask_child(3)).await;
    assert_eq!(answer_to(&mut ann, 3).await["error"]["code"], -32602);
    let answer = call(&mut ann, 4, "session/resume", json!({"sessionId": "child"})).await;
    assert_eq!(answer["error"]["code"], -32602);
    // Its own items' cancel, and its answered permission, reach the agent.
    let answer = call(
        &mut ann,
        5,
        "tool_call/cancel",
        json!({"sessionId": "child", "toolCallId": "call-1"}),
    )
    .await;
    assert_eq!(answer["result"], json!({}));
    send(
        &mut ann,
        json!({"jsonrpc": "2.0", "id": 500,
            "result": {"outcome": {"outcome": "selected", "optionId": "yes"}}}),
    )
    .await;
    frame_where(&mut ann, "the child's end", |v| {
        is_update(v, "child", "state_update") && v["params"]["update"]["stopReason"] == "end_turn"
    })
    .await;
    // It offers a cancel, so one is passed on.
    send(&mut ann, cancel_of("child")).await;
    frame_where(&mut ann, "the child's cancel", |v| {
        is_update(v, "child", "state_update") && v["params"]["update"]["stopReason"] == "cancelled"
    })
    .await;

    let records = journal_records(&server);
    let of_child: Vec<&Value> = records.iter().filter(|r| r["s"] == "child").collect();
    assert!(
        of_child
            .iter()
            .all(|r| r["m"]["params"]["sessionId"] == "child")
    );
    for (kind, what) in [
        ("acp.out", "session/update"),
        ("acp.out", "session/request_permission"),
        ("acp.in", "session/cancel"),
        ("acp.in", "tool_call/cancel"),
    ] {
        assert!(
            of_child
                .iter()
                .any(|r| r["k"] == kind && r["m"]["method"] == what),
            "{kind} {what}"
        );
    }
    assert_eq!(agent_complaints(&server), Vec::<Value>::new());
}

/// A session the agent never announced reaches nobody, live or replayed; the agent's request
/// for it is answered.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_never_announced_reaches_nobody() {
    let (server, _) = launched("v2-stranger", "stranger");
    let mut ann = person(&server, "ann").await;
    send(&mut ann, prompt(1, "stranger")).await;
    let live = frames_until_quiet(&mut ann, QUIET).await;
    let mut vera = joined(&server, "vera").await;
    initialize(&mut vera, 1, 2).await;
    send(&mut vera, request(2, "session/new", json!({"cwd": "/"}))).await;
    let replayed = frames_until_quiet(&mut vera, QUIET).await;
    for frames in [live, replayed] {
        assert!(frames.iter().any(|v| kind_of(v) == "state_update"));
        assert!(!frames.iter().any(|v| v.to_string().contains("nobody")));
    }
    let records = journal_records(&server);
    assert!(records.iter().any(|r| r["k"] == "note"
        && r["m"]["refused"] == "a message for a session that was not announced"));
    assert!(
        records.iter().any(|r| r["k"] == "acp.in"
            && r["m"]["id"] == 600
            && r["m"]["error"]["code"] == -32002)
    );
}

/// Variants ACP leaves to implementations pass through as they came; a method the server does
/// not route still does not, and a state it does not know is not taken for idle.
#[tokio::test(flavor = "multi_thread")]
async fn unknown_variants_pass_through_uninterpreted() {
    let (server, _) = launched("v2-custom", "quick");
    let mut ann = person(&server, "ann").await;
    send(&mut ann, prompt(1, "custom")).await;
    let seen = frames_until_quiet(&mut ann, QUIET).await;
    let mood = seen
        .iter()
        .find(|v| kind_of(v) == "_mock.dev/mood")
        .expect("the custom update");
    assert_eq!(mood["params"]["update"]["mood"], json!({"value": 3}));
    assert!(
        seen.iter()
            .any(|v| v["params"]["update"]["state"] == "_mock.dev/pondering")
    );
    assert!(!seen.iter().any(|v| v["method"] == "_mock.dev/note"));
}

/// ACP v2 session setup: a resume with `replayFrom` gets the history, each session's
/// `replay_complete`, the current state, then the answer; one without gets the current state and
/// the answer. Both work again on a connection that has its session.
#[tokio::test(flavor = "multi_thread")]
async fn a_resume_is_answered_from_the_journal() {
    let (server, _) = launched("v2-resume", "delegate");
    let mut ann = person(&server, "ann").await;
    let answer = call(
        &mut ann,
        1,
        "session/set_config_option",
        json!({"sessionId": "root", "configId": "mode", "type": "id", "value": "code"}),
    )
    .await;
    assert_eq!(
        answer["result"]["configOptions"][0]["currentValue"], "code",
        "{answer}"
    );

    let mut vera = joined(&server, "vera").await;
    initialize(&mut vera, 1, 2).await;
    for id in [2, 3] {
        let from_start = json!({"sessionId": "root", "cwd": "/", "replayFrom": {"type": "start"}});
        send(&mut vera, request(id, "session/resume", from_start)).await;
        let (before, answer) = frames_to_answer(&mut vera, id).await;
        assert_eq!(
            answer["result"]["configOptions"][0]["currentValue"], "code",
            "as it is now, not as the session began: {answer}"
        );
        assert!(answer["result"].get("sessionId").is_none());
        let done: Vec<&str> = before
            .iter()
            .filter(|v| kind_of(v) == "replay_complete")
            .map(|v| v["params"]["sessionId"].as_str().unwrap())
            .collect();
        assert_eq!(done, ["root", "child"]);
        let end = before
            .iter()
            .position(|v| kind_of(v) == "replay_complete")
            .unwrap();
        let (history, current) = before.split_at(end);
        assert!(
            !history.iter().any(|v| kind_of(v) == "state_update"),
            "past states are not history: {history:#?}"
        );
        let said: String = history
            .iter()
            .filter(|v| is_update(v, "child", "agent_message_chunk"))
            .map(|v| v["params"]["update"]["content"]["text"].as_str().unwrap())
            .collect();
        assert_eq!(said, "from the child");
        // What a client kept of a message is emptied before its chunks come again.
        let chunk = history
            .iter()
            .position(|v| is_update(v, "child", "agent_message_chunk"))
            .unwrap();
        assert_eq!(kind_of(&history[chunk - 1]), "agent_message");
        assert_eq!(history[chunk - 1]["params"]["update"]["content"], json!([]));
        let last = before.last().unwrap();
        assert!(is_update(last, "child", "state_update"), "{last}");
        let child = current
            .iter()
            .find(|v| is_update(v, "root", "subagent_update"))
            .unwrap();
        assert_eq!(child["params"]["update"]["title"], "Helper");
        assert_eq!(child["params"]["update"]["state"]["state"], "running");
        let root = current
            .iter()
            .find(|v| is_update(v, "root", "state_update"))
            .unwrap();
        assert_eq!(root["params"]["update"]["state"], "idle");
        assert_eq!(
            root["params"]["update"]["background"][0]["sessionId"],
            "child"
        );
    }
    let resume = request(4, "session/resume", json!({"sessionId": "root"}));
    send(&mut vera, resume).await;
    let (before, answer) = frames_to_answer(&mut vera, 4).await;
    assert!(answer.get("result").is_some());
    let kinds: Vec<&str> = before
        .iter()
        .map(kind_of)
        .filter(|k| !k.is_empty())
        .collect();
    assert_eq!(kinds, ["subagent_update", "state_update", "state_update"]);
    let answer = call(
        &mut vera,
        5,
        "session/resume",
        json!({"sessionId": "root", "replayFrom": {"type": "_mock.dev/middle"}}),
    )
    .await;
    assert_eq!(answer["error"]["code"], -32602);
    let answer = call(&mut vera, 6, "session/load", json!({"sessionId": "root"})).await;
    assert_eq!(answer["error"]["code"], -32601);
}

/// The bytes a terminal's updates add up to, for a client that applies them.
fn terminal_output<'a>(frames: impl Iterator<Item = &'a Value>) -> String {
    let mut out = Vec::new();
    for v in frames {
        let update = &v["params"]["update"];
        if let Some(data) = update["output"]["data"].as_str() {
            out = STANDARD.decode(data).unwrap();
        }
        if let Some(data) = update["data"].as_str() {
            out.extend(STANDARD.decode(data).unwrap());
        }
    }
    String::from_utf8(out).unwrap()
}

/// SPEC R-SPT-14 under v2: a secret a terminal prints is masked though its output is base64,
/// split between chunks, with another entity's updates between them.
#[tokio::test(flavor = "multi_thread")]
async fn a_secret_in_a_terminals_base64_is_masked() {
    let (server, _) = launched("v2-terminal", "quick");
    let mut ann = person(&server, "ann").await;
    send(
        &mut ann,
        prompt(1, "terminal héllo TOKEN=configured-literal-0001 and more"),
    )
    .await;
    let want = "héllo TOKEN=*** and more";
    let live = frames_until_quiet(&mut ann, Duration::from_millis(800)).await;
    assert_eq!(terminal_output(live.iter()), want);
    let journalled: Vec<Value> = journal_records(&server)
        .into_iter()
        .filter(|r| r["k"] == "acp.out")
        .map(|r| r["m"].clone())
        .collect();
    assert_eq!(terminal_output(journalled.iter()), want);
    // A client that resumes is sent the terminal before the state that lists it.
    let mut vera = joined(&server, "vera").await;
    initialize(&mut vera, 1, 2).await;
    let resume = request(2, "session/resume", json!({"sessionId": "root"}));
    send(&mut vera, resume).await;
    let (before, _) = frames_to_answer(&mut vera, 2).await;
    assert_eq!(terminal_output(before.iter()), want);
    assert_eq!(kind_of(before.last().unwrap()), "state_update");
    assert!(
        before
            .iter()
            .all(|v| kind_of(v) != "tool_call_update" && kind_of(v) != "user_message"),
        "nothing else is history to it: {before:#?}"
    );
}

/// The launch's own secrets are found in a terminal's bytes too, those beyond ASCII included.
#[tokio::test(flavor = "multi_thread")]
async fn a_launch_secret_beyond_ascii_is_masked_in_a_terminal() {
    let env = [("THE_API_TOKEN", "pässwörd-0001")];
    let (server, _) = launched_with("v2-bytes", "quick", None, &env);
    let mut ann = person(&server, "ann").await;
    send(&mut ann, prompt(1, "terminal it is pässwörd-0001 today")).await;
    let live = frames_until_quiet(&mut ann, Duration::from_millis(800)).await;
    assert_eq!(terminal_output(live.iter()), "it is *** today");
}

async fn drained(server: &Server) {
    let operator = server.operator();
    let answer = tokio::task::spawn_blocking(move || {
        line_exchange(
            &operator,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "_spotter/drain", "params": {"within": 8}}),
        )
    })
    .await
    .unwrap();
    assert!(answer["result"]["seq"].is_u64(), "{answer}");
}

/// Text the masker still holds when the session ends is journalled and sent before the end,
/// whether a drain ends it or the agent does.
#[tokio::test(flavor = "multi_thread")]
async fn held_text_leaves_before_the_session_ends() {
    for word in ["print", "quit"] {
        let (server, _) = launched(&format!("v2-held-{word}"), "quick");
        let mut ann = person(&server, "ann").await;
        send(&mut ann, prompt(1, word)).await;
        if word == "print" {
            frame_where(&mut ann, "the work", |v| {
                v["params"]["update"]["state"] == "running"
            })
            .await;
            drained(&server).await;
        }
        let mut seen = Vec::new();
        while terminal_output(seen.iter()) != "last words" {
            seen.push(frame_where(&mut ann, "the last words", |_| true).await);
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let records = loop {
            let records = journal_records(&server);
            if records.last().is_some_and(|r| r["k"] == "spotter.end") {
                break records;
            }
            assert!(std::time::Instant::now() < deadline, "{word}: no end");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(
            terminal_output(
                records
                    .iter()
                    .filter(|r| r["k"] == "acp.out")
                    .map(|r| &r["m"])
            ),
            "last words",
            "{word}"
        );
    }
}

/// SPEC R-SPT-23 under v2: a drain cancels the work, waits for it to end, and ends the journal.
#[tokio::test(flavor = "multi_thread")]
async fn a_drain_waits_for_the_work_to_be_cancelled() {
    let (server, _) = launched("v2-drain", "quick");
    let mut ann = person(&server, "ann").await;
    send(&mut ann, prompt(1, "work")).await;
    answer_to(&mut ann, 1).await;
    frame_where(&mut ann, "the permission request", |v| {
        v["method"] == "session/request_permission"
    })
    .await;
    let started = std::time::Instant::now();
    drained(&server).await;
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "it did not wait out its bound"
    );
    let records = journal_records(&server);
    let idle = records
        .iter()
        .rposition(|r| r["m"]["params"]["update"]["stopReason"] == "cancelled")
        .expect("the work's end is journalled");
    let end = records
        .iter()
        .position(|r| r["k"] == "spotter.end")
        .unwrap();
    assert!(idle < end);
    assert_eq!(records[end]["m"]["reason"], "drained");
}
