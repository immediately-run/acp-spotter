---
id: SPT-3
title: "SPT-3 — Attach to an agent a launcher started: the configuration, the agent transport, the local socket and `launch`"
status: done
prs: [https://github.com/immediately-run/acp-spotter/pull/4]
depends_on: [SPT-2]
description: "Spotter attaches to an agent a launcher started rather than spawning it: an agent-transport seam in place of acp-mux's spawned process, the local socket with peer-uid checks, `acp-spotter launch` (the keeper) and `acp-spotter prompt`, with observed and claimed facts kept apart."
assignee: Claude
updated: 2026-12-01
---

**Brief:** the owner, 2026-12-01 (in a Claude Code session): "I'd fork acp-mux as spotter ( with proper attribution, of course), add what we need, and release it. Under the same MIT license." and "Public is fine. acp-spotter Is a good name for disambiguating".

**Spec:** SPEC R-SPT-1, R-SPT-4, R-SPT-5, R-SPT-6 (the exit table), R-SPT-26, R-SPT-27, R-SPT-30, R-SPT-31; R-SPT-7 (the local socket's row).

**Depends on:** SPT-2.

### Why

acp-mux spawns its agent (`crates/acp-spotter/src/agent/process.rs`). Spotter must attach to one its caller's process tree started, so the agent keeps the caller's environment and Spotter needs no privilege over it.

### What to build

1. **The configuration** (R-SPT-26): the TOML file, its checks, and every refusal before listening.
2. **A transport seam**: the actor talks to the agent through a trait with two implementations, acp-mux's spawned process (local use) and a launched one (three connections bound by a launch id).
3. **The local socket** and **Spotter's own messages** (R-SPT-27), with `docs/protocol.md` listing each `_spotter/*` method's params; peer uid and pid from `SO_PEERCRED`.
4. **`acp-spotter launch`** (R-SPT-4): random launch ids, the operator's launch window, hellos from the launcher's pid within 5 seconds, the keeper as the agent's parent, the first prompt carried by the launch and its text streamed back, R-SPT-6's exit table. `acp-spotter prompt` is withdrawn from 0.1.
5. **The server's own `initialize`** toward the agent, and its answer to clients' (R-SPT-30).
6. **One session** (R-SPT-31): the configured mux id, one launch.

### Trust

- **The keeper's claims** (argv, environment, pid, exit status) are recorded as claims; only masking reads the environment.

### Invariants

- The spawn mode behaves as acp-mux's.
- Spotter never spawns or signals a process in the launcher mode.

### Tests

A fake ACP agent launched through a real keeper: the session works end to end; the agent sees the launcher's environment (a variable the caller set reaches it); a hello for another launch is refused; a peer with the wrong uid is refused (where the test host allows two uids); killing the keeper closes the agent's connections and the server sees it (the journal's `agent.eof` is SPT-6's test); a launch outside the operator's window, a hello from another pid and a late hello are refused.

### Exit criteria

- [x] The tests pass; `cargo clippy -- -D warnings` and `cargo fmt --check` clean.
- [x] The crate README describes the launcher mode; R-SPT-1, 4, 5 and 6 marked built in SPEC.md (R-SPT-4 except `--plain`/`--pty`, SPT-8; R-SPT-5 partly, its journal kinds SPT-6).

## Status

_filed 2026-12-01._

_2026-12-01: claimed by Claude._

_2026-12-01: built: the configuration and its refusals (src/config.rs); the agent connection, spawned or launched (src/agent/process.rs); launcher mode's server, sockets, launch window, hellos bound by pid within 5 s, the server's own initialize, session/new and first prompt, one mux id, HTTP surface /acp and /healthz (src/launcher.rs, src/mux/registry.rs, src/server.rs); acp-spotter launch, foreground and keeper (src/launch.rs); _spotter/* messages (src/wire.rs, docs/protocol.md). 9 end-to-end tests (tests/launcher.rs). Found and fixed on the way: the keeper held the caller's stdout open, so $(acp-spotter launch …) waited for the agent's whole life; the mock agent used a pre-ACP update field. Spec amended: R-SPT-26's uid refusals apply under the boundary only._
