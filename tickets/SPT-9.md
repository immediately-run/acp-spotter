---
id: SPT-9
title: "SPT-9 — Lifecycle: `drain` on the operator socket, and no idle timeout in the launcher mode"
status: done
depends_on: [SPT-3, SPT-4, SPT-6]
description: drain refuses new input, cancels prompts, closes agents' stdin, asks keepers to stop their agents and writes spotter.end within a bound; in the launcher mode no client leaving ever ends the session.
updated: 2026-12-01
---

**Brief:** the owner, 2026-12-01 (in a Claude Code session): "I'd fork acp-mux as spotter ( with proper attribution, of course), add what we need, and release it. Under the same MIT license." and "Public is fine. acp-spotter Is a good name for disambiguating".

**Spec:** SPEC R-SPT-23, R-SPT-24.

**Depends on:** SPT-3, SPT-4, SPT-6.

### Why

An embedding stops a session at a moment of its choosing (Baton: the leg's result) and must be able to read the journal to its end first.

### What to build

1. `drain` with its bound, R-SPT-23.
2. The idle TTL kept for the spawn mode only, R-SPT-24.

### Trust

- **`drain`** is accepted on the operator socket only.

### Invariants

- After `drain` returns, the journal ends with `spotter.end`.

### Tests

A drain with a prompt in flight and a stuck agent; the journal's last record; a launcher-mode session with no clients for longer than the TTL still running.

### Exit criteria

- [x] The tests pass; clippy and fmt clean; R-SPT-23 and 24 marked built.

## Status

_filed 2026-12-01._

_2026-12-01: done._
