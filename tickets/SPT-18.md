---
id: SPT-18
title: "SPT-18 — Every journal record names its origin: the process, the stream and the launch, beside its timestamp"
status: done
depends_on: []
description: "Add from to every journal record, derived from its kind and author: the agent with its stream and launch id, the keeper (claimed), the launcher, a client beside by, or the server itself; R-SPT-17 states it and that t is the server's receive time."
assignee: Claude
updated: 2026-12-01
---

**Brief:** the owner, 2026-12-01 (in a Claude Code session): "the logs shipped by the multiplexer need to include a timestamp and the origin of the message, not just the plain bytes written to standard error or standard out."

**Spec:** SPEC R-SPT-17 (the record).

**Depends on:** none.

### Why

Every journal record already carries `t` (when the server received it), `seq`, `k` (its kind), `s` (its session) and, for an input, `by` (who sent it). But a record of the agent's output has `by: null`, and its origin is only implied by its kind: which process wrote it, on which stream, under which launch is not stated. Nor are the server's own records, or the keeper's claims, marked as such.

### What to build

1. Every record carries `from`, derived by the journal from its kind and author so no caller can omit it: `agent` with `stream` (`stdout` or `stderr`) and the launch id for the agent's output; `keeper` (claimed, with the pid) for the keeper's reports; `launcher` for the launch; `client` beside `by` for a client's input; `spotter` for the server's own records.
2. R-SPT-17 states it, and that `t` is the server's receive time, UTC, to the millisecond.

### Trust

- **`from` is the server's own reading**, from the transport a message came on, never from what the message says; the keeper's `pid` is its claim and marked so.

### Invariants

- No record lacks `from`.

### Tests

Unit: every kind's `from`. End to end: the agent's stdout and stderr records carry their stream and the launch id.

### Exit criteria

- [x] The tests pass; clippy and fmt clean; R-SPT-17 amended.

## Status

_filed 2026-12-01._

_2026-12-01: claimed by Claude._

_2026-12-01: done._
