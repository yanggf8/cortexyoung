# Board mail in every wake, under a checked identity (#32, part 1)

Part 2 (accepted / in progress / done) waits for the accept contract in ccr-config#12. Until then
aib records only what was read, so this part never claims to know who took a dispatch.

## Evidence (2026-12-17, i51149R3050)

- With no `AIB_NAME`, `aib pending --to-me` falls back to the host name. NUC's dispatch #9727, sent
  `To: cortred`, was therefore never shown to the session working in tmux session `cortred`.
- The board is read on `compact` under the zonein gate only: not on startup, clear or resume.
- `fleet-sessions.json` stores cells as `{"type":"text","value":"..."}` / `{"type":"null"}`, while
  `project_candidates::cell_text` reads plain JSON scalars only. Every real row is dropped, so
  #30's claudecat basis has never matched outside tests, whose fixtures used plain scalars.
- IPv6 is routed but dead on this host and `aib` waits for it first: 15-25 s per call, against a
  4 s bound. A timeout is a normal outcome here and must read as unknown.

## 1. Cells

`cell_text` accepts both a plain scalar and a typed cell (`value` string or number; `type: "null"`
or a missing/null value is `None`). Both shapes are tested.

## 2. Identity

A new module `rust/src/board_identity.rs` with a pure resolver over plain inputs:
`AIB_NAME`, tmux target, host, this run's project id, and the cache rows of this host (session,
window, project id if its dir resolves, env, group, aliases: cells 1, 2, 3, 10, 16, 17).

A row's names are its env `AIB_NAME` when set, else session, group, aliases in that order,
deduplicated -- claudecat's `exported_aib_name`. A valid name is 1-64 of `[A-Za-z0-9-_.@]`; invalid
ones are dropped. Row matching is #30's: exact session+window first, else same-session rows with no
window; a named window is never a wildcard. The first name is the reader.

| # | Condition | Result |
|---|---|---|
| 1 | matched row's dir resolves to another project | `Conflict` |
| 2 | matched rows give more than one distinct name list | `Conflict` |
| 3 | `AIB_NAME` set, matched row, and their first names differ | `Conflict` |
| 4 | `AIB_NAME` set | its names, basis `AIB_NAME` |
| 5 | matched row of this project | its names, basis `claudecat registration` |
| 6 | no matched row, tmux session is a valid name | that name, basis `tmux session, not registered in claudecat` |
| 7 | otherwise | the host name, basis `host name only; mail to a session name is not seen` |

A matched row whose dir does not resolve to any project is not evidence of this project: it counts
as unregistered (row 6 or 4), never as a conflict. A missing, stale or undecodable cache is no rows.

`Conflict` makes no board call. It prints each candidate (name, source, project dir) and the fix:
`board: not read, identity conflict: <candidates>; restart with AIB_NAME=<name> or correct the claudecat registration`.

## 3. When and how

- `wake()` with `SideReads::Live` starts the board call for **every** source and harness, not only
  compact. Exception: a headless run (`headless`) never makes the call, so a dispatched worker cannot
  read its owner's mail: compact prints `board: skipped`, every other source prints nothing.
- The call is `aib pending --all-boards --to <names,comma> --reader <first> --json`, never a verb
  that marks mail read, accepts, or writes. The existing process group, `BoardSlot`, watchdog,
  output cap and `CORT_ZONEIN_BOARD_TIMEOUT_MS` bound are reused unchanged. Identity is resolved
  inside the board thread's budget (the tmux lookup costs up to 500 ms) and never delays the pipeline.
- `cort zonein`, including its degraded paths, uses the same identity.
- On compact under the zonein gate the board part stays where it is. Everywhere else a `board`
  section follows the seeded section, with the one-line segment as its degraded form.

## 4. What it prints

- At most 5 messages: those whose leading `To:` header names one of our names first, then
  broadcasts (`all`, `*`), newest first in each group. A message line gains its local `MM-DD HH:MM`
  and `[to you]` for the first group: `claude-code #9727 12-15 14:52 claude-code@nuc11i5 [to you] <title>`.
- A message already named as `<board> #<id>` or `<board>#<id>` in an active handoff, snap or seed
  item shown in this brief is not listed again; the total adds `, N already in the items above`.
  The id match ends at a non-digit. A bare `#id` never matches: it may be an issue number.
- Total: `board: 18 pending for cortred (4 to you; tmux session, not registered in claudecat)`,
  keeping the `(M new)` mark with a stamp and the `+` for an incomplete read.
- `+` is set by a null receipt (as today) or `truncated: true`. An incomplete read with nothing
  found prints `board: none found for <name>, older messages not checked`, never `0 pending`.
- After a successful read: `accepted or unfinished dispatches: unknown (aib keeps no accept record); read one: aib show <board> <id>`.
- On any failure the reason line adds the manual command:
  `board: unavailable (timeout); pending unknown, check: aib pending --all-boards --to cortred --reader cortred`.
- All board text passes `wake::clean`; names in commands are validated names only.
- `--json` gains an additive `board` object: `names`, `basis`, `outcome`, `pending`, `to_you`,
  `incomplete`, and `conflict` candidates when there are any. The usage row carries
  `board_outcome`, `board_pending`, `board_new` for every source that made a call.

## 5. Tests

Pure: the identity table row by row; both cell shapes; ordering, dedup, `To:` parsing
(multi-name, case, BOM, stacked headers); zero with and without an incomplete read; every failure.
Process level, with a stub `aib` and stub `tmux` on `PATH` (use `cort::measure::host_name()`, never
`/proc`, so macOS runs them): startup, resume, clear and compact each call with the right `--to` and
`--reader`; a conflict spawns no `aib`; a headless startup or compact spawns none; a stalled `aib` still ends
inside the hook's limit with the unknown line; the stub records its arguments, and no run uses any
verb but `pending`. A bare-directory auto-read with a typed-cell cache resolves the project.

## Not in this part

Accept state, owners, escalation, any write to a board, and repairing `aib`'s IPv6 wait.
