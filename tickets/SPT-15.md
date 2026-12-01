---
id: SPT-15
title: SPT-15 — Delegated sessions, designed on ACP v1's stable subagent sessions
status: deferred
depends_on: [SPT-2]
description: "Design delegation inside a leg (Baton proposal part 6) on ACP v1's subagent sessions, stable since 2026-11-20 (clientCapabilities.subagents): which children a launch may start, how they are journalled, who may watch them, and the proposal's 'a person may steer a child' against ACP's rule that a client may not prompt or load a child."
updated: 2026-12-01
---

**Brief:** the owner, 2026-12-01 (in a Claude Code session): "I'd fork acp-mux as spotter ( with proper attribution, of course), add what we need, and release it. Under the same MIT license." Filed from SPT-2's review ([the record](../docs/review/2026-12-01-spt-2.md)).

**Spec:** SPEC R-SPT-31; baton `spec/proposals/leg-sessions-acp.md` part 6; ACP v1 subagents.

**Depends on:** SPT-2.

### Why

Left out of 0.1 by the review (A2): one server holds one session today, and ACP's own subagent model differs from the proposal's.

### What to build

1. A design amendment to SPEC.md, reviewed as SPT-2 was.
2. Then the tickets that build it.

### Trust

- **A child's reach is the leg's**: nothing here may widen what the leg's agent can do.

### Invariants

- Until this lands, the server advertises no `subagents` capability.

### Tests

None: a design.

### Exit criteria

- [ ] The amendment merged after review.

## Status

_filed 2026-12-01._

_2026-12-01: deferred by SPT-2: delegation leaves 0.1 (SPEC R-SPT-31), awaiting the owner._
