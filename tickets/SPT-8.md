---
id: SPT-8
title: "SPT-8 — Plain command-line tools as ACP sessions: the one-shot adapter, and a pseudo-terminal for tools that need one"
status: done
depends_on: [SPT-3, SPT-5, SPT-6]
description: "acp-spotter launch --plain runs a program that does not speak ACP as one prompt: its stdin from the prompt, its stdout and stderr as message chunks, its exit settling the prompt, cancel as SIGINT then SIGTERM; --pty gives it a pseudo-terminal the keeper relays."
updated: 2026-12-01
---

**Brief:** the owner, 2026-12-01 (in a Claude Code session): "I'd fork acp-mux as spotter ( with proper attribution, of course), add what we need, and release it. Under the same MIT license." and "Public is fine. acp-spotter Is a good name for disambiguating".

**Spec:** SPEC R-SPT-21, R-SPT-22.

**Depends on:** SPT-3, SPT-5, SPT-6.

### Why

The owner wants Spotter to share deterministic command-line tools as well as agent harnesses, so several people can watch a long build or test run the same way they watch an agent.

### What to build

1. The plain adapter in the core, R-SPT-21.
2. `--pty` in the keeper, R-SPT-22, with a pseudo-terminal crate chosen and its licence checked.

### Trust

- **The tool's output** is masked and journalled like an agent's. Its records' `from.stream` is
  the tool's own stream, `stdout` or `stderr`, so a reader can tell them apart (SPEC R-SPT-17,
  SPT-18).

### Invariants

- A plain session is an ordinary session to clients: the same fan-out, replay, masking and journal.

### Tests

A tool that prints to both streams and exits non-zero; a cancelled long-running tool; a tool that buffers unless on a terminal, with and without `--pty`.

### Exit criteria

- [x] The tests pass; clippy and fmt clean; R-SPT-21 and 22 marked built.

## Status

_filed 2026-12-01._

_2026-12-01: owns SPEC §14 question 4 from SPT-2: which deterministic tools matter first, and so whether line-interactive mode is needed early; ask the owner before building beyond the one-shot adapter._

_2026-12-01: done._
