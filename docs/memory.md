# Project memory owned by cort

`cort memory` stores reviewed project claims for later Claude Code, Codex, and other harness
sessions. It uses the existing `project_memory(project, id, body)` Turso table and the same
normalized Git origin project key as the earlier ClaudeCat client. A correction retains the old
entry and explicitly supersedes it. Recall reports whether each cited source file still has the
same bytes; a matching hash is not proof that the claim follows from its source line.

Memory credentials, upload state, and locks live under `$CORT_MEMORY_DIR` or
`${XDG_DATA_HOME:-$HOME/.local/share}/cortexyoung/memory`. This directory holds
durable local data, separate from `CORT_CACHE_DIR`'s rebuildable code indexes. The ledger
is read and written directly in the shared database. Each machine must configure the same Turso URL and token;
`remote: ok` says this invocation read the shared database. `CORT_MEMORY_PROJECT` can override
Git origin for a project without one; the earlier `CLAUDECAT_MEMORY_PROJECT` spelling is accepted during migration.
Manual memory commands and notes upload use `CORT_COLLECT_NET_TIMEOUT_SECS` (default 120 seconds)
as their network deadline; `hook-recall` has its own 12-second deadline (3.5 seconds of it for name resolution, connect and TLS) inside the 15-second limit its harness entry carries.
`notes upload` waits up to `CORT_MEMORY_LOCK_WAIT_SECS` (default 30 seconds, fractions allowed) for `memory.lock`; `list` and `show` read the shared database without that lock.

The shared ledger database is `harnessuse` (`turso://harnessuse-yanggf8.aws-ap-northeast-1.turso.io`,
native TYPE Turso; measurement lives in `cort-measure`); mint its token with
`turso db tokens create harnessuse`. Older credentials name `cortex-v5` on a different account;
that database carries a code-index `chunks_fts` table that blocked the old sync engine (fts5).
Use `harnessuse` for this ledger — see
`docs/2026-10-19-memory-deployment-harnessuse.md`.

## Move an existing machine

The old ClaudeCat credential file can be imported without printing its token:

If that machine has writes still pending in ClaudeCat's old replica, run the old
`claudecat memory sync` before upgrading ClaudeCat to the forwarding version.
The config import transfers credentials, not unsynced local rows.

```sh
cort memory import-config --from "$HOME/.local/share/claudecat/turso-memory.json"
cort memory check --root .
cort memory status --root .
```

If `CLAUDECAT_DATA_DIR` was customized, use its `turso-memory.json` path. The import creates
a private cort config; it does not delete ClaudeCat's files or copy remote rows.
`cort memory check` reads the shared database and reports its project id, total and active entry
counts, and conflicts. To configure a new machine, pass the token only through stdin:

```sh
cort memory configure --url <Turso URL> --token-stdin
```

`cort memory status` reports the project id, database URL, `remote: ok`, total and active entry
counts, and conflicts; `global_entries` counts the active entries in the global-lessons namespace
(below), never folded into this project's counts. A failed read returns an error with `remote: <kind>` instead.
Run it on each machine before switching agent instructions. A successful read confirms access to
the shared database; it does not establish agent answer quality.

## Harness notes

On a Claude Code private-memory save, the edit hook records a classification of the save in its usage row (`qualifying_project` / `qualifying_feedback` for those frontmatter types, `type_*` for the rest). It always outputs `{}`; the prompt to record a project fact or correction was removed on 2026-12-07. Classification requires memory configuration but does not require notes opt-in; `MEMORY.md` is excluded.

The edit hook kicks `cort memory notes upload --background` for Claude Code memory files; a used machine also kicks it every `CORT_NOTES_UPLOAD_INTERVAL_SECS` (default 1800 seconds). `CORT_NOTES_UPLOAD_DEADLINE_SECS` bounds a background run (default 600 seconds). Hooks never wait for network work. Each pass appends a JSON line to `memory-upload.log` under `CORT_MEMORY_DIR` (or the default memory data directory).

`cort memory notes` is opt-in per project per machine. After `notes opt-in --root .`,
`notes upload` uploads Claude Code `projects/*/memory/*.md` files for opted-in projects.
Its private `notes-uploaded.json` file records each uploaded note's full key and SHA-256. A normal upload plans from this file without reading the remote notes table; if the file is missing or invalid, upload reads this machine's rows once to recover tombstones. Failed recovery is reported as `tombstones_unknown` and retried on the next upload. While the old
replica directory still exists, an older `cort` on the same machine may write these rows without
updating the file, so every upload reads this machine's rows instead (`state: rebuilt_legacy_replica`).
The file cannot tell that it was restored from an older copy: a note deleted after that copy was
made gets no tombstone. Delete `notes-uploaded.json` instead of restoring it; the next upload
rebuilds it from the remote.
The same applies after the shared database is recreated: the file still lists the old uploads, so
only edited notes would return until it is deleted.
The secret screen is coarse and fail-closed; it is not a privacy guarantee. Run
`cort memory notes upload --dry-run` to list what would be uploaded before uploading.
Claude Code's SessionStart context lists up to 15 unreviewed note names from other machines for this project, without their bodies.
With memory configured and no `CORT_MEMORY_PROJECT` (or legacy `CLAUDECAT_MEMORY_PROJECT`) override, `hook-recall` records `no_project` when the cwd is not inside a Git repository or the repository has no origin remote: there is nothing to identify a project by, so it makes no network request, prints nothing to stdout, and writes one usage row. Any other Git error (git missing, an unreadable repository, or an unusable remote URL) is recorded as `failed`, as is an absent/unparseable payload or a configuration read error. A ledger that is read but does not decode (an integrity error such as an invalid body, an empty key or claim, an invalid supersession, a missing predecessor, or one id with two contents) records `ledger_invalid` and injects ``cort memory: the shared ledger has an integrity problem (<message>); run `cort memory status` to see it, and do not trust recall's silence until it is fixed`` (the message is cut at 300 bytes), instead of the `remote_unreachable` notice; a SQL error on the ledger statement stays `remote_unreachable`.
Its usage row carries `stall` on `remote_timeout`/`remote_unreachable`/`watchdog` (the last network phase reached -- or `budget` when the deadline left too little time to send a request, with the previous request's timings if any -- and completed/current phase milliseconds), or `net` on successful remote reads, including `ledger_invalid` (the read succeeded; the ledger did not decode) (`dns_ms`, `connect_ms`, `tls_ms`, `response_ms`). Both are absent when no request reached DNS, except that a `budget` stall is recorded even before the first request. Normal returns write one row; when the watchdog wins, it instead attempts one `watchdog` row on a separate thread, with at most 300 ms to finish before process exit. It uses the harness/model already parsed by the main thread, or harness `unknown` if those fields are not yet available, without reading stdin. A stalled or failed usage write can still leave no row; the process envelope is 13.2 s, inside the 15 s hook limit.
`cort usage` reports `stall_phase` counts and each `net` phase's sample count, p50, p95 and max milliseconds under `hook_census.hook-recall`, including in lean output.

## Review, record, recall

```sh
cort memory record --key 'deployment option' --claim 'Option B is current' \
  --source docs/decision.md --line 12
cort memory record --key 'ap101-index' --claim 'wait DBA formal index' --waiting-until 2026-12-11
cort memory recall 'deployment option' --harness claude-code
```

`record --waiting-until <YYYY-MM-DD>` (#29) marks a claim that waits on an external result with
the date that result is expected by. While the entry stays active past that date (UTC), explicit
recall hits and layer-1 `--keys` rows (JSON only; `--keys --lean` stays five fields) carry
`waiting_until`, and SessionStart ledger lines and wake related-memory lines append
`[waiting since <date>]` inside their existing byte caps. The marking is display-only: it changes
no score, ordering or hit emission (Strength, below). A superseded waiting entry is excluded
from every read surface as before, so the marker disappears once a result supersedes it.
```

Since 2026-12-16 a `short_term_expired` entry with no activity for the whole 60-day window
(record, promote, restore, hit or use — the same `last_activity` candidacy uses) is
*long-quiet expired*, and visibility degrades rather than the entry vanishing: explicit
layer-2 hits are demoted below fresh hits within their tier (tier selection unchanged,
caps unchanged, still returned when room remains) and carry `stale: true` in JSON — absent
otherwise, the `waiting_until` convention (JSON only: `--keys --lean` has no stale suffix
and stays five fields, and layer-1 rows are neither demoted nor marked).
Wake related-memory lines append ` [stale]` without excluding or demoting them. Since
2026-12-18 (#37) SessionStart excludes on a shorter window: an expired entry with no
activity for 7 days — the short-term window — already leaves the pushed set (below),
while the 60-day long-quiet terms above still decide explicit recall's demotion, wake's
marking and candidacy. This is visibility only: the entry stays
in the ledger, candidacy and review are unchanged, and nothing is archived automatically.

`cort memory --help` lists every memory verb with all of its options, rendered from the parser;
`cort memory <verb> --help` (or a group such as `notes`) answers with just that part.

`cort memory recall "<q1>" --also "<q2>"` (repeatable) runs several queries in one read; the
intended use is the same words once in Chinese and once in English. The positional argument stays
one query, so an unquoted `recall deploy plan` is still refused, and an empty or blank `--also` is
refused before any read. Each query is selected as it would be alone. The answer has no top-level
`match`: `queries: [{query, match_kind, hits: [{id, matched_terms?}]}]` (`match_kind` is `all` or
`partial`) holds each query's own answer, and `hits` lists each query's hits in its own order, the
queries in argument order, each entry once with `matched_queries` (the indexes of the queries that
found it) and no `matched_terms`.
`cort memory recall --keys "<q>"` (with `--also` and `--all` allowed) is layer 1: it matches the
keys alone and returns one compact row per hit, `{key, id, recorded_at_utc, state?, conflict?,
matched_queries?}` (`state` only on a project with lifecycle on, `conflict: true` when the key
holds two or more active entries, `matched_queries` only with two or more queries; a global row
also carries `scope: "global"` and `origin`, the origin project id's short form, and its `state`
is its global-fold state), with no claim
and no source status (the check still runs, but its result is not reported), plus `queries` as
above and `next`: the content search of the same queries as a shell command, each query in double
quotes with `\`, `"`, `$` and backtick escaped -- one query asks for
`--also "<the same words in the other language>"`, several repeat `--also`, and `--all` is kept.
Since 2b a layer-1 row with an effective parent also carries `path` (ancestor keys root-first,
own key last) and a `--tag` filter miss carries `tag_filtered: true` with the flags reproduced
in `next` (Lifecycle, Recall `--tag` and Tree display below).
Hyphens do not count in layer 1: `AP-107` finds `ap107-…` and the other way round (a partial hit's
`matched_terms` are then the words without them). The content search still matches hyphens exactly.
With `--keys`, `-f lean` (or `--lean`) prints one line per hit with exactly five TAB-separated
fields, `key`, `id` (the full id, unlike `list --lean`'s 8-character one), `recorded_at_utc`,
`state` and `conflict`, `-` for no state or no conflict; a global row's key field is prefixed
`global:` so the scope survives the five fields. After the hit lines come status lines --
`ledger absent`; or `no hits`; and `partial "<q>": no key held every term; these rows are
candidates` for each partial query that has rows -- and the `next` line is last. Status lines and
`next` hold no TAB, so a reader tells them from hit lines by field count. When lifecycle rows could
not be read, `--lean` says so in one stderr line instead. A content answer with hits (no
`--keys`) ends with `when_used`, the `cort memory use` command to run if a hit was relied on: with
its id when there is one hit, a placeholder otherwise.

`cort memory recall "<q>" -f lean` (or `--lean`, with `--also`, `--all` and `--tag` allowed) is the
content answer in short form. The first line holds no TAB and counts every hit, so a trimmed answer
still says how many there were: `hits <n>`, then `; partial: ...` when no entry held every term, or
`no hits`, or `ledger absent`; with `--also`, one `q<i> partial "<query>"` line per partial query
follows. Then one line per hit of exactly seven TAB-separated fields, none empty: the 8-character
id, `key` (`global:` prefixed for a global lesson), UTC date, status, source, match, claim. Status is
comma-joined: `evidence_status`, then where they apply `line_<source_line_status>` (on a conflict),
`file_changed`, the lifecycle state, `stale`, `waiting_since=<date>` and `from=<origin id8>`. Source
is `<file>:<line>` at the line the cited text sits on now; match is `all`, the terms a partial hit
held, or `q0,q1` for the queries that found it. The claim is whole and last. `when_used` ends the
answer. Tags, parent, children and hashes are in the JSON only, which stays the default.

An empty content answer says why. After `no hits`, lean prints `in no project entry searched: <words>`
and up to three entries holding some of the words but under the half a partial hit needs, as
`<id8>`, key and `<n> of <m>: <words>`, TAB-separated. The JSON has the same under `miss`
(`absent_terms`, `nearest`). They are leads, not hits: nothing is recorded for them. The search
returns no such rows, so an empty answer costs one more read, of the whole project ledger; if that
read fails the answer is the plain `no hits`. `--keys` is unchanged.

`record` and `resolve` under `-f lean` print one line, `recorded <id8> <key>` (`resolved ...`), then
` (supersedes <id8>,...)` when something was replaced. A JSON error, from any command, is followed by
the one-line `error: <code> ...` on stderr, so `2>&1 | tail -1` shows a refusal instead of `}`.

Every memory verb that has `--lean` also takes `-f json|lean` (`--format`), as the other command
groups do; giving both is refused.

`cort memory list [--root <ROOT>] [--epoch <YYYY-MM-DD>] [-f json|lean]` is a read-only listing of the
active entries (oldest first) with the tier each would get under the two-tier proposal (issue #11,
phase 0): long-term when recorded before `epoch - 7d`, otherwise short-term expiring at
`max(recorded, epoch) + 7d`; `--epoch` defaults to today's local midnight. JSON by default (summary
counts, forgetting-due entries per UTC week, evidence statuses); `--lean` prints a count line and
one TSV row per entry. Both outputs name the epoch instant (`epoch_utc`). An entry whose
`recorded_at` cannot be read gets tier `unknown`, is counted in neither tier, and is reported as
`unparsed_recorded_at`. `--epoch` must name a day whose local midnight exists (a zone that enters
DST at midnight has days that do not). On a lifecycle-enabled list (the real epoch, or
`--epoch`'s what-if fold with events still applied) each non-hidden entry also carries
`score`, `last_activity_utc`, and `last_used_utc` / `last_hit_utc` when that channel fired —
per-entry and report-level JSON `score_basis: "unmeasured"`, and the lean header token
`score_basis=unmeasured` (lean rows carry no score); hidden entries (archived, dropped,
wrong) carry no scores. In the listing the score is display-only — it filters and orders
nothing there, and the listing keeps its recorded order (explicit recall is the one surface
it orders; see Strength below). If the use read fails, the score fields are absent
and `use_unreadable=<listed entries>` names how many were left scoreless; the listing itself
never fails for use rows. It writes no rows; like every read, it creates the tables
(idempotent `CREATE TABLE IF NOT EXISTS`) only when the server reports one missing. It exists to
size the proposal against the real ledger.

`record` accepts a claim without a source. When a natural source exists, pass `--source` and
`--line` together; the file must be tracked and committed, and the cited line nonblank. For a correction,
pass `--replace` for the sole active entry, or `--supersedes <active-id>` (a unique prefix of at
least 8 lowercase hex characters works). For concurrent active entries, repeat `--supersedes` for
every active id reported by `status`; `cort memory resolve` is an alias for this form.
Writes attempt to create the `project_memory_chain` unique index, which prevents two first entries
for one key, or two entries superseding the same id, within a project id. A competing write returns `memory_key_taken`
with the existing id and writes nothing; recall it and ask the user which claim holds before
superseding. When the refused write is a resolution, the user has already chosen and another
resolution of the same entries won, so the message says to recall it and tell the user which claim
now holds rather than resolve again; a resolution stores its ids sorted, so one set has one slot
whatever order `--supersedes` was given in. If the lookup that names the existing entry fails, the
write reports `memory_not_recorded` (nothing was written), never `memory_supersedes_missing`.
Index creation is best-effort so legacy duplicate chains can still be resolved; the index covers
the whole table, so while any project in the database still holds such a duplicate it is not created
and concurrent writes fall back to the post-write `memory_conflict` check. A
resolution appends an entry and keeps both duplicate rows, so resolving does not let it be created.
Conflicts can still arise from older cort builds or across project aliases because the index is
per project id. List the active entries and ask the user which holds before using `cort memory resolve`.
Recall returns active hits with `unsourced`, `source_unchanged`, `source_moved`, `source_changed`, `source_missing`, or
`conflict`, plus the cited line's status: `same_line`; `moved` with `source_line_now` when the
line's exact text appears at exactly one other line (for example because text was inserted or
removed above it; the check does not establish why);
`moved_ambiguous` when it appears at several; `changed` when it appears nowhere. For rows with
a line hash, `same_line` yields `source_unchanged`, `moved` yields `source_moved`, and
`moved_ambiguous` or `changed` yields `source_changed`. An unreadable source yields
`source_missing`, while `conflict` takes precedence. Unsourced hits print no `source`, `source_line`,
or `source_sha256`, have no source status or file-change field, and rest on their recorded time and
machine. `recorded_at_utc` is the readable UTC form of `recorded_at` when it can be formatted.
For a query of at least two terms with no entry containing every term, recall returns up to five
entries containing at least half of the distinct terms, marked `match: partial` with `matched_terms`;
common English function words ("to", "the", ...) and single ASCII characters do not count there.
In partial scoring, ASCII terms match only at word starts (prefixes such as `hook` in `hooks`
count); terms containing non-ASCII characters keep substring matching.
These are candidates, not answers to the query; when no entry reaches half, the output is
`match: partial` with empty `hits`.
Since phase 2a of issue #11, the read `recall` makes returns only the rows its query can match,
plus a few whole-ledger facts (whether the ledger has any entry, which keys hold two or more active
entries, the lifecycle rows, and an integrity screen), all inside one read transaction; the server
still scans the project's alias component in each statement (`cort-evals recall-sql` records the
server's rows-read counter). The project selection makes at most two search trips (a Busy answer is retried inside a
trip and is not a second trip), plus the whole-ledger read when the screen finds a suspect row, and its answer is the one a whole-ledger read gives; the global selection below makes its own at most two trips, bound to the global namespace. A term with a
cased non-ASCII letter or a combining accent cannot be case-folded in SQL, so it filters nothing
there and a query made only of such terms returns every active row. A query of more than 100 terms
(words after splitting on whitespace, repeats counted) would nest past SQLite's expression depth,
so a single query that long is answered through the whole-ledger read instead, and `--also` or
`--keys` with any query that long is refused before any read
(`memory_recall_too_many_terms`, `query <i> has <n> terms; --also and --keys take at most 100 per
query`, `i` counting from 0 for the positional query). When the server refuses a statement of the
search, the `memory_remote_unavailable` error keeps `remote: sql` and adds `detail`: `trip`,
`statement` (its index in the trip, absent outside the statements), `statement_kind` (`count`,
`conflicts`, `screen`, `lifecycle`, `excluded`, `stage1`, `stage2`, `tree`, or `create`, `begin`,
`commit`, `rollback`, `close`; `create` is a statement of the batch that creates the tables after
the read found one missing, and `statement` is then its index in that batch), `query` (for a stage) and the server's `message`, flattened to one
line and cut at 300 bytes; every user term in those statements is a bound parameter. The screen
sends recall to the whole-ledger read, which fails with today's message, for a body that is not JSON or lacks `id`, `key` or `claim`, an
empty `id`, a blank `key` or `claim`, a missing or own-id predecessor, a predecessor under another
key, and one id with two contents. Five checks need every row decoded, so over
the whole ledger they moved to `cort memory status` and `cort memory list`, which still read every row and fail as before: a JSON body serde rejects (a wrong field type), a
key or claim made only of non-ASCII whitespace, an invalid source or resolution, a superseded id
repeated, and a supersession cycle (whose entries recall now leaves out silently, since each is
named as a predecessor). Recall still applies them to the rows it returns. When the screen finds a
suspect row, recall answers through the whole-ledger read, so these checks then fail recall as they
do today. Session-start recall
still reads the whole ledger and names any integrity error (`ledger_invalid`); only its unaliased
retry, which reads the project's own rows alone, accepts a predecessor it did not read (one under
an alias it could not resolve) as absent.
Older rows without a line hash use the
whole-file hash for their evidence status. Whenever the file is readable, `source_file_changed`
reports whether its bytes differ from the recorded file hash. Neither label checks the
surroundings: a line that moved from a "Current" section to a "Deprecated" one still reports
`source_moved`, and a line that stayed put under a heading rewritten that way still reports
`source_unchanged` (with `source_file_changed: true`). That is the 2026-10-30 trade: the label
follows the cited line because whole-file changes flagged 21 of 22 intact lines. Read the line
and its section at `source_line_now` for a moved hit, and read the section of any hit whose
claim depends on it when `source_file_changed` is true; a supersession is unnecessary only if
that context still supports the claim. SessionStart cites a moved hit at `source_line_now`. Read the cited line before using a
hit. Rows written by cort since 2026-10-20 (`63f7de3f`) carry `recorded_machine` and
`recorded_machine_source`, the writer's `usage::machine_id` and how it was derived. It is a
self-reported hint, not proof: `CORT_MACHINE_ID` overrides it, the fallbacks are a hostname
hash or `unknown`, and a machine still running an older cort writes rows with neither field,
whose origin stays unknown. An absent
ledger and a present ledger with no match are distinct. The `--harness` label is self-reported;
the memory rows are shared across harnesses, while cort's local usage row records the label and
machine without the query text.

The earlier `.claudecat/memory.json` ledger and its `import-legacy` importer were retired on
2026-10-30. (The unrelated `cort read` / `cort recall` file-reading verbs were removed on
2026-10-23; they never read this decision ledger.)

### Global lessons (#20)

A lesson that applies across projects lives in one global namespace beside every project
ledger — a reserved pseudo-project id in the same tables, never an alias component member
(alias verbs refuse any alias touching it, `memory_alias_global`), so a reader that does not
ask for globals sees exactly today's ledger and old builds ignore the rows. Design and
rationale: `docs/superpowers/specs/2026-12-13-memory-global-lessons-design.md`.

```sh
cort memory record --key <k> --claim <c> --scope global   # fresh; default --scope project
cort memory globalize <id> [--claim '<reshaped claim>']   # lift an active project entry
cort memory resolve --key <k> --claim <c> --supersedes <gid> --scope global
```

- **Scope** is per record: `--scope project` (default) restates today's behaviour exactly;
  `--scope global` writes under the global namespace through the same `--replace` /
  `--supersedes` / resolve rules, adjudicated inside that namespace alone, and stamps
  `origin_project` with the caller's project id. The same key active in both scopes is **not**
  a conflict — both entries show, each labelled — and cross-scope supersession refuses by
  construction (an id named in the wrong scope does not resolve there). Correcting a global
  means recording in global scope superseding the global entry; a project correction never
  rewrites the fleet-wide lesson.
- **Lesson shape.** A global claim carries four labelled parts, in order — convention, not
  validation (nothing refuses an unshaped claim, and CJK lessons are not forced into English
  labels): `Lesson: <what happened>. Evidence: <the concrete number, file or observation>.
  Why it recurred: <the cause that let it happen twice>. Rule: <the transferable imperative>.`
  A one-line rule with no evidence is visibly thin next to a shaped one; that visibility is
  the bar.
- **`globalize <id>`** lifts an active project entry to a new global entry (fresh id) carrying
  the same key and verbatim source fields, `origin_project` = the origin row's own project and
  `origin_entry` = the origin id; source fields are never revalidated against the caller's
  checkout. The origin entry is untouched — the lesson now lives twice, correctable in either
  scope alone. `--claim <text>` reshapes the global copy only (the origin keeps its claim).
  Refusals before any write: a superseded id (`memory_entry_superseded`, naming the successor),
  a hidden entry (`memory_entry_hidden`; restore it first, or record fresh at global scope),
  a key already active globally (`memory_key_taken`, naming the global id), or an entry that
  already is the global copy (`memory_already_global`). Lean prints
  `globalized <new-id8> from <origin-id8>`. Nothing auto-globalizes: the only ways in are
  `--scope global` at record time and this deliberate verb.
- **Explicit recall merges globals, labelled, capped separately.** The project selection runs
  exactly as above and stays first; a second selection bound to the global namespace appends
  at most 5 hits per query, each carrying `scope: "global"` and `origin_project` in JSON
  (`global_match_kind` per query when non-empty; `global_omitted` only when > 0). `match`
  still describes the project selection — a query matching only globals appends them labelled
  and does not turn the project answer partial. Conflicts are computed per scope. With no
  global match the answer is byte-identical to a pre-global one, and a failed global selection
  degrades to the project-only answer. The wake brief's related-memory section stays
  project-only by design (a brief is about this project's work; cross-project lessons come
  from explicit recall or SessionStart below). Full-term hits at most 5 per scope per query
  emit `hit` use rows keyed by each entry's own project — globals under the global namespace,
  never the surfacing project — best-effort, counted in the usage row only; `--keys`,
  SessionStart and the wake brief emit nothing. Scores are displayed only in `review` and
  `list`, always as `score_basis=unmeasured` placeholders (Lifecycle below); no recall surface
  carries one.
- **SessionStart** renders globals under `global lessons (from other projects; labelled with
  origin):`, one line each `- [<key>] <claim> (global, from <origin-id8>, <evidence>)
  <entry-id8> [<state>]`, from two optional pipeline reads pushed last (the global ledger and
  its lifecycle rows), each dropped alone on a SQL error or an undecodable body — the project
  block is then byte-identical, the usage row records `globals: "dropped"`, and a failed
  global read never consumes a retry on its own (it is resent in the unaliased retry under its
  literal binding, and dropped from a notes retry it already failed in). The sub-cap is 4
  entries / 1200 bytes **inside** the ledger's 6000 bytes / 20 entries (the header spends
  inside the 1200); the project share shrinks to 4800 bytes and 20-minus-globals-shown entries
  only when at least one global renders, and the weekend reserve stays charged to the project
  share, so the four cases all sum to at most 6000. Hidden globals are left out before the
  cut; due globals sort last with the ` [<state>]` suffix, under the global namespace's own
  lifecycle switch (until `cort memory lifecycle on --scope global`, globals render with no
  lifecycle labels and the tier verbs refuse naming that switch) — a caller project with its
  switch off still sees globals. At shaped-lesson lengths the byte cap binds before the
  4-entry ceiling (roughly 2–3 whole lessons fit). Global and project lines alike carry their
  entry id8 token after the evidence parenthesis (2c §2.2.1), riding through the byte cut.
  SessionStart writes no use rows for either: shown is not use. Since 2026-12-16 the
  pipeline also reads the hit/use trails (one more optional statement per scope, project
  component and global namespace, last in the pipeline, inside the same deadline) and
  leaves quiet-expired entries out of the pushed shown set before the cut: a
  `short_term_expired` entry with no activity for 7 days — the short-term window since
  2026-12-18, #37; until then the 60-day long-quiet window, which wake's ` [stale]` and
  explicit recall's demotion still use — already goes. They do
  not count as omitted, the freed quota shows the entries behind them, and the caps and
  ordering are unchanged. A trail statement dropped on an SQL error, or rows that do not
  decode, drops only that scope's exclusion — the undegraded set is pushed, fail-open —
  and the exclusion itself is neither a use nor a hit. Fresh-expired entries (quiet under
  7 days) are shown exactly as before.
- **Source checking degrades, never fails.** In the origin checkout a global hit's cited line
  is checked exactly like a project hit's (edit it there and the label moves). In any other
  checkout the cited file is usually absent, so the hit still shows, labelled
  `global (from <origin-id8>)` with evidence `source_missing` — "missing here" told apart from
  "missing, period" by the label, never by dropping the hit. `<origin-id8>` is the first 8 hex
  chars of the opaque origin project digest; there is no repo-name mapping to render, and the
  name is had by running `cort memory status` in that repo. Known false alarm: the same
  relative path with different bytes in the caller's repo reports `source_changed` for a file
  that is not the cited one.
- **Not shipped: a hook suggestion on a repeated correction** (issue item 4, deferred). Hook
  delivery has been silent by design since 2026-10-25 after measured non-uptake, and the
  passive catch already exists — SessionStart pushes merged globals and topic recall finds
  them. Revisit only with measure data showing repeat corrections of global-shaped lessons
  with no globalize/record following, and a stated kill criterion (spec §8).
- The first candidate to lift by hand once this ships is the BSR key
  `prod-slow-baseline-then-scale-1203` (spec §12 rollout); shipping executes no globalize.

## Lifecycle (issue #11 phase 1a)

A per-project switch — and an identical one for the global namespace, under its own id — that lets old entries age out of recall without deleting anything. Events
live in the shared table `project_memory_lifecycle` (insert-only); the state of an entry is folded
from the events, the ledger and the clock on every read.

- **Switch:** `cort memory lifecycle on|off [--note ...]`. Until `on`, every read and every
  SessionStart answers exactly as before. `on` starts the epoch; entries recorded more than 7 days
  before it are long-term, newer ones are short-term for 7 days. Events recorded earlier still
  apply after an `off` and a later `on`.
- **States:** `short_term`, `short_term_expired` (due), `long_term`, `forgetting_candidate` (due, 60
  days after the last activity), `archived`, `dropped`, `wrong` (the last three hidden from recall).
- **Verbs** (each takes an id or a unique hex prefix of 8+ characters; `--note` up to 300 bytes):
  `promote` (short-term to long-term), `archive` (hide a short- or long-term entry), `drop` (hide a
  short-term entry only), `restore` (bring a hidden entry back and restart its clock). A verb the state does not allow is refused with the
  allowed list and writes nothing. Phase 2b adds `parent` and `tag` below; `promote --parent`
  and `record --tag` ride the verbs they name.
- **Parent (2b):** `cort memory parent <id> <parent-id>|--none` writes one `parent` event; the
  latest applied one wins, and setting the standing pointer (or clearing a clear one) answers
  `unchanged` and writes nothing. The fold stores the **declared** parent verbatim — a declared
  parent since superseded stays as written; supersession is resolved at read time, never by
  rewriting the event. A global pass over applied `parent` events in fold order refuses any
  event that would close a cycle (following supersession successors at each step, so a cycle
  through a superseded middle entry is refused too): the refused event is kept as inert history
  and changes nothing, which is how two machines racing A→B and B→A settle deterministically —
  the later event in fold order loses. No entry may have more than 16 ancestors: the write
  verbs refuse a 17th ancestor, the fold skips a `parent` event that would create one, and every
  read walk follows at most 16 ancestors and claims nothing beyond. The 16 is a ratified stated
  guess, not a measurement (D6 below). The target must resolve, differ from the child, and be
  active and visible in `long_term` or `forgetting_candidate`; the child must be active and
  visible, so a hidden entry refuses `memory_lifecycle_not_allowed`. A `parent` or `tag` event
  that lands while its entry is hidden (a race the write verbs refuse but cannot prevent across
  machines) is inert in the fold forever: the entry's declared parent and tags freeze at their
  hide-time values and a later `restore` re-exposes that frozen set — the inert event is never
  replayed. `promote --parent <parent-id>` checks promotability, target and cycle **before any
  write**, then writes promote first and parent second; a refused parent writes neither event,
  and a failed second write is the named partial commit `memory_parent_not_recorded` (exit 1,
  detail `{"id", "promoted": true, "parent_written": false}`) naming the completing command
  `cort memory parent <id> <parent-id>` — the entry stands promoted and parentless, never rolled
  back. The standalone `parent` verb exists because `promote` is allowed only from short-term
  states: without it a long-term entry could never be re-parented.
- **Effective parent (derived, never written):** the read-time walk from the declared parent
  follows the supersession chain to its active successor, takes it if it is visible (active and
  not archived/dropped/wrong), otherwise moves to that entry's declared parent and repeats, at
  most 16 ancestors, terminating on a visited set. So archiving or dropping a parent re-parents
  the child to the nearest visible ancestor, superseding a parent moves the child to the active
  successor, restoring a parent reclaims its grandchildren — and no event is written by any of
  it. Forgetting never cascades: hiding a parent hides only the parent. A child whose walk finds
  no visible ancestor is **parentless** (review, below), not an orphan and not an error. On a
  disabled project the fold carries no states, hence no declared parents and no user tags;
  derived tags are the exception (below) — the same enabled/disabled contract as states.
- **Tags (2b):** `cort memory tag <id> <name>=<value>... [--remove <name>...]` writes one `tag`
  event per name that actually changes (delta semantics, D1): concurrent machines tagging
  *different* names merge in the fold for free, and the only race is two writers on the same
  name, where the latest in fold order wins. Setting the standing pair, or removing a name the
  entry does not carry, changes nothing for that name, not an error; the outcome is `tagged`
  when ≥1 name was set, else `untagged` when ≥1 was removed, else `unchanged`, with
  `tags_set`/`tags_removed` counts always beside it. Names are stored lowercased (`to_lowercase`,
  the folding recall uses): `Area=` and `area=` are one tag, and a recall filter lowercases its
  name before matching. Values keep their case and match exactly. Validation refuses before any
  write: a blank name, an empty value, whitespace in a name, or a control character
  (`memory_tag_invalid`, detail naming bytes/limit/field); the same name twice in one call —
  two sets, or a set and a `--remove` of one name — refuses `memory_tag_invalid` ("named twice"),
  so no fold-order coin flip is left for the caller. `machine`, `source` and `harness` are
  reserved for derived tags and refuse `memory_tag_reserved` as user tags. Caps are refusals,
  never truncations: name 1–32 bytes, value 1–64 bytes after trimming (whitespace inside a value
  is allowed and kept). These caps are ratified stated guesses with revisit triggers, not derived
  limits (D6 below).
- **`record --tag <name>=<value>...` (2b, gated entry-first):** repeatable sets at record time;
  there is no `--tag-remove` on `record`, and `resolve` deliberately gains no `--tag` — tags for
  a resolving entry are one `tag` verb afterwards. Tags and the lifecycle switch are validated
  **before any write**: on a project whose lifecycle is off, `record --tag` refuses
  `memory_lifecycle_off` and writes **no entry either**. Tag events land only after the entry
  insert has landed (including its lost-response-found-the-row path), never before the entry
  exists and never in the same blind batch, so a tag event can never name a missing entry and
  become an orphan; an ignored insert (chain taken) writes zero tag events. A failure after the
  entry landed is the named partial commit `memory_tag_not_recorded` (detail `{"id",
  "tags_written", "tags_missing"}`, the completing `cort memory tag <id> ...` command named —
  with `--scope global` bound when the entry lives in the global namespace); the entry stands and
  the completing command is idempotent. `record` without `--tag` is byte-identical to before,
  and its JSON gains `tags_set` only when `--tag` was given. All of `parent`/`tag`/`promote
  --parent`/`record --tag` refuse `memory_lifecycle_off` on a namespace never switched on.
- **Recall `--tag` (2b):** `cort memory recall "<q>" --tag <name>[=<value>]...` (repeatable,
  bare name = carries the name at any value, `name=value` = exact value) is AND-ed over the
  positional query and every `--also`, in layer 1 (`--keys`) and layer 2 alike — D2: a filter
  narrows, it never ranks; full-term and partial ordering keep their keys (score sits below
  the term-match keys in layer 2 since 2026-12-15 — Strength below), and a partial candidate
  must carry the tags too. The filter cuts the pool after the fold and before selection (the
  same place hidden entries are cut, so `--all` keeps hidden entries filterable by their frozen
  tags), on the client in the one fold owner `tag_matches` — never in cloud SQL, so `--tag`
  does not reduce server rows read; `cort-evals recall-sql` keeps reporting rows-read so that
  cost stays visible. Because the cut rides in the search request, a query whose stage-1 rows
  are all tag-excluded still resends ungated and can return a tagged partial candidate
  (at most two trips per scope, as before). Derived tags cost no row and work on a disabled
  project too: `machine=<recorded_machine>` (absent on rows written before the machine stamp;
  such a row matches no `machine=` filter) and `source=<cited path>`, present only when the
  entry is sourced — an unsourced entry's stored synthetic `.cort-unsourced/{id}` path never
  matches a `source=` filter nor a bare `--tag source`. `harness` is reserved-but-unmatched:
  no harness field exists on an entry to derive from, so a `harness` filter currently matches
  nothing. User tags do not match on a disabled project (no fold states). A miss caused only by
  the filter is sayable: layer 1 carries `tag_filtered: true` only when `--tag` was given and
  the filtered selection is empty, lean prints `no hits with tag filter` in place of `no hits`,
  and the `next:` line reproduces the `--tag` flags shell-quoted so the suggested layer-2
  command keeps the filter byte for byte. Globals are tag-filtered before the ≤5-per-query cap,
  so a filtered-out global never spends a slot. Hits carry `tags` (the user tags as a sorted
  object) only when non-empty; derived tags are filters only and are not shown — `machine` and
  `source` already appear as `recorded_machine`/`source` where they apply. Nothing here flows
  along a parent edge or ranks by tag: no strength propagation and no tree/tag score ranking
  (2c owns ordering and explicitly does not propagate along links — see the Strength bullet
  below; displaying a parent never credits it).
- **Tree display (2b):** layer-2 hits gain `parent` (the effective parent's **key**, never the
  declared parent whose key would mislead) when one exists, and `children` (count of visible
  entries whose effective parent is this hit) only when > 0 — a child re-parented past this hit
  counts at the ancestor it actually attaches to. `--all` hidden hits carry `parent`/`children`
  by the same walk and count. Layer-1 (`--keys`) JSON gains `path` — ancestor keys root-first
  joined with `" > "`, ending in the hit's own key — only when the hit has an effective parent;
  a root hit has no `path`. `--keys --lean` is unchanged: exactly five TAB-separated fields, so
  `path` is JSON-only. The search trip reads the tree neighbourhood (`tree` statement: stage
  rows' ancestor chains, children, and full supersession chains) into a **separate** ledger
  (`Searched.tree`); display folds answer ∪ tree once more, selection never sees the tree rows,
  so a superseded ancestor fetched alone cannot read as active or enter the selection pool.
  When a narrow trip's walk stops at a declared parent neither answer nor tree contains, the
  trip resends wide (tree ungated, component-wide) — still at most two trips per scope. Cost,
  stated honestly (D6 below): the broad probe `deploy` on the cortexyoung component (255 memory
  rows, 0 lifecycle rows then) returned 174 rows at 65,237 server `rows_read` through the
  shipped tree statement, the wide form 0 rows at 1,667; with no `parent` events the statement
  returns zero rows. `TREE_DEPTH = 256` is the frozen SQL-side hard stop inside the recursive
  CTE (a safety bound >2× the longest observed chain, not a semantic cap — the semantic cap is
  the 16 ancestors above); revisit when a component's observed chain approaches it or the tree
  statement's rows-read regresses. SessionStart (`hook-recall`) is deliberately unchanged: no
  tag filter, no parent path, no cap change — tags and parents are targeted-recall instruments.
- **D6 measurement and ratified guesses (2026-12-14):** both tag caps (32/64 bytes) and the
  16-ancestor cap are ratified as stated guesses with revisit triggers at their constants, and
  `TREE_DEPTH = 256` was frozen from a measurement — all read-only on i51149R3050 against the
  shared TursoDB, cortexyoung component 255 memory rows / 0 lifecycle rows, zero `tag` events
  then (longest stored name/value 0/0 bytes, so nothing neared either cap): generated recursive
  chains survived to 128 edges, a synthetic 32-edge tree traversal ran clean (33 rows-read), the
  longest directed supersession path observed was 94 edges, and two first-cut tree shapes were
  measured and rejected (unmaterialized edges 4,921,388 server rows-read; dedup-on-`(id, depth)`
  recursion 1,013,107) for the materialized, path-guarded form that shipped. Revisit triggers:
  the 16-ancestor cap when a real declared depth approaches it (12+ ancestors observed) or the
  tree statement's rows-read regresses; either tag cap at the first stored tag past half the cap
  or any `memory_tag_invalid` cap refusal in practice; `TREE_DEPTH` when an observed chain
  approaches it. No number here is presented as derived beyond that reading. Design:
  `docs/superpowers/specs/2026-12-13-memory-tiers-phase2b-tree-tags-design.md`.
- **Replay (2b t6):** `cort-evals recall-sql` threads tags and tree through both selectors
  (per-scope trips ≤2, plus the tree trip inside it; `server_rows_read` includes the tree
  statement's cost). The real-transcript replay on the surviving corpus read 14/14 equal
  (project and global, trips max 1) — the 114-query transcripts have since aged out on this
  machine, so the earlier 114/114 baseline cannot be re-read here; do not quote 114/114 as
  reproduced on this machine. Seeded whole-vs-search groups grade the tag/tree selections
  (AND, derived tags incl. the unsourced exclusion, frozen hidden tags, the gated-stage-2
  resend, the two-step supersession chain) on a throwaway ledger.
- **`mark-wrong <id> --quote '<evidence>' | --superseded-by <id>`** retracts an entry that was
  never true — distinct from `archive` (was true, no longer current): evidence is mandatory for
  every entry (`--quote` at most 600 bytes, or the successor's id; both or neither refuse
  `memory_wrong_needs_evidence` before any round trip, nothing written). Allowed from every
  visible state and from archived/dropped; already wrong answers `unchanged`; `restore` is the
  only way back, with the `wrong` event kept in history. The event lands under the entry's own
  namespace, so a wrong-marked global (`--scope global`, from any project) vanishes from
  SessionStart, explicit recall, `--keys` and merged surfaces in every project from the next
  read — there is no per-project wrongness. A later true claim links back with
  `record --supersedes <wrong-id>` in the entry's own scope. Like every verb here it refuses
  `memory_lifecycle_off` on a namespace never switched on (for globals, switch the global
  namespace on first; until then the correction path is a superseding record). Text already
  injected into a running session cannot be un-injected: act on the quote, not the context.
  Archive, drop and promote from `wrong` are refused with the allowed list `[restore]`.
- **Use rows (shown ≠ hit ≠ cited):** observations live in `project_memory_use`, keyed
  `(entry's own project, entry, UTC day, kind)` with one row per entry per day per kind
  (`INSERT OR IGNORE` dedups fleet-wide, under the entry's namespace, never the surfacing
  project's). Two kinds: `hit`, written best-effort by explicit `cort memory recall` when a
  query's full-term selection returns 1–5 entries in that scope (per scope, hidden hits
  excluded; partial-only, >5, `--keys` and `--all`-only hits write nothing, and a failed
  write still returns the full report, counted in the usage row); and `use`, written by
  `cort memory use <id>` when an agent actually relied on the entry — the id8 token on
  SessionStart project/global lines and wake related-memory lines is the handle, a global entry
  needs `--scope global`, and since 2026-12-16 those headers and recall's `when_used` prompt for
  it (#25, on trial: removed if a week yields under 20 rows) — refusing a
  superseded id (naming its successor) and a hidden entry, answering `already: true` on a
  same-day repeat, and unaffected by the lifecycle switch. SessionStart surfacing and the
  wake brief write **nothing**: being shown is not use, so a shown-but-never-hit entry decays
  on schedule.
- **Strength (unmeasured; display in `review`/`list`, ordering in explicit recall):**
  `review` and `list` show a decayed score summed over an entry's own use rows (placeholder
  half-life and weights; no propagation along any link, and the score filters nothing).
  Since 2026-12-15 (owner reversal of 2c D4 — spec §4.2/§4.3) the same score also ranks
  explicit layer-2 recall below the term-match keys: tier (a selection is single-tier, so
  partial never outranks full), then matched terms, then score, then the old
  recorded_at/key/id tiebreaks, the global ≤5 cap taken after ordering, hit emission
  unchanged, and a failed score read degrading to the pre-amendment order — on these
  unmeasured constants by owner decision. Since 2026-12-16 (visibility degrade) a
  long-quiet-expired hit ranks below the fresh hits of its own tier, above score, and
  carries `stale: true` (the global cap takes the same key first, from the hit's own
  mark); a failed trail read degrades to no demotion and no marking, exactly as a failed
  score read degrades the score order, and the score computation itself is untouched.
  SessionStart, wake and `--keys` order are unchanged and read no scores (SessionStart
  reads the trails only for the exclusion above, never for ordering); the loop is bounded
  by shown≠hit (SessionStart writes no
  rows, a hit requires an explicit full-term match). The #29 waiting-expired marking
  (`waiting_until` on a hit, `[waiting since <date>]` on SessionStart/wake lines) is
  display-only pre-freeze: it changes no score, ordering or hit/use emission, and whether an
  expired waiting entry stops accumulating strength is a #25 freeze decision, not taken here.
  (Once the result memory supersedes it, the old entry stops appearing and accumulating on
  its own.) Every pre-freeze score carries
  `score_basis=unmeasured` (JSON field, and the
  `score_basis=unmeasured` token on the `review`/`list` lean headers) — read it as "computed
  from invented constants", never as a measurement. Hidden entries keep their trail but it is
  inert: they carry no scores and accept no new rows until restored, when the pre-wrong trail
  resumes, aged normally. The fold's `forgetting_candidate` is *time-due* only (SessionStart
  labels from it alone; since 2026-12-16 it reads use rows only for the quiet-expired
  exclusion above — the 7-day window since #37 — never for labels or ordering); review's
  `forgetting_candidate` flag is the
  stricter *candidate* — (long-term time-due, or a `short_term_expired` entry whose last
  activity — record, promote, restore or any use row — is ≥60 days ago, #31) plus no activity
  within the same 60 days — so a yesterday-used entry still reads due at SessionStart yet is
  not a review candidate, and a short-term entry quiet ≥60 days after expiring is a candidate
  while still displaying `short_term_expired` (no fold state changes, nothing is archived or
  deleted automatically). No score threshold (θ) is enforced anywhere: candidacy is
  (long time-due or short-term-expired long-quiet) + activity-veto only until the freeze below.
- **Freeze gate (`cort-evals strength-replay`):** scores stay unmeasured placeholders until
  real post-t2 data passes the gate — ≥500 real hit+use rows and ≥4 weeks since t2 landed
  (2026-12-14), so not before 2027-01-11 — graded by `cort-evals strength-replay --db
  <dump.sql> [--source real|simulated]` over the output of `turso db shell <db> .dump` (a
  `turso db export` file is refused: SQLite cannot read it and recent rows sit outside it; simulated
  rows, the default, never count toward the gate, and the tool never freezes a constant).
  As of 2026-12-14 its verdict is `not_met` on the days arm alone (0 of 28 days), whatever
  the row count. If real data never separates the constants, the markers stay permanently
  and candidacy stays (long time-due or short-term-expired long-quiet) + activity-veto only —
  the recorded endpoint, not a failure; explicit-recall
  ranking stays live on the unmeasured constants per the 2026-12-15 reversal (the freeze
  governs constant values, not ranking's existence). Design:
  `docs/superpowers/specs/2026-12-13-memory-tiers-phase2c-strength-forgetting-design.md`.
- **Scope binding:** `--project <stored-id>` binds a lifecycle namespace verbatim (never
  re-digested; malformed values refuse `memory_project_invalid` before any round trip) on
  `promote|archive|drop|restore|mark-wrong|use` and `lifecycle on|off`; `--scope global` is sugar
  for the global namespace. Resolution order is `--project` > `--scope global` > this project,
  and naming both refuses `memory_scope_conflict` before any round trip. Any write-capable
  session may govern a global by id — `origin_project` is provenance, never an ownership check.
  The global namespace has its own switch (`cort memory lifecycle on --scope global`); until
  on, its entries render unlabelled and the tier verbs refuse naming that switch.
- **Guard:** an entry whose key or claim mentions the user (`user`, `用戶`, `用户`, `使用者`) is
  released only with `--superseded-by <id>` (another active, visible entry that covers it, never the entry itself) or `--quote
  '<the user's words>'` (1-600 bytes, with a word in it). Ask the user and pass their words.
- **Review:** `cort memory review [--all] [--lean]` is whole-system: it enumerates every
  namespace in the ledger and lifecycle tables plus the caller's, groups aliased ids into
  components, folds each once, and merges every enabled component's dues (the global namespace
  included as its own component) into the one `(due_at, id)` order, each entry exactly once.
  A disabled non-caller component contributes no queue items — only its what-if tally in
  `counts_by_project` — while the caller's own off component keeps today's what-if (items
  carry no commands, because the verbs refuse until `lifecycle on`, and the answer is
  `lifecycle: "off"` for the anchor); `--scope global` instead lists the global namespace
  alone, labelled `scope: "global"` with `origin_project`, keeping its what-if when its switch
  is off. A foreign component whose ledger fails to decode does not abort the review: it is
  isolated in `unreadable_components` (project id(s) + the error's first line) and counted
  `unreadable` in `counts_by_project`; the caller's own component failing still fails the
  review. Each item carries complete, runnable commands (the id is the 8-character prefix when
  unique, a longer unique prefix otherwise, or the whole id when not hex; `<id>` and
  `<the user's words>` placeholders are yours to fill): bare inside the caller's component,
  `--scope global` for globals, `--project <stored-id>` for every other component, and its
  stored `project` in JSON so the command is checkable before it runs. Due items also carry
  the display-only `score` and `score_basis: "unmeasured"`, `last_activity_utc`,
  `last_used_utc`/`last_hit_utc` when fired, and the `forgetting_candidate` flag (long time-due
  or short-term-expired long-quiet, plus the activity veto, θ inert — Strength above); the
  lean header carries `score_basis=unmeasured`
  and lean item lines carry no score. The report counts `candidates`, `components` and
  `use_rows_read` (use rows are read only for due entries; a failed use read fails the review
  rather than presenting a partial queue as whole), and `globals_due` appears when the global
  namespace holds entries. A due item gains `parent` (the effective parent's key) when one
  exists (Tree display above); the settling `promote` is still suggested bare — review settles
  dues, it does not reorganise the tree. `--all` adds `hidden` (with the last event's quote, `superseded_by`
  and note; a `wrong` entry shows here with its quote), `superseded` (events naming an entry
  that has since been superseded), `orphans` (events whose entry the ledger does not have) and
  `parentless` (2b: visible, active entries with a declared parent but no visible ancestor —
  `{id, id_ref, key, state, declared_parent}` sorted by id; a hidden parentless entry appears
  only under `hidden`, a superseded one cannot be an entry-state at all, and **parentless is
  not folded into `orphans`**, which means events naming an entry the ledger lacks),
  over the same whole-system read. `--lean --all` adds one `hidden`, `superseded`, `orphan`
  or `parentless` (`parentless\t<id_ref>\t<state>\t<key>\t<declared_parent id_ref>`) line per entry.
- **Recall:** `cort memory recall` leaves hidden entries out and labels due ones with `lifecycle`;
  `cort memory recall --all` includes the hidden ones, each labelled `archived`, `dropped` or `wrong`.
  `--tag` filters in both layers (Recall `--tag` above): AND-ed user tags plus the derived
  `machine=`/`source=` filters, cutting the pool — full-term and partial candidates alike —
  before selection, with hits carrying `tags`/`parent`/`children` (`path` on layer-1 JSON)
  when they apply and every field absent otherwise.
  `cort memory list` shows the state as its `tier` column once the switch is on; with the switch
  off it is unchanged, and `--epoch` on an enabled project replaces only the epoch.
- **Session start:** `hook-recall` reads the lifecycle table as one more optional statement, like
  reminders (an SQL error, such as no table yet, drops that read alone and prints nothing; the
  unaliased retry never reads it). On an enabled project it leaves hidden entries out of the
  20-entry cut, puts entries due for review after the rest with a ` [<state>]` suffix, and on a
  local Saturday or Sunday with at least one due entry adds `N memory entries await review: cort
  memory review`, its bytes taken from the ledger's 6000 only when it prints; its count is the
  enabled caller's dues plus the enabled global namespace's dues, each entry once, with no
  what-if dues from either side (and no line at all when the caller is off and the global
  namespace is off or due-free). The line deliberately stays caller + global even though
  `cort memory review` enumerates the whole system, so its count can be smaller than the
  review queue on a fleet with dues elsewhere; SessionStart's due labels are the fold's
  time-due ones (its trail read since 2026-12-16 decides only the quiet-expired exclusion,
  7 days since #37, Strength above). The usage row
  records `lifecycle`: `"off"`, `"dropped"`, or `{"due", "hidden", "unreadable"}`, plus
  `lifecycle_unreadable: <n>` whenever rows were skipped, even on a project that reads as off. A
  due entry cut short by the byte budget keeps its suffix after the ` ...`.
- **Unreadable rows:** a lifecycle row this build cannot decode is skipped and counted; reads then
  carry `lifecycle_unreadable` and a hint. A row of a kind this build does not know is applied as
  a no-op when it has an `id` and a `recorded_at`; without them it is skipped and not counted.
- **Older builds** never read the lifecycle table: they keep showing archived, dropped and
  wrong entries as active (a `wrong` row decodes as inert history to them; the evidence stays
  readable in `review --all` on a current build), and an older build's review never queries
  use rows at all. A current build on rows written before 2b reads them as roots and untagged
  (no migration, no backfill — migration is a read rule); an older build decodes `parent`/`tag`
  rows as `Unknown`, inert and kept in history, losing only the reading.
- **Measure:** `cort measure report` carries a forgetting section built from usage rows only
  (never a ledger read): per host, hit writes attempted and failed, `use` writes (same-day
  `already` repeats counted apart), mark-wrong landings (unchanged apart), and review runs
  with their summed `candidates`, `components` and `use_rows_read`. Lean prints each counter
  only when nonzero; a host or period with none prints one `沒有 forgetting 列` line instead.

## After a repository rename

The project id is a hash of the normalized `origin` URL, so renaming the repository (or moving
it to another owner) starts an empty ledger under a new id. Link the old id instead of moving
rows:

```sh
cort memory alias add --from-remote https://github.com/<owner>/<old-name>.git --root .
cort memory alias list --root .
```

`--from-remote` hashes the URL the same way `origin` is hashed: the `git@host:owner/repo`,
`ssh://git@host/owner/repo` and `https://host/owner/repo` spellings of one repository give the same
id, but any other user or credentials part (`https://user:token@host/...`) stays in the hash, so give
the old URL as the old `origin` spelled it. When the URL is not known, pass `--from-project <id>` with the
`project_id` an earlier `cort memory status` printed. `add` refuses the current id itself and an
old id whose linked ids hold no entries and no `cort question` or `cort remind` events (usually a mistyped URL); it answers
`already_linked` when the two ids are already connected, directly or through other aliases.

Aliases are read as an undirected graph: every command, and Claude Code's SessionStart recall,
reads the entries of every id connected to the current one, and `status` lists them in
`project_ids`. Harness notes are not aliased; they stay under the id each machine uploaded them
with. New entries are still written under the current id, and `--supersedes` or
`resolve` may name an id stored under a linked one. Upgrade every machine that writes this
project before adding the alias: an older cort sees only its own id, so it can still supersede
an entry a newer machine already replaced, which later shows up as a conflict to `resolve`.

`cort memory alias remove --from-remote <url> | --from-project <id>` deletes the one alias row
joining that id and the current one, whichever way it was stored; it never deletes entries. It
refuses (`alias_in_use`) when an entry's `--supersedes` or `resolve` target, or the question an
answer or close event names (or the answer it replaces, or a duplicate's kept question), would end up on the
other side. The delete is one conditional statement: it unlinks only while the eight tables the
removal read (`project_aliases`, `project_memory`, `project_questions`, `project_reminders`,
`project_handoffs`, `project_roles`, `project_wake_checks`, `project_memory_lifecycle`) still
hold the row counts that read saw and the component's other alias edges are exactly the ones
that read saw, so a write another machine lands between the read and the
delete cannot carry a reference across with it. A noticed write sends the whole check again over
a fresh read, at most three attempts: a crossing found there is the normal `alias_in_use`
refusal, and after the last attempt the answer is `alias_changed` -- nothing was removed, run it
again. If a ledger read fails with `supersedes missing id`, the usual cause is a removed
alias; adding it back repairs the read.

The other side of that race is the write. A question, reminder or lifecycle event that names
other rows — the question an answer or close acts on, a duplicate's `--of`, an answer's
`--replace` list, a reminder event's reminder and its `of`/`by`/`retracts`, a lifecycle event's
entry, `superseded_by` or parent — inserts only while every named id still stands in the
component of the project it is written to, checked inside the same statement (`record
--supersedes`' rule). An alias another machine removed between the command's read and its
insert therefore refuses `reference_moved`: nothing was written, run it again. Events naming
nothing (a new question, a reminder add, the lifecycle switch) keep the plain insert.
`cort remind add --supersedes` writes its close in the same request as the add it names, and
the close guards that add too — the request runs the add first, so the guard sees it, and a
close whose add did not land is refused instead of closing the old reminder by a replacement
that does not exist. A raced pair therefore keeps the new add and reports
`superseded_close_failed` with the closing command, saying the project link changed and the
command works once the link is back (`cort memory alias add`).

## Questions for the human

`cort question` is a per-repo bag of questions only the human can answer, so an agent files one
and keeps working instead of stopping or packing several questions into one claim. It is not a
decision log and never a claim: `cort memory recall` does not return it, and an answer is the
relayed words of a human, not a source-checked fact.

```sh
cort question add --text "Keep the 3800 ms deadline or move to 4300?" --option A=keep --option B=4300 --recommend A --blocks recall-timeout
cort question list                      # open, newest activity first; <id> shows one history
cort question list --match deadline     # search every state
cort question answer <id> --answer "keep" --quote "<the human's words>" --option A
cort question close <id> --reason stale|moot|duplicate [--of <id>]
```

Events are append-only rows in `project_questions` in the ledger database, scoped to the project
id and its aliases. Ids are 16 hex; any unique lowercase hex prefix of at least 8 characters is
accepted. JSON is the default and its keys print alphabetically; `-f lean` is one line per record.

- **add** compares the new text against every earlier question's text (open, answered and closed).
  If every distinct term is already there, nothing is written and the earlier record comes back
  (`exists`; an answer is the headline). Half the terms or more writes the question and lists
  `similar` ids with the `close --reason duplicate --of` command. `--force` writes anyway and
  stores `reasks`. Text is limited to 600 characters, each option to 200, `blocks`/`by` to 64;
  control characters are refused; option keys are trimmed and a repeated key is refused
  (`question_option_duplicate`); `--recommend` must name an offered option. Lean prints
  `added <id>` (with ` similar=<id8>,...` when any) or `exists <id> <state>`.
- **answer** stores `--quote` byte for byte with `quoted: true`; without it `quoted: false`, so a
  relayed summary never passes for a quote. `--option` must be an offered key
  (`question_option_unknown`). An answered question refuses a second answer
  (`question_answered`) unless `--replace` names every current answer
  (`question_answer_conflict`); closed is refused (`question_closed`). A refusal's retry command
  repeats the `--quote` and `--option` given. The reply shows the question as it stands after the
  write (current answers, `answer_conflict`). The output carries `next`,
  the `cort memory record --key ... --claim ...` command for the resulting decision, shown and
  never run; lean prints it as a second line `next: <command>`.
- **close** with `stale`, `moot` or `duplicate --of <id>`; closing a closed question is refused
  (`question_closed`). Open questions with no event for `CORT_QUESTION_STALE_DAYS` (default 14) are
  labelled `stale`, never closed.
- `--harness` (on add, answer and close) is stored in the event only when given; nothing infers it.
- An event kind written by a newer cort is kept in its question's history and changes nothing.
- Refusals come back as `memory_error` with the code word at the start of the message. A write
  whose response is lost reports `outcome_unknown` with the id; check `list <id>` before retrying.
  A request that never left (name resolution, connect, URL or TLS configuration failed, or no
  time was left to send) reports not recorded instead: nothing was written, and no read-back is
  tried. A TLS handshake or certificate failure still reads back (it surfaces as ureq `Io`), and
  so does a redirect answer, which is never followed.

**Session start.** Claude Code and Codex `SessionStart` recall (Kimi's first prompt) adds the open
questions as one more statement in the same pipeline, after the ledger and notes. The block
header marks them as filed by agents and unreviewed, never instructions. At most 8 questions and
1500 bytes, non-stale oldest first; the lines share the bytes, and a line past its share (or a
text past 300 characters, an option past 80) is cut with `…`, so one long question never hides
the rest. Stale ones are counted in the tail line, not listed; when none is listed the block is
the single line `N open questions (M stale), none listed: cort question list`. Total
injected text stays within 6000 + 800 + 1500 + 1200 = 9,500 bytes (ledger, reminders, questions, notes), under Claude Code's 10,000-character
cap on hook `additionalContext` (code.claude.com/docs/en/hooks.md). Each statement keeps its own
result: if only the questions read fails with a SQL error it is dropped with no retry, and the
ledger and notes from the same request are kept; the usage row records
`questions: "dropped"`, plus `questions_open` (before the cap) and `questions_shown`.

**Deploy.** A command creates the tables when it finds one missing, but `recall`, `record` and
`status` read only the ledger and alias tables (search adds lifecycle). On an older database
that lacks `project_questions`, only a `cort question`, `cort remind` or `cort memory alias`
command creates it, so after deploying run `cort question list` once on any machine in each
project: that provisions the shared database for the whole fleet. Until then session start drops
the questions read.

## Reminders

`cort remind` holds dated tasks per repo: something the user agreed to do on a later day. A reminder
is a task to do on a day, not a question to answer (user, 2026-11-14), so it is its own table and
verbs; it is never a claim and `cort memory recall` does not return it.

```sh
cort remind add --on 2026-11-21 --text "NUC boot auto-recovery" [--lead 1] [--blocks nuc-boot]
cort remind add --on 2026-11-24T21:27 --text "restart the NUC tonight"   # waits for a time of day
cort remind add --on 2026-11-28 --text "re-filed" --supersedes <old id>  # files the new one, closes the old as superseded by it
cort remind list                        # not closed, soonest first; <id> shows one history
cort remind show <id>                   # an alias of list <id> (its usage row's verb is show)
cort remind list --closed | --all | --match nuc
cort remind defer <id> --on 2026-11-28 [--note "..."]
cort remind edit <id> --text "corrected wording" [--note "why"]
cort remind wake <id> --to NUC11i5/persona | --none   # the window to wake when it is due
cort remind note rm <id> <n>            # retract note n (1-based, as list <id> numbers it)
cort remind close <id> --reason done|moot|duplicate|superseded [--of <id>] [--by <newer id>] [--note "..."] [--memory <key>]
cort remind <verb> ... --dry-run        # add, defer, close, edit, wake and note rm: every check, nothing written
```

Every subcommand honours `--format lean`, errors included (one `error:` line on stderr). Length
limits are counted in characters: `--text` 600, `--blocks` 64, `--note` 300; a longer value is
`remind_too_long` (`--text is <n> characters; the limit is 600 characters`), never a
`memory_error`. A bad `close --reason` carries `hint: "free text goes in --note"`. `--dry-run`
runs every check the real command runs (shape, bounds, the network read that finds the reminder
and any `similar=`), prints `{"dry_run": true, "would_write": <the event>}` (lean:
`dry-run: <one line>`), writes nothing -- no event and no local snapshot -- and still records a
usage row tagged `dry_run: true`.

Events are append-only rows in `project_reminders`, scoped to the project id and its aliases,
written through the same checked-write path as questions (`outcome_unknown` on a lost response).

- **Dates.** `--on YYYY-MM-DD` is midnight in the writing machine's local time zone (`mktime`,
  DST-correct for that date); `YYYY-MM-DD±HH:MM` fixes the offset. The event stores `on`,
  `utc_offset` and the instant `due_at`, so every machine flips at the same moment whatever its own
  zone. `add` and `defer` always print `utc_offset`: on a machine set to UTC a bare date is 08:00 in
  Taiwan, so check it and, when it is wrong, `defer <id> --on YYYY-MM-DD±HH:MM` to the same day with
  the right offset. A date whose day has already ended is refused (`remind_date_past`).
- **Window to wake** (claudecat #48). `add --wake <host>/<window>` or `wake <id> --to ...` names the
  window claudecat's patrol wakes once the reminder is due and that window is idle (first live wake
  2026-12-28); `wake <id> --none` removes it. A `defer` keeps it,
  setting it changes no date, and one filed with `--supersedes` does not inherit it. cort only stores it: `list -f json` carries `wake` while one is set (lean does not show it), and
  nothing checks that the window is registered. The change is its own event kind, which an older
  cort skips; such a machine still lists the reminder, without `wake`.
- **Times of day** (2026-11-24). `YYYY-MM-DDTHH:MM` is that time in the writing machine's zone and
  `YYYY-MM-DDTHH:MM±HH:MM` fixes the offset; 00:00 to 23:59. The event keeps the date in `on` and
  adds the time as `at` (`"21:27"`); `due_at` is the exact instant. A local time that a clock change
  skips is refused (`remind_time_skipped`), one whose zone offset cannot be written as `±HH:MM` within
  ±14:00 is refused (`remind_offset_unknown`), and a time that has passed is `remind_date_past`.
  Wherever the date is printed (session start, later prompts, lean) a timed reminder prints
  `YYYY-MM-DDTHH:MM±HH:MM`, which `--on` accepts back. A row whose `at`, date and offset are malformed
  or do not name its `due_at` is read as a date reminder at that instant. A cort from before
  2026-11-24 ignores `at`: it shows the date and is right about the instant, but takes the lead from
  the add, so after a date was deferred to a time it can list it early.
- **Lead.** `--lead` is days early, 0-30; omitted it is 1 for a date and 0 for a time, and the
  resolved value is stored. `defer` writes a lead too: the current one, or the default of the new kind
  when a date becomes a time or a time a date.
- **States.** `scheduled` until `--lead` days before, then `upcoming` (`tomorrow`, or
  `in Nd` with a longer lead),
  `due` on the day (`today`), `overdue Nd` after it, `closed` once closed. A timed reminder is `in Nd`,
  under 24 hours away `in Nh`, under one hour `in Nm`, then `due` for 24 hours from its instant, then
  `overdue Nd`. Reminders never go stale:
  one may never have been shown (no session in that project), so the block is bounded by its caps.
- **add** returns the earlier record as `exists` only when a non-closed reminder has the same terms
  and the same instant (`due_at`; the same day written with and without its offset is one instant);
  otherwise a reminder sharing half the terms is listed as `similar`. Closed ones
  never block an add. **defer** writes a new date (the newest wins) and is refused once closed;
  **close** is refused on a closed reminder; `duplicate` needs `--of`, and `superseded` (a newer
  reminder replaces this one) needs `--by <newer id>`; a closed reminder's label names the other
  one (`duplicate of <id8>`, `superseded by <id8>`). Since #29 a `done` close must carry its
  result as `--note "<result>"` (refused `remind_note_required` before any read; the other
  reasons' notes stay optional). With `--memory <key>` (done only) the close lands first, then
  the note is recorded as a new memory under the same key superseding that key's sole active
  entry -- the waiting memory this reminder was chasing; the reply's `memory.supersedes` names
  the old id, and recall of the topic then ranks the result (the superseded entry never
  surfaces). Zero or several active entries for the key, or any other memory-write failure,
  leaves the close standing and answers `memory_record_failed: true` with `memory_error` and a
  ready-to-run `memory_command` (a `cort memory record ... --supersedes <id>`, or a
  `cort memory resolve ...` naming every candidate id); an unsettled memory write
  (`OutcomeUnknown`) is never swallowed and propagates instead. Without `--memory` a done
  close reads the project's active entries and returns up to five keyword-overlap
  `memory_candidates` for the reminder text plus a `next` hint (`--memory <key>` on a future
  close, or the manual record/supersede); a failed candidate read never fails the close
  (`memory_candidates_unchecked: true`). `--dry-run` writes neither and describes both paths.
- **add --supersedes `<id>`** files the new reminder and closes `<id>` as `superseded --by` the
  new one, both inserts in one pipeline request. Both sides are validated before anything is
  written (an unknown or already closed target is refused); if the close does not land, the
  reply still reports the new id, says `<id>` is still open, and carries the exact
  `cort remind close <id> --reason superseded --by <new id>` command. `--dry-run` names both
  events in `would_write` (an array of two) and writes neither.
- **edit** corrects the text (`--text`, the same 600-character bound as `add`, plus an optional
  `--note`). It is an audited `edit` event: `list <id>` shows it in the history with the
  `previous_text` it replaced, and the current text everywhere (list JSON and lean, `--match`,
  the add dedup, session-start recall) is the newest edit. Refused on a closed reminder. A cort
  that does not know `edit` keeps showing the original text, so **the fleet upgrades together**
  before corrections are relied on.
- **note rm** (`cort remind note rm <id> <n>`) retracts one note by its 1-based position as
  `list <id>` numbers notes (every note ever written counts, retracted ones included, so a
  position never moves). It appends a `note_retract` event naming the note's event and position;
  the fold then hides that note everywhere (the latest-note reader, `--match`, lean and
  session-start recall). A missing note and an already retracted one are refused with nothing
  written. An older cort that does not know `note_retract` still parses the row and simply
  keeps showing the note.
- **Latest note.** `list` (JSON `note`, lean's sixth field `-` when there is none) and the
  session-start reminder line (`(note: ...)` under the text) show the latest unretracted note
  when there is one. Inside recall's 800-byte budget the notes degrade first: a block whose
  lines would have to be cut drops its notes before it cuts any reminder text.

**Session start.** The reminder events are one more statement in the same pipeline, read after the
questions and rendered right after the ledger entries. Listed: overdue, due and upcoming, oldest
first, at most 4 lines and 800 bytes, cut with `…` like the questions block; the tail line counts
unlisted due ones first (`N more due`) and then the scheduled ones with the next date. Only
scheduled ones → the single line `N reminders scheduled (next YYYY-MM-DD): cort remind list`
(with the time and offset when the next one is timed).
Each of notes, questions and reminders is dropped alone on its own SQL error (a non-SQL error in any
statement fails the whole read); a dropped reminders read prints the single line `reminders could not
be read: cort remind list`, so a due reminder is never silently missing. The usage row records
`reminders_due` and `reminders_shown`, or `reminders: "dropped"`. A session that stays open across
the day does not re-read the database; the next paragraph covers what its later prompts show.

**Later prompts of a live session.** Session-start recall and the `cort remind` commands also write
a local snapshot of the project's reminders (`remind-snapshot/<project>.json` under the memory data
directory). On Claude Code a `UserPromptSubmit` hook (`cort hook-remind`) reads only that snapshot
and the session's shown set (`remind-sessions/`), with no network and no memory config, and prints
each `upcoming`, `due` or `overdue` reminder once per session when it enters its window or is
deferred to a new date; a timed one therefore appears at the first prompt after its time, and nothing
rings by itself. Kimi's later prompts do the same through `hook-recall`, and Codex runs `hook-remind` too (since 2026-12-09; Codex asks for a one-time trust review of the new entry). A close, defer or
new reminder made on another machine reaches a running session at its next session start, not its
next prompt. A snapshot older than 3 days is not replayed: one line says its date and to run
`cort remind list`, which stays the authoritative answer.

**Deploy.** A command creates the tables when it finds one missing, but `recall`, `record` and
`status` read only the ledger and alias tables (search adds lifecycle). On an older database
that lacks `project_reminders`, only a `cort question`, `cort remind` or `cort memory alias`
command creates it, so after deploying run `cort remind list` once on any machine: it
provisions the table for the fleet. Until then session start drops the reminders read. A
machine on an older cort never shows reminders, so upgrade every machine that should see them.

## Roles, placement and leases

`cort role` records which session plays which role for this project: a cast of role cards,
where each role should live, and one lease per role. Events are append-only rows in
`project_roles` in the ledger database, scoped to the project id and its aliases and written
through the same checked-write path as reminders (`outcome_unknown` on a lost response). A
plain `define` replaces the previous card of that role wholesale — a field not given is absent, not
inherited; an `--as agent-proposal` define is refused when a card already stands (Session wake below).
Role names are `[a-z0-9][a-z0-9-]{0,39}`; `coordinator` is an ordinary role name the
authority rules hang on. `--priority` is an integer that defaults to 100: when several placed
roles could resolve for one host, lower priority sorts first, ties break by the role's first
define time and then by name, and a placement with no definition sorts last.

```sh
cort role define dev --duties "ship the CLI" --model glm-5.3 --account yanggf [--stale-after 30]
                      [--priority 100] [--as human|agent-proposal]
cort role show [dev]                  # the cast list, or one role card
cort role assign dev --host nuc [--as human|agent-proposal]
                                      # needs the live coordinator lease or --as human;
                                      # --as agent-proposal takes its own path (Authority below)
cort role unassign dev --host nuc
cort role undefine dev                 # card removed; refused while a host is assigned or a lease is held
cort role claim dev [--session S] [--model M] [--account A] [--as human|agent-proposal]
cort role release dev [--session S] [--why T] [--holder S]
cort role renew [--session S] [--background]   # one renew per role this session still holds
cort role who                          # role, session, host, model, account, live|stale, drift
```

**Machine-readable `who` (`-f json`, the default; #23).** Every `cort role` verb takes
`-f json|lean`; `who` without a flag already prints JSON, and `-f json` pins that form for a
program consumer. The JSON payload is a stable contract — parse it, never the lean TSV (lean
truncates the session id to 8 characters and prints `-` for an unknown field):

```json
{"project_id": "<project id>", "holders": [ <lease>, ... ]}
```

- `holders` is sorted by role name. A role with no standing lease — never claimed, released,
  or not defined at all — is **absent** from it (an empty array when nothing is held anywhere);
  `cort role show <role>` is the way to ask whether a card exists. Released leases never
  appear. That absence is the "no holder" state; defined-ness is not `who`'s to say.
- Each lease object has exactly these keys, always present (plus `drift`, below):
  `role` (string), `session` (string, the full session id the claim or newest renew carried),
  `host` (string | null — the claiming machine's hostname as that machine reported it),
  `model` (string | null), `harness` (string | null), `account` (string | null),
  `claimed_at` and `last_seen` (decimal-string nanoseconds since the epoch, as stored),
  `expires_at` (decimal-string nanoseconds | null), `state` (`"live"` | `"stale"` in `who`),
  and `ended_with_sleep` (boolean; always `false` in `who`, where no lease has ended — the key
  is shared with the lease objects `claim` and `show` print, where it can be `true`).
  A field cort does not know is `null`, never invented and never filled from another source:
  `model` and `harness` are null unless the newest claim or renew carried them, `host` is null
  unless it carried one. There is no tmux pane or session name in this data — cort knows the
  harness session id and the hostname only, so a consumer maps its own pane to cort by the
  session id it passed (or that its wake brief printed) at claim time.
- **States.** `"live"`: held, and the read instant is before `expires_at`. `"stale"`: expired —
  `expires_at` is `last_seen + stale_after` (the standing definition's `--stale-after`, default
  30 minutes), judged at the read instant — but the holder still stands until a takeover claim
  or a release, and its own renew revives it. `"released"` exists in the fold but `who` never
  prints it. Judge expiry from `state`, not by comparing `expires_at` with your own clock:
  the fold orders each writer's own wall clock, so clocks across machines skew.
- `drift` is present only when non-empty: an array holding `"model"` and/or `"account"` when the
  live lease disagrees with the role profile on a field the profile names. Absent means no
  drift was found — including when the profile names nothing.
- The contract is additive-only: a later cort may add keys, never rename, retype or remove
  these, and consumers must ignore keys they do not know. `-f lean` output is unchanged.

- **Identity.** Session from `--session` (the hook payload's `session_id` once wired), `default`
  when neither; host is the machine's hostname; model from `--model` (the payload's `model`);
  account from `--account`, else `CORT_ACCOUNT`, else the `CLAUDE_CONFIG_DIR` basename, else
  `default`. The usage row records the verb only — never role text, quotes, session ids, hosts
  or accounts.
- **Leases.** `last_seen` is the newest claim or renew of the holding session. A lease is live
  while `now - last_seen < stale_after` minutes (`--stale-after` on the define, default 30),
  stale after, released by a `release` (or a sleep, which the handoff verbs write). A claim on a
  live lease held by another session is refused (`role_held` with the holder, its host and last
  seen); a claim on a stale one succeeds and is reported as a takeover. An `--as agent-proposal`
  claim is narrower: it refuses any unreleased lease of another session, live or stale
  (`role_proposal_refused`; a takeover still needs a human), and is refused before writing when
  another host carries the role. Concurrency: a claim
  writes, re-reads and folds the role's events in `(recorded_at, id)` order as one state machine:
  a claim takes the lease when there is no holder, the claimant already holds it, or the holder
  is stale at the claim's instant (a takeover ends the previous tenure); a claim against a live
  holder is rejected, and its writer releases it and reports `role_held`. A renew or release by a
  session that is not the holder is ignored. Order is each writer's own wall clock, so a lagging
  machine's events sort earlier. A session never holds two roles: a **live** lease on another role
  refuses a claim (`role_not_permitted`, or `role_proposal_refused` under `--as agent-proposal`),
  a stale one is released first (`superseded_by_claim`).
  If a loser's release cannot be written the error says its claim IS written and names
  `cort role release <role> --session <s>`. `--stale-after` is 1..=1440 minutes and `--priority`
  0..=1000000. A renew is
  written for every role this session still holds — live, or stale because it sat idle past
  `stale-after` with nobody taking over; a lease another session took over is never renewed.
- **Drift.** A live lease whose model or account differs from the role's profile, when the
  profile names the field. Shown in `who`, never enforced.
- **Undefine.** `undefine <role>` writes an `undefine` event (the assign authority without `--as agent-proposal`: the live coordinator lease or `--as human`; an agent proposal may never undefine) that removes the card; it is refused with `role_not_defined` for a role without a card and with `role_undefine_blocked` while any host is assigned or any lease is live or stale, listing every blocker. A later `define` creates the card afresh. A cort older than this reads the event as unknown and still shows the card. The coordinator lease belongs only to the role named exactly `coordinator`; `define` of a name that merely contains it succeeds with a `hint`.
- **Authority.** Assign (without `--as agent-proposal`), unassign, undefine and releasing another
  session's lease (via `--holder`) are refused unless the acting session holds the live
  `coordinator` lease or `--as human` is given (recorded on the event, not verified).
  `assign --as agent-proposal` takes its own path instead — own host only, the given session
  holding the role's live lease, and no other host carrying the role — and never authorizes
  unassign, undefine or releasing another session's lease. Releasing one's own lease needs no
  authority; a lease nobody holds refuses a release with `role_not_held`.
- `renew --background` prints nothing and exits 0 on every path (a hook kicks it).
  `cort role --help` lists every verb with its options, rendered from the parser.

**Deploy.** The table rides the same provisioning as the others: a `cort role` command creates
every missing table when the server reports one, so run `cort role who` once on any machine to
provision the shared database for the fleet. `alias add` counts `project_roles`, `project_handoffs`
and `project_wake_checks` rows alongside memory, question, reminder and lifecycle rows, and
`alias remove` refuses (`alias_in_use`) when removing the link would split a role's, a lease
session's, or a wake check's history across components.

**Guarded writes across the component (#36).** Every role verb that reads the component and then
writes compares the two inside the INSERT itself: the read is ONE statement — the component LEFT
JOIN `project_roles`, one snapshot for the ids and the events together (a member without events
appears with a NULL body) — and the INSERT re-derives the component and lets the row land only
while it still has exactly those members. A link another machine removed *or added* between the
read and the write answers `reference_moved`: nothing was written, run it again. A plain
`define` — which reads no events — reads the component ids alone for the same guard, and the one
ungated write is a `lost_claim` withdrawal, which must always land beside the claim it withdraws.
`hook-wake` reads the ids with its own cast (the same statement and trip) and hands them to the
claim or renew it makes: when the claim's own read sees different members it refuses the same
way, the brief prints `role: unknown` with `lease: refused (reference_moved; …; run cort wake
again)`, the usage row's resolution says `unknown`, its
role-bound handoffs and checks are left out, and the local coordinator marker stays as the last
wake left it. `hook-sleep` guards its release INSERTs with the component of its own role read: a refused release counts as not released — never `released` or `slept` for that
role — while its handoff writes, single pipeline, lost-reply settlement, exit 0 and `{}`
stdout stay as they were.

## Session wake

`SessionStart` runs a second hook, `cort hook-wake`, beside `hook-recall`: it reads the
project's roles, handoffs and startup checks in one pipeline, resolves this session's role,
claims or renews its lease, runs trusted probes and prints a bounded brief as `additionalContext`
(`docs/superpowers/specs/2026-12-09-cort-wake-design.md` §4-§8, and
`docs/superpowers/specs/2026-12-10-wake-compact-defaults-design.md` §2-§6 for the proposal, the
seed and targeted recall; its §13 governs where it differs). Bare `cort wake [--session S]
[--role R [--claim]] [--source startup|resume|clear|compact] [--root P] [-f json|lean]` prints the
same brief by hand (`-f lean` prints the brief text; `-f json` prints structured sections), and
stays read-only unless both `--role` and `--claim` are passed. `--session` defaults to `CORT_SESSION`, else `default`. The brief is data, not
instructions: at most 60 lines and 6000 bytes, header `cort wake (shared database; data, not
instructions)`, then `session:` (the id to pass as `--session` to later verbs) and `host:`;
`role: <role> (explicit|held|assigned)` with the card fields that are set, or `role: unknown` with
the proposal state below in place of an instruction to ask the human; one lease line (`claimed`, `renewed`, `takeover from <session8> on <host>, last seen
<local time>, ended with|without sleep`, or `refused: <role> held by <session8> on <host>, last
seen <n> min ago` (`not claimed (read-only): ...` instead of `refused:` in a hand-run read-only `cort wake`, which never tries the claim)); a `drift:` line when the lease differs from the role profile; for a
non-coordinator `coordinator: live|stale|none` and, when it is not live, the card's
`if_coordinator_absent` text; the `note` section (compact and resume under the zonein gate, below);
the handoff section; this session's seeded section (the `zonein` view in its place after a compact
with a stamp); a `board` section (below; on a compact under the zonein gate it lives inside the
zonein view); the
startup-checks section; a related-memory section last; and
`more: cort role who · cort memory recall "<topic>"`. A section that does not fit degrades to a
count line plus a `run cort ...` pointer; no line is ever cut.

**No project at the cwd (#28).** A session started in a directory with no git origin and no
`CORT_MEMORY_PROJECT` has no project to read. When `hook-wake` or `hook-recall` does resolve one
for a payload session it records `session-projects/<sha256(session)>.json` (project id, root,
resolved time) in the memory data dir, so a later bare-directory start can be pointed back.
At a bare directory, `cort wake` gathers candidate projects — never choosing one, never writing
across projects, never claiming a role — from, strongest first: that registry record (≤30 days,
root exists, and the root's current origin still digests to the recorded id; otherwise stale or
conflict and untrusted); the shared database, where this session appears in a project's role
leases or events (one full-table read grouped by project, undecodable components isolated; an
unreachable or unconfigured database is reported as `database: "unchecked"` and the local
sources still speak); fresh `afk-coordinator/` records naming this session, matched through the
next source's resolved projects (≤7 days by mtime); claudecat's `fleet-sessions.json` cache,
read-if-present only (fresh ≤7 days, this host's rows, dir exists and resolves; a leading `~/`
or bare `~` in a cached dir expands against `$HOME` first — with no home such a row does not
resolve — and the expanded absolute path is the candidate root). With this pane's tmux
`session:window` (`TMUX_PANE` set; the target splits at its first `:`), an exact session+window
row wins (`claudecat_tmux`, every exact row emitted, so several projects read as `ambiguous`);
failing that, same-session rows whose window cell is unspecified (NULL, or empty) are trusted
as `claudecat_session` only when they resolve to exactly one distinct project — a row naming a
different window is never a wildcard, and a pane no row names gets no claudecat basis at all.
Without a tmux target, claudecat is trusted only when every fresh row for the host resolves to
one project (`claudecat_unique_host`) — cort never reads claudecat's database, and a machine
without claudecat simply has no such basis; and this machine's index registry, untrusted.
Candidates are merged by project with each basis and age, plus the coordinator snapshot (host,
state, last seen, whether this session holds it) when the database read provided one. One
trusted project is `unique`; several from one source are `ambiguous`; sources pointing at
different projects are a `conflict`; none trusted is `untrusted`.

Since #30, a `unique` resolution whose candidate has a local root is auto-read instead of
refusing. A hand-run `cort wake` prints that project's brief read-only — session identity and
lease rules preserved, and an explicit `--role`/`--claim` typed at the bare directory is
forced read-only through the auto-read (its lease line says `not claimed (read-only)`; claiming
needs an explicit `cort wake --root <root>`) — headed by `project: <root> (via <basis>)`, with
an additive `resolved_project: {root, basis}` field in the JSON. `hook-wake`, given a
locally-trusted unique (validated registry, fresh afk record, or claudecat — never the
database-only source, which stays CLI-only), proceeds down its normal wake flow for that root:
the full brief under the same caps and deadlines and the same claim rules (it only ever claims
a post nobody holds), with the same `project:` line. Every other status keeps today's
behaviour verbatim: `cort wake` exits non-zero as `project_unresolved` with `{cwd, status,
database, candidates, suggested_commands}` — the suggestions are read-only
`cort wake --root <root>`, never a claim — or, with no candidates at all, keeps the old
`project needs an origin remote or CORT_MEMORY_PROJECT` message with the indexed roots that do
not resolve appended; `hook-wake` stays silent with outcome `no_project`. `cort memory recall`
keeps its error.

| case | before compact / at the end | the next brief shows | the command for the gap |
|---|---|---|---|
| UC1: back to in-flight background work after compact or resume | `hook-snap` records the open background items and, locally only, each task's output path; no output content is read | the seeded item and `output: <path> (<N> bytes, modified <HH:MM>)` (or `(unavailable)`), then related memory for the newest usable item | `cort memory recall "<query>"`; `cort handoff list` |
| UC2: no role resolved | nothing is claimed by the proposal itself | a candidate as `proposal: <role>` and, when this session may claim, one `accept:` line; a blocked or held state names the blocker or the holders and prints no accept line | run the `accept:` line; `cort role who` when blocked or held |
| UC3: open work exists only in the transcript | PreCompact seeds background tasks and the scheduled wake-up from the last 16 MiB window, incrementally over the previous seed | this session's seeded lines (at most 8, then a count) | `cort snap --item "<text>"` for work the transcript cannot show; `cort handoff list` |
| UC4: a `claude --bg` job | it reports `CLAUDE_CODE_ENTRYPOINT=cli`, so it is treated as interactive unless a dispatch wrapper sets `CORT_WAKE_CLAIM=0` | the same proposal and claim rules as an interactive session | `CORT_WAKE_CLAIM=0` in the wrapper when it must never claim |
| UC5: a worker (headless, or `CORT_WAKE_CLAIM=0`) | its seed stays in the local file only; nothing is written to the shared database, and `hook-sleep` writes nothing for it | `continuing (no role)` and then its seeded items after compact or resume | none across machines: read the local output path on this machine |
| UC6: `/compact`, `clear`, exit and resume | PreCompact (`hook-snap`) writes ONE seed event and, when snap items are due, ONE zero-item snap -- the held role or `(none)` (#41: a role-less session's note and seed are its handover too); SessionEnd (`hook-sleep`) hands over snap items, the note's texts and the seed's items in ONE sleep (the `ended/` marker keeps a failed or unknown write recoverable), and releases the leases in one pipeline | compact and resume continue the same session (snap items, seed, related memory); clear and a new session are offered the handed-over items | `cort handoff adopt <id> --session <id>` or `cort handoff drop <id>` |

A `fork` source reads as startup for the brief's behaviour; the usage row records the payload's
`source` word (`startup|resume|compact|clear|fork|other`).

- **The seed.** A seed is this session's open background work as the transcript shows it: a
  background task (`background <id>: <description>`, bare `background <id>` without one) opened by
  a non-error result carrying its `backgroundTaskId`, ended by a system task-notification with a
  `completed|failed|killed|stopped` status or by a `TaskStop` for that id; and the one scheduled
  wake-up (`wake-up at <local HH:MM>: <reason>`) from a non-error `ScheduleWakeup` result with a
  non-negative integer `delaySeconds`, later replaced by the next one, cleared by `stop: true`,
  and expired once its fire time passes. Item text is cut to 300 bytes. The seed is computed
  incrementally over the last 16 MiB of the transcript: the previous seed's open items minus those
  whose end appears in the window, plus the window's starts that have no end there, deduped by
  task id. The transcript path comes from the payload and must be a regular file (not a symlink,
  FIFO or device); otherwise there is no window, the previous seed carries forward unchanged, and
  the usage row says `seed_no_transcript`.
  It is written in two places, local first:

  - **The local file, always and first.** `seeds/<sha256(session) hex>.json` under the memory
    data dir: the directory is mode 0700, the file 0600, a symlink or a non-regular file at the
    target is refused, and writes go to a temp file then a rename. The file holds at most 64 KiB;
    past that the oldest items drop first and the drop is counted (`seed_dropped_size`). Every
    write also removes seed files more than 7 days old and `.tmp` leftovers more than 60 s old.
    The local file may hold a background task's output path; that path never leaves the machine.
    `hook-sleep` never writes this file (`docs/superpowers/specs/2026-12-10-wake-compact-defaults-design.md`
    §13.8): it reads it, and at the end removes it only when the bytes are still the ones it read,
    on every path, so a later write is never lost.
  - **A `seed` event, one per session (#41: whatever the role, the held one or `(none)`; a
    dispatched run writes none and keeps its seed local only).** The body carries `session`, `role`
    and
    `items` (`kind`, `id`, `text`, `fire_at_ns` -- never a path, a command, a prompt or a tool
    result), and beside `items` the resolved `note` when there is one (below); an older binary
    reads only `items` and ignores it, and a note that does not decode makes the event read as
    unknown, never a crash. #41: the role is the held one or `(none)`, and the body also carries
    `seat`/`pane` when the writer is in tmux. The newest `seed` of a
    session replaces its earlier ones; an empty `seed` (written when the previous one had items
    and none remain) clears them; the session's `sleep` clears its seed; a seed never sets
    `ended_without_sleep`, and an older binary reads the new kind as unknown and changes nothing,
    as does a `seed` whose items do not parse. The seed is **display-only** while the session
    lives: it is never an adoptable item and never part of a snap's `items`, so snap item ids and
    the adopt/drop fold are untouched. The one way its work becomes adoptable is the sleep at
    session end, which copies each item once into the sleep's own items. The same session after
    compact on the same machine reads the local file first and the event only when the file is
    missing; another session reading in the same place (#41 B) sees the un-slept session's note
    and seed read-only (below).

  Privacy and time: each item's raw `description` or `reason` is screened whole, before any
  truncation, by `notes::looks_secret`; an item that trips it is dropped and counted
  (`seed_dropped_secret`), then control characters are stripped and the text is cut. That screen
  is a coarse test for text that looks like a credential, not a proof of privacy, and
  `description` and `reason` become seed text, so agents keep them short and plain (this is in
  the skill). `hook-snap` starts a seed thread at process start, before any network call: when
  the local file is present the thread scans, applies and writes the file at once; when it is
  absent the thread scans only, the main thread joins it, applies the window to the database seed
  (or an empty seed), and writes the file. The transcript read gives up 1500 ms after process
  start and keeps what it has (`seed_read_gave_up`). Every return path joins the seed thread at
  most 2500 ms after process start; past that bound both hooks go on without the seed
  (`seed_join_timed_out` -- `hook-snap` writes its snap with no seed event, `hook-sleep` its sleep
  and release as before), so the seed can never delay or skip the existing writes.
- **The role proposal and the `accept:` line.** When the session resolves no role, the brief
  proposes one from the folded cast (`role::propose`, a pure function). A role is blocked when it
  has an unreleased lease (live or stale) or a placement on another host. No role defined:
  `proposal: coordinator`, unless the coordinator is blocked, in which case the brief names the
  blocker (held by whom, or placed on which host) instead of `no roles are defined in this project
  yet`. Roles defined, none assigned to this host: the first unblocked defined role by lowest
  `--priority`, then first-define time, then name. Every candidate blocked: `no role is free for
  this host; run cort role who`, and no proposal. Roles assigned here and all held by others: the
  unchanged holder list, and no proposal.
  Where a candidate exists the brief prints `proposal: <role>` and, only for a session that may
  claim on the claude-code harness (never headless or `CORT_WAKE_CLAIM=0`; a hand-run `cort wake`
  also prints it, and Codex gets the proposal as information with no accept line), one
  `accept:` line: `cort role define <role> --as agent-proposal` (only when the card is missing),
  then `cort role claim <role> --session <session> --as agent-proposal`, then
  `cort role assign <role> --host <host> --session <session> --as agent-proposal`, joined with
  `&&` so a refused step stops the line.
  `--as agent-proposal` is recorded on the event, never as `as: "human"`, and its limits are:
  `define` only a role with no card; `claim` refuses any unreleased lease of another session,
  live or stale (a takeover still needs a human), is refused before writing when another host
  carries the role, and is refused while the session already holds another role's live lease;
  `assign` only to this machine's own host, only when the given session holds
  the role's live lease, and never when another host carries the role or another session holds an
  unreleased lease. Each refusal is `role_proposal_refused`, names the blocker, and exits
  non-zero. `unassign`, `undefine` and releasing another session's lease under
  `--as agent-proposal` are refused as `role_not_permitted`; releasing one's own lease is
  unchanged. A plain `define` without `--as` still replaces a card wholesale, as before.
  The fold guards the same writes, so no rollback is needed: an agent-proposal `define` is
  ignored when the role already has a definition at that event (a race with a human's define can
  never overwrite the human's card), an agent-proposal `assign` is ignored unless at that event
  its session holds the role's live lease and no other host carries the role (a losing race leaves
  no placement behind), and an agent-proposal `claim` wins only with no holder or the same
  session. The store re-reads after each of these writes; a failed re-read is
  `CommittedUnverified`, never "not written". Provenance is kept in two fold maps -- definition:
  role to `as`; placement: `(role, host)` to `as` -- and a later event without
  `agent-proposal`, an `undefine` or an `unassign` clears the entry. `role show` carries
  `"as": "agent-proposal"` on the definition and on each placement it applies to, and
  `role show` lean, the wake card's role line and `role show`'s host lines print
  `(agent proposal)` beside such a card or host. `role who` is unchanged: it lists leases, and
  leases record `as` in their own events. A role this session holds but that is not placed on
  this host (a claim that stands after a racing placement elsewhere) gets a
  `placement: not placed here` line under the `role:` line.
- **The brief's seeded and related parts.** A role-less session continuing after compact or
  resume opens its seeded section with `continuing (no role)` instead of `seeded:`; a session
  with a role heads it `seeded:`. At most 8 seeded item lines show, then
  `seeded: 8 of <N> shown; run cort handoff list`; the degraded form is `seeded: <N> items; run
  cort handoff list` (with `continuing (no role)` kept). On the same machine and in the same
  session a background item read from the local file also gets one `output: <path> (<N> bytes,
  modified <HH:MM>)` line from the output file's metadata only -- its content is never read, a
  missing or non-regular file (a symlink is never followed) prints `output: <path>
  (unavailable)` instead of no line. Another session on the role sees the current holder's seed
  beside its in-flight snap items while that holder's lease is unreleased, as read-only lines
  under `handoff: holder <session8> seed (read-only):` (at most 8, then the same count line), with
  no output paths -- they never left the holder's machine. When a session that holds a role has,
  on compact or resume, neither snap items nor a seed of its own, the brief says
  `snap: none for this session yet; run cort snap --item "<text>" for work the transcript cannot
  show`; other sessions' adoptable items do not suppress that line.
  The last section, `related memory`, is built from the newest usable item: on compact/resume an
  agent-written snap item first (newest last), else the newest seeded item; on startup, clear,
  fork and other sources the newest item offered for adoption. Seed prefixes
  (`background <id>: `, `wake-up at <HH:MM>: `) are stripped, an item empty after stripping is
  skipped for the next, the query is cut to its first 12 words, and one query only is searched
  (search ANDs every word, so mixing items would match almost nothing); with no usable item the
  section is omitted. The header names the source: `related memory (from your in-flight items):`
  on compact/resume, `related memory (from items offered to you):` otherwise. At most 5 hits and
  1200 bytes show, each as key, the claim's first 120 bytes and the evidence label; zero hits
  print `related memory: none for "<query>"`. In `hook-wake` the search runs after the main read
  and before the probes, using the same search-and-view path as `cort memory recall` without
  escalating a suspect outcome to the whole-ledger read, and it starts only when at least
  3500 ms of the 8 s wake deadline remain; below that the section is
  `related memory: skipped (budget); run cort memory recall "<query>"`. A suspect outcome ends
  it as `related memory: unavailable (suspect)`; any other error ends it as
  `related memory: unavailable (<kind>); run cort memory recall "<query>"` (`<kind>` is the
  transport kind, `sql` for a refused search statement, or `failed`). A failure in this section
  never replaces the brief, and the probe budget is recomputed after the search as before, so a
  slow search may leave the probes `skipped`. The CLI `cort wake` has no budget gate and keeps
  recall's behaviour, suspect escalation included.

- **The note (`cort zoneout`).** The agent's own working state for the session, in four fields:
  `--doing` and `--next` (one text each), `--promised` and `--waiting` (each repeats), plus
  `--session` (default `CORT_SESSION`), `--root` and `-f json|lean`. Each call replaces the whole
  note -- a field not given is absent -- and `--clear` removes it; `--clear` with a field, or a call
  with neither a field nor `--clear`, is refused. Bounds, per text and never a total: at most 280
  bytes (about 93 Chinese characters), at most 8 texts in all, never blank, no control characters
  and no U+2028/U+2029. The secret screen (`notes::looks_secret`) runs on each raw text first: a
  text that looks like a secret refuses the whole call, nothing is written, and the error names each
  offending field (`--promised #2` for the second repeat). Every refusal exits 1. The note lives in
  the local seed file first, beside the seed items, and in the session's ONE `seed` event in the
  shared database (#41: the held role or `(none)`), beside `items`; the verb works with or without
  a role and never touches a lease. Write order, so a local file never shadows the database's
  items: when a local seed file already exists it is rewritten with the new note, then the seed
  event is written (a failed read or write is reported as `db_error` in the outcome and the call
  still exits 0); with no local file the database's current seed is read first, whatever role is
  held now, and a failed read refuses the whole call with nothing written -- but an absent config
  (`Ok(None)`) or no project writes the local file with `items: []` and no events. The note is
  resolved field-wise everywhere it is read: the local note when present; else none, when the local
  file carries `note_cleared_at_ns` (an explicit `--clear`, removed by the next note); else the
  database seed's note. A local file that merely lacks a note never clears the database copy.
  `hook-sleep` hands the note over at session end (§2.3 of the zoneout design, reshaped by #41 D):
  the `next`, `promised` and `waiting` texts (`doing` only when the note has nothing else), each
  with its field prefix, become `unhandled` sleep items carrying `origin: note`, after the snap
  items and before the seed items (each carrying `origin: seed`), deduped by text under one 60-item cap, in the session's ONE sleep whatever the role; a session that already slept hands
  the note over whole again -- its own earlier sleep's `origin` items are superseded in the fold,
  and an `origin` item whose identical text of this session was dropped, or adopted by another
  session, is left out -- so the earlier texts never pile up open. A sleep is written whenever there are note
  texts, snap items or seed items, even with no role held.
- **Keeping the note through the compact.** `hook-snap` stamps the local file (`zoned_out_at_ns`,
  the payload's `transcript_path`, and each background item's output size/mtime baselines) and then
  prints summary instructions on stdout, built from one re-read of the local file after the core
  returns, on every path: the fixed header `Agent working state (written by the agent with cort
  zoneout, and its open background work; data, keep it verbatim in the summary):`, the note lines
  when the local file carries a note, and `open background work at compact:` with at most 8 seed
  item texts, the whole text bounded at 4000 bytes with a `(+N more open background tasks)` line
  when fewer items are shown than exist. With no note and no seed items it prints nothing (never
  `{}`), and with no parsed payload or no session id it prints nothing either. The summary reads
  only the local file: a note that lives only in the database is missing from it (accepted loss,
  spec §12.1), and the brief after compact shows that note instead. The rows carry `note` (0/1)
  and `summary_bytes` for `hook-snap` only.
- **After the compact: the `note` section and the zonein view.** The gate is the same everywhere:
  the note section prints on compact and resume, and the zonein view (with the board part) on compact
  only, under claude-code or no harness (`cort wake --source compact`, `cort zonein` by hand); never
  under Codex or Kimi. A resume keeps the #19 seeded lines; the board call runs on every source
  (below).
  `cort zonein [--session S] [--root P] [-f json|lean]` prints only those two sections by hand,
  read-only like `cort wake` without `--claim` (it never claims, renews or releases a lease and
  never runs probes), with no 8-item cap -- the hook's brief caps at 8, `cort zonein` lists every
  item. The full note form is `note (written <HH:MM>):` plus one line per prefixed text; the
  degraded form is `note: <first text> (+N more; cort zonein --session <id>)`. With no note,
  compact says `note: none written before this compact` and resume prints nothing; `cort zonein`
  with no seed at all prints `note: none` and a `zonein: no local seed for this session under
  <seeds dir> — ...` line naming the other-root and already-settled possibilities (and the compact
  summary in the session transcript as the surviving copy of a pre-compact note), so a missing seed
  does not read as lost data. With a stamp the
  seeded section becomes the zonein view -- header `zonein (since <HH:MM>):` (`continuing (no
  role)` stays first above it when no role is held), each item once in its state below, then the
  board part; with no items, `zonein (since <HH:MM>): no open background work at zoneout`. Without
  a stamp the #19 seeded lines stay, followed by `during compact: unknown (no zoneout stamp)` and
  the board part with no `new` marks. When the database is absent or cannot be read, `cort zonein`
  prints from the local file alone (role unknown, so neither `continuing (no role)` nor `snap:
  none` prints), then `roles: unavailable (<failure_outcome word>)`, and still exits 0; the board
  part runs on that path too. In the `hook-wake` brief the same failure still prints the local note
  alone, its header marked `(from the local file; database unreadable)`; with no local note it
  prints no note lines, and whether the database holds one is unknown -- no zonein view goes with
  it. Reminders are not re-listed here: `hook-recall` already prints them on the same compact, and
  `hook-remind` prints any that enter their window afterwards.
- **Item states (what each one entitles you to conclude).** Decided in this order, from the
  transcript window read at zonein (the payload's `transcript_path`, else the one `hook-snap`
  stored; a partial read that hit its 1500 ms bound still counts, with `scan_outcome: timeout`)
  and each item's output file against the baselines `hook-snap` stamped:
  | state | line | what it proves |
  |---|---|---|
  | `finished <status>: <text>` | the task's end appears in the window | the task ended with that status; this needs no output file |
  | `running (output +<N> bytes since zoneout): <text>` | output file is regular and grew past its baseline | the file grew; nothing more about the task |
  | `running (output rewritten since zoneout): <text>` | mtime later, size not larger | the file was rewritten since the stamp |
  | `quiet since <HH:MM>: <text>` + `check: tail <path>` | no end seen, and the file neither grew nor has a later mtime than its baseline; `<HH:MM>` is its mtime | only that no end and no growth or later write was seen (a file that shrank with the same mtime also reads `quiet`) -- **not** that the task died; run the `check:` line |
  | `open: <text>` | no end, and no baseline to compare (no path, or the file missing or not a regular file at either moment) | nothing about liveness; no `check:` line, since the path may mislead |
  Wake-up items are outside these states and keep their `wake-up at <HH:MM>` line. The degraded
  form collapses the view to one line keeping every count, zeros included:
  `zonein: finished F, running R, quiet Q, open O, wake-ups W; <board>; cort zonein --session <id>`.
- **Board messages.** Every wake reads pending board mail under a checked identity (#32): `AIB_NAME`
  when set, else claudecat's registration for this tmux session (#30's row match over the cache's
  typed cells -- cell 10 is a JSON object of env strings whose `AIB_NAME` is taken, cell 17 a JSON
  array of strings, cell 16 plain text, undecodable meaning absent; git origins are resolved only
  for this host's rows of this tmux session), else the tmux session name, else the host name. A row
  whose dir resolves to another project (checked before a row is dropped for having no usable
  names), same-session rows without a window that resolve to different projects (a conflict listing
  them all), matched rows with different name lists, or an `AIB_NAME` that disagrees with the row's
  first name is a conflict -- no call is made and the brief prints
  `board: not read, identity conflict: <candidates>; start from the matching project, or correct AIB_NAME or the claudecat registration`. A host name that is not itself a valid name makes no call either:
  `board: not read, no usable board name; set AIB_NAME`. A headless run never reads the board (a
  dispatched worker cannot read its owner's mail), `cort zonein` included on both its normal and
  degraded paths: compact prints `board: skipped` for every harness, every other source prints
  nothing. The call is
  `aib pending --all-boards --to <names,comma> --reader <first> --json` -- `pending` never marks
  anything read, accepts or writes -- in its own process group under a configurable bound
  (`CORT_ZONEIN_BOARD_TIMEOUT_MS`, default 4000 ms; unset, invalid or zero uses the default), with
  the identity resolved inside the call's budget (the tmux lookup costs up to 500 ms) so it never
  delays the pipeline. At most 5 lines,
  `<board> #<id> <MM-DD HH:MM> <author> [to you][ new] <title>` -- mail whose leading `To:` header
  names one of our names first (case-insensitive, BOM-tolerant, stacked headers count, an optional
  leading bare `Re #N` line skipped), then broadcasts (`all`, `*`), newest first by `created_at`
  (milliseconds) in each group; `[new]` when it arrived after the zoneout stamp, and only with a
  stamp. A message already named as `<board> #<id>` in an item the brief *displays* -- the capped
  seed and handoff item lines, never a seed's unshown tail -- is not listed again (the board name
  must start at a token boundary, the id match ends at a non-digit, a bare `#id` never matches,
  and no slice lands inside a multibyte character). Then a total over **all** messages
  returned, never just the 5 listed: `board: <P> pending for <name> (<N> to you, <M> new; <basis>)`
  (`<M> new` only with a stamp) -- `<P>+` when the read was incomplete (a board's null `receipt`,
  its `no_receipt: true`, its own or the root's `truncated: true`, a non-empty `failed` list, or
  exit 3 -- every exit 3 is incomplete), and an incomplete read with nothing found says
  `board: none found for <name>, older messages not checked`, never `0 pending`; `, K already in
  the items above` is appended when the dedup above skipped any. The title follows `aib read
  --titles`' rule: skip blank lines and `To:`
  header lines (case-insensitive), keep a `Re #N` line with the first non-blank line after it,
  `(no title)` when nothing is left, cut to 80 bytes. Any failure is one line, never blocking the
  brief: `board: unavailable (no aib)`, `(exit 2: no AIB_NAME, or an aib without pending)`,
  `(exit 3: connection or a board read failed)` -- on exit 3 the messages it did return are still
  listed and this line takes the total's place, since a total would be short -- `(timeout)`,
  `(exit <n>)` or `(bad json)` (output past the 1 MiB cap counts as bad json even if the kept
  bytes parse), each followed by `; pending unknown, check: aib pending --all-boards --to <names>
  --reader <first>` with validated names only.
  **Dispatch state** (#32 part 2, 2026-12-18, ccr-config#12): beside `pending`, the same
  section also prints what `aib dispatch list --all-boards --to <names,comma> --reader <first>
  --json` answered -- read-only, and cort never runs `mark`, `accept`, `done` or `cancel`
  either. The two calls run at the same time under the same bound, the same names and one
  identity (resolved once), and every end of the run (normal, watchdog, drop) kills both
  process groups; each call keeps its own outcome, so one failing leaves the other's lines
  intact. A row is *ours* when it is `accepted` and its assignee is one of our names
  (case-insensitive) or it is `open`; an accepted row of another name, or of no assignee,
  is counted (`taken by others`) and never listed. At most 5 lines, accepted by you first
  then open, oldest `accepted_at`/`marked_at` first:
  `claude-code #10527 accepted by cortred 12-18 00:20: <title>` /
  `claude-code #10530 open since 12-18 00:31 from ainews@nuc11i5: <title>`.
  Rows of one message for several of our names (`each`) are one line when their states
  agree (the merged line takes the oldest time and every acceptor); disagreeing rows keep
  their own lines. A message listed as a dispatch is not also listed as unread mail (the
  mail total still counts it), and a row already named `<board> #<id>` in a displayed item
  keeps its line without the title, ending `(item above)` -- the state is the new fact.
  The total is `dispatches: 1 accepted by you, 2 open, 3 taken by others; read one: aib show
  <board> <id>`; zero says `dispatches: none open or accepted for <names> (only marked
  messages count)` (a `done` or `cancelled` row is known and excluded without `+`);
  `truncated: true` gains `+` on every number, and an incomplete read with nothing found
  says `dispatches: none found for <names>, more not checked`, never a zero. A row with a
  missing or unknown field its line needs (board, id, state) or an unknown state word marks
  the answer incomplete (`+`), never a smaller total; unknown extra fields are ignored. A
  failed call is one line, `dispatches: unknown (<reason>), check: aib dispatch list
  --all-boards --to <names> --reader <first>` with validated names only, reason `timeout`,
  `aib missing`, `aib too old` (exit 2), `board server too old` (exit 4), `connection failed`
  (exit 3) or `bad answer` -- never zero, never "none". The degraded one-line form is
  ` · dispatches 1 accepted by you, 2 open` (or ` · dispatches unknown (<reason>)`) after
  the board segment.
  **Squad line** (#38, 2026-12-24; claudecat #47: squads, captains, a host's coordinator and the
  steward are claudecat's to decide, cort only shows them). Beside the two board calls, under the
  same deadline and killed with them, the run asks `claudecat fleet whoami --as ./<tmux
  session> --json` (read-only) and prints its answer as the section's first line: `squad:
  tools · 隊長（監督指定） NUC11i5/persona`, ` (this session)` after the captain when it is
  this session, then the host coordinator and the steward when claudecat names them (a holder
  with no label gets `隊長`, `同機協調員` or `總管`). A session claudecat knows with no squad
  prints `squad: none`; one it has no row for, `squad: none (not registered in claudecat)` (claudecat answers that
  with its JSON and exit 1, so an answer carrying `known` is read whatever the exit code);
  outside tmux or on any failure, one line `squad: 讀不到 (<reason>)` -- `no tmux session`,
  `claudecat missing`, `timeout`, `exit <n>` or `bad answer` -- and the rest of the brief
  stands. cort stores no role meaning of its own and its leases are unchanged. `-f json` adds a
  `squad` object (`outcome`, `reason`, `squad`, `is_captain`, `captain`, `host_coordinator`,
  `steward`, each holder `label`/`host`/`session`); a headless run makes no call and prints no
  line. On a compact under the zonein gate the board part
  sits inside the zonein view; everywhere else it is its own section after the seeded one, its
  degraded form the one-line segment. `cort zonein` uses the same identity, and its degraded
  paths resolve the project id locally from the root whenever that works (so the foreign-project
  conflict still applies when only the database is missing); when the project truly is unknown a
  matched row is still used, with basis `claudecat registration, project not checked`. The
  `-f json` payload gains an additive `board` object (`names`, `basis`, `outcome`, `pending`,
  `to_you`, `incomplete`, and `conflict` candidates when any -- `pending` and `to_you` are null
  unless `outcome` is `ok`, and a lower bound when `incomplete` is true) and an additive
  `dispatches` object (`outcome`, `accepted_by_you`, `open`, `by_others`, `incomplete`, and
  `items` of the listed rows -- board, id, state, assignee, at, title -- counts null when
  unknown, absent when no call was made), and the usage row carries
  `board_outcome`, `board_pending`, `board_new` and `dispatch_outcome`, `dispatch_open`,
  `dispatch_accepted` (the accepted-by-you count) for every source that made a call. The default
  follows NUC #8734's 2026-12-11 readings after ccr-config 5212002
  parallelised fetches (the machine readings are in spec §4.2). The hook cuts the bound to the
  time left before the smaller of wake's 8 s deadline and its watchdog, reserving 2010 ms:
  two 500 ms cleanup waits, two 5 ms polls, 300 ms join grace, and 700 ms for the brief.
  With less than 100 ms of useful call time left it starts no process and prints the timeout
  line immediately. Manual `cort zonein` and `cort wake` cap the call at 10 s. The board starts
  before the database pipeline and joins after probes: a full 4 s wait adds at most the
  unoverlapped remainder (plus cleanup) to the brief and takes no startup-probe budget.
- **The nudge.** `hook-remind` on Claude Code only keeps the note current. It reads the local seed
  file and a per-session marker (`zoneout-nudge/<sha256(session)>.json` under the memory data
  directory: `note_key` -- the note's `written_at_ns`, or 0 for no note -- `base_bytes`,
  `last_nudged_bytes`), takes the transcript's size from `symlink_metadata` (contents never read;
  no path, a metadata error, or a non-regular file means no nudge and the marker is neither created
  nor changed), and speaks when the growth since `max(base_bytes, last_nudged_bytes)` reaches
  2 MiB (`zoneout::NUDGE_STALE_BYTES`). A session with no marker and no note counts from 0, so a
  transcript already past 2 MiB nudges at once; when a marker
  exists and its `note_key` differs from the one this prompt finds (none counts as 0), the count
  restarts at the current size and this prompt stays silent. Only prompts compare keys, so what
  happened to the note between two prompts does not matter beyond what the second one finds. When it speaks, `last_nudged_bytes` becomes the current size, so
  the next nudge needs another 2 MiB; the growth shown (`transcript +2.3 MiB since`) is measured
  from the baseline, not the last nudge. The note key comes from the local file only (a note that
  lives only in the database counts as no note here). Two lines: `zoneout note is stale (written
  <HH:MM>, transcript +<N> MiB since); update it:` -- or, with no note, `zoneout note: none yet
  (transcript <N> MiB); write one:` -- then the copyable template
  `cort zoneout --session <id> --doing "…" --next "…" --promised "…" --waiting "…"`. Decided apart
  from the reminders (none of the reminder pick's early returns suppresses it) and printed after
  them, separated by one empty line. No network, no config read. Codex runs `hook-remind` too but
  gets no nudge; Kimi's later prompts share the reminder pick and get none either.
  The marker is written without an fsync: on 2026-12-20 (NUC11i5) the prompt that took a transcript
  past 2 MiB had to write it on a busy disk and was killed at the 5 s limit.
- **A `hook-remind` that stalls leaves a trace.** A killed run cannot write its usage row, so each
  run appends the phases it enters (`stdin`, `git`, `reminders`, `nudge`, `afk`, `output`, `usage`,
  `after`) to its own file in `$XDG_RUNTIME_DIR/cortexyoung/hook-inflight/` (memory-backed; the
  memory data directory when `CORT_MEMORY_DIR` is set or there is no runtime directory) and removes
  it at the end. The next `hook-remind` at least 30 s later records a leftover as one `unfinished`
  row at the time that run started: `phase` and `phase_at_ms` (the last phase entered, and when),
  `before_main_ms` (process creation to `main`, the shim included; Linux only) and `io_full_avg10`
  (`/proc/pressure/io` at its start). A run of 1 s or more that did finish adds `elapsed_ms`,
  `slow_phase` and `slow_phase_ms` to its own row; that row is built before output, so a stall in
  `output`, `usage` or `after` shows only when the run is killed. A timeout notice with no
  `unfinished` row after a later prompt means the run never reached `main`, or a reboot cleared the
  directory.
- **What `hook-remind` writes after its answer is not what the harness waits for** (Linux). On
  NUC11i5 on 2026-12-22 a run was killed in `usage` with IO full avg10 at 52%, during another
  repo's ~950 MB/min debug link, its answer already written and discarded with the run. The
  `usage` and `after` phases (its row, the shown-reminder record, earlier runs' `unfinished` rows)
  now run in a forked child that leads its own session with stdio on `/dev/null`; the hook waits
  for it until 4 s after its process was created (`REMIND_LEAVE_AFTER`), then exits and leaves the
  child to finish. A quick disk ends inside the wait, so the next prompt sees what this one wrote.
  A process with other threads, a failed fork, or another system writes in place, as before. Time
  spent loading the binary before `main` is not something the hook can move.

- **Supervisor AFK.** One fleet-wide record (`supervisor_presence` in the shared database, not
  per project): `cort afk on --quote "<the supervisor's words>" [--until <time>] [--note <text>]`,
  `cort afk off --quote "<the supervisor's words>"`, `cort afk status [-f json|lean]`. Only the
  supervisor's own words switch it: `on`/`off` refuse without `--quote` (exit 1), and `--quote` and
  `--note` go through the secret screen and the 280-byte bound. `--until` takes the `cort remind`
  time grammar; its passing changes only the word `overdue`, never auto-off. The state is the fold
  of the newest `away`/`back` row: `afk` after an `away`, `present` after a `back` or with no row
  at all -- `present` means only that nobody recorded AFK (the supervisor may have forgotten
  `cort afk on`; no agent infers it). `status -f json` answers exactly `{"afk":bool,
  "since":RFC3339|null,"until":RFC3339|null,"note":string|null,"maybe_back_at":RFC3339|null,
  "overdue":bool}`. While AFK, session-start recall and `hook-wake` print one line first in their
  blocks: `supervisor AFK since HH:MM (until HH:MM | overdue | no time given): file questions with
  cort question add, do not open a questionnaire, do not stop and wait.` It is one more optional
  statement in the same pipeline, dropped alone on its SQL error without taking the rest; a
  presence read that does not decode prints `supervisor: unknown (<reason>)` instead, never the
  last AFK seen. While AFK an agent files questions with `cort question add` and keeps working --
  it does not stop and wait, and does not infer that the supervisor has come back. A local
  `afk-snapshot.json` caches the last successful read as a trigger only, never as truth: recall,
  wake, every successful `cort afk` verb, and the 5-minute `role renew --background` kick write
  it; every reader that prints the state reads the shared database.
- **May be back.** While the snapshot says AFK, `hook-remind` (Claude Code and Codex; Kimi is not
  wired) looks at each prompt. One that starts with a machine-sent prefix (`[claudecat wake]`,
  `[NUC wake]`, `<task-notification>`, `[SYSTEM NOTIFICATION`, `/loop`, `<cross-session-message`, `<agent-message`), or
  that carries no text, is not a return. The first other prompt of an AFK period on this machine
  starts a detached `cort afk maybe-back --session <id> --prompt-sha256 <hash> --away-id <id>` -- the
  hash, never the text; not a verb to type -- and prints `the supervisor may be back (an unprefixed
  message arrived); N open questions here, M in all: the coordinator confirms, see cort afk status`
  (`open questions unknown` when no session-start recall has left the counts here). The child writes
  one `maybe_back` row per period, and nothing (`period_over`) when its away is no longer the newest
  state. A `maybe_back` changes no state: only `cort afk off --quote` ends the period.
  - **Explicit return (`.`, #27):** a prompt that is exactly one halfwidth `.` after trimming
    whitespace at both ends is the supervisor's agreed explicit return, stronger than any ordinary
    text. It spawns a detached `cort afk back-dot --session <id> --prompt-sha256 <hash> --away-id <id>`
    under its own once-per-period marker (`afk-back-dot/`), so a `maybe_back` already recorded this
    period never latches it out, and prints `supervisor explicit return (.): guarded afk-off requested
    for this period; verify with cort afk status` (no success claimed; the child is asynchronous). The
    child writes a `back` row with quote `.` and the prompt's sha, session and harness under the
    deterministic per-period id `back_dot_id(away_id)` — deduped across machines, so concurrent `.`s
    land one row — only while its away is still the newest state event (a delayed child of a finished
    period writes nothing and clears no new period), and reads back before reporting success: a
    read-back that still shows the same period AFK is an explicit outcome-unknown for that id
    (`memory_outcome_unknown`; check `cort afk status`), never a reported success. The coordinator's
    "are you back?" ask is suppressed for an explicit prompt. Machine-prefixed, quoted and ordinary
    text containing a dot never trigger it. `CORT_AFK_DOT_RETURN=0` opts out (a `.` then counts as an
    ordinary may-be-back prompt). The hook still writes nothing itself; the detached child does the
    one write, and dispatched runs never spawn it.
  - **Who asks:** session-start recall, `hook-wake` and `hook-remind` (not a read-only `cort wake`) add `supervisor may be back: ask once "are you
    back?"; ...` for the session that holds the project's `coordinator` lease (remembered in local
    `afk-coordinator/` files), at most once per period and session, marked as used only after the
    output was written.
  - **Dispatched runs** (`CLAUDE_CODE_ENTRYPOINT` starting `sdk-`, as `claude -p` sets, or
    `CORT_WAKE_CLAIM=0`) are never a return and never get the question.
  - **Known false positives:** a cron firing and a `claude --bg` prompt carry no mark; each costs at
    most the one question. The counts are from the last session-start recall and have no age limit,
    and a child that fails is not retried in that period.

- **Which action** (NUC's rule, aib claude-code #8019). `resume` and `compact` renew the lease the
  session holds (live, or stale and still its own) and name that role (`held`) even when it is no
  longer assigned to this host. Otherwise a session claims only a post **nobody holds** (no lease,
  or released): a **stale** holder is never taken automatically -- the brief says `lease: <role>
  holder <session8> on <host> idle since <local time>; not held by this session; take over with cort wake --role <role> --claim --session <id> only on explicit human authorization` and writes
  nothing (a headless or `CORT_WAKE_CLAIM=0` brief omits the takeover clause), because an idle coordinator on watch is normal. An explicit role (`cort wake --role R
  --claim` or `run_with`'s `explicit`) claims, a stale takeover included. A post **this session
  released on purpose** is not taken back automatically either (#39: on NUC11i5 on 2026-12-24 a
  session released `coordinator` at the supervisor's request and its restart claimed it again):
  when the role's last tenure was this session's and ended by a release whose `why` is not
  `sleep` (none counts as on purpose; a takeover does not), the brief says `lease: <role>
  released by this session at <local time> (<why>); not reclaimed; claim it again with cort wake
  --role <role> --claim --session <id>` and writes nothing. Any other session claims the free post
  as before, and a `sleep` release at session end is still undone by the next start. `role who
  -f json` carries the ended lease's `ended_at` and `ended_why`. A **headless**
  session (`CLAUDE_CODE_ENTRYPOINT` set and not `cli`) or `CORT_WAKE_CLAIM=0` reads the brief only
  (`lease: not claimed (headless|CORT_WAKE_CLAIM=0)`) and never claims, though it still renews a
  lease it already holds on resume and compact. **Dispatch wrappers should set
  `CORT_WAKE_CLAIM=0`.** An unknown `source` reads as `startup`.
- **Handoffs in the brief (#41).** On `compact` and `resume` (when this session has an active snap
  in the current epoch), the brief shows continuation: this session's last snap items, each with
  its probe result (`probe ok`, `probe untrusted (<sha8>)`, or `probe <outcome>`) when it carries
  a probe. On `startup`, `clear` (and `resume` after a `sleep`), it shows the project's adoption,
  whatever this session's role: every open item the project's sleeps left open, whatever their
  role — at most 8 lines, this seat's items first, then newest first, then the count line
  `handoff: 8 of N shown; run cort handoff list`, plus one more count line for the open items
  older than 7 days (`handoff: N open items older than 7 days; run cort handoff list`). The un-slept sessions are read by place alone (#41 B: same seat AND same
  pane, both present; never by lease — liveness is not inferred from leases, and no heartbeat
  writes exist for it). A same-place un-slept session is read as ended: one line `handoff: <s8>
  ended without a sleep (last wrote <local time>); run every probe:` (at most 3 sessions, then a count), its still-open snap items
  adoptable beneath it, and its note and seed as read-only lines (no ids, never adoptable, at
  most 8 with the same count line). Every other un-slept session with activity in the last
  7 days is one line — `not closed: <seat or host> <s8>, last wrote <time>: next: <text>` (the
  `next` text, else `doing`, else the first item), at most 3, then `not closed: <n> more
  sessions; run cort handoff list` — and the section ends with `handoff: take over: write what
  you continue into your own note with cort zoneout; snap items use cort handoff adopt`;
  seed items get no ids and stay non-adoptable, and taking anything over stays explicit.
  Each listed adoptable item shows its id, text, `from <session8>/<host>`, `until`, and probe
  result (`probe ok`, `probe untrusted (<sha8>)`, or `probe <outcome> (stale)` for other
  non-ok outcomes), and `adopt: cort handoff adopt <id> --session <this session>`.
- **Checks in the brief.** Startup checks matching the resolved role or having no `--role` run
  through `probe::run_probes`, showing one line per trusted check (`ok|missing|timeout|skipped|error`,
  plus `--if-missing` text for non-ok outcomes) and a count line for untrusted checks pointing to
  `cort wake check list` and `cort wake trust`. Check probes run first and share one 5 s probe
  budget with the handoff item probes (which use whatever budget remains).
- **Budget.** Network deadline 8 s from process start, no retries; the related-memory search
  runs next (above) and the probes then share up to 5 s of what remains before the 9.5 s watchdog
  (keeping at least 700 ms to assemble and write; when nothing remains, probes are `skipped` and
  the brief still prints); the watchdog kills any active probe group and exits 0 without printing
  at 9.5 s, after writing one `watchdog` usage row within a 300 ms grace (the same grace as
  recall's); the harness entry carries the 15 s limit. A missing config or a failed read is one
  line, `wake: unavailable (<kind>); run cort role who`, and exit 0. A directory with no project
  prints nothing.
- **Usage row.** `{"hook":"<outcome>","resolution":"explicit|held|assigned|unknown",
  "lease":"claimed|renewed|takeover|refused|none","v":1}` (plus `"probes"` counts when any probe
  runs) and the harness and model every hook row carries; never role text, session ids, item text,
  probe text or card text. A run that reached a resolution also carries `proposal`
  (`none` when the role was resolved, `coordinator` or `role` when a candidate was proposed,
  `blocked` when a candidate existed but every one was blocked, `held` when every role assigned
  here is held by others), `source` (the payload's `source` word), and -- only when a candidate
  existed -- `accept_line` (whether the accept line was printed: `false` for a session that never
  claims or a harness that is not claude-code). `seeded_lines` is present only when it is above
  zero, counting this session's seeded items plus a holder's read-only seed, at most 8 per seed
  block. `related_outcome` (`hits|none|suspect|unavailable|skipped`) and `related_hits` are
  present only when a related-memory search ran or was skipped for budget; with no usable query
  the section is omitted and both are absent. The accepted count comes from `role` events whose
  `as` is `agent-proposal`, not from this row.
- **Renewal.** `PreToolUse` (`hook-suggest`) keeps the lease alive: for a payload with a
  `session_id`, when `<memory data dir>/wake-renew/<sha256(session_id)[..16]>` is missing or older
  than 5 minutes it touches the marker and spawns a detached `cort role renew --background
  --session <id> --root <cwd> [--model <m>]`. It never waits or prints, and does nothing on a
  machine with no memory config. The fire's row records `renew` (`spawned`, `not_due`,
  `not_configured`, `stamp_failed`, `spawn_failed`).
- **`hook-snap` and `hook-sleep`.** `PreCompact` runs `cort hook-snap`: it reads `session_id`,
  `cwd`, `transcript_path` and `trigger` (`manual|auto`), and its seed thread (started at
  process start, before any network call) writes the local seed file first. It then writes, in
  one checked pipeline, the session's ONE zero-item snap when it has active snap items to
  carry forward, and its ONE `seed` event when the seed is non-empty or clears a previous
  non-empty seed, or when the resolved note differs from the database seed's (so a
  note-only session writes one) — whatever the role: the held one `pick_held_role` would
  choose, else `(none)` (#41: a role-less session writes both too, and so does the note that
  lives only in the database). A dispatched run (`sdk-*` entrypoint or `CORT_WAKE_CLAIM=0`)
  writes neither: its seed stays in the local file only, and the row says `headless`. With
  neither a snap nor a seed due it writes nothing. It prints the summary instructions (or
  nothing when there is no note and no open work), exits 0, and records
  `{"hook":"<outcome>","v":1}` plus the seed counts below and `note`/`summary_bytes`.
  `SessionEnd` runs `cort hook-sleep`: its seed thread only reads the local file and the
  transcript window (in parallel with the network read) and never writes the local file. A
  non-headless run first writes a small ended marker (#41 A) `ended/<sha256(session)>.json`
  under the memory data directory (the same 0700/0600, no-symlink, temp+rename helpers as the
  seed file, pruned after 7 days like seeds) — session, project id, role, seat, pane, ended-at,
  harness, and the event id and `recorded_at` the sleep will use, so the sleep is built with
  exactly them — before any network call: a failed read, a failed or unknown write, a timeout
  or a watchdog exit can then never lose the session's end handover. It then writes the
  session's ONE sleep when there are snap items, note texts or seed items (even with no snap
  at all), marking them `unhandled` (a note or seed item whose text equals a snap item's is
  dropped, and the snap item keeps its probe and `until`): snap items first, then the note's
  `next`, `promised` and `waiting` texts (`doing` only when the note has nothing else), then
  seed items; the role is the snap's own when that sleep hands snap items over and the role
  is still held, else the held pick, else `(none)`. An `origin` item whose identical text of this
  session was dropped, or adopted by another session, is left out. A resumed session that ends
  without a new note hands its still-open note texts over again; only `cort zoneout --clear` ends
  them. A re-end with nothing to hand over but still-open `origin` items writes an empty sleep so
  the fold supersedes them (#41 D:
  only a `full` sleep supersedes every origin, a manual `cort sleep` (`handover: "manual"`) closes no note and does not end the session's seed, a `local` sleep replaces only its own copy of a background item, and only `origin` items are ever superseded — snap items, manual `--item`s and old rows never
  are). A background item from an earlier end or from the database seed is handed over again until the transcript shows it ended (a scheduled wake-up is not). After a failed write the local seed file is rewritten with what the transcript added, and a seed file that does not read is neither replaced nor removed. The sleep holds at most 60 items (`cort snap`/`cort sleep` still take 20); the number left out goes into the sleep's `why`
  (`<n> items left out: cap 60`) and into the usage row. The marker and the local seed file
  are removed only when the sleep is confirmed stored, or when the successful read showed
  there was nothing to hand over; a failed, unknown or timed-out write keeps both, and the
  next non-headless `hook-wake` on that machine for the same project re-sends the sleep as
  `INSERT OR IGNORE` with the marker's own event id, rebuilt from the marker plus the seed
  file (the marker of the session that is starting is deleted instead, and its seed file
  stays live) — the statements go in front of the reads in the wake's own pipeline, so there
  is no extra round trip, a failing statement never breaks the brief, and the brief this
  pipeline builds already shows the re-sent items. Once the hook has read the database, the marker holds the finished sleep
  (`handover: "full"`) and exactly that is sent again. A marker left before that point is rebuilt from
  the seed file as `handover: "local"`: the fold keeps the session's snap items open beside it (their
  own ids), hands over the note and background items that only the database held (ids of the seed
  event; not a note cleared locally, `note_cleared`), and lets it supersede only an origin it carries.
  With neither a finished sleep nor a seed file nothing is re-sent, and the session shows as un-slept.
  A marker younger than 6 s is skipped, because its hook may still be running; one that would not read
  back as a sound sleep is never sent; and a marker is removed only while it names the event that was
  stored. A `hook-sleep` that finds its marker gone stops and keeps the lease and the seed file,
  because its session has resumed. When the database still holds a seed for the session, an end with
  nothing to hand over writes an empty sleep, which ends that seed. An older cort reads a `local` sleep as an ordinary one, so it does not list that session's
  snap items until it is updated. A dispatched run writes no marker and no
  handoff row, but still releases the leases it holds and removes the local seed file. The
  sleep and the release of every lease the session holds (`why: "sleep"`) go out in one
  checked pipeline (reporting `partial` when a sleep landed and a release did not). With no
  transcript, no local file and no seed event there is nothing extra to hand over, and the
  existing sleep and release are never delayed or skipped because of the seed. It prints
  `{}`, exits 0, and records `{"hook":"<outcome>","v":1}` plus the seed counts below.
  Both usage rows carry counts only, never text: `seeded`, `seed_dropped_secret`,
  `seed_dropped_size`, `seed_text_truncated`, `seed_read_gave_up` (0 or 1),
  `seed_no_transcript` (0 or 1), `seed_join_timed_out` (0 or 1) and `seed_left_out`; `hook-snap`
  also carries `trigger` (`manual|auto`) when the payload names one, plus `note` (0/1) and
  `summary_bytes`, and `hook-sleep` never does.
  Items another session already adopted or dropped (after an explicit takeover of this
  idle-but-alive session) are left out of that sleep. On a cold shared database `hook-sleep` may end
  `remote_timeout` (cold reads ~3.3 s, timeouts completing at 4.0-4.8 s; see `HOOK_END_DEADLINE` in
  `rust/src/wake.rs`): the write's outcome may be unknown, since a timed-out write can have
  committed with its response lost and the read-back may not fit the deadline. If it did not
  commit, the lease stays live up to stale-after and the snap items stay with the holder until an
  explicit takeover (the same as before `hook-sleep` existed); the next wake sees a live or idle
  holder. If it did commit, the next wake sees the sleep's `unhandled` items as adoptable and the
  lease released (or still held, if only the sleep landed). A session whose snap items were all
  adopted or dropped elsewhere writes no sleep for them and is not reported as "ended without
  sleep". Each `cort snap --item` replaces the previous snap: snap every item still in flight.
  Both enforce a 4 s network deadline (and a 4.5 s watchdog) derived from their 5 s hook limit
  (to be measured on the fleet later).
- **`hook-continue`.** `PostCompact` runs `cort hook-continue` on Claude Code, for a manual
  `/compact` only. When the session's local note has a `next` (`cort zoneout --next "…"`), it prints
  a notice on stderr and exits 2; the entry's `asyncRewake: true` turns that into a new turn, so the
  session goes on without a keystroke. Claude Code shows the notice as `Stop hook blocking error`;
  it is a wake-up, not an error. Without a `next` the session stays at the prompt. To stop a session
  from continuing, leave `--next` out of the note or clear it with `cort zoneout --clear`. The usage
  row's `hook` is `woken`, `no_next`, `not_manual`, `headless`, `no_session_id` or `failed`.
- **Wiring.** Claude Code gets `hook-wake` (`SessionStart`, 15 s, a separate entry from recall),
  `hook-snap` (`PreCompact`, 5 s) and `hook-sleep` (`SessionEnd`, 5 s); Codex gets `hook-wake`
  only, because only its `SessionStart` payload has been intercepted; Kimi gets none. Run
  `./install.sh` (or `cort hook-install --all`) to wire them; on Codex the new entry needs the
  usual one-time trust review.

## Session handoffs: snap, sleep, handoff

`cort snap`, `cort sleep` and `cort handoff` carry a role's open work from one agent session to
the next (issue #13 §5). Events are append-only rows in `project_handoffs`, the same shape and
checked-write rule as `project_reminders`. On `cort snap` and `cort sleep`, `--session` defaults to
`CORT_SESSION` if set, `--role` defaults to the role this session holds (live or stale; else the
constant `(none)` -- #41: never refused, never omitted, so an older cort still reads the event), and
`cort sleep` also releases every lease the session holds
(`why: "sleep"`) and reports what it released. `--probe` on an item is stored and run during wake
once trusted locally with `cort wake trust`.

Event order uses each writer's clock (`recorded_at`), so skew between machines can misorder a
session's sleep and snap; `ended without sleep` selects the latest by that clock. Two concurrent
adopts on skewed machines can both read `adopted` before the fold settles on one winner; the
re-read narrows that window but does not close it.

```sh
cort snap --role integrator --session S \
  --item "finish the gate" --item "re-read §5" \
  --until 2026-12-31 --until "" --probe "" --probe 'cort status'
cort sleep --role integrator --session S \
  --item "finish the gate" --item "docs done" \
  --status unhandled --status done --why "" --why "merged"
cort handoff list [--role R] [--all]     # open items by default, oldest first
cort handoff adopt <item-id> --session S # take an open item over
cort handoff drop <item-id> [--why T]    # close it without taking it
```

- **Items.** `--item` repeats. `--probe`, `--until` and `--why` are parallel lists applied to the
  items by index: entry *i* belongs to `--item` *i*. A list that is given at all needs exactly one
  entry per `--item` (like `--status`), else `handoff_list_length` names the flag and both counts;
  an empty entry (`--probe ""`) gives that item nothing, and a list not given gives every item
  nothing. `snap` takes `--probe`/`--until`; `sleep` takes `--status` (one per item,
  `done|handed_over|abandoned|unhandled`), `--probe`, `--until` and `--why`, so a handed-over
  item keeps its probe and date. Bounds: item text ≤ 300 bytes, probe ≤ 300, until ≤ 100, ≤ 20
  items per event, `--why` ≤ 200 bytes, no control characters; each refusal
  (`handoff_item_too_long`, `handoff_probe_too_long`, …) names the item index. `--role` and
  `--session` are trimmed, at most 128 bytes, no control characters.
- **`--until`.** A value that looks like a date must be exactly `YYYY-MM-DD` (`2026/12/20`, a
  trailing space or `2026-02-30` is refused, `handoff_until_invalid`), and a date that has
  already ended is refused (`handoff_until_past`). The item expires at the next local midnight
  after that date; anything else is free text and never expires.
- **Ids.** An item's id is `<event id>:<n>`; adopt and drop accept the event id as a unique
  lowercase hex prefix of at least 8 characters (`a1b2c3d4:0`).
- **The fold.** A session's history is a sequence of *epochs* separated by sleeps (Claude Code
  `--resume` reuses the session id, so a session can sleep and then snap again). Within an
  epoch the latest snap is the working set: a later snap replaces it, and a snap with no
  `--item` carries the previous snap's items forward (same ids; `carried_from` names the snap
  that wrote them). The snap before a sleep belongs to an earlier epoch, so a zero-item snap right
  after a sleep carries nothing. A session's newer sleep supersedes its own older sleeps'
  still-open `origin` items (#41 D: `origin: note|seed`, set by `hook-sleep`; snap items,
  manual `--item`s and old rows carry none and are never superseded): they become
  `superseded`, not open. Every sleep's `handed_over`/`unhandled` items stay open until
  adopted, dropped or expired, whatever the session snaps afterwards; `done`/`abandoned`
  stay closed. The last snap of a session whose last event is a snap (no sleep: a crash) is open
  too. Snap items never carry a status. `slept` is true when the session's last event is a
  sleep. Adopt and drop close an open item. A second adopt by another session is reported as a
  conflict on the item, first wins: `adopt` reads the events back after writing and answers
  `handoff_adopt_lost` naming the winner when it was not first (its event stays). A refusal on
  a closed item (`handoff_item_closed`) names who adopted or dropped it. Events of a kind this
  cort does not know change nothing. `alias add` counts handoff events as rows of the old
  project, and `alias remove` refuses (`alias_in_use`) when it would separate a session's
  events or an adopt/drop from the event that wrote its item.

## Startup checks (`cort wake check`)

`cort wake check` holds the project's startup probes: read-only shell commands whose result
(`ok`, or `missing` with the `--if-missing` text) tells an agent starting work what is already
down. Events are append-only rows in `project_wake_checks`, scoped to the project id and its
aliases and written through the same checked-write path as reminders.

```sh
cort wake check add nuc-online --probe 'ping -c1 nuc.local' [--expect 'bytes from'] \
                               [--if-missing 'start the NUC'] [--role coordinator]
cort wake check remove nuc-online
cort wake check list                 # each check with its probe's sha8 and trusted|untrusted
cort wake trust <probe-sha8|all-listed>   # local, per machine
cort wake run-checks                 # run the trusted checks now and print the results
```

- **Trust.** A probe is a shell command written into a **shared** database by any machine, so
  running it is a decision each machine makes for itself: it runs only after `cort wake trust`
  recorded the SHA-256 of the command's bytes in `wake-trust.json` under the memory data
  directory. `list` shows each check's `sha8` and `trusted|untrusted` on this machine;
  `cort wake trust all-listed` trusts whatever the shared database holds at that moment: review
  `cort wake check list` first. It re-reads the shared table, so a probe added after that list
  is trusted too; the `added` lines record what was newly trusted. Prefer a sha8 prefix for
  any probe that was not just listed. Trust covers
  only the probe text, not `--expect`, `--if-missing`, or role, and is per machine, not per
  project. Trusting never revokes: entries are kept until the file is edited by hand. An invalid
  file is reported (`trust_file_invalid`); trust refuses to overwrite it. The lean trust output
  encodes the full probe as a JSON string so tabs and newlines remain distinguishable.
- **Runner.** `sh -c`, null stdin, stdout captured up to 16 KiB, stderr discarded, 2 s per
  probe and 5 s in total — a probe's own budget is clamped by the total's remainder, so one
  started late dies at the total, not at its own deadline. When a probe ends (timeout or its
  own exit) its whole process group is killed; a child that leaves the group (setsid/daemonize)
  is outside cort's reach. An overrun reads `timeout`. After SIGKILL cort waits at most 500 ms
  for the leader; if it remains stuck in D state, it reports `timeout` and leaves it unreaped.
  Probes run with the project root (`--root`) as their working directory. Reading stdout keeps
  a 100 ms floor past its deadline, subject to the overall 500 ms limit,
  so a probe that exits just before it is still graded on what it printed. `ok` needs exit 0
  and, when given, `--expect` matching stdout. Probes run sequentially in name order; a check
  past the total budget is `skipped`. cort never starts, restarts or kills anything but its
  own probes' process groups, and never interprets output beyond the match.
- **Names and roles.** A check name is `[a-z0-9][a-z0-9-]{0,39}`; the latest add for a name
  wins and a `remove` deletes it. `--role` is an optional filter (`check list --role R`,
  `run-checks --role R`) for the wake brief's role resolution. The usage row records the verb
  only — probe text never enters `usage.db`.
- **Deploy.** On an older database that lacks `project_wake_checks`, a `cort wake check` or
  `cort wake trust` command creates it; `cort wake check list` once on any machine provisions
  the table for the fleet.

## Deployment evidence and the next gate

On 2026-10-19, a temporary cort replica using the existing ClaudeCat Turso connection
successfully synchronized. Cortexyoung's Git-origin project had no entries; ClaudeCat's
Git-origin project exposed its existing two rows, with one active. The temporary config and
replica were removed afterward. This checked remote schema and project-key compatibility.
Later that day, a reviewed `memory ownership` claim was recorded from `AGENTS.md` on machine
`2eb02d46ec5c4319`. On 2026-10-20, machine `44a8a38f0b05b9a8` imported its already-synced
ClaudeCat credentials into cort, synchronized its fresh cort replica against `harnessuse`, and
recalled that claim as active with `source_unchanged` and `source_line_status: same_line`. The
cited source line was read in this checkout. This checks one write-to-other-machine-read path;
it does not establish agent answer quality. On 2026-10-22, a third machine
(`e4b1d0199c504367`) configured against `harnessuse` directly (`--token-stdin`, token minted
by the command above) and exercised both `recorded_machine` behaviors live: recall of the
2026-10-19 claim returned no machine fields (an older cort wrote it), and a freshly recorded
claim carried the writer's stamp. The same machine then wrote a reviewed correction superseding
that 2026-10-19 row — its source had gone `source_changed` — and recall returned exactly the
active claim with `source_unchanged`, the superseded entry retained in the ledger, and no
conflicts. This checks correction handling from the writer's side; the read half — a second
physical machine returning only the active claim — is still outstanding.

The same day, a replica with no local history was pulled on that same machine: an empty
`CORT_MEMORY_DIR` holding only a freshly configured connection, synchronized against
`harnessuse` (4 entries, 2 active, no conflicts), then asked for `memory ownership`. It returned
exactly one hit — the active claim, `source_unchanged`, `same_line`, superseding the retained
2026-10-19 row — field for field what the machine's long-lived replica returned. This checks
that supersession survives a from-scratch sync. It is **not** the second-machine check: reader
and writer are one physical machine, so it cannot show a stamp written elsewhere being read, nor
a reader whose cort or checkout is older than the writer's.

The local tests cover source change, supersession, schema compatibility, project isolation,
config migration, and query redaction. The read half was checked on 2026-10-30: machines
`09a907a06cdea300` and `2eb02d46ec5c4319`, both running `d4e92a6a` and neither the writer, each
recalled `memory ownership` as exactly one active hit — id `b479302767d36c88…`, written by
`e4b1d0199c504367`. Its status was `source_moved`, not the `source_unchanged` this paragraph
expected: lines inserted above it in `AGENTS.md` moved the cited line from 227 to 274, and
the section there still states the claim, so it needs no supersession. Fresh Claude Code
and Codex sessions must still be graded on the
same frozen questions, including a superseded claim, stale source, and false pasted report.
A successful remote read or a hook fire does not prove the later answer is correct. The ordered
experiment and product priorities are in `docs/2026-10-20-direction-after-collection.md`.
