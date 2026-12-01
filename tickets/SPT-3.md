---
id: SPT-3
title: "SPT-3 — Attach to an agent a launcher started: the agent transport, the local socket, `launch` and `prompt`"
status: available
depends_on: [SPT-2]
description: "Spotter attaches to an agent a launcher started rather than spawning it: an agent-transport seam in place of acp-mux's spawned process, the local socket with peer-uid checks, `acp-spotter launch` (the keeper) and `acp-spotter prompt`, with observed and claimed facts kept apart."
---

**Brief:** the owner, 2026-12-01 (in a Claude Code session): "I'd fork acp-mux as spotter ( with proper attribution, of course), add what we need, and release it. Under the same MIT license." and "Public is fine. acp-spotter Is a good name for disambiguating".

**Spec:** SPEC R-SPT-1, R-SPT-4, R-SPT-5, R-SPT-6, R-SPT-7 (the local socket's row).

**Depends on:** SPT-2.

### Why

acp-mux spawns its agent (`crates/acp-spotter/src/agent/process.rs`). Spotter must attach to one its caller's process tree started, so the agent keeps the caller's environment and Spotter needs no privilege over it.

### What to build

1. **A transport seam**: the actor talks to an agent through a trait with two implementations, the spawned process (acp-mux's, kept for local use) and a launched one (three connections bound by a launch id).
2. **The local socket**, mode 0660, refusing a peer whose uid (`SO_PEERCRED`, tokio's `peer_cred()`) is not the configured agent uid; the peer's pid recorded.
3. **`acp-spotter launch`**: the keeper of R-SPT-4, its launch protocol, hellos, signal forwarding and exit report; a relay fallback between pipes and the connections, behind a flag.
4. **`acp-spotter prompt`**: R-SPT-6, its exit status mapped from the stop reason.
5. **Refusals**: a second leg agent; an unknown or bound launch id; a wrong uid.

### Trust

- **The keeper's claims** (argv, environment, pid, exit status) are recorded as claims; only masking reads the environment.

### Invariants

- The spawn mode behaves as acp-mux's.
- Spotter never spawns or signals a process in the launcher mode.

### Tests

A fake ACP agent launched through a real keeper: the session works end to end; the agent sees the launcher's environment (a variable the caller set reaches it); a hello for another launch is refused; a peer with the wrong uid is refused (where the test host allows two uids); killing the keeper gives `agent.eof` without `agent.exit`.

### Exit criteria

- [ ] The tests pass; `cargo clippy -- -D warnings` and `cargo fmt --check` clean.
- [ ] The crate README describes the launcher mode; R-SPT-1, 4, 5 and 6 marked built in SPEC.md.

## Status

_filed 2026-12-01._
