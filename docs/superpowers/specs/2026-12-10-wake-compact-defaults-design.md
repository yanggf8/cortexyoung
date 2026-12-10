# cort wake: compact carry-over by default (role proposal, seeded working set, targeted recall)

Source: GitHub yanggf8/cortexyoung #19 (webfunction-tpm, 2026-12-10), UC1-UC6 and Asks 1-5. Builds on
`2026-12-09-cort-wake-design.md` (#13, Revision 5 governs there; its §11 "As landed" is the baseline here).
Integrator: cortgpu (i514400RTX4060Ti), 2026-12-10. Dispatched by NUC (aib claude-code #8240). Design
questions: #8242, answered in #8245 (§10).

**Revision 4.** Revision 1 was blocked by GLM 5.4, revisions 2 and 3 by agy Hydrogen (GLM 5.4 paused
until 2026-12-11 11:00, NUC #8295). §11-§13 map each finding to its answer. **§13 governs where it differs from §2-§8.**

## 0. The problem

Every step of the compact path is opt-in: a role has to be defined and assigned, items have to be written
with `cort snap --item`, and recall has to be asked for by topic. In the reported case none of the three
happened, so the session came back from compact with `role: unknown`, no items and the generic top-15.
This spec makes each step happen by default, without turning any hook into one that talks to the agent
outside its own brief.

## 1. Scope and non-goals

In scope:
- the `hook-wake` brief (Claude Code and Codex share it);
- `hook-snap` (PreCompact) and `hook-sleep` (SessionEnd);
- a new handoff event kind, `seed`;
- `--as agent-proposal` on `role define`, `role assign` and `role claim`;
- the usage rows of these hooks, the docs and the skill.

Not in scope:
- `hook-recall` is untouched. Targeted recall lives in `hook-wake` (§5).
- **No call to claudecat** in either direction (#13 Revision 5; NUC #8245 agreed). Role proposals use cort's
  own data only (§2).
- **No PreToolUse nudge.** PreToolUse records a row and kicks collection, and speaks only through a
  configured gate's deny. That has been the rule since 2026-10-25 (T5/T6). UC3 is met by seeding (§3).
- **No memory tiers, tags or trees** (#11 2b). Targeted recall reuses recall's own search-and-view path
  (§5). When 2b lands, tags may become one more way to aim it. #19 does not wait for 2b.
- **Not seeded:** `TaskCreate`, `TaskUpdate`, `TodoWrite`, `CronCreate`, `Monitor`. None of them occurs in
  this machine's 1,335 transcripts (2.3 GB), so their shapes are unverified, and the repo wires only shapes
  it has seen. A later ticket adds each one from a captured transcript.
- **Codex** gets §5 through the shared brief. It gets no seeding and **no accept line** (§2): it has no
  SessionEnd hook, so a role it took could never be released on exit. Kimi: no change.

## 2. Role resolution proposes a default (UC2, Ask 1, Ask 4)

Today `Resolution::Unknown` prints `role: unknown`, the roles assigned to this host, and "ask the human".
The new brief keeps the first two. In place of the third, it prints a **proposal** and, under the
conditions below, the **one line** that accepts it. A role is **blocked** when it has an unreleased lease
(live or stale), or a placement on another host.

| state | brief says | proposal |
|---|---|---|
| no role defined in the project | `no roles are defined in this project yet` | `coordinator`, unless blocked |
| roles defined, none assigned to this host | `no role is assigned to this host (<host>)` | the unblocked defined role first by lowest `--priority`, then by first-define time, then by name (#13 §7) |
| roles defined, none assigned here, every one blocked | `no role is free for this host; run cort role who` | none |
| roles assigned here, all held by others | (unchanged list of holders) | none |
| session never claims (headless, `CORT_WAKE_CLAIM=0`) or harness is not claude-code | the proposal as information | no accept line |

The accept line runs three commands in order: define (only when the card is missing), then claim, then
place. Claim comes before place so that a session which loses the race never leaves a placement behind.
Every step takes `--as agent-proposal`, and the claim and assign carry the session:

`accept: cort role define coordinator --as agent-proposal && cort role claim coordinator --session <session> --as agent-proposal && cort role assign coordinator --host <host> --session <session> --as agent-proposal`

The proposal is a pure function over the folded cast, unit-tested without a network.

**Guards (NUC #8245, tightened by both reviews).**
- **(a) No second coordinator.**
  - A blocked role is never proposed. With a holder, the brief prints the holder (session, host, last seen,
    state) and no accept line. This covers a coordinator placed on another host as well as one held by a
    lease. NUC had two coordinators on 2026-12-09, and the supervisor corrected it.
  - `role claim --as agent-proposal` refuses **any** existing unreleased lease. A stale one is never taken
    over, because a takeover still needs a human (#13 §11). The refusal is `role_proposal_refused`, exits
    non-zero and names the holder, so the `&&` chain stops there. The skill says the same: the accept line
    may be run without asking; a takeover may not.
- **(b) Provenance.**
  - An agent-run accept is recorded as `as: "agent-proposal"` on the define, claim and assign events. It
    is never recorded as `as: "human"`.
  - The fold keeps that provenance beside each definition and placement, in a separate map keyed by
    `(role, host)`, so `Placement`'s ordering and dedup key are unchanged.
  - `role show`, `role who` and the wake card print `(agent proposal)` beside such a definition or
    placement. `who` grows a `placements` field for this.

**Store re-checks**, against the store's own read and after its own write:
- `define --as agent-proposal`:
  - Allowed only when the role is not yet defined.
  - In the fold, an agent-proposal `define` is **ignored** when the role already has a definition at that
    point, so a race with a human's define can never overwrite the human's card.
  - Known limit, stated in the docs: a plain `define` without `--as` still replaces a card, as today.
- `claim --as agent-proposal`: refused by guard (a) above.
- `assign --as agent-proposal`:
  - The host must be this machine's hostname.
  - The given session must hold the role's live lease.
  - No other unreleased lease, and no placement on another host.
  - Otherwise the result is `role_proposal_refused`, naming the blocker.
- `unassign`, releasing another session's lease, and `undefine`: refused for `agent-proposal`
  (`role_not_permitted`).

When the role is known and this session has neither snap items nor a seed (§3), the brief says so
(Ask 4): `snap: none for this session yet; run cort snap --item "<text>" for work the transcript cannot
show`.

## 3. The seed: PreCompact captures the working set (UC3, Ask 2)

### 3.1 What a seed is, and where it lives

A **seed** is the session's open background work, as the transcript shows it. It is **never** an
adoptable item and never part of a snap's `items`, so snap item ids and the adopt/drop fold are untouched.
The one way a seed's work becomes adoptable is the sleep at session end (§6), where each item is copied
once into the sleep's own items and gets a stable id there.

A seed is written in two places:

1. **The local file, always and first.** `seeds/<sha256(session) hex>.json` under the memory data
   directory. The session id is hashed, as `wake-renew` and the reminder snapshot already do, so it never
   becomes a path component.
   - The directory is mode 0700 and the file 0600. Before writing, the code refuses a symlink and anything
     that is not a regular file, as `memory_store`'s token file does. Writes go to a temp file, then a
     rename.
   - The file holds at most 64 KiB. Past that, the oldest items are dropped first and the drop is counted.
   - It may hold a background task's output path, which never leaves the machine.
   - Cleanup:
     - Every write removes `.tmp` leftovers, and seed files more than 7 days old.
     - `hook-sleep` removes the session's file after its sleep is written, or at once for a role-less
       session. It removes the file only when the bytes are still the ones it read, so a later write is
       never lost.
2. **A `seed` event in `project_handoffs`, only when the session holds a role.** The body carries
   `session`, `role` and `items`.
   - Items are text only: no paths, and control characters are stripped the way `handoff` already strips
     item text.
   - An older binary reads the new kind as `EventKind::Unknown` and changes nothing. `rust/src/handoff.rs`
     guarantees that today, and t3 adds a test pinning it.
   - Fold rules:
     - The newest `seed` of a session replaces its earlier ones. An **empty** `seed` is written when the
       previous one had items and none remain, so it clears them. A zero-item snap carries its items
       forward; an empty seed does the opposite.
     - The session's `sleep` clears its seed.
     - A seed never sets `ended_without_sleep`.
   - Who sees it:
     - The same session, after compact or resume on the same machine, reads the local file first and the
       event only when the file is missing.
     - Another session on the role sees the holder's current seed as **read-only in-flight lines**, beside
       the holder's in-flight snap items, while that holder's lease is unreleased.

A role-less session (UC5 workers) writes nothing to the shared database. Its seed lives only in the local
file.

### 3.2 Which transcript lines count (verified shapes)

These shapes were read from this machine's transcripts and from the t0 capture (§9). t2's fixtures are
built from them.

| kind | starts | ends | item text (≤ 300 bytes) |
|---|---|---|---|
| background task | an `assistant` line whose `tool_use` has `input.run_in_background == true`, answered by a `tool_result` that is not `is_error` and whose line carries `toolUseResult.backgroundTaskId` | a system notification line (below) carrying that `<task-id>` with a status of completed, failed, killed or stopped; or a `TaskStop` `tool_use` for that id | `background <id>: <description>`. With no description (5.8% of calls), `background <id>` |
| scheduled wake-up | a `ScheduleWakeup` `tool_use` (`delaySeconds`, `reason`) whose result is not `is_error` | its fire time (the line's `timestamp` + `delaySeconds`) has passed; or a later `ScheduleWakeup` replaces it; or one with `stop: true` | `wake-up at <local HH:MM>: <reason>` |

- **A system notification line** is a `type: user` line whose `origin.kind` is `task-notification`, whose
  `promptSource` is `system`, and whose `message.content` string starts with `<task-notification>`.
  - A human's pasted text has neither `origin.kind` nor `promptSource: system`, so it never counts.
  - Copies of the notification inside `queue-operation`, `attachment` and `api-request-blob` lines are
    skipped.
  - A notification with no status ends nothing.
- In the local file, each background item also records `backgroundOutputPath` from the same line, for §4's
  output line.

### 3.3 The window is incremental

The seed is: the **previous seed's open items** (from the local file, or from the latest `seed` event when
the file is missing), **minus** those whose end appears in the window, **plus** starts in the window that
have no end there.

The window is the **last 16 MiB of the transcript**, read line by line from the first complete line. It
is not "since the last boundary", so work started before an earlier compact is still carried.

The transcript path comes from the payload, and must be a regular file (not a symlink, FIFO or device).
Otherwise there is no window: the previous seed carries forward unchanged, and the usage row says
`seed_no_transcript`.

### 3.4 Privacy

- The database copy of a seed stores only the fields named above. It never stores a command, a prompt, a
  tool result or a path.
- Each text is screened **whole, before truncation**, by `notes::looks_secret`. That screen is a coarse
  test for text that looks like a credential, not a proof of privacy. An item that trips it is dropped,
  and the drop is counted.
- `description` and `reason` are free text the model wrote. The skill tells agents to keep them short and
  plain.

### 3.5 Time

`hook-snap` runs under the 5 s PreCompact limit, with a 4 s network deadline (`HOOK_END_DEADLINE`) and a
4.5 s watchdog.

- **A seed thread starts at process start, before any network call.** It:
  1. reads the local file (the previous seed),
  2. reads the transcript window,
  3. computes the seed,
  4. **writes the local file**.

  The transcript read gives up at 1500 ms after process start and keeps what it has, counted as
  `seed_read_gave_up`.
- **The main thread does the network work at the same time.** It reads the handoff tables (for the role,
  and for the previous `seed` event when the local file was missing). Then it joins the seed thread and
  writes the `seed` event in the same pipeline as the existing zero-item snap.
- **A failed or slow network read never stops the seed thread.** The local seed survives a cold database.
- **Readings:** a full `jq` parse took about 60 ms for 4 MiB and 205-225 ms for 16 MiB on
  i514400RTX4060Ti (WSL2, warm cache, GLM 5.4's review). After t2 lands, the integrator measures cort's
  own parser on the same sizes, here and on MacBook-Pro.local, and records the readings here before the
  1500 ms bound is final.
  - **cort's parser (t2, 2026-12-10).** Debug build, `snap_seed` ignored timing test, warm cache, a
    generated window of 3,246 lines (4 MiB) and 12,966 lines (16 MiB), every task left open:
    - i514400RTX4060Ti (WSL2): 4 MiB scan 102 ms + apply 9 ms; 16 MiB scan 323-376 ms + apply 36-49 ms.
    - MacBook-Pro.local (Apple M2): 4 MiB scan 123 ms + apply 7 ms; 16 MiB scan 463 ms + apply 44 ms.

    The slowest 16 MiB reading, about 510 ms, uses a third of the 1500 ms bound, so the bound stands. The
    release build is faster; a cold file read is not measured here.

### 3.6 Usage row

The row gains counts only: `seeded`, `seed_dropped_secret`, `seed_dropped_size`, `seed_text_truncated`,
`seed_read_gave_up`, `seed_no_transcript`, and the `trigger` (manual or auto). It never carries text.

## 4. Sessions with no role, background jobs, workers (UC4, UC5)

- **Background job (UC4).** A `claude --bg` session reports `CLAUDE_CODE_ENTRYPOINT=cli` (t0, §9), so the
  claim rule already treats it as interactive: it gets §2's proposal and may claim. No rule changes. A
  dispatch wrapper that starts one still sets `CORT_WAKE_CLAIM=0`.
- **Worker (UC5)** (`CORT_WAKE_CLAIM=0`, or a headless entrypoint such as `-p`):
  - It never claims.
  - PreCompact writes its seed to the local file only.
  - After compact, its brief shows `continuing (no role)` and then the seeded items.
  - Nothing of it is adoptable or written to the database, and `hook-sleep` writes nothing for it.
- **The output line.** On the same machine and in the same session, each seeded background task gets one
  more line: `output: <path> (<N> bytes, modified <HH:MM>)`. The size and time are read from the file's
  metadata, and its content is never read. This line is the log path in UC1.
- **A session that loses its role** (taken over while it was away) keeps its local seed. Its role-scoped
  `seed` event stays under the role it held. The new holder does not see it as in-flight, because the
  lease is released or taken over. Nothing moves between roles. Its sleep hands over seed items only for
  roles it still holds when it ends (§6).

## 5. Targeted recall in the wake brief (UC1, Ask 3)

On `source` compact or resume, the brief ends with the section `related memory (from your in-flight
items)` when this session has snap items or a seed. On startup or clear, the same section is built from
the items offered for adoption.

- **Query:**
  - The newest usable item: an agent-written snap item first, else the newest seeded item.
  - Before searching, strip the `background <id>: ` and `wake-up at <HH:MM>: ` prefixes.
  - An item that is empty after stripping (a background task with no description) is skipped for the next
    one. With no usable item, the section is omitted.
  - One query only: today's search ANDs every word, so mixing items would match almost nothing.
- **One path for visibility.** t4 extracts from `memory_store::recall_each` a function that runs
  `search_with`, then `memory::recall_ledger_view_in`, and returns the hits. `recall_each` calls it too, so
  recall and the brief share one decision.
  - In the hook, a `SearchOutcome::Suspect` is **not** escalated to the whole-ledger read
    (`whole_searched`). It ends the section as `unavailable (suspect)`.
  - The CLI `cort wake` keeps recall's behaviour, escalation included.
- **Output:** at most 5 hits and 1200 bytes. Each line gives the key, the claim's first 120 bytes, and the
  evidence label.
- **Budget and order:**
  - In `hook-wake`, the search runs after the main read and before the probes. It starts only when at
    least 3500 ms of the 8 s wake deadline remain; 3500 ms is the response-phase cap recall read on cold
    reads (AGENTS.md time-budget paragraph).
  - Below that, the section says
    `related memory: skipped (budget); run cort memory recall "<query>"`.
  - The probe budget is then recomputed as today (`min(5 s, watchdog - elapsed - 700 ms)`). A slow search
    may leave the probes `skipped`. That is accepted, because the brief says so per probe.
  - The CLI `cort wake` has no watchdog and always runs the search, under recall's own timeout.
- **Failure:** any error from the search (transport, timeout, SQL) ends this section with one line,
  `related memory: unavailable (<kind>); run cort memory recall "<query>"`. It never replaces the brief.
- **Brief limits:** this section is last, so it degrades first. Seeded items show at most 8 lines, then a
  count plus `cort handoff list`.

## 6. Compact, `/compact`, `clear` and exit (UC6)

Captured in t0 (§9):

| event | payload | what cort does |
|---|---|---|
| `/compact` and auto-compact | PreCompact (`trigger: manual\|auto`, `transcript_path`), then SessionStart `source: compact` with the same `session_id`. No SessionEnd. | seed (§3); the brief continues the same session with its snap items, its seed and §5 |
| `/clear` | SessionEnd `reason: clear` with the old session id and `transcript_path`, then SessionStart `source: clear` with a **new** session id and **no `model`** | `hook-sleep` hands over (below); the new session claims as on startup and is offered the items |
| exit, `claude stop` | SessionEnd `reason: prompt_input_exit` / `other` | as `clear` |
| resume | SessionStart `source: resume` | as compact, without a new seed |
| fork | SessionStart `source: fork` (documented, not yet captured) | read as startup, as today; the usage row records `source` |

**`hook-sleep` hand-over:**
1. It recomputes the seed with §3.5's thread layout: the local file and the transcript window in
   parallel with the network read.
2. For each role the session **still holds**, it adds the seed's open items to the sleep as `unhandled`,
   beside the snap items (deduplicated by text). The sleep's items get stable ids at that moment.
3. It writes the sleep and the release in one pipeline, as today.
4. It removes the local file (§3.1).

Rules around the hand-over:
- With no transcript, no local file and no seed event, there is nothing extra to hand over. **The
  existing sleep and release are never delayed or skipped because of the seed.**
- A session that never compacted still hands over its open work.
- A role-less session's local seed does not survive `clear`: the new session has a new id, and the
  handoff tables carry no `cwd` to link the two. The new brief says nothing about it.

## 7. Docs, skill, measurement (Ask 5)

- **`docs/memory.md`, "Session wake":**
  - add UC1-UC6 as a table: what happens before compact, what the next brief shows, and the command for
    each gap;
  - add the seed (local first; database only for role sessions; display-only until sleep), and
    `--as agent-proposal` with its limits;
  - rewrite the sentences that become false (hook-snap writes only zero-item snaps; no role means "ask the
    human").
- **`AGENTS.md`:** one sentence on the seed in the three-wake-events paragraph.
- **`skills/cort/SKILL.md`:** the accept line may be run without asking, but a takeover may not; keep
  `description` and `reason` short and plain.
- **`main.rs` help strings** for `hook-snap` and `hook-sleep` are updated.
- **Measurement:**
  - The hook-wake usage row gains `source` and `proposal` (`none`, `coordinator`, `role` or `blocked`).
    The `accepted` count comes from `role` events whose `as` is `agent-proposal`.
  - hook-snap and hook-sleep gain §3.6's counts.
  - A wake section in `cort measure report` stays deferred, as in #13 §9.

## 8. Tickets

| ticket | what | files | depends |
|---|---|---|---|
| t0 | intercept payloads (done by the integrator, §9) | — | — |
| t1 | §2 complete: proposal and blocked rule, the accept line, `--as agent-proposal` on define/claim/assign with store re-checks and the fold rule, provenance map, `(agent proposal)` in show/who/card, `who.placements`, "no snap" line, Codex gets no accept line, usage `proposal` | `wake.rs`, `role_store.rs`, `role.rs`, `main.rs`, tests | — |
| t2 | seed parser, pure: `seed(prev, window_lines, now) -> Seed` per §3.2/§3.3, secret screen, truncation, 64 KiB cap; fixtures built from §3.2's shapes (the ticket includes redacted example lines) | new `snap_seed.rs`, `lib.rs`, tests | — |
| t3 | seed storage and hooks: local file (§3.1 safety and cleanup), `seed` event kind and fold rules, old-binary `Unknown` test, `alias_remove_with` covering `seed`, hook-snap thread layout (§3.5), hook-sleep hand-over (§6), payload `transcript_path`/`trigger`, usage counts | `handoff.rs`, `handoff_store.rs`, `memory_store.rs`, `wake.rs`, `main.rs`, tests | t1 (merged first: both change `wake.rs`/`main.rs`), t2 |
| t4 | brief: `continuing (no role)`, seeded lines (≤ 8) with the output line, holder's seed as read-only in-flight lines, the related-memory section and the extracted recall function, usage `source` | `wake.rs`, `memory_store.rs`, tests | t1, t3 |
| t5 | docs, AGENTS.md, skill, help strings | `docs/memory.md`, `AGENTS.md`, `skills/cort/SKILL.md`, `main.rs` | t1, t4 |

- t1 and t2 run in parallel; t3, t4 and t5 follow in order.
- Implementers get one ticket each and use no subagents.
- Each ticket is reviewed by someone other than its author: agy Hydrogen or oremcode while GLM 5.4 is
  paused, GLM 5.4 after that.
- Each ticket runs the full gate and is trialled in bsr before it is called done.
- The macOS parser timing (§3.5) is measured by the integrator after t2 lands. It is not part of t2.

## 9. t0 captures (cortgpu, 2026-12-10, i514400RTX4060Ti, Claude Code 2.1.341)

The probe was a `--settings` file whose hooks wrote the environment and the payload's shape (strings cut to
20 characters) to a scratch file. It ran in a private tmux session and as a `claude --bg` job. Both
sessions were removed afterwards.

- **`claude --bg`:** SessionStart `source: startup` with `model`. `CLAUDE_CODE_ENTRYPOINT=cli`, and
  `CORT_WAKE_CLAIM` unset. `claude stop` gave SessionEnd `reason: other` (with `transcript_path`).
- **Interactive `/compact`:**
  - PreCompact keys: `session_id`, `transcript_path`, `cwd`, `scratchpad_dir`, `prompt_id`,
    `hook_event_name`, `trigger: manual`, `custom_instructions: null`.
  - Then SessionStart `source: compact`, with the same id and `model`. No SessionEnd.
- **`/clear`:** SessionEnd `reason: clear` (old id, `transcript_path` present), then SessionStart
  `source: clear` with a new id and **no `model` key**.
- **`/exit`:** SessionEnd `reason: prompt_input_exit`.
- **Transcript fields (this machine):**
  - Notification lines carry `origin.kind: "task-notification"` and `promptSource: "system"`.
  - Background `tool_result` lines carry `toolUseResult.backgroundTaskId` and `backgroundOutputPath`.

## 10. NUC answers (#8242 → #8245, 2026-12-10)

- Q2-Q7: the defaults as proposed, then revised by §11 and §12 (the seed replaced the role-less snap of Q3).
- Q1: an agent may run the accept line without asking, with two guards: (a) coordinator only when there is
  no coordinator lease, live or stale, and with any holder it prints the state and does not run; (b) the
  accept is recorded as an agent proposal, not `--as human`. §2 carries both, and adds the placement block
  and the no-takeover claim.
- cort does not call claudecat: agreed.

## 11. Review of revision 1 (GLM 5.4, block)

| finding | answer |
|---|---|
| B1 a role-less snap breaks older binaries | §3.1: the new `seed` kind reads as `Unknown`; role-less sessions write only locally |
| B2 a merged snap renumbers item ids | §3.1: the seed is never an item; it is copied once into a sleep |
| B3 the window loses work across compacts | §3.3: incremental, over the last 16 MiB |
| I1 hand-over of seeded items | §6 |
| I2 guard (a) misses placement, and a race leaves placements behind | §2 |
| I3 a search failure replaces the brief | §5 |
| I4 PreCompact budget | §3.5 |
| M1 transcript facts | §3.2, §1 |
| M2 items move with a lost role | §4 |
| M3 privacy wording | §3.4 |
| M4 query semantics, and a second decision | §5 |
| M5 tickets, Codex, measurement, skill, stale docs | §1, §7, §8 |
| L1-L5 | §6, §5, §3.6, §2 table, §2 define limit |

## 12. Review of revision 2 (agy Hydrogen, block)

| finding | answer |
|---|---|
| 1 the accept line's assign has no `--session` | §2: claim and assign carry `--session` |
| 2 seed lifecycle in the fold, and what a taker sees | §3.1 fold rules: newest replaces, an empty seed clears, sleep clears, never adoptable; others see it read-only while the holder's lease is unreleased |
| 3 local file: path, permissions, cleanup, concurrency | §3.1: hashed name, 0700/0600, symlink and regular-file checks, size cap, cleanup, compare-before-remove |
| 4 hook-snap order and the hook-sleep budget | §3.5: the seed thread writes locally without waiting for the network; §6: the seed never delays the sleep or release |
| 5 a define race overwrites a human card; the accept line can take over a stale lease | §2: the fold ignores an agent-proposal define over an existing card; the agent-proposal claim refuses any unreleased lease |
| 6 search return type, `Suspect`, an empty query, the threshold and the order | §5 |
| 7 output path P, telling notifications from pastes, transcript file checks, control characters, provenance storage, Codex leases | §4 output line; §3.2; §3.3; §3.1; §2 provenance map; §1 and §2: Codex gets no accept line |
| 8 tickets | §8: t3 depends on t1 and t2, t4 on t1 and t3; macOS timing moved to the integrator; `alias_remove_with` and the help strings are listed |

## 13. Review of revision 3 (agy Hydrogen, block): integrator decisions

These govern §2-§8 where they differ.

**Roles (t1):**

1. **The fold guards agent-proposal events, so no rollback is needed.**
   - **assign** with `as: agent-proposal` is ignored by the fold unless, at that event, the event's
     `session` holds the role's live lease and no other host carries the role. A losing race leaves no
     placement, so nothing has to be unassigned.
   - **define** with `as: agent-proposal` is ignored when the role already has a definition. A later
     define without `--as agent-proposal` clears that provenance.
   - The store re-reads after writing, as claim does. A failed re-read is `CommittedUnverified`, never "not
     written".
2. **Claim.**
   - `fold_lease`: a `Claim` with `as: agent-proposal` wins only when the role has no holder, or the holder
     is the same session. A stale holder is never taken over, whatever the clocks say. `settle_claim` then
     releases the losing claim and reports `role_proposal_refused`, exiting non-zero.
   - The store refuses before writing when another host carries the role.
   - If a race places the role elsewhere after this claim lands, the claim stands and the assign is
     ignored. The session holds an unplaced role until its SessionEnd releases it, and the brief says
     `not placed here`.
3. **Provenance.**
   - Two fold maps: `role -> as` for definitions and `(role, host) -> as` for placements. A later event
     without agent-proposal clears an entry, and so do `undefine` and `unassign`.
   - `role show` JSON carries `"as": "agent-proposal"` on the definition and on each placement it applies
     to. `role show` lean appends ` (agent proposal)` to that card line or host.
   - The wake card shows the same suffix.
   - `role who` is unchanged. It lists leases, and leases record `as` in their own events.
4. **CLI.**
   - `--as` accepts `human` and `agent-proposal` on `define`, `claim`, `assign`, `unassign`, `undefine` and
     `release`. `define` and `claim` gain the flag.
   - `unassign`, `undefine` and releasing another session's lease with agent-proposal: `role_not_permitted`.
   - A refused agent-proposal `define`: `role_proposal_refused`.
5. **Brief.**
   - `wake::run` gains the harness. The accept line is printed only for claude-code.
   - The CLI `cort wake` also prints it: its reader is a human or the agent the brief is for.
   - The "snap: none" line moves to t4 and shows only on compact/resume.
   - With nothing defined but a blocked coordinator (a placement elsewhere, or a lease), the brief prints
     the blocker line instead of `no roles are defined`. No accept line.
   - The usage row's `proposal` takes one of:
     - `none`: the role was resolved;
     - `coordinator` or `role`: an accept line was printed;
     - `blocked`: a candidate existed but every one was blocked;
     - `held`: the §2 table row where every role assigned here is held.
   - The tests asserting `ask the human` are updated.

**Seed (t2, t3):**

6. **t2 API: two pure functions.**
   - `scan(window_lines, now) -> Window`: starts and ends, keyed by task id or wake-up id.
   - `apply(prev, window) -> (Seed, Counts)`.
   - **Dedupe by task id.** A task in both `prev` and the window appears once.
   - **Wake-ups.** A wake-up whose result is `is_error`, or whose `delaySeconds` is negative or not an
     integer, is ignored.
   - **Structured items.** Every item is structured: `{kind, id, text, fire_at_ns?}`.
     - The `seed` event stores `kind`, `id`, `text` and `fire_at_ns`, never a path. A seed restored from
       the database can therefore still expire its wake-ups.
     - The local file adds `output_path`.
   - **Order of text work:**
     1. `looks_secret` on the raw field, before anything else;
     2. strip control characters;
     3. truncate to 300 bytes at a UTF-8 boundary, ending in `…`.
   - `Counts` is returned, never stored.
   - The 64 KiB cap is measured on the serialized local file; the oldest items are dropped first.
   - The ticket carries redacted real lines for each of: a background start, its `toolUseResult`, a
     `<task-notification>` (tags `<task-id>` and `<status>`), `TaskStop` (`input.task_id`), and
     `ScheduleWakeup` with and without `stop: true`.
7. **hook-snap thread layout.**
   - **Local seed file present.** The seed thread runs `scan` and `apply`, then writes the file at once.
   - **Local seed file absent.** The seed thread runs `scan` only. The main thread joins it, applies the
     window to the `seed` event from the database (or to an empty seed when there is none or the read
     failed), and writes the local file.
   - **Every return path joins the seed thread first**, the early ones (`not_configured`, `no_project`,
     a network error) included. The join happens once and waits no later than **2500 ms** after process start
     (`SEED_JOIN_DEADLINE`; integrator decision on 2026-12-10, t3 review, replacing 4.3 s: a 4.3 s join could
     push the sleep and release past the 4 s network deadline, which §6 forbids). 2500 ms is the 1500 ms read
     bound, about 500 ms of measured 16 MiB parse (§3.5), and a margin. Past it, both hooks go on without the
     seed: hook-snap writes its snap with no seed event, hook-sleep its sleep and release as before, and the
     usage row counts `seed_join_timed_out`. A `.tmp` older than 60 s, left by a watchdog exit, is removed by
     the next write.
8. **hook-sleep never writes the local file.**
   - Its thread reads the file and computes, nothing more.
   - At the end it removes the file only when the bytes are still those it read. It does this on every
     path, whether or not a sleep was written.
9. **hook-sleep hand-over.**
   - For each role the session still holds, a sleep is written when there are snap items or seed items,
     even with no snap at all.
   - Seed items go only to roles still held. Existing snap-item behaviour is unchanged.
   - A seed item whose text equals a snap item's is dropped, and the snap item keeps its probe and until.
   - The sleep holds at most `MAX_ITEMS` (20): snap items first, then seed items. The number left out
     goes into the sleep's `why` and the usage row.

**Search (t4):**

10. **Extracted function.**
    - It returns `enum Recalled { Hits(Vec<MemoryRecall>), Suspect { trips, server_rows_read } }`.
    - The caller passes `escalate_suspect: bool`. `recall_each` and CLI `cort wake` pass true; hook-wake
      passes false. It is never inferred from the watchdog.
    - The wake query is cut to its first 12 words, below `MAX_QUERY_TERMS`, so it is never refused.
    - The hits are the view's order, first 5. Zero hits print `related memory: none for "<query>"`.
    - `source_root`'s git call is accepted inside the 3500 ms budget.
