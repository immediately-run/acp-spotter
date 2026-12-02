# Spotter (`acp-spotter`)

Spotter lets several people and clients share one live [Agent Client
Protocol](https://agentclientprotocol.com) (ACP) session: an agent harness such as
Claude Code, Codex, opencode or Gemini CLI, or a plain command-line tool wrapped as an
agent. One agent process, many clients. Every input is attributed to the person who
sent it, secrets are masked before anything fans out, and the whole session is
written to an ordered journal that a host can follow while the session runs.

A spotter watches someone work and steps in when needed. Watching is the default;
stepping in is a grant.

> **Status:** early. Spotter is a fork of
> [acp-mux](https://github.com/lsaether/acp-mux) by Logan Saether, whose core
> multiplexer it builds on. What Spotter adds is specified in [SPEC.md](SPEC.md) and
> tracked as tickets in [`tickets/`](tickets/). Until those land, the binary behaves
> like acp-mux's core under a new name.

## Credit

Spotter starts from acp-mux v0.1.3 (MIT, © 2026 Logan Saether): the JSON-RPC
routing, request-id translation, notification fan-out, replay, first-answer
handling of agent requests, the baseline `session/attach` and `session/detach`, and
the fail-closed blocking of `fs/*` and `terminal/*` requests are its work. The git
history keeps every upstream commit with its author. acp-mux's Rooms layer is not
part of Spotter (see [CHANGELOG.md](CHANGELOG.md)).

## What Spotter adds

See [SPEC.md](SPEC.md) for the rules and their status. In short:

- **Authenticated joins** (built, SPT-4). Who a client is comes from a verified join,
  never from what the client says about itself, and what it may send is a table by
  author and mode, deny by default.
- **Attribution by transport.** The runner, a person and a local process each arrive
  on their own transport, and the journal records which.
- **Masking before fan-out** (built, SPT-5). Secret values and patterns are masked as
  one stream per session, before any client, replay or journal sees them.
- **The journal** (built, SPT-6). An ordered, hash-chained record of every message in and out,
  in create-only segments, that a host follows with `acp-spotter follow` and resumes
  from any sequence number. Every record carries its time and its origin (SPT-18): the agent's
  stdout or stderr and the launch it belongs to, the launcher, the keeper's claims, a client
  (with who it was), or Spotter itself.
- **Attaching to an agent it did not start** (built, SPT-3: `acp-spotter serve
  --config` and `acp-spotter launch`; see the [crate README](crates/acp-spotter/README.md#launcher-mode-spotter-spt-3)
  and [docs/protocol.md](docs/protocol.md)). A launcher starts the agent with a
  connected socket as its stdio, so the agent stays in its caller's process tree
  and environment, and Spotter runs as an unprivileged user of its own.
- **Plain command-line tools** as sessions (built, SPT-8): `acp-spotter launch --plain [--pty]
  -- make test` streams a program's output to everyone watching, its exit settling the prompt.
- **Prompts that take turns** (built, SPT-7), each shown to everyone with its author; permission
  requests offered only to those who may answer (SPT-13); bounded queues and reads (SPT-14); a
  late joiner's replay read from the journal (SPT-17); `drain` (SPT-9); the operator as a client
  on its own socket (SPT-16).
- **A desktop bridge** (built, SPT-10): `acp-spotter connect <url> --token-command <cmd>` is a
  stdio ACP agent a desktop client runs locally; it joins the shared session with a join from the
  command (never logged or stored) and offers the server nothing on the person's machine (no
  `fs`, `terminal` or `elicitation`).

### Clients tested with the bridge

- **The official ACP TypeScript SDK's client** (`@agentclientprotocol/sdk` 2.12.0), driving
  `acp-spotter connect` as its agent: `initialize`, `session/new` (answered with the live
  session), a prompt and its streamed answer (`crates/acp-spotter/tests/clients/acp-sdk.mjs`, run
  by `tests/connect.rs` when `ACP_SDK_DIR` is set).
- **Desktop applications** (Zed, Mirador) are **not tested yet**: each answers `session/new`
  differently on attach (SPEC R-SPT-12), so each is to be tried and recorded here.

## Releases

Tagged releases (`v0.1.0`; `v0.1.0-rc.1` makes a pre-release) carry static Linux binaries for
x86_64 and aarch64, their SHA-256 sums, LICENSE and `THIRD-PARTY-NOTICES.html`, the licence of
every crate built into them (`.github/workflows/release.yml`, `about.toml`).

## Build and run

```sh
cargo build --release
cargo run -p acp-spotter -- --agent-cmd 'cat' --host 127.0.0.1 --port 8765
```

Connect a client to `ws://127.0.0.1:8765/acp?mux=demo&peer_id=desktop`. Every client
with the same `mux` id shares one agent process. The surface, the configuration file
for named agents and the core's exact behaviour are in the [crate
README](crates/acp-spotter/README.md). A copyable configuration is at
[`docs/examples/agents.toml`](docs/examples/agents.toml).

> **Spawn mode authenticates no client.** Run as above, like acp-mux, anyone who
> reaches the port can drive the agent, which runs code: bind it to `127.0.0.1`.
> Launcher mode (`acp-spotter serve --config`) requires a signed join of every
> person; see the [crate README](crates/acp-spotter/README.md#launcher-mode-spotter-spt-3).

## Tests

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

## License

MIT. See [LICENSE](LICENSE), which keeps acp-mux's copyright notice beside
Spotter's.
