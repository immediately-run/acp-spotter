# create-pr · run-tests — the deterministic gate before every review round

No agent runs this leg — no model, no session, nothing to instruct. Baton's own stub finds the
ticket's PR branch in the home repository (the course's branch pattern), fetches its head, and
runs the repository’s test command in a scratch worktree, bounded and non-interactive, once: the
script's exit is the gate's whole verdict. Green advances to the review round; red routes to
`fix` — never back to `implement` — and the marker names the failing script and its last lines,
so the log alone says what failed. The home checkout's own branch and working tree are never
touched. For npm commands, the leg links the checkout’s `node_modules` when present.

Set `test_command` in the repository’s pinned `.baton/baton.json` to an array of the
executable and its arguments. The runner passes each argument literally without a shell.
Use `"test_command": ["cargo", "test"]` for Rust or `"test_command": ["npm", "run", "test:unit"]`
for a TypeScript package with a `test:unit` script. Omitting the field keeps
`npm run <test_script>`, where the course’s `test_script` defaults to `test`.
An invalid array fails the leg before any verdict. Only npm commands use npm dependency setup.

What you will see of it:

- **the marker** — an empty commit on the PR branch, on the head it tested:
  `Baton-Tests: green` or `Baton-Tests: red`, `Baton-Tested: <the head>` and `Baton-Claim:
  <the claim>`, the red marker's body holding the script's last lines. It is a record, not the
  authority: the sync counts it only as the evidence Baton recorded for that claim's run, so a
  marker anyone else writes counts for nothing. A later push re-opens the gate, whatever the
  marker said.
- **the budget** — the gate may run 30 times (and `fix` 30 with it) while the review rounds
  stay at 3: the gate is deterministic and cheap, and spending retries there harms nothing the
  way a wasted review round does.
- **a PR in another repository** — the gate tests the home repository's one PR branch. A PR
  in a repository the ticket's `repos:` names is gated by that PR's own CI instead: every check
  on its head green passes, a red one routes to `fix`, and while they run the round waits on
  `ci`. With no PR branch at home, this leg runs nothing and makes no marker: it suspends, and
  the sync reads that CI. A ticket with PRs at home and elsewhere needs both green.
- **several PRs at home** — the gate cannot choose one: the ticket is listed under Needs you
  (`run-tests-unreachable`) instead of looping; the owner answers `skip` through Baton to waive
  the gate for that ticket.
- **no verdict** — a command that cannot start, or a kill the gate's own bound did not send, fails the
  leg without a marker; a timeout produces no marker. Excess output is red.

For custom logic beyond selecting the command, override the run function with
`npx baton repo init --course create-pr --override run-tests`.
