# Spotter's own messages (`_spotter/*`)

SPEC R-SPT-27; built by [SPT-3](../tickets/SPT-3.md). On the operator and local sockets, every
connection speaks newline-delimited JSON-RPC 2.0, one message per line, at most 64 KiB for a
first line. Spotter's own methods are `_spotter/*`, since ACP reserves every name without `_`.
Errors use Spotter's codes (SPEC R-SPT-28): `-33001` not permitted, `-33002` busy, `-33003`
invalid launch or hello, `-32601` method not found.

Both sockets live in the configuration's `runtime_dir`: `operator.sock` and `local.sock`, mode
0660. The server checks every peer's uid (`SO_PEERCRED`) before reading a byte: the operator
socket accepts root and the configured operator uids, the local socket only the agent's uid.

## Operator socket

Requests, each answered on the same connection; a connection may send several.

| Method | Params | Result |
|---|---|---|
| `_spotter/expect_launch` | none | `{}`; error `-33001` once a launch holds the session |
| `_spotter/close_launch` | none | `{}` |
| `_spotter/drain` | `{"within": seconds}`, optional, more than 0 and at most 60 (default 5) | `{"seq": n}`, the journal's last record, once `spotter.end` is written; `-32602` for a bound out of range |

A connection whose first message is an ACP request (not `_spotter/*`) is instead an ACP client of
the session as the operator ([SPT-16](../tickets/SPT-16.md)): newline-delimited JSON-RPC both ways,
labelled `operator#<n>`, with what SPEC R-SPT-32's operator column allows, a replay of the journal
first, and lines of at most 1 MiB. At most three such clients connect at once (`-33002` past that),
and one connected before the launch is answered `-33002`.

`expect_launch` opens the launch window for one launch: the next accepted launch closes it
(SPEC R-SPT-4).

`drain` (SPEC R-SPT-23, [SPT-9](../tickets/SPT-9.md)) refuses every client's input from then on
(`-33001` for a request), answers each pending `session/request_permission` with
`{"outcome": {"outcome": "cancelled"}}`, sends `session/cancel` for a prompt in flight, and ends the
session when the prompt settles or a little before the bound, whichever is first: `spotter.end`
with the reason `drained`, every client closed (WebSocket close 4503), and `_spotter/stop` to the
keeper. The server then exits, releasing the journal's lock. `acp-spotter drain --socket
<runtime_dir>/operator.sock [--within <s>]` sends it and prints the journal's last sequence number.

## Local socket

A connection's first line decides what it is, and must arrive within 5 seconds. Nothing may
follow it before the server answers.

### The control connection: `_spotter/launch`

A request, from `acp-spotter launch`:

```json
{"jsonrpc":"2.0","id":1,"method":"_spotter/launch","params":{
  "argv":["claude-agent-acp"],
  "cwd":"/work/checkout",
  "env":{"GH_TOKEN":"…"},
  "prompt":"the first prompt's text"}}
```

- `argv`: the agent command, for the record (the server does not start it).
- `cwd`: absolute; the session's `session/new` uses it.
- `env`: only the entries whose names mark them secret (`*_KEY`, `*_TOKEN`, `*_SECRET`,
  `*_PASSWORD`, `*_PAT`, `PGPASSWORD`, and names passed with `--mask-env`), for the masking list;
  never recorded (SPEC R-SPT-5).
- `prompt`: optional, a string or an array of ACP content blocks.

The result is `{"launchId": "<32 hex>", "muxId": "<the mux id>"}`. Refusals: `-33001` when the
operator has not opened the launch window, `-33002` when a launch already holds the session,
`-33003` for invalid params.

The connection then stays open. The server writes notifications:

| Method | Params | When |
|---|---|---|
| `_spotter/output` | `{"text": …}` | a chunk of the agent's message text during the first prompt |
| `_spotter/settled` | `{"stopReason": …, "exit": n or null}` | the first prompt settled (`stopReason` null when no prompt was given) |
| `_spotter/failed` | `{"reason": …}` | the launch could not start a session (streams not bound in time, `initialize` or `session/new` failed) |
| `_spotter/stop` | `{}` | the server asks the keeper to stop the agent |

After the first prompt settles, the keeper writes (claims, SPEC R-SPT-5):

| Method | Params |
|---|---|
| `_spotter/pid` | `{"pid": n}` |
| `_spotter/exit` | `{"pid": n, "code": n or null, "signal": n or null}` |

### The agent streams: `_spotter/hello`

A notification, from the same process as the launch (its `SO_PEERCRED` pid), within 5 seconds of
the launch's answer:

```json
{"jsonrpc":"2.0","method":"_spotter/hello","params":{"launchId":"…","stream":"stdio"}}
```

`stream` is `stdio` or `stderr`. The server answers with one line, `_spotter/bound`
`{"stream": …}`, or `_spotter/refused` `{"reason": …}` and closes. After `bound`, the connection
is the agent's: `stdio` carries its ACP stdin and stdout, `stderr` its stderr. When both are bound
the server installs the session, sends `initialize` and `session/new`, and the launch's first
prompt, if any.

A launch that has not bound both streams within 5 seconds is void: the server writes
`_spotter/failed` on its control connection.

## People: joins on the WebSocket

SPEC R-SPT-9; built by [SPT-4](../tickets/SPT-4.md). In launcher mode a client opens
`GET /acp?mux=<mux id>` and sends, as its first frame, within 5 seconds and at most 8 KiB:

```json
{"_spotter/join": "<compact JWS>"}
```

The JWS header is `{"alg": "EdDSA", "kid": "<key id>"}`; the key is the configuration's
`join_keys[kid]`, an Ed25519 public key in base64url. A header carrying `jwk`, `jku`, `x5u`, `x5c`
or `crit` is refused. The claims:

| Claim | Meaning |
|---|---|
| `sub` | the person (at most 256 bytes) |
| `mux` | the configuration's `mux_id` |
| `aud` | the configuration's `nonce`: a join is good for one run only |
| `mode` | `view` or `steer` (`view_only` in the configuration makes every person `view`) |
| `iat`, `exp` | Unix seconds; `exp` after now, at most 15 minutes after `iat`; `iat` at most 60 s ahead |
| `jti` | used once per run |

Nothing reaches the connection, and the roster does not change, until the join verifies. A
refused or late join closes the connection with 4401, a join in the URL (`?join=`, `?token=`)
likewise, and the connection closes with 4408 at the join's `exp`. The person's label is the
server's, `<sub>#<n>`; the query's `peer_id`, `peer_name` and `role` are ignored. What each mode
may send is SPEC R-SPT-32's table; a refused request is answered `-33001` (not permitted) or
`-33004` (not in scope yet: `session/load`, `session/resume`).

`acp_spotter::join::sign` signs a join, for an embedding written in Rust.

## `acp-spotter launch`

```sh
acp-spotter launch --socket <runtime_dir>/local.sock [--prompt-file PATH | --prompt-stdin] \
  [--mask-env NAME,…] -- <agent command>
```

`--socket` may also come from `ACP_SPOTTER_LOCAL_SOCKET`. It prints the first prompt's message
text and exits with SPEC R-SPT-6's status: a plain tool's own exit code; else 0 for `end_turn`,
3 for `refusal`, 4 for `max_tokens` or `max_turn_requests`, 130 for `cancelled`, 1 for an error
or a failed launch, and 2 when the server refused the launch. It leaves its keeper running as the
agent's parent, with stdin, stdout and stderr on `/dev/null`, so a caller capturing its output
does not wait for the agent.

## Prompts and inputs, to clients

SPEC R-SPT-8 and R-SPT-13; built by [SPT-7](../tickets/SPT-7.md). Under ACP v1 one prompt is sent
to the agent at a time.

| Message | To | When |
|---|---|---|
| `_spotter/queued` `{"id": <request id>, "place": n}` | the prompt's author | a prompt arrives while another is in flight; it waits in arrival order |
| `session/update` `user_message_chunk` with `_meta.spotter.author` | every other client | a prompt is sent to the agent: one per content block, masked |
| `_spotter/input` `{"author": …, "method": …, …}` | every client | a `session/cancel` (`params`), a `session/set_mode`, `set_model` or `set_config_option` (`params`), or the first answer to a permission request (`id`, `result`), masked |

`author` is the journal's `by`: `{"class", "sub", "conn"}`. At most 8 prompts wait per author and
32 per session; past that a prompt is refused `-32001`. Its author withdraws a waiting prompt with
`$/cancel_request` `{"requestId": <its id>}`, answered `-32800`; an author's waiting prompts are
dropped when its connection closes, and every waiting prompt is refused `-33001` at `drain`.

## Permission requests, to clients

SPEC R-SPT-10, R-SPT-12 and R-SPT-32; built by [SPT-13](../tickets/SPT-13.md). The agent's
`session/request_permission` is offered only to the clients that may answer it: steer persons and
the operator, and in the spawn mode every client but the launch's own. A client the table allows
that joins later is offered what is still pending, after its first session answer. The first answer wins; the agent gets that one
and no other, and every other client gets:

```json
{"jsonrpc":"2.0","method":"_spotter/request_resolved","params":{"id":"…","by":{…},"outcome":{…}}}
```

`by` is the answerer's author (`{"class","sub","conn"}`), or `{"class":"spotter","reason":…}` when
the server answered: `cancelled` (a `session/cancel` it forwarded, as ACP v1 asks of a client),
`unattended` (no eligible client connected for `permission_wait_s`, default 600, then the default:
the request's first `reject_once` option), `view-only` (a `view_only` mux answers by the default at
once and offers the request to no one) or `drain`.

`session/load` and `session/resume` from a person or the operator are answered by the server for
the live session: `load` replays the session's updates to that client first; another session id
is answered `-32002`. `_spotter/attach` and `_spotter/detach` are acp-mux's `session/attach` and
`session/detach`; `historyPolicy` `after_message` is refused `-33004`.

## A joining client's replay

SPEC R-SPT-16; built by [SPT-17](../tickets/SPT-17.md) and [SPT-21](../tickets/SPT-21.md). In
launcher mode a client that joins receives nothing from the session until its first session
answer. It then receives, before anything live, the journal's records up to that moment, as the
live session showed them: the agent's `session/update` notifications, each prompt echoed with its
author, `_spotter/input` for other inputs, and `_spotter/request_resolved` for each answered
permission request. Pending permission requests then follow, to a client that may answer them.

| First session request | The replay |
|---|---|
| `session/new` | after its answer |
| `session/load`, or `session/attach` with `historyPolicy` `full` | before its answer, whose `history` is then absent |
| `session/resume`, or `session/attach` with no history | none: the answer alone, then live |

A connection is replayed once; a later session request replays nothing. `?replay=skip` leaves the
history out: a v1 client gets no replay, a v2 client the current state alone. A stock ACP client
(`initialize`, then `session/new`) therefore sees the history after it knows its session, never
before.

## ACP v2

SPEC R-SPT-25 and R-SPT-31; built by [SPT-11](../tickets/SPT-11.md). With `acp_v2 = true` in the
launcher configuration (off by default) the launch asks its agent for ACP v2. An agent that
answers 1 has a v1 session, and everything above holds. An agent that answers 2 has a v2 session,
in which every client must speak v2: nothing is translated.

| A client sends | It gets |
|---|---|
| anything, before the launch has opened the session | requests wait, at most 8 per client and 32 in all (`-32001` past that), and `$/cancel_request` withdraws one (`-32800`); others are dropped |
| `initialize` for version 2 or later | the agent's own `initialize` answer; it may be repeated until another request is made (`-32600` after) |
| `initialize` for version 1 | `-32022`, `data` `{"requested": 1, "supported": [2]}` |
| another request before a successful `initialize` | `-32600` |
| `session/new` | the session, with its current `configOptions` and `availableCommands`; then the history and the current values of everything else |
| `session/resume` with `replayFrom` `{"type": "start"}` | the history, `replay_complete` for the session and each child, each session's current values, then the answer |
| `session/resume` without `replayFrom` | each session's current values and the background work they name, then the answer |
| `session/load`, `session/set_mode` | `-32601`: v2 has neither |
| `session/prompt` | the agent's `{"messageId"}`, when it inserts the prompt; at most 8 unanswered per author and 32 per session (`-32001`) |
| `tool_call/cancel`, `terminal/cancel` | the agent's answer; every client gets `_spotter/input` |
| a request for a child session, but the two above | `-32602` |
| a request for a session nobody announced | `-32002`, `data` `{"sessionId"}` |

There is no `_spotter/queued` and no echo. The agent reports each user message itself; when it
answers a prompt, every client gets the message's author:

```json
{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"…","update":{
  "sessionUpdate":"user_message","messageId":"…","_meta":{"spotter":{"author":{…}}}}}}
```

It may come before the message itself: v2 applies updates to one `messageId` field by field. The
journal records it as `prompt.inserted`, with the author as `by`.

A `session/cancel` is passed to the agent, for the session or for a child that offers
`capabilities.cancel`. The agent then withdraws the permission requests that work was waiting for
with `$/cancel_request`; the server answers each `cancelled` and tells every client with
`_spotter/request_resolved`. A request the agent does not withdraw stays pending. A `drain` ends
the session once no prompt is unanswered, no inserted prompt has yet to start its work and the
session is `idle`, or at its bound.

## Plain programs

SPEC R-SPT-21 and R-SPT-22; built by [SPT-8](../tickets/SPT-8.md).

```sh
acp-spotter launch --socket <runtime_dir>/local.sock --prompt-file input.txt --plain [--pty] -- make test
```

The launch carries `"plain": true`. The server answers `initialize` and `session/new` itself (the
session id is `plain-<launch id>`) and, when the first prompt arrives, writes
`_spotter/start` on the launch's control connection: the keeper starts the program then, with the
prompt's text on its stdin, which then closes. Each line the program writes becomes an
`agent_message_chunk` with `_meta.spotter.stream` `stdout` or `stderr`, journalled with that
stream in `from`. A `session/cancel` closes stdin and writes `_spotter/interrupt`: the keeper sends
`SIGINT`, then `SIGTERM` after 5 seconds. The prompt settles with
`{"stopReason": "end_turn" | "cancelled", "_meta": {"spotter": {"exit": n, "signal": n}}}`, and
`launch` exits with the program's own code. With `--pty` the program runs on a pseudo-terminal and
its output arrives merged as `stdout`.

## The desktop bridge

SPEC R-SPT-11; built by [SPT-10](../tickets/SPT-10.md).

```sh
acp-spotter connect wss://<host>/acp?mux=<mux id> --token-command '<command that prints a join>'
```

Configured as a desktop client's agent command, the bridge runs the token command with `sh -c`
(its output held in memory only: never logged, never on disk, never in the bridge's argv), opens
the WebSocket, sends `{"_spotter/join": <join>}` as its first frame, then relays newline-delimited
JSON-RPC between its stdin and stdout and the session, each line at most 1 MiB. It removes `fs`,
`terminal` and `elicitation` from the client's `initialize`, and answers any `fs/*`, `terminal/*`
or elicitation request from the server `-32601` itself. It exits 0 when the client closes stdin or
the session closes normally (1000), and 1 otherwise, printing the close code (4401 for a refused
join).
