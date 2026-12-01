---
id: SPT-10
title: "SPT-10 — The desktop bridge: `acp-spotter connect`, a stdio agent that joins a shared session"
status: done
depends_on: [SPT-4]
description: "acp-spotter connect <url> --token-command <cmd> is what a desktop ACP client runs as its agent: it gets a join from the command, connects, sends it, and relays stdio and the WebSocket, so no token sits in the client's configuration."
updated: 2026-12-01
---

**Brief:** the owner, 2026-12-01 (in a Claude Code session): "I'd fork acp-mux as spotter ( with proper attribution, of course), add what we need, and release it. Under the same MIT license." and "Public is fine. acp-spotter Is a good name for disambiguating".

**Spec:** SPEC R-SPT-11.

**Depends on:** SPT-4.

### Why

Desktop ACP clients start their agent as a local process; this lets them join a shared session instead.

### What to build

1. `connect`, R-SPT-11.
2. Tested against at least one desktop client's attach behaviour, recorded in the README.

### Trust

- **The token command's output** is a secret: never logged, never written to disk.

### Invariants

- The bridge adds nothing to what its join allows.

### Tests

A bridge against a running Spotter with a valid and an expired join; the token never in the process's argv or log.

### Exit criteria

- [x] The tests pass; clippy and fmt clean; R-SPT-11 marked built; the client tested is named in the README.

## Status

_filed 2026-12-01._

_2026-12-01: done._
