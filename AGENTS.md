# AGENTS.md

Instructions for any coding agent working in this repository (Codex reads `AGENTS.md`; Claude Code reads `CLAUDE.md`, which is a symlink to this file so the two can never drift).

This repo builds `cort`: local code intelligence over `ast-grep` + SQLite, plus an explicit
cross-machine project memory client backed by TursoDB.

Every tool is agent-first: agents drive it directly, and a rule that makes an agent take detours is
what gets simplified (user, 2026-10-30).

**The repository's long-term product goal is durable project memory for Claude Code,
source-checkable where a source exists and explicitly labelled `unsourced` where none does, across
sessions: an agent should recover the right project fact or correction, know its scope and source,
and detect when it was superseded.** `cort memory` now supplies an explicit reviewed
decision ledger across machines, and since 2026-10-27 Claude Code's `SessionStart` hook pushes its active
entries into each session; automatic conversation capture remains open.
The shipped code-intelligence CLI has its own measurable goal: make the caller-set enumeration an
agent already performs — and often gets wrong — cheap, checkable edge by edge, and able to say
whether the set is complete. The third clause was promoted from a property of
the second to a goal in its own right on 2026-09-01, because the two are answered by different
machinery and one of them is done: `verify-impact` grades a printed edge against its call site
(soundness, "is this row real"), while `impact --coverage` is the only thing that speaks to
completeness ("is any caller missing"), and completeness is where the tool is currently weakest — see
the receiver-gate and 62-of-63 numbers below. A caller set nobody can bound is not evidence, however
cheap it was to produce. Two scope facts to state rather than imply: the screen answers for
**callers** only (`impact` emits `dependents`; there is no callee/`dependencies` direction anywhere in
the product as of 2026-09-01), and it is a text-and-index screen, so it can be honest about what it
did not read but can never be a compiler.

Do not justify graph work by saying users ask relationship questions. They do not: on the
surviving local corpus (`cort-evals demand`, `docs/2026-08-31-demand-recheck.md`) 1,214 genuine user
instructions held **one** relational question (0.08%), and 4-7 (0.33-0.58%) were instructions that
cannot be done correctly without a call-site set - all of them on the delete / refactor / review path.
The same corpus shows 42% of what arrives as a "user message" is a pasted agent report being fact-checked,
which is the real surface: the agent does this work unprompted, gets multi-hop answers wrong in 6 of 10
cells (`evals/runs/2026-08-30-graph{,-sample2}/`), and is then asked to prove it. Cost per use is already
settled (7.7x smaller tool payload — ~6.7x since schema v4 added two columns to the lean row — at ~4x
fewer turns, same venue, same task set; README's cost section carries both figures). **Checkability is the
open half.** Its first piece landed on 2026-08-31 (schema v4): `relationships` stores `call_site_line`
and `call_form`, `impact` prints `@<line> <form>` beside each dependent's definition line, and
`cort-evals verify-impact` grades an edge against that single line (117/117 dependents on the 5 cct
chains, 64/64 on 4 chains in this repo). The rest of that half is still open and it is the *other*
direction of the same claim: `enumeration_may_be_incomplete` now has two causes and no more (a named
gap row, or a file the screen never read -- `unparsed` became advisory on 2026-08-31, coverage-v2, after
two chunk-less files in this repo were flipping all 60 sampled seeds), and skill + README + the report's
own `reading` field say what `false` does and does not entitle anyone to conclude. Still open: the
receiver gate attaches 9 of 4,833 receiver call sites at `a0269cda` and 12 of 5,843 at `dbc971f7`
(was 12 of 5,212 at `d4637150` -- this line moves with the tree, quote it with its commit; all
correct in every graded run; the refusals are where recall still leaks, each one a `--coverage`
row -- `cort-evals recall-exp` re-derives the population, so quote it with its commit). Since
2026-09-17 `cort-evals gate-audit` cuts those refusals by the gate's own reasons: on this repo at
`d6ea1991`, 34 of 9,971 raw receiver edges attached -- 9,586 zero-candidate (the std/dependency
frontier by construction), 185 multi-candidate, 145 ownerless, and 21 binding-refused, which is
the type-directed-dispatch candidate population and the number that decides whether trait-dispatch
edges are ever proposed -- and on a
hub-dense venue like cct the boolean is still true
for 62 of 63 sampled seeds -- which is why the instruction is *read the rows*, not *watch the flag*. A
change that makes an answer cheaper to verify is on the main line; a feature that only makes answers
more numerous is not.

**`PreToolUse` is a thin trigger since 2026-10-25; cort's own judgment stays silent.** It is deployed by
`install.sh` in the same run as the skill and runs `cort hook-suggest`, which reads the payload and
records one row in local `usage.db` -- `fired` with the harness, model, tool and project, or
`no_payload` when stdin was not JSON or carried no (or a null) `tool_input`; a `fired` row then kicks
collection when a run is due. Since 2026-10-28, a configured external gate via `cort hook-gate`
may deny a `Bash` call only when it exits 75; all other results stay silent and allow the call.
Claude Code, Codex and Kimi all honoured that deny on `Bash` in a live run on 2026-10-29. The hook measures demand; it is not a
path by which ClaudeCat memory reaches an agent. Recording without speaking began on 2026-09-27; the
search suggestion and the `judge` behind it were removed on 2026-10-25 (T5/T6), and what survives of
that vocabulary in `rust/src/hook.rs` is `LEGACY_SUGGEST_OUTCOMES` and `SUGGEST_DECLINES`, kept only
so a census can still attribute the v≤5 rows the judging hook left behind. The dated lessons stand:
the delivery experiment followed 409 searches in skill-bearing sessions with zero `cort` calls, and
the rule behind the suggestion was one decision across plural parsers -- a second copy of a
*parser* was just code, a second copy of the *decision* made `cort-evals hook-probe`'s calibration
describe something other than what shipped. A hand-rolled approximation of that rule, tried on
2026-09-02, over-counted its own corpus by 48% and 4x on the two surfaces
(`docs/2026-09-02-hook-wiring-correction.md` §15, §16); `hook-probe` itself was removed on
2026-10-24.

**A parser may be plural; the table may not.** `cort hook-install` owns the settings merge for the
same reason a `jq` pipeline would not -- preserving other people's hooks, collapsing duplicates, and
refusing a file it cannot parse are logic, and logic needs tests -- one module per dialect
(`settings.rs` JSON, `settings_toml.rs` Codex, `settings_kimi.rs` Kimi). It also owns **which
harnesses ship, which file each reads, which dialect it speaks, and which subcommand each event
runs**: that is `HOOK_TARGETS` in `main.rs`, reached through `hook-install --all`, and `install.sh`
holds none of it. It used to hold all four, restated on each of six calls, and bash's copy was the
one that shipped -- so the binary's own defaults were never exercised and had rotted into answering
`--status --format kimi` about `~/.claude/settings.json`
(`docs/2026-09-03-installer-dedup-and-attribution.md` §2, §3). The one fact only the installer has
is which binary the harness should run: the installed layout puts a shim in front of the real
executable and `--check` verifies the shim, so `--command-prefix` is required and never defaults to
`current_exe()`. `--all --lean` speaks TSV **with no empty field ever** -- tab is an IFS whitespace
character, so `read` collapses runs of tabs and drops the empty one between them. Recognition of our
own entry is a token test, never a suffix test -- anchoring it to the end of the command line is
what let `--status` report `wired: false` on a machine where the hook was firing, twice
(`docs/2026-09-02-hook-wiring-correction.md`).

**The name in a transcript is not the name in a payload.** Codex's rollouts call its shell tool
`exec_command`; its `PreToolUse` payload calls the same tool `Bash`, captured live on 2026-09-03
(`tool_name: "Bash"`, `tool_input.command: "ls"`, alongside `model`, `cwd` and `transcript_path`).
So `matcher = "Bash"` is correct and always was -- that is what §12's "Codex's payload is Claude
Code's byte for byte" covers, values and not just field names. Reading the rollout name and changing
the matcher to `exec_command` broke a hook that worked, and then four hypotheses were spent chasing
a symptom that change had created (the matcher's value, stale trust, the command's shape, the
working directory). **Judge a matcher only from an intercepted payload, never from a transcript.**

That normalisation is a rule and not a special case: a live run on 2026-09-03 16:48 showed Codex
firing the `PostToolUse` entry on a *file edit* -- so it renames its edit tool into Claude Code's
vocabulary the same way it renames `exec_command`, and `apply_patch` needs no matcher of its own.
The same run showed the alternation `Bash|Edit|Write|MultiEdit|NotebookEdit` matching a `Bash` call,
so Codex compiles a matcher as a regex, which nothing before had established (`"Bash"` was the only
value ever seen firing, and the one alternative tried could not have matched on either reading).
Neither fact came from an intercepted payload: the edit was identified by which hook *stayed
silent*. `Suggest`'s matcher is the bare `Bash`, so a fire on `Refresh` alone is a fire on something
that is not Bash. **Two entries with deliberately different matcher widths are an instrument, and
the narrow one is the control** -- worth keeping in mind before anyone tidies them into agreement.

**`--status` reports that a state exists, not that it is still current, and that has now misled
three times.** Twice it called a firing hook `wired: false` (a suffix test anchored to the end of
the command line, `docs/2026-09-02-hook-wiring-correction.md`); on 2026-09-03 it called
`trusted=true` an entry `install.sh` had just rewritten. The field is not miscomputed -- `trusted_at`
only ever asks whether a `trusted_hash` exists at that `gi:hi`, which its own doc comment says --
but that is a different question from the one a reader brings. Codex re-prompted for review on a
rewrite that changed **only the matcher** and left the command byte-identical, so `trusted_hash`
covers the entry's shape and the installer's notice at the moment of the rewrite is the
authoritative signal. Nothing after the fact can verify a trust; only a live run can
(`docs/2026-09-03-installer-dedup-and-attribution.md` §12, §13).

That interception has to be able to prove who called it. One round was lost to a `harness=codex`
row this session had written itself: all five in the local database were hand-fed self-tests, so the
"first real fire" two hypotheses rested on never happened. The probe that finally settled it logged
its parent's command line. **A figure that cannot say what produced it is not evidence** -- the same
rule as the machine stamp below, one level down: there it cannot name its machine, here it cannot
name its process. `docs/2026-09-03-installer-dedup-and-attribution.md` §7.

**A number that cannot say which machine produced it is not comparable to anything.** `usage.db`
stamps `MACHINE_ID` once and never rewrites it, so a database carried to a second machine keeps
naming its origin and the report can say `mixed`; `cort usage`'s lean header and every `cort-evals`
report carry the id and its source. This is not hypothetical bookkeeping -- on 2026-09-03 a table of
417 Codex fires was reconciled against this machine's 2 before anyone noticed they were different
computers. Schema-v1 rows carry no machine of their own, so once two machines wrote to one old
database those rows cannot be separated. Schema-v2 rows carry a per-row machine stamp; the
aggregate still warns when its file's origin differs from the current machine.
**Harness is which program ran, model is who answered, and machine is where** -- three dimensions,
and the harness total stays whole regardless of the other two (`hook_models_at` is a second lens,
never a split of the first).

**A time budget is measured before it is written down, not tuned against CI.** Session recall's
deadline changed three times in three hours on 2026-10-29 -- 4500 ms with 200 ms before the
watchdog (`36524521`), 4300/400 after a local test came within 30 ms of it (`09aab479`), then
3800/900 after CI's runner still lost to the watchdog (`652497e9`) -- and only the last was derived
from a measurement: strace showed a 4.175 s socket timeout blocking for 4.205-4.389 s. When a
number sits against a hard limit (a harness's hook timeout, a test bound), measure each part that
spends it -- the wait as the kernel actually ends it, the work after it -- where it runs slowest (a
debug build, CI's runner), and put the reading and its machine in the spec or commit that sets it.
The limit itself moved on 2026-11-24, for recall alone: 15 s in the harness entry, a 12 s deadline.
The reading was 1,324 `hook-recall` rows of 2026-11-06..11-24 from NUC11i5, Thinkpade15,
i51149R3050 and i514400RTX4060Ti (cort-measure, read on i5940R3070). Every timeout stalled in the
response phase; since 11-11, reads 1-10 min after the previous one were slow or timed out 1 in 384,
and over 10 min about half; successful cold reads lengthened from ~2.0 s (11-06) to ~3.3 s (11-10),
then hit the 3.5 s cap. Of 27 timeout episodes, those a later read bounded were done 4.0, 4.1, 4.1,
4.5 and 4.8 s after the first read began; three were still not answering after 5 s (longest 10.2 s
across two reads, possibly two cold starts); 42 of 42 reads that completed 10 s to 5 min after a
timeout succeeded. Probing 20:48-22:34 caught no cold start, so no direct cold timing exists.

**Delivery was disabled by default, including Kimi's deny, and since 2026-10-25 there is nothing
left to deliver.** The `CORT_SUGGEST` switch and Kimi's deny went out with the suggestion itself
(T5/T6). The bounded exception is worth remembering as history: Kimi's `PreToolUse` kept only
results whose `action` was `block` and discarded every allow-shaped one before the model saw it, so
a suggestion there would have arrived as a deny or not at all -- once per symbol per session, then
yield. Whether that deny actually changed what the agent did was never settled: two runs and one
uptake is not enough to quote it as established (§16).

**The repo is pure Rust. No JavaScript, TypeScript, Python or other scripting language may exist as executable code** — not as a product entry point, not as tooling, not as tests. The eval harness that used to be six `.mjs` files was ported into the `evals/` crate for exactly this reason. Bash stays only where the platform requires it (`install.sh`, `tests/install-smoke.sh`); it is not a place to put logic. If a task seems to need a script, add a Rust subcommand to `evals/` or `rust/` instead.

**No absolute paths from any developer's machine, and no Node-installed toolchain paths, anywhere in
the repo — including test fixtures and fallbacks.** `ast-grep` is provisioned by `install.sh` from the
pinned native release asset (or `cargo install`); a test that cannot find it prints `SKIP:` instead of
reaching for a host-specific binary.

**A `skills/<name>/SKILL.md` is deployed byte-for-byte.** Nothing — not an ownership marker, not a
comment, not a banner — may be inserted into it, because two third-party parsers own that format and
the frontmatter key set is closed. `install.sh` claims ownership in `.cortexyoung-managed` beside the
file, recording the SHA-256 of the bytes it wrote; `rust/tests/skill_format.rs` gates the source shape
and `tests/install-smoke.sh` gates the deployed shape.

Everything executable is Rust except two files bash actually requires: `install.sh` and
`tests/install-smoke.sh`. The ast-grep test double is a Rust bin (`fake_ast_grep`, declared in
`rust/Cargo.toml` and covered by `rust/tests/fixture.rs`), always built so `cargo test` needs no
special feature and never installed — `tests/install-smoke.sh` asserts the payload ships nothing
but `cort` and the pack.

**Two hook events, and the second one repairs rather than reports.** `PreToolUse` on `Bash` (and
Kimi's `Grep`) records one row in `usage.db` and, for a `fired` row, kicks collection, speaking
nothing to the agent unless a gate configured with `cort hook-gate` denies a `Bash` call;
`PostToolUse` on edit tools runs `cort index --incremental`. The second exists because the first,
while it still judged, could only ever *say* the index was behind and
that was measured at 19 re-index runs against 2,700+ fires in 90 days -- and because the staleness it compared was git
heads, so an edited-but-uncommitted tree read as fresh while its answers were already wrong.
`hook-refresh` never creates an index, gives up rather than wait on a busy database, and exits 0
whatever happens, and it is silent. From 2026-10-30 to 2026-12-07 it also printed one capture line on a
qualifying Claude Code private-memory save (`docs/superpowers/specs/2026-10-30-memory-capture-nudge-design.md`);
the line was removed when its kill criterion held -- the private-only share of memory-writing turns
read 48% (45 of 93, every project on NUC11i5) and 2 of 4 in this repo, against a 44% baseline (4 of
9, this repo only; its transcripts have since aged out, so it cannot be re-read) -- and the save is still
classified in the usage row (`capture`, `qualifying_*`). Both entries live in the same three files, told apart by their
subcommand rather than by position -- in Kimi's flat `[[hooks]]` array nothing else can tell them
apart. An install-then-uninstall cycle must hand every one of those files back byte for byte,
including comments that belong to other owners; that is a test, because it was a bug first
(`docs/2026-09-02-hook-wiring-correction.md` §17).

**A third event, recall: `SessionStart` runs `cort hook-recall` for Claude Code and Codex, `UserPromptSubmit` for Kimi** (Claude Code since 2026-10-27; Codex and Kimi payloads intercepted 2026-10-29). Agents did
not recall the ledger unprompted, so recall is pushed at session start, resume, clear and compaction:
the active entries for the project go into `additionalContext`, newest first, capped at 20 entries and
6000 bytes. Global lessons (#20) join the same pipeline as two more optional reads pushed last -- the
global ledger and its lifecycle rows, each dropped alone on its SQL error or an undecodable body,
resent in the unaliased retry under their literal `GLOBAL_PROJECT` binding, and disabled in a notes
retry when they failed in the same answer -- and render under their own header inside a 1200-byte /
4-entry sub-cap carved from the same 6000/20: the project share shrinks to 4800 bytes and
20-minus-globals-shown entries only when at least one global renders, the weekend reserve stays
charged to the project share, and each global line is labelled `(global, from <origin-id8>, ...)`
carrying its entry id8 token; project ledger lines carry the same token (2c §2.2.1), as do the
wake brief's related-memory lines, so a shown entry can be cited with `cort memory use <id8>`
where it stands. SessionStart writes no use rows for either (shown is not use). It also lists other machines' harness notes for the project -- names and hosts
only, never bodies, capped at 15 and 1200 bytes, and labelled unreviewed. Open questions (1500
bytes) and dated reminders (`cort remind`, 800 bytes, listed from the day before their date, or from
their instant when filed with a time of day, until closed, placed right after the ledger entries) come from the same pipeline; each of notes,
questions and reminders is dropped on its own SQL error without taking the others (a dropped
reminders read still prints one line saying so); a non-SQL error in any statement fails the whole
read. The memory lifecycle table (#11) is one more such optional read, dropped silently on an SQL error and never sent in the unaliased retry, and since 2026-12-16 two trail reads beside it (the project component's and the global namespace's `project_memory_use` rows, each dropped alone on an SQL error or an undecodable row, the project one likewise never sent in the unaliased retry) name the quiet-expired entries — `short_term_expired` with no activity (record, promote, restore, hit or use) for 7 days since 2026-12-18, #37, the short-term window; until then the 60-day long-quiet window, which explicit recall's demotion and `stale` marking, wake's ` [stale]` and review candidacy still use — which SessionStart then leaves out of the pushed shown set without counting them as omitted, freeing the 20-entry/6000-byte quota for the entries behind them; a dropped trail read fails open to the undegraded set, the entries stay in the ledger and in explicit recall, and SessionStart ordering and labels stay the fold's. On an enabled project the lifecycle read leaves hidden entries out of the cut, puts due-for-review entries last with a ` [<state>]` suffix, and adds a weekend `N memory entries await review` line inside the ledger's 6000 bytes (its count is the enabled caller's dues plus the enabled global namespace's dues, each entry once, no what-if dues from either side). That count stays caller + global even though `cort memory
review` is whole-system since 2c t4 — every enabled component folded once, a foreign
component that fails to decode isolated in `unreadable_components` instead of aborting the
queue, settling commands carrying `--project <stored-id>` or `--scope global` — and review's
scores there and in `list` are display-only `score_basis=unmeasured` placeholders that filter
nothing; since 2026-12-15 (2c A4, reversing D4) the same scores also order explicit layer-2
recall below the term-match keys — tier, then matched terms, then long-quiet-expired entries last within
the tier (since 2026-12-16; such hits carry `stale: true`, wake related-memory lines the same
` [stale]` suffix without demotion, and layer-1 `--keys` is neither demoted nor marked), then score, then the old
recorded_at/key/id tiebreaks, with the global ≤5 cap taken after ordering and a failed score
read degrading to the old order — on these unmeasured constants by owner decision, while
SessionStart, wake and layer-1 (`--keys`) ordering stay score-free. `score_basis=unmeasured`
stays on displayed scores and the freeze gate governs constant values only, never ranking's
existence. Candidacy remains (long time-due or short-term-expired long-quiet, #31) +
activity-veto only and θ inert until the
freeze gate (≥500 real hit+use rows and ≥4 weeks since t2 landed 2026-12-14, not met before
2027-01-11); a `wrong` entry, marked same-turn with mandatory evidence, is hidden from every
surface that reads the fold at once and returns only via `restore`. Since 2b the same fold carries
`parent`/`tag` events: the declared parent is stored verbatim, cycle-closing parent events are
inert in fold order, a hidden entry's parent/tags freeze until `restore`, and the effective parent
is derived at read time (supersession successors followed, at most 16 ancestors — a ratified guess
with a revisit trigger, spec D6 2026-12-14) so archiving a parent re-parents its children with no
write; review lists such children as `parentless`, distinct from `orphans` (events naming an entry
the ledger lacks), and the tree statement that feeds `parent`/`children`/`path` display is a separate
ledger inside the same ≤2 trips whose cost stays in `server_rows_read` (broad probe `deploy`: 174 rows,
65,237 server rows-read on a 255-row component, 2026-12-14 on i51149R3050 — `TREE_DEPTH=256` is that
measurement's frozen safety bound, not a semantic cap). Nothing flows along a parent edge and no score
ranks by tree or tag. It reads the shared database over the network in one pipeline (plus at most two retries, each
only with at least 200 ms remaining: under the unaliased project id when the ledger read fails with
a SQL error, and without the notes -- and without any optional read that failed in the same answer --
when a notes statement does) and never writes to it or takes a local lock. The
network deadline is 12000 ms from process start (`remote::RECALL_DEADLINE`); the network timeout
defaults to 11700 ms (`CORT_RECALL_TIMEOUT_MS`), is capped at 11900 ms, and is also limited to the
remaining deadline minus 100 ms. It was 2500/1500 ms until 2026-10-29 and 3800/3500 ms until
2026-11-24, and the first read after an idle spell still timed out (the reading is in the
time-budget paragraph above). Name resolution, connect and TLS together get 3500 ms of it
(`remote::RECALL_CONNECT_TIMEOUT`): only the response phase is slow on a cold database. The system
resolver cannot be interrupted, so recall resolves on a thread and stops waiting at that bound (or
the request's, if less); no other network user bounds resolution.
With under 200 ms left, it sends no request. A watchdog exits the process 900 ms after the deadline
(socket timeouts overshoot it) and 300 ms more once the answer is being written, 13.2 s in all, so
the whole run stays inside the 15 s limit its harness entry carries. `HookEvent::timeout_secs` is the
one table of those limits: 15 s for recall on all three harnesses, 5 s for every other hook. An entry
still saying 5 s is drifted; `hook-install` rewrites it in place, and until then the harness kills a
read longer than 5 s with no notice and no usage row. On
`remote_unreachable`, `remote_blocked`, or `remote_timeout`, it injects a one-line notice to retry
`cort memory recall "<topic>"` when needed. A ledger that was read but does not decode (an integrity error such as an invalid supersession) is not an outage: the outcome is `ledger_invalid` and the line names the error and `cort memory status`. It records one `usage.db` row on every normal return.
Kimi discards `SessionStart` output, so its `UserPromptSubmit` entry prints the same text as a `message` on
the first prompt of each session only (a local marker per session id under the memory data directory).
`settings::events_for` is the one place that says which harness gets which event.
Claude Code also has a `UserPromptSubmit` entry (`cort hook-remind`) that shows, once per session, the
reminders from a local snapshot (written by session-start recall and by `cort remind` commands; it
reads no config and makes no network call) that entered their window since they were last shown; Kimi's
later prompts do the same through `hook-recall`, and Codex runs `hook-remind` too, since 2026-12-09
(`docs/superpowers/specs/2026-11-14-remind-live-session-design.md`). On Claude Code only, `hook-remind`
also carries the stale-note nudge (#21): two lines ending in a copyable `cort zoneout --session <id> ...`
template when the transcript has grown 2 MiB since the note's baseline (with no note the count starts
at 0, so a transcript already past 2 MiB nudges at once; a prompt whose note differs from the one the
marker recorded restarts the count at the current size), decided apart from the reminders and printed
after them. It stays network-free and config-free -- the local seed file and a per-session marker under
the memory data directory only -- and leaves the marker alone when the payload names no usable
transcript file.

**Three wake events (`docs/superpowers/specs/2026-12-09-cort-wake-design.md` §8).** `HookEvent::Wake`
(`SessionStart`, `hook-wake`, 15 s) is a second entry beside recall, never merged into it; it prints a brief of at most 60 lines and 6000 bytes under its
own 8 s network deadline and 9.5 s watchdog (no stdout, one `watchdog` usage row, killing any active
probe group before exit). Roles are read-only since
2026-12-29 (board #11407): `cort role who|show` read the old `project_roles` rows, every other role verb
and `cort wake --role/--claim` answer `role_disabled` and write nothing, and no hook, brief or handoff
needs a role (only a hand-run `cort wake` at a bare directory still searches the old rows, #28); a
startup check is bound to a seat, `<host>/<tmux session>` (`cort wake check add`, this session's by default;
`--anywhere` for every session of the project), and runs only in the brief of the session exactly there, never
in a dispatched run, once its probe is trusted on that machine -- `add` and `bind` trust it where they are
typed, a check from another machine still needs `cort wake trust` there; an old check filed for a role runs
nowhere and the brief names it with its `cort wake check bind <name>`; `project_roles` stays provisioned and is never deleted. A dispatched run (an
`sdk-*` entrypoint or `CORT_WAKE_CLAIM=0`, set it in dispatch wrappers) has, since #41, two end hooks
that write no handoff row and only maintain the seed file. First-prompt rule (#26):
on a vague wake-up (empty, a lone `.`, a greeting) open with one short status line from the
brief's actual facts — what loaded and what is not yet done
(handoffs awaiting check) — never claiming a load the hook did not deliver or that
reported unreadable/no project; a concrete task instead recalls its topic first. The cort
skill carries the full protocol. Every snap/sleep/seed
event carries the constant role `(none)` (never omitted — an older cort refuses a
role-less snap/sleep/seed row), and the seat `<host>/<tmux session>` plus the pane
(`$TMUX_PANE` as `%`+digits) when the writer is in tmux (absent otherwise), so a later brief
can tell "same place" (same seat AND pane) from "not closed". `Snap` (`PreCompact`,
`hook-snap`, 5 s) carries active snap items forward in ONE zero-item snap for the session
and writes ONE `seed` event beside it — even when there are no snap items
to carry, whenever the seed is non-empty, clears a previous one, or the resolved note differs
from the database seed's (so a note-only session writes one) — while a dispatched run writes neither. `Sleep` (`SessionEnd`,
`hook-sleep`, 5 s) writes the session's ONE `unhandled` sleep for unslept snapped items,
then the note's `next`/`promised`/`waiting` texts (`doing` only when the note has nothing
else), then the seed's open items — each marked with `origin: note|seed`, so a newer sleep of
the same session supersedes its own older sleeps' still-open `origin` items (`superseded`, not
open), and an `origin` item whose identical text of this session was dropped, or adopted by another
session, is left out; a re-end with no new note hands the still-open note texts over again (only
`cort zoneout --clear` ends them), and one with nothing left to hand over writes an empty sleep so the older items are superseded (an earlier background item counts as left until the transcript shows it ended) (writing no empty sleep when a session has no snap items, note texts or seed
items, and no open `origin` items); a non-headless run writes an `ended/<sha256(session)>.json`
marker under the memory data directory before any network call, carrying the exact event id
and `recorded_at` the sleep will use, so a failed read, a failed or unknown write, a timeout or
a watchdog exit can never lose the end handover: the marker and the local seed file are removed
only when the sleep is confirmed stored (or the read showed there was nothing to hand over),
and the next non-headless `hook-wake` on that machine for the same project re-sends the sleep
as `INSERT OR IGNORE` with the marker's own id, its statements in front of the reads in the
same pipeline (no extra round trip, a failure never breaking the brief). Once the hook has read the
database the marker holds the finished sleep (`handover: "full"`) and that is what is sent again; a
marker left before that is rebuilt from the seed file as `handover: "local"`, and the fold then keeps
the session's snap items open beside it, hands over the note and background items only the database
held, and lets it supersede only origins it carries. A marker younger than 6 s is left alone (its
hook may still run), one that does not read as a sound sleep is never sent, and it is removed only
while it names the event that was stored; a `hook-sleep` whose marker is gone stops, because its session
has resumed. `Snap`, `Sleep` and `cort zoneout` in a directory with no project write to the
project the note was written for, kept in the local seed file (with no note, the one the local registry
names for that session: `project_candidates::handover_project`), and a note of unknown project stays local.
An end in another project than the note's hands over its items and background work there and the note (or its
clear) to the note's own project, as a second `local` sleep under its own `note_only` marker (#44). An end with nothing to hand over still writes an empty sleep when the database holds a
seed for the session. A manual `cort sleep` (`handover: "manual"`) closes no note and no seed, a `local` sleep replaces only
its own copy of a background item, and a seed file that does not read is kept with its marker (`seed_unread`, #42: once that end's sleep is
stored, a new marker hands the file over by itself when it reads again); the marker of the
session that is starting is deleted instead, and its seed file stays live; both run under a 4 s network deadline and 4.5 s watchdog (derived from the 5 s limit; to be
measured on the fleet later), exit 0, and record a `v: 1` usage row. Their stdout differs:
`hook-sleep` prints `{}`; `hook-snap` prints summary instructions for the compaction summary -- a fixed
header, the note lines when the local file carries a note, and at most 8 open-background-work texts
within 4000 bytes -- and prints nothing when there is no note and no open work, or no parsed payload
or session. The summary reads only the local file, so a note that lives only in the database is not in
it; the brief after compact shows that note instead.
On compact the brief carries the note back. Under the zonein gate -- claude-code, or no harness for a
hand-run `cort wake --source compact` or `cort zonein`, never Codex or Kimi -- a `note` section sits
before `handoff` on compact and resume (with no note, compact
says `note: none written before this compact` and resume nothing), and on compact only, with a zoneout
stamp, the `seeded` section becomes a `zonein` view: each item once
as `finished <status>`, `running (...)`, `quiet since <HH:MM>` with its `check: tail` line, or `open`
(wake-ups keep their own line), then the board part. Since #32 (2026-12-17) the board is read on
**every** source and harness, under a checked identity: `AIB_NAME` when set, else claudecat's
registration for this tmux session (its cache's typed cells -- cell 10 a JSON object of env strings
whose `AIB_NAME` is taken, cell 17 a JSON array, cell 16 plain text, git origins resolved only for
this host's rows of this tmux session), else the tmux session
name, else the host -- a row of another project (checked before a row is dropped for having no
usable names), same-session rows without a window that resolve to different projects, disagreeing
name lists, or an `AIB_NAME` that
disagrees is a conflict that makes no call and prints
`board: not read, identity conflict: <candidates>; start from the matching project, or correct AIB_NAME or the claudecat registration`; a host name that is not a valid name makes no call either
(`board: not read, no usable board name; set AIB_NAME`); a headless run never reads the board
(compact prints `board: skipped` on every harness, `cort zonein` included on both its normal and
degraded paths -- whose project id is resolved locally from the root whenever that works, else the
row is used with basis `claudecat registration, project not checked` -- and other sources print
nothing). The call is `aib pending --all-boards --to <names,comma> --reader
<first> --json` -- never a verb that marks read, accepts or writes --
under `CORT_ZONEIN_BOARD_TIMEOUT_MS` (default 4000 ms; unset, invalid or zero uses the default;
hook calls are cut to wake's remaining deadline less 2010 ms for cleanup, join and brief,
and manual calls cap at 10 s; under 100 ms useful time starts no call; the identity resolves inside
the call's budget; NUC #8734's 2026-12-11
parallel-fetch readings on NUC11i5, i514400RTX4060Ti, Thinkpade15 and MacBook-Pro are in the
zoneout/zonein spec §4.2) -- at most 5 messages, mail whose leading `To:` header names one of our
names first (each with its local `MM-DD HH:MM` and `[to you]`, an optional leading bare `Re #N`
line skipped), then broadcasts, newest first, and a
message already named `<board> #<id>` in an item the brief *displays* (the capped seed and handoff
lines, never a seed's unshown tail; the board name must start at a token boundary) is skipped with
`, N already in the items above` on the total; the total is
`board: <P> pending for <name> (<N> to you; <basis>)` over all messages, `+` for an incomplete read
(a board's null receipt, `no_receipt`, its own or the root's `truncated: true`, a non-empty `failed`
list, or exit 3 -- every exit 3 is incomplete; nothing found then reads `none found for <name>,
older messages not checked`, never `0 pending`), `new` for messages after the stamp, and a
`board: unavailable (<reason>); pending unknown, check: aib pending --all-boards --to <names>
--reader <first>` line when the call fails, returns bad JSON or times out
(exit 3 still lists what it returned, in place of the total). Since #32 part 2 (2026-12-18,
ccr-config#12) the same section also shows the **dispatch state**: `aib dispatch list
--all-boards --to <names,comma> --reader <first> --json` (read-only; cort never runs `mark`,
`accept`, `done` or `cancel`, and never marks mail read) runs beside `pending`, at the same
time under the same bound, the same names and one identity, and every end of the run (normal,
watchdog, drop) kills both process groups; each call keeps its own outcome -- one failing
leaves the other's lines intact. A row is *ours* when it is `accepted` and its assignee is one
of our names (case-insensitive) or it is `open`; rows of one message for several of our names
(`each`) are one line when their states agree; at most 5 lines, accepted by you first then
open, oldest `accepted_at`/`marked_at` first --
`claude-code #10527 accepted by cortred 12-18 00:20: <title>` /
`claude-code #10530 open since 12-18 00:31 from ainews@nuc11i5: <title>`. A message listed
as a dispatch is not also listed as unread mail (the mail total still counts it), and a row
already named `<board> #<id>` in a displayed item keeps its line without the title, ending
`(item above)` -- the state is the new fact. The total is
`dispatches: 1 accepted by you, 2 open, 3 taken by others; read one: aib show <board> <id>`
(zero: `dispatches: none open or accepted for <names> (only marked messages count)`),
`truncated: true` gains `+` on every number (nothing found then reads `none found for
<names>, more not checked`), a row missing a field its line needs (board, id, state) or an
unknown state makes the answer incomplete (`+`), never a smaller total, and any failure is
one `dispatches: unknown (<reason>), check: aib dispatch list --all-boards --to <names>
--reader <first>` line with reason `timeout`, `aib missing`, `aib too old` (exit 2),
`board server too old` (exit 4), `connection failed` (exit 3) or `bad answer` -- never zero,
never "none". The degraded one-line form is ` · dispatches 1 accepted by you, 2 open` (or
` · dispatches unknown (<reason>)`) after the board segment. `-f json` gains an additive
`dispatches` object (`outcome`, `accepted_by_you`, `open`, `by_others`, `incomplete`, and
`items` of the listed rows -- board, id, state, assignee, at, title -- counts null when
unknown), and the usage row carries `dispatch_outcome`, `dispatch_open`,
`dispatch_accepted` (the accepted-by-you count) for every source that made a call.
Everywhere but a compact under the
zonein gate the board is its own section after the seeded one. Without a stamp the seeded form stays,
the brief says `during compact: unknown (no zoneout stamp)`, and the board still shows with no `new`
marks. When the database cannot be read the brief still prints the local note alone, headed `(from the
local file; database unreadable)`; no local note means no lines, and whether the database holds one is
unknown.
`Continue` (`PostCompact`, matcher `manual`, `hook-continue`, 5 s, Claude Code only, #40) makes a
session go on after a hand-typed `/compact`, which otherwise stops at the prompt: no hook's context
starts a turn, but an entry with `asyncRewake: true` that exits 2 does (run live on
i514400RTX4060Ti, Claude Code 2.1.358, 2026-12-28: idle without a `next`, went on with one). It exits 2
with a notice on stderr only when the session's **local** note has a `next`; an old note still wakes,
and the notice says when it was written, asks for the present state first and approves nothing. An
automatic compact (it continues by itself), a dispatched run, open background work without a `next`,
and every failure are silent, exit 0. Never let another path of it exit 2.
Recall and `Wake` also print the supervisor-AFK line first in their blocks when the shared presence
record says AFK: `supervisor AFK since HH:MM (until HH:MM | overdue | no time given): file questions
with cort question add, do not open a questionnaire, do not stop and wait.` It is one more optional
statement in the same pipeline -- dropped alone on its SQL error, an undecodable presence read
printing `supervisor: unknown (<reason>)` instead -- and the wake brief keeps it first under its caps.
Every successful presence read and every successful `cort afk` verb refreshes the local
`afk-snapshot.json` (session-start recall, wake, `cort afk on|off|status`, and the 5-minute
`cort afk status --background` kick); it is a local trigger only, never the truth, and every reader that
prints the state reads the database.
While that snapshot says AFK, `hook-remind` (Claude Code and Codex) treats a prompt that is not on the
machine-sent list (`afk::WAKE_PREFIXES`, `afk::MACHINE_PREFIXES`) as a possible return: once per AFK
period and machine it spawns a detached `cort afk maybe-back` and prints one line with the open-question
counts. A prompt that is exactly one halfwidth `.` after trimming both ends is the stronger, explicit
signal (`PromptKind::ExplicitReturn`, #27): in its own once-per-period marker namespace — a `maybe_back`
already recorded never latches it out — the hook spawns a detached `cort afk back-dot`, which writes a
guarded `back` (quote `.`, the prompt's sha, session and harness) under a deterministic per-period id
(`back_dot_id`), only while its away is still the newest state event, deduped across machines by that id,
and reads back `afk=false` before reporting success (still AFK for the same period is an explicit
`OutcomeUnknown`, never a success). The "are you back?" ask is suppressed for an explicit
prompt. `CORT_AFK_DOT_RETURN=0` opts out: `.` then falls back to the ordinary `maybe_back`. Ordinary
text still only ever earns a `maybe_back`, and `cort afk off --quote` still ends a period by hand. The
session that received such a prompt is told by `hook-remind`, once per session and period and whoever
spawned the child, to ask "are you back?" if the message is the supervisor's own; that line counts as
spent only after it was written out, and recall and the wake brief never ask. A
dispatched run (entrypoint `sdk-*` or `CORT_WAKE_CLAIM=0`) is never a return — explicit included — and
never gets the line. The hook stays network-free and writes nothing itself: the child does the one write.
`Snap` also captures a local-first seed of the session's open background work (and a `seed` event
in the shared database; display-only until `Sleep` hands it over; details in `docs/memory.md` "Session wake").
A session started in a bare directory (no origin, no `CORT_MEMORY_PROJECT`) resolves no project
(#28): `hook-wake`/`hook-recall` record each payload session's resolved project in a local
`session-projects/` registry, and at a bare directory `cort wake` lists candidate projects from
that registry (validated against the root's current origin, ≤30d), the shared database's old role
rows naming the session, claudecat's `fleet-sessions.json`
cache read-if-present (tmux-pane match or sole project for the host), and the local index
registry (untrusted) — merged as `unique|ambiguous|conflict|untrusted` with each basis. Since #30 (issue: a tmux session launched from $HOME registered with a
literal `~/` dir and a NULL window), claudecat dirs expand a leading `~/` (or bare `~`)
against `$HOME` before the existence/origin checks (no home: such rows do not resolve), and
its tmux match prefers an exact session+window row, else same-session rows whose window cell
is unspecified (NULL or empty) only when they resolve to exactly one distinct project
(`claudecat_session`); a named window is never a wildcard. Exactly one trusted project with a
local root then auto-reads: a hand-run `cort wake` prints that project's brief read-only, with a `project: <root> (via <basis>)` line and an additive
`resolved_project` JSON field, while `hook-wake` proceeds down its normal flow for that root. `ambiguous`,
`conflict`, `untrusted` and `none` keep today's behaviour verbatim: the CLI exits
`project_unresolved` with read-only `cort wake --root <root>` suggestions and the hook stays
silent.
Claude Code gets all of them; **Codex gets `Wake` only and Kimi none**, because the repo
wires only payloads it has intercepted (Codex's `SessionStart` on 2026-10-29; no `PreCompact` or
`SessionEnd` payload from Codex, and Kimi discards `SessionStart` output). `PreToolUse` also kicks a
detached `cort afk status --background` at most once per 5 minutes per session. Details: `docs/memory.md`
"Session wake".

**Both staleness checks are one-sided, and they lean opposite ways.** The head comparison
(`main.rs`, what `hook-suggest` read while it still judged) missed an edited-but-uncommitted tree;
the content comparison (`staleness.rs`, the `index_is_stale` printed beside every `impact` row)
missed everything that moves HEAD *without* dirtying the tree -- `pull`, `checkout`, `rebase`,
`reset`, a teammate's commit -- because its candidate set was `git diff HEAD` and after a pull that
diff is empty. Fixed on 2026-09-03 by giving `git_candidates` the head the index was built from and
diffing against it too (`docs/2026-09-03-installer-dedup-and-attribution.md` §9). The half worth
remembering is the second one: `index --incremental` shared that candidate set, so it re-extracted
nothing and then stamped the new head on anyway, which means
the `PostToolUse` repair hook was not merely failing to repair a pulled tree -- on the next edit it
*erased the one signal* saying repair was needed. Measured on this repo at `70e228f5..0d51e55b`:
`index_is_stale: false` over 17 changed files and a 5-commit-old graph. **A candidate set that
cannot be narrowed honestly must widen to everything**, never quietly to nothing, which is what
`narrowed: false` now means for a missing git *and* for a stored head git cannot resolve.

**The index is a cache, and the query is the one who heals it.** Telling the agent to reindex was
measured worthless twice — stale suggestions ignored 6 of 6, then a copy-pasteable chained command
adopted once in four days — while the edit hook refused 905 rebuilds in 7 days it was forbidden to
attempt. So since 2026-09-14 `impact` runs the repair itself (`rust/src/heal.rs`)
before answering: milliseconds when an incremental suffices, the full 1-2s rebuild inline when it
does not, and a single-flight background rebuilder (`flock`, kernel-released on death, never a pid
file) for trees past `CORT_HEAL_MAX_FILES`. A foreground command a person chose to run has the
budget a hook never will; the `PreToolUse` hook reads no index at all -- since 2026-10-25 it only records
a row and kicks collection, and since 2026-10-28 hands a `Bash` payload to a configured gate under a
time limit -- and the edit hook only repairs an existing index. What the payload
owes the reader is unchanged: `self_healed`/`heal_deferred` name what the query did about
staleness, and every disclosure field still means what it meant — they describe the answer's
basis, they never assign the caller maintenance work. One arm of that contract had to learn to
speak on 2026-09-24: the never-create boundary no-opped **silently** on an empty index, so the husk
a sandboxed create left behind on travel-2026 answered `repair=rebuild_required` with no heal
marker and two separate agents read that as "the heal never fired" — the index was simply never
bootstrapped on that machine. That arm now answers
`heal_deferred: "empty_index_never_creates"`; the bootstrap lever remains an explicit `cort index`.

**CI's first gate is `rustfmt`, and a gate that fails is a gate that hides the ones behind it.** Both
jobs run fmt, then clippy with warnings as errors, then `cargo test --locked --all-targets`; a
rustfmt failure skips the rest, so the repo spent days reporting on every push while checking
nothing (`docs/2026-09-02-hook-wiring-correction.md` §18). Editing this repo through `sed`/`perl`
formats nothing, so run `cargo fmt --all` in **both** crates before committing, and run clippy too
-- the pass that finally ran caught a doc comment that had been separated from its function and was
silently documenting a different one. **Storage failures are returned, never panicked on.** A
transient `SQLITE_IOERR_FSYNC` on a CI runner killed eight tests through four `.expect()` calls in
`rust/src/db.rs`, and the same panic would break `hook-refresh`'s promise to be silent and exit 0 on
every edit for as long as a disk misbehaved.

Before committing, run `CARGO_BUILD_JOBS=2 cargo run -q --locked --manifest-path evals/Cargo.toml --
gate` from this repository (an installed `cort-evals` may predate the subcommand). It runs CI's fmt,
clippy and test steps for both crates in CI's order under load-safe settings, stops at the first
failure, and ends with one JSON line naming the failed crate and step; `--crate rust|evals` and
`--skip-tests` narrow a quick pre-check, and `--release` adds CI's release builds. It does not run
the installer, the smoke test or shellcheck, which CI also runs.

## Shared decision memory (cort)

**Ownership correction (2026-10-19): cortexyoung owns the Claude Code continuity goal and the
memory database client.** The 2026-10-18 recommendation confused shared database synchronization
with ownership of memory behavior; the user intended only the former. The dependency direction
is claudecat → cort. `cort memory` owns the reviewed claim ledger in the shared Turso database;
the local file-reading store (`cort read`/`recall`) was removed on 2026-10-23. See `docs/memory.md` for
configuration and `docs/2026-10-18-cross-agent-memory-baseline.md` for the correction.

The local `cort` index stays local. All measurement collection is cort's (user, 2026-10-27):
`cort measure`, kicked in the background from cort's own hooks, uploads to cort's own database;
ClaudeCat collects nothing, and its `claudecat telemetry sync` is retired.
`cort measure report` includes a gate section with hook handoff counts and latency by host and harness, a recall section with SessionStart recall outcomes, the network phase each failed read stalled in, and successful-read phase timings by host and harness, and a questions section with `cort question` verb and add-outcome counts and SessionStart questions-open, shown and dropped counts by host and harness, and a forgetting section with per-host hit/use/mark-wrong/review/candidate counts from usage rows only (nonzero counters only in lean; an empty host or period still prints its one line). Its lean text also carries an advisory `ilogpipe:` grading line when an `ilogpipe` on `PATH` judges the report's aggregate summary (warning lines, tallies and latencies only, capped at 8192 bytes, 10 s bound, `CORT_MEASURE_ILOGPIPE_TIMEOUT_MS`); every ilogpipe failure leaves the text unchanged, `--json` never calls it, and hook classification and hook-gate logic are untouched (#22).

**Use the ledger in this repo; do not wait to be asked.** The product is only evidence if its own
developers lean on it, and on 2026-10-27 an agent kept a next-day plan in its harness-private memory
alone, where no other machine or harness can read it, until the user asked why.
- **Recall** with `cort memory recall "<topic>"` (add `--also "<the same words in the other
  language>"` to search Chinese and English in one read) at the start of work, after a compaction,
  and before asserting a project fact (a decision, a machine's state, what was retired). For
  `source_moved`, read the line at `source_line_now` and its section; `source_changed`,
  `source_missing`, and `conflict` are leads to re-check, not facts; when the current source
  contradicts the claim, or `conflict` shows several active entries for one key, state both
  versions and ask the user which holds instead of picking one, because the edit may be unreviewed
  or the entry may need `--replace` (user, 2026-10-31: Codex picked "the current file wins"
  4 of 4 times in the memory answer trial); when the source is missing, say the claim could
  not be re-checked rather than asserting it. The label follows the cited line only, so when
  a claim depends on its section and `source_file_changed` is true, read the section too.
  Explicit recall also merges global lessons (#20) after the project hits, labelled
  `scope: "global"` with `origin_project`, at most 5 per query; `match` still describes the
  project selection, and the wake brief's related-memory stays project-only. `--tag <name>[=<value>]`
  (repeatable, AND-ed, in layer 1 and 2 alike) filters by user tags set at record time plus the
  derived `machine=`/`source=` tags (`harness` reserved-unmatched; an unsourced entry's synthetic
  source path never matches); hits carry `tags` when non-empty, the effective parent's key as
  `parent`, a visible-`children` count when > 0, and layer-1 JSON a root-first `path` (`--keys --lean`
  stays five fields) — see `docs/memory.md` Lifecycle.
- **Record** with `cort memory record --key <key> --claim <claim>` when a decision is made or
  changed, when the user corrects a working assumption, and when a deployment changes what a machine
  runs. Cite a naturally existing line with `--source <repo file> --line <n>` when it states the
  fact; otherwise record the claim directly. Never write or commit a line just to cite it. A cited
  source must be tracked and clean at HEAD. Replace the sole active claim with `--replace`, or pass
  `--supersedes <id>` (a unique lowercase hex prefix of at least 8 characters works); repeat
  `--supersedes` for every active id to resolve a conflict, only after the user has said which
  claim holds. If record reports `memory_key_taken`, another entry for the key landed first and
  nothing was written: recall it and ask the user before superseding. Record across projects
  with `--scope global` (default `--scope project`) when the lesson transfers — shape the claim
  `Lesson: <what happened>. Evidence: <concrete number, file or observation>. Why it recurred:
  <the cause>. Rule: <the transferable imperative>.` — or lift an existing entry with
  `cort memory globalize <id> [--claim <reshaped text>]`, origin untouched; globals surface
  labelled in every project's recall and at session start. A claim discovered false is pruned
  the same turn with `cort memory mark-wrong <id> --quote '<evidence>'` (`--scope global` for a
  global), not superseded or archived; it vanishes from every recall surface at once, and
  returns only via `restore`. When you actually relied on an entry, say so with
  `cort memory use <id8>` (the token on SessionStart and wake lines is the handle; a same-day
  repeat records nothing new); an explicit recall's full-term hits record themselves, and
  being shown at SessionStart records nothing.
- A harness-private memory is for how one agent works, never the only copy of a project fact.

- Questions for the human go to `cort question add`, never into a claim or a harness-private memory; the answer keeps the human's words (`--quote`) and the decision is then recorded with `cort memory record`. See `docs/memory.md`.
- A task agreed for a later day goes to `cort remind add --on <date>`, never into a question text, a claim or a harness-private memory; a reminder is a task to do on a day, not a question (user, 2026-11-14). Closing one `--reason done` must carry the result (`--note "<result>"`, #29; moot/duplicate/superseded unchanged), and `--memory <key>` records that note as the result memory superseding the waiting entry under `<key>` (written when the memory is recorded with `--waiting-until <YYYY-MM-DD>`, marked `[waiting since <date>]` once past); without `--memory` the close lists keyword-overlap candidates instead. See `docs/memory.md`.

**Harness notes are a second, unreviewed table beside the ledger** (2026-10-27). `cort memory notes
upload` copies Claude Code's `projects/*/memory/*.md` into `harness_notes` in the same Turso database,
for projects opted in per machine with `cort memory notes opt-in`; `list`/`show` read other
machines' notes. They are never claims: nothing checks them against source. `hook-refresh` on note
edits and the interval kick run `notes upload --background` without making hooks wait; results go to
`memory-upload.log` in the memory data directory. The secret screen in
`rust/src/notes.rs` is coarse and fail-closed -- tuned on this machine's 680 real notes, where it
first dropped 605 (frontmatter `originSessionId`, `sk-` inside slugs, `auth.rs::x` paths) and now
drops one -- so read `upload --dry-run` before the first real upload on a machine. Tombstones come only
from a memory directory read to the end. `notes-uploaded.json` tracks uploads locally; if it is
missing or invalid, an upload reads this machine's rows from the shared database to recover tombstones.

## claudecat (separate repo)

**claudecat lives in its own repo ([yanggf8/claudecat](https://github.com/yanggf8/claudecat)) — do
not merge it in.** It was merged here once (`3cda23ea`, 2026-09-23) and backed out the same day:
two copies of one tool drift on the first commit to either side, the daily audit rows split
between two `CORT-AUDIT.md` files, and its symbols pollute this repo's cort index. Changes to
claudecat, its skill, and the cort-audit findings go to that repo; this repo ships `cort` and
its memory implementation. ClaudeCat may depend on `cort`; its memory implementation must not
become a second owner of the ledger.

<!-- claudecat:guardrails:begin -->
<!-- 技術決策 / Guardrails：每行一條，例如 `2D tilemap + Macroquad（禁 Python/3D）`、`插件一律裝在 Claude Code 內`。claudecat 只在此區不存在時建立，之後永不覆寫。 -->
<!-- claudecat:guardrails:end -->
