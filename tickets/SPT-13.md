---
id: SPT-13
title: "SPT-13 — Agent requests and session methods: offered by the table, resolved for all, cancelled with the turn; `session/new`, `load` and `resume` answered by the server"
status: done
depends_on: [SPT-4, SPT-6]
description: Offer the agent's permission requests to steer persons and the operator only, resolve them by the first eligible answer and tell the others, answer pending ones cancelled when a cancel is forwarded, apply the no-one-eligible wait and default, and answer clients' session/new, session/load and session/resume from the server's state and the journal, never forwarding them.
updated: 2026-12-01
---

**Brief:** the owner, 2026-12-01 (in a Claude Code session): "I'd fork acp-mux as spotter ( with proper attribution, of course), add what we need, and release it. Under the same MIT license." Filed from SPT-2's review ([the record](../docs/review/2026-12-01-spt-2.md)).

**Spec:** SPEC R-SPT-12 (agent requests, session methods, `_spotter/attach`), R-SPT-32 (who is offered what), R-SPT-16 (replay).

**Depends on:** SPT-4, SPT-6.

### Why

One agent session is shared: a forwarded `session/load` replays the whole history to everyone, and a permission answer is an act of authority that must come from someone the table allows.

### What to build

1. Offering and resolving agent requests, `_spotter/request_resolved`, the cancel duty, `permission_wait_s` and the default answer.
2. `session/new`, `session/load`, `session/resume` answered locally, with the replay read from the journal.
3. `session/attach` and `session/detach` as aliases of `_spotter/attach` and `_spotter/detach`; `after_message` refused.

### Trust

- **A permission answer** is accepted only from a client it was offered to, while pending.

### Invariants

- The agent receives at most one answer per request.

### Tests

Two steer clients answering at once; a view client answering; a cancel with a pending request; nobody eligible connected; a client's `session/load`.

### Exit criteria

- [x] The tests pass; clippy and fmt clean; the rules marked built.

## Status

_filed 2026-12-01._

_2026-12-01: owns SPEC §14 question 1 from SPT-2: permission_wait_s defaults to 600 and the default answer to reject; the owner may change them in this ticket's review._

_2026-12-01: done._
