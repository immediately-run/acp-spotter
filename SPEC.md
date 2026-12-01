# SPEC — Spotter (`acp-spotter`)

**Status:** draft for adversarial review, 2026-12-01. Each rule carries a status: `built`
(acp-mux's core does it today), `partly` or `planned`. Rules are numbered `R-SPT-n`, never
renumbered, amended in place. The design session this comes from is recorded in baton
`spec/proposals/leg-sessions-acp.md` (the proposal for Baton's legs) and in the working draft
it led to. Spotter is a fork of [acp-mux](https://github.com/lsaether/acp-mux) v0.1.3; what is
`built` here is acp-mux's work.

## 0. What Spotter is

Spotter puts one live ACP agent process behind a multiplexer that several clients share:
people in a browser or a desktop ACP client, an operator such as a CI runner, and processes
on the same machine. Toward the agent it is the only ACP client. Toward everyone else it is
an ACP agent exposing that one session.

It promises four things beyond routing:

1. **Who sent each input is known**, and comes from how the input arrived, never from what
   it says.
2. **Secrets are masked** before any client, replay or record sees the agent's output.
3. **The session is recorded** in an ordered journal that a host can follow live and resume
   after a drop.
4. **Spotter holds no more authority than it needs**: it starts no process, runs as its own
   user, and makes no network call.

Spotter is not an agent, not an ACP client UI, and not a sandbox. It does not make an agent
safe to run; it makes a session safe to share, within the limits §12 states.

## 1. Terms

- **Session**: one ACP session of one agent process. A **mux id** names one shared agent
  process and its sessions (acp-mux's `?mux=<id>`).
- **Client**: one connection to Spotter that speaks ACP as a client.
- **Author class**: `operator`, `person` or `local` (R-SPT-8). Every input carries one.
- **Join**: a signed token naming a person, a mux id and a mode (R-SPT-9).
- **Mode**: `view` (receive everything, send nothing) or `steer` (also prompt, cancel,
  change mode and answer permission requests).
- **Launcher**: `acp-spotter launch`, which starts an agent with Spotter holding its stdio
  (R-SPT-4). Its long-lived part is the **keeper**.
- **Journal**: Spotter's record of a mux id's traffic (§7). A **follower** reads it.
- **Embedding**: the system that runs Spotter and supplies its configuration, keys and
  follower, such as Fieldhouse's executor for Baton's legs (§11).

## 2. Process and privilege

- **R-SPT-1 (Spotter starts no process).** `planned` In the launcher mode (R-SPT-4) Spotter
  never spawns, signals or ptraces a process. It attaches to agents a launcher started. The
  spawn mode acp-mux has (`--agent`, `--agent-cmd`) stays for local use, where Spotter and
  the agent are one user's anyway, and an embedding that needs R-SPT-2's boundary never
  enables it.
- **R-SPT-2 (its own user).** `planned` Where an embedding asks for the boundary, Spotter runs
  as a user of its own (`spotter` below) that no agent runs as: no sudo, no capabilities, no
  setuid helpers. Its configuration, journal and operator socket belong to that user, at mode
  0600 or 0700. It sets itself non-dumpable at start (`prctl(PR_SET_DUMPABLE, 0)`). The agents
  run as another user (`agent` below).
- **R-SPT-3 (no network client).** `built` Spotter opens no outbound connection. It listens
  (R-SPT-7) and reads the files its configuration names.

## 3. The agent side

- **R-SPT-4 (the launcher).** `planned` `acp-spotter launch [--plain] --session-role <leg|child>
  -- <argv>` runs as the agent's user and:
  1. opens a control connection to the local socket (R-SPT-7) and sends `launch` with the
     argv, cwd, the names and values of its environment, and its role. Spotter answers with a
     launch id and the session's mux id, or refuses (a second leg agent; a child past the
     bounds; the peer's uid not the configured agent uid);
  2. opens two more connections, each starting with one hello line naming the launch id and
     its stream, `stdio` or `stderr`;
  3. starts the agent with the `stdio` connection as its stdin and stdout and the `stderr`
     connection as its stderr, then never reads or writes them;
  4. stays the agent's parent: it reports the pid, forwards `SIGINT` and `SIGTERM`, and
     reports the exit status on the control connection, then exits.

  A hello naming an unknown or already bound launch id closes that connection. Spotter runs
  `initialize` and `session/new` on the `stdio` connection and is from then on the agent's only
  client. Where a harness misbehaves with a socket as stdio, the keeper relays between pipes
  and the connections instead, still as the agent's user.
- **R-SPT-5 (observed and claimed).** `planned` What Spotter observes itself: every byte on
  the connections, every ACP message, and each connection's open and close. What a keeper
  tells it: argv, cwd, environment, pid and exit status. The journal keeps them apart
  (`agent.eof`, observed; `agent.exit`, claimed). The environment is used only to compute the
  masking list (R-SPT-14) and never recorded.
- **R-SPT-6 (the prompter).** `planned` `acp-spotter prompt <launch id>` sends one prompt on
  the local socket, streams the agent's message text to its stdout, and exits when that prompt
  is settled, mapping the outcome to an exit status (0 for `end_turn`). It is how a headless
  caller, such as a leg script's agent command, drives the session. The session outlives it.

## 4. Clients and joins

- **R-SPT-7 (three transports).** `partly` Spotter listens on:

  | Transport | Who may connect | Author class |
  |---|---|---|
  | The **operator socket**, a Unix socket at mode 0600, Spotter's user | a peer whose uid (`SO_PEERCRED`) is 0 or the configured operator uid | `operator` |
  | **WebSocket** (`/acp`, acp-mux's, `built`) with a join (R-SPT-9) | anyone who holds a valid join | `person`, with the join's subject |
  | The **local socket**, a Unix socket at mode 0660 shared with the agent's user's group | a peer whose uid is the configured agent uid | `local`, with the peer's pid |

  Today acp-mux has only the WebSocket, and it authenticates nobody.
- **R-SPT-8 (the author is the transport's).** `planned` An input's author is the author class
  and identity of the connection it arrived on, recorded by Spotter. An author an agent or a
  client writes into `_meta`, and a `user_message_chunk` an agent emits outside Spotter's own
  replay, are dropped. Prompts reach the agent without their author: who typed does not matter
  to the model. Spotter echoes each prompt to the session's other clients as a
  `user_message_chunk` whose `_meta.spotter.author` names the author.
- **R-SPT-9 (a join).** `planned` A join is a compact JWS (EdDSA) with claims `sub` (the
  person), `mux` (the mux id), `mode` (`view` or `steer`), `exp` (at most 15 minutes after
  `iat`), `iat` and `jti`. Spotter verifies it with the public keys its configuration names,
  checks `mux` is the connection's mux id and `exp` has not passed, and refuses a `jti` it has
  seen. It never calls the issuer. A WebSocket client sends its join as the first frame,
  `{"spotter/join": "<token>"}`, within 5 seconds of opening, before any ACP message; a join in
  the URL is refused, so none lands in a server log. A connection without a valid join is closed
  with no ACP answer. acp-mux's `peer_id` query becomes a display label, unique per mux id,
  never an identity.
- **R-SPT-10 (view and steer).** `planned` A `view` client receives every update, replay and
  permission request resolution, and every request it sends is refused (`-32601`, logged as a
  `note`). A `steer` client may also send `session/prompt`, `session/cancel`, mode changes and
  permission answers. An embedding may mark a mux id `view-only` (Baton's autonomous legs):
  then every person's input is refused whatever the join's mode, and the agent's permission
  requests are answered by the configured default.
- **R-SPT-11 (the bridge).** `planned` `acp-spotter connect <url> --token-command <cmd>` is a
  stdio ACP agent for desktop clients: it runs the command to obtain a join, connects, sends
  it, then relays stdio and the WebSocket. No token sits in the client's configuration.

## 5. Routing

- **R-SPT-12 (acp-mux's routing).** `built` Request ids are rewritten per client; a response
  goes only to the client that asked; notifications fan out to every client of the mux id;
  `initialize` and `session/new` answers are cached; a joining client gets a replay; an agent
  request is resolved by the first answer and the others see it resolved; `session/load`
  rebinds the canonical session id; `session/attach` and `session/detach` (ACP RFD #533) work
  proxy-locally; `fs/*` and `terminal/*` requests from the agent are refused, never passed to
  a client. Spotter keeps these and the crate README states them exactly.
- **R-SPT-13 (one prompt at a time, the rest queued).** `planned` Under ACP v1 one prompt is in
  flight per session; a prompt sent during one waits, in arrival order, and its author's client
  sees it queued. A client's `mcpServers` and `cwd` are ignored: they would run on the
  person's machine or name a path that is not the agent's.

## 6. Masking

- **R-SPT-14 (masking before anything leaves).** `planned` Every string Spotter sends to a
  client, replays or journals is masked first, per session text stream, as one stream across
  updates, holding back the longest literal's length less one byte so that a value split across
  updates is still caught. The list: the literal values the configuration names (the
  embedding's, at mode 0600), the values of variables in each launch's environment whose names
  end `_KEY`, `_TOKEN`, `_SECRET`, `_PASSWORD` or `_PAT`, or that the configuration names; and
  by pattern, the bearer prefixes and PEM private-key blocks the configuration names. A match
  becomes `***`. Literals under 8 bytes are not masked. Input toward the agent is never
  masked. This is BATON_SPEC R-BTN-144's list, so a Baton leg's output and its session are
  masked alike.
- **R-SPT-15 (masking's limit).** `planned` Masking catches accidents. It never stops an agent
  that means to leak, which can encode a value first. No rule here claims more.

## 7. The journal

- **R-SPT-16 (one journal per mux id, recorded once).** `planned` Spotter writes one journal
  per mux id, covering every session of it, delegated ones included, in one order. Each message
  is recorded once, at Spotter's edge: fan-out copies and replays are not recorded again. It
  supersedes acp-mux's replay store, and the replay a joining client gets is read from it.
- **R-SPT-17 (the record).** `planned` One JSON object per line, at most 1 MiB, string leaves
  cut past that and marked `"cut": <bytes>`:
  `{"v":1,"seq":n,"t":<RFC 3339>,"s":<session id or "-">,"k":<kind>,"by":<author or null>,"m":<message>,"h":<hex>}`.
  `seq` counts from 1 with no gaps. `t` orders records for a reader and binds nothing. Kinds:
  `spotter.start` (versions, the configuration's digest, the nonce), `spotter.end`, `launch`,
  `agent.stderr`, `agent.eof`, `agent.exit`, `acp.in`, `acp.out`, `conn.open`, `conn.close`,
  `perm.resolved`, `queue`, `note`. `by` is
  `{"class": "operator"|"person"|"local", "sub": …, "conn": n}` on every input.
- **R-SPT-18 (the chain).** `planned` `h = sha256(h_prev ‖ the line without "h")`, and
  `h_0 = sha256("acp-spotter/1" ‖ mux id ‖ nonce)`, the nonce the embedding's, from the
  configuration. The chain is no signature: it lets a follower refuse a history that does not
  continue the one it holds, and a reader check a stored segment record by record.
- **R-SPT-19 (segments).** `planned` Records append to `<journal dir>/<NNNNNN>.jsonl`, fsynced
  whenever a record settles a prompt or resolves a permission request. A segment rolls at 16
  MiB. The journal's total is capped (default 512 MiB); past it, `acp.out` records keep their
  kind and ids and lose their content, and one `note` says so.
- **R-SPT-20 (the follower).** `planned` `acp-spotter follow --from <seq> --expect <h>` writes
  records from `seq` on to its stdout, then follows new ones, and exits 0 after `spotter.end`.
  It exits non-zero, writing nothing, if the record before `seq` does not hash to `<h>`. It
  needs only read access to the journal directory. How its stdout reaches a host is the
  embedding's (§11).

## 8. Plain command-line tools

- **R-SPT-21 (the plain adapter, one-shot).** `planned` `acp-spotter launch --plain -- <argv>`
  presents a program that does not speak ACP as an ACP session. Spotter runs no `initialize`
  toward it and makes the session's updates from its bytes. The whole process is one prompt:
  the prompt's text, if any, goes to its stdin, which then closes. Stdout and stderr stream as
  `agent_message_chunk` with `_meta.spotter.stream` set to `stdout` or `stderr`, and its end
  settles the prompt with `end_turn` and `_meta.spotter.exit`. `session/cancel` closes stdin and
  asks the keeper for `SIGINT`, then `SIGTERM` after 5 seconds.
- **R-SPT-22 (terminal-sensitive tools).** `planned` With `--pty`, the keeper gives the program
  a pseudo-terminal and relays its master side over the `stdio` connection, as the program's
  user.
- Line-interactive tools (a prompt per line, confirmations as permission requests) and
  full-screen programs are out of scope for now.

## 9. Lifecycle

- **R-SPT-23 (drain).** `planned` `drain` on the operator socket refuses new input, cancels every
  prompt in flight, closes each agent's stdin, asks each keeper to stop its agent, and writes
  `spotter.end`, within a bound the operator passes (default 5 seconds). Spotter then exits.
  Ending what is still running after that is the embedding's: Spotter cannot signal it
  (R-SPT-1).
- **R-SPT-24 (no client holds the session).** `partly` A client leaving never stops the
  session. In the launcher mode the session ends only at `drain` or the agent's exit. Today
  acp-mux ends the agent a TTL after its last client leaves; that idle TTL is to apply to the
  spawn mode alone.

## 10. ACP versions

- **R-SPT-25 (v1 now, v2 behind a flag).** `partly` Spotter speaks ACP v1 (`built`, as acp-mux).
  ACP v2 (draft since 2026-07-20) is negotiated only behind a configuration flag until it
  stabilises, with v1 beside it, as the v2 announcement asks. Under v2 the prompt returns a
  message id rather than settling the turn, so R-SPT-13's queue gives way to the agent's own
  readiness, and delegated sessions are announced as v2 child sessions (`subagent_update`)
  rather than by Spotter's naming.

## 11. Embeddings

What an embedding supplies, and what Spotter assumes of it:

- **The configuration**, at mode 0600 for Spotter's user: the mux id, the nonce, the join
  public keys, the uids of the operator and the agent, the masking list, `view-only`, the
  delegation bounds and the caps.
- **The users** of R-SPT-2, where it wants the boundary.
- **The follower's path to the host.** In Fieldhouse, the executor runs `acp-spotter follow` as
  root through E2B's process interface and writes what it reads into the leg archive
  (FIELDHOUSE_SPEC R-FH-82), masking again on the host. Nothing in the sandbox connects out.
- **The join issuer.** In Baton, `leg.join` (BATON_SPEC R-BTN-113, proposed) mints a join for a
  person who may open the leg's session.
- **The stop.** Ending every process the session's agents left behind, after `drain`. In
  Fieldhouse, the executor kills every process of the agent's user as root.

## 12. Security properties, and what they do not cover

Holding, with an uncompromised Spotter:

- An input's author is its transport's: no client or agent can make an input appear to come
  from someone else (R-SPT-8).
- A `view` join and a `view-only` mux id send nothing to the agent (R-SPT-10).
- What a follower has read cannot be replaced: a resumed history that does not continue it is
  refused (R-SPT-18).
- No secret on the masking list reaches a client, replay or journal unencoded (R-SPT-14).

What a compromise of the agent's user can do: anything the agent can, and write any output as
the agent. It cannot write the journal, connect to the operator socket, or signal or ptrace
Spotter (R-SPT-2), so to do more it must first escalate to Spotter's user or root, which inside
a VM guest means a kernel exploit.

What a compromise of Spotter's user can do: rewrite the journal's unshipped tail, lift view
only on the joins it serves, and record inputs in the name of anyone who has joined. A follower
still holds what it read. An embedding that forwards people's connections through a host it
controls can witness each person's frames there and check the journal against them (an open
question, below).

## 13. Decisions and rejected alternatives

- **Fork acp-mux, not build from scratch** (2026-12-01). Its routing, id translation, replay,
  attach/detach and fail-closed client-tool blocking are what Spotter needs. Rejected: building
  in Go to the same design (more code for the same base); acp-multiplex (no licence).
- **Drop Rooms** (2026-12-01). Its `rooms/*` frames are an extension clients must speak, and
  ACP v2 moves queueing and steering into the protocol.
- **Attach to agents a launcher started; never be their parent** (2026-12-01). Rejected: Spotter
  as a root parent that spawns agents as another user. It would know argv and exit status for
  certain, but runs a privileged daemon over untrusted output, has to be handed the caller's
  environment, and takes agents out of their caller's process tree. Choosing what runs bounds
  nothing an agent's own shell cannot already start.
- **The host pulls the journal; nothing pushes** (2026-12-01). A follower the host starts needs
  no listening port, no network path out of a sandbox and no credential inside it.

## 14. Open questions

1. **Who sends a leg's first prompt** in Baton's embedding: the leg script through the prompter
   (`local`), as built today, or the executor (`operator`), as the Baton proposal has it.
2. **Native transcripts.** Whether the journal also carries the harness's own transcript files
   live, or the embedding keeps exporting them at the end.
3. **The host witness**: comparing each person's frames, recorded where a host forwards them,
   with the journal's attributed inputs, so a compromised Spotter cannot invent an input in a
   person's name. Request ids are rewritten, so the comparison is on method and params.
4. **Caps**: 1 MiB a record, 16 MiB a segment, 512 MiB a journal. An embedding's own cap per
   run.
5. **Which deterministic tools** matter first, and so whether line-interactive mode is needed
   early.
6. **Delegation** (baton proposal part 6) under v1, before v2's child sessions: Spotter's own
   `<id>.c<k>` naming, or v1 delegation deferred to v2.
7. **Upstream.** Which generic pieces to offer back to acp-mux: per-client authentication and
   the attach-to-a-launched-agent transport are on its own roadmap.

## Facts to check

- The ACP v1 and v2 message names and fields Spotter relies on, against the schema versions it
  pins.
- Each harness and adapter working with sockets, not pipes, as stdin and stdout; and the
  non-blocking flag shared between duplicated descriptors.
- `SO_PEERCRED` through tokio's `UnixStream::peer_cred()` on the targets Spotter releases for.
