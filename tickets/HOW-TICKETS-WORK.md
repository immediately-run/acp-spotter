# How tickets work

_Written by `baton repo init`; do not edit it here. `baton tickets check` reports a page
that differs from this release's text, and `baton repo init --force` writes it again._

A ticket is one `.mdx` file in `tickets/`, named after its id, whose frontmatter carries
an `id`. `baton repo sync` reads every file under that folder at any depth — done tickets sit
in `archive/` — and posts the tickets to Baton; the body is for people, and Baton never stores it.

## Frontmatter

| key | what Baton reads |
|---|---|
| `id` | the ticket’s id; the file is named after it |
| `title` | its title on the board |
| `status` | `available`, `in-progress`, `in-review` and `deprioritized` are live; `done` is done, in `archive/`; `deferred` and `superseded` are closed as withdrawn |
| `depends_on` | the tickets this one waits for: it is offered only once each is done — another repository’s by its qualified id `<repository>:<id>` |
| `order` | where it ranks on the board, lower first |
| `tags` | the tags Baton reads, below |
| `requires` | capability names a runner must hold to be offered the ticket |
| `repos` | the other repositories its work changes, as `owner/name` or a short name `.baton/baton.json` maps |
| `course` | the course it runs; `default_course` when it names none |
| `parent`, `not_before` | a child ticket’s parent, and the earliest time it may be offered |
| `project`, `prs`, `answer` | read by the courses and by this page, never posted |

Every other key is ignored, so a repository may carry its own.

## Ids

New tickets take `SPT-<n>` from Baton's sequence (`baton tickets new` asks for it,
unique across concurrent branches); with Baton unreachable, `baton tickets new` takes
the next free number across `tickets/` and `tickets/archive/` and says so.
No other id prefix is accepted in this repository.
`.baton/baton.json` sets `ticket_prefix`; changing them renames no ticket already filed.

## Tags Baton reads

- `EXPEDITE` — expedited: first in every claim’s order (BATON_SPEC §6, R-BTN-12).
- `OP` — `human-operator` in the ticket’s `requires`, so a runner must hold that capability to be offered it.

Another tag is the repository’s own ranking word; Baton reads it nowhere.

## The body’s header lines

- `**Depends on:**` names exactly the ticket’s `depends_on`, and nothing else — `none.` when
  there is nothing to wait for. It runs to the next blank line or `**Label:**` line, and a
  dependency written only in prose is one the cycle check cannot see. With `check.depends_line`
  on in `.baton/baton.json`, `baton tickets check` holds the line to the frontmatter.
- `**Used by:**` names the tickets that depend on this one: the reverse mention, kept by the
  ticket that adds the dependency, so a file says who waits on it without a search.
- A dependency on **another repository’s ticket** is `depends_on: [<repository>:<id>]` — as
  `baton:B-111` — named the same way on the `**Depends on:**` line: the ticket is offered
  once the target is done on its own board, and the repository must be one `.baton/baton.json`’s
  `repos` map names. `parent` stays inside this repository, and so does every unqualified id.
- `**Waits on:**` names work no dependency can carry — a spec, a decision — since every
  ticket-to-ticket wait is `depends_on`, local or qualified (`BATON_SPEC` §4).

## Projects

A ticket names a project — a page in the items folder’s projects/ folder whose frontmatter
says `kind: project` — when its work belongs with other tickets’ work. Choose or create the
project **before filing**: a session is the moment it is plain which tickets belong together,
and a project page written afterwards leaves the tickets it was meant to group ungrouped.
This repository’s default project is `acp-spotter`: `baton tickets new` writes it when `--project` names none.

## The commands

Each command is one commit pushed straight to the default branch, made in a throwaway worktree
at the freshly fetched head: your own branch and working tree are never touched. A push refused
because the branch moved is fetched again and retried on the new head.

```sh
baton tickets new --title "…" --project acp-spotter    # file a ticket, SPT-<n>, with the conventional body
baton tickets claim <id> [-i KEY]           # available → in-progress; asks Baton first — a ticket
                                           # past its course's start is taken over where Baton holds it
                                           # refuses one citing a rule amended since it was filed
                                           # (--rules-reread <ids>, once re-read)
baton tickets set <id> <status> [--pr URL] # any live status; --pr adds a pull request URL
baton tickets done <id> [--pr URL]         # done, moved to archive/
baton tickets check [--repo DIR]           # check the tickets without posting them
```

`claim` reads the ticket from Baton with the key `-i` names (else `BATON_KEY_FILE`) before it
writes: a ticket Baton holds past its course's start is continued there — the PRs are written
back and the position printed — never started over; only another live claim refuses, and an
unanswered read (Baton unreachable, no key) refuses rather than trust the frontmatter, unless
`--offline` claims on git's word alone.

A ticket filed by `new` carries `### Trust` (every new input it adds, who may write it, how it is
verified) and `### Invariants` (the rules it must not break, by id); with `check.sections_since`
set, `baton tickets check` fails a ticket filed on or after that day without them, or with either
still empty or the skeleton’s placeholder, and `new` refuses to file one unfilled — pass
`--trust` and `--invariants`, or a `--body-file` that fills both. A ticket is dated by the later
of its `_filed` Status line and its file’s first commit. With `check.sections_from_id` set (an
id, `B-176`), every ticket at or above that id must carry the `_filed` line `new` writes, so a
shallow clone such as CI’s judges it; one below it with no `_filed` line, or under another prefix,
is dated by its first commit, which a shallow clone cannot show, and is then listed, not judged.
A request ticket (`tags: [request]`) is not judged: its course’s legs write the tickets that
are, a child a leg files (`parent:`) included.

`baton tickets --help` lists every flag, the tags Baton reads and the `Requires:` clause a
description ends with.
