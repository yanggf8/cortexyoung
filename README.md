# cortexyoung — cort: agent and project memory, agent measurement, and the lookups agents need

**Positioning (2026-10-24).** `cort` serves coding agents — Claude Code first, Codex and Kimi on the
same hooks — with three things, in this order:

1. **Agent and project memory** (`cort memory`). Two kinds of reviewed memory that survive
   sessions, machines and harnesses, each with its scope, source and supersession:
   - **project memory** — facts and decisions about one codebase. This exists today: a shared Turso
     ledger keyed by the normalized Git origin, with explicit supersession and a source-freshness
     check on recall;
   - **agent memory** — how an agent should work: the user's corrections, preferences and working
     rules, which follow the agent across projects as well as across machines and harnesses. Today
     that lives in each machine's own Claude Code auto-memory and hand-kept instruction files, and
     Codex or Kimi sees none of it. Bringing it into the same reviewed ledger is the next step; the
     ledger is project-scoped until then.

   This is the repository's long-term goal; `cort memory` owns the shared ledger and
   its CLI. It does not yet capture conversations; Claude Code receives reviewed entries at SessionStart. See
   [Project memory](docs/memory.md) and the
   [baseline and ownership correction](docs/2026-10-18-cross-agent-memory-baseline.md).
2. **Measurement of how agents actually work** (`cort measure`). The primary metric is what a
   context compaction costs afterwards — files re-read, commands repeated, things said wrong — read
   from the agents' own transcripts, alongside per-command usage and index health. cort collects and
   analyses this itself, into its own Turso database; cort's hooks kick background collection
   ([design](docs/superpowers/specs/2026-10-24-event-driven-collection-design.md)).
   ClaudeCat no longer collects anything.
   `cort measure report` includes a gate section with hook handoff counts and latency by host and harness, a recall section with SessionStart recall outcomes, the network phase each failed read stalled in, and successful-read phase timings by host and harness, and a questions section with `cort question` verb and add-outcome counts and SessionStart questions-open, shown and dropped counts by host and harness.
3. **The helper functions agents need while editing code.** `cort index` keeps one local SQLite
   index per checkout (`ast-grep` + SQLite, no embeddings, no server); `cort impact` returns the
   caller set before a rename or delete, edge by edge and with a statement of what it could not
   read. The `PostToolUse` hook repairs an existing index after an edit.

### What cort owns, and what belongs to ClaudeCat

| Concern | Owner | How |
|---|---|---|
| Agent and project memory: the reviewed shared ledger and its CLI | cort | `cort memory`. The only owner; ClaudeCat may call cort, never keep a second ledger. |
| Measurement of how agents work: collection and analysis | cort | `cort measure`, kicked from cort's own hooks into cort's own Turso database. ClaudeCat collects nothing; `claudecat telemetry sync` and its daily `CORT-AUDIT.md` audit are retired. |
| Code helpers: the local index, `impact`, repairing the index after an edit | cort | `cort index`, `cort impact`, the `PostToolUse` hook. |
| The hooks on Claude Code, Codex and Kimi | cort | `PreToolUse` and `PostToolUse` record each call and kick collection; they exit 0 and never wait on the network or a lock. cort's own judgment stays silent; the only thing that can speak is a configured external gate's deny (`cort hook-gate`), bounded by its timeout. `SessionStart` also runs `hook-wake` (role lease and wake brief; Claude Code and Codex), and Claude Code adds the `PreCompact`/`SessionEnd` hooks `hook-snap`/`hook-sleep` (they carry in-flight items forward and write an unhandled sleep plus release the leases; each writes nothing when there is nothing to carry or hand over) (see [Session wake](docs/memory.md#session-wake)). |
| Machine resources: load, memory and swap, the machine-wide heavy-work slots, never stacking two full builds, `nice`, `cargo -j`, orphaned delegate processes | [ClaudeCat](https://github.com/yanggf8/claudecat) | One canonical copy of the thresholds. A project keeps only its own dispatch flow (who writes, who reviews, tickets) and asks ClaudeCat: `claudecat gate check` from a shell, or through cort's hook. |
| Search routing | nobody | Removed 2026-10-25: the `CORT_SUGGEST` delivery and the would-be verdict behind it. 409 searches in skill-bearing sessions produced zero `cort` calls. |

The dependency runs one way, ClaudeCat → cort. cort's `PreToolUse` hook offers a generic
hand-off point that never names ClaudeCat (`cort hook-gate set`, which `claudecat gate install`
calls): a `Bash` payload goes to the configured command, which gets a time limit (200 ms by
default, at most 1 s). Only its exit 75 denies the call; a missing, slow or failing answer lets the
call through. Resource gating therefore makes a hook wait at most that limit, and removing ClaudeCat
changes nothing in cort. The deny is Claude Code's documented shape; in a live run on 2026-10-29 Claude Code, Codex
and Kimi each refused a `cargo check` with it while another build held the lock, and showed the agent
the reason (`docs/superpowers/specs/2026-10-28-resource-gate-handoff-design.md`, 進度).

Since 2026-09-01 the indexing scan runs the rule pack **in-process** through the `ast-grep-core`/`-config`/`-language` crates (proven byte-identical to the CLI on 1,604 match comparisons plus row-identical full indexes of two venues); the `ast-grep` CLI is still provisioned by `install.sh` and stays the engine of `struct --pattern` lookup. `CORT_SCAN_BACKEND=cli` puts the subprocess back on the indexing path; the scan engine's identity is part of `extractor_version`, so flipping it or bumping the crates forces a full re-index.

The repository is pure Rust: the product crate lives in [`rust/`](rust/), the dev-only agent-eval
harness in [`evals/`](evals/), and no JavaScript, TypeScript or Python exists as executable code. Bash
appears only in `install.sh` and `tests/install-smoke.sh`, where the platform requires a shell.

Five shipped commands (plus `status`/`projects`/`delete` utilities):

- `cort index [--incremental] [path]` — build or incrementally refresh the index (`ast-grep` + SQLite)
- `cort impact --symbol <name[,name2,...]>` — "what breaks if I change X": reverse dependents to
  depth 3, accepting a comma-separated batch. In `lean`, each row carries the dependent's definition
  line *and* the site that ties it to the seed (`@626`), tagged with the shape that attached it
  (`bare` / `scoped` / `receiver` / `type`)
- `cort memory <record|resolve|recall|status|check|configure|import-config>` — reviewed project facts in a shared Turso ledger, owned by cort; see [Project memory](docs/memory.md)
- `cort question <add|list|answer|close>` — a per-repo bag of questions for the human, in the same ledger database; see [Questions](docs/memory.md#questions-for-the-human)
- `cort afk <on|off|status>` — whether the supervisor is away: one fleet-wide record (not per project) in the same ledger database; `on`/`off` need `--quote` with the supervisor's own words. `present` only means nobody recorded AFK — the supervisor may have forgotten `cort afk on`, and no agent infers it; `cort afk --help` lists each verb
- `cort usage [days]` — local per-machine usage stats (best-effort; 1–90 days, default 30)
- `cort measure <configure|record|collect|health|status|report|show|cron>` — agent measurement in its own Turso database; see [Local usage recording](#local-usage-recording-offline-hook-separate-tursodb-upload)

`struct`, `context`, `read` and `recall` were removed on 2026-10-23 after zero invocations in 30 days
on both machines; for those jobs use `ast-grep run`, `rg`, or open the file. `cort memory recall` is a
different command and is unaffected. Existing indexes keep their (now unused) reading-notes tables, so
no re-index is needed.

`cort impact` takes `-f lean`: the same answer in a compact agent-oriented format, at about a fifth of
the tokens of the default JSON. Agents should pass it; see [Token cost](#token-cost) below.

The same flag governs failures, on every command that takes a format: requested lean, a refused
call prints exactly one `error: <code> ...` line on **stderr**, nothing at all on stdout, and
exits 1 — so a piped lean consumer (`| tail -1`, `grep`) never mistakes a failure for output. In
the default json format errors stay a pretty JSON envelope on stdout with exit 1, followed by the same
line on stderr, so `2>&1 | tail -1` shows the refusal and not a closing brace.

Rust (`.rs`) is indexed through the pinned `ast-grep` 0.45.3 rule pack. Top-level functions, `impl`
methods and type declarations (`struct`, `enum`, `trait`) are stored as symbol-scoped chunks, so
`cort impact --symbol <Type>` answers for a type the way it does for a function. A type alias and a
`const` are deliberately not chunks; see limitation 8.

Agent guidance is in `skills/cort/SKILL.md`: recall and record source-backed project memory, then check caller sets with `cort impact` before changing symbols.

## Token cost

`cort` is cheap when the question is a caller set. One recursive SQL walk replaces the
multi-hop `rg` + Read loop, so the cost stays nearly flat in depth while the grep path
grows with every hop — reads are 83–87% of `rg`'s cost, and each hop hands back names
that must be searched and opened again.

Deterministic probe, no model in the loop (historical numbers from
`evals/relation-cost.mjs`; recover with `git show 1a4052cc^:evals/relation-cost.mjs`):

| hops | `cort impact -f lean` | `rg` + reads to the same set | ratio |
|---|---|---|---|
| 1 | 968 tok | 16,584 tok | 14.8x |
| 2 | 1,022 tok | 86,949 tok | 67x |
| 3 | 1,136 tok | 127,531 tok | 62x |

End-to-end agent eval (2026-08-30, 5 graph-required tasks × 2 arms × 2 rounds = 20
cells): `cort` 10/10 success at a mean **992 tool-return tokens** against the baseline
arm's 4/10 at **7,642** — **$0.28 vs $0.79 per cell (2.8x)**, carried by a **7.7x
smaller tool payload** at **~4x fewer turns**.

Two readings must travel with the numbers: the payload ratio is not the invoice
(cached context dominates the bill, so the honest headline is the pair — 2.8x cheaper
at 10/10 vs 4/10), and `cort` pays out only when a relationship walk is actually
wanted (0.08% of 1,214 real instructions — see the `Demand, re-measured` section
below). Treat these as a floor on what the tool is worth in the harness it actually
runs in, not a controlled `cort`-vs-`rg` comparison. Full evidence: the `Eval results`
and `Re-analysis (2026-08-28)` sections below, `docs/2026-08-28-real-session-cost.md`
and `evals/runs/2026-08-30-graph{,-sample2}/`.

**Current Claude Code cost screen (2026-10-18).** A fresh 30-day local transcript census found
39.03 million estimated tool-result tokens and 14.77 billion provider-reported cache-read tokens.
The 11 most expensive transcript files by model usage carried 65.5% of summed model tokens; the
11 largest tool-output files carried 19.4% of estimated tool-result tokens. These are different
sets, and a transcript file can span several user instructions. This does **not** establish that
shorter tool output, `cort`, or any other intervention lowers whole-task Claude Code cost. The
[census and method](evals/runs/2026-10-18-claude-cost/README.md) identify long-session/context
cost as the first mechanism to test. `cort-evals cost-collect` now saves daily local aggregates;
[two separate paired trials](evals/cost-trials/README.md) are prepared for a bounded-context
handoff and compact tool output. Both have zero measured pairs so far, and neither has a savings
result.

**What keeps it true over time.** Every invocation appends one local row to
`usage.db` (see the `Local usage recording` section above), and every hook fire records
its outcome; `cort-evals` counts how often the walk is actually wanted (`demand`)
and grades every reported edge against file text (`verify-impact`). Features are gated
until `cort` wins on both token count and success rate — [`evals/README.md`](evals/README.md).
`cort-evals memory-uptake` scans SessionStart memory exposures and reports mechanical candidates as designed in [memory uptake](docs/superpowers/specs/2026-10-27-memory-uptake-design.md). With `--private DIR --sample N --seed S` it also writes owner-only numbered-turn packets and the committed reviewer prompt; `--private DIR --judged FILE` validates a reviewer's quotes against those packets, reports reasons by basis and stratum, and holds `findings_publishable` false until a human has answered all ten rows of `audit.jsonl`.

繁體中文版(僅此段): [Token cost · 台灣中文](docs/token-cost.zh-TW.md)

## What each language actually gets

Capability is per language, because the extractor pack is per language. Do not assume a verb works
just because the binary runs.

The `impact` column is split in two, because the old single column conflated them and the split
changed the ranking. **Relations** is which kinds of edge exist at all; **call-shape coverage** is how
much of one language's calling syntax the `calls` rules actually reach. Rust has the most relations
and the least complete call coverage — those are not the same axis.

| Language | `impact`: relations | `impact`: call-shape coverage |
|---|---|---|
| TypeScript, TSX, JavaScript | `calls` only (plus AngularJS 1.x registrations as seeds, see below) | **whole** — one undifferentiated `call_expression` rule |
| Python | `calls` only | **whole** — same |
| Rust | `calls` **+ `references`** (seeds: free functions, `impl`/trait methods as `Type::method`, `struct`/`enum`/`trait`) | **partial** — bare, qualified `Type::method()`, module-path `crate::m::f()` via suffix + `use`, gated receiver `x.m()` |
| Java | `calls` **+ `references`** (seeds: class/interface/enum/record, methods & constructors as `Owner::method`) | **partial** — bare `run()`, gated receiver `x.m()` / `Foo.bar()` / `this.m()`, `new Foo()`, types bare or qualified; `super.m()` is refused and surfaces as a gap |
| HTML | none — no rule file, by design (whole-file `unparsed` chunk) | none; template calls surface as **coverage gap rows** instead |

Java's methods all carry owners, so the receiver gate works the way it does in Rust — but Java
receivers rarely trace their owner's name (`customer` does not look like `CustomerRepository`), so
expect the gate to refuse more than it does on Rust code. Every refusal is honest: it comes back as
an `extracted_but_unresolved` coverage row naming file and line, never as a guessed edge.

HTML templates are indexed on purpose without rules: an attribute value is an opaque string to
ast-grep, so no honest edge can be cut from `ng-click="vm.save()"`. What indexing buys is the
completeness half — every indexed file's text is scanned, so a controller method called only from a
template appears as a named gap row instead of the file silently not existing.

### AngularJS (1.x)

`javascript.yml` knows the three shapes 1.x code is written in:

- **Registrations** — `angular.module('app').controller('UserListController', function …)` (also
  `service`/`factory`/`directive`/`provider`/`filter`/`component`, with or without the
  `['$scope', fn]` injection array) becomes a chunk named after the registered string, so
  `cort impact --symbol UserService` resolves. `run`/`config` name nothing and register no chunk.
- **Assigned methods** — `vm.reload = function () {…}` and `Foo.prototype.bar = function`, the
  controller-as style: chunked as bare-name methods (JS chunks carry no owner, so a receiver-shaped
  call to one is refused by the gate and surfaces as a coverage gap).
- **Object-literal methods** — `return { save: function () {…} }`, the ES5 service-body shape.

Two honest gaps: a call like `UserService.query()` never resolves (JS has no `.`-scoped fallback —
the same reason `formatter.formatToParts` stays unresolved in Rust), and a directive registered as
`myWidget` is not matched by mentions of its template spelling `my-widget` (word-boundary scanning
has no casing bridge). Both come back as rows, not silence.

Every language except HTML also ships an `edge:imports` rule, but **an import never becomes a
dependent** — see the relations section below for why.

## What relations the graph actually holds

Three kinds of edge are emitted by the rule pack, and only two of them can ever produce a dependent
row. The counts are this repository, indexed 2026-09-04.

| Relation | Languages | Raw edges | Relationships | Produces a dependent? |
|---|---|---:|---:|---|
| `calls` | all six (HTML: none) | 12,107 | 2,222 | **yes** |
| `references` | **Rust, Java** | 3,327 | 492 | **yes** |
| `imports` | all six (HTML: none) | 416 | **0** | **no** |
| `exports` | *none emit it* | 0 | 0 | — |

Three facts a reader should not have to reconstruct from the limitations list:

**An `imports` edge never becomes a relationship, by construction.** A top-level `use` or `import`
belongs to no function chunk, so its raw edge carries an empty `source_symbol` and is dropped before
resolution. Imports exist to narrow ambiguous call targets, nothing else. This is scope, not a defect
to fix later: attaching a file-level import to some chunk would be inventing an answer. What a
dropped import means for a caller set is disclosed by `--coverage` instead (limitation 11).

**`exports` is dead vocabulary.** `chunker::EDGE_REL_TYPES` and the schema CHECK both allow it and no
rule in `src/pack/rules/` emits it. It is listed here so nobody reads the schema and concludes the
graph tracks exports.

**"What implements this trait" is already answered, under another name.** In `impl Emit for FeedSpec`
both `Emit` and `FeedSpec` are `type_identifier` nodes, so the Rust `references` rule attaches both.
There is no separate `implements`/`inherits`/`extends` relation and none is planned: the edge exists,
it carries the line that names the trait, and a distinct label would add a word rather than an answer.
The honest gap is the other direction — TS/JS/Python have no type-reference rule at all, which is
where `extends`, `implements` and type annotations live in those languages.

There is no callee direction anywhere in the product. `impact` emits `dependents`; there is no
`dependencies` verb.

Rust `impact` covers the indexed call shapes and resolves
module paths by suffix — treat its output as candidates. For the precise caller list use `cargo check` /
`cargo build` errors — a compiler beats a name-resolved graph here. See `docs/2026-08-28-real-session-cost.md` §1.3.

## Local usage recording (offline hook, separate TursoDB upload)

Every cort command appends one row to a **central, local** SQLite database at
`$CORT_CACHE_DIR/usage.db` (default `~/.cache/cortex-ng/usage.db`). Code indexing, code queries,
and local usage recording contain no network work. Explicit `cort memory` commands read or write
reviewed facts in the shared Turso database, and Claude Code's SessionStart hook reads it.
Cross-machine upload of usage rows is `cort measure`'s job alone,
kicked in the background from cort's own hooks; queries and hooks do not wait for it. ClaudeCat
collects nothing.
Schema-v2 rows carry their own hashed `machine_id` and source. Pre-v2 rows retain
`legacy_unknown` per-row attribution; their database-wide stamp is only a historical hint.

What is recorded per invocation: command name, status (ok/error) and error code only, the
project id, allowlisted arguments (symbol, project-relative path, line range), for reads the
requested vs effective content mode and `source`, whether the index was evaluated as stale, the
exact rendered output size (`bytes_out`), and `saved_bytes` — raw body bytes the caller did not
pull into its context, counted on exactly two paths: a receipt cache hit (the body the receipt
omitted) and a ranged `read` (the file bytes outside the requested range, measured against the
file on disk — issue #4; one nonzero row in the first quarter's log was the whole column
before this second formula landed). Until 2026-10-25 a `no_shape` silence also recorded a shape
fingerprint — the tool name plus the payload's top-level key *names* — so the 83% of hook runs
that declined on shape could be ordered by demand (issue #3); key names are harness vocabulary,
never payload content. Both `saved_bytes` paths, the content modes and `source` belonged to `read`,
removed on 2026-10-23: no new row carries them, and the columns and report fields stay so the older
rows inside the 90-day window still read the way they were written.

Hook rows carry no payload content. The one exception that ever existed was a hook suggestion
that actually reached the agent: a v≤5 row stored the final user-authored prompt as an excerpt
(up to 240 characters), beside the hook outcome, scrubbed of absolute paths, URLs, common
credential prefixes and the local account name. The suggestion was removed on 2026-10-25, and the
thin trigger that replaced it writes identifiers only — harness, model, the harness's own tool
name and the project id (see [the hook section](#the-pretooluse-hook--the-retrospective-half-of-the-routing)).
v≤5 rows stay in the local `usage.db` for its 90-day retention, so such an excerpt can still be
found there until they age out (the remote copies were discarded at the 2026-10-28 measurement restart); that scrubber was excerpt-level, not a guarantee that every
sensitive phrase is detected. The transcript itself was never copied, and when the hook could not
read a supported transcript it stored a status such as `no_transcript_path` or
`transcript_unreadable`, not a guessed need. Transcript readers covered Claude Code/Grok-compatible
JSONL and Codex rollout JSONL; Kimi's payload has no transcript path, so its demand was marked
`no_transcript_path`. Integration tests exercise the real hook command and usage row for Claude
Code and Codex; they verify capture, not uptake.

What is otherwise never recorded: file contents, the arguments of an unknown or removed command
(only the typed command name is kept, as `rejected`), clap/error messages, absolute home paths. The recorder is best-effort:
it never retries, never blocks beyond 25 ms for database writes, and a logging failure can never
change a command's output or exit code — which also means the report can only ever under-count.

Read the report with `cort usage [days]` (1–90, default 30; retention is 90 days, pruned at
most once per day). Two fields deserve care: `receipt_hit_rate` counts only successful
`auto`-mode reads, so toggling `--content full/receipt` does not distort it; and `saved_bytes`
means raw body bytes omitted on the two paths above — it is **not** a claim about total output,
network or cost savings, and format choices (lean vs json) and symbol-slice counterfactuals are
deliberately **not** counted, because a counterfactual is where a savings number goes to
become vanity. The report itself is written to the log after it is rendered, so an invocation
never appears in its own report.


**Uploading these rows (`cort measure collect` and the event step of manual `cort measure record`).**
The hooks' `kick` is the only automatic collection trigger; the installer and upgrader remove cort's
legacy cron entry. `cort measure cron` remains available to install or remove it manually. Background
collection uploads batches of local `command_log` and `index_health_log` rows and writes its result to
`measure.log`. A dead network leaves rows local for a later attempt. Both logs keep uploaded rows 90 days
and rows not yet uploaded 180 days, pruned when a new command is recorded, before asynchronous
collection. A row still not uploaded after 180 days is deleted and counted: `cort measure status` reports `pruned_unuploaded_rows`
and the next collection writes the count to `measure.log`. An upload pending for more than 7 days
shows as `upload_stalled_days` in status and as a warning line in `measure.log`. Uploaded
events are kept remotely for good. On 2026-10-28 measurement restarted at 00:00 Taiwan
time (2026-10-27 16:00 UTC): old events, aliases, compactions, and imported rows are discarded.
No event before that instant is uploaded again, even when local progress is rebuilt against an
empty measurement database. Daily cost reports from the UTC day spanning the restart are skipped
because they cannot separate costs from before and after the instant.

## Install

```bash
./install.sh              # cort v0.1.0 + ast-grep v0.45.3 + skill to ~/.claude/skills/cort/
./install.sh --check      # verify without mutating
./install.sh --uninstall  # remove managed artifacts only (reads manifest v2)
./install.sh --force      # on unmanaged skill collision: backup and replace
./install.sh --with-rustup # bootstrap rustup if cargo is missing
./install.sh --no-hook    # skip wiring both hooks into Claude Code / Codex / Kimi settings
./install.sh --stage-only # build + stage + validate one generation; prints its id; touches nothing live
./install.sh --activate-only --gen <id>  # flip a staged generation live (symlink + shim + cort_bin only)
```

On a machine that already has a `cort_bin` manifest entry, a bare `./install.sh`
says `existing installation — upgrading with rust/target/release/cort_upgrade`,
builds the release tree if needed and hands off to [`cort-upgrade`](#update) —
full installs do not own upgrades, so its output and exit status are the result.
`--keep-mine`, `--defer` and `--ack NAME` are forwarded to it (and are an error,
exit 2, on a fresh install). `./install.sh --force` really reinstalls over it.

**What it does:**

- Downloads pinned `ast-grep` v0.45.3 prebuilt `app-<target>.zip` for your platform (Linux x86_64/aarch64, macOS x86_64/arm64) from GitHub Releases and verifies SHA-256 (repo-maintained; upstream publishes no checksums) — fail-closed: an empty or mismatched checksum refuses to install. Falls back to `cargo install ast-grep --version 0.45.3 --locked` (requires Rust 1.88+).
- Builds `cort` from `rust/` with `cargo build --release --locked` on **every** run and installs the binary plus its ast-grep pack (`src/pack`, located at runtime via `CORT_PACK_DIR`) to `~/.local/share/cortexyoung/cort`, shimming `~/.cargo/bin/cort` or `~/.local/bin/cort`.
- Deploys `skills/cort/SKILL.md` to **both** agent homes — `~/.claude/skills/cort/SKILL.md` and `~/.codex/skills/cort/SKILL.md` (honouring `CODEX_HOME`) — **byte-for-byte the repo file**. The installer writes nothing inside the document: the frontmatter block holds keys only (`name`, `description`, and nothing of ours), both loaders anchor that fence to line 1, and `rust/tests/skill_format.rs` fails the build if a source stops parsing. Ownership lives in `.cortexyoung-managed` beside the skill, which records the SHA-256 of the bytes we deployed — so a hand-edit of a deployed `SKILL.md` reads as someone else's file and is refused, not silently overwritten. Edit `skills/<name>/SKILL.md` in this repo instead; one source feeds both homes. Preflights collisions before mutating: skips if hash-equal, replaces what it owns, refuses what it does not (use `--force` to backup and replace). An old `ast-grep` skill is removed only when its stamp matches its current bytes; edited or unstamped copies remain with a notice. Uninstall removes owned skill documents and stamps.
- Wires **two** hooks into `~/.claude/settings.json`, `~/.codex/config.toml` and `~/.kimi-code/config.toml` in the **same run** as the skill (skip all of them with `--no-hook`): a `PreToolUse` trigger that records one row per fire in local `usage.db` and kicks collection, and a `PostToolUse` edit hook that repairs an existing index. Both exit 0; only a configured external gate exiting 75 can make `PreToolUse` deny a call. `cort hook-install --all` resolves all six entries from its own table (`install.sh` names no path, dialect or subcommand), and the single-entry form takes an explicit `--format` and `--event` — JSON via `rust/src/settings.rs`, Codex's nested TOML via `rust/src/settings_toml.rs`, Kimi's flat `[[hooks]]` TOML via `rust/src/settings_kimi.rs` — never `jq`: every one of them preserves the hooks you already have, rewrites our own entry when the binary moves instead of adding a second, collapses duplicates down to one, refuses outright to overwrite a settings file it could not parse, and gives an install-then-uninstall cycle back byte for byte. (The format used to be read off the file extension. Two of these three files are called `config.toml`, so each caller now names its own.) Grok reads the same `settings.json` as Claude Code and needs no entry of its own. See [the hook section](#the-pretooluse-hook--the-retrospective-half-of-the-routing) for the current runtime behavior and the dated measurements behind the removal.
- Adds a single bounded idempotent `PATH` block to your shell profile (`.bashrc`/`.zshrc`/`.profile`) so `cort` and `ast-grep` are on `PATH`; removed on `--uninstall`.
- Records ownership in `~/.local/share/cortexyoung/manifest` (v2 `key:value` lines) — uninstall only removes what it installed, never a pre-existing binary.

**Requirements:** `curl` or `wget`, `tar`, `unzip`, `sha256sum`/`shasum`. Rust (cargo) — cort is the Rust binary; `--with-rustup` bootstraps rustup if cargo is missing.

## Update

```bash
git pull --no-rebase
cargo build --release --locked --manifest-path rust/Cargo.toml
./rust/target/release/cort_upgrade --check   # diagnose: no locks, no writes, no repair; same exit taxonomy
./rust/target/release/cort_upgrade           # stage -> drain -> activate -> repair -> reindex -> verdict -> prune
```

`cort-upgrade` is the upgrade path on any machine that already has a `cort_bin`
manifest entry (a bare `./install.sh` hands off to it there — see [Install](#install)).
The binary is repo-local and never installed: it runs the new tree's code, so it
inherently knows what the new release needs; its only question about the machine
is "what's installed". The sequence, each boundary re-verified: **diagnose**
unlocked — if the verdict is already Ok it stops here, touching nothing (the
steady state must be free); **stage** the new generation (`--stage-only`:
lock-free, invisible, validated, prints the content-addressed id); take **two
flocks** — admission closes the gate on new workers, activity drains in-flight
ones with a 30s deadline, hooks stand down and `cort index` refuses rather
than race an upgrade; **activate** the payload only (no skills, no hooks —
upgrade policy is never pre-empted by the installer); **rewire** hooks
(judge → repair → re-run status → re-judge; a repair is reported as landed
only after the re-check says so) and skills (only ones the installer owns —
an unstamped divergence is `install.sh --force`'s decision, `--keep-mine`
defers yours as `deferred-by-user`); **migrate** indexes — a drifted index
with a live directory is rebuilt eagerly and its reasons re-read before
Current is believed, a gone directory records its debt as `absent` and never
fails; then the **verdict**; and only when that verdict is Ok, **prune** the
superseded generations. Two survive: the live one and the one this
activation replaced, which is read off the `cort` symlink *before* the flip
(directory mtimes cannot say it — a re-activated generation keeps its old
one). It runs last because until the re-verify passes, the replaced
generation is the way back. It removes nothing, and says why on stderr,
unless the live link resolves to a real generation in this install root, the
replaced one is known and distinct from it, and the installer lock is free.
A bare `install.sh --stage-only` takes no lock by design and is not covered.
A failed removal is reported with its cause and never changes the exit code
(housekeeping cannot fail an upgrade that landed); the steady state and
`--check` touch nothing.

Exit codes: **0** everything current, **1** partial — any drifted/unreadable
component not `--ack`ed (gone directories never fail; unreadable never
passes), **2** fatal — locks unobtainable or staging failed, the only two
"cannot proceed safely" states. Flags: `--check` (diagnose only),
`--ack <name>` (accept one drifted component; persisted beside the lock
files, so it survives to the next run), `--keep-mine`, `--defer` (record
index debt without rebuilding). The first upgrade under the locking prints a
one-time `partial_drain_first_upgrade` note — the 30s drain cannot prove
exclusion of workers running pre-lock binaries — and marks itself done only
after a fully successful run.

Installed sizes (Linux x86_64 release, measured 2026-10-28): `cort` is ~22M and
`cort_upgrade` ~15M. From commit `3fed89ed` until C4, `cort` was ~45M because it
linked the replica client (`turso` + `tokio` rt-multi-thread); C4 removed both.

## Upgrade note — index schema v3 through v7

Schema v3 adds a `raw_edges` table: the unresolved call/import matches that the relationship graph
is derived from. It exists because resolution spans files — re-indexing one file used to delete its
target chunks, `ON DELETE CASCADE` took the edges pointing at them with it, and the unchanged
caller's edge was never rebuilt (audit F-01, `docs/2026-08-29-project-audit-root-causes-and-remediation.md`).

Schema v4 adds two columns: `raw_edges.call_form` / `relationships.call_form` (`bare` | `receiver` |
`scoped`), and `relationships.call_site_line` — the line inside the caller that names the callee. The
form exists because a receiver call (`tally.add()`) is resolved by a different rule than a bare one,
and the line exists so that one edge can be checked by reading one line. Both are carried into
`impact` output (`@626 receiver`), and both are recorded for every edge, not only receiver ones.

Schema v5 widens two CHECK constraints: `rel_type` gains `references` and `call_form` gains `type`.
SQLite cannot alter a CHECK in place, so `relationships` and `raw_edges` are rebuilt in place, each
inside its own transaction, with **every column named explicitly on both sides of the copy**. That
last detail is not fussiness: `migrate_v4` adds its columns with `ALTER TABLE ADD COLUMN`, which
appends, so a v3-then-v4 database carries `call_site_line`/`call_form` at the end while a fresh one
from `schema.sql` carries them in the middle — five of eight columns differ, and a positional
`SELECT *` copy would put `confidence` into `call_site_line`. This repo's own index was such a file;
the upgrade was run against it and its 2,210 relationships and 12,463 raw edges came through with the
column order afterwards identical to a fresh database.

Schema v6 adds `file_state.indexed_uncommitted` (issue #5): a file that hook-refresh indexed from
**uncommitted** content is marked, and the incremental pass keeps it in the examined set until its
content agrees with what git vouches for — because a `git checkout`/`stash`/`reset` of such a file
silences both narrowing diffs while the index keeps answering from content git has never seen, and
`status` reported fresh the whole time. The DEFAULT 0 is the safe value for existing rows, so the
migration forces no rebuild.

Schema v7 adds `file_state.chunk_count` (issue #2), splitting the zero-chunks ambiguity: **0** =
the extractor ran and the file holds nothing chunkable (a correct refusal — a two-line driver
script), **>0** = declarations stored, **-1** = written before v7 and never rewritten (unknown,
never pretending to be a scan result). A read-only auditor subtracts the first case from coverage
gaps with one column.

Nothing to do by hand in any of the three cases. An index written by an older cort is detected on first use,
reported as stale, and rebuilt in full by the next `cort index --incremental` (which falls back to a
full index while the graph is pending, then clears the marker). An older database is upgraded in
place with `ALTER TABLE` — `CREATE TABLE IF NOT EXISTS` never adds a column to a table that already
exists — and the added columns stay `CHECK`-constrained, so a form this build does not know cannot be
stored. Until that rebuild runs, `impact` results come from the pre-upgrade graph (with `@-` where no
call site was recorded) and `index_is_stale` is `true`. Since the upgrader exists the actor is no
longer "the next command that happens to touch the index": `cort-upgrade` rebuilds every drifted
index with a live directory itself (then re-reads the rebuild reasons before believing it), records
the debt of indexes whose directory is gone, and says so per project in its verdict.

## Uninstall

```bash
./install.sh --uninstall  # removes managed cort + ast-grep binaries, CORT_HOME, skills (claude + codex), PATH block, hook, manifest
```

The hook is unwired *before* the binary is removed, because `cort hook-install --remove` is what owns the JSON edit. Hooks that are not ours are left alone.

Pre-existing binaries and unmanaged skills are never removed. A machine that took the retired `--with-xgrep` option still has its `xgrep` skill removed here, through the `skill_xgrep` manifest key the old installer wrote; the `xg` binary goes with it only if that manifest says this installer put it there.

## The ast-grep 0.45.3 pin — why fail-closed

`ast-grep` is the only parser (never add an in-process parser, never call `sg` — on Linux `/usr/bin/sg` is `setgroups(1)`). The pin is `0.45.3` exactly: the installer verifies the download's SHA-256 against repo-maintained hashes for `app-<target>.zip` before extracting. An empty expected hash is fatal (`no checksum on record`), and a mismatch is fatal (`refusing to install an unverified binary`). This is fail-closed because installing an unverified binary would silently change parse behaviour — `parse_failed` detection, pattern validation, and `impact` all depend on the same parser version.

Alternative install (same pin, same fail-closed version check):

```bash
cargo install ast-grep --version 0.45.3 --locked  # requires Rust 1.88+
```

## Eval results (2026-08-26)

Three three-arm agent evaluations were run with the shipped harness (`rg+Read` vs `ast-grep+Read` vs `cort`,
fresh subagent per task, strict tool policies, hand-verified labels):

| venue | success (rg / ag / cort) | mean tokens (rg / ag / cort) | verdict |
|---|---|---|---|
| this repo (76 chunks) | .80 / .80 / .80 | 186k / 200k / 388k | STOP |
| cct (2,531 chunks) | 1.00 / 1.00 / 1.00 | 180k / 486k / 656k | STOP |
| cct, heaviest 3 cells after ergonomics fixes | 1.00 / 1.00 | 392k / 2.19M* | STOP |

\* one cort run spiralled into a 171-turn verification loop — single-seed cells are dominated by agent
behavioural variance; excluding it entirely still leaves cort above baseline.

Reading at the time: answer quality is identical across arms once labels are clean; `rg` + Read is the
cheapest arm in every round because current models are grep-native. Cort's graph adds correctness nowhere
and costs 2-3.6x in total context. **Full evidence: `evals/runs/2026-08-26{,-cct,-cct-r3}/`.**

## Re-analysis (2026-08-28): the gate was measured on the wrong case

The STOP verdict is real but its scope was overstated. Three defects made it unavoidable, and none of them
are "the graph does not help". Full write-up (method, numbers, what remains unproven):
`docs/2026-08-28-graph-cost-reanalysis.md`.

1. **The deciding metric was never recorded.** All 30 cells across all three rounds have
   `tool_return_tokens: null` and `read_calls: null`. The only number ever compared is `total_tokens`,
   which is `input + cache_read + output` — i.e. turns multiplied by an accumulating transcript. It measures
   how much the agent talked, not what the tool cost. `evals/runs/2026-08-26/token-raw.json` (the only round
   with a token breakdown, 15 cells) shows it directly: `cache_read` is 69-94% of every cell, median 88%.
2. **No task needed the graph.** Of the 10 tasks, every `expected_symbols` label is depth 1 or a literal
   string / config lookup. Three of them (`where-is-confidence-set`, `where-market-open-decided`,
   `do-bindings-trace`) are answered by one `rg`; `rg` solved `where-market-open-decided` in 1 turn and
   `cort` took 20. The transitive closure in `getTransitiveDependents` — the actual product — was never
   asked to run.
3. **The graph was blind to the venue's most important symbols.** `cct`'s route handlers are
   `export const handleX = createHandler('...', async (req) => {...})`. The chunker matched only
   `function_declaration`, `class_declaration` and `method_definition`, so those bindings produced **no
   chunk**, calls inside them had `source_symbol: null`, and `relationshipRowsForFile` dropped those edges.
   Round-2's own hand labels (`handlePreMarketBriefing`, `handleEndOfDaySummary`) were therefore
   unreachable by `cort impact` at any depth — the cort arm scored 1.00 only because the agent went and
   read files, which is precisely the turn inflation that produced the STOP.

Measured on tasks that require a relationship walk (deterministic probe, no model in the loop; `cct`,
2,713 chunks; medians over 6 auto-picked multi-hop symbols). **Provenance:** that probe was
`evals/relation-cost.mjs`, which lived in the JS tree and was deleted by the Rust cutover
(`1a4052cc`), so these numbers are historical evidence, not a reproducible command; recover it with
`git show 1a4052cc^:evals/relation-cost.mjs`, or re-price it as a `cort-evals` subcommand (the
harness is Rust now, so that probe belongs in `evals/`):

| hops | `cort impact -f lean` | `rg` + reads to reach the same set | ratio | share of rg cost that is reads | rg hit precision |
|---|---|---|---|---|---|
| 1 | 968 tok | 16,584 tok | 14.8x | 83% | 0.67 |
| 2 | 1,022 tok | 86,949 tok | 67x | 86% | 0.42 |
| 3 | 1,136 tok | 127,531 tok | 62x | 87% | 0.57 |

`rg`'s cost is dominated by **reads, not greps** (83-87% at every depth), and it grows with hop depth
because each hop hands back names that must be searched again — and every hit must be opened to learn which
symbol encloses it. Of the hits `rg` returns, the share actually on a dependency path ranged 0.04-0.90
across the six symbols (medians in the table); a common name like `logInfo` or `createHandler` is the
expensive case, because the name is everywhere and most of that "everywhere" is irrelevant. `cort`'s cost
is nearly flat in depth because the walk is one recursive SQL query.

Soundness of those same answers, checked independently against file text: 100/100 dependents confirmed
across 5 chains (`cort-evals verify-impact`, re-run on the current binary — see
[`evals/README.md`](evals/README.md)). Since schema v4 the same checker also grades the *single line*
each row reports: 117/117 at `line_precision` 1.0 on those cct chains, and 64/64 on four chains in this
repo — where the body-level check scores 0.667 on `Tally::add` because the body contains `tally.add` and
the seed was asked for as `Tally::add`. That is the same 5 chains re-indexed with the previous build
(23/4/4/20/66 dependents) against the v4 index (identical counts): the upgrade moved no TypeScript
baseline, because no TypeScript rule changed.

**What the two new columns cost.** The `lean` dependent row grew from four fields to six, so the same
answer is bigger: `logInfo --depth 3` 4,411 → 5,069 bytes, `getCurrentTimeET` 1,641 → 1,874,
`handleReportsStatus` 835 → 873, `createBacktestingStorage` 1,414 → 1,619 (cct, same two binaries, same
index contents, ~15% average). The 7.7x payload advantage over the shell arm becomes ~6.7x. It buys the
removal of the read that used to be required to check a row, which is the half of the goal sentence that
was still open.

**Corrected positioning: `cort` is an agent tool for relationships, and `rg` stays the right tool for
strings.** The claim "graph adds correctness nowhere" is withdrawn; it was only ever tested where the graph
could not apply.

What that section left unproven has since been measured. Two rounds of the end-to-end two-arm eval
(`cort-evals run-agents`, 5 graph-required tasks x 2 arms x 2 rounds = 20 cells, metrics-only under
`evals/runs/2026-08-30-graph{,-sample2}/`) give the `cort` arm 10/10 success at a mean 992
tool-return tokens against the baseline arm's 4/10 at 7,642, and the spec section 8 gate returns
`cort_beats_ast_grep=true` for the first time with the metrics actually recorded. Two readings are
load-bearing and are spelled out in
[`docs/2026-08-29-project-audit-root-causes-and-remediation.md`](docs/2026-08-29-project-audit-root-causes-and-remediation.md)
sections 13f and 13n: the comparator is **an agent's whole shell**, not `rg` — headless
`--allowedTools` does not bind Bash (audit F-11), so most cells carry `arm_held: false` and must not be
averaged as a tool-vs-tool A/B — and the labels are the graph's own output confirmed against file text,
which rules out fabrication but is not compiler-grade truth.

**The payload ratio is not the money, and the money is smaller.** The same committed rows carry
`cost_usd`, and it had never been quoted here. Per cell, averaged over the same 20 cells: the `cort`
arm cost **$0.28** against the baseline arm's **$0.79** — **2.8x**, not 7.7x, because the tool payload
is one term in a bill dominated by cached context (`cache_read` 102k vs 438k). Anyone comparing
"7.7x smaller payload" with a monthly invoice will not find it, so the honest headline is the pair —
**2.8x cheaper at 10/10 success against 4/10** — with the payload and turn ratios (7.7x, 4.0x)
as the mechanism rather than the result. Both are re-derivable from the committed rows —
`cort-evals summarize evals/runs/2026-08-30-graph{,-sample2}/*/rows.json`, or the `cost_usd` field
of those files.

**That pair does not survive being quoted on its own, and the success half breaks first.**
`arm_held` is **0/10** on the baseline arm against 7/10 on the `cort` arm, so what was measured is
*this agent setup holding `cort`, against an uncontrolled shell, on graph-labelled tasks* — not
`cort` against `rg`. Read every number in this paragraph as a floor on what the tool is worth in
the harness it actually runs in, never as a controlled comparison of two tools.

The demand side points the other way and is measured separately:
[`docs/2026-08-28-real-session-cost.md`](docs/2026-08-28-real-session-cost.md) goes through 1,565 real
prompts from the two heaviest repos and finds relational questions rare in daily use. `cort` is cheap
when a relationship walk is actually asked for; it is not asked for often. `docs/2026-08-28-end-to-end-eval-wip.md`
is the historical prerequisite note behind that eval run, marked superseded, including the one claim in it
that measurement falsified.

### Demand, re-measured (2026-08-31)

The 2026-08-28 note concluded "0 of 1,565 real prompts asked about code relationships" — and its
transcripts have since been deleted by Claude Code's 30-day retention, so it can no longer be recomputed.
[`docs/2026-08-31-demand-recheck.md`](docs/2026-08-31-demand-recheck.md) re-measures it with a committed
tool (`cort-evals demand`) over the 301 transcripts that still exist on this machine (95 Claude Code + 206 Codex): 1,214 genuine user
instructions contain **one** relationship question (0.08%), and 4-7 (0.33-0.58%) are instructions that
cannot be done correctly without a call-site set — all of them delete, refactor or review. 42% of what
arrives as a "user message" is a pasted agent report being fact-checked. Every hit is listed with the
needles that fired, and the hand verdicts are committed beside them.

So the goal is stated where it can be argued with, and in [`AGENTS.md`](AGENTS.md) as the project's
long-term direction: **make the caller-set enumeration an agent already performs — and often gets
wrong — both cheap and checkable.** Cost per use is settled (7.7x smaller tool payload at ~4x fewer
turns, 10/10 vs 6-of-10-wrong on the same tasks). Checkability moved on 2026-08-31: schema v4 records
the line that names the callee and the shape the call arrived as, `impact` prints both, and
`cort-evals verify-impact` now grades an edge against that single line — 117 of 117 dependents
confirmed across the 5 cct chains at `line_precision` 1.0, and 64 of 64 across 4 chains in this repo,
where the older whole-body check scores 0.667 on `Tally::add` because the body says `tally.add` and the
seed was asked as `Tally::add`. What is still open is stated in
[`docs/2026-08-31-recall-wip.md`](docs/2026-08-31-recall-wip.md). The boolean half of it landed the same
day (coverage-v2): `enumeration_may_be_incomplete` now has two causes — a named gap row, or a file the
screen never read — and `unparsed` is advisory, after two chunk-less files in this repo were enough to
set the flag for every one of 60 sampled seeds. What remains is the receiver gate's recall: it attaches
9 of 4,833 receiver call sites here.


## Documented limitations (contracts, not apologies)

1. **Index staleness — and the heal that owns it:** the index can lag unsaved edits and brand-new untracked files, but the query repairs the cache itself: `impact` brings the index up to the tree **before** answering (milliseconds when an incremental suffices, ~1-2s when a full rebuild is owed), and say so with `self_healed` + `heal_mode` in the payload. A tree past `CORT_HEAL_MAX_FILES` (default 2000 indexed files — measured anchor: gwebcdb at 9,022) answers immediately with `heal_deferred` naming why, while a single-flight background rebuilder (`.heal-<project>.lock`, flock, kernel-released on death) clears the debt; `CORT_NO_HEAL=1` restores a strictly read-only run. `cort index` must have been run once for the project — the heal repairs, it never creates, and an empty husk (a create that died mid-run) is named as `heal_deferred: "empty_index_never_creates"` instead of answering `rebuild_required` in silence. Staleness covers three things, not one: a file whose indexed content no longer matches disk; a relationship graph that has not been recomputed since its chunks changed (the `graph_pending` marker — set by an interrupted index or an older-schema database — makes every graph answer stale instead of quietly wrong); and a HEAD the index was never built from, which is how a `git pull`, `checkout`, `rebase` or someone else's commit arrives — the tree is clean against the new head while every chunk still describes the old one. `impact` also carries `repair` (lean header and JSON) — what the edit hook's automatic repair would do about that staleness, in the hook's own outcome vocabulary: `none` (nothing owed), `refreshable` (an incremental is accepted; the next edit heals it), `rebuild_required` (the hook refuses — superseded extractor or schema, an incomplete graph, or a tree git cannot narrow — and the next foreground query heals it instead). The JSON keeps the raw facts beside the token: the `rebuild_required` reasons and `candidates_narrowed`.
2. **`chunk_id` stability:** `chunk_id` is stable only while a symbol's first line does not move — inserting lines above a symbol changes its id.
3. **No keyword or semantic search:** `cort context`, the FTS keyword verb, was removed on 2026-10-23 (zero invocations in 30 days). There is no vector search, RRF or reranking either; use `rg`.
4. **Const-bound functions are chunks; plain aliases and collection transforms are not.** `const f = (x) => ...`,
   `const f = function () {...}` and `const f = factory(async () => {...})` are indexed (`src/pack/rules/*.yml`,
   `cort-*-chunk-const-function`). `const rows = xs.map(x => x)` stays data — the wrapper form only counts when
   the callee is a bare identifier, so method-call transforms never become symbols. Rebuilding an index written
   before this rule adds ~1% chunks and ~2% relationships; `cort index` (full) is required once.
5. **Name-based target resolution:** relationship targets are resolved by symbol name. A same-named symbol in an unimported file can still surface as `AMBIGUOUS`, even if it is not actually imported.
6. **No structural search verb:** `cort struct` was removed on 2026-10-23 (zero invocations in 30 days). Run `ast-grep run -p '<pattern>' --lang <lang>` directly. The binary is `ast-grep`, never `sg`.
7. **FTS tokenizer is bare `unicode61`:** the design calls for `unicode61 "remove_diacritics 1" "tokenchars ._$"`, but the bundled SQLite that ships with rusqlite 0.32 rejects every parameterised `unicode61` form (the JS reference via `better-sqlite3` had the same limit). The index still maintains `chunks_fts`, but since `cort context` was removed no command queries it. `src/schema.sql` carries a `NOTE` and reverting is one line once a SQLite build accepts the parameters.
8. **`impact` is only as good as a language's edge rules:** the relationship graph indexes the call
   shapes the language's `edge:calls`/`edge:imports`/`edge:references` rules in `src/pack/rules/`
   capture. For Rust that is three call shapes — bare (`foo()`), qualified (`Type::method()`) and
   receiver (`x.method()`) — plus a fourth, non-call shape (a `struct`/`enum`/`trait` named in a type
   position, `call_form: type`, added 2026-09-04), plus
   module-path calls (`crate::m::f()`) resolved by name and module-path suffix with `use` statements
   feeding the same map; only the internal prefixes `crate::`, `self::`, `super::`, `::` are rescued,
   so a dependency call like `Vec::new` stays unresolved and visible instead of inventing an edge
   (`docs/2026-08-31-rust-qualified-call-resolution.md`). Measured on this repo: the rule added 18
   module-path edges, all real (`usage::now_ms()`, `arms::resolve_binary()`, `coverage::attach()`), and
   narrowed six previously-`AMBIGUOUS` bare calls onto the module their `use` names; `Vec::new` (75
   sites), `fs::write` (44) and `String::new` (28) still attach nothing and stay visible as gaps.

   **Type references (2026-09-04, measured).** `struct`, `enum` and `trait` declarations are chunks,
   and a use of one in a type position is a `references` edge carrying the line that names it — so
   `cort impact --symbol CallForm` went from `seeds=0 dependents=0` to `seeds=1 dependents=4`, each
   row checkable by reading one line. Qualified paths keep their module: `settings::SettingsError`
   and `settings_toml::SettingsError` are two live types in this repo, and each of `main.rs:1025`
   and `:1036` attaches to its own definition. Graded on six type seeds: **146 of 146 dependents
   confirmed**, and hand-adjudicating all 21 `SettingsError` rows for the phantom the grader cannot
   see (an edge to the wrong same-named module) found **zero**. Cost, isolated on the same binary and
   tree by removing the three rules and re-indexing both ways: chunks 1,236 → 1,356, relationships
   2,222 → 2,714, raw edges 12,523 → 15,850 (+27%), index 978ms → 1,140ms (+17%).

   Three things this does **not** do, stated because the first was the reason it was built. It did
   not move the routing numbers: over one corpus of 58,826 commands and 236 hook fires, the eval
   screen's confirmed bucket went **59 → 63**, four fires, not the ~26 a name-shape estimate
   predicted. (Method note, because it caught this measurement out once: `cort-evals hook-probe`
   had no `--since` and read whatever transcripts were on disk when it ran, so a before/after had
   to be two binaries run **back to back** — an earlier version of this paragraph compared a
   57,143-command run against a 58,637-command one and called them the same corpus. The probe was
   removed on 2026-10-24.) Spot-checking the CamelCase
   symbols still rejected — `StellarHazard`, `UnitDestroyed`, `AnalyticsEngine`, `D1ExecResult` —
   none is declared anywhere in those repositories: they are dependency and std types, and `cort` has
   no seed for them either, so the rejections are correct. It does not cover `const`/`static`
   (`HOOK_TARGETS` still reports `seeds=0`): a const use is a plain `identifier` in this grammar,
   indistinguishable without scope analysis from every local and parameter. And it does not exclude
   generic parameters — `T` and `E` are extracted and normally resolve to nothing, but a project that
   declares a real type by that name would get a phantom; measured at zero here, unmeasured
   elsewhere.

   **Import edges themselves never become relationships** (2026-09-01, measured): a top-level `use`
   belongs to no function chunk, so its raw edge carries an empty `source_symbol` and drops before
   resolution -- 336 import raw edges on this repo, 0 import relationships. A TS/JS module specifier
   (`./utils`) is a path, not a symbol name, and cannot match a chunk either. Imports feed call
   narrowing only. That is a scope fact, not a defect to quietly fix later: attaching a file-level
   `use` to some chunk would be inventing an answer. What a dropped import means for a caller set is
   handled by `--coverage` -- see limitation #11.
   **What it cannot see:** a qualifier that is a *dependency* module while a local module carries the
   same name. `use std::fs;` + `fs::write(..)` in a project that ships `src/fs.rs::write` attaches to
   the local one as `INFERRED` -- not `AMBIGUOUS`, because the external crate is not indexed and has no
   candidate to disagree with. Separating them needs the crate's own name or `mod` declarations (the
   undecided half of "B"); the behaviour is pinned by
   `a_std_module_qualifier_that_matches_a_local_module_file_still_attaches`, so a relaxation cannot
   arrive unnoticed. Use `cargo check`/`rg` for the precise Rust caller list (see the capability table
   above).

   The Rust receiver shape is gated, and the gate is a name test, not a type test: `x.m()` becomes an
   edge only when `m` belongs to exactly one symbol in the project *and* `x` can be that symbol's owner
   (`self` inside the same `impl`, or a receiver whose last segment equals/prefixes/suffixes the type
   name after normalising case and underscores). Measured at `a0269cda`: 4,833 receiver sites, 9
   attached edges, all 9 correct; uniqueness alone would have attached 25, of which 13 were correct and
   12 invented -- `e.kind()` onto a test fixture's `FailFs::kind`, `status.code()` onto a helper named
   `code`, `.chain()` onto a function named `chain` (row by row, with the source line each one claims:
   `evals/runs/2026-08-31-schema-v4/receiver-gate-counterfactual.json`). The same query on the current
   tree gives 5,843 sites and 12 attached at `dbc971f7` (12 of 5,212 at `d4637150` -- this number
   moves with the tree; quote it with its commit), all 12 correct across today's `verify-impact`
   runs; re-derive either side with
   `cort-evals recall-exp --venue .` (text-side population) and `cort status` plus
   `SELECT ... WHERE call_form='receiver'` (what got attached) rather than trusting a number that was
   written down on a different day. The gate also refuses true calls whose variable
   carries no trace of its type: `b.problem()` onto `BatchRead::problem` (3 sites), `err.to_json()` onto
   `CortError::to_json`. Every refusal is reported by `--coverage` as an `extracted_but_unresolved` row,
   so a refused edge is visible as a gap and never silent. TypeScript/TSX/JavaScript keep their single
   `call_expression` rule (no form suffix, no gate): their recorded eval labels depend on the existing
   recall, and putting the gate there would move a baseline nobody has measured yet.
9. **`status.unparsed` also counts files with no symbols:** `extract_file` degrades to a single
   FTS-only `unparsed` chunk on timeout, on a non-zero `ast-grep` exit, **and** when the scan returns
   zero records. A file that legitimately declares no functions (e.g. `rust/src/lib.rs`, which is only
   `pub mod` lines) is therefore included in that count. It does not mean the parser failed.
10. **No reading store:** `cort read` and `cort recall` were removed on 2026-10-23 (zero invocations in
   30 days). Existing indexes keep their `reading_notes` tables untouched and nothing reads them;
   dropping them would need a schema bump, which forces a full re-index of every project. `cort memory
   recall` is the project-memory ledger and is a different command.

What landed on the recall line, and what is still open (`unparsed` and the gap boolean, the wording
that has to change with it, trait declarations labelled `call`, the ±2-line tolerance), is recorded in
[`docs/2026-08-31-recall-wip.md`](docs/2026-08-31-recall-wip.md), together with the measured numbers
that killed the alternative (Rust `use`/`mod` import edges).

11. **`impact --coverage` is a recall *screen*, not a completeness proof, and `incomplete` is a warning
   light, not the answer.** It compares the graph with `raw_edges` and with the text of indexed files,
   and reports three layers: mentions that produced no edge, edges dropped during resolution, and blind
   files. **Read the rows**: `true` has exactly two causes and `why` names them -- a row in either of the
   first two layers, or a file this screen never read (`unindexed`, or `scan_skipped` for a file over
   2 MB or unreadable). `false` means only "every file it read produced no gap signal for that seed",
   never "verified none". Known holes, each one measured rather than assumed: a caller in a file the
   indexer does not read at all (`.sh`, `.txt`, config, or anything under `dist/`, `build/`, `target/`,
   `node_modules/`) is invisible to every layer and does not flip the flag either; a re-export chain
   (`export { x as y }`, then called as `y`) is flagged at the barrel line, not at the eventual caller; a
   mention within 2 lines of an extracted call is treated as covered, so nearby prose can be swallowed;
   name-in-string and name-in-comment matching is lexical, so a common word (`get`, `add`, `new`) yields
   candidates that must be triaged, and Rust lifetimes before a name can be labelled `quoted`. A call
   that exists only after **macro expansion** is silent too: no file on disk names the callee, so no
   layer of the screen can fire and `false` means nothing there — that one is inherent to a text
   comparison and is disclosed rather than fixed (`cargo expand`/`cargo check` is the tool for it).
   **`unparsed` is advisory (coverage-v2, 2026-08-31):** a file with no chunks -- barrel, types-only,
   `pub mod`-only `lib.rs` -- has no edges by construction but *is* text-scanned, so its callers arrive as
   rows. It used to flip every seed: two such files in this repo (four in cct) made the boolean true for
   every symbol in the project, which is not a warning light but noise, and noise is what agents ignore
   when the real warning comes. The paths are still listed under `blind_files.unparsed_example`, `why`
   still says `unparsed_files`, and the `lean` output carries the sentence
   `blind unparsed advisory: text-scanned, no edges; does not flip incomplete`.

   **The printed list is capped at 20 rows, and lean says when it cut them (2026-09-01).** `lean`
   printed the length of the capped array as `no_edge=`, so a reader of the format the routing skill
   mandates saw `no_edge=20` over 51 rows and had no way to know. `no_edge=` is now the uncapped
   mention-layer count and a `miss	truncated	shown=N	of=M` row precedes the rows themselves. Rows are
   ordered by cause severity, so a cut always drops the least severe first; `-f json` returns the
   remainder. Pinned by `a_truncated_gap_list_says_how_many_rows_it_dropped` (`rust/tests/render.rs`).

   **`gap_count` is the number the boolean reads (2026-09-01).** The row count behind
   `enumeration_may_be_incomplete` is `mention rows + dropped resolutions`; `gap_count` published
   only the mention half, so every seed carrying a dropped resolution under-reported by that drop's
   size. It now counts both layers, and `mention_gap_count` publishes the mention layer's own
   uncapped figure (the truncation math reads it -- a total that includes drops must not drive the
   truncated claim, or a list nothing was cut from would announce a cut). Pinned by
   `gap_count_is_the_number_the_boolean_reads_not_the_mention_layers_alone` (`rust/tests/coverage.rs`)
   and `dropped_resolutions_do_not_make_the_mention_list_look_truncated` (`rust/tests/render.rs`).

   **L2 sees imports too (2026-09-01).** `extracted_but_unresolved` used to query `rel_type = 'calls'`
   only, so an import the pack extracted and resolution dropped was indistinguishable from one the
   pack never saw. Since import edges never become relationships (limitation #8), every import the
   pack extracted is dropped; the screen now reports the ones that matter as `drop` rows carrying the
   use line -- those whose *file* reaches the seed no other way, which is a dependency wholly absent
   from the graph. An import whose file already reaches the seed through a resolved call is
   suppressed as a duplicate. Leaf matching opens brace imports (`use crate::foo::{a, b};`) with the
   same expander the call-narrowing map uses, so the blind spot 2461d2c8 fixed in `recall-exp` cannot
   recur here. Measured on this repo across all seeds: 49 file-level import drops newly visible, 241
   suppressed as already-reached. Pinned by
   `an_import_the_extractor_saw_but_could_not_resolve_is_a_pack_attested_drop`,
   `an_import_whose_file_already_reaches_the_seed_is_suppressed` and
   `a_brace_import_reports_each_name_the_extractor_could_not_resolve` (`rust/tests/coverage.rs`).

## What is deliberately not built

These stay deferred and must not appear (spec section 8). Nothing below was built in the 2026-08-28 pass:
that pass only fixed recall and payload inside the four verbs that already ship, and re-specified the gate.

- `rewrite` (`cort rewrite` / `ast-grep --rewrite` wiring, dry-run, `--interactive`, `--update-all`)
- `modules` (`cort modules` Louvain Phase-1 greedy community detection)
- `--watch` (file-watcher with `inFlight` serialization)
- `impact --from-diff` (diff-aware blast radius)
- `search` as a first-class verb (`cort search` — use `rg` / `ast-grep run` instead)
- `embeddings` / `cort embed --backfill` (`ALTER TABLE chunks ADD COLUMN embedding BLOB`, BGE, dense search, three-arm RRF)

## Prior art — the two other ways a caller-set question gets answered

Read at the versions named. Both of these move; quote them with their commit, the same rule this
README applies to its own numbers.

**Graphify** ([Graphify-Labs/graphify](https://github.com/Graphify-Labs/graphify), v0.9.53 at
`33362d96`, read 2026-09-04) is the closest thing to this repo that exists. Tree-sitter extraction with
no LLM anywhere in the code path, fully local, roughly 40 languages, a `calls` relation resolved across
files, and `graphify affected` — a reverse traversal over fourteen relations by default (`calls`,
`imports`, `inherits`, `dynamic_import`, …), which is `cort impact` under another name. Two of its
choices are ahead of ours: its import resolution is far more complete than our suffix rule
(`graphify/extractors/resolution.py`, 3,166 lines of tsconfig `paths`, `extends` chains, JSONC, pnpm
workspaces, TS ESM `.js`→`.ts`), and `graphify/scip_ingest.py` ingests SCIP, a compiler-grade edge
source `cort` has no equivalent of. It also reached, independently, the fix schema v4 landed here:
`AffectedHit.via_location` is "the actual call/import/reference SITE in this node's file, not the
node's own definition line" (`graphify/affected.py:40-42`). **Printing the call site is not a
differentiator.**

The divergence is what happens to an edge that does not resolve. `x.m()` is skipped as a class
(`is_member_call`, `graphify/symbol_resolution.py:265` and `:336`), and a bare name whose candidates do
not collapse to exactly one is skipped as well (`:352`) — both by a bare `continue` that records
nothing. Its three confidence tiers (`EXTRACTED` 1.0, `INFERRED` 0.85, `AMBIGUOUS` 0.2,
`graphify/export.py:177`) grade the edges it printed; nothing grades the ones it dropped. Graphify does
make a completeness statement, but at the **rendering** layer — `_subgraph_to_text` refuses to truncate
edges and prints `Complete answer over budget` rather than cutting silently
(`graphify/serve.py:1111-1127`) — which answers *did the answer fit*, not *did the graph ever hold the
edge*. `cort` puts its statement at the **resolution** layer instead: a call the extractor saw but
resolution could not place stays unresolved and visible on purpose (`rust/src/graph.rs:191-194`) and
surfaces as the `extracted_but_unresolved` row of `impact --coverage`. Our receiver gap is the same
gap. The difference is that ours is a row you can read and count.

The second divergence is routing, and it decides whether any of the rest is ever used. Graphify's hooks
are git hooks (`post-commit`/`post-checkout`, `graphify/hooks.py`) that rebuild the graph — the job
`cort hook-refresh` does on `PostToolUse`. Nothing intercepts the agent's search. Routing is prose
injected into `CLAUDE.md`/`AGENTS.md`/`GEMINI.md` (`graphify/always_on/`), escalating to "This applies
to YOU and to every subagent you spawn … Do not skip graphify because files are 'already known'"
(`graphify/install.py:1115`). That is the arm measured here at 409 searches and zero `cort` calls in
skill-bearing sessions, and it is why the routing rule lived in `rust/src/hook.rs` on `PreToolUse`
until 2026-10-25, when the hook became a thin trigger and the rule was removed.

Its numbers are not comparable to the ones above and should not be set beside them. Graphify's own
`BENCHMARKS.md` reports the code-intelligence result as ERPNext (~1M LOC), **n=6** graded questions,
key-fact coverage 70.8% → 82.0%, at **~140K tokens per query** — an accuracy claim, not a token claim.
The widely quoted "71.5x fewer tokens" is a worked example over a 52-file corpus mixing code, papers and
images, with no published methodology; it is the same shape as this README's deterministic-probe column
(14.8x / 67x / 62x), not as its end-to-end 992-token, 10-of-10 cell. Graphify's headline suite is
conversational memory (LOCOMO, LongMemEval-S), where the code graph is one input among several.

**LSP bridges** — `agent-lsp`, `mcpls`, `lsp-mcp-server`, `karellen-lsp-mcp` and the rest of that family
expose `callHierarchy/incomingCalls` as an MCP tool. They beat `cort` on soundness outright: a language
server resolves receivers and generics that a name-resolved graph can only gate. What they cannot do is
the third clause — `incomingCalls` returns a list with no field saying whether the list is whole, and a
server that failed to index a file returns fewer results rather than an admission. They also need a
working build, which is the condition under which `cargo check` is the better answer anyway; see `What
each language actually gets` above, which already routes Rust caller precision to the compiler.

**What this leaves.** Cheapness has several credible implementations and Graphify is one of them.
Per-edge checkability has two — ours, and any LSP that returns a location. Nothing read so far states
whether an enumeration is complete. That is the clause `impact --coverage` exists for, and the only one
of the three where being first still means anything.

## Archival access to V6

Cortex V6 (AST chunking, embeddings, Turso, relationship graph, `cortex` CLI) is archived at tag `v6-final`:

```bash
git show v6-final:docs/2026-08-25-audit-and-repositioning.md
git show v6-final:CLAUDE.md
git show v6-final:cli/src/index.ts
git show v6-final:README.md
```

Any path can be inspected via `git show v6-final:<path>` without checking out the tag.

## How the skill is used

The `cort` skill teaches agents to recall project decisions at the start of work and before asserting project facts, record corrections and changed decisions with source lines, and inspect `cort impact --coverage` rows before renaming or deleting symbols. See `skills/cort/SKILL.md` (also installed to `~/.claude/skills/cort/`).

## The PreToolUse hook — the retrospective half of the routing

**Current behavior (`rust/src/main.rs`):** the hook is a thin trigger. Cort does
not judge the tool call: a payload it cannot parse, or one with no (or a null)
`tool_input`, is recorded as `no_payload` and kicks nothing; every other payload is recorded as
`fired` with the harness, model, project and tool name, and calls `collect::kick` — which decides
whether a collection run is due and, if so, starts `cort measure collect|health --background` in
the background. A configured external gate can deny a `Bash` call by exiting 75; otherwise
stdout stays `{}`. The hook exits 0. Claude Code, Codex and Kimi honoured the deny in a live run on 2026-10-29. `CORT_SUGGEST` no longer exists;
nothing reads it. The collection subcommands ship with the event-driven-collection plan, not with
this trigger. Between 2026-09-27 and 2026-10-25 the hook ran the routing rule, recorded its verdict
and stayed silent by default; before 2026-09-27 the verdict was delivered. Both are history, and
the measurements below are dated to them.

The skill above is **prospective**: it asks the model to recognise "I am about to rename this
symbol" *before* running the search that would tell it what it is about to do. Measured over the
sessions that carried it, that never fired — 409 searches, zero `cort` calls. The hook was the
same rule in the **retrospective** shape: given the `grep`/`rg` the agent actually just ran, decide
whether `cort impact` answers it better. That rule and its delivery were removed on 2026-10-25;
what is left is the demand instrument — a fire is a fact about how often an agent reaches for a
matched tool.

It runs as a `PreToolUse` hook matched to `Bash` (`Bash|Grep` on Kimi), reads the harness payload
on stdin, and records one row. Cort stays silent unless a configured external gate denies
a `Bash` call. The matcher decides which tool calls become fires,
not whether a search deserves an answer. `cort hook-suggest` is not a verb to type.

**Earlier delivery rationale.** When enabled, the hook was the delivery mechanism; the number it delivered
is the [`cort impact` cost result](#re-analysis-2026-08-28-the-gate-was-measured-on-the-wrong-case):
992 tokens and one tool call against a baseline arm's 7,642 tokens and four, at 10/10 vs 4/10
correct on the same tasks. Read that section's caveats along with the number — it is a floor on
what a caller-set question is worth in this harness, not a controlled `cort` vs `rg` comparison, and
the demand-side numbers a few paragraphs below it say plainly that this shape of question is rare in
daily use. The later uptake measurements led first to the silent default (2026-09-27) and then to
removal (2026-10-25).

**Four harnesses, one trigger.** Claude Code, Codex and Kimi each get their own wired entry — JSON
in `~/.claude/settings.json`, nested TOML in `~/.codex/config.toml`, flat `[[hooks]]` TOML in
`~/.kimi-code/config.toml`, all installed in the same run (see [Install](#install)). Grok reads
Claude Code's `settings.json` for compatibility and fires the same entry with no wiring of its own;
`harness_of` (`rust/src/main.rs`) tells them apart from the harness's own `transcript_path` rather
than trusting a flag, because a flag stays right only as long as one settings file serves one
harness. While the hook still spoke, Codex never received `suppressOutput` in its JSON reply — the
field is legal by Codex's own schema but makes it discard the whole response if present
(`docs/2026-09-02-hook-wiring-correction.md` §12) — while Claude Code and Grok got it, to keep the
raw JSON out of the transcript view. That rule went with the reply body: absent a configured gate deny, the trigger returns `{}`.

**Not every harness searched through a shell.** Kimi's search surface was its structured `Grep`
tool: 1,078 structured searches against 3,417 shell ones across the whole local corpus, and on that
harness specifically the split ran the other way from Claude Code's. So the old rule was reached by
two parsers and only one verdict — `search_from_shell` and `search_from_grep_fields` both built a
`Search`, and `judge` decided. That the split was drawn in the right place was measured rather than
asserted: replayed over 4,495 real searches, the same `judge` fired on 4.71% of shell searches and
4.36% of structured ones. Parsing was per-harness by necessity; a second copy of the *decision*
would have left `cort-evals hook-probe`'s calibration describing something other than what shipped.
Both parsers, the verdict, the calibration probe (2026-10-24) and the judge (2026-10-25) are gone.

**Kimi's earlier enabled behavior.** Its `PreToolUse` kept only results whose `action` is `block`
and discarded every allow-shaped one before the model saw it (every other hook event drops its
result outright), so `additionalContext` there reached nobody. The contract was therefore
deliberately different on that harness and only on it: deny once per symbol per session, carrying
the same sentence as the reason, and yield on every later attempt — which turned a false positive's
cost from "the search was blocked" into "one extra turn", what a suggestion already cost everywhere
else. Measured live: the deny landed, the agent re-issued the identical search and it ran, and the
gate recorded exactly one fire (§16). What was never established is whether the deny changed what
the agent did — two runs, one of which took up `cort impact` and one of which re-ran the grep and
reasoned from it. The deny was removed with the suggestion on 2026-10-25, and the thin trigger
writes a row and returns `{}`, so Kimi's block-shaped-only rule costs it nothing.

**Codex wiring is two steps, and only one of them is ours.** Codex will not run a hook it has not
been shown. A wired entry sits in `config.toml` and fires nothing until it is reviewed once in an
interactive `codex` session, which persists `[hooks.state."<config>:pre_tool_use:<group>:<hook>"]`
with a `trusted_hash` beside our entry; `codex exec --dangerously-bypass-hook-trust` is the flag
that skips the gate, and a run carrying it proves the shape works without proving the hook is live.
So `install.sh` says the review is needed at the moment it writes or rewrites the command — trust is
bound to that exact string, so moving the binary always invalidates it — and `--check` reports
`wired, NOT TRUSTED` instead of `wired` until it has happened. What `install.sh` deliberately does
not do is compute that hash itself: stamping "reviewed" on behalf of the thing being installed is
the one thing the gate exists to prevent (`docs/2026-09-02-hook-wiring-correction.md` §14).


**The second hook: telling the agent the index is behind was worth almost nothing, so it stopped
telling and started fixing.** A `PostToolUse` hook on the edit tools runs `cort index --incremental`.
The suggestion hook could already detect a stale index and all it could do was say so — measured on
this machine, 19 `cort index` runs against 2,700+ hook fires in 90 days, and in the one live run
where a model read the warning it re-ran its grep instead. Worse, the staleness it reported compared
git heads, so the window in which a file is edited and not yet committed — most of the time anyone
is working — read as fresh while the answers were already wrong. `--incremental` tracks file
content, so it closes that window: 23–37ms when nothing changed, ~206ms after one edited file
(~0.33s wall either way), against a 5-second budget, and after the tool call rather than before it.
It refuses three things on purpose: it never creates an index where none existed, it gives up rather
than wait for a busy database, and it is silent and exits 0 whatever happens — a `PostToolUse` hook
reporting failure would put an error in front of you for a cache you did not ask about.

**It repairs the edited file's project, not the shell's (2026-09-05).** It used to resolve the
project from the working directory, so an agent that ran `cd rust && cargo test` — this repository's
own workflow — took every later edit's repair with it: 79 of 315 refreshes over four hours were a
silent `no_index`, and the index then sat two lines behind a source file while `cort status` reported
`index_is_stale: false`, `changed_files: []` and a `git_head` equal to `HEAD`. All three were true
statements about a wrong index. The path now comes from `tool_input.file_path`, which was
**intercepted rather than assumed** (`docs/2026-09-05-posttooluse-payloads.md`; `Bash` sends none, and
Codex, Kimi, `MultiEdit` and `NotebookEdit` were never captured, so all of those fall back to the
`cwd` the payload itself asserts). Resolution walks up to the nearest ancestor with a **`projects`
row** — a database file alone is not an index, and stopping at one would have let `full_index` insert
the row, the repair hook creating an index nobody asked for. A candidate database that will not
answer stops the walk instead of being read as "nothing here", because continuing outward would
repair a project the agent never edited. Measured after: for a payload that names a file the outcome no longer
depends on the working directory at all, and for one that does not — `Bash`, and every shape still
uncaptured — the payload's own `cwd` is still the whole answer; a relative path is resolved against
that same asserted `cwd` before the inherited one. See `docs/2026-09-05-hook-refresh-follows-the-file.md`, including the 36 refusals
this did **not** fix.

That "tracks file content" was true of the files git named and of no others, which until 2026-09-03
left the opposite window wide open: after a `git pull` the tree is clean against the new head, so
`git diff HEAD` is empty, so nothing was re-extracted — and the run stamped the new head on anyway,
erasing the very mismatch the suggestion hook compared. The candidate set is now diffed against the
head the index was built from as well, and a candidate set git will not narrow honestly widens to
every file rather than quietly to none (`docs/2026-09-03-installer-dedup-and-attribution.md` §9).

**`./install.sh --check` also says which indexes are behind.** `cort projects` now carries `stale`
and `exists` per project — it is the only thing that holds both the head a row was built at and the
head its tree is on now — and `null`, never `false`, when the two cannot be compared. The check
lists the stale ones and the ones whose directory is gone. A second `indexes:` line answers the
axis `stale` cannot see: whether each index was built by the schema and extractor this binary uses
(`cort projects --verdict`). Neither axis fails the check. A stale index still answers and discloses
`stale=true` while it does, and the refresh hook closes that gap from the next edit onward. A
drifted index still answers too; this install ships no repair for it, and failing the check would
name an action that does not exist.
**When it fired (until 2026-10-25).** The first pipeline segment had to be `rg`, `grep` or
`egrep`; the pattern had to resolve to a single symbol; and the search had to look like a
caller-set question. It stayed silent on: any `-A`/`-B`/`-C` context flag (surrounding lines are
not `impact`'s question; recorded as `context_lines_requested`), searches
into logs, transcripts, `node_modules`, `.claude`/`.codex` and other non-source paths, searches
naming only file extensions the rule pack does not index, and searches confined to concrete
files. The rejections carried as much weight as the fires: a hook that also fires on ordinary
orientation greps trains the agent to ignore it, which is exactly how the over-broad prose in the
skill failed. Calibrated by hand-adjudicating every fire over 192 real searches from 13 sessions
— four rounds took it from 31 fires to 10, six of them genuine (`rust/src/hook.rs` at `ea0acd25`,
where it stayed until the rule was removed on 2026-10-25).

**One rule, two callers (until 2026-10-25).** The rule lived in the product crate; `cort-evals
hook-probe` replayed that same function over transcripts to measure it (the probe was removed on
2026-10-24, the rule the next day). A second copy in the eval harness would have let the measured
rule and the installed rule drift apart.

**It could not claim freshness it did not check.** The gate was `indexed: true`, not "a db file
exists" — opening a project creates the schema, so a zero-chunk database once passed a
file-exists test and let the hook announce an index on a tree where `impact` could only answer
`no_seed_resolved`. When the index was real but built on an older commit, the injected text said
so and told you to re-run `cort index`.

**It asked about the symbol, not just the project (2026-09-05).** Until that change the gate
answered "can `cort` answer anything here" while the agent needed "can it answer *this*". Measured
over the 110 fires that landed in projects which do have an index, by running the suggested command
in each: **74 (67%) returned `seeds=0 dependents=0`** — a constant, a dependency type, a struct
field or a domain word. An empty answer is worse than silence, because it teaches the agent the
hook is noise.

The predicate then asked the index directly, and fired when it held **a seed or a raw edge naming
the symbol**. The second half was not an afterthought: `reindex_one_file` drops a changed file's
chunks and the `PostToolUse` hook re-indexes on every edit, so a just-deleted symbol has no seed —
and "verify this deletion is complete" is the exact task the goal sentence names. `raw_edges`
outlives the `chunks` row it pointed at (schema F-01), so the surviving caller's edge is what kept
that search firing. Gating on a seed alone would have silenced the single case worth the most.

Measured on the same 110 fires: 36 had a seed, 14 had only a raw edge, 60 had neither. Firing on
seed-or-edge cut empty answers from **74 to 14** and left the deletion case untouched. Live on this
machine after deployment: `tide(`, `HOOK_TARGETS` and `owner` were silent; `compose_symbol_name(`,
`CallForm` and `evidence_in(` still got their suggestion.

Two costs, both stated rather than buried. The lookup ran **only after every shape check passed** —
about one search in twenty — because the `raw_edges` half is a scan of the project's raw edges
(~2.95ms over 15,850 rows here), and the hook's whole budget was 5s with `git rev-parse` already
allowed 400ms of it. And the deletion case still *fired* while `impact` still answered `seeds=0`
there: that change declined to make it worse, it did not fix it. Fixing it needs a tombstone
capability (`docs/2026-09-04-hook-precision-and-the-seed-gate.md` §10 exit B).

**What it records.** Each fire appends one `hook-suggest` row to the same local `usage.db`
described above. Its `args_summary` is `v: 6` and always carries `hook` — `fired`, or
`no_payload` when stdin was not a payload this hook could read — and `harness` (which program ran:
`claude-code`, `codex`, `kimi-code`, `grok`, or `unspecified` when neither the payload nor the flag
says). A `fired` row adds `model` when the payload names one; `harness_declared`, only when the
installer's `--harness` flag and the payload's own `transcript_path` disagree; `tool`, the
harness's own `tool_name` when it is identifier-shaped (1–64 bytes of `[A-Za-z0-9_.:-]`) and
`unrecognised` otherwise; `gate`, the handoff result; `gate_ms` when spawned; and
`collect`, the label `collect::kick` returned for that fire. It also
sets the row's `project_id` column to the canonicalised directory the hook ran in, hashed the same
way `cort index` takes it. Field names are vocabulary; payload content never enters the row, which
`payload_content_never_enters_the_hook_row` (`rust/tests/cli.rs`) holds.

Rows written by the judging hook carry `hit`, `hit_stale`, `no_index`, `no_shape` or `no_evidence`
(the hinted, yielded and stood-down forms are in `rust/src/hook.rs`'s
`LEGACY_SUGGEST_OUTCOMES`), and a `no_shape` row also carries a `decline` tag. `no_index` and
`no_evidence` were different silences and the split was the point: `no_shape` is "not a caller-set
question", `no_index` a **missed opportunity** (index the project and the hook would help), and
`no_evidence` a **correct refusal** (the project is indexed and holds nothing about this symbol).
Measured in the hour after the judging hook's deployment on this machine: 60 `no_shape`,
5 `no_evidence`, 4 `hit`. Rows written before outcome
recording existed read as `legacy_unsplit` and are attributable to neither side. `cort usage`'s
`hook_census` still buckets every one of them — both current outcomes, the legacy set, and
`no_shape/<decline>` — so history never surfaces as `unknown/`.

**Two funnels, and the product number excluded the product tree.** The 90-day transcript mining
(2026-09-08) found the funnel split three ways and only the third layer was uptake: 9,670 hook
runs — most correctly silent (`not_a_search_tool`: `ls`, `git`, `cargo`) — reached **13**
`cort impact` suggestions as Claude Code injections, of which **12 were cort auditing its own
tree**; agents ran the suggested same-symbol `impact` **2** times, one of which was a hook
self-test. That is why the removed `adopt-mine` report's `--exclude` existed and was not a silent
default: the tree being developed had to be dropped explicitly, and the report echoed what it
dropped. The exclude matched the transcript **directory name**
(`-home-yanggf-a-cortexyoung`), not the repo's short name — a bare `cortexyoung` matched nothing
and `excluded_sessions: 0` in the output was how you caught it. The invocation was
`cort-evals adopt-mine --since <iso> --exclude -home-yanggf-a-cortexyoung`; the command was
removed with `hook-probe` on 2026-10-24.

On the 2026-09-01→09-08 window that product-only verdict was **1 injection, 0 adoptions**
(full snapshot including the excluded tree: `evals/runs/2026-09-09-adopt-baseline/`). Three
changes landed 2026-09-09 to move it, each tied to a mined cause: the two highest-search
unindexed projects were indexed (`GalaxyWarHero`, `hesocial` — the `no_index` hole); the
stale clause became one copy-pasteable chained command instead of an essay (stale suggestions
were ignored 6/6); the copy led with the verb condition so definition lookups could dismiss in
one glance (5/11 ignores).

**`adopt-mine` v3 joined demand and real follow-through, including dogfood.** It joined each
injection to the nearest genuine user instruction in that session. `ask` / `task` reused the
`demand` screen's lexical classes. Each injection carried a scrubbed excerpt of its instruction
when it had user-owned words, including `other` cases, so needs the vocabulary missed could still
be found; `no_own_words` marked pasted or bare prompts, and matched needles appeared for ask/task
hits. It also counted editor actions in the existing five-action window. The
`task_with_editor_action_candidates` and `ask_with_editor_action_candidates` values were the leads
to inspect: they said a caller-set-shaped user task and an edit occurred near an injection, not
that the hook caused or improved the edit. Same-symbol `impact` adoption stayed a separate,
stricter signal. That moved the review from a flat adoption ratio to **need → injection → impact →
nearby work**, with the row-level evidence to reject false positives. The `demand` screen survives
as `cort-evals demand`; the adoption report did not.

Keeping self-use visible was part of that review: the report ran once with no `--exclude` so every
project, cortexyoung included, appeared and its `by_project` rows could be read as dogfood, and a
second time with the cortexyoung transcript directory excluded to measure external use. The two
populations were never merged. The prompt classifier was a screen, not a verdict; the included
excerpts were checked before a candidate was treated as a real caller-set need. Triggering
commands were path-scrubbed before they entered the report.

The same mining fixed the mirror mistake on the other side: `impact ok=423` in the usage log is
**not** hook uptake either — 388 of those rows are one day's eval/probe traffic. Counts without
their funnel layer measure nothing.

**Turning it off.** `./install.sh --no-hook` skips every entry; `./install.sh --uninstall` unwires
them all and hands each file back exactly as it was found; `./install.sh --check` prints one line
per entry — `claude-code/pre:`, `codex/pre:`, `kimi-code/pre:` for the trigger and
`claude-code/post:`, `codex/post:`, `kimi-code/post:` for the index refresh — the Codex lines
reading `(wired, NOT TRUSTED — start codex once and review the hook)` while Codex has not been
shown that entry, or naming what is wrong with each independently.
Six lines rather than one because a file can carry one of ours and not the other. Those lines exist
because the wiring silently went down on this repo's own machine more than once, nothing said so,
and Codex's TOML entry was left deliberately hand-wired (not deployed by `install.sh`) for a full day
before this document's §13 closed that gap — after which §14 found the deployed entry still inert,
because `wired` had been answering a question one step short of the one that matters. See
`docs/2026-09-02-hook-wiring-correction.md`.

## CI triage

A red `ci` run does not wait for a person to notice it: `.github/workflows/ci-triage.yml` runs
after every completed `ci` run (and on demand, `workflow_dispatch`, dry by default, from the
default branch only) and hands the run to `cort-evals ci-triage` (`evals/src/ci_triage.rs`). The
rule above the rest: **a red run ends in a rerun, a report or a red triage job; it is ignored
only when a person's or a concurrency group's cancel is positively recognised.**

First the run is verified (`gh api repos/REPO/actions/runs/ID`): workflow path
`.github/workflows/ci.yml` (`--workflow` overrides), event `push`, head repository equal to
`--repo`, status `completed`, not successful. Anything else exits 2 and reads no log, reruns and
posts nothing. Then the decision is read **from the run's jobs, never from the run-level
conclusion** — a measured run whose macOS jobs were never picked up by a runner reads `failure`
at the run level while those jobs are `cancelled` with 0 steps and the others `success`:

- **Rerun** (`gh run rerun --failed`, the attempt re-read immediately before, nothing done if it
  moved): every cancelled job has an annotation containing "not acquired by" and "runner" (the
  measured jobs say "The job was not acquired by Runner of type hosted even after multiple
  attempts" beside a capacity notice), on attempt 1 or 2, no model asked; or a job failed and
  `ilogpipe` answered `RETRYABLE`, on attempt 1 only, with a short board note naming the failing
  tests so a flaky test that passes the second time is still seen. A failed rerun is reported
  with that fact and exits 1.
- **Report**: one AI-Board post (`To:` line, `cort CI red: <branch> <sha8>, <verdict or cause>`,
  the failed/cancelled job names, up to five failing test or error lines — test names first, no
  duplicates, never a passing test — and the run url). This is the answer for every
  non-`RETRYABLE` verdict including `OK`, every ilogpipe failure mode, a failed-log fetch, a
  cancel nobody recognised (`cancelled, cause unknown`), data that cannot explain the red run
  (`run state undetermined`: no jobs, a job without id/name/conclusion, an unknown conclusion)
  and an attempt that is unreadable or past its limit. A run `gh` cannot read posts that and
  exits 1.
- **Ignore**: every cancelled job has an annotation that is the concurrency wording ("Canceling
  since a higher priority waiting request") or "canceled by @<login>" with a real login, and
  nothing failed. Any other wording, "canceled by the runner" included, is reported.

`ci.yml` stays unchanged and its result is never altered — triage can rerun a run or report it,
never turn red into green. The model behind `ilogpipe` (m4m from the private
`yanggf8/ccr-config` checkout, `M4M_TABLE` pointing at its `m4m.toml`) is an external endpoint,
and it **never receives log text**: its input is a summary of at most 2048 bytes in fixed
wording — the attempt, counts of succeeded/failed/cancelled jobs, per failed job its platform
and failed step (from the run's step conclusions), and counts from the failed log by category
(failed tests, panics, compile errors, lint errors, format differences, timeouts, network
errors, out of disk, killed or out of memory, runner lost; zeros stated). No test name, path,
message, branch or title leaves the job through it; the JSON report records the text as
`model_input`. The board post (an AI-Board message, not the model) still names the failing
tests and error lines. Everything from GitHub, the log or a child that
reaches a post, the summary or stdout is one line (control characters and Unicode line
separators to spaces, `@` before a word character defanged, log excerpts inside backticks);
child stderr is never quoted.

Three secrets, each reaching only what needs it: `CCR_CONFIG_DEPLOY_KEY` (read-only deploy key
for the ccr-config checkout), `OPENROUTER_API_KEY` (the model endpoint) and `AI_BOARD_KEY`. Every
child starts from a cleared environment plus `PATH` and `HOME`: `gh` gets `GH_TOKEN`, `ilogpipe`
gets `OPENROUTER_API_KEY` and `M4M_TABLE`, and the board client gets a private temporary `HOME`
holding `.secrets` (mode 600) that the Rust code builds from `AI_BOARD_KEY` for that one post
and removes afterwards. A missing secret, a failed checkout or a failed build degrades the run —
the deterministic rerun still works, the step summary says what was unavailable, and the job
ends red rather than looking like a pass. The triaged code itself never runs where the secrets
are: the job checks out the default branch, never the triggering commit, and writers of the
default branch are trusted.

## Upstream credits

- [`ast-grep`](https://github.com/ast-grep/ast-grep) v0.45.3 — MIT, installed from GitHub Releases `app-<target>.zip` (repo-maintained SHA-256) or `cargo install ast-grep --version 0.45.3 --locked`.

- [`ripgrep`](https://github.com/BurntSushi/ripgrep) — MIT OR Unlicense, not installed by this repo; expected on the host.

## License

MIT — see [LICENSE](LICENSE). Third-party notices in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
