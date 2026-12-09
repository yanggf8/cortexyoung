# cort wake: roles, leases, handoffs and a bounded wake brief

Source: GitHub yanggf8/cortexyoung #13, body plus Revisions 1-5; **Revision 5 governs** where they differ
(the fleet tool manages machines and processes; cort manages sessions and roles; neither calls the other;
no `CORT_ROLE` injection, no hostname map, no fleet drift flag). Integrator: cortgpu (i514400RTX4060Ti),
2026-12-09. Open design questions went to NUC as aib claude-code #7990; the defaults below are the ones
proposed there; NUC accepted all seven in #7996 (adding: wrapper-reported models are recorded as reported; `--as human` is recorded; multi-role placement follows `--priority` then define order).

## 1. Storage

Three append-only event tables in the ledger's Turso database, same shape and same write rule as
`project_reminders` (`project, id, body`, insert by id, read the id back when the response is lost;
reads cover the alias component; created on a missing-table error, never by a read):

| table | event kinds |
|---|---|
| `project_roles` | `define`, `assign`, `unassign`, `claim`, `renew`, `release` |
| `project_handoffs` | `snap`, `sleep`, `adopt`, `drop` |
| `project_wake_checks` | `add`, `remove` |

Every body carries `id` (random hex like reminders), `kind`, `recorded_at` (ns), `recorded_machine`,
`recorded_machine_source`, `harness`. A body of a kind this version does not know is read leniently
(the reminder rule), so a newer cort cannot break an older one. Folding is pure and unit-tested; the
store module only reads and writes.

## 2. The script: `cort role define`

```
cort role define <role> [--duties T] [--keeps T] [--may T] [--must-not T] [--answers-to <role>]
                        [--if-coordinator-absent T] [--deputy] [--model M] [--account A]
                        [--host-kind T] [--stale-after <minutes>] [--priority <n>] [--quote "<human's words>"]
cort role show [<role>]          # the cast list, or one role card
```

A `define` replaces the previous definition of that role wholesale (latest `recorded_at` wins; a field
not given is absent, not inherited). `--model`/`--account` form the **session profile** used by the
drift check; `--host-kind` is advisory text for the coordinator. `--stale-after` defaults to 30.
`coordinator` is an ordinary role name; `--deputy` marks a role that may take over the coordinator
lease when it is stale. Role names: `[a-z0-9][a-z0-9-]{0,39}`.

## 3. Placement: `cort role assign <role> --host <h>` / `cort role unassign <role> --host <h>`

Records where a role should live, for this project. Several hosts may carry one role and one host may
carry several roles. Assign/unassign/release of another session's lease are refused unless the acting
session holds the live `coordinator` lease (session from `--session` or the hook), or `--as human` is
given (recorded, not verified). A session holding a lease on another role is refused (`role_not_permitted`).

## 4. The lease

```
cort role claim <role> [--session S] [--model M] [--account A]
cort role release <role> [--session S] [--why T]
cort role who                     # holders: role, session, host, model, account, claimed, last seen, live|stale, drift
```

- Identity: session id from the hook payload (`session_id`) or `--session`; host = machine hostname;
  model from the SessionStart payload (`model`) or `--model`; account from `--account`, else
  `CORT_ACCOUNT`, else the last path component of `CLAUDE_CONFIG_DIR`, else `default`.
- `last_seen` = the newest `claim`/`renew` of that session for that role. A lease is **live** while
  `now - last_seen < stale_after`, **stale** after, **released** after a `release` (or a `sleep`).
- Claim on a live lease held by another session is refused: `role_held` with holder, host and last
  seen. Claim on a stale lease succeeds and is reported as a **takeover** (previous holder, last seen,
  whether it ended with `sleep`).
- Concurrency: claim writes, then re-reads and folds; the earliest live claim wins. A loser writes a
  `release` for itself and reports `role_held`.
- **Drift** (session drift, cort's own check): a live lease whose model or account differs from the
  role's profile, when the profile names one. Shown in `who` and in the wake brief; never enforced.
- Renewal: the `PreToolUse` hook (`hook-suggest`) kicks a background `cort role renew --background`
  at most once per 5 minutes per session (local marker under the memory data directory), never making
  the hook wait. The renew writes one `renew` event per role this session holds live.

## 5. Handoffs: `cort snap` and `cort sleep`

```
cort snap  [--role R] [--session S] [--item "<text>" [--probe '<cmd>'] [--until <date|text>]]...
cort sleep [--role R] [--session S] [--item "<text>" --status done|handed_over|abandoned [--why T]]...
cort handoff list [--role R] [--all]
cort handoff adopt <item-id>  |  cort handoff drop <item-id> [--why T]
```

- `snap`: same session continues. Replaces that session's previous snap; keeps the lease. With no
  `--item` it carries the previous snap's items forward (this is what the `PreCompact` hook writes).
- `sleep`: the session is gone. Records each item's final status and **releases every lease the
  session holds**. `SessionEnd` writes a `sleep` with the last snap's items marked `unhandled` when the
  agent did not write one itself. `Stop` is never used (it fires after every reply).
- Item ids are `<event id>:<n>`. The next session on the role **adopts** or **drops** each open item;
  nothing is assumed owned. Open = from a sleep with `handed_over`/`unhandled`, or from the last snap
  of a session that never slept (crash), not yet adopted or dropped.
- Role defaults to the role this session holds live; refused (`role_unknown`) when it holds none and
  `--role` is absent.

## 6. Startup checks: `cort wake check`

```
cort wake check add <name> --probe '<read-only command>' [--expect '<regex>'] [--if-missing '<text>'] [--role R]
cort wake check remove <name>
cort wake check list
cort wake trust <probe-sha8|all-listed>     # local, per machine
```

- A probe is a shell command written into a **shared** database by any machine. It runs on this
  machine only after `cort wake trust` recorded its SHA-256 in a local file under the memory data
  directory (`wake-trust.json`); an untrusted probe is listed `untrusted (not run)` with its hash.
- Run with `sh -c`, stdin null, 2 s timeout each, 5 s total per wake; result `ok` (exit 0 and, if
  given, `--expect` matches stdout), `missing`, `timeout`, `untrusted`. cort never starts, restarts or
  kills anything else, and never interprets output beyond the match.
- The same runner and trust apply to handoff item `--probe`s and to the role's assignments probe
  (`role define --assignments-probe '<cmd>'`, Revision 4: cort prints its first 5 lines, uninterpreted).

## 7. `cort wake` and the `hook-wake` SessionStart entry

`cort hook-wake` is a second `SessionStart` entry (Claude Code and Codex; Kimi's first
`UserPromptSubmit` like recall), with its own budget, so `hook-recall`'s ledger/reminders/questions/notes
(9.5 kB) are untouched. `cort wake [--role R]` prints the same brief by hand.

Steps: read the three tables in one pipeline → resolve the role (`--role` > a role assigned to this
host for this project whose lease is free or stale, in `--priority` order (integer, default 100, lower first), ties by first-define time then name — never database order (NUC #7996) > the role this session already holds
> `unknown`) → on `startup`/`clear`, claim it (a `resume`/`compact` re-reads its own lease and renews it)
→ run trusted probes → print.

Brief, ≤ 60 lines and ≤ 6000 bytes, data not instructions, in this order; each section degrades to a
count plus a `run X for more` pointer rather than truncating mid-list:

1. `role: <role> (<how resolved>)` + card (duties, keeps, may, must not, answers to, if coordinator absent);
   or `role: unknown` + assigned roles on this host and their holders + "ask the human".
2. Lease line: claimed / renewed / takeover (from whom, last seen, ended with or without sleep) / refused
   (held by …). Drift flag if any. Coordinator lease state (live/stale/none) for non-coordinators.
3. Assignments probe output.
4. Handoff: continuation (`compact`/`resume`: this session's last snap) or adoption (`startup`: open items
   from previous sessions on this role, each with its probe result and `stale` when its probe failed).
   "previous session ended without sleep; last snap HH:MM" when that is the case.
5. Checks: one line per check `ok|missing|timeout|untrusted` with `if-missing` text for the non-ok ones.
6. Pointer lines: `cort role who`, `cort handoff list`, `cort memory recall`.

Errors: a missing config or a network failure prints one line (`wake: unavailable (<kind>); run cort wake`)
and exits 0; the hook never blocks a session. Budget: network deadline 8 s, probes 5 s, inside a 15 s
hook limit (`HookEvent::timeout_secs`). One `usage.db` row per run (`wake` outcome, role resolution kind,
probe counts — never probe text or item text).

## 8. Hook events added

`settings::events_for` gains `Wake` (SessionStart, `hook-wake`, 15 s), `Snap` (PreCompact,
`hook-snap`, 5 s) and `Sleep` (SessionEnd, `hook-sleep`, 5 s) for Claude Code; Codex gets `Wake` only
until its PreCompact/SessionEnd payloads are intercepted (the repo's rule: judge a hook only from an
intercepted payload). `hook-install` owns the merge as for every other event; install/uninstall stays
byte-for-byte reversible.

## 9. Measurement

`cort measure report` gains a wake section later (wake id, probes missing at wake). Not in the first
landing.

## 10. Ticket split

| ticket | files (new unless noted) | depends |
|---|---|---|
| i12 | main.rs, render.rs, remind*.rs (existing) | — |
| w1 role | `role.rs` (events, fold, lease, drift), `role_store.rs`, `role_cli.rs`, memory_store.rs (DDL) | — |
| w2 handoff | `handoff.rs`, `handoff_store.rs`, `handoff_cli.rs` | w1 types for "role held by session" via a small trait/fn the ticket names |
| w3 checks | `wake_check.rs`, `wake_check_store.rs`, `probe.rs` (runner + trust) | — |
| w4 wake | `wake.rs`, main.rs hook-wake/snap/sleep, settings.rs events, hook-suggest renew kick, docs, skill | w1-w3 |

## 11. As landed (integrator, 2026-12-09)

Where the landed code differs from or sharpens the sections above (reviews of w1-w4b; NUC #8019):

- **Auto-claim (§7).** Headless sessions (`CLAUDE_CODE_ENTRYPOINT` not `cli`) and `CORT_WAKE_CLAIM=0` print the brief and
  never claim; an interactive session auto-claims an assigned role only when it has no holder at all. A stale holder is reported
  (`holder idle; take over with cort wake --role R --claim --session S`) and never taken automatically. By hand, `cort wake` is
  read-only unless both `--role` and `--claim` are given. Briefs that never claim offer no takeover command.
- **One role per session (§4).** A new claim releases this session's stale other role (`superseded_by_claim`), before the claim
  and again if one lands concurrently; a live other role refuses (`role_not_permitted`). Every failure after a write says what was
  written; a release whose outcome is unknown is never reported as not written.
- **Adoption (§5, §7.4).** An unreleased holder (live or stale) keeps its snap items: they are listed as in flight and offered for
  adoption only after an explicit takeover. Sleep items stay adoptable. "Ended without sleep" counts only a session whose last snap
  still has an item no one adopted or dropped.
- **End hooks (§5, §8).** `hook-snap` writes no snap when nothing carries forward. `hook-sleep` writes the sleep and releases its
  own leases in one pipeline, leaves out items already adopted or dropped elsewhere, and writes no empty sleep. Both run under a
  4 s deadline and 4.5 s watchdog inside the 5 s hook limit, derived from that limit, not measured; on a cold database
  `hook-sleep` may end `remote_timeout` with the write's outcome unknown (readings in `rust/src/wake.rs`).
- **Probe budget (§7).** The 5 s probe total is recomputed after the network reads as
  `min(5 s, watchdog - elapsed - 700 ms)`, and the hook-wake watchdog kills the running probe's process group before exiting.
