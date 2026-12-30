//! `cort-evals` — the evaluation driver. Dev-only binary; `install.sh` never touches it.
//!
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

use serde_json::{json, Value};
use std::path::Path;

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

// Options are looked up by exact name, so a token nobody recognises used to be *ignored*:
// `--help` once started a default run. The same trap catches `--out=x`, which reads as an unknown
// token and would otherwise be dropped while `--out` fell back to its default. Options are
// therefore whitelisted per subcommand, and `--flag=value` is refused rather than quietly discarded.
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
    "usage: cort-evals <demand|capture-gap|hook-timeouts|recall-hits|recall-sql|memory-uptake|cost-audit|cost-collect|cost-trial|strength-replay|ci-triage|gate> [options]";
const USAGE_DEMAND: &str = "usage: cort-evals demand [--claude-dir DIR] [--codex-dir DIR] [--exclude a,b,c] [--out FILE] [--show]";
const USAGE_CAPTURE_GAP: &str = "usage: cort-evals capture-gap [--claude-dir DIR] [--project NAME] [--since RFC3339] [--until RFC3339] [--out FILE] [--show]  (aggregate-only share of memory-writing turns that skipped the ledger; --show lists the memory-writing turns on stderr)";
const USAGE_UPTAKE: &str = "usage: cort-evals memory-uptake [--claude-dir DIR] [--since RFC3339] [--out FILE] [--private DIR [--sample N] [--seed S]] [--judged FILE [--audit-seed S]]  (aggregate-only report; --private stores readable detail outside git)";
const USAGE_COST_AUDIT: &str = "usage: cort-evals cost-audit --since YYYY-MM-DDTHH:MM:SSZ --until YYYY-MM-DDTHH:MM:SSZ [--claude-dir DIR] [--out FILE]  (read-only Claude Code cost census; no model calls)";
const USAGE_COST_COLLECT: &str = "usage: cort-evals cost-collect [--day YYYY-MM-DD | --days 1..90] [--claude-dir DIR] [--out-dir DIR] [--force]  (persist daily aggregates before transcript retention deletes them; default last seven complete UTC days, skipping existing files; no model calls)";
const USAGE_COST_TRIAL: &str = "usage: cort-evals cost-trial --file PAIRS.json  (summarize one paired, full-task hypothesis; no model calls)";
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
        Some("demand") => demand_main(&argv[1..]),
        Some("capture-gap") => capture_gap_main(&argv[1..]),
        Some("hook-timeouts") => hook_timeouts_main(&argv[1..]),
        Some("recall-hits") => recall_hits_main(&argv[1..]),
        Some("recall-sql") => recall_sql_main(&argv[1..]),
        Some("memory-uptake") => uptake_main(&argv[1..]),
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
                println!("  {USAGE_DEMAND}");
                println!("  {USAGE_CAPTURE_GAP}");
                println!("  {USAGE_HOOK_TIMEOUTS}");
                println!("  {USAGE_RECALL_HITS}");
                println!("  {USAGE_UPTAKE}");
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
        assert!(wants_help(&v(&["--help"])));
        assert!(wants_help(&v(&["--out", "x.json", "-h"])));
        assert!(!wants_help(&v(&["--exclude", "a"])));
    }

    #[test]
    fn unknown_options_are_refused_with_the_subcommand_usage() {
        let err = check_flags(&v(&["--help-x"]), DEMAND_FLAGS, USAGE_DEMAND).unwrap_err();
        assert!(err.starts_with("unknown option --help-x"), "{err}");
        assert!(err.contains("usage: cort-evals demand"), "{err}");
    }

    #[test]
    fn every_recognised_option_is_listed() {
        // A new `at(argv, "--flag")` that is not whitelisted would be silently unusable.
        for flag in DEMAND_FLAGS {
            assert!(check_flags(&v(&[flag, "x"]), DEMAND_FLAGS, USAGE_DEMAND).is_ok());
        }
        for flag in CAPTURE_GAP_FLAGS {
            assert!(check_flags(&v(&[flag, "x"]), CAPTURE_GAP_FLAGS, USAGE_CAPTURE_GAP).is_ok());
        }
        assert!(check_flags(&v(&["--unknown"]), CAPTURE_GAP_FLAGS, USAGE_CAPTURE_GAP).is_err());
    }

    #[test]
    fn equals_form_is_refused_rather_than_dropped() {
        // "--out=file" would otherwise be ignored while --out silently kept its default.
        let err = check_flags(&v(&["--out=file"]), DEMAND_FLAGS, USAGE_DEMAND).unwrap_err();
        assert!(err.contains("separate value"), "{err}");
    }

    #[test]
    fn bare_flags_are_matched_exactly() {
        assert!(check_flags(&v(&["--show"]), DEMAND_FLAGS, USAGE_DEMAND).is_ok());
        // "--show" is the switch; "--shown" is nobody's option.
        assert!(check_flags(&v(&["--shown"]), DEMAND_FLAGS, USAGE_DEMAND).is_err());
    }

    #[test]
    fn positionals_stay_positionals() {
        assert!(check_flags(&v(&["a/b/rows.json"]), DEMAND_FLAGS, USAGE_DEMAND).is_ok());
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
                    let known = DEMAND_FLAGS
                        .iter()
                        .chain(CAPTURE_GAP_FLAGS.iter())
                        .chain(HOOK_TIMEOUTS_FLAGS.iter())
                        .chain(RECALL_HITS_FLAGS.iter())
                        .chain(RECALL_SQL_FLAGS.iter())
                        .chain(UPTAKE_FLAGS.iter())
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
        let needle = format!("at(argv, {}--exclude{}", '"', '"');
        assert!(src.contains(&needle), "scanner found no options at all");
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
