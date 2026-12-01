---
id: SPT-14
title: "SPT-14 — Bounds: queues, frames, lines and connections"
status: done
depends_on: [SPT-4]
description: "Bound every queue and read: per-client send queues (1024 frames or 16 MiB, then close 4429), client frames (1 MiB, 4413), agent lines (8 MiB, discarded with a note), and connections per transport (32 person, 16 local, 4 operator with one kept free)."
updated: 2026-12-01
---

**Brief:** the owner, 2026-12-01 (in a Claude Code session): "I'd fork acp-mux as spotter ( with proper attribution, of course), add what we need, and release it. Under the same MIT license." Filed from SPT-2's review ([the record](../docs/review/2026-12-01-spt-2.md)).

**Spec:** SPEC R-SPT-29; review B9.

**Depends on:** SPT-4.

### Why

acp-mux's queues and line reads are unbounded, so one slow viewer or one huge agent line can exhaust the server's memory and end the session for everyone.

### What to build

1. Bounded per-client channels; a slow client is closed, never waited on.
2. Frame and line limits.
3. Connection caps per transport, with the operator's reserved slot.

### Trust

- **Unauthenticated peers** count against the person cap only until their join is refused or verified.

### Invariants

- No queue in the server grows without bound.

### Tests

A client that never reads; a 2 GB agent line; 1000 connections holding their join window; the operator connecting while person slots are full.

### Exit criteria

- [x] The tests pass; clippy and fmt clean; R-SPT-29 marked built.

## Status

_filed 2026-12-01._

_2026-12-01: done._
