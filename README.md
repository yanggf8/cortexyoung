# cortexyoung — cort: agent and project memory, and agent measurement

**Positioning (2026-10-24).** `cort` serves coding agents — Claude Code first, Codex and Kimi on the
same hooks — with two things, in this order:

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
   from the agents' own transcripts, alongside per-command usage. cort collects and
   analyses this itself, into its own Turso database; cort's hooks kick background collection
   ([design](docs/superpowers/specs/2026-10-24-event-driven-collection-design.md)).
   ClaudeCat no longer collects anything.
   `cort measure report` includes a gate section with hook handoff counts and latency by host and harness, a recall section with SessionStart recall outcomes, the network phase each failed read stalled in, and successful-read phase timings by host and harness, and a questions section with `cort question` verb and add-outcome counts and SessionStart questions-open, shown and dropped counts by host and harness.
The local code index and its caller-set command, `cort impact`, were removed on 2026-12-30: 49 calls in
30 days on six machines, 37 without a full answer, and agents did not ask for it on their own (issue
[#50](https://github.com/yanggf8/cortexyoung/issues/50)). For those questions use `rg`, `ast-grep run`
or the compiler. The measurements behind it stay in the dated files under `docs/` and `evals/runs/`.

### What cort owns, and what belongs to ClaudeCat

| Concern | Owner | How |
|---|---|---|
| Agent and project memory: the reviewed shared ledger and its CLI | cort | `cort memory`. The only owner; ClaudeCat may call cort, never keep a second ledger. |
| Measurement of how agents work: collection and analysis | cort | `cort measure`, kicked from cort's own hooks into cort's own Turso database. ClaudeCat collects nothing; `claudecat telemetry sync` and its daily `CORT-AUDIT.md` audit are retired. |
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

The repository is pure Rust: the product crate lives in [`rust/`](rust/), the dev-only agent-eval
harness in [`evals/`](evals/), and no JavaScript, TypeScript or Python exists as executable code. Bash
appears only in `install.sh` and `tests/install-smoke.sh`, where the platform requires a shell.

Main commands (`cort --help` lists them all):

- `cort memory <record|resolve|recall|status|check|configure|import-config>` — reviewed project facts in a shared Turso ledger, owned by cort; see [Project memory](docs/memory.md)
- `cort question <add|list|answer|close>` — a per-repo bag of questions for the human, in the same ledger database; see [Questions](docs/memory.md#questions-for-the-human)
- `cort afk <on|off|status>` — whether the supervisor is away: one fleet-wide record (not per project) in the same ledger database; `on`/`off` need `--quote` with the supervisor's own words. `present` only means nobody recorded AFK — the supervisor may have forgotten `cort afk on`, and no agent infers it; `cort afk --help` lists each verb
- `cort usage [days]` — local per-machine usage stats (best-effort; 1–90 days, default 30)
- `cort measure <configure|record|collect|status|report|show|cron>` — agent measurement in its own Turso database; see [Local usage recording](#local-usage-recording-offline-hook-separate-tursodb-upload)

`struct`, `context`, `read` and `recall` were removed on 2026-10-23, and `impact`, `index`, `delete`,
`projects` and `status` on 2026-12-30; each now answers `unknown_command`. `cort memory recall` and
`cort memory status` are different commands and are unaffected.

`-f lean` gives a compact agent-oriented format; agents should pass it.

The same flag governs failures, on every command that takes a format: requested lean, a refused
call prints exactly one `error: <code> ...` line on **stderr**, nothing at all on stdout, and
exits 1 — so a piped lean consumer (`| tail -1`, `grep`) never mistakes a failure for output. In
the default json format errors stay a pretty JSON envelope on stdout with exit 1, followed by the same
line on stderr, so `2>&1 | tail -1` shows the refusal and not a closing brace.

Agent guidance is in `skills/cort/SKILL.md`: recall and record source-backed project memory, hand work over, and file questions and reminders.

## Token cost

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

Every invocation appends one local row to `usage.db` (see the `Local usage recording` section below).
`cort-evals memory-uptake` scans SessionStart memory exposures and reports mechanical candidates as designed in [memory uptake](docs/superpowers/specs/2026-10-27-memory-uptake-design.md). With `--private DIR --sample N --seed S` it also writes owner-only numbered-turn packets and the committed reviewer prompt; `--private DIR --judged FILE` validates a reviewer's quotes against those packets, reports reasons by basis and stratum, and holds `findings_publishable` false until a human has answered all ten rows of `audit.jsonl`.

## Local usage recording (offline hook, separate TursoDB upload)

Every cort command appends one row to a **central, local** SQLite database at
`$CORT_CACHE_DIR/usage.db` (default `~/.cache/cortex-ng/usage.db`). Local usage recording
contains no network work. Explicit `cort memory` commands read or write
reviewed facts in the shared Turso database, and Claude Code's SessionStart hook reads it.
Cross-machine upload of usage rows is `cort measure`'s job alone,
kicked in the background from cort's own hooks; hooks do not wait for it. ClaudeCat
collects nothing.
Schema-v2 rows carry their own hashed `machine_id` and source. Pre-v2 rows retain
`legacy_unknown` per-row attribution; their database-wide stamp is only a historical hint.

What is recorded per invocation: command name, status (ok/error) and error code only, the
project id, allowlisted arguments, the exact rendered output size (`bytes_out`), and `saved_bytes` — raw body bytes the caller did not
pull into its context, counted on exactly two paths: a receipt cache hit (the body the receipt
omitted) and a ranged `read` (the file bytes outside the requested range, measured against the
file on disk — issue #4; one nonzero row in the first quarter's log was the whole column
before this second formula landed). Until 2026-10-25 a `no_shape` silence also recorded a shape
fingerprint — the tool name plus the payload's top-level key *names* — so the 83% of hook runs
that declined on shape could be ordered by demand (issue #3); key names are harness vocabulary,
never payload content. Both `saved_bytes` paths, the content modes and `source` belonged to `read`,
removed on 2026-10-23, and `index_stale` to the code index, removed on 2026-12-30: no new row carries
them, and the columns and report fields stay so the older rows inside the 90-day window still read the
way they were written. The `index_health_log` table stays for the same reason: nothing writes it any
more, and rows a machine logged before the removal are still uploaded.

Hook rows carry no payload content. The one exception that ever existed was a hook suggestion
that actually reached the agent: a v≤5 row stored the final user-authored prompt as an excerpt
(up to 240 characters), beside the hook outcome, scrubbed of absolute paths, URLs, common
credential prefixes and the local account name. The suggestion was removed on 2026-10-25, and the
thin trigger that replaced it writes identifiers only — harness, model, the harness's own tool
name and the project id (see [the hook section](#the-pretooluse-and-posttooluse-hooks)).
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
./install.sh              # cort v0.1.0 + skill to ~/.claude/skills/cort/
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
`--keep-mine` and `--ack NAME` are forwarded to it (and are an error,
exit 2, on a fresh install). `./install.sh --force` really reinstalls over it.

**What it does:**

- Builds `cort` from `rust/` with `cargo build --release --locked` on **every** run and installs the binary to `~/.local/share/cortexyoung/cort`, shimming `~/.cargo/bin/cort` or `~/.local/bin/cort`. It provisions no `ast-grep` (removed 2026-12-30).
- Deploys `skills/cort/SKILL.md` to **both** agent homes — `~/.claude/skills/cort/SKILL.md` and `~/.codex/skills/cort/SKILL.md` (honouring `CODEX_HOME`) — **byte-for-byte the repo file**. The installer writes nothing inside the document: the frontmatter block holds keys only (`name`, `description`, and nothing of ours), both loaders anchor that fence to line 1, and `rust/tests/skill_format.rs` fails the build if a source stops parsing. Ownership lives in `.cortexyoung-managed` beside the skill, which records the SHA-256 of the bytes we deployed — so a hand-edit of a deployed `SKILL.md` reads as someone else's file and is refused, not silently overwritten. Edit `skills/<name>/SKILL.md` in this repo instead; one source feeds both homes. Preflights collisions before mutating: skips if hash-equal, replaces what it owns, refuses what it does not (use `--force` to backup and replace). An old `ast-grep` skill is removed only when its stamp matches its current bytes; edited or unstamped copies remain with a notice. Uninstall removes owned skill documents and stamps.
- Wires **two** hooks into `~/.claude/settings.json`, `~/.codex/config.toml` and `~/.kimi-code/config.toml` in the **same run** as the skill (skip all of them with `--no-hook`): a `PreToolUse` trigger that records one row per fire in local `usage.db` and kicks collection, and a `PostToolUse` edit hook that records the fire, classifies private-memory saves, and kicks the note upload and collection. Both exit 0; only a configured external gate exiting 75 can make `PreToolUse` deny a call. `cort hook-install --all` resolves all six entries from its own table (`install.sh` names no path, dialect or subcommand), and the single-entry form takes an explicit `--format` and `--event` — JSON via `rust/src/settings.rs`, Codex's nested TOML via `rust/src/settings_toml.rs`, Kimi's flat `[[hooks]]` TOML via `rust/src/settings_kimi.rs` — never `jq`: every one of them preserves the hooks you already have, rewrites our own entry when the binary moves instead of adding a second, collapses duplicates down to one, refuses outright to overwrite a settings file it could not parse, and gives an install-then-uninstall cycle back byte for byte. (The format used to be read off the file extension. Two of these three files are called `config.toml`, so each caller now names its own.) Grok reads the same `settings.json` as Claude Code and needs no entry of its own. See [the hook section](#the-pretooluse-and-posttooluse-hooks) for the current runtime behavior.
- Adds a single bounded idempotent `PATH` block to your shell profile (`.bashrc`/`.zshrc`/`.profile`) so `cort` is on `PATH`; removed on `--uninstall`.
- Records ownership in `~/.local/share/cortexyoung/manifest` (v2 `key:value` lines) — uninstall only removes what it installed, never a pre-existing binary.

**Requirements:** `sha256sum`/`shasum`; `curl` only for `--with-rustup`. Rust (cargo) — cort is the Rust binary; `--with-rustup` bootstraps rustup if cargo is missing.

## Update

```bash
git pull --no-rebase
cargo build --release --locked --manifest-path rust/Cargo.toml
./rust/target/release/cort_upgrade --check   # diagnose: no locks, no writes, no repair; same exit taxonomy
./rust/target/release/cort_upgrade           # stage -> drain -> activate -> repair -> verdict -> prune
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
ones with a 30s deadline; **activate** the payload only (no skills, no hooks —
upgrade policy is never pre-empted by the installer); **rewire** hooks
(judge → repair → re-run status → re-judge; a repair is reported as landed
only after the re-check says so) and skills (only ones the installer owns —
an unstamped divergence is `install.sh --force`'s decision, `--keep-mine`
defers yours as `deferred-by-user`); then the **verdict**; and only when that verdict is Ok, **prune** the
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
component not `--ack`ed (unreadable never passes), **2** fatal — locks unobtainable or staging failed, the only two
"cannot proceed safely" states. Flags: `--check` (diagnose only),
`--ack <name>` (accept one drifted component; persisted beside the lock
files, so it survives to the next run), `--keep-mine`. The first upgrade under the locking prints a
one-time `partial_drain_first_upgrade` note — the 30s drain cannot prove
exclusion of workers running pre-lock binaries — and marks itself done only
after a fully successful run.

Installed sizes (Linux x86_64 release, measured 2026-12-30): `cort` is ~19M and
`cort_upgrade` ~4.3M. From commit `3fed89ed` until C4, `cort` was ~45M because it
linked the replica client (`turso` + `tokio` rt-multi-thread); C4 removed both.

## Upgrade note — the code index is gone (2026-12-30)

Upgrading a machine that ran an earlier cort needs nothing extra. The new generation holds the binary
alone; a generation from before still carries its `pack/`, runs as it did, and stays the way back until
the next upgrade prunes it. Two things are left behind on purpose:

- **Old index databases**, `~/.cache/cortex-ng/<64 hex>.db` with their `-wal`/`-shm` files and
  `.heal-*.lock` files (or under `$CORT_CACHE_DIR`). Nothing updates them any more. `cort measure`
  still reads their `projects` table to name projects recorded there; deleting them by hand only
  loses that. Do not delete `usage.db` beside them.
- **The machine's `ast-grep`**. An upgrade never removes it. `./install.sh --uninstall` removes it only
  when the manifest's `ast_grep_bin` says an earlier installer put it there.

## Uninstall

```bash
./install.sh --uninstall  # removes the managed cort binary (and an ast-grep an earlier installer put there), CORT_HOME, skills (claude + codex), PATH block, hook, manifest
```

The hook is unwired *before* the binary is removed, because `cort hook-install --remove` is what owns the JSON edit. Hooks that are not ours are left alone.

Pre-existing binaries and unmanaged skills are never removed. A machine that took the retired `--with-xgrep` option still has its `xgrep` skill removed here, through the `skill_xgrep` manifest key the old installer wrote; the `xg` binary goes with it only if that manifest says this installer put it there.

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

The `cort` skill teaches agents to recall project decisions at the start of work and before asserting project facts, and record corrections and changed decisions with source lines. See `skills/cort/SKILL.md` (also installed to `~/.claude/skills/cort/`).

## The PreToolUse and PostToolUse hooks

**Current behavior (`rust/src/main.rs`):** the hook is a thin trigger. Cort does
not judge the tool call: a payload it cannot parse, or one with no (or a null)
`tool_input`, is recorded as `no_payload` and kicks nothing; every other payload is recorded as
`fired` with the harness, model, project and tool name, and calls `collect::kick` — which decides
whether a collection run is due and, if so, starts `cort measure collect --background` in
the background. A configured external gate can deny a `Bash` call by exiting 75; otherwise
stdout stays `{}`. The hook exits 0. Claude Code, Codex and Kimi honoured the deny in a live run on 2026-10-29. `CORT_SUGGEST` no longer exists;
nothing reads it. Until 2026-09-27 the hook suggested `cort impact` for some searches, and until
2026-10-25 it still ran that rule silently; the measurements behind both removals are in the dated
documents under `docs/` (`docs/2026-09-02-hook-wiring-correction.md`,
`docs/2026-09-04-hook-precision-and-the-seed-gate.md`).

A fire is a fact about how often an agent reaches for a matched tool.

It runs as a `PreToolUse` hook matched to `Bash` (`Bash|Grep` on Kimi), reads the harness payload
on stdin, and records one row. Cort stays silent unless a configured external gate denies
a `Bash` call. The matcher decides which tool calls become fires,
not whether a search deserves an answer. `cort hook-suggest` is not a verb to type.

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


**The second hook.** `PostToolUse` on the edit tools and `Bash` runs `cort hook-refresh`. It records one
row, classifies a private-memory save, and kicks the harness-note upload and collection. It prints `{}`
and exits 0 whatever happens. Until 2026-12-30 it also repaired the local code index.

**What it records.** Each fire appends one `hook-suggest` row to the same local `usage.db`
described above. Its `args_summary` is `v: 6` and always carries `hook` — `fired`, or
`no_payload` when stdin was not a payload this hook could read — and `harness` (which program ran:
`claude-code`, `codex`, `kimi-code`, `grok`, or `unspecified` when neither the payload nor the flag
says). A `fired` row adds `model` when the payload names one; `harness_declared`, only when the
installer's `--harness` flag and the payload's own `transcript_path` disagree; `tool`, the
harness's own `tool_name` when it is identifier-shaped (1–64 bytes of `[A-Za-z0-9_.:-]`) and
`unrecognised` otherwise; `gate`, the handoff result; `gate_ms` when spawned; and
`collect`, the label `collect::kick` returned for that fire. It also
sets the row's `project_id` column to the canonicalised directory the hook ran in, hashed. Field names are vocabulary; payload content never enters the row, which
`payload_content_never_enters_the_hook_row` (`rust/tests/cli.rs`) holds.

A `hook-refresh` row carries `hook` (`fired` or `no_payload`) and, for a private-memory save, its
`capture` class; its `project_id` is the payload's own `cwd`, hashed the same way. `cort usage`'s
`hook_census` still buckets the outcomes of both removed behaviours (`hit`, `no_shape/<decline>`,
`already_current`, `refreshed` and the rest), so older rows never surface as `unknown/`.

**Turning it off.** `./install.sh --no-hook` skips every entry; `./install.sh --uninstall` unwires
them all and hands each file back exactly as it was found; `./install.sh --check` prints one line
per entry — `claude-code/pre:`, `codex/pre:`, `kimi-code/pre:` for the trigger and
`claude-code/post:`, `codex/post:`, `kimi-code/post:` for the edit hook — the Codex lines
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

- [`ripgrep`](https://github.com/BurntSushi/ripgrep) — MIT OR Unlicense, not installed by this repo; expected on the host.

## License

MIT — see [LICENSE](LICENSE). Third-party notices in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
