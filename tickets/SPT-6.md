---
id: SPT-6
title: "SPT-6 — The journal and its follower: ordered, hash-chained, create-only segments, read with `acp-spotter follow`"
status: done
prs: [https://github.com/immediately-run/acp-spotter/pull/7]
depends_on: [SPT-2, SPT-3, SPT-5]
description: "Replace acp-mux's replay store with the journal: one per mux id, each message recorded once with its author, hash-chained from the embedding's nonce, in capped 16 MiB segments; replay served from it; `acp-spotter follow --from --expect` streams it and refuses a history that does not continue."
assignee: Claude
updated: 2026-12-01
---

**Brief:** the owner, 2026-12-01 (in a Claude Code session): "I'd fork acp-mux as spotter ( with proper attribution, of course), add what we need, and release it. Under the same MIT license." and "Public is fine. acp-spotter Is a good name for disambiguating".

**Spec:** SPEC R-SPT-16 to R-SPT-20; R-SPT-5 (the observed and claimed kinds).

**Depends on:** SPT-2, SPT-3, SPT-5.

### Why

This is what lets a host keep a session's transcript while the session runs, so a sandbox that dies early loses nothing already read, and every harness's transcript has one shape.

### What to build

1. **The writer**: R-SPT-17's record and kinds, R-SPT-18's chain, R-SPT-19's segments, fsync points and caps, after masking (SPT-5).
2. **Replay from the journal**, retiring the in-memory replay buffer and `replay_store`.
3. **`acp-spotter follow`**: R-SPT-20, including the `--expect` refusal and following across a segment roll.
4. **A reader's check**: a small command or library function that verifies a stored journal's chain.

### Trust

- **The journal** is Spotter's user's alone (mode 0700); a follower needs read access only.

### Invariants

- `seq` has no gaps; a message is recorded once; `h` chains from `h_0`.

### Tests

Two clients and one agent, every kind recorded; a follower killed mid-segment and resumed loses and duplicates nothing; a rewritten earlier record refused at resume; a roll followed; the cap reached.

### Exit criteria

- [x] The tests pass; clippy and fmt clean; R-SPT-16 to 20 marked built (R-SPT-17 to 20 built; R-SPT-16 partly, its replay from the journal filed as SPT-17).

## Status

_filed 2026-12-01._

_2026-12-01: claimed by Claude._

_2026-12-01: built: src/journal.rs, the writer (records, the chain from the run's mux id and nonce, create-only 16 MiB segments under an flock, fsync on inputs and settlements, cuts with their digests, the cap and the stderr budget failing the session closed) and the readers (acp-spotter follow, verifying every record and stopping on another history or a writer gone without spotter.end; acp-spotter journal-verify). Every message to the agent passes send_to_agent and is recorded acp.in with its author; the agent's output is recorded acp.out after masking; the launch, the keeper's claims, connections, permission resolutions, stderr and the agent's end are recorded. Found and fixed on the way: the keeper could be told to stop before the launch's settled prompt reached it, so launch exited 1 after a good prompt; the stop now follows the launch client's own ordered close. The replay from the journal is filed as SPT-17._
