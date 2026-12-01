---
id: SPT-19
title: "SPT-19 — Verified against opencode acp: an end-to-end test with a pinned opencode and a local model stub, and its differences written down"
status: done
depends_on: []
description: "Fieldhouse moves opencode legs to Spotter first (the owner, 2026-12-01): test opencode acp through launch, masking, permissions, cancel and the journal against a pinned opencode and a local OpenAI-compatible stub, and write down where its ACP meets a Spotter rule."
updated: 2026-12-01
---

**Brief:** the owner, 2026-12-01 (in a Claude Code session), on which harness moves to Spotter first in Fieldhouse: "OpenCode first".

**Spec:** SPEC R-SPT-4 and R-SPT-6 (`launch`), R-SPT-12 (the agent's output an allowlist), R-SPT-13 (agent requests), R-SPT-14 (masking), R-SPT-17 (the record). Fieldhouse FLDH-82 waits on this.

**Depends on:** none.

### Why

Spotter's tests run against its mock agent. Fieldhouse's first legs under Spotter run `opencode acp`, whose ACP is its own reading of the protocol: which `initialize` capabilities it offers, how it streams, which requests it makes of the client (permissions, file reads, terminals), what `_meta` it writes, and how it ends. Each of those meets a Spotter rule that refuses or reshapes what does not fit, so a difference found on a leg would fail that leg.

### What to build

1. **A pinned opencode.** The version Fieldhouse's template carries, named in one place.
2. **A model it can reach in a test.** A small OpenAI-compatible server in the test, answering opencode's requests with canned completions (a text answer; a tool call that asks permission; a long stream with a configured literal split across chunks), and an opencode configuration that points at it, so the test needs no account and no network.
3. **An end-to-end test** (`tests/opencode.rs`, run when `OPENCODE_BIN` names the binary, skipped with a message otherwise): launch `opencode acp` through `acp-spotter launch` with a prompt; check the printed answer and the exit status; a joined steering client sees the stream, answers the permission request, and cancels a turn; the literal never appears whole in anything a client or the journal holds; every record of opencode's output is `acp.out` with `from.stream` `stdout`, and its stderr `agent.stderr`.
4. **What differs, written down.** Each place opencode's ACP meets a Spotter rule (a request Spotter answers itself, a `_meta` it strips, a capability it masks), in `docs/agents/opencode.md`, with the rule it meets; a difference that breaks a session becomes a ticket of its own.

### Trust

- **opencode is an agent like any other**: nothing in this ticket relaxes a rule for it.

### Invariants

- The test needs no network beyond loopback and no credential.

### Tests

The test of step 3; `cargo test --workspace` still passes without `OPENCODE_BIN`.

### Exit criteria

- [x] The test passes against the pinned opencode, its output quoted in the PR.
- [x] `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace` pass.
- [x] `docs/agents/opencode.md` lists every difference found.

## Status

_filed 2026-12-01._

_2026-12-01: done._
