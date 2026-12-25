# acp-spotter

`acp-spotter` is the provider-neutral core ACP multiplexer.

It runs one stdio ACP agent process per mux id and exposes that process to one
or more WebSocket subscribers. It only understands JSON-RPC envelopes, ACP
method names needed for mux correctness, and proxy-local attach/detach methods.
It does not implement acp-mux's Rooms collaboration UX, which Spotter does not carry.

## What It Does

For each `?mux=<id>`, `acp-spotter`:

1. Spawns one child process from `--agent-cmd`.
2. Treats the child process as newline-delimited JSON-RPC over stdio.
3. Accepts WebSocket subscribers at `/acp`.
4. Forwards subscriber JSON-RPC requests to the agent after rewriting the
   request id to a mux-local numeric id.
5. Restores the original request id on the agent response.
6. Sends each agent response only to the subscriber that originated the request.
7. Broadcasts agent notifications to all subscribers.
8. Records broadcast frames in an in-memory replay log unless replay is
   disabled.
9. Replays that broadcast log to later subscribers unless the subscriber uses
   `replay=skip`.
10. Keeps one upstream session alive until the last subscriber leaves and the
    mux TTL expires.

The result is a plain 1-to-N mirror for ACP traffic:

```text
ACP WebSocket clients  ->  acp-spotter  ->  stdio ACP agent
                         one mux id     one child process
```

## What It Owns

`acp-spotter` owns these behaviors:

- WebSocket accept/close handling.
- Subscriber identity inside one mux, keyed by `peer_id`.
- Peer-id collision rejection with WebSocket close code `4409`.
- Bad query rejection with WebSocket close code `4400`.
- Agent spawn/configuration failures with WebSocket close code `1011`.
- One actor task per live mux.
- One agent subprocess per live mux.
- Subscriber detach when the WebSocket closes.
- TTL shutdown after the last subscriber leaves.
- JSON-RPC parsing at the envelope level.
- Subscriber request-id translation.
- Agent response id restoration.
- Response routing to the originating subscriber.
- Agent notification fanout.
- First-writer-wins fan-in for agent-initiated requests.
- Pending `session/request_permission` tracking.
- Subscriber `$/cancel_request` id translation.
- Agent `$/cancel_request` broadcast and pending-request cleanup.
- First successful `initialize` response caching.
- First successful `session/new` response caching.
- Successful `session/load` canonical session-id rebinding.
- In-memory broadcast replay.
- Replay metadata: sequence number, recorded timestamp, and opaque extension tag.
- Optional replay-store plumbing for library users.
- Safe default blocking for `fs/*` and `terminal/*` client-tool requests.
- Baseline proxy-local `session/attach`.
- Baseline proxy-local `session/detach`.
- Baseline `/debug/sessions`.
- Transient control-plane `session/list` through `/acp/sessions`.

## What It Does Not Do

`acp-spotter` intentionally does not:

- emit `rooms/*` frames;
- track Rooms rooms, turns, queues, controls, or segments;
- parse provider-specific `_meta`;
- parse provider stderr or logs;
- execute filesystem or terminal client tools;
- persist the upstream agent's conversation state;
- interpret model/tool/provider semantics;
- fabricate agent-owned `session/*` notifications;
- perform authentication or authorization;
- run a shell for `--agent-cmd`.

In acp-mux, the Rooms crate builds collaboration features as an extension on
top of this core; Spotter does not carry it. What Spotter adds is in
[SPEC.md](../../SPEC.md).

## HTTP And WebSocket Surface

### `GET /healthz`

Returns:

```text
ok
```

### `GET /acp`

Upgrades to a WebSocket subscriber.

Required query parameters:

| Query | Meaning |
|---|---|
| `mux` | Mux id. Must match `[A-Za-z0-9_-]{1,128}`. Subscribers with the same mux id share one agent subprocess. |
| `peer_id` | Subscriber id. Must be unique within the mux. |

Optional query parameters:

| Query | Meaning |
|---|---|
| `peer_name` | Human-readable subscriber name stored in snapshots and attach roster. |
| `role` | Caller-provided role string stored in snapshots. |
| `replay=skip` | Suppresses legacy transport replay on WebSocket attach. |

Example:

```text
ws://127.0.0.1:8765/acp?mux=work&peer_id=desktop&peer_name=Desktop
```

Frames are text JSON-RPC. Binary frames are accepted if they contain UTF-8
JSON-RPC bytes.

### `GET /acp/sessions?cwd=<optional>`

Runs a transient control-plane query:

1. Spawns a fresh `--agent-cmd`.
2. Sends `initialize`.
3. Sends `session/list`, forwarding `cwd` when present.
4. Returns the agent's `result` JSON.
5. Shuts the transient process down.

This does not create or attach to a live mux.

### `GET /debug/sessions`

Returns core snapshots:

```json
{
  "muxes": [
    {
      "muxId": "work",
      "subscribers": [],
      "pendingRequestCount": 0,
      "initializeCached": true,
      "cachedSessionId": "sess-123",
      "canonicalSessionId": "sess-123",
      "promptInFlight": null,
      "replayLogLen": 4
    }
  ],
  "muxCount": 1
}
```

Extensions can add fields to each mux snapshot through `MuxExtension`.

## Proxy-Local `session/attach`

`session/attach` is handled by the mux and is not forwarded to the agent.

Request:

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "method": "session/attach",
  "params": {
    "sessionId": "sess-123",
    "clientId": "desktop",
    "historyPolicy": "full"
  }
}
```

Core response:

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "result": {
    "sessionId": "sess-123",
    "clientId": "desktop",
    "connectedClients": [
      { "clientId": "desktop", "name": "Desktop" }
    ],
    "historyPolicy": "full",
    "history": [
      {
        "method": "session/update",
        "params": {
          "sessionId": "sess-123",
          "update": { "kind": "agent_message_chunk" }
        }
      }
    ]
  }
}
```

Supported `historyPolicy` values:

| Policy | Core behavior |
|---|---|
| `full` | All broadcast replay frames as `HistoryEntry` values. |
| `full_lineage` | Same as `full` in core. Rooms gives this a segment-aware meaning. |
| `pending_only` | Unresolved permission requests only. |
| `none` | No history. |
| `after_message` | Accepted, currently falls back to `full`. |

If `params.sessionId` is set and does not match the mux's current canonical
session id or mux id, the mux returns JSON-RPC error `-32001`.

## Proxy-Local `session/detach`

`session/detach` is handled by the mux and is not forwarded to the agent.

Request:

```json
{
  "jsonrpc": "2.0",
  "id": 2,
  "method": "session/detach",
  "params": { "sessionId": "sess-123" }
}
```

Response:

```json
{
  "jsonrpc": "2.0",
  "id": 2,
  "result": {
    "sessionId": "sess-123",
    "status": "detached"
  }
}
```

After sending the response, the mux removes that subscriber from the live mux.

## Replay

The core replay log contains only broadcast-tier frames:

- agent notifications;
- agent `$/cancel_request` notifications;
- mux/extension broadcasts sent through the core broadcast path.

It does not contain per-subscriber agent responses. A late subscriber does not
receive another subscriber's old request response.

Each replay entry carries:

- raw frame bytes;
- `recorded_at`;
- monotonic `seq`;
- opaque `ext_tag`.

The core does not interpret `ext_tag`. Rooms uses it as a segment id.

`--replay-turns` controls the in-memory replay log:

| Value | Behavior |
|---|---|
| `unbounded` | Keep all broadcast frames in memory. |
| `0` | Disable replay. |
| `N > 0` | Accepted and currently treated as unbounded with a warning. |

The core library has replay-store types and registry plumbing, but the
standalone `acp-spotter` binary does not currently expose a `--replay-store` flag.
(acp-mux's `rooms` binary exposed it; Spotter's journal, in [SPEC.md](../../SPEC.md),
takes its place.)

## Request Routing

Subscriber requests are forwarded like this:

1. Parse the JSON-RPC request.
2. Allocate the next mux-local numeric id.
3. Store `{ mux_id -> peer_id, original_id, handshake }`.
4. Replace the request id with the mux id.
5. Forward the request to the agent subprocess.
6. When the agent response arrives, restore the original id.
7. Send the response only to `peer_id`.

Notifications have no id and are broadcast to all subscribers.

## Handshake Caching

The mux caches successful handshakes so late subscribers do not accidentally
create duplicate upstream sessions.

Cached:

- first successful `initialize` result;
- first successful `session/new` result;
- successful `session/load` result, which also updates the canonical session id.

When a later subscriber sends `initialize` or `session/new`, the mux can answer
from cache without forwarding to the agent.

## What The Agent May Send (Spotter, SPT-12)

Every line the agent writes is parsed strictly before anything reaches a client:
a JSON-RPC 2.0 object, and a request's `id` an integer or a string. Only these
are forwarded, as Spotter's own serialization of what it parsed, never the
agent's bytes:

- `session/update` notifications for the mux's session (an update naming
  another session is dropped, not followed);
- the agent's `$/cancel_request` for one of its own requests;
- `session/request_permission` requests;
- responses to the requests the mux sent.

Anything else is never sent to a client and never replayed. Other agent
requests are answered `-32601` (method not routed) by the mux. A refused line
is logged by its length and reason only. See SPEC.md R-SPT-12.

## Masking (Spotter, SPT-5)

Everything the agent sends is masked before any client or the replay sees it
(SPEC.md R-SPT-14). The list: the configuration's `masking.literals`, the values
of the launch's secret-named environment variables (`*_KEY`, `*_TOKEN`,
`*_SECRET`, `*_PASSWORD`, `*_PAT`, `PGPASSWORD`, and names given with
`--mask-env`), each literal's base64 and URL-encoded forms, bearer tokens by
the configuration's `masking.bearer_prefixes`, and private-key blocks. A match
becomes `***`; ids (`sessionId`, `toolCallId`, `messageId`, `optionId`) are never
masked. Message and thought chunks are masked as one stream per session, so a
secret split across chunks is caught; a few bytes are held back and released
within 250 ms. Masking catches accidents, not an agent that means to leak: it
can encode a value first (R-SPT-15). Spawn mode masks nothing, as acp-mux.

## The Journal (Spotter, SPT-6)

In launcher mode every message in and out of the agent is recorded once, with
its author, in the configuration's `journal_dir` (SPEC.md §7): one JSON record
per line, hash-chained from the run's mux id and nonce, in create-only 16 MiB
segments. The agent's output is recorded masked; inputs are masked as they are
written. A host follows it while the session runs, and verifies it:

```sh
acp-spotter follow --dir /var/lib/acp-spotter/journal            # streams records until spotter.end
acp-spotter follow --dir … --from 1207 --expect <hash of record 1206>   # resume after a drop
acp-spotter journal-verify --dir … --h0 <h_0 the host computed>  # check a whole journal
```

`follow` verifies every record as it streams, and exits non-zero, writing
nothing more, on a record that does not chain or when the server is gone
without `spotter.end`. The host should recompute the chain itself rather than
trust the follower (`acp_spotter::journal::h0` and `check_line`). A journal that
cannot be written, or reaches its cap, ends the session: it does not go on
unrecorded (R-SPT-19).

## Agent-Initiated Requests

When the agent sends a JSON-RPC request to clients:

1. The mux records the request id as in flight.
2. The mux broadcasts the request, re-serialized, to all subscribers.
3. The first subscriber response for that id is forwarded to the agent.
4. Later duplicate responses for that id are dropped.

`session/request_permission` requests are also tracked in `pending_permissions`.
They can be returned from `session/attach` with `historyPolicy: "pending_only"`.

## Safety Defaults

ACP agents may ask clients to perform local side effects with methods such as
`fs/*` and `terminal/*`. Broadcasting those requests to multiple clients can
duplicate side effects or run an action on the wrong machine.

So the core defaults are fail-closed:

- `initialize.params.clientCapabilities.fs` is stripped before forwarding.
- `initialize.params.clientCapabilities.terminal` is stripped before forwarding.
- Runtime `fs/*` and `terminal/*` agent requests are answered with JSON-RPC
  error `-32601` (method not routed), as every agent request Spotter does not
  route is.
- Blocked client-tool requests are not broadcast and are not replayed.

`--unsafe-debug-client-tool-broadcast` disables that protection and broadcasts
those requests. Use it only for diagnostics; Spotter's launcher mode will refuse
it (SPEC.md R-SPT-26).

## Launcher Mode (Spotter, SPT-3)

`acp-spotter serve --config <file>` serves one session whose agent the server
never starts: a launcher, running as the agent's user, starts it with two
connections to the server's local socket as its stdio (SPEC.md R-SPT-1,
R-SPT-4). The configuration is one TOML file (R-SPT-26); the server refuses to
start, before it listens, on a configuration it cannot trust: wrong ownership
or mode, a bad nonce or mux id, a short masking literal, a journal directory
that already holds a segment, and, with `boundary = true`, an agent running as
root or as the server, or directories another user could write.

```toml
mode = "launcher"
mux_id = "leg-1"
nonce = "<64 hex digits, new for every run>"
issued_at = 1764583200          # Unix seconds
boundary = true                 # the server runs as a user of its own
agent_uid = 1001                # the only uid the local socket accepts
operator_uids = []              # besides root
runtime_dir = "/run/acp-spotter"
journal_dir = "/var/lib/acp-spotter/journal"
listen = "0.0.0.0:8765"
```

Then the operator opens the launch window and the agent's caller runs
`acp-spotter launch` in place of the agent:

```sh
# operator (root or an operator uid)
printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"_spotter/expect_launch"}' | socat - UNIX:/run/acp-spotter/operator.sock
# the agent's user, e.g. in a leg script
acp-spotter launch --socket /run/acp-spotter/local.sock --prompt-file brief.md -- claude-agent-acp
```

`launch` prints the first prompt's message text and exits with its status; its
keeper stays the agent's parent.

People join over the WebSocket with a signed join as their first frame
(SPEC.md R-SPT-9, built by SPT-4; the format is in
[docs/protocol.md](../../docs/protocol.md#people-joins-on-the-websocket)); the
configuration names the issuer's Ed25519 public keys:

```toml
[join_keys]
baton-2026 = "<base64url Ed25519 public key>"
```

A `view` person reads everything and sends nothing to the agent; a `steer`
person may prompt, cancel, answer permission requests and set the modes and
options the configuration lists (`steer_modes`, `steer_config_options`). The
whole table is SPEC.md R-SPT-32. In launcher mode the HTTP surface is exactly
`/acp` and `/healthz`, the only mux id served is the configured one, and
clients that attach before the launch are closed with 1013 (try again).
Spotter's own messages are in [docs/protocol.md](../../docs/protocol.md).

`acp_v2 = true` in the configuration lets a session use ACP v2, which is in
Preview, when its agent chooses it (SPEC.md R-SPT-25, built by SPT-11). Every
client of a v2 session must speak v2: Spotter translates nothing between
versions. It is off by default.

## CLI

```sh
acp-spotter \
  --agent-cmd 'cat' \
  --host 127.0.0.1 \
  --port 8765
```

Flags:

| Flag | Default | Meaning |
|---|---:|---|
| `--host` | `127.0.0.1` | HTTP/WebSocket bind address. |
| `--port` | `8765` | HTTP/WebSocket port. |
| `--agent-cmd` | none | Command and whitespace-split args used to spawn each mux's ACP agent. |
| `--mux-ttl-seconds` | `60` | Seconds to retain an empty mux before shutting down its agent. |
| `--replay-turns` | `unbounded` | In-memory replay policy. |
| `--unsafe-debug-client-tool-broadcast` | `false` | Broadcast delegated `fs/*` and `terminal/*` requests (diagnostics only). |
| `--log-level` | `info` | Logging level. `RUST_LOG` takes precedence. |

`--agent-cmd` is split on whitespace and is not run through a shell. Put
environment variables on the `acp-spotter` process itself.

## Library Extension Seam

The core exposes `MuxExtension` for higher-level protocols.

The extension receives hooks around:

- subscriber requests;
- outbound request translation;
- successful request forwarding;
- subscriber notifications;
- agent notifications;
- agent requests;
- agent responses;
- prompt settlement;
- agent-request resolution;
- canonical session-id changes;
- subscriber attach/detach;
- proxy-local `session/attach`;
- scheduled extension wakes;
- debug snapshots.

The extension can:

- inspect core state through `MuxCtx`;
- broadcast frames;
- send frames to one subscriber;
- write requests/notifications to the agent;
- submit a prompt through core id routing;
- set the opaque replay tag;
- schedule a wake-up message.

The default `NoopExtension` preserves pure core behavior.

## Run A Smoke Test

Using `cat` as an echo agent:

```sh
cargo run -p acp-spotter -- --agent-cmd 'cat'
```

Connect:

```text
ws://127.0.0.1:8765/acp?mux=echo&peer_id=a
```

Send:

```json
{"jsonrpc":"2.0","id":1,"method":"initialize"}
```

Because `cat` echoes stdin, the mux receives the same frame back as an agent
request/notification/response depending on the JSON-RPC shape. This is useful
for transport smoke tests, not for ACP semantic tests.

## Relationship To acp-mux

This crate is acp-mux's core crate, renamed. acp-mux's Rooms crate composed it
through `MuxExtension`; Spotter keeps the extension interface and drops Rooms.
