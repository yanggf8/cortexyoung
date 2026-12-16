# Memory tiers phase 2c: use, strength and forgetting (issue #11)

Status: draft, 2026-12-13; revised the same day after external review (5 BLOCK, 3 SHOULD on
revision 1) and owner rulings A1–A3 recorded below and in §0. **Amended 2026-12-15: owner
ruling A4 reverses D4 — strength now ranks explicit recall (§4.2, §4.3, §14 D4); the freeze
gate (#25) still governs constant values only. Amended 2026-12-16 (A5 below): long-quiet-expired
visibility degrade — SessionStart stops pushing, explicit recall demotes and marks, wake marks.**
Implements phase 2c of
`2026-11-15-memory-tiers-phase2-design.md` (its §"2c: use and strength (sketch)", which this spec
supersedes by reference) under the owner directive of 2026-12-13 below, on top of phase 1a
(`2026-11-14-memory-tiers-phase1a-design.md`, shipped), phase 2a cloud search (shipped),
phase 2b tree/tags (draft `2026-12-13-memory-tiers-phase2b-tree-tags-design.md`, not shipped) and
issue #20 global lessons (draft `2026-12-13-memory-global-lessons-design.md`, not shipped; its
ticket t8 — all-projects review aggregation — lands here, §7). Parent spec:
`2026-11-14-memory-tiers-design.md` (decisions U1–U5 stand; 2c is where U1 is finally built).
Process, as every phase here: spec → external review → small delegated tasks → gate → user
approval to push. The calls this spec makes that the sketch left open are listed under **Calls for
the user to check** (§14); five of them need the owner's ruling before implementation starts.

**Owner directive (2026-12-13), the reason 2c is now first-class rather than a deferred sketch:**

> 「自動遺忘/衰減沒有 這很嚴重。遺忘和記憶一樣重要，且是一體二面。當一筆記憶被引用多次、且確實
> 有用，我們要加強它，如生態網路系統。錯的一定要馬上標記，不再進去（recall）。」

The design metaphor is the owner's: memories form an ecology. Use strengthens (a trail worn
deeper), disuse decays, a wrong entry is pruned at once, and links (2b's parent/tags) channel
evidence between entries. Forgetting is also whole-system scoped (owner, same day): decay and
review candidates are computed over the whole ledger across projects and scopes, each entry once;
per-scope splitting applies only to recall surfacing. Everything below is that directive made
mechanical — with one discipline the directive does not waive: every number in §4 is a
**placeholder marked unmeasured** until the measurement ticket (§10) replaces it, per the repo
rule that a time budget (here: a decay constant) is measured before it is written down.

**Owner rulings on the revision-1 review (2026-12-13), adopted throughout:**
- **A1 — landing order and ownership.** The `mark-wrong` implementation home is 2c t1 here;
  whole-system counting's home is 2c t4 here. Landing order: **2c t1 first**, then #20 phase 1,
  whose t5 counting and t8 deferral become adopt-by-reference re-points at this spec's t1/t4
  shapes (§13.1 lists them for #20's rev3). The single hit-write site is inside `memory_store`
  (§2.3); #20's emission adopts it, no second implementation.
- **A2 — id8 on surfacing lines.** SessionStart ledger lines and wake related-memory lines print
  each entry's id8, so the citing agent can run `cort memory use <id8>` where it stands (§2.2).
  Byte cost is counted against the existing caps there.
- **A3 — no threshold before data.** Candidacy stays **time-due-only** (plus the constant-free
  last-activity veto, §5.1) until post-t2 *real* hit+use data feeds t6; until the freeze,
  strength is display-only in `review`/`list` with `score_basis=unmeasured`, JSON and
  `--lean` headers alike (§4.2, §10; explicit-recall ranking joined it under A4 below, without
  touching candidacy). No ticket enforces θ=0.25 — or any θ — before t6's data exists.
- **A4 — D4 reversed: strength ranks explicit recall (2026-12-15).** Owner directive:
  「make strength scores affect recall ranking」. Explicit layer-2 `cort memory recall`
  (project group and global group separately, `--also` queries included) now orders by
  strength **below** the term-match keys, exactly as pinned in §4.2 — on the current
  unmeasured placeholder constants, by owner decision. SessionStart, wake related-memory,
  layer-1 `--keys` and `list` ordering are unchanged and read no scores for ordering. The
  freeze gate (#25) still governs the constant **values** (and θ in candidacy); it does not
  re-litigate ranking's existence, and `score_basis=unmeasured` stays on every displayed
  score until the freeze.
- **A5 — long-quiet-expired visibility degrade (2026-12-16), owner-approved after #31.** An
  entry whose fold state is `short_term_expired` and whose `last_activity` (§5.1: record,
  promote/restore, hit/use trail) is the whole shipped window `W` old is *long-quiet expired*:
  SessionStart leaves it out of the pushed shown set (before the cut, never counted omitted,
  trail read as one more optional pipeline statement per scope, fail-open when dropped),
  explicit layer-2 recall demotes it below fresh hits within its tier and marks it
  `stale: true` in JSON only, wake related-memory lines mark it ` [stale]` without
  excluding or demoting it, and layer-1 `--keys` (JSON and `--lean` alike) is unchanged
  and unmarked. Visibility only: no fold state,
  score, candidacy or auto-archive change, and SessionStart still writes no use rows.

## 0. Scope

In scope:

- **use rows** (§2): who writes them, of what kind, in what table, with what dedup — the parent
  spec's U1 decision (b)+(c)+(d), finally implemented, with the shown/cited distinction of §2.2
  and the A2 id8 printing that makes the cited channel reachable (§2.2);
- **`--project <id>` on the lifecycle verbs** (§6.5): an explicit namespace binding so review's
  whole-system settling commands are runnable on third projects — the load path #20 §5.3's
  `--scope global` later adopts as sugar;
- a **decayed strength score** (§4) computed client-side from use rows — display-only in
  `review`/`list` until the §10 freeze (A3), thereafter review ordering and forgetting
  candidacy; and since A4 (2026-12-15) it also orders **explicit** recall below the
  term-match keys (§4.2) — never SessionStart, wake or layer-1 ordering;
- **decay and forgetting candidates** (§5): time-due entries (vetoed by fresh activity) appear
  once in a whole-system `cort memory review` queue, labelled with score and last use; the
  score<θ condition joins candidacy only at the freeze; never auto-deleted;
- **immediate wrong-marking** (§6): a same-turn verb that prunes a wrong entry from every recall
  surface at once, with its evidence kept, distinct from archive;
- **whole-system review** (§7): the queue computed over every project component plus the global
  namespace in one foreground pass, each entry once — discharging #20's deferred t8;
- usage rows, evals hooks and docs (§9, §11, §12).

Not in scope:

- **No SessionStart / wake / layer-1 ranking change.** SessionStart keeps 1a's order (due
  last, then newest), wake related-memory and `--keys` keep theirs, and no score is read in
  the hook pipeline. Explicit layer-2 recall ordering **did** change under A4 (2026-12-15,
  reversing D4) — §4.2 pins it and §4.3 records why the reversal is accepted with the loop
  bounded.
- **No strength propagation along 2b links** (D3). The tree carries parent/child only (the user's
  2026-11-14 decision, restated in 2b §0); a child's use does not credit its parent, and tag-mates
  share nothing. 2c does not pre-empt 2b either: 2b has not shipped, and nothing here needs it
  (contradiction 6, §13).
- **No transcript scanning for "cited".** Whether an answer actually relied on an entry is not
  detectable by cort today and 2c does not make it detectable (§2.2). The cited signal is the
  agent's own `cort memory use <id>`.
- **No auto-forgetting.** No timer archives anything. Forgetting stays review-mediated (§5.3),
  as 1a shipped it; 2c only makes the queue score-aware and system-wide.
- **No change to SessionStart's read pipeline or budgets.** `hook-recall` neither reads the use
  table nor writes to it (§2.3, §5.1). Its weekend line stays caller-project + global (§7.3);
  widening it is a SessionStart-reads-everything change nobody has measured a need for.
  *(Amended 2026-12-16, A5: the pipeline gained the two optional trail reads the degrade
  needs — budgets, ordering and the no-write rule unchanged.)*
- **Anchors (1b) untouched.** 1b has not shipped (contradiction 5); until it does there is no
  anchor state to exempt. §5.2 states the one-line hook 1b will add.

## 1. Storage: the sketch's own table, plus one kind column

The sketch already decided the storage question, and the deciding argument has not changed:

> Rows go into their own table, `project_memory_use (project, entry, day)`, with
> `PRIMARY KEY (project, entry, day)`, the UTC date, and `INSERT OR IGNORE`. … they stay out of
> the lifecycle table that SessionStart and recall read whole. (phase-2 spec, §2c)

Putting use rows in `project_memory_lifecycle` as a seventh event kind was checked against the
code and rejected on the sketch's own evidence: the 2a search trip returns **every** lifecycle
row of the component (`memory_search::lifecycle_rows`, `memory_search.rs:371`) and SessionStart
reads them whole (`memory_store.rs:1012`), so an append-mostly, per-day-per-entry event stream
would tax every recall and every session start for a fact only `review`/`list` consume. A use
row is also shaped differently from a lifecycle event in kind: it carries no transition, no
history worth folding, and its identity is `(entry, day, kind)`, not a minted event id. Events
are the schema for *decisions about an entry* (1a/2b); use rows are *observations of use*, and
the fold stays decision-only.

- **Table.** `CREATE_USE`: `CREATE TABLE IF NOT EXISTS project_memory_use (project TEXT NOT NULL,
  entry TEXT NOT NULL, day TEXT NOT NULL, kind TEXT NOT NULL, PRIMARY KEY (project, entry, day,
  kind))`, joining the `CREATE_*` list (`memory_store.rs:20-29`) and provisioned exactly as the
  others (`execute_provisioned` / `pipeline_provisioned`, `memory_store.rs:62-92`): a fresh
  database gains the table on first write; readers that meet it missing get an SQL error and
  degrade (§3), never a failed recall.
- **The `kind` column is 2c's one addition to the sketch's shape**, because the sketch's single
  undifferentiated row cannot express §2.2. Kinds: `hit` and `use` (§2.1). Any other kind value
  in a row is skipped and counted unreadable by the score reader, the way the fold counts
  undecodable lifecycle rows — a newer build's kind must not break an older build's review.
- **`day`** is the UTC calendar day (`YYYY-MM-DD`) of the write, from the writer's clock at
  write time. Day granularity is U1(c)'s: it is what caps volume (§2.4) and what the score's
  age arithmetic uses (§4.1). Sub-day precision would buy nothing the decay cannot see.
- **`project` is the entry's own stored project** — the namespace the entry lives in: for a
  project entry, the project column of its ledger row (an alias sibling of the caller's project,
  when the component spans ids, is still its own row's project); for a global entry,
  `GLOBAL_PROJECT` (#20 §1). It is **not** the surfacing project (D5). Two consequences, both
  wanted: aggregation is by `entry` alone, so a global's use gathers from every project that
  surfaced it (#20 §6.4 leaves exactly this question to 2c, and this is the answer); and
  `INSERT OR IGNORE` dedups fleet-wide per (entry, day, kind), so fifty sessions recalling the
  same entry on one day write one row — including from an alias sibling project, whose rows
  carry the same entry under the entry's own stored project (§2.3's threaded map), never a
  second row under the sibling's id.
- **No machine, harness or session column.** The sketch's shape has none, and per-session
  provenance is exactly what the dedup throws away on purpose. The audit trail for *who* recalled
  what lives where it already lives — local `usage.db` (§9) — not in a shared table every machine
  accumulates rows in. The cost is stated: a use row cannot say which machine's agent claimed
  the use. §2.2's anti-gaming argument does not need it.

## 2. Use rows: three channels, one that writes nothing

U1 as decided 2026-11-14: "(b) a recall whose full-term match returns ≤ 5 entries writes one use
row per entry per day, best effort after the answer is printed; (c) rows keyed (project, entry,
day) with INSERT OR IGNORE; (d) cort memory use <id> for the rest." 2c builds exactly that, with
the owner's shown-vs-cited requirement sharpening (b) into two kinds.

### 2.1 The kinds

| kind | written by | when | what it asserts |
|---|---|---|---|
| `hit` | CLI `cort memory recall`, automatically | the query's full-term selection returned this entry (§2.3) | "an agent asked a question this entry fully answered" |
| `use` | `cort memory use <id>`, by the agent | the agent says it relied on the entry (§2.2) | "this entry was cited/applied in real work" |
| — (no row) | SessionStart `hook-recall` | the entry was rendered into `additionalContext` | **nothing. Shown is not a kind.** |

- **`hit` requires a full-term match.** Partial-fallback hits (§4.2 of the 2a spec — "candidates
  to read, not an answer") write nothing: a partial hit is the recall saying "maybe", and
  strengthening on "maybe" is how trails get worn into wrong places. This is U1(b)'s "full-term
  match returns ≤ 5" read literally, and it also bounds the write set (§2.4).
- **`hit` is not `use`.** An agent can recall, read, and discard an entry as inapplicable; the
  row records the asking, not the reliance. The score weights them differently (§4.1), and the
  `use` verb exists precisely for the reliance claim the automatic path cannot make.
- **SessionStart surfacing writes no row of any kind** (D2, §2.2). This is the loop-breaker the
  owner's ecology needs: an entry cannot strengthen itself merely by being shown at every cold
  start. The parent spec said it in one sentence — "Session-start display alone is never use"
  (parent spec, "Activity and use") — and 2c is where it becomes load-bearing, because now there
  is a score for the loop to feed.

### 2.2 Shown vs cited: what is recordable today, without mind-reading

Cort sits at two places where an entry reaches an agent, and can tell exactly three things
without guessing at the agent's mind:

1. **SessionStart showed it.** `hook-recall` knows precisely which entries it rendered (the cut
   is in `recall_ledger_inner`'s limit, `memory.rs:594-608`, and the renderer's shown count,
   `hook_recall.rs:96-154`). It cannot know whether the model read, believed or used any of
   them — the injected text is gone into the session, and no channel reports back. What it
   *can* do, per owner decision A2, is print each shown entry's id8 on its line (§2.2.1), so
   the session that later cites the entry can name it without an extra recall round trip.
2. **Explicit recall returned it.** The CLI knows the selection it printed. It cannot know
   whether the agent then relied on the hit — recall's answer is one tool result among many,
   and the agent may discard it after reading.
3. **The agent asserted reliance.** Only the agent knows it cited an entry in its answer or acted
   on it, and the only recording of that assertion available to cort is the agent running
   `cort memory use <id>` — U1(d), which does not exist yet (contradiction 1). Revision 1 left
   this channel unreachable from the two places citations actually happen: neither SessionStart
   lines (`hook_recall.rs:128-133`, the `\n- [<key>] <claim> (<evidence>)` head) nor the wake
   brief's related-memory lines (`wake.rs:3447-3452`, `- <key>: <claim> (<evidence>)`) print
   entry ids today, so an agent acting on a shown entry would have to spend an extra recall
   just to learn the id — the voluntary verb would die and `w_use` would be fiction. Owner
   decision **A2** closes this (§2.2.1); the review's alternative (accept the dead channel)
   was rejected by the owner, and rightly: a cited channel nobody can reach is worse than none,
   because it invites pretending the signal exists.

So the strength signal is, honestly, two self-reports of different strength and one silence:

- **`use` rows are the cited channel.** The skill instructs the agent to run `cort memory use
  <id>` when it relied on an entry in its answer or action (§12). It is voluntary and therefore
  under-recorded — agents forget, and §9's usage counts will show how often — but every row
  present is a true assertion, machine-stamped in `usage.db` like every other verb.
- **`hit` rows are the asked channel.** Automatic, complete for full-term recalls, and weaker
  evidence: the entry answered a question someone actually posed, which SessionStart surfacing
  (nobody posed anything) does not.
- **Silence is the shown channel's whole contribution.** A surfaced-but-never-hit, never-used
  entry accumulates no rows, gets no score, and its last activity does not move (§5.1) — it
  decays on schedule while being shown every morning. That is the acceptance case a7 (§11), and
  it is true *by construction*, not by a weight somebody tuned: there is no row to weight.

**The rejected alternative — recording `shown` rows at weight 0 — is D2**, and the reason it
loses is not that it is wrong but that it buys a fact the system can already recompute. The
SessionStart shown set is deterministic given a ledger snapshot (due-last, then `recorded_at`
desc, then id — `memory.rs:598-603` — cut at the renderer's 20/6000). The measurement ticket
(§10) recomputes exposure from snapshots when it needs it; it does not need a second
append-only stream, written from inside a 12-second-deadline read-only hook (§2.3), to tell it
what the ledger already says. If measure data later shows exposure itself is the interesting
signal, a `shown` kind is an additive column value, not a redesign.

**Transcript scanning is rejected outright in 2c.** Detecting "cited in answer" by reading the
session transcript after the fact (the way `hook-remind`'s stale-note nudge reads transcript
size, locally) would put a text-matching judgment about the model's own output into the strength
signal — a second, fuzzy copy of a decision §2.2(3) says only the agent can make, with
false positives that strengthen entries an answer merely mentioned to refute. It also costs a
hook-side read that has to argue for itself against measured delivery (AGENTS.md, hook-silence
rule). The `use` verb is the honest version of the same signal.

### 2.2.1 A2: id8 on the surfacing lines (exact changes, byte arithmetic)

Two renderers change; nothing else about either surface changes (order, caps, cuts all stand).

- **SessionStart ledger lines** (`hook_recall.rs:128-133`, inside `render_with_budget`): the head
  becomes `- [<key>] <claim> (<evidence>) <id8>` — the token appended after the evidence
  parenthesis, before the due suffix — where `<id8>` is the entry's id reference in
  `lifecycle_store::id_ref`'s sense (`lifecycle_store.rs:588-605`: shortest unique prefix ≥8,
  else the full id; for the hex ids cort mints, exactly 8 chars). The token rides with the due
  suffix through the byte cut (`hook_recall.rs:134-148`): a cut line keeps `<id8>` (and any
  `[<state>]` suffix) after its ` ...`, and the cut tail's reserve grows by the token's length,
  so a cut line can never lose its id or overflow `body_limit`. **Cost:** 1 space + 8 chars =
  9 bytes per rendered line; at the ledger cap of 20 entries (`MAX_ENTRIES`,
  `hook_recall.rs:32`) the worst case is 20 × 9 = **180 bytes inside the existing 6000-byte
  ledger budget** (`MAX_BYTES`, `:33` — the token spends from the same cut, never on top of
  it). Honest consequence, stated: on a ledger right at the byte boundary, ≤180 bytes of claim
  text that rendered today now falls to the `... N entries left out` tail or a ` ...` cut.
  No entry is displaced by the token alone in the entry-count dimension (still 20), and the
  weekend-line reserve arithmetic (`hook_recall.rs:246-248`) is untouched because the token is
  inside the line the cut already measures.
- **Wake related-memory lines** (`wake.rs:3446-3473`, `run_related`): the line becomes
  `- <key>: <claim> (<evidence>) <id8>`, same token rule. **Cost:** 9 bytes × at most 5 shown
  hits (`MAX_RELATED_HITS`, `wake.rs:97`) = **45 bytes inside the existing 1200-byte section
  cap** (`MAX_RELATED_BYTES`, `:98`). The claim is already cut to 120 bytes
  (`RELATED_CLAIM_BYTES`, `:100`), and the cap check is per line after formatting, so the token
  can only cost the tail hit its slot near the cap — stated, not hidden. The first-hit-alone
  cut path (`wake.rs:3461-3469`) cuts the *claim* portion and preserves the ` <id8>` suffix
  (its `avail` computation reserves the token first), so the single most important hit never
  loses its id to its own claim's length.
- **Tests (t2):** a seeded SessionStart render shows `<id8>` on every line incl. a
  byte-cut line (token intact, total ≤6000); a wake brief shows `<id8>` on every related line
  incl. the first-hit-alone cut (section ≤1200); a non-hex imported id prints its full id via
  the `id_ref` fallback. Byte-identical-when-empty still holds: a ledger with no hits renders
  nothing, token or not.
- **#20 interplay:** #20 §4.2's globals section at SessionStart renders through this same
  ledger block family; when #20 lands, its global lines carry id8 by this section's rule (the
  global namespace's ids resolve under `--scope global` for `use`, §2.3). #20's draft calls
  id8 optional there; A2 makes it decided — listed in §13.1's re-point list for #20 rev3.

### 2.3 Who writes, and when

- **`hit` rows: written inside `memory_store`, best effort, at the one site that still knows
  each hit's stored project and per-scope selection.** (Revision 1 put this write in the
  `main.rs` Recall arm (`main.rs:4511-4556`) over the finished JSON report; review showed that
  site has already lost both facts it needs — the search trip's `(project, body)` rows are
  reduced to bodies by `stage_bodies` (`memory_store.rs:3037-3045`, which reads only column 1),
  `Searched.ledger` is a bodies-only `MemoryLedger` (`memory_store.rs:2637-2648`), and merged
  reports flatten per-query selections into id lists. A write keyed by the *entry's* project
  (§1/D5) and gated per scope (§2.3 below) cannot be reconstructed downstream.) So:
  - **Threading (t2):** the search trip keeps, beside `Searched.ledger`, an `id → stored
    project` map built where the stage rows are read (column 0 is already selected,
    `memory_search.rs:236`); the whole-ledger paths build the same map from their
    `(project, body)` rows (`memory_store.rs:3283` already selects both). `merge_bodies`'
    dedup rule decides the map entry when one id stands under two alias projects (the row
    `merge_bodies` keeps wins — one owner for that decision, reused, not restated).
  - **The writer:** one function in `memory_store` (next to `recall_report_with`,
    `memory_store.rs:2262`) takes the per-query selections *with their scope and full/partial
    status as computed inside each selection* (project selection from `recall_all_with`/
    `recall_many_with` paths, global selection likewise post-#20), applies §2.3's rules there
    (≤5 full-term per scope, hidden excluded, `--keys` never calls it), and writes the surviving
    rows in one `pipeline_provisioned` of ≤ 5 `INSERT OR IGNORE` statements — one trip. It
    swallows every failure and returns counts `{written, failed}`; `recall_report_with`'s
    caller in `main.rs` copies the counts into the usage row (§9) and changes nothing else.
    The observable contract is U1(b)'s: recall latency and success are independent of the use
    write, pinned by a test whose use table refuses writes while the full report still returns.
    This function is the **single implementation site** (owner ruling A1): #20 §6.5's emission
    adopts it (§13.1), and no other caller — wake's `recalled_with` included — writes hits.
  - Rules, all evaluated on the final report, per query (positional and each `--also`):
    full-term selection only (`match_kind` absent/"all" for that query); 1–5 hits for that
    query (0 writes nothing; >5 writes nothing for that query — U1(b)'s bound, and the
    broad-query case where "hit" would mean almost nothing); hidden hits excluded (an
    `--all` recall that surfaces an archived entry must not strengthen it out of the archive's
    lesson — and a `wrong` entry must never gain strength, §6); `--keys` writes nothing at all
    (layer 1 returns keys without claims — a scan, not an answer; the content recall it names
    as `next` is the `hit` opportunity); duplicate ids across queries write once.
  - **Global hits (post-#20).** When #20's merge is in, hits carry their scope (§4.1 of that
    spec). The ≤5/full-term rule applies per scope selection: project full-term hits write
    under their entries' projects, global hits write under `GLOBAL_PROJECT` — with the global
    selection's own full-term/partial status (computed inside the global selection, not the
    project `match` field #20 keeps describing the project side). A query matching only
    partial project hits and full global hits writes the global ones. This is the one place 2c
    consumes #20's output shape; if #20 slips, the ticket ships project-only and the global
    arm lands with it.
  - **Nothing else writes `hit` rows.** `recalled_with` (`memory_store.rs:2360`) is shared with
    the wake brief's related-memory section — surfacing again, not an agent's explicit recall —
    so it writes nothing, by the same argument as SessionStart. `hook-recall` and `hook-wake`
    write nothing (read-only pipelines under deadline and watchdog; a write there would also
    need the table provisioned on a path whose contract is "never writes", §0).
- **`cort memory use <id>`**: resolves the id in the caller's component (full id or unique ≥8-hex
  prefix, 1a's rule), refuses a superseded id with `memory_entry_superseded` naming the successor
  (strengthening the successor silently would credit an entry the agent did not cite), refuses a
  hidden entry (archived/dropped/wrong — restore or un-wrong first; a pruned entry must not be
  able to buy its way back with use rows), and writes today's `(entry's project, entry, day,
  'use')` row. Unlike `hit`, this verb's write **is** its purpose, so failures are reported
  normally (checked-write rule for a lost response, as every write verb), outcome `used`, lean
  `used <id>` plus the entry's current score inputs when readable (§9). Repeat calls on one day
  are `INSERT OR IGNORE` no-ops indistinguishable in storage — still outcome `used`, with the
  answer's `already` field true when the row stood (the switch's `unchanged` honesty, without
  pretending the assertion wasn't made). Lifecycle on/off is irrelevant to the write (§1): use
  collection is not a lifecycle decision, and a project that enables lifecycle later inherits
  the trail it actually got. Namespace binding follows §6.5 (`--project <id>` from t1;
  `--scope global` as #20's sugar once it lands) — on `use` exactly as on `mark-wrong` — and
  the row lands under the entry's own namespace (§1).
- **Provisioning.** Both writers provision the table via `execute_provisioned` /
  `pipeline_provisioned` (§1), so no migration step exists to forget. A database that has never
  seen a use write answers every reader as "no use, ever" (§3) — the correct reading, not an
  error.

### 2.4 Volume

Bounded by construction, and the bound is U1(c)'s argument made exact: per entry, per UTC day,
per kind at most one row ever exists (the PK), and the project component of the PK is the
entry's own, so the fleet shares the bound rather than multiplying it. The ceiling is therefore
`entries × days × 2 kinds` — for a 250-entry ledger hit daily in both channels, 250 × 365 × 2 =
182,500 rows after one year and 250 × 3650 × 2 = **1,825,000 rows after a decade** (revision 1
mislabelled the one-year figure as the decade's; corrected here). In practice governed by how
often entries are actually hit, which is sparse — but §7.2's rows-read reporting exists because
the ceiling, not the hope, is the design input. Writes are
further capped at 5 per query (`hit`) and 1 per verb call (`use`). The corresponding read cost
is §7.2's concern, measured there rather than assumed here.

## 3. Reading use rows: one pure owner, three degradation postures

All strength arithmetic lives in **one new pure module, `rust/src/memory_strength.rs`** — the
`memory_lifecycle.rs` pattern (pure fold logic, no storage) applied to score logic. No other
file computes a score; SQL never computes one (§7.1). The module's inputs are decoded use rows
`(entry, day, kind)` and the clock; its outputs are per-entry `{score, last_used_day, last_hit_day,
last_use_day}` and the candidacy predicate of §5.2. Decoding is strict the way the lifecycle
decode is: a row whose day does not parse as a date, or whose kind is not `hit`/`use`, is skipped
and counted unreadable; duplicative rows (same entry/day/kind twice — impossible under the PK,
possible in a hand-built fixture) collapse before scoring, so the function is total over any
input slice.

Who reads, and what a missing/unreadable use table means in each place — three postures, chosen
per reader, stated once here:

| reader | use read is | on SQL error / missing table |
|---|---|---|
| `cort memory review` (whole-system, §7) | required for the queue's candidacy and ordering | the whole-system read fails as a read failure (review is an explicit foreground command; §7.2's pipeline provisions then reads, so this is a genuine outage, not a fresh database) |
| `cort memory list` (§12/t5) | the score columns | score fields absent, listed as `use_unreadable=<n>`; the list itself never fails for use rows |
| SessionStart | **never sent** | — (the sketch's rule: "SessionStart never reads the use table") |
| explicit recall (since A4, 2026-12-15) | the score-ordering read (§4.2): candidate entries' rows only, entry-IN chunks over the searched/whole pool | score 0 for every candidate — recall degrades to the pre-A4 order and never fails on the score read |

The SessionStart row is the one to defend, because it creates the §5.1 divergence: the
fold labels `forgetting_candidate` on time alone everywhere it runs, while review's candidacy
adds the score and last-use conditions. An entry used yesterday but recorded 70 days ago reads
`forgetting_candidate` at SessionStart (sorts last, carries the `[forgetting_candidate]` suffix,
counts in the weekend line) yet does not appear as a *candidate* in review. The divergence is
conservative in the safe direction — SessionStart over-warns, review under-lists — and it is
bounded: it costs an entry its SessionStart position until review or a `promote` settles it,
never its correctness. The alternative (SessionStart reads use rows for the rendered ids only)
was the sketch's to make and it made the other choice for a reason that still holds: SessionStart
runs inside a measured 12 s network deadline with a watchdog, and every statement in its pipeline
is an optional read somebody must argue for; "the label is slightly early" is not that argument.
§5.2 makes the divergence a documented term (`time-due` vs `candidate`) rather than a silent one.
Explicit recall is the other row now (A4): a foreground command with no deadline pays one
bounded candidate read per scope, and its failure posture above keeps recall itself
independent of the score read — the sketch's SessionStart rule stands untouched there.

## 4. Strength score

### 4.1 Formula family

`strength(t) = Σ_i w(kind_i) · 2^(−age_days(t_i, t) / H)`, summed over the entry's use rows, age
in fractional days from the row's day **pinned to 00:00:00 UTC of that `YYYY-MM-DD`** to `t`,
computed at read time — exactly the sketch's `Σ 2^(−age/60)` with the half-life named and a
per-kind weight added. `age_days` is **clamped at ≥ 0**: a use row written by a machine whose
clock runs ahead can carry a day boundary after the reader's `t`, and an unclamped negative age
would make that row worth *more* than a fresh one (review BLOCK/SHOULD 6 — cross-machine clock
skew is a shared-database given, not an edge case). Properties the formula must keep, whatever
constants §10 freezes:

- **Monotone decay:** with no new use, strength only falls; every row's contribution halves
  every `H` days.
- **Recency dominance:** one recent `use` outweighs any number of ancient ones, asymptotically.
- **Bounded enthusiasm:** per-day dedup (§1) caps any single day's contribution at one row per
  kind, so a burst cannot be farmed within a day, and the total derivable from a day's activity
  is `w_hit + w_use`.
- **No flow:** the sum is over the entry's own rows only (D3).

### 4.2 Constants: all unmeasured, all placeholders until §10

| constant | sketch | 2c placeholder | status |
|---|---|---|---|
| `H` — half-life, days | 60 | 60 | **UNMEASURED** |
| `w_use` | (single weight 1.0) | 1.0 (reference) | **UNMEASURED** |
| `w_hit` | (single weight 1.0) | 0.5 | **UNMEASURED** — placeholder only encodes "hit < use" (§2.2); the ratio is §10's to measure |
| `θ` — candidate score ceiling (§5.2) | 0.25 | **not used pre-freeze** (A3) | **UNMEASURED; inert until §10 freezes it on real data** |
| stale window `W` | 60 d | reuses 1a's shipped `FORGETTING_NS` (`memory_tiers.rs:14`) | **shipped constant, not re-measured in 2c** — the fold's time-due is an input to candidacy, not a 2c invention; changing `W` is a separate, measured decision |
| hit cap 5, per-day dedup | U1 decision | unchanged | decided 2026-11-14, stands |

The placeholders are the sketch's numbers restated so the formula is concrete and testable; they
are **not** findings. Owner ruling **A3** splits their career in two:

- **Pre-freeze (t2–t6): score is display-only in `review`/`list` — and, since A4
  (2026-12-15), an ordering key in explicit recall (§4.2 below); candidacy still never
  consults it.** Every score the product prints carries
  `"score_basis": "unmeasured"` in JSON, and the `--lean` headers of `review` and `list`
  carry the token `score_basis=unmeasured` (appended exactly as `lifecycle_unreadable=<n>`
  is appended today, `lifecycle_store.rs:669-671` — the precedent for header tokens that ride
  only when they apply) so a lean reader cannot mistake a placeholder for a reading either.
  Candidacy in this era is time-due + activity-veto only (§5.2); **no ticket enforces any θ**,
  and queue order is 1a's due_at order. This is revision 1's repair on review BLOCK 4: the
  drafted replay could not freeze the constants — simulated hits contain zero `use` rows (so
  `w_hit`/`w_use` never separate) and its negative labels were circular — so pretending it
  could would have frozen θ=0.25 on simulation. It may not.
- **Freeze (t6, §10):** only *real* post-t2 hit+use data feeds the measurement. The freeze
  commit replaces the constants, drops the markers (JSON field and both lean tokens) in the
  same change, and cites its measurement by date, machine, ledger and counts, the way the
  recall deadline's 12 s was derived and recorded (AGENTS.md, time-budget paragraph). If the
  real data cannot separate the constants — too few `use` rows, labels too thin — the honest
  outcome is to **keep the markers permanently** and say so in docs and to the owner: candidacy
  stays time-due-only forever, by recorded decision rather than by drift. (Explicit-recall
  ranking is not part of that fallback: A4 shipped it on the placeholders, and the freeze
  retunes its values without re-litigating its existence — §4.2.) That fallback is a
  successful outcome of t6, not a failed ticket.

One interplay the placeholders hide, stated here so §10 measures it rather than discovers it:
once θ is live (§5.2), candidacy requires *both* last activity ≥ `W` days ago *and* score < θ.
Under the placeholder numbers these are strongly correlated (a single `use` 60 days ago already
scores 0.5 > 0.25), so the score condition binds mainly for entries whose last activity is a
`hit` or a lifecycle touch rather than a `use`. Whether the two-condition rule earns its
complexity over time-due alone is a §10 question, answered with candidacy counts under a grid
on real rows, not assumed — and if it does not earn it, the freeze keeps candidacy time-due-only
with score as an ordering/display signal, recorded as such.

**Explicit-recall ordering (A4, 2026-12-15 — the D4 reversal, pinned so spec and code cannot
drift).** Owner directive: 「make strength scores affect recall ranking」. Scope: explicit
layer-2 `cort memory recall` only — the project group, each `--also` query's own selection,
and the global group (merged after the project hits as today) — never SessionStart, wake
related-memory, layer-1 `--keys`, or `list`. The sort keys, in order:

- **Tier dominates.** A selection is single-tier: the partial fallback runs only when no
  entry matched every term, so no partial hit ever appears above a full-term hit in one
  selection — score cannot promote a partial above a full, by construction.
- **Full-term:** score desc, then the pre-A4 display tiebreaks key asc, id asc.
- **Partial:** matched-terms count desc, then score desc, then the pre-A4 tiebreaks
  recorded_at desc, id asc; the 5-cap truncates **after** this ordering (inside
  `select_terms`), so cap membership is score-aware within the same matched count.
- **Globals:** the same keys inside the global group, and the ≤5 cap picks after ordering —
  cap selection by score desc, recorded_at desc, id desc; kept globals display by score desc,
  key asc, id asc. (The cap's recorded_at/id chain is the pre-A4 cap chain with score inserted
  above it; the display chain is likewise the pre-A4 key/id chain with score above it.)
- **Score source and degradation.** Scores are `memory_strength::strength` over decoded use
  rows for candidate entries only — entry-IN chunks over the searched/whole pool ids, one
  bounded read per scope, computed at the recall's own `now` — never a whole-table scan. An
  entry with no use rows scores 0; a failed score read scores every candidate 0. Either way
  the resulting order is **byte-identical to the pre-A4 order** (existing suites pin this):
  score sits immediately below every term-match quality key and immediately above every
  recency/id tiebreak, and nowhere else.
- **Emission unchanged.** Hit rows are written for exactly the surfaced entries, under
  §2.3's rules, after this ordering — ranking changes prominence, not the write set's rules.
- **Constants.** Ranking ships on the placeholder constants above by owner decision (A4);
  `score_basis=unmeasured` stays on scores displayed in `review`/`list`, and the freeze
  gate (#25) governs the constant values (H, weights, θ) only — a retune at the freeze
  changes magnitudes, never re-opens whether score may rank explicit recall.

### 4.3 What the score is for — and the two things it still must not do

**Current position (A4, 2026-12-15): score feeds review ordering and forgetting candidacy
post-freeze (A3), is display in `review`/`list`, and ranks explicit recall below the
term-match keys (§4.2). It still does not order SessionStart or wake, does not rank layer 1,
and does not filter any read.** The sketch's "SessionStart keeps 1a's order" stands; what fell
was only the extension of that restraint to explicit recall.

**Superseded (2026-12-13, D4 as adopted): "in no era does it rank recall."** The three reasons
then, kept as the record of what was deferred against:

1. **The self-reinforcement loop (§2.1).** Score-ranked surfacing feeds itself: surfaced
   entries get hit and used more, score higher, surface more. Deferred then because the loop
   was unbounded on paper.
2. **Score is an unmeasured placeholder until §10.** Reordering any surface on invented
   constants is tuning against intuition; review was the safe proving ground.
3. **Recall's contract is term truth.** 2a shipped "the search answers what the whole-ledger
   read answers" (ids in term order); a score tiebreak spends that guarantee on every replay.

**Why the reversal is accepted now (A4).** Strengthening that cannot affect prominence is not
an ecology: an entry worn deeper by real use must be able to surface ahead of a same-tier,
never-used sibling, or the trail has no reader-facing consequence and agents learn the `use`
verb is decorative. The loop that deferred D4 is bounded by the shown≠hit split (§2.1/§2.2),
which is structural, not tuned: SessionStart surfacing writes **no** rows, so being shown
cannot raise a score; a `hit` row requires an explicit full-term recall match (≤5 per query,
per-day dedup), so score can only be earned by being asked-and-answering, never by mere
exposure; and term-match quality always outranks score (§4.2), so a strong entry still cannot
outrank a better-matching one. The unmeasured-constants objection is answered by A4's scope:
ranking ships on placeholders because the owner so ruled, `score_basis=unmeasured` stays on
displayed scores, and #25's freeze may retune values without re-litigating ranking. Reason 3
is met structurally: the ordering lives in the one selector both shipped recall and
`cort-evals recall-sql` replay (`select_whole_scored_with` / `select_search_scored_with`
thread the same scores `memory_store` reads), so the replay grades the new order instead of a
copy of it — parity is preserved, the baseline simply includes strength.

Score **also still** appears, read-only, in `review` items and `list` rows (§5.3, §7.2) — there
display is not ranking, and a reviewer deciding an entry's fate is precisely the reader the
score was computed for.

## 5. Decay, last activity, and forgetting candidates

### 5.1 Last activity, extended by use

1a's fold derives long-term dues from a `last` instant (`derive`, `memory_lifecycle.rs:283-291`)
that moves on record, promote and restore. 2c extends the *concept* for review's purposes
without touching the fold (§3): one pure helper in `memory_strength.rs`,

```
last_activity(entry, view, uses, now) -> Option<instant>
  = max(recorded_at, latest applied promote/restore in history, latest use day)
```

computed from the `EntryState.history` the fold already retains and the decoded use rows. A use
row's instant for this max is its day at **00:00:00 UTC** (§4.1's pin) — the same instant the
score ages from, so the two computations can never disagree about when a trail was laid; and a
row dated *after* `now` (clock skew) clamps to `now`, contributing "just used" rather than a
future instant. "Used yesterday" therefore refreshes an entry for candidacy even though the
fold (which never reads use rows) still calls it time-due — the §3 divergence, named and
bounded. `last_used` in review
output is stricter still: the latest use day alone, `hit` and `use` told apart
(`last_hit_utc` / `last_used_utc` omitted when that channel never fired).

### 5.2 Candidacy

An entry is a **forgetting candidate** (review's word, distinct from the fold's `time-due`
state) when all of the following hold at the review instant:

- its fold state is `forgetting_candidate` (long-term base, ≥ `W` days since fold activity —
  so short-term entries, whatever their score, are never forgetting candidates; they expire by
  the 1a rule into `short_term_expired` and review's first section);
- `last_activity` (§5.1, use-extended) is also ≥ `W` days ago — a fresh `hit` or `use` vetoes
  candidacy even when the fold is due (this veto is constant-free — it uses only the shipped
  `W` and real use rows — so it is live from t4, unlike θ below);
- **post-freeze only (A3):** `strength < θ`, with θ as frozen by §10. Before the freeze this
  condition does not exist — no ticket ships it (§4.2's table marks θ inert);
- it is not hidden (archived/dropped/**wrong** entries are settled, not candidates) and not
  superseded (fold only states active entries);
- **anchor exemption: none today.** 1b's `anchor` event does not exist (contradiction 5); when
  it ships, candidacy gains `and not anchor-confirmed` in this one place, and 2c's ticket t3
  leaves the predicate shaped for it.

**Ordering, by era (A3):** pre-freeze, candidates sort with the whole queue by 1a's
**(due_at ascending, id)** and strength is display-only *in review* (explicit recall already
ranks by it since A4, §4.2 — a separate surface from this queue, not gated on the freeze).
Post-freeze, candidates sort by
**(strength ascending, due_at ascending, id)** — weakest first, the sketch's order — below the
`short_term_expired` section, which keeps due_at order in both eras (expiry is a calendar fact,
not an ecology fact; a short-term entry with a huge score still expired on day 7 and still
needs its promote/merge/drop decision). The freeze commit (t6) is the only place the ordering
changes, and §11/a12 pins both eras. Each item carries `score`, `score_basis` (pre-freeze;
absent after), `last_activity_utc`, `last_used_utc`/`last_hit_utc` when present, and 1a's
existing fields and settling commands unchanged (`archive` … with `--superseded-by`/`--quote`
for user-mentioning entries) — plus `--project <id>` on settling commands for non-caller
components (§7.1).

### 5.3 Settling is 1a's verbs, unchanged

Confirming a candidate is `archived` — recoverable, key still taken, `--all` finds it — via the
existing `commands()` output (`lifecycle_store.rs:631-651`), extended by t4 only to append the
score fields. Restoring an archived candidate refreshes fold activity (§5.1 picks the restore
up through history) and a fresh `use` after restore starts a new trail. **No entry is archived
by the score, by the queue, or by a timer**: candidacy changes what review lists and what
SessionStart warns about (the fold's time-due label, §3), never what is stored. That is 1a's
"forget = archive, through review only" standing unchanged, and 2c adds no second path around it.

Cascade, for the record: forgetting a parent does **not** forget its children (2b §2.3's rule
stands), and 2c adds no cascade candidates — the parent spec's cascade idea was replaced by the
user's tree decision and then by 2b's derived re-parenting. A child's own score decides its own
candidacy; the tree channels nothing (§8/D3).

## 6. Immediate wrong-marking (the directive's hard requirement)

### 6.1 The verb and the event

```
cort memory mark-wrong <id> --quote '<evidence>' [--superseded-by <id>] [--note T]
                       [--project <stored-project-id>] [--scope global] [--lean]
```

One new lifecycle kind, `wrong`, and one new fold state, `Wrong` — a dedicated state, not
`archive` with a flag, because the two facts must stay distinguishable forever (§6.3) and
`archive`'s transition table, release guard and SQL condition are already load-bearing. The verb
follows 1a's shape exactly (read-fold-check-write one event, checked-write rule, refusal codes
naming the next step; `lifecycle_store::act_inner` gains a `Verb::Wrong` arm).

- **Evidence is mandatory, for every entry** — unlike archive's guard, which only fires on
  user-mentioning claims. Exactly one of `--quote` (≤600 bytes, `check_quote`'s rule,
  `lifecycle_store.rs:109-126`: the user's correcting words, or the contradicting text/source
  line that proves the entry wrong — the quote is the evidence record, and saying what it is
  goes in `--note` when it is not the user's words) or `--superseded-by <id>` (a successor
  recorded that covers the entry — `check_successor`'s rule, `lifecycle_store.rs:264-285`:
  active, not hidden, not the entry itself). Neither → refusal `memory_wrong_needs_evidence`
  before any network round trip; both → refused, as archive refuses both. Rationale: wrong is
  the one verb an agent will reach for in the heat of discovering an error, including errors it
  only *thinks* it found (a misread source line, a conflict the user hasn't adjudicated); forcing
  the evidence into the event is what makes the prune auditable and the restore (§6.3) decidable.
  An agent that cannot yet quote evidence has a lead, not a finding — and leads have `cort
  question add`.
- **Allowed from:** every visible state (`short_term`, `short_term_expired`, `long_term`,
  `forgetting_candidate`) **and** from `archived`/`dropped` — discovering an archived entry was
  wrong, not merely old, is a real case (it is sitting in `--all` being quoted from history), and
  reclassifying it to `wrong` is exactly the distinction §6.3 preserves. Already `wrong` →
  `unchanged`, nothing written (the switch's precedent, `lifecycle_store.rs:420-428`).
- **Outcome:** `{"outcome": "marked_wrong", "entry": {…, "state": "wrong"}, "event": {…}}`;
  lean `marked_wrong <id> wrong` (the 1a lean shape, `<outcome> <id> <state>`).
  `render_lean` gains nothing but the outcome string.
- **Couplings t1 must land together** (each verified against today's code; a `Wrong` variant
  added without any one of these either breaks the compile or silently misreports):
  - `placement_of`'s exhaustive match (`memory_tiers.rs:195-211`) gains `State::Wrong => None`
    — hidden states have no placement, and the match will not compile until it does;
  - the `STATES` const (`lifecycle_store.rs:448-455`) gains `Wrong` — it drives both the
    `counts` map in `review_with` and the per-state counts in the lean header, so a missing
    entry would leave `wrong=<n>` uncounted everywhere states are tallied;
  - **the evidence split in `act_inner`** (`lifecycle_store.rs:321-377` today): archive/drop's
    release guard fires only when the claim mentions the user, while mark-wrong's evidence
    requirement fires for *every* entry and is decidable from the arguments alone — so t1
    checks it where `check_note`/`check_quote` are checked (before any network round trip),
    as `Verb::Wrong`'s own arm, without touching the mentions-user guard's shape;
    `check_successor` (`lifecycle_store.rs:264-285`) is reused for `--superseded-by` validation
    but its refusal code today is `memory_archive_needs_release` — t1 parameterises the code
    (the successor checks are identical) so a mark-wrong refusal names
    `memory_wrong_needs_evidence` and its own next step, never archive's;
  - the transition-table test (`allowed_matches_spec_table`, `memory_lifecycle.rs:770-778`)
    and the `State::parse`/`as_str` round-trip test (`:401-413`) gain the Wrong rows — the
    tests are the spec of the table, and t1 updates them in the same commit as the table.

The verb name is D1 (`mark-wrong` recommended over `wrong`); everything in §6.2–6.3 holds under
either spelling.

### 6.2 Semantics: gone from every recall surface, immediately

`Wrong` is hidden (`is_hidden` true, `is_due` false) and flows through every place hiddenness
already flows:

- **Fold:** `apply` gains the `Wrong` transition (§6.1's allowed-from set) setting
  `hidden = Some(Wrong)`; `allowed(Wrong) = [Restore]`; `allowed` for the visible states gains
  `Kind::Wrong`. `KNOWN_KINDS` (`memory_lifecycle.rs:61`) and `kind_name` gain `wrong` in the
  same commit as the variant, and `canonical_lifecycle_sql`'s kind list (`memory_search.rs:135`)
  gains it in the same ticket — the 2b §10.5 lesson: the two lists drift and the SQL screen and
  the client fold stop agreeing about readable rows.
- **Explicit recall:** hidden entries are cut before term selection on every path
  (`recall_ledger_inner`, `memory.rs:591-593`; the 2a search path through the same view), so a
  wrong entry is absent from the next `cort memory recall` in any project of its component —
  and, for a global entry (§5.3 of #20: one namespace, one fold), absent **everywhere at once**:
  wrong-marked on one machine, gone from recall on all of them. There is no per-project
  wrongness; the event lives under the entry's namespace, exactly like archive (#20 §6.1).
- **SessionStart:** the whole-ledger fold hides it from the next session's brief on every
  component member. A lifecycle read that was **dropped** (SQL error) resurrects wrong entries
  for that session — the same documented degradation archived entries already have (an optional
  read dropped is a session with no lifecycle at all, AGENTS.md recall paragraph), stated in
  docs, not papered over: the guarantee is "gone from every surface that reads the fold", and
  SessionStart's dropped-read session is the one surface that sometimes doesn't.
- **Layer 1 (`--keys`) and `--all`:** `--keys` cut by the same hidden rule. `recall --all` shows
  the entry labelled `lifecycle: "wrong"` (the label rule `memory.rs:650-652` — set when due
  *or hidden* — needs no change; `State::as_str` gains the value).
- **The 2a SQL screen:** wrong joins the archived condition. `archived_sql`
  (`memory_search.rs:150-160`) windows over `('archive','drop','restore')` and excludes when the
  latest is `archive`; 2c widens the window to include `wrong` and excludes when the latest is
  `archive` **or** `wrong`. The client fold remains the authority and the `archived_excluded`
  resend machinery (`memory_search.rs:333-337`) covers every disagreement exactly as today —
  including a malformed `wrong` row (wrong-typed quote), which the fold counts unreadable and
  the resend catches. Client-only hiding (the `drop` precedent) would already be *correct*; the
  SQL exclusion is specified too because wrong is the safety path: it keeps wrong rows out of
  the returned superset in the common case, and §11's replay groups pin search-vs-whole equality
  with wrong entries seeded.
- **Old builds** decode `wrong` as `Unknown` (inert history) and keep showing the entry — the
  1a old-build note, extended. A downgrade loses nothing stored; a fleet running mixed builds
  prunes wrong entries only where the build knows the kind. Stated in docs; the remedy is the
  upgrade, and wrong-marking's evidence remains readable by every build in `review --all`.

**In-flight is out of scope, said plainly:** a session whose SessionStart already injected the
entry keeps it in context until the session ends or compacts. Cort cannot un-inject text, and
this spec does not pretend otherwise. The same-turn guarantee is about *recall surfaces*: the
very next `cort memory recall`, layer-1 scan, wake brief or SessionStart after the `wrong`
event lands no longer contains the entry. An agent that just wrong-marked an entry and still
"remembers" it from its own context must act on the quote it filed, not on the injected claim —
the skill says so in one sentence (§12).

### 6.3 Wrong ≠ archive, and the way back

| | `archive` (1a) | `wrong` (2c) |
|---|---|---|
| meaning | "no longer current; keep for history" | "this was never true; prune it" |
| return path | `restore`, routine | `restore`, possible but deliberate (§6.2: `allowed(Wrong)=[Restore]`) |
| evidence | `--superseded-by`/`--quote` only when the claim mentions the user | evidence mandatory always (§6.1) |
| review `--all` | `hidden` section, state `archived` | same section, state `wrong`, with its quote shown (`last_applied_release` gains the `Wrong` arm) |
| use rows | an archived entry keeps its trail; restore resumes it | a wrong entry's trail is **kept but inert**: scoring skips hidden entries, and §2.3 refuses new rows for them, so the trail reads as evidence of how long the wrong claim was believed — useful for §10's backtest, never a reason to surface it |

**Restore from wrong** is allowed (a wrong-marking can itself be wrong — a misread line, a
superseded-by naming the wrong successor), and it is the only way back: `cort memory restore
<id>` on a `wrong` entry clears the hidden state and refreshes activity by the existing restore
rule (long-term base: `last = restore instant`; short-term base: expires 7 days after restore,
`memory_lifecycle.rs:256-264`). The `wrong` event stays in history permanently — restore does
not erase that it was pruned, or why. There is no `unwrong` verb; restore is the verb, and its
answer shows the entry's history count so the reviewer sees a resurrection for what it is.
**Strength after restore-from-wrong (decided): the pre-wrong trail resumes.** Use rows are
never deleted (§6.3's table), so a restored entry's score again sums its whole trail — aged
normally through the wrong period by §4.1's decay (the trail does not freeze while pruned; it
rots at the same half-life as everything else, which is the honest ecology: belief spent while
wrong-marked is old belief when it returns). `last_activity` (§5.1) takes the max of the
restore instant in history and the latest use day, so a just-restored entry is never instantly
a candidate on its old trail alone. Pinned by a21 (§11).

### 6.4 Lifecycle-off and global interplay

- **Lifecycle off:** like every 1a verb, `mark-wrong` refuses `memory_lifecycle_off` on a
  project that never switched on (`lifecycle_store::off_error`). The alternative for an
  off-project is today's correction path (record a superseding entry — the fold-less world's
  only pruning). 2c does not invent a second, fold-less hiding mechanism for off projects; the
  switch is one command and review's what-if already nudges toward it. (A wrong entry on an
  off project is therefore *not* pruned by this verb — stated, not hidden; the §11 case a3
  pins the refusal.)
- **Global entries:** `--scope global` loads `GLOBAL_PROJECT`'s ledger + lifecycle exactly as
  #20 §5.3 specifies for the 1a verbs, and the event lands under `GLOBAL_PROJECT`. Any
  write-capable session may wrong-mark a global by id — there is no origin-project ownership
  (#20 §5.3's governance-by-id, extended unchanged). The blast radius is the point: a lesson
  wrong in one project is wrong in all of them, and the quote travels with it.
- **2b interaction:** wrong-marking a parent re-parents its children by 2b's derived walk
  (hidden ⇒ walk past it) with no extra writes — 2c changes nothing about §2.3 of that spec, it
  only adds one more hidden state for the walk to skip.

### 6.5 `--project <id>`: settling third-project items (review BLOCK 1)

Whole-system review (§7) lists dues from components the caller does not belong to. A bare
settling command for such an item cannot work as printed in revision 1: `act_inner` resolves
the namespace from `project(root)` (`lifecycle_store.rs:335`, verified) and `find_active` over
*that* ledger, so `cort memory archive <third-project-id>` answers `memory_id_unknown` — and
the obvious workaround, stuffing the stored digest into `CORT_MEMORY_PROJECT`, double-hashes
it (`project()` digests the env value again, `memory_store.rs:576-585`, verified) and silently
names a namespace that does not exist. A queue whose commands do not run is worse than no
queue. So 2c adds, in t1 (not t4 — the plumbing is shared with mark-wrong from the start):

```
cort memory promote|archive|drop|restore|mark-wrong|use <id> ... [--project <stored-id>]
cort memory lifecycle on|off ... [--project <stored-id>]
```

- **`--project <id>` names a stored project id verbatim** — the digest already in the
  `project` column — and `act_inner`'s load path binds it directly, never re-digesting.
  Resolution order inside the verbs: `--project` > `--scope global` (#20 §5.3's flag, landing
  with #20 as sugar for `--project <GLOBAL_PROJECT>`) > `project(root)`. `--project` and
  `--scope global` together are refused before any network round trip (`memory_scope_conflict`
  — they are two names for one binding, and a disagreement between them is unanswerable).
  A malformed `--project` value (not a 64-char lowercase-hex digest) is refused before any
  round trip (`memory_project_invalid`, detail naming the expected shape and where stored ids
  are printed — `cort memory status`'s `project_ids`, `memory_store.rs:3871-3874`) — never a
  network write to a guessed namespace.
- **`commands()` emits it** (`lifecycle_store.rs:631-651`, extended in t4): items in the
  caller's own component keep today's bare commands; items in any other component get
  `… --project <stored-id>` appended; global items get `--scope global` once #20's sugar
  exists and `--project <GLOBAL_PROJECT>` until then (the two are the same binding by the
  resolution order above, so a printed command runs under either build). Each item also
  carries its `project` (stored id) in JSON so the command is checkable before it is run.
- **`lifecycle on|off --project`** exists for the same reason: a third project's namespace
  must be switchable by the session doing whole-system review (its what-if dues become real
  ones only when someone settles the switch), and #20 §5.1's global switch is this flag with
  the global digest. The epoch is per-namespace as today (`fold` over that namespace's rows)
  — `--project` changes *which* namespace loads, nothing about how it folds.
- **Landing order (A1):** this plumbing is 2c t1's, ahead of #20. #20 rev3 adopts it (§13.1):
  its §5.3 `--scope global` becomes the sugar defined here, and its t8 mark-wrong-by-id
  resolves through t1's verb. a2's global case therefore depends on #20 t1 only for the
  `GLOBAL_PROJECT` helper's *name*, not for the mechanism — `--project <digest>` proves the
  mechanism on any namespace from t1 on (a2′ in §11).

## 7. Whole-system review (discharging #20's t8)

### 7.1 The computation

Today `review_with` resolves `project(root)` and reads that component's ledger + lifecycle
(`lifecycle_store.rs:470`); the weekend line counts only the caller's view
(`hook_recall.rs:308-317`). 2c's review is the owner's whole-system model — forgetting computed
over the whole ledger, each entry once — built as **one foreground pass**, the way `status` and
`list` already read whole ledgers, never as a SessionStart statement:

1. **Enumerate namespaces.** One pipeline: `SELECT DISTINCT project FROM project_memory`
   (every stored project id), **plus** `SELECT DISTINCT project FROM
   project_memory_lifecycle` — a namespace that switched lifecycle on and has dues but zero
   memory rows (everything superseded, or a switch with no entries yet) is invisible to the
   first statement and must still appear — **plus the caller's `project(root)`**, which may
   hold no rows in either table yet. The union, deduplicated, is the namespace set; an empty
   global namespace simply contributes no items. **Per-component decode isolation:** each
   component's ledger is decoded and validated separately (`Scope::Whole` per component, the
   `ledger_from_bodies` rule each whole read already uses). A *third* component whose ledger
   fails to decode does **not** abort the review: it is reported in `unreadable_components`
   (stored project id + the decode error's first line) and contributes its counts as
   `unreadable`, while every other component queues normally — one corrupt foreign ledger
   must not hide the caller's own dues behind its integrity problem. The **caller's**
   component is the exception: if it fails to decode, the review fails exactly as today's
   caller-scoped review does (an agent must never receive a confident queue built on a ledger
   it cannot read, about the project it is rotating). Alias rows are read whole in the same
   pipeline.
2. **Group into components.** Aliased project ids form one component (the `COMPONENT` CTE's
   client twin: union-find over the alias rows). Each component is folded **once**, over the
   merged ledger of its members (`merge_bodies`' dedup by id, as every whole read does) with all
   its members' lifecycle rows — which is precisely the fold today's per-component reads compute
   (`fold` over the component), so a component's states in whole-system review are identical to
   its states in its own project's review. No second fold semantics; the grouping is the only
   new logic, and it lives in `lifecycle_store` beside `review_with`.
3. **Fold per component, score per entry.** Enabled components fold normally. The global
   namespace folds over its own switch (#20 §5.1). A **disabled** component contributes nothing
   to the default queue — its dues are hypothetical (epoch never began), and a system-wide queue
   full of never-enabled projects would drown the real dues — **except the caller's own
   component**, which keeps today's what-if behaviour (`review_with`'s epoch-override fold,
   `lifecycle_store.rs:475-477`) so no project's existing review habit changes under it. The
   disabled components' counts still appear in `counts_by_project` (§7.2) as what-if tallies,
   labelled as such. Use rows for the whole system are read in the same pass (step 4's
   statement, no project binding — the table is keyed by entry's project, and review needs all
   of them) and scored by `memory_strength` (§3).
4. **Merge the queue.** Due items from every included component: short-term-expired first (§5.2),
   then forgetting candidates by score. Each entry appears **once** — components partition the
   project ids, `GLOBAL_PROJECT` is its own partition, and ids are namespace-unique by minting
   (#20 §3's new-id rule for globals; project ids are digests). An entry visible from many
   projects (a global; an aliased component's entry) is one item, labelled with its scope and,
   for globals, `origin_project` (#20 §1.2). Settling commands follow §6.5: bare for the
   caller's component, `--project <stored-id>` for every other component, `--scope global`
   (post-#20 sugar) or `--project <GLOBAL_PROJECT>` (until then) for globals — runnable as
   printed, which revision 1's bare commands on third-project items were not (BLOCK 1).

`--all` keeps its sections (`hidden` — now including `wrong` with quotes, §6.3 — `superseded`,
`orphans`) computed over the same whole-system read, each labelled with its component *project*
(the stored project id, short form). The per-project review a caller wants alone is
`cort memory review --project <root-or-id>`? No — 2c adds no such flag: `--scope global` (#20
§6.3) lists only globals, and the caller's component is always included and labelled, so
filtering is a job for `jq` on the labelled JSON, which is the shape every other whole-ledger
command (`status`, `list --all`-style answers) already takes. (If reviewers want the flag, it is
D-adjacent small talk, not a blocker; the queue's correctness does not depend on it.)

### 7.2 Cost, stated as 2a states costs

Whole-system review reads: all `project_memory` rows (today's whole-ledger read, fleet-wide —
the `status` cost, on an explicit foreground command), all lifecycle rows, all use rows, all
alias rows. That is the price of the owner's model and it is paid only when a human-or-agent
runs `review` — never per session, never per recall (§3's table). Two bounds keep it honest:

- **Use rows are the unbounded-by-design input** (§2.4's ceiling). The statement returns
  `(entry, day, kind)` triples, all of them, ungrouped — grouping/weighting in SQL would put
  the score decision on the server (the one-fold-owner rule). If a fleet's use table grows past
  the point where one foreground read is comfortable, the fix is a bounded statement (only
  entries the fold calls time-due need scores for candidacy; §5.2) — specified here as the
  documented escape hatch, ticketed only if §10's rows-read reading demands it. The same
  time-due bound covers `list` (t5): its score columns need rows only for listed entries,
  and its §3 posture (fields absent + `use_unreadable` on failure) already tolerates the
  bounded form. The ticket
  (t4) reports rows read in the answer (`use_rows_read`) so the cost is visible before it is a
  problem, the way `recall-sql` reports rows.
- **No statement runs per project.** Enumeration, bodies, lifecycle, use and aliases are five
  pipeline statements (plus provisioning), whatever the project count — the grouping is client
  logic over returned rows. A 502-class server refusal on any one fails the review as a read
  failure naming the statement kind (§3), never a partial queue presented as whole.

### 7.3 The weekend line stays caller + global (D5-adjacent, decided here)

SessionStart's `N memory entries await review` (`hook_recall.rs:308`) counts the caller's
component view today; #20 §6.3 extends it to caller + global. 2c **does not** widen it to every
project: that count would need every project's lifecycle rows inside the deadline-bound,
optional-read pipeline, for a one-line prompt whose job is "go run review". The whole-system
queue lives where it belongs — in `cort memory review`, run by an agent on the weekend line's
prompt or on demand — and the line's count remains what it can honestly be from the session's
own pipeline: this project's dues plus the globals'. The divergence (line count < queue size on
a fleet with dues elsewhere) is documented in `docs/memory.md`, not hidden. If measure data
later shows agents never run review without the line counting everything, widening the line is a
pipeline change argued then, with timings — per the repo's rules, not by inheritance.

## 8. Strengthening semantics: the ecology, kept honest

For the owner's model, the mechanics in one place:

- **Reinforcement.** A `use` (cited) row is the strongest trail-widening act: weight `w_use`,
  resets the §5.1 activity clock, and — through §5.2's activity condition — single-handedly
  vetoes candidacy for `W` days. Repeated genuine use across days compounds in the decayed sum
  and resists decay exactly as the directive asks: an entry cited monthly never reaches the
  candidate set, however old its `recorded_at`.
- **Weaker reinforcement.** A `hit` (asked-and-answered) also refreshes activity and adds
  `w_hit` — an entry agents keep asking about is not dead — but at the placeholder half weight,
  so ask-only trails decay faster than citation trails. §10 measures whether the distinction
  earns its keep; if hits and uses turn out to predict the backtest labels equally, the honest
  simplification is one weight, recorded as a finding.
- **Exposure is not reinforcement.** SessionStart showing (§2.2) writes nothing, so the
  most-shown entries in the ledger get no advantage — the loop the directive's ecology must not
  have. Since A4 (§4.3) explicit recall does rank by score, but only below the term-match
  keys and only on trails laid by asking/citing: SessionStart, wake and layer-1 order remain
  strength-independent, so mere exposure still buys nothing anywhere.
- **No propagation (D3).** Use of a child does not credit its parent; use of an entry does not
  credit its tag-mates; co-use in one session creates no link. The user's tree decision
  ("樹只帶 parent/child、不帶權重", phase-2 spec call 7) already ruled strength off the edges,
  2b §0 restates it, and 2c keeps it: propagation would need its own measurement (does parent
  credit predict parent usefulness?) and its own gaming surface (parenting under a heavily used
  entry to borrow strength), neither of which v1 needs to answer the directive. The ecology's
  links channel *evidence* (a reviewer's eye travels parent↔child via 2b's display, a wrong
  parent re-parents children for reading) — they do not channel score.
- **Anti-gaming, summarily:** per-day-per-kind dedup caps farming to `w_hit + w_use` per day per
  entry; the ≤5 full-term cap stops broad-query manufacturing; partial hits earn nothing;
  hidden/wrong entries earn nothing and accept no new rows (§2.3); rankings use score only
  below the term-match keys (§4.2), so gaming buys prominence inside one tier at most — and
  only on trails agents must actually ask/cite to lay.
  The residual gaming surface is the `use` verb's honesty itself — an agent asserting reliance
  it didn't have — which is mitigated the way every agent assertion here is: the assertion is
  attributable (usage row, machine stamp) and the trail it builds is reviewable in `review
  --all`'s history. 2c does not pretend to solve agent honesty; it makes dishonesty leave fewer
  places to hide.

## 9. Usage rows

Counts only, never text (the house rule), additive fields on existing rows:

- `cort memory recall`: `use_hits_written` (rows attempted; 0 when the ≤5/full-term rules wrote
  nothing — recorded as the number, since the row's presence is how §10 learns the channel's
  volume) and `use_hits_failed` when the best-effort write failed (the recall still answered).
  No ids, no query text — unchanged from today.
- `cort memory use`: `outcome: "used"`, `already` when the row stood.
- `cort memory mark-wrong`: `outcome: "marked_wrong"` (or `unchanged`), beside the lifecycle
  fields. The quote itself is in the shared event (that is its purpose, §6.1) and never in the
  local usage row.
- `cort memory review`: existing fields plus `candidates` (forgetting candidates in the queue),
  `components` (namespaces folded), `use_rows_read`. The SessionStart `lifecycle` usage field
  (`hook_recall.rs:322-332`) is unchanged — it counts fold dues, and §3's divergence is exactly
  why it must not be silently redefined to mean candidates.
- `cort measure report` gains a **forgetting section** (t7): from usage rows only — use-writes
  by kind, mark-wrong count, review runs and queue sizes by machine — never a ledger read, so
  the section costs what every other measure section costs.

## 10. Measurement plan (before any constant freezes)

Per the repo rule, nothing in §4.2 is frozen by this spec, and per **A3** nothing *can* be
frozen until real use data exists (§4.2). The measurement ticket (t6) builds
`cort-evals strength-replay` (a new subcommand in the evals crate — the repo is pure Rust, and
replay tooling lives there) and runs it against throwaway copies; no real ledger row is written
for the measurement. Revision 1's three-dataset plan had a fatal hole the reviewer found:
simulated hits from transcript replay contain **zero `use` rows**, so no grid over them can
separate `w_hit` from `w_use`, and its "useful" labels (still-active-and-hit *in the same
simulation* whose score is being graded) were circular. The revised plan keeps the one dataset
that was sound, defers the freeze to real data, and says what happens if the real data never
arrives:

1. **Distribution (sizes the problem; runs any time, incl. pre-t2).** Over current whole-ledger
   snapshots (agent-portal-tpm and cortexyoung at minimum): entry ages, fold last-activity
   distribution, time-due counts per component — how large the candidate population is before
   score exists, and the whole-system queue size §7 would actually print. Source: ledger reads
   only. Report carries machine, row counts and date. This dataset grades no constant; it
   sizes the queue t4 will print.
2. **Exposure audit (grades §2.2's mechanism; runs pre-t4 on snapshots + simulated shown
   sets).** Recompute SessionStart shown sets over time (deterministic cut, §2.2) and confirm
   the anti-loop property: entries shown-but-never-hit decay under every grid cell while
   hit entries do not. A property check on the mechanism, not a constant — it must pass at the
   placeholder constants before t4 ships, because it is the directive's core claim. Simulated
   *hits* from transcript replay (the `recall-sql` pipeline's queries with timestamps, §2.3's
   rules applied at each instant, labelled simulated in the report) are admissible **only
   here**, and only as exposure contrast — never as a freeze input, for the circularity above.
3. **Freeze backtest (grades the constants; runs only on REAL post-t2 data).** Gate, all of:
   t2 has shipped and its writers have run, the fleet holds ≥ 500 `use`-kind rows, and ≥ 4
   weeks of real hit+use rows have accumulated (experiment-design thresholds chosen here so
   the ticket has a runnable precondition — they are planning values, not §4.2 constants,
   and t6's implementer reports the actual counts whatever they are). Labels, from events
   independent of the score being graded: entries later superseded via
   `--replace`/`--supersedes`/`mark-wrong` are the stale-or-wrong population; entries with
   sustained *real* `use` rows across the window and no supersession are the useful
   population. The grid over `(H, w_hit/w_use, θ)` reports, per cell, time-due entries flagged
   and their label mix. The residual circularity is stated, not hidden: `use` rows are
   agent assertions, so "sustained use ⇒ useful" partly grades the score against the agents'
   own say-so — the supersession side of the label is the independent half, and the report
   shows the two halves separately so a reader can discount either. The freeze picks the cell
   that flags replaced entries without flagging the sustained-use population **or reports
   that no cell separates them**.

   **Amended 2026-12-16 (owner decision, issue #25): the row arm now counts hit+use rows
   together** — ≥500 real hit+use rows (decoded rows of both kinds under Real provenance in
   `cort-evals strength-replay`), replacing item 3's as-written ≥500 `use`-kind count above,
   which stands as history. Rationale: explicit `cort memory use` citations are near-zero in
   practice (live count at decision time: use=1, hit=97 in `project_memory_use` since
   2026-12-13 — one use row in the first 4 days) while recall hits accumulate automatically;
   counting only `use` would make the gate unreachable regardless of data quality. Unchanged:
   the 500 threshold, the ≥4-weeks (≥28 days since t2 landed 2026-12-14) arm, and simulated
   rows still never count toward the gate (§10.2). The tool still never freezes a constant.

**Outcomes, both honest endpoints:** (a) a cell separates → t6's freeze commit changes the
constants, drops `score_basis` (JSON field and both lean tokens), enables θ in candidacy and
review score ordering (§5.2), and records the reading (machine, date, row counts, grid table,
chosen cell) in the commit body and a `docs/memory.md` footnote — the recall-deadline evidentiary
shape. (Explicit-recall ranking already runs on the placeholders since A4; the freeze retunes
its constants in the same commit.) (b) **No cell separates, or the gate's data never
accumulates** → t6 records that, the markers stay permanently, candidacy remains
time-due-only (§4.2) — and explicit-recall ranking stays live on the unmeasured constants per
A4, whose existence the freeze does not re-litigate — and the result is reported to the owner
as a finding. (b) is a successful t6, not a failed
one; the failure mode A3 exists to prevent is freezing θ=0.25 on a simulation that never
contained a single cited use.

## 11. Tickets

One implementer per ticket, reviewed by someone else, full gate
(`cargo fmt` both crates, clippy, `cargo test --locked --all-targets`, `cort-evals gate`) per
ticket, tree green at each step. Ordering constraints are in the table; t1 is independent and
can go first (it is the directive's hard requirement and needs nothing else here).

| ticket | what | files | depends |
|---|---|---|---|
| t1 | Wrong-marking + `--project` plumbing: `Kind::Wrong`/`State::Wrong`, fold transitions + `allowed`, `KNOWN_KINDS`/`kind_name`, `placement_of` Wrong arm (`memory_tiers.rs:195`), `STATES` Wrong entry (`lifecycle_store.rs:448`), `mark-wrong` verb (evidence-mandatory split in `act_inner` §6.1, `check_successor` code parameterised, `unchanged` when already wrong), restore-from-wrong, `--project <id>` on lifecycle verbs + `lifecycle on\|off` (§6.5, `memory_scope_conflict`/`memory_project_invalid` refusals), SQL archived condition + canonical kinds (§6.2), `last_applied_release` wrong arm, usage row, tests (fold table incl. archive-from-wrong **refused**, verb refusals, `--project` load/no-double-hash, SQL-vs-fold equality, `--all` label). **Lands first (A1)** | `memory_lifecycle.rs`, `memory_tiers.rs` (placement_of), `lifecycle_store.rs`, `memory_search.rs`, `main.rs` (parser + emit), tests `memory_lifecycle.rs`, `memory_search.rs` | — |
| t2 | Use collection + A2 id8: `CREATE_USE` + provisioning; `(project, body)` threading through search/whole reads (`Searched` id→project map, §2.3); the single hit-writer inside `memory_store` (≤5 full-term per scope checked there, best-effort one-pipeline write, counts returned to `main` for the usage row, failure-swallowing test, wake's `recalled_with` writes nothing — pinned); `cort memory use` verb (superseded/hidden refusals, `already`, `--project`/`--scope global` binding); **id8 on SessionStart ledger lines and wake related lines (§2.2.1, both caps, cut-preservation tests)**; usage fields (§9); tests on `SqliteTransport` | `memory_store.rs` (table, threading, writer), `main.rs` (`Use` parser, usage copy), `hook_recall.rs` + `wake.rs` (id8 rendering), tests `memory_ledger.rs`, `wake.rs` | — (global arm waits for #20's helper; `--project` mechanism from t1) |
| t3 | `memory_strength.rs`: row decode (skip+count unreadable), dedup, `strength()` (formula §4.1 incl. UTC-midnight pin + age clamp, placeholder constants with `UNMEASURED` comments + `score_basis` plumbing in JSON and lean headers), `last_activity()` (§5.1), `is_candidate()` — **time-due + activity veto only (A3); θ parameter present but inert pre-freeze, no ticket enforces any θ** — unit tests (decay monotonicity, per-day cap, kind weighting, clamp under clock skew, W-boundary; θ tests only as predicate-shape tests with θ unset) | `memory_strength.rs` (new), `memory_lifecycle.rs` (no fold change — pure addition beside it if the module needs `EntryState`; module boundary argued in ticket) | t2 (row shape) |
| t4 | Whole-system review: enumeration incl. lifecycle-only + caller namespaces (§7.1 step 1), component grouping, **per-component decode isolation** (`unreadable_components`; caller corruption still aborts), per-component fold, use read + scoring, queue merge with **pre-freeze due_at ordering** (§5.2/A3), labels, `--project` emitted by `commands()` for non-caller items (§6.5), `--scope global` filter (#20 shape), lean header `score_basis=unmeasured` + score/last_used fields, tests (once-each across aliased components, disabled exclusion + caller what-if, `unreadable_components`, third-project `--project` commands runnable end-to-end, global once-each) | `lifecycle_store.rs`, `memory_store.rs` (whole-system reads), `main.rs` (review parser/emit), tests `memory_lifecycle.rs` | t1 (wrong + `--project`), t3; #20 t1 helper for the global name (A1 order: t1 here lands before #20 phase 1) |
| t5 | `list` score columns: per-entry score/last_used/last_hit in JSON + lean (incl. the pre-freeze `score_basis=unmeasured` lean-header token, §4.2) when lifecycle enabled (epoch-override what-if included, mirroring review), use-read failure posture (§3), tests | `memory_store.rs` (list read path), `main.rs`, tests `memory_ledger.rs` | t3, t4 (shared whole-read plumbing) |
| t6 | Measurement: `cort-evals strength-replay` (§10: distribution + exposure audit any time; **freeze backtest only through the real-data gate** — ≥500 `use` rows and ≥4 weeks post-t2), then the freeze commit (constants, marker removal JSON+lean, θ live in candidacy/order, docs footnote) **or the permanent-unmeasured outcome recorded the same way** (A3) | `evals/src/strength_replay.rs` (new), `evals/src/main.rs`, `memory_strength.rs` (constants), `docs/memory.md` (footnote) | t2 (real rows are the freeze input — simulation never freezes, §10), t3 |
| t7 | Evals + measure: `recall-sql` seeded wrong/archived groups (§6.2 equality incl. wrong), `cort measure report` forgetting section (§9); no-`--tag`/no-2c selection regression re-run | `evals/src/recall_sql.rs`, `measure.rs` (report section), tests | t1, t4 |
| t8 | Docs: `docs/memory.md` Lifecycle (§2 kinds, §4 score + basis marker, §5 candidacy vs time-due, §6 mark-wrong + restore + off-project refusal, §7 whole-system review + weekend-line divergence), AGENTS.md lifecycle/memory paragraphs, skill (`use` when citing, `mark-wrong` same-turn incl. in-flight sentence §6.2, shown≠used), help strings | `docs/memory.md`, `AGENTS.md`, `skills/cort/SKILL.md`, `main.rs` help | t1–t7 |

Ordering: **t1 first overall (A1)** — independent, and #20 phase 1 adopts its shapes (§13.1);
t2 ∥ t3 next (t3 needs only t2's row shape, agreed up front); t4 after t1+t3; t5 after t4; t6's
distribution/audit arms any time, its freeze arm only through §10's real-data gate and
last-before-docs so t8 documents the frozen — or permanently unmeasured — state; t7 after
t1/t4. If #20 has not shipped when t2/t4 run, their global-name arms (§2.3, §6.5, §7.1) wait
for its `GLOBAL_PROJECT` helper — the `--project` mechanism and project-scope halves ship
alone, labelled as such in t8's docs until then. 2c never blocks on 2b and 2b never blocks on
2c: the only shared surface is the `hidden` state set, and t1's `Wrong` joins it additively
whenever 2b's walk lands.

## 12. Acceptance cases

Each case names its ticket. "Byte-identical" means against the pre-2c answer on the same ledger
(the 1a/2a test discipline).

| # | case | ticket |
|---|---|---|
| a1 | Wrong-marked project entry: absent from the next explicit recall, `--keys`, SessionStart brief and wake related-memory in the same component; present in `recall --all` labelled `lifecycle: "wrong"`; `review --all` hidden section shows its quote | t1 |
| a2 | Wrong-marked **global** entry (marked from a foreign project): absent from recall in every project from the next read; event under `GLOBAL_PROJECT`; origin project entries untouched. Mechanism (`--project <digest>`) proven by a2′ at t1; the `--scope global` spelling joins when #20 t1 defines the helper (A1 order) | t1 + #20 t1 |
| a2′ | `--project <stored-id>` from a foreign project: `mark-wrong`/`archive`/`restore`/`lifecycle on` load that namespace (no double-hash — the env var is never used as the vehicle); malformed digest refused `memory_project_invalid` before any round trip; `--project` + `--scope global` refused `memory_scope_conflict` | t1 |
| a3 | `mark-wrong` without evidence refused before any write, on any entry; with both `--quote` and `--superseded-by` refused; on a lifecycle-off project refused `memory_lifecycle_off` naming `lifecycle on`; already-wrong is `unchanged`, nothing written | t1 |
| a4 | Restore-from-wrong: entry visible again, `wrong` event still in history, activity refreshed by the restore rule; wrong-from-archived lands `wrong`; **archive/drop/promote from `wrong` refused** `memory_lifecycle_not_allowed` with allowed `[restore]` (the fold's table, §6.2 — revision 1 asserted the opposite here) | t1 |
| a5 | SQL screen: seeded wrong/archived/dropped/restored mix — search selection equals whole-ledger selection incl. wrong exclusion; a malformed `wrong` row (bad quote type) triggers the existing resend, trips ≤ 2 | t1, t7 |
| a6 | Explicit recall ≤5 full-term hits writes exactly one `hit` row per entry that day (repeat recall same day: still one); >5-hit query, partial-only query, `--keys`, hidden hits and `--all` hidden hits write nothing; a failing use table still returns the full report with `use_hits_failed` recorded | t2 |
| a7 | **Surfaced-only decay:** an entry rendered at SessionStart daily but never hit/used gains no rows, its last activity never moves, and its (display-only, pre-freeze) strength decays monotonically toward 0 while a weekly-cited sibling's stays high — and under A3 neither entry's candidacy depends on the score until t6 freezes | t2, t3, t6 |
| a8 | `cort memory use <id>`: writes today's row; same-day repeat reports `already: true`; superseded id refused naming successor; hidden/wrong id refused; `--scope global` writes under `GLOBAL_PROJECT` | t2 |
| a9 | Score properties (unit): monotone decay without new rows; one day's contribution ≤ `w_hit + w_use`; `use` outweighs `hit` at equal age under placeholders; rows past any age contribute ~0; unreadable rows skipped+counted, scoring total | t3 |
| a10 | Used entry's clock resets: entry fold-time-due (≥W days) with a `use` yesterday is **not** a review candidate (activity veto) though SessionStart still labels it `forgetting_candidate` — the §3 divergence, pinned as a test so it can never become silent | t3, t4 |
| a11 | Whole-system review: aliased component's due entry appears **once** though readable from two projects; a global candidate appears once with `--scope global` commands and `origin_project`; a disabled non-caller component contributes no queue items but appears in what-if counts; caller component disabled keeps today's what-if items | t4 |
| a12 | Queue order **by era (A3):** pre-freeze `short_term_expired` then candidates, all by (due_at, id), score display-only with `score_basis=unmeasured` (JSON field + `review`/`list` lean header tokens); post-freeze candidates by (score, due_at, id) and markers gone — both eras pinned, the freeze commit flips exactly this case. Items carry `score`, `last_used_utc`/`last_hit_utc` (absent channels omitted); lean fields never empty | t4, t6 |
| a13 | No-2c-surfaces regression: with no use rows and no wrong events, SessionStart output, recall selections and `list` are byte-identical to pre-2c; `recall-sql` replay equal on the pre-2c baseline groups | t4, t7 |
| a22 | **A4 recall ordering (2026-12-15):** same-tier entries reorder by strength below the term keys (a scored older entry outranks an unused newer key-first one); a partial hit never outranks a full-term hit however scored, and within partials matched-count beats score beats recency (cap membership included); the global ≤5 cap keeps the top-5 by score; a failed score read degrades to the pre-A4 order without failing recall; with no use rows the order is byte-identical to pre-A4; `recall-sql` scored replay grades whole-vs-search parity on seeded scored fixtures | A4 |
| a14 | Measure: forgetting section counts use-writes by kind, mark-wrongs, review queue sizes from usage rows only; no ledger read in the section (test asserts the tables it touches) | t7 |
| a15 | Old-build shapes: `wrong` row decodes `Unknown` in a build without the kind (test via field-set fixture, the 1a/2b precedent); use rows in a database an older build's review reads are simply never queried | t1, t3 |
| a16 | Wrong entry vs partial fallback + gated stage-2 resend: a query whose only full-term match is a wrong entry falls through to partial candidates with the wrong entry still absent; the resend (ungated stage 2, no archived condition) also excludes it via the client fold; trips ≤ 2 | t1, t7 |
| a17 | `--keys --all` shows the wrong entry as a compact row with its state; `--keys --lean` keeps exactly five fields with wrong entries present only under `--all` and absent otherwise; `next` line unchanged | t1 |
| a18 | `mark-wrong --note` over 300 bytes refused `memory_note_invalid` before any write (the `check_note` bound, shared with `use`/1a verbs); `review --all` hidden item for a wrong entry shows `quote`, `note` and `superseded_by` exactly as filed | t1, t4 |
| a19 | Hit rows keyed by **entry** project: recall from an alias sibling writes under the entry's stored project (one row, §1); a mixed-scope recall (project + global hits, post-#20) writes each scope's rows under its own namespace with the ≤5 rule applied per scope — a 6-hit project scope writes nothing while a 2-hit global scope writes both | t2 |
| a20 | A2 id8: SessionStart render shows the token on every line incl. a byte-cut line (section ≤6000 B, token intact after ` ...`); wake related section shows it on every line incl. the first-hit-alone cut (≤1200 B); with no hits both surfaces are byte-identical to pre-2c | t2 |
| a21 | Restore-from-wrong strength (§6.3): pre-wrong `use` rows count again after restore, aged through the wrong period (score lower than at wrong-marking, ≥ the same trail decayed); `last_activity` is the restore instant, so the restored entry is not instantly a candidate | t1, t3 |

## 13. Where the sketch (and the tasking) contradict shipped code

Settled in place above; listed here so external review can check the list is complete.

1. **`cort memory use` does not exist.** No `Use` action in `main.rs`'s memory grammar
   (`main.rs:79` lists the verbs; there is no use verb to extend). U1(d) has been decided since
   2026-11-14 and unimplemented since — t2 builds it. Until t2, the cited channel of §2.2 does
   not exist and every score is hits-only.
2. **No use table exists.** The `CREATE_*` list (`memory_store.rs:20-29`) has no
   `project_memory_use`; the sketch's table is a plan, not a schema on disk. t2 creates it via
   the standard provisioning path; there is no migration to write.
3. **The fold derives forgetting candidacy from time alone** (`derive`,
   `memory_lifecycle.rs:283-291`; `FORGETTING_NS`, `memory_tiers.rs:14`), and SessionStart —
   which never reads use rows by the sketch's rule — labels candidates from that derivation.
   The sketch's "no activity for 60 days and score below 0.25" therefore *cannot* be the fold's
   state without breaking the sketch's own SessionStart rule. §3/§5.2 split the terms
   (`time-due` fold state vs score-aware *candidate* in review) to keep both rules true.
4. **`review` is caller-project-scoped** (`lifecycle_store.rs:470`) and the weekend line counts
   only that view (`hook_recall.rs:308`). Whole-system review (§7) is new work, not a flag
   flip — and it is also #20's deferred t8, so this spec, not #20's, owns the all-projects
   aggregation. #20 phase 1's caller+global merge is the incremental step 2c builds on.
5. **Anchors do not exist yet.** 1b (`anchor` event, archive guard beyond user-mention) is
   unshipped — `Kind` has no `Anchor` variant (`memory_lifecycle.rs:15-26`) and the only
   protection today is the mentions-user release guard at archive (`lifecycle_store.rs:364-377`).
   The sketch's "non-anchor" candidacy condition is therefore vacuous until 1b; §5.2 says so
   instead of pretending an exemption is implemented.
6. **2b's tree/tags do not exist yet either.** No `parent`/`tag` kinds in `KNOWN_KINDS`
   (`memory_lifecycle.rs:61`). The tasking's "links channel strength" therefore has no shipped
   links to channel through — and per D3 it will not channel score when they land. What 2c
   uses from the link layer is only the future `is_hidden` set (`Wrong` joins it, §6.4).
7. **Recall is a pure reader today** (the `main.rs:4511` arm; `recall_report_with`,
   `memory_store.rs:2262`). `hit` writing makes CLI recall a writer for the first time — the
   sketch acknowledges it ("Recall becomes a remote writer here, and only here") — and §2.3
   keeps the write strictly subordinate (best-effort, failure-invisible) so the read contract
   2a shipped is not weakened for the reader.
8. **The SQL archived condition cannot see `wrong` until t1 extends it**
   (`archived_sql`, `memory_search.rs:150-160`; kind list `:135`). Shipped today, a wrong event
   would be client-hidden only — correct but unpinned by the screen. t1 extends both lists in
   the same commit as the fold (§6.2), per 2b §10.5's two-lists lesson.
9. **Shown sets are not recorded anywhere today.** Usage rows carry counts, never ids
   (`session_usage_fields`, `hook_recall.rs:374`). §2.2's recompute-from-snapshot argument
   (D2) depends on that staying true and the cut staying deterministic (`memory.rs:598-603`).
10. **No lifecycle verb can address another project's namespace today** (`act_inner` binds
    `project(root)` only, `lifecycle_store.rs:335`; `CORT_MEMORY_PROJECT` is re-digested,
    `memory_store.rs:576-585`). Revision 1's whole-system review printed bare settling
    commands that would have failed `memory_id_unknown` on every third-project item — fixed
    by §6.5's `--project`, in t1, before t4 ever prints one.
11. **Neither surfacing surface prints an entry id today** (SessionStart head,
    `hook_recall.rs:128-133`; wake related lines, `wake.rs:3447-3452`). Without §2.2.1's id8
    the `use` verb is unreachable from the places citations happen (review BLOCK 3); owner
    decision A2 accepts the counted byte cost instead.

### 13.1 The #20 re-point list (owner ruling A1: small re-point, not a rewrite)

Landing order is **2c t1 → #20 phase 1**; #20's rev3 adopts this spec's shapes at exactly
these points (each is a paragraph substitution in #20, listed so its author need not re-derive
them):

1. #20's **t8 deferral** (§6.4 there) → adopt-by-reference: mark-wrong's home is 2c t1 (§6
   here), whole-system counting's home is 2c t4 (§7 here). #20's t5 counting text is replaced
   by a pointer; its caller+global weekend line (§6.3 there) stands as §7.3 here specifies.
2. #20 §5.3's **`--scope global`** → defined as sugar over 2c §6.5's `--project` plumbing
   (resolution order and the both-flags refusal come from here).
3. #20 §4.2's SessionStart globals rendering → **id8 decided** (§2.2.1 here), where #20's
   draft left it optional; the 1200 B/4-entry sub-cap arithmetic there is unchanged, id8
   spending from inside it as §2.2.1 counts.
4. #20 §6.5/§4.1's hit emission → adopts §2.3's single `memory_store`-internal writer site
   (per-scope ≤5 checked there); #20 writes no second hit path (A1).
5. #20 §6.4's "how 2c keys use rows for globals" → answered here: §1 (entry's own project =
   `GLOBAL_PROJECT`), D5 ratified.

## 14. Calls for the user to check

Five calls need the owner's ruling before implementation. Each carries a recommendation; the
alternative's cost is stated so the ruling is informed, not just recorded. **Owner verdict
(2026-12-13): D1–D5's recommendations adopted en bloc** (incl. D1's `mark-wrong` spelling);
they are kept below as the recorded reasoning, with the verdicts noted, so a future reader can
see what was decided against what. **D4 alone was superseded 2026-12-15 (A4, §0/§4.2)**; the
other four verdicts stand.

1. **D1 — Wrong-marking shape: dedicated `mark-wrong` verb + `Wrong` state (recommended) vs
   `archive --wrong`.** Recommended: dedicated (§6.1). Archive has a shipped meaning
   ("no longer current, keep for history"), its own transition table, release guard and SQL
   condition; overloading it with a `--wrong` flag gives one outcome string, one state and one
   review section for two opposite judgments ("old" vs "never true"), and the next restore
   decision loses the distinction the evidence was filed to preserve. Cost of the flag: one verb
   fewer to learn, bought with a permanent ambiguity in the one verb whose whole point is to be
   unambiguous under stress. (Sub-choice, yours to flip without reopening §6: the spelling
   `mark-wrong` vs `wrong` — recommend `mark-wrong`, because `cort memory wrong <id>` reads as
   a claim about the ledger, not an action on it, and agents type verbs by their outcome.
   **Owner: `mark-wrong` adopted.**)
2. **D2 — Shown rows: not recorded (recommended) vs recorded at weight 0.** Recommended: no row
   (§2.2). The shown set at any instant is a deterministic function of the ledger snapshot, so
   §10's exposure audit recomputes it; recording it means a write inside the deadline-bound,
   no-write SessionStart pipeline, fleet-wide, every session, for a fact with weight 0 in the
   score. Alternative: a `shown` kind written by a detached post-hook process (the
   `role renew --background` pattern). Cost: a new background writer to babysit, a second
   append-only stream to bound, and a permanent temptation to give it a tiny nonzero weight
   "since we record it anyway" — rebuilding the self-reinforcement loop one epsilon at a time.
3. **D3 — Propagation: none (recommended) vs one-step parent credit.** Recommended: none (§8).
   The user's tree decision already put strength off the edges; 2b is written on that basis;
   and parent credit has no measurement behind it (nobody has shown a used child's parent is
   thereby more likely useful) plus a gaming path (re-parent under a strong entry). Alternative:
   a child's `use` adds a bounded fraction (itself unmeasured) to its effective parent's score.
   Cost: every strength question becomes a tree question, 2c cannot ship before 2b, and §10
   must grade two mechanisms with one backtest. If the ecology metaphor later demands flow, it
   arrives as its own measured phase, not smuggled into v1.
4. **D4 — Score in recall ranking: not in 2c (recommended) vs review-only-but-displayed-in-recall.**
   Recommended: score never ranks or filters a recall surface in v1 (§4.3) — review ordering
   and candidacy only, with `list` display. Alternative: score as a tiebreak within equal
   term-match sets in explicit recall. Cost: it spends 2a's replay guarantee (selections change
   on constant changes), reopens the self-reinforcement loop through the hit channel (§2.1),
   and does so on unmeasured placeholder constants. The display-without-ranking middle ground
   (score on recall hits) was also rejected: a number shown beside every hit will be read as a
   ranking no matter what the docs say, and it is not yet a number anyone measured.
   **SUPERSEDED 2026-12-15 by owner ruling A4 (owner directive: 「make strength scores affect
   recall ranking」).** The alternative is now the design, in the bounded form §4.2 pins:
   score ranks explicit layer-2 recall below the term-match keys only, on the unmeasured
   placeholders, with `score_basis=unmeasured` retained on displayed scores and #25's freeze
   governing values, not ranking's existence. Why deferred in 2026-12-13: unmeasured constants
   and the self-reinforcement loop through the hit channel. Why accepted now: strengthening
   must affect prominence to be an ecology (§4.3), and the loop is bounded by shown≠hit —
   SessionStart surfacing writes no rows, and hit rows require explicit full-term recall
   matches (≤5/query, per-day dedup), so exposure alone can never buy the prominence score
   grants. Score still never orders SessionStart/wake/layer-1 and never filters any read.
5. **D5 — Use-row project key: entry's own project (recommended) vs surfacing project.** The
   PK's `project` column (§1). Recommended: the entry's stored project, so `INSERT OR IGNORE`
   dedups fleet-wide per day and a global's trail aggregates from every surfacer (#20 §6.4's
   open question, answered here). Alternative: the caller's project, U1(c)'s literal reading —
   each project keeps its own trail for the same entry. Cost: aggregation must then decide how
   to merge per-project trails of one entry (sum? max? per-project decay?), a global's strength
   fragments across every project that ever showed it, and whole-system `review` (§7) — whose
   premise is that forgetting is computed once per entry — gets a different score per reader.
   That is per-scope forgetting by the back door, against the owner's whole-system model.

Everything else above — the formula family, the placeholder table, the two-condition candidacy,
the weekend-line boundary (§7.3), the measured-freeze discipline (§10), usage fields, ticket
cuts — is specified here as a position for external review to attack, in the usual way: a
finding against a position is settled by amending the position, not by leaving a choice to the
implementer.
