# cort wake: compact carry-over by default (role proposal, seeded working set, targeted recall)

Source: GitHub yanggf8/cortexyoung #19 (webfunction-tpm, 2026-12-10), UC1-UC6 and Asks 1-5. Builds on
`2026-12-09-cort-wake-design.md` (#13, Revision 5 governs there; its §11 "As landed" is the baseline here).
Integrator: cortgpu (i514400RTX4060Ti), 2026-12-10. Dispatched by NUC (aib claude-code #8240). Design
questions: #8242, answered in #8245 (§10). **Revision 2** follows GLM 5.4's block review of revision 1:
the seed is its own event kind and never enters a snap's `items`, its window is incremental, and the
role proposal also guards on placement. §11 maps each finding to the section that answers it.

## 0. The problem

Every step of the compact path is opt-in: a role has to be defined and assigned, items have to be written
with `cort snap --item`, and recall has to be asked for by topic. In the reported case none of the three
happened, so the session came back from compact with `role: unknown`, no items and the generic top-15.
This spec makes each step happen by default, without turning any hook into one that talks to the agent
outside its own brief.

## 1. Scope and non-goals

In scope: the `hook-wake` brief (Claude Code and Codex share it), `hook-snap` (PreCompact), `hook-sleep`
(SessionEnd), a new handoff event kind `seed`, `--as agent-proposal`, the usage rows of these hooks, and
the docs and skill.

Not in scope:
- `hook-recall` is untouched. Targeted recall lives in `hook-wake` (§5).
- **No call to claudecat** in either direction (#13 Revision 5; NUC #8245 agreed). Role proposals use cort's
  own data only (§2).
- **No PreToolUse nudge.** PreToolUse records a row and kicks collection, and speaks only through a
  configured gate's deny. That has been the rule since 2026-10-25 (T5/T6). UC3 is met by seeding (§3).
- **No memory tiers, tags or trees** (#11 2b). Targeted recall calls the existing
  `memory_store::search_with`, which owns visibility. When 2b lands, tags may become one more way to aim
  it. #19 does not wait for 2b.
- **Not seeded:** `TaskCreate`, `TaskUpdate`, `TodoWrite`, `CronCreate` and `Monitor`. None of them occurs
  in this machine's 1,335 transcripts (2.3 GB), so their shapes are unverified, and the repo wires only
  shapes it has seen. A later ticket adds each one from a captured transcript.
- Codex: it gets §2 and §5 through the shared brief. It gets no seeding, because there is no Codex
  PreCompact/SessionEnd payload. Kimi: no change.

## 2. Role resolution proposes a default (UC2, Ask 1, Ask 4)

Today `Resolution::Unknown` prints `role: unknown`, the roles assigned to this host, and "ask the human".
The new brief keeps the first two. In place of the third, it prints a **proposal** and the **one line**
that accepts it. A role is **blocked** when it has an unreleased lease (live or stale) or a placement on
another host.

| state | brief says | proposal |
|---|---|---|
| no role defined in the project | `no roles are defined in this project yet` | `coordinator`, unless blocked |
| roles defined, none assigned to this host | `no role is assigned to this host (<host>)` | the unblocked defined role, ordered by lowest `--priority`, then first-define time, then name (#13 §7) |
| roles defined, none assigned here, every one blocked | `no role is free for this host; run cort role who` | none |
| roles assigned here, all held by others | (unchanged list of holders) | none |
| this session never claims (headless, `CORT_WAKE_CLAIM=0`) | the proposal as information | no accept line |

The accept line is one shell line. **Its order is claim first, then place:**
`accept: cort role define coordinator --as agent-proposal && cort wake --role coordinator --claim --session <session> && cort role assign coordinator --host <host> --as agent-proposal`.
`define` is left out when the role is already defined. Two sessions accepting at once:
- An agent-proposal `define` refuses when the card already exists, so the loser's chain stops at `define`.
- When the card already existed, both chains reach the claim. #13 §4's claim rule lets the earliest live
  claim win, and the loser releases. Because `assign` comes after the claim, the loser never leaves a
  placement behind.

The proposal is a pure function over the folded cast, unit-tested without a network.

**Guards (NUC #8245):**
- **(a) No second coordinator.** A blocked role is never proposed. With a holder, the brief prints the
  holder (session, host, last seen, state) and no accept line. This covers a `coordinator` placed on
  another host (the reviewer's I2) as well as one held by a lease. NUC had two coordinators on 2026-12-09,
  and the supervisor corrected it.
- **(b) Provenance.** An agent-run accept is recorded as `as: "agent-proposal"`, never `as: "human"`.
  `role show`, `role who` and the wake card print `(agent proposal)` beside such a definition or
  placement.
- **Permission.** The permission to run the accept line without asking covers that line only. A takeover
  (`take over with cort wake --role R --claim`) still needs a human, as in #13 §11. The skill text says so.

`--as agent-proposal` is a new value of the existing `--as` field (older binaries check only for
`human`, so they treat it as no authority). The store re-checks it against its own read:
- `assign`: allowed only for this machine's hostname, only when the role is not blocked apart from this
  session's own live claim, and only when this session holds that role's live lease. Otherwise
  `role_proposal_refused`, naming the blocker.
- `define`: allowed only when the role is not yet defined. `define` gains `--as` for this; the value is
  recorded on the card. Known limit, stated in the docs: a plain `define` without `--as` still replaces a
  card, as today.
- `unassign`, releasing another session's lease, and `undefine`: refused (`role_not_permitted`).

When the role is known and this session has neither snap items nor a seed (§3), the brief says so
(Ask 4): `snap: none for this session yet; run cort snap --item "<text>" for work the transcript cannot
show`.

## 3. The seed: PreCompact captures the working set (UC3, Ask 2)

### 3.1 What a seed is

A **seed** is the session's open background work as the transcript shows it. It is never part of a
snap's `items`, so a snap's item ids and the adopt/drop fold are untouched (reviewer B2). A seed is
written in two places:
1. **Always, first: a local file**, `seeds/<session>.json` under the memory data directory. It is written
   atomically (temp file then rename), mode 0600, and holds at most 64 KiB. It may hold the background
   task's output path, which never leaves the machine.
2. **Only when the session holds a role: a `seed` event** in `project_handoffs`, carrying `session`,
   `role` and `items` (text only, with no output paths). `seed` is a new kind. An older binary reads it as
   `EventKind::Unknown` and changes nothing, which `rust/src/handoff.rs` already guarantees and a test
   pins (reviewer B1). The newest `seed` of a session replaces its earlier ones in the fold.

A role-less session (UC5 workers) therefore writes nothing to the shared database. Its seed lives in the
local file alone and serves only that same session after compact on the same machine.

### 3.2 Which transcript lines count (verified shapes)

The shapes below were read from this machine's transcripts (reviewer M1) and from the t0 capture (§9).

| kind | starts | ends | item text (≤ 300 bytes) |
|---|---|---|---|
| background task | `assistant` `tool_use` with `input.run_in_background == true`, whose `tool_result` is not `is_error` and whose `toolUseResult.backgroundTaskId` gives the id | a `user` line whose `<task-notification>` carries that `<task-id>` with a status of completed, failed, killed or stopped; or a `TaskStop` for that id | `background <id>: <description>`, or `background <id> (no description)` (5.8% have none) |
| scheduled wake-up | `ScheduleWakeup` `tool_use` (`delaySeconds`, `reason`) | its fire time (`tool_use` timestamp + `delaySeconds`) has passed, a later `ScheduleWakeup` replaces it, or `stop: true` | `wake-up at <local HH:MM>: <reason>` |

- A notification counts only on a `type: user` line whose message text is the notification. Copies
  inside `queue-operation`, `attachment` or `api-request-blob` lines are skipped, and so is a substring
  inside command or pasted text.
- A notification line with no status ends nothing.

### 3.3 The window is incremental (reviewer B3)

The seed is: the **previous seed's open items** (from the local file, or from the latest `seed` event
when the file is absent), **minus** those whose end appears in the window, **plus** starts found in the
window that have no end there.

The window is the **last 16 MiB of the transcript file**, read line by line from the first complete line.
It is not "since the last boundary", so work started before an earlier compact is still carried. A
background task started before the window and never seen ending stays open until its end appears. A
wake-up stays open only until its fire time.

### 3.4 Privacy (reviewer M3)

- Only the fields named above are stored: never a command, a prompt, a tool result, or (in the database)
  a path.
- Each text is screened **whole, before truncation**, by `notes::looks_secret`. That screen is a coarse
  test for credential-looking text, not a proof of privacy. An item that trips it is dropped, and the
  drop is counted.
- `description` and `reason` are free text the model wrote. The skill tells agents to keep them
  short and plain.

### 3.5 Time (reviewer I4)

- `hook-snap` has the 5 s PreCompact limit, a 4 s network deadline (`HOOK_END_DEADLINE`) and a 4.5 s
  watchdog.
- The transcript read runs on its own thread, alongside the network read of the handoff tables. The read
  gives up at 1500 ms after process start and keeps what it has, counted as `seed_read_gave_up`.
- The local file is written as soon as the seed is computed, before any network write, so a cold database
  cannot lose it. The `seed` event (role sessions only) is written in the same pipeline as the existing
  zero-item snap.
- Reading: a full `jq` parse took about 60 ms for 4 MiB and 205-225 ms for 16 MiB, on i514400RTX4060Ti
  (WSL2, warm cache, GLM 5.4's review). t2 measures cort's own parser on the same file sizes and on the
  macOS host, and writes the readings into this section before the bound is final.

### 3.6 Usage row

The row gains counts only: `seeded`, `seed_dropped_secret`, `seed_text_truncated`, `seed_read_gave_up`
and `trigger` (manual or auto). It never carries text.

## 4. Sessions with no role, background jobs, workers (UC4, UC5)

- **Background job (UC4).** A `claude --bg` session reports `CLAUDE_CODE_ENTRYPOINT=cli`, captured in t0
  (§9). It is therefore an interactive session for the claim rule: it gets §2's proposal and may claim.
  No rule changes. A dispatch wrapper that starts one still sets `CORT_WAKE_CLAIM=0`.
- **Worker (UC5)** (`CORT_WAKE_CLAIM=0`, or a headless entrypoint such as `-p`):
  - It never claims.
  - PreCompact writes its seed to the local file only (§3.1).
  - After compact, its brief shows `continuing (no role)`, followed by the seeded items from the local
    file.
  - Nothing of it is adoptable, nothing goes to the database, and `hook-sleep` writes nothing for it.
- **A session that loses its role** (taken over while it was away) keeps its local seed. Its role-scoped
  `seed` event stays under the role it held, where the new holder sees it as the previous session's work
  (reviewer M2). Nothing moves between roles.

## 5. Targeted recall in the wake brief (UC1, Ask 3)

On `source` compact or resume, the brief gains the section `related memory (from your in-flight
items)` when this session has snap items or a seed. On startup or clear, the same section is built from
the items offered for adoption.

- **Query:** one `memory_store::search_with` call, which owns visibility, as recall does. Its query is the
  text of the newest item: the agent-written snap item first, else the newest seeded item, with the kind
  prefix and task id stripped. Today's search ANDs every word of a query, so mixing several items would
  match almost nothing (reviewer M4). At most 5 hits and 1200 bytes; each line gives the key, the claim's
  first 120 bytes and the evidence label.
- **Budget:** the search starts only when at least 3500 ms of the 8 s wake deadline remain. 3500 ms is
  the response-phase cap recall read on cold reads (AGENTS.md time-budget paragraph). It runs after the
  main read and before the probes; the probe budget is then recomputed as today.
- **Failure:** any error from the search (transport, timeout, SQL) drops this section with one line,
  `related memory: unavailable (<kind>); run cort memory recall "<query>"`. It never replaces the brief
  (reviewer I3).
- **Brief limits:** this section is **last**, so it degrades first (the brief degrades from the end).
  Seeded items show at most 8 lines, then a count plus `cort handoff list`.

## 6. Compact, `/compact`, `clear` and exit (UC6)

Captured in t0 (§9):

| event | payload | what cort does |
|---|---|---|
| `/compact` and auto-compact | PreCompact (`trigger: manual\|auto`, `transcript_path`), then SessionStart `source: compact`, same `session_id`. No SessionEnd. | Seed (§3), then the brief continues: same session, its snap items plus its seed, then §5 |
| `/clear` | SessionEnd `reason: clear` with the old session id, then SessionStart `source: clear` with a **new** session id and **no `model`** | `hook-sleep` recomputes the seed from the transcript (§3.3, same parser) and hands over its open items as `unhandled` sleep items, beside the snap items (role sessions). The new session claims as on startup and is offered them. |
| exit, `claude stop` | SessionEnd `reason: prompt_input_exit` / `other` | as `clear` |
| resume | SessionStart `source: resume` | as compact, without a new seed |
| fork | SessionStart `source: fork` (documented, not yet captured) | read as startup, as today; recorded in the usage row's `source` |

Points that follow from the table:
- A role-less session's local seed does not survive `clear`: the new session has a new id, and the
  handoff tables carry no `cwd` to link the two (reviewer L1). The new brief says nothing about it.
- At SessionEnd, the seed's open items are work in flight, so they are handed over. A session that
  never compacted still hands over its open work, because `hook-sleep` recomputes the seed rather than
  relying on a PreCompact having run (reviewer I1).
- The recompute shares §3.5's thread and 1500 ms read bound inside `hook-sleep`'s 4 s deadline.

## 7. Docs, skill, measurement (Ask 5)

- `docs/memory.md` "Session wake":
  - Gains UC1-UC6 as a table: before compact, what the next brief shows, and the command for each gap.
  - Gains the seed and `--as agent-proposal`, with its limits.
  - Its sentences that become false are rewritten, including the ones saying that hook-snap writes only
    zero-item snaps and that no role means "ask the human" (reviewer M5).
- `AGENTS.md`: the three-wake-events paragraph gains a sentence on the seed (it is local first, and
  written to the database only for role sessions).
- `skills/cort/SKILL.md`: the accept line may be run without asking; a takeover may not; keep
  `description`/`reason` short and plain.
- **Measurement:** the hook-wake usage row gains `source` and `proposal` (`none`, `coordinator`,
  `role`, or `blocked`). hook-snap and hook-sleep gain §3.6's counts. A wake section in
  `cort measure report` stays deferred, as in #13 §9.

## 8. Tickets

| ticket | what | files | depends |
|---|---|---|---|
| t0 | intercept payloads (done by the integrator, §9) | — | — |
| t1 | role proposal with blocked rule, guards (a)(b), accept order, `--as agent-proposal` on define/assign with store re-check, `(agent proposal)` in show/who/card, "no snap" line, usage `proposal` | `wake.rs`, `role_store.rs`, `role.rs`, `main.rs` | — |
| t2 | seed parser, pure: `seed(prev, window_text, now) -> Seed` over §3.2/§3.3 with fixture transcripts built from the verified shapes; secret screen; parser timings on 4/16 MiB (here and macOS) | new `snap_seed.rs`, tests | — |
| t3 | seed storage and hooks: local file, `seed` event kind (fold, old-binary test that `seed` is `Unknown`), hook-snap threaded read + pipeline, hook-sleep recompute + hand-over, usage counts | `handoff.rs`, `handoff_store.rs`, `wake.rs`, `main.rs` | t2 |
| t4 | brief: `continuing (no role)`, seeded items (≤ 8 lines), related-memory section (§5), usage `source` | `wake.rs` | t3 |
| t5 | docs, AGENTS.md sentence, skill text | `docs/memory.md`, `AGENTS.md`, `skills/cort/SKILL.md` | t1, t4 |

- t1 and t2 run in parallel.
- Implementers get one ticket each, and use no subagents.
- Each ticket is reviewed by someone other than its author (GLM 5.4 or Hydrogen), runs the full gate, and
  is trialled in bsr before it is called done.

## 9. t0 captures (cortgpu, 2026-12-10, i514400RTX4060Ti, Claude Code 2.1.341)

The probe was a `--settings` file whose hooks wrote the environment and the payload's shape (strings cut
to 20 characters) to a scratch file. It ran from a private tmux session and from `claude --bg`, and both
sessions were removed afterwards.

- **`claude --bg`:**
  - SessionStart `source: startup`, `model` present.
  - `CLAUDE_CODE_ENTRYPOINT=cli`, `CORT_WAKE_CLAIM` unset.
  - `claude stop` gave SessionEnd `reason: other`.
- **Interactive, `/compact`:**
  - PreCompact keys: `session_id`, `transcript_path`, `cwd`, `scratchpad_dir`, `prompt_id`,
    `hook_event_name`, `trigger: manual`, `custom_instructions: null`.
  - Then SessionStart `source: compact`, same session id, `model` present. No SessionEnd.
- **`/clear`:**
  - SessionEnd `reason: clear` (old id).
  - Then SessionStart `source: clear`, new id, **no `model` key**.
- **`/exit`:** SessionEnd `reason: prompt_input_exit`.

## 10. NUC answers (#8242 → #8245, 2026-12-10)

- Q2-Q7: the defaults, as revised by §11 (the seed replaced the role-less snap of Q3).
- Q1: an agent may run the accept line without asking, with two guards: (a) coordinator only when there is
  no coordinator lease (live or stale), and with any holder print the state and do not run; (b) record it
  as an agent proposal, not `--as human`. §2 carries both and adds placement to (a).
- cort does not call claudecat: agreed.

## 11. Review of revision 1 (GLM 5.4, block) and where each finding went

| finding | answer |
|---|---|
| B1 role-less snap breaks older binaries | §3.1: new `seed` kind, read as `Unknown`; role-less sessions write only locally |
| B2 merged snap renumbers item ids | §3.1: the seed never enters `items` |
| B3 window loses work across compacts | §3.3: incremental seed over the last 16 MiB |
| I1 hand-over of seeded items | §6: hook-sleep recomputes and hands over open items |
| I2 guard (a) misses placement; race leaves placements | §2: blocked includes placement elsewhere; claim before assign; proposal define refuses an existing card |
| I3 search failure replaces the brief | §5: any search error drops only the section; 3500 ms threshold from a reading |
| I4 PreCompact budget | §3.5: threaded read, local file first, readings recorded, t2 measures |
| M1 transcript facts | §3.2 verified shapes; unseen tools out of scope (§1) |
| M2 items move with a lost role | §4: nothing moves between roles |
| M3 privacy wording | §3.4 |
| M4 query semantics and second decision | §5: one `search_with` call on one item |
| M5 tickets, Codex, measurement, skill, stale docs | §1, §7, §8 |
| L1-L5 | §6, §5, §3.6, §2 table, §2 define limit |
