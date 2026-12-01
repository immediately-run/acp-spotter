---
id: SPT-5
title: "SPT-5 — Masking before anything leaves: the streaming masker, with Baton's R-BTN-144 list"
status: done
prs: [https://github.com/immediately-run/acp-spotter/pull/6]
depends_on: [SPT-2, SPT-3]
description: Mask every string Spotter sends to a client, replays or journals, per session as one stream with a hold-back, using the configured literals, the secret-named variables of each launch's environment, and the bearer and PEM patterns, shared with Baton's R-BTN-144 through common fixtures.
assignee: Claude
updated: 2026-12-01
---

**Brief:** the owner, 2026-12-01 (in a Claude Code session): "I'd fork acp-mux as spotter ( with proper attribution, of course), add what we need, and release it. Under the same MIT license." and "Public is fine. acp-spotter Is a good name for disambiguating".

**Spec:** SPEC R-SPT-14, R-SPT-15; BATON_SPEC R-BTN-144 (the classes); baton `src/shared/mask.mjs` and Fieldhouse `sandbox/e2b/executor/mask.mjs` (the patterns).

**Depends on:** SPT-2, SPT-3.

### Why

acp-mux passes the agent's output through untouched, and its extension hooks can only read it. A shared session shows the agent's tool output to everyone who joins, and the journal keeps it.

### What to build

1. **A masking stage in the core**, after the agent and before fan-out, replay and the journal, that can change what passes (acp-mux's hooks cannot).
2. **The streaming masker**: per session text stream, the longest literal's length less one held back, matches replaced by `***`, literals under 8 bytes skipped; strings inside JSON masked as decoded text, so escaping hides nothing.
3. **The list**: configured literals; launch environments' values by name; bearer prefixes and PEM blocks by pattern, all from the configuration.
4. **Fixtures shared with Baton**: the same inputs and outputs Baton's masker is tested with, vendored with their source named.

### Trust

- **The configured list** holds secret values and is read only from Spotter's own mode-0600 configuration.

### Invariants

- Input toward the agent is never masked.
- No string reaches a client, replay or journal unmasked.

### Tests

A value split across three updates; a JSON-escaped value; a PEM block across updates; a short literal skipped; the shared fixtures.

### Exit criteria

- [x] The tests pass; clippy and fmt clean; R-SPT-14 marked built (partly: its journal notes and the masking of inputs in echoes wait for SPT-6 and SPT-7).

## Status

_filed 2026-12-01._

_2026-12-01: claimed by Claude._

_2026-12-01: built: src/mask.rs, the masking list (configured literals, the launch's secret-named values, base64 and URL-encoded forms, bearer prefixes, key blocks) and the masker, whole strings and per-session chunk streams with hold-back and release; applied in the actor before fan-out and replay, with a release timer in the mux loop. Baton's whole-string cases vendored as tests/fixtures/baton-mask.json, source named. Found and fixed on the way: a prompt's held text left after the prompt's response, so the launcher printed nothing; a response now releases every held stream first. Tests: unit (split secret, JSON escaping, encodings, ids, key block across chunks, bearer token at a chunk's end, release, Baton's fixtures) and end to end (a launch's secret and a configured literal masked in what the agent says)._
