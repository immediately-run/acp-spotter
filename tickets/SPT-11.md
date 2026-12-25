---
id: SPT-11
title: "SPT-11 — ACP v2 behind a flag: negotiation beside v1, the new prompt lifecycle, child sessions for delegation"
status: available
depends_on: [SPT-2, SPT-6, SPT-7]
tags: [later]
prs: [https://github.com/immediately-run/acp-spotter/pull/30]
description: "Negotiate ACP v2 only when the configuration allows it, with v1 beside it: v2's prompt lifecycle (a prompt returns a message id; the agent signals readiness) in place of the v1 queue, and delegated sessions announced as v2 child sessions."
---

**Brief:** the owner, 2026-12-01 (in a Claude Code session): "I'd fork acp-mux as spotter ( with proper attribution, of course), add what we need, and release it. Under the same MIT license." and "Public is fine. acp-spotter Is a good name for disambiguating".

**Spec:** SPEC R-SPT-25; ACP v2 draft (2026-07-20): prompt lifecycle, subagents, transports.

**Depends on:** SPT-2, SPT-6, SPT-7.

### Why

v2 is a draft that its maintainers ask implementers to gate behind version negotiation and a flag. It makes several clients observing one session easier, and its child sessions fit delegation inside a leg.

### What to build

1. Version negotiation with both versions.
2. The v2 prompt lifecycle through the multiplexer.
3. Child sessions passed through and journalled under their own session ids.

### Trust

- **Unknown `_`-prefixed variants** v2 allows are passed through, never interpreted.

### Invariants

- With the flag off, Spotter is a v1 multiplexer exactly.

### Tests

A v2 fake agent with a child session; a v1 client and a v2 client on one mux id, if v2 allows mixing; the flag off.

### Exit criteria

- [ ] The tests pass; clippy and fmt clean; R-SPT-25 marked built for v2.

## Status

_filed 2026-12-01._
