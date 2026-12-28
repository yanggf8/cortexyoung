//! `cort-evals` — the evaluation driver. Dev-only binary; `install.sh` never touches it.
//!
//!   cort-evals run-agents    --venue <dir> [--only <task>] [--arms rg+Read,cort]
//!                            [--max-turns 40] [--config-dir /tmp/cc-eval]
//!                            [--cache-dir /tmp/cort-exp] [--out <dir>]
//!                            [--concurrency 2] [--jail-dir <dir>] [--jail]
//!   cort-evals verify-impact --repo <path> --symbols A,B [--depth 3]
//!   cort-evals summarize     <rows.json>... [--strict]
//!   cort-evals demand        [--claude-dir DIR] [--codex-dir DIR] [--exclude a,b]
//!                            [--show] [--out FILE]
//!   cort-evals capture-gap   [--claude-dir DIR] [--project NAME] [--since RFC3339] [--until RFC3339] [--out FILE] [--show]
//!   cort-evals hook-timeouts --since RFC3339 [--until RFC3339] [--claude-dir DIR] [--usage-db FILE]
//!   cort-evals recall-hits   [--dir DIR] [--project NAME] [--days N] [--ledger FILE]
//!   cort-evals recall-sql    --project NAME --memory-project ID --url URL --token-file FILE [--dir DIR] [--days N]
//!                            (creates any of the five memory tables that are missing (CREATE TABLE
//!                            IF NOT EXISTS) and writes nothing else)
//!   cort-evals memory-uptake [--claude-dir DIR] [--since RFC3339] [--out FILE] [--private DIR [--sample N] [--seed S]] [--judged FILE [--audit-seed S]]
//!   cort-evals cost-audit    --since UTC --until UTC [--claude-dir DIR] [--out FILE]
//!   cort-evals cost-collect  [--day YYYY-MM-DD] [--claude-dir DIR]
//!                            [--out-dir DIR] [--force]
//!   cort-evals cost-trial    --file PAIRS.json
//!   cort-evals strength-replay --db SNAPSHOT [--source real|simulated] [--now YYYY-MM-DD]
//!                            (2c §10: use-row distribution + exposure audit + freeze-gate verdict
//!                            over a throwaway snapshot copy, read-only; never freezes a constant)
//!   cort-evals ci-triage      --run-id ID --repo OWNER/NAME [--workflow PATH] [--dry-run]
//!                            [--ilogpipe PATH] [--board-client PATH] [--board NAME] [--to NAME[,NAME]]
//!                            (rerun the transient red `ci` runs, report the rest to the board;
//!                            verifies the run first (exit 2 if it is not a failed push of the
//!                            workflow), decides from the jobs, never the run conclusion; ignores
//!                            a cancel only when a person's or concurrency is recognised; never
//!                            alters a result)

use cort_evals::arms::{self, build_args, build_env, build_row, make_jail, AGENT_ARMS};
use cort_evals::grade::{load_tasks, Task};
use cort_evals::stream::parse_stream;
use serde_json::{json, Value};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

mod gate;

/// Print a report, stamped with the machine that produced it.
///
/// Every number this harness emits gets quoted somewhere -- into a document, into another agent's
/// summary, into a comparison against "the other machine". On 2026-09-03 exactly that happened: a
/// hook-attribution table showing 417 Codex fires was set beside this machine's 2, and reconciling
/// them cost real time before anyone noticed the two sides were different computers. Nothing in
/// either report said so. A figure that cannot name where it came from is not comparable to
/// anything, and the only reliable moment to attach that is where the figure is printed.
fn print_report(value: &Value) {
    let mut v = value.clone();
    stamp_machine(&mut v);
    println!(
        "{}",
        serde_json::to_string_pretty(&v).expect("the report is serialisable")
    );
}

/// Insert the machine stamp every cort-evals report carries, so a figure can always say which
/// computer produced it. `print_report` stamps what it prints; reports that reach the caller by
/// another path stamp themselves through this.
fn stamp_machine(v: &mut Value) {
    if let Some(o) = v.as_object_mut() {
        o.insert(
            "machine".to_string(),
            json!({
                "id": cort::usage::machine_id(),
                "source": cort::usage::machine_id_source(),
            }),
        );
    }
}

fn at(argv: &[String], name: &str, default: &str) -> String {
    argv.iter()
        .position(|a| a == name)
        .and_then(|i| argv.get(i + 1))
        .cloned()
        .unwrap_or_else(|| default.to_string())
}

fn has(argv: &[String], name: &str) -> bool {
    argv.iter().any(|a| a == name)
}

// Options are looked up by exact name, so a token nobody recognises used to be *ignored*: `cort-evals
// run-agents --help` silently started the default 5-task eval into the default output directory,
// which is how a request for help nearly spent a sampling window. The same trap catches `--out=x`,
// which reads as an unknown token and would otherwise be dropped while `--out` fell back to its
// default. Options are therefore whitelisted per subcommand, and `--flag=value` is refused rather
// than quietly discarded.
const RUN_AGENTS_FLAGS: &[&str] = &[
    "--tasks",
    "--only",
    "--venue",
    "--arms",
    "--max-turns",
    "--config-dir",
    "--cache-dir",
    "--jail-dir",
    "--jail",
    "--out",
    "--concurrency",
    "--delay-secs",
];
const VERIFY_IMPACT_FLAGS: &[&str] = &["--repo", "--depth", "--symbols"];
const RECALL_EXP_FLAGS: &[&str] = &["--venue", "--top"];
const GATE_AUDIT_FLAGS: &[&str] = &["--venue", "--examples", "--report"];
const COST_AUDIT_FLAGS: &[&str] = &["--since", "--until", "--claude-dir", "--out"];
const COST_COLLECT_FLAGS: &[&str] = &["--day", "--days", "--claude-dir", "--out-dir", "--force"];
const COST_TRIAL_FLAGS: &[&str] = &["--file"];
const CAPTURE_GAP_FLAGS: &[&str] = &[
    "--claude-dir",
    "--project",
    "--since",
    "--until",
    "--out",
    "--show",
];
const SUMMARIZE_FLAGS: &[&str] = &["--strict"];
const DEMAND_FLAGS: &[&str] = &[
    "--claude-dir",
    "--codex-dir",
    "--exclude",
    "--out",
    "--show",
];
const UPTAKE_FLAGS: &[&str] = &[
    "--claude-dir",
    "--since",
    "--private",
    "--out",
    "--sample",
    "--seed",
    "--judged",
    "--audit-seed",
];

const STRENGTH_REPLAY_FLAGS: &[&str] = &["--db", "--source", "--now"];
const USAGE_STRENGTH_REPLAY: &str = "usage: cort-evals strength-replay --db SNAPSHOT [--source real|simulated] [--now YYYY-MM-DD]  (2c §10 measurement over a throwaway snapshot copy of the shared database: use-row score/last-activity distributions scored by cort's memory_strength at its unmeasured placeholder constants, a simulated shown-only exposure contrast, and the freeze gate's verdict (>=500 real hit+use rows and >=4 weeks since t2 landed 2026-12-14). SNAPSHOT is the SQL file from `turso db shell <db> .dump` or a plain SQLite file, not a `turso db export`; it is only read; --source defaults to simulated, and simulated rows never count toward the gate. This tool never freezes a constant)";

const RECALL_HITS_FLAGS: &[&str] = &["--dir", "--project", "--days", "--ledger"];
const USAGE_RECALL_HITS: &str = "usage: cort-evals recall-hits [--dir DIR] [--project NAME] [--days N] [--ledger FILE]  (hit-count distribution of real `cort memory recall` results in Claude Code transcripts; read-only. --ledger FILE, the JSON of `cort memory list`, replays each recall's query against that ledger snapshot; the ledger belongs to one project, so --ledger without --project mixes projects. A command holding a `--keys` call is left out and its `--keys` calls are counted in `skipped_keys`)";

const USAGE_TOP: &str =
    "usage: cort-evals <run-agents|verify-impact|summarize|demand|capture-gap|hook-timeouts|recall-hits|recall-sql|memory-uptake|recall-exp|cost-audit|cost-collect|cost-trial|gate-audit|strength-replay|ci-triage|gate> [options]";
const USAGE_RUN_AGENTS: &str = "usage: cort-evals run-agents --venue DIR [--tasks FILE] [--only ID[,ID...]] [--arms a,b] [--max-turns N] [--config-dir DIR] [--cache-dir DIR] [--jail-dir DIR] [--jail] [--out DIR] [--concurrency N] [--delay-secs N]";
const USAGE_VERIFY_IMPACT: &str =
    "usage: cort-evals verify-impact --repo DIR --symbols A,B [--depth N]";
const USAGE_SUMMARIZE: &str = "usage: cort-evals summarize [--strict] rows.json [rows.json...]";
const USAGE_DEMAND: &str = "usage: cort-evals demand [--claude-dir DIR] [--codex-dir DIR] [--exclude a,b,c] [--out FILE] [--show]";
const USAGE_CAPTURE_GAP: &str = "usage: cort-evals capture-gap [--claude-dir DIR] [--project NAME] [--since RFC3339] [--until RFC3339] [--out FILE] [--show]  (aggregate-only share of memory-writing turns that skipped the ledger; --show lists the memory-writing turns on stderr)";
const USAGE_UPTAKE: &str = "usage: cort-evals memory-uptake [--claude-dir DIR] [--since RFC3339] [--out FILE] [--private DIR [--sample N] [--seed S]] [--judged FILE [--audit-seed S]]  (aggregate-only report; --private stores readable detail outside git)";
const USAGE_COST_AUDIT: &str = "usage: cort-evals cost-audit --since YYYY-MM-DDTHH:MM:SSZ --until YYYY-MM-DDTHH:MM:SSZ [--claude-dir DIR] [--out FILE]  (read-only Claude Code cost census; no model calls)";
const USAGE_COST_COLLECT: &str = "usage: cort-evals cost-collect [--day YYYY-MM-DD | --days 1..90] [--claude-dir DIR] [--out-dir DIR] [--force]  (persist daily aggregates before transcript retention deletes them; default last seven complete UTC days, skipping existing files; no model calls)";
const USAGE_COST_TRIAL: &str = "usage: cort-evals cost-trial --file PAIRS.json  (summarize one paired, full-task hypothesis; no model calls)";
const USAGE_RECALL_EXP: &str =
    "usage: cort-evals recall-exp --venue DIR [--top N]  (text-side counterfactual; no cort index needed)";
const USAGE_GATE_AUDIT: &str = "usage: cort-evals gate-audit --venue DIR [--examples N] [--report FILE]  (index-side census of the receiver gate's refusals; needs an index, never builds one; --report writes the markdown table beside the stamped JSON stdout)";

/// The provider gates a sampling run on a rolling window, so "run these cells after the window
/// resets" is part of the experiment, not shell glue. Seconds rather than a wall-clock time: the
/// caller decides *when* and the runner only waits, which keeps no timezone parsing in here.
fn delay_secs(argv: &[String]) -> Result<u64, String> {
    let raw = at(argv, "--delay-secs", "0");
    raw.parse::<u64>().map_err(|_| {
        format!("--delay-secs must be a non-negative whole number of seconds (got {raw})")
    })
}

fn split_only(only: &str) -> Vec<String> {
    only.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn only_matches(only: &[String], id: &str) -> bool {
    only.is_empty() || only.iter().any(|want| want == id)
}

/// Sort is part of the artefact: rows.json is diffed and re-summarised across rounds, so an
/// order that depends on which thread finished first would make an identical run look like a
/// changed dataset.
fn sort_rows(rows: &mut [Value]) {
    rows.sort_by_key(|r| {
        format!(
            "{} {}",
            r["arm"].as_str().unwrap_or(""),
            r["task"].as_str().unwrap_or("")
        )
    });
}

/// A batch is not one thing. Until now rows.json was written only after every thread joined
/// successfully, so one refused cell threw away the cells that *had* run: six cells in one batch
/// meant one rejection could cost a whole sampling window. The counter is what lets a reader tell
/// "this batch has 4 cells" apart from "this batch lost 2 cells".
fn run_status_json(planned: usize, written: usize, state: &str) -> Value {
    json!({
        "planned_cells": planned,
        "written_cells": written,
        "state": state,
        "complete": planned == written,
        "rows": "rows.json",
        "reading": if planned == written {
            "every planned cell ran and was measured".to_string()
        } else {
            format!(
                "{} of {} planned cells are missing from rows.json: they did not run (refused,                  interrupted, or unmeasurable). Do not read this batch as complete.",
                planned - written,
                planned
            )
        }
    })
}

/// Records the honest batch state on *every* exit path, including the early `return Err(...)`s.
struct RunStatus {
    out_dir: String,
    planned: usize,
    written: Arc<std::sync::atomic::AtomicUsize>,
}

impl Drop for RunStatus {
    fn drop(&mut self) {
        let written = self.written.load(std::sync::atomic::Ordering::Relaxed);
        // "exited" rather than "complete": a Drop also runs on the `return Err(...)` paths, and
        // only the row count in rows.json says how much of the batch was actually measured.
        let body = run_status_json(self.planned, written, "exited");
        let path = format!("{}/run-status.json", self.out_dir);
        if let Err(err) = std::fs::write(&path, format!("{body}\n")) {
            eprintln!("could not record run status in {path}: {err}");
        }
    }
}

/// One `rows.json` plus whatever its batch claimed it should contain. Without this, F-18's
/// completeness record is an artefact nobody reads: a 4-of-6 batch would be aggregated as "4
/// cells" and look exactly like an experiment that only ever planned 4.
#[derive(Debug, Clone)]
struct BatchRead {
    rows_path: String,
    rows_count: usize,
    status: Option<Value>,
}

impl BatchRead {
    fn load(rows_path: &str, rows_count: usize) -> Self {
        let status_path = Path::new(rows_path)
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("run-status.json");
        let status = std::fs::read_to_string(&status_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
        Self {
            rows_path: rows_path.to_string(),
            rows_count,
            status,
        }
    }

    fn field(&self, key: &str) -> Option<usize> {
        self.status
            .as_ref()
            .and_then(|st| st[key].as_u64())
            .map(|v| v as usize)
    }

    /// What this batch says about itself, for the reader of the aggregate.
    fn report(&self) -> Value {
        match &self.status {
            None => json!({
                "rows": self.rows_path, "cells": self.rows_count,
                "run_status": "absent (predates F-18, nothing to check against)"
            }),
            Some(st) => json!({
                "rows": self.rows_path,
                "cells": self.rows_count,
                "planned_cells": st["planned_cells"],
                "written_cells": st["written_cells"],
                // A sidecar from the first cut of F-18 has no `state` key. Emitting null there
                // would leave a reader to guess between "never ran" and "ran, unrecorded".
                "state": st.get("state").cloned().unwrap_or(json!("unrecorded")),
                "complete": st["complete"],
            }),
        }
    }

    /// A reason to distrust this batch, or None. Pre-F-18 artefacts are deliberately not a
    /// problem: they were written before the counter existed, and calling them suspect would
    /// make every historical repro look broken.
    fn problem(&self) -> Option<String> {
        // Pre-F-18 artefacts are deliberately not a problem: they predate the counter, and
        // calling them suspect would make every historical repro look broken.
        self.status.as_ref()?;
        let planned = self.field("planned_cells");
        let written = self.field("written_cells");
        // Order matters. If rows.json and its sidecar disagree, the sidecar is the untrustworthy
        // one (a SIGKILLed run leaves "running / 0 written" next to four real cells) and reporting
        // "lost cells" would send a reader to look for cells that are sitting right there.
        if let Some(w) = written {
            if self.rows_count != w {
                return Some(format!(
                    "{}: rows.json holds {} cells but its run-status.json claims {} were written \
                     (state {:?}, planned {:?}) -- the batch was interrupted before it could report, \
                     so treat the counts as unreliable",
                    self.rows_path,
                    self.rows_count,
                    w,
                    self.status.as_ref().and_then(|st| st["state"].as_str()),
                    planned
                ));
            }
        }
        if let (Some(p), Some(w)) = (planned, written) {
            if w < p {
                return Some(format!(
                    "{}: {} of {} planned cells never made it into rows.json ({} measured)",
                    self.rows_path,
                    p - w,
                    p,
                    self.rows_count
                ));
            }
        }
        if self.status.as_ref().and_then(|st| st["complete"].as_bool()) == Some(false) {
            return Some(format!(
                "{}: run-status.json says this batch did not complete",
                self.rows_path
            ));
        }
        None
    }
}

fn wants_help(argv: &[String]) -> bool {
    argv.iter().any(|a| a == "--help" || a == "-h")
}

fn check_flags(argv: &[String], known: &[&str], usage: &str) -> Result<(), String> {
    for arg in argv {
        if !arg.starts_with("--") {
            continue;
        }
        let name = match arg.split_once('=') {
            Some(_) => {
                return Err(format!(
                    "{arg} is not supported, options take a separate value\n{usage}"
                ))
            }
            None => arg.as_str(),
        };
        if !known.contains(&name) {
            return Err(format!("unknown option {arg}\n{usage}"));
        }
    }
    Ok(())
}

/// Refuse unknown options before any work happens; print usage and succeed for `--help`.
fn guard_options(argv: &[String], known: &[&str], usage: &str) -> Result<(), String> {
    if wants_help(argv) {
        println!("{usage}");
        std::process::exit(0);
    }
    check_flags(argv, known, usage)
}

fn sanitize(arm: &str) -> String {
    arm.chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '.' | '+' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// The venue is machine-local state (an external checkout), so it is a per-invocation option and
/// never a field of a tracked tasks file — an absolute path here would be a dev-machine path in
/// the repo, and a relative one would bake in a checkout topology clean clones do not control.
fn venue_from(argv: &[String]) -> Result<String, String> {
    let venue = at(argv, "--venue", "");
    if venue.is_empty() {
        return Err(format!(
            "run-agents requires --venue DIR: the venue is machine-local state and must not be pinned in a tasks file\n{USAGE_RUN_AGENTS}"
        ));
    }
    if !Path::new(&venue).is_dir() {
        return Err(format!("--venue {venue}: not a directory"));
    }
    Ok(venue)
}

fn venue_head(repo: &str) -> Result<String, String> {
    let out = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .current_dir(repo)
        .output()
        // A missing directory fails the spawn before git runs, so name the venue here: the bare
        // io error ("No such file or directory") alone does not say which path was meant.
        .map_err(|e| format!("git: {e} (in {repo})"))?;
    if !out.status.success() {
        return Err(format!(
            "git rev-parse failed in {repo}: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn run_cell(
    task: &Task,
    arm: &str,
    max_turns: i64,
    env: &[(String, String)],
) -> Result<String, String> {
    let invocation = build_args(task, arm, max_turns);
    // Resolve the driver against the *parent's* PATH before the jail replaces it: the program is
    // looked up in the child's environment, so a bare "claude" plus PATH=jail is ENOENT — which is
    // exactly how a run came back with `cells: 0`.
    let program = arms::resolve_binary(&invocation.program)
        .ok_or_else(|| format!("{} not found on PATH", invocation.program))?;
    let output = Command::new(program)
        .args(&invocation.args)
        .current_dir(&invocation.cwd)
        .envs(env.iter().cloned())
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("spawn {}: {e}", invocation.program))?;
    // A non-zero exit still leaves a usable transcript when the cell merely hit its turn cap.
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    if stdout.trim().is_empty() {
        return Err(format!(
            "{} produced no transcript (exit {:?}): {}",
            invocation.program,
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(stdout)
}

fn run_agents(argv: &[String]) -> Result<(), String> {
    guard_options(argv, RUN_AGENTS_FLAGS, USAGE_RUN_AGENTS)?;
    let venue = venue_from(argv)?;
    let tasks_path = at(argv, "--tasks", "evals/tasks-graph.json");
    let doc = load_tasks(&tasks_path)?;
    let only = at(argv, "--only", "");
    let only_ids = split_only(&only);
    let tasks: Vec<Task> = doc
        .into_iter()
        .filter(|t| only_matches(&only_ids, &t.id))
        .map(|mut t| {
            if !t.venue.is_empty() && t.venue != venue {
                return Err(format!(
                    "task {} pins venue {} in the tasks file: the venue is per-invocation (--venue), a tasks file must not carry one",
                    t.id, t.venue
                ));
            }
            t.venue = venue.clone();
            Ok(t)
        })
        .collect::<Result<Vec<_>, _>>()?;
    if tasks.is_empty() {
        return Err(format!("no task matched --only {only} in {tasks_path}"));
    }

    let arms_arg = at(argv, "--arms", "rg+Read,cort");
    let arms: Vec<String> = arms_arg.split(',').map(|s| s.trim().to_string()).collect();
    for arm in &arms {
        if !AGENT_ARMS.contains(&arm.as_str()) {
            return Err(format!("unknown arm {arm}"));
        }
    }

    let max_turns: i64 = at(argv, "--max-turns", "40")
        .parse()
        .map_err(|_| "--max-turns must be a number")?;
    let config_dir = at(argv, "--config-dir", "/tmp/cc-eval");
    let cache_dir = at(argv, "--cache-dir", "/tmp/cort-exp");
    let jail_root = at(argv, "--jail-dir", "/tmp/cc-jails");
    // A PATH jail looks like containment, but Claude Code normalises the Bash tool's PATH, so the
    // jail is quietly replaced: a live cell still reached for `grep` (and `ToolSearch`, and an
    // absolute `/usr/bin/grep`) while cort could no longer find `ast-grep`. Opt-in, and never the
    // control — `arm_held` is what decides whether a cell may be read as a comparison.
    let jailed = has(argv, "--jail");
    let out_dir = at(argv, "--out", "evals/runs/2026-08-30-graph");
    let concurrency = at(argv, "--concurrency", "2")
        .parse::<usize>()
        .map_err(|_| "--concurrency must be a number")?
        .max(1);

    if !Path::new(&config_dir).is_dir() {
        return Err(format!(
            "config dir {config_dir} does not exist; the user settings would add ~16k tokens of noise per request"
        ));
    }
    if jailed {
        for arm in &arms {
            make_jail(
                &format!("{jail_root}/{}", sanitize(arm)),
                &arms::arm_binaries(arm),
            )?;
        }
    }

    let delay = delay_secs(argv)?;
    if delay > 0 {
        println!(
            "delaying {delay}s before the first cell ({} tasks x {} arms); nothing has run yet",
            tasks.len(),
            arms.len()
        );
        let mut left = delay;
        while left > 0 {
            let step = left.min(60);
            std::thread::sleep(std::time::Duration::from_secs(step));
            left -= step;
            if left % 600 == 0 {
                eprintln!("delay: {left}s remaining");
            }
        }
        eprintln!("delay: window reached, starting cells");
    }

    // The venue is resolved before anything is written: a wrong --venue must fail without
    // leaving an out dir or an empty rows.json behind.
    let head = venue_head(&tasks[0].venue)?;
    // The status file and the first rows.json land before any cell runs, so an interrupted batch
    // is distinguishable from a batch that never started.
    std::fs::create_dir_all(&out_dir).map_err(|e| format!("{out_dir}: {e}"))?;
    std::fs::write(format!("{out_dir}/rows.json"), "[]\n")
        .map_err(|e| format!("{out_dir}/rows.json: {e}"))?;
    let work: Vec<(Task, String)> = tasks
        .iter()
        .cloned()
        .flat_map(|t| arms.iter().map(move |a| (t.clone(), a.clone())))
        .collect();

    let planned = work.len();
    let written = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let _status = RunStatus {
        out_dir: out_dir.clone(),
        planned,
        written: Arc::clone(&written),
    };
    // Claim "running" before the first cell. A process that is SIGKILLed never reaches Drop, and
    // a half-written batch with no status file at all is indistinguishable from a pre-F-18 run.
    std::fs::write(
        format!("{out_dir}/run-status.json"),
        format!(
            "{}\n",
            serde_json::to_string_pretty(&run_status_json(planned, 0, "running")).unwrap()
        ),
    )
    .map_err(|e| format!("{out_dir}/run-status.json: {e}"))?;
    let queue = Arc::new(Mutex::new(work.into_iter()));
    let sink = Arc::new(Mutex::new(Vec::<Value>::new()));
    let mut threads = Vec::new();
    for _ in 0..concurrency {
        let queue = Arc::clone(&queue);
        let sink = Arc::clone(&sink);
        let written = Arc::clone(&written);
        let out_dir = out_dir.clone();
        let head = head.clone();
        let (config_dir, cache_dir, jail_root) =
            (config_dir.clone(), cache_dir.clone(), jail_root.clone());
        threads.push(std::thread::spawn(move || -> Result<Vec<Value>, String> {
            let mut rows = Vec::new();
            loop {
                let next = {
                    let mut guard = queue.lock().unwrap();
                    guard.next()
                };
                let Some((task, arm)) = next else { break };
                let dir = format!("{}/{}", out_dir, sanitize(&arm));
                std::fs::create_dir_all(&dir).map_err(|e| format!("{dir}: {e}"))?;
                let jail_path = format!("{jail_root}/{}", sanitize(&arm));
                let jail_dir = if jailed {
                    Some(jail_path.as_str())
                } else {
                    None
                };
                let env = build_env(&config_dir, &cache_dir, jail_dir);
                let stdout = run_cell(&task, &arm, max_turns, &env)?;
                std::fs::write(format!("{dir}/{}.stream.jsonl", task.id), &stdout)
                    .map_err(|e| format!("{dir}: {e}"))?;
                let parsed = parse_stream(&stdout).map_err(|e| format!("{}: {e}", task.id))?;
                let row = build_row(&arm, &task, &parsed, &head, Some(jailed))
                    .map_err(|e| format!("{}: {e}", task.id))?;
                eprintln!(
                    "{}/{}: coverage={} precision={} tokens={} tool_return={}",
                    arm,
                    task.id,
                    row["coverage"],
                    row["precision"],
                    row["total_tokens"],
                    row["tool_return_tokens"]
                );
                std::fs::write(
                    format!("{dir}/{}.json", task.id),
                    format!("{}\n", serde_json::to_string_pretty(&row).unwrap()),
                )
                .map_err(|e| format!("{dir}: {e}"))?;
                rows.push(row.clone());
                // Publish the cell the moment it is measured, not at join time.
                {
                    let mut guard = sink.lock().unwrap();
                    guard.push(row);
                    sort_rows(&mut guard);
                    std::fs::write(
                        format!("{out_dir}/rows.json"),
                        format!(
                            "{}\n",
                            serde_json::to_string_pretty(&*guard)
                                .unwrap_or_else(|_| "[]".to_string())
                        ),
                    )
                    .map_err(|e| format!("{out_dir}/rows.json: {e}"))?;
                    written.store(guard.len(), std::sync::atomic::Ordering::Relaxed);
                }
            }
            Ok(rows)
        }));
    }
    // A cell that fails must fail the run. `join()` only reports a panic, so the thread's own
    // Err has to be propagated as well — swallowing it produced a clean-looking run with
    // `cells: 0`, which is the silent-failure class this harness exists to prevent.
    let mut rows: Vec<Value> = Vec::new();
    for t in threads {
        match t.join() {
            Ok(Ok(mut produced)) => rows.append(&mut produced),
            Ok(Err(err)) => return Err(format!("cell failed: {err}")),
            Err(e) => return Err(format!("cell thread panicked: {e:?}")),
        }
    }
    if rows.is_empty() {
        return Err("no rows produced".to_string());
    }
    sort_rows(&mut rows);
    std::fs::create_dir_all(&out_dir).map_err(|e| format!("{out_dir}: {e}"))?;
    std::fs::write(
        format!("{out_dir}/rows.json"),
        format!("{}\n", serde_json::to_string_pretty(&json!(rows)).unwrap()),
    )
    .map_err(|e| format!("{out_dir}/rows.json: {e}"))?;
    print_report(&json!({
        "gate": { "coverage": cort_evals::grade::GATE_COVERAGE, "precision": cort_evals::grade::GATE_PRECISION },
        "venue_head": head,
        "cells": rows.len(),
        "jailed": jailed,
        "out": out_dir,
    }));
    Ok(())
}

fn verify_impact_main(argv: &[String]) -> Result<(), String> {
    guard_options(argv, VERIFY_IMPACT_FLAGS, USAGE_VERIFY_IMPACT)?;
    let repo = at(argv, "--repo", ".");
    let depth: i64 = at(argv, "--depth", "3")
        .parse()
        .map_err(|_| "--depth must be a number")?;
    let symbols: Vec<String> = at(argv, "--symbols", "")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if symbols.is_empty() {
        return Err("verify-impact needs --symbols A,B".to_string());
    }
    let cort = arms::cort_bin();
    let mut report = Vec::new();
    for s in &symbols {
        report.push(cort_evals::verify::verify_impact(&cort, &repo, s, depth)?);
    }
    print_report(&json!({ "repo": repo, "depth": depth, "report": report }));
    Ok(())
}

fn recall_exp_main(argv: &[String]) -> Result<(), String> {
    guard_options(argv, RECALL_EXP_FLAGS, USAGE_RECALL_EXP)?;
    let venue = at(argv, "--venue", "");
    if venue.is_empty() {
        return Err(format!(
            "recall-exp needs --venue DIR: the population it counts is the venue's\n{USAGE_RECALL_EXP}"
        ));
    }
    let top: usize = at(argv, "--top", "10")
        .parse()
        .map_err(|_| "--top must be a number".to_string())?;
    let path = std::path::Path::new(&venue);
    if !path.is_dir() {
        return Err(format!("--venue {venue}: not a directory"));
    }
    let report = cort_evals::recall::report(path, top)?;
    print_report(&report);
    Ok(())
}

fn gate_audit_main(argv: &[String]) -> Result<(), String> {
    guard_options(argv, GATE_AUDIT_FLAGS, USAGE_GATE_AUDIT)?;
    let venue = at(argv, "--venue", "");
    if venue.is_empty() {
        return Err(format!(
            "gate-audit needs --venue DIR: the population it counts is the index's own\n{USAGE_GATE_AUDIT}"
        ));
    }
    let examples: usize = at(argv, "--examples", "10")
        .parse()
        .map_err(|_| "--examples must be a number".to_string())?;
    let report = cort_evals::gate_audit::report(&venue, examples)?;
    // One measured value, two renderings: the file is written before anything prints, so a
    // storage failure surfaces as the error it is instead of behind a JSON the caller trusted;
    // and the stamp is applied before rendering, so the markdown carries the same machine
    // identity the printed JSON does.
    let report_path = at(argv, "--report", "");
    if !report_path.is_empty() {
        let mut stamped = report.clone();
        stamp_machine(&mut stamped);
        cort_evals::gate_audit::write_markdown(&stamped, &report_path)?;
    }
    print_report(&report);
    Ok(())
}

fn summarize_main(argv: &[String]) -> Result<(), String> {
    guard_options(argv, SUMMARIZE_FLAGS, USAGE_SUMMARIZE)?;
    // Accepts several row files so a multi-run experiment aggregates in one call, which is what
    // the two-question review actually needs: 5 tasks x 2 arms landed in 5 directories.
    let paths: Vec<String> = argv
        .iter()
        .filter(|a| !a.starts_with("--"))
        .cloned()
        .collect();
    if paths.is_empty() {
        return Err("summarize needs at least one rows.json path".to_string());
    }
    let mut rows: Vec<Value> = Vec::new();
    let mut batches: Vec<BatchRead> = Vec::new();
    for path in &paths {
        let raw = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
        let parsed: Vec<Value> = serde_json::from_str(&raw).map_err(|e| format!("{path}: {e}"))?;
        batches.push(BatchRead::load(path, parsed.len()));
        rows.extend(parsed);
    }
    let problems: Vec<String> = batches.iter().filter_map(BatchRead::problem).collect();
    let strict = has(argv, "--strict");
    // Fail closed on an incomplete batch under --strict; otherwise still surface it, because the
    // whole point of the counter is that nobody has to guess whether the numbers are whole.
    if strict && !problems.is_empty() {
        return Err(format!(
            "refusing to aggregate an incomplete batch:\n  {}",
            problems.join("\n  ")
        ));
    }
    let mut out = cort_evals::summary::summarize(&rows, strict)?;
    if let Value::Object(map) = &mut out {
        map.insert(
            "batches".to_string(),
            json!(batches.iter().map(BatchRead::report).collect::<Vec<_>>()),
        );
        map.insert("batch_problems".to_string(), json!(problems));
    }
    print_report(&out);
    Ok(())
}

/// Demand-side measurement over the local agent transcripts. The defaults come from `$HOME` and
/// nothing else: a baked-in `/home/<someone>/...` would be a developer's machine inside the repo,
/// and AGENTS.md forbids it. A tree that does not exist on this machine is dropped with a note
/// rather than failing the run, because one driver may simply not be installed here.
fn demand_main(argv: &[String]) -> Result<(), String> {
    guard_options(argv, DEMAND_FLAGS, USAGE_DEMAND)?;
    let home = std::env::var("HOME").unwrap_or_default();
    if home.is_empty() {
        return Err("HOME is unset: pass --claude-dir and --codex-dir explicitly".to_string());
    }
    let wanted = vec![
        (
            "claude",
            at(argv, "--claude-dir", &format!("{home}/.claude/projects")),
        ),
        (
            "codex",
            at(argv, "--codex-dir", &format!("{home}/.codex/sessions")),
        ),
    ];
    let mut notes = Vec::new();
    let mut trees = Vec::new();
    let mut present: Vec<(&str, std::path::PathBuf)> = Vec::new();
    for (label, path) in &wanted {
        let dir = std::path::Path::new(path);
        if dir.is_dir() {
            present.push((*label, dir.to_path_buf()));
            // Recorded with $HOME replaced by `<home>`: the artefact says which tree was read
            // without publishing the account it was read from.
            trees.push(json!({
                "kind": label,
                "path": path.replacen(&home, "<home>", 1),
            }));
        } else {
            notes.push(format!("{label} tree {path} does not exist here, skipped"));
        }
    }
    if present.is_empty() {
        return Err(format!(
            "no transcript tree to read (looked for {})",
            wanted
                .iter()
                .map(|(_, p)| p.as_str())
                .collect::<Vec<_>>()
                .join(" and ")
        ));
    }
    let exclude: Vec<String> = at(argv, "--exclude", "")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    let mut report = cort_evals::demand::scan(
        present
            .iter()
            .find(|(k, _)| *k == "claude")
            .map(|(_, p)| p.as_path()),
        present
            .iter()
            .find(|(k, _)| *k == "codex")
            .map(|(_, p)| p.as_path()),
        &exclude,
    )?;
    if let Some(map) = report.as_object_mut() {
        map.insert("trees_read".to_string(), json!(trees));
        map.insert("notes".to_string(), json!(notes));
    }
    let out = at(argv, "--out", "");
    if !out.is_empty() {
        std::fs::write(
            &out,
            format!("{}\n", serde_json::to_string_pretty(&report).unwrap()),
        )
        .map_err(|e| format!("{out}: {e}"))?;
    }
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
    if has(argv, "--show") {
        println!("--- every hit, with the needles that fired ---");
        if let Some(list) = report["matches"].as_array() {
            for m in list {
                println!(
                    "[{:5}] {} | {} | {}",
                    m["class"].as_str().unwrap_or(""),
                    m["project"].as_str().unwrap_or(""),
                    m["needles"]
                        .as_array()
                        .map(|a| a
                            .iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(","))
                        .unwrap_or_default(),
                    m["instruction"].as_str().unwrap_or("")
                );
            }
        }
    }
    Ok(())
}

fn capture_gap_main(argv: &[String]) -> Result<(), String> {
    guard_options(argv, CAPTURE_GAP_FLAGS, USAGE_CAPTURE_GAP)?;
    for (i, arg) in argv.iter().enumerate() {
        if CAPTURE_GAP_FLAGS.contains(&arg.as_str())
            && arg != "--show"
            && argv
                .get(i + 1)
                .is_none_or(|v| v.is_empty() || v.starts_with("--"))
        {
            return Err(format!("{arg} needs a value"));
        }
    }
    let dir = if has(argv, "--claude-dir") {
        at(argv, "--claude-dir", "")
    } else {
        let home = std::env::var("HOME")
            .ok()
            .filter(|s| !s.is_empty())
            .ok_or("HOME is unset: pass --claude-dir explicitly")?;
        format!("{home}/.claude/projects")
    };
    let project = has(argv, "--project").then(|| at(argv, "--project", ""));
    let since = has(argv, "--since").then(|| at(argv, "--since", ""));
    let until = has(argv, "--until").then(|| at(argv, "--until", ""));
    let mut report = cort_evals::capture_gap::scan(
        Path::new(&dir),
        project.as_deref(),
        since.as_deref(),
        until.as_deref(),
        has(argv, "--show"),
    )?;
    stamp_machine(&mut report);
    let body = format!(
        "{}\n",
        serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
    );
    if has(argv, "--out") {
        let out = at(argv, "--out", "");
        std::fs::write(&out, body).map_err(|e| format!("{out}: {e}"))?;
    } else {
        print!("{body}");
    }
    Ok(())
}

const HOOK_TIMEOUTS_FLAGS: &[&str] = &["--since", "--until", "--claude-dir", "--usage-db"];
const USAGE_HOOK_TIMEOUTS: &str = "usage: cort-evals hook-timeouts --since RFC3339 [--until RFC3339] [--claude-dir DIR] [--usage-db FILE]  (this machine's Claude Code hook runs that hit their time limit, per event and hook, beside the successes, from the transcripts; plus `cort hook-remind`'s own rows in usage.db: outcomes, and the phase each killed run was in. Read-only; --until defaults to now)";

fn hook_timeouts_main(argv: &[String]) -> Result<(), String> {
    guard_options(argv, HOOK_TIMEOUTS_FLAGS, USAGE_HOOK_TIMEOUTS)?;
    for (i, arg) in argv.iter().enumerate() {
        if HOOK_TIMEOUTS_FLAGS.contains(&arg.as_str())
            && argv
                .get(i + 1)
                .is_none_or(|v| v.is_empty() || v.starts_with("--"))
        {
            return Err(format!("{arg} needs a value"));
        }
    }
    if !has(argv, "--since") {
        return Err(format!("--since is required\n{USAGE_HOOK_TIMEOUTS}"));
    }
    let dir = if has(argv, "--claude-dir") {
        at(argv, "--claude-dir", "")
    } else {
        let home = std::env::var("HOME")
            .ok()
            .filter(|s| !s.is_empty())
            .ok_or("HOME is unset: pass --claude-dir explicitly")?;
        format!("{home}/.claude/projects")
    };
    let usage_db = if has(argv, "--usage-db") {
        std::path::PathBuf::from(at(argv, "--usage-db", ""))
    } else {
        cort::usage::usage_db_path().ok_or("no usage.db path: pass --usage-db explicitly")?
    };
    let until = has(argv, "--until").then(|| at(argv, "--until", ""));
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| format!("clock error: {e}"))?
        .as_millis() as i64;
    let mut report = cort_evals::hook_timeouts::scan(
        Path::new(&dir),
        &usage_db,
        &at(argv, "--since", ""),
        until.as_deref(),
        now_ms,
    )?;
    stamp_machine(&mut report);
    println!(
        "{}",
        serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
    );
    Ok(())
}

fn recall_hits_main(argv: &[String]) -> Result<(), String> {
    guard_options(argv, RECALL_HITS_FLAGS, USAGE_RECALL_HITS)?;
    for (i, arg) in argv.iter().enumerate() {
        if RECALL_HITS_FLAGS.contains(&arg.as_str())
            && argv
                .get(i + 1)
                .is_none_or(|v| v.is_empty() || v.starts_with("--"))
        {
            return Err(format!("{arg} needs a value"));
        }
    }
    let dir = if has(argv, "--dir") {
        at(argv, "--dir", "")
    } else {
        let home = std::env::var("HOME")
            .ok()
            .filter(|s| !s.is_empty())
            .ok_or("HOME is unset: pass --dir explicitly")?;
        format!("{home}/.claude/projects")
    };
    let project = has(argv, "--project").then(|| at(argv, "--project", ""));
    let days = if has(argv, "--days") {
        let raw = at(argv, "--days", "");
        Some(
            raw.parse::<u64>()
                .map_err(|_| format!("--days {raw}: expected a whole number"))?,
        )
    } else {
        None
    };
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())
        .and_then(|d| i64::try_from(d.as_millis()).map_err(|e| e.to_string()))?;
    let ledger = if has(argv, "--ledger") {
        Some(cort_evals::recall_hits::load_ledger(Path::new(&at(
            argv, "--ledger", "",
        )))?)
    } else {
        None
    };
    let mut report = cort_evals::recall_hits::scan(
        Path::new(&dir),
        project.as_deref(),
        days,
        now_ms,
        ledger.as_deref(),
    )?;
    stamp_machine(&mut report);
    println!(
        "{}",
        serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
    );
    Ok(())
}

const RECALL_SQL_FLAGS: &[&str] = &[
    "--dir",
    "--project",
    "--days",
    "--memory-project",
    "--url",
    "--token-file",
];
const USAGE_RECALL_SQL: &str = "usage: cort-evals recall-sql --project NAME --memory-project ID --url URL --token-file FILE [--dir DIR] [--days N]  (replays the positional query (never an `--also` value) of every real `cort memory recall` call of a Claude Code project (--project, the transcript directory name) against memory project ID (its aliases come from `project_aliases` in the database) through the product twice: `select_whole_with` over the whole ledger as the baseline and `select_search_with`, the search recall ships (a query past 100 terms goes through the whole read, as recall answers it), as the replay, hidden entries left out on both. It compares the selection (ids in order and the partial flag), not the rendered recall output. `--keys` calls are skipped and counted in `skipped_keys`. Reports `queries`, `equal`, `skipped_keys` and `now_ns`, every mismatch, and per query group: `queries`, `equal`, `baseline_hits` (baseline non-empty), `partial` (baseline partial); `rows` {sum,max}, the memory rows the replay's statements returned, summed over its trips, before deduplication; `trips` {sum,max}, logical round trips (Busy retries inside a trip are not counted); `server_rows_read` and `baseline_server_rows_read` {sum,max}, the server's own `rows_read` counter over every statement of every trip (rows it scanned, not rows returned), null when the server did not report it; after a suspect screen the replay answers through the whole read, as recall does, and its `rows`, `trips` and `server_rows_read` include that whole read; `ms` and `baseline_ms` {p50,max}. The same replay runs bound to the global-lessons pseudo-project (`GLOBAL_PROJECT`) and is reported under `global` in the same shape (trips ≤2 per scope, its own `equal` and `mismatches`, side names `global-baseline`/`global-replay` in errors); a ledger with no global rows carries no `global` key, byte-identical to before #20. No queries, or an empty baseline for every query, is an error; a statement the server refused names its trip, statement, kind, query and message. Both reads create any of the five memory tables that are missing (CREATE TABLE IF NOT EXISTS) and write nothing else)";

fn recall_sql_main(argv: &[String]) -> Result<(), String> {
    guard_options(argv, RECALL_SQL_FLAGS, USAGE_RECALL_SQL)?;
    for (i, arg) in argv.iter().enumerate() {
        if RECALL_SQL_FLAGS.contains(&arg.as_str())
            && argv
                .get(i + 1)
                .is_none_or(|v| v.is_empty() || v.starts_with("--"))
        {
            return Err(format!("{arg} needs a value"));
        }
    }
    for required in ["--project", "--memory-project", "--url", "--token-file"] {
        if !has(argv, required) {
            return Err(format!("{required} is required\n{USAGE_RECALL_SQL}"));
        }
    }
    let dir = if has(argv, "--dir") {
        at(argv, "--dir", "")
    } else {
        let home = std::env::var("HOME")
            .ok()
            .filter(|s| !s.is_empty())
            .ok_or("HOME is unset: pass --dir explicitly")?;
        format!("{home}/.claude/projects")
    };
    let days = if has(argv, "--days") {
        let raw = at(argv, "--days", "");
        Some(
            raw.parse::<u64>()
                .map_err(|_| format!("--days {raw}: expected a whole number"))?,
        )
    } else {
        None
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?;
    let now_ms = i64::try_from(now.as_millis()).map_err(|e| e.to_string())?;
    let now_ns = i128::try_from(now.as_nanos()).map_err(|e| e.to_string())?;
    let memory_project = at(argv, "--memory-project", "").trim().to_string();
    if memory_project.is_empty() {
        return Err("--memory-project needs a value".into());
    }
    let token_path = at(argv, "--token-file", "");
    let token = std::fs::read_to_string(&token_path)
        .map_err(|e| format!("{token_path}: {e}"))?
        .trim()
        .to_string();
    let ledger = cort::memory_store::Ledger::with_transport(
        at(argv, "--url", "").trim().trim_end_matches('/'),
        &token,
        Box::new(cort::remote::UreqTransport {
            timeout: std::time::Duration::from_secs(30),
        }),
    )
    .map_err(|e| format!("{e:?}"))?;
    let found = cort_evals::recall_sql::transcript_queries(
        Path::new(&dir),
        &at(argv, "--project", ""),
        days,
        now_ms,
    )?;
    let mut report = cort_evals::recall_sql::report(
        &ledger,
        &memory_project,
        &found.queries,
        found.skipped_keys,
        now_ns,
    )?;
    stamp_machine(&mut report);
    println!(
        "{}",
        serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
    );
    Ok(())
}

fn strength_replay_main(argv: &[String]) -> Result<(), String> {
    guard_options(argv, STRENGTH_REPLAY_FLAGS, USAGE_STRENGTH_REPLAY)?;
    for (i, arg) in argv.iter().enumerate() {
        if STRENGTH_REPLAY_FLAGS.contains(&arg.as_str())
            && argv
                .get(i + 1)
                .is_none_or(|v| v.is_empty() || v.starts_with("--"))
        {
            return Err(format!("{arg} needs a value\n{USAGE_STRENGTH_REPLAY}"));
        }
    }
    if !has(argv, "--db") {
        return Err(format!("--db is required\n{USAGE_STRENGTH_REPLAY}"));
    }
    let db_path = at(argv, "--db", "");
    // Simulated is the default provenance: a forgotten flag must err toward "gate not met",
    // never toward freezing the placeholder constants on a fixture (A3, §10.2).
    let source_raw = at(argv, "--source", "simulated");
    let provenance = cort_evals::strength_replay::Provenance::parse(&source_raw)
        .ok_or_else(|| format!("--source {source_raw}: expected real or simulated"))?;
    let now_ns = if has(argv, "--now") {
        let raw = at(argv, "--now", "");
        cort::memory_strength::parse_day_ns(&raw)
            .ok_or_else(|| format!("--now {raw}: expected a UTC YYYY-MM-DD date"))?
    } else {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| e.to_string())?;
        i128::try_from(now.as_nanos()).map_err(|e| e.to_string())?
    };
    let (rows, table_present, input_kind) =
        cort_evals::strength_replay::read_snapshot_rows(Path::new(&db_path))?;
    let mut report = cort_evals::strength_replay::report(&rows, provenance, now_ns);
    if let Some(map) = report.as_object_mut() {
        map.insert(
            "input".to_string(),
            json!({
                "kind": input_kind,
                "path": db_path,
                "use_table_present": table_present,
            }),
        );
    }
    print_report(&report);
    Ok(())
}

fn uptake_main(argv: &[String]) -> Result<(), String> {
    guard_options(argv, UPTAKE_FLAGS, USAGE_UPTAKE)?;
    // Every uptake flag takes a value; a missing one would fall back to a default and change the
    // mode (a bare `--judged` used to scan transcripts instead).
    for (i, a) in argv.iter().enumerate() {
        if UPTAKE_FLAGS.contains(&a.as_str())
            && argv
                .get(i + 1)
                .is_none_or(|v| v.is_empty() || v.starts_with("--"))
        {
            return Err(format!("{a} needs a value"));
        }
    }
    let private = at(argv, "--private", "");
    let judged = at(argv, "--judged", "");
    if !judged.is_empty() && private.is_empty() {
        return Err("--judged requires --private".into());
    }
    if !judged.is_empty() {
        // The merge reads packets only; a scan flag here would be silently ignored.
        if let Some(flag) = argv
            .iter()
            .find(|a| ["--claude-dir", "--since", "--sample", "--seed"].contains(&a.as_str()))
        {
            return Err(format!("{flag} does not apply with --judged"));
        }
        let audit_seed = has(argv, "--audit-seed")
            .then(|| at(argv, "--audit-seed", "").parse::<u64>())
            .transpose()
            .map_err(|_| "--audit-seed must be a non-negative whole number".to_string())?;
        let report =
            cort_evals::uptake_judge::judge(Path::new(&private), Path::new(&judged), audit_seed)?;
        let body = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
        let out = at(argv, "--out", "");
        if !out.is_empty() {
            std::fs::write(&out, format!("{body}\n")).map_err(|e| format!("--out: {e}"))?;
        }
        println!("{body}");
        return Ok(());
    }
    if argv.iter().any(|a| a == "--audit-seed") {
        return Err("--audit-seed requires --judged".into());
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let default_dir = format!("{home}/.claude/projects");
    let dir = at(argv, "--claude-dir", &default_dir);
    let since = at(argv, "--since", "");
    if private.is_empty() && argv.iter().any(|a| a == "--sample" || a == "--seed") {
        return Err("--sample and --seed require --private".into());
    }
    let n_rest = at(argv, "--sample", "0")
        .parse::<usize>()
        .map_err(|_| "--sample must be a non-negative whole number".to_string())?;
    let seed = at(argv, "--seed", "0")
        .parse::<u64>()
        .map_err(|_| "--seed must be a non-negative whole number".to_string())?;
    let report = cort_evals::uptake::scan_sample(
        Path::new(&dir),
        (!since.is_empty()).then_some(since.as_str()),
        (!private.is_empty()).then_some(Path::new(&private)),
        n_rest,
        seed,
    )?;
    let body = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
    let out = at(argv, "--out", "");
    if !out.is_empty() {
        std::fs::write(&out, format!("{body}\n")).map_err(|e| format!("--out: {e}"))?;
    }
    println!("{body}");
    Ok(())
}

fn cost_audit_main(argv: &[String]) -> Result<(), String> {
    guard_options(argv, COST_AUDIT_FLAGS, USAGE_COST_AUDIT)?;
    let since = at(argv, "--since", "");
    let until = at(argv, "--until", "");
    for bound in [&since, &until] {
        if !bound.ends_with('Z') || cort_evals::time::parse_since(bound).is_err() {
            return Err(USAGE_COST_AUDIT.to_string());
        }
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let dir = at(argv, "--claude-dir", &format!("{home}/.claude/projects"));
    if !Path::new(&dir).is_dir() {
        return Err(format!("{dir} is not a directory"));
    }
    let mut report = cort_evals::cost_audit::audit(Path::new(&dir), &since, &until)?;
    stamp_machine(&mut report);
    let rendered = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
    let out = at(argv, "--out", "");
    if !out.is_empty() {
        std::fs::write(&out, format!("{rendered}\n")).map_err(|e| format!("{out}: {e}"))?;
    }
    println!("{rendered}");
    Ok(())
}

fn cost_collect_day(raw: &str, now_ms: i64) -> Result<(String, String), String> {
    const DAY_MS: i64 = 86_400_000;
    let day = if raw.is_empty() {
        cort_evals::time::format_utc(now_ms.div_euclid(DAY_MS) * DAY_MS - DAY_MS)[..10].to_string()
    } else {
        raw.to_string()
    };
    let since = format!("{day}T00:00:00Z");
    let ms = cort_evals::time::parse_since(&since)
        .map_err(|_| format!("invalid --day {day}: expected a UTC YYYY-MM-DD date"))?;
    if day.len() != 10 || cort_evals::time::format_utc(ms) != since {
        return Err(format!(
            "invalid --day {day}: expected a UTC YYYY-MM-DD date"
        ));
    }
    if ms + DAY_MS > now_ms.div_euclid(DAY_MS) * DAY_MS {
        return Err(format!("--day {day} is not a complete UTC day yet"));
    }
    Ok((since, cort_evals::time::format_utc(ms + DAY_MS)))
}

fn cost_collect_main(argv: &[String]) -> Result<(), String> {
    guard_options(argv, COST_COLLECT_FLAGS, USAGE_COST_COLLECT)?;
    let home = std::env::var("HOME").map_err(|_| "HOME is unset".to_string())?;
    let now_ms = cort::usage::now_ms();
    let requested_day = at(argv, "--day", "");
    let requested_days = at(argv, "--days", "7");
    if !requested_day.is_empty() && has(argv, "--days") {
        return Err("--day and --days cannot be combined".into());
    }
    let count: i64 = requested_days
        .parse()
        .map_err(|_| "--days must be an integer from 1 to 90".to_string())?;
    if !(1..=90).contains(&count) {
        return Err("--days must be an integer from 1 to 90".into());
    }
    let days = if requested_day.is_empty() {
        (0..count)
            .map(|offset| {
                let day_ms = now_ms - offset * 86_400_000;
                cost_collect_day("", day_ms)
            })
            .collect::<Result<Vec<_>, _>>()?
    } else {
        vec![cost_collect_day(&requested_day, now_ms)?]
    };
    let claude_dir = at(argv, "--claude-dir", &format!("{home}/.claude/projects"));
    if !Path::new(&claude_dir).is_dir() {
        return Err(format!("{claude_dir} is not a directory"));
    }
    let default_dir = std::env::var("XDG_DATA_HOME")
        .map(|dir| format!("{dir}/cort-evals/claude-cost"))
        .unwrap_or_else(|_| format!("{home}/.local/share/cort-evals/claude-cost"));
    let out_dir = at(argv, "--out-dir", &default_dir);
    for (since, until) in days {
        let day = &since[..10];
        let out = Path::new(&out_dir).join(format!("{day}.json"));
        if out.exists() && !has(argv, "--force") {
            print_report(&json!({"status":"already_collected","day":day,"path":out}));
            continue;
        }
        let mut report = cort_evals::cost_audit::audit(Path::new(&claude_dir), &since, &until)?;
        stamp_machine(&mut report);
        if let Some(obj) = report.as_object_mut() {
            obj.insert(
                "collection".to_string(),
                json!({"scope":"one_complete_utc_day"}),
            );
        }
        std::fs::create_dir_all(&out_dir).map_err(|e| format!("{out_dir}: {e}"))?;
        let temporary = out.with_extension(format!("json.tmp.{}", std::process::id()));
        let rendered = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
        std::fs::write(&temporary, format!("{rendered}\n"))
            .map_err(|e| format!("{}: {e}", temporary.display()))?;
        std::fs::rename(&temporary, &out).map_err(|e| format!("{}: {e}", out.display()))?;
        print_report(&json!({"status":"collected","day":day,"path":out}));
    }
    Ok(())
}

fn cost_trial_main(argv: &[String]) -> Result<(), String> {
    guard_options(argv, COST_TRIAL_FLAGS, USAGE_COST_TRIAL)?;
    let file = at(argv, "--file", "");
    if file.is_empty() {
        return Err(USAGE_COST_TRIAL.to_string());
    }
    let body = std::fs::read_to_string(&file).map_err(|e| format!("{file}: {e}"))?;
    let doc: Value = serde_json::from_str(&body).map_err(|e| format!("{file}: {e}"))?;
    let report = cort_evals::cost_trial::summarize(&doc)?;
    print_report(&report);
    Ok(())
}

#[cfg(test)]
mod cost_collection_window {
    use super::*;

    #[test]
    fn default_is_yesterday_utc_and_today_is_refused() {
        let now = cort_evals::time::parse_since("2026-10-18T12:00:00Z").unwrap();
        assert_eq!(
            cost_collect_day("", now).unwrap(),
            (
                "2026-10-17T00:00:00Z".to_string(),
                "2026-10-18T00:00:00Z".to_string()
            )
        );
        assert!(cost_collect_day("2026-10-18", now).is_err());
        assert!(cost_collect_day("2026-02-30", now).is_err());
    }
}

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let result = match argv.first().map(String::as_str) {
        Some("run-agents") => run_agents(&argv[1..]),
        Some("verify-impact") => verify_impact_main(&argv[1..]),
        Some("summarize") => summarize_main(&argv[1..]),
        Some("demand") => demand_main(&argv[1..]),
        Some("capture-gap") => capture_gap_main(&argv[1..]),
        Some("hook-timeouts") => hook_timeouts_main(&argv[1..]),
        Some("recall-hits") => recall_hits_main(&argv[1..]),
        Some("recall-sql") => recall_sql_main(&argv[1..]),
        Some("memory-uptake") => uptake_main(&argv[1..]),
        Some("recall-exp") => recall_exp_main(&argv[1..]),
        Some("gate-audit") => gate_audit_main(&argv[1..]),
        Some("strength-replay") => strength_replay_main(&argv[1..]),
        Some("gate") => std::process::exit(gate::run(&argv[1..])),
        Some("ci-triage") => std::process::exit(cort_evals::ci_triage::run(
            &argv[1..],
            &cort_evals::ci_triage::ProcessRunner,
        )),
        Some("cost-audit") => cost_audit_main(&argv[1..]),
        Some("cost-collect") => cost_collect_main(&argv[1..]),
        Some("cost-trial") => cost_trial_main(&argv[1..]),
        other => {
            // Asking how to use the tool is never an error and never a run — including at the top
            // level, which is where F-17 stopped. `wants_help` already answered true for a bare
            // `--help`; main() simply never consulted it, so the predicate had a unit test while
            // the binary exited 2. Asserted end to end in tests/harness.rs for exactly that reason.
            if other == Some("help") || wants_help(&argv) {
                println!("{USAGE_TOP}");
                println!("  {USAGE_RUN_AGENTS}");
                println!("  {USAGE_VERIFY_IMPACT}");
                println!("  {USAGE_SUMMARIZE}");
                println!("  {USAGE_DEMAND}");
                println!("  {USAGE_CAPTURE_GAP}");
                println!("  {USAGE_HOOK_TIMEOUTS}");
                println!("  {USAGE_RECALL_HITS}");
                println!("  {USAGE_UPTAKE}");
                println!("  {USAGE_RECALL_EXP}");
                println!("  {USAGE_GATE_AUDIT}");
                println!("  {USAGE_STRENGTH_REPLAY}");
                println!("  {}", cort_evals::ci_triage::USAGE);
                println!("  {}", gate::USAGE);
                println!("  {USAGE_COST_AUDIT}");
                println!("  {USAGE_COST_COLLECT}");
                println!("  {USAGE_COST_TRIAL}");
                return;
            }
            eprintln!("{USAGE_TOP}\n(got {:?})", other.unwrap_or(""));
            std::process::exit(2);
        }
    };
    if let Err(err) = result {
        eprintln!("{err}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod option_guard {
    use super::*;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn a_help_flag_is_not_mistaken_for_a_run() {
        // Before the guard this invocation started the default eval instead of printing help.
        assert!(wants_help(&v(&["--help"])));
        assert!(wants_help(&v(&["--tasks", "x.json", "-h"])));
        assert!(!wants_help(&v(&["--only", "task-a"])));
    }

    #[test]
    fn unknown_options_are_refused_with_the_subcommand_usage() {
        let err = check_flags(&v(&["--help-x"]), RUN_AGENTS_FLAGS, USAGE_RUN_AGENTS).unwrap_err();
        assert!(err.starts_with("unknown option --help-x"), "{err}");
        assert!(err.contains("usage: cort-evals run-agents"), "{err}");
    }

    #[test]
    fn every_recognised_option_is_listed() {
        // A new `at(argv, "--flag")` that is not whitelisted would be silently unusable.
        for flag in RUN_AGENTS_FLAGS {
            assert!(check_flags(&v(&[flag, "x"]), RUN_AGENTS_FLAGS, USAGE_RUN_AGENTS).is_ok());
        }
        for flag in CAPTURE_GAP_FLAGS {
            assert!(check_flags(&v(&[flag, "x"]), CAPTURE_GAP_FLAGS, USAGE_CAPTURE_GAP).is_ok());
        }
        assert!(check_flags(&v(&["--unknown"]), CAPTURE_GAP_FLAGS, USAGE_CAPTURE_GAP).is_err());
        assert!(check_flags(
            &v(&["--strict", "rows.json"]),
            SUMMARIZE_FLAGS,
            USAGE_SUMMARIZE
        )
        .is_ok());
        assert!(check_flags(&v(&[]), VERIFY_IMPACT_FLAGS, USAGE_VERIFY_IMPACT).is_ok());
    }

    #[test]
    fn the_gate_audit_report_flag_is_whitelisted() {
        // Item A's `--report FILE`: refused here would make the flag unreachable no matter what
        // the parser below does with it.
        assert!(check_flags(
            &v(&["--report", "out.md"]),
            GATE_AUDIT_FLAGS,
            USAGE_GATE_AUDIT
        )
        .is_ok());
    }

    #[test]
    fn equals_form_is_refused_rather_than_dropped() {
        // "--out=dir" would otherwise be ignored while --out silently kept its default.
        let err = check_flags(&v(&["--out=dir"]), RUN_AGENTS_FLAGS, USAGE_RUN_AGENTS).unwrap_err();
        assert!(err.contains("separate value"), "{err}");
    }

    #[test]
    fn bare_flags_are_matched_exactly() {
        assert!(check_flags(&v(&["--jail"]), RUN_AGENTS_FLAGS, USAGE_RUN_AGENTS).is_ok());
        // "--jail" is the switch; "--jailed" is nobody's option.
        assert!(check_flags(&v(&["--jailed"]), RUN_AGENTS_FLAGS, USAGE_RUN_AGENTS).is_err());
    }

    #[test]
    fn positionals_stay_positionals() {
        assert!(check_flags(&v(&["a/b/rows.json"]), SUMMARIZE_FLAGS, USAGE_SUMMARIZE).is_ok());
    }

    #[test]
    fn strength_replay_flags_are_whitelisted() {
        for flag in STRENGTH_REPLAY_FLAGS {
            assert!(check_flags(
                &v(&[flag, "x"]),
                STRENGTH_REPLAY_FLAGS,
                USAGE_STRENGTH_REPLAY
            )
            .is_ok());
        }
        assert!(check_flags(
            &v(&["--bogus"]),
            STRENGTH_REPLAY_FLAGS,
            USAGE_STRENGTH_REPLAY
        )
        .is_err());
    }
}

#[cfg(test)]
mod venue {
    use super::*;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn a_missing_venue_is_refused_with_the_flag_in_the_message() {
        // The venue is machine-local state; there is deliberately no default to fall back to.
        let err = venue_from(&v(&["run-agents"])).unwrap_err();
        assert!(err.contains("--venue"), "{err}");
        assert!(err.contains("usage: cort-evals run-agents"), "{err}");
    }

    #[test]
    fn a_venue_that_is_not_a_directory_names_the_path() {
        let err = venue_from(&v(&[
            "run-agents",
            "--venue",
            "/nonexistent-venue-for-tests",
        ]))
        .unwrap_err();
        assert!(
            err.contains("--venue /nonexistent-venue-for-tests"),
            "{err}"
        );
    }

    #[test]
    fn an_existing_directory_is_accepted() {
        // is_dir, not is_git_dir: the git preflight (`venue_head`) is what rejects a non-repo,
        // before anything is written.
        let tmp = std::env::temp_dir().to_string_lossy().into_owned();
        assert!(venue_from(&v(&["run-agents", "--venue", &tmp])).is_ok());
    }
}

#[cfg(test)]
mod sampling_window {
    use super::*;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn only_selects_several_tasks_at_once() {
        // Three refused tasks are one invocation, not three shell invocations glued together.
        let ids = split_only("a, b ,,c");
        assert_eq!(ids, vec!["a".to_string(), "b".to_string(), "c".to_string()]);
        assert!(only_matches(&ids, "b"));
        assert!(!only_matches(&ids, "d"));
        assert!(only_matches(&split_only(""), "anything"), "empty means all");
        assert_eq!(split_only("a").len(), 1);
    }

    #[test]
    fn a_refused_typo_selects_nothing_rather_than_everything() {
        let ids = split_only("transitive-chain-lastntradingdys");
        assert!(!only_matches(&ids, "transitive-chain-lastntradingdays"));
    }

    #[test]
    fn delay_defaults_to_no_wait() {
        assert_eq!(delay_secs(&v(&[])).unwrap(), 0);
        assert_eq!(delay_secs(&v(&["--delay-secs", "0"])).unwrap(), 0);
        assert_eq!(delay_secs(&v(&["--delay-secs", "3600"])).unwrap(), 3600);
    }

    #[test]
    fn delay_refuses_nonsense_instead_of_running_immediately() {
        // A silent fallback to "0" would fire the cells straight into the closed window.
        for bad in ["-5", "abc", "10.5", ""] {
            assert!(
                delay_secs(&v(&["--delay-secs", bad])).is_err(),
                "accepted {bad:?}"
            );
        }
    }
}

#[cfg(test)]
mod batch_accounting {
    use super::*;

    fn row(arm: &str, task: &str) -> Value {
        json!({ "arm": arm, "task": task })
    }

    #[test]
    fn a_partial_batch_says_so_instead_of_looking_complete() {
        let full = run_status_json(6, 6, "exited");
        assert_eq!(full["complete"], json!(true));
        assert_eq!(full["written_cells"], json!(6));

        let lost = run_status_json(6, 4, "exited");
        assert_eq!(lost["complete"], json!(false));
        assert!(
            lost["reading"]
                .as_str()
                .unwrap()
                .contains("2 of 6 planned cells"),
            "{}",
            lost["reading"]
        );
        // Nothing ever ran: that must not read as "a batch of zero cells" either.
        assert_eq!(run_status_json(6, 0, "running")["complete"], json!(false));
        assert_eq!(run_status_json(0, 0, "running")["complete"], json!(true));
    }

    #[test]
    fn rows_sort_the_same_way_whichever_order_threads_finished_in() {
        let mut a = vec![
            row("rg+Read", "zeta"),
            row("cort", "alpha"),
            row("cort", "beta"),
        ];
        let mut b = vec![
            row("cort", "beta"),
            row("rg+Read", "zeta"),
            row("cort", "alpha"),
        ];
        sort_rows(&mut a);
        sort_rows(&mut b);
        assert_eq!(a, b);
        let order: Vec<String> = a
            .iter()
            .map(|r| {
                format!(
                    "{}/{}",
                    r["arm"].as_str().unwrap(),
                    r["task"].as_str().unwrap()
                )
            })
            .collect();
        assert_eq!(
            order,
            vec![
                "cort/alpha".to_string(),
                "cort/beta".to_string(),
                "rg+Read/zeta".to_string()
            ]
        );
    }
}

#[cfg(test)]
mod whitelist_coverage {
    use super::*;

    /// The earlier test only walked the whitelist, which proves nothing about coverage: a new
    /// `at(argv, "--x")` that nobody registered would still leave it green. Read the flags out of
    /// this file's own source instead, so the whitelist cannot fall behind the parser.
    #[test]
    fn every_option_the_parser_asks_for_is_whitelisted() {
        let src = include_str!("main.rs");
        let keys: Vec<String> = vec![format!("at(argv, {}", '"'), format!("has(argv, {}", '"')];
        let mut orphans = Vec::new();
        for (n, line) in src.lines().enumerate() {
            let code = line.trim_start();
            if code.starts_with("//") {
                continue;
            }
            for key in &keys {
                if let Some(at) = code.find(key.as_str()) {
                    let rest = &code[at + key.len()..];
                    let name: String = rest.chars().take_while(|c| *c != '"').collect();
                    if !name.starts_with("--") {
                        continue;
                    }
                    let known = RUN_AGENTS_FLAGS
                        .iter()
                        .chain(VERIFY_IMPACT_FLAGS.iter())
                        .chain(SUMMARIZE_FLAGS.iter())
                        .chain(DEMAND_FLAGS.iter())
                        .chain(CAPTURE_GAP_FLAGS.iter())
                        .chain(HOOK_TIMEOUTS_FLAGS.iter())
                        .chain(RECALL_HITS_FLAGS.iter())
                        .chain(RECALL_SQL_FLAGS.iter())
                        .chain(UPTAKE_FLAGS.iter())
                        .chain(RECALL_EXP_FLAGS.iter())
                        .chain(GATE_AUDIT_FLAGS.iter())
                        .chain(COST_AUDIT_FLAGS.iter())
                        .chain(COST_COLLECT_FLAGS.iter())
                        .chain(COST_TRIAL_FLAGS.iter())
                        .chain(STRENGTH_REPLAY_FLAGS.iter())
                        .any(|f| *f == name.as_str());
                    if !known {
                        orphans.push(format!("{name} (src/main.rs:{})", n + 1));
                    }
                }
            }
        }
        assert!(
            orphans.is_empty(),
            "options read by the parser but missing from every whitelist: {orphans:?}"
        );
    }

    #[test]
    fn the_scan_itself_finds_the_real_options() {
        // Guards against the test passing because it matched nothing at all.
        let src = include_str!("main.rs");
        let needle = format!("at(argv, {}--tasks{}", '"', '"');
        assert!(src.contains(&needle), "scanner found no options at all");
    }
}

#[cfg(test)]
mod batch_consumption {
    use super::*;

    /// `complete` is derived by run_status_json, so callers here only pick the counts.
    fn status(planned: usize, written: usize, state: &str) -> Option<Value> {
        Some(run_status_json(planned, written, state))
    }

    fn batch(rows_count: usize, st: Option<Value>) -> BatchRead {
        BatchRead {
            rows_path: "x/rows.json".to_string(),
            rows_count,
            status: st,
        }
    }

    #[test]
    fn a_whole_batch_raises_no_flag_and_reports_its_counts() {
        let b = batch(6, status(6, 6, "exited"));
        assert_eq!(b.problem(), None);
        let rep = b.report();
        assert_eq!(rep["cells"], json!(6));
        assert_eq!(rep["planned_cells"], json!(6));
        assert_eq!(rep["complete"], json!(true));

        // F-18's first cut wrote no `state`: say so instead of printing null.
        let legacy = batch(
            6,
            Some(json!({"planned_cells": 6, "written_cells": 6, "complete": true})),
        );
        assert_eq!(legacy.report()["state"], json!("unrecorded"));
        assert_eq!(legacy.problem(), None);
    }

    #[test]
    fn a_short_batch_is_named_with_exactly_how_many_cells_are_missing() {
        // This is the F-15 failure mode seen from the other end: 4 of 6 ran, and the aggregate
        // would otherwise read as "an experiment that planned 4".
        let b = batch(4, status(6, 4, "exited"));
        let p = b.problem().expect("a lost cell must be flagged");
        assert!(p.contains("2 of 6 planned cells"), "{p}");
        assert!(p.contains("(4 measured)"), "{p}");
    }

    #[test]
    fn a_killed_batch_is_caught_by_the_count_disagreement() {
        // SIGKILL never reaches Drop, so the sidecar still says "running / 0 written" while
        // rows.json already holds 4 cells. planned == written would look fine; the counts do not.
        let b = batch(4, status(6, 0, "running"));
        let p = b.problem().expect("interrupted batch must be flagged");
        assert!(p.contains("claims 0"), "{p}");
        assert!(p.contains("interrupted"), "{p}");
    }

    #[test]
    fn a_sidecar_with_no_rows_at_all_is_still_a_lost_batch() {
        let b = batch(0, status(6, 0, "running"));
        assert!(b.problem().unwrap().contains("6 of 6 planned cells"));
    }

    #[test]
    fn pre_f18_artefacts_are_not_called_suspicious() {
        // Every committed round-1/round-2 directory predates the counter. Distrusting them would
        // make historical reproductions look broken and train people to drop --strict.
        let b = batch(10, None);
        assert_eq!(b.problem(), None);
        assert!(b.report()["run_status"]
            .as_str()
            .unwrap()
            .contains("predates F-18"));
    }

    #[test]
    fn an_incomplete_flag_without_a_count_gap_is_still_a_problem() {
        let st =
            json!({"planned_cells": 6, "written_cells": 6, "complete": false, "state": "exited"});
        let b = batch(6, Some(st));
        let p = b.problem().expect("complete:false must be honoured");
        assert!(p.contains("did not complete"), "{p}");
    }

    #[test]
    fn load_reads_the_sidecar_beside_rows_json() {
        let dir = std::env::temp_dir().join(format!("cort-evals-batch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rows = dir.join("rows.json");
        std::fs::write(&rows, "[]\n").unwrap();
        std::fs::write(
            dir.join("run-status.json"),
            format!("{}\n", run_status_json(2, 2, "exited")),
        )
        .unwrap();
        let b = BatchRead::load(rows.to_str().unwrap(), 0);
        assert_eq!(b.field("planned_cells"), Some(2));
        assert_eq!(b.field("written_cells"), Some(2));
        // A rows.json of its own accord with 0 cells against a claimed 2 is a discrepancy.
        assert!(b.problem().unwrap().contains("interrupted"));
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod machine_stamp {
    use super::*;

    /// Reports are quoted against other machines' numbers, so every report that reaches the caller
    /// must carry the same stamp `print_report` attaches, and `stamp_machine` is what puts it there.
    #[test]
    fn stamping_a_report_names_the_machine_and_its_source() {
        let mut report = json!({ "injections": 0 });
        stamp_machine(&mut report);
        assert!(
            !report["machine"]["id"]
                .as_str()
                .unwrap_or_default()
                .is_empty(),
            "the stamp carries the machine id: {report}"
        );
        assert!(
            !report["machine"]["source"]
                .as_str()
                .unwrap_or_default()
                .is_empty(),
            "the stamp says where the id came from: {report}"
        );
        assert_eq!(
            report["injections"],
            json!(0),
            "stamping adds a key, it does not touch the report body"
        );
    }
}
