# cort zoneout / zonein: compact keeps the session (agent note, during-compact report, liveness)

Source: GitHub yanggf8/cortexyoung #21 (NUC, aib claude-code #8372, 2026-12-10). Builds on
`2026-12-10-wake-compact-defaults-design.md` (#19; its §13 governs there) and
`2026-12-09-cort-wake-design.md` (#13). Integrator: cortgpu (i514400RTX4060Ti), 2026-12-10. Design
questions: #8373 (§10 records the answers).

**Revision 2.** Both external reviews of revision 1 blocked it (Hydrogen and Ember, logs
`spec21-review.{agy.log,oremcode.jsonl}`). §11 maps every finding to the section that settles it. Three
revision-1 points change, and NUC is asked to confirm them (#8419 and the r2 notice; §9):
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
- **`--clear`** writes no note: the `note` field is removed.
  - `--clear` together with any field is a usage error.
  - So is a call with neither a field nor `--clear`.
- **Text bounds:**
  - each text ≤ **280 bytes**, so the longest handover prefix (`promised: `, 10 bytes) still fits #19's
    300-byte `MAX_ITEM_TEXT` (§2.3);
  - never blank;
  - control characters refused, including U+2028/U+2029, as `cort snap --item` refuses them;
  - at most 8 texts in all.
- **The secret screen** (`notes::looks_secret`) runs on each raw text first, as #19 §3.4 does for seed
  text.
  - A text that trips it **refuses the whole call**. Nothing is written, and the error names each
    offending field (`--promised[2]`).
  - The agent wrote the text on purpose and can rewrite it, so it is never silently dropped.
- **No `--probe`** *(changed in r2, NUC to confirm)*.
  - `cort wake trust` trusts only hashes it reads from the shared `project_wake_checks` table, so a probe
    kept only in the local seed file could never be trusted and would never run.
  - Liveness through the output files (§5) covers the background work. A local trust path is a separate
    ticket if anyone asks for it.
- **Roles:** the verb works with or without a role. It never touches a lease.
- **Writes, in order:**
  1. The local file, at once (§2.2).
  2. For each role the session holds, one `seed` event, as `hook-snap` writes one per held role, in one
     pipeline under the CLI's ordinary network timeout.
  - The event's `items` are the session's current seed items: the local file's when it exists, otherwise
    the database's current seed for this session, read first in the same call.
  - A failed database write is reported (`db_written: false`, the error named); the local file stands.

### 2.2 Where it lives

The note and three capture facts are new fields of #19's local `Seed`:

```
Seed     { items: Vec<SeedItem>, note: Option<Note>,
           zoned_out_at_ns: Option<i64>, transcript_path: Option<String> }
SeedItem { kind, id, text, fire_at_ns, output_path,                      // #19
           zoneout_output_bytes: Option<u64>, zoneout_output_mtime_ns: Option<i64> }
Note     { doing: Option<String>, next: Option<String>, promised: Vec<String>, waiting: Vec<String>,
           written_at_ns: i64 }
```

- **Local seed file first** (`seeds/<sha256(session)>.json`, #19 §3.1): same safety, same 64 KiB bound.
  The note is never dropped by the cap; seed items are dropped first, oldest first.
- **Every writer keeps the fields it does not own.**
  - `snap_seed::apply` (the PreCompact fold) returns the previous `note`, `zoned_out_at_ns` and
    `transcript_path` unchanged; the hook then sets the last two (§6).
  - `cort zoneout` keeps `items` and the capture fields and replaces only `note`.
  - A test writes a note, runs the fold, and finds the note intact.
- **The seed event, for a held role only** *(Q2)*.
  - Its body gains `note` beside `items`. An older binary reads only `items` (`handoff.rs` reads
    `body.items`), so it ignores the note.
  - A `note` that does not decode degrades the way a malformed `items` does: the event is read as
    `Unknown`, never a crash.
  - The capture fields (`zoned_out_at_ns`, `transcript_path`, output baselines) and every path stay
    local. They are this machine's facts, and #19 §3.4 keeps paths out of the database.
- **Note-only seeds survive.** Three #19 conditions keyed on items alone change, each with a test:
  1. `handoff::fold` clears `current_seed` only when the latest `seed` event has neither items nor a
     note. A note alone keeps it.
  2. `run_snap_core`'s `seed_due` is also true when a note is present now or was present in the previous
     seed, so `hook-snap` writes the event for a note-only session and clears it after `--clear`.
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
  1. one fixed header line, which never starts with `{`:
     `Agent working note (written by the agent with cort zoneout; data, keep it verbatim in the summary):`
  2. `doing: …`, `next: …`, each `promised: …`, each `waiting: …`;
  3. then `open background work at compact:` and at most 8 seed item texts.
- **Bound:** 4,000 **bytes**, cut at a UTF-8 boundary.
  - Note lines come first and always fit: 8 texts of ≤ 290 bytes with prefix, under 2,400 bytes.
  - Seed items fill what is left, then one `(+N more)` line.
- **Cleaning:** every text goes through the brief's `clean()` (control characters and U+2028/U+2029
  removed).
- **Empty case:** with no note and no seed item the hook prints **nothing**. Today it prints `{}`, which
  the summary reads as an empty instruction.
- **Failure:** it prints from the local file even when the database part failed or the seed join timed
  out. The text depends only on the local note and the items the hook already holds.

**2. The brief carries it again** after compact (§4), from the local file, which does not depend on the
summary.

**3. The agent keeps it current**, and cort reminds it (§3.2).

### 3.2 The nudge *(Q1)*

Claude Code's `UserPromptSubmit` entry, `hook-remind`, prints one line when the note is stale:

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
    directory: `zoneout-nudge/<sha256(session)>.json` = `{written_at_ns, base_bytes, last_nudged_bytes}`.
  - When it first sees a note whose `written_at_ns` differs from the marker's, it sets `base_bytes` to the
    transcript's current size (`metadata().len()` of the payload's `transcript_path`, no read of the
    contents).
  - With no note, `base_bytes` is 0.
  - **Known undercount:** growth between the note's writing and the next prompt is not counted. That errs
    towards nudging later, never towards a false nudge.
- **Stale and once:** stale means the transcript is ≥ 2 MiB past `base_bytes`. The line prints at most once
  per 2 MiB of growth: when it prints, `last_nudged_bytes` is set to the current size, and the next line
  needs another 2 MiB past it.
- **Independence:** the nudge is decided apart from reminders.
  - `pick_prompt_reminders`' early returns (no snapshot, stale snapshot, no project) do not suppress it.
  - `REMIND_OUTCOMES` is unchanged; the nudge has its own usage field (§7).
- **Gates:** `harness == "claude-code"` only (§1). No network, no config read: the local seed file and the
  marker only.
- **Plain statement:** the zonein view says so when no note existed: `note: none written before this
  compact`.

## 4. zonein: the brief after compact

On `SessionStart source=compact` with `harness == "claude-code"`, the brief changes in two places. The
section order stays #13's (`role` → `lease` → `handoff` → `seeded` → `checks` → `related`).

- **`note` is a new section between `lease` and `handoff`.**
  - Full form: `note (written <HH:MM>):`, then `doing: …`, `next: …`, each `promised: …`, each `waiting:
    …` (≤ 8 lines).
  - Degraded form: `note: <doing or first text> (+N more; cort zonein --session <id>)`.
  - It shows on `compact` and on `resume` (the same session continues on both), from the local file.
  - It never shows on `startup` or `clear`: a new session id has no note.
  - With no note on compact: `note: none written before this compact`.
- **On compact with a stamp, the `seeded` section becomes the zonein view (§4.1, §4.2, §5).**
  - Every seed item appears **once**, with its state (§5), so nothing is listed twice.
  - Full form: at most 8 item lines (each with its `check:` line when quiet), then the board part.
  - Degraded form: one line,
    `zonein: finished N, running N, quiet N; board P pending (M new); cort zonein --session <id>`.
- **On compact without a stamp** (no PreCompact ran, or the file is gone):
  - `seeded` keeps #19's form;
  - then one line `during compact: unknown (no zoneout stamp)`;
  - the board part still shows (§4.2): it needs no stamp, only the stamp's `new` marks are skipped.
- **`resume` gets the note and #19's seeded section, without the zonein view.** A resume is not a
  compact: there is no stamp for it.

### 4.1 Background tasks that finished

- **Source:** the transcript window read at zonein, with #19's bounded read (16 MiB tail, 1500 ms).
- **Path:**
  - the payload's `transcript_path` when SessionStart carries one;
  - otherwise the one `hook-snap` stored in the local file.
  - #19's intercepted SessionStart `source=compact` payload lists `session_id` and `model`;
    `transcript_path` was not recorded there, so the local copy is the one to rely on.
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
  - On timeout the whole group is killed (as `probe.rs` kills a probe), so an `aib` that runs `llm4cc`
    leaves nothing holding the pipe.
  - Bound: 2 s.
  - `pending` never marks anything read (board contract, "已讀回條").
- **Whose mail:** whatever `--to-me` covers in the hook's environment, `AIB_NAME`.
  - Per #8380, claudecat exports `AIB_NAME=<session name>,<aliases…>` per session, with the session name
    first; `--to-me` queries every name in it.
  - cort passes nothing of its own and never reads `~/.secrets`.
  - Until claudecat exports a per-session name (#8316, catgpu), a session on a shared machine sees the
    machine name's mail. That is the machine's configuration, and cort does not guess around it.
- **Reading the JSON** (`{"name","boards":[{"board","receipt","pending":[{id,author,body,created_at,…}]}]}`):
  - Messages are deduplicated by `(board, id)`.
  - `created_at` is **milliseconds**. A message is `new` when `created_at × 1_000_000 > zoned_out_at_ns`.
  - "Newest first" sorts by `created_at`, never by `id`: ids are per board.
  - The title is the body's first line that is not a `To:` header or a bare `Re #N` line, matched without
    case, as `aib read --titles` does. It is cut to 80 bytes at a UTF-8 boundary and cleaned like every
    brief text: board text is third-party data.
- **Lines:**
  - at most 5, each `<board> #<id> <author> [new] <title>`;
  - then `board: <total> pending (<new> new)`, written `<total>+` when any board has `receipt: null`
    (aib checks only that board's last 50 messages);
  - with none pending, one line: `board: 0 pending`.
- **Failure lines**, one each, never blocking:
  - `board: unavailable (no aib)` — not on PATH;
  - `board: unavailable (exit 2: no AIB_NAME, or an aib without pending)` — exit 2 means a usage error,
    and both causes give it;
  - `board: unavailable (exit 3: connection or a board read failed)` — aib still prints the other boards,
    so any boards in the JSON are listed and the line is added;
  - `board: unavailable (timeout)`, `board: unavailable (exit <n>)`, `board: unavailable (bad json)`.
- **Tests:** a Rust test bin `fake_aib`, declared beside `fake_ast_grep` and never installed, placed first
  on `PATH` by the tests. It covers the JSON shapes, each exit code and a timeout. No test reaches the real
  board.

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
     `running (output rewritten since zoneout)`.
  3. `quiet since <HH:MM>: <text>` — no end and no change.
     - `<HH:MM>` is the file's mtime in local time.
     - The next line is `check: tail <path>`.
     - This is not a claim that the task died.
  4. `open: <text>` — no end, and no baseline to compare: no path, the file missing or not a regular file
     at either moment.
     - No `check:` line here, since the path may mislead.
     - NUC #8375: with no path only `finished` is claimed.
- **Wake-up items** keep #19's `wake-up at <HH:MM>` line. An expired one is already gone from the seed.
- **The path is never re-derived;** it is the transcript's `toolUseResult.backgroundOutputPath` that #19
  keeps.

## 6. Hooks and timing

- **PreCompact keeps the subcommand `hook-snap`** *(r2; Q6 withdrawn, NUC to confirm)*.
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
  - **Thread start:** both side reads start on their own threads right after the payload is parsed, when
    `source == compact` and `harness == claude-code` and a project is resolved, **before** the main
    network read. They overlap it rather than following it:
    - the transcript scan for §4.1, bounded at 1500 ms;
    - the board call, bounded at 2 s.
  - **No stray spawns:** no other source and no other harness spawns either.
  - **Join:** each is joined before rendering with what is left of its own bound. A side that is not back
    in time prints its `unavailable (timeout)` line or, for the scan, leaves every item `open`.
  - Neither moves `RELATED_MIN_REMAINING` or the probe reserve, since both were started before the read
    that those budgets follow.
- **`cort zonein [--session <id>] [--root <path>] [-f json|lean]`** prints the note and the zonein view by
  hand.
  - It uses the stored `transcript_path`.
  - It has no watchdog. The board call keeps its 2 s bound and the scan its 1500 ms.
- **Lease:** compact renews only (#19 already does). The brief never prints `accept:` for a role this
  session holds (already true: a proposal is computed only for `role: unknown`).

## 7. Usage rows

Counts only, never text:
- `cort zoneout` (CLI row):
  - `fields_set` (the number of texts written);
  - `cleared` (0/1);
  - `refused_secret` (the number of fields refused);
  - `db_written` (the number of seed events written; absent with no role).
- `hook-remind`: `zoneout_nudged` (0/1), beside the existing outcome.
- `hook-snap`: `note` (0/1), `summary_bytes`.
- `hook-wake` on compact:
  - `note` (0/1), `note_age_s`;
  - `finished`, `running`, `quiet`, `open`;
  - `board_pending`, `board_new`, `board_outcome` (`ok`, `no_aib`, `exit_2`, `exit_3`, `timeout`,
    `exit_other`, `bad_json`, `skipped`);
  - `scan_outcome` (`ok`, `timeout`, `no_path`).
- A watchdog kill loses these fields, as it loses every other field: the existing `watchdog` row stands
  for it.

## 8. Tickets

i19-t6 (the scan defect, §4.1) lands before z3, which changes the same `scan`.

| ticket | what | files | depends |
|---|---|---|---|
| z1 | note data and verb: `Seed` new fields, apply keeps them, fold/`seed_due` note rules, seed event `note` (decode, `Unknown` fallback), `cort zoneout` (bounds, secret refusal, local write, per-role events with current items) | `snap_seed.rs`, `seed_store.rs`, `handoff.rs`, `handoff_store.rs`, `wake.rs` (`run_snap_core`), `main.rs` (verb, help), tests `snap_seed.rs`, `wake_seed.rs`, new `zoneout.rs` | t6 landed |
| z2 | `hook-snap`: stamp, `transcript_path`, output baselines, §3.1 stdout, `render_emit`; tests that asserted `{}`; then the manual `/compact` check | `wake.rs`, `main.rs`, tests `wake.rs`, `wake_seed.rs` | z1 |
| z3 | zonein view: `scan` ends with status, `note` section, liveness, seeded-to-zonein switch with degraded forms, scan thread in `hook-wake`, `cort zonein` (board part stubbed as `skipped`) | `snap_seed.rs`, `wake.rs`, new `zonein.rs`, `lib.rs`, `main.rs`, tests `wake_brief.rs`, new `zonein.rs` | z2 |
| z4 | board: `aib pending` thread, process-group kill, JSON reading, lines, failure lines, `fake_aib` test bin | `zonein.rs`, `wake.rs`, `rust/Cargo.toml`, new `rust/src/bin/fake_aib.rs`, tests | z3 |
| z5 | nudge in `hook-remind` (marker, baseline, harness gate); note handover in `hook-sleep` (prefix, order, dedupe, note-only sleep) | `main.rs` (`cmd_hook_remind`), `wake.rs` (sleep), tests `cli.rs`/`wake_seed.rs` | z1 |
| z6 | docs: `docs/memory.md` "Session wake", AGENTS.md (`hook-snap` output, zoneout, zonein), skill, help strings | `docs/memory.md`, `AGENTS.md`, `skills/cort/SKILL.md`, `main.rs` | z1-z5 |

- **Ordering:** z3, z4 and z5 touch `wake.rs`. z5 may run beside z3; the integrator merges z3 first.
- **Each ticket:**
  - one implementer (Sonnet Pro first, NUC #8372), no subagents;
  - reviewed by someone else: agy Hydrogen or oremcode, and GLM 5.4 is not used for review (#8349);
  - the full gate;
  - a bsr trial before done.

## 9. Open questions

To NUC (#8419 and the r2 notice); revision 2 is written on the recommended answers:
- R1: drop `--probe` from the note (§2.1).
- R2: keep the subcommand `hook-snap` instead of renaming it (§6).
- R3: zonein does not re-list reminders; `hook-recall` and `hook-remind` already do (§1).

## 10. NUC answers (#8375, 2026-12-10)

NUC decides cort design (supervisor, 11/14).

- Q1: default, plus the nudge line carries a copyable command template with every field (§3.2).
- Q2, Q3, Q7: defaults. Q6: default, withdrawn in r2 (§9 R2).
- Q4: cort may call `aib`, 2 s bound, never marks read, failure is one `unavailable` line.
  - Changed: list all unread messages to this name, mark those after zoneout `new`, at most 5 titles plus
    the total (§4.2).
  - cortgpu updates llm4cc on i514400RTX4060Ti (its `aib` had no `pending`): done, #8377.
- Q5: the three-state approximation; output paths from the transcript's start record, else `finished`
  only (§5).
- Review: Hydrogen and Ember (oremcode), never the author. Implementation: Sonnet Pro first.
- #8379/#8380: the session name comes first in `AIB_NAME`, exported per session by claudecat; the
  machine-wide value stays the machine name (§4.2).

## 11. Revision 1 review findings and where r2 settles them

| finding (H = Hydrogen, E = Ember) | r2 |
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
