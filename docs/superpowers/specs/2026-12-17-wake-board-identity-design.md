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
`board: not read, identity conflict: <candidates>; start from the matching project, or correct AIB_NAME or the claudecat registration`.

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

## Post-review corrections (2026-12-17, live formats read from the cache and the client)

The first build was reviewed and tried live; these correct it. Where a correction quotes a
shape, the shape was read from the live cache or the live `aib pending --all-boards --json`
answer on 2026-12-17.

1. **Cells.** Cell 10 is a JSON object of env strings (`{"AIB_NAME":"..."}`, `{}` when
   none); the identity takes its `AIB_NAME`. Cell 17 is a JSON array of strings (`[]` when
   none). Cell 16 stays plain text. Undecodable is absent. A row's env, when set but not a
   usable name, is the one way a matched row can carry no usable names.
2. **The conflict order.** The project conflict is checked *before* a row is dropped for
   having no usable names: a foreign, nameless row still conflicts. Same-session rows
   without a window that resolve to different projects are a `Conflict` listing them all --
   not a fall-through to the tmux name -- whether or not this run's project is known. #30's
   unique-project rule in `project_candidates` is unchanged.
3. **The degraded `cort zonein` path** resolves the project id locally from the root
   (`session_project_ids`) whenever that works, so the foreign-project conflict still
   applies when only the database is missing. When the project truly is unknown, a matched
   row is still used, with basis `claudecat registration, project not checked`.
4. **`cort zonein` honours headless** (`CORT_WAKE_CLAIM=0` or an `sdk-*` entrypoint) on
   both the normal and the degraded path: no `aib`, `board: skipped`. A headless *compact*
   prints `board: skipped` for every harness; other headless sources stay silent.
5. **Git is resolved only for this host's rows of this tmux session** when computing the
   board identity, never for unrelated rows.
6. **Incomplete (`+`)** is: any board's null `receipt`, its `no_receipt: true`, its own
   `truncated: true`, a root `truncated: true`, a non-empty `failed` list, or exit 3 --
   every `exit_3` result is incomplete. The live answer also carries `name`, `reader`,
   `to` and per-board `no_receipt`/`truncated`, which the reader tolerates.
7. **No valid response, null counts.** With no complete read the counts in the JSON
   `board` object (`pending`, `to_you`) are null.
8. **`To:` parsing** skips an optional leading bare `Re #N` line before the headers; a
   reply `Re #1\nTo: …` is to-you mail, and `board_title` still reads `Re #1 <next line>`
   for it.
9. **Dedup is display-only**: the first `MAX_SEEDED_LINES` seed items (all of them for the
   uncapped `cort zonein`), the handoff section's items, and the holder's seed at its own
   cap -- never the unshown tail of a seed.
10. **The item match** requires the character before the board name to be absent or not one
    of `[A-Za-z0-9-_.@]` (`devops #42` does not name `ops`), never slices at a non-char
    boundary (multibyte board names), and still ends the id at a non-digit.
11. **An invalid host fallback makes no call**: outcome `no_name`, one line
    `board: not read, no usable board name; set AIB_NAME`.
12. The fake `aib` records one appended block per invocation, so a test asserts exactly one
    call, or zero where a call is prohibited.
