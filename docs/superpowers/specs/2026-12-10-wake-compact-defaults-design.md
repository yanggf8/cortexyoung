# cort wake: compact carry-over by default (role proposal, seeded snap, targeted recall)

Source: GitHub yanggf8/cortexyoung #19 (webfunction-tpm, 2026-12-10), UC1-UC6 and Asks 1-5. Builds on
`2026-12-09-cort-wake-design.md` (#13, Revision 5 governs there; its §11 "As landed" is the baseline here).
Integrator: cortgpu (i514400RTX4060Ti), 2026-12-10. Dispatched by NUC (aib claude-code #8240). Design
questions went to NUC as #8242; the defaults below are the ones proposed there. §9 records NUC's answers;
where an answer differs, §9 governs.

## 0. The problem in one line

Every step of the compact path is opt-in: a role has to be defined and assigned, items have to be written
with `cort snap --item`, and recall has to be asked for by topic. In the reported case none of the three
happened, so the session came back from compact with `role: unknown`, no items and the generic top-15.
This spec makes each step happen by default, without turning any hook into one that talks to the agent
outside its own brief.

## 1. Scope and non-goals

In scope: the `hook-wake` brief, `hook-snap` (PreCompact), `hook-sleep` (SessionEnd), the handoff fold, the
claim rule for background sessions, `docs/memory.md` "Session wake".

Not in scope:
- `hook-recall` is untouched. Targeted recall lives in `hook-wake` (§5).
- **No call to claudecat** in either direction (#13 Revision 5: the fleet tool manages machines and
  processes, cort manages sessions and roles). Role proposals use cort's own data only (§2).
- **No PreToolUse nudge.** PreToolUse records a row and kicks collection and speaks only through a
  configured gate's deny. That has been the rule since 2026-10-25 (T5/T6). UC3 is met by seeding (§3), not by reminding.
- **No memory tiers, tags or trees** (#11 2b). Targeted recall uses the existing search
  (`memory_search::stage1/stage2`). When 2b lands, tags may become one more way to aim it. #19 does not wait
  for 2b, and 2b does not have to keep anything #19 adds beyond the search call.
- Codex and Kimi: no change. Codex has `Wake` only, and its PreCompact/SessionEnd payloads were never
  intercepted. The seeding in §3 reads a Claude Code transcript and runs only for `--harness claude-code`.

## 2. Role resolution proposes a default (UC2, Ask 1, Ask 4)

Today `Resolution::Unknown` prints `role: unknown`, the roles assigned to this host, and "ask the human".
The new brief keeps the first two and replaces the third with a **proposal** and the **one command** that
accepts it:

| state | brief says | proposal |
|---|---|---|
| no role defined in the project | `no roles are defined in this project yet` | `coordinator`, under guard (a) |
| roles defined, none assigned to this host | `no role is assigned to this host (<host>)` | the defined role with no unreleased lease, lowest `--priority`, then first-define time, then name (§7 of #13) |
| roles assigned here, all held live by others | (unchanged list of holders) | none: `all roles assigned to this host are held; run cort role who` |
| a proposal exists but this session never claims (headless, `CORT_WAKE_CLAIM=0`) | the proposal line | no accept line (see below) |

The accept line is one shell line the agent may run without asking (NUC #8245), for example:
`accept: cort role define coordinator --as agent-proposal && cort role assign coordinator --host <host> --as agent-proposal && cort wake --role coordinator --claim --session <session>`.
`define` is left out when the role is already defined. The proposal is computed by a pure function over
the folded cast, so it is unit-tested without a network.

**Two guards (NUC #8245).**
- **(a) No second coordinator.** `coordinator` is proposed, and the accept line printed, only when the
  project has **no unreleased `coordinator` lease at all**, neither live nor stale. With any holder, the
  brief prints the holder (session, host, last seen, state) and no accept line. NUC had two coordinators
  on 2026-12-09, and the supervisor corrected it. The same holds for any proposed role: a role with an
  unreleased lease is never proposed.
- **(b) Provenance.** An agent-run accept is recorded as `as: "agent-proposal"`, never `as: "human"`,
  so a human can tell later that no person assigned it. `role show`, `role who` and the wake card print
  `(agent proposal)` beside such a placement or definition.

`--as agent-proposal` is a new value of the existing `--as` field. Its authority is narrower than
`--as human`, and the store re-checks it after its own read, not only the brief:
- `assign`: allowed only for the caller's own host (`--host` equals this machine's hostname), and only
  when the role has no unreleased lease (for `coordinator` that is guard (a)). Two sessions accepting at
  once are settled by the claim rule of #13 §4: the earliest live claim wins and the loser releases. Otherwise the store refuses with `role_proposal_refused`, naming the blocker.
- `define`: allowed only when the role is not yet defined. It never replaces a card.
- `unassign`, `release` of another session's lease, and `undefine`: refused for `agent-proposal`
  (`role_not_permitted`).

When this session never claims (headless, `CORT_WAKE_CLAIM=0`), no accept line is printed at all. The
brief shows the proposal as information only, because the session that runs the line would be a worker,
not the one the role is for.

The brief also gains one explicit line when the role is known but this session has no snap items (Ask 4):
`snap: none for this session yet; the PreCompact hook will seed one, or run cort snap --item "<text>"`.

## 3. PreCompact seeds the snap from the transcript (UC3, Ask 2)

`hook-snap` (Claude Code only) reads the payload's `transcript_path` and derives a **seeded** item set from
the part of the transcript after the last `compact_boundary` (or the whole file when there is none). It
reads at most the last 16 MiB, line by line, and gives up silently past 1.5 s, writing what it has.

It looks for three kinds of open work:

| kind | open when | item text (≤ 300 bytes, `MAX_ITEM_TEXT`) |
|---|---|---|
| background task | a `tool_use` with `input.run_in_background == true` whose `tool_result` names a task id, with no later `<task-notification>` for that id whose status is completed, failed or killed, and no `TaskStop` for it | `background <task-id>: <input.description>` |
| scheduled wake-up | a `ScheduleWakeup` tool_use not superseded by a later one and not stopped | `wake-up at <local HH:MM>: <input.reason>` |
| task list entry | the latest `TaskCreate`/`TaskUpdate` (or `TodoWrite`) state of an entry that is not `completed` | `task: <subject or content>` |

Rules:
- **Never** store a command's text, a prompt, a tool result or a file path from the transcript, only the
  fields named above. Each text then goes through `notes::looks_secret`, which fails closed: an item that
  trips it is dropped and counted.
- Seeded items are marked `seeded: true` in the snap body. An older cort reads unknown fields leniently.
- Merge: the new snap holds the carried-forward agent-written items, then the seeded items, deduplicated
  by text, with agent-written items first. Seeded items from an earlier snap that are no longer open in
  the transcript are dropped. The total stays within `MAX_ITEMS` (20), dropping the oldest seeded items first.
- Unchanged from §11 of #13: no snap is written when the merged set is empty.
- The usage row gains counts only: `seeded`, `seeded_dropped_secret`, `seeded_truncated`. It never
  carries text.

This applies to sessions that hold a role and, per §4, to sessions that do not.

## 4. Sessions with no role (UC4, UC5)

**UC5, a dispatched worker** (`CORT_WAKE_CLAIM=0`, or a headless entrypoint):
- It never claims. `hook-snap` still writes a **session-scoped** snap: a `snap` event with no `role`.
- The fold treats a role-less snap as belonging to its session only. On `compact`/`resume` that same
  session's brief shows the items under `continuing (no role)`.
- Its items are never offered for adoption, never listed by `handoff list` for a role, and never turned
  into an `unhandled` sleep: `hook-sleep` writes nothing for a session with no role.
- `cort handoff list --all` shows them under `(session <id8>, no role)`.
- An older cort folds a missing role as the empty string. The fleet is upgraded together, so that
  window is short.

**UC4, a background job** (`claude --bg` and similar):
- The rule is set only from an intercepted value (the repo's rule for payloads). Ticket t0 records the
  `CLAUDE_CODE_ENTRYPOINT` value, and the SessionStart and PreCompact payloads, of a real background
  job on one machine.
- The default: the background entrypoint value is added beside `cli` as one that may claim.
  `CORT_WAKE_CLAIM=0` still forbids claiming, and dispatch wrappers already set it.
- Until t0 lands its value, a background job behaves as UC5, which is safe: items carry over and nothing
  is claimed.

## 5. Targeted recall in the wake brief (UC1, Ask 3)

On `source = compact` or `resume`, when this session's snap (role or session-scoped) has items, `hook-wake`
adds one search to its existing pipeline:
- **Query:** the item texts with the kind prefixes and task ids stripped, cut to 8 terms by
  `memory_search::query_terms`.
- **Output:** section `related memory (from your in-flight items)`, at most 5 hits and 1200 bytes, one
  line per hit: key, the claim's first 120 bytes, and the evidence label.
- **Budget:** the search runs only when at least 1500 ms of the 8 s network deadline remain. Otherwise
  the brief says `related memory: skipped (budget); run cort memory recall "<first item>"`. An SQL error
  drops the section with one line, as recall's optional reads do.
- **Brief limits:** the brief keeps its 60-line and 6000-byte limits. This section degrades first, to a
  count plus the `cort memory recall` pointer.

On `startup`/`clear`, the same section is built from the items offered for adoption.

## 6. Compact, `/compact` and `clear` (UC6)

- Manual `/compact` and auto-compact both fire PreCompact (`trigger: manual|auto`) and SessionStart with
  `source: compact`. They are treated identically, and the trigger goes into the usage row only.
- `clear` ends a conversation:
  1. SessionEnd fires with `reason: clear`, and `hook-sleep` writes the sleep and releases the session's
     leases, as for any end.
  2. The new session's SessionStart fires with `source: clear`. It claims the role (auto-claim rules
     unchanged) and is offered the items to adopt.
  3. A role-less session's items (§4) do not survive `clear`; the brief of the new session says so in one
     line when the previous session of the same `cwd` and host had any.
  - Ticket t0 also intercepts one `clear` pair to confirm the order and `reason`.

## 7. Docs (Ask 5)

`docs/memory.md` "Session wake" gains the use cases UC1-UC6 as a short table: what happens before compact,
what the next brief shows, and the command to fix each gap. `AGENTS.md`'s three-wake-events paragraph gains one sentence:
the snap is seeded from the transcript, and role-less sessions keep a session-scoped snap.

## 8. Tickets

| ticket | what | files | depends |
|---|---|---|---|
| t0 | intercept: background job entrypoint and SessionStart/PreCompact payloads; one `clear` SessionEnd/SessionStart pair; record values in this spec §9 | none (evidence) | — |
| t1 | role proposal with guards (a)(b), `--as agent-proposal` authority, `(agent proposal)` in show/who/card, explicit "no snap" line | `wake.rs` (resolution, brief), `role_store.rs` (authority), `role.rs` (as value), `main.rs` (help), tests | — |
| t2 | transcript seeding: pure parser `seed_items(&str) -> Seeded` in `transcript.rs` or a new `snap_seed.rs`; `hook-snap` wiring, merge, secret screen, usage counts | `snap_seed.rs`, `wake.rs::run_snap`, `handoff.rs` (`seeded` field), tests with fixture transcripts | — |
| t3 | role-less session snap: fold, brief section, `handoff list`, `hook-sleep` skip | `handoff.rs`, `handoff_store.rs`, `wake.rs`, tests | t2 (shared snap writer) |
| t4 | targeted recall section | `wake.rs`, `memory_search.rs` (reuse only), tests | t3 (items of either kind) |
| t5 | background-entrypoint claim rule (value from t0); docs UC table, AGENTS.md sentence | `wake.rs::no_claim_reason`, `docs/memory.md`, `AGENTS.md` | t0, t1-t4 |

Implementers get one ticket each, with no subagents. Each ticket is reviewed by someone other than its
author (GLM 5.4 or Hydrogen), runs the full gate, and is trialled in bsr before it is called done.

## 9. NUC answers (#8242 → #8245, 2026-12-10)

- Q2-Q7: the defaults as written (§3-§6, §1 for the #11 2b boundary).
- Q1: an agent may run the accept line without asking, with two guards: (a) coordinator only when the project has no
  coordinator lease, live or stale; any holder means print the state and do not run; (b) record it as an agent
  proposal, not `--as human`. §2 carries both.
- cort does not call claudecat: agreed.
