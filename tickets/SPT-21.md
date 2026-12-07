---
id: SPT-21
title: SPT-21 — A connection's replay is sent with its session answer, once
status: done
depends_on: []
description: In launcher mode, hold a connection's replay and live fan-out until its first session answer (session/new, load, resume or attach), and send the replay exactly once, so stock ACP clients see the history they would otherwise wipe or receive twice.
updated: 2026-12-07
assignee: Claude
prs: [https://github.com/immediately-run/acp-spotter/pull/27]
---

**Brief:** the owner, 2026-12-07, in a Claude Code session on the leg page's web client (Fieldhouse FLDH-83, which adopts ACP UI): asked to file and build the Spotter prerequisite that session found, "Please do both".

**Spec:** SPEC R-SPT-16 (a joining client's replay), R-SPT-12 (`session/new`, `load` and `resume` answered by the server; pending agent requests offered to a joiner), R-SPT-8 (the echo), R-SPT-29 (bounds).

**Depends on:** none.

### Why

A spike on 2026-12-07 (Spotter `cb665e6`, launcher mode, the mock agent) drove the server with the frames a stock ACP web client sends (ACP UI's: `initialize`, then `session/new`; to resume, `initialize`, then `session/load`). Two things go wrong for any stock client:

1. **The replay comes before the session.** As soon as the join verifies, the server sends the history (and any pending `session/request_permission`), before the client's `initialize` or `session/new` has been answered. A client knows no session yet and reasonably resets its transcript when `session/new` answers: ACP UI does exactly that, so a person who joins mid-leg sees an empty history. ACP's own order is a session answer, then that session's updates.
2. **`session/load` replays twice.** A connection gets the history once at join and again before the `session/load` answer.

Fieldhouse FLDH-83 (the leg page's steering client) depends on this; so does every desktop client behind `acp-spotter connect`.

### What to build

In launcher mode, a connection's replay (R-SPT-16: the session's updates, the echoes and `_spotter/input`s, and the agent requests still pending that the client may answer) is sent **once**, at its first session answer, and nothing from the session reaches the connection before it:

- the first `session/new`: the replay follows the answer;
- the first `session/resume`: the answer alone, then live, with no replay (ACP's resume does not replay history);
- the first `session/load`: the replay comes before the answer, as now, and the answer carries no history;
- `session/attach` (`_spotter/attach`) keeps its history policies, and counts as the first session answer;
- live fan-out (updates, echoes, `_spotter/*` notifications, agent requests) reaches a connection only once its replay is queued, so it sees each record once, in journal order, with no gap between replay and live;
- a later `session/new` or `load` on the same connection replays nothing again (`load` answers alone);
- the operator's connections on the operator socket follow the same rule.

Spawn mode is unchanged. Amend R-SPT-16 (and R-SPT-12's sentence on pending requests) to say when the replay is sent, and `docs/protocol.md`'s *A joining client's replay*.

### Trust

- Holding output until the session answer withholds nothing a client may see; it only orders it. Bounds stay R-SPT-29's: what waits for a connection's session answer counts against its queue.

### Invariants

- A connection receives no `session/update`, `_spotter/*` notification or agent request before its first session answer.
- Each record reaches a connection at most once.

### Tests

End to end in launcher mode: a client that joins mid-turn and logs every frame sees nothing before its `session/new` answer, then every earlier update exactly once, then the live ones without a gap or a duplicate; the same with `session/load` (history before the answer, once); a pending permission request offered only after the session answer; a second `session/new` replays nothing.

### Exit criteria

- [x] The tests above pass in `cargo test --workspace`.
- [x] R-SPT-16 and R-SPT-12 amended and marked; `docs/protocol.md` amended.
- [x] `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets -- -D warnings` pass.

## Status

_filed 2026-12-07._

_2026-12-07: claimed by Claude._

_2026-12-07: done, https://github.com/immediately-run/acp-spotter/pull/27._
