---
id: SPT-20
title: SPT-20 — serve fails before it listens without ending the journal it started
status: available
depends_on: []
prs: [https://github.com/immediately-run/acp-spotter/pull/29]
description: When serve cannot bind its sockets or listener (a runtime_dir too long for a Unix socket path, a port taken) it exits after writing spotter.start, leaving a journal with no spotter.end. Bind before the journal starts, end what was started, and refuse a too-long runtime_dir at configuration.
---

**Brief:** the owner, 2026-12-07 (in a Claude Code session), asked to file it: "yes, file the ticket". Found while checking the `v0.1.0-rc.2` release.

**Spec:** SPEC R-SPT-17 (the record: `spotter.start`, `spotter.end`), R-SPT-19 (failure), R-SPT-7 (the sockets).

**Depends on:** none.

### Why

Checking the release, `acp-spotter serve --config` exited 1 because its operator socket's path was longer than a Unix socket path may be (`SUN_LEN`, about 108 bytes). By then it had written `spotter.start`, so the journal was left with one record and no `spotter.end`: `journal-verify` said "1 records, chain intact, not ended". A host following it would wait for an end that never comes, and the server said why only on its log.

### What to build

1. **Bind before the journal starts.** Check that both socket paths fit `SUN_LEN`, and bind the operator and local sockets and the HTTP listener, before `spotter.start` is written. A server that cannot listen then writes no journal, and exits non-zero naming the path and the limit.
2. **Or end what was started.** Any failure after `spotter.start` writes a `note` with the reason and `spotter.end` before exiting, as far as the journal can still be written (R-SPT-19).
3. **Refuse too-long paths at configuration** (R-SPT-26): `runtime_dir` whose `operator.sock` or `local.sock` would exceed the limit is a configuration error, naming the field.

### Invariants

- A journal either ends with `spotter.end`, or its server is still running.

### Tests

A `runtime_dir` too long for a Unix socket is refused at configuration, with no journal written. A listener that cannot bind (the port taken) leaves either no journal or one that ends.

### Exit criteria

- [ ] The tests pass; clippy and fmt clean; R-SPT-26 names the path limit.

## Status

_filed 2026-12-07._
