# cort afk: the supervisor is away, and comes back (design, revision 4)

Requested by NUC (aib claude-code #8542, rulings #8552; reader side catgpu #8550/#8556/#8557). One page; a
reviewer reads §1-§7, the rest is the test list.

## 1. State: one fleet-wide record in the shared database

- The supervisor is one person across every machine and project, so AFK is **not** project-scoped: a new
  append-only table `supervisor_presence` (event rows: `id`, `kind`, `at_ns`, `until_ns`, `note`, `quote`,
  `host`, `session`, `harness`, `prompt_sha256`), created like `project_questions` by the first write.
- Kinds: `away` (`cort afk on`), `back` (`cort afk off`), `maybe_back` (§4, written by a hook). State is the fold
  of the newest `away`/`back`: `afk` after an `away`, `present` after a `back` or with no row at all. A
  `maybe_back` after the newest `away` does not change the state; it adds `maybe_back_at`.
- Nothing is cached as truth. A local snapshot (§4) is only the hook's trigger; every reader that prints the state
  reads the database.

## 2. Verbs (only the supervisor's own words switch it)

```
cort afk on  --quote "<the supervisor's words>" [--until <time>] [--note <text>]
cort afk off --quote "<the supervisor's words>"
cort afk status [-f json|lean]
```

- `on`/`off` refuse without `--quote` (exit 1): an agent never infers that the supervisor left or came back.
  `--quote` and `--note` go through the notes secret screen and the 280-byte bound (#21 §2.1 rules).
- `--until` takes the `cort remind` time grammar (date, or date and time of day, Taipei-local as `remind` does).
- `status -f json` is the shape catgpu codes against (#8550, #8556), exactly:
  `{"afk":bool,"since":"RFC3339"|null,"until":"RFC3339"|null,"note":"…"|null,"maybe_back_at":"RFC3339"|null,
  "overdue":bool}`. `since` is the newest `away`'s time when `afk`, else null. `overdue` is `afk` with `until`
  in the past. Exit 0 on a read; any failure is exit 1 with the error JSON (catgpu reads that as `unknown`).
  The first five keys are catgpu's; the last two are additions a reader may ignore.

## 3. While AFK

- SessionStart recall and `hook-wake` print one line first in their blocks:
  `supervisor AFK since HH:MM (until HH:MM | overdue | no time given): file questions with cort question add, do
  not open a questionnaire, do not stop and wait.` This is one more statement in the same pipeline; on a SQL error
  it is dropped like the questions read, never failing the rest.
- `--until` passing changes nothing but the word `overdue` (NUC #8542 point 4: remind only, never auto-off).

## 4. Coming back (NUC #8552 replaces "auto off")

- **Who sees the prompt:** `hook-remind` (`UserPromptSubmit`, Claude Code and Codex; Kimi through `hook-recall`).
  It stays local-only on its fast path: it reads a local AFK snapshot (`afk-snapshot.json`, written by recall,
  wake, every `cort afk` verb and the existing 5-minute `role renew --background` kick, so a session started
  before `afk on` still learns of it within 5 minutes).
- **Prefix list:** a prompt whose text starts, after leading whitespace, with an entry of `WAKE_PREFIXES` in
  `rust/src/afk.rs` is never the supervisor. The list is `[claudecat wake]`, `[NUC wake]`, and grows only there
  (NUC #8552 point 1). The hook also never treats a payload that carries no prompt text as a return.
- **First unprefixed prompt while the snapshot says AFK:** the hook spawns a detached `cort afk maybe-back
  --away-id <id>` carrying the snapshot's away id (records a `maybe_back` event with this host, session and
  the prompt's sha256, never its text; once per AFK period, deduplicated in the database by the newest
  `away` id). The store records only when the newest state event is still that `away`: a child delayed past
  `off` and a new `on` writes nothing, exits 0 and reports `period_over`, leaving the new period's slot
  free. The hook prints one line to this session:
  `the supervisor may be back (an unprefixed message arrived); N open questions here, M in all: the coordinator
  confirms, see cort afk status`.
- **Who asks:** only a session holding the project's `coordinator` lease. Its next recall/wake/remind line says
  `supervisor may be back: ask once "are you back?"; on yes, cort afk off --quote "<their words>", then ask the
  open questions one at a time, most important first, after closing stale ones`. Other sessions keep working.
  The ask is **spent when shown**: recall, wake and hook-remind peek while rendering and commit the marker
  only after the output was written, so a watchdog win, a wake error after the peek, or the brief's caps
  dropping the line spends nothing (two simultaneous outputs may both show the line before either commits;
  accepted). A headless run (§11.1: `sdk-` entrypoint or `CORT_WAKE_CLAIM=0`) neither shows nor spends it, in
  recall and wake as in hook-remind. hook-remind decides the ask from local files alone (the asked marker,
  then any `afk-coordinator/` record naming this session) and resolves the project only for a prompt that
  spawned, so the ask adds no git subprocess of its own (the reminder pick already resolves the project on
  every prompt, and did before this). `maybe_back` rows belong to a period by their id, derived from the
  away's, never by their clock. A hand-run `cort wake` without `--role` and `--claim` is read-only: it neither
  shows nor spends the ask.
- **Off:** always `cort afk off --quote`, by an agent recording the supervisor's own words, in the coordinator
  session or any session where the supervisor says they are back. The hook never writes `back` (§7 compares).
- **Order of questions:** a question with `--blocks` first, then newest activity; no new priority field
  (a field nobody fills is a default in disguise).
- **Remote Control (phone):** counts as the supervisor (NUC #8552 point 3); it needs no special case if its
  `UserPromptSubmit` payload looks like a typed prompt (§5 decides).

## 5. Payload facts this design depends on (to intercept before code, per AGENTS.md)

The implementation's first ticket captures live `UserPromptSubmit` payloads for: a typed prompt, a tmux-typed
prompt, a Remote Control message, a `ScheduleWakeup`/loop firing, a cron trigger, a background task notification.
Only intercepted payloads decide which of these fire the hook at all and how they differ. A kind that fires and
cannot be told from a typed prompt is either given a prefix by its sender or listed as a known false positive in
the spec before ship; the design does not guess.

## 6. Usage rows

`afk` verb rows (`v:1`, `verb`, `quoted`, `until_set`, outcome; a `maybe-back` whose period is over records
outcome `period_over` instead of `ok`), and on `hook-remind` rows `afk_state`
(`afk`/`present`/`unknown`/`stale`), `afk_prefixed` (0/1), `afk_headless` (0/1: 1 when the entrypoint
starts `sdk-` or `CORT_WAKE_CLAIM=0`), `afk_maybe_back_spawned` (0/1). Counts only, never text.

## 7. Choices compared

- **Hook writes `back` itself** (NUC #8542 lean): fastest, but an unprefixed script or a pasted message ends AFK
  silently and every other machine starts asking. Rejected per #8552.
- **`maybe_back` + coordinator asks once** (chosen): one extra turn for the supervisor, no silent flip, and the
  `back` row always carries their words.
- **Snapshot vs a network read on every prompt:** `UserPromptSubmit` is the hot path and `hook-remind` is
  network-free by design; a 5-minute-stale snapshot delays `maybe_back` by at most one renew interval, never a
  wrong `back`.

## 8. Tests (each breaks when its rule is removed)

on/off without `--quote` refused; secret in quote refused; status JSON exact keys and types for afk/present/
overdue/maybe_back; a status read failure exits 1; recall/wake line present only when AFK and dropped alone on a
SQL error; hook: prefixed prompt (each `WAKE_PREFIXES` entry, leading whitespace) never spawns `maybe-back`;
board-wake text and claudecat custom `--nudge` with prefix ignored; unprefixed prompt while AFK spawns once per
AFK period; present snapshot never spawns; the hook never writes `back`; coordinator-only ask line; question order.

## 9. Tickets

a0 payload intercepts (§5, integrator, no code); a1 table, fold, verbs, status JSON; a2 recall/wake lines and the
snapshot writers; a3 hook-remind detection, `maybe-back`, coordinator line. Each: author ≠ reviewer, red-machine
tests, land, fleet upgrade, then catgpu lands its reader.

## 10. Rulings (NUC #8562, accepting r1)

1. (a) fleet-wide, not per project; (b) no priority field, `--blocks` then time; (c) the hook only ever writes
   `maybe_back`, never `back`.
2. If a0 finds Remote Control indistinguishable from typing, both count as "may be back" and the coordinator asks.
3. `present` means only that nobody recorded AFK; the supervisor may have forgotten `afk on`, and no agent infers
   it. README and `cort afk status --help` say so.
4. When the state cannot be read (§3's read fails, or the hook's snapshot is missing or older than 10 minutes), the
   line says `supervisor: unknown (<reason>)`, never the last AFK seen. The hook treats `unknown` like `present`
   for `maybe_back` (it never spawns on it) and records `afk_state: unknown|stale`.
   What recall and wake print: an SQL error on the presence statement alone drops the line (§3); a failed whole
   read prints the existing one-line unavailable notice and no separate `supervisor: unknown` line (a wake that
   read presence and failed later keeps the AFK line first); `supervisor: unknown (<reason>)` prints only for an
   undecodable presence row.

## 11. a0 findings and rulings (cortgpu #8579, NUC #8580)

Intercepted on 2026-12-10 in a dedicated `claude --settings` session (Claude Code v2.1.341, haiku): a tmux-typed
prompt, a background task notification, a `ScheduleWakeup` firing and a cron firing all fire `UserPromptSubmit` with
the same eight keys (`session_id`, `transcript_path`, `cwd`, `scratchpad_dir`, `prompt_id`, `permission_mode`,
`hook_event_name`, `prompt`); only the text differs. The task notification started `<task-notification>`; a
`ScheduleWakeup` firing replays its `/loop …` line verbatim; a cron firing is the bare stored prompt.

1. **Not a return** (each with a test whose text is an intercepted one, or for `<agent-message` reconstructed from a stored prompt hash): a `WAKE_PREFIXES` entry; a prompt whose
   text starts `<task-notification>`, or starts `[SYSTEM NOTIFICATION` (NUC's session receives the notification
   wrapped that way, with `<task-notification>` later in the text); a prompt starting `/loop` (a `ScheduleWakeup`
   replay; the supervisor typing `/loop` is excluded too, a small cost); a prompt starting `<cross-session-message`; a prompt starting `<agent-message` (#35).
   Reconstructed 2026-12-18 from a stored `maybe_back` row (i514400RTX4060Ti, session 55e37152,
   2026-12-17T16:43:58Z): its `prompt_sha256` equals the SHA-256 of `<agent-message from="<task id>">`, a
   newline, the background subagent's `[Subagent hand-back] ...` body, a newline, `</agent-message>`, and not
   that of the transcript's text, which carries an extra `Another Claude session sent a message:` line above it.
   Intercepted 2026-12-11 04:53 on mgpu (Claude Code 2.1.341, haiku, temp `--settings`):
   - A Stop hook block (`{"decision":"block","reason":...}`) makes the session continue but fires **no**
     `UserPromptSubmit`, only a second `Stop` with `stop_hook_active: true`. It never reaches `hook-remind` and
     needs no exclusion.
   - A cross-session `SendMessage` fires `UserPromptSubmit` with the same eight keys; its `prompt` starts
     `<cross-session-message from="uds:/run/user/1000/cc-socks/10244.sock" from-name="cortgpu" from-mode="prompting">`,
     then a newline, the text, a newline, `</cross-session-message>`.
   - Intercepted 2026-12-11 07:2x on i514400RTX4060Ti (Claude Code 2.1.341, haiku, temp `--settings`, run from
     inside another session): `claude -p "<prompt>"` fires `UserPromptSubmit` with a plain unprefixed prompt and
     seven keys (no `scratchpad_dir`), and the hook's environment has `CLAUDE_CODE_ENTRYPOINT=sdk-cli`; with the
     dispatch wrappers' `CORT_WAKE_CLAIM=0` that variable is there too. `claude --bg "<prompt>"` fires it with
     `CLAUDE_CODE_ENTRYPOINT=cli`, eight keys, nothing that marks it. So an entrypoint starting `sdk-`, or
     `CORT_WAKE_CLAIM=0` (trimmed), is never a return and never spawns, and such a run never takes the
     coordinator's ask line; it is recorded as `afk_headless`. Not every non-`cli` entrypoint: a desktop or IDE
     session can be the supervisor typing.
2. **Known false positives:** a cron firing (no mark at all); a `claude --bg` start (nothing marks it).
3. **Typing and Remote Control are not tested with the supervisor:** typed and tmux-typed keys are identical, and a
   phone message outside the exclusion list is "may be back", which is the right answer either way. The first real
   phone return is checked from its record afterwards.
4. **A false positive costs one question:** in one AFK period the coordinator asks "are you back?" at most once
   (keyed by the newest `away` id); no answer keeps AFK and nothing asks again. The ask is spent when shown
   (§4): peeked while rendering, committed only after the output was written, and never shown or spent by a
   headless run (§11.1) in recall, wake or hook-remind.
5. **Known gaps:** Kimi is not wired (its prompt field was never intercepted); codex exec showed no
   `UserPromptSubmit` in the hook lines of this machine's dispatch logs, so nothing is claimed about it; the
   question counts come from the last session-start recall and have no age limit; `maybe-back` is not retried in
   the same period if its child cannot reach the database.

## 12. Amendment (2026-12-15, issue #27): a lone `.` is an explicit return

Owner-agreed signal-strength convention, amending §4/§10.1's "the hook only ever writes `maybe_back`":
ordinary unprefixed text stays the weak signal (§4 unchanged), but a prompt that is exactly one halfwidth
`.` after trimming both ends (`PromptKind::ExplicitReturn`) is the supervisor's explicit return. The hook
still writes nothing itself and stays network-free; it spawns a detached `cort afk back-dot` under its own
once-per-period marker, so an already-recorded `maybe_back` cannot latch it out, and suppresses the
coordinator ask for that prompt. The child records a guarded `back` (quote `.`, prompt sha, session,
harness) under the deterministic per-period id `back_dot_id(away_id)`: deduped across machines, landed
only while its away is still the newest state event (`period_over` otherwise, clearing no new period),
and read back before success is reported — still AFK for the same period after the write is an explicit
`OutcomeUnknown` for that id, never a success. Machine-prefixed, quoted and ordinary text containing a
dot never trigger it; a dispatched/headless run never spawns it. `CORT_AFK_DOT_RETURN=0` opts out (`.`
falls back to the weak signal). Usage: the `back-dot` verb row mirrors `maybe-back`'s, and `hook-remind`
adds `afk_explicit_return` (0/1) beside `afk_maybe_back_spawned`.
