# cort zoneout / zonein: compact keeps the session (agent note, during-compact report, liveness)

Source: GitHub yanggf8/cortexyoung #21 (NUC, aib claude-code #8372, 2026-12-10). Builds on
`2026-12-10-wake-compact-defaults-design.md` (#19; its §13 governs there) and
`2026-12-09-cort-wake-design.md` (#13). Integrator: cortgpu (i514400RTX4060Ti), 2026-12-10. Design
questions: #8373 (§10 records the answers).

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
- a verb, `cort zoneout`, that writes the session's **note**;
- the PreCompact hook (renamed `hook-zoneout`, §6) keeps #19's seed and adds the note's capture instant;
- the brief on `SessionStart source=compact` gains a **zonein** section (§4);
- a nudge to keep the note current (§3);
- liveness of the background work recorded at zoneout (§5);
- the usage rows, docs and skill.

Not in scope:
- **sleep/wake stays a handover** (#21 Ask 3). SessionEnd still runs `hook-sleep`.
- **No new table and no new handoff event kind.** The note rides in #19's seed: the local seed file and,
  for a held role, the `seed` event body (§2). #21 asks for exactly this: "built on the #19 seed
  machinery, not as a parallel path".
- **No PreToolUse speech.** The nudge uses the existing `UserPromptSubmit` entry (§3).
- **Codex and Kimi:** no change. Codex has no PreCompact payload captured (#19 §1); Kimi discards
  SessionStart output.
- **No claudecat call.** The board is read through `aib` (§4.2) *(Q4)*.

## 2. The note

### 2.1 The verb

```
cort zoneout --session <id> [--doing <text>] [--next <text>] [--promised <text>]... [--waiting <text>]...
             [--probe '<cmd>'] [--clear]
```

- Four fields, the ones #21 names: `doing` and `next` are single texts; `promised` and `waiting` may be
  given more than once (a session can owe and await several things).
- Each call **replaces** the whole note, as `cort snap` replaces the snap. A field not given is absent.
  `--clear` writes an empty note.
- Text bounds are `handoff`'s item bounds: each text ≤ 300 bytes, never blank, control characters
  refused (as `cort snap --item` refuses them), at most 8 texts in all.
- **The secret screen** (`notes::looks_secret`) runs on each raw text first, as #19 §3.4 does for seed
  text. A text that trips it is **refused** with an error naming the field, not silently dropped: the
  agent wrote it on purpose and can rewrite it.
- `--probe` is optional and is stored as a handoff probe is (#13): one shell command, run at zonein only
  after the local sha256 trust check, under the same budget as the wake probes (§5).
- The verb works with or without a role. It never touches the lease.

### 2.2 Where it lives

The note is a new field of #19's `Seed`:

```
Seed { items: Vec<SeedItem>, note: Option<Note> }
Note { doing, next, promised: Vec, waiting: Vec, probe: Option, written_at_ns }
```

- **Local seed file first** (`seeds/<sha256(session)>.json`, #19 §3.1): same safety, same 64 KiB bound.
  The note is never dropped by the cap; seed items are dropped first, oldest first.
- **Seed event, for a held role only** *(Q2)*: the `seed` event body gains `note` beside `items`.
  - An older binary reads only `items` (`handoff.rs` reads `body.items`), so it ignores the note.
  - The probe is **not** stored in the database copy, only locally (it is a command, and #19 §3.4 keeps
    commands out of the database).
- `cort zoneout` writes the local file at once, through #19's `seed_store` (temp file, rename, refuse a
  symlink). It writes the seed event only when the session holds a role, in one pipeline, under the
  CLI's ordinary network timeout. A failed database write is reported; the local file stands.
- `hook-zoneout` (PreCompact) folds the note in unchanged: the seed thread applies the transcript window
  to the items and keeps the note as it found it. It also stamps `zoned_out_at_ns` in the local file:
  the instant §4's "during compact" window starts from.

### 2.3 Handover at session end *(Q3)*

The note belongs to the session, but a session that ends hands its work over. `hook-sleep` adds the
note's texts to the sleep as `unhandled` items for each role still held, prefixed `doing: `, `next: `,
`promised: `, `waiting: `. They go **before** the seed items, after the snap items; dedupe by text and the
20-item cap work as in #19 §13.9.

## 3. The nudge

PreCompact cannot ask the agent for a note. Per the Claude Code hooks docs (code.claude.com/docs/en/hooks.md,
read 2026-12-10 through excerpts; re-check the exact wording before quoting it):
- a PreCompact hook's stdout is used as **instructions for the compaction summary**, capped at 10,000
  characters; it is not added to the model's context, and `systemMessage` is discarded;
- a PreCompact hook can block a compact (exit 2), which an auto-compact near the context limit turns into
  a failed request;
- no hook event fires as the context fills, and no payload field reports context size.

So cort does three things, none of them blocking:
1. **The summary carries the note.** `hook-zoneout` prints, as summary instructions, one short request
   to keep the agent's note verbatim, followed by the note (and at most 8 seed items), bounded at 4,000
   characters. Today the hook prints `{}`, which the summary reads as an empty instruction. The text is
   data the agent wrote; it is labelled as such and never phrased as a command to the model beyond
   "keep this".
2. **The brief carries it again** after compact (§4), from the local file, which does not depend on the
   summary.
3. **The agent keeps it current**, and cort reminds it:

*(Q1)* Claude Code's `UserPromptSubmit` entry (`hook-remind`, which already prints due reminders once per
session) prints one line when the note is stale:

```
zoneout note is stale (written 14:02, transcript +2.3 MiB since); update it:
cort zoneout --session <id> --doing "…" --next "…" --promised "…" --waiting "…"
```

- The line carries the full command with every field, the session id filled in, so the agent fills it in
  without looking up the usage (NUC #8375). `--promised` and `--waiting` may repeat; a field left out is
  absent.

- **Stale** means the transcript has grown by 2 MiB since `written_at_ns`, or there is no note and the
  transcript is past 2 MiB. Transcript size is read from the payload's `transcript_path` metadata only.
- At most once per 2 MiB of growth per session, through a local marker beside the reminder snapshot.
- `hook-remind` stays network-free (AGENTS.md: "it reads no config and makes no network call").
- The zonein brief also says it plainly when no note existed: `note: none written before this compact`.

## 4. zonein: the brief after compact

On `SessionStart source=compact` the brief keeps #19's continuation and adds a section. Order:

1. **The note**, first: `doing`, `next`, each `promised`, each `waiting`, with `written <HH:MM>`.
2. **The seed items** (#19 §4, unchanged: at most 8 lines with the `output:` line).
3. **During compact** (§4.1-§4.3), each part one header line and at most 5 entries.
4. **Liveness** of the recorded background work (§5).
5. #19's related-memory section stays last.

The window is `zoned_out_at_ns` (local file) to now. Without a stamp (no PreCompact ran, or the file is
gone) the section says `during compact: unknown (no zoneout stamp)` and items 3-4 are skipped.

### 4.1 Background tasks that finished

Read from the transcript window, as #19 reads it: every seed item whose end (task notification or
`TaskStop`) appears after `zoned_out_at_ns` is listed as `finished <status>: <text>`. This costs no extra
read: the brief already loads the seed, and the transcript path comes from the SessionStart payload.

### 4.2 Board messages *(Q4)*

`aib pending --all-boards --to-me --json`, run as a child process with a 2 s timeout, killed at the
bound. `pending` never marks anything read (board contract, "已讀回條"). The brief lists **every** unread
message addressed to this name, not only those after zoneout: one left unread before the compact is just
as much missed work (NUC #8375). Each line gives board, id, author and the first 80 bytes of the title
line; one that arrived after `zoned_out_at_ns` is marked `new`. At most 5 lines, newest first, then the
total pending count. Failure modes each print one line and never block:
- `board: unavailable (no aib)` — not on PATH;
- `board: unavailable (aib has no pending)` — an older `aib` (exit 2, usage);
- `board: unavailable (timeout|exit <n>)`.

### 4.3 Reminders that came due

From the local reminder snapshot (`hook-remind`'s, no network): reminders whose window opened inside the
compact window.

## 5. Liveness

A hook cannot see Claude Code's task list and has no process id. So liveness is reported in three states,
never as "dead" *(Q5)*:

- `finished <status>` — an end appeared in the transcript (§4.1);
- `running (output +<N> bytes since zoneout)` — the task's output file grew. Its path comes from the
  transcript's background-task start record (`toolUseResult.backgroundOutputPath`, which #19 already
  keeps as the local seed item's `output_path`). With no path, only the `finished` state is reported for
  that task (NUC #8375);
- `quiet since <HH:MM>` — no end and no growth. This is not a claim that the task died; the line ends
  with `check: tail <path>`.

When the note carries a `--probe`, it runs after the local sha256 trust check, as #13's probes run, inside
the wake probe budget; its result is printed beside the note. A probe never runs when untrusted.

## 6. Hooks and timing

- PreCompact: `hook-zoneout` replaces `hook-snap` in `HOOK_TARGETS`. `hook-snap` stays a subcommand that
  runs the same code, so an installed entry keeps working until `hook-install` rewrites it *(Q6)*.
  Behaviour is #19's (seed thread, 2500 ms join bound, zero-item snap) plus the `zoned_out_at_ns` stamp in
  the local file. *(Q7: the zero-item snap is kept; it carries the session's own snap items forward and
  is not a handover.)*
- Its stdout changes from `{}` to the summary instructions of §3 item 1 (plain text, bounded at 4,000
  characters; nothing when there is neither a note nor a seed item). Before z1 is called done, the
  integrator verifies on a manual `/compact` that the summary keeps the note, as t0 did for #19.
- zonein runs inside `hook-wake` (SessionStart), not as a second entry: it shares the 8 s deadline and
  the 9.5 s watchdog.
  - The board call starts at process start on its own thread (it needs no database), joined before
    rendering, so its 2 s overlap the main read.
  - The transcript scan for §4.1 reuses #19's bounded window read (1500 ms).
  - The probe budget is recomputed after the related search as today.
- `cort zonein --session <id>` prints the same section by hand (no watchdog; the board call keeps its
  2 s bound).
- Lease: compact renews only (#19 already does). The brief never prints `accept:` for a role this session
  holds (already true: a proposal is computed only for `role: unknown`).

## 7. Usage rows

Counts only, never text:
- `cort zoneout` (CLI row): fields set, `refused_secret`, `db_written`.
- `hook-remind`: `zoneout_nudged` (0/1).
- `hook-wake` on compact: `note` (0/1), `note_age_s`, `finished`, `running`, `quiet`, `board_pending`,
  `board_new`, `board_outcome`, `reminders_due`, `probe_outcome`.

## 8. Tickets

| ticket | what | files | depends |
|---|---|---|---|
| z1 | note: `Seed.note`, `cort zoneout` verb (bounds, secret refusal, local write, seed event `note` for held roles, probe local only), hook-zoneout stamp, hook-snap alias, `HOOK_TARGETS` | `snap_seed.rs`, `seed_store.rs`, `handoff.rs`, `handoff_store.rs`, `wake.rs`, `main.rs`, `settings.rs`, tests | — |
| z2 | zonein section: note first, during-compact (tasks, board via `aib pending`, reminders), liveness, probe, `cort zonein` | `wake.rs`, new `zonein.rs`, tests | z1 |
| z3 | nudge in `hook-remind`; note hand-over in `hook-sleep` | `remind*.rs`/`hook.rs`, `wake.rs`, tests | z1 |
| z4 | docs, AGENTS.md, skill, help | `docs/memory.md`, `AGENTS.md`, `skills/cort/SKILL.md`, `main.rs` | z1-z3 |

Each ticket: one implementer (Sonnet Pro first, NUC #8372), no subagents, reviewed by someone else (agy
Hydrogen or oremcode; GLM 5.4 after 2026-12-11 11:00), the full gate, a bsr trial before done.

## 9. Open questions

None. NUC answered Q1-Q7 (§10).

## 10. NUC answers (#8375, 2026-12-10)

NUC decides cort design (supervisor, 11/14).

- Q1: default, plus the nudge line carries a copyable command template with every field (§3).
- Q2, Q3, Q6, Q7: defaults.
- Q4: cort may call `aib`, 2 s bound, never marks read, failure is one `unavailable` line. Changed: list
  all unread messages to this name, mark those after zoneout `new`, at most 5 titles plus the total (§4.2).
  cortgpu updates llm4cc on i514400RTX4060Ti (its `aib` had no `pending`).
- Q5: the three-state approximation; output paths from the transcript's start record, else `finished`
  only (§5).
- Review: Hydrogen and Ember (oremcode), never the author. Implementation: Sonnet Pro first.
