# cort zoneout / zonein: compact keeps the session (agent note, during-compact report, liveness)

Source: GitHub yanggf8/cortexyoung #21 (NUC, aib claude-code #8372, 2026-12-10). Builds on
`2026-12-10-wake-compact-defaults-design.md` (#19; its §13 governs there) and
`2026-12-09-cort-wake-design.md` (#13). Integrator: cortgpu (i514400RTX4060Ti), 2026-12-10. Design
questions: #8373 (§10 records the answers).

**Revision 5.** Revision 4's review: concern from both, no block. Contradictions fixed in place, the rest ruled
in §12; no further spec review.

**Revision 4.** Revision 3's review (Hydrogen block, Ember concern) found decisions still left to the implementer:
exit codes, the write order without a local file, the note on a failed path, the empty-case matrix, the board kill
race. §11's third table maps each finding.

**Revision 3.** Revision 2's review (Hydrogen block, Ember concern) left the structure standing and asked for
what an implementer would otherwise guess; §11's second table maps each finding. NUC confirmed R1-R3 (§9).

**Revision 2.** Both external reviews of revision 1 blocked it (Hydrogen and Ember, logs
`spec21-review.{agy.log,oremcode.jsonl}`). §11 maps every finding to the section that settles it. Three
revision-1 points change; NUC confirmed them (#8421, #8423; §9):
- the PreCompact subcommand keeps its name `hook-snap` (Q6 is withdrawn, §6);
- `--probe` is dropped from the note (§2.1);
- the reminders part of "during compact" is dropped (§4).
Revision 2 also takes in the aib naming rule (#8379, #8380, §4.2) and the #19 seed-scan defect found live on
2026-12-10 (i19-t6, §4.1).

**Revision 1.** NUC answered #8373 in #8375 (§10): every default holds, with two changes folded in (Q1's
copyable template, Q4's whole unread list).

## 0. The problem

#19 made compact work by default, but it does so through the handover machinery: PreCompact writes a
seed beside a zero-item snap, and the next brief prints it as if a new session were picking work up.
The user's model (2026-12-10) is different:

| | sleep / wake | zoneout / zonein |
|---|---|---|
| session id | ends; the next one is new | the same |
| role lease | released; the next session claims it | kept and only renewed |
| background work | ends with the session; handed over | keeps running; collected after compact |
| what is lost | the whole session | only the conversation text |

What a compact summary drops most often is the agent's own state: what it is doing, the next step,
what it promised the human, and who it is waiting for. The transcript cannot supply these. Only the agent
can, so the agent must be able to write them down at any time, and cort must put them back first.

## 1. Scope and non-goals

In scope:
- a verb, `cort zoneout`, that writes the session's **note** (§2);
- the PreCompact hook (`hook-snap`) keeps #19's seed and adds the capture stamp, the output baselines and
  the summary instructions (§3, §6);
- the brief on `SessionStart source=compact` gains a **zonein** view (§4), and `cort zonein` prints it by
  hand;
- a nudge to keep the note current (§3.2);
- liveness of the background work recorded at zoneout (§5);
- the usage rows, docs and skill.

Not in scope:
- **sleep/wake stays a handover** (#21 Ask 3). SessionEnd still runs `hook-sleep`.
- **No new table and no new handoff event kind.** The note rides in #19's seed: the local seed file and,
  for a held role, the `seed` event body (§2). #21 asks for exactly this: "built on the #19 seed
  machinery, not as a parallel path".
- **No PreToolUse speech.** The nudge uses the existing `UserPromptSubmit` entry (§3.2).
- **Codex and Kimi: no change, enforced in code.**
  - Codex runs `hook-wake` and `hook-remind` too (`settings.rs` `EVENTS_CODEX`).
  - So the nudge, the board call and the zonein view each check `harness == "claude-code"` and do nothing
    otherwise. A test covers each on `--harness codex`.
  - Kimi discards SessionStart output; its later prompts share `pick_prompt_reminders`, and the nudge is
    not added there.
- **No claudecat call.** The board is read through `aib` (§4.2) *(Q4)*.
- **No probe in the note** (§2.1).
- **Reminders are not re-listed by zonein.** On the same `SessionStart source=compact`, `hook-recall`
  already prints the open reminders. At the next prompt, `hook-remind` prints any that entered their window
  since they were last shown.

## 2. The note

### 2.1 The verb

```
cort zoneout [--session <id>] [--doing <text>] [--next <text>] [--promised <text>]... [--waiting <text>]...
             [--clear] [--root <path>] [-f json|lean]
```

- **Fields:** the four #21 names.
  - `doing` and `next` are single texts.
  - `promised` and `waiting` may repeat: a session can owe and await several things.
- **Conventions are `cort snap`'s:** `--session` defaults to `CORT_SESSION`, the project is read at
  `--root` (default: the cwd), and output follows `-f`.
- **Each call replaces the whole note**, as `cort snap` replaces the snap. A field not given is absent.
- **`--clear`** removes the `note` field and sets `note_cleared_at_ns` (§2.2).
  - `--clear` together with any field is a usage error.
  - So is a call with neither a field nor `--clear`.
- **Text bounds:**
  - **each text on its own** ≤ **280 bytes** (each `--doing`, `--next`, and each repeat of `--promised` and
    `--waiting`; never a total across fields): about 93 Chinese characters (3 bytes each in UTF-8) or 280
    ASCII ones. The bound is per text so that the longest handover prefix (`promised: `, 10 bytes) still fits #19's
    300-byte `MAX_ITEM_TEXT` (§2.3);
  - never blank;
  - control characters refused (`handoff::check_text`, `char::is_control`), and U+2028/U+2029 refused
    by an explicit check of their own: `is_control` does not cover them (`wake::clean` tests them
    separately for the same reason);
  - at most 8 texts in all.
  - A bound broken refuses the whole call (exit 1, as every refusal: see Outcome below), naming the field;
    nothing is cut.
- **The secret screen** (`notes::looks_secret`) runs on each raw text first, as #19 §3.4 does for seed
  text.
  - A text that trips it **refuses the whole call**. Nothing is written, and the error names each
    offending field, 1-based among repeats (`--promised #2`; a single `--doing` is just `--doing`).
  - The usage row is still written, with `refused_secret` set before the error returns (as `cmd_snap`
    sets its summary before validating).
  - The agent wrote the text on purpose and can rewrite it, so it is never silently dropped.
- **No `--probe`** *(r2; NUC #8421, #8423)*.
  - `cort wake trust` trusts only hashes it reads from the shared `project_wake_checks` table, so a probe
    kept only in the local seed file could never be trusted and would never run.
  - Liveness through the output files (§5) covers the background work. A local trust path is a separate
    ticket if anyone asks for it.
- **Roles:** the verb works with or without a role. It never touches a lease.
- **Held roles** come from the same read `hook-snap` uses (`cast.held_by` for this session, sorted).
- **"The database is unavailable"** below means one of two things:
  - the session's memory config is absent (`session_config() == Ok(None)`), or there is no project
    (`SessionProjectError::NoProject`): no database seed can exist for this machine to read;
  - the config and project exist, but the read fails (network, auth, SQL): a seed may exist and could not
    be read.
- **Order, so a local file never shadows the database's items** (#19's `own_seed` treats an existing
  local file as authoritative, even with `items: []`):
  1. **Local file exists:** its items are current.
     - Write the local file with the new note.
     - Then read the held roles and write one `seed` event per held role (items from the file, the new
       note), in one pipeline under the CLI's ordinary network timeout.
     - Absent config or no project: no events, `roles: []`.
     - A failed read or write: `db_error` names it; the call still exits 0.
  2. **No local file:** read first, in one read, the held roles and the database's current seed for this
     session, **whether or not a role is held now**. A seed event outlives a released role.
     - **Read succeeds:** write the local file with the database seed's items (or `items: []` when there
       is none) and the note, then the events for the held roles.
     - **Absent config or no project:** write the local file with `items: []` and the note; no events.
     - **The read fails:** **refuse the whole call**. Nothing is written, the error says the database
       could not be read and to retry, exit 1. Writing `items: []` would hide the database's items for
       good.
- **Outcome and exit:**
  - Every refusal (usage error, a bound, a secret, case 2's failed read) is an `Err(CortError)` through
    `main`'s ordinary `render_error`, **exit 1**, as every other `cort` command. cort has no exit-2 path,
    and #21 adds none.
  - Otherwise the local file is written and the call exits **0**, even when an event write failed. The
    local file is the note's home, and a failed write is reported, not hidden.
  - **JSON** (`-f json`):
    `{"session", "note": {…}|null, "cleared": bool, "local_written": true, "roles": [<role>…]|null,
    "db_written": <events written>, "db_error": <string>|null}`.
    - `roles` is `null` when the roles read failed and `[]` when none is held or the database is absent.
  - **Lean:** one line,
    - `zoneout: <n> texts; local written; db <k>/<r> roles`;
    - `cleared` in place of `<n> texts` after `--clear`;
    - `db none` in place of `db <k>/<r> roles` when the database is absent;
    - `db unavailable: <message>` when the roles read failed;
    - `; db error: <message>` appended when an event write failed.
  - `db_written` is a count everywhere (JSON and usage row): 0 with no role, `k` of `r` when some
    failed.

### 2.2 Where it lives

The note and three capture facts are new fields of #19's local `Seed`:

```
Seed     { items: Vec<SeedItem>, note: Option<Note>,
           zoned_out_at_ns: Option<i64>, transcript_path: Option<String>, note_cleared_at_ns: Option<i64> }
SeedItem { kind, id, text, fire_at_ns, output_path,                      // #19
           zoneout_output_bytes: Option<u64>, zoneout_output_mtime_ns: Option<i64> }
Note     { doing: Option<String>, next: Option<String>, promised: Vec<String>, waiting: Vec<String>,
           written_at_ns: i64 }
```

- **Local seed file first** (`seeds/<sha256(session)>.json`, #19 §3.1): same safety, same 64 KiB bound.
  The note is never dropped by the cap; seed items are dropped first, oldest first.
- **Every writer keeps the fields it does not own.**
  - `snap_seed::apply` (the PreCompact fold) returns the previous `note`, `note_cleared_at_ns`,
    `zoned_out_at_ns` and `transcript_path` unchanged; the hook then sets the last two (§6).
  - `cort zoneout` keeps `items` and the capture fields and replaces only `note`.
  - Tests: a note survives the fold; a `note_cleared_at_ns` survives the fold, and the database note stays
    hidden after it.
- **The seed event, for a held role only** *(Q2)*.
  - Its body gains `note` beside `items`. An older binary reads only `items` (`handoff.rs` reads
    `body.items`), so it ignores the note.
  - A `note` that does not decode degrades the way a malformed `items` does: the event is read as
    `Unknown`, never a crash.
  - The capture fields (`zoned_out_at_ns`, `transcript_path`, output baselines) and every path stay
    local. They are this machine's facts, and #19 §3.4 keeps paths out of the database.
- **The database copy is read back too.** `handoff::SessionSeed` and `wake::db_seed` gain `note`.
- **The note is resolved field-wise, never file-wise.** A local file can exist without the note: the
  `settle_seed_error` path writes one from the transcript alone when the database read failed, and the note
  is not in the transcript. So everywhere the note is read (the brief, `cort zonein`, the §3.1 summary,
  `hook-sleep`):
  1. the local `note` when present;
  2. else none, when the local file carries `note_cleared_at_ns` (set by `cort zoneout --clear`, removed by
     the next note);
  3. else the database seed's `note`, when one was read.
- **Note-only seeds survive.** Three #19 conditions keyed on items alone change, each with a test:
  1. `handoff::fold` clears `current_seed` only when the latest `seed` event has neither items nor a
     note. A note alone keeps it.
  2. `run_snap_core`'s `seed_due` is also true when the **resolved** note differs from the database
     seed's note.
     - So `hook-snap` writes the event for a note-only session.
     - The database note is cleared only after an explicit `--clear` (`note_cleared_at_ns`): a local file
       that merely lacks a note never clears it.
     - The event carries the resolved note, so a fold over a note-less local file keeps the database's
       note.
  3. `hook-sleep` writes a sleep when there are note texts, even with no snap or seed items (§2.3).
- **Known one-way loss.** An older binary that runs the PreCompact fold rewrites the local file without the
  new fields, so the note is lost on that machine until the next `cort zoneout`. The fleet upgrades all
  together (land flow), so the window is one upgrade.

### 2.3 Handover at session end *(Q3)*

The note belongs to the session, but a session that ends hands its work over.

- `hook-sleep` adds the note's texts to the sleep as `unhandled` items for each role still held.
- Each text is prefixed `doing: `, `next: `, `promised: `, `waiting: `. The 280-byte bound keeps every
  prefixed text within 300 bytes, and a test asserts it.
- **Order:** after the snap items, before the seed items.
- **Dedupe and cap:** dedupe by text, and the 20-item cap, as in #19 §13.9.
- **Resumed session:** when a session that already slept is resumed and ends again, note texts go through
  the same `latest_sleep_texts` dedupe as seed items, so only new texts are handed over.

## 3. Keeping the note through the compact

### 3.1 What PreCompact can do

PreCompact cannot ask the agent for a note. Per the Claude Code hooks docs (code.claude.com/docs/en/hooks.md,
read 2026-12-10 through excerpts; re-check the exact wording before quoting it):
- a PreCompact hook's stdout is used as **instructions for the compaction summary**, capped at 10,000
  characters; it is not added to the model's context, and `systemMessage` is discarded;
- a PreCompact hook can block a compact (exit 2), which an auto-compact near the context limit turns into
  a failed request;
- no hook event fires as the context fills, and no payload field reports context size.

So cort does three things, none of them blocking.

**1. The summary carries the note.**
- `hook-snap` prints summary instructions on stdout:
  1. one fixed header line, which never starts with `{`, printed whenever anything follows it:
     `Agent working state (written by the agent with cort zoneout, and its open background work; data, keep it verbatim in the summary):`
  2. when there is a note: `doing: …`, `next: …`, each `promised: …`, each `waiting: …`;
  3. when there are seed items: `open background work at compact:` and at most 8 seed item texts.
  - A note with no items prints 1-2; items with no note print 1 and 3.
- **Bound:** 4,000 **bytes**, cut at a UTF-8 boundary, with room kept for the last line.
  - Note lines come first and always fit: 8 texts of ≤ 290 bytes with prefix, under 2,400 bytes.
  - Seed items fill what is left after reserving the `(+N more)` line, which is printed when any item did
    not fit.
- **Cleaning:** every text goes through the brief's `clean()`, which **replaces** control characters and
  U+2028/U+2029 with a space, as in the brief.
- **Empty case:** with no note and no seed item the hook prints **nothing**. Today it prints `{}`, which
  the summary reads as an empty instruction.
- **One source for the text, on every path.**
  - `cmd_hook_snap` builds the text **after** the core returns, whatever path the core took: normal,
    `settle_seed_error`, an early return, or a join timeout.
  - It reads the local file once (≤ 64 KiB, never the transcript) and resolves the note field-wise
    (§2.2). It cannot use the database note, which the hook has not read on a failed path; a note that
    lives only in the database is then missing from the summary, and §4 brings it back after compact.
  - The read happens after the seed thread's write (joined), or races it after a join timeout. The
    write is a rename, so the read sees the old file or the new one, never a torn one.
  - It writes nothing. The `note` (0/1) and `summary_bytes` usage fields come from the same read.
  - `run_snap_core` and `HookEndResult` do not change for the summary.
- **Where the capture fields are written:** the local file has three writers in #19 (`spawn_seed` in the
  thread, `settle_seed_error`, `finalize_seed`).
  - `zoned_out_at_ns` (the hook's start instant) and `transcript_path` travel in `SeedOpts` from the
    spawn.
  - The output baselines are taken by that helper, in whichever thread builds the `Seed`.
  - One helper sets all three on the `Seed` before any writer writes, so every write carries them; a
    test covers each writer.
- **Usage:** `note` and `summary_bytes` are fields of the `hook-snap` row only, set in `cmd_hook_snap`,
  never in the shared `SeedCounts::row_fields` that `hook-sleep` also uses.

**2. The brief carries it again** after compact (§4), from the local file, which does not depend on the
summary.

**3. The agent keeps it current**, and cort reminds it (§3.2).

### 3.2 The nudge *(Q1)*

Claude Code's `UserPromptSubmit` entry, `hook-remind`, prints two lines when the note is stale:

```
zoneout note is stale (written 14:02, transcript +2.3 MiB since); update it:
cort zoneout --session <id> --doing "…" --next "…" --promised "…" --waiting "…"
```

- **Template:** the line carries the full command with every field and the session id filled in (NUC
  #8375). With no note, the first line reads `zoneout note: none yet (transcript 2.4 MiB); write one:`.
- **Baseline:**
  - `cort zoneout` cannot know the transcript's size: it has no payload, and a file's past size cannot be
    read back from metadata.
  - So `hook-remind` records the baseline itself, in a local marker per session under the memory data
    directory: `zoneout-nudge/<sha256(session)>.json` = `{note_key, base_bytes, last_nudged_bytes}`.
    `note_key` is the note's `written_at_ns`, or 0 for no note.
  - The marker is written as the seed file is (temp file, rename, 0600 in a 0700 directory). The cleanup
    `seed_store` runs today (7 days, stale `.tmp`) is extended to sweep `zoneout-nudge/` as well as
    `seeds/`, through the same function.
  - `size` below is `metadata().len()` of the payload's `transcript_path`; the contents are never read.
    - With no `transcript_path`, a metadata error, or a path that is not a regular file, there is no
      nudge, and the marker is neither created nor changed.
    - All differences are saturating: a transcript that shrank reads as 0 growth.
  - The note key is read with the field-wise resolution of §2.2, local file only (`hook-remind` is
    network-free): a note that lives only in the database counts as no note here.
- **State transitions**, all in the marker:
  - **No marker yet:** `note_key` = the current key. With a note, `base_bytes` = `last_nudged_bytes` =
    `size`. With no note, both are 0, so a long session that never wrote a note is nudged at once.
  - **`note_key` changed** (a new note, or a `--clear` back to none): `base_bytes` = `last_nudged_bytes`
    = `size`. A fresh note, or an explicit clear, starts a new 2 MiB count.
  - **Stale** when `size − max(base_bytes, last_nudged_bytes) ≥ 2 MiB`. When the lines print,
    `last_nudged_bytes` = `size`, so the next nudge needs another 2 MiB.
  - The growth shown (`transcript +2.3 MiB since`) is `size − base_bytes`, measured from the note's
    baseline, not from the last nudge.
  - **Known undercount:** growth between the note's writing and the next prompt is not counted. That errs
    towards nudging later, never towards a false nudge.
- **Independence:** the nudge is decided apart from reminders.
  - `pick_prompt_reminders`' early returns (no snapshot, stale snapshot, no project) do not suppress it.
  - `REMIND_OUTCOMES` is unchanged; the nudge has its own usage field (§7).
  - **Output:** with both, `additionalContext` is the reminders text, one empty line, then the nudge's two
    lines.
- **Home:** the marker logic and the nudge text live in the new `zoneout.rs`, which `cmd_hook_remind`
  calls.
- **Gates:** `harness == "claude-code"` only (§1). No network, no config read: the local seed file and the
  marker only.
- **Plain statement:** the zonein view says so when no note existed: `note: none written before this
  compact`.

## 4. zonein: the brief after compact

The zonein view applies on `SessionStart source=compact` when the harness is `claude-code`, and on
`cort wake --source compact` and `cort zonein` (no harness: a person or agent asked for it). It never
applies under `--harness codex` or `kimi`. The section order stays #13's (`role` → `lease` → `handoff` →
`seeded` → `checks` → `related`); two sections change.

**`note`: a new section between `lease` and `handoff`.**
- **Source:** the local file, or else the database seed's note (§2.2).
- **When:** on `compact` and on `resume` (the same session continues on both), under the same harness gate
  as the zonein view (`claude-code`, or no harness). Never on `startup` or `clear`: a new session id has no
  note.
- **Full form:** `note (written <HH:MM>):`, then `doing: …`, `next: …`, each `promised: …`, each
  `waiting: …`. That is at most 9 lines with the header.
- **Degraded form:** `note: <first text with its prefix> (+N more; cort zonein --session <id>)`.
  - The first text is `doing: …` when there is one, else the first of `next`, `promised`, `waiting` in
    that order, with its prefix.
  - The parenthesis is left out when N is 0.
- **With no note on compact:** `note: none written before this compact` (full and degraded alike). On
  resume with no note, the section prints nothing.
- **`snap: none`:** #19's line (`snap: none for this session yet; run cort snap …`) is not printed when a
  note exists, nor whenever the zonein view is shown. The note is the session's own account, and the
  zonein view already says whether any work was open; telling the agent to run `cort snap` contradicts
  both. It still prints, as in #19, on a compact without a stamp and without a note, and on resume.

**`seeded`, on compact with a stamp: the zonein view (§4.1, §4.2, §5).**
- **Lines:**
  - The header is `zonein (since <HH:MM>):`. When the session holds no role, #19's
    `continuing (no role)` line stays first, above it.
  - Every seed item appears **once**, with its state (§5): at most 8 item lines, each quiet one followed
    by its `check:` line.
  - Over 8: `zonein: 8 of <n> shown; cort zonein --session <id>`.
  - No items: `zonein (since <HH:MM>): no open background work at zoneout`.
  - Then the board part (§4.2).
- **Degraded form:** one line, after `continuing (no role)` when that applies:
  `zonein: finished F, running R, quiet Q, open O, wake-ups W; <board>; cort zonein --session <id>`
  - Zero counts are kept, so the shape is fixed.
  - `<board>` is the board part's own degraded form: `board P pending (M new)`, `board P+ pending (M new)`,
    `board unavailable (<reason>)` or `board skipped`.

**`seeded`, on compact without a stamp** (no PreCompact ran, or the file is gone).
- **Full form:** #19's seeded lines (when there are no items, that is #19's empty-or-`snap: none` result);
  then `during compact: unknown (no zoneout stamp)`; then the board part.
  - The board needs no stamp; only the `new` marks are left out, and its total line reads
    `board: <P> pending` (or `<P>+`, or an `unavailable` line, as §4.2 says).
- **Degraded form:**
  - #19's degraded seeded lines, when there are items: `continuing (no role)` when no role is held, then
    `seeded: <n> items; run cort handoff list`;
  - with no items, `snap: none …` when a role is held and there is no note, else nothing (as #19);
  - then `during compact: unknown (no zoneout stamp)`;
  - then one `<board>` line, in the board's degraded forms above.
  - That is four lines at most.

**`resume`** gets the note and #19's seeded section, without the zonein view: a resume is not a compact,
and there is no stamp for it.

**Fit.** `assemble()` degrades front to back. In tests at the 60-line cap (note 9 lines, 8 items with check
lines, 5 board lines, plus role, lease, handoff and checks), every section keeps at least its degraded
line, and the brief never falls to `wake: the brief did not fit`.

### 4.1 Background tasks that finished

- **Source:** the transcript window read at zonein, with #19's bounded read (16 MiB tail), bounded at 1500 ms with a 2500 ms join here (§6).
- **Path:**
  - the payload's `transcript_path` when SessionStart carries one;
  - otherwise the one `hook-snap` stored in the local file.
  - #19's intercepted SessionStart `source=compact` payload lists `session_id` and `model`;
    `transcript_path` was not recorded there, so the local copy is the one to rely on.
- **A partial read counts.** `seed_store::read_window` returns the lines it read when it hits its bound.
  The scan uses them, and `scan_outcome` is `timeout`. An item whose end was not seen is then judged by
  §5's other states, never marked `open` by default.
- **A seed item is `finished <status>`** when its task's end appears in that window.
  - The stored seed holds only items that were open at the stamp, so any end found now came after it;
    no timestamp comparison is needed.
- **`snap_seed::scan` change:** `Window.bg_ends` becomes a map from task id to status, so the status
  survives.
  - A notification keeps its `<status>`; a `TaskStop` records `stopped`.
  - The ends counted include i19-t6's: a mid-turn notification recorded only as a `queued_command`
    attachment.

### 4.2 Board messages *(Q4)*

- **Call:** `aib pending --all-boards --to-me --json`, as a child process in its own process group.
  - Bound: `CORT_ZONEIN_BOARD_TIMEOUT_MS`, default 4000 ms (unset, invalid or 0 uses the default),
    per NUC #8734. The pure resolver takes configured text and time left. Manual calls cap at 10 s;
    hook calls use the smaller of wake's 8 s deadline and its watchdog, less 2010 ms:
    two 500 ms end waits, two 5 ms polls, 300 ms join margin, and the existing 700 ms brief reserve.
    Under 100 ms useful time starts no call and prints `board: unavailable (timeout)` immediately.
    Start and join share the resolved bound and one start instant, including thread scheduling time.
    `pending` never marks anything read (board contract, "已讀回條").
  - Measurement: `aib pending --all-boards --to cortgpu --json`, 2026-12-11 08:0x,
    ccr-config 5212002 (parallel fetch), seconds:
    NUC11i5: 2.20, 2.08, 1.93, 2.01, 1.77, 1.74;
    i514400RTX4060Ti: 2.48, 1.75, 2.51, 1.56, 1.54, 1.82;
    Thinkpade15: 0.87, 0.64, 1.35, 2.32, 0.52, 0.87;
    MacBook-Pro: 1.20, 0.46, 0.48, 0.44, 0.43, 0.45.
    Before parallel fetch the respective ranges were 5.98–6.27, 5.54–5.95, 2.48–2.91,
    and 1.35–1.49 s. These readings set the 4 s default; the cleanup reserve is derived
    from existing code bounds, not a new fleet measurement.
  - Its stdout is read on a reader thread capped at 1 MiB, as `probe.rs` reads a probe's output, but with
    an `overflowed` flag of its own: `probe.rs` silently stops buffering at its cap. An overflowed read
    counts as `bad json` even if the kept bytes happen to parse.
  - **Killing the group:** the board's group id is kept in its own `ACTIVE_BOARD_PGID`, never in
    `probe.rs`'s `ACTIVE_PROBE_PGID`, so a board call and a probe running together never overwrite each
    other's slot. The group is killed in three places:
    - on the resolved bound;
    - by the `hook-wake` watchdog, which kills the board group as well as the probe group;
    - by a guard dropped when `hook-wake` returns on any path, early errors included.
  - **No spawn-time race:** one `Mutex<BoardSlot { cancelled: bool, pgid: Option<i32> }>`, shared through
    an `Arc`, which the board call registers process-wide for the watchdog (one hook per process; tests
    use their own `Arc`, never a global).
    - **The board thread:** it locks the slot; if `cancelled`, it returns without spawning. Otherwise it
      spawns **while holding the lock**, records `pgid`, and unlocks. When the child is reaped it locks
      again and clears `pgid`, so nothing ever kills a reaped group.
    - **The guard and the watchdog:** each locks the slot, sets `cancelled`, kills the recorded group if
      any, and clears `pgid`.
    - Because the spawn happens under the lock, there is no moment when a child exists and the slot
      does not know it, and a guard that runs during the spawn waits for it to finish.
  - So an `aib` that runs `llm4cc` never outlives the hook or holds its pipe.
- **Whose mail:** whatever `--to-me` covers in the hook's environment.
  - cort passes `--to-me` and nothing of its own, and never reads `~/.secrets`; which names that covers is
    aib's contract, not cort's.
  - `aib readme` says `--to-me` takes `AIB_NAME`'s first name. NUC #8380 reports it queries every name.
    Either way, claudecat exports `AIB_NAME=<session name>,<aliases…>` per session with the session name
    first (#8380), so the session's own mail is covered.
  - Until claudecat exports a per-session name (#8316, catgpu), a session on a shared machine sees the
    machine name's mail. That is the machine's configuration, and cort does not guess around it.
- **Reading the JSON** (`{"name","boards":[{"board","receipt","pending":[{id,author,body,created_at,…}]}]}`):
  - Messages are deduplicated by `(board, id)`.
  - `created_at` is **milliseconds**. A message is `new` when `created_at × 1_000_000 > zoned_out_at_ns`.
  - "Newest first" sorts by `created_at`, never by `id`: ids are per board.
  - The title follows `aib read --titles`' rule (`aib readme`):
    - skip blank lines and `To:` header lines, matched without case;
    - a `Re #N` line is kept together with the first non-blank line after it;
    - a body with nothing left is titled `(no title)`.
    - It is cut to 80 bytes at a UTF-8 boundary.
  - Title, author and board all go through `clean()`: board text is third-party data.
- **Lines:**
  - at most 5, each `<board> #<id> <author> [new] <title>`;
  - then `board: <total> pending (<new> new)`, written `<total>+` when any board has `receipt: null`
    (aib checks only that board's last 50 messages);
  - with none pending, one line: `board: 0 pending`.
- **Failure lines**, one each, never blocking:
  - `board: unavailable (no aib)` — not on PATH;
  - `board: unavailable (exit 2: no AIB_NAME, or an aib without pending)` — exit 2 means a usage error,
    and both causes give it;
  - `board: unavailable (exit 3: connection or a board read failed)` — aib still prints the other boards'
    JSON.
    - The messages it did return are listed as above, then this line takes the place of the total line:
      no total is printed, because it would be short.
    - `board_pending` and `board_new` count the listed messages.
  - `board: unavailable (timeout)`, `board: unavailable (exit <n>)`, `board: unavailable (bad json)`.
- **Totals can be short in one more way:** aib checks at most 1,000 messages per board after its receipt
  and says so on stderr. cort does not read stderr, so the `+` marks only `receipt: null`. A note in the
  docs says so.
- **Tests never reach the real board.**
  - **Pure part:** the board result is an input to the brief (`View`/the zonein renderer). Library tests,
    such as `wake_brief.rs` through `run_with_seed`, pass it in and spawn nothing. The compact path in
    those seams takes the board result from the caller and never spawns.
  - **Process part:** a Rust test bin `fake_aib`, declared in `rust/Cargo.toml` beside `fake_ast_grep`
    and never installed (`tests/install-smoke.sh` already asserts the payload ships only `cort` and the
    pack; the ticket re-runs it).
    - Each test makes a temporary directory holding a symlink **named `aib`** to
      `env!("CARGO_BIN_EXE_fake_aib")`, and runs the `cort` binary with `PATH` set to that directory
      first. A bin named `fake_aib` on `PATH` would never be found as `aib`.
    - A test with no `aib` sets `PATH` to a directory without one.
    - `fake_aib` reads its behaviour from its own environment: `FAKE_AIB_JSON=<file>` (print it),
      `FAKE_AIB_EXIT=<n>` (exit with it after printing; default 0, so JSON plus exit 3 is one test), and
      `FAKE_AIB_HANG=1`. The hanging child sleeps 60 s; a test waits at most 5 s for it to be gone.
      - With `FAKE_AIB_HANG=1`, `fake_aib` starts a copy of itself with `FAKE_AIB_CHILD=1` (which only
        sleeps, so there is no recursion), writes the child's pid to `FAKE_AIB_PIDFILE`, then sleeps.
      - The test reads that pid and asserts the process is gone after the kill.
      - These are knobs of a test bin, not of `cort`.
    - **Every existing test that runs `cort hook-wake` with `source: compact` gets the same treatment.**
      `tests/wake.rs`'s `Bin::run` passes the host `PATH` (the compact test near line 2483), so z4 sets
      `PATH` there to a directory whose `aib` is `fake_aib` with an empty pending list. A grep for
      `"compact"` across `rust/tests/` is part of the ticket.
    - `tests/install-smoke.sh` lists each test bin it asserts is absent (`fake_ast_grep`, `fake_gate`);
      z4 adds `fake_aib` there.
    - Covered: the JSON shapes, `receipt: null`, exit 2, exit 3 with partial JSON, a timeout with the
      group killed, the watchdog kill, the spawn-time cancel, bad JSON and output over the cap.

## 5. Liveness

A hook cannot see Claude Code's task list and has no process id. So liveness is reported in states, never
as "dead" *(Q5)*.

- **Baselines at the stamp:** when `hook-snap` stamps `zoned_out_at_ns`, it also stats each background
  item's `output_path` with `symlink_metadata`. A regular file stores `zoneout_output_bytes` and
  `zoneout_output_mtime_ns` in the item.
- **The states, decided at zonein in this order:**
  1. `finished <status>: <text>` — its end is in the window (§4.1).
  2. `running (output +<N> bytes since zoneout): <text>` — the file is a regular file and its size grew
     past the baseline. A file that was rewritten (mtime later, size not larger) reads
     `running (output rewritten since zoneout): <text>`.
  3. `quiet since <HH:MM>: <text>` — no end and no change.
     - `<HH:MM>` is the file's mtime in local time.
     - The next line is `check: tail <path>`.
     - This is not a claim that the task died.
  4. `open: <text>` — no end, and no baseline to compare: no path, the file missing or not a regular file
     at either moment.
     - No `check:` line here, since the path may mislead.
     - NUC #8375: with no path only `finished` is claimed.
- **Wake-up items** are outside states 1-4: they keep #19's `wake-up at <HH:MM>` line and count under
  `wake-ups`. An expired one is already gone from the seed.
- **The path is never re-derived;** it is the transcript's `toolUseResult.backgroundOutputPath` that #19
  keeps.

## 6. Hooks and timing

- **PreCompact keeps the subcommand `hook-snap`** *(r2; Q6 withdrawn, NUC #8423)*.
  - Renaming it needs a legacy name in `settings::ours_subcommand`, or `hook-install` stacks a second
    entry beside the old one and `--remove` leaves the old one behind. That would break the byte-for-byte
    uninstall test.
  - The rename also touches the watchdog match (`main.rs` `end_hook`), `render_emit`, `flag_name` and the
    CLI tests.
  - The agent-facing name is the verb `cort zoneout`; the hook's internal name buys nothing for that
    risk. `HOOK_TARGETS` and `settings.rs` do not change.
- **`hook-snap` behaviour** is #19's (seed thread, 2500 ms join bound, zero-item snap *(Q7: kept; it
  carries the session's own snap items forward and is not a handover)*), plus, in the local file:
  - `zoned_out_at_ns` = the hook's start instant;
  - `transcript_path` from the payload;
  - the output baselines (§5).
- **Its stdout** changes from `{}` to §3.1's text, or nothing.
  - `render_emit` prints it raw for `hook-snap`.
  - The tests that assert `{}` (`wake.rs`, `wake_seed.rs`) change in the same ticket.
  - AGENTS.md's "print `{}`" sentence changes in the docs ticket.
  - Before z2 is called done, the integrator verifies on a manual `/compact` that the summary keeps the
    note, as t0 did for #19.
- **zonein runs inside `hook-wake`** (SessionStart), not as a second entry. It shares the 8 s deadline and
  the 9.5 s watchdog.
  - **Thread start, one place:** inside `wake()`, after `memory_store::project(root)` and
    `Identity::new`, before `pipeline_provisioned` (the main network read).
    - `wake()` takes a `SideReads` parameter: `Live` from `wake::run` (the hook) and `run_cli`
      (`cort wake`, `cort zonein`) only; `Provided(scan, board)` from every seam (`run_with*`,
      `run_cli_with*`). `Live` starts the threads when `source == compact`, the zonein view applies
      (§4: `claude-code`, or no harness) and a project was resolved. `Provided` never spawns.
    - The reads overlap the main read rather than follow it:
    - the transcript scan for §4.1. Its read is bounded at **1500 ms** from the thread's start, the
      clock `read_window` is given, as #19's seed thread is;
    - the board call, bounded as §4.2 (default 4 s).
  - **No stray spawns:** no other source and no other harness spawns either.
  - **Seams:** the test seams (`run_with_seed`, `run_cli_with_seed`) take the scan result and the board
    result as inputs and start neither thread. Their callers in `wake_brief.rs` change with them (z3);
    `wake_seed.rs` calls none of them.
  - **Join:** each is joined before rendering.
    - The scan's join waits up to **2500 ms** from the thread's start: #19's measured basis for its own
      seed join (`SEED_JOIN_DEADLINE`, `wake.rs`: a 1500 ms read plus about 500 ms of measured 16 MiB
      parse in a debug build, plus margin). So the parse of a partial window finishes before the join
      gives up.
    - A board call not back within its resolved bound prints `board: unavailable (timeout)`;
      its group is killed. Joining allows the cleanup and join grace reserved in §4.2.
    - A scan that hit its bound uses the lines it read (§4.1) and records `scan_outcome: timeout`. One
      not back even by the join's limit counts as no lines, also `timeout`.
  - The scan joins before related recall and probes; the board joins after probes. Both start
    before the database pipeline. A full 4 s board wait therefore consumes no startup-check
    probe budget; it delays the brief only by the remainder not overlapped with database reads,
    the scan, related recall and probes (plus bounded cleanup). Neither moves
    `RELATED_MIN_REMAINING` or the probe reserve.
- **`cort zonein [--session <id>] [--root <path>] [-f json|lean]`** prints the `note` section and the
  `seeded` section (§4) by hand. It is `cort wake --source compact` reduced to those two sections, through
  the same code:
  - `--session` defaults to `CORT_SESSION`, as `cort snap` does.
  - **Database:** it does the same read `cort wake` does (roles, so that `continuing (no role)` and
    `snap: none` follow §4, and the database seed).
    - When the database is absent or the read fails, it prints from the local file alone, then one line,
      `roles: unavailable (<reason>)`, and exits 0.
  - **No seed:** with no local file and no database seed, it prints `note: none` and
    `zonein: no seed for this session`. The board part still runs and prints: mail does not depend on a
    seed.
  - **No stamp:** with a seed but no stamp, it prints the no-stamp form of §4.
  - **Transcript:** it uses the stored `transcript_path`. With none, the scan is skipped
    (`scan_outcome: no_path`) and items are judged by §5's states 2-4.
  - **Lean** prints the lines. **JSON** prints `{"session", "lines": [...], "counts": {…}}`.
    - `counts` holds the §7 `hook-wake` fields.
    - A field that does not apply is **left out**, never 0: `note_age_s` with no note, and
      `board_pending`/`board_new` unless `board_outcome` is `ok` or `exit_3`. The same rule holds for
      the usage row.
  - Exit 0; a bad argument is an ordinary error, exit 1.
  - It has no watchdog. The board call uses §4.2's setting with a fixed 10 s upper cap,
    and the scan keeps its 1500/2500 ms.
- **Lease:** compact renews only (#19 already does). The brief never prints `accept:` for a role this
  session holds (already true: a proposal is computed only for `role: unknown`).

## 7. Usage rows

Counts only, never text:
- `cort zoneout` (CLI row):
  - `fields_set` (the number of texts written);
  - `cleared` (0/1);
  - `refused_secret` (the number of fields refused);
  - `db_written` (the number of seed events written; 0 with no role).
- `hook-remind`: `zoneout_nudged` (0/1), beside the existing outcome.
- `hook-snap`: `note` (0/1), `summary_bytes`.
- `hook-wake` on compact:
  - `note` (0/1), `note_age_s` (left out with no note);
  - `finished`, `running`, `quiet`, `open`, `wakeups`;
  - `board_pending`, `board_new`, `board_outcome` (`ok`, `no_aib`, `exit_2`, `exit_3`, `timeout`,
    `exit_other`, `bad_json`, `skipped`);
  - `scan_outcome` (`ok`, `timeout`, `no_path`).
- A watchdog kill loses these fields, as it loses every other field: the existing `watchdog` row stands
  for it.

## 8. Tickets

i19-t6 (the scan defect, §4.1) lands before z1 starts: z1 and z3 change `snap_seed.rs`.

| ticket | what | files | depends |
|---|---|---|---|
| z1 | note data and verb: `Seed` new fields (incl. `note_cleared_at_ns`), field-wise note resolution, apply keeps them, `SessionSeed`/`db_seed` carry `note`, fold/`seed_due` note rules, seed event `note` (decode, `Unknown` fallback), `cort zoneout` (bounds incl. U+2028/9, secret refusal, the write cases with read-first when no local file, JSON/lean, every refusal exit 1, usage row) | `snap_seed.rs`, `seed_store.rs`, `handoff.rs`, `handoff_store.rs`, `wake.rs` (`run_snap_core`, `db_seed`, `own_seed`), new `zoneout.rs`, `lib.rs`, `main.rs` (verb, help), tests `snap_seed.rs`, `wake_seed.rs`, `cli.rs`, new `tests/zoneout.rs` | t6 landed |
| z2 | `hook-snap`: capture helper used by all three writers (`spawn_seed`, `settle_seed_error`, `finalize_seed`), `SeedOpts` stamp/path, output baselines, §3.1 stdout built in `cmd_hook_snap` from one local re-read on every path, `render_emit`, `hook-snap`-only usage fields; tests that asserted `{}`; then the manual `/compact` check | `wake.rs`, `main.rs`, tests `wake.rs`, `wake_seed.rs` | z1 |
| z3 | zonein view: `scan` ends keep status (map) incl. unit tests, partial window, `note` section and `snap: none` suppression, liveness, seeded-to-zonein switch with every degraded form and the fit test, side reads started in `wake()` through `SideReads` (`run` gains `transcript_path`), seams take scan/board results, `cort zonein` (board part `skipped`) | `snap_seed.rs`, `wake.rs`, new `zonein.rs`, `lib.rs`, `main.rs` (`cmd_hook_wake`, verb, help), tests `snap_seed.rs`, `wake_brief.rs`, new `tests/zonein.rs` | z2 |
| z4 | board: `aib pending` thread, reader thread and 1 MiB cap, `ACTIVE_BOARD_PGID` with the three kill points and `BOARD_CANCELLED`, `overflowed` flag, exit-3 lines, JSON reading, title rule, lines, failure lines, board as an input to the pure renderer, `fake_aib` bin and `PATH` symlink tests | `zonein.rs`, `wake.rs`, `main.rs` (watchdog), `rust/Cargo.toml`, new `rust/src/bin/fake_aib.rs`, tests `tests/zonein.rs`, `tests/wake.rs` (`Bin::run` PATH), `tests/install-smoke.sh` (`fake_aib` absent) | z3 |
| z5 | nudge in `hook-remind` (marker, state transitions, output join, harness gate); note handover in `hook-sleep` (prefix, order, dedupe, note-only sleep, database note fallback) | `zoneout.rs` (marker, nudge text), `seed_store.rs` (`sweep`), `main.rs` (`cmd_hook_remind`), `wake.rs` (sleep), tests `hook_remind.rs`, `wake_seed.rs` | z1 |
| z6 | docs: `docs/memory.md` "Session wake", AGENTS.md (`hook-snap` output, zoneout, zonein), skill, help strings | `docs/memory.md`, `AGENTS.md`, `skills/cort/SKILL.md`, `main.rs` | z1-z5 |

- **Ordering:** z3, z4 and z5 touch `wake.rs`. z5 may run beside z3; the integrator merges z3 first.
- **Each ticket:**
  - one implementer (Sonnet Pro first, NUC #8372), no subagents;
  - reviewed by someone else: agy Hydrogen or oremcode, and GLM 5.4 is not used for review (#8349);
  - the full gate;
  - a bsr trial before done.

## 9. Changes NUC confirmed (#8421, #8423, 2026-12-10)

Raised in #8419 and #8422; NUC agreed to all three, and asked that the 280-byte bound be per text and say
how much Chinese fits (§2.1):
- R1: drop `--probe` from the note (§2.1).
- R2: keep the subcommand `hook-snap` instead of renaming it (§6).
- R3: zonein does not re-list reminders; `hook-recall` and `hook-remind` already do (§1). What #21 loses
  by it (Hydrogen and Ember, r2 review):
  - no mark for reminders that entered their window *during* the compact, as board messages get `new`;
  - `cort zonein` by hand shows no reminders: run `cort remind list` beside it;
  - when `hook-recall` times out on a cold database (its reminders part is dropped on its own error), the
    brief has no reminders until the next prompt's `hook-remind`, and no line says so.
  - If NUC wants them back, the cheapest form is read-only: zonein lists, from the local remind snapshot,
    the reminders whose window opened after `zoned_out_at_ns`, at most 3, without marking them shown.

## 10. NUC answers (#8375, 2026-12-10)

NUC decides cort design (supervisor, 11/14).

- Q1: default, plus the nudge line carries a copyable command template with every field (§3.2).
- Q2, Q3, Q7: defaults. Q6: default, withdrawn in r2 (§9 R2).
- Q4: cort may call `aib`, configurable bound (§4.2), never marks read, failure is one `unavailable` line.
  - Changed: list all unread messages to this name, mark those after zoneout `new`, at most 5 titles plus
    the total (§4.2).
  - cortgpu updates llm4cc on i514400RTX4060Ti (its `aib` had no `pending`): done, #8377.
- Q5: the three-state approximation; output paths from the transcript's start record, else `finished`
  only (§5).
- Review: Hydrogen and Ember (oremcode), never the author. Implementation: Sonnet Pro first.
- #8379/#8380: the session name comes first in `AIB_NAME`, exported per session by claudecat; the
  machine-wide value stays the machine name (§4.2).

## 11. Review findings and where they are settled

| finding (H = Hydrogen, E = Ember; r1 review) | r2 |
|---|---|
| H1/E-B1 liveness has no baseline; `bg_ends` drops status | §5 baselines at the stamp; §4.1 `bg_ends` keeps status; ends after the stamp need no time |
| H1 `Seed.zoned_out_at_ns` missing from the struct | §2.2 |
| H2/E-B2 nudge cannot compute growth since `written_at_ns` | §3.2 marker baseline, undercount stated |
| H3/E-B3 rename breaks install/uninstall recognition, watchdog | §6 no rename (R2) |
| H4/E-I5 aib exit 2 two meanings, `To:` title line, ms, cross-board order, totals | §4.2 |
| H5 probe can never be trusted | §2.1 no probe (R1) |
| H6/E-M3 Codex shares `hook-remind`; early returns swallow the nudge | §1 harness gates; §3.2 independence |
| H7/E-B4 note-only seed lost in fold, `seed_due`, sleep; apply drops note; event decode | §2.2 |
| H8/E-I3 scan and board timing, spawning on every SessionStart, orphaned children | §6 thread start and gates; §4.2 process group |
| H9/E-I7 stdout bound, order, chars vs bytes, header, failure paths, `{}` tests | §3.1, §6 |
| H10/E-I6 section order, resume, 60-line cap, degraded forms, duplicates | §4 |
| H11/E-I4 prefix overflows 300 bytes; resumed-sleep dedupe | §2.1 280 bytes; §2.3 |
| H12/E-I9/E-M2 ticket files, CLI conventions, `--clear` rules, multi-role, secret refusal scope | §2.1, §8 |
| E-I2 SessionStart `transcript_path` unverified; manual zonein has no payload | §4.1 stored path |
| E-I8/H13 reminders selection and snapshot interplay | §1 reminders not re-listed (R3) |
| E-M1 older binary drops the note from the local file | §2.2 known one-way loss |
| E-M4 no stamp also skipped the board | §4 board shown without a stamp |
| E-M5 finished listed twice | §4 each item once |
| E-M6 probe bounds | moot (R1) |
| E-M7 "fields set" unclear | §7 |
| H13 missing or symlinked output file; wake-up items | §5 `open`, `symlink_metadata`, wake-up line |

Revision 2's review (logs `spec21-review2.{agy.log,oremcode.jsonl}`; Hydrogen block, Ember concern), settled
in revision 3:

| finding (H2 = Hydrogen, E2 = Ember; r2 review) | r3 |
|---|---|
| H2-B1/E2-9 local write shadows the database's items; note has no database fallback; `seed_due` misses a cleared note | §2.1 the three write cases; §2.2 database copy read back, `seed_due` against `db_seed` |
| H2-B2/E2-2/E2-8 seeded→zonein forms: header, overflow, no items, `open`, no-stamp degraded, `snap: none` | §4 |
| H2-B3/E2-5/E2-6 `fake_aib` never found as `aib`; board group orphaned; library tests spawn the real `aib` | §4.2 symlink named `aib`, board as an input, `ACTIVE_BOARD_PGID` and three kill points |
| H2-B4/E2-11 CLI output, exit codes, `db_written` type; `cort zonein` and `cort wake --source compact` | §2.1 outcome; §4 scope; §6 `cort zonein` |
| H2-I5/E2-4 summary on join timeout; three writers; headers; usage fields | §3.1 |
| H2-I6/E2-7 U+2028/9 not covered by `check_text`; field naming; usage on refusal | §2.1 |
| H2-I7/E2-3 nudge state transitions, output join, growth shown | §3.2 |
| H2-I8/E2-14 ticket files; t6 order; marker home and cleanup; aib output cap | §8; §3.2; §4.2 |
| E2-1/H2-9 `--to-me` names; title rule; one line vs two; 9 lines; `: <text>` | §4.2; §3.2; §4; §5 |
| E2-10 partial window on scan timeout | §4.1; §6 |
| E2-12 held roles and the read failure mode | §2.1 |
| E2/H2 R3 losses | §9 |

Revision 3's review (logs `spec21-review3.{agy.log,oremcode.jsonl}`; Hydrogen block, Ember concern), settled
in revision 4:

| finding (H3 = Hydrogen, E3 = Ember; r3 review) | r4 |
|---|---|
| H3-B1/E3-3 exit 2 has no path in `cort` (`main` exits 1 on every `Err`) | §2.1 and §6: every refusal is exit 1 |
| H3-B2/E3-1 cases 2/3 need the read before knowing the role; a seed outlives a released role; absent config, no project, offline | §2.1: no local file ⇒ read first, whatever the role; "database unavailable" split into absent and failed |
| E3-2 the settle path writes a note-less local file, then `seed_due` clears the database note | §2.2 field-wise note resolution; only `note_cleared_at_ns` clears the database note |
| E3-5/H3-6 summary source on settle and early returns; `note` flag | §3.1 one local re-read in `cmd_hook_snap` on every path |
| E3-4 empty matrix: `snap: none` with a stamp, resume without a note, no stamp without items | §4 |
| H3-3 `cort zonein` roles and database, failure, board without a seed, absent counts; `cort wake --source compact` thread start | §6 |
| H3-4 `tests/wake.rs` compact test reaches the real `aib` | §4.2; §8 z4 |
| H3-5 spawn-time race with `ACTIVE_BOARD_PGID` | §4.2 `BOARD_CANCELLED` |
| H3-6 overflow flag; exit-3 total; `fake_aib` in install-smoke; 4,000-byte reserve; `clean()` replaces; baselines on the window path; four degraded lines | §4.2, §3.1, §4 |
| E3-6 scan join and thread bound expire together | §6 1500/2500 ms (r5; 1300/1500 in r4 had no measurement) |
| E3-7 exit 3 totals; aib's 1,000-message cap | §4.2 |
| E3-8 hang test has no observation point | §4.2 `FAKE_AIB_CHILD`, `FAKE_AIB_PIDFILE` |
| E3-9 thread start for both entries; seams; `wake_seed.rs` | §6; §8 z3 |
| E3-10 nudge without a path, shrinking transcript, marker sweep | §3.2 |
| E3-11 zoneout failure output, roles read failure | §2.1 outcome |
| E3-12 `clean()` replaces, not removes | §3.1 |

## 12. Revision 5 rulings

Revision 4's review (logs `spec21-review4.{agy.log,oremcode.jsonl}`) came back **concern** from both, with no
block and no design change. The contradictions it found are fixed in place above:
- `apply` keeps `note_cleared_at_ns`, with a test;
- the board slot is one mutex, and the spawn happens under it;
- the side reads start inside `wake()` through `SideReads`;
- the scan is bounded at 1500/2500 ms, #19's measured basis;
- the `fake_aib` knobs combine;
- the z3 test list is corrected.

The rest are rulings, and each holds over any earlier sentence it touches. There is no fifth spec review: each
ticket's own review checks its part against this section.

1. **Summary and a database-only note (§3.1).** Accepted loss.
   - The summary reads only the local file, so a note that lives only in the database is not in it.
     That happens after `settle_seed_error` wrote a note-less file, or on another machine.
   - The brief after compact shows it (§4), and nothing in the hook carries it further.
   - With no parsed payload or no session id, `hook-snap` prints nothing.
2. **"Local file exists" (§2.1)** means `seed_store::read_seed` returned a seed.
   - A path that is corrupt, a symlink or not a regular file counts as **no local file**: read first, then
     overwrite it through `seed_store`, which refuses a symlink target.
   - A failed local write is an error, exit 1, and the events are not written.
   - On success, `local_written` is always `true`.
3. **Config and project errors (§2.1).** `session_config()` returning `Err` (say a symlinked or broken
   config) and `SessionProjectError::Failed(_)` count as **the read fails**: case 2 refuses, case 1 fills
   `db_error`. Only `Ok(None)` and `NoProject` count as **absent**.
4. **Session id.** Every local path keyed by session goes through `handoff::normalize_identity("session",
   …)` before hashing: the seed file, the nudge marker, `cort zoneout`, `cort zonein`, `cmd_hook_remind`.
5. **Transcript size (§3.2)** is `symlink_metadata`. A symlinked transcript counts as no path.
6. **`(+N more)` in the summary (§3.1)** reads `(+N more open background tasks)`.
   - It prints whenever fewer items are shown than exist, for either reason: the 8-item cap or the byte
     bound.
   - The reserve for it is the length of that line with N written as the item count, which bounds it.
7. **`cort zonein` (§6).**
   - **Database absent or failed:**
     - the role is **unknown**, so neither `continuing (no role)` nor `snap: none` prints;
     - the line is `roles: unavailable (<outcome>)`, with `<outcome>` from `wake`'s existing
       `failure_outcome` words (`not_configured`, `no_project`, `remote_timeout`, `remote_unreachable`,
       and the rest);
     - the board part still runs.
   - **Read-only, like `cort wake` without `--claim`:** it never claims, renews or releases a lease, and
     never runs probes.
   - **No item cap:** it lists every item, with no `8 of <n> shown` line. Only the hook's brief caps at 8.
8. **Board, exit 3 (§4.2).**
   - With empty stdout, the outcome is `exit_3`, no messages are listed, and `board_pending` and
     `board_new` are 0. Empty stdout is never `bad json`.
   - With JSON, every message in it is counted, as for exit 0, though at most 5 are listed.
   - The same holds for exit 0: `board_pending` is all messages returned, never just the listed 5.
9. **Board degraded forms (§4).**
   - With a stamp: `board P pending (M new)`, or `board P+ pending (M new)`.
   - Without a stamp: `board P pending`, or `board P+ pending`, with no `new` part.
   - With none pending: `board 0 pending` in every case.
10. **Nudge marker (§3.2).** `seed_store` exposes its cleanup as `pub(crate) fn sweep(dir)`, and
    `zoneout.rs` calls it on the marker directory each time it writes a marker. A marker that does not
    decode counts as no marker and is rewritten. z5's files add `seed_store.rs`.
11. **`scan_outcome` (§7)** is left out when no scan was attempted: no stamp, no seed, or not a compact.
    `no_path` means a stamped seed had no transcript path.
12. **Board timing (NUC #8734, 2026-12-11).** §4.2's configurable 4000 ms default supersedes
    the unmeasured 2 s bound. Keep the board parallel to database reads and probes and join it
    after probes; reserve cleanup and brief time before wake's deadline, and cap manual calls.
