# Memory tiers phase 2b: tree and tags (issue #11)

Status: draft, 2026-12-13; **revision 2** after external review (agy / gemini-4-hydrogen-xhigh:
needs-rework, 4 BLOCK, 5 SHOULD, 1 NIT — all verified against the code and settled in place;
§12 maps each finding). Implements phase 2b of `2026-11-15-memory-tiers-phase2-design.md`
(its §"2b: tree and tags (sketch)", which this spec supersedes by reference) on top of phase 1a
(`2026-11-14-memory-tiers-phase1a-design.md`, shipped) and phase 2a cloud search (shipped in the
phase-2 spec §2a; `rust/src/memory_search.rs`). Parent spec: `2026-11-14-memory-tiers-design.md`
(decisions U1–U5 stand; 2b does not touch U1 — use rows are 2c). Process, as every phase here:
spec → external review → small delegated tasks → gate → user approval to push. The calls this
spec makes that the sketch left open are listed under **Calls for the user to check** (§11); five
of them need the owner's ruling before implementation starts.

## 0. Scope

In scope, from the sketch:

- a **parent** pointer per entry, written as an event, settable at promotion and afterwards;
- **derived re-parenting** at read time (archiving, dropping, superseding or restoring a parent
  never writes anything);
- **tags**: per-entry `name=value` attributes written as events, plus derived tags that cost no
  row;
- **`--tag` recall filters** in both layers (layer 1 `--keys`, layer 2 content recall);
- the sketch's output: layer-1 ancestor path, layer-2 parent key and visible-children count.

Not in scope:

- **No new table and no schema change.** Parent and tag events ride in 1a's
  `project_memory_lifecycle`, the way every 1a event does. Events are the schema (§1, §6).
- **Tags are filters, never walked.** The user's 2026-11-14 words stand ("樹狀結構", tags are
  "attribute tags, used as filters and never walked as edges", phase-2 spec §1.2). No tag graph,
  no tag-to-tag relation, no transitive tag filter.
- **The tree carries no weight.** Nothing flows along a parent edge: no strength, no cascade,
  no ordering bonus. 2c's score ignores the tree for the same reason (phase-2 spec, call 7).
- **SessionStart (`hook-recall`) is unchanged**, including its caps: 20 entries, 6000 ledger
  bytes (`hook_recall.rs` `MAX_BYTES`). §5 argues why 2b must not touch them.
- **No `list` change.** `cort memory list` keeps its tier column and gains no parent/tag field
  in 2b.
- 1b anchors, 2c use rows/score: untouched, and nothing here pre-empts them.

## 1. Storage: two new event kinds in the lifecycle table

Same table, same row shape, same insert-only rule as 1a. Two new `kind` values join the six 1a
kinds. Every field below is additive JSON on the existing `LifecycleEvent` body; no existing
field changes meaning.

| field | kind | when | meaning |
|---|---|---|---|
| `parent` | `parent` | optional | the full id of the declared parent entry; absent (or JSON `null`) clears the parent |
| `tag` | `tag` | always | the tag name, stored lowercased (§3.2) |
| `value` | `tag` | optional | the tag value verbatim; absent (or `null`) removes this tag name |

- **`parent` event.** `entry` is the child (required, as for every per-entry 1a kind). The
  **latest applied `parent` event wins**; a `parent` event with no `parent` field clears the
  pointer. There is no separate "clear" kind and no sentinel id.
- **`tag` event: one name per event, delta semantics.** A `tag` event sets one
  `(tag, value)` pair on one entry, or removes one name when `value` is absent. The fold keeps,
  per entry, the latest applied event per tag name (D1). Setting the same pair that already
  stands writes nothing (§3.3), so event count is bounded by actual changes, not by writes
  attempted.
- **Event ids.** 1a's `new_event` (`lifecycle_store.rs`, private today; 2b makes it
  `pub(crate)` so `record --tag` mints ids identically) digests
  `kind \0 entry \0 machine \0 recorded_at` only. Two tag events for one entry stamped in the
  same nanosecond — `record --tag a=1 --tag b=2` (§3.1) — would mint the same id, and the
  second `INSERT OR IGNORE` would silently lose the tag. So from 2b the digest input for the
  new kinds appends, after the same four `\0`-joined segments, one or two more `\0`-joined
  payload segments, framed so absence cannot alias a present value: for `tag`,
  `tag=<name>` and then `value=<value>` or the literal segment `value=` followed by the
  one-byte marker `\x01` when absent (a stored value can never contain `\x01` — control
  characters are refused at write, §3.2); for `parent`, `parent=<id>` or the segment
  `parent=` + `\x01`. 1a kinds keep their existing digest input byte for byte, so no
  already-written event id is reinterpreted. A test pins both halves: same-nanosecond tag
  events on one entry get distinct ids, and set-vs-remove of one name at one instant differ;
  a 1a-kind event id computed the old way is unchanged. (Duplicate tag names within one call
  are refused before any write — §3.2 — so the digest never has to break that tie.)
- **Decoding.** Both kinds are added to `KNOWN_KINDS` (`memory_lifecycle.rs`) **and** to
  `canonical_lifecycle_sql`'s kind list (`memory_search.rs`) in ticket t1, in the same commit
  that adds the `Kind::Parent` / `Kind::Tag` variants — never split across tickets, so the SQL
  screen and the client fold cannot disagree about which rows are readable (§10.5). Until then
  they decode as `Unknown` (kept, inert), which is exactly the forward-compat path 1a built.
  Canonical now also types the new fields: a `parent` row is canonical only when `$.parent` is
  absent, JSON `null`, or a non-empty string; a `tag` row only when `$.tag` is a non-empty
  string and `$.value` is absent, `null`, or a string. A row failing the typed decode is
  skipped and counted unreadable (`memory_lifecycle::classify`), like every other malformed
  known-kind row — never a whole-read failure; a row failing only the SQL canonical test is
  left to the fold, and §4.3's resend check covers the resulting disagreement for tree rows.
  `has_required_entry` gains both kinds (they are per-entry). The new kinds do **not** join the
  archived condition, which stays `archive`/`drop`/`restore` exactly as 2a shipped it.

## 2. The fold: declared parent, tags, and derived re-parenting

One fold owner, client-side, as in 1a and 2a: `memory_lifecycle::fold`. No second copy of any
of these decisions in SQL (§4.1).

### 2.1 What the fold stores

`EntryState` gains two fields:

- `parent: Option<String>` — the **declared** parent: the `parent` id of the latest applied
  `parent` event, `None` when cleared or never set. "Applied" is defined in §2.2.
- `tags: BTreeMap<String, String>` — the entry's user tags after folding every applied `tag`
  event in (recorded_at, id) order: latest event per name wins; a removal deletes the name.

Both are populated only where `EntryState` is populated today — an enabled project (or the
epoch-override what-if). On a disabled project the view carries no states, hence no parents and
no user tags; derived tags are the exception (§4.2). That asymmetry is deliberate: tags and
parents are lifecycle facts, and the fold's enabled/disabled contract (`state_of` returns
`None` when off) does not fork for them.

Per-entry handling otherwise matches 1a exactly: events naming a superseded entry stay in
`view.superseded`; events naming an id the ledger lacks stay in `view.orphans`.

**Fold precedence for the new kinds.** `allowed()` (`memory_lifecycle.rs`) gains `Parent` and
`Tag` for exactly the visible states — `short_term`, `short_term_expired`, `long_term`,
`forgetting_candidate` — and neither for `archived`/`dropped`. `apply` enforces the table for
them as it does for every kind today: a `parent` or `tag` event that lands while its entry is
hidden is kept in history and changes **nothing** — the entry's declared parent and tags
freeze at their hide-time values, and a later `restore` re-exposes that frozen set (the inert
event stays inert forever; it is not replayed). This is the fold half of §3.2's write-time
refusal: the verbs refuse to *write* such an event on a hidden entry, and if a race writes one
anyway (hide on one machine, tag on another), the fold's answer is defined and identical
everywhere — the tag simply never took effect.

### 2.2 Cycle refusal in the fold (two machines writing at once)

The write verbs refuse a cycle before writing (§3.2), but two machines can each write a parent
event that is acyclic against what they read and cyclic together (A→B on one machine, B→A on
the other, same week). The fold must therefore refuse, at read time, any `parent` event that
would close a cycle. The sketch says this in one sentence; the mechanism matters:

- 1a's fold processes each entry's history in its own loop (`memory_lifecycle.rs`, the
  `per_entry` loop), which cannot see a cycle. 2b adds one **global pass** over all applied
  `parent` events in fold order (recorded_at, then id — the order 1a already sorts):
  maintain the declared-parent map built so far; an event setting `entry → parent` is
  **skipped** (kept in the child's history, changes nothing) when the walk from `parent`
  reaches `entry`. The walk follows **supersession successors at each step** (the
  `active_successor` walk, §2.3 step 1) before moving to the declared parent built so far —
  without that, racing events can still cycle through a superseded middle entry (A→B₁ stands;
  B₁ is replaced by B₂; B₂→A written against B₂'s chain closes A→B₁→B₂→A). A clearing event
  always applies in this pass (its allowed-state check already happened in `apply`).
- **Superseded declared parents are stored as written.** The pass records `parent` verbatim,
  superseded id or not — supersession is a §2.3 read-time derivation, never a fold rewrite.
  (Events *on* a superseded child still go to `view.superseded` as today; a `parent` event on
  an active child naming a superseded parent is an entry event, and is stored.)
- Because the pass is in fold order, the result is the same on every machine and in every
  subset read that contains the same events: the later of two racing events is the one refused.
  Deterministic, no writes, no error — a refused-at-read event is inert history, exactly like a
  not-allowed 1a event in `apply`.
- **Depth, one wording everywhere:** an entry's depth is its number of ancestors. The cap is
  that **no entry may have more than 16 ancestors** — the write verbs refuse a set that would
  give the child a 17th ancestor, the fold pass skips a `parent` event that would, and every
  read walk follows at most 16 ancestors and claims nothing beyond. A chain that reaches the
  cap at read time (written before 2b, or raced in) is truncated in display, never an error
  and never a loop. 16 is the sketch's number, unmeasured; it freezes only under §10/D6's
  measurement rule.

### 2.3 The effective parent: derived, never written

Re-parenting is derived at read time from the declared map. One pure function in
`memory_lifecycle.rs`, beside the fold:

```
effective_parent(view, ledger, id) -> Option<entry id>
```

Walk, starting from the entry's declared parent, following at most 16 ancestors (§2.2's
wording), with a visited set as belt-and-braces (the fold already refused cycles, but a subset
read or an epoch what-if must still terminate):

1. Follow the supersession chain from the current id to its active successor — the same walk
   `lifecycle_store::active_successor` makes for write verbs (a → b → c names c). From 2b that
   walk lives in `memory_lifecycle.rs` and `lifecycle_store` calls it; one owner. A successor
   that is not in the ledger being read (subset search, §4.3) stops the walk: no effective
   parent beyond it is claimed.
2. If the successor (or the id itself, when active) is **visible** in the view — active and
   not `archived`/`dropped` — it is the effective parent. Stop.
3. Otherwise (hidden, or superseded with no successor found) move to that entry's declared
   parent and repeat from step 1. No declared parent there means no effective parent.

Consequences, all derived, all falling out of the one walk:

- **Parent archived or dropped:** the child re-parents to the nearest visible ancestor.
- **Parent superseded by `--replace`:** the child follows the chain to the active successor,
  visible or not (§2.3 step 2 then decides).
- **Parent restored:** it is visible again, and grandchildren point at it again. No event is
  written by any of this; restore writes only its own 1a event.
- **Forgetting never cascades** (user's rule, phase-2 spec §1.3 as redesigned): archiving a
  parent hides only the parent. Children stay visible under their effective ancestor.
- A child whose walk finds no visible ancestor is **parentless** — a display/review fact
  (§5.3), not an error and not an orphan (§10, contradiction 3).

`effective_parent` needs the ancestors' states and ledger rows. On a whole-ledger read both are
present. On a 2a subset search they may not be — §4.3 closes that gap in the search trip
itself rather than weakening the walk.

## 3. Write verbs

All write verbs follow 1a's shape exactly: read ledger + lifecycle in one pipeline, fold, check,
write one event (per change), checked-write rule for a lost response, every refusal a
`LedgerError::Refused` starting with its code word and naming the next step, nothing written on
any refusal. All refuse on a project whose lifecycle is off with the existing
`memory_lifecycle_off` (`lifecycle_store::off_error`); `lifecycle on` remains the only verb
that works while off. Ids resolve as 1a's verbs resolve them (full id or unique lowercase-hex
prefix ≥ 8 over all ledger entries; a superseded id is refused with `memory_entry_superseded`
naming its successor). `--note` (≤ 300 bytes) rides on every new event verb as it does on 1a's.

### 3.1 The verbs

```
cort memory parent <id> <parent-id> [--note T] [--lean]     # set declared parent
cort memory parent <id> --none         [--note T] [--lean]  # clear it
cort memory tag    <id> <name>=<value>... [--note T] [--lean]   # set one or more tags
cort memory tag    <id> --remove <name>... [--note T] [--lean]  # remove tags
cort memory promote <id> [--parent <parent-id>] [--note T] [--lean]  # 1a verb, gains --parent
cort memory record ... --tag <name>=<value>...   # repeatable; D3
```

- **`parent`** writes one `parent` event. Setting the pointer it already declares (or clearing
  one already clear) is the 1a switch's `unchanged` outcome, not a new event: nothing written,
  `--note` not recorded, said in the answer.
- **`promote --parent`** writes two checked events in sequence — the 1a `promote` first, the
  `parent` second — under one rule: **every check (promotability, parent target, cycle) runs
  before the first write**, so a *refused* parent writes neither event. The two writes are not
  one transaction (the checked-write machinery has no multi-statement atomicity to offer:
  `write_checked` reports a chain-taken/missing-supersede insert as an ordinary `Err` with no
  SQL error, memory_store.rs's record path, and `write_event` likewise settles per event,
  lifecycle_store.rs). So a *failed second write* (lost response judged unknown, event already
  exists) is a **named partial commit**, never silent: exit 1, code `memory_parent_not_recorded`,
  detail `{"id": …, "promoted": true, "parent_written": false}` and the message names the
  completing command (`cort memory parent <id> <parent-id>`). The symmetric partial (parent
  written, promote failed) does not occur, because parent-first could strand a parent pointer
  on an entry whose promote a race refused. (D4 is about whether the standalone `parent` verb
  also ships; recommend yes, because `promote` is allowed only from short-term states —
  without the verb, a long-term entry could never be re-parented.)
- **`tag` sets and removes in one call** are one grammar: positional `<name>=<value>` sets and
  `--remove <name>` removals may both appear; a call with neither is a usage error. Every name
  is checked together before any write; one event per name that actually changes (§3.3 for the
  outcome when some names change and others don't). `--remove` of a name the entry does not
  carry changes nothing for that name, not an error.
- **`record --tag`** (D3, recommend ship) — **gated, entry first.** The claim insert is not
  atomic with anything (an ignored `INSERT OR IGNORE` comes back as `ChainTaken` /
  `SupersedesMissing`, an ordinary error, no SQL failure), so tag events are written **only
  after the entry insert has landed** (`write_checked` returned `Ok`, including its
  lost-response-found-the-row path) — never in the same blind batch, and never before the
  entry exists, so a tag event can never name a missing entry and become an orphan. Sequence:
  (1) validate tags and the lifecycle switch **before any write** — on a project whose
  lifecycle is off, `record --tag` refuses `memory_lifecycle_off` and writes **no entry
  either** (a8/a21); (2) the entry insert exactly as today; (3) one checked `tag` event per
  pair, in flag order. A failure at (3) after (2) landed is a named partial commit: exit 1,
  code `memory_tag_not_recorded`, detail `{"id": …, "tags_written": […names], "tags_missing":
  […names]}`, message naming the completing command (`cort memory tag <id> <name>=<value>…`,
  which is idempotent per §3.3). `record` without `--tag` is byte-identical to today, and
  `resolve` gains **no** `--tag` in 2b (it is `record` in supersede form; tags for a resolving
  entry are one `tag` verb after — stated so nobody has to guess).

### 3.2 Validation

Tag names and values (the sketch's "consistent with existing key/claim bounds" does not survive
contact with the code — there are none; §10, contradiction 2):

- **Name:** after trimming, 1–32 **bytes** *(unmeasured placeholder — §10.2, D6)*; no
  whitespace anywhere; no control characters. (No `=` rule is needed for CLI input: the
  grammar splits on the first `=`, so a name containing `=` cannot be typed as a set; the
  `--remove <name>` and `--tag <name>` forms still validate the whole argument as a name and
  refuse one containing `=`.) Stored **lowercased** with Rust `to_lowercase` (the same folding
  recall uses), so `Area=` and `area=` are one tag. A name empty after trimming is refused.
- **Value:** after trimming, 1–64 bytes *(unmeasured placeholder — §10.2, D6)*; no control
  characters (whitespace inside is allowed and kept — a value is an attribute, not a term).
  Case preserved; matching is exact (§4.2).
- **One name per call.** The same name twice in one invocation — `tag a=1 a=2`, set and
  `--remove` of one name together, or a repeated `--tag` name in `record` — is refused
  `memory_tag_invalid` ("tag `a` named twice") before any write. Without this, two events for
  one name at one stamp are a fold-order coin flip the caller cannot see, and identical pairs
  collide on event id (§1).
- **Reserved names:** `machine`, `source`, `harness` are refused for user tags with
  `memory_tag_reserved`, because §4.2's derived tags use them. (Three names, not the sketch's
  three blindly: the ledger entry carries `recorded_machine` and `source` but **no harness
  field** — §10, contradiction 1 — so the derived set that actually ships is two names, and the
  third stays reserved against a future harness stamp.)
- Caps are refusals, never truncations, naming the bound and the limit — `--note`'s pattern
  (`lifecycle_store::check_note`). Refusal code: `memory_tag_invalid`, detail
  `{"bytes": n, "limit": m, "field": "name"|"value"}`.

Parent targets (write-time checks, all before any write; codes in the 1a style):

- target resolves (1a resolution rule); target ≠ the child itself (`memory_parent_invalid`);
- target is **active and visible** — state `long_term` or `forgetting_candidate` (both are the
  long-term base; §10, contradiction 4 settles the sketch's ambiguous "long-term" this way) —
  else `memory_parent_invalid` naming the target's state;
- **no cycle, within the depth cap:** walking declared parents up from the target — following
  supersession successors at each step, as `active_successor` does — never reaches the child,
  and the child would have **at most 16 ancestors** (§2.2's wording: a target that already has
  16 ancestors cannot take a child); else `memory_parent_cycle` (cycle) or
  `memory_parent_invalid` (depth) naming the ancestor chain it found;
- the child must be active and visible for `parent`/`tag` (tagging or re-parenting a hidden
  entry is refused `memory_lifecycle_not_allowed` with the allowed list, as 1a refuses);
  for `promote --parent` the child must additionally be promotable, which 1a's transition table
  already enforces.

### 3.3 Outcomes

JSON mirrors 1a's verbs: `{"outcome": ..., "entry": {...}, "event": {...}}` (one event object;
for multi-name `tag`/`record --tag`, `events: [...]`). Outcomes: `parent_set`, `parent_cleared`,
plus 1a's `promoted` for `promote --parent`. For `tag`, the outcome names what actually
changed: `tagged` when ≥1 name was set, else `untagged` when ≥1 name was removed, else
`unchanged` (nothing to change — the switch precedent); the JSON always carries `tags_set`
and `tags_removed` counts beside it, so a mixed set+remove call is fully described by outcome
plus counts. `record --tag`'s JSON is today's record JSON plus `tags_set` (names written; the
field is absent when `--tag` is absent) and, on the §3.1 partial-commit path, the error shape
below instead. Every new refusal (including both partial-commit codes) renders through the
existing refusal machinery (`LedgerError::Refused` → `lifecycle_error`/`memory_ledger_error`
in `main.rs`): JSON `{"code": …, "message": …, "detail": {…}}`, exit 1, nothing written beyond
what the code's detail says landed. The `entry` object carries the post-write state from a
refold (`entry_after`'s pattern) and, from 2b, the entry's `parent` (declared id) and `tags`
when set.

Lean (one line, no empty field ever — the 1a lean rule): the 1a verbs keep
`<outcome> <entry id> <state>`. `parent` appends the declared parent id or `-`:
`parent_set <id> <state> <parent-id>`. `tag` appends both counts, always:
`tagged <id> <state> <set> <removed>`. `lifecycle_unreadable=<n>` appends in every case, as today.

## 4. Recall filtering: `--tag`

```
cort memory recall "<q>" [--tag <name>[=<value>]]... [--also ...] [--keys] [--all]
```

### 4.1 Client fold, not cloud SQL (position, following 2a's precedent)

`--tag` filtering happens **on the client, in the fold**, not in `memory_search.rs` SQL.
Four reasons, in the order the repo weighs them:

1. **One fold owner.** Tag semantics — latest-per-name wins, removal, reserved names, derived
   tags from ledger fields — are one decision; 2a already ruled that a second copy of a
   decision in SQL is the thing to avoid (the archived condition is the cautionary tale: SQL
   approximates, the client checks, a resend settles disagreements). A tag condition in SQL
   would need that whole apparatus for a filter the client already has every input for.
2. **The inputs are already read whole.** Every 2a search trip returns every lifecycle row of
   the component (`lifecycle_rows`), because the fold needs them. User tags cost zero extra
   rows in SQL or out of it.
3. **Correctness of the superset.** 2a's contract is that SQL returns a superset and
   `recall_selection` decides. A client tag filter only ever removes rows from that superset,
   so the SQL stages stay exactly as shipped and the replay guarantee (§4.4) is untouched when
   `--tag` is absent. One trip-internal decision must nevertheless learn about tags: stage 2's
   *gate*. Gated stage 2 is sent only when stage 1 returns rows the client full-match can use;
   if every stage-1 row is tag-filtered out, the client's full match is empty and today the
   gated stage 2 would stay shut — the partial candidates the caller is entitled to would
   never be fetched. So the filter rides in `SearchRequest` (not only `RecallRequest`, which
   is the CLI-facing struct in `memory_store.rs` — a tag field there alone never reaches
   `search_trip`), and the resend decision in `search_trip` applies `tag_matches` together
   with the hidden cut **before** it runs `recall_selection_in` over the visible stage-1 rows:
   `resend |= partial || selected.is_empty()` is computed on the tag-filtered visible set.
   That is the whole SQL-visible change; the wide second trip then runs as 2a shipped it
   (no archived condition, stage 2 ungated, tree statement ungated per §4.3) and the client
   filters again. Single-query `recall` builds its `SearchRequest` with the same tags, so
   there is no path where `--tag` exists at the CLI and not in the trip.
4. **Derived tags are ledger fields**, not lifecycle rows (§4.2); a SQL condition on them
   would be matching `json_extract` paths nobody else reads.

The cost, stated plainly: `--tag` does not reduce server rows read. A query whose term match is
broad and whose tag match is narrow still returns the broad set. That is accepted — 2b is the
tree-and-tags phase, not a rows-read phase, and `cort-evals recall-sql` keeps reporting
rows-read so the cost stays visible. If a later phase wants tag selectivity in SQL, it goes
through the same screen-and-check discipline as the archived condition, not around it.

### 4.2 Filter semantics

- **Form:** `--tag name` (entry carries the name, any value) or `--tag name=value` (exact
  value, byte-for-byte after the §3.2 stored form). Names are lowercased before matching, as
  at write time. An empty name, an empty value after `=`, or a name with whitespace is refused
  before any read (`memory_tag_invalid`, same detail shape as §3.2). No cap on the number of
  `--tag` flags beyond clap's; each is a bound parameter nowhere — they never reach SQL (§4.1).
- **Multiple `--tag`s are AND-ed** (D2): an entry must carry every named tag with the given
  value. `--tag` is request-level: it applies to the positional query and to every `--also`
  query identically, in layer 1 and layer 2 alike.
- **Where it cuts:** the same place 1a cuts hidden entries — after the fold, before
  `select_terms`, over the active pool. Hidden entries are removed first unless `--all`
  (with `--all`, hidden entries participate; a hidden entry's tags are its frozen §2.1 set);
  the tag filter then applies to whatever pool remains, **including the partial fallback's
  candidates**: a partial hit must carry the tags too. One helper,
  `tag_matches(view, entry, filters)`, in `memory_lifecycle.rs`, called by the search path
  (pool cut *and* the stage-2 resend decision, §4.1 point 3), the whole-ledger path, and both
  eval selectors, so nothing can disagree about what matched. `recall_selection`'s signature
  does not change; the pool it sees is pre-filtered, exactly as it is pre-filtered for hidden
  entries today.
- **Derived tags** (no row, computed from the ledger entry at filter and display time):
  - `machine=<recorded_machine>` — absent on rows written before the machine stamp existed;
    such an entry matches no `machine=` filter and matches a bare `--tag machine` only when
    the field is present and non-empty;
  - `source=<source path>` — the cited file, present only when the entry is **sourced**:
    `!entry.unsourced && !entry.source.is_empty()`. An unsourced entry's stored `source` is
    the synthetic `.cort-unsourced/{id}` path (`memory.rs`, `new_unsourced_entry`) — the
    same fact `entry_fields` already encodes by stripping `source` for unsourced rows — and
    it must never match a `source=` filter, nor a bare `--tag source`.
  Derived tags work on a disabled project too (they are ledger fields, not fold output); user
  tags do not (§2.1). `harness` ships reserved-but-unmatched (§3.2, contradiction 1).
- **Tags do not affect ordering.** Full-term hits keep recall's order (key, then id); partial
  hits keep theirs (matched count, then recorded_at, then id); SessionStart's due-last order
  is untouched. A tag filter narrows a set; it never ranks it. (If ranking by tag is ever
  wanted, that is a separate, measured decision — 2c owns ordering questions.)
- **No hits because of the filter is a distinct, sayable thing — testably.** The layer-1
  report gains one additive field, `tag_filtered: true`, **only** when `--tag` was given and
  the filtered selection is empty (a `--tag` call is new surface, so this breaks no shipped
  answer; layer-2 single-query JSON is untouched). `render_keys_lean` reads that field and
  prints `no hits with tag filter` in place of `no hits` — the renderer needs no other input,
  which is what makes the case unit-testable on a crafted report plus one integration recall.
  The `next` line in layer 1 carries the `--tag` flags through, each rendered with the same
  `shell_quote` escaping the queries get (`\`, `"`, `$`, backtick), so the suggested layer-2
  command reproduces the filter byte for byte, values with quotes included.

### 4.3 What the search trip must add: the tree statement, kept separate

Parent display (§5) needs ledger rows the term match did not return: ancestors (keys, states,
their own declared parents), children (for the visible-children count), and supersession
successors along the walk. Revision 1 merged those rows into `Searched.ledger`; that was
wrong, and the mechanism here replaces it. `active_entries` (`memory.rs`) decides activity
from the ledger it is handed, so a superseded parent fetched **alone** (its successor not
fetched) reads as active in a merged subset — the walk would attach the child to a dead entry,
and `select_terms` would also see rows no stage returned. So:

- **Tree rows never enter `Searched.ledger`.** `Searched` gains a separate field
  `tree: MemoryLedger` — subset-decoded bodies from the tree statement, merged by the same
  `merge_bodies` rule, decoded with the same subset rule. `select_terms`, conflict counting
  and the trip's own fold keep seeing exactly the rows 2a shipped.
- **Display folds a union, selection does not.** Effective-parent/`path`/`children` are
  computed over a display ledger = answer ∪ tree (plus the same lifecycle rows, folded once
  more for display only, reusing §2's fold). Folding the union is what makes activity correct:
  a superseded ancestor is inactive there precisely because its full successor chain is
  present (§4.3 next point). This second fold is a *read*, over rows already in hand; it
  changes no answer the selection path gave.

**Scope and chains.** The tree statement, inside the same read transaction, returns the bodies
needed by the **stage-returned rows** (the SQL superset of hits — the trip cannot know the
client's final selection, and scoping to the superset is the honest version of "scoped to
hits"):

1. the full ancestor chain of every stage row: declared parents, recursively, following
   canonical `parent` events (latest per entry is *not* required — returning every link's row
   is a superset the client fold narrows, and SQL picking "latest" would be a second copy of
   the fold's decision);
2. every entry whose declared parent is a stage row or an ancestor from (1) — children, for
   counting (their own ancestor rows are already in (1));
3. the **full supersession chain** of every id in (1)–(2): every entry reachable by following
   `supersedes` / `resolves`-contains edges forward, with no step limit asserted in this spec.
   One-step fetching (revision 1) breaks two-step chains: P₁→P₂→P₃ with P₃ active needs P₂'s
   row to know P₁ is dead and P₃'s row to name the successor; fetching extra rows is cheap,
   fetching the *wrong* rows is a wrong answer.

Recursive CTEs over the component walk (1)–(3) in SQL. Two honesty constraints, both measured
in t5 before anything freezes (D6): TursoDB answered 502 to deep CTE reuse in this pipeline
once already (2a replay, 2026-11-16), and `rows_read` is the metric 2a taught this trip to
report. So t5 carries a **measurement step on a throwaway TursoDB copy** (2a-replay style:
parent events and multi-step chains injected into a copy, never the real ledger) recording
rows returned, server `rows_read` per query, and whether the recursive form survives at
ledger-realistic chain lengths; the depth/step bound the statement finally ships with is
whatever that measurement supports, written back into this spec at the t5 gate. Until then
every bound in §4.3 is a placeholder, labelled as such — inventing one here would repeat the
error revision 1 made with its one-step rule. Recursion safety in the shipped statement is a
hard depth stop in the CTE itself (a malformed cyclic chain must terminate in SQL, not just
in the client walk).

**Canonical disagreement → resend.** The fold accepts some rows the SQL canonical test rejects
(a `+`-prefixed `recorded_at` parses in `parse_recorded_ns` but is not digits-only) and vice
versa — 2a's archived check exists for exactly this. For the tree: after the display fold, if
any stage row's walk stops at a declared parent that a lifecycle row names but neither the
answer nor the tree rows contain, the trip's reading cannot be trusted → `resend = true`. The
wide second trip (which 2a already re-runs without the archived condition and with stage 2
ungated) additionally runs the tree statement **ungated**: every entry named by any canonical
`parent` event or naming one, with full supersession chains, component-wide. At most two
trips, as today.

Statement kind label: `tree`, added to the statement-kind list `memory.md` documents and to
`refused_statement`'s labels in the same ticket (t5). Kind/type canonicality for `parent`/`tag`
rows themselves lands earlier, in t1 (§1) — the statement only *reads* canonical rows.

**Cost, stated as 2a states costs:** rows returned grow by the hits' tree neighbourhood and
their chains, not by the ledger; on today's ledgers (no `parent` events) the statement returns
zero rows and the trip is byte-identical in cost. The t5 measurement replaces this paragraph's
arithmetic with readings before D6 freezes. D5 asks the owner to ratify exact-over-cheap on
this mechanism; the alternative (declared parent only, no walk, no tree statement) is priced
there.

The whole-ledger paths (suspect-screen escalation, >100-term single query, `status`, `list`,
write verbs) need no tree statement: they already hold every row (`Searched.tree` is built
from the same ledger there), and `tag_matches` / `effective_parent` run unchanged over them.

### 4.4 Replay (`cort-evals recall-sql`)

- **Without `--tag`, nothing changes.** The replay's contract — the search answers what the
  whole-ledger read answers, ids in order and the partial flag — is untouched, and the
  equality gate is re-run before 2b ships exactly as 2a re-ran it (114/114 equal on the
  2026-11-16 replay after the anti-join fix; phase-2 spec §"Tests and the gate").
- **With `--tag`, the eval gains cases:** `select_whole_with` and `select_search_with` both
  take the tag filter (one new parameter each, threaded through `SearchRequest` into
  `select_visible`'s pool cut *and* the trip's resend decision — the same helper,
  `tag_matches`, on both sides), and the replay report grows a per-filter group comparing the
  two selections on a throwaway ledger copy seeded with parent/tag events (the ticket builds
  the fixture; no real ledger row is written for the eval). A filter that matches nothing is a
  group with zero hits on both sides and still counts as equal; a filter over derived tags
  (`machine=`, sourced `source=` — never an unsourced entry's synthetic path, §4.2) is one of
  the seeded cases. One seeded case exists solely for the stage-2 gate: stage 1 matches only
  entries the tag excludes, a partial candidate carries the tag — the search must resend
  ungated and return it (a13).
- **What the eval reports stays what it reports.** `recall_sql`'s report today carries
  queries/equal/groups with rows, trips, ms and `server_rows_read` — it prints **no statement
  kinds** on the success path, and 2b does not change that. The `tree` statement is proven by
  the seeded selections (a hit whose ancestor matches no term still gets its exact `path` —
  a18's fixture, replayed through the selectors) and by unit tests on a refusing fake
  transport asserting the `tree` label in `refused_statement` output (t5), not by an eval
  field. Rows-read is reported, not gated, for the tag groups — §4.1 accepts that cost openly;
  the gates are selection equality and trips ≤ 2, plus t5's tree measurement (D6).

## 5. Output

Byte-identical when nothing in 2b applies — the rule 1a and 2a each kept. Every new field is
absent (not `null`, not empty) when it does not apply, following `MemoryHit.lifecycle`'s
convention (`memory.rs`: healthy hits carry none).

### 5.1 Layer 2 (content recall hits)

Each hit gains, when applicable:

- `parent`: the **effective** parent's key (§2.3 — after supersession follow and visibility
  walk), present only when an effective parent exists. Never the declared parent whose key
  would mislead.
- `children`: the number of **visible** entries whose effective parent is this hit, present
  only when > 0. Visible means active and not hidden in the same fold; a child that is itself
  parentless-by-walk (its effective parent is an ancestor, not this hit) does not count here
  — it counts at the ancestor it actually attaches to.
- `tags`: the entry's user tags as an object (`{"area": "deploy", …}`), keys sorted (the
  fold's `BTreeMap` gives this for free), present only when non-empty. Derived tags are filters
  only and are not shown — `machine`/`source` are already on the hit as `recorded_machine` /
  `source` where they apply.

No field changes order, and `matched_terms`, `matched_queries`, `evidence_status`, `lifecycle`
keep their exact meanings. `--all` hits for hidden entries carry `parent` by the same walk
(their own visibility does not affect their parent's) and `children` by the same count.

### 5.2 Layer 1 (`--keys`)

Each hit gains, when it has an effective parent:

- `path`: ancestor keys root-first, joined with `" > "`, ending in the hit's own key —
  `"deploy > deploy option b"`. A root hit has no `path` field (byte-identical to 2a).

`--keys --lean` is **unchanged**: five TAB-separated fields, exactly as shipped, `path` is
JSON-only. The lean contract ("exactly five fields, none empty") is worth more than the path
in lean; an agent that needs the tree asks JSON. The `next` line gains the `--tag` flags when
given (§4.2) and nothing else.

### 5.3 `review`

- A due item gains `parent` (effective parent's key) when one exists — the reviewer settling a
  short-term expiry should see the subtree it would promote into. The settling commands do not
  change: `promote` is suggested bare (no `--parent` suggestion), because review settles dues,
  it does not reorganise the tree.
- `--all` gains **`parentless`**: **visible, active** entries with a declared parent but no
  visible ancestor (§2.3 walk finds none), one object each `{id, id_ref, key, state,
  declared_parent}` sorted by id, beside the existing `hidden` / `superseded` / `orphans`
  sections. Scope is pinned so the sections cannot double-count: a hidden parentless entry is
  already in `hidden`; a superseded one cannot be an entry-state at all (its events sit in
  `superseded`). It is **not** folded into `orphans`, which already means "event naming an
  entry the ledger does not have" (§10, contradiction 3). Lean `--all` adds one line per
  parentless entry in the existing section-line shape —
  `parentless\t<id_ref>\t<state>\t<key>\t<declared_parent id_ref>` — no empty field is
  possible: the section's definition guarantees a declared parent.

### 5.4 SessionStart: unchanged, deliberately

`hook-recall` gains no tag filter, no parent path, and no cap change:

- The caps (20 entries / 6000 bytes) are a *display budget for a cold start*, measured and
  argued in 1a; 2b changes neither the budget nor what competes for it. A parent path on every
  listed entry would spend bytes on structure the session has not asked about, at the moment
  the budget is tightest.
- Tags and parents are *targeted-recall* instruments (§4, §5.1–5.2): an agent that knows a tag
  or a subtree asks for it. SessionStart's job — newest visible, due last, weekend line — is
  already specified and shipped; 2b does not reopen it.
- The lifecycle read at SessionStart already returns the rows 2b folds; if a future phase wants
  a SessionStart tree line, it argues for bytes then, with measurements, not by inheritance.

## 6. Back-compat and migration

- **No Turso schema change.** No new table, no new column, no index. `parent`/`tag` are JSON
  fields on existing lifecycle rows; rows written before 2b simply lack them.
- **Rows before 2b are roots and untagged.** Every pre-2b entry has no declared parent and no
  user tags; its effective parent is none, its `path`/`parent`/`children`/`tags` fields are
  absent, and a `--tag` filter matches it only through derived tags. No migration write, no
  backfill — the same "migration is a read rule" stance as the parent spec's tiers.
- **Old builds** decode `parent`/`tag` rows as `Unknown` (inert, kept in history) and never
  read the table's new fields; hidden-entry behaviour is unchanged from 1a's old-build note.
  A downgrade loses nothing stored; it loses only the reading.
- **Enabled/disabled:** §2.1. Switching lifecycle `off` hides tags/parents exactly as it hides
  states (the fold carries no entries); switching back `on` restores them, events still applied
  from the earlier run — 1a's rule, extended unchanged.
- **Subset reads:** §4.3. In the search path a missing ancestor/successor the lifecycle rows
  name is a resend trigger, not a silent stop; only in the wide trip's answer (or a
  whole-ledger read, where nothing is missing) may a walk end at an absent row, and there it
  claims nothing beyond it and never errors. This is 2a's subset rule (`Scope::Subset`)
  applied to the tree, and parity with the whole-ledger fold is a test, not a hope (§8, t5).

## 7. Usage rows

Counts only, never text (the house rule):

- `cort memory parent`: `outcome` as §3.3, beside the existing lifecycle fields.
- `cort memory tag`: `outcome`, `tags_set`, `tags_removed` (names actually changed; an
  `unchanged` call reports 0/0).
- `cort memory record --tag`: the existing record row gains `tags_set` (0 when the flag is
  absent — left out, per the absent-not-zero convention for fields that do not apply).
- `cort memory recall` with `--tag`: the recall row gains `tag_filters` (the number of
  `--tag` flags). No tag names or values are ever recorded — the usage row already records no
  query text, and 2b does not change that.
- Tag/parent refusals ride the existing lifecycle refusal path (`memory_tag_invalid`,
  `memory_parent_invalid`, `memory_parent_cycle`, `memory_tag_reserved` codes in the detail);
  `lifecycle_error` in `main.rs` needs the new codes only to the extent its per-code next-step
  sentences enumerate them — each new refusal message already names its next step in the
  `refuse()` text, as 1a's do.

## 8. Tickets

One implementer per ticket, reviewed by someone else, full gate per ticket, in the repo's
usual order. `cort-evals recall-sql` re-run is t6's gate, not an afterthought.

| ticket | what | files | depends |
|---|---|---|---|
| t1 | Fold: `Kind::Parent`/`Kind::Tag` + `parent`/`tag`/`value` fields, `KNOWN_KINDS` **and** `canonical_lifecycle_sql` kind/type lists together (§1), `has_required_entry`, `EntryState.parent`/`tags`, `allowed()` gains Parent/Tag for visible states only (§2.1), global cycle-refusing parent pass (§2.2), `effective_parent` + successor walk moved into `memory_lifecycle.rs` (one owner, `lifecycle_store` calls it), `new_event` → `pub(crate)` + digest payload framing (§1), `alias_remove_with` crossing check gains `event.parent` (memory_store.rs today chains only `entry`/`superseded_by`) | `memory_lifecycle.rs`, `memory_search.rs` (canonical list only), `lifecycle_store.rs` (digest, walk call site), `memory_store.rs` (alias crossing), tests in `memory_lifecycle.rs` | — |
| t2 | Write verbs: `parent`, `tag` (mixed set/remove grammar §3.1), `promote --parent` (sequenced writes, named partial commit §3.1); §3.2 validation (bounds as placeholders, reserved names, duplicate-name refusal, target checks, write-time cycle/depth walk); `unchanged` no-ops; JSON/lean outcomes (§3.3); refusal + partial-commit codes; `main.rs` memory help string gains `parent|tag` in the same ticket the verbs land (it must not lag a release) | `lifecycle_store.rs`, `main.rs` (parser, help string, `lifecycle_emit` reuse), tests `memory_lifecycle.rs` (integration) | t1 |
| t3 | `record --tag`: validate-first (incl. switch-off refusal writing nothing), entry-first gated tag writes, partial-commit error shape + `tags_set` (§3.1, D3); `resolve` explicitly unchanged | `memory_store.rs` (record path), `main.rs`, tests `memory_ledger.rs` | t2 |
| t4 | Recall `--tag` filter + hit `tags`: `tag_matches` (single owner), `tags` on **`SearchRequest`** threaded into every trip and into `search_trip`'s resend decision (§4.1.3), pool cut before `select_terms` incl. partial pool, `RecallRequest.tags`, `MemoryHit.tags`, layer-1 `tag_filtered` field + lean status line + `shell_quote`d flags in `keys_next` (§4.2), whole-ledger path parity. (`parent`/`children` are **t5** — they need the tree.) | `memory_lifecycle.rs` (`tag_matches`), `memory.rs` (hit field, pool cut), `memory_store.rs` (`SearchRequest`/`RecallRequest`, trip resend, `keys_next`), `main.rs` (parser), tests `memory_recall_lifecycle.rs`, `memory_search.rs` | t1 |
| t5 | Tree display: `Searched.tree` separate ledger + display-union fold (§4.3), tree statement (recursive ancestor/children/full-supersession chains scoped to stage rows, ungated wide form on canonical-disagreement resend), `tree` kind label + refusing-transport label test, **TursoDB measurement step** (throwaway copy: rows returned, `server_rows_read`, recursive-CTE survival at realistic chain lengths → shipped bound + D6 freeze), `MemoryHit.parent`/`children`, layer-1 `path`, subset-parity tests (a12/a18 incl. two-step chain), `review` `parent` + `parentless` (§5.3) | `memory_search.rs`, `memory_store.rs` (trip, `Searched.tree`, labels), `memory.rs` (hit fields, path), `lifecycle_store.rs` (review), tests `memory_search.rs`, `memory_lifecycle.rs` | t4 |
| t6 | Evals: `select_*_with`/`SearchRequest` tag parameter, seeded parent/tag fixture, `--tag` replay groups incl. derived tags and the gated-stage-2 resend case, no-`--tag` 114/114 regression gate (§4.4) | `evals/src/recall_sql.rs`, `memory_store.rs` (selector signatures), `evals` tests | t4, t5 |
| t7 | Docs: `docs/memory.md` lifecycle + recall sections, AGENTS.md lifecycle paragraph, skill | `docs/memory.md`, `AGENTS.md`, `skills/cort/SKILL.md` | t2–t6 |

Ordering: t3 after t2 (it reuses t2's validation); t5 after t4 (same pool cut); t6 after t5
(the tree statement is part of what the replay grades). t2 and t4 both touch
`memory_lifecycle.rs` — sequential, t2 first.

## 9. Acceptance cases

Each case names its ticket. "Byte-identical" means against the pre-2b answer on the same
ledger, the test 1a and 2a both carry.

| # | case | ticket |
|---|---|---|
| a1 | Entry with no parent/tag events: root in every read; all new fields absent; byte-identical recall/`--keys`/`review` | t1, t4, t5 |
| a2 | `promote --parent`: refused parent/promote writes neither event; second-write failure after promote landed is the named partial commit (`memory_parent_not_recorded`, detail says promoted/not-written, completing command named) | t2 |
| a3 | `parent --none` clears; setting the standing parent is `unchanged`, nothing written | t2 |
| a4 | Parent target superseded/hidden/short-term/self: refused, code named, nothing written | t2 |
| a5 | Depth wording, boundary both sides: a 16-ancestor chain (≤16 ancestors for the child) is accepted; setting a parent that would give the child a **17th** ancestor is refused; write-time cycle (A→B→A) refused `memory_parent_cycle` | t2 |
| a6 | Racing parent events: A→B₁ stands, B₁ superseded by B₂, then B₂→A — the fold pass (successor-aware, §2.2) keeps the earlier two and skips B₂→A as inert history; no read loops. Plus the plain A→B/B→A race | t1 |
| a7 | Tag set/remove round-trip; latest-per-name wins; removing an absent name changes nothing for that name; a tag event landing while hidden is inert in the fold and frozen out even after restore (§2.1) | t1, t2 |
| a8 | Tag validation, each refused before any write: blank name (`--tag =x`), empty value (`x=`), whitespace in name (`"a b=1"`), control char, 33-byte name, 65-byte value, duplicate name in one call (`a=1 a=2`, set+remove same name); `machine=`/`source=`/`harness=` refused `memory_tag_reserved`. (`=` *in* a set-name is unreachable — first-`=` split, §3.2 — so no such sub-case; it is tested via `--remove 'a=b'` instead) | t2 |
| a9 | Name case: `Area=x` then `--tag area=x` matches; value case: `--tag area=X` does not | t2, t4 |
| a10 | Two same-nanosecond tag events on one entry (`record --tag a=1 --tag b=2`): distinct ids (pinned framing §1), both tags stand; set-vs-remove of one name at one instant also differ | t1, t3 |
| a11 | Archive a parent: child shows grandparent as effective parent; restore the parent: child points at it again; no events written by either read | t1, t5 |
| a12 | Parent superseded twice (P₁→P₂→P₃ active, declared parent is P₁): child follows the **full** chain to P₃ — the fixture that fails if tree rows are merged into the selection ledger or fetched one step (P₁ alone reads active there) | t1, t5 |
| a13 | `--tag` filters full-term hits, partial candidates, layer 1, and every `--also` query; `--all` keeps hidden entries filterable with their frozen tags. Plus the gate case (§4.4): stage-1 hits exist but every one is tag-excluded → the trip resends ungated (tags in `SearchRequest`, resend decision tag-aware) and a tagged partial candidate is returned; trips ≤ 2 | t4 |
| a14 | Derived tags: `machine=`/`source=` match on enabled and disabled projects; untagged legacy rows match neither; an **unsourced** entry matches no `source=`/bare `source` (its stored `.cort-unsourced/{id}` path never filters) | t4 |
| a15 | `--tag` miss, mechanically: layer-1 report carries `tag_filtered: true` only in this case; `render_keys_lean` on a crafted report with it prints `no hits with tag filter` (unit), an integration `--keys --tag` miss prints the same and no `tag_filtered` field appears when hits exist; `next` line reproduces the flags through `shell_quote` (value containing `"`/`$` survives round-trip) | t4 |
| a16 | Layer-1 `path` is root-first ancestor keys ending in own key; root hits have no `path`; `--keys --lean` still exactly five fields | t5 |
| a17 | Layer-2 `children` counts visible effective children only (hidden child, and child re-parented past this hit, excluded) | t5 |
| a18 | Subset parity: effective parent, `path`, `children`, tags for every search hit equal the whole-ledger fold's, on a ledger whose ancestors/children/successors do not match the query; tree rows provably absent from the selection pool (a non-matching superseded ancestor not returned as a hit); trip count ≤ 2; canonical-disagreement fixture (`+`-prefixed `recorded_at` on a parent event) triggers the ungated wide tree resend (§4.3) | t5 |
| a19 | `review`: due item shows effective `parent`; `--all` `parentless` lists exactly the visible active declared-parent/no-visible-ancestor entries of the fixture (named count in the test), a hidden parentless entry appears only under `hidden`, and no parentless entry appears under `orphans`; lean parentless lines match the §5.3 five-field shape | t5 |
| a20 | Replay: no-`--tag` selections equal baseline (114/114 gate re-run); seeded `--tag` groups equal on both selectors incl. derived-tag and gated-resend cases; the eval report gains no statement-kind field (§4.4) — `tree` labelling is pinned by t5's refusing-transport unit test instead | t6 |
| a21 | Disabled project: `parent`/`tag` verbs refuse `memory_lifecycle_off`; `record --tag` refuses the same **and writes no entry**; user-tag filter matches nothing; derived-tag filter still matches; SessionStart output byte-identical | t2, t3, t4 |
| a22 | Old-build shapes, simulated not binary-swapped (no pre-2b binary is built or needed): the same `parent`/`tag` bodies under a future-kind string decode `Unknown`, inert and uncounted via the existing classify path; under their real kinds in a 2b build they apply; a malformed `parent`/`tag` row (wrong field types per §1 canonical rules) is skipped and counted unreadable on both the fold and SQL sides | t1 |
| a23 | `record --tag` gating: entry insert ignored (chain taken) → error as today **and zero tag events in the lifecycle table**; entry landed + tag write failed → entry stands, `memory_tag_not_recorded` names written/missing tags and the completing `tag` command, which then succeeds idempotently; `resolve` has no `--tag` (clap refuses it) | t3 |
| a24 | Alias coupling: removing an alias that would separate an entry from its declared parent (event `parent` names an id in another component) is refused `alias_in_use`, like `entry`/`superseded_by` today; with no parent events, alias removal behaves as today | t1 |

## 10. Where the sketch (and the tasking) contradict shipped code

Settled in place above; listed here so external review can check the list is complete.

1. **No `harness` on entries.** The sketch's derived tags include `harness`, but `MemoryEntry`
   (`memory.rs`) carries `recorded_machine`/`recorded_machine_source`/`source` and no harness —
   only lifecycle *events* carry `harness`, and an entry's recording harness is not recoverable
   from them. Derived set ships as `machine` + `source`; `harness` stays reserved (§3.2, §4.2).
2. **No existing key/claim length bounds.** `memory::validate` refuses only blank keys/claims;
   there is no byte cap to be "consistent with". The 32/64-byte tag caps in §3.2 are new,
   **unmeasured placeholders** in the `--note` (300) / `--quote` (600) family — labelled as
   such wherever they appear, and frozen only under the measurement rule in D6 (the repo's
   measured-budget rule applies to numbers that sit against limits; a cap nobody measured is a
   guess wearing a limit's clothes).
3. **`review` orphans already means something else.** `view.orphans` is "events naming an entry
   the ledger does not have" (1a). The sketch's "children left with no ancestor are listed in
   review as orphans" would collide; 2b names them `parentless` (§5.3).
4. **"Long-term" is two states.** The fold distinguishes `long_term` from
   `forgetting_candidate` (same base, due). §3.2 admits both as parent targets; the sketch's
   one word does not decide it.
5. **Kind lists are hardcoded in two places.** `KNOWN_KINDS` (`memory_lifecycle.rs`) and
   `canonical_lifecycle_sql` (`memory_search.rs`) each enumerate the six 1a kinds — the SQL
   one with per-field type tests (`$.recorded_at` digits-only, `$.entry` text), which 2b
   extends to `$.parent`/`$.tag`/`$.value` (§1). Adding `parent`/`tag` to one list without the
   other makes the SQL screen and the client fold disagree about readable rows — the class of
   bug 2a's archived check exists to catch. Revision 1 split the two lists across t1/t5;
   revision 2 lands both in t1, with §4.3's resend check covering the residual
   canonical-vs-fold disagreements (sign-prefixed `recorded_at` and kin).
6. **Event-id digest collides for multi-tag writes** (§1): kind+entry+machine+instant only.
   Two tag events in one `record --tag a=1 --tag b=2` batch would share an id and one would be
   lost to `INSERT OR IGNORE`. Fixed by digesting the payload for the new kinds.
7. **The sketch's output is not computable from its own sketch.** Layer-1 `path` and layer-2
   `children` need ancestor/child/successor rows a 2a search trip does not return; §4.3's tree
   statement is the addition that makes the sketch's output honest under subset search.
   Revision 1's version of it (one-step successors, rows merged into the selection ledger)
   was wrong — a lone fetched superseded parent reads active (`memory.rs` `active_entries`)
   and pollutes selection — and revision 2's separate-ledger/full-chain mechanism replaces it.
8. **Partial-fallback interaction is unspecified in the sketch.** "Tags filter results" does not
   say whether partial candidates must carry tags; §4.2 decides yes (the filter cuts the pool,
   before selection, as hidden-cutting does) — the alternative (filter only full-term hits)
   would let partial candidates resurrect entries the caller excluded by tag.
9. **`--keys --lean` is exactly five fields** (`render_keys_lean`): the sketch's path cannot
   join lean without breaking a shipped, documented contract (§5.2).

## 11. Calls for the user to check

Six calls need the owner's ruling before implementation (D6 arrived with revision 2's
redesign). Each carries a recommendation; the alternative's cost is stated so the ruling is
informed, not just recorded.

1. **D1 — Tag event shape: delta per name (recommended) vs whole-set replace.**
   Recommended: one `tag` event per `(name, value)` change and per removal (§1); concurrent
   machines tagging *different* names merge in the fold for free, and the only race is two
   writers on the *same* name, where latest-in-fold-order wins — visible and undoable.
   Alternative: one event carrying the entry's whole tag set. Cost: two machines adding
   different tags concurrently each write a whole set, and the later silently deletes the
   earlier's tags; every add also restates (and can resurrect) removals another machine made.
   Whole-set is fewer rows in the common single-writer case and wrong in exactly the
   cross-machine case this ledger exists for.
2. **D2 — Multiple `--tag` flags: AND (recommended) vs OR.**
   Recommended: AND (§4.2) — `--tag` is a narrowing instrument; `area=deploy --tag env=prod`
   means "deploy entries in prod". Alternative: OR. Cost: a two-flag filter matches the union,
   which is broader than either flag alone — the opposite of why a caller adds a second flag —
   and "entries tagged deploy **or** prod" is already expressible today as two `--also`
   queries with one flag each. AND costs nothing expressible.
3. **D3 — `record --tag` in 2b (recommended yes, gated as §3.1) vs tag-verb-only.**
   Recommended: ship it, gated entry-first (§3.1: validate incl. switch-off before any write;
   tag events only after the entry insert landed; a late failure is a named partial commit
   with the completing command). Tagging at the moment of recording is when the tag is known;
   a separate verb is a second step an agent must remember, and un-tagged entries are silent
   (absence reads as "no tag", not "forgot"). Cost of shipping: t3 must pin the
   chain-taken-produces-no-tags and partial-commit cases (a23) against the record path's
   ignored-insert errors. Cost of deferring: entries recorded tagless, filtered out later,
   with no signal why. (External review's verdict: agree-after-fixes — the gating in §3.1/a23
   is the fix.)
4. **D4 — Standalone `parent` verb in 2b (recommended yes) vs promote-only.**
   Recommended: ship both (§3.1). `promote` is allowed only from short-term states (1a's table),
   so promote-only would freeze the parent of every long-term entry forever — including a
   parent chosen hastily at promotion week. Cost of shipping: one more small verb on 1a's
   existing machinery. Cost of deferring: re-parenting a wrongly-parented long-term entry
   needs an archive/restore cycle or a code change later, under worse conditions.
5. **D5 — Exact effective parent/children via a separate tree fetch (recommended) vs
   declared-only display.** *(Mechanism redesigned in revision 2; the exactness verdict is
   unchanged, the drafted mechanism — one-step successors merged into the selection ledger —
   is withdrawn: it breaks two-step chains and pollutes selection, §4.3.)*
   Recommended: §4.3 as redrafted — tree rows in their own `Searched.tree` ledger, scoped to
   the stage rows, with **full** supersession chains fetched, display folded over
   answer ∪ tree — so ancestor path, effective parent after the §2.3 walk, and
   visible-children counts are *exact*, at the price of one more statement per trip returning
   zero rows while no parent events exist. Alternative: declared-parent-only display, no walk,
   no extra statement. Cost: after a parent is archived or superseded — the normal life of
   this ledger — the shown parent is a hidden or dead entry, and `children` counts children
   the walk already moved elsewhere. That is a number that misstates, which this repo's rule
   ("say what was not read") exists to forbid. Declared-only is cheaper in rows-read and more
   expensive in trust; the owner is asked to ratify buying trust. The *bound* on the fetch
   (chain depth the recursive statement walks) is not asserted here — t5 measures it on
   TursoDB and D6 freezes it.
6. **D6 — Freeze point for the unmeasured numbers (new in revision 2).**
   The 32/64-byte tag caps, the 16-ancestor cap, and the tree statement's chain bound are
   placeholders until measured. t5's measurement step (throwaway TursoDB copy, 2a-replay
   style) returns: tree rows returned and server `rows_read` per query at realistic chain
   lengths, and whether the recursive CTE form survives TursoDB at all. **Freeze rule:** no
   number ships on assertion — each placeholder is either replaced by its measured value in a
   spec amendment at the t5 gate, or the owner explicitly accepts it as a stated guess with a
   revisit trigger. Cost of the freeze point: t5 grows a measurement step and the spec gets
   one amendment round. Cost of skipping it: limits tuned against nothing, which this repo
   has paid for before (AGENTS.md, time-budget paragraph).
   **t5 verdict (2026-12-14, measured read-only on i51149R3050 against the shared TursoDB;
   cortexyoung component: 255 memory rows, 0 lifecycle rows).** The shipped tree statement
   (materialized edges, path-guarded recursion) at the frozen bound, broad probe `deploy`:
   174 rows returned, 65,237 server `rows_read`; `deploy plan`: 179 rows, 67,030; wide form
   (no parent events yet): 0 rows, 1,667. Generated recursive chains survive to 128 edges
   (129 rows_read); a synthetic 32-edge tree-shaped traversal ran clean (33 rows_read); the
   longest directed supersession path observed in the component is 94 edges. Two first-cut
   shapes were measured and rejected en route: unmaterialized edges re-evaluated per step
   (4,921,388 rows_read for the same broad probe) and dedup-on-`(id, depth)` recursion
   re-expanding every node at every depth (1,013,107). Frozen: the tree depth stop is 256
   (>2x the longest observed chain; a safety bound, not a semantic cap). Ratified as stated
   guesses with revisit triggers at their constants: the 16-ancestor cap (engine headroom
   is not the binding constraint) and the 32/64-byte tag caps (zero tag events observed, so
   nothing nears either cap).

Everything else above — caps, case rules, reserved names, lean shapes, usage fields, ticket
cuts — is specified here as a position for external review to attack, in the usual way: a
finding against a position is settled by amending the position, not by leaving a choice to the
implementer.

## 12. Revision 2: external-review findings and where they are settled

Review: agy (gemini-4-hydrogen-xhigh), needs-rework. Every finding was verified against the
code before adoption; none was rebutted — four were confirmed as drafted-wrong and redesigned.

| finding | settled |
|---|---|
| B1 non-atomic multi-writes leak orphans / partial commits silently (§3.1, t2–t3) | Entry-first gating for `record --tag` (tags only after the insert landed; chain-taken writes zero tag events); sequenced writes + named partial commits for `promote --parent` and `record --tag`; switch-off and JSON/error shapes specified per path (§3.1, §3.3, a2/a21/a23) |
| B2 gated stage 2 ignores `--tag`; tags only on `RecallRequest` (§4.1–4.2, t4) | `tags` on `SearchRequest`, threaded into every trip; resend decision applies `tag_matches` before `recall_selection_in` (§4.1.3, §4.2, a13, a20) |
| B3 one-step tree merged into `Searched.ledger` breaks chains, pollutes selection (§4.3, D5) | §4.3 redrafted: `Searched.tree` separate, scoped to stage rows, full supersession chains, display-only union fold, canonical-disagreement resend; bound measured in t5, frozen via D6 (a12, a18) |
| B4 fold precedence, successor-blind cycle pass, depth wording (§2.1–2.3, §3.2) | `allowed()` gates Parent/Tag to visible states in `apply` (hidden ⇒ inert, frozen); cycle pass walks successors; superseded declared parents stored verbatim; one depth wording ("at most 16 ancestors") in §2.2/§2.3/§3.2/a5 (§2.1, §2.2, a6, a7) |
| S5 unsourced `source` is synthetic non-empty | Derived `source` requires `!unsourced && !source.is_empty()` (§4.2, a14) |
| S6 `KNOWN_KINDS` vs canonical SQL split across t1/t5 | Both lists + `$.parent`/`$.tag`/`$.value` typing in t1 (§1, §10.5); tree resend check (§4.3) |
| S7 couplings: alias crossing, ticket of `parent`/`children`, help lag | `event.parent` in t1's alias check (a24); `MemoryHit.parent`/`children` move t4→t5; help string in t2 |
| S8 digest framing, `new_event` private | `pub(crate)`, pinned `\0` framing with `\x01` absence marker (§1); duplicate names per call refused (§3.2, a8) |
| S9 untestable a8/a15/a19–a22, mixed grammar, `resolve --tag` | a15 via `tag_filtered` + renderer unit test + `shell_quote` round-trip (§4.2); a8 reworked (`=`-in-name unreachable, tested via `--remove`); a22 simulated-old-build stated; a19 scope/lean pinned, "26/26" struck (§5.3); a20 eval change specified as *no* new kind field (§4.4); mixed set+remove grammar/outcome/counts (§3.1, §3.3); `resolve --tag` explicitly out (§3.1, a23) |
| N10 unmeasured bounds; stale 109/109 | Caps/depth/tree bound labelled placeholders with D6 freeze rule (measurement step in t5); baseline corrected to 114/114 (§4.4, §10.2, D6) |

D-verdicts recorded: D1 agree, D2 agree, D3 agree-after-fixes (B1 gating is the fix), D4 agree,
D5 disagree-as-drafted → redrafted §4.3 mechanism, exactness retained (§11 D5).
