# Cort memory: cross-project (global) lessons (issue #20)

Status: draft, 2026-12-13, **revised after external review** (agy gemini-4-hydrogen-xhigh:
5 BLOCKs, 2 SHOULD groups — disposition in §17; wake coupling, multi-supersedes scope,
enabled-only counting, wrong-marking, use keying), then **re-pointed at the revised 2c spec**
(its §13.1 list; §17 records the re-point). Implements issue #20 items 1, 2, 3, 5 under
owner decision (a) (per-record scope), taken 2026-12-13. Item 4 (suggest-on-repeat in a hook)
is deferred (§8). Builds on: the shipped ledger (`rust/src/memory.rs`,
`rust/src/memory_store.rs`), phase 1a lifecycle
(`2026-11-14-memory-tiers-phase1a-design.md`, shipped; `memory_lifecycle.rs` +
`lifecycle_store.rs` + `docs/memory.md` "Lifecycle"), phase 2a cloud search
(`memory_search.rs`, shipped), and stands beside phase 2b tree/tags (draft
`2026-12-13-memory-tiers-phase2b-tree-tags-design.md`) and the parallel phase 2c draft
(`2026-12-13-memory-tiers-phase2c-strength-forgetting-design.md`, owner-elevated 2026-12-13,
**not shipped**), whose interfaces this spec adopts where they bind — use-row keying (2c §2),
wrong-marking (2c §6), whole-system review (2c §7) — scoring itself stays 2c's.

**Owner ratification (2026-12-13): D1–D6 and 2c's A1–A4 stand.** Landing order: **2c t1
(mark-wrong + `--project` plumbing) → #20 phase 1** (A1); id8 on surfacing lines decided yes
(A2, 2c §2.2.1); score display-only/unmeasured until 2c t6's real-data gate (A3); the 1200 B
global sub-cap stands (A4, §4.3/D2). D6 is resolved by A1 (§16). Process, as every phase
here: spec → external review → small delegated tasks → gate → user approval to push.

**Decision record.**

- **Option (a), per-record scope, chosen by the owner 2026-12-13.** Phase 1 is issue items
  1, 2, 3, 5. Item 4 deferred (§8).
- **`project_aliases` rejected as the vehicle** (recorded here so it is not re-proposed):
  aliases merge whole project ledgers for rename continuity (`memory_store.rs:22`,
  `cort memory alias add` old→new, read as one component by every command). Merging is the
  opposite of scoping — an aliased global would dissolve into every project ledger it touches,
  with no label and no separate cap. Globals are a *scope*, not a rename.
- **Forgetting is whole-system; reading is scope-split** (owner clarification, 2026-12-13):
  the lifecycle fold is per-entry and identical for project and global entries, and forgetting
  surfacing — `cort memory review` due ordering now, phase 2c use/strength decay and
  forgetting candidates later — is computed over the whole ledger regardless of project or
  scope. Only *read surfacing in recall* splits by scope (project hits + global hits, separate
  caps, labelled). §6 is written to that model; where today's code is still project-scoped it
  says so and names the change or the deferral.

## 0. Scope

In scope (issue items 1, 2, 3, 5):

- a **scope on records**: `cort memory record --scope global|project` (default `project`),
  stored as a pseudo-project id in the existing `project` column — no schema change (§1);
- **recall merges globals** beside project hits, labelled `global (from <origin-id8>)` —
  origin is an opaque 8-hex digest prefix, never a repo name (§9) — under a separate cap, in
  both explicit recall and SessionStart `hook-recall` (§4);
- **promotion by a deliberate verb**, `cort memory globalize <id>`, lifting an existing project
  lesson to global while preserving origin — named `globalize`, not `promote`, because
  `promote` already means 1a tier promotion (§3, and §13 contradiction 1);
- the same lifecycle fold, governance-by-id, and review surfacing for globals as for project
  entries — no second lifecycle (§5, §6);
- **whole-system due counting and surfacing in `cort memory review`** (every component plus
  globals, each entry once; score ordering stays 2c's) and an **immediate wrong-mark path**
  (`cort memory mark-wrong`, 2c §6's shape adopted; implementation home 2c t1, landing
  first per A1, §6.2) — forgetting is whole-system even where reading is scope-split (§6);
- **use-row emission keyed by the entry's own project** (`(GLOBAL_PROJECT, entry_id, day,
  kind)` for globals; the entry's stored project for project entries — never the surfacing
  project), through 2c §2.3's single `memory_store`-internal writer, so 2c consumes the
  trail unchanged (§6.5);
- the **lesson shape** convention (what happened / evidence / why it recurred / the rule),
  carried in claim text and taught in the skill and `docs/memory.md`, not in a schema (§7);
- **history note:** the first candidate to globalize once this ships is the BSR key
  `prod-slow-baseline-then-scale-1203` from project `agent-portal-tpm` (rollout, §12). Not
  executed by any ticket here.

Not in scope:

- **Item 4, suggest-on-repeat in a hook: deferred** (§8). No hook change is designed here
  beyond that paragraph.
- **No new table or column for the ledger, no migration.** The pseudo-project rides in
  `project_memory (project, id, body)` and `project_memory_lifecycle (project, id, body)`
  exactly as a project id does; the only body changes are two additive optional fields (§1.2).
  The one new table phase 1 touches is 2c's `project_memory_use`, adopted by reference for
  use-row emission (§6.5) — provisioned on write exactly as the other `CREATE_*` tables are,
  never migrated into existence on a read.
- **SessionStart total budget unchanged:** 9,500 bytes of `additionalContext` (ledger 6000 +
  reminders 800 + questions 1500 + notes 1200, `hook_recall.rs:50`). Globals are carved
  *inside* the ledger's 6000, never added on top (§4.2) — exceeding the harness's
  10,000-character cap would save the block to a file with a 2,000-character preview.
- **No scoring in phase 1.** Score computation, decay weighting and score-ordered review are
  2c's (§6.4); phase 1 pulls forward only the *counting/surfacing* of dues system-wide (§6.3),
  the wrong-mark prune (§6.2), and use-row *emission* under the keying rule (§6.5). 2b
  tree/tags are untouched.

## 1. Storage: scope is a pseudo-project in the existing column

Chosen shape: **global = one reserved project id** written into the existing `project`
column of `project_memory` and `project_memory_lifecycle`. Every mechanism keyed on
`(project, id)` — the chain unique index, checked writes, the lifecycle table, the fold —
then works for globals with no new key namespace and no per-query scope predicate.

- **The id.** `GLOBAL_PROJECT = digest("cort-memory-global-lessons-v1")`, computed by the
  existing `digest()` (`memory_store.rs:464`, SHA-256 hex) through one helper
  `global_project()`; no pinned literal to drift. Real project ids are digests of normalized
  origin URLs (`project()`, `memory_store.rs:576`), so the pseudo-id cannot collide with one
  in practice, and — the enforceable half — **alias verbs refuse any alias touching
  `GLOBAL_PROJECT`** (`alias add`/`remove` naming it on either side: `memory_alias_global`
  refusal), so the `COMPONENT` CTE can never reach it from a project seed or vice versa.
- **Not a component member.** The alias component (`COMPONENT`, `memory_store.rs:110`) seeded
  with a caller project never expands to `GLOBAL_PROJECT` (no alias rows, by the refusal
  above). Every reader that wants globals says so explicitly with a second statement bound to
  `GLOBAL_PROJECT` (§4). A reader that does not say so — including every older build — sees
  exactly today's ledger. That is the back-compat property in one sentence (§10).
- **One ledger, validated whole.** The global rows decode as their own `MemoryLedger` under
  `memory::validate` with `Scope::Whole` (their own pipeline, §4.1), so supersession,
  duplicate-id and blank-key checks run inside the global scope alone — fold independence
  (§5.2) is structural, not a predicate somebody must remember to add.

### 1.1 The rejected alternative: a scope column / body field on origin-project rows

A `scope` column, or a `scope` field in the entry body with rows still stored under their
origin `project`, was rejected on evidence, not taste. Everything that keeps the ledger
honest is keyed on `(project, id)`: the PK itself, the `project_memory_chain` unique index on
`(project, key, supersedes)` (`memory_store.rs:21`) that refuses a second first-entry for one
key, the post-write conflict check over the project ledger, `memory::validate`'s
same-key-same-ledger supersession rule (`memory.rs:204`), the lifecycle table and its fold
(`fold` takes one ledger + that project's events), and every `memory_search.rs` statement,
whose project binding is the alias component. A body-field scope would share the origin
project's key namespace (same key project+global = one chain slot, so `--replace` semantics
collide), share its lifecycle switch and review counts (a global's dues would surface in its
origin project's weekend line and nowhere else), and need a scope predicate in every SQL
fragment of the 2a screen plus every whole-ledger path — each one a place to forget it, and a
forgotten predicate is a global leaking into a project answer unlabelled. A real column is
worse: `CREATE TABLE IF NOT EXISTS` does not add columns to existing tables, so it needs an
`ALTER` migration path this codebase has never had to run, for a distinction the pseudo-project
expresses with zero DDL. The pseudo-project's cost — one extra statement per merged read — is
paid once, in one place, by code that knows it is paying it.

### 1.2 Two additive body fields: origin

`MemoryEntry` (`memory.rs:21`) gains, both `#[serde(default, skip_serializing_if = "Option::is_none")]`
following `recorded_machine`'s pattern (`memory.rs:40`):

- `origin_project: Option<String>` — the project id that recorded or globalized the entry;
- `origin_entry: Option<String>` — the source entry's full id when the entry was lifted by
  `globalize` (§3); absent for a directly-recorded global.

Absent on every existing row and every project-scope row (byte-identical serialization, the
1a/2a rule). `validate` refuses a present-but-blank `origin_project` (the blank-key class of
check, `memory.rs:179`); it does not require the origin project to still exist, to be
alias-reachable, or to be readable — origin is provenance for the reader, never a join the
reader must satisfy. Old builds ignore unknown body fields (serde's default) and keep showing
the entry wherever they already show it (§10).

## 2. Recording at global scope

```
cort memory record --key <k> --claim <c> [--source <f> --line <n>] [--scope global]
                   [--supersedes <id>]... [--replace] [--root <path>] [-f json|lean]
```

- `--scope project` restates today's behaviour exactly; an unknown `--scope` value is a usage
  error before any read (clap `value_parser`, the `HARNESS_VALUES` pattern).
- `--scope global` writes under `GLOBAL_PROJECT` through the unchanged `record_entry` path
  (`memory_store.rs:4177`) with the project argument swapped: same `--replace` /
  `--supersedes` / resolve rules, same chain-index protection, now inside the global
  namespace. **The multi-id path must carry the target project too**: today
  `record_optional_with` routes ≥2 `--supersedes` to `resolve_entry`
  (`memory_store.rs:4165`), which hardcodes `project(root)?` (`:3962` — verified in review;
  without threading, a global resolve would read and write the *caller's* ledger while
  claiming global scope). t1 threads the target project (caller's, or `GLOBAL_PROJECT`)
  into `resolve_entry` and the `cort memory resolve` verb alike; the resolution SQL's
  `COMPONENT` count check then adjudicates inside that namespace (for globals its component
  is itself alone, §1). `origin_project` is stamped with the caller's `project(root)`; a
  directly-recorded global has no `origin_entry`. The lifecycle switch is **not** consulted —
  `record` never consults it today, and globals are no different (§5.1).
- **Source citation is against the caller's checkout**, unchanged (`record_source`,
  `memory.rs:229`): the file must be tracked and clean at HEAD in the repo the command ran
  in. That file is in the *origin* repo by construction; what that means for checking it from
  elsewhere is §9.
- A global `record` whose key is already active globally without `--supersedes`/`--replace`
  refuses exactly as a project one does (`memory_key_taken` path, `record_entry:4220`), naming
  the global entry id. Scope never sharpens or softens the refusal — it only changes which
  ledger adjudicates it.

## 3. `globalize`: lifting an existing lesson, origin preserved

```
cort memory globalize <id> [--claim <text>] [--root <path>] [-f json|lean]
# <id>: full or ≥8-hex prefix; --claim: optional reshaped claim (below)
```

**Why a new verb name.** `cort memory promote <id>` already exists and means something precise
and different: the 1a tier transition short-term → long-term (`main.rs:1191` `Promote { id,
note, root, harness, lean }` — no `--from`; `lifecycle_store::Verb::Promote` → `Kind::Promote`,
allowed only from short-term states, `memory_lifecycle.rs:131`). Issue item 3's draft spelling
(`promote <key|id> --from <project>`) would collide with a shipped verb whose answer shape,
usage row and muscle memory all mean tier. Decision D3 (§15) records the alternative
(`promote --global`) and why it loses; the verb here is `globalize`.

Semantics: read the caller project's component (the same read `record_entry` and the
lifecycle verbs make), resolve `<id>` over **all** ledger entries, and act on the active entry:

- **Refusals, before any write, each naming its next step** (the house shape):
  - id names a superseded entry → `memory_entry_superseded` naming the successor, as
    `find_active` does (`lifecycle_store.rs:230`);
  - id names a hidden entry (archived/dropped on an enabled project) → refused; restore it
    first, or record fresh at global scope. A hidden lesson is not silently resurrected
    fleet-wide;
  - the entry's key already has an active global entry → `memory_key_taken`, naming the global
    id and the correcting command (`cort memory record --scope global --supersedes <gid> …`).
    `globalize` never supersedes on the author's behalf — superseding a fleet-wide lesson is
    the step a human watches (§5.2);
  - no entry resolves → today's resolution refusal, unchanged.
- **The write.** One new entry under `GLOBAL_PROJECT` through the checked-write rule (insert
  by id, read the id back — `record_entry`'s machinery): same `key`, `source`,
  `source_line`, `source_sha256`, `source_line_sha256`, `unsourced` as the origin entry, and
  the same `claim` verbatim **unless `--claim <text>` is given**, in which case the global
  copy carries the override text (trimmed, nonempty — `new_entry`'s claim rule) and the
  origin entry keeps its own claim untouched. The override is what §12's rollout uses: the
  BSR lesson is lifted in §7's shaped form without rewriting history in its home project.
  Source fields are **never revalidated against the caller's cwd**, which may not even be
  the origin checkout when the alias component spans ids. `origin_project` = the origin
  entry's stored project (its component may hold several ids; the row's own project is the
  honest one) — which needs the row's project at read time:
  `read_bodies_with` today selects `body` alone (`memory_store.rs:293`), so today nothing
  downstream can name the row's own project; t2 changes that statement to
  `SELECT project, body` and threads `(project, body)` pairs through, `merge_bodies`' dedup
  by id keeping the supplying row's project with the winning body. A component read that
  cannot name its rows' projects cannot stamp an honest origin — this is the fix, not a
  nicety. `origin_project` continues:
  `origin_entry` = the origin entry's full id, `recorded_at` = now, `recorded_machine` =
  this writer. A **new id is minted**: reusing the origin id under `GLOBAL_PROJECT` would make
  bare-id lookup across scopes ambiguous forever (§5.3), for zero benefit — `origin_entry`
  carries the trace.
- **The origin entry is untouched.** `globalize` writes nothing to the project ledger: the
  lesson now lives twice, once labelled project, once labelled global, and either can be
  superseded or archived in its own scope without touching the other (§5.2). This is also
  what keeps UC4 honest — the origin entry keeps being checked in its own checkout while the
  global copy is checked under §9.
- **Outcome:** `{"outcome": "globalized", "entry": <global entry view>, "origin": {"project":
  …, "id": …, "key": …}}`; lean one line `globalized <new-id8> from <origin-id8>`. Usage row:
  `outcome` plus the existing record fields; no claim text (§11).

## 4. Recall merges globals — scope-split reading

Two surfaces, one rule: **project selection is computed exactly as today, byte-identical when
no global matches; global hits are selected second, capped separately, and appended labelled.**
A global hit never displaces, reorders or re-scores a project hit.

### 4.1 Explicit `cort memory recall`

- **Merge point: the recall entry functions, never the shared search.** `recalled_with`
  (`memory_store.rs:2360`) is shared infrastructure: besides `recall_each` it serves
  `hook-wake`'s related-memory section (`wake.rs:3424` `run_related`), which runs against
  wake's 8 s deadline and renders hits through its own labelled lines. Merging globals inside
  `recalled_with` would leak unlabelled globals into the wake brief and spend a cold extra
  round-trip inside the tightest deadline in the product — verified in review, and the fix is
  structural: **globals merge in `recall_all_with` (single query) and in `recall_each`'s
  callers (`recall_many_with`, `recall_keys_with`), around — never inside — `recalled_with`
  and `search_with`.** The shared search stays single-scope and byte-identical; `hook-wake`
  related-memory therefore stays **project-only by design** (a brief is about this project's
  work; an agent that wants cross-project lessons runs explicit recall or reads SessionStart).
  2c §2.3 reaches the same conclusion from the writing side (that path writes no use rows
  either) — one position, stated once per spec that needs it.
- **Second search trip.** The merge computes the global selection with a second
  `search_with`-equivalent trip: the 2a selectors in `memory_search.rs` are already
  parameterised by one project binding (the `COMPONENT` seed); the global selection reuses
  `stage1`/`stage2` with `GLOBAL_PROJECT` as that binding (its component is itself alone, §1).
  Same term rules, same partial rule (`select_terms`, `memory.rs:483`), same archived screen
  — the screen's lifecycle statement binds `GLOBAL_PROJECT`'s lifecycle rows, so an archived
  or wrong (§6.2) global is excluded in SQL exactly as a hidden project entry is. The
  `cort-evals recall-sql` trip accounting grows from ≤2 to ≤2 per scope; §14/t6 specifies the
  replay groups. (Whole-ledger fallback paths — suspect screen, >100 terms — read the global
  ledger whole the same way: one extra `read_bodies(GLOBAL_PROJECT)` pipeline statement,
  merged client-side.) Each global hit carries its *own* selection's full/partial status
  (`global_match_kind` per query in the report, additive and absent when the global selection
  is empty) — 2c §2.3's use-row writer needs per-scope status, and it computes it inside the
  global selection, not from the project `match` field (below).
- **Per-query application.** `--also` queries and layer-1 `--keys` each get their own global
  selection over the same queries, exactly as project selection is per-query today. A global
  key-hit in layer 1 carries `scope: "global"` and `origin` (project id short form) so the
  compact row stays honest; `--keys --lean` keeps exactly five fields on every row — a global
  row's key field is prefixed `global:` so the scope survives lean, and `state`/`conflict`
  keep their meanings (a global's state is its global-fold state). (D2 carries the cap
  numbers; the lean shape is a position for review to attack.)
- **Selection and cap.** Global hits are capped **separately** (D2: 5 per query), and the cap
  respects each selection's own ordering instead of imposing one: a *full-term* global
  selection is capped by recorded_at desc then id desc (SessionStart's order) and then
  displayed in recall's key/id order after the project hits — the same choose-then-display
  split `recall_ledger_inner` already makes for its limit; a *partial* global selection is
  already capped at 5 inside `select_terms` (`memory.rs:530`) in partial ranking order
  (matched-count, then recorded_at, then id), and its hits keep that ranking order after the
  project hits — re-sorting partials by key would silently re-rank candidates the partial
  rule just ranked. `hits` in JSON gains per-hit `scope: "global"` +
  `origin_project` (absent on project hits — byte-identical when no global matches) and the
  recall object gains `global_omitted` only when > 0. `match`/`match_kind` describe the
  project selection exactly as today; a query matching only globals reports project `match`
  unchanged with global hits appended — saying `match: partial` because a *different scope*
  matched would rewrite a shipped field's meaning. Conflicts are computed per scope (§5.2):
  a global active under the same key as a project hit is not a `conflict` on either.
- **Source checking** for global hits runs under §9; failures degrade the label, never the read.

### 4.2 SessionStart (`hook-recall`)

The pipeline in `session_recall_with` (`memory_store.rs:947`) is one pipeline of per-statement
optional reads; globals join it the same way lifecycle did — **two more optional statements,
each dropped alone on its own SQL error**. Placement and retry behaviour follow the pipeline's
own rules, stated because every one of them has been a bug class before: the two statements
are pushed **last** (after `all_questions_step`, the lifecycle precedent at
`memory_store.rs:1006` — "last, so every earlier step keeps its position"), each named by the
index it was pushed at, never taken by position. Their bindings are literals
(`GLOBAL_PROJECT`), alias-independent, so they are sent in every attempt **including the
unaliased retry** (unlike lifecycle, whose scoped answer the retry must ignore). The
`with_globals` / `with_global_lifecycle` booleans mirror `with_questions` etc.
(`memory_store.rs:959`): a global statement that SQL-fails alone breaks the loop with the
answer kept and that read `None` (the lifecycle arm, `:1091`); when the notes step fails and
the loop retries without notes, any global statement that SQL-failed **in the same answer**
is disabled for the retry too (`:1072`–`:1085`'s pattern — a known-failed read is never sent
again to fail a second time, and never allowed to decide a second retry):

1. `SELECT body FROM project_memory WHERE project = ?` bound to `GLOBAL_PROJECT` →
   `SessionRecall.globals: Option<MemoryLedger>` (`None` = dropped/undecodable). A body that
   does not decode drops the global block alone and records `globals: "dropped"` in the usage
   row — it is **not** a `ledger_invalid`: the project ledger read fine, and SessionStart's
   integrity line exists to protect trust in *this project's* answer.
2. `SELECT body FROM project_memory_lifecycle WHERE project = ?` bound likewise → the global
   fold (§5.1), folded over the global ledger at the same `now_ns`. Dropped → globals render
   with no lifecycle labels (today's disabled behaviour), `globals_lifecycle: "dropped"`.

Rendering (`hook_recall.rs`): after the project ledger block, a globals section under its own
header —

```
global lessons (from other projects; labelled with origin):
- [<key>] <claim> (global, from <origin-id8>, <evidence>) <entry-id8>
```

`<origin-id8>` is the first 8 hex chars of the opaque origin project digest — project ids
are digests of normalized origin URLs (`memory_store.rs:576`), and no name mapping exists to
render, so the id is shown as the id (§9). It routes a reader to `cort memory status` in
that repo; it never pretends to name the repo. `<entry-id8>` — the entry's own shortest
unique id reference (`lifecycle_store::id_ref`, 2c §2.2.1) — is **decided, not optional**
(owner ruling A2; this spec's revision 2 left it open, 2c §13.1 item 3 re-pointed it): the
token rides after the evidence parenthesis and before any due suffix, survives the byte cut
(the cut tail's reserve grows by the token's length, so a cut line can never lose its id or
overflow its share), and spends **inside** the caps — 9 bytes per line (1 space + 8 chars)
against the 1200 B global sub-cap (≤36 B at the 4-entry ceiling) and, for project lines,
inside the existing 6000 B (≤180 B at 20 entries, 2c §2.2.1's count, adopted). The token is
what lets the citing agent run `cort memory use <id8>` (2c t2) — for a global line, under
`--scope global` — where it stands; §4.3's arithmetic is unchanged because the token is
inside the line the cut already measures. (The project-line and wake-line tokens land with
2c t2, ahead of this spec; t4 here renders global lines with the token from the start.)

— spending only its sub-budget (§4.3). Hidden globals (global-fold archived/dropped) are left
out of the cut before rendering, due globals sort last with the ` [<state>]` suffix, exactly
the 1a rules applied to the second fold. When the global read was dropped the section prints
nothing (the lifecycle precedent: a dropped optional read is silent at SessionStart, visible
in the usage row). A project with lifecycle off still shows globals — the global fold is
independent of the caller's switch (§5.1).

### 4.3 The sub-cap (numbers argued in D2)

Inside the ledger's existing 6000 bytes / 20 entries (`hook_recall.rs:32`): **globals get at
most 1200 bytes and at most 4 entries** (the section header spends inside the 1200), and the
project block's effective budget shrinks by exactly the global share **only on sessions where
at least one global hit will actually render**. The weekend line's reserve
(`render_session`, `hook_recall.rs:246` — reserve = line length + 1, taken from the ledger
budget only when the line prints) is charged to the **project share only**, so the four
render cases sum exactly, never over 6000:

| globals render? | weekend line? | project share | weekend reserve | global share | total |
|---|---|---|---|---|---|
| no | no | 6000 (byte-identical today) | 0 | 0 | ≤6000 |
| no | yes | 6000 − reserve | reserve | 0 | ≤6000 |
| yes | no | 4800 | 0 | 1200 | ≤6000 |
| yes | yes | 4800 − reserve | reserve | 1200 | ≤6000 |

Entry counts mirror bytes: project renders at most 16 entries when globals render (since
`render_with_budget` stops at `MAX_ENTRIES`, `hook_recall.rs:100`, the project render is
handed 20 − (globals shown) — at most shown=4, so 16 — and the global section its own
counter; with no globals, 20 as today). Reality check, stated rather than rounded up: a
§7-shaped lesson claim runs ≈250–400 bytes with key and evidence dressing, so **1200 bytes
fits roughly 2–3 whole shaped lessons (1–2 long ones), and the byte cap binds before the
4-entry cap does**; the last line may take the renderer's existing ` ...` cut. The entry cap
4 is a ceiling for short claims, not a promise of four lessons. The 1200 figure is the notes
budget's (`MAX_NOTE_BYTES`, `hook_recall.rs:36`) — precedent, not invention. The cost is
stated plainly: on a session with globals to show, a project entry that would have rendered
past byte 4800 (or past entry 16) now falls to the `... N entries left out` tail. That is
the price of UC1's passive catch, capped at 20% of the ledger budget, and it is why item 4's
hook suggestion (§8) is deferrable: SessionStart already pushes merged globals.

## 5. One fold, independent ledgers

### 5.1 The global fold is 1a's fold, under GLOBAL_PROJECT's own switch

`memory_lifecycle::fold` is per-entry and scope-blind — it takes a ledger and events and
knows no project (§6's model starts here). Globals fold over the global ledger with
`project_memory_lifecycle` rows under `GLOBAL_PROJECT`, governed by that namespace's own
`on`/`off` events: `cort memory lifecycle on --scope global` (a new flag on the existing
switch verb; `--scope` on lifecycle verbs, §5.3). Until switched on, the global view is
disabled — `state_of` returns `None`, every global renders, tier verbs refuse
`memory_lifecycle_off` naming the `--scope global` switch command. No special epoch, no
born-enabled exception: the 1a contract (off = today's behaviour) holds for the second
namespace exactly as for the first, and "switch the global namespace on" is a one-time act by
whichever session first globalizes or archives.

### 5.2 Fold independence: same key, two scopes, both shown

Supersession, `--replace`, and conflict detection are **in-scope only**, structurally: the
global ledger validates and folds alone (§1), `record_entry`'s active-same-key check reads the
ledger it is writing (§2), and recall computes conflicts per scope (§4.1). The same key active
in project and global is therefore **not a conflict** — both entries show, each labelled.
Cross-scope supersession is refused by construction: `--supersedes <id>` resolves inside the
writing scope's ledger, so naming a project id in a global `record` (or the reverse) fails
resolution and writes nothing. Correcting a stale global means recording in global scope
superseding the global entry (§6.2); a project-scope correction never silently rewrites the
fleet-wide lesson. This is the deliberate asymmetry: project facts are cheap to fix locally,
global lessons are expensive to fix because they are read everywhere.

### 5.3 Governance by id: `--scope global` is sugar over `--project` (2c §6.5, A1)

Today the verbs resolve in the caller's project only (`lifecycle_store::act_inner`:
`project(root)` at `lifecycle_store.rs:335`, `find_active` over that ledger at `:340`).
Per owner ruling A1, the namespace-binding plumbing lands first in **2c t1** as
`--project <stored-id>` (2c §6.5: binds the stored digest verbatim, never re-digests;
malformed values refused `memory_project_invalid` before any round trip). This spec's
`--scope global` is then **sugar for `--project <GLOBAL_PROJECT>`** on
`promote|archive|drop|restore|mark-wrong|use` and on `lifecycle on|off`, with 2c §6.5's
resolution order adopted verbatim: **`--project` > `--scope global` > `project(root)`**,
and `--project` together with `--scope global` refused before any network round trip
(`memory_scope_conflict` — two names for one binding; a disagreement is unanswerable).
With either flag naming the global namespace, the load path is `act_inner` over
`GLOBAL_PROJECT`'s ledger + lifecycle rows — same fold, same transition table (`allowed`,
`memory_lifecycle.rs:131`), same release guard (`--superseded-by`/`--quote` for
user-mentioning entries, `:364`), same `unchanged`/refusal shapes, one event written under
`GLOBAL_PROJECT`. Without either flag, behaviour is byte-identical to today. Id resolution
(full id or unique ≥8-hex prefix, superseded-id refusal naming the successor) is unchanged
*within* the named scope. Until #20 t1 defines the `GLOBAL_PROJECT` helper, 2c's
`commands()` prints `--project <GLOBAL_PROJECT>` for global items; once the sugar exists it
prints `--scope global` — same binding by the resolution order, so a printed command runs
under either build (2c §6.5). The `--project` mechanism itself needs nothing from this
spec and is proven on any namespace by 2c t1's test a2′; #20 t1 supplies only the name.

**Who may archive or drop a global: any session with database write access, by id.** Stated
plainly because the pseudo-project makes it tempting to invent an owner: there is none.
`origin_project` is recorded for traceability — the reader can see where the lesson came from
and `globalize`'s origin entry can be recalled — it is not an enforcement key, and no verb
checks that the caller *is* the origin project. The guardrails that exist are the ones that
exist for project entries (the release guard, the transition table), plus the fact that every
archive/drop writes an event with machine and harness stamps. Governance-by-id across scopes
is D4's alternative (auto-find by id without a flag); the flag is recommended because an
id-prefix collision across two ledgers read fleet-wide is a when, not an if, at enough
entries, and an explicit scope can never archive the wrong ledger's entry.

## 6. Forgetting and anti-accumulation (whole-system review, scope-split reading)

The owner's question behind this section: 「會不會記太多」 — will globals pile up unread and
unreviewed? The answer has four layers, in decreasing order of strength today.

### 6.1 The fold is per-entry; there is no second lifecycle

A global entry ages, expires, is archived, dropped, restored, wrong-marked (§6.2) and
tier-promoted by exactly the 1a rules (§5.1) — short-term 7 days from the namespace epoch,
forgetting-candidate 60 days after last activity (`memory_lifecycle.rs:269` `derive`),
hidden states removed from every cut. Archiving a global hides it everywhere at once (one
namespace, one fold); restoring brings it back everywhere. Nothing about a global's
*lifecycle* knows or cares which project is asking.

### 6.2 The immediate wrong-mark path (same turn, whole-system)

Superseding is the wrong tool for "this is false": it needs a replacement claim, and often
none exists yet — the agent has discovered the error, not its correction. Archiving is also
the wrong fact: archive means "no longer current", and an agent reaching for it to prune a
falsehood corrupts the history review later reads. Phase 1 therefore ships the same-turn
prune the 2c draft specifies (owner-elevated 2026-12-13), adopted here by reference so the
two specs never grow two wrong-verbs: **`cort memory mark-wrong <id> --quote '<evidence>'`
`[`--superseded-by <id>`] [`--note T`] [`--scope global`] [`--lean`]** (2c spec §6, in full:
one new lifecycle kind `wrong` and fold state `Wrong`, evidence mandatory for every entry,
allowed from every visible state and from archived/dropped, `unchanged` when already wrong,
restore is the only way back, old builds decode it inert as `Unknown`). **Implementation
home and order (owner ruling A1): the verb, fold state and SQL condition land in 2c t1,
first overall; this spec's t8 is an adopt-by-reference pointer at 2c t1 (its global case
additionally needs t1's `GLOBAL_PROJECT` helper name, §14/a16).** What #20 pins for
itself is only the scope crossing, which 2c §6.4/§6.5 already state and this spec ratifies:

- **From any project, by id.** `mark-wrong` resolves in the caller's component, or under
  `GLOBAL_PROJECT` with `--scope global` — the §5.3 flag pattern, one load path. Any
  write-capable session may wrong-mark a global; there is no origin ownership (§5.3). The
  event lands under the entry's own namespace (`GLOBAL_PROJECT` for a global), exactly like
  archive, so the prune is **whole-system at once**: excluded from SessionStart, explicit
  recall (both scopes' selections, via the fold cut and the widened SQL archived condition —
  2c §6.2's `('archive','drop','restore','wrong')` window), layer-1 `--keys`, and every
  merged surface, from the very next read in any project. There is no per-project wrongness.
- **Evidence is retained.** The `wrong` event carries the `--quote` (≤600 bytes, the
  contradicting text or the user's correcting words) or the `--superseded-by` successor,
  plus `--note`; the usage row records outcome and counts, never text (§11) — the repo
  conventions, unchanged. `review --all` shows wrong entries in its hidden section **with
  the quote** (2c §6.3), so a resurrection is decidable from the record, not from anyone's
  memory of the session that pruned it.
- **Correction links explicitly.** When the true claim is later recorded, it links to the
  wrong id: `record --supersedes <wrong-id>` in the entry's own scope, or
  `--superseded-by <wrong-id>` on a subsequent `mark-wrong` — the wrong entry then reads as
  superseded-by-correction in `review --all`, not as a bare prune. Until a correction
  exists, nothing is required: the prune stands on its quote alone. (This link was only
  implicit in the supersede path before; it is now a stated rule, and t7 teaches it.)
- **Wrong ≠ archive, in one paragraph.** Archive is a *retirement*: the entry was true, is
  no longer current, and its trail stays live for a routine restore. Wrong is a *retraction*:
  the entry was never true, evidence is mandatory even when the claim never mentions the
  user, restore remains possible but is a deliberate resurrection the answer shows as such,
  and the entry's use trail (§6.5) is kept inert — scoring skips hidden entries and no new
  rows are written for it (2c §2.3), so the trail survives as evidence of how long the false
  claim was believed, never as a reason to surface it. Conflating the two would make review
  unable to tell "old" from "false", which is the distinction a fleet-wide lesson most needs.
- **Lifecycle-off boundary, stated not hidden** (2c §6.4): like every 1a verb, `mark-wrong`
  refuses `memory_lifecycle_off` where the namespace was never switched on. For globals the
  rollout (§12) switches `GLOBAL_PROJECT` on before the first global is written, so the
  same-turn prune is available for every global from its first day; for a project entry on
  an off project, the fallback remains today's correction path (record a superseding entry).
  In-flight text already injected into a running session cannot be un-injected (2c §6.2) —
  the guarantee covers recall surfaces, and the skill says the just-wrong-marked agent acts
  on its quote, not its context.

### 6.3 Whole-system due counting in phase 1 (enumeration pulled forward; scoring stays 2c's)

Today `cort memory review` is project-scoped — said with the file:line so the change is
honest: `review_with` resolves `project(root)` and reads that component's ledger + lifecycle
(`lifecycle_store.rs:470`); the weekend line likewise counts only the session project's view
(`hook_recall.rs:308`). Review's first draft of this section merged only caller+global dues
and deferred the rest to 2c; external review (BLOCK 4b) correctly rejected that as a silent
half-measure against the owner's whole-system model. **The enumeration and counting pull
forward into phase 1; only score computation and score ordering stay 2c's** (D6 ratified
by A1, §16). **Implementation home (A1): enumeration/counting land in 2c t4; this section
is the pointer at 2c §7.1 — one computation, described once, in 2c.** The shape adopted,
for readers of this spec alone:

1. **Enumerate namespaces** (2c §7.1 step 1, revised — this spec's revision-2 enumeration
   missed two sets and 2c's review caught them): one foreground pipeline —
   `SELECT DISTINCT project FROM project_memory`, **plus** `SELECT DISTINCT project FROM
   project_memory_lifecycle` (a namespace that switched lifecycle on and holds dues but zero
   memory rows is invisible to the first statement and must still appear), **plus the
   caller's `project(root)`** (which may hold no rows in either table yet) — deduplicated,
   with `GLOBAL_PROJECT` named explicitly so an empty global namespace answers in the same
   shape, plus `project_aliases` whole. **Per-component decode isolation** (2c §7.1): each
   component's ledger decodes/validates separately; a *third* component that fails to decode
   is reported in `unreadable_components` and contributes no items but never aborts the
   review — the **caller's** component alone still aborts on decode failure, as today. This
   runs only in `cort memory review` — an explicit foreground command, like `status`/`list`
   whole reads — never in SessionStart's deadline pipeline.
2. **Group into components; fold once per component.** Aliased ids union into one component
   (the client twin of `COMPONENT`); each component folds **once** over its merged ledger +
   lifecycle rows — identical states to that component's own per-project review today, no
   second fold semantics. The global namespace folds over its own switch (§5.1).
3. **Count enabled namespaces only.** A **disabled** component contributes nothing to the
   default queue — its dues are hypothetical, the epoch never began, and a system-wide queue
   full of never-enabled projects would drown real dues; the shipped weekend line already
   enforces the same rule (`hook_recall.rs:310` filters `view.enabled`, and the tier verbs
   refuse while off — counting what-if dues from an off namespace would contradict both).
   The one exception is the **caller's own component**, which keeps today's what-if
   behaviour in `review` (epoch-override fold, `lifecycle_store.rs:475`) so no project's
   existing review habit changes under it; its off-state dues are labelled what-if, and
   disabled components' tallies appear in `counts_by_project` labelled as such (2c §7.1
   step 3). Each entry appears **once** — components partition the ids, the global namespace
   is its own partition, ids are namespace-unique by minting (§3).
4. **Merge and label.** Due items from every included component merge into the one due
   ordering (short-term-expired first, then the 1a due order pre-freeze — score ordering is
   2c's, display-only until its t6 freeze per A3, §6.4), each labelled with its
   scope/component (stored project id, short form; globals additionally `origin_project` —
   opaque digest prefix, §9). Settling commands follow 2c §6.5: bare for the caller's
   component, `--project <stored-id>` for every other component, `--scope global` (this
   spec's sugar, §5.3) or `--project <GLOBAL_PROJECT>` until it exists, for globals —
   runnable as printed. `cort memory review --scope global` still lists only globals
   (the symmetric form).
5. **Weekend line: enabled caller + enabled global only.** The SessionStart line's count is
   project dues (only when the caller's view is enabled — the shipped `hook_recall.rs:310`
   filter, unchanged) **plus** global dues (only when the global view is enabled), each entry
   once; no what-if dues from either side, and no line at all when the caller is off and the
   global namespace is off or has no dues. Its bytes still come out of the ledger's 6000 only
   when it prints, charged to the project share (§4.3's table). That the line does not count
   every project's dues is 2c §7.3's decided position, adopted here: the whole-system queue
   lives in `review`; the line prompts running it, and widening the line would put every
   project's lifecycle rows inside the deadline-bound pipeline for one line of text.

### 6.4 Growth control, and what is honestly deferred to 2c

- **Promotion is a deliberate verb.** Nothing auto-globalizes: no hook, no recall path, no
  `record` default writes a global. The only ways in are `--scope global` at record time and
  `globalize` — both typed by an agent acting on a decision (§7's shape raises the bar
  further: a lesson worth globalizing must say what happened and why).
- **Separate read caps** (§4.3) bound the *surfacing* cost of however many globals exist: 4
  entries / 1200 bytes at SessionStart, 5 hits per query in explicit recall. Accumulation
  degrades recall gracefully instead of crowding project facts out — that is what the caps
  are for.
- **Scoring and decay are 2c's; everything else about forgetting is phase 1's.** The 2c
  draft (elevated 2026-12-13) specifies the rest: decayed score computed client-side from
  use rows, forgetting *candidates* (time-due **and** score below threshold), review ordered
  by score. None of it is in phase 1, and none of phase 1 pre-empts it: the whole-system
  queue (§6.3) already enumerates, folds per component and surfaces each entry once, so 2c's
  candidacy/ordering slots into a queue whose shape exists. What remains genuinely 2c's is
  named here so the boundary is a decision, not a drift: score computation, candidate
  thresholds, score ordering in `review`, and `cort memory use`'s score display. Combined
  with §6.5, the use trail phase 1 emits is exactly what 2c's scorer reads; if #20 slips,
  2c t2 ships its writer project-only and the global arm lands with this spec's merge
  instead (2c §2.3's sequencing note, adopted). **Closed question, recorded:** how 2c keys
  use rows for globals is answered — the entry's own project *is* `GLOBAL_PROJECT`
  (2c §1/D5, owner-ratified en bloc 2026-12-13; §13.1 item 5). This spec's earlier draft
  left it to 2c; it is no longer open in either spec.
- **Residual risk, honestly stated.** Until 2c ships, a stale global is caught by the
  whole-system `cort memory review` queue (§6.3) and the same-turn `mark-wrong` (§6.2) —
  both human/agent-mediated, on a weekend line that counts only the enabled caller+global
  namespaces (§6.3 step 5). There is no automatic forgetting beyond the 1a fold's
  time-based dues until 2c's candidacy lands — the same residual risk project entries carry
  today, amplified only by readership. Mitigation in phase 1 is queue visibility, the
  deliberate-verb gate, and the §6.5 trail accumulating from day one so 2c's scorer has
  real rows to read; anyone proposing auto-decay for globals alone, ahead of 2c, is
  proposing a second decay implementation, which the repo's one-decision rule forbids.

### 6.5 Use-row emission: keyed by the entry's own project, from day one

Strengthening has a keying rule, and getting it wrong in phase 1 would preclude 2c: **a use
row is keyed by the entry's own stored project — `(GLOBAL_PROJECT, entry_id, day, kind)` for
a global, `(entry_project, entry_id, day, kind)` for a project entry — never by the project
that happened to surface it.** Keying by surfacing project re-silos a global's strength into
one row-set per reading project and makes fleet-wide aggregation a guess; keying by entry
lets a global's use aggregate from every project that surfaced it by `entry` alone (2c §2,
which owns this rule in full and is adopted here by reference — one decision, two specs
citing it). Phase 1 ships **emission only, no scoring**:

- **Who emits — the single writer inside `memory_store` (2c §2.3, owner ruling A1; revised
  2c §13.1 item 4 re-points this section at it).** One function beside `recall_report_with`
  takes the per-query selections *with their scope and full/partial status as computed inside
  each selection* (project selection from the `recall_all_with`/`recall_many_with` paths,
  global selection likewise post-merge, §4.1), applies the rules there — full-term only,
  1–5 hits per scope selection using each selection's own match kind (the project's for
  project hits, `global_match_kind` for globals), hidden/wrong excluded, `--keys` never calls
  it, duplicate ids across queries written once — and writes the surviving rows in one
  `pipeline_provisioned` of `INSERT OR IGNORE` into `project_memory_use (project, entry,
  day, kind)` (2c §1's `CREATE_USE`, provisioned by the writer; the table and threading land
  with 2c t2, ahead of this spec — #20's t3 adds only the global arm: `GLOBAL_PROJECT`
  keying and global-selection status). The writer swallows every failure and returns counts
  `{written, failed}`; `main.rs` copies the counts into the usage row (§11) and changes
  nothing else — there is **no emission code in the `main.rs` recall arm** (revision 2 of
  this spec put it there; 2c's review showed that site has already lost each hit's stored
  project and per-scope status, and the re-point removes the second implementation).
  Threading this spec relies on, all 2c t2's: search trips keep an `id → stored project` map
  beside `Searched.ledger` (built where stage rows are read; `merge_bodies`' dedup decides
  the map entry), so the writer keys by the entry's project without reconstructing it
  downstream. `kind` is `'hit'`; `day` is the UTC calendar day at write time (2c §1).
  Recall latency and success stay independent of the write (2c §2.3's pinned test).
- **Who never emits:** SessionStart `hook-recall` (shown is not use — an entry must not
  strengthen itself by being rendered every morning), `hook-wake` and everything through
  `recalled_with` (§4.1 — surfacing, not an agent's explicit recall), and `review`/`list`
  reads. Dedup is the PK's `INSERT OR IGNORE` per `(project, entry, day, kind)`: fifty
  sessions recalling one entry on one day write one row, by construction — that is the
  per-session/per-day dedup, and it needs no session tracking in phase 1.
- **Phase 1 does not ship** `cort memory use`, any reading of the table for display, or any
  score field anywhere — those are 2c's (its §2.2–2.3, §3–§4). The table's only phase-1
  readers are tests. Usage rows record `use_hits_written` / `use_hits_failed` counts (§11),
  never ids.

## 7. Lesson shape (item 5): a claim convention, not a schema

A global lesson's claim carries four labelled parts, in order:

```
Lesson: <what happened>. Evidence: <the concrete number, file or observation>. Why it recurred: <the cause that let it happen twice>. Rule: <the transferable imperative>.
```

Example, from the BSR lesson that motivates this issue (claim text as it would be globalized;
the numbers are issue #20's): *"Lesson: the integrator re-measured all 8 pages after a merge
whose branches had each measured their own parity. Evidence: 257 = 285 − 15 − 13 — the sum of
the two branches' existing numbers, zero new information. Why it recurred: BSR had already
paid for the baseline on 2026-12-03 (key `prod-slow-baseline-then-scale-1203`) and the
per-project scope hid it. Rule: before re-measuring, recall whether the baseline already
exists; compare against it and do not re-measure."*

- **Where taught:** `docs/memory.md` new subsection under "Review, record, recall", the
  `cort` skill's record paragraph (`skills/cort/SKILL.md:8`), and `cort memory record --help`
  epilog text. Three places, one wording (the learnings' shape is specified once, §7, and the
  three copies cite it — a second copy of a *decision* is the drift this repo keeps paying
  for).
- **Enforcement level: convention in phase 1** (D5). `memory::validate` refuses only blank
  keys/claims today (`memory.rs:179`) and 2b §10.2 already recorded that no bounds exist to
  be consistent with; a validator that regexes four English labels would refuse legitimate
  CJK lessons and teach agents to format-gaming rather than to carry the why. The bar is
  social-plus-structural: `globalize` is deliberate (§6.4), recall shows origin (§4), and a
  one-line rule with no evidence is visibly thin next to a shaped one. If measure data later
  shows unshaped globals accumulating, D5's validation variant is a small follow-up, not a
  redesign.

## 8. Item 4 (suggest-on-repeat in a hook): deferred, with rationale

Issue item 4 asks the hook to say, when a correction repeats, that a similar lesson exists in
another project. **Deferred; this spec designs no hook change.** Rationale: hook delivery has
been silent-by-design since 2026-10-25 — the suggestion path was removed after measured
non-uptake (409 searches in skill-bearing sessions with zero `cort` calls; stale suggestions
ignored 6 of 6; AGENTS.md: "Delivery was disabled by default … and since 2026-10-25 there is
nothing left to deliver"). A repeat-correction nudge is a suggestion on that same channel,
and re-opening it on intuition repeats the measured mistake. The passive catch already
exists once items 1–2 ship: SessionStart pushes merged globals (§4.2) and topic recall finds
them (§4.1) — UC1's moment is covered without the hook speaking. **Revisit only with measure
data and a kill criterion**: e.g. usage rows showing repeat corrections of global-shaped
lessons in ≥N sessions with no globalize/record following, and a stated threshold at which
the nudge is removed again. Until then, item 4 stays an issue paragraph, not a design.

## 9. Source checking for globals: degrade honestly, never fail

`recall_ledger_inner` checks a hit's source against the *caller's* tree (`source_bytes(root,
…)`, `memory.rs:284`, `:615`): unreadable → `source_missing` (`:630`, `:642`); readable →
`source_unchanged`/`source_moved`/`source_changed` by line/file hash (`:641`). For a global
entry the cited file lives in the origin repo, which the caller's checkout usually is not.
Phase-1 rules:

- **Origin checkout (or a checkout where the path resolves):** today's labels, unchanged. If
  the origin repo edits the cited line, a recall *in that repo* — project or global hit —
  marks `source_changed`/`source_missing` exactly as UC4 requires. The global copy carries
  the same hashes (§3), so the check is real, not vestigial.
- **Any other checkout, file absent:** evidence stays `source_missing` by today's computation
  — no new status value in phase 1 — **but** the hit carries `origin_project` (§1.2) and
  renders `global (from <origin-id8>)` (§4), so the reader can tell "missing here" from
  "missing, period" without the label lying. The claim still shows; source failure degrades
  the *label*, never drops the hit and never fails the recall (an optional-read failure
  posture, §4.2). `<origin-id8>` is opaque — the first 8 hex chars of the origin project
  digest. Project ids are SHA-256 digests of normalized origin URLs (`digest`,
  `memory_store.rs:464`; `project()`, `:576`); there is no repo-name mapping anywhere in the
  ledger to render instead, and inventing one (a names table) is out of scope. A reader who
  needs the name runs `cort memory status` in that repo, whose `project_id` is the same
  digest. UC4 holds modulo this opacity: the *label* is exact, the *origin* is an id.
- **Known false-alarm, stated:** if the same relative path exists in the caller's repo with
  different bytes, the hash comparison reports `source_changed` for a file that is not the
  cited one. Phase 1 accepts this (it is the same class as today's coincidental-path behaviour
  across aliases) and says so in `docs/memory.md`; inventing a `source_unverifiable` status —
  and teaching it to the skill, the evals and every reader — waits for evidence it misleads
  in practice (D5's second half).

## 10. Back-compat

- **Existing rows are all project scope.** `GLOBAL_PROJECT` starts empty; no migration, no
  backfill, no row rewritten. A database that has never seen a global answers every verb
  byte-identically (the §4 caps only engage when ≥1 global hit renders; the extra pipeline
  statements return zero rows).
- **Old builds** never read `GLOBAL_PROJECT` rows (every statement binds the caller's
  component) and ignore the additive body fields if they ever meet one (§1.2). A downgrade
  loses nothing stored; it loses only the reading — the 1a posture, extended.
- **Alias behaviour unchanged** for project ids; the only new refusal is touching
  `GLOBAL_PROJECT` (§1). `status` gains `global_entries: <n>` (active globals) and names the
  pseudo-id in `project_ids`? No — `project_ids` keeps meaning "this project's component";
  globals are reported in their own field so an upgrade-era `status` reader is not misled.
- **Subset reads:** the 2a subset/suspect machinery applies per scope; a suspect global row
  sends the *global* selection to the whole-ledger read, never the project selection's.

## 11. Usage rows

Counts only, never text (the house rule), following `session_usage_fields`
(`hook_recall.rs:374`):

- SessionStart: `globals` shown-count and `globals_omitted`, or `globals: "dropped"`;
  `globals_lifecycle` (`"off"` / `"dropped"` / `{due, hidden, unreadable}`), mirroring
  `lifecycle_usage`. Global hits are never folded into the project `entries` count.
- `cort memory record --scope global`: the existing record row gains `scope: "global"`
  (absent for project — never a `"project"` row change for existing consumers).
- `cort memory globalize`: `outcome: "globalized"`.
- Lifecycle verbs with `--scope global`, and `review`: the existing fields; `review` gains
  `globals_due` and `components` (namespaces enumerated, enabled counted — §6.3's shape);
  a dropped enumeration statement fails `review` as a read failure naming the statement
  kind, never a partial queue recorded as 0 (2c §7.2's rule, adopted).
- `cort memory mark-wrong`: `outcome: "marked_wrong"` (or `unchanged`), the release kind
  (`quote` vs `superseded_by` as a tag, never the text), `scope: "global"` when present.
- Explicit recall: `global_hits` (shown) and `global_omitted` when > 0; plus §6.5's
  `use_hits_written` / `use_hits_failed` counts. No query text, no claim text, no origin ids
  beyond the counts — origin is already on the hit where the caller asked to see it.
- `cort memory status`: `global_entries` (active globals) — wired in t1 with the field
  itself, not as a later add-on (§10).

## 12. Rollout

1. Landing order (A1): **2c t1 first** (mark-wrong + `--project` plumbing), then this
   spec's t1–t7 with the tree green at each step (§14; t8 is adopted from 2c t1, §6.2);
   the feature is inert until the first global write (no seed data, no backfill — the
   no-fake-data rule).
2. The owner (or a delegated session) switches the global namespace on once:
   `cort memory lifecycle on --scope global`. This is also what makes the §6.2 same-turn
   prune available for globals from their first day (mark-wrong refuses while off, §6.2).
3. **First candidate, to globalize by hand after shipping:** BSR key
   `prod-slow-baseline-then-scale-1203` (project `agent-portal-tpm`), lifted with
   `cort memory globalize <id> --claim '<§7-shaped text>'` (§3's override) if its current
   claim is one-line — the reshaping happens in the global copy, the origin entry keeps its
   own claim. (UC3's one-command path for a *fresh* correction is `record --scope global`
   directly; `globalize` without `--claim` copies verbatim.) This spec's tickets do not
   execute it; it is recorded here so the first real global is the lesson that motivated
   the feature.

## 13. Where the issue (and this brief) contradict shipped code

Settled in place above; listed here so external review can check the list is complete.

1. **Issue item 3's `promote <key|id> --from <project>` collides with a shipped verb.**
   `cort memory promote` is the 1a tier verb (`main.rs:1191`; short→long only,
   `memory_lifecycle.rs:131`). Hence `globalize` (§3, D3).
2. **UC1's "at session start under a measurement/baseline topic" describes a topic-matched
   SessionStart that does not exist.** `hook-recall` renders the newest-20/active cut with no
   query (`recall_ledger_for_hook`, `memory.rs:428`, limit 20). Topic matching lives in
   explicit recall (§4.1); SessionStart's passive catch is newest-globals under their own
   cap (§4.2). Both are specified; neither pretends to be the other.
3. **Issue item 5's shape has no validation to attach to.** `validate` checks blankness only
   (`memory.rs:179`); there is no type field on `MemoryEntry` (`memory.rs:21`) for the
   issue's "`lesson` type" alternative either. Hence convention (§7, D5) and the `--scope`
   flag the owner chose over a type.
4. **Issue item 2's "recall merges" is not a flag flip.** Explicit recall is component-scoped
   in SQL (`memory_search.rs` `active_with`/`COMPONENT`) and SessionStart's ledger statement
   binds the caller's component (`memory_store.rs:979`). Merging is new statements + a
   second selection + caps (§4), and it moves the `cort-evals recall-sql` trip accounting.
5. **`cort memory review` is not whole-system today** — it is caller-project-scoped
   (`lifecycle_store.rs:470`), and the weekend line counts only that view
   (`hook_recall.rs:308`), filtering `view.enabled` (`:310`) so an off project's what-if
   dues never count at SessionStart. The owner's whole-system forgetting model (§6) is the
   *target*; §6.3 pulls the enumeration/counting into phase 1 under the same enabled-only
   rule (caller's review what-if excepted, as shipped), and scoring remains 2c's.
6. **The lifecycle verbs cannot see globals today** — `act_inner` resolves only in
   `project(root)` (`lifecycle_store.rs:335`). "Archivable by id" needed the `--scope global`
   load path (§5.3), not just a label.
7. **The issue's workaround paragraph is still true and still the fallback:** hand-copied
   global `~/.claude/CLAUDE.md` remains per-machine and unsourced; this feature is its
   replacement, not a migration of it (no ticket imports it).
8. **`recalled_with` is shared with `hook-wake`** (`memory_store.rs:2360`; wake's
   `run_related`, `wake.rs:3424`). Any merge placed there leaks into the wake brief under
   its deadline. Hence §4.1's merge point outside it — verified in external review.
9. **The ≥2-`--supersedes` resolve path hardcodes the caller's project**
   (`resolve_entry`'s `project(root)?`, `memory_store.rs:3962`, reached from
   `record_optional_with:4165`). A `--scope global` resolve built on it would adjudicate in
   the wrong ledger. Hence §2's threading requirement in t1 — verified in external review.

## 14. Tickets

One implementer per ticket, reviewed by someone else, full gate
(`cargo fmt` both crates, clippy, `cargo test --locked --all-targets`, `cort-evals gate`)
per ticket, tree green at each step.

| ticket | what | files | depends |
|---|---|---|---|
| t1 | `GLOBAL_PROJECT` helper + alias refusal; `record --scope global` (project swap in `record_entry` path, `origin_project` stamp, `status.global_entries` §10/§11); **target project threaded into `resolve_entry` and `cort memory resolve`** (§2, contradiction 9); `MemoryEntry.origin_project/origin_entry` + validate blank-check; tests (round-trip, byte-identical project record, cross-scope supersede refused, global multi-supersede resolves in global scope) | `memory_store.rs`, `memory.rs`, `main.rs` (parser), tests | — |
| t2 | `globalize` verb: resolution, hidden/superseded/key-taken refusals, checked write under `GLOBAL_PROJECT` with verbatim source fields + origin fields, optional `--claim` override (§3), JSON/lean, usage row; **`read_bodies_with` selects `project, body`** (`memory_store.rs:293`) and threads row projects through for the honest `origin_project` stamp | `memory_store.rs`, `main.rs`, tests | t1 |
| t3 | Explicit recall merge **in `recall_all_with`/`recall_each` callers, not `recalled_with`** (§4.1, contradiction 8): second search trip (stage1/stage2 bound to `GLOBAL_PROJECT`), whole-ledger fallback, per-query + `--keys` global selection, `scope`/`origin_project`/`global_match_kind` fields, per-selection-order caps + `global_omitted`, per-scope conflicts; **global arm of 2c §2.3's single `memory_store` hit-writer (§6.5): globals keyed `(GLOBAL_PROJECT, entry, day, 'hit')`, per-scope ≤5/full-term checked inside the writer, counts returned; `CREATE_USE`/threading/project arm are 2c t2's, landed first (A1) — this ticket writes no second hit path and no `main.rs` emission code (`main` copies usage counts only)**; byte-identical-when-no-globals tests; wake-path regression test (related-memory unchanged, no global statement sent) | `memory_search.rs` (binding only), `memory_store.rs`, `memory.rs` (hit fields), tests | t1 (+2c t2 writer) |
| t4 | SessionStart merge: two optional pipeline statements pushed last with `with_globals*` retry semantics (§4.2), `SessionRecall.globals` + global fold, renderer section + sub-cap with the §4.3 arithmetic (weekend reserve on project share), dropped-read usage fields; tests incl. drop-alone, notes-retry-disables-failed-globals, weekend×globals budget cases | `memory_store.rs`, `hook_recall.rs`, `main.rs` (hook-recall), tests | t1, t3 (shared selection order) |
| t5 | Lifecycle scope sugar (§5.3): `--scope global` defined over 2c t1's `--project` plumbing (resolution order `--project` > `--scope global` > `project(root)`, both-flags `memory_scope_conflict` refusal) on `lifecycle on|off` and `promote|archive|drop|restore` — the load path itself is 2c t1's, landed first (A1); **whole-system `review` counting is adopted by reference at 2c t4 (§6.3 pointer: enumeration incl. lifecycle-only + caller namespaces, per-component decode isolation, enabled-only, `--project` commands) — no second enumeration here; this ticket's own review work is the `--scope global` filter, global labelling/`origin_project`, and the weekend line = enabled caller + enabled global dues**; usage fields (§11); tests | `lifecycle_store.rs`, `hook_recall.rs`, `main.rs` (parser/emit), tests | t1, t4 (+2c t1 plumbing, 2c t4 queue) |
| t6 | Evals: `cort-evals recall-sql` replay gains global groups (search-with-globals vs whole-with-globals equal incl. archived/wrong-global exclusion and partial ranking, trips ≤2/scope, statement kinds incl. the global statements recorded); no-merge baseline byte-identical; `cort measure` recall section notes the new fields if counts move | `evals/src/recall_sql.rs`, `memory_store.rs` (selector signatures) | t3, t5, t8 |
| t7 | Docs: `docs/memory.md` (record/scope, globalize `--claim`, recall merge + caps + opaque origin, lesson shape §7, lifecycle `--scope global`, whole-system review §6.3, mark-wrong §6.2, use keying §6.5, source-degrade §9), AGENTS.md memory/lifecycle paragraphs, skill record paragraph, help strings | `docs/memory.md`, `AGENTS.md`, `skills/cort/SKILL.md`, `main.rs` help | t2–t6, t8 |
| t8 | **Adopted, no #20 implementation ticket (A1): `mark-wrong`'s home is 2c t1** (§6.2 adopts 2c §6 wholesale: `Kind::Wrong`/`State::Wrong`, fold/`allowed`, `KNOWN_KINDS` + canonical-SQL window, mandatory-evidence verb, restore-from-wrong, `--project` plumbing §6.5). This spec depends on it landing first; its only #20-side needs are t1's `GLOBAL_PROJECT` helper (so `--scope global` sugar and 2c a2's global case can name the namespace) and t7's docs. Acceptance a16/a17 run against 2c t1's build + this spec's t1 | — (2c spec t1) | 2c t1, t1 |

Ordering (A1): **2c t1 lands first overall** (mark-wrong + `--project`), then #20 t1;
t3 before t4 (SessionStart reuses t3's ordering/cap choice); t5 after t4 (weekend line
shares the session fold) and after 2c t1/t4 for the adopted queue; t6 after t3/t5 (wrong-global
exclusion — 2c t1's fold/SQL change — is part of what the replay grades).

## 15. Acceptance cases

Each case names its ticket. "Byte-identical" means against the pre-feature answer on the same
ledger (the 1a/2a test discipline). UC-numbers are issue #20's.

| # | case | ticket |
|---|---|---|
| a1 | `record --scope global` then project recall: global absent; global-scope resolve/`--replace` act only in global ledger; chain-index duplicate refused `memory_key_taken` (UC3-mechanism) | t1 |
| a2 | `globalize` a project lesson: global copy carries key/claim/source hashes verbatim, `origin_project` = the origin row's own project (component spanning two ids stamps the supplying row's), `origin_entry` set, new id; origin entry byte-identical after; hidden origin refused; key already global refused naming the global id; with `--claim`, global copy carries the override and origin keeps its claim | t2 |
| a3 | Explicit recall topic matching only a global (UC1-explicit): project hits unchanged and first, global hit appended labelled `global (from …)`, `match` still describes project selection; same key active in both scopes shows both, no `conflict` either side | t3 |
| a4 | Explicit recall with zero global matches, and with globals existing but not matching: output byte-identical to pre-feature (a sans-global DB included) | t3 |
| a5 | Global cap: 6 full-term matching globals → 5 shown (recorded_at desc chosen, displayed key/id), `global_omitted: 1`; partial-fallback globals keep partial ranking order (matched-count, recorded_at, id) after project hits, already ≤5 by `select_terms` | t3 |
| a6 | SessionStart (UC1-passive, UC2): seeded globals render under their header within 1200 B/4 entries, project block within 4800 B/16 when globals render and full 6000/20 when none do; all four §4.3 budget cases (globals × weekend) sum ≤6000 with the reserve on the project share; a global recorded on another machine/project surfaces cross-machine (UC2) — DB-shared, scope-only difference | t4 |
| a7 | SessionStart global statement SQL-fails or a body is undecodable: global block absent, project block and all other sections byte-identical, usage row `globals: "dropped"`, no retry consumed by a global-only failure; in a notes-failure retry the failed global statement is not resent; the unaliased retry does resend globals (literal binding) and their failure there still drops only globals | t4 |
| a8 | Archived global (global fold) absent from explicit recall, SessionStart and layer-1; `recall --all` shows it labelled with its state; restore brings it back in both scopes' reads | t5 |
| a9 | `archive --scope global <id>` from a foreign project session: event under `GLOBAL_PROJECT`, origin project untouched, entry hidden fleet-wide; same id-prefix in project scope unaffected; user-mentioning global archive without `--superseded-by`/`--quote` refused (release guard) | t5 |
| a10 | `review` whole-system (§6.3): a stale due entry in a **third** (enabled) project appears once in the caller's queue, labelled with its component; due globals once each with `--scope global` commands; a **disabled** third component contributes nothing (its tally labelled what-if in `counts_by_project`); caller's own disabled component keeps today's labelled what-if section; weekend line counts **enabled caller + enabled global dues only** — an off caller with due globals still gets the line, an off global namespace contributes 0, and no what-if dues from either side appear | t5 |
| a11 | Source labels (UC4): in the origin checkout, edit the cited line → global hit `source_changed`/`source_moved` as a project hit would; delete the file → `source_missing`; in a foreign checkout with the file absent → hit still shown, `source_missing`, `origin_project` present, render says `global (from …)`; recall never errors on any of these | t3, t4 |
| a12 | Alias touching `GLOBAL_PROJECT` refused both directions; component of any real project never contains it; `status` names it only in `global_entries` | t1 |
| a13 | Replay (t6): global selections equal between search and whole-ledger selectors incl. archived-global exclusion and partial cases; trips ≤2 per scope; no-`--scope` runs byte-identical to the 2a gate baseline | t6 |
| a14 | Old-build shapes: body with `origin_*` fields read by a field-set test as today's entry; pre-feature rows serialize byte-identically (fields absent, never `null`) | t1 |
| a15 | Global multi-supersede: two active globals under one key resolved by `record --scope global` with both ids named (`--supersedes a --supersedes b`) and by `cort memory resolve --scope global` — resolves in the global ledger only; the same ids named without `--scope global` refuse (not in caller's ledger); project ledger byte-identical after | t1 |
| a16 | Wrong-marked global: `mark-wrong --scope global <gid> --quote …` from a foreign project → the very next explicit recall, `--keys`, SessionStart and merged recall **in a third project** exclude it; `recall --all` shows it labelled `wrong` with its quote; a later correction `record --scope global --supersedes <gid>` links in `review --all` | 2c t1 + t1 (t8 pointer) |
| a17 | Wrong-marked project entry: marked wrong in its own project → absent from the same session's next recall and next SessionStart-shaped read; `restore` brings it back visibly, history still showing the `wrong` event; already-wrong is `unchanged` with nothing written; off-project mark-wrong refused `memory_lifecycle_off`; `--project` + `--scope global` together refused `memory_scope_conflict` before any round trip | 2c t1 (t8 pointer) |
| a18 | Use emission & keying (§6.5): explicit full-term recall ≤5/query per scope writes `hit` rows **through 2c §2.3's single `memory_store` writer** keyed `(entry_project, entry, day, 'hit')`, global hits under `(GLOBAL_PROJECT, entry, day, 'hit')` — never the surfacing project; repeat same-day recall writes one row per entry (PK dedup); partial hits, `--keys`, SessionStart and `hook-wake` related-memory write **nothing** (wake regression: no use-table statement in its pipeline); a failing use table still returns the full recall report and the writer's counts reach the usage row with no `main.rs` emission code | t3 (global arm) + 2c t2 |
| a19 | Wake brief project-only (§4.1): `hook-wake` related-memory over a topic matching only a global still answers `none`/project hits only, sends no global statement, and its deadline behaviour is unchanged | t3 |

## 16. Calls for the user to check (open decision points)

Six calls needed the owner's ruling; **all six are ratified 2026-12-13** (D1–D5's
recommendations, D6 resolved by 2c ruling A1, sub-cap confirmed by A4 — kept below as the
recorded reasoning). Each
storage shape (§1) is presented here as the first call because the brief required the choice
to be made on evidence — but it is the owner's to overturn, and the cost of overturning is
stated.

1. **D1 — Scope storage: pseudo-project (recommended) vs scope column/body field.**
   Recommended: pseudo-project (§1.1 gives the evidence: PK, chain index, validate, fold and
   every SQL binding are keyed on `(project, id)`; a body scope shares the origin's key
   namespace and lifecycle switch and needs a predicate in every fragment). Alternative:
   scope field on origin rows. Cost: one missed predicate leaks globals unlabelled into a
   project answer, and same-key project+global collisions become `--replace`-ambiguous —
   the two failure modes this feature exists to prevent. Ratifying D1 ratifies §1–§6 as
   written.
2. **D2 — Caps: SessionStart globals 4 entries / 1200 bytes inside the 6000 (project reserve
   4800/16 only when globals render); explicit recall globals 5/query.**
   Recommended as §4.3/§4.1. Alternative: leftover-only SessionStart globals (project keeps
   the full 6000 always; globals fill what remains). Cost: on any busy ledger the leftover
   is zero and UC1's passive catch silently never fires — the cap that protects project
   facts by starving globals entirely. The reserve costs a busy session at most the tail
   entries past 4800 bytes, which is the honest price of cross-project memory at a cold
   start. Explicit-recall 5 mirrors the partial cap; raising it makes the merged answer a
   globals list with project hits attached. Reality check (review): at §7 claim lengths the
   1200-byte cap binds at ~2–3 whole lessons, before the 4-entry ceiling — §4.3 now says so;
   if the owner would rather buy three whole lessons, the honest price is 1500 bytes and a
   4500 project reserve, stated here so the trade is a number, not a surprise.
   **Ratified (A4): 1200 B stands.**
3. **D3 — Verb name: `globalize` (recommended) vs `promote --global`.**
   Recommended: `globalize` (§3). `promote` means tier short→long in shipped code, docs,
   usage rows and review output; overloading it to also mean scope-lift guarantees an agent
   eventually runs the wrong one by reflex, and the two verbs' allowed-state tables differ
   (tier-promote refuses long-term entries; globalize must accept them — a lesson worth
   lifting is usually old). Cost of `--global` on promote: one flag, one less verb to
   learn, bought with a permanent ambiguity in the verb agents type from memory.
4. **D4 — Cross-scope governance: explicit `--scope global` (recommended) vs auto-find by id.**
   Recommended: the flag (§5.3) — any write-capable session may archive/drop a global by id,
   origin recorded not enforced; the flag just says which ledger the id belongs to.
   Alternative: verbs search caller project, then global, by bare id. Cost: an 8-hex prefix
   collision across ledgers (or a full id present in both namespaces by any future change)
   archives the wrong entry fleet-wide with no signal; the flag costs four characters typed
   by an agent reading a labelled review line that already prints the command.
5. **D5 — Lesson-shape enforcement: convention (recommended) vs validation; and phase-1 source
   degrade (§9) vs a new `source_unverifiable` status.**
   Recommended: convention (§7) + today's `source_missing` with origin labelled (§9).
   Alternative A: `validate` refuses a global claim lacking the four labels — costs CJK
   lessons (labels in Chinese need a second grammar) and format-gaming, buys uniformity
   nobody has measured a need for. Alternative B: new evidence status for foreign-checkout
   globals — costs a new enum value through skill, evals and every reader, buys a cleaner
   label for a case §9 already renders honestly. Both alternatives are small follow-ups if
   phase-1 measure data (usage rows, §11) shows the need; neither blocks shipping.
6. **D6 — Sequencing of the pulled-forward forgetting work. RATIFIED by owner ruling A1
   (2026-12-13): the second alternative.** External review required whole-system due
   counting and the wrong-mark path in phase 1 rather than deferred to 2c. The owner ruled
   A1: implementation homes are 2c t1 (mark-wrong + `--project` plumbing) and 2c t4
   (whole-system counting), landing order **2c t1 → #20 phase 1**; this spec's §6.2/§6.3
   are adoption-by-reference pointers at 2c §6/§7.1 (t5 keeps the `--scope global` sugar,
   the weekend line and global labelling; t8 is a pointer row, §14). The interim state
   BLOCK 4 rejected (scope-split reading with no same-turn prune and a caller+global
   queue) never ships, because 2c t1/t4 land before #20 phase 1 — that ordering, not a
   scope cut, is what discharges BLOCK 4. Scoring, decay thresholds and score ordering
   stay 2c's (display-only until its t6 freeze, A3; §6.4).

Everything else above — the pseudo-id derivation, origin fields, refusal codes, lean shapes,
weekend-count rule, the wake project-only boundary (§4.1), the use keying rule (§6.5) — is
specified here as a position for external review to attack, in the usual way: a finding
against a position is settled by amending the position, not by leaving a choice to the
implementer.

## 17. External review disposition (agy gemini-4-hydrogen-xhigh, 2026-12-13)

Overall "after-fixes"; D1–D5 agreed. Each finding verified against code before amending:

| # | finding | disposition |
|---|---|---|
| BLOCK 1 | Merge inside `recalled_with` leaks globals into `hook-wake` (`memory_store.rs:2360`, `wake.rs:3424`) + cold round-trip in wake's deadline | **Adopted.** §4.1: merge in `recall_all_with`/`recall_each` callers only; shared search single-scope; hook-wake related-memory stays project-only by design (also 2c §2.3's position). t3 + a19. |
| BLOCK 2 | §6.3 what-if dues contradict shipped enabled-only weekend line (`hook_recall.rs:310`) and off-refusals | **Adopted.** §6.3 step 3/5: count enabled namespaces only; caller what-if survives only inside `review` (shipped behaviour, labelled); weekend = enabled caller + enabled global. a10 rewritten. |
| BLOCK 3 | ≥2 `--supersedes` bypasses scope via `resolve_entry`'s hardcoded `project(root)` (`memory_store.rs:3962`, reached `:4165`) | **Adopted (verified).** §2 threading requirement; t1; a15. |
| BLOCK 4a | No same-turn wrong path; supersede needs a claim, archive needs lifecycle on | **Adopted via 2c §6** (parallel draft, owner-elevated): §6.2 adopts `mark-wrong`/`wrong` wholesale + scope crossing, evidence retention, explicit correction link (`--supersedes <wrong-id>`), wrong≠archive paragraph. t8; a16/a17. |
| BLOCK 4b | Phase 1 merged only caller+global dues; other projects' stale entries invisible; aggregation silently deferred | **Adopted; pulled forward.** §6.3 steps 1–4 enumerate all namespaces, fold per component once each, enabled-only counting (2c §7.1 minus scoring). t5 rewritten; a10's third-project case. Score ordering explicitly remains 2c's (§6.4); sequencing of the pull-forward is D6 for owner acceptance — not a silent deferral. |
| BLOCK 4c | Missing acceptance cases | **Adopted.** a16 wrong global absent in a foreign project; a17 wrong project entry absent same-session; a10 third-project due from caller. |
| SHOULD 5 | Use keying must be `(GLOBAL_PROJECT, entry_id, day)` aggregated across surfacing projects, never surfacing project | **Adopted** (matches 2c §1–§2 exactly, incl. `kind` column and entry's-own-project rule for project entries). New §6.5: emission from explicit recall only, per-scope full-term ≤5, SessionStart/wake/`recalled_with` emit nothing, PK dedup. t3; a18. No scoring in phase 1. |
| SHOULD 6 | `--claim` override on globalize (§12.3 reshaping vs §3 verbatim); `read_bodies_with` selects body only (`memory_store.rs:293`) | **Adopted (verified).** §3: optional `--claim`; statement becomes `SELECT project, body`, row projects threaded for `origin_project`. t2; a2. |
| SHOULD 7a | Weekend reserve arithmetic vs 4800+1200; 1200B fits ~1–2 shaped lessons not 4 | **Adopted.** §4.3 four-case table (reserve on project share, totals ≤6000) + honest reality check (bytes bind at ~2–3; D2 carries the 1500B alternative). a6. |
| SHOULD 7b | Partial-sort order vs a5 | **Adopted.** §4.1: caps respect each selection's order (full-term choose-then-display; partial keeps ranking). a5 rewritten. |
| SHOULD 7c | Notes-retry must disable failed global statements | **Adopted.** §4.2: pushed last, `with_globals*` booleans, notes-retry disables same-answer failures, literal binding sent in unaliased retry. a7 rewritten. |
| SHOULD 7d | status/usage wiring missing from tickets | **Adopted.** t1 owns `status.global_entries`; §11 gains mark-wrong/use/review fields with ticket homes in t3/t5/t8. |
| SHOULD 7e | §9 must state origin renders opaque 8-hex, not a repo name | **Adopted.** §9 + §4.2: digest-prefix rendering, no name mapping exists; UC4 holds modulo opacity. |

Rebutted: none. One framing note: BLOCK 4's wrong-mark and whole-system counting are
implemented here *by adoption* of the parallel 2c draft's designs (§6/§7 there), not
re-specified — if the 2c draft's review changes those shapes, this spec's §6.2/§6.3/§6.5
must be re-pointed in the same change, or the two specs will describe two verbs. D6 is that
sequencing risk, made explicit for the owner.

**Revision 3 (2026-12-13, re-point at revised 2c spec §13.1; owner ratified D1–D6 + A1–A4).**
Landing order 2c t1 → #20 phase 1 (A1). Applied, section by section: §5.3 `--scope global`
redefined as sugar over 2c §6.5 `--project` (resolution order + both-flags refusal adopted,
D4 rationale kept); §4.2 global lines carry `<entry-id8>` decided (A2; 9 B/line inside the
1200 B sub-cap, rides the byte cut — no "optional" wording remains there); §6.5/§4.1 hit
emission adopts 2c §2.3's single `memory_store`-internal writer (threaded `(project, body)`,
per-scope ≤5 checked inside it, counts returned, no `main.rs` emission code — t3/a18
re-pointed); §6.2/§6.3 pointers updated to homes 2c t1/t4 (enumeration now incl.
lifecycle-only + caller namespaces, per-component decode isolation; caller+global weekend
line stands per 2c §7.3); §6.4's keying question closed (entry's own project =
`GLOBAL_PROJECT`, 2c §1/D5 ratified); tickets t3/t5 rewritten, t8 now an adopt-by-reference
pointer row (implementation count 8 → 7, pointer retained for a16/a17 traceability); D6
marked ratified-by-A1, D2's cap confirmed by A4. Everything not listed here is unchanged
from revision 2.
