---
id: SPT-7
title: "SPT-7 — Prompts: one in flight, the rest queued, each echoed to the other clients with its author"
status: done
depends_on: [SPT-4, SPT-6]
description: Under ACP v1, hold a prompt sent while another is in flight and send it when that one settles, in arrival order, telling its author it is queued; echo every prompt to the session's other clients as a user_message_chunk naming its author; ignore clients' mcpServers and cwd.
updated: 2026-12-01
---

**Brief:** the owner, 2026-12-01 (in a Claude Code session): "I'd fork acp-mux as spotter ( with proper attribution, of course), add what we need, and release it. Under the same MIT license." and "Public is fine. acp-spotter Is a good name for disambiguating".

**Spec:** SPEC R-SPT-13, R-SPT-8 (the echo and `_spotter/input`).

**Depends on:** SPT-4, SPT-6.

### Why

With several people steering one agent, two prompts will collide, and the agent never echoes the prompts it receives, so without an echo the others cannot see what was asked.

### What to build

1. **The queue** (R-SPT-13): one prompt in flight, arrival order, `_spotter/queued`, 8 per author and 32 per session, withdrawal by `$/cancel_request`, drops on disconnect and drain.
2. **The echo** when a prompt is sent to the agent, as a `user_message_chunk` with `_meta.spotter.author`, and **`_spotter/input`** for cancels, mode and configuration changes and permission answers (R-SPT-8).

### Trust

- **A prompt's text** is a person's words: it is data to every client and to the journal, and reaches the agent without its author.

### Invariants

- Prompts reach the agent in arrival order, one at a time.

### Tests

Two clients prompting at once; a cancel while one is queued; the echo's author.

### Exit criteria

- [x] The tests pass; clippy and fmt clean; R-SPT-13 marked built.

## Status

_filed 2026-12-01._

_2026-12-01: done._
