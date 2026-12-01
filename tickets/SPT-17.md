---
id: SPT-17
title: SPT-17 — A joining client's replay is read from the journal; acp-mux's in-memory replay retires in launcher mode
status: done
depends_on: [SPT-6, SPT-14]
description: Serve a joining client's replay, and session/attach's history, from the journal in launcher mode, retiring acp-mux's unbounded in-memory replay buffer and replay store there.
updated: 2026-12-01
---

**Brief:** split from SPT-6 while building it (2026-12-01): the journal is written and followed, but a joining client's replay still comes from acp-mux's in-memory buffer. The owner's standing instruction for Spotter: "continue working without asking for permission", notifying only of major architectural decisions or Fieldhouse integration questions.

**Spec:** SPEC R-SPT-16 (*A joining client's replay is read from it … It replaces acp-mux's replay store and in-memory replay buffer*), R-SPT-29 (bounds).

**Depends on:** SPT-6, SPT-14.

### Why

acp-mux keeps every broadcast frame in memory for replay, unbounded, beside the journal that now holds the same messages. Two copies can disagree, and the in-memory one grows without limit (review B9).

### What to build

1. In launcher mode, a joining client's replay is read from the journal: the session's `acp.out` notifications, the echoes and `_spotter/input`s (SPT-7), and the agent requests still pending that the client may answer, in journal order, cuts included.
2. acp-mux's in-memory replay buffer and `replay_store` are retired in launcher mode; spawn mode keeps them.
3. `session/attach`'s history policies (`full`, `pending_only`, `none`) read the same source.

### Trust

- **The journal** is the server's own file; reading it back for a replay trusts nothing a client sent.

### Invariants

- A late joiner sees what an early one saw, masked, in the same order.

### Tests

A client joining after a turn sees the turn; one joining mid-turn sees the start and then live updates without a gap or a duplicate; a pending permission request is replayed only to a client that may answer it.

### Exit criteria

- [x] The tests pass; clippy and fmt clean; R-SPT-16 marked built.

## Status

_filed 2026-12-01._

_2026-12-01: done._
