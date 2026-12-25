# SPEC — Spotter (`acp-spotter`)

**Status:** draft, revised after its first adversarial review (SPT-2, 2026-12-01: a consistency
and buildability review, and a security review). Each rule carries a status: `built` (the code
does it today), `partly`, `planned`, or `withdrawn`. Rules are numbered `R-SPT-n`, never
renumbered, amended in place; a withdrawn rule keeps its number. A rule marked **(owner)** holds a
default the owner may still change (§14); a decision carries the owner's name and date. Spotter is a fork of
[acp-mux](https://github.com/lsaether/acp-mux) v0.1.3; what is `built` here is acp-mux's work.

## 0. What Spotter is

Spotter puts one live ACP agent process behind a multiplexer that several clients share: people
in a browser or a desktop ACP client, an operator such as a CI runner, and processes on the same
machine. Toward the agent it is the only ACP client. Toward everyone else it is an ACP agent
exposing that one session.

It promises, within the limits §12 states:

1. **Who sent each input is known**, from how the input arrived, never from what it says.
2. **Who may do what is a table**, by author and mode (§5), deny by default.
3. **Secrets on a configured list are masked** before any client, replay or record sees them.
4. **The session is recorded** in an ordered journal a host can follow live and verify.
5. **The server holds no more authority than it needs**: it starts no process, runs as its own
   user, makes no network call, and refuses an unsafe configuration.

Spotter is not an agent, not an ACP client UI, and not a sandbox. It does not make an agent safe
to run; it makes a session safe to share, as far as §12 says.

**Scope of 0.1** (the owner, 2026-12-01): one agent session per Spotter server, ACP v1. ACP v2, with its
child sessions, is behind the configuration's `acp_v2`, off by default (R-SPT-25, R-SPT-31).

## 1. Terms

- **Server**: the `acp-spotter serve` process. The other subcommands (`launch`, `prompt`,
  `follow`, `drain`, `connect`) are clients of it, and the rules about "Spotter" holding no
  authority mean the server (R-SPT-1, R-SPT-3).
- **Session**: the one ACP session of the agent the server attaches to. Its **mux id** is the
  configured id (R-SPT-31).
- **Client**: one connection that speaks ACP as a client: a person's WebSocket, the operator's
  socket, or a local process.
- **Author class**: `operator`, `person` or `local` (R-SPT-7). Every input carries one.
- **Join**: a signed token naming a person, the mux id, the run's nonce and a mode (R-SPT-9).
- **Mode**: `view` or `steer` (§5).
- **Launcher**: `acp-spotter launch`, which starts the agent with the server holding its stdio
  (R-SPT-4). Its long-lived part is the **keeper**.
- **Journal**: the server's record of the session (§7). A **follower** reads it.
- **Embedding**: the system that runs Spotter and supplies its configuration, keys, users and
  follower, such as Fieldhouse's executor for Baton's legs (§11).

## 2. Process and privilege

- **R-SPT-1 (the server starts no process).** `built` (SPT-3) In the launcher mode the server never
  spawns, signals or ptraces a process. It attaches to the agent a launcher started (R-SPT-4).
  acp-mux's spawn mode (`--agent`, `--agent-cmd`, and `/acp/sessions`, which spawns an agent per
  request) is for local use only; the server refuses to start with it and the launcher mode
  together (R-SPT-26).
- **R-SPT-2 (its own user, its own directories).** `built` (SPT-3, SPT-6; the users are the embedding's) Where the configuration asks for the
  boundary (`boundary = true`), the server runs as a user of its own (`spotter`) that no agent
  runs as: no sudo, no capabilities, no setuid helpers. It sets itself non-dumpable at start
  (`prctl(PR_SET_DUMPABLE, 0)`). Its runtime directory and journal directory are created by root
  before the server starts and owned by `spotter`; the server refuses to start if any ancestor of
  either is writable by a user other than root or `spotter`, or if a path in either is a symlink.
  It records the uids and whether the boundary holds in `spotter.start` (R-SPT-17).
- **R-SPT-3 (no network client).** `built` The server opens no outbound connection. It listens
  (R-SPT-7) and reads the files its configuration names. (`acp-spotter connect` is a client and
  connects out, R-SPT-11.)

## 3. The agent side

- **R-SPT-4 (the launcher).** `planned` `acp-spotter launch [--plain [--pty]] [--prompt-file
  <path> | --prompt-stdin] -- <argv>` runs as the agent's user and (`built` by SPT-3, except
  `--plain` and `--pty`, SPT-8):
  1. opens a control connection to the local socket and sends `_spotter/launch` (R-SPT-27) with
     the argv, the cwd, the class-7 entries of its environment (R-SPT-5) and the prompt, if any.
     The server answers with a launch id (128 random bits) and the session id, or refuses:
     - when a launch already holds the session (one per server, R-SPT-31);
     - when the operator has not opened the launch window (`_spotter/expect_launch`, R-SPT-27),
       or it has closed;
     - when the peer's uid (`SO_PEERCRED`) is not the configured agent uid;
  2. opens two more connections, each starting with one `_spotter/hello` naming the launch id and
     its stream, `stdio` or `stderr`. A hello is accepted only from the control connection's own
     peer pid and within 5 seconds of the launch's answer; otherwise the launch is void and its
     connections closed. The keeper aborts and starts no agent if either hello is refused;
  3. starts the agent with the `stdio` connection as its stdin and stdout and the `stderr`
     connection as its stderr, then never reads or writes them;
  4. stays the agent's parent, in its caller's process group: it reports the pid, forwards
     `SIGINT` and `SIGTERM`, stops the agent on `_spotter/stop`, and reports the exit status, then
     exits. The foreground `launch` process returns when the first prompt settles (below) and
     leaves the keeper running.

  **The first prompt travels with the launch** (the owner, 2026-12-01): the server sends it after `session/new`
  and streams that prompt's message text back on the control connection, which the foreground
  `launch` writes to its stdout, exiting with R-SPT-6's status. After that, the session accepts no
  `local` prompt (§5). So the only `local` input that can ever steer the session is the one the
  launching process supplied, on its own connection.
- **R-SPT-5 (observed and claimed).** `built` (SPT-3, SPT-6: the keeper sends only secret-named entries; its claims are journalled marked `claimed`) What the server observes: every byte on the
  connections, every ACP message, each connection's open and close, and each peer's uid and pid.
  What the keeper tells it: argv, cwd, the agent's pid and exit status. The journal keeps them
  apart (`agent.eof`, observed; `agent.exit`, claimed). The keeper sends only the environment
  entries whose names R-SPT-14 marks secret, never the whole environment, and the server uses them
  only for the masking list and never records them.
- **R-SPT-6 (prompting a session from the command line).** `built` (SPT-3, for `launch`) The foreground `launch`
  (R-SPT-4), and in later releases `acp-spotter prompt` for delegated sessions, exit with: the
  plain tool's own exit code when `_meta.spotter.exit` is present (R-SPT-21); otherwise 0 for
  `end_turn`, 3 for `refusal`, 4 for `max_tokens` or `max_turn_requests`, 130 for `cancelled`, and
  1 for an error. `acp-spotter prompt` is **withdrawn from 0.1**: with one session and the first
  prompt carried by the launch, nothing in 0.1 needs it.
- **R-SPT-30 (the server's own `initialize`).** `partly` (SPT-3: the server's own `initialize` and `session/new`, and the launch failing on either; answering clients' `initialize` with filtered capabilities waits for SPT-13) The server initializes the agent itself,
  once, with `protocolVersion: 1` (2 where the configuration allows ACP v2, R-SPT-25) and
  `clientCapabilities` advertising nothing it does not route: `fs` false, `terminal` false, no
  `elicitation`, no `subagents`. So the agent sends no update or request those capabilities gate. If
  the agent requires authentication (`session/new` answered `-32000`), the launch fails with a
  `note`: the embedding authenticates the agent before launch.
  Toward clients, the server answers `initialize` itself with the agent's `agentCapabilities`,
  `loadSession` set true (the server answers `session/load` itself, §5) and every capability it
  does not route removed.

## 4. Clients and joins

- **R-SPT-7 (three transports, and nothing else).** `built` (SPT-3, SPT-4, SPT-16) The server listens on exactly:

  | Transport | Who may connect | Author class |
  |---|---|---|
  | The **operator socket**: a Unix socket, group `spotter-ops`, mode 0660 | a peer whose uid (`SO_PEERCRED`) is 0 or a configured operator uid, never the agent uid | `operator` |
  | **HTTP**: `GET /acp` (WebSocket) with a join (R-SPT-9), and `GET /healthz` | anyone who holds a valid join | `person`, with the join's subject |
  | The **local socket**: a Unix socket, group `acp-ctl`, mode 0660 | a peer whose uid is the configured agent uid | `local`, with the peer's pid |

  In the launcher mode, `/debug/sessions` and `/acp/sessions` are off, the only mux id served is
  the configured one, and a request naming another is closed before anything is allocated
  (`built`, SPT-3, as are both Unix sockets and their uid checks; the WebSocket's joins, SPT-4).
  A connection on the operator socket whose first message is ACP, not `_spotter/*`, is a client
  of the session with authority `operator`, labelled `operator#<n>`, its lines at most 1 MiB; at
  most 3 at once, so one operator slot stays free for `drain` (`built`, SPT-16).
- **R-SPT-8 (the author is the transport's).** `built` (SPT-4: authors from the transport, `_meta.spotter` stripped both ways, server-made labels; SPT-7: the echo and `_spotter/input`) An input's author is the author class and
  identity of the connection it arrived on. The server strips every `_meta.spotter` key, at every
  depth, from everything clients and the agent send, and adds its own. Prompts reach the agent
  without their author. Under ACP v1 the server echoes each prompt, when it is sent to the agent,
  to the other clients as a `user_message_chunk` whose `_meta.spotter.author` names the author;
  an agent's own `user_message_chunk` is forwarded unchanged. Under ACP v2 there is no echo: the
  agent reports the user's message itself, and the server names its author when the prompt is
  answered, with a `user_message` update that carries the `messageId` and
  `_meta.spotter.author` alone, to every client (`built`, SPT-11). Every other input (cancel, mode and
  configuration changes, permission answers) is announced to all clients as `_spotter/input`
  with its author. Display labels are the server's, from the join's `sub` and the connection
  number; a client's `peer_id`, `peer_name`, `role` and `clientId` are ignored.
- **R-SPT-9 (a join).** `built` (SPT-4) A join is a compact JWS whose header has `alg` `EdDSA` (Ed25519)
  and a `kid`; the key is chosen only from the configured public keys by `kid`; a header with
  `jwk`, `jku`, `x5u`, `x5c` or `crit` is refused. Claims: `sub` (the person), `mux` (the mux id),
  `aud` (the configuration's nonce, so a join is good for one run only), `mode`, `iat`, `exp` and
  `jti`. The server refuses a join when:
  - `exp` has passed, or `exp − iat` exceeds 15 minutes;
  - `iat` is more than 60 seconds ahead of the server's clock, or earlier than 15 minutes before
    the configuration's `issued_at`;
  - `mux` or `aud` does not match;
  - its `jti` has been seen in this run.

  While the server's clock reads earlier than the configuration's `issued_at`, it accepts no join.
  A WebSocket client sends the join as its first frame, `{"_spotter/join": "<token>"}`, at most 8
  KiB, within 5 seconds of opening; a join in the URL is refused. Nothing is sent to the
  connection, and the roster does not change, until the join verifies. A refused or late join
  closes the connection with code 4401. A connection is closed at its join's `exp` (code 4408);
  the client reconnects with a fresh join. A closed connection's queued prompts are dropped.
- **R-SPT-10 (view and steer).** `built` (SPT-4: `view-only` makes every person `view`; SPT-13: its permission requests answered by the default) Replaced by §5's table. A mux id marked `view-only` in
  the configuration (Baton's autonomous legs) is view for every person whatever the join says,
  and the agent's permission requests there are answered by the configured default,
  synchronously, before any client sees them, and offered to no one.
- **R-SPT-11 (the bridge).** `built` (SPT-10; tested with the ACP TypeScript SDK's client, desktop applications not yet: README) `acp-spotter connect <url> --token-command <cmd>` is a stdio
  ACP agent for desktop clients: it runs the command to obtain a join (never logged, never written
  to disk, never in its own argv), connects, sends it, then relays. It enforces on its own side
  what the server does: it removes `fs`, `terminal` and `elicitation` from the client's
  `clientCapabilities` and answers any such request from the server `-32601` itself, so a
  compromised server cannot use it to reach the person's machine.

## 5. Routing and the authority table

- **R-SPT-12 (what reaches whom).** `built` (SPT-12, SPT-13, SPT-17) acp-mux's routing stays: request ids rewritten per
  client, a response only to the client that asked, notifications fanned out, a replay for a
  joining client (`built`). Amended:
  - **From the agent, an allowlist** (`built` by SPT-12, except the configured `_`-extension
    notifications, which wait for the configuration, SPT-3, and the journal's `note`, SPT-6). A line
    from the agent is forwarded only if it is a strict JSON-RPC 2.0 object (a request's `id` an
    integer or a string) of an allowed kind: a `session/update` notification for the session, the
    agent's `$/cancel_request` for one of its own requests, a `session/request_permission`
    request, a response to a request the server sent, or a `_spotter/*`-free `_`-extension
    notification the configuration allows. Anything else, a line that does not parse included, is
    never sent to a client or replayed; it is journalled as a `note` with the reason and its length,
    not its content, which masking cannot vouch for (`built`, SPT-6). An agent request
    not on the list is answered `-32601` by the server.
  - **The server's encoding, never the agent's bytes** (`built`). What a client receives from the
    agent is the server's serialization of what it parsed, so a duplicate key or another parser
    difference cannot make a client read a message the server did not.
  - **Agent requests go to whom §5's table says**, and are resolved by the first eligible answer.
    The others are told with `_spotter/request_resolved` (`{"id", "by", "outcome"}`; `by` is the
    answerer, or `{"class": "spotter", "reason"}` when the server answered). A client the table
    allows that joins while a request is pending is offered it after its first session answer
    (R-SPT-16), and until then does not count as attending. When the server forwards
    `session/cancel`, it answers every pending `session/request_permission` of the session
    `cancelled` itself, as ACP v1 requires of a client. Under ACP v2 the agent withdraws the
    requests its cancelled work was waiting for with `$/cancel_request`, and the server then
    answers each of those `cancelled` (`built`, SPT-11).
  - **A permission request with no eligible client connected** waits `permission_wait_s` **(owner)**
    (default 600), then gets the configured default answer (default: reject, the request's first
    `reject_once` option, else its first `reject_always`; a request offering no reject is answered
    `cancelled`).
  - **`session/new`, `session/load` and `session/resume` from a client are answered by the server**
    from its own state and the journal, and never forwarded: one agent session is shared, and a
    forwarded `session/load` would replay the whole history to everyone. For the live session only
    (another id is answered `-32002`): `session/load` replays the session's updates to that client
    and answers with what `session/new` answered, its id aside; `session/resume` answers alone.
    The history is the journal's (R-SPT-16); the spawn mode still forwards them. ACP v2 has no
    `session/load`; its `session/resume` replays when `replayFrom` asks for it (R-SPT-16).
  - acp-mux's proxy-local `session/attach` and `session/detach` (from the draft ACP proposal for
    multi-client attach, PR #533, not standard ACP) are kept as aliases of `_spotter/attach` and
    `_spotter/detach`; `after_message`, which acp-mux silently treated as `full`, is refused until
    it works.
  - `--unsafe-debug-client-tool-broadcast` is refused in the launcher mode (R-SPT-26).
- **R-SPT-32 (the authority table).** `built` (SPT-4, for persons and the server's own launch client; SPT-16, the operator) What each author may send. Everything not listed is
  refused with the code R-SPT-28 names (a request) or dropped with a `note` (a notification or a
  response). `_`-extension methods other than `_spotter/*` are refused for every client.

  | Message from a client | `person` `view` | `person` `steer` | `operator` | `local` |
  |---|---|---|---|---|
  | `initialize`, `session/new`, `session/load`, `session/resume` (answered by the server) | yes | yes | yes | no |
  | `_spotter/attach`, `_spotter/detach`, `$/ping` | yes | yes | yes | no |
  | `session/prompt` | no | yes | yes | no, except the launch's first prompt (R-SPT-4) |
  | `session/cancel`, `$/cancel_request` (own requests only) | no | yes | yes | no |
  | `session/set_mode`, `session/set_config_option` | no | only values the configuration lists | yes | no |
  | `tool_call/cancel`, `terminal/cancel` (ACP v2 only; SPT-11) | no | yes | yes | no |
  | a response to `session/request_permission` | no | yes, if offered to it and still pending | yes, if offered | no |
  | `authenticate`, `logout`, `session/close`, `session/delete`, `providers/*`, other methods | no | no | no | no |
  | `_spotter/expect_launch`, `_spotter/drain`, `_spotter/stop` (R-SPT-27) | no | no | yes | no |

  Every request the server forwards is rebuilt from that method's allowlisted params; a client's
  `_meta`, `mcpServers` and `cwd` are dropped. Agent requests are offered to: `person` `steer`
  and `operator` clients (a `session/request_permission`); nobody on a `view-only` mux id
  (R-SPT-10). A `view` client receives every update, echo, `_spotter/input` and resolution.
- **R-SPT-13 (prompts, under ACP v1).** `built` (SPT-7) One prompt is sent to the agent at a time. A
  prompt sent while another is in flight waits in arrival order; its author gets
  `_spotter/queued` (`{"id": <its request id>, "place": n}`) with its place. At most 8 prompts
  wait per author and 32 per session; past that a prompt is refused `-32001`. `session/cancel` cancels the prompt in flight only; a waiting prompt
  is withdrawn by its author with `$/cancel_request` (answered `-32800`). An author's waiting
  prompts are dropped when its connection closes, and all are dropped at `drain`. The echo
  (R-SPT-8) goes out when a prompt is sent to the agent, not when it arrives. An agent that
  advertises its own queueing still gets one prompt at a time in 0.1. Under ACP v2 the server
  queues nothing (R-SPT-25).

## 6. Masking

- **R-SPT-14 (masking before anything leaves).** `partly` (SPT-5: everything the agent sends is masked before fan-out and replay; SPT-6: inputs masked in the journal; SPT-7: echoes and `_spotter/input` masked; a journal `note` per match is not built)
  - **The list** comes from the configuration (the embedding knows the environment it gave the
    agent: BATON_SPEC R-BTN-144 classes 1 to 7, `PGPASSWORD` and `mask_env` included, and the
    harness's credential file's values) plus the leg launch's environment entries whose names end
    `_KEY`, `_TOKEN`, `_SECRET`, `_PASSWORD` or `_PAT`, or are `PGPASSWORD`, or are named in the
    configuration. Nothing else adds to it. At most 1024 literals of at most 64 KiB each; a literal
    under 8 bytes is refused at load, never skipped. Each literal's base64 and URL-encoded forms are
    added. Patterns: the bearer prefixes the configuration names, each followed by at most 256 of
    `[A-Za-z0-9_-]`, and PEM private-key blocks.
  - **What is masked:** every string leaf and object key of every message the server sends to a
    client, replays or journals, inputs included, except `jsonrpc`, `id`, `method` and the values
    of id fields (`sessionId`, `toolCallId`, `messageId`, `optionId`). The agent receives input
    unmasked. A match becomes `***`.
  - **Streams:** the text of consecutive chunk updates of one kind in one session
    (`agent_message_chunk`, `agent_thought_chunk`, `user_message_chunk`) is one stream; every other
    string is masked whole. A stream holds back `max(longest literal − 1, 255 for a bearer
    pattern, 16 KiB inside an open PEM block)` bytes. Held bytes are released, masked, as one more
    chunk of the same kind, before the next message of that session that is not a chunk of that
    stream, before any response (which names no session and may settle a prompt, whose text
    must leave first), or after 250 ms; so order is never changed. A chunk that carries anything
    but its text and its message's `messageId` (annotations, `_meta`) is masked whole, not as part
    of a stream. A chunk of another `messageId` than the held text's releases that text first,
    under its own message's id (SPT-19: opencode names the message on every chunk). Launch values
    over 64 KiB are skipped, not refused: only the configuration can be refused.
  - **Streams under ACP v2** (`built`, SPT-11): each message, thought, tool call and terminal is
    its own stream, by its id, since v2 lets their chunks interleave. A stream's first chunk leaves
    at once, with no text if its text is held, so an entity keeps its place. Held text is
    released before a chunk of the same entity that is not plain text, after 250 ms, at the end of
    the session, and, for a message or a thought, before its session's `idle` state (a tool call
    or terminal may go on in the background). An update that replaces the entity's content drops
    it. Nothing else releases it, since v2 lets anything come in the middle of a stream: not an
    answer, a request, another entity's update, or an update that leaves the content alone. A
    whole update is masked on its own, so a secret begun in one and ended in a later chunk is not
    caught.
    A terminal's output is base64 of bytes: it is decoded, in either alphabet, with or without
    padding and with any white space, masked as bytes, and encoded again. Output that is not
    base64 is replaced whole by `***`, since what cannot be read cannot be masked.
  - **Every match writes a `note`** naming the list entry's index, never its value, so masking can
    never hide something silently.
- **R-SPT-15 (masking's limit).** `planned` Masking catches accidents. It does not stop an agent that
  means to leak (it can encode a value first), and it does not catch a secret the list does not
  hold. No rule here claims more.

## 7. The journal

- **R-SPT-16 (one journal, recorded once, the replay's source).** `built` (SPT-6: one journal, each message once; SPT-17: the replay read from it; SPT-21: sent with the session answer, once) The server writes one
  journal for its session. Each message is recorded once, at the server's edge: fan-out copies
  and replays are not recorded again. A joining client's replay is read from it: the session's
  `acp.out` notifications, the echoes and `_spotter/input`s, and the agent requests still pending
  that the client may answer. It replaces acp-mux's replay store and in-memory replay buffer
  (in the launcher mode; the spawn mode keeps them). In the launcher mode nothing from the
  session reaches a connection, whatever its transport, before its first session answer: no
  update, echo, `_spotter/*` notification or agent request, so a stock ACP client, which learns
  its session from that answer, never receives the history before it can place it. At that
  answer the server queues a replay up to the journal's last record, and the client's writer
  streams those records from disk, at the client's pace, before anything queued after it, so a
  long history never sits in a client's queue (R-SPT-29) and a client joining mid-turn sees each
  update once. The replay follows the answer to a first `session/new`; it comes before the answer
  to a first `session/load`, or a first `session/attach` with a `full` history, which then carries
  no history; a first `session/resume`, or an attach with no history, answers alone (ACP's resume
  does not replay). A connection is replayed once: a later session answer replays nothing. The
  pending requests the connection may answer are offered by the server itself (R-SPT-12), after
  the answer. `?replay=skip` leaves the history out: a v1 client gets no replay, and a v2 client the
  current state alone, which ACP v2 owes it. The launch's own client is never held.
  **Under ACP v2** (`built`, SPT-11) a replay is what v2 says one holds: the history without past
  states, settings and notices, each entity emptied before its first chunk, then each session's
  current values, its state last. The session's own `configOptions` and `availableCommands` are
  not among them: the answer that opens the session carries them as they are now, and an older
  update sent after it would replace them. A first `session/new` gets it after its answer. A
  `session/resume` with `replayFrom` `start` gets it before its answer, with `replay_complete` for
  the session and each child between the two parts; one without gets the current values alone,
  and the terminals and tool calls they name as background work. A client may resume again.
- **R-SPT-17 (the record).** `built` (SPT-6, SPT-18; `queue` with SPT-7) One JSON object per line, at most 1 MiB:
  `{"v":1,"seq":n,"t":<RFC 3339>,"s":<session id or "-">,"k":<kind>,"by":<author or null>,"from":<origin>,"m":<message>,"h":<hex>}`
  (a reader takes the keys by name; the order on disk is not fixed). `seq` counts from 1 with no
  gaps. `t` is when the server recorded the record, UTC to the millisecond
  (`2026-12-01T09:30:00.123Z`); for the agent's output it is when the server forwarded it to
  clients, at most 250 ms after the agent wrote it when masking held stream text back
  (R-SPT-14). It orders records for a reader and binds nothing. **`from` is every record's
  origin** (the owner, 2026-12-01), the server's own reading of the connection a message came on,
  never what the message says of itself: `{"source":"agent","stream":"stdout"|"stderr","launch":<launch id>}`
  for `acp.out` and `agent.stderr` (for a plain tool, R-SPT-21, `stdout` and `stderr` are the
  tool's own streams); `{"source":"launcher","pid":n,"launch":<launch id>}` for `launch`, the pid
  the kernel's; `{"source":"keeper","pid":n,"claimed":true}` for the keeper's reports, `pid` the
  launch's; `{"source":"client"}` for a client's input, beside its `by`; and
  `{"source":"spotter"}` for the server's own records and notes. `acp.in` is
  a message toward the agent and `acp.out` one from it. Kinds: `spotter.start` (versions, the
  configuration's digest, the nonce, the uids, whether the boundary holds), `spotter.end`,
  `launch`, `agent.stderr`, `agent.eof`, `agent.exit`, `acp.in`, `acp.out`, `conn.open`,
  `conn.close`, `perm.resolved`, `queue`, `note`, and under ACP v2 `prompt.inserted` (`by` the
  prompt's author, `m` the `messageId` the agent gave it; SPT-11). `by` is `{"class": "operator"|"person"|"local",
  "sub": …, "conn": n, "pid": n}` on every input (`pid` for `local` only). A string leaf over 64 KiB
  is cut to its first and last 32 KiB around `…`, and the record gains `"cut": [{"path": <JSON
  pointer from "/m">, "len": <bytes>, "sha256": <hex of the whole leaf>}]`. While the record is still
  over 1 MiB, leaves over 4 KiB, then over 256 bytes, are cut the same way; past that, `m` is
  replaced by `{"cut": "record over 1 MiB"}` with one `cut` entry for the whole of it. A record is
  an input or an output, never both, so an input is never cut to keep an output.
- **R-SPT-18 (the chain).** `built` (SPT-6) The server writes each record as the bytes `P`, the
  object's text without `h` and without its closing brace, then `,"h":"<hex>"}` and a newline.
  `h = sha256(h_prev ‖ P)`, `h_prev` the previous record's 32-byte digest. `h_0 =
  sha256("acp-spotter/1" ‖ u32be(len(mux)) ‖ mux ‖ u32be(len(nonce)) ‖ nonce)`, the nonce its 32
  raw bytes, not its hex. The nonce is 32 random bytes from the embedding, hex in the
  configuration, new for every run; the server refuses a journal directory that already holds a
  segment. The chain is no signature: it lets a reader refuse a history that does not continue
  the one it holds, and check stored segments.
- **R-SPT-19 (segments, budgets, failure).** `built` (SPT-6, SPT-9: failing closed ends the
  session at once, every client closed and the keeper told to stop the agent; the server then stays
  until the embedding drains it, which writes nothing more) Records append to `<journal dir>/<NNNNNN>.jsonl`,
  created exclusively at mode 0640, fsynced whenever a record is an input, resolves a permission
  request, carries a `stopReason`, or is `spotter.start`, `launch` or `spotter.end`. A segment
  rolls at 16 MiB; a segment once rolled is never written again. The journal holds an exclusive
  `flock` on `<journal dir>/.lock` while the server runs. The journal's total is capped
  (`journal_cap_bytes`, default 512 MiB), and `agent.stderr` has its own budget within it
  (`stderr_cap_bytes`, default 16 MiB), past which stderr is no longer recorded and one `note`
  says so. **When the cap is reached or a write fails, the server fails closed** (the owner, 2026-12-01): it stops
  forwarding in both directions, writes a `note` if it can, and drains (R-SPT-23). A session that
  cannot be recorded does not go on unrecorded.
- **R-SPT-20 (the follower).** `built` (SPT-6: `acp-spotter follow --dir <dir> [--from <seq>]
  [--expect <hex>]`, and `acp-spotter journal-verify --dir <dir> [--h0 <hex>]` for a whole
  journal; the reader user and group are the embedding's) `acp-spotter follow --from <seq> --expect <h>` runs as a
  user in group `spotter-read` (the journal directory is mode 0750, group `spotter-read`), never
  root and never the agent's user. It writes records from `seq` on to its stdout, verifies every
  record's chain as it goes, and exits 0 after `spotter.end`. It exits non-zero, having written
  nothing more, when a record does not chain, or when the server's lock is released without
  `spotter.end`. The host does not trust it: the embedding recomputes the chain for every record
  it receives (§11).

## 8. Plain command-line tools

- **R-SPT-21 (the plain adapter, one-shot).** `built` (SPT-8) `acp-spotter launch --plain -- <argv>`
  presents a program that does not speak ACP as an ACP session. The server answers `initialize` and
  `session/new` for it itself (the only place it makes up a session; the session id is
  `plain-<launch id>`). The keeper starts the program only when the first prompt arrives (the
  launch's own, R-SPT-4); the prompt's text goes to its stdin, which then closes. Stdout and stderr
  stream as `agent_message_chunk` with `_meta.spotter.stream` `stdout` or `stderr`; bytes that are
  not UTF-8 are replaced, with a `note`. Its exit settles the prompt with `end_turn` and
  `_meta.spotter.exit` (and `signal`), once both the program's output has ended and the keeper
  has reported its exit, or 5 seconds after one without the other; then the session ends. A
  cancelled prompt settles `cancelled`. Each line of output is one chunk, blank lines included, and
  stderr is read like stdout, never dropped. A second prompt is refused `-33001`, and every other
  request `-32601`. `session/cancel` closes stdin and has the
  keeper send `SIGINT`, then `SIGTERM` after 5 seconds. The server tells the keeper to start and
  to interrupt on the launch's control connection (`_spotter/start`, `_spotter/interrupt`).
- **R-SPT-22 (terminal-sensitive tools).** `built` (SPT-8: `nix`'s `pty`, MIT, already a dependency) With `--pty`, the keeper gives the program a
  pseudo-terminal and relays its master side over the `stdio` connection, as the program's user;
  stdout and stderr arrive merged as `stdout`, and the `stderr` connection carries nothing. The
  terminal does not echo, so the prompt's text is not shown back as output, and the end of the
  server's input becomes the terminal's end-of-file.
- Line-interactive tools and full-screen programs are out of scope for 0.1.

## 9. Lifecycle

- **R-SPT-23 (drain).** `built` (SPT-9, SPT-7) `acp-spotter drain [--within <s>]`, a client of the operator
  socket, sends `_spotter/drain`: the server refuses new input, answers pending permission requests
  `cancelled`, cancels the prompt in flight (under ACP v2 all foreground work: a prompt counts from
  its arrival until the session next reports a state after inserting it), drops waiting prompts,
  closes the agent's stdin, asks the keeper to stop the agent, writes `spotter.end` within the bound
  (default 5 seconds), releases its lock and exits. The bound is at most 60 seconds. It answers
  `{"seq": n}`, the journal's last record, once `spotter.end` is written; a drain before any launch
  ends the journal at once, and no launch is accepted once a drain has begun. A prompt the agent
  does not settle by the bound does not hold it: the journal ends anyway, with the cancel recorded.
  Ending what is still running after that is the embedding's (§11).
- **R-SPT-24 (a session lives with its server).** `built` (SPT-3, SPT-9) A client leaving never stops the session;
  in the launcher mode, the session ends at `drain`, at the agent's exit, or when the server exits.
  The server is never restarted into a session: the agent's stdio closes with it, and a new server
  refuses the old journal directory (R-SPT-18), so a restart is a new session with a new nonce.
  Today acp-mux ends the agent a TTL after its last client leaves; that TTL applies to the spawn
  mode alone.

## 10. ACP versions and scope

- **R-SPT-25 (v1, and v2 behind a flag).** `built` (v1 routing, as acp-mux; v2: SPT-11) Spotter
  0.1 speaks ACP v1 on both sides. With `acp_v2 = true` in the configuration (default false,
  launcher mode only) it also speaks ACP v2, which is in Preview since 2026-11-20. With the flag
  off, Spotter is a v1 multiplexer exactly.
  - **Negotiation.** With the flag on, the launch asks the agent for v2, in an `initialize` a
    v1-only agent can read too. An agent that chooses v1 gets a v1 session, as with the flag off;
    one that chooses any other version fails the launch. A client's requests wait until the launch
    has opened the session, so no client can negotiate with the agent.
  - **No mixing.** The server never translates between versions, so a session has one version, for
    its agent and every client. In a v2 session a client that asks for v1 is answered `-32022`
    with `{"requested": 1, "supported": [2]}`, and every request before a successful `initialize`
    is answered `-32600`. A client of a v1 session that asks for v2 is answered v1.
  - **The prompt lifecycle.** R-SPT-13's queue gives way to v2's own: every prompt goes to the agent
    at once, which inserts or holds it and answers with its `messageId`; `idempotencyKey` is passed
    on. At most 8 prompts per author and 32 per session may be unanswered; past that one is
    refused `-32001`. A prompt still held when its author leaves is withdrawn with
    `$/cancel_request`. The echo of R-SPT-8 gives way to the agent's own user message, matched to
    its author by `messageId`. The launch's first prompt settles at the `idle` state that ends its
    work, not at its answer; one refused `-32800`, cancelled before it was inserted, ends as
    `cancelled` (R-SPT-6). A client may withdraw a request that waits for the launch with
    `$/cancel_request`; it is answered `-32800`.
  - **What is not interpreted.** Updates and states ACP v2 leaves to implementations (`_`-prefixed)
    or that the server does not know pass through unchanged; an unknown state is not `idle`.
    A `_`-prefixed method is still routed only if the configuration lists it (R-SPT-12).
  - **What is left out.** `session/list`, `session/close` and the other methods R-SPT-32 refuses
    stay refused.
- **R-SPT-31 (one session; children under v2).** `built` (SPT-3; child sessions: SPT-11) (the owner, 2026-12-01) A
  server serves its configured mux id and one launch. Under ACP v1 delegated sessions (children) are
  left out: the server does not advertise `clientCapabilities.subagents` (R-SPT-30), so an agent
  exposes no child. Under ACP v2 (R-SPT-25) the agent announces each child with
  `subagent_update` on a session already known, and from then on the child's updates and
  permission requests are routed, masked, journalled and replayed under the child's own session
  id. A message for a session that was not announced is refused, with a `note`, and a request for
  one is answered `-32002`. As ACP says, a client may not prompt or resume a child (`-32602`), which
  differs from the Baton proposal's "a person may watch or steer a child"; it may answer the
  child's permission requests, cancel its tool calls and terminals, and cancel the child itself
  while the child offers it. At most 4096 children per session, each id at most 256 bytes.

## 11. Configuration, wire protocol, errors and bounds

- **R-SPT-26 (the configuration).** `built` (SPT-3; fields read by later tickets are parsed now) One TOML file, named by `--config`, owned by root or
  `spotter` and not writable by anyone else. It holds: `mode = "launcher"`, the mux id, the nonce,
  `issued_at`, the join public keys by `kid`, the operator uids, the agent uid, `boundary`, the
  runtime and journal directories, `view-only`, the masking list and patterns, the steerable modes
  and configuration options, `permission_wait_s` and the default answer, the caps, the allowed
  `_`-extension notifications, and `acp_v2` (R-SPT-25; `built`, SPT-11). The server refuses to start, before listening, when: the file's
  ownership or mode is wrong (owner root or the server; at most mode 0640, since the masking list is
  secret); with `boundary = true`, the agent uid is 0, or equals an operator uid or `spotter`'s
  (without the boundary, one user may run the server and the agent, as when a person shares their
  own session); spawn
  mode, `/acp/sessions` or the debug broadcast flag is enabled beside the launcher mode; a mask
  literal is under 8 bytes; a directory fails R-SPT-2; or the nonce is not 32 bytes.
- **R-SPT-27 (Spotter's own messages).** `partly` (SPT-3 built the launch's and the operator's
  window) On the operator and local sockets, every connection speaks newline-delimited JSON-RPC
  2.0. Spotter's own methods are `_spotter/*` (ACP reserves every name without `_`): `launch`,
  `hello` and its answers `bound` and `refused`, `output`, `settled` and `failed` (the server to
  the launcher), `pid` and `exit` (the keeper's reports), `expect_launch` (opens the launch window
  for one launch, until it is used or the operator closes it) and `close_launch`, `drain`, `stop`,
  `queued`, `input`, `request_resolved`, `attach`, `detach`, `join`. A connection's first
  message decides what it is: `_spotter/hello` binds it as an agent stream; anything else makes it
  a client or control connection. Each method's params are listed in `docs/protocol.md`, which
  SPT-3 writes with the code.
- **R-SPT-28 (errors and close codes).** `partly` (SPT-4: `-33001`, `-33004`, 4401, 4408; SPT-3: `-33002`, `-33003`; SPT-12: `-32601`) Spotter's JSON-RPC errors use codes outside ACP's
  (`-32000` is ACP's "authentication required"; `-32002` its unknown session):
  `-33001` not permitted (§5), `-33002` busy or queue full, `-33003` invalid launch or hello,
  `-33004` not in scope for 0.1; `-32601` for a method not routed (`built` for agent requests,
  SPT-12); `-32800` for a withdrawn queued
  prompt; under ACP v2, its own `-32022` for a version the session does not have and `-32600` for a
  request out of order (SPT-11). WebSocket close codes: 4401 join refused or late, 4408 join expired, 4413 frame too
  large, 4429 too many connections, 4503 server draining.
- **R-SPT-29 (bounds).** `built` (SPT-14, SPT-16) Every queue and read is bounded: per client, at most 1024 frames
  or 16 MiB waiting to be sent, past which the client is closed (4429) and sent nothing more; a
  client frame at most 1 MiB (4413; past 16 MiB the WebSocket layer refuses it outright); an agent
  line at most 8 MiB, past which the line is read through to its newline, never held, and
  discarded, with a `note` giving its length (on stderr, an `agent.stderr` record saying so); at
  most 32 person connections, counted from their first byte, so peers holding their join window
  count, and turned away past that with 4429; 16 local connections in their first-line window;
  and 4 operator connections, with one operator slot kept free for `drain`; and R-SPT-13's prompt
  queues. The embedding gives the server a memory limit (§11).

### Embeddings

What an embedding supplies, and what Spotter assumes of it:

- **The users and directories** of R-SPT-2, created by root before any code of the agent's user
  runs, with the groups `spotter-ops`, `acp-ctl` and `spotter-read`.
- **A clean start.** The server starts before any code of the agent's user runs and holds its
  port and sockets until the session ends. Before the launch window opens, the embedding ends
  every process of the agent's user left by setup (in Fieldhouse, by `npm ci`), so no such
  process waits to squat the launch or the local socket.
- **The configuration** (R-SPT-26), and a new nonce per run.
- **The follower's path to the host.** In Fieldhouse, the executor runs `acp-spotter follow` as the
  reader user through E2B's process interface, by its absolute path in the root-owned template,
  recomputes the chain for every record, masks again, and writes what it reads into the leg
  archive (FIELDHOUSE_SPEC R-FH-82). Nothing in the sandbox connects out.
- **The join issuer.** In Baton, `leg.join` (BATON_SPEC R-BTN-113, proposed) mints a join whose
  `mux` and `aud` the run's configuration names.
- **The people's path**, over TLS, with the server's identity checked by whoever forwards it (in
  Fieldhouse, the host's leg page).
- **The stop.** After `drain`, ending every process of the agent's user (in Fieldhouse, as root).
- **Limits:** a memory limit for the server, its journal on a filesystem or quota of its own, and a
  synchronised clock.

## 12. Security properties, and what they do not cover

Holding, with an uncompromised server and an embedding that does §11:

- **A person's inputs are their own.** An input recorded as a person's arrived on a connection
  that presented that person's join, valid for this run only (R-SPT-8, R-SPT-9).
- **A `view` client and every person on a `view-only` mux id send nothing to the agent**: their
  requests are refused, their notifications and responses dropped (§5). The operator and the
  launch's first prompt still reach the agent on a `view-only` mux id.
- **No agent request reaches a client unless §5 lists it**, and nothing the agent writes outside
  JSON-RPC reaches a client at all (R-SPT-12).
- **What the host has verified cannot be replaced**: the host recomputes the chain (§11).
- **No literal on the masking list, nor its base64 or URL-encoded form, reaches a client, replay
  or journal in that form** (R-SPT-14), within R-SPT-15's limit.
- **A session that cannot be recorded stops** (R-SPT-19).

What the agent's user can do, honest or not: anything the agent can, including write any output as
the agent, and run any program as that user. It cannot prompt the session after the first prompt,
answer a permission request, write the journal, connect to the operator socket, or signal or
ptrace the server. What it **can** still do through Spotter: open local connections up to the
bound and be refused; make the agent say anything (masking is no defence against encoding); add
nothing to the masking list after the launch. It cannot squat the launch if the embedding gives a
clean start (§11); without that, a process left by setup can take the launch.

What a `steer` person can do: anything the agent can be prompted to do, with the runner's grant
and model account; a join for `steer` is full authority over the session. What a `view` person
can do: read everything the session shows, masked.

What a compromise of the server's user can do: everything not yet shipped (rewrite the unread
tail, invent inputs in the name of anyone who has joined), lift view only on the joins it serves,
drive the agent with nobody joined, attack people's clients (the bridge limits it, R-SPT-11), feed
the follower bad records (the host's chain check catches a rewrite of what it holds, not
inventions in the tail), ignore `drain`, and read the leg launch's secret-named environment
entries. A host that witnesses people's frames where it forwards them can detect invented
person inputs (§14).

Not covered: a guest-kernel exploit; E2B's own in-VM agent (`envd`), which runs as root and whose
authentication from inside the VM is unverified here; and anything the agent does with its own
credentials, which is the sandbox's to bound.

## 13. Decisions and rejected alternatives

- **Fork acp-mux, not build from scratch** (2026-12-01). Rejected: Go to the same design;
  acp-multiplex (no licence).
- **Drop Rooms** (2026-12-01). Its `rooms/*` frames are an extension clients must speak.
- **Attach to agents a launcher started; never be their parent** (2026-12-01). Rejected: a root
  parent that spawns agents as another user (a privileged daemon over untrusted output, the
  caller's environment handed across, agents outside their caller's process tree).
- **The host pulls the journal; nothing pushes** (2026-12-01).
- **After review (SPT-2, 2026-12-01):**
  - The agent's output is an allowlist, and an unparseable line is never forwarded (R-SPT-12).
  - Authority is a table by author and mode, deny by default (R-SPT-32).
  - The server answers `session/new`, `load` and `resume` itself (R-SPT-12).
  - The masking list is the embedding's, plus the leg launch's; children add nothing (R-SPT-14).
  - The replay is the journal, cuts included, so memory stays bounded (R-SPT-16).
  - The follower is neither root nor trusted; the host checks the chain (R-SPT-20).
  - No version translation between ACP v1 and v2 (R-SPT-25).
- **The owner's decisions on the review (2026-12-01):**
  - **The first prompt rides the launch**, and no other `local` prompt is accepted (R-SPT-4).
    Rejected: the executor sending it as the operator, which would move prompt construction out of
    the courses' leg scripts.
  - **Delegation leaves 0.1** (R-SPT-31), to be designed on ACP v1's subagent sessions (SPT-15).
  - **Fail closed** when the journal cannot record (R-SPT-19). Rejected: running on unrecorded,
    which lets an agent hide what it does after flooding the journal.
  - **Upstream is told privately first** about the agent-output weakness Spotter inherited; Spotter's
    public text stays general until acp-mux's author has had time to respond.
- **The owner's decisions on the Fieldhouse embedding (2026-12-01):**
  - **Baton signs joins** (`leg.join`, baton B-459). Rejected: the runner host signing them, which
    would make every host a join issuer and leave Baton without the record of who joined.
  - **opencode moves first** (Fieldhouse FLDH-82, Spotter SPT-19), then Claude Code.
  - **The host checks the chain in Node**, independently of Spotter's `journal-verify`, which runs in
    the sandbox the host does not trust (R-SPT-20).
  - **Steering moves to Spotter once an end-to-end test has proven it** (Fieldhouse FLDH-83); until
    then the leg page shows the journal view only.

## 14. Open questions, and where they now live

The owner answered the review's design questions on 2026-12-01 (§13). What remains has a default in
force and a ticket that owns it:

1. **A permission request with nobody eligible** waits `permission_wait_s` (default 600), then gets
   the configured default (default reject), the Baton proposal's decision left 5 (R-SPT-12). Owned
   by SPT-13, whose defaults the owner may change in review.
2. **Native transcripts** stay the embedding's to export at the end; the journal does not carry
   them. An embedding question, Fieldhouse's (R-FH-82).
3. **The host witness** (comparing people's frames where a host forwards them with the journal's
   person inputs) is the embedding's, not Spotter's.
4. **Which deterministic tools** matter first, and so whether line-interactive mode is needed
   early. Owned by SPT-8.

## Facts checked (2026-12-01)

- A connected Unix socket works as a child's stdin and stdout for Python, Node, `sh` and Claude
  Code's ACP adapter (`@agentclientprotocol/claude-agent-acp` 0.113.0 answered `initialize` over
  it). The child's descriptor is blocking (`O_NONBLOCK` clear). The adapter advertises
  `_meta.claudeCode.promptQueueing`.
- tokio's `UnixStream::peer_cred()` reports the peer's uid and pid across users (root and
  `nobody`, Linux).
- ACP v2 entered Preview on 2026-11-20; subagent sessions were stabilised in ACP v1 the same day.

Still to check: the exact ACP v1 schema version pinned; which desktop clients advertise `terminal`
or `fs`; whether E2B's `envd` authenticates requests made from inside the VM.
