# Agent eval harness

## Claude Code token-cost work (2026-10-18)

The fresh observational census is in [runs/2026-10-18-claude-cost](runs/2026-10-18-claude-cost/README.md).
Run `cort-evals cost-audit --since <UTC timestamp> --until <UTC timestamp>` for a read-only
window report. `cort-evals cost-collect` saves privacy-safe aggregates for the last seven complete
UTC days, skipping days already saved; the optional user timer is in [systemd](systemd/).

The separate handoff and compact-output trial protocol and empty result files are in
[cost-trials](cost-trials/README.md). `cort-evals cost-trial --file <pairs.json>` validates and
summarizes measured pairs. These commands do not run a Claude Code trial or establish savings.

## What is here

The harness is the `evals/` crate (`cort-evals`): dev-only, never installed by `install.sh`.
`cort-evals --help` lists the subcommands: transcript reports (`demand`, `capture-gap`, `hook-timeouts`,
`recall-hits`, `recall-sql`, `memory-uptake`, `cost-*`), `strength-replay` over a database snapshot,
`ci-triage`, and `gate`, the repository's own check before a commit.

`run-agents`, `summarize`, `verify-impact`, `recall-exp` and `gate-audit`, with their task files, graded
the local code index and were removed with it on 2026-12-30. What they measured stays in `runs/` and in
the dated files under `../docs/`; commit `ba0fe81c` still holds the code.

## Demand probe (`demand`)

How often users ask for a caller set, or for work that needs one, read from the
local agent transcripts: `$HOME/.claude/projects` and `$HOME/.codex/sessions` (defaults;
overridable with `--claude-dir` / `--codex-dir`, and a tree that is not on this machine is skipped
into `notes` rather than reported as zero).

It counts **instructions**, not questions, and splits them into `ask` (the answer *is* the
relationship set) and `task` (rename / delete / migrate / extract / replace — not doable correctly
without the call sites). The reason it is not a keyword grep: these logs are dominated by `review`
followed by a **pasted agent report**, and that report is full of the words `refactor`, `impact` and
`callers`. A naive keyword pass over raw user messages reports 7.9% relational demand on this
corpus; after `own_words` strips the paste it reports 0.08%. That stripping is the most heavily
tested function in the crate (`tests/demand.rs`), simplified-Chinese variants are normalised so a
missed needle cannot under-count demand, and **every hit is emitted with its needles and the
instruction verbatim** so a human can reject it. Rejections live in
`evals/runs/2026-08-31-demand/adjudication.json`, keyed to the report by SHA-256 — an adjudication
that is not version-bound to the data it judges is how the 2026-08-28 "0 of 1,565" conclusion ended
up unverifiable.

## Running

```bash
cargo test --manifest-path evals/Cargo.toml --all-targets        # the harness's own tests

cargo run --manifest-path evals/Cargo.toml --release -- demand \
  --exclude yanggf,.claude,b,transcripts,mosh-1.4.0 --show \
  --out evals/runs/2026-08-31-demand/report.json
```
