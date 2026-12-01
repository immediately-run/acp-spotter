---
id: SPT-12
title: "SPT-12 — The agent's output is an allowlist: strict JSON-RPC, and nothing else reaches a client"
status: done
prs: [https://github.com/immediately-run/acp-spotter/pull/3]
depends_on: [SPT-2]
description: Forward from the agent only strict JSON-RPC 2.0 messages of the allowed kinds (session/update for the session, session/request_permission, responses to the server's requests, configured _-notifications); journal everything else as a masked note and never send or replay it; answer other agent requests -32601.
assignee: Claude
updated: 2026-12-01
---

**Brief:** the owner, 2026-12-01 (in a Claude Code session): "I'd fork acp-mux as spotter ( with proper attribution, of course), add what we need, and release it. Under the same MIT license." Filed from SPT-2's review ([the record](../docs/review/2026-12-01-spt-2.md)).

**Spec:** SPEC R-SPT-12 (*From the agent, an allowlist*); review B1.

**Depends on:** SPT-2.

### Why

The review's most severe finding: agent output Spotter does not route by rule can still reach clients today. This ticket needs no other Spotter work and should land first.

### What to build

1. A strict parser for agent lines: an `id`, when present, an integer or a string; anything else is not a message.
2. The allowlist of R-SPT-12, applied before fan-out and replay.
3. Other agent requests answered `-32601` by the server.
4. Until the journal exists (SPT-6), a refused line is logged, never forwarded.

### Trust

- **Agent output is untrusted**: every line is parsed strictly before anything is decided about it.

### Invariants

- No byte the agent writes reaches a client unless it parsed as an allowed message.

### Tests

An agent line with a fractional id, a non-object line, a batch array, a client-tool request with each id form, an unknown `_` request, and a valid `session/update`: only the last reaches a client, and none is replayed.

### Exit criteria

- [x] The tests pass; clippy and fmt clean; R-SPT-12's allowlist marked built.

## Status

_filed 2026-12-01._

_2026-12-01: claimed by Claude._

_2026-12-01: built: agent lines parsed strictly (a request id an integer or a string), forwarded only as session/update for the session, $/cancel_request, session/request_permission or a response, re-serialized by the server; every other agent request answered -32601; refused lines logged by length and reason; an update for another session dropped, not followed. Also found and closed: forwarding the agent's raw bytes let duplicate keys show a client a different message than the server checked. Tests in src/mux/actor.rs; the main one fails against the old code (checked). Left to other tickets: configured _-notifications (SPT-3), the journal note (SPT-6)._
