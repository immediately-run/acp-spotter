---
id: SPT-16
title: "SPT-16 — The operator socket as an ACP client: the operator prompts, cancels and answers as itself"
status: done
depends_on: [SPT-4]
description: A connection on the operator socket whose first message is an ACP request becomes a client of the session with authority operator, as R-SPT-32 allows; control connections stay as they are.
updated: 2026-12-01
---

**Brief:** split from SPT-4 while building it (2026-12-01): the authority table has an operator class, but the operator socket carries only Spotter's own control requests so far. The owner's standing instruction for Spotter: "continue working without asking for permission", notifying only of major architectural decisions or Fieldhouse integration questions.

**Spec:** SPEC R-SPT-7 (the operator socket's row), R-SPT-32 (the operator's column), R-SPT-27 (a connection's first message decides what it is).

**Depends on:** SPT-4.

### Why

An embedding's operator (Fieldhouse's executor, for Baton's legs) may need to prompt, cancel or answer a permission request on the session as itself, attributed `operator`, without minting itself a person's join. Today the operator socket answers only `_spotter/expect_launch` and `_spotter/close_launch`.

### What to build

1. A connection on the operator socket whose first message is an ACP request (not `_spotter/*`) is an ACP client of the session, with authority `operator`: it may do what R-SPT-32's operator column allows.
2. A control connection (first message `_spotter/*`) stays as it is.
3. The operator client is attached like a person's, with its own label (`operator#<n>`), and appears in the journal as `operator` once SPT-6 lands.

### Trust

- **The operator socket's uid check** (root or a configured operator uid) is the only authentication: an operator is whoever can open that socket.

### Invariants

- An operator connection never gets more than R-SPT-32's operator column.

### Tests

An operator client prompts and is answered; a person's view join cannot do the same; a peer with another uid is refused before its first byte is read.

### Exit criteria

- [x] The tests pass; clippy and fmt clean; R-SPT-7's operator row and R-SPT-32's operator column marked built.

## Status

_filed 2026-12-01._

_2026-12-01: done._
