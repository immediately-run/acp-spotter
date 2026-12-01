---
id: SPT-4
title: "SPT-4 — Who a client is: the operator socket, joins on the WebSocket, view and steer, the author by transport"
status: done
prs: [https://github.com/immediately-run/acp-spotter/pull/5]
depends_on: [SPT-2, SPT-3]
description: "Authenticate every client: the operator socket by peer uid, the WebSocket by a signed join sent as the first frame, the local socket by uid; record each input's author from its transport; refuse a view client's inputs and every person's input on a view-only mux id."
assignee: Claude
updated: 2026-12-01
---

**Brief:** the owner, 2026-12-01 (in a Claude Code session): "I'd fork acp-mux as spotter ( with proper attribution, of course), add what we need, and release it. Under the same MIT license." and "Public is fine. acp-spotter Is a good name for disambiguating".

**Spec:** SPEC R-SPT-7, R-SPT-8 (authors and labels; the echo is SPT-7's), R-SPT-9, R-SPT-10, R-SPT-28, R-SPT-32.

**Depends on:** SPT-2, SPT-3.

### Why

acp-mux authenticates nobody: `peer_id` is whatever the client says, and anyone who reaches the port drives the agent. Every attribution and view-only promise in SPEC §12 rests on this ticket.

### What to build

1. **The operator socket** (group `spotter-ops`, 0660, uid 0 or a configured operator uid) and **the HTTP surface**: exactly `/acp` and `/healthz` in the launcher mode, the configured mux id only.
2. **Joins** (R-SPT-9): EdDSA by `kid` from configured keys, `aud` = the nonce, `iat` and clock checks, `jti` once, the 8 KiB first frame within 5 seconds, nothing sent before it verifies, closing at `exp`.
3. **Authors** (R-SPT-8): from the transport; `_meta.spotter` stripped everywhere; labels made by the server.
4. **The authority table** (R-SPT-32): every client message, by author and mode, forwarded rebuilt from allowlisted params, answered, refused or dropped; `view-only` (R-SPT-10).
5. **Errors and close codes** (R-SPT-28).

### Trust

- **A join** is the only thing that names a person; it is verified locally, never by calling its issuer.
- **Keys**: the configuration holds public keys only.

### Invariants

- No input reaches the agent from a connection that did not authenticate.
- A view client and a view-only mux id send nothing to the agent.

### Tests

Joins: valid, expired, wrong mux, replayed `jti`, bad signature, sent late, sent in the URL. Each mode's allowed and refused methods. A forged `_meta` author dropped. An operator socket refusing a wrong uid.

### Exit criteria

- [x] The tests pass; clippy and fmt clean.
- [x] The README's *Not for an untrusted network yet* warning replaced by how to configure joins; R-SPT-7 to 10 marked built (R-SPT-9 built; R-SPT-7, 8 and 10 partly: the operator's ACP connection is SPT-16, the echo SPT-7, the view-only permission default SPT-13).

## Status

_filed 2026-12-01._

_2026-12-01: claimed by Claude._

_2026-12-01: built: joins (src/join.rs: EdDSA by kid from configured keys only, aud = the run's nonce, iat and clock checks, jti once, 15-minute lifetime); the WebSocket's first-frame join in launcher mode, nothing sent before it verifies, server-made labels, 4401 and 4408 (src/server.rs); the authority table, deny by default, requests rebuilt from allowlisted params (src/authority.rs), applied in the actor to governed clients, with responses to no pending request dropped and _meta.spotter stripped both ways (src/mux/actor.rs). Tests: unit tests for the table, the verifier and the actor; end to end, joins refused (none, in the URL, replayed, forged, expired) and a view person refused where a steer person prompts. The operator's ACP connection filed as SPT-16._
